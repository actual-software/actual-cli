use std::path::PathBuf;

use crate::error::ActualError;

use super::util::find_binary;

/// The default binary name to search for on PATH.
const CLAUDE_BINARY_NAME: &str = "claude";

/// Environment variable that overrides the default binary lookup.
/// Useful for testing and CI environments.
const CLAUDE_BINARY_ENV: &str = "CLAUDE_BINARY";

/// Locate the Claude Code binary on the system.
///
/// Resolution order:
/// 1. If `CLAUDE_BINARY` env var is set, use that path (must exist and be executable).
/// 2. Otherwise, search PATH for `claude` using `which::which`.
///
/// Returns the absolute path to the binary on success, or
/// `ActualError::ClaudeNotFound` if the binary cannot be located or is invalid.
pub fn find_claude_binary() -> Result<PathBuf, ActualError> {
    find_binary(CLAUDE_BINARY_ENV, &[CLAUDE_BINARY_NAME], || {
        ActualError::ClaudeNotFound
    })
}

/// The variable a `claude setup-token` sign-in lives in.
const OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// Give a `claude` this CLI starts the Claude Code session's
/// `CLAUDE_CODE_OAUTH_TOKEN` when a Claude Code hook ran this CLI without it.
///
/// Claude Code removes that token from every hook's environment, so a user
/// signed in with `claude setup-token` (CI, containers) has a hook-run `claude`
/// that is signed out and a check that cannot run. The session's `claude`
/// process, which hooks name in `CLAUDE_PID`, still holds it. On Linux this
/// reads it from `/proc/<CLAUDE_PID>/environ` and sets it on `cmd` alone: never
/// on this process, never logged. It does nothing when the token is already
/// set, when `CLAUDE_PID` is not an ancestor of this process, when Claude
/// Code's subprocess scrub is on (as [`subprocess_scrub_on`] decides), or
/// without `/proc`. Remove it once Claude Code passes the token to hooks.
pub(crate) fn pass_hook_oauth_token(cmd: &mut tokio::process::Command) {
    if let Some(token) = hook_oauth_token() {
        cmd.env(OAUTH_TOKEN_ENV, token);
    }
}

fn hook_oauth_token() -> Option<String> {
    let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
    if var(OAUTH_TOKEN_ENV).is_some() || subprocess_scrub_on(var) {
        return None;
    }
    let claude_pid: u32 = var("CLAUDE_PID")?.parse().ok()?;
    if !is_ancestor(claude_pid) {
        return None;
    }
    token_in_environ(&std::fs::read(format!("/proc/{claude_pid}/environ")).ok()?)
}

/// Whether Claude Code scrubs credentials from its subprocesses, as it decides
/// it: `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` set to a true value, or GitHub
/// Actions unless that variable is set to a false value. A user or CI that
/// chose this isolation keeps it.
fn subprocess_scrub_on(var: impl Fn(&'static str) -> Option<String>) -> bool {
    let is = |name, values: [&str; 4]| {
        var(name).is_some_and(|v| values.contains(&v.trim().to_ascii_lowercase().as_str()))
    };
    let (truthy, falsy) = (["1", "true", "yes", "on"], ["0", "false", "no", "off"]);
    is("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", truthy)
        || (is("GITHUB_ACTIONS", truthy) && !is("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", falsy))
}

/// Whether `pid` is this process's parent, grandparent, and so on. Guards
/// against a `CLAUDE_PID` inherited from a session that has ended, whose PID
/// another process may hold now.
fn is_ancestor(pid: u32) -> bool {
    let mut current = std::process::id();
    while let Some(parent) = parent_pid(current) {
        if parent == pid {
            return true;
        }
        current = parent;
    }
    false
}

/// The parent of `pid` from `/proc/<pid>/stat`, whose fourth field follows the
/// parenthesised command name; `None` past PID 1 or without `/proc`.
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    fields
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
        .filter(|&p| p > 0)
}

