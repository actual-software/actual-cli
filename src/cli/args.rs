use clap::{Parser, Subcommand};

use crate::cli::commands::models::known_cursor_model_names;
use crate::generation::OutputFormat;

/// AI backend runner selection for the `--runner` flag.
///
/// Using a typed enum prevents log injection: invalid runner names are rejected
/// by clap before they ever reach business logic or error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerChoice {
    /// Claude Code CLI subprocess (default).
    ClaudeCli,
    /// Anthropic Messages API (requires `ANTHROPIC_API_KEY`).
    AnthropicApi,
    /// OpenAI Responses API (requires `OPENAI_API_KEY`).
    OpenAiApi,
    /// Codex CLI subprocess (requires `codex` binary).
    CodexCli,
    /// Cursor CLI subprocess (requires `agent` binary).
    CursorCli,
}

// ---- Model-detection helpers ----
//
// Shared by `RunnerChoice::infer_from_model()` and
// `RunnerChoice::model_compatibility_warning()`.  All inputs must already
// be lowercased.

/// Returns `true` for short Claude aliases that only work with `claude-cli`.
fn is_claude_short_alias(model: &str) -> bool {
    matches!(model, "sonnet" | "opus" | "haiku")
}

/// Returns `true` for any Anthropic model (full IDs **or** short aliases).
fn is_anthropic_model(model: &str) -> bool {
    model.contains("claude") || is_claude_short_alias(model)
}

/// Returns `true` for OpenAI model IDs (GPT, o-series, ChatGPT).
///
/// Codex models (e.g. `gpt-5.2-codex`, `gpt-5.1-codex-mini`) are excluded
/// because they belong to the `codex-cli` runner, not `openai-api`.
fn is_openai_model(model: &str) -> bool {
    !is_codex_model(model)
        && (model.starts_with("gpt-")
            || model.starts_with("o1")
            || model.starts_with("o3")
            || model.starts_with("o4")
            || model.starts_with("chatgpt-"))
}

/// Returns `true` for Codex-specific model IDs.
///
/// Matches both legacy `codex-*` names and the current `gpt-*-codex*` naming
/// pattern used by the Codex CLI (e.g. `gpt-5.2-codex`, `gpt-5.1-codex-mini`).
fn is_codex_model(model: &str) -> bool {
    model.starts_with("codex-") || model.ends_with("-codex") || model.contains("-codex-")
}

/// Returns `true` if the model name matches any known provider pattern.
fn is_known_model(model: &str) -> bool {
    is_claude_short_alias(model)
        || model.contains("claude")
        || is_openai_model(model)
        || is_codex_model(model)
}

/// Returns all runners capable of handling `model`, in tiebreak priority order.
/// First element is the preferred runner; subsequent elements are fallbacks.
/// `model` must be pre-lowercased by the caller.
pub(crate) fn runner_candidates(model: &str) -> Vec<RunnerChoice> {
    if is_claude_short_alias(model) {
        return vec![RunnerChoice::ClaudeCli, RunnerChoice::AnthropicApi];
    }
    if model.contains("claude") {
        return vec![RunnerChoice::AnthropicApi, RunnerChoice::ClaudeCli];
    }
    // is_openai_model and is_codex_model are mutually exclusive (is_openai_model calls !is_codex_model)
    if is_openai_model(model) {
        return vec![
            RunnerChoice::CodexCli,
            RunnerChoice::OpenAiApi,
            RunnerChoice::CursorCli,
        ];
    }
    if is_codex_model(model) {
        return vec![RunnerChoice::CodexCli, RunnerChoice::CursorCli];
    }
    // Unrecognized: CursorCli is the catch-all (accepts arbitrary model names)
    vec![RunnerChoice::CursorCli]
}

impl RunnerChoice {
    /// Human-readable name for display in the Environment section.
    pub fn display_name(&self) -> &'static str {
        match self {
            RunnerChoice::ClaudeCli => "claude-cli",
            RunnerChoice::AnthropicApi => "anthropic-api",
            RunnerChoice::OpenAiApi => "openai-api",
            RunnerChoice::CodexCli => "codex-cli",
            RunnerChoice::CursorCli => "cursor-cli",
        }
    }

    /// Infer the most appropriate runner from a model name.
    ///
    /// Used when neither `--runner` CLI flag nor `runner` config field is set,
    /// but a model is specified. Returns the runner most likely to support
    /// the given model based on naming conventions.
    ///
    /// Returns an error for unrecognized model strings so the user gets a
    /// clear message at startup instead of a silent fallback.
    pub fn infer_from_model(model: &str) -> Result<Self, String> {
        let m = model.to_ascii_lowercase();
        let candidates = runner_candidates(&m);
        // Only CursorCli in candidates means unrecognized model — preserve existing error
        if candidates == vec![RunnerChoice::CursorCli] {
            return Err(format!(
                "Unrecognized model '{model}'. Known patterns: sonnet, opus, haiku, claude-*, gpt-*, o1*, o3*, o4*, chatgpt-*, codex-*, gpt-*-codex*. \
                 Use --runner to explicitly select a runner for custom models."
            ));
        }
        Ok(candidates.into_iter().next().unwrap())
    }

    /// Check if the given model name is likely incompatible with this runner
    /// and return an actionable warning message if so.
    ///
    /// Returns `None` when the model appears compatible. Returns a warning
    /// for unrecognized model names (defense-in-depth when `--runner` is
    /// explicitly set but the model doesn't match any known pattern).
    pub fn model_compatibility_warning(&self, model: &str) -> Option<String> {
        let m = model.to_ascii_lowercase();

        let short_alias = is_claude_short_alias(&m);
        let anthropic = is_anthropic_model(&m);
        let openai = is_openai_model(&m);
        let codex = is_codex_model(&m);

        match self {
            RunnerChoice::ClaudeCli => {
                if openai {
                    Some(format!(
                        "Model \"{model}\" looks like an OpenAI model; \
                         consider --runner openai-api"
                    ))
                } else if codex {
                    Some(format!(
                        "Model \"{model}\" looks like a Codex model; \
                         consider --runner codex-cli"
                    ))
                } else if !is_known_model(&m) {
                    Some(format!(
                        "Model \"{model}\" is not a recognized model name. \
                         Use --runner to explicitly select a runner for custom models."
                    ))
                } else {
                    None
                }
            }
            RunnerChoice::AnthropicApi => {
                if short_alias {
                    Some(format!(
                        "Model \"{model}\" is a short alias; anthropic-api \
                         requires a full model name (e.g. claude-sonnet-4-5)"
                    ))
                } else if openai {
                    Some(format!(
                        "Model \"{model}\" looks like an OpenAI model; \
                         consider --runner openai-api"
                    ))
                } else if codex {
                    Some(format!(
                        "Model \"{model}\" looks like a Codex model; \
                         consider --runner codex-cli"
                    ))
                } else if !is_known_model(&m) {
                    Some(format!(
                        "Model \"{model}\" is not a recognized model name. \
                         Use --runner to explicitly select a runner for custom models."
                    ))
                } else {
                    None
                }
            }
            RunnerChoice::OpenAiApi => {
                if anthropic {
                    Some(format!(
                        "Model \"{model}\" looks like an Anthropic model; \
                         consider --runner claude-cli or --runner anthropic-api"
                    ))
                } else if codex {
                    Some(format!(
                        "Model \"{model}\" looks like a Codex model; \
                         consider --runner codex-cli"
                    ))
                } else if !is_known_model(&m) {
                    Some(format!(
                        "Model \"{model}\" is not a recognized model name. \
                         Use --runner to explicitly select a runner for custom models."
                    ))
                } else {
                    None
                }
            }
            RunnerChoice::CodexCli => {
                if anthropic {
                    Some(format!(
                        "Model \"{model}\" looks like an Anthropic model; \
                         consider --runner claude-cli or --runner anthropic-api"
                    ))
                } else if !is_known_model(&m) {
                    Some(format!(
                        "Model \"{model}\" is not a recognized model name. \
                         Use --runner to explicitly select a runner for custom models."
                    ))
                } else {
                    // OpenAI models on codex-cli are fine (codex uses OpenAI API)
                    None
                }
            }
            RunnerChoice::CursorCli => {
                // Warn when the model is not in the known cursor model list.
                // This is a soft warning only — Cursor may support additional models
                // not included in the curated list (run cursor-agent models to verify).
                let known = known_cursor_model_names();
                if !known.contains(&m.as_str()) {
                    Some(format!(
                        "cursor model '{model}' not in known list — \
                         run cursor-agent models to verify it's available on your account"
                    ))
                } else {
                    None
                }
            }
        }
    }
}

impl clap::ValueEnum for RunnerChoice {
    fn value_variants<'a>() -> &'a [Self] {
        &[
            RunnerChoice::ClaudeCli,
            RunnerChoice::AnthropicApi,
            RunnerChoice::OpenAiApi,
            RunnerChoice::CodexCli,
            RunnerChoice::CursorCli,
        ]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(match self {
            RunnerChoice::ClaudeCli => clap::builder::PossibleValue::new("claude-cli"),
            RunnerChoice::AnthropicApi => clap::builder::PossibleValue::new("anthropic-api"),
            RunnerChoice::OpenAiApi => clap::builder::PossibleValue::new("openai-api"),
            RunnerChoice::CodexCli => clap::builder::PossibleValue::new("codex-cli"),
            RunnerChoice::CursorCli => clap::builder::PossibleValue::new("cursor-cli"),
        })
    }
}

/// Parse and validate a budget value, rejecting negative and non-finite numbers.
fn parse_budget(s: &str) -> Result<f64, String> {
    let val: f64 = s
        .parse()
        .map_err(|_| format!("'{s}' is not a valid number"))?;
    if val < 0.0 || !val.is_finite() {
        return Err(format!(
            "budget must be a non-negative finite number, got {val}"
        ));
    }
    Ok(val)
}

/// Parse and validate a rule-selection score floor.
///
/// `NaN` is especially dangerous here: every `score >= NaN` comparison is
/// false, so accepting it would turn a successful selection into a silent
/// empty answer.
fn parse_min_score(s: &str) -> Result<f64, String> {
    let val: f64 = s
        .parse()
        .map_err(|_| format!("'{s}' is not a valid number"))?;
    crate::config::types::validate_rules_min_score(val)
}

/// Parse and validate `--max-rounds` / `ACTUAL_PLAN_CHECK_MAX_ROUNDS`, rejecting
/// anything under 1.
///
/// A value of 0 would mean "fail open on the very first denial" — silently
/// disabling the gate through a numeric knob, with no signal that's what
/// happened. There is already an explicit, obviously-named way to fully
/// disable governance (`ACTUAL_PLAN_GATE=off`, read by the shell hook in
/// `actual-skill`); this parser exists so a fat-fingered or templated-into-CI
/// zero is rejected outright instead of quietly reproducing that switch.
pub(crate) fn parse_max_rounds(s: &str) -> Result<u32, String> {
    let val: u32 = s
        .parse()
        .map_err(|_| format!("'{s}' is not a valid number"))?;
    if val < 1 {
        return Err(format!("max-rounds must be at least 1, got {val}"));
    }
    Ok(val)
}

/// Parse and validate a `check-override --rule` value, rejecting
/// anything that is not `<doc-slug>::<rule-id>`.
///
/// Without this, a value missing the `<doc-slug>::` prefix (an easy mistake
/// -- nothing else this command shows a human ever prints that prefix, by
/// design: `hook_deny_reason`'s own doc comment explains why the deny
/// message deliberately never assembles one) would be silently accepted,
/// stored, and reported as a successful override that can never actually
/// match a real rule — `GovernanceSession::excludes` compares against the
/// exact `doc_slug::rule_id` key, so a malformed one is a silent no-op the
/// human has no way to notice short of the same rule denying them again
/// next round.
fn parse_rule_key(s: &str) -> Result<String, String> {
    match s.split_once("::") {
        Some((doc_slug, rule_id)) if !doc_slug.is_empty() && !rule_id.is_empty() => {
            Ok(s.to_string())
        }
        _ => Err(format!(
            "'{s}' is not a valid rule key — expected <doc-slug>::<rule-id>, e.g. \
             cross-cutting-token-signing-1c57::R-A-001"
        )),
    }
}

/// A path that only occupies an argv slot still names no selection subject.
/// Keep the original text for matching, but reject values whose trimmed form
/// is empty.
fn parse_non_empty_selection_value(s: &str) -> Result<String, String> {
    if s.trim().is_empty() {
        Err("value must not be empty or whitespace".to_string())
    } else {
        Ok(s.to_string())
    }
}

/// The most characters Actual AI saves for a rejection reason, counted after
/// trimming as its route counts them (UTF-16 code units).
const REJECT_REASON_MAX: usize = 10_000;

/// Refuse a rejection reason Actual AI wouldn't save, before the reject is
/// sent: the reason is saved in a second request, after the reject.
fn parse_reject_reason(s: &str) -> Result<String, String> {
    let length = crate::adr::context_file::js_trim(s).encode_utf16().count();
    if length == 0 {
        Err("the reason can't be blank".to_string())
    } else if length > REJECT_REASON_MAX {
        Err(format!(
            "the reason is {length} characters; Actual AI saves at most {REJECT_REASON_MAX}"
        ))
    } else {
        Ok(s.to_string())
    }
}

/// Parse and validate a model name, rejecting flag-like values and shell metacharacters.
///
/// Allowed: alphanumeric start, then alphanumeric, dots, underscores, slashes, or hyphens.
/// Rejects anything starting with `-`, containing whitespace, shell metacharacters, or
/// exceeding 100 characters.
fn parse_model(s: &str) -> Result<String, String> {
    if s.starts_with('-') {
        return Err(format!("model name must not start with '-': {s:?}"));
    }
    if s.contains(char::is_whitespace) {
        return Err(format!("model name must not contain whitespace: {s:?}"));
    }
    for c in s.chars() {
        if matches!(
            c,
            '|' | '&' | ';' | '(' | ')' | '<' | '>' | '`' | '$' | '\\' | '!' | '\'' | '"'
        ) {
            return Err(format!(
                "model name contains invalid character {c:?}: {s:?}"
            ));
        }
    }
    if s.len() > 100 {
        return Err(format!("model name too long (max 100 chars): {s:?}"));
    }
    Ok(s.to_string())
}

/// Arguments for the `models` command
#[derive(Parser, Debug)]
pub struct ModelsArgs {
    /// Skip live API fetch; show only the hardcoded model list
    #[arg(long)]
    pub no_fetch: bool,
}

/// A hook kind: the `actual hook` argument.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    #[value(name = "session_start")]
    SessionStart,
    #[value(name = "turn_start")]
    TurnStart,
    #[value(name = "before_tool")]
    BeforeTool,
    #[value(name = "after_tool")]
    AfterTool,
    #[value(name = "turn_end")]
    TurnEnd,
    #[value(name = "permission_request")]
    PermissionRequest,
    #[value(name = "session_end")]
    SessionEnd,
}

/// A host whose own hook format `actual hook` reads and writes.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookHostName {
    #[value(name = "claude-code")]
    ClaudeCode,
    #[value(name = "codex")]
    Codex,
}

#[derive(clap::Args, Debug)]
pub struct HookArgs {
    /// The hook kind to answer
    pub kind: HookKind,
    /// Read this host's hook envelope and answer in its reply format, instead
    /// of the neutral input and answer
    #[arg(long)]
    pub host: Option<HookHostName>,
    /// How the host shows the override command to the user, such as
    /// `/actual:override`. Replies name the bare `/override` without it.
    #[arg(long, value_name = "COMMAND")]
    pub override_command: Option<String>,
}

/// Align coding agents with your architecture decisions
#[derive(Parser, Debug)]
#[command(name = "actual", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Check an implementation plan against the selected `.actual/rules/`
    PlanCheck(PlanCheckArgs),
    /// Check a `git diff` against the same committed `.actual/rules/` corpus
    /// `plan-check` checks plan text against
    ImplCheck(ImplCheckArgs),
    /// Explicitly override one or more rules the plan-check revision loop
    /// has denied, for a specific session — a human action, never the agent's
    ///
    /// Refused unless run interactively from an ordinary terminal: standard
    /// input must be a real tty, and this process's environment must not
    /// carry Claude Code's own `CLAUDECODE` / `CLAUDE_CODE_ENTRYPOINT`
    /// markers (present in every tool call Claude Code itself runs,
    /// including from its integrated terminal). Neither check is a
    /// cryptographic proof of human origin — a tool that allocates its own
    /// pty could still spoof the first, and an agent that scrubs its own
    /// environment could still clear the second — this raises the cost of
    /// an agent overriding its own denial by default, it does not guarantee
    /// against one that goes out of its way to evade detection. A human
    /// refused from Claude Code's integrated terminal should run the
    /// command from a separate, ordinary terminal instead.
    #[command(name = "check-override", visible_alias = "plan-check-override")]
    PlanCheckOverride(PlanCheckOverrideArgs),
    /// Inspect the rule documents under `.actual/rules/`
    Rules(RulesArgs),
    /// Sign in to your Actual AI account via browser OAuth
    Login(LoginArgs),
    /// Sign out of your Actual AI account and clear local credentials
    Logout,
    /// Show the signed-in Actual AI account and organization, or that you're
    /// signed out (exit 2)
    Whoami(WhoamiArgs),
    /// Report a bug in actual to Actual: shows the report, and sends it
    /// only with --send
    ReportBug(ReportBugArgs),
    /// Write and check ADRs in this repository, and manage your decisions in
    /// Actual AI
    Adr(AdrArgs),
    /// Show which repository in Actual AI this checkout uses, and add it
    /// there or point the checkout at one
    Repo(RepoArgs),
    /// Deprecated: analyze repo, fetch ADRs, tailor and write AI context files
    ///
    /// adr-bot will be removed in a later release. Write new decisions with
    /// `actual adr create`. To have the checks enforce the ADRs adr-bot wrote
    /// under docs/adr/, run `actual adr normalize --all --legacy`, which asks
    /// which ones to enforce.
    AdrBot(SyncArgs),
    /// Check output file state
    Status(StatusArgs),
    /// Check everything the CLI and the Actual plugin need, read-only: the
    /// CLI and runners on the PATH, sign-in, environment, the plugin's
    /// switches as this shell sees them, config, output files and git
    Doctor,
    /// Check the coding-agent runner's auth, or mint a scoped access token
    Auth(AuthArgs),
    /// Ask the Advisor an org-scoped architecture question
    Advisor(AdvisorArgs),
    /// Mint an access token from a service-account key (not available on
    /// Actual AI yet; use `auth create-token`)
    MintToken(MintTokenArgs),
    /// View or edit configuration
    Config(ConfigArgs),
    /// Let only a person override a rule on this computer
    #[command(
        long_about = "Let only a person override a rule on this computer.\n\nWithout strict \
                      mode, an agent whose actions nobody approves may override a rule itself, \
                      and tells you. With it on, Actual never lets an agent do that, and Actual's \
                      own off switches stop working. Turning it on or off asks for the \
                      administrator's password, or whatever else sudo asks for here, such as \
                      Touch ID.\n\nIt needs Actual's plugin 4.0.0 or later. An agent can still get \
                      past it, for example by hiding where it runs or removing the plugin. \
                      https://docs.actual.ai/guides/overrides#strict-mode lists the ways.\n\nWith \
                      no argument, says whether it is on."
    )]
    Strict(StrictArgs),
    /// List all available AI backend runners
    Runners,
    /// List known model names grouped by runner
    Models(ModelsArgs),
    /// Clear local cache (analysis and tailoring results)
    Cache(CacheArgs),

    /// Report what Actual AI did in a coding session
    Session(SessionArgs),

    /// How ADR enforcement went on this machine: gate rounds, blocks,
    /// breaches and overrides per ADR, read from local logs only
    Stats(StatsArgs),

    /// Internal: drain the scope-telemetry spool once, then exit.
    ///
    /// Spawned as a detached child process by `rules select`, `plan-check`,
    /// `impl-check` and `check-override` so telemetry delivery has an owner
    /// that survives the parent command (APR-004). Hidden from `--help`; not a
    /// user-facing command.
    #[command(name = "__telemetry-flush", hide = true)]
    TelemetryFlush,

    /// Internal: rank a session's rules against its first prompt, spec on stdin.
    ///
    /// Spawned as a detached child by the `UserPromptSubmit` turn start of
    /// `impl-check --claude-hook` and `--codex-hook`, so the model call runs
    /// off the hook's critical path. Hidden from `--help`; not a user-facing
    /// command.
    #[command(name = "__rank-prompt", hide = true)]
    RankPrompt,

    /// Internal: record a Claude Code or Codex SessionEnd envelope from stdin.
    #[command(name = "__session-ended", hide = true)]
    SessionEnded,

    /// Answer one hook kind: its input on stdin, its answer on stdout.
    ///
    /// The plugins' surface: each of their hooks runs it.
    Hook(HookArgs),

    /// Serve the CLI's read-only commands as tools of a local MCP server over
    /// stdio: checks, decisions, rules, briefs, stats and doctor.
    Mcp,

    /// Print the version, how this copy was installed, and how to upgrade it
    Version(VersionArgs),

    /// Upgrade actual to the latest release
    ///
    /// A hand-downloaded copy is replaced once the release's signature checks
    /// out against the keys built into actual. A Homebrew, npm, bun or pnpm
    /// install is upgraded by running that tool after you confirm, or at once with
    /// `--yes`; with no terminal to ask in and no `--yes`, its command is
    /// printed. A build from source gets cargo's command. See
    /// https://docs.actual.ai/install-cli#self-update.
    SelfUpdate(SelfUpdateArgs),

    /// Manage the Actual plugin in Claude Code and Codex
    Plugin(PluginArgs),

    /// Bring actual and the Actual plugin to their latest releases, unattended
    ///
    /// Upgrades actual as `actual self-update --yes` would when a newer
    /// release is out, then updates the plugin in Claude Code and Codex, and
    /// keeps Codex's Actual hooks in `$CODEX_HOME/hooks.json`. The plugin runs
    /// it when a session starts. It prints nothing on stdout and always exits
    /// 0. See https://docs.actual.ai/install-plugin#updates-in-claude-code.
    #[command(hide = true)]
    Update(UpdateArgs),

    /// Internal: look up the latest published version once, record it in the
    /// update-check cache, then exit.
    ///
    /// Started as a detached child after a command that shows the update
    /// notice, so no command waits on the registry. Hidden from `--help`; not
    /// a user-facing command.
    #[command(name = "__update-check", hide = true)]
    UpdateCheck,
}

