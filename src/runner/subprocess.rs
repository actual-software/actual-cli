use std::path::PathBuf;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::error::ActualError;

/// Envelope returned by Claude Code when invoked with `--print`.
///
/// With `--output-format json` this is the only line on stdout.
/// With `--output-format stream-json` this is the final line (type = "result").
/// The actual structured output (matching `--json-schema`) is in `structured_output`.
#[derive(Deserialize)]
struct ClaudeEnvelope<T> {
    #[serde(rename = "type")]
    result_type: Option<String>,
    subtype: Option<String>,
    is_error: Option<bool>,
    structured_output: Option<T>,
    result: Option<String>,
}

/// Production implementation that spawns `claude --print` as a subprocess.
pub struct CliClaudeRunner {
    /// Path to the Claude CLI binary.
    binary_path: PathBuf,
    /// Maximum time to wait for subprocess completion.
    timeout: Duration,
}

impl CliClaudeRunner {
    pub fn new(binary_path: PathBuf, timeout: Duration) -> Self {
        Self {
            binary_path,
            timeout,
        }
    }
}

/// Convert an I/O error from subprocess operations into an `ActualError`.
fn io_err(context: &str, e: std::io::Error) -> ActualError {
    ActualError::RunnerFailed {
        message: format!("{context}: {e}"),
        stderr: String::new(),
    }
}

/// Build a human-readable error detail from a Claude Code error envelope.
///
/// Prefers the envelope's `result` field (Claude Code's own error message).
/// When that is absent, falls back to the first non-empty line of stderr
/// (which often contains diagnostics like quota errors, rate limits, or auth
/// failures).  If both are empty, synthesises a message from the `subtype`
/// field so the user sees something more actionable than "unknown error".
fn error_detail_from_envelope<T>(envelope: &ClaudeEnvelope<T>, stderr: &str) -> String {
    // 1. Prefer the explicit result text from the envelope.
    if let Some(ref result) = envelope.result {
        if !result.is_empty() {
            return result.clone();
        }
    }

    // 2. Fall back to the first meaningful stderr line.
    let stderr_first_line = stderr
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if !stderr_first_line.is_empty() {
        return stderr_first_line.to_string();
    }

    // 3. Synthesise from subtype so the message is at least somewhat descriptive.
    match envelope.subtype.as_deref() {
        Some("error_max_turns") => "hit the maximum number of turns".to_string(),
        Some(subtype) if !subtype.is_empty() => format!("{subtype} (no further details available)"),
        _ => "unknown error (no details in result or stderr)".to_string(),
    }
}

/// Resolve the result of a timeout-wrapped `wait_with_output` call.
///
/// Maps the three possible outcomes:
/// - `Ok(Ok(output))` — subprocess finished within the timeout
/// - `Ok(Err(e))` — subprocess I/O error (e.g., pipe failure during wait)
/// - `Err(_)` — timeout expired before subprocess finished
pub(crate) fn resolve_output(
    result: Result<Result<std::process::Output, std::io::Error>, tokio::time::error::Elapsed>,
    timeout: Duration,
) -> Result<std::process::Output, ActualError> {
    match result {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(io_err("Failed to wait for Claude Code", e)),
        Err(_) => Err(ActualError::RunnerTimeout {
            seconds: timeout.as_secs(),
        }),
    }
}

/// Environment variable set to `"1"` on every `claude` and `codex` subprocess this CLI
/// spawns, so actual-skill's hooks can recognize one and stay silent.
///
/// A backstop for `InvocationOptions::to_args`'s `disableAllHooks`: if that
/// setting ever fails to take effect (a Claude Code version that ignores it,
/// a managed policy that overrides it), the subprocess's own `Stop` hook would
/// otherwise rerun `actual impl-check`, which spawns another subprocess, and
/// recurse. `hooks/lib/bootstrap.sh`'s `inside_actual_subprocess` checks this
/// exact name and value.
pub(crate) const SUBPROCESS_MARKER_ENV: &str = "ACTUAL_CLI_SUBPROCESS";

/// Number of consecutive identical stderr lines that triggers
/// early abort. When a subprocess enters a pathological loop (e.g., credit
/// balance errors), it emits the same message over and over. Detecting the
/// repetition structurally avoids string-matching on specific error messages.
const REPETITIVE_LINE_THRESHOLD: usize = 3;

/// Keywords that indicate a credit/billing/quota problem. When a repeated
/// message contains any of these (case-insensitive), we classify it as
/// `CreditBalanceTooLow`. Otherwise, a repetitive loop is treated as a
/// generic subprocess failure.
const CREDIT_KEYWORDS: &[&str] = &[
    "credit",
    "balance",
    "billing",
    "quota",
    "rate limit",
    "rate_limit",
    "insufficient",
    "payment",
    "subscription",
];

