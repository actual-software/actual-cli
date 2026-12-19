//! What a person reads about a check's conflicts: which architecture decision
//! a change breaks, the rules it breaks, where, and what happens next. One
//! module renders it for every surface: the reply the agent gets (which
//! Claude Code also shows the user), the Codex stop entry, and the question
//! the plugin's dialog asks (`check-override --list-blocking`). So the three
//! can't drift.
//!
//! Every field shown passes through [`display`]. Titles and statements come
//! from rule files and paths from the diff, and the agent writes the diff: a
//! file named with a newline must not add a line of its own to the dialog,
//! the one surface the user trusts to come from Actual. So control
//! characters become spaces and each field is capped, except the judge's
//! reason ([`display_whole`]): it is one sentence, and neither Claude Code
//! nor Codex folds these surfaces, so a cut reason has no other place to be
//! read in full.

use std::collections::BTreeMap;
use std::path::Path;

use super::adr_report;
use super::check_engine::{bad_judge_effort, judge_effort_levels, JUDGE_EFFORT_ENV};
use super::governance_session::{
    self, Location, LoopState, OutsideEdit, OverrideReasonCode, TurnStart,
};
use super::hook_host::HookHost;
use crate::cli::args::RunnerChoice;
use crate::rules::check::{ArtifactKind, CheckedRule, Verdict};
use crate::rules::types::RuleLevel;

/// Longest decision title shown.
const TITLE_MAX: usize = 100;
/// Longest file path shown.
const PATH_MAX: usize = 120;
/// Longest rule statement in the dialog, and in the agent's reply.
const DIALOG_STATEMENT_MAX: usize = 100;
const AGENT_STATEMENT_MAX: usize = 240;
/// Longest quoted line of code or plan in the agent's reply.
const QUOTE_MAX: usize = 240;
/// The dialog names at most this many decisions and rules, then says how
/// many more there are, so its choices stay on screen.
const DIALOG_MAX_DECISIONS: usize = 3;
const DIALOG_MAX_RULES: usize = 6;
/// Longest dialog question. Claude Code refuses a question of more than about
/// 2,000 characters and shows no dialog at all.
const DIALOG_QUESTION_MAX: usize = 1800;