/// Arguments for the `advisor` command
#[derive(Parser, Debug)]
pub struct AdvisorArgs {
    /// The architecture question to ask the Advisor. Optional when a scope
    /// command is used on its own: `--show-scope`, or a `--repo` value with no
    /// question (which just changes the remembered scope).
    #[arg(value_name = "QUERY", required_unless_present_any = ["show_scope", "repo"])]
    pub query: Option<String>,

    /// Advisor API base URL (e.g. http://localhost:3099 for the mock).
    /// Defaults to the production api-service.
    #[arg(long, value_name = "URL")]
    pub api_url: Option<String>,

    /// Organization to scope the query to. Defaults to the signed-in org.
    /// Required against the dev advisor mock, which expects a UUID org id.
    /// Passing `--org` without `--repo` runs this query at the organization
    /// level (an explicit opt-out of repo scoping) without changing the
    /// remembered scope.
    #[arg(long, value_name = "ORG_ID")]
    pub org: Option<String>,

    /// Scope the query to a specific repository in Actual AI, given either as its
    /// name (e.g. `actual-cli`, or `owner/actual-cli` to disambiguate a name
    /// shared across owners) or as its UUID. A name is resolved to a repo id via
    /// the connected-repos API; an unrecognized name fails with the list of
    /// repositories you can choose from. When omitted, the repository is
    /// found the way `actual repo show` finds it; if nothing matches
    /// (or the match is ambiguous), the query runs at the organization level.
    ///
    /// The chosen scope is remembered per repository for later `actual advisor`
    /// calls from the same working tree (see `--show-scope`). Two values are
    /// reserved keywords: `none` pins the scope to the organization level (opt
    /// out of repo scoping), and `auto` forgets the pin and reverts to
    /// git-remote auto-detection. To scope to a repository literally named
    /// `none` or `auto`, pass its UUID or `owner/name` form.
    #[arg(long, value_name = "REPO")]
    pub repo: Option<String>,

    /// Print the remembered advisor scope for the current repository and exit,
    /// without asking a question.
    #[arg(long)]
    pub show_scope: bool,
}

/// Arguments for the `mint-token` command — the fully-headless RFC 7523
/// jwt-bearer client. Every input comes from a flag, an environment variable,
/// or a file: no browser, no prompt. The private key is read from a file
/// (`--key` / `ACTUAL_SERVICE_ACCOUNT_KEY_FILE`) or, preferably, from the
/// `ACTUAL_SERVICE_ACCOUNT_KEY` environment variable so it never lands on argv.
#[derive(Parser, Debug)]
pub struct MintTokenArgs {
    /// Service-account id (a UUID). Becomes the assertion `iss`/`sub`.
    #[arg(long, value_name = "UUID", env = "ACTUAL_SERVICE_ACCOUNT_ID")]
    pub service_account_id: String,

    /// Registered key id, placed in the assertion header so the server picks
    /// the matching public key.
    #[arg(long, value_name = "KID", env = "ACTUAL_SERVICE_ACCOUNT_KID")]
    pub kid: String,

    /// Path to the service-account PRIVATE key in PEM (RSA for RS256, EC P-256
    /// for ES256). An EC key must be PKCS#8 ("BEGIN PRIVATE KEY"); SEC1 ("BEGIN
    /// EC PRIVATE KEY", what `openssl ecparam -genkey` writes) is refused, so
    /// convert it first with `openssl pkcs8 -topk8 -nocrypt`. Alternatively set
    /// `ACTUAL_SERVICE_ACCOUNT_KEY` to the PEM contents directly — preferred
    /// with a secret manager, and it keeps the key off argv.
    #[arg(long, value_name = "PATH", env = "ACTUAL_SERVICE_ACCOUNT_KEY_FILE")]
    pub key: Option<std::path::PathBuf>,

    /// Signing algorithm (`rs256` or `es256`). Inferred from the key when
    /// omitted. `HS*`/`none` are refused.
    #[arg(long, value_name = "ALG")]
    pub alg: Option<String>,

    /// OAuth issuer base URL; the token endpoint is `<issuer>/api/oauth/token`.
    /// Defaults to the production server, falling back through
    /// `ACTUAL_AUTH_URL`. Override for staging or a local server.
    #[arg(long, value_name = "URL")]
    pub issuer: Option<String>,

    /// Assertion audience. Defaults to the resolved issuer origin, which the
    /// server accepts alongside `<issuer>/api/oauth/token`.
    #[arg(long, value_name = "URL")]
    pub aud: Option<String>,

    /// Requested scope (repeatable), a subset of the principal's grant (e.g.
    /// `adr:query`, `adr:review`). When omitted the server mints the
    /// principal's full whitelist.
    #[arg(long = "scope", value_name = "SCOPE")]
    pub scopes: Vec<String>,

    /// Assertion lifetime in seconds, clamped to 1..=300. Default 60, which an
    /// explicit `0` also selects.
    #[arg(long, value_name = "SECONDS", default_value_t = 60)]
    pub assertion_ttl_seconds: u64,

    /// Print the full token response as one line of JSON instead of just the
    /// raw access token.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for the `adr-bot` command
#[derive(Parser, Debug, Clone)]
pub struct SyncArgs {
    /// Show summary of what would change without writing files
    #[arg(long)]
    pub dry_run: bool,

    /// With --dry-run, output the full rendered file to stdout
    #[arg(long, requires = "dry_run")]
    pub full: bool,

    /// Skip user confirmation and force fresh analysis and tailoring (bypass all caches)
    #[arg(long)]
    pub force: bool,

    /// Clear remembered ADR rejections and show all ADRs again
    #[arg(long)]
    pub reset_rejections: bool,

    /// Target a specific sub-project in a monorepo (can be repeated)
    #[arg(long = "project", value_name = "PATH")]
    pub projects: Vec<String>,

    /// Override Claude Code model (e.g., "sonnet", "opus")
    #[arg(long, value_parser = parse_model)]
    pub model: Option<String>,

    /// Override the ADR bank API endpoint
    #[arg(long)]
    pub api_url: Option<String>,

    /// Show detailed progress and Claude Code output
    #[arg(long)]
    pub verbose: bool,

    /// Skip the local tailoring step; use ADRs as-is from the bank
    #[arg(long)]
    pub no_tailor: bool,

    /// Maximum budget per tailoring invocation (USD)
    #[arg(long, value_parser = parse_budget, allow_hyphen_values = true)]
    pub max_budget_usd: Option<f64>,

    /// Disable the ratatui TUI and use plain line output instead
    #[arg(long)]
    pub no_tui: bool,

    /// Output file format to generate.
    ///
    /// Supported values:
    ///   claude-md    — write CLAUDE.md (default, for Claude Code)
    ///   agents-md    — write AGENTS.md (for Codex CLI and compatible tools)
    ///   cursor-rules — write .cursor/rules/actual-policies.mdc (for Cursor IDE)
    ///
    /// Examples:
    ///   actual adr-bot --output-format agents-md
    ///   actual adr-bot --output-format cursor-rules
    ///
    /// Can also be set permanently via: actual config set output_format agents-md
    #[arg(long, value_enum, value_name = "FORMAT")]
    pub output_format: Option<OutputFormat>,

    /// AI backend to use for tailoring.
    ///
    /// Supported values:
    ///   claude-cli     — Claude Code CLI subprocess (default)
    ///   anthropic-api  — Anthropic Messages API (requires ANTHROPIC_API_KEY)
    ///   openai-api     — OpenAI Responses API (requires OPENAI_API_KEY)
    ///   codex-cli      — Codex CLI subprocess (requires codex binary)
    ///   cursor-cli     — Cursor CLI subprocess (requires agent binary)
    ///
    /// Can also be set permanently via: actual config set runner anthropic-api
    #[arg(long, value_enum, value_name = "RUNNER")]
    pub runner: Option<RunnerChoice>,

    /// Stream Claude Code subprocess stderr to the display in real time.
    ///
    /// When the 30-second hang warning fires, stderr output captured so far
    /// is shown. Without this flag only a generic tip is displayed.
    ///
    /// Useful for diagnosing hangs — permission prompts, auth failures, and
    /// other Claude Code diagnostics appear on stderr.
    #[arg(long)]
    pub show_errors: bool,
}

/// Arguments for the `login` command
#[derive(Parser, Debug)]
pub struct LoginArgs {
    /// Organization to sign in to. Required for accounts that belong to more
    /// than one organization; single-org accounts are auto-selected. If you
    /// belong to multiple orgs and the browser does not prompt within ~3
    /// minutes, pass `--org` explicitly.
    #[arg(long, value_name = "ORG_ID")]
    pub org: Option<String>,

    /// Auth server base URL. Defaults to the production OAuth server
    /// (https://app.actual.ai); falls back through the ACTUAL_AUTH_URL env var.
    /// Override for staging (https://app.staging.actual.ai) or the local mock
    /// (http://localhost:4000).
    #[arg(long, value_name = "URL")]
    pub api_url: Option<String>,

    /// Print the sign-in URL instead of opening a browser (useful over SSH).
    #[arg(long)]
    pub no_browser: bool,

    /// Use the browserless device-authorization flow (RFC 8628): print a short
    /// code + URL for a person to approve on any device, then poll for the
    /// session. For a human signing in from a remote or SSH shell with no local
    /// browser — a person must approve the code, so this is not an unattended
    /// path (CI has no approver; use `auth create-token` there instead). `--org`
    /// is ignored in this mode (the org is selected on the approval page).
    #[arg(long, hide = true)]
    pub device: bool,
}

/// Arguments for the `report-bug` command
///
/// Without `--send` nothing leaves this machine: the command prints the exact
/// report and its id. `--send <id>` sends it, and only when the report built
/// from the same arguments still has that id. Nothing is read from disk.
#[derive(Parser, Debug)]
pub struct ReportBugArgs {
    /// What went wrong, in your own words. Secrets, emails and home paths
    /// are removed before it is shown or sent.
    #[arg(long, value_parser = parse_non_empty_selection_value)]
    pub summary: String,
    /// The error actual printed, redacted the same way and cut to 2,000
    /// characters
    #[arg(long)]
    pub error: Option<String>,
    /// The actual command that failed, such as "plan-check --plan-file x.md";
    /// only its subcommand and flag names are kept
    #[arg(long)]
    pub command: Option<String>,
    /// A rule the bug involves, as <doc-slug>::<rule-id> (or the rules
    /// brief's <doc-slug>/<rule-id>); repeatable, up to 20
    #[arg(long = "rule", value_parser = parse_report_rule)]
    pub rules: Vec<String>,
    /// The failing command's exit code
    #[arg(long, allow_hyphen_values = true, value_parser = clap::value_parser!(i32).range(-1..=255))]
    pub exit_code: Option<i32>,
    /// Send the report shown with this id
    #[arg(long, value_name = "REPORT_ID")]
    pub send: Option<String>,
    /// Machine-readable output on stdout
    #[arg(long)]
    pub json: bool,
}

/// A rule key for `report-bug --rule`: `<doc-slug>::<rule-id>`, or the
/// `<doc-slug>/<rule-id>` form the rules brief prints.
fn parse_report_rule(s: &str) -> Result<String, String> {
    let key = match s.split_once("::") {
        Some(_) => s.to_string(),
        None => s.replacen('/', "::", 1),
    };
    let valid = key.split_once("::").is_some_and(|(doc, rule)| {
        (1..=120).contains(&doc.len())
            && doc
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && (1..=40).contains(&rule.len())
            && rule.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    });
    if valid {
        Ok(key)
    } else {
        Err(format!(
            "'{s}' is not a rule key: expected <doc-slug>::<rule-id>, as plan-check --json \
             prints them (doc_slug and rule_id)"
        ))
    }
}

/// Arguments for the `whoami` command
#[derive(Parser, Debug)]
pub struct WhoamiArgs {
    /// Ask the auth server whether the sign-in still works, renewing the
    /// access token first when it is about to expire. Exits 2 when the server
    /// no longer accepts the sign-in, and 3 when the server can't be reached
    /// or fails. Without this flag, `whoami` reads only the local credentials.
    /// With ACTUAL_TOKEN set, asks Actual AI who the token belongs to now,
    /// whatever was cached.
    #[arg(long)]
    pub check: bool,
}

/// Arguments for the `auth` command group.
///
/// With no subcommand, `actual auth` keeps its original behavior — a check of
/// the underlying coding-agent runner (e.g. `claude auth status`). The
/// `create-token` subcommand mints a scoped Actual AI platform token.
#[derive(Parser, Debug)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: Option<AuthCommand>,
}

#[derive(Subcommand, Debug)]
pub enum AuthCommand {
    /// Mint a scoped personal access token for non-interactive (CI / agent) use
    CreateToken(CreateTokenArgs),
}

/// Arguments for `auth create-token`.
#[derive(Parser, Debug)]
pub struct CreateTokenArgs {
    /// Label identifying this token and the agent that will use it.
    ///
    /// Mint a DEDICATED token per agent (do not share the human's interactive
    /// login session) so every action is attributable and the credential can be
    /// revoked on its own.
    #[arg(long, value_name = "NAME")]
    pub name: String,

    /// Scopes to grant, comma- or space-separated
    /// (e.g. `--scopes adr:query,adr:review`).
    #[arg(long, value_name = "SCOPE", value_delimiter = ',', required = true, num_args = 1..)]
    pub scopes: Vec<String>,

    /// Issuance API base URL. Defaults to the api-service; falls back through
    /// the `ACTUAL_API_URL` env var. Point at a local mock for testing.
    #[arg(long, value_name = "URL")]
    pub api_url: Option<String>,
}

/// Arguments for the `status` command
#[derive(Parser, Debug)]
pub struct StatusArgs {
    /// Show full cached analysis and ADR counts
    #[arg(long)]
    pub verbose: bool,
}

/// Arguments for the `config` command
#[derive(Parser, Debug)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigAction,
}

#[derive(Subcommand, Debug)]
pub enum ConfigAction {
    /// Print current configuration
    Show,
    /// Set a configuration value (supports dotpath, e.g., options.batch_size)
    Set(ConfigSetArgs),
    /// Print config file location
    Path,
}

/// Arguments for the `strict` command
#[derive(Parser, Debug)]
pub struct StrictArgs {
    /// Turn strict mode on or off
    #[arg(value_enum)]
    pub state: Option<StrictState>,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictState {
    On,
    Off,
}

/// Arguments for `config set`
#[derive(Parser, Debug)]
pub struct ConfigSetArgs {
    /// Configuration key (dotpath notation)
    pub key: String,
    /// Configuration value
    pub value: String,
    /// Apply the value to the repository at the current directory only
    /// (supported for `rules_min_score`, whose useful value depends on the
    /// rule set)
    #[arg(long)]
    pub repo: bool,
}

/// Arguments for the `cache` command
#[derive(Parser, Debug)]
pub struct CacheArgs {
    #[command(subcommand)]
    pub action: CacheAction,
}

#[derive(Subcommand, Debug)]
pub enum CacheAction {
    /// Clear all cached data (analysis and tailoring results)
    Clear,
}

/// Arguments for the `adr` command
#[derive(Parser, Debug)]
#[command(
    after_help = "Signed out, the commands work on the decision files in docs/adr/. After \
    `actual login` they work on your organization's decisions in Actual AI; unpublish, \
    restore, accept, reject, create --file and create --all need it. check, discover, normalize \
    and refresh read the files either way. See \
    https://docs.actual.ai/guides/write-and-draft-decisions."
)]
pub struct AdrArgs {
    #[command(subcommand)]
    pub action: AdrAction,
}

#[derive(Subcommand, Debug)]
pub enum AdrAction {
    /// Write a new decision: a file in docs/adr/ signed out, a decision in
    /// Actual AI signed in
    #[command(visible_alias = "new")]
    Create(AdrCreateArgs),

    /// Check decision files with Actual AI's save rules and list likely
    /// duplicates
    Check(AdrCheckArgs),

    /// Sort every ADR under docs/adr/, except work in progress under
    /// docs/adr/drafts/, by state: synced by Actual AI, managed by this CLI,
    /// stale, or written elsewhere and not yet normalized. Also lists files
    /// that read as ADRs outside docs/adr/, in other ADR tools' folders and
    /// the rest of docs/, to move into docs/adr/
    Discover(AdrDiscoverArgs),

    /// Convert ADRs written elsewhere to Actual's format and write their
    /// rule files, or re-index those whose doc changed
    Normalize(AdrNormalizeArgs),

    /// List decisions: the files in docs/adr/ signed out, except work in
    /// progress under docs/adr/drafts/; your organization's decisions signed
    /// in
    List(AdrListArgs),

    /// Show one decision with its policies
    Show(AdrShowArgs),

    /// Change a decision's title, context, policies, levels or scope
    Update(AdrUpdateArgs),

    /// Publish a decision so it governs
    Publish(AdrIdArgs),

    /// Move a decision in Actual AI back to draft
    Unpublish(AdrIdArgs),

    /// Delete a decision: its file signed out; signed in, archive it as
    /// Delete does in the web app (`restore` undoes it)
    Delete(AdrIdArgs),

    /// Restore an archived decision in Actual AI
    Restore(AdrIdArgs),

    /// Accept a suggestion in Actual AI
    #[command(mut_arg("id", |id| id.help(
        "The suggestion's id, as `actual adr list` prints it. When a change to a rule waits for review, \
         the change's id, which `actual adr show` prints as \"Open change\""
    )))]
    Accept(AdrIdArgs),

    /// Reject a suggestion in Actual AI, with a reason
    Reject(AdrRejectArgs),

    /// Bring .actual/rules/ in step with docs/adr/ (signed out) or with
    /// Actual AI (signed in), as the plugin's hooks do before their own work
    Refresh(AdrRefreshArgs),
}

/// Arguments for `repo`
#[derive(Parser, Debug)]
#[command(
    after_help = "Signed in, `actual login`, `actual adr create` and `actual adr refresh` add \
    a checkout with decisions on their own, except under CI. A checkout finds its repository \
    through --repo, then its origin remote by host, owner and name, then .actual/repo.json, \
    then its other remotes (upstream first), then its first commit. See \
    https://docs.actual.ai/guides/share-decisions-with-your-team."
)]
pub struct RepoArgs {
    #[command(subcommand)]
    pub action: Option<RepoAction>,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

#[derive(Subcommand, Debug)]
pub enum RepoAction {
    /// Show which repository this checkout uses, and why
    Show(RepoShowArgs),

