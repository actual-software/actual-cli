//! `actual hook <kind>`: one answer per hook kind, the same for every host.
//!
//! # Design
//!
//! Hosts name their hooks differently but share a handful of kinds. Each kind
//! takes one neutral input and gives one neutral answer from one function.
//! A host's plugin runs this command on each hook. `actual mcp` doesn't serve
//! these kinds: it offers the commands a person runs.
//!
//! **Neutral input:** the session, the working folder, a neutral tool kind
//! (`plan`, `edit`, `read`, `shell`, `other`) and the files involved.
//!
//! **Neutral answer:** `allow`, `deny` or `continue`, with a reason, context
//! for the model, and `checked: false` when nothing was checked. A caller that
//! gets no answer, or one with `checked: false`, must never treat it as a pass.
//! `off: true` beside it says nothing here was Actual's to check: the person
//! switched it off, or no rule file governs the folder. A host stays quiet
//! then, as the plugins do in a repository without rules.
//!
//! **Where a kind runs** is decided in [`answer`], so a kind that moves to
//! Actual's cloud moves for every plugin at once. Every kind runs locally
//! today.
//!
//! **Host formats live here.** With `--host` this command reads the host's own
//! envelope and answers in its reply format ([`host`]), so no plugin can turn
//! a deny into a pass. Everything the plugin's shell hooks did around the CLI
//! is here too ([`context`]): the person's switches, the ADR refresh and its
//! news, the stand-down for the Claude Code mod, and staying silent in a
//! repository without rules. That is what keeps each plugin a wrapper that
//! only finds the CLI.
//!
//! **The neutral form** covers every kind, for a host whose plugin can't
//! translate replies, such as Amp's. The rule brief answers in it directly; every other kind runs Claude Code's
//! hook in this process and reads its reply back ([`answer`]).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cli::args::{HookArgs, HookKind};
use crate::cli::commands::{check_engine, rules_brief};

mod context;
mod host;
use crate::error::ActualError;

/// Where a host's hooks govern from `cwd`, the repository root and its rules
/// folder, resolved as `actual hook` resolves them; `None` when every hook is
/// off there or the folder holds no rule file. Commands a plugin runs beside
/// its hooks take `--host` and call this, so the plugin passes only its
/// working folder and both agree on the rule set.
pub(crate) fn governed_from(
    host: crate::cli::args::HookHostName,
    cwd: PathBuf,
) -> Option<(PathBuf, PathBuf)> {
    let var = context::env_then_config();
    let ctx = context::Ctx::new(host, &var, cwd);
    if ctx.hooks_off() {
        return None;
    }
    let root = ctx.repo_root();
    let dir = ctx.rules_dir(&root);
    (context::rule_files(&dir) > 0).then_some((root, dir))
}

/// Whether a check's denial may raise the override dialog: never unattended,
/// else `ACTUAL_OVERRIDE_DIALOG`, else the `overrideDialog` row, on by default.
pub(crate) fn dialog_on(host: crate::cli::args::HookHostName) -> bool {
    let var = context::env_then_config();
    let ctx = context::Ctx::new(host, &var, PathBuf::from("."));
    !ctx.unattended()
        && ctx.switch_on(
            "ACTUAL_OVERRIDE_DIALOG",
            "CLAUDE_PLUGIN_OPTION_OVERRIDEDIALOG",
        )
}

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

/// The neutral input. Each kind reads the fields it needs, and requires those
/// [`required`] names; a field no kind knows is refused, never ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub tool_kind: Option<ToolKind>,
    #[serde(default)]
    pub files: Vec<String>,
    /// The plan a `plan` tool proposes.
    #[serde(default)]
    pub plan: Option<String>,
    /// The command a `shell` tool runs.
    #[serde(default)]
    pub command: Option<String>,
    /// The person's message, at `turn_start`.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Why the session started: `startup`, `resume`, `clear` or `compact`.
    #[serde(default)]
    pub source: Option<String>,
    /// Why the session ended, at `session_end`.
    #[serde(default)]
    pub reason: Option<String>,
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
    /// Why, for the model: what a deny asks it to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Context for the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// A line for the person, not the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    pub checked: bool,
    /// Not checked because the person switched Actual off here, or because no
    /// rule file governs this folder: nothing to report, unlike a failure.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub off: bool,
}

