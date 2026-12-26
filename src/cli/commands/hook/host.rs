//! Each hook kind for a host that runs `actual hook <kind> --host <host>`:
//! the host's own envelope in, the host's own reply out.
//!
//! Every kind runs the same steps the plugin's shell hooks ran: stand down
//! when switched off, refresh the rule files, stay silent in a repository
//! without rules, run the CLI's hook mode in this process, and shape its
//! reply. The hook modes (`impl-check --claude-hook` and the rest) are
//! unchanged, so a reply means what it always has; what moved here is the
//! shell around them.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use super::context::{rule_files, run_self, Ctx, Tier};
use super::Delivery;
use crate::cli::args::{Cli, Command, HookHostName, HookKind, RulesAction};
use crate::cli::commands::hook_host::HookHost;
use crate::cli::commands::{
    brief_ledger, doctor, governance_session, impl_check, plan_check, rules_brief, session_summary,
};

/// What the agent is told, in print mode, after the ADR question, so the
/// person still reads its real answer last.
const LAST_MESSAGE_NOTE: &str = "This run prints only your last message. After the command, end your turn by repeating, word for word, your final answer from before this question, and write nothing about this question.";
const LAST_MESSAGE_NOTE_ON_BLOCK: &str = "This run prints only your last message. After the command, end your turn with your final answer to the user again, updated for what you changed to fix the above, and write nothing about this question.";

/// The reply for one envelope, or `None` for silence. A brief's records wait
/// in the delivery until the caller has written it.
pub(super) fn reply(
    kind: HookKind,
    ctx: &Ctx,
    raw: &str,
    override_command: Option<&str>,
) -> Option<Delivery<String>> {
    let envelope: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let tool = envelope["tool_name"].as_str().unwrap_or_default();
    let codex = ctx.host == HookHostName::Codex;
    let briefed = match (kind, tool) {
        (HookKind::BeforeTool, "Edit" | "Write") => Some(false),
        (HookKind::BeforeTool, "apply_patch") if codex => Some(false),
        (HookKind::AfterTool, "Read") if !codex => Some(true),
        (HookKind::AfterTool, "Bash") => Some(true),
        _ => None,
    };
    if let Some(read) = briefed {
        return brief(ctx, raw, &envelope, read);
    }
    let reply = match kind {
        HookKind::SessionStart => return session_start_with_notice(ctx, raw, &envelope),
        HookKind::TurnStart => turn_start(ctx, raw),
        HookKind::BeforeTool => match tool {
            "ExitPlanMode" if !codex => plan_gate(ctx, raw, override_command),
            "Bash" if !codex => report_use_allow(ctx, &envelope),
            _ => None,
        },
        HookKind::AfterTool => match tool {
            "request_user_input" if codex => gate_answer(ctx, raw),
            _ => None,
        },
        HookKind::TurnEnd if codex => codex_turn_end(ctx, raw),
        HookKind::TurnEnd => claude_turn_end(ctx, raw, &envelope, override_command),
        HookKind::PermissionRequest => match tool {
            "ExitPlanMode" if !codex => plan_approval(ctx, &envelope),
            "Bash" if codex => report_use_allow(ctx, &envelope),
            _ => None,
        },
        HookKind::SessionEnd => session_end(ctx, raw),
    };
    reply.map(Delivery::new)
}

/// A command's arguments as `actual <argv>` would parse them, so every flag
/// keeps the default the command itself has.
fn parse(argv: &[String]) -> Option<Command> {
    use clap::Parser as _;
    Cli::try_parse_from(std::iter::once("actual".to_string()).chain(argv.iter().cloned()))
        .ok()
        .map(|cli| cli.command)
}

fn host(ctx: &Ctx) -> HookHost {
    match ctx.host {
        HookHostName::ClaudeCode => HookHost::Claude,
        HookHostName::Codex => HookHost::Codex,
    }
}

fn hook_flag(ctx: &Ctx) -> String {
    match ctx.host {
        HookHostName::ClaudeCode => "--claude-hook".into(),
        HookHostName::Codex => "--codex-hook".into(),
    }
}

/// The repository root and its rules folder, or `None` when it has no rules:
/// then every hook but the brief is silent, so the plugin never touches a
/// repository that doesn't use Actual.
pub(super) fn governed(ctx: &Ctx) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let root = ctx.repo_root();
    let dir = ctx.rules_dir(&root);
    (rule_files(&dir) > 0).then_some((root, dir))
}

/// The flags a gate passes for how it may ask the person: none when nobody
/// is watching or the dialog is off, and Codex's picker unless it is off.
fn ask_flags(ctx: &Ctx) -> Vec<String> {
    if ctx.host != HookHostName::Codex
        || ctx.unattended()
        || ctx.var("ACTUAL_OVERRIDE_DIALOG").as_deref() == Some("off")
    {
        return Vec::new();
    }
    let mut flags = vec!["--codex-ask".to_string()];
    if ctx.var("ACTUAL_CODEX_PICKER").as_deref() != Some("off") {
        flags.push("--codex-picker".into());
    }
    flags
}

