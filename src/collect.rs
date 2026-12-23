//! Pull Actions data from GitHub into the local store.

use std::path::Path;

use anyhow::{Result, bail};
use jiff::Timestamp;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use crate::billing::{self, Prices};
use crate::github::{GithubApi, Job};
use crate::store::{JobRow, RunRow, Store};
use crate::time;
use crate::tokens;

/// Legacy key from before per-source timestamps; still written and read for GitHub.
pub const COLLECTED_AT_KEY: &str = "github_collected_at";

/// Meta key holding when `source` was last collected successfully.
pub fn collected_key(source: &str) -> String {
    format!("collected_at:{source}")
}

pub fn set_collected(store: &Store, source: &str, at: Timestamp) -> Result<()> {
    store.set_meta(&collected_key(source), &time::secs(at))
}

/// When `source` was last collected; GitHub falls back to the legacy key.
pub fn get_collected(store: &Store, source: &str) -> Result<Option<Timestamp>> {
    let mut raw = store.get_meta(&collected_key(source))?;
    if raw.is_none() && source == "github" {
        raw = store.get_meta(COLLECTED_AT_KEY)?;
    }
    Ok(raw.and_then(|s| time::parse_stored(&s)))
}

/// What went wrong in the last collect of a source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    #[serde(with = "time::stored")]
    pub at: Timestamp,
    pub message: String,
}

fn problem_key(source: &str) -> String {
    format!("problem:{source}")
}

/// Remember the problem of the last collect of `source`, or that there was none.
pub fn record_problem(
    store: &Store,
    source: &str,
    at: Timestamp,
    message: Option<&str>,
) -> Result<()> {
    let key = problem_key(source);
    match message {
        Some(m) => {
            let problem = Problem {
                at,
                message: one_line(m, 200),
            };
            store.set_meta(&key, &serde_json::to_string(&problem)?)
        }
        None => store.delete_meta(&key).map(|_| ()),
    }
}

/// The remembered problems of `sources`, in that order.
pub fn problems(store: &Store, sources: &[&str]) -> Result<Vec<(String, Problem)>> {
    let mut out = Vec::new();
    for source in sources {
        if let Some(p) = store
            .get_meta(&problem_key(source))?
            .and_then(|s| serde_json::from_str(&s).ok())
        {
            out.push((source.to_string(), p));
        }
    }
    Ok(out)
}

/// Drop limit snapshots and file cursors that are no longer needed.
///
/// A cursor goes only when its file is gone and was last modified more than
/// `tokens::KEEP_DAYS` ago. Should the file come back (a restored folder), it is
/// older than what a first read accepts, so nothing is counted twice. Token
/// cursors are keyed by a hash; the token scan prunes them itself.
pub fn prune(store: &Store, now: Timestamp) -> Result<()> {
    let cutoff = tokens::keep_since(now);
    store.prune_snapshots(&time::millis(cutoff))?;
    for key in store.cursors_before(cutoff.as_millisecond())? {
        if !key.starts_with(tokens::CURSOR_PREFIX)
            && matches!(Path::new(&key).try_exists(), Ok(false))
        {
            store.delete_cursor(&key)?;
        }
    }
    Ok(())
}

/// Runs fetched again per collect to correct jobs stored by v0.2.0 or older.
/// A request takes about 2 s and the scheduled task may run for 15 minutes, so
/// a long list is worked off over several collects.
const MAX_RECHECKS: usize = 100;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub private_scanned: usize,
    pub public_repos: usize,
    pub runs_seen: usize,
    pub runs_skipped: usize,
    /// Finished runs fetched again because their stored cost was doubtful.
    pub runs_rechecked: usize,
    pub jobs_stored: usize,
    /// Private repos whose API calls failed: (repo, short error).
    pub failed: Vec<(String, String)>,
}

impl Summary {
    /// The part of the data that is missing although the collect succeeded.
    pub fn problem(&self) -> Option<String> {
        let (_, error) = self.failed.first()?;
        Some(format!(
            "{} of {} private repos failed and were skipped; first error: {error}",
            self.failed.len(),
            self.private_scanned
        ))
    }
}

