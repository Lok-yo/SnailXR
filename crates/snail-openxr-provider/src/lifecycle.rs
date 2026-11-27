//! Fixed image ordering, separate from native object ownership.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Available,
    Acquired(u64),
    Waited(u64),
    Released,
}

#[derive(Debug)]
pub(crate) struct ImageOrder {
    phases: [Phase; 3],
    next_order: u64,
    last_released: Option<usize>,
}
impl Default for ImageOrder {
    fn default() -> Self {
        Self {
            phases: [Phase::Available; 3],
            next_order: 1,
            last_released: None,
        }
    }
}
impl ImageOrder {
    pub fn acquire(&mut self, busy: [bool; 3]) -> Option<usize> {
        let index = self
            .phases
            .iter()
            .enumerate()
            .find(|(index, phase)| {
                !busy[*index] && matches!(phase, Phase::Available | Phase::Released)
            })?
            .0;
        let order = self.next_order;
        self.next_order = order.checked_add(1)?;
        self.phases[index] = Phase::Acquired(order);
        Some(index)
    }
    pub fn wait(&mut self) -> Option<usize> {
        let (index, order) = self
            .phases
            .iter()
            .enumerate()
            .filter_map(|(index, phase)| {
                if let Phase::Acquired(order) = phase {
                    Some((index, *order))
                } else {
                    None
                }
            })
            .min_by_key(|(_, order)| *order)?;
        self.phases[index] = Phase::Waited(order);
        Some(index)
    }
    pub fn release(&mut self) -> Option<usize> {
        let (index, order) = self
            .phases
            .iter()
            .enumerate()
            .filter_map(|(index, phase)| match phase {
                Phase::Acquired(order) | Phase::Waited(order) => Some((index, *order)),
                _ => None,
            })
            .min_by_key(|(_, order)| *order)?;
        if self.phases[index] != Phase::Waited(order) {
            return None;
        }
        self.phases[index] = Phase::Released;
        self.last_released = Some(index);
        Some(index)
    }
    pub fn submitted_image(&self) -> Option<usize> {
        self.last_released
            .filter(|index| self.phases[*index] == Phase::Released)
    }
    pub fn has_app_leases(&self) -> bool {
        self.phases
            .iter()
            .any(|phase| matches!(phase, Phase::Acquired(_) | Phase::Waited(_)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multiple_acquires_wait_and_release_in_acquire_order() {
        let mut order = ImageOrder::default();
        assert_eq!(order.acquire([false; 3]), Some(0));
        assert_eq!(order.acquire([false; 3]), Some(1));
        assert_eq!(order.release(), None);
        assert_eq!(order.wait(), Some(0));
        assert_eq!(order.wait(), Some(1));
        assert_eq!(order.release(), Some(0));
        assert_eq!(order.release(), Some(1));
        assert_eq!(order.submitted_image(), Some(1));
        assert!(!order.has_app_leases());
    }
    #[test]
    fn runtime_busy_images_and_unreleased_images_cannot_be_captured_or_reused() {
        let mut order = ImageOrder::default();
        assert_eq!(order.acquire([true, false, true]), Some(1));
        assert_eq!(order.wait(), Some(1));
        assert_eq!(order.submitted_image(), None);
        assert_eq!(order.acquire([true; 3]), None);
        assert_eq!(order.release(), Some(1));
        assert_eq!(order.acquire([true, false, true]), Some(1));
        assert_eq!(order.submitted_image(), None);
    }
}
