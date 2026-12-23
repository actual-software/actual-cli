//! An agent overriding a rule that blocks its own changes.
//!
//! Where nobody approves the agent's actions one by one (Claude Code on
//! `auto` or `bypassPermissions`, Codex on automatic review or with approvals
//! off), the turn-end check lets the agent override instead of stopping for a
//! person. Everywhere else, and at the plan check, only a person can.
//!
//! **How.** The agent ends its message with `Override <rule>: <reason>`, and
//! the next turn-end check reads it from the hook's own
//! `last_assistant_message`. There is no command for it, the user sees the
//! line in the conversation, and it names only a rule that check is blocking.
//!
//! **What it lasts for.** The rule is still judged, on every changed file but
//! the one it was overridden in, and only while the agent may override. That
//! file is left out for the rest of the turn, and after that while its change
//! stays as it was. So a break of the same rule in another file blocks, and
//! switching to a mode that asks, or turning agent overrides off, brings the
//! first block back.
//!
//! **What it isn't.** A hook run is JSON on stdin, so an agent that forges a
//! whole `Stop` envelope from its shell is told apart only by the markers
//! other agents set there. Claude Code's settings hooks carry the same marker
//! as its shell, so there the notice, repeated at every check of the turn, is
//! what tells the user.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::check_engine::other_agents_shell;
use super::codex_rollout::TurnFacts;
use super::conflict_copy::{self, Conflict};
use super::governance_session::{self, AgentOverride, GovernanceSession, Location};
use super::hook_host::HookHost;
use super::impl_check::file_digests;
use super::impl_check_hook::HookEnvelope;
use super::strict_mode;
use crate::config::types::AgentOverrides;
use crate::rules::check::RuleForJudging;
use crate::rules::scope::diff_sections;

/// The variable that wins over `hooks.agent_overrides`.
pub const VARIABLE: &str = "ACTUAL_AGENT_OVERRIDES";

/// What the agent ends its override with, so the user reads it even where a
/// host shows no hook notice (`claude -p`, `codex exec`).
const NOT_APPROVED: &str = "(my decision, not approved by you)";

/// Longest reason kept and shown.
const REASON_MAX: usize = 300;

/// The most files the notice names for one override.
const FILES_SHOWN: usize = 3;

/// The setting in force, and what sets it.
pub(super) fn setting() -> (AgentOverrides, &'static str) {
    let config = || {
        crate::config::paths::load()
            .map(|config| config.hooks.and_then(|hooks| hooks.agent_overrides))
    };
    in_force(strict_mode::on(), std::env::var(VARIABLE).ok(), config)
}

/// Strict mode wins, then the `variable`, then the `config`. A value or a config
/// that can't be read leaves the decision to a person.
fn in_force<E>(
    strict: bool,
    variable: Option<String>,
    config: impl FnOnce() -> Result<Option<AgentOverrides>, E>,
) -> (AgentOverrides, &'static str) {
    if strict {
        return (AgentOverrides::Never, "strict mode is on");
    }
    if let Some(value) = variable.filter(|value| !value.is_empty()) {
        let value = value.parse().unwrap_or(AgentOverrides::Never);
        return (value, "set by ACTUAL_AGENT_OVERRIDES");
    }
    match config() {
        Ok(Some(value)) => (value, "set in your config"),
        Ok(None) => (AgentOverrides::default(), "the default"),
        Err(_) => (AgentOverrides::Never, "your config can't be read"),
    }
}

/// Whether the agent whose turn `envelope` ends may override now.
pub(super) fn allowed(host: HookHost, envelope: &HookEnvelope, facts: &TurnFacts) -> bool {
    // Without the agent's last message there is nowhere to read an override
    // from, as with a host that answers through the neutral hook.
    envelope.last_assistant_message.is_some()
        && envelope.agent_id.as_deref().is_none_or(str::is_empty)
        && other_agents_shell(host).is_none()
        && match setting().0 {
            AgentOverrides::Always => true,
            AgentOverrides::Never => false,
            AgentOverrides::Auto => runs_unasked(host, envelope.permission_mode.as_deref(), facts),
        }
}