/// Returns `true` if the message looks like a credit/billing/quota error.
fn looks_like_credit_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    CREDIT_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

/// Phrases that indicate Claude Code has hit a hard usage cap (as opposed to a
/// transient rate limit). When Claude Code emits one of these messages it will
/// go silent — it has exhausted the user's plan/daily limit and will not
/// produce any further output. Detecting the first occurrence lets the CLI
/// fast-fail instead of waiting for the hang timeout.
const HARD_RATE_LIMIT_PHRASES: &[&str] = &["hit your limit"];

/// Returns `true` if the message looks like a hard usage-cap exhaustion from
/// Claude Code (e.g. "You've hit your limit · resets Mar 14 at 2pm").
///
/// Unlike transient rate limits, these indicate the session cannot continue
/// until the cap resets, so the CLI should fast-fail rather than waiting for
/// the hang timeout.
fn looks_like_hard_rate_limit(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    HARD_RATE_LIMIT_PHRASES
        .iter()
        .any(|phrase| lower.contains(phrase))
}

/// Classify an error result from the Claude Code subprocess into a more
/// specific `ActualError` variant when possible.
///
/// When the subprocess entered a repetitive error loop (detected by
/// `repetitive_message` being `Some`), we check whether the repeated message
/// looks like a credit/billing error. Only messages containing credit-related
/// keywords are mapped to `CreditBalanceTooLow`; other repetitive loops
/// produce a generic `RunnerFailed` error.
fn classify_subprocess_error(
    subtype: Option<&str>,
    result_text: &str,
    stderr: &str,
    repetitive_message: Option<&str>,
) -> ActualError {
    // If we detected a repetitive loop or a hard rate-limit, check whether
    // the message is credit/billing-related before assuming it's a billing
    // problem.
    if let Some(repeated_msg) = repetitive_message {
        if looks_like_credit_error(repeated_msg) || looks_like_hard_rate_limit(repeated_msg) {
            return ActualError::CreditBalanceTooLow {
                message: repeated_msg.to_string(),
            };
        }
        // The subprocess was stuck in a loop but the message doesn't look
        // credit-related — surface it as a generic subprocess failure.
        return ActualError::RunnerFailed {
            message: format!("Claude Code entered a repetitive loop: {repeated_msg}"),
            stderr: stderr.to_string(),
        };
    }

    // Check for the error_max_turns subtype — this is always a generic error.
    if subtype == Some("error_max_turns") {
        return ActualError::RunnerFailed {
            message: format!("Claude Code returned an error: {result_text}"),
            stderr: stderr.to_string(),
        };
    }

    // Generic subprocess failure — covers `is_error == true` without a special
    // subtype as well as any other unexpected combination.
    ActualError::RunnerFailed {
        message: format!("Claude Code returned an error: {result_text}"),
        stderr: stderr.to_string(),
    }
}

