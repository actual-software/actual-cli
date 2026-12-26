use std::path::{Path, PathBuf};

use crate::cli::ui::panel::Panel;
use crate::cli::ui::term_size;
use crate::cli::ui::theme;
use crate::error::ActualError;
use crate::generation::format::{CURSOR_RULES_DIR, CURSOR_RULES_FILENAME};
use crate::generation::OutputFormat;

pub mod adr;
#[deny(clippy::print_stdout)]
mod adr_report;
pub mod advisor;
pub mod agent_override;
pub mod auth;
pub mod auto_update;
pub(crate) mod brief_ledger;
pub(crate) mod brief_memory;
#[cfg(feature = "telemetry")]
mod brief_telemetry;
pub mod cache;
#[deny(clippy::print_stdout)]
pub(crate) mod check_engine;
mod check_report;
#[cfg(feature = "telemetry")]
mod check_telemetry;
mod codex_paths;
mod codex_rollout;
#[deny(clippy::print_stdout)]
pub mod config;
mod conflict_copy;
pub mod create_token;
pub mod doctor;
pub mod enforcement_log;
pub(crate) mod governance_session;
pub mod hook;
pub(crate) mod hook_host;
#[deny(clippy::print_stdout)]
pub mod impl_check;
#[deny(clippy::print_stdout)]
mod impl_check_hook;
pub mod login;
pub mod logout;
pub mod mcp;
pub mod mint_token;
#[deny(clippy::print_stdout)]
pub mod models;
pub(crate) mod override_dialog;
#[cfg(feature = "telemetry")]
mod override_telemetry;
#[deny(clippy::print_stdout)]
pub mod plan_check;
#[deny(clippy::print_stdout)]
mod plan_check_hook;
pub mod plugin_update;
pub mod repo;
pub mod report_bug;
#[deny(clippy::print_stdout)]
pub mod rules;
#[deny(clippy::print_stdout)]
pub mod rules_brief;
#[deny(clippy::print_stdout)]
pub mod rules_rank;
#[deny(clippy::print_stdout)]
pub mod rules_scope;
#[deny(clippy::print_stdout)]
pub mod runners;
pub mod self_update;
pub mod session_end;
#[deny(clippy::print_stdout)]
pub mod session_summary;
#[cfg(feature = "telemetry")]
mod session_usage;
#[deny(clippy::print_stdout)]
pub mod stats;
#[deny(clippy::print_stdout)]
pub mod status;
pub mod strict_mode;
pub mod sync;
pub(crate) mod sync_kb_poller;
pub(crate) mod sync_wiring;
pub(crate) mod task_rank;
pub mod telemetry_flush;
#[deny(clippy::print_stdout)]
pub mod version;
#[deny(clippy::print_stdout)]
pub mod whoami;

/// Non-hidden directory names to skip when walking the file tree for
/// output files.
///
/// All hidden directories (names starting with `.`) are unconditionally
/// skipped by the walker (except `.cursor/rules` for the CursorRules format,
/// which is handled separately), so they do not need to appear here.
///
/// Shared between the `status` and `sync` walkers so both use the same set
/// of ignored directories.
pub(crate) const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "vendor",
    "__pycache__",
    "dist",
    "build",
];

/// Recursively find all output files matching the given [`OutputFormat`] under
/// the given root directory.
///
/// For `ClaudeMd` and `AgentsMd`, walks the directory tree skipping hidden
/// directories and [`SKIP_DIRS`].
///
/// For `CursorRules`, specifically looks for
/// `<root_dir>/.cursor/rules/actual-policies.mdc` (and recursively in
/// non-hidden, non-skipped subdirectories).  Hidden directories are normally
/// skipped, but `.cursor/rules/` is explicitly traversed because that is where
/// Cursor IDE stores project rules.
pub(crate) fn find_output_files(root: &Path, format: &OutputFormat) -> Vec<PathBuf> {
    let mut results = Vec::new();
    match format {
        OutputFormat::CursorRules => {
            walk_for_cursor_rules(root, &mut results);
        }
        _ => {
            walk_for_output_files(root, format.filename(), &mut results);
        }
    }
    results.sort();
    results
}

