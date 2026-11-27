//! Fixed-capacity metadata for app-created `LOCAL` reference spaces.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, TryLockError};

use openxr_sys as xr;

use crate::pose_math::is_valid_xr_pose;

const SPACE_CAPACITY: usize = 32;
const SESSION_CAPACITY: usize = 8;

#[derive(Clone, Copy, Debug)]
struct SessionMetadata {
    session: xr::Session,
    running: bool,
    state: xr::SessionState,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SpaceMetadata {
    pub session: xr::Session,
    pub space: xr::Space,
    pub source_space_id: u64,
    pub pose_in_reference_space: xr::Posef,
    /// First display time for which the runtime has announced an origin change.
    pub invalid_from_xr_time: Option<xr::Time>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Lookup {
    Known(SpaceMetadata),
    Invalidated(SpaceMetadata),
    Unsupported,
    InactiveSession,
    Busy,
    Poisoned,
    Untrusted,
}

#[derive(Debug)]
struct State {
    entries: [Option<SpaceMetadata>; SPACE_CAPACITY],
    sessions: [Option<SessionMetadata>; SESSION_CAPACITY],
    next_source_space_id: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            entries: [None; SPACE_CAPACITY],
            sessions: [None; SESSION_CAPACITY],
            next_source_space_id: 1,
        }
    }
}

/// Per-instance finite registry. Frame-side lookups never wait for a writer.
#[derive(Debug, Default)]
pub(crate) struct SpaceRegistry {
    state: Mutex<State>,
    /// A dropped event must not leave apparently current metadata usable.
    event_metadata_lost: AtomicBool,
}

