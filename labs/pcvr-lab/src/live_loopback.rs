//! Opt-in real GPU/codec/UDP loopback with an explicitly simulated headset.
use snail_core::{Capabilities, ClockDomain, DurationNs, Pose, SessionId, TimestampNs};
use snail_gpu::{
    verify_finite_avc_decode, EncodedAccessUnit, EncoderFrame, EncoderReport, HardwareAvcBackend,
};
use snail_local_ipc::SystemMonotonicClock;
use snail_protocol::*;
use snail_transport::{ControlReceiveOutcome, ControlSendOutcome, TcpControlStream};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const CLOCK_OFFSET: u64 = 10_000_000_000;
fn pc() -> Result<TimestampNs, String> {
    SystemMonotonicClock.now().map_err(|e| e.to_string())
}
fn hs() -> Result<TimestampNs, String> {
    Ok(TimestampNs::new(
        ClockDomain::Headset,
        pc()?
            .as_nanos()
            .checked_sub(CLOCK_OFFSET)
            .ok_or("PC clock too young")?,
    ))
}
fn version() -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, PROTOCOL_MINOR)
}
fn send_control(
    stream: &mut TcpControlStream,
    session: SessionId,
    message: Message<'_>,
) -> Result<(), String> {
    let mut bytes = [0u8; HEADER_LEN + MAX_CONTROL_PAYLOAD_BYTES];
    let count = encode_message(
        &Envelope {
            version: version(),
            session_id: session,
            message,
        },
        &mut bytes,
    )
    .map_err(|e| e.to_string())?;
    let started = Instant::now();
    let mut outcome = stream
        .try_send(&bytes[..count])
        .map_err(|e| e.to_string())?;
    while outcome == ControlSendOutcome::Pending {
        if started.elapsed() > Duration::from_secs(2) {
            return Err("loopback TCP send deadline".into());
        }
        std::thread::sleep(Duration::from_millis(1));
        outcome = stream.poll_flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}
fn udp_send(
    socket: &UdpSocket,
    peer: SocketAddr,
    session: SessionId,
    message: Message<'_>,
) -> Result<(), String> {
    let mut bytes = [0u8; 1200];
    let count = encode_message(
        &Envelope {
            version: version(),
            session_id: session,
            message,
        },
        &mut bytes,
    )
    .map_err(|e| e.to_string())?;
    socket
        .send_to(&bytes[..count], peer)
        .map_err(|e| e.to_string())?;
    Ok(())
}

struct Process {
    child: Child,
    directory: PathBuf,
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Exact own paths only. Never recursively remove a caller's directory.
        let _ = std::fs::remove_file(self.directory.join("cal.sock"));
        let _ = std::fs::remove_dir(&self.directory);
    }
}

struct Assembly {
    metadata: FrameMetadata,
    bytes: Vec<u8>,
    fragments: Vec<bool>,
    received: usize,
}

