//! Boot banner: image version and time elapsed since reset.

use core::fmt;

/// Converts counter ticks at `freq_hz` to microseconds. Returns 0 for `freq_hz == 0`.
#[must_use]
pub fn ticks_to_micros(ticks: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    let us = u128::from(ticks) * 1_000_000 / u128::from(freq_hz);
    u64::try_from(us).unwrap_or(u64::MAX)
}

/// Writes `quack <version> booted in <s>.<mmm> s since reset`.
///
/// # Errors
/// Propagates errors from `w`.
pub fn write_banner(w: &mut dyn fmt::Write, version: &str, elapsed_us: u64) -> fmt::Result {
    let ms = elapsed_us / 1000;
    writeln!(w, "quack {version} booted, {}.{:03} s since reset", ms / 1000, ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_ticks() {
        assert_eq!(ticks_to_micros(1_000_000_000, 1_000_000_000), 1_000_000);
        assert_eq!(ticks_to_micros(5, 0), 0);
        assert_eq!(ticks_to_micros(u64::MAX, 1), u64::MAX);
    }

    #[test]
    fn banner_has_version_and_time() {
        let mut s = String::new();
        write_banner(&mut s, "0.1.0", 1_234_567).unwrap();
        assert_eq!(s, "quack 0.1.0 booted, 1.234 s since reset\n");
    }
}
