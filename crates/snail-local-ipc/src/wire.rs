use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use snail_core::{
    ClockDomain, DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity,
    ReferenceSpaceGeneration, SessionId, TimestampNs,
};

use crate::model::{InvalidationReason, PoseSource, PoseUpdate};
use crate::{PROTOCOL_VERSION, REQUEST_LEN, RESPONSE_LEN};

const MAGIC: &[u8; 4] = b"SXPI";
const REQUEST_GET_LATEST: u8 = 1;
const STATUS_UPDATED: u8 = 1;
const STATUS_UNCHANGED: u8 = 2;
const STATUS_NO_SAMPLE: u8 = 3;
const STATUS_INVALIDATED: u8 = 4;
const STATUS_BUSY: u8 = 5;

/// Nonzero identity for one local IPC server process lifetime.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ServerEpoch([u8; 16]);

impl ServerEpoch {
    /// Reserved empty cursor epoch; never used by a listening server.
    pub const EMPTY: Self = Self([0; 16]);

    /// Creates an epoch from its wire representation.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Creates an epoch from a numeric value, primarily for deterministic tests.
    pub const fn from_u128(value: u128) -> Self {
        Self(value.to_le_bytes())
    }

    /// Generates an unpredictable, nonzero epoch for a server process.
    pub fn generate() -> io::Result<Self> {
        loop {
            let mut bytes = [0; 16];
            File::open("/dev/urandom")?.read_exact(&mut bytes)?;
            if bytes.iter().any(|byte| *byte != 0) {
                return Ok(Self(bytes));
            }
        }
    }

    /// Returns the fixed-size wire value.
    pub const fn as_bytes(self) -> [u8; 16] {
        self.0
    }

    pub fn is_empty(self) -> bool {
        self.0 == [0; 16]
    }

    pub(crate) fn from_response(bytes: [u8; 16]) -> io::Result<Self> {
        if bytes.iter().all(|byte| *byte == 0) {
            return Err(invalid_data("server epoch must be nonzero"));
        }
        Ok(Self(bytes))
    }
}

/// Last pose identity acknowledged by a consumer. Empty means first request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoseCursor {
    pub server_epoch: ServerEpoch,
    pub session_id: SessionId,
    pub sequence: u32,
    pub reference_space_generation: u32,
    pub pose_time_pc_ns: u64,
}

impl PoseCursor {
    pub const EMPTY: Self = Self {
        server_epoch: ServerEpoch::EMPTY,
        session_id: SessionId::new(0),
        sequence: 0,
        reference_space_generation: 0,
        pose_time_pc_ns: 0,
    };

    pub fn after(self, response: PoseReply) -> Self {
        match response.state {
            PoseReplyState::Updated(update) | PoseReplyState::Unchanged(update) => Self {
                server_epoch: response.server_epoch,
                session_id: update.session_id,
                sequence: update.sequence,
                reference_space_generation: update.reference_space_generation.get(),
                pose_time_pc_ns: update.pose_time_pc.as_nanos(),
            },
            PoseReplyState::NoSample | PoseReplyState::Invalidated(_) | PoseReplyState::Busy => {
                Self {
                    server_epoch: response.server_epoch,
                    ..Self::EMPTY
                }
            }
        }
    }
}

/// Result of one `GET_LATEST` request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoseReply {
    pub server_epoch: ServerEpoch,
    pub state: PoseReplyState,
}

/// Status of the newest-only pose slot at the instant of a request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PoseReplyState {
    Updated(PoseUpdate),
    Unchanged(PoseUpdate),
    NoSample,
    Invalidated(InvalidationReason),
    Busy,
}

/// One Unix-stream client. `request_latest` is synchronous by design and must
/// only be called from a background worker, never an OpenXR frame callback.
pub struct PoseClient {
    stream: UnixStream,
}

impl PoseClient {
    /// Connects with a finite deadline and verifies Linux same-user credentials.
    /// This method belongs on the IPC worker, never on a frame callback.
    pub fn connect_timeout(path: impl AsRef<Path>, timeout: Duration) -> io::Result<Self> {
        Ok(Self {
            stream: crate::connect::connect_timeout(path.as_ref(), timeout)?,
        })
    }

