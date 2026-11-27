//! Pure bookkeeping of the capture loop, tested without a GPU.
//!
//! - [`BufferTable`]: which scanout buffers the server already has an fd for.
//!   A buffer is identified by its DMA-BUF (device and inode of the exported
//!   file, stable for the life of the buffer object) plus its layout, never by
//!   `fb_id`, which the kernel reuses after a framebuffer is destroyed.
//! - [`Pacer`]: which vblanks become frames. A frame is sent when the desktop
//!   buffer or the cursor changed, at most `max_fps` times per second.

use snail_local_ipc::{BufferKind, FRAME_FLAG_CONTENT_CHANGED, FRAME_FLAG_CURSOR_CHANGED};

/// Buffers remembered per kind. Compositors flip between two or three; the
/// rest covers direct scanout of a fullscreen window and resizes.
pub const BUFFERS_PER_KIND: usize = 6;

/// What identifies one registered buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BufferKey {
    pub device: u64,
    pub inode: u64,
    pub format: u32,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    key: BufferKey,
    kind: BufferKind,
    buffer_id: u64,
    last_use: u64,
}

/// Result of [`BufferTable::lookup`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lookup {
    /// The server has it.
    Known(u64),
    /// Register it under `buffer_id`; first unregister `evicted`, if any.
    New {
        buffer_id: u64,
        evicted: Option<u64>,
    },
}

/// Buffers registered with the current server connection.
#[derive(Debug, Default)]
pub struct BufferTable {
    entries: Vec<Entry>,
    next_id: u64,
    clock: u64,
}

impl BufferTable {
    pub fn lookup(&mut self, key: BufferKey, kind: BufferKind) -> Lookup {
        self.clock += 1;
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.key == key && entry.kind == kind)
        {
            entry.last_use = self.clock;
            return Lookup::Known(entry.buffer_id);
        }
        let same_kind = self
            .entries
            .iter()
            .filter(|entry| entry.kind == kind)
            .count();
        let evicted = (same_kind >= BUFFERS_PER_KIND)
            .then(|| {
                self.entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| entry.kind == kind)
                    .min_by_key(|(_, entry)| entry.last_use)
                    .map(|(index, _)| index)
            })
            .flatten()
            .map(|index| self.entries.swap_remove(index).buffer_id);
        self.next_id += 1;
        let buffer_id = self.next_id;
        self.entries.push(Entry {
            key,
            kind,
            buffer_id,
            last_use: self.clock,
        });
        Lookup::New { buffer_id, evicted }
    }

    /// Drops a buffer whose registration could not be sent.
    pub fn forget(&mut self, buffer_id: u64) {
        self.entries.retain(|entry| entry.buffer_id != buffer_id);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Cursor plane state compared between vblanks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorState {
    /// 0 when the cursor plane is off.
    pub fb_id: u32,
    pub x: i32,
    pub y: i32,
}

/// What to send for one vblank.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameDecision {
    pub flags: u8,
    /// Vblanks passed over since the previous frame.
    pub skipped: u32,
}

impl FrameDecision {
    pub fn content_changed(self) -> bool {
        self.flags & FRAME_FLAG_CONTENT_CHANGED != 0
    }

    pub fn cursor_changed(self) -> bool {
        self.flags & FRAME_FLAG_CURSOR_CHANGED != 0
    }
}

/// Decides which vblanks become frames.
#[derive(Debug)]
pub struct Pacer {
    min_interval_ns: u64,
    last_frame_ns: Option<u64>,
    skipped: u32,
    sent_fb: Option<u32>,
    sent_cursor: Option<CursorState>,
}

impl Pacer {
    /// `max_fps == 0` sends on every vblank where something changed.
    pub fn new(max_fps: u16) -> Self {
        // 10 % slack so 60 fps on a 60 Hz monitor never drops a vblank to jitter.
        let min_interval_ns = if max_fps == 0 {
            0
        } else {
            1_000_000_000 / u64::from(max_fps) * 9 / 10
        };
        Self {
            min_interval_ns,
            last_frame_ns: None,
            skipped: 0,
            sent_fb: None,
            sent_cursor: None,
        }
    }

    /// Whether this vblank may produce a frame at all (rate limit).
    pub fn rate_allows(&mut self, vblank_ns: u64) -> bool {
        let allowed = self
            .last_frame_ns
            .is_none_or(|last| vblank_ns.saturating_sub(last) >= self.min_interval_ns);
        if !allowed {
            self.skipped = self.skipped.saturating_add(1);
        }
        allowed
    }

    /// Frame for this vblank, or `None` when nothing changed.
    pub fn decide(&mut self, fb_id: u32, cursor: CursorState) -> Option<FrameDecision> {
        let mut flags = 0;
        if self.sent_fb != Some(fb_id) {
            flags |= FRAME_FLAG_CONTENT_CHANGED;
        }
        if self.sent_cursor != Some(cursor) {
            flags |= FRAME_FLAG_CURSOR_CHANGED;
        }
        if flags == 0 {
            self.skipped = self.skipped.saturating_add(1);
            return None;
        }
        Some(FrameDecision {
            flags,
            skipped: self.skipped,
        })
    }

