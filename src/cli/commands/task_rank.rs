//! The session's task ranking: which rules the task in hand is about, scored
//! once from the first prompt and refreshed by the gates, so `rules brief` can
//! put the rules that matter to the work ahead of ones that merely match a
//! path.
//!
//! # Design
//!
//! **Why it exists.** `rules brief` runs on every read and write inside a
//! two-second hook timeout, and scores a file by its path alone. It has no idea
//! what the agent is doing, so with its default limit of two decisions a file
//! that many rules cover shows the two the path favours, not the two the task
//! needs. The gates already rank by what the agent is doing (stage 2 reads the
//! plan or the diff), but a model call per read is far too slow and too costly.
//! So the task is ranked once, off the critical path, and the brief reads the
//! answer from a file.
//!
//! **Two sources, one answer.** The prompt rank is a model call made in a
//! detached child the first substantive prompt of a session starts (see
//! [`start_prompt_rank`]). The gates' own stage-2 scores, which they compute
//! anyway against a real plan or diff, are written here too (see
//! [`record_gate_scores`]) at no extra cost. They are kept apart so a gate's
//! score, which judged real work, always outranks the prompt's guess, whichever
//! finished last.
//!
//! **A prior, never a filter.** The ranking only reorders what the path search
//! already found: a decision some document of which the ranker scored as
//! governing goes first, one every document of which it scored as unrelated goes
//! last, and anything unscored keeps its place between them. Nothing is dropped
//! and nothing is admitted, because the ranker saw at most the candidates the
//! prompt's words retrieved, so a rule it never saw says nothing about whether
//! the rule applies.
//!
//! **Fails open to today's behaviour.** No file, an unreadable or foreign-version
//! file, a disabled rank, a missing runner, a late or failed rank: each leaves
//! the brief ordered by path, as it was before this module existed.
//!
//! **Where it lives.** Beside the brief memory, under the user's config
//! directory and never in the governed repository, one JSON file per
//! `(session_id, rules_dir)`, written atomically and pruned after
//! [`SESSION_MAX_AGE`]. It holds rule slugs and scores 0 to 9, never a prompt:
//! the prompt travels to the child on its stdin and is not written down.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::ActualError;
use crate::rules::scope::index::{AdrGroup, Query, ScopeIndex};
use crate::rules::scope::rank::{GATE_RANK_BUDGET, GOVERNS_AT, RELATED_AT};
use crate::rules::scope::{self, select};
use crate::runner::structured::StructuredRunner;

use super::rules_rank;

/// The variable that turns the prompt rank off. The gates' own rank has its own
/// switch in the plugin (`ACTUAL_GATE_RANK`); this one is read here, so every
/// hook host and every CLI version that has the rank honours it.
pub const PROMPT_RANK_ENV: &str = "ACTUAL_PROMPT_RANK";

const FORMAT_VERSION: u32 = 1;
const DIR_NAME: &str = "task-ranks";
const SESSION_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The shortest prompt worth a model call, in characters once trimmed. "hi",
/// "continue" and "yes" say nothing about the task, and the first prompt
/// that does is ranked instead.
const MIN_PROMPT_CHARS: usize = 20;

/// The most of a prompt the ranker reads. A long paste says what the task is
/// in its first few thousand characters, and the rest is cost.
const MAX_PROMPT_CHARS: usize = 4000;

/// How many candidates the prompt's words retrieve for the ranker, and how many
/// the rank may keep. Candidates match what the gates use, so a prompt costs
/// about what a gate round's rank does; the limit is low so a small rule set,
/// which a path search already orders well, does not pay for a rank.
const PROMPT_CANDIDATES: usize = 60;
const PROMPT_LIMIT: usize = 10;

/// How much the rules a decision holds are about the task, coarsest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Tier {
    /// A document of the decision scored as governing the task.
    Governs,
    /// Unscored, or scored as related: no reason to move it.
    Unknown,
    /// Every document of the decision was scored, and all as unrelated.
    Unrelated,
}

/// The scores one session has for its rule documents, by slug, 0 to 9.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskRank {
    format_version: u32,
    /// The first substantive prompt has been claimed, so no later prompt
    /// starts another rank.
    prompt_started: bool,
    /// Scores from the prompt rank.
    prompt: BTreeMap<String, u64>,
    /// Scores from a gate's stage 2, which judged a real plan or diff.
    gates: BTreeMap<String, u64>,
}

