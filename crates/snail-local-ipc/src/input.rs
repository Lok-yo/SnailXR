//! Canal A v2: newest head pose + Touch Plus controllers + nonblocking haptic commands.

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};

use snail_core::{Pose, PoseSample, PoseValidity, SessionId};

use crate::model::{InvalidationReason, PoseUpdate};
use crate::slot::{LatestPoseSlot, PublishResult, SlotError, SlotSnapshot};
use crate::wire::{
    decode_cursor, decode_pose_sample, decode_response_prefix, encode_cursor, encode_pose_floats,
    encode_response_with_version, encode_validity, get_u16, get_u32, get_u64, invalid_data,
    is_zero, put_u16, put_u32, put_u64, read_fixed, write_fixed, PoseCursor, PoseReply,
    PoseReplyState, ServerEpoch,
};
use crate::RESPONSE_LEN;

/// Extended local pose + Touch Plus input protocol version.
pub const PROTOCOL_VERSION_V2: u16 = 2;
/// Fixed request length for Canal A v2.
pub const REQUEST_V2_LEN: usize = 80;
/// Fixed response length for Canal A v2 (`RESPONSE_LEN` + 2 controllers * 88 B).
pub const RESPONSE_V2_LEN: usize = RESPONSE_LEN + 2 * CONTROLLER_WIRE_LEN;
/// Bounded nonblocking haptic command ring capacity.
pub const MAX_HAPTIC_COMMANDS: usize = 16;

const MAGIC: &[u8; 4] = b"SXPI";
const CONTROLLER_WIRE_LEN: usize = 88;
const REQUEST_GET_LATEST: u8 = 1;
const REQUEST_SEND_HAPTIC: u8 = 2;

/// Touch Plus button bitmask definitions shared across core, server, Quest, and `snail-vrclient`.
pub use snail_core::touch_plus_buttons;

/// Snapshot of one Touch Plus controller (pose + buttons + analog axes).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchPlusControllerState {
    pub connected: bool,
    pub sample: PoseSample,
    pub buttons_pressed: u64,
    pub buttons_touched: u64,
    pub trigger: f32,
    pub grip: f32,
    pub thumbstick: [f32; 2],
}

impl TouchPlusControllerState {
    pub const DISCONNECTED: Self = Self {
        connected: false,
        sample: PoseSample {
            pose: Pose::IDENTITY,
            validity: PoseValidity::INVALID,
            predicted: false,
        },
        buttons_pressed: 0,
        buttons_touched: 0,
        trigger: 0.0,
        grip: 0.0,
        thumbstick: [0.0; 2],
    };

    /// Validates that analog inputs are within physical ranges and pose components are finite.
    pub fn is_well_formed(&self) -> bool {
        self.sample.pose.is_finite()
            && (!self.sample.validity.orientation.is_valid()
                || self.sample.pose.has_normalized_orientation(0.01))
            && self.trigger.is_finite()
            && (0.0..=1.0).contains(&self.trigger)
            && self.grip.is_finite()
            && (0.0..=1.0).contains(&self.grip)
            && self
                .thumbstick
                .iter()
                .all(|v| v.is_finite() && (-1.05..=1.05).contains(v))
    }
}

impl Default for TouchPlusControllerState {
    fn default() -> Self {
        Self::DISCONNECTED
    }
}

/// Lightweight nonblocking haptic pulse command sent from OpenVR to the server.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HapticPulseCmd {
    /// `0` = Left controller, `1` = Right controller.
    pub controller: u8,
    pub start_offset_s: f32,
    pub duration_s: f32,
    pub frequency_hz: f32,
    pub amplitude: f32,
}

impl HapticPulseCmd {
    pub fn is_well_formed(&self) -> bool {
        self.controller <= 1
            && self.start_offset_s.is_finite()
            && self.start_offset_s >= 0.0
            && self.duration_s.is_finite()
            && self.duration_s >= 0.0
            && self.frequency_hz.is_finite()
            && self.frequency_hz >= 0.0
            && self.amplitude.is_finite()
            && (0.0..=1.0).contains(&self.amplitude)
    }
}

