//! SQLite persistence. All writes are idempotent upserts.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use jiff::Timestamp;
use jiff::civil::Date;
use rusqlite::{Connection, OptionalExtension, params};

use crate::time;

/// Only raised for changes an older build could not live with: an older build
/// refuses to open a newer version. New nullable columns are added in
/// `add_missing_columns` instead.
const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS repos (
    full_name TEXT PRIMARY KEY,
    private   INTEGER NOT NULL,
    archived  INTEGER NOT NULL,
    seen_at   TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS runs (
    repo        TEXT NOT NULL,
    run_id      INTEGER NOT NULL,
    run_attempt INTEGER NOT NULL,
    status      TEXT NOT NULL,
    workflow    TEXT,
    created_at  TEXT,
    PRIMARY KEY (repo, run_id)
);
CREATE TABLE IF NOT EXISTS jobs (
    job_id           INTEGER NOT NULL,
    run_attempt      INTEGER NOT NULL,
    repo             TEXT NOT NULL,
    run_id           INTEGER NOT NULL,
    workflow         TEXT,
    os               TEXT NOT NULL,
    free             INTEGER NOT NULL,
    started_at       TEXT,
    completed_at     TEXT NOT NULL,
    billable_minutes INTEGER NOT NULL,
    cost_usd         REAL NOT NULL,
    conclusion       TEXT,
    started          INTEGER,
    PRIMARY KEY (job_id, run_attempt)
);
CREATE INDEX IF NOT EXISTS jobs_completed ON jobs (completed_at);
CREATE TABLE IF NOT EXISTS file_cursors (
    path   TEXT PRIMARY KEY,
    size   INTEGER NOT NULL,
    offset INTEGER NOT NULL,
    mtime  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS limit_snapshots (
    source      TEXT NOT NULL,
    window      TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    used_pct    REAL NOT NULL,
    resets_at   TEXT,
    PRIMARY KEY (source, window, observed_at)
);
CREATE TABLE IF NOT EXISTS activity (
    source        TEXT NOT NULL,
    day           TEXT NOT NULL,
    conversations INTEGER NOT NULL,
    steps         INTEGER NOT NULL,
    PRIMARY KEY (source, day)
);
CREATE TABLE IF NOT EXISTS token_usage (
    source      TEXT NOT NULL,
    day         TEXT NOT NULL,
    model       TEXT NOT NULL,
    input       INTEGER NOT NULL,
    output      INTEGER NOT NULL,
    cache_write INTEGER NOT NULL,
    cache_read  INTEGER NOT NULL,
    PRIMARY KEY (source, day, model)
);
CREATE TABLE IF NOT EXISTS token_seen (
    key INTEGER PRIMARY KEY,
    day TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS token_files (
    key   TEXT PRIMARY KEY,
    model TEXT NOT NULL
);
";

/// How far a log file has been read (`mtime` in milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileCursor {
    pub size: i64,
    pub offset: i64,
    pub mtime: i64,
}

/// One stored observation of a usage-limit window (times are RFC 3339 UTC).
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub window: String,
    pub observed_at: String,
    pub used_pct: f64,
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRow {
    pub repo: String,
    pub run_id: i64,
    pub run_attempt: i64,
    pub status: String,
    pub workflow: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobRow {
    pub job_id: i64,
    pub run_attempt: i64,
    pub repo: String,
    pub run_id: i64,
    pub workflow: Option<String>,
    pub os: String,
    pub free: bool,
    pub started_at: Option<String>,
    pub completed_at: String,
    pub billable_minutes: i64,
    pub cost_usd: f64,
    pub conclusion: Option<String>,
    /// A runner picked the job up. In the table NULL means "not known": the row
    /// was written by v0.2.0 or older, which billed every job.
    pub started: bool,
}

/// Jobs GitHub failed without ever giving them one of its own runners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusals {
    pub count: i64,
    /// When the last refused job should have started.
    pub last: Timestamp,
    /// Different runs with a refusal since a job last started on a
    /// GitHub-hosted runner; 0 when jobs start normally again.
    pub runs_since_start: i64,
}

/// A row that v0.2.0 may have got wrong. Either nothing is known about its
/// runner and it was billed or may be a refusal (a successful job certainly
/// started), or v0.2.0 billed a job already known not to have started.
const DOUBTFUL: &str = "free = 0 AND (
    (started IS NULL AND (conclusion = 'failure'
        OR (billable_minutes > 0 AND conclusion IS NOT 'success')))
    OR (started = 0 AND billable_minutes > 0))";

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating database directory {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        let have: Option<i64> = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
            .optional()?
            .flatten();
        match have {
            None => {
                conn.execute(
                    "INSERT INTO schema_version (version) VALUES (?1)",
                    [SCHEMA_VERSION],
                )?;
            }
            Some(v) if v > SCHEMA_VERSION => {
                anyhow::bail!("database schema version {v} is newer than this build supports")
            }
            Some(_) => {}
        }
        add_missing_columns(&conn)?;
        Ok(Self { conn })
    }

    pub fn begin(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN")?;
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    pub fn rollback(&self) {
        let _ = self.conn.execute_batch("ROLLBACK");
    }

    pub fn upsert_repo(
        &self,
        full_name: &str,
        private: bool,
        archived: bool,
        seen_at: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repos (full_name, private, archived, seen_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(full_name) DO UPDATE SET
               private = excluded.private, archived = excluded.archived, seen_at = excluded.seen_at",
            params![full_name, private, archived, seen_at],
        )?;
        Ok(())
    }

    pub fn upsert_run(&self, r: &RunRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO runs (repo, run_id, run_attempt, status, workflow, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(repo, run_id) DO UPDATE SET
               run_attempt = excluded.run_attempt, status = excluded.status,
               workflow = excluded.workflow, created_at = excluded.created_at",
            params![
                r.repo,
                r.run_id,
                r.run_attempt,
                r.status,
                r.workflow,
                r.created_at
            ],
        )?;
        Ok(())
    }

    /// True when the stored run is completed and at the same attempt, so its
    /// jobs need not be fetched again.
    pub fn run_is_done(&self, repo: &str, run_id: i64, attempt: i64) -> Result<bool> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT run_attempt, status FROM runs WHERE repo = ?1 AND run_id = ?2",
                params![repo, run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(matches!(row, Some((a, s)) if a == attempt && s == "completed"))
    }

    pub fn run_is_known(&self, repo: &str, run_id: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM runs WHERE repo = ?1 AND run_id = ?2)",
            params![repo, run_id],
            |r| r.get(0),
        )?)
    }

    pub fn upsert_job(&self, j: &JobRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO jobs (job_id, run_attempt, repo, run_id, workflow, os, free, started_at,
                               completed_at, billable_minutes, cost_usd, conclusion, started)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(job_id, run_attempt) DO UPDATE SET
               repo = excluded.repo, run_id = excluded.run_id, workflow = excluded.workflow,
               os = excluded.os, free = excluded.free, started_at = excluded.started_at,
               completed_at = excluded.completed_at, billable_minutes = excluded.billable_minutes,
               cost_usd = excluded.cost_usd, conclusion = excluded.conclusion,
               started = excluded.started",
            params![
                j.job_id,
                j.run_attempt,
                j.repo,
                j.run_id,
                j.workflow,
                j.os,
                j.free,
                j.started_at,
                j.completed_at,
                j.billable_minutes,
                j.cost_usd,
                j.conclusion,
                j.started
            ],
        )?;
        Ok(())
    }

    /// True when a run has older rows that may be billed by mistake.
    pub fn run_has_doubtful_jobs(&self, repo: &str, run_id: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(&format!(
                "SELECT EXISTS (SELECT 1 FROM jobs WHERE repo = ?1 AND run_id = ?2 AND {DOUBTFUL})"
            ))?
            .query_row(params![repo, run_id], |r| r.get(0))?)
    }

    /// Accept the stored cost of the doubtful jobs GitHub no longer reports, so
    /// that the run is not fetched again and again.
    pub fn settle_doubtful_jobs(&self, repo: &str, run_id: i64) -> Result<()> {
        self.conn.execute(
            &format!("UPDATE jobs SET started = 1 WHERE repo = ?1 AND run_id = ?2 AND {DOUBTFUL}"),
            params![repo, run_id],
        )?;
        Ok(())
    }

    /// Jobs GitHub refused to start in `[start, end)`; `None` when there were none.
    pub fn refusals(&self, start: Date, end: Date) -> Result<Option<Refusals>> {
        const REFUSED: &str = "started = 0 AND free = 0 AND conclusion = 'failure'
             AND substr(completed_at, 1, 10) >= ?1 AND substr(completed_at, 1, 10) < ?2";
        let (start, end) = (time::day_key(start), time::day_key(end));
        let (count, last): (i64, Option<String>) = self.conn.query_row(
            &format!(
                "SELECT COUNT(*), MAX(COALESCE(started_at, completed_at)) FROM jobs WHERE {REFUSED}"
            ),
            params![start, end],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let Some(last) = last else {
            return Ok(None);
        };
        // Start is compared with start: GitHub may give up on a job only after
        // minutes, while others start.
        let runs_since_start = self.conn.query_row(
            &format!(
                "SELECT COUNT(DISTINCT run_id) FROM jobs
                 WHERE {REFUSED} AND COALESCE(started_at, completed_at) > COALESCE((
                     SELECT MAX(started_at) FROM jobs WHERE free = 0
                       AND (started = 1 OR (started IS NULL AND conclusion = 'success'))), '')"
            ),
            params![start, end],
            |r| r.get(0),
        )?;
        Ok(Some(Refusals {
            count,
            last: time::parse_stored(&last).context("bad time in jobs table")?,
            runs_since_start,
        }))
    }

    /// Make every job row look like one written by v0.2.0.
    #[cfg(test)]
    pub fn forget_started(&self) -> Result<()> {
        self.conn.execute("UPDATE jobs SET started = NULL", [])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn job_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))?)
    }

    pub fn repo_count(&self, private: bool) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM repos WHERE private = ?1",
            [private],
            |r| r.get(0),
        )?)
    }

    /// Cost per repository for jobs completed in `[start, end)`, biggest first.
    pub fn repo_costs(&self, start: Date, end: Date) -> Result<Vec<(String, f64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT repo, SUM(cost_usd) AS c FROM jobs
             WHERE substr(completed_at, 1, 10) >= ?1 AND substr(completed_at, 1, 10) < ?2
             GROUP BY repo HAVING c > 0 ORDER BY c DESC, repo",
        )?;
        let rows = stmt.query_map(params![time::day_key(start), time::day_key(end)], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Cost per UTC day for jobs completed in `[start, end)`.
    pub fn daily_costs(&self, start: Date, end: Date) -> Result<Vec<(Date, f64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT substr(completed_at, 1, 10) AS d, SUM(cost_usd) FROM jobs
             WHERE d >= ?1 AND d < ?2 GROUP BY d ORDER BY d",
        )?;
        let rows = stmt.query_map(params![time::day_key(start), time::day_key(end)], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (d, c) = row?;
            out.push((time::parse_day(&d).context("bad date in jobs table")?, c));
        }
        Ok(out)
    }

    pub fn get_cursor(&self, path: &str) -> Result<Option<FileCursor>> {
        Ok(self
            .conn
            .query_row(
                "SELECT size, offset, mtime FROM file_cursors WHERE path = ?1",
                [path],
                |r| {
                    Ok(FileCursor {
                        size: r.get(0)?,
                        offset: r.get(1)?,
                        mtime: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn set_cursor(&self, path: &str, c: &FileCursor) -> Result<()> {
        self.conn.execute(
            "INSERT INTO file_cursors (path, size, offset, mtime) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(path) DO UPDATE SET
               size = excluded.size, offset = excluded.offset, mtime = excluded.mtime",
            params![path, c.size, c.offset, c.mtime],
        )?;
        Ok(())
    }

    /// The newest stored snapshot of a window strictly before `observed_at`.
    pub fn snapshot_before(
        &self,
        source: &str,
        window: &str,
        observed_at: &str,
    ) -> Result<Option<Snapshot>> {
        Ok(self
            .conn
            .query_row(
                "SELECT window, observed_at, used_pct, resets_at FROM limit_snapshots
                 WHERE source = ?1 AND window = ?2 AND observed_at < ?3
                 ORDER BY observed_at DESC LIMIT 1",
                params![source, window, observed_at],
                snapshot_from_row,
            )
            .optional()?)
    }

    /// Returns true when a row was added (false when the key already existed).
    pub fn insert_snapshot(&self, source: &str, s: &Snapshot) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO limit_snapshots (source, window, observed_at, used_pct, resets_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![source, s.window, s.observed_at, s.used_pct, s.resets_at],
        )?;
        Ok(n > 0)
    }

    /// Move a stored snapshot to a later observation of the same value. Does
    /// nothing when there already is a snapshot at that time.
    pub fn move_snapshot(&self, source: &str, from: &str, to: &Snapshot) -> Result<()> {
        self.conn.execute(
            "UPDATE OR IGNORE limit_snapshots SET observed_at = ?4, resets_at = ?5
             WHERE source = ?1 AND window = ?2 AND observed_at = ?3",
            params![source, to.window, from, to.observed_at, to.resets_at],
        )?;
        Ok(())
    }

    /// Drop snapshots observed before `cutoff`, except the newest one of every
    /// window (it is the current value, however old). Returns rows removed.
    pub fn prune_snapshots(&self, cutoff: &str) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM limit_snapshots AS old WHERE observed_at < ?1 AND EXISTS (
                 SELECT 1 FROM limit_snapshots newer
                 WHERE newer.source = old.source AND newer.window = old.window
                   AND newer.observed_at > old.observed_at)",
            [cutoff],
        )?)
    }

    /// Keys of the cursors of files last modified before `mtime` (ms).
    pub fn cursors_before(&self, mtime: i64) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM file_cursors WHERE mtime < ?1")?;
        let rows = stmt.query_map([mtime], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget a file: its cursor and the model remembered for it.
    pub fn delete_cursor(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM file_cursors WHERE path = ?1", [key])?;
        self.conn
            .execute("DELETE FROM token_files WHERE key = ?1", [key])?;
        Ok(())
    }

    /// The newest snapshot of every window of a source.
    pub fn latest_snapshots(&self, source: &str) -> Result<Vec<Snapshot>> {
        let mut stmt = self.conn.prepare(
            "SELECT window, observed_at, used_pct, resets_at FROM limit_snapshots s
             WHERE source = ?1 AND observed_at = (
                 SELECT MAX(observed_at) FROM limit_snapshots
                 WHERE source = s.source AND window = s.window)
             ORDER BY window",
        )?;
        let rows = stmt.query_map([source], snapshot_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn snapshot_count(&self, source: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM limit_snapshots WHERE source = ?1",
            [source],
            |r| r.get(0),
        )?)
    }

    /// Replace the activity rows of `source` from `from_day` on with `days`
    /// (day, conversations, steps), in one transaction.
    pub fn replace_activity(
        &self,
        source: &str,
        from_day: Date,
        days: &[(Date, i64, i64)],
    ) -> Result<()> {
        self.begin()?;
        let result = (|| -> Result<()> {
            self.conn.execute(
                "DELETE FROM activity WHERE source = ?1 AND day >= ?2",
                params![source, time::day_key(from_day)],
            )?;
            for (day, conversations, steps) in days {
                self.conn.execute(
                    "INSERT INTO activity (source, day, conversations, steps)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(source, day) DO UPDATE SET
                       conversations = excluded.conversations, steps = excluded.steps",
                    params![source, time::day_key(*day), conversations, steps],
                )?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => self.commit(),
            Err(e) => {
                self.rollback();
                Err(e)
            }
        }
    }

    /// Activity rows for days in `[from, to]`, oldest first.
    pub fn activity_range(
        &self,
        source: &str,
        from: Date,
        to: Date,
    ) -> Result<Vec<(Date, i64, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT day, conversations, steps FROM activity
             WHERE source = ?1 AND day >= ?2 AND day <= ?3 ORDER BY day",
        )?;
        let rows = stmt.query_map(
            params![source, time::day_key(from), time::day_key(to)],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (d, c, s) = row?;
            out.push((time::parse_day(&d).context("bad day in activity")?, c, s));
        }
        Ok(out)
    }

    /// Add to the totals of (source, day, model). Call inside the transaction
    /// that advances the file cursor, so a crash cannot count twice.
    pub fn add_tokens(
        &self,
        source: &str,
        day: &str,
        model: &str,
        c: &crate::tokens::Counts,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO token_usage (source, day, model, input, output, cache_write, cache_read)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(source, day, model) DO UPDATE SET
               input = input + excluded.input, output = output + excluded.output,
               cache_write = cache_write + excluded.cache_write,
               cache_read = cache_read + excluded.cache_read",
            params![
                source,
                day,
                model,
                c.input as i64,
                c.output as i64,
                c.cache_write as i64,
                c.cache_read as i64
            ],
        )?;
        Ok(())
    }

    /// Totals per model for days in `[from, to]` (RFC 3339 dates).
    pub fn token_totals(
        &self,
        source: &str,
        from: &str,
        to: &str,
    ) -> Result<Vec<(String, crate::tokens::Counts)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT model, SUM(input), SUM(output), SUM(cache_write), SUM(cache_read)
             FROM token_usage WHERE source = ?1 AND day >= ?2 AND day <= ?3
             GROUP BY model ORDER BY model",
        )?;
        let rows = stmt.query_map(params![source, from, to], |r| {
            Ok((
                r.get::<_, String>(0)?,
                crate::tokens::Counts {
                    input: r.get::<_, i64>(1)?.max(0) as u64,
                    output: r.get::<_, i64>(2)?.max(0) as u64,
                    cache_write: r.get::<_, i64>(3)?.max(0) as u64,
                    cache_read: r.get::<_, i64>(4)?.max(0) as u64,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Remember a usage record by its hashed key. Returns false when it was
    /// already counted (the same message written on several lines or files).
    pub fn claim_token_record(&self, key: i64, day: &str) -> Result<bool> {
        let n = self
            .conn
            .prepare_cached("INSERT OR IGNORE INTO token_seen (key, day) VALUES (?1, ?2)")?
            .execute(params![key, day])?;
        Ok(n > 0)
    }

    /// The model of the latest `turn_context` seen in a file (Codex).
    pub fn token_model(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT model FROM token_files WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_token_model(&self, key: &str, model: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO token_files (key, model) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET model = excluded.model",
            params![key, model],
        )?;
        Ok(())
    }

    /// Drop token rows and de-duplication keys for days before `cutoff`.
    pub fn prune_tokens(&self, cutoff: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM token_usage WHERE day < ?1", [cutoff])?;
        self.conn
            .execute("DELETE FROM token_seen WHERE day < ?1", [cutoff])?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Remove a key; returns whether it existed.
    pub fn delete_meta(&self, key: &str) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM meta WHERE key = ?1", [key])?;
        Ok(n > 0)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }
}

/// Columns added after v0.2.0. They are nullable and older builds name the
/// columns they write, so a migrated database still works with v0.2.0.
fn add_missing_columns(conn: &Connection) -> Result<()> {
    let has_started = || -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'started')",
            [],
            |r| r.get(0),
        )?)
    };
    if has_started()? {
        return Ok(());
    }
    // Look again under the write lock: another process may have just done it.
    conn.execute_batch("BEGIN IMMEDIATE")
        .context("locking the database to upgrade it")?;
    let done = has_started().and_then(|there| {
        if !there {
            conn.execute_batch("ALTER TABLE jobs ADD COLUMN started INTEGER")?;
        }
        Ok(conn.execute_batch("COMMIT")?)
    });
    if done.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    done.context("upgrading the database")
}

fn snapshot_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Snapshot> {
    Ok(Snapshot {
        window: r.get(0)?,
        observed_at: r.get(1)?,
        used_pct: r.get(2)?,
        resets_at: r.get(3)?,
    })
}

/// Database path: `--db` flag, else `AGENT_METER_DB`, else `~/.agent-meter/agent-meter.db`.
pub fn resolve_db_path(flag: Option<PathBuf>, env: Option<std::ffi::OsString>) -> Result<PathBuf> {
    if let Some(p) = flag {
        return Ok(p);
    }
    if let Some(p) = env.filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let dirs = directories::BaseDirs::new().context("cannot determine the home directory")?;
    Ok(dirs.home_dir().join(".agent-meter").join("agent-meter.db"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: i64, attempt: i64, repo: &str, day: &str, cost: f64) -> JobRow {
        JobRow {
            job_id: id,
            run_attempt: attempt,
            repo: repo.into(),
            run_id: 1,
            workflow: Some("CI".into()),
            os: "linux".into(),
            free: false,
            started_at: Some(format!("{day}T10:00:00Z")),
            completed_at: format!("{day}T10:05:00Z"),
            billable_minutes: 5,
            cost_usd: cost,
            conclusion: Some("success".into()),
            started: true,
        }
    }

    /// The `jobs` and `runs` tables exactly as v0.2.0 created them.
    const V020_TABLES: &str = "
        CREATE TABLE schema_version (version INTEGER NOT NULL);
        INSERT INTO schema_version (version) VALUES (1);
        CREATE TABLE runs (
            repo TEXT NOT NULL, run_id INTEGER NOT NULL, run_attempt INTEGER NOT NULL,
            status TEXT NOT NULL, workflow TEXT, created_at TEXT, PRIMARY KEY (repo, run_id));
        CREATE TABLE jobs (
            job_id INTEGER NOT NULL, run_attempt INTEGER NOT NULL, repo TEXT NOT NULL,
            run_id INTEGER NOT NULL, workflow TEXT, os TEXT NOT NULL, free INTEGER NOT NULL,
            started_at TEXT, completed_at TEXT NOT NULL, billable_minutes INTEGER NOT NULL,
            cost_usd REAL NOT NULL, conclusion TEXT, PRIMARY KEY (job_id, run_attempt));";
    /// The statement v0.2.0 stores a job with.
    const V020_INSERT_JOB: &str = "
        INSERT INTO jobs (job_id, run_attempt, repo, run_id, workflow, os, free, started_at,
                          completed_at, billable_minutes, cost_usd, conclusion)
        VALUES (?1, 1, 'o/a', ?2, 'CI', 'linux', ?3, '2026-12-18T10:00:00Z',
                '2026-12-18T10:00:03Z', ?4, ?5, ?6)";

    fn old_db(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("agent-meter-old-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(V020_TABLES).unwrap();
        // (job, run, free, minutes, cost, conclusion)
        for (job, run, free, min, cost, end) in [
            (1, 10, false, 1, 0.006, "failure"),
            (2, 11, false, 1, 0.006, "success"),
            (3, 12, false, 0, 0.0, "skipped"),
            (4, 13, true, 1, 0.0, "failure"),
            (5, 14, false, 7, 0.042, "cancelled"),
            // Refused within one second: free already, but still a refusal.
            (6, 15, false, 0, 0.0, "failure"),
        ] {
            conn.execute(V020_INSERT_JOB, params![job, run, free, min, cost, end])
                .unwrap();
        }
        path
    }

    #[test]
    fn a_v020_database_opens_keeps_its_rows_and_marks_doubtful_jobs() {
        let path = old_db("migrate");
        let (start, end) = (d("2026-12-01"), d("2027-01-01"));
        // Opening twice: the migration runs once and is a no-op afterwards.
        for _ in 0..2 {
            let s = Store::open(&path).unwrap();
            assert_eq!(s.job_count().unwrap(), 6);
            let costs = s.repo_costs(start, end).unwrap();
            assert!((costs[0].1 - 0.054).abs() < 1e-9, "{costs:?}");
            // Nothing is guessed: an old row is not called refused.
            assert_eq!(s.refusals(start, end).unwrap(), None);
            // Only billed, unsuccessful jobs on paid runners need another look.
            let doubtful: Vec<i64> = (10..=15)
                .filter(|run| s.run_has_doubtful_jobs("o/a", *run).unwrap())
                .collect();
            assert_eq!(doubtful, vec![10, 14, 15]);
            assert!(!s.run_has_doubtful_jobs("o/b", 10).unwrap());
        }
        let s = Store::open(&path).unwrap();
        s.settle_doubtful_jobs("o/a", 10).unwrap();
        assert!(!s.run_has_doubtful_jobs("o/a", 10).unwrap());
        assert!(s.run_has_doubtful_jobs("o/a", 14).unwrap());
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn v020_can_still_write_to_a_migrated_database() {
        let path = old_db("back");
        drop(Store::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.execute(V020_INSERT_JOB, params![9, 19, false, 1, 0.006, "failure"])
            .unwrap();
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1, "v0.2.0 refuses to open a newer version");
        drop(conn);
        let s = Store::open(&path).unwrap();
        assert!(s.run_has_doubtful_jobs("o/a", 19).unwrap());
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_job_billed_again_by_v020_is_doubtful() {
        let s = Store::open_in_memory().unwrap();
        let mut j = job(1, 1, "o/a", "2026-12-18", 0.0);
        (j.started, j.billable_minutes) = (false, 0);
        s.upsert_job(&j).unwrap();
        assert!(!s.run_has_doubtful_jobs("o/a", 1).unwrap());
        // v0.2.0 updates the cost but does not know the `started` column.
        s.conn
            .execute("UPDATE jobs SET billable_minutes = 1, cost_usd = 0.006", [])
            .unwrap();
        assert!(s.run_has_doubtful_jobs("o/a", 1).unwrap());
    }

    #[test]
    fn refusals_are_current_until_a_later_job_starts() {
        let s = Store::open_in_memory().unwrap();
        let (start, end) = (d("2026-12-01"), d("2027-01-01"));
        let refused = |id, at: &str| JobRow {
            started: false,
            started_at: Some(at.into()),
            completed_at: at.into(),
            billable_minutes: 0,
            cost_usd: 0.0,
            conclusion: Some("failure".into()),
            ..job(id, 1, "o/a", "2026-12-18", 0.0)
        };
        s.upsert_job(&job(1, 1, "o/a", "2026-12-17", 0.03)).unwrap();
        assert_eq!(s.refusals(start, end).unwrap(), None);
        // Skipped and queue-cancelled jobs, and self-hosted runners, are not refusals.
        for (id, conclusion, free) in [
            (2, "skipped", false),
            (3, "cancelled", false),
            (4, "failure", true),
        ] {
            s.upsert_job(&JobRow {
                conclusion: Some(conclusion.into()),
                free,
                ..refused(id, "2026-12-18T09:00:00Z")
            })
            .unwrap();
        }
        assert_eq!(s.refusals(start, end).unwrap(), None);

        s.upsert_job(&refused(5, "2026-12-18T10:00:00Z")).unwrap();
        s.upsert_job(&refused(6, "2026-12-18T11:00:00Z")).unwrap();
        let want = |runs_since_start| {
            Some(Refusals {
                count: 2,
                last: "2026-12-18T11:00:00Z".parse().unwrap(),
                runs_since_start,
            })
        };
        assert_eq!(s.refusals(start, end).unwrap(), want(1));
        // A self-hosted job says nothing about GitHub's own runners.
        s.upsert_job(&JobRow {
            free: true,
            ..job(7, 1, "o/a", "2026-12-19", 0.0)
        })
        .unwrap();
        assert_eq!(s.refusals(start, end).unwrap(), want(1));
        s.upsert_job(&job(8, 1, "o/b", "2026-12-19", 0.03)).unwrap();
        assert_eq!(s.refusals(start, end).unwrap(), want(0));
        // Refusals in different runs are counted from the last normal start.
        for (id, run) in [(9, 91), (10, 91), (11, 92)] {
            s.upsert_job(&JobRow {
                run_id: run,
                ..refused(id, "2026-12-20T09:00:00Z")
            })
            .unwrap();
        }
        let r = s.refusals(start, end).unwrap().unwrap();
        assert_eq!((r.count, r.runs_since_start), (5, 2));
        // The next cycle starts clean.
        assert_eq!(s.refusals(end, d("2027-02-01")).unwrap(), None);
    }

    fn d(s: &str) -> Date {
        s.parse().unwrap()
    }

    #[test]
    fn a_job_that_started_while_another_waited_in_vain_ends_the_block() {
        let s = Store::open_in_memory().unwrap();
        // GitHub gave up at 10:15 on a job from 10:00; at 10:05 one started.
        s.upsert_job(&JobRow {
            started: false,
            started_at: Some("2026-12-18T10:00:00Z".into()),
            completed_at: "2026-12-18T10:15:00Z".into(),
            conclusion: Some("failure".into()),
            ..job(1, 1, "o/a", "2026-12-18", 0.0)
        })
        .unwrap();
        s.upsert_job(&JobRow {
            started_at: Some("2026-12-18T10:05:00Z".into()),
            ..job(2, 1, "o/a", "2026-12-18", 0.03)
        })
        .unwrap();
        let r = s.refusals(d("2026-12-01"), d("2027-01-01")).unwrap();
        assert_eq!(r.unwrap().runs_since_start, 0);
    }

    #[test]
    fn same_job_twice_keeps_one_row_and_updates() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_job(&job(1, 1, "a/b", "2026-12-03", 0.03)).unwrap();
        s.upsert_job(&job(1, 1, "a/b", "2026-12-03", 0.06)).unwrap();
        assert_eq!(s.job_count().unwrap(), 1);
        let costs = s.repo_costs(d("2026-12-01"), d("2027-01-01")).unwrap();
        assert_eq!(costs, vec![("a/b".to_string(), 0.06)]);
    }

    #[test]
    fn rerun_attempt_adds_a_row() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_job(&job(1, 1, "a/b", "2026-12-03", 0.03)).unwrap();
        s.upsert_job(&job(1, 2, "a/b", "2026-12-04", 0.03)).unwrap();
        assert_eq!(s.job_count().unwrap(), 2);
    }

    #[test]
    fn costs_are_filtered_by_cycle_and_grouped() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_job(&job(1, 1, "a/b", "2026-11-30", 1.0)).unwrap();
        s.upsert_job(&job(2, 1, "a/b", "2026-12-01", 0.5)).unwrap();
        s.upsert_job(&job(3, 1, "a/c", "2026-12-01", 0.25)).unwrap();
        s.upsert_job(&job(4, 1, "a/b", "2026-12-02", 0.5)).unwrap();
        s.upsert_job(&job(5, 1, "a/b", "2027-01-01", 9.0)).unwrap();
        let (start, end) = (d("2026-12-01"), d("2027-01-01"));
        assert_eq!(
            s.repo_costs(start, end).unwrap(),
            vec![("a/b".to_string(), 1.0), ("a/c".to_string(), 0.25)]
        );
        assert_eq!(
            s.daily_costs(start, end).unwrap(),
            vec![(d("2026-12-01"), 0.75), (d("2026-12-02"), 0.5)]
        );
    }

    #[test]
    fn run_done_only_when_completed_at_same_attempt() {
        let s = Store::open_in_memory().unwrap();
        let mut r = RunRow {
            repo: "a/b".into(),
            run_id: 7,
            run_attempt: 1,
            status: "in_progress".into(),
            workflow: None,
            created_at: None,
        };
        assert!(!s.run_is_done("a/b", 7, 1).unwrap());
        s.upsert_run(&r).unwrap();
        assert!(!s.run_is_done("a/b", 7, 1).unwrap());
        r.status = "completed".into();
        s.upsert_run(&r).unwrap();
        assert!(s.run_is_done("a/b", 7, 1).unwrap());
        assert!(!s.run_is_done("a/b", 7, 2).unwrap());
    }

    #[test]
    fn repos_and_meta_upsert() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_repo("a/b", true, false, "t1").unwrap();
        s.upsert_repo("a/b", true, false, "t2").unwrap();
        s.upsert_repo("a/c", false, false, "t2").unwrap();
        assert_eq!(s.repo_count(true).unwrap(), 1);
        assert_eq!(s.repo_count(false).unwrap(), 1);
        assert_eq!(s.get_meta("k").unwrap(), None);
        s.set_meta("k", "v1").unwrap();
        s.set_meta("k", "v2").unwrap();
        assert_eq!(s.get_meta("k").unwrap().as_deref(), Some("v2"));
    }

    fn snap(window: &str, at: &str, pct: f64) -> Snapshot {
        Snapshot {
            window: window.into(),
            observed_at: at.into(),
            used_pct: pct,
            resets_at: Some("2026-12-24T12:00:00Z".into()),
        }
    }

    #[test]
    fn snapshots_latest_before_and_idempotent() {
        let s = Store::open_in_memory().unwrap();
        assert!(
            s.insert_snapshot("codex", &snap("5h", "2026-12-19T10:00:00Z", 2.0))
                .unwrap()
        );
        assert!(
            !s.insert_snapshot("codex", &snap("5h", "2026-12-19T10:00:00Z", 9.0))
                .unwrap()
        );
        s.insert_snapshot("codex", &snap("5h", "2026-12-19T11:00:00Z", 5.0))
            .unwrap();
        s.insert_snapshot("codex", &snap("weekly", "2026-12-19T10:30:00Z", 50.0))
            .unwrap();
        s.insert_snapshot("other", &snap("5h", "2026-12-19T12:00:00Z", 77.0))
            .unwrap();
        let before = s
            .snapshot_before("codex", "5h", "2026-12-19T11:00:00Z")
            .unwrap()
            .unwrap();
        assert_eq!(before.used_pct, 2.0);
        assert!(
            s.snapshot_before("codex", "5h", "2026-12-19T10:00:00Z")
                .unwrap()
                .is_none()
        );
        let latest = s.latest_snapshots("codex").unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!((latest[0].window.as_str(), latest[0].used_pct), ("5h", 5.0));
        assert_eq!(s.snapshot_count("codex").unwrap(), 3);
    }

    #[test]
    fn pruning_snapshots_keeps_the_newest_of_every_window() {
        let s = Store::open_in_memory().unwrap();
        for (source, window, at) in [
            ("codex", "5h", "2026-10-01T10:00:00.000Z"),
            ("codex", "5h", "2026-12-18T10:00:00.000Z"),
            ("codex", "weekly", "2026-09-01T10:00:00.000Z"),
            ("codex", "weekly", "2026-10-01T10:00:00.000Z"),
            ("claude", "5h", "2026-10-02T10:00:00.000Z"),
        ] {
            s.insert_snapshot(source, &snap(window, at, 5.0)).unwrap();
        }
        let before = (
            s.latest_snapshots("codex").unwrap(),
            s.latest_snapshots("claude").unwrap(),
        );
        assert_eq!(s.prune_snapshots("2026-11-10T00:00:00.000Z").unwrap(), 2);
        let after = (
            s.latest_snapshots("codex").unwrap(),
            s.latest_snapshots("claude").unwrap(),
        );
        assert_eq!(before, after, "what status shows does not change");
        assert_eq!(s.snapshot_count("codex").unwrap(), 2);
        assert_eq!(s.prune_snapshots("2026-11-10T00:00:00.000Z").unwrap(), 0);
    }

    #[test]
    fn cursors_and_activity_round_trip() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.get_cursor("f").unwrap(), None);
        let c = FileCursor {
            size: 10,
            offset: 8,
            mtime: 123,
        };
        s.set_cursor("f", &c).unwrap();
        s.set_cursor("f", &FileCursor { offset: 10, ..c }).unwrap();
        assert_eq!(s.get_cursor("f").unwrap().unwrap().offset, 10);

        s.replace_activity(
            "antigravity",
            d("2026-12-01"),
            &[(d("2026-12-02"), 1, 4), (d("2026-12-03"), 2, 6)],
        )
        .unwrap();
        s.replace_activity("antigravity", d("2026-12-03"), &[(d("2026-12-03"), 3, 9)])
            .unwrap();
        let rows = s
            .activity_range("antigravity", d("2026-12-01"), d("2026-12-31"))
            .unwrap();
        assert_eq!(rows, vec![(d("2026-12-02"), 1, 4), (d("2026-12-03"), 3, 9)]);
    }

    #[test]
    fn db_path_precedence() {
        let flag = Some(PathBuf::from("flag.db"));
        let env = Some(std::ffi::OsString::from("env.db"));
        assert_eq!(
            resolve_db_path(flag, env.clone()).unwrap(),
            PathBuf::from("flag.db")
        );
        assert_eq!(resolve_db_path(None, env).unwrap(), PathBuf::from("env.db"));
        let default = resolve_db_path(None, None).unwrap();
        assert!(default.ends_with(PathBuf::from(".agent-meter").join("agent-meter.db")));
    }
}