    pub fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            stream: UnixStream::connect(path)?,
        })
    }

    pub fn from_stream(stream: UnixStream) -> Self {
        Self { stream }
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }

    /// Requests one current snapshot and waits for its fixed-size response.
    pub fn request_latest(&mut self, cursor: PoseCursor) -> io::Result<PoseReply> {
        let request = encode_request(cursor);
        self.stream.write_all(&request)?;
        let mut response = [0; RESPONSE_LEN];
        self.stream.read_exact(&mut response)?;
        decode_response(&response)
    }

    /// Bounds the complete write+read exchange, including a peer that trickles
    /// partial bytes. On error the caller must discard this stream's framing.
    pub fn request_latest_timeout(
        &mut self,
        cursor: PoseCursor,
        timeout: Duration,
    ) -> io::Result<PoseReply> {
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "exchange timeout is zero",
            ));
        }
        let original_read = self.stream.read_timeout()?;
        let original_write = self.stream.write_timeout()?;
        let started = Instant::now();
        let result = (|| {
            write_fixed(
                &mut self.stream,
                &encode_request(cursor),
                started,
                Some(timeout),
            )?;
            let mut response = [0; RESPONSE_LEN];
            read_fixed(
                &mut self.stream,
                &mut response,
                started,
                Some(timeout),
                false,
            )?;
            remaining(started, Some(timeout))?;
            decode_response(&response)
        })();
        self.stream.set_read_timeout(original_read)?;
        self.stream.set_write_timeout(original_write)?;
        result
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PoseRequest {
    pub cursor: PoseCursor,
}

pub(crate) fn read_request(stream: &mut UnixStream) -> io::Result<Option<PoseRequest>> {
    let mut bytes = [0; REQUEST_LEN];
    let timeout = stream.read_timeout()?;
    let result = read_fixed(stream, &mut bytes, Instant::now(), timeout, true);
    stream.set_read_timeout(timeout)?;
    if !result? {
        return Ok(None);
    }
    decode_request(&bytes).map(Some)
}

pub(crate) fn write_reply(stream: &mut UnixStream, reply: PoseReply) -> io::Result<()> {
    let timeout = stream.write_timeout()?;
    let result = write_fixed(stream, &encode_response(reply), Instant::now(), timeout);
    stream.set_write_timeout(timeout)?;
    result
}

pub(crate) fn remaining(
    started: Instant,
    timeout: Option<Duration>,
) -> io::Result<Option<Duration>> {
    timeout
        .map(|timeout| {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "pose IPC frame deadline expired",
                ))
            } else {
                Ok(remaining)
            }
        })
        .transpose()
}

pub(crate) fn read_fixed(
    stream: &mut UnixStream,
    bytes: &mut [u8],
    started: Instant,
    timeout: Option<Duration>,
    clean_eof: bool,
) -> io::Result<bool> {
    let mut offset = 0;
    while offset < bytes.len() {
        stream.set_read_timeout(remaining(started, timeout)?)?;
        match stream.read(&mut bytes[offset..]) {
            Ok(0) if offset == 0 && clean_eof => return Ok(false),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated pose IPC frame",
                ))
            }
            Ok(count) => offset += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    remaining(started, timeout)?;
    Ok(true)
}

pub(crate) fn write_fixed(
    stream: &mut UnixStream,
    bytes: &[u8],
    started: Instant,
    timeout: Option<Duration>,
) -> io::Result<()> {
    let mut offset = 0;
    while offset < bytes.len() {
        stream.set_write_timeout(remaining(started, timeout)?)?;
        match stream.write(&bytes[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "pose IPC write made no progress",
                ))
            }
            Ok(count) => offset += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    remaining(started, timeout)?;
    Ok(())
}

pub(crate) fn encode_cursor(bytes: &mut [u8], offset: usize, cursor: PoseCursor) {
    bytes[offset..offset + 16].copy_from_slice(&cursor.server_epoch.0);
    put_u128(bytes, offset + 16, cursor.session_id.get());
    put_u32(bytes, offset + 32, cursor.sequence);
    put_u32(bytes, offset + 36, cursor.reference_space_generation);
    put_u64(bytes, offset + 40, cursor.pose_time_pc_ns);
}

