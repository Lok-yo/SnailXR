//! The PC's settings as the headset sees them (UX-5, protocol v0.7 with
//! `SETTINGS_V1`).
//!
//! The network worker is the only writer of what the server reports. The menu
//! (UX-9) reads it and asks for changes through [`RemoteSettingsHandle`]:
//!
//! - [`RemoteSettingsHandle::revision`] is one atomic load; lock only when it
//!   changed.
//! - [`RemoteSettingsHandle::request_update`] queues one batch on top of the
//!   current snapshot. One update is in flight at a time; its answer lands in
//!   [`RemoteSettings::last_result`] and the server follows it with a new
//!   snapshot when anything changed.
//!
//! With an older PC (v0.5/v0.6) or one without settings, `available` stays
//! false and nothing is ever sent.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use snail_protocol::{
    ClipAction, ClipCommand, ClipResult, Message, Sequence, SettingDescriptor, SettingEntry,
    SettingId, SettingResult, StreamersStatus, MAX_UPDATE_SETTINGS,
};

/// What the menu can show about the PC's settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RemoteSettings {
    /// The session negotiated settings; false with older PCs and between
    /// sessions.
    pub available: bool,
    /// Latest snapshot; `None` until the PC answers.
    pub snapshot: Option<RemoteSnapshot>,
    /// Update waiting to be sent or answered.
    pub pending: Option<PendingUpdate>,
    /// Answer to the last update of this session.
    pub last_result: Option<UpdateResult>,
    /// Clips and OBS mirror of the PC (`STREAMERS_V1`, RFC-0010).
    pub streamers: StreamersRemote,
}

/// What the headset knows about the PC's clips and OBS mirror.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct StreamersRemote {
    /// The session negotiated `STREAMERS_V1`.
    pub available: bool,
    /// The session negotiated `SPACE_DRAG_V1` (MB-2): the PC understands the
    /// synthetic drag bits of the left controller.
    pub space_drag: bool,
    /// Latest state report.
    pub status: Option<StreamersStatus>,
    /// A save asked for by the menu or the watch.
    pub save: Option<ClipSave>,
    /// Outcome of the last finished save (`Saved`, `Failed`, `Empty`, …).
    pub last_save: Option<ClipSaveOutcome>,
}

/// A save in progress.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ClipSave {
    /// Local request number.
    pub request: u32,
    /// Control sequence once sent; the PC's answers carry it.
    pub sent_as: Option<Sequence>,
    /// The PC accepted it and is writing the file.
    pub accepted: bool,
}

/// How a save ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ClipSaveOutcome {
    pub request: u32,
    pub result: ClipResult,
}

/// Every setting the PC exposes, with ranges.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RemoteSnapshot {
    pub revision: u32,
    pub settings: Vec<SettingDescriptor>,
}

impl RemoteSnapshot {
    pub(crate) fn get(&self, id: SettingId) -> Option<&SettingDescriptor> {
        self.settings.iter().find(|descriptor| descriptor.id == id)
    }
}

/// One batch of changes asked for by the menu.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingUpdate {
    /// Local number returned by [`RemoteSettingsHandle::request_update`].
    pub request: u32,
    pub base_revision: u32,
    pub changes: Vec<SettingEntry>,
    /// Control sequence once sent; the answer carries it back.
    pub sent_as: Option<Sequence>,
}

/// The PC's answer to one update.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UpdateResult {
    pub request: u32,
    /// Settings revision after the batch (0 if the PC could not take it).
    pub revision: u32,
    /// One result per change, in request order.
    pub results: Vec<SettingResult>,
}

/// Why [`RemoteSettingsHandle::request_update`] did not queue anything.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UpdateRefused {
    /// No session, or the PC does not support settings.
    Unavailable,
    /// The PC has not sent its settings yet.
    NoSnapshot,
    /// The previous update has not been answered yet.
    Busy,
    /// Zero changes, more than [`MAX_UPDATE_SETTINGS`], or a repeated ID.
    InvalidBatch,
}

/// A message the worker should send.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outgoing {
    Query,
    Update {
        base_revision: u32,
        changes: Vec<SettingEntry>,
    },
    /// Write the PC's clip replay buffer (`STREAMERS_V1`).
    Clip(ClipCommand),
}

struct State {
    settings: RemoteSettings,
    query_wanted: bool,
    next_request: u32,
    session_generation: u64,
    save_started_at: Option<std::time::Instant>,
}

struct Shared {
    revision: AtomicU64,
    /// Something to send; checked by the worker without locking.
    outgoing: AtomicBool,
    state: Mutex<State>,
}

