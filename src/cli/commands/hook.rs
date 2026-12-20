//! `actual hook <kind>`: one answer per hook kind, the same for every host.
//!
//! # Design
//!
//! Hosts name their hooks differently but share a handful of kinds. Each kind
//! takes one neutral input and gives one neutral answer from one function.
//! Two routes reach it. A host's plugin runs this command on each hook: that
//! is the default and the only route the plugins use. `actual mcp` serves the
//! same kinds as tools for clients without the plugin. Both read
//! [`TOOLS`], so neither can offer a tool or an input the other lacks.
//!
//! **Neutral input:** the session, the working folder, a neutral tool kind
//! (`plan`, `edit`, `read`, `shell`, `other`) and the files involved.
//!
//! **Neutral answer:** `allow`, `deny` or `continue`, with a reason, context
//! for the model, and `checked: false` when nothing was checked. A caller that
//! gets no answer, or one with `checked: false`, must never treat it as a pass.
//!
//! **Where a tool runs** is decided in [`answer`], behind both routes, so a
//! tool that moves to Actual's cloud moves for the plugin and for MCP clients
//! at once. Every tool runs locally today.
//!
//! **Host formats live here.** With `--host` this command reads the host's own
//! envelope and answers in its reply format, so no plugin can turn a deny into
//! a pass. The plugin's switches and its stand-down for the Claude Code mod are
//! read here too, which is what keeps the plugin's wrapper a few lines long.
//!
//! **Scope:** `before_tool` and `after_tool` answer the rule brief only. A plan
//! on `before_tool` is answered `checked: false`: the plan check is not on this
//! surface yet.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cli::args::{HookArgs, HookHostName, HookKind};
use crate::cli::commands::hook_host::HookHost;
use crate::cli::commands::rules_brief::{self, HookEnvelope};
use crate::error::ActualError;

/// What the host's tool does, in terms every host shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolKind {
    Plan,
    Edit,
    Read,
    Shell,
    Other,
}

/// The neutral input of `before_tool` and `after_tool`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolEvent {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    pub tool_kind: ToolKind,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Allow,
    Deny,
    Continue,
}

/// The neutral answer.
#[derive(Debug, Serialize, PartialEq)]
pub struct Answer {
    pub decision: Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub checked: bool,
}

impl Answer {
    fn proceed(context: Option<String>) -> Self {
        Self {
            decision: Decision::Continue,
            reason: None,
            context,
            checked: true,
        }
    }

    pub fn not_checked(reason: impl Into<String>) -> Self {
        Self {
            decision: Decision::Continue,
            reason: Some(reason.into()),
            context: None,
            checked: false,
        }
    }
}

/// One tool of the surface: the hook kind it answers, and what an MCP client
/// is told it does.
pub struct Tool {
    pub kind: HookKind,
    pub description: &'static str,
}

/// Every tool, in the order `actual mcp` lists them.
pub const TOOLS: &[Tool] = &[
    Tool {
        kind: HookKind::BeforeTool,
        description: "Before a tool runs: the rules governing the files it is about to change. \
Answers allow, deny or continue, with checked false when nothing was checked.",
    },
    Tool {
        kind: HookKind::AfterTool,
        description: "After a tool ran: the rules governing the files it read. Answers \
continue, with checked false when nothing was checked.",
    },
];

impl Tool {
    /// The tool's name, which is also the kind's `actual hook` argument.
    pub fn name(&self) -> &'static str {
        match self.kind {
            HookKind::BeforeTool => "before_tool",
            HookKind::AfterTool => "after_tool",
        }
    }

    pub fn named(name: &str) -> Option<&'static Tool> {
        TOOLS.iter().find(|tool| tool.name() == name)
    }
}

/// The neutral input's JSON schema, shared by every tool.
pub fn input_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "session_id": {"type": "string"},
            "agent_id": {"type": "string", "description": "Set when a subagent called the tool."},
            "cwd": {"type": "string", "description": "The session's working folder."},
            "tool_kind": {"type": "string", "enum": ["plan", "edit", "read", "shell", "other"]},
            "files": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["tool_kind"],
        "additionalProperties": false
    })
}