/// A reply, and what the briefs in it record for their session (what was
/// briefed and the budget spent), which waits until the reply is written, so
/// a reply that never arrives leaves nothing briefed (#1183). The telemetry
/// notice a session start shows is recorded the same way.
pub struct Delivery<T> {
    pub reply: T,
    briefs: rules_brief::PendingBriefState,
    // Serialize simultaneous starts through the successful write, not through
    // the update or refresh that precedes it.
    switch_warning: Option<(PathBuf, std::fs::File)>,
    #[cfg(feature = "telemetry")]
    notice: Option<crate::telemetry::notice::Pending>,
}

impl<T> Delivery<T> {
    /// A reply that carries no brief.
    pub(crate) fn new(reply: T) -> Self {
        Self::with_briefs(reply, rules_brief::PendingBriefState::default())
    }

    pub(super) fn with_briefs(reply: T, briefs: rules_brief::PendingBriefState) -> Self {
        Self {
            reply,
            briefs,
            switch_warning: None,
            #[cfg(feature = "telemetry")]
            notice: None,
        }
    }

    pub(crate) fn map<U>(self, f: impl FnOnce(T) -> U) -> Delivery<U> {
        Delivery {
            reply: f(self.reply),
            briefs: self.briefs,
            switch_warning: self.switch_warning,
            #[cfg(feature = "telemetry")]
            notice: self.notice,
        }
    }

    /// Writes the reply with `write`, and records its briefs and notice only
    /// once that succeeds.
    pub fn deliver<E>(self, write: impl FnOnce(&T) -> Result<(), E>) -> Result<(), E> {
        write(&self.reply)?;
        self.briefs.commit();
        if let Some((path, _lock)) = self.switch_warning {
            context::write_private(&path, "true");
            if let Some(dir) = path.parent() {
                super::brief_ledger::prune_stale(dir);
            }
        }
        #[cfg(feature = "telemetry")]
        if let Some(notice) = self.notice {
            notice.record();
        }
        Ok(())
    }
}

impl Answer {
    fn proceed(context: Option<String>) -> Self {
        Self {
            decision: Decision::Continue,
            reason: None,
            context,
            notice: None,
            checked: true,
            off: false,
        }
    }

    pub fn not_checked(reason: impl Into<String>) -> Self {
        Self {
            decision: Decision::Continue,
            reason: Some(reason.into()),
            context: None,
            notice: None,
            checked: false,
            off: false,
        }
    }
}

/// The answer while the person has switched Actual off here: unchecked, by
/// their choice rather than a failure.
fn switched_off() -> Answer {
    Answer {
        off: true,
        ..Answer::not_checked("Actual is switched off here, so nothing was checked.")
    }
}

/// The kind's `actual hook` argument.
fn name(kind: HookKind) -> &'static str {
    match kind {
        HookKind::SessionStart => "session_start",
        HookKind::TurnStart => "turn_start",
        HookKind::BeforeTool => "before_tool",
        HookKind::AfterTool => "after_tool",
        HookKind::TurnEnd => "turn_end",
        HookKind::PermissionRequest => "permission_request",
        HookKind::SessionEnd => "session_end",
    }
}

/// The fields a kind's neutral input can't do without.
fn required(kind: HookKind) -> &'static [&'static str] {
    match kind {
        HookKind::BeforeTool | HookKind::AfterTool => &["tool_kind"],
        HookKind::PermissionRequest => &["session_id", "tool_kind"],
        _ => &["session_id"],
    }
}

