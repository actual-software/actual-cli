//! The session-wide record of the decisions `rules brief` added to context,
//! for the session summary: "X of Y ADRs added to context".
//!
//! # Design
//!
//! **Its own file, beside [`super::brief_memory`].** The memory belongs to
//! one agent's context and is wiped when that context compacts, so the agent
//! is briefed again. This record belongs to the whole session, so a reset
//! leaves it in place: `rules brief --claude-session-start` clears the memory
//! and, for the main agent, only the budget fields (`briefed_chars`,
//! `check_chars`, `budget_spent`), and a decision briefed again after a compaction is already
//! here and adds nothing.
//!
//! **Identity is `(session_id, rules_dir)`, with no `agent_id`.** The main
//! agent and every subagent write to one record, so a decision briefed to any
//! of them counts once. `rules_dir` is keyed for the reason the memory gives:
//! one conversation can govern several rule sets.
//!
//! **Folders, beside decisions.** A folder is the directory a file sits in,
//! named from the repository root. It is covered once a decision governs any
//! file the agents worked on in it, or any file a plan named there, directly
//! or by naming the folder, and a gap while every one was governed by none,
//! whatever order they arrive in. Docs, config, lockfiles and generated output
//! never count toward one; [`folder_of`] holds that list. Every read notes a
//! folder, so [`record_folders`] checks the record without the lock and takes
//! it only when a folder's state changes.
//!
//! **Writes take a lock.** [`crate::config::paths::write_secure`] stages
//! every write at one fixed `.tmp` path, so two hook runs writing at once can
//! leave a damaged file, and a damaged file reads as an empty session. Every
//! write holds the directory's lock from its read to its rename, so concurrent
//! writers lose neither the file nor each other's decisions. A writer that
//! cannot take the lock within [`LOCK_WAIT`] drops its change instead of
//! holding up the brief it was recording, and no write ever happens without
//! the lock.
//!
//! **Fail open means undercount.** A missing, damaged or other-version file
//! reads as an empty session, and a dropped change is a decision not counted.
//!
//! **Reported ADRs.** The OpenTelemetry events sent once per session keep
//! their keys here too, since every agent shares this record and compaction
//! never resets them: the brief's in `reported_adrs`, and the gates' used and
//! breached events per stage. A used ADR keeps the strongest verdict it was
//! reported with, so a later round reports it again only with a stronger one.
//!
//! **What Actual added to context.** `context_chars` counts, by source, every
//! character of text the CLI put where an agent reads it: briefs and the note
//! that briefing stopped, and the plan and diff gates' replies (a deny's
//! reason, a block's continuation, `additionalContext`). A line shown only to
//! the user, a `systemMessage` or a Codex `stopReason`, is not counted. It is
//! never reset, so it is the session's whole footprint. `check_chars` is the
//! gates' share since the main agent's context last emptied, reset with
//! `briefed_chars`, for `rules brief --max-context-chars`.
//!
//! **Pruning.** As with the memory, records untouched for
//! [`LEDGER_MAX_AGE`] are removed whenever one is written.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::rules::check::{ArtifactKind, Verdict};

/// Bumped whenever [`BriefLedger`]'s on-disk shape changes incompatibly. A
/// mismatch reads as an empty session.
pub(crate) const FORMAT_VERSION: u32 = 2;

/// Subdirectory of the config directory holding the records.
const LEDGER_DIR_NAME: &str = "brief-ledger";

/// The file every write locks, one for the whole directory. Nothing is ever
/// read from it or written to it.
const LOCK_FILE_NAME: &str = "ledger.lock";

/// A record older than this is pruned the next time any is written.
const LEDGER_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long a write waits for another writer to finish. The hook that writes
/// runs under a timeout of a few seconds, and the brief it is about to print
/// matters more than the count.
pub(super) const LOCK_WAIT: Duration = Duration::from_millis(500);

/// The pause between attempts while another writer holds the lock.
const LOCK_RETRY: Duration = Duration::from_millis(5);

/// What identifies one session's record within one rule set.
#[derive(Debug, Clone, Copy)]
pub struct LedgerKey<'a> {
    pub session_id: &'a str,
    pub rules_dir: &'a Path,
}

/// The decisions briefed to a session's agents, the counts last shown to the
/// user, the folders the agents worked in, and the ADRs reported as briefed,
/// checked against and breached.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BriefLedger {
    format_version: u32,
    /// `AdrGroup::key` of every decision recorded as briefed, to any agent.
    pub briefed: BTreeSet<String>,
    /// Absent until the summary has been shown.
    pub last_reported: Option<Reported>,
    /// Folders holding a path a decision governs.
    pub covered_folders: BTreeSet<String>,
    /// Folders holding a path no decision governs, noted only while the
    /// folder is not covered. A gap is a folder here and not in
    /// `covered_folders`, whichever order the two were noted in.
    pub uncovered_folders: BTreeSet<String>,
    /// Logical ADRs already reported as added to context, keyed by candidate
    /// group else `adr_id`, so each is reported once per session.
    pub reported_adrs: BTreeSet<String>,
    /// Logical ADRs already reported as checked against, keyed the same way,
    /// by stage, each with the strongest verdict it was reported with. A
    /// record from before verdicts holds `reported_used` instead, which loads
    /// as nothing, so each of its ADRs is reported once more, with a verdict.
    pub reported_verdicts: BTreeMap<String, BTreeMap<String, Verdict>>,
    /// Logical ADRs already reported as breached, by stage, likewise.
    pub reported_breached: BTreeMap<String, BTreeSet<String>>,
    /// Characters of brief delivered this session, to any agent, for
    /// `rules brief --max-session-chars`. Defaulted, like every field here, so
    /// a record written before the cap existed still loads.
    pub briefed_chars: usize,
    /// Whether the session was told briefing hit its cap, so it is told once.
    pub budget_spent: bool,
    /// Characters of gate replies the agents read since the main agent's
    /// context last emptied, for `rules brief --max-context-chars`. Reset with
    /// `briefed_chars`.
    pub check_chars: usize,
    /// Characters Actual put in the agents' context this session, by source.
    /// Never reset: a compaction empties the context, not what was spent.
    pub context_chars: ContextChars,
}

/// Characters of text an agent read from Actual, by the command that sent it.
/// Defaulted, so a record written before it existed loads with zeros.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextChars {
    /// `rules brief`: the briefs, and the note that briefing stopped.
    pub brief: usize,
    /// `plan-check`'s hook replies.
    pub plan_check: usize,
    /// `impl-check`'s hook replies.
    pub impl_check: usize,
}

impl ContextChars {
    /// Every source together.
    pub fn total(&self) -> usize {
        self.brief
            .saturating_add(self.plan_check)
            .saturating_add(self.impl_check)
    }
}

impl BriefLedger {
    /// The gaps: folders the session worked in where no decision governed any
    /// of the files, sorted.
    pub fn gaps(&self) -> impl Iterator<Item = &str> {
        self.uncovered_folders
            .difference(&self.covered_folders)
            .map(String::as_str)
    }

    /// Whether noting `folder` changes anything. A covered folder stays
    /// covered, and an uncovered one changes only by becoming covered.
    fn would_change(&self, folder: &str, covered: bool) -> bool {
        !self.covered_folders.contains(folder)
            && (covered || !self.uncovered_folders.contains(folder))
    }

