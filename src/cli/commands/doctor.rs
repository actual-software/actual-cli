//! `actual doctor`: one read-only pass over what the CLI and the plugin need,
//! for a person or an agent working out why something doesn't run.
//!
//! It never changes a file, a setting or a sign-in, and never prints a secret:
//! a sensitive variable shows only as set or not set, and a switch's value
//! only when it is a word such as `on` or a short number. Findings never fail
//! the command; it exits 0 whatever it finds.

use std::path::Path;
use std::process::Command;

use crate::error::ActualError;

fn pass(text: &str) {
    println!("  [PASS] {text}");
}
fn fail(text: &str) {
    println!("  [FAIL] {text}");
}
fn info(text: &str) {
    println!("  [INFO] {text}");
}
fn warn(text: &str) {
    println!("  [WARN] {text}");
}
fn section(title: &str) {
    println!("\n=== {title} ===");
}

/// Where `name` is on the PATH, as a shell's `command -v` finds it.
fn on_path(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                candidate
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            }
            #[cfg(not(unix))]
            {
                candidate.is_file()
            }
        })
}

fn check_binary(name: &str) {
    match on_path(name) {
        Some(path) => pass(&format!("{name} found at {}", path.display())),
        None => fail(&format!("{name} not found in PATH")),
    }
}

/// Run this same CLI with `args` and show each line it prints as info.
fn show_command(args: &[&str]) {
    let output = std::env::current_exe()
        .ok()
        .and_then(|exe| Command::new(exe).args(args).output().ok());
    let Some(output) = output else {
        info(&format!("(could not run actual {})", args.join(" ")));
        return;
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        // A line that could carry a key's value shows the field only.
        let lower = line.to_lowercase();
        if lower.contains("api_key") && (line.contains("sk-") || line.contains("key-")) {
            let field = line.split(':').next().unwrap_or(line);
            info(&format!("{field}: [REDACTED]"));
        } else {
            info(line);
        }
    }
}