pub fn run(render_node: PathBuf) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    let tcp = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let control_address = tcp.local_addr().map_err(|e| e.to_string())?;
    let reserve = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let realtime = reserve.local_addr().map_err(|e| e.to_string())?;
    drop(tcp);
    drop(reserve);
    let directory = std::env::temp_dir().join(format!(
        "snailxr-live-loopback-{}-{}",
        std::process::id(),
        pc()?.as_nanos()
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(|e| e.to_string())?;
    let child = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .arg("live-pcvr")
        .arg(control_address.to_string())
        .arg(realtime.to_string())
        .arg(directory.join("cal.sock"))
        .arg("8")
        .arg(&render_node)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir(&directory);
            return Err(e.to_string());
        }
    };
    let mut process = Process { child, directory };
    let started = Instant::now();
    let stream = loop {
        if let Ok(stream) = TcpStream::connect(control_address) {
            break stream;
        }
        if process
            .child
            .try_wait()
            .map_err(|e| e.to_string())?
            .is_some()
            || started.elapsed() > Duration::from_secs(3)
        {
            return Err("controlled live child did not bind TCP".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut stream = TcpControlStream::from_stream(stream, HEADER_LEN + MAX_CONTROL_PAYLOAD_BYTES)
        .map_err(|e| e.to_string())?;
    let caps = EndpointCapabilities {
        limits: Capabilities::new(640, 360, 30_000, 8_000_000).map_err(|e| e.to_string())?,
        codecs: CodecSet::EMPTY.with(CodecId::AVC),
        features: CapabilityFlags::HEAD_POSE,
    };
    send_control(
        &mut stream,
        SessionId::new(0),
        Message::ClientHello(ClientHello {
            sequence: Sequence::new(0),
            version: version(),
            client_name: "SIMULATED-HEADSET-PC-LOOPBACK",
            capabilities: caps,
        }),
    )?;
    let mut session = SessionId::new(0);
    let mut ready = false;
    while !ready {
        if started.elapsed() > Duration::from_secs(4) {
            return Err("loopback handshake timeout".into());
        }
        match stream.try_receive().map_err(|e| e.to_string())? {
            ControlReceiveOutcome::Frame(bytes) => {
                let envelope = decode_message(bytes).map_err(|e| e.to_string())?;
                match envelope.message {
                    Message::ServerHello(hello) => session = hello.session_id,
                    Message::StreamStart(start) => {
                        if start.configuration.view_layout != ViewLayout::StereoSideBySide
                            || start.configuration.codec != CodecId::AVC
                            || !caps.supports(start.configuration)
                        {
                            return Err("live PCVR negotiation was not AVC SBS".into());
                        }
                        let stream_id = start.stream_id;
                        let config_revision = start.config_revision;
                        send_control(
                            &mut stream,
                            session,
                            Message::StreamReady(StreamReady {
                                sequence: Sequence::new(1),
                                stream_id,
                                config_revision,
                            }),
                        )?;
                        ready = true;
                    }
                    _ => return Err("unexpected loopback handshake message".into()),
                }
            }
            ControlReceiveOutcome::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    let udp = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    udp.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut sequence = 0u32;
    let mut sync_sequence = 0u32;
    let mut last_tracking = Instant::now();
    let mut last_sync = Instant::now() - Duration::from_secs(1);
    let mut reference_requested = false;
    let mut syncs = 0u32;
    let mut frames = 0u32;
    let mut last_id = 0u64;
    let mut assembly: Option<Assembly> = None;
    let mut units = Vec::with_capacity(3);
    let mut post_motion_frames = 0u32;
    let mut generation = 1u32;
    let mut recenter_at: Option<Instant> = None;
    let mut stale_generation_packets = 0u32;
    let mut manual_revoked_at = None;
    let mut manual_rebound = false;
    let mut manual_revoked_packets = 0u32;
    let mut frames_after_rebind = 0u32;
    let active_started = Instant::now();
    while active_started.elapsed() < Duration::from_secs(6) {
        if last_sync.elapsed() >= Duration::from_millis(80) {
            sync_sequence = sync_sequence.wrapping_add(1);
            udp_send(
                &udp,
                realtime,
                session,
                Message::ClockSyncRequest(ClockSyncRequest {
                    sequence: Sequence::new(sync_sequence),
                    t1: hs()?,
                }),
            )?;
            last_sync = Instant::now();
        }
        if last_tracking.elapsed() >= Duration::from_millis(4) {
            let observed = hs()?;
            let target = observed
                .checked_add(DurationNs::new(25_000_000))
                .ok_or("synthetic target overflow")?;
            sequence = sequence.wrapping_add(1);
            let mut pose = Pose::IDENTITY;
            // A deterministic signal allows validation without a history queue.
            if active_started.elapsed() > Duration::from_secs(2) {
                pose.position[0] = ((sequence % 100) as f32 - 50.0) * 0.002;
            }
            udp_send(
                &udp,
                realtime,
                session,
                Message::Tracking(TrackingPacket {
                    sequence: Sequence::new(sequence),
                    observed_time: observed,
                    pose_time: target,
                    target_display_time: target,
                    reference_space_generation: Some(generation),
                    head: TrackedPose {
                        pose,
                        flags: PoseFlags::POSITION_VALID
                            .union(PoseFlags::ORIENTATION_VALID)
                            .union(PoseFlags::POSITION_TRACKED)
                            .union(PoseFlags::ORIENTATION_TRACKED)
                            .union(PoseFlags::TRACKED)
                            .union(PoseFlags::PREDICTED),
                    },
                    controllers: [None, None],
                }),
            )?;
            last_tracking = Instant::now();
        }
        if !reference_requested && syncs >= 8 && active_started.elapsed() > Duration::from_secs(1) {
            process
                .child
                .stdin
                .as_mut()
                .ok_or("no operator pipe")?
                .write_all(b"c\n")
                .map_err(|e| e.to_string())?;
            reference_requested = true;
        }
        if manual_revoked_at.is_none() && active_started.elapsed() > Duration::from_millis(2800) {
            process
                .child
                .stdin
                .as_mut()
                .ok_or("no operator pipe")?
                .write_all(b"r\n")
                .map_err(|e| e.to_string())?;
            manual_revoked_at = Some(Instant::now());
            assembly = None;
        }
        if !manual_rebound && active_started.elapsed() > Duration::from_millis(3400) {
            process
                .child
                .stdin
                .as_mut()
                .ok_or("no operator pipe")?
                .write_all(b"c\n")
                .map_err(|e| e.to_string())?;
            manual_rebound = true;
        }
        // Explicit simulated recenter: old calibration must stop producing video.
        if generation == 1 && active_started.elapsed() > Duration::from_secs(4) {
            generation = 2;
            recenter_at = Some(Instant::now());
            assembly = None;
        }
        for _ in 0..64 {
            let mut bytes = [0u8; 1200];
            let (count, peer) = match udp.recv_from(&mut bytes) {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.to_string()),
            };
            if peer != realtime {
                return Err("loopback datagram source changed".into());
            }
            let envelope = decode_message(&bytes[..count]).map_err(|e| e.to_string())?;
            if envelope.session_id != session {
                return Err("loopback session changed".into());
            }
            match envelope.message {
                Message::ClockSyncResponse(response) => {
                    if response.sequence.get() == sync_sequence {
                        udp_send(
                            &udp,
                            realtime,
                            session,
                            Message::ClockSyncComplete(ClockSyncComplete {
                                sequence: response.sequence,
                                t1: response.t1,
                                t2: response.t2,
                                t3: response.t3,
                                t4: hs()?,
                            }),
                        )?;
                        syncs += 1;
                    }
                }
                Message::Video(packet) => {
                    if !manual_rebound
                        && manual_revoked_at
                            .is_some_and(|t| t.elapsed() > Duration::from_millis(100))
                    {
                        manual_revoked_packets += 1;
                        continue;
                    }
                    if generation == 2
                        && recenter_at.is_some_and(|t| t.elapsed() > Duration::from_millis(100))
                    {
                        stale_generation_packets += 1;
                        continue;
                    }
                    if packet.metadata.reference_space_generation != 1
                        || packet.metadata.frame_id.get() <= last_id
                    {
                        return Err("video generation/ID went backward".into());
                    }
                    let meta = packet.metadata;
                    if meta.source_time.domain() != ClockDomain::Pc
                        || meta.target_display_time.domain() != ClockDomain::Headset
                        || meta.render_pose_time != meta.target_display_time
                        || meta.source_time > pc()?
                        || meta.render_pose.orientation != Pose::IDENTITY.orientation
                    {
                        return Err(
                            "video source-clock or raw rendered-pose provenance changed".into()
                        );
                    }
                    if assembly
                        .as_ref()
                        .is_none_or(|a| a.metadata.frame_id != meta.frame_id)
                    {
                        if packet.encoded_frame_len == 0
                            || packet.encoded_frame_len > 64 * 1024
                            || packet.packet_count == 0
                            || packet.packet_count > MAX_VIDEO_PACKETS_PER_FRAME
                        {
                            return Err("unbounded loopback AU".into());
                        }
                        assembly = Some(Assembly {
                            metadata: meta,
                            bytes: vec![0; packet.encoded_frame_len as usize],
                            fragments: vec![false; packet.packet_count as usize],
                            received: 0,
                        });
                    }
                    let a = assembly.as_mut().ok_or("missing assembly")?;
                    let i = packet.packet_index as usize;
                    if a.metadata != meta || i >= a.fragments.len() || a.fragments[i] {
                        return Err("loopback duplicate/metadata mismatch".into());
                    }
                    let start = packet.fragment_offset as usize;
                    let end = start
                        .checked_add(packet.payload.len())
                        .ok_or("fragment range overflow")?;
                    a.bytes
                        .get_mut(start..end)
                        .ok_or("fragment outside frame")?
                        .copy_from_slice(packet.payload);
                    a.fragments[i] = true;
                    a.received += 1;
                    if a.received == a.fragments.len() {
                        let a = assembly.take().ok_or("completed assembly disappeared")?;
                        let table = snail_codec::parse_annex_b_access_units::<1>(&a.bytes)
                            .map_err(|e| e.to_string())?;
                        if table.len() != 1 {
                            return Err("network AU not independently framed".into());
                        }
                        last_id = a.metadata.frame_id.get();
                        frames += 1;
                        if manual_rebound {
                            frames_after_rebind += 1;
                        }
                        if a.metadata.render_pose.position[0] != 0.0 {
                            post_motion_frames += 1;
                        }
                        if units.len() < 3 {
                            units.push(EncodedAccessUnit {
                                frame_id: a.metadata.frame_id,
                                source_time: a.metadata.source_time,
                                dependency: snail_codec::AccessUnitDependency::Independent,
                                bytes: a.bytes,
                            });
                        }
                    }
                }
                _ => return Err("unexpected loopback UDP kind".into()),
            }
        }
        if let Some(status) = process.child.try_wait().map_err(|e| e.to_string())? {
            return Err(format!("live child exited early {status}"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    process
        .child
        .stdin
        .as_mut()
        .ok_or("no operator pipe")?
        .write_all(b"q\n")
        .map_err(|e| e.to_string())?;
    let stopped = Instant::now();
    let status = loop {
        if let Some(status) = process.child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if stopped.elapsed() > Duration::from_secs(3) {
            return Err("live child shutdown exceeded 3 s".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    if !status.success()
        || frames < 10
        || post_motion_frames < 5
        || stale_generation_packets != 0
        || manual_revoked_packets != 0
        || frames_after_rebind < 3
        || units.len() != 3
    {
        return Err(format!("loopback failed status={status} frames={frames} moving={post_motion_frames} obsolete_packets={stale_generation_packets} manual_revoked_packets={manual_revoked_packets} frames_after_rebind={frames_after_rebind}"));
    }
    let shutdown_ms = stopped.elapsed().as_secs_f64() * 1000.0;
    let original = units
        .iter()
        .map(|unit| EncoderFrame {
            frame_id: unit.frame_id,
            source_time: unit.source_time,
            nv12: vec![0; 640 * 360 * 3 / 2],
        })
        .collect::<Vec<_>>();
    // Comparison to a declared zero frame is only a nonblank/decode shape check,
    // NOT a lossy fidelity score (the real captured originals live in the child).
    let nonblank = verify_finite_avc_decode(
        &EncoderReport {
            backend: HardwareAvcBackend::Vaapi { render_node },
            access_units: units,
            input_bytes: 0,
            encoded_bytes: 0,
            finite_batch_time: Duration::ZERO,
        },
        640,
        360,
        &original,
        Duration::from_secs(5),
    )?;
    if nonblank == 0 {
        return Err("decoded loopback scene was entirely blank".into());
    }
    println!("LIVE_LOOPBACK_CHECK passed simulated_headset=true completed_frames={frames} moved_head_frames={post_motion_frames} last_frame_id={last_id} clock_probes={syncs} obsolete_packets_after_100ms={stale_generation_packets} manual_revoked_packets_after_100ms={manual_revoked_packets} frames_after_explicit_rebind={frames_after_rebind} decoded_units=3 shutdown_ms={shutdown_ms:.3}; real own-provider Vulkan capture + persistent VAAPI + AVC SBS UDP. NOT Quest/Wi-Fi/physical alignment/general-game support.");
    Ok(())
}
