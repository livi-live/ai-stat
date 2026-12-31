//! All date and time handling. Times are read and shown in the computer's time
//! zone (which the `TZ` environment variable can override).
//!
//! A `jiff::Timestamp` is an instant (no time zone); a `jiff::Zoned` is that
//! instant seen on a wall clock somewhere. We store instants and only convert
//! to local time to print them or to read what the user typed.

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use std::sync::OnceLock;

/// The computer's time zone, looked up once.
///
/// `OnceLock` gives a lazily initialised global without `unsafe`. We return a
/// `&'static` reference: the value lives for the rest of the program, so callers
/// never need to clone it.
pub fn local() -> &'static TimeZone {
    static TZ: OnceLock<TimeZone> = OnceLock::new();
    TZ.get_or_init(|| {
        // Tests use one fixed zone, so they pass on any computer.
        if cfg!(test) {
            return TimeZone::get("America/New_York").expect("bundled zone");
        }
        // The zone database is built into the program, so this only fails when
        // the computer's own setting cannot be read.
        let zone = TimeZone::system();
        if zone.is_unknown() {
            eprintln!("ai-stat: cannot tell the local time zone; times are in UTC");
            return TimeZone::UTC;
        }
        zone
    })
}

fn zoned_format(t: Timestamp, fmt: &str) -> String {
    t.to_zoned(local().clone()).strftime(fmt).to_string()
}

/// "Tue Dec 29, 3:30 PM"
pub fn short_local(t: Timestamp) -> String {
    zoned_format(t, "%a %b %-d, %-I:%M %p")
}

/// "2026-12-29", the local calendar day.
pub fn date_text(t: Timestamp) -> String {
    zoned_format(t, "%Y-%m-%d")
}

/// "Dec 29 15:30"
pub fn list_local(t: Timestamp) -> String {
    zoned_format(t, "%b %d %H:%M")
}

/// "20261229-153000", local, for a file name.
pub fn file_stamp(t: Timestamp) -> String {
    zoned_format(t, "%Y%m%d-%H%M%S")
}

/// The local zone's name at instant `t`, which changes with daylight saving.
pub fn zone_name(t: Timestamp) -> String {
    zone_name_in(local(), t)
}

/// "Tue Dec 29, 3:30 PM EST"
pub fn short_with_zone(t: Timestamp) -> String {
    format!("{} {}", short_local(t), zone_name(t))
}

