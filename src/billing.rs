//! GitHub Actions billing rules (pure functions, no I/O).
//!
//! Facts encoded here (docs.github.com, checked 2026-12-19):
//! - the free plan includes $12.00 of compute per billing cycle;
//! - standard runners in private repositories draw from it at
//!   $0.006/min (Linux), $0.010/min (Windows), $0.062/min (macOS);
//! - public repositories and self-hosted runners are free;
//! - every job is rounded up to a whole minute.

use chrono::{DateTime, Datelike, Months, NaiveDate, Utc};

/// Price of one Linux minute; also the unit of "Linux-equivalent minutes".
pub const LINUX_EQ: f64 = 0.006;
/// Included compute per billing cycle on the free plan, in dollars.
pub const INCLUDED_USD: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Windows,
    Macos,
    /// No recognizable label; priced as Linux.
    Unknown,
}

impl Os {
    pub fn as_str(self) -> &'static str {
        match self {
            Os::Linux => "linux",
            Os::Windows => "windows",
            Os::Macos => "macos",
            Os::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prices {
    pub linux: f64,
    pub windows: f64,
    pub macos: f64,
}

impl Default for Prices {
    fn default() -> Self {
        Self {
            linux: LINUX_EQ,
            windows: 0.010,
            macos: 0.062,
        }
    }
}

impl Prices {
    pub fn per_minute(&self, os: Os) -> f64 {
        match os {
            Os::Linux | Os::Unknown => self.linux,
            Os::Windows => self.windows,
            Os::Macos => self.macos,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Runner {
    pub os: Os,
    /// Self-hosted runners do not consume the included budget.
    pub free: bool,
}

/// Decide the runner kind from a job's `labels`.
pub fn classify<S: AsRef<str>>(labels: &[S]) -> Runner {
    let lower: Vec<String> = labels.iter().map(|l| l.as_ref().to_lowercase()).collect();
    let has = |needle: &str| lower.iter().any(|l| l.contains(needle));
    let os = if has("windows") {
        Os::Windows
    } else if has("macos") {
        Os::Macos
    } else if has("ubuntu") || has("linux") {
        Os::Linux
    } else {
        Os::Unknown
    };
    Runner {
        os,
        free: has("self-hosted"),
    }
}

/// `ceil((completed - started) / 60s)`; 0 when a timestamp is missing or the
/// duration is not positive (skipped jobs).
pub fn billable_minutes(started: Option<DateTime<Utc>>, completed: Option<DateTime<Utc>>) -> u32 {
    let (Some(start), Some(end)) = (started, completed) else {
        return 0;
    };
    let secs = (end - start).num_seconds();
    if secs <= 0 {
        return 0;
    }
    u32::try_from((secs + 59) / 60).unwrap_or(u32::MAX)
}

/// Dollar cost of `minutes` on `runner`; free runners cost nothing.
pub fn cost(minutes: u32, runner: Runner, prices: &Prices) -> f64 {
    if runner.free {
        return 0.0;
    }
    f64::from(minutes) * prices.per_minute(runner.os)
}

/// Dollars expressed as Linux-equivalent minutes.
pub fn linux_equivalent_minutes(usd: f64) -> f64 {
    usd / LINUX_EQ
}

/// Calendar month (UTC) containing `day`: `(first day, first day of next month)`.
pub fn cycle_for(day: NaiveDate) -> (NaiveDate, NaiveDate) {
    let start = day.with_day(1).expect("day 1 exists in every month");
    let end = start
        .checked_add_months(Months::new(1))
        .expect("date in range");
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Option<DateTime<Utc>> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn rounds_up_to_whole_minutes() {
        let start = "2026-12-03T10:00:00Z";
        assert_eq!(billable_minutes(t(start), t("2026-12-03T10:00:00Z")), 0);
        assert_eq!(billable_minutes(t(start), t("2026-12-03T10:00:01Z")), 1);
        assert_eq!(billable_minutes(t(start), t("2026-12-03T10:01:00Z")), 1);
        assert_eq!(billable_minutes(t(start), t("2026-12-03T10:01:01Z")), 2);
    }

    #[test]
    fn missing_or_negative_durations_are_free() {
        assert_eq!(billable_minutes(None, t("2026-12-03T10:00:00Z")), 0);
        assert_eq!(billable_minutes(t("2026-12-03T10:00:00Z"), None), 0);
        assert_eq!(
            billable_minutes(t("2026-12-03T10:05:00Z"), t("2026-12-03T10:00:00Z")),
            0
        );
    }

    #[test]
    fn cancelled_job_counts_time_it_ran() {
        // 113 seconds -> 2 minutes
        assert_eq!(
            billable_minutes(t("2026-12-03T10:00:07Z"), t("2026-12-03T10:02:00Z")),
            2
        );
    }

    #[test]
    fn skipped_job_is_zero() {
        assert_eq!(
            billable_minutes(t("2026-12-03T10:04:21Z"), t("2026-12-03T10:04:21Z")),
            0
        );
    }

    #[test]
    fn classifies_labels() {
        assert_eq!(
            classify(&["ubuntu-latest"]),
            Runner {
                os: Os::Linux,
                free: false
            }
        );
        assert_eq!(
            classify(&["windows-latest"]),
            Runner {
                os: Os::Windows,
                free: false
            }
        );
        assert_eq!(
            classify(&["macos-14"]),
            Runner {
                os: Os::Macos,
                free: false
            }
        );
        assert_eq!(
            classify(&["self-hosted", "windows"]),
            Runner {
                os: Os::Windows,
                free: true
            }
        );
        assert_eq!(
            classify(&["Self-Hosted", "Linux", "x64"]),
            Runner {
                os: Os::Linux,
                free: true
            }
        );
        assert_eq!(
            classify(&["my-fancy-pool"]),
            Runner {
                os: Os::Unknown,
                free: false
            }
        );
        let none: [&str; 0] = [];
        assert_eq!(classify(&none).os, Os::Unknown);
    }

    #[test]
    fn prices_per_os() {
        let p = Prices::default();
        let lin = Runner {
            os: Os::Linux,
            free: false,
        };
        let win = Runner {
            os: Os::Windows,
            free: false,
        };
        let mac = Runner {
            os: Os::Macos,
            free: false,
        };
        let unk = Runner {
            os: Os::Unknown,
            free: false,
        };
        let free = Runner {
            os: Os::Macos,
            free: true,
        };
        assert!((cost(10, lin, &p) - 0.06).abs() < 1e-12);
        assert!((cost(10, win, &p) - 0.10).abs() < 1e-12);
        assert!((cost(10, mac, &p) - 0.62).abs() < 1e-12);
        assert!((cost(10, unk, &p) - 0.06).abs() < 1e-12);
        assert_eq!(cost(10, free, &p), 0.0);
    }

    #[test]
    fn budget_is_2000_linux_minutes() {
        assert!((linux_equivalent_minutes(INCLUDED_USD) - 2000.0).abs() < 1e-9);
    }

    #[test]
    fn cycle_bounds_across_month_lengths() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        assert_eq!(cycle_for(d(2026, 12, 19)), (d(2026, 12, 1), d(2027, 1, 1)));
        assert_eq!(cycle_for(d(2026, 11, 30)), (d(2026, 11, 1), d(2026, 12, 1)));
        assert_eq!(cycle_for(d(2027, 2, 10)), (d(2027, 2, 1), d(2027, 3, 1)));
        assert_eq!(cycle_for(d(2028, 2, 29)), (d(2028, 2, 1), d(2028, 3, 1)));
    }
}
