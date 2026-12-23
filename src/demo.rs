//! Made-up sample data for the hidden `status --demo` flag.
//!
//! The README screenshot (`docs/demo-status.svg`) is rendered from this, so
//! the numbers are round and the names are obviously fake. Nothing here reads
//! a real source, a database or the clock: the output is deterministic.

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

use crate::{StatusData, agy, antigravity, claude, codex, codex_rpc, tokens};

fn t(s: &str) -> Timestamp {
    s.parse().expect("valid demo timestamp")
}

fn d(s: &str) -> Date {
    s.parse().expect("valid demo date")
}

/// The fixed "now" of the demo: 2026-12-19 18:00 (rendered in UTC).
pub fn status_data() -> StatusData {
    let now = t("2026-12-19T18:00:00Z");
    // 12 quiet days, then a week of heavier CI: the forecast runs out early.
    let mut daily: Vec<(Date, f64)> = (1..=12)
        .map(|day| (d(&format!("2026-12-{day:02}")), 0.30))
        .collect();
    let recent = [0.9, 0.9, 0.6, 0.6, 0.8, 0.8, 0.8];
    daily.extend(
        recent
            .iter()
            .enumerate()
            .map(|(i, c)| (d(&format!("2026-12-{:02}", 13 + i)), *c)),
    );
    StatusData {
        now,
        cycle_start: d("2026-12-01"),
        cycle_end: d("2027-01-01"),
        repo_costs: vec![
            ("acme/web-app".to_string(), 5.40),
            ("acme/api".to_string(), 2.70),
            ("acme/docs-site".to_string(), 0.90),
        ],
        daily,
        public_repos: 3,
        private_repos: 3,
        collected_at: Some(t("2026-12-19T17:50:00Z")),
        refusals: None,
        codex: Some(codex::CodexData {
            plan: Some("plus".to_string()),
            reached: None,
            last_seen: Some(t("2026-12-19T17:50:00Z")),
            windows: vec![
                codex::WindowState {
                    window: "5h".to_string(),
                    used_pct: 30.0,
                    resets_at: Some(t("2026-12-19T22:00:00Z")),
                },
                codex::WindowState {
                    window: codex::WEEKLY.to_string(),
                    used_pct: 57.0,
                    resets_at: Some(t("2026-12-24T12:00:00Z")),
                },
            ],
            from_logs: false,
            credits: codex_rpc::Credits {
                available: 1,
                expires: vec![t("2026-12-26T00:00:00Z")],
            },
        }),
        codex_collected: true,
        antigravity: Some(antigravity::AntigravityData {
            state: antigravity::State::Ok,
            today: d("2026-12-19"),
            days: vec![
                (d("2026-12-19"), 3, 40),
                (d("2026-12-18"), 2, 25),
                (d("2026-12-17"), 4, 60),
                (d("2026-12-16"), 1, 10),
            ],
            quota: Some(agy::QuotaData {
                state: agy::QuotaState::Ok,
                checked: Some(t("2026-12-19T17:50:00Z")),
                buckets: vec![agy::BucketState {
                    id: "gemini-weekly".to_string(),
                    group: "Gemini Models".to_string(),
                    label: "weekly".to_string(),
                    used_pct: 24.0,
                    resets_at: Some(t("2026-12-21T21:00:00Z")),
                }],
            }),
        }),
        claude: Some(claude::ClaudeData {
            last_seen: Some(t("2026-12-19T17:50:00Z")),
            windows: vec![
                claude::WindowState {
                    window: claude::FIVE_HOURS.to_string(),
                    used_pct: 52.0,
                    resets_at: Some(t("2026-12-19T21:00:00Z")),
                },
                claude::WindowState {
                    window: claude::SEVEN_DAYS.to_string(),
                    used_pct: 48.0,
                    resets_at: Some(t("2026-12-24T07:00:00Z")),
                },
                claude::WindowState {
                    window: claude::FABLE_WEEK.to_string(),
                    used_pct: 13.0,
                    resets_at: Some(t("2026-12-24T07:00:00Z")),
                },
            ],
            disabled: None,
        }),
        claude_tokens: Some(tokens::Totals {
            today: 1_200_000,
            week: 9_800_000,
            models: vec![
                ("opus".to_string(), 6_000_000),
                ("sonnet".to_string(), 3_000_000),
                ("haiku".to_string(), 800_000),
            ],
        }),
        codex_tokens: Some(tokens::Totals {
            today: 400_000,
            week: 3_100_000,
            models: vec![("gpt".to_string(), 3_100_000)],
        }),
        problems: vec![],
    }
}