/// Spawn the binary in streaming mode (`--output-format stream-json`), read
/// returning the final result while monitoring stderr for repeated errors.
async fn run_subprocess_streaming<T: DeserializeOwned>(
    binary_path: &std::path::Path,
    timeout: Duration,
    args: &[String],
    prompt: &str,
) -> Result<T, ActualError> {
    let mut cmd = Command::new(binary_path);
    cmd.arg("--print");
    cmd.args(args);
    cmd.kill_on_drop(true);
    cmd.env_remove("CLAUDECODE");
    cmd.env_remove("CLAUDE_CODE_ENTRYPOINT");
    cmd.env(SUBPROCESS_MARKER_ENV, "1");
    crate::runner::binary::pass_hook_oauth_token(&mut cmd);

    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    let mut child = crate::runner::util::spawn_with_etxtbsy_retry(|| cmd.spawn())
        .await
        .map_err(|e| io_err("Failed to spawn Claude Code", e))?;
    crate::runner::util::send_prompt(&mut child, prompt);

    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let repetitive_abort = std::sync::Arc::new(tokio::sync::Notify::new());
    // Stores the repeated message for error reporting.
    let repetitive_msg: std::sync::Arc<std::sync::Mutex<Option<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));

    let abort_for_stderr = repetitive_abort.clone();
    let msg_for_stderr = repetitive_msg.clone();
    let stderr_task: tokio::task::JoinHandle<Vec<u8>> = tokio::spawn(async move {
        let reader = BufReader::new(stderr);
        let mut lines = reader.lines();
        let mut all_bytes: Vec<u8> = Vec::new();
        let mut last_line: Option<String> = None;
        let mut repeat_count: usize = 0;
        while let Ok(Some(line)) = lines.next_line().await {
            // Track consecutive duplicates.
            let is_repeat = last_line.as_deref() == Some(&line);
            if is_repeat {
                repeat_count += 1;
            } else {
                repeat_count = 1;
                last_line = Some(line.clone());
            }

            all_bytes.extend_from_slice(line.as_bytes());
            all_bytes.push(b'\n');

            // Signal abort if we detect a pathological loop.
            if repeat_count >= REPETITIVE_LINE_THRESHOLD {
                *msg_for_stderr.lock().unwrap_or_else(|e| e.into_inner()) = last_line.clone();
                abort_for_stderr.notify_one();
                break;
            }
        }
        all_bytes
    });

    let find_result = async move {
        let reader = BufReader::new(stdout);
        let mut lines = reader.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(envelope) = serde_json::from_str::<ClaudeEnvelope<T>>(&line) {
                if envelope.result_type.as_deref() == Some("result") {
                    return Some(envelope);
                }
            }
        }
        None
    };

    // Race: result extraction vs timeout vs repetitive-abort.
    tokio::pin!(find_result);
    let result = tokio::select! {
        r = tokio::time::timeout(timeout, &mut find_result) => r,
        _ = repetitive_abort.notified() => {
            // Kill the child process immediately to stop the loop.
            let _ = child.kill().await;
            // The find_result future will end when stdout closes after kill.
            // We don't need its result — we already know this is a repetitive error.
            Ok(None)
        }
    };

    match result {
        Ok(Some(envelope)) => {
            let repeated = repetitive_msg
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if envelope.is_error == Some(true)
                || envelope.subtype.as_deref() == Some("error_max_turns")
            {
                let stderr_bytes = stderr_task.await.unwrap_or_default();
                let stderr_str = String::from_utf8_lossy(&stderr_bytes).to_string();
                let detail = error_detail_from_envelope(&envelope, &stderr_str);
                Err(classify_subprocess_error(
                    envelope.subtype.as_deref(),
                    &detail,
                    &stderr_str,
                    repeated.as_deref(),
                ))
            } else {
                // Await stderr_task so its channel sends complete before we return,
                // ensuring tests (and callers) see all stderr events.
                let _ = stderr_task.await;
                envelope
                    .structured_output
                    .ok_or_else(|| ActualError::RunnerFailed {
                        message: "Claude Code envelope missing structured_output field".to_string(),
                        stderr: String::new(),
                    })
            }
        }
        Ok(None) => {
            let stderr_bytes = stderr_task.await.unwrap_or_default();
            let stderr_str = String::from_utf8_lossy(&stderr_bytes).to_string();
            let repeated = repetitive_msg
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            Err(classify_subprocess_error(
                None,
                "Claude Code exited without producing a result",
                &stderr_str,
                repeated.as_deref(),
            ))
        }
        Err(_) => {
            let _ = stderr_task.await;
            Err(ActualError::RunnerTimeout {
                seconds: timeout.as_secs(),
            })
        }
    }
}

impl CliClaudeRunner {
    /// One structured invocation under `opts`, generic over what the schema
    /// describes.
    ///
    async fn run_structured<T: DeserializeOwned + Send>(
        &self,
        mut opts: crate::runner::options::InvocationOptions,
        prompt: &str,
        schema: &str,
        max_budget_usd: Option<f64>,
    ) -> Result<T, ActualError> {
        opts.json_schema = Some(schema.to_string());
        opts.max_budget_usd = max_budget_usd;

        let args = opts.to_args();
        run_subprocess_streaming(&self.binary_path, self.timeout, &args, prompt).await
    }
}