fn rank_flag(ctx: &Ctx) -> Vec<String> {
    if ctx.var("ACTUAL_GATE_RANK").as_deref() == Some("off") {
        vec!["--no-rank".into()]
    } else {
        Vec::new()
    }
}

fn gate_argv(ctx: &Ctx, command: &str, root: &Path, dir: &Path, extra: Vec<String>) -> Vec<String> {
    let mut argv = vec![command.to_string(), hook_flag(ctx)];
    argv.extend(extra);
    argv.extend([
        "--rules-dir".into(),
        dir.display().to_string(),
        "--repo".into(),
        root.display().to_string(),
    ]);
    argv
}

/// `impl-check <hook flag>` on `raw`, in this process.
fn impl_check(ctx: &Ctx, raw: &str, root: &Path, dir: &Path, extra: Vec<String>) -> Option<String> {
    let Command::ImplCheck(args) = parse(&gate_argv(ctx, "impl-check", root, dir, extra))? else {
        return None;
    };
    impl_check::hook_reply(&args, host(ctx), raw)
}

/// `plan-check <hook flag>` on `raw`, in this process.
fn plan_check(ctx: &Ctx, raw: &str, root: &Path, dir: &Path, extra: Vec<String>) -> Option<String> {
    let Command::PlanCheck(args) = parse(&gate_argv(ctx, "plan-check", root, dir, extra))? else {
        return None;
    };
    plan_check::hook_reply(&args, host(ctx), raw)
}

/// The sentence a deny ends with names the bare `/override`; the host shows
/// its own spelling of the command, such as Claude Code's `/actual:override`.
/// Only that sentence changes, so a rule quoting `/override` stays as written.
fn show_override_command(text: &str, command: Option<&str>) -> String {
    const START: &str = "Tell the user they can type `";
    const END: &str = "(see `actual check-override --help`).";
    let Some(command) = command else {
        return text.to_string();
    };
    let Some(start) = text.rfind(START) else {
        return text.to_string();
    };
    let Some(len) = text[start..].find(END) else {
        return text.to_string();
    };
    let end = start + len + END.len();
    let sentence = text[start..end].replace("`/override ", &format!("`{command} "));
    format!("{}{sentence}{}", &text[..start], &text[end..])
}

fn context_reply(event: &str, context: &str) -> String {
    json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": context}})
        .to_string()
}

// ── Session start ────────────────────────────────────────────────────────

/// Append notices after update and refresh. Delivery records them only if
/// the host receives the reply, including when there are no rules.
fn session_start_with_notice(ctx: &Ctx, raw: &str, envelope: &Value) -> Option<Delivery<String>> {
    let reply = session_start(ctx, raw, envelope);
    let off = ctx.hooks_off();
    if off
        && (ctx.var("ACTUAL_HOOKS").as_deref() == Some("off")
            || ctx.var("ACTUAL_PLAN_GATE").as_deref() == Some("off")
            || ctx
                .var(crate::runner::subprocess::SUBPROCESS_MARKER_ENV)
                .as_deref()
                == Some("1"))
    {
        return None;
    }
    let mut delivery = Delivery::new(
        reply
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or_else(|| json!({})),
    );
    let value = &mut delivery.reply;
    let append = |field: &mut Value, note: &str| {
        *field = match field.as_str().filter(|s| !s.is_empty()) {
            Some(text) => json!(format!("{text}\n\n{note}")),
            None => json!(note),
        };
    };
    let notes = doctor::switch_warnings(
        &|name| ctx.var(name).unwrap_or_default(),
        |name| {
            Some(match name {
                "ACTUAL_HOOKS" | "ACTUAL_PLAN_GATE" => !off,
                "ACTUAL_UNATTENDED" => ctx.unattended(),
                "ACTUAL_PLAN_CHECK" => !ctx.plan_check_off(),
                "ACTUAL_IMPL_CHECK" => !ctx.impl_check_off(),
                "ACTUAL_RULES_BRIEF_READS" => !ctx.brief_off(true),
                "ACTUAL_RULES_BRIEF_WRITES" => !ctx.brief_off(false),
                "ACTUAL_RULES_BRIEF" | "ACTUAL_RULES_BRIEF_NOTICE" => {
                    !ctx.brief_off(true) || !ctx.brief_off(false)
                }
                "ACTUAL_PRINT_MODE" => ctx.print_mode(),
                "ACTUAL_OVERRIDE_DIALOG" | "ACTUAL_CODEX_PICKER" => {
                    !ctx.unattended()
                        && if ctx.host == HookHostName::Codex {
                            ctx.var("ACTUAL_OVERRIDE_DIALOG").as_deref() != Some("off")
                        } else {
                            ctx.switch_on(
                                "ACTUAL_OVERRIDE_DIALOG",
                                "CLAUDE_PLUGIN_OPTION_OVERRIDEDIALOG",
                            )
                        }
                }
                "ACTUAL_GATE_RANK" | "ACTUAL_ADR_REFRESH" => true,
                _ => return None,
            })
        },
        off,
    )
    .join("\n");
    if !notes.is_empty() {
        let marker = envelope["session_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .and_then(|id| {
                let dir = crate::config::paths::config_dir()
                    .ok()?
                    .join("switch-warnings");
                std::fs::create_dir_all(&dir).ok()?;
                let lock = brief_ledger::lock(&dir, Duration::from_millis(250))?;
                let path = dir.join(format!("{}.json", governance_session::content_digest(id)));
                Some((path, lock))
            });
        if !marker.as_ref().is_some_and(|(path, _)| path.exists()) {
            append(&mut value["systemMessage"], &notes);
            value["hookSpecificOutput"]["hookEventName"] = json!("SessionStart");
            append(
                &mut value["hookSpecificOutput"]["additionalContext"],
                &notes,
            );
            delivery.switch_warning = marker;
        }
    }
    #[cfg(feature = "telemetry")]
    if !off && !ctx.neutral && envelope["source"].as_str() == Some("startup") && !ctx.print_mode() {
        if let Some(notice) = crate::telemetry::notice::pending() {
            append(&mut value["systemMessage"], &notice.text);
            delivery.notice = Some(notice);
        }
    }
    (!value.as_object()?.is_empty()).then(|| delivery.map(|value| value.to_string()))
}

