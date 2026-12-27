//! Per-session state for the `--claude-hook` revision loop (`plan-check
//! --claude-hook` and `impl-check --claude-hook` both drive it): which rules
//! are already settled, how many rounds have run, and the durable,
//! append-only record of every explicit override and round-limit pass.
//!
//! # Design
//!
//! Mirrors `crate::rules::scope::cache`'s established pattern exactly: state
//! lives under the user's config directory, **never** inside the governed
//! repository, keyed by a hash of an identifier, one JSON file per key,
//! best-effort I/O that degrades to "start fresh" rather than surfacing an
//! error — a revision loop that cannot read its own memory should behave as
//! if this were round one, not fail the hook.
//!
//! **Identity is `(session_id, rules_dir)`, not `session_id` alone.**
//! `session_id` comes from the `PreToolUse` hook envelope: it is stable for
//! an entire Claude Code conversation, but one conversation can legitimately
//! govern more than one context — `ACTUAL_RULES_DIR` exists precisely so a
//! monorepo's subprojects each have their own `.actual/rules/`, and those are
//! plausibly synced from the same central ADR bank, so identical
//! `doc_slug::rule_id` pairs across two subprojects (or two entirely separate
//! repos sharing a synced corpus) are the expected case, not a coincidence.
//! Keying on `session_id` alone would let a pass in one context silently
//! suppress judging in the other. `rules_dir`'s *path* is hashed into the key
//! rather than its content: two repos with byte-identical rule text must
//! still get independent state, because a clearance is a fact about "this
//! artifact, in this governed context," never about the rule's wording.
//! The path is resolved first, all but the rules folder's own name (see
//! `context_dir`), so `.actual/rules` typed in a terminal, the absolute path a
//! hook passes and a path through a symlinked checkout name one context.
//! The turn counter and the commit the turn started from are the exception:
//! a prompt belongs to the conversation, not to a rules folder, so they are
//! kept once per session (`SessionTurn`) and read into every folder's state.
//! A `Stop` after the agent moves into a subproject with its own rules then
//! still diffs from where the turn started.
//! Direct-mode (e.g. `actual plan-check` with no `--claude-hook`) has no
//! `session_id` and so never engages this module at all — the caller passes
//! an empty, default session and skips loading/storing one, the same
//! fail-open posture as every other hook-only feature in this command.
//!
//! **Loop memory is per [`crate::rules::check::ArtifactKind`], overrides are
//! not.** `plan-check` and `impl-check` share one file so a human
//! `check-override` still settles a rule for both gates of the same effort.
//! Deny counts, round counters, and content-scoped clearances live in
//! per-kind [`LoopState`] maps inside that file: a plan-stage denial must
//! not spend the implementation-stage `--max-rounds` budget, and a plan
//! round must not rotate impl-check's judged window. `ACTUAL_IMPL_CHECK_MAX_ROUNDS`
//! as its own env var only makes sense under that split.
//!
//! **Keying within a session.** A rule id is only unique within its document
//! (`check::parse_verdicts`'s own doc notes the corpus repeats ids across
//! documents), so every key here is `"{doc_slug}::{rule_id}"`, never a bare
//! rule id.
//!
//! **`cleared` is scoped to the artifact text that earned it, `overrides` are
//! not — deliberately different.** A cleared rule guards against exactly one
//! thing: a non-deterministic judge asked the *same* question twice giving a
//! different answer. It is not a standing pass. So each loop's `cleared` map
//! keys a rule to a digest of the plan or diff that was judged passing for
//! it and of the rule as the judge saw it ([`clearance_digest`]), and
//! [`GovernanceSession::excludes`] only honors that entry for *that*
//! [`crate::rules::check::ArtifactKind`] while the digest still matches —
//! edit the plan, the working tree or the rule and every rule whose question
//! might have changed is judged fresh, never silently waved through on a
//! stale verdict. A plan clearance therefore cannot skip an impl-check of the same rule (the
//! digests differ, and the maps are separate). An override is the opposite
//! kind of fact: a human decided a specific rule does not block this
//! *effort*, not that one exact wording was fine, so it stays keyed to the
//! rule alone, is shared by both loops, and survives any number of plan or
//! diff edits until the human revokes it (there is no revoke command yet —
//! out of scope for this pass).
//!
//! **Two stores, two lifetimes.** The session files (each folder's
//! `overrides` plus per-kind `cleared`/`deny_counts`/`rounds`, and the
//! session's turn record) are mutable, per-conversation, and pruned
//! after [`SESSION_MAX_AGE`] — it is a cache of "what has this loop already
//! settled or been told to skip," not a record of anything happening. The
//! audit log (`plan-check-overrides.log`) is append-only and never pruned: it
//! is the durable answer to "recorded, not silent" for both an explicit
//! override and a round-limit pass, and must outlive the session cache entry
//! that triggered it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::rules::check::ArtifactKind;
use crate::rules::types::RuleLevel;

/// Bumped whenever [`GovernanceSession`]'s on-disk shape changes incompatibly.
/// A mismatched version is treated as a miss (start fresh), the same
/// tolerance `rules::scope::cache` gives `INDEX_FORMAT_VERSION`.
///
/// 2: `cleared` changed from a flat set of rule keys to a map of rule key ->
/// the plan digest that cleared it (see the module doc's "scoped to the
/// artifact text" note) — an incompatible shape change, not just a new field.
///
/// 3: loop memory (`rounds`, `cleared`, `deny_counts`) nested per
/// [`ArtifactKind`], with `overrides` remaining shared. v2 files are migrated
/// on load (top-level fields become the plan loop; the diff loop starts
/// empty; overrides are kept) rather than discarded — `plan-check` already
/// shipped format 2.
const FORMAT_VERSION: u32 = 3;
const V2_FORMAT_VERSION: u32 = 2;

/// Subdirectory of the config directory holding per-session state.
const SESSIONS_DIR_NAME: &str = "plan-check-sessions";

/// The lock file in [`SESSIONS_DIR_NAME`] that serializes every session
/// write (see [`with_lock`]). Not `.json`, so pruning never removes it.
const SESSIONS_LOCK_NAME: &str = "sessions.lock";

/// Filename of the append-only override/round-limit audit log, directly
/// under the config directory (not the sessions subdirectory: it must
/// outlive any single session's cache entry).
pub(super) const AUDIT_LOG_NAME: &str = "plan-check-overrides.log";

/// A session file older than this is pruned the next time any session is
/// stored. Bounds disk usage even when a killed session runs no end hook.
const SESSION_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// One artifact kind's revision-loop memory inside a [`GovernanceSession`].
///
/// `plan-check` and `impl-check` each own one of these so a plan-stage denial
/// cannot spend the implementation-stage budget, and a plan-stage round
/// cannot rotate impl-check's judged window. Overrides live on the parent
/// session, not here — they are a fact about the effort, not about one gate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoopState {
    /// How many times a real judge call has completed for this loop, of any
    /// verdict. Informational only — a round-limit decision is never made
    /// from this alone (see [`deny_counts`](Self::deny_counts)): three clean
    /// or mixed rounds must not spend down a budget meant for "how many
    /// times has this specific rule actually been denied." Fail-open
    /// outcomes (no runner, no applicable rules, a crashed judge call) never
    /// increment this — nothing was actually checked.
    pub rounds: u32,
    /// `"{doc_slug}::{rule_id}"` -> the digest of the artifact text that was
    /// last judged passing ([`crate::rules::check::Verdict::passes`]) for it (see
    /// [`content_digest`]). A later clearance for the same rule simply
    /// overwrites the entry — only the most recent judgment matters, so this
    /// holds one entry per rule ever cleared, not one per round.
    pub cleared: BTreeMap<String, String>,
    /// `"{doc_slug}::{rule_id}"` -> how many times that specific rule has
    /// been denied (judged [`crate::rules::check::Verdict::Conflicting`]) in
    /// this loop. This is what the round limit actually counts against, per
    /// rule rather than per session: a brand-new conflict always starts at
    /// zero and gets its own full budget, no matter how exhausted some other
    /// rule's count already is — see the module doc.
    pub deny_counts: BTreeMap<String, u32>,
    /// `"{doc_slug}::{rule_id}"` of every rule this loop's latest decision
    /// denied — what `/override all` targets. Unlike `deny_counts`, this is
    /// replaced every judged round (see [`begin_round`](Self::begin_round))
    /// and emptied when the gate finds nothing blocks without judging (no
    /// rule applies, or every applicable one is already cleared or
    /// overridden), so a rule fixed since, or no longer judged at all (it
    /// dropped out of selection or past the cap), stops counting. A round the
    /// round limit let through still records its rules: they were judged
    /// conflicting. A fail-open outcome (no runner, a failed judge call)
    /// leaves it alone: nothing was decided.
    pub blocking: BTreeSet<String>,
    /// Logical ADR ref -> its block episode in this loop, open from the round
    /// that first denied one of its rules until the last of them stops
    /// blocking. What the gate-resolution event reports once it ends; a build
    /// without telemetry never opens one.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub episodes: BTreeMap<String, BlockEpisode>,
    /// The conflicts a `--codex-ask` check stopped the last turn on, worded
    /// for the agent, waiting to be handed to it with the user's next
    /// message. Codex shows a stopped turn's reason to the user only, so
    /// without this the agent would answer "revise" with no idea what to
    /// revise. Taken when the next prompt arrives; dropped by the next judged
    /// round (see [`begin_round`](Self::begin_round)), by a round that finds
    /// nothing blocking, and once overrides leave nothing blocking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    /// Where in the changed files each blocking rule's conflict is, by
    /// `"{doc_slug}::{rule_id}"`: what the dialog and the deny text name.
    /// Only the judge round knows it, so it is kept beside
    /// [`blocking`](Self::blocking) and replaced or emptied with it. A key
    /// with no entry was not located (a plan, or a quote not in the diff).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub locations: BTreeMap<String, Location>,
    /// The latest judge's bounded, display-safe explanation per blocking rule.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub reasons: BTreeMap<String, String>,
    /// The latest round denied a diff its turn hadn't changed since it
    /// started, so the agent was told the conflicts weren't its own. Reset
    /// every judged round.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub denied_unchanged: bool,
}

/// Where a conflict is: a changed file and the new-side line the judge's
/// quote is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    /// Repository-relative path, cleaned for display (no control characters).
    pub file: String,
    pub line: u64,
    /// The file's part of the diff is unchanged since the turn started: an
    /// earlier turn left this conflict, and this turn didn't touch it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub earlier_turn: bool,
    /// The line appeared outside the agent's work between turns, and this
    /// turn didn't change its file (see [`TurnStart::outside`]). Never set
    /// with `earlier_turn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside: Option<OutsideEdit>,
    /// The digest of the file's part of the diff when the check found this,
    /// so the next round keeps this place while that part is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// The judge's quote that found it, as the deny prints it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

/// How one check round ended, as the session row and the end-of-turn line
/// name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    /// Nothing blocked, and nothing that blocked before was judged followed.
    Passed,
    /// A rule that was blocking is now judged followed.
    Fixed,
    /// A conflict blocked the plan or the turn.
    Blocked,
    /// Every conflict is in a file this turn didn't change.
    StillBlocked,
    /// The round limit let the turn end over a conflict.
    LetThrough,
    /// The check couldn't run, so nothing was checked or blocked.
    NotChecked,
}

/// How many of this session's check rounds ended each way that the session
/// row counts. Exceptions are not counted here: they are the session's
/// [`GovernanceSession::overrides`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckCounts {
    pub passed: u32,
    pub fixed: u32,
    pub let_through: u32,
    pub not_checked: u32,
}

