//! Deterministic GPU-free end-to-end integration tests for `headset-sim` against real `snail-server`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use headset_sim::{run_simulation, SimConfig, SimExpectations, SimProfile};
use snail_codec::VideoCodec;
use snail_core::{FrameId, SessionId};
use snail_local_ipc::{HapticPulseCmd, SystemMonotonicClock};
use snail_protocol::{FrameFlags, FrameMetadata, ProtocolVersion, DISCOVERY_PORT};
use snail_runtime::{MockRuntime, RuntimeTracking, TrackingSink, TrackingSubmit};
use snail_server::control::{settings_link, ControlApplier, StreamControl};
use snail_server::{
    BeaconConfig, BeaconService, DesktopLink, DesktopSource, DynamicStreamController,
    LiveEncodedFrame, LiveTrackingSink, LiveVideoMailbox, M6Server, M7SyntheticServer,
    ReceiverConfig, ResampleQuality, ServerConfig, SswChain, SswFrame, SswMode,
    SyntheticImpairment, SyntheticServerConfig, VideoSourceProfile,
};
use snail_ssw::testscene::Scene;
use snail_ssw::{estimate, EstimatorConfig, EyeInput, EyeIntrinsics, Quat};

fn localhost() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn temp_file(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "headset_sim_e2e_{name}_{}_{nanos}",
        std::process::id()
    ))
}

fn build_padded_idr_annexb() -> Vec<u8> {
    let asset_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../apps/snail-quest/assets/m8_avc_baseline.h264"
    );
    let raw = std::fs::read(asset_path).expect("baseline h264 asset exists");
    let mut padded = Vec::with_capacity(18_500);
    let mut aud_offsets = Vec::new();
    let mut i = 0;
    while i + 4 < raw.len() {
        if raw[i..i + 4] == [0, 0, 0, 1] && (raw[i + 4] & 0x1f) == 9 {
            aud_offsets.push(i);
            if aud_offsets.len() == 2 {
                break;
            }
        }
        i += 1;
    }
    let first_au = if aud_offsets.len() >= 2 {
        &raw[aud_offsets[0]..aud_offsets[1]]
    } else {
        &raw[..]
    };
    padded.extend_from_slice(first_au);
    padded.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x0c]);
    padded.resize(18_000, 0xff);
    padded.push(0x80);
    padded
}

#[derive(Default)]
struct NoopSettingsStream;