    /// Add this checkout's repository to your organization in Actual AI and
    /// upload the decisions under docs/adr/
    Add(RepoAddArgs),

    /// Point this checkout at a repository in your organization, by writing
    /// .actual/repo.json
    Link(RepoLinkArgs),

    /// Internal: upload the decisions under docs/adr/ after a refresh added
    /// the repository. Started detached by `adr refresh`; not a user-facing
    /// command.
    #[command(name = "__upload", hide = true)]
    Upload(RepoUploadArgs),
}

/// Arguments for the internal `repo __upload`
#[derive(Parser, Debug)]
pub struct RepoUploadArgs {
    #[arg(long, value_name = "PATH")]
    pub root: std::path::PathBuf,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `repo show`
#[derive(Parser, Debug)]
pub struct RepoShowArgs {
    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `repo add`
#[derive(Parser, Debug)]
pub struct RepoAddArgs {
    /// Give this checkout a repository of its own, for its origin remote,
    /// even when it uses another's decisions now, as a fork does. From then
    /// on, the origin remote finds it; .actual/repo.json is left as it is.
    #[arg(long)]
    pub separate: bool,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `repo link`
#[derive(Parser, Debug)]
pub struct RepoLinkArgs {
    /// The repository: its id, as the web app shows it, or `owner/name`.
    #[arg(value_name = "REPO")]
    pub repo: String,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Options shared by the `adr` commands that call Actual AI.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct AdrApiOptions {
    /// API base URL. Defaults to `ACTUAL_API_URL`, then production.
    #[arg(long, value_name = "URL", hide = true)]
    pub api_url: Option<String>,

    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// The decision content `adr create` writes or sends without a file.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct AdrContentArgs {
    /// Why the decision is needed: one point per flag.
    #[arg(long = "context", value_name = "POINT")]
    pub context: Vec<String>,

    /// A policy as `LEVEL: statement`, one per flag. LEVEL is MUST, MUST NOT,
    /// SHOULD, SHOULD NOT or MAY.
    #[arg(long = "policy", value_name = "POLICY")]
    pub policies: Vec<String>,
}

/// Arguments for `adr check`
#[derive(Parser, Debug)]
pub struct AdrCheckArgs {
    /// Decision files to check. Defaults to every file under docs/adr/ that
    /// carries an ADR header.
    #[arg(value_name = "FILE")]
    pub files: Vec<std::path::PathBuf>,

    /// Compare only with this repository's files, not with your decisions in
    /// Actual AI, even when signed in.
    #[arg(long)]
    pub no_cloud: bool,

    /// Repository in Actual AI to compare with: its name, owner/name or id.
    /// Defaults to the checkout's (see `actual repo show`).
    #[arg(long, value_name = "REPO")]
    pub repo: Option<String>,

    /// Repository root to read. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub root: Option<std::path::PathBuf>,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `adr discover`
#[derive(Parser, Debug)]
pub struct AdrDiscoverArgs {
    /// Don't compare synced decisions with Actual AI, even when signed in.
    #[arg(long)]
    pub no_cloud: bool,

    /// Repository in Actual AI to compare with: its name, owner/name or id.
    /// Defaults to the checkout's (see `actual repo show`).
    #[arg(long, value_name = "REPO")]
    pub repo: Option<String>,

    /// Repository root to read. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub root: Option<std::path::PathBuf>,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `adr normalize`
#[derive(Parser, Debug)]
#[command(group(clap::ArgGroup::new("which").required(true).args(["files", "all"])))]
pub struct AdrNormalizeArgs {
    /// Decision docs under docs/adr/ to normalize or re-index. A doc under
    /// docs/adr/drafts/ is refused (exit 2) as work in progress: move it into
    /// docs/adr/ first.
    #[arg(value_name = "FILE")]
    pub files: Vec<std::path::PathBuf>,

    /// Every doc `actual adr discover` says needs normalizing or re-indexing.
    #[arg(long)]
    pub all: bool,

    /// Show what would be written, and write nothing: each converted doc as a
    /// diff, and which rule files would be written or re-indexed.
    #[arg(long)]
    pub dry_run: bool,

    /// Ask nothing: an open question takes its safe answer, which writes the
    /// decision as a draft, and a file with no policy is left alone.
    #[arg(long)]
    pub yes: bool,

    /// A JSON file of extractions, keyed by each doc's path from the
    /// repository root, used instead of a model. Each field an extraction
    /// sets replaces what the doc's layout gave.
    #[arg(long, value_name = "FILE")]
    pub extracted: Option<std::path::PathBuf>,

    /// A JSON file of answers to the questions a previous run asked, keyed
    /// the same way.
    #[arg(long, value_name = "FILE")]
    pub answers: Option<std::path::PathBuf>,

    /// Rename each normalized doc to the `<id>-<title>.md` name Actual AI's
    /// sync uses. By default it keeps its name, so links to it still work.
    #[arg(long)]
    pub rename: bool,

    /// Also convert ADRs `actual adr-bot` wrote. Their `.claude/rules/` files
    /// are left as they are.
    #[arg(long)]
    pub legacy: bool,

    /// Write a doc that looks like a decision the repository has already.
    #[arg(long)]
    pub allow_duplicate: bool,

    /// Never call a model; a doc whose policies can't be read without one
    /// asks for them instead.
    #[arg(long)]
    pub no_model: bool,

    /// Runner for extracting decisions written as prose. Probed
    /// automatically when omitted.
    #[arg(long, value_enum)]
    pub runner: Option<RunnerChoice>,

    /// Model for that runner, overriding the configured one.
    #[arg(long)]
    pub model: Option<String>,

    /// Save each decision written to Actual AI too, as `actual adr create
    /// --file` does. Needs `actual login`.
    #[arg(long)]
    pub push: bool,

    /// Connected repository for --push: its name, owner/name or id.
    #[arg(long, value_name = "REPO", requires = "push")]
    pub repo: Option<String>,

    /// How --push saves an accepted doc, as `create --status` does:
    /// `accepted` governs at once, `draft` waits for a publish. Defaults to
    /// accepted at a terminal and draft when no person is at one or a coding
    /// agent (Claude Code, Codex or Cursor) runs it. A doc
    /// normalized as a draft is saved as one either way.
    #[arg(long, value_enum, requires = "push")]
    pub status: Option<crate::api::adr_types::SaveStatus>,

    /// Repository root to read. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub root: Option<std::path::PathBuf>,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `adr list`
#[derive(Parser, Debug)]
pub struct AdrListArgs {
    /// Repository in Actual AI: its name, owner/name or id. Defaults to the
    /// checkout's (see `actual repo show`), else the whole organization.
    #[arg(long, value_name = "REPO")]
    pub repo: Option<String>,

    /// Only decisions in this list of the web app's decisions page.
    #[arg(long, value_enum)]
    pub state: Option<crate::api::adr_types::DecisionState>,

    /// Decisions per page, 1 to 200.
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=200))]
    pub limit: u32,

    /// Decisions to skip, for the next page.
    #[arg(long, default_value_t = 0)]
    pub offset: u64,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `adr show`
#[derive(Parser, Debug)]
pub struct AdrShowArgs {
    /// The decision's id, as `actual adr list` prints it.
    #[arg(value_name = "ID")]
    pub id: String,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `adr create`, also `adr new`
#[derive(Parser, Debug, Default)]
#[command(group(clap::ArgGroup::new("source").required(true).args(["title", "title_flag", "file", "all"])))]
pub struct AdrCreateArgs {
    /// The decision's title, on one line.
    #[arg(value_name = "TITLE", conflicts_with = "title_flag")]
    pub title: Option<String>,

    /// The title as a flag, the way `create` took it before `new` became its
    /// alias.
    #[arg(id = "title_flag", long = "title", value_name = "TITLE")]
    pub title_flag: Option<String>,

    /// Signed in: a decision file to send, such as one under docs/adr/. An
    /// accepted save renames its pair to the file names Actual AI's sync
    /// uses for the new decision; a draft leaves both files as they are.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["title", "title_flag", "context", "policies", "deciders", "scope"]
    )]
    pub file: Option<std::path::PathBuf>,

    #[command(flatten)]
    pub content: AdrContentArgs,

    /// Signed out: who made the decision, for the file's Deciders line.
    #[arg(long, value_name = "NAMES")]
    pub deciders: Option<String>,

    /// A path the decision applies to, relative to the repository root, one
    /// per flag; a leading `!` excludes. Leave it out for the whole
    /// repository.
    #[arg(long = "scope", value_name = "GLOB")]
    pub scope: Vec<String>,

    /// `accepted` governs at once; `draft` is read by no check until it's
    /// published, and signed out, or signed in where the checkout's repository
    /// isn't in Actual AI, it is written under docs/adr/ with no rule file.
    /// Without it, `create` saves an accepted decision at a terminal,
    /// and a draft when no person is at one or in a coding agent's shell
    /// (Claude Code, Codex or Cursor). Under docs/adr/, a script's `create`
    /// still saves an accepted one.
    #[arg(long, value_enum)]
    pub status: Option<crate::api::adr_types::SaveStatus>,

    /// Repository root: where a signed-out create writes, and the checkout
    /// whose repository in Actual AI `create` uses signed in.
    /// Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub root: Option<std::path::PathBuf>,

    /// Signed in: the repository in Actual AI, by its name, owner/name or id.
    /// Defaults to the checkout's (see `actual repo show`); when it isn't in
    /// Actual AI yet, `create` adds it, and where it can't (under CI or after
    /// a removal) writes into docs/adr/ as it does signed out.
    #[arg(long, value_name = "REPO")]
    pub repo: Option<String>,

    /// Save it even if the repository has decisions that look the same: in
    /// Actual AI, or under docs/adr/ when `create` writes there.
    #[arg(long)]
    pub allow_duplicate: bool,

    /// Signed in: send every decision file under docs/adr/, except work in
    /// progress under docs/adr/drafts/, that Actual AI doesn't have yet, one
    /// at a time, keyed on its path. Each keeps the status its header names:
    /// an accepted one is published at once, with or without a terminal, and
    /// a draft, proposed, pending, review, open or wip one becomes a draft.
    #[arg(
        long,
        conflicts_with_all = ["context", "policies", "deciders", "scope", "status"]
    )]
    pub all: bool,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

impl AdrCreateArgs {
    /// The title, given as the argument or as `--title`.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref().or(self.title_flag.as_deref())
    }
}

/// Arguments for `adr update`
#[derive(Parser, Debug)]
#[command(group(
    clap::ArgGroup::new("change")
        .required(true)
        .multiple(true)
        .args(["title", "context", "policies", "levels", "scope", "clear_scope"])
))]
pub struct AdrUpdateArgs {
    /// The decision's id, as `actual adr list` prints it.
    #[arg(value_name = "ID")]
    pub id: String,

    /// A new title.
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// A new context, one point per flag; replaces the old one.
    #[arg(long = "context", value_name = "POINT")]
    pub context: Vec<String>,

    /// The whole policy list after the change, one `LEVEL: statement` per
    /// flag. Prefix a policy's id and `=` to keep it (`<id>=MUST: …`); a new
    /// policy has no id, and a policy you leave out is removed.
    #[arg(long = "policy", value_name = "POLICY", conflicts_with = "levels")]
    pub policies: Vec<String>,

    /// Change one policy's level, as `<policy id>=LEVEL`, one per flag.
    #[arg(long = "level", value_name = "ID=LEVEL")]
    pub levels: Vec<String>,

    /// The paths the decision applies to after the change, one per flag; a
    /// leading `!` excludes.
    #[arg(long = "scope", value_name = "GLOB", conflicts_with = "clear_scope")]
    pub scope: Vec<String>,

    /// Apply the decision to its whole root again.
    #[arg(long)]
    pub clear_scope: bool,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `adr publish`, `unpublish`, `delete`, `restore` and
/// `accept`
#[derive(Parser, Debug)]
pub struct AdrIdArgs {
    /// The decision's id, as `actual adr list` prints it.
    #[arg(value_name = "ID")]
    pub id: String,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `adr refresh`
#[derive(Parser, Debug, Default)]
pub struct AdrRefreshArgs {
    /// Repository root. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub root: Option<std::path::PathBuf>,

    /// The longest a signed-in refresh waits for Actual AI, in
    /// milliseconds. Past it the rule files stay as they are until the next
    /// refresh.
    #[arg(
        long,
        value_name = "MS",
        default_value_t = 1000,
        value_parser = clap::value_parser!(u64).range(1..=60_000)
    )]
    pub timeout_ms: u64,

    /// Read every decision, not only those changed since the last read: the
    /// background read a cut-off refresh starts.
    #[arg(long, hide = true)]
    pub full: bool,

    /// Rewrite every rule file that differs from its decision, whoever wrote
    /// it, and list the files rewritten. Without it, a rule file is
    /// rewritten only when its decision changed.
    #[arg(long)]
    pub rewrite: bool,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for `adr reject`
#[derive(Parser, Debug)]
pub struct AdrRejectArgs {
    /// The suggestion's id, as `actual adr list` prints it. When a change to
    /// a rule waits for review, the change's id, which `actual adr show`
    /// prints as "Open change".
    #[arg(value_name = "ID")]
    pub id: String,

    /// Why it was rejected, saved with the decision: up to 10,000
    /// characters.
    #[arg(long, value_name = "TEXT", value_parser = parse_reject_reason)]
    pub reason: String,

    #[command(flatten)]
    pub api: AdrApiOptions,
}

/// Arguments for the `rules` command
#[derive(Parser, Debug)]
pub struct RulesArgs {
    #[command(subcommand)]
    pub action: RulesAction,
}

#[derive(Subcommand, Debug)]
pub enum RulesAction {
    /// List the rule documents under `.actual/rules/`
    Ls(RulesLsArgs),

    /// Build or refresh the scope index over `.actual/rules/`
    Index(RulesIndexArgs),

    /// Select the rule documents that govern a plan, or a path with no plan
    Select(RulesSelectArgs),

    /// Score the scope index against the filename scan on a golden set
    Eval(RulesEvalArgs),

    /// The rules governing one file, for a Claude Code hook
    Brief(RulesBriefArgs),

    /// Answer the Stop hook's question: which of this session's ADRs shaped
    /// this turn's change, and where
    ReportUse(RulesReportUseArgs),
}

/// Arguments for `rules report-use`
///
/// The coding agent runs this once per turn, when the Stop hook asks it which
/// ADRs it used. Each claim names an ADR and a line: one the turn added or
/// changed, or one of the plan `plan-check` judged this turn. The answer and
/// the lines it quotes stay on this machine; the CLI checks each claim and
/// sends whether it held, plus the file a diff claim names when signed in.
#[derive(Parser, Debug)]
pub struct RulesReportUseArgs {
    /// The Claude Code session the question was asked in.
    #[arg(long, value_name = "ID")]
    pub claude_session: String,

    /// The turn token the question named.
    #[arg(long, value_name = "TOKEN")]
    pub turn: String,

    /// An ADR you used and the line that best shows its effect, as
    /// `<adr>=<repo-relative-path>:<line>`. Repeat for each ADR.
    #[arg(long = "claim", value_name = "ADR=FILE:LINE")]
    pub claims: Vec<String>,

    /// An ADR and the line of this turn's plan it shaped, as `<adr>=<line>`.
    #[arg(long = "plan-claim", value_name = "ADR=LINE")]
    pub plan_claims: Vec<String>,

    /// No ADR shaped this turn's change. With no claim and no `--none`, the
    /// claims are read as JSON from stdin.
    #[arg(long, conflicts_with_all = ["claims", "plan_claims"])]
    pub none: bool,

    /// Repository root. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// Rule directory, when it is not `<repo>/.actual/rules`.
    #[arg(long, value_name = "PATH")]
    pub rules_dir: Option<std::path::PathBuf>,
}

/// Arguments for `rules brief`
///
/// The hook this serves runs on every file an agent reads, so every default
/// here is a budget: `--limit` counts decisions, `--rules-per-decision` caps
/// what each one contributes, and `--max-chars` caps the whole brief.
///
/// The `after_help` carries a capability marker, `adr-header-v2`, which the
/// Actual Skill greps for in `rules brief --help` to learn that this CLI reads
/// ADR file header v2 (`have_adr_v2` in its `bootstrap.sh`), the same way it
/// probes `UserPromptSubmit` in `impl-check --help`. A test pins the literal;
/// do not reword it without changing the skill's probe in step.
#[derive(Parser, Debug)]
#[command(
    after_help = "Rule files: reads ADR file header v2 (YAML frontmatter) as well as \
    the original format. Capability marker: adr-header-v2"
)]
pub struct RulesBriefArgs {
    /// Read a Claude Code hook envelope from stdin and emit the hook's JSON
    /// contract on stdout.
    ///
    /// `PostToolUse` on `Read` is the main path: context delivered there
    /// reaches the model before its first edit. `PreToolUse` on `Edit` or
    /// `Write` is the reminder for files that were never read. Every failure
    /// degrades to empty stdout and exit 0, except a reply that can't be
    /// written, which exits 5 and is sent again on the next read.
    #[arg(long)]
    pub claude_hook: bool,

    /// Answer a Claude Code `SessionStart` envelope on stdin: when the
    /// session's context was emptied (`compact` or `clear`), forget which
    /// decisions were briefed so they are briefed again. Prints nothing and
    /// always exits 0.
    #[arg(long, conflicts_with_all = ["claude_hook", "file"])]
    pub claude_session_start: bool,

    /// Read a Codex hook envelope from stdin and emit the hook's JSON contract.
    ///
    /// Codex has no file-reading tool, so `PostToolUse` on `Bash` is the read
    /// path: the files a read-only shell command names (`cat`, `sed -n`,
    /// `head`, `grep`, ...) are briefed. `PreToolUse` on `apply_patch` briefs
    /// the files a patch adds or updates. Every failure degrades to empty
    /// stdout and exit 0, except a reply that can't be written, which exits 5
    /// and is sent again on the next read. Capability marker: codex-hook
    #[arg(long, conflicts_with_all = ["claude_hook", "claude_session_start", "file"])]
    pub codex_hook: bool,

    /// `--claude-session-start` for a Codex `SessionStart` envelope.
    #[arg(long, conflicts_with_all = ["claude_hook", "claude_session_start", "codex_hook", "file"])]
    pub codex_session_start: bool,

    /// The file to brief, in direct mode. Ignored under `--claude-hook` and
    /// `--codex-hook`, which take the path from the envelope.
    #[arg(long, value_name = "PATH")]
    pub file: Option<String>,

    /// Repository root. Defaults to `<root>` when `--rules-dir` is
    /// `<root>/.actual/rules`, then to the envelope's `cwd` under
    /// `--claude-hook`, else the current directory.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// Rule directory, when it is not `<repo>/.actual/rules`.
    #[arg(long, value_name = "PATH")]
    pub rules_dir: Option<std::path::PathBuf>,

    /// Maximum number of decisions to brief.
    #[arg(long, default_value_t = 2)]
    pub limit: usize,

    /// Maximum number of rules to carry per decision.
    #[arg(long, default_value_t = 8)]
    pub rules_per_decision: usize,

    /// Maximum size of the whole brief, in characters. Rules are dropped
    /// whole, lowest-ranked first, and the brief says how many decisions it left out.
    #[arg(long, default_value_t = crate::rules::brief::DEFAULT_MAX_CHARS)]
    pub max_chars: usize,

    /// Score a document must reach to be briefed at all. Defaults to the
    /// repository's floor from `config set --repo rules_min_score`, then the
    /// user-wide `rules_min_score` config key, or to no floor.
    #[arg(
        long,
        value_name = "SCORE",
        value_parser = parse_min_score,
        allow_hyphen_values = true
    )]
    pub min_score: Option<f64>,

    /// Stop briefing once this many characters of briefs have been delivered
    /// in one session, counted across every agent in it. The first brief that
    /// would cross the line is dropped whole and replaced, once, by a note
    /// saying briefing has stopped; 0 turns briefing off. Hook modes only,
    /// and only with a `session_id`; unset means no cap. `actual hook` sets it
    /// from `ACTUAL_RULES_BRIEF_MAX_SESSION_CHARS`, else 48000.
    #[arg(long, value_name = "CHARS")]
    pub max_session_chars: Option<usize>,

    /// Under `--codex-hook`, and under `actual hook` on either host, leave out
    /// the one-line `systemMessage` that tells the user which files were
    /// briefed and how many ADRs and rules the brief carried. The brief itself
    /// is unchanged.
    #[arg(long)]
    pub no_brief_notice: bool,
}