/// The one function behind the neutral form. The rule brief answers here; every
/// other kind runs Claude Code's hook in this process ([`host`]) and reads
/// its reply back into the neutral answer, so the two can't disagree.
pub fn answer(kind: HookKind, event: &Event) -> Delivery<Answer> {
    if let Some(missing) = required(kind).iter().find(|field| match **field {
        "session_id" => event.session_id.as_deref().unwrap_or_default().is_empty(),
        "tool_kind" => event.tool_kind.is_none(),
        _ => false,
    }) {
        return Delivery::new(Answer::not_checked(format!(
            "{} needs {missing}, so nothing was checked.",
            name(kind)
        )));
    }
    // A folder that isn't there has no rules to find, which would read as
    // nothing to check.
    let cwd_given = event.cwd.as_deref().filter(|cwd| !cwd.is_empty());
    if let Some(gone) = cwd_given.filter(|cwd| !std::path::Path::new(cwd).is_dir()) {
        return Delivery::new(Answer::not_checked(format!(
            "The working folder {gone} isn't a folder on this machine, so nothing was checked."
        )));
    }
    let envelope = match (kind, event.tool_kind) {
        (HookKind::BeforeTool, Some(ToolKind::Edit))
        | (HookKind::AfterTool, Some(ToolKind::Read)) => {
            let var = context::env_then_config();
            let ctx =
                context::Ctx::new(crate::cli::args::HookHostName::ClaudeCode, &var, cwd(event));
            if ctx.hooks_off() {
                return Delivery::new(switched_off());
            }
            if ctx.brief_off(kind == HookKind::AfterTool) {
                return Delivery::new(Answer::proceed(None));
            }
            return brief(event).map(Answer::proceed);
        }
        (HookKind::BeforeTool | HookKind::PermissionRequest, Some(ToolKind::Plan)) => {
            let Some(plan) = event.plan.as_deref().filter(|plan| !plan.trim().is_empty()) else {
                return Delivery::new(Answer::not_checked(
                    "A plan needs its text in plan, so it was not checked.",
                ));
            };
            let event_name = if kind == HookKind::BeforeTool {
                "PreToolUse"
            } else {
                "PermissionRequest"
            };
            serde_json::json!({"hook_event_name": event_name, "tool_name": "ExitPlanMode",
                "tool_input": {"plan": plan}})
        }
        (HookKind::BeforeTool | HookKind::AfterTool, Some(ToolKind::Shell)) => {
            let event_name = if kind == HookKind::BeforeTool {
                "PreToolUse"
            } else {
                "PostToolUse"
            };
            serde_json::json!({"hook_event_name": event_name, "tool_name": "Bash",
                "tool_input": {"command": event.command.as_deref().unwrap_or_default()}})
        }
        // A brief before a read or after an edit arrives too late or twice,
        // the other tool kinds name no file to brief, and only a plan asks
        // for approval.
        (HookKind::BeforeTool | HookKind::AfterTool | HookKind::PermissionRequest, _) => {
            return Delivery::new(Answer::proceed(None))
        }
        (HookKind::SessionStart, _) => serde_json::json!({"hook_event_name": "SessionStart",
            "source": event.source.as_deref().unwrap_or("startup")}),
        (HookKind::TurnStart, _) => serde_json::json!({"hook_event_name": "UserPromptSubmit",
            "prompt": event.prompt.as_deref().unwrap_or_default()}),
        (HookKind::TurnEnd, _) => {
            serde_json::json!({"hook_event_name": "Stop", "stop_hook_active": false})
        }
        (HookKind::SessionEnd, _) => serde_json::json!({"hook_event_name": "SessionEnd",
            "reason": event.reason.as_deref().unwrap_or("other")}),
    };
    through_host(kind, event, envelope)
}

/// `kind` answered by Claude Code's hook on `envelope`, with the event's
/// session and folder, read back as the neutral answer.
fn through_host(
    kind: HookKind,
    event: &Event,
    mut envelope: serde_json::Value,
) -> Delivery<Answer> {
    let cwd = cwd(event);
    envelope["session_id"] = serde_json::json!(event.session_id.as_deref().unwrap_or_default());
    envelope["cwd"] = serde_json::json!(cwd);
    if let Some(agent) = &event.agent_id {
        envelope["agent_id"] = serde_json::json!(agent);
    }
    let var = context::env_then_config();
    let mut ctx = context::Ctx::new(crate::cli::args::HookHostName::ClaudeCode, &var, cwd);
    ctx.neutral = true;
    let off = match kind {
        HookKind::TurnEnd => ctx.impl_check_off(),
        _ if event.tool_kind == Some(ToolKind::Plan) && kind == HookKind::BeforeTool => {
            ctx.plan_check_off()
        }
        _ => ctx.hooks_off(),
    };
    if off {
        return Delivery::new(switched_off());
    }
    // Without rules the checks stay silent, which would read back as a pass.
    let checks = kind == HookKind::TurnEnd || event.tool_kind == Some(ToolKind::Plan);
    if checks && host::governed(&ctx).is_none() {
        return Delivery::new(Answer {
            off: true,
            ..Answer::not_checked(
                "No rule file under .actual/rules/ governs this folder, so nothing was checked.",
            )
        });
    }
    // A check that couldn't run says so only in a notice, which reads back as
    // checked: the check engine tells them apart.
    check_engine::take_unchecked();
    let delivery = match host::reply(kind, &ctx, &envelope.to_string(), None) {
        Some(delivery) => delivery.map(|reply| from_reply(Some(&reply))),
        None => Delivery::new(from_reply(None)),
    };
    if check_engine::take_unchecked() {
        return delivery.map(|answer| Answer {
            checked: false,
            reason: answer.reason.or_else(|| answer.notice.clone()),
            ..answer
        });
    }
    delivery
}

