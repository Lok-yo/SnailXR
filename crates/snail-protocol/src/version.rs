//! Session version negotiation and version-gated behavior (RFC-0006).
//!
//! A client proposes the newest version it speaks. The server selects the
//! newest common minor and encodes the whole session, including its
//! `ServerHello`, in that version. Clients accept any selected minor between
//! [`OLDEST_NEGOTIATED_MINOR`] and their proposal, so either side may be newer.

use crate::audio::AudioDirection;
use crate::desktop::StreamContent;
use crate::messages::Message;
use crate::types::{CapabilityFlags, ProtocolVersion};
use crate::wire::{
    MessageType, AUDIO_MINOR, DESKTOP_LAYER_MINOR, INTERLEAVED_FEC_MINOR, KEYBOARD_MINOR,
    OLDEST_NEGOTIATED_MINOR, PROTOCOL_MAJOR, PROTOCOL_MINOR, SETTINGS_DESKTOP_MINOR,
    SPACE_DRAG_MINOR, SSW_MINOR, STREAMERS_MINOR,
};

/// Newest version spoken by this implementation.
pub const fn current_version() -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, PROTOCOL_MINOR)
}

/// Selects the session version for a client proposal using this implementation's window.
///
/// Returns `None` for another major or a proposal older than
/// [`OLDEST_NEGOTIATED_MINOR`].
pub const fn negotiate_version(proposed: ProtocolVersion) -> Option<ProtocolVersion> {
    negotiate_version_within(proposed, OLDEST_NEGOTIATED_MINOR, PROTOCOL_MINOR)
}

/// Selects the session version for a client proposal and an explicit minor window.
///
/// The explicit window lets tests and tools emulate an older server.
pub const fn negotiate_version_within(
    proposed: ProtocolVersion,
    oldest_minor: u16,
    newest_minor: u16,
) -> Option<ProtocolVersion> {
    if proposed.major != PROTOCOL_MAJOR || oldest_minor > newest_minor {
        return None;
    }
    let minor = if proposed.minor < newest_minor {
        proposed.minor
    } else {
        newest_minor
    };
    if minor < oldest_minor {
        None
    } else {
        Some(ProtocolVersion::new(PROTOCOL_MAJOR, minor))
    }
}

/// Whether a client that proposed `proposed` may accept the server-selected `accepted`.
pub const fn accepts_negotiated_version(
    proposed: ProtocolVersion,
    accepted: ProtocolVersion,
) -> bool {
    proposed.major == PROTOCOL_MAJOR
        && accepted.major == PROTOCOL_MAJOR
        && accepted.minor >= OLDEST_NEGOTIATED_MINOR
        && accepted.minor <= proposed.minor
}

/// The next older proposal a client may retry with after an exact-version
/// server closed the handshake, or `None` at the bottom of the window.
pub const fn next_older_proposal(proposed: ProtocolVersion) -> Option<ProtocolVersion> {
    if proposed.major != PROTOCOL_MAJOR || proposed.minor <= OLDEST_NEGOTIATED_MINOR {
        None
    } else {
        Some(ProtocolVersion::new(PROTOCOL_MAJOR, proposed.minor - 1))
    }
}

/// Whether a session may generate and recover interleaved XOR parity.
///
/// Requires a negotiated minor of at least [`INTERLEAVED_FEC_MINOR`] **and** the
/// negotiated [`CapabilityFlags::INTERLEAVED_VIDEO_FEC`] bit. Otherwise a sender
/// emits no parity and a receiver discards any parity shard it receives.
pub const fn interleaved_fec_negotiated(
    version: ProtocolVersion,
    negotiated_features: CapabilityFlags,
) -> bool {
    version.major == PROTOCOL_MAJOR
        && version.minor >= INTERLEAVED_FEC_MINOR
        && negotiated_features.contains(CapabilityFlags::INTERLEAVED_VIDEO_FEC)
}

/// Whether a session negotiated `capability`: the minor that defines every
/// bit in it **and** the bits themselves, from the intersection of both hellos.
///
/// Bits this build does not know never count as negotiated.
pub const fn capability_negotiated(
    version: ProtocolVersion,
    negotiated_features: CapabilityFlags,
    capability: CapabilityFlags,
) -> bool {
    let Some(minor) = capability_minor(capability) else {
        return false;
    };
    version.major == PROTOCOL_MAJOR
        && version.minor >= minor
        && negotiated_features.contains(capability)
}

