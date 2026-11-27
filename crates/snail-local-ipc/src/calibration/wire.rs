use super::{
    BoundTracking, CalibrationOffer, CalibrationReply, CalibrationRequest, PROFILE_VERSION,
};
use crate::ServerEpoch;
use snail_core::{
    ClockDomain, ControllerPoseSample, DurationNs, Pose, ReferenceSpaceGeneration, SessionId,
    TimestampNs, TrackingSnapshot,
};
use snail_protocol::{
    decode_message, encode_message, ControllerState, Envelope, Message, ProtocolVersion, Sequence,
    TrackingPacket, PROTOCOL_MAJOR, PROTOCOL_MINOR,
};
use snail_runtime::{AppAnchor, AppSpaceBinding, RuntimeTracking, SourceSpaceBinding};
use std::io;

pub const REQUEST_LEN: usize = 64;
pub const RESPONSE_LEN: usize = 1024;
const MAGIC: &[u8; 4] = b"SXCA";
const BOUND_LEN: usize = 388; // 100 metadata + 32 header + 256 maximum tracking.
const OFFER_BOUND: usize = 132;
const LATEST: usize = OFFER_BOUND + BOUND_LEN;
const USED: usize = LATEST + BOUND_LEN;

fn bad(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| *b == 0)
}
fn u16_at(b: &[u8], p: usize) -> u16 {
    u16::from_le_bytes([b[p], b[p + 1]])
}
fn u32_at(b: &[u8], p: usize) -> u32 {
    u32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]])
}
fn u64_at(b: &[u8], p: usize) -> u64 {
    let mut v = [0; 8];
    v.copy_from_slice(&b[p..p + 8]);
    u64::from_le_bytes(v)
}
fn u128_at(b: &[u8], p: usize) -> u128 {
    let mut v = [0; 16];
    v.copy_from_slice(&b[p..p + 16]);
    u128::from_le_bytes(v)
}
fn put64(b: &mut [u8], p: usize, n: u64) {
    b[p..p + 8].copy_from_slice(&n.to_le_bytes());
}
fn put128(b: &mut [u8], p: usize, n: u128) {
    b[p..p + 16].copy_from_slice(&n.to_le_bytes());
}
fn header(b: &mut [u8], len: usize) {
    b[..4].copy_from_slice(MAGIC);
    b[4..6].copy_from_slice(&PROFILE_VERSION.to_le_bytes());
    b[6..8].copy_from_slice(&(len as u16).to_le_bytes());
}
fn check_header(b: &[u8], len: usize) -> io::Result<()> {
    if &b[..4] != MAGIC
        || u16_at(b, 4) != PROFILE_VERSION
        || usize::from(u16_at(b, 6)) != len
        || !zero(&b[9..12])
    {
        return Err(bad("invalid calibration IPC header"));
    }
    Ok(())
}
fn put_target(b: &mut [u8], p: usize, target: AppSpaceBinding) {
    put128(b, p, target.epoch);
    put64(b, p + 16, target.space_id);
    b[p + 24..p + 28].copy_from_slice(&target.generation.get().to_le_bytes());
}
fn target(b: &[u8], p: usize) -> io::Result<AppSpaceBinding> {
    let target = AppSpaceBinding {
        epoch: u128_at(b, p),
        space_id: u64_at(b, p + 16),
        generation: ReferenceSpaceGeneration::new(u32_at(b, p + 24))
            .ok_or_else(|| bad("zero target generation"))?,
    };
    if !target.is_well_formed() {
        return Err(bad("zero target binding"));
    }
    Ok(target)
}

pub fn encode_request(request: CalibrationRequest) -> io::Result<[u8; REQUEST_LEN]> {
    if !request.target.is_well_formed() {
        return Err(bad("invalid target"));
    }
    let mut b = [0; REQUEST_LEN];
    header(&mut b, REQUEST_LEN);
    b[8] = 1;
    put_target(&mut b, 12, request.target);
    put64(&mut b, 40, request.consumed_spatial_revision);
    Ok(b)
}
pub fn decode_request(b: &[u8; REQUEST_LEN]) -> io::Result<CalibrationRequest> {
    check_header(b, REQUEST_LEN)?;
    if b[8] != 1 || !zero(&b[48..]) {
        return Err(bad("invalid calibration request"));
    }
    Ok(CalibrationRequest {
        target: target(b, 12)?,
        consumed_spatial_revision: u64_at(b, 40),
    })
}

