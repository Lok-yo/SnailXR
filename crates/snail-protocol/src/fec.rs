//! Allocation-free interleaved systematic XOR erasure coding helpers for `v0.5` video shards.
//!
//! A frame of `K` data shards carries `P` parity shards (`1 <= P <= min(K, 256)`).
//! Parity group `g` (`0 <= g < P`) is the XOR of every data shard `i` where
//! `i % P == g`, with any short final data shard implicitly zero-padded to
//! `shard_bytes`.
//!
//! Because consecutive data shards land in different parity groups, a burst of
//! up to `P` consecutive lost packets (typical Wi-Fi A-MPDU loss) leaves at most
//! one missing shard per group and is fully recoverable without a keyframe.

/// Upper bound on parity shards per frame (bounds receiver storage).
pub const MAX_PARITY_SHARDS_PER_FRAME: u16 = 256;

/// Lowest parity overhead the adaptive policy uses, in per-mille (5%).
pub const MIN_FEC_RATIO_PERMILLE: u16 = 50;

/// Highest parity overhead the adaptive policy uses, in per-mille (30%).
pub const MAX_FEC_RATIO_PERMILLE: u16 = 300;

/// Parity shards for `data_shards` at `ratio_permille` overhead.
///
/// Returns at least one parity shard for any nonempty frame (so single-shard
/// frames are duplicated) and never more than `data_shards` or
/// [`MAX_PARITY_SHARDS_PER_FRAME`].
pub const fn parity_count_for(data_shards: u16, ratio_permille: u16) -> u16 {
    if data_shards == 0 {
        return 0;
    }
    let wanted = (data_shards as u32 * ratio_permille as u32).div_ceil(1_000);
    let wanted = if wanted == 0 { 1 } else { wanted };
    let cap = if (data_shards as u32) < MAX_PARITY_SHARDS_PER_FRAME as u32 {
        data_shards as u32
    } else {
        MAX_PARITY_SHARDS_PER_FRAME as u32
    };
    (if wanted < cap { wanted } else { cap }) as u16
}

/// Adaptive overhead from a recent headset packet-loss estimate (in per-mille).
///
/// Holds a 5% floor so isolated losses on a clean link are absorbed, then
/// scales at 3x the observed loss to cover burstiness, capped at 30% so FEC
/// never crowds out the video it protects.
pub const fn ratio_for_loss(loss_permille: u16) -> u16 {
    let scaled = MIN_FEC_RATIO_PERMILLE as u32 + 3 * loss_permille as u32;
    if scaled > MAX_FEC_RATIO_PERMILLE as u32 {
        MAX_FEC_RATIO_PERMILLE
    } else {
        scaled as u16
    }
}

/// Interleaved parity group index that protects data shard `shard_index`.
pub const fn parity_group(shard_index: u16, parity_shards: u16) -> u16 {
    shard_index % parity_shards
}

/// Maximum number of data shards in any interleaved parity group (`0` iff `parity_shards == 0`).
pub const fn max_group_size(data_shards: u16, parity_shards: u16) -> u8 {
    if data_shards == 0 || parity_shards == 0 {
        return 0;
    }
    let size = data_shards.div_ceil(parity_shards);
    if size > u8::MAX as u16 {
        u8::MAX
    } else {
        size as u8
    }
}

/// XORs `src` into the prefix `dst[..src.len()]`.
///
/// Short trailing data shards behave as zero-padded to `shard_bytes`, so XORing
/// with only `src.len()` leaves the implicit zero tail unchanged.
pub fn xor_into(dst: &mut [u8], src: &[u8]) {
    let len = dst.len().min(src.len());
    for (d, s) in dst[..len].iter_mut().zip(&src[..len]) {
        *d ^= *s;
    }
}