impl SpaceRegistry {
    pub fn record_session(&self, session: xr::Session) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(slot) = state.sessions.iter_mut().find(|entry| entry.is_none()) else {
            return false;
        };
        *slot = Some(SessionMetadata {
            session,
            running: false,
            state: xr::SessionState::UNKNOWN,
        });
        true
    }

    pub fn set_running(&self, session: xr::Session, running: bool) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(entry) = state
                .sessions
                .iter_mut()
                .flatten()
                .find(|entry| entry.session == session)
            {
                entry.running = running;
                if !running {
                    entry.state = xr::SessionState::UNKNOWN;
                }
            }
        }
    }

    pub fn observe_session_state(&self, session: xr::Session, lifecycle: xr::SessionState) {
        let Ok(mut state) = self.state.try_lock() else {
            self.event_metadata_lost.store(true, Ordering::Release);
            return;
        };
        if let Some(entry) = state
            .sessions
            .iter_mut()
            .flatten()
            .find(|entry| entry.session == session)
        {
            entry.state = lifecycle;
        }
    }

    /// Records only a successfully-created, well-formed app `LOCAL` space.
    /// Returns its stable logical id, or `None` when it must fail closed.
    pub fn record_local(
        &self,
        session: xr::Session,
        space: xr::Space,
        reference_space_type: xr::ReferenceSpaceType,
        pose_in_reference_space: xr::Posef,
    ) -> Option<u64> {
        if reference_space_type != xr::ReferenceSpaceType::LOCAL
            || !is_valid_xr_pose(pose_in_reference_space)
        {
            return None;
        }

        let mut state = self.state.lock().ok()?;
        if !state
            .sessions
            .iter()
            .flatten()
            .any(|entry| entry.session == session)
        {
            return None;
        }
        let slot = state.entries.iter().position(Option::is_none)?;
        let source_space_id = state.next_source_space_id;
        state.next_source_space_id = source_space_id.checked_add(1)?;
        state.entries[slot] = Some(SpaceMetadata {
            session,
            space,
            source_space_id,
            pose_in_reference_space,
            invalid_from_xr_time: None,
        });
        Some(source_space_id)
    }

    pub fn remove_space(&self, space: xr::Space) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(entry) = state
            .entries
            .iter_mut()
            .find(|entry| entry.is_some_and(|metadata| metadata.space == space))
        else {
            return false;
        };
        *entry = None;
        true
    }

    pub fn remove_session(&self, session: xr::Session) {
        if let Ok(mut state) = self.state.lock() {
            for entry in &mut state.entries {
                if entry.is_some_and(|metadata| metadata.session == session) {
                    *entry = None;
                }
            }
            for entry in &mut state.sessions {
                if entry.is_some_and(|metadata| metadata.session == session) {
                    *entry = None;
                }
            }
        }
    }

    /// Marks matching spaces unavailable from the announced origin-change time.
    pub fn observe_reference_change(
        &self,
        session: xr::Session,
        reference_space_type: xr::ReferenceSpaceType,
        change_time: xr::Time,
    ) -> bool {
        if reference_space_type != xr::ReferenceSpaceType::LOCAL {
            return false;
        }
        let Ok(mut state) = self.state.try_lock() else {
            self.event_metadata_lost.store(true, Ordering::Release);
            return false;
        };
        let mut matched = false;
        for entry in &mut state.entries {
            let Some(metadata) = entry else {
                continue;
            };
            if metadata.session == session {
                matched = true;
                metadata.invalid_from_xr_time = Some(metadata.invalid_from_xr_time.map_or(
                    change_time,
                    |previous| {
                        xr::Time::from_nanos(previous.as_nanos().min(change_time.as_nanos()))
                    },
                ));
            }
        }
        matched
    }

    /// Performs a callback-safe lookup; contention and unknown spaces reject.
    pub fn try_lookup(
        &self,
        session: xr::Session,
        space: xr::Space,
        display_time: xr::Time,
    ) -> Lookup {
        if self.event_metadata_lost.load(Ordering::Acquire) {
            return Lookup::Untrusted;
        }
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return Lookup::Busy,
            Err(TryLockError::Poisoned(_)) => return Lookup::Poisoned,
        };
        if self.event_metadata_lost.load(Ordering::Acquire) {
            return Lookup::Untrusted;
        }
        let active = state.sessions.iter().flatten().any(|entry| {
            entry.session == session
                && entry.running
                && matches!(
                    entry.state,
                    xr::SessionState::SYNCHRONIZED
                        | xr::SessionState::VISIBLE
                        | xr::SessionState::FOCUSED
                )
        });
        if !active {
            return Lookup::InactiveSession;
        }
        let Some(metadata) = state
            .entries
            .iter()
            .flatten()
            .find(|metadata| metadata.session == session && metadata.space == space)
        else {
            return Lookup::Unsupported;
        };
        if metadata
            .invalid_from_xr_time
            .is_some_and(|change_time| display_time.as_nanos() >= change_time.as_nanos())
        {
            Lookup::Invalidated(*metadata)
        } else {
            Lookup::Known(*metadata)
        }
    }
}

#[cfg(test)]
mod tests {
    use openxr_sys as xr;
    use openxr_sys::Handle;

    use super::{Lookup, SpaceRegistry, SPACE_CAPACITY};

    fn session(id: u64) -> xr::Session {
        xr::Session::from_raw(id)
    }

    fn space(id: u64) -> xr::Space {
        xr::Space::from_raw(id)
    }

    fn identity_pose() -> xr::Posef {
        xr::Posef {
            orientation: xr::Quaternionf {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 1.0,
            },
            position: xr::Vector3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
        }
    }

    fn activate(registry: &SpaceRegistry, session: xr::Session) {
        assert!(registry.record_session(session));
        registry.set_running(session, true);
        registry.observe_session_state(session, xr::SessionState::FOCUSED);
    }

    #[test]
    fn local_spaces_are_registered_with_logical_ids_and_removed() {
        let registry = SpaceRegistry::default();
        let session = session(1);
        let space = space(2);
        activate(&registry, session);
        let source_space_id = registry
            .record_local(
                session,
                space,
                xr::ReferenceSpaceType::LOCAL,
                identity_pose(),
            )
            .expect("valid local space is recorded");
        assert_eq!(source_space_id, 1);
        assert!(matches!(
            registry.try_lookup(session, space, xr::Time::from_nanos(10)),
            Lookup::Known(metadata) if metadata.source_space_id == source_space_id
        ));
        assert!(registry.remove_space(space));
        assert_eq!(
            registry.try_lookup(session, space, xr::Time::from_nanos(10)),
            Lookup::Unsupported
        );
    }

