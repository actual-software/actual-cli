//! Resolving a runner for stage-2 rule selection.
//!
//! # Design
//!
//! `sync_wiring` builds a runner and monomorphizes the whole pipeline behind
//! it, one branch per backend, because tailoring either runs or fails. Stage 2
//! cannot work that way: an unavailable runner is a normal outcome there, and
//! the caller has to carry on with the stage-1 answer. So the five runners are
//! wrapped in one enum and the choice becomes a value rather than a branch.
//!
//! The enum exists because [`StructuredRunner`] returns an `impl Future` and is
//! therefore not object-safe — `Box<dyn StructuredRunner>` will not compile.
//! Dispatching by hand across five variants is the cost of keeping the trait's
//! futures unboxed on the tailoring path, which is the hot one.
//!
//! Nothing here returns an error for a missing runner. [`resolve`] hands back
//! the human-readable reason instead, and the caller records it as the reason
//! stage 2 did not run.

use std::time::Duration;

use crate::cli::args::RunnerChoice;
use crate::config::types::{Config, DEFAULT_MODEL, DEFAULT_OPENAI_MODEL, DEFAULT_TIMEOUT_SECS};
use crate::error::ActualError;
use crate::runner::anthropic_api::{AnthropicApiRunner, DEFAULT_MAX_TOKENS};
use crate::runner::binary::find_claude_binary;
use crate::runner::codex_cli::{find_codex_binary, CodexCliRunner};
use crate::runner::cursor_cli::{find_cursor_binary, CursorCliRunner};
use crate::runner::openai_api::OpenAiApiRunner;
use crate::runner::probe::{
    is_anthropic_available, is_claude_available, is_codex_available, is_cursor_available,
    is_openai_available,
};
use crate::runner::structured::{StructuredRunner, Tuning};
use crate::runner::subprocess::CliClaudeRunner;

/// How long a runner may stay **silent** during a rank before it is abandoned.
///
/// This is an inactivity timer, not a bound on the call: a runner resets it on
/// every streamed event, so a backend that keeps talking is never cut off by
/// it. A measured `claude-cli` rank ran 218 seconds under this 60-second value.
/// The bound on the whole call is
/// [`RANK_BUDGET`](crate::rules::scope::rank::RANK_BUDGET), which is wall clock
/// and is what the "interactive turn" claim rests on.
///
/// Two limits rather than one because they catch different failures: a backend
/// that has hung answers to this one, and a backend that is merely slow answers
/// to the deadline. It is set far below the tailoring timeout, which is
/// measured in minutes, because a selection that stalls should degrade to the
/// prefilter rather than hold the turn open.
pub const RANK_TIMEOUT_SECS: u64 = 60;

/// The model a stage-2 rank uses on `claude-cli` and `anthropic-api` when
/// neither `--model` nor the config names one.
///
/// Measured on stage-2 ranks over 25 merged pull requests: this model scored
/// the 30 candidates in about 4 seconds, and picked governing rules as well as
/// any model tried.
pub const RANK_CLAUDE_MODEL: &str = "claude-sonnet-5-5";

/// The model a stage-2 rank uses on `codex-cli` when neither `--model` nor the
/// config names one.
///
/// Without it Codex uses the model in the user's own config, whatever its
/// speed. On the same measurement this model, at low effort, took about 6.5
/// seconds and picked governing rules as well as the Claude default.
pub const RANK_CODEX_MODEL: &str = "gpt-6.2-sol";

/// The model each backend falls back to when neither the caller nor the
/// config names one. Only the backends a call has its own default for are
/// listed; the others keep theirs.
#[derive(Debug, Clone, Copy)]
struct ModelDefaults {
    /// For `claude-cli`.
    claude: &'static str,
    /// For `anthropic-api`.
    anthropic: &'static str,
    /// For `codex-cli`. `None` lets Codex choose.
    codex: Option<&'static str>,
}

/// What every call but a rank falls back to.
const GENERAL_MODELS: ModelDefaults = ModelDefaults {
    claude: DEFAULT_MODEL,
    anthropic: DEFAULT_MODEL,
    codex: None,
};

/// What a stage-2 rank falls back to.
const RANK_MODELS: ModelDefaults = ModelDefaults {
    claude: RANK_CLAUDE_MODEL,
    anthropic: RANK_CLAUDE_MODEL,
    codex: Some(RANK_CODEX_MODEL),
};

/// The model the conformance judge behind `plan-check` and `impl-check` uses
/// on `claude-cli` when neither `--model` nor the config names one.
///
/// `claude-sonnet-4-6` often sent the judge's answer as JSON that did not
/// parse when it quoted code full of quotes, backslashes or a closing `);`,
/// and the check then did not run. This model's answer follows the schema's
/// field order, as a schema-constrained answer does, and parsed every time it
/// was measured, on those same quotes.
pub const JUDGE_CLAUDE_MODEL: &str = "claude-sonnet-5-5";

/// What the conformance judge falls back to. anthropic-api keeps
/// [`DEFAULT_MODEL`]: its runner forces the answer tool with `tool_choice`,
/// which Anthropic documents Sonnet 5.5 as rejecting with a 400. Codex keeps
/// its own choice.
const JUDGE_MODELS: ModelDefaults = ModelDefaults {
    claude: JUDGE_CLAUDE_MODEL,
    anthropic: DEFAULT_MODEL,
    codex: None,
};

/// One of the five backends, chosen at run time.
pub enum SelectionRunner {
    ClaudeCli(CliClaudeRunner),
    AnthropicApi(AnthropicApiRunner),
    OpenAiApi(OpenAiApiRunner),
    CodexCli(CodexCliRunner),
    CursorCli(CursorCliRunner),
}