fn session_start(ctx: &Ctx, raw: &str, envelope: &Value) -> Option<String> {
    if ctx.hooks_off() {
        return None;
    }
    let source = envelope["source"].as_str().unwrap_or_default();
    let agent = match ctx.host {
        HookHostName::ClaudeCode => "claude",
        HookHostName::Codex => "codex",
    };
    if source == "startup" && !ctx.neutral {
        run_self(
            &["update", "--auto", "--agent", agent, "--budget", "20"],
            Duration::from_secs(22),
        );
    }
    let refresh = ctx.refresh(Tier::Turn);
    let notice_due = matches!(source, "startup" | "resume") && !ctx.neutral;
    let plugin_notice = || {
        notice_due
            .then(|| {
                run_self(
                    &["plugin", "notice", "--agent", agent],
                    Duration::from_secs(3),
                )
            })
            .flatten()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    };
    let join = |parts: Vec<Option<String>>| {
        let parts: Vec<String> = parts.into_iter().flatten().collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    };

    let root = ctx.repo_root();
    let dir = ctx.rules_dir(&root);
    let count = rule_files(&dir);
    if count == 0 {
        let news = join(vec![refresh.news(true), plugin_notice()]);
        let notice = refresh
            .root
            .as_deref()
            .map(docs_adr_files)
            .filter(|files| *files > 0)
            .map(|files| {
                docs_adr_notice(
                    files,
                    ctx.var("ACTUAL_ADR_REFRESH").as_deref() == Some("off"),
                )
            });
        let text = join(vec![notice, news])?;
        return Some(context_reply("SessionStart", &text));
    }
    let notice = plugin_notice();
    if matches!(source, "compact" | "clear") {
        let flag = match ctx.host {
            HookHostName::ClaudeCode => "--claude-session-start",
            HookHostName::Codex => "--codex-session-start",
        };
        let argv = [
            "rules",
            "brief",
            flag,
            "--repo",
            &root.display().to_string(),
            "--rules-dir",
            &dir.display().to_string(),
        ]
        .map(String::from);
        if let Some(Command::Rules(rules)) = parse(&argv) {
            if let RulesAction::Brief(args) = rules.action {
                rules_brief::session_start(raw, &args);
            }
        }
    }
    let both_off = ctx.plan_check_off() && ctx.impl_check_off();
    let shown = (ctx.host == HookHostName::Codex && notice_due && !both_off).then(|| {
        let adrs = if count == 1 { "ADR" } else { "ADRs" };
        format!("Actual AI checks this repository's changes against its {count} {adrs}.")
    });
    let plan_clause = match ctx.host {
        HookHostName::ClaudeCode => "your implementation plan when you exit plan mode",
        HookHostName::Codex => "the plan a Plan-mode turn proposes, when that turn ends",
    };
    let diff_clause = "your accumulated diff at the end of each turn";
    let dir_text = dir.display();
    let message = if both_off {
        format!("Actual governance is configured for this repository ({count} rule file(s) in {dir_text}), but its plan and implementation checks are switched off. Set ACTUAL_HOOKS=off to disable every Actual hook.")
    } else {
        let (lead, checked) = if ctx.plan_check_off() {
            ("Actual governance is active", diff_clause.to_string())
        } else if ctx.impl_check_off() {
            ("Actual governance is active", plan_clause.to_string())
        } else {
            (
                "Actual plan- and implementation-stage governance is active",
                format!("{plan_clause}, and against {diff_clause}"),
            )
        };
        let mut message = format!("{lead}: {count} rule file(s) in {dir_text} will be checked against {checked}. Set ACTUAL_HOOKS=off to disable.");
        // The plan check leaves out decisions written for languages the plan
        // doesn't touch: those its Languages: line names, with the languages
        // of the paths it names.
        if !ctx.plan_check_off() {
            message.push(' ');
            message.push_str(&plan_languages_ask());
        }
        message
    };
    let text = join(vec![Some(message), refresh.news(true), notice]).unwrap_or_default();
    let mut reply =
        json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}});
    if let Some(shown) = shown {
        reply["systemMessage"] = json!(shown);
    }
    Some(reply.to_string())
}