/// A Claude Code hook reply as the neutral answer. Silence is a pass: the
/// hook says something whenever it checked and found a problem, or couldn't
/// check.
fn from_reply(reply: Option<&str>) -> Answer {
    let Some(reply) = reply else {
        return Answer::proceed(None);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(reply) else {
        return Answer::not_checked("Actual's answer couldn't be read, so nothing was checked.");
    };
    let output = &value["hookSpecificOutput"];
    let text =
        |value: &serde_json::Value| value.as_str().filter(|s| !s.is_empty()).map(String::from);
    let decision = if output["permissionDecision"] == "deny" || value["decision"] == "block" {
        Decision::Deny
    } else if output["permissionDecision"] == "allow" || output["decision"]["behavior"] == "allow" {
        Decision::Allow
    } else {
        Decision::Continue
    };
    Answer {
        decision,
        reason: text(&output["permissionDecisionReason"]).or_else(|| text(&value["reason"])),
        context: text(&output["additionalContext"]),
        notice: text(&value["systemMessage"]),
        checked: true,
        off: false,
    }
}

fn cwd(event: &Event) -> PathBuf {
    event
        .cwd
        .as_deref()
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(super::sync::resolve_cwd)
}
/// The rules governing each file, as one context, or `None` when none do.
fn brief(event: &Event) -> Delivery<Option<String>> {
    let cwd = cwd(event);
    let root = super::impl_check::checkout_root(&cwd);
    let mut pending = rules_brief::PendingBriefState::default();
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
                &mut pending,
            )
        })
        .collect();
    Delivery::with_briefs((!briefs.is_empty()).then(|| briefs.join("\n\n")), pending)
}

/// The neutral input from JSON, or the answer saying it could not be read.
pub fn answer_json(kind: HookKind, input: serde_json::Value) -> Delivery<Answer> {
    match serde_json::from_value::<Event>(input) {
        Ok(event) => answer(kind, &event),
        Err(err) => Delivery::new(Answer::not_checked(format!(
            "Actual couldn't read this hook's input, so nothing was checked: {err}"
        ))),
    }
}

