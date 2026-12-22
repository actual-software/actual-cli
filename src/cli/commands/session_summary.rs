//! `actual session summary`: one line on what Actual AI did in a coding
//! session, for a Claude Code `Stop` hook.
//!
//! # Design
//!
//! **One line, built from clauses.** "3 of 12 ADRs added to context" and "2
//! areas with no ADR" are joined by " · ", and [`line`] is the one place that
//! builds the line, for plain output, `--json` and the hook alike. A session
//! that added no ADR and worked only where none applies gets one clause for
//! both, "no ADR covers the 3 areas you worked in". One that also worked in a
//! covered area keeps the count, "0 of 12 ADRs added to context · 2 areas with
//! no ADR", because its gaps are not every area it worked in. A rule set
//! holding no decision has no line.
//!
//! **A rule set that can't be read.** The checks still count their rounds
//! then, as not checked, so the summary still shows them: the line is
//! "couldn't read the rules", with the checks clause when there is one, and
//! `--json` adds the read error as `rules_error`; plain direct mode prints it
//! on stderr. X and Y are 0, since there is no rule set to count them against.
//!
//! **X and Y.** X is the decisions [`super::brief_ledger`] recorded as added to
//! the context of this session's agents. Y is the decisions the rule set can
//! add to context at all, [`ScopeIndex::decision_keys`]. Both use the key
//! `rules brief` groups by, and X counts only recorded decisions that are still
//! in Y, so a rule set edited mid-session can lower X but never lift it past Y.
//!
//! **Gaps.** The folders the same record noted as worked in with no decision
//! governing any of their files. Their names stay on the machine: `--json`
//! lists them, and nothing sends them anywhere. Every other folder it noted
//! is covered, even when `--limit 0` or a budget too small for any rule
//! briefed nothing there.
//!
//! **What it cost in context.** A clause of its own, second, estimates what
//! Actual added to the agents' context this session, briefs and the gates'
//! replies together: "3 of 12 ADRs added to context · briefs and checks added
//! about 1.6k tokens". It names its sources because the CLI counts only what
//! it adds itself. It stands apart from the ADR count because it is not that
//! count's cost alone, and it is left out until Actual added anything. The
//! record counts characters ([`super::brief_ledger`]'s `context_chars`), and
//! [`CHARS_PER_TOKEN`] turns them into tokens, so the figure is an estimate.
//! `--json` gives the characters by source under `context`. The estimate never
//! makes the hook speak: two lines that differ only in it count as the same.
//!
//! **Shown when it changes.** A plugin cannot speak once at the end of a
//! session, so the hook speaks at the end of a response, when a decision was
//! added or a gap found and the line differs from the one the user last saw.
//! The record's `last_reported` holds the counts behind that line, and it is
//! updated under the record's lock before the line is printed. A run that
//! cannot take the lock prints nothing, so two runs at once report a change
//! once.
//!
//! **Keyed on what it is given.** The rules directory is `--rules-dir`, else
//! `<repo>/.actual/rules` with the repository from `--repo` or the working
//! directory, which is how `impl-check` resolves it in the same hook. The
//! envelope's `cwd` follows the agent's `cd`, so [`StopEnvelope`] has no such
//! field.
//!
//! **Fail open under `--claude-hook`.** An unreadable envelope, no session,
//! nothing new to say: each prints nothing and exits 0. There is no network,
//! runner or model call, and a cold index is built on the spot, as `rules
//! brief` builds it.
//!
//! [`ScopeIndex::decision_keys`]: crate::rules::scope::ScopeIndex::decision_keys

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cli::args::{SessionAction, SessionArgs, SessionSummaryArgs};
use crate::cli::commands::brief_ledger::{self, BriefLedger, ContextChars, LedgerKey, Reported};
use crate::cli::commands::governance_session::{self, CheckCounts, GovernanceSession, LastCheck};
use crate::cli::commands::rules_brief;
use crate::cli::ui::theme;
use crate::error::ActualError;
use crate::rules::brief::CHARS_PER_TOKEN;
use crate::rules::scope;

/// The one field this command reads from a `Stop` envelope. Every other
/// field is ignored, so a newer envelope still deserializes.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct StopEnvelope {
    session_id: Option<String>,
}

/// `--json`: X, Y and the gaps, what they count, and the line itself.
#[derive(Serialize)]
struct SummaryJson<'a> {
    x: usize,
    y: usize,
    /// The decisions X counted.
    decisions: Vec<&'a str>,
    gaps: usize,
    /// The folders `gaps` counted, sorted.
    areas_without_adr: Vec<&'a str>,
    /// How this session's check rounds ended, and its exceptions.
    checks: CheckCounts,
    exceptions: usize,
    exceptions_from_terminal: usize,
    /// The session's turn now, and its latest check round, so the plugin can
    /// show that round's outcome once, in the turn it ran.
    turn: u64,
    last_check: Option<LastCheck>,
    /// The transcript row for `last_check` when it ran in this turn and its
    /// outcome is worth a row (passed, fixed, let through), else `null`.
    last_check_row: Option<String>,
    /// What plain output prints, or `null` when it prints nothing.
    line: Option<String>,
    /// Why the rule set couldn't be read, when it couldn't. X and Y are then 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    rules_error: Option<String>,
    /// What Actual added to the agents' context this session.
    context: ContextJson,
}

/// `--json`'s `context`: characters by source, their total, and the token
/// estimate the line shows.
#[derive(Serialize)]
struct ContextJson {
    brief_chars: usize,
    plan_check_chars: usize,
    impl_check_chars: usize,
    total_chars: usize,
    /// `total_chars` over [`CHARS_PER_TOKEN`], rounded: an estimate.
    estimated_tokens: usize,
}

impl ContextJson {
    fn of(chars: &ContextChars) -> Self {
        Self {
            brief_chars: chars.brief,
            plan_check_chars: chars.plan_check,
            impl_check_chars: chars.impl_check,
            total_chars: chars.total(),
            estimated_tokens: estimated_tokens(chars.total()),
        }
    }
}

pub fn exec(args: &SessionArgs) -> Result<(), ActualError> {
    match &args.action {
        SessionAction::Summary(summary) => exec_summary(summary),
    }
}

fn exec_summary(args: &SessionSummaryArgs) -> Result<(), ActualError> {
    if args.claude_hook {
        return emit(hook_line(&rules_brief::read_stdin(), args));
    }
    if args.codex_hook {
        return emit(hook_line(&rules_brief::read_stdin(), args).map(|line| codex_reply(&line)));
    }
    let Some(session_id) = args.session.as_deref() else {
        return Err(ActualError::ConfigError(
            "session summary needs --session, or --claude-hook with an envelope on stdin"
                .to_string(),
        ));
    };
    emit(direct_output(session_id, args)?)
}

/// The line as a Codex `Stop` hook reply. Codex reads a `Stop` hook's stdout
/// as JSON and rejects plain text, and shows a `systemMessage` to the user
/// without adding it to the model's context, which is what the band above
/// Claude Code's prompt does.
pub(crate) fn codex_reply(line: &str) -> String {
    serde_json::json!({ "systemMessage": line }).to_string()
}

/// Print the line, or nothing. Split out so the decision to stay silent is
/// testable without a process boundary.
fn emit(line: Option<String>) -> Result<(), ActualError> {
    if let Some(line) = line {
        super::write_stdout(format_args!("{line}\n"))?;
    }
    Ok(())
}

