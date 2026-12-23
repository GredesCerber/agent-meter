//! Plain-text rendering of the `status` command.

use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};

use crate::billing::{INCLUDED_USD, LINUX_EQ, linux_equivalent_minutes};
use crate::forecast::{
    Forecast, Input, Level, Reach, WARN_PCT, exit_code, forecast, level, level_code,
};
use crate::store::Refusals;
use crate::time;

const TOP_REPOS: usize = 10;

pub struct StatusInput<'a> {
    pub now: Timestamp,
    pub cycle_start: Date,
    pub cycle_end: Date,
    /// Cost per private repo, any order.
    pub repo_costs: &'a [(String, f64)],
    pub daily: &'a [(Date, f64)],
    pub public_repos: i64,
    pub private_repos: i64,
    pub collected_at: Option<Timestamp>,
    pub refusals: Option<Refusals>,
}

/// Forecast and alert level for the current cycle.
#[derive(Debug, Clone, PartialEq)]
pub struct Evaluation {
    pub forecast: Forecast,
    pub level: Level,
    /// The day the forecast is anchored to (the day of the last collect).
    pub today: Date,
}

/// `None` when nothing has been collected yet.
pub fn evaluate(input: &StatusInput<'_>) -> Option<Evaluation> {
    let collected = input.collected_at?;
    // Forecast from the day of the last collect: days without data must not
    // dilute the burn rate and silently weaken the warning.
    let today = time::utc_date(collected).clamp(
        input.cycle_start,
        time::utc_date(input.now).max(input.cycle_start),
    );
    let forecast = forecast(&Input {
        daily: input.daily,
        today,
        cycle_start: input.cycle_start,
        cycle_end: input.cycle_end,
        budget: INCLUDED_USD,
    });
    let level = level(&forecast);
    Some(Evaluation {
        forecast,
        level,
        today,
    })
}

/// Returns the text and the process exit code.
pub fn render(input: &StatusInput<'_>) -> (String, u8) {
    let (
        Some(collected),
        Some(Evaluation {
            forecast: f, today, ..
        }),
    ) = (input.collected_at, evaluate(input))
    else {
        return (
            "No data yet: run `agent-meter collect` first.\n".to_string(),
            1,
        );
    };
    let last_day = time::shift_days(input.cycle_end, -1);
    let mut out = String::new();
    out.push_str(&format!(
        "GitHub Actions, billing cycle {} to {} (UTC)\n",
        time::day_key(input.cycle_start),
        time::day_key(last_day)
    ));
    out.push_str("Estimate from job timings; GitHub's billing page is authoritative.\n\n");

    let mut repos: Vec<&(String, f64)> =
        input.repo_costs.iter().filter(|(_, c)| *c > 0.0).collect();
    repos.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let total: f64 = repos.iter().map(|(_, c)| c).sum();
    let share = |c: f64| if total > 0.0 { c / total * 100.0 } else { 0.0 };
    let row = |name: &str, c: f64| {
        format!(
            "  {:<40} {:>6.0} min  ${:>6.2}  {:>5.1}%\n",
            name,
            linux_equivalent_minutes(c),
            c,
            share(c)
        )
    };
    out.push_str(&format!(
        "Private repos with usage ({} scanned, Linux-equivalent minutes):\n",
        input.private_repos
    ));
    if repos.is_empty() {
        out.push_str("  none\n");
    }
    for (name, c) in repos.iter().take(TOP_REPOS) {
        out.push_str(&row(name, *c));
    }
    if repos.len() > TOP_REPOS {
        let rest: f64 = repos[TOP_REPOS..].iter().map(|(_, c)| c).sum();
        out.push_str(&row(&format!("others ({})", repos.len() - TOP_REPOS), rest));
    }
    out.push_str(&format!("  {} public repos: free\n\n", input.public_repos));

    out.push_str(&format!(
        "Total: ${:.2} of ${:.2} ({:.1}%) ≈ {:.0} of {:.0} Linux-min\n",
        f.used,
        INCLUDED_USD,
        f.pct,
        linux_equivalent_minutes(f.used),
        INCLUDED_USD / LINUX_EQ
    ));
    let elapsed_days = time::days_between(input.cycle_start, today) + 1;
    let cycle_days = time::days_between(input.cycle_start, input.cycle_end);
    out.push_str(&forecast_line(&f, elapsed_days, cycle_days));
    out.push_str(&format!(
        "Collected {}\n",
        age(input.now.duration_since(collected))
    ));
    if input.now.duration_since(collected) > SignedDuration::from_hours(24) {
        out.push_str("STALE: data is over a day old; run `agent-meter collect`.\n");
    }

    let blocked = is_blocked(input, &f);
    if let Some(r) = &input.refusals {
        out.push_str(&refusals_text(r, blocked));
    }

    let budget_code = exit_code(&f);
    if budget_code == 3 {
        out.push_str("CRITICAL: the included budget is used up.\n");
    } else if budget_code == 2 {
        out.push_str(&format!(
            "WARNING: over {WARN_PCT:.0}% used or projected to run out this cycle.\n"
        ));
    }
    let code = if blocked {
        level_code(Level::Critical)
    } else {
        budget_code
    };
    (out, code)
}

