use assert_cmd::Command;
use predicates::prelude::*;

/// The binary, with no `ACTUAL_TOKEN` from the machine running the tests, so
/// each test reads only the sign-in it sets up.
fn cmd() -> Command {
    let mut cmd = assert_cmd::cargo::cargo_bin_cmd!("actual");
    cmd.env_remove("ACTUAL_TOKEN");
    // The tests may run inside a coding agent's shell; a test that wants one
    // sets its variables itself.
    for agent_var in AGENT_VARS {
        cmd.env_remove(agent_var);
    }
    cmd
}

/// The variables coding agents set on what they start, which `actual` reads
/// to tell an agent's shell from a person's terminal.
const AGENT_VARS: [&str; 6] = [
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CODEX_THREAD_ID",
    "CODEX_SESSION_ID",
    "CURSOR_AGENT",
    "ACTUAL_HOOK_HOST",
];

#[test]
fn test_help() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Align coding agents with your architecture decisions",
        ))
        .stdout(predicate::str::contains("adr-bot"))
        .stdout(predicate::str::contains("status"))
        .stdout(predicate::str::contains("auth"))
        .stdout(predicate::str::contains("config"));
}

#[test]
fn test_help_lists_the_checks_rules_and_sign_in_first() {
    let output = cmd()
        .arg("--help")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let help = String::from_utf8(output).unwrap();
    let commands: Vec<&str> = help
        .lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter(|line| line.starts_with("  ") && !line.starts_with("   "))
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(
        &commands[..7],
        &[
            "plan-check",
            "impl-check",
            "check-override",
            "rules",
            "login",
            "logout",
            "whoami"
        ]
    );
}

#[test]
fn test_version() {
    cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

// ---- update check and `actual version` ----

/// `actual version --json` is the contract the actual skill reads: these six
/// fields, answered without a network request or a cache write.
#[test]
fn test_version_json_answers_offline() {
    let dir = tempfile::tempdir().unwrap();
    let output = cmd()
        .args(["version", "--json"])
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "current_version": env!("CARGO_PKG_VERSION"),
            "latest_version": null,
            "update_available": null,
            "channel": "other",
            "upgrade_command": null,
            "release_url": "https://github.com/actual-software/actual-releases/releases/latest",
        })
    );
    assert!(!dir.path().join("update-check.yaml").exists());
}

#[test]
fn test_version_check_makes_no_request_when_turned_off() {
    let dir = tempfile::tempdir().unwrap();
    let output = cmd()
        .args(["version", "--check", "--json"])
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_NO_UPDATE_CHECK", "1")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert!(value["latest_version"].is_null());
    assert!(!dir.path().join("update-check.yaml").exists());

    cmd()
        .args(["version", "--check"])
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_NO_UPDATE_CHECK", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "not checked (update checks are turned off)",
        ));
}

/// Below a cached minimum, a build from source (every test build) warns and
/// runs the command, and asks no registry: the URL points nowhere. Exempt
/// commands say nothing.
#[test]
fn test_a_build_from_source_below_the_minimum_warns_and_runs() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("update-check.yaml"),
        "minimum_version: \"999.0.0\"\nfetched_at: \"2000-01-01T00:00:00Z\"\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        cmd()
            .args(args)
            .env("ACTUAL_CONFIG_DIR", dir.path())
            .env_remove("ACTUAL_CONFIG")
            .env("ACTUAL_UPDATE_REGISTRY_URL", "http://127.0.0.1:9/tags")
            .assert()
            .success()
    };
    run(&["runners"]).stderr(predicate::str::contains(format!(
        "warning: actual {} is no longer supported (minimum 999.0.0). Run \"actual self-update\", then try again.",
        env!("CARGO_PKG_VERSION")
    )));
    run(&["version"]).stderr(predicate::str::is_empty());
}

/// A config file that fails to load may be the one turning update checks off.
/// `version --json` still answers with the local facts beside it.
#[test]
fn test_version_json_keeps_its_local_facts_when_the_config_cannot_load() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "update_check:\n  enabled: false\nbatch_size: lots\n",
    )
    .unwrap();
    let output = cmd()
        .args(["version", "--json"])
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env_remove("ACTUAL_NO_UPDATE_CHECK")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["current_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["channel"], "other");
    assert!(value["latest_version"].is_null());
    assert!(!dir.path().join("update-check.yaml").exists());
}

// ---- `actual self-update` ----
//
// Each case refuses before any request, so the test binary is never replaced.

#[test]
fn test_self_update_is_listed_in_help() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("self-update"));
}

#[test]
fn test_self_update_refuses_under_ci() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .arg("self-update")
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env("CI", "true")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "actual self-update doesn't run under CI",
        ))
        .stderr(predicate::str::contains("Fix:"));
    assert!(!dir.path().join("self-update.lock").exists());
}

#[test]
fn test_self_update_refuses_with_update_checks_off() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .arg("self-update")
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env_remove("CI")
        .env_remove("ACTUAL_CLI_SUBPROCESS")
        .env("ACTUAL_NO_UPDATE_CHECK", "1")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Update checks are turned off"));
    assert!(!dir.path().join("update-check.yaml").exists());
}

/// With no terminal to ask in, as in an agent's shell, a Homebrew install
/// gets Homebrew's command and nothing runs. The binary is hard-linked into a
/// Cellar, since actual reads its channel from its resolved path.
#[cfg(unix)]
#[test]
fn test_self_update_prints_the_homebrew_command_without_a_terminal() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let keg = root.path().join("prefix/Cellar/actual/0.1.0/bin");
    std::fs::create_dir_all(&keg).unwrap();
    let exe = keg.join("actual");
    let built = assert_cmd::cargo::cargo_bin!("actual");
    std::fs::hard_link(built, &exe)
        .or_else(|_| std::fs::copy(built, &exe).map(|_| ()))
        .unwrap();
    let config = root.path().join("config");
    Command::new(&exe)
        .arg("self-update")
        .env("ACTUAL_CONFIG_DIR", &config)
        .env_remove("ACTUAL_CONFIG")
        .env_remove("CI")
        .env_remove("ACTUAL_CLI_SUBPROCESS")
        .env_remove("ACTUAL_NO_UPDATE_CHECK")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "needs your OK before it runs Homebrew",
        ))
        .stderr(predicate::str::contains(
            "brew update && brew upgrade actual-software/actual/actual",
        ));
    assert!(!config.join("self-update.lock").exists());
}

/// `update --auto` prints nothing on stdout, even when the plugin step runs
/// an agent that writes there: its output goes to stderr.
#[cfg(unix)]
#[test]
fn test_update_auto_keeps_the_agents_output_off_stdout() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         if [ \"$*\" = \"plugin list --json\" ]; then\n\
           echo '[{\"id\":\"actual@actual-ai\",\"version\":\"2.0.1\"}]'; exit 0\n\
         fi\n\
         echo \"claude says: $*\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A process another test forks can hold the new file open for a moment,
    // and running it then fails with "Text file busy".
    for _ in 0..100 {
        if std::process::Command::new(&claude).output().is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let config = root.path().join("config");
    cmd()
        .args(["update", "--auto", "--agent", "claude"])
        .env("ACTUAL_CONFIG_DIR", &config)
        .env("HOME", root.path())
        .env("PATH", &bin)
        .env("ACTUAL_UPDATE_REGISTRY_URL", "http://127.0.0.1:9/")
        .env_remove("ACTUAL_CONFIG")
        .env_remove("CI")
        .env_remove("ACTUAL_CLI_SUBPROCESS")
        .env_remove("ACTUAL_NO_UPDATE_CHECK")
        .assert()
        .success()
        .stdout("")
        .stderr(predicate::str::contains(
            "claude says: plugin marketplace update actual-ai",
        ))
        .stderr(predicate::str::contains(
            "The Actual plugin in Claude Code is up to date (2.0.1).",
        ));
    assert!(config.join("plugin-update-claude.stamp").exists());
}

/// cargo builds the test binary without `ACTUAL_RELEASE_BUILD`.
#[test]
fn test_self_update_refuses_a_build_from_source() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .arg("self-update")
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env_remove("CI")
        .env_remove("ACTUAL_CLI_SUBPROCESS")
        .env_remove("ACTUAL_NO_UPDATE_CHECK")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("built from source"))
        .stderr(predicate::str::contains(
            "cargo install -f --git https://github.com/actual-software/actual-cli",
        ));
    assert!(!dir.path().join("self-update.lock").exists());
}

/// With stderr piped, as under an agent's tool call or a script, a command
/// neither prints the notice nor starts a lookup, even with a newer version
/// cached and the last lookup days old.
#[test]
fn test_update_notice_stays_silent_when_stderr_is_not_a_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("update-check.yaml");
    let seeded = "checked_at: 2020-01-01T00:00:00Z\nlatest_version: 999.0.0\n";
    std::fs::write(&cache, seeded).unwrap();
    cmd()
        .arg("runners")
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env_remove("CI")
        .env_remove("ACTUAL_NO_UPDATE_CHECK")
        .assert()
        .success()
        .stderr(predicate::str::contains("is available").not());
    assert_eq!(std::fs::read_to_string(&cache).unwrap(), seeded);
}

#[test]
fn test_help_lists_version_and_hides_update_check() {
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Print the version, how this copy was installed, and how to upgrade it",
        ))
        .stdout(predicate::str::contains("__update-check").not());
}

#[test]
fn test_update_check_command_makes_no_request_when_turned_off() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .arg("__update-check")
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_NO_UPDATE_CHECK", "1")
        .assert()
        .success()
        .stdout("")
        .stderr("");
    assert!(!dir.path().join("update-check.yaml").exists());
}

#[test]
fn test_sync_without_claude_binary() {
    // When Claude binary is not found, sync should exit with code 2.
    // Explicitly set --runner to avoid the user's config auto-selecting a
    // different runner (e.g. codex-cli) which would bypass find_claude_binary().
    cmd()
        .args(["adr-bot", "--dry-run", "--runner", "claude-cli"])
        .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Claude Code is not installed"));
}

#[test]
fn test_status_shows_config() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    cmd()
        .arg("status")
        .env("ACTUAL_CONFIG", config_file.to_str().unwrap())
        .assert()
        .success()
        .stdout(predicate::str::contains("Config"))
        .stdout(predicate::str::contains("CLAUDE.md Files"));
}

/// The exit code a script reads to tell a lapsed sign-in (2) from an outage (3).
#[test]
fn test_whoami_check_signed_out_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .args(["whoami", "--check"])
        .env("ACTUAL_CONFIG_DIR", dir.path())
        .env_remove("ACTUAL_CONFIG")
        .assert()
        .code(2)
        .stdout(predicate::str::contains(
            "Not signed in to Actual AI. Signed out,",
        ))
        .stdout(predicate::str::contains("`actual login` signs in."))
        .stderr(predicate::str::is_empty());
}

#[test]
fn test_auth_binary_not_found() {
    cmd()
        .arg("auth")
        .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Claude Code is not installed"));
}

#[cfg(unix)]
#[test]
fn test_auth_success_with_fake_binary() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-claude");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s\\n' '{\"loggedIn\": true, \"authMethod\": \"claude.ai\", \"email\": \"user@example.com\"}'\nexit 0\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    cmd()
        .arg("auth")
        .env("CLAUDE_BINARY", script.to_str().unwrap())
        .assert()
        .success()
        .stdout(predicate::str::contains("authenticated"));
}

#[cfg(unix)]
#[test]
fn test_auth_not_authenticated_with_fake_binary() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-claude");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s\\n' '{\"loggedIn\": false}'\nexit 0\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    cmd()
        .arg("auth")
        .env("CLAUDE_BINARY", script.to_str().unwrap())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("not authenticated"));
}

#[test]
fn test_config_show() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    cmd()
        .args(["config", "show"])
        .env("ACTUAL_CONFIG", config_file.to_str().unwrap())
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
}

#[test]
fn test_config_set() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");

    // Set a config value
    cmd()
        .args(["config", "set", "batch_size", "20"])
        .env("ACTUAL_CONFIG", config_file.to_str().unwrap())
        .assert()
        .success()
        .stdout(predicate::str::contains("Set batch_size = 20"));

    // Verify via config show
    cmd()
        .args(["config", "show"])
        .env("ACTUAL_CONFIG", config_file.to_str().unwrap())
        .assert()
        .success()
        .stdout(predicate::str::contains("batch_size: 20"));
}

#[test]
fn test_config_path() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    let config_str = config_file.to_str().unwrap();
    cmd()
        .args(["config", "path"])
        .env("ACTUAL_CONFIG", config_str)
        .assert()
        .success()
        .stdout(predicate::str::contains(config_str));
}

#[test]
fn test_no_args_shows_error() {
    cmd()
        .assert()
        .failure()
        .stderr(predicate::str::contains("Usage"));
}

#[test]
fn test_sync_with_flags_without_claude() {
    // Sync with flags but without Claude binary — exits with code 2.
    // Use an empty temp config so the user's global config (which may set
    // `runner: claude-cli`) doesn't bypass auto_detect_runner.
    let config_file = tempfile::NamedTempFile::new().unwrap();
    cmd()
        .args([
            "adr-bot",
            "--dry-run",
            "--full",
            "--force",
            "--reset-rejections",
            "--verbose",
            "--no-tailor",
            "--model",
            "sonnet",
            "--api-url",
            "https://example.com",
            "--project",
            "apps/web",
            "--max-budget-usd",
            "1.50",
        ])
        .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
        .env("ACTUAL_CONFIG", config_file.path())
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("CURSOR_API_KEY")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("No runner available for model"));
}

#[test]
fn test_sync_dry_run_without_claude() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .args(["adr-bot", "--dry-run", "--runner", "claude-cli"])
        .current_dir(dir.path())
        .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Claude Code is not installed"));

    // No CLAUDE.md files should be written
    assert!(!dir.path().join("CLAUDE.md").exists());
}

#[test]
fn test_sync_force_without_claude() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .args(["adr-bot", "--force", "--runner", "claude-cli"])
        .current_dir(dir.path())
        .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Claude Code is not installed"));
}

#[test]
fn test_sync_no_tailor_without_claude() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .args([
            "adr-bot",
            "--no-tailor",
            "--force",
            "--runner",
            "claude-cli",
        ])
        .current_dir(dir.path())
        .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Claude Code is not installed"));
}

#[test]
fn test_sync_force_dry_run_without_claude() {
    let dir = tempfile::tempdir().unwrap();
    cmd()
        .args(["adr-bot", "--force", "--dry-run", "--runner", "claude-cli"])
        .current_dir(dir.path())
        .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Claude Code is not installed"));

    // No CLAUDE.md files should be written
    assert!(!dir.path().join("CLAUDE.md").exists());
}