    #[test]
    fn unsupported_types_invalid_offsets_and_capacity_fail_closed() {
        let registry = SpaceRegistry::default();
        activate(&registry, session(1));
        assert_eq!(
            registry.record_local(
                session(1),
                space(1),
                xr::ReferenceSpaceType::STAGE,
                identity_pose(),
            ),
            None
        );
        let mut invalid = identity_pose();
        invalid.orientation.w = 0.0;
        assert_eq!(
            registry.record_local(session(1), space(1), xr::ReferenceSpaceType::LOCAL, invalid,),
            None
        );

        for id in 1..=SPACE_CAPACITY as u64 {
            assert!(registry
                .record_local(
                    session(1),
                    space(id),
                    xr::ReferenceSpaceType::LOCAL,
                    identity_pose(),
                )
                .is_some());
        }
        assert_eq!(
            registry.record_local(
                session(1),
                space(SPACE_CAPACITY as u64 + 1),
                xr::ReferenceSpaceType::LOCAL,
                identity_pose(),
            ),
            None
        );
    }

    #[test]
    fn reference_change_is_applied_only_at_or_after_change_time() {
        let registry = SpaceRegistry::default();
        let session = session(4);
        let space = space(5);
        activate(&registry, session);
        registry
            .record_local(
                session,
                space,
                xr::ReferenceSpaceType::LOCAL,
                identity_pose(),
            )
            .unwrap();

        assert!(registry.observe_reference_change(
            session,
            xr::ReferenceSpaceType::LOCAL,
            xr::Time::from_nanos(100),
        ));
        assert!(matches!(
            registry.try_lookup(session, space, xr::Time::from_nanos(99)),
            Lookup::Known(_)
        ));
        assert!(matches!(
            registry.try_lookup(session, space, xr::Time::from_nanos(100)),
            Lookup::Invalidated(_)
        ));
    }

    #[test]
    fn session_must_be_running_and_synchronized_and_teardown_forgets_spaces() {
        let registry = SpaceRegistry::default();
        let session = session(8);
        let space = space(9);
        assert!(registry.record_session(session));
        registry
            .record_local(
                session,
                space,
                xr::ReferenceSpaceType::LOCAL,
                identity_pose(),
            )
            .unwrap();
        assert_eq!(
            registry.try_lookup(session, space, xr::Time::from_nanos(1)),
            Lookup::InactiveSession
        );
        registry.set_running(session, true);
        registry.observe_session_state(session, xr::SessionState::FOCUSED);
        assert!(matches!(
            registry.try_lookup(session, space, xr::Time::from_nanos(1)),
            Lookup::Known(_)
        ));
        registry.observe_session_state(session, xr::SessionState::STOPPING);
        assert_eq!(
            registry.try_lookup(session, space, xr::Time::from_nanos(1)),
            Lookup::InactiveSession
        );
        registry.remove_session(session);
        activate(&registry, session);
        assert_eq!(
            registry.try_lookup(session, space, xr::Time::from_nanos(1)),
            Lookup::Unsupported
        );
    }

    #[test]
    fn contended_events_never_wait_or_leave_old_metadata_trusted() {
        for recenter in [false, true] {
            let registry = SpaceRegistry::default();
            let session = session(1);
            let space = space(2);
            activate(&registry, session);
            registry
                .record_local(
                    session,
                    space,
                    xr::ReferenceSpaceType::LOCAL,
                    identity_pose(),
                )
                .unwrap();
            let guard = registry.state.lock().unwrap();
            if recenter {
                assert!(!registry.observe_reference_change(
                    session,
                    xr::ReferenceSpaceType::LOCAL,
                    xr::Time::from_nanos(1)
                ));
            } else {
                registry.observe_session_state(session, xr::SessionState::STOPPING);
            }
            drop(guard);
            assert_eq!(
                registry.try_lookup(session, space, xr::Time::from_nanos(2)),
                Lookup::Untrusted
            );
        }
    }
}
