//! LAN discovery datagrams (UX-6): the PC's beacon and the headset's probe.
//!
//! Discovery is separate from the session protocol: it has its own magic
//! (`SNXD`), its own format byte and no session envelope, so any build can
//! read any other build's beacon and decide from the advertised protocol
//! window whether a connection could work.
//!
//! - The server broadcasts a [`ServerBeacon`] every second on
//!   [`DISCOVERY_PORT`] and answers each [`DiscoveryProbe`] with a unicast
//!   beacon. The probe path still works where a device filters incoming
//!   broadcasts (Android without a multicast lock).
//! - The receiver takes the server address from the datagram source, never
//!   from the payload, so NAT or several network cards cannot point it
//!   somewhere else.
//!
//! Layout (little-endian, see `WIRE_FORMAT.md`): a 16-byte header shared by
//! both kinds, then the beacon body. Later formats only append fields; a reader
//! accepts any format ≥ 1 and ignores bytes it does not know.

use crate::types::ProtocolVersion;
use crate::wire::{OLDEST_NEGOTIATED_MINOR, PROTOCOL_MAJOR, PROTOCOL_MINOR};

/// First bytes of every discovery datagram.
pub const DISCOVERY_MAGIC: [u8; 4] = *b"SNXD";
/// Discovery layout written by this build.
pub const DISCOVERY_FORMAT: u8 = 1;
/// Fixed UDP port of beacons and probes.
pub const DISCOVERY_PORT: u16 = 39_450;
/// Largest discovery datagram this build writes or reads.
pub const MAX_DISCOVERY_DATAGRAM_BYTES: usize = 512;
/// Largest server name, in UTF-8 bytes.
pub const MAX_SERVER_NAME_BYTES: usize = 64;
/// Bytes of the shared header; a probe is exactly this long in format 1.
pub const DISCOVERY_HEADER_LEN: usize = 16;
/// Bytes of a format-1 beacon before the name.
pub const BEACON_FIXED_LEN: usize = DISCOVERY_HEADER_LEN + 21;

const KIND_PROBE: u8 = 1;
const KIND_BEACON: u8 = 2;
const BEACON_FLAG_BUSY: u16 = 1 << 0;

/// Range of session protocol minors an endpoint negotiates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtocolWindow {
    pub major: u16,
    pub oldest_minor: u16,
    pub newest_minor: u16,
}

impl ProtocolWindow {
    /// The window of this build: [`OLDEST_NEGOTIATED_MINOR`]..=[`PROTOCOL_MINOR`].
    pub const fn current() -> Self {
        Self {
            major: PROTOCOL_MAJOR,
            oldest_minor: OLDEST_NEGOTIATED_MINOR,
            newest_minor: PROTOCOL_MINOR,
        }
    }

    /// The version two endpoints with these windows would negotiate, or
    /// `None` when they share no minor.
    pub const fn newest_common(self, other: Self) -> Option<ProtocolVersion> {
        if self.major != other.major
            || self.oldest_minor > self.newest_minor
            || other.oldest_minor > other.newest_minor
        {
            return None;
        }
        let newest = if self.newest_minor < other.newest_minor {
            self.newest_minor
        } else {
            other.newest_minor
        };
        let oldest = if self.oldest_minor > other.oldest_minor {
            self.oldest_minor
        } else {
            other.oldest_minor
        };
        if newest < oldest {
            None
        } else {
            Some(ProtocolVersion::new(self.major, newest))
        }
    }
}

/// Headset → broadcast: "PCs, tell me you are there".
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiscoveryProbe {
    /// The headset's protocol window (informative; servers answer anyway).
    pub window: ProtocolWindow,
}

/// PC → broadcast every second, and unicast in reply to a probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerBeacon<'a> {
    pub window: ProtocolWindow,
    /// Stable random identity of this server installation. Pairing (UX-12)
    /// binds its secret to it.
    pub server_id: [u8; 16],
    /// TCP control port.
    pub control_port: u16,
    /// UDP realtime port.
    pub realtime_port: u16,
    /// A headset session is active; a new one waits until it ends.
    pub busy: bool,
    /// Name shown in the headset's list: 1–64 UTF-8 bytes, no control characters.
    pub name: &'a str,
}