    fn note_folder(&mut self, folder: &str, covered: bool) {
        if self.would_change(folder, covered) {
            let folders = if covered {
                &mut self.covered_folders
            } else {
                &mut self.uncovered_folders
            };
            folders.insert(folder.to_string());
        }
    }
}

/// The counts behind the summary line the user last saw.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reported {
    /// Decisions added to context this session.
    pub added: usize,
    /// Decisions the rule set can add to context.
    pub available: usize,
    /// How many folders worked in no decision governs. Defaulted because a
    /// record written before gaps were shown has none, and a field that failed
    /// to load would empty the whole record.
    #[serde(default)]
    pub gaps: usize,
    /// How many folders worked in a decision governs, defaulted for the same
    /// reason.
    #[serde(default)]
    pub covered: usize,
    /// How this session's check rounds ended, from its governance session.
    #[serde(default)]
    pub checks: crate::cli::commands::governance_session::CheckCounts,
    /// Rules the user kept an exception for this session.
    #[serde(default)]
    pub exceptions: usize,
    /// How many of those were recorded from a terminal, not in the session.
    #[serde(default)]
    pub from_terminal: usize,
    /// The rule set couldn't be read when these were counted, so `added` and
    /// `available` are 0 and the line says the rules couldn't be read.
    /// Defaulted for a record written before it existed, and left out when
    /// false so such a record is written as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rules_unreadable: bool,
    /// Characters Actual added to the agents' context, for the line's token
    /// estimate. Never stored: the estimate rides along with a line shown for
    /// another reason, and never causes one on its own.
    #[serde(skip)]
    pub context_chars: usize,
}

/// The directory the records live in, under the user's config directory.
pub fn ledger_dir() -> Option<PathBuf> {
    crate::config::paths::config_dir()
        .ok()
        .map(|dir| dir.join(LEDGER_DIR_NAME))
}

fn ledger_path(dir: &Path, key: &LedgerKey<'_>) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(key.session_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.rules_dir.as_os_str().as_encoded_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    dir.join(format!("{hex}.json"))
}

/// The record for `key`, or an empty one when absent, unreadable, damaged or
/// written by another format version. A read takes no lock: every write
/// replaces the file whole, so a reader sees the old record or the new one.
pub fn load(dir: &Path, key: &LedgerKey<'_>) -> BriefLedger {
    std::fs::read_to_string(ledger_path(dir, key))
        .ok()
        .and_then(|text| serde_json::from_str::<BriefLedger>(&text).ok())
        .filter(|ledger| ledger.format_version == FORMAT_VERSION)
        .unwrap_or_default()
}

/// Add `decision_keys` to the record for `key`, with the `chars` of brief
/// they arrived in, best effort.
pub fn record_brief<'k>(
    dir: &Path,
    key: &LedgerKey<'_>,
    decision_keys: impl IntoIterator<Item = &'k str>,
    chars: usize,
) {
    update(dir, key, |ledger| {
        ledger
            .briefed
            .extend(decision_keys.into_iter().map(str::to_string));
        ledger.briefed_chars = ledger.briefed_chars.saturating_add(chars);
        ledger.context_chars.brief = ledger.context_chars.brief.saturating_add(chars);
    });
}

/// Mark the session's budget spent, counting the `note_chars` of the note
/// that says so, and say whether this call is the one that marked it: true
/// only when the record was not yet marked and the change was written. The
/// check and the mark happen under one lock, so of two callers at once only
/// one is told to send the note. A call that cannot take the lock, or whose
/// write fails, is told not to, so the note can be lost but never doubled.
pub fn mark_budget_spent(dir: &Path, key: &LedgerKey<'_>, note_chars: usize) -> bool {
    let mut marked = false;
    let written = update_within(dir, key, LOCK_WAIT, |ledger| {
        if !ledger.budget_spent {
            ledger.budget_spent = true;
            // The note is context too, so it counts toward the footprint.
            ledger.context_chars.brief = ledger.context_chars.brief.saturating_add(note_chars);
            marked = true;
        }
    });
    marked && written
}

/// Count `chars` of a `kind` gate's reply that the agent reads, toward the
/// session's footprint and toward the room left since the last reset, best
/// effort.
pub fn record_check_message(dir: &Path, key: &LedgerKey<'_>, kind: ArtifactKind, chars: usize) {
    if chars == 0 {
        return;
    }
    update(dir, key, |ledger| {
        let source = match kind {
            ArtifactKind::Plan => &mut ledger.context_chars.plan_check,
            ArtifactKind::Diff => &mut ledger.context_chars.impl_check,
        };
        *source = source.saturating_add(chars);
        ledger.check_chars = ledger.check_chars.saturating_add(chars);
    });
}

/// Add `decision_keys` to the record for `key`, best effort. Tests only:
/// `rules brief` records through [`record_brief`], which also counts the
/// characters the decisions arrived in.
#[cfg(test)]
pub fn record<'k>(
    dir: &Path,
    key: &LedgerKey<'_>,
    decision_keys: impl IntoIterator<Item = &'k str>,
) {
    update(dir, key, |ledger| {
        ledger
            .briefed
            .extend(decision_keys.into_iter().map(str::to_string));
    });
}

/// Add `adr_keys` to the record's reported set, best effort, and return the
/// keys this write added. A key already there, a change dropped for want of
/// the lock and a write that failed all return nothing, so a caller reporting
/// each returned key can undercount but never report one twice.
#[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
pub fn report_adrs<'k>(
    dir: &Path,
    key: &LedgerKey<'_>,
    adr_keys: impl IntoIterator<Item = &'k str>,
) -> Vec<String> {
    let mut added = Vec::new();
    let written = update_within(dir, key, LOCK_WAIT, |ledger| {
        added = adr_keys
            .into_iter()
            .filter(|adr| ledger.reported_adrs.insert(adr.to_string()))
            .map(str::to_string)
            .collect();
    });
    if written {
        added
    } else {
        Vec::new()
    }
}

/// Record a gate round's logical ADRs for `stage`, `used` those it checked
/// against with each one's verdict and `breached` those it blocked on, best
/// effort, and return the keys this write added to each. A used key counts as
/// added when it is new or its verdict is stronger than the one recorded. As
/// with [`report_adrs`], a caller reporting each returned key can undercount
/// but never report one twice at the same verdict. The lock is taken only
/// when the lock-free read finds something to add, so a round with nothing
/// new reads the record and stops.
#[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
pub fn report_checks(
    dir: &Path,
    key: &LedgerKey<'_>,
    stage: &str,
    used: &[(&str, Verdict)],
    breached: &[&str],
) -> (Vec<String>, Vec<String>) {
    let recorded = load(dir, key);
    if !has_stronger(&recorded.reported_verdicts, stage, used)
        && !has_new(&recorded.reported_breached, stage, breached)
    {
        return (Vec::new(), Vec::new());
    }
    let mut added = (Vec::new(), Vec::new());
    let written = update_within(dir, key, LOCK_WAIT, |ledger| {
        added = (
            raise(&mut ledger.reported_verdicts, stage, used),
            add_new(&mut ledger.reported_breached, stage, breached),
        );
    });
    if written {
        added
    } else {
        (Vec::new(), Vec::new())
    }
}

type StageVerdicts = BTreeMap<String, BTreeMap<String, Verdict>>;

