//! Token totals per day and model, read from the local transcripts of Claude
//! Code (`~/.claude/projects/**/*.jsonl`, or `$CLAUDE_CONFIG_DIR/projects`) and
//! the Codex session logs. Free: only files on this laptop are read, and only
//! token counts, model names and timestamps are kept. No prompt or reply text,
//! paths, working directories or session ids are stored; the per-file cursors
//! are keyed by a hash of the path, and the de-duplication keys are hashes.
//!
//! The headline number is input + output + cache writes. Cache reads are
//! stored (column `cache_read`) but not counted: they dominate and are cheap.
//! For Codex the headline is the uncached input plus the output (reasoning
//! tokens are part of the output).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

use crate::jsonl;
use crate::store::{FileCursor, Store};
use crate::time;

pub const CLAUDE: &str = "claude";
pub const CODEX: &str = "codex";
/// Days of history kept in the database.
pub const KEEP_DAYS: i64 = 40;
/// The keys of this module's file cursors start with this.
pub const CURSOR_PREFIX: &str = "tok:";
/// Files never read before are skipped when untouched for this many days.
const FIRST_RUN_DAYS: i64 = 8;

/// Older data than this is dropped from the database.
pub fn keep_since(now: Timestamp) -> Timestamp {
    now.saturating_sub(SignedDuration::from_hours(24 * KEEP_DAYS))
        .unwrap_or(Timestamp::MIN)
}

/// Token counts of one (day, model) bucket.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
}

impl Counts {
    /// What is shown: input + output + cache writes (cache reads excluded).
    pub fn headline(&self) -> u64 {
        self.input + self.output + self.cache_write
    }

    fn add(&mut self, o: &Counts) {
        self.input += o.input;
        self.output += o.output;
        self.cache_write += o.cache_write;
        self.cache_read += o.cache_read;
    }

    fn is_zero(&self) -> bool {
        *self == Counts::default()
    }
}

/// One thing a log line says.
enum Item {
    /// Codex `turn_context`: the model used from here on.
    Model(String),
    Usage {
        day: Date,
        /// De-duplication key (hash); lines with the same key count once.
        key: i64,
        /// Empty: use the model of the file's latest `turn_context`.
        model: String,
        counts: Counts,
    },
}

// ---- model names ---------------------------------------------------------

const FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// "claude-opus-5-5" -> "opus", "claude-3-5-haiku-20241022" -> "haiku",
/// "gpt-6.3-astra-2026-12-01" -> "gpt-6.3-astra". Lowercase; a trailing date is dropped.
pub fn normalize_model(raw: &str) -> String {
    let m = raw.trim().to_lowercase();
    if m.is_empty() {
        return "unknown".to_string();
    }
    for fam in FAMILIES {
        if m.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|p| p == fam)
        {
            return fam.to_string();
        }
    }
    strip_date(&m)
}

fn is_digits(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_digit())
}

fn strip_date(m: &str) -> String {
    let parts: Vec<&str> = m.split('-').collect();
    let n = parts.len();
    let keep = if n > 1 && is_digits(parts[n - 1], 8) {
        n - 1
    } else if n > 3
        && is_digits(parts[n - 3], 4)
        && is_digits(parts[n - 2], 2)
        && is_digits(parts[n - 1], 2)
    {
        n - 3
    } else {
        n
    };
    parts[..keep].join("-")
}

/// FNV-1a, 64 bits: stable across Rust versions (unlike `DefaultHasher`).
fn fnv(data: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h as i64
}

// ---- parsing ---------------------------------------------------------------

fn local_day(ts: &str, tz: &TimeZone) -> Option<Date> {
    let t = time::parse_stored(ts)?;
    Some(time::local_date(t, tz))
}

#[derive(Deserialize)]
struct ClaudeLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