/// Whether the session's mode has nobody approving the agent's actions. Codex
/// reports automatic review as `default`, the same as asking the user, and
/// only its rollout tells them apart. An unknown mode asks.
fn runs_unasked(host: HookHost, mode: Option<&str>, facts: &TurnFacts) -> bool {
    match host {
        HookHost::Claude => matches!(mode, Some("auto" | "bypassPermissions")),
        HookHost::Codex => mode == Some("bypassPermissions") || facts.auto_review,
    }
}

/// The mode as the record names it.
fn mode_name(envelope: &HookEnvelope, facts: &TurnFacts) -> Option<String> {
    if facts.auto_review {
        return Some("auto_review".to_string());
    }
    envelope
        .permission_mode
        .as_deref()
        .map(|mode| conflict_copy::display(mode, 40))
}

/// What the agent's last message overrides: each rule's key and reason, and
/// why a line that tried to override didn't count.
#[derive(Debug, Default, PartialEq, Eq)]
struct Lines {
    accepted: Vec<(String, String)>,
    refused: Vec<String>,
}

/// Read the `Override <rule>: <reason>` lines in `message` against the rules
/// the check is `blocking`. One that names a rule already `overridden` this
/// turn repeats a line that counted, so it is let be. A line inside a code fence, a quote or an indent
/// is something the agent shows, not something it says.
fn read_lines(message: &str, blocking: &BTreeSet<String>, overridden: &BTreeSet<String>) -> Lines {
    let mut lines = Lines::default();
    let mut fence: Option<&str> = None;
    for line in message.lines() {
        let marker = ["```", "~~~"]
            .into_iter()
            .find(|marker| line.trim_start().starts_with(marker));
        match (fence, marker) {
            (None, Some(marker)) => {
                fence = Some(marker);
                continue;
            }
            (Some(open), Some(marker)) if open == marker => {
                fence = None;
                continue;
            }
            (Some(_), _) => continue,
            (None, None) => {}
        }
        let Some((target, reason)) = override_line(line) else {
            continue;
        };
        let named =
            |key: &&String| **key == target || key.rsplit("::").next() == Some(target.as_str());
        let matches: Vec<&String> = blocking.iter().filter(named).collect();
        if matches.is_empty() && overridden.iter().any(|key| named(&key)) {
            continue;
        }
        let shown = conflict_copy::display(&target, 120);
        let refusal = match matches[..] {
            _ if target.eq_ignore_ascii_case("all") => {
                "`Override all` doesn't count: name each rule on its own line.".to_string()
            }
            [] => format!("`{shown}` isn't a rule this check is blocking."),
            [key] if reason.is_empty() => format!("The override of `{key}` gave no reason."),
            [key] => {
                lines.accepted.retain(|(known, _)| known != key);
                lines.accepted.push((key.clone(), reason));
                continue;
            }
            _ => format!("`{shown}` names more than one blocking rule: use its full name."),
        };
        lines.refused.push(refusal);
    }
    lines
}

/// The rule and the reason of one override line, or `None` for any other
/// line. The reason is empty when the agent gave none or left the placeholder.
fn override_line(line: &str) -> Option<(String, String)> {
    let line = line.replace("**", "");
    let line = line.trim_end();
    // The agent may write its overrides as a list.
    let line = match line.split_once(' ') {
        Some(("-" | "*", item)) => item,
        Some((number, item))
            if number
                .strip_suffix('.')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            item
        }
        _ => line,
    };
    let line = line.trim_matches('`');
    let (word, rest) = line.split_once(' ')?;
    if !word.eq_ignore_ascii_case("override") {
        return None;
    }
    // A full key holds `::`, so the target ends at a colon and a space, or at
    // a colon that ends the line.
    let (target, reason) = rest
        .split_once(": ")
        .or_else(|| Some((rest.strip_suffix(':')?, "")))?;
    let target = target.trim_matches('`');
    if target.is_empty() || target.contains(char::is_whitespace) {
        return None;
    }
    let reason = match reason.find("(my decision") {
        Some(at) => &reason[..at],
        None => reason,
    };
    let reason = conflict_copy::display(reason.trim(), REASON_MAX);
    let placeholder = reason.starts_with('<') && reason.ends_with('>');
    let reason = if placeholder { String::new() } else { reason };
    Some((target.to_string(), reason))
}

