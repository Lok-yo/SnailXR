//! Small explicit bounded containers for application-owned admission.

use std::collections::VecDeque;

/// FIFO whose item count can never exceed its construction capacity.
#[derive(Clone, Debug)]
pub struct BoundedQueue<T> {
    items: VecDeque<T>,
    capacity: usize,
    maximum_depth: usize,
}

impl<T> BoundedQueue<T> {
    /// Allocates storage for exactly one explicit item-count bound.
    pub fn new(capacity: usize) -> Result<Self, QueueConfigurationError> {
        if capacity == 0 {
            return Err(QueueConfigurationError::ZeroCapacity);
        }
        Ok(Self {
            items: VecDeque::with_capacity(capacity),
            capacity,
            maximum_depth: 0,
        })
    }

    /// Admits an item or returns ownership without changing the queue.
    pub fn try_push(&mut self, item: T) -> Result<(), QueueFull<T>> {
        if self.items.len() == self.capacity {
            return Err(QueueFull(item));
        }
        self.items.push_back(item);
        self.maximum_depth = self.maximum_depth.max(self.items.len());
        Ok(())
    }

    /// Removes the oldest admitted item.
    pub fn pop(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    /// Current item count.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether no items are retained.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Immutable configured capacity.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Highest depth observed since construction.
    pub const fn maximum_depth(&self) -> usize {
        self.maximum_depth
    }
}

/// One-slot latest-state container.
#[derive(Clone, Debug, Default)]
pub struct LatestValue<T> {
    value: Option<T>,
    replacements: u64,
}

impl<T> LatestValue<T> {
    /// Creates an empty latest-state slot.
    pub const fn new() -> Self {
        Self {
            value: None,
            replacements: 0,
        }
    }

    /// Publishes a complete value and returns any replaced stale value.
    pub fn publish(&mut self, value: T) -> Option<T> {
        let replaced = self.value.replace(value);
        if replaced.is_some() {
            self.replacements = self.replacements.saturating_add(1);
        }
        replaced
    }

    /// Takes the newest complete value.
    pub fn take(&mut self) -> Option<T> {
        self.value.take()
    }

    /// Whether a value is currently retained.
    pub const fn is_empty(&self) -> bool {
        self.value.is_none()
    }

    /// Lifetime count of replaced stale values.
    pub const fn replacements(&self) -> u64 {
        self.replacements
    }
}

/// Invalid bounded container configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueConfigurationError {
    /// A FIFO cannot provide useful bounded admission with zero capacity.
    ZeroCapacity,
}

impl core::fmt::Display for QueueConfigurationError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("bounded queue capacity must be nonzero")
    }
}

impl std::error::Error for QueueConfigurationError {}

/// Ownership-preserving rejection from a full [`BoundedQueue`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueFull<T>(pub T);

#[cfg(test)]
mod tests {
    use super::{BoundedQueue, LatestValue, QueueFull};

    #[test]
    fn fifo_refuses_growth_and_returns_rejected_item() {
        let mut queue = BoundedQueue::new(2).expect("nonzero capacity is valid");
        queue.try_push(1).expect("first slot is available");
        queue.try_push(2).expect("second slot is available");

        assert_eq!(queue.try_push(3), Err(QueueFull(3)));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.maximum_depth(), 2);
        assert_eq!(queue.pop(), Some(1));
        assert_eq!(queue.pop(), Some(2));
    }

    #[test]
    fn latest_value_replaces_stale_state_without_backlog() {
        let mut latest = LatestValue::new();
        assert_eq!(latest.publish(10), None);
        assert_eq!(latest.publish(11), Some(10));
        assert_eq!(latest.publish(12), Some(11));
        assert_eq!(latest.take(), Some(12));
        assert_eq!(latest.replacements(), 2);
        assert!(latest.is_empty());
    }
}