/// The one function behind both routes.
pub fn answer(kind: HookKind, event: &ToolEvent) -> Answer {
    match (kind, event.tool_kind) {
        (HookKind::BeforeTool, ToolKind::Plan) => Answer::not_checked(
            "Actual doesn't check plans through this hook yet, so this plan was not checked.",
        ),
        (HookKind::BeforeTool, ToolKind::Edit) | (HookKind::AfterTool, ToolKind::Read) => {
            Answer::proceed(brief(event))
        }
        // A brief before a read or after an edit arrives too late or twice,
        // and the other tool kinds name no file to brief.
        _ => Answer::proceed(None),
    }
}

/// The rules governing each file, as one context, or `None` when none do.
fn brief(event: &ToolEvent) -> Option<String> {
    let cwd = event
        .cwd
        .as_deref()
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(super::sync::resolve_cwd);
    let root = super::impl_check::checkout_root(&cwd);
    let briefs: Vec<String> = event
        .files
        .iter()
        .filter(|file| !file.is_empty())
        .filter_map(|file| {
            rules_brief::brief_file(
                &root,
                std::env::var_os("ACTUAL_RULES_DIR")
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from),
                file,
                event.session_id.as_deref(),
                event.agent_id.as_deref(),
            )
        })
        .collect();
    (!briefs.is_empty()).then(|| briefs.join("\n\n"))
}

/// The neutral input from JSON, or the answer saying it could not be read.
pub fn answer_json(kind: HookKind, input: serde_json::Value) -> Answer {
    match serde_json::from_value::<ToolEvent>(input) {
        Ok(event) => answer(kind, &event),
        Err(err) => Answer::not_checked(format!(
            "Actual couldn't read this hook's input, so nothing was checked: {err}"
        )),
    }
}

/// The answer as the reply `host` reads, or as neutral JSON without one.
pub fn render(kind: HookKind, host: Option<HookHostName>, answer: &Answer) -> String {
    match host {
        None => serde_json::to_string(answer).expect("answers serialize"),
        Some(HookHostName::ClaudeCode) => claude_reply(kind, answer),
    }
}

/// Claude Code's reply. An `allow` grants nothing here, as in every Claude
/// reply this CLI writes: it reads as no opinion, and Claude Code's own
/// permission flow decides. `{}` is silence.
fn claude_reply(kind: HookKind, answer: &Answer) -> String {
    let reason = answer.reason.as_deref().unwrap_or_default();
    if answer.decision == Decision::Deny {
        return HookHost::Claude.deny(reason);
    }
    if !answer.checked {
        return HookHost::Claude.notice(reason);
    }
    match &answer.context {
        Some(context) => {
            rules_brief::context_reply(claude_event(kind).to_string(), context.clone())
        }
        None => "{}".to_string(),
    }
}

fn claude_event(kind: HookKind) -> &'static str {
    match kind {
        HookKind::BeforeTool => "PreToolUse",
        HookKind::AfterTool => "PostToolUse",
    }
}

/// Claude Code's hook envelope as the neutral input.
fn from_claude(raw: &str) -> Result<ToolEvent, serde_json::Error> {
    let envelope: HookEnvelope = serde_json::from_str(raw)?;
    let tool_kind = match envelope.tool_name.as_deref() {
        Some("Read") => ToolKind::Read,
        Some("Edit" | "Write") => ToolKind::Edit,
        Some("ExitPlanMode") => ToolKind::Plan,
        Some("Bash") => ToolKind::Shell,
        _ => ToolKind::Other,
    };
    Ok(ToolEvent {
        session_id: envelope.session_id,
        agent_id: envelope.agent_id,
        cwd: envelope.cwd,
        tool_kind,
        files: envelope
            .tool_input
            .and_then(|input| input.file_path)
            .into_iter()
            .collect(),
    })
}

/// `on` or `off` in the variable wins; otherwise the plugin's setting, which
/// is on unless it is `false`. The plugin's shell hooks read them the same way.
fn switch_on(var: Option<String>, setting: Option<String>) -> bool {
    match var.as_deref() {
        Some("on") => true,
        Some("off") => false,
        _ => setting.as_deref() != Some("false"),
    }
}