impl StructuredRunner for SelectionRunner {
    async fn run_structured_json(
        &self,
        prompt: &str,
        schema: &str,
        model_override: Option<&str>,
        max_budget_usd: Option<f64>,
        tuning: Tuning,
    ) -> Result<serde_json::Value, ActualError> {
        match self {
            SelectionRunner::ClaudeCli(r) => {
                r.run_structured_json(prompt, schema, model_override, max_budget_usd, tuning)
                    .await
            }
            SelectionRunner::AnthropicApi(r) => {
                r.run_structured_json(prompt, schema, model_override, max_budget_usd, tuning)
                    .await
            }
            SelectionRunner::OpenAiApi(r) => {
                r.run_structured_json(prompt, schema, model_override, max_budget_usd, tuning)
                    .await
            }
            SelectionRunner::CodexCli(r) => {
                r.run_structured_json(prompt, schema, model_override, max_budget_usd, tuning)
                    .await
            }
            SelectionRunner::CursorCli(r) => {
                r.run_structured_json(prompt, schema, model_override, max_budget_usd, tuning)
                    .await
            }
        }
    }
}

impl std::fmt::Debug for SelectionRunner {
    /// Names the backend and nothing else: every variant holds a resolved API
    /// key, and a derived `Debug` would put it in any log line that formats a
    /// resolution failure.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            SelectionRunner::ClaudeCli(_) => "claude-cli",
            SelectionRunner::AnthropicApi(_) => "anthropic-api",
            SelectionRunner::OpenAiApi(_) => "openai-api",
            SelectionRunner::CodexCli(_) => "codex-cli",
            SelectionRunner::CursorCli(_) => "cursor-cli",
        };
        write!(f, "SelectionRunner({name})")
    }
}

/// A resolved runner, and what to call it in the output.
#[derive(Debug)]
pub struct ResolvedRunner {
    pub runner: SelectionRunner,
    pub choice: RunnerChoice,
    /// The model the runner will use, for display. `None` when the backend
    /// picks its own default.
    pub model: Option<String>,
    /// The spending cap for one rank, inherited from `max_budget_usd` in the
    /// config so a selection cannot outspend what tailoring is allowed.
    ///
    /// **Only the Claude CLI enforces this.** The other four backends take the
    /// value and drop it, because their APIs offer no per-request cap. It is
    /// therefore a real bound on one runner and a no-op on the rest, which is
    /// worth knowing before treating it as a spend control.
    pub max_budget_usd: Option<f64>,
}

impl ResolvedRunner {
    /// `claude-cli (sonnet)`, or `codex-cli` when the backend chooses.
    pub fn label(&self) -> String {
        match &self.model {
            Some(model) => format!("{} ({model})", self.choice.display_name()),
            None => self.choice.display_name().to_string(),
        }
    }
}

/// Where a candidate list came from, so a failure can say why nothing else was
/// tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// `--runner` named a backend for this run.
    Flag,
    /// `runner:` in the config pins one. Invisible at the call site, which is
    /// why a failure has to name it.
    Config,
    /// Derived from a model name: an ordered list, not a pin.
    Model,
    /// Nothing was expressed, so the default order.
    Default,
}

/// Which runners to try, in order.
///
/// Fallback happens where the caller expressed a preference loosely, and not
/// where they expressed it precisely. A model name is loose, so it yields an
/// ordered list of backends that can serve it. `--runner` and the config's
/// `runner:` name a backend outright, so each is the whole list: asking for a
/// backend that is not there should say so rather than silently succeeding with
/// another one, which would also mean stage 2 ran on a different model than the
/// caller asked for.
///
/// Treating `runner:` as a pin is what `actual adr-bot` already does — it uses
/// the configured runner as-is and only auto-detects when neither the flag nor
/// the config field is set. One config key has to mean one thing in both
/// commands; a `rules select` that quietly fell back would disagree with an
/// `adr-bot` that failed, from the same line of YAML on the same machine.
fn candidates(
    explicit: Option<&RunnerChoice>,
    model: Option<&str>,
    cfg: &Config,
    defaults: &[RunnerChoice],
) -> (Vec<RunnerChoice>, Origin) {
    use clap::ValueEnum as _;

    if let Some(choice) = explicit {
        return (vec![choice.clone()], Origin::Flag);
    }
    if let Some(configured) = cfg
        .runner
        .as_deref()
        .and_then(|name| RunnerChoice::from_str(name, true).ok())
    {
        return (vec![configured], Origin::Config);
    }
    if let Some(model) = model {
        return (
            crate::cli::args::runner_candidates(&model.to_ascii_lowercase()),
            Origin::Model,
        );
    }
    (defaults.to_vec(), Origin::Default)
}

/// The runners tried, in order, when nothing names one: no `--runner`, no
/// configured `runner:` and no model.
pub const DEFAULT_RUNNERS: &[RunnerChoice] = &[RunnerChoice::ClaudeCli, RunnerChoice::AnthropicApi];

/// [`DEFAULT_RUNNERS`] for a check running inside Codex. A Codex user has the
/// `codex` CLI and may have nothing from Anthropic, so the OpenAI backends
/// come first; the Anthropic ones follow, so a machine with both still judges.
pub const CODEX_DEFAULT_RUNNERS: &[RunnerChoice] = &[
    RunnerChoice::CodexCli,
    RunnerChoice::OpenAiApi,
    RunnerChoice::ClaudeCli,
    RunnerChoice::AnthropicApi,
];

/// The runner a check run from a terminal would judge with, when it differs
/// from `used`: what a Codex hook's reply warns about, since a hook there tries
/// [`CODEX_DEFAULT_RUNNERS`] and a terminal tries [`DEFAULT_RUNNERS`].
///
/// `None` when a flag, a configured `runner:` or a model decides the runner,
/// since those decide it the same way in both places. Decided without starting
/// a process, so it costs a hook no time: an installed `claude` counts even
/// when it is signed out, and the reply words the warning as a possibility.
pub fn terminal_choice(
    used: &RunnerChoice,
    explicit: Option<&RunnerChoice>,
    model: Option<&str>,
    cfg: &Config,
) -> Option<RunnerChoice> {
    let (choices, origin) = candidates(
        explicit,
        model.or(cfg.model.as_deref()),
        cfg,
        DEFAULT_RUNNERS,
    );
    if origin != Origin::Default {
        return None;
    }
    // `claude auth status` would start a process, so finding `claude` is
    // enough; the other backends' probes read only keys and files.
    let terminal = choices.into_iter().find(|choice| match choice {
        RunnerChoice::ClaudeCli => find_claude_binary().is_ok(),
        other => probe(other, cfg).is_ok(),
    })?;
    (terminal != *used).then_some(terminal)
}