/// The plugin's `ACTUAL_*` switches: name, what it accepts, its default,
/// its `/plugin` row, the value that turns a check off or approves for the
/// user, and what it controls. Keep it in step with `actual hook`.
type Switch = (
    &'static str,
    Accepts,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    &'static str,
);
const SWITCHES: &[Switch] = &[
    (
        "ACTUAL_HOOKS",
        Accepts::OnOff,
        "on",
        Some("allHooks"),
        Some("off"),
        "all of the plugin's hooks, both checks included",
    ),
    (
        "ACTUAL_CLI_INSTALL",
        Accepts::Off,
        "on",
        None,
        None,
        "the plugin installing the CLI when a session starts without it",
    ),
    (
        "ACTUAL_PLAN_GATE",
        Accepts::Off,
        "on",
        None,
        Some("off"),
        "all of the plugin's hooks (old name for ACTUAL_HOOKS)",
    ),
    (
        "ACTUAL_PLAN_CHECK",
        Accepts::OnOff,
        "on",
        Some("planCheck"),
        Some("off"),
        "the plan check",
    ),
    (
        "ACTUAL_IMPL_CHECK",
        Accepts::OnOff,
        "on",
        Some("implCheck"),
        Some("off"),
        "the check of each turn's changes",
    ),
    (
        "ACTUAL_UNATTENDED",
        Accepts::OnOff,
        "off",
        Some("unattended"),
        Some("on"),
        "approving plans for an agent nobody is watching",
    ),
    (
        "ACTUAL_RULES_BRIEF",
        Accepts::Off,
        "on",
        None,
        Some("off"),
        "rule briefing on reads and writes",
    ),
    (
        "ACTUAL_RULES_BRIEF_READS",
        Accepts::OnOff,
        "on",
        Some("briefReads"),
        Some("off"),
        "rule briefing on file reads",
    ),
    (
        "ACTUAL_RULES_BRIEF_WRITES",
        Accepts::OnOff,
        "on",
        Some("briefWrites"),
        Some("off"),
        "rule briefing on file writes",
    ),
    (
        "ACTUAL_OVERRIDE_DIALOG",
        Accepts::OnOff,
        "on",
        Some("overrideDialog"),
        None,
        "asking you how to handle a denial",
    ),
    (
        "ACTUAL_CODEX_PICKER",
        Accepts::Off,
        "on",
        None,
        None,
        "Codex only: a denial's choices shown as a picker",
    ),
    (
        "ACTUAL_GATE_RANK",
        Accepts::Off,
        "on",
        None,
        None,
        "ranking the rules before each check's judge",
    ),
    (
        "ACTUAL_PRINT_MODE",
        Accepts::OnOff,
        "auto",
        None,
        None,
        "treating the session as claude -p at the end of a turn",
    ),
    (
        "ACTUAL_ADR_REFRESH",
        Accepts::Off,
        "on",
        None,
        None,
        "refreshing the rule files before checks and briefing",
    ),
    (
        "ACTUAL_ADR_REFRESH_EVERY",
        Accepts::Seconds,
        "300",
        None,
        None,
        "seconds between refreshes on tool calls",
    ),
    (
        "ACTUAL_RULES_BRIEF_NOTICE",
        Accepts::Off,
        "on",
        None,
        None,
        "the line that says what a brief carried",
    ),
    (
        "ACTUAL_RULES_BRIEF_MAX_SESSION_CHARS",
        Accepts::Count,
        "48000",
        Some("maxSessionChars"),
        Some("0"),
        "characters briefed per session (0 turns briefing off)",
    ),
    (
        "ACTUAL_RULES_BRIEF_LIMIT",
        Accepts::Count,
        "CLI default",
        Some("limit"),
        None,
        "decisions per brief",
    ),
    (
        "ACTUAL_RULES_BRIEF_RULES_PER_DECISION",
        Accepts::Count,
        "CLI default",
        Some("rulesPerDecision"),
        None,
        "rules per decision in a brief",
    ),
    (
        "ACTUAL_RULES_BRIEF_MAX_CHARS",
        Accepts::Count,
        "CLI default",
        Some("maxChars"),
        None,
        "characters per brief",
    ),
    (
        "ACTUAL_RULES_BRIEF_MIN_SCORE",
        Accepts::Score,
        "repository default",
        Some("minScore"),
        None,
        "lowest rule score a brief keeps",
    ),
    (
        "ACTUAL_RULES_DIR",
        Accepts::Path,
        ".actual/rules",
        None,
        None,
        "the rules directory the checks and briefing read",
    ),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Accepts {
    /// `on` or `off`.
    OnOff,
    /// Only `off` does anything; `on` is the same as unset.
    Off,
    /// Whole digits, as `actual hook` reads a briefing number: `5.0` is 5.
    Count,
    /// Whole seconds, digits only.
    Seconds,
    /// A number from 0 to 1.
    Score,
    Path,
}

/// The value `actual hook` passes on for a briefing count, or `None` when it
/// ignores `value`. Keep it in step with `hook/host.rs`'s `brief`.
fn count_value(value: &str) -> Option<&str> {
    let value = value.strip_suffix(".0").unwrap_or(value);
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())).then_some(value)
}

/// Whether `actual hook` uses `value` as the rule briefs' lowest score.
fn is_score(value: &str) -> bool {
    value
        .strip_suffix(".0")
        .unwrap_or(value)
        .parse::<f64>()
        .is_ok_and(|score| (0.0..=1.0).contains(&score))
}