/// Whether `message` may be sent in a session with this version and these
/// negotiated features (RFC-0006 rule 3).
///
/// The codec only checks the minor. This also checks the capability of v0.7,
/// v0.8, and v0.9 messages and of desktop content in `StreamStart`.
pub fn message_permitted(
    version: ProtocolVersion,
    negotiated_features: CapabilityFlags,
    message: &Message<'_>,
) -> bool {
    let message_type = MessageType::of(message);
    if version.major != PROTOCOL_MAJOR || version.minor < message_type.introduced_minor() {
        return false;
    }
    let required = match message {
        Message::StreamStart(start) if !matches!(start.content, StreamContent::Immersive) => {
            CapabilityFlags::DESKTOP_V1
        }
        Message::AudioPacket(packet) => match packet.direction {
            AudioDirection::Downlink => CapabilityFlags::AUDIO_V1,
            AudioDirection::UplinkMic => CapabilityFlags::MIC_V1,
        },
        _ => message_type.required_capability(),
    };
    required.bits() == 0 || capability_negotiated(version, negotiated_features, required)
}

/// Newest minor among the bits of `capability`, or `None` if a bit is unknown.
const fn capability_minor(capability: CapabilityFlags) -> Option<u16> {
    const KNOWN: [(CapabilityFlags, u16); 17] = [
        (CapabilityFlags::HEAD_POSE, 4),
        (CapabilityFlags::PRIMARY_CONTROLLER_POSE, 4),
        (CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT, 4),
        (CapabilityFlags::COMPACT_VIDEO_FEC, 5),
        (
            CapabilityFlags::INTERLEAVED_VIDEO_FEC,
            INTERLEAVED_FEC_MINOR,
        ),
        (CapabilityFlags::SETTINGS_V1, SETTINGS_DESKTOP_MINOR),
        (CapabilityFlags::DESKTOP_V1, SETTINGS_DESKTOP_MINOR),
        (CapabilityFlags::POINTER_V1, SETTINGS_DESKTOP_MINOR),
        (CapabilityFlags::PAIRING_V1, SETTINGS_DESKTOP_MINOR),
        (CapabilityFlags::SSW_V1, SSW_MINOR),
        (CapabilityFlags::AUDIO_V1, AUDIO_MINOR),
        (CapabilityFlags::MIC_V1, AUDIO_MINOR),
        (CapabilityFlags::DESKTOP_OVERLAY_V1, AUDIO_MINOR),
        (CapabilityFlags::DESKTOP_LAYER_V1, DESKTOP_LAYER_MINOR),
        (CapabilityFlags::KEYBOARD_V1, KEYBOARD_MINOR),
        (CapabilityFlags::STREAMERS_V1, STREAMERS_MINOR),
        (CapabilityFlags::SPACE_DRAG_V1, SPACE_DRAG_MINOR),
    ];
    let mut remaining = capability.bits();
    let mut minor = 1;
    let mut index = 0;
    while index < KNOWN.len() {
        let (flag, flag_minor) = KNOWN[index];
        if remaining & flag.bits() != 0 {
            remaining &= !flag.bits();
            if flag_minor > minor {
                minor = flag_minor;
            }
        }
        index += 1;
    }
    if remaining == 0 {
        Some(minor)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn v(minor: u16) -> ProtocolVersion {
        ProtocolVersion::new(PROTOCOL_MAJOR, minor)
    }

    #[test]
    fn server_selects_newest_common_minor() {
        assert_eq!(
            negotiate_version(v(PROTOCOL_MINOR)),
            Some(v(PROTOCOL_MINOR))
        );
        assert_eq!(
            negotiate_version(v(PROTOCOL_MINOR + 3)),
            Some(v(PROTOCOL_MINOR))
        );
        assert_eq!(negotiate_version(v(5)), Some(v(5)));
        assert_eq!(negotiate_version(v(4)), None);
        assert_eq!(negotiate_version(ProtocolVersion::new(1, 6)), None);
        assert_eq!(negotiate_version_within(v(6), 5, 5), Some(v(5)));
        assert_eq!(negotiate_version_within(v(6), 6, 5), None);
    }

    #[test]
    fn client_accepts_any_minor_inside_its_window() {
        assert!(accepts_negotiated_version(v(6), v(6)));
        assert!(accepts_negotiated_version(v(6), v(5)));
        assert!(!accepts_negotiated_version(v(6), v(7)));
        assert!(!accepts_negotiated_version(v(6), v(4)));
        assert!(!accepts_negotiated_version(
            v(6),
            ProtocolVersion::new(1, 5)
        ));
    }

    #[test]
    fn retry_walks_down_to_the_oldest_negotiated_minor() {
        assert_eq!(next_older_proposal(v(6)), Some(v(5)));
        assert_eq!(next_older_proposal(v(5)), None);
        assert_eq!(next_older_proposal(v(4)), None);
    }

    /// A PC as seen by the handshake: servers from before RFC-0006 accept only
    /// their exact minor and close the connection otherwise.
    #[derive(Clone, Copy, Debug)]
    enum Server {
        Exact(u16),
        Negotiating(u16),
    }

    impl Server {
        fn answer(self, proposed: ProtocolVersion) -> Option<ProtocolVersion> {
            match self {
                Self::Exact(minor) => (proposed == v(minor)).then_some(v(minor)),
                Self::Negotiating(newest) => {
                    negotiate_version_within(proposed, OLDEST_NEGOTIATED_MINOR, newest)
                }
            }
        }

        fn newest(self) -> u16 {
            match self {
                Self::Exact(minor) | Self::Negotiating(minor) => minor,
            }
        }
    }

    /// Client {0.5 … 0.12} × server {0.5 exact, 0.6 … 0.12}:
    /// every pair settles on the newest common minor; only exact servers cost retries.
    #[test]
    fn compatibility_matrix_v05_to_v13() {
        assert_eq!(
            PROTOCOL_MINOR, SPACE_DRAG_MINOR,
            "extend the matrix with the new minor"
        );
        let servers = [
            Server::Exact(5),
            Server::Negotiating(6),
            Server::Negotiating(7),
            Server::Negotiating(8),
            Server::Negotiating(9),
            Server::Negotiating(10),
            Server::Negotiating(11),
            Server::Negotiating(12),
            Server::Negotiating(13),
        ];
        let mut pairs = 0;
        for client in 5..=PROTOCOL_MINOR {
            for server in servers {
                let mut proposal = v(client);
                let mut retries = 0;
                let negotiated = loop {
                    if let Some(accepted) = server.answer(proposal) {
                        assert!(accepts_negotiated_version(proposal, accepted));
                        break accepted;
                    }
                    proposal = next_older_proposal(proposal)
                        .unwrap_or_else(|| panic!("client {client} gave up on {server:?}"));
                    retries += 1;
                };
                assert_eq!(negotiated, v(client.min(server.newest())), "{server:?}");
                let expected_retries = match server {
                    Server::Exact(minor) => client - minor,
                    Server::Negotiating(_) => 0,
                };
                assert_eq!(retries, expected_retries, "client {client}, {server:?}");
                pairs += 1;
            }
        }
        assert_eq!(pairs, 81);
    }

    #[test]
    fn keyboard_v1_needs_a_v011_session_and_both_peers() {
        let kbd = CapabilityFlags::KEYBOARD_V1;
        assert_eq!(kbd.bits(), 1 << 14);
        assert_eq!(capability_minor(kbd), Some(KEYBOARD_MINOR));
        assert!(capability_negotiated(v(11), kbd, kbd));
        assert!(!capability_negotiated(v(10), kbd, kbd));
        assert!(!capability_negotiated(
            v(11),
            CapabilityFlags::DESKTOP_LAYER_V1,
            kbd
        ));
        let key = Message::KeyEvent(crate::KeyEvent {
            sequence: crate::Sequence::new(1),
            key: 30,
            pressed: true,
        });
        assert!(message_permitted(v(11), kbd, &key));
        assert!(!message_permitted(v(10), kbd, &key));
        assert!(!message_permitted(v(11), CapabilityFlags::NONE, &key));
    }

    #[test]
    fn streamers_v1_needs_a_v012_session_and_both_peers() {
        let streamers = CapabilityFlags::STREAMERS_V1;
        assert_eq!(streamers.bits(), 1 << 16);
        assert_eq!(capability_minor(streamers), Some(STREAMERS_MINOR));
        assert!(capability_negotiated(v(12), streamers, streamers));
        assert!(!capability_negotiated(v(11), streamers, streamers));
        assert!(!capability_negotiated(
            v(12),
            CapabilityFlags::KEYBOARD_V1,
            streamers
        ));
        let save = Message::ClipCommand(crate::ClipCommand {
            sequence: crate::Sequence::new(1),
            action: crate::ClipAction::Save,
        });
        assert!(message_permitted(v(12), streamers, &save));
        assert!(!message_permitted(v(11), streamers, &save));
        assert!(!message_permitted(v(12), CapabilityFlags::NONE, &save));
    }

    #[test]
    fn space_drag_v1_needs_a_v013_session_and_both_peers() {
        let drag = CapabilityFlags::SPACE_DRAG_V1;
        assert_eq!(drag.bits(), 1 << 17);
        assert_eq!(capability_minor(drag), Some(SPACE_DRAG_MINOR));
        assert!(capability_negotiated(v(13), drag, drag));
        assert!(!capability_negotiated(v(12), drag, drag));
        assert!(!capability_negotiated(v(13), CapabilityFlags::NONE, drag));
        assert!(!capability_negotiated(
            v(13),
            drag,
            CapabilityFlags::NONE.union(CapabilityFlags::STREAMERS_V1)
        ));
    }

    #[test]
    fn audio_and_mic_capabilities_need_a_v09_session_and_both_peers() {
        for flag in [CapabilityFlags::AUDIO_V1, CapabilityFlags::MIC_V1] {
            assert_eq!(capability_minor(flag), Some(AUDIO_MINOR));
            assert!(capability_negotiated(v(9), flag, flag));
            assert!(!capability_negotiated(v(8), flag, flag));
            assert!(!capability_negotiated(v(9), CapabilityFlags::NONE, flag));
        }
        let both = CapabilityFlags::AUDIO_V1.union(CapabilityFlags::MIC_V1);
        assert!(capability_negotiated(v(9), both, both));
        assert!(!capability_negotiated(v(8), both, both));
    }

    #[test]
    fn desktop_layer_needs_a_v010_session_and_both_peers() {
        let layer = CapabilityFlags::DESKTOP_LAYER_V1;
        assert_eq!(layer.bits(), 1 << 13);
        assert_eq!(capability_minor(layer), Some(DESKTOP_LAYER_MINOR));
        assert!(capability_negotiated(v(10), layer, layer));
        assert!(!capability_negotiated(v(9), layer, layer));
        assert!(!capability_negotiated(
            v(10),
            CapabilityFlags::DESKTOP_OVERLAY_V1,
            layer
        ));
        let stop = Message::DesktopLayerStream(crate::DesktopLayerStream {
            sequence: crate::Sequence::new(1),
            stream: None,
        });
        assert!(message_permitted(v(10), layer, &stop));
        assert!(!message_permitted(v(9), layer, &stop));
        assert!(!message_permitted(v(10), CapabilityFlags::NONE, &stop));
    }

    /// RFC-0007 §6: SSW needs a v0.8 session **and** `SSW_V1` from both hellos.
    #[test]
    fn ssw_capability_needs_a_v08_session_and_both_peers() {
        let ssw = CapabilityFlags::SSW_V1;
        assert_eq!(ssw.bits(), 1 << 9);
        assert_eq!(capability_minor(ssw), Some(SSW_MINOR));
        let client = ssw.union(CapabilityFlags::SETTINGS_V1);
        let new_server = ssw.union(CapabilityFlags::SETTINGS_V1);
        let old_server = CapabilityFlags::SETTINGS_V1;
        // Client 0.8 with server 0.8: negotiated.
        assert!(capability_negotiated(
            v(8),
            client.intersection(new_server),
            ssw
        ));
        // Client 0.8 with a 0.7 server: neither the minor nor the bit.
        assert!(!capability_negotiated(
            v(7),
            client.intersection(old_server),
            ssw
        ));
        // A 0.7 client never advertises the bit, even with a 0.8 server.
        assert!(!capability_negotiated(
            v(7),
            old_server.intersection(new_server),
            ssw
        ));
        // The bit alone is not enough below v0.8.
        assert!(!capability_negotiated(v(7), ssw, ssw));
        assert!(capability_negotiated(v(8), client, client));
        assert!(!capability_negotiated(v(7), client, client));
    }

    #[test]
    fn v07_capabilities_need_a_v07_session() {
        for flag in [
            CapabilityFlags::SETTINGS_V1,
            CapabilityFlags::DESKTOP_V1,
            CapabilityFlags::POINTER_V1,
            CapabilityFlags::PAIRING_V1,
        ] {
            assert!(capability_negotiated(v(7), flag, flag));
            assert!(!capability_negotiated(v(6), flag, flag));
            assert!(!capability_negotiated(v(7), CapabilityFlags::NONE, flag));
        }
        let fec = CapabilityFlags::INTERLEAVED_VIDEO_FEC;
        assert_eq!(
            capability_negotiated(v(6), fec, fec),
            interleaved_fec_negotiated(v(6), fec)
        );
        let both = CapabilityFlags::SETTINGS_V1.union(fec);
        assert!(!capability_negotiated(v(6), both, both));
        assert!(capability_negotiated(v(7), both, both));
    }

    #[test]
    fn interleaved_fec_needs_minor_and_capability() {
        let fec = CapabilityFlags::INTERLEAVED_VIDEO_FEC;
        assert!(interleaved_fec_negotiated(v(6), fec));
        assert!(!interleaved_fec_negotiated(v(5), fec));
        assert!(!interleaved_fec_negotiated(
            v(6),
            CapabilityFlags::COMPACT_VIDEO_FEC
        ));
    }
}