/// Is this backend usable right now?
fn probe(choice: &RunnerChoice, cfg: &Config) -> Result<(), String> {
    match choice {
        RunnerChoice::ClaudeCli => is_claude_available(),
        RunnerChoice::AnthropicApi => is_anthropic_available(cfg.anthropic_api_key.as_deref()),
        RunnerChoice::OpenAiApi => is_openai_available(cfg.openai_api_key.as_deref()),
        RunnerChoice::CodexCli => is_codex_available(cfg.openai_api_key.as_deref()),
        RunnerChoice::CursorCli => is_cursor_available(cfg.cursor_api_key.as_deref()),
    }
}

/// Build the runner for `choice`, assuming it has already probed clean.
fn build(
    choice: &RunnerChoice,
    model: Option<&str>,
    cfg: &Config,
    timeout: Duration,
    defaults: &ModelDefaults,
) -> Result<ResolvedRunner, String> {
    let configured = model.or(cfg.model.as_deref());
    let make = |runner, model: Option<String>| ResolvedRunner {
        runner,
        choice: choice.clone(),
        model,
        max_budget_usd: cfg.max_budget_usd,
    };

    match choice {
        RunnerChoice::ClaudeCli => {
            let binary = find_claude_binary().map_err(|e| e.to_string())?;
            let model = configured.unwrap_or(defaults.claude).to_string();
            Ok(make(
                SelectionRunner::ClaudeCli(CliClaudeRunner::new(binary, timeout)),
                Some(model),
            ))
        }
        RunnerChoice::AnthropicApi => {
            let key = api_key("ANTHROPIC_API_KEY", cfg.anthropic_api_key.as_deref())?;
            let model = configured.unwrap_or(defaults.anthropic).to_string();
            let runner = AnthropicApiRunner::with_max_tokens(
                key,
                model.clone(),
                timeout,
                cfg.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            )
            .map_err(|e| e.to_string())?;
            Ok(make(SelectionRunner::AnthropicApi(runner), Some(model)))
        }
        RunnerChoice::OpenAiApi => {
            let key = api_key("OPENAI_API_KEY", cfg.openai_api_key.as_deref())?;
            let model = configured.unwrap_or(DEFAULT_OPENAI_MODEL).to_string();
            let runner =
                OpenAiApiRunner::new(key, model.clone(), timeout).map_err(|e| e.to_string())?;
            Ok(make(SelectionRunner::OpenAiApi(runner), Some(model)))
        }
        RunnerChoice::CodexCli => {
            let binary = find_codex_binary().map_err(|e| e.to_string())?;
            let model = configured.or(defaults.codex).map(str::to_string);
            let mut runner = CodexCliRunner::new(binary, model.clone(), timeout);
            if let Some(key) = std::env::var("OPENAI_API_KEY")
                .ok()
                .or_else(|| cfg.openai_api_key.clone())
            {
                runner = runner.with_api_key(key);
            }
            Ok(make(SelectionRunner::CodexCli(runner), model))
        }
        RunnerChoice::CursorCli => {
            let binary = find_cursor_binary().map_err(|e| e.to_string())?;
            let model = configured.map(str::to_string);
            let mut runner = CursorCliRunner::new(binary, model.clone(), timeout);
            if let Some(key) = std::env::var("CURSOR_API_KEY")
                .ok()
                .or_else(|| cfg.cursor_api_key.clone())
            {
                runner = runner.with_api_key(key);
            }
            Ok(make(SelectionRunner::CursorCli(runner), model))
        }
    }
}

/// The environment variable, then the config fallback.
fn api_key(env_var: &str, config_key: Option<&str>) -> Result<String, String> {
    std::env::var(env_var)
        .ok()
        .filter(|k| !k.is_empty())
        .or_else(|| config_key.map(str::to_string).filter(|k| !k.is_empty()))
        .ok_or_else(|| format!("{env_var} is not set"))
}

/// Find a usable runner for stage 2, or say why there is none.
///
/// The `Err` is a sentence meant for a panel, not an error to propagate: no
/// runner is an expected state, and the caller answers from stage 1 alone.
///
/// `timeout_cap_secs` bounds the resolved runner's own subprocess inactivity
/// timeout (see [`CliClaudeRunner`]'s streaming timeout) — the config's
/// `invocation_timeout_secs` still applies underneath it, but never above
/// this cap. Despite the name, this function serves calls this module
/// doesn't know about: `plan_check::run_pipeline` calls it once for stage
/// 2's own rank call (capped at [`RANK_TIMEOUT_SECS`]) and, separately,
/// once more for the conformance judge (capped at
/// [`crate::rules::check::CHECK_TIMEOUT_SECS`]) — deliberately two
/// independent resolutions, never one reused for both, because passing the
/// wrong cap to whichever call actually runs silently reintroduces the
/// exact bug this parameter exists to prevent: an inactivity timeout
/// shorter than the caller's own wall-clock budget wins by default, no
/// matter how generous that budget is. Any future caller resolving for a
/// third kind of call must size this the same deliberate way, rather than
/// borrowing a runner resolved for something else.
pub fn resolve(
    explicit: Option<&RunnerChoice>,
    model: Option<&str>,
    cfg: &Config,
    timeout_cap_secs: u64,
) -> Result<ResolvedRunner, String> {
    resolve_with_defaults(explicit, model, cfg, timeout_cap_secs, DEFAULT_RUNNERS)
}

/// [`resolve`], with the order tried when nothing names a runner as a
/// parameter. Only that last fallback changes: a flag, a configured runner
/// or a model still decide exactly as they do in [`resolve`].
pub fn resolve_with_defaults(
    explicit: Option<&RunnerChoice>,
    model: Option<&str>,
    cfg: &Config,
    timeout_cap_secs: u64,
    defaults: &[RunnerChoice],
) -> Result<ResolvedRunner, String> {
    resolve_inner(
        explicit,
        model,
        cfg,
        timeout_cap_secs,
        defaults,
        &GENERAL_MODELS,
    )
}