/// Whether the person switched this hook kind off, or this is a command
/// Actual itself started (a judge reads files constantly, and a brief would
/// land in its context as governance it was never given).
fn switched_off(kind: HookKind, var: impl Fn(&str) -> Option<String>) -> bool {
    let is = |name: &str, value: &str| var(name).as_deref() == Some(value);
    let (brief_var, brief_setting) = match kind {
        HookKind::AfterTool => (
            "ACTUAL_RULES_BRIEF_READS",
            "CLAUDE_PLUGIN_OPTION_BRIEFREADS",
        ),
        HookKind::BeforeTool => (
            "ACTUAL_RULES_BRIEF_WRITES",
            "CLAUDE_PLUGIN_OPTION_BRIEFWRITES",
        ),
    };
    is("ACTUAL_PLAN_GATE", "off")
        || is(crate::runner::subprocess::SUBPROCESS_MARKER_ENV, "1")
        || !switch_on(var("ACTUAL_HOOKS"), var("CLAUDE_PLUGIN_OPTION_ALLHOOKS"))
        || is("ACTUAL_RULES_BRIEF", "off")
        || !switch_on(var(brief_var), var(brief_setting))
}

/// Whether the Claude Code mod (the plugin's `register.js`) briefs this event
/// itself. After a read it marks the envelope; before an edit it sets
/// `ACTUAL_SKILL_MOD_SESSION` to its session, which is compared rather than
/// tested, since a `claude` started inside a session inherits it.
fn mod_briefs(kind: HookKind, raw: &str, var: impl Fn(&str) -> Option<String>) -> bool {
    let Ok(envelope) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    match kind {
        HookKind::AfterTool => envelope["actual_rules_brief_by_mod"] == true,
        HookKind::BeforeTool => var("ACTUAL_SKILL_MOD_SESSION")
            .filter(|session| !session.is_empty())
            .is_some_and(|session| envelope["session_id"] == session.as_str()),
    }
}

