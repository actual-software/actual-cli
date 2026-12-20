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
//! envelope and answers in its reply format ([`host`]), so no plugin can turn
//! a deny into a pass. Everything the plugin's shell hooks did around the CLI
//! is here too ([`context`]): the person's switches, the ADR refresh and its
//! news, the stand-down for the Claude Code mod, and staying silent in a
//! repository without rules. That is what keeps each plugin a wrapper that
//! only finds the CLI.
//!
//! **The neutral form** covers the rule brief so far: `before_tool` and
//! `after_tool`, which `actual mcp` serves. Every other kind, and a plan on
//! `before_tool`, answers `checked: false` there until it has a neutral input.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cli::args::{HookArgs, HookKind};
use crate::cli::commands::rules_brief;

mod context;
mod host;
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
            HookKind::SessionStart => "session_start",
            HookKind::TurnStart => "turn_start",
            HookKind::BeforeTool => "before_tool",
            HookKind::AfterTool => "after_tool",
            HookKind::TurnEnd => "turn_end",
            HookKind::PermissionRequest => "permission_request",
            HookKind::SessionEnd => "session_end",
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
        (HookKind::BeforeTool, ToolKind::Edit) | (HookKind::AfterTool, ToolKind::Read) => {
            Answer::proceed(brief(event))
        }
        (HookKind::BeforeTool, ToolKind::Plan) => Answer::not_checked(
            "Actual doesn't check plans through this tool yet, so this plan was not checked.",
        ),
        // A brief before a read or after an edit arrives too late or twice,
        // and the other tool kinds name no file to brief.
        (HookKind::BeforeTool | HookKind::AfterTool, _) => Answer::proceed(None),
        _ => Answer::not_checked("This hook kind has no neutral form yet, so nothing was checked."),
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

/// The command route: the input on stdin, the answer on stdout. Exits 0
/// whatever happens. With a host, silence is no output at all; without one,
/// an input it can't read is answered `checked: false`.
pub fn exec(args: &HookArgs) -> Result<(), ActualError> {
    let raw = rules_brief::read_stdin();
    match args.host {
        Some(name) => {
            let var = |name: &str| std::env::var(name).ok();
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let ctx = context::Ctx::new(name, &var, cwd);
            if let Some(reply) =
                host::reply(args.kind, &ctx, &raw, args.override_command.as_deref())
            {
                println!("{reply}");
            }
        }
        None => {
            let input = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
            let answer = answer_json(args.kind, input);
            println!(
                "{}",
                serde_json::to_string(&answer).expect("answers serialize")
            );
        }
    }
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

    /// Both routes brief the same rules, and only for a governed file on the
    /// event that briefs it.
    #[test]
    fn test_the_neutral_brief_matches_the_hook_brief() {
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
        let args = crate::cli::args::RulesBriefArgs {
            claude_hook: true,
            claude_session_start: false,
            codex_hook: false,
            codex_session_start: false,
            file: None,
            repo: Some(dir.path().to_path_buf()),
            rules_dir: None,
            limit: 2,
            rules_per_decision: 8,
            max_chars: crate::rules::brief::DEFAULT_MAX_CHARS,
            min_score: None,
            max_session_chars: None,
            no_brief_notice: false,
        };
        let hook: serde_json::Value =
            serde_json::from_str(&rules_brief::hook_reply(&envelope.to_string(), &args).unwrap())
                .unwrap();
        assert_eq!(
            hook["hookSpecificOutput"]["additionalContext"],
            context.as_str()
        );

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
    /// pass.
    #[test]
    fn test_unreadable_input_and_unsupported_checks_are_not_checked() {
        assert!(!answer_json(HookKind::BeforeTool, json!({"files": ["a.rs"]})).checked);
        assert!(!answer_json(HookKind::BeforeTool, json!({"tool_kind": "plan"})).checked);
        assert!(!answer_json(HookKind::TurnEnd, json!({"tool_kind": "other"})).checked);
        assert_eq!(
            serde_json::to_value(Answer::proceed(Some("rules".into()))).unwrap(),
            json!({"decision": "continue", "context": "rules", "checked": true})
        );
    }
}
