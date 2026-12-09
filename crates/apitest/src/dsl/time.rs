//! Dates and times for test data ("events from today", "a slot tomorrow"),
//! as text in UTC: `2026-12-08` and `2026-12-08T14:30:00Z`.
//!
//! The runner's clock, not the service's: when a test needs the server's
//! notion of now, read the `Date` header of a response.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};

/// Seconds in a day.
const DAY: i64 = 86_400;

/// The seconds in one of the units [`date_add`] is asked for by name in the
/// script frontends: `days`, `hours`, `minutes`, `seconds`. Only the Rhai
/// frontend asks by name.
#[cfg(feature = "rhai")]
pub(crate) fn unit_seconds(unit: &str) -> Option<i64> {
    match unit {
        "days" => Some(DAY),
        "hours" => Some(3600),
        "minutes" => Some(60),
        "seconds" => Some(1),
        _ => None,
    }
}

/// The current time in UTC, to the second: `2026-12-08T14:30:00Z`.
#[must_use]
pub fn now() -> String {
    date_time(unix_now())
}

/// The current date in UTC: `2026-12-08`.
#[must_use]
pub fn today() -> String {
    date(unix_now().div_euclid(DAY))
}

/// `when` moved by `seconds` (negative moves back).
///
/// `when` is a date (`2026-12-08`) or a UTC time (`2026-12-08T14:30:00Z`).
/// A date moved by whole days stays a date; everything else comes back as a
/// time, so a time never loses its hour and a date moved by two hours gains
/// one.
///
/// # Errors
///
/// Fails if `when` is neither form, names a day or time that does not exist,
/// or the result leaves the years 0000 to 9999, which the two forms cannot
/// write.
pub fn date_add(when: &str, seconds: i64) -> Result<String> {
    let (at, is_date) = parse(when).with_context(|| {
        format!("'{when}' is not a date (2026-12-08) or a UTC time (2026-12-08T14:30:00Z)")
    })?;
    let moved = at
        .checked_add(seconds)
        .filter(|m| (FIRST_DAY * DAY..(LAST_DAY + 1) * DAY).contains(m))
        .with_context(|| format!("'{when}' moved by {seconds} s leaves the years 0000 to 9999"))?;
    if is_date && seconds % DAY == 0 {
        Ok(date(moved.div_euclid(DAY)))
    } else {
        Ok(date_time(moved))
    }
}

/// Day number of 0000-01-01, the first day the text forms can write.
const FIRST_DAY: i64 = -719_528;

/// Day number of 9999-12-31, the last day the text forms can write.
const LAST_DAY: i64 = 2_932_896;

/// Seconds since the Unix epoch.
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `at` (Unix seconds) as `YYYY-MM-DDTHH:MM:SSZ`.
fn date_time(at: i64) -> String {
    let second = at.rem_euclid(DAY);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        date(at.div_euclid(DAY)),
        second / 3600,
        second / 60 % 60,
        second % 60
    )
}

/// Day number `days` (days since 1970-01-01) as `YYYY-MM-DD`.
///
/// The proleptic Gregorian calendar, by the usual era arithmetic: 400 years
/// are 146 097 days, and a year that starts in March has its leap day last.
fn date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}")
}

/// The day number of a calendar date; the inverse of [`date`].
fn day_number(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let year_of_era = y.rem_euclid(400);
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era - 719_468
}

/// Unix seconds of a date or UTC time, and whether it was a date.
fn parse(when: &str) -> Result<(i64, bool)> {
    let (day, time) = match when.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (when, None),
    };
    let [year, month, dom] = numbers::<3>(day, '-', [4, 2, 2])?;
    let days = day_number(year, month, dom);
    // Round trip: rejects month 13, 30 February and the like.
    if date(days) != day {
        bail!("no such day");
    }

    let Some(time) = time else {
        return Ok((days * DAY, true));
    };
    let time = time.strip_suffix('Z').context("the time must end in Z")?;
    let [hour, minute, second] = numbers::<3>(time, ':', [2, 2, 2])?;
    if hour > 23 || minute > 59 || second > 59 {
        bail!("no such time");
    }

    Ok((days * DAY + hour * 3600 + minute * 60 + second, false))
}