fn parse_claude(line: &str, tz: &TimeZone) -> Option<Item> {
    if !line.contains("\"usage\"") {
        return None;
    }
    let l: ClaudeLine = serde_json::from_str(line).ok()?;
    if l.kind.as_deref() != Some("assistant") {
        return None;
    }
    let msg = l.message?;
    let usage = msg.usage?;
    let model = msg.model?;
    if model.starts_with('<') {
        // "<synthetic>": messages Claude Code made up locally, no API call.
        return None;
    }
    let counts = Counts {
        input: usage.input_tokens.unwrap_or(0),
        output: usage.output_tokens.unwrap_or(0),
        cache_write: usage.cache_creation_input_tokens.unwrap_or(0),
        cache_read: usage.cache_read_input_tokens.unwrap_or(0),
    };
    if counts.is_zero() {
        return None;
    }
    let id = msg.id?;
    let key = fnv(&format!(
        "claude\0{id}\0{}",
        l.request_id.as_deref().unwrap_or("")
    ));
    Some(Item::Usage {
        day: local_day(&l.timestamp?, tz)?,
        key,
        model: normalize_model(&model),
        counts,
    })
}

#[derive(Deserialize)]
struct CodexLine {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<CodexPayload>,
}

#[derive(Deserialize)]
struct CodexPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    model: Option<String>,
    info: Option<CodexInfo>,
}

#[derive(Deserialize)]
struct CodexInfo {
    last_token_usage: Option<CodexUsage>,
    total_token_usage: Option<CodexUsage>,
}

#[derive(Deserialize)]
struct CodexUsage {
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

fn parse_codex(line: &str, tz: &TimeZone) -> Option<Item> {
    if !line.contains("token_count") && !line.contains("turn_context") {
        return None;
    }
    let l: CodexLine = serde_json::from_str(line).ok()?;
    let payload = l.payload?;
    match l.kind.as_deref()? {
        "turn_context" => Some(Item::Model(normalize_model(payload.model.as_deref()?))),
        "event_msg" if payload.kind.as_deref() == Some("token_count") => {
            let info = payload.info?;
            let last = info.last_token_usage?;
            let input = last.input_tokens.unwrap_or(0);
            let cached = last.cached_input_tokens.unwrap_or(0).min(input);
            let counts = Counts {
                input: input - cached,
                output: last.output_tokens.unwrap_or(0),
                cache_write: 0,
                cache_read: cached,
            };
            if counts.is_zero() {
                return None;
            }
            let ts = l.timestamp?;
            // A forked or copied session log repeats events: same time and totals.
            let cumulative = info.total_token_usage.and_then(|t| t.total_tokens);
            let key = fnv(&format!(
                "codex\0{ts}\0{}\0{}",
                cumulative.unwrap_or(0),
                last.total_tokens.unwrap_or(0)
            ));
            Some(Item::Usage {
                day: local_day(&ts, tz)?,
                key,
                model: String::new(),
                counts,
            })
        }
        _ => None,
    }
}

// ---- scanning ----------------------------------------------------------------

struct LogFile {
    path: PathBuf,
    size: i64,
    mtime: i64,
}

/// All `*.jsonl` files below `dir` with their size and modification time.
fn list_logs(dir: &Path, out: &mut Vec<LogFile>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            list_logs(&path, out);
        } else if kind.is_file()
            && path.extension().is_some_and(|e| e == "jsonl")
            && let Ok(meta) = entry.metadata()
        {
            out.push(LogFile {
                path,
                size: meta.len() as i64,
                mtime: jsonl::mtime_ms(&meta),
            });
        }
    }
}

/// What a scan did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub files_total: usize,
    pub files_read: usize,
    pub files_failed: usize,
    /// Usage records counted.
    pub records: usize,
    /// Usage records skipped as already counted.
    pub duplicates: usize,
}

