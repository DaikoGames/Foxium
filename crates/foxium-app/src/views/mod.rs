//! Windows that belong to the browser but are not the browser window.
//!
//! Every view here talks to the stores in [`crate::store`] and to the browser
//! through a small `Actions` struct, so no view reaches into [`crate::window`].

pub mod bookmarks;
pub mod downloads;
pub mod extensions;
pub mod history;
pub mod newtab;
pub mod settings;

/// Formats a Unix time as `YYYY-MM-DD HH:MM` in UTC.
///
/// UTC keeps it independent of the time zone database; the label says so where
/// the time is shown.
pub fn format_time(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let seconds = unix % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        seconds / 3600,
        (seconds % 3600) / 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a civil date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (
        if month <= 2 { year + 1 } else { year },
        month,
        day,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_epoch_is_a_date() {
        assert_eq!(format_time(0), "1970-01-01 00:00");
        assert_eq!(format_time(1), "1970-01-01 00:00");
        assert_eq!(format_time(3_600), "1970-01-01 01:00");
    }

    #[test]
    fn known_dates_are_right() {
        // 2026-12-11 06:00:00 UTC
        assert_eq!(format_time(1_796_968_800), "2026-12-11 06:00");
        // 2000-02-29 12:34:00 UTC (a leap day)
        assert_eq!(format_time(951_827_640), "2000-02-29 12:34");
    }
}