/// Arguments for the `stats` command
#[derive(Parser, Debug)]
pub struct StatsArgs {
    /// How far back to look: a count of hours, days or weeks such as `24h`,
    /// `7d` or `4w`, or `all` for everything the logs still hold
    #[arg(long, value_name = "PERIOD", default_value = "7d", value_parser = parse_since)]
    pub since: Since,

    /// Count only rounds and overrides for the rules directory inside this
    /// repository
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// Print the report as JSON
    #[arg(long)]
    pub json: bool,
}

/// The period `actual stats` reports on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Since {
    All,
    Last(chrono::TimeDelta),
}

fn parse_since(value: &str) -> Result<Since, String> {
    let value = value.trim().to_ascii_lowercase();
    if value == "all" {
        return Ok(Since::All);
    }
    let invalid = || format!("expected a period such as 24h, 7d or 4w, or all; got `{value}`");
    let split = value.char_indices().next_back().map_or(0, |(i, _)| i);
    let count: i64 = value[..split]
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(invalid)?;
    let delta = match &value[split..] {
        "h" => chrono::TimeDelta::try_hours(count),
        "d" => chrono::TimeDelta::try_days(count),
        "w" => chrono::TimeDelta::try_weeks(count),
        _ => None,
    };
    delta
        .filter(|delta| chrono::Utc::now().checked_sub_signed(*delta).is_some())
        .map(Since::Last)
        .ok_or_else(invalid)
}

/// Arguments for the `session` command
#[derive(Parser, Debug)]
pub struct SessionArgs {
    #[command(subcommand)]
    pub action: SessionAction,
}

#[derive(Subcommand, Debug)]
pub enum SessionAction {
    /// One line on the ADRs a session added to the agent's context, and the
    /// areas it worked in that no ADR covers
    Summary(SessionSummaryArgs),
}

/// Arguments for `session summary`
#[derive(Parser, Debug)]
pub struct SessionSummaryArgs {
    /// Read a Claude Code `Stop` envelope from stdin and print the line when
    /// an ADR was added, an area with no ADR found or a check counted, and the
    /// line changed since it was last shown, recording it as shown. When the
    /// rules can't be read, the line says so beside the checks. Prints nothing
    /// otherwise, and exits 0, or 5 when the line can't be written.
    #[arg(long)]
    pub claude_hook: bool,

    /// The same for a Codex `Stop` envelope, printed as the hook's
    /// `{"systemMessage": …}` reply so Codex shows it to the user.
    #[arg(long, conflicts_with = "claude_hook")]
    pub codex_hook: bool,

    /// The session to summarize, in direct mode, which prints the current
    /// line and never records it as shown. A rule set holding no decision
    /// has no line. A rules folder that can't be read gives "couldn't read
    /// the rules" beside the checks, prints the read error on stderr, and
    /// still exits 0.
    #[arg(
        long,
        value_name = "ID",
        required_unless_present_any = ["claude_hook", "codex_hook"],
        conflicts_with_all = ["claude_hook", "codex_hook"]
    )]
    pub session: Option<String>,

    /// Repository root. Defaults to the current directory, under
    /// `--claude-hook` too: the envelope's `cwd` is never read.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// In direct mode, find the repository and its rules folder from the
    /// current directory as `actual hook --host <HOST>` does, and give no
    /// line where its hooks are off or there are no rule files.
    #[arg(long, value_name = "HOST", conflicts_with_all = ["repo", "rules_dir", "claude_hook", "codex_hook"])]
    pub host: Option<HookHostName>,

    /// Rule directory, when it is not `<repo>/.actual/rules`.
    #[arg(long, value_name = "PATH")]
    pub rules_dir: Option<std::path::PathBuf>,

    /// Print the counts, the decisions added, the areas with no ADR and the
    /// line as JSON, in direct mode. When the rules can't be read, X and Y
    /// are 0 and `rules_error` says why.
    #[arg(long, conflicts_with_all = ["claude_hook", "codex_hook"])]
    pub json: bool,
}

/// Arguments for `rules ls`
#[derive(Parser, Debug)]
pub struct RulesLsArgs {
    /// Repository root to scan. Defaults to the current directory.
    #[arg(value_name = "PATH")]
    pub path: Option<std::path::PathBuf>,

    /// Print the parsed rule set as JSON instead of a panel.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `rules index`
#[derive(Parser, Debug)]
pub struct RulesIndexArgs {
    /// Repository root to scan. Defaults to the current directory.
    #[arg(value_name = "PATH")]
    pub path: Option<std::path::PathBuf>,

    /// Rebuild the index even when the cached one is still valid.
    #[arg(long)]
    pub rebuild: bool,

    /// Remove every cached scope index, including those left by other
    /// repositories, then rebuild this one.
    #[arg(long)]
    pub clear: bool,

    /// Print the index summary as JSON instead of a panel.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `rules select`
///
/// The plan text is the positional argument here, rather than the repository
/// root as in `rules ls`, because it is this command's subject. The root moves
/// to `--repo`.
#[derive(Parser, Debug)]
pub struct RulesSelectArgs {
    /// The plan to match against the rule set.
    ///
    /// Optional when at least one `--file` is given, because passing `""` to
    /// satisfy a required argument is not an interface. One of the two is
    /// still required, because a query with neither names nothing to match.
    ///
    /// Omitting it narrows the query to the path signal alone, which is rarely
    /// what you want from this command — see `--file`.
    ///
    /// As in `plan-check`, a rule file that declares languages is left out
    /// when neither a `Languages:` line in the plan nor the language of a file
    /// it or `--file` names is one of them. `--json` reports the `languages`;
    /// when the plan has no `Languages:` line and the only files named are
    /// JSON, YAML, TOML or Markdown, they're empty and nothing is left out.
    ///
    /// A blank plan beside a `--file` is accepted, as it was when the plan was
    /// required and `""` was the only path-only form. A blank plan with no
    /// `--file` is refused by `rules select` itself.
    #[arg(value_name = "PLAN", required_unless_present = "files")]
    pub plan: Vec<String>,

    /// Repository root to scan. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// A file or directory to match against the rule set. Repeatable.
    ///
    /// Adds the path signal: a document scores here when a glob in its
    /// `verify` block covers one of these paths. With a plan, these are the
    /// paths the plan touches, and both signals score.
    ///
    /// `--file` is not a stand-in for a plan. Scoring sums weighted field
    /// contributions, and with no plan text only the path field can
    /// contribute, so a rule set whose `verify` blocks name no paths returns
    /// nothing for every file — which says nothing about whether those rules
    /// govern it. To see what briefing would say for a file, run
    /// `rules brief --file <path>`: it builds its own query, and when no glob
    /// covers the file it retries with the path's words as query text.
    #[arg(
        long = "file",
        value_name = "PATH",
        value_parser = parse_non_empty_selection_value
    )]
    pub files: Vec<String>,

    /// Maximum number of rule documents to return.
    #[arg(long, default_value_t = 10)]
    pub limit: usize,

    /// Score a document must reach to be returned at all.
    ///
    /// Selection otherwise returns its cap whenever anything scored above
    /// zero, so a file no rule governs still gets the least bad few. Defaults
    /// to the repository's floor from `config set --repo rules_min_score`, then the
    /// user-wide `rules_min_score` config key, or to no floor.
    #[arg(
        long,
        value_name = "SCORE",
        value_parser = parse_min_score,
        allow_hyphen_values = true
    )]
    pub min_score: Option<f64>,

    /// Group the result by the decision each document belongs to, and count
    /// `--limit` in decisions rather than documents.
    ///
    /// A generated rule set splits one decision across many near-identical
    /// documents, so a document-level cap can spend itself on aspects of a
    /// single subject. Stage 1 only: the rank judges documents, and what is
    /// being capped here is decisions.
    #[arg(long = "by-adr")]
    pub by_adr: bool,

    /// How many candidates the deterministic prefilter retrieves before stage 2
    /// judges them. Raised to `--limit` when smaller.
    #[arg(
        long,
        default_value_t = crate::rules::scope::DEFAULT_CANDIDATES,
        conflicts_with = "by_adr"
    )]
    pub candidates: usize,

    /// Skip stage 2 and return the deterministic prefilter alone. Offline, and
    /// exactly reproducible.
    #[arg(long)]
    pub no_rank: bool,

    /// Runner to use for stage 2. Probed automatically when omitted.
    #[arg(long, value_enum, conflicts_with = "by_adr")]
    pub runner: Option<RunnerChoice>,

    /// Model for stage 2, overriding the configured one.
    #[arg(long, conflicts_with = "by_adr")]
    pub model: Option<String>,

    /// Show the signal behind every hit, and what the filename scan would have
    /// chosen instead.
    #[arg(long)]
    pub explain: bool,

    /// Print the selection as JSON instead of a panel.
    #[arg(long)]
    pub json: bool,

    /// Rebuild the index before selecting.
    #[arg(long)]
    pub rebuild: bool,
}

/// Arguments for `rules eval`
#[derive(Parser, Debug)]
pub struct RulesEvalArgs {
    /// Golden set: JSON array of `{name, plan, paths, expected}` cases.
    #[arg(long, value_name = "FILE")]
    pub golden: std::path::PathBuf,

    /// Repository root holding the rule set the golden set refers to.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// Score a document must reach to be selected, as `rules select --min-score`.
    ///
    /// Here it is a measurement knob: the floor trades recall for abstention
    /// on cases nothing governs, and this is where that trade is priced.
    #[arg(
        long,
        value_name = "SCORE",
        default_value_t = 0.0,
        value_parser = parse_min_score,
        allow_hyphen_values = true
    )]
    pub min_score: f64,

    /// Number of documents each selector may return.
    #[arg(long, default_value_t = 5)]
    pub limit: usize,

    /// Score the index with one signal switched off, to measure what that
    /// signal is worth. Repeatable.
    #[arg(long = "ablate", value_name = "FIELD")]
    pub ablate: Vec<String>,

    /// Also score the two-stage selector, which costs one runner call per case.
    #[arg(long)]
    pub rank: bool,

    /// How many candidates the prefilter hands to stage 2 under `--rank`.
    #[arg(long, default_value_t = crate::rules::scope::DEFAULT_CANDIDATES)]
    pub candidates: usize,

    /// Runner to use for `--rank`. Probed automatically when omitted.
    #[arg(long, value_enum)]
    pub runner: Option<RunnerChoice>,

    /// Model for `--rank`, overriding the configured one.
    #[arg(long)]
    pub model: Option<String>,

    /// Print the full comparison as JSON instead of a panel.
    #[arg(long)]
    pub json: bool,

    /// Rebuild the index before evaluating, so the measurement is against
    /// the files on disk rather than a cached index.
    #[arg(long)]
    pub rebuild: bool,
}

/// Arguments for the `plan-check` command.
///
/// Two callers, two shapes. A human runs this directly: the plan is a
/// positional argument, a `--plan-file`, or stdin, and the result is a panel
/// or `--json`: exit 1 for a `conflicting` verdict (a real rule violation),
/// 6 for a check that couldn't run (no runner, or the judge call failed), and
/// 0 otherwise, `requires_decision` and a plan no rule applies to included.
/// `--strict` also exits 6 when no rule applies or only some were judged. `hooks/plan-gate.sh` runs it with
/// `--claude-hook`: the plan comes from a Claude Code `PreToolUse` hook
/// envelope on stdin instead, and the result is the hook's own JSON contract
/// — see `crate::cli::commands::plan_check` for what that contract requires.
///
/// This doc comment is not what `--help` shows for this subcommand — clap
/// takes a subcommand's "about" text from the `Command` enum variant's own
/// doc comment, not this struct's, so the exit-code explanation above is
/// real documentation that no CLI user would ever see without the
/// `after_help` below repeating the load-bearing part of it.
#[derive(Parser, Debug)]
#[command(
    after_help = "Exit codes: 0 when checked with no conflict (conforming or \
requires_decision), and when no rule applies. 1 when a rule conflicts. 6 when the check \
couldn't run: no runner was available or the judge call failed. With --strict, also 6 \
when no rule applies or only some of the rules that apply were judged. 5 when the check \
would have exited 0 but its report couldn't be written, or the plan file couldn't be \
read; a report that can't be written never changes a 1 or a 6. --json's `reason` says \
why nothing was judged."
)]
pub struct PlanCheckArgs {
    /// The plan to check. Omit to read from `--plan-file` or stdin. Ignored
    /// under `--claude-hook`, which resolves the plan from the hook envelope.
    ///
    /// A rule file that declares languages is checked only against a plan
    /// that touches one of them: a language a line such as
    /// `Languages: [typescript, sql]` in the plan names, or the language of a
    /// file it names, by extension: a path with a folder, such as
    /// `db/x.sql`, or a file name on its own in backticks. Named JSON, YAML,
    /// TOML and Markdown files alone, with no `Languages:` line, leave every
    /// rule file in.
    #[arg(value_name = "PLAN")]
    pub plan: Vec<String>,

    /// Read the plan from this file instead of the positional argument or
    /// stdin. Ignored under `--claude-hook` and `--codex-hook`.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["claude_hook", "codex_hook"])]
    pub plan_file: Option<std::path::PathBuf>,

    /// Repository root to resolve rules and paths against. Defaults to the
    /// current directory.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// Rules directory to score against, overriding `<repo>/.actual/rules`.
    /// This is what `ACTUAL_RULES_DIR` becomes on the way into the CLI: the
    /// hook resolves the override itself and forwards the resolved path here
    /// rather than leaving this command to rediscover it from `--repo`.
    #[arg(long, value_name = "PATH")]
    pub rules_dir: Option<std::path::PathBuf>,

    /// Parse a Claude Code `PreToolUse` hook envelope from stdin and emit the
    /// hook's JSON contract on stdout instead of a panel. This is the mode
    /// `hooks/plan-gate.sh` drives; every failure degrades to fail-open rather
    /// than an error exit, per that contract, except a reply that can't be
    /// written, which exits 5.
    #[arg(long)]
    pub claude_hook: bool,

    /// Parse a Codex `Stop` hook envelope from stdin and, when the turn that
    /// just ended was in Plan mode, check the plan it proposed. Codex has no
    /// `ExitPlanMode` tool, so the plan and the turn's mode are read from the
    /// session rollout at the envelope's `transcript_path`; a turn in any
    /// other mode, or one whose rollout cannot be read, prints nothing. A
    /// conflict is a `{"decision":"block"}` reply that sends the agent back
    /// to revise the plan. Capability marker: codex-hook
    #[arg(long, conflicts_with = "claude_hook")]
    pub codex_hook: bool,

    /// Under `--codex-hook`, end the turn on a conflict instead of sending the
    /// agent back: the reply is `{"continue":false,"stopReason":…}`, which
    /// shows the user the conflicts and how to answer (reply to revise, or
    /// type `actual override <rule-id|all> [code]`), and the conflicts are
    /// handed to the agent with the user's next message. Without it, a
    /// conflict is a `{"decision":"block"}` that sends the agent back to
    /// revise at once, which suits a run with nobody to ask.
    #[arg(long, requires = "codex_hook")]
    pub codex_ask: bool,

    /// With `--codex-ask`, have the agent show the user a picker
    /// (`request_user_input`) instead of ending the turn, when the session
    /// rollout says the tool works in the turn's mode: Plan mode always, and
    /// Default mode with Codex's `default_mode_request_user_input` feature
    /// on. The conflict is a `{"decision":"block"}` telling the agent to ask;
    /// the answer comes back through `impl-check --codex-hook` on
    /// `PostToolUse`. Without the tool, or when the question goes unanswered,
    /// the turn ends as plain `--codex-ask` ends it.
    #[arg(long, requires = "codex_ask")]
    pub codex_picker: bool,

    /// Maximum number of rule documents to judge the plan against.
    #[arg(long, default_value_t = crate::cli::commands::check_engine::PLAN_LIMIT)]
    pub limit: usize,

    /// How many candidates the deterministic prefilter retrieves before the
    /// limit is applied. Raised to `--limit` when smaller.
    #[arg(long, default_value_t = crate::cli::commands::check_engine::PLAN_CANDIDATES)]
    pub candidates: usize,

    /// Skip stage 2 (a runner-backed rank refining which documents apply) and
    /// select with the deterministic prefilter alone. Applies in every mode,
    /// hooks included: a hook ranks by default too, within a 35-second
    /// deadline so the conformance judge keeps the rest of the hook's
    /// timeout, and falls back to the prefilter when the rank misses it.
    #[arg(long)]
    pub no_rank: bool,

    /// Most individual rules one check judges, in calls of at most 10 sent at
    /// once. When the selected documents hold more, a prioritized window of
    /// this many is judged and the rest are reported as not checked.
    #[arg(
        long,
        default_value_t = crate::cli::commands::check_engine::PLAN_MAX_RULES as u64,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub max_rules: u64,

    /// Print, as JSON, what the conformance judge would be handed — the
    /// plan's languages, every stage-1 candidate with its stage-2 score, the
    /// selected documents and the rules gathered from them — and stop before
    /// the judge. Direct mode only.
    #[arg(long, conflicts_with_all = ["claude_hook", "codex_hook"])]
    pub selection_only: bool,

    /// Runner to use for stage 2 selection and the conformance judge. Probed
    /// automatically when omitted.
    #[arg(long, value_enum)]
    pub runner: Option<RunnerChoice>,

    /// Model for stage 2 selection and the judge,
    /// overriding the configured one.
    #[arg(long)]
    pub model: Option<String>,

    /// Print the result as JSON instead of a panel, with the plan's
    /// `languages` and where they came from. Ignored under `--claude-hook`,
    /// which always emits the hook's own JSON contract.
    #[arg(long)]
    pub json: bool,

    /// Also exit 6 when no rule applies, there's nothing to check, or only
    /// some of the rules that apply were judged. Files left out of a check
    /// that judged the rest don't change the exit code. Direct mode only.
    #[arg(long, conflicts_with_all = ["claude_hook", "codex_hook", "selection_only"])]
    pub strict: bool,

    /// Rebuild the scope index before selecting.
    #[arg(long)]
    pub rebuild: bool,

    /// How many times a single rule may be denied within one Claude Code
    /// session (`--claude-hook` only) before the gate stops blocking on it
    /// specifically, regardless of verdict. Tracked per rule, not per round:
    /// a brand-new conflict always gets its own fresh count, no matter how
    /// exhausted some other rule's count already is. Direct mode ignores
    /// this — there is no session outside a hook envelope. Must be at least
    /// 1: a value of 0 is rejected outright rather than treated as "always
    /// fail open" (see `parse_max_rounds`).
    #[arg(
        long,
        default_value_t = DEFAULT_MAX_ROUNDS,
        env = "ACTUAL_PLAN_CHECK_MAX_ROUNDS",
        value_parser = parse_max_rounds
    )]
    pub max_rounds: u32,
}

/// Default for [`PlanCheckArgs::max_rounds`].
pub const DEFAULT_MAX_ROUNDS: u32 = 3;

/// Arguments for the `impl-check` command.
///
/// `plan-check`'s implementation-stage counterpart (AK-755): the same
/// committed `.actual/rules/` corpus, the same shared pipeline
/// (`crate::cli::commands::check_engine::run_pipeline`), and the same
/// `--claude-hook` revision loop, judged against a `git diff` instead of plan
/// text. Two callers, two shapes, exactly like `plan-check`: a human runs
/// this directly, with the diff read from `--diff-file`, piped stdin, or (by
/// default) the working-tree diff in the resolved repo (tracked changes vs
/// `HEAD` plus untracked, non-ignored files), and the result is a panel
/// or `--json`, with the same exit codes as `plan-check`, where a diff that
/// wasn't a readable git diff and one whose every file was left out are also checks
/// that couldn't run (6), and an empty diff is one with nothing to judge. Run with `--claude-hook`, the diff is
/// always resolved from the working tree — there is no envelope field carrying
/// diff text the way `tool_input.plan` carries plan text — and the result is
/// the hook's own JSON contract, shared verbatim with `plan-check
/// --claude-hook`.
///
/// This doc comment is not what `--help` shows for this subcommand — clap
/// takes a subcommand's "about" text from the `Command` enum variant's own
/// doc comment, not this struct's, so the exit-code explanation above is
/// real documentation that no CLI user would ever see without the
/// `after_help` below repeating the load-bearing part of it.
#[derive(Parser, Debug)]
#[command(
    after_help = "The diff comes from --diff-file, --base, or a pipe on stdin, read until it \
closes; otherwise it's your uncommitted changes. When stdin is a pipe, add `< /dev/null` to \
check your uncommitted changes.\n\n\
Exit codes: 0 when checked with no conflict (conforming or \
requires_decision), and when no rule applies or the diff is empty. 1 when a rule \
conflicts. 6 when the check couldn't run: no runner was available, the judge call failed, \
every changed path was left out, or the diff wasn't a readable git diff. With --strict, also 6 when \
no rule applies, the diff is empty, or only some of the rules that apply were judged. \
5 when the check would have exited 0 but its report couldn't be written, or the diff file \
couldn't be read; a report that can't be written never changes a 1 or a 6. --json's \
`reason` says why nothing was judged."
)]
pub struct ImplCheckArgs {
    /// Read the diff from this file instead of stdin or the working-tree
    /// diff. For scripting and testing, and to check the rest of a partly
    /// judged hook round from the diff it saved. Ignored under `--claude-hook`,
    /// which always resolves the diff from the working tree (tracked changes
    /// plus untracked, non-ignored files, against the base a
    /// `UserPromptSubmit` hook recorded for the turn, otherwise against
    /// `HEAD`). Ignored under `--codex-hook` for the same reason.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["claude_hook", "codex_hook"])]
    pub diff_file: Option<std::path::PathBuf>,

