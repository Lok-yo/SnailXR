const NANOS_PER_SECOND: i128 = 1_000_000_000;

/// Converts validated POSIX `timespec` components without importing a native
/// platform type into the shared portion of the crate.
pub(crate) fn timespec_parts_to_nanos(seconds: i128, nanoseconds: i128) -> Option<u64> {
    if seconds < 0 || !(0..NANOS_PER_SECOND).contains(&nanoseconds) {
        return None;
    }

    let total = seconds
        .checked_mul(NANOS_PER_SECOND)?
        .checked_add(nanoseconds)?;
    u64::try_from(total).ok()
}

#[cfg(test)]
mod tests {
    use super::timespec_parts_to_nanos;

    #[test]
    fn converts_normalized_components() {
        assert_eq!(timespec_parts_to_nanos(7, 42), Some(7_000_000_042));
        assert_eq!(timespec_parts_to_nanos(0, 999_999_999), Some(999_999_999));
    }

    #[test]
    fn rejects_negative_or_unnormalized_components() {
        assert_eq!(timespec_parts_to_nanos(-1, 0), None);
        assert_eq!(timespec_parts_to_nanos(0, -1), None);
        assert_eq!(timespec_parts_to_nanos(0, 1_000_000_000), None);
    }

    #[test]
    fn rejects_values_outside_u64_nanoseconds() {
        assert_eq!(timespec_parts_to_nanos(i128::MAX, 0), None);
        assert_eq!(timespec_parts_to_nanos(i128::from(u64::MAX), 0), None);
    }
}
