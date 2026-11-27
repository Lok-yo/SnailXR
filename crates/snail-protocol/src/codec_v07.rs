//! Validation, encoding and decoding of the v0.7 messages (RFC-0006).

use crate::codec::{DecodeError, EncodeError, Reader, Writer};
use crate::desktop::{PointerButtonId, Source, SourceKind};
use crate::list::{ListItem, WireList};
use crate::messages::{
    Message, PairingChallenge, PairingResponse, PointerButton, PointerMotion, PointerScroll,
    SettingsQuery, SettingsResult, SettingsSnapshot, SettingsUpdate, SourceList, SourceSelect,
};
use crate::settings::{
    SettingApply, SettingDescriptor, SettingEntry, SettingId, SettingKind, SettingOutcome,
    SettingRange, SettingResult, SettingValue,
};
use crate::types::Sequence;
use crate::wire::{
    MessageType, MAX_SNAPSHOT_SETTINGS, MAX_SOURCES, MAX_SOURCE_NAME_BYTES, MAX_UPDATE_SETTINGS,
    SETTING_DESCRIPTOR_LEN, SETTING_ENTRY_LEN, SETTING_RESULT_LEN, SOURCE_FIXED_LEN,
};

const SETTINGS_HEADER_LEN: usize = 4 + 4 + 1;
const SETTINGS_RESULT_HEADER_LEN: usize = 4 + 4 + 4 + 1;
const SOURCE_LIST_HEADER_LEN: usize = 4 + 1;

/// Validates a v0.7 message and returns its payload length.
pub(crate) fn payload_len(message: &Message<'_>) -> Result<usize, EncodeError> {
    match message {
        Message::SettingsQuery(_) => Ok(4),
        Message::SettingsSnapshot(value) => {
            let settings = value.settings;
            if settings.len() > MAX_SNAPSHOT_SETTINGS {
                return Err(EncodeError::InvalidField("settings_snapshot.settings"));
            }
            if !settings
                .iter()
                .all(|setting| setting.range.is_valid() && setting.range.contains(setting.value))
            {
                return Err(EncodeError::InvalidField("settings_snapshot.setting"));
            }
            if !ids_unique(settings.iter().map(|setting| setting.id)) {
                return Err(EncodeError::InvalidField("settings_snapshot.id"));
            }
            Ok(SETTINGS_HEADER_LEN + settings.len() * SETTING_DESCRIPTOR_LEN)
        }
        Message::SettingsUpdate(value) => {
            let changes = value.changes;
            if changes.is_empty() || changes.len() > MAX_UPDATE_SETTINGS {
                return Err(EncodeError::InvalidField("settings_update.changes"));
            }
            if !changes.iter().all(|change| change.value.is_valid()) {
                return Err(EncodeError::InvalidField("settings_update.value"));
            }
            if !ids_unique(changes.iter().map(|change| change.id)) {
                return Err(EncodeError::InvalidField("settings_update.id"));
            }
            Ok(SETTINGS_HEADER_LEN + changes.len() * SETTING_ENTRY_LEN)
        }
        Message::SettingsResult(value) => {
            let results = value.results;
            if results.is_empty() || results.len() > MAX_UPDATE_SETTINGS {
                return Err(EncodeError::InvalidField("settings_result.results"));
            }
            if !ids_unique(results.iter().map(|result| result.id)) {
                return Err(EncodeError::InvalidField("settings_result.id"));
            }
            Ok(SETTINGS_RESULT_HEADER_LEN + results.len() * SETTING_RESULT_LEN)
        }
        Message::SourceList(value) => {
            let sources = value.sources;
            if sources.len() > MAX_SOURCES {
                return Err(EncodeError::InvalidField("source_list.sources"));
            }
            if !sources.iter().all(source_valid) {
                return Err(EncodeError::InvalidField("source_list.source"));
            }
            if !ids_unique(sources.iter().map(|source| source.id)) {
                return Err(EncodeError::InvalidField("source_list.id"));
            }
            Ok(SOURCE_LIST_HEADER_LEN
                + sources
                    .iter()
                    .map(|source| SOURCE_FIXED_LEN + source.name.len())
                    .sum::<usize>())
        }
        Message::SourceSelect(value) => {
            if value.source_id == 0 {
                return Err(EncodeError::InvalidField("source_select.source_id"));
            }
            Ok(4 + 4)
        }
        Message::PointerMotion(value) => {
            if value.source_id == 0 {
                return Err(EncodeError::InvalidField("pointer_motion.source_id"));
            }
            if !in_unit_range(value.u) || !in_unit_range(value.v) {
                return Err(EncodeError::InvalidField("pointer_motion.uv"));
            }
            Ok(4 + 4 + 4 + 4)
        }
        Message::PointerButton(_) => Ok(4 + 1 + 1),
        Message::PointerScroll(value) => {
            if !value.dx.is_finite() || !value.dy.is_finite() {
                return Err(EncodeError::InvalidField("pointer_scroll.delta"));
            }
            Ok(4 + 4 + 4)
        }
        Message::PairingChallenge(_) => Ok(4 + 16 + 16),
        Message::PairingResponse(_) => Ok(4 + 16 + 32),
        _ => Err(EncodeError::InvalidField("message")),
    }
}

