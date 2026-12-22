use std::borrow::Cow;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum ActualError {
    #[error("Claude Code is not installed")]
    ClaudeNotFound,

    /// The Codex CLI binary was not found.
    #[error("Codex CLI (codex) not found. Install with: npm install -g @openai/codex")]
    CodexNotFound,

    /// The Cursor agent CLI binary was not found.
    #[error("Cursor agent CLI (cursor-agent) not found. Install from: https://cursor.com/install")]
    CursorNotFound,

    /// The semgrep binary was not found.
    #[error("semgrep not found. Install with: pip install semgrep")]
    SemgrepNotFound,

    #[error("Claude Code is not authenticated")]
    ClaudeNotAuthenticated,

    #[error("Not signed in to Actual AI")]
    NotLoggedIn,

    /// A command that already printed what happened, as a status rather than
    /// a failure, and exits with this code so a script can tell. No error
    /// panel is shown for it.
    #[error("exit status {0}")]
    Reported(i32),

    #[error("Codex CLI is not authenticated. Set OPENAI_API_KEY or run: codex login")]
    CodexNotAuthenticated,

    #[error("Cursor CLI is not authenticated. Set CURSOR_API_KEY or run: cursor-agent login")]
    CursorNotAuthenticated,

    /// No runner was available for the given model after probing all candidates.
    #[error("No runner available for model '{model}'.\nTried:\n{tried}")]
    NoRunnerAvailable { model: String, tried: String },

    #[error("API key not set. Set {env_var} or configure the api key in your config")]
    ApiKeyMissing { env_var: String },

    /// Model '{model}' was explicitly requested with codex-cli but no API key is available.
    /// ChatGPT OAuth (codex login) only supports the Codex CLI default model.
    #[error(
        "Model '{model}' requires an OpenAI API key when used with codex-cli.\n\
         ChatGPT authentication only supports the default model.\n\
         Set OPENAI_API_KEY or use --runner openai-api."
    )]
    CodexCliModelRequiresApiKey { model: String },

    #[error("Runner failed: {message}\nstderr: {stderr}")]
    RunnerFailed { message: String, stderr: String },

    #[error("Insufficient credits: {message}")]
    CreditBalanceTooLow { message: String },

    #[error("Failed to parse runner output: {0}")]
    RunnerOutputParse(#[from] serde_json::Error),

    #[error("Analysis returned no projects")]
    AnalysisEmpty,

    #[error("API request failed: {0}")]
    ApiError(String),

    #[error("API returned error: {code}: {message}")]
    ApiResponseError { code: String, message: String },

    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Config error: {0}")]
    ConfigError(String),

    /// A command-line argument the command can't use: a file that isn't one
    /// it acts on, a flag value it doesn't know, or a missing argument.
    /// Its own variant rather than [`Self::ConfigError`], whose hint points at
    /// `config.yaml`, which has nothing to do with it. Exit 2, as for an
    /// argument the command line parser refuses.
    #[error("Argument error: {0}")]
    InvalidArgument(String),

    #[error("Runner timed out after {seconds}s")]
    RunnerTimeout { seconds: u64 },

    #[error("User cancelled")]
    UserCancelled,

    #[error("Tailoring output validation failed: {0}")]
    TailoringValidationError(String),

    /// A stage-2 rule rank came back in a shape the selector cannot use.
    ///
    /// Its own variant rather than [`Self::TailoringValidationError`]: the two
    /// payloads share nothing but a shape of failure, and code branching on
    /// the tailoring variant should not catch a rank. This one is not fatal in
    /// practice — `rules select` records the message on the selection and
    /// answers from the deterministic prefilter — so a user meets it as a
    /// `Stage 2: failed` line rather than as an exit code.
    #[error("Rule rank output validation failed: {0}")]
    RuleRankInvalid(String),

    /// The plan-check conformance judge came back in a shape the checker
    /// cannot use.
    ///
    /// Its own variant for the same reason [`Self::RuleRankInvalid`] has one
    /// rather than reusing [`Self::TailoringValidationError`]: a judge failure
    /// and a tailoring failure share nothing but a shape of failure, and a
    /// direct-mode `plan-check` message that read "Tailoring output
    /// validation failed" for a conformance-judge problem would be actively
    /// misleading about what broke. Unlike a rank failure, this one *is*
    /// fatal to the check — `plan-check` has no third stage to fall back to,
    /// so the caller degrades to fail-open (hook) or "could not check"
    /// (direct mode) rather than to a lesser answer.
    #[error("Plan-check conformance judge output validation failed: {0}")]
    RuleCheckInvalid(String),

    #[error("Internal error: {0}")]
    InternalError(String),

    #[error("Terminal I/O error: {0}")]
    TerminalIOError(String),

    #[error("Actual AI API is being updated and will be available shortly")]
    ServiceUnavailable,

    /// api-service rejected the request as cross-organization (HTTP 403): the
    /// session's OAuth token is scoped to one org and the request targeted
    /// another. `message` states the condition (which orgs, HTTP 403); `hint`
    /// carries the actionable remediation, surfaced on the "Fix:" line like
    /// `NotLoggedIn` rather than baked into `Display`. The advisor command layer
    /// rebuilds both with the concrete session and target orgs.
    #[error("{message}")]
    OrgMismatch { message: String, hint: String },

    /// `report-bug --send <id>` was given an id the report built from its
    /// arguments no longer has: they changed since it was shown, or the
    /// sign-in did. Nothing was sent.
    #[error("The report changed since it was shown, so nothing was sent")]
    BugReportChanged,

    /// `report-bug --send` didn't send: a rate limit, an installation that
    /// takes no reports, or a failure on the way. The message says what to
    /// do, in the CLI's own words. Exit 3.
    #[error("{0}")]
    BugReportNotSent(String),

    /// The `--repo <value>` argument named a repository that could not be
    /// resolved to a connected repo — nothing matched, a short name was shared
    /// across owners, or the organization has no connected repositories. The
    /// message carries the full explanation, including the list of repositories
    /// the caller can choose from; the fix rides on the `hint()` line.
    #[error("{0}")]
    RepoNotFound(String),
    /// A decision failed a check before it could be saved: the local save
    /// check `actual adr new` runs, or Actual AI's own on create or update.
    /// One reason per line, in the order the check found them.
    #[error("{}", adr_invalid_message(.reasons))]
    AdrInvalid { reasons: Vec<String> },
    /// `actual adr check` found decision files that fail the save check. The
    /// report above the error names each file and reason.
    #[error("{0}")]
    AdrCheckFailed(String),
    /// Actual AI refused a decision request with HTTP 403: the sign-in lacks
    /// the decision scopes, belongs to another organization, or its member's
    /// role can't change decisions. `hint` names the remedy for that case.
    #[error("{message}")]
    AdrAccessDenied { message: String, hint: String },
    /// `actual adr create` found decisions that look like the one it was
    /// about to send, so it sent nothing.
    #[error("{message}")]
    AdrDuplicate { message: String, hint: String },
    /// A create reached Actual AI but no answer came back, so the decision
    /// may have been saved. Never retried; `hint` says how to look first.
    #[error("{message}")]
    AdrCreateUnconfirmed { message: String, hint: String },
    /// A grouped `publish` was answered, but the decision read back afterwards
    /// isn't active, or couldn't be read. The group's accept answers success
    /// even when it moves no row.
    #[error("{0}")]
    AdrPublishUnconfirmed(String),
    /// No decision in the organization has the id `actual adr` was given.
    #[error("{0}")]
    AdrNotFound(String),
    /// `actual adr` refused a change the decision's state doesn't allow, by
    /// the web app's own rules, and sent nothing.
    #[error("{0}")]
    AdrNotAllowed(String),
    /// An accept or reject named a change that isn't the one waiting for
    /// review any more: Actual AI answered 409 `version_changed`, or the read
    /// shows a newer change. `open` is the change waiting now, and `action`
    /// the verb to run again.
    #[error("This change was updated after you read it; review {open} and {action} again.")]
    AdrVersionChanged { open: String, action: &'static str },
    /// An update named the decision's policies in an order that isn't
    /// theirs any more: Actual AI answered 409 `order_changed` and saved
    /// nothing.
    #[error("This decision's policies were reordered after you read it, so nothing was saved. Run `actual adr show` on it, then update again.")]
    AdrOrderChanged,
    /// `actual adr create` needs a connected repository and couldn't tell
    /// which one from the working tree.
    #[error("{0}")]
    AdrRepoRequired(String),
    /// `actual repo add` or `actual repo link` couldn't tell which
    /// repository is meant. The message names the command that settles it.
    #[error("{0}")]
    RepoChoice(String),
    /// `actual adr create` stopped before Actual AI saved anything: the save
    /// couldn't reach it, or the read before the save failed. The message
    /// says which, without [`Self::ApiError`]'s prefix in front of its own.
    #[error("{0}")]
    AdrNotSaved(String),
    /// An `actual adr` command or flag the current pathway can't take:
    /// signed out the commands work on the files in `docs/adr/`, signed in
    /// on the decisions in Actual AI. The message says why and what works.
    #[error("{0}")]
    AdrPathway(String),

    /// A private key was supplied in SEC1 form (`BEGIN EC PRIVATE KEY`), which
    /// the assertion signer cannot load — it reads PKCS#1 and PKCS#8 only.
    ///
    /// The conversion command is the whole remedy, so it rides on the "Fix:"
    /// line the way [`Self::OrgMismatch`]'s remediation does, rather than in
    /// `Display`. A plain `ConfigError` would also point the user at
    /// `config.yaml`, which is the wrong place to look for a key passed by
    /// flag or environment.
    #[error("{message}")]
    Sec1KeyUnsupported { message: String, hint: String },

    /// `plan-check` (direct mode, not `--claude-hook`) found at least one
    /// `conflicting` verdict. Not a technical failure — the check ran fine —
    /// but a real finding, so direct-mode use as a linter/gate gets a nonzero
    /// exit the way any other lint failure would. `--claude-hook` never
    /// constructs this variant: its own contract encodes a deny as JSON on
    /// stdout with a clean exit 0, never as a process error. Carries the
    /// conflicting rule ids; the panel printed before it gives the reasons.
    #[error("plan does not conform to {0}")]
    PlanNotConforming(String),

    /// `impl-check` (direct mode, not `--claude-hook`) found at least one
    /// `conflicting` verdict against the diff it judged. Not a technical
    /// failure — the check ran fine — but a real finding, so direct-mode use
    /// as a linter/gate gets a nonzero exit the way any other lint failure
    /// would. `--claude-hook` never constructs this variant: its own contract
    /// encodes a deny as JSON on stdout with a clean exit 0, never as a
    /// process error. Carries the conflicting rule ids, as
    /// [`ActualError::PlanNotConforming`] does.
    #[error("implementation does not conform to {0}")]
    ImplNotConforming(String),

    /// A command that must be run by a human at a real terminal (currently
    /// only `check-override`, née `plan-check-override`) was invoked with no
    /// terminal attached.
    ///
    /// Deliberately its own variant rather than a plain [`Self::ConfigError`]:
    /// that variant's hint points the user at `config.yaml`, which is the
    /// wrong place to look for "you ran this from a script or an agent's
    /// shell tool instead of your own terminal" — the same reasoning
    /// documented on [`Self::Sec1KeyUnsupported`]. The message itself is the
    /// whole remedy, so no hint is needed.
    #[error("{0}")]
    NotInteractive(String),

    /// `actual self-update` won't replace this copy of `actual`: a package
    /// manager owns it, it runs under CI, or the user can't write where it
    /// lives. The hint is how to upgrade it instead.
    #[error("{message}")]
    SelfUpdateRefused { message: String, hint: String },

    /// The auth server says it doesn't offer the grant a command needs, such
    /// as `mint-token`'s jwt-bearer grant. The hint names the command to use
    /// instead.
    #[error("{message}")]
    NotAvailable { message: String, hint: String },

    /// `actual self-update` stopped before replacing the binary.
    #[error("{message}")]
    SelfUpdateFailed {
        message: String,
        hint: Option<String>,
    },

    /// The Homebrew, npm, bun or pnpm command `actual self-update` ran failed. Exits
    /// with that command's own status, 1 when a signal stopped it.
    #[error("{message}")]
    SelfUpdateToolFailed { message: String, code: i32 },

    /// `actual plugin update` couldn't update the plugin: no coding agent has
    /// it, or the agent's own command failed, whose status this exits with.
    #[error("{message}")]
    PluginUpdate {
        message: String,
        hint: Option<String>,
        code: i32,
    },

    /// `ACTUAL_TOKEN` is set but can't be used: it isn't an Actual access
    /// token, Actual AI turned it down, or the command would send it to a
    /// server other than Actual AI's. The message is the whole remedy, and it
    /// replaces `NotLoggedIn`'s `actual login` hint, which can't help here.
    #[error("{0}")]
    ActualTokenRefused(String),
}

impl ActualError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::UserCancelled => 4,
            Self::SelfUpdateToolFailed { code, .. } | Self::PluginUpdate { code, .. } => *code,
            Self::Reported(code) => *code,
            Self::ClaudeNotFound
            | Self::ClaudeNotAuthenticated
            | Self::CodexNotFound
            | Self::CodexNotAuthenticated
            | Self::CursorNotFound
            | Self::CursorNotAuthenticated
            | Self::SemgrepNotFound
            | Self::ApiKeyMissing { .. }
            | Self::CodexCliModelRequiresApiKey { .. }
            | Self::NotLoggedIn
            | Self::NoRunnerAvailable { .. }
            | Self::OrgMismatch { .. }
            | Self::BugReportChanged
            | Self::RepoNotFound(_)
            | Self::NotInteractive(_)
            | Self::SelfUpdateRefused { .. }
            | Self::NotAvailable { .. }
            | Self::AdrAccessDenied { .. }
            | Self::AdrRepoRequired(_)
            | Self::RepoChoice(_)
            | Self::AdrPathway(_)
            | Self::InvalidArgument(_)
            | Self::ActualTokenRefused(_) => 2,
            Self::CreditBalanceTooLow { .. } => 3,
            Self::ApiError(_)
            | Self::ApiResponseError { .. }
            | Self::BugReportNotSent(_)
            | Self::ServiceUnavailable
            | Self::AdrCreateUnconfirmed { .. }
            | Self::AdrPublishUnconfirmed(_)
            | Self::AdrNotFound(_)
            | Self::AdrNotAllowed(_)
            | Self::AdrVersionChanged { .. }
            | Self::AdrOrderChanged
            | Self::AdrNotSaved(_) => 3,
            Self::IoError(_) => 5,
            _ => 1,
        }
    }

    /// Returns a human-friendly fix suggestion for this error, if available.
    pub fn hint(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::ClaudeNotFound => {
                Some(Cow::Borrowed("npm install -g @anthropic-ai/claude-code"))
            }
            Self::CodexNotFound => Some(Cow::Borrowed("npm install -g @openai/codex")),
            Self::CursorNotFound => {
                Some(Cow::Borrowed("curl https://cursor.com/install -fsS | bash"))
            }
            Self::SemgrepNotFound => {
                Some(Cow::Borrowed("pip install semgrep\n  or: brew install semgrep"))
            }
            Self::ClaudeNotAuthenticated => Some(Cow::Borrowed("claude auth login")),
            Self::NotLoggedIn => Some(Cow::Borrowed("actual login")),
            Self::CodexNotAuthenticated => {
                Some(Cow::Borrowed("Set OPENAI_API_KEY or run: codex login"))
            }
            Self::CursorNotAuthenticated => {
                Some(Cow::Borrowed("Set CURSOR_API_KEY or run: cursor-agent login"))
            }
            Self::ApiKeyMissing { env_var } => Some(Cow::Owned(format!(
                "Set {env_var} environment variable or add it to your config file"
            ))),
            Self::CodexCliModelRequiresApiKey { .. } => {
                Some(Cow::Borrowed("Set OPENAI_API_KEY or switch to --runner openai-api"))
            }
            Self::NoRunnerAvailable { .. } => Some(Cow::Borrowed(
                "Install a runner (e.g. `npm install -g @anthropic-ai/claude-code`) or set an API key",
            )),
            Self::CreditBalanceTooLow { .. } => Some(Cow::Borrowed(
                "Add credits at your provider's billing page or check your account quota",
            )),
            Self::ConfigError(_) => {
                Some(Cow::Borrowed("Check ~/.actualai/actual/config.yaml"))
            }
            Self::InvalidArgument(_) => Some(Cow::Borrowed(
                "Check the command's arguments; `--help` lists them",
            )),
            Self::RunnerTimeout { .. } => Some(Cow::Borrowed(
                "Set `invocation_timeout_secs` in ~/.actualai/actual/config.yaml to increase the limit",
            )),
            Self::RunnerFailed { .. } => Some(Cow::Borrowed(
                "Check the error details above. For subprocess runners, re-run with --verbose for more output.",
            )),
            // The cross-org remediation is built dynamically (it names the
            // target org), so it is carried on the variant rather than matched
            // to a static string like `NotLoggedIn`.
            Self::OrgMismatch { hint, .. } => Some(Cow::Owned(hint.clone())),
            Self::BugReportChanged => Some(Cow::Borrowed(
                "Run actual report-bug without --send to show the report again, then send that id",
            )),
            Self::RepoNotFound(_) => Some(Cow::Borrowed(
                "Pass a connected repository name to --repo, or omit --repo to query the whole organization",
            )),
            // Carried on the variant rather than matched to a static string,
            // for the reason documented on it.
            Self::Sec1KeyUnsupported { hint, .. } => Some(Cow::Owned(hint.clone())),
            Self::SelfUpdateRefused { hint, .. } | Self::NotAvailable { hint, .. } => {
                Some(Cow::Owned(hint.clone()))
            }
            Self::SelfUpdateFailed { hint, .. } | Self::PluginUpdate { hint, .. } => {
                hint.clone().map(Cow::Owned)
            }
            Self::SelfUpdateToolFailed { .. } => Some(Cow::Borrowed(
                "Fix the problem it reported above, then run actual self-update again.",
            )),
            Self::AdrAccessDenied { hint, .. }
            | Self::AdrDuplicate { hint, .. }
            | Self::AdrCreateUnconfirmed { hint, .. } => Some(Cow::Owned(hint.clone())),
            Self::AdrRepoRequired(_) => Some(Cow::Borrowed(
                "Run `actual repo add` in the repository's checkout, or pass --repo owner/name",
            )),
            Self::AdrNotFound(_) => Some(Cow::Borrowed(
                "actual adr list  (it prints each decision's id)",
            )),
            _ => None,
        }
    }

    /// Returns `true` if this error indicates a model-not-supported or
    /// model-not-found condition.  Used by runner fallback logic to decide
    /// whether to retry with a different backend.
    pub fn is_model_error(&self) -> bool {
        match self {
            Self::RunnerFailed { message, .. } => {
                let lower = message.to_lowercase();
                lower.contains("model is not supported")
                    || lower.contains("model is not available")
                    || lower.contains("model not found")
                    || lower.contains("does not exist")
                    || lower.contains("invalid model")
                    || lower.contains("model_not_found")
            }
            _ => false,
        }
    }

    /// Returns `true` if the runner's provider refused the call for too many
    /// requests. Reads the message only: a subprocess runner's stderr can
    /// echo the prompt, whose diff or rules may name a `RateLimiter` or a 429.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::RunnerFailed { message, .. } if names_rate_limit(message))
    }

    /// This error's text without a runner's output: for `RunnerFailed`, its
    /// message alone. A subprocess runner's stderr can echo the whole prompt,
    /// the diff and the rules (`codex exec` does), so a check's reason, which
    /// reaches `--json`'s `detail`, a pull request comment and the default
    /// log, leaves it out.
    pub fn without_output(&self) -> String {
        match self {
            Self::RunnerFailed { message, .. } => format!("Runner failed: {message}"),
            other => other.to_string(),
        }
    }
}

