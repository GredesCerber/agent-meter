//! Every time string agent-meter stores (SQLite rows, meta JSON) or parses
//! back from storage, plus the local-date and display helpers. The stored
//! formats are a contract with existing databases: change them only together
//! with the characterization tests below.

use std::fmt::Display;

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};

// ---- stored strings -------------------------------------------------------

/// RFC 3339 UTC with exactly milliseconds (truncated): snapshot rows and check
/// times.
pub fn millis(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// RFC 3339 UTC without a fraction (truncated): collect times, job and repo
/// rows, one-time alert keys.
pub fn secs(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A stored (or other RFC 3339) time.
pub fn parse_stored(s: &str) -> Option<DateTime<Utc>> {
    s.parse().ok()
}

/// "YYYY-MM-DD", the key of per-day rows and date range queries.
pub fn day_key(day: NaiveDate) -> String {
    day.to_string()
}

pub fn parse_day(s: &str) -> Option<NaiveDate> {
    s.parse().ok()
}

/// Seconds since the Unix epoch, as used in an alert dedup key.
pub fn epoch_secs(t: DateTime<Utc>) -> i64 {
    t.timestamp()
}

/// An Antigravity database time: "2026-11-25 05:26:00.4581433+00:00" (also
/// with `T`, or without an offset, which is read as UTC).
pub fn parse_antigravity(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim().replacen(' ', "T", 1);
    if let Ok(t) = DateTime::parse_from_rfc3339(&s) {
        return Some(t.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|n| n.and_utc())
}

/// Serde for a time inside meta JSON: RFC 3339 UTC with 0, 3, 6 or 9
/// fraction digits, as many as the value needs.
pub mod stored {
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn text(t: &DateTime<Utc>) -> String {
        t.to_rfc3339_opts(SecondsFormat::AutoSi, true)
    }

    pub fn serialize<S: Serializer>(t: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&text(t))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        DateTime::<Utc>::deserialize(d)
    }
}

/// [`stored`] for a list of times.
pub mod stored_list {
    use chrono::{DateTime, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(list: &[DateTime<Utc>], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(list.iter().map(super::stored::text))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<DateTime<Utc>>, D::Error> {
        Vec::deserialize(d)
    }
}

// ---- local dates and display ----------------------------------------------

/// The calendar day of `t` in `tz`.
pub fn local_date<Tz: TimeZone>(t: DateTime<Utc>, tz: &Tz) -> NaiveDate {
    t.with_timezone(tz).date_naive()
}

/// The calendar day of `t` in UTC.
pub fn utc_date(t: DateTime<Utc>) -> NaiveDate {
    t.date_naive()
}

fn show<Tz: TimeZone>(t: DateTime<Utc>, tz: &Tz, pattern: &str) -> String
where
    Tz::Offset: Display,
{
    t.with_timezone(tz).format(pattern).to_string()
}

/// "15:08"
pub fn clock<Tz: TimeZone>(t: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    show(t, tz, "%H:%M")
}

/// "Thu 15:08"
pub fn weekday_clock<Tz: TimeZone>(t: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    show(t, tz, "%a %H:%M")
}

/// "Dec 4 15:08"
pub fn month_day_clock<Tz: TimeZone>(t: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    show(t, tz, "%b %-d %H:%M")
}

/// "Dec 4"
pub fn month_day<Tz: TimeZone>(t: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    show(t, tz, "%b %-d")
}

/// "2026-12-04 15:08"
pub fn date_clock<Tz: TimeZone>(t: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    show(t, tz, "%Y-%m-%d %H:%M")
}

/// "2026-12-04 15:08:09" in UTC.
pub fn utc_date_time(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alert::AlertState;
    use crate::claude::Disabled;
    use crate::codex::Latest;
    use crate::codex_rpc::Credits;
    use crate::forecast::Level;
    use chrono::FixedOffset;

    /// 2026-12-20T01:02:03 UTC plus `nanos`.
    fn at(nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(1_797_728_523, nanos).unwrap()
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
        let tz = FixedOffset::east_opt(5 * 3600).unwrap();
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

    /// Europe/Berlin around the spring change of 2027: +01:00 until
    /// 2027-03-28T01:00Z, +02:00 after it.
    #[derive(Clone, Copy, Debug)]
    struct Spring2027;

    impl TimeZone for Spring2027 {
        type Offset = FixedOffset;

        fn from_offset(_: &FixedOffset) -> Self {
            Spring2027
        }

        fn offset_from_local_date(&self, _: &NaiveDate) -> chrono::MappedLocalTime<FixedOffset> {
            unreachable!("not used")
        }

        fn offset_from_local_datetime(
            &self,
            _: &NaiveDateTime,
        ) -> chrono::MappedLocalTime<FixedOffset> {
            unreachable!("not used")
        }

        fn offset_from_utc_date(&self, _: &NaiveDate) -> FixedOffset {
            unreachable!("not used")
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            let change: NaiveDateTime = "2027-03-28T01:00:00".parse().unwrap();
            let hours = if *utc < change { 1 } else { 2 };
            FixedOffset::east_opt(hours * 3600).unwrap()
        }
    }

    #[test]
    fn local_date_and_display_across_a_dst_change() {
        let tz = Spring2027;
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