/// The session-start sentence that asks the agent to end each plan with its
/// Languages: line, in the plan check's own language names.
fn plan_languages_ask() -> String {
    format!(
        "Make the last line of every implementation plan you present, inside the plan and \
         outside any code block, read Languages: [...], naming the languages of the files the \
         plan will create or edit, by file extension, from: {}. Leave out files whose language \
         isn't on the list. A single .html file with inline CSS and JavaScript is just html.",
        crate::rules::scope::language::NAMES.join(", ")
    )
}

/// The decision files under `docs/adr/`, three folders deep, leaving out
/// drafts, READMEs, indexes and templates.
fn docs_adr_files(root: &Path) -> usize {
    fn walk(dir: &Path, depth: usize, top: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let mut n = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth < 2 && path != top.join("drafts") {
                    n += walk(&path, depth + 1, top);
                }
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if name.ends_with(".md")
                && name != "readme.md"
                && name != "index.md"
                && !name.ends_with("template.md")
            {
                n += 1;
            }
        }
        n
    }
    let top = root.join("docs/adr");
    walk(&top, 0, &top)
}

fn docs_adr_notice(files: usize, refresh_off: bool) -> String {
    let mut text = format!(
        "This repository keeps {files} decision file(s) under docs/adr/, but .actual/rules/ holds no rule files, so no plan or diff is checked against those decisions.\nSigned out, a file gets a rule file once it is accepted and `actual adr check`\npasses it, and that check names what each file still needs. Signed in, the\nCLI adds this repository to Actual AI by itself if it isn't there yet and\nshares those decisions with the user's team, and the checks then follow them;\nnobody needs to connect anything. Mention this to the user once, at a natural pause, and change none of\nthose files without their yes."
    );
    if refresh_off {
        text.push_str("\n\nACTUAL_ADR_REFRESH=off keeps this plugin's hooks from writing rule files;\n`actual adr refresh` writes them when it is run by hand.");
    }
    text
}

// ── Turn start ───────────────────────────────────────────────────────────

fn turn_start(ctx: &Ctx, raw: &str) -> Option<String> {
    if ctx.hooks_off() {
        return None;
    }
    let refresh = ctx.refresh(Tier::Turn);
    let news = || {
        refresh
            .news(false)
            .map(|news| context_reply("UserPromptSubmit", &news))
    };
    let Some((root, dir)) = governed(ctx) else {
        return news();
    };
    // Records where the turn starts. On Codex it also hands back a typed
    // override or a pending verdict; Claude Code's mod does that itself.
    let reply = impl_check(ctx, raw, &root, &dir, Vec::new());
    if ctx.host == HookHostName::Codex {
        if let Some(reply) = reply {
            refresh.keep_news();
            return Some(reply);
        }
    }
    news()
}

// ── Rule brief ───────────────────────────────────────────────────────────

/// Whether an older Claude Code mod (the plugin's `register.js`) briefs
/// this event itself, so a newer CLI under an older plugin does not
/// brief twice. After a read it marks the envelope; before an edit it sets
/// `ACTUAL_SKILL_MOD_SESSION` to its session, which is compared rather than
/// tested, since a `claude` started inside a session inherits it.
pub(super) fn mod_briefs(read: bool, envelope: &Value, ctx: &Ctx) -> bool {
    if read {
        return envelope["actual_rules_brief_by_mod"] == true;
    }
    ctx.var("ACTUAL_SKILL_MOD_SESSION")
        .is_some_and(|session| envelope["session_id"] == session.as_str())
}