/// Whether `value` is safe to print: on, off, true, false, yes or no in any
/// case, or a short number. Anything else could be a path or a token.
fn is_short_setting(value: &str) -> bool {
    let words = ["on", "off", "true", "false", "yes", "no"];
    if words.iter().any(|w| value.eq_ignore_ascii_case(w)) {
        return true;
    }
    // At most nine digits, then at most six decimals.
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (whole, decimals) = match unsigned.split_once('.') {
        Some((whole, decimals)) => (whole, Some(decimals)),
        None => (unsigned, None),
    };
    let digits =
        |s: &str, max: usize| (1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    digits(whole, 9) && decimals.is_none_or(|d| digits(d, 6))
}

/// What `value` does for a switch.
fn effect(value: &str, accepts: Accepts, default: &str) -> String {
    if value.is_empty() {
        return if default.ends_with("default") {
            default.to_string()
        } else {
            format!("{default} (default)")
        };
    }
    match (accepts, value) {
        (Accepts::OnOff, "on" | "off") | (Accepts::Off, "off") => value.to_string(),
        (Accepts::Off, "on") => "on (same as not set)".into(),
        (Accepts::OnOff, _) => "ignored: accepts on/off".into(),
        (Accepts::Off, _) => "ignored: accepts off".into(),
        (Accepts::Count, v) => {
            count_value(v).map_or_else(|| "ignored: accepts a whole number".into(), str::to_string)
        }
        (Accepts::Seconds, v) if v.parse::<u64>().is_ok() => v.to_string(),
        (Accepts::Seconds, _) => "ignored: accepts whole seconds".into(),
        (Accepts::Score, v) if is_score(v) => v.to_string(),
        (Accepts::Score, _) => "ignored: accepts a number from 0 to 1".into(),
        (Accepts::Path, _) => format!("used instead of {default}"),
    }
}

fn plugin_settings(var: &dyn Fn(&str) -> String) {
    for line in settings_lines(var) {
        println!("{line}");
    }
    for warning in switch_warnings(var, |_| None, false) {
        println!("  [WARN] {warning}");
    }
}

/// Doctor already lists on/off settings. A session can also say which
/// setting actually won, including the host's own options.
pub(super) fn switch_warnings(
    var: &dyn Fn(&str) -> String,
    effective: impl Fn(&str) -> Option<bool>,
    hooks_only: bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    for &(name, accepts, default, _, _, _) in SWITCHES {
        if hooks_only && !matches!(name, "ACTUAL_HOOKS" | "ACTUAL_PLAN_GATE") {
            continue;
        }
        let value = var(name);
        if value.is_empty() || accepts == Accepts::Path {
            continue;
        }
        let (expected, kept) = match accepts {
            Accepts::OnOff | Accepts::Off => {
                if matches!(value.as_str(), "on" | "off") {
                    continue;
                }
                let Some(on) = effective(name) else { continue };
                let expected = if accepts == Accepts::Off {
                    "off"
                } else {
                    "on or off"
                };
                (expected, if on { "on" } else { "off" })
            }
            Accepts::Count if count_value(&value).is_none() => ("a whole number", default),
            Accepts::Seconds if value.parse::<u64>().is_err() => ("whole seconds", default),
            Accepts::Score if !is_score(&value) => ("a number from 0 to 1", default),
            _ => continue,
        };
        let shown = if value.len() <= 12
            && (value.bytes().all(|b| b.is_ascii_alphabetic())
                || value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b".,+-".contains(&b)))
        {
            format!("{name}={value}")
        } else {
            format!("{name} (value not shown)")
        };
        let fallback = match kept {
            "on" | "off" => format!("The setting stayed {kept}."),
            "CLI default" | "repository default" => format!("The {kept} stayed in effect."),
            _ => format!("The default ({kept}) stayed in effect."),
        };
        notes.push(format!(
            "Actual ignored {shown} (expected {expected}). {fallback}"
        ));
    }
    if hooks_only {
        return notes;
    }
    // Never look up a misspelled variable's value or put arbitrary text
    // from an environment key into the agent's context.
    for (key, _) in std::env::vars_os() {
        let Some(name) = key.to_str() else { continue };
        if !name.starts_with("ACTUAL_")
            || name == "ACTUAL_TOKEN"
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || SWITCHES.iter().any(|s| s.0 == name)
        {
            continue;
        }
        let nearest = SWITCHES
            .iter()
            .map(|s| s.0)
            .filter(|s| s.len().abs_diff(name.len()) <= 2)
            .map(|s| (strsim::levenshtein(name, s), s))
            .min();
        if let Some((0..=2, suggestion)) = nearest {
            notes.push(format!(
                "{name} isn't a plugin switch. Did you mean {suggestion}?"
            ));
        }
    }
    notes
}

