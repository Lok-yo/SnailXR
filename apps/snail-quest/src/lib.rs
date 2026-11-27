#![doc = include_str!("../README.md")]

#[cfg(target_os = "android")]
use android_activity::AndroidApp;

#[cfg(target_os = "android")]
mod android_decoder;
#[cfg(any(target_os = "android", test))]
mod avc_fixture;
#[cfg(target_os = "android")]
mod codec_probe;
#[cfg(any(target_os = "android", test))]
mod connection;
#[cfg(any(target_os = "android", test))]
mod decode_sink;
#[cfg(any(target_os = "android", test))]
mod desktop;
#[cfg(any(target_os = "android", test))]
mod desktop_layer;
#[cfg(any(target_os = "android", test))]
mod discovery;
#[cfg(any(target_os = "android", test))]
mod generation_hold;
#[cfg(any(target_os = "android", test))]
mod image_layout;
#[cfg(target_os = "android")]
mod layer_decoder;
#[cfg(any(target_os = "android", test))]
mod menu;
#[cfg(any(target_os = "android", test))]
mod native_handoff;
#[cfg(target_os = "android")]
mod native_image_probe;
#[cfg(any(target_os = "android", test))]
mod network;
#[cfg(any(target_os = "android", test))]
mod remote_settings;
#[cfg(any(target_os = "android", test))]
mod settings;
#[cfg(any(target_os = "android", test))]
mod ssw;
#[cfg(any(target_os = "android", test))]
mod video;

/// Preserve first-frame evidence while keeping Android logd off the per-frame path.
#[cfg(any(target_os = "android", test))]
fn log_video_frame_sample(frame_id: u64, exceptional: bool) -> bool {
    // Exceptional (e.g. late) frames are still sampled: when the decoder runs
    // behind, every frame is late and per-frame logcat writes would add to it.
    frame_id <= 2
        || frame_id.is_multiple_of(128)
        || (exceptional && frame_id.is_multiple_of(32))
}

/// Extra pipeline deadline headroom added beyond Quest `predicted_display_time`
/// (~20 ms) when streaming live PCVR video over Wi-Fi so wireless round-trip
/// (uplink + PC render + VA-API encode + downlink + MediaCodec decode) does not
/// expire frames before Quest presents them (~90 ms total horizon).
#[cfg(target_os = "android")]
const PCVR_DISPLAY_HORIZON_EXTENSION_NS: u64 = 105_000_000;