impl StreamControl for NoopSettingsStream {
    fn restart_stream(&mut self, _: u32, _: u32, _: u32, _: u32) -> Result<(), String> {
        Ok(())
    }
    fn set_bitrate(&mut self, bps: u32) -> Result<u32, String> {
        Ok(bps)
    }
    fn set_abr(&mut self, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_resample(&mut self, _: ResampleQuality) -> Result<(), String> {
        Ok(())
    }
    fn set_drs_bounds(&mut self, _: u16, _: u16) -> Result<(), String> {
        Ok(())
    }
    fn set_manual_scale(&mut self, _: u16) -> Result<(), String> {
        Ok(())
    }
    fn set_auto_drs(&mut self, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_ssw(&mut self, _: SswMode, _: u32) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn m6_tracking_and_recenter() {
    let mut srv_cfg = ServerConfig::m6(localhost(), localhost(), Duration::from_secs(2));
    srv_cfg.peer_timeout = Duration::from_secs(1);
    let server = M6Server::bind(srv_cfg).unwrap();
    let endpoints = server.endpoints();
    let server_thread = thread::spawn(move || {
        let mut rt = MockRuntime::default();
        let report = server.run_with_runtime(&mut rt).unwrap();
        (report, rt.report())
    });

    let cfg = SimConfig {
        profile: SimProfile::TrackingOnly,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_millis(350),
        tracking_hz: 90,
        recenter_at_ms: Some(120),
        quiet: true,
        expectations: SimExpectations {
            min_tracking_samples: Some(10),
            expect_clean_bye: true,
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    let (srv_rep, _) = server_thread.join().unwrap();

    assert!(report.clock_synced);
    assert!(report.recenter_count >= 1);
    assert_eq!(srv_rep.sessions_established, 1);
    let last = srv_rep.last_session.unwrap();
    assert!(last.runtime_bridge.unwrap().submitted >= 1);
    assert!(last.runtime_bridge.unwrap().generation_changes >= 1);
}

#[test]
fn m7_synthetic_stream_completes() {
    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(3), 12);
    srv_cfg.peer_timeout = Duration::from_secs(2);
    let server = M7SyntheticServer::bind(srv_cfg).unwrap();
    let endpoints = server.endpoints();
    let server_thread = thread::spawn(move || server.run().unwrap());

    let cfg = SimConfig {
        profile: SimProfile::Synthetic,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_secs(3),
        quiet: true,
        expectations: SimExpectations {
            min_frames: Some(12),
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    let srv_rep = server_thread.join().unwrap();

    assert_eq!(report.assembly.frames_completed, 12);
    assert!(report.stream_stops >= 1);
    assert_eq!(srv_rep.last_session.unwrap().frames_sent_complete, 12);
}

#[test]
fn m8_avc_fixture_record_csv_and_ffprobe() {
    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(4), 16);
    srv_cfg.source = VideoSourceProfile::AvcFixture;
    srv_cfg.peer_timeout = Duration::from_secs(2);
    let server = M7SyntheticServer::bind(srv_cfg).unwrap();
    let endpoints = server.endpoints();
    let server_thread = thread::spawn(move || server.run().unwrap());

    let rec_path = temp_file("avc.h264");
    let csv_path = temp_file("avc.csv");
    let cfg = SimConfig {
        profile: SimProfile::Synthetic,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_secs(4),
        record_path: Some(rec_path.clone()),
        csv_path: Some(csv_path.clone()),
        verify_ffprobe: true,
        quiet: true,
        expectations: SimExpectations {
            min_frames: Some(12),
            max_annexb_errors: Some(0),
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    let _ = server_thread.join().unwrap();

    let ff = report.ffprobe.expect("ffprobe ran");
    assert_eq!(ff.codec_name, "h264");
    assert_eq!(ff.width, 320);
    assert_eq!(ff.height, 180);
    assert!(report.validation.valid_annexb_frames >= 12);
    assert_eq!(report.validation.invalid_annexb_frames, 0);

    let csv_text = std::fs::read_to_string(&csv_path).unwrap();
    assert!(csv_text.lines().count() >= 13);

    let _ = std::fs::remove_file(&rec_path);
    let _ = std::fs::remove_file(&csv_path);
}

#[test]
fn m8_avc_dependent_qualification_recovery() {
    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(4), 20);
    srv_cfg.source = VideoSourceProfile::AvcDependent;
    srv_cfg.impairment = SyntheticImpairment::AvcQualification;
    srv_cfg.peer_timeout = Duration::from_secs(2);
    let server = M7SyntheticServer::bind(srv_cfg).unwrap();
    let endpoints = server.endpoints();
    let server_thread = thread::spawn(move || server.run().unwrap());

    let cfg = SimConfig {
        profile: SimProfile::Synthetic,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_secs(4),
        quiet: true,
        expectations: SimExpectations {
            min_frames: Some(14),
            max_annexb_errors: Some(0),
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    let srv_rep = server_thread.join().unwrap();
    let sess = srv_rep.last_session.unwrap();

    assert!(sess.keyframe_requests_received >= 1);
    assert!(sess.recovery_keyframes_sent >= 1);
    assert!(report.keyframe_requests_sent >= 1);
    assert_eq!(report.validation.invalid_annexb_frames, 0);
}

#[test]
fn lan_discovery_beacon_and_session() {
    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(3), 8);
    srv_cfg.peer_timeout = Duration::from_secs(2);
    let server = M7SyntheticServer::bind(srv_cfg).unwrap();
    let endpoints = server.endpoints();
    let server_thread = thread::spawn(move || server.run().unwrap());

    let mut b_cfg = BeaconConfig::lan(
        "headset-sim-e2e-beacon".to_string(),
        [0x77; 16],
        endpoints.control.port(),
        endpoints.realtime.port(),
    );
    b_cfg.bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    b_cfg.broadcast.clear();
    let beacon = BeaconService::start(b_cfg).unwrap();
    let discovery_port = beacon.local_addr().port();
    let _ = DISCOVERY_PORT;

    let cfg = SimConfig {
        profile: SimProfile::Synthetic,
        discover: true,
        discovery_port,
        server_name_filter: Some("e2e-beacon".to_string()),
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        duration: Duration::from_secs(3),
        quiet: true,
        expectations: SimExpectations {
            min_frames: Some(8),
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    beacon.shutdown();
    let _ = server_thread.join().unwrap();

    assert!(report.discovered.is_some());
    assert_eq!(report.assembly.frames_completed, 8);
}

#[test]
fn protocol_version_negotiation_v05_downgrade() {
    let mut srv_cfg = ServerConfig::m6(localhost(), localhost(), Duration::from_secs(2));
    srv_cfg.peer_timeout = Duration::from_secs(1);
    let server = M6Server::bind(srv_cfg).unwrap();
    let endpoints = server.endpoints();
    let server_thread = thread::spawn(move || server.run().unwrap());

    let cfg = SimConfig {
        profile: SimProfile::TrackingOnly,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        max_protocol: Some(ProtocolVersion::new(0, 5)),
        duration: Duration::from_millis(250),
        quiet: true,
        expectations: SimExpectations {
            min_tracking_samples: Some(5),
            expect_protocol_minor: Some(5),
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    let _ = server_thread.join().unwrap();

    assert_eq!(report.negotiated_version, ProtocolVersion::new(0, 5));
}

struct TestLiveSink {
    latest_tracking: Arc<Mutex<Option<RuntimeTracking>>>,
    pending_haptics: Arc<Mutex<Vec<HapticPulseCmd>>>,
}

impl TestLiveSink {
    fn new(
        latest_tracking: Arc<Mutex<Option<RuntimeTracking>>>,
        pending_haptics: Arc<Mutex<Vec<HapticPulseCmd>>>,
    ) -> Self {
        Self {
            latest_tracking,
            pending_haptics,
        }
    }
}

impl TrackingSink for TestLiveSink {
    fn clear_tracking(&mut self) {
        if let Ok(mut g) = self.latest_tracking.lock() {
            *g = None;
        }
    }

    fn try_submit_tracking(&mut self, tracking: RuntimeTracking) -> TrackingSubmit {
        if let Ok(mut g) = self.latest_tracking.lock() {
            *g = Some(tracking);
        }
        TrackingSubmit::Accepted
    }
}

impl LiveTrackingSink for TestLiveSink {
    fn drain_pending_haptics(&self) -> Vec<HapticPulseCmd> {
        let mut g = self.pending_haptics.lock().unwrap();
        std::mem::take(&mut *g)
    }
}

#[test]
fn v06_interleaved_fec_recovery_under_burst_loss() {
    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(4), 120);
    srv_cfg.source = VideoSourceProfile::PcvrAvcSbs;
    srv_cfg.receiver = ReceiverConfig::pcvr();
    srv_cfg.min_avc_send_lead_ms = 2;
    srv_cfg.peer_timeout = Duration::from_secs(2);

    let server = M7SyntheticServer::bind(srv_cfg).unwrap();
    let endpoints = server.endpoints();
    let mailbox = LiveVideoMailbox::default();
    assert!(mailbox.activate_spatial_revision(1));
    let ctrl =
        DynamicStreamController::new(SessionId::new(1), 160, 180, 90_000, 8_000_000).unwrap();

    let latest_tracking = Arc::new(Mutex::new(None));
    let sink_tracking = Arc::clone(&latest_tracking);
    let srv_mailbox = mailbox.clone();
    let srv_ctrl = Arc::clone(&ctrl);
    let server_thread = thread::spawn(move || {
        let mut sink = TestLiveSink::new(sink_tracking, Arc::new(Mutex::new(Vec::new())));
        server
            .run_with_dynamic_pcvr(&mut sink, srv_mailbox, srv_ctrl)
            .unwrap()
    });

    let idr_bytes = build_padded_idr_annexb();
    let stop_pub = Arc::new(AtomicBool::new(false));
    let pub_flag = Arc::clone(&stop_pub);
    let pub_mailbox = mailbox.clone();
    let pub_thread = thread::spawn(move || {
        let clock = SystemMonotonicClock;
        let mut fid = 1_u64;
        while !pub_flag.load(Ordering::Acquire) {
            let tracking = latest_tracking.lock().ok().and_then(|g| *g);
            if let Some(tr) = tracking {
                let now = clock.now().unwrap();
                let frame = LiveEncodedFrame {
                    spatial_revision: 1,
                    codec: VideoCodec::Avc,
                    metadata: FrameMetadata {
                        frame_id: FrameId::new(fid),
                        config_revision: 1,
                        source_time: now,
                        target_display_time: tr.source.target_display_time,
                        render_pose_time: tr.source.pose_time,
                        render_pose: tr.source.head.pose,
                        reference_space_generation: tr.reference_space_generation().get(),
                        flags: FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME),
                    },
                    render_tracking: tr,
                    bytes: idr_bytes.clone(),
                };
                let _ = pub_mailbox.try_publish(frame);
                fid += 1;
            }
            thread::sleep(Duration::from_millis(25));
        }
    });

    let mut cfg = SimConfig {
        profile: SimProfile::Pcvr,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_millis(2_000),
        quiet: true,
        ..SimConfig::default()
    };
    cfg.impairment.burst_loss = Some((11, 1));
    cfg.expectations.min_frames = Some(10);
    cfg.expectations.min_fec_recovered_shards = Some(1);
    cfg.expectations.max_annexb_errors = Some(0);

    let report = run_simulation(&cfg).unwrap();
    stop_pub.store(true, Ordering::Release);
    mailbox.stop();
    pub_thread.join().unwrap();
    let _ = server_thread.join().unwrap();

    assert!(report.assembly.fec_parity_shards >= 1);
    assert!(report.assembly.fec_shards_recovered >= 1);
    assert!(report.validation.valid_annexb_frames >= 10);
    assert_eq!(report.validation.invalid_annexb_frames, 0);
}

#[test]
fn v07_settings_query_and_update() {
    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(3), 10);
    srv_cfg.source = VideoSourceProfile::PcvrAvcSbs;
    srv_cfg.receiver = ReceiverConfig::pcvr();
    let (mut host, session) = settings_link();
    let server = M7SyntheticServer::bind(srv_cfg)
        .unwrap()
        .with_settings(session);
    let endpoints = server.endpoints();
    let mailbox = LiveVideoMailbox::default();
    assert!(mailbox.activate_spatial_revision(1));
    let ctrl =
        DynamicStreamController::new(SessionId::new(1), 640, 360, 90_000, 8_000_000).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let applier_thread = thread::spawn(move || {
        let mut applier = ControlApplier::new(snail_server::control::ServerSettings::default());
        let mut stream = NoopSettingsStream;
        while !stop_host.load(Ordering::Acquire) {
            let _ = host.serve(&mut applier, &mut stream);
            thread::sleep(Duration::from_millis(5));
        }
    });

    let srv_mailbox = mailbox.clone();
    let server_thread = thread::spawn(move || {
        let mut sink =
            TestLiveSink::new(Arc::new(Mutex::new(None)), Arc::new(Mutex::new(Vec::new())));
        server
            .run_with_dynamic_pcvr(&mut sink, srv_mailbox, ctrl)
            .unwrap()
    });

    let cfg = SimConfig {
        profile: SimProfile::Pcvr,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_millis(700),
        query_settings: true,
        set_settings: vec!["bitrate_mbps=45".to_string()],
        quiet: true,
        expectations: SimExpectations {
            expect_settings: true,
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    stop.store(true, Ordering::Release);
    mailbox.stop();
    applier_thread.join().unwrap();
    let _ = server_thread.join().unwrap();

    assert!(report.settings_snapshots_received >= 1);
    assert!(report.settings_updates_accepted >= 1);
}

#[test]
fn v07_desktop_sources_and_haptics() {
    let desktop_link = Arc::new(DesktopLink::default());
    desktop_link.publish(
        vec![DesktopSource {
            id: 42,
            width: 1920,
            height: 1080,
            refresh_millihz: 60_000,
            name: "DP-1".to_string(),
        }],
        Some(42),
    );

    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(3), 10);
    srv_cfg.source = VideoSourceProfile::PcvrAvcSbs;
    srv_cfg.receiver = ReceiverConfig::pcvr();
    let server = M7SyntheticServer::bind(srv_cfg)
        .unwrap()
        .with_desktop(Arc::clone(&desktop_link));
    let endpoints = server.endpoints();
    let mailbox = LiveVideoMailbox::default();
    assert!(mailbox.activate_spatial_revision(1));
    let ctrl =
        DynamicStreamController::new(SessionId::new(1), 640, 360, 90_000, 8_000_000).unwrap();

    let haptics = Arc::new(Mutex::new(vec![HapticPulseCmd {
        controller: 1,
        start_offset_s: 0.0,
        duration_s: 0.02,
        frequency_hz: 160.0,
        amplitude: 0.7,
    }]));
    let sink_haptics = Arc::clone(&haptics);
    let srv_mailbox = mailbox.clone();
    let server_thread = thread::spawn(move || {
        let mut sink = TestLiveSink::new(Arc::new(Mutex::new(None)), sink_haptics);
        server
            .run_with_dynamic_pcvr(&mut sink, srv_mailbox, ctrl)
            .unwrap()
    });

    let cfg = SimConfig {
        profile: SimProfile::Pcvr,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_millis(650),
        select_source: Some("DP-1".to_string()),
        quiet: true,
        expectations: SimExpectations {
            expect_desktop_sources: Some(1),
            expect_haptics: Some(1),
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    assert_eq!(desktop_link.take_request(), Some(42));
    mailbox.stop();
    let _ = server_thread.join().unwrap();

    assert_eq!(report.desktop_sources[0].name, "DP-1");
    assert!(report.source_selects_sent >= 1);
    assert!(report.haptics_received >= 1);
}

#[test]
fn v08_ssw_motion_field_and_telemetry_and_slow_wifi_queue_delay() {
    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(4), 120);
    srv_cfg.source = VideoSourceProfile::PcvrAvcSbs;
    srv_cfg.receiver = ReceiverConfig::pcvr();
    srv_cfg.min_avc_send_lead_ms = 2;
    let server = M7SyntheticServer::bind(srv_cfg).unwrap();
    let endpoints = server.endpoints();
    let mailbox = LiveVideoMailbox::default();
    mailbox.set_ssw_mode(SswMode::Auto);
    assert!(mailbox.activate_spatial_revision(1));
    let ctrl =
        DynamicStreamController::new(SessionId::new(1), 160, 180, 90_000, 8_000_000).unwrap();

    let latest_tracking = Arc::new(Mutex::new(None));
    let sink_tracking = Arc::clone(&latest_tracking);
    let srv_mailbox = mailbox.clone();
    let server_thread = thread::spawn(move || {
        let mut sink = TestLiveSink::new(sink_tracking, Arc::new(Mutex::new(Vec::new())));
        server
            .run_with_dynamic_pcvr(&mut sink, srv_mailbox, ctrl)
            .unwrap()
    });

    let idr_bytes = build_padded_idr_annexb();
    let stop_pub = Arc::new(AtomicBool::new(false));
    let pub_flag = Arc::clone(&stop_pub);
    let pub_mailbox = mailbox.clone();
    let pub_thread = thread::spawn(move || {
        let clock = SystemMonotonicClock;
        let scene = Scene::object_over_background(128, 96);
        let prev_luma = scene.render(0.0);
        let curr_luma = scene.render(1.0);
        let est_cfg = EstimatorConfig::default();
        let eye_in = |prev, curr| EyeInput {
            previous: prev,
            current: curr,
            intrinsics: EyeIntrinsics::symmetric(1.0, 128, 96),
        };
        let estimate = estimate(
            &[
                eye_in(prev_luma.view(), curr_luma.view()),
                eye_in(prev_luma.view(), curr_luma.view()),
            ],
            Quat::IDENTITY,
            Quat::IDENTITY,
            &est_cfg,
            None,
        )
        .expect("synthetic 2-eye SSW estimate");

        let mut chain = SswChain::default();
        let mut fid = 1_u64;
        while !pub_flag.load(Ordering::Acquire) {
            let tracking = latest_tracking.lock().ok().and_then(|g| *g);
            if let Some(tr) = tracking {
                let now = clock.now().unwrap();
                let ssw_frame = SswFrame {
                    frame_id: FrameId::new(fid),
                    render_ns: fid * 25_000_000,
                    config_revision: 1,
                    reference_space_generation: tr.reference_space_generation().get(),
                    keyframe: fid == 1,
                    orientation: Quat::IDENTITY,
                };
                let _ = chain.begin(ssw_frame);
                let live_field = chain.complete(&estimate, fid == 1, 2_000, 1);
                let frame = LiveEncodedFrame {
                    spatial_revision: 1,
                    codec: VideoCodec::Avc,
                    metadata: FrameMetadata {
                        frame_id: FrameId::new(fid),
                        config_revision: 1,
                        source_time: now,
                        target_display_time: tr.source.target_display_time,
                        render_pose_time: tr.source.pose_time,
                        render_pose: tr.source.head.pose,
                        reference_space_generation: tr.reference_space_generation().get(),
                        flags: FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME),
                    },
                    render_tracking: tr,
                    bytes: idr_bytes.clone(),
                };
                let _ = pub_mailbox.try_publish(frame);
                if let Ok(live_field) = live_field {
                    let _ = pub_mailbox.try_publish_motion(live_field);
                }
                fid += 1;
            }
            thread::sleep(Duration::from_millis(25));
        }
    });

    let mut cfg = SimConfig {
        profile: SimProfile::Pcvr,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_millis(1_500),
        quiet: true,
        ..SimConfig::default()
    };
    cfg.impairment.read_mbps = Some(12.0);
    cfg.expectations.min_frames = Some(5);
    cfg.expectations.expect_ssw_fields = Some(1);

    let report = run_simulation(&cfg).unwrap();
    stop_pub.store(true, Ordering::Release);
    mailbox.stop();
    pub_thread.join().unwrap();
    let srv_rep = server_thread.join().unwrap();

    assert!(report.ssw.fields_decoded >= 1);
    assert!(report.queueing_delay_us.samples >= 5);
    let sess = srv_rep.last_session.unwrap();
    assert!(sess.ssw.fields_sent >= 1);
    assert!(sess.ssw.telemetry_received >= 1);
}

#[test]
fn v09_audio_settings_and_uplink_mic_packets() {
    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(3), 10);
    srv_cfg.source = VideoSourceProfile::PcvrAvcSbs;
    srv_cfg.receiver = ReceiverConfig::pcvr();
    let (mut host, session) = settings_link();
    let server = M7SyntheticServer::bind(srv_cfg)
        .unwrap()
        .with_settings(session)
        .with_audio_capabilities(true, true);
    let endpoints = server.endpoints();
    let mailbox = LiveVideoMailbox::default();
    assert!(mailbox.activate_spatial_revision(1));
    let ctrl =
        DynamicStreamController::new(SessionId::new(1), 640, 360, 90_000, 8_000_000).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let applier_thread = thread::spawn(move || {
        let mut applier = ControlApplier::new(snail_server::control::ServerSettings::default());
        let mut stream = NoopSettingsStream;
        while !stop_host.load(Ordering::Acquire) {
            let _ = host.serve(&mut applier, &mut stream);
            thread::sleep(Duration::from_millis(5));
        }
    });

    let srv_mailbox = mailbox.clone();
    let server_thread = thread::spawn(move || {
        let mut sink =
            TestLiveSink::new(Arc::new(Mutex::new(None)), Arc::new(Mutex::new(Vec::new())));
        server
            .run_with_dynamic_pcvr(&mut sink, srv_mailbox, ctrl)
            .unwrap()
    });

    let cfg = SimConfig {
        profile: SimProfile::Pcvr,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_millis(700),
        query_settings: true,
        set_settings: vec![
            "audio=on".to_string(),
            "audio_volume=85".to_string(),
            "mic=on".to_string(),
            "mic_gain=120".to_string(),
        ],
        mic_tone_hz: Some(440.0),
        quiet: true,
        expectations: SimExpectations {
            expect_settings: true,
            expect_protocol_minor: Some(snail_protocol::PROTOCOL_MINOR),
            min_mic_packets_sent: Some(10),
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    stop.store(true, Ordering::Release);
    mailbox.stop();
    applier_thread.join().unwrap();
    let srv_rep = server_thread.join().unwrap();

    assert_eq!(
        report.negotiated_version,
        ProtocolVersion::new(0, snail_protocol::PROTOCOL_MINOR)
    );
    assert!(report.settings_updates_accepted >= 4);
    assert!(report.mic_packets_sent >= 10);
    let sess = srv_rep.last_session.unwrap();
    assert!(
        sess.receiver.uplink_mic_packets_received >= 5,
        "server should receive synthetic v0.9 uplink mic frames, got {}",
        sess.receiver.uplink_mic_packets_received
    );
}

#[test]
fn v09_desktop_overlay_open_move_close_and_reject_stale_udp() {
    let desktop_link = Arc::new(DesktopLink::default());
    desktop_link.publish(
        vec![DesktopSource {
            id: 42,
            width: 1920,
            height: 1080,
            refresh_millihz: 60_000,
            name: "DP-1".to_string(),
        }],
        Some(42),
    );

    let mut srv_cfg =
        SyntheticServerConfig::m7(localhost(), localhost(), Duration::from_secs(3), 10);
    srv_cfg.source = VideoSourceProfile::PcvrAvcSbs;
    srv_cfg.receiver = ReceiverConfig::pcvr();
    let server = M7SyntheticServer::bind(srv_cfg)
        .unwrap()
        .with_desktop(Arc::clone(&desktop_link));
    let endpoints = server.endpoints();
    let mailbox = LiveVideoMailbox::default();
    assert!(mailbox.activate_spatial_revision(1));
    let ctrl =
        DynamicStreamController::new(SessionId::new(1), 640, 360, 90_000, 8_000_000).unwrap();

    let srv_mailbox = mailbox.clone();
    let server_thread = thread::spawn(move || {
        let mut sink =
            TestLiveSink::new(Arc::new(Mutex::new(None)), Arc::new(Mutex::new(Vec::new())));
        server
            .run_with_dynamic_pcvr(&mut sink, srv_mailbox, ctrl)
            .unwrap()
    });

    let stop_obs = Arc::new(AtomicBool::new(false));
    let stop_obs_clone = Arc::clone(&stop_obs);
    let obs_link = Arc::clone(&desktop_link);
    let obs_thread = thread::spawn(move || {
        let mut saw_open = false;
        let mut saw_moved = false;
        let mut saw_closed_in_session = false;
        let mut reopened_after_close = false;
        while !stop_obs_clone.load(Ordering::Acquire) {
            let visible = obs_link.overlay_visible();
            let pointer = obs_link.pointer_active();
            let ov = obs_link.overlay();
            if visible && pointer {
                if saw_closed_in_session {
                    reopened_after_close = true;
                }
                saw_open = true;
                if ov.position[0] > 0.25 {
                    saw_moved = true;
                }
            } else if saw_moved && !visible && obs_link.session_desktop() {
                saw_closed_in_session = true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        (saw_open, saw_moved, saw_closed_in_session, reopened_after_close)
    });

    let cfg = SimConfig {
        profile: SimProfile::Pcvr,
        control_addr: endpoints.control,
        realtime_addr: Some(endpoints.realtime),
        duration: Duration::from_millis(650),
        desktop_overlay_test: true,
        quiet: true,
        expectations: SimExpectations {
            expect_protocol_minor: Some(snail_protocol::PROTOCOL_MINOR),
            expect_desktop_sources: Some(1),
            ..SimExpectations::default()
        },
        ..SimConfig::default()
    };
    let report = run_simulation(&cfg).unwrap();
    stop_obs.store(true, Ordering::Release);
    let (saw_open, saw_moved, saw_closed_in_session, reopened_after_close) =
        obs_thread.join().unwrap();
    mailbox.stop();
    let _ = server_thread.join().unwrap();

    assert_eq!(report.desktop_overlay_updates_sent, 4);
    assert!(saw_open, "overlay should have opened and enabled pointer_active");
    assert!(saw_moved, "UDP move should have updated overlay pose");
    assert!(
        saw_closed_in_session,
        "TCP close should have closed overlay while session remained active"
    );
    assert!(
        !reopened_after_close,
        "stale older-sequence UDP drag datagram must not reopen closed overlay"
    );
}