#[derive(Default)]
struct BoundedHapticRing {
    items: [Option<HapticPulseCmd>; MAX_HAPTIC_COMMANDS],
    head: usize,
    len: usize,
    dropped_overflow: u64,
}

impl BoundedHapticRing {
    fn push(&mut self, cmd: HapticPulseCmd) {
        if self.len == MAX_HAPTIC_COMMANDS {
            // Drop oldest so recent haptic feedback stays responsive without growing memory.
            self.head = (self.head + 1) % MAX_HAPTIC_COMMANDS;
            self.len -= 1;
            self.dropped_overflow = self.dropped_overflow.saturating_add(1);
        }
        let tail = (self.head + self.len) % MAX_HAPTIC_COMMANDS;
        self.items[tail] = Some(cmd);
        self.len += 1;
    }

    fn pop(&mut self) -> Option<HapticPulseCmd> {
        if self.len == 0 {
            return None;
        }
        let item = self.items[self.head].take();
        self.head = (self.head + 1) % MAX_HAPTIC_COMMANDS;
        self.len -= 1;
        item
    }
}

/// Number of recent head poses retained for render-pose provenance lookups.
pub const HEAD_HISTORY_LEN: usize = 128;

/// Sequence-indexed O(1) ring of every head pose published to the slot (not
/// only those a consumer happened to sample), so a frame can be stamped with
/// the exact pose the game rendered with even when it fetched a pose between
/// two consumer wake-ups.
struct HeadHistory {
    items: Box<[Option<(u64, PoseUpdate)>; HEAD_HISTORY_LEN]>,
    newest_session: Option<SessionId>,
}

impl Default for HeadHistory {
    fn default() -> Self {
        Self {
            items: Box::new([None; HEAD_HISTORY_LEN]),
            newest_session: None,
        }
    }
}

/// Thread-safe, try-lock-only newest-state store for head pose, Touch Plus controllers, and haptics.
#[derive(Default)]
pub struct LatestPoseInputSlot {
    head: LatestPoseSlot,
    head_history: Mutex<HeadHistory>,
    head_history_generation: AtomicU64,
    controllers: Mutex<[TouchPlusControllerState; 2]>,
    haptics: Mutex<BoundedHapticRing>,
}

impl LatestPoseInputSlot {
    pub fn head_slot(&self) -> &LatestPoseSlot {
        &self.head
    }

    pub fn try_publish_head(&self, update: PoseUpdate) -> Result<PublishResult, SlotError> {
        let result = self.head.try_publish(update)?;
        // The history is only a lookup aid: never block or fail a publish on it.
        let generation = self.head_history_generation.load(Ordering::Acquire);
        if let Ok(mut history) = self.head_history.try_lock() {
            let at = (update.sequence as usize) % HEAD_HISTORY_LEN;
            history.items[at] = Some((generation, update));
            history.newest_session = Some(update.session_id);
        }
        Ok(result)
    }

    /// Exact head pose published with `sequence` in the current (newest) session,
    /// if it is still retained.
    pub fn head_pose_by_sequence(&self, sequence: u32) -> Option<PoseUpdate> {
        let generation = self.head_history_generation.load(Ordering::Acquire);
        let history = self.head_history.lock().ok()?;
        let session = history.newest_session?;
        let (entry_gen, candidate) = history.items[(sequence as usize) % HEAD_HISTORY_LEN]?;
        if entry_gen == generation
            && self.head_history_generation.load(Ordering::Acquire) == generation
            && candidate.sequence == sequence
            && candidate.session_id == session
        {
            Some(candidate)
        } else {
            None
        }
    }