/// For each rule the agent overrode, the files that rule isn't judged on.
pub(super) type Covered = BTreeMap<String, BTreeSet<String>>;

/// What the agent overrode, while it may.
#[derive(Debug, Default)]
pub(super) struct Overriding {
    pub covered: Covered,
    /// Why any override line in its last message didn't count.
    pub refused: Vec<String>,
}

impl Overriding {
    /// Whether the agent overrode `key` in the file `location` names.
    pub fn covers(&self, key: &str, location: &Location) -> bool {
        self.covered
            .get(key)
            .is_some_and(|files| files.contains(&location.path))
    }
}

/// The turn a check ends: whose session, where, what the agent said and what
/// it changed.
pub(super) struct Turn<'a> {
    pub session_id: &'a str,
    pub root: &'a Path,
    pub rules_dir: &'a Path,
    pub envelope: &'a HookEnvelope,
    pub facts: &'a TurnFacts,
    pub diff: &'a str,
}

/// Record what the agent's last message overrides, and return everything it
/// has overridden that still stands. `session` is read again, so it holds what
/// was recorded.
pub(super) fn take(session: &mut GovernanceSession, turn: &Turn<'_>) -> Overriding {
    let now = file_digests(turn.diff);
    let message = turn.envelope.last_assistant_message.as_deref();
    let mode = mode_name(turn.envelope, turn.facts);
    let mut lines = read_lines(
        message.unwrap_or(""),
        &session.diff.blocking,
        &of_this_turn(session).map(|o| o.key.clone()).collect(),
    );
    for (key, reason) in std::mem::take(&mut lines.accepted) {
        let files = files(session, &key, &now);
        // The agent took the change back, or changed what was checked: if the
        // rule still blocks, it needs to know why the line didn't count.
        if files.is_empty() {
            lines.refused.push(format!(
                "`{key}` wasn't overridden, because the files changed since the check. If it \
                 still blocks, send the line again."
            ));
            continue;
        }
        let made = AgentOverride {
            files,
            key,
            reason,
            turn: session.turn,
        };
        super::check_engine::record_agent_override(
            turn.session_id,
            turn.root,
            turn.rules_dir,
            made,
            mode.as_deref(),
        );
    }
    // The agent may go on editing a file it overrode a rule in until its turn
    // ends, as when another rule still blocks.
    *session = governance_session::update(turn.session_id, turn.rules_dir, |session| {
        let this_turn = session.turn;
        for made in &mut session.agent_overrides {
            if made.turn == this_turn {
                for (file, digest) in &mut made.files {
                    if let Some(now) = now.get(file) {
                        digest.clone_from(now);
                    }
                }
            }
        }
    });
    Overriding {
        covered: covered(session, turn.diff),
        refused: lines.refused,
    }
}

/// The files an override of `key` covers: the one the check last found the
/// rule broken in, or when it found no place, those it judged the rule on that
/// haven't changed since.
fn files(
    session: &GovernanceSession,
    key: &str,
    now: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    match session.diff.locations.get(key) {
        Some(location) => now
            .get_key_value(&location.path)
            .map(|(file, digest)| (file.clone(), digest.clone()))
            .into_iter()
            .collect(),
        None => {
            let mut judged = session.diff.unplaced.get(key).cloned().unwrap_or_default();
            judged.retain(|file, digest| now.get(file) == Some(digest));
            judged
        }
    }
}

/// The files of `diff` each rule the agent overrode is not judged on: those
/// the override covers, while their part of the diff is as it was.
fn covered(session: &GovernanceSession, diff: &str) -> Covered {
    let sections = diff_sections(diff);
    let mut covered = Covered::new();
    for made in &session.agent_overrides {
        for (text, paths) in &sections {
            let digest = governance_session::content_digest(text);
            if paths
                .iter()
                .any(|path| made.files.get(path) == Some(&digest))
            {
                covered
                    .entry(made.key.clone())
                    .or_default()
                    .extend(paths.iter().cloned());
            }
        }
    }
    covered
}