    /// Check the working tree's changes since this branch, tag or commit
    /// instead of since `HEAD`, such as `main` to check a whole branch.
    /// Changes start where your branch parted from it, so commits it gained
    /// since are left out.
    #[arg(long, value_name = "REV", conflicts_with_all = ["diff_file", "claude_hook", "codex_hook"])]
    pub base: Option<String>,

    /// Repository root to resolve rules, paths, and the working-tree diff
    /// against. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// Rules directory to score against, overriding `<repo>/.actual/rules`.
    /// This is what `ACTUAL_RULES_DIR` becomes on the way into the CLI: the
    /// hook resolves the override itself and forwards the resolved path here
    /// rather than leaving this command to rediscover it from `--repo`.
    #[arg(long, value_name = "PATH")]
    pub rules_dir: Option<std::path::PathBuf>,

    /// Parse a Claude Code `PreToolUse` hook envelope from stdin and emit the
    /// hook's JSON contract on stdout instead of a panel. The diff is always
    /// resolved from the working tree in this mode (tracked changes plus
    /// untracked, non-ignored files, against everything the turn changed since
    /// it started: its commits, amends and squashes included, and after a
    /// `git pull --rebase` only its own commits; in a repository that had no
    /// commit, every file until a fetch or pull; when history changed in a way
    /// that could bring in other commits, against `HEAD`, saying the turn's
    /// commits weren't checked. See docs.actual.ai/cli/impl-check).
    /// Every failure degrades to fail-open rather than an error exit, per that
    /// contract, except a reply that can't be written, which exits 5.
    ///
    /// An envelope whose `hook_event_name` is `UserPromptSubmit` checks
    /// nothing and prints nothing: it records `HEAD`, or the empty tree before
    /// the first commit, as the base the turn starts from, keyed on
    /// `session_id`, so the check that ends the turn also sees work the agent
    /// committed, or committed and pushed, during it.
    #[arg(long)]
    pub claude_hook: bool,

    /// The same check for a Codex `UserPromptSubmit` or `Stop` envelope. A
    /// `Stop` that ends a Plan-mode turn checks nothing, since Plan mode makes
    /// no edits; a conflict is a `{"decision":"block"}` reply. On a
    /// `UserPromptSubmit`, besides recording the turn start, it hands the
    /// agent the conflicts a `--codex-ask` check stopped the last turn on, and
    /// records an override the user typed as `actual override <rule-id|all>
    /// [code] [reason]`. Capability marker: codex-hook
    #[arg(long, conflicts_with = "claude_hook")]
    pub codex_hook: bool,

    /// Under `--codex-hook`, end the turn on a conflict instead of sending the
    /// agent back: the reply is `{"continue":false,"stopReason":…}`, which
    /// shows the user the conflicts and how to answer, and the conflicts are
    /// handed to the agent with the user's next message. Without it, a
    /// conflict is a `{"decision":"block"}` that sends the agent back to
    /// revise at once, which suits a run with nobody to ask.
    #[arg(long, requires = "codex_hook")]
    pub codex_ask: bool,

    /// With `--codex-ask`, have the agent show the user a picker
    /// (`request_user_input`) instead of ending the turn, when the session
    /// rollout says the tool works in the turn's mode: Plan mode always, and
    /// Default mode with Codex's `default_mode_request_user_input` feature
    /// on. The conflict is a `{"decision":"block"}` telling the agent to ask;
    /// the answer comes back through `impl-check --codex-hook` on
    /// `PostToolUse`. Without the tool, or when the question goes unanswered,
    /// the turn ends as plain `--codex-ask` ends it.
    #[arg(long, requires = "codex_ask")]
    pub codex_picker: bool,

    /// Maximum number of rule documents to judge the diff against. Documents
    /// whose declared paths match a changed file are always kept; this caps
    /// only those found by their words.
    #[arg(long, default_value_t = crate::cli::commands::check_engine::IMPL_LIMIT)]
    pub limit: usize,

    /// How many candidates the deterministic prefilter retrieves before the
    /// limit is applied (documents whose declared paths match a changed file
    /// are kept regardless). Raised to `--limit` when smaller.
    #[arg(long, default_value_t = crate::cli::commands::check_engine::IMPL_CANDIDATES)]
    pub candidates: usize,

    /// Skip stage 2 (a runner-backed rank refining which documents apply) and
    /// select with the deterministic prefilter alone. Applies in every mode,
    /// hooks included: a hook ranks by default too, within a 35-second
    /// deadline so the conformance judge keeps the rest of the hook's
    /// timeout, and falls back to the prefilter when the rank misses it.
    #[arg(long)]
    pub no_rank: bool,

    /// Most individual rules one check judges, in calls of at most 10 sent at
    /// once. When the selected documents hold more, a prioritized window of
    /// this many is judged and the rest are reported as not checked. A diff
    /// over 160 KiB is judged in parts of up to 160 KiB, fewer with more
    /// rules: 4 at 60, one at 200; past those, the largest files are left out
    /// and named.
    #[arg(
        long,
        default_value_t = crate::cli::commands::check_engine::IMPL_MAX_RULES as u64,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub max_rules: u64,

    /// Print, as JSON, what the conformance judge would be handed — every
    /// stage-1 candidate with its stage-2 score, the selected documents and
    /// the rules gathered from them — and stop before the judge. Direct mode
    /// only.
    #[arg(long, conflicts_with_all = ["claude_hook", "codex_hook"])]
    pub selection_only: bool,

    /// Runner to use for stage 2 selection and the conformance judge. Probed
    /// automatically when omitted.
    #[arg(long, value_enum)]
    pub runner: Option<RunnerChoice>,

    /// Model for stage 2 selection and the judge,
    /// overriding the configured one.
    #[arg(long)]
    pub model: Option<String>,

    /// Print the result as JSON instead of a panel. Ignored under
    /// `--claude-hook`, which always emits the hook's own JSON contract.
    #[arg(long)]
    pub json: bool,

    /// Also write the result as a Markdown report to this file, for a person
    /// reviewing the change: a CI job summary, a pull request artifact or a
    /// comment. It says what `--json` says, and an error that stops the
    /// command leaves no file. Write it outside the checkout, or a later check
    /// of the working tree takes it in as part of the change. The panel or
    /// `--json` still prints, and the exit code is the check's. Direct mode
    /// only, and not with `--selection-only`.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["claude_hook", "codex_hook", "selection_only"]
    )]
    pub report: Option<std::path::PathBuf>,

    /// Also exit 6 when no rule applies, there's nothing to check, or only
    /// some of the rules that apply were judged. Files left out of a check
    /// that judged the rest don't change the exit code. Direct mode only.
    #[arg(long, conflicts_with_all = ["claude_hook", "codex_hook", "selection_only"])]
    pub strict: bool,

    /// Rebuild the scope index before selecting.
    #[arg(long)]
    pub rebuild: bool,

    /// How many times a single rule may be denied within one Claude Code
    /// session (`--claude-hook` only) before the gate stops blocking on it
    /// specifically, regardless of verdict. Tracked per rule, not per round:
    /// a brand-new conflict always gets its own fresh count, no matter how
    /// exhausted some other rule's count already is. Direct mode ignores
    /// this — there is no session outside a hook envelope. Must be at least
    /// 1: a value of 0 is rejected outright rather than treated as "always
    /// fail open" (see `parse_max_rounds`).
    ///
    /// Uses its own environment variable, distinct from `plan-check`'s
    /// `ACTUAL_PLAN_CHECK_MAX_ROUNDS`: deny counts, rounds, and content-scoped
    /// clearances are per artifact kind inside the shared session file, so a
    /// plan-stage denial cannot spend this budget. Human overrides on the
    /// same `(session_id, rules_dir)` still apply to both commands.
    #[arg(
        long,
        default_value_t = DEFAULT_MAX_ROUNDS,
        env = "ACTUAL_IMPL_CHECK_MAX_ROUNDS",
        value_parser = parse_max_rounds
    )]
    pub max_rounds: u32,
}

/// How the user issued an in-session override, for `check-override
/// --claude-hook --via`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverrideVia {
    /// Typed the plugin's override command as a message in the session.
    Prompt,
    /// Chose an override in the dialog the plugin's mod raises when a gate
    /// denies.
    Dialog,
}

/// The gate whose denial an in-session override answers, for `check-override
/// --claude-hook --gate`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverrideGateArg {
    /// `plan-check`, the gate on a plan.
    Plan,
    /// `impl-check`, the gate on a turn's changes.
    Impl,
}

/// Why a human overrode, for `check-override --reason-code`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverrideReasonCodeArg {
    /// The check misread the change.
    Misread,
    /// The ADR doesn't apply here.
    NotHere,
    /// The ADR is wrong.
    AdrWrong,
    /// The ADR is out of date.
    AdrOutdated,
    /// The block is right, going ahead anyway.
    Accepted,
}

/// Arguments for the `check-override` command (formerly `plan-check-override`,
/// still accepted as a backward-compatible alias): a human, never the
/// agent, explicitly clearing one or more rules that the revision loop
/// (`--claude-hook`) has denied, for a specific session.
///
/// [`crate::cli::commands::check_engine::exec_override`] refuses to run this
/// from an agent's default tool-execution environment (see that function's
/// doc for exactly what the terminal and `CLAUDECODE` checks do and do not
/// close) — the whole point of an override is that it is a human decision,
/// made outside the agent's control, and [`crate::cli::commands::governance_session::record_override_ending`]
/// writes a durable, append-only audit-log entry for every one, so an
/// override is visible, never silent.
#[derive(Parser, Debug, Clone)]
pub struct PlanCheckOverrideArgs {
    /// The session to override, as named in the deny message. One Claude
    /// Code conversation can govern more than one repository or monorepo
    /// subproject, so `session_id` alone does not identify a revision loop —
    /// pair it with `--repo`/`--rules-dir` (defaulting to the current
    /// directory, same as `plan-check` itself) naming *which* governed
    /// context to override. Run this from the same repo the denial came
    /// from and the defaults already match.
    #[arg(
        long,
        value_name = "SESSION_ID",
        required_unless_present = "claude_hook"
    )]
    pub session: Option<String>,

    /// A rule to override, as `<doc-slug>::<rule-id>`. Repeatable — one
    /// override call can clear several rules at once, each recorded as its
    /// own audit-log entry. Without it, the command lists the rules blocking
    /// the session and asks which to override.
    #[arg(
        long = "rule",
        value_name = "DOC_SLUG::RULE_ID",
        num_args = 1..,
        value_parser = parse_rule_key
    )]
    pub rules: Vec<String>,

    /// Why this rule is being overridden. Optional but encouraged; an
    /// override without one is still recorded (with its source and the gate
    /// that denied it). Without `--reason-code`, telemetry from a signed-in
    /// run sends this text, as described under `--reason-code`.
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,

    /// Why, as a code: `misread` (the check misread the change), `not-here`
    /// (the ADR doesn't apply here), `adr-wrong`, `adr-outdated`, or
    /// `accepted` (the block is right, going ahead anyway). With `--reason`
    /// and no code, the override is recorded as `other`. Telemetry sends the
    /// code. For `other`, when you're signed in to Actual, it also sends the
    /// `--reason` text, with anything that looks like a secret replaced by
    /// `[redacted]` and cut to 280 characters. Text given with one of the
    /// five codes, or from a signed-out run, stays on this machine.
    #[arg(long, value_name = "CODE", value_enum, conflicts_with = "claude_hook")]
    pub reason_code: Option<OverrideReasonCodeArg>,

    /// Hook mode, for the plugin's mod: read a `UserPromptSubmit` envelope on
    /// stdin and, if its prompt is `/override <rule-id|all> [code] [reason]`,
    /// the bare form the plugin sends its override command in, record that
    /// override. A first word after the target that names a
    /// `--reason-code` is the code; any other text is recorded as `other`.
    /// Does not require a terminal, and an unrecognized or unresolvable
    /// prompt records nothing. Prints hook JSON whose top-level
    /// `overridden` array lists the keys recorded, or nothing for a prompt
    /// that is not an override command.
    ///
    /// Refused when this process carries a marker a coding agent sets on its
    /// own shell commands (Claude Code's `CLAUDECODE`, or Codex's, Amp's or
    /// Cursor's), which the plugin's own spawns do not: the envelope is only JSON on
    /// stdin, so without this an agent could pipe one in and clear its own
    /// denial. Like the terminal path's check, this raises the cost of that
    /// rather than ruling it out.
    #[arg(long)]
    pub claude_hook: bool,

    /// With `--claude-hook`: how the user issued the override, recorded as its
    /// source — `prompt` (typed as a message, the default) or `dialog` (chosen
    /// in the dialog the mod raises when a gate denies).
    #[arg(long, value_name = "HOW", value_enum, default_value_t = OverrideVia::Prompt, requires = "claude_hook")]
    pub via: OverrideVia,

    /// With `--claude-hook`: the gate whose denial this override answers.
    /// `all` then covers only the rules that gate is blocking now, and a bare
    /// rule id is matched against that gate's blocking rules first. Without
    /// it, `all` covers every rule either gate is blocking. The mod's dialog
    /// passes it, so choosing "Keep my plan" on a plan denial never turns off
    /// a rule only `impl-check` was denying.
    #[arg(long, value_name = "GATE", value_enum, requires = "claude_hook")]
    pub gate: Option<OverrideGateArg>,

    /// With `--claude-hook --gate`: record nothing, and print the rules that
    /// gate is blocking now as `{"blocking": ["<doc-slug>::<rule-id>", ...],
    /// "rules": [...], "question": "..."}`, where `rules` gives each rule's
    /// decision title, level, statement and the file and line it was found
    /// at, and `question` is the dialog question that names them. The mod
    /// lists these in its dialog, so what the user is shown is exactly what
    /// `/override all` with the same `--gate` records.
    #[arg(long, requires = "gate")]
    pub list_blocking: bool,

    /// With `--claude-hook --gate`: answer one step of the override dialog a
    /// denial raises. The envelope adds `deny`, the denial as the agent got
    /// it, and `answers`, what the user chose or typed so far. Prints
    /// `{"ask": {"header", "question", "options"}}` for the next question,
    /// `{"deny": "..."}` for the denial the agent should read instead, or
    /// `{"pass": true, "note": "..."}` once Keep recorded every blocking
    /// rule, each with a `row` for the transcript when there is one. Prints
    /// nothing when there is nothing to ask: the dialog is off, the denial
    /// offers no override, or the gate blocks nothing.
    #[arg(long, requires = "gate", conflicts_with = "list_blocking")]
    pub dialog: bool,

    /// With `--claude-hook`: find the repository and its rules folder from
    /// the current directory as `actual hook --host <HOST>` does, and do
    /// nothing where its hooks are off or there are no rule files.
    #[arg(long, value_name = "HOST", requires = "claude_hook", conflicts_with_all = ["repo", "rules_dir"])]
    pub host: Option<HookHostName>,

    /// With `--claude-hook`: the host's own spelling of the override command,
    /// such as `/actual:override`. A prompt may start with it, and replies
    /// name it where they tell the user what to type. Unset, only the bare
    /// `/override` is read and named.
    #[arg(long, value_name = "COMMAND", requires = "claude_hook")]
    pub override_command: Option<String>,

    /// Repository root to resolve the rules directory against. Defaults to
    /// the current directory — run this from the repo the denial came from,
    /// same as `plan-check` itself.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,

    /// Rules directory this override applies to, overriding
    /// `<repo>/.actual/rules`. Must name the folder the hook used for this
    /// session (`ACTUAL_RULES_DIR`, if the denial came from a monorepo
    /// subproject) — this is what makes the override land on the same
    /// governed context the denial came from, rather than a same-named but
    /// unrelated one. Any path to that folder works: relative to the current
    /// directory, absolute, or through a symlink.
    #[arg(long, value_name = "PATH")]
    pub rules_dir: Option<std::path::PathBuf>,
}

/// Arguments for `actual self-update`
#[derive(Parser, Debug, Default)]
pub struct SelfUpdateArgs {
    /// Upgrade without asking first, also where no terminal can ask, as in
    /// an agent's shell. Every other refusal still applies.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

/// Arguments for `actual plugin`
#[derive(Parser, Debug)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub action: PluginAction,
}

#[derive(Subcommand, Debug)]
pub enum PluginAction {
    /// Update the Actual plugin to the latest release
    ///
    /// Updates it in each coding agent that has it installed, or only in the
    /// one `--agent` names. The new version applies once you restart Claude
    /// Code. In Codex, run it once after installing the plugin, then start a
    /// new thread and trust the Actual hooks. Without the plugin in Codex,
    /// and with no `--agent`, it also downloads the latest signed plugin
    /// release, whose skills `actual mcp` serves.
    Update(PluginUpdateArgs),
    /// Print what the plugin's session start tells the coding agent
    ///
    /// Prints a note for the agent when the last plugin update didn't match
    /// the release Actual published or couldn't be checked, and nothing
    /// otherwise. The Actual plugin runs it as a session starts.
    Notice(PluginNoticeArgs),
}

/// Arguments for `actual plugin notice`
#[derive(Parser, Debug)]
pub struct PluginNoticeArgs {
    /// The coding agent whose session is starting.
    #[arg(long, value_enum)]
    pub agent: PluginAgent,
}

/// The coding agents the Actual plugin installs into.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginAgent {
    Claude,
    Codex,
}

/// Arguments for `actual plugin update`
#[derive(Parser, Debug)]
pub struct PluginUpdateArgs {
    /// Update the plugin only in this coding agent.
    #[arg(long, value_enum)]
    pub agent: Option<PluginAgent>,

    /// While a background actual update holds the lock, wait at most this many
    /// seconds for it, then give up.
    #[arg(long, value_name = "SECONDS", default_value_t = 300)]
    pub wait: u64,
}

/// Arguments for `actual update`
#[derive(Parser, Debug)]
pub struct UpdateArgs {
    /// Update without asking, also with no terminal. Required.
    #[arg(long, required = true)]
    pub auto: bool,

    /// Update the plugin only in this coding agent.
    #[arg(long, value_enum)]
    pub agent: Option<PluginAgent>,

    /// Wait at most this many seconds, then return while the update carries
    /// on in the background.
    #[arg(long, value_name = "SECONDS")]
    pub budget: Option<u64>,
}

/// Arguments for the `version` command
///
/// Without `--check` it makes no network request: the version is built in,
/// and the install channel comes from the binary's own path.
#[derive(Parser, Debug)]
pub struct VersionArgs {
    /// Also ask the npm registry for the latest published version. One HTTPS
    /// request, made only when update checks are on
    /// (`ACTUAL_NO_UPDATE_CHECK` and `update_check.enabled: false` turn them
    /// off).
    #[arg(long)]
    pub check: bool,

    /// Print one JSON object: `current_version`, `latest_version`,
    /// `update_available`, `channel`, `upgrade_command` and `release_url`.
    /// See https://docs.actual.ai/install-cli#check-the-install.
    #[arg(long)]
    pub json: bool,
}

#[cfg(test)]
mod parse_tests {
    use super::*;
    use clap::Parser;

    /// Extract model from a parsed command; returns None for non-AdrBot commands.
    fn model_from_command(cmd: Command) -> Option<String> {
        match cmd {
            Command::AdrBot(args) => args.model,
            _ => None,
        }
    }

