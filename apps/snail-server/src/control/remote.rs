//! Settings from the headset over the control channel (UX-5, protocol v0.7
//! with `SETTINGS_V1`).
//!
//! The thread that serves the headset session does not own the settings; the
//! thread that runs [`ControlApplier`] does (stdin uses the same applier).
//! [`settings_link`] joins them:
//!
//! - [`SessionSettings`], on the network thread, forwards `SettingsQuery` and
//!   `SettingsUpdate` and hands back the replies to send.
//! - [`SettingsHost`], on the applier thread, answers them and publishes a
//!   new snapshot whenever the revision changes, whoever changed it.
//!
//! Both sides poll; nothing blocks the stream loop.

use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};

use snail_core::SessionId;
use snail_protocol as wire;

use super::applier::{ControlApplier, SettingOutcome, StreamControl};
use super::settings::{
    ApplyClass, RejectReason, SettingChange, SettingKey, SettingRange, SettingValue,
    SettingsSnapshot,
};

/// Headset requests waiting for the applier thread. A full queue answers an
/// update with `Failed` instead of growing.
pub const MAX_PENDING_SETTINGS_REQUESTS: usize = 8;

/// A request from the headset, decoded off the wire.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsRequest {
    /// `SettingsQuery`: send the current snapshot.
    Query,
    /// `SettingsUpdate`: apply `changes` if `base_revision` is current.
    Update {
        update_sequence: wire::Sequence,
        base_revision: u32,
        changes: Vec<wire::SettingEntry>,
    },
}

impl SettingsRequest {
    /// The request carried by `message`, or `None` for other messages.
    pub fn from_message(message: &wire::Message<'_>) -> Option<Self> {
        match message {
            wire::Message::SettingsQuery(_) => Some(Self::Query),
            wire::Message::SettingsUpdate(update) => Some(Self::Update {
                update_sequence: update.sequence,
                base_revision: update.base_revision,
                changes: update.changes.iter().collect(),
            }),
            _ => None,
        }
    }

    /// Answer when the applier thread cannot take the request: every change
    /// of an update fails, with revision 0 (unknown); a query is dropped
    /// (the headset asks again).
    pub fn unserved_reply(&self) -> Option<SettingsReply> {
        match self {
            Self::Query => None,
            Self::Update {
                update_sequence,
                changes,
                ..
            } => Some(SettingsReply::Result {
                update_sequence: *update_sequence,
                revision: 0,
                results: changes
                    .iter()
                    .map(|change| wire::SettingResult {
                        id: change.id,
                        outcome: wire::SettingOutcome::Rejected(wire::RejectReason::Failed),
                    })
                    .collect(),
            }),
        }
    }
}

/// A message for the headset, ready to encode.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsReply {
    Snapshot {
        revision: u32,
        settings: Vec<wire::SettingDescriptor>,
    },
    Result {
        update_sequence: wire::Sequence,
        revision: u32,
        results: Vec<wire::SettingResult>,
    },
}

impl SettingsReply {
    /// The wire message, with the reliable-control `sequence` of the sender.
    pub fn message(&self, sequence: wire::Sequence) -> wire::Message<'_> {
        match self {
            Self::Snapshot { revision, settings } => {
                wire::Message::SettingsSnapshot(wire::SettingsSnapshot {
                    sequence,
                    revision: *revision,
                    settings: wire::WireList::new(settings),
                })
            }
            Self::Result {
                update_sequence,
                revision,
                results,
            } => wire::Message::SettingsResult(wire::SettingsResult {
                sequence,
                update_sequence: *update_sequence,
                revision: *revision,
                results: wire::WireList::new(results),
            }),
        }
    }
}

/// `session: None` goes to whichever session is open.
struct Addressed<T> {
    session: Option<SessionId>,
    body: T,
}

/// Creates the two ends of the link.
pub fn settings_link() -> (SettingsHost, SessionSettings) {
    let (request_tx, request_rx) = mpsc::sync_channel(MAX_PENDING_SETTINGS_REQUESTS);
    let (reply_tx, reply_rx) = mpsc::channel();
    (
        SettingsHost {
            requests: request_rx,
            replies: reply_tx,
            published_revision: None,
        },
        SessionSettings {
            requests: request_tx,
            replies: reply_rx,
        },
    )
}

/// Network-thread end of [`settings_link`].
pub struct SessionSettings {
    requests: SyncSender<Addressed<SettingsRequest>>,
    replies: Receiver<Addressed<SettingsReply>>,
}

