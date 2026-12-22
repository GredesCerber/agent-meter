//! Codex rate limits from the official app-server (`codex app-server`, JSON-RPC
//! over stdio, one JSON object per line).
//!
//! The conversation is exactly three messages and the process is killed right
//! after the answer: `initialize`, the `initialized` notification and
//! `account/rateLimits/read`. Nothing else is ever sent: every message goes
//! through [`request_line`], which refuses a method that is not in
//! [`ALLOWED_METHODS`]. Reading the limits starts no model turn, so it costs
//! no tokens. The app-server may refresh Codex's own sign-in files; agent-meter
//! never reads or writes them.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::codex::{WindowObs, window_name};
use crate::proc;
use crate::time;

/// Environment variable overriding the location of the Codex CLI.
pub const PATH_ENV: &str = "AGENT_METER_CODEX_PATH";
/// The only methods agent-meter ever sends to the app-server.
pub const ALLOWED_METHODS: [&str; 3] = ["initialize", "initialized", "account/rateLimits/read"];
const INITIALIZE: &str = ALLOWED_METHODS[0];
const INITIALIZED: &str = ALLOWED_METHODS[1];
const READ_LIMITS: &str = ALLOWED_METHODS[2];
/// Overall time allowed for the whole conversation.
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// One JSON-RPC message as a line (without the newline). `id` is `None` for a
/// notification; `params` is left out when `None`. A method outside
/// [`ALLOWED_METHODS`] is refused.
pub fn request_line(method: &str, id: Option<u64>, params: Option<Value>) -> Result<String> {
    if !ALLOWED_METHODS.contains(&method) {
        bail!("refusing to send a Codex app-server method that is not allowed: {method}");
    }
    let mut msg = serde_json::Map::new();
    if let Some(id) = id {
        msg.insert("id".into(), json!(id));
    }
    msg.insert("method".into(), json!(method));
    if let Some(p) = params {
        msg.insert("params".into(), p);
    }
    Ok(Value::Object(msg).to_string())
}

/// Free rate-limit resets Codex has granted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credits {
    pub available: u32,
    /// Expiry of each available credit, earliest first. Ids are never kept.
    #[serde(with = "time::stored_list")]
    pub expires: Vec<DateTime<Utc>>,
}

/// What `account/rateLimits/read` says.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    pub plan: Option<String>,
    pub reached: Option<String>,
    pub windows: Vec<WindowObs>,
    pub credits: Credits,
}

/// Unix seconds (milliseconds are recognised by magnitude), a numeric string
/// or an ISO 8601 string, as a time.
fn to_time(v: &Value) -> Option<DateTime<Utc>> {
    let from_unix = |n: f64| {
        if !n.is_finite() {
            return None;
        }
        let secs = if n.abs() >= 1e11 { n / 1000.0 } else { n };
        DateTime::from_timestamp(secs as i64, 0)
    };
    match v {
        Value::Number(n) => from_unix(n.as_f64()?),
        Value::String(s) => s
            .parse::<DateTime<Utc>>()
            .ok()
            .or_else(|| from_unix(s.trim().parse().ok()?)),
        _ => None,
    }
}

fn window(v: Option<&Value>) -> Option<WindowObs> {
    let v = v.filter(|v| v.is_object())?;
    let minutes = v.get("windowDurationMins")?.as_f64()?;
    let used = v.get("usedPercent")?.as_f64().filter(|p| *p >= 0.0)?;
    Some(WindowObs {
        window: window_name(minutes as i64),
        used_pct: used,
        resets_at: v.get("resetsAt").and_then(to_time),
    })
}

fn credits(v: Option<&Value>) -> Credits {
    let Some(v) = v else {
        return Credits::default();
    };
    let available_credits: Vec<&Value> = v
        .get("credits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| {
            c.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("available"))
        })
        .collect();
    let mut expires: Vec<DateTime<Utc>> = available_credits
        .iter()
        .filter_map(|c| c.get("expiresAt").and_then(to_time))
        .collect();
    expires.sort();
    let listed = available_credits.len();
    let available = v
        .get("availableCount")
        .and_then(Value::as_u64)
        .map_or(listed, |n| n as usize);
    Credits {
        available: available as u32,
        expires,
    }
}

/// Parse a JSON-RPC response (a whole object) of `account/rateLimits/read`.
pub fn parse_response(v: &Value) -> Result<Limits> {
    if let Some(e) = v.get("error") {
        let code = e.get("code").map_or_else(String::new, |c| format!(" {c}"));
        bail!("the Codex app-server returned an error{code}");
    }
    let result = v
        .get("result")
        .context("no result in the app-server reply")?;
    let limits = result
        .get("rateLimits")
        .filter(|l| l.is_object())
        .context("no rateLimits in the app-server reply")?;
    let windows: Vec<WindowObs> = ["primary", "secondary"]
        .into_iter()
        .filter_map(|k| window(limits.get(k)))
        .collect();
    let reached = match limits.get("rateLimitReachedType") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    };
    if windows.is_empty() && reached.is_none() {
        bail!("the app-server reported no rate-limit windows");
    }
    Ok(Limits {
        plan: limits
            .get("planType")
            .and_then(Value::as_str)
            .map(String::from),
        reached,
        windows,
        credits: credits(result.get("rateLimitResetCredits")),
    })
}