    #[test]
    fn test_model_from_non_sync_command_returns_none() {
        // Exercises the `_ => None` arm of model_from_command.
        let cli = Cli::try_parse_from(["actual", "status"]).unwrap();
        assert_eq!(model_from_command(cli.command), None);
    }

    // ---- RunnerChoice / --runner flag tests ----

    /// Helper to extract runner from a parsed AdrBot command.
    fn runner_from_command(cmd: Command) -> Option<RunnerChoice> {
        match cmd {
            Command::AdrBot(args) => args.runner,
            _ => None,
        }
    }

    /// Helper: try to parse `actual adr-bot --runner <value>` and return the result.
    fn parse_runner(value: &str) -> Result<Option<RunnerChoice>, clap::Error> {
        Cli::try_parse_from(["actual", "adr-bot", "--runner", value])
            .map(|cli| runner_from_command(cli.command))
    }

    #[test]
    fn test_runner_claude_cli_accepted() {
        let result = parse_runner("claude-cli");
        assert!(result.is_ok(), "claude-cli should be accepted");
        assert_eq!(result.unwrap(), Some(RunnerChoice::ClaudeCli));
    }

    #[test]
    fn test_runner_anthropic_api_accepted() {
        let result = parse_runner("anthropic-api");
        assert!(result.is_ok(), "anthropic-api should be accepted");
        assert_eq!(result.unwrap(), Some(RunnerChoice::AnthropicApi));
    }

    #[test]
    fn test_runner_openai_api_accepted() {
        let result = parse_runner("openai-api");
        assert!(result.is_ok(), "openai-api should be accepted");
        assert_eq!(result.unwrap(), Some(RunnerChoice::OpenAiApi));
    }

    #[test]
    fn test_runner_codex_cli_accepted() {
        let result = parse_runner("codex-cli");
        assert!(result.is_ok(), "codex-cli should be accepted");
        assert_eq!(result.unwrap(), Some(RunnerChoice::CodexCli));
    }

    #[test]
    fn test_runner_cursor_cli_accepted() {
        let result = parse_runner("cursor-cli");
        assert!(result.is_ok(), "cursor-cli should be accepted");
        assert_eq!(result.unwrap(), Some(RunnerChoice::CursorCli));
    }

    #[test]
    fn test_runner_invalid_value_rejected() {
        let result = parse_runner("unknown-runner");
        assert!(result.is_err(), "unknown-runner should be rejected by clap");
    }

    #[test]
    fn test_runner_log_injection_rejected() {
        // Ensure clap rejects a runner value that contains characters used for log
        // injection (newline + payload).  The key security property is that clap
        // rejects the value entirely — business logic (sync_wiring.rs) never sees
        // it, so it can never appear in an ActualError message constructed there.
        //
        // Clap's own error message may quote the invalid value for usability, but
        // that is acceptable because clap's error messages are not written to
        // structured logs; they are displayed directly to the user on stderr.
        let injected = "invalid\nlog-injection";
        let result = parse_runner(injected);
        assert!(
            result.is_err(),
            "log-injection runner value must be rejected by clap"
        );
    }

    #[test]
    fn test_runner_empty_value_rejected() {
        let result = parse_runner("");
        assert!(result.is_err(), "empty runner value should be rejected");
    }

    #[test]
    fn test_runner_absent_is_none() {
        let cli = Cli::try_parse_from(["actual", "adr-bot"])
            .expect("adr-bot without --runner should parse");
        assert_eq!(runner_from_command(cli.command), None);
    }

    // ---- parse_budget unit tests ----

    #[test]
    fn test_parse_budget_valid_zero() {
        assert_eq!(parse_budget("0").unwrap(), 0.0);
    }

    #[test]
    fn test_parse_budget_valid_positive() {
        assert_eq!(parse_budget("1.5").unwrap(), 1.5);
    }

    // ---- parse_max_rounds unit tests ----

    #[test]
    fn test_parse_max_rounds_valid_positive() {
        assert_eq!(parse_max_rounds("3").unwrap(), 3);
    }

    #[test]
    fn test_parse_max_rounds_rejects_zero() {
        let err = parse_max_rounds("0").unwrap_err();
        assert!(err.contains("at least 1"), "message: {err}");
    }

    #[test]
    fn test_parse_max_rounds_rejects_negative() {
        assert!(parse_max_rounds("-1").is_err());
    }

    #[test]
    fn test_parse_max_rounds_rejects_invalid_string() {
        let err = parse_max_rounds("nope").unwrap_err();
        assert!(err.contains("not a valid number"), "message: {err}");
    }

    // ---- parse_rule_key unit tests ----

    #[test]
    fn test_parse_rule_key_valid() {
        assert_eq!(
            parse_rule_key("cross-cutting-token-signing-1c57::R-A-001").unwrap(),
            "cross-cutting-token-signing-1c57::R-A-001"
        );
    }

    /// The gap this guards: a bare rule id with no doc-slug prefix must be
    /// rejected outright, not silently accepted as an override that can
    /// never match anything.
    #[test]
    fn test_parse_rule_key_rejects_bare_rule_id() {
        let err = parse_rule_key("R-A-001").unwrap_err();
        assert!(err.contains("doc-slug"), "message: {err}");
    }

    #[test]
    fn test_parse_rule_key_rejects_empty_doc_slug() {
        assert!(parse_rule_key("::R-A-001").is_err());
    }

    #[test]
    fn test_parse_rule_key_rejects_empty_rule_id() {
        assert!(parse_rule_key("some-doc::").is_err());
    }

    #[test]
    fn test_parse_reject_reason_refuses_what_actual_ai_would_not_save() {
        assert_eq!(
            parse_reject_reason(" We use MySQL. ").unwrap(),
            " We use MySQL. "
        );
        assert_eq!(
            parse_reject_reason(" \u{3000}\n\u{FEFF}").unwrap_err(),
            "the reason can't be blank"
        );
        let longest = format!(" {} ", "a".repeat(REJECT_REASON_MAX));
        assert!(parse_reject_reason(&longest).is_ok());
        // An emoji is two UTF-16 code units.
        let over = format!("{}\u{1F600}", "a".repeat(REJECT_REASON_MAX - 1));
        assert_eq!(
            parse_reject_reason(&over).unwrap_err(),
            "the reason is 10001 characters; Actual AI saves at most 10000"
        );
        let err =
            Cli::try_parse_from(["actual", "adr", "reject", "d1", "--reason", "  "]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn test_parse_rule_key_rejects_empty_string() {
        assert!(parse_rule_key("").is_err());
    }

    #[test]
    fn test_cli_rejects_plan_check_override_without_doc_slug() {
        let result = Cli::try_parse_from([
            "actual",
            "plan-check-override",
            "--session",
            "s1",
            "--rule",
            "R-A-001",
            "--reason",
            "reviewed",
        ]);
        assert!(result.is_err());
    }

    /// The gap this guards: clap_derive resets a wrapped args struct's own
    /// `long_about` to the enum variant's doc comment when that comment is a
    /// single paragraph, so `actual plan-check-override --help` used to
    /// print only the one-line summary and never mention either check a
    /// refusal points a human at. A multi-paragraph variant doc renders in
    /// full instead.
    #[test]
    fn test_plan_check_override_long_help_describes_both_gating_checks() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let mut sub = cmd
            .find_subcommand("plan-check-override")
            .expect("plan-check-override is a registered subcommand")
            .clone();
        let help = sub.render_long_help().to_string();
        assert!(
            help.contains("CLAUDECODE"),
            "long help does not mention the CLAUDECODE marker check: {help}"
        );
        assert!(
            help.to_lowercase().contains("terminal"),
            "long help does not mention the terminal check: {help}"
        );
    }

    #[test]
    fn test_cli_accepts_plan_check_override_with_a_valid_rule_key() {
        let cli = Cli::try_parse_from([
            "actual",
            "plan-check-override",
            "--session",
            "s1",
            "--rule",
            "some-doc::R-A-001",
            "--reason",
            "reviewed",
        ])
        .unwrap();
        #[rustfmt::skip]
        let Command::PlanCheckOverride(args) = cli.command else { panic!("expected PlanCheckOverride command") };
        assert_eq!(args.rules, vec!["some-doc::R-A-001".to_string()]);
    }

    /// `check-override` is now the primary, canonical name (AK-755 step 3):
    /// `plan-check-override` above still parses only because it is kept as a
    /// `visible_alias`, not because it is still the primary spelling.
    #[test]
    fn test_cli_accepts_check_override_as_the_primary_name() {
        let cli = Cli::try_parse_from([
            "actual",
            "check-override",
            "--session",
            "s1",
            "--rule",
            "some-doc::R-A-001",
            "--reason",
            "reviewed",
        ])
        .unwrap();
        #[rustfmt::skip]
        let Command::PlanCheckOverride(args) = cli.command else { panic!("expected PlanCheckOverride command") };
        assert_eq!(args.rules, vec!["some-doc::R-A-001".to_string()]);
    }

    /// `--gate` belongs to the mod's hook mode, and `--list-blocking` needs a
    /// gate to list.
    #[test]
    fn test_check_override_gate_and_list_blocking_parse_only_in_hook_mode() {
        let cli = Cli::try_parse_from([
            "actual",
            "check-override",
            "--claude-hook",
            "--gate",
            "impl",
            "--list-blocking",
        ])
        .unwrap();
        #[rustfmt::skip]
        let Command::PlanCheckOverride(args) = cli.command else { panic!("expected PlanCheckOverride command") };
        assert_eq!(args.gate, Some(OverrideGateArg::Impl));
        assert!(args.list_blocking);

        assert!(Cli::try_parse_from([
            "actual",
            "check-override",
            "--session",
            "s1",
            "--rule",
            "d::R-1",
            "--gate",
            "plan",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "actual",
            "check-override",
            "--claude-hook",
            "--list-blocking"
        ])
        .is_err());
    }

    /// `--reason-code` takes the five codes a human picks, never `other`, and
    /// belongs to the terminal path, where the hook mode reads a leading word.
    #[test]
    fn test_check_override_reason_code_takes_the_five_codes() {
        let parse = |code: &str| {
            Cli::try_parse_from([
                "actual",
                "check-override",
                "--session",
                "s1",
                "--rule",
                "d::R-1",
                "--reason-code",
                code,
            ])
        };
        for (code, want) in [
            ("misread", OverrideReasonCodeArg::Misread),
            ("not-here", OverrideReasonCodeArg::NotHere),
            ("adr-wrong", OverrideReasonCodeArg::AdrWrong),
            ("adr-outdated", OverrideReasonCodeArg::AdrOutdated),
            ("accepted", OverrideReasonCodeArg::Accepted),
        ] {
            #[rustfmt::skip]
            let Command::PlanCheckOverride(args) = parse(code).unwrap().command else { panic!("expected PlanCheckOverride command") };
            assert_eq!(args.reason_code, Some(want));
        }
        assert!(parse("other").is_err());
        assert!(parse("wrong").is_err());
        assert!(Cli::try_parse_from([
            "actual",
            "check-override",
            "--claude-hook",
            "--reason-code",
            "misread",
        ])
        .is_err());
    }

    /// The `--reason-code` help says what telemetry sends, and its character
    /// limit matches the one `reason_text` applies.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_check_override_reason_code_help_says_other_text_is_sent() {
        use clap::CommandFactory;
        let mut sub = Cli::command()
            .find_subcommand("check-override")
            .expect("check-override is a registered subcommand")
            .clone();
        let help = sub.render_long_help().to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        let limit = crate::reason_text::MAX_CHARS;
        assert!(
            help.contains(
                "For `other`, when you're signed in to Actual, it also sends the `--reason` text"
            ),
            "help does not say other text is sent: {help}"
        );
        assert!(
            help.contains(&format!("cut to {limit} characters")),
            "help does not name the {limit}-character limit: {help}"
        );
        assert!(
            help.contains(
                "Without `--reason-code`, telemetry from a signed-in run sends this text"
            ),
            "--reason help does not say its text is sent: {help}"
        );
        assert!(
            !help.contains("text stays local"),
            "help still says the text stays local: {help}"
        );
    }

    /// `--help` must document both the new primary name and the old one, so
    /// a user or script that only ever knew `plan-check-override` can
    /// discover the rename instead of being left with a name that silently
    /// stopped being mentioned anywhere.
    #[test]
    fn test_cli_help_mentions_both_check_override_names() {
        use clap::CommandFactory;
        let help = Cli::command().render_long_help().to_string();
        assert!(
            help.contains("check-override"),
            "top-level help does not list check-override: {help}"
        );
        assert!(
            help.contains("plan-check-override"),
            "top-level help does not mention the plan-check-override alias: {help}"
        );
    }

    /// `adr list` signed out, `adr create --all`, `adr discover` and `adr
    /// normalize` leave docs/adr/drafts/ out, as `adr refresh` does, so their
    /// help says so.
    #[test]
    fn test_adr_help_says_drafts_are_left_out() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let adr = cmd.find_subcommand("adr").expect("adr");
        let help = |name: &str| {
            let mut sub = adr.find_subcommand(name).expect(name).clone();
            let help = sub.render_long_help().to_string();
            help.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let list = help("list");
        assert!(
            list.contains(
                "the files in docs/adr/ signed out, except work in progress under docs/adr/drafts/"
            ),
            "list help does not say it leaves docs/adr/drafts/ out: {list}"
        );
        let create = help("create");
        assert!(
            create.contains(
                "every decision file under docs/adr/, except work in progress under docs/adr/drafts/,"
            ),
            "create's --all help does not say it leaves docs/adr/drafts/ out: {create}"
        );
        let discover = help("discover");
        assert!(
            discover.contains("except work in progress under docs/adr/drafts/"),
            "discover help does not say it leaves docs/adr/drafts/ out: {discover}"
        );
        let normalize = help("normalize");
        assert!(
            normalize.contains("A doc under docs/adr/drafts/ is refused (exit 2)"),
            "normalize's FILE help does not say a draft is refused: {normalize}"
        );
    }