/// One decoded discovery datagram.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoveryPacket<'a> {
    Probe(DiscoveryProbe),
    Beacon(ServerBeacon<'a>),
}

/// Why a datagram is not a usable discovery packet. Receivers drop it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoveryError {
    /// Not `SNXD`: some other traffic on the port.
    NotDiscovery,
    /// Format 0 is never valid.
    InvalidFormat,
    /// A kind this build does not know (a newer build may add kinds).
    UnknownKind(u8),
    Truncated,
    /// Larger than [`MAX_DISCOVERY_DATAGRAM_BYTES`].
    TooLarge,
    /// Empty, too long, not UTF-8 or with control characters.
    InvalidName,
    /// Port 0.
    InvalidPort,
    /// `oldest_minor > newest_minor`.
    InvalidWindow,
    /// The output buffer is smaller than the packet.
    BufferTooSmall,
}

impl core::fmt::Display for DiscoveryError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotDiscovery => formatter.write_str("not a SnailXR discovery datagram"),
            Self::InvalidFormat => formatter.write_str("discovery format 0 is invalid"),
            Self::UnknownKind(kind) => write!(formatter, "unknown discovery kind {kind}"),
            Self::Truncated => formatter.write_str("truncated discovery datagram"),
            Self::TooLarge => formatter.write_str("discovery datagram too large"),
            Self::InvalidName => formatter.write_str("invalid server name"),
            Self::InvalidPort => formatter.write_str("port 0 is invalid"),
            Self::InvalidWindow => formatter.write_str("protocol window is empty"),
            Self::BufferTooSmall => formatter.write_str("output buffer too small"),
        }
    }
}

impl std::error::Error for DiscoveryError {}

/// Whether `name` may be sent as a server name.
pub fn valid_server_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_SERVER_NAME_BYTES && !name.chars().any(char::is_control)
}

/// `name` cut to [`MAX_SERVER_NAME_BYTES`] at a character boundary, with
/// control characters treated as the end of the name. May return "".
pub fn truncate_server_name(name: &str) -> &str {
    let name = name.trim();
    let mut end = 0;
    for (index, character) in name.char_indices() {
        let next = index + character.len_utf8();
        if character.is_control() || next > MAX_SERVER_NAME_BYTES {
            break;
        }
        end = next;
    }
    name[..end].trim_end()
}

/// Writes `packet` into `out` and returns its length.
pub fn encode_discovery(
    packet: &DiscoveryPacket<'_>,
    out: &mut [u8],
) -> Result<usize, DiscoveryError> {
    let (kind, flags, window) = match packet {
        DiscoveryPacket::Probe(probe) => (KIND_PROBE, 0, probe.window),
        DiscoveryPacket::Beacon(beacon) => (
            KIND_BEACON,
            if beacon.busy { BEACON_FLAG_BUSY } else { 0 },
            beacon.window,
        ),
    };
    if window.oldest_minor > window.newest_minor {
        return Err(DiscoveryError::InvalidWindow);
    }
    let length = match packet {
        DiscoveryPacket::Probe(_) => DISCOVERY_HEADER_LEN,
        DiscoveryPacket::Beacon(beacon) => {
            if !valid_server_name(beacon.name) {
                return Err(DiscoveryError::InvalidName);
            }
            if beacon.control_port == 0 || beacon.realtime_port == 0 {
                return Err(DiscoveryError::InvalidPort);
            }
            BEACON_FIXED_LEN + beacon.name.len()
        }
    };
    let out = out
        .get_mut(..length)
        .ok_or(DiscoveryError::BufferTooSmall)?;
    out[..4].copy_from_slice(&DISCOVERY_MAGIC);
    out[4] = DISCOVERY_FORMAT;
    out[5] = kind;
    out[6..8].copy_from_slice(&flags.to_le_bytes());
    out[8..10].copy_from_slice(&window.major.to_le_bytes());
    out[10..12].copy_from_slice(&window.oldest_minor.to_le_bytes());
    out[12..14].copy_from_slice(&window.newest_minor.to_le_bytes());
    out[14..16].fill(0);
    if let DiscoveryPacket::Beacon(beacon) = packet {
        out[16..32].copy_from_slice(&beacon.server_id);
        out[32..34].copy_from_slice(&beacon.control_port.to_le_bytes());
        out[34..36].copy_from_slice(&beacon.realtime_port.to_le_bytes());
        // `valid_server_name` bounds the length to 64.
        out[36] = beacon.name.len() as u8;
        out[BEACON_FIXED_LEN..].copy_from_slice(beacon.name.as_bytes());
    }
    Ok(length)
}