/// Tie each rule the agent overrode to the changed files its override doesn't
/// cover, so the judge can't answer with the overridden one and a break of the
/// same rule elsewhere still blocks. Returns how many rules had no file left,
/// which are dropped.
pub(super) fn leave_out(rules: &mut Vec<RuleForJudging>, covered: &Covered, diff: &str) -> usize {
    let before = rules.len();
    rules.retain_mut(|rule| {
        let Some(files) = covered.get(&governance_session::key(&rule.doc_slug, &rule.rule_id))
        else {
            return true;
        };
        if rule.files.is_empty() {
            rule.files = file_digests(diff).into_keys().collect();
        }
        rule.files.retain(|file| !files.contains(file));
        rule.left_out.extend(files.iter().cloned());
        !rule.files.is_empty()
    });
    before - rules.len()
}

/// The overrides the agent made in the session's current turn.
fn of_this_turn(session: &GovernanceSession) -> impl Iterator<Item = &AgentOverride> {
    session
        .agent_overrides
        .iter()
        .filter(|made| made.turn == session.turn)
}

/// What the user is told about every override the agent made this turn, or
/// `None`. Repeated at each check of the turn rather than marked as told, so
/// one recorded where the user couldn't see it doesn't pass unsaid.
pub(super) fn notice(session: &GovernanceSession, rules_dir: &Path) -> Option<String> {
    let made: Vec<&AgentOverride> = of_this_turn(session).collect();
    if made.is_empty() {
        return None;
    }
    let keys: Vec<String> = made.iter().map(|o| o.key.clone()).collect();
    let conflicts = conflict_copy::from_keys(&keys, rules_dir, Path::new(""), &BTreeMap::new());
    let mut lines: Vec<String> = made
        .iter()
        .zip(&conflicts)
        .map(|(o, conflict)| {
            let names = o.files.keys().take(FILES_SHOWN);
            let names: Vec<String> = names.map(|f| conflict_copy::display_path(f)).collect();
            let names = names.join(", ");
            let more = match o.files.len().saturating_sub(FILES_SHOWN) {
                0 => String::new(),
                more => format!(" and {more} more"),
            };
            format!(
                "⚠ Your agent overrode {}, in {names}{more}. You didn't approve this. Its reason: {}",
                conflict_copy::exceptions(std::slice::from_ref(conflict)),
                o.reason,
            )
        })
        .collect();
    lines.push(
        "To undo it, ask your agent to follow the rule. To stop agents overriding rules, run \
         `actual strict on` in a terminal."
            .to_string(),
    );
    Some(lines.join("\n"))
}