/// GitHub refuses to start jobs because of the budget. A single job without a
/// runner may also be a GitHub outage, so it takes a second sign: refusals in
/// two runs with no normal start in between, or a budget that is nearly used up.
pub fn is_blocked(input: &StatusInput<'_>, f: &Forecast) -> bool {
    input
        .refusals
        .is_some_and(|r| r.runs_since_start >= 2 || (r.runs_since_start == 1 && f.pct >= WARN_PCT))
}

fn refusals_text(r: &Refusals, blocked: bool) -> String {
    let last = time::utc_date_time(r.last);
    if blocked {
        return format!(
            "BLOCKED: GitHub is refusing to start jobs ({} this cycle, last {last} UTC, not billed). \
             Usually the included minutes or a spending budget are used up; check the billing page.\n",
            r.count
        );
    }
    let jobs = if r.count == 1 {
        "1 job was".to_string()
    } else {
        format!("{} jobs were", r.count)
    };
    if r.runs_since_start > 0 {
        format!(
            "{jobs} not started by GitHub this cycle (last {last} UTC, not billed); \
             this may be an outage or the start of a block.\n"
        )
    } else {
        format!(
            "{jobs} not started by GitHub this cycle (not billed); later jobs started normally.\n"
        )
    }
}

fn reach_text(r: Reach) -> String {
    match r {
        Reach::Reached => "reached".to_string(),
        Reach::On(d) => time::day_key(d),
        Reach::NotThisCycle => "not this cycle".to_string(),
        Reach::NoBurn => "no recent usage".to_string(),
    }
}

fn forecast_line(f: &Forecast, elapsed_days: i64, cycle_days: i64) -> String {
    let mtd_pace = f.used / elapsed_days.max(1) as f64;
    format!(
        "Forecast at the last 7 days' pace (${:.2}/day): ${:.2} by end of cycle ({:.0}%); \
         {:.0}% on {}, 100% on {}\n\
         At the month-to-date pace (${:.2}/day): ${:.2} by end of cycle\n",
        f.avg_daily,
        f.projected_total,
        f.projected_pct,
        WARN_PCT,
        reach_text(f.reach_warn),
        reach_text(f.reach_full),
        mtd_pace,
        mtd_pace * cycle_days as f64
    )
}