/// [`resolve_with_defaults`] for a stage-2 rank: capped at
/// [`RANK_TIMEOUT_SECS`], and falling back to [`RANK_CLAUDE_MODEL`] and
/// [`RANK_CODEX_MODEL`] when neither `model` nor the config names one.
///
/// Its own entry point, rather than a model default inside `resolve`, because
/// `adr adopt` resolves through `resolve` and keeps its own default, as the
/// conformance judge does through [`resolve_for_judge`].
pub fn resolve_for_rank(
    explicit: Option<&RunnerChoice>,
    model: Option<&str>,
    cfg: &Config,
    defaults: &[RunnerChoice],
) -> Result<ResolvedRunner, String> {
    resolve_inner(
        explicit,
        model,
        cfg,
        RANK_TIMEOUT_SECS,
        defaults,
        &RANK_MODELS,
    )
}

/// [`resolve_with_defaults`] for the conformance judge, falling back to
/// [`JUDGE_CLAUDE_MODEL`] when neither `model` nor the config names one.
pub fn resolve_for_judge(
    explicit: Option<&RunnerChoice>,
    model: Option<&str>,
    cfg: &Config,
    timeout_cap_secs: u64,
    defaults: &[RunnerChoice],
) -> Result<ResolvedRunner, String> {
    resolve_inner(
        explicit,
        model,
        cfg,
        timeout_cap_secs,
        defaults,
        &JUDGE_MODELS,
    )
}

fn resolve_inner(
    explicit: Option<&RunnerChoice>,
    model: Option<&str>,
    cfg: &Config,
    timeout_cap_secs: u64,
    defaults: &[RunnerChoice],
    models: &ModelDefaults,
) -> Result<ResolvedRunner, String> {
    let timeout = Duration::from_secs(
        cfg.invocation_timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .min(timeout_cap_secs),
    );

    let (choices, origin) = candidates(explicit, model.or(cfg.model.as_deref()), cfg, defaults);
    let mut tried: Vec<String> = Vec::new();
    for choice in choices {
        match probe(&choice, cfg).and_then(|()| build(&choice, model, cfg, timeout, models)) {
            Ok(resolved) => return Ok(resolved),
            Err(reason) => tried.push(reason),
        }
    }
    Err(unavailable(origin, &tried, cfg))
}

/// What a config-pinned runner adds to an unavailability message.
///
/// Assembled with `concat!` rather than a `\`-continued literal: rustfmt
/// rewrites those into one line and turns the continuation indent into runs of
/// literal spaces, which then show up verbatim in the panel.
const PIN_HINT: &str = concat!(
    " in the config pins stage 2 to that backend, so no other was tried",
    " — pass --runner to override it for this run, or unset it to let the model choose."
);