/// Writes the payload of a message already checked by [`payload_len`].
pub(crate) fn write(writer: &mut Writer<'_>, message: &Message<'_>) {
    match message {
        Message::SettingsQuery(value) => writer.write_u32(value.sequence.get()),
        Message::SettingsSnapshot(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.revision);
            write_count(writer, value.settings.len());
            for setting in &value.settings {
                writer.write_u16(setting.id.get());
                writer.write_u8(setting.value.kind() as u8);
                writer.write_u8(setting.apply as u8);
                writer.write_u32(setting.value.to_wire());
                for word in setting.range.to_wire() {
                    writer.write_u32(word);
                }
            }
        }
        Message::SettingsUpdate(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.base_revision);
            write_count(writer, value.changes.len());
            for change in &value.changes {
                writer.write_u16(change.id.get());
                writer.write_u8(change.value.kind() as u8);
                writer.write_u32(change.value.to_wire());
            }
        }
        Message::SettingsResult(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.update_sequence.get());
            writer.write_u32(value.revision);
            write_count(writer, value.results.len());
            for result in &value.results {
                writer.write_u16(result.id.get());
                writer.write_bytes(&result.outcome.to_wire());
            }
        }
        Message::SourceList(value) => {
            writer.write_u32(value.sequence.get());
            write_count(writer, value.sources.len());
            for source in &value.sources {
                writer.write_u32(source.id);
                writer.write_u8(source.kind as u8);
                writer.write_u32(source.width);
                writer.write_u32(source.height);
                writer.write_u32(source.refresh_millihz);
                write_count(writer, source.name.len());
                writer.write_bytes(source.name.as_bytes());
            }
        }
        Message::SourceSelect(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.source_id);
        }
        Message::PointerMotion(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.source_id);
            writer.write_f32(value.u);
            writer.write_f32(value.v);
        }
        Message::PointerButton(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u8(value.button as u8);
            writer.write_u8(u8::from(value.pressed));
        }
        Message::PointerScroll(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_f32(value.dx);
            writer.write_f32(value.dy);
        }
        Message::PairingChallenge(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_bytes(&value.nonce);
            writer.write_bytes(&value.server_id);
        }
        Message::PairingResponse(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_bytes(&value.client_id);
            writer.write_bytes(&value.mac);
        }
        _ => debug_assert!(false, "not a v0.7 message"),
    }
}

