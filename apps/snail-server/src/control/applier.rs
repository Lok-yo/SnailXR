//! The single place where setting changes are validated and applied.

use snail_gpu::ResampleQuality;

use super::settings::{
    ApplyClass, RejectReason, ServerSettings, SettingChange, SettingKey, SettingRange,
    SettingsSnapshot, SswEstimator,
};
use crate::ssw_send::SswMode;

/// The live stream pipeline the applier drives. `pcvr-zero-copy` implements
/// it over the frame host and the ABR controller; tests use a recorder.
///
/// Each method either applies the change or returns why it could not; on
/// error the applier keeps the previous value.
pub trait StreamControl {
    /// New eye size, refresh and bitrate: new `StreamStart` and one IDR. ABR
    /// re-anchors on `bitrate_bps`.
    fn restart_stream(
        &mut self,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
    ) -> Result<(), String>;
    /// New target bitrate without restarting; ABR re-anchors on it. Returns
    /// the bitrate the encoder accepted.
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<u32, String>;
    fn set_abr(&mut self, enabled: bool) -> Result<(), String>;
    fn set_resample(&mut self, quality: ResampleQuality) -> Result<(), String>;
    /// New Auto-DRS bounds; the current scale is clamped into them.
    fn set_drs_bounds(&mut self, min_mille: u16, max_mille: u16) -> Result<(), String>;
    /// Fixed render scale; pauses Auto-DRS.
    fn set_manual_scale(&mut self, scale_mille: u16) -> Result<(), String>;
    fn set_auto_drs(&mut self, enabled: bool) -> Result<(), String>;
    /// SSW mode and motion-field budget (settings 15 and 16), read by the
    /// frame thread on its next frame.
    fn set_ssw(&mut self, mode: SswMode, budget_kbps: u32) -> Result<(), String>;
    /// Bidirectional audio and microphone configuration (settings 18..=21).
    fn set_audio(
        &mut self,
        audio_enabled: bool,
        audio_volume_percent: u16,
        mic_enabled: bool,
        mic_gain_percent: u16,
    ) -> Result<(), String> {
        let _ = (
            audio_enabled,
            audio_volume_percent,
            mic_enabled,
            mic_gain_percent,
        );
        Ok(())
    }
    /// Size and bitrate of the desktop video (settings 22 and 23): desktop
    /// mode and the native desktop layer pick them up on their next frame.
    fn set_desktop_video(&mut self, resolution: u8, bitrate_kbps: u32) -> Result<(), String> {
        let _ = (resolution, bitrate_kbps);
        Ok(())
    }
    /// Clips and OBS mirror (settings 29–36, RFC-0010). Fails for a clip
    /// codec the PC cannot encode.
    fn set_streamers(
        &mut self,
        settings: crate::streamers::StreamersSettings,
    ) -> Result<(), String> {
        let _ = settings;
        Ok(())
    }
    /// Controller tracking-loss safeguards (setting 37, MB-4), read by the
    /// pose sink on its next publish.
    fn set_controller_safeguards(&mut self, enabled: bool) -> Result<(), String> {
        let _ = enabled;
        Ok(())
    }
}

/// What happened to one requested change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingOutcome {
    /// In effect now, stream uninterrupted.
    Applied,
    /// In effect now, after a new `StreamStart`.
    RestartsStream,
    /// Stored; used the next time the server starts (after `save`).
    NextLaunch,
    Rejected(RejectReason),
}

/// Result for one key of a batch, in request order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingResult {
    pub key: SettingKey,
    pub outcome: SettingOutcome,
}

/// Outcome of [`ControlApplier::apply`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ApplyReport {
    /// Settings revision after the batch.
    pub revision: u32,
    pub results: Vec<SettingResult>,
    /// One line per result for the operator log.
    pub messages: Vec<String>,
}

impl ApplyReport {
    pub fn outcome(&self, key: SettingKey) -> Option<SettingOutcome> {
        self.results
            .iter()
            .find(|result| result.key == key)
            .map(|result| result.outcome)
    }
}

/// Owns the server settings and applies changes to them and to the stream.
#[derive(Clone, Debug)]
pub struct ControlApplier {
    settings: ServerSettings,
    revision: u32,
}

impl ControlApplier {
    /// Starts at revision 1 with `settings`, which must already be in effect.
    pub const fn new(settings: ServerSettings) -> Self {
        Self {
            settings,
            revision: 1,
        }
    }

