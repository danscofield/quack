//! Conversion of the UEFI RTC reading to Unix time.

/// Value of `EFI_TIME.TimeZone` meaning "unspecified, treat as local".
pub const UNSPECIFIED_TIMEZONE: i16 = 0x7ff;

/// Days from 1970-01-01 to the given proleptic Gregorian date.
const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Converts an RTC reading to seconds since the Unix epoch.
///
/// `tz_minutes` follows UEFI: UTC = local + `tz_minutes`. `None` or
/// [`UNSPECIFIED_TIMEZONE`] means the RTC is taken as UTC. Returns `None` for
/// out-of-range fields or a result before 1970.
#[must_use]
pub fn unix_time(
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    tz_minutes: Option<i16>,
) -> Option<u64> {
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(i64::from(year), i64::from(month), i64::from(day));
    let tz = match tz_minutes {
        Some(tz) if tz != UNSPECIFIED_TIMEZONE && (-1440..=1440).contains(&tz) => i64::from(tz),
        _ => 0,
    };
    let secs = days * 86_400
        + i64::from(hour) * 3600
        + i64::from(minute) * 60
        + i64::from(second)
        + tz * 60;
    u64::try_from(secs).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_and_known_dates() {
        assert_eq!(unix_time(1970, 1, 1, 0, 0, 0, None), Some(0));
        assert_eq!(unix_time(2000, 2, 29, 12, 0, 0, None), Some(951_825_600));
        assert_eq!(
            unix_time(2024, 1, 1, 0, 0, 0, Some(UNSPECIFIED_TIMEZONE)),
            Some(1_704_067_200)
        );
    }

    #[test]
    fn applies_timezone_and_rejects_bad_fields() {
        // 01:00 local with tz = +60 (west of UTC) is 02:00 UTC.
        assert_eq!(unix_time(1970, 1, 1, 1, 0, 0, Some(60)), Some(7200));
        assert_eq!(unix_time(2024, 13, 1, 0, 0, 0, None), None);
        assert_eq!(unix_time(1969, 12, 31, 23, 59, 59, None), None);
    }
}
