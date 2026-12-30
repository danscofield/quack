//! Architectural timer unit conversions (pure, host-tested). Register access
//! is in [`crate::platform`].
/// Converts microseconds to counter ticks at `freq_hz`, saturating.
#[must_use]
pub fn micros_to_ticks(us: u64, freq_hz: u64) -> u64 {
    u64::try_from(u128::from(us) * u128::from(freq_hz) / 1_000_000).unwrap_or(u64::MAX)
}
/// Converts counter ticks at `freq_hz` to nanoseconds without overflow
/// (128-bit intermediate), saturating at `u64::MAX`. Returns 0 for `freq_hz == 0`.
///
/// Non-decreasing tick values give non-decreasing results. Any counter value
/// up to 100 years of ticks at any realistic frequency converts exactly.
#[must_use]
pub fn ticks_to_nanos(ticks: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    u64::try_from(u128::from(ticks) * 1_000_000_000 / u128::from(freq_hz)).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nanos_are_monotonic_and_do_not_overflow() {
        let freq = 1_000_000_000u64;
        let hundred_years = 100 * 365 * 24 * 3600 * freq;
        let mut prev = 0;
        for t in [0, 1, 999, 1_000_000, u64::from(u32::MAX), hundred_years / 2, hundred_years] {
            let n = ticks_to_nanos(t, freq);
            assert!(n >= prev);
            prev = n;
        }
        assert_eq!(ticks_to_nanos(hundred_years, freq), hundred_years);
        assert_eq!(ticks_to_nanos(24_000_000, 24_000_000), 1_000_000_000);
        assert_eq!(ticks_to_nanos(u64::MAX, 1), u64::MAX);
        assert_eq!(ticks_to_nanos(5, 0), 0);
    }
    #[test]
    fn converts_and_saturates() {
        assert_eq!(micros_to_ticks(5_000_000, 1_000_000_000), 5_000_000_000);
        assert_eq!(micros_to_ticks(1, 24_000_000), 24);
        assert_eq!(micros_to_ticks(u64::MAX, u64::MAX), u64::MAX);
    }
}