impl SessionSettings {
    /// Drops replies left from an earlier session.
    pub fn begin_session(&self) {
        while self.replies.try_recv().is_ok() {}
    }

    /// Queues `request` for the applier thread. Gives it back when the queue
    /// is full or the applier thread is gone.
    pub fn submit(
        &self,
        session: SessionId,
        request: SettingsRequest,
    ) -> Result<(), SettingsRequest> {
        let addressed = Addressed {
            session: Some(session),
            body: request,
        };
        self.requests
            .try_send(addressed)
            .map_err(|error| match error {
                TrySendError::Full(addressed) | TrySendError::Disconnected(addressed) => {
                    addressed.body
                }
            })
    }

    /// Next reply for `session`; replies for other sessions are dropped.
    pub fn next_reply(&self, session: SessionId) -> Option<SettingsReply> {
        while let Ok(reply) = self.replies.try_recv() {
            if reply.session.is_none_or(|target| target == session) {
                return Some(reply.body);
            }
        }
        None
    }
}

/// Applier-thread end of [`settings_link`].
pub struct SettingsHost {
    requests: Receiver<Addressed<SettingsRequest>>,
    replies: Sender<Addressed<SettingsReply>>,
    published_revision: Option<u32>,
}

impl SettingsHost {
    /// Answers the pending headset requests through `applier`, then publishes
    /// the snapshot if the revision changed since the last call (also after
    /// stdin changes). Returns lines for the operator log.
    pub fn serve(
        &mut self,
        applier: &mut ControlApplier,
        stream: &mut impl StreamControl,
    ) -> Vec<String> {
        let revision_before = applier.revision();
        let mut log = Vec::new();
        while let Ok(request) = self.requests.try_recv() {
            let reply = match request.body {
                SettingsRequest::Query => snapshot_reply(&applier.snapshot()),
                SettingsRequest::Update {
                    update_sequence,
                    base_revision,
                    changes,
                } => {
                    let (results, lines) = apply_update(applier, stream, base_revision, &changes);
                    log.extend(lines.into_iter().map(|line| format!("QUEST {line}")));
                    SettingsReply::Result {
                        update_sequence,
                        revision: applier.revision(),
                        results,
                    }
                }
            };
            self.send(request.session, reply);
        }
        let revision = applier.revision();
        if self.published_revision != Some(revision) {
            // The first call only records the starting revision unless a
            // request processed in that same call advanced it.
            if self.published_revision.is_some() || revision != revision_before {
                self.send(None, snapshot_reply(&applier.snapshot()));
            }
            self.published_revision = Some(revision);
        }
        log
    }

    fn send(&self, session: Option<SessionId>, body: SettingsReply) {
        // The network thread is gone only when the server is stopping.
        let _ = self.replies.send(Addressed { session, body });
    }
}

/// Applies one `SettingsUpdate`. Results follow the request order: unknown
/// IDs are `Unsupported`, a stale base revision applies nothing.
fn apply_update(
    applier: &mut ControlApplier,
    stream: &mut impl StreamControl,
    base_revision: u32,
    changes: &[wire::SettingEntry],
) -> (Vec<wire::SettingResult>, Vec<String>) {
    let result = |id, outcome| wire::SettingResult { id, outcome };
    if base_revision != applier.revision() {
        let line = format!(
            "update for revision {base_revision} ignored: settings are at revision {}",
            applier.revision()
        );
        let results = changes
            .iter()
            .map(|change| result(change.id, wire::SettingOutcome::Stale))
            .collect();
        return (results, vec![line]);
    }
    let mut outcomes: Vec<Option<wire::SettingOutcome>> = vec![None; changes.len()];
    let mut known: Vec<SettingChange> = Vec::with_capacity(changes.len());
    for (index, change) in changes.iter().enumerate() {
        match SettingKey::from_id(change.id.get()) {
            None => outcomes[index] = Some(wire::SettingOutcome::Unsupported),
            Some(key) => match value_from_wire(change.value) {
                Some(value) => known.push(SettingChange::new(key, value)),
                None => {
                    outcomes[index] = Some(wire::SettingOutcome::Rejected(
                        wire::RejectReason::WrongKind,
                    ));
                }
            },
        }
    }
    let mut lines = Vec::new();
    if !known.is_empty() {
        let report = applier.apply(&known, stream);
        for (index, change) in changes.iter().enumerate() {
            if outcomes[index].is_some() {
                continue;
            }
            outcomes[index] = SettingKey::from_id(change.id.get())
                .and_then(|key| report.outcome(key))
                .map(outcome_to_wire);
        }
        lines = report.messages;
    }
    let results = changes
        .iter()
        .zip(outcomes)
        .map(|(change, outcome)| {
            result(
                change.id,
                outcome.unwrap_or(wire::SettingOutcome::Rejected(wire::RejectReason::Failed)),
            )
        })
        .collect();
    (results, lines)
}