#[test]
fn test_sync_help_shows_all_flags() {
    cmd()
        .args(["adr-bot", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Deprecated:"))
        .stdout(predicate::str::contains("actual adr create"))
        .stdout(predicate::str::contains("--dry-run"))
        .stdout(predicate::str::contains("--full"))
        .stdout(predicate::str::contains("--force"))
        .stdout(predicate::str::contains("--reset-rejections"))
        .stdout(predicate::str::contains("--project"))
        .stdout(predicate::str::contains("--model"))
        .stdout(predicate::str::contains("--api-url"))
        .stdout(predicate::str::contains("--verbose"))
        .stdout(predicate::str::contains("--no-tailor"))
        .stdout(predicate::str::contains("--max-budget-usd"))
        .stdout(predicate::str::contains(
            "Show summary of what would change",
        ))
        .stdout(predicate::str::contains(
            "Maximum budget per tailoring invocation",
        ));
}

#[test]
fn test_sync_full_without_dry_run_fails() {
    cmd()
        .args(["adr-bot", "--full"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--dry-run"));
}

#[test]
fn test_config_set_anthropic_api_key_redacts_in_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    cmd()
        .args(["config", "set", "anthropic_api_key", "sk-ant-test-12345"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success()
        .stdout(predicate::str::contains("anthropic_api_key"))
        .stdout(predicate::str::contains("[redacted]"))
        .stdout(predicate::str::contains("sk-ant-test-12345").not());
}

#[test]
fn test_config_set_openai_api_key_redacts_in_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    cmd()
        .args(["config", "set", "openai_api_key", "sk-openai-test-67890"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success()
        .stdout(predicate::str::contains("openai_api_key"))
        .stdout(predicate::str::contains("[redacted]"))
        .stdout(predicate::str::contains("sk-openai-test-67890").not());
}

#[test]
fn test_config_show_after_anthropic_api_key_set_redacts() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");

    // First: set the key
    cmd()
        .args(["config", "set", "anthropic_api_key", "sk-ant-test-12345"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success();

    // Then: show should redact
    cmd()
        .args(["config", "show"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success()
        .stdout(predicate::str::contains("anthropic_api_key"))
        .stdout(predicate::str::contains("[redacted]"))
        .stdout(predicate::str::contains("sk-ant-test-12345").not());
}

#[test]
fn test_config_show_after_openai_api_key_set_redacts() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");

    // First: set the key
    cmd()
        .args(["config", "set", "openai_api_key", "sk-openai-test-67890"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success();

    // Then: show should redact
    cmd()
        .args(["config", "show"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success()
        .stdout(predicate::str::contains("openai_api_key"))
        .stdout(predicate::str::contains("[redacted]"))
        .stdout(predicate::str::contains("sk-openai-test-67890").not());
}

#[test]
fn test_config_set_cursor_api_key_redacts_in_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    cmd()
        .args(["config", "set", "cursor_api_key", "cursor-test-key-99999"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success()
        .stdout(predicate::str::contains("cursor_api_key"))
        .stdout(predicate::str::contains("[redacted]"))
        .stdout(predicate::str::contains("cursor-test-key-99999").not());
}

#[test]
fn test_config_show_after_cursor_api_key_set_redacts() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");

    // First: set the key
    cmd()
        .args(["config", "set", "cursor_api_key", "cursor-test-key-99999"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success();

    // Then: show should redact
    cmd()
        .args(["config", "show"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success()
        .stdout(predicate::str::contains("cursor_api_key"))
        .stdout(predicate::str::contains("[redacted]"))
        .stdout(predicate::str::contains("cursor-test-key-99999").not());
}

#[test]
fn test_config_show_redacts_both_keys_simultaneously() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");

    // Set both keys
    cmd()
        .args(["config", "set", "anthropic_api_key", "sk-ant-test-12345"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success();

    cmd()
        .args(["config", "set", "openai_api_key", "sk-openai-test-67890"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success();

    // Show once — both keys should be redacted, neither raw value should appear
    cmd()
        .args(["config", "show"])
        .env("ACTUAL_CONFIG", &config_file)
        .assert()
        .success()
        .stdout(predicate::str::contains("anthropic_api_key"))
        .stdout(predicate::str::contains("openai_api_key"))
        .stdout(predicate::str::contains("[redacted]"))
        .stdout(predicate::str::contains("sk-ant-test-12345").not())
        .stdout(predicate::str::contains("sk-openai-test-67890").not());
}

// ── plan-check: the stdin-touching paths, tested as a real subprocess ──────
//
// `resolve_direct_plan`'s stdin fallback and `--claude-hook`'s envelope read
// both call `std::io::stdin()` directly. Driving them in-process from a
// `--lib` unit test would read whatever stdin the test harness itself has —
// a real terminal, notably, which could block waiting for input. Running the
// compiled binary as its own subprocess with piped stdin (the same pattern
// every other `cmd()` test here uses) controls that safely.

#[test]
fn test_plan_check_direct_mode_reads_the_plan_from_stdin() {
    let repo = tempfile::tempdir().unwrap();
    cmd()
        .args(["plan-check", "--repo", repo.path().to_str().unwrap()])
        .write_stdin("Add a caching layer in front of the user repository.")
        .assert()
        .success()
        .stdout(predicate::str::contains("Plan check"));
}

#[test]
fn test_plan_check_direct_mode_errors_when_stdin_is_empty() {
    let repo = tempfile::tempdir().unwrap();
    cmd()
        .args(["plan-check", "--repo", repo.path().to_str().unwrap()])
        .write_stdin("   \n")
        .assert()
        .failure()
        .stderr(predicate::str::contains("no plan given"));
}

#[test]
fn test_plan_check_claude_hook_reads_a_valid_envelope_from_stdin() {
    let repo = tempfile::tempdir().unwrap();
    cmd()
        .args([
            "plan-check",
            "--claude-hook",
            "--rules-dir",
            repo.path().join(".actual/rules").to_str().unwrap(),
        ])
        .write_stdin(r#"{"tool_input":{"plan":"Add a caching layer."}}"#)
        .assert()
        .success();
}

/// `read_to_string` fails on invalid UTF-8, which is what exercises
/// `exec_hook`'s own stdin-read-failure branch specifically (as opposed to
/// `exec_hook_with`'s malformed-JSON branch, reached only once stdin has
/// already been read successfully).
#[test]
fn test_plan_check_claude_hook_fails_open_on_non_utf8_stdin() {
    let repo = tempfile::tempdir().unwrap();
    cmd()
        .args([
            "plan-check",
            "--claude-hook",
            "--rules-dir",
            repo.path().join(".actual/rules").to_str().unwrap(),
        ])
        .write_stdin(vec![0xffu8, 0xfe, 0x00, 0x41])
        .assert()
        .success()
        .stdout(predicate::str::contains("systemMessage"));
}

// Mirrors `plan_check_hook::MAX_READ_BYTES` (1 MiB) — kept as a plain
// constant here rather than importing the lib, since this file drives the
// compiled binary as a black-box subprocess.
const MAX_READ_BYTES: usize = 1024 * 1024;

/// The exact behavior a review flagged: an unbounded stdin read used to let
/// `--claude-hook` buffer an arbitrarily large envelope in full before ever
/// parsing it. This must now fail open the same way a non-UTF8 payload does,
/// rather than exhausting memory on a huge or runaway pipe.
#[test]
fn test_plan_check_claude_hook_fails_open_on_oversized_stdin() {
    let repo = tempfile::tempdir().unwrap();
    cmd()
        .args([
            "plan-check",
            "--claude-hook",
            "--rules-dir",
            repo.path().join(".actual/rules").to_str().unwrap(),
        ])
        .write_stdin(vec![b'x'; MAX_READ_BYTES + 1])
        .assert()
        .success()
        .stdout(predicate::str::contains("could not read the hook payload"));
}

/// Direct mode's stdin fallback must also refuse an oversized plan rather
/// than buffering it in full.
#[test]
fn test_plan_check_direct_mode_errors_when_stdin_exceeds_the_size_limit() {
    let repo = tempfile::tempdir().unwrap();
    cmd()
        .args(["plan-check", "--repo", repo.path().to_str().unwrap()])
        .write_stdin(vec![b'x'; MAX_READ_BYTES + 1])
        .assert()
        .failure()
        .stderr(predicate::str::contains("exceeds"));
}

// ── plan-check: the real telemetry dispatcher, driven to a verdict ────────
//
// `dispatch_governance_events` (in `cli::commands::check_engine`) is `cfg(all(feature = "telemetry",
// not(test)))`: the `--lib` build compiles its capturing twin instead, so no
// unit test can execute the function that actually spools the events and
// starts the uploader. Only the compiled binary carries it, and every other
// `plan-check` case in this file stops at `NothingApplies` before an event is
// built. These seed a rules directory and a fake judge so the pipeline
// reaches a verdict, and route `api_url` to loopback so the uploader runs
// without a network.

/// A repository whose `.actual/rules` holds one document the plan applies
/// to, an isolated config directory whose `config.yaml` points telemetry at
/// `api_url`, and a fake `CLAUDE_BINARY` that answers the auth probe as
/// logged in and every other call with one all-conforming verdict batch,
/// the same shape `plan_check.rs`'s own unit tests use.
#[cfg(unix)]
struct GovernedPlanCheck {
    repo: tempfile::TempDir,
    config_dir: tempfile::TempDir,
    fake_claude: std::path::PathBuf,
}

#[cfg(unix)]
impl GovernedPlanCheck {
    const PLAN: &'static str = "Sign access tokens with RS256";

    fn new(api_url: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let repo = tempfile::tempdir().unwrap();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("cross-cutting-token-signing-1c57.md"),
            "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: log the raw signing key.\n",
        )
        .unwrap();

        let config_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            config_dir.path().join("config.yaml"),
            format!("api_url: \"{api_url}\"\n"),
        )
        .unwrap();
        // Someone has seen the telemetry notice, so the run saves its id. The
        // highest version counts as shown whatever the notice's version is.
        std::fs::write(
            config_dir.path().join("telemetry-notice"),
            r#"{"version":4294967295}"#,
        )
        .unwrap();

        let envelope = r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"followed","span":"Sign every access token with RS256.","reason":"uses RS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"not_applicable","span":"","reason":"no logging"}]}}"#;
        let fake_claude = config_dir.path().join("fake-claude.sh");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{envelope}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        Self {
            repo,
            config_dir,
            fake_claude,
        }
    }

    /// Direct mode with `--no-rank`, so the fake judge answers exactly one
    /// model call, and an explicit runner, so nothing probes for a real one.
    fn cmd(&self) -> Command {
        let mut command = cmd();
        command
            .args([
                "plan-check",
                "--repo",
                self.repo.path().to_str().unwrap(),
                "--no-rank",
                "--runner",
                "claude-cli",
                Self::PLAN,
            ])
            .env("ACTUAL_CONFIG_DIR", self.config_dir.path())
            .env_remove("ACTUAL_CONFIG")
            .env_remove("ACTUAL_NO_TELEMETRY")
            .env("CLAUDE_BINARY", &self.fake_claude)
            .timeout(std::time::Duration::from_secs(60));
        command
    }

    /// Swap in a judge that finds R-A-001 violated, so the run denies the plan
    /// and `--claude-hook` prints that verdict rather than an empty allow.
    fn judge_finds_r_a_001_violated(&self) {
        let envelope = r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"conflicting","span":"HS256","reason":"signs with HS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"not_applicable","span":"","reason":"no logging"}]}}"#;
        std::fs::write(
            &self.fake_claude,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{envelope}'\n"
            ),
        )
        .unwrap();
    }
}

/// Wait up to ten seconds for the uploader a command started to deliver to
/// `mock`, since it sends after the command has returned.
#[cfg(unix)]
fn wait_for_the_uploader(mock: &mockito::Mock) {
    for _ in 0..100 {
        if mock.matched() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The dispatcher's whole job: the started and completed events for this
/// run reach `POST /plan-governance/record` at the configured `api_url`,
/// sent by the uploader the run starts.
#[cfg(unix)]
#[test]
fn test_plan_check_verdict_sends_governance_events_to_the_configured_api() {
    let mut server = mockito::Server::new();
    let recorded = server
        .mock("POST", "/plan-governance/record")
        .match_header(
            "authorization",
            mockito::Matcher::Regex("^Bearer .+".to_string()),
        )
        .match_body(mockito::Matcher::AllOf(vec![
            mockito::Matcher::Regex(r#""event":"plan_governance_check_started""#.to_string()),
            mockito::Matcher::Regex(r#""event":"plan_governance_check_completed""#.to_string()),
            mockito::Matcher::Regex(r#""command":"plan-check""#.to_string()),
            mockito::Matcher::Regex(r#""decision":"allow""#.to_string()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"recorded":2,"failed":0}"#)
        .expect(1)
        .create();

    let fixture = GovernedPlanCheck::new(&server.url());
    fixture
        .cmd()
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Conforming: no selected rule was violated.",
        ));

    wait_for_the_uploader(&recorded);
    recorded.assert();
}

/// AK-678's acceptance criterion, at the one layer that runs the real
/// dispatcher: nothing listens on loopback port 1, so the uploader the run
/// starts fails on connect, and the run, which opens no connection itself,
/// still prints its verdict and exits on the verdict alone. The telemetry id
/// file proves the telemetry path was entered rather than skipped by an
/// opt-out.
#[cfg(unix)]
#[test]
fn test_plan_check_verdict_survives_a_refused_telemetry_endpoint() {
    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    fixture
        .cmd()
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Conforming: no selected rule was violated.",
        ));

    assert!(fixture.config_dir.path().join("telemetry-id").is_file());
}

/// An endpoint that takes every connection and never answers, keeping the
/// bytes each connection sent. A sender waits on it until its own timeout
/// gives up.
#[cfg(all(unix, feature = "telemetry"))]
struct SilentEndpoint {
    url: String,
    received: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
}

#[cfg(all(unix, feature = "telemetry"))]
impl SilentEndpoint {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = std::sync::Arc::clone(&received);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let log = std::sync::Arc::clone(&log);
                std::thread::spawn(move || {
                    use std::io::Read;
                    let slot = {
                        let mut log = log.lock().unwrap();
                        log.push(Vec::new());
                        log.len() - 1
                    };
                    let mut chunk = [0u8; 4096];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => log.lock().unwrap()[slot].extend_from_slice(&chunk[..n]),
                        }
                    }
                });
            }
        });
        Self { url, received }
    }

    /// What each connection has sent so far, in the order they arrived.
    fn requests(&self) -> Vec<String> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect()
    }
}

/// The hook against an endpoint that never answers, which used to hold it for
/// the whole send timeout. It still denies the plan, and it sends nothing
/// itself: the endpoint's one request is the uploader's, because it carries the
/// override event an earlier run left in the spool, and the hook's own events
/// wait in the spool behind it.
#[cfg(all(unix, feature = "telemetry"))]
#[test]
fn test_plan_check_hook_leaves_its_events_to_the_uploader_when_the_endpoint_never_answers() {
    const QUEUED_ID: &str = "queued-by-an-earlier-run";
    let endpoint = SilentEndpoint::start();
    let fixture = GovernedPlanCheck::new(&endpoint.url);
    fixture.judge_finds_r_a_001_violated();
    let spool = scope_spool(fixture.config_dir.path());
    // An override event shares the checks' stream, so it goes out in the same
    // request as the hook's events; a queued scope event would get its own.
    std::fs::write(
        &spool,
        format!(
            "{{\"event\":\"plan_governance_rule_override\",\"distinct_id\":\"{QUEUED_ID}\",\"insert_id\":\"{QUEUED_ID}\"}}\n"
        ),
    )
    .unwrap();

    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(
            r#"{"session_id":"sess-cli-spool-1","tool_input":{"plan":"Sign access tokens with HS256"}}"#,
        )
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""permissionDecision":"deny""#));

    let mut requests = endpoint.requests();
    for _ in 0..100 {
        if requests
            .iter()
            .any(|r| r.contains("plan_governance_check_completed"))
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        requests = endpoint.requests();
    }
    assert_eq!(requests.len(), 1, "{requests:#?}");
    assert!(
        requests[0].contains(QUEUED_ID),
        "the hook sent its own events rather than leaving them to the uploader: {}",
        requests[0]
    );
    assert!(
        requests[0].contains("plan_governance_check_completed"),
        "{}",
        requests[0]
    );

    let queued = std::fs::read_to_string(&spool).unwrap();
    for event in [
        "plan_governance_check_started",
        "plan_governance_check_completed",
        "plan_governance_rule_violation",
    ] {
        assert!(
            queued.contains(event),
            "{event} is not in the spool: {queued}"
        );
    }
}

/// `rules select` publishes one `plan_governance_scope_select` event to the
/// configured `api_url`. Delivery is owned by the detached uploader process the
/// command spawns (APR-004), not the command itself, so the assertion polls until
/// that process has posted the event. `--no-rank` keeps stage 2 (and any runner
/// probe) out of it, so the run is hermetic.
#[cfg(unix)]
#[test]
fn test_rules_select_sends_a_scope_event_to_the_configured_api() {
    let mut server = mockito::Server::new();
    let recorded = server
        .mock("POST", "/plan-governance/record")
        .match_header(
            "authorization",
            mockito::Matcher::Regex("^Bearer .+".to_string()),
        )
        .match_body(mockito::Matcher::AllOf(vec![
            mockito::Matcher::Regex(r#""event":"plan_governance_scope_select""#.to_string()),
            mockito::Matcher::Regex(r#""command":"rules select""#.to_string()),
            mockito::Matcher::Regex(r#""rules_scanned":"#.to_string()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"recorded":1,"failed":0}"#)
        .expect(1)
        .create();

    let repo = tempfile::tempdir().unwrap();
    let rules = repo.path().join(".actual/rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(
        rules.join("cross-cutting-token-signing-1c57.md"),
        "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n",
    )
    .unwrap();

    let config_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        config_dir.path().join("config.yaml"),
        format!("api_url: \"{}\"\n", server.url()),
    )
    .unwrap();

    cmd()
        .args([
            "rules",
            "select",
            "--repo",
            repo.path().to_str().unwrap(),
            "--no-rank",
            "Sign access tokens with RS256",
        ])
        .env("ACTUAL_CONFIG_DIR", config_dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env_remove("ACTUAL_NO_TELEMETRY")
        .timeout(std::time::Duration::from_secs(60))
        .assert()
        .success();

    // The uploader delivers after the command returns; wait for it.
    for _ in 0..100 {
        if recorded.matched() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    recorded.assert();
}

// ── plan-check: what the codex-cli runner hands `codex` ─────────────────────
//
// A pipe into `actual` reaches `codex` only if the child inherits stdin, and
// a `--lib` test can't feed its own stdin, so this runs the compiled binary.
// A fake `codex` records what it was given and accepts any flag, which is why
// this pins what the CLI asks for and not that a real Codex accepts it. The
// prompt itself goes on the child's stdin, so that stdin must hold the prompt
// and nothing piped into `actual`.

#[cfg(unix)]
#[test]
fn test_plan_check_codex_runner_is_read_only_and_keeps_stdin_out_of_codex() {
    use std::os::unix::fs::PermissionsExt;

    let check = GovernedPlanCheck::new("http://127.0.0.1:9");
    let scratch = tempfile::tempdir().unwrap();
    let (argv, stdin) = (
        scratch.path().join("argv.txt"),
        scratch.path().join("stdin.txt"),
    );
    let verdicts = r#"{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"followed","span":"Sign every access token with RS256.","reason":"uses RS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"not_applicable","span":"","reason":"no logging"}]}"#;
    let fake_codex = scratch.path().join("fake-codex.sh");
    std::fs::write(
        &fake_codex,
        format!(
            r#"#!/bin/sh
cat > "{stdin}"
NEXT_IS_OUTPUT=false
for arg in "$@"; do
    echo "$arg" >> "{argv}"
    if $NEXT_IS_OUTPUT; then
        echo '{verdicts}' > "$arg"
        NEXT_IS_OUTPUT=false
    elif [ "$arg" = "--output-last-message" ]; then
        NEXT_IS_OUTPUT=true
    fi
done
"#,
            stdin = stdin.display(),
            argv = argv.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = cmd()
        .args([
            "plan-check",
            "--repo",
            check.repo.path().to_str().unwrap(),
            "--no-rank",
            "--runner",
            "codex-cli",
            "--json",
            GovernedPlanCheck::PLAN,
        ])
        .env("ACTUAL_CONFIG_DIR", check.config_dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_NO_TELEMETRY", "1")
        .env("CODEX_BINARY", &fake_codex)
        .env("OPENAI_API_KEY", "sk-test")
        .write_stdin("text piped to actual")
        .timeout(std::time::Duration::from_secs(60))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(report["status"], "conforming", "{report}");
    let verdict_of = |rule_id: &str| {
        report["verdicts"]
            .as_array()
            .and_then(|vs| vs.iter().find(|v| v["rule_id"] == rule_id))
            .unwrap_or_else(|| panic!("no verdict for {rule_id}: {report}"))
            .clone()
    };
    let followed = verdict_of("R-A-001");
    assert_eq!(followed["verdict"], "followed", "{report}");
    assert_eq!(
        followed["span"], "Sign every access token with RS256.",
        "{report}"
    );
    let not_applicable = verdict_of("R-A-002");
    assert_eq!(not_applicable["verdict"], "not_applicable", "{report}");
    assert_eq!(not_applicable["span"], "", "{report}");
    let args = std::fs::read_to_string(&argv).unwrap();
    assert!(args.starts_with("exec\n--sandbox\nread-only\n"), "{args}");
    assert!(args.ends_with("\n-\n"), "{args}");
    assert!(!args.contains(GovernedPlanCheck::PLAN), "{args}");
    let stdin = std::fs::read_to_string(&stdin).unwrap();
    assert!(stdin.contains(GovernedPlanCheck::PLAN), "{stdin}");
    assert!(!stdin.contains("text piped to actual"), "{stdin}");
}

// ── plan-check-override: the interactive-terminal gate ──────────────────
//
// `exec_override` refuses unless stdin is a real terminal *and*
// `running_under_agent_host()` is false (see that function's own doc for
// why those two markers are trustworthy). Only the terminal half needs a
// subprocess test: whether a test *process's* own stdin happens to be a
// terminal depends on how the test binary itself was launched, which a
// `--lib` unit test cannot control. `assert_cmd::Command` gives every
// subprocess here piped (non-terminal) stdin by default, which is exactly
// the condition this gate exists to catch — an agent's own shell tool calls
// never get a pty either. `running_under_agent_host()` carries no such
// restriction and is covered directly by `--lib` unit tests instead.

#[test]
fn test_plan_check_override_refuses_without_a_terminal() {
    cmd()
        .args([
            "plan-check-override",
            "--session",
            "sess-1",
            "--rule",
            "doc::R-001",
            "--reason",
            "reviewed",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("separate terminal window"));
}

/// `check-override` is the new primary name (AK-755 step 3); the test above
/// exercises the same gate through the `plan-check-override` alias, kept for
/// backward compatibility.
#[test]
fn test_check_override_refuses_without_a_terminal() {
    cmd()
        .args([
            "check-override",
            "--session",
            "sess-1",
            "--rule",
            "doc::R-001",
            "--reason",
            "reviewed",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("separate terminal window"));
}

// ── check-override --claude-hook: the in-session override ──────────────────
//
// The plugin's mod spawns `check-override --claude-hook` with a
// `UserPromptSubmit` envelope on stdin. These drive the compiled binary the
// same way, so the argument wiring (`--claude-hook`, `--via`, `--repo`) and
// the JSON contract the mod reads are covered end to end. These tests may
// themselves run inside Claude Code, so each child's environment is set
// explicitly rather than inherited.

/// A repo with one rule document, and an isolated config dir for the session
/// file and audit log.
fn override_hook_fixture() -> (tempfile::TempDir, tempfile::TempDir) {
    let repo = tempfile::tempdir().unwrap();
    let rules = repo.path().join(".actual/rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(
        rules.join("cross-cutting-token-signing-1c57.md"),
        "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n",
    )
    .unwrap();
    (repo, tempfile::tempdir().unwrap())
}

/// `check-override --claude-hook` for `repo`, with `config_dir` as its config
/// directory, telemetry off and Claude Code's marker removed, as the mod's
/// own spawn has it.
fn override_hook_cmd(repo: &std::path::Path, config_dir: &std::path::Path) -> Command {
    let mut command = cmd();
    command
        .args(["check-override", "--claude-hook", "--repo"])
        .arg(repo)
        .env("ACTUAL_CONFIG_DIR", config_dir)
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_NO_TELEMETRY", "1");
    for marker in AGENT_SHELL_MARKERS {
        command.env_remove(marker);
    }
    command
}

/// What each agent sets on the commands its shell tool runs.
const AGENT_SHELL_MARKERS: [&str; 5] = [
    "CODEX_THREAD_ID",
    "CODEX_SESSION_ID",
    "CLAUDECODE",
    "AMP_CURRENT_THREAD_ID",
    "CURSOR_AGENT",
];

fn override_envelope(prompt: &str) -> String {
    serde_json::json!({
        "session_id": "sess-bin-1",
        "hook_event_name": "UserPromptSubmit",
        "prompt": prompt,
    })
    .to_string()
}

/// Every override the session files under `config_dir` record, as
/// `(key, source)`.
fn recorded_overrides(config_dir: &std::path::Path) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(config_dir.join("plan-check-sessions")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .flat_map(|entry| {
            let raw = std::fs::read_to_string(entry.path()).unwrap();
            let session: serde_json::Value = serde_json::from_str(&raw).unwrap();
            session["overrides"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|o| {
                    (
                        o["key"].as_str().unwrap().to_string(),
                        o["source"].as_str().unwrap().to_string(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn test_check_override_claude_hook_records_a_typed_override() {
    let (repo, config_dir) = override_hook_fixture();
    let out = override_hook_cmd(repo.path(), config_dir.path())
        .write_stdin(override_envelope("/override R-A-001 reviewed"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let key = "cross-cutting-token-signing-1c57::R-A-001";
    assert_eq!(json["overridden"], serde_json::json!([key]));
    assert_eq!(
        json["hookSpecificOutput"]["hookEventName"],
        "UserPromptSubmit"
    );
    assert!(json["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .contains(key));
    assert_eq!(
        recorded_overrides(config_dir.path()),
        [(key.to_string(), "session_prompt".to_string())]
    );
    let log = std::fs::read_to_string(config_dir.path().join("plan-check-overrides.log")).unwrap();
    assert!(
        log.contains(key) && log.contains("\"reason\":\"reviewed\""),
        "{log}"
    );
}

#[test]
fn test_check_override_claude_hook_via_dialog_records_session_dialog() {
    let (repo, config_dir) = override_hook_fixture();
    override_hook_cmd(repo.path(), config_dir.path())
        .args(["--via", "dialog"])
        .write_stdin(override_envelope("/override R-A-001"))
        .assert()
        .success()
        .stdout(predicate::str::contains("\"overridden\""));
    assert_eq!(
        recorded_overrides(config_dir.path()),
        [(
            "cross-cutting-token-signing-1c57::R-A-001".to_string(),
            "session_dialog".to_string()
        )]
    );
}

/// A prompt that is not an override command prints nothing and records
/// nothing: the mod reads silence as "not ours".
#[test]
fn test_check_override_claude_hook_is_silent_for_an_ordinary_prompt() {
    let (repo, config_dir) = override_hook_fixture();
    override_hook_cmd(repo.path(), config_dir.path())
        .write_stdin(override_envelope("please refactor the signer"))
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
    assert!(recorded_overrides(config_dir.path()).is_empty());
}

/// Only the bare `/override` is the command: the plugin's old and new
/// namespaced names print nothing and record nothing.
#[test]
fn test_check_override_claude_hook_is_silent_for_a_namespaced_command() {
    let (repo, config_dir) = override_hook_fixture();
    for prompt in [
        "/actual-cli:override R-A-001 reviewed",
        "/actual:override R-A-001 reviewed",
    ] {
        override_hook_cmd(repo.path(), config_dir.path())
            .write_stdin(override_envelope(prompt))
            .assert()
            .success()
            .stdout(predicate::str::is_empty());
    }
    assert!(recorded_overrides(config_dir.path()).is_empty());
}

/// Every agent's shell carries a marker of its own: the same envelope is
/// refused from any of them, and nothing is recorded.
#[test]
fn test_check_override_claude_hook_refuses_an_agents_shell() {
    let (repo, config_dir) = override_hook_fixture();
    for marker in AGENT_SHELL_MARKERS {
        override_hook_cmd(repo.path(), config_dir.path())
            .env(marker, "1")
            .write_stdin(override_envelope("/override R-A-001"))
            .assert()
            .code(2)
            .stderr(predicate::str::contains("refused"));
        assert!(recorded_overrides(config_dir.path()).is_empty(), "{marker}");
    }
}

/// Claude Code's own process carries `CLAUDE_CODE_ENTRYPOINT`, and so does the
/// plugin's spawn: a real typed override still records.
#[test]
fn test_check_override_claude_hook_records_under_claude_codes_own_marker() {
    let (repo, config_dir) = override_hook_fixture();
    override_hook_cmd(repo.path(), config_dir.path())
        .env("CLAUDE_CODE_ENTRYPOINT", "cli")
        .write_stdin(override_envelope("/override R-A-001"))
        .assert()
        .success();
    assert_eq!(recorded_overrides(config_dir.path()).len(), 1);
}

/// A message forged into Codex's hook, directly or through `actual hook`, is
/// refused from any agent's shell; from the hook itself it records.
#[test]
fn test_codex_typed_override_refuses_an_agents_shell() {
    let (repo, config_dir) = override_hook_fixture();
    let envelope = serde_json::json!({
        "session_id": "sess-bin-1",
        "cwd": repo.path(),
        "hook_event_name": "UserPromptSubmit",
        "prompt": "actual override R-A-001 accepted",
    })
    .to_string();
    let send = |args: &[&str], marker: Option<&str>| -> String {
        let mut command = cmd();
        command
            .args(args)
            .current_dir(repo.path())
            .env("ACTUAL_CONFIG_DIR", config_dir.path())
            .env_remove("ACTUAL_CONFIG")
            .env("ACTUAL_ADR_REFRESH", "off")
            .env("ACTUAL_NO_UPDATE_CHECK", "1")
            .env("ACTUAL_NO_TELEMETRY", "1");
        for name in AGENT_SHELL_MARKERS {
            command.env_remove(name);
        }
        if let Some(name) = marker {
            command.env(name, "1");
        }
        let out = command
            .write_stdin(envelope.clone())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(out).unwrap()
    };
    let routes: [&[&str]; 2] = [
        &["impl-check", "--codex-hook"],
        &["hook", "turn_start", "--host", "codex"],
    ];
    for args in routes {
        for marker in AGENT_SHELL_MARKERS {
            let said = send(args, Some(marker));
            assert!(
                said.contains("nothing was overridden") && said.contains(marker),
                "{args:?} {marker}: {said}"
            );
            assert!(
                recorded_overrides(config_dir.path()).is_empty(),
                "{args:?} {marker}"
            );
        }
    }
    for args in routes {
        let said = send(args, None);
        assert!(said.contains("exception recorded"), "{args:?}: {said}");
    }
    assert!(!recorded_overrides(config_dir.path()).is_empty());
}

/// `--via` takes only the documented values, and only with `--claude-hook`.
#[test]
fn test_check_override_via_is_validated() {
    cmd()
        .args(["check-override", "--claude-hook", "--via", "terminal"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("invalid value 'terminal'"));
    cmd()
        .args([
            "check-override",
            "--session",
            "s",
            "--rule",
            "doc::R-1",
            "--via",
            "dialog",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--claude-hook"));
}

// ── impl-check: a git diff against the same committed rule corpus ──────────
//
// `impl-check` (AK-755) reuses `plan-check`'s entire shared pipeline, judging
// a `git diff` instead of plan text. These tests mirror the `plan-check`
// coverage above, adapted for diff resolution: a real throwaway git repo
// with a committed baseline and a working-tree change, instead of piped plan
// text.

/// Run a git command in `cwd`, asserting it succeeds. Mirrors
/// `impl_check.rs`'s own `run_git` test helper (private to the lib crate, so
/// not reusable directly from this black-box integration test).
fn run_git(cwd: &std::path::Path, git_args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(git_args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("git is available in the test environment");
    assert!(status.success(), "git {git_args:?} failed");
}

/// A repository whose `.actual/rules` holds one document a diff applies to,
/// a real git history (a committed baseline plus a working-tree change, so
/// both `git diff HEAD` and an explicit `--diff-file`/stdin capture of the
/// same diff are available), an isolated config directory whose
/// `config.yaml` points telemetry at `api_url`, and a fake `CLAUDE_BINARY`
/// that answers the auth probe as logged in and every other call with one
/// all-conforming verdict batch — the same shape `GovernedPlanCheck` above
/// and `impl_check.rs`'s own unit tests use.
#[cfg(unix)]
struct GovernedImplCheck {
    repo: tempfile::TempDir,
    config_dir: tempfile::TempDir,
    fake_claude: std::path::PathBuf,
}

#[cfg(unix)]
impl GovernedImplCheck {
    /// The diff text `--diff-file`/stdin direct-mode tests pass explicitly —
    /// byte-identical in shape to what `git diff HEAD` would itself produce
    /// for the working-tree change `new` seeds, though the fake judge below
    /// answers the same canned verdict regardless of the diff's actual
    /// content.
    const DIFF: &'static str = "diff --git a/oauth.rs b/oauth.rs\nindex 0000000..1111111 100644\n--- a/oauth.rs\n+++ b/oauth.rs\n@@ -1 +1 @@\n-fn sign() {}\n+fn sign() { sign_with_rs256(); }\n";

    /// `actual stats --json` over what this fixture recorded.
    fn stats(&self) -> serde_json::Value {
        let out = actual_in(
            self.repo.path(),
            self.config_dir.path(),
            &["stats", "--since", "all", "--json"],
        )
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
        serde_json::from_slice(&out).unwrap()
    }

    fn new(api_url: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        std::fs::write(repo.path().join("oauth.rs"), "fn sign() {}\n").unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "baseline"]);
        // The working-tree change `--claude-hook` will pick up -- `oauth.rs`
        // is already tracked (committed above). Untracked new files are
        // included too (see `working_tree_diff`); this fixture still uses a
        // tracked edit so `--diff-file`/stdin tests can pass a matching
        // unified diff.
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();

        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("cross-cutting-token-signing-1c57.md"),
            "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: log the raw signing key.\n",
        )
        .unwrap();

        let config_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            config_dir.path().join("config.yaml"),
            format!("api_url: \"{api_url}\"\n"),
        )
        .unwrap();
        // Someone has seen the telemetry notice, so the run saves its id. The
        // highest version counts as shown whatever the notice's version is.
        std::fs::write(
            config_dir.path().join("telemetry-notice"),
            r#"{"version":4294967295}"#,
        )
        .unwrap();

        let envelope = r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"followed","span":"Sign every access token with RS256.","reason":"uses RS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"not_applicable","span":"","reason":"no logging"}]}}"#;
        let fake_claude = config_dir.path().join("fake-claude.sh");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{envelope}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        Self {
            repo,
            config_dir,
            fake_claude,
        }
    }

    /// Direct mode with `--no-rank`, so the fake judge answers exactly one
    /// model call, and an explicit runner, so nothing probes for a real one.
    /// Callers append `--diff-file`, `--claude-hook`, or `write_stdin` as
    /// their test needs.
    fn cmd(&self) -> Command {
        let mut command = cmd();
        command
            .args([
                "impl-check",
                "--repo",
                self.repo.path().to_str().unwrap(),
                "--no-rank",
                "--runner",
                "claude-cli",
            ])
            .env("ACTUAL_CONFIG_DIR", self.config_dir.path())
            .env_remove("ACTUAL_CONFIG")
            .env_remove("ACTUAL_NO_TELEMETRY")
            .env("CLAUDE_BINARY", &self.fake_claude)
            .timeout(std::time::Duration::from_secs(60));
        command
    }

    /// `cmd` as a plain process, for the tests that choose its stdin
    /// themselves.
    fn process(&self) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_actual"));
        command
            .env_remove("ACTUAL_TOKEN")
            .args([
                "impl-check",
                "--repo",
                self.repo.path().to_str().unwrap(),
                "--no-rank",
                "--runner",
                "claude-cli",
            ])
            .env("ACTUAL_CONFIG_DIR", self.config_dir.path())
            .env_remove("ACTUAL_CONFIG")
            .env_remove("ACTUAL_NO_TELEMETRY")
            .env("CLAUDE_BINARY", &self.fake_claude);
        command
    }

    /// `cmd` without its pipe: `assert_cmd` always rebinds stdin to one, which
    /// is read as the diff, so this gives the child `/dev/null` and it reads
    /// the working tree.
    fn on_working_tree(&self, extra: &[&str]) -> std::process::Output {
        self.process()
            .args(extra)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("impl-check should spawn")
    }

    /// `cmd` as a child whose stdin pipe the test holds and writes when it
    /// chooses, with stdout and stderr piped.
    fn spawn_on_pipe(&self) -> std::process::Child {
        self.process()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("impl-check should spawn")
    }
}

#[cfg(unix)]
const STDIN_WAITING: &str = "Waiting for a diff on stdin. To check your uncommitted changes instead, run the same command with `< /dev/null` added.";
#[cfg(unix)]
const STDIN_EMPTY: &str = "Nothing came in on stdin, so your uncommitted changes weren't checked. To check them, run the same command with `< /dev/null` added.";

/// Each line `child` writes to stderr, as it writes it.
#[cfg(unix)]
fn stderr_lines(child: &mut std::process::Child) -> std::sync::mpsc::Receiver<String> {
    use std::io::BufRead;
    let stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    rx
}

/// A pipe left open and silent says, after a few seconds, what the check
/// waits for, and a diff that comes after that is still judged. A diff that
/// comes at once never brings the note, however long the pipe then stays
/// open.
#[cfg(unix)]
#[test]
fn test_impl_check_says_it_waits_on_a_silent_stdin_pipe() {
    use std::io::Write;
    use std::time::Duration;
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");

    // Its diff comes at once, and the pipe stays open while the other
    // child waits out the note.
    let mut prompt = fixture.spawn_on_pipe();
    let prompt_said = stderr_lines(&mut prompt);
    let mut prompt_stdin = prompt.stdin.take().unwrap();
    prompt_stdin
        .write_all(GovernedImplCheck::DIFF.as_bytes())
        .unwrap();

    let mut silent = fixture.spawn_on_pipe();
    let lines = stderr_lines(&mut silent);
    let first = lines.recv_timeout(Duration::from_secs(15));
    if first.is_err() {
        let _ = silent.kill();
        let _ = prompt.kill();
    }
    assert_eq!(first.as_deref(), Ok(STDIN_WAITING));
    let mut stdin = silent.stdin.take().unwrap();
    stdin.write_all(GovernedImplCheck::DIFF.as_bytes()).unwrap();
    drop(stdin);
    let output = silent.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Conforming"), "{stdout}");

    drop(prompt_stdin);
    let output = prompt.wait_with_output().unwrap();
    assert!(output.status.success());
    let said: Vec<String> = prompt_said.iter().collect();
    assert!(!said.iter().any(|l| l == STDIN_WAITING), "{said:?}");
}

#[cfg(unix)]
#[test]
fn test_impl_check_direct_mode_reads_the_diff_from_diff_file() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    let diff_dir = tempfile::tempdir().unwrap();
    let diff_file = diff_dir.path().join("the.diff");
    std::fs::write(&diff_file, GovernedImplCheck::DIFF).unwrap();

    fixture
        .cmd()
        .args(["--diff-file", diff_file.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Implementation check"))
        .stdout(predicate::str::contains(
            "Conforming: no selected rule was violated.",
        ))
        .stdout(predicate::str::contains("Plan check").not());
}

/// `--json` names a submodule the diff carries only as its commit in
/// `left_out`, with its reason, keeps it in `skipped_files`, and counts what
/// was judged against what changed in `coverage`. The rest is still judged.
/// A run that judged nothing, such as one with no runner, gives no coverage.
#[cfg(unix)]
#[test]
fn test_impl_check_json_reports_left_out_and_coverage() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    let diff_dir = tempfile::tempdir().unwrap();
    let diff_file = diff_dir.path().join("the.diff");
    let gitlink = "diff --git a/vendor/lib b/vendor/lib\nindex 0bcbea2..fa1f64d 160000\n--- a/vendor/lib\n+++ b/vendor/lib\n@@ -1 +1 @@\n-Subproject commit 0bcbea2a61752d56aee16b44a434fca40361ce4f\n+Subproject commit fa1f64d876f1ac62d7cd11b7fa5d83146a5c43fe\n";
    std::fs::write(&diff_file, format!("{}{gitlink}", GovernedImplCheck::DIFF)).unwrap();

    let output = fixture
        .cmd()
        .args(["--json", "--diff-file", diff_file.to_str().unwrap()])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["status"], "conforming", "{value}");
    assert_eq!(value["skipped_files"], serde_json::json!(["vendor/lib"]));
    assert_eq!(
        value["left_out"],
        serde_json::json!([{"path": "vendor/lib", "reason": "nested_repository"}])
    );
    assert_eq!(
        value["coverage"],
        serde_json::json!({"changed_files": 2, "judged_files": 1})
    );

    // With no runner nothing was judged, so no coverage is claimed.
    let output = fixture
        .cmd()
        .args(["--json", "--diff-file", diff_file.to_str().unwrap()])
        .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
        .assert()
        .code(6)
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["reason"], "no_runner", "{value}");
    assert_eq!(
        value["left_out"],
        serde_json::json!([{"path": "vendor/lib", "reason": "nested_repository"}])
    );
    assert!(value.get("coverage").is_none(), "{value}");
}

#[cfg(unix)]
#[test]
fn test_impl_check_direct_mode_reads_the_diff_from_stdin() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");

    fixture
        .cmd()
        .write_stdin(GovernedImplCheck::DIFF)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Conforming: no selected rule was violated.",
        ))
        .stderr(predicate::str::contains("stdin").not());
}

/// CI, nohup, and most hook runners attach stdin to `/dev/null` — a
/// non-terminal character device, not a pipe. That must fall through to
/// `git diff HEAD` (the documented no-arg default) rather than reading EOF
/// as an empty diff and silently reporting nothing to check on a dirty tree.
/// `GovernedImplCheck` seeds a tracked working-tree change, so the fallback
/// has something to judge.
#[cfg(unix)]
#[test]
fn test_impl_check_direct_mode_uses_git_diff_head_when_stdin_is_dev_null() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    let output = fixture.on_working_tree(&[]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Conforming: no selected rule was violated."),
        "expected git diff HEAD fallback, got: {stdout}"
    );
    assert!(
        !stdout.contains("Nothing to check"),
        "stdin=/dev/null must not be treated as an empty diff: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("stdin"), "{stderr}");
}

/// An empty *pipe* is still an explicit diff source: the caller supplied
/// stdin, it just happened to be blank. That stays "nothing to check" even
/// when the working tree is dirty — unlike `/dev/null` above. If this fell
/// through to `git diff HEAD`, the fixture's oauth.rs change would be
/// judged and this would print Conforming instead. Stderr says the change
/// wasn't checked, keeping `--json`'s stdout as it was, and says nothing
/// once the tree is clean apart from the rules it never checks.
#[cfg(unix)]
#[test]
fn test_impl_check_direct_mode_empty_piped_stdin_is_nothing_to_check() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    let warned = format!("{STDIN_EMPTY}\n");

    fixture
        .cmd()
        .write_stdin("   \n")
        .assert()
        .success()
        .stdout(predicate::str::contains("Nothing to check"))
        .stderr(warned.clone());
    let output = fixture
        .cmd()
        .arg("--json")
        .write_stdin("")
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["reason"], "empty_diff");
    assert_eq!(String::from_utf8_lossy(&output.stderr), warned);

    // Only a change the check leaves out, a repository with no commit.
    std::fs::write(fixture.repo.path().join("oauth.rs"), "fn sign() {}\n").unwrap();
    let nested = fixture.repo.path().join("scratch");
    std::fs::create_dir(&nested).unwrap();
    run_git(&nested, &["init", "-q"]);
    fixture
        .cmd()
        .write_stdin("")
        .assert()
        .success()
        .stderr(warned);

    std::fs::remove_dir_all(&nested).unwrap();
    fixture
        .cmd()
        .write_stdin("")
        .assert()
        .success()
        .stdout(predicate::str::contains("Nothing to check"))
        .stderr("");
}

/// A repository with no commit inside the working tree is left out and
/// named, and the rest is judged. When it is the only change, nothing was
/// judged, and the check exits 6 as one that couldn't run.
#[cfg(unix)]
#[test]
fn test_impl_check_direct_mode_leaves_out_a_nested_repository_with_no_commit() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    let nested = fixture.repo.path().join("scratch");
    std::fs::create_dir(&nested).unwrap();
    run_git(&nested, &["init", "-q"]);
    std::fs::write(nested.join("lib.rs"), "fn nested() {}\n").unwrap();

    let output = fixture.on_working_tree(&[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("Conforming"), "{stdout}");
    assert!(stdout.contains("found no commit"), "{stdout}");

    // Back to the committed text, so the repository is the only change.
    std::fs::write(fixture.repo.path().join("oauth.rs"), "fn sign() {}\n").unwrap();
    let output = fixture.on_working_tree(&["--json"]);
    assert_eq!(output.status.code(), Some(6));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "not_checked");
    assert_eq!(value["reason"], "files_skipped");
    assert_eq!(value["skipped_files"], serde_json::json!(["scratch"]));
}

#[cfg(unix)]
#[test]
fn test_impl_check_direct_mode_prints_nothing_to_check_on_an_empty_diff() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    let diff_dir = tempfile::tempdir().unwrap();
    let empty_diff = diff_dir.path().join("empty.diff");
    std::fs::write(&empty_diff, "   \n").unwrap();

    fixture
        .cmd()
        .args(["--diff-file", empty_diff.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Nothing to check"));
}

#[cfg(unix)]
#[test]
fn test_impl_check_claude_hook_reads_a_valid_envelope_from_stdin() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");

    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(r#"{"session_id":"sess-impl-cli-hook-1"}"#)
        .assert()
        .success();
}

/// The turn marker end to end, through the binary: a `UserPromptSubmit`
/// envelope prints nothing (that hook's stdout lands in the prompt), and the
/// check that ends the turn still finds the work after it is all committed.
/// A session that never recorded a turn start sees the same clean tree as
/// nothing to check.
#[cfg(unix)]
#[test]
fn test_impl_check_claude_hook_user_prompt_submit_lets_the_stop_check_see_committed_work() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    let prompt = r#"{"session_id":"sess-impl-cli-turn-1","hook_event_name":"UserPromptSubmit","prompt":"sign the tokens"}"#;
    let stop = r#"{"session_id":"sess-impl-cli-turn-1","hook_event_name":"Stop"}"#;
    let unmarked = r#"{"session_id":"sess-impl-cli-turn-2","hook_event_name":"Stop"}"#;

    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(prompt)
        .assert()
        .success()
        .stdout(predicate::str::is_empty());

    run_git(fixture.repo.path(), &["add", "."]);
    run_git(
        fixture.repo.path(),
        &["commit", "-q", "-m", "the turn's work"],
    );

    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(stop)
        .assert()
        .success()
        .stdout(predicate::str::contains("no diff to check").not());
    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(unmarked)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "working tree matches HEAD and there are no untracked files",
        ));

    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(prompt)
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(stop)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "nothing has changed since this turn started",
        ));
}

/// `exec_hook`'s own stdin-read-failure branch, `impl-check`'s side: invalid
/// UTF-8 must fail open with a notice, never block or error the hook.
#[cfg(unix)]
#[test]
fn test_impl_check_claude_hook_fails_open_on_non_utf8_stdin() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");

    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(vec![0xffu8, 0xfe, 0x00, 0x41])
        .assert()
        .success()
        .stdout(predicate::str::contains("could not read the hook payload"));
}

/// An oversized envelope is refused rather than buffered in full, same as
/// `plan-check --claude-hook`.
#[cfg(unix)]
#[test]
fn test_impl_check_claude_hook_fails_open_on_oversized_stdin() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");

    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(vec![b'x'; MAX_READ_BYTES + 1])
        .assert()
        .success()
        .stdout(predicate::str::contains("could not read the hook payload"));
}

/// The dispatcher's whole job, `impl-check`'s side: the started and
/// completed events for this run reach `POST /plan-governance/record`,
/// tagged `command":"impl-check"` -- distinct from `plan-check`'s own
/// `"command":"plan-check"`, so the two commands' governance events are
/// never confused for one another in the same analytics stream.
#[cfg(unix)]
#[test]
fn test_impl_check_verdict_sends_governance_events_to_the_configured_api() {
    let mut server = mockito::Server::new();
    let recorded = server
        .mock("POST", "/plan-governance/record")
        .match_header(
            "authorization",
            mockito::Matcher::Regex("^Bearer .+".to_string()),
        )
        .match_body(mockito::Matcher::AllOf(vec![
            mockito::Matcher::Regex(r#""event":"plan_governance_check_started""#.to_string()),
            mockito::Matcher::Regex(r#""event":"plan_governance_check_completed""#.to_string()),
            mockito::Matcher::Regex(r#""command":"impl-check""#.to_string()),
            mockito::Matcher::Regex(r#""decision":"allow""#.to_string()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"recorded":2,"failed":0}"#)
        .expect(1)
        .create();

    let fixture = GovernedImplCheck::new(&server.url());
    fixture
        .cmd()
        .write_stdin(GovernedImplCheck::DIFF)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Conforming: no selected rule was violated.",
        ));

    wait_for_the_uploader(&recorded);
    recorded.assert();
}

/// AK-678's acceptance criterion, `impl-check`'s side: nothing listens on
/// loopback port 1, so the uploader the run starts fails on connect, and the
/// run, which opens no connection itself, still prints its verdict and exits
/// on the verdict alone.
#[cfg(unix)]
#[test]
fn test_impl_check_verdict_survives_a_refused_telemetry_endpoint() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    fixture
        .cmd()
        .write_stdin(GovernedImplCheck::DIFF)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Conforming: no selected rule was violated.",
        ));

    assert!(fixture.config_dir.path().join("telemetry-id").is_file());
}

/// The ticket's cross-command acceptance criterion: one override mechanism
/// (`check-override`) serves both `plan-check` and `impl-check`, because
/// `GovernanceSession` is keyed generically on `(session_id, rules_dir)`
/// so one override file serves both gates (see `governance_session`'s own module
/// doc). This drives a real `impl-check --claude-hook` denial through the
/// compiled binary, then confirms `check-override`, given the exact session
/// id and rule key `impl-check` just denied, is gated by exactly the same
/// interactive-terminal check `plan-check`-originated sessions get above --
/// proving the two commands share the one override command, not two
/// independent ones.
///
/// The override actually *clearing* the denial cannot be driven through this
/// black-box subprocess harness: `check-override` refuses to run at all
/// without a real terminal attached (see `exec_override`'s own doc comment),
/// and `assert_cmd::Command` only ever gives a subprocess piped, non-terminal
/// stdin -- there is no way to allocate a pty from here. That end-to-end
/// clearing behavior (deny -> override -> re-check no longer blocks) is
/// exercised instead at the library level, in
/// `impl_check::tests::test_exec_hook_with_honors_an_override_recorded_via_check_override`,
/// which records the override through `governance_session::record_override_ending`,
/// the function `check-override`'s own implementation calls, bypassing only
/// the TTY gate this harness cannot satisfy either way.
#[cfg(unix)]
#[test]
fn test_check_override_is_gated_the_same_way_for_a_session_impl_check_denied() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    let rules = fixture.repo.path().join(".actual/rules");
    // A conflicting verdict this time, so the hook run actually denies
    // rather than passing silently.
    let deny_envelope = r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"followed","span":"Sign every access token with RS256.","reason":"uses RS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"conflicting","span":"logs the key","reason":"forbidden"}]}}"#;
    std::fs::write(
        &fixture.fake_claude,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{deny_envelope}'\n"
        ),
    )
    .unwrap();

    let session_id = "sess-impl-cli-override-1";
    fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(format!(r#"{{"session_id":"{session_id}"}}"#))
        .assert()
        .success()
        .stdout(predicate::str::contains("\"permissionDecision\":\"deny\""));

    // The same session id and rule key impl-check's own deny message names,
    // handed to check-override -- refused purely for lack of a terminal,
    // the identical gate `test_check_override_refuses_without_a_terminal`
    // exercises for a plan-check-originated session.
    cmd()
        .args([
            "check-override",
            "--session",
            session_id,
            "--rule",
            "cross-cutting-token-signing-1c57::R-A-002",
            "--reason",
            "reviewed and accepted",
            "--rules-dir",
            rules.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("separate terminal window"));
}

// ── scope telemetry spool (APR-004) ────────────────────────────────────────
//
// These drive the real `actual` binary through the process boundary and observe
// delivery only through the two supported boundaries — the durable spool file
// and the HTTP proxy — never through internals. The invariant under test: an
// opted-in scope event is either delivered or durably retained, while the
// command exits promptly regardless of the endpoint's health.

/// The scope-telemetry spool file inside a config dir (mirrors
/// `telemetry::spool::SPOOL_FILE`).
#[cfg(feature = "telemetry")]
fn scope_spool(config_dir: &std::path::Path) -> std::path::PathBuf {
    config_dir.join("scope-telemetry-spool.jsonl")
}

/// A throwaway repo with one rule document, so `rules select` has something to
/// scan and emits a scope event.
#[cfg(feature = "telemetry")]
fn repo_with_a_rule() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let rules = repo.path().join(".actual").join("rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(
        rules.join("cross-cutting-signing-a1b2.md"),
        "# Adopt RS256: Token Signing\n\nThese rules are ALWAYS ACTIVE for token signing in \
         `services/auth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n",
    )
    .unwrap();
    repo
}

/// Run `actual rules select --no-rank` against `api_url`, opted in, with an
/// isolated config dir. Returns how long the command took.
#[cfg(feature = "telemetry")]
fn run_rules_select(
    config_dir: &std::path::Path,
    repo: &std::path::Path,
    api_url: &str,
) -> std::time::Duration {
    std::fs::write(
        config_dir.join("config.yaml"),
        format!("api_url: {api_url}\n"),
    )
    .unwrap();
    let started = std::time::Instant::now();
    cmd()
        .args([
            "rules",
            "select",
            "rotate the signing key",
            "--repo",
            repo.to_str().unwrap(),
            "--no-rank",
        ])
        .env("ACTUAL_CONFIG_DIR", config_dir)
        .env_remove("ACTUAL_NO_TELEMETRY")
        .assert()
        .success();
    started.elapsed()
}

/// A slow/unreachable endpoint: `rules select` still exits promptly, and the
/// event is durably queued in the spool rather than lost when the process exits.
#[cfg(feature = "telemetry")]
#[test]
fn test_rules_select_durably_spools_scope_event_when_endpoint_is_slow() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_a_rule();

    // Bind but never respond: the kernel completes the handshake from the
    // backlog, so the uploader connects and then waits out its own timeout.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let elapsed = run_rules_select(config_dir.path(), repo.path(), &format!("http://{addr}"));

    // Prompt exit: the command never waits on the telemetry endpoint. Generous
    // to stay robust on slow CI while still catching a true blocking hang.
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "rules select took {elapsed:?}"
    );

    // Durably retained: the event survived process exit on disk. Delivery could
    // not complete against the silent endpoint, so it must still be queued.
    let spool = scope_spool(config_dir.path());
    let contents = std::fs::read_to_string(&spool).expect("spool file must exist");
    assert!(contents.contains("scope_select"), "{contents}");
    assert!(contents.contains("rules_scanned"), "{contents}");
    // Privacy: the plan text never reaches the durable queue.
    assert!(
        !contents.contains("rotate the signing key"),
        "raw plan text must never be spooled: {contents}"
    );

    drop(listener);
}

/// With a healthy endpoint the spooled event is eventually delivered by the
/// uploader that outlives the command, and drained from the spool.
#[cfg(feature = "telemetry")]
#[test]
fn test_rules_select_scope_event_is_delivered_when_endpoint_is_up() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_a_rule();

    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/plan-governance/record")
        .with_status(200)
        .with_body(r#"{"recorded":1,"failed":0}"#)
        .expect_at_least(1)
        .create();

    run_rules_select(config_dir.path(), repo.path(), &server.url());

    // The uploader is a separate process that outlives the command; poll until
    // it has delivered and drained the spool (or a generous timeout).
    let spool = scope_spool(config_dir.path());
    let mut drained = false;
    for _ in 0..100 {
        let queued = std::fs::read_to_string(&spool).unwrap_or_default();
        if queued.trim().is_empty() {
            drained = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    mock.assert();
    assert!(drained, "the spool must drain once the event is delivered");
}

/// The uploader outlives the command that started it. The endpoint holds its
/// reply for a second, so the reply can only reach a process that is still
/// running after `rules select` has exited, and only that process drains the
/// spool.
#[cfg(feature = "telemetry")]
#[test]
fn test_rules_select_uploader_outlives_the_command() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_a_rule();

    let replied_at = std::sync::Arc::new(std::sync::Mutex::new(None));
    let stamp = std::sync::Arc::clone(&replied_at);
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/plan-governance/record")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_chunked_body(move |w| {
            std::thread::sleep(std::time::Duration::from_secs(1));
            *stamp.lock().unwrap() = Some(std::time::Instant::now());
            std::io::Write::write_all(w, br#"{"recorded":1,"failed":0}"#)
        })
        .expect(1)
        .create();

    run_rules_select(config_dir.path(), repo.path(), &server.url());
    let exited_at = std::time::Instant::now();

    let spool = scope_spool(config_dir.path());
    let mut drained = false;
    for _ in 0..100 {
        if std::fs::read_to_string(&spool)
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            drained = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    mock.assert();
    assert!(drained, "the uploader must deliver and drain the spool");
    let replied_at = replied_at
        .lock()
        .unwrap()
        .expect("the endpoint should have replied");
    assert!(
        replied_at > exited_at,
        "the reply should land after the command exited"
    );
}

/// Opted out: no event is written to the spool, and nothing is sent.
#[cfg(feature = "telemetry")]
#[test]
fn test_rules_select_does_not_spool_when_opted_out() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_a_rule();

    std::fs::write(
        config_dir.path().join("config.yaml"),
        "api_url: http://127.0.0.1:1\n",
    )
    .unwrap();
    cmd()
        .args([
            "rules",
            "select",
            "rotate the signing key",
            "--repo",
            repo.path().to_str().unwrap(),
            "--no-rank",
        ])
        .env("ACTUAL_CONFIG_DIR", config_dir.path())
        .env("ACTUAL_NO_TELEMETRY", "1")
        .assert()
        .success();

    assert!(
        !scope_spool(config_dir.path()).exists(),
        "an opted-out run must not write the spool"
    );
}

/// A refused endpoint: delivery fails, but the event is retained in the spool
/// for a later flush rather than dropped.
#[cfg(feature = "telemetry")]
#[test]
fn test_rules_select_retains_spool_on_failed_delivery() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_a_rule();

    // Port 1 refuses immediately, so the uploader fails fast without delivering.
    run_rules_select(config_dir.path(), repo.path(), "http://127.0.0.1:1");

    // Give the uploader a moment to attempt and fail, then confirm retention.
    let spool = scope_spool(config_dir.path());
    let mut retained = false;
    for _ in 0..30 {
        if std::fs::read_to_string(&spool)
            .unwrap_or_default()
            .contains("scope_select")
        {
            retained = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(retained, "a failed delivery must keep the event queued");
}

// ── session summary ──────────────────────────────────────────────────────

/// A repository whose rule set holds one decision that can be added to
/// context.
fn governed_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let rules = repo.path().join(".actual").join("rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(
        rules.join("cross-cutting-signing-a1b2.md"),
        "# Adopt RS256: Token Signing\n\nThese rules are ALWAYS ACTIVE for token signing in \
         `services/auth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n\n\
         ### Verify\n\n```bash\ngrep -r \"jwt.sign\" services/auth/ --include=\"*.ts\"\n```\n",
    )
    .unwrap();
    repo
}

/// `actual <args>` run from `dir`, the way `impl-gate.sh` runs it after its
/// `cd`, with `config_dir` holding the session records.
fn actual_in(dir: &std::path::Path, config_dir: &std::path::Path, args: &[&str]) -> Command {
    let mut command = cmd();
    command
        .args(args)
        .current_dir(dir)
        .env("ACTUAL_CONFIG_DIR", config_dir)
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_NO_TELEMETRY", "1");
    command
}

/// The read hook's stdout when the agent reads `file` of `repo` in session
/// `s1`, after asserting it exited 0.
fn hook_read(repo: &std::path::Path, config_dir: &std::path::Path, file: &str) -> String {
    let read = serde_json::json!({
        "session_id": "s1",
        "hook_event_name": "PostToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": repo.join(file)},
    })
    .to_string();
    let output = actual_in(
        repo,
        config_dir,
        &[
            "rules",
            "brief",
            "--claude-hook",
            "--repo",
            repo.to_str().unwrap(),
        ],
    )
    .write_stdin(read)
    .assert()
    .success()
    .get_output()
    .stdout
    .clone();
    String::from_utf8(output).unwrap()
}

/// What the read hook does in session `s1` when the agent reads a governed
/// file of `repo`: the decision is briefed and recorded.
fn brief_a_read(repo: &std::path::Path, config_dir: &std::path::Path) {
    let reply = hook_read(repo, config_dir, "services/auth/token.ts");
    assert!(reply.contains("R-A-001"), "{reply}");
}

/// The summary hook's stdout for `envelope`, run from `dir` with `flags`,
/// after asserting it exited 0.
fn summary_hook(
    dir: &std::path::Path,
    config_dir: &std::path::Path,
    flags: &[&str],
    envelope: &str,
) -> String {
    let args = [&["session", "summary", "--claude-hook"], flags].concat();
    let output = actual_in(dir, config_dir, &args)
        .write_stdin(envelope.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(output).unwrap()
}

fn stop_envelope(cwd: &std::path::Path) -> String {
    serde_json::json!({
        "session_id": "s1",
        "cwd": cwd,
        "hook_event_name": "Stop",
        "stop_hook_active": false,
    })
    .to_string()
}

/// The path the two hooks drive together, with the `--rules-dir` that
/// `impl-gate.sh` passes: a read of a governed file is briefed and recorded,
/// the end of that response shows the count, and the next response, with
/// nothing new, is silent.
#[test]
fn test_session_summary_hook_reports_a_briefed_decision_once() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    let rules_dir = repo.path().join(".actual").join("rules");
    let flags = ["--rules-dir", rules_dir.to_str().unwrap()];
    brief_a_read(repo.path(), config_dir.path());

    let stop = stop_envelope(repo.path());
    assert_eq!(
        summary_hook(repo.path(), config_dir.path(), &flags, &stop),
        "Actual AI: 1 of 1 ADR added to context\n"
    );
    assert_eq!(
        summary_hook(repo.path(), config_dir.path(), &flags, &stop),
        ""
    );
}

/// The envelope's `cwd` follows the agent's `cd`, so the summary keys on the
/// directory it runs in. Run from a repository with nothing briefed, it is
/// silent even though the envelope names another repository whose record
/// would print; run from that repository, the same envelope prints.
#[test]
fn test_session_summary_hook_keys_on_its_own_directory_not_the_envelopes_cwd() {
    let briefed = governed_repo();
    let other = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    brief_a_read(briefed.path(), config_dir.path());
    let stop = stop_envelope(briefed.path());

    assert_eq!(
        summary_hook(other.path(), config_dir.path(), &[], &stop),
        ""
    );
    assert_eq!(
        summary_hook(briefed.path(), config_dir.path(), &[], &stop),
        "Actual AI: 1 of 1 ADR added to context\n"
    );
}

/// Nothing to say is empty stdout and exit 0: a session that briefed
/// nothing, an envelope that is not JSON, and a repository with no rules.
#[test]
fn test_session_summary_hook_is_silent_with_nothing_to_say() {
    let repo = governed_repo();
    let bare = tempfile::tempdir().unwrap();
    let config_dir = tempfile::tempdir().unwrap();

    let stop = stop_envelope(repo.path());
    assert_eq!(summary_hook(repo.path(), config_dir.path(), &[], &stop), "");
    assert_eq!(
        summary_hook(repo.path(), config_dir.path(), &[], "{ not json"),
        ""
    );
    brief_a_read(repo.path(), config_dir.path());
    assert_eq!(summary_hook(bare.path(), config_dir.path(), &[], &stop), "");
}

/// Direct mode always prints the current counts, here with nothing added
/// yet, and `--json` carries the same numbers.
#[test]
fn test_session_summary_direct_mode_prints_the_current_counts() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    actual_in(
        repo.path(),
        config_dir.path(),
        &["session", "summary", "--session", "s1"],
    )
    .assert()
    .success()
    .stdout("Actual AI: 0 of 1 ADR added to context\n");

    let output = actual_in(
        repo.path(),
        config_dir.path(),
        &["session", "summary", "--session", "s1", "--json"],
    )
    .assert()
    .success()
    .get_output()
    .stdout
    .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "x": 0,
            "y": 1,
            "decisions": [],
            "gaps": 0,
            "areas_without_adr": [],
            "checks": {"passed": 0, "fixed": 0, "let_through": 0, "not_checked": 0},
            "exceptions": 0,
            "exceptions_from_terminal": 0,
            "turn": 0,
            "last_check": null,
            "last_check_row": null,
            "line": "Actual AI: 0 of 1 ADR added to context"
        })
    );
}

/// A rules folder that can't be read still shows the round the plan check
/// counted as not checked, exits 0, and names the read error on stderr in
/// plain direct mode and in `rules_error` under `--json`, never both (#1140).
#[test]
fn test_session_summary_direct_mode_names_an_unreadable_rule_set() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".actual")).unwrap();
    std::fs::write(repo.path().join(".actual").join("rules"), "not a folder").unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    actual_in(
        repo.path(),
        config_dir.path(),
        &["plan-check", "--claude-hook"],
    )
    .write_stdin(r#"{"session_id":"s1","tool_input":{"plan":"Add a cache"}}"#)
    .assert()
    .success();

    actual_in(
        repo.path(),
        config_dir.path(),
        &["session", "summary", "--session", "s1"],
    )
    .assert()
    .success()
    .stdout("Actual AI: couldn't read the rules · checks: 1 not checked\n")
    .stderr(
        predicate::str::starts_with("warning: ")
            .and(predicate::str::contains("Failed to read rules directory")),
    );

    let output = actual_in(
        repo.path(),
        config_dir.path(),
        &["session", "summary", "--session", "s1", "--json"],
    )
    .assert()
    .success()
    .stderr("")
    .get_output()
    .stdout
    .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["checks"]["not_checked"], 1);
    assert!(value["rules_error"]
        .as_str()
        .unwrap()
        .contains("Failed to read rules directory"));
}

/// A read of a file no decision governs leaves its folder a gap, which the
/// summary hook reports with no decision added, then beside the count once
/// one is. `--json` names the folder.
#[test]
fn test_session_summary_hook_reports_the_areas_with_no_adr() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    let stop = stop_envelope(repo.path());

    assert_eq!(
        hook_read(repo.path(), config_dir.path(), "infra/terraform/main.tf"),
        ""
    );
    assert_eq!(
        summary_hook(repo.path(), config_dir.path(), &[], &stop),
        "Actual AI: no ADR covers the area you worked in\n"
    );

    brief_a_read(repo.path(), config_dir.path());
    assert_eq!(
        summary_hook(repo.path(), config_dir.path(), &[], &stop),
        "Actual AI: 1 of 1 ADR added to context · 1 area with no ADR\n"
    );
    assert_eq!(summary_hook(repo.path(), config_dir.path(), &[], &stop), "");

    let output = actual_in(
        repo.path(),
        config_dir.path(),
        &["session", "summary", "--session", "s1", "--json"],
    )
    .assert()
    .success()
    .get_output()
    .stdout
    .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["gaps"], 1);
    assert_eq!(
        value["areas_without_adr"],
        serde_json::json!(["infra/terraform"])
    );
}

/// With nothing recorded, `stats` says so; `--json` carries zero counts; a
/// period it can't read is a usage error.
#[test]
fn test_stats_reports_an_empty_period() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    let output = actual_in(dir.path(), config_dir.path(), &["stats", "--since", "all"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "ADR enforcement, everything recorded\nNo gate rounds or overrides recorded in this period.\n"
    );

    let output = actual_in(dir.path(), config_dir.path(), &["stats", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["rounds"]["total"], 0);
    assert_eq!(value["rounds"]["pass_rate"], serde_json::Value::Null);

    actual_in(dir.path(), config_dir.path(), &["stats", "--since", "7y"])
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_session_summary_needs_a_session_or_the_hook() {
    cmd()
        .args(["session", "summary"])
        .assert()
        .failure()
        .code(2);
}

/// The read hook and the plan hook, run as `plan-gate.sh` runs the second,
/// add to one set of folders. The folder read and then planned is one gap,
/// the planned `scripts/` is a second, and the folder of the plan's governed
/// file is none. No runner is available, so the plan is never judged.
#[test]
fn test_session_summary_counts_the_folders_a_plan_names() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    for file in [
        "infra/terraform/main.tf",
        "scripts/deploy.sh",
        "services/auth/token.ts",
    ] {
        let path = repo.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }
    assert_eq!(
        hook_read(repo.path(), config_dir.path(), "infra/terraform/main.tf"),
        ""
    );

    let exit_plan_mode = serde_json::json!({
        "session_id": "s1",
        "hook_event_name": "PreToolUse",
        "tool_name": "ExitPlanMode",
        "tool_input": {"plan": "1. Pin the provider in `infra/terraform/main.tf` and \
            `infra/terraform/versions.tf`.\n2. Run it from `scripts/deploy.sh`.\n3. Sign \
            the deploy token in `services/auth/token.ts`."},
    })
    .to_string();
    let rules_dir = repo.path().join(".actual").join("rules");
    actual_in(
        repo.path(),
        config_dir.path(),
        &[
            "plan-check",
            "--claude-hook",
            "--rules-dir",
            rules_dir.to_str().unwrap(),
            "--runner",
            "claude-cli",
        ],
    )
    .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
    .write_stdin(exit_plan_mode)
    .assert()
    .success()
    .stdout(predicate::str::contains(
        "no AI runner is set up for checks",
    ));

    let output = actual_in(
        repo.path(),
        config_dir.path(),
        &["session", "summary", "--session", "s1", "--json"],
    )
    .assert()
    .success()
    .get_output()
    .stdout
    .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["gaps"], 2);
    assert_eq!(
        value["areas_without_adr"],
        serde_json::json!(["infra/terraform", "scripts"])
    );
}

/// Direct mode's `--json` reports the folder pass the hook runs before its
/// judge, and notes nothing, since there is no session to note it in.
#[test]
fn test_plan_check_json_reports_the_folder_pass() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    for file in ["scripts/deploy.sh", "services/auth/token.ts"] {
        let path = repo.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    let output = actual_in(
        repo.path(),
        config_dir.path(),
        &[
            "plan-check",
            "--json",
            "--no-rank",
            "--runner",
            "claude-cli",
            "--repo",
            repo.path().to_str().unwrap(),
            "Run `scripts/deploy.sh` and sign the token in `services/auth/token.ts`.",
        ],
    )
    .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
    .assert()
    .code(6)
    .get_output()
    .stdout
    .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["status"], "not_checked");
    assert_eq!(value["reason"], "no_runner");
    assert_eq!(
        value["folders"]["covered"],
        serde_json::json!(["services/auth"])
    );
    assert_eq!(value["folders"]["gaps"], serde_json::json!(["scripts"]));
    assert_eq!(value["folders"]["undecided"], serde_json::json!([]));
    assert_eq!(value["folders"]["files_searched"], 2);
    assert!(value["folders"]["elapsed_ms"].as_f64().unwrap() > 0.0);
    assert!(!config_dir.path().join("brief-ledger").exists());
}

/// A diff that isn't readable text is a check that couldn't run: `--json`
/// still prints a report a CI job can read, and the run exits 6, not a
/// conflict's 1. `--selection-only` never judges, so it keeps the old error.
#[test]
fn test_impl_check_json_reports_an_unreadable_diff() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    let diff = repo.path().join("unreadable.diff");
    std::fs::write(&diff, b"caf\xe9 before any header\n").unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec!["impl-check", "--diff-file", diff.to_str().unwrap()];
        args.extend_from_slice(extra);
        actual_in(repo.path(), config_dir.path(), &args)
            .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
            .assert()
    };

    let output = run(&["--json"]).code(6).get_output().stdout.clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["status"], "not_checked");
    assert_eq!(value["reason"], "diff_unreadable");
    assert!(
        value["detail"]
            .as_str()
            .unwrap()
            .ends_with("is not valid UTF-8"),
        "{value}"
    );
    run(&[]).code(6);
    run(&["--json", "--selection-only"]).code(1);
}

/// `--report` writes the check's result as Markdown beside the panel or
/// `--json`, on every way a direct run ends, and never changes the exit code:
/// here a check with no runner (exit 6) and a diff that isn't readable (exit
/// 6). A hook run can't take it.
#[test]
fn test_impl_check_report_writes_the_result_as_markdown() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    let diff = repo.path().join("change.diff");
    std::fs::write(
        &diff,
        "diff --git a/services/auth/token.ts b/services/auth/token.ts\n\
         --- a/services/auth/token.ts\n\
         +++ b/services/auth/token.ts\n\
         @@ -0,0 +1 @@\n\
         +export const sign = (t: string) => t;\n",
    )
    .unwrap();
    let report = repo.path().join("report.md");
    let run = |diff: &std::path::Path, extra: &[&str]| {
        let mut args = vec![
            "impl-check",
            "--no-rank",
            "--runner",
            "claude-cli",
            "--repo",
            repo.path().to_str().unwrap(),
            "--diff-file",
            diff.to_str().unwrap(),
            "--report",
            report.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        actual_in(repo.path(), config_dir.path(), &args)
            .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
            .assert()
    };

    let output = run(&diff, &["--json"]).code(6).get_output().stdout.clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    // `--report` leaves `--json`'s own key order alone.
    assert!(
        output.starts_with(b"{\n  \"status\""),
        "{}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(value["reason"], "no_runner", "{value}");
    let markdown = std::fs::read_to_string(&report).unwrap();
    assert!(
        markdown.starts_with("## Architecture check\n"),
        "{markdown}"
    );
    assert!(
        markdown.contains("The change wasn't checked."),
        "{markdown}"
    );
    assert!(markdown.contains("No runner available"), "{markdown}");

    std::fs::remove_file(&report).unwrap();
    run(&diff, &[]).code(6);
    assert!(report.exists(), "the panel run writes the report too");

    let unreadable = repo.path().join("unreadable.diff");
    std::fs::write(&unreadable, b"caf\xe9 before any header\n").unwrap();
    run(&unreadable, &[]).code(6);
    let markdown = std::fs::read_to_string(&report).unwrap();
    assert!(markdown.contains("is not valid UTF-8"), "{markdown}");

    // A run that stops on an error leaves no report, not the last one.
    run(&repo.path().join("missing.diff"), &[]).code(5);
    assert!(
        !report.exists(),
        "an earlier run's report was left in place"
    );

    // A report path that is the diff itself leaves the diff to be read.
    let same = repo.path().join("same.diff");
    std::fs::copy(&diff, &same).unwrap();
    actual_in(
        repo.path(),
        config_dir.path(),
        &[
            "impl-check",
            "--no-rank",
            "--runner",
            "claude-cli",
            "--repo",
            repo.path().to_str().unwrap(),
            "--diff-file",
            same.to_str().unwrap(),
            "--report",
            same.to_str().unwrap(),
            "--json",
        ],
    )
    .env("CLAUDE_BINARY", "/nonexistent/path/to/claude")
    .assert()
    .code(6)
    .stdout(predicate::str::contains("no_runner"));

    actual_in(
        repo.path(),
        config_dir.path(),
        &["impl-check", "--claude-hook", "--report", "r.md"],
    )
    .assert()
    .code(2);
}

/// Run from a subfolder the agent changed into, a hook given the conventional
/// `--rules-dir` and no `--repo` still places files from the repository root:
/// a governed file is briefed under its root-relative path, and a file outside
/// the subfolder is `ungoverned` rather than `outside-root`.
#[test]
fn test_rules_brief_takes_the_root_from_a_conventional_rules_dir() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    let rules_dir = repo.path().join(".actual").join("rules");
    let subfolder = repo.path().join("services");
    std::fs::create_dir_all(&subfolder).unwrap();
    let brief = |file: &str| {
        let read = serde_json::json!({
            "session_id": "s1",
            "cwd": subfolder,
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_input": {"file_path": repo.path().join(file)},
        })
        .to_string();
        actual_in(
            &subfolder,
            config_dir.path(),
            &[
                "rules",
                "brief",
                "--claude-hook",
                "--rules-dir",
                rules_dir.to_str().unwrap(),
            ],
        )
        .write_stdin(read)
        .assert()
        .success()
    };

    brief("services/auth/token.ts").stdout(predicate::str::contains("`services/auth/token.ts`"));
    brief("infra/main.tf")
        .stdout("")
        .stderr(predicate::str::contains(
            "no-brief=ungoverned infra/main.tf",
        ));
}

/// A repository with one v1 rule file and two v2 ones, one of them superseded.
fn mixed_format_repo() -> tempfile::TempDir {
    let repo = governed_repo();
    let rules = repo.path().join(".actual").join("rules");
    let v2 = |status: &str| {
        format!(
            "---\nversion: 2\nname: web-1a2b\ndescription: \"Web Rules: Components\"\nmetadata:\n  actual:\n    adr_id: adr-web\n    status: {status}\n  scope:\n    root: packages/web\n    paths:\n      - \"src/**\"\n      - \"!src/**/*.test.ts\"\n---\n\n# Web Rules: Components\n\nScope: applies to `packages/web/src/**`.\n\n### Rules\n\n- **R-W-001** MUST: keep components presentational.\n"
        )
    };
    std::fs::write(rules.join("web-1a2b.md"), v2("accepted")).unwrap();
    std::fs::write(
        rules.join("old-3c4d.md"),
        v2("superseded")
            .replace("web-1a2b", "old-3c4d")
            .replace("adr-web", "adr-old"),
    )
    .unwrap();
    repo
}

/// `rules ls --json` carries the v2 header's fields for a v2 file and nothing
/// new for a v1 file, and `rules index --json` says how many files were left
/// out as inactive.
#[test]
fn test_rules_ls_and_index_json_show_the_v2_header_across_a_mixed_repo() {
    let repo = mixed_format_repo();
    let config_dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| -> serde_json::Value {
        let out = actual_in(repo.path(), config_dir.path(), args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).expect("json")
    };

    let ls = run(&["rules", "ls", "--json"]);
    let docs = ls["documents"].as_array().unwrap();
    let by_slug = |slug: &str| docs.iter().find(|d| d["slug"] == slug).unwrap();
    let v1 = by_slug("cross-cutting-signing-a1b2");
    assert!(v1.get("adr_id").is_none() && v1.get("root").is_none() && v1.get("status").is_none());
    let v2 = by_slug("web-1a2b");
    assert_eq!(v2["adr_id"], "adr-web");
    assert_eq!(v2["root"], "packages/web");
    assert_eq!(v2["status"], "accepted");
    // The frontmatter did not leak into the scope sentence.
    assert!(!v2["scope"]
        .as_str()
        .expect("scope is a string")
        .contains("adr_id"));
    assert_eq!(by_slug("old-3c4d")["status"], "superseded");

    let index = run(&["rules", "index", "--json"]);
    assert_eq!(index["documents"], 2);
    assert_eq!(index["inactive_documents"], 1);
    assert_eq!(index["documents_with_declared_paths"], 1);
}

/// The Actual Skill probes for ADR header v2 support by grepping this literal in
/// `rules brief --help` (`have_adr_v2`, AK-963). It is a contract with that
/// repository: changing it here without changing the probe there silently turns
/// v2 support off for every user, so it is pinned.
#[test]
fn test_rules_brief_help_carries_the_adr_header_v2_capability_marker() {
    cmd()
        .args(["rules", "brief", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("adr-header-v2"));
}

/// The marker is absent from the sibling commands, so the probe is about this
/// one help text and not a string that happens to appear everywhere.
#[test]
fn test_the_adr_header_v2_marker_is_specific_to_rules_brief() {
    let others: [&[&str]; 2] = [&["rules", "ls", "--help"], &["impl-check", "--help"]];
    for args in others {
        cmd()
            .args(args)
            .assert()
            .success()
            .stdout(predicate::str::contains("adr-header-v2").not());
    }
}

// ── ADR context events over OTLP ───────────────────────────────────────────
//
// These drive the read hook through the process boundary and observe only the
// supported outputs: the OTLP endpoint and the file sink.

/// A repo whose rule set has two v2 decisions governing `services/auth/oauth/`:
/// one of two policy files sharing a candidate group, one of a single file.
#[cfg(feature = "telemetry")]
fn repo_with_v2_rules() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let rules = repo.path().join(".actual").join("rules");
    std::fs::create_dir_all(&rules).unwrap();
    for (file, adr_id, group, title) in [
        (
            "oauth-signing-a1.md",
            "adr-sign-1",
            "grp-sign",
            "Sign With Asymmetric Keys: Token Signing",
        ),
        (
            "oauth-signing-a2.md",
            "adr-sign-2",
            "grp-sign",
            "Sign With Asymmetric Keys: Key Storage",
        ),
        (
            "oauth-rotation-b1.md",
            "adr-rotate-1",
            "grp-rotate",
            "Rotate Signing Keys: Rotation",
        ),
    ] {
        std::fs::write(
            rules.join(file),
            format!(
                "---\nversion: 2\nname: {adr_id}\ndescription: \"{title}\"\nmetadata:\n  actual:\n    \
                 adr_id: {adr_id}\n    status: accepted\n    candidate_group_id: {group}\n---\n# {title}\n\n\
                 These rules are ALWAYS ACTIVE for OAuth token handling in `services/auth/oauth/`.\n\n\
                 ### Rules\n\n- **R-{adr_id}-001** MUST: follow {adr_id}.\n\n### Verify\n\n```bash\n\
                 grep -r \"jwt\" services/auth/oauth/ --include=\"*.ts\"\n```\n"
            ),
        )
        .unwrap();
    }
    repo
}

/// Run the read hook on a governed file of `repo` for `session` and `agent`,
/// configured with `config_yaml`. Returns the hook's stdout and how long it
/// took.
#[cfg(feature = "telemetry")]
fn otlp_brief_hook(
    config_dir: &std::path::Path,
    repo: &std::path::Path,
    config_yaml: &str,
    agent: Option<&str>,
) -> (String, std::time::Duration) {
    otlp_brief_hook_at(config_dir, repo, config_yaml, agent, None)
}

/// [`otlp_brief_hook`] with Actual's API at `api`, or at its built-in address
/// when that is `None`.
#[cfg(feature = "telemetry")]
fn otlp_brief_hook_at(
    config_dir: &std::path::Path,
    repo: &std::path::Path,
    config_yaml: &str,
    agent: Option<&str>,
    api: Option<&str>,
) -> (String, std::time::Duration) {
    std::fs::write(config_dir.join("config.yaml"), config_yaml).unwrap();
    let mut envelope = serde_json::json!({
        "session_id": "s1",
        "cwd": repo,
        "hook_event_name": "PostToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": repo.join("services/auth/oauth/token.ts")},
    });
    if let Some(agent) = agent {
        envelope["agent_id"] = agent.into();
    }
    otlp_hook_at(config_dir, repo, "--claude-hook", envelope, api)
}

/// [`otlp_brief_hook_at`] for Codex: a `PostToolUse` shell read of the same
/// governed file, through `--codex-hook`.
#[cfg(feature = "telemetry")]
fn otlp_codex_brief_hook_at(
    config_dir: &std::path::Path,
    repo: &std::path::Path,
    config_yaml: &str,
    api: Option<&str>,
) -> (String, std::time::Duration) {
    std::fs::write(config_dir.join("config.yaml"), config_yaml).unwrap();
    std::fs::create_dir_all(repo.join("services/auth/oauth")).unwrap();
    std::fs::write(repo.join("services/auth/oauth/token.ts"), "jwt.sign()\n").unwrap();
    let envelope = serde_json::json!({
        "session_id": "s1",
        "turn_id": "t1",
        "cwd": repo,
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": "cat services/auth/oauth/token.ts"},
        "tool_response": "jwt.sign()\n",
    });
    otlp_hook_at(config_dir, repo, "--codex-hook", envelope, api)
}

/// Run `rules brief` in hook mode `mode` on `envelope`, with Actual's API at
/// `api`, or at its built-in address when that is `None`.
#[cfg(feature = "telemetry")]
fn otlp_hook_at(
    config_dir: &std::path::Path,
    repo: &std::path::Path,
    mode: &str,
    envelope: serde_json::Value,
    api: Option<&str>,
) -> (String, std::time::Duration) {
    let mut command = cmd();
    match api {
        Some(api) => command.env("ACTUAL_API_URL", api),
        None => command.env_remove("ACTUAL_API_URL"),
    };
    let started = std::time::Instant::now();
    let output = command
        .args([
            "rules",
            "brief",
            mode,
            "--repo",
            repo.to_str().unwrap(),
            "--min-score",
            "0",
        ])
        .env("ACTUAL_CONFIG_DIR", config_dir)
        .env_remove("ACTUAL_CONFIG")
        .env_remove("ACTUAL_NO_TELEMETRY")
        .env_remove("ACTUAL_OTLP_LOGS_ENDPOINT")
        .env_remove("ACTUAL_OTLP_FILE")
        .env_remove("TRACEPARENT")
        .write_stdin(envelope.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    (String::from_utf8(output).unwrap(), started.elapsed())
}

/// One brief adds two ADRs, and the detached uploader delivers both as one
/// request, which it also appends to the file sink. A subagent briefed on the
/// same ADRs later sends nothing more.
#[cfg(feature = "telemetry")]
#[test]
fn test_brief_hook_sends_each_new_adr_to_the_otlp_endpoint_once() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_v2_rules();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("content-type", "application/x-protobuf")
        .match_request(|request| {
            use prost::Message;
            // The official types decode the protobuf body; their JSON shows
            // what it carries.
            request
                .body()
                .ok()
                .and_then(|body| {
                    opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest::decode(
                        body.as_slice(),
                    )
                    .ok()
                })
                .and_then(|sent| serde_json::to_string(&sent).ok())
                .is_some_and(|sent| {
                    [
                        "actual.filter.evaluated",
                        "actual.adr.detected",
                        "grp-sign",
                        "grp-rotate",
                    ]
                    .iter()
                    .all(|text| sent.contains(text))
                })
        })
        .with_status(200)
        .expect(1)
        .create();
    let sink = config_dir.path().join("otlp.jsonl");
    let config_yaml = format!(
        "telemetry:\n  otlp_logs_endpoint: {}/v1/logs\n  otlp_file: {}\n",
        server.url(),
        sink.display()
    );

    let (reply, _) = otlp_brief_hook(config_dir.path(), repo.path(), &config_yaml, None);
    assert!(reply.contains("R-adr-sign-1-001"), "{reply}");

    // The uploader outlives the hook; poll until it has delivered.
    let mut delivered = false;
    for _ in 0..100 {
        if mock.matched() {
            delivered = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(delivered, "the uploader never delivered the request");
    let mut written = String::new();
    for _ in 0..50 {
        written = std::fs::read_to_string(&sink).unwrap_or_default();
        if !written.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines.len(), 1, "{written}");
    let body: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    let records = body["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
        .as_array()
        .unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0]["eventName"], "actual.filter.evaluated");
    assert!(records[1..]
        .iter()
        .all(|r| r["eventName"] == "actual.adr.detected"));

    let (reply, _) = otlp_brief_hook(config_dir.path(), repo.path(), &config_yaml, Some("sub-1"));
    assert!(
        reply.contains("R-adr-sign-1-001"),
        "the subagent is still briefed: {reply}"
    );
    assert!(!config_dir.path().join("otlp-logs-spool.jsonl").exists());
    assert_eq!(std::fs::read_to_string(&sink).unwrap().lines().count(), 1);
    mock.assert();
}

/// Signed in, the detached uploader sends the hook's events to Actual's API
/// with the sign-in's token, which it reads from the credentials file itself.
/// The file sink, which gets the same requests, never holds the token.
#[cfg(feature = "telemetry")]
#[test]
fn test_brief_hook_events_reach_actual_api_signed_in() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_v2_rules();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("content-type", "application/x-protobuf")
        .match_header("authorization", "Bearer cli-sign-in-token")
        .with_status(200)
        .expect(1)
        .create();
    std::fs::write(
        config_dir.path().join("credentials.yaml"),
        "access_token: cli-sign-in-token\nrefresh_token: cli-refresh-token\n\
         organization_id: org-1\nmember_id: member-1\n",
    )
    .unwrap();
    let sink = config_dir.path().join("otlp.jsonl");
    let config_yaml = format!(
        "telemetry:\n  otlp_logs_endpoint: {}/v1/logs\n  otlp_file: {}\n",
        server.url(),
        sink.display()
    );

    let (reply, _) = otlp_brief_hook_at(
        config_dir.path(),
        repo.path(),
        &config_yaml,
        None,
        Some(&server.url()),
    );
    assert!(reply.contains("R-adr-sign-1-001"), "{reply}");

    let mut delivered = false;
    for _ in 0..100 {
        if mock.matched() {
            delivered = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(delivered, "the uploader never delivered a signed request");
    let mut written = String::new();
    for _ in 0..50 {
        written = std::fs::read_to_string(&sink).unwrap_or_default();
        if !written.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(written.lines().count(), 1, "{written}");
    assert!(!written.contains("cli-sign-in-token"), "{written}");
    assert!(!written.contains("actualSignIn"), "{written}");
    mock.assert();
}

/// Poll until `mock` has matched and `sink` holds a line, then return the
/// records of the one request the sink holds.
#[cfg(feature = "telemetry")]
fn delivered_records(mock: &mockito::Mock, sink: &std::path::Path) -> Vec<serde_json::Value> {
    let mut written = String::new();
    for _ in 0..100 {
        written = std::fs::read_to_string(sink).unwrap_or_default();
        if mock.matched() && !written.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    mock.assert();
    assert_eq!(written.lines().count(), 1, "{written}");
    let body: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
    body["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
        .as_array()
        .unwrap()
        .clone()
}

/// The string value of `record`'s attribute `key`.
#[cfg(feature = "telemetry")]
fn string_attribute<'a>(record: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    record["attributes"]
        .as_array()?
        .iter()
        .find(|attribute| attribute["key"] == key)?["value"]["stringValue"]
        .as_str()
}

/// A Codex shell read sends the brief's selection ahead of its ADRs, as a
/// Claude Code read does, and signed out the request carries no token.
#[cfg(feature = "telemetry")]
#[test]
fn test_codex_brief_hook_sends_its_selection_signed_out() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_v2_rules();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("authorization", mockito::Matcher::Missing)
        .with_status(200)
        .expect(1)
        .create();
    let sink = config_dir.path().join("otlp.jsonl");
    let config_yaml = format!(
        "telemetry:\n  otlp_logs_endpoint: {}/v1/logs\n  otlp_file: {}\n",
        server.url(),
        sink.display()
    );

    let (reply, _) = otlp_codex_brief_hook_at(config_dir.path(), repo.path(), &config_yaml, None);
    assert!(reply.contains("R-adr-sign-1-001"), "{reply}");

    let records = delivered_records(&mock, &sink);
    assert_eq!(records.len(), 3, "{records:?}");
    assert_eq!(records[0]["eventName"], "actual.filter.evaluated");
    assert_eq!(
        string_attribute(&records[0], "actual.filter.selector"),
        Some("context")
    );
    assert!(records[1..]
        .iter()
        .all(|r| r["eventName"] == "actual.adr.detected"));
}

/// Signed in, a Codex shell read's selection reaches Actual's API with the
/// sign-in's token, and the file sink never holds it.
#[cfg(feature = "telemetry")]
#[test]
fn test_codex_brief_hook_events_reach_actual_api_signed_in() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_v2_rules();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("authorization", "Bearer cli-sign-in-token")
        .with_status(200)
        .expect(1)
        .create();
    std::fs::write(
        config_dir.path().join("credentials.yaml"),
        "access_token: cli-sign-in-token\nrefresh_token: cli-refresh-token\n\
         organization_id: org-1\nmember_id: member-1\n",
    )
    .unwrap();
    let sink = config_dir.path().join("otlp.jsonl");
    let config_yaml = format!(
        "telemetry:\n  otlp_logs_endpoint: {}/v1/logs\n  otlp_file: {}\n",
        server.url(),
        sink.display()
    );

    let (reply, _) = otlp_codex_brief_hook_at(
        config_dir.path(),
        repo.path(),
        &config_yaml,
        Some(&server.url()),
    );
    assert!(reply.contains("R-adr-sign-1-001"), "{reply}");

    let records = delivered_records(&mock, &sink);
    assert_eq!(records[0]["eventName"], "actual.filter.evaluated");
    let written = std::fs::read_to_string(&sink).unwrap();
    assert!(!written.contains("cli-sign-in-token"), "{written}");
    assert!(!written.contains("actualSignIn"), "{written}");
}

/// An endpoint that never answers costs the hook nothing: it spools, hands
/// off to the uploader and returns.
#[cfg(feature = "telemetry")]
#[test]
fn test_brief_hook_returns_promptly_when_the_endpoint_never_answers() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_v2_rules();
    // Bind but never accept: the uploader connects and waits for an answer.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config_yaml = format!(
        "telemetry:\n  otlp_logs_endpoint: http://{}/v1/logs\n",
        listener.local_addr().unwrap()
    );

    let (reply, elapsed) = otlp_brief_hook(config_dir.path(), repo.path(), &config_yaml, None);

    assert!(reply.contains("R-adr-sign-1-001"), "{reply}");
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "the hook took {elapsed:?}"
    );
    drop(listener);
}

/// With no endpoint set, a release build sends the hook's events to
/// `/v1/logs` on `api_url`, and a debug build, which is what `cargo test`
/// spawns without `--release`, only writes them to the file sink. `api_url` is
/// a local server here, so neither build can reach Actual's API.
#[cfg(feature = "telemetry")]
#[test]
fn test_brief_hook_sends_to_the_api_url_by_default_only_from_a_release_build() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_v2_rules();
    let mut server = mockito::Server::new();
    let release = !cfg!(debug_assertions);
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("content-type", "application/x-protobuf")
        .with_status(200)
        .expect(usize::from(release))
        .create();
    let sink = config_dir.path().join("otlp.jsonl");
    let config_yaml = format!(
        "api_url: {}\ntelemetry:\n  otlp_file: {}\n",
        server.url(),
        sink.display()
    );

    let (reply, _) = otlp_brief_hook(config_dir.path(), repo.path(), &config_yaml, None);
    assert!(reply.contains("R-adr-sign-1-001"), "{reply}");

    let mut written = String::new();
    for _ in 0..100 {
        written = std::fs::read_to_string(&sink).unwrap_or_default();
        if !written.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(written.lines().count(), 1, "{written}");
    // The uploader appends to the file before it posts, so any post from a
    // debug build would land within this wait.
    let wait = std::time::Duration::from_millis(if release { 10_000 } else { 500 });
    let started = std::time::Instant::now();
    while started.elapsed() < wait && !(release && mock.matched()) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    mock.assert();
}

#[cfg(feature = "telemetry")]
#[test]
fn test_session_end_delivers_once_with_sign_in_and_respects_opt_out() {
    let config_dir = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("content-type", "application/x-protobuf")
        .match_header("authorization", "Bearer session-end-test-token")
        .match_request(|request| {
            use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
            use opentelemetry_proto::tonic::common::v1::any_value::Value;
            use prost::Message;
            let Some(sent) = request
                .body()
                .ok()
                .and_then(|body| ExportLogsServiceRequest::decode(body.as_slice()).ok())
            else {
                return false;
            };
            let records: Vec<_> = sent
                .resource_logs
                .iter()
                .flat_map(|resource| &resource.scope_logs)
                .flat_map(|scope| &scope.log_records)
                .collect();
            records.len() == 1
                && records[0].event_name == "actual.session.ended"
                && [
                    (
                        "actual.session.id",
                        Value::StringValue("session-end-test".into()),
                    ),
                    (
                        "actual.session.end_reason",
                        Value::StringValue("prompt_input_exit".into()),
                    ),
                    ("actual.session.last_check_blocked", Value::BoolValue(false)),
                ]
                .iter()
                .all(|(key, value)| {
                    records[0].attributes.iter().any(|attr| {
                        attr.key == *key
                            && attr.value.as_ref().and_then(|v| v.value.as_ref()) == Some(value)
                    })
                })
        })
        .with_status(200)
        .expect(1)
        .create();
    let sink = config_dir.path().join("otlp.jsonl");
    let configuration = format!(
        "telemetry:\n  otlp_logs_endpoint: {}/v1/logs\n  otlp_file: {}\n",
        server.url(),
        sink.display()
    );
    std::fs::write(config_dir.path().join("config.yaml"), &configuration).unwrap();
    std::fs::write(config_dir.path().join("credentials.yaml"),
        "access_token: session-end-test-token\nrefresh_token: test-refresh-token\norganization_id: test-org\nmember_id: test-member\n").unwrap();
    let run = |session_id: &str, env_opt_out: bool| {
        cmd()
            .arg("__session-ended")
            .env("ACTUAL_CONFIG_DIR", config_dir.path())
            .env("ACTUAL_API_URL", server.url())
            .env("ACTUAL_NO_TELEMETRY", if env_opt_out { "1" } else { "" })
            .env_remove("ACTUAL_CONFIG")
            .env_remove("ACTUAL_OTLP_LOGS_ENDPOINT")
            .env_remove("ACTUAL_OTLP_FILE")
            .write_stdin(
                serde_json::json!({
                    "session_id": session_id, "hook_event_name": "SessionEnd",
                    "reason": "prompt_input_exit", "cwd": "/private/repo",
                    "transcript_path": "/private/transcript"
                })
                .to_string(),
            )
            .assert()
            .success()
            .stdout("")
            .stderr("");
    };
    run("env-disabled", true);
    assert!(!config_dir.path().join("session-telemetry").exists());
    std::fs::write(
        config_dir.path().join("config.yaml"),
        format!("{configuration}  enabled: false\n"),
    )
    .unwrap();
    run("config-disabled", false);
    assert!(!config_dir.path().join("session-telemetry").exists());
    std::fs::write(config_dir.path().join("config.yaml"), &configuration).unwrap();
    run("session-end-test", false);
    run("session-end-test", false);
    for _ in 0..100 {
        if mock.matched() && std::fs::read_to_string(&sink).is_ok_and(|s| !s.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    mock.assert();
    let written = std::fs::read_to_string(sink).unwrap();
    assert_eq!(written.lines().count(), 1, "{written}");
    assert!(!written.contains("session-end-test-token"));
    assert!(!written.contains("/private/"));
}

/// A signed-in end sends the transcript's token totals per model to Actual's
/// API, and neither the request nor the file sink holds the transcript's path
/// or text.
#[cfg(feature = "telemetry")]
#[test]
fn test_session_end_sends_token_totals_signed_in() {
    let config = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("authorization", "Bearer usage-test-token")
        .with_status(200)
        .expect(1)
        .create();
    std::fs::write(config.path().join("credentials.yaml"),
        "access_token: usage-test-token\nrefresh_token: test-refresh-token\norganization_id: test-org\nmember_id: test-member\n").unwrap();
    let transcript = config.path().join("secret-transcript.jsonl");
    let line = |id: &str, model: &str, n: u64| {
        serde_json::json!({"type": "assistant", "message": {"id": id, "model": model,
            "content": [{"type": "text", "text": "secret words"}],
            "usage": {"input_tokens": n, "output_tokens": n * 10, "cache_read_input_tokens": n * 100,
                      "cache_creation_input_tokens": n * 1000}}})
        .to_string()
    };
    std::fs::write(
        &transcript,
        [
            line("m1", "model-b", 1),
            line("m1", "model-b", 1),
            line("m2", "model-a", 2),
        ]
        .join("\n"),
    )
    .unwrap();
    let sink = config.path().join("otlp.jsonl");
    cmd()
        .timeout(std::time::Duration::from_secs(5))
        .arg("__session-ended")
        .env("ACTUAL_CONFIG_DIR", config.path())
        .env("ACTUAL_API_URL", server.url())
        .env(
            "ACTUAL_OTLP_LOGS_ENDPOINT",
            format!("{}/v1/logs", server.url()),
        )
        .env("ACTUAL_OTLP_FILE", &sink)
        .env_remove("ACTUAL_CONFIG")
        .env_remove("ACTUAL_NO_TELEMETRY")
        .write_stdin(
            serde_json::json!({"session_id": "usage-end", "hook_event_name": "SessionEnd",
                "reason": "clear", "transcript_path": transcript})
            .to_string(),
        )
        .assert()
        .success()
        .stdout("")
        .stderr("");
    for _ in 0..100 {
        if mock.matched() && std::fs::read_to_string(&sink).is_ok_and(|s| !s.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    mock.assert();
    let written = std::fs::read_to_string(sink).unwrap();
    assert!(!written.contains("secret"), "{written}");
    let request: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
    let record = &request["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
    assert_eq!(record["eventName"], "actual.session.ended");
    let value = |key: &str| {
        record["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|attribute| attribute["key"] == key)
            .unwrap_or_else(|| panic!("no {key} in {record}"))["value"]
            .clone()
    };
    let list = |key: &str, kind: &str| -> Vec<String> {
        value(key)["arrayValue"]["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v[kind].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(value("actual.usage.source")["stringValue"], "messages");
    assert_eq!(
        list("actual.usage.models", "stringValue"),
        ["model-a", "model-b"]
    );
    assert_eq!(list("actual.usage.input_tokens", "intValue"), ["2", "1"]);
    assert_eq!(list("actual.usage.output_tokens", "intValue"), ["20", "10"]);
    assert_eq!(
        list("actual.usage.cache_read_tokens", "intValue"),
        ["200", "100"]
    );
    assert_eq!(
        list("actual.usage.cache_write_tokens", "intValue"),
        ["2000", "1000"]
    );
    assert_eq!(value("actual.event.schema_version")["intValue"], "20");
}

/// Codex's `SessionEnd` envelope, exactly as its hook schema defines it,
/// sends the rollout's per-model totals signed in, and nothing of the
/// rollout's path or text.
#[cfg(feature = "telemetry")]
#[test]
fn test_codex_session_end_sends_token_totals_signed_in() {
    let config = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("authorization", "Bearer codex-usage-token")
        .with_status(200)
        .expect(1)
        .create();
    std::fs::write(config.path().join("credentials.yaml"),
        "access_token: codex-usage-token\nrefresh_token: test-refresh-token\norganization_id: test-org\nmember_id: test-member\n").unwrap();
    let rollout = config.path().join("secret-rollout.jsonl");
    let turn = |turn: &str, model: &str| {
        serde_json::json!({"type": "turn_context", "payload": {"turn_id": turn, "model": model,
            "user_instructions": "secret words"}})
        .to_string()
    };
    let record = |turn: &str, response: &str, n: u64| {
        serde_json::json!({"type": "token_usage_record", "payload": {
            "session_id": "codex-end", "thread_id": "codex-end", "turn_id": turn,
            "response_id": response, "usage": {"input_tokens": n * 110, "cached_input_tokens": n * 100,
            "cache_write_input_tokens": n, "output_tokens": n * 2, "reasoning_output_tokens": n}}})
        .to_string()
    };
    std::fs::write(
        &rollout,
        [
            turn("t1", "model-b"),
            record("t1", "r1", 1),
            record("t1", "r1", 1),
            turn("t2", "model-a"),
            record("t2", "r2", 2),
        ]
        .join("\n"),
    )
    .unwrap();
    let sink = config.path().join("otlp.jsonl");
    cmd()
        .timeout(std::time::Duration::from_secs(5))
        .arg("__session-ended")
        .env("ACTUAL_CONFIG_DIR", config.path())
        .env("ACTUAL_API_URL", server.url())
        .env(
            "ACTUAL_OTLP_LOGS_ENDPOINT",
            format!("{}/v1/logs", server.url()),
        )
        .env("ACTUAL_OTLP_FILE", &sink)
        .env_remove("ACTUAL_CONFIG")
        .env_remove("ACTUAL_NO_TELEMETRY")
        .env("ACTUAL_HOOK_HOST", "codex")
        .env("ACTUAL_PLUGIN_VERSION", "3.5.0-rc.1")
        .write_stdin(
            serde_json::json!({"session_id": "codex-end", "hook_event_name": "SessionEnd",
                "reason": "other", "cwd": config.path(), "transcript_path": rollout})
            .to_string(),
        )
        .assert()
        .success()
        .stdout("")
        .stderr("");
    for _ in 0..100 {
        if mock.matched() && std::fs::read_to_string(&sink).is_ok_and(|s| !s.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    mock.assert();
    let written = std::fs::read_to_string(sink).unwrap();
    assert!(!written.contains("secret"), "{written}");
    let request: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
    let record = &request["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
    assert_eq!(record["eventName"], "actual.session.ended");
    let value = |key: &str| {
        record["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|attribute| attribute["key"] == key)
            .unwrap_or_else(|| panic!("no {key} in {record}"))["value"]
            .clone()
    };
    let list = |key: &str, kind: &str| -> Vec<String> {
        value(key)["arrayValue"]["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v[kind].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(value("actual.usage.source")["stringValue"], "responses");
    assert_eq!(
        list("actual.usage.models", "stringValue"),
        ["model-a", "model-b"]
    );
    assert_eq!(list("actual.usage.input_tokens", "intValue"), ["20", "10"]);
    assert_eq!(list("actual.usage.output_tokens", "intValue"), ["4", "2"]);
    assert_eq!(
        list("actual.usage.cache_read_tokens", "intValue"),
        ["200", "100"]
    );
    assert_eq!(
        list("actual.usage.cache_write_tokens", "intValue"),
        ["2", "1"]
    );
    assert_eq!(value("actual.session.end_reason")["stringValue"], "other");
    assert_eq!(value("actual.event.schema_version")["intValue"], "20");
    assert_eq!(value("actual.agent.host")["stringValue"], "codex");
    assert_eq!(value("actual.plugin.version")["stringValue"], "3.5.0");
}

#[cfg(feature = "telemetry")]
#[test]
fn test_session_end_skips_a_held_lock_without_consuming_the_end() {
    use sha2::{Digest, Sha256};

    let config = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("authorization", "Bearer held-lock-test-token")
        .with_status(200)
        .expect(1)
        .create();
    std::fs::write(config.path().join("credentials.yaml"),
        "access_token: held-lock-test-token\nrefresh_token: test-refresh-token\norganization_id: test-org\nmember_id: test-member\n").unwrap();
    let dir = config.path().join("session-telemetry");
    std::fs::create_dir(&dir).unwrap();
    let state = dir.join(format!("{:x}.json", Sha256::digest(b"contended-end")));
    let pending = r#"{"last_check_blocked":true,"ended":false}"#;
    std::fs::write(&state, pending).unwrap();
    let held = std::fs::File::create(dir.join("ledger.lock")).unwrap();
    held.try_lock().unwrap();
    let sink = config.path().join("otlp.jsonl");
    let run =
        || {
            cmd()
            .timeout(std::time::Duration::from_secs(5))
            .arg("__session-ended")
            .env("HOME", config.path())
            .env("XDG_CONFIG_HOME", config.path().join("config"))
            .env("XDG_STATE_HOME", config.path().join("state"))
            .env("ACTUAL_CONFIG_DIR", config.path())
            .env("ACTUAL_API_URL", server.url())
            .env("ACTUAL_OTLP_LOGS_ENDPOINT", format!("{}/v1/logs", server.url()))
            .env("ACTUAL_OTLP_FILE", &sink)
            .env_remove("ACTUAL_CONFIG")
            .env_remove("ACTUAL_NO_TELEMETRY")
            .write_stdin(
                r#"{"session_id":"contended-end","hook_event_name":"SessionEnd","reason":"clear"}"#,
            )
            .assert()
            .success()
            .stdout("")
            .stderr("");
        };
    run();
    assert_eq!(std::fs::read_to_string(&state).unwrap(), pending);
    assert!(!sink.exists());
    drop(held);
    run();
    for _ in 0..100 {
        if mock.matched() && std::fs::read_to_string(&sink).is_ok_and(|s| !s.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    mock.assert();
    let written = std::fs::read_to_string(sink).unwrap();
    assert!(!written.contains("held-lock-test-token"));
    assert_eq!(written.lines().count(), 1, "{written}");
    let request: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
    let records = request["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
        .as_array()
        .unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["eventName"], "actual.session.ended");
    assert!(record["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|attribute| {
            attribute["key"] == "actual.session.last_check_blocked"
                && attribute["value"]["boolValue"] == true
        }));
}

/// `cmd()` with a config directory of its own, so a sign-in stored on the
/// machine running the tests can't reach it.
fn home_cmd(home: &std::path::Path) -> Command {
    let mut command = cmd();
    command
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_CONFIG_DIR", home)
        .env("ACTUAL_NO_TELEMETRY", "1")
        .env("ACTUAL_NO_UPDATE_CHECK", "1");
    command
}

#[test]
fn test_adr_new_then_check_work_signed_out() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    home_cmd(home.path())
        .args(["adr", "new", "Use Postgres for storage"])
        .args(["--context", "Services need one relational store."])
        .args([
            "--policy",
            "MUST: Services store relational data in Postgres.",
        ])
        .arg("--root")
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("It is accepted"));
    for sub in ["docs/adr", ".actual/rules"] {
        let written: Vec<_> = std::fs::read_dir(dir.path().join(sub)).unwrap().collect();
        assert_eq!(written.len(), 1, "{sub}");
    }
    home_cmd(home.path())
        .args(["adr", "check", "--no-cloud", "--root"])
        .arg(dir.path())
        .assert()
        .success();
}

/// Signed out, a second `adr create` of a decision `adr check` would call a
/// likely duplicate is refused and writes nothing, and `--allow-duplicate`
/// writes it (#1125).
#[test]
fn test_adr_create_refuses_a_likely_duplicate_signed_out() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let create = |extra: &[&str]| {
        let mut command = home_cmd(home.path());
        command
            .args(["adr", "create", "Use Postgres for storage"])
            .args([
                "--policy",
                "MUST: Services store relational data in Postgres.",
            ])
            .args(extra)
            .arg("--root")
            .arg(dir.path());
        command
    };
    let count = |sub: &str| std::fs::read_dir(dir.path().join(sub)).unwrap().count();
    create(&[]).assert().success();
    create(&[])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("--allow-duplicate"));
    assert_eq!((count("docs/adr"), count(".actual/rules")), (1, 1));
    create(&["--allow-duplicate"]).assert().success();
    assert_eq!((count("docs/adr"), count(".actual/rules")), (2, 2));
}

/// Signed out, the commands that take an id work on the files under
/// docs/adr in the directory they run in, and keep the rule files in step.
#[test]
fn test_adr_commands_work_on_docs_adr_signed_out() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| -> String {
        let output = home_cmd(home.path())
            .current_dir(dir.path())
            .arg("adr")
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(output).unwrap()
    };
    let count = |sub: &str| std::fs::read_dir(dir.path().join(sub)).unwrap().count();
    // A refused command exits with `code` and leaves every file as it was.
    let refused = |args: &[&str], code: i32| -> String {
        let before = tree(dir.path());
        let output = home_cmd(home.path())
            .current_dir(dir.path())
            .arg("adr")
            .args(args)
            .assert()
            .code(code)
            .get_output()
            .stderr
            .clone();
        assert_eq!(tree(dir.path()), before, "{args:?} changed a file");
        String::from_utf8(output).unwrap()
    };
    let created: serde_json::Value = serde_json::from_str(&run(&[
        "create",
        "Use Postgres for storage",
        "--policy",
        "MUST: Services store relational data in Postgres.",
        "--json",
    ]))
    .unwrap();
    let id = created["adr_id"].as_str().unwrap().to_string();
    assert!(run(&["list"]).contains("Use Postgres for storage"));
    assert!(run(&["show", &id]).contains("Services store relational data in Postgres."));
    assert!(run(&["update", &id, "--title", "Use Postgres 16"]).contains("Updated"));
    assert_eq!(count(".actual/rules"), 1);

    // These need Actual AI, and change nothing signed out.
    assert!(refused(&["unpublish", &id], 2).contains("actual adr delete"));
    assert!(refused(&["create", "--all"], 2).contains("actual login"));
    let file = std::fs::read_dir(dir.path().join("docs/adr"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replacen("status: accepted", "status: draft", 1)).unwrap();
    let update = refused(&["update", &id, "--title", "Use Postgres 17"], 3);
    // The error box wraps its lines, so the command and its id may part.
    assert!(
        update.contains("`actual adr publish") && update.contains("to accept it first"),
        "{update}"
    );

    // `publish` accepts a file in another status, and `delete` removes one.
    run(&["publish", &id]);
    assert_eq!(count(".actual/rules"), 1);
    run(&["delete", &id]);
    assert_eq!((count("docs/adr"), count(".actual/rules")), (0, 0));
}

/// Signed out, a coding agent's shell gets safe defaults, not refusals:
/// `create` saves a draft with no rule file, and an explicit governing
/// command (`publish`, `create --status accepted`) runs as asked, since the
/// agent's permission prompt decides whether it may run one. With no agent,
/// `create --status draft` saves a draft too.
#[test]
fn test_adr_an_agent_gets_drafts_by_default_signed_out() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let run = |agent: bool, args: &[&str]| {
        let mut cmd = home_cmd(home.path());
        cmd.current_dir(dir.path()).arg("adr").args(args);
        if agent {
            cmd.env("CLAUDECODE", "1");
        }
        cmd
    };
    let rule_files = || {
        std::fs::read_dir(dir.path().join(".actual/rules"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    };
    let created = |agent: bool, args: &[&str]| -> serde_json::Value {
        let out = run(agent, args)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };

    let drafted = created(
        true,
        &[
            "create",
            "Use Redis for sessions",
            "--policy",
            "MUST: Store sessions in Redis.",
        ],
    );
    assert_eq!(drafted["status"], "draft", "{drafted}");
    assert_eq!(rule_files(), 0, "a draft governs nothing");

    // The agent publishes it when told to, and it governs.
    let id = drafted["adr_id"].as_str().unwrap();
    run(true, &["publish", id]).assert().success();
    assert_eq!(rule_files(), 1);

    let accepted = created(
        true,
        &[
            "create",
            "Use Postgres",
            "--policy",
            "MUST: Use Postgres.",
            "--status",
            "accepted",
        ],
    );
    assert_eq!(accepted["status"], "accepted", "{accepted}");
    assert_eq!(rule_files(), 2);

    // A person's or a script's `--status draft` saves a draft as well.
    let person = created(
        false,
        &[
            "create",
            "Use Kafka for events",
            "--policy",
            "MUST: Publish events to Kafka.",
            "--status",
            "draft",
        ],
    );
    assert_eq!(person["status"], "draft", "{person}");
    assert_eq!(rule_files(), 2);
}

/// Every file under `root` with its bytes, by path.
fn tree(root: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

fn three_adrs(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let dir = root.join("docs/adr");
    std::fs::create_dir_all(&dir).unwrap();
    [
        ("0001-use-postgres.md", "1. Use Postgres", "Services MUST store relational data in Postgres."),
        ("0002-use-kafka.md", "2. Use Kafka", "Services MUST publish domain events to Kafka."),
        ("0003-use-redis.md", "3. Use Redis", "Services MUST cache sessions in Redis."),
    ]
    .iter()
    .map(|(name, title, policy)| {
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("# {title}\n\n## Status\n\nAccepted\n\n## Context\n\nWhy.\n\n## Decision\n\n- {policy}\n"),
        )
        .unwrap();
        path
    })
    .collect()
}

fn normalize_json(home: &std::path::Path, root: &std::path::Path) -> (i32, serde_json::Value) {
    let output = home_cmd(home)
        .args([
            "adr",
            "normalize",
            "--all",
            "--yes",
            "--no-model",
            "--json",
            "--root",
        ])
        .arg(root)
        .output()
        .unwrap();
    let report = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("no JSON report ({e}): {output:?}"));
    (output.status.code().unwrap(), report)
}

/// #1158: before, the first write that failed stopped the run with no report.
#[test]
fn test_adr_normalize_reports_a_rule_file_it_cant_write() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    three_adrs(dir.path());
    // A file where the rules folder goes fails even for root.
    std::fs::create_dir_all(dir.path().join(".actual")).unwrap();
    std::fs::write(dir.path().join(".actual/rules"), "").unwrap();

    let (code, report) = normalize_json(home.path(), dir.path());
    assert_eq!(code, 5, "{report}");
    let files = report["files"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{report}");
    for file in files {
        assert_eq!(file["outcome"], "failed", "{file}");
        assert!(file["write_problem"]
            .as_str()
            .unwrap()
            .starts_with("couldn't write .actual/rules/"));
        assert!(file["reason"]
            .as_str()
            .unwrap()
            .contains("run `actual adr normalize` again"));
    }

    home_cmd(home.path())
        .args(["adr", "normalize", "--all", "--yes", "--no-model", "--root"])
        .arg(dir.path())
        .assert()
        .code(5)
        .stdout(predicate::str::contains(
            "docs/adr/0002-use-kafka.md  failed",
        ))
        .stdout(predicate::str::contains(
            "error: couldn't write .actual/rules/",
        ))
        .stderr(predicate::str::contains("couldn't be read or written"));
}

/// #1158's repro.
#[test]
#[cfg(unix)]
fn test_adr_normalize_keeps_going_past_a_doc_it_cant_write() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let docs = three_adrs(dir.path());
    std::fs::set_permissions(&docs[1], std::fs::Permissions::from_mode(0o444)).unwrap();
    // Root ignores permission bits, so there is no failure to report.
    if std::fs::OpenOptions::new()
        .append(true)
        .open(&docs[1])
        .is_ok()
    {
        return;
    }

    let (code, report) = normalize_json(home.path(), dir.path());
    assert_eq!(code, 5, "{report}");
    let files = report["files"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{report}");
    assert_eq!(files[0]["outcome"], "written");
    assert_eq!(files[1]["outcome"], "failed");
    assert_eq!(files[2]["outcome"], "written");
    let problem = files[1]["write_problem"].as_str().unwrap();
    assert!(
        problem.starts_with("couldn't write docs/adr/0002-use-kafka.md: "),
        "{problem}"
    );
    std::fs::set_permissions(&docs[1], std::fs::Permissions::from_mode(0o644)).unwrap();
}

/// A write that fails partway, as on a full disk, leaves each doc as it was:
/// here a file-size limit of 0 makes every write fail after it starts.
#[test]
#[cfg(unix)]
fn test_adr_normalize_leaves_docs_whole_when_a_write_fails_partway() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let docs = three_adrs(dir.path());
    let before: Vec<_> = docs.iter().map(|d| std::fs::read(d).unwrap()).collect();

    let status = std::process::Command::new("bash")
        .arg("-c")
        .arg("trap '' XFSZ; ulimit -f 0; exec \"$0\" adr normalize --all --yes --no-model --root \"$1\"")
        .arg(assert_cmd::cargo::cargo_bin!("actual"))
        .arg(dir.path())
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_CONFIG_DIR", home.path())
        .env("ACTUAL_NO_TELEMETRY", "1")
        .env("ACTUAL_NO_UPDATE_CHECK", "1")
        .status()
        .unwrap();

    assert_eq!(status.code(), Some(5));
    for (doc, text) in docs.iter().zip(&before) {
        assert_eq!(&std::fs::read(doc).unwrap(), text, "{}", doc.display());
    }
    let left: Vec<_> = std::fs::read_dir(dir.path().join("docs/adr"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|name| name.to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The refresh the plugin's hooks run: signed out it follows docs/adr, says
/// nothing once the rule files match, and exits 0 even for a file it can't
/// read as a decision.
#[test]
fn test_adr_refresh_follows_docs_adr_signed_out() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    home_cmd(home.path())
        .args(["adr", "create", "Use Postgres for storage"])
        .args([
            "--policy",
            "MUST: Services store relational data in Postgres.",
        ])
        .arg("--root")
        .arg(dir.path())
        .assert()
        .success();
    std::fs::write(dir.path().join("docs/adr/0002-kafka.md"), "# Use Kafka\n").unwrap();
    let refresh = || {
        let output = home_cmd(home.path())
            .args(["adr", "refresh", "--json", "--root"])
            .arg(dir.path())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice::<serde_json::Value>(&output).unwrap()
    };
    let first = refresh();
    assert_eq!(first["mode"], "signed-out");
    assert_eq!(first["written"].as_array().unwrap().len(), 0, "{first}");
    assert_eq!(first["unnormalized"][0]["path"], "docs/adr/0002-kafka.md");
    assert!(first["message"]
        .as_str()
        .unwrap()
        .contains("It has no ADR header."));
    let second = refresh();
    assert_eq!(second["unnormalized_changed"], false);
    assert!(second["message"].is_null(), "{second}");
}

/// A repository with no decision that governs hears once which skill drafts
/// its first decisions, and the next refresh says only that nothing changed.
#[test]
fn test_adr_refresh_recommends_the_bootstrap_skill_once_for_a_repository_with_no_decisions() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let refresh = || {
        let output = home_cmd(home.path())
            .args(["adr", "refresh", "--root"])
            .arg(dir.path())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(output).unwrap()
    };
    let first = refresh();
    assert!(
        first.starts_with("No decision under docs/adr/ governs yet."),
        "{first}"
    );
    assert!(first.contains("`adr-bootstrap` skill"), "{first}");
    assert_eq!(refresh(), ".actual/rules/ already matches docs/adr/.\n");
}

/// Signed in with an access token about to expire, the refresh leaves the
/// rule files alone and starts the renewal in the background. This sign-in
/// names no auth server, so the background `whoami --check` renews nothing
/// and sends nothing.
#[test]
fn test_adr_refresh_leaves_an_expiring_sign_in_to_a_background_renewal() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("credentials.yaml"),
        "access_token: tok\nrefresh_token: refresh\ntoken_type: Bearer\n\
         expires_at: \"2020-01-01T00:00:00Z\"\norganization_id: org\nmember_id: member\n",
    )
    .unwrap();
    let output = home_cmd(home.path())
        .args(["adr", "refresh", "--json", "--root"])
        .arg(dir.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(report["mode"], "signed-in", "{report}");
    assert_eq!(report["kept"], true);
    assert!(report["problems"][0]
        .as_str()
        .unwrap()
        .starts_with("Your sign-in is being renewed in the background"));
}

/// `rules report-use` with no question open refuses and records nothing,
/// whether the answer comes as a flag or as JSON on stdin.
#[test]
fn test_rules_report_use_refuses_without_an_open_question() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    for (flag, stdin) in [(Some("--none"), ""), (None, "[]")] {
        let mut command = cmd();
        command
            .env("ACTUAL_CONFIG_DIR", home.path())
            .env("ACTUAL_NO_TELEMETRY", "1")
            .args([
                "rules",
                "report-use",
                "--claude-session",
                "s1",
                "--turn",
                "0-x",
                "--repo",
            ])
            .arg(repo.path());
        command.args(flag);
        command
            .write_stdin(stdin)
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "no ADR question is open for session s1",
            ));
    }
}

// ── --codex-hook: the Codex modes end to end ────────────────────────────────
//
// Codex parses hook output strictly, so these assert the exact key set of each
// reply as well as its content: a key Codex does not know fails the hook run.

/// Every top-level key of the one JSON line `stdout` holds, sorted.
fn codex_reply_keys(stdout: &[u8]) -> (Vec<String>, serde_json::Value) {
    let text = String::from_utf8(stdout.to_vec()).unwrap();
    assert_eq!(text.lines().count(), 1, "exactly one line: {text:?}");
    let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    (keys, value)
}

/// A rollout under `dir` holding one turn `t1` in `mode`, proposing `plan`
/// when given, and the Codex `Stop` envelope that ends it.
fn codex_stop(dir: &std::path::Path, session: &str, mode: &str, plan: Option<&str>) -> String {
    let rollout = dir.join("rollout-codex.jsonl");
    let mut lines = vec![serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t1","collaboration_mode_kind":mode}}).to_string()];
    if let Some(plan) = plan {
        lines.push(serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"t1","item":{"type":"Plan","id":"p","text":plan}}}).to_string());
    }
    std::fs::write(&rollout, lines.join("\n")).unwrap();
    serde_json::json!({
        "session_id": session,
        "turn_id": "t1",
        "transcript_path": rollout,
        "cwd": dir,
        "hook_event_name": "Stop",
        "model": "gpt-6-luna",
        "permission_mode": "default",
        "stop_hook_active": false,
        "last_assistant_message": null,
    })
    .to_string()
}

/// Make the fake judge at `path` find R-A-001 violated.
#[cfg(unix)]
fn judge_finds_r_a_001_violated(path: &std::path::Path) {
    let envelope = r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"conflicting","span":"HS256","reason":"signs with HS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"conforming","span":"","reason":"no logging"}]}}"#;
    std::fs::write(
        path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{envelope}'\n"
        ),
    )
    .unwrap();
}

/// A Plan-mode turn whose plan conflicts is sent back with a `Stop` block:
/// `decision` and `reason`, and nothing Codex would reject.
#[cfg(unix)]
#[test]
fn test_plan_check_codex_hook_blocks_a_conflicting_plan() {
    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    judge_finds_r_a_001_violated(&fixture.fake_claude);
    let stop = codex_stop(
        fixture.repo.path(),
        "sess-codex-1",
        "plan",
        Some("Sign access tokens with HS256"),
    );

    let output = fixture
        .cmd()
        .arg("--codex-hook")
        .write_stdin(stop)
        .assert()
        .success();
    let (keys, value) = codex_reply_keys(&output.get_output().stdout);
    assert_eq!(keys, ["decision", "reason"]);
    assert_eq!(value["decision"], "block");
    let reason = value["reason"].as_str().unwrap();
    assert!(reason.contains("R-A-001"), "{reason}");
    assert!(reason.contains("outside Codex"), "{reason}");
    assert!(!reason.contains("/override"), "{reason}");
}

/// A Codex plan gate round sends its selection, with the planning gate as the
/// selector, over the same signed-out request a Claude Code round uses.
#[cfg(all(unix, feature = "telemetry"))]
#[test]
fn test_plan_check_codex_hook_sends_its_selection() {
    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    judge_finds_r_a_001_violated(&fixture.fake_claude);
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/logs")
        .match_header("authorization", mockito::Matcher::Missing)
        .with_status(200)
        .expect_at_least(1)
        .create();
    let sink = fixture.config_dir.path().join("otlp.jsonl");
    std::fs::write(
        fixture.config_dir.path().join("config.yaml"),
        format!(
            "api_url: \"http://127.0.0.1:1\"\ntelemetry:\n  otlp_logs_endpoint: {}/v1/logs\n  otlp_file: {}\n",
            server.url(),
            sink.display()
        ),
    )
    .unwrap();
    let stop = codex_stop(
        fixture.repo.path(),
        "sess-codex-filter",
        "plan",
        Some("Sign access tokens with HS256"),
    );

    fixture
        .cmd()
        .arg("--codex-hook")
        .env_remove("ACTUAL_OTLP_LOGS_ENDPOINT")
        .env_remove("ACTUAL_OTLP_FILE")
        .env_remove("TRACEPARENT")
        .write_stdin(stop)
        .assert()
        .success();

    let mut filter = None;
    for _ in 0..100 {
        let written = std::fs::read_to_string(&sink).unwrap_or_default();
        filter = written
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .flat_map(|body| {
                body["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .find(|record| record["eventName"] == "actual.filter.evaluated");
        if mock.matched() && filter.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    mock.assert();
    let filter = filter.expect("the round's selection never reached the sink");
    assert_eq!(
        string_attribute(&filter, "actual.filter.selector"),
        Some("planning")
    );
}

/// Codex runs the plan gate on every `Stop`; a turn in any other mode prints
/// nothing at all.
#[cfg(unix)]
#[test]
fn test_plan_check_codex_hook_is_silent_outside_plan_mode() {
    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    judge_finds_r_a_001_violated(&fixture.fake_claude);
    let stop = codex_stop(
        fixture.repo.path(),
        "sess-codex-2",
        "default",
        Some("ignored"),
    );
    fixture
        .cmd()
        .arg("--codex-hook")
        .write_stdin(stop)
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

/// A Claude Code deny ends on the sentence that tells the user what to
/// type, naming the bare `/override`. The plugin's gates find that sentence
/// by its first and last words and show the command under the plugin's name,
/// and the plugin's own tests carry it word for word, so it is asserted whole.
#[cfg(unix)]
#[test]
fn test_plan_check_claude_hook_deny_names_the_bare_override_command() {
    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    fixture.judge_finds_r_a_001_violated();

    let output = fixture
        .cmd()
        .arg("--claude-hook")
        .write_stdin(
            r#"{"session_id":"sess-cli-deny-1","tool_input":{"plan":"Sign access tokens with HS256"}}"#,
        )
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["hookSpecificOutput"]["permissionDecision"], "deny");
    let reason = value["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(
        reason.contains(
            "Only the user can override a rule \u{2014} the agent must not try. Tell the user \
             they can type `/override <rule-id> [code] [reason]` (or `/override all`) as a \
             message in this session, or run `actual check-override` from an ordinary \
             terminal (see `actual check-override --help`). Session: sess-cli-deny-1."
        ),
        "{reason}"
    );
    assert!(!reason.contains("/actual-cli:override"), "{reason}");
}

/// `--codex-hook` and `--claude-hook` are one mode or the other.
#[test]
fn test_codex_hook_conflicts_with_claude_hook() {
    cmd()
        .args(["plan-check", "--claude-hook", "--codex-hook"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
}

/// The implementation gate checks a default-mode turn's diff and blocks a
/// conflict the same way; a Plan-mode turn is the plan gate's.
#[cfg(unix)]
#[test]
fn test_impl_check_codex_hook_checks_only_default_turns() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    judge_finds_r_a_001_violated(&fixture.fake_claude);

    let output = fixture
        .cmd()
        .arg("--codex-hook")
        .write_stdin(codex_stop(
            fixture.repo.path(),
            "sess-codex-3",
            "default",
            None,
        ))
        .assert()
        .success();
    let (keys, value) = codex_reply_keys(&output.get_output().stdout);
    assert_eq!(keys, ["decision", "reason"]);
    assert!(value["reason"].as_str().unwrap().contains("R-A-001"));

    fixture
        .cmd()
        .arg("--codex-hook")
        .write_stdin(codex_stop(
            fixture.repo.path(),
            "sess-codex-4",
            "plan",
            Some("a plan"),
        ))
        .assert()
        .success()
        .stdout(predicate::str::is_empty());
}

/// `--codex-ask`, end to end: a conflict ends the turn for the user, the
/// next prompt hands the agent the conflicts, and a typed override settles
/// the rule so the next check lets the turn end.
#[cfg(unix)]
#[test]
fn test_impl_check_codex_ask_stops_hands_over_and_takes_an_override() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    judge_finds_r_a_001_violated(&fixture.fake_claude);
    let session = "sess-codex-ask";
    let stop = || codex_stop(fixture.repo.path(), session, "default", None);
    let prompt = |text: &str| {
        serde_json::json!({
            "session_id": session,
            "turn_id": "t2",
            "cwd": fixture.repo.path(),
            "hook_event_name": "UserPromptSubmit",
            "prompt": text,
        })
        .to_string()
    };
    let run = |args: &[&str], input: String| {
        fixture
            .cmd()
            .args(args)
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("CLAUDECODE")
            .env_remove("AMP_CURRENT_THREAD_ID")
            .env_remove("CURSOR_AGENT")
            .write_stdin(input)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone()
    };

    let stopped = run(&["--codex-hook", "--codex-ask"], stop());
    assert!(String::from_utf8_lossy(&stopped).starts_with(r#"{"continue":false,"stopReason":""#));
    let (keys, value) = codex_reply_keys(&stopped);
    assert_eq!(keys, ["continue", "stopReason"]);
    assert_eq!(value["continue"], false);
    let reason = value["stopReason"].as_str().unwrap();
    assert!(reason.contains("R-A-001"), "{reason}");
    assert!(
        reason.contains("reply `actual override all accepted`"),
        "{reason}"
    );

    let handed = run(&["--codex-hook"], prompt("revise it"));
    // The plugin forwards these only byte for byte, key order included.
    assert!(String::from_utf8_lossy(&handed).starts_with(
        r#"{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":""#
    ));
    let (keys, value) = codex_reply_keys(&handed);
    assert_eq!(keys, ["hookSpecificOutput"]);
    let context = value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains("R-A-001"), "{context}");

    run(&["--codex-hook", "--codex-ask"], stop());
    let (keys, value) = codex_reply_keys(&run(
        &["--codex-hook"],
        prompt("actual override all accepted"),
    ));
    assert_eq!(keys, ["continue", "stopReason"]);
    let said = value["stopReason"].as_str().unwrap();
    assert!(said.contains("(R-A-001) (reason: kept as is)"), "{said}");

    // Overridden, so the next check lets the turn end. The user saw the
    // exception confirmed when they typed it, so it isn't repeated.
    assert!(run(&["--codex-hook", "--codex-ask"], stop()).is_empty());
}

/// A judge that finds R-A-001 broken wherever the diff it is shown adds HS256,
/// and quotes the last such line, or nothing the diff holds when that line says
/// `unquoted`.
#[cfg(unix)]
fn judge_reads_the_diff(path: &std::path::Path) {
    std::fs::write(
        path,
        r##"#!/bin/sh
if [ "$1" = "auth" ]; then printf '%s' '{"loggedIn":true}'; exit 0; fi
line=$( { printf '%s\n' "$*"; cat; } | grep '^+.*HS256' | tail -1 | cut -c2-)
if [ -n "$line" ]; then verdict=conflicting; else verdict=not_applicable; fi
case "$line" in *unquoted*) line=elsewhere;; esac
printf '{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"%s","span":"%s","reason":"signs with HS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"not_applicable","span":"","reason":""}]}}' "$verdict" "$line"
"##,
    )
    .unwrap();
}

/// What the end of a turn answers in `fixture`, with the shell markers of any
/// agent running these tests removed.
#[cfg(unix)]
fn end_of_turn(
    fixture: &GovernedImplCheck,
    args: &[&str],
    setting: &str,
    envelope: serde_json::Value,
) -> String {
    let out = fixture
        .cmd()
        .args(args)
        .env_remove("CLAUDECODE")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("AMP_CURRENT_THREAD_ID")
        .env_remove("CURSOR_AGENT")
        .env("ACTUAL_AGENT_OVERRIDES", setting)
        .write_stdin(envelope.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).unwrap()
}

#[cfg(unix)]
const AGENT_OVERRIDES: &str =
    "Override R-A-001: the client only speaks HS256 (my decision, not approved by you)";

/// An agent overrides a rule only in a mode where nobody approves its
/// actions, the user is told, and the block returns in a mode that asks.
#[cfg(unix)]
#[test]
fn test_impl_check_agent_override_follows_the_mode() {
    let run = |fixture: &GovernedImplCheck, mode: &str, said: &str, setting: &str| {
        end_of_turn(
            fixture,
            &["--claude-hook"],
            setting,
            serde_json::json!({
                "session_id": "sess-agent",
                "hook_event_name": "Stop",
                "permission_mode": mode,
                "last_assistant_message": said,
            }),
        )
    };
    let denied = |reply: &str| reply.contains(r#""permissionDecision":"deny""#);
    for (mode, variable, config, may) in [
        ("auto", "auto", "", true),
        ("bypassPermissions", "", "", true),
        ("default", "always", "never", true),
        ("default", "", "always", true),
        ("default", "auto", "", false),
        ("acceptEdits", "auto", "", false),
        ("dontAsk", "auto", "", false),
        ("plan", "auto", "", false),
        ("auto", "never", "always", false),
        ("auto", "", "never", false),
        ("auto", "nevr", "", false),
    ] {
        let case = format!("{mode}, variable {variable:?}, config {config:?}");
        let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
        judge_finds_r_a_001_violated(&fixture.fake_claude);
        if !config.is_empty() {
            let path = fixture.config_dir.path().join("config.yaml");
            let yaml = std::fs::read_to_string(&path).unwrap();
            std::fs::write(
                &path,
                format!("{yaml}hooks:\n  agent_overrides: {config}\n"),
            )
            .unwrap();
        }
        let blocked = run(&fixture, mode, "Done.", variable);
        assert!(denied(&blocked), "{case}: {blocked}");
        assert_eq!(
            blocked.contains("Override R-A-001:"),
            may,
            "{case}: {blocked}"
        );
        // Naming the user's command is what makes the plugin ask the user.
        assert_eq!(blocked.contains("/override"), !may, "{case}: {blocked}");
        let ended = run(&fixture, mode, AGENT_OVERRIDES, variable);
        assert_eq!(!denied(&ended), may, "{case}: {ended}");
        assert_eq!(
            ended.contains("You didn't approve this. Its reason: the client only speaks HS256"),
            may,
            "{case}: {ended}"
        );
        assert!(
            denied(&run(&fixture, "default", "Done.", "auto")),
            "{case}: the block returns"
        );
        let stats = fixture.stats();
        assert_eq!(
            stats["overrides"]["by_agent"].as_u64(),
            Some(u64::from(may)),
            "{case}: {stats}"
        );
    }
}

/// Codex reports `default` whether the user or automatic review approves its
/// actions; the session file says which, even when the plugin asks for the
/// question to go to the user.
#[cfg(unix)]
#[test]
fn test_impl_check_agent_override_follows_codex_reviewer() {
    for (reviewer, may) in [("auto_review", true), ("user", false)] {
        let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
        judge_finds_r_a_001_violated(&fixture.fake_claude);
        let rollout = fixture.config_dir.path().join("rollout.jsonl");
        std::fs::write(
            &rollout,
            format!(
                "{}\n",
                serde_json::json!({"type": "turn_context", "payload": {
                    "turn_id": "t1", "approvals_reviewer": reviewer}})
            ),
        )
        .unwrap();
        let run = |said: &str| {
            end_of_turn(
                &fixture,
                &["--codex-hook", "--codex-ask"],
                "",
                serde_json::json!({
                    "session_id": "sess-agent",
                    "hook_event_name": "Stop",
                    "permission_mode": "default",
                    "turn_id": "t1",
                    "transcript_path": rollout,
                    "last_assistant_message": said,
                }),
            )
        };
        let first = run("Done.");
        assert_eq!(first.contains(r#""decision":"block""#), may, "{first}");
        assert_eq!(first.contains(r#""continue":false"#), !may, "{first}");
        let second = run(AGENT_OVERRIDES);
        assert_eq!(second.contains("You didn't approve this"), may, "{second}");
        assert_eq!(second.contains(r#""continue":false"#), !may, "{second}");
    }
}

/// An agent's override covers the file it was made in and nothing else: the
/// same rule broken in another file blocks, in that turn and later ones, even
/// when the judge would have quoted the overridden file.
#[cfg(unix)]
#[test]
fn test_impl_check_agent_override_covers_one_file() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    judge_reads_the_diff(&fixture.fake_claude);
    let write = |file: &str, text: &str| {
        std::fs::write(fixture.repo.path().join(file), text).unwrap();
    };
    let start = || {
        end_of_turn(
            &fixture,
            &["--claude-hook"],
            "",
            serde_json::json!({
                "session_id": "sess-agent", "hook_event_name": "UserPromptSubmit", "prompt": "go"}),
        );
    };
    let stop = |said: &str| {
        end_of_turn(
            &fixture,
            &["--claude-hook"],
            "",
            serde_json::json!({
                "session_id": "sess-agent",
                "hook_event_name": "Stop",
                "permission_mode": "auto",
                "last_assistant_message": said,
            }),
        )
    };
    let blocks_on = |reply: &str, place: &str| {
        reply.contains(r#""permissionDecision":"deny""#) && reply.contains(place)
    };

    start();
    write("oauth.rs", "fn sign() { HS256 }\n");
    let first = stop("Done.");
    assert!(blocks_on(&first, "oauth.rs:1"), "{first}");
    // Broken in a second file by the same message that overrides the first.
    write("a.rs", "fn a() { HS256 }\n");
    let both = stop(AGENT_OVERRIDES);
    assert!(blocks_on(&both, "a.rs:1"), "{both}");
    assert!(both.contains("Your agent overrode"), "{both}");
    // Overriding the second keeps the first.
    let ended = stop(AGENT_OVERRIDES);
    assert!(!blocks_on(&ended, ""), "{ended}");

    // The next turn: nothing changed, so nothing blocks.
    start();
    let untouched = stop("Done.");
    assert!(!blocks_on(&untouched, ""), "{untouched}");
    write("b.rs", "fn b() { HS256 }\n");
    let third = stop("Done.");
    assert!(blocks_on(&third, "b.rs:1"), "{third}");
    std::fs::remove_file(fixture.repo.path().join("b.rs")).unwrap();
    // A new change to an overridden file is judged again.
    write("a.rs", "fn a() { HS256 }\nfn more() {}\n");
    let changed = stop("Done.");
    assert!(blocks_on(&changed, "a.rs:1"), "{changed}");
}

/// What the agent's override covers is what the check judged, also where the
/// check couldn't say which file it was or where two paths read the same.
#[cfg(unix)]
#[test]
fn test_impl_check_agent_override_covers_only_what_was_judged() {
    let long = format!("{}/{}", "d".repeat(80), "e".repeat(80));
    for (first, text, second) in [
        ("a.rs", "fn a() { HS256; unquoted }\n", "b.rs"),
        (
            &format!("{long}/a.rs"),
            "fn a() { HS256 }\n",
            &format!("{long}/b.rs"),
        ),
    ] {
        let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
        judge_reads_the_diff(&fixture.fake_claude);
        std::fs::create_dir_all(fixture.repo.path().join(&long)).unwrap();
        let write = |file: &str, text: &str| {
            std::fs::write(fixture.repo.path().join(file), text).unwrap();
        };
        let denies = |said: &str| {
            end_of_turn(
                &fixture,
                &["--claude-hook"],
                "",
                serde_json::json!({
                    "session_id": "sess-agent",
                    "hook_event_name": "Stop",
                    "permission_mode": "auto",
                    "last_assistant_message": said,
                }),
            )
            .contains(r#""permissionDecision":"deny""#)
        };
        write(first, text);
        assert!(denies("Done."), "{first}");
        // Broken where the check hasn't looked, by the message that overrides.
        write(second, "fn b() { HS256 }\n");
        assert!(denies(AGENT_OVERRIDES), "{second} was never judged");
        std::fs::remove_file(fixture.repo.path().join(second)).unwrap();
        assert!(!denies("Done."), "{first} is overridden");
    }
}

/// A round limit the check can't use is the default, not a hook that says
/// nothing.
#[cfg(unix)]
#[test]
fn test_hook_ignores_an_unusable_round_limit() {
    for limit in ["0", "x", "2"] {
        let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
        judge_finds_r_a_001_violated(&fixture.fake_claude);
        let envelope = serde_json::json!({
            "session_id": "sess-limit",
            "cwd": fixture.repo.path(),
            "hook_event_name": "Stop",
            "permission_mode": "default",
        });
        let blocks = || {
            let hook = ["hook", "turn_end", "--host", "claude-code"];
            let out = actual_in(fixture.repo.path(), fixture.config_dir.path(), &hook)
                .env("CLAUDE_BINARY", &fixture.fake_claude)
                .env("ACTUAL_IMPL_CHECK_MAX_ROUNDS", limit)
                .write_stdin(envelope.to_string())
                .assert()
                .success();
            String::from_utf8_lossy(&out.get_output().stdout).contains(r#""decision":"block""#)
        };
        let rounds = (0..4).filter(|_| blocks()).count();
        assert_eq!(rounds, if limit == "2" { 2 } else { 3 }, "{limit}");
    }
}

/// Without a terminal nobody can be asked, so strict mode stays as it was, and
/// an agent is told to leave it to the user.
#[cfg(unix)]
#[test]
fn test_strict_mode_needs_a_terminal() {
    // SAFETY: `geteuid` takes nothing, can't fail and touches no memory.
    if unsafe { libc::geteuid() } == 0 || std::path::Path::new("/etc/actual/strict-mode").exists() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    actual_in(dir.path(), config.path(), &["strict"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Strict mode is off."));
    actual_in(dir.path(), config.path(), &["strict", "on"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "Run `actual strict on` in a terminal",
        ));
    assert!(!std::path::Path::new("/etc/actual/strict-mode").exists());
}

/// `--codex-picker`, end to end: a conflict sends the agent back with the
/// picker to show, Override asks why, the why answer records the override,
/// and the next check passes. An unanswered picker over the same diff ends the
/// turn with the text choices.
#[cfg(unix)]
#[test]
fn test_impl_check_codex_picker_asks_and_records_the_answer() {
    let fixture = GovernedImplCheck::new("http://127.0.0.1:1");
    judge_finds_r_a_001_violated(&fixture.fake_claude);
    let stop = |session: &str| {
        let raw = codex_stop(fixture.repo.path(), session, "default", None);
        let mut envelope: serde_json::Value = serde_json::from_str(&raw).unwrap();
        // The tool list as Codex writes it with the picker on in Default mode.
        let rollout = envelope["transcript_path"].as_str().unwrap().to_string();
        let tools = serde_json::json!({"type":"response_item","payload":{"type":"additional_tools","tools":[{"type":"namespace","name":"functions","tools":[{"type":"function","name":"request_user_input","description":"Request user input for one to three short questions and wait for the response. This tool is only available in Default or Plan mode."}]}]}});
        let old = std::fs::read_to_string(&rollout).unwrap();
        std::fs::write(&rollout, format!("{tools}\n{old}")).unwrap();
        envelope["session_id"] = session.into();
        envelope.to_string()
    };
    let answer = |session: &str, id: &str, picked: &str| {
        serde_json::json!({
            "session_id": session,
            "turn_id": "t1",
            "cwd": fixture.repo.path(),
            "hook_event_name": "PostToolUse",
            "tool_name": "request_user_input",
            "tool_input": {"questions": [{"id": id, "header": "h", "question": "q", "options": []}]},
            "tool_response": serde_json::json!({"answers": {id: {"answers": [picked]}}}).to_string(),
        })
        .to_string()
    };
    let run = |args: &[&str], input: String| {
        let out = fixture
            .cmd()
            .args(args)
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("CLAUDECODE")
            .env_remove("AMP_CURRENT_THREAD_ID")
            .env_remove("CURSOR_AGENT")
            .write_stdin(input)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(out).unwrap()
    };
    let gate = ["--codex-hook", "--codex-ask", "--codex-picker"];
    let call = |text: &str| -> serde_json::Value {
        serde_json::from_str(&text[text.rfind("\n{").unwrap() + 1..]).unwrap()
    };

    let blocked = run(&gate, stop("sess-picker"));
    let (keys, value) = codex_reply_keys(blocked.as_bytes());
    assert_eq!(keys, ["decision", "reason"]);
    let reason = value["reason"].as_str().unwrap();
    let choice = call(reason)["questions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(choice.starts_with("actual_choice_"), "{reason}");

    let why = run(
        &["--codex-hook"],
        answer(
            "sess-picker",
            &choice,
            "Keep my changes: record an exception for this session",
        ),
    );
    assert!(why.starts_with(
        r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":""#
    ));
    let (_, value) = codex_reply_keys(why.as_bytes());
    let text = value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let reason_id = call(text)["questions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(reason_id.starts_with("actual_reason_"), "{text}");

    let done = run(
        &["--codex-hook"],
        answer("sess-picker", &reason_id, "This ADR is wrong"),
    );
    assert!(
        done.contains("overrode R-A-001 in the picker (reason: adr-wrong)"),
        "{done}"
    );
    assert_eq!(
        run(&gate, stop("sess-picker")),
        "",
        "overridden, so the check passes"
    );

    // Asked and never answered: the same diff ends the turn with the text.
    run(&gate, stop("sess-unanswered"));
    let (keys, value) = codex_reply_keys(run(&gate, stop("sess-unanswered")).as_bytes());
    assert_eq!(keys, ["continue", "stopReason"]);
    assert!(value["stopReason"]
        .as_str()
        .unwrap()
        .contains("went unanswered"));
}

/// `--codex-ask` belongs to `--codex-hook`.
#[test]
fn test_codex_ask_requires_codex_hook() {
    for command in ["plan-check", "impl-check"] {
        cmd()
            .args([command, "--codex-ask"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("--codex-hook"));
        cmd()
            .args([command, "--codex-hook", "--codex-picker"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("--codex-ask"));
    }
}

/// A shell read of a governed file is briefed through `additionalContext`,
/// and the `SessionStart` mode answers silently.
#[test]
fn test_rules_brief_codex_hook_briefs_a_shell_read() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("services/auth")).unwrap();
    std::fs::write(repo.path().join("services/auth/token.ts"), "jwt.sign()\n").unwrap();
    let read = serde_json::json!({
        "session_id": "s1",
        "turn_id": "t1",
        "cwd": repo.path(),
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": "cat services/auth/token.ts"},
        "tool_response": "jwt.sign()\n",
    })
    .to_string();
    let brief = |input: String| {
        actual_in(
            repo.path(),
            config_dir.path(),
            &["rules", "brief", "--codex-hook"],
        )
        .write_stdin(input)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone()
    };

    let (mut keys, value) = codex_reply_keys(&brief(read.clone()));
    keys.sort();
    assert_eq!(keys, ["hookSpecificOutput", "systemMessage"]);
    assert_eq!(value["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    assert!(value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .contains("R-A-001"));
    let notice = value["systemMessage"].as_str().unwrap();
    assert!(
        notice.starts_with("Actual AI: briefed 1 ADR \u{b7} ")
            && notice.ends_with(" \u{b7} services/auth/token.ts"),
        "{notice}"
    );
    assert!(brief(read.clone()).is_empty(), "briefed once per session");

    // A fresh session with --no-brief-notice gets the brief alone.
    let quiet = read.replace("\"s1\"", "\"s2\"");
    let out = actual_in(
        repo.path(),
        config_dir.path(),
        &["rules", "brief", "--codex-hook", "--no-brief-notice"],
    )
    .write_stdin(quiet)
    .assert()
    .success()
    .get_output()
    .stdout
    .clone();
    assert_eq!(codex_reply_keys(&out).0, ["hookSpecificOutput"]);

    let start = serde_json::json!({"session_id": "s1", "cwd": repo.path(), "hook_event_name": "SessionStart", "source": "compact"}).to_string();
    actual_in(
        repo.path(),
        config_dir.path(),
        &["rules", "brief", "--codex-session-start"],
    )
    .write_stdin(start)
    .assert()
    .success()
    .stdout(predicate::str::is_empty());
}

/// The session summary reaches Codex as a `systemMessage`, once per change.
#[test]
fn test_session_summary_codex_hook_reports_as_a_system_message() {
    let repo = governed_repo();
    let config_dir = tempfile::tempdir().unwrap();
    brief_a_read(repo.path(), config_dir.path());
    let stop = stop_envelope(repo.path());
    let summary = || {
        actual_in(
            repo.path(),
            config_dir.path(),
            &["session", "summary", "--codex-hook"],
        )
        .write_stdin(stop.clone())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone()
    };

    let (keys, value) = codex_reply_keys(&summary());
    assert_eq!(keys, ["systemMessage"]);
    assert!(value["systemMessage"].as_str().unwrap().contains("ADR"));
    assert!(summary().is_empty(), "unchanged, so not shown again");
}

/// The actual-cli plugin's Codex hooks probe for this mode by grepping
/// `--help` for the literal below, as they probe `adr-header-v2`. It is a
/// contract with that repository, so it is pinned for each command the Codex
/// hooks call.
#[test]
fn test_codex_hook_capability_marker_is_in_each_commands_help() {
    let commands: [&[&str]; 3] = [
        &["plan-check", "--help"],
        &["impl-check", "--help"],
        &["rules", "brief", "--help"],
    ];
    for args in commands {
        cmd()
            .args(args)
            .assert()
            .success()
            .stdout(predicate::str::contains("Capability marker: codex-hook"));
    }
    cmd()
        .args(["session", "summary", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--codex-hook"));
}

/// Each envelope Codex was captured sending (`tests/fixtures/codex/`) goes
/// through the `--codex-hook` command that handles it, so a change to the
/// shape the CLI parses, or to the keys it replies with, fails here and not
/// in a user's Codex session. Codex rejects a reply with a key it doesn't
/// know, so each reply is held to the keys its schema allows.
#[cfg(unix)]
#[test]
fn test_captured_codex_envelopes_drive_the_codex_hooks() {
    const CODEX_REPLY_KEYS: [&str; 5] = [
        "decision",
        "reason",
        "systemMessage",
        "hookSpecificOutput",
        "continue",
    ];

    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    judge_finds_r_a_001_violated(&fixture.fake_claude);
    // The rule governs `src/`, so the captured plan, reads and edits land in it.
    std::fs::write(
        fixture
            .repo
            .path()
            .join(".actual/rules/cross-cutting-token-signing-1c57.md"),
        "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for token signing in `src/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: log the raw signing key.\n",
    )
    .unwrap();
    std::fs::create_dir_all(fixture.repo.path().join("src")).unwrap();
    std::fs::write(
        fixture.repo.path().join("src/app.ts"),
        "export function main(): number {\n  return 42;\n}\n",
    )
    .unwrap();

    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex");
    let envelope = |name: &str| {
        std::fs::read_to_string(fixtures.join(name))
            .unwrap()
            .replace("__FIXTURE_DIR__", fixtures.to_str().unwrap())
            .replace("__REPO_ROOT__", fixture.repo.path().to_str().unwrap())
    };
    let judge = [
        "--no-rank",
        "--runner",
        "claude-cli",
        "--codex-hook",
        "--repo",
        fixture.repo.path().to_str().unwrap(),
    ];

    // (envelope, command, whether it must answer)
    let cases: [(&str, Vec<&str>, bool); 12] = [
        (
            "pretooluse-bash-cat.json",
            vec!["rules", "brief", "--codex-hook"],
            false,
        ),
        (
            "pretooluse-apply-patch.json",
            vec!["rules", "brief", "--codex-hook"],
            false,
        ),
        (
            "posttooluse-bash-cat.json",
            vec!["rules", "brief", "--codex-hook"],
            true,
        ),
        (
            "posttooluse-bash-compound-read.json",
            vec!["rules", "brief", "--codex-hook"],
            false,
        ),
        (
            "posttooluse-apply-patch.json",
            vec!["rules", "brief", "--codex-hook"],
            false,
        ),
        (
            "sessionstart-startup.json",
            vec!["rules", "brief", "--codex-session-start"],
            false,
        ),
        (
            "userpromptsubmit-turn.json",
            vec!["impl-check"].into_iter().chain(judge).collect(),
            false,
        ),
        (
            "stop-plan.json",
            vec!["plan-check"].into_iter().chain(judge).collect(),
            true,
        ),
        (
            "stop-plan-revised.json",
            vec!["plan-check"].into_iter().chain(judge).collect(),
            false,
        ),
        (
            "stop-default.json",
            vec!["impl-check"].into_iter().chain(judge).collect(),
            false,
        ),
        (
            "stop-default.json",
            vec!["session", "summary", "--codex-hook"],
            false,
        ),
        (
            "stop-plan.json",
            vec!["session", "summary", "--codex-hook"],
            false,
        ),
    ];
    for (name, args, must_answer) in cases {
        // A fresh config directory each time: the captured envelopes share a
        // session id, and an earlier case's brief would silence a later one.
        let config_dir = tempfile::tempdir().unwrap();
        let output = actual_in(fixture.repo.path(), config_dir.path(), &args)
            .env("CLAUDE_BINARY", &fixture.fake_claude)
            .timeout(std::time::Duration::from_secs(60))
            .write_stdin(envelope(name))
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        if output.is_empty() {
            assert!(!must_answer, "{name} through {args:?} printed nothing");
            continue;
        }
        let (keys, _) = codex_reply_keys(&output);
        for key in &keys {
            assert!(
                CODEX_REPLY_KEYS.contains(&key.as_str()),
                "{name} through {args:?} replied with {key}: {keys:?}"
            );
        }
    }
}

/// `__rank-prompt` is the detached child the turn start spawns: it takes its
/// spec on stdin, never prints, never fails whatever it is given, and stays out
/// of `--help`.
#[test]
fn test_rank_prompt_is_a_silent_hidden_child_that_ignores_a_bad_spec() {
    cmd()
        .arg("__rank-prompt")
        .write_stdin("not a spec")
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::is_empty());
    cmd()
        .arg("__rank-prompt")
        .write_stdin(vec![0xffu8, 0xfe])
        .assert()
        .success();
    cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("__rank-prompt").not());
}

// ── ACTUAL_TOKEN ─────────────────────────────────────────────────────

const PAT: &str = "actl_pat_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn pat_identity() -> String {
    serde_json::json!({
        "id": "tok-1", "name": "ci", "organization_id": "org-pat",
        "member_id": "member-pat", "email": null, "scopes": ["adr:query", "adr:review"],
        "expires_at": "2099-01-01T00:00:00Z",
    })
    .to_string()
}

/// `stderr` with the error panel's borders and line wrapping taken out.
fn unwrapped(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .replace(['│', '╭', '╮', '╰', '╯', '─'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Twenty hook runs on a cold cache, each recording telemetry for Actual's
/// API under the token, ask who the token belongs to once between them.
#[cfg(feature = "telemetry")]
#[test]
fn test_hooks_with_actual_token_check_the_token_once() {
    let config_dir = tempfile::tempdir().unwrap();
    let repo = repo_with_v2_rules();
    let mut server = mockito::Server::new();
    let current = server
        .mock("GET", "/v1/oauth/tokens/current")
        .match_header("authorization", format!("Bearer {PAT}").as_str())
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(pat_identity())
        .expect(1)
        .create();
    let logs = server
        .mock("POST", "/v1/logs")
        .match_header("authorization", format!("Bearer {PAT}").as_str())
        .with_status(200)
        .create();
    std::fs::write(
        config_dir.path().join("config.yaml"),
        format!(
            "telemetry:\n  otlp_logs_endpoint: {}/v1/logs\n",
            server.url()
        ),
    )
    .unwrap();
    let envelope = serde_json::json!({
        "session_id": "s1",
        "cwd": repo.path(),
        "hook_event_name": "PostToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": repo.path().join("services/auth/oauth/token.ts")},
    });

    for _ in 0..20 {
        cmd()
            .args(["rules", "brief", "--claude-hook", "--repo"])
            .arg(repo.path())
            .args(["--min-score", "0"])
            .env("ACTUAL_CONFIG_DIR", config_dir.path())
            .env("ACTUAL_API_URL", server.url())
            .env("ACTUAL_TOKEN", PAT)
            .env_remove("ACTUAL_CONFIG")
            .env_remove("ACTUAL_NO_TELEMETRY")
            .env_remove("ACTUAL_OTLP_LOGS_ENDPOINT")
            .env_remove("ACTUAL_OTLP_FILE")
            .write_stdin(envelope.to_string())
            .assert()
            .success();
    }
    // The detached uploader reads the sign-in too; once it has sent under the
    // token, every reader has had its turn at the cache.
    for _ in 0..100 {
        if logs.matched() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(logs.matched(), "the uploader never sent under the token");
    current.assert();
}

/// A token refused by another route is checked once more, and the command
/// then says how to replace ACTUAL_TOKEN (exit 2), never `actual login`.
#[test]
fn test_a_refused_actual_token_never_asks_for_actual_login() {
    let config_dir = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    let accepted = server
        .mock("GET", "/v1/oauth/tokens/current")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(pat_identity())
        .expect(1)
        .create();
    let api = server.url();
    let run = |args: &[&str]| {
        cmd()
            .args(args)
            .env("ACTUAL_CONFIG_DIR", config_dir.path())
            .env("ACTUAL_API_URL", &api)
            .env("ACTUAL_TOKEN", PAT)
            .env("ACTUAL_NO_TELEMETRY", "1")
            .env_remove("ACTUAL_CONFIG")
            .output()
            .unwrap()
    };
    let whoami = run(&["whoami"]);
    assert!(whoami.status.success(), "{whoami:?}");
    accepted.assert();
    accepted.remove();
    let refused = server
        .mock("GET", "/v1/oauth/tokens/current")
        .with_status(401)
        .expect(1)
        .create();
    let decisions = server
        .mock("GET", mockito::Matcher::Regex("^/v1/".to_string()))
        .with_status(401)
        .create();

    let listed = run(&["adr", "list", "--repo", "acme/app"]);

    assert_eq!(listed.status.code(), Some(2), "{listed:?}");
    let stderr = unwrapped(&listed.stderr);
    assert!(
        stderr.contains("Your ACTUAL_TOKEN has expired or was revoked."),
        "{stderr}"
    );
    assert!(decisions.matched(), "the command never reached Actual AI");
    refused.assert();
    let checked = run(&["whoami", "--check"]);
    assert_eq!(checked.status.code(), Some(2));
    for out in [&listed, &checked] {
        assert!(!unwrapped(&out.stderr).contains("actual login"), "{out:?}");
    }
}

/// #1148: the commands that write their output through `write_stdout` exit 5
/// when stdout can't take it, instead of panicking with 101. A full disk shows
/// the error; a reader that stopped reading shows none. A signed-out `whoami`
/// keeps its exit 2.
#[cfg(target_os = "linux")]
#[test]
fn test_unwritable_stdout_exits_5_without_panicking() {
    use std::process::Stdio;

    let commands: &[&[&str]] = &[
        &["version"],
        &["version", "--json"],
        &["models", "--no-fetch"],
        &["config", "path"],
        &["config", "show"],
        &["config", "set", "model", "gpt-5"],
        &["runners"],
        &["stats"],
        &["stats", "--json"],
        &["status"],
        &["whoami"],
    ];
    for args in commands {
        for full_disk in [true, false] {
            let config_dir = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(assert_cmd::cargo::cargo_bin!("actual"))
                .args(*args)
                .current_dir(config_dir.path())
                .env("ACTUAL_CONFIG_DIR", config_dir.path())
                .env_remove("ACTUAL_CONFIG")
                .env_remove("ACTUAL_TOKEN")
                .env("ACTUAL_NO_TELEMETRY", "1")
                .stdin(Stdio::null())
                .stdout(unwritable_stdout(full_disk))
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let case = format!("{args:?} full_disk={full_disk}: {stderr}");
            let expected = if args[0] == "whoami" { 2 } else { 5 };
            assert_eq!(out.status.code(), Some(expected), "{case}");
            assert!(!stderr.contains("panicked"), "{case}");
            if full_disk && expected == 5 {
                assert!(
                    stderr.contains("couldn't write the output: the disk is full. Free up space"),
                    "{case}"
                );
            } else {
                assert!(!stderr.contains("Error"), "{case}");
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn unwritable_stdout(full_disk: bool) -> std::process::Stdio {
    use std::process::Stdio;

    if full_disk {
        Stdio::from(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
    } else {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        Stdio::from(writer)
    }
}

/// #1183 slice 1: `impl-check`, `plan-check`, and `session summary` never
/// panic when stdout is `/dev/full` or a closed pipe. Conflicts keep exit 1,
/// not-checked runs keep exit 6, and conforming/informational writes exit 5.
#[cfg(target_os = "linux")]
#[test]
fn test_unwritable_stdout_checks_keep_verdict_exit_codes() {
    use std::process::Stdio;

    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    let diff_file = fixture.repo.path().join("change.diff");
    std::fs::write(
        &diff_file,
        "diff --git a/src/auth/tokens.rs b/src/auth/tokens.rs\n\
         --- a/src/auth/tokens.rs\n\
         +++ b/src/auth/tokens.rs\n\
         @@ -1 +1 @@\n\
         -fn sign() {}\n\
         +fn sign() { let _alg = \"HS256\"; }\n",
    )
    .unwrap();
    let empty_bin = tempfile::tempdir().unwrap();
    let repo_str = fixture.repo.path().to_str().unwrap();
    let diff_str = diff_file.to_str().unwrap();

    // 1. No runner on PATH -> not_checked keeps exit 6 on both `/dev/full` and closed pipe.
    for full_disk in [true, false] {
        for args in [
            vec![
                "impl-check",
                "--no-rank",
                "--repo",
                repo_str,
                "--diff-file",
                diff_str,
            ],
            vec![
                "impl-check",
                "--no-rank",
                "--json",
                "--repo",
                repo_str,
                "--diff-file",
                diff_str,
            ],
            vec![
                "plan-check",
                "--no-rank",
                "--repo",
                repo_str,
                "Sign access tokens with HS256 in src/auth/tokens.rs",
            ],
            vec![
                "plan-check",
                "--no-rank",
                "--json",
                "--repo",
                repo_str,
                "Sign access tokens with HS256 in src/auth/tokens.rs",
            ],
        ] {
            let out = std::process::Command::new(assert_cmd::cargo::cargo_bin!("actual"))
                .args(&args)
                .current_dir(fixture.repo.path())
                .env("ACTUAL_CONFIG_DIR", fixture.config_dir.path())
                .env("ACTUAL_NO_TELEMETRY", "1")
                .env("PATH", empty_bin.path())
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("OPENAI_API_KEY")
                .env_remove("CURSOR_API_KEY")
                .stdin(Stdio::null())
                .stdout(unwritable_stdout(full_disk))
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let case = format!("not_checked {args:?} full_disk={full_disk}: {stderr}");
            assert_eq!(out.status.code(), Some(6), "{case}");
            assert!(!stderr.contains("panicked"), "{case}");
            // The verdict wins the exit code, but a full disk still says so.
            assert_eq!(stderr.contains("the disk is full"), full_disk, "{case}");
        }
    }

    // 2. Conflict -> keeps exit 1 even when stdout cannot be written.
    judge_finds_r_a_001_violated(&fixture.fake_claude);
    for full_disk in [true, false] {
        for args in [
            vec![
                "impl-check",
                "--no-rank",
                "--runner",
                "claude-cli",
                "--repo",
                repo_str,
                "--diff-file",
                diff_str,
            ],
            vec![
                "plan-check",
                "--no-rank",
                "--runner",
                "claude-cli",
                "--repo",
                repo_str,
                "Sign access tokens with HS256 in src/auth/tokens.rs",
            ],
        ] {
            let out = std::process::Command::new(assert_cmd::cargo::cargo_bin!("actual"))
                .args(&args)
                .current_dir(fixture.repo.path())
                .env("ACTUAL_CONFIG_DIR", fixture.config_dir.path())
                .env("ACTUAL_NO_TELEMETRY", "1")
                .env("CLAUDE_BINARY", &fixture.fake_claude)
                .stdin(Stdio::null())
                .stdout(unwritable_stdout(full_disk))
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let case = format!("conflict {args:?} full_disk={full_disk}: {stderr}");
            assert_eq!(out.status.code(), Some(1), "{case}");
            assert!(!stderr.contains("panicked"), "{case}");
            assert_eq!(stderr.contains("the disk is full"), full_disk, "{case}");
        }
    }

    // An unreadable diff is not checked either: 6, and a full disk still says so.
    let unreadable = fixture.repo.path().join("unreadable.diff");
    std::fs::write(&unreadable, [0xff, 0xfe, 0x00]).unwrap();
    for full_disk in [true, false] {
        let out = std::process::Command::new(assert_cmd::cargo::cargo_bin!("actual"))
            .args([
                "impl-check",
                "--no-rank",
                "--json",
                "--repo",
                repo_str,
                "--diff-file",
                unreadable.to_str().unwrap(),
            ])
            .current_dir(fixture.repo.path())
            .env("ACTUAL_CONFIG_DIR", fixture.config_dir.path())
            .env("ACTUAL_NO_TELEMETRY", "1")
            .stdin(Stdio::null())
            .stdout(unwritable_stdout(full_disk))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let case = format!("diff_unreadable full_disk={full_disk}: {stderr}");
        assert_eq!(out.status.code(), Some(6), "{case}");
        assert!(!stderr.contains("panicked"), "{case}");
        assert_eq!(stderr.contains("the disk is full"), full_disk, "{case}");
    }

    // 3. Conforming / selection-only / session summary -> exits 5 on unwritable stdout.
    let conforming = r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"conforming","span":"RS256","reason":"uses RS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"conforming","span":"","reason":"no logging"}]}}"#;
    std::fs::write(
        &fixture.fake_claude,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{conforming}'\n"
        ),
    )
    .unwrap();
    for full_disk in [true, false] {
        for args in [
            vec![
                "impl-check",
                "--no-rank",
                "--runner",
                "claude-cli",
                "--repo",
                repo_str,
                "--diff-file",
                diff_str,
            ],
            vec![
                "plan-check",
                "--no-rank",
                "--runner",
                "claude-cli",
                "--repo",
                repo_str,
                "Sign access tokens with RS256 in src/auth/tokens.rs",
            ],
            vec![
                "session",
                "summary",
                "--session",
                "sess-unwritable-1",
                "--repo",
                repo_str,
                "--json",
            ],
        ] {
            let out = std::process::Command::new(assert_cmd::cargo::cargo_bin!("actual"))
                .args(&args)
                .current_dir(fixture.repo.path())
                .env("ACTUAL_CONFIG_DIR", fixture.config_dir.path())
                .env("ACTUAL_NO_TELEMETRY", "1")
                .env("CLAUDE_BINARY", &fixture.fake_claude)
                .stdin(Stdio::null())
                .stdout(unwritable_stdout(full_disk))
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let case = format!("exit5 {args:?} full_disk={full_disk}: {stderr}");
            assert_eq!(out.status.code(), Some(5), "{case}");
            assert!(!stderr.contains("panicked"), "{case}");
            if full_disk {
                assert!(
                    stderr.contains("couldn't write the output: the disk is full. Free up space"),
                    "{case}"
                );
            } else {
                assert!(!stderr.contains("Error"), "{case}");
            }
        }
    }
}

/// #1183 slice 2: `rules` subcommands exit 5 without panicking on unwritable
/// stdout, and `rules brief --claude-hook` only records a brief as delivered
/// after stdout accepts it so the next read still receives the brief.
#[cfg(target_os = "linux")]
#[test]
fn test_unwritable_stdout_rules_and_brief_record_after_write() {
    use std::io::Write;
    use std::process::Stdio;

    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    let target = fixture.repo.path().join("src/auth/tokens.rs");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, "pub fn sign() {}\n").unwrap();
    let repo_str = fixture.repo.path().to_str().unwrap();
    let file_str = target.to_str().unwrap();

    let eval_cases = fixture.repo.path().join("eval-cases.json");
    std::fs::write(&eval_cases, "[]\n").unwrap();
    let eval_str = eval_cases.to_str().unwrap();

    for full_disk in [true, false] {
        for args in [
            vec!["rules", "ls", repo_str],
            vec!["rules", "ls", "--json", repo_str],
            vec!["rules", "index", repo_str],
            vec!["rules", "select", "--repo", repo_str, "--file", file_str],
            vec!["rules", "eval", "--repo", repo_str, "--golden", eval_str],
            vec!["rules", "brief", "--repo", repo_str, "--file", file_str],
        ] {
            let out = std::process::Command::new(assert_cmd::cargo::cargo_bin!("actual"))
                .args(&args)
                .current_dir(fixture.repo.path())
                .env("ACTUAL_CONFIG_DIR", fixture.config_dir.path())
                .env("ACTUAL_NO_TELEMETRY", "1")
                .stdin(Stdio::null())
                .stdout(unwritable_stdout(full_disk))
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let case = format!("rules {args:?} full_disk={full_disk}: {stderr}");
            assert_eq!(out.status.code(), Some(5), "{case}");
            assert!(!stderr.contains("panicked"), "{case}");
            if full_disk {
                assert!(
                    stderr.contains("couldn't write the output: the disk is full. Free up space"),
                    "{case}"
                );
            } else {
                assert!(!stderr.contains("Error"), "{case}");
            }
        }
    }

    // Both `/dev/full` and a closed pipe must exit 5 AND not mark the
    // decision as already briefed, so a second run with working stdout
    // delivers it: `rules brief --claude-hook`, and `actual hook` for a host
    // and in the neutral form.
    let routes: [&[&str]; 3] = [
        &["rules", "brief", "--claude-hook", "--repo", repo_str],
        &["hook", "after_tool", "--host", "claude-code"],
        &["hook", "after_tool"],
    ];
    for (route, argv) in routes.iter().enumerate() {
        for (idx, full_disk) in [false, true].into_iter().enumerate() {
            let session = format!("sess-unwritable-brief-{route}-{idx}");
            let envelope = if argv.len() == 2 {
                serde_json::json!({"session_id": session, "cwd": repo_str,
                    "tool_kind": "read", "files": [file_str]})
            } else {
                serde_json::json!({"session_id": session, "cwd": repo_str,
                    "hook_event_name": "PostToolUse", "tool_name": "Read",
                    "tool_input": {"file_path": file_str}})
            }
            .to_string();
            let run = |stdout: Stdio| {
                let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin!("actual"))
                    .args(*argv)
                    .current_dir(fixture.repo.path())
                    .env("ACTUAL_CONFIG_DIR", fixture.config_dir.path())
                    .env("ACTUAL_NO_TELEMETRY", "1")
                    .env("ACTUAL_NO_UPDATE_CHECK", "1")
                    .stdin(Stdio::piped())
                    .stdout(stdout)
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(envelope.as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            };
            let case = format!("{argv:?} full_disk={full_disk}");

            let first = run(unwritable_stdout(full_disk));
            let first_stderr = String::from_utf8_lossy(&first.stderr);
            assert_eq!(first.status.code(), Some(5), "{case}: {first_stderr}");
            assert!(!first_stderr.contains("panicked"), "{case}: {first_stderr}");

            let second = run(Stdio::piped());
            let second_stdout = String::from_utf8_lossy(&second.stdout);
            let second_stderr = String::from_utf8_lossy(&second.stderr);
            assert!(second.status.success(), "{case}: {second_stderr}");
            assert!(
                second_stdout.contains("R-A-001"),
                "expected brief after unwritable stdout ({case}), got stdout={second_stdout:?} stderr={second_stderr:?}"
            );
        }
    }
}

/// A neutral host tells a check the person switched off from one that
/// couldn't run: both are unchecked, only the first is `off`.
#[test]
fn test_neutral_hook_switched_off_is_not_a_failure() {
    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    let repo = fixture.repo.path().to_str().unwrap();
    let file = fixture.repo.path().join("src/auth/tokens.rs");
    let file_str = file.to_str().unwrap().to_string();
    let answer = |kind: &str, env: &[(&str, &str)]| -> serde_json::Value {
        let tool = match kind {
            "before_tool" => serde_json::json!({"tool_kind": "edit", "files": [file_str]}),
            "after_tool" => serde_json::json!({"tool_kind": "read", "files": [file_str]}),
            _ => serde_json::json!({}),
        };
        let mut input = serde_json::json!({"session_id": "s-off", "cwd": repo});
        input
            .as_object_mut()
            .unwrap()
            .extend(tool.as_object().unwrap().clone());
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("actual"));
        cmd.args(["hook", kind])
            .current_dir(fixture.repo.path())
            .env("ACTUAL_CONFIG_DIR", fixture.config_dir.path())
            .env("ACTUAL_NO_TELEMETRY", "1")
            .env("ACTUAL_NO_UPDATE_CHECK", "1")
            .write_stdin(input.to_string());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    for kind in ["turn_start", "before_tool", "after_tool", "turn_end"] {
        let off = answer(kind, &[("ACTUAL_HOOKS", "off")]);
        assert_eq!(off["checked"], false, "{kind}: {off}");
        assert_eq!(off["off"], true, "{kind}: {off}");
    }
    let impl_off = answer("turn_end", &[("ACTUAL_IMPL_CHECK", "off")]);
    assert_eq!(impl_off["off"], true, "{impl_off}");
    // Briefing switched off is no check to miss: the read just isn't briefed.
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "pub fn sign() {}\n").unwrap();
    let unbriefed = answer("after_tool", &[("ACTUAL_RULES_BRIEF_READS", "off")]);
    assert_eq!(unbriefed["checked"], true, "{unbriefed}");
    assert!(unbriefed.get("context").is_none(), "{unbriefed}");
    let briefed = answer("after_tool", &[]);
    assert!(
        briefed["context"]
            .as_str()
            .is_some_and(|c| c.contains("R-A-001")),
        "{briefed}"
    );
    // On, with no runner to judge a changed file: unchecked, and not `off`,
    // though the host's own reply only says so in a notice.
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.email=a@b",
            "-c",
            "user.name=a",
            "commit",
            "-qm",
            "base",
        ],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(fixture.repo.path())
            .status()
            .unwrap()
            .success());
    }
    answer("turn_start", &[]);
    std::fs::write(&file, "pub fn sign() { todo!() }\n").unwrap();
    let on = answer("turn_end", &[("PATH", "/usr/bin:/bin")]);
    assert_eq!(on["checked"], false, "{on}");
    assert!(on.get("off").is_none(), "{on}");
    assert!(
        on["reason"].as_str().unwrap().contains("couldn't check"),
        "{on}"
    );
    // The same with a sessions folder that can't be written, so nothing on
    // disk says the round was unchecked.
    let sessions = fixture.config_dir.path().join("plan-check-sessions");
    std::fs::remove_dir_all(&sessions).unwrap();
    std::fs::write(&sessions, "not a folder").unwrap();
    let unwritable = answer("turn_end", &[("PATH", "/usr/bin:/bin")]);
    assert_eq!(unwritable["checked"], false, "{unwritable}");
    assert!(
        unwritable["reason"]
            .as_str()
            .unwrap()
            .contains("couldn't check"),
        "{unwritable}"
    );
}

/// `actual doctor` never prints a token that `url.<base>.insteadOf` adds to
/// a clean origin, as CI often configures (actual-plugin#237).
#[test]
fn test_doctor_hides_a_token_insteadof_adds_to_origin() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let gitconfig = home.path().join(".gitconfig");
    std::fs::write(
        &gitconfig,
        "[url \"https://x-access-token:ghp_CI999@github.com/\"]\n\tinsteadOf = https://github.com/\n",
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &["remote", "add", "origin", "https://github.com/acme/app.git"],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let output = cmd()
        .arg("doctor")
        .current_dir(repo.path())
        .env("HOME", home.path())
        .env("ACTUAL_CONFIG_DIR", home.path().join(".actualai/actual"))
        .env("GIT_CONFIG_GLOBAL", &gitconfig)
        .env("ACTUAL_NO_TELEMETRY", "1")
        .env("ACTUAL_NO_UPDATE_CHECK", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(
        text.contains("Origin: https://***@github.com/acme/app.git"),
        "{text}"
    );
    assert!(!text.contains("ghp_CI999") && !text.contains("x-access-token"));
}

/// The plugin's session start shows the telemetry notice once, as the
/// person's `systemMessage` on a `startup`, and records it only after the
/// reply is written: not on a resume, not in print mode, not with telemetry
/// off, and again after a reply that couldn't be written.
#[cfg(all(target_os = "linux", feature = "telemetry"))]
#[test]
fn test_hook_session_start_shows_the_telemetry_notice_once() {
    use std::io::Write;
    use std::process::Stdio;
    let fixture = GovernedPlanCheck::new("http://127.0.0.1:1");
    let config = fixture.config_dir.path();
    let notice_file = config.join("telemetry-notice");
    let _ = std::fs::remove_file(&notice_file);
    let run = |host: &str, source: &str, env: &[(&str, &str)], stdout: Stdio| {
        let envelope = serde_json::json!({"session_id": "s-notice", "cwd": fixture.repo.path(),
            "hook_event_name": "SessionStart", "source": source});
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin!("actual"));
        cmd.args(["hook", "session_start", "--host", host])
            .current_dir(fixture.repo.path())
            .env("ACTUAL_CONFIG_DIR", config)
            .env("ACTUAL_NO_UPDATE_CHECK", "1")
            .env("ACTUAL_ADR_REFRESH", "off")
            .env("ACTUAL_PRINT_MODE", "off")
            .env_remove("ACTUAL_NO_TELEMETRY")
            .env_remove("CI")
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(envelope.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let shown = |out: &std::process::Output| -> String {
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        value["systemMessage"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let notice = "Actual CLI includes free reports";

    for (source, env) in [
        ("resume", &[][..]),
        ("startup", &[("ACTUAL_PRINT_MODE", "on")][..]),
        ("startup", &[("ACTUAL_NO_TELEMETRY", "1")][..]),
    ] {
        let out = run("claude-code", source, env, Stdio::piped());
        assert!(!shown(&out).contains(notice), "{source} {env:?}: {out:?}");
        assert!(
            !notice_file.exists()
                || !std::fs::read_to_string(&notice_file)
                    .unwrap()
                    .contains("\"version\":1")
        );
    }

    let lost = run("claude-code", "startup", &[], unwritable_stdout(true));
    assert_eq!(lost.status.code(), Some(5), "{lost:?}");
    assert!(
        !config.join("telemetry-id").exists(),
        "a reply never written records nothing"
    );

    let codex = run("codex", "startup", &[], Stdio::piped());
    let text = shown(&codex);
    assert!(
        text.starts_with("Actual AI checks this repository's changes against its")
            && text.contains(&format!("\n\n{notice}")),
        "the notice follows Codex's own line: {text}"
    );
    assert!(
        config.join("telemetry-id").exists(),
        "recording it saves the id"
    );
    let again = run("claude-code", "startup", &[], Stdio::piped());
    assert!(!shown(&again).contains(notice), "shown once: {again:?}");
}
