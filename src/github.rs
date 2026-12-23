//! Minimal GitHub REST client for the Actions endpoints agent-meter needs.

use std::cell::Cell;
use std::process::Command;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use jiff::civil::Date;
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};

use crate::secret::Secret;
use crate::time;

const API: &str = "https://api.github.com";
pub const PER_PAGE: usize = 100;
/// GitHub returns at most this many runs when the list is filtered, here by
/// `created` (docs: "List workflow runs for a repository").
pub const RUNS_CAP: usize = 1000;

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Repo {
    pub full_name: String,
    pub private: bool,
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Run {
    pub id: i64,
    #[serde(default = "one")]
    pub run_attempt: i64,
    pub status: String,
    pub name: Option<String>,
    pub path: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Job {
    pub id: i64,
    pub run_id: i64,
    #[serde(default = "one")]
    pub run_attempt: i64,
    pub workflow_name: Option<String>,
    pub name: Option<String>,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<Timestamp>,
    pub completed_at: Option<Timestamp>,
    #[serde(default)]
    pub labels: Vec<String>,
    /// 0 or null when no runner picked the job up.
    pub runner_id: Option<i64>,
    /// Empty or null when no runner picked the job up.
    pub runner_name: Option<String>,
    pub runner_group_name: Option<String>,
    /// Only their number matters.
    pub steps: Option<Vec<IgnoredAny>>,
}

/// How GitHub names its own standard runners ("GitHub Actions 12") and their group.
const GITHUB_RUNNER: &str = "GitHub Actions";

impl Job {
    /// The job ran on the user's own runner: neither the runner nor its group is
    /// GitHub's. Its labels may not say so (`runs-on: my-box`). Without both
    /// names nothing is claimed.
    pub fn on_own_runner(&self) -> bool {
        let foreign = |name: &Option<String>| {
            name.as_deref()
                .is_some_and(|n| !n.is_empty() && !n.starts_with(GITHUB_RUNNER))
        };
        foreign(&self.runner_name) && foreign(&self.runner_group_name)
    }

    /// No runner ever picked the job up: GitHub refused to start it (for
    /// example because the included minutes are used up), or it was skipped or
    /// cancelled in the queue. Such a job still has a start and an end time.
    /// Any trace of a runner or a step means that it ran.
    pub fn never_started(&self) -> bool {
        self.runner_id.unwrap_or(0) == 0
            && self.runner_name.as_deref().unwrap_or("").is_empty()
            && self.steps.as_ref().is_none_or(Vec::is_empty)
    }
}

fn one() -> i64 {
    1
}

#[derive(Deserialize)]
pub struct RunsPage {
    pub workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
pub struct JobsPage {
    pub jobs: Vec<Job>,
}

/// The API rate limit is used up: further requests are pointless.
#[derive(Debug)]
pub struct RateLimited(pub String);

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RateLimited {}

/// What `collect` needs from GitHub; faked in tests.
pub trait GithubApi {
    fn repos(&self) -> Result<Vec<Repo>>;
    fn runs(&self, repo: &str, created_since: Date) -> Result<Vec<Run>>;
    fn jobs(&self, repo: &str, run_id: i64) -> Result<Vec<Job>>;
    /// Number of HTTP requests made so far.
    fn calls(&self) -> u32 {
        0
    }
}

/// Fetch pages until one is shorter than `per_page`.
pub fn paginate<T>(per_page: usize, page: impl FnMut(u32) -> Result<Vec<T>>) -> Result<Vec<T>> {
    paginate_up_to(per_page, usize::MAX, page)
}

/// [`paginate`], but ask for no further page once `max` items have arrived.
fn paginate_up_to<T>(
    per_page: usize,
    max: usize,
    mut page: impl FnMut(u32) -> Result<Vec<T>>,
) -> Result<Vec<T>> {
    let mut all = Vec::new();
    let mut n = 1;
    loop {
        let items = page(n)?;
        let short = items.len() < per_page;
        all.extend(items);
        if short || all.len() >= max {
            return Ok(all);
        }
        n += 1;
    }
}

/// Describe a rate-limit response, or `None` if the response is something else.
pub fn rate_limit_message(
    status: u16,
    remaining: Option<&str>,
    reset: Option<&str>,
) -> Option<String> {
    let limited = status == 429 || (status == 403 && remaining == Some("0"));
    if !limited {
        return None;
    }
    let when = reset
        .and_then(|r| r.parse::<i64>().ok())
        .and_then(|secs| Timestamp::from_second(secs).ok())
        .map(|t| format!("resets at {} UTC", time::utc_date_time(t)))
        .unwrap_or_else(|| "reset time unknown".to_string());
    Some(format!(
        "GitHub API rate limit exceeded ({when}); try again after that"
    ))
}

/// Token from `GH_TOKEN`, `GITHUB_TOKEN`, or `gh auth token`. Never stored.
pub fn token() -> Result<Secret> {
    for var in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(v) = std::env::var(var) {
            let v = v.trim();
            if !v.is_empty() {
                return Ok(Secret::new(v));
            }
        }
    }
    let out = Command::new("gh")
        .args(["auth", "token"])
        .output()
        .context("no GH_TOKEN/GITHUB_TOKEN set and `gh` could not be run; run `gh auth login`")?;
    if !out.status.success() {
        bail!("no GH_TOKEN/GITHUB_TOKEN set and `gh auth token` failed; run `gh auth login`");
    }
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if t.is_empty() {
        bail!("`gh auth token` returned nothing; run `gh auth login`");
    }
    Ok(Secret::new(t))
}

pub struct Client {
    agent: ureq::Agent,
    token: Secret,
    calls: Cell<u32>,
}

impl Client {
    pub fn new(token: Secret) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            agent,
            token,
            calls: Cell::new(0),
        }
    }

    fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T> {
        self.calls.set(self.calls.get() + 1);
        let mut req = self
            .agent
            .get(format!("{API}{path}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "agent-meter")
            .header("Authorization", format!("Bearer {}", self.token.expose()));
        for (k, v) in query {
            req = req.query(k, v);
        }
        let mut resp = req
            .call()
            .with_context(|| format!("request to GitHub failed: GET {path}"))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let header = |name: &str| {
                resp.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            if let Some(msg) = rate_limit_message(
                status,
                header("x-ratelimit-remaining").as_deref(),
                header("x-ratelimit-reset").as_deref(),
            ) {
                return Err(RateLimited(msg).into());
            }
            match status {
                401 => {
                    bail!("GitHub rejected the token (401); run `gh auth login` or check GH_TOKEN")
                }
                403 => bail!(
                    "GitHub denied access (403) to GET {path}; the token may lack the `repo` scope"
                ),
                404 => bail!("GitHub returned 404 for GET {path} (no access, or Actions disabled)"),
                _ => bail!("GitHub returned HTTP {status} for GET {path}"),
            }
        }
        resp.body_mut()
            .read_json::<T>()
            .with_context(|| format!("unexpected response body for GET {path}"))
    }
}

impl GithubApi for Client {
    fn repos(&self) -> Result<Vec<Repo>> {
        paginate(PER_PAGE, |page| {
            self.get::<Vec<Repo>>(
                "/user/repos",
                &[
                    ("affiliation", "owner".into()),
                    ("per_page", PER_PAGE.to_string()),
                    ("page", page.to_string()),
                ],
            )
        })
    }

    fn runs(&self, repo: &str, created_since: Date) -> Result<Vec<Run>> {
        paginate_up_to(PER_PAGE, RUNS_CAP, |page| {
            Ok(self
                .get::<RunsPage>(
                    &format!("/repos/{repo}/actions/runs"),
                    &[
                        ("created", format!(">={}", time::day_key(created_since))),
                        ("per_page", PER_PAGE.to_string()),
                        ("page", page.to_string()),
                    ],
                )?
                .workflow_runs)
        })
    }

    fn jobs(&self, repo: &str, run_id: i64) -> Result<Vec<Job>> {
        paginate(PER_PAGE, |page| {
            Ok(self
                .get::<JobsPage>(
                    &format!("/repos/{repo}/actions/runs/{run_id}/jobs"),
                    &[
                        ("filter", "all".into()),
                        ("per_page", PER_PAGE.to_string()),
                        ("page", page.to_string()),
                    ],
                )?
                .jobs)
        })
    }

    fn calls(&self) -> u32 {
        self.calls.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jobs_fixture() {
        let page: JobsPage =
            serde_json::from_str(include_str!("../tests/fixtures/github_jobs.json")).unwrap();
        assert_eq!(page.jobs.len(), 3);
        assert_eq!(page.jobs[0].id, 1001);
        assert_eq!(page.jobs[0].labels, vec!["ubuntu-latest"]);
        assert_eq!(page.jobs[1].conclusion.as_deref(), Some("cancelled"));
        assert!(page.jobs[2].started_at.is_some());
    }

    #[test]
    fn parses_runs_fixture() {
        let page: RunsPage =
            serde_json::from_str(include_str!("../tests/fixtures/github_runs.json")).unwrap();
        assert_eq!(page.workflow_runs.len(), 2);
        assert_eq!(page.workflow_runs[1].run_attempt, 2);
        assert_eq!(page.workflow_runs[1].name, None);
    }

    #[test]
    fn parses_repos_fixture() {
        let repos: Vec<Repo> =
            serde_json::from_str(include_str!("../tests/fixtures/github_repos.json")).unwrap();
        assert_eq!(repos.len(), 3);
        assert!(repos[0].private && !repos[1].private && repos[2].archived);
    }

    #[test]
    fn job_defaults_when_fields_missing() {
        let j: Job = serde_json::from_str(r#"{"id":1,"run_id":2,"status":"queued"}"#).unwrap();
        assert_eq!(j.run_attempt, 1);
        assert!(j.labels.is_empty() && j.started_at.is_none());
    }

    #[test]
    fn a_job_without_runner_and_steps_never_started() {
        let page: JobsPage =
            serde_json::from_str(include_str!("../tests/fixtures/github_jobs_unstarted.json"))
                .unwrap();
        let got: Vec<bool> = page.jobs.iter().map(Job::never_started).collect();
        // Any trace of a runner or a step means the job did run.
        assert_eq!(got, vec![true, true, true, false, false]);
        let named: Job = serde_json::from_str(
            r#"{"id":1,"run_id":2,"status":"completed","runner_id":0,"runner_name":"r","steps":[]}"#,
        )
        .unwrap();
        assert!(!named.never_started());
    }

    #[test]
    fn pagination_stops_on_short_page() {
        let mut calls = 0;
        let all = paginate(2, |p| {
            calls += 1;
            Ok(match p {
                1 => vec![1, 2],
                2 => vec![3, 4],
                _ => vec![5],
            })
        })
        .unwrap();
        assert_eq!(all, vec![1, 2, 3, 4, 5]);
        assert_eq!(calls, 3);
    }

    #[test]
    fn pagination_stops_at_the_cap() {
        let mut calls = 0;
        let all = paginate_up_to(2, 4, |_| {
            calls += 1;
            Ok(vec![0, 0])
        })
        .unwrap();
        assert_eq!((all.len(), calls), (4, 2));
    }

    #[test]
    fn pagination_empty_first_page() {
        let all: Vec<i32> = paginate(2, |_| Ok(vec![])).unwrap();
        assert!(all.is_empty());
    }

    #[test]
    fn rate_limit_detection() {
        let m = rate_limit_message(403, Some("0"), Some("1798800000")).unwrap();
        assert!(m.contains("rate limit") && m.contains("2027-01-01"), "{m}");
        assert!(
            rate_limit_message(429, None, None)
                .unwrap()
                .contains("unknown")
        );
        assert!(rate_limit_message(403, Some("42"), None).is_none());
        assert!(rate_limit_message(500, Some("0"), None).is_none());
    }
}