/// The non-empty value of `CLAUDE_CODE_OAUTH_TOKEN` in a NUL-separated environ.
fn token_in_environ(environ: &[u8]) -> Option<String> {
    let prefix = format!("{OAUTH_TOKEN_ENV}=");
    environ
        .split(|&b| b == 0)
        .find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
        .filter(|value| !value.is_empty())
        .and_then(|value| String::from_utf8(value.to_vec()).ok())
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;
    use crate::testutil::{EnvGuard, ENV_MUTEX};

    #[test]
    fn test_error_message_contains_not_installed() {
        let err = ActualError::ClaudeNotFound;
        let msg = err.to_string();
        assert!(
            msg.contains("not installed"),
            "Error message should contain 'not installed', got: {msg}"
        );
    }

    #[test]
    fn test_hint_contains_install_instructions() {
        let err = ActualError::ClaudeNotFound;
        assert_eq!(
            err.hint(),
            Some(Cow::Borrowed("npm install -g @anthropic-ai/claude-code")),
            "Hint should contain install instructions"
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_env_var_override_with_valid_path() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let fake_binary = dir.path().join("fake-claude");
        std::fs::write(&fake_binary, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&fake_binary, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _guard = EnvGuard::set("CLAUDE_BINARY", fake_binary.to_str().unwrap());
        let result = find_claude_binary();

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), fake_binary);
    }

    #[test]
    fn test_env_var_override_with_nonexistent_path() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::set("CLAUDE_BINARY", "/nonexistent/path/to/claude");
        let result = find_claude_binary();

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ClaudeNotFound));
    }

    #[test]
    fn test_not_found_when_binary_missing() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // Ensure CLAUDE_BINARY is absent so we fall through to PATH lookup,
        // then blank PATH so `claude` cannot be found.
        let _g1 = EnvGuard::remove("CLAUDE_BINARY");
        let _g2 = EnvGuard::set("PATH", "");
        let result = find_claude_binary();

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ClaudeNotFound));
    }

    #[test]
    #[cfg(unix)]
    fn test_env_var_override_with_non_executable() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let non_exec = dir.path().join("claude-not-executable");
        // Create the file but do NOT set executable bit
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _guard = EnvGuard::set("CLAUDE_BINARY", non_exec.to_str().unwrap());
        let result = find_claude_binary();
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ClaudeNotFound));
    }

    #[test]
    #[cfg(unix)]
    fn test_env_var_override_with_directory_rejected() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();

        let _guard = EnvGuard::set("CLAUDE_BINARY", dir.path().to_str().unwrap());
        let result = find_claude_binary();
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ClaudeNotFound));
    }

    #[test]
    fn test_token_in_environ_takes_only_the_exact_variable() {
        let cases: [(&[u8], Option<&str>); 6] = [
            (
                b"A=1\0CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-x=y\0B=2\0",
                Some("sk-ant-oat01-x=y"),
            ),
            (b"CLAUDE_CODE_OAUTH_TOKEN=last", Some("last")),
            (b"MY_CLAUDE_CODE_OAUTH_TOKEN=other\0", None),
            (b"FOO=CLAUDE_CODE_OAUTH_TOKEN=inside\0", None),
            (b"CLAUDE_CODE_OAUTH_TOKEN=\0", None),
            (b"", None),
        ];
        for (environ, want) in cases {
            let shown = String::from_utf8_lossy(environ);
            assert_eq!(token_in_environ(environ).as_deref(), want, "{shown}");
        }
    }

    #[test]
    fn test_subprocess_scrub_on_follows_claude_code() {
        let cases: [(&[(&str, &str)], bool); 7] = [
            (&[], false),
            (&[("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1")], true),
            (&[("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "True")], true),
            (&[("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "0")], false),
            (&[("GITHUB_ACTIONS", "true")], true),
            (
                &[
                    ("GITHUB_ACTIONS", "true"),
                    ("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "off"),
                ],
                false,
            ),
            (&[("GITHUB_ACTIONS", "false")], false),
        ];
        for (vars, want) in cases {
            let var = |name: &str| {
                vars.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            };
            assert_eq!(subprocess_scrub_on(var), want, "{vars:?}");
        }
    }

    /// A `CLAUDE_PID` that names a process holding a token but not this one's
    /// ancestor (a session that ended, its PID reused) passes nothing, nor does
    /// one that is not a PID, nor any when this process has a token itself.
    #[test]
    #[cfg(target_os = "linux")]
    fn test_hook_oauth_token_reads_only_an_ancestor() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _scrub = EnvGuard::remove("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB");
        let _gha = EnvGuard::remove("GITHUB_ACTIONS");
        let mut stranger = std::process::Command::new("sleep")
            .arg("5")
            .env(OAUTH_TOKEN_ENV, "stranger-token")
            .spawn()
            .unwrap();
        let parent = std::os::unix::process::parent_id();
        assert!(is_ancestor(parent));
        assert!(!is_ancestor(stranger.id()));

        let _token = EnvGuard::remove(OAUTH_TOKEN_ENV);
        let _pid = EnvGuard::set("CLAUDE_PID", &stranger.id().to_string());
        assert!(hook_oauth_token().is_none());
        let _pid = EnvGuard::set("CLAUDE_PID", "self");
        assert!(hook_oauth_token().is_none());
        let _pid = EnvGuard::set("CLAUDE_PID", &parent.to_string());
        let _token = EnvGuard::set(OAUTH_TOKEN_ENV, "own-token");
        assert!(hook_oauth_token().is_none());
        let _gha = EnvGuard::set("GITHUB_ACTIONS", "true");
        let _token = EnvGuard::remove(OAUTH_TOKEN_ENV);
        assert!(hook_oauth_token().is_none());
        stranger.kill().unwrap();
        stranger.wait().unwrap();
    }

    /// Integration test: only runs when `claude` is actually on PATH.
    /// Run with: cargo test --features integration -- --ignored
    #[test]
    #[ignore = "requires Claude Code to be installed on PATH"]
    #[cfg(feature = "integration")]
    fn test_find_claude_binary_on_path() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("CLAUDE_BINARY");
        let result = find_claude_binary();
        assert!(
            result.is_ok(),
            "Claude Code should be installed for integration tests"
        );
        let path = result.unwrap();
        assert!(
            path.exists(),
            "Returned path should exist: {}",
            path.display()
        );
    }
}
