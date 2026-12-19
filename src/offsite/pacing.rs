//! Staggered scheduling delays and transfer-rate pacing budgets for offsite sync.

use std::time::{Duration, Instant};

const BYTES_PER_KIB: u128 = 1024;
const NANOS_PER_SEC: u128 = 1_000_000_000;

/// Remaining wait before a single worker may start its next job.
///
/// Returns [`Duration::ZERO`] when no prior job has finished, when `gap_secs`
/// is zero, or when at least `gap_secs` have elapsed since `last_finished`.
/// If `now` precedes `last_finished`, elapsed time saturates to zero and the
/// full gap is returned.
pub(super) fn delay(last_finished: Option<Instant>, now: Instant, gap_secs: u32) -> Duration {
    let Some(finished) = last_finished else {
        return Duration::ZERO;
    };
    let gap = Duration::from_secs(u64::from(gap_secs));
    let elapsed = now.saturating_duration_since(finished);
    gap.saturating_sub(elapsed)
}

/// Minimum elapsed time to feed `bytes` without exceeding `kib_per_second`.
///
/// A `kib_per_second` of `0` disables pacing and returns [`Duration::ZERO`].
/// Fractional nanoseconds round up so callers waiting for the returned
/// duration never exceed the configured cap.
pub(super) fn budget(bytes: u64, kib_per_second: u32) -> Duration {
    if bytes == 0 || kib_per_second == 0 {
        return Duration::ZERO;
    }

    let bytes_per_sec = u128::from(kib_per_second) * BYTES_PER_KIB;
    let total_nanos = (u128::from(bytes) * NANOS_PER_SEC).div_ceil(bytes_per_sec);
    let secs = total_nanos / NANOS_PER_SEC;
    let nanos = (total_nanos % NANOS_PER_SEC) as u32;

    let Ok(secs) = u64::try_from(secs) else {
        return Duration::MAX;
    };
    Duration::new(secs, nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_without_previous_finish_is_zero() {
        let now = Instant::now();
        assert_eq!(delay(None, now, 0), Duration::ZERO);
        assert_eq!(delay(None, now, 60), Duration::ZERO);
        assert_eq!(delay(None, now, u32::MAX), Duration::ZERO);
    }

    #[test]
    fn delay_with_zero_gap_is_zero() {
        let base = Instant::now();
        assert_eq!(delay(Some(base), base, 0), Duration::ZERO);
        assert_eq!(delay(Some(base), base + Duration::from_secs(5), 0), Duration::ZERO);
        assert_eq!(delay(Some(base + Duration::from_secs(5)), base, 0), Duration::ZERO);
    }

    #[test]
    fn delay_returns_remaining_gap_including_subsecond() {
        let finished = Instant::now();
        assert_eq!(delay(Some(finished), finished, 30), Duration::from_secs(30));
        assert_eq!(
            delay(Some(finished), finished + Duration::from_secs(10), 30),
            Duration::from_secs(20)
        );
        assert_eq!(
            delay(Some(finished), finished + Duration::new(10, 250_000_000), 30),
            Duration::new(19, 750_000_000)
        );
    }

    #[test]
    fn delay_at_or_past_gap_is_zero() {
        let finished = Instant::now();
        assert_eq!(delay(Some(finished), finished + Duration::from_secs(30), 30), Duration::ZERO);
        assert_eq!(delay(Some(finished), finished + Duration::from_secs(45), 30), Duration::ZERO);
    }

    #[test]
    fn delay_when_now_precedes_last_finished_returns_full_gap() {
        let now = Instant::now();
        let finished = now + Duration::from_secs(5);
        assert_eq!(delay(Some(finished), now, 30), Duration::from_secs(30));
    }

    #[test]
    fn delay_large_gap_does_not_overflow() {
        let finished = Instant::now();
        assert_eq!(delay(Some(finished), finished, u32::MAX), Duration::from_secs(u64::from(u32::MAX)));
        assert_eq!(
            delay(Some(finished), finished + Duration::from_secs(10), u32::MAX),
            Duration::from_secs(u64::from(u32::MAX) - 10)
        );
    }

    #[test]
    fn budget_zero_bytes_or_disabled_cap_is_zero() {
        assert_eq!(budget(0, 0), Duration::ZERO);
        assert_eq!(budget(0, 1024), Duration::ZERO);
        assert_eq!(budget(1024, 0), Duration::ZERO);
        assert_eq!(budget(u64::MAX, 0), Duration::ZERO);
    }

    #[test]
    fn budget_exact_durations() {
        assert_eq!(budget(1024, 1), Duration::from_secs(1));
        assert_eq!(budget(512, 1), Duration::from_millis(500));
        assert_eq!(budget(128, 1), Duration::from_millis(125));
        assert_eq!(budget(1024 * 3, 3), Duration::from_secs(1));
        assert_eq!(budget(1024, 1000), Duration::from_millis(1));
        assert_eq!(budget(16, 1000), Duration::from_nanos(15_625));
    }

    #[test]
    fn budget_rounds_up_fractional_nanoseconds() {
        assert_eq!(budget(1, 1), Duration::from_nanos(976_563));
        assert_eq!(budget(1, 1000), Duration::from_nanos(977));
        assert_eq!(budget(1, u32::MAX), Duration::from_nanos(1));
        // 1 byte short of 1 s at 1_000_000 KiB/s (1_024_000_000 B/s) rounds up to 1.0 s.
        assert_eq!(budget(1_023_999_999, 1_000_000), Duration::from_secs(1));
    }

    #[test]
    fn budget_extreme_values_are_overflow_safe() {
        // Total nanoseconds exceed u64::MAX (~1.80e25 ns > 1.84e19).
        assert_eq!(budget(u64::MAX, 1), Duration::new(18_014_398_509_481_983, 999_023_438));
        // (2^64 - 1) / ((2^32 - 1) * 1024) = (2^32 + 1) / 1024 = 4_194_304 s + 1/1024 s.
        assert_eq!(budget(u64::MAX, u32::MAX), Duration::new(4_194_304, 976_563));
    }

    #[test]
    fn budget_matches_exact_nanosecond_ceiling_invariant() {
        let cases = [
            (1, 1),
            (7, 3),
            (1023, 1),
            (1025, 1),
            (65_536, 512),
            (1_000_000, 777),
            (1_023_999_999, 1_000_000),
            (u64::MAX, 1),
            (u64::MAX, 1_000_000),
            (u64::MAX, u32::MAX),
            (1, u32::MAX),
        ];

        for (bytes, kib_per_second) in cases {
            let d = budget(bytes, kib_per_second);
            let rate_bps = u128::from(kib_per_second) * BYTES_PER_KIB;
            let target = u128::from(bytes) * NANOS_PER_SEC;
            let nanos = d.as_nanos();

            assert!(nanos > 0, "bytes={bytes} rate={kib_per_second}");
            assert!(nanos * rate_bps >= target, "under-budgeted for bytes={bytes} rate={kib_per_second}");
            assert!(
                (nanos - 1) * rate_bps < target,
                "over-budgeted by >=1ns for bytes={bytes} rate={kib_per_second}"
            );
        }
    }
}