    pub fn try_publish_controllers(
        &self,
        left: TouchPlusControllerState,
        right: TouchPlusControllerState,
    ) -> Result<(), SlotError> {
        if !left.is_well_formed() || !right.is_well_formed() {
            return Err(SlotError::InvalidSample);
        }
        let mut guard = match self.controllers.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Err(SlotError::Busy),
            Err(TryLockError::Poisoned(_)) => return Err(SlotError::Poisoned),
        };
        *guard = [left, right];
        Ok(())
    }

    pub fn invalidate(&self, reason: InvalidationReason) {
        self.head.invalidate(reason);
        self.head_history_generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.controllers.try_lock() {
            *guard = [TouchPlusControllerState::DISCONNECTED; 2];
        }
    }

    pub fn try_snapshot(&self) -> Result<(SlotSnapshot, [TouchPlusControllerState; 2]), SlotError> {
        let head = self.head.try_snapshot()?;
        let controllers = match self.controllers.try_lock() {
            Ok(guard) => *guard,
            Err(TryLockError::WouldBlock) => return Err(SlotError::Busy),
            Err(TryLockError::Poisoned(_)) => return Err(SlotError::Poisoned),
        };
        if matches!(head, SlotSnapshot::Empty | SlotSnapshot::Invalidated(_)) {
            return Ok((head, [TouchPlusControllerState::DISCONNECTED; 2]));
        }
        Ok((head, controllers))
    }

    pub fn try_push_haptic(&self, cmd: HapticPulseCmd) -> Result<(), SlotError> {
        if !cmd.is_well_formed() {
            return Err(SlotError::InvalidSample);
        }
        let mut ring = match self.haptics.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Err(SlotError::Busy),
            Err(TryLockError::Poisoned(_)) => return Err(SlotError::Poisoned),
        };
        ring.push(cmd);
        Ok(())
    }

    pub fn try_pop_haptic(&self) -> Result<Option<HapticPulseCmd>, SlotError> {
        let mut ring = match self.haptics.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Err(SlotError::Busy),
            Err(TryLockError::Poisoned(_)) => return Err(SlotError::Poisoned),
        };
        Ok(ring.pop())
    }
}

/// Complete Canal A v2 reply (head pose + both Touch Plus controllers).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoseV2Reply {
    pub head: PoseReply,
    pub left: TouchPlusControllerState,
    pub right: TouchPlusControllerState,
}

#[derive(Clone, Copy, Debug)]
enum PoseV2RequestKind {
    GetLatest(PoseCursor),
    SendHaptic {
        cursor: PoseCursor,
        cmd: HapticPulseCmd,
    },
}

/// Non-callback worker client for Canal A v2 (`PoseIpc` v2 + controllers + haptics).
pub struct PoseV2Client {
    stream: UnixStream,
}

impl PoseV2Client {
    pub fn connect_timeout(path: impl AsRef<Path>, timeout: Duration) -> io::Result<Self> {
        Ok(Self {
            stream: crate::connect::connect_timeout(path.as_ref(), timeout)?,
        })
    }

    pub fn from_stream(stream: UnixStream) -> io::Result<Self> {
        crate::connect::verify_same_user(&stream)?;
        Ok(Self { stream })
    }

    pub fn request_latest_timeout(
        &mut self,
        cursor: PoseCursor,
        timeout: Duration,
    ) -> io::Result<PoseV2Reply> {
        self.exchange(PoseV2RequestKind::GetLatest(cursor), timeout)
    }

    pub fn send_haptic_timeout(
        &mut self,
        cursor: PoseCursor,
        cmd: HapticPulseCmd,
        timeout: Duration,
    ) -> io::Result<PoseV2Reply> {
        if !cmd.is_well_formed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed haptic command",
            ));
        }
        self.exchange(PoseV2RequestKind::SendHaptic { cursor, cmd }, timeout)
    }

    fn exchange(
        &mut self,
        request: PoseV2RequestKind,
        timeout: Duration,
    ) -> io::Result<PoseV2Reply> {
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zero exchange timeout",
            ));
        }
        let original_read = self.stream.read_timeout()?;
        let original_write = self.stream.write_timeout()?;
        let started = Instant::now();
        let encoded = encode_v2_request(request);
        let result = (|| {
            write_fixed(&mut self.stream, &encoded, started, Some(timeout))?;
            let mut response = [0; RESPONSE_V2_LEN];
            read_fixed(
                &mut self.stream,
                &mut response,
                started,
                Some(timeout),
                false,
            )?;
            decode_v2_response(&response)
        })();
        let _ = self.stream.set_read_timeout(original_read);
        let _ = self.stream.set_write_timeout(original_write);
        result
    }
}