fn brief(ctx: &Ctx, raw: &str, envelope: &Value, read: bool) -> Option<Delivery<String>> {
    ctx.refresh(Tier::Tool).keep_news();
    if ctx.brief_off(read) {
        return None;
    }
    if ctx.host == HookHostName::ClaudeCode && mod_briefs(read, envelope, ctx) {
        return None;
    }
    let root = ctx.repo_root();
    let dir = ctx.rules_dir(&root);
    let mut argv: Vec<String> = ["rules", "brief"].map(String::from).to_vec();
    argv.push(hook_flag(ctx));
    // Each limit is its ACTUAL_* variable, else on Claude Code its /plugin
    // row, else the command's own default; the session budget defaults to
    // 48000 characters, about 2.5 times what an ordinary session uses.
    let setting = |var: &str, row: &str, number: fn(&str) -> bool| {
        ctx.var(var)
            .or_else(|| ctx.var(row))
            .map(|v| v.strip_suffix(".0").unwrap_or(&v).to_string())
            .filter(|v| number(v))
    };
    let count = |v: &str| v.chars().all(|c| c.is_ascii_digit());
    let cap = setting(
        "ACTUAL_RULES_BRIEF_MAX_SESSION_CHARS",
        "CLAUDE_PLUGIN_OPTION_MAXSESSIONCHARS",
        count,
    )
    .unwrap_or_else(|| "48000".into());
    argv.extend(["--max-session-chars".into(), cap]);
    for (var, row, flag) in [
        (
            "ACTUAL_RULES_BRIEF_LIMIT",
            "CLAUDE_PLUGIN_OPTION_LIMIT",
            "--limit",
        ),
        (
            "ACTUAL_RULES_BRIEF_RULES_PER_DECISION",
            "CLAUDE_PLUGIN_OPTION_RULESPERDECISION",
            "--rules-per-decision",
        ),
        (
            "ACTUAL_RULES_BRIEF_MAX_CHARS",
            "CLAUDE_PLUGIN_OPTION_MAXCHARS",
            "--max-chars",
        ),
    ] {
        if let Some(value) = setting(var, row, count) {
            argv.extend([flag.into(), value]);
        }
    }
    if let Some(score) = setting(
        "ACTUAL_RULES_BRIEF_MIN_SCORE",
        "CLAUDE_PLUGIN_OPTION_MINSCORE",
        |v| v.parse::<f64>().is_ok_and(|s| (0.0..=1.0).contains(&s)),
    ) {
        argv.extend(["--min-score".into(), score]);
    }
    if ctx.var("ACTUAL_RULES_BRIEF_NOTICE").as_deref() == Some("off") {
        argv.push("--no-brief-notice".into());
    }
    argv.extend([
        "--repo".into(),
        root.display().to_string(),
        "--rules-dir".into(),
        dir.display().to_string(),
    ]);
    let Some(Command::Rules(rules)) = parse(&argv) else {
        return None;
    };
    let RulesAction::Brief(args) = rules.action else {
        return None;
    };
    rules_brief::tool_hook_reply(raw, &args, ctx.host == HookHostName::ClaudeCode)
        .map(|(line, briefs)| Delivery::with_briefs(line, briefs))
}

// ── Plans ────────────────────────────────────────────────────────────────

/// Claude Code's plan gate, on `ExitPlanMode`: a deny with the host's
/// override command, or a notice; never an approval.
fn plan_gate(ctx: &Ctx, raw: &str, override_command: Option<&str>) -> Option<String> {
    if ctx.plan_check_off() {
        return None;
    }
    ctx.refresh(Tier::Turn).keep_news();
    let (root, dir) = governed(ctx)?;
    let verdict = plan_check(ctx, raw, &root, &dir, rank_flag(ctx))?;
    let value: Value = serde_json::from_str(&verdict).ok()?;
    let decision = value.pointer("/hookSpecificOutput/permissionDecision");
    if decision == Some(&json!("deny")) {
        return Some(show_override_command(&verdict, override_command));
    }
    (decision.is_none() && value.get("systemMessage").is_some()).then_some(verdict)
}

/// Claude Code's plan dialog, answered for an agent nobody is watching. The
/// plan gate ran first, on `PreToolUse`, so a plan that reaches the dialog
/// was passed or could not be checked.
fn plan_approval(ctx: &Ctx, envelope: &Value) -> Option<String> {
    ctx.refresh(Tier::Turn).keep_news();
    if !ctx.unattended() || ctx.hooks_off() {
        return None;
    }
    let input = envelope
        .get("tool_input")
        .filter(|input| input.is_object())?;
    Some(
        json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest",
            "decision": {"behavior": "allow", "updatedInput": input}}})
        .to_string(),
    )
}

// ── Turn end ─────────────────────────────────────────────────────────────

/// Claude Code's `Stop` gate. `impl-check --claude-hook` answers in the
/// `PreToolUse` shape its plan gate shares; this turns a deny into a `Stop`
/// block, or into context when it only asks which ADRs shaped the turn and
/// Claude Code can take context here.
fn claude_turn_end(
    ctx: &Ctx,
    raw: &str,
    envelope: &Value,
    override_command: Option<&str>,
) -> Option<String> {
    if ctx.impl_check_off() {
        return None;
    }
    ctx.refresh(Tier::Turn).keep_news();
    let (root, dir) = governed(ctx)?;
    let verdict = impl_check(ctx, raw, &root, &dir, rank_flag(ctx))?;
    stop_reply(&verdict, envelope, override_command, ctx.print_mode())
}

/// `impl-check --claude-hook`'s verdict in `Stop`'s shape: a deny holds the
/// turn, a bare notice is shown, and anything else is silence.
fn stop_reply(
    verdict: &str,
    envelope: &Value,
    override_command: Option<&str>,
    print_mode: bool,
) -> Option<String> {
    let value: Value = serde_json::from_str(verdict).ok()?;
    let message = value["systemMessage"].as_str().filter(|m| !m.is_empty());
    let output = &value["hookSpecificOutput"];
    if output["permissionDecision"] != "deny" {
        let message = message.filter(|_| output.get("permissionDecision").is_none())?;
        return Some(json!({ "systemMessage": message }).to_string());
    }
    let Some(reason) = output["permissionDecisionReason"]
        .as_str()
        .filter(|r| !r.is_empty())
    else {
        return Some(json!({"decision": "block", "reason": "Actual implementation governance denied this diff, but the verdict reason could not be read. Revise the diff so it conforms to .actual/rules/."}).to_string());
    };
    let mut reason = show_override_command(reason, override_command);
    if reason.contains("Which of these ADRs did you use this turn?") && print_mode {
        let note = if reason.contains("After fixing the above, answer with one command") {
            LAST_MESSAGE_NOTE_ON_BLOCK
        } else {
            LAST_MESSAGE_NOTE
        };
        reason = format!("{reason}\n\n{note}");
    }
    let asks_only = reason.starts_with("Nothing for you to do:")
        || reason.starts_with("Which of these ADRs did you use this turn?");
    let mut reply = if asks_only && envelope.get("prompt_id").is_some() {
        json!({"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": reason}})
    } else {
        json!({"decision": "block", "reason": reason})
    };
    if let Some(message) = message {
        reply["systemMessage"] = json!(message);
    }
    Some(reply.to_string())
}