/// Why stage 2 has no runner, in a sentence a reader can act on.
///
/// A config-pinned runner gets its own wording. The pin is the reason no second
/// backend was probed, and unlike `--runner` it is nowhere in the command the
/// caller just typed — without naming it, a machine that is missing one binary
/// but holds a perfectly good API key looks like a machine with no runner at
/// all.
fn unavailable(origin: Origin, tried: &[String], cfg: &Config) -> String {
    let tried = tried.join("; ");
    match origin {
        Origin::Config => {
            let name = cfg.runner.as_deref().unwrap_or("?");
            format!("no runner available: {tried}. `runner: {name}`{PIN_HINT}")
        }
        _ => format!("no runner available: {tried}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testutil::{EnvGuard, ENV_MUTEX};

    fn config() -> Config {
        Config::default()
    }

    /// A fake backend on disk: answers the auth probe as logged in, and every
    /// other invocation with `payload` on stdout.
    ///
    /// One script serves all three CLI backends because each is driven the same
    /// way — spawn, read stdout — and what is under test here is the wiring
    /// that picks and builds a runner, not the backend's own protocol, which
    /// each runner module tests against its own fake.
    #[cfg(unix)]
    fn fake_backend(dir: &std::path::Path, name: &str, payload: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join(name);
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{payload}'\n"
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// A stream-json envelope carrying `inner` as the structured result, which
    /// is what the Claude CLI runner reads.
    #[cfg(unix)]
    fn claude_envelope(inner: serde_json::Value) -> String {
        serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "structured_output": inner,
        })
        .to_string()
    }

    /// The payload a rank returns, in the shape `parse_verdicts` accepts.
    #[cfg(unix)]
    fn rank_payload() -> serde_json::Value {
        serde_json::json!({"verdicts": []})
    }

    // ── the production wiring: probe, build, and dispatch ───────────────

    /// `resolve` end to end on the one backend a test can stand up on disk:
    /// the probe passes, the claude arm of `build` runs, and the enum carries a
    /// runner that actually answers.
    /// Helper: drive one async call on a fresh runtime.
    ///
    /// These tests cannot be `#[tokio::test]`: `resolve` probes auth by
    /// building a runtime of its own, and nesting one runtime inside another
    /// panics. So the resolution happens synchronously and only the runner call
    /// is driven.
    #[cfg(unix)]
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    #[cfg(unix)]
    fn test_resolve_builds_a_claude_runner_that_answers() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let script = fake_backend(
            dir.path(),
            "fake-claude.sh",
            &claude_envelope(rank_payload()),
        );
        let _guard = EnvGuard::set("CLAUDE_BINARY", script.to_str().unwrap());

        let resolved = resolve(
            Some(&RunnerChoice::ClaudeCli),
            Some("haiku"),
            &config(),
            RANK_TIMEOUT_SECS,
        )
        .expect("claude-cli should resolve against the fake binary");
        assert_eq!(resolved.choice, RunnerChoice::ClaudeCli);
        assert_eq!(resolved.label(), "claude-cli (haiku)");

        let value = block_on(resolved.runner.run_structured_json(
            "rank these",
            r#"{"type":"object"}"#,
            None,
            None,
            crate::runner::structured::Tuning::default(),
        ))
        .expect("the fake backend answers");
        assert_eq!(value, rank_payload());
    }

    /// The exact bug a review closed: `resolve`'s `timeout_cap_secs` used to
    /// be the hardcoded `RANK_TIMEOUT_SECS` regardless of what the resolved
    /// runner would actually be used for, so a caller resolving specifically
    /// for `rules::check`'s judge call silently got rank's 60-second
    /// inactivity cap instead of one sized for the judge -- a real batch
    /// measured its answer arriving as one unstreamed block after 45+ silent
    /// seconds, comfortably inside the judge's own 90-second wall-clock
    /// budget but past a cap meant for a different call. Proven here with a
    /// real (short) sleep rather than mocked time, since the timeout this
    /// guards is a real subprocess's own inactivity timer, not a virtual
    /// clock `resolve` or `run_structured_json` control.
    #[test]
    #[cfg(unix)]
    fn test_resolve_honors_the_timeout_cap_parameter() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        let script = dir.path().join("fake-claude-slow.sh");
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nsleep 2\nprintf '%s' '{}'\n",
            claude_envelope(rank_payload())
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _guard = EnvGuard::set("CLAUDE_BINARY", script.to_str().unwrap());

        // A 1-second cap can't survive a 2-second silence: the same failure
        // shape the real bug produced.
        let capped_short =
            resolve(Some(&RunnerChoice::ClaudeCli), None, &config(), 1).expect("probe passes");
        assert!(block_on(capped_short.runner.run_structured_json(
            "rank these",
            r#"{"type":"object"}"#,
            None,
            None,
            crate::runner::structured::Tuning::default(),
        ))
        .is_err());

        // A 5-second cap comfortably outlasts the same 2-second silence.
        let capped_long =
            resolve(Some(&RunnerChoice::ClaudeCli), None, &config(), 5).expect("probe passes");
        assert!(block_on(capped_long.runner.run_structured_json(
            "rank these",
            r#"{"type":"object"}"#,
            None,
            None,
            crate::runner::structured::Tuning::default(),
        ))
        .is_ok());
    }

    /// The codex arm of `build`, including the API-key injection, and its
    /// dispatch arm.
    #[test]
    #[cfg(unix)]
    fn test_resolve_builds_a_codex_runner_that_answers() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let script = fake_backend(dir.path(), "fake-codex.sh", "");
        let _binary = EnvGuard::set("CODEX_BINARY", script.to_str().unwrap());
        let _key = EnvGuard::set("OPENAI_API_KEY", "test-key");

        let resolved = resolve(
            Some(&RunnerChoice::CodexCli),
            None,
            &config(),
            RANK_TIMEOUT_SECS,
        )
        .expect("codex-cli should resolve against the fake binary");
        assert_eq!(resolved.choice, RunnerChoice::CodexCli);
        // Codex picks its own model when none is configured, so the label
        // carries no model to show.
        assert_eq!(resolved.label(), "codex-cli");

        // Codex writes its answer to --output-last-message, which this fake
        // does not honour, so the call fails — the point here is that the
        // dispatch arm runs and the failure is the backend's, not the wiring's.
        assert!(block_on(resolved.runner.run_structured_json(
            "rank these",
            r#"{"type":"object"}"#,
            None,
            None,
            crate::runner::structured::Tuning::default(),
        ))
        .is_err());
    }

    /// The cursor arm of `build`, its API-key injection, and its dispatch arm.
    #[test]
    #[cfg(unix)]
    fn test_resolve_builds_a_cursor_runner_that_answers() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let envelope = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": rank_payload().to_string(),
            "session_id": "test",
        })
        .to_string();
        let script = fake_backend(dir.path(), "cursor-agent", &envelope);
        let _binary = EnvGuard::set("CURSOR_BINARY", script.to_str().unwrap());
        let _key = EnvGuard::set("CURSOR_API_KEY", "test-key");

        let resolved = resolve(
            Some(&RunnerChoice::CursorCli),
            Some("some-model"),
            &config(),
            RANK_TIMEOUT_SECS,
        )
        .expect("cursor-cli should resolve against the fake binary");
        assert_eq!(resolved.label(), "cursor-cli (some-model)");

        let value = block_on(resolved.runner.run_structured_json(
            "rank these",
            r#"{"type":"object"}"#,
            None,
            None,
            crate::runner::structured::Tuning::default(),
        ))
        .expect("the fake backend answers");
        assert_eq!(value, rank_payload());
    }

    /// The two HTTP backends cannot be reached through `resolve`, which builds
    /// them against the production URL, so their dispatch arms are driven
    /// directly against a mock server.
    #[tokio::test]
    async fn test_the_http_dispatch_arms_reach_their_runners() {
        use crate::runner::anthropic_api::DEFAULT_MAX_TOKENS;

        let mut server = mockito::Server::new_async().await;
        let anthropic = server
            .mock("POST", "/v1/messages")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "content": [{
                        "type": "tool_use",
                        "name": "return_result",
                        "input": {"verdicts": []},
                    }],
                })
                .to_string(),
            )
            .create_async()
            .await;
        let openai = server
            .mock("POST", "/v1/responses")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "id": "resp_test",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "{\"verdicts\":[]}"}],
                    }],
                })
                .to_string(),
            )
            .create_async()
            .await;

        let anthropic_runner = SelectionRunner::AnthropicApi(
            AnthropicApiRunner::with_base_url(
                "k".to_string(),
                "m".to_string(),
                Duration::from_secs(10),
                server.url(),
                DEFAULT_MAX_TOKENS,
            )
            .unwrap(),
        );
        assert_eq!(
            anthropic_runner
                .run_structured_json(
                    "rank",
                    r#"{"type":"object"}"#,
                    None,
                    None,
                    crate::runner::structured::Tuning::default()
                )
                .await
                .unwrap(),
            serde_json::json!({"verdicts": []})
        );

        let openai_runner = SelectionRunner::OpenAiApi(
            OpenAiApiRunner::new("k".to_string(), "m".to_string(), Duration::from_secs(10))
                .unwrap()
                .with_base_url(server.url()),
        );
        assert_eq!(
            openai_runner
                .run_structured_json(
                    "rank",
                    r#"{"type":"object"}"#,
                    None,
                    None,
                    crate::runner::structured::Tuning::default()
                )
                .await
                .unwrap(),
            serde_json::json!({"verdicts": []})
        );

        anthropic.assert_async().await;
        openai.assert_async().await;
    }

    #[test]
    fn test_an_explicit_runner_is_the_whole_candidate_list() {
        // Asking for a backend that is not installed must report that, rather
        // than quietly succeeding with a different one.
        let got = candidates(
            Some(&RunnerChoice::CursorCli),
            Some("sonnet"),
            &config(),
            DEFAULT_RUNNERS,
        );
        assert_eq!(got, (vec![RunnerChoice::CursorCli], Origin::Flag));
    }

    /// `runner:` in the config is a pin, not the head of a fallback list —
    /// the same meaning `actual adr-bot` gives it. A model that would have
    /// suggested other backends does not widen it.
    #[test]
    fn test_the_configured_runner_is_a_pin_not_a_fallback_list() {
        let mut cfg = config();
        cfg.runner = Some("openai-api".to_string());
        assert_eq!(
            candidates(None, Some("sonnet"), &cfg, DEFAULT_RUNNERS),
            (vec![RunnerChoice::OpenAiApi], Origin::Config)
        );
    }

    #[test]
    fn test_an_unparseable_configured_runner_falls_through_to_the_model() {
        let mut cfg = config();
        cfg.runner = Some("not-a-runner".to_string());
        assert_eq!(
            candidates(None, Some("sonnet"), &cfg, DEFAULT_RUNNERS),
            (
                vec![RunnerChoice::ClaudeCli, RunnerChoice::AnthropicApi],
                Origin::Model
            )
        );
    }

    /// A model is a loose preference, so it yields a list rather than a pin.
    #[test]
    fn test_the_model_picks_the_candidates_when_nothing_else_does() {
        let (got, origin) = candidates(None, Some("gpt-5.2"), &config(), DEFAULT_RUNNERS);
        assert!(got.len() > 1, "a model should widen, not pin: {got:?}");
        assert!(got.contains(&RunnerChoice::OpenAiApi));
        assert!(!got.contains(&RunnerChoice::ClaudeCli));
        assert_eq!(origin, Origin::Model);
    }

    #[test]
    fn test_the_default_candidates_with_no_model_at_all() {
        assert_eq!(
            candidates(None, None, &config(), DEFAULT_RUNNERS),
            (
                vec![RunnerChoice::ClaudeCli, RunnerChoice::AnthropicApi],
                Origin::Default
            )
        );
    }

    /// A config pin is nowhere in the command the caller typed, so the failure
    /// has to name it. Without this, a machine missing one binary but holding a
    /// usable API key reads as a machine with no runner at all.
    #[test]
    fn test_a_config_pin_explains_itself_when_nothing_resolves() {
        let mut cfg = config();
        cfg.runner = Some("claude-cli".to_string());
        let message = unavailable(
            Origin::Config,
            &["claude-cli: binary not found".to_string()],
            &cfg,
        );
        assert!(message.contains("claude-cli: binary not found"));
        assert!(message.contains("`runner: claude-cli` in the config pins stage 2"));
        assert!(message.contains("--runner"));
        // The message is wrapped into a panel, so a run of literal spaces from
        // a line-continued source literal would show up verbatim on screen.
        assert!(
            !message.contains("  "),
            "message has a double space: {message}"
        );
    }

    /// Every other origin says only what it tried: an explicit `--runner` is in
    /// the caller's own command line, and a model-derived list has no pin to
    /// blame.
    #[test]
    fn test_other_origins_report_only_what_was_tried() {
        let tried = ["claude-cli: binary not found".to_string()];
        for origin in [Origin::Flag, Origin::Model, Origin::Default] {
            let message = unavailable(origin, &tried, &config());
            assert_eq!(message, "no runner available: claude-cli: binary not found");
        }
    }

    /// The pin wording survives a config whose `runner:` cannot be parsed —
    /// that combination never reaches `Origin::Config`, but the formatter must
    /// not panic if it ever does.
    #[test]
    fn test_the_pin_message_tolerates_a_missing_config_value() {
        let message = unavailable(Origin::Config, &["nothing".to_string()], &config());
        assert!(message.contains("`runner: ?`"));
    }

    #[test]
    fn test_api_key_prefers_the_environment_then_the_config() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _set = EnvGuard::set("ACTUAL_TEST_KEY", "from-env");
        assert_eq!(
            api_key("ACTUAL_TEST_KEY", Some("from-config")).unwrap(),
            "from-env"
        );

        let _cleared = EnvGuard::remove("ACTUAL_TEST_KEY");
        assert_eq!(
            api_key("ACTUAL_TEST_KEY", Some("from-config")).unwrap(),
            "from-config"
        );
        assert!(api_key("ACTUAL_TEST_KEY", None)
            .unwrap_err()
            .contains("ACTUAL_TEST_KEY is not set"));
        // An empty value is not a key.
        assert!(api_key("ACTUAL_TEST_KEY", Some("")).is_err());
    }

    #[test]
    fn test_build_reports_a_missing_api_key_rather_than_panicking() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _cleared = EnvGuard::remove("ANTHROPIC_API_KEY");
        let err = build(
            &RunnerChoice::AnthropicApi,
            None,
            &config(),
            Duration::from_secs(1),
            &GENERAL_MODELS,
        )
        .unwrap_err();
        assert!(err.contains("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn test_build_uses_the_requested_model_over_the_configured_one() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "test-key");
        let mut cfg = config();
        cfg.model = Some("claude-from-config".to_string());
        let resolved = build(
            &RunnerChoice::AnthropicApi,
            Some("claude-from-flag"),
            &cfg,
            Duration::from_secs(1),
            &GENERAL_MODELS,
        )
        .unwrap();
        assert_eq!(resolved.model.as_deref(), Some("claude-from-flag"));
        assert_eq!(resolved.label(), "anthropic-api (claude-from-flag)");
    }

    #[test]
    fn test_build_falls_back_to_the_configured_model() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _key = EnvGuard::set("OPENAI_API_KEY", "test-key");
        let mut cfg = config();
        cfg.model = Some("gpt-from-config".to_string());
        let resolved = build(
            &RunnerChoice::OpenAiApi,
            None,
            &cfg,
            Duration::from_secs(1),
            &GENERAL_MODELS,
        )
        .unwrap();
        assert_eq!(resolved.model.as_deref(), Some("gpt-from-config"));
    }

    /// A rank falls back to its own models; every other call keeps the general
    /// defaults, including Codex choosing its own model.
    #[test]
    #[cfg(unix)]
    fn test_a_rank_falls_back_to_the_rank_models_and_nothing_else_does() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let claude = fake_backend(dir.path(), "claude", "{}");
        let codex = fake_backend(dir.path(), "codex", "{}");
        let _claude = EnvGuard::set("CLAUDE_BINARY", claude.to_str().unwrap());
        let _codex = EnvGuard::set("CODEX_BINARY", codex.to_str().unwrap());
        let timeout = Duration::from_secs(1);

        let rank_claude = build(
            &RunnerChoice::ClaudeCli,
            None,
            &config(),
            timeout,
            &RANK_MODELS,
        );
        assert_eq!(
            rank_claude.unwrap().model.as_deref(),
            Some(RANK_CLAUDE_MODEL)
        );
        let rank_codex = build(
            &RunnerChoice::CodexCli,
            None,
            &config(),
            timeout,
            &RANK_MODELS,
        );
        assert_eq!(rank_codex.unwrap().model.as_deref(), Some(RANK_CODEX_MODEL));

        let claude = build(
            &RunnerChoice::ClaudeCli,
            None,
            &config(),
            timeout,
            &GENERAL_MODELS,
        );
        assert_eq!(claude.unwrap().model.as_deref(), Some(DEFAULT_MODEL));
        let codex = build(
            &RunnerChoice::CodexCli,
            None,
            &config(),
            timeout,
            &GENERAL_MODELS,
        );
        assert_eq!(codex.unwrap().model, None);
    }

    /// A model the caller or the config names still wins over a rank default.
    #[test]
    #[cfg(unix)]
    fn test_a_named_model_overrides_the_rank_models() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let codex = fake_backend(dir.path(), "codex", "{}");
        let _codex = EnvGuard::set("CODEX_BINARY", codex.to_str().unwrap());
        let mut cfg = config();
        cfg.model = Some("gpt-from-config".to_string());
        let timeout = Duration::from_secs(1);

        let from_config = build(&RunnerChoice::CodexCli, None, &cfg, timeout, &RANK_MODELS);
        assert_eq!(
            from_config.unwrap().model.as_deref(),
            Some("gpt-from-config")
        );
        let from_flag = build(
            &RunnerChoice::CodexCli,
            Some("gpt-from-flag"),
            &cfg,
            timeout,
            &RANK_MODELS,
        );
        assert_eq!(from_flag.unwrap().model.as_deref(), Some("gpt-from-flag"));
    }

    /// `resolve_for_rank` uses the rank models end to end.
    #[test]
    #[cfg(unix)]
    fn test_resolve_for_rank_uses_the_rank_models() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let claude = fake_backend(dir.path(), "claude", "{}");
        let _claude = EnvGuard::set("CLAUDE_BINARY", claude.to_str().unwrap());

        let resolved = resolve_for_rank(
            Some(&RunnerChoice::ClaudeCli),
            None,
            &config(),
            DEFAULT_RUNNERS,
        )
        .unwrap();
        assert_eq!(resolved.model.as_deref(), Some(RANK_CLAUDE_MODEL));
        assert_eq!(
            resolved.label(),
            format!("claude-cli ({RANK_CLAUDE_MODEL})")
        );
    }

    /// The judge falls back to its own model on claude-cli, not the general
    /// default, while a named model still wins, anthropic-api keeps the general
    /// default (its forced tool use is refused by the judge's claude-cli
    /// model) and Codex keeps its own choice.
    #[test]
    #[cfg(unix)]
    fn test_resolve_for_judge_uses_the_judge_model() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let claude = fake_backend(dir.path(), "claude", "{}");
        let codex = fake_backend(dir.path(), "codex", "{}");
        let _claude = EnvGuard::set("CLAUDE_BINARY", claude.to_str().unwrap());
        let _codex = EnvGuard::set("CODEX_BINARY", codex.to_str().unwrap());
        let judge = |model| {
            resolve_for_judge(
                Some(&RunnerChoice::ClaudeCli),
                model,
                &config(),
                150,
                DEFAULT_RUNNERS,
            )
            .unwrap()
            .model
        };

        assert_eq!(judge(None).as_deref(), Some(JUDGE_CLAUDE_MODEL));
        assert_ne!(JUDGE_CLAUDE_MODEL, DEFAULT_MODEL);
        assert_eq!(
            judge(Some("claude-sonnet-4-6")).as_deref(),
            Some("claude-sonnet-4-6")
        );
        let codex = build(
            &RunnerChoice::CodexCli,
            None,
            &config(),
            Duration::from_secs(1),
            &JUDGE_MODELS,
        );
        assert_eq!(codex.unwrap().model, None);
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "test-key");
        let anthropic = build(
            &RunnerChoice::AnthropicApi,
            None,
            &config(),
            Duration::from_secs(1),
            &JUDGE_MODELS,
        );
        assert_eq!(anthropic.unwrap().model.as_deref(), Some(DEFAULT_MODEL));
    }

    /// A terminal's runner is reported only when nothing narrowed the choice
    /// and it differs from the one that judged; finding it starts no process.
    #[test]
    #[cfg(unix)]
    fn test_terminal_choice_reports_only_a_differing_default() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // A `claude` that would fail any call: finding it must be enough.
        let claude = dir.path().join("claude");
        std::fs::write(&claude, "#!/bin/sh\nexit 1\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _claude = EnvGuard::set("CLAUDE_BINARY", claude.to_str().unwrap());
        let _key = EnvGuard::remove("ANTHROPIC_API_KEY");
        let codex = RunnerChoice::CodexCli;
        let cfg = config();

        assert_eq!(
            terminal_choice(&codex, None, None, &cfg),
            Some(RunnerChoice::ClaudeCli)
        );
        assert_eq!(
            terminal_choice(&RunnerChoice::ClaudeCli, None, None, &cfg),
            None
        );
        assert_eq!(
            terminal_choice(&codex, Some(&RunnerChoice::CodexCli), None, &cfg),
            None
        );
        assert_eq!(terminal_choice(&codex, None, Some("gpt-x"), &cfg), None);
        let pinned = Config {
            runner: Some("codex-cli".to_string()),
            ..config()
        };
        assert_eq!(terminal_choice(&codex, None, None, &pinned), None);
        let modelled = Config {
            model: Some("gpt-x".to_string()),
            ..config()
        };
        assert_eq!(terminal_choice(&codex, None, None, &modelled), None);

        let missing = dir.path().join("no-claude");
        let _gone = EnvGuard::set("CLAUDE_BINARY", missing.to_str().unwrap());
        assert_eq!(terminal_choice(&codex, None, None, &cfg), None);
        let _anthropic = EnvGuard::set("ANTHROPIC_API_KEY", "test-key");
        assert_eq!(
            terminal_choice(&codex, None, None, &cfg),
            Some(RunnerChoice::AnthropicApi)
        );
    }

    /// A backend that picks its own model has no model to display, and the
    /// label must not invent one.
    #[test]
    fn test_label_omits_a_model_the_backend_chooses_itself() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "test-key");
        let resolved = build(
            &RunnerChoice::AnthropicApi,
            None,
            &config(),
            Duration::from_secs(1),
            &GENERAL_MODELS,
        )
        .unwrap();
        let unlabelled = ResolvedRunner {
            runner: resolved.runner,
            choice: RunnerChoice::CodexCli,
            model: None,
            max_budget_usd: None,
        };
        assert_eq!(unlabelled.label(), "codex-cli");
    }

    /// Every variant names itself. The arms exist so a log line identifies the
    /// backend, and an arm nobody formats is an arm nobody notices is wrong.
    #[test]
    #[cfg(unix)]
    fn test_debug_names_every_backend() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let script = fake_backend(dir.path(), "fake.sh", "");
        let timeout = Duration::from_secs(1);

        let variants = [
            (
                SelectionRunner::ClaudeCli(CliClaudeRunner::new(script.clone(), timeout)),
                "claude-cli",
            ),
            (
                SelectionRunner::AnthropicApi(
                    AnthropicApiRunner::with_max_tokens(
                        "k".to_string(),
                        "m".to_string(),
                        timeout,
                        DEFAULT_MAX_TOKENS,
                    )
                    .unwrap(),
                ),
                "anthropic-api",
            ),
            (
                SelectionRunner::OpenAiApi(
                    OpenAiApiRunner::new("k".to_string(), "m".to_string(), timeout).unwrap(),
                ),
                "openai-api",
            ),
            (
                SelectionRunner::CodexCli(CodexCliRunner::new(script.clone(), None, timeout)),
                "codex-cli",
            ),
            (
                SelectionRunner::CursorCli(CursorCliRunner::new(script, None, timeout)),
                "cursor-cli",
            ),
        ];
        for (runner, name) in &variants {
            assert_eq!(format!("{runner:?}"), format!("SelectionRunner({name})"));
        }
    }

    /// The OpenAI probe arm, which no other test reaches: the other four
    /// backends are probed by the resolution tests above.
    #[test]
    fn test_probe_covers_the_openai_arm() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _key = EnvGuard::set("OPENAI_API_KEY", "test-key");
        assert!(probe(&RunnerChoice::OpenAiApi, &config()).is_ok());

        let _cleared = EnvGuard::remove("OPENAI_API_KEY");
        assert!(probe(&RunnerChoice::OpenAiApi, &config()).is_err());
    }

    /// A resolution failure is logged, and a derived `Debug` would put the
    /// resolved API key in that log line.
    #[test]
    fn test_debug_names_the_backend_without_the_api_key() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "sk-secret-value");
        let resolved = build(
            &RunnerChoice::AnthropicApi,
            None,
            &config(),
            Duration::from_secs(1),
            &GENERAL_MODELS,
        )
        .unwrap();
        let rendered = format!("{resolved:?}");
        assert!(rendered.contains("anthropic-api"));
        assert!(!rendered.contains("sk-secret-value"));
    }

    /// A rank inherits the configured spending cap rather than running
    /// uncapped, so a selection cannot outspend what tailoring is allowed.
    #[test]
    fn test_a_resolved_runner_inherits_the_configured_budget() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "test-key");
        let mut cfg = config();
        cfg.max_budget_usd = Some(0.25);
        let resolved = build(
            &RunnerChoice::AnthropicApi,
            None,
            &cfg,
            Duration::from_secs(1),
            &GENERAL_MODELS,
        )
        .unwrap();
        assert_eq!(resolved.max_budget_usd, Some(0.25));
    }

    #[test]
    fn test_an_unset_budget_stays_unset() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "test-key");
        let resolved = build(
            &RunnerChoice::AnthropicApi,
            None,
            &config(),
            Duration::from_secs(1),
            &GENERAL_MODELS,
        )
        .unwrap();
        assert_eq!(resolved.max_budget_usd, None);
    }

    /// The two limits on a rank measure different things, and only one of them
    /// bounds the call. This asserts the ordering that makes the pair coherent:
    /// the inactivity timer is shorter than the tailoring timeout it replaces,
    /// and the deadline is longer than the inactivity timer, so a backend that
    /// keeps streaming is cut off by the deadline rather than by silence.
    #[test]
    fn test_the_two_rank_limits_are_ordered_coherently() {
        const { assert!(RANK_TIMEOUT_SECS < DEFAULT_TIMEOUT_SECS) };
        assert!(
            Duration::from_secs(RANK_TIMEOUT_SECS) < crate::rules::scope::rank::RANK_BUDGET,
            "the deadline must outlast the inactivity timer, or it can never fire"
        );
    }

    #[test]
    fn test_resolve_reports_every_backend_it_tried() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _anthropic = EnvGuard::remove("ANTHROPIC_API_KEY");
        let err = resolve(
            Some(&RunnerChoice::AnthropicApi),
            None,
            &config(),
            RANK_TIMEOUT_SECS,
        )
        .unwrap_err();
        assert!(err.starts_with("no runner available:"));
        assert!(err.contains("ANTHROPIC_API_KEY"));
    }
}