/// Reconstructs one missing data shard inside interleaved parity `group` from
/// its parity shard and every other data shard `idx` with `idx % parity_shards == group`.
///
/// `out` must have length `>= shard_bytes`. Every shard returned by `get_shard`
/// for non-missing indices must be complete (`shard_bytes` for non-final shards;
/// short final shards are implicitly zero-padded).
#[allow(clippy::too_many_arguments)]
pub fn recover_single_missing_shard<'a, F>(
    group: u16,
    data_shards: u16,
    parity_shards: u16,
    missing_shard: u16,
    shard_bytes: usize,
    parity: &[u8],
    out: &mut [u8],
    mut get_shard: F,
) -> bool
where
    F: FnMut(u16) -> Option<&'a [u8]>,
{
    if shard_bytes == 0
        || data_shards == 0
        || parity_shards == 0
        || group >= parity_shards
        || missing_shard >= data_shards
        || parity_group(missing_shard, parity_shards) != group
        || parity.len() < shard_bytes
        || out.len() < shard_bytes
    {
        return false;
    }
    out[..shard_bytes].copy_from_slice(&parity[..shard_bytes]);
    let mut index = group;
    while index < data_shards {
        if index != missing_shard {
            let Some(shard) = get_shard(index) else {
                return false;
            };
            if shard.len() > shard_bytes {
                return false;
            }
            xor_into(&mut out[..shard_bytes], shard);
        }
        let Some(next) = index.checked_add(parity_shards) else {
            break;
        };
        index = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parity_count_is_bounded_and_nonzero() {
        assert_eq!(parity_count_for(0, 100), 0);
        assert_eq!(parity_count_for(1, 50), 1);
        assert_eq!(parity_count_for(37, 50), 2);
        assert_eq!(parity_count_for(37, 100), 4);
        assert_eq!(parity_count_for(3, 1_000), 3);
        assert_eq!(parity_count_for(5_000, 300), MAX_PARITY_SHARDS_PER_FRAME);
    }

    #[test]
    fn adaptive_ratio_has_floor_slope_and_cap() {
        assert_eq!(ratio_for_loss(0), MIN_FEC_RATIO_PERMILLE);
        assert_eq!(ratio_for_loss(20), 110);
        assert_eq!(ratio_for_loss(500), MAX_FEC_RATIO_PERMILLE);
    }

    #[test]
    fn max_group_size_matches_interleaved_distribution() {
        assert_eq!(max_group_size(0, 0), 0);
        assert_eq!(max_group_size(10, 0), 0);
        assert_eq!(max_group_size(10, 3), 4);
        assert_eq!(max_group_size(10, 5), 2);
        assert_eq!(max_group_size(3, 1), 3);
    }

    #[test]
    fn interleaved_xor_recovers_consecutive_burst_and_short_tail_shard() {
        let shard_bytes = 16;
        let data_shards = 10_u16;
        let parity_shards = 3_u16;
        let shards: Vec<Vec<u8>> = (0..data_shards)
            .map(|i| {
                let len = if i + 1 == data_shards { 5 } else { shard_bytes };
                (0..len).map(|j| ((i as usize * 31 + j * 7 + 3) & 0xff) as u8).collect()
            })
            .collect();
        let mut parities = vec![vec![0_u8; shard_bytes]; usize::from(parity_shards)];
        for (idx, shard) in shards.iter().enumerate() {
            let group = parity_group(idx as u16, parity_shards);
            xor_into(&mut parities[usize::from(group)], shard);
        }

        // Drop 3 consecutive shards (including the short final shard 9): 7, 8, 9.
        let dropped = [7_u16, 8, 9];
        for &missing in &dropped {
            let group = parity_group(missing, parity_shards);
            let mut out = vec![0_u8; shard_bytes];
            assert!(recover_single_missing_shard(
                group,
                data_shards,
                parity_shards,
                missing,
                shard_bytes,
                &parities[usize::from(group)],
                &mut out,
                |idx| (!dropped.contains(&idx)).then_some(shards[usize::from(idx)].as_slice()),
            ));
            let expected = &shards[usize::from(missing)];
            assert_eq!(&out[..expected.len()], expected.as_slice());
            assert!(out[expected.len()..].iter().all(|&b| b == 0));
        }

        // Fail closed when two shards in the same interleaved group (0 and 3) are missing.
        let mut out = vec![0_u8; shard_bytes];
        assert!(!recover_single_missing_shard(
            0,
            data_shards,
            parity_shards,
            0,
            shard_bytes,
            &parities[0],
            &mut out,
            |idx| (idx != 0 && idx != 3).then_some(shards[usize::from(idx)].as_slice()),
        ));
    }
}