/// Android NativeActivity entry point. All XR behavior remains in the
/// `snail-openxr-client` integration crate.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: AndroidApp) {
    // SAFETY: `android-activity` requires exactly one exported Rust-ABI symbol
    // named `android_main` with this signature. NativeActivity owns the call.
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("SnailXR"),
    );

    let settings_directory = app.internal_data_path();
    let loaded = settings_directory
        .as_deref()
        .map(settings::load_settings)
        .transpose();
    // The menu saves preferences only over a clean settings file of a version
    // we understand, and not over a legacy lab override (where saving would
    // overwrite `snailxr_settings.conf` with lab defaults or drop newer keys).
    let menu_settings_directory = settings_directory.filter(|_| match &loaded {
        Ok(None) => true,
        Ok(Some(settings::LoadedSettings {
            source: settings::SettingsSource::Settings(_) | settings::SettingsSource::Defaults,
            parsed,
        })) => {
            parsed.file_version <= settings::SETTINGS_FORMAT_VERSION
                && parsed.ignored_keys.is_empty()
        }
        _ => false,
    });
    let (settings, settings_rejected) = match loaded {
        Ok(Some(loaded)) => {
            log::info!(
                "SnailXR settings: source={:?} file_version={} ignored_keys={:?} ignored_key_count={} ignored_debug_flags={} settings={:?}",
                loaded.source,
                loaded.parsed.file_version,
                loaded.parsed.ignored_keys,
                loaded.parsed.ignored_key_count,
                loaded.parsed.ignored_debug_flags,
                loaded.parsed.settings
            );
            (loaded.parsed.settings, None)
        }
        Ok(None) => (settings::QuestSettings::default(), None),
        Err(error) => (settings::QuestSettings::default(), Some(error.to_string())),
    };
    if let Some(error) = &settings_rejected {
        log::error!(
            "SnailXR settings rejected; defaults in use and the menu will not save: {error}"
        );
    }
    // UX-9: the worker always runs for the configured video profile; the
    // PC comes from a target the menu changes (idle while there is none).
    let worker_profile = settings.worker_profile().map_err(|error| error.to_string());

    // M8 MediaCodec qualification probes (~85 ms on Quest 3S, two extra codec
    // instances before OpenXR starts) are diagnostics: only with `debug=probes`.
    if settings.debug.probes {
        match codec_probe::probe_avc_decoder() {
            Ok(report) => log::info!(
                "M8 AVC finite decode and flush recovery passed: mime={} component={} hardware_named={} width={} height={} frame_rate={} requested_max_input_bytes={} accepted_max_input_bytes={:?} low_latency_requested={} low_latency_accepted={:?} submitted_access_units={} decoded_outputs={} eos_seen={} output_format_changes={} output_width={:?} output_height={:?} largest_input_buffer_bytes={} first_output_latency_ns={:?} decode_elapsed_ns={} pressure_submissions={} pressure_input_would_block={} flush_invalidated_outputs={} recovery_decoded_outputs={} recovery_eos_seen={}",
                report.mime,
                report.component_name,
                report.hardware_named,
                report.width,
                report.height,
                report.frame_rate,
                report.requested_maximum_input_bytes,
                report.accepted_maximum_input_bytes,
                report.low_latency_requested,
                report.low_latency_accepted,
                report.submitted_access_units,
                report.decoded_outputs,
                report.end_of_stream_seen,
                report.output_format_changes,
                report.output_width,
                report.output_height,
                report.largest_input_buffer_bytes,
                report.first_output_latency_ns,
                report.decode_elapsed_ns,
                report.pressure_submissions,
                report.pressure_input_would_block,
                report.flush_invalidated_outputs,
                report.recovery_decoded_outputs,
                report.recovery_end_of_stream_seen
            ),
            Err(error) => log::error!("M8 AVC finite decode failed: {error}"),
        }

        match android_decoder::probe_backend_contract() {
            Ok(report) => log::info!("M8 VideoDecoderBackend MediaCodec probe passed: {report:?}"),
            Err(error) => log::error!("M8 VideoDecoderBackend MediaCodec probe failed: {error}"),
        }
    } else {
        log::info!("M8 MediaCodec startup probes skipped (enable with debug=probes)");
    }

    // The first decoded native image prepares the immutable Vulkan conversion
    // program that live decoding requires (snail-openxr-client), so it is
    // startup preparation, not a probe, whenever decoded video is configured.
    let decoded_video = worker_profile
        .as_ref()
        .is_ok_and(|config| config.avc_fixture_sink);
    let pending_native_images = if decoded_video || settings.debug.probes {
        let stereo_startup = worker_profile
            .as_ref()
            .is_ok_and(|config| config.pcvr_avc_sbs);
        log::info!("CAL5 prepared native startup profile: stereo={} dimensions={:?}; local fixture, not a remote scene", stereo_startup, if stereo_startup { (640, 360) } else { (320, 180) });
        match native_image_probe::acquire_native_images(stereo_startup) {
            Ok(images) => {
                log::info!(
                    "M8 native image saturation probe passed: batch={:?} first_image={:?}",
                    images.report(),
                    images.first_image_report()
                );
                Some(images)
            }
            Err(error) => {
                log::error!("M8 native image ownership probe failed: {error}");
                None
            }
        }
    } else {
        None
    };

    // BUB-7: the watch reads the headset battery through the activity.
    let (java_vm, activity) = (app.vm_as_ptr(), app.activity_as_ptr());
    let menu = |links| match menu::MenuOverlay::new(menu::MenuSetup {
        settings,
        settings_dir: menu_settings_directory.clone(),
        links,
        // Nothing to connect to: show the Connect page right away.
        open_at_start: settings.startup_target().is_none(),
        // SAFETY: the process VM and the activity of `app`, alive for the
        // whole session.
        battery: Some(unsafe { menu::BatterySource::new(java_vm, activity) }),
    }) {
        Ok(menu) => Some(menu),
        Err(error) => {
            log::error!("SnailXR menu unavailable: {error}");
            None
        }
    };

    // UX-6: PCs on the LAN, listed by the menu's Connect page (UX-9).
    let discovery = match discovery::DiscoveryListener::start(discovery::DiscoveryConfig::lan()) {
        Ok(listener) => {
            log::info!("SnailXR discovery listening on {}", listener.local_addr());
            Some(listener)
        }
        Err(error) => {
            log::warn!("SnailXR discovery unavailable: {error}");
            None
        }
    };

    let startup_target = settings.startup_target();
    match (startup_target, settings.server) {
        (Some(server), _) => log::info!(
            "SnailXR connection: connecting to {} at startup",
            server.control
        ),
        (None, Some(server)) => log::info!(
            "SnailXR connection: autoconnect=off; {} is remembered, choose it in the menu",
            server.control
        ),
        (None, None) => log::info!(
            "SnailXR connection: no PC chosen yet; hold B to open the menu and pick one (or write server=<PC IP> to files/{})",
            settings::SETTINGS_FILE_NAME
        ),
    }
    let target = connection::ServerTargetHandle::new(startup_target);
    let result = match worker_profile {
        Ok(mut config) => {
            // Seed the headset display refresh ceiling before connecting (`FX-4`):
            // Quest runtimes default to 72 Hz unless the user saved a higher rate.
            config.headset_refresh_millihz = settings
                .refresh_hz
                .map_or(72_000, |hz| u32::from(hz).saturating_mul(1_000));
            config.desktop_layer_supported =
                snail_openxr_client::android_surface_swapchain_supported();
            let spawn_layer_decoder = config.desktop_layer_supported;
            match network::spawn_network_worker_with_target(config, target, || {
                snail_openxr_client::headset_monotonic_now().map_err(|error| error.to_string())
            }) {
                Ok(worker) => {
                    let handoff = worker.handoff();
                    let video_handoff = worker.video_handoff();
                    let haptic_handoff = worker.haptic_handoff();
                    let native_handoff = worker.native_handoff();
                    // Native desktop layer (DESKTOP_LAYER_V1): its own decoder.
                    let layer_decoder = if spawn_layer_decoder {
                        match layer_decoder::LayerDecoderThread::spawn(
                            worker.desktop().layer().clone(),
                        ) {
                            Ok(thread) => Some(thread),
                            Err(error) => {
                                log::error!("SnailXR desktop layer decoder thread failed: {error}");
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let menu = menu(Some(menu::MenuLinks {
                        connection: worker.connection_status(),
                        remote: worker.remote_settings(),
                        target: worker.server_target(),
                        discovery: discovery.as_ref().map(discovery::DiscoveryListener::handle),
                        video: Some(video_handoff.clone()),
                        desktop: Some(worker.desktop()),
                    }));
                    let ready_generation =
                        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                    let ready_frame_id = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                    let ready_metadata = std::sync::Arc::new(std::sync::Mutex::new(None));
                    let select_generation = ready_generation.clone();
                    let select_frame = ready_frame_id.clone();
                    let select_metadata = ready_metadata.clone();
                    let select_video = video_handoff.clone();
                    let mut live_conversion = LiveNativeConversion::new(
                        native_handoff,
                        video_handoff.clone(),
                        ready_generation,
                        ready_frame_id,
                        ready_metadata,
                        config.pcvr_avc_sbs,
                        config.headset_optics,
                        settings.same_frame_ahb == settings::SameFrameAhb::On,
                    );
                    log::info!(
                        "M7 network worker enabled: target={:?} receive_poll_ns={} clock_sync_interval_ms={} refresh_millihz={} same_frame_ahb={:?}",
                        startup_target.map(|server| server.control),
                        config.poll_interval.as_nanos(),
                        config.clock_sync_interval.as_millis(),
                        config.headset_refresh_millihz,
                        settings.same_frame_ahb
                    );
                    let pcvr_avc_sbs = config.pcvr_avc_sbs;
                    let mut ssw_presenter = ssw::SswPresenter::default();
                    let mut ssw_generation = 0_u64;
                    let mut generation_hold = generation_hold::GenerationHold::default();
                    let ssw_gpu_us =
                        std::sync::Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX));
                    let result = snail_openxr_client::run_android_with_pcvr_controls(
                        app,
                        move |mut snapshot, inputs| {
                            if pcvr_avc_sbs {
                                if let Some(extended) = snapshot.target_display_time.checked_add(
                                    snail_core::DurationNs::new(PCVR_DISPLAY_HORIZON_EXTENSION_NS),
                                ) {
                                    snapshot.target_display_time = extended;
                                }
                            }
                            match handoff.try_publish_with_controls(snapshot, inputs) {
                                network::HandoffPublication::Published => {
                                    snail_openxr_client::TrackingPublication::Published
                                }
                                network::HandoffPublication::Replaced => {
                                    snail_openxr_client::TrackingPublication::Replaced
                                }
                                network::HandoffPublication::DroppedContention => {
                                    snail_openxr_client::TrackingPublication::DroppedContention
                                }
                            }
                        },
                        move || haptic_handoff.try_pop(),
                        |times: snail_openxr_client::FrameSelectionTime| match if config
                            .avc_native_sink
                        {
                            let now = times.now;
                            let (generation, active) = select_video.decoder_generation();
                            let ready =
                                select_generation.load(std::sync::atomic::Ordering::Acquire);
                            let frame_id = select_frame.load(std::sync::atomic::Ordering::Relaxed);
                            let selection = generation_hold.select(
                                std::time::Instant::now(),
                                active,
                                active && ready == generation && frame_id != 0,
                                frame_id != 0,
                            );
                            match generation_hold.take_event() {
                                Some(generation_hold::HoldEvent::Started) => {
                                    log::info!(
                                        "MB-3 generation switch: holding the last decoded frame (up to {} ms)",
                                        generation_hold::HOLD_MAX.as_millis()
                                    );
                                }
                                Some(generation_hold::HoldEvent::Ended { held, expired }) => {
                                    log::info!(
                                        "MB-3 generation switch settled after {} ms (hold expired={expired})",
                                        held.as_millis()
                                    );
                                }
                                None => {}
                            }
                            if selection == generation_hold::HoldSelection::Hold {
                                // The last live decoded frame keeps its own geometry and
                                // rendered pose (`DecodedFrame::projection`); the metadata of
                                // the new generation is not read until its frame is ready.
                                return snail_openxr_client::SyntheticFrameInput::DecodedRemote {
                                    frame_id,
                                    warp: None,
                                };
                            }
                            if selection == generation_hold::HoldSelection::Ready {
                                let mut shown = None;
                                if let Ok(slot) = select_metadata.try_lock() {
                                    if let Some((meta_gen, meta_fid, meta)) = *slot {
                                        if meta_gen == generation && meta_fid == frame_id {
                                            select_video.observe_present_timing(
                                                now,
                                                meta.render_pose_time,
                                                meta.source_time,
                                            );
                                            shown = Some(ssw::ShownFrame::from_metadata(&meta));
                                        }
                                    }
                                }
                                // SSW: decide whether this refresh shows the
                                // new real frame, a warp of the one on screen
                                // or a plain repeat (RFC-0007 §4.1).
                                let link = select_video.ssw();
                                if ssw_generation != generation {
                                    ssw_generation = generation;
                                    ssw_presenter.reset();
                                }
                                let gpu_us =
                                    ssw_gpu_us.swap(u32::MAX, std::sync::atomic::Ordering::Relaxed);
                                if gpu_us != u32::MAX {
                                    link.record_warp_gpu_us(gpu_us);
                                }
                                let warp = match times.predicted_display {
                                    Some(display) => ssw_presenter
                                        .on_refresh(
                                            link,
                                            frame_id,
                                            shown,
                                            times.reference_space_generation,
                                            display.as_nanos(),
                                            std::time::Instant::now(),
                                        )
                                        .map(|plan| snail_openxr_client::SswWarp {
                                            field: plan.field,
                                            ratio: plan.ratio,
                                            gpu_us: ssw_gpu_us.clone(),
                                        }),
                                    None => {
                                        link.note_presented(frame_id, std::time::Instant::now());
                                        None
                                    }
                                };
                                return snail_openxr_client::SyntheticFrameInput::DecodedRemote {
                                    frame_id,
                                    warp,
                                };
                            }
                            network::VideoPresentationSelection::Local
                        } else if config.avc_fixture_sink {
                            network::VideoPresentationSelection::Local
                        } else {
                            video_handoff.select_for_presentation(times.now)
                        } {
                            network::VideoPresentationSelection::Remote {
                                frame_id,
                                source_time,
                            } => snail_openxr_client::SyntheticFrameInput::Remote(
                                snail_openxr_client::SyntheticFrame::new(frame_id, source_time),
                            ),
                            network::VideoPresentationSelection::ReuseRemote => {
                                snail_openxr_client::SyntheticFrameInput::ReuseRemote
                            }
                            network::VideoPresentationSelection::Local => {
                                snail_openxr_client::SyntheticFrameInput::Local
                            }
                        },
                        move |vulkan| query_native_images(vulkan, pending_native_images),
                        move |phase, vulkan| live_conversion.on_phase(phase, vulkan),
                        menu,
                    );
                    if let Some(thread) = layer_decoder {
                        thread.shutdown();
                    }
                    match worker.shutdown(std::time::Duration::from_secs(3)) {
                        Ok(report) => {
                            log::info!("M7 Quest network worker report: {report:?}");
                            log::info!(
                                "M10 Quest e2e latency: pose_age_at_present={:?} source_mapped_to_present={:?} clock_mapper_revisions={} clock_map_failures={}",
                                report.video_handoff.e2e_latency.pose_age_at_present,
                                report.video_handoff.e2e_latency.source_mapped_to_present,
                                report.video_handoff.clock_mapper_revisions,
                                report.video_handoff.clock_map_failures
                            );
                        }
                        Err(error) => {
                            log::error!("M7 Quest network worker shutdown failed: {error}")
                        }
                    }
                    result
                }
                Err(error) => {
                    log::error!(
                        "M7 network worker could not start; local tracking continues: {error}"
                    );
                    run_local_with_native_probe(app, pending_native_images, menu(None))
                }
            }
        }
        Err(error) => {
            log::error!("SnailXR video profile rejected; local tracking continues: {error}");
            run_local_with_native_probe(app, pending_native_images, menu(None))
        }
    };

    if let Some(discovery) = discovery {
        log::info!("SnailXR discovery report: {:?}", discovery.shutdown());
    }
    match result {
        Ok(report) => log::info!("Quest OpenXR client stopped: {report:?}"),
        Err(error) => log::error!("Quest OpenXR client failed: {error}"),
    }
}