impl TaskRank {
    /// A document's score: the gates' if a gate scored it, else the prompt's.
    pub fn score(&self, slug: &str) -> Option<u64> {
        self.gates
            .get(slug)
            .or_else(|| self.prompt.get(slug))
            .copied()
    }

    /// Whether any document has a score.
    pub fn is_empty(&self) -> bool {
        self.gates.is_empty() && self.prompt.is_empty()
    }

    /// Where a decision whose documents have these slugs falls.
    pub(crate) fn tier<'a>(&self, slugs: impl IntoIterator<Item = &'a str>) -> Tier {
        let mut scores = Vec::new();
        let mut unscored = false;
        for slug in slugs {
            match self.score(slug) {
                Some(score) => scores.push(score),
                None => unscored = true,
            }
        }
        if scores.iter().any(|&score| score >= GOVERNS_AT) {
            Tier::Governs
        } else if !unscored && !scores.is_empty() && scores.iter().all(|&s| s < RELATED_AT) {
            Tier::Unrelated
        } else {
            Tier::Unknown
        }
    }

    /// Put `decisions` in task order: governing ones first, unrelated ones last,
    /// each group keeping the order the path search gave it. A no-op with no
    /// scores.
    pub(crate) fn order(&self, decisions: &mut [AdrGroup]) {
        if self.is_empty() {
            return;
        }
        decisions.sort_by_key(|decision| {
            self.tier(
                decision
                    .documents
                    .iter()
                    .map(|document| document.slug.as_str()),
            )
        });
    }
}

/// The directory task rankings live in, under the user's config directory.
pub fn ranks_dir() -> Option<PathBuf> {
    crate::config::paths::config_dir()
        .ok()
        .map(|dir| dir.join(DIR_NAME))
}

/// The file for a session. The rules directory is resolved first, so a hook
/// handed the same directory spelled two ways (a symlink, a `..`) reads and
/// writes one file.
fn path_for(dir: &Path, session_id: &str, rules_dir: &Path) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(
        super::rules_brief::resolve(rules_dir)
            .as_os_str()
            .as_encoded_bytes(),
    );
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    dir.join(format!("{hex}.json"))
}

/// The session's ranking, or an empty one when absent, unreadable, corrupt or
/// written by another format version.
pub fn load(dir: &Path, session_id: &str, rules_dir: &Path) -> TaskRank {
    std::fs::read_to_string(path_for(dir, session_id, rules_dir))
        .ok()
        .and_then(|text| serde_json::from_str::<TaskRank>(&text).ok())
        .filter(|rank| rank.format_version == FORMAT_VERSION)
        .unwrap_or_default()
}

/// Persist `rank`, best effort, pruning stale files while there.
fn store(dir: &Path, session_id: &str, rules_dir: &Path, rank: &TaskRank) {
    let mut to_write = rank.clone();
    to_write.format_version = FORMAT_VERSION;
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_string(&to_write) {
        let _ = crate::config::paths::write_secure(
            &path_for(dir, session_id, rules_dir),
            json.as_bytes(),
        );
    }
    prune_stale(dir);
}

/// Forget a session's ranking: its context was cleared, so the task is new.
pub fn reset(dir: &Path, session_id: &str, rules_dir: &Path) {
    let _ = std::fs::remove_file(path_for(dir, session_id, rules_dir));
}

fn prune_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        // An age that cannot be read keeps the file: pruning is a convenience.
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .is_some_and(|modified| {
                now.duration_since(modified).unwrap_or_default() > SESSION_MAX_AGE
            });
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Keep what a gate's stage 2 scored, so the brief orders by it. `scores` pairs
/// a document's slug with its 0 to 9 score. Does nothing for an empty list, so a
/// gate round whose rank did not run never touches the file.
pub fn record_gate_scores(
    session_id: &str,
    rules_dir: &Path,
    scores: impl IntoIterator<Item = (String, u64)>,
) {
    if let Some(dir) = ranks_dir() {
        record_gate_scores_in(&dir, session_id, rules_dir, scores);
    }
}