fn snapshot_reply(snapshot: &SettingsSnapshot) -> SettingsReply {
    SettingsReply::Snapshot {
        revision: snapshot.revision,
        settings: snapshot_to_wire(snapshot),
    }
}

/// Settings 15–17 (RFC-0007 §3): listed only to sessions that negotiated
/// `SSW_V1`.
pub fn is_ssw_setting(id: wire::SettingId) -> bool {
    [
        wire::SettingId::SSW_MODE,
        wire::SettingId::SSW_MOTION_BUDGET_KBPS,
        wire::SettingId::SSW_ESTIMATOR,
    ]
    .contains(&id)
}

/// Settings 18–19 (RFC-0008 §3): listed only to sessions that negotiated
/// `AUDIO_V1`.
pub fn is_audio_setting(id: wire::SettingId) -> bool {
    [
        wire::SettingId::AUDIO_ENABLED,
        wire::SettingId::AUDIO_VOLUME_PERCENT,
    ]
    .contains(&id)
}

/// Settings 20–21 (RFC-0008 §3): listed only to sessions that negotiated
/// `MIC_V1`.
pub fn is_mic_setting(id: wire::SettingId) -> bool {
    [
        wire::SettingId::MIC_ENABLED,
        wire::SettingId::MIC_GAIN_PERCENT,
    ]
    .contains(&id)
}

/// Settings 22–23 (desktop resolution and bitrate): listed only to sessions
/// that negotiated `DESKTOP_LAYER_V1`.
pub fn is_desktop_layer_setting(id: wire::SettingId) -> bool {
    [
        wire::SettingId::DESKTOP_RESOLUTION,
        wire::SettingId::DESKTOP_BITRATE_KBPS,
    ]
    .contains(&id)
}

/// Settings 29–36 (RFC-0010): listed only to sessions that negotiated
/// `STREAMERS_V1`.
pub fn is_streamers_setting(id: wire::SettingId) -> bool {
    (wire::SettingId::CLIPS_ENABLED.get()..=wire::SettingId::CLIP_CODEC.get()).contains(&id.get())
}

/// Every snapshot entry as a wire descriptor.
pub fn snapshot_to_wire(snapshot: &SettingsSnapshot) -> Vec<wire::SettingDescriptor> {
    snapshot
        .entries
        .iter()
        .map(|entry| wire::SettingDescriptor {
            id: key_to_wire(entry.key),
            value: value_to_wire(entry.value),
            range: range_to_wire(entry.range),
            apply: match entry.apply {
                ApplyClass::Live => wire::SettingApply::Live,
                ApplyClass::RestartsStream => wire::SettingApply::RestartsStream,
                ApplyClass::NextLaunch => wire::SettingApply::NextLaunch,
            },
        })
        .collect()
}

fn key_to_wire(key: SettingKey) -> wire::SettingId {
    wire::SettingId::new(key.id()).expect("setting keys start at 1")
}

fn value_to_wire(value: SettingValue) -> wire::SettingValue {
    match value {
        SettingValue::Bool(value) => wire::SettingValue::Bool(value),
        SettingValue::U32(value) => wire::SettingValue::U32(value),
        SettingValue::Choice(index) => wire::SettingValue::Enum(index),
    }
}

/// `None` for kinds no server setting uses (`F32`).
fn value_from_wire(value: wire::SettingValue) -> Option<SettingValue> {
    match value {
        wire::SettingValue::Bool(value) => Some(SettingValue::Bool(value)),
        wire::SettingValue::U32(value) => Some(SettingValue::U32(value)),
        wire::SettingValue::Enum(index) => Some(SettingValue::Choice(index)),
        wire::SettingValue::F32(_) => None,
    }
}

fn range_to_wire(range: SettingRange) -> wire::SettingRange {
    match range {
        SettingRange::Bool => wire::SettingRange::Bool,
        SettingRange::U32 { min, max, step } => wire::SettingRange::U32 {
            minimum: min,
            maximum: max,
            step: step.max(1),
        },
        SettingRange::Choice { options } => wire::SettingRange::Enum {
            options: u8::try_from(options.len()).unwrap_or(u8::MAX),
        },
    }
}