/// Reads one discovery datagram. Borrows the server name from `input`.
pub fn decode_discovery(input: &[u8]) -> Result<DiscoveryPacket<'_>, DiscoveryError> {
    if input.get(..4) != Some(&DISCOVERY_MAGIC[..]) {
        return Err(DiscoveryError::NotDiscovery);
    }
    if input.len() > MAX_DISCOVERY_DATAGRAM_BYTES {
        return Err(DiscoveryError::TooLarge);
    }
    let header = input
        .get(..DISCOVERY_HEADER_LEN)
        .ok_or(DiscoveryError::Truncated)?;
    if header[4] == 0 {
        return Err(DiscoveryError::InvalidFormat);
    }
    let u16_at =
        |bytes: &[u8], offset: usize| u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
    let flags = u16_at(header, 6);
    let window = ProtocolWindow {
        major: u16_at(header, 8),
        oldest_minor: u16_at(header, 10),
        newest_minor: u16_at(header, 12),
    };
    if window.oldest_minor > window.newest_minor {
        return Err(DiscoveryError::InvalidWindow);
    }
    match header[5] {
        KIND_PROBE => Ok(DiscoveryPacket::Probe(DiscoveryProbe { window })),
        KIND_BEACON => {
            let fixed = input
                .get(..BEACON_FIXED_LEN)
                .ok_or(DiscoveryError::Truncated)?;
            let mut server_id = [0; 16];
            server_id.copy_from_slice(&fixed[16..32]);
            let control_port = u16_at(fixed, 32);
            let realtime_port = u16_at(fixed, 34);
            if control_port == 0 || realtime_port == 0 {
                return Err(DiscoveryError::InvalidPort);
            }
            let name_len = usize::from(fixed[36]);
            let name_bytes = input
                .get(BEACON_FIXED_LEN..BEACON_FIXED_LEN + name_len)
                .ok_or(DiscoveryError::Truncated)?;
            let name = core::str::from_utf8(name_bytes).map_err(|_| DiscoveryError::InvalidName)?;
            if !valid_server_name(name) {
                return Err(DiscoveryError::InvalidName);
            }
            Ok(DiscoveryPacket::Beacon(ServerBeacon {
                window,
                server_id,
                control_port,
                realtime_port,
                busy: flags & BEACON_FLAG_BUSY != 0,
                name,
            }))
        }
        kind => Err(DiscoveryError::UnknownKind(kind)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cut_at_a_character_boundary() {
        assert_eq!(truncate_server_name("  desk-pc \n"), "desk-pc");
        let long = "ñ".repeat(40); // 80 bytes
        let cut = truncate_server_name(&long);
        assert_eq!(cut.len(), 64);
        assert!(valid_server_name(cut));
        assert_eq!(truncate_server_name("pc\u{7}evil"), "pc");
        assert_eq!(truncate_server_name("\u{1b}[31m"), "");
        assert!(!valid_server_name(""));
        assert!(!valid_server_name("a\tb"));
    }

    #[test]
    fn newest_common_matches_negotiation() {
        let quest = ProtocolWindow::current();
        let old_server = ProtocolWindow {
            major: PROTOCOL_MAJOR,
            oldest_minor: 5,
            newest_minor: 6,
        };
        assert_eq!(
            quest.newest_common(old_server),
            Some(ProtocolVersion::new(PROTOCOL_MAJOR, 6))
        );
        let future = ProtocolWindow {
            major: PROTOCOL_MAJOR,
            oldest_minor: PROTOCOL_MINOR + 1,
            newest_minor: PROTOCOL_MINOR + 3,
        };
        assert_eq!(quest.newest_common(future), None);
        let other_major = ProtocolWindow {
            major: PROTOCOL_MAJOR + 1,
            ..quest
        };
        assert_eq!(quest.newest_common(other_major), None);
    }
}