/// Shared settings state: one writer of server data (the worker), any number
/// of readers and requesters.
#[derive(Clone)]
pub(crate) struct RemoteSettingsHandle {
    shared: Arc<Shared>,
}

impl Default for RemoteSettingsHandle {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                revision: AtomicU64::new(0),
                outgoing: AtomicBool::new(false),
                state: Mutex::new(State {
                    settings: RemoteSettings::default(),
                    query_wanted: false,
                    next_request: 1,
                    session_generation: 0,
                    save_started_at: None,
                }),
            }),
        }
    }
}

impl RemoteSettingsHandle {
    /// Increments on every change; compare before calling [`Self::snapshot`].
    pub(crate) fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    /// Monotonic counter bumped on session start/end so the menu can drop stale state.
    pub(crate) fn session_generation(&self) -> u64 {
        self.lock().session_generation
    }

    pub(crate) fn snapshot(&self) -> RemoteSettings {
        self.lock().settings.clone()
    }

    /// Queues `changes` on top of the current snapshot. Returns the request
    /// number that [`UpdateResult::request`] will carry.
    pub(crate) fn request_update(&self, changes: &[SettingEntry]) -> Result<u32, UpdateRefused> {
        let unique = changes
            .iter()
            .enumerate()
            .all(|(index, change)| changes[..index].iter().all(|seen| seen.id != change.id));
        if changes.is_empty() || changes.len() > MAX_UPDATE_SETTINGS || !unique {
            return Err(UpdateRefused::InvalidBatch);
        }
        let mut state = self.lock();
        if !state.settings.available {
            return Err(UpdateRefused::Unavailable);
        }
        let Some(base_revision) = state.settings.snapshot.as_ref().map(|s| s.revision) else {
            return Err(UpdateRefused::NoSnapshot);
        };
        if state.settings.pending.is_some() {
            return Err(UpdateRefused::Busy);
        }
        let request = state.next_request;
        state.next_request = state.next_request.wrapping_add(1).max(1);
        state.settings.pending = Some(PendingUpdate {
            request,
            base_revision,
            changes: changes.to_vec(),
            sent_as: None,
        });
        self.changed(&state);
        Ok(request)
    }

    /// Asks the PC to save a clip. Returns the request number that
    /// [`ClipSaveOutcome::request`] will carry.
    pub(crate) fn request_clip_save(&self) -> Result<u32, UpdateRefused> {
        let mut state = self.lock();
        if !state.settings.streamers.available {
            return Err(UpdateRefused::Unavailable);
        }
        if state.settings.streamers.save.is_some() {
            return Err(UpdateRefused::Busy);
        }
        let request = state.next_request;
        state.next_request = state.next_request.wrapping_add(1).max(1);
        state.settings.streamers.save = Some(ClipSave {
            request,
            sent_as: None,
            accepted: false,
        });
        state.save_started_at = Some(std::time::Instant::now());
        self.changed(&state);
        Ok(request)
    }

    /// Expires a stuck save request so the UI cannot stay in `Saving` forever.
    pub(crate) fn expire_stale_save(
        &self,
        unaccepted_max: std::time::Duration,
        accepted_max: std::time::Duration,
    ) -> Option<ClipSaveOutcome> {
        let mut state = self.lock();
        let save = state.settings.streamers.save?;
        let started_at = state.save_started_at?;
        let limit = if save.accepted {
            accepted_max
        } else {
            unaccepted_max
        };
        if started_at.elapsed() < limit {
            return None;
        }
        state.settings.streamers.save = None;
        state.save_started_at = None;
        let outcome = ClipSaveOutcome {
            request: save.request,
            result: ClipResult::Failed,
        };
        state.settings.streamers.last_save = Some(outcome);
        self.changed(&state);
        Some(outcome)
    }

    /// Clears a pending update or clip save when the session refuses to send it.
    pub(crate) fn cancel_rejected_outgoing(&self, sequence: Sequence) {
        let mut state = self.lock();
        let mut touched = false;
        if state
            .settings
            .pending
            .as_ref()
            .is_some_and(|pending| pending.sent_as == Some(sequence))
        {
            state.settings.pending = None;
            touched = true;
        }
        if let Some(save) = state
            .settings
            .streamers
            .save
            .filter(|save| save.sent_as == Some(sequence))
        {
            state.settings.streamers.save = None;
            state.save_started_at = None;
            state.settings.streamers.last_save = Some(ClipSaveOutcome {
                request: save.request,
                result: ClipResult::Disabled,
            });
            touched = true;
        }
        if touched {
            self.changed(&state);
        }
    }