/// The settings section's lines, for the switches as `var` reads them.
fn settings_lines(var: &dyn Fn(&str) -> String) -> Vec<String> {
    let mut out = vec!["  Switched off, or approving plans for you, in this shell:".to_string()];
    let warn = |out: &mut Vec<String>, text: String| out.push(format!("  [WARN] {text}"));
    let info = |out: &mut Vec<String>, text: &str| out.push(format!("  [INFO] {text}"));
    let mut flagged = 0;
    for &(name, accepts, _, _, flag, what) in SWITCHES {
        let Some(flag) = flag else { continue };
        let mut value = var(name);
        let mut shown = flag.to_string();
        // The hooks read 00 or 0.0 as 0, which turns briefing off.
        if accepts == Accepts::Count
            && count_value(&value).is_some_and(|n| n.bytes().all(|b| b == b'0'))
        {
            if is_short_setting(&value) {
                shown = value.clone();
            }
            value = "0".into();
        }
        if value == flag {
            flagged += 1;
            match flag {
                "on" => warn(&mut out, format!("{name}=on turns on: {what}")),
                "off" => warn(&mut out, format!("{name}=off turns off: {what}")),
                _ => warn(&mut out, format!("{name}={shown}: {what}")),
            }
        }
    }
    if flagged == 0 {
        out.push(
            "  [PASS] No checks are switched off in this shell, and nothing approves plans for you"
                .into(),
        );
        info(&mut out, "(A /plugin row can still do either; see below.)");
    }
    out.push("\n  Plugin switches:".into());
    for &(name, accepts, default, row, _, what) in SWITCHES {
        let value = var(name);
        let mut does = effect(&value, accepts, default);
        let shown = if value.is_empty() {
            "not set".to_string()
        } else if accepts != Accepts::Path && is_short_setting(&value) {
            value.clone()
        } else {
            // The effect column mustn't show what the value column hides.
            if does == value {
                does = "used (value not shown)".into();
            }
            "set (not shown)".to_string()
        };
        let mut what = what.to_string();
        if does.contains("default") || does.starts_with("ignored:") {
            if let Some(row) = row {
                what.push_str(&format!("; the /plugin row {row} can change this"));
            }
        }
        info(
            &mut out,
            &format!("{name:<38} {shown:<16} {does:<32} {what}"),
        );
    }
    info(
        &mut out,
        "A /plugin row is set in Claude Code and isn't visible to this command.",
    );
    info(
        &mut out,
        "A variable set in this shell wins over its row; Codex has no rows.",
    );
    out
}

fn config_file() {
    let Ok(path) = crate::config::paths::config_path() else {
        info("Config path: (could not determine)");
        info("Run `actual config path` to see why");
        return;
    };
    info(&format!("Config path: {}", path.display()));
    if !path.is_file() {
        info("Config file does not exist (using defaults)");
        return;
    }
    pass("Config file exists");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = path.metadata() {
            let perms = format!("{:o}", meta.permissions().mode() & 0o777);
            if perms == "600" {
                pass(&format!("Config file permissions: {perms} (secure)"));
            } else {
                info(&format!(
                    "Config file permissions: {perms} (expected 600 for files with API keys)"
                ));
            }
        }
    }
}

fn output_file(path: &Path, format: &str) {
    let file = path.display();
    let Ok(text) = std::fs::read_to_string(path) else {
        info(&format!("{file} does not exist"));
        return;
    };
    pass(&format!("{file} exists ({format} format)"));
    if !text.contains("managed:actual-start") {
        info(&format!("{file} exists but has no managed section markers"));
        return;
    }
    pass(&format!("{file} has managed section markers"));
    for key in ["last-synced: ", "version: "] {
        if let Some(line) = text.lines().find_map(|l| l.find(key).map(|at| &l[at..])) {
            let value: String = line
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            info(&value);
        }
    }
}