/// Serves one Canal A v2 connection until client disconnect or stop flag.
pub fn serve_v2_connection_until(
    mut stream: UnixStream,
    server_epoch: ServerEpoch,
    slot: &LatestPoseInputSlot,
    stop: &AtomicBool,
) -> io::Result<crate::PoseIpcReport> {
    if server_epoch.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pose v2 IPC server epoch must be nonzero",
        ));
    }
    let mut report = crate::PoseIpcReport::default();
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(report);
        }
        let mut req_bytes = [0; REQUEST_V2_LEN];
        let timeout = stream.read_timeout()?;
        let read_ok = match read_fixed(&mut stream, &mut req_bytes, Instant::now(), timeout, true) {
            Ok(ok) => ok,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) if stop.load(Ordering::Acquire) => return Ok(report),
            Err(error) => return Err(error),
        };
        let _ = stream.set_read_timeout(timeout);
        if !read_ok {
            return Ok(report);
        }
        report.requests = report.requests.saturating_add(1);

        let request = decode_v2_request(&req_bytes)?;
        let cursor = match request {
            PoseV2RequestKind::GetLatest(cursor) => cursor,
            PoseV2RequestKind::SendHaptic { cursor, cmd } => {
                let _ = slot.try_push_haptic(cmd);
                cursor
            }
        };

        let (head_state, controllers) = match slot.try_snapshot() {
            Ok((SlotSnapshot::Empty, c)) => {
                report.no_sample = report.no_sample.saturating_add(1);
                (PoseReplyState::NoSample, c)
            }
            Ok((SlotSnapshot::Invalidated(reason), c)) => {
                report.invalidated = report.invalidated.saturating_add(1);
                (PoseReplyState::Invalidated(reason), c)
            }
            Ok((SlotSnapshot::Sample(update), c)) => {
                let unchanged = cursor.server_epoch == server_epoch
                    && cursor.session_id == update.session_id
                    && cursor.sequence == update.sequence
                    && cursor.reference_space_generation == update.reference_space_generation.get()
                    && cursor.pose_time_pc_ns == update.pose_time_pc.as_nanos();
                if unchanged {
                    report.unchanged = report.unchanged.saturating_add(1);
                    (PoseReplyState::Unchanged(update), c)
                } else {
                    report.updated = report.updated.saturating_add(1);
                    (PoseReplyState::Updated(update), c)
                }
            }
            Err(SlotError::Busy | SlotError::Poisoned) => {
                report.busy = report.busy.saturating_add(1);
                (
                    PoseReplyState::Busy,
                    [TouchPlusControllerState::DISCONNECTED; 2],
                )
            }
            Err(SlotError::InvalidSample) => unreachable!(),
        };

        let encoded = encode_v2_response(PoseV2Reply {
            head: PoseReply {
                server_epoch,
                state: head_state,
            },
            left: controllers[0],
            right: controllers[1],
        });
        let w_timeout = stream.write_timeout()?;
        write_fixed(&mut stream, &encoded, Instant::now(), w_timeout)?;
        let _ = stream.set_write_timeout(w_timeout);
    }
}