    /// Worker: a session started; `available` if it negotiated
    /// `STREAMERS_V1`. Call after [`Self::begin_session`].
    pub(crate) fn begin_streamers(&self, available: bool) {
        let mut state = self.lock();
        state.settings.streamers = StreamersRemote {
            available,
            ..StreamersRemote::default()
        };
        self.changed(&state);
    }

    /// Worker: a session started; `available` if it negotiated
    /// `SPACE_DRAG_V1`. Call after [`Self::begin_streamers`].
    pub(crate) fn begin_space_drag(&self, available: bool) {
        let mut state = self.lock();
        state.settings.streamers.space_drag = available;
        self.changed(&state);
    }

    /// Asks the PC for its settings again.
    pub(crate) fn request_refresh(&self) {
        let mut state = self.lock();
        if state.settings.available {
            state.query_wanted = true;
            self.changed(&state);
        }
    }

    /// Worker: a session started; `available` if it negotiated settings, in
    /// which case the first query is queued.
    pub(crate) fn begin_session(&self, available: bool) {
        let mut state = self.lock();
        state.session_generation = state.session_generation.wrapping_add(1);
        state.save_started_at = None;
        state.settings = RemoteSettings {
            available,
            ..RemoteSettings::default()
        };
        state.query_wanted = available;
        self.changed(&state);
    }

    /// Worker: the session ended. An unanswered update is dropped.
    pub(crate) fn end_session(&self) {
        let mut state = self.lock();
        let was_open = state.settings.available
            || state.settings.streamers.available
            || state.settings.streamers.space_drag;
        if state.settings != RemoteSettings::default() || state.query_wanted || was_open {
            if was_open {
                state.session_generation = state.session_generation.wrapping_add(1);
            }
            state.save_started_at = None;
            state.settings = RemoteSettings::default();
            state.query_wanted = false;
            self.changed(&state);
        }
    }

    /// Worker: cheap check before [`Self::take_outgoing`].
    pub(crate) fn has_outgoing(&self) -> bool {
        self.shared.outgoing.load(Ordering::Acquire)
    }

    /// Worker: the next message to send as `sequence`. Updates go first.
    pub(crate) fn take_outgoing(&self, sequence: Sequence) -> Option<Outgoing> {
        let mut state = self.lock();
        let outgoing = if let Some(pending) = state
            .settings
            .pending
            .as_mut()
            .filter(|pending| pending.sent_as.is_none())
        {
            pending.sent_as = Some(sequence);
            Some(Outgoing::Update {
                base_revision: pending.base_revision,
                changes: pending.changes.clone(),
            })
        } else if state.query_wanted {
            state.query_wanted = false;
            Some(Outgoing::Query)
        } else if let Some(save) = state
            .settings
            .streamers
            .save
            .as_mut()
            .filter(|save| save.sent_as.is_none())
        {
            save.sent_as = Some(sequence);
            Some(Outgoing::Clip(ClipCommand {
                sequence,
                action: ClipAction::Save,
            }))
        } else {
            None
        };
        if outgoing.is_some() {
            self.changed(&state);
        }
        outgoing
    }

    /// Worker: stores a `SettingsSnapshot` or `SettingsResult`. Returns false
    /// for anything else, or a result that answers no pending update.
    pub(crate) fn receive(&self, message: &Message<'_>) -> bool {
        let mut state = self.lock();
        if let Message::StreamersStatus(status) = message {
            if !state.settings.streamers.available {
                return false;
            }
            let streamers = &mut state.settings.streamers;
            streamers.status = Some(*status);
            let answers = streamers
                .save
                .is_some_and(|save| save.sent_as == Some(status.sequence));
            let finished = if answers {
                match status.result {
                    ClipResult::Accepted => {
                        if let Some(save) = streamers.save.as_mut() {
                            save.accepted = true;
                        }
                        false
                    }
                    ClipResult::Report => false,
                    result => {
                        let save = streamers.save.take().expect("checked above");
                        streamers.last_save = Some(ClipSaveOutcome {
                            request: save.request,
                            result,
                        });
                        true
                    }
                }
            } else {
                false
            };
            if finished {
                state.save_started_at = None;
            }
            self.changed(&state);
            return true;
        }
        if !state.settings.available {
            return false;
        }
        match message {
            Message::SettingsSnapshot(snapshot) => {
                state.settings.snapshot = Some(RemoteSnapshot {
                    revision: snapshot.revision,
                    settings: snapshot.settings.iter().collect(),
                });
            }
            Message::SettingsResult(result) => {
                let answers = state.settings.pending.as_ref().is_some_and(|pending| {
                    pending.sent_as == Some(result.update_sequence)
                        && pending.changes.len() == result.results.len()
                        && pending
                            .changes
                            .iter()
                            .zip(result.results.iter())
                            .all(|(change, entry)| change.id == entry.id)
                });
                if !answers {
                    return false;
                }
                let pending = state.settings.pending.take().expect("checked above");
                state.settings.last_result = Some(UpdateResult {
                    request: pending.request,
                    revision: result.revision,
                    results: result.results.iter().collect(),
                });
            }
            _ => return false,
        }
        self.changed(&state);
        true
    }