    pub const fn settings(&self) -> &ServerSettings {
        &self.settings
    }

    pub const fn revision(&self) -> u32 {
        self.revision
    }

    pub fn snapshot(&self) -> SettingsSnapshot {
        self.settings.snapshot(self.revision)
    }

    /// The snapshot as an operator table (stdin `settings`).
    pub fn settings_table(&self) -> String {
        let mut table = format!("SETTINGS revision={}\n", self.revision);
        for entry in self.snapshot().entries {
            let range = match entry.range {
                SettingRange::Bool => "on|off".to_owned(),
                SettingRange::U32 { min, max, .. } => range_text(entry.key, min, max),
                SettingRange::Choice { options } => options.join("|"),
            };
            let apply = match entry.apply {
                ApplyClass::Live => "live",
                ApplyClass::RestartsStream => "restarts stream",
                ApplyClass::NextLaunch => "next launch",
            };
            table.push_str(&format!(
                "  {:<14} {:<12} {:<30} {apply}\n",
                entry.key.name(),
                self.settings.display(entry.key),
                range,
            ));
        }
        table
    }

    /// Validates the whole batch, then applies what is valid in a fixed
    /// order: stream restart (eye size, refresh, plus bitrate if present),
    /// bitrate, resampling, DRS bounds, manual scale, Auto-DRS, ABR, codec.
    /// A repeated key keeps its last value. The revision grows once if
    /// anything changed.
    pub fn apply(
        &mut self,
        changes: &[SettingChange],
        stream: &mut impl StreamControl,
    ) -> ApplyReport {
        let mut batch: Vec<SettingChange> = Vec::with_capacity(changes.len());
        for change in changes {
            match batch.iter_mut().find(|queued| queued.key == change.key) {
                Some(queued) => queued.value = change.value,
                None => batch.push(*change),
            }
        }
        let mut outcomes: Vec<Option<SettingOutcome>> = vec![None; batch.len()];
        let mut errors: Vec<String> = Vec::new();

        // Validate. The manual scale is checked against the bounds after
        // the batch, and the bounds against each other.
        let mut proposed = self.settings;
        for (index, change) in batch.iter().enumerate() {
            if change.key == SettingKey::RenderScalePercent {
                continue;
            }
            match proposed.check(*change) {
                Ok(()) => proposed.store(*change),
                Err(reason) => outcomes[index] = Some(SettingOutcome::Rejected(reason)),
            }
        }
        if proposed.drs_min_percent > proposed.drs_max_percent {
            proposed.drs_min_percent = self.settings.drs_min_percent;
            proposed.drs_max_percent = self.settings.drs_max_percent;
            for (index, change) in batch.iter().enumerate() {
                if matches!(
                    change.key,
                    SettingKey::DrsMinPercent | SettingKey::DrsMaxPercent
                ) && outcomes[index].is_none()
                {
                    outcomes[index] = Some(SettingOutcome::Rejected(RejectReason::Conflict));
                }
            }
        }
        let geometry = [
            SettingKey::EyeWidth,
            SettingKey::EyeHeight,
            SettingKey::RefreshHz,
        ];
        let geometry_rejected = batch
            .iter()
            .zip(&outcomes)
            .any(|(change, outcome)| geometry.contains(&change.key) && outcome.is_some());
        if geometry_rejected {
            proposed.eye_width = self.settings.eye_width;
            proposed.eye_height = self.settings.eye_height;
            proposed.refresh_hz = self.settings.refresh_hz;
            for (index, change) in batch.iter().enumerate() {
                if geometry.contains(&change.key) && outcomes[index].is_none() {
                    outcomes[index] = Some(SettingOutcome::Rejected(RejectReason::Conflict));
                }
            }
        }
        if let Some(index) = position(&batch, SettingKey::RenderScalePercent) {
            match proposed.check(batch[index]) {
                Ok(()) => proposed.store(batch[index]),
                Err(reason) => outcomes[index] = Some(SettingOutcome::Rejected(reason)),
            }
        }
        let accepted = |key: SettingKey, outcomes: &[Option<SettingOutcome>]| {
            position(&batch, key).filter(|&index| outcomes[index].is_none())
        };
        let mut finish = |keys: &[SettingKey],
                          result: Result<SettingOutcome, String>,
                          outcomes: &mut [Option<SettingOutcome>],
                          settings: &mut ServerSettings| {
            let indices: Vec<usize> = keys
                .iter()
                .filter_map(|&key| accepted(key, outcomes))
                .collect();
            let outcome = match result {
                Ok(outcome) => {
                    for &index in &indices {
                        settings.store(batch[index]);
                    }
                    outcome
                }
                Err(error) => {
                    let names: Vec<&str> = indices
                        .iter()
                        .map(|&index| batch[index].key.name())
                        .collect();
                    errors.push(format!("{}: {error}", names.join(", ")));
                    SettingOutcome::Rejected(RejectReason::Failed)
                }
            };
            for index in indices {
                outcomes[index] = Some(outcome);
            }
        };

        let mut current = self.settings;
        if geometry
            .iter()
            .any(|&key| accepted(key, &outcomes).is_some())
        {
            let result = stream
                .restart_stream(
                    proposed.eye_width,
                    proposed.eye_height,
                    proposed.refresh_millihz(),
                    proposed.bitrate_bps(),
                )
                .map(|()| SettingOutcome::RestartsStream);
            let restarted = result.is_ok();
            let keys = [
                SettingKey::EyeWidth,
                SettingKey::EyeHeight,
                SettingKey::RefreshHz,
                SettingKey::BitrateKbps,
            ];
            finish(&keys, result, &mut outcomes, &mut current);
            if restarted {
                // A new stream starts Auto-DRS over at 100 % (clamped).
                current.render_scale_percent =
                    100.clamp(current.drs_min_percent, current.drs_max_percent);
            }
        }
        if accepted(SettingKey::BitrateKbps, &outcomes).is_some() {
            let mut applied_kbps = None;
            let result = stream.set_bitrate(proposed.bitrate_bps()).map(|applied| {
                applied_kbps = Some(applied / 1_000);
                SettingOutcome::Applied
            });
            finish(
                &[SettingKey::BitrateKbps],
                result,
                &mut outcomes,
                &mut current,
            );
            // The encoder may round the request; keep what it runs at.
            if let Some(kbps) = applied_kbps {
                current.bitrate_kbps = kbps;
            }
        }
        if accepted(SettingKey::Resample, &outcomes).is_some() {
            let result = stream
                .set_resample(proposed.resample)
                .map(|()| SettingOutcome::Applied);
            finish(&[SettingKey::Resample], result, &mut outcomes, &mut current);
        }
        let bounds = [SettingKey::DrsMinPercent, SettingKey::DrsMaxPercent];
        if bounds.iter().any(|&key| accepted(key, &outcomes).is_some()) {
            let result = stream
                .set_drs_bounds(proposed.drs_min_mille(), proposed.drs_max_mille())
                .map(|()| SettingOutcome::Applied);
            finish(&bounds, result, &mut outcomes, &mut current);
            current.render_scale_percent = current
                .render_scale_percent
                .clamp(current.drs_min_percent, current.drs_max_percent);
        }
        if accepted(SettingKey::RenderScalePercent, &outcomes).is_some() {
            let result = stream
                .set_manual_scale(proposed.render_scale_mille())
                .map(|()| SettingOutcome::Applied);
            let paused = result.is_ok();
            finish(
                &[SettingKey::RenderScalePercent],
                result,
                &mut outcomes,
                &mut current,
            );
            if paused {
                current.auto_drs = false;
            }
        }
        if accepted(SettingKey::AutoDrs, &outcomes).is_some() {
            let result = stream
                .set_auto_drs(proposed.auto_drs)
                .map(|()| SettingOutcome::Applied);
            finish(&[SettingKey::AutoDrs], result, &mut outcomes, &mut current);
        }
        if accepted(SettingKey::Abr, &outcomes).is_some() {
            let result = stream
                .set_abr(proposed.abr)
                .map(|()| SettingOutcome::Applied);
            finish(&[SettingKey::Abr], result, &mut outcomes, &mut current);
        }
        let ssw = [SettingKey::SswMode, SettingKey::SswMotionBudgetKbps];
        if ssw.iter().any(|&key| accepted(key, &outcomes).is_some()) {
            let result = stream
                .set_ssw(proposed.ssw_mode, proposed.ssw_budget_kbps)
                .map(|()| SettingOutcome::Applied);
            finish(&ssw, result, &mut outcomes, &mut current);
        }
        if accepted(SettingKey::SswEstimator, &outcomes).is_some() {
            let result = match proposed.ssw_estimator {
                SswEstimator::Pc => Ok(SettingOutcome::Applied),
                SswEstimator::Headset => {
                    Err("estimation on the headset is not available yet (SSW plan PR-12)".into())
                }
            };
            finish(
                &[SettingKey::SswEstimator],
                result,
                &mut outcomes,
                &mut current,
            );
        }
        if accepted(SettingKey::Codec, &outcomes).is_some() {
            finish(
                &[SettingKey::Codec],
                Ok(SettingOutcome::NextLaunch),
                &mut outcomes,
                &mut current,
            );
        }
        let audio = [
            SettingKey::AudioEnabled,
            SettingKey::AudioVolumePercent,
            SettingKey::MicEnabled,
            SettingKey::MicGainPercent,
        ];
        if audio.iter().any(|&key| accepted(key, &outcomes).is_some()) {
            let result = stream
                .set_audio(
                    proposed.audio_enabled,
                    proposed.audio_volume_percent,
                    proposed.mic_enabled,
                    proposed.mic_gain_percent,
                )
                .map(|()| SettingOutcome::Applied);
            finish(&audio, result, &mut outcomes, &mut current);
        }
        let desktop = [
            SettingKey::DesktopResolution,
            SettingKey::DesktopBitrateKbps,
        ];
        if desktop
            .iter()
            .any(|&key| accepted(key, &outcomes).is_some())
        {
            let result = stream
                .set_desktop_video(proposed.desktop_resolution, proposed.desktop_bitrate_kbps)
                .map(|()| SettingOutcome::Applied);
            finish(&desktop, result, &mut outcomes, &mut current);
        }

        let streamers = [
            SettingKey::ClipsEnabled,
            SettingKey::ClipSeconds,
            SettingKey::ClipQuality,
            SettingKey::ClipMic,
            SettingKey::MirrorEnabled,
            SettingKey::SpectatorResolution,
            SettingKey::SpectatorView,
            SettingKey::ClipCodec,
        ];
        if streamers
            .iter()
            .any(|&key| accepted(key, &outcomes).is_some())
        {
            let result = stream
                .set_streamers(proposed.streamers)
                .map(|()| SettingOutcome::Applied);
            finish(&streamers, result, &mut outcomes, &mut current);
        }

        if accepted(SettingKey::ControllerSafeguards, &outcomes).is_some() {
            let result = stream
                .set_controller_safeguards(proposed.controller_safeguards)
                .map(|()| SettingOutcome::Applied);
            finish(
                &[SettingKey::ControllerSafeguards],
                result,
                &mut outcomes,
                &mut current,
            );
        }

        let results: Vec<SettingResult> = batch
            .iter()
            .zip(&outcomes)
            .map(|(change, outcome)| SettingResult {
                key: change.key,
                outcome: outcome.unwrap_or(SettingOutcome::Rejected(RejectReason::Failed)),
            })
            .collect();
        if current != self.settings {
            self.revision = self.revision.wrapping_add(1).max(1);
        }
        let before = self.settings;
        self.settings = current;
        let mut messages: Vec<String> = results
            .iter()
            .map(|result| self.describe(*result, &before))
            .collect();
        messages.extend(errors.into_iter().map(|error| format!("  failed: {error}")));
        ApplyReport {
            revision: self.revision,
            results,
            messages,
        }
    }