/// Whether a runner's failure message says the provider rate-limited the
/// call: "Too Many Requests" (HTTP 429, as `codex exec` prints it), "rate
/// limit(ed)" (as the API runners word it after their retries) or "hit your
/// limit" (Claude Code at its plan's cap). A bare "429" isn't enough, since a
/// path or an id can hold it.
pub(crate) fn names_rate_limit(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "too many requests",
        "rate limit",
        "rate-limit",
        "ratelimit",
        "hit your limit",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// [`ActualError::AdrInvalid`]'s message: one reason inline, several as a
/// list.
fn adr_invalid_message(reasons: &[String]) -> String {
    match reasons {
        [one] => format!("The decision can't be saved: {one}"),
        _ => reasons.iter().fold(
            "The decision can't be saved:".to_string(),
            |text, reason| format!("{text}\n  - {reason}"),
        ),
    }
}

/// The most characters of one server-supplied field the CLI prints.
const SERVER_TEXT_MAX_CHARS: usize = 1_000;

/// Make one field of text a server supplied safe to print, in an error message
/// or elsewhere: control characters are dropped, a tab or line break becomes a
/// space so the field stays on one line, and anything past
/// [`SERVER_TEXT_MAX_CHARS`] is cut to "…".
pub(crate) fn sanitize_server_text(text: &str) -> String {
    let mut chars = text.chars().filter_map(|c| match c {
        '\t' | '\n' | '\r' => Some(' '),
        c if c.is_control() => None,
        c => Some(c),
    });
    let mut clean: String = chars.by_ref().take(SERVER_TEXT_MAX_CHARS).collect();
    if chars.next().is_some() {
        clean.push('…');
    }
    clean
}

/// Make multi-line text a server supplied safe to print, such as the advisor's
/// markdown answer or an API's error body: every control character except `\n`
/// and `\t` is dropped, carriage returns included, and nothing is cut.
pub(crate) fn sanitize_server_lines(text: &str) -> String {
    text.chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn test_sanitize_server_text_drops_control_characters() {
        // Without its ESC, the rest of a sequence is plain text.
        assert_eq!(
            sanitize_server_text("\x1b[31mred\x1b[0m, bell\x07, del\x7f, csi\u{9b}2J"),
            "[31mred[0m, bell, del, csi2J"
        );
        assert_eq!(
            sanitize_server_text("one\ttwo\nthree\rfour"),
            "one two three four"
        );
    }

    #[test]
    fn test_sanitize_server_text_cuts_a_long_field() {
        let at_cap = "é".repeat(SERVER_TEXT_MAX_CHARS);
        assert_eq!(sanitize_server_text(&at_cap), at_cap);
        let over = format!("{at_cap}x");
        assert_eq!(sanitize_server_text(&over), format!("{at_cap}…"));
    }

    #[test]
    fn test_sanitize_server_lines_keeps_lines_and_tabs_only() {
        assert_eq!(
            sanitize_server_lines("\x1b[31mred\x1b[0m\tbell\x07\r\ndel\x7f csi\u{9b}2J\n"),
            "[31mred[0m\tbell\ndel csi2J\n"
        );
        let long = "é".repeat(SERVER_TEXT_MAX_CHARS + 1);
        assert_eq!(sanitize_server_lines(&long), long);
    }

    #[test]
    fn test_exit_codes() {
        assert_eq!(ActualError::ClaudeNotFound.exit_code(), 2);
        assert_eq!(ActualError::ClaudeNotAuthenticated.exit_code(), 2);
        assert_eq!(ActualError::CodexNotAuthenticated.exit_code(), 2);
        assert_eq!(ActualError::CodexNotFound.exit_code(), 2);
        assert_eq!(ActualError::CursorNotFound.exit_code(), 2);
        assert_eq!(ActualError::CursorNotAuthenticated.exit_code(), 2);
        assert_eq!(ActualError::SemgrepNotFound.exit_code(), 2);
        assert_eq!(
            ActualError::RunnerFailed {
                message: "fail".to_string(),
                stderr: "err".to_string(),
            }
            .exit_code(),
            1
        );
        assert_eq!(
            ActualError::RunnerOutputParse(serde_json::from_str::<()>("invalid").unwrap_err())
                .exit_code(),
            1
        );
        assert_eq!(ActualError::ApiError("timeout".to_string()).exit_code(), 3);
        assert_eq!(
            ActualError::ApiResponseError {
                code: "401".to_string(),
                message: "unauthorized".to_string(),
            }
            .exit_code(),
            3
        );
        assert_eq!(
            ActualError::IoError(std::io::Error::other("test")).exit_code(),
            5
        );
        assert_eq!(
            ActualError::ConfigError("bad key".to_string()).exit_code(),
            1
        );
        assert_eq!(ActualError::RunnerTimeout { seconds: 30 }.exit_code(), 1);
        assert_eq!(ActualError::AnalysisEmpty.exit_code(), 1);
        assert_eq!(ActualError::UserCancelled.exit_code(), 4);
        assert_eq!(
            ActualError::NotInteractive("no tty".to_string()).exit_code(),
            2
        );
        assert_eq!(
            ActualError::TailoringValidationError("test".to_string()).exit_code(),
            1
        );
        assert_eq!(
            ActualError::RuleRankInvalid("test".to_string()).exit_code(),
            1
        );
        assert_eq!(
            ActualError::RuleCheckInvalid("test".to_string()).exit_code(),
            1
        );
        assert_eq!(
            ActualError::InternalError("test".to_string()).exit_code(),
            1
        );
        assert_eq!(
            ActualError::TerminalIOError("test".to_string()).exit_code(),
            1
        );
        assert_eq!(
            ActualError::ApiKeyMissing {
                env_var: "ANTHROPIC_API_KEY".to_string()
            }
            .exit_code(),
            2
        );
        assert_eq!(
            ActualError::CreditBalanceTooLow {
                message: "Credit balance is too low".to_string()
            }
            .exit_code(),
            3
        );
        assert_eq!(
            ActualError::CodexCliModelRequiresApiKey {
                model: "gpt-5.2-codex".to_string()
            }
            .exit_code(),
            2
        );
        assert_eq!(
            ActualError::NoRunnerAvailable {
                model: "sonnet".to_string(),
                tried: "  - claude-cli: binary not found".to_string(),
            }
            .exit_code(),
            2
        );
        assert_eq!(ActualError::ServiceUnavailable.exit_code(), 3);
    }

    #[test]
    fn test_not_conforming_names_the_rules() {
        let plan = ActualError::PlanNotConforming("R-A-001, R-B-002".to_string());
        assert_eq!(
            plan.to_string(),
            "plan does not conform to R-A-001, R-B-002"
        );
        assert_eq!(plan.exit_code(), 1);

        let diff = ActualError::ImplNotConforming("R-A-001".to_string());
        assert_eq!(
            diff.to_string(),
            "implementation does not conform to R-A-001"
        );
        assert_eq!(diff.exit_code(), 1);
    }

    #[test]
    fn test_display_messages() {
        let msg = ActualError::ClaudeNotFound.to_string();
        assert!(
            msg.contains("not installed"),
            "expected 'not installed' in: {msg}"
        );

        let msg = ActualError::CodexNotFound.to_string();
        assert!(msg.contains("not found"), "expected 'not found' in: {msg}");
        assert!(
            msg.contains("@openai/codex"),
            "expected '@openai/codex' in: {msg}"
        );

        let msg = ActualError::CursorNotFound.to_string();
        assert!(msg.contains("not found"), "expected 'not found' in: {msg}");
        assert!(
            msg.contains("cursor.com"),
            "expected 'cursor.com' in: {msg}"
        );

        let msg = ActualError::SemgrepNotFound.to_string();
        assert!(msg.contains("not found"), "expected 'not found' in: {msg}");
        assert!(
            msg.contains("pip install semgrep"),
            "expected install hint in: {msg}"
        );

        let msg = ActualError::ClaudeNotAuthenticated.to_string();
        assert!(
            msg.contains("not authenticated"),
            "expected 'not authenticated' in: {msg}"
        );

        let msg = ActualError::CodexNotAuthenticated.to_string();
        assert!(
            msg.contains("not authenticated"),
            "expected 'not authenticated' in: {msg}"
        );
        assert!(
            msg.contains("OPENAI_API_KEY"),
            "expected 'OPENAI_API_KEY' in: {msg}"
        );

        let msg = ActualError::CursorNotAuthenticated.to_string();
        assert!(
            msg.contains("not authenticated"),
            "expected 'not authenticated' in: {msg}"
        );
        assert!(
            msg.contains("CURSOR_API_KEY"),
            "expected 'CURSOR_API_KEY' in: {msg}"
        );

        let msg = ActualError::RunnerFailed {
            message: "oops".to_string(),
            stderr: "some error output".to_string(),
        }
        .to_string();
        assert!(msg.contains("oops"), "expected 'oops' in: {msg}");
        assert!(
            msg.contains("some error output"),
            "expected stderr content in: {msg}"
        );

        let msg = ActualError::ApiError("timeout".to_string()).to_string();
        assert!(msg.contains("timeout"), "expected 'timeout' in: {msg}");

        let msg = ActualError::ApiResponseError {
            code: "401".to_string(),
            message: "unauthorized".to_string(),
        }
        .to_string();
        assert!(msg.contains("401"), "expected '401' in: {msg}");
        assert!(
            msg.contains("unauthorized"),
            "expected 'unauthorized' in: {msg}"
        );

        let msg = ActualError::ConfigError("bad key".to_string()).to_string();
        assert!(msg.contains("bad key"), "expected 'bad key' in: {msg}");

        let msg = ActualError::RunnerTimeout { seconds: 30 }.to_string();
        assert!(msg.contains("30"), "expected '30' in: {msg}");
        assert!(msg.contains("timed out"), "expected 'timed out' in: {msg}");

        let msg = ActualError::AnalysisEmpty.to_string();
        assert!(
            msg.contains("no projects"),
            "expected 'no projects' in: {msg}"
        );

        let msg = ActualError::UserCancelled.to_string();
        assert!(msg.contains("cancelled"), "expected 'cancelled' in: {msg}");

        // A rank failure names the rank, so a log line cannot be mistaken for a
        // tailoring failure.
        let rank = ActualError::RuleRankInvalid("no `verdicts` array".to_string()).to_string();
        assert!(rank.contains("Rule rank"), "{rank}");
        assert!(!rank.contains("Tailoring"), "{rank}");

        // Same guarantee for the conformance judge: its failures must not be
        // mistaken for a rank failure or a tailoring failure.
        let check = ActualError::RuleCheckInvalid("no `verdicts` array".to_string()).to_string();
        assert!(check.contains("Plan-check conformance judge"), "{check}");
        assert!(!check.contains("Tailoring"), "{check}");
        assert!(!check.contains("Rule rank"), "{check}");

        let msg = ActualError::TailoringValidationError("empty content".to_string()).to_string();
        assert!(
            msg.contains("Tailoring output validation failed"),
            "expected 'Tailoring output validation failed' in: {msg}"
        );
        assert!(
            msg.contains("empty content"),
            "expected 'empty content' in: {msg}"
        );

        let msg = ActualError::IoError(std::io::Error::other("disk full")).to_string();
        assert!(msg.contains("I/O error"), "expected 'I/O error' in: {msg}");
        assert!(msg.contains("disk full"), "expected 'disk full' in: {msg}");

        let msg = ActualError::InternalError("runtime failed".to_string()).to_string();
        assert!(
            msg.contains("Internal error"),
            "expected 'Internal error' in: {msg}"
        );
        assert!(
            msg.contains("runtime failed"),
            "expected 'runtime failed' in: {msg}"
        );

        let msg = ActualError::TerminalIOError("broken pipe".to_string()).to_string();
        assert!(
            msg.contains("Terminal I/O error"),
            "expected 'Terminal I/O error' in: {msg}"
        );
        assert!(
            msg.contains("broken pipe"),
            "expected 'broken pipe' in: {msg}"
        );

        let msg = ActualError::ApiKeyMissing {
            env_var: "OPENAI_API_KEY".to_string(),
        }
        .to_string();
        assert!(
            msg.contains("API key not set"),
            "expected 'API key not set' in: {msg}"
        );
        assert!(
            msg.contains("OPENAI_API_KEY"),
            "expected env var name in: {msg}"
        );

        let msg = ActualError::CreditBalanceTooLow {
            message: "Credit balance is too low".to_string(),
        }
        .to_string();
        assert!(
            msg.contains("Insufficient credits"),
            "expected 'Insufficient credits' in: {msg}"
        );
        assert!(
            msg.contains("Credit balance is too low"),
            "expected detail message in: {msg}"
        );

        let msg = ActualError::CodexCliModelRequiresApiKey {
            model: "gpt-5.2-codex".to_string(),
        }
        .to_string();
        assert!(
            msg.contains("gpt-5.2-codex"),
            "expected model name in: {msg}"
        );
        assert!(
            msg.contains("OPENAI_API_KEY"),
            "expected 'OPENAI_API_KEY' in: {msg}"
        );
        assert!(
            msg.contains("openai-api"),
            "expected '--runner openai-api' suggestion in: {msg}"
        );
        assert!(
            msg.contains("ChatGPT"),
            "expected 'ChatGPT' explanation in: {msg}"
        );

        let msg = ActualError::NoRunnerAvailable {
            model: "sonnet".to_string(),
            tried: "  - claude-cli: binary not found\n  - anthropic-api: ANTHROPIC_API_KEY not set"
                .to_string(),
        }
        .to_string();
        assert!(
            msg.contains("No runner available"),
            "expected 'No runner available' in: {msg}"
        );
        assert!(msg.contains("sonnet"), "expected model name in: {msg}");
        assert!(msg.contains("claude-cli"), "expected tried list in: {msg}");
    }

    #[test]
    fn test_hint_claude_not_found() {
        assert_eq!(
            ActualError::ClaudeNotFound.hint(),
            Some(Cow::Borrowed("npm install -g @anthropic-ai/claude-code"))
        );
    }

    #[test]
    fn test_hint_codex_not_found() {
        assert_eq!(
            ActualError::CodexNotFound.hint(),
            Some(Cow::Borrowed("npm install -g @openai/codex"))
        );
    }

    #[test]
    fn test_hint_cursor_not_found() {
        assert_eq!(
            ActualError::CursorNotFound.hint(),
            Some(Cow::Borrowed("curl https://cursor.com/install -fsS | bash"))
        );
    }

    #[test]
    fn test_hint_semgrep_not_found() {
        let hint = ActualError::SemgrepNotFound
            .hint()
            .expect("expected Some hint for SemgrepNotFound");
        assert!(
            hint.contains("pip install semgrep"),
            "expected pip install hint in: {hint:?}"
        );
        assert!(
            hint.contains("brew install semgrep"),
            "expected brew install hint in: {hint:?}"
        );
    }

    #[test]
    fn test_hint_claude_not_authenticated() {
        assert_eq!(
            ActualError::ClaudeNotAuthenticated.hint(),
            Some(Cow::Borrowed("claude auth login"))
        );
    }

    #[test]
    fn test_hint_codex_not_authenticated() {
        assert_eq!(
            ActualError::CodexNotAuthenticated.hint(),
            Some(Cow::Borrowed("Set OPENAI_API_KEY or run: codex login"))
        );
    }

    #[test]
    fn test_hint_cursor_not_authenticated() {
        assert_eq!(
            ActualError::CursorNotAuthenticated.hint(),
            Some(Cow::Borrowed(
                "Set CURSOR_API_KEY or run: cursor-agent login"
            ))
        );
    }

    #[test]
    fn test_invalid_argument_is_its_own_error_and_exits_2() {
        let error = ActualError::InvalidArgument("x isn't a file".to_string());
        assert_eq!(error.to_string(), "Argument error: x isn't a file");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(
            error.hint().as_deref(),
            Some("Check the command's arguments; `--help` lists them")
        );
        assert!(!error.is_model_error());
    }

    #[test]
    fn test_hint_config_error() {
        assert_eq!(
            ActualError::ConfigError("test".to_string()).hint(),
            Some(Cow::Borrowed("Check ~/.actualai/actual/config.yaml"))
        );
    }

    #[test]
    fn test_hint_claude_timeout() {
        assert_eq!(
            ActualError::RunnerTimeout { seconds: 30 }.hint(),
            Some(Cow::Borrowed(
                "Set `invocation_timeout_secs` in ~/.actualai/actual/config.yaml to increase the limit",
            ))
        );
    }

    #[test]
    fn test_hint_none_for_user_cancelled() {
        assert_eq!(ActualError::UserCancelled.hint(), None);
    }

    #[test]
    fn test_hint_none_for_api_error() {
        assert_eq!(ActualError::ApiError("test".to_string()).hint(), None);
    }

    #[test]
    fn test_hint_none_for_internal_error() {
        assert_eq!(ActualError::InternalError("test".to_string()).hint(), None);
    }

    #[test]
    fn test_hint_none_for_terminal_io_error() {
        assert_eq!(
            ActualError::TerminalIOError("test".to_string()).hint(),
            None
        );
    }

    #[test]
    fn test_hint_api_key_missing() {
        let err = ActualError::ApiKeyMissing {
            env_var: "ANTHROPIC_API_KEY".to_string(),
        };
        let hint = err.hint();
        assert!(hint.is_some(), "expected Some hint for ApiKeyMissing");
        let hint_str = hint.unwrap();
        assert!(
            hint_str.contains("ANTHROPIC_API_KEY"),
            "expected env var name in hint: {hint_str:?}"
        );
        assert!(
            hint_str.contains("environment variable"),
            "expected 'environment variable' in hint: {hint_str:?}"
        );
    }

    #[test]
    fn test_hint_api_key_missing_includes_env_var_name() {
        let err = ActualError::ApiKeyMissing {
            env_var: "OPENAI_API_KEY".to_string(),
        };
        let hint = err.hint().expect("expected Some hint for ApiKeyMissing");
        assert!(
            hint.contains("OPENAI_API_KEY"),
            "expected 'OPENAI_API_KEY' in hint: {hint:?}"
        );
    }

    #[test]
    fn test_hint_codex_cli_model_requires_api_key() {
        let err = ActualError::CodexCliModelRequiresApiKey {
            model: "gpt-5.2-codex".to_string(),
        };
        let hint = err
            .hint()
            .expect("expected Some hint for CodexCliModelRequiresApiKey");
        assert!(
            hint.contains("OPENAI_API_KEY"),
            "expected 'OPENAI_API_KEY' in hint: {hint:?}"
        );
    }

    #[test]
    fn test_hint_no_runner_available() {
        let err = ActualError::NoRunnerAvailable {
            model: "sonnet".to_string(),
            tried: "  - claude-cli: binary not found".to_string(),
        };
        let hint = err
            .hint()
            .expect("expected Some hint for NoRunnerAvailable");
        assert!(
            hint.contains("Install a runner"),
            "expected install hint in: {hint:?}"
        );
    }

    #[test]
    fn test_hint_credit_balance_too_low() {
        let err = ActualError::CreditBalanceTooLow {
            message: "Credit balance is too low".to_string(),
        };
        let hint = err
            .hint()
            .expect("expected Some hint for CreditBalanceTooLow");
        assert!(
            hint.contains("billing"),
            "expected 'billing' in hint: {hint:?}"
        );
    }

    #[test]
    fn test_hint_runner_failed() {
        let err = ActualError::RunnerFailed {
            message: "exit code 1".to_string(),
            stderr: String::new(),
        };
        let hint = err.hint().expect("expected Some hint for RunnerFailed");
        assert!(
            hint.contains("error details"),
            "expected 'error details' in hint: {hint:?}"
        );
        assert!(
            hint.contains("--verbose"),
            "expected '--verbose' in hint: {hint:?}"
        );
    }

    #[test]
    fn test_is_model_error_supported_pattern() {
        let err = ActualError::RunnerFailed {
            message: "Codex CLI failed: The 'gpt-5.2' model is not supported".to_string(),
            stderr: String::new(),
        };
        assert!(err.is_model_error());
    }

    #[test]
    fn test_is_model_error_not_found_pattern() {
        let err = ActualError::RunnerFailed {
            message: "model not found: gpt-5-mini".to_string(),
            stderr: String::new(),
        };
        assert!(err.is_model_error());
    }

    #[test]
    fn test_is_model_error_does_not_exist_pattern() {
        let err = ActualError::RunnerFailed {
            message: "The model 'gpt-99' does not exist".to_string(),
            stderr: String::new(),
        };
        assert!(err.is_model_error());
    }

    #[test]
    fn test_is_model_error_case_insensitive() {
        let err = ActualError::RunnerFailed {
            message: "MODEL IS NOT SUPPORTED".to_string(),
            stderr: String::new(),
        };
        assert!(err.is_model_error());
    }

    #[test]
    fn test_is_model_error_false_for_other_runner_failed() {
        let err = ActualError::RunnerFailed {
            message: "Codex CLI exited with code 1".to_string(),
            stderr: "connection refused".to_string(),
        };
        assert!(!err.is_model_error());
    }

    #[test]
    fn test_is_model_error_false_for_non_runner_errors() {
        assert!(!ActualError::UserCancelled.is_model_error());
        assert!(!ActualError::RunnerTimeout { seconds: 30 }.is_model_error());
        assert!(!ActualError::ConfigError("bad".to_string()).is_model_error());
    }

    #[test]
    fn test_runner_failed_stderr_displayed() {
        let err = ActualError::RunnerFailed {
            message: "exit code 1".to_string(),
            stderr: "error: could not compile `foo`".to_string(),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Runner failed: exit code 1"),
            "expected message in display: {msg}"
        );
        assert!(
            msg.contains("stderr:"),
            "expected 'stderr:' label in display: {msg}"
        );
        assert!(
            msg.contains("could not compile `foo`"),
            "expected stderr content in display: {msg}"
        );
    }

    #[test]
    fn test_runner_failed_empty_stderr_displayed() {
        let err = ActualError::RunnerFailed {
            message: "exit code 1".to_string(),
            stderr: String::new(),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Runner failed: exit code 1"),
            "expected message in display: {msg}"
        );
        assert!(
            msg.contains("stderr:"),
            "expected 'stderr:' label even when empty: {msg}"
        );
    }

    #[test]
    fn test_service_unavailable_display() {
        let msg = ActualError::ServiceUnavailable.to_string();
        assert!(
            msg.contains("being updated"),
            "expected 'being updated' in: {msg}"
        );
        assert!(
            msg.contains("available shortly"),
            "expected 'available shortly' in: {msg}"
        );
    }

    #[test]
    fn test_service_unavailable_hint_is_none() {
        assert_eq!(ActualError::ServiceUnavailable.hint(), None);
    }

    /// The gap this guards: a plain `ConfigError` here would carry a
    /// "Check ~/.actualai/actual/config.yaml" hint, which is actively wrong
    /// advice for "you invoked this without a terminal attached" — the same
    /// reasoning `Sec1KeyUnsupported`'s own doc comment gives for not reusing
    /// `ConfigError`.
    #[test]
    fn test_not_interactive_hint_is_none_and_message_is_displayed() {
        let err = ActualError::NotInteractive("must run interactively".to_string());
        assert_eq!(err.hint(), None);
        assert_eq!(err.to_string(), "must run interactively");
    }

    #[test]
    fn test_service_unavailable_is_not_model_error() {
        assert!(!ActualError::ServiceUnavailable.is_model_error());
    }

    #[test]
    fn test_not_logged_in_exit_code_hint_and_display() {
        assert_eq!(ActualError::NotLoggedIn.exit_code(), 2);
        // A status a command already printed exits with its own code.
        assert_eq!(ActualError::Reported(2).exit_code(), 2);
        assert_eq!(ActualError::Reported(2).to_string(), "exit status 2");
        assert_eq!(
            ActualError::NotLoggedIn.hint(),
            Some(Cow::Borrowed("actual login"))
        );
        assert_eq!(
            ActualError::NotLoggedIn.to_string(),
            "Not signed in to Actual AI"
        );
    }

    #[test]
    fn test_org_mismatch_exit_code_display_and_hint() {
        let err = ActualError::OrgMismatch {
            message: "Advisor request denied (HTTP 403): scoped to org A, requested org B."
                .to_string(),
            hint: "actual login --org B".to_string(),
        };
        // A 403 cross-org denial is an auth-class failure (re-login fixes it).
        assert_eq!(err.exit_code(), 2);
        let msg = err.to_string();
        assert!(msg.contains("403"), "expected '403' in: {msg}");
        assert!(msg.contains("denied"), "expected 'denied' in: {msg}");
        // Remediation now rides on the Fix/hint line (like NotLoggedIn), not
        // baked into Display.
        assert!(
            !msg.contains("actual login"),
            "remediation should not be in Display: {msg}"
        );
        let hint = err.hint().expect("expected a Fix hint for OrgMismatch");
        assert!(
            hint.contains("actual login --org B"),
            "expected remediation in hint: {hint}"
        );
    }

    #[test]
    fn test_repo_not_found_exit_code_display_and_hint() {
        let err = ActualError::RepoNotFound(
            "No connected repository matches 'foo'. Connected repositories:\n  • acme/bar"
                .to_string(),
        );
        // A bad --repo value is a re-invoke-and-fix class failure, like NotLoggedIn.
        assert_eq!(err.exit_code(), 2);
        // The message passes through Display verbatim (it carries the repo list).
        let msg = err.to_string();
        assert!(msg.contains("No connected repository"), "got: {msg}");
        assert!(msg.contains("acme/bar"), "expected repo list in: {msg}");
        // Remediation rides on the Fix/hint line, not Display.
        let hint = err.hint().expect("expected a Fix hint for RepoNotFound");
        assert!(
            hint.contains("--repo"),
            "expected --repo guidance in hint: {hint}"
        );
        assert!(
            !msg.contains("Pass a connected"),
            "remediation should not be in Display: {msg}"
        );
    }

    #[test]
    fn test_sec1_key_unsupported_exit_code_display_and_hint() {
        let err = ActualError::Sec1KeyUnsupported {
            message: "SEC1 EC private key ('BEGIN EC PRIVATE KEY'); PKCS#8 is required".to_string(),
            hint: "openssl pkcs8 -topk8 -nocrypt -in <key.pem> -out <key.pk8.pem>".to_string(),
        };
        // A malformed key is a generic failure, not a re-auth or setup class:
        // exit 1, the same code a ConfigError carried before this variant.
        assert_eq!(err.exit_code(), 1);
        let msg = err.to_string();
        assert!(msg.contains("SEC1"), "got: {msg}");
        assert!(msg.contains("PKCS#8"), "got: {msg}");
        // The conversion command rides on the Fix/hint line, not Display.
        let hint = err
            .hint()
            .expect("expected a Fix hint for Sec1KeyUnsupported");
        assert!(hint.contains("openssl pkcs8 -topk8"), "got: {hint}");
        assert!(
            !msg.contains("openssl"),
            "the command belongs on the hint, not in Display: {msg}"
        );
    }

    #[test]
    fn test_self_update_errors_exit_codes_display_and_hints() {
        let refused = ActualError::SelfUpdateRefused {
            message: "installed with Homebrew".to_string(),
            hint: "brew upgrade actual-software/actual/actual".to_string(),
        };
        assert_eq!(refused.exit_code(), 2);
        assert_eq!(refused.to_string(), "installed with Homebrew");
        assert_eq!(
            refused.hint().as_deref(),
            Some("brew upgrade actual-software/actual/actual")
        );

        let failed = ActualError::SelfUpdateFailed {
            message: "not signed yet".to_string(),
            hint: Some("Try again later".to_string()),
        };
        assert_eq!(failed.exit_code(), 1);
        assert_eq!(failed.to_string(), "not signed yet");
        assert_eq!(failed.hint().as_deref(), Some("Try again later"));
        let bare = ActualError::SelfUpdateFailed {
            message: "bad signature".to_string(),
            hint: None,
        };
        assert_eq!(bare.hint(), None);
    }

    #[test]
    fn test_adr_invalid_lists_each_reason() {
        let one = ActualError::AdrInvalid {
            reasons: vec!["Add a title.".to_string()],
        };
        assert_eq!(one.to_string(), "The decision can't be saved: Add a title.");
        assert_eq!(one.exit_code(), 1);
        assert_eq!(one.hint(), None);

        let two = ActualError::AdrInvalid {
            reasons: vec![
                "Add a title.".to_string(),
                "Add at least one policy.".to_string(),
            ],
        };
        assert_eq!(
            two.to_string(),
            "The decision can't be saved:\n  - Add a title.\n  - Add at least one policy."
        );
    }

    #[test]
    fn test_adr_check_failed_is_a_lint_failure() {
        let err = ActualError::AdrCheckFailed("1 of 2 decision files failed the check".to_string());
        assert_eq!(err.exit_code(), 1);
        assert_eq!(err.to_string(), "1 of 2 decision files failed the check");
        assert_eq!(err.hint(), None);
    }

    #[test]
    fn test_adr_errors_carry_their_fix_line() {
        let denied = ActualError::AdrAccessDenied {
            message: "denied".to_string(),
            hint: "actual login".to_string(),
        };
        assert_eq!(denied.exit_code(), 2);
        assert_eq!(denied.to_string(), "denied");
        assert_eq!(denied.hint().as_deref(), Some("actual login"));

        let duplicate = ActualError::AdrDuplicate {
            message: "looks like d1".to_string(),
            hint: "--allow-duplicate".to_string(),
        };
        assert_eq!(duplicate.exit_code(), 1);
        assert_eq!(duplicate.hint().as_deref(), Some("--allow-duplicate"));

        let unconfirmed = ActualError::AdrCreateUnconfirmed {
            message: "may have landed".to_string(),
            hint: "actual adr list".to_string(),
        };
        assert_eq!(unconfirmed.exit_code(), 3);
        assert_eq!(unconfirmed.to_string(), "may have landed");
        assert_eq!(unconfirmed.hint().as_deref(), Some("actual adr list"));

        let unpublished = ActualError::AdrPublishUnconfirmed("g1 isn't active.".to_string());
        assert_eq!(unpublished.exit_code(), 3);
        assert_eq!(unpublished.to_string(), "g1 isn't active.");
        assert_eq!(unpublished.hint(), None);

        let repo = ActualError::AdrRepoRequired("no repository".to_string());
        assert_eq!(repo.exit_code(), 2);
        assert!(repo.hint().unwrap().contains("--repo"));

        // Its message names the fix, so no other hint competes with it.
        let choice = ActualError::RepoChoice("Run `actual repo link <owner/name>`.".to_string());
        assert_eq!(choice.exit_code(), 2);
        assert_eq!(choice.hint(), None);

        let pathway =
            ActualError::AdrPathway("Signed out, `accept` has nothing to act on.".to_string());
        assert_eq!(pathway.exit_code(), 2);
        assert_eq!(
            pathway.to_string(),
            "Signed out, `accept` has nothing to act on."
        );
        assert!(pathway.hint().is_none());

        let missing = ActualError::AdrNotFound("No decision has the id d1.".to_string());
        assert_eq!(missing.exit_code(), 3);
        assert_eq!(missing.to_string(), "No decision has the id d1.");
        assert!(missing.hint().unwrap().starts_with("actual adr list"));

        let refused = ActualError::AdrNotAllowed("Only a draft can be published.".to_string());
        assert_eq!(refused.exit_code(), 3);
        assert_eq!(refused.to_string(), "Only a draft can be published.");
        assert_eq!(refused.hint(), None);

        let unsent = ActualError::AdrNotSaved("Could not reach Actual AI.".to_string());
        assert_eq!(unsent.exit_code(), 3);
        assert_eq!(unsent.to_string(), "Could not reach Actual AI.");
        assert_eq!(unsent.hint(), None);
    }
}
