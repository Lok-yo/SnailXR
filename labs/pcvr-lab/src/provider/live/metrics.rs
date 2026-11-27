//! Worker/application-only bounded diagnostics. Never used to retag a frame
//! or relax its admission policy, and never sorted inside an XR callback.
use snail_core::{ClockDomain, TimestampNs};
use snail_server::NsSummary;

const CAPACITY: usize = 512;

#[derive(Clone)]
pub(super) struct Samples {
    values: [i64; CAPACITY],
    next: usize,
    retained: usize,
    total: u64,
}

impl Default for Samples {
    fn default() -> Self {
        Self {
            values: [0; CAPACITY],
            next: 0,
            retained: 0,
            total: 0,
        }
    }
}

impl Samples {
    pub(super) fn observe(&mut self, value: i64) {
        self.values[self.next] = value;
        self.next = (self.next + 1) % CAPACITY;
        self.retained = (self.retained + 1).min(CAPACITY);
        self.total = self.total.saturating_add(1);
    }

    pub(super) fn duration(
        &mut self,
        later: TimestampNs,
        earlier: TimestampNs,
    ) -> Result<(), String> {
        self.observe(pc_delta(later, earlier)?);
        Ok(())
    }

    pub(super) fn summary(&self) -> Option<NsSummary> {
        if self.retained == 0 {
            return None;
        }
        let mut sorted = self.values;
        let window = &mut sorted[..self.retained];
        window.sort_unstable();
        let percentile = |p: usize| window[(window.len() - 1) * p / 100];
        Some(NsSummary {
            total_observations: self.total,
            retained_observations: self.retained as u16,
            minimum_ns: window[0],
            p50_ns: percentile(50),
            p95_ns: percentile(95),
            p99_ns: percentile(99),
            maximum_ns: window[window.len() - 1],
        })
    }
}

pub(super) fn pc_delta(later: TimestampNs, earlier: TimestampNs) -> Result<i64, String> {
    if later.domain() != ClockDomain::Pc || earlier.domain() != ClockDomain::Pc {
        return Err("pipeline diagnostic requires two PC monotonic times".into());
    }
    i64::try_from(i128::from(later.as_nanos()) - i128::from(earlier.as_nanos()))
        .map_err(|_| "pipeline diagnostic difference overflow".into())
}

#[derive(Default)]
pub(super) struct AppStages {
    pub pacer: Samples,
    pub fresh_input_wait: Samples,
    pub view_query: Samples,
    pub render_submit: Samples,
    pub target_lead_before_render: Samples,
    pub observation_age_before_render: Samples,
}

impl AppStages {
    pub(super) fn report(&self) -> String {
        format!("pacer={:?} fresh_input_wait={:?} view_query={:?} render_submit={:?} target_lead_before_render={:?} observation_age_before_render={:?}",
            self.pacer.summary(), self.fresh_input_wait.summary(), self.view_query.summary(), self.render_submit.summary(),
            self.target_lead_before_render.summary(), self.observation_age_before_render.summary())
    }
}

#[derive(Default)]
pub(super) struct EncodeStages {
    pub worker_delay: Samples,
    pub capture_readback: Samples,
    pub nv12_staging: Samples,
    pub credit: Samples,
    pub render_to_encoded: Samples,
    pub capture_to_encoded: Samples,
    pub target_lead_before_encode: Samples,
    pub target_lead_after_encode: Samples,
    pub conservative_budget_after_encode: Samples,
}

impl EncodeStages {
    pub(super) fn report(&self) -> String {
        format!("worker_delay={:?} capture_readback={:?} nv12_staging={:?} credit={:?} render_to_encoded={:?} capture_to_encoded={:?} target_lead_before_encode={:?} target_lead_after_encode={:?} conservative_budget_after_encode={:?}",
            self.worker_delay.summary(), self.capture_readback.summary(), self.nv12_staging.summary(),
            self.credit.summary(), self.render_to_encoded.summary(), self.capture_to_encoded.summary(),
            self.target_lead_before_encode.summary(), self.target_lead_after_encode.summary(),
            self.conservative_budget_after_encode.summary())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pc(value: u64) -> TimestampNs {
        TimestampNs::new(ClockDomain::Pc, value)
    }

    #[test]
    fn signed_budget_never_clamps_a_missed_target_or_mixes_clocks() {
        assert_eq!(pc_delta(pc(10), pc(30)).unwrap(), -20);
        assert!(pc_delta(TimestampNs::new(ClockDomain::Headset, 10), pc(30)).is_err());
        assert!(pc_delta(pc(u64::MAX), pc(0)).is_err());
    }

    #[test]
    fn stage_history_is_bounded_and_percentiles_keep_negative_values() {
        let mut values = Samples::default();
        assert!(values.summary().is_none());
        for value in -10..(CAPACITY as i64 + 10) {
            values.observe(value);
        }
        let summary = values.summary().unwrap();
        assert_eq!(summary.retained_observations, CAPACITY as u16);
        assert_eq!(summary.total_observations, CAPACITY as u64 + 20);
        assert_eq!(summary.minimum_ns, 10);
        assert_eq!(summary.maximum_ns, CAPACITY as i64 + 9);
        let mut signed = Samples::default();
        for value in [-8, -4, 0, 4, 8] {
            signed.observe(value);
        }
        assert_eq!(signed.summary().unwrap().p50_ns, 0);
        assert_eq!(signed.summary().unwrap().minimum_ns, -8);
    }
}
