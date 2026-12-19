//! Helpers for running other CLIs (Claude Code, Codex): finding the
//! executable, starting it without a console window, draining its output and
//! killing the whole process tree on a timeout.
//!
//! Children are always started directly with an argument list, never through
//! a shell, so nothing (a leading `/` for example) is rewritten on the way.

use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// Where the CLI `name` is: `override_path` (an environment variable's value),
/// else the first match in the `path_var` folders and then `extra_dirs`.
///
/// On Windows a real `name.exe` wins over an npm shim `name.cmd` (the
/// extensionless sh shim next to it cannot be started by Windows at all). On
/// other systems the plain `name` is used.
pub fn find_exe(
    name: &str,
    override_path: Option<OsString>,
    path_var: Option<OsString>,
    extra_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut dirs: Vec<PathBuf> = path_var
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(extra_dirs.iter().cloned());
    let groups: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), format!("{name}.cmd")]
    } else {
        vec![name.to_string()]
    };
    for file in &groups {
        for dir in &dirs {
            let p = dir.join(file);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// `~/.local/bin`, where Claude Code's own installer puts `claude`.
pub fn home_local_bin() -> Vec<PathBuf> {
    directories::BaseDirs::new()
        .map(|d| vec![d.home_dir().join(".local").join("bin")])
        .unwrap_or_default()
}

/// Do not open a console window for the child (Windows only).
pub fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// A command for `exe`. An npm `.cmd` shim cannot be started by
/// `CreateProcess` alone; Rust runs it through `cmd.exe` itself, with the
/// arguments escaped for that shell, when the path ends in `.cmd` or `.bat`.
pub fn command(exe: &std::path::Path) -> Command {
    let mut cmd = Command::new(exe);
    no_window(&mut cmd);
    cmd
}

/// Kill the child and everything it started. On Windows `taskkill /T /F`
/// walks the tree (a `.cmd` shim leaves a grandchild that `Child::kill` alone
/// would orphan); elsewhere only the child itself is killed.
pub fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let mut kill = Command::new("taskkill");
        kill.args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        no_window(&mut kill);
        let _ = kill.status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Read a stream to its end on a thread; the bytes arrive on the channel.
pub fn drain<R: Read + Send + 'static>(mut r: R) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

pub struct Captured {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run `cmd` to completion with stdin closed and both outputs captured. On
/// `timeout` the process tree is killed and an error is returned.
pub fn run_capture(mut cmd: Command, timeout: Duration, what: &str) -> Result<Captured> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("starting {what}"))?;
    let out = drain(child.stdout.take().context("no stdout")?);
    let err = drain(child.stderr.take().context("no stderr")?);
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if started.elapsed() > timeout {
            kill_tree(&mut child);
            bail!("{what} timed out after {} s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let grace = Duration::from_secs(5);
    Ok(Captured {
        status,
        stdout: out.recv_timeout(grace).unwrap_or_default(),
        stderr: err.recv_timeout(grace).unwrap_or_default(),
    })
}

/// The first non-blank line of `bytes`, at most `n` characters.
pub fn first_line(bytes: &[u8], n: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut out: String = line.trim().chars().take(n).collect();
    if line.trim().chars().count() > n {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agent-meter-test-proc-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file_name(stem: &str, ext: &str) -> String {
        if cfg!(windows) {
            format!("{stem}.{ext}")
        } else {
            stem.to_string()
        }
    }

    #[test]
    fn find_exe_prefers_override_then_path_then_extra_dirs() {
        let a = tmp("find-a");
        let b = tmp("find-b");
        let extra = tmp("find-extra");
        let on_path = b.join(file_name("tool", "exe"));
        std::fs::write(&on_path, b"").unwrap();
        let in_extra = extra.join(file_name("tool", "exe"));
        std::fs::write(&in_extra, b"").unwrap();
        let custom = a.join("custom");
        std::fs::write(&custom, b"").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        let extras = [extra.clone()];

        let os = |p: &Path| Some(p.as_os_str().to_owned());
        assert_eq!(
            find_exe("tool", os(&custom), Some(path.clone()), &extras),
            Some(custom.clone())
        );
        // A bad override falls through to PATH, then to the extra folders.
        assert_eq!(
            find_exe("tool", os(&a.join("nope")), Some(path.clone()), &extras),
            Some(on_path.clone())
        );
        assert_eq!(find_exe("tool", None, None, &extras), Some(in_extra));
        assert_eq!(find_exe("tool", None, None, &[]), None);
        assert_eq!(find_exe("other", None, Some(path), &extras), None);
        for d in [a, b, extra] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[cfg(windows)]
    #[test]
    fn exe_beats_cmd_shim_and_shim_is_a_fallback() {
        let a = tmp("shim-a");
        let b = tmp("shim-b");
        std::fs::write(a.join("tool.cmd"), b"").unwrap();
        // The extensionless sh shim is not runnable on Windows and is ignored.
        std::fs::write(a.join("tool"), b"").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(
            find_exe("tool", None, Some(path.clone()), &[]),
            Some(a.join("tool.cmd"))
        );
        std::fs::write(b.join("tool.exe"), b"").unwrap();
        assert_eq!(
            find_exe("tool", None, Some(path), &[]),
            Some(b.join("tool.exe"))
        );
        for d in [a, b] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn first_line_is_capped() {
        assert_eq!(first_line(b"\n  hello  \nworld", 100), "hello");
        assert_eq!(first_line(b"abcdef", 3), "abc…");
        assert_eq!(first_line(b"", 3), "");
    }
}