/// The first line of `text`, at most `max` characters, without control
/// characters (it may quote another program's output).
fn one_line(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut out: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    if line.chars().count() > max {
        out.push('…');
    }
    out
}

/// First line of an error chain, capped, for one-line reporting.
fn short_error(e: &anyhow::Error) -> String {
    one_line(&format!("{e:#}"), 120)
}

/// Convert an API job into a stored row; `None` unless it is completed. A job
/// that never got a runner costs nothing, whatever its timestamps say.
pub fn job_row(repo: &str, run_name: Option<&str>, job: &Job, prices: &Prices) -> Option<JobRow> {
    if job.status != "completed" {
        return None;
    }
    let completed = job.completed_at?;
    let runner = billing::classify(&job.labels);
    let started = !job.never_started();
    let minutes = if started {
        billing::billable_minutes(job.started_at, job.completed_at)
    } else {
        0
    };
    Some(JobRow {
        job_id: job.id,
        run_attempt: job.run_attempt,
        repo: repo.to_string(),
        run_id: job.run_id,
        workflow: job
            .workflow_name
            .clone()
            .or_else(|| run_name.map(str::to_string)),
        os: runner.os.as_str().to_string(),
        free: runner.free,
        started_at: job.started_at.map(time::secs),
        completed_at: time::secs(completed),
        billable_minutes: i64::from(minutes),
        cost_usd: billing::cost(minutes, runner, prices),
        conclusion: job.conclusion.clone(),
        started,
    })
}

pub fn collect(
    api: &dyn GithubApi,
    store: &Store,
    since: Date,
    prices: &Prices,
    now: Timestamp,
) -> Result<Summary> {
    let seen_at = time::secs(now);
    let mut summary = Summary::default();
    for repo in api.repos()? {
        store.upsert_repo(&repo.full_name, repo.private, repo.archived, &seen_at)?;
        if !repo.private {
            summary.public_repos += 1;
            continue;
        }
        summary.private_scanned += 1;
        store.begin()?;
        match collect_repo(api, store, &repo.full_name, since, prices, &mut summary) {
            Ok(()) => store.commit()?,
            Err(e) => {
                store.rollback();
                summary
                    .failed
                    .push((repo.full_name.clone(), short_error(&e)));
            }
        }
    }
    if summary.private_scanned > 0 && summary.failed.len() == summary.private_scanned {
        bail!(
            "all {} private repos failed; first error: {}",
            summary.private_scanned,
            summary.failed[0].1
        );
    }
    store.set_meta(COLLECTED_AT_KEY, &seen_at)?;
    set_collected(store, "github", now)?;
    Ok(summary)
}

