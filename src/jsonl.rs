//! Shared helpers for sources that are append-only JSONL files read
//! incrementally (Codex session logs, the Claude Code limits file): the file
//! cursor logic and "store a snapshot only when it changed".

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use anyhow::Result;
use chrono::{DateTime, Duration, SecondsFormat, Utc};

use crate::store::{FileCursor, Snapshot, Store};

/// RFC 3339 UTC with milliseconds, the format of stored timestamps.
pub fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// Where to start reading a file: `None` to skip it, else a byte offset.
/// A file never read before is skipped when it was last touched more than
/// `first_run_days` ago.
pub fn plan_read(
    prev: Option<FileCursor>,
    size: i64,
    mtime_ms: i64,
    now_ms: i64,
    first_run_days: i64,
) -> Option<i64> {
    match prev {
        None => {
            let age_ms = now_ms.saturating_sub(mtime_ms);
            (age_ms <= Duration::days(first_run_days).num_milliseconds()).then_some(0)
        }
        Some(c) if c.size == size && c.mtime == mtime_ms => None,
        // The file shrank: it was rewritten, read it again from the start.
        Some(c) if size < c.size || size < c.offset => Some(0),
        Some(c) => Some(c.offset),
    }
}

/// Items parsed from the complete lines after `start`, the offset after the
/// last complete line (a half-written last line is left for the next run) and
/// the number of non-blank lines `parse` rejected.
pub fn read_lines<T>(
    path: &Path,
    start: i64,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<(Vec<T>, i64, usize)> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start as u64))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut buf = Vec::new();
    let mut offset = start;
    let mut items = Vec::new();
    let mut rejected = 0;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 || buf.last() != Some(&b'\n') {
            break;
        }
        offset += n as i64;
        let line = String::from_utf8_lossy(&buf);
        if line.trim().is_empty() {
            continue;
        }
        match parse(&line) {
            Some(item) => items.push(item),
            None => rejected += 1,
        }
    }
    Ok((items, offset, rejected))
}

/// Store an observation of a window unless the snapshot just before it has
/// the same value and reset time. Returns whether a row was added.
pub fn store_if_changed(
    store: &Store,
    source: &str,
    window: &str,
    observed_at: DateTime<Utc>,
    used_pct: f64,
    resets_at: Option<DateTime<Utc>>,
) -> Result<bool> {
    let observed_at = ts(observed_at);
    let resets_at = resets_at.map(ts);
    let prev = store.snapshot_before(source, window, &observed_at)?;
    if prev.is_some_and(|p| p.used_pct == used_pct && p.resets_at == resets_at) {
        return Ok(false);
    }
    store.insert_snapshot(
        source,
        &Snapshot {
            window: window.to_string(),
            observed_at,
            used_pct,
            resets_at,
        },
    )
}
