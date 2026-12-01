/// Options for a Claude Code subprocess invocation.
///
/// Encapsulates the CLI flags passed to `claude --print`. Use the
/// factory method [`InvocationOptions::for_tailoring`] to create a
/// pre-configured instance for the tailoring invocation profile.
#[derive(Debug, Clone)]
pub struct InvocationOptions {
    /// Model name (e.g., "sonnet", "opus").
    pub model: String,
    /// Maximum number of agentic turns.
    pub max_turns: u32,
    /// Comma-separated tool names for --tools.
    pub tools: String,
    /// Permission patterns for --allowedTools (one entry per pattern).
    pub allowed_tools: Vec<String>,
    /// Optional JSON schema for --json-schema.
    pub json_schema: Option<String>,
    /// Optional spending cap for --max-budget-usd.
    pub max_budget_usd: Option<f64>,
    /// Whether to pass `--dangerously-skip-permissions`.
    ///
    /// This is the flag that *actually* bypasses all permission checks (not to
    /// be confused with `--allow-dangerously-skip-permissions`, which only makes
    /// the bypass available as an opt-in without triggering it).
    ///
    /// Set to `true` for profiles that do not need Bash or network access
    /// (e.g., tailoring uses Read/Write/Edit/Glob/Grep). Profiles that include
    /// Bash or WebFetch must leave this `false` so the user is prompted.
    pub skip_permissions: bool,
    /// Reasoning-effort override for `--effort` (e.g. `"low"`, `"high"`).
    ///
    /// `None` omits the flag, leaving the CLI's own default in effect. A
    /// tool-free structured-output call (selection, or the plan
    /// conformance judge) has no need for the CLI's default extended-thinking
    /// depth — it is answering a bounded classification question the prompt
    /// already spells out, not exploring a codebase — and that default depth
    /// can push a large batch past a caller's own timeout budget (this is
    /// exactly what happened to `rules::check`'s `CHECK_BUDGET`: a 60-rule
    /// batch spent over 90 seconds in extended thinking alone before
    /// producing an answer, measured directly against a real judge call).
    pub effort: Option<String>,
    /// Turn extended thinking off, via `alwaysThinkingEnabled: false` in the
    /// `--settings` JSON.
    ///
    /// `--effort` does not do this: Haiku 4.5 still wrote about 5,000 thinking
    /// tokens on a stage-2 rank under `--effort low`, and took 36 seconds over
    /// an answer that needs about 120 tokens. With thinking off the same call
    /// took 2.5 seconds.
    pub disable_thinking: bool,
}

/// Default model for the Claude CLI runner.
///
/// This is a short alias recognised by the Claude CLI (`claude --model sonnet`).
/// It is **not** a valid model identifier for the Anthropic or OpenAI HTTP API runners,
/// which require full model names (e.g. `"claude-sonnet-4-6"` or `"gpt-5.2"`).
/// See `sync_wiring.rs` for the API runner defaults.
const DEFAULT_MODEL: &str = "sonnet";

/// Inline settings layered onto every subprocess via `--settings`, turning
/// off all hooks from the user's, project's, and plugins' own settings. See
/// [`InvocationOptions::to_args`] for why.
const DISABLE_HOOKS_SETTINGS: &str = r#"{"disableAllHooks":true}"#;

/// [`DISABLE_HOOKS_SETTINGS`], with extended thinking turned off as well. See
/// [`InvocationOptions::disable_thinking`].
const DISABLE_HOOKS_AND_THINKING_SETTINGS: &str =
    r#"{"disableAllHooks":true,"alwaysThinkingEnabled":false}"#;

impl InvocationOptions {
    /// Create options for ADR tailoring.
    ///
    /// Tailoring has read and file-write access (no Bash or network), 10 max turns.
    pub fn for_tailoring(model_override: Option<&str>) -> Self {
        Self {
            model: model_override.unwrap_or(DEFAULT_MODEL).to_string(),
            max_turns: 10,
            tools: "Read,Glob,Grep,Write,Edit".to_string(),
            allowed_tools: vec![
                "Read".to_string(),
                "Glob(*)".to_string(),
                "Grep(*)".to_string(),
                "Write".to_string(),
                "Edit".to_string(),
            ],
            json_schema: None,
            max_budget_usd: None,
            skip_permissions: true,
            effort: None,
            disable_thinking: false,
        }
    }