    /// Publishes a change made under `state`'s lock.
    fn changed(&self, state: &State) {
        let outgoing = state.query_wanted
            || state
                .settings
                .pending
                .as_ref()
                .is_some_and(|pending| pending.sent_as.is_none())
            || state
                .settings
                .streamers
                .save
                .is_some_and(|save| save.sent_as.is_none());
        self.shared.outgoing.store(outgoing, Ordering::Release);
        self.shared.revision.fetch_add(1, Ordering::Release);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use snail_protocol::{
        SettingApply, SettingOutcome, SettingRange, SettingValue, SettingsResult, SettingsSnapshot,
        WireList,
    };

    use super::*;

    fn bitrate(kbps: u32) -> SettingEntry {
        SettingEntry {
            id: SettingId::BITRATE_KBPS,
            value: SettingValue::U32(kbps),
        }
    }

    fn snapshot_message(revision: u32, settings: &[SettingDescriptor]) -> Message<'_> {
        Message::SettingsSnapshot(SettingsSnapshot {
            sequence: Sequence::new(5),
            revision,
            settings: WireList::new(settings),
        })
    }

    const BITRATE: SettingDescriptor = SettingDescriptor {
        id: SettingId::BITRATE_KBPS,
        value: SettingValue::U32(8_000),
        range: SettingRange::U32 {
            minimum: 1_000,
            maximum: 100_000,
            step: 1_000,
        },
        apply: SettingApply::Live,
    };

    #[test]
    fn unavailable_sessions_send_and_accept_nothing() {
        let handle = RemoteSettingsHandle::default();
        handle.begin_session(false);
        assert!(!handle.has_outgoing());
        assert_eq!(handle.take_outgoing(Sequence::new(1)), None);
        assert!(!handle.receive(&snapshot_message(1, &[BITRATE])));
        assert_eq!(
            handle.request_update(&[bitrate(20_000)]),
            Err(UpdateRefused::Unavailable)
        );
        handle.request_refresh();
        assert!(!handle.has_outgoing());
    }

    #[test]
    fn query_snapshot_update_result() {
        let handle = RemoteSettingsHandle::default();
        handle.begin_session(true);
        assert_eq!(
            handle.request_update(&[bitrate(20_000)]),
            Err(UpdateRefused::NoSnapshot)
        );
        assert!(handle.has_outgoing());
        assert_eq!(
            handle.take_outgoing(Sequence::new(1)),
            Some(Outgoing::Query)
        );
        assert!(!handle.has_outgoing());

        let before = handle.revision();
        assert!(handle.receive(&snapshot_message(4, &[BITRATE])));
        assert!(handle.revision() > before);
        let snapshot = handle.snapshot().snapshot.unwrap();
        assert_eq!(snapshot.revision, 4);
        assert_eq!(snapshot.get(SettingId::BITRATE_KBPS), Some(&BITRATE));

        let request = handle.request_update(&[bitrate(20_000)]).unwrap();
        assert_eq!(
            handle.request_update(&[bitrate(30_000)]),
            Err(UpdateRefused::Busy)
        );
        assert_eq!(
            handle.take_outgoing(Sequence::new(2)),
            Some(Outgoing::Update {
                base_revision: 4,
                changes: vec![bitrate(20_000)],
            })
        );
        assert_eq!(handle.take_outgoing(Sequence::new(3)), None, "sent once");

        let results = [SettingResult {
            id: SettingId::BITRATE_KBPS,
            outcome: SettingOutcome::Applied,
        }];
        let answer = |update_sequence| {
            Message::SettingsResult(SettingsResult {
                sequence: Sequence::new(6),
                update_sequence: Sequence::new(update_sequence),
                revision: 5,
                results: WireList::new(&results),
            })
        };
        let wrong_id_results = [SettingResult {
            id: SettingId::ABR,
            outcome: SettingOutcome::Applied,
        }];
        let wrong_id = Message::SettingsResult(SettingsResult {
            sequence: Sequence::new(6),
            update_sequence: Sequence::new(2),
            revision: 5,
            results: WireList::new(&wrong_id_results),
        });
        assert!(!handle.receive(&wrong_id), "result IDs must match request");
        assert!(!handle.receive(&answer(9)), "answers another update");
        assert!(handle.receive(&answer(2)));
        let state = handle.snapshot();
        assert_eq!(state.pending, None);
        assert_eq!(
            state.last_result,
            Some(UpdateResult {
                request,
                revision: 5,
                results: results.to_vec(),
            })
        );
        assert!(!handle.receive(&answer(2)), "already answered");
    }