/// Owner-only listener binding helper shared with `PoseIpcListener` semantics.
pub fn bind_v2_listener(path: impl AsRef<Path>) -> io::Result<UnixListener> {
    crate::connect::validate_private_parent(path.as_ref())?;
    let listener = UnixListener::bind(path.as_ref())?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn encode_v2_request(request: PoseV2RequestKind) -> [u8; REQUEST_V2_LEN] {
    let mut bytes = [0; REQUEST_V2_LEN];
    bytes[..4].copy_from_slice(MAGIC);
    put_u16(&mut bytes, 4, PROTOCOL_VERSION_V2);
    put_u16(&mut bytes, 6, REQUEST_V2_LEN as u16);
    match request {
        PoseV2RequestKind::GetLatest(cursor) => {
            bytes[8] = REQUEST_GET_LATEST;
            encode_cursor(&mut bytes, 12, cursor);
        }
        PoseV2RequestKind::SendHaptic { cursor, cmd } => {
            bytes[8] = REQUEST_SEND_HAPTIC;
            encode_cursor(&mut bytes, 12, cursor);
            bytes[60] = cmd.controller;
            put_u32(&mut bytes, 64, cmd.start_offset_s.to_bits());
            put_u32(&mut bytes, 68, cmd.duration_s.to_bits());
            put_u32(&mut bytes, 72, cmd.frequency_hz.to_bits());
            put_u32(&mut bytes, 76, cmd.amplitude.to_bits());
        }
    }
    bytes
}

fn decode_v2_request(bytes: &[u8; REQUEST_V2_LEN]) -> io::Result<PoseV2RequestKind> {
    if &bytes[..4] != MAGIC
        || get_u16(bytes, 4) != PROTOCOL_VERSION_V2
        || usize::from(get_u16(bytes, 6)) != REQUEST_V2_LEN
        || !is_zero(&bytes[9..12])
    {
        return Err(invalid_data("invalid pose v2 IPC request header"));
    }
    let cursor = decode_cursor(bytes, 12)?;
    match bytes[8] {
        REQUEST_GET_LATEST if is_zero(&bytes[60..]) => Ok(PoseV2RequestKind::GetLatest(cursor)),
        REQUEST_SEND_HAPTIC if is_zero(&bytes[61..64]) => {
            let cmd = HapticPulseCmd {
                controller: bytes[60],
                start_offset_s: f32::from_bits(get_u32(bytes, 64)),
                duration_s: f32::from_bits(get_u32(bytes, 68)),
                frequency_hz: f32::from_bits(get_u32(bytes, 72)),
                amplitude: f32::from_bits(get_u32(bytes, 76)),
            };
            if !cmd.is_well_formed() {
                return Err(invalid_data("malformed haptic pulse command"));
            }
            Ok(PoseV2RequestKind::SendHaptic { cursor, cmd })
        }
        _ => Err(invalid_data("invalid pose v2 IPC request kind or padding")),
    }
}

fn encode_v2_response(reply: PoseV2Reply) -> [u8; RESPONSE_V2_LEN] {
    let mut bytes = [0; RESPONSE_V2_LEN];
    let prefix =
        encode_response_with_version(reply.head, PROTOCOL_VERSION_V2, RESPONSE_V2_LEN as u16);
    bytes[..RESPONSE_LEN].copy_from_slice(&prefix);
    encode_controller(
        &mut bytes[RESPONSE_LEN..RESPONSE_LEN + CONTROLLER_WIRE_LEN],
        reply.left,
    );
    encode_controller(
        &mut bytes[RESPONSE_LEN + CONTROLLER_WIRE_LEN..RESPONSE_V2_LEN],
        reply.right,
    );
    bytes
}

fn decode_v2_response(bytes: &[u8; RESPONSE_V2_LEN]) -> io::Result<PoseV2Reply> {
    let head = decode_response_prefix(bytes, PROTOCOL_VERSION_V2, RESPONSE_V2_LEN)?;
    let left = decode_controller(&bytes[RESPONSE_LEN..RESPONSE_LEN + CONTROLLER_WIRE_LEN])?;
    let right = decode_controller(&bytes[RESPONSE_LEN + CONTROLLER_WIRE_LEN..RESPONSE_V2_LEN])?;
    Ok(PoseV2Reply { head, left, right })
}

fn encode_controller(dst: &mut [u8], ctrl: TouchPlusControllerState) {
    dst[0] = u8::from(ctrl.connected);
    dst[1] = 0;
    put_u16(dst, 2, encode_validity(ctrl.sample));
    put_u64(dst, 4, ctrl.buttons_pressed);
    put_u64(dst, 12, ctrl.buttons_touched);
    put_u32(dst, 20, ctrl.trigger.to_bits());
    put_u32(dst, 24, ctrl.grip.to_bits());
    put_u32(dst, 28, ctrl.thumbstick[0].to_bits());
    put_u32(dst, 32, ctrl.thumbstick[1].to_bits());
    encode_pose_floats(dst, 36, ctrl.sample.pose);
}

fn decode_controller(src: &[u8]) -> io::Result<TouchPlusControllerState> {
    if src[0] > 1 || src[1] != 0 {
        return Err(invalid_data("invalid controller header"));
    }
    let connected = src[0] == 1;
    let validity = get_u16(src, 2);
    let sample = decode_pose_sample(src, validity, 36)?;
    let ctrl = TouchPlusControllerState {
        connected,
        sample,
        buttons_pressed: get_u64(src, 4),
        buttons_touched: get_u64(src, 12),
        trigger: f32::from_bits(get_u32(src, 20)),
        grip: f32::from_bits(get_u32(src, 24)),
        thumbstick: [
            f32::from_bits(get_u32(src, 28)),
            f32::from_bits(get_u32(src, 32)),
        ],
    };
    if !ctrl.is_well_formed() {
        return Err(invalid_data("malformed controller snapshot"));
    }
    Ok(ctrl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PoseSource;
    use snail_core::{
        ClockDomain, DurationNs, PoseComponentState, ReferenceSpaceGeneration, SessionId,
        TimestampNs,
    };
    use std::sync::Arc;

    #[test]
    fn head_history_finds_poses_the_consumer_never_sampled() {
        let slot = LatestPoseInputSlot::default();
        assert!(slot.head_pose_by_sequence(1).is_none());
        for seq in 1..=5 {
            slot.try_publish_head(sample_head_update(seq)).unwrap();
        }
        // The latest-only slot holds sequence 5; the game may have used 3.
        assert_eq!(slot.head_pose_by_sequence(3).unwrap().sequence, 3);
        assert!(slot.head_pose_by_sequence(9).is_none());
        // Old entries are evicted after HEAD_HISTORY_LEN publishes.
        for seq in 6..(6 + HEAD_HISTORY_LEN as u32) {
            slot.try_publish_head(sample_head_update(seq)).unwrap();
        }
        assert!(slot.head_pose_by_sequence(3).is_none());
        assert!(slot
            .head_pose_by_sequence(6 + HEAD_HISTORY_LEN as u32 - 1)
            .is_some());
        slot.invalidate(InvalidationReason::SessionEnded);
        assert!(slot.head_pose_by_sequence(10).is_none());
        // Publishing a new session isolates lookups from prior sessions even
        // without an explicit invalidate() in between.
        let mut s1 = sample_head_update(3);
        s1.session_id = SessionId::new(100);
        slot.try_publish_head(s1).unwrap();
        assert_eq!(slot.head_pose_by_sequence(3).unwrap().session_id, SessionId::new(100));
        let mut s2 = sample_head_update(1);
        s2.session_id = SessionId::new(200);
        slot.try_publish_head(s2).unwrap();
        assert!(slot.head_pose_by_sequence(3).is_none());
        assert_eq!(slot.head_pose_by_sequence(1).unwrap().session_id, SessionId::new(200));
    }

    fn sample_head_update(seq: u32) -> PoseUpdate {
        PoseUpdate {
            source: PoseSource::SyntheticAppSpace,
            source_space_id: 1,
            session_id: SessionId::new(42),
            sequence: seq,
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            clock_mapping_revision: 1,
            spatial_transform_revision: 1,
            observed_at_headset: TimestampNs::new(ClockDomain::Headset, 1_000),
            pose_time_headset: TimestampNs::new(ClockDomain::Headset, 2_000),
            target_display_time_headset: TimestampNs::new(ClockDomain::Headset, 12_000),
            received_at_pc: TimestampNs::new(ClockDomain::Pc, 10_000),
            observed_at_pc: TimestampNs::new(ClockDomain::Pc, 10_100),
            pose_time_pc: TimestampNs::new(ClockDomain::Pc, 11_000),
            target_display_time_pc: TimestampNs::new(ClockDomain::Pc, 22_000),
            mapping_uncertainty: DurationNs::new(100_000),
            head: PoseSample {
                pose: Pose::IDENTITY,
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: true,
                    angular_velocity_valid: true,
                },
                predicted: false,
            },
        }
    }

    #[test]
    fn v2_roundtrips_head_controllers_and_haptic_commands() {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let slot = Arc::new(LatestPoseInputSlot::default());
        let epoch = ServerEpoch::from_u128(99);
        let stop = Arc::new(AtomicBool::new(false));

        let left = TouchPlusControllerState {
            connected: true,
            sample: PoseSample {
                pose: Pose {
                    position: [-0.2, 1.1, -0.35],
                    ..Pose::IDENTITY
                },
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            },
            buttons_pressed: touch_plus_buttons::X | touch_plus_buttons::TRIGGER_CLICK,
            buttons_touched: touch_plus_buttons::THUMBREST,
            trigger: 0.85,
            grip: 0.25,
            thumbstick: [0.4, -0.6],
        };
        let right = TouchPlusControllerState::DISCONNECTED;
        slot.try_publish_head(sample_head_update(7)).unwrap();
        slot.try_publish_controllers(left, right).unwrap();

        let srv_slot = slot.clone();
        let srv_stop = stop.clone();
        let srv = std::thread::spawn(move || {
            serve_v2_connection_until(server_sock, epoch, &srv_slot, &srv_stop)
        });

        let mut client = PoseV2Client {
            stream: client_sock,
        };
        let reply = client
            .request_latest_timeout(PoseCursor::EMPTY, Duration::from_secs(1))
            .unwrap();
        assert_eq!(reply.head.server_epoch, epoch);
        assert!(matches!(reply.head.state, PoseReplyState::Updated(_)));
        assert_eq!(reply.left, left);
        assert_eq!(reply.right, right);

        let haptic = HapticPulseCmd {
            controller: 0,
            start_offset_s: 0.0,
            duration_s: 0.05,
            frequency_hz: 160.0,
            amplitude: 0.75,
        };
        let cursor = PoseCursor::EMPTY.after(reply.head);
        let reply2 = client
            .send_haptic_timeout(cursor, haptic, Duration::from_secs(1))
            .unwrap();
        assert!(matches!(reply2.head.state, PoseReplyState::Unchanged(_)));
        assert_eq!(slot.try_pop_haptic().unwrap(), Some(haptic));
        assert_eq!(slot.try_pop_haptic().unwrap(), None);

        drop(client);
        let report = srv.join().unwrap().unwrap();
        assert_eq!(report.updated, 1);
        assert_eq!(report.unchanged, 1);
    }

    #[test]
    fn haptic_ring_is_bounded_and_drops_oldest_on_overflow() {
        let slot = LatestPoseInputSlot::default();
        for i in 0..(MAX_HAPTIC_COMMANDS + 3) {
            slot.try_push_haptic(HapticPulseCmd {
                controller: 1,
                start_offset_s: 0.0,
                duration_s: (i as f32) + 1.0,
                frequency_hz: 120.0,
                amplitude: 0.5,
            })
            .unwrap();
        }
        let first = slot.try_pop_haptic().unwrap().unwrap();
        assert_eq!(first.duration_s, 4.0);
    }
}
