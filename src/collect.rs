//! Pull Actions data from GitHub into the local store.

use anyhow::Result;
use chrono::{DateTime, NaiveDate, Utc};

use crate::billing::{self, Prices};
use crate::github::{GithubApi, Job};
use crate::store::{JobRow, RunRow, Store};

pub const COLLECTED_AT_KEY: &str = "github_collected_at";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub private_scanned: usize,
    pub public_repos: usize,
    pub runs_seen: usize,
    pub runs_skipped: usize,
    pub jobs_stored: usize,
}

/// Convert an API job into a stored row; `None` unless it is completed.
pub fn job_row(repo: &str, run_name: Option<&str>, job: &Job, prices: &Prices) -> Option<JobRow> {
    if job.status != "completed" {
        return None;
    }
    let completed = job.completed_at?;
    let runner = billing::classify(&job.labels);
    let minutes = billing::billable_minutes(job.started_at, job.completed_at);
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
        started_at: job
            .started_at
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        completed_at: completed.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        billable_minutes: i64::from(minutes),
        cost_usd: billing::cost(minutes, runner, prices),
        conclusion: job.conclusion.clone(),
    })
}

pub fn collect(
    api: &dyn GithubApi,
    store: &Store,
    since: NaiveDate,
    prices: &Prices,
    now: DateTime<Utc>,
) -> Result<Summary> {
    let seen_at = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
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
                return Err(e);
            }
        }
    }
    store.set_meta(COLLECTED_AT_KEY, &seen_at)?;
    Ok(summary)
}

fn collect_repo(
    api: &dyn GithubApi,
    store: &Store,
    repo: &str,
    since: NaiveDate,
    prices: &Prices,
    summary: &mut Summary,
) -> Result<()> {
    for run in api.runs(repo, since)? {
        summary.runs_seen += 1;
        if store.run_is_done(repo, run.id, run.run_attempt)? {
            summary.runs_skipped += 1;
            continue;
        }
        for job in api.jobs(repo, run.id)? {
            if let Some(row) = job_row(repo, run.name.as_deref(), &job, prices) {
                store.upsert_job(&row)?;
                summary.jobs_stored += 1;
            }
        }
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
    use std::cell::Cell;

    struct Fake {
        repos: Vec<Repo>,
        runs: Vec<Run>,
        jobs: Vec<Job>,
        job_calls: Cell<u32>,
    }

    impl GithubApi for Fake {
        fn repos(&self) -> Result<Vec<Repo>> {
            Ok(self.repos.clone())
        }
        fn runs(&self, _: &str, _: NaiveDate) -> Result<Vec<Run>> {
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

    fn now() -> DateTime<Utc> {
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
        let since: NaiveDate = "2026-12-01".parse().unwrap();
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
        let since: NaiveDate = "2026-12-01".parse().unwrap();
        collect(&api, &store, since, &Prices::default(), now()).unwrap();
        collect(&api, &store, since, &Prices::default(), now()).unwrap();
        assert_eq!(api.job_calls.get(), 2);
        assert_eq!(
            store.job_count().unwrap(),
            3,
            "upserts keep one row per job"
        );
    }
}