/// Wait for the response with `id`, skipping notifications and other traffic.
fn wait_for(rx: &mpsc::Receiver<String>, id: u64, deadline: Instant) -> Result<Value> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = match rx.recv_timeout(left) {
            Ok(l) => l,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                bail!(
                    "the Codex app-server did not answer in {} s",
                    TIMEOUT.as_secs()
                )
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("the Codex app-server closed its output before answering")
            }
        };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("id").and_then(Value::as_u64) == Some(id) {
            return Ok(v);
        }
    }
}

fn send<W: Write>(w: &mut W, line: &str) -> Result<()> {
    w.write_all(line.as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()?;
    Ok(())
}

/// The whole conversation over a writer (the child's stdin) and a channel of
/// the lines it printed. Sends exactly the three allowed messages.
pub fn converse<W: Write>(
    writer: &mut W,
    lines: &mpsc::Receiver<String>,
    deadline: Instant,
) -> Result<Limits> {
    let hello =
        json!({"clientInfo": {"name": "agent-meter", "version": env!("CARGO_PKG_VERSION")}});
    send(writer, &request_line(INITIALIZE, Some(1), Some(hello))?)?;
    let init = wait_for(lines, 1, deadline)?;
    if let Some(e) = init.get("error") {
        let code = e.get("code").map_or_else(String::new, |c| format!(" {c}"));
        bail!("the Codex app-server refused to initialize{code}");
    }
    send(writer, &request_line(INITIALIZED, None, None)?)?;
    send(
        writer,
        &request_line(READ_LIMITS, Some(2), Some(Value::Null))?,
    )?;
    parse_response(&wait_for(lines, 2, deadline)?)
}

/// `$AGENT_METER_CODEX_PATH`, else `codex` on `PATH` (an npm `.cmd` shim too).
pub fn locate() -> Option<PathBuf> {
    proc::find_exe(
        "codex",
        std::env::var_os(PATH_ENV),
        std::env::var_os("PATH"),
        &[],
    )
}

/// Reads the limits. A trait so tests never spawn Codex.
pub trait LimitsReader {
    fn read(&self) -> Result<Limits>;
}

pub struct AppServer {
    pub exe: PathBuf,
}

impl LimitsReader for AppServer {
    fn read(&self) -> Result<Limits> {
        let mut cmd = proc::command(&self.exe);
        cmd.arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().context("starting codex app-server")?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let result = converse(&mut stdin, &rx, Instant::now() + TIMEOUT);
        drop(stdin);
        proc::kill_tree(&mut child);
        result
    }
}

/// The app-server found on this machine.
pub fn reader() -> Option<AppServer> {
    locate().map(|exe| AppServer { exe })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    const RESPONSE: &str = r#"{"id":2,"result":{
        "rateLimits":{"limitId":"codex","planType":"plus",
            "primary":{"usedPercent":8.5,"windowDurationMins":300,"resetsAt":1797717679},
            "secondary":{"usedPercent":52,"windowDurationMins":10080,"resetsAt":1798008519},
            "rateLimitReachedType":null},
        "rateLimitResetCredits":{"availableCount":1,"credits":[
            {"id":"credit-made-up-1","status":"available","title":"Free reset","expiresAt":1798276500},
            {"id":"credit-made-up-2","status":"used","title":"Free reset","expiresAt":1790000000}]}}}"#;

    #[test]
    fn allowlist_is_exactly_three_methods() {
        assert_eq!(
            ALLOWED_METHODS,
            ["initialize", "initialized", "account/rateLimits/read"]
        );
        for m in [
            "thread/start",
            "turn/start",
            "account/read",
            "account/login/start",
            "account/rateLimits/write",
            "",
            "Initialize",
        ] {
            let e = request_line(m, Some(1), None).unwrap_err().to_string();
            assert!(e.contains("not allowed"), "{m}: {e}");
        }
        for m in ALLOWED_METHODS {
            assert!(request_line(m, Some(1), None).is_ok());
        }
    }

    #[test]
    fn message_shapes() {
        let hello = json!({"clientInfo": {"name": "agent-meter", "version": "9.9.9"}});
        let line = request_line("initialize", Some(1), Some(hello)).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["id"], 1);
        assert_eq!(v["method"], "initialize");
        assert_eq!(v["params"]["clientInfo"]["name"], "agent-meter");
        assert!(!line.contains('\n'));
        // A notification has no id and no params.
        assert_eq!(
            request_line("initialized", None, None).unwrap(),
            r#"{"method":"initialized"}"#
        );
        // The read request carries `"params": null`.
        let read = request_line("account/rateLimits/read", Some(2), Some(Value::Null)).unwrap();
        let v: Value = serde_json::from_str(&read).unwrap();
        assert_eq!(v["id"], 2);
        assert!(v["params"].is_null() && v.get("params").is_some());
    }

    #[test]
    fn parses_the_response() {
        let v: Value = serde_json::from_str(RESPONSE).unwrap();
        let l = parse_response(&v).unwrap();
        assert_eq!(l.plan.as_deref(), Some("plus"));
        assert_eq!(l.reached, None);
        assert_eq!(l.windows.len(), 2);
        assert_eq!(l.windows[0].window, "5h");
        assert_eq!(l.windows[0].used_pct, 8.5);
        assert_eq!(
            l.windows[0].resets_at,
            DateTime::from_timestamp(1797717679, 0)
        );
        assert_eq!(l.windows[1].window, "weekly");
        assert_eq!(l.windows[1].used_pct, 52.0);
        // Only the available credit counts; ids are not kept anywhere.
        assert_eq!(l.credits.available, 1);
        assert_eq!(
            l.credits.expires,
            vec![DateTime::from_timestamp(1798276500, 0).unwrap()]
        );
        assert!(!format!("{l:?}").contains("credit-made-up"));
    }

    #[test]
    fn parsing_is_tolerant() {
        let parse = |s: &str| parse_response(&serde_json::from_str(s).unwrap());
        // No credits block, a null window, an ISO reset time, unknown fields.
        let l = parse(
            r#"{"id":2,"result":{"rateLimits":{"primary":null,"extra":1,
                "secondary":{"usedPercent":10,"windowDurationMins":10080,"resetsAt":"2026-12-24T12:08:00Z"}}}}"#,
        )
        .unwrap();
        assert_eq!(l.windows.len(), 1);
        assert_eq!(l.windows[0].resets_at, Some(t("2026-12-24T12:08:00Z")));
        assert_eq!(l.credits, Credits::default());
        // availableCount missing: counted from the list.
        let l = parse(
            r#"{"id":2,"result":{"rateLimits":{"rateLimitReachedType":"primary"},
                "rateLimitResetCredits":{"credits":[{"status":"available","expiresAt":1798276500}]}}}"#,
        )
        .unwrap();
        assert_eq!(l.reached.as_deref(), Some("primary"));
        assert_eq!(l.credits.available, 1);
        // Errors and empty answers are failures.
        assert!(parse(r#"{"id":2,"error":{"code":-32600,"message":"secret detail"}}"#).is_err());
        let e = parse(r#"{"id":2,"error":{"code":-32600,"message":"secret detail"}}"#)
            .unwrap_err()
            .to_string();
        assert!(e.contains("-32600") && !e.contains("secret"), "{e}");
        assert!(parse(r#"{"id":2,"result":{}}"#).is_err());
        assert!(
            parse(r#"{"id":2,"result":{"rateLimits":{"primary":null,"secondary":null}}}"#).is_err()
        );
    }

    #[test]
    fn the_conversation_sends_only_the_three_messages() {
        let (tx, rx) = mpsc::channel();
        // Server noise first, then both answers.
        for line in [
            r#"{"method":"some/notification","params":{}}"#,
            "not json at all",
            r#"{"id":1,"result":{"userAgent":"made-up"}}"#,
            r#"{"id":7,"result":{}}"#,
            RESPONSE.replace('\n', "").as_str(),
        ] {
            tx.send(line.to_string()).unwrap();
        }
        let mut written: Vec<u8> = Vec::new();
        let l = converse(&mut written, &rx, Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(l.windows.len(), 2);
        let text = String::from_utf8(written).unwrap();
        let methods: Vec<String> = text
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(methods, ALLOWED_METHODS);
    }

    #[test]
    fn a_silent_or_refusing_server_is_an_error() {
        let (tx, rx) = mpsc::channel::<String>();
        let mut sink: Vec<u8> = Vec::new();
        let e = converse(&mut sink, &rx, Instant::now() + Duration::from_millis(50))
            .unwrap_err()
            .to_string();
        assert!(e.contains("did not answer"), "{e}");
        drop(tx);
        let e = converse(&mut sink, &rx, Instant::now() + Duration::from_secs(1))
            .unwrap_err()
            .to_string();
        assert!(e.contains("closed"), "{e}");

        let (tx, rx) = mpsc::channel();
        tx.send(r#"{"id":1,"error":{"code":-1,"message":"no"}}"#.to_string())
            .unwrap();
        let mut sink: Vec<u8> = Vec::new();
        let e = converse(&mut sink, &rx, Instant::now() + Duration::from_secs(1))
            .unwrap_err()
            .to_string();
        assert!(e.contains("refused to initialize"), "{e}");
        // Nothing but `initialize` was sent.
        assert_eq!(String::from_utf8(sink).unwrap().lines().count(), 1);
    }
}