/// Reads and validates the payload of a v0.7 message.
pub(crate) fn read<'a>(
    reader: &mut Reader<'a>,
    message_type: MessageType,
) -> Result<Message<'a>, DecodeError> {
    let sequence = Sequence::new(reader.read_u32()?);
    let message = match message_type {
        MessageType::SettingsQuery => Message::SettingsQuery(SettingsQuery { sequence }),
        MessageType::SettingsSnapshot => {
            let revision = reader.read_u32()?;
            let settings = read_list(
                reader,
                0,
                MAX_SNAPSHOT_SETTINGS,
                read_setting_descriptor,
                "settings_snapshot.settings",
            )?;
            if !ids_unique(settings.iter().map(|setting| setting.id)) {
                return Err(DecodeError::InvalidField("settings_snapshot.id"));
            }
            Message::SettingsSnapshot(SettingsSnapshot {
                sequence,
                revision,
                settings,
            })
        }
        MessageType::SettingsUpdate => {
            let base_revision = reader.read_u32()?;
            let changes = read_list(
                reader,
                1,
                MAX_UPDATE_SETTINGS,
                read_setting_entry,
                "settings_update.changes",
            )?;
            if !ids_unique(changes.iter().map(|change| change.id)) {
                return Err(DecodeError::InvalidField("settings_update.id"));
            }
            Message::SettingsUpdate(SettingsUpdate {
                sequence,
                base_revision,
                changes,
            })
        }
        MessageType::SettingsResult => {
            let update_sequence = Sequence::new(reader.read_u32()?);
            let revision = reader.read_u32()?;
            let results = read_list(
                reader,
                1,
                MAX_UPDATE_SETTINGS,
                read_setting_result,
                "settings_result.results",
            )?;
            if !ids_unique(results.iter().map(|result| result.id)) {
                return Err(DecodeError::InvalidField("settings_result.id"));
            }
            Message::SettingsResult(SettingsResult {
                sequence,
                update_sequence,
                revision,
                results,
            })
        }
        MessageType::SourceList => {
            let sources = read_list(reader, 0, MAX_SOURCES, read_source, "source_list.sources")?;
            if !ids_unique(sources.iter().map(|source| source.id)) {
                return Err(DecodeError::InvalidField("source_list.id"));
            }
            Message::SourceList(SourceList { sequence, sources })
        }
        MessageType::SourceSelect => {
            let source_id = reader.read_u32()?;
            if source_id == 0 {
                return Err(DecodeError::InvalidField("source_select.source_id"));
            }
            Message::SourceSelect(SourceSelect {
                sequence,
                source_id,
            })
        }
        MessageType::PointerMotion => {
            let value = PointerMotion {
                sequence,
                source_id: reader.read_u32()?,
                u: reader.read_f32()?,
                v: reader.read_f32()?,
            };
            if value.source_id == 0 {
                return Err(DecodeError::InvalidField("pointer_motion.source_id"));
            }
            if !in_unit_range(value.u) || !in_unit_range(value.v) {
                return Err(DecodeError::InvalidField("pointer_motion.uv"));
            }
            Message::PointerMotion(value)
        }
        MessageType::PointerButton => {
            let button = PointerButtonId::from_wire(reader.read_u8()?)
                .ok_or(DecodeError::InvalidField("pointer_button.button"))?;
            let pressed = match reader.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(DecodeError::InvalidField("pointer_button.pressed")),
            };
            Message::PointerButton(PointerButton {
                sequence,
                button,
                pressed,
            })
        }
        MessageType::PointerScroll => {
            let value = PointerScroll {
                sequence,
                dx: reader.read_f32()?,
                dy: reader.read_f32()?,
            };
            if !value.dx.is_finite() || !value.dy.is_finite() {
                return Err(DecodeError::InvalidField("pointer_scroll.delta"));
            }
            Message::PointerScroll(value)
        }
        MessageType::PairingChallenge => Message::PairingChallenge(PairingChallenge {
            sequence,
            nonce: reader.read_array()?,
            server_id: reader.read_array()?,
        }),
        MessageType::PairingResponse => Message::PairingResponse(PairingResponse {
            sequence,
            client_id: reader.read_array()?,
            mac: reader.read_array()?,
        }),
        _ => return Err(DecodeError::UnknownMessageType(message_type as u8)),
    };
    Ok(message)
}

pub(crate) fn read_setting_entry(reader: &mut Reader<'_>) -> Result<SettingEntry, DecodeError> {
    let id = read_setting_id(reader)?;
    let kind = read_setting_kind(reader)?;
    let value = SettingValue::from_wire(kind, reader.read_u32()?)
        .ok_or(DecodeError::InvalidField("setting.value"))?;
    Ok(SettingEntry { id, value })
}

