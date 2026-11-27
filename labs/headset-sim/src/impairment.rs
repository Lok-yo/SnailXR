//! Deterministic UDP / slow-Wi-Fi link impairment simulator (`--read-mbps`, loss, burst, jitter).

use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// Configuration for simulated wireless link impairments on inbound server datagrams.
#[derive(Clone, Debug, Default)]
pub struct LinkImpairmentConfig {
    /// Simulated link drain bandwidth limit in Mbps (`None` = unthrottled).
    pub read_mbps: Option<f64>,
    /// Random uniform packet drop percentage (`0.0..=100.0`).
    pub loss_pct: f64,
    /// Deterministic burst loss: every `period` packets, drop `count` consecutive packets.
    pub burst_loss: Option<(u64, u32)>,
    /// Added constant one-way latency in milliseconds.
    pub delay_ms: u64,
    /// Added random uniform delay jitter in milliseconds (`0..=jitter_ms`).
    pub jitter_ms: u64,
    /// Deterministic PRNG seed.
    pub seed: u64,
    /// Bounded queue capacity before tail-dropping datagrams.
    pub max_queue_packets: usize,
}

/// Statistics accumulated by [`LinkImpairment`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinkStats {
    pub total_in: u64,
    pub delivered: u64,
    pub loss_dropped: u64,
    pub burst_dropped: u64,
    pub queue_overflow_drops: u64,
    pub max_queue_depth: usize,
    pub max_added_delay_ns: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ScheduledDatagram {
    release_at_ns: u64,
    order: u64,
    enqueued_at_ns: u64,
    bytes: Vec<u8>,
}

impl Ord for ScheduledDatagram {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.release_at_ns
            .cmp(&other.release_at_ns)
            .then_with(|| self.order.cmp(&other.order))
    }
}

impl PartialOrd for ScheduledDatagram {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Deterministic link impairment filter applied before packet decoding.
#[derive(Debug)]
pub struct LinkImpairment {
    cfg: LinkImpairmentConfig,
    prng_state: u64,
    packet_counter: u64,
    burst_remaining: u32,
    next_wire_free_ns: u64,
    queue: BinaryHeap<Reverse<ScheduledDatagram>>,
    stats: LinkStats,
}

impl LinkImpairment {
    pub fn new(mut cfg: LinkImpairmentConfig) -> Self {
        if cfg.seed == 0 {
            cfg.seed = 0x5EED_5A11_0000_0001;
        }
        if cfg.max_queue_packets == 0 {
            cfg.max_queue_packets = 2048;
        }
        Self {
            prng_state: cfg.seed,
            cfg,
            packet_counter: 0,
            burst_remaining: 0,
            next_wire_free_ns: 0,
            queue: BinaryHeap::new(),
            stats: LinkStats::default(),
        }
    }

    pub const fn is_bypass(&self) -> bool {
        self.cfg.read_mbps.is_none()
            && self.cfg.loss_pct <= 0.0
            && self.cfg.burst_loss.is_none()
            && self.cfg.delay_ms == 0
            && self.cfg.jitter_ms == 0
    }

    pub const fn stats(&self) -> &LinkStats {
        &self.stats
    }

    pub fn queue_depth(&self) -> usize {
        self.queue.len()
    }

    /// Update random packet loss percentage in-place without dropping queued packets or stats.
    pub fn set_loss_pct(&mut self, pct: f64) {
        if pct.is_finite() {
            self.cfg.loss_pct = pct.clamp(0.0, 100.0);
        }
    }

    /// Update simulated link drain rate in-place without dropping queued packets or stats.
    pub fn set_read_mbps(&mut self, read_mbps: Option<f64>) {
        self.cfg.read_mbps = read_mbps.filter(|m| m.is_finite() && *m > 0.0);
        if self.cfg.read_mbps.is_none() {
            self.next_wire_free_ns = 0;
        }
    }

    /// Update constant one-way delay in-place without dropping queued packets or stats.
    pub fn set_delay_ms(&mut self, delay_ms: u64) {
        self.cfg.delay_ms = delay_ms;
    }

    pub const fn config(&self) -> &LinkImpairmentConfig {
        &self.cfg
    }