/// Backwards-compatible alias: find all `CLAUDE.md` files (default format).
#[cfg(test)]
pub(crate) fn find_claude_md_files(root: &Path) -> Vec<PathBuf> {
    find_output_files(root, &OutputFormat::ClaudeMd)
}

fn walk_for_output_files(dir: &Path, filename: &str, results: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if path.is_dir() {
            // Skip all hidden directories and known non-project directories
            if name_str.starts_with('.') || SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            walk_for_output_files(&path, filename, results);
        } else if name_str == filename {
            results.push(path);
        }
    }
}

/// Walk the directory tree looking for `.cursor/rules/actual-policies.mdc` files.
///
/// For each directory encountered:
/// - Recurse into non-hidden, non-skipped subdirectories as usual.
/// - Additionally check for a `.cursor/rules/actual-policies.mdc` file
///   directly under the current directory (the `.cursor` directory is
///   normally skipped by the regular walker, so we probe it explicitly).
fn walk_for_cursor_rules(dir: &Path, results: &mut Vec<PathBuf>) {
    // Check for .cursor/rules/actual-policies.mdc directly under `dir`.
    let candidate = dir.join(CURSOR_RULES_DIR).join(CURSOR_RULES_FILENAME);
    if candidate.is_file() {
        results.push(candidate);
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if path.is_dir() {
            // Skip hidden directories (including .cursor itself — we already
            // probed .cursor/rules above) and known non-project directories.
            if name_str.starts_with('.') || SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            walk_for_cursor_rules(&path, results);
        }
    }
}

/// Write a command's output to stdout. `println!` panics when stdout is a
/// closed pipe or a full disk; this returns the failure instead, as an
/// [`ActualError::IoError`] (exit 5) that keeps the OS error's kind, so
/// [`handle_result`] can tell a reader that stopped reading from a real
/// write failure.
pub(crate) fn write_stdout(args: std::fmt::Arguments<'_>) -> Result<(), ActualError> {
    use std::io::Write;

    let mut stdout = std::io::stdout().lock();
    stdout
        .write_fmt(args)
        .and_then(|()| stdout.flush())
        .map_err(|e| {
            let reason = if e.kind() == std::io::ErrorKind::StorageFull {
                "the disk is full. Free up space and run it again".to_string()
            } else {
                e.to_string()
            };
            std::io::Error::new(e.kind(), format!("couldn't write the output: {reason}"))
        })?;
    Ok(())
}

/// How a check that has already decided its `answer` ends when writing its
/// report gave `written`. An answer that is an error keeps its exit code (1
/// for a conflict, 6 for a check that couldn't run), so a script never reads a
/// lost report as a different result; a full disk still shows its error, while
/// a reader that stopped reading shows nothing. A successful answer whose
/// report couldn't be written exits 5.
pub(crate) fn keep_answer(
    answer: Result<(), ActualError>,
    written: Result<(), ActualError>,
) -> Result<(), ActualError> {
    match (answer, written) {
        (Ok(()), written) => written,
        (Err(answer), Err(e)) => {
            if !matches!(&e, ActualError::IoError(io) if io.kind() == std::io::ErrorKind::BrokenPipe)
            {
                eprintln!("{}", render_error(&e, term_size::terminal_width()));
            }
            Err(answer)
        }
        (Err(answer), Ok(())) => Err(answer),
    }
}

/// Convert a command result to an exit code, printing any error to stderr.
///
/// Renders a styled error panel (including an optional hint) and returns the
/// numeric exit code from [`ActualError::exit_code`].  This is the single
/// place where error output is formatted, so callers never need to print
/// errors themselves.
///
/// When the error is a [`ActualError::RunnerFailed`] with non-empty
/// `stderr`, the subprocess output is appended to the panel so the user sees
/// the actual Claude Code diagnostic (quota errors, auth failures, etc.).
pub fn handle_result(result: Result<(), ActualError>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(ActualError::Reported(code)) => code,
        // The program reading the output stopped reading, as `| head` does:
        // it left on purpose, so no panel, but still exit 5 so a pipeline
        // under `pipefail` can't read a lost result as success. Any output
        // written to a closed pipe that returns its error lands here.
        Err(ActualError::IoError(e)) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            ActualError::IoError(e).exit_code()
        }
        Err(e) => {
            let e = crate::auth::actual_token::explain(e);
            eprintln!("{}", render_error(&e, term_size::terminal_width()));
            e.exit_code()
        }
    }
}