impl CheckCounts {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The session's latest check round, for the line the plugin shows after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastCheck {
    /// One counter across both gates, so two rounds never share a number.
    pub seq: u64,
    /// The session's [`GovernanceSession::turn`] when the round ran.
    pub turn: u64,
    /// `plan` or `impl`.
    pub gate: String,
    pub outcome: CheckOutcome,
    /// The titles of the decisions the round blocked on, cleaned for display.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adrs: Vec<String>,
    /// Rules judged this round, and how many applied.
    #[serde(default)]
    pub rules_checked: usize,
    #[serde(default)]
    pub rules_total: usize,
}

/// How a block ended, as `actual.gate.resolution` names it. Ordered from most
/// resolved to least, so an ADR whose rules ended differently reports the
/// greatest and a mixed ending never reads as a fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    /// A later round judged it followed.
    Fixed,
    /// A human overrode it.
    Overridden,
    /// A later round decided without judging it followed: the selection or
    /// the judged window left it out, nothing applied, or the judge found it
    /// not applicable.
    NotRechecked,
    /// The round limit let the call through over it.
    RoundLimit,
    /// The session ended while it still blocked.
    StillOpen,
}

impl Resolution {
    // Only telemetry events carry these names.
    #[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::Fixed => "fixed",
            Resolution::Overridden => "overridden",
            Resolution::NotRechecked => "not_rechecked",
            Resolution::RoundLimit => "round_limit",
            Resolution::StillOpen => "still_open",
        }
    }
}

/// The conflicts a `--codex-ask` check stopped or paused a turn on (see
/// [`LoopState::pending`]), and the picker question the agent was told to
/// show the user, when there is one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "PendingOnDisk")]
pub struct Pending {
    /// The conflict lines, worded for the agent.
    pub text: String,
    /// The `request_user_input` question outstanding for these conflicts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<PickerAsk>,
}

impl Pending {
    /// Conflicts with no picker question.
    pub fn new(text: String) -> Self {
        Self { text, ask: None }
    }
}

/// [`Pending`] as read: a file written before picker questions existed holds
/// the conflict text alone.
#[derive(Deserialize)]
#[serde(untagged)]
enum PendingOnDisk {
    Text(String),
    Full {
        text: String,
        #[serde(default)]
        ask: Option<PickerAsk>,
    },
}

impl From<PendingOnDisk> for Pending {
    fn from(on_disk: PendingOnDisk) -> Self {
        match on_disk {
            PendingOnDisk::Text(text) => Self::new(text),
            PendingOnDisk::Full { text, ask } => Self { text, ask },
        }
    }
}

/// One logical ADR's open block in one loop (see [`LoopState::episodes`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlockEpisode {
    /// The `adr_id` of each of the ADR's files.
    pub adr_ids: Vec<String>,
    /// The `actual.action.id` of the round that opened it.
    pub action_id: String,
    /// The loop's [`LoopState::rounds`] when it opened.
    pub opened_round: u32,
    /// Denials its rules took while it was open.
    pub denials: u32,
    /// Every rule key that has blocked in it: `None` while it still blocks,
    /// else how its block ended.
    pub rules: BTreeMap<String, Option<Resolution>>,
}

/// A block episode that has ended, as the gate-resolution event reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedEpisode {
    pub adr_ref: String,
    pub adr_ids: Vec<String>,
    /// The `actual.action.id` of the round that opened it.
    pub action_id: String,
    /// The least resolved of its rules' endings.
    pub resolution: Resolution,
    /// Judged rounds from the one that opened it to the outcome, inclusive.
    pub rounds: u32,
    pub denials: u32,
}

/// A picker question the agent was told to show with `request_user_input`.
/// Its answer is accepted only under these ids and labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickerAsk {
    /// Part of every question id, `actual_choice_<nonce>` and
    /// `actual_reason_<nonce>`, so an answer to some other question, or to an
    /// earlier denial, is never read as this one's.
    pub nonce: String,
    pub stage: PickerStage,
    /// [`content_digest`] of the plan or diff the conflicts were found in.
    /// An unanswered question over unchanged work ends the turn with the
    /// text choices instead of judging the same work again.
    pub digest: String,
    /// The override option's exact label, such as `Keep my changes: record
    /// an exception for this session`.
    pub override_label: String,
}

/// Which picker question is outstanding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickerStage {
    /// Revise, or override.
    Choice,
    /// Why override, after the user chose to.
    Reason,
}

impl LoopState {
    /// Start a completed judge round: count it and forget the previous
    /// round's blocking rules. Call before this round's
    /// [`record_denial`](Self::record_denial)s, and never for a fail-open
    /// outcome, where nothing was judged.
    pub fn begin_round(&mut self) {
        self.rounds += 1;
        self.denied_unchanged = false;
        self.blocking.clear();
        self.locations.clear();
        self.reasons.clear();
        self.pending = None;
    }

    /// Record one more denial of `key` in this loop and return its new total.
    /// Called exactly once per conflicting rule per round.
    pub fn record_denial(&mut self, key: &str) -> u32 {
        self.blocking.insert(key.to_string());
        let count = self.deny_counts.entry(key.to_string()).or_insert(0);
        *count += 1;
        *count
    }

    /// True when `key` has already been denied more times than `max_rounds`
    /// allows — this specific rule's round budget is spent in this loop,
    /// regardless of how many rounds the loop has run in total or how any
    /// other rule's count stands.
    pub fn deny_limit_exceeded(&self, key: &str, max_rounds: u32) -> bool {
        self.deny_counts.get(key).is_some_and(|&n| n > max_rounds)
    }

    /// True when this loop's latest judged round denied `key` (see
    /// [`blocking`](Self::blocking)).
    pub fn is_blocking(&self, key: &str) -> bool {
        self.blocking.contains(key)
    }

    /// Record that judged round `round`, which `action_id` names, denied
    /// `key`, a rule of the logical ADR `adr_ref` held in the files `adr_ids`:
    /// it joins that ADR's open episode, adding any of those ids it lacks, or
    /// opens one at this round. True when it opened one.
    // Only the gate-resolution event's rounds open one.
    #[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
    pub fn open_block(
        &mut self,
        round: u32,
        adr_ref: &str,
        adr_ids: &[String],
        key: &str,
        action_id: &str,
    ) -> bool {
        let opened = !self.episodes.contains_key(adr_ref);
        let episode = self
            .episodes
            .entry(adr_ref.to_string())
            .or_insert_with(|| BlockEpisode {
                action_id: action_id.to_string(),
                opened_round: round,
                ..BlockEpisode::default()
            });
        for id in adr_ids {
            if !episode.adr_ids.contains(id) {
                episode.adr_ids.push(id.clone());
            }
        }
        episode.denials += 1;
        episode.rules.insert(key.to_string(), None);
        opened
    }

    /// End each rule that still blocks in an episode with the resolution
    /// `outcome` gives its key; `None` leaves it blocking.
    pub fn end_blocks(&mut self, outcome: impl Fn(&str) -> Option<Resolution>) {
        for episode in self.episodes.values_mut() {
            for (key, ended) in &mut episode.rules {
                if ended.is_none() {
                    *ended = outcome(key);
                }
            }
        }
    }

    /// Remove and return every episode none of whose rules still blocks,
    /// counting its rounds up to this loop's latest.
    pub fn take_ended(&mut self) -> Vec<EndedEpisode> {
        self.take_ended_at(self.rounds)
    }

    /// [`take_ended`](Self::take_ended), counting rounds up to `rounds`.
    pub fn take_ended_at(&mut self, rounds: u32) -> Vec<EndedEpisode> {
        let (ended, open): (BTreeMap<_, _>, BTreeMap<_, _>) = std::mem::take(&mut self.episodes)
            .into_iter()
            .partition(|(_, episode)| episode.rules.values().all(Option::is_some));
        self.episodes = open;
        ended
            .into_iter()
            .filter_map(|(adr_ref, episode)| {
                Some(EndedEpisode {
                    resolution: episode.rules.values().flatten().copied().max()?,
                    adr_ref,
                    adr_ids: episode.adr_ids,
                    action_id: episode.action_id,
                    rounds: rounds.saturating_sub(episode.opened_round) + 1,
                    denials: episode.denials,
                })
            })
            .collect()
    }
}

/// One conversation's governance memory for a single `(session_id, rules_dir)`:
/// shared human overrides, plus independent loop state for each artifact kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GovernanceSession {
    format_version: u32,
    /// Every explicit, human-issued override recorded against this session.
    /// Shared by both loops: a human decided this rule does not block this
    /// *effort*.
    pub overrides: Vec<Override>,
    /// `plan-check --claude-hook`'s deny counts, rounds, and clearances.
    pub plan: LoopState,
    /// `impl-check --claude-hook`'s deny counts, rounds, and clearances.
    pub diff: LoopState,
    /// The commit the current turn started from, which `impl-check
    /// --claude-hook` overwrites on a `UserPromptSubmit` event, at the start
    /// of every turn. Per session, not per rules folder: kept in the
    /// session's [`SessionTurn`] record, so a `Stop` that passes another
    /// rules folder than the prompt did still finds where the turn started.
    #[serde(skip)]
    pub turn_start: Option<TurnStart>,
    /// The working tree as the latest end-of-turn check found it, kept with
    /// [`Self::turn_start`]: the next turn start tells from it which files
    /// changed outside the agent in between.
    #[serde(skip)]
    pub turn_end: Option<TurnEnd>,
    /// How many turns have started in this session, counted on the same
    /// `UserPromptSubmit` event that records [`Self::turn_start`], and kept
    /// with it. The ADR question is asked at most once per value in each
    /// rules folder.
    #[serde(skip)]
    pub turn: u64,
    /// The latest turn's ADR question and, once given, the agent's answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adr_ask: Option<super::adr_report::AdrAsk>,
    /// The plan `plan-check` last judged, kept so an answer can anchor a
    /// claim to one of its lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_plan: Option<super::adr_report::TurnPlan>,
    /// How this session's check rounds ended (see [`record_check`]).
    #[serde(skip_serializing_if = "CheckCounts::is_empty")]
    pub checks: CheckCounts,
    /// The latest check round (see [`record_check`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_check: Option<LastCheck>,
    /// Which paths `impl-check`'s hook last named in full as left out of
    /// its check, as a key over each path and its reason. A later round
    /// that leaves out the same set gives only a count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_out_named: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The part of a session that belongs to the conversation, not to a rules
/// folder: a prompt starts a turn whichever folder's rules the hooks pass.
/// Stored once per session id (see [`turn_path`]), and read into and written
/// from every [`GovernanceSession`] of that session by [`load`] and [`update`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct SessionTurn {
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_start: Option<TurnStart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_end: Option<TurnEnd>,
    #[serde(skip_serializing_if = "is_zero")]
    turn: u64,
}

impl SessionTurn {
    fn of(session: &GovernanceSession) -> Self {
        Self {
            turn_start: session.turn_start.clone(),
            turn_end: session.turn_end.clone(),
            turn: session.turn,
        }
    }
}

/// When an added line appeared outside the agent's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutsideEdit {
    /// After the last turn's end-of-turn check.
    SinceLastTurn,
    /// Before that, in a file no turn has changed since.
    Earlier,
}

/// The diff the latest end-of-turn check judged, for the next turn start to
/// tell from it which added lines appeared outside the agent's work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEnd {
    /// The canonical top level of the checkout, as in [`TurnStart::root`].
    pub root: PathBuf,
    /// The commit (or tree) that diff was taken against: the turn's start.
    pub base: String,
    /// `HEAD` when it was taken. Only compared, never passed to git: when
    /// `HEAD` moves before the next turn, lines the agent committed earlier
    /// can read as added again, so that turn marks no new lines.
    pub head: String,
    /// The session's turn number when it was taken: only the turn that just
    /// ended tells the next one what changed in between.
    pub turn: u64,
    /// Each changed file's digest of its part of that diff. A file the diff
    /// left out (too large, not UTF-8) has an empty digest: unknown.
    pub file_digests: BTreeMap<String, String>,
    /// Each changed file's added lines, by [`line_key`]. A file with more
    /// than [`MAX_LINE_KEYS`] has none, and an empty digest.
    pub lines: BTreeMap<String, BTreeSet<String>>,
}