    fn describe(&self, result: SettingResult, before: &ServerSettings) -> String {
        let name = result.key.name();
        let value = self.settings.display(result.key);
        match result.outcome {
            SettingOutcome::Applied => format!("SET {name} = {value}"),
            SettingOutcome::RestartsStream => format!("SET {name} = {value} (stream restarted)"),
            SettingOutcome::NextLaunch => {
                format!("SET {name} = {value} (takes effect next launch; 'save' to keep it)")
            }
            SettingOutcome::Rejected(reason) => {
                let range = match before.range(result.key) {
                    SettingRange::U32 { min, max, .. } if reason == RejectReason::OutOfRange => {
                        format!(", valid {}", range_text(result.key, min, max))
                    }
                    _ => String::new(),
                };
                format!("REJECTED {name}: {}{range}; keeps {value}", reason.as_str())
            }
        }
    }
}

fn range_text(key: SettingKey, min: u32, max: u32) -> String {
    match key {
        SettingKey::BitrateKbps | SettingKey::DesktopBitrateKbps => {
            format!("{}..{} Mbps", min / 1_000, max / 1_000)
        }
        SettingKey::RenderScalePercent
        | SettingKey::DrsMinPercent
        | SettingKey::DrsMaxPercent
        | SettingKey::AudioVolumePercent
        | SettingKey::MicGainPercent => {
            format!("{min}..{max} %")
        }
        SettingKey::RefreshHz => format!("{min}..{max} Hz"),
        SettingKey::SswMotionBudgetKbps => format!("{min}..{max} kbps"),
        _ => format!("{min}..{max}"),
    }
}