impl crate::runner::structured::StructuredRunner for CliClaudeRunner {
    async fn run_structured_json(
        &self,
        prompt: &str,
        schema: &str,
        model_override: Option<&str>,
        max_budget_usd: Option<f64>,
        tuning: crate::runner::structured::Tuning,
    ) -> Result<serde_json::Value, ActualError> {
        use crate::runner::options::InvocationOptions;

        let mut opts = InvocationOptions::for_selection(model_override);
        opts.effort = tuning.effort.map(str::to_string);
        opts.disable_thinking = tuning.disable_thinking;

        self.run_structured(opts, prompt, schema, max_budget_usd)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    #[derive(Deserialize, PartialEq, Debug)]
    struct TestOutput {
        name: String,
        count: u32,
    }

    /// Extract `RunnerFailed` fields from an `ActualError`, panicking on mismatch.
    #[rustfmt::skip]
    fn subprocess_failed(e: ActualError) -> (String, String) {
        let ActualError::RunnerFailed { message, stderr } = e else { unreachable!() };
        (message, stderr)
    }

    /// Extract `RunnerTimeout` seconds from an `ActualError`, panicking on mismatch.
    #[rustfmt::skip]
    fn timeout_seconds(e: ActualError) -> u64 {
        let ActualError::RunnerTimeout { seconds } = e else { unreachable!() };
        seconds
    }

    /// when `--output-format stream-json` is in effect.
    fn stream_result_line(structured_output: serde_json::Value) -> String {
        serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "structured_output": structured_output
        })
        .to_string()
    }

    ///
    /// The flags are asserted here because the profile is the security-relevant
    /// half: a ranker runs with permissions bypassed, so it must reach the
    /// subprocess with no tools.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_cli_runner_run_structured_json_uses_the_selection_profile() {
        use crate::runner::structured::StructuredRunner;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("captured-args.txt");
        let payload = serde_json::json!({
            "verdicts": [{"slug": "a-rule", "verdict": "governs", "reason": "because"}]
        });
        let script_content = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do echo \"$arg\" >> \"{}\"; done\necho '{}'\n",
            args_file.display(),
            stream_result_line(payload.clone())
        );
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(&script, script_content).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let value = CliClaudeRunner::new(script, Duration::from_secs(10))
            .run_structured_json(
                "rank these",
                r#"{"type":"object"}"#,
                None,
                None,
                crate::runner::structured::Tuning::default(),
            )
            .await
            .unwrap();
        assert_eq!(value, payload);

        let captured = std::fs::read_to_string(&args_file).unwrap();
        let args: Vec<&str> = captured.lines().collect();
        // The prompt goes on stdin, not in an argument.
        assert!(!args.contains(&"rank these"));
        assert!(args.contains(&r#"{"type":"object"}"#));
        // No tools: the ranker has everything it needs in the prompt. The
        // second turn only resends an answer the schema rejected.
        let turns = args.iter().position(|a| *a == "--max-turns").unwrap();
        assert_eq!(args[turns + 1], "2");
        let tools = args.iter().position(|a| *a == "--tools").unwrap();
        assert_eq!(args[tools + 1], "");
        assert!(!args.contains(&"--allowedTools"));
        // No effort override was passed, so the CLI's own default stands.
        assert!(!args.contains(&"--effort"));
    }

    /// An effort override reaches the subprocess as `--effort`, and a request
    /// to turn thinking off as `alwaysThinkingEnabled: false`. The first is
    /// what `rules::check`'s judge call relies on to stay inside
    /// `CHECK_BUDGET` (a 60-rule batch measured at over 90 seconds of
    /// extended-thinking tokens alone under the CLI's own default effort); the
    /// second is what keeps a stage-2 rank inside its deadline.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_cli_runner_run_structured_json_passes_effort_and_thinking() {
        use crate::runner::structured::StructuredRunner;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("captured-args.txt");
        let script_content = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do echo \"$arg\" >> \"{}\"; done\necho '{}'\n",
            args_file.display(),
            stream_result_line(serde_json::json!({"verdicts": []}))
        );
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(&script, script_content).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        CliClaudeRunner::new(script, Duration::from_secs(10))
            .run_structured_json(
                "check these",
                r#"{"type":"object"}"#,
                None,
                None,
                crate::runner::structured::Tuning {
                    effort: Some("low"),
                    disable_thinking: true,
                },
            )
            .await
            .unwrap();

        let captured = std::fs::read_to_string(&args_file).unwrap();
        let args: Vec<&str> = captured.lines().collect();
        let effort = args.iter().position(|a| *a == "--effort").unwrap();
        assert_eq!(args[effort + 1], "low");
        // Effort alone does not stop extended thinking, so the setting has to
        // reach the subprocess too.
        let settings = args.iter().position(|a| *a == "--settings").unwrap();
        let settings: serde_json::Value = serde_json::from_str(args[settings + 1]).unwrap();
        assert_eq!(settings["alwaysThinkingEnabled"], false);
    }

    /// A budget reaches the subprocess. This is the one backend that enforces
    /// it, so if the flag were dropped here nothing would cap a rank at all.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_cli_runner_run_structured_json_passes_a_budget() {
        use crate::runner::structured::StructuredRunner;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("captured-args.txt");
        let script_content = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do echo \"$arg\" >> \"{}\"; done\necho '{}'\n",
            args_file.display(),
            stream_result_line(serde_json::json!({"verdicts": []}))
        );
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(&script, script_content).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        CliClaudeRunner::new(script, Duration::from_secs(10))
            .run_structured_json(
                "rank these",
                r#"{"type":"object"}"#,
                Some("haiku"),
                Some(0.25),
                crate::runner::structured::Tuning::default(),
            )
            .await
            .unwrap();

        let captured = std::fs::read_to_string(&args_file).unwrap();
        let args: Vec<&str> = captured.lines().collect();
        let budget = args.iter().position(|a| *a == "--max-budget-usd").unwrap();
        assert_eq!(args[budget + 1], "0.25");
        let model = args.iter().position(|a| *a == "--model").unwrap();
        assert_eq!(args[model + 1], "haiku");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_cli_runner_run_structured_json_propagates_a_subprocess_failure() {
        use crate::runner::structured::StructuredRunner;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(&script, "#!/bin/sh\necho 'nope' >&2\nexit 3\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(CliClaudeRunner::new(script, Duration::from_secs(10))
            .run_structured_json(
                "rank these",
                r#"{"type":"object"}"#,
                None,
                None,
                crate::runner::structured::Tuning::default()
            )
            .await
            .is_err());
    }

    /// The marker keeps plugin hooks from recursively invoking the judge.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_marks_the_subprocess() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("captured-env.txt");
        let script = dir.path().join("fake-claude.sh");

        let output = stream_result_line(serde_json::json!({"ok": true}));
        let script_content = format!(
            "#!/bin/sh\nprintf '%s' \"${{{SUBPROCESS_MARKER_ENV}:-unset}}\" > \"{}\"\necho '{}'\n",
            env_file.display(),
            output
        );
        std::fs::write(&script, script_content).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let result: serde_json::Value =
            run_subprocess_streaming(&script, Duration::from_secs(10), &[], "")
                .await
                .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(
            std::fs::read_to_string(&env_file).unwrap(),
            "1",
            "missing {SUBPROCESS_MARKER_ENV}"
        );
    }

    /// Runs [`every_claude_spawn_gets_the_hook_session_token`] the way a Claude
    /// Code hook runs the CLI: a parent holding `CLAUDE_CODE_OAUTH_TOKEN`, named
    /// in `CLAUDE_PID`, starts this test binary without it.
    #[test]
    #[cfg(target_os = "linux")]
    fn test_claude_spawns_get_the_token_claude_code_withholds_from_hooks() {
        // Without the marker the child test checks nothing, so `--ignored` runs pass.
        every_claude_spawn_gets_the_hook_session_token();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(r#"env -u CLAUDE_CODE_OAUTH_TOKEN CLAUDE_PID=$$ "$0" "$@"; exit $?"#)
            .arg(std::env::current_exe().unwrap())
            .args([
                "runner::subprocess::tests::every_claude_spawn_gets_the_hook_session_token",
                "--exact",
                "--ignored",
            ])
            .env("CLAUDE_CODE_OAUTH_TOKEN", "fake-hook-session-token")
            .env("ACTUAL_TEST_HOOK_TOKEN_CHILD", "1")
            .env_remove("GITHUB_ACTIONS")
            .env_remove("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{stderr}"
        );
    }

    #[test]
    #[ignore = "run by test_claude_spawns_get_the_token_claude_code_withholds_from_hooks"]
    #[cfg(target_os = "linux")]
    fn every_claude_spawn_gets_the_hook_session_token() {
        use std::os::unix::fs::PermissionsExt;
        // Only under its parent test, which sets up the hook's process tree.
        if std::env::var_os("ACTUAL_TEST_HOOK_TOKEN_CHILD").is_some() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("calls.log");
            let script = dir.path().join("fake-claude.sh");
            // Logs each call's arguments and token. `auth status --json` fails as
            // an older claude does, so each probe's fallback spawn runs too.
            let write_script = |stdout: &str| {
                let content = format!(
                    "#!/bin/sh\necho \"$*:${{CLAUDE_CODE_OAUTH_TOKEN:-none}}\" >> \"{}\"\n\
                     if [ \"$3\" = --json ]; then echo 'unknown option --json' >&2; exit 1; fi\n\
                     echo '{stdout}'\n",
                    log.display()
                );
                std::fs::write(&script, content).unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            let timeout = Duration::from_secs(10);
            let rt = tokio::runtime::Runtime::new().unwrap();

            write_script(&stream_result_line(serde_json::json!({"ok": true})));
            let _: serde_json::Value = rt
                .block_on(run_subprocess_streaming(&script, timeout, &[], ""))
                .unwrap();
            write_script(r#"{"loggedIn":true}"#);
            crate::runner::probe::probe_claude_auth(&script, timeout).unwrap();
            crate::cli::commands::auth::check_auth_with_timeout(&script, timeout).unwrap();

            let calls = std::fs::read_to_string(&log).unwrap();
            let tokens: Vec<_> = calls.lines().map(|l| l.rsplit(':').next()).collect();
            assert_eq!(tokens, [Some("fake-hook-session-token"); 5], "{calls}");
            assert!(std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_none());
        }
    }

    #[test]
    fn test_io_err_produces_subprocess_failed() {
        let error = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe broke");
        let (message, stderr) = subprocess_failed(io_err("Failed to wait for Claude Code", error));
        assert!(message.contains("Failed to wait for Claude Code"));
        assert!(message.contains("pipe broke"));
        assert!(stderr.is_empty());
    }

    #[test]
    fn test_resolve_output_success() {
        // Use a real subprocess to get a valid Output with a real ExitStatus
        let output = std::process::Command::new("echo")
            .arg("hello")
            .output()
            .unwrap();
        let result = resolve_output(Ok(Ok(output)), Duration::from_secs(30));
        let output = result.unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("hello"));
    }

    #[test]
    fn test_resolve_output_io_error() {
        let io_error = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe broke");
        let result = resolve_output(Ok(Err(io_error)), Duration::from_secs(30));
        let (message, stderr) = subprocess_failed(result.unwrap_err());
        assert!(message.contains("Failed to wait for Claude Code"));
        assert!(message.contains("pipe broke"));
        assert!(stderr.is_empty());
    }

    #[tokio::test]
    async fn test_resolve_output_timeout() {
        // Create a real Elapsed error by timing out
        let elapsed = tokio::time::timeout(
            Duration::from_nanos(1),
            tokio::time::sleep(Duration::from_secs(1)),
        )
        .await
        .unwrap_err();
        let result = resolve_output(Err(elapsed), Duration::from_secs(30));
        assert_eq!(timeout_seconds(result.unwrap_err()), 30);
    }

    #[test]
    fn test_error_detail_prefers_result_field() {
        let json = serde_json::json!({
            "type": "result",
            "subtype": "error",
            "is_error": true,
            "result": "Rate limit exceeded",
            "structured_output": null
        });
        let envelope: ClaudeEnvelope<TestOutput> = serde_json::from_value(json).unwrap();
        let detail = error_detail_from_envelope(&envelope, "some stderr noise");
        assert_eq!(detail, "Rate limit exceeded");
    }

    #[test]
    fn test_error_detail_falls_back_to_stderr_when_result_null() {
        let json = serde_json::json!({
            "type": "result",
            "subtype": "error",
            "is_error": true,
            "result": null,
            "structured_output": null
        });
        let envelope: ClaudeEnvelope<TestOutput> = serde_json::from_value(json).unwrap();
        let detail = error_detail_from_envelope(&envelope, "Error: quota exceeded\n");
        assert_eq!(detail, "Error: quota exceeded");
    }

    #[test]
    fn test_error_detail_falls_back_to_stderr_when_result_absent() {
        let json = serde_json::json!({
            "type": "result",
            "subtype": "error",
            "is_error": true,
            "structured_output": null
        });
        let envelope: ClaudeEnvelope<TestOutput> = serde_json::from_value(json).unwrap();
        let detail = error_detail_from_envelope(&envelope, "\n  Auth failure: invalid token\n");
        assert_eq!(detail, "Auth failure: invalid token");
    }

    #[test]
    fn test_error_detail_falls_back_to_subtype_when_no_result_or_stderr() {
        let json = serde_json::json!({
            "type": "result",
            "subtype": "error",
            "is_error": true,
            "result": null,
            "structured_output": null
        });
        let envelope: ClaudeEnvelope<TestOutput> = serde_json::from_value(json).unwrap();
        let detail = error_detail_from_envelope(&envelope, "");
        assert_eq!(detail, "error (no further details available)");
    }

    #[test]
    fn test_error_detail_max_turns_subtype_without_result() {
        let json = serde_json::json!({
            "type": "result",
            "subtype": "error_max_turns",
            "is_error": false,
            "result": null,
            "structured_output": null
        });
        let envelope: ClaudeEnvelope<TestOutput> = serde_json::from_value(json).unwrap();
        let detail = error_detail_from_envelope(&envelope, "");
        assert_eq!(detail, "hit the maximum number of turns");
    }

    #[test]
    fn test_error_detail_completely_empty() {
        let json = serde_json::json!({
            "type": "result",
            "is_error": true,
            "structured_output": null
        });
        let envelope: ClaudeEnvelope<TestOutput> = serde_json::from_value(json).unwrap();
        let detail = error_detail_from_envelope(&envelope, "");
        assert_eq!(detail, "unknown error (no details in result or stderr)");
    }

    #[test]
    fn test_error_detail_empty_result_string_falls_through() {
        let json = serde_json::json!({
            "type": "result",
            "subtype": "error",
            "is_error": true,
            "result": "",
            "structured_output": null
        });
        let envelope: ClaudeEnvelope<TestOutput> = serde_json::from_value(json).unwrap();
        let detail = error_detail_from_envelope(&envelope, "stderr: something");
        assert_eq!(detail, "stderr: something");
    }
    // ── run_subprocess_streaming tests ──

    /// Verify that run_subprocess_streaming returns an error when the subprocess
    /// exits without emitting any result event.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_run_subprocess_streaming_no_result_event() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-claude.sh");
        // Outputs something but no result event, and exits without reading a
        // prompt larger than the pipe's buffer: the child's failure is what is
        // reported, not the broken pipe.
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'hello world'\necho boom >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let prompt = "x".repeat(200_000);
        let result: Result<serde_json::Value, _> =
            run_subprocess_streaming(&script, Duration::from_secs(5), &[], &prompt).await;
        let (message, stderr) = subprocess_failed(result.unwrap_err());
        assert!(
            message.contains("exited without producing a result"),
            "unexpected message: {message}"
        );
        assert!(stderr.contains("boom"), "stderr: {stderr}");
        assert!(!message.to_lowercase().contains("pipe"), "{message}");
    }

    /// Verify that run_subprocess_streaming times out correctly.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_run_subprocess_streaming_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 10\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A prompt larger than the pipe's buffer, which the child never reads,
        // must not hold the call past its timeout.
        let prompt = "x".repeat(200_000);
        let result: Result<serde_json::Value, _> =
            run_subprocess_streaming(&script, Duration::from_millis(100), &[], &prompt).await;
        assert_eq!(timeout_seconds(result.unwrap_err()), 0);
    }

    /// Verify that run_subprocess_streaming returns an error for error result events.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_run_subprocess_streaming_error_result() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-claude.sh");
        let error_line = serde_json::json!({
            "type": "result",
            "subtype": "error",
            "is_error": true,
            "result": "Something went wrong",
            "structured_output": null
        })
        .to_string();
        std::fs::write(&script, format!("#!/bin/sh\necho '{}'\n", error_line)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let result: Result<serde_json::Value, _> =
            run_subprocess_streaming(&script, Duration::from_secs(5), &[], "").await;
        let (message, _) = subprocess_failed(result.unwrap_err());
        assert!(message.contains("returned an error"));
        assert!(message.contains("Something went wrong"));
    }

    /// Verify that run_subprocess_streaming returns an error when the result event
    /// has no structured_output field.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_run_subprocess_streaming_missing_structured_output() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-claude.sh");
        // Emit a success result envelope but with null structured_output
        let result_line = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "",
            "structured_output": null
        })
        .to_string();
        std::fs::write(&script, format!("#!/bin/sh\necho '{}'\n", result_line)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let result: Result<serde_json::Value, _> =
            run_subprocess_streaming(&script, Duration::from_secs(5), &[], "").await;
        let (message, _) = subprocess_failed(result.unwrap_err());
        assert!(message.contains("missing structured_output"));
    }

    // ── repetitive output detection tests ──

    /// Verify that repetitive stderr lines trigger early abort and return
    /// `CreditBalanceTooLow`. The subprocess emits the same stderr message
    /// REPETITIVE_LINE_THRESHOLD+ times.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_run_subprocess_streaming_repetitive_stderr_aborts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-claude.sh");
        // Emit the same stderr line many times, then sleep (simulating a stuck process).
        // The repetitive detection should kill it before the sleep completes.
        let repeat_count = REPETITIVE_LINE_THRESHOLD + 5;
        let mut script_content = "#!/bin/sh\n".to_string();
        for _ in 0..repeat_count {
            script_content.push_str("echo 'Credit balance is too low' >&2\n");
        }
        script_content.push_str("sleep 30\n"); // would timeout without early abort
        std::fs::write(&script, script_content).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let result: Result<serde_json::Value, _> =
            run_subprocess_streaming(&script, Duration::from_secs(10), &[], "").await;

        let err = result.unwrap_err();
        assert!(
            matches!(err, ActualError::CreditBalanceTooLow { .. }),
            "expected CreditBalanceTooLow, got: {err:?}"
        );
    }

    /// Verify that the `classify_subprocess_error` function correctly maps
    /// a repetitive message to `CreditBalanceTooLow`.
    #[test]
    fn test_classify_subprocess_error_with_repetitive_msg() {
        let err = classify_subprocess_error(
            Some("error"),
            "error detail",
            "",
            Some("Credit balance is too low"),
        );
        assert!(
            matches!(err, ActualError::CreditBalanceTooLow { .. }),
            "expected CreditBalanceTooLow, got: {err:?}"
        );
    }

    /// Verify that without a repetitive message, `classify_subprocess_error`
    /// returns `RunnerFailed`.
    #[test]
    fn test_classify_subprocess_error_without_repetitive_msg() {
        let err =
            classify_subprocess_error(Some("error"), "Something went wrong", "stderr output", None);
        assert!(
            matches!(err, ActualError::RunnerFailed { .. }),
            "expected RunnerFailed, got: {err:?}"
        );
    }

    /// Verify that `error_max_turns` subtype always maps to `RunnerFailed`
    /// even with a repetitive message.
    #[test]
    fn test_classify_subprocess_error_max_turns_not_credit() {
        // error_max_turns should NOT map to CreditBalanceTooLow.
        let err = classify_subprocess_error(Some("error_max_turns"), "Hit max turns", "", None);
        assert!(
            matches!(err, ActualError::RunnerFailed { .. }),
            "expected RunnerFailed for error_max_turns, got: {err:?}"
        );
    }

    /// A repetitive message that does NOT look like a credit error should
    /// produce `RunnerFailed`, not `CreditBalanceTooLow`.
    #[test]
    fn test_classify_subprocess_error_non_credit_repetitive_msg() {
        let err =
            classify_subprocess_error(Some("error"), "error detail", "", Some("StructuredOutput"));
        assert!(
            matches!(err, ActualError::RunnerFailed { .. }),
            "expected RunnerFailed for non-credit repetitive msg, got: {err:?}"
        );
        // Verify the error message includes the repeated message.
        let msg = err.to_string();
        assert!(
            msg.contains("StructuredOutput"),
            "expected repeated msg in error: {msg}"
        );
        assert!(
            msg.contains("repetitive loop"),
            "expected 'repetitive loop' in error: {msg}"
        );
    }

    // ── looks_like_credit_error tests ──

    #[test]
    fn test_looks_like_credit_error_positive() {
        assert!(looks_like_credit_error("Credit balance is too low"));
        assert!(looks_like_credit_error("Insufficient credits remaining"));
        assert!(looks_like_credit_error("Rate limit exceeded"));
        assert!(looks_like_credit_error("rate_limit_error"));
        assert!(looks_like_credit_error("Please update your billing info"));
        assert!(looks_like_credit_error("Payment required"));
        assert!(looks_like_credit_error("Your subscription has expired"));
        assert!(looks_like_credit_error("QUOTA exceeded for model"));
    }

    #[test]
    fn test_looks_like_credit_error_negative() {
        assert!(!looks_like_credit_error("StructuredOutput"));
        assert!(!looks_like_credit_error("Read src/main.rs"));
        assert!(!looks_like_credit_error("Something went wrong"));
        assert!(!looks_like_credit_error("timeout"));
        assert!(!looks_like_credit_error(""));
    }

    // ── looks_like_hard_rate_limit tests ──

    #[test]
    fn test_looks_like_hard_rate_limit_positive() {
        // Exact phrasing from the issue report.
        assert!(looks_like_hard_rate_limit(
            "You've hit your limit · resets Mar 14 at 2pm (America/Los_Angeles)"
        ));
        // Case-insensitive variants.
        assert!(looks_like_hard_rate_limit("HIT YOUR LIMIT"));
        assert!(looks_like_hard_rate_limit("you've hit your limit"));
    }

    #[test]
    fn test_looks_like_hard_rate_limit_negative() {
        assert!(!looks_like_hard_rate_limit("Credit balance is too low"));
        assert!(!looks_like_hard_rate_limit("Rate limit exceeded"));
        assert!(!looks_like_hard_rate_limit("StructuredOutput"));
        assert!(!looks_like_hard_rate_limit("Read src/main.rs"));
        assert!(!looks_like_hard_rate_limit("Something went wrong"));
        assert!(!looks_like_hard_rate_limit(""));
    }

    /// `classify_subprocess_error` should map a hard rate-limit message to
    /// `CreditBalanceTooLow` even though it does not match `CREDIT_KEYWORDS`.
    #[test]
    fn test_classify_subprocess_error_hard_rate_limit_msg() {
        let msg = "You've hit your limit · resets Mar 14 at 2pm (America/Los_Angeles)";
        let err = classify_subprocess_error(None, "", "", Some(msg));
        assert!(
            matches!(err, ActualError::CreditBalanceTooLow { .. }),
            "expected CreditBalanceTooLow for hard rate-limit msg, got: {err:?}"
        );
    }
}