pub(crate) fn record_gate_scores_in(
    dir: &Path,
    session_id: &str,
    rules_dir: &Path,
    scores: impl IntoIterator<Item = (String, u64)>,
) {
    let mut scores = scores.into_iter().peekable();
    if scores.peek().is_none() {
        return;
    }
    let mut rank = load(dir, session_id, rules_dir);
    rank.gates.extend(scores);
    store(dir, session_id, rules_dir, &rank);
}

// ── the prompt rank ─────────────────────────────────────────────────────

/// What the detached child needs to rank one prompt. Sent on its stdin, never
/// on its command line or to disk, so the prompt is not left in `ps` or in a
/// file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptRank {
    pub session_id: String,
    pub prompt: String,
    pub root: PathBuf,
    pub rules_dir: PathBuf,
    /// Whether the session is Codex's, which tries the OpenAI backends first.
    pub codex: bool,
}

/// Whether a prompt rank may start: not turned off, and not inside one of this
/// CLI's own runner subprocesses, whose hooks must not start work of their own.
fn enabled(setting: Option<&str>, in_subprocess: bool) -> bool {
    !in_subprocess && !setting.is_some_and(|value| value.eq_ignore_ascii_case("off"))
}

/// `prompt` trimmed and cut to what the ranker reads, or `None` when it is too
/// short to say what the task is.
fn usable_prompt(prompt: &str) -> Option<String> {
    let trimmed = prompt.trim();
    (trimmed.chars().count() >= MIN_PROMPT_CHARS)
        .then(|| trimmed.chars().take(MAX_PROMPT_CHARS).collect())
}

/// Claim the session's first substantive prompt. True exactly once per session
/// (per clear), which is what makes the rank one model call per session and not
/// one per prompt.
fn claim(dir: &Path, session_id: &str, rules_dir: &Path) -> bool {
    let mut rank = load(dir, session_id, rules_dir);
    if rank.prompt_started {
        return false;
    }
    rank.prompt_started = true;
    store(dir, session_id, rules_dir, &rank);
    true
}

/// Start ranking this session's rules against its first substantive prompt, in
/// a detached child, and return at once. Called from the `UserPromptSubmit` turn
/// start, whose hook must print nothing and finish fast: this spawns and
/// returns, never waits for the model.
///
/// Silent whatever happens. Returns whether a child was started, for tests.
pub(super) fn start_prompt_rank(
    session_id: &str,
    prompt: &str,
    root: &Path,
    rules_dir: &Path,
    codex: bool,
) -> bool {
    let setting = std::env::var(PROMPT_RANK_ENV).ok();
    let in_subprocess =
        std::env::var_os(crate::runner::subprocess::SUBPROCESS_MARKER_ENV).is_some();
    if !enabled(setting.as_deref(), in_subprocess) || session_id.is_empty() {
        return false;
    }
    let Some(prompt) = usable_prompt(prompt) else {
        return false;
    };
    if !ranks_dir().is_some_and(|dir| claim(&dir, session_id, rules_dir)) {
        return false;
    }
    spawn_child(&PromptRank {
        session_id: session_id.to_string(),
        prompt,
        root: root.to_path_buf(),
        rules_dir: rules_dir.to_path_buf(),
        codex,
    })
}

#[cfg(not(test))]
fn spawn_child(spec: &PromptRank) -> bool {
    spawn_child_from(std::env::current_exe(), spec)
}

/// Under test nothing is spawned: the spec is captured instead, so a unit test
/// neither forks a CLI nor makes a model call.
#[cfg(test)]
fn spawn_child(spec: &PromptRank) -> bool {
    SPAWNED.with(|cell| cell.borrow_mut().push(spec.clone()));
    true
}