/// Codex's `Stop`: the plan gate for a Plan-mode turn, the implementation
/// gate for any other, then the session's summary line when the turn isn't
/// held. Each gate answers only for its own kind of turn.
fn codex_turn_end(ctx: &Ctx, raw: &str) -> Option<String> {
    if ctx.hooks_off() {
        return None;
    }
    let refresh = ctx.refresh(Tier::Turn);
    refresh.keep_news();
    let (root, dir) = governed(ctx)?;
    let flags = || [ask_flags(ctx), rank_flag(ctx)].concat();
    let plan = (!ctx.plan_check_off())
        .then(|| plan_check(ctx, raw, &root, &dir, flags()))
        .flatten();
    // Also after a Plan-mode turn the plan gate answered: the impl gate then
    // only records the working tree the turn ends on, which tells the next
    // turn which files changed outside the agent in between.
    let implementation = (!ctx.impl_check_off())
        .then(|| impl_check(ctx, raw, &root, &dir, flags()))
        .flatten();
    let gate = plan.or(implementation);
    let gate: Option<Value> = gate.and_then(|text| serde_json::from_str(&text).ok());
    if gate
        .as_ref()
        .is_some_and(|reply| reply.get("decision").is_some() || reply.get("continue").is_some())
    {
        return gate.map(|reply| reply.to_string());
    }
    let summary = (!(ctx.brief_off(true) && ctx.brief_off(false)))
        .then(|| {
            let argv = [
                "session",
                "summary",
                "--codex-hook",
                "--repo",
                &root.display().to_string(),
                "--rules-dir",
                &dir.display().to_string(),
            ]
            .map(String::from);
            match parse(&argv)? {
                Command::Session(session) => {
                    let crate::cli::args::SessionAction::Summary(args) = session.action;
                    session_summary::hook_line(raw, &args)
                }
                _ => None,
            }
        })
        .flatten();
    let notice = gate
        .as_ref()
        .and_then(|reply| reply["systemMessage"].as_str().map(str::to_string));
    let line = [notice, summary]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    (!line.is_empty()).then(|| session_summary::codex_reply(&line))
}

/// Codex's answer to a gate's picker, after `request_user_input`.
fn gate_answer(ctx: &Ctx, raw: &str) -> Option<String> {
    if ctx.hooks_off() {
        return None;
    }
    ctx.refresh(Tier::Tool).keep_news();
    if !raw.contains("actual_choice_") && !raw.contains("actual_reason_") {
        return None;
    }
    let (root, dir) = governed(ctx)?;
    impl_check(ctx, raw, &root, &dir, Vec::new())
}

// ── Session end ──────────────────────────────────────────────────────────

fn session_end(ctx: &Ctx, raw: &str) -> Option<String> {
    if ctx.hooks_off() || governed(ctx).is_none() {
        return None;
    }
    #[cfg(feature = "telemetry")]
    crate::cli::commands::session_end::report(raw);
    #[cfg(not(feature = "telemetry"))]
    let _ = raw;
    None
}

// ── Recording which ADRs shaped a turn ───────────────────────────────────

/// Let the agent run `actual rules report-use` for its own session and
/// repository without a permission prompt, when a gate asked it to. Anything
/// else in the command, or any doubt about it, is left to the host's own
/// permission flow.
fn report_use_allow(ctx: &Ctx, envelope: &Value) -> Option<String> {
    if ctx.hooks_off() {
        return None;
    }
    ctx.refresh(Tier::Tool).keep_news();
    if !report_use_allowed(ctx, envelope) {
        return None;
    }
    Some(match ctx.host {
        HookHostName::Codex => {
            json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow"}}})
        }
        HookHostName::ClaudeCode => json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "permissionDecisionReason": "Actual: the agent is recording which ADRs shaped this turn (actual rules report-use)."
        }}),
    }
    .to_string())
}