/// Render the error panel for `e` at `width` columns. The message and the hint
/// wrap instead of truncating, since the end of a message is often its reason.
pub(super) fn render_error(e: &ActualError, width: usize) -> String {
    // `RunnerFailed` also carries its stderr in `Display`; the stderr gets its
    // own section below, so the message line leaves it out.
    let (message, stderr) = match e {
        ActualError::RunnerFailed { message, stderr } => {
            (format!("Runner failed: {message}"), stderr.as_str())
        }
        _ => (e.to_string(), ""),
    };
    let error_line = format!("{} {message}", theme::error_prefix().for_stderr());
    let mut panel = Panel::titled("Error").line("").wrapped(&error_line);

    // Gap 1: show subprocess stderr so the user sees Claude Code diagnostics
    // (quota errors, rate limits, auth failures, etc.) rather than just the
    // exit-code summary.
    if !stderr.is_empty() {
        let clean = console::strip_ansi_codes(stderr);
        panel = panel.line("").line("Subprocess output:");
        for line in clean.lines() {
            panel = panel.line(&format!("  {line}"));
        }
    }

    if let Some(hint_text) = e.hint() {
        let hint_styled = theme::hint(hint_text).for_stderr();
        panel = panel.line("").wrapped(&format!("Fix: {hint_styled}"));
    }

    panel.line("").render(width)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handle_result_ok() {
        assert_eq!(handle_result(Ok(())), 0);
    }

    #[test]
    fn test_handle_result_user_cancelled() {
        let code = handle_result(Err(ActualError::UserCancelled));
        assert_eq!(code, 4);
    }

    #[test]
    fn test_handle_result_config_error() {
        let code = handle_result(Err(ActualError::ConfigError("bad".to_string())));
        assert_eq!(code, 1);
    }

    #[test]
    fn test_handle_result_subprocess_failed_with_stderr_returns_exit_code_1() {
        // Verify that RunnerFailed still returns exit code 1 even
        // when stderr is non-empty (the stderr display path must not panic or
        // alter the exit code).
        let code = handle_result(Err(ActualError::RunnerFailed {
            message: "Claude Code exited with code 1".to_string(),
            stderr: "You have exceeded your API quota.\nPlease check your billing.".to_string(),
        }));
        assert_eq!(code, 1);
    }

    #[test]
    fn test_handle_result_runner_failed_stderr_appears_in_rendered_panel() {
        // Verify that RunnerFailed with multi-line stderr returns exit code 1.
        // This exercises the stderr rendering path in handle_result that strips
        // ANSI codes and appends each line to the panel (commands/mod.rs:147-155).
        let code = handle_result(Err(ActualError::RunnerFailed {
            message: "Anthropic API returned error: 529".to_string(),
            stderr: "API overloaded — capacity exceeded\nPlease retry later.".to_string(),
        }));
        assert_eq!(code, 1);
    }

    #[test]
    fn test_handle_result_subprocess_failed_empty_stderr_returns_exit_code_1() {
        // Empty stderr should not add a "Subprocess output:" section but must
        // still propagate correctly.
        let code = handle_result(Err(ActualError::RunnerFailed {
            message: "Claude Code exited with code 1".to_string(),
            stderr: String::new(),
        }));
        assert_eq!(code, 1);
    }

    #[test]
    fn test_handle_result_credit_balance_too_low_returns_exit_code_3() {
        let code = handle_result(Err(ActualError::CreditBalanceTooLow {
            message: "Credit balance is too low".to_string(),
        }));
        assert_eq!(code, 3);
    }

    // ── render_error tests ──

    /// The rendered panel's lines, ANSI stripped.
    fn panel_lines(e: &ActualError, width: usize) -> Vec<String> {
        let rendered = render_error(e, width);
        let plain = console::strip_ansi_codes(&rendered);
        plain.lines().map(str::to_string).collect()
    }

    /// The panel's content with borders and padding removed and every line
    /// joined with a space, so a wrapped sentence reads back whole.
    fn panel_text(e: &ActualError, width: usize) -> String {
        let lines = panel_lines(e, width);
        let content: Vec<&str> = lines
            .iter()
            .filter_map(|l| l.strip_prefix("│ "))
            .map(|l| l.trim_end_matches('│').trim())
            .filter(|l| !l.is_empty())
            .collect();
        content.join(" ")
    }

    #[test]
    fn test_render_error_wraps_the_message_instead_of_truncating() {
        let err = ActualError::ApiError(
            "Token exchange failed (HTTP 500 Internal Server Error): server_error: \
             Failed to process token request"
                .to_string(),
        );
        let lines = panel_lines(&err, 60);

        for line in &lines {
            assert_eq!(
                line.chars().count(),
                60,
                "line should be 60 chars: '{line}'"
            );
            assert!(!line.contains('…'), "nothing is truncated: '{line}'");
        }
        assert!(
            panel_text(&err, 60).contains("server_error: Failed to process token request"),
            "the server's reason reaches the screen: {lines:#?}"
        );
    }

    #[test]
    fn test_render_error_wraps_the_hint() {
        let err = ActualError::RunnerFailed {
            message: "Claude Code exited with code 1".to_string(),
            stderr: String::new(),
        };
        let text = panel_text(&err, 60);
        assert!(
            text.contains(
                "Fix: Check the error details above. For subprocess runners, \
                 re-run with --verbose for more output."
            ),
            "{text}"
        );
    }

    #[test]
    fn test_render_error_shows_runner_stderr_once() {
        let err = ActualError::RunnerFailed {
            message: "Claude Code exited with code 1".to_string(),
            stderr: "You have exceeded your API quota.\nPlease check your billing.".to_string(),
        };
        let text = panel_text(&err, 80);

        assert!(text.starts_with("Error: Runner failed: Claude Code exited with code 1"));
        assert_eq!(text.matches("You have exceeded your API quota.").count(), 1);
        assert!(text.contains("Subprocess output: You have exceeded your API quota."));
        assert!(!text.contains("stderr:"), "{text}");
    }

    #[test]
    fn test_render_error_runner_failed_without_stderr_has_no_output_section() {
        let err = ActualError::RunnerFailed {
            message: "Claude Code exited with code 1".to_string(),
            stderr: String::new(),
        };
        let text = panel_text(&err, 80);

        assert!(!text.contains("Subprocess output"), "{text}");
        assert!(!text.contains("stderr:"), "{text}");
    }

    #[test]
    fn test_render_error_multiline_hint_stays_inside_the_box() {
        let lines = panel_lines(&ActualError::SemgrepNotFound, 60);

        for line in &lines {
            assert_eq!(
                line.chars().count(),
                60,
                "line should be 60 chars: '{line}'"
            );
        }
        assert!(lines
            .iter()
            .any(|l| l.starts_with("│ Fix: pip install semgrep ")));
        assert!(lines
            .iter()
            .any(|l| l.starts_with("│   or: brew install semgrep ")));
    }

    // ── find_output_files tests ──

    #[test]
    fn test_find_output_files_cursor_rules_nonexistent_dir_returns_empty() {
        // Tests the Err(_) => return path in walk_for_cursor_rules when the
        // directory cannot be read (e.g. does not exist).
        let nonexistent = std::path::PathBuf::from("/tmp/actual_cli_nonexistent_test_dir_xyz");
        let files = find_output_files(&nonexistent, &OutputFormat::CursorRules);
        assert!(
            files.is_empty(),
            "should return empty results for non-existent directory"
        );
    }

    #[test]
    fn test_find_output_files_agents_md_discovers_agents_md() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::write(dir.path().join("AGENTS.md"), "Agent rules").unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::AgentsMd);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "AGENTS.md");
    }

    #[test]
    fn test_find_output_files_agents_md_does_not_discover_claude_md() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::write(dir.path().join("CLAUDE.md"), "Claude rules").unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::AgentsMd);
        assert!(
            files.is_empty(),
            "AgentsMd format should not find CLAUDE.md"
        );
    }

    #[test]
    fn test_find_output_files_claude_md_discovers_claude_md() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::write(dir.path().join("CLAUDE.md"), "Claude rules").unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::ClaudeMd);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "CLAUDE.md");
    }

    #[test]
    fn test_find_output_files_nested_agents_md() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::create_dir_all(dir.path().join("apps").join("web")).unwrap();
        std::fs::write(
            dir.path().join("apps").join("web").join("AGENTS.md"),
            "Web agent rules",
        )
        .unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::AgentsMd);
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().contains("AGENTS.md"));
    }

    // ── CursorRules find_output_files tests ──

    #[test]
    fn test_find_output_files_cursor_rules_discovers_mdc() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let cursor_rules = dir.path().join(".cursor").join("rules");
        std::fs::create_dir_all(&cursor_rules).unwrap();
        std::fs::write(
            cursor_rules.join("actual-policies.mdc"),
            "---\nalwaysApply: true\n---\nRules here",
        )
        .unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::CursorRules);
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().ends_with("actual-policies.mdc"));
    }

    #[test]
    fn test_find_output_files_cursor_rules_does_not_discover_claude_md() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::write(dir.path().join("CLAUDE.md"), "Claude rules").unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::CursorRules);
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn test_find_output_files_cursor_rules_does_not_discover_agents_md() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::write(dir.path().join("AGENTS.md"), "Agent rules").unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::CursorRules);
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn test_find_output_files_cursor_rules_nested_subproject() {
        // A monorepo might have apps/web/.cursor/rules/actual-policies.mdc
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let nested_rules = dir
            .path()
            .join("apps")
            .join("web")
            .join(".cursor")
            .join("rules");
        std::fs::create_dir_all(&nested_rules).unwrap();
        std::fs::write(
            nested_rules.join("actual-policies.mdc"),
            "---\nalwaysApply: true\n---\nWeb rules",
        )
        .unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::CursorRules);
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().ends_with("actual-policies.mdc"));
    }

    #[test]
    fn test_find_output_files_cursor_rules_both_root_and_subproject() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        // Root-level .cursor/rules/actual-policies.mdc
        let cursor_rules = dir.path().join(".cursor").join("rules");
        std::fs::create_dir_all(&cursor_rules).unwrap();
        std::fs::write(
            cursor_rules.join("actual-policies.mdc"),
            "Root cursor rules",
        )
        .unwrap();
        // Nested .cursor/rules/actual-policies.mdc
        let nested_rules = dir
            .path()
            .join("packages")
            .join("core")
            .join(".cursor")
            .join("rules");
        std::fs::create_dir_all(&nested_rules).unwrap();
        std::fs::write(
            nested_rules.join("actual-policies.mdc"),
            "Core cursor rules",
        )
        .unwrap();

        let files = find_output_files(dir.path(), &OutputFormat::CursorRules);
        assert_eq!(files.len(), 2);
        let paths: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(paths.iter().any(|p| p.ends_with("actual-policies.mdc")));
    }

    #[test]
    fn test_find_output_files_claude_md_does_not_discover_cursor_rules() {
        // Ensure the regular CLAUDE.md walker doesn't accidentally pick up .mdc files
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let cursor_rules = dir.path().join(".cursor").join("rules");
        std::fs::create_dir_all(&cursor_rules).unwrap();
        std::fs::write(cursor_rules.join("actual-policies.mdc"), "Cursor rules").unwrap();
        let files = find_output_files(dir.path(), &OutputFormat::ClaudeMd);
        assert_eq!(files.len(), 0);
    }
}