fn collect_repo(
    api: &dyn GithubApi,
    store: &Store,
    repo: &str,
    since: Date,
    prices: &Prices,
    summary: &mut Summary,
) -> Result<()> {
    for run in api.runs(repo, since)? {
        summary.runs_seen += 1;
        if store.run_is_done(repo, run.id, run.run_attempt)? {
            if summary.runs_rechecked >= MAX_RECHECKS
                || !store.run_has_doubtful_jobs(repo, run.id)?
            {
                summary.runs_skipped += 1;
                continue;
            }
            summary.runs_rechecked += 1;
        }
        for job in api.jobs(repo, run.id)? {
            if let Some(row) = job_row(repo, run.name.as_deref(), &job, prices) {
                store.upsert_job(&row)?;
                summary.jobs_stored += 1;
            }
        }
        store.settle_doubtful_jobs(repo, run.id)?;
        store.upsert_run(&RunRow {
            repo: repo.to_string(),
            run_id: run.id,
            run_attempt: run.run_attempt,
            status: run.status.clone(),
            workflow: run.name.clone(),
            created_at: run.created_at.clone(),
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{JobsPage, Repo, Run};
    use crate::store::FileCursor;
    use std::cell::Cell;

    struct Fake {
        fail_repos: Vec<String>,
        repos: Vec<Repo>,
        runs: Vec<Run>,
        jobs: Vec<Job>,
        job_calls: Cell<u32>,
    }

    impl GithubApi for Fake {
        fn repos(&self) -> Result<Vec<Repo>> {
            Ok(self.repos.clone())
        }
        fn runs(&self, repo: &str, _: Date) -> Result<Vec<Run>> {
            if self.fail_repos.iter().any(|r| r == repo) {
                anyhow::bail!("HTTP 502 for {repo}");
            }
            Ok(self.runs.clone())
        }
        fn jobs(&self, _: &str, _: i64) -> Result<Vec<Job>> {
            self.job_calls.set(self.job_calls.get() + 1);
            Ok(self.jobs.clone())
        }
    }

    fn fake(run_status: &str) -> Fake {
        let page: JobsPage =
            serde_json::from_str(include_str!("../tests/fixtures/github_jobs.json")).unwrap();
        Fake {
            fail_repos: vec![],
            repos: vec![
                Repo {
                    full_name: "o/private".into(),
                    private: true,
                    archived: false,
                },
                Repo {
                    full_name: "o/public".into(),
                    private: false,
                    archived: false,
                },
            ],
            runs: vec![Run {
                id: 501,
                run_attempt: 1,
                status: run_status.into(),
                name: Some("CI".into()),
                path: None,
                created_at: None,
            }],
            jobs: page.jobs,
            job_calls: Cell::new(0),
        }
    }

    fn now() -> Timestamp {
        "2026-12-19T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn fixture_jobs_are_priced() {
        let page: JobsPage =
            serde_json::from_str(include_str!("../tests/fixtures/github_jobs.json")).unwrap();
        let p = Prices::default();
        let rows: Vec<_> = page
            .jobs
            .iter()
            .filter_map(|j| job_row("o/r", None, j, &p))
            .collect();
        assert_eq!(rows.len(), 3);
        // 4m15s linux -> 5 min
        assert_eq!(rows[0].billable_minutes, 5);
        assert!((rows[0].cost_usd - 0.03).abs() < 1e-12);
        // cancelled after 1m53s windows -> 2 min * 0.010
        assert_eq!(rows[1].billable_minutes, 2);
        assert!((rows[1].cost_usd - 0.02).abs() < 1e-12);
        // skipped -> 0
        assert_eq!(rows[2].billable_minutes, 0);
    }

    fn unstarted_jobs() -> Vec<Job> {
        let page: JobsPage =
            serde_json::from_str(include_str!("../tests/fixtures/github_jobs_unstarted.json"))
                .unwrap();
        page.jobs
    }

    #[test]
    fn jobs_that_never_started_cost_nothing() {
        let rows: Vec<_> = unstarted_jobs()
            .iter()
            .filter_map(|j| job_row("o/r", None, j, &Prices::default()))
            .map(|r| (r.started, r.billable_minutes, r.cost_usd))
            .collect();
        assert_eq!(
            rows,
            vec![
                (false, 0, 0.0),
                (false, 0, 0.0),
                (false, 0, 0.0),
                (true, 1, 0.006),
                (true, 2, 0.012),
            ]
        );
    }

    /// What v0.2.0 stored: every job billed, nothing known about its runner.
    fn store_as_v020(store: &Store, jobs: &[Job], run_id: i64) {
        for j in jobs {
            let mut row = job_row("o/private", None, j, &Prices::default()).unwrap();
            row.run_id = run_id;
            row.billable_minutes =
                i64::from(billing::billable_minutes(j.started_at, j.completed_at));
            row.cost_usd = row.billable_minutes as f64 * 0.006;
            store.upsert_job(&row).unwrap();
        }
        store.forget_started().unwrap();
        store
            .upsert_run(&RunRow {
                repo: "o/private".into(),
                run_id,
                run_attempt: 1,
                status: "completed".into(),
                workflow: None,
                created_at: None,
            })
            .unwrap();
    }

    #[test]
    fn stored_doubtful_jobs_are_checked_again_once_and_corrected() {
        let store = Store::open_in_memory().unwrap();
        let mut api = fake("completed");
        api.runs[0].id = 601;
        api.jobs = unstarted_jobs();
        store_as_v020(&store, &api.jobs, 601);
        let since: Date = "2026-12-01".parse().unwrap();
        let end: Date = "2027-01-01".parse().unwrap();
        let total =
            |s: &Store| -> f64 { s.daily_costs(since, end).unwrap().iter().map(|d| d.1).sum() };
        assert!((total(&store) - 12.0 * 0.006).abs() < 1e-9);

        let s1 = collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!((s1.runs_rechecked, s1.runs_skipped), (1, 0));
        assert!((total(&store) - 3.0 * 0.006).abs() < 1e-9);
        assert_eq!(store.refusals(since, end).unwrap().unwrap().count, 2);

        let s2 = collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!((s2.runs_rechecked, s2.runs_skipped), (0, 1));
        assert_eq!(api.job_calls.get(), 1);
    }

    #[test]
    fn a_doubtful_job_github_no_longer_returns_is_not_asked_for_forever() {
        let store = Store::open_in_memory().unwrap();
        let mut api = fake("completed");
        api.runs[0].id = 601;
        store_as_v020(&store, &unstarted_jobs(), 601);
        api.jobs = vec![];
        let since: Date = "2026-12-01".parse().unwrap();
        collect(&api, &store, since, &Prices::default(), now()).unwrap();
        collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!(api.job_calls.get(), 1);
        // Without proof the old figure stays.
        assert!(
            !store
                .daily_costs(since, "2027-01-01".parse().unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rechecks_are_spread_over_several_collects() {
        let store = Store::open_in_memory().unwrap();
        let mut api = fake("completed");
        let template = api.runs[0].clone();
        let n = MAX_RECHECKS + 5;
        api.runs.clear();
        for i in 0..n as i64 {
            api.runs.push(Run {
                id: 700 + i,
                ..template.clone()
            });
            let mut j = unstarted_jobs().remove(0);
            j.id = 9000 + i;
            store_as_v020(&store, &[j], 700 + i);
        }
        api.jobs = vec![];
        let since: Date = "2026-12-01".parse().unwrap();
        let s1 = collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!((s1.runs_rechecked, s1.runs_skipped), (MAX_RECHECKS, 5));
        let s2 = collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!((s2.runs_rechecked, s2.runs_skipped), (5, MAX_RECHECKS));
    }

    #[test]
    fn unfinished_jobs_are_not_counted() {
        let mut page: JobsPage =
            serde_json::from_str(include_str!("../tests/fixtures/github_jobs.json")).unwrap();
        page.jobs[0].status = "in_progress".into();
        assert!(job_row("o/r", None, &page.jobs[0], &Prices::default()).is_none());
    }

    #[test]
    fn collects_only_private_repos_and_is_incremental() {
        let store = Store::open_in_memory().unwrap();
        let api = fake("completed");
        let since: Date = "2026-12-01".parse().unwrap();
        let s1 = collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!(s1.private_scanned, 1);
        assert_eq!(s1.public_repos, 1);
        assert_eq!(s1.jobs_stored, 3);
        assert_eq!(api.job_calls.get(), 1);
        assert!(store.get_meta(COLLECTED_AT_KEY).unwrap().is_some());

        let s2 = collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!(s2.runs_skipped, 1);
        assert_eq!(s2.jobs_stored, 0);
        assert_eq!(
            api.job_calls.get(),
            1,
            "completed run must not be refetched"
        );
        assert_eq!(store.job_count().unwrap(), 3);
    }

    #[test]
    fn unfinished_runs_are_refetched() {
        let store = Store::open_in_memory().unwrap();
        let api = fake("in_progress");
        let since: Date = "2026-12-01".parse().unwrap();
        collect(&api, &store, since, &Prices::default(), now()).unwrap();
        collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!(api.job_calls.get(), 2);
        assert_eq!(
            store.job_count().unwrap(),
            3,
            "upserts keep one row per job"
        );
    }

    fn private(name: &str) -> Repo {
        Repo {
            full_name: name.into(),
            private: true,
            archived: false,
        }
    }

    #[test]
    fn one_failing_repo_does_not_abort_the_collect() {
        let store = Store::open_in_memory().unwrap();
        let mut api = fake("completed");
        api.repos = vec![private("o/bad"), private("o/good")];
        api.fail_repos = vec!["o/bad".into()];
        let since: Date = "2026-12-01".parse().unwrap();
        let s = collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!(s.private_scanned, 2);
        assert_eq!(s.failed.len(), 1);
        assert_eq!(s.failed[0].0, "o/bad");
        assert!(s.failed[0].1.contains("502"));
        assert_eq!(s.jobs_stored, 3, "the healthy repo is stored");
        assert!(store.get_meta(COLLECTED_AT_KEY).unwrap().is_some());
    }

    #[test]
    fn all_repos_failing_is_an_error() {
        let store = Store::open_in_memory().unwrap();
        let mut api = fake("completed");
        api.repos = vec![private("o/a"), private("o/b")];
        api.fail_repos = vec!["o/a".into(), "o/b".into()];
        let since: Date = "2026-12-01".parse().unwrap();
        let err = collect(&api, &store, since, &Prices::default(), now()).unwrap_err();
        assert!(format!("{err:#}").contains("all 2 private repos failed"));
        assert!(store.get_meta(COLLECTED_AT_KEY).unwrap().is_none());
    }

    #[test]
    fn pruning_drops_only_old_cursors_of_missing_files() {
        let store = Store::open_in_memory().unwrap();
        let present =
            std::env::temp_dir().join(format!("agent-meter-prune-{}.jsonl", std::process::id()));
        std::fs::write(&present, "x").unwrap();
        let present = present.to_string_lossy().into_owned();
        let gone = |n: &str| format!("{present}.{n}");
        let day = 86_400_000;
        let set = |key: &str, age_days: i64| {
            let mtime = now().as_millisecond() - age_days * day;
            store
                .set_cursor(
                    key,
                    &FileCursor {
                        size: 1,
                        offset: 1,
                        mtime,
                    },
                )
                .unwrap();
        };
        set(&present, 400);
        set(&gone("old"), 41);
        set(&gone("recent"), 39);
        set("tok:claude:00", 400); // hashed: only the token scan can judge it
        prune(&store, now()).unwrap();
        let kept = |key: &str| store.get_cursor(key).unwrap().is_some();
        assert!(kept(&present), "a file that exists keeps its cursor");
        assert!(!kept(&gone("old")));
        assert!(kept(&gone("recent")));
        assert!(kept("tok:claude:00"));
        std::fs::remove_file(&present).unwrap();
    }

    #[test]
    fn problems_are_kept_per_source_until_the_next_good_collect() {
        let store = Store::open_in_memory().unwrap();
        let names = ["github", "codex"];
        assert!(problems(&store, &names).unwrap().is_empty());
        record_problem(&store, "github", now(), Some("HTTP 502\nsecond line")).unwrap();
        record_problem(&store, "codex", now(), Some("bad \u{1b}[31mred")).unwrap();
        let got = problems(&store, &names).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "github");
        assert_eq!(
            got[0].1,
            Problem {
                at: now(),
                message: "HTTP 502".into()
            }
        );
        assert!(!got[1].1.message.contains('\u{1b}'), "no terminal escapes");
        record_problem(&store, "github", now(), None).unwrap();
        let got = problems(&store, &names).unwrap();
        assert_eq!((got.len(), got[0].0.as_str()), (1, "codex"));
        // A value this build cannot read is ignored, not an error.
        store.set_meta("problem:codex", "garbage").unwrap();
        assert!(problems(&store, &names).unwrap().is_empty());
    }

    #[test]
    fn partial_github_failures_are_a_problem_too() {
        let mut s = Summary {
            private_scanned: 3,
            ..Default::default()
        };
        assert_eq!(s.problem(), None);
        s.failed = vec![("o/bad".into(), "HTTP 502".into())];
        assert_eq!(
            s.problem().as_deref(),
            Some("1 of 3 private repos failed and were skipped; first error: HTTP 502")
        );
    }

    #[test]
    fn collected_at_is_per_source_with_legacy_github_fallback() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(get_collected(&store, "github").unwrap(), None);
        store
            .set_meta(COLLECTED_AT_KEY, "2026-12-18T10:00:00Z")
            .unwrap();
        assert_eq!(
            get_collected(&store, "github").unwrap(),
            Some(now() - jiff::SignedDuration::from_hours(26))
        );
        // The legacy key is only github's.
        assert_eq!(get_collected(&store, "codex").unwrap(), None);
        set_collected(&store, "github", now()).unwrap();
        assert_eq!(get_collected(&store, "github").unwrap(), Some(now()));
        assert_eq!(collected_key("codex"), "collected_at:codex");
    }
}