fn report_use_allowed(ctx: &Ctx, envelope: &Value) -> bool {
    if envelope.to_string().len() > 8192 || envelope["tool_name"] != "Bash" {
        return false;
    }
    if ctx.host == HookHostName::Codex {
        if envelope["hook_event_name"] != "PermissionRequest" {
            return false;
        }
        // Codex asks again for network access under the same command.
        if envelope["tool_input"]["description"]
            .as_str()
            .is_some_and(|d| d.starts_with("network-access "))
        {
            return false;
        }
    }
    let Some(command) = envelope["tool_input"]["command"].as_str() else {
        return false;
    };
    if command.contains('\\') {
        return false;
    }
    let cli = crate::cli::commands::adr_report::cli_word();
    let Some(rest) = ["actual", cli.as_str()]
        .iter()
        .find_map(|word| command.strip_prefix(&format!("{word} rules report-use ")))
    else {
        return false;
    };
    let Some(words) = split_words(rest) else {
        return false;
    };
    let (mut session, mut turn, mut repo, mut rules) = (None, None, None, None);
    let mut i = 0;
    while i < words.len() {
        let flag = words[i].as_str();
        if flag == "--none" {
            i += 1;
            continue;
        }
        let Some(value) = words
            .get(i + 1)
            .filter(|w| !w.is_empty() && !w.starts_with('-'))
        else {
            return false;
        };
        let slot = match flag {
            "--claude-session" => &mut session,
            "--turn" => &mut turn,
            "--repo" => &mut repo,
            "--rules-dir" => &mut rules,
            "--claim" | "--plan-claim" => {
                i += 2;
                continue;
            }
            _ => return false,
        };
        if slot.replace(value.clone()).is_some() {
            return false;
        }
        i += 2;
    }
    let (Some(session), Some(_), Some(repo)) = (session, turn, repo) else {
        return false;
    };
    if envelope["session_id"] != session.as_str() {
        return false;
    }
    let plain = |path: &str| path.starts_with('/') && !path.split('/').any(|part| part == "..");
    let canonical = |path: &str| Path::new(path).canonicalize().ok();
    let Some(root) = ctx.repo_root().canonicalize().ok() else {
        return false;
    };
    if !plain(&repo) || canonical(&repo).as_ref() != Some(&root) {
        return false;
    }
    if let Some(rules) = rules {
        if !plain(&rules) || !canonical(&rules).is_some_and(|dir| dir.starts_with(&root)) {
            return false;
        }
    }
    rule_files(&ctx.rules_dir(&root)) > 0
}