/// The `N` numbers of `text` between `separator`s, each with exactly as many
/// digits as `widths` says.
fn numbers<const N: usize>(text: &str, separator: char, widths: [usize; N]) -> Result<[i64; N]> {
    let parts: Vec<&str> = text.split(separator).collect();
    if parts.len() != N {
        bail!("expected {N} parts in '{text}'");
    }

    let mut out = [0; N];
    for (i, part) in parts.iter().enumerate() {
        if part.len() != widths[i] || !part.bytes().all(|b| b.is_ascii_digit()) {
            bail!("'{part}' is not a {}-digit number", widths[i]);
        }

        out[i] = part.parse()?;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_numbers_and_dates_agree() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(-1), "1969-12-31");
        assert_eq!(date(19_782), "2024-02-29");
        assert_eq!(date_time(1_709_210_096), "2024-02-29T12:34:56Z");
        assert_eq!(date(FIRST_DAY), "0000-01-01");
        assert_eq!(date(LAST_DAY), "9999-12-31");
        // Every day the forms can write survives the round trip.
        for days in FIRST_DAY..=LAST_DAY {
            let text = date(days);
            let [y, m, d] = numbers::<3>(&text, '-', [4, 2, 2]).unwrap();
            assert_eq!(day_number(y, m, d), days, "{text}");
        }
    }

    #[test]
    fn dates_move_by_days_and_times_by_seconds() {
        assert_eq!(date_add("2024-02-28", DAY).unwrap(), "2024-02-29");
        assert_eq!(date_add("2025-02-28", DAY).unwrap(), "2025-03-01");
        assert_eq!(date_add("2026-01-01", -DAY).unwrap(), "2025-12-31");
        // A date moved by part of a day becomes a time.
        assert_eq!(
            date_add("2026-12-31", 2 * 3600).unwrap(),
            "2026-12-31T02:00:00Z"
        );
        assert_eq!(
            date_add("2026-12-31T23:30:00Z", 3600).unwrap(),
            "2027-01-01T00:30:00Z"
        );
        // A time keeps its hour when moved by whole days.
        assert_eq!(
            date_add("2026-12-08T14:30:00Z", DAY).unwrap(),
            "2026-12-09T14:30:00Z"
        );
    }

    #[test]
    fn results_stay_within_the_years_the_forms_can_write() {
        assert_eq!(date_add("0000-01-02", -DAY).unwrap(), "0000-01-01");
        assert_eq!(date_add("9999-12-30", DAY).unwrap(), "9999-12-31");
        for (when, by) in [
            ("0000-01-01", -DAY),
            ("0000-01-01T00:00:00Z", -1),
            ("9999-12-31", DAY),
            ("9999-12-31T23:59:59Z", 1),
            ("2026-01-01", i64::MAX),
        ] {
            let e = date_add(when, by).unwrap_err().to_string();
            assert!(e.contains("leaves the years"), "{when}: {e}");
        }
    }

    #[test]
    fn text_that_is_no_date_is_refused() {
        for bad in [
            "",
            "tomorrow",
            "2026-13-01",
            "2026-02-30",
            "2026-2-3",
            "2026-12-08T25:00:00Z",
            "2026-12-08T10:00:00",
            "2026-12-08T10:00:00+01:00",
        ] {
            assert!(date_add(bad, 0).is_err(), "{bad}");
        }
    }

    #[test]
    fn now_and_today_are_the_same_day() {
        // Midnight may fall between the calls, so the time is of the day
        // read before it or of the day read after it.
        let (before, n, after) = (today(), now(), today());
        assert!(n.starts_with(&before) || n.starts_with(&after), "{n}");
        assert_eq!(date_add(&n, 0).unwrap(), n);
    }
}