pub(crate) fn decode_cursor(bytes: &[u8], offset: usize) -> io::Result<PoseCursor> {
    let mut epoch = [0; 16];
    epoch.copy_from_slice(&bytes[offset..offset + 16]);
    let cursor = PoseCursor {
        server_epoch: ServerEpoch(epoch),
        session_id: SessionId::new(get_u128(bytes, offset + 16)),
        sequence: get_u32(bytes, offset + 32),
        reference_space_generation: get_u32(bytes, offset + 36),
        pose_time_pc_ns: get_u64(bytes, offset + 40),
    };
    if (cursor.server_epoch.is_empty()
        && (cursor.session_id.get() != 0
            || cursor.sequence != 0
            || cursor.reference_space_generation != 0
            || cursor.pose_time_pc_ns != 0))
        || (cursor.session_id.get() == 0
            && (cursor.sequence != 0
                || cursor.reference_space_generation != 0
                || cursor.pose_time_pc_ns != 0))
        || (cursor.session_id.get() != 0
            && (cursor.server_epoch.is_empty() || cursor.reference_space_generation == 0))
    {
        return Err(invalid_data("empty pose IPC cursor has nonempty identity"));
    }
    Ok(cursor)
}

fn encode_request(cursor: PoseCursor) -> [u8; REQUEST_LEN] {
    let mut bytes = [0; REQUEST_LEN];
    bytes[..4].copy_from_slice(MAGIC);
    put_u16(&mut bytes, 4, PROTOCOL_VERSION);
    put_u16(&mut bytes, 6, REQUEST_LEN as u16);
    bytes[8] = REQUEST_GET_LATEST;
    encode_cursor(&mut bytes, 12, cursor);
    bytes
}

fn decode_request(bytes: &[u8; REQUEST_LEN]) -> io::Result<PoseRequest> {
    if &bytes[..4] != MAGIC
        || get_u16(bytes, 4) != PROTOCOL_VERSION
        || usize::from(get_u16(bytes, 6)) != REQUEST_LEN
        || bytes[8] != REQUEST_GET_LATEST
        || bytes[9..12].iter().any(|byte| *byte != 0)
    {
        return Err(invalid_data("invalid pose IPC request header"));
    }
    Ok(PoseRequest {
        cursor: decode_cursor(bytes, 12)?,
    })
}

pub(crate) fn encode_response_with_version(
    reply: PoseReply,
    version: u16,
    total_len: u16,
) -> [u8; RESPONSE_LEN] {
    let mut bytes = [0; RESPONSE_LEN];
    bytes[..4].copy_from_slice(MAGIC);
    put_u16(&mut bytes, 4, version);
    put_u16(&mut bytes, 6, total_len);
    bytes[12..28].copy_from_slice(&reply.server_epoch.0);

    match reply.state {
        PoseReplyState::Updated(update) => {
            bytes[8] = STATUS_UPDATED;
            encode_update(&mut bytes, update);
        }
        PoseReplyState::Unchanged(update) => {
            bytes[8] = STATUS_UNCHANGED;
            encode_update(&mut bytes, update);
        }
        PoseReplyState::NoSample => bytes[8] = STATUS_NO_SAMPLE,
        PoseReplyState::Invalidated(reason) => {
            bytes[8] = STATUS_INVALIDATED;
            bytes[9] = reason as u8;
        }
        PoseReplyState::Busy => bytes[8] = STATUS_BUSY,
    }
    bytes
}

fn encode_response(reply: PoseReply) -> [u8; RESPONSE_LEN] {
    encode_response_with_version(reply, PROTOCOL_VERSION, RESPONSE_LEN as u16)
}