/// `url` with the user name, password or token before its host shown as
/// `***`, so `https://user:token@host/path` prints as `https://***@host/path`.
/// Only a `scheme://` URL is changed, up to the last `@` before the first `/`
/// after `://`; `git@host:path`, `file://` URLs and local paths carry no
/// secret and print as they are. From @Tj-Github30's actual-plugin#239.
fn hide_url_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://***@{host}{}", &rest[authority.len()..]),
        None => url.to_string(),
    }
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn exec() -> Result<(), ActualError> {
    section("actual CLI");
    match std::env::current_exe() {
        Ok(exe) => pass(&format!("actual running from {}", exe.display())),
        Err(_) => info("actual is running, from a path it can't name"),
    }
    match on_path("actual") {
        Some(path) => pass(&format!("actual found at {}", path.display())),
        None => warn("actual is not on the PATH, so the plugin's hooks can't find it"),
    }
    info(&format!("Version: actual {}", env!("CARGO_PKG_VERSION")));

    section("Runner Binaries");
    for name in ["claude", "codex", "agent"] {
        check_binary(name);
    }

    section("Authentication");
    show_command(&["auth"]);

    section("Environment Variables");
    for name in [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "CURSOR_API_KEY",
        "ACTUAL_CONFIG",
        "ACTUAL_CONFIG_DIR",
        "ACTUAL_AUTH_URL",
        "ACTUAL_API_URL",
    ] {
        if std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
            pass(&format!("{name} is set"));
        } else {
            fail(&format!("{name} is not set"));
        }
    }

    section("Plugin Settings");
    plugin_settings(&|name| std::env::var(name).unwrap_or_default());

    section("Configuration");
    config_file();
    show_command(&["config", "show"]);

    section("Output Files");
    output_file(Path::new("CLAUDE.md"), "claude-md");
    output_file(Path::new("AGENTS.md"), "agents-md");
    output_file(
        Path::new(".cursor/rules/actual-policies.mdc"),
        "cursor-rules",
    );

    section("Git Repository");
    if git(&["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true") {
        pass("Inside a git repository");
        let branch = git(&["branch", "--show-current"]).filter(|b| !b.is_empty());
        info(&format!(
            "Branch: {}",
            branch.as_deref().unwrap_or("(detached HEAD)")
        ));
        // `get-url` applies `url.<base>.insteadOf`, which in CI often adds
        // a token.
        let origin = git(&["remote", "get-url", "origin"]).map(|url| hide_url_credentials(&url));
        info(&format!(
            "Origin: {}",
            origin.as_deref().unwrap_or("(no origin remote)")
        ));
    } else if git(&["rev-parse", "--is-bare-repository"]).as_deref() == Some("true") {
        info("Bare git repository (no working tree)");
    } else {
        info("Not inside a git repository (analysis caching will be disabled)");
    }

    section("Status");
    show_command(&["status"]);

    section("Diagnostic Complete");
    info("Review [FAIL] items above for issues to resolve.");
    info("[WARN] marks disabled checks, automatic approvals, ignored numbers and possible typos.");
    info("For detailed error help, see references/error-catalog.md in the actual skill");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_values_read_as_the_hooks_read_them() {
        assert_eq!(effect("", Accepts::OnOff, "on"), "on (default)");
        assert_eq!(effect("", Accepts::Count, "CLI default"), "CLI default");
        assert_eq!(effect("on", Accepts::Off, "on"), "on (same as not set)");
        assert_eq!(
            effect("yes", Accepts::OnOff, "on"),
            "ignored: accepts on/off"
        );
        // Both hosts read briefing numbers in the CLI: whole digits, where
        // 5.0 is 5, and a score from 0 to 1.
        assert_eq!(effect("5.0", Accepts::Count, "CLI default"), "5");
        for ignored in ["2.5", "-1", "1e3", ".0"] {
            assert_eq!(
                effect(ignored, Accepts::Count, "CLI default"),
                "ignored: accepts a whole number",
                "{ignored}"
            );
        }
        assert_eq!(effect("0.25", Accepts::Score, "x"), "0.25");
        assert_eq!(effect("1.0", Accepts::Score, "x"), "1.0");
        for ignored in ["abc", "1.5", "-0.5"] {
            assert_eq!(
                effect(ignored, Accepts::Score, "x"),
                "ignored: accepts a number from 0 to 1",
                "{ignored}"
            );
        }
        // The refresh interval is whole seconds: 1.5 and 5.0 are ignored.
        assert_eq!(effect("600", Accepts::Seconds, "300"), "600");
        for ignored in ["1.5", "5.0", "-1"] {
            assert_eq!(
                effect(ignored, Accepts::Seconds, "300"),
                "ignored: accepts whole seconds",
                "{ignored}"
            );
        }
        // A token-shaped value is never shown.
        assert!(!is_short_setting("ghp_0123456789abcdef"));
        assert!(!is_short_setting("/home/me/rules"));
        assert!(is_short_setting("OFF") && is_short_setting("-1") && is_short_setting("0.75"));
        assert!(!is_short_setting("12345678901234") && !is_short_setting("1.1234567"));
        assert!(!is_short_setting("on\nleak-me") && count_value("1\nleak-me").is_none());
    }

    /// What a person sees for each switch: a value that turns a check off is
    /// warned about first, and a value that isn't safe to print never shows.
    #[test]
    fn test_settings_show_what_each_value_does_and_hide_the_rest() {
        let lines = |vars: &[(&str, &str)]| {
            let vars: std::collections::HashMap<&str, &str> = vars.iter().copied().collect();
            settings_lines(&|name| vars.get(name).map(|v| v.to_string()).unwrap_or_default())
        };
        let quiet = lines(&[]);
        assert!(quiet
            .iter()
            .any(|l| l.contains("No checks are switched off")));
        let off = lines(&[
            ("ACTUAL_PLAN_CHECK", "off"),
            ("ACTUAL_UNATTENDED", "on"),
            ("ACTUAL_RULES_BRIEF_MAX_SESSION_CHARS", "00"),
            ("ACTUAL_RULES_DIR", "/srv/private-rules"),
            ("ACTUAL_HOOKS", "on\nleak-me"),
        ]);
        let text = off.join("\n");
        assert!(text.contains("[WARN] ACTUAL_PLAN_CHECK=off turns off: the plan check"));
        assert!(text.contains("[WARN] ACTUAL_UNATTENDED=on turns on: approving plans"));
        assert!(text.contains("[WARN] ACTUAL_RULES_BRIEF_MAX_SESSION_CHARS=00: characters"));
        // -1 is ignored, so briefing stays on.
        let minus = lines(&[("ACTUAL_RULES_BRIEF_MAX_SESSION_CHARS", "-1")]).join("\n");
        assert!(minus.contains("No checks are switched off"), "{minus}");
        assert!(
            !text.contains("private-rules") && !text.contains("leak-me"),
            "{text}"
        );
        assert!(!text.contains("No checks are switched off"));
    }

    /// Credentials in a `scheme://` URL's authority never print; anything
    /// else prints as is (cases from actual-plugin#239's review).
    #[test]
    fn test_origin_credentials_are_hidden() {
        for (url, shown, secret) in [
            (
                "https://x-access-token:ghp_FAKE123@github.com/acme/app.git",
                "https://***@github.com/acme/app.git",
                "ghp_FAKE123",
            ),
            (
                "https://ghp_TOKENASUSER@github.com/acme/app.git",
                "https://***@github.com/acme/app.git",
                "ghp_TOKENASUSER",
            ),
            (
                "https://user@example.com/acme/app.git",
                "https://***@example.com/acme/app.git",
                "user",
            ),
            (
                "https://user:p@ss@example.com:8443/acme/app.git",
                "https://***@example.com:8443/acme/app.git",
                "p@ss",
            ),
            (
                "https://user:p%40ss@example.com/acme/app.git",
                "https://***@example.com/acme/app.git",
                "p%40ss",
            ),
            (
                "https://user:pa?ss@example.com/acme/app.git",
                "https://***@example.com/acme/app.git",
                "pa?ss",
            ),
            (
                "http://user:tok@[::1]:8080/acme/app.git",
                "http://***@[::1]:8080/acme/app.git",
                "tok",
            ),
            (
                "HTTPS://user:tok@example.com/acme/app.git",
                "HTTPS://***@example.com/acme/app.git",
                "tok",
            ),
            (
                "https://user:tok@example.com",
                "https://***@example.com",
                "tok",
            ),
            (
                "ssh://git:sshpass@example.com:2222/acme/app.git",
                "ssh://***@example.com:2222/acme/app.git",
                "sshpass",
            ),
            (
                "git+ssh://u:p@example.com/acme/app.git",
                "git+ssh://***@example.com/acme/app.git",
                "u:p",
            ),
        ] {
            let hidden = hide_url_credentials(url);
            assert_eq!(hidden, shown, "{url}");
            assert!(!hidden.contains(secret), "{url}");
        }
        for url in [
            "git@github.com:acme/app.git",
            "file:///srv/repos/app.git",
            "/srv/repos/app.git",
            "https://github.com/acme/app.git",
            "https://example.com/a@b/app.git",
        ] {
            assert_eq!(hide_url_credentials(url), url);
        }
    }
}