fn scan(
    store: &Store,
    source: &str,
    dir: &Path,
    now: Timestamp,
    tz: &TimeZone,
    parse: &dyn Fn(&str) -> Option<Item>,
) -> Result<Summary> {
    let mut files = Vec::new();
    list_logs(dir, &mut files);
    let mut summary = Summary {
        files_total: files.len(),
        ..Summary::default()
    };
    let today = time::local_date(now, tz);
    let oldest = time::shift_days(today, -KEEP_DAYS);
    let newest = time::shift_days(today, 1);
    let prefix = format!("{CURSOR_PREFIX}{source}:");
    let mut present = HashSet::new();
    for file in &files {
        // Hashed, so that no path of a transcript is stored.
        let key = format!("{prefix}{:016x}", fnv(&file.path.to_string_lossy()));
        present.insert(key.clone());
        let Some(start) = jsonl::plan_read(
            store.get_cursor(&key)?,
            file.size,
            file.mtime,
            now.as_millisecond(),
            FIRST_RUN_DAYS,
        ) else {
            continue;
        };
        let Ok((items, offset, _)) = jsonl::read_lines(&file.path, start, parse) else {
            summary.files_failed += 1;
            continue;
        };
        let mut model = if start == 0 {
            None
        } else {
            store.token_model(&key)?
        };
        let mut sums: HashMap<(Date, String), Counts> = HashMap::new();
        store.begin()?;
        let done = (|| -> Result<(usize, usize)> {
            let (mut records, mut duplicates) = (0, 0);
            for item in items {
                match item {
                    Item::Model(m) => model = Some(m),
                    Item::Usage {
                        day,
                        key,
                        model: own,
                        counts,
                    } => {
                        if day < oldest || day > newest {
                            continue;
                        }
                        if !store.claim_token_record(key, &time::day_key(day))? {
                            duplicates += 1;
                            continue;
                        }
                        records += 1;
                        let name = if own.is_empty() {
                            model.clone().unwrap_or_else(|| "unknown".to_string())
                        } else {
                            own
                        };
                        sums.entry((day, name)).or_default().add(&counts);
                    }
                }
            }
            for ((day, name), counts) in &sums {
                store.add_tokens(source, &time::day_key(*day), name, counts)?;
            }
            if let Some(m) = &model {
                store.set_token_model(&key, m)?;
            }
            store.set_cursor(
                &key,
                &FileCursor {
                    size: file.size,
                    offset,
                    mtime: file.mtime,
                },
            )?;
            Ok((records, duplicates))
        })();
        match done {
            Ok((records, duplicates)) => {
                store.commit()?;
                summary.files_read += 1;
                summary.records += records;
                summary.duplicates += duplicates;
            }
            Err(e) => {
                store.rollback();
                return Err(e).context("storing token totals");
            }
        }
    }
    store.prune_tokens(&time::day_key(oldest))?;
    // Cursors of deleted files; see `collect::prune` for why the age matters.
    for key in store.cursors_before(keep_since(now).as_millisecond())? {
        if key.starts_with(&prefix) && !present.contains(&key) {
            store.delete_cursor(&key)?;
        }
    }
    Ok(summary)
}

/// `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects`.
pub fn claude_dir() -> Option<PathBuf> {
    let home = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().join(".claude")))?;
    Some(home.join("projects"))
}

pub fn collect_claude(store: &Store, dir: &Path, now: Timestamp, tz: &TimeZone) -> Result<Summary> {
    scan(store, CLAUDE, dir, now, tz, &|l| parse_claude(l, tz))
}

/// Reads the Codex session logs for tokens with its own cursors, independent
/// of whichever source supplied the limits.
pub fn collect_codex(store: &Store, dir: &Path, now: Timestamp, tz: &TimeZone) -> Result<Summary> {
    scan(store, CODEX, dir, now, tz, &|l| parse_codex(l, tz))
}

// ---- status ------------------------------------------------------------------

/// Today and the last 7 days (today included), with the share per model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Totals {
    pub today: u64,
    pub week: u64,
    /// Headline per model over the 7 days, biggest first.
    pub models: Vec<(String, u64)>,
}

/// `None` when nothing was counted in the last 7 days.
pub fn load(store: &Store, source: &str, today: Date) -> Result<Option<Totals>> {
    let from = time::shift_days(today, -6);
    let mut models: Vec<(String, u64)> = store
        .token_totals(source, &time::day_key(from), &time::day_key(today))?
        .into_iter()
        .map(|(m, c)| (m, c.headline()))
        .filter(|(_, h)| *h > 0)
        .collect();
    models.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let week: u64 = models.iter().map(|(_, h)| h).sum();
    if week == 0 {
        return Ok(None);
    }
    let day = time::day_key(today);
    let today_total = store
        .token_totals(source, &day, &day)?
        .iter()
        .map(|(_, c)| c.headline())
        .sum();
    Ok(Some(Totals {
        today: today_total,
        week,
        models,
    }))
}

/// 950, 12.5k, 950k, 1.2M.
pub fn compact(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    if n < 10_000 {
        return format!("{:.1}k", n as f64 / 1_000.0);
    }
    let k = (n as f64 / 1_000.0).round() as u64;
    if k < 1_000 {
        return format!("{k}k");
    }
    format!("{:.1}M", n as f64 / 1_000_000.0)
}

