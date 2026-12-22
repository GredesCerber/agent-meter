//! Burn-rate forecast for one billing cycle (pure functions).

use jiff::civil::Date;

use crate::time;

/// Share of the budget at which `status` starts warning.
pub const WARN_PCT: f64 = 80.0;
/// Days of history used for the burn rate.
const WINDOW_DAYS: i64 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Already at or past the threshold.
    Reached,
    /// Will be crossed on this date at the current burn rate.
    On(Date),
    /// Would be crossed only after the cycle ends.
    NotThisCycle,
    /// No recent spending, so no date can be given.
    NoBurn,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Forecast {
    pub used: f64,
    pub pct: f64,
    pub avg_daily: f64,
    pub projected_total: f64,
    pub projected_pct: f64,
    pub reach_warn: Reach,
    pub reach_full: Reach,
}

pub struct Input<'a> {
    /// Cost per day (UTC date) inside the cycle; missing days count as 0.
    pub daily: &'a [(Date, f64)],
    pub today: Date,
    pub cycle_start: Date,
    /// First day of the next cycle (exclusive end).
    pub cycle_end: Date,
    pub budget: f64,
}

pub fn forecast(input: &Input<'_>) -> Forecast {
    let Input {
        daily,
        today,
        cycle_start,
        cycle_end,
        budget,
    } = *input;

    let used: f64 = daily
        .iter()
        .filter(|(d, _)| *d >= cycle_start && *d < cycle_end)
        .map(|(_, c)| c)
        .sum();

    // Window: the last 7 days including today, or fewer in a young cycle.
    let elapsed = time::days_between(cycle_start, today) + 1;
    let n = elapsed.clamp(1, WINDOW_DAYS);
    let window_start = time::shift_days(today, 1 - n);
    let window_sum: f64 = daily
        .iter()
        .filter(|(d, _)| *d >= window_start && *d <= today)
        .map(|(_, c)| c)
        .sum();
    let avg_daily = window_sum / n as f64;

    // Days after today that are still inside the cycle.
    let days_left = (time::days_between(today, cycle_end) - 1).max(0);
    let projected_total = used + avg_daily * days_left as f64;

    let pct_of = |v: f64| {
        if budget > 0.0 {
            v / budget * 100.0
        } else {
            0.0
        }
    };
    let reach = |threshold: f64| {
        let remaining = threshold - used;
        if remaining <= 0.0 {
            Reach::Reached
        } else if avg_daily <= 0.0 {
            Reach::NoBurn
        } else {
            let days = (remaining / avg_daily).ceil() as i64;
            // A tiny burn rate gives a date beyond what a calendar holds.
            match time::add_days(today, days) {
                Some(date) if date < cycle_end => Reach::On(date),
                _ => Reach::NotThisCycle,
            }
        }
    };

    Forecast {
        used,
        pct: pct_of(used),
        avg_daily,
        projected_total,
        projected_pct: pct_of(projected_total),
        reach_warn: reach(budget * WARN_PCT / 100.0),
        reach_full: reach(budget),
    }
}

/// How worried the user should be about a forecast.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warning,
    Critical,
}

pub fn level(f: &Forecast) -> Level {
    if f.pct >= 100.0 {
        Level::Critical
    } else if f.pct >= WARN_PCT || f.projected_pct >= 100.0 {
        Level::Warning
    } else {
        Level::Ok
    }
}

/// Process exit code for `status`: 0 ok, 2 warning, 3 critical.
pub fn exit_code(f: &Forecast) -> u8 {
    level_code(level(f))
}