#[cfg(test)]
thread_local! {
    static SPAWNED: std::cell::RefCell<Vec<PromptRank>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The prompt ranks a test started, which a unit test captures in place of a
/// child process, and forgets.
#[cfg(test)]
pub(super) fn take_spawned() -> Vec<PromptRank> {
    SPAWNED.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
}

/// Spawn the child for a resolved executable, or do nothing when the path could
/// not be resolved. Split out so that failure is testable.
#[cfg_attr(test, allow(dead_code))]
fn spawn_child_from(exe: std::io::Result<PathBuf>, spec: &PromptRank) -> bool {
    use std::io::Write;
    let Ok(exe) = exe else {
        return false;
    };
    let Ok(mut child) = child_command(exe).spawn() else {
        return false;
    };
    // The spec is far below a pipe's buffer, so this never blocks on a child
    // that has not read yet. A failed write leaves the child an empty spec,
    // which it reads as nothing to do.
    if let (Some(mut stdin), Ok(json)) = (child.stdin.take(), serde_json::to_vec(spec)) {
        let _ = stdin.write_all(&json);
    }
    true
}

/// The child's command: the hidden subcommand and nothing else, with its output
/// discarded and its own process group, as the telemetry uploader has. Codex
/// kills a command's process group once the command returns, and a hook that
/// led its terminal's session hangs that group up when it exits; either would
/// kill the rank partway through its model call.
fn child_command(exe: PathBuf) -> std::process::Command {
    let mut child = std::process::Command::new(exe);
    child
        .arg("__rank-prompt")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut child, 0);
    child
}

/// Score the candidates `prompt` retrieves from `index`, as `(slug, score)`.
/// Empty when no model was wanted (the candidates fit the limit), none was
/// available, or the rank failed or ran out of `budget`.
pub(crate) async fn rank_prompt<R: StructuredRunner>(
    index: &ScopeIndex,
    prompt: &str,
    runner: &R,
    model: Option<&str>,
    budget: Duration,
) -> Vec<(String, u64)> {
    let prefiltered =
        select::prefilter(index, &Query::new(prompt), PROMPT_LIMIT, PROMPT_CANDIDATES);
    let selection = prefiltered.rank_within(runner, model, None, budget).await;
    if !selection.stage2.is_applied() {
        return Vec::new();
    }
    selection
        .considered
        .iter()
        .filter_map(|rule| rule.rank_score.map(|score| (rule.slug.clone(), score)))
        .collect()
}

/// The `__rank-prompt` subcommand: read the spec from stdin, rank, record.
/// Never fails: this is a background nicety whose every failure leaves the
/// brief as it was.
pub fn exec_rank_prompt() -> Result<(), ActualError> {
    let raw = super::check_engine::capped_read(std::io::stdin(), "the prompt rank");
    rank_from(&raw.unwrap_or_default());
    Ok(())
}

/// Rank for the spec in `raw`, or do nothing when it is not one.
fn rank_from(raw: &str) {
    if let Ok(spec) = serde_json::from_str::<PromptRank>(raw) {
        run(&spec);
    }
}

fn run(spec: &PromptRank) {
    // `None` is a step that could not run; the child has nothing to report.
    let _ = try_run(spec);
}