/// How long the admit step may block on the conversion fence so the frame
/// presents in the current tick. This runs before xrWaitFrame (idle time), so
/// waiting is free up to roughly one refresh period. At 3200x1792 the
/// conversion does not fit in 2 ms; on timeout the result is only collected on
/// the next loop pass, which costs a whole refresh period (13.3 ms measured).
#[cfg(target_os = "android")]
const SAME_FRAME_AHB_WAIT_BUDGET: std::time::Duration = std::time::Duration::from_millis(6);

#[cfg(target_os = "android")]
struct LiveNativeConversion {
    handoff: Option<native_handoff::Handoff>,
    video: network::VideoHandoff,
    in_flight: Option<(
        native_handoff::Identity,
        native_handoff::InFlight,
        Option<snail_protocol::FrameMetadata>,
    )>,
    ready_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ready_frame_id: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ready_metadata:
        std::sync::Arc<std::sync::Mutex<Option<(u64, u64, snail_protocol::FrameMetadata)>>>,
    disabled: bool,
    polls_not_ready: u64,
    polls_retirement_blocked: u64,
    polls_fence_not_ready: u64,
    admission_count: u64,
    admission_total_ns: u64,
    admission_max_ns: u64,
    output_capacity_drops: u64,
    pcvr_stereo: bool,
    headset_optics: bool,
    same_frame_ahb: bool,
    same_frame_completions: u64,
    same_frame_timeouts: u64,
    stereo_admissions: u64,
    stereo_metadata_drops: u64,
}