/// Whether any of `used` is missing from `stage`'s verdicts in `reported`, or
/// stronger than the verdict there.
fn has_stronger(reported: &StageVerdicts, stage: &str, used: &[(&str, Verdict)]) -> bool {
    let recorded = reported.get(stage);
    used.iter().any(|(key, verdict)| {
        recorded
            .and_then(|verdicts| verdicts.get(*key))
            .is_none_or(|old| verdict.strength() > old.strength())
    })
}

/// Record each of `used` in `stage`'s verdicts in `reported` that is new or
/// stronger than the verdict there, and return those keys.
fn raise(reported: &mut StageVerdicts, stage: &str, used: &[(&str, Verdict)]) -> Vec<String> {
    if !has_stronger(reported, stage, used) {
        return Vec::new();
    }
    let verdicts = reported.entry(stage.to_string()).or_default();
    let mut raised = Vec::new();
    for &(key, verdict) in used {
        if verdicts
            .get(key)
            .is_none_or(|old| verdict.strength() > old.strength())
        {
            verdicts.insert(key.to_string(), verdict);
            raised.push(key.to_string());
        }
    }
    raised
}

/// Whether `stage`'s set in `reported` lacks any of `keys`.
fn has_new(reported: &BTreeMap<String, BTreeSet<String>>, stage: &str, keys: &[&str]) -> bool {
    keys.iter()
        .any(|key| !reported.get(stage).is_some_and(|set| set.contains(*key)))
}

/// Add `keys` to `stage`'s set in `reported`, and return those it lacked.
fn add_new(
    reported: &mut BTreeMap<String, BTreeSet<String>>,
    stage: &str,
    keys: &[&str],
) -> Vec<String> {
    if !has_new(reported, stage, keys) {
        return Vec::new();
    }
    let set = reported.entry(stage.to_string()).or_default();
    keys.iter()
        .filter(|key| set.insert(key.to_string()))
        .map(|key| key.to_string())
        .collect()
}

/// Note that the session worked on a file in `folder`, and whether a decision
/// governs that file, best effort.
pub fn record_folder(dir: &Path, key: &LedgerKey<'_>, folder: &str, covered: bool) {
    record_folders(dir, key, &[(folder, covered)]);
}

/// [`record_folder`] for several folders under one lock, which is taken only
/// when the record's lock-free read says one of them would change.
pub fn record_folders<S: AsRef<str>>(dir: &Path, key: &LedgerKey<'_>, folders: &[(S, bool)]) {
    let recorded = load(dir, key);
    if folders
        .iter()
        .any(|(folder, covered)| recorded.would_change(folder.as_ref(), *covered))
    {
        update(dir, key, |ledger| {
            for (folder, covered) in folders {
                ledger.note_folder(folder.as_ref(), *covered);
            }
        });
    }
}

/// The folder a repository-relative file counts toward, `.` at the root, or
/// `None` for a file that never counts.
pub fn folder_of(relative: &str) -> Option<String> {
    if NEVER_COUNTED.iter().any(|rule| rule.matches(relative)) {
        return None;
    }
    let folder = relative.rsplit_once('/').map_or(".", |(folder, _)| folder);
    Some(folder.to_string())
}

/// Docs, config, lockfiles and generated output, which never count toward a
/// folder. Matched on the path alone: the brief never reads a file's contents.
const NEVER_COUNTED: &[Excluded] = &[
    // Docs.
    Excluded::Extension(&["md", "mdx", "rst", "txt"]),
    // Config, dotfiles included.
    Excluded::Extension(&["json", "yaml", "yml", "toml", "ini"]),
    Excluded::Hidden,
    Excluded::Infix(&[".config."]),
    // Lockfiles.
    Excluded::Extension(&["lock"]),
    Excluded::Name(&["go.sum", "bun.lockb"]),
    // Generated output. `.next/` is hidden, so it needs no entry of its own.
    Excluded::Under(super::SKIP_DIRS),
    Excluded::Infix(&[".min.", ".generated."]),
];

/// One way a path marks a file that never counts.
enum Excluded {
    /// The file's extension, in any case.
    Extension(&'static [&'static str]),
    /// The file's whole name.
    Name(&'static [&'static str]),
    /// Text within the file's name.
    Infix(&'static [&'static str]),
    /// A directory anywhere above the file.
    Under(&'static [&'static str]),
    /// A file or directory whose name starts with a dot.
    Hidden,
}

impl Excluded {
    fn matches(&self, relative: &str) -> bool {
        let (dirs, name) = relative.rsplit_once('/').unwrap_or(("", relative));
        match self {
            Self::Extension(extensions) => Path::new(name)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| extensions.iter().any(|e| ext.eq_ignore_ascii_case(e))),
            Self::Name(names) => names.contains(&name),
            Self::Infix(infixes) => infixes.iter().any(|infix| name.contains(infix)),
            Self::Under(names) => dirs.split('/').any(|dir| names.contains(&dir)),
            Self::Hidden => relative.split('/').any(|part| part.starts_with('.')),
        }
    }
}

/// Apply `change` to the record for `key` and write the result back, best
/// effort, under the lock. A change that changes nothing writes nothing.
pub fn update(dir: &Path, key: &LedgerKey<'_>, change: impl FnOnce(&mut BriefLedger)) {
    update_within(dir, key, LOCK_WAIT, change);
}

/// [`update`], also saying whether the changed record was written.
fn update_within(
    dir: &Path,
    key: &LedgerKey<'_>,
    wait: Duration,
    change: impl FnOnce(&mut BriefLedger),
) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    // Held to the end of this function, so the read, the write and the prune
    // all happen under it.
    let Some(_lock) = lock(dir, wait) else {
        return false;
    };
    let before = load(dir, key);
    let mut ledger = before.clone();
    change(&mut ledger);
    if ledger == before {
        return false;
    }
    ledger.format_version = FORMAT_VERSION;
    // Serializing a version, sets of strings and four counts cannot fail, so
    // there is no error path to take here; writing nothing is still the right
    // fallback.
    let written = serde_json::to_string(&ledger).is_ok_and(|json| {
        crate::config::paths::write_secure(&ledger_path(dir, key), json.as_bytes()).is_ok()
    });
    prune_stale(dir);
    written
}

/// Take the directory's write lock, waiting up to `wait` while another writer
/// holds it. `None` when the lock file cannot be opened, the platform has no
/// file locks, or the wait runs out. The lock is released when the returned
/// file is dropped.
pub(super) fn lock(dir: &Path, wait: Duration) -> Option<File> {
    lock_file(dir, LOCK_FILE_NAME, wait)
}

/// [`lock`] on the lock file `name` in `dir`, for another writer that needs
/// the same bounded wait.
pub(super) fn lock_file(dir: &Path, name: &str, wait: Duration) -> Option<File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(dir.join(name)).ok()?;
    let started = Instant::now();
    retry_lock(
        wait,
        || file.try_lock(),
        || started.elapsed(),
        || {
            #[cfg(test)]
            tests::run_retry_hook();
            std::thread::sleep(LOCK_RETRY);
        },
    )
    .then_some(file)
}

fn retry_lock(
    wait: Duration,
    mut attempt: impl FnMut() -> Result<(), TryLockError>,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(),
) -> bool {
    loop {
        match attempt() {
            Ok(()) => return true,
            Err(TryLockError::WouldBlock) if elapsed() < wait => pause(),
            Err(_) => return false,
        }
    }
}