fn outcome_to_wire(outcome: SettingOutcome) -> wire::SettingOutcome {
    match outcome {
        SettingOutcome::Applied => wire::SettingOutcome::Applied,
        SettingOutcome::RestartsStream => wire::SettingOutcome::RestartsStream,
        SettingOutcome::NextLaunch => wire::SettingOutcome::NextLaunch,
        SettingOutcome::Rejected(reason) => wire::SettingOutcome::Rejected(match reason {
            RejectReason::WrongKind => wire::RejectReason::WrongKind,
            RejectReason::OutOfRange => wire::RejectReason::OutOfRange,
            RejectReason::Conflict => wire::RejectReason::Conflict,
            RejectReason::Failed => wire::RejectReason::Failed,
        }),
    }
}

#[cfg(test)]
mod tests {
    use snail_gpu::ResampleQuality;

    use super::super::settings::ServerSettings;
    use super::*;
    use crate::ssw_send::SswMode;

    /// Accepts everything and records the calls.
    #[derive(Default)]
    struct Recorder(Vec<String>);

    impl StreamControl for Recorder {
        fn restart_stream(&mut self, w: u32, h: u32, mhz: u32, bps: u32) -> Result<(), String> {
            self.0.push(format!("restart {w}x{h}@{mhz} {bps}"));
            Ok(())
        }
        fn set_bitrate(&mut self, bps: u32) -> Result<u32, String> {
            self.0.push(format!("bitrate {bps}"));
            Ok(bps)
        }
        fn set_abr(&mut self, enabled: bool) -> Result<(), String> {
            self.0.push(format!("abr {enabled}"));
            Ok(())
        }
        fn set_resample(&mut self, quality: ResampleQuality) -> Result<(), String> {
            self.0.push(format!("resample {}", quality.as_str()));
            Ok(())
        }
        fn set_drs_bounds(&mut self, min: u16, max: u16) -> Result<(), String> {
            self.0.push(format!("bounds {min}..{max}"));
            Ok(())
        }
        fn set_manual_scale(&mut self, mille: u16) -> Result<(), String> {
            self.0.push(format!("scale {mille}"));
            Ok(())
        }
        fn set_auto_drs(&mut self, enabled: bool) -> Result<(), String> {
            self.0.push(format!("drs {enabled}"));
            Ok(())
        }
        fn set_ssw(&mut self, mode: SswMode, budget_kbps: u32) -> Result<(), String> {
            self.0.push(format!("ssw {} {budget_kbps}", mode.name()));
            Ok(())
        }
    }

    fn id(value: u16) -> wire::SettingId {
        wire::SettingId::new(value).unwrap()
    }

    fn entry(value: u16, setting: wire::SettingValue) -> wire::SettingEntry {
        wire::SettingEntry {
            id: id(value),
            value: setting,
        }
    }

    fn session(value: u128) -> SessionId {
        SessionId::new(value)
    }

    #[test]
    fn ssw_settings_are_15_to_17() {
        let ids: Vec<u16> = SettingKey::ALL
            .into_iter()
            .map(key_to_wire)
            .filter(|id| is_ssw_setting(*id))
            .map(wire::SettingId::get)
            .collect();
        assert_eq!(ids, [15, 16, 17]);
    }