/// The hook's line for one `Stop` envelope, or `None` for silence. Every
/// failure is `None`, so nothing here can become a non-zero exit.
pub(crate) fn hook_line(raw: &str, args: &SessionSummaryArgs) -> Option<String> {
    let envelope: StopEnvelope = serde_json::from_str(raw).ok()?;
    let Some(session_id) = envelope.session_id.filter(|id| !id.is_empty()) else {
        // Not `?`: CodeQL reads that early return as the session id reaching `emit`.
        return None;
    };
    let (root, rules_dir) = locate(args);
    let dir = brief_ledger::ledger_dir()?;
    let key_dir = rules_brief::resolve(&rules_dir);
    let key = LedgerKey {
        session_id: &session_id,
        rules_dir: &key_dir,
    };

    // Most responses have nothing new to say, so that is settled before the
    // rule set is read or the lock is taken.
    let recorded = brief_ledger::load(&dir, &key);
    let session = governance_session::load(&session_id, &rules_dir);
    if recorded.briefed.is_empty()
        && recorded.gaps().next().is_none()
        && checks_of(&session) == (CheckCounts::default(), 0, 0)
    {
        return None;
    }
    // A rule set that can't be read still shows the checks (#1140).
    let decisions = rule_set_decisions(&root, &rules_dir).ok();
    due(&recorded, decisions.as_ref(), &session)?;

    let mut shown = None;
    brief_ledger::update(&dir, &key, |ledger| {
        shown = due(ledger, decisions.as_ref(), &session);
        if shown.is_some() {
            ledger.last_reported = shown;
        }
    });
    line(shown?)
}

/// Direct mode: the line for `session_id` as it stands, or its counts as
/// JSON. It only reads, so a debugging run never changes what the hook says
/// next.
fn direct_output(
    session_id: &str,
    args: &SessionSummaryArgs,
) -> Result<Option<String>, ActualError> {
    let located = match args.host {
        Some(host) => crate::cli::commands::hook::governed_from(
            host,
            crate::cli::commands::sync::resolve_cwd(),
        ),
        None => Some(locate(args)),
    };
    // Where the host's hooks are off or nothing is governed there is no line,
    // and `--json` says so in the same shape.
    let Some((root, rules_dir)) = located else {
        return Ok(args.json.then(|| r#"{"line": null}"#.to_string()));
    };
    // A rule set that can't be read still shows the checks, and `--json` says
    // why (#1140).
    let (decisions, rules_error) = match rule_set_decisions(&root, &rules_dir) {
        Ok(decisions) => (Some(decisions), None),
        Err(e) => (None, Some(e.to_string())),
    };
    let recorded = brief_ledger::ledger_dir()
        .map(|dir| {
            brief_ledger::load(
                &dir,
                &LedgerKey {
                    session_id,
                    rules_dir: &rules_brief::resolve(&rules_dir),
                },
            )
        })
        .unwrap_or_default();
    let session = governance_session::load(session_id, &rules_dir);
    let now = counts(&recorded, decisions.as_ref(), &session);

    if args.json {
        let counted: Vec<&str> = decisions
            .as_ref()
            .map(|decisions| added(&recorded, decisions).map(String::as_str).collect())
            .unwrap_or_default();
        let json = serde_json::to_string_pretty(&SummaryJson {
            x: now.added,
            y: now.available,
            decisions: counted,
            gaps: now.gaps,
            areas_without_adr: recorded.gaps().collect(),
            checks: now.checks,
            exceptions: now.exceptions,
            exceptions_from_terminal: now.from_terminal,
            turn: session.turn,
            last_check_row: session
                .last_check
                .as_ref()
                .filter(|last| last.turn == session.turn)
                .and_then(check_row),
            last_check: session.last_check.clone(),
            line: line(now),
            rules_error,
            context: ContextJson::of(&recorded.context_chars),
        })
        .expect("session summary is serializable — this is a programmer error");
        return Ok(Some(json));
    }
    if let Some(error) = rules_error {
        eprintln!("{} {error}", theme::warning("warning:"));
    }
    Ok(line(now))
}

/// One transcript row as the plugins write it: a bar, the state in capitals
/// padded to one width so a column of rows lines up, then what it came to.
pub(crate) fn transcript_row(state: &str, detail: &str) -> String {
    format!("\u{258c} {state:<11}  {detail}")
}

/// `1 rule`, `2 rules`.
fn counted(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// The row a check round gets once it settles: a pass, a fix, or the round
/// limit letting the turn through. A block raises its own dialog instead.
fn check_row(last: &LastCheck) -> Option<String> {
    let (n, k) = (last.rules_total, last.rules_checked);
    let rules = if k < n {
        format!("{k} of {} checked", counted(n, "rule"))
    } else {
        format!("{} checked", counted(k, "rule"))
    };
    let what = if last.gate == "plan" {
        "the plan follows"
    } else {
        "this turn's changes follow"
    };
    Some(match last.outcome {
        governance_session::CheckOutcome::Passed => {
            transcript_row("PASSED", &format!("{what} your ADRs \u{b7} {rules}"))
        }
        governance_session::CheckOutcome::Fixed => {
            transcript_row("FIXED", &format!("{what} your ADRs now \u{b7} {rules}"))
        }
        governance_session::CheckOutcome::LetThrough => {
            let adrs: Vec<String> = last.adrs.iter().map(|t| format!("\"{t}\"")).collect();
            let adrs = if adrs.is_empty() {
                "a decision".to_string()
            } else {
                adrs.join(", ")
            };
            transcript_row(
                "LET THROUGH",
                &format!("{adrs} still broken; the agent wasn't sent back"),
            )
        }
        _ => return None,
    })
}

/// The repository root and the rules directory, resolved the way `impl-check`
/// resolves them beside this command in the same hook.
fn locate(args: &SessionSummaryArgs) -> (PathBuf, PathBuf) {
    let root = args
        .repo
        .clone()
        .unwrap_or_else(crate::cli::commands::sync::resolve_cwd);
    let rules_dir = args
        .rules_dir
        .clone()
        .unwrap_or_else(|| crate::rules::rules_dir(&root));
    (root, rules_dir)
}

/// The decisions the rule set can add to context: Y's members.
fn rule_set_decisions(root: &Path, rules_dir: &Path) -> Result<BTreeSet<String>, ActualError> {
    Ok(scope::resolve_in(rules_dir, root, false)?
        .index
        .decision_keys())
}

/// The recorded decisions the rule set still holds: X's members.
fn added<'a>(
    recorded: &'a BriefLedger,
    decisions: &'a BTreeSet<String>,
) -> impl Iterator<Item = &'a String> {
    recorded.briefed.intersection(decisions)
}

/// How the session's check rounds ended, and how many decisions it kept an
/// exception for (the overridden rules' documents, as the exception row names
/// them).
fn checks_of(session: &GovernanceSession) -> (CheckCounts, usize, usize) {
    let decisions = |terminal_only: bool| {
        let mut slugs: Vec<&str> = session
            .overrides
            .iter()
            .filter(|o| !terminal_only || o.source == governance_session::OverrideSource::Terminal)
            .map(|o| {
                o.key
                    .split_once("::")
                    .map_or(o.key.as_str(), |(slug, _)| slug)
            })
            .collect();
        slugs.sort_unstable();
        slugs.dedup();
        slugs.len()
    };
    (session.checks, decisions(false), decisions(true))
}

/// X, Y, the gaps, the covered folders and the checks for one record against
/// one rule set, or against none when it couldn't be read.
fn counts(
    recorded: &BriefLedger,
    decisions: Option<&BTreeSet<String>>,
    session: &GovernanceSession,
) -> Reported {
    let (checks, exceptions, from_terminal) = checks_of(session);
    let none = BTreeSet::new();
    let rule_set = decisions.unwrap_or(&none);
    Reported {
        added: added(recorded, rule_set).count(),
        available: rule_set.len(),
        gaps: recorded.gaps().count(),
        covered: recorded.covered_folders.len(),
        checks,
        exceptions,
        from_terminal,
        rules_unreadable: decisions.is_none(),
        context_chars: recorded.context_chars.total(),
    }
}

/// The counts to show, when they are worth showing: a decision was added, a
/// gap found or a check counted, and the line differs from the one built from
/// the counts last shown.
fn due(
    recorded: &BriefLedger,
    decisions: Option<&BTreeSet<String>>,
    session: &GovernanceSession,
) -> Option<Reported> {
    let now = counts(recorded, decisions, session);
    if now.added == 0 && now.gaps == 0 && checks_clause(now).is_none() {
        return None;
    }
    // The estimate is left out of the comparison, and the record never
    // stores it, so it never makes the line due.
    let text = line(Reported {
        context_chars: 0,
        ..now
    })?;
    (recorded.last_reported.and_then(line) != Some(text)).then_some(now)
}

/// The summary line for `counts`, or `None` when the rule set holds no
/// decision. When it couldn't be read, the line says so, beside the checks.
fn line(counts: Reported) -> Option<String> {
    if counts.rules_unreadable {
        let clauses: Vec<String> = [
            Some("couldn't read the rules".to_string()),
            context_clause(counts),
            checks_clause(counts),
        ]
        .into_iter()
        .flatten()
        .collect();
        return Some(format!("Actual AI: {}", clauses.join(" · ")));
    }
    if counts.available == 0 {
        return None;
    }
    let checks = checks_clause(counts);
    let context = context_clause(counts);
    let clauses = match (counts.added, counts.gaps, counts.covered) {
        (0, gaps, 0) if gaps > 0 && checks.is_none() => {
            vec![Some(uncovered_clause(gaps)), context]
        }
        (_, 0, _) => vec![Some(added_clause(counts)), context, checks],
        (_, gaps, _) => vec![
            Some(added_clause(counts)),
            context,
            checks,
            Some(gaps_clause(gaps)),
        ],
    };
    let clauses: Vec<String> = clauses.into_iter().flatten().collect();
    Some(format!("Actual AI: {}", clauses.join(" · ")))
}

/// "checks: 1 let through · 1 exception · 2 passed": how the session's
/// check rounds ended, most urgent first, without the empty ones. `None`
/// before any check or exception.
fn checks_clause(counts: Reported) -> Option<String> {
    let c = counts.checks;
    let parts: Vec<String> = [
        (c.let_through as usize, "let through", "let through"),
        (c.not_checked as usize, "not checked", "not checked"),
        (counts.exceptions, "exception", "exceptions"),
        (c.fixed as usize, "fixed", "fixed"),
        (c.passed as usize, "passed", "passed"),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| {
        let part = format!("{n} {}", if n == 1 { one } else { many });
        // An exception recorded outside the session is named apart: the
        // session never asked the user about it.
        if one == "exception" && counts.from_terminal > 0 {
            format!("{part} ({} from a terminal)", counts.from_terminal)
        } else {
            part
        }
    })
    .collect();
    if parts.is_empty() {
        return None;
    }
    Some(format!("checks: {}", parts.join(" · ")))
}

/// "3 of 12 ADRs added to context", with "ADR" singular when Y is 1.
fn added_clause(counts: Reported) -> String {
    let noun = if counts.available == 1 { "ADR" } else { "ADRs" };
    format!(
        "{} of {} {noun} added to context",
        counts.added, counts.available
    )
}

/// "briefs and checks added about 1.6k tokens": what the CLI put in the
/// agents' context, briefs and check replies together, so it stands apart from
/// the ADR count rather than reading as that count's cost. `None` before Actual
/// added anything.
fn context_clause(counts: Reported) -> Option<String> {
    (counts.context_chars > 0).then(|| {
        format!(
            "briefs and checks added about {} tokens",
            token_figure(estimated_tokens(counts.context_chars))
        )
    })
}

/// `chars` as tokens at [`CHARS_PER_TOKEN`], rounded to the nearest: an
/// estimate, since Actual counts characters and never tokenizes.
fn estimated_tokens(chars: usize) -> usize {
    (chars as f64 / CHARS_PER_TOKEN).round() as usize
}

/// "420", "1.6k", "16k": short enough for the line, and no more precise than
/// an estimate deserves. One decimal under 10k, whole thousands above, and
/// "1k" rather than "1.0k".
fn token_figure(tokens: usize) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    // In whole numbers, so a figure on a rounding edge is not at the mercy
    // of floating point.
    let tenths = (tokens + 50) / 100;
    match (tenths < 100, tenths % 10) {
        (true, 0) => format!("{}k", tenths / 10),
        (true, tenth) => format!("{}.{tenth}k", tenths / 10),
        (false, _) => format!("{}k", (tokens + 500) / 1000),
    }
}