    /// Ingest a freshly received datagram at `now_ns`.
    pub fn ingest(&mut self, now_ns: u64, bytes: Vec<u8>) {
        self.stats.total_in = self.stats.total_in.saturating_add(1);
        self.packet_counter = self.packet_counter.saturating_add(1);

        if let Some((every_n, burst_len)) = self.cfg.burst_loss {
            if every_n > 0 && burst_len > 0 && self.packet_counter.is_multiple_of(every_n) {
                self.burst_remaining = burst_len;
            }
        }
        if self.burst_remaining > 0 {
            self.burst_remaining -= 1;
            self.stats.burst_dropped = self.stats.burst_dropped.saturating_add(1);
            return;
        }

        if self.cfg.loss_pct > 0.0 {
            let roll = self.next_unit_f64() * 100.0;
            if roll < self.cfg.loss_pct {
                self.stats.loss_dropped = self.stats.loss_dropped.saturating_add(1);
                return;
            }
        }

        let mut release_ns = now_ns.saturating_add(self.cfg.delay_ms.saturating_mul(1_000_000));
        if self.cfg.jitter_ms > 0 {
            let j_ns = self.next_u64() % (self.cfg.jitter_ms.saturating_mul(1_000_000) + 1);
            release_ns = release_ns.saturating_add(j_ns);
        }

        if let Some(mbps) = self.cfg.read_mbps {
            if mbps > 0.0 {
                let bits = (bytes.len() as f64) * 8.0;
                let tx_ns = ((bits * 1_000.0) / mbps).round().max(1.0) as u64;
                let start_ns = release_ns.max(self.next_wire_free_ns);
                release_ns = start_ns.saturating_add(tx_ns);
                self.next_wire_free_ns = release_ns;
            }
        }

        if self.queue.len() >= self.cfg.max_queue_packets {
            self.stats.queue_overflow_drops = self.stats.queue_overflow_drops.saturating_add(1);
            return;
        }

        let added_ns = release_ns.saturating_sub(now_ns);
        self.stats.max_added_delay_ns = self.stats.max_added_delay_ns.max(added_ns);

        self.queue.push(Reverse(ScheduledDatagram {
            release_at_ns: release_ns,
            order: self.packet_counter,
            enqueued_at_ns: now_ns,
            bytes,
        }));
        self.stats.max_queue_depth = self.stats.max_queue_depth.max(self.queue.len());
    }

    /// Pop all datagrams scheduled for delivery at or before `now_ns`.
    pub fn drain_ready(&mut self, now_ns: u64, out: &mut Vec<(u64, Vec<u8>)>) {
        while let Some(Reverse(head)) = self.queue.peek() {
            if head.release_at_ns > now_ns {
                break;
            }
            if let Some(Reverse(item)) = self.queue.pop() {
                self.stats.delivered = self.stats.delivered.saturating_add(1);
                let queueing_delay_ns = now_ns.saturating_sub(item.enqueued_at_ns);
                out.push((queueing_delay_ns, item.bytes));
            }
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.prng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.prng_state = x;
        x
    }

    fn next_unit_f64(&mut self) -> f64 {
        (self.next_u64() as f64) / (u64::MAX as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_loss_and_bandwidth_pacing_work_deterministically() {
        let mut link = LinkImpairment::new(LinkImpairmentConfig {
            read_mbps: Some(10.0), // 10 Mbps => 1000 B => 800 us
            burst_loss: Some((5, 2)),
            ..LinkImpairmentConfig::default()
        });

        for i in 0..10_u64 {
            link.ingest(1_000_000, vec![i as u8; 1000]);
        }

        // Packets 5, 6 and 10 dropped by burst_loss (5%5==0 drops 5 & 6; 10%5==0 drops 10).
        assert_eq!(link.stats().total_in, 10);
        assert_eq!(link.stats().burst_dropped, 3);

        let mut ready = Vec::new();
        link.drain_ready(1_000_000, &mut ready);
        assert!(ready.is_empty());

        link.drain_ready(1_000_000 + 2_000_000, &mut ready);
        assert_eq!(ready.len(), 2);

        link.drain_ready(100_000_000, &mut ready);
        assert_eq!(ready.len(), 7);
    }

    #[test]
    fn inplace_mutators_preserve_queued_packets_and_stats() {
        let mut link = LinkImpairment::new(LinkImpairmentConfig {
            delay_ms: 20,
            ..LinkImpairmentConfig::default()
        });
        link.ingest(1_000_000, vec![1, 2, 3]);
        assert_eq!(link.queue_depth(), 1);
        link.set_loss_pct(15.0);
        link.set_read_mbps(Some(12.0));
        link.set_delay_ms(5);
        assert_eq!(link.queue_depth(), 1);
        assert_eq!(link.stats().total_in, 1);
        assert_eq!(link.config().loss_pct, 15.0);
        assert_eq!(link.config().read_mbps, Some(12.0));
        assert_eq!(link.config().delay_ms, 5);
    }
}