/// The abbreviation ("EST", "CEST"), or "UTC+05:45" for a zone that has none.
fn zone_name_in(zone: &TimeZone, t: Timestamp) -> String {
    let info = zone.to_offset_info(t);
    let abbreviation = info.abbreviation();
    // Zones without one are given their offset ("+0545") in the database.
    if !abbreviation.is_empty() && abbreviation.bytes().all(|b| b.is_ascii_alphabetic()) {
        return abbreviation.to_string();
    }
    let seconds = info.offset().seconds();
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.unsigned_abs() / 60;
    format!("UTC{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Same as JavaScript's `toISOString()`: UTC with milliseconds.
pub fn iso(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%S.%3fZ").to_string()
}

/// UTC to the second, "2026-12-29T23:42:00Z": the form `--agent` uses.
pub fn iso_seconds(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Parse a timestamp as written in logs and API replies. Text without a zone is
/// read as UTC. `None` for anything unreadable.
pub fn parse_iso(s: &str) -> Option<Timestamp> {
    let s = s.trim();
    s.parse::<Timestamp>().ok().or_else(|| {
        let civil: DateTime = s.parse().ok()?;
        civil.to_zoned(TimeZone::UTC).ok().map(|z| z.timestamp())
    })
}

/// Unix seconds (Codex reset times).
pub fn from_unix_secs(secs: f64) -> Option<Timestamp> {
    from_millis(secs * 1000.0)
}

/// Unix milliseconds (Grok session metadata).
pub fn from_millis(ms: f64) -> Option<Timestamp> {
    if !ms.is_finite() {
        return None;
    }
    Timestamp::from_millisecond(ms as i64).ok()
}

/// Local wall-clock time to an instant.
///
/// jiff's "compatible" rule handles daylight saving: a time skipped in spring
/// moves forward an hour, and a time repeated in autumn means the first one.
fn wall_to_instant(dt: DateTime) -> Option<Timestamp> {
    dt.to_zoned(local().clone()).ok().map(|z| z.timestamp())
}

fn midnight(date: Date) -> Option<Timestamp> {
    wall_to_instant(date.at(0, 0, 0, 0))
}

fn local_date(t: Timestamp) -> Date {
    t.to_zoned(local().clone()).date()
}

/// Local midnight of the day containing `now`.
pub fn today_start(now: Timestamp) -> Option<Timestamp> {
    midnight(local_date(now))
}

/// Midnight `days` calendar days after the local date of `t`. Counting
/// calendar days (not 24h blocks) keeps this right across DST changes.
pub fn shift_days(t: Timestamp, days: i64) -> Option<Timestamp> {
    let date = local_date(t);
    let span = jiff::Span::new().try_days(days).ok()?;
    midnight(date.checked_add(span).ok()?)
}

/// The result of reading a `--since` / `--until` value.
#[derive(Debug, PartialEq)]
pub struct When {
    pub at: Timestamp,
    /// True for a date without a time, so `--until` can mean "end of that day".
    pub date_only: bool,
}

/// Read "today", "yesterday", "3h"/"90m"/"14d"/"2w", "YYYY-MM-DD[ HH:MM[:SS]]"
/// (local time) or ISO 8601 with a zone.
pub fn parse_when(input: &str, now: Timestamp) -> Result<When, String> {
    let s = input.trim();
    let cannot = || {
        format!(
            "Cannot understand time \"{s}\". Use \"YYYY-MM-DD HH:MM\" (local time), \"YYYY-MM-DD\", or a span like 3h, 90m, 14d, 2w, or \"today\"."
        )
    };
    let at = |at: Option<Timestamp>| {
        at.map(|at| When {
            at,
            date_only: false,
        })
        .ok_or_else(cannot)
    };

    if s.eq_ignore_ascii_case("today") {
        return at(today_start(now));
    }
    if s.eq_ignore_ascii_case("yesterday") {
        return at(today_start(now).and_then(|t| shift_days(t, -1)));
    }
    if let Some(seconds) = parse_span(s) {
        let back = SignedDuration::try_from_secs_f64(seconds).map_err(|_| cannot())?;
        return at(now.checked_sub(back).ok());
    }
    if let Some(parts) = split_date_time(s) {
        let invalid = || {
            format!(
                "Invalid date or time \"{s}\". Use \"YYYY-MM-DD HH:MM\" (local time) or \"YYYY-MM-DD\"."
            )
        };
        let (y, mo, d, time) = parts;
        let (h, mi, sec) = time.unwrap_or((0, 0, 0));
        // `DateTime::new` rejects impossible values such as Feb 30 or 24:00.
        let dt = DateTime::new(y, mo, d, h, mi, sec, 0).map_err(|_| invalid())?;
        return Ok(When {
            at: wall_to_instant(dt).ok_or_else(invalid)?,
            date_only: time.is_none(),
        });
    }
    if is_iso_with_zone(s) {
        return at(s.parse::<Timestamp>().ok());
    }
    Err(cannot())
}

/// "3h" -> 10800 seconds.
fn parse_span(s: &str) -> Option<f64> {
    let unit_at = s.find(|c: char| c.is_ascii_alphabetic())?;
    let (number, unit) = s.split_at(unit_at);
    let number = number.trim_end();
    let (whole, fraction) = match number.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (number, None),
    };
    let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || !fraction.is_none_or(digits) {
        return None;
    }
    let size = match unit.to_ascii_lowercase().as_str() {
        "m" | "min" | "mins" => 60.0,
        "h" | "hr" | "hrs" => 3600.0,
        "d" | "day" | "days" => 86_400.0,
        "w" | "wk" | "wks" => 7.0 * 86_400.0,
        _ => return None,
    };
    Some(number.parse::<f64>().ok()? * size)
}

type DateParts = (i16, i8, i8, Option<(i8, i8, i8)>);

/// Split "YYYY-MM-DD[( |T)H:MM[:SS]]" into numbers without judging their ranges.
fn split_date_time(s: &str) -> Option<DateParts> {
    fn num<T: std::str::FromStr>(s: &str, min: usize, max: usize) -> Option<T> {
        let ok = (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
        ok.then(|| s.parse().ok()).flatten()
    }
    let (date, time) = match s.split_once([' ', 'T']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut d = date.split('-');
    let year = num(d.next()?, 4, 4)?;
    let month = num(d.next()?, 2, 2)?;
    let day = num(d.next()?, 2, 2)?;
    if d.next().is_some() {
        return None;
    }
    let time = match time {
        None => None,
        Some(t) => {
            let mut p = t.split(':');
            let h = num(p.next()?, 1, 2)?;
            let m = num(p.next()?, 2, 2)?;
            let sec = match p.next() {
                Some(x) => num(x, 2, 2)?,
                None => 0,
            };
            if p.next().is_some() {
                return None;
            }
            Some((h, m, sec))
        }
    };
    Some((year, month, day, time))
}

/// `YYYY-MM-DDT...` ending in `Z` or `+hh:mm` / `+hhmm`.
fn is_iso_with_zone(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 12 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return false;
    }
    if s.ends_with('Z') {
        return true;
    }
    let tail = &s[11..];
    tail.rfind(['+', '-']).is_some_and(|i| {
        let zone: String = tail[i + 1..].chars().filter(|&c| c != ':').collect();
        zone.len() == 4 && zone.bytes().all(|b| b.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn when(s: &str) -> Timestamp {
        parse_when(s, ts("2026-12-29T21:30:00Z")).unwrap().at
    }

    #[test]
    fn spans_count_back_from_now() {
        assert_eq!(when("3h"), ts("2026-12-29T18:30:00Z"));
        assert_eq!(when("90m"), ts("2026-12-29T20:00:00Z"));
        assert_eq!(when("1.5 HRS"), ts("2026-12-29T20:00:00Z"));
        assert_eq!(when("14d"), ts("2026-12-15T21:30:00Z"));
        assert_eq!(when("2w"), ts("2026-12-15T21:30:00Z"));
    }

    #[test]
    fn dates_are_local_wall_clock() {
        assert_eq!(when("2026-12-29 13:00"), ts("2026-12-29T18:00:00Z"));
        assert_eq!(when("2026-07-01 13:00"), ts("2026-07-01T17:00:00Z"));
        assert_eq!(when("2026-12-29T9:05:07"), ts("2026-12-29T14:05:07Z"));
        let day = parse_when("2026-12-29", ts("2026-12-29T21:30:00Z")).unwrap();
        assert!(day.date_only);
        assert_eq!(day.at, ts("2026-12-29T05:00:00Z"));
    }

    #[test]
    fn today_and_yesterday() {
        assert_eq!(when("today"), ts("2026-12-29T05:00:00Z"));
        assert_eq!(when("Yesterday"), ts("2026-12-28T05:00:00Z"));
    }

    #[test]
    fn zone_names_and_offsets() {
        let winter = ts("2026-01-15T12:00:00Z");
        let summer = ts("2026-07-15T12:00:00Z");
        let name = |zone: &str, t| zone_name_in(&TimeZone::get(zone).unwrap(), t);
        assert_eq!(name("America/New_York", winter), "EST");
        assert_eq!(name("America/New_York", summer), "EDT");
        assert_eq!(name("UTC", winter), "UTC");
        assert_eq!(name("America/Sao_Paulo", winter), "UTC-03:00");
        assert_eq!(name("Asia/Kathmandu", winter), "UTC+05:45");
        assert_eq!(short_with_zone(winter), "Thu Jan 15, 7:00 AM EST");
    }

    #[test]
    fn daylight_saving_edges() {
        // Spring forward (Mar 8 2026): 2:30 does not exist and means 3:30 EDT.
        assert_eq!(when("2026-03-08 02:30"), ts("2026-03-08T07:30:00Z"));
        // Fall back (Nov 1 2026): 1:30 happens twice; take the first (EDT).
        assert_eq!(when("2026-11-01 01:30"), ts("2026-11-01T05:30:00Z"));
        // The day of the change is 25 hours long.
        let start = when("2026-11-01");
        let next = shift_days(start, 1).unwrap();
        assert_eq!(next.duration_since(start).as_hours(), 25);
        let start = when("2026-03-08");
        let next = shift_days(start, 1).unwrap();
        assert_eq!(next.duration_since(start).as_hours(), 23);
    }

    #[test]
    fn iso_with_zone() {
        assert_eq!(when("2026-12-29T13:00:00Z"), ts("2026-12-29T13:00:00Z"));
        assert_eq!(when("2026-12-29T13:00-05:00"), ts("2026-12-29T18:00:00Z"));
        assert_eq!(when("2026-12-29T13:00+0200"), ts("2026-12-29T11:00:00Z"));
    }

    #[test]
    fn bad_values_are_errors() {
        let now = ts("2026-12-29T21:30:00Z");
        for s in [
            "2026-02-30",
            "2026-13-01",
            "2026-12-29 24:00",
            "2026-12-29 10:60",
        ] {
            assert!(
                parse_when(s, now).unwrap_err().starts_with("Invalid date"),
                "{s}"
            );
        }
        for s in [
            "soon",
            "3y",
            "h",
            "-3h",
            "12/29/2026",
            "",
            "999999999999999w",
        ] {
            assert!(
                parse_when(s, now)
                    .unwrap_err()
                    .starts_with("Cannot understand"),
                "{s}"
            );
        }
    }

    #[test]
    fn formats() {
        let t = ts("2026-12-29T21:05:00Z");
        assert_eq!(short_local(t), "Tue Dec 29, 4:05 PM");
        assert_eq!(list_local(t), "Dec 29 16:05");
        assert_eq!(iso(t), "2026-12-29T21:05:00.000Z");
    }

    #[test]
    fn reads_log_timestamps() {
        assert_eq!(
            parse_iso("2026-12-29T21:05:00.5Z"),
            Some(ts("2026-12-29T21:05:00.5Z"))
        );
        assert_eq!(
            parse_iso("2026-12-29T21:05:00"),
            Some(ts("2026-12-29T21:05:00Z"))
        );
        assert_eq!(parse_iso("junk"), None);
        assert_eq!(from_unix_secs(0.0), Some(Timestamp::UNIX_EPOCH));
    }
}