/// "2 areas with no ADR", or "1 area with no ADR".
fn gaps_clause(gaps: usize) -> String {
    let noun = if gaps == 1 { "area" } else { "areas" };
    format!("{gaps} {noun} with no ADR")
}

/// "no ADR covers the 3 areas you worked in", or "the area" for one.
fn uncovered_clause(gaps: usize) -> String {
    if gaps == 1 {
        "no ADR covers the area you worked in".to_string()
    } else {
        format!("no ADR covers the {gaps} areas you worked in")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::{tempdir, TempDir};

    use crate::testutil::{EnvGuard, ENV_MUTEX};

    const ALGORITHM: &str =
        "# Adopt RS256: Algorithm\n\nThese rules are ALWAYS ACTIVE for signing.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n";
    const EXPIRY: &str =
        "# Adopt RS256: Expiry\n\nThese rules are ALWAYS ACTIVE for signing.\n\n### Rules\n\n- **R-A-002** MUST NOT: issue a token without an expiry.\n";
    const PINNING: &str =
        "# Pin Providers\n\nThese rules are ALWAYS ACTIVE for Terraform.\n\n### Rules\n\n- **R-B-001** MUST: pin every provider.\n";
    const ADVICE: &str =
        "# Advise Caching: Reads\n\nThese rules are ALWAYS ACTIVE for reads.\n\n### Rules\n\n- **R-C-001** SHOULD: cache reads.\n";

    /// Two decisions that can be added to context, "Adopt RS256" (two
    /// documents) and "provider-pinning" (a title naming no decision), and
    /// one that states only advice and never can.
    fn repo() -> TempDir {
        repo_with(&[
            ("signing-algorithm.md", ALGORITHM),
            ("signing-expiry.md", EXPIRY),
            ("provider-pinning.md", PINNING),
            ("caching-reads.md", ADVICE),
        ])
    }

    fn repo_with(files: &[(&str, &str)]) -> TempDir {
        let root = tempdir().unwrap();
        let dir = crate::rules::rules_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        root
    }

    fn hook_args(root: &Path) -> SessionSummaryArgs {
        SessionSummaryArgs {
            host: None,
            claude_hook: true,
            codex_hook: false,
            session: None,
            repo: Some(root.to_path_buf()),
            rules_dir: None,
            json: false,
        }
    }

    fn direct_args(root: &Path) -> SessionSummaryArgs {
        SessionSummaryArgs {
            host: None,
            claude_hook: false,
            codex_hook: false,
            session: Some("s1".to_string()),
            ..hook_args(root)
        }
    }

    fn json_args(root: &Path) -> SessionSummaryArgs {
        SessionSummaryArgs {
            host: None,
            json: true,
            ..direct_args(root)
        }
    }

    /// A `Stop` envelope as Claude Code sends it. Its `cwd` names somewhere
    /// else on purpose: the summary must not read it.
    fn stop(session_id: &str) -> String {
        serde_json::json!({
            "session_id": session_id,
            "transcript_path": "/tmp/transcript.jsonl",
            "cwd": "/somewhere/else",
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        })
        .to_string()
    }

    /// The key `rules brief` writes the record under for `root`'s rule set.
    fn key_dir(root: &Path) -> PathBuf {
        rules_brief::resolve(&crate::rules::rules_dir(root))
    }

    /// Record `decisions` as briefed in session `s1`, as `rules brief` does.
    fn brief(root: &Path, decisions: &[&str]) {
        let dir = brief_ledger::ledger_dir().unwrap();
        let rules_dir = key_dir(root);
        let key = LedgerKey {
            session_id: "s1",
            rules_dir: &rules_dir,
        };
        brief_ledger::record(&dir, &key, decisions.iter().copied());
    }

    /// Note `folder` in session `s1`, covered or a gap, as `rules brief` does.
    fn work_in(root: &Path, folder: &str, covered: bool) {
        let dir = brief_ledger::ledger_dir().unwrap();
        let rules_dir = key_dir(root);
        let key = LedgerKey {
            session_id: "s1",
            rules_dir: &rules_dir,
        };
        brief_ledger::record_folder(&dir, &key, folder, covered);
    }

    /// Count `n` rounds in session `s1` that couldn't be checked, as
    /// `plan-check` and `impl-check` do when the rules can't be read.
    fn not_checked(rules_dir: &Path, n: usize) {
        for _ in 0..n {
            governance_session::record_check(
                "s1",
                rules_dir,
                crate::rules::check::ArtifactKind::Plan,
                governance_session::CheckOutcome::NotChecked,
                Vec::new(),
                (0, 0),
            );
        }
    }

    /// A repository whose rules folder is a file, so it can't be read.
    fn repo_with_unreadable_rules() -> TempDir {
        let root = tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".actual")).unwrap();
        std::fs::write(crate::rules::rules_dir(root.path()), "not a directory").unwrap();
        root
    }

    fn recorded(root: &Path) -> BriefLedger {
        let rules_dir = key_dir(root);
        brief_ledger::load(
            &brief_ledger::ledger_dir().unwrap(),
            &LedgerKey {
                session_id: "s1",
                rules_dir: &rules_dir,
            },
        )
    }

    fn json(root: &Path) -> serde_json::Value {
        let text = direct_output("s1", &json_args(root)).unwrap().unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// Run `body` with the config directory pointed at a scratch one, so no
    /// test reads or writes the machine's own session records.
    fn with_scratch_config(body: impl FnOnce()) {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _file = EnvGuard::remove("ACTUAL_CONFIG");
        body();
    }

    /// `--json`'s `context` for a session Actual added nothing to.
    fn no_context() -> serde_json::Value {
        serde_json::json!({
            "brief_chars": 0,
            "plan_check_chars": 0,
            "impl_check_chars": 0,
            "total_chars": 0,
            "estimated_tokens": 0
        })
    }

    /// Count `chars` of brief and of each gate's replies in session `s1`, as
    /// `rules brief` and the gates do.
    fn add_context(root: &Path, brief: usize, plan: usize, diff: usize) {
        let dir = brief_ledger::ledger_dir().unwrap();
        let rules_dir = key_dir(root);
        let key = LedgerKey {
            session_id: "s1",
            rules_dir: &rules_dir,
        };
        brief_ledger::record_brief(&dir, &key, std::iter::empty(), brief, false, 0);
        brief_ledger::record_check_message(
            &dir,
            &key,
            crate::rules::check::ArtifactKind::Plan,
            plan,
        );
        brief_ledger::record_check_message(
            &dir,
            &key,
            crate::rules::check::ArtifactKind::Diff,
            diff,
        );
    }

    // ── the line ─────────────────────────────────────────────────────────

    /// The line for a session that worked in no covered folder.
    fn shown(added: usize, available: usize, gaps: usize) -> Option<String> {
        line(Reported {
            added,
            available,
            gaps,
            covered: 0,
            checks: Default::default(),
            exceptions: 0,
            from_terminal: 0,
            rules_unreadable: false,
            context_chars: 0,
        })
    }

    #[test]
    fn test_the_codex_reply_is_only_a_system_message() {
        let reply: serde_json::Value =
            serde_json::from_str(&codex_reply("Actual AI: 1 of 2 ADRs added to context")).unwrap();
        assert_eq!(
            reply,
            serde_json::json!({"systemMessage": "Actual AI: 1 of 2 ADRs added to context"})
        );
    }

    /// The estimate is its own clause, second, once Actual added anything to
    /// context, at 2.62 characters a token, short enough for the line.
    #[test]
    fn test_the_added_clause_carries_the_token_estimate() {
        let with = |context_chars: usize| {
            line(Reported {
                added: 3,
                available: 12,
                context_chars,
                ..Reported::default()
            })
            .unwrap()
        };
        assert_eq!(with(0), "Actual AI: 3 of 12 ADRs added to context");
        assert_eq!(
            with(1100),
            "Actual AI: 3 of 12 ADRs added to context · briefs and checks added about 420 tokens"
        );
        assert_eq!(
            with(4192),
            "Actual AI: 3 of 12 ADRs added to context · briefs and checks added about 1.6k tokens"
        );
        assert_eq!(
            with(2620),
            "Actual AI: 3 of 12 ADRs added to context · briefs and checks added about 1k tokens"
        );
        assert_eq!(
            with(52_400),
            "Actual AI: 3 of 12 ADRs added to context · briefs and checks added about 20k tokens"
        );
        // Second in every form, ahead of the checks and the gaps.
        let mut counts = Reported {
            added: 0,
            available: 12,
            gaps: 2,
            context_chars: 2620,
            ..Reported::default()
        };
        assert_eq!(
            line(counts).unwrap(),
            "Actual AI: no ADR covers the 2 areas you worked in · briefs and checks added about 1k tokens"
        );
        counts.covered = 1;
        counts.checks.passed = 1;
        assert_eq!(
            line(counts).unwrap(),
            "Actual AI: 0 of 12 ADRs added to context · briefs and checks added about 1k tokens · checks: 1 passed · 2 areas with no ADR"
        );
        counts.rules_unreadable = true;
        assert_eq!(
            line(counts).unwrap(),
            "Actual AI: couldn't read the rules · briefs and checks added about 1k tokens · checks: 1 passed"
        );
    }

    #[test]
    fn test_token_figures_round_to_what_an_estimate_deserves() {
        assert_eq!(estimated_tokens(262), 100);
        assert_eq!(estimated_tokens(0), 0);
        for (tokens, figure) in [
            (0, "0"),
            (999, "999"),
            (1000, "1k"),
            (1049, "1k"),
            (1050, "1.1k"),
            (9949, "9.9k"),
            (9950, "10k"),
            (123_456, "123k"),
        ] {
            assert_eq!(token_figure(tokens), figure, "{tokens}");
        }
    }

    /// The gaps stand alone only when they are every area the session worked
    /// in: nothing added and no folder covered.
    #[test]
    fn test_the_line_takes_every_form() {
        for (added, gaps, covered, expected) in [
            (
                3,
                2,
                0,
                "Actual AI: 3 of 12 ADRs added to context · 2 areas with no ADR",
            ),
            (
                3,
                1,
                2,
                "Actual AI: 3 of 12 ADRs added to context · 1 area with no ADR",
            ),
            (3, 0, 2, "Actual AI: 3 of 12 ADRs added to context"),
            (
                0,
                2,
                1,
                "Actual AI: 0 of 12 ADRs added to context · 2 areas with no ADR",
            ),
            (
                0,
                1,
                3,
                "Actual AI: 0 of 12 ADRs added to context · 1 area with no ADR",
            ),
            (
                0,
                3,
                0,
                "Actual AI: no ADR covers the 3 areas you worked in",
            ),
            (0, 1, 0, "Actual AI: no ADR covers the area you worked in"),
            (0, 0, 1, "Actual AI: 0 of 12 ADRs added to context"),
            (0, 0, 0, "Actual AI: 0 of 12 ADRs added to context"),
        ] {
            let counts = Reported {
                added,
                available: 12,
                gaps,
                covered,
                checks: Default::default(),
                exceptions: 0,
                from_terminal: 0,
                rules_unreadable: false,
                context_chars: 0,
            };
            assert_eq!(line(counts).as_deref(), Some(expected), "{counts:?}");
        }
    }

    #[test]
    fn test_adrs_is_singular_only_when_y_is_one() {
        assert_eq!(
            shown(1, 1, 0).as_deref(),
            Some("Actual AI: 1 of 1 ADR added to context")
        );
        assert_eq!(
            shown(0, 1, 0).as_deref(),
            Some("Actual AI: 0 of 1 ADR added to context")
        );
        assert_eq!(
            shown(1, 1, 2).as_deref(),
            Some("Actual AI: 1 of 1 ADR added to context · 2 areas with no ADR")
        );
        assert_eq!(
            shown(1, 2, 0).as_deref(),
            Some("Actual AI: 1 of 2 ADRs added to context")
        );
    }

    /// The checks clause lists outcomes most urgent first, singular for one,
    /// leaves out empty ones, and comes before the areas with no ADR. A
    /// session that only checked (nothing added, no gap) still has a line.
    #[test]
    fn test_the_checks_clause_orders_by_urgency() {
        let checks = |passed, fixed, let_through, not_checked| governance_session::CheckCounts {
            passed,
            fixed,
            let_through,
            not_checked,
        };
        let all = Reported {
            added: 1,
            available: 2,
            gaps: 2,
            covered: 1,
            checks: checks(3, 1, 1, 2),
            exceptions: 1,
            from_terminal: 0,
            rules_unreadable: false,
            context_chars: 0,
        };
        assert_eq!(
            line(all).as_deref(),
            Some(
                "Actual AI: 1 of 2 ADRs added to context · checks: 1 let through · \
                 2 not checked · 1 exception · 1 fixed · 3 passed · 2 areas with no ADR"
            )
        );
        let one = Reported {
            available: 2,
            gaps: 1,
            checks: checks(1, 0, 0, 0),
            exceptions: 2,
            from_terminal: 1,
            ..Reported::default()
        };
        assert_eq!(
            line(one).as_deref(),
            Some(
                "Actual AI: 0 of 2 ADRs added to context · checks: 2 exceptions \
                 (1 from a terminal) · 1 passed · 1 area with no ADR"
            )
        );
    }

    /// Exceptions count decisions, not rules, and say how many were kept
    /// from a terminal.
    #[test]
    fn test_exceptions_count_decisions_and_terminal_ones() {
        use governance_session::OverrideSource::*;
        let mut session = GovernanceSession::default();
        session.overrides = [
            ("a::R-1", Terminal),
            ("a::R-2", SessionDialog),
            ("b::R-1", SessionPrompt),
        ]
        .into_iter()
        .map(|(key, source)| governance_session::Override {
            key: key.to_string(),
            reason: None,
            at: chrono::Utc::now(),
            round: 1,
            source,
            gate: None,
            reason_code: None,
            turn: 0,
            announced: true,
        })
        .collect();
        let (_, exceptions, from_terminal) = checks_of(&session);
        assert_eq!((exceptions, from_terminal), (2, 1));
    }

    /// No rule set, or one holding no decision, has no line, whatever the
    /// record holds.
    #[test]
    fn test_there_is_no_line_without_a_decision_to_add() {
        for (added, gaps) in [(0, 0), (0, 2), (1, 0)] {
            assert_eq!(shown(added, 0, gaps), None, "{added} added, {gaps} gaps");
        }
    }

    /// A rule set that couldn't be read says so, beside the checks when
    /// there are any (#1140).
    #[test]
    fn test_the_line_says_when_the_rules_could_not_be_read() {
        let unreadable = Reported {
            rules_unreadable: true,
            ..Reported::default()
        };
        assert_eq!(
            line(unreadable).as_deref(),
            Some("Actual AI: couldn't read the rules")
        );
        let with_checks = Reported {
            checks: governance_session::CheckCounts {
                not_checked: 2,
                ..Default::default()
            },
            ..unreadable
        };
        assert_eq!(
            line(with_checks).as_deref(),
            Some("Actual AI: couldn't read the rules · checks: 2 not checked")
        );
    }

    /// When the rules couldn't be read, the line leaves out the gaps and the
    /// covered folders, since both are measured against the rule set.
    #[test]
    fn test_the_line_leaves_out_gaps_when_the_rules_could_not_be_read() {
        let counts = Reported {
            gaps: 2,
            covered: 1,
            checks: governance_session::CheckCounts {
                not_checked: 1,
                ..Default::default()
            },
            rules_unreadable: true,
            ..Reported::default()
        };
        assert_eq!(
            line(counts).as_deref(),
            Some("Actual AI: couldn't read the rules · checks: 1 not checked")
        );
    }

    // ── the hook ─────────────────────────────────────────────────────────

    /// The first response after a decision is briefed shows the count, and
    /// records it as shown; the next response, with nothing new, is silent.
    #[test]
    fn test_the_hook_reports_a_change_once() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);

            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 2 ADRs added to context")
            );
            assert_eq!(
                recorded(root.path()).last_reported,
                Some(Reported {
                    added: 1,
                    available: 2,
                    gaps: 0,
                    covered: 0,
                    checks: Default::default(),
                    exceptions: 0,
                    from_terminal: 0,
                    rules_unreadable: false,
                    context_chars: 0,
                })
            );
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        });
    }

    /// The hook's line carries the estimate, but the estimate alone never
    /// makes the hook speak again: more context with nothing else new is
    /// silence.
    #[test]
    fn test_the_estimate_rides_along_but_never_makes_the_hook_speak() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            add_context(root.path(), 2620, 0, 0);

            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 2 ADRs added to context · briefs and checks added about 1k tokens")
            );
            add_context(root.path(), 0, 5240, 0);
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        });
    }

    /// `--json` gives the characters by source, their total and the estimate,
    /// and its line carries the same estimate.
    #[test]
    fn test_direct_mode_json_reports_what_actual_added_to_context() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            add_context(root.path(), 2000, 300, 320);

            let json = json(root.path());
            assert_eq!(
                json["context"],
                serde_json::json!({
                    "brief_chars": 2000,
                    "plan_check_chars": 300,
                    "impl_check_chars": 320,
                    "total_chars": 2620,
                    "estimated_tokens": 1000
                })
            );
            assert_eq!(
                json["line"],
                "Actual AI: 1 of 2 ADRs added to context · briefs and checks added about 1k tokens"
            );
        });
    }

    /// A higher X shows the line again.
    #[test]
    fn test_the_hook_reports_again_when_more_decisions_are_added() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            assert!(hook_line(&stop("s1"), &hook_args(root.path())).is_some());

            brief(root.path(), &["provider-pinning"]);

            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 2 of 2 ADRs added to context")
            );
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        });
    }

    /// Y is read at every response, so a rule set that gains a decision shows
    /// the line again with X unchanged.
    #[test]
    fn test_the_hook_reports_again_when_the_rule_set_changes() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            assert!(hook_line(&stop("s1"), &hook_args(root.path())).is_some());

            std::fs::write(
                crate::rules::rules_dir(root.path()).join("caching-writes.md"),
                ADVICE.replace("SHOULD", "MUST").replace("Reads", "Writes"),
            )
            .unwrap();

            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 3 ADRs added to context")
            );
        });
    }

    /// No decision briefed and no gap means no line, and nothing written
    /// either.
    #[test]
    fn test_the_hook_is_silent_when_nothing_was_added() {
        with_scratch_config(|| {
            let root = repo();

            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
            assert_eq!(recorded(root.path()), BriefLedger::default());

            work_in(root.path(), "services/auth", true);
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
            assert_eq!(recorded(root.path()).last_reported, None);
        });
    }

    /// A session that added no decision and worked where none applies still
    /// hears about it, once per change to the line.
    #[test]
    fn test_the_hook_speaks_for_gaps_with_no_decision_added() {
        with_scratch_config(|| {
            let root = repo();
            work_in(root.path(), "infra", false);

            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: no ADR covers the area you worked in")
            );
            assert_eq!(
                recorded(root.path()).last_reported,
                Some(Reported {
                    added: 0,
                    available: 2,
                    gaps: 1,
                    covered: 0,
                    checks: Default::default(),
                    exceptions: 0,
                    from_terminal: 0,
                    rules_unreadable: false,
                    context_chars: 0,
                })
            );
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);

            work_in(root.path(), "scripts", false);
            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: no ADR covers the 2 areas you worked in")
            );
        });
    }

    /// The state a `--limit 0` brief leaves: `ops` covered with nothing added,
    /// and `infra/terraform` a gap. The gap is not every area the session
    /// worked in, so the line keeps the count.
    #[test]
    fn test_the_hook_keeps_the_count_when_a_covered_area_added_nothing() {
        with_scratch_config(|| {
            let root = repo();
            work_in(root.path(), "ops", true);
            work_in(root.path(), "infra/terraform", false);
            let line = "Actual AI: 0 of 2 ADRs added to context · 1 area with no ADR";

            assert_eq!(
                direct_output("s1", &direct_args(root.path()))
                    .unwrap()
                    .as_deref(),
                Some(line)
            );
            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some(line)
            );
            assert_eq!(
                recorded(root.path()).last_reported,
                Some(Reported {
                    added: 0,
                    available: 2,
                    gaps: 1,
                    covered: 1,
                    checks: Default::default(),
                    exceptions: 0,
                    from_terminal: 0,
                    rules_unreadable: false,
                    context_chars: 0,
                })
            );
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        });
    }

    /// A session shown its gaps alone hears again once it works in a covered
    /// area, because the line now keeps the count. Another covered area leaves
    /// the line as it was.
    #[test]
    fn test_the_hook_speaks_again_when_a_covered_area_follows_the_gaps() {
        with_scratch_config(|| {
            let root = repo();
            work_in(root.path(), "infra/terraform", false);
            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: no ADR covers the area you worked in")
            );

            work_in(root.path(), "ops", true);
            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 0 of 2 ADRs added to context · 1 area with no ADR")
            );

            work_in(root.path(), "services/auth", true);
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        });
    }

    /// Gaps join the count, and a gap the session later covers drops out of
    /// the line.
    #[test]
    fn test_the_hook_reports_gaps_beside_the_count() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            work_in(root.path(), "infra", false);

            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 2 ADRs added to context · 1 area with no ADR")
            );

            work_in(root.path(), "infra", true);
            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 2 ADRs added to context")
            );
        });
    }

    /// The hook compares lines, not counts: Y moving while the line names no
    /// Y prints nothing new.
    #[test]
    fn test_the_hook_is_silent_when_only_an_unshown_count_moves() {
        with_scratch_config(|| {
            let root = repo();
            work_in(root.path(), "infra", false);
            assert!(hook_line(&stop("s1"), &hook_args(root.path())).is_some());

            std::fs::write(
                crate::rules::rules_dir(root.path()).join("caching-writes.md"),
                ADVICE.replace("SHOULD", "MUST").replace("Reads", "Writes"),
            )
            .unwrap();

            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        });
    }

    /// A record v0.7.0 wrote, whose `last_reported` has no gap count, keeps
    /// its decisions: the unchanged line is not shown again, and the first
    /// gap is, with the decision still counted.
    #[test]
    fn test_the_hook_reads_a_last_reported_with_no_gap_count() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            let records: Vec<PathBuf> = std::fs::read_dir(brief_ledger::ledger_dir().unwrap())
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                .collect();
            assert_eq!(records.len(), 1, "one record expected: {records:?}");
            let record = &records[0];
            std::fs::write(
                record,
                format!(
                    r#"{{"format_version":{},"briefed":["Adopt RS256"],"last_reported":{{"added":1,"available":2}}}}"#,
                    brief_ledger::FORMAT_VERSION
                ),
            )
            .unwrap();

            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);

            work_in(root.path(), "infra", false);
            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 2 ADRs added to context · 1 area with no ADR")
            );
            let after = recorded(root.path());
            assert!(after.briefed.contains("Adopt RS256"));
            assert_eq!(
                after.last_reported,
                Some(Reported {
                    added: 1,
                    available: 2,
                    gaps: 1,
                    covered: 0,
                    checks: Default::default(),
                    exceptions: 0,
                    from_terminal: 0,
                    rules_unreadable: false,
                    context_chars: 0,
                })
            );
        });
    }

    /// X counts only decisions the rule set still holds: one briefed and then
    /// removed from the rules is not "X of Y" with X past Y, and a record of
    /// removed decisions alone counts 0, which is silence.
    #[test]
    fn test_x_counts_only_decisions_the_rule_set_still_holds() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Retired Decision"]);
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);

            brief(root.path(), &["Adopt RS256"]);
            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 2 ADRs added to context")
            );
        });
    }

    /// A repository with no rule set counts nothing, whatever the record says.
    #[test]
    fn test_the_hook_is_silent_without_rules() {
        with_scratch_config(|| {
            let root = tempdir().unwrap();
            brief(root.path(), &["Adopt RS256"]);
            work_in(root.path(), "infra", false);

            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        });
    }

    /// One decision in the whole rule set reads "1 of 1 ADR".
    #[test]
    fn test_the_hook_line_is_singular_for_a_single_adr() {
        with_scratch_config(|| {
            let root = repo_with(&[("provider-pinning.md", PINNING)]);
            brief(root.path(), &["provider-pinning"]);

            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 1 ADR added to context")
            );
        });
    }

    #[test]
    fn test_a_malformed_or_sessionless_envelope_is_silent() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);

            for raw in ["", "{ not json", "[1, 2]", "{}", r#"{"session_id": ""}"#] {
                assert_eq!(hook_line(raw, &hook_args(root.path())), None, "{raw}");
            }
            assert_eq!(recorded(root.path()).last_reported, None);
        });
    }

    /// A rule set that cannot be read, with no check counted, is silence
    /// under the hook, not an error: there is nothing new to say.
    #[test]
    fn test_an_unreadable_rule_set_with_no_checks_is_silent_under_the_hook() {
        with_scratch_config(|| {
            let root = repo_with_unreadable_rules();
            brief(root.path(), &["Adopt RS256"]);

            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        });
    }

    /// The rounds the checks counted as not checked because the rules couldn't
    /// be read are shown under the hook once, with the reason (#1140).
    #[test]
    fn test_the_hook_shows_checks_when_the_rules_cannot_be_read() {
        with_scratch_config(|| {
            let root = repo_with_unreadable_rules();
            not_checked(&crate::rules::rules_dir(root.path()), 2);

            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: couldn't read the rules · checks: 2 not checked")
            );
            assert!(
                recorded(root.path())
                    .last_reported
                    .unwrap()
                    .rules_unreadable
            );
            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);

            // Readable again, the same counts are a different line, so it shows.
            std::fs::remove_file(crate::rules::rules_dir(root.path())).unwrap();
            std::fs::create_dir_all(crate::rules::rules_dir(root.path())).unwrap();
            std::fs::write(
                crate::rules::rules_dir(root.path()).join("provider-pinning.md"),
                PINNING,
            )
            .unwrap();
            assert_eq!(
                hook_line(&stop("s1"), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 0 of 1 ADR added to context · checks: 2 not checked")
            );
        });
    }

    /// The summary keys on the repository it is given, never on the
    /// envelope's `cwd`, even when that names another governed repository.
    #[test]
    fn test_the_hook_reads_the_rule_set_it_is_given_not_the_envelopes_cwd() {
        with_scratch_config(|| {
            let root = repo();
            let elsewhere = repo_with(&[("provider-pinning.md", PINNING)]);
            brief(root.path(), &["Adopt RS256"]);
            let mut envelope: serde_json::Value = serde_json::from_str(&stop("s1")).unwrap();
            envelope["cwd"] = serde_json::json!(elsewhere.path().to_string_lossy());

            assert_eq!(
                hook_line(&envelope.to_string(), &hook_args(root.path())).as_deref(),
                Some("Actual AI: 1 of 2 ADRs added to context")
            );
        });
    }

    /// `--rules-dir` spelled differently from the brief's still finds the
    /// record the brief wrote.
    #[test]
    fn test_the_hook_finds_the_record_under_another_spelling_of_the_rules_dir() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            let rules_dir = crate::rules::rules_dir(root.path());
            let mut args = hook_args(root.path());
            args.rules_dir = Some(rules_dir.join("..").join(rules_dir.file_name().unwrap()));

            assert!(hook_line(&stop("s1"), &args).is_some());
        });
    }

    /// A run that cannot take the record's lock prints nothing, because it
    /// could not record the count as shown.
    #[test]
    fn test_the_hook_is_silent_when_the_record_cannot_be_locked() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            // The lock file is `brief_ledger`'s `ledger.lock`; a directory in
            // its place cannot be opened, so no lock can be taken.
            let lock = brief_ledger::ledger_dir().unwrap().join("ledger.lock");
            std::fs::remove_file(&lock).unwrap();
            std::fs::create_dir(&lock).unwrap();

            assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
            assert_eq!(recorded(root.path()).last_reported, None);
        });
    }

    /// Several runs reporting the same change at once print it once.
    #[test]
    fn test_concurrent_runs_report_one_change_once() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);
            // Warm the index cache, so the runs below only read it.
            rule_set_decisions(root.path(), &crate::rules::rules_dir(root.path())).unwrap();
            let runs = 8;
            let start = std::sync::Arc::new(std::sync::Barrier::new(runs));
            let handles: Vec<_> = (0..runs)
                .map(|_| {
                    let start = start.clone();
                    let args = hook_args(root.path());
                    std::thread::spawn(move || {
                        start.wait();
                        hook_line(&stop("s1"), &args)
                    })
                })
                .collect();
            let lines: Vec<String> = handles
                .into_iter()
                .filter_map(|handle| handle.join().unwrap())
                .collect();

            assert_eq!(lines, ["Actual AI: 1 of 2 ADRs added to context"]);
        });
    }

    /// Without a usable config directory there is no record to read.
    #[test]
    fn test_an_unusable_config_dir_is_silent_and_reads_as_nothing_added() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", "not/absolute");
        let _file = EnvGuard::remove("ACTUAL_CONFIG");
        let root = repo();

        assert_eq!(hook_line(&stop("s1"), &hook_args(root.path())), None);
        assert_eq!(
            direct_output("s1", &direct_args(root.path()))
                .unwrap()
                .as_deref(),
            Some("Actual AI: 0 of 2 ADRs added to context")
        );
    }

    // ── direct mode ──────────────────────────────────────────────────────

    /// Direct mode prints the line as it stands and leaves the record alone,
    /// so the hook still shows the change.
    #[test]
    fn test_direct_mode_prints_without_recording() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256"]);

            assert_eq!(
                direct_output("s1", &direct_args(root.path()))
                    .unwrap()
                    .as_deref(),
                Some("Actual AI: 1 of 2 ADRs added to context")
            );
            assert_eq!(recorded(root.path()).last_reported, None);
            assert!(hook_line(&stop("s1"), &hook_args(root.path())).is_some());
            // Already shown by the hook, and direct mode still prints it.
            assert!(direct_output("s1", &direct_args(root.path()))
                .unwrap()
                .is_some());
        });
    }

    /// Direct mode is the debugging view, so it prints even when nothing was
    /// added and no gap found.
    #[test]
    fn test_direct_mode_prints_when_nothing_was_added() {
        with_scratch_config(|| {
            let root = repo();
            assert_eq!(
                direct_output("s1", &direct_args(root.path()))
                    .unwrap()
                    .as_deref(),
                Some("Actual AI: 0 of 2 ADRs added to context")
            );
        });
    }

    /// A rule set holding no decision prints nothing, and its JSON line is
    /// `null` with the counts still beside it.
    #[test]
    fn test_direct_mode_prints_nothing_for_a_rule_set_holding_no_decision() {
        with_scratch_config(|| {
            let root = repo_with(&[("caching-reads.md", ADVICE)]);
            work_in(root.path(), "infra", false);

            assert_eq!(
                direct_output("s1", &direct_args(root.path())).unwrap(),
                None
            );
            assert_eq!(
                json(root.path()),
                serde_json::json!({
                    "x": 0,
                    "y": 0,
                    "decisions": [],
                    "gaps": 1,
                    "areas_without_adr": ["infra"],
                    "checks": {"passed": 0, "fixed": 0, "let_through": 0, "not_checked": 0},
                    "exceptions": 0,
                    "exceptions_from_terminal": 0,
                    "turn": 0,
                    "last_check": null,
                    "last_check_row": null,
                    "line": null,
                    "context": no_context()
                })
            );
        });
    }

    const V2_A: &str = "---\nversion: 2\nname: a\nmetadata:\n  actual:\n    adr_id: adr-1\n  scope:\n    root: .\n---\n\n# Sign With RS256: Algorithm\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n";
    const V2_B: &str = "---\nversion: 2\nname: b\nmetadata:\n  actual:\n    adr_id: adr-1\n  scope:\n    root: .\n---\n\n# Totally Different Title\n\n### Rules\n\n- **R-A-002** MUST: expire tokens.\n";

    #[test]
    fn test_two_files_with_one_adr_id_are_one_decision_and_json_names_the_id() {
        with_scratch_config(|| {
            let root = repo_with(&[
                ("a.md", V2_A),
                ("b.md", V2_B),
                ("provider-pinning.md", PINNING),
            ]);
            let decisions =
                rule_set_decisions(root.path(), &crate::rules::rules_dir(root.path())).unwrap();
            assert_eq!(
                decisions.iter().map(String::as_str).collect::<Vec<_>>(),
                vec!["id:adr-1", "provider-pinning"]
            );

            brief(root.path(), &["id:adr-1"]);
            let mut args = direct_args(root.path());
            args.json = true;
            let text = direct_output("s1", &args).unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&text).unwrap(),
                serde_json::json!({
                    "x": 1,
                    "y": 2,
                    "decisions": ["id:adr-1"],
                    "gaps": 0,
                    "areas_without_adr": [],
                    "checks": {"passed": 0, "fixed": 0, "let_through": 0, "not_checked": 0},
                    "exceptions": 0,
                    "exceptions_from_terminal": 0,
                    "turn": 0,
                    "last_check": null,
                    "last_check_row": null,
                    "line": "Actual AI: 1 of 2 ADRs added to context",
                    "context": no_context()
                })
            );
        });
    }

    #[test]
    fn test_direct_mode_json_names_the_decisions_x_counted() {
        with_scratch_config(|| {
            let root = repo();
            brief(root.path(), &["Adopt RS256", "Retired Decision"]);

            assert_eq!(
                json(root.path()),
                serde_json::json!({
                    "x": 1,
                    "y": 2,
                    "decisions": ["Adopt RS256"],
                    "gaps": 0,
                    "areas_without_adr": [],
                    "checks": {"passed": 0, "fixed": 0, "let_through": 0, "not_checked": 0},
                    "exceptions": 0,
                    "exceptions_from_terminal": 0,
                    "turn": 0,
                    "last_check": null,
                    "last_check_row": null,
                    "line": "Actual AI: 1 of 2 ADRs added to context",
                    "context": no_context()
                })
            );
        });
    }

    /// The JSON lists the gaps sorted, leaves covered folders out, and its
    /// line is the one plain output prints, which keeps the count because
    /// two of the four areas are covered.
    #[test]
    fn test_direct_mode_json_lists_the_areas_with_no_adr() {
        with_scratch_config(|| {
            let root = repo();
            for (folder, covered) in [
                ("web/app", false),
                ("services/auth", true),
                ("infra", false),
                ("services/billing", false),
                ("services/billing", true),
            ] {
                work_in(root.path(), folder, covered);
            }
            let line = "Actual AI: 0 of 2 ADRs added to context · 2 areas with no ADR";

            assert_eq!(
                direct_output("s1", &direct_args(root.path()))
                    .unwrap()
                    .as_deref(),
                Some(line)
            );
            assert_eq!(
                json(root.path()),
                serde_json::json!({
                    "x": 0,
                    "y": 2,
                    "decisions": [],
                    "gaps": 2,
                    "areas_without_adr": ["infra", "web/app"],
                    "checks": {"passed": 0, "fixed": 0, "let_through": 0, "not_checked": 0},
                    "exceptions": 0,
                    "exceptions_from_terminal": 0,
                    "turn": 0,
                    "last_check": null,
                    "last_check_row": null,
                    "line": line,
                    "context": no_context()
                })
            );
            assert_eq!(recorded(root.path()).last_reported, None);
        });
    }

    /// Direct mode with a rule set that cannot be read still shows the checks,
    /// says why there is no count, and `--json` names the read error (#1140).
    #[test]
    fn test_direct_mode_reports_an_unreadable_rule_set_beside_the_checks() {
        with_scratch_config(|| {
            let root = tempdir().unwrap();
            let rules_dir = root.path().join("rules-is-a-file");
            std::fs::write(&rules_dir, "not a directory").unwrap();
            not_checked(&rules_dir, 2);
            let mut args = direct_args(root.path());
            args.rules_dir = Some(rules_dir.clone());

            assert_eq!(
                direct_output("s1", &args).unwrap().as_deref(),
                Some("Actual AI: couldn't read the rules · checks: 2 not checked")
            );

            args.json = true;
            let report: serde_json::Value =
                serde_json::from_str(&direct_output("s1", &args).unwrap().unwrap()).unwrap();
            assert_eq!(
                (report["x"].as_u64(), report["y"].as_u64()),
                (Some(0), Some(0))
            );
            assert_eq!(report["checks"]["not_checked"], 2);
            assert_eq!(report["last_check"]["gate"], "plan");
            // A check that couldn't run gets no row of its own.
            assert_eq!(report["last_check_row"], serde_json::Value::Null);
            assert_eq!(
                report["line"],
                "Actual AI: couldn't read the rules · checks: 2 not checked"
            );
            governance_session::record_check(
                "s1",
                &rules_dir,
                crate::rules::check::ArtifactKind::Diff,
                governance_session::CheckOutcome::Passed,
                Vec::new(),
                (3, 5),
            );
            let report: serde_json::Value =
                serde_json::from_str(&direct_output("s1", &args).unwrap().unwrap()).unwrap();
            let row = report["last_check_row"].as_str().unwrap();
            assert!(row.starts_with("\u{258c} PASSED"), "{row}");
            assert!(
                row.contains("this turn's changes follow your ADRs"),
                "{row}"
            );
            let error = report["rules_error"].as_str().unwrap();
            assert!(error.contains("rules-is-a-file"), "{error}");
            assert_eq!(recorded(root.path()).last_reported, None);
        });
    }

    /// A readable rule set adds no `rules_error` to `--json`.
    #[test]
    fn test_direct_mode_json_has_no_rules_error_when_the_rules_are_read() {
        with_scratch_config(|| {
            let root = repo();
            assert!(json(root.path()).get("rules_error").is_none());
        });
    }

    // ── dispatch ─────────────────────────────────────────────────────────

    #[test]
    fn test_exec_runs_direct_mode() {
        with_scratch_config(|| {
            let root = repo();
            let args = SessionArgs {
                action: SessionAction::Summary(direct_args(root.path())),
            };
            assert!(exec(&args).is_ok());
        });
    }

    /// Under a test harness stdin carries no envelope, which is silence and
    /// exit 0. This reads the real stdin, so it holds no `ENV_MUTEX`: a stdin
    /// that never ends would otherwise stall every test that redirects the
    /// config directory.
    #[test]
    fn test_exec_hook_mode_exits_zero() {
        let root = repo();
        assert!(exec_summary(&hook_args(root.path())).is_ok());
    }

    #[test]
    fn test_exec_without_a_session_or_the_hook_is_an_error() {
        let root = tempdir().unwrap();
        let mut args = direct_args(root.path());
        args.session = None;
        assert!(matches!(
            exec_summary(&args),
            Err(ActualError::ConfigError(_))
        ));
    }

    #[test]
    fn test_emit_prints_a_line_or_nothing() {
        emit(Some("Actual AI: 1 of 1 ADR added to context".to_string())).unwrap();
        emit(None).unwrap();
    }
}