#[cfg(target_os = "android")]
impl LiveNativeConversion {
    #[allow(clippy::too_many_arguments)]
    fn new(
        handoff: Option<native_handoff::Handoff>,
        video: network::VideoHandoff,
        ready_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
        ready_frame_id: std::sync::Arc<std::sync::atomic::AtomicU64>,
        ready_metadata: std::sync::Arc<
            std::sync::Mutex<Option<(u64, u64, snail_protocol::FrameMetadata)>>,
        >,
        pcvr_stereo: bool,
        headset_optics: bool,
        same_frame_ahb: bool,
    ) -> Self {
        Self {
            handoff,
            video,
            in_flight: None,
            ready_generation,
            ready_frame_id,
            ready_metadata,
            disabled: false,
            polls_not_ready: 0,
            polls_retirement_blocked: 0,
            polls_fence_not_ready: 0,
            admission_count: 0,
            admission_total_ns: 0,
            admission_max_ns: 0,
            output_capacity_drops: 0,
            pcvr_stereo,
            headset_optics,
            same_frame_ahb,
            same_frame_completions: 0,
            same_frame_timeouts: 0,
            stereo_admissions: 0,
            stereo_metadata_drops: 0,
        }
    }

    fn finish_live_sample(
        &mut self,
        identity: native_handoff::Identity,
        gpu: native_handoff::InFlight,
        render_metadata: Option<snail_protocol::FrameMetadata>,
        sample: snail_openxr_client::AndroidHardwareBufferSample,
        install: bool,
        same_frame: bool,
    ) {
        use std::os::fd::{FromRawFd, OwnedFd};
        let release = if sample.release_fence_fd >= 0 {
            // SAFETY: the completed conversion transferred this FD.
            Some(unsafe { OwnedFd::from_raw_fd(sample.release_fence_fd) })
        } else {
            None
        };
        let release_present = release.is_some();
        let ahb_gpu_ns = sample.report.gpu_elapsed_ns;
        self.video
            .observe_quest_ahb_convert_ns(i64::try_from(ahb_gpu_ns).unwrap_or(i64::MAX));
        // SAFETY: poll returned Ready for this exact GPU read.
        unsafe { gpu.complete_quiesced(release) };
        if install {
            if let Some(meta) = render_metadata {
                if let Ok(mut slot) = self.ready_metadata.try_lock() {
                    *slot = Some((identity.generation, identity.frame_id, meta));
                }
            }
            self.ready_frame_id
                .store(identity.frame_id, std::sync::atomic::Ordering::Relaxed);
            self.ready_generation
                .store(identity.generation, std::sync::atomic::Ordering::Release);
        }
        if log_video_frame_sample(identity.frame_id, !install) {
            let vr = self.video.report();
            log::info!(
                "M8 live network conversion completed: identity={identity:?} installed={} same_frame={} release_fence_present={} polls_not_ready={} gpu_elapsed_ns={} e2e_pose_age={:?} e2e_mapped_src_to_present={:?}",
                install,
                same_frame,
                release_present,
                self.polls_not_ready,
                sample.report.gpu_elapsed_ns,
                vr.e2e_latency.pose_age_at_present,
                vr.e2e_latency.source_mapped_to_present
            );
        }
        self.polls_not_ready = 0;
    }