    #[test]
    fn server_keys_match_the_wire_registry() {
        let registry = [
            (SettingKey::BitrateKbps, wire::SettingId::BITRATE_KBPS),
            (
                SettingKey::RenderScalePercent,
                wire::SettingId::RENDER_SCALE_PERCENT,
            ),
            (SettingKey::EyeWidth, wire::SettingId::EYE_WIDTH),
            (SettingKey::EyeHeight, wire::SettingId::EYE_HEIGHT),
            (SettingKey::RefreshHz, wire::SettingId::REFRESH_HZ),
            (SettingKey::Codec, wire::SettingId::CODEC),
            (SettingKey::Abr, wire::SettingId::ABR),
            (SettingKey::AutoDrs, wire::SettingId::AUTO_DRS),
            (SettingKey::DrsMinPercent, wire::SettingId::DRS_MIN_PERCENT),
            (SettingKey::DrsMaxPercent, wire::SettingId::DRS_MAX_PERCENT),
            (SettingKey::Resample, wire::SettingId::RESAMPLE),
            (SettingKey::SswMode, wire::SettingId::SSW_MODE),
            (
                SettingKey::SswMotionBudgetKbps,
                wire::SettingId::SSW_MOTION_BUDGET_KBPS,
            ),
            (SettingKey::SswEstimator, wire::SettingId::SSW_ESTIMATOR),
            (SettingKey::AudioEnabled, wire::SettingId::AUDIO_ENABLED),
            (
                SettingKey::AudioVolumePercent,
                wire::SettingId::AUDIO_VOLUME_PERCENT,
            ),
            (SettingKey::MicEnabled, wire::SettingId::MIC_ENABLED),
            (
                SettingKey::MicGainPercent,
                wire::SettingId::MIC_GAIN_PERCENT,
            ),
            (
                SettingKey::DesktopResolution,
                wire::SettingId::DESKTOP_RESOLUTION,
            ),
            (
                SettingKey::DesktopBitrateKbps,
                wire::SettingId::DESKTOP_BITRATE_KBPS,
            ),
            (SettingKey::ClipsEnabled, wire::SettingId::CLIPS_ENABLED),
            (SettingKey::ClipSeconds, wire::SettingId::CLIP_SECONDS),
            (SettingKey::ClipQuality, wire::SettingId::CLIP_QUALITY),
            (SettingKey::ClipMic, wire::SettingId::CLIP_MIC),
            (SettingKey::MirrorEnabled, wire::SettingId::MIRROR_ENABLED),
            (
                SettingKey::SpectatorResolution,
                wire::SettingId::SPECTATOR_RESOLUTION,
            ),
            (SettingKey::SpectatorView, wire::SettingId::SPECTATOR_VIEW),
            (SettingKey::ClipCodec, wire::SettingId::CLIP_CODEC),
            (
                SettingKey::ControllerSafeguards,
                wire::SettingId::CONTROLLER_SAFEGUARDS,
            ),
        ];
        assert_eq!(registry.len(), SettingKey::ALL.len());
        for (key, wire_id) in registry {
            assert_eq!(key_to_wire(key), wire_id, "{key:?}");
        }
    }

    #[test]
    fn snapshot_descriptors_are_valid_on_the_wire() {
        let snapshot = ServerSettings::default().snapshot(3);
        let settings = snapshot_to_wire(&snapshot);
        assert_eq!(settings.len(), SettingKey::ALL.len());
        for descriptor in &settings {
            assert!(
                descriptor.range.contains(descriptor.value),
                "{descriptor:?}"
            );
        }
        let codec = settings
            .iter()
            .find(|descriptor| descriptor.id == wire::SettingId::CODEC)
            .unwrap();
        assert_eq!(codec.range, wire::SettingRange::Enum { options: 3 });
        assert_eq!(codec.apply, wire::SettingApply::NextLaunch);

        let reply = snapshot_reply(&snapshot);
        let mut bytes = [0_u8; wire::MAX_RELIABLE_MESSAGE_BYTES];
        let envelope = wire::Envelope {
            version: wire::current_version(),
            session_id: session(1),
            message: reply.message(wire::Sequence::new(2)),
        };
        let written = wire::encode_message(&envelope, &mut bytes).unwrap();
        assert_eq!(wire::decode_message(&bytes[..written]).unwrap(), envelope);
    }

    #[test]
    fn update_applies_known_ids_and_reports_unknown_ones() {
        let (mut host, link) = settings_link();
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        host.serve(&mut applier, &mut stream);

        let update = SettingsRequest::Update {
            update_sequence: wire::Sequence::new(9),
            base_revision: 1,
            changes: vec![
                entry(1, wire::SettingValue::U32(20_000)),
                entry(99, wire::SettingValue::Bool(true)),
                entry(7, wire::SettingValue::F32(1.0)),
                entry(2, wire::SettingValue::U32(10)),
            ],
        };
        link.submit(session(5), update).unwrap();
        let log = host.serve(&mut applier, &mut stream);
        assert_eq!(stream.0, ["bitrate 20000000"]);
        assert!(log
            .iter()
            .any(|line| line == "QUEST SET bitrate_mbps = 20 Mbps"));

        let Some(SettingsReply::Result {
            update_sequence,
            revision,
            results,
        }) = link.next_reply(session(5))
        else {
            panic!("expected a result");
        };
        assert_eq!((update_sequence, revision), (wire::Sequence::new(9), 2));
        let outcomes: Vec<_> = results.iter().map(|result| result.outcome).collect();
        assert_eq!(
            outcomes,
            [
                wire::SettingOutcome::Applied,
                wire::SettingOutcome::Unsupported,
                wire::SettingOutcome::Rejected(wire::RejectReason::WrongKind),
                wire::SettingOutcome::Rejected(wire::RejectReason::OutOfRange),
            ]
        );
        // The revision changed, so the new snapshot follows the result.
        let Some(SettingsReply::Snapshot { revision, settings }) = link.next_reply(session(5))
        else {
            panic!("expected the new snapshot");
        };
        assert_eq!(revision, 2);
        assert!(settings.contains(&wire::SettingDescriptor {
            id: wire::SettingId::BITRATE_KBPS,
            value: wire::SettingValue::U32(20_000),
            range: wire::SettingRange::U32 {
                minimum: 1_000,
                maximum: 100_000,
                step: 1_000,
            },
            apply: wire::SettingApply::Live,
        }));
        assert_eq!(link.next_reply(session(5)), None);
    }