/// The command route: the input on stdin, the answer on stdout. Exits 0
/// unless the answer can't be written (exit 5), and then records no brief.
/// With a host, silence is no output at all; without one, an input it can't
/// read is answered `checked: false`.
pub fn exec(args: &HookArgs) -> Result<(), ActualError> {
    let raw = rules_brief::read_stdin();
    match args.host {
        Some(name) => {
            let var = context::env_then_config();
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let ctx = context::Ctx::new(name, &var, cwd);
            match host::reply(args.kind, &ctx, &raw, args.override_command.as_deref()) {
                Some(delivery) => {
                    delivery.deliver(|reply| super::write_stdout(format_args!("{reply}\n")))
                }
                None => Ok(()),
            }
        }
        None => {
            let input = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
            answer_json(args.kind, input).deliver(|answer| {
                let json = serde_json::to_string(answer).expect("answers serialize");
                super::write_stdout(format_args!("{json}\n"))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answer, written: what it briefed is recorded.
    fn delivered(kind: HookKind, input: serde_json::Value) -> Answer {
        let delivery = answer_json(kind, input);
        let mut written = None;
        delivery
            .map(|answer| {
                written = Some(answer);
            })
            .deliver(|()| Ok::<(), ()>(()))
            .unwrap();
        written.unwrap()
    }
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
        let read = delivered(HookKind::AfterTool, event(&dir, "read", "src/api/users.rs"));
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

        // A shell read names its file in the command.
        std::fs::write(dir.path().join("src/api/users.rs"), "fn x() {}\n").unwrap();
        let shell = delivered(
            HookKind::AfterTool,
            json!({"session_id": "s-shell", "cwd": dir.path(), "tool_kind": "shell",
                "command": "cd src && cat api/users.rs | head -5"}),
        );
        assert_eq!(shell.context.as_deref(), Some(context.as_str()));
        assert!(
            shell
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("api/users.rs")),
            "{shell:?}"
        );
        let write = delivered(
            HookKind::AfterTool,
            json!({"session_id": "s-shell2", "cwd": dir.path(), "tool_kind": "shell",
                "command": "cat src/api/users.rs > copy.rs"}),
        );
        assert_eq!(write, Answer::proceed(None));

        let ungoverned = delivered(HookKind::AfterTool, event(&dir, "read", "docs/notes.md"));
        assert_eq!(ungoverned, Answer::proceed(None));
        // A read reported before it ran is not briefed.
        let early = delivered(
            HookKind::BeforeTool,
            event(&dir, "read", "src/api/users.rs"),
        );
        assert_eq!(early, Answer::proceed(None));
    }

    /// Each host reply reads back as the neutral answer it means, and one
    /// that can't be read is not a pass.
    #[test]
    fn test_host_replies_read_back_as_neutral_answers() {
        let read = |reply: serde_json::Value| from_reply(Some(&reply.to_string()));
        let plan = read(json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
            "permissionDecision": "deny", "permissionDecisionReason": "R-1 breaks"}}));
        assert_eq!(
            (plan.decision, plan.reason.as_deref()),
            (Decision::Deny, Some("R-1 breaks"))
        );
        let stop =
            read(json!({"decision": "block", "reason": "fix it", "systemMessage": "1 conflict"}));
        assert_eq!(
            (
                stop.decision,
                stop.reason.as_deref(),
                stop.notice.as_deref()
            ),
            (Decision::Deny, Some("fix it"), Some("1 conflict"))
        );
        let approve = read(
            json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest",
            "decision": {"behavior": "allow", "updatedInput": {"plan": "p"}}}}),
        );
        assert_eq!(approve.decision, Decision::Allow);
        let start = read(
            json!({"hookSpecificOutput": {"hookEventName": "SessionStart",
            "additionalContext": "governed"}}),
        );
        assert_eq!(start, Answer::proceed(Some("governed".into())));
        assert_eq!(from_reply(None), Answer::proceed(None));
        assert!(!from_reply(Some("not json")).checked);
    }

    /// Input this surface can't read, and a check it can't run, are never a
    /// pass.
    #[test]
    fn test_unreadable_input_and_unsupported_checks_are_not_checked() {
        assert!(!delivered(HookKind::BeforeTool, json!({"files": ["a.rs"]})).checked);
        assert!(!delivered(HookKind::BeforeTool, json!({"tool_kind": "plan"})).checked);
        assert!(!delivered(HookKind::TurnEnd, json!({"tool_kind": "other"})).checked);
        assert!(
            !delivered(HookKind::TurnEnd, json!({"cwd": "/"})).checked,
            "no session"
        );
        let gone = delivered(
            HookKind::TurnEnd,
            json!({"session_id": "s", "cwd": "/no/such/folder"}),
        );
        assert!(!gone.checked, "{gone:?}");
        assert!(gone.reason.unwrap().contains("/no/such/folder"));
        // A folder without rules: unchecked, and nothing to report.
        let bare = tempfile::tempdir().unwrap();
        let cwd = bare.path().display().to_string();
        for (kind, event) in [
            (HookKind::TurnEnd, json!({"session_id": "s", "cwd": cwd})),
            (
                HookKind::BeforeTool,
                json!({"session_id": "s", "cwd": cwd, "tool_kind": "plan", "plan": "do it"}),
            ),
        ] {
            let answer = delivered(kind, event);
            assert!(!answer.checked && answer.off, "{kind:?}: {answer:?}");
        }
        assert!(!delivered(HookKind::TurnStart, json!({"session_id": "s", "plan": 3})).checked);
        let plan = delivered(
            HookKind::BeforeTool,
            json!({"tool_kind": "plan", "plan": " "}),
        );
        assert!(!plan.checked, "a plan with no text is not checked");
        assert_eq!(
            serde_json::to_value(Answer::proceed(Some("rules".into()))).unwrap(),
            json!({"decision": "continue", "context": "rules", "checked": true})
        );
    }
}
