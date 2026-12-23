//! Every time string agent-meter stores (SQLite rows, meta JSON) or parses
//! back from storage, plus the local-date and display helpers. The stored
//! formats are a contract with existing databases: change them only together
//! with the characterization tests below.

use anyhow::{Context, Result};
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};

// ---- stored strings -------------------------------------------------------

/// "YYYY-MM-DDTHH:MM:SS" in UTC, and the nanoseconds left over. Written out
/// field by field so that a stored format never depends on a library default.
fn utc_parts(t: Timestamp) -> (String, i32) {
    let dt = TimeZone::UTC.to_datetime(t);
    let text = format!(
        "{}T{:02}:{:02}:{:02}",
        day_key(dt.date()),
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    (text, dt.subsec_nanosecond())
}

/// RFC 3339 UTC with exactly milliseconds (truncated): snapshot rows and check
/// times.
pub fn millis(t: Timestamp) -> String {
    let (text, nanos) = utc_parts(t);
    format!("{text}.{:03}Z", nanos / 1_000_000)
}

/// RFC 3339 UTC without a fraction (truncated): collect times, job and repo
/// rows, one-time alert keys.
pub fn secs(t: Timestamp) -> String {
    format!("{}Z", utc_parts(t).0)
}

/// A stored (or other RFC 3339) time.
pub fn parse_stored(s: &str) -> Option<Timestamp> {
    s.parse().ok()
}

/// "YYYY-MM-DD", the key of per-day rows and date range queries.
pub fn day_key(day: Date) -> String {
    format!("{:04}-{:02}-{:02}", day.year(), day.month(), day.day())
}

pub fn parse_day(s: &str) -> Option<Date> {
    Date::strptime("%Y-%m-%d", s).ok()
}

/// Seconds since the Unix epoch, as used in an alert dedup key.
pub fn epoch_secs(t: Timestamp) -> i64 {
    t.as_second()
}

/// An Antigravity database time: "2026-11-25 05:26:00.4581433+00:00" (also
/// with `T`, or without an offset, which is read as UTC).
pub fn parse_antigravity(s: &str) -> Option<Timestamp> {
    let s = s.trim().replacen(' ', "T", 1);
    if let Some(t) = parse_stored(&s) {
        return Some(t);
    }
    let civil = DateTime::strptime("%Y-%m-%dT%H:%M:%S%.f", &s).ok()?;
    TimeZone::UTC.to_timestamp(civil).ok()
}

/// Serde for a time inside meta JSON: RFC 3339 UTC with 0, 3, 6 or 9
/// fraction digits, as many as the value needs.
pub mod stored {
    use jiff::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn text(t: &Timestamp) -> String {
        let (text, nanos) = super::utc_parts(*t);
        match nanos {
            0 => format!("{text}Z"),
            n if n % 1_000_000 == 0 => format!("{text}.{:03}Z", n / 1_000_000),
            n if n % 1_000 == 0 => format!("{text}.{:06}Z", n / 1_000),
            n => format!("{text}.{n:09}Z"),
        }
    }

    pub fn serialize<S: Serializer>(t: &Timestamp, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&text(t))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Timestamp, D::Error> {
        Timestamp::deserialize(d)
    }
}

/// [`stored`] for a list of times.
pub mod stored_list {
    use jiff::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(list: &[Timestamp], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(list.iter().map(super::stored::text))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Timestamp>, D::Error> {
        Vec::deserialize(d)
    }
}

/// Serde for a day inside meta JSON: [`day_key`].
pub mod stored_day {
    use jiff::civil::Date;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(day: &Date, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::day_key(*day))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Date, D::Error> {
        Date::deserialize(d)
    }
}

// ---- dates ------------------------------------------------------------------

/// The system time zone. If Windows (or `TZ`) gives none jiff can use, fall back to
/// UTC with a visible warning instead of failing: GitHub figures and alerts do not
/// need local time, and a wrong-but-labelled zone beats no status or alerts at all.
pub fn system_zone() -> Result<TimeZone> {
    Ok(zone_or_utc(
        TimeZone::try_system().context("cannot determine the local time zone"),
        |msg| eprintln!("agent-meter: warning: {msg}"),
    ))
}

fn zone_or_utc(found: Result<TimeZone>, warn: impl FnOnce(String)) -> TimeZone {
    match found {
        Ok(tz) => tz,
        Err(e) => {
            warn(format!("{e:#}; times and local days are shown in UTC"));
            TimeZone::UTC
        }
    }
}

/// The calendar day of `t` in `tz`.
pub fn local_date(t: Timestamp, tz: &TimeZone) -> Date {
    tz.to_datetime(t).date()
}

/// The calendar day of `t` in UTC.
pub fn utc_date(t: Timestamp) -> Date {
    local_date(t, &TimeZone::UTC)
}

/// `day` moved by `days`; `None` outside the supported years.
pub fn add_days(day: Date, days: i64) -> Option<Date> {
    let span = Span::new().try_days(days).ok()?;
    day.checked_add(span).ok()
}

/// [`add_days`], stopping at the first or last supported day.
pub fn shift_days(day: Date, days: i64) -> Date {
    add_days(day, days).unwrap_or(if days < 0 { Date::MIN } else { Date::MAX })
}

/// Calendar days from `from` to `to` (negative when `to` is earlier).
pub fn days_between(from: Date, to: Date) -> i64 {
    to.duration_since(from).as_hours() / 24
}

// ---- display ----------------------------------------------------------------

fn show(t: Timestamp, tz: &TimeZone, pattern: &str) -> String {
    tz.to_datetime(t).strftime(pattern).to_string()
}

/// "15:08"
pub fn clock(t: Timestamp, tz: &TimeZone) -> String {
    show(t, tz, "%H:%M")
}

/// "Thu 15:08"
pub fn weekday_clock(t: Timestamp, tz: &TimeZone) -> String {
    show(t, tz, "%a %H:%M")
}

/// "Dec 4 15:08"
pub fn month_day_clock(t: Timestamp, tz: &TimeZone) -> String {
    show(t, tz, "%b %-d %H:%M")
}

/// "Dec 4"
pub fn month_day(t: Timestamp, tz: &TimeZone) -> String {
    show(t, tz, "%b %-d")
}

/// "2026-12-04 15:08"
pub fn date_clock(t: Timestamp, tz: &TimeZone) -> String {
    show(t, tz, "%Y-%m-%d %H:%M")
}

/// "2026-12-04 15:08:09" in UTC.
pub fn utc_date_time(t: Timestamp) -> String {
    show(t, &TimeZone::UTC, "%Y-%m-%d %H:%M:%S")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_zone_falls_back_to_utc_with_a_warning() {
        let mut warned = String::new();
        let tz = zone_or_utc(Err(anyhow::anyhow!("no zone")), |m| warned = m);
        assert_eq!(tz, TimeZone::UTC);
        assert!(
            warned.contains("no zone") && warned.contains("UTC"),
            "{warned}"
        );

        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        let mut called = false;
        assert_eq!(zone_or_utc(Ok(berlin.clone()), |_| called = true), berlin);
        assert!(!called);
    }
    use crate::alert::AlertState;
    use crate::claude::Disabled;
    use crate::codex::Latest;
    use crate::codex_rpc::Credits;
    use crate::forecast::Level;
    use jiff::tz::offset;

    /// 2026-12-20T01:02:03 UTC plus `nanos`.
    fn at(nanos: i32) -> Timestamp {
        Timestamp::new(1_797_728_523, nanos).unwrap()
    }

    #[test]
    fn millis_has_three_truncated_digits() {
        assert_eq!(millis(at(0)), "2026-12-20T01:02:03.000Z");
        assert_eq!(millis(at(120_000_000)), "2026-12-20T01:02:03.120Z");
        assert_eq!(millis(at(999_999_999)), "2026-12-20T01:02:03.999Z");
    }

    #[test]
    fn secs_drops_the_fraction() {
        assert_eq!(secs(at(0)), "2026-12-20T01:02:03Z");
        assert_eq!(secs(at(999_999_999)), "2026-12-20T01:02:03Z");
    }

    #[test]
    fn day_keys() {
        let day = parse_day("2026-12-05").unwrap();
        assert_eq!(day_key(day), "2026-12-05");
        assert_eq!(day_key(utc_date(at(0))), "2026-12-20");
        assert_eq!(parse_day("nonsense"), None);
    }

    #[test]
    fn stored_times_parse_back() {
        for s in [
            "2026-12-20T01:02:03Z",
            "2026-12-20T01:02:03.000Z",
            "2026-12-20T01:02:03+00:00",
        ] {
            assert_eq!(parse_stored(s), Some(at(0)), "{s}");
        }
        assert_eq!(parse_stored("nonsense"), None);
        assert_eq!(epoch_secs(at(999_999_999)), 1_797_728_523);
    }

    #[test]
    fn antigravity_times() {
        let utc = "2026-12-20T01:02:03.000Z";
        for s in [
            "2026-12-20 01:02:03+00:00",
            "2026-12-20T01:02:03",
            " 2026-12-20 04:02:03+03:00 ",
        ] {
            assert_eq!(millis(parse_antigravity(s).unwrap()), utc, "{s}");
        }
        assert_eq!(
            millis(parse_antigravity("2026-12-20 01:02:03.4581433").unwrap()),
            "2026-12-20T01:02:03.458Z"
        );
        assert_eq!(parse_antigravity("2026-12-20"), None);
    }

    #[test]
    fn local_date_and_display_at_a_fixed_offset() {
        let tz = TimeZone::fixed(offset(5));
        // 2026-12-04T21:08:09Z is already the 5th at +05:00.
        let t = parse_stored("2026-12-04T21:08:09Z").unwrap();
        assert_eq!(day_key(local_date(t, &tz)), "2026-12-05");
        assert_eq!(day_key(utc_date(t)), "2026-12-04");
        assert_eq!(clock(t, &tz), "02:08");
        assert_eq!(weekday_clock(t, &tz), "Sat 02:08");
        assert_eq!(month_day_clock(t, &tz), "Dec 5 02:08");
        assert_eq!(month_day(t, &tz), "Dec 5");
        assert_eq!(date_clock(t, &tz), "2026-12-05 02:08");
        assert_eq!(utc_date_time(t), "2026-12-04 21:08:09");
    }

    #[test]
    fn local_date_and_display_across_a_dst_change() {
        // Europe/Berlin changes from +01:00 to +02:00 at 2027-03-28T01:00Z.
        let tz = TimeZone::get("Europe/Berlin").unwrap();
        let t = |s: &str| parse_stored(s).unwrap();
        assert_eq!(clock(t("2027-03-28T00:59:00Z"), &tz), "01:59");
        assert_eq!(clock(t("2027-03-28T01:00:00Z"), &tz), "03:00");
        // 22:30Z is still the 27th before the change and the 29th after it.
        assert_eq!(
            day_key(local_date(t("2027-03-27T22:30:00Z"), &tz)),
            "2027-03-27"
        );
        assert_eq!(
            day_key(local_date(t("2027-03-28T22:30:00Z"), &tz)),
            "2027-03-29"
        );
    }

    /// Meta JSON as existing databases hold it: written and read unchanged.
    fn pinned<T>(value: T, json: &str)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        assert_eq!(serde_json::to_string(&value).unwrap(), json);
        assert_eq!(serde_json::from_str::<T>(json).unwrap(), value);
    }

    #[test]
    fn meta_json_is_unchanged() {
        pinned(
            AlertState {
                cycle_start: parse_day("2026-12-01").unwrap(),
                cycle_at: None,
                level: Level::Warning,
                notified_at: at(0),
            },
            r#"{"cycle_start":"2026-12-01","level":"warning","notified_at":"2026-12-20T01:02:03Z"}"#,
        );
        for (nanos, time) in [
            (0, "2026-12-20T01:02:03Z"),
            (120_000_000, "2026-12-20T01:02:03.120Z"),
            (123_456_000, "2026-12-20T01:02:03.123456Z"),
            (123_456_700, "2026-12-20T01:02:03.123456700Z"),
        ] {
            pinned(
                Latest {
                    observed_at: at(nanos),
                    plan: Some("plus".into()),
                    reached: None,
                },
                &format!(r#"{{"observed_at":"{time}","plan":"plus","reached":null}}"#),
            );
        }
        pinned(
            Credits {
                available: 2,
                expires: vec![at(0), at(500_000_000)],
            },
            r#"{"available":2,"expires":["2026-12-20T01:02:03Z","2026-12-20T01:02:03.500Z"]}"#,
        );
        pinned(
            Disabled {
                reason: "made up".into(),
                at: at(1_000_000),
            },
            r#"{"reason":"made up","at":"2026-12-20T01:02:03.001Z"}"#,
        );
    }
}