pub(crate) fn decode_response_prefix(
    bytes: &[u8],
    expected_version: u16,
    expected_total_len: usize,
) -> io::Result<PoseReply> {
    if bytes.len() < RESPONSE_LEN
        || &bytes[..4] != MAGIC
        || get_u16(bytes, 4) != expected_version
        || usize::from(get_u16(bytes, 6)) != expected_total_len
    {
        return Err(invalid_data("invalid pose IPC response header"));
    }
    let prefix: &[u8; RESPONSE_LEN] = bytes[..RESPONSE_LEN]
        .try_into()
        .expect("fixed response prefix");
    let mut epoch_bytes = [0; 16];
    epoch_bytes.copy_from_slice(&prefix[12..28]);
    let server_epoch = ServerEpoch::from_response(epoch_bytes)?;

    let state = match prefix[8] {
        STATUS_UPDATED => PoseReplyState::Updated(decode_update(prefix)?),
        STATUS_UNCHANGED => PoseReplyState::Unchanged(decode_update(prefix)?),
        STATUS_NO_SAMPLE if is_zero(&prefix[9..12]) && is_zero(&prefix[28..]) => {
            PoseReplyState::NoSample
        }
        STATUS_INVALIDATED if is_zero(&prefix[10..12]) && is_zero(&prefix[28..]) => {
            PoseReplyState::Invalidated(
                InvalidationReason::from_wire(prefix[9])
                    .ok_or_else(|| invalid_data("invalid pose IPC invalidation reason"))?,
            )
        }
        STATUS_BUSY if is_zero(&prefix[9..12]) && is_zero(&prefix[28..]) => PoseReplyState::Busy,
        _ => return Err(invalid_data("invalid pose IPC response state")),
    };
    Ok(PoseReply {
        server_epoch,
        state,
    })
}

fn decode_response(bytes: &[u8; RESPONSE_LEN]) -> io::Result<PoseReply> {
    decode_response_prefix(bytes, PROTOCOL_VERSION, RESPONSE_LEN)
}

fn encode_update(bytes: &mut [u8; RESPONSE_LEN], update: PoseUpdate) {
    bytes[9] = update.source as u8;
    put_u16(bytes, 10, encode_validity(update.head));
    put_u128(bytes, 28, update.session_id.get());
    put_u32(bytes, 44, update.sequence);
    put_u32(bytes, 48, update.reference_space_generation.get());
    put_u64(bytes, 52, update.clock_mapping_revision);
    put_u64(bytes, 60, update.spatial_transform_revision);
    put_u64(bytes, 68, update.observed_at_headset.as_nanos());
    put_u64(bytes, 76, update.pose_time_headset.as_nanos());
    put_u64(bytes, 84, update.target_display_time_headset.as_nanos());
    put_u64(bytes, 92, update.received_at_pc.as_nanos());
    put_u64(bytes, 100, update.observed_at_pc.as_nanos());
    put_u64(bytes, 108, update.pose_time_pc.as_nanos());
    put_u64(bytes, 116, update.target_display_time_pc.as_nanos());
    put_u64(bytes, 124, update.mapping_uncertainty.as_nanos());
    put_u64(bytes, 132, update.source_space_id);

    encode_pose_floats(bytes, 140, update.head.pose);
}

fn decode_update(bytes: &[u8; RESPONSE_LEN]) -> io::Result<PoseUpdate> {
    let source =
        PoseSource::from_wire(bytes[9]).ok_or_else(|| invalid_data("invalid pose IPC source"))?;
    let head = decode_pose(bytes)?;
    let update = PoseUpdate {
        source,
        source_space_id: get_u64(bytes, 132),
        session_id: SessionId::new(get_u128(bytes, 28)),
        sequence: get_u32(bytes, 44),
        reference_space_generation: ReferenceSpaceGeneration::new(get_u32(bytes, 48))
            .ok_or_else(|| invalid_data("zero reference-space generation"))?,
        clock_mapping_revision: get_u64(bytes, 52),
        spatial_transform_revision: get_u64(bytes, 60),
        observed_at_headset: TimestampNs::new(ClockDomain::Headset, get_u64(bytes, 68)),
        pose_time_headset: TimestampNs::new(ClockDomain::Headset, get_u64(bytes, 76)),
        target_display_time_headset: TimestampNs::new(ClockDomain::Headset, get_u64(bytes, 84)),
        received_at_pc: TimestampNs::new(ClockDomain::Pc, get_u64(bytes, 92)),
        observed_at_pc: TimestampNs::new(ClockDomain::Pc, get_u64(bytes, 100)),
        pose_time_pc: TimestampNs::new(ClockDomain::Pc, get_u64(bytes, 108)),
        target_display_time_pc: TimestampNs::new(ClockDomain::Pc, get_u64(bytes, 116)),
        mapping_uncertainty: DurationNs::new(get_u64(bytes, 124)),
        head,
    };
    if !update.is_well_formed() {
        return Err(invalid_data("malformed pose IPC sample"));
    }
    Ok(update)
}