    #[test]
    fn stale_updates_change_nothing() {
        let (mut host, link) = settings_link();
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        host.serve(&mut applier, &mut stream);
        link.submit(
            session(1),
            SettingsRequest::Update {
                update_sequence: wire::Sequence::new(4),
                base_revision: 7,
                changes: vec![entry(7, wire::SettingValue::Bool(false))],
            },
        )
        .unwrap();
        host.serve(&mut applier, &mut stream);
        assert!(stream.0.is_empty());
        assert_eq!(
            link.next_reply(session(1)),
            Some(SettingsReply::Result {
                update_sequence: wire::Sequence::new(4),
                revision: 1,
                results: vec![wire::SettingResult {
                    id: wire::SettingId::ABR,
                    outcome: wire::SettingOutcome::Stale,
                }],
            })
        );
        assert_eq!(link.next_reply(session(1)), None, "revision unchanged");
    }

    #[test]
    fn query_replies_go_to_the_asking_session_and_broadcasts_to_any() {
        let (mut host, link) = settings_link();
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();
        host.serve(&mut applier, &mut stream);
        link.submit(session(1), SettingsRequest::Query).unwrap();
        host.serve(&mut applier, &mut stream);
        assert_eq!(link.next_reply(session(2)), None, "not for session 2");

        // A change typed on stdin is published to whichever session is open.
        applier.apply(
            &[SettingChange::new(
                SettingKey::Abr,
                SettingValue::Bool(false),
            )],
            &mut stream,
        );
        host.serve(&mut applier, &mut stream);
        assert!(matches!(
            link.next_reply(session(2)),
            Some(SettingsReply::Snapshot { revision: 2, .. })
        ));

        // A new session starts without leftovers.
        link.submit(session(2), SettingsRequest::Query).unwrap();
        host.serve(&mut applier, &mut stream);
        link.begin_session();
        assert_eq!(link.next_reply(session(3)), None);
    }

    #[test]
    fn a_full_queue_fails_the_update_instead_of_waiting() {
        let (_host, link) = settings_link();
        for _ in 0..MAX_PENDING_SETTINGS_REQUESTS {
            link.submit(session(1), SettingsRequest::Query).unwrap();
        }
        let update = SettingsRequest::Update {
            update_sequence: wire::Sequence::new(3),
            base_revision: 1,
            changes: vec![entry(1, wire::SettingValue::U32(5_000))],
        };
        let refused = link.submit(session(1), update).unwrap_err();
        let Some(SettingsReply::Result { results, .. }) = refused.unserved_reply() else {
            panic!("an update is always answered");
        };
        assert_eq!(
            results[0].outcome,
            wire::SettingOutcome::Rejected(wire::RejectReason::Failed)
        );
        assert_eq!(SettingsRequest::Query.unserved_reply(), None);
    }

    #[test]
    fn first_serve_publishes_snapshot_when_an_update_changes_revision() {
        let (mut host, link) = settings_link();
        let mut applier = ControlApplier::new(ServerSettings::default());
        let mut stream = Recorder::default();

        // Queued before `host.serve` has ever been called.
        link.submit(
            session(1),
            SettingsRequest::Update {
                update_sequence: wire::Sequence::new(1),
                base_revision: 1,
                changes: vec![entry(7, wire::SettingValue::Bool(false))],
            },
        )
        .unwrap();
        host.serve(&mut applier, &mut stream);
        assert!(matches!(
            link.next_reply(session(1)),
            Some(SettingsReply::Result { revision: 2, .. })
        ));
        assert!(matches!(
            link.next_reply(session(1)),
            Some(SettingsReply::Snapshot { revision: 2, .. })
        ));
        assert_eq!(link.next_reply(session(1)), None);
    }
}