/// The most added lines the turn records keep keys for in one file. A file
/// past it, such as generated code, is never marked as changed outside the
/// agent, which keeps the session file small.
pub const MAX_LINE_KEYS: usize = 500;

/// An added line's text, trimmed, as a short digest: what the turn records
/// keep of a line instead of the line.
pub fn line_key(text: &str) -> String {
    content_digest(text.trim())[..16].to_string()
}

/// Where and from which commit a Claude Code turn started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStart {
    /// The canonical top level of the checkout `head` was read in. A turn recorded in one
    /// checkout never sets the diff base for another checkout in this
    /// session.
    pub root: PathBuf,
    /// `HEAD`'s full commit id when the turn started, or the empty tree's id
    /// when the repository had no commit yet.
    pub head: String,
    /// The digest of the working-tree diff against `head` when the turn
    /// started. A check whose diff still matches it is looking at nothing this
    /// turn changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_digest: Option<String>,
    /// Each changed file's [`content_digest`] of its part of that diff, by
    /// path. A conflict in a file whose part is the same at the end of the
    /// turn came from an earlier turn.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub file_digests: BTreeMap<String, String>,
    /// The added lines, by file and [`line_key`], that appeared outside the
    /// agent's work: since the last turn's end-of-turn check, or before that
    /// in a file no turn has changed since. A conflict on one, in a file
    /// this turn doesn't change, is the user's, not an earlier turn's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outside: BTreeMap<String, BTreeMap<String, OutsideEdit>>,
    /// When the turn started, in seconds since the Unix epoch. A commit made
    /// before then, with an older committer date, isn't the turn's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
}

/// One explicit override: a human, outside the agent's control, telling this
/// specific rule to stop blocking this specific session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Override {
    /// `"{doc_slug}::{rule_id}"`.
    pub key: String,
    /// Optional: an override is a decision, and a stated reason is
    /// encouraged but not required. Stored as a string either way, `""` for
    /// none (see [`reason_on_disk`]).
    #[serde(default, with = "reason_on_disk")]
    pub reason: Option<String>,
    pub at: DateTime<Utc>,
    /// The round this override was recorded during, for the audit trail.
    pub round: u32,
    /// How the override was issued. Defaults to [`OverrideSource::Terminal`]
    /// for entries written before provenance was recorded.
    #[serde(default)]
    pub source: OverrideSource,
    /// Which gate(s) were blocking the rule when it was overridden. `None`
    /// when neither was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<OverrideGate>,
    /// Why the human overrode, as a code. Telemetry sends it, and for `other`
    /// the typed text too. `None` when no reason was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<OverrideReasonCode>,
    /// The session's [`GovernanceSession::turn`] when it was recorded. An
    /// override from a terminal is announced once, at the session's next
    /// check; one made in the session was seen where it was made.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turn: u64,
    /// The user has been told about it: where it was made, for one made in
    /// the session, or by the reminder at the session's next check, for
    /// one made from a terminal. An override written before this field
    /// existed was shown on every round, so it reads as told.
    #[serde(default = "told", skip_serializing_if = "Clone::clone")]
    pub announced: bool,
}

fn told() -> bool {
    true
}

/// Why a human overrode a rule. The first four say the block was wrong,
/// `accepted` says it was right and they went ahead anyway, and `other` is a
/// typed reason that names no code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverrideReasonCode {
    /// The check misread the change.
    Misread,
    /// The ADR doesn't apply here.
    NotHere,
    /// The ADR is wrong.
    AdrWrong,
    /// The ADR is out of date.
    AdrOutdated,
    /// The block is right, going ahead anyway.
    Accepted,
    /// A typed reason that names no code.
    Other,
}

impl From<crate::cli::args::OverrideReasonCodeArg> for OverrideReasonCode {
    fn from(arg: crate::cli::args::OverrideReasonCodeArg) -> Self {
        use crate::cli::args::OverrideReasonCodeArg as Arg;
        match arg {
            Arg::Misread => OverrideReasonCode::Misread,
            Arg::NotHere => OverrideReasonCode::NotHere,
            Arg::AdrWrong => OverrideReasonCode::AdrWrong,
            Arg::AdrOutdated => OverrideReasonCode::AdrOutdated,
            Arg::Accepted => OverrideReasonCode::Accepted,
        }
    }
}

impl OverrideReasonCode {
    pub fn as_str(self) -> &'static str {
        match self {
            OverrideReasonCode::Misread => "misread",
            OverrideReasonCode::NotHere => "not-here",
            OverrideReasonCode::AdrWrong => "adr-wrong",
            OverrideReasonCode::AdrOutdated => "adr-outdated",
            OverrideReasonCode::Accepted => "accepted",
            OverrideReasonCode::Other => "other",
        }
    }

    /// The code `word` names, ignoring case and trailing punctuation, or
    /// `None`. `other` is never a word a human types to pick a code.
    pub fn from_word(word: &str) -> Option<Self> {
        let word = word.trim_end_matches(|c: char| c.is_ascii_punctuation() && c != '-');
        [
            OverrideReasonCode::Misread,
            OverrideReasonCode::NotHere,
            OverrideReasonCode::AdrWrong,
            OverrideReasonCode::AdrOutdated,
            OverrideReasonCode::Accepted,
        ]
        .into_iter()
        .find(|code| code.as_str().eq_ignore_ascii_case(word))
    }

    /// Split a typed reason into its code and its text:
    /// a leading code word is the code and the rest is the text, any other
    /// text is `other` and kept whole, and no text is no code.
    pub fn split_reason(reason: Option<&str>) -> (Option<Self>, Option<String>) {
        let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) else {
            return (None, None);
        };
        let (first, rest) = reason
            .split_once(char::is_whitespace)
            .map_or((reason, ""), |(first, rest)| (first, rest.trim()));
        match Self::from_word(first) {
            Some(code) => (Some(code), Some(rest.to_string()).filter(|r| !r.is_empty())),
            None => (Some(OverrideReasonCode::Other), Some(reason.to_string())),
        }
    }
}

/// [`Override::reason`] as stored: always a string, `""` for no reason.
///
/// 0.12.0 and earlier read `reason` as a required string, and a session file
/// that fails to parse loads as an empty session the next store overwrites.
/// Writing `null` would make an older binary on the same session drop its
/// overrides, deny counts and clearances, so `None` goes out as `""`. Reading
/// takes `""`, whitespace, `null` or a missing field as `None`.
mod reason_on_disk {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(reason: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(reason.as_deref().unwrap_or(""))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        Ok(Option::<String>::deserialize(d)?.filter(|r| !r.trim().is_empty()))
    }
}

/// Which gate(s) were blocking a rule when it was overridden (see
/// [`denying_gate`]). Stored as `"plan"`, `"impl"` or `"both"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverrideGate {
    Plan,
    Impl,
    Both,
}

impl OverrideGate {
    // Only telemetry events carry these names.
    #[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
    pub fn as_str(self) -> &'static str {
        match self {
            OverrideGate::Plan => "plan",
            OverrideGate::Impl => "impl",
            OverrideGate::Both => "both",
        }
    }
}

/// How an explicit override reached the CLI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideSource {
    /// A human ran `actual check-override` from an ordinary terminal.
    #[default]
    Terminal,
    /// A human typed the plugin's override command as a prompt in the
    /// session, and the plugin's mod recorded it from that prompt, which
    /// Claude Code stamps as typed at the prompt box.
    SessionPrompt,
    /// A human chose an override in the dialog the plugin's mod raises when
    /// a gate denies.
    SessionDialog,
}

impl OverrideSource {
    // Only telemetry events carry these names.
    #[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
    pub fn as_str(self) -> &'static str {
        match self {
            OverrideSource::Terminal => "terminal",
            OverrideSource::SessionPrompt => "session_prompt",
            OverrideSource::SessionDialog => "session_dialog",
        }
    }
}

impl GovernanceSession {
    /// The loop memory for `kind`. `plan-check` always passes
    /// [`ArtifactKind::Plan`]; `impl-check` always passes
    /// [`ArtifactKind::Diff`].
    pub fn loop_state(&self, kind: ArtifactKind) -> &LoopState {
        match kind {
            ArtifactKind::Plan => &self.plan,
            ArtifactKind::Diff => &self.diff,
        }
    }

    /// The mutable counterpart of [`loop_state`](Self::loop_state), for the
    /// shared hook path, which is generic over the artifact kind.
    pub fn loop_state_mut(&mut self, kind: ArtifactKind) -> &mut LoopState {
        match kind {
            ArtifactKind::Plan => &mut self.plan,
            ArtifactKind::Diff => &mut self.diff,
        }
    }

    /// True when `key` must never be sent to the judge again for an artifact
    /// of `kind` and a rule whose [`clearance_digest`] is `clearance`: either
    /// explicitly overridden (session-scoped, regardless of kind or wording),
    /// or judged passing against this *exact* artifact text and rule already
    /// in *this* loop (content-scoped — see the module doc). A rule cleared
    /// against a plan that has since been edited, a rule since reworded, or
    /// one cleared in the other loop, is not excluded: `clearance` / `kind`
    /// will not match, so it is judged fresh.
    pub fn excludes(&self, kind: ArtifactKind, key: &str, clearance: &str) -> bool {
        self.is_overridden(key)
            || self
                .loop_state(kind)
                .cleared
                .get(key)
                .is_some_and(|d| d == clearance)
    }

    /// True when `key` was explicitly overridden (as opposed to merely
    /// cleared by the judge) — used to decide whether a round owes the human
    /// a reminder notice.
    pub fn is_overridden(&self, key: &str) -> bool {
        self.overrides.iter().any(|o| o.key == key)
    }

    /// Record one more denial of `key` in `kind`'s loop and return its new
    /// total. Called exactly once per conflicting rule per round.
    pub fn record_denial(&mut self, kind: ArtifactKind, key: &str) -> u32 {
        match kind {
            ArtifactKind::Plan => self.plan.record_denial(key),
            ArtifactKind::Diff => self.diff.record_denial(key),
        }
    }

    /// True when `key` has already been denied more times than `max_rounds`
    /// allows in `kind`'s loop — this specific rule's round budget is spent
    /// for that gate, regardless of how the other gate's count stands.
    pub fn deny_limit_exceeded(&self, kind: ArtifactKind, key: &str, max_rounds: u32) -> bool {
        self.loop_state(kind).deny_limit_exceeded(key, max_rounds)
    }

    /// [`LoopState::end_blocks`] then [`LoopState::take_ended`] in both loops,
    /// plan first, each ended episode with the kind of the loop it was in.
    pub fn end_blocks(
        &mut self,
        outcome: impl Fn(&str) -> Option<Resolution>,
    ) -> Vec<(ArtifactKind, EndedEpisode)> {
        [ArtifactKind::Plan, ArtifactKind::Diff]
            .into_iter()
            .flat_map(|kind| {
                let state = self.loop_state_mut(kind);
                state.end_blocks(&outcome);
                state
                    .take_ended()
                    .into_iter()
                    .map(move |ended| (kind, ended))
            })
            .collect()
    }

    /// Informational round for audit entries not tied to a single loop
    /// (`check-override`). Uses the higher of the two loops' round counts.
    fn effort_rounds(&self) -> u32 {
        self.plan.rounds.max(self.diff.rounds)
    }
}