fn try_run(spec: &PromptRank) -> Option<()> {
    let dir = ranks_dir()?;
    let Ok(resolved) = scope::resolve_in(&spec.rules_dir, &spec.root, false) else {
        return None;
    };
    let cfg = crate::config::paths::load().unwrap_or_default();
    let defaults = if spec.codex {
        rules_rank::CODEX_DEFAULT_RUNNERS
    } else {
        rules_rank::DEFAULT_RUNNERS
    };
    let Ok(runner) = rules_rank::resolve_for_rank(None, None, &cfg, defaults) else {
        return None;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let scores = runtime.block_on(rank_prompt(
        &resolved.index,
        &spec.prompt,
        &runner.runner,
        runner.model.as_deref(),
        GATE_RANK_BUDGET,
    ));
    record_prompt_scores(&dir, &spec.session_id, &spec.rules_dir, scores);
    Some(())
}

/// Keep the prompt rank's scores. Loaded afresh, so a gate's scores written
/// while the model call ran are kept.
fn record_prompt_scores(
    dir: &Path,
    session_id: &str,
    rules_dir: &Path,
    scores: Vec<(String, u64)>,
) {
    if scores.is_empty() {
        return;
    }
    let mut rank = load(dir, session_id, rules_dir);
    rank.prompt = scores.into_iter().collect();
    store(dir, session_id, rules_dir, &rank);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ActualError;
    use crate::runner::structured::Tuning;

    fn rank_with(prompt: &[(&str, u64)], gates: &[(&str, u64)]) -> TaskRank {
        let mut rank = TaskRank {
            prompt: prompt.iter().map(|(s, n)| (s.to_string(), *n)).collect(),
            gates: gates.iter().map(|(s, n)| (s.to_string(), *n)).collect(),
            ..TaskRank::default()
        };
        rank.format_version = FORMAT_VERSION;
        rank
    }

    #[test]
    fn test_a_gate_score_outranks_the_prompt_score_for_one_document() {
        let rank = rank_with(&[("a", 9), ("b", 2)], &[("a", 1)]);
        assert_eq!(rank.score("a"), Some(1));
        assert_eq!(rank.score("b"), Some(2));
        assert_eq!(rank.score("c"), None);
        assert!(!rank.is_empty());
        assert!(TaskRank::default().is_empty());
    }

    #[test]
    fn test_tier_is_governs_when_any_document_governs() {
        let rank = rank_with(&[("a", 8), ("b", 0)], &[]);
        assert_eq!(rank.tier(["a", "b"]), Tier::Governs);
        // Even beside an unscored sibling.
        assert_eq!(rank.tier(["a", "z"]), Tier::Governs);
    }

    #[test]
    fn test_tier_is_unrelated_only_when_every_document_was_scored_low() {
        let rank = rank_with(&[("a", 1), ("b", 2), ("c", 4)], &[]);
        assert_eq!(rank.tier(["a", "b"]), Tier::Unrelated);
        // A related document, an unscored one, or no documents at all: no move.
        assert_eq!(rank.tier(["a", "c"]), Tier::Unknown);
        assert_eq!(rank.tier(["a", "z"]), Tier::Unknown);
        assert_eq!(rank.tier([]), Tier::Unknown);
    }

    #[test]
    fn test_tiers_sort_governing_first_and_unrelated_last() {
        let mut tiers = vec![Tier::Unrelated, Tier::Governs, Tier::Unknown];
        tiers.sort();
        assert_eq!(tiers, vec![Tier::Governs, Tier::Unknown, Tier::Unrelated]);
    }

    fn group(key: &str, slugs: &[&str]) -> AdrGroup {
        use crate::rules::scope::index::Match;
        AdrGroup {
            key: key.to_string(),
            candidate_group_id: None,
            title: None,
            score: 1.0,
            documents: slugs
                .iter()
                .map(|slug| Match {
                    slug: slug.to_string(),
                    relative_path: format!("{slug}.md"),
                    title: None,
                    adr: None,
                    adr_id: None,
                    candidate_group_id: None,
                    root: None,
                    score: 1.0,
                    contributions: Vec::new(),
                    matched_globs: Vec::new(),
                })
                .collect(),
        }
    }

    fn keys(decisions: &[AdrGroup]) -> Vec<&str> {
        decisions.iter().map(|d| d.key.as_str()).collect()
    }

    #[test]
    fn test_order_moves_governing_first_and_unrelated_last_keeping_ties_in_place() {
        let rank = rank_with(&[("low", 0), ("hit", 9)], &[]);
        let mut decisions = vec![
            group("first-unknown", &["x"]),
            group("unrelated", &["low"]),
            group("second-unknown", &["y"]),
            group("governing", &["hit"]),
        ];
        rank.order(&mut decisions);
        assert_eq!(
            keys(&decisions),
            ["governing", "first-unknown", "second-unknown", "unrelated"]
        );
    }

    #[test]
    fn test_order_without_scores_changes_nothing() {
        let mut decisions = vec![group("b", &["x"]), group("a", &["y"])];
        TaskRank::default().order(&mut decisions);
        assert_eq!(keys(&decisions), ["b", "a"]);
    }

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn test_a_ranking_round_trips_per_session_and_rules_dir() {
        let dir = scratch();
        let rules = Path::new("/nonexistent/rules");
        record_gate_scores_in(dir.path(), "s1", rules, [("a".to_string(), 9)]);
        assert_eq!(load(dir.path(), "s1", rules).score("a"), Some(9));
        // Another session, and another rules directory, see nothing.
        assert!(load(dir.path(), "s2", rules).is_empty());
        assert!(load(dir.path(), "s1", Path::new("/other/rules")).is_empty());
    }

    #[test]
    fn test_recording_no_gate_scores_writes_nothing() {
        let dir = scratch();
        record_gate_scores_in(dir.path(), "s1", Path::new("/r"), Vec::new());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn test_a_gate_round_replaces_its_earlier_scores_and_keeps_the_rest() {
        let dir = scratch();
        let rules = Path::new("/r");
        record_gate_scores_in(dir.path(), "s", rules, [("a".into(), 9), ("b".into(), 5)]);
        record_gate_scores_in(dir.path(), "s", rules, [("a".into(), 1)]);
        let rank = load(dir.path(), "s", rules);
        assert_eq!(rank.score("a"), Some(1));
        assert_eq!(rank.score("b"), Some(5));
    }

    #[test]
    fn test_a_corrupt_or_foreign_version_file_is_an_empty_ranking() {
        let dir = scratch();
        let rules = Path::new("/r");
        std::fs::write(path_for(dir.path(), "s", rules), "not json").unwrap();
        assert!(load(dir.path(), "s", rules).is_empty());
        let foreign = r#"{"format_version":99,"gates":{"a":9}}"#;
        std::fs::write(path_for(dir.path(), "s", rules), foreign).unwrap();
        assert!(load(dir.path(), "s", rules).is_empty());
    }

    #[test]
    fn test_reset_forgets_the_session() {
        let dir = scratch();
        let rules = Path::new("/r");
        record_gate_scores_in(dir.path(), "s", rules, [("a".into(), 9)]);
        reset(dir.path(), "s", rules);
        assert!(load(dir.path(), "s", rules).is_empty());
        // Resetting nothing is fine.
        reset(dir.path(), "s", rules);
    }

    #[test]
    fn test_store_prunes_files_older_than_a_week_and_keeps_others() {
        let dir = scratch();
        let old = dir.path().join("old.json");
        let fresh = dir.path().join("fresh.json");
        let other = dir.path().join("note.txt");
        for file in [&old, &fresh, &other] {
            std::fs::write(file, "{}").unwrap();
        }
        let eight_days = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(eight_days)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(eight_days)
            .unwrap();
        record_gate_scores_in(dir.path(), "s", Path::new("/r"), [("a".into(), 9)]);
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(other.exists(), "only .json files are pruned");
    }

    #[test]
    fn test_store_without_a_creatable_directory_does_nothing() {
        let dir = scratch();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        // A directory under a regular file cannot be made.
        record_gate_scores_in(
            &blocker.join("sub"),
            "s",
            Path::new("/r"),
            [("a".into(), 9)],
        );
        prune_stale(&blocker.join("missing"));
    }

    #[test]
    fn test_the_rank_is_enabled_unless_off_or_inside_a_runner_subprocess() {
        assert!(enabled(None, false));
        assert!(enabled(Some("on"), false));
        assert!(!enabled(Some("off"), false));
        assert!(!enabled(Some("OFF"), false));
        assert!(!enabled(None, true));
    }

    #[test]
    fn test_a_short_prompt_is_not_worth_a_rank_and_a_long_one_is_cut() {
        assert_eq!(usable_prompt("continue"), None);
        assert_eq!(
            usable_prompt("   yes please do that now   "),
            Some("yes please do that now".into())
        );
        let long = "x".repeat(MAX_PROMPT_CHARS + 500);
        assert_eq!(
            usable_prompt(&long).unwrap().chars().count(),
            MAX_PROMPT_CHARS
        );
    }

    #[test]
    fn test_the_first_substantive_prompt_is_claimed_once() {
        let dir = scratch();
        let rules = Path::new("/r");
        assert!(claim(dir.path(), "s", rules));
        assert!(!claim(dir.path(), "s", rules));
        // A cleared context is a new task.
        reset(dir.path(), "s", rules);
        assert!(claim(dir.path(), "s", rules));
    }

    #[test]
    fn test_prompt_scores_keep_a_gate_score_written_meanwhile() {
        let dir = scratch();
        let rules = Path::new("/r");
        record_gate_scores_in(dir.path(), "s", rules, [("a".into(), 9)]);
        record_prompt_scores(
            dir.path(),
            "s",
            rules,
            vec![("a".into(), 0), ("b".into(), 8)],
        );
        let rank = load(dir.path(), "s", rules);
        assert_eq!(rank.score("a"), Some(9));
        assert_eq!(rank.score("b"), Some(8));
        // An empty answer writes nothing.
        record_prompt_scores(dir.path(), "other", rules, Vec::new());
        assert!(load(dir.path(), "other", rules).is_empty());
    }

    #[test]
    fn test_the_child_command_is_the_hidden_subcommand_alone() {
        let command = child_command(PathBuf::from("/bin/actual"));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["__rank-prompt"]);
    }

    #[test]
    fn test_an_unresolvable_executable_starts_nothing() {
        let spec = PromptRank {
            session_id: "s".into(),
            prompt: "p".into(),
            root: PathBuf::from("/r"),
            rules_dir: PathBuf::from("/r/.actual/rules"),
            codex: false,
        };
        let missing = Err(std::io::Error::other("no current exe"));
        assert!(!spawn_child_from(missing, &spec));
        // A path that is not an executable fails to spawn, harmlessly.
        assert!(!spawn_child_from(
            Ok(PathBuf::from("/nonexistent/actual")),
            &spec
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_a_spawned_child_is_handed_the_spec_on_stdin() {
        let scratch = scratch();
        let out = scratch.path().join("stdin.json");
        let script = scratch.path().join("fake-actual");
        // A redirect creates its file before `cat` writes anything, so the
        // child renames a finished file into place for the wait below.
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat > '{0}.tmp' && mv '{0}.tmp' '{0}'\n",
                out.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = PromptRank {
            session_id: "s".into(),
            prompt: "add a retry to the token refresh".into(),
            root: PathBuf::from("/r"),
            rules_dir: PathBuf::from("/r/.actual/rules"),
            codex: true,
        };
        assert!(spawn_child_from(Ok(script), &spec));
        let started = std::time::Instant::now();
        while !out.exists() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let json = std::fs::read_to_string(&out).expect("the child should have run");
        let got: PromptRank = serde_json::from_str(&json).unwrap();
        assert_eq!(got, spec);
    }

    // ── the rank itself ─────────────────────────────────────────────────

    struct Scorer {
        answer: Result<serde_json::Value, &'static str>,
    }

    impl StructuredRunner for Scorer {
        async fn run_structured_json(
            &self,
            _prompt: &str,
            _schema: &str,
            _model: Option<&str>,
            _budget: Option<f64>,
            _tuning: Tuning,
        ) -> Result<serde_json::Value, ActualError> {
            self.answer
                .clone()
                .map_err(|message| ActualError::RunnerFailed {
                    message: message.to_string(),
                    stderr: String::new(),
                })
        }
    }

    /// A rule set of `n` documents about OAuth tokens, among as many about
    /// something else, so the words of a prompt about tokens say something in
    /// this corpus and retrieve exactly the `n`.
    fn index_of(n: usize) -> (tempfile::TempDir, ScopeIndex) {
        let root = scratch();
        let rules = root.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        for i in 0..n * 2 {
            let (slug, topic) = if i < n {
                (
                    format!("tokens-{i}"),
                    "rotate OAuth tokens and check revocation on verification",
                )
            } else {
                (
                    format!("terraform-{i}"),
                    "pin terraform providers to exact versions",
                )
            };
            std::fs::write(
                rules.join(format!("{slug}.md")),
                format!(
                    "---\nversion: 2\nname: {slug}\nmetadata:\n  actual:\n    adr_id: id-{slug}\n  scope:\n    root: .\n---\n\n# {slug}: Rules\n\nScope: applies when you {topic}.\n\n### Rules\n\n- **R-{i}** MUST: {topic}.\n"
                ),
            )
            .unwrap();
        }
        let resolved = scope::resolve_in(&rules, root.path(), true).unwrap();
        (root, resolved.index)
    }

    fn all_scores(n: usize, score: u64) -> serde_json::Value {
        let scores: serde_json::Map<String, serde_json::Value> =
            (1..=n).map(|i| (i.to_string(), score.into())).collect();
        serde_json::json!({ "scores": scores })
    }

    #[tokio::test]
    async fn test_the_prompt_rank_returns_every_candidates_score() {
        let (_root, index) = index_of(PROMPT_LIMIT + 3);
        let runner = Scorer {
            answer: Ok(all_scores(PROMPT_LIMIT + 3, 8)),
        };
        let scores = rank_prompt(
            &index,
            "rotate OAuth tokens and check revocation",
            &runner,
            None,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(scores.len(), PROMPT_LIMIT + 3);
        assert!(scores.iter().all(|(_, score)| *score == 8));
    }

    #[tokio::test]
    async fn test_a_small_rule_set_or_a_failed_rank_scores_nothing() {
        let prompt = "rotate OAuth tokens and check revocation";
        let (_root, small) = index_of(2);
        let runner = Scorer {
            answer: Ok(all_scores(2, 8)),
        };
        assert!(
            rank_prompt(&small, prompt, &runner, None, Duration::from_secs(5))
                .await
                .is_empty()
        );

        let (_root, big) = index_of(PROMPT_LIMIT + 3);
        let down = Scorer {
            answer: Err("runner is down"),
        };
        assert!(
            rank_prompt(&big, prompt, &down, None, Duration::from_secs(5))
                .await
                .is_empty()
        );
    }

    /// A `claude` that is signed in and answers every call with `output`.
    #[cfg(unix)]
    fn fake_claude(dir: &Path, output: &serde_json::Value) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let envelope = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "structured_output": output,
        });
        let script = dir.join("fake-claude.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{envelope}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// The whole child, in process: the spec names a rules directory and a
    /// prompt, the runner scores the candidates, and the session's ranking
    /// holds the scores. A spec that is not one, and a rules path that cannot
    /// be read, leave nothing.
    #[cfg(unix)]
    #[test]
    fn test_the_child_ranks_the_prompt_and_keeps_the_scores() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = scratch();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _file = EnvGuard::remove("ACTUAL_CONFIG");
        let bin = scratch();
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &all_scores(PROMPT_LIMIT + 3, 8))
                .to_str()
                .unwrap(),
        );
        let (root, _index) = index_of(PROMPT_LIMIT + 3);
        let rules_dir = root.path().join(".actual/rules");
        let spec = |session: &str, rules_dir: &Path| PromptRank {
            session_id: session.into(),
            prompt: "rotate OAuth tokens and check revocation".into(),
            root: root.path().to_path_buf(),
            rules_dir: rules_dir.to_path_buf(),
            codex: false,
        };
        let ranks = ranks_dir().unwrap();

        rank_from("not a spec");
        assert!(load(&ranks, "s1", &rules_dir).is_empty());

        rank_from(&serde_json::to_string(&spec("s1", &rules_dir)).unwrap());
        let kept = load(&ranks, "s1", &rules_dir);
        assert_eq!(kept.prompt.len(), PROMPT_LIMIT + 3);
        assert_eq!(kept.score("tokens-0"), Some(8));

        // A rules path that is a file cannot be read as a rule set.
        let not_a_dir = root.path().join("file");
        std::fs::write(&not_a_dir, "x").unwrap();
        rank_from(&serde_json::to_string(&spec("s2", &not_a_dir)).unwrap());
        assert!(load(&ranks, "s2", &not_a_dir).is_empty());

        // Codex's session tries the OpenAI backends first, and with none
        // available the rank is skipped.
        let mut codex = spec("s3", &rules_dir);
        codex.codex = true;
        let _binary = EnvGuard::set("CODEX_BINARY", "/nonexistent/codex");
        let _key = EnvGuard::remove("OPENAI_API_KEY");
        let _claude = EnvGuard::set("CLAUDE_BINARY", "/nonexistent/claude");
        let _anthropic = EnvGuard::remove("ANTHROPIC_API_KEY");
        rank_from(&serde_json::to_string(&codex).unwrap());
        assert!(load(&ranks, "s3", &rules_dir).is_empty());
    }

    // ── the turn start ──────────────────────────────────────────────────

    #[test]
    fn test_a_prompt_with_no_session_or_too_short_starts_nothing() {
        take_spawned();
        let root = Path::new("/r");
        let rules = Path::new("/r/.actual/rules");
        assert!(!start_prompt_rank(
            "",
            "add a retry to the token refresh",
            root,
            rules,
            false
        ));
        assert!(!start_prompt_rank("s", "ok", root, rules, false));
        assert!(take_spawned().is_empty());
    }
}