/// Exit code for an alert level: 0 ok, 2 warning, 3 critical.
pub fn level_code(level: Level) -> u8 {
    match level {
        Level::Ok => 0,
        Level::Warning => 2,
        Level::Critical => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i16, m: i8, day: i8) -> Date {
        jiff::civil::date(y, m, day)
    }

    /// `per_day` dollars on each day from `from` to `to` inclusive.
    fn flat(from: Date, to: Date, per_day: f64) -> Vec<(Date, f64)> {
        let mut v = Vec::new();
        let mut cur = from;
        while cur <= to {
            v.push((cur, per_day));
            cur = cur.tomorrow().unwrap();
        }
        v
    }

    fn run(daily: &[(Date, f64)], today: Date, start: Date, end: Date) -> Forecast {
        forecast(&Input {
            daily,
            today,
            cycle_start: start,
            cycle_end: end,
            budget: 12.0,
        })
    }

    #[test]
    fn first_day_of_cycle_uses_one_day_window() {
        let daily = [(d(2026, 12, 1), 1.0)];
        let f = run(&daily, d(2026, 12, 1), d(2026, 12, 1), d(2027, 1, 1));
        assert_eq!(f.used, 1.0);
        assert_eq!(f.avg_daily, 1.0);
        assert_eq!(f.projected_total, 31.0);
        assert_eq!(f.reach_warn, Reach::On(d(2026, 12, 10))); // 8.6 left -> 9 days
        assert_eq!(f.reach_full, Reach::On(d(2026, 12, 12))); // 11 left -> 11 days
    }

    #[test]
    fn zero_usage_has_no_dates() {
        let f = run(&[], d(2026, 12, 10), d(2026, 12, 1), d(2027, 1, 1));
        assert_eq!(f.used, 0.0);
        assert_eq!(f.pct, 0.0);
        assert_eq!(f.projected_total, 0.0);
        assert_eq!(f.reach_warn, Reach::NoBurn);
        assert_eq!(f.reach_full, Reach::NoBurn);
        assert_eq!(exit_code(&f), 0);
    }

    #[test]
    fn thirty_one_day_month() {
        let daily = flat(d(2026, 12, 1), d(2026, 12, 10), 0.5);
        let f = run(&daily, d(2026, 12, 10), d(2026, 12, 1), d(2027, 1, 1));
        assert_eq!(f.used, 5.0);
        assert_eq!(f.avg_daily, 0.5);
        assert_eq!(f.projected_total, 15.5); // 5 + 21 days * 0.5
        assert_eq!(f.reach_warn, Reach::On(d(2026, 12, 20))); // 4.6 / 0.5 -> 10
        assert_eq!(f.reach_full, Reach::On(d(2026, 12, 24))); // 7 / 0.5 -> 14
        assert_eq!(exit_code(&f), 2); // projected over 100%
    }

    #[test]
    fn thirty_day_month_not_reached_in_cycle() {
        let daily = flat(d(2026, 11, 1), d(2026, 11, 10), 0.25);
        let f = run(&daily, d(2026, 11, 10), d(2026, 11, 1), d(2026, 12, 1));
        assert_eq!(f.used, 2.5);
        assert_eq!(f.projected_total, 2.5 + 0.25 * 20.0);
        assert_eq!(f.reach_warn, Reach::NotThisCycle);
        assert_eq!(f.reach_full, Reach::NotThisCycle);
        assert_eq!(exit_code(&f), 0);
    }

    #[test]
    fn last_day_boundary() {
        // 7 days at 0.5 in the window, 100% needs one more day -> Nov 30 (inside).
        let mut daily = flat(d(2026, 11, 23), d(2026, 11, 29), 0.5);
        daily.push((d(2026, 11, 1), 8.0));
        let f = run(&daily, d(2026, 11, 29), d(2026, 11, 1), d(2026, 12, 1));
        assert_eq!(f.used, 11.5);
        assert_eq!(f.reach_full, Reach::On(d(2026, 11, 30)));
        // 1.0 left at 0.5/day -> two days -> Dec 1, outside the cycle.
        daily[7].1 = 7.5;
        let f = run(&daily, d(2026, 11, 29), d(2026, 11, 1), d(2026, 12, 1));
        assert_eq!(f.used, 11.0);
        assert_eq!(f.reach_full, Reach::NotThisCycle);
    }

    #[test]
    fn february_has_28_days() {
        let daily = flat(d(2027, 2, 1), d(2027, 2, 20), 0.5);
        let f = run(&daily, d(2027, 2, 20), d(2027, 2, 1), d(2027, 3, 1));
        assert_eq!(f.used, 10.0);
        assert_eq!(f.projected_total, 10.0 + 0.5 * 8.0);
        assert_eq!(f.reach_warn, Reach::Reached);
        assert_eq!(f.reach_full, Reach::On(d(2027, 2, 24)));
    }

    #[test]
    fn already_over_budget() {
        let daily = [(d(2026, 12, 2), 13.0)];
        let f = run(&daily, d(2026, 12, 5), d(2026, 12, 1), d(2027, 1, 1));
        assert_eq!(f.reach_warn, Reach::Reached);
        assert_eq!(f.reach_full, Reach::Reached);
        assert!(f.pct > 100.0);
        assert_eq!(exit_code(&f), 3);
    }

    #[test]
    fn window_ignores_older_days() {
        // Heavy spending early, nothing in the last 7 days: no burn.
        let daily = [(d(2026, 12, 1), 6.0)];
        let f = run(&daily, d(2026, 12, 15), d(2026, 12, 1), d(2027, 1, 1));
        assert_eq!(f.avg_daily, 0.0);
        assert_eq!(f.projected_total, 6.0);
        assert_eq!(f.reach_full, Reach::NoBurn);
    }

    #[test]
    fn a_tiny_burn_rate_is_not_this_cycle() {
        let daily = [(d(2026, 12, 10), 1e-12)];
        let f = run(&daily, d(2026, 12, 10), d(2026, 12, 1), d(2027, 1, 1));
        assert_eq!(f.reach_warn, Reach::NotThisCycle);
        assert_eq!(f.reach_full, Reach::NotThisCycle);
    }

    #[test]
    fn exit_code_thresholds() {
        let base = Forecast {
            used: 0.0,
            pct: 0.0,
            avg_daily: 0.0,
            projected_total: 0.0,
            projected_pct: 0.0,
            reach_warn: Reach::NoBurn,
            reach_full: Reach::NoBurn,
        };
        assert_eq!(exit_code(&base), 0);
        assert_eq!(
            exit_code(&Forecast {
                pct: 79.9,
                projected_pct: 99.9,
                ..base.clone()
            }),
            0
        );
        assert_eq!(
            exit_code(&Forecast {
                pct: 80.0,
                ..base.clone()
            }),
            2
        );
        assert_eq!(
            exit_code(&Forecast {
                projected_pct: 100.0,
                ..base.clone()
            }),
            2
        );
        assert_eq!(
            exit_code(&Forecast {
                pct: 99.9,
                projected_pct: 150.0,
                ..base.clone()
            }),
            2
        );
        assert_eq!(exit_code(&Forecast { pct: 100.0, ..base }), 3);
    }
}