    #[test]
    fn test_cli_rejects_max_rounds_zero() {
        let result = Cli::try_parse_from(["actual", "plan-check", "--max-rounds", "0", "a plan"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_cli_accepts_valid_max_rounds() {
        let cli =
            Cli::try_parse_from(["actual", "plan-check", "--max-rounds", "5", "a plan"]).unwrap();
        #[rustfmt::skip]
        let Command::PlanCheck(args) = cli.command else { panic!("expected PlanCheck command") };
        assert_eq!(args.max_rounds, 5);
    }

    #[test]
    fn test_parse_budget_rejects_negative() {
        let err = parse_budget("-1.0").unwrap_err();
        assert!(err.contains("non-negative"), "message: {err}");
    }

    #[test]
    fn test_parse_budget_rejects_infinite() {
        // f64::INFINITY parses but is not finite
        let err = parse_budget("inf").unwrap_err();
        assert!(err.contains("non-negative"), "message: {err}");
    }

    #[test]
    fn test_parse_budget_rejects_invalid_string() {
        let err = parse_budget("not-a-number").unwrap_err();
        assert!(err.contains("not a valid number"), "message: {err}");
    }

    // ---- parse_model unit tests ----

    #[test]
    fn test_parse_model_valid() {
        let valid = [
            "sonnet",
            "opus",
            "gpt-5",
            "gpt-5.2",
            "claude-sonnet-4-6",
            "openai/gpt-5",
            "provider/model-name_v2",
            "gpt-5.2-codex",
            "gpt-5.1-codex-mini",
        ];
        for m in &valid {
            assert!(parse_model(m).is_ok());
        }
    }

    #[test]
    fn test_parse_model_rejects_flag_like() {
        let err = parse_model("--allow-dangerously-skip-permissions").unwrap_err();
        assert!(err.contains("must not start with '-'"), "message: {err}");
    }

    #[test]
    fn test_parse_model_rejects_leading_dash() {
        assert!(parse_model("-model").is_err());
    }

    #[test]
    fn test_parse_model_rejects_whitespace() {
        let err = parse_model("model name").unwrap_err();
        assert!(err.contains("whitespace"), "message: {err}");
    }

    #[test]
    fn test_parse_model_rejects_pipe() {
        let err = parse_model("model|cmd").unwrap_err();
        assert!(err.contains("invalid character"), "message: {err}");
    }

    #[test]
    fn test_parse_model_rejects_semicolon() {
        assert!(parse_model("model;cmd").is_err());
    }

    #[test]
    fn test_parse_model_rejects_dollar() {
        assert!(parse_model("model$var").is_err());
    }

    #[test]
    fn test_parse_model_rejects_backtick() {
        assert!(parse_model("model`cmd`").is_err());
    }

    #[test]
    fn test_parse_model_rejects_too_long() {
        let long_model = "a".repeat(101);
        let err = parse_model(&long_model).unwrap_err();
        assert!(err.contains("too long"), "message: {err}");
    }

    #[test]
    fn test_parse_model_accepts_exactly_100_chars() {
        // 1 char start + 99 valid chars = 100 total
        let model = format!("a{}", "b".repeat(99));
        assert_eq!(model.len(), 100);
        assert!(parse_model(&model).is_ok());
    }

    // ---- Integration: clap rejects flag-like --model values ----

    #[test]
    fn test_cli_rejects_flag_like_model() {
        let result = Cli::try_parse_from([
            "actual",
            "adr-bot",
            "--model",
            "--allow-dangerously-skip-permissions",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn test_cli_accepts_valid_model() {
        let cli = Cli::try_parse_from(["actual", "adr-bot", "--model", "claude-sonnet-4-6"])
            .expect("expected Ok");
        assert_eq!(
            model_from_command(cli.command),
            Some("claude-sonnet-4-6".to_string())
        );
    }

    #[test]
    fn test_cli_rejects_model_with_shell_metacharacters() {
        let result = Cli::try_parse_from(["actual", "adr-bot", "--model", "model|cmd"]);
        assert!(result.is_err(), "expected clap to reject model with '|'");
    }

    /// Helper to extract ConfigAction from a parsed Config command.
    fn config_action_from_command(cmd: Command) -> Option<ConfigAction> {
        match cmd {
            Command::Config(args) => Some(args.action),
            _ => None,
        }
    }

    #[test]
    fn test_runner_from_non_sync_command_returns_none() {
        // Exercises the `_ => None` arm of runner_from_command.
        let cli = Cli::try_parse_from(["actual", "status"]).unwrap();
        assert_eq!(runner_from_command(cli.command), None);
    }

    #[test]
    fn test_config_action_from_non_config_command_returns_none() {
        // Exercises the `_ => None` arm of config_action_from_command.
        let cli = Cli::try_parse_from(["actual", "status"]).unwrap();
        assert!(config_action_from_command(cli.command).is_none());
    }

    // ---- ConfigAction parsing tests ----

    #[test]
    fn test_config_show_parses() {
        let cli = Cli::try_parse_from(["actual", "config", "show"]).unwrap();
        let action = config_action_from_command(cli.command).expect("expected Config command");
        assert!(matches!(action, ConfigAction::Show));
    }

    #[test]
    fn test_config_path_parses() {
        let cli = Cli::try_parse_from(["actual", "config", "path"]).unwrap();
        let action = config_action_from_command(cli.command).expect("expected Config command");
        assert!(matches!(action, ConfigAction::Path));
    }

    /// Helper to extract ConfigSetArgs from a ConfigAction.
    fn set_args_from_action(action: ConfigAction) -> Option<ConfigSetArgs> {
        match action {
            ConfigAction::Set(args) => Some(args),
            _ => None,
        }
    }

    #[test]
    fn test_config_set_parses() {
        let cli =
            Cli::try_parse_from(["actual", "config", "set", "options.batch_size", "5"]).unwrap();
        let action = config_action_from_command(cli.command).expect("expected Config command");
        let set_args = set_args_from_action(action).expect("expected Set action");
        assert_eq!(set_args.key, "options.batch_size");
        assert_eq!(set_args.value, "5");
    }

    #[test]
    fn test_set_args_from_non_set_action_returns_none() {
        // Exercises the `_ => None` arm of set_args_from_action.
        let cli = Cli::try_parse_from(["actual", "config", "show"]).unwrap();
        let action = config_action_from_command(cli.command).expect("expected Config command");
        assert!(set_args_from_action(action).is_none());
    }

    // ---- parse_budget NaN test ----

    #[test]
    fn test_parse_budget_rejects_nan() {
        let err = parse_budget("nan").unwrap_err();
        assert!(err.contains("non-negative"), "message: {err}");
    }

    // ---- --no-tui flag tests ----

    /// Helper to extract no_tui from a parsed AdrBot command.
    fn no_tui_from_command(cmd: Command) -> bool {
        match cmd {
            Command::AdrBot(args) => args.no_tui,
            _ => false,
        }
    }

    #[test]
    fn test_no_tui_flag_absent_is_false() {
        let cli = Cli::try_parse_from(["actual", "adr-bot"])
            .expect("adr-bot without --no-tui should parse");
        assert!(!no_tui_from_command(cli.command));
    }

    #[test]
    fn test_no_tui_flag_present_is_true() {
        let cli = Cli::try_parse_from(["actual", "adr-bot", "--no-tui"])
            .expect("adr-bot with --no-tui should parse");
        assert!(no_tui_from_command(cli.command));
    }

    #[test]
    fn test_no_tui_from_non_adr_bot_command_returns_false() {
        // Exercises the `_ => false` arm of no_tui_from_command.
        let cli = Cli::try_parse_from(["actual", "status"]).unwrap();
        assert!(!no_tui_from_command(cli.command));
    }

    // ---- RunnerChoice::display_name tests ----

    #[test]
    fn test_display_name_claude_cli() {
        assert_eq!(RunnerChoice::ClaudeCli.display_name(), "claude-cli");
    }

    #[test]
    fn test_display_name_anthropic_api() {
        assert_eq!(RunnerChoice::AnthropicApi.display_name(), "anthropic-api");
    }

    #[test]
    fn test_display_name_openai_api() {
        assert_eq!(RunnerChoice::OpenAiApi.display_name(), "openai-api");
    }

    #[test]
    fn test_display_name_codex_cli() {
        assert_eq!(RunnerChoice::CodexCli.display_name(), "codex-cli");
    }

    #[test]
    fn test_display_name_cursor_cli() {
        assert_eq!(RunnerChoice::CursorCli.display_name(), "cursor-cli");
    }

    // ---- model_compatibility_warning tests ----

    #[test]
    fn test_compat_claude_cli_with_anthropic_model_ok() {
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("claude-sonnet-4-5")
            .is_none());
    }

    #[test]
    fn test_compat_claude_cli_with_short_alias_ok() {
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("sonnet")
            .is_none());
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("opus")
            .is_none());
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("haiku")
            .is_none());
    }

    #[test]
    fn test_compat_claude_cli_with_openai_model_warns() {
        let warn = RunnerChoice::ClaudeCli
            .model_compatibility_warning("gpt-4o")
            .unwrap();
        assert!(warn.contains("OpenAI"), "msg: {warn}");
        assert!(warn.contains("openai-api"), "msg: {warn}");
    }

    #[test]
    fn test_compat_claude_cli_with_codex_model_warns() {
        let warn = RunnerChoice::ClaudeCli
            .model_compatibility_warning("gpt-5.2-codex")
            .unwrap();
        assert!(warn.contains("Codex"), "msg: {warn}");
        assert!(warn.contains("codex-cli"), "msg: {warn}");
    }

    #[test]
    fn test_compat_anthropic_api_with_short_alias_warns() {
        let warn = RunnerChoice::AnthropicApi
            .model_compatibility_warning("sonnet")
            .unwrap();
        assert!(warn.contains("short alias"), "msg: {warn}");
        assert!(warn.contains("full model name"), "msg: {warn}");
    }

    #[test]
    fn test_compat_anthropic_api_with_full_name_ok() {
        assert!(RunnerChoice::AnthropicApi
            .model_compatibility_warning("claude-sonnet-4-5")
            .is_none());
    }

    #[test]
    fn test_compat_anthropic_api_with_openai_model_warns() {
        let warn = RunnerChoice::AnthropicApi
            .model_compatibility_warning("gpt-4o")
            .unwrap();
        assert!(warn.contains("OpenAI"), "msg: {warn}");
    }

    #[test]
    fn test_compat_anthropic_api_with_codex_model_warns() {
        let warn = RunnerChoice::AnthropicApi
            .model_compatibility_warning("gpt-5.2-codex")
            .unwrap();
        assert!(warn.contains("Codex"), "msg: {warn}");
    }

    #[test]
    fn test_compat_openai_api_with_openai_model_ok() {
        assert!(RunnerChoice::OpenAiApi
            .model_compatibility_warning("gpt-4o")
            .is_none());
    }

    #[test]
    fn test_compat_openai_api_with_anthropic_model_warns() {
        let warn = RunnerChoice::OpenAiApi
            .model_compatibility_warning("claude-sonnet-4-6")
            .unwrap();
        assert!(warn.contains("Anthropic"), "msg: {warn}");
    }

    #[test]
    fn test_compat_openai_api_with_short_alias_warns() {
        let warn = RunnerChoice::OpenAiApi
            .model_compatibility_warning("haiku")
            .unwrap();
        assert!(warn.contains("Anthropic"), "msg: {warn}");
    }

    #[test]
    fn test_compat_openai_api_with_codex_model_warns() {
        let warn = RunnerChoice::OpenAiApi
            .model_compatibility_warning("gpt-5.2-codex")
            .unwrap();
        assert!(warn.contains("Codex"), "msg: {warn}");
    }

    #[test]
    fn test_compat_codex_cli_with_codex_model_ok() {
        assert!(RunnerChoice::CodexCli
            .model_compatibility_warning("gpt-5.2-codex")
            .is_none());
    }

    #[test]
    fn test_compat_codex_cli_with_openai_model_ok() {
        // OpenAI models on codex-cli are fine (codex uses OpenAI API)
        assert!(RunnerChoice::CodexCli
            .model_compatibility_warning("gpt-4o")
            .is_none());
    }

    #[test]
    fn test_compat_codex_cli_with_anthropic_model_warns() {
        let warn = RunnerChoice::CodexCli
            .model_compatibility_warning("claude-sonnet-4-5")
            .unwrap();
        assert!(warn.contains("Anthropic"), "msg: {warn}");
    }

    #[test]
    fn test_compat_cursor_cli_known_models_no_warning() {
        // Known cursor models should not produce warnings
        assert!(RunnerChoice::CursorCli
            .model_compatibility_warning("auto")
            .is_none());
        assert!(RunnerChoice::CursorCli
            .model_compatibility_warning("opus-4.6")
            .is_none());
        assert!(RunnerChoice::CursorCli
            .model_compatibility_warning("sonnet-4.6")
            .is_none());
        assert!(RunnerChoice::CursorCli
            .model_compatibility_warning("grok")
            .is_none());
        assert!(RunnerChoice::CursorCli
            .model_compatibility_warning("kimi-k2.5")
            .is_none());
    }

    #[test]
    fn test_compat_cursor_cli_unknown_model_warns() {
        // Unknown models should produce a soft warning with helpful message
        let warn = RunnerChoice::CursorCli
            .model_compatibility_warning("claude-sonnet-4-5")
            .unwrap();
        assert!(warn.contains("not in known list"), "msg: {warn}");
        assert!(warn.contains("cursor-agent models"), "msg: {warn}");

        let warn = RunnerChoice::CursorCli
            .model_compatibility_warning("gpt-4o")
            .unwrap();
        assert!(warn.contains("not in known list"), "msg: {warn}");

        let warn = RunnerChoice::CursorCli
            .model_compatibility_warning("my-custom-model")
            .unwrap();
        assert!(warn.contains("not in known list"), "msg: {warn}");
    }

    #[test]
    fn test_compat_unknown_model_warns() {
        // Unknown/custom models should trigger warnings on all runners
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("my-custom-model")
            .is_some());
        assert!(RunnerChoice::AnthropicApi
            .model_compatibility_warning("my-custom-model")
            .is_some());
        assert!(RunnerChoice::OpenAiApi
            .model_compatibility_warning("my-custom-model")
            .is_some());
        assert!(RunnerChoice::CodexCli
            .model_compatibility_warning("my-custom-model")
            .is_some());
        // Cursor also warns for unknown models (soft warning — may still work)
        assert!(RunnerChoice::CursorCli
            .model_compatibility_warning("my-custom-model")
            .is_some());
    }

    #[test]
    fn test_compat_case_insensitive() {
        // Model matching should be case-insensitive
        let warn = RunnerChoice::ClaudeCli
            .model_compatibility_warning("GPT-4o")
            .unwrap();
        assert!(warn.contains("OpenAI"), "case-insensitive match: {warn}");
    }

    #[test]
    fn test_compat_o1_o3_o4_prefixes() {
        // OpenAI o-series models
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("o1-preview")
            .is_some());
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("o3-mini")
            .is_some());
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("o4-mini")
            .is_some());
    }

    #[test]
    fn test_compat_chatgpt_prefix() {
        assert!(RunnerChoice::ClaudeCli
            .model_compatibility_warning("chatgpt-4o-latest")
            .is_some());
    }

    // ---- infer_from_model tests ----

    #[test]
    fn test_infer_from_model_claude_short_aliases() {
        assert_eq!(
            RunnerChoice::infer_from_model("sonnet").unwrap(),
            RunnerChoice::ClaudeCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("opus").unwrap(),
            RunnerChoice::ClaudeCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("haiku").unwrap(),
            RunnerChoice::ClaudeCli
        );
        // Case insensitive
        assert_eq!(
            RunnerChoice::infer_from_model("Sonnet").unwrap(),
            RunnerChoice::ClaudeCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("HAIKU").unwrap(),
            RunnerChoice::ClaudeCli
        );
    }

    #[test]
    fn test_infer_from_model_anthropic_full_ids() {
        assert_eq!(
            RunnerChoice::infer_from_model("claude-sonnet-4-6").unwrap(),
            RunnerChoice::AnthropicApi
        );
        assert_eq!(
            RunnerChoice::infer_from_model("claude-opus-4").unwrap(),
            RunnerChoice::AnthropicApi
        );
    }

    #[test]
    fn test_infer_from_model_openai() {
        // All OpenAI-family models now route to CodexCli (which supports
        // ChatGPT OAuth).  OpenAiApi is only used with explicit --runner.
        assert_eq!(
            RunnerChoice::infer_from_model("gpt-5.2").unwrap(),
            RunnerChoice::CodexCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("gpt-4o").unwrap(),
            RunnerChoice::CodexCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("o1-preview").unwrap(),
            RunnerChoice::CodexCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("o3-mini").unwrap(),
            RunnerChoice::CodexCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("o4-mini").unwrap(),
            RunnerChoice::CodexCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("chatgpt-4o-latest").unwrap(),
            RunnerChoice::CodexCli
        );
        // Case insensitive
        assert_eq!(
            RunnerChoice::infer_from_model("GPT-5.2").unwrap(),
            RunnerChoice::CodexCli
        );
    }

    #[test]
    fn test_infer_from_model_codex() {
        // Legacy codex-* prefix
        assert_eq!(
            RunnerChoice::infer_from_model("codex-mini").unwrap(),
            RunnerChoice::CodexCli
        );
        // Current gpt-*-codex naming pattern
        assert_eq!(
            RunnerChoice::infer_from_model("gpt-5.2-codex").unwrap(),
            RunnerChoice::CodexCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("gpt-5.1-codex-mini").unwrap(),
            RunnerChoice::CodexCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("gpt-5.1-codex-max").unwrap(),
            RunnerChoice::CodexCli
        );
        assert_eq!(
            RunnerChoice::infer_from_model("gpt-5-codex").unwrap(),
            RunnerChoice::CodexCli
        );
    }

    #[test]
    fn test_infer_from_model_unknown_returns_error() {
        assert!(RunnerChoice::infer_from_model("my-custom-model").is_err());
        assert!(RunnerChoice::infer_from_model("llama-3").is_err());
        assert!(RunnerChoice::infer_from_model("gemini-pro").is_err());
        // Verify error message is helpful
        let err = RunnerChoice::infer_from_model("gemini-pro").unwrap_err();
        assert!(err.contains("Unrecognized model"), "msg: {err}");
        assert!(err.contains("--runner"), "msg: {err}");
    }

    // ---- runner_candidates tests ----

    #[test]
    fn test_runner_candidates_short_aliases() {
        assert_eq!(
            runner_candidates("sonnet"),
            vec![RunnerChoice::ClaudeCli, RunnerChoice::AnthropicApi]
        );
        assert_eq!(
            runner_candidates("opus"),
            vec![RunnerChoice::ClaudeCli, RunnerChoice::AnthropicApi]
        );
        assert_eq!(
            runner_candidates("haiku"),
            vec![RunnerChoice::ClaudeCli, RunnerChoice::AnthropicApi]
        );
    }

    #[test]
    fn test_runner_candidates_claude_full_ids() {
        assert_eq!(
            runner_candidates("claude-sonnet-4-6"),
            vec![RunnerChoice::AnthropicApi, RunnerChoice::ClaudeCli]
        );
        assert_eq!(
            runner_candidates("claude-opus-4"),
            vec![RunnerChoice::AnthropicApi, RunnerChoice::ClaudeCli]
        );
    }

    #[test]
    fn test_runner_candidates_openai_models() {
        let expected = vec![
            RunnerChoice::CodexCli,
            RunnerChoice::OpenAiApi,
            RunnerChoice::CursorCli,
        ];
        assert_eq!(runner_candidates("gpt-5.2"), expected);
        assert_eq!(runner_candidates("gpt-4o"), expected);
        assert_eq!(runner_candidates("o1-preview"), expected);
        assert_eq!(runner_candidates("o3-mini"), expected);
        assert_eq!(runner_candidates("chatgpt-4o-latest"), expected);
    }

    #[test]
    fn test_runner_candidates_codex_models() {
        let expected = vec![RunnerChoice::CodexCli, RunnerChoice::CursorCli];
        assert_eq!(runner_candidates("gpt-5.2-codex"), expected);
        assert_eq!(runner_candidates("gpt-5.1-codex-mini"), expected);
        assert_eq!(runner_candidates("codex-mini"), expected);
    }

    #[test]
    fn test_runner_candidates_unrecognized_models() {
        assert_eq!(
            runner_candidates("my-custom-model"),
            vec![RunnerChoice::CursorCli]
        );
        assert_eq!(
            runner_candidates("gemini-pro"),
            vec![RunnerChoice::CursorCli]
        );
    }

    #[test]
    fn test_runner_candidates_first_element_consistency() {
        // Consistent with existing infer_from_model behavior
        assert_eq!(runner_candidates("sonnet")[0], RunnerChoice::ClaudeCli);
        assert_eq!(runner_candidates("gpt-4o")[0], RunnerChoice::CodexCli);
    }

    #[test]
    fn test_runner_candidates_unrecognized_does_not_break_infer_from_model() {
        // runner_candidates must not break the contract that infer_from_model("gemini-pro") returns Err
        assert!(RunnerChoice::infer_from_model("gemini-pro").is_err());
        assert!(RunnerChoice::infer_from_model("my-custom-model").is_err());
    }

    // ---- model-detection helper tests ----

    #[test]
    fn test_is_claude_short_alias() {
        assert!(is_claude_short_alias("sonnet"));
        assert!(is_claude_short_alias("opus"));
        assert!(is_claude_short_alias("haiku"));
        assert!(!is_claude_short_alias("claude-sonnet-4-6"));
        assert!(!is_claude_short_alias("gpt-4o"));
    }

    #[test]
    fn test_is_anthropic_model() {
        assert!(is_anthropic_model("claude-sonnet-4-6"));
        assert!(is_anthropic_model("sonnet"));
        assert!(is_anthropic_model("opus"));
        assert!(is_anthropic_model("haiku"));
        assert!(!is_anthropic_model("gpt-4o"));
        assert!(!is_anthropic_model("codex-mini"));
    }

    #[test]
    fn test_is_openai_model() {
        assert!(is_openai_model("gpt-4o"));
        assert!(is_openai_model("gpt-5.2"));
        assert!(is_openai_model("o1-preview"));
        assert!(is_openai_model("o3-mini"));
        assert!(is_openai_model("o4-mini"));
        assert!(is_openai_model("chatgpt-4o-latest"));
        assert!(!is_openai_model("claude-sonnet-4-6"));
        assert!(!is_openai_model("codex-mini"));
        // Codex models must NOT be classified as openai-api models
        assert!(!is_openai_model("gpt-5.2-codex"));
        assert!(!is_openai_model("gpt-5.1-codex-mini"));
        assert!(!is_openai_model("gpt-5.1-codex-max"));
    }

    #[test]
    fn test_is_codex_model() {
        // Legacy codex-* prefix
        assert!(is_codex_model("codex-mini"));
        // Current gpt-*-codex naming pattern
        assert!(is_codex_model("gpt-5.2-codex"));
        assert!(is_codex_model("gpt-5.1-codex-mini"));
        assert!(is_codex_model("gpt-5.1-codex-max"));
        assert!(is_codex_model("gpt-5-codex"));
        // Non-codex models
        assert!(!is_codex_model("gpt-4o"));
        assert!(!is_codex_model("gpt-5.2"));
        assert!(!is_codex_model("claude-sonnet-4-6"));
    }

    // ---- ModelsArgs / --no-fetch flag tests ----

    fn no_fetch_from_command(cmd: Command) -> bool {
        match cmd {
            Command::Models(args) => args.no_fetch,
            _ => false,
        }
    }

    #[test]
    fn test_models_no_fetch_flag_absent_is_false() {
        let cli = Cli::try_parse_from(["actual", "models"])
            .expect("models without --no-fetch should parse");
        assert!(!no_fetch_from_command(cli.command));
    }

    #[test]
    fn test_models_no_fetch_flag_present_is_true() {
        let cli = Cli::try_parse_from(["actual", "models", "--no-fetch"])
            .expect("models with --no-fetch should parse");
        assert!(no_fetch_from_command(cli.command));
    }

    #[test]
    fn test_models_parses() {
        let cli =
            Cli::try_parse_from(["actual", "models"]).expect("models subcommand should parse");
        assert!(matches!(cli.command, Command::Models(_)));
    }

    #[test]
    fn test_no_fetch_from_non_models_command_returns_false() {
        // Exercises the `_ => false` arm of no_fetch_from_command
        let cli = Cli::try_parse_from(["actual", "status"]).unwrap();
        assert!(!no_fetch_from_command(cli.command));
    }

    /// Parse `argv` and return the advisor args, or `None` when parsing fails or
    /// the command is not `advisor`.
    fn advisor_args_from(argv: &[&str]) -> Option<AdvisorArgs> {
        match Cli::try_parse_from(argv).ok()?.command {
            Command::Advisor(a) => Some(a),
            _ => None,
        }
    }

    #[test]
    fn test_advisor_query_and_flags_parse() {
        let a = advisor_args_from(&[
            "actual",
            "advisor",
            "why the app router?",
            "--repo",
            "myrepo",
        ])
        .expect("advisor with a question should parse");
        assert_eq!(a.query.as_deref(), Some("why the app router?"));
        assert_eq!(a.repo.as_deref(), Some("myrepo"));
        assert!(!a.show_scope);
    }

    #[test]
    fn test_advisor_show_scope_makes_query_optional() {
        let a = advisor_args_from(&["actual", "advisor", "--show-scope"])
            .expect("--show-scope needs no question");
        assert!(a.query.is_none());
        assert!(a.show_scope);
    }

    #[test]
    fn test_advisor_repo_change_makes_query_optional() {
        let a = advisor_args_from(&["actual", "advisor", "--repo", "none"])
            .expect("a --repo change needs no question");
        assert!(a.query.is_none());
        assert_eq!(a.repo.as_deref(), Some("none"));
    }

    #[test]
    fn test_advisor_requires_question_or_scope_flag() {
        // Neither a question nor a scope flag → clap rejects the invocation.
        assert!(advisor_args_from(&["actual", "advisor"]).is_none());
    }

    #[test]
    fn test_advisor_args_from_non_advisor_command_is_none() {
        // Covers the helper's non-advisor fallback arm.
        assert!(advisor_args_from(&["actual", "status"]).is_none());
    }

    /// Extract `rules index` arguments from a parsed command.
    ///
    /// A helper returning `Option` rather than a `match` with `panic!` arms,
    /// matching `advisor_args_from` above: the fallback is then an ordinary
    /// value a test can assert on, instead of an unreachable arm that no test
    /// can execute.
    fn rules_index_args_from(argv: &[&str]) -> Option<RulesIndexArgs> {
        match Cli::try_parse_from(argv).ok()?.command {
            Command::Rules(args) => match args.action {
                RulesAction::Index(index) => Some(index),
                _ => None,
            },
            _ => None,
        }
    }

    #[test]
    fn test_rules_index_clear_parses() {
        let index = rules_index_args_from(["actual", "rules", "index", "--clear"].as_slice())
            .expect("expected rules index command");
        assert!(index.clear);
        assert!(!index.rebuild);
    }

    /// Covers the helper's two non-index fallback arms.
    #[test]
    fn test_rules_index_args_from_other_commands_is_none() {
        assert!(rules_index_args_from(["actual", "rules", "ls"].as_slice()).is_none());
        assert!(rules_index_args_from(["actual", "status"].as_slice()).is_none());
    }

    /// Extract `plan-check` arguments from a parsed command.
    fn plan_check_args_from(argv: &[&str]) -> Option<PlanCheckArgs> {
        match Cli::try_parse_from(argv).ok()?.command {
            Command::PlanCheck(args) => Some(args),
            _ => None,
        }
    }

    fn rules_select_args_from(argv: &[&str]) -> Option<RulesSelectArgs> {
        match Cli::try_parse_from(argv).ok()?.command {
            Command::Rules(rules) => match rules.action {
                RulesAction::Select(args) => Some(args),
                _ => None,
            },
            _ => None,
        }
    }

    /// `--by-adr` changes what `--limit` counts, so it has to survive parsing
    /// alongside it rather than being read from a default.
    #[test]
    fn test_rules_select_parses_by_adr() {
        let args = rules_select_args_from(&[
            "actual",
            "rules",
            "select",
            "--file",
            "src/lib.rs",
            "--by-adr",
            "--limit",
            "2",
        ])
        .expect("expected a rules select command");
        assert!(args.by_adr);
        assert_eq!(args.limit, 2);

        let plain = rules_select_args_from(&["actual", "rules", "select", "a plan"])
            .expect("expected a rules select command");
        assert!(!plain.by_adr);
    }

    /// Grouped selection is stage 1 only, so accepting stage-2 tuning flags
    /// would imply they shape an answer that never consults them.
    #[test]
    fn test_rules_select_by_adr_rejects_stage_two_tuning_flags() {
        for (flag, value) in [
            ("--candidates", "12"),
            ("--runner", "anthropic-api"),
            ("--model", "claude-sonnet-4-6"),
        ] {
            let error = Cli::try_parse_from([
                "actual", "rules", "select", "a plan", "--by-adr", flag, value,
            ])
            .expect_err("stage-2 tuning must conflict with --by-adr");
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    /// `--min-score` parses as a float and is absent by default, so the
    /// config key decides when the flag is not given.
    #[test]
    fn test_rules_select_parses_min_score() {
        let args = rules_select_args_from(&[
            "actual",
            "rules",
            "select",
            "--file",
            "src/lib.rs",
            "--min-score",
            "1.5",
        ])
        .expect("expected a rules select command");
        assert_eq!(args.min_score, Some(1.5));

        let plain = rules_select_args_from(&["actual", "rules", "select", "a plan"])
            .expect("expected a rules select command");
        assert_eq!(plain.min_score, None);
    }

    /// A non-finite floor can silently reject every document (`score >= NaN`
    /// is always false), while a negative floor is nonsensical. All commands
    /// that expose the knob reject those values at the CLI boundary.
    #[test]
    fn test_rules_score_floor_rejects_negative_and_non_finite_values() {
        for value in ["-1", "NaN", "inf", "-inf"] {
            for argv in [
                vec![
                    "actual",
                    "rules",
                    "select",
                    "--file",
                    "src/lib.rs",
                    "--min-score",
                    value,
                ],
                vec![
                    "actual",
                    "rules",
                    "eval",
                    "--golden",
                    "golden.json",
                    "--min-score",
                    value,
                ],
                vec![
                    "actual",
                    "rules",
                    "brief",
                    "--file",
                    "src/lib.rs",
                    "--min-score",
                    value,
                ],
            ] {
                let error = Cli::try_parse_from(argv).expect_err("invalid floor must be rejected");
                assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
                assert!(error.to_string().contains("non-negative finite"), "{error}");
            }
        }
    }

    /// Covers the helper's two non-select fallback arms.
    #[test]
    fn test_rules_select_args_from_other_commands_is_none() {
        assert!(rules_select_args_from(&["actual", "rules", "ls"]).is_none());
        assert!(rules_select_args_from(&["actual", "status"]).is_none());
    }

    /// The hook case: a path and no plan. This is the call `rules select`
    /// refused before, which left `""` as the only way to ask it.
    #[test]
    fn test_rules_select_accepts_a_file_without_a_plan() {
        let args = rules_select_args_from(&[
            "actual",
            "rules",
            "select",
            "--file",
            "src/rules/scope/index.rs",
            "--no-rank",
        ])
        .expect("expected a rules select command");
        assert!(args.plan.is_empty());
        assert_eq!(args.files, vec!["src/rules/scope/index.rs".to_string()]);
        assert!(args.no_rank);
    }

    /// A plan alone still parses: `--file` is what became optional, not the
    /// requirement that a query name something.
    #[test]
    fn test_rules_select_accepts_a_plan_without_a_file() {
        let args = rules_select_args_from(&["actual", "rules", "select", "rotate", "the", "keys"])
            .expect("expected a rules select command");
        assert_eq!(
            args.plan,
            vec!["rotate".to_string(), "the".to_string(), "keys".to_string()]
        );
        assert!(args.files.is_empty());
    }

    /// Neither a plan nor a file names anything to match, so it stays a usage
    /// error rather than selecting against an empty query.
    #[test]
    fn test_rules_select_requires_a_plan_or_a_file() {
        let error = Cli::try_parse_from(["actual", "rules", "select", "--no-rank"])
            .expect_err("expected a usage error");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(error.to_string().contains("PLAN"), "{error}");
    }

    /// An argv `--file` value that is empty after trimming does not name a
    /// path. A blank plan is checked in `exec_select`, where `--file` is known.
    #[test]
    fn test_rules_select_rejects_empty_file_values() {
        for argv in [
            vec!["actual", "rules", "select", "--file", ""],
            vec!["actual", "rules", "select", "--file", " \t "],
        ] {
            let error = Cli::try_parse_from(argv).expect_err("expected an invalid value");
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
            assert!(
                error
                    .to_string()
                    .contains("must not be empty or whitespace"),
                "{error}"
            );
        }
    }

    /// A script written when the plan was required passes `""` beside a path.
    #[test]
    fn test_rules_select_accepts_a_blank_plan_beside_a_file() {
        let args = rules_select_args_from(&["actual", "rules", "select", "", "--file", "a.rs"])
            .expect("blank plan with a file parses");
        assert_eq!(args.plan, vec![String::new()]);
        assert_eq!(args.files, vec!["a.rs".to_string()]);
    }

    /// `--help` is the interface a reader reaches for when briefing seems not
    /// to fire, so it has to say what `--file` alone does and does not answer.
    /// A path-only query scores on the path field only, and a rule set whose
    /// `verify` blocks name no paths returns nothing for every file -- which
    /// is not the same as those rules not governing it. Pinned here because
    /// the wrong conclusion was drawn from exactly this command.
    #[test]
    fn test_rules_select_help_documents_a_file_without_a_plan() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let rules = cmd.find_subcommand("rules").expect("rules");
        let mut select = rules.find_subcommand("select").expect("select").clone();
        let help = select.render_long_help().to_string();
        assert!(
            help.contains("or a path with no plan"),
            "subcommand about does not mention a path-only query: {help}"
        );
        assert!(
            help.contains("Optional when at least one `--file` is given"),
            "PLAN help does not document the path-only case: {help}"
        );
        assert!(
            help.contains("not a stand-in for a plan"),
            "--file help does not warn that it is not a plan: {help}"
        );
        assert!(
            help.contains("rules brief --file"),
            "--file help does not point at the command that answers for a file: {help}"
        );
    }

    #[test]
    fn test_plan_check_parses_the_positional_plan_with_defaults() {
        let args = plan_check_args_from(&["actual", "plan-check", "Add", "caching"])
            .expect("expected a plan-check command");
        assert_eq!(args.plan, vec!["Add".to_string(), "caching".to_string()]);
        assert!(!args.claude_hook);
        assert!(!args.no_rank);
        assert!(!args.json);
        assert!(!args.rebuild);
        assert_eq!(args.limit, 40);
        assert_eq!(args.candidates, 60);
        assert_eq!(args.max_rules, 40);
        assert!(args.runner.is_none());
        assert!(args.model.is_none());
        assert!(args.rules_dir.is_none());
    }

    #[test]
    fn test_plan_check_claude_hook_needs_no_positional_plan() {
        let args = plan_check_args_from(&["actual", "plan-check", "--claude-hook"])
            .expect("--claude-hook needs no positional plan");
        assert!(args.claude_hook);
        assert!(args.plan.is_empty());
    }

    #[test]
    fn test_plan_check_rules_dir_and_no_rank_parse() {
        let args = plan_check_args_from(&[
            "actual",
            "plan-check",
            "--no-rank",
            "--rules-dir",
            "/repo/.actual/rules",
            "a plan",
        ])
        .expect("expected a plan-check command");
        assert!(args.no_rank);
        assert_eq!(
            args.rules_dir.as_deref(),
            Some(std::path::Path::new("/repo/.actual/rules"))
        );
    }

    /// `--plan-file` and `--claude-hook` name mutually exclusive plan
    /// sources: the hook always resolves the plan from its own envelope, so
    /// combining them is a usage error rather than a silently ignored flag.
    #[test]
    fn test_plan_check_plan_file_conflicts_with_claude_hook() {
        assert!(Cli::try_parse_from([
            "actual",
            "plan-check",
            "--claude-hook",
            "--plan-file",
            "plan.md",
        ])
        .is_err());
    }

    #[test]
    fn test_plan_check_args_from_other_commands_is_none() {
        assert!(plan_check_args_from(&["actual", "status"]).is_none());
    }

    // ---- ImplCheckArgs / `impl-check` parsing tests ----

    /// Extract `impl-check` arguments from a parsed command.
    #[test]
    fn test_gate_checks_parse_max_rules_and_selection_only() {
        let plan = plan_check_args_from(&["actual", "plan-check", "a plan"]).unwrap();
        assert_eq!(plan.max_rules, 40);
        assert!(!plan.selection_only);
        let plan = plan_check_args_from(&[
            "actual",
            "plan-check",
            "--max-rules",
            "80",
            "--selection-only",
            "a plan",
        ])
        .unwrap();
        assert_eq!(plan.max_rules, 80);
        assert!(plan.selection_only);
        let diff = impl_check_args_from(&[
            "actual",
            "impl-check",
            "--max-rules",
            "60",
            "--selection-only",
        ])
        .unwrap();
        assert_eq!(diff.max_rules, 60);
        assert!(diff.selection_only);
    }

    /// A cap of no rules would judge nothing, and a hook never stops before
    /// its judge.
    #[test]
    fn test_gate_checks_refuse_a_zero_cap_and_selection_only_in_a_hook() {
        assert!(plan_check_args_from(&["actual", "plan-check", "--max-rules", "0", "p"]).is_none());
        assert!(plan_check_args_from(&[
            "actual",
            "plan-check",
            "--selection-only",
            "--claude-hook"
        ])
        .is_none());
        assert!(impl_check_args_from(&[
            "actual",
            "impl-check",
            "--selection-only",
            "--codex-hook"
        ])
        .is_none());
    }

    fn impl_check_args_from(argv: &[&str]) -> Option<ImplCheckArgs> {
        match Cli::try_parse_from(argv).ok()?.command {
            Command::ImplCheck(args) => Some(args),
            _ => None,
        }
    }

    #[test]
    fn test_impl_check_parses_with_defaults() {
        let args = impl_check_args_from(&["actual", "impl-check"])
            .expect("expected an impl-check command");
        assert!(!args.claude_hook);
        assert!(!args.no_rank);
        assert!(!args.json);
        assert!(!args.rebuild);
        assert_eq!(args.limit, 60);
        assert_eq!(args.candidates, 150);
        assert_eq!(args.max_rules, 60);
        assert!(args.runner.is_none());
        assert!(args.model.is_none());
        assert!(args.rules_dir.is_none());
        assert!(args.diff_file.is_none());
        assert_eq!(args.max_rounds, DEFAULT_MAX_ROUNDS);
    }

    #[test]
    fn test_impl_check_claude_hook_parses() {
        let args = impl_check_args_from(&["actual", "impl-check", "--claude-hook"])
            .expect("expected an impl-check command");
        assert!(args.claude_hook);
    }

    #[test]
    fn test_impl_check_diff_file_parses() {
        let args = impl_check_args_from(&["actual", "impl-check", "--diff-file", "the.diff"])
            .expect("expected an impl-check command");
        assert_eq!(
            args.diff_file.as_deref(),
            Some(std::path::Path::new("the.diff"))
        );
    }

    #[test]
    fn test_impl_check_rules_dir_and_no_rank_parse() {
        let args = impl_check_args_from(&[
            "actual",
            "impl-check",
            "--no-rank",
            "--rules-dir",
            "/repo/.actual/rules",
        ])
        .expect("expected an impl-check command");
        assert!(args.no_rank);
        assert_eq!(
            args.rules_dir.as_deref(),
            Some(std::path::Path::new("/repo/.actual/rules"))
        );
    }

    /// `--diff-file` and `--claude-hook` name mutually exclusive diff
    /// sources: the hook always resolves the diff from the working tree, so
    /// combining them is a usage error rather than a silently ignored flag.
    #[test]
    fn test_impl_check_diff_file_conflicts_with_claude_hook() {
        assert!(Cli::try_parse_from([
            "actual",
            "impl-check",
            "--claude-hook",
            "--diff-file",
            "the.diff",
        ])
        .is_err());
    }

    #[test]
    fn test_impl_check_args_from_other_commands_is_none() {
        assert!(impl_check_args_from(&["actual", "status"]).is_none());
    }

    #[test]
    fn test_impl_check_rejects_max_rounds_zero() {
        let result = Cli::try_parse_from(["actual", "impl-check", "--max-rounds", "0"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_impl_check_accepts_valid_max_rounds() {
        let args = impl_check_args_from(&["actual", "impl-check", "--max-rounds", "5"])
            .expect("expected an impl-check command");
        assert_eq!(args.max_rounds, 5);
    }

    /// `impl-check` must be listed at the top level and its own `--help` must
    /// document the exit-code contract, the same way `plan-check`'s does.
    #[test]
    fn test_impl_check_is_listed_and_documents_exit_codes() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        assert!(
            cmd.find_subcommand("impl-check").is_some(),
            "impl-check is not a registered subcommand"
        );
        let mut sub = cmd.find_subcommand("impl-check").unwrap().clone();
        let help = sub.render_long_help().to_string();
        assert!(
            help.contains("Exit codes") && help.contains("6 when the check couldn't run"),
            "impl-check --help does not document exit codes: {help}"
        );
    }

    /// `--strict` is direct mode's alone: a hook must keep failing open.
    #[test]
    fn test_strict_is_refused_beside_a_hook_flag() {
        for command in ["plan-check", "impl-check"] {
            assert!(Cli::try_parse_from(["actual", command, "--strict"]).is_ok());
            for hook in ["--claude-hook", "--codex-hook"] {
                assert!(
                    Cli::try_parse_from(["actual", command, "--strict", hook]).is_err(),
                    "{command} --strict {hook}"
                );
            }
        }
    }

    // ---- SessionSummaryArgs / `session summary` parsing tests ----

    fn stats_args_from(argv: &[&str]) -> Result<StatsArgs, clap::Error> {
        let argv = [&["actual", "stats"], argv].concat();
        StatsArgs::try_parse_from(&argv[1..])
    }

    #[test]
    fn test_stats_defaults_to_the_last_seven_days() {
        let args = stats_args_from(&[]).unwrap();
        assert_eq!(args.since, Since::Last(chrono::TimeDelta::days(7)));
        assert_eq!((args.repo, args.json), (None, false));
    }

    #[test]
    fn test_stats_since_takes_hours_days_weeks_or_all() {
        let since = |value: &str| {
            stats_args_from(&["--since", value])
                .map(|args| args.since)
                .ok()
        };
        assert_eq!(
            since("24h"),
            Some(Since::Last(chrono::TimeDelta::hours(24)))
        );
        assert_eq!(since("30D"), Some(Since::Last(chrono::TimeDelta::days(30))));
        assert_eq!(since("4w"), Some(Since::Last(chrono::TimeDelta::weeks(4))));
        assert_eq!(since("all"), Some(Since::All));
        for bad in [
            "",
            "d",
            "0d",
            "-1d",
            "7",
            "7y",
            "1.5d",
            "99999999999999w",
            "200000000w",
            "7é",
        ] {
            assert_eq!(since(bad), None, "{bad:?} should not parse");
        }
    }

    #[test]
    fn test_stats_takes_repo_and_json() {
        let args = stats_args_from(&["--repo", "/repo", "--json"]).unwrap();
        assert_eq!(args.repo.as_deref(), Some(std::path::Path::new("/repo")));
        assert!(args.json);
    }

    /// Extract `session summary` arguments, or `None` when the command line
    /// does not parse to one.
    fn session_summary_args_from(argv: &[&str]) -> Option<SessionSummaryArgs> {
        match Cli::try_parse_from(argv).ok()?.command {
            Command::Session(args) => match args.action {
                SessionAction::Summary(summary) => Some(summary),
            },
            _ => None,
        }
    }

    /// The hook form: what `impl-gate.sh` will run, with the rules directory
    /// it already resolved.
    #[test]
    fn test_session_summary_hook_form_parses() {
        let args = session_summary_args_from(&[
            "actual",
            "session",
            "summary",
            "--claude-hook",
            "--rules-dir",
            "/repo/.actual/rules",
        ])
        .expect("expected a session summary command");
        assert!(args.claude_hook);
        assert_eq!(
            args.rules_dir.as_deref(),
            Some(std::path::Path::new("/repo/.actual/rules"))
        );
        assert_eq!(args.session, None);
        assert!(!args.json);
    }

    #[test]
    fn test_session_summary_direct_form_parses() {
        let args = session_summary_args_from(&[
            "actual",
            "session",
            "summary",
            "--session",
            "s1",
            "--repo",
            "/repo",
            "--json",
        ])
        .expect("expected a session summary command");
        assert!(!args.claude_hook);
        assert_eq!(args.session.as_deref(), Some("s1"));
        assert_eq!(args.repo.as_deref(), Some(std::path::Path::new("/repo")));
        assert!(args.json);
    }

    /// One of the two modes is required, and the direct-mode flags cannot
    /// ride along on the hook, which never reads them.
    #[test]
    fn test_session_summary_rejects_no_mode_and_mixed_modes() {
        for argv in [
            &["actual", "session", "summary"][..],
            &[
                "actual",
                "session",
                "summary",
                "--claude-hook",
                "--session",
                "s1",
            ],
            &["actual", "session", "summary", "--claude-hook", "--json"],
        ] {
            assert!(session_summary_args_from(argv).is_none(), "{argv:?}");
        }
    }

    #[test]
    fn test_session_summary_args_from_another_command_is_none() {
        assert!(session_summary_args_from(&["actual", "status"]).is_none());
    }

    // ---- LoginArgs / `login` parsing tests ----

    /// `--device` stays out of help until the auth server offers the
    /// device-authorization grant. `--no-browser` shows the login help
    /// actually rendered, so the absence check cannot pass on an empty page.
    #[test]
    fn test_login_help_hides_the_device_flag() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let mut login = cmd
            .find_subcommand("login")
            .expect("login is a registered subcommand")
            .clone();
        for help in [
            login.render_help().to_string(),
            login.render_long_help().to_string(),
        ] {
            assert!(help.contains("--no-browser"), "{help}");
            assert!(
                !help.contains("--device"),
                "login help lists --device: {help}"
            );
        }
    }

    /// Hidden, not removed: `--device` still selects the device flow.
    #[test]
    fn test_login_device_flag_still_parses() {
        let cli = Cli::try_parse_from(["actual", "login", "--device"]).unwrap();
        #[rustfmt::skip]
        let Command::Login(args) = cli.command else { panic!("expected Login command") };
        assert!(args.device);
    }

    #[test]
    fn test_whoami_check_flag() {
        let cli = Cli::try_parse_from(["actual", "whoami"]).unwrap();
        #[rustfmt::skip]
        let Command::Whoami(args) = cli.command else { panic!("expected Whoami command") };
        assert!(!args.check);

        let cli = Cli::try_parse_from(["actual", "whoami", "--check"]).unwrap();
        #[rustfmt::skip]
        let Command::Whoami(args) = cli.command else { panic!("expected Whoami command") };
        assert!(args.check);
    }
}