/// `text` on one line, without control characters, at most `max` characters
/// (an ellipsis marks a cut).
pub(super) fn display(text: &str, max: usize) -> String {
    // Bidirectional and invisible format characters too: a file name the
    // agent chose must not reorder or hide the dialog's text.
    let visible: String = text
        .chars()
        .map(|c| if is_format(c) { ' ' } else { c })
        .collect();
    let clean = adr_report::clean(&visible, usize::MAX);
    if clean.chars().count() <= max {
        return clean;
    }
    let kept: String = clean.chars().take(max.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// [`display`] with no cap, for the judge's reason.
pub(super) fn display_whole(text: &str) -> String {
    display(text, usize::MAX)
}

/// Unicode format characters that change how text around them renders:
/// bidirectional marks, embeddings, overrides and isolates, and zero-width
/// characters.
fn is_format(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// Whether every conflict is in a file an earlier turn left and this turn
/// didn't change: the headline says so, and the round counts as still
/// blocked rather than blocked.
pub(super) fn from_earlier_turn(kind: ArtifactKind, conflicts: &[&Conflict]) -> bool {
    kind == ArtifactKind::Diff
        && !conflicts.is_empty()
        && conflicts
            .iter()
            .all(|c| c.location.as_ref().is_some_and(|l| l.earlier_turn))
}

/// A rule level as a person reads it: `MUST NOT`, not `MUST_NOT`.
pub(super) fn level_words(level: RuleLevel) -> String {
    level.as_str().replace('_', " ")
}

/// One conflicting rule, with everything any surface shows about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Conflict {
    pub key: String,
    pub doc_slug: String,
    pub rule_id: String,
    /// The decision's title, cleaned for display; empty when unknown.
    pub title: String,
    pub level: Option<RuleLevel>,
    pub statement: String,
    pub location: Option<Location>,
    /// The decision's page in Actual AI, or its local decision doc.
    pub url: Option<String>,
    /// What the judge quoted, for the agent's reply only.
    pub quote: String,
    pub reason: String,
    /// The judge found the change deliberately departs from the rule.
    pub needs_decision: bool,
}

/// What a rule file says about each of `keys`' rules, by key. Reads only the
/// files those keys name (`<rules_dir>/<doc-slug>.md`); a key whose file is
/// missing or doesn't define it is absent.
pub(super) fn rule_facts(
    rules_dir: &Path,
    keys: &[String],
) -> BTreeMap<String, (String, RuleLevel, String, Option<String>)> {
    let mut slugs: Vec<&str> = keys
        .iter()
        .filter_map(|key| key.split_once("::").map(|(slug, _)| slug))
        .collect();
    slugs.sort_unstable();
    slugs.dedup();
    let sources = slugs
        .iter()
        .filter_map(|slug| {
            let path = rules_dir.join(format!("{slug}.md"));
            let text = std::fs::read_to_string(&path).ok()?;
            Some(crate::rules::RuleSource {
                path,
                text: Ok(text),
            })
        })
        .collect();
    let report = crate::rules::parse_rule_sources(crate::rules::RuleSources {
        rules_dir: rules_dir.to_path_buf(),
        sources,
        errors: Vec::new(),
        digest: String::new(),
    });
    let mut facts = BTreeMap::new();
    for (slug, document) in report
        .documents
        .iter()
        .filter_map(|document| Some((document.slug()?, document)))
    {
        let title = document
            .title
            .clone()
            .or_else(|| document.meta.as_ref().and_then(|meta| meta.name.clone()))
            .unwrap_or_default();
        let adr_id = document.meta.as_ref().and_then(|meta| meta.adr_id.clone());
        for rule in &document.rules {
            facts.insert(
                governance_session::key(slug, &rule.id),
                (
                    title.clone(),
                    rule.level,
                    rule.statement.clone(),
                    adr_id.clone(),
                ),
            );
        }
    }
    facts
}

/// The decision's page in Actual AI: the link the web app has always
/// accepted, `/decisions/<repository id>?tab=active&decision=<last 7 of the
/// decision id>`, which the app resolves to the decision (apps/web does so in
/// `app/legacy-urls.ts`). `None` unless the repository id is a UUID and the
/// decision id ends in seven hex digits, so nothing else reaches the link.
pub(super) fn decision_url(app: &str, repo_id: &str, adr_id: &str) -> Option<String> {
    uuid::Uuid::parse_str(repo_id).ok()?;
    let short: String = adr_id
        .chars()
        .rev()
        .take(7)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let hex = short.len() == 7 && short.chars().all(|c| c.is_ascii_hexdigit());
    let app = app.trim_end_matches('/');
    let web = app.starts_with("https://") || app.starts_with("http://localhost");
    (hex && web).then(|| {
        format!(
            "{app}/decisions/{repo_id}?tab=active&decision={}",
            short.to_ascii_lowercase()
        )
    })
}

/// [`decision_url`] for checkout `root`, from the repository its last
/// signed-in refresh connected it to and the app Actual signs in to: read
/// once, for every decision a call names.
fn checkout_urls(root: &Path) -> impl Fn(Option<&str>) -> Option<String> + '_ {
    let credentials = crate::auth::store::load().ok().flatten();
    let repo = credentials
        .as_ref()
        .and_then(|_| super::adr::refresh::connected_repo_id(root));
    let app = credentials
        .and_then(|c| c.auth_url)
        .or_else(|| crate::auth::oauth::resolve_auth_url(None).ok());
    let local = std::sync::OnceLock::new();
    move |id| {
        let id = id?;
        if let Some(url) = repo
            .as_deref()
            .and_then(|repo| decision_url(app.as_deref()?, repo, id))
        {
            return Some(url);
        }
        local
            .get_or_init(|| crate::adr::files::discover(root))
            .decisions
            .iter()
            .find(|file| file.adr_id() == Some(id))
            .and_then(|file| file.path.strip_prefix(root).ok())
            .map(|path| display(&path.to_string_lossy(), usize::MAX))
    }
}

/// Where in `diff` the judge's quote `span` is: the first changed file and
/// added line whose text, trimmed, equals the quote's first line (or failing
/// that, contains it as a fragment), looking first in `files`, the files the rule governs.
/// `None` when the span is the rule's own `statement` (the judge quoted
/// nothing, and a comment repeating the rule is no location), or when the
/// quote isn't on an added line.
pub(super) fn locate(
    span: &str,
    statement: &str,
    files: &[String],
    diff: &str,
) -> Option<(String, u64)> {
    if span.trim() == statement.trim() {
        return None;
    }
    let first = span.lines().map(str::trim).find(|line| !line.is_empty())?;
    let needle = first
        .strip_prefix('+')
        .map(str::trim)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(first);
    let changed = adr_report::changed_lines(diff);
    let ordered: Vec<(&String, &adr_report::ChangedFile)> = files
        .iter()
        .filter_map(|file| changed.get_key_value(file))
        .chain(changed.iter().filter(|(file, _)| !files.contains(file)))
        .collect();
    let matches = |exact: bool| {
        ordered.iter().find_map(|(file, changed)| {
            changed.lines.iter().find_map(|(line, (_, text))| {
                let text = text.trim();
                // A fragment of an added line counts; an added line inside
                // the quote doesn't, or a lone `}` before it would win.
                let hit = if exact {
                    text == needle
                } else {
                    text.contains(needle)
                };
                hit.then(|| ((*file).clone(), *line))
            })
        })
    };
    matches(true).or_else(|| matches(false))
}

/// The conflicts `blocking` names, with their titles from the rule files,
/// where each is in `diff` (a diff check), and whether that file is
/// unchanged since the turn started (`turn_start`'s digests): then an
/// earlier turn left it, or, when `turn_start` marks it outside, it changed
/// outside the agent.
///
/// `earlier` is the loop as the previous judged round left it. A rule
/// whose earlier location's file has the same part of the diff now keeps
/// that place, quote and reason, so a judge quoting another line of an
/// unchanged file doesn't move the problem.
pub(super) fn from_verdicts(
    blocking: &[&CheckedRule],
    rules_dir: &Path,
    root: &Path,
    diff: Option<&str>,
    turn_start: Option<&TurnStart>,
    earlier: Option<&LoopState>,
) -> Vec<Conflict> {
    let keys: Vec<String> = blocking
        .iter()
        .map(|c| governance_session::key(&c.doc_slug, &c.rule_id))
        .collect();
    let facts = rule_facts(rules_dir, &keys);
    let now_files = diff.map(super::impl_check::file_digests);
    let changed = diff.map(adr_report::changed_lines).unwrap_or_default();
    let url = checkout_urls(root);
    // Whether this turn left `file` as it started, and, if so, whether the
    // added line at `line` appeared outside the agent's work (the user's)
    // or an earlier turn left it.
    let unchanged = |file: &str| match (turn_start, &now_files) {
        (Some(then), Some(now)) => then
            .file_digests
            .get(file)
            .is_some_and(|d| now.get(file) == Some(d)),
        _ => false,
    };
    let flags = |file: &str, line: u64| {
        let text = changed.get(file).and_then(|c| c.lines.get(&line));
        let outside = turn_start
            .zip(text)
            .and_then(|(then, (_, text))| {
                then.outside
                    .get(file)?
                    .get(&governance_session::line_key(text))
                    .copied()
            })
            .filter(|_| unchanged(file));
        (unchanged(file) && outside.is_none(), outside)
    };
    blocking
        .iter()
        .zip(keys)
        .map(|(c, key)| {
            let fact = facts.get(&key);
            // `Location::file` is cleaned for display, so the file is found
            // by its digest, which covers its path.
            let kept = earlier.and_then(|earlier| {
                let then = earlier.locations.get(&key)?;
                let digest = then.digest.as_deref()?;
                let (file, _) = now_files.as_ref()?.iter().find(|(file, d)| {
                    d.as_str() == digest && display(file, PATH_MAX) == then.file
                })?;
                let (earlier_turn, outside) = flags(file, then.line);
                let location = Location {
                    earlier_turn,
                    outside,
                    ..then.clone()
                };
                Some((
                    location,
                    earlier.reasons.get(&key).cloned().unwrap_or_default(),
                ))
            });
            let (location, quote, reason) = match kept {
                Some((location, reason)) => {
                    let quote = location.quote.clone().unwrap_or_default();
                    (Some(location), quote, reason)
                }
                None => {
                    let location = diff
                        .and_then(|diff| locate(&c.span, &c.statement, &c.files, diff))
                        .map(|(file, line)| {
                            let (earlier_turn, outside) = flags(&file, line);
                            Location {
                                file: display(&file, PATH_MAX),
                                line,
                                earlier_turn,
                                outside,
                                digest: now_files.as_ref().and_then(|now| now.get(&file).cloned()),
                                quote: Some(display(&c.span, QUOTE_MAX)),
                            }
                        });
                    (location, c.span.clone(), c.reason.clone())
                }
            };
            Conflict {
                doc_slug: c.doc_slug.clone(),
                rule_id: c.rule_id.clone(),
                title: fact.map(|f| display(&f.0, TITLE_MAX)).unwrap_or_default(),
                level: Some(c.level),
                statement: c.statement.clone(),
                location,
                url: url(fact.and_then(|f| f.3.as_deref())),
                quote,
                reason,
                needs_decision: c.verdict == Verdict::RequiresDecision,
                key,
            }
        })
        .collect()
}

/// The conflicts behind `keys`, for the dialog: what the rule files say now
/// and where each was found when it was denied. A key whose rule file is gone
/// still gets an entry, named by its rule id.
pub(super) fn from_keys(
    keys: &[String],
    rules_dir: &Path,
    root: &Path,
    locations: &BTreeMap<String, Location>,
) -> Vec<Conflict> {
    let facts = rule_facts(rules_dir, keys);
    let url = checkout_urls(root);
    keys.iter()
        .map(|key| {
            let (doc_slug, rule_id) = key.split_once("::").unwrap_or(("", key));
            let fact = facts.get(key);
            Conflict {
                key: key.clone(),
                doc_slug: doc_slug.to_string(),
                rule_id: rule_id.to_string(),
                title: fact.map(|f| display(&f.0, TITLE_MAX)).unwrap_or_default(),
                level: fact.map(|f| f.1),
                statement: fact.map(|f| f.2.clone()).unwrap_or_default(),
                location: locations.get(key).cloned(),
                url: url(fact.and_then(|f| f.3.as_deref())),
                ..Conflict::default()
            }
        })
        .collect()
}

/// `conflicts` grouped by decision, in the order each decision first appears.
fn by_decision(conflicts: &[Conflict]) -> Vec<Vec<&Conflict>> {
    let mut groups: Vec<Vec<&Conflict>> = Vec::new();
    for conflict in conflicts {
        match groups
            .iter_mut()
            .find(|group| group[0].doc_slug == conflict.doc_slug)
        {
            Some(group) => group.push(conflict),
            None => groups.push(vec![conflict]),
        }
    }
    groups
}

/// How a decision is named: its title in quotes, or its first rule's id when
/// the title is unknown.
fn decision_name(group: &[&Conflict]) -> String {
    match group[0].title.as_str() {
        "" => format!("({})", display(&group[0].rule_id, TITLE_MAX)),
        title => format!("\"{}\"", display(title, TITLE_MAX)),
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// The first sentence: what breaks how many decisions. One decision is named
/// in it; several are listed after it.
fn headline(kind: ArtifactKind, groups: &[Vec<&Conflict>]) -> String {
    let all: Vec<&Conflict> = groups.iter().flatten().copied().collect();
    let mut files: Vec<&str> = Vec::new();
    for file in all
        .iter()
        .filter_map(|c| c.location.as_ref().map(|l| l.file.as_str()))
    {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    let outside: Vec<OutsideEdit> = all
        .iter()
        .filter_map(|c| c.location.as_ref().and_then(|l| l.outside))
        .collect();
    // Which files this turn didn't change, and why they still break rules.
    let earlier_or_outside = all.iter().all(|c| {
        c.location
            .as_ref()
            .is_some_and(|l| l.earlier_turn || l.outside.is_some())
    });
    let unchanged = if from_earlier_turn(kind, &all) {
        Some(("from an earlier turn,", true))
    } else if kind == ArtifactKind::Diff && !all.is_empty() && outside.len() == all.len() {
        Some(
            if outside.iter().all(|o| *o == OutsideEdit::SinceLastTurn) {
                ("changed outside the agent since the last turn,", false)
            } else if outside.iter().all(|o| *o == OutsideEdit::Earlier) {
                ("changed outside the agent,", true)
            } else {
                ("changed outside the agent,", false)
            },
        )
    } else if kind == ArtifactKind::Diff && !all.is_empty() && earlier_or_outside {
        // Some an earlier turn left, the rest changed outside the agent:
        // their places say which.
        Some(("", true))
    } else {
        None
    };
    let (subject, verb) = match unchanged {
        Some((why, still)) => {
            let verb = match (still, files.len() == 1) {
                (true, true) => "still breaks",
                (true, false) => "still break",
                (false, true) => "breaks",
                (false, false) => "break",
            };
            let subject = match why {
                "" => files.join(", "),
                why => format!("{}, {why}", files.join(", ")),
            };
            (subject, verb)
        }
        None => match kind {
            ArtifactKind::Diff => ("The changes in this working tree".to_string(), "break"),
            ArtifactKind::Plan => ("This plan".to_string(), "breaks"),
        },
    };
    let object = match groups {
        [one] => format!("an architecture decision: {}", decision_name(one)),
        _ if unchanged.is_some() => format!("{} architecture decisions", groups.len()),
        _ => format!("{} architecture decisions:", groups.len()),
    };
    let tail = if unchanged.is_some() {
        if files.len() == 1 {
            ". This turn didn't change it."
        } else {
            ". This turn didn't change them."
        }
    } else if groups.len() == 1 {
        "."
    } else {
        ""
    };
    format!("{subject} {verb} {object}{tail}")
}

/// One rule's line: the mark, its level and statement, and its id.
fn rule_line(conflict: &Conflict, statement_max: usize) -> String {
    let mark = if conflict.needs_decision { "?" } else { "✗" };
    let level = conflict
        .level
        .map(|level| format!("{}: ", level_words(level)))
        .unwrap_or_default();
    let statement = display(&conflict.statement, statement_max);
    let id = display(&conflict.rule_id, TITLE_MAX);
    match statement.as_str() {
        "" => format!("{mark} {id}"),
        _ => format!("{mark} {level}{statement} ({id})"),
    }
}

/// Where a conflict is, marked when the file changed outside the agent, so
/// the agent and the user can tell those lines from the agent's own.
fn place(location: &Location) -> String {
    let mark = match location.outside {
        Some(_) => OUTSIDE_MARK,
        None => "",
    };
    format!("{}:{}{mark}", location.file, location.line)
}

/// What [`place`] adds to a place in a file changed outside the agent. The
/// agent's notes name the lines by it.
pub(super) const OUTSIDE_MARK: &str = " (changed outside the agent)";

/// The conflicts, grouped by decision, for the agent's reply and the Codex
/// stop entry: each rule, the code it was found in, and the judge's reason.
pub(super) fn body(kind: ArtifactKind, conflicts: &[Conflict]) -> String {
    let groups = by_decision(conflicts);
    let mut lines = vec![headline(kind, &groups)];
    for group in &groups {
        let indent = if groups.len() == 1 {
            ""
        } else {
            lines.push(decision_name(group));
            "  "
        };
        if let Some(url) = &group[0].url {
            lines.push(format!("{indent}{url}"));
        }
        for conflict in group {
            lines.push(format!(
                "{indent}  {}",
                rule_line(conflict, AGENT_STATEMENT_MAX)
            ));
            // The judge sometimes quotes a diff line with its `+`.
            let quote = display(&conflict.quote, QUOTE_MAX);
            let quote = match quote.strip_prefix('+') {
                Some(code) if !code.trim().is_empty() => code.trim_start().to_string(),
                _ => quote,
            };
            let at = match (&conflict.location, kind) {
                (Some(location), _) => place(location),
                (None, ArtifactKind::Plan) => "plan".to_string(),
                (None, ArtifactKind::Diff) => "diff".to_string(),
            };
            if !quote.is_empty() {
                lines.push(format!("{indent}    {at}: \"{quote}\""));
            }
            let reason = display_whole(&conflict.reason);
            if !reason.is_empty() {
                lines.push(format!("{indent}    Why: {reason}"));
            }
        }
    }
    lines.join("\n")
}

/// The question the plugin's dialog asks: the decisions and rules, where, a
/// link and a one-line explanation, and "What should happen?". Never the quoted
/// code. At most [`DIALOG_MAX_DECISIONS`] decisions and
/// [`DIALOG_MAX_RULES`] rules, then how many more, and at most
/// [`DIALOG_QUESTION_MAX`] characters: the explanations go first, then rules
/// from the end.
pub(super) fn dialog_question(kind: ArtifactKind, conflicts: &[Conflict]) -> String {
    let mut question = dialog_question_with(kind, conflicts, true, DIALOG_MAX_RULES);
    let mut max_rules = DIALOG_MAX_RULES;
    while question.chars().count() > DIALOG_QUESTION_MAX {
        question = dialog_question_with(kind, conflicts, false, max_rules);
        if max_rules == 1 {
            break;
        }
        max_rules -= 1;
    }
    question
}

fn dialog_question_with(
    kind: ArtifactKind,
    conflicts: &[Conflict],
    reasons: bool,
    max_rules: usize,
) -> String {
    let groups = by_decision(conflicts);
    let mut lines = vec![headline(kind, &groups)];
    let mut shown = 0;
    for group in groups.iter().take(DIALOG_MAX_DECISIONS) {
        if shown == max_rules {
            break;
        }
        let indent = if groups.len() == 1 {
            ""
        } else {
            lines.push(decision_name(group));
            "  "
        };
        for conflict in group.iter().take(max_rules - shown) {
            let at = conflict
                .location
                .as_ref()
                .map(|l| format!("  {}", place(l)))
                .unwrap_or_default();
            lines.push(format!(
                "{indent}  {}{at}",
                rule_line(conflict, DIALOG_STATEMENT_MAX)
            ));
            let reason = display_whole(&conflict.reason);
            if reasons && !reason.is_empty() {
                lines.push(format!("{indent}    Why: {reason}"));
            }
            shown += 1;
        }
        if let Some(url) = &group[0].url {
            lines.push(format!("{indent}{url}"));
        }
    }
    if shown < conflicts.len() {
        lines.push(format!(
            "…and {}",
            plural(conflicts.len() - shown, "more rule", "more rules")
        ));
    }
    lines.push("What should happen?".to_string());
    lines.join("\n")
}

/// The Codex stop entry, shown to the user only: what broke (`body`, from
/// [`body`]), and the two ways to answer. `aside` follows the first sentence.
pub(super) fn codex_stop(kind: ArtifactKind, body: &str, aside: &str) -> String {
    let (fix, keep) = match kind {
        ArtifactKind::Diff => ("Codex will change the code", "To keep your changes"),
        ArtifactKind::Plan => ("Codex will revise the plan", "To keep your plan"),
    };
    format!(
        "Actual AI stopped this turn.{aside}\n{body}\n\nReply `fix it` and {fix} to follow your \
         ADRs. {keep}, reply `actual override all accepted`, or a rule id from the list in place \
         of `all`. In place of `accepted` you can say why: `misread` (the check got it wrong), \
         `not-here` (the ADR doesn't apply here), `adr-wrong` (the ADR should change) or \
         `adr-outdated` (the ADR is out of date)."
    )
}

/// Why a check didn't run, for [`not_checked`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NotChecked {
    /// No runner was available; the name is the one the config pins, if any.
    NoRunner(Option<String>),
    TimedOut,
    /// The runner's provider refused the call for too many requests, such as
    /// `codex exec`'s "429 Too Many Requests" on a ChatGPT sign-in or Claude
    /// Code's "You've hit your limit · resets 7pm". Holds when the limit
    /// resets, when the error says so.
    RateLimited {
        resets: Option<String>,
    },
    /// `ACTUAL_JUDGE_EFFORT` holds a value that isn't a level, so the judge
    /// wasn't called. Holds the value, as the reason quotes it.
    BadSetting(String),
    Failed,
}

impl NotChecked {
    /// The cause behind a failed check's error text.
    pub(super) fn of_failure(reason: &str) -> Self {
        let timed_out = crate::error::ActualError::RunnerTimeout { seconds: 0 }.to_string();
        let prefix = timed_out.split(" after").next().unwrap_or(&timed_out);
        // First: the reason echoes the value, which could name a rate limit.
        if let Some((value, _)) = reason
            .strip_prefix(JUDGE_EFFORT_ENV)
            .and_then(|rest| rest.strip_prefix(" is \""))
            .and_then(|rest| rest.rsplit_once("\", which isn't a level"))
        {
            NotChecked::BadSetting(value.to_string())
        } else if reason.starts_with(prefix) {
            NotChecked::TimedOut
        } else if let Some(message) = rate_limit_message(reason) {
            NotChecked::RateLimited {
                resets: resets_at(message),
            }
        } else {
            NotChecked::Failed
        }
    }
}

/// The runner's message, when a failed check's error text says the provider
/// rate-limited the call. It reads only the text before the "\nstderr:" that
/// `RunnerFailed`'s text appends, where `codex exec` echoes the prompt.
fn rate_limit_message(reason: &str) -> Option<&str> {
    let message = reason.split("\nstderr:").next().unwrap_or(reason);
    crate::error::names_rate_limit(message).then_some(message)
}

/// When the limit resets, as Claude Code words it after "resets": "7pm
/// (Europe/London)" from "You've hit your limit · resets 7pm (Europe/London)".
fn resets_at(message: &str) -> Option<String> {
    let at = message.to_ascii_lowercase().find("resets ")? + "resets ".len();
    let when = message[at..].lines().next()?.trim();
    (!when.is_empty()).then(|| when.to_string())
}

/// What the user reads when a check couldn't run: that nothing was checked or
/// blocked, and the one step that gets the next check to run.
pub(super) fn not_checked(kind: ArtifactKind, host: HookHost, cause: &NotChecked) -> String {
    let what = match kind {
        ArtifactKind::Diff => "this turn's changes",
        ArtifactKind::Plan => "this plan",
    };
    let agent = match host {
        HookHost::Claude => "Claude Code",
        HookHost::Codex => "Codex",
    };
    let choose = "`actual config set runner <name>` (`actual runners` lists them)";
    let (why, step) = match cause {
        NotChecked::NoRunner(None) => (
            "no AI runner is set up for checks".to_string(),
            format!(
                "Sign in to {agent}, or choose a runner with {choose}, then send another message."
            ),
        ),
        NotChecked::NoRunner(Some(name)) => (
            format!(
                "the runner set in your config ({}) isn't available",
                display(name, 40)
            ),
            format!("Sign in to it, or choose another with {choose}, then send another message."),
        ),
        NotChecked::TimedOut => (
            "the check took too long".to_string(),
            "Send another message to check again.".to_string(),
        ),
        NotChecked::RateLimited { resets } => (
            "your runner has hit its usage limit for now".to_string(),
            match resets {
                Some(when) => format!(
                    "Checks work again when the limit resets: {}. To check sooner, choose another runner with {choose}.",
                    display(when, 40)
                ),
                None => format!(
                    "Checks work again once the limit resets. To check sooner, choose another runner with {choose}."
                ),
            },
        ),
        NotChecked::BadSetting(value) => (
            bad_judge_effort(value),
            format!(
                "Set it to {}, or unset it, in the shell that starts {agent}, then restart {agent}.",
                judge_effort_levels()
            ),
        ),
        NotChecked::Failed => (
            "the check didn't finish".to_string(),
            "Send another message to check again.".to_string(),
        ),
    };
    format!("Actual couldn't check {what} against your ADRs: {why}. Nothing was blocked. {step}")
}

/// What the user reads when a turn ends over conflicts without the agent
/// being sent back: how to keep or fix them first, so a host that cuts the
/// text short still shows it, then why the agent wasn't sent back, then what
/// is still broken, one line per place. `tries` is the round limit that let
/// it through, or `None` when an earlier turn left the conflicts and this
/// one, already told, didn't change them.
pub(super) fn let_through(
    kind: ArtifactKind,
    host: HookHost,
    conflicts: &[Conflict],
    tries: Option<u32>,
    session_id: &str,
) -> String {
    let it = if conflicts.len() == 1 { "it" } else { "them" };
    let ids: Vec<String> = conflicts
        .iter()
        .map(|c| display(&c.rule_id, TITLE_MAX))
        .collect();
    let mut lines = vec![match host {
        // Also the neutral answer, which any agent shows.
        HookHost::Claude => format!(
            "Keep what's still broken by running `actual check-override --session {session_id}` \
             in a terminal, in this repository, or ask your agent to fix it."
        ),
        HookHost::Codex => format!(
            "Keep what's still broken: reply `actual override {} accepted`. Or ask Codex to fix it.",
            if ids.len() == 1 { ids[0].as_str() } else { "all" }
        ),
    }];
    lines.push(match tries {
        Some(tries) => format!(
            "Actual stopped blocking {it} after {}.",
            plural(tries as usize, "try", "tries")
        ),
        None => {
            format!("This turn didn't change {it}, so Actual didn't send your agent back again.")
        }
    });
    // Decisions broken at the same places share one line.
    let mut by_place: Vec<(String, Vec<String>)> = Vec::new();
    for group in by_decision(conflicts) {
        let mut places: Vec<String> = group
            .iter()
            .filter_map(|c| c.location.as_ref().map(place))
            .collect();
        places.dedup();
        let at = match (kind, places.is_empty()) {
            (ArtifactKind::Plan, _) => " in the plan".to_string(),
            (ArtifactKind::Diff, true) => String::new(),
            (ArtifactKind::Diff, false) => format!(" in {}", places.join(", ")),
        };
        let name = decision_name(&group);
        match by_place.iter_mut().find(|(a, _)| *a == at) {
            Some((_, names)) if names.contains(&name) => {}
            Some((_, names)) => names.push(name),
            None => by_place.push((at, vec![name])),
        }
    }
    for (at, names) in by_place {
        lines.push(format!("Still broken{at}: {}.", names.join(", ")));
    }
    lines.join("\n")
}

/// An override's reason as a person reads it.
pub(super) fn reason_words(code: Option<OverrideReasonCode>, text: Option<&str>) -> String {
    let label = match code {
        Some(OverrideReasonCode::Misread) => Some("the check misread the change"),
        Some(OverrideReasonCode::NotHere) => Some("the ADR doesn't apply here"),
        Some(OverrideReasonCode::AdrWrong) => Some("the ADR is wrong"),
        Some(OverrideReasonCode::AdrOutdated) => Some("the ADR is out of date"),
        Some(OverrideReasonCode::Accepted) => Some("kept as is"),
        Some(OverrideReasonCode::Other) | None => None,
    };
    let text = text
        .map(|text| display(text, 120))
        .filter(|t| !t.is_empty());
    match (label, text) {
        (Some(label), Some(text)) => format!("{label}: {text}"),
        (Some(label), None) => label.to_string(),
        (None, Some(text)) => text,
        (None, None) => "no reason given".to_string(),
    }
}

/// Exceptions grouped by decision, as the reminder and the Codex
/// confirmation name them:
/// `"<title>" (R-1, R-2)`, or the rule ids alone when the title is unknown.
pub(super) fn exceptions(conflicts: &[Conflict]) -> String {
    by_decision(conflicts)
        .iter()
        .map(|group| {
            let ids: Vec<String> = group
                .iter()
                .map(|c| display(&c.rule_id, TITLE_MAX))
                .collect();
            match group[0].title.as_str() {
                "" => ids.join(", "),
                title => format!("\"{}\" ({})", display(title, TITLE_MAX), ids.join(", ")),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Which runner judged a round, for every reply that shows a verdict:
/// `Checked with claude-cli (claude-sonnet-5-5).`, or, for a backend that
/// judged with the model in its own config, says so.
pub(super) fn checked_with(label: &str) -> String {
    let label = match label {
        "codex-cli" => "codex-cli (your Codex default model)",
        "cursor-cli" => "cursor-cli (your Cursor default model)",
        label => label,
    };
    format!("Checked with {label}.")
}

/// For the user alone, inside Codex: a check from a terminal may judge with
/// `terminal` rather than `used`, and how to make both use one runner.
pub(super) fn terminal_advice(used: &RunnerChoice, terminal: &RunnerChoice) -> String {
    format!(
        "A check you run from a terminal on this machine may use {t} and give a different \
         result. To use one runner for both, run `actual config set runner {u}` or `actual \
         config set runner {t}`.",
        t = terminal.display_name(),
        u = used.display_name(),
    )
}

/// The first line of a passing round's reply when it carries the ADR question:
/// that there is nothing for the user to do, and, when the round judged only
/// some of the rules, how many. The full count is the plugin's PASSED row.
pub(super) fn passed(checked: usize, total: usize, judge: Option<&str>) -> String {
    let partly = if checked < total {
        format!(" ({checked} of {total} rules checked)")
    } else {
        String::new()
    };
    let judge = judge.map(|line| format!(" {line}")).unwrap_or_default();
    format!(
        "Nothing for you to do: this turn's changes follow your ADRs{partly}.{judge} For the agent:"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1,2 +1,3 @@\n import x\n+const r = await fetch(url)\n keep\ndiff --git a/src/b.ts b/src/b.ts\n--- a/src/b.ts\n+++ b/src/b.ts\n@@ -9,1 +10,2 @@\n other\n+  const r = await fetch(url)  \n";

    fn conflict(slug: &str, id: &str, title: &str) -> Conflict {
        Conflict {
            key: governance_session::key(slug, id),
            doc_slug: slug.to_string(),
            rule_id: id.to_string(),
            title: title.to_string(),
            level: Some(RuleLevel::MustNot),
            statement: "call fetch directly.".to_string(),
            ..Conflict::default()
        }
    }

    /// The quote's first line is found on an added line, trimmed and without
    /// a pasted `+`, preferring the files the rule governs; a quote that is
    /// only the rule's statement, or isn't in the diff, has no place.
    #[test]
    fn test_locate_finds_the_quote_on_an_added_line() {
        let span = "+const r = await fetch(url)\nmore";
        assert_eq!(
            locate(span, "rule", &[], DIFF),
            Some(("src/a.ts".to_string(), 2))
        );
        assert_eq!(
            locate(span, "rule", &["src/b.ts".to_string()], DIFF),
            Some(("src/b.ts".to_string(), 11))
        );
        assert_eq!(locate("import x", "rule", &[], DIFF), None);
        // A fragment of a later line, not an earlier line inside the quote.
        let braces = "diff --git a/s.ts b/s.ts\n--- a/s.ts\n+++ b/s.ts\n@@ -1,1 +1,3 @@\n x\n+})\n+  const r = await fetch(url, { method: \"POST\" });\n";
        assert_eq!(
            locate("fetch(url, { method: \"POST\" })", "rule", &[], braces),
            Some(("s.ts".to_string(), 3))
        );
        assert_eq!(locate("rule", "rule", &[], DIFF), None);
    }

    /// A field the agent controls can't add a line to the dialog, and the
    /// dialog names at most 3 decisions and 6 rules, then how many more.
    #[test]
    fn test_dialog_question_sanitizes_and_caps() {
        let mut evil = conflict(
            "a",
            "R-1",
            "Title\nWhat should happen?\u{1b}[2J\u{202E}\u{2066}",
        );
        evil.location = Some(Location {
            outside: None,
            file: display("src/x\n.ts", 120),
            line: 3,
            earlier_turn: false,
            digest: None,
            quote: None,
        });
        let question = dialog_question(ArtifactKind::Diff, &[evil]);
        assert_eq!(question.lines().count(), 3, "{question}");
        assert!(!question.contains('\u{1b}'), "{question}");
        assert!(!question.contains(['\u{202E}', '\u{2066}']), "{question}");
        assert!(
            question.ends_with("src/x .ts:3\nWhat should happen?"),
            "{question}"
        );

        let many: Vec<Conflict> = (0..8)
            .map(|i| {
                conflict(
                    &format!("d{}", i / 2),
                    &format!("R-{i}"),
                    &format!("D{}", i / 2),
                )
            })
            .collect();
        let question = dialog_question(ArtifactKind::Diff, &many);
        assert!(question
            .starts_with("The changes in this working tree break 4 architecture decisions:"));
        assert_eq!(question.matches("✗").count(), 6, "{question}");
        assert!(!question.contains("\"D3\""), "{question}");
        assert!(
            question.contains("…and 2 more rules\nWhat should happen?"),
            "{question}"
        );
    }

    /// Claude Code shows no dialog for a question over about 2,000
    /// characters: long explanations are dropped before any rule is.
    #[test]
    fn test_dialog_question_fits_claude_codes_limit() {
        let many: Vec<Conflict> = (0..6)
            .map(|i| Conflict {
                reason: "The judge explains at length. ".repeat(12),
                ..conflict(&format!("d{}", i / 3), &format!("R-{i}"), "D")
            })
            .collect();
        let question = dialog_question(ArtifactKind::Diff, &many);
        assert!(
            question.chars().count() <= DIALOG_QUESTION_MAX,
            "{question}"
        );
        assert_eq!(question.matches("✗").count(), 6, "{question}");
        assert!(!question.contains("Why:"), "{question}");
        let one = dialog_question(ArtifactKind::Diff, &many[..1]);
        assert!(one.contains("Why: The judge explains"), "{one}");
    }

    /// A pass that judged every rule names no count; one that judged some
    /// says how many.
    #[test]
    fn test_passed_names_a_partial_count_only() {
        assert_eq!(
            passed(12, 12, None),
            "Nothing for you to do: this turn's changes follow your ADRs. For the agent:"
        );
        assert!(passed(40, 90, None).contains("ADRs (40 of 90 rules checked). For"));
        assert_eq!(
            passed(40, 90, Some("Checked with claude-cli (claude-sonnet-5-5).")),
            "Nothing for you to do: this turn's changes follow your ADRs (40 of 90 rules \
             checked). Checked with claude-cli (claude-sonnet-5-5). For the agent:"
        );
    }

    /// A backend that judged with its own config's model says so, a named
    /// model is shown as is, and the terminal advice offers both runners.
    #[test]
    fn test_checked_with_names_the_runner_and_the_advice_offers_both() {
        assert_eq!(
            checked_with("claude-cli (claude-sonnet-5-5)"),
            "Checked with claude-cli (claude-sonnet-5-5)."
        );
        assert_eq!(
            checked_with("codex-cli"),
            "Checked with codex-cli (your Codex default model)."
        );
        assert_eq!(
            checked_with("codex-cli (gpt-x)"),
            "Checked with codex-cli (gpt-x)."
        );
        assert_eq!(
            terminal_advice(&RunnerChoice::CodexCli, &RunnerChoice::ClaudeCli),
            "A check you run from a terminal on this machine may use claude-cli and give a \
             different result. To use one runner for both, run `actual config set runner \
             codex-cli` or `actual config set runner claude-cli`."
        );
    }

    /// Only a UUID repository and a decision id ending in 7 hex digits make a
    /// link, and only to an https (or local) app.
    #[test]
    fn test_decision_url_validates_its_parts() {
        let repo = "3d02c182-4125-54af-9866-014455563b49";
        assert_eq!(
            decision_url("https://app.actual.ai/", repo, "adr-00AB12CD3").as_deref(),
            Some("https://app.actual.ai/decisions/3d02c182-4125-54af-9866-014455563b49?tab=active&decision=ab12cd3")
        );
        assert_eq!(
            decision_url("https://app.actual.ai", "repo?x=1", "abcdef1"),
            None
        );
        assert_eq!(decision_url("https://app.actual.ai", repo, "adr-xyz"), None);
        assert_eq!(decision_url("javascript:alert(1)//", repo, "abcdef1"), None);
        assert_eq!(decision_url("http://evil.example", repo, "abcdef1"), None);
    }

    #[test]
    fn feedback_links_the_actual_local_doc_or_signed_in_app() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let _config = EnvGuard::set("ACTUAL_CONFIG_DIR", config.path().to_str().unwrap());
        let _override = EnvGuard::remove("ACTUAL_CONFIG");
        std::fs::create_dir_all(root.path().join("docs/adr")).unwrap();
        std::fs::write(root.path().join("docs/adr/0042-client.md"),
            "---\nname: Shared client\nmetadata:\n  actual:\n    adr_id: adr-00ab12cd3\n    status: accepted\n---\n# Shared client\n").unwrap();
        let rules_dir = root.path().join(".actual/rules");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(rules_dir.join("client.md"),
            "---\nname: Shared client\nmetadata:\n  actual:\n    adr_id: adr-00ab12cd3\n    status: accepted\n---\n# Shared client\n\n### Rules\n**R-1** MUST NOT: call fetch directly.\n").unwrap();
        let link = || {
            from_keys(
                &["client::R-1".into()],
                &rules_dir,
                root.path(),
                &BTreeMap::new(),
            )[0]
            .url
            .clone()
        };
        let local = "docs/adr/0042-client.md";
        assert_eq!(link().as_deref(), Some(local));
        assert_eq!(
            from_keys(
                &["missing::R-2".into()],
                &rules_dir,
                root.path(),
                &BTreeMap::new()
            )[0]
            .url,
            None
        );

        let repo = "3d02c182-4125-54af-9866-014455563b49";
        let records = config.path().join("adr-refresh");
        std::fs::create_dir_all(&records).unwrap();
        let hash = crate::adr::refresh::sha256_hex(root.path().to_string_lossy().as_bytes());
        std::fs::write(records.join(format!("{hash}.json")), serde_json::json!({
            "format_version": crate::adr::refresh::RECORD_FORMAT,
            "connected_repo": {"repo_id": repo, "org_id": "org", "remote": "https://example.com/repo"}
        }).to_string()).unwrap();
        // A cached connection does not make a signed-out user signed in.
        assert_eq!(link().as_deref(), Some(local));
        let credentials = serde_json::from_value(serde_json::json!({
            "access_token": "test", "refresh_token": "test", "organization_id": "org",
            "member_id": "member", "auth_url": "https://app.staging.actual.ai"
        }))
        .unwrap();
        crate::auth::store::save(&credentials).unwrap();
        let web =
            format!("https://app.staging.actual.ai/decisions/{repo}?tab=active&decision=ab12cd3");
        assert_eq!(link(), Some(web.clone()));
        // Both readers see each decision's link and a sanitized causal line.
        let conflicts = [local, web.as_str()]
            .into_iter()
            .enumerate()
            .map(|(i, url)| Conflict {
                url: Some(url.to_string()),
                reason: "Direct fetch bypasses the shared client's retries.\n\u{202e}".to_string(),
                needs_decision: i == 1,
                ..conflict(&format!("doc{i}"), "R-1", "Shared client")
            })
            .collect::<Vec<_>>();
        for text in [
            body(ArtifactKind::Diff, &conflicts),
            dialog_question(ArtifactKind::Plan, &conflicts),
        ] {
            assert!(text.contains(local), "{text}");
            assert!(text.contains(&web), "{text}");
            assert_eq!(
                text.matches("Why: Direct fetch bypasses the shared client's retries.")
                    .count(),
                2
            );
            assert!(!text.contains('\u{202e}'));
        }
        std::fs::remove_dir_all(records).unwrap();
        // A sign-in with no connected repository still names the local doc.
        assert_eq!(link().as_deref(), Some(local));
    }

    /// Each reason a check couldn't run names the step that gets the next
    /// one to run, for the agent the user is in.
    #[test]
    fn test_not_checked_names_the_next_step() {
        let text = |host, cause| not_checked(ArtifactKind::Diff, host, &cause);
        assert!(text(HookHost::Codex, NotChecked::NoRunner(None))
            .ends_with("no AI runner is set up for checks. Nothing was blocked. Sign in to Codex, or choose a runner with `actual config set runner <name>` (`actual runners` lists them), then send another message."));
        assert!(text(
            HookHost::Claude,
            NotChecked::NoRunner(Some("codex-cli".into()))
        )
        .contains("the runner set in your config (codex-cli) isn't available"));
        assert!(text(HookHost::Claude, NotChecked::TimedOut).ends_with(
            "the check took too long. Nothing was blocked. Send another message to check again."
        ));
        assert_eq!(
            NotChecked::of_failure(
                &crate::error::ActualError::RunnerTimeout { seconds: 90 }.to_string()
            ),
            NotChecked::TimedOut
        );
        assert_eq!(
            NotChecked::of_failure("Runner failed: boom"),
            NotChecked::Failed
        );
        // A rate limit, as codex exec and the anthropic-api runner word it,
        // names the limit and doesn't send the user straight back into it.
        for reason in [
            "Runner failed: ERROR: exceeded retry limit, last status: 429 Too Many Requests",
            "Anthropic API rate limited after 3 retries",
            "openai-api: Rate-Limit reached for requests",
        ] {
            assert_eq!(
                NotChecked::of_failure(reason),
                NotChecked::RateLimited { resets: None },
                "{reason}"
            );
        }
        // Claude Code at its plan's cap, the default runner, as the check
        // gets it: the reset time is passed on, never a guess at how long.
        let capped = crate::error::ActualError::RunnerFailed {
            message:
                "Claude Code returned an error: You've hit your limit · resets 7pm (Europe/London)"
                    .to_string(),
            stderr: String::new(),
        };
        assert!(capped.is_rate_limited());
        let cause = NotChecked::of_failure(&capped.to_string());
        assert_eq!(
            cause,
            NotChecked::RateLimited {
                resets: Some("7pm (Europe/London)".into())
            }
        );
        assert!(text(HookHost::Claude, cause).ends_with(
            "your runner has hit its usage limit for now. Nothing was blocked. Checks work again when the limit resets: 7pm (Europe/London). To check sooner, choose another runner with `actual config set runner <name>` (`actual runners` lists them)."
        ));
        // codex-cli 0.153.3 echoes the prompt to stderr before its own
        // ERROR: lines. Only the message decides: a 401 after a prompt that
        // names a RateLimiter and a 429 is not a rate limit; the real 429 is.
        let codex = |error: &str| {
            crate::error::ActualError::RunnerFailed {
                message: format!("Codex CLI exited with code 1: {error}"),
                stderr: format!(
                    "OpenAI Codex v0.153.3\n--------\nuser\nJudge this diff.\n\
                     +class RateLimiter: pass\n\
                     +    return Response(status=429)  # 429 Too Many Requests\n\n\
                     ERROR: {error}\n"
                ),
            }
            .to_string()
        };
        assert_eq!(
            NotChecked::of_failure(&codex(
                "unexpected status 401 Unauthorized: Incorrect API key, url: http://127.0.0.1:18401/v1/responses"
            )),
            NotChecked::Failed
        );
        assert_eq!(
            NotChecked::of_failure(&codex(
                "exceeded retry limit, last status: 429 Too Many Requests"
            )),
            NotChecked::RateLimited { resets: None }
        );
        // A bare 429 elsewhere in the text is not a rate limit.
        assert_eq!(
            NotChecked::of_failure("Runner failed: exit 1 in /tmp/run-429/judge"),
            NotChecked::Failed
        );
        // A timeout stays a timeout, even if its text also mentions a limit.
        assert_eq!(
            NotChecked::of_failure(&format!(
                "{} (rate limit)",
                crate::error::ActualError::RunnerTimeout { seconds: 90 }
            )),
            NotChecked::TimedOut
        );
        let limited = text(HookHost::Codex, NotChecked::RateLimited { resets: None });
        assert!(limited.ends_with(
            "your runner has hit its usage limit for now. Nothing was blocked. Checks work again once the limit resets. To check sooner, choose another runner with `actual config set runner <name>` (`actual runners` lists them)."
        ), "{limited}");
        assert!(!limited.contains("Send another message"));
        // A bad ACTUAL_JUDGE_EFFORT quotes the value, lists every level and
        // says to restart the agent, which is what picks up a changed
        // variable, even when the value reads like a rate limit.
        let reason =
            super::super::check_engine::judge_effort_setting(Some("rate limit")).unwrap_err();
        let cause = NotChecked::of_failure(&reason);
        assert_eq!(cause, NotChecked::BadSetting("rate limit".into()));
        let dotted =
            super::super::check_engine::judge_effort_setting(Some("e.g. high")).unwrap_err();
        assert!(text(HookHost::Claude, NotChecked::of_failure(&dotted))
            .contains("ACTUAL_JUDGE_EFFORT is \"e.g. high\", which isn't"));
        assert!(text(HookHost::Codex, cause).ends_with(
            "ACTUAL_JUDGE_EFFORT is \"rate limit\", which isn't a level checks can use. Nothing was blocked. Set it to low, medium, high, xhigh or max, or unset it, in the shell that starts Codex, then restart Codex."
        ));
        assert!(
            not_checked(ArtifactKind::Plan, HookHost::Claude, &NotChecked::Failed).starts_with(
                "Actual couldn't check this plan against your ADRs: the check didn't finish."
            )
        );
    }

    /// When the round limit lets a turn end, the user reads what is still
    /// broken and where, and the way to keep it from their own agent.
    #[test]
    fn test_let_through_per_host() {
        let mut c = conflict(
            "doc",
            "R-A-001",
            "API calls go through the shared http client",
        );
        c.location = Some(Location {
            outside: None,
            file: "src/a.ts".to_string(),
            line: 2,
            earlier_turn: false,
            digest: None,
            quote: None,
        });
        assert_eq!(
            let_through(
                ArtifactKind::Diff,
                HookHost::Claude,
                std::slice::from_ref(&c),
                Some(3),
                "s-1"
            ),
            "Keep what's still broken by running `actual check-override --session s-1` in a \
             terminal, in this repository, or ask your agent to fix it.\n\
             Actual stopped blocking it after 3 tries.\n\
             Still broken in src/a.ts:2: \"API calls go through the shared http client\"."
        );
        assert!(let_through(
            ArtifactKind::Diff,
            HookHost::Codex,
            std::slice::from_ref(&c),
            Some(1),
            "s-1"
        )
        .starts_with(
            "Keep what's still broken: reply `actual override R-A-001 accepted`. \
                     Or ask Codex to fix it.\nActual stopped blocking it after 1 try."
        ));
        // Two decisions broken at one place, one of them under two rules and
        // a second, shared title, read as one line naming each title once.
        let mut b = conflict("other", "R-B-001", "Name the plugin by its marketplace");
        b.location = c.location.clone();
        let mut b2 = b.clone();
        b2.rule_id = "R-B-002".to_string();
        let mut d = conflict("dup", "R-D-001", "Name the plugin by its marketplace");
        d.location = c.location.clone();
        let text = let_through(
            ArtifactKind::Diff,
            HookHost::Claude,
            &[c, b, b2, d],
            None,
            "s-1",
        );
        assert!(
            text.ends_with(
                "This turn didn't change them, so Actual didn't send your agent back again.\n\
                 Still broken in src/a.ts:2: \"API calls go through the shared http client\", \
                 \"Name the plugin by its marketplace\"."
            ),
            "{text}"
        );
    }

    /// A conflict every one of whose places an earlier turn left reads as
    /// such, so the user knows this turn didn't cause it.
    #[test]
    fn test_body_names_an_earlier_turns_conflict() {
        let mut c = conflict("doc", "R-A-001", "Shared client");
        c.location = Some(Location {
            outside: None,
            file: "src/a.ts".to_string(),
            line: 2,
            earlier_turn: true,
            digest: None,
            quote: None,
        });
        c.quote = "+  fetch(url)".to_string();
        let body = body(ArtifactKind::Diff, &[c]);
        assert!(
            body.starts_with("src/a.ts, from an earlier turn, still breaks an architecture decision: \"Shared client\". This turn didn't change it.\n"),
            "{body}"
        );
        assert!(body.contains("    src/a.ts:2: \"fetch(url)\""), "{body}");
    }

    /// Long text is cut to its limit with an ellipsis.
    #[test]
    fn test_display_cuts_long_text() {
        assert_eq!(display("abcdef", 4), "abc…");
        assert_eq!(display("abcd", 4), "abcd");
    }

    /// The judge's reason reaches the agent's reply (and so the Codex stop
    /// entry) and the dialog whole, however long, still on one line with its
    /// control characters made spaces. The statement keeps its cap.
    #[test]
    fn test_body_and_dialog_keep_the_whole_reason() {
        let reason = "The plan keeps the new orders service's data in MongoDB, so order \
                      records, which are relational and joined against customers and \
                      payments, would sit outside Postgres, where the other services' \
                      constraints, joins and backups can't reach them, and every report \
                      that joins orders to payments would read two stores.";
        assert!(reason.chars().count() > 300);
        let mut c = conflict("doc", "R-A-001", "Use Postgres for storage");
        c.reason = format!("{reason}\n\u{1b}[2J");
        c.statement = format!(
            "Services store relational data in Postgres{}",
            ".".repeat(120)
        );
        let whole = format!("    Why: {reason} [2J");

        let body = body(ArtifactKind::Plan, std::slice::from_ref(&c));
        assert!(body.lines().any(|line| line == whole), "{body}");
        assert!(!body.contains('\u{1b}'), "{body}");

        let question = dialog_question(ArtifactKind::Plan, std::slice::from_ref(&c));
        assert!(question.lines().any(|line| line == whole), "{question}");
        let statement = display(&c.statement, DIALOG_STATEMENT_MAX);
        assert!(statement.ends_with('…'), "{statement}");
        assert!(question.contains(&statement), "{question}");
    }

    /// Each reason code reads as words, with typed text after it.
    #[test]
    fn test_reason_words_for_each_code() {
        use OverrideReasonCode::*;
        assert_eq!(
            reason_words(Some(Misread), None),
            "the check misread the change"
        );
        assert_eq!(
            reason_words(Some(NotHere), None),
            "the ADR doesn't apply here"
        );
        assert_eq!(reason_words(Some(AdrWrong), None), "the ADR is wrong");
        assert_eq!(
            reason_words(Some(AdrOutdated), Some("v2")),
            "the ADR is out of date: v2"
        );
        assert_eq!(reason_words(Some(Other), Some("in a hurry")), "in a hurry");
        assert_eq!(reason_words(None, Some(" ")), "no reason given");
    }

    /// The dialog stops at six rules even inside the third decision, and a
    /// single decision's link is shown in the dialog and the agent's body.
    #[test]
    fn test_dialog_caps_mid_decision_and_links_one_decision() {
        let sizes = [("a", 4), ("b", 2), ("c", 1)];
        let many: Vec<Conflict> = sizes
            .iter()
            .flat_map(|(slug, n)| {
                (0..*n).map(move |i| conflict(slug, &format!("R-{slug}{i}"), slug))
            })
            .collect();
        let question = dialog_question(ArtifactKind::Diff, &many);
        assert_eq!(question.matches("✗").count(), 6, "{question}");
        assert!(!question.contains("\"c\""), "{question}");
        assert!(question.contains("…and 1 more rule\n"), "{question}");

        let url = "https://app.actual.ai/decisions/x?tab=active&decision=abcdef1";
        let linked: Vec<Conflict> = ["R-1", "R-2"]
            .iter()
            .map(|id| Conflict {
                url: Some(url.to_string()),
                ..conflict("a", id, "A")
            })
            .collect();
        assert!(dialog_question(ArtifactKind::Plan, &linked)
            .ends_with(&format!("{url}\nWhat should happen?")),);
        assert!(body(ArtifactKind::Plan, &linked).contains(&format!("\n{url}\n")));
    }

    /// A rule with no statement is named by its id, and a decision with no
    /// title by its rules.
    #[test]
    fn test_untitled_and_unstated_rules_read_by_id() {
        let mut bare = conflict("a", "R-9", "");
        bare.statement = String::new();
        assert_eq!(rule_line(&bare, 80), "✗ R-9");
        assert_eq!(exceptions(&[bare]), "R-9");
    }

    /// Conflicts an earlier turn left in two files, across two decisions,
    /// read in the plural.
    #[test]
    fn test_body_names_earlier_conflicts_in_two_files() {
        let at = |file: &str| Location {
            outside: None,
            file: file.to_string(),
            line: 1,
            earlier_turn: true,
            digest: None,
            quote: None,
        };
        let mut a = conflict("a", "R-1", "A");
        a.location = Some(at("src/a.ts"));
        let mut b = conflict("b", "R-2", "B");
        b.location = Some(at("src/b.ts"));
        let body = body(ArtifactKind::Diff, &[a, b]);
        assert!(
            body.starts_with("src/a.ts, src/b.ts, from an earlier turn, still break 2 architecture decisions. This turn didn't change them."),
            "{body}"
        );
    }

    /// Conflicts in files changed outside the agent read as such: since the
    /// last turn, from before it ("still"), or a mix of both, counted by
    /// files. Among this turn's own conflicts, only their places are marked.
    #[test]
    fn test_body_names_conflicts_changed_outside_the_agent() {
        use OutsideEdit::{Earlier, SinceLastTurn};
        let at = |id: &str, file: &str, line: u64, outside: Option<OutsideEdit>| Conflict {
            location: Some(Location {
                outside,
                file: file.to_string(),
                line,
                earlier_turn: false,
                digest: None,
                quote: None,
            }),
            quote: "log(key);".to_string(),
            ..conflict("a", id, "A")
        };
        let starts = |conflicts: &[Conflict], headline: &str| {
            let text = body(ArtifactKind::Diff, conflicts);
            assert!(text.starts_with(headline), "{text}");
            text
        };
        // Two rules at two places in one file: "it", the file.
        let text = starts(
            &[at("R-1", "a.rs", 1, Some(SinceLastTurn)), at("R-2", "a.rs", 4, Some(SinceLastTurn))],
            "a.rs, changed outside the agent since the last turn, breaks an architecture decision: \"A\". This turn didn't change it.",
        );
        assert!(
            text.contains("a.rs:4 (changed outside the agent): \"log(key);\""),
            "{text}"
        );
        starts(
            &[at("R-1", "a.rs", 1, Some(Earlier)), at("R-2", "b.rs", 1, Some(Earlier))],
            "a.rs, b.rs, changed outside the agent, still break an architecture decision: \"A\". This turn didn't change them.",
        );
        starts(
            &[at("R-1", "a.rs", 1, Some(SinceLastTurn)), at("R-2", "b.rs", 1, Some(Earlier))],
            "a.rs, b.rs, changed outside the agent, break an architecture decision: \"A\". This turn didn't change them.",
        );
        // One an earlier turn left, one the user's: neither label, but the
        // turn still didn't change them, and the user's place is marked.
        let mut earlier = at("R-2", "b.rs", 3, None);
        earlier.location.as_mut().unwrap().earlier_turn = true;
        let text = starts(
            &[at("R-1", "a.rs", 1, Some(SinceLastTurn)), earlier],
            "a.rs, b.rs still break an architecture decision: \"A\". This turn didn't change them.",
        );
        assert!(
            text.contains("a.rs:1 (changed outside the agent)") && text.contains("b.rs:3: "),
            "{text}"
        );
        // With this turn's own conflict, the general headline; the user's
        // place is still marked, in the dialog too.
        let mixed = [
            at("R-1", "a.rs", 1, Some(SinceLastTurn)),
            at("R-2", "b.rs", 2, None),
        ];
        let text = starts(
            &mixed,
            "The changes in this working tree break an architecture decision",
        );
        assert!(
            text.contains("a.rs:1 (changed outside the agent): ") && text.contains("b.rs:2: "),
            "{text}"
        );
        let question = dialog_question(ArtifactKind::Diff, &mixed);
        assert!(
            question.contains("a.rs:1 (changed outside the agent)"),
            "{question}"
        );
        assert!(!question.contains("b.rs:2 ("), "{question}");
    }
}