    #[test]
    fn batches_are_checked_before_queueing() {
        let handle = RemoteSettingsHandle::default();
        handle.begin_session(true);
        handle.take_outgoing(Sequence::new(1));
        handle.receive(&snapshot_message(1, &[BITRATE]));
        assert_eq!(handle.request_update(&[]), Err(UpdateRefused::InvalidBatch));
        assert_eq!(
            handle.request_update(&[bitrate(1_000), bitrate(2_000)]),
            Err(UpdateRefused::InvalidBatch)
        );
        let many = vec![bitrate(1_000); MAX_UPDATE_SETTINGS + 1];
        assert_eq!(
            handle.request_update(&many),
            Err(UpdateRefused::InvalidBatch)
        );
    }

    #[test]
    fn a_new_session_forgets_the_old_one() {
        let handle = RemoteSettingsHandle::default();
        handle.begin_session(true);
        handle.take_outgoing(Sequence::new(1));
        handle.receive(&snapshot_message(1, &[BITRATE]));
        handle.request_update(&[bitrate(2_000)]).unwrap();
        handle.end_session();
        assert_eq!(handle.snapshot(), RemoteSettings::default());
        assert!(!handle.has_outgoing());
        handle.begin_session(true);
        assert_eq!(
            handle.take_outgoing(Sequence::new(1)),
            Some(Outgoing::Query)
        );
    }

    fn status(sequence: u32, result: ClipResult) -> StreamersStatus {
        StreamersStatus {
            sequence: Sequence::new(sequence),
            result,
            flags: snail_protocol::StreamersFlags::RECORDING,
            codecs: 1,
            buffered_ms: 30_000,
            ram_kib: 80_000,
            last_clip_ms: 0,
            mirror_fps_x10: 0,
            saved_clips: 0,
        }
    }

    #[test]
    fn clip_save_is_sent_once_and_resolved_by_the_pc() {
        let handle = RemoteSettingsHandle::default();
        assert_eq!(handle.request_clip_save(), Err(UpdateRefused::Unavailable));
        handle.begin_session(true);
        handle.begin_streamers(true);
        assert_eq!(
            handle.take_outgoing(Sequence::new(1)),
            Some(Outgoing::Query)
        );
        // Unsolicited reports are stored.
        assert!(handle.receive(&Message::StreamersStatus(status(0, ClipResult::Report))));
        assert!(handle.snapshot().streamers.status.is_some());

        let request = handle.request_clip_save().unwrap();
        assert_eq!(handle.request_clip_save(), Err(UpdateRefused::Busy));
        assert!(handle.has_outgoing());
        assert_eq!(
            handle.take_outgoing(Sequence::new(2)),
            Some(Outgoing::Clip(ClipCommand {
                sequence: Sequence::new(2),
                action: ClipAction::Save,
            }))
        );
        assert!(!handle.has_outgoing());
        assert_eq!(handle.take_outgoing(Sequence::new(3)), None);
        // Accepted keeps it pending; a report for another sequence too.
        handle.receive(&Message::StreamersStatus(status(2, ClipResult::Accepted)));
        handle.receive(&Message::StreamersStatus(status(9, ClipResult::Saved)));
        let save = handle.snapshot().streamers.save.unwrap();
        assert!(save.accepted);
        handle.receive(&Message::StreamersStatus(status(2, ClipResult::Saved)));
        let streamers = handle.snapshot().streamers;
        assert_eq!(streamers.save, None);
        assert_eq!(
            streamers.last_save,
            Some(ClipSaveOutcome {
                request,
                result: ClipResult::Saved,
            })
        );
        // A new session forgets it.
        handle.begin_session(true);
        assert!(!handle.snapshot().streamers.available);
    }
}