pub(crate) fn encode_validity(sample: PoseSample) -> u16 {
    let position = component_state(sample.validity.position);
    let orientation = component_state(sample.validity.orientation);
    u16::from(position)
        | (u16::from(orientation) << 2)
        | (u16::from(sample.validity.linear_velocity_valid) << 4)
        | (u16::from(sample.validity.angular_velocity_valid) << 5)
        | (u16::from(sample.predicted) << 6)
}

pub(crate) fn encode_pose_floats(bytes: &mut [u8], mut offset: usize, pose: Pose) {
    for value in pose
        .position
        .into_iter()
        .chain(pose.orientation)
        .chain(pose.linear_velocity)
        .chain(pose.angular_velocity)
    {
        put_u32(bytes, offset, value.to_bits());
        offset += 4;
    }
}

pub(crate) fn decode_pose_sample(
    bytes: &[u8],
    validity: u16,
    offset: usize,
) -> io::Result<PoseSample> {
    if validity & !0x7f != 0 {
        return Err(invalid_data("pose IPC validity has reserved bits set"));
    }
    let position = decode_component_state((validity & 0x3) as u8)?;
    let orientation = decode_component_state(((validity >> 2) & 0x3) as u8)?;
    let mut values = [0.0_f32; 13];
    for (index, value) in values.iter_mut().enumerate() {
        *value = f32::from_bits(get_u32(bytes, offset + index * 4));
    }
    let pose = Pose {
        position: [values[0], values[1], values[2]],
        orientation: [values[3], values[4], values[5], values[6]],
        linear_velocity: [values[7], values[8], values[9]],
        angular_velocity: [values[10], values[11], values[12]],
    };
    let sample = PoseSample {
        pose,
        validity: PoseValidity {
            position,
            orientation,
            linear_velocity_valid: validity & (1 << 4) != 0,
            angular_velocity_valid: validity & (1 << 5) != 0,
        },
        predicted: validity & (1 << 6) != 0,
    };
    if !sample.pose.is_finite() {
        return Err(invalid_data("pose IPC pose contains non-finite components"));
    }
    Ok(sample)
}

fn decode_pose(bytes: &[u8; RESPONSE_LEN]) -> io::Result<PoseSample> {
    decode_pose_sample(bytes, get_u16(bytes, 10), 140)
}

const fn component_state(state: PoseComponentState) -> u8 {
    match state {
        PoseComponentState::Invalid => 0,
        PoseComponentState::Valid => 1,
        PoseComponentState::Tracked => 2,
    }
}

fn decode_component_state(value: u8) -> io::Result<PoseComponentState> {
    match value {
        0 => Ok(PoseComponentState::Invalid),
        1 => Ok(PoseComponentState::Valid),
        2 => Ok(PoseComponentState::Tracked),
        _ => Err(invalid_data("invalid pose IPC component state")),
    }
}

pub(crate) fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_u128(bytes: &mut [u8], offset: usize, value: u128) {
    bytes[offset..offset + 16].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn get_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().expect("fixed field"))
}

pub(crate) fn get_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("fixed field"))
}

pub(crate) fn get_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("fixed field"))
}

pub(crate) fn get_u128(bytes: &[u8], offset: usize) -> u128 {
    u128::from_le_bytes(bytes[offset..offset + 16].try_into().expect("fixed field"))
}

pub(crate) fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| *byte == 0)
}