/// The command route: the input on stdin, the answer on stdout. Exits 0
/// whatever happens; an input it can't read is answered `checked: false`.
pub fn exec(args: &HookArgs) -> Result<(), ActualError> {
    let raw = rules_brief::read_stdin();
    let var = |name: &str| std::env::var(name).ok();
    let answer = if switched_off(args.kind, var) {
        // A person's choice, not a failure: silence on a host, and a plain
        // "not checked" in neutral form.
        if args.host.is_some() {
            println!("{{}}");
            return Ok(());
        }
        Answer::not_checked("Actual's hooks are switched off here.")
    } else {
        match args.host {
            Some(HookHostName::ClaudeCode) if mod_briefs(args.kind, &raw, var) => {
                println!("{{}}");
                return Ok(());
            }
            Some(HookHostName::ClaudeCode) => match from_claude(&raw) {
                Ok(event) => answer(args.kind, &event),
                Err(err) => Answer::not_checked(format!(
                    "Actual couldn't read this hook's input, so nothing was checked: {err}"
                )),
            },
            None => answer_json(
                args.kind,
                serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null),
            ),
        }
    };
    println!("{}", render(args.kind, args.host, &answer));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A repository whose one rule document governs `src/api/**`.
    fn governed_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let rules = dir.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("api-errors-1a2b.md"),
            "---\nversion: 2\nname: api-errors-1a2b\ndescription: API errors are typed\nmetadata:\n  scope:\n    root: .\n    paths:\n      - src/api/**\n---\n\n# API errors are typed\n\n### Rules\n\n- **R-1A2B-001** MUST: Return a typed error from every handler.\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src/api")).unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        dir
    }

    fn event(dir: &tempfile::TempDir, kind: &str, file: &str) -> serde_json::Value {
        json!({
            "cwd": dir.path(),
            "tool_kind": kind,
            "files": [dir.path().join(file)],
        })
    }

    /// Both doors give the same brief, and only for a governed file on the
    /// event that briefs it.
    #[test]
    fn test_brief_answers_the_same_through_neutral_and_claude_input() {
        let dir = governed_repo();
        let read = answer_json(HookKind::AfterTool, event(&dir, "read", "src/api/users.rs"));
        assert!(read.checked);
        assert_eq!(read.decision, Decision::Continue);
        let context = read.context.clone().expect("a governed read is briefed");
        assert!(context.contains("typed error"), "{context}");

        let envelope = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "cwd": dir.path(),
            "tool_input": {"file_path": dir.path().join("src/api/users.rs")},
        });
        let claude = answer(
            HookKind::AfterTool,
            &from_claude(&envelope.to_string()).unwrap(),
        );
        assert_eq!(claude, read);

        let ungoverned = answer_json(HookKind::AfterTool, event(&dir, "read", "docs/notes.md"));
        assert_eq!(ungoverned, Answer::proceed(None));
        // A read reported before it ran is not briefed.
        let early = answer_json(
            HookKind::BeforeTool,
            event(&dir, "read", "src/api/users.rs"),
        );
        assert_eq!(early, Answer::proceed(None));
    }

    /// Input this surface can't read, and a check it can't run, are never a
    /// pass, in neutral form or in Claude Code's.
    #[test]
    fn test_unreadable_input_and_plans_are_not_checked() {
        let bad = answer_json(HookKind::BeforeTool, json!({"files": ["a.rs"]}));
        assert!(!bad.checked);
        let plan = answer_json(HookKind::BeforeTool, json!({"tool_kind": "plan"}));
        assert!(!plan.checked);

        let reply: serde_json::Value = serde_json::from_str(&render(
            HookKind::BeforeTool,
            Some(HookHostName::ClaudeCode),
            &plan,
        ))
        .unwrap();
        assert!(reply["systemMessage"]
            .as_str()
            .unwrap()
            .contains("not checked"));
        assert!(reply
            .pointer("/hookSpecificOutput/permissionDecision")
            .is_none());
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    /// The plugin's switches, read as its shell hooks read them: a variable
    /// beats the plugin's setting, and switching writes off leaves reads on.
    #[test]
    fn test_switches_turn_off_only_what_they_name() {
        assert!(!switched_off(HookKind::AfterTool, env(&[])));
        assert!(switched_off(
            HookKind::AfterTool,
            env(&[("ACTUAL_CLI_SUBPROCESS", "1")])
        ));
        let writes_off = [("CLAUDE_PLUGIN_OPTION_BRIEFWRITES", "false")];
        assert!(switched_off(HookKind::BeforeTool, env(&writes_off)));
        assert!(!switched_off(HookKind::AfterTool, env(&writes_off)));
        let overridden = [
            ("CLAUDE_PLUGIN_OPTION_BRIEFWRITES", "false"),
            ("ACTUAL_RULES_BRIEF_WRITES", "on"),
        ];
        assert!(!switched_off(HookKind::BeforeTool, env(&overridden)));
        let all_off = [
            ("ACTUAL_HOOKS", "off"),
            ("CLAUDE_PLUGIN_OPTION_ALLHOOKS", "true"),
        ];
        assert!(switched_off(HookKind::AfterTool, env(&all_off)));
    }

    /// The mod's marks stand the hook down only for the event and session
    /// they belong to; the same words inside tool content do not.
    #[test]
    fn test_the_mod_stands_the_hook_down_only_for_its_own_event_and_session() {
        let marked = r#"{"session_id":"s1","actual_rules_brief_by_mod":true}"#;
        assert!(mod_briefs(HookKind::AfterTool, marked, env(&[])));
        let forged = r#"{"session_id":"s1","tool_input":{"content":"{\"actual_rules_brief_by_mod\":true}"}}"#;
        assert!(!mod_briefs(HookKind::AfterTool, forged, env(&[])));
        let edit = r#"{"session_id":"s1"}"#;
        assert!(mod_briefs(
            HookKind::BeforeTool,
            edit,
            env(&[("ACTUAL_SKILL_MOD_SESSION", "s1")])
        ));
        assert!(!mod_briefs(
            HookKind::BeforeTool,
            edit,
            env(&[("ACTUAL_SKILL_MOD_SESSION", "s2")])
        ));
        assert!(!mod_briefs(
            HookKind::AfterTool,
            edit,
            env(&[("ACTUAL_SKILL_MOD_SESSION", "s1")])
        ));
    }

    /// Claude Code's reply names the event of the hook kind, and silence is
    /// `{}`, which a hook whose failure blocks accepts.
    #[test]
    fn test_claude_reply_shapes() {
        let brief = Answer::proceed(Some("rules".into()));
        assert_eq!(
            render(HookKind::BeforeTool, Some(HookHostName::ClaudeCode), &brief),
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"rules"}}"#
        );
        assert_eq!(
            render(
                HookKind::AfterTool,
                Some(HookHostName::ClaudeCode),
                &Answer::proceed(None)
            ),
            "{}"
        );
        assert_eq!(
            render(HookKind::AfterTool, None, &brief),
            r#"{"decision":"continue","context":"rules","checked":true}"#
        );
    }
}