fn position(batch: &[SettingChange], key: SettingKey) -> Option<usize> {
    batch.iter().position(|change| change.key == key)
}

#[cfg(test)]
mod tests {
    use super::super::settings::{CodecPreference, SettingValue};
    use super::*;

    /// Records calls; fails the ones listed in `fail`.
    #[derive(Default)]
    struct Recorder {
        calls: Vec<String>,
        fail: Vec<&'static str>,
    }

    impl Recorder {
        fn call(&mut self, name: &'static str, detail: String) -> Result<(), String> {
            self.calls.push(format!("{name} {detail}"));
            if self.fail.contains(&name) {
                Err(format!("{name} refused"))
            } else {
                Ok(())
            }
        }
    }

    impl StreamControl for Recorder {
        fn restart_stream(&mut self, w: u32, h: u32, mhz: u32, bps: u32) -> Result<(), String> {
            self.call("restart", format!("{w}x{h}@{mhz} {bps}"))
        }
        fn set_bitrate(&mut self, bps: u32) -> Result<u32, String> {
            self.call("bitrate", bps.to_string()).map(|()| bps)
        }
        fn set_abr(&mut self, enabled: bool) -> Result<(), String> {
            self.call("abr", enabled.to_string())
        }
        fn set_resample(&mut self, quality: ResampleQuality) -> Result<(), String> {
            self.call("resample", quality.as_str().to_owned())
        }
        fn set_drs_bounds(&mut self, min: u16, max: u16) -> Result<(), String> {
            self.call("bounds", format!("{min}..{max}"))
        }
        fn set_manual_scale(&mut self, mille: u16) -> Result<(), String> {
            self.call("scale", mille.to_string())
        }
        fn set_auto_drs(&mut self, enabled: bool) -> Result<(), String> {
            self.call("drs", enabled.to_string())
        }
        fn set_ssw(&mut self, mode: SswMode, budget_kbps: u32) -> Result<(), String> {
            self.call("ssw", format!("{} {budget_kbps}", mode.name()))
        }
        fn set_audio(
            &mut self,
            audio_enabled: bool,
            audio_volume_percent: u16,
            mic_enabled: bool,
            mic_gain_percent: u16,
        ) -> Result<(), String> {
            self.call(
                "audio",
                format!("{audio_enabled} {audio_volume_percent} {mic_enabled} {mic_gain_percent}"),
            )
        }
        fn set_controller_safeguards(&mut self, enabled: bool) -> Result<(), String> {
            self.call("safeguards", enabled.to_string())
        }
    }