pub(crate) fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    #[test]
    fn exchange_deadline_is_not_extended_by_trickled_response_bytes() {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};
        let (client, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
        let thread = std::thread::spawn(move || {
            let mut request = [0; crate::REQUEST_LEN];
            server.read_exact(&mut request).unwrap();
            let reply = super::encode_response(super::PoseReply {
                server_epoch: super::ServerEpoch::from_u128(1),
                state: super::PoseReplyState::NoSample,
            });
            for byte in reply {
                if server.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let mut client = super::PoseClient::from_stream(client);
        let started = Instant::now();
        let error = client
            .request_latest_timeout(super::PoseCursor::EMPTY, Duration::from_millis(30))
            .unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ));
        assert!(started.elapsed() < Duration::from_millis(250));
        drop(client);
        thread.join().unwrap();
    }

    use std::io;

    use snail_core::{
        ClockDomain, DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity,
        ReferenceSpaceGeneration, SessionId, TimestampNs,
    };

    use crate::{InvalidationReason, PoseSource, PoseUpdate};

    use super::{
        decode_response, encode_response, PoseReply, PoseReplyState, ServerEpoch, RESPONSE_LEN,
    };

    fn sample() -> PoseUpdate {
        let pc = TimestampNs::new(ClockDomain::Pc, 900);
        let headset = TimestampNs::new(ClockDomain::Headset, 700);
        PoseUpdate {
            source: PoseSource::SyntheticAppSpace,
            source_space_id: 3,
            session_id: SessionId::new(4),
            sequence: 5,
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            clock_mapping_revision: 6,
            spatial_transform_revision: 7,
            observed_at_headset: headset,
            pose_time_headset: TimestampNs::new(ClockDomain::Headset, 710),
            target_display_time_headset: TimestampNs::new(ClockDomain::Headset, 720),
            received_at_pc: pc,
            observed_at_pc: TimestampNs::new(ClockDomain::Pc, 890),
            pose_time_pc: TimestampNs::new(ClockDomain::Pc, 910),
            target_display_time_pc: TimestampNs::new(ClockDomain::Pc, 920),
            mapping_uncertainty: DurationNs::new(11),
            head: PoseSample {
                pose: Pose::IDENTITY,
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: true,
                    angular_velocity_valid: false,
                },
                predicted: true,
            },
        }
    }

    #[test]
    fn fixed_response_round_trips_pose_provenance_and_validity() {
        let response = PoseReply {
            server_epoch: ServerEpoch::from_u128(9),
            state: PoseReplyState::Updated(sample()),
        };
        let bytes = encode_response(response);
        assert_eq!(bytes.len(), RESPONSE_LEN);
        assert_eq!(decode_response(&bytes).unwrap(), response);
    }

    #[test]
    fn the_long_hold_marker_survives_the_wire() {
        let mut update = sample();
        update.head.mark_long_hold();
        let response = PoseReply {
            server_epoch: ServerEpoch::from_u128(9),
            state: PoseReplyState::Updated(update),
        };
        let PoseReplyState::Updated(decoded) =
            decode_response(&encode_response(response)).unwrap().state
        else {
            panic!("updated");
        };
        assert!(decoded.head.is_long_hold());
    }

    #[test]
    fn invalidation_is_encoded_without_a_stale_pose_payload() {
        let response = PoseReply {
            server_epoch: ServerEpoch::from_u128(9),
            state: PoseReplyState::Invalidated(InvalidationReason::ReferenceSpaceChanged),
        };
        let bytes = encode_response(response);
        assert_eq!(decode_response(&bytes).unwrap(), response);
    }

    #[test]
    fn unknown_versions_and_reserved_data_are_rejected() {
        let mut bytes = encode_response(PoseReply {
            server_epoch: ServerEpoch::from_u128(9),
            state: PoseReplyState::Updated(sample()),
        });
        bytes[4] = 2;
        assert_eq!(
            decode_response(&bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut bytes = encode_response(PoseReply {
            server_epoch: ServerEpoch::from_u128(9),
            state: PoseReplyState::Updated(sample()),
        });
        bytes[11] |= 0x80;
        assert_eq!(
            decode_response(&bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn request_round_trips_cursor_and_rejects_bad_header() {
        let cursor = super::PoseCursor {
            server_epoch: ServerEpoch::from_u128(9),
            session_id: SessionId::new(4),
            sequence: 5,
            reference_space_generation: 1,
            pose_time_pc_ns: 910,
        };
        let bytes = super::encode_request(cursor);
        assert_eq!(super::decode_request(&bytes).unwrap().cursor, cursor);

        let mut bytes = super::encode_request(cursor);
        bytes[9] = 1;
        assert_eq!(
            super::decode_request(&bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
