//! Stable identifiers shared across SnailXR components.

/// Identifies one frame throughout its complete lifetime.
///
/// A frame keeps the same identifier through capture, encode, transport,
/// decode, and presentation. The component that admits a frame into the
/// pipeline owns allocation of the identifier.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(transparent)]
pub struct FrameId(u64);

impl FrameId {
    /// Creates an identifier from its wire-compatible integer value.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the underlying integer value.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the next identifier, or `None` instead of wrapping at `u64::MAX`.
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
}

impl From<u64> for FrameId {
    fn from(value: u64) -> Self {
        Self::new(value)
    }
}

impl From<FrameId> for u64 {
    fn from(value: FrameId) -> Self {
        value.get()
    }
}

/// Identifies a connection session and isolates packets from other sessions.
///
/// Generation and randomness policy belong to the future session coordinator.
/// This type only preserves the full 128-bit identity without truncation.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(transparent)]
pub struct SessionId(u128);

impl SessionId {
    /// Creates a session identifier from its integer representation.
    pub const fn new(value: u128) -> Self {
        Self(value)
    }

    /// Returns the underlying integer value.
    pub const fn get(self) -> u128 {
        self.0
    }
}

impl From<u128> for SessionId {
    fn from(value: u128) -> Self {
        Self::new(value)
    }
}

impl From<SessionId> for u128 {
    fn from(value: SessionId) -> Self {
        value.get()
    }
}

/// Identifies a controller within a session.
///
/// Values are protocol-neutral. The constants reserve the first two values for
/// the primary left and right controllers without preventing future devices.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(transparent)]
pub struct ControllerId(u16);

impl ControllerId {
    /// Primary left-hand controller.
    pub const LEFT: Self = Self(0);

    /// Primary right-hand controller.
    pub const RIGHT: Self = Self(1);

    /// Creates a controller identifier.
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    /// Returns the underlying integer value.
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl From<u16> for ControllerId {
    fn from(value: u16) -> Self {
        Self::new(value)
    }
}

impl From<ControllerId> for u16 {
    fn from(value: ControllerId) -> Self {
        value.get()
    }
}

#[cfg(test)]
mod tests {
    use super::FrameId;

    #[test]
    fn frame_ids_do_not_wrap_silently() {
        assert_eq!(FrameId::new(7).checked_next(), Some(FrameId::new(8)));
        assert_eq!(FrameId::new(u64::MAX).checked_next(), None);
    }
}