    /// Create options for stage-2 rule selection.
    ///
    /// The ranker is handed its candidates in the prompt and asked for a
    /// verdict on each, so it needs no tools at all: no filesystem
    /// access, nothing to grant permission for. A ranker that *could* read the
    /// repository would be a ranker whose answer depended on whatever it
    /// happened to open, which is the opposite of what a reproducible
    /// selection is for.
    ///
    /// Two turns, though no tool is granted: Claude Code counts an answer its
    /// `--json-schema` rejects as a turn and hands the model the reason, so
    /// the second turn is the model's one chance to resend a valid answer.
    /// `claude-sonnet-5-5` sometimes leaves the last rule number out of the
    /// judge's verdicts; with one turn that call always ended
    /// `error_max_turns`, and asking again from scratch got the same answer.
    pub fn for_selection(model_override: Option<&str>) -> Self {
        Self {
            model: model_override.unwrap_or(DEFAULT_MODEL).to_string(),
            max_turns: 2,
            tools: String::new(),
            allowed_tools: Vec::new(),
            json_schema: None,
            max_budget_usd: None,
            skip_permissions: true,
            effort: None,
            disable_thinking: false,
        }
    }

    /// Convert to CLI argument list for `ClaudeRunner::run()`.
    ///
    /// The `--print` flag is NOT included — it is added by
    /// `CliClaudeRunner` automatically.
    pub fn to_args(&self) -> Vec<String> {
        let mut args = vec![
            "--model".to_string(),
            self.model.clone(),
            "--max-turns".to_string(),
            self.max_turns.to_string(),
            // stream-json emits events incrementally so the TUI can show real-time
            // tool-call progress and reset the hang-detection timer on each event,
            // rather than waiting for a single JSON blob at the end.
            "--output-format".to_string(),
            "stream-json".to_string(),
            // --verbose is required by the Claude CLI when --output-format=stream-json
            // is combined with --print (enforced since Claude Code 1.0.x).
            "--verbose".to_string(),
        ];

        if let Some(ref effort) = self.effort {
            args.push("--effort".to_string());
            args.push(effort.clone());
        }

        if self.skip_permissions {
            // Use --dangerously-skip-permissions (not --allow-dangerously-skip-permissions).
            // The "allow" variant only makes the bypass opt-in-able; this variant actually
            // bypasses all permission checks so the subprocess never waits on stdin.
            args.push("--dangerously-skip-permissions".to_string());
        }

        args.push("--no-session-persistence".to_string());
        // Prevent the subprocess from initialising any MCP servers defined in
        // project / user settings — those can hang on connection if not running.
        args.push("--strict-mcp-config".to_string());
        // Keep the subprocess from running the user's own hooks. Without this,
        // a plugin's `Stop` hook (actual-skill's `impl-gate.sh`) fires when the
        // subprocess finishes its one turn, runs `actual impl-check`, which
        // spawns another subprocess, whose own `Stop` hook does the same — an
        // unbounded chain. The caller sees it as the judge using its whole
        // `CHECK_BUDGET` (measured: answer ready at ~30s, result withheld until
        // the nested hook's own 150s timeout), and the timed-out chain's
        // orphaned hooks keep spawning model calls after the caller has given
        // up. These subprocesses are internal model calls; no user hook is
        // meant for them.
        args.push("--settings".to_string());
        args.push(
            if self.disable_thinking {
                DISABLE_HOOKS_AND_THINKING_SETTINGS
            } else {
                DISABLE_HOOKS_SETTINGS
            }
            .to_string(),
        );
        args.push("--tools".to_string());
        args.push(self.tools.clone());

        for tool in &self.allowed_tools {
            args.push("--allowedTools".to_string());
            args.push(tool.clone());
        }

        if let Some(ref schema) = self.json_schema {
            args.push("--json-schema".to_string());
            args.push(schema.clone());
        }

        if let Some(budget) = self.max_budget_usd {
            args.push("--max-budget-usd".to_string());
            args.push(budget.to_string());
        }

        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_for_tailoring_no_bash() {
        let opts = InvocationOptions::for_tailoring(None);
        let args = opts.to_args();

        // Max turns is 10
        assert_arg_value(&args, "--max-turns", "10");

        // No Bash anywhere in the args
        assert_eq!(args.iter().filter(|a| a.contains("Bash")).count(), 0);
    }

    #[test]
    fn test_for_tailoring_default_max_turns_is_ten() {
        let opts = InvocationOptions::for_tailoring(None);
        assert_eq!(opts.max_turns, 10);
    }

    #[test]
    fn test_to_args_omits_none_fields() {
        let opts = InvocationOptions::for_tailoring(None);
        let args = opts.to_args();

        assert!(!args.contains(&"--json-schema".to_string()));
        assert!(!args.contains(&"--max-budget-usd".to_string()));
    }

    #[test]
    fn test_for_tailoring_model_override() {
        let opts = InvocationOptions::for_tailoring(Some("opus"));
        let args = opts.to_args();

        assert_arg_value(&args, "--model", "opus");
    }

    #[test]
    fn test_for_tailoring_default_model() {
        let opts = InvocationOptions::for_tailoring(None);
        let args = opts.to_args();

        assert_arg_value(&args, "--model", "sonnet");
    }

    #[test]
    fn test_to_args_includes_json_schema_when_set() {
        let mut opts = InvocationOptions::for_tailoring(None);
        opts.json_schema = Some(r#"{"type":"object"}"#.to_string());
        let args = opts.to_args();

        assert_arg_value(&args, "--json-schema", r#"{"type":"object"}"#);
    }

    #[test]
    fn test_to_args_includes_max_budget_when_set() {
        let mut opts = InvocationOptions::for_tailoring(None);
        opts.max_budget_usd = Some(0.5);
        let args = opts.to_args();

        assert_arg_value(&args, "--max-budget-usd", "0.5");
    }

    #[test]
    fn test_to_args_always_includes_common_flags() {
        let opts = InvocationOptions::for_tailoring(None);
        let args = opts.to_args();

        assert_arg_value(&args, "--output-format", "stream-json");
        assert!(args.contains(&"--verbose".to_string()));
        assert!(args.contains(&"--no-session-persistence".to_string()));
    }

    #[test]
    fn test_tailoring_includes_skip_permissions() {
        let opts = InvocationOptions::for_tailoring(None);
        assert!(opts.skip_permissions);
        let args = opts.to_args();
        assert!(args.contains(&"--dangerously-skip-permissions".to_string()));
    }

    /// Guard: `skip_permissions = true` must never be combined with tools that
    /// can execute arbitrary code or make network requests.  Write/Edit are
    /// intentionally permitted for tailoring (file output).  If this test fails
    /// it means a developer added an exec or network tool to a profile that
    /// bypasses all permission checks — that would silently allow arbitrary code
    /// execution or exfiltration.
    ///
    /// Every profile that bypasses permissions is checked here, not just the
    /// first one written. A profile added later is exactly the one nobody
    /// remembers to audit.
    #[test]
    fn test_skip_permissions_only_with_readonly_tools() {
        let profiles = [
            ("for_tailoring", InvocationOptions::for_tailoring(None)),
            ("for_selection", InvocationOptions::for_selection(None)),
        ];
        for (name, opts) in &profiles {
            assert!(opts.skip_permissions, "{name} should bypass permissions");
            let forbidden = ["Bash", "WebFetch"];
            for tool in &forbidden {
                assert!(!opts.tools.contains(tool), "{name} grants {tool}");
                for allowed in &opts.allowed_tools {
                    assert!(!allowed.starts_with(tool), "{name} allows {tool}");
                }
            }
        }
    }

    /// The ranker is handed its candidates in the prompt, so it needs no tools.
    /// Granting one would let the answer depend on what the model happened to
    /// open, which is the opposite of a reproducible selection. The second
    /// turn is only for resending an answer the schema rejected.
    #[test]
    fn test_for_selection_takes_a_retry_turn_and_no_tools() {
        let opts = InvocationOptions::for_selection(None);
        assert_eq!(opts.max_turns, 2);
        assert!(opts.tools.is_empty(), "tools: {:?}", opts.tools);
        assert!(opts.allowed_tools.is_empty());

        let args = opts.to_args();
        assert_arg_value(&args, "--max-turns", "2");
        assert_arg_value(&args, "--tools", "");
        // No tool is granted, so there is nothing to allow.
        assert!(!args.contains(&"--allowedTools".to_string()));
    }

    /// Every profile disables hooks. A subprocess that ran the user's `Stop`
    /// hook would re-enter `actual impl-check` from inside its own judge call
    /// and recurse; a profile added later is exactly the one nobody remembers
    /// to check.
    #[test]
    fn test_every_profile_disables_hooks() {
        let profiles = [
            ("for_tailoring", InvocationOptions::for_tailoring(None)),
            ("for_selection", InvocationOptions::for_selection(None)),
        ];
        for (name, opts) in &profiles {
            let args = opts.to_args();
            let settings = args
                .iter()
                .position(|a| a == "--settings")
                .and_then(|i| args.get(i + 1))
                .unwrap_or_else(|| panic!("{name} passes no --settings: {args:?}"));
            let parsed: serde_json::Value = serde_json::from_str(settings).unwrap();
            assert_eq!(parsed["disableAllHooks"], true, "{name}: {settings}");
        }
    }

    #[test]
    fn test_for_selection_omits_effort_by_default() {
        let args = InvocationOptions::for_selection(None).to_args();
        assert!(!args.contains(&"--effort".to_string()));
    }

    #[test]
    fn test_effort_override_is_included_when_set() {
        let mut opts = InvocationOptions::for_selection(None);
        opts.effort = Some("low".to_string());
        let args = opts.to_args();
        assert_arg_value(&args, "--effort", "low");
    }

    /// Thinking stays at the CLI's own default unless a caller turns it off,
    /// and turning it off keeps hooks disabled.
    #[test]
    fn test_disable_thinking_adds_the_setting_and_keeps_hooks_off() {
        let settings_of = |opts: &InvocationOptions| -> serde_json::Value {
            let args = opts.to_args();
            let at = args.iter().position(|a| a == "--settings").unwrap();
            serde_json::from_str(&args[at + 1]).unwrap()
        };

        let default = settings_of(&InvocationOptions::for_selection(None));
        assert!(default.get("alwaysThinkingEnabled").is_none(), "{default}");

        let mut opts = InvocationOptions::for_selection(None);
        opts.disable_thinking = true;
        let off = settings_of(&opts);
        assert_eq!(off["alwaysThinkingEnabled"], false, "{off}");
        assert_eq!(off["disableAllHooks"], true, "{off}");
    }

    #[test]
    fn test_for_selection_model_override_and_default() {
        assert_arg_value(
            &InvocationOptions::for_selection(Some("opus")).to_args(),
            "--model",
            "opus",
        );
        assert_arg_value(
            &InvocationOptions::for_selection(None).to_args(),
            "--model",
            "sonnet",
        );
    }

    /// The selection profile carries no budget or schema of its own; the caller
    /// sets both, and an unset one must stay off the command line.
    #[test]
    fn test_for_selection_omits_an_unset_schema_and_budget() {
        let args = InvocationOptions::for_selection(None).to_args();
        assert!(!args.contains(&"--json-schema".to_string()));
        assert!(!args.contains(&"--max-budget-usd".to_string()));
    }

    #[test]
    fn test_skip_permissions_false_omits_flag() {
        let mut opts = InvocationOptions::for_tailoring(None);
        opts.skip_permissions = false;
        let args = opts.to_args();
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
    }

    #[test]
    fn test_to_args_does_not_include_print() {
        let tailoring_args = InvocationOptions::for_tailoring(None).to_args();

        assert!(!tailoring_args.contains(&"--print".to_string()));
    }

    #[test]
    fn test_clone_produces_independent_copy() {
        let mut opts = InvocationOptions::for_tailoring(None);
        opts.json_schema = Some("schema".to_string());
        opts.max_budget_usd = Some(1.0);
        let cloned = opts.clone();

        assert_eq!(cloned.model, opts.model);
        assert_eq!(cloned.max_turns, opts.max_turns);
        assert_eq!(cloned.tools, opts.tools);
        assert_eq!(cloned.allowed_tools, opts.allowed_tools);
        assert_eq!(cloned.json_schema, opts.json_schema);
        assert_eq!(cloned.max_budget_usd, opts.max_budget_usd);
        assert_eq!(cloned.skip_permissions, opts.skip_permissions);
    }

    #[test]
    fn test_debug_output() {
        let opts = InvocationOptions::for_tailoring(None);
        let debug = format!("{opts:?}");
        assert!(debug.contains("InvocationOptions"));
        assert!(debug.contains("sonnet"));
    }

    /// Assert that `--flag value` appears as consecutive elements.
    fn assert_arg_value(args: &[String], flag: &str, expected: &str) {
        let pos = args.iter().position(|a| a == flag).unwrap();
        assert_eq!(&args[pos + 1], expected);
    }
}