pub(crate) fn read_setting_descriptor(
    reader: &mut Reader<'_>,
) -> Result<SettingDescriptor, DecodeError> {
    let id = read_setting_id(reader)?;
    let kind = read_setting_kind(reader)?;
    let apply = SettingApply::from_wire(reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("setting.apply"))?;
    let value = SettingValue::from_wire(kind, reader.read_u32()?)
        .ok_or(DecodeError::InvalidField("setting.value"))?;
    let words = [reader.read_u32()?, reader.read_u32()?, reader.read_u32()?];
    let range =
        SettingRange::from_wire(kind, words).ok_or(DecodeError::InvalidField("setting.range"))?;
    if !range.contains(value) {
        return Err(DecodeError::InvalidField("setting.value"));
    }
    Ok(SettingDescriptor {
        id,
        value,
        range,
        apply,
    })
}

pub(crate) fn read_setting_result(reader: &mut Reader<'_>) -> Result<SettingResult, DecodeError> {
    let id = read_setting_id(reader)?;
    let outcome = SettingOutcome::from_wire(reader.read_u8()?, reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("setting.outcome"))?;
    Ok(SettingResult { id, outcome })
}

pub(crate) fn read_source<'a>(reader: &mut Reader<'a>) -> Result<Source<'a>, DecodeError> {
    let id = reader.read_u32()?;
    let kind =
        SourceKind::from_wire(reader.read_u8()?).ok_or(DecodeError::InvalidField("source.kind"))?;
    let width = reader.read_u32()?;
    let height = reader.read_u32()?;
    let refresh_millihz = reader.read_u32()?;
    let name_len = usize::from(reader.read_u8()?);
    if name_len == 0 || name_len > MAX_SOURCE_NAME_BYTES {
        return Err(DecodeError::InvalidField("source.name"));
    }
    let name =
        core::str::from_utf8(reader.read_bytes(name_len)?).map_err(|_| DecodeError::InvalidUtf8)?;
    let source = Source {
        id,
        kind,
        width,
        height,
        refresh_millihz,
        name,
    };
    if !source_valid(source) {
        return Err(DecodeError::InvalidField("source"));
    }
    Ok(source)
}

fn read_setting_id(reader: &mut Reader<'_>) -> Result<SettingId, DecodeError> {
    SettingId::new(reader.read_u16()?).ok_or(DecodeError::InvalidField("setting.id"))
}

fn read_setting_kind(reader: &mut Reader<'_>) -> Result<SettingKind, DecodeError> {
    SettingKind::from_wire(reader.read_u8()?).ok_or(DecodeError::InvalidField("setting.kind"))
}

/// Reads a `u8` count and that many validated elements, keeping their bytes.
fn read_list<'a, T: ListItem<'a>>(
    reader: &mut Reader<'a>,
    minimum: usize,
    maximum: usize,
    read_item: fn(&mut Reader<'a>) -> Result<T, DecodeError>,
    field: &'static str,
) -> Result<WireList<'a, T>, DecodeError> {
    let count = reader.read_u8()?;
    if !(minimum..=maximum).contains(&usize::from(count)) {
        return Err(DecodeError::InvalidField(field));
    }
    let start = reader.rest();
    for _ in 0..count {
        read_item(reader)?;
    }
    let used = start.len() - reader.rest().len();
    Ok(WireList::from_wire(&start[..used], u16::from(count)))
}

fn write_count(writer: &mut Writer<'_>, count: usize) {
    writer.write_u8(u8::try_from(count).expect("validated list and name sizes fit in u8"));
}

fn source_valid(source: Source<'_>) -> bool {
    source.id != 0
        && source.width != 0
        && source.height != 0
        && !source.name.is_empty()
        && source.name.len() <= MAX_SOURCE_NAME_BYTES
}

fn in_unit_range(value: f32) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

/// Whether no key repeats. Lists hold at most [`MAX_SNAPSHOT_SETTINGS`] keys.
fn ids_unique<K: PartialEq>(mut keys: impl Iterator<Item = K> + Clone) -> bool {
    while let Some(key) = keys.next() {
        if keys.clone().any(|other| other == key) {
            return false;
        }
    }
    true
}