    fn on_phase(
        &mut self,
        phase: snail_openxr_client::AndroidVulkanLivePhase,
        vulkan: &mut snail_openxr_client::AndroidVulkanProbeContext<'_>,
    ) {
        if phase == snail_openxr_client::AndroidVulkanLivePhase::Shutdown {
            let pending_identity = self.in_flight.as_ref().map(|(identity, _, _)| *identity);
            vulkan.cancel_hardware_buffer_sample();
            if let Some((identity, gpu, _)) = self.in_flight.take() {
                // SAFETY: blocking cancellation returned after device work was quiesced.
                unsafe { gpu.complete_quiesced(None) };
                log::info!("M8 live conversion cancelled safely at shutdown: {identity:?}");
            }
            let admission_average_ns = self
                .admission_total_ns
                .checked_div(self.admission_count)
                .unwrap_or(0);
            log::info!(
                "M8 live conversion admission summary: count={} total_ns={} average_ns={} maximum_ns={} output_capacity_drops={} polls_not_ready_current={} polls_retirement_blocked={} polls_fence_not_ready={} same_frame_ahb={} same_frame_completions={} same_frame_timeouts={} pending_at_shutdown={pending_identity:?} disabled={}",
                self.admission_count,
                self.admission_total_ns,
                admission_average_ns,
                self.admission_max_ns,
                self.output_capacity_drops,
                self.polls_not_ready,
                self.polls_retirement_blocked,
                self.polls_fence_not_ready,
                self.same_frame_ahb,
                self.same_frame_completions,
                self.same_frame_timeouts,
                self.disabled
            );
            log::info!("CAL5 stereo conversion report: enabled={} admissions={} metadata_drops={}; rendered-pose metadata retained, nominal optics only", self.pcvr_stereo, self.stereo_admissions, self.stereo_metadata_drops);
            return;
        }

        if let Some((identity, gpu, render_metadata)) = self.in_flight.take() {
            let install = self.video.decoder_generation() == (identity.generation, true);
            let retirement_blocked = install && !vulkan.live_replacement_safe();
            match vulkan.poll_live_hardware_buffer_sample(install) {
                Ok(Some(sample)) => {
                    self.finish_live_sample(identity, gpu, render_metadata, sample, install, false);
                    // Fall through to immediately admit any queued frame before blocking in xrWaitFrame.
                }
                Ok(None) => {
                    self.polls_not_ready = self.polls_not_ready.saturating_add(1);
                    if retirement_blocked {
                        self.polls_retirement_blocked =
                            self.polls_retirement_blocked.saturating_add(1);
                    } else {
                        self.polls_fence_not_ready = self.polls_fence_not_ready.saturating_add(1);
                    }
                    self.in_flight = Some((identity, gpu, render_metadata));
                    return;
                }
                Err(error) => {
                    vulkan.cancel_hardware_buffer_sample();
                    // SAFETY: cancellation quiesced the submitted conversion.
                    unsafe { gpu.complete_quiesced(None) };
                    self.disabled = true;
                    log::error!(
                        "M8 live network conversion disabled after polling failure: {error}"
                    );
                    return;
                }
            }
        }

        if self.disabled {
            return;
        }
        let Some(handoff) = &self.handoff else {
            return;
        };
        let (generation, active) = self.video.decoder_generation();
        let Some(mut token) = handoff.take(generation, active) else {
            return;
        };
        let identity = token.identity();
        let render_metadata = token.render_metadata();
        // Desktop frames (UX-11) go to the desktop layer: one mono view, no
        // rendered-pose provenance needed. Re-check the generation after reading
        // `desktop_source` so a concurrent Desktop <-> Immersive `StreamStart`
        // cannot misclassify a token from the previous generation.
        let desktop = self.pcvr_stereo && self.video.desktop_source().is_some();
        if self.video.decoder_generation() != (identity.generation, true) {
            return;
        }
        let projection = if self.pcvr_stereo && !desktop {
            let projection = render_metadata
                .filter(|metadata| {
                    metadata.frame_id.get() == identity.frame_id
                        && metadata.reference_space_generation != 0
                })
                .and_then(|metadata| {
                    snail_openxr_client::DecodedStereoProjection::new(metadata.render_pose)
                        .map(|p| p.with_headset_fov(self.headset_optics))
                });
            let Some(projection) = projection else {
                self.stereo_metadata_drops = self.stereo_metadata_drops.saturating_add(1);
                log::warn!("CAL5 unread native image rejected: missing/invalid rendered-pose provenance: {identity:?}");
                return;
            };
            Some(projection)
        } else {
            None
        };
        let descriptor = token.descriptor_info();
        let image = snail_openxr_client::AndroidHardwareBufferImageInfo {
            physical_width: descriptor.physical_width,
            physical_height: descriptor.physical_height,
            layers: descriptor.layers,
            visible_width: descriptor.visible_width,
            visible_height: descriptor.visible_height,
        };
        if !vulkan.can_admit_live_output(image.visible_width, image.visible_height) {
            self.output_capacity_drops = self.output_capacity_drops.saturating_add(1);
            // Dropping the still-unread token returns its producer dependency.
            return;
        }
        // SAFETY: token lifetime retains its exact AImage/reader owner slot.
        let buffer = unsafe { token.hardware_buffer() };
        use std::os::fd::IntoRawFd;
        let acquire = token
            .take_acquire_fence()
            .map_or(-1, |fence| fence.into_raw_fd());
        // SAFETY: descriptor came from this token's retained source image; the
        // acquire FD transfers to Vulkan even if admission fails.
        let admission_started = std::time::Instant::now();
        let admission = unsafe {
            if desktop {
                vulkan.begin_hardware_buffer_sample_for_desktop(buffer, image, acquire)
            } else {
                vulkan.begin_hardware_buffer_sample_with_projection(
                    buffer, image, acquire, projection,
                )
            }
        };
        let admission_elapsed_ns =
            u64::try_from(admission_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        match admission {
            Ok(()) => {
                self.stereo_admissions = self
                    .stereo_admissions
                    .saturating_add(u64::from(projection.is_some()));
                self.admission_count = self.admission_count.saturating_add(1);
                self.admission_total_ns =
                    self.admission_total_ns.saturating_add(admission_elapsed_ns);
                self.admission_max_ns = self.admission_max_ns.max(admission_elapsed_ns);
                let gpu = token.begin_gpu();
                if log_video_frame_sample(identity.frame_id, false) {
                    log::info!(
                        "M8 live network conversion admitted: identity={identity:?} descriptor={descriptor:?} admission_elapsed_ns={admission_elapsed_ns}"
                    );
                    if projection.is_some() {
                        let half_w = descriptor.visible_width / 2;
                        log::info!(
                            "CAL5 stereo provenance: identity={identity:?} metadata={render_metadata:?}; left=0..{half_w} right={half_w}..{} nominal_ipd_mm=64",
                            descriptor.visible_width
                        );
                    }
                }
                // FX-5: waiting up to SAME_FRAME_AHB_WAIT_BUDGET lets this frame present in the
                // current OpenXR tick instead of one full refresh period later.
                if self.same_frame_ahb && vulkan.live_replacement_safe() {
                    let install = self.video.decoder_generation() == (identity.generation, true);
                    match vulkan.poll_live_hardware_buffer_sample_timeout(
                        install,
                        SAME_FRAME_AHB_WAIT_BUDGET,
                    ) {
                        Ok(Some(sample)) => {
                            self.same_frame_completions =
                                self.same_frame_completions.saturating_add(1);
                            self.finish_live_sample(
                                identity,
                                gpu,
                                render_metadata,
                                sample,
                                install,
                                true,
                            );
                            return;
                        }
                        Ok(None) => {
                            self.same_frame_timeouts = self.same_frame_timeouts.saturating_add(1);
                        }
                        Err(error) => {
                            vulkan.cancel_hardware_buffer_sample();
                            // SAFETY: cancellation quiesced the submitted conversion.
                            unsafe { gpu.complete_quiesced(None) };
                            self.disabled = true;
                            log::error!(
                                "M8 live network conversion disabled after same-frame wait failure: {error}"
                            );
                            return;
                        }
                    }
                }
                self.in_flight = Some((identity, gpu, render_metadata));
            }
            Err(error) => {
                // Admission retires any partially submitted work before error;
                // dropping this unread token preserves the owner's dependency.
                log::error!(
                    "M8 live network conversion admission rejected after {admission_elapsed_ns} ns: {error}"
                );
                self.disabled = true;
            }
        }
    }
}

#[cfg(target_os = "android")]
fn run_local_with_native_probe(
    app: AndroidApp,
    pending_native_images: Option<native_image_probe::PendingNativeImageBatch>,
    menu: Option<menu::MenuOverlay>,
) -> Result<snail_openxr_client::BootstrapReport, snail_openxr_client::BootstrapError> {
    // Same loop as before (no tracking publication, local frames), plus the menu.
    snail_openxr_client::run_android_with_pcvr_controls(
        app,
        |_, _| snail_openxr_client::TrackingPublication::Disabled,
        || None,
        |_| snail_openxr_client::SyntheticFrameInput::Local,
        move |vulkan| query_native_images(vulkan, pending_native_images),
        |_, _| {},
        menu,
    )
}

#[cfg(target_os = "android")]
fn query_native_images(
    vulkan: &mut snail_openxr_client::AndroidVulkanProbeContext<'_>,
    pending_native_images: Option<native_image_probe::PendingNativeImageBatch>,
) {
    let Some(mut batch) = pending_native_images else {
        return;
    };
    let retained_at_start = batch.retained_images();
    let Some(mut image) = batch.pop_image() else {
        log::error!("M8 decoded image batch was unexpectedly empty");
        return;
    };
    let native = image.report();
    let Ok(visible_width) = u32::try_from(native.image_width) else {
        log::error!(
            "M8 decoded image reported invalid width {}",
            native.image_width
        );
        return;
    };
    let Ok(visible_height) = u32::try_from(native.image_height) else {
        log::error!(
            "M8 decoded image reported invalid height {}",
            native.image_height
        );
        return;
    };
    let acquire_fence = match image.duplicate_acquire_fence() {
        Ok(fence) => fence,
        Err(error) => {
            log::error!("M8 Vulkan acquire-fence duplication failed: {error}");
            return;
        }
    };
    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
    let acquire_fence = if acquire_fence >= 0 {
        // SAFETY: duplicate_acquire_fence transferred a new owned descriptor.
        Some(unsafe { OwnedFd::from_raw_fd(acquire_fence) })
    } else {
        None
    };
    let Some(buffer) = std::num::NonZeroUsize::new(image.hardware_buffer().as_ptr() as usize)
    else {
        log::error!("M8 decoded hardware buffer was null");
        return;
    };
    // SAFETY: this exact image remains retained locally until token return.
    let descriptor = match unsafe {
        native_handoff::NativeDescriptor::new(
            buffer,
            visible_width,
            visible_height,
            native.ahb_width,
            native.ahb_height,
            native.ahb_layers,
            acquire_fence,
        )
    } {
        Ok(descriptor) => descriptor,
        Err(error) => {
            log::error!("M8 invalid local native descriptor: {error}");
            return;
        }
    };
    let descriptor_info = descriptor.info();
    let image_info = snail_openxr_client::AndroidHardwareBufferImageInfo {
        physical_width: descriptor_info.physical_width,
        physical_height: descriptor_info.physical_height,
        layers: descriptor_info.layers,
        visible_width: descriptor_info.visible_width,
        visible_height: descriptor_info.visible_height,
    };
    // On an unexpected unwind, cancel GPU work before the earlier-declared
    // source image drops. This blocking guard is startup-only, never live XR.
    struct CancelOnDrop<'borrow, 'context>(
        &'borrow mut snail_openxr_client::AndroidVulkanProbeContext<'context>,
    );
    impl Drop for CancelOnDrop<'_, '_> {
        fn drop(&mut self) {
            self.0.cancel_hardware_buffer_sample();
        }
    }
    let conversion = CancelOnDrop(vulkan);
    let vulkan = &mut *conversion.0;
    let (gpu_handoff, returns_tx, returns_rx) = native_handoff::Handoff::new();
    let identity = native_handoff::Identity {
        generation: 0,
        serial: 1,
        frame_id: 1,
    };
    // The local image remains on this owner thread. This exercises the same
    // completion-command contract without exposing a network buffer to XR.
    gpu_handoff.publish(identity, descriptor, None, returns_tx);
    let mut token = gpu_handoff
        .take(0, true)
        .expect("local qualification token");
    // SAFETY: local owner image remains retained until this token returns.
    let leased_buffer = unsafe { token.hardware_buffer() };
    let leased_acquire_fence = token.take_acquire_fence().map_or(-1, |f| f.into_raw_fd());
    if let Err(error) = unsafe {
        vulkan.begin_hardware_buffer_sample(leased_buffer, image_info, leased_acquire_fence)
    } {
        vulkan.cancel_hardware_buffer_sample();
        log::error!("M8 Vulkan decoded-frame submission failed: {error}");
        return;
    }
    let gpu_token = token.begin_gpu();
    // SAFETY: same retained image; -1 transfers no extra fence. Admission must
    // reject before another import/submission touches this image.
    let duplicate_admission_rejected =
        unsafe { vulkan.begin_hardware_buffer_sample(leased_buffer, image_info, -1) }.is_err();
    if !duplicate_admission_rejected {
        vulkan.cancel_hardware_buffer_sample();
        // SAFETY: cancellation has quiesced all submitted GPU reads.
        unsafe { gpu_token.complete_quiesced(None) };
        log::error!("M8 Vulkan conversion admitted two in-flight jobs");
        return;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut polls = 0u64;
    let mut not_ready = 0u64;
    let sample = loop {
        polls += 1;
        match vulkan.poll_hardware_buffer_sample() {
            Ok(Some(sample)) => break sample,
            Ok(None) if std::time::Instant::now() < deadline => {
                not_ready += 1;
                // Startup qualification only, before any XR frame loop.
                std::thread::sleep(std::time::Duration::from_micros(100));
            }
            outcome => {
                vulkan.cancel_hardware_buffer_sample();
                // SAFETY: source remains live until blocking cancellation returns.
                unsafe { gpu_token.complete_quiesced(None) };
                log::error!(
                    "M8 asynchronous startup conversion did not complete: {:?}",
                    outcome.err()
                );
                return;
            }
        }
    };
    log::info!("M8 asynchronous startup conversion passed: polls={} not_ready={} duplicate_admission_rejected={} normal_fence_waits=0", polls, not_ready, duplicate_admission_rejected);
    let release = if sample.release_fence_fd >= 0 {
        // SAFETY: successful conversion transfers this fresh owned release FD.
        Some(unsafe { OwnedFd::from_raw_fd(sample.release_fence_fd) })
    } else {
        None
    };
    // Startup-only finite ownership probe, never a thread spawn/join in the
    // live XR loop. GPU commands stay on the Vulkan owner thread; this helper
    // transports only the token and its actual exported completion FD.
    let return_probe = std::thread::Builder::new()
        .name("snailxr-gpu-return-probe".to_owned())
        .spawn(move || {
            // SAFETY: Ready was observed before spawning; this owned FD is
            // exported from that exact completed read, not its acquire fence.
            unsafe { gpu_token.complete_quiesced(release) };
        });
    match return_probe {
        Ok(join) => {
            if join.join().is_err() {
                log::error!("M8 GPU token return probe panicked after GPU quiescence");
                return;
            }
        }
        Err(error) => {
            // GPU is already quiescent, so local image Drop is safe even when
            // the diagnostic command cannot be delivered. No live lease used.
            log::error!("M8 GPU token return probe could not start: {error}");
            return;
        }
    }
    let returned = returns_rx
        .try_recv()
        .expect("completed local GPU token returned");
    assert_eq!(returned.identity, identity);
    let native_handoff::ReturnDisposition::GpuComplete(fence) = returned.disposition else {
        panic!("GPU token incorrectly returned as unread");
    };
    let release_fence_present = fence.is_some();
    image.set_release_fence(fence.map_or(-1, |f| f.into_raw_fd()));
    log::info!("M8 GPU token release return passed: identity={:?} release_fence_present={} cross_thread_return=true owner_thread_retirement=true", identity, release_fence_present);
    drop(image);
    let discarded_without_gpu_access = batch.retained_images();
    while let Some(image) = batch.pop_image() {
        drop(image);
    }
    let returned = retained_at_start.saturating_sub(batch.retained_images());
    log::info!(
        "M8 local decoded presentation source prepared: retained_at_start={} converted=1 returned={} discarded_without_gpu_access={} retained_at_end={} acquire_fence_imported={} release_fence_present={} gpu_elapsed_ns={} report={:?}",
        retained_at_start,
        returned,
        discarded_without_gpu_access,
        batch.retained_images(),
        sample.report.acquire_fence_imported,
        sample.report.release_fence_present,
        sample.report.gpu_elapsed_ns,
        sample.report
    );
}

#[cfg(test)]
mod log_tests {
    use super::log_video_frame_sample;

    #[test]
    fn video_frame_logs_keep_first_periodic_and_exceptional_events() {
        assert!(log_video_frame_sample(1, false));
        assert!(log_video_frame_sample(2, false));
        assert!(!log_video_frame_sample(3, false));
        assert!(!log_video_frame_sample(127, false));
        assert!(log_video_frame_sample(128, false));
        assert!(!log_video_frame_sample(129, true));
        assert!(log_video_frame_sample(160, true));
        assert!(!log_video_frame_sample(160, false));
    }
}