    fn change(key: SettingKey, value: SettingValue) -> SettingChange {
        SettingChange::new(key, value)
    }

    fn u32_change(key: SettingKey, value: u32) -> SettingChange {
        change(key, SettingValue::U32(value))
    }

    #[test]
    fn ssw_mode_and_budget_apply_together_and_headset_is_refused() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        assert_eq!(applier.settings().ssw_mode, SswMode::Auto);
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[
                change(
                    SettingKey::SswMode,
                    SettingValue::Choice(SswMode::LockedHalf.index()),
                ),
                u32_change(SettingKey::SswMotionBudgetKbps, 3_000),
            ],
            &mut stream,
        );
        assert_eq!(stream.calls, ["ssw locked-half 3000"]);
        assert_eq!(
            report.outcome(SettingKey::SswMode),
            Some(SettingOutcome::Applied)
        );
        assert_eq!(applier.settings().ssw_budget_kbps, 3_000);
        let report = applier.apply(
            &[u32_change(SettingKey::SswMotionBudgetKbps, 9_000)],
            &mut stream,
        );
        assert_eq!(
            report.outcome(SettingKey::SswMotionBudgetKbps),
            Some(SettingOutcome::Rejected(RejectReason::OutOfRange))
        );
        let report = applier.apply(
            &[change(SettingKey::SswEstimator, SettingValue::Choice(1))],
            &mut stream,
        );
        assert_eq!(
            report.outcome(SettingKey::SswEstimator),
            Some(SettingOutcome::Rejected(RejectReason::Failed))
        );
        assert_eq!(applier.settings().ssw_estimator, SswEstimator::Pc);
        assert_eq!(stream.calls.len(), 1, "no stream call for the estimator");
    }

    #[test]
    fn controller_safeguards_are_off_by_default_and_apply_live() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        assert!(!applier.settings().controller_safeguards);
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[change(
                SettingKey::ControllerSafeguards,
                SettingValue::Bool(true),
            )],
            &mut stream,
        );
        assert_eq!(
            report.outcome(SettingKey::ControllerSafeguards),
            Some(SettingOutcome::Applied)
        );
        assert_eq!(stream.calls, ["safeguards true"]);
        assert!(applier.settings().controller_safeguards);

        stream.fail.push("safeguards");
        let report = applier.apply(
            &[change(
                SettingKey::ControllerSafeguards,
                SettingValue::Bool(false),
            )],
            &mut stream,
        );
        assert_eq!(
            report.outcome(SettingKey::ControllerSafeguards),
            Some(SettingOutcome::Rejected(RejectReason::Failed))
        );
        assert!(applier.settings().controller_safeguards, "kept on failure");
    }

    #[test]
    fn live_bitrate_change_bumps_the_revision() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        let report = applier.apply(&[u32_change(SettingKey::BitrateKbps, 45_000)], &mut stream);
        assert_eq!(
            report.outcome(SettingKey::BitrateKbps),
            Some(SettingOutcome::Applied)
        );
        assert_eq!(stream.calls, ["bitrate 45000000"]);
        assert_eq!(applier.settings().bitrate_kbps, 45_000);
        assert_eq!((report.revision, applier.revision()), (2, 2));
        assert_eq!(report.messages, ["SET bitrate_mbps = 45 Mbps"]);
    }

    #[test]
    fn resize_with_bitrate_is_one_stream_restart() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[
                u32_change(SettingKey::EyeWidth, 1_600),
                u32_change(SettingKey::EyeHeight, 1_792),
                u32_change(SettingKey::BitrateKbps, 70_000),
            ],
            &mut stream,
        );
        assert_eq!(stream.calls, ["restart 1600x1792@90000 70000000"]);
        for key in [
            SettingKey::EyeWidth,
            SettingKey::EyeHeight,
            SettingKey::BitrateKbps,
        ] {
            assert_eq!(report.outcome(key), Some(SettingOutcome::RestartsStream));
        }
        assert_eq!(applier.settings().eye_width, 1_600);
    }

    #[test]
    fn out_of_range_values_are_rejected_without_touching_the_stream() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[
                u32_change(SettingKey::RenderScalePercent, 120),
                u32_change(SettingKey::RefreshHz, 240),
            ],
            &mut stream,
        );
        assert!(stream.calls.is_empty());
        assert_eq!(
            report.outcome(SettingKey::RenderScalePercent),
            Some(SettingOutcome::Rejected(RejectReason::OutOfRange))
        );
        assert_eq!(report.revision, 1, "nothing changed");
        assert_eq!(
            report.messages[0],
            "REJECTED render_scale: out of range, valid 70..100 %; keeps 100 %"
        );
    }

    #[test]
    fn widening_the_bounds_in_the_same_batch_admits_the_scale() {
        let mut applier = ControlApplier::new(ServerSettings {
            auto_drs: true,
            ..ServerSettings::default()
        });
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[
                u32_change(SettingKey::RenderScalePercent, 120),
                u32_change(SettingKey::DrsMaxPercent, 130),
            ],
            &mut stream,
        );
        assert_eq!(stream.calls, ["bounds 700..1300", "scale 1200"]);
        assert_eq!(
            report.outcome(SettingKey::RenderScalePercent),
            Some(SettingOutcome::Applied)
        );
        assert!(
            !applier.settings().auto_drs,
            "a manual scale pauses Auto-DRS"
        );
    }

    #[test]
    fn crossed_drs_bounds_conflict() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[
                u32_change(SettingKey::DrsMinPercent, 90),
                u32_change(SettingKey::DrsMaxPercent, 80),
            ],
            &mut stream,
        );
        assert!(stream.calls.is_empty());
        assert_eq!(
            report.outcome(SettingKey::DrsMinPercent),
            Some(SettingOutcome::Rejected(RejectReason::Conflict))
        );
        assert_eq!(applier.settings().drs_max_percent, 100);
    }

    #[test]
    fn narrowing_the_bounds_clamps_the_stored_scale() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        applier.apply(&[u32_change(SettingKey::DrsMaxPercent, 90)], &mut stream);
        assert_eq!(applier.settings().render_scale_percent, 90);
    }

    #[test]
    fn a_failing_stream_keeps_the_previous_value() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder {
            fail: vec!["restart"],
            ..Recorder::default()
        };
        let report = applier.apply(&[u32_change(SettingKey::EyeWidth, 1_024)], &mut stream);
        assert_eq!(
            report.outcome(SettingKey::EyeWidth),
            Some(SettingOutcome::Rejected(RejectReason::Failed))
        );
        assert_eq!(applier.settings().eye_width, 640);
        assert_eq!(report.revision, 1);
        assert_eq!(report.messages[1], "  failed: eye_width: restart refused");
    }

    #[test]
    fn scale_then_auto_drs_in_one_batch_resumes_auto() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        applier.apply(
            &[
                change(SettingKey::AutoDrs, SettingValue::Bool(true)),
                u32_change(SettingKey::RenderScalePercent, 80),
            ],
            &mut stream,
        );
        assert_eq!(stream.calls, ["scale 800", "drs true"]);
        assert!(applier.settings().auto_drs);
        assert_eq!(applier.settings().render_scale_percent, 80);
    }

    #[test]
    fn auto_drs_defaults_off_and_toggles_cleanly() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        assert!(!applier.settings().auto_drs);
        let mut stream = Recorder::default();
        let on = applier.apply(
            &[change(SettingKey::AutoDrs, SettingValue::Bool(true))],
            &mut stream,
        );
        assert_eq!(
            on.outcome(SettingKey::AutoDrs),
            Some(SettingOutcome::Applied)
        );
        assert!(applier.settings().auto_drs);
        let off = applier.apply(
            &[change(SettingKey::AutoDrs, SettingValue::Bool(false))],
            &mut stream,
        );
        assert_eq!(
            off.outcome(SettingKey::AutoDrs),
            Some(SettingOutcome::Applied)
        );
        assert!(!applier.settings().auto_drs);
        assert_eq!(stream.calls, ["drs true", "drs false"]);
    }

    #[test]
    fn codec_is_stored_for_the_next_launch() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[change(SettingKey::Codec, SettingValue::Choice(1))],
            &mut stream,
        );
        assert!(stream.calls.is_empty());
        assert_eq!(
            report.outcome(SettingKey::Codec),
            Some(SettingOutcome::NextLaunch)
        );
        assert_eq!(applier.settings().codec, CodecPreference::Avc);
        assert_eq!(report.revision, 2);
    }

    #[test]
    fn repeated_keys_keep_the_last_value_and_wrong_kinds_are_rejected() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[
                change(SettingKey::Abr, SettingValue::Bool(false)),
                change(SettingKey::Abr, SettingValue::Bool(true)),
                change(SettingKey::Resample, SettingValue::Bool(true)),
            ],
            &mut stream,
        );
        assert_eq!(report.results.len(), 2);
        assert_eq!(stream.calls, ["abr true"]);
        assert_eq!(
            report.outcome(SettingKey::Resample),
            Some(SettingOutcome::Rejected(RejectReason::WrongKind))
        );
        assert_eq!(report.revision, 1, "ABR was already on");
    }

    #[test]
    fn partial_invalid_geometry_does_not_restart_stream_halfway() {
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        let report = applier.apply(
            &[
                u32_change(SettingKey::EyeWidth, 1_600),
                u32_change(SettingKey::EyeHeight, 3_000),
            ],
            &mut stream,
        );
        assert!(stream.calls.is_empty());
        assert_eq!(
            report.outcome(SettingKey::EyeWidth),
            Some(SettingOutcome::Rejected(RejectReason::Conflict))
        );
        assert_eq!(
            report.outcome(SettingKey::EyeHeight),
            Some(SettingOutcome::Rejected(RejectReason::OutOfRange))
        );
        assert_eq!(applier.settings().eye_width, 640);
        assert_eq!(applier.settings().eye_height, 360);
        assert_eq!(report.revision, 1);
    }
}