/// The settled-rule key: a rule id is only unique within its document.
pub fn key(doc_slug: &str, rule_id: &str) -> String {
    format!("{doc_slug}::{rule_id}")
}

/// A content digest of `text` (a plan's or a diff's), for scoping a
/// [`GovernanceSession`]'s `cleared` entries to the exact wording that earned
/// them. Same construction as `rules::scope::cache`'s content-hashed keys
/// (SHA-256, hex-encoded) — deliberately the raw text's hash, not a
/// normalized or excerpted one: isolating which rule's *relevant* text
/// changed would need per-rule span tracking this module does not have, so
/// any edit at all is treated as "re-judge everything previously cleared in
/// scope," which is the safe direction to err in.
pub fn content_digest(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// What a clearance is scoped to: the digest of the artifact the rule passed
/// against, the rule's level and statement, and the changed files it governs,
/// everything the judge was asked besides the rule's key. A reworded or
/// rescoped rule is a different question.
pub fn clearance_digest(
    artifact_digest: &str,
    level: RuleLevel,
    statement: &str,
    files: &[String],
) -> String {
    content_digest(&format!(
        "{artifact_digest}\n{}\n{statement}\n{}",
        level.as_str(),
        files.join("\n")
    ))
}

pub(super) fn sessions_dir() -> Option<PathBuf> {
    crate::config::paths::config_dir()
        .ok()
        .map(|dir| dir.join(SESSIONS_DIR_NAME))
}

/// Hold an exclusive lock on the sessions directory while `f` runs, so one
/// process's load-change-store cannot interleave with another's. Several
/// processes write one session file: `/override` and `impl-check`'s turn-start
/// record both run on `UserPromptSubmit`, and check rounds of parallel tool
/// calls or subagents overlap each other and either of those. Without this,
/// the last writer's stale copy silently drops the other's change — an
/// override the user was told was recorded, for one.
///
/// One lock for the whole directory rather than one per session: every
/// critical section is a single small read and write (never a judge call),
/// and [`store`]'s pruning touches other sessions' files too. Best-effort
/// like the rest of this module: when the lock cannot be taken, `f` runs
/// unlocked.
fn with_lock<T>(f: impl FnOnce() -> T) -> T {
    let _guard = sessions_dir().and_then(|dir| {
        std::fs::create_dir_all(&dir).ok()?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(dir.join(SESSIONS_LOCK_NAME)).ok()?;
        file.lock().ok()?;
        Some(file)
    });
    f()
}

/// Load the session for `(session_id, rules_dir)`, apply `change`, and store
/// the result, all under [`with_lock`], so a concurrent writer's change is
/// never overwritten by a copy read before it. Returns the session as stored.
/// Skips the write when `change` changed nothing.
pub fn update(
    session_id: &str,
    rules_dir: &std::path::Path,
    change: impl FnOnce(&mut GovernanceSession),
) -> GovernanceSession {
    with_lock(|| {
        let before = load(session_id, rules_dir);
        let mut session = before.clone();
        change(&mut session);
        if session != before {
            store_unlocked(session_id, rules_dir, &session);
        }
        let turn = SessionTurn::of(&session);
        if turn != SessionTurn::of(&before) {
            store_turn(session_id, &turn);
        }
        session
    })
}

/// Store a finished check round: replace only `kind`'s loop state on a fresh
/// copy of the session, under [`with_lock`]. A check hook holds its session
/// across a judge call that can take seconds; storing that whole copy would
/// drop any override, turn start or other gate's round written meanwhile.
/// Two concurrent rounds of the *same* gate still race on that gate's loop
/// state, and the later one wins — merging their counts is not worth it.
/// The block episodes are the exception: they are kept as stored, because
/// each is ended and opened under the lock on a fresh copy, and a held copy
/// would bring back one another round ended or drop one it opened.
pub fn store_loop(
    session_id: &str,
    rules_dir: &std::path::Path,
    kind: ArtifactKind,
    state: &LoopState,
) {
    update(session_id, rules_dir, |session| {
        let stored = session.loop_state_mut(kind);
        let episodes = std::mem::take(&mut stored.episodes);
        *stored = state.clone();
        stored.episodes = episodes;
    });
}

/// The on-disk key for `(session_id, rules_dir)`: `rules_dir`'s *path* is
/// hashed in alongside `session_id`, not its content — see the module doc's
/// "identity" note for why two repos with identical rule text must still
/// resolve to independent state. A NUL separator between the two inputs
/// avoids a session/path split ambiguity (`"ab"` + `"/c"` must not collide
/// with `"a"` + `"b/c"`).
///
/// The path is [`context_dir`]'s, so a relative spelling, an absolute one and
/// one through a symlinked checkout name the same state.
fn session_path(session_id: &str, rules_dir: &std::path::Path) -> Option<PathBuf> {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(context_dir(rules_dir).as_os_str().as_encoded_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    sessions_dir().map(|dir| dir.join(format!("{hex}.json")))
}

/// `rules_dir` as one governed context: the folder holding it resolved (a
/// relative path from the current directory, symlinks, `.` and `..`), joined
/// with the rules folder's own name as given. The name stays unresolved so two
/// subprojects whose rules folders are symlinks to one shared bank keep their
/// own overrides, as two copies of the same rules would.
pub(super) fn context_dir(rules_dir: &std::path::Path) -> PathBuf {
    match (rules_dir.parent(), rules_dir.file_name()) {
        (Some(parent), Some(name)) => {
            let parent = if parent.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                parent
            };
            super::rules_brief::resolve(&absolute(parent)).join(name)
        }
        _ => super::rules_brief::resolve(&absolute(rules_dir)),
    }
}

/// `path` from the current directory when relative, so resolving it finds an
/// existing ancestor even when none of `path` exists yet.
fn absolute(path: &std::path::Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Load the session for `(session_id, rules_dir)`, or a fresh empty one when
/// absent, unreadable, unparseable, or written by an incompatible format
/// version. Format 2 (flat `rounds`/`cleared`/`deny_counts`) is migrated
/// into the plan loop rather than discarded — see [`FORMAT_VERSION`]. Every
/// other failure mode degrades to "start fresh" — the same tolerance
/// `rules::scope::cache::load` gives a stale or corrupt entry.
///
/// The turn and its start come from the session's [`SessionTurn`] record.
pub fn load(session_id: &str, rules_dir: &std::path::Path) -> GovernanceSession {
    let mut session = load_folder(session_id, rules_dir);
    let turn = turn_path(session_id)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<SessionTurn>(&text).ok())
        .unwrap_or_default();
    session.turn_start = turn.turn_start;
    session.turn_end = turn.turn_end;
    session.turn = turn.turn;
    session
}

/// Write the session's [`SessionTurn`] record, best-effort like the rest.
/// Callers hold [`with_lock`].
fn store_turn(session_id: &str, turn: &SessionTurn) {
    let Some(path) = turn_path(session_id) else {
        return;
    };
    let Ok(json) = serde_json::to_string(turn) else {
        return;
    };
    if path
        .parent()
        .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
    {
        let _ = crate::config::paths::write_secure(&path, json.as_bytes());
    }
}

/// A file for `session_id` alone, beside the per-folder ones, with
/// extension `ext`. Named by a digest of the session id with nothing else
/// hashed in; a per-folder key always hashes a NUL and a path too, so the
/// names never meet.
pub(super) fn session_file(session_id: &str, ext: &str) -> Option<PathBuf> {
    let digest = Sha256::digest(session_id.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    sessions_dir().map(|dir| dir.join(format!("{hex}.{ext}")))
}

/// Where the session's [`SessionTurn`] lives. Ends in `.json`, so the
/// 7-day prune removes it with the rest.
fn turn_path(session_id: &str) -> Option<PathBuf> {
    session_file(session_id, "turn.json")
}

fn load_folder(session_id: &str, rules_dir: &std::path::Path) -> GovernanceSession {
    let Some(path) = session_path(session_id, rules_dir) else {
        return GovernanceSession::default();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return GovernanceSession::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return GovernanceSession::default();
    };
    let Some(version) = value.get("format_version").and_then(|v| v.as_u64()) else {
        return GovernanceSession::default();
    };
    match version {
        v if v == u64::from(FORMAT_VERSION) => serde_json::from_value(value).unwrap_or_default(),
        v if v == u64::from(V2_FORMAT_VERSION) => serde_json::from_value::<V2Session>(value)
            .map(migrate_v2)
            .unwrap_or_default(),
        _ => GovernanceSession::default(),
    }
}

/// Format 2's on-disk shape: loop memory was a single flat set of fields,
/// shared accidentally by both gates. Migrated into the plan loop; the diff
/// loop starts empty so in-flight plan-check sessions keep their budget and
/// impl-check starts with a fresh one.
#[derive(Deserialize)]
struct V2Session {
    #[serde(default)]
    rounds: u32,
    #[serde(default)]
    cleared: BTreeMap<String, String>,
    #[serde(default)]
    deny_counts: BTreeMap<String, u32>,
    #[serde(default)]
    overrides: Vec<Override>,
}

fn migrate_v2(v2: V2Session) -> GovernanceSession {
    GovernanceSession {
        format_version: FORMAT_VERSION,
        overrides: v2.overrides,
        plan: LoopState {
            rounds: v2.rounds,
            cleared: v2.cleared,
            deny_counts: v2.deny_counts,
            ..LoopState::default()
        },
        diff: LoopState::default(),
        ..GovernanceSession::default()
    }
}

/// Persist `session` for `(session_id, rules_dir)`, replacing whatever is on
/// disk. Best-effort: a write failure costs this session's memory, not the
/// hook call. Production writers use [`update`] or [`store_loop`] instead, so
/// they never overwrite a concurrent change; this is for tests seeding state.
///
/// Also opportunistically prunes session files older than [`SESSION_MAX_AGE`]
/// — bounded by one directory listing, so the cost stays proportional to how
/// many sessions are actually on disk rather than growing unbounded.
#[cfg(test)]
pub fn store(session_id: &str, rules_dir: &std::path::Path, session: &GovernanceSession) {
    with_lock(|| {
        store_unlocked(session_id, rules_dir, session);
        store_turn(session_id, &SessionTurn::of(session));
    });
}

fn store_unlocked(session_id: &str, rules_dir: &std::path::Path, session: &GovernanceSession) {
    let Some(path) = session_path(session_id, rules_dir) else {
        return;
    };
    let mut to_write = session.clone();
    to_write.format_version = FORMAT_VERSION;
    let Ok(json) = serde_json::to_string(&to_write) else {
        return;
    };
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let _ = crate::config::paths::write_secure(&path, json.as_bytes());
    prune_stale(parent);
}

/// Remove every session file under `dir` whose modification time is older
/// than [`SESSION_MAX_AGE`]. Best-effort: an unreadable directory or entry is
/// skipped, never an error.
fn prune_stale(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        // A session's state, the diff a partly-judged round saved for the
        // command that checks the rest, and what a write that died halfway
        // left beside either.
        if path
            .extension()
            .is_none_or(|ext| ext != "json" && ext != "diff" && ext != "tmp")
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now.duration_since(modified).unwrap_or_default() > SESSION_MAX_AGE {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// What triggered a durable audit-log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    /// A human ran `actual check-override`.
    Override,
    /// The round limit was hit with a rule still conflicting, and the gate
    /// stopped blocking rather than denying indefinitely.
    RoundLimit,
    /// A round judged only a prefix of the rules that applied (more
    /// candidates than `plan_check`'s own rule-judging cap allows) and found
    /// nothing blocking in that prefix, so the tool call went through with
    /// the rest never evaluated. Unlike [`Override`] and
    /// [`RoundLimit`], this is not a human or a policy acting — it is a
    /// disclosed gap in coverage, recorded so it is inspectable later even
    /// though the hook's own response, which the agent (not a human) is the
    /// one actually reading, is the only place it would otherwise appear.
    PartialCoverage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AuditEntry {
    pub(crate) at: DateTime<Utc>,
    session_id: String,
    /// The rules directory this event applies to — part of the session's
    /// identity (see the module doc), and included here so a human reading
    /// the log can tell two same-named rules in different repos apart.
    pub(crate) rules_dir: String,
    /// `"{doc_slug}::{rule_id}"` for [`AuditKind::Override`] and
    /// [`AuditKind::RoundLimit`]. Empty for [`AuditKind::PartialCoverage`],
    /// which is not about any one rule — see `judged`/`total` instead.
    pub(crate) key: String,
    /// `None` for an [`AuditKind::Override`] issued without a reason.
    pub(crate) reason: Option<String>,
    round: u32,
    pub(crate) kind: AuditKind,
    /// Provenance of an [`AuditKind::Override`]; absent for other kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<OverrideSource>,
    /// Gate(s) that were blocking the rule when it was overridden; see [`Override::gate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gate: Option<OverrideGate>,
    /// The reason code of an [`AuditKind::Override`]; see [`Override::reason_code`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason_code: Option<OverrideReasonCode>,
    /// How many candidate rules were actually judged this round. Present
    /// only for [`AuditKind::PartialCoverage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    judged: Option<usize>,
    /// How many candidate rules applied in total, including the unjudged
    /// tail. Present only for [`AuditKind::PartialCoverage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total: Option<usize>,
}

/// `pub(crate)` rather than private so integration-style tests in
/// `plan_check.rs` can assert an audit entry actually landed, without this
/// module exposing the log's location as part of its public API.
pub(crate) fn audit_log_path() -> Option<PathBuf> {
    crate::config::paths::config_dir()
        .ok()
        .map(|dir| dir.join(AUDIT_LOG_NAME))
}

/// Every readable audit-log entry at or after `since`, oldest first, for
/// `actual stats`. Lines that don't parse are skipped.
pub(crate) fn read_audit(since: Option<DateTime<Utc>>) -> Vec<AuditEntry> {
    audit_log_path()
        .and_then(|path| std::fs::read(path).ok())
        .unwrap_or_default()
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<AuditEntry>(line).ok())
        .filter(|entry| since.is_none_or(|since| entry.at >= since))
        .collect()
}

/// Append one line to the durable, never-pruned audit log. Best-effort: this
/// is a trace for a human to read, not something the hook can act on if it
/// fails, so a write failure is silent rather than fatal.
fn append_audit(entry: &AuditEntry) {
    let Some(path) = audit_log_path() else { return };
    let Ok(mut line) = serde_json::to_string(entry) else {
        return;
    };
    line.push('\n');
    let _ = crate::config::paths::append_secure(&path, line.as_bytes());
}

/// Record an explicit, human-issued override from a terminal. See
/// [`record_override_ending`]. Test convenience; production callers pass a source.
#[cfg(test)]
pub fn record_override(
    session_id: &str,
    rules_dir: &std::path::Path,
    keys: &[String],
    reason: &str,
) {
    let reason = Some(reason).filter(|r| !r.trim().is_empty());
    let _ = record_override_ending(
        session_id,
        rules_dir,
        keys,
        reason,
        reason.map(|_| OverrideReasonCode::Other),
        OverrideSource::Terminal,
    );
}

/// Which gate(s) `key` is currently blocking in `session` (see
/// [`LoopState::is_blocking`]): `"plan"`, `"impl"`, `"both"`.
pub fn denying_gate(session: &GovernanceSession, key: &str) -> Option<OverrideGate> {
    let plan = session.plan.is_blocking(key);
    let diff = session.diff.is_blocking(key);
    match (plan, diff) {
        (true, true) => Some(OverrideGate::Both),
        (true, false) => Some(OverrideGate::Plan),
        (false, true) => Some(OverrideGate::Impl),
        (false, false) => None,
    }
}

/// Record an explicit, human-issued override: mark `keys` settled for
/// `(session_id, rules_dir)` and append one audit-log entry per key, noting
/// how it was issued (`source`), its reason code, and which gate was blocking
/// the rule. Updates the session itself under [`update`]'s lock, so the
/// caller does not need to separately `load`/`store`, and a concurrent hook's
/// write cannot drop it. Also ends each block the override closes as
/// [`Resolution::Overridden`], on the same locked copy.
/// Returns the blocking gate for each of `keys`, read from that locked copy,
/// for the caller's events and reply, and the episodes the override ended.
pub fn record_override_ending(
    session_id: &str,
    rules_dir: &std::path::Path,
    keys: &[String],
    reason: Option<&str>,
    reason_code: Option<OverrideReasonCode>,
    source: OverrideSource,
) -> (Vec<Option<OverrideGate>>, Vec<(ArtifactKind, EndedEpisode)>) {
    let mut gates = Vec::new();
    let mut ended = Vec::new();
    update(session_id, rules_dir, |session| {
        gates = record_overrides_in(
            session,
            session_id,
            rules_dir,
            keys,
            (reason, reason_code),
            source,
        );
        ended = session.end_blocks(|key| {
            keys.iter()
                .any(|k| k == key)
                .then_some(Resolution::Overridden)
        });
    });
    (gates, ended)
}

/// Mark the overrides of `keys` as told, under the session lock.
pub fn mark_announced(session_id: &str, rules_dir: &std::path::Path, keys: &[String]) {
    update(session_id, rules_dir, |session| {
        for o in &mut session.overrides {
            if keys.contains(&o.key) {
                o.announced = true;
            }
        }
    });
}

/// Record how a check round ended, under the session lock on a fresh copy:
/// a check holds its session across a judge call, and a count or sequence
/// number taken from that held copy would lose one written meanwhile.
/// `Blocked` and `StillBlocked` rounds are not counted, only remembered as
/// the latest round: a block ends as fixed, let through or overridden.
pub fn record_check(
    session_id: &str,
    rules_dir: &std::path::Path,
    kind: ArtifactKind,
    outcome: CheckOutcome,
    adrs: Vec<String>,
    (rules_checked, rules_total): (usize, usize),
) {
    update(session_id, rules_dir, |session| {
        match outcome {
            CheckOutcome::Passed => session.checks.passed += 1,
            CheckOutcome::Fixed => session.checks.fixed += 1,
            CheckOutcome::LetThrough => session.checks.let_through += 1,
            CheckOutcome::NotChecked => session.checks.not_checked += 1,
            CheckOutcome::Blocked | CheckOutcome::StillBlocked => {}
        }
        let seq = session.last_check.as_ref().map_or(0, |last| last.seq) + 1;
        session.last_check = Some(LastCheck {
            seq,
            turn: session.turn,
            gate: match kind {
                ArtifactKind::Plan => "plan",
                ArtifactKind::Diff => "impl",
            }
            .to_string(),
            outcome,
            adrs,
            rules_checked,
            rules_total,
        });
    });
}

/// End every block still open in `(session_id, rules_dir)` as
/// [`Resolution::StillOpen`] and return the episodes, for the session's end.
/// With `store` false, the session file is read and left as it was, for a
/// run that keeps no state.
// Only the session-end event reads this.
#[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
pub fn end_open_blocks(
    session_id: &str,
    rules_dir: &std::path::Path,
    store: bool,
) -> Vec<(ArtifactKind, EndedEpisode)> {
    let still_open = |_: &str| Some(Resolution::StillOpen);
    if !store {
        return load(session_id, rules_dir).end_blocks(still_open);
    }
    let mut ended = Vec::new();
    update(session_id, rules_dir, |session| {
        ended = session.end_blocks(still_open);
    });
    ended
}

fn record_overrides_in(
    session: &mut GovernanceSession,
    session_id: &str,
    rules_dir: &std::path::Path,
    keys: &[String],
    (reason, reason_code): (Option<&str>, Option<OverrideReasonCode>),
    source: OverrideSource,
) -> Vec<Option<OverrideGate>> {
    let at = Utc::now();
    let rules_dir_str = rules_dir.display().to_string();
    let round = session.effort_rounds();
    let mut gates = Vec::with_capacity(keys.len());
    for key in keys {
        let gate = denying_gate(session, key);
        gates.push(gate);
        session.overrides.push(Override {
            key: key.clone(),
            reason: reason.map(str::to_string),
            at,
            round,
            source,
            gate,
            reason_code,
            turn: session.turn,
            announced: source != OverrideSource::Terminal,
        });
        append_audit(&AuditEntry {
            at,
            session_id: session_id.to_string(),
            rules_dir: rules_dir_str.clone(),
            key: key.clone(),
            reason: reason.map(str::to_string),
            round,
            kind: AuditKind::Override,
            source: Some(source),
            gate,
            reason_code,
            judged: None,
            total: None,
        });
    }
    gates
}

/// Append one round-limit audit-log entry per still-conflicting key. Does
/// not touch the session file itself — the caller has already incremented
/// `rounds` and will `store` it.
pub fn record_round_limit(
    session_id: &str,
    rules_dir: &std::path::Path,
    round: u32,
    keys: &[String],
    reason: &str,
) {
    let at = Utc::now();
    let rules_dir_str = rules_dir.display().to_string();
    for key in keys {
        append_audit(&AuditEntry {
            at,
            session_id: session_id.to_string(),
            rules_dir: rules_dir_str.clone(),
            key: key.clone(),
            reason: Some(reason.to_string()),
            round,
            kind: AuditKind::RoundLimit,
            source: None,
            gate: None,
            judged: None,
            total: None,
            reason_code: None,
        });
    }
}

/// Append one audit-log entry recording that a round found nothing blocking
/// but judged only `judged` of `total` applicable rules. Unlike
/// [`record_override_ending`] and [`record_round_limit`], this names no specific
/// rule key — the whole point is that the unjudged tail was never
/// individually identified, only counted — so it is not keyed to any one
/// rule and does not touch the session file itself. Exists so a coverage gap
/// is inspectable after the fact from the durable log, not only visible in
/// the one hook response the agent happened to receive; see
/// `plan_check`'s module doc, "advisory gate" section.
pub fn record_partial_coverage(
    session_id: &str,
    rules_dir: &std::path::Path,
    round: u32,
    judged: usize,
    total: usize,
) {
    append_audit(&AuditEntry {
        at: Utc::now(),
        session_id: session_id.to_string(),
        rules_dir: rules_dir.display().to_string(),
        key: String::new(),
        reason: Some(format!(
            "only {judged} of {total} applicable rules were judged this round; the rest were \
             not evaluated"
        )),
        round,
        kind: AuditKind::PartialCoverage,
        source: None,
        gate: None,
        judged: Some(judged),
        total: Some(total),
        reason_code: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use tempfile::tempdir;

    fn with_config_dir() -> (tempfile::TempDir, EnvGuard, EnvGuard) {
        let home = tempdir().unwrap();
        let g1 = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let g2 = EnvGuard::remove("ACTUAL_CONFIG");
        (home, g1, g2)
    }

    #[test]
    fn test_content_digest_is_stable_for_identical_text() {
        assert_eq!(
            content_digest("Add caching."),
            content_digest("Add caching.")
        );
    }

    #[test]
    fn test_content_digest_differs_for_different_text() {
        assert_ne!(
            content_digest("Add caching."),
            content_digest("Add logging.")
        );
    }

    /// A fake rules directory path for tests that don't care which one, just
    /// that they use one consistently.
    fn rd() -> std::path::PathBuf {
        std::path::PathBuf::from("/repo-a/.actual/rules")
    }

    #[test]
    fn test_load_absent_session_is_default() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();
        let session = load("brand-new-session", &rd());
        assert_eq!(session, GovernanceSession::default());
    }

    #[test]
    fn test_store_then_load_roundtrips() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        let mut session = GovernanceSession {
            plan: LoopState {
                rounds: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        session
            .plan
            .cleared
            .insert(key("doc-a", "R-001"), "digest-v1".to_string());
        store("session-1", &rd(), &session);

        let loaded = load("session-1", &rd());
        assert_eq!(loaded.plan.rounds, 2);
        assert_eq!(
            loaded.plan.cleared.get(&key("doc-a", "R-001")),
            Some(&"digest-v1".to_string())
        );
        assert!(loaded.diff.deny_counts.is_empty());
        assert_eq!(loaded.diff.rounds, 0);
    }

    #[test]
    fn test_different_session_ids_do_not_collide() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        let mut a = GovernanceSession::default();
        a.plan.cleared.insert(key("doc", "R-A"), "d".to_string());
        store("session-a", &rd(), &a);

        let mut b = GovernanceSession::default();
        b.plan.cleared.insert(key("doc", "R-B"), "d".to_string());
        store("session-b", &rd(), &b);

        assert!(load("session-a", &rd())
            .plan
            .cleared
            .contains_key(&key("doc", "R-A")));
        assert!(!load("session-a", &rd())
            .plan
            .cleared
            .contains_key(&key("doc", "R-B")));
        assert!(load("session-b", &rd())
            .plan
            .cleared
            .contains_key(&key("doc", "R-B")));
    }

    /// The gap this guards: one Claude Code session can govern more than one
    /// repository or monorepo subproject, so the same `session_id` with two
    /// different `rules_dir` values must resolve to independent state --
    /// otherwise a pass in one context could silently suppress judging the
    /// same `doc_slug::rule_id` in an unrelated one.
    #[test]
    fn test_same_session_id_different_rules_dir_do_not_collide() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();
        let rules_dir_a = std::path::PathBuf::from("/repo-a/.actual/rules");
        let rules_dir_b = std::path::PathBuf::from("/repo-b/.actual/rules");

        let mut a = GovernanceSession::default();
        a.plan
            .cleared
            .insert(key("cross-cutting-shared-abcd", "R-001"), "d".to_string());
        store("shared-session", &rules_dir_a, &a);

        // Same session_id, different rules_dir, same doc_slug::rule_id: must
        // not see repo A's clearance.
        let loaded_b = load("shared-session", &rules_dir_b);
        assert!(!loaded_b
            .plan
            .cleared
            .contains_key(&key("cross-cutting-shared-abcd", "R-001")));
        // Repo A's own state is untouched.
        assert!(load("shared-session", &rules_dir_a)
            .plan
            .cleared
            .contains_key(&key("cross-cutting-shared-abcd", "R-001")));
    }

    /// A rules folder spelled through a symlinked checkout, with `..` or a
    /// trailing slash is one context, also before the folder exists, as it
    /// doesn't in a repository with no rules yet. Two rules folders that are
    /// symlinks to one shared bank stay two contexts.
    #[cfg(unix)]
    #[test]
    fn test_spellings_of_one_rules_folder_share_a_session() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::os::unix::fs::symlink(&repo, tmp.path().join("link")).unwrap();
        let rules = repo.join(".actual/rules");
        let cleared = key("doc", "R-001");
        update("s", &tmp.path().join("link/.actual/rules"), |s| {
            s.plan.cleared.insert(cleared.clone(), "d".to_string());
        });
        for spelling in [
            rules.clone(),
            repo.join("sub/../.actual/rules"),
            repo.join(".actual/rules/"),
        ] {
            assert!(
                load("s", &spelling).plan.cleared.contains_key(&cleared),
                "{spelling:?}"
            );
        }

        let bank = tmp.path().join("bank");
        std::fs::create_dir_all(&bank).unwrap();
        for project in ["a", "b"] {
            std::fs::create_dir_all(tmp.path().join(project).join(".actual")).unwrap();
            std::os::unix::fs::symlink(&bank, tmp.path().join(project).join(".actual/rules"))
                .unwrap();
        }
        update("s", &tmp.path().join("a/.actual/rules"), |s| {
            s.plan.cleared.insert(cleared.clone(), "d".to_string());
        });
        assert!(!load("s", &tmp.path().join("b/.actual/rules"))
            .plan
            .cleared
            .contains_key(&cleared));
    }

    /// A prompt starts a turn for the whole session: the turn and its start,
    /// recorded under one rules folder, are what every other folder of the
    /// session reads, while each folder keeps its own clearances. The turn
    /// record never shares a file with a folder's state, even one named like
    /// it.
    #[test]
    fn test_the_turn_is_kept_once_per_session() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();
        let root = std::path::Path::new("/repo/.actual/rules");
        let svc = std::path::Path::new("/repo/svc/.actual/rules");
        let start = TurnStart {
            outside: Default::default(),
            root: PathBuf::from("/repo"),
            head: "a".repeat(40),
            diff_digest: None,
            file_digests: Default::default(),
            started: None,
        };
        update("s", root, |s| s.turn += 1);
        update("s", root, |s| {
            s.turn += 1;
            s.turn_start = Some(start.clone());
            s.plan.cleared.insert(key("doc", "R-1"), "d".to_string());
        });

        let other = load("s", svc);
        assert_eq!(other.turn, 2);
        assert_eq!(other.turn_start, Some(start.clone()));
        assert!(other.plan.cleared.is_empty());
        assert_eq!(load("other-session", root).turn, 0);

        let named_like_it = std::path::Path::new("turn");
        update("s", named_like_it, |s| {
            s.plan.cleared.insert(key("doc", "R-2"), "d".to_string());
        });
        assert_eq!(load("s", svc).turn_start, Some(start));
        assert_eq!(load("s", named_like_it).plan.cleared.len(), 1);
    }

    #[test]
    fn test_load_ignores_a_stale_format_version() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        let path = session_path("session-x", &rd()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::json!({
                "format_version": FORMAT_VERSION + 1,
                "overrides": [],
                "plan": {"rounds": 5, "cleared": {}, "deny_counts": {}},
                "diff": {"rounds": 0, "cleared": {}, "deny_counts": {}},
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(load("session-x", &rd()), GovernanceSession::default());
    }

    #[test]
    fn test_load_ignores_corrupt_json() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        let path = session_path("session-corrupt", &rd()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();

        assert_eq!(load("session-corrupt", &rd()), GovernanceSession::default());
    }

    #[test]
    fn test_record_denial_increments_and_returns_the_new_total() {
        let mut session = GovernanceSession::default();
        assert_eq!(
            session.record_denial(ArtifactKind::Plan, &key("doc", "R-A")),
            1
        );
        assert_eq!(
            session.record_denial(ArtifactKind::Plan, &key("doc", "R-A")),
            2
        );
        assert_eq!(
            session.record_denial(ArtifactKind::Plan, &key("doc", "R-A")),
            3
        );
    }

    /// The gap this guards: a per-session (not per-rule) counter would let a
    /// long-exhausted rule's history bleed into an unrelated, brand-new
    /// conflict. Each key's count must be independent.
    #[test]
    fn test_record_denial_is_independent_per_key() {
        let mut session = GovernanceSession::default();
        session.record_denial(ArtifactKind::Plan, &key("doc", "R-A"));
        session.record_denial(ArtifactKind::Plan, &key("doc", "R-A"));
        session.record_denial(ArtifactKind::Plan, &key("doc", "R-A"));
        session.record_denial(ArtifactKind::Plan, &key("doc", "R-A"));
        // A brand-new key must start at zero, not inherit R-A's count.
        assert_eq!(
            session.record_denial(ArtifactKind::Plan, &key("doc", "R-B")),
            1
        );
        assert!(!session.deny_limit_exceeded(ArtifactKind::Plan, &key("doc", "R-B"), 3));
        assert!(session.deny_limit_exceeded(ArtifactKind::Plan, &key("doc", "R-A"), 3));
    }

    /// `deny_counts` never shrinks, so a rule denied once must stop reading
    /// as blocking after any later round that does not deny it -- whether
    /// that round cleared it or never judged it -- and start again when a
    /// later round denies it.
    #[test]
    fn test_is_blocking_tracks_only_the_latest_round() {
        let k = key("doc", "R-A");
        let mut state = LoopState::default();
        assert!(!state.is_blocking(&k));
        state.begin_round();
        state.record_denial(&k);
        assert!(state.is_blocking(&k));
        state.begin_round();
        assert!(!state.is_blocking(&k));
        assert_eq!(state.deny_counts.get(&k), Some(&1));
        assert_eq!(state.rounds, 2);
        state.begin_round();
        state.record_denial(&k);
        assert!(state.is_blocking(&k));
    }

    /// The audit gate names only the gate(s) whose latest round denied the
    /// rule.
    #[test]
    fn test_denying_gate_skips_a_gate_whose_latest_round_did_not_deny() {
        let k = key("doc", "R-A");
        let mut session = GovernanceSession::default();
        session.record_denial(ArtifactKind::Plan, &k);
        session.record_denial(ArtifactKind::Diff, &k);
        assert_eq!(denying_gate(&session, &k), Some(OverrideGate::Both));
        session.plan.begin_round();
        assert_eq!(denying_gate(&session, &k), Some(OverrideGate::Impl));
        session.diff.begin_round();
        assert_eq!(denying_gate(&session, &k), None);
    }

    #[test]
    fn test_deny_limit_exceeded_false_for_a_never_denied_key() {
        let session = GovernanceSession::default();
        assert!(!session.deny_limit_exceeded(ArtifactKind::Plan, &key("doc", "R-A"), 3));
    }

    #[test]
    fn test_deny_limit_exceeded_true_only_once_the_count_exceeds_max_rounds() {
        let mut session = GovernanceSession::default();
        session.record_denial(ArtifactKind::Plan, &key("doc", "R-A"));
        session.record_denial(ArtifactKind::Plan, &key("doc", "R-A"));
        session.record_denial(ArtifactKind::Plan, &key("doc", "R-A"));
        assert!(!session.deny_limit_exceeded(ArtifactKind::Plan, &key("doc", "R-A"), 3));
        session.record_denial(ArtifactKind::Plan, &key("doc", "R-A"));
        assert!(session.deny_limit_exceeded(ArtifactKind::Plan, &key("doc", "R-A"), 3));
    }

    #[test]
    fn test_excludes_true_for_both_cleared_and_overridden() {
        let mut session = GovernanceSession::default();
        session
            .plan
            .cleared
            .insert(key("doc", "R-clear"), "digest-v1".to_string());
        session.overrides.push(Override {
            key: key("doc", "R-over"),
            reason: Some("reviewed".to_string()),
            at: Utc::now(),
            round: 1,
            source: OverrideSource::Terminal,
            gate: None,
            reason_code: None,
            turn: 0,
            announced: true,
        });

        assert!(session.excludes(ArtifactKind::Plan, &key("doc", "R-clear"), "digest-v1"));
        assert!(session.excludes(
            ArtifactKind::Plan,
            &key("doc", "R-over"),
            "any-digest-at-all"
        ));
        assert!(session.is_overridden(&key("doc", "R-over")));
        assert!(!session.is_overridden(&key("doc", "R-clear")));
    }

    /// The gap this guards: a rule cleared against one plan text must not be
    /// excluded once the plan has changed — a stale clearance must not mask
    /// a fresh violation. An override, in contrast, is not scoped to plan
    /// text at all: it stays excluded regardless of which digest is asked.
    #[test]
    fn test_excludes_false_for_a_cleared_rule_once_the_plan_digest_changes() {
        let mut session = GovernanceSession::default();
        session
            .plan
            .cleared
            .insert(key("doc", "R-clear"), "digest-v1".to_string());
        session.overrides.push(Override {
            key: key("doc", "R-over"),
            reason: Some("reviewed".to_string()),
            at: Utc::now(),
            round: 1,
            source: OverrideSource::Terminal,
            gate: None,
            reason_code: None,
            turn: 0,
            announced: true,
        });

        assert!(!session.excludes(ArtifactKind::Plan, &key("doc", "R-clear"), "digest-v2"));
        assert!(session.excludes(ArtifactKind::Plan, &key("doc", "R-over"), "digest-v2"));
    }

    /// A check round holds its session across a judge call. Storing that
    /// stale copy must keep an override and a turn start recorded meanwhile,
    /// and the other gate's loop state.
    #[test]
    fn test_store_loop_keeps_changes_written_since_the_copy_was_loaded() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (_home, _g1, _g2) = with_config_dir();
        let k = key("doc", "R-A");
        let mut stale = load("session-race", &rd());

        record_override("session-race", &rd(), std::slice::from_ref(&k), "approved");
        let turn = TurnStart {
            outside: Default::default(),
            root: PathBuf::from("/repo"),
            head: "a".repeat(40),
            diff_digest: None,
            file_digests: Default::default(),
            started: None,
        };
        update("session-race", &rd(), |s| s.turn_start = Some(turn.clone()));
        update("session-race", &rd(), |s| {
            s.diff.record_denial(&key("doc", "R-B"));
        });

        stale.plan.begin_round();
        stale.plan.record_denial(&k);
        store_loop("session-race", &rd(), ArtifactKind::Plan, &stale.plan);

        let loaded = load("session-race", &rd());
        assert_eq!(loaded.overrides.len(), 1);
        assert_eq!(loaded.overrides[0].key, k);
        assert_eq!(loaded.turn_start, Some(turn));
        assert_eq!(loaded.diff.deny_counts.get(&key("doc", "R-B")), Some(&1));
        assert_eq!(loaded.plan, stale.plan);
    }

    /// `/override` and the turn-start record both run on `UserPromptSubmit`;
    /// whichever finishes second must keep the other's change.
    #[test]
    fn test_update_keeps_an_override_recorded_by_another_writer() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (_home, _g1, _g2) = with_config_dir();
        record_override("session-turn-race", &rd(), &[key("doc", "R-A")], "ok");
        update("session-turn-race", &rd(), |s| {
            s.turn_start = Some(TurnStart {
                outside: Default::default(),
                root: PathBuf::from("/repo"),
                head: "b".repeat(40),
                diff_digest: None,
                file_digests: Default::default(),
                started: None,
            });
        });
        let loaded = load("session-turn-race", &rd());
        assert_eq!(loaded.overrides.len(), 1);
        assert!(loaded.turn_start.is_some());
    }

    /// An `update` that changes nothing writes nothing -- the turn-start
    /// record runs on every prompt.
    #[test]
    fn test_update_without_a_change_does_not_write() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (_home, _g1, _g2) = with_config_dir();
        update("session-noop", &rd(), |_| {});
        assert!(!session_path("session-noop", &rd()).unwrap().exists());
    }

    /// Concurrent writers each add their own override; with the lock, none
    /// is lost. Each thread opens the lock file itself, so they contend
    /// exactly as separate processes would.
    #[test]
    fn test_concurrent_updates_lose_nothing() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (_home, _g1, _g2) = with_config_dir();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                std::thread::spawn(move || {
                    for i in 0..10 {
                        record_override(
                            "session-concurrent",
                            &rd(),
                            &[key("doc", &format!("R-{t}-{i}"))],
                            "ok",
                        );
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(load("session-concurrent", &rd()).overrides.len(), 80);
    }

    #[test]
    fn test_record_override_excludes_regardless_of_plan_digest_and_writes_audit_log() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (_home, _g1, _g2) = with_config_dir();

        record_override(
            "session-override",
            &rd(),
            &[key("doc", "R-001")],
            "reviewed by security team",
        );

        let session = load("session-override", &rd());
        assert!(session.excludes(ArtifactKind::Plan, &key("doc", "R-001"), "whatever-digest"));
        assert!(session.excludes(ArtifactKind::Diff, &key("doc", "R-001"), "whatever-digest"));
        assert!(session.is_overridden(&key("doc", "R-001")));

        let log_path = audit_log_path().unwrap();
        let log = std::fs::read_to_string(log_path).unwrap();
        assert!(log.contains("R-001"));
        assert!(log.contains("reviewed by security team"));
        assert!(log.contains("\"kind\":\"override\""));
    }

    #[test]
    fn test_record_round_limit_writes_audit_log_without_touching_session() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (_home, _g1, _g2) = with_config_dir();

        record_round_limit(
            "session-limit",
            &rd(),
            3,
            &[key("doc", "R-002")],
            "still conflicting after the round limit",
        );

        // The session file itself was never created by record_round_limit.
        assert_eq!(load("session-limit", &rd()), GovernanceSession::default());

        let log = std::fs::read_to_string(audit_log_path().unwrap()).unwrap();
        assert!(log.contains("R-002"));
        assert!(log.contains("\"kind\":\"round_limit\""));
    }

    #[test]
    fn test_record_partial_coverage_writes_audit_log_without_touching_session() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (_home, _g1, _g2) = with_config_dir();

        record_partial_coverage("session-partial", &rd(), 1, 40, 45);

        // Same as record_round_limit: a disclosed coverage gap is not a
        // session-state fact, only a durable log entry.
        assert_eq!(load("session-partial", &rd()), GovernanceSession::default());

        let log = std::fs::read_to_string(audit_log_path().unwrap()).unwrap();
        assert!(log.contains("\"kind\":\"partial_coverage\""));
        assert!(log.contains("\"judged\":40"));
        assert!(log.contains("\"total\":45"));
        // No rule key applies to this kind of event.
        assert!(log.contains("\"key\":\"\""));
    }

    #[test]
    fn test_audit_log_is_append_only_across_multiple_events() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (_home, _g1, _g2) = with_config_dir();

        record_override("s1", &rd(), &[key("doc", "R-001")], "first");
        record_override("s1", &rd(), &[key("doc", "R-002")], "second");

        let log = std::fs::read_to_string(audit_log_path().unwrap()).unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(log.contains("R-001"));
        assert!(log.contains("R-002"));
    }

    #[cfg(unix)]
    #[test]
    fn test_session_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        store("session-perms", &rd(), &GovernanceSession::default());
        let mode = std::fs::metadata(session_path("session-perms", &rd()).unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn test_session_path_is_outside_the_repository_config_dir_pattern() {
        // Same guarantee as rules::scope::cache: state never lands anywhere
        // under a target repo, only under the resolved config directory.
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (home, _g1, _g2) = with_config_dir();
        let path = session_path("session-loc", &rd()).unwrap();
        assert!(path.starts_with(home.path()));
        assert_eq!(
            path.parent().unwrap().file_name().unwrap(),
            SESSIONS_DIR_NAME
        );
    }

    #[test]
    fn test_session_path_differs_for_different_rules_dirs() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();
        let a = session_path(
            "same-session",
            std::path::Path::new("/repo-a/.actual/rules"),
        )
        .unwrap();
        let b = session_path(
            "same-session",
            std::path::Path::new("/repo-b/.actual/rules"),
        )
        .unwrap();
        assert_ne!(a, b);
    }

    /// The gap this guards: plan-check denials used to live in the same
    /// `deny_counts` map impl-check read, so three plan-stage denials of a
    /// rule already exhausted `ACTUAL_IMPL_CHECK_MAX_ROUNDS` before the first
    /// impl-check ran.
    #[test]
    fn test_record_denial_is_independent_per_artifact_kind() {
        let mut session = GovernanceSession::default();
        let key = key("doc", "R-A");
        session.record_denial(ArtifactKind::Plan, &key);
        session.record_denial(ArtifactKind::Plan, &key);
        session.record_denial(ArtifactKind::Plan, &key);
        session.record_denial(ArtifactKind::Plan, &key);
        assert!(session.deny_limit_exceeded(ArtifactKind::Plan, &key, 3));
        assert!(!session.deny_limit_exceeded(ArtifactKind::Diff, &key, 3));
        assert_eq!(session.record_denial(ArtifactKind::Diff, &key), 1);
        assert!(!session.deny_limit_exceeded(ArtifactKind::Diff, &key, 3));
        assert_eq!(session.plan.deny_counts.get(&key), Some(&4));
        assert_eq!(session.diff.deny_counts.get(&key), Some(&1));
    }

    /// A plan clearance must not skip impl-check of the same rule. An
    /// override must skip both, regardless of digest.
    #[test]
    fn test_excludes_cleared_is_per_kind_overrides_are_shared() {
        let mut session = GovernanceSession::default();
        let key = key("doc", "R-A");
        session
            .plan
            .cleared
            .insert(key.clone(), "plan-digest".to_string());

        assert!(session.excludes(ArtifactKind::Plan, &key, "plan-digest"));
        assert!(!session.excludes(ArtifactKind::Diff, &key, "plan-digest"));
        assert!(!session.excludes(ArtifactKind::Diff, &key, "diff-digest"));

        session.overrides.push(Override {
            key: key.clone(),
            reason: Some("reviewed".to_string()),
            at: Utc::now(),
            round: 1,
            source: OverrideSource::Terminal,
            gate: None,
            reason_code: None,
            turn: 0,
            announced: true,
        });
        assert!(session.excludes(ArtifactKind::Plan, &key, "other-plan"));
        assert!(session.excludes(ArtifactKind::Diff, &key, "other-diff"));
    }

    /// Format 2 (flat loop memory) must land in the plan loop, leave the
    /// diff loop empty, and keep overrides — in-flight plan-check sessions
    /// and existing human overrides survive the upgrade.
    #[test]
    fn test_load_migrates_v2_into_the_plan_loop_and_leaves_diff_empty() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        let path = session_path("session-v2", &rd()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::json!({
                "format_version": 2,
                "rounds": 4,
                "cleared": { "doc::R-A": "plan-digest" },
                "deny_counts": { "doc::R-A": 4 },
                "overrides": [{
                    "key": "doc::R-B",
                    "reason": "reviewed",
                    "at": "2026-01-01T00:00:00Z",
                    "round": 2
                }],
            })
            .to_string(),
        )
        .unwrap();

        let loaded = load("session-v2", &rd());
        assert_eq!(loaded.plan.rounds, 4);
        assert_eq!(
            loaded.plan.cleared.get("doc::R-A"),
            Some(&"plan-digest".to_string())
        );
        assert_eq!(loaded.plan.deny_counts.get("doc::R-A"), Some(&4));
        assert_eq!(loaded.diff.rounds, 0);
        assert!(loaded.diff.cleared.is_empty());
        assert!(loaded.diff.deny_counts.is_empty());
        assert_eq!(loaded.overrides.len(), 1);
        assert_eq!(loaded.overrides[0].key, "doc::R-B");
        assert!(loaded.excludes(ArtifactKind::Plan, "doc::R-B", "anything"));
        assert!(loaded.excludes(ArtifactKind::Diff, "doc::R-B", "anything"));
        assert!(loaded.deny_limit_exceeded(ArtifactKind::Plan, "doc::R-A", 3));
        assert!(!loaded.deny_limit_exceeded(ArtifactKind::Diff, "doc::R-A", 3));
    }

    #[test]
    fn test_store_writes_v3_nested_loops() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        let mut session = GovernanceSession::default();
        session.plan.rounds = 2;
        session.diff.rounds = 1;
        session.diff.deny_counts.insert(key("doc", "R-A"), 1);
        store("session-v3", &rd(), &session);

        let raw: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(session_path("session-v3", &rd()).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["format_version"], 3);
        assert_eq!(raw["plan"]["rounds"], 2);
        assert_eq!(raw["diff"]["rounds"], 1);
        assert_eq!(raw["diff"]["deny_counts"]["doc::R-A"], 1);
        assert!(raw.get("rounds").is_none());
        assert!(raw.get("deny_counts").is_none());
    }

    /// A recorded turn start survives a round trip. A session that never
    /// recorded one writes no `turn_start` key, so its file reads exactly
    /// like one written before turns were recorded.
    #[test]
    fn test_turn_start_roundtrips_and_is_omitted_when_unset() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        store("session-no-turn", &rd(), &GovernanceSession::default());
        let raw: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(session_path("session-no-turn", &rd()).unwrap()).unwrap(),
        )
        .unwrap();
        assert!(raw.get("turn_start").is_none());
        assert_eq!(load("session-no-turn", &rd()).turn_start, None);

        let turn = TurnStart {
            outside: Default::default(),
            root: PathBuf::from("/repo"),
            head: "a".repeat(40),
            diff_digest: None,
            file_digests: Default::default(),
            started: None,
        };
        let session = GovernanceSession {
            turn_start: Some(turn.clone()),
            ..Default::default()
        };
        store("session-turn", &rd(), &session);
        assert_eq!(load("session-turn", &rd()).turn_start, Some(turn));
    }

    /// An override with no reason is stored as `"reason": ""`, never `null`,
    /// so 0.12.0, which reads `reason` as a required string, still parses the
    /// file instead of loading an empty session and overwriting it. It loads
    /// back as `None`, and so do the `null` and missing forms.
    #[test]
    fn test_missing_reason_is_stored_as_an_empty_string_older_binaries_read() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        record_override_ending(
            "session-no-reason",
            &rd(),
            &[key("doc", "R-A")],
            None,
            None,
            OverrideSource::SessionPrompt,
        );
        let path = session_path("session-no-reason", &rd()).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["overrides"][0]["reason"], "");

        // 0.12.0's `Override`: `reason` is a plain string with no default.
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct V012Override {
            key: String,
            reason: String,
            at: DateTime<Utc>,
            round: u32,
        }
        let old: V012Override = serde_json::from_value(raw["overrides"][0].clone())
            .expect("0.12.0 must still parse an override without a reason");
        assert_eq!(old.reason, "");

        assert_eq!(load("session-no-reason", &rd()).overrides[0].reason, None);
        for stored in [
            serde_json::json!({"key": "doc::R-A", "reason": null, "at": "2026-01-01T00:00:00Z", "round": 1}),
            serde_json::json!({"key": "doc::R-A", "at": "2026-01-01T00:00:00Z", "round": 1}),
            serde_json::json!({"key": "doc::R-A", "reason": "  ", "at": "2026-01-01T00:00:00Z", "round": 1}),
        ] {
            let read: Override = serde_json::from_value(stored).unwrap();
            assert_eq!(read.reason, None);
        }
    }

    /// A stated reason is stored and read back unchanged.
    #[test]
    fn test_stated_reason_roundtrips() {
        let stored = Override {
            key: key("doc", "R-A"),
            reason: Some("reviewed".to_string()),
            at: Utc::now(),
            round: 1,
            source: OverrideSource::Terminal,
            gate: None,
            reason_code: None,
            turn: 0,
            announced: true,
        };
        let raw = serde_json::to_value(&stored).unwrap();
        assert_eq!(raw["reason"], "reviewed");
        assert!(raw.get("reason_code").is_none(), "{raw}");
        assert_eq!(serde_json::from_value::<Override>(raw).unwrap(), stored);
    }

    /// Each code is written in kebab case and read back unchanged.
    #[test]
    fn test_reason_code_roundtrips_in_kebab_case() {
        for (code, name) in [
            (OverrideReasonCode::Misread, "misread"),
            (OverrideReasonCode::NotHere, "not-here"),
            (OverrideReasonCode::AdrWrong, "adr-wrong"),
            (OverrideReasonCode::AdrOutdated, "adr-outdated"),
            (OverrideReasonCode::Accepted, "accepted"),
            (OverrideReasonCode::Other, "other"),
        ] {
            assert_eq!(code.as_str(), name);
            let stored = Override {
                key: key("doc", "R-A"),
                reason: None,
                at: Utc::now(),
                round: 1,
                source: OverrideSource::SessionDialog,
                gate: None,
                reason_code: Some(code),
                turn: 0,
                announced: true,
            };
            let raw = serde_json::to_value(&stored).unwrap();
            assert_eq!(raw["reason_code"], name);
            assert_eq!(serde_json::from_value::<Override>(raw).unwrap(), stored);
        }
    }

    /// A leading code word is the code and the rest is kept as text; other
    /// text is `other` and kept whole; `other` itself is never a typed code.
    #[test]
    fn test_split_reason_reads_a_leading_code_word() {
        use OverrideReasonCode as Code;
        let split = |r: &str| OverrideReasonCode::split_reason(Some(r));
        assert_eq!(OverrideReasonCode::split_reason(None), (None, None));
        assert_eq!(split("   "), (None, None));
        assert_eq!(split("misread"), (Some(Code::Misread), None));
        assert_eq!(split("  NOT-HERE  "), (Some(Code::NotHere), None));
        assert_eq!(split("adr-wrong"), (Some(Code::AdrWrong), None));
        assert_eq!(split("adr-outdated"), (Some(Code::AdrOutdated), None));
        assert_eq!(
            split("Accepted, in a hurry"),
            (Some(Code::Accepted), Some("in a hurry".to_string()))
        );
        assert_eq!(
            split("accepted: will fix later"),
            (Some(Code::Accepted), Some("will fix later".to_string()))
        );
        assert_eq!(
            split("demo token, not a real secret"),
            (
                Some(Code::Other),
                Some("demo token, not a real secret".to_string())
            )
        );
        assert_eq!(
            split("other"),
            (Some(Code::Other), Some("other".to_string()))
        );
        assert_eq!(
            split("acceptedly"),
            (Some(Code::Other), Some("acceptedly".to_string()))
        );
    }

    /// The code lands on the session's override and on its audit-log line.
    #[test]
    fn test_record_override_ending_stores_the_reason_code() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();

        record_override_ending(
            "session-code",
            &rd(),
            &[key("doc", "R-A")],
            Some("the rule predates the new client"),
            Some(OverrideReasonCode::AdrOutdated),
            OverrideSource::SessionDialog,
        );
        let session = load("session-code", &rd());
        assert_eq!(
            session.overrides[0].reason_code,
            Some(OverrideReasonCode::AdrOutdated)
        );
        assert_eq!(
            session.overrides[0].reason.as_deref(),
            Some("the rule predates the new client")
        );
        let log = std::fs::read_to_string(audit_log_path().unwrap()).unwrap();
        let line = log.lines().last().unwrap();
        assert!(line.contains("\"reason_code\":\"adr-outdated\""), "{line}");
    }

    /// An episode opens at its ADR's first denial and stays open while any of
    /// its rules blocks, a rule that blocks again rejoins it, and once all
    /// have ended it is taken once, with the least resolved ending, the rounds
    /// from its opening inclusive, and every denial.
    #[test]
    fn test_a_block_episode_spans_its_adrs_rules() {
        let (a, b) = (key("doc-1", "R-1"), key("doc-2", "R-1"));
        let mut state = LoopState::default();
        state.begin_round();
        assert!(state.open_block(state.rounds, "grp", &["adr-1".to_string()], &a, "action-1"));
        state.begin_round();
        assert!(!state.open_block(state.rounds, "grp", &[], &b, "action-2"));
        state.end_blocks(|k| (k == a).then_some(Resolution::Fixed));
        assert!(state.take_ended().is_empty());
        assert!(!state.open_block(state.rounds, "grp", &[], &a, "action-2"));
        state.begin_round();
        state.end_blocks(|k| {
            Some(if k == a {
                Resolution::Overridden
            } else {
                Resolution::Fixed
            })
        });
        assert_eq!(
            state.take_ended(),
            [EndedEpisode {
                adr_ref: "grp".to_string(),
                adr_ids: vec!["adr-1".to_string()],
                action_id: "action-1".to_string(),
                resolution: Resolution::Overridden,
                rounds: 3,
                denials: 3,
            }]
        );
        assert!(state.episodes.is_empty());
        assert!(state.take_ended().is_empty());
    }

    /// The least resolved ending wins, in the documented order.
    #[test]
    fn test_resolutions_order_from_most_to_least_resolved() {
        use Resolution::*;
        let order = [Fixed, Overridden, NotRechecked, RoundLimit, StillOpen];
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]));
        let names: Vec<&str> = order.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            names,
            [
                "fixed",
                "overridden",
                "not_rechecked",
                "round_limit",
                "still_open"
            ]
        );
    }

    /// A session with no episode writes none, so its file reads the same to
    /// a binary that predates them, and an open one survives a store.
    #[test]
    fn test_episodes_are_stored_only_when_there_are_some() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();
        let json = serde_json::to_value(GovernanceSession::default()).unwrap();
        assert!(json["plan"].get("episodes").is_none(), "{json}");

        let mut session = GovernanceSession::default();
        session
            .diff
            .open_block(0, "adr-1", &[], &key("doc", "R-1"), "action-1");
        store("s-episodes", &rd(), &session);
        assert_eq!(load("s-episodes", &rd()).diff, session.diff);
    }

    /// An override ends the open blocks of the rules it names, in both loops,
    /// and leaves an ADR open while another of its rules still blocks.
    #[test]
    fn test_an_override_ends_only_the_blocks_it_names() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();
        let (a, b, c) = (
            key("doc-1", "R-1"),
            key("doc-2", "R-1"),
            key("doc-3", "R-1"),
        );
        let mut session = GovernanceSession::default();
        session
            .plan
            .open_block(session.plan.rounds, "adr-a", &[], &a, "action-1");
        session
            .diff
            .open_block(session.diff.rounds, "adr-a", &[], &a, "action-1");
        session
            .diff
            .open_block(session.diff.rounds, "grp", &[], &b, "action-1");
        session
            .diff
            .open_block(session.diff.rounds, "grp", &[], &c, "action-1");
        store("s-over", &rd(), &session);

        let (gates, ended) = record_override_ending(
            "s-over",
            &rd(),
            &[a.clone(), b.clone()],
            None,
            None,
            OverrideSource::Terminal,
        );
        assert_eq!(gates.len(), 2);
        let ended: Vec<(ArtifactKind, &str, Resolution)> = ended
            .iter()
            .map(|(kind, e)| (*kind, e.adr_ref.as_str(), e.resolution))
            .collect();
        assert_eq!(
            ended,
            [
                (ArtifactKind::Plan, "adr-a", Resolution::Overridden),
                (ArtifactKind::Diff, "adr-a", Resolution::Overridden),
            ]
        );
        let stored = load("s-over", &rd());
        assert_eq!(stored.diff.episodes.keys().collect::<Vec<_>>(), ["grp"]);
    }

    /// The session's end ends every open block, and stores that only when
    /// asked to.
    #[test]
    fn test_the_end_ends_every_open_block() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = with_config_dir();
        let mut session = GovernanceSession::default();
        session
            .plan
            .open_block(0, "adr-a", &[], &key("doc", "R-1"), "action-1");
        store("s-end", &rd(), &session);

        let read_only = end_open_blocks("s-end", &rd(), false);
        assert_eq!(read_only.len(), 1);
        assert_eq!(read_only[0].1.resolution, Resolution::StillOpen);
        assert_eq!(load("s-end", &rd()).plan, session.plan);

        assert_eq!(end_open_blocks("s-end", &rd(), true), read_only);
        assert!(load("s-end", &rd()).plan.episodes.is_empty());
        assert!(end_open_blocks("s-end", &rd(), true).is_empty());
    }
}