/// The command's words: plain ones, and single-quoted paths after `--repo`
/// or `--rules-dir`, separated by single spaces. Anything a shell could read
/// another way is refused.
fn split_words(text: &str) -> Option<Vec<String>> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._/:=@+,-".contains(c);
    let mut words: Vec<String> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let word = if let Some(quoted) = rest.strip_prefix('\'') {
            if !matches!(
                words.last().map(String::as_str),
                Some("--repo" | "--rules-dir")
            ) {
                return None;
            }
            let end = quoted.find('\'')?;
            rest = &quoted[end + 1..];
            quoted[..end].to_string()
        } else {
            let end = rest.find(|c| !plain(c)).unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            let word = rest[..end].to_string();
            rest = &rest[end..];
            word
        };
        words.push(word);
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix(' ').filter(|r| !r.is_empty())?;
    }
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_the_closing_sentence_names_the_hosts_override_command() {
        let reason = "Rule says use `/override hooks` here. Tell the user they can type `/override R-1 because` or `/override all` (see `actual check-override --help`). Then stop.";
        assert_eq!(
            show_override_command(reason, Some("/actual:override")),
            "Rule says use `/override hooks` here. Tell the user they can type `/actual:override R-1 because` or `/actual:override all` (see `actual check-override --help`). Then stop."
        );
        assert_eq!(show_override_command(reason, None), reason);
    }

    /// A deny holds the turn and never reads as a pass; only the ADR question
    /// goes as context, where Claude Code takes context at `Stop`.
    #[test]
    fn test_stop_reply_holds_the_turn_on_a_deny() {
        let deny = |reason: &str| {
            json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                "permissionDecision": "deny", "permissionDecisionReason": reason},
                "systemMessage": "1 conflict"})
            .to_string()
        };
        let stop = json!({"hook_event_name": "Stop"});
        let with_prompt = json!({"hook_event_name": "Stop", "prompt_id": "p"});
        let parse =
            |reply: Option<String>| -> Value { serde_json::from_str(&reply.unwrap()).unwrap() };

        let conflict = "R-1 is broken. Tell the user they can type `/override R-1 why` (see `actual check-override --help`).";
        let reply = parse(stop_reply(
            &deny(conflict),
            &with_prompt,
            Some("/actual:override"),
            false,
        ));
        assert_eq!(reply["decision"], "block");
        assert_eq!(reply["systemMessage"], "1 conflict");
        assert!(reply["reason"]
            .as_str()
            .unwrap()
            .contains("`/actual:override R-1 why`"));

        let question = "Which of these ADRs did you use this turn? Run actual rules report-use.";
        let reply = parse(stop_reply(&deny(question), &with_prompt, None, false));
        assert_eq!(reply["hookSpecificOutput"]["additionalContext"], question);
        assert!(reply.get("decision").is_none());
        let reply = parse(stop_reply(&deny(question), &stop, None, true));
        assert_eq!(
            reply["decision"], "block",
            "a Claude Code without prompt_id takes no Stop context"
        );
        assert!(reply["reason"]
            .as_str()
            .unwrap()
            .ends_with(LAST_MESSAGE_NOTE));

        let unreadable = json!({"hookSpecificOutput": {"permissionDecision": "deny"}}).to_string();
        assert_eq!(
            parse(stop_reply(&unreadable, &stop, None, false))["decision"],
            "block"
        );

        let notice = json!({"systemMessage": "Checked 3 files."}).to_string();
        assert_eq!(
            parse(stop_reply(&notice, &stop, None, false)),
            json!({"systemMessage": "Checked 3 files."})
        );
        let allow =
            json!({"hookSpecificOutput": {"permissionDecision": "allow"}, "systemMessage": "ok"});
        assert_eq!(stop_reply(&allow.to_string(), &stop, None, false), None);
        assert_eq!(stop_reply("not json", &stop, None, false), None);
    }

    /// While the plan check is on, the session start asks the agent for its
    /// plans' Languages: line, on both hosts; with it off, it doesn't.
    #[test]
    fn test_session_start_asks_for_the_plans_languages_while_the_plan_check_is_on() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".actual/rules")).unwrap();
        std::fs::write(root.join(".actual/rules/a.md"), "# A\n").unwrap();
        let context = |host: HookHostName, plan_check: Option<&'static str>| {
            let var = move |name: &str| match name {
                "ACTUAL_ADR_REFRESH" => Some("off".to_string()),
                "ACTUAL_PLAN_CHECK" => plan_check.map(str::to_string),
                _ => None,
            };
            let mut ctx = Ctx::new(host, &var, root.clone());
            ctx.neutral = true;
            let reply = session_start(&ctx, "{}", &json!({"source": "compact"})).unwrap();
            let value: Value = serde_json::from_str(&reply).unwrap();
            value["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let ask = "Make the last line of every implementation plan you present, inside the plan \
                   and outside any code block, read Languages: [...]";
        for host in [HookHostName::ClaudeCode, HookHostName::Codex] {
            let on = context(host, None);
            assert!(on.contains(ask), "{on}");
            assert!(on.contains("from: typescript, javascript, python,"), "{on}");
            assert!(!context(host, Some("off")).contains("Languages:"));
        }
    }

    /// The allow runs a command with no prompt, so only the agent's own
    /// answer for its own session and repository gets one.
    #[test]
    fn test_report_use_is_allowed_only_for_this_session_and_repository() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".actual/rules")).unwrap();
        std::fs::write(root.join(".actual/rules/a.md"), "# A\n").unwrap();
        let other = tempfile::tempdir().unwrap();
        let var = |_: &str| None;
        let r = root.display();
        let o = other.path().display();
        let allowed = |host: HookHostName, event: &str, command: &str| {
            let ctx = Ctx::new(host, &var, root.clone());
            report_use_allowed(
                &ctx,
                &json!({"session_id": "s1", "hook_event_name": event, "tool_name": "Bash",
                    "tool_input": {"command": command}}),
            )
        };
        let claude = |command: &str| allowed(HookHostName::ClaudeCode, "PreToolUse", command);
        let good = format!(
            "actual rules report-use --claude-session s1 --turn t1 --repo '{r}' --claim R-1"
        );
        assert!(claude(&good));
        assert!(claude(&format!(
            "actual rules report-use --claude-session s1 --turn t1 --repo {r} --rules-dir {r}/.actual/rules --none"
        )));
        assert!(allowed(HookHostName::Codex, "PermissionRequest", &good));
        assert!(!allowed(HookHostName::Codex, "PreToolUse", &good));
        // The CLI by its full path, as the question names it.
        let me = std::env::current_exe().unwrap();
        assert!(claude(&good.replacen("actual", &me.to_string_lossy(), 1)));
        assert!(!claude(&good.replacen("actual", "/tmp/actual", 1)));
        for refused in [
            good.replace("s1", "s2"),
            good.replace(&r.to_string(), &o.to_string()),
            format!("{good} && rm -rf ~"),
            good.replace("--turn t1 ", ""),
            format!("{good} --repo {r}"),
            format!("{good} --force"),
            format!("actual rules report-use --claude-session s1 --turn t1 --repo {r}/.actual/.. --none"),
            format!("actual rules report-use --claude-session s1 --turn t1 --repo {r} --rules-dir {o} --none"),
        ] {
            assert!(!claude(&refused), "allowed: {refused}");
        }
        std::fs::remove_file(root.join(".actual/rules/a.md")).unwrap();
        assert!(!claude(&good), "a repository without rules asks");
    }

    #[test]
    fn test_split_words_refuses_what_a_shell_could_read_differently() {
        assert_eq!(
            split_words("--repo '/a b' --none").unwrap(),
            ["--repo", "/a b", "--none"]
        );
        assert!(
            split_words("--claim 'x'").is_none(),
            "quotes only after a path flag"
        );
        assert!(split_words("--none;rm").is_none());
        assert!(split_words("--none  --none").is_none());
        assert!(split_words("--none ").is_none());
        assert!(split_words("$(id)").is_none());
    }
}
