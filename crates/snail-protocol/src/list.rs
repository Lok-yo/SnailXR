//! Bounded lists carried by v0.7 messages, without allocation.

use core::fmt;

use crate::desktop::Source;
use crate::settings::{SettingDescriptor, SettingEntry, SettingResult};

mod sealed {
    pub trait Sealed {}
}

/// Element type of a [`WireList`]. Implemented only by this crate.
pub trait ListItem<'a>: Copy + sealed::Sealed {
    /// Decodes one element from bytes the codec already validated and
    /// advances `bytes` past it.
    #[doc(hidden)]
    fn decode_validated(bytes: &mut &'a [u8]) -> Option<Self>;
}

/// A bounded list inside a message.
///
/// When building a message it borrows a slice ([`WireList::new`]). A decoded
/// message keeps the validated wire bytes and decodes elements while
/// iterating, so decoding still performs no heap allocation. Two lists are
/// equal when their elements are equal, whatever their representation.
pub struct WireList<'a, T> {
    repr: Repr<'a, T>,
}

enum Repr<'a, T> {
    Items(&'a [T]),
    Wire { bytes: &'a [u8], len: u16 },
}

impl<T> Clone for Repr<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Repr<'_, T> {}

impl<T> Clone for WireList<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for WireList<'_, T> {}

impl<'a, T> WireList<'a, T> {
    /// A list that borrows `items`, for encoding.
    pub const fn new(items: &'a [T]) -> Self {
        Self {
            repr: Repr::Items(items),
        }
    }

    pub(crate) const fn from_wire(bytes: &'a [u8], len: u16) -> Self {
        Self {
            repr: Repr::Wire { bytes, len },
        }
    }

    /// Number of elements.
    pub const fn len(&self) -> usize {
        match self.repr {
            Repr::Items(items) => items.len(),
            Repr::Wire { len, .. } => len as usize,
        }
    }

    /// Whether the list has no elements.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<'a, T: ListItem<'a>> WireList<'a, T> {
    /// Iterates over the elements by value.
    pub fn iter(&self) -> WireListIter<'a, T> {
        WireListIter {
            repr: match self.repr {
                Repr::Items(items) => IterRepr::Items(items.iter()),
                Repr::Wire { bytes, len } => IterRepr::Wire {
                    bytes,
                    remaining: len,
                },
            },
        }
    }
}

impl<'a, T: ListItem<'a> + PartialEq> PartialEq for WireList<'a, T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<'a, T: ListItem<'a> + Eq> Eq for WireList<'a, T> {}

impl<'a, T: ListItem<'a> + fmt::Debug> fmt::Debug for WireList<'a, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self.iter()).finish()
    }
}

impl<'a, T: ListItem<'a>> IntoIterator for &WireList<'a, T> {
    type Item = T;
    type IntoIter = WireListIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over a [`WireList`].
pub struct WireListIter<'a, T> {
    repr: IterRepr<'a, T>,
}

enum IterRepr<'a, T> {
    Items(core::slice::Iter<'a, T>),
    Wire { bytes: &'a [u8], remaining: u16 },
}

impl<T> Clone for WireListIter<'_, T> {
    fn clone(&self) -> Self {
        Self {
            repr: match &self.repr {
                IterRepr::Items(items) => IterRepr::Items(items.clone()),
                IterRepr::Wire { bytes, remaining } => IterRepr::Wire {
                    bytes,
                    remaining: *remaining,
                },
            },
        }
    }
}

impl<'a, T: ListItem<'a>> Iterator for WireListIter<'a, T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        match &mut self.repr {
            IterRepr::Items(items) => items.next().copied(),
            IterRepr::Wire { bytes, remaining } => {
                if *remaining == 0 {
                    return None;
                }
                let item = T::decode_validated(bytes);
                // The codec validated every element before building the list;
                // stop instead of panicking if that ever stops holding.
                *remaining = if item.is_some() { *remaining - 1 } else { 0 };
                item
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = match &self.repr {
            IterRepr::Items(items) => items.len(),
            IterRepr::Wire { remaining, .. } => usize::from(*remaining),
        };
        (len, Some(len))
    }
}

impl<'a, T: ListItem<'a>> ExactSizeIterator for WireListIter<'a, T> {}

impl<'a, T: ListItem<'a>> core::iter::FusedIterator for WireListIter<'a, T> {}

macro_rules! list_item {
    ($item:ty, $read:path) => {
        impl<'a> sealed::Sealed for $item {}

        impl<'a> ListItem<'a> for $item {
            fn decode_validated(bytes: &mut &'a [u8]) -> Option<Self> {
                let mut reader = crate::codec::Reader::new(*bytes);
                let item = $read(&mut reader).ok()?;
                *bytes = reader.rest();
                Some(item)
            }
        }
    };
}

list_item!(SettingEntry, crate::codec_v07::read_setting_entry);
list_item!(SettingDescriptor, crate::codec_v07::read_setting_descriptor);
list_item!(SettingResult, crate::codec_v07::read_setting_result);
list_item!(Source<'a>, crate::codec_v07::read_source);