/// The `status` text and exit code for the demo data.
pub fn render() -> (String, u8) {
    crate::render_status(&status_data(), &TimeZone::UTC)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn demo_status_has_every_section_and_is_deterministic() {
        let (text, code) = render();
        assert_eq!(code, 2, "{text}");
        for needle in [
            "GitHub Actions, billing cycle 2026-12-01 to 2026-12-31",
            "acme/web-app",
            "acme/api",
            "acme/docs-site",
            "WARNING: over 80% used or projected to run out",
            "Codex (plan: plus): 5h 30%",
            "weekly 57%",
            "1 free full reset available",
            "Codex tokens: today 400k",
            "Antigravity: today 3 conversations",
            "Antigravity quota: Gemini Models weekly 24% used",
            "Claude Code: session 52%",
            "week 48%",
            "Fable week 13%",
            "Claude Code tokens: today 1.2M",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in\n{text}");
        }
        assert_eq!(render(), (text, code));
    }

    // ---- terminal screenshot as SVG -----------------------------------

    const FONT_PX: f64 = 11.0;
    const CHAR_W: f64 = 6.7; // generous for DejaVu Sans Mono at 11 px
    const LINE_H: f64 = 17.0;
    const TITLE_H: f64 = 36.0;

    fn escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
            // Non-breaking spaces keep the column alignment in every renderer.
            .replace(' ', "\u{a0}")
    }

    fn colour(line: &str) -> &'static str {
        if line.starts_with("CRITICAL") {
            "#ff7b72"
        } else if line.starts_with("WARNING") || line.starts_with("STALE") {
            "#e3b341"
        } else if line.starts_with("Codex (")
            || line.starts_with("Antigravity")
            || line.starts_with("Claude Code:")
        {
            "#7ee787"
        } else if line.contains(" tokens: ")
            || line.starts_with("Estimate")
            || line.starts_with("Collected")
            || line.starts_with("At the month")
        {
            "#8b949e"
        } else {
            "#c9d1d9"
        }
    }

    /// A terminal-window style SVG that shows `command` and its `output`.
    fn render_svg(command: &str, output: &str) -> String {
        let lines: Vec<&str> = output.trim_end_matches('\n').split('\n').collect();
        let longest = lines
            .iter()
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(0)
            .max(command.chars().count() + 2);
        let width = (longest as f64 * CHAR_W + 48.0).max(900.0).ceil();
        let height = TITLE_H + 24.0 + (lines.len() as f64 + 1.0) * LINE_H + 20.0;
        let mut s = String::new();
        s.push_str(&format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" \
             viewBox=\"0 0 {width} {height}\" role=\"img\" aria-label=\"agent-meter status, demo data\">\n"
        ));
        s.push_str(&format!(
            "<rect width=\"{width}\" height=\"{height}\" rx=\"10\" fill=\"#0d1117\"/>\n"
        ));
        s.push_str(&format!(
            "<path d=\"M0 {TITLE_H}V10a10 10 0 0 1 10-10H{}a10 10 0 0 1 10 10V{TITLE_H}z\" fill=\"#161b22\"/>\n",
            width - 10.0
        ));
        for (i, c) in ["#ff5f56", "#ffbd2e", "#27c93f"].iter().enumerate() {
            s.push_str(&format!(
                "<circle cx=\"{}\" cy=\"18\" r=\"6\" fill=\"{c}\"/>\n",
                22 + i * 20
            ));
        }
        s.push_str(&format!(
            "<text x=\"{}\" y=\"22\" font-family=\"-apple-system, 'Segoe UI', sans-serif\" \
             font-size=\"12\" fill=\"#8b949e\" text-anchor=\"middle\">agent-meter (demo data)</text>\n",
            width / 2.0
        ));
        s.push_str(&format!(
            "<g font-family=\"'DejaVu Sans Mono', Consolas, Menlo, monospace\" font-size=\"{FONT_PX}\" \
             xml:space=\"preserve\" style=\"white-space:pre\">\n"
        ));
        let mut y = TITLE_H + 28.0;
        s.push_str(&format!(
            "<text x=\"24\" y=\"{y}\" fill=\"#c9d1d9\"><tspan fill=\"#7ee787\">$</tspan> {}</text>\n",
            escape(command)
        ));
        for line in lines {
            y += LINE_H;
            if line.is_empty() {
                continue;
            }
            s.push_str(&format!(
                "<text x=\"24\" y=\"{y}\" fill=\"{}\">{}</text>\n",
                colour(line),
                escape(line)
            ));
        }
        s.push_str("</g>\n</svg>\n");
        s
    }

    fn svg_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/demo-status.svg")
    }

    fn demo_svg() -> String {
        render_svg("agent-meter status", &render().0)
    }

    /// Regenerate the README picture:
    /// `cargo test regenerate_demo_svg -- --ignored`
    #[test]
    #[ignore = "writes docs/demo-status.svg"]
    fn regenerate_demo_svg() {
        std::fs::write(svg_path(), demo_svg()).unwrap();
    }

    #[test]
    fn committed_demo_svg_is_up_to_date() {
        let on_disk = std::fs::read_to_string(svg_path()).expect(
            "docs/demo-status.svg is missing: run `cargo test regenerate_demo_svg -- --ignored`",
        );
        assert_eq!(
            on_disk.replace("\r\n", "\n"),
            demo_svg(),
            "docs/demo-status.svg is stale: run `cargo test regenerate_demo_svg -- --ignored`"
        );
    }

    #[test]
    fn svg_escapes_xml() {
        let svg = render_svg("x", "a < b & c > \"d\"\n");
        assert!(svg.contains("a\u{a0}&lt;\u{a0}b\u{a0}&amp;\u{a0}c\u{a0}&gt;\u{a0}&quot;d&quot;"));
    }
}
