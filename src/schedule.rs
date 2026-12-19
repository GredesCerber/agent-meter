//! Windows Task Scheduler integration (`schedule install|remove|status`).
//! The argument builders are pure and compiled everywhere; only `run` is Windows-specific.
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::Path;

pub const TASK_NAME: &str = "agent-meter";
pub const DEFAULT_EVERY: u32 = 60;
pub const MIN_EVERY: u32 = 15;

/// The command line the task runs: no console window (`conhost --headless`),
/// so nothing flashes on screen every hour.
pub fn task_command(exe: &Path) -> String {
    format!(
        "conhost.exe --headless \"{}\" collect --notify",
        exe.display()
    )
}

/// Arguments for `schtasks /Create`. Runs only while the user is logged on
/// (no /RU), which toasts require.
pub fn create_args(exe: &Path, every_minutes: u32) -> Vec<String> {
    [
        "/Create",
        "/F",
        "/SC",
        "MINUTE",
        "/MO",
        &every_minutes.to_string(),
        "/TN",
        TASK_NAME,
        "/TR",
        &task_command(exe),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// PowerShell that fixes the laptop-hostile defaults `schtasks /Create` leaves:
/// run on battery, catch up a missed run after sleep, and stop a hung collect.
pub fn settings_script() -> String {
    format!(
        "$s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries \
         -StartWhenAvailable -ExecutionTimeLimit (New-TimeSpan -Minutes 15); \
         Set-ScheduledTask -TaskName '{TASK_NAME}' -Settings $s | Out-Null"
    )
}

pub fn delete_args() -> Vec<String> {
    ["/Delete", "/TN", TASK_NAME, "/F"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

pub fn query_args() -> Vec<String> {
    ["/Query", "/TN", TASK_NAME, "/FO", "LIST"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// True when the exe sits in a cargo `target` directory, which a rebuild or
/// `cargo clean` can replace or delete under the scheduled task.
pub fn is_unstable_location(exe: &Path) -> bool {
    exe.components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case("target"))
}

/// What `--dry-run` prints.
pub fn display_command(args: &[String]) -> String {
    let quoted: Vec<String> = args
        .iter()
        .map(|a| {
            if a.contains(' ') {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect();
    format!("schtasks {}", quoted.join(" "))
}

#[cfg(windows)]
pub fn run(action: &crate::ScheduleAction) -> anyhow::Result<u8> {
    use crate::ScheduleAction;
    match action {
        ScheduleAction::Install { every, dry_run } => {
            let exe = std::env::current_exe()?;
            let args = create_args(&exe, *every);
            if is_unstable_location(&exe) {
                eprintln!(
                    "warning: {} is inside a build `target` directory and may disappear on \
                     rebuild; run `cargo install --path .` and install the schedule from there",
                    exe.display()
                );
            }
            if *dry_run {
                println!("{}", display_command(&args));
                return Ok(0);
            }
            let code = schtasks(&args)?;
            if code == 0 {
                let ok = std::process::Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        &settings_script(),
                    ])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !ok {
                    eprintln!(
                        "warning: could not adjust task settings (battery, catch-up, time limit); \
                         the task may skip runs on battery"
                    );
                }
                println!(
                    "Scheduled `agent-meter collect --notify` every {every} min while you are \
                     logged on.\nRemove it with: agent-meter schedule remove"
                );
            }
            Ok(code)
        }
        ScheduleAction::Remove => schtasks(&delete_args()),
        ScheduleAction::Status => schtasks(&query_args()),
    }
}

/// Run schtasks with inherited output; returns its exit code.
#[cfg(windows)]
fn schtasks(args: &[String]) -> anyhow::Result<u8> {
    let status = std::process::Command::new("schtasks")
        .args(args)
        .status()
        .map_err(|e| anyhow::anyhow!("cannot run schtasks: {e}"))?;
    Ok(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1))
}

#[cfg(not(windows))]
pub fn run(_action: &crate::ScheduleAction) -> anyhow::Result<u8> {
    eprintln!(
        "scheduling is only automated on Windows; use cron with `agent-meter collect --notify`"
    );
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn settings_allow_battery_and_catch_up() {
        let s = settings_script();
        assert!(s.contains("-AllowStartIfOnBatteries"));
        assert!(s.contains("-DontStopIfGoingOnBatteries"));
        assert!(s.contains("-StartWhenAvailable"));
        assert!(s.contains("-TaskName 'agent-meter'"));
    }

    #[test]
    fn command_is_headless_and_quoted() {
        let exe = PathBuf::from(r"C:\Program Files\am\agent-meter.exe");
        assert_eq!(
            task_command(&exe),
            r#"conhost.exe --headless "C:\Program Files\am\agent-meter.exe" collect --notify"#
        );
    }

    #[test]
    fn create_args_have_interval_and_name() {
        let args = create_args(Path::new(r"C:\bin\agent-meter.exe"), 30);
        assert_eq!(
            &args[..8],
            [
                "/Create",
                "/F",
                "/SC",
                "MINUTE",
                "/MO",
                "30",
                "/TN",
                "agent-meter"
            ]
        );
        assert_eq!(args[8], "/TR");
        assert!(args[9].ends_with("collect --notify"));
        assert!(
            !args.iter().any(|a| a == "/RU"),
            "must run as the logged-on user"
        );
    }

    #[test]
    fn delete_and_query_args() {
        assert_eq!(delete_args(), ["/Delete", "/TN", "agent-meter", "/F"]);
        assert_eq!(
            query_args(),
            ["/Query", "/TN", "agent-meter", "/FO", "LIST"]
        );
    }

    #[test]
    fn target_dir_is_unstable() {
        let built: PathBuf = ["w", "agent-meter", "target", "debug", "agent-meter.exe"]
            .iter()
            .collect();
        assert!(is_unstable_location(&built));
        assert!(is_unstable_location(Path::new(
            "/w/Target/release/agent-meter"
        )));
        assert!(!is_unstable_location(Path::new(
            r"C:\Users\x\.cargo\bin\agent-meter.exe"
        )));
    }

    #[test]
    fn dry_run_display_quotes_spaces() {
        let args = create_args(Path::new(r"C:\bin\agent-meter.exe"), 60);
        let shown = display_command(&args);
        assert!(shown.starts_with("schtasks /Create /F /SC MINUTE /MO 60 /TN agent-meter /TR \""));
        assert!(shown.ends_with("collect --notify\""));
    }
}