/// One status line, e.g.
/// `Claude Code tokens: today 1.2M · 7 days 9.8M (opus 61%, sonnet 30%, haiku 9%)`.
pub fn render_line(label: &str, t: &Totals, with_models: bool) -> String {
    let mut out = format!(
        "{label} tokens: today {} · 7 days {}",
        compact(t.today),
        compact(t.week)
    );
    if with_models && !t.models.is_empty() {
        let pct = |n: u64| (n as f64 * 100.0 / t.week as f64).round() as u64;
        let mut parts: Vec<String> = t
            .models
            .iter()
            .take(3)
            .map(|(m, n)| format!("{m} {}%", pct(*n)))
            .collect();
        let rest: u64 = t.models.iter().skip(3).map(|(_, n)| n).sum();
        if rest > 0 {
            parts.push(format!("other {}%", pct(rest)));
        }
        out.push_str(&format!(" ({})", parts.join(", ")));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A scratch folder removed on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("agent-meter-tokens-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn now() -> Timestamp {
        "2026-12-20T12:00:00Z".parse().unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn claude_line(
        id: &str,
        req: &str,
        model: &str,
        ts: &str,
        i: u64,
        o: u64,
        cw: u64,
        cr: u64,
    ) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","requestId":"{req}","message":{{"id":"{id}","model":"{model}","content":[{{"type":"text","text":"made up"}}],"usage":{{"input_tokens":{i},"output_tokens":{o},"cache_creation_input_tokens":{cw},"cache_read_input_tokens":{cr}}}}}}}"#
        )
    }

    fn write(path: &Path, lines: &[String]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn append(path: &Path, text: &str) {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        write!(f, "{text}").unwrap();
    }

    #[test]
    fn model_families_and_dates() {
        assert_eq!(normalize_model("claude-opus-5-5"), "opus");
        assert_eq!(normalize_model("Claude-3-5-Haiku-20241022"), "haiku");
        assert_eq!(normalize_model("claude-sonnet-5-5"), "sonnet");
        assert_eq!(normalize_model("claude-fable-1"), "fable");
        assert_eq!(normalize_model("gpt-6.3-astra"), "gpt-6.3-astra");
        assert_eq!(normalize_model("GPT-5-2026-11-03"), "gpt-5");
        assert_eq!(normalize_model("o4-mini-20260101"), "o4-mini");
        assert_eq!(normalize_model("  "), "unknown");
    }

    #[test]
    fn compact_numbers() {
        assert_eq!(compact(0), "0");
        assert_eq!(compact(950), "950");
        assert_eq!(compact(1_234), "1.2k");
        assert_eq!(compact(12_500), "13k");
        assert_eq!(compact(950_000), "950k");
        assert_eq!(compact(999_800), "1.0M");
        assert_eq!(compact(1_240_000), "1.2M");
        assert_eq!(compact(31_000_000), "31.0M");
    }

    #[test]
    fn claude_line_parsing() {
        let tz = TimeZone::UTC;
        let ok = claude_line(
            "m1",
            "r1",
            "claude-opus-5-5",
            "2026-12-20T10:00:00Z",
            10,
            20,
            30,
            40,
        );
        let Some(Item::Usage {
            day, model, counts, ..
        }) = parse_claude(&ok, &tz)
        else {
            panic!("not parsed");
        };
        assert_eq!(day.to_string(), "2026-12-20");
        assert_eq!(model, "opus");
        assert_eq!(
            counts,
            Counts {
                input: 10,
                output: 20,
                cache_write: 30,
                cache_read: 40
            }
        );
        assert_eq!(counts.headline(), 60);
        let synthetic = claude_line(
            "m2",
            "r2",
            "<synthetic>",
            "2026-12-20T10:00:00Z",
            1,
            1,
            0,
            0,
        );
        assert!(parse_claude(&synthetic, &tz).is_none());
        let user =
            r#"{"type":"user","timestamp":"2026-12-20T10:00:00Z","message":{"content":"hi"}}"#;
        assert!(parse_claude(user, &tz).is_none());
        let no_usage = r#"{"type":"assistant","timestamp":"2026-12-20T10:00:00Z","message":{"id":"m","model":"claude-opus-5-5"}}"#;
        assert!(parse_claude(no_usage, &tz).is_none());
        assert!(parse_claude("not json \"usage\"", &tz).is_none());
    }

    #[test]
    fn claude_counts_each_message_once_and_incrementally() {
        let dir = Dir::new("claude");
        let store = Store::open_in_memory().unwrap();
        let a = dir.0.join("proj").join("a.jsonl");
        let sub = dir.0.join("proj").join("sub").join("agent-1.jsonl");
        // One API message written as two lines (two content blocks).
        let m1 = claude_line(
            "m1",
            "r1",
            "claude-opus-5-5",
            "2026-12-20T10:00:00Z",
            100,
            50,
            10,
            1000,
        );
        let m2 = claude_line(
            "m2",
            "r2",
            "claude-haiku-5",
            "2026-12-19T10:00:00Z",
            7,
            3,
            0,
            0,
        );
        write(&a, &[m1.clone(), m1.clone(), m2.clone()]);
        // The same message again in another transcript (resumed session).
        write(&sub, std::slice::from_ref(&m1));
        let s = collect_claude(&store, &dir.0, now(), &TimeZone::UTC).unwrap();
        assert_eq!(
            (s.files_total, s.files_read, s.records, s.duplicates),
            (2, 2, 2, 2)
        );
        let t = load(&store, CLAUDE, "2026-12-20".parse().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!((t.today, t.week), (160, 170));
        assert_eq!(
            t.models,
            vec![("opus".to_string(), 160), ("haiku".to_string(), 10)]
        );
        // Cache reads are stored separately.
        let rows = store
            .token_totals(CLAUDE, "2026-12-20", "2026-12-20")
            .unwrap();
        assert_eq!(rows[0].1.cache_read, 1000);

        // Second run with nothing new reads nothing.
        let s = collect_claude(&store, &dir.0, now(), &TimeZone::UTC).unwrap();
        assert_eq!((s.files_read, s.records), (0, 0));

        // An appended message and a half-written line: only the complete one counts.
        let m3 = claude_line(
            "m3",
            "r3",
            "claude-sonnet-5-5",
            "2026-12-20T11:00:00Z",
            5,
            5,
            0,
            0,
        );
        append(&a, &format!("{m3}\n{}", &m1[..40]));
        let s = collect_claude(&store, &dir.0, now(), &TimeZone::UTC).unwrap();
        assert_eq!((s.files_read, s.records), (1, 1));
        let t = load(&store, CLAUDE, "2026-12-20".parse().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(t.today, 170);
    }

    #[test]
    fn cursors_of_deleted_files_are_pruned_and_nothing_is_counted_twice() {
        let dir = Dir::new("prune");
        let store = Store::open_in_memory().unwrap();
        // Real modification times are "now" on this machine, so look from there.
        let real_now = Timestamp::now();
        let later = |days: i64| real_now + SignedDuration::from_hours(24 * days);
        let line_at = |id: &str, at: Timestamp| {
            claude_line(id, "r", "claude-opus-5-5", &time::secs(at), 10, 0, 0, 0)
        };
        let line = |id: &str| line_at(id, real_now);
        let (kept, gone) = (dir.0.join("kept.jsonl"), dir.0.join("gone.jsonl"));
        write(&kept, &[line("m1")]);
        write(&gone, &[line("m2")]);
        let run = |at| {
            scan(&store, CLAUDE, &dir.0, at, &TimeZone::UTC, &|l| {
                parse_claude(l, &TimeZone::UTC)
            })
        };
        run(real_now).unwrap();
        let foreign = format!("{CURSOR_PREFIX}{CODEX}:00");
        store
            .set_cursor(
                &foreign,
                &FileCursor {
                    size: 1,
                    offset: 1,
                    mtime: 0,
                },
            )
            .unwrap();
        store.set_token_model(&foreign, "m").unwrap();
        let left = || store.cursors_before(i64::MAX).unwrap().len();
        assert_eq!(left(), 3);
        std::fs::remove_file(&gone).unwrap();
        // Recently deleted: the cursor stays, the file may come back.
        run(later(KEEP_DAYS - 1)).unwrap();
        assert_eq!(left(), 3);
        run(later(KEEP_DAYS + 1)).unwrap();
        assert_eq!(left(), 2, "the existing file and the other source stay");
        // The existing old file is still not read again.
        assert_eq!(run(later(KEEP_DAYS + 1)).unwrap().files_read, 0);
        // The deleted file comes back and goes on: only its new line counts.
        let back = later(KEEP_DAYS + 1);
        write(&gone, &[line("m2"), line_at("m3", back)]);
        std::fs::File::options()
            .write(true)
            .open(&gone)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now()
                    + std::time::Duration::from_secs(86_400 * (KEEP_DAYS as u64 + 1)),
            )
            .unwrap();
        let s = run(back).unwrap();
        assert_eq!((s.files_read, s.records), (1, 1));
        let day = time::day_key(time::utc_date(back));
        let totals = store.token_totals(CLAUDE, "0000-01-01", &day).unwrap();
        assert_eq!((totals.len(), totals[0].1.input), (1, 10));
        assert!(store.token_model(&foreign).unwrap().is_some());
        store.delete_cursor(&foreign).unwrap();
        assert!(store.token_model(&foreign).unwrap().is_none());
    }

    #[test]
    fn old_untouched_files_are_skipped_on_the_first_run() {
        let dir = Dir::new("old");
        let store = Store::open_in_memory().unwrap();
        let p = dir.0.join("old.jsonl");
        write(
            &p,
            &[claude_line(
                "m1",
                "r1",
                "claude-opus-5-5",
                "2026-12-20T10:00:00Z",
                1,
                1,
                0,
                0,
            )],
        );
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(20 * 86_400))
            .unwrap();
        drop(f);
        let real_now = Timestamp::now();
        let s = collect_claude(&store, &dir.0, real_now, &TimeZone::UTC).unwrap();
        assert_eq!((s.files_total, s.files_read), (1, 0));
    }

    #[test]
    fn data_older_than_the_retention_is_dropped_and_pruned() {
        let dir = Dir::new("retention");
        let store = Store::open_in_memory().unwrap();
        let p = dir.0.join("a.jsonl");
        write(
            &p,
            &[
                claude_line(
                    "m1",
                    "r1",
                    "claude-opus-5-5",
                    "2026-10-01T10:00:00Z",
                    9,
                    9,
                    0,
                    0,
                ),
                claude_line(
                    "m2",
                    "r2",
                    "claude-opus-5-5",
                    "2026-12-20T10:00:00Z",
                    1,
                    1,
                    0,
                    0,
                ),
            ],
        );
        let s = collect_claude(&store, &dir.0, now(), &TimeZone::UTC).unwrap();
        assert_eq!(s.records, 1);
        store
            .add_tokens(
                CLAUDE,
                "2026-10-01",
                "opus",
                &Counts {
                    input: 5,
                    ..Counts::default()
                },
            )
            .unwrap();
        store.claim_token_record(42, "2026-10-01").unwrap();
        store.prune_tokens("2026-11-10").unwrap();
        assert!(
            store
                .token_totals(CLAUDE, "2026-01-01", "2026-11-09")
                .unwrap()
                .is_empty()
        );
        assert!(store.claim_token_record(42, "2026-10-01").unwrap());
    }

    fn codex_events() -> Vec<String> {
        let ctx = |model: &str| {
            format!(
                r#"{{"timestamp":"2026-12-20T09:00:00.000Z","type":"turn_context","payload":{{"model":"{model}","cwd":"x"}}}}"#
            )
        };
        let tc = |ts: &str, i: u64, c: u64, o: u64, r: u64, total: u64| {
            format!(
                r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"total_tokens":{total}}},"last_token_usage":{{"input_tokens":{i},"cached_input_tokens":{c},"cache_write_input_tokens":0,"output_tokens":{o},"reasoning_output_tokens":{r},"total_tokens":{}}}}},"rate_limits":null}}}}"#,
                i + o
            )
        };
        vec![
            ctx("gpt-6.3-astra"),
            tc("2026-12-20T09:01:00.000Z", 1000, 800, 100, 60, 1100),
            // No info yet: ignored.
            r#"{"timestamp":"2026-12-20T09:01:30.000Z","type":"event_msg","payload":{"type":"token_count","info":null}}"#.to_string(),
            tc("2026-12-20T09:02:00.000Z", 2000, 1500, 200, 0, 3300),
        ]
    }

    #[test]
    fn codex_headline_is_uncached_input_plus_output() {
        let dir = Dir::new("codex");
        let store = Store::open_in_memory().unwrap();
        let p = dir.0.join("2026").join("12").join("20").join("s.jsonl");
        write(&p, &codex_events());
        let s = collect_codex(&store, &dir.0, now(), &TimeZone::UTC).unwrap();
        assert_eq!(s.records, 2);
        // (1000-800+100) + (2000-1500+200) = 300 + 700
        let t = load(&store, CODEX, "2026-12-20".parse().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!((t.today, t.week), (1000, 1000));
        assert_eq!(t.models, vec![("gpt-6.3-astra".to_string(), 1000)]);
        let rows = store
            .token_totals(CODEX, "2026-12-20", "2026-12-20")
            .unwrap();
        assert_eq!(rows[0].1.cache_read, 2300);
    }

    #[test]
    fn codex_model_survives_between_runs_and_copies_count_once() {
        let dir = Dir::new("codex2");
        let store = Store::open_in_memory().unwrap();
        let events = codex_events();
        let p = dir.0.join("a.jsonl");
        write(&p, &events[..2]);
        collect_codex(&store, &dir.0, now(), &TimeZone::UTC).unwrap();
        // Later events arrive without a new turn_context line.
        append(&p, &format!("{}\n", events[3]));
        let s = collect_codex(&store, &dir.0, now(), &TimeZone::UTC).unwrap();
        assert_eq!(s.records, 1);
        let t = load(&store, CODEX, "2026-12-20".parse().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(t.models, vec![("gpt-6.3-astra".to_string(), 1000)]);
        // A copy of the log (a forked session) adds nothing.
        write(&dir.0.join("b.jsonl"), &events);
        let s = collect_codex(&store, &dir.0, now(), &TimeZone::UTC).unwrap();
        assert_eq!((s.records, s.duplicates), (0, 2));
        // No turn_context at all: the model is unknown.
        let other = Dir::new("codex3");
        write(&other.0.join("c.jsonl"), &events[3..]);
        let store2 = Store::open_in_memory().unwrap();
        collect_codex(&store2, &other.0, now(), &TimeZone::UTC).unwrap();
        let t = load(&store2, CODEX, "2026-12-20".parse().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(t.models[0].0, "unknown");
    }

    #[test]
    fn week_window_and_line_format() {
        let store = Store::open_in_memory().unwrap();
        let c = |n| Counts {
            input: n,
            ..Counts::default()
        };
        store
            .add_tokens(CLAUDE, "2026-12-20", "opus", &c(610_000))
            .unwrap();
        store
            .add_tokens(CLAUDE, "2026-12-18", "sonnet", &c(300_000))
            .unwrap();
        store
            .add_tokens(CLAUDE, "2026-12-15", "haiku", &c(90_000))
            .unwrap();
        store
            .add_tokens(CLAUDE, "2026-12-13", "haiku", &c(5_000_000))
            .unwrap();
        let today: Date = "2026-12-20".parse().unwrap();
        let t = load(&store, CLAUDE, today).unwrap().unwrap();
        // 7 days = the 13th is out, the 14th is in.
        assert_eq!((t.today, t.week), (610_000, 1_000_000));
        assert_eq!(
            render_line("Claude Code", &t, true),
            "Claude Code tokens: today 610k · 7 days 1.0M (opus 61%, sonnet 30%, haiku 9%)\n"
        );
        assert_eq!(
            render_line("Codex", &t, false),
            "Codex tokens: today 610k · 7 days 1.0M\n"
        );
        assert!(load(&store, CODEX, today).unwrap().is_none());
    }

    #[test]
    fn more_than_three_models_collapse_into_other() {
        let t = Totals {
            today: 0,
            week: 100,
            models: vec![
                ("a".into(), 40),
                ("b".into(), 30),
                ("c".into(), 20),
                ("d".into(), 6),
                ("e".into(), 4),
            ],
        };
        assert_eq!(
            render_line("X", &t, true),
            "X tokens: today 0 · 7 days 100 (a 40%, b 30%, c 20%, other 10%)\n"
        );
    }
}
