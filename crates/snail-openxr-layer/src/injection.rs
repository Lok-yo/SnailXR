//! Pure admission policy before the all-or-native stereo pose commit.

use snail_local_ipc::PoseSource;

use crate::pose_worker::CachedPose;

#[derive(Clone, Copy, Debug)]
pub(crate) struct PosePolicy {
    pub source_space_id: u64,
    pub generation: u32,
    pub clock_revision: u64,
    pub spatial_revision: u64,
    pub max_sample_age_ns: u64,
    pub max_reply_age_ns: u64,
    pub max_display_skew_ns: u64,
    pub max_uncertainty_ns: u64,
    pub max_future_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub(crate) enum Fallback {
    Disabled,
    RuntimeResult,
    ViewLayout,
    RuntimePose,
    Session,
    Space,
    Recenter,
    MetadataBusy,
    Clock,
    NoSample,
    SampleBusy,
    Source,
    Identity,
    Revisions,
    Stale,
    Future,
    Uncertain,
    InvalidPose,
}

impl Fallback {
    pub const COUNT: usize = Self::InvalidPose as usize + 1;
}

impl PosePolicy {
    /// Guard limits for an explicit synthetic experiment; not tuned defaults or
    /// performance claims for real Quest tracking.
    pub fn synthetic() -> Self {
        Self {
            source_space_id: 1,
            generation: 1,
            clock_revision: 1,
            spatial_revision: 1,
            max_sample_age_ns: 50_000_000,
            max_reply_age_ns: 50_000_000,
            max_display_skew_ns: 30_000_000,
            max_uncertainty_ns: 2_000_000,
            max_future_ns: 2_000_000,
        }
    }

    pub fn admit(
        &self,
        cached: CachedPose,
        app_space_id: u64,
        now_ns: u64,
        display_ns: u64,
    ) -> Result<(), Fallback> {
        let update = cached.update;
        if update.source != PoseSource::SyntheticAppSpace {
            return Err(Fallback::Source);
        }
        if cached.epoch.is_empty()
            || update.source_space_id != self.source_space_id
            || update.source_space_id != app_space_id
            || update.session_id.get() == 0
        {
            return Err(Fallback::Identity);
        }
        if update.reference_space_generation.get() != self.generation
            || update.clock_mapping_revision != self.clock_revision
            || update.spatial_transform_revision != self.spatial_revision
        {
            return Err(Fallback::Revisions);
        }
        if !update.is_well_formed()
            || !update.head.validity.position.is_valid()
            || !update.head.validity.orientation.is_valid()
        {
            return Err(Fallback::InvalidPose);
        }
        let uncertainty = update.mapping_uncertainty.as_nanos();
        if uncertainty > self.max_uncertainty_ns {
            return Err(Fallback::Uncertain);
        }
        for timestamp in [
            cached.received_at_worker_ns,
            update.received_at_pc.as_nanos(),
            update.observed_at_pc.as_nanos(),
        ] {
            if timestamp > now_ns.saturating_add(self.max_future_ns) {
                return Err(Fallback::Future);
            }
        }
        if now_ns.saturating_sub(cached.received_at_worker_ns) > self.max_reply_age_ns
            || now_ns.saturating_sub(update.received_at_pc.as_nanos()) > self.max_sample_age_ns
            || now_ns
                .saturating_sub(update.observed_at_pc.as_nanos())
                .saturating_add(uncertainty)
                > self.max_sample_age_ns
            || display_ns
                .abs_diff(update.pose_time_pc.as_nanos())
                .saturating_add(uncertainty)
                > self.max_display_skew_ns
            || display_ns
                .abs_diff(update.target_display_time_pc.as_nanos())
                .saturating_add(uncertainty)
                > self.max_display_skew_ns
        {
            return Err(Fallback::Stale);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Fallback, PosePolicy};
    use crate::test_support::cached;
    use snail_core::{ClockDomain, DurationNs, ReferenceSpaceGeneration, TimestampNs};
    use snail_local_ipc::PoseSource;

    #[test]
    fn uncertainty_counts_against_freshness_and_display_skew_bounds() {
        let policy = PosePolicy::synthetic();
        let mut sample = cached(1);
        assert_eq!(
            policy.admit(sample, 1, 1_000_000_000, 1_030_000_000),
            Ok(())
        );
        sample.update.mapping_uncertainty = DurationNs::new(1);
        assert_eq!(
            policy.admit(sample, 1, 1_000_000_000, 1_030_000_000),
            Err(Fallback::Stale)
        );
        sample.update.mapping_uncertainty = DurationNs::new(3_000_000);
        assert_eq!(
            policy.admit(sample, 1, 1_000_000_000, 1_000_000_000),
            Err(Fallback::Uncertain)
        );
        assert_eq!(
            policy.admit(cached(1), 1, 1_050_000_001, 1_000_000_000),
            Err(Fallback::Stale)
        );
    }

    #[test]
    fn generation_clock_and_spatial_revisions_never_share_identity() {
        let policy = PosePolicy::synthetic();
        for field in 0..3 {
            let mut sample = cached(1);
            match field {
                0 => {
                    sample.update.reference_space_generation =
                        ReferenceSpaceGeneration::new(2).unwrap()
                }
                1 => sample.update.clock_mapping_revision = 2,
                _ => sample.update.spatial_transform_revision = 2,
            }
            assert_eq!(
                policy.admit(sample, 1, 1_000_000_000, 1_000_000_000),
                Err(Fallback::Revisions)
            );
        }
    }

    #[test]
    fn real_sources_ambiguous_spaces_future_times_and_wrong_domains_fail_closed() {
        let policy = PosePolicy::synthetic();
        let sample = cached(1);
        assert_eq!(
            policy.admit(sample, 2, 1_000_000_000, 1_000_000_000),
            Err(Fallback::Identity)
        );
        let mut real = sample;
        real.update.source = PoseSource::QuestM6;
        assert_eq!(
            policy.admit(real, 1, 1_000_000_000, 1_000_000_000),
            Err(Fallback::Source)
        );
        let mut future = sample;
        future.update.received_at_pc = TimestampNs::new(ClockDomain::Pc, 1_003_000_000);
        assert_eq!(
            policy.admit(future, 1, 1_000_000_000, 1_000_000_000),
            Err(Fallback::Future)
        );
        let mut wrong_domain = sample;
        wrong_domain.update.pose_time_pc = TimestampNs::new(ClockDomain::Headset, 1_000_000_000);
        assert_eq!(
            policy.admit(wrong_domain, 1, 1_000_000_000, 1_000_000_000),
            Err(Fallback::InvalidPose)
        );
    }
}