    /// The frame for `decide`'s vblank was sent.
    pub fn sent(&mut self, vblank_ns: u64, fb_id: u32, cursor: CursorState) {
        self.last_frame_ns = Some(vblank_ns);
        self.skipped = 0;
        self.sent_fb = Some(fb_id);
        self.sent_cursor = Some(cursor);
    }

    /// The next frame must carry the whole state again (e.g. after the
    /// server's buffers were dropped).
    pub fn reset(&mut self) {
        self.sent_fb = None;
        self.sent_cursor = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(inode: u64) -> BufferKey {
        BufferKey {
            device: 1,
            inode,
            format: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            width: 2_560,
            height: 1_440,
            pitch: 10_240,
        }
    }

    #[test]
    fn flipping_buffers_are_registered_once() {
        let mut table = BufferTable::default();
        let a = table.lookup(key(10), BufferKind::Frame);
        let b = table.lookup(key(11), BufferKind::Frame);
        assert_eq!(
            a,
            Lookup::New {
                buffer_id: 1,
                evicted: None
            }
        );
        assert_eq!(
            b,
            Lookup::New {
                buffer_id: 2,
                evicted: None
            }
        );
        for _ in 0..10 {
            assert_eq!(table.lookup(key(10), BufferKind::Frame), Lookup::Known(1));
            assert_eq!(table.lookup(key(11), BufferKind::Frame), Lookup::Known(2));
        }
        // Same memory with another layout is another buffer.
        let mut resized = key(10);
        resized.width = 1_920;
        assert!(matches!(
            table.lookup(resized, BufferKind::Frame),
            Lookup::New { buffer_id: 3, .. }
        ));
        // A cursor never matches a frame buffer.
        assert!(matches!(
            table.lookup(key(10), BufferKind::Cursor),
            Lookup::New { buffer_id: 4, .. }
        ));
    }

    #[test]
    fn the_least_recently_used_buffer_of_the_kind_is_evicted() {
        let mut table = BufferTable::default();
        for inode in 0..BUFFERS_PER_KIND as u64 {
            table.lookup(key(inode), BufferKind::Frame);
        }
        table.lookup(key(100), BufferKind::Cursor);
        // Inode 0 is used again, so inode 1 is now the oldest frame buffer.
        table.lookup(key(0), BufferKind::Frame);
        let next = table.lookup(key(50), BufferKind::Frame);
        assert_eq!(
            next,
            Lookup::New {
                buffer_id: BUFFERS_PER_KIND as u64 + 2,
                evicted: Some(2)
            }
        );
        assert_eq!(table.len(), BUFFERS_PER_KIND + 1);
        table.forget(BUFFERS_PER_KIND as u64 + 2);
        assert_eq!(table.len(), BUFFERS_PER_KIND);
    }

    const HIDDEN: CursorState = CursorState {
        fb_id: 0,
        x: 0,
        y: 0,
    };

    #[test]
    fn a_still_desktop_sends_nothing() {
        let mut pacer = Pacer::new(0);
        let first = pacer.decide(7, HIDDEN).unwrap();
        assert!(first.content_changed() && first.cursor_changed());
        pacer.sent(0, 7, HIDDEN);
        for vblank in 1..=5 {
            assert!(pacer.rate_allows(vblank * 16_666_667));
            assert_eq!(pacer.decide(7, HIDDEN), None);
        }
        // The cursor moves: a frame with the same content, 5 vblanks skipped.
        let moved = CursorState {
            fb_id: 3,
            x: 10,
            y: 20,
        };
        let frame = pacer.decide(7, moved).unwrap();
        assert!(!frame.content_changed() && frame.cursor_changed());
        assert_eq!(frame.skipped, 5);
        pacer.sent(6 * 16_666_667, 7, moved);
        // Then the compositor flips.
        assert!(pacer.decide(8, moved).unwrap().content_changed());
        pacer.reset();
        assert_eq!(pacer.decide(7, moved).unwrap().flags, 3);
    }

    #[test]
    fn the_rate_limit_skips_vblanks() {
        // 30 fps on a 120 Hz monitor: one frame every fourth vblank.
        let mut pacer = Pacer::new(30);
        let period = 8_333_333;
        let mut sent = 0;
        for vblank in 0..120_u64 {
            let time = vblank * period;
            if pacer.rate_allows(time) {
                let fb = vblank as u32; // always changing
                if pacer.decide(fb, HIDDEN).is_some() {
                    pacer.sent(time, fb, HIDDEN);
                    sent += 1;
                }
            }
        }
        assert_eq!(sent, 30);
        // 60 fps on a 60 Hz monitor drops nothing despite jitter.
        let mut pacer = Pacer::new(60);
        let mut time = 0;
        for vblank in 0..60_u32 {
            time += if vblank % 2 == 0 {
                16_400_000
            } else {
                16_900_000
            };
            assert!(pacer.rate_allows(time), "vblank {vblank}");
            pacer.sent(time, vblank, HIDDEN);
        }
    }
}