pub fn age(d: SignedDuration) -> String {
    let mins = d.as_mins();
    if mins < 1 {
        "just now".to_string()
    } else if mins < 60 {
        format!("{mins} min ago")
    } else if mins < 24 * 60 {
        format!("{} h ago", mins / 60)
    } else {
        format!("{} days ago", mins / (24 * 60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Date {
        s.parse().unwrap()
    }

    fn input<'a>(
        repo_costs: &'a [(String, f64)],
        daily: &'a [(Date, f64)],
        collected: Option<&str>,
    ) -> StatusInput<'a> {
        StatusInput {
            now: "2026-12-19T12:12:00Z".parse().unwrap(),
            cycle_start: d("2026-12-01"),
            cycle_end: d("2027-01-01"),
            repo_costs,
            daily,
            public_repos: 4,
            private_repos: 3,
            collected_at: collected.map(|c| c.parse().unwrap()),
            refusals: None,
        }
    }

    #[test]
    fn says_when_github_refuses_to_start_jobs() {
        let mut i = input(&[], &[], Some("2026-12-19T12:00:00Z"));
        assert!(!render(&i).0.contains("refus"));
        let refusals = |count, runs_since_start| {
            Some(Refusals {
                count,
                last: "2026-12-19T11:30:00Z".parse().unwrap(),
                runs_since_start,
            })
        };
        i.refusals = refusals(12, 2);
        let (text, code) = render(&i);
        assert!(
            text.contains(
                "BLOCKED: GitHub is refusing to start jobs (12 this cycle, last 2026-12-19 11:30:00 UTC, not billed)."
            ),
            "{text}"
        );
        assert_eq!(code, 3, "nothing runs, whatever the estimate says");
        assert!(
            !text.contains("CRITICAL"),
            "the budget itself is fine: {text}"
        );
        i.refusals = refusals(1, 0);
        let (text, code) = render(&i);
        assert_eq!(code, 0, "over");
        assert!(!text.contains("BLOCKED"), "{text}");
        assert!(
            text.contains("1 job was not started by GitHub this cycle (not billed); later jobs started normally.\n"),
            "{text}"
        );
        // One failed start proves nothing at a low usage ...
        i.refusals = refusals(1, 1);
        let (text, code) = render(&i);
        assert_eq!(code, 0);
        assert!(!text.contains("BLOCKED"), "{text}");
        assert!(text.contains("1 job was not started by GitHub"), "{text}");
        // ... but it does when the budget is nearly used up.
        let daily = [(d("2026-12-02"), 9.7)];
        i.daily = &daily;
        let (text, code) = render(&i);
        assert_eq!(code, 3);
        assert!(text.contains("BLOCKED"), "{text}");
    }

    #[test]
    fn no_data_message() {
        let (text, code) = render(&input(&[], &[], None));
        assert!(text.contains("agent-meter collect"));
        assert_eq!(code, 1);
    }

    #[test]
    fn renders_total_and_exit_codes() {
        let repos = vec![("o/a".to_string(), 7.0), ("o/b".to_string(), 0.41)];
        // Spread so the projection stays under 100%: 7.41 over 19 days.
        let daily: Vec<_> = (1..=19)
            .map(|day| (d(&format!("2026-12-{day:02}")), 7.41 / 19.0))
            .collect();
        let (text, code) = render(&input(&repos, &daily, Some("2026-12-19T12:00:00Z")));
        assert!(
            text.contains("$7.41 of $12.00 (61.7%) ≈ 1235 of 2000 Linux-min"),
            "{text}"
        );
        assert!(text.contains("4 public repos: free"));
        assert!(text.contains("Collected 12 min ago"));
        assert!(text.contains("Estimate from job timings"));
        // projected 7.41 + 12 days * 0.39 = 12.09 -> 100.8% => warning
        assert_eq!(code, 2);
    }

    #[test]
    fn forecast_states_its_pace() {
        let repos = vec![("o/a".to_string(), 1.9)];
        let daily: Vec<_> = (1..=19)
            .map(|day| (d(&format!("2026-12-{day:02}")), 0.1))
            .collect();
        let (text, _) = render(&input(&repos, &daily, Some("2026-12-19T12:00:00Z")));
        assert!(text.contains("last 7 days' pace ($0.10/day)"), "{text}");
        assert!(
            text.contains("month-to-date pace ($0.10/day): $3.10 by end of cycle"),
            "{text}"
        );
        assert!(!text.contains("STALE"), "{text}");
    }

    #[test]
    fn stale_data_is_flagged_and_forecast_uses_collect_day() {
        let repos = vec![("o/a".to_string(), 7.0)];
        // Heavy spend up to the 15th, collected on the 15th, viewed on the 19th.
        let daily: Vec<_> = (9..=15)
            .map(|day| (d(&format!("2026-12-{day:02}")), 1.0))
            .collect();
        let (text, code) = render(&input(&repos, &daily, Some("2026-12-15T10:00:00Z")));
        assert!(text.contains("STALE"), "{text}");
        // The 7-day window ends on the collect day, so the pace stays $1.00/day.
        assert!(text.contains("last 7 days' pace ($1.00/day)"), "{text}");
        assert_eq!(code, 2);
    }

    #[test]
    fn critical_when_budget_used() {
        let repos = vec![("o/a".to_string(), 13.0)];
        let daily = vec![(d("2026-12-05"), 13.0)];
        let (text, code) = render(&input(&repos, &daily, Some("2026-12-19T12:00:00Z")));
        assert_eq!(code, 3);
        assert!(text.contains("CRITICAL"));
    }

    #[test]
    fn ok_when_low_usage() {
        let repos = vec![("o/a".to_string(), 1.0)];
        let daily = vec![(d("2026-12-05"), 1.0)];
        let (_, code) = render(&input(&repos, &daily, Some("2026-12-19T12:00:00Z")));
        assert_eq!(code, 0);
    }

    #[test]
    fn groups_beyond_top_ten() {
        let repos: Vec<_> = (0..13)
            .map(|i| (format!("o/r{i:02}"), 1.0 + f64::from(i)))
            .collect();
        let (text, _) = render(&input(&repos, &[], Some("2026-12-19T12:00:00Z")));
        assert!(text.contains("others (3)"), "{text}");
        assert_eq!(text.matches("  o/r").count(), 10);
    }

    #[test]
    fn age_formatting() {
        assert_eq!(age(SignedDuration::from_secs(10)), "just now");
        assert_eq!(age(SignedDuration::from_mins(12)), "12 min ago");
        assert_eq!(age(SignedDuration::from_mins(180)), "3 h ago");
        assert_eq!(age(SignedDuration::from_hours(48)), "2 days ago");
    }
}