fn put_pose(b: &mut [u8], pose: Pose) -> io::Result<()> {
    let values = pose
        .position
        .into_iter()
        .chain(pose.orientation)
        .chain(pose.linear_velocity)
        .chain(pose.angular_velocity);
    for (i, value) in values.enumerate() {
        if !value.is_finite() {
            return Err(bad("nonfinite anchor pose"));
        }
        b[4 * i..4 * i + 4].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}
fn pose(b: &[u8]) -> io::Result<Pose> {
    let mut values = [0.0; 13];
    for (i, value) in values.iter_mut().enumerate() {
        *value = f32::from_bits(u32_at(b, 4 * i));
        if !value.is_finite() {
            return Err(bad("nonfinite anchor pose"));
        }
    }
    Ok(Pose {
        position: [values[0], values[1], values[2]],
        orientation: [values[3], values[4], values[5], values[6]],
        linear_velocity: [values[7], values[8], values[9]],
        angular_velocity: [values[10], values[11], values[12]],
    })
}

fn put_bound(b: &mut [u8], bound: BoundTracking) -> io::Result<()> {
    if !bound.is_well_formed() {
        return Err(bad("invalid bound tracking"));
    }
    let source = bound.source;
    let t = bound.tracking;
    put128(b, 0, source.publisher_epoch);
    put128(b, 16, source.session_id.get());
    put64(b, 32, source.space_id);
    b[40..44].copy_from_slice(&source.generation.get().to_le_bytes());
    for (i, n) in [
        t.received_at_pc.as_nanos(),
        t.observed_at_pc.as_nanos(),
        t.pose_time_pc.as_nanos(),
        t.target_display_time_pc.as_nanos(),
        t.mapping_revision,
        t.mapping_uncertainty.as_nanos(),
    ]
    .into_iter()
    .enumerate()
    {
        put64(b, 48 + 8 * i, n);
    }
    let packet = TrackingPacket {
        sequence: Sequence::new(t.sequence),
        observed_time: t.source.observed_time,
        pose_time: t.source.pose_time,
        target_display_time: t.source.target_display_time,
        reference_space_generation: Some(t.reference_space_generation().get()),
        head: t.source.head.into(),
        controllers: t.source.controllers.map(|controller| {
            controller.map(|controller| ControllerState {
                controller_id: controller.controller_id,
                tracked_pose: controller.pose.into(),
                buttons: 0,
                trigger: 0.0,
                grip: 0.0,
                thumbstick: [0.0; 2],
            })
        }),
    };
    let n = encode_message(
        &Envelope {
            version: ProtocolVersion {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
            },
            session_id: t.session_id,
            message: Message::Tracking(packet),
        },
        &mut b[100..],
    )
    .map_err(|e| bad(&e.to_string()))?;
    b[96..98].copy_from_slice(&(n as u16).to_le_bytes());
    Ok(())
}
fn bound(b: &[u8]) -> io::Result<BoundTracking> {
    let n = usize::from(u16_at(b, 96));
    if n == 0
        || n > BOUND_LEN - 100
        || !zero(&b[44..48])
        || !zero(&b[98..100])
        || !zero(&b[100 + n..])
    {
        return Err(bad("invalid tracking padding/size"));
    }
    let envelope = decode_message(&b[100..100 + n]).map_err(|e| bad(&e.to_string()))?;
    if envelope.version
        != (ProtocolVersion {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        })
    {
        return Err(bad("unsupported embedded tracking version"));
    }
    let Message::Tracking(packet) = envelope.message else {
        return Err(bad("not a tracking frame"));
    };
    // This profile carries runtime-neutral controller poses, not input actions.
    // Unsupported controller-input fields must not be silently interpreted.
    if packet.controllers.iter().flatten().any(|c| {
        c.buttons != 0
            || [c.trigger, c.grip, c.thumbstick[0], c.thumbstick[1]]
                .iter()
                .any(|v| v.to_bits() != 0)
    }) {
        return Err(bad("controller input is unsupported by this profile"));
    }
    let generation = ReferenceSpaceGeneration::new(u32_at(b, 40))
        .ok_or_else(|| bad("zero source generation"))?;
    if packet.reference_space_generation != Some(generation.get()) {
        return Err(bad("generation mismatch"));
    }
    let pc = |p| TimestampNs::new(ClockDomain::Pc, u64_at(b, p));
    let result = BoundTracking {
        source: SourceSpaceBinding {
            publisher_epoch: u128_at(b, 0),
            session_id: SessionId::new(u128_at(b, 16)),
            space_id: u64_at(b, 32),
            generation,
        },
        tracking: RuntimeTracking {
            session_id: envelope.session_id,
            sequence: packet.sequence.get(),
            source: TrackingSnapshot {
                observed_time: packet.observed_time,
                pose_time: packet.pose_time,
                target_display_time: packet.target_display_time,
                reference_space_generation: generation,
                head: packet.head.into(),
                controllers: packet.controllers.map(|controller| {
                    controller.map(|controller| ControllerPoseSample {
                        controller_id: controller.controller_id,
                        pose: controller.tracked_pose.into(),
                    })
                }),
            },
            received_at_pc: pc(48),
            observed_at_pc: pc(56),
            pose_time_pc: pc(64),
            target_display_time_pc: pc(72),
            mapping_revision: u64_at(b, 80),
            mapping_uncertainty: DurationNs::new(u64_at(b, 88)),
        },
    };
    if !result.is_well_formed() {
        return Err(bad("tracking identity mismatch"));
    }
    Ok(result)
}

pub fn encode_reply(reply: CalibrationReply) -> io::Result<[u8; RESPONSE_LEN]> {
    if reply.publisher_epoch.is_empty()
        || !reply.target.is_well_formed()
        || (reply.busy && (reply.latest.is_some() || reply.offer.is_some()))
    {
        return Err(bad("invalid calibration reply"));
    }
    let mut b = [0; RESPONSE_LEN];
    header(&mut b, RESPONSE_LEN);
    b[8] = u8::from(reply.offer.is_some())
        | (u8::from(reply.latest.is_some()) << 1)
        | (u8::from(reply.busy) << 2);
    put_target(&mut b, 12, reply.target);
    b[40..56].copy_from_slice(&reply.publisher_epoch.as_bytes());
    put64(&mut b, 56, reply.invalidation_revision);
    if let Some(offer) = reply.offer {
        if offer.target_anchor.binding != reply.target
            || offer.spatial_revision == 0
            || offer.target_anchor.pose_time_pc.domain() != ClockDomain::Pc
        {
            return Err(bad("invalid calibration offer"));
        }
        put64(&mut b, 64, offer.spatial_revision);
        put_pose(&mut b[72..124], offer.target_anchor.pose)?;
        put64(&mut b, 124, offer.target_anchor.pose_time_pc.as_nanos());
        put_bound(&mut b[OFFER_BOUND..LATEST], offer.source_anchor)?;
    }
    if let Some(latest) = reply.latest {
        put_bound(&mut b[LATEST..USED], latest)?;
    }
    // The same decoder is the canonical structural validation for both peers.
    decode_reply(&b)?;
    Ok(b)
}

pub fn decode_reply(b: &[u8; RESPONSE_LEN]) -> io::Result<CalibrationReply> {
    check_header(b, RESPONSE_LEN)?;
    if b[8] & !7 != 0 || !zero(&b[USED..]) {
        return Err(bad("invalid reply flags/padding"));
    }
    let target = target(b, 12)?;
    let mut epoch = [0; 16];
    epoch.copy_from_slice(&b[40..56]);
    let publisher_epoch = ServerEpoch::from_bytes(epoch);
    if publisher_epoch.is_empty() {
        return Err(bad("zero publisher epoch"));
    }
    let offer = if b[8] & 1 != 0 {
        let revision = u64_at(b, 64);
        if revision == 0 {
            return Err(bad("zero spatial revision"));
        }
        Some(CalibrationOffer {
            spatial_revision: revision,
            source_anchor: bound(&b[OFFER_BOUND..LATEST])?,
            target_anchor: AppAnchor {
                binding: target,
                pose: pose(&b[72..124])?,
                pose_time_pc: TimestampNs::new(ClockDomain::Pc, u64_at(b, 124)),
            },
        })
    } else {
        if !zero(&b[64..LATEST]) {
            return Err(bad("nonzero absent offer"));
        }
        None
    };
    let latest = if b[8] & 2 != 0 {
        Some(bound(&b[LATEST..USED])?)
    } else {
        if !zero(&b[LATEST..USED]) {
            return Err(bad("nonzero absent sample"));
        }
        None
    };
    let busy = b[8] & 4 != 0;
    if busy && (offer.is_some() || latest.is_some()) {
        return Err(bad("busy contains data"));
    }
    for sample in latest.into_iter().chain(offer.map(|o| o.source_anchor)) {
        if sample.source.publisher_epoch != u128::from_le_bytes(epoch) {
            return Err(bad("publisher epoch mismatch"));
        }
    }
    if let Some(offer) = offer {
        if latest.is_none_or(|latest| latest.source != offer.source_anchor.source) {
            return Err(bad("offer/latest source mismatch"));
        }
    }
    Ok(CalibrationReply {
        target,
        publisher_epoch,
        invalidation_revision: u64_at(b, 56),
        busy,
        latest,
        offer,
    })
}