pub(super) fn prune_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        // Records only: the lock file, and anything else in the directory,
        // is left alone however old it is.
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        // A file whose age cannot be read is kept: deleting a live session's
        // record on a failed stat would silently undercount it.
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .is_some_and(|modified| {
                now.duration_since(modified).unwrap_or_default() > LEDGER_MAX_AGE
            });
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The keys [`report_adrs`] would add, read without the lock and written
/// nowhere, for a telemetry debug run that keeps no state of its own.
#[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
pub fn unreported_adrs<'k>(
    dir: &Path,
    key: &LedgerKey<'_>,
    adr_keys: impl IntoIterator<Item = &'k str>,
) -> Vec<String> {
    let mut reported = load(dir, key).reported_adrs;
    adr_keys
        .into_iter()
        .filter(|adr| reported.insert(adr.to_string()))
        .map(str::to_string)
        .collect()
}

/// The keys [`report_checks`] would add, read without the lock and written
/// nowhere, likewise.
#[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
pub fn unreported_checks(
    dir: &Path,
    key: &LedgerKey<'_>,
    stage: &str,
    used: &[(&str, Verdict)],
    breached: &[&str],
) -> (Vec<String>, Vec<String>) {
    let mut recorded = load(dir, key);
    (
        raise(&mut recorded.reported_verdicts, stage, used),
        add_new(&mut recorded.reported_breached, stage, breached),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    thread_local! {
        static ON_RETRY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
            std::cell::RefCell::new(None)
        };
    }

    /// Write `ledger` for `key` as another writer would, without the lock,
    /// for a test that changes the record while a caller waits for it.
    pub(in crate::cli::commands) fn write_unlocked(
        dir: &Path,
        key: &LedgerKey<'_>,
        mut ledger: BriefLedger,
    ) {
        ledger.format_version = FORMAT_VERSION;
        crate::config::paths::write_secure(
            &ledger_path(dir, key),
            serde_json::to_string(&ledger).unwrap().as_bytes(),
        )
        .unwrap();
    }

    pub(super) fn run_retry_hook() {
        let hook = ON_RETRY.with(|cell| cell.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(in crate::cli::commands) fn release_on_retry(
        release: impl FnOnce() + 'static,
        operation: impl FnOnce(),
    ) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ON_RETRY.with(|cell| cell.borrow_mut().take());
            }
        }
        ON_RETRY.with(|cell| assert!(cell.borrow_mut().replace(Box::new(release)).is_none()));
        let _reset = Reset;
        operation();
        ON_RETRY.with(|cell| {
            assert!(
                cell.borrow().is_none(),
                "operation must encounter contention"
            )
        });
    }

    #[test]
    fn lock_retry_exhausts_its_budget_without_an_extra_pause() {
        use std::cell::Cell;
        for wait in [Duration::ZERO, Duration::from_millis(100), LOCK_WAIT] {
            let elapsed = Cell::new(Duration::ZERO);
            let attempts = Cell::new(0);
            assert!(!retry_lock(
                wait,
                || {
                    attempts.set(attempts.get() + 1);
                    Err(TryLockError::WouldBlock)
                },
                || elapsed.get(),
                || elapsed.set(elapsed.get() + LOCK_RETRY),
            ));
            assert_eq!(elapsed.get(), wait);
            assert_eq!(
                attempts.get(),
                wait.as_millis() / LOCK_RETRY.as_millis() + 1
            );
        }
    }

    #[test]
    fn lock_retry_accepts_a_release_and_stops_on_other_errors() {
        use std::cell::Cell;
        let mut attempts = 0;
        let clock_reads = Cell::new(0);
        let pauses = Cell::new(0);
        let mut elapsed = || {
            clock_reads.set(clock_reads.get() + 1);
            Duration::ZERO
        };
        let mut pause = || pauses.set(pauses.get() + 1);
        assert!(retry_lock(
            LOCK_WAIT,
            || {
                attempts += 1;
                if attempts == 1 {
                    Err(TryLockError::WouldBlock)
                } else {
                    Ok(())
                }
            },
            &mut elapsed,
            &mut pause,
        ));
        assert_eq!((attempts, clock_reads.get(), pauses.get()), (2, 1, 1));
        assert!(!retry_lock(
            LOCK_WAIT,
            || Err(TryLockError::Error(std::io::Error::other(
                "lock unavailable"
            ))),
            &mut elapsed,
            &mut pause,
        ));
        assert_eq!((clock_reads.get(), pauses.get()), (1, 1));
    }

    use tempfile::tempdir;

    const RULES: &str = "/repo/.actual/rules";

    fn key(session_id: &str) -> LedgerKey<'_> {
        LedgerKey {
            session_id,
            rules_dir: Path::new(RULES),
        }
    }

    fn briefed(dir: &Path, key: &LedgerKey<'_>) -> Vec<String> {
        load(dir, key).briefed.iter().cloned().collect()
    }

    fn age(path: &Path, by: Duration) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - by)
            .unwrap();
    }

    const EIGHT_DAYS: Duration = Duration::from_secs(8 * 24 * 60 * 60);

    #[test]
    fn test_a_new_record_is_empty() {
        let dir = tempdir().unwrap();
        let ledger = load(dir.path(), &key("s1"));
        assert!(ledger.briefed.is_empty());
        assert_eq!(ledger.last_reported, None);
    }

    /// Writes add up, and a decision recorded twice counts once.
    #[test]
    fn test_recorded_decisions_add_up() {
        let dir = tempdir().unwrap();
        record(dir.path(), &key("s1"), ["Adopt RS256"]);
        record(dir.path(), &key("s1"), ["Pin Providers", "Adopt RS256"]);

        assert_eq!(
            briefed(dir.path(), &key("s1")),
            ["Adopt RS256", "Pin Providers"]
        );
    }

    /// One conversation over two rule sets keeps two records, and another
    /// session starts from nothing.
    #[test]
    fn test_records_are_keyed_by_session_and_rules_dir() {
        let dir = tempdir().unwrap();
        let other_rules = LedgerKey {
            session_id: "s1",
            rules_dir: Path::new("/repo/b/.actual/rules"),
        };
        record(dir.path(), &key("s1"), ["Adopt RS256"]);

        assert_eq!(briefed(dir.path(), &key("s1")), ["Adopt RS256"]);
        assert!(briefed(dir.path(), &other_rules).is_empty());
        assert!(briefed(dir.path(), &key("s2")).is_empty());
    }

    /// `rules_unreadable` is left out of a record when false, so a record is
    /// written as before, and one written without it reads as false.
    #[test]
    fn test_rules_unreadable_is_written_only_when_true() {
        let readable = Reported::default();
        let text = serde_json::to_string(&readable).unwrap();
        assert!(!text.contains("rules_unreadable"), "{text}");
        assert_eq!(serde_json::from_str::<Reported>(&text).unwrap(), readable);

        let unreadable = Reported {
            rules_unreadable: true,
            ..Reported::default()
        };
        let text = serde_json::to_string(&unreadable).unwrap();
        assert_eq!(serde_json::from_str::<Reported>(&text).unwrap(), unreadable);
    }

    /// What the user was last shown survives later decisions, which the
    /// summary needs in order to tell a changed count from a repeated one.
    #[test]
    fn test_last_reported_survives_a_later_decision() {
        let dir = tempdir().unwrap();
        let shown = Reported {
            added: 1,
            available: 12,
            gaps: 2,
            covered: 3,
            checks: Default::default(),
            exceptions: 0,
            from_terminal: 0,
            rules_unreadable: false,
            context_chars: 0,
        };
        record(dir.path(), &key("s1"), ["Adopt RS256"]);
        update(dir.path(), &key("s1"), |ledger| {
            ledger.last_reported = Some(shown)
        });
        record(dir.path(), &key("s1"), ["Pin Providers"]);

        let ledger = load(dir.path(), &key("s1"));
        assert_eq!(ledger.last_reported, Some(shown));
        assert_eq!(ledger.briefed.len(), 2);
    }

    /// A change that changes nothing writes nothing, so a decision already
    /// counted costs no write.
    #[test]
    fn test_a_change_that_changes_nothing_writes_nothing() {
        let dir = tempdir().unwrap();
        record(dir.path(), &key("s1"), []);
        assert!(!ledger_path(dir.path(), &key("s1")).exists());

        record(dir.path(), &key("s1"), ["Adopt RS256"]);
        let path = ledger_path(dir.path(), &key("s1"));
        // Backdated, so a write within the clock's resolution still shows.
        age(&path, Duration::from_secs(60 * 60));
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();

        record(dir.path(), &key("s1"), ["Adopt RS256"]);

        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
    }

    /// Fail open: damaged, older-format or foreign-version state is an empty
    /// session, never an error.
    #[test]
    fn test_a_damaged_or_other_version_file_reads_as_empty() {
        let dir = tempdir().unwrap();
        let path = ledger_path(dir.path(), &key("s1"));
        for text in [
            "{ not json",
            r#"{"format_version":99,"briefed":["Adopt RS256"]}"#,
            r#"{"briefed":["Adopt RS256"]}"#,
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(briefed(dir.path(), &key("s1")).is_empty(), "{text}");
        }
    }

    /// A record written before decisions were keyed on their ids carries keys the
    /// new code would never produce; it reads as empty rather than miscounting.
    #[test]
    fn test_a_version_1_record_reads_as_empty_after_the_key_change() {
        let dir = tempdir().unwrap();
        std::fs::write(
            ledger_path(dir.path(), &key("s1")),
            r#"{"format_version":1,"briefed":["Adopt RS256"]}"#,
        )
        .unwrap();
        assert_ne!(FORMAT_VERSION, 1, "the fixture must be an older version");
        assert!(briefed(dir.path(), &key("s1")).is_empty());
    }

    /// The next write over a damaged file starts the session again from
    /// what it adds, rather than failing.
    #[test]
    fn test_a_write_replaces_a_damaged_file() {
        let dir = tempdir().unwrap();
        std::fs::write(ledger_path(dir.path(), &key("s1")), "{ not json").unwrap();

        record(dir.path(), &key("s1"), ["Pin Providers"]);

        assert_eq!(briefed(dir.path(), &key("s1")), ["Pin Providers"]);
    }

    #[test]
    fn test_writing_into_an_unwritable_place_is_silent() {
        let dir = tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        // A directory cannot be created beneath a regular file.
        record(&blocker.join("sub"), &key("s1"), ["Adopt RS256"]);
        assert!(briefed(&blocker.join("sub"), &key("s1")).is_empty());
    }

    #[test]
    fn test_pruning_an_unreadable_directory_is_harmless() {
        let dir = tempdir().unwrap();
        prune_stale(&dir.path().join("never-created"));
    }

    /// Stale records go; a fresh one, the lock file and anything foreign
    /// stay, however old they are.
    #[test]
    fn test_stale_records_are_pruned_and_the_rest_kept() {
        let dir = tempdir().unwrap();
        record(dir.path(), &key("old"), ["Adopt RS256"]);
        let old = ledger_path(dir.path(), &key("old"));
        let lock_file = dir.path().join(LOCK_FILE_NAME);
        let foreign = dir.path().join("notes.txt");
        std::fs::write(&foreign, "not ours").unwrap();
        for path in [&old, &lock_file, &foreign] {
            age(path, EIGHT_DAYS);
        }

        record(dir.path(), &key("fresh"), ["Adopt RS256"]);

        assert!(!old.exists(), "a stale record was kept");
        assert!(ledger_path(dir.path(), &key("fresh")).exists());
        assert!(lock_file.exists(), "the lock file was pruned");
        assert!(foreign.exists(), "a foreign file was pruned");
    }

    // ── folders ──────────────────────────────────────────────────────────

    /// The covered folders and the gaps in `key`'s record.
    fn folders(dir: &Path, key: &LedgerKey<'_>) -> (Vec<String>, Vec<String>) {
        let ledger = load(dir, key);
        let gaps = ledger.gaps().map(str::to_string).collect();
        (ledger.covered_folders.into_iter().collect(), gaps)
    }

    #[test]
    fn test_a_governed_folder_is_covered_and_an_ungoverned_one_is_a_gap() {
        let dir = tempdir().unwrap();
        record_folder(dir.path(), &key("s1"), "services/auth", true);
        record_folder(dir.path(), &key("s1"), "infra/terraform", false);

        let (covered, gaps) = folders(dir.path(), &key("s1"));
        assert_eq!(covered, ["services/auth"]);
        assert_eq!(gaps, ["infra/terraform"]);
    }

    /// One governed file covers its folder whichever order the reads arrive
    /// in, and another session's record is untouched by either.
    #[test]
    fn test_a_folder_with_one_governed_file_is_covered_in_either_order() {
        let dir = tempdir().unwrap();
        record_folder(dir.path(), &key("s1"), "src/billing", false);
        record_folder(dir.path(), &key("s1"), "src/billing", true);
        record_folder(dir.path(), &key("s2"), "src/billing", true);
        record_folder(dir.path(), &key("s2"), "src/billing", false);

        for session in ["s1", "s2"] {
            let (covered, gaps) = folders(dir.path(), &key(session));
            assert_eq!(covered, ["src/billing"], "{session}");
            assert!(gaps.is_empty(), "{session}: {gaps:?}");
        }
        assert_eq!(folders(dir.path(), &key("s3")), (vec![], vec![]));
    }

    /// Noting what the record already says needs neither the lock nor a
    /// write, so with the lock held elsewhere it returns at once. A real
    /// change, the control, waits out the lock and is dropped.
    #[test]
    fn test_a_folder_that_changes_nothing_skips_the_lock() {
        let dir = tempdir().unwrap();
        record_folder(dir.path(), &key("s1"), "src/billing", true);
        record_folder(dir.path(), &key("s1"), "infra", false);
        let path = ledger_path(dir.path(), &key("s1"));
        let before = std::fs::read_to_string(&path).unwrap();
        let _held = lock(dir.path(), Duration::ZERO).expect("the lock");

        let started = Instant::now();
        for (folder, covered) in [
            ("src/billing", true),
            ("src/billing", false),
            ("infra", false),
        ] {
            record_folder(dir.path(), &key("s1"), folder, covered);
        }
        assert!(started.elapsed() < LOCK_WAIT, "a no-op waited on the lock");

        record_folder(dir.path(), &key("s1"), "infra", true);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    /// The rule is applied again under the lock, so a folder another writer
    /// covered after the lock-free read is not then noted as uncovered.
    #[test]
    fn test_under_the_lock_a_folder_covered_since_the_read_stays_as_it_is() {
        let mut ledger = BriefLedger::default();
        ledger.note_folder("src/billing", true);
        let covered = ledger.clone();

        ledger.note_folder("src/billing", false);

        assert_eq!(ledger, covered);
    }

    /// A record in the shape v0.7.0 writes loads with no folders, and with no
    /// gap or covered count in `last_reported`, which reads as none rather
    /// than emptying the record. The first folder noted keeps its decisions
    /// and counts.
    #[test]
    fn test_a_record_written_before_folders_keeps_its_decisions() {
        let dir = tempdir().unwrap();
        std::fs::write(
            ledger_path(dir.path(), &key("s1")),
            format!(
                r#"{{"format_version":{FORMAT_VERSION},"briefed":["Adopt RS256"],"last_reported":{{"added":1,"available":12}}}}"#
            ),
        )
        .unwrap();
        assert_eq!(folders(dir.path(), &key("s1")), (vec![], vec![]));

        record_folder(dir.path(), &key("s1"), "infra/terraform", false);

        let ledger = load(dir.path(), &key("s1"));
        assert_eq!(briefed(dir.path(), &key("s1")), ["Adopt RS256"]);
        assert_eq!(
            ledger.last_reported,
            Some(Reported {
                added: 1,
                available: 12,
                gaps: 0,
                covered: 0,
                checks: Default::default(),
                exceptions: 0,
                from_terminal: 0,
                rules_unreadable: false,
                context_chars: 0,
            })
        );
        assert_eq!(folders(dir.path(), &key("s1")).1, ["infra/terraform"]);
    }

    #[test]
    fn test_a_file_counts_toward_the_folder_it_sits_in() {
        for (path, folder) in [
            ("src/billing/invoice.ts", "src/billing"),
            ("services/auth/oauth/token.ts", "services/auth/oauth"),
            ("main.rs", "."),
            ("Makefile", "."),
            // Near an exclusion, and not one.
            ("src/admin.ts", "src"),
            ("src/configure.ts", "src"),
            ("src/build.rs", "src"),
            ("src/markdown/parse.rs", "src/markdown"),
            ("src/lockfile.ts", "src"),
        ] {
            assert_eq!(folder_of(path).as_deref(), Some(folder), "{path}");
        }
    }

    fn assert_never_counts(paths: &[&str]) {
        for path in paths {
            assert_eq!(folder_of(path), None, "{path}");
        }
    }

    #[test]
    fn test_docs_never_count() {
        assert_never_counts(&[
            "README.md",
            "docs/guide.mdx",
            "docs/index.rst",
            "src/billing/notes.txt",
            "src/CHANGES.MD",
        ]);
    }

    #[test]
    fn test_config_never_counts() {
        assert_never_counts(&[
            "package.json",
            "config/app.yaml",
            "deploy/values.yml",
            "pyproject.toml",
            "tox.ini",
            ".env",
            "src/.eslintrc",
            "apps/web/.prettierrc.js",
            ".github/workflows/release.sh",
            ".husky/pre-commit",
            "vite.config.ts",
            "apps/web/next.config.mjs",
        ]);
    }

    #[test]
    fn test_lockfiles_never_count() {
        assert_never_counts(&[
            "Cargo.lock",
            "web/yarn.lock",
            "poetry.lock",
            "go.sum",
            "services/api/go.sum",
            "bun.lockb",
        ]);
    }

    #[test]
    fn test_generated_output_never_counts() {
        assert_never_counts(&[
            "node_modules/react/index.js",
            "packages/ui/dist/index.js",
            "build/app.js",
            "target/debug/build/out.rs",
            "vendor/github.com/pkg/errors/errors.go",
            "app/__pycache__/models.cpython-312.pyc",
            ".next/server/page.js",
            "public/jquery.min.js",
            "src/schema.generated.ts",
        ]);
    }

    /// A batch is noted in one write. One that changes nothing, the empty one
    /// included, writes nothing, and returns at once with the lock held
    /// elsewhere.
    #[test]
    fn test_a_batch_of_folders_is_noted_under_one_lock() {
        let dir = tempdir().unwrap();
        let none: [(&str, bool); 0] = [];
        record_folders(dir.path(), &key("s1"), &none);
        assert!(!ledger_path(dir.path(), &key("s1")).exists());

        let batch = [
            ("src/billing", false),
            ("services/auth", true),
            ("services/auth", false),
        ];
        record_folders(dir.path(), &key("s1"), &batch);
        assert_eq!(
            folders(dir.path(), &key("s1")),
            (
                vec!["services/auth".to_string()],
                vec!["src/billing".to_string()]
            )
        );

        let _held = lock(dir.path(), Duration::ZERO).expect("the lock");
        let started = Instant::now();
        record_folders(dir.path(), &key("s1"), &batch);
        assert!(started.elapsed() < LOCK_WAIT, "a no-op waited on the lock");
    }

    // ── the lock ─────────────────────────────────────────────────────────

    /// A writer that cannot take the lock in time drops its change: it never
    /// writes without the lock. This waits out the real [`LOCK_WAIT`].
    #[test]
    fn test_a_write_that_cannot_take_the_lock_is_dropped() {
        let dir = tempdir().unwrap();
        let _held = lock(dir.path(), Duration::ZERO).expect("the lock");

        record(dir.path(), &key("s1"), ["Adopt RS256"]);

        assert!(!ledger_path(dir.path(), &key("s1")).exists());
    }

    /// A writer that finds the lock held waits for it, then writes.
    #[test]
    fn test_a_write_waits_for_the_lock_holder() {
        let dir = tempdir().unwrap();
        let held = lock(dir.path(), Duration::ZERO).expect("the lock");
        let path = dir.path().to_path_buf();
        let writer = std::thread::spawn(move || {
            update_within(&path, &key("s1"), Duration::from_secs(30), |l| {
                l.briefed.insert("Adopt RS256".to_string());
            });
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            briefed(dir.path(), &key("s1")).is_empty(),
            "written while the lock was held"
        );

        drop(held);
        writer.join().unwrap();

        assert_eq!(briefed(dir.path(), &key("s1")), ["Adopt RS256"]);
    }

    /// Something other than a file where the lock belongs defeats the lock,
    /// and the change is dropped rather than written unlocked.
    #[test]
    fn test_an_unopenable_lock_file_drops_the_write() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(dir.path().join(LOCK_FILE_NAME)).unwrap();

        record(dir.path(), &key("s1"), ["Adopt RS256"]);

        assert!(!ledger_path(dir.path(), &key("s1")).exists());
    }

    /// Many hook runs writing at once: every decision lands and the file
    /// stays whole. Without the lock they race through `write_secure`'s one
    /// `.tmp` path, and decisions or the whole file are lost.
    #[test]
    fn test_concurrent_writers_lose_neither_the_file_nor_a_decision() {
        let dir = tempdir().unwrap();
        let writers = 16;
        let start = std::sync::Arc::new(std::sync::Barrier::new(writers));
        let handles: Vec<_> = (0..writers)
            .map(|i| {
                let path = dir.path().to_path_buf();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    update_within(&path, &key("s1"), Duration::from_secs(30), |l| {
                        l.briefed.insert(format!("Decision {i}"));
                    });
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let text = std::fs::read_to_string(ledger_path(dir.path(), &key("s1"))).unwrap();
        let ledger: BriefLedger = serde_json::from_str(&text).expect("a whole record");
        assert_eq!(ledger.briefed.len(), writers);
    }

    // ── reported ADRs ────────────────────────────────────────────────────

    /// A key is returned by the write that added it and never again, and the
    /// decisions the record already holds are left alone.
    #[test]
    fn test_a_reported_adr_is_returned_once() {
        let dir = tempdir().unwrap();
        record(dir.path(), &key("s1"), ["Adopt RS256"]);

        assert_eq!(
            report_adrs(dir.path(), &key("s1"), ["grp-1", "adr-9"]),
            ["grp-1", "adr-9"]
        );
        assert_eq!(
            report_adrs(dir.path(), &key("s1"), ["adr-9", "grp-2"]),
            ["grp-2"]
        );
        assert!(report_adrs(dir.path(), &key("s1"), ["grp-1"]).is_empty());
        assert!(report_adrs(dir.path(), &key("s1"), []).is_empty());

        assert_eq!(report_adrs(dir.path(), &key("s2"), ["grp-1"]), ["grp-1"]);
        assert_eq!(briefed(dir.path(), &key("s1")), ["Adopt RS256"]);
    }

    /// A report that cannot take the lock returns nothing, so its caller
    /// sends nothing. This waits out the real [`LOCK_WAIT`].
    #[test]
    fn test_a_report_that_cannot_take_the_lock_returns_nothing() {
        let dir = tempdir().unwrap();
        let _held = lock(dir.path(), Duration::ZERO).expect("the lock");

        assert!(report_adrs(dir.path(), &key("s1"), ["grp-1"]).is_empty());
        assert!(!ledger_path(dir.path(), &key("s1")).exists());
    }

    /// A report whose write fails returns nothing either: the key was never
    /// recorded, and returning it would let a later write report it again.
    #[test]
    fn test_a_report_whose_write_fails_returns_nothing() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(ledger_path(dir.path(), &key("s1"))).unwrap();

        assert!(report_adrs(dir.path(), &key("s1"), ["grp-1"]).is_empty());
    }

    /// A record written before the reported set existed still loads whole:
    /// the new field defaults to empty rather than emptying the session.
    #[test]
    fn test_a_record_without_reported_adrs_still_loads() {
        let dir = tempdir().unwrap();
        std::fs::write(
            ledger_path(dir.path(), &key("s1")),
            format!(r#"{{"format_version":{FORMAT_VERSION},"briefed":["Adopt RS256"]}}"#),
        )
        .unwrap();

        let ledger = load(dir.path(), &key("s1"));
        assert_eq!(briefed(dir.path(), &key("s1")), ["Adopt RS256"]);
        assert!(ledger.reported_adrs.is_empty());
    }

    // ── what Actual added to context ─────────────────────────────────────

    /// A record written before the context counts existed still loads whole,
    /// with every count at zero.
    #[test]
    fn test_a_record_without_context_counts_still_loads() {
        let dir = tempdir().unwrap();
        std::fs::write(
            ledger_path(dir.path(), &key("s1")),
            format!(
                r#"{{"format_version":{FORMAT_VERSION},"briefed":["Adopt RS256"],"briefed_chars":120}}"#
            ),
        )
        .unwrap();

        let ledger = load(dir.path(), &key("s1"));
        assert_eq!(briefed(dir.path(), &key("s1")), ["Adopt RS256"]);
        assert_eq!(ledger.briefed_chars, 120);
        assert_eq!(ledger.check_chars, 0);
        assert_eq!(ledger.context_chars, ContextChars::default());
    }

    /// Each source keeps its own count: a brief under `brief`, a plan gate's
    /// reply under `plan_check`, a diff gate's under `impl_check`. Only the
    /// gates' replies count toward `check_chars`, and only a brief toward
    /// `briefed_chars`.
    #[test]
    fn test_context_is_counted_by_source() {
        let dir = tempdir().unwrap();
        record_brief(dir.path(), &key("s1"), ["Adopt RS256"], 100);
        record_check_message(dir.path(), &key("s1"), ArtifactKind::Plan, 30);
        record_check_message(dir.path(), &key("s1"), ArtifactKind::Diff, 7);
        record_check_message(dir.path(), &key("s1"), ArtifactKind::Diff, 0);

        let ledger = load(dir.path(), &key("s1"));
        assert_eq!(
            ledger.context_chars,
            ContextChars {
                brief: 100,
                plan_check: 30,
                impl_check: 7,
            }
        );
        assert_eq!(ledger.context_chars.total(), 137);
        assert_eq!(ledger.briefed_chars, 100);
        assert_eq!(ledger.check_chars, 37);
    }

    /// Only the first mark is told to send the note, and the note is counted
    /// once.
    #[test]
    fn test_only_the_first_mark_sends_the_note() {
        let dir = tempdir().unwrap();
        assert!(mark_budget_spent(dir.path(), &key("s1"), 50));
        assert!(!mark_budget_spent(dir.path(), &key("s1"), 50));
        let ledger = load(dir.path(), &key("s1"));
        assert!(ledger.budget_spent);
        assert_eq!(ledger.context_chars.brief, 50);
    }

    // ── checked and breached ADRs ────────────────────────────────────────

    fn keys(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|key| key.to_string()).collect()
    }

    /// `keys` each judged with `verdict`, as a round passes them.
    fn judged<'a>(keys: &[&'a str], verdict: Verdict) -> Vec<(&'a str, Verdict)> {
        keys.iter().map(|&key| (key, verdict)).collect()
    }

    fn na<'a>(keys: &[&'a str]) -> Vec<(&'a str, Verdict)> {
        judged(keys, Verdict::NotApplicable)
    }

    /// A key is returned by the write that added it to its stage's set and
    /// never again. Stages, the two events, sessions and the context event's
    /// set each count apart.
    #[test]
    fn test_a_checked_adr_is_returned_once_per_stage_and_event() {
        let dir = tempdir().unwrap();
        let s1 = key("s1");
        assert_eq!(report_adrs(dir.path(), &s1, ["grp-1"]), ["grp-1"]);

        assert_eq!(
            report_checks(
                dir.path(),
                &s1,
                "plan",
                &na(&["grp-1", "adr-9"]),
                &["grp-1"]
            ),
            (keys(&["grp-1", "adr-9"]), keys(&["grp-1"]))
        );
        assert_eq!(
            report_checks(
                dir.path(),
                &s1,
                "plan",
                &na(&["grp-1", "adr-9"]),
                &["grp-1"]
            ),
            (vec![], vec![])
        );
        assert_eq!(
            report_checks(dir.path(), &s1, "plan", &na(&["adr-9"]), &["adr-9"]),
            (vec![], keys(&["adr-9"])),
            "a breach of an ADR already reported as used"
        );
        assert_eq!(
            report_checks(
                dir.path(),
                &s1,
                "implementation",
                &na(&["grp-1"]),
                &["grp-1"]
            ),
            (keys(&["grp-1"]), keys(&["grp-1"]))
        );
        assert_eq!(
            report_checks(dir.path(), &key("s2"), "plan", &na(&["grp-1"]), &[]),
            (keys(&["grp-1"]), vec![])
        );

        assert_eq!(report_adrs(dir.path(), &s1, ["grp-1", "adr-9"]), ["adr-9"]);
        let ledger = load(dir.path(), &s1);
        let recorded = |keys: &[&str]| -> BTreeMap<String, Verdict> {
            keys.iter()
                .map(|key| (key.to_string(), Verdict::NotApplicable))
                .collect()
        };
        assert_eq!(
            ledger.reported_verdicts,
            BTreeMap::from([
                ("implementation".to_string(), recorded(&["grp-1"])),
                ("plan".to_string(), recorded(&["adr-9", "grp-1"])),
            ])
        );
    }

    /// A used ADR is returned again only when a later round's verdict for it
    /// is stronger than the strongest already returned at that stage: not
    /// applicable, then followed, then requires a decision, then conflicting.
    /// A weaker or equal verdict returns nothing and leaves the record alone.
    #[test]
    fn test_a_used_adr_is_returned_again_only_with_a_stronger_verdict() {
        use Verdict::{Conflicting, Followed, NotApplicable, RequiresDecision};
        let dir = tempdir().unwrap();
        let s1 = key("s1");
        let round = |verdict| report_checks(dir.path(), &s1, "plan", &[("grp-1", verdict)], &[]).0;

        assert_eq!(round(NotApplicable), ["grp-1"]);
        assert_eq!(round(NotApplicable), Vec::<String>::new());
        assert_eq!(round(Followed), ["grp-1"]);
        assert_eq!(round(NotApplicable), Vec::<String>::new());
        assert_eq!(round(Followed), Vec::<String>::new());
        assert_eq!(round(RequiresDecision), ["grp-1"]);
        assert_eq!(
            load(dir.path(), &s1).reported_verdicts["plan"]["grp-1"],
            RequiresDecision
        );
        assert_eq!(round(Followed), Vec::<String>::new());
        assert_eq!(round(RequiresDecision), Vec::<String>::new());
        assert_eq!(round(Conflicting), ["grp-1"]);
        assert_eq!(round(RequiresDecision), Vec::<String>::new());
        assert_eq!(
            load(dir.path(), &s1).reported_verdicts["plan"]["grp-1"],
            Conflicting
        );

        assert_eq!(
            report_checks(
                dir.path(),
                &s1,
                "plan",
                &[("grp-1", Followed), ("adr-9", Followed)],
                &[]
            ),
            (keys(&["adr-9"]), vec![]),
            "only the ADR whose verdict rose"
        );
        assert_eq!(
            report_checks(
                dir.path(),
                &s1,
                "implementation",
                &[("grp-1", Followed)],
                &[]
            ),
            (keys(&["grp-1"]), vec![]),
            "another stage starts from nothing"
        );
    }

    /// A round with nothing new needs neither the lock nor a write, so with
    /// the lock held elsewhere it returns at once. A new key, the control,
    /// waits out the real [`LOCK_WAIT`] and is dropped, so nothing is sent.
    #[test]
    fn test_a_check_with_nothing_new_skips_the_lock() {
        let dir = tempdir().unwrap();
        report_checks(dir.path(), &key("s1"), "plan", &na(&["grp-1"]), &["grp-1"]);
        let path = ledger_path(dir.path(), &key("s1"));
        let before = std::fs::read_to_string(&path).unwrap();
        let _held = lock(dir.path(), Duration::ZERO).expect("the lock");

        let started = Instant::now();
        for breached in [&["grp-1"][..], &[]] {
            assert_eq!(
                report_checks(dir.path(), &key("s1"), "plan", &na(&["grp-1"]), breached),
                (vec![], vec![])
            );
        }
        assert!(started.elapsed() < LOCK_WAIT, "a no-op waited on the lock");

        assert_eq!(
            report_checks(
                dir.path(),
                &key("s1"),
                "implementation",
                &na(&["grp-1"]),
                &[]
            ),
            (vec![], vec![])
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    /// A check whose write fails returns nothing: the keys were never
    /// recorded, so a later round reports them instead.
    #[test]
    fn test_a_check_whose_write_fails_returns_nothing() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(ledger_path(dir.path(), &key("s1"))).unwrap();

        assert_eq!(
            report_checks(dir.path(), &key("s1"), "plan", &na(&["grp-1"]), &["grp-1"]),
            (vec![], vec![])
        );
    }

    /// A record from a CLI that sent no verdict holds its used ADRs in
    /// `reported_used`. It still loads with everything else it held, and each
    /// of those ADRs is returned once more, so its next event carries one.
    #[test]
    fn test_a_record_from_before_verdicts_reports_each_used_adr_once_more() {
        let dir = tempdir().unwrap();
        std::fs::write(
            ledger_path(dir.path(), &key("s1")),
            format!(
                r#"{{"format_version":{FORMAT_VERSION},"reported_adrs":["grp-1"],"reported_used":{{"plan":["grp-1"]}},"reported_breached":{{"plan":["grp-1"]}}}}"#
            ),
        )
        .unwrap();

        assert_eq!(load(dir.path(), &key("s1")).reported_adrs.len(), 1);
        assert_eq!(
            report_checks(dir.path(), &key("s1"), "plan", &na(&["grp-1"]), &["grp-1"]),
            (keys(&["grp-1"]), vec![])
        );
        assert_eq!(
            report_checks(dir.path(), &key("s1"), "plan", &na(&["grp-1"]), &[]),
            (vec![], vec![])
        );
    }

    /// A record written before the gates' sets existed keeps what it held,
    /// and its gate sets read as empty.
    #[test]
    fn test_a_record_without_the_gate_sets_still_loads() {
        let dir = tempdir().unwrap();
        std::fs::write(
            ledger_path(dir.path(), &key("s1")),
            format!(
                r#"{{"format_version":{FORMAT_VERSION},"briefed":["Adopt RS256"],"reported_adrs":["grp-1"]}}"#
            ),
        )
        .unwrap();

        let ledger = load(dir.path(), &key("s1"));
        assert_eq!(ledger.reported_adrs.len(), 1);
        assert!(ledger.reported_verdicts.is_empty());
        assert!(ledger.reported_breached.is_empty());
        assert_eq!(
            report_checks(dir.path(), &key("s1"), "plan", &na(&["grp-1"]), &[]),
            (keys(&["grp-1"]), vec![])
        );
        assert_eq!(briefed(dir.path(), &key("s1")), ["Adopt RS256"]);
    }

    /// The read-only twins answer what the writes would add, and write
    /// nothing.
    #[test]
    fn test_unreported_twins_answer_like_the_writes_and_write_nothing() {
        let dir = tempdir().unwrap();
        let key = LedgerKey {
            session_id: "s",
            rules_dir: Path::new("/repo/.actual/rules"),
        };
        assert_eq!(report_adrs(dir.path(), &key, ["a"]), ["a"]);
        assert_eq!(
            report_checks(dir.path(), &key, "plan", &na(&["u1"]), &["b1"]),
            (vec!["u1".to_string()], vec!["b1".to_string()])
        );
        let before = load(dir.path(), &key);

        assert_eq!(unreported_adrs(dir.path(), &key, ["a", "b", "b"]), ["b"]);
        assert_eq!(
            unreported_checks(dir.path(), &key, "plan", &na(&["u1", "u2"]), &["b1"]),
            (vec!["u2".to_string()], Vec::new())
        );
        assert_eq!(
            unreported_checks(
                dir.path(),
                &key,
                "plan",
                &judged(&["u1"], Verdict::Followed),
                &[]
            ),
            (vec!["u1".to_string()], Vec::new()),
            "a stronger verdict than the one recorded"
        );
        assert_eq!(
            unreported_checks(dir.path(), &key, "impl", &na(&["u1"]), &[]),
            (vec!["u1".to_string()], Vec::new())
        );
        assert_eq!(load(dir.path(), &key), before);
    }
}