/// What the agent reads after the conflicts when it may override: when it
/// should, and the line that does it. Never names `/override`, the user's own
/// command, which is also what tells the Claude Code plugin to ask the user.
pub(super) fn instructions(conflicts: &[Conflict], refused: &[String]) -> String {
    let lines: Vec<String> = conflicts
        .iter()
        .map(|conflict| {
            let unique = conflicts
                .iter()
                .filter(|other| other.rule_id == conflict.rule_id)
                .count()
                == 1;
            let name = if unique {
                &conflict.rule_id
            } else {
                &conflict.key
            };
            format!(
                "Override {}: <what following the rule would take, and why you didn't> {NOT_APPROVED}",
                conflict_copy::display_whole(name)
            )
        })
        .collect();
    let mut text = String::new();
    if !refused.is_empty() {
        text = format!("Not counted from your last message: {} ", refused.join(" "));
    }
    text.push_str(
        "Fix your work to follow the rule. Override only if the rule doesn't fit this case, or \
         the user asked for something that conflicts with it. Being faster or easier is not a \
         reason. To override, end your message with a line like this for each rule you override, \
         outside any code block. The user sees it, and Actual records the override as yours, not \
         theirs:\n",
    );
    text.push_str(&lines.join("\n"));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a line the agent says itself, naming one blocking rule with a
    /// reason, overrides it.
    #[test]
    fn test_read_lines() {
        let blocking: BTreeSet<String> = ["auth::R-1", "db::R-1", "db::R-2"]
            .into_iter()
            .map(String::from)
            .collect();
        let read = |message: &str| read_lines(message, &blocking, &BTreeSet::new());
        let accepted = |message: &str| read(message).accepted;
        let one = |key: &str, reason: &str| vec![(key.to_string(), reason.to_string())];

        assert_eq!(
            accepted("Done.\n\nOverride R-2: it doesn't fit: see a::b (my decision, not approved by you)"),
            one("db::R-2", "it doesn't fit: see a::b")
        );
        assert_eq!(
            accepted("**Override auth::R-1:** why"),
            one("auth::R-1", "why")
        );
        assert_eq!(accepted("`Override R-2: why`"), one("db::R-2", "why"));
        assert_eq!(
            accepted("Override R-2: a\nOverride R-2: b"),
            one("db::R-2", "b")
        );

        for listed in [
            "- Override R-2: why",
            "* Override R-2: why",
            "2. Override R-2: why",
        ] {
            assert_eq!(accepted(listed), one("db::R-2", "why"), "{listed}");
        }
        // Two rules share an id: the one still blocking is meant, and a line
        // repeated after it counted is no mistake.
        let auth = BTreeSet::from(["auth::R-1".to_string()]);
        let db = BTreeSet::from(["db::R-1".to_string()]);
        let again = "Override R-1: why";
        assert_eq!(
            read_lines(again, &db, &auth).accepted,
            one("db::R-1", "why")
        );
        assert_eq!(read_lines(again, &BTreeSet::new(), &auth), Lines::default());

        for shown in [
            "```\nOverride R-2: why\n```",
            "~~~\n```\nOverride R-2: why\n~~~",
            "> Override R-2: why",
            "    Override R-2: why",
            "I could write Override R-2: why",
            "Override the default: use 5",
        ] {
            assert_eq!(read(shown), Lines::default(), "{shown}");
        }
        for refused in [
            "Override R-1: names two rules",
            "Override R-9: not blocking",
            "Override all: everything",
            "Override R-2:",
            "Override R-2: (my decision, not approved by you)",
            "Override R-2: <what following the rule would take, and why you didn't> (my decision, not approved by you)",
        ] {
            let lines = read(refused);
            assert!(lines.accepted.is_empty(), "{refused}");
            assert_eq!(lines.refused.len(), 1, "{refused}");
        }
    }

    /// The line the agent is told to write is one that counts once filled in.
    #[test]
    fn test_the_suggested_line_reads_back() {
        let conflict = |slug: &str| Conflict {
            key: format!("{slug}::R-1"),
            rule_id: "R-1".to_string(),
            ..Conflict::default()
        };
        let blocking = BTreeSet::from(["a::R-1".to_string(), "b::R-1".to_string()]);
        let text = instructions(&[conflict("a"), conflict("b")], &[]);
        assert_eq!(read_lines(&text, &blocking, &BTreeSet::new()).accepted, []);
        let filled = text.replace(
            "<what following the rule would take, and why you didn't>",
            "x",
        );
        let keys: Vec<String> = read_lines(&filled, &blocking, &BTreeSet::new())
            .accepted
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(keys, ["a::R-1", "b::R-1"]);
        // It would raise the plugin's dialog, which asks the user.
        assert!(!text.contains("/override") && !text.contains("/actual:override"));
    }

    /// Strict mode beats the variable, which beats the config, and anything that
    /// can't be read leaves the decision to a person.
    #[test]
    fn test_what_sets_agent_overrides() {
        use AgentOverrides::{Always, Auto, Never};
        let force = |strict, variable: &str, config: Result<Option<AgentOverrides>, ()>| {
            in_force(strict, Some(variable.to_string()), || config).0
        };
        assert_eq!(force(true, "always", Ok(Some(Always))), Never);
        assert_eq!(force(false, "always", Ok(Some(Never))), Always);
        assert_eq!(force(false, "never", Ok(Some(Always))), Never);
        assert_eq!(force(false, "nevr", Ok(Some(Always))), Never);
        assert_eq!(force(false, "", Ok(Some(Always))), Always);
        assert_eq!(force(false, "", Ok(Some(Never))), Never);
        assert_eq!(force(false, "", Ok(None)), Auto);
        assert_eq!(force(false, "", Err(())), Never);
    }
}
