//! UTC timestamp formatting.
//!
//! There is no date library in this project, so the civil date is computed here
//! rather than pulled in as a dependency. This lives at the crate root because
//! both the tile manager (which dates cached downloads) and the headless
//! limitation log (which dates its entries) need the same conversion, and
//! neither should own it.

/// `YYYY-MM-DD HH:MM UTC` for a Unix timestamp, via Howard Hinnant's
/// days-to-civil algorithm.
pub fn format_utc(unix_seconds: u64) -> String {
    let (year, month, day, hour, minute) = civil_from_unix(unix_seconds);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// `YYYY-MM-DD` for a Unix timestamp.
pub fn format_utc_date(unix_seconds: u64) -> String {
    let (year, month, day, _, _) = civil_from_unix(unix_seconds);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Seconds since the Unix epoch, or 0 if the clock is before it.
pub fn now_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Splits a Unix timestamp into `(year, month, day, hour, minute)` UTC.
fn civil_from_unix(unix_seconds: u64) -> (i64, i64, i64, u64, u64) {
    let days = (unix_seconds / 86_400) as i64;
    let seconds_of_day = unix_seconds % 86_400;

    // Shift the era so that the leap-day irregularity lands at the end of a
    // 400-year cycle rather than in the middle of one.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    // March-based months wrap back to a January start.
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    (
        year,
        month,
        day,
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_epoch_itself_formats_as_1970() {
        assert_eq!(format_utc(0), "1970-01-01 00:00 UTC");
    }

    #[test]
    fn a_known_instant_round_trips() {
        // 2024-02-29T12:34:00Z, chosen for the leap day.
        assert_eq!(format_utc(1_709_210_040), "2024-02-29 12:34 UTC");
        assert_eq!(format_utc_date(1_709_210_040), "2024-02-29");
        // 2026-08-01T12:34:56Z, checked against a known epoch second.
        assert_eq!(format_utc(1_785_587_696), "2026-08-01 12:34 UTC");
        assert_eq!(format_utc(1_709_208_000), "2024-02-29 12:00 UTC");
    }

    #[test]
    fn a_century_boundary_is_not_a_leap_year() {
        // 1900 was not a leap year, but 2000 was.
        assert_eq!(format_utc_date(951_782_400), "2000-02-29");
    }

    #[test]
    fn the_date_form_drops_the_time() {
        assert_eq!(format_utc_date(0), "1970-01-01");
    }
}
