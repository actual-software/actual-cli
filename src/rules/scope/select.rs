//! The two-stage selector: which rule documents govern a plan, and why.
//!
//! # Design
//!
//! Stage 1 ([`super::index`]) is the whole answer whenever it can be. It is
//! deterministic, offline and sub-millisecond, and when it hands back no more
//! candidates than the caller may keep there is nothing left to decide. Stage 2
//! ([`super::rank`]) is asked only when the prefiltered set is still larger than
//! the cap — the one case where something has to be discarded and the lexical
//! score is not a good enough reason to discard it.
//!
//! That trigger is also the latency contract. A selector that always called a
//! model would be unusable inside a synchronous hook; one that never did would
//! keep failing on plans that paraphrase their domain. Calling only over the
//! surplus makes the model cost proportional to the ambiguity actually present.
//!
//! Every path out of here produces a usable answer with a reason attached to
//! each selection. No runner configured, the runner down, the runner returning
//! nonsense, the runner keeping nothing where no document covers a changed
//! file: each degrades to the stage-1 answer with the reason recorded in
//! [`Stage2`], and none of them is an error. Only a caller who cannot read the
//! rule set at all gets an `Err`.
//!
//! Reproducibility is a property of the parts that are ours. The candidate set,
//! the order it is presented in, the prompt bytes, and the ordering rule
//! applied to whatever comes back are all deterministic functions of the plan
//! and the rule set. The model is allowed to score the candidates; it is not
//! allowed to invent them, and it may reject them all only where covering
//! documents are judged anyway. The order they come back in is ours: verdict
//! tier, then score, then stage-1 order.

use serde::Serialize;

use super::index::{Match, Query, ScopeIndex};
use super::rank::{self, Candidate, RankedVerdict, Verdict};
use super::tally::FilterTally;
use crate::runner::structured::StructuredRunner;

/// How many candidates stage 1 hands to stage 2, by default.
///
/// Large enough that a rule stage 1 ranked poorly can still be promoted, small
/// enough that the prompt stays inside an interactive budget. Beyond about
/// thirty the ranker is reading more than it can weigh, and the tail is where
/// stage 1's own precision has already collapsed.
pub const DEFAULT_CANDIDATES: usize = 30;

/// Which stage put a rule in the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    /// Chosen by the deterministic index alone.
    Prefilter,
    /// Kept, and possibly promoted, by the runner-backed rank.
    Ranked,
    /// A document whose declared paths cover a changed file of a diff. It is
    /// kept without the candidate cap, the rank or the limit: a rule that
    /// names the file is the rule most worth judging, and nothing it competes
    /// with on words can outscore that.
    Covering,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Prefilter => "prefilter",
            Stage::Ranked => "ranked",
            Stage::Covering => "covering",
        }
    }
}

/// What became of stage 2 on this run.
///
/// Carried in the result rather than logged, because the difference between
/// "the ranker agreed with the prefilter" and "the ranker never ran" changes
/// how much the caller should trust the answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum Stage2 {
    /// The prefilter already fit inside the cap, so there was nothing to rank.
    NotNeeded { candidates: usize },
    /// The caller asked for stage 1 only.
    NotRequested,
    /// There was no plan prose to rank against. Stage 2 judges candidates
    /// against the plan, so a path-only query skips it rather than spend a
    /// model round trip on an empty prompt. Distinct from [`Self::NotRequested`]:
    /// the caller did not opt out; there was nothing to rank on.
    NoPlan,
    /// No runner is configured or available. The degraded path.
    Unavailable { reason: String },
    /// A runner was available and did not produce a usable rank.
    Failed { reason: String },
    /// The rank was applied. `unjudged` candidates were returned at their
    /// prefilter rank, below everything the ranker affirmed — so a selection
    /// under this status is not necessarily a fully judged one, and the counts
    /// are what say which.
    Applied {
        candidates: usize,
        governs: usize,
        related: usize,
        unrelated: usize,
        /// Candidates the ranker returned no usable verdict for. They keep
        /// their stage-1 standing, below everything the ranker affirmed.
        unjudged: usize,
    },
}

impl Stage2 {
    /// A one-line summary for a panel or a log.
    pub fn summary(&self) -> String {
        match self {
            Stage2::NotNeeded { candidates } => format!(
                "not needed — the prefilter returned {candidates} candidate(s), inside the cap"
            ),
            Stage2::NotRequested => "not requested".to_string(),
            Stage2::NoPlan => "no plan — no plan prose to rank against".to_string(),
            Stage2::Unavailable { reason } => format!("unavailable — {reason}"),
            Stage2::Failed { reason } => format!("failed — {reason}"),
            Stage2::Applied {
                candidates,
                governs,
                related,
                unrelated,
                unjudged,
            } => {
                // A rank that judged fewer candidates than it skipped is
                // mostly prefilter padding wearing a `ranked` label, and the
                // count alone is easy to read past. Say which it was.
                let judged = governs + related + unrelated;
                let verb = if *unjudged > judged {
                    "partly ranked"
                } else {
                    "ranked"
                };
                format!(
                    "{verb} {candidates} candidate(s): {governs} governs, {related} related, \
                     {unrelated} unrelated, {unjudged} unjudged (kept at prefilter rank)"
                )
            }
        }
    }

    /// True when a model actually shaped this answer.
    pub fn is_applied(&self) -> bool {
        matches!(self, Stage2::Applied { .. })
    }
}

/// One rule the selector returned, and the reason it did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SelectedRule {
    pub slug: String,
    pub relative_path: String,
    pub title: Option<String>,
    /// The stable decision id from a v2 header; omitted for a v1 document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adr_id: Option<String>,
    /// The decision this policy belongs to, from a v2 header; omitted for v1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_group_id: Option<String>,
    /// The root a v2 document's declared paths are relative to; omitted for a
    /// v1 document and for a v2 one that declares no paths.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// The stage-1 score. Kept even on a ranked result so the two orderings can
    /// be compared.
    pub score: f64,
    pub stage: Stage,
    /// For a covering document, the number of literal path segments of the
    /// declared glob that matched a changed file: the deeper it is, the
    /// narrower the scope. Zero for any other rule. Not part of the JSON form.
    #[serde(skip)]
    pub cover_depth: usize,
    /// For a covering document, the changed files its declared globs match.
    /// Empty for any other rule. Not part of the JSON form.
    #[serde(skip)]
    pub cover_files: Vec<String>,
    /// The ranker's verdict, absent when stage 2 did not run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<Verdict>,
    /// Why this rule was selected. Never empty.
    pub reason: String,
}

/// One stage-1 candidate, whether or not it was selected.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConsideredRule {
    pub slug: String,
    /// The stage-1 score.
    pub score: f64,
    /// The ranker's score, 0 to [`rank::MAX_SCORE`], when it scored this
    /// candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank_score: Option<u64>,
}

/// Covering rules a round could not judge: the window held fewer rules than
/// the documents whose declared paths cover a changed file stated. Empty when
/// every covering rule was judged.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UnjudgedCovering {
    /// How many covering rules were left out.
    pub rules: usize,
    /// The documents they belong to, each once, in the order they would be
    /// judged next.
    pub documents: Vec<String>,
}

impl UnjudgedCovering {
    pub fn is_empty(&self) -> bool {
        self.rules == 0
    }
}

/// A complete selection, and an account of how it was reached.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Selection {
    pub plan: String,
    pub paths: Vec<String>,
    pub indexed_documents: usize,
    pub limit: usize,
    pub selected: Vec<SelectedRule>,
    /// Every candidate stage 1 retrieved, in its order, with the ranker's
    /// score where there is one: what the limit and the cutoffs chose from,
    /// so another limit or cutoff can be tried on the same answer.
    pub considered: Vec<ConsideredRule>,
    pub stage2: Stage2,
    /// Set once the rules are gathered and the judge window is known; empty
    /// before that and omitted from the JSON then.
    #[serde(skip_serializing_if = "UnjudgedCovering::is_empty")]
    pub unjudged_covering: UnjudgedCovering,
}

/// The deterministic prefilter's output, before anything is discarded.
///
/// Held as its own type because the caller needs to know how many candidates
/// there were before deciding whether a model call is worth making.
#[derive(Debug, Clone)]
pub struct Prefiltered {
    plan: String,
    paths: Vec<String>,
    indexed_documents: usize,
    limit: usize,
    candidates: Vec<Match>,
    /// A diff's covering documents, which skip the cap, the rank and the limit.
    /// Empty for anything but a diff.
    covering: Vec<Match>,
    /// Per candidate, aligned with `candidates`: the document's verify globs
    /// and prose scope sentence, which stage 2 shows the ranker.
    evidence: Vec<(Vec<String>, Option<String>)>,
    /// Whether `plan` leaves out files of a large diff, so the rank can't see
    /// them.
    cut: bool,
    /// What stage 1 dropped before `candidates`, and why.
    tally: FilterTally,
}

/// Run stage 1.
///
/// `limit` is how many rules the caller may keep; `candidate_cap` is how many
/// the prefilter retrieves before anything is discarded. The cap is raised to
/// at least `limit`, because retrieving fewer candidates than the caller is
/// allowed to keep would throw away results for no reason.
pub fn prefilter(
    index: &ScopeIndex,
    query: &Query,
    limit: usize,
    candidate_cap: usize,
) -> Prefiltered {
    let cap = candidate_cap.max(limit);
    let (candidates, covering, tally) = if query.diff {
        // Only a document found by its words can be cut: one whose declared
        // paths cover a changed file is kept whatever its score.
        let (all, mut tally) = index.search_tallied(query, usize::MAX);
        let (covering, mut rest): (Vec<Match>, Vec<Match>) =
            all.into_iter().partition(Match::covers_changed_file);
        tally.capped += rest.len().saturating_sub(cap);
        rest.truncate(cap);
        (rest, covering, tally)
    } else {
        let (candidates, tally) = index.search_tallied(query, cap);
        (candidates, Vec::new(), tally)
    };
    let evidence = candidates
        .iter()
        .map(|hit| {
            index
                .documents
                .iter()
                // By path, not slug: two files can share a stem, and the first
                // would be picked for both.
                .find(|doc| doc.relative_path == hit.relative_path)
                .map(|doc| (doc.globs.clone(), doc.scope.clone()))
                .unwrap_or_default()
        })
        .collect();
    // The rank reads the text in one call: a diff larger than a part is cut to
    // one by leaving out its largest files, and names only the paths left, so
    // its prompt stays one part's size however many files the diff changes.
    let (plan, paths) = if query.diff {
        let cut = super::index::leave_out_largest(&query.text, |lens| {
            lens.iter().sum::<usize>() <= super::index::DIFF_PART_BYTES
        })
        .0;
        let paths = Query::for_diff(cut.clone()).all_paths();
        (cut, paths)
    } else {
        (query.text.clone(), query.all_paths())
    };
    Prefiltered {
        cut: plan.len() < query.text.len(),
        plan,
        paths,
        indexed_documents: index.len(),
        limit,
        candidates,
        covering,
        evidence,
        tally,
    }
}

impl Prefiltered {
    /// How many documents stage 1 found, covering ones included.
    pub fn len(&self) -> usize {
        self.candidates.len() + self.covering.len()
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty() && self.covering.is_empty()
    }

    /// How many of them cover a changed file of the diff.
    pub fn covering_len(&self) -> usize {
        self.covering.len()
    }

    /// True when there is more here than the caller may keep, which is the only
    /// condition under which stage 2 earns its latency.
    pub fn needs_rank(&self) -> bool {
        self.candidates.len() > self.limit
    }

    /// The candidates as the ranker sees them.
    pub fn candidates(&self) -> Vec<Candidate> {
        self.candidates
            .iter()
            .zip(&self.evidence)
            .map(|(hit, (globs, scope))| rank::candidate_from(hit, globs, scope.as_deref()))
            .collect()
    }

    pub fn plan(&self) -> &str {
        &self.plan
    }

    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// The account of `selection`, which must be one this candidate set
    /// produced: stage 1's drops, then the candidates stage 2 judged unrelated
    /// and those the limit cut. The selected files are left for the caller to
    /// count, since what keeps them is a later step's to say.
    pub fn tally(&self, selection: &Selection) -> FilterTally {
        let unrelated = match selection.stage2 {
            Stage2::Applied { unrelated, .. } => unrelated,
            _ => 0,
        };
        let mut tally = self.tally.clone();
        tally.unrelated = unrelated;
        // The covering documents are among `selected` but never competed for a
        // place, so they are not part of what the limit cut.
        tally.capped +=
            self.candidates.len() - unrelated - (selection.selected.len() - self.covering.len());
        tally
    }

    /// The stage-1 answer, with `stage2` recording why no rank shaped it.
    ///
    /// When the prefilter already fits inside the cap the caller's `stage2` is
    /// overridden with [`Stage2::NotNeeded`]: a run where no model was needed
    /// should not be reported as one where a model was missing.
    pub fn finish(&self, stage2: Stage2) -> Selection {
        let stage2 = if self.needs_rank() {
            stage2
        } else {
            Stage2::NotNeeded {
                candidates: self.candidates.len(),
            }
        };
        let selected = self
            .covering_selected()
            .into_iter()
            .chain(
                self.candidates
                    .iter()
                    .take(self.limit)
                    .map(|hit| SelectedRule {
                        slug: hit.slug.clone(),
                        relative_path: hit.relative_path.clone(),
                        title: hit.title.clone(),
                        adr_id: hit.adr_id.clone(),
                        candidate_group_id: hit.candidate_group_id.clone(),
                        root: hit.root.clone(),
                        score: hit.score,
                        stage: Stage::Prefilter,
                        cover_depth: 0,
                        cover_files: Vec::new(),
                        verdict: None,
                        reason: prefilter_reason(hit),
                    }),
            )
            .collect();
        self.selection(selected, stage2)
    }

    /// Stage 2 over this candidate set, when it is warranted.
    ///
    /// **This is the only place the stage-2 trigger is decided.** Every caller
    /// that has a runner goes through here — the `rules select` command,
    /// `rules eval --rank`, `plan-check` and `impl-check`, and [`select`] — so
    /// a measurement cannot report a
    /// number for a path the shipped command does not take. An earlier version
    /// had the gate in two of the three and the tests pointed at the third.
    ///
    /// Never fails: a runner that is down, slow or wrong produces the stage-1
    /// answer with the reason recorded, because a degraded selection is the
    /// acceptance criterion and an error is not.
    ///
    /// The rank gets [`rank::RANK_BUDGET`]; [`Self::rank_within`] takes another.
    pub async fn rank_with<R: StructuredRunner>(
        &self,
        runner: &R,
        model_override: Option<&str>,
        max_budget_usd: Option<f64>,
    ) -> Selection {
        self.rank_within(runner, model_override, max_budget_usd, rank::RANK_BUDGET)
            .await
    }

    /// [`Self::rank_with`] with a deadline of `budget` on the rank: the gates'
    /// hooks pass [`rank::GATE_RANK_BUDGET`]. A rank that misses it falls back
    /// to the prefilter like any other failure.
    pub async fn rank_within<R: StructuredRunner>(
        &self,
        runner: &R,
        model_override: Option<&str>,
        max_budget_usd: Option<f64>,
        budget: std::time::Duration,
    ) -> Selection {
        if !self.needs_rank() {
            // `finish` rewrites this to `NotNeeded`, which is the honest
            // status: no model was wanted, rather than none being available.
            return self.finish(Stage2::NotRequested);
        }
        if self.plan().trim().is_empty() {
            // A path-only query has no prose for the ranker to judge
            // candidates against, so the call would spend a model round trip
            // ranking on nothing. This belongs here rather than only in the
            // command, so `rules eval --rank` measures the path the command
            // takes instead of a ranked answer `rules select --file` never
            // returns.
            return self.finish(Stage2::NoPlan);
        }
        match rank::rank(
            runner,
            self.plan(),
            self.paths(),
            &self.candidates(),
            model_override,
            max_budget_usd,
            budget,
        )
        .await
        {
            Ok(verdicts) if self.may_reject_all() || rank::keeps_any(&verdicts) => {
                self.apply(&verdicts)
            }
            Ok(_) => self.fall_back(&crate::error::ActualError::RuleRankInvalid(
                rank::RankError::NothingKept.to_string(),
            )),
            Err(e) => {
                tracing::debug!("stage-2 rank failed: {e}");
                self.fall_back(&e.without_output())
            }
        }
    }

    /// Whether a rank that keeps no candidate is an answer: covering documents
    /// are judged anyway, and the rank read the whole diff.
    fn may_reject_all(&self) -> bool {
        !self.covering.is_empty() && !self.cut
    }

    /// The stage-1 answer, for a rank that could not be used because of `e`.
    fn fall_back(&self, e: &dyn std::fmt::Display) -> Selection {
        tracing::warn!("stage-2 rank failed: {e}");
        self.finish(Stage2::Failed {
            reason: e.to_string(),
        })
    }

    /// Apply `verdicts` to the candidate set.
    ///
    /// The ranker scores; this function orders. A candidate judged
    /// `unrelated` is dropped, the rest go highest score first (so one judged
    /// `governs` still outranks one judged `related`), and one the ranker did
    /// not judge falls below all of them. Ties keep the deterministic stage-1
    /// order, so the same verdicts always produce the same list.
    ///
    /// Score order rather than stage-1 order within each verdict: when
    /// `--limit` cuts the list, a rule scored 9 should not lose its place to
    /// one scored 7 that stage 1 happened to rank higher. Over 25 labelled
    /// pull requests it put 0.2 to 1.4 points more of the governing rules in
    /// front of the gates' judge at the same limit.
    pub fn apply(&self, verdicts: &[RankedVerdict]) -> Selection {
        let verdict_for = |slug: &str| verdicts.iter().find(|v| v.slug == slug);

        // (tier, score descending, stage-1 position): the sort key.
        let mut kept: Vec<(u8, std::cmp::Reverse<u64>, usize, SelectedRule)> = Vec::new();
        let (mut governs, mut related, mut unrelated, mut unjudged) = (0, 0, 0, 0);

        for (position, hit) in self.candidates.iter().enumerate() {
            let judged = verdict_for(&hit.slug);
            let (tier, verdict) = match judged.map(|v| v.verdict) {
                Some(Verdict::Governs) => {
                    governs += 1;
                    (0u8, Some(Verdict::Governs))
                }
                Some(Verdict::Related) => {
                    related += 1;
                    (1, Some(Verdict::Related))
                }
                Some(Verdict::Unrelated) => {
                    unrelated += 1;
                    continue;
                }
                None => {
                    unjudged += 1;
                    (2, None)
                }
            };
            // The ranker writes only a score, so every rule's reason is the
            // stage-1 evidence for it.
            let reason = prefilter_reason(hit);
            let score = std::cmp::Reverse(judged.map_or(0, |v| v.score));
            kept.push((
                tier,
                score,
                position,
                SelectedRule {
                    slug: hit.slug.clone(),
                    relative_path: hit.relative_path.clone(),
                    title: hit.title.clone(),
                    adr_id: hit.adr_id.clone(),
                    candidate_group_id: hit.candidate_group_id.clone(),
                    root: hit.root.clone(),
                    score: hit.score,
                    stage: if verdict.is_some() {
                        Stage::Ranked
                    } else {
                        Stage::Prefilter
                    },
                    cover_depth: 0,
                    cover_files: Vec::new(),
                    verdict,
                    reason,
                },
            ));
        }

        // Governs is 7 and up and related 3 to 6, so score order alone would
        // keep the tiers apart; the tier stays in the key so an unjudged
        // candidate (no score) sorts last however the scores fall.
        kept.sort_by_key(|(tier, score, position, _)| (*tier, *score, *position));
        let selected: Vec<SelectedRule> = self
            .covering_selected()
            .into_iter()
            .chain(
                kept.into_iter()
                    .take(self.limit)
                    .map(|(_, _, _, rule)| rule),
            )
            .collect();

        self.selection_scored(
            selected,
            verdicts,
            Stage2::Applied {
                candidates: self.candidates.len(),
                governs,
                related,
                unrelated,
                unjudged,
            },
        )
    }

    /// The covering documents as selected rules, in stage-1 order.
    fn covering_selected(&self) -> Vec<SelectedRule> {
        self.covering
            .iter()
            .map(|hit| SelectedRule {
                slug: hit.slug.clone(),
                relative_path: hit.relative_path.clone(),
                title: hit.title.clone(),
                adr_id: hit.adr_id.clone(),
                candidate_group_id: hit.candidate_group_id.clone(),
                root: hit.root.clone(),
                score: hit.score,
                stage: Stage::Covering,
                cover_depth: hit
                    .matched_globs
                    .iter()
                    .filter(|glob| glob.is_cover())
                    .map(|glob| glob.segments)
                    .max()
                    .unwrap_or(0),
                cover_files: hit.covered_files(),
                verdict: None,
                reason: prefilter_reason(hit),
            })
            .collect()
    }

    fn selection(&self, selected: Vec<SelectedRule>, stage2: Stage2) -> Selection {
        self.selection_scored(selected, &[], stage2)
    }

    fn selection_scored(
        &self,
        selected: Vec<SelectedRule>,
        verdicts: &[RankedVerdict],
        stage2: Stage2,
    ) -> Selection {
        let considered = self
            .covering
            .iter()
            .chain(self.candidates.iter())
            .map(|hit| ConsideredRule {
                slug: hit.slug.clone(),
                score: hit.score,
                rank_score: verdicts
                    .iter()
                    .find(|v| v.slug == hit.slug)
                    .map(|v| v.score),
            })
            .collect();
        Selection {
            plan: self.plan.clone(),
            paths: self.paths.clone(),
            indexed_documents: self.indexed_documents,
            limit: self.limit,
            selected,
            considered,
            stage2,
            unjudged_covering: UnjudgedCovering::default(),
        }
    }
}

/// Both stages, for a caller that has no reason to hold the prefilter.
///
/// A convenience wrapper over [`prefilter`] and [`Prefiltered::rank_with`],
/// which is where the behaviour lives. A caller that needs the candidate count
/// before deciding anything — every CLI path does, to resolve a runner only
/// when one will be used — should call those two directly.
pub async fn select<R: StructuredRunner>(
    index: &ScopeIndex,
    query: &Query,
    limit: usize,
    candidate_cap: usize,
    runner: &R,
    model_override: Option<&str>,
    max_budget_usd: Option<f64>,
) -> Selection {
    prefilter(index, query, limit, candidate_cap)
        .rank_with(runner, model_override, max_budget_usd)
        .await
}

/// Terms named in a reason line. Past a handful they stop being evidence and
/// start being the query echoed back.
const MAX_REASON_TERMS: usize = 4;

/// The deterministic reason a rule was prefiltered, in words.
///
/// Built from the index's own attribution rather than restated, so the reason
/// printed without `--explain` and the evidence printed with it can never
/// disagree. It is what makes the degraded path an answer rather than a bare
/// list: even with no runner in sight, every selection says why.
pub fn prefilter_reason(hit: &Match) -> String {
    let mut parts: Vec<String> = Vec::new();

    if let Some(glob) = hit.matched_globs.first() {
        parts.push(format!(
            "verify path `{}` {} `{}`",
            glob.glob,
            if glob.exact { "matches" } else { "contains" },
            glob.query_path
        ));
    }

    let fields: Vec<&str> = hit
        .contributions
        .iter()
        .filter(|c| !c.matched.is_empty())
        .map(|c| c.field.as_str())
        .take(2)
        .collect();
    let mut terms: Vec<&str> = Vec::new();
    for contribution in &hit.contributions {
        for term in &contribution.matched {
            if terms.len() < MAX_REASON_TERMS && !terms.contains(&term.as_str()) {
                terms.push(term);
            }
        }
    }
    if !terms.is_empty() {
        parts.push(format!(
            "{} {} on {}",
            fields.join(" and "),
            if fields.len() == 1 {
                "matches"
            } else {
                "match"
            },
            terms.join(", ")
        ));
    }

    if parts.is_empty()
        && hit
            .contributions
            .iter()
            .any(|c| c.field == crate::rules::scope::index::Field::Path)
    {
        return "governs the whole repository".to_string();
    }
    if parts.is_empty() {
        return "ranked by the scope index; no single signal carried it".to_string();
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::rules::scope::index::{Field, FieldContribution, GlobMatch};
    use crate::rules::{load_rule_set, rules_dir};

    use tempfile::{tempdir, TempDir};

    const OAUTH: &str = "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n\n### Verify\n\n```bash\ngrep -r \"jwt.sign\" services/auth/oauth/ --include=\"*.ts\"\n```\n";
    const REVOCATION: &str = "# Check Revocation: Token Verification\n\nThese rules are ALWAYS ACTIVE for OAuth token verification.\n\n### Rules\n\n- **R-B-001** MUST: check revocation.\n";
    const EXPIRY: &str = "# Bound Expiration: Token Lifetime\n\nThese rules are ALWAYS ACTIVE for OAuth token expiration.\n\n### Rules\n\n- **R-C-001** MUST: bound expiry.\n";
    const TERRAFORM: &str = "# Pin Providers: Terraform\n\nThese rules are ALWAYS ACTIVE for Terraform configuration in `infra/terraform/`.\n\n### Rules\n\n- **R-D-001** MUST: pin providers.\n";

    fn corpus() -> (TempDir, ScopeIndex) {
        let root = tempdir().unwrap();
        let dir = rules_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for (name, body) in [
            ("cross-cutting-token-signing-1c57.md", OAUTH),
            ("cross-cutting-token-revocation-963a.md", REVOCATION),
            ("cross-cutting-token-expiry-b555.md", EXPIRY),
            ("cross-cutting-terraform-c340.md", TERRAFORM),
        ] {
            std::fs::write(dir.join(name), body).unwrap();
        }
        let report = load_rule_set(root.path()).unwrap();
        let index = ScopeIndex::build(&report, root.path(), "test".to_string());
        (root, index)
    }

    /// A v2 rule file declaring `paths`, or with none, a v1 file with no path
    /// at all, found only by its words. (A v2 header with no paths governs its
    /// whole root, so it would cover every diff.)
    fn v2_file(slug: &str, word: &str, paths: &[&str]) -> String {
        let body = format!(
            "# {word} {slug}: Rules\n\nScope: applies to {word}.\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n"
        );
        if paths.is_empty() {
            return body;
        }
        let list: String = paths.iter().map(|p| format!("      - \"{p}\"\n")).collect();
        format!(
            "---\nversion: 2\nname: {slug}\nmetadata:\n  actual:\n    adr_id: id-{slug}\n  scope:\n    root: .\n    paths:\n{list}---\n\n{body}"
        )
    }

    fn index_of_files(files: &[(String, String)]) -> (TempDir, ScopeIndex) {
        let root = tempdir().unwrap();
        let dir = rules_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for (slug, body) in files {
            std::fs::write(dir.join(format!("{slug}.md")), body).unwrap();
        }
        let report = load_rule_set(root.path()).unwrap();
        let index = ScopeIndex::build(&report, root.path(), "test".to_string());
        (root, index)
    }

    fn diff_of(path: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\nindex 0000000..1111111\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+signing keys rotate\n"
        )
    }

    /// The rank reads a diff larger than one judge call cut to one, largest
    /// files left out, and is still told every changed path.
    #[test]
    fn test_the_rank_reads_a_large_diff_cut_to_one_part() {
        use crate::rules::scope::DIFF_PART_BYTES;
        let (_root, index) = index_of_files(&[("words".into(), v2_file("words", "signing", &[]))]);
        let big = |path: &str, len: usize| format!("{}+{}\n", diff_of(path), "x".repeat(len));
        let diff = format!(
            "{}{}{}",
            big("src/a.ts", 100 * 1024),
            big("src/huge.ts", 150 * 1024),
            diff_of("src/small.ts")
        );
        let prefiltered = prefilter(&index, &Query::for_diff(diff.clone()), 1, 10);
        assert_eq!(
            prefiltered.plan(),
            format!("{}{}", big("src/a.ts", 100 * 1024), diff_of("src/small.ts"))
        );
        assert!(prefiltered.plan().len() <= DIFF_PART_BYTES);
        assert_eq!(prefiltered.paths(), ["src/a.ts", "src/small.ts"]);
        // A diff that fits is read whole.
        let small = diff_of("src/small.ts");
        assert_eq!(
            prefilter(&index, &Query::for_diff(small.clone()), 1, 10).plan(),
            small
        );
    }

    /// 69fc's case: many decisions tie on path, and the candidate cap, the
    /// limit and the rank each used to cut some of them. A diff's covering
    /// documents all survive; a document found only by its words is still cut.
    #[test]
    fn test_covering_documents_skip_the_candidate_cap_and_the_limit() {
        let mut files: Vec<(String, String)> = (0..16)
            .map(|n| {
                (
                    format!("covering-{n:02}"),
                    v2_file(&format!("covering-{n:02}"), "coverage", &["src/**"]),
                )
            })
            .collect();
        files.extend((0..3).map(|n| {
            (
                format!("words-{n}"),
                v2_file(&format!("words-{n}"), "signing", &[]),
            )
        }));
        let (_root, index) = index_of_files(&files);

        let prefiltered = prefilter(&index, &Query::for_diff(diff_of("src/x.ts")), 2, 2);
        assert_eq!(prefiltered.covering_len(), 16);
        assert_eq!(
            prefiltered.len(),
            16 + 2,
            "two words-only documents fit the cap"
        );
        assert!(
            !prefiltered.needs_rank(),
            "two candidates fit a limit of two"
        );

        let selection = prefiltered.finish(Stage2::NotRequested);
        let covering: Vec<_> = selection
            .selected
            .iter()
            .filter(|rule| rule.stage == Stage::Covering)
            .collect();
        assert_eq!(covering.len(), 16);
        assert!(covering
            .iter()
            .all(|rule| rule.slug.starts_with("covering-")));
        assert_eq!(selection.selected.len(), 18);

        let tally = prefiltered.tally(&selection);
        assert_eq!(
            tally.capped, 1,
            "one words-only document was cut by the cap"
        );
    }

    /// A rank keeps every covering document and judges only the rest.
    #[tokio::test]
    async fn test_a_rank_never_drops_or_sees_a_covering_document() {
        let mut files: Vec<(String, String)> = (0..4)
            .map(|n| {
                (
                    format!("covering-{n}"),
                    v2_file(&format!("covering-{n}"), "coverage", &["src/**"]),
                )
            })
            .collect();
        files.extend((0..3).map(|n| {
            (
                format!("words-{n}"),
                v2_file(&format!("words-{n}"), "signing", &[]),
            )
        }));
        let (_root, index) = index_of_files(&files);
        let prefiltered = prefilter(&index, &Query::for_diff(diff_of("src/x.ts")), 1, 30);
        assert!(
            prefiltered.needs_rank(),
            "three candidates over a limit of one"
        );

        let runner = FakeRunner::ok(serde_json::json!({"scores": []}));
        let selection = prefiltered.rank_with(&runner, None, None).await;
        let kinds: Vec<Stage> = selection.selected.iter().map(|rule| rule.stage).collect();
        assert_eq!(
            kinds
                .iter()
                .filter(|stage| **stage == Stage::Covering)
                .count(),
            4
        );
        let seen = runner.seen.lock().unwrap().clone().unwrap_or_default();
        assert!(
            !seen.contains("covering-"),
            "the rank prompt names no covering rule"
        );
    }

    /// One covering document and three found by words, over a limit of one.
    fn one_covering_and_three_by_words() -> (TempDir, ScopeIndex) {
        let mut files = vec![(
            "covering".to_string(),
            v2_file("covering", "coverage", &["src/**"]),
        )];
        files.extend((0..3).map(|n| {
            (
                format!("words-{n}"),
                v2_file(&format!("words-{n}"), "signing", &[]),
            )
        }));
        index_of_files(&files)
    }

    /// A ranker that scores every candidate of a diff unrelated has answered:
    /// the judge gets the covering documents and none of the rest.
    #[tokio::test]
    async fn test_a_diff_rank_that_finds_nothing_related_keeps_the_covering_only() {
        let (_root, index) = one_covering_and_three_by_words();
        let query = Query::for_diff(diff_of("src/x.ts"));
        let runner = FakeRunner::ok(serde_json::json!({"scores": {"1": 2, "2": 0, "3": 0}}));
        let selection = prefilter(&index, &query, 1, 30)
            .rank_with(&runner, None, None)
            .await;
        let kept: Vec<&str> = selection.selected.iter().map(|r| r.slug.as_str()).collect();
        assert_eq!(kept, ["covering"]);
        assert_eq!(
            selection.stage2,
            Stage2::Applied {
                candidates: 3,
                governs: 0,
                related: 0,
                unrelated: 3,
                unjudged: 0
            }
        );
    }

    /// An answer that leaves a candidate out, or gives it a score that can't
    /// be read, may have missed the rule that governs: it stays a failure.
    #[tokio::test]
    async fn test_a_diff_rank_that_scores_only_some_falls_back() {
        let (_root, index) = one_covering_and_three_by_words();
        let query = Query::for_diff(diff_of("src/x.ts"));
        for scores in [
            serde_json::json!({}),
            serde_json::json!({"1": 0, "2": 0}),
            serde_json::json!({"1": 0, "2": 0, "3": 10}),
            serde_json::json!({"1": 0, "2": 0, "3": null}),
        ] {
            let runner = FakeRunner::ok(serde_json::json!({ "scores": scores }));
            let selection = prefilter(&index, &query, 1, 30)
                .rank_with(&runner, None, None)
                .await;
            assert!(
                matches!(selection.stage2, Stage2::Failed { .. }),
                "{scores}"
            );
            assert_eq!(selection.selected.len(), 2, "{scores}");
        }
    }

    /// The rank never saw the files left out of a large diff, so it can't have
    /// rejected the documents found by their words.
    #[tokio::test]
    async fn test_a_rank_of_a_cut_diff_that_finds_nothing_related_falls_back() {
        let (_root, index) = one_covering_and_three_by_words();
        let big = |path: &str| format!("{}+{}\n", diff_of(path), "x".repeat(100 * 1024));
        let diff = [diff_of("src/x.ts"), big("docs/a.ts"), big("docs/b.ts")].concat();
        let query = Query::for_diff(diff);
        let runner = FakeRunner::ok(serde_json::json!({"scores": {"1": 0, "2": 0, "3": 0}}));
        let selection = prefilter(&index, &query, 1, 30)
            .rank_with(&runner, None, None)
            .await;
        assert!(matches!(selection.stage2, Stage2::Failed { .. }));
        assert_eq!(selection.selected.len(), 2);
    }

    /// With no covering document, a rank that finds nothing related would
    /// leave the judge nothing, so it still falls back: a diff and a plan.
    #[tokio::test]
    async fn test_a_rank_that_finds_nothing_related_falls_back_without_covering() {
        let (_root, index) = one_covering_and_three_by_words();
        let diff = diff_of("docs/x.ts");
        for query in [Query::for_diff(diff), Query::new("rotate the signing keys")] {
            let prefiltered = prefilter(&index, &query, 1, 30);
            assert_eq!(prefiltered.covering_len(), 0);
            let runner = FakeRunner::ok(serde_json::json!({"scores": {"1": 0, "2": 0, "3": 0}}));
            let selection = prefiltered.rank_with(&runner, None, None).await;
            let Stage2::Failed { reason } = &selection.stage2 else {
                panic!("{:?}", selection.stage2);
            };
            assert!(reason.contains("kept none"), "{reason}");
            assert_eq!(selection.selected.len(), 1);
        }
    }

    /// Stage names read as text.
    #[test]
    fn test_the_covering_stage_reads_as_covering() {
        assert_eq!(Stage::Covering.as_str(), "covering");
    }

    fn token_query() -> Query {
        Query::new("Rotate OAuth tokens and check revocation on verification")
    }

    /// A runner that answers with a fixed value, or fails.
    struct FakeRunner {
        answer: Result<serde_json::Value, &'static str>,
        /// The prompt it was handed, for asserting stage 2 was reached at all.
        seen: std::sync::Mutex<Option<String>>,
    }

    impl FakeRunner {
        fn ok(answer: serde_json::Value) -> Self {
            Self {
                answer: Ok(answer),
                seen: std::sync::Mutex::new(None),
            }
        }

        fn failing() -> Self {
            Self {
                answer: Err("runner is down"),
                seen: std::sync::Mutex::new(None),
            }
        }

        fn was_called(&self) -> bool {
            self.seen.lock().unwrap().is_some()
        }
    }

    impl StructuredRunner for FakeRunner {
        async fn run_structured_json(
            &self,
            prompt: &str,
            _schema: &str,
            _model_override: Option<&str>,
            _max_budget_usd: Option<f64>,
            _tuning: crate::runner::structured::Tuning,
        ) -> Result<serde_json::Value, crate::error::ActualError> {
            *self.seen.lock().unwrap() = Some(prompt.to_string());
            self.answer
                .clone()
                .map_err(|message| crate::error::ActualError::RunnerFailed {
                    message: message.to_string(),
                    stderr: String::new(),
                })
        }
    }

    /// A ranker's `{"scores": …}` answer giving each named candidate the
    /// score for `verdict`, keyed by its number among `candidates`.
    fn scores(candidates: &[Candidate], entries: &[(&str, &str)]) -> serde_json::Value {
        let scores: serde_json::Map<String, serde_json::Value> = entries
            .iter()
            .map(|(slug, verdict)| {
                let number = candidates.iter().position(|c| c.slug == *slug).unwrap() + 1;
                let score = match *verdict {
                    "governs" => rank::MAX_SCORE,
                    "related" => rank::RELATED_AT,
                    _ => 0,
                };
                (number.to_string(), score.into())
            })
            .collect();
        serde_json::json!({ "scores": scores })
    }

    // ── stage 1 ─────────────────────────────────────────────────────────

    #[test]
    fn test_prefilter_retrieves_at_least_the_cap() {
        let (_root, index) = corpus();
        // A candidate cap below the limit would discard results the caller is
        // allowed to keep, so it is raised to the limit.
        let prefiltered = prefilter(&index, &token_query(), 3, 1);
        assert!(prefiltered.len() >= 3);
    }

    #[test]
    fn test_prefilter_answer_carries_a_reason_for_every_selection() {
        let (_root, index) = corpus();
        let selection = prefilter(&index, &token_query(), 2, 10).finish(Stage2::NotRequested);
        assert_eq!(selection.selected.len(), 2);
        for rule in &selection.selected {
            assert!(!rule.reason.is_empty(), "{} has no reason", rule.slug);
            assert_eq!(rule.stage, Stage::Prefilter);
            assert!(rule.verdict.is_none());
        }
    }

    #[test]
    fn test_prefilter_is_reproducible_for_the_same_plan_and_rule_set() {
        let (_root, index) = corpus();
        let first = prefilter(&index, &token_query(), 3, 10).finish(Stage2::NotRequested);
        let second = prefilter(&index, &token_query(), 3, 10).finish(Stage2::NotRequested);
        assert_eq!(first, second);
    }

    /// A prefilter that already fits inside the cap has nothing for stage 2 to
    /// do, and must not be reported as one where a runner was missing.
    #[test]
    fn test_finish_reports_not_needed_when_the_prefilter_fits_the_cap() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 50, 50);
        assert!(!prefiltered.needs_rank());
        let selection = prefiltered.finish(Stage2::Unavailable {
            reason: "no runner".to_string(),
        });
        assert!(matches!(selection.stage2, Stage2::NotNeeded { .. }));
        assert!(selection.stage2.summary().contains("not needed"));
        assert!(!selection.stage2.is_applied());
    }

    #[test]
    fn test_finish_keeps_the_caller_status_when_a_rank_was_warranted() {
        let (_root, index) = corpus();
        let selection = prefilter(&index, &token_query(), 1, 10).finish(Stage2::Unavailable {
            reason: "no runner configured".to_string(),
        });
        assert_eq!(
            selection.stage2,
            Stage2::Unavailable {
                reason: "no runner configured".to_string()
            }
        );
        assert!(selection.stage2.summary().contains("no runner configured"));
    }

    #[test]
    fn test_prefiltered_is_empty_for_a_plan_matching_nothing() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &Query::new("zzzz"), 5, 10);
        assert!(prefiltered.is_empty());
        assert!(!prefiltered.needs_rank());
        assert!(prefiltered.candidates().is_empty());
    }

    // ── stage 2 ─────────────────────────────────────────────────────────

    /// The point of the rank: a candidate below the cap is promoted past one
    /// above it that the ranker rejected.
    #[test]
    fn test_apply_promotes_a_governing_rule_past_a_rejected_one() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 1, 10);
        let first = prefiltered.candidates()[0].slug.clone();
        let second = prefiltered.candidates()[1].slug.clone();

        let parsed = rank::parse_verdicts(
            &scores(
                &prefiltered.candidates(),
                &[(&first, "unrelated"), (&second, "governs")],
            ),
            &prefiltered.candidates(),
        )
        .unwrap();

        let selection = prefiltered.apply(&parsed);
        assert_eq!(selection.selected.len(), 1);
        assert_eq!(selection.selected[0].slug, second);
        assert_eq!(selection.selected[0].verdict, Some(Verdict::Governs));
        assert_eq!(selection.selected[0].stage, Stage::Ranked);
        // The ranker writes no reason, so the promoted rule carries stage 1's.
        assert_eq!(
            selection.selected[0].reason,
            prefilter_reason(&prefiltered.candidates[1])
        );
    }

    #[test]
    fn test_apply_orders_governs_then_related_then_unjudged() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 10, 10);
        let slugs: Vec<String> = prefiltered
            .candidates()
            .iter()
            .map(|c| c.slug.clone())
            .collect();
        assert!(slugs.len() >= 3, "corpus should offer three candidates");

        // The first candidate is demoted to `related`, the second promoted to
        // `governs`, and the third left unjudged.
        let parsed = rank::parse_verdicts(
            &scores(
                &prefiltered.candidates(),
                &[(&slugs[0], "related"), (&slugs[1], "governs")],
            ),
            &prefiltered.candidates(),
        )
        .unwrap();

        let selection = prefiltered.apply(&parsed);
        assert_eq!(selection.selected[0].slug, slugs[1]);
        assert_eq!(selection.selected[1].slug, slugs[0]);
        assert_eq!(selection.selected[2].verdict, None);
        assert_eq!(selection.selected[2].stage, Stage::Prefilter);
        // An unjudged candidate still carries the stage-1 reason.
        assert!(!selection.selected[2].reason.is_empty());
    }

    /// Among equal scores the deterministic stage-1 order is preserved, which
    /// is what keeps the answer stable when the ranker judges everything alike.
    #[test]
    fn test_apply_preserves_stage_one_order_inside_a_verdict() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 10, 10);
        let slugs: Vec<String> = prefiltered
            .candidates()
            .iter()
            .map(|c| c.slug.clone())
            .collect();
        let entries: Vec<(&str, &str)> = slugs
            .iter()
            .map(|slug| (slug.as_str(), "governs"))
            .collect();
        let parsed = rank::parse_verdicts(
            &scores(&prefiltered.candidates(), &entries),
            &prefiltered.candidates(),
        )
        .unwrap();

        let selection = prefiltered.apply(&parsed);
        let got: Vec<String> = selection.selected.iter().map(|r| r.slug.clone()).collect();
        assert_eq!(got, slugs);
    }

    /// A higher score goes first, even inside one verdict, so a cut by
    /// `--limit` keeps the rules the ranker is surest of.
    #[test]
    fn test_apply_puts_the_higher_score_first_inside_a_verdict() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 2, 10);
        let slugs: Vec<String> = prefiltered
            .candidates()
            .iter()
            .map(|c| c.slug.clone())
            .collect();
        assert!(slugs.len() >= 3, "corpus should offer three candidates");
        let numbered = |slug: &str| {
            prefiltered
                .candidates()
                .iter()
                .position(|c| c.slug == slug)
                .unwrap()
                + 1
        };
        // Stage 1's first is a 7 (governs), its second a 4 (related) and its
        // third a 9 (governs): the 9 goes first, then the 7, and the limit of
        // two cuts the related rule.
        let answer = serde_json::json!({ "scores": {
            numbered(&slugs[0]).to_string(): rank::GOVERNS_AT,
            numbered(&slugs[1]).to_string(): rank::RELATED_AT + 1,
            numbered(&slugs[2]).to_string(): rank::MAX_SCORE,
        }});
        let parsed = rank::parse_verdicts(&answer, &prefiltered.candidates()).unwrap();

        let selection = prefiltered.apply(&parsed);
        let got: Vec<&str> = selection.selected.iter().map(|r| r.slug.as_str()).collect();
        assert_eq!(got, vec![slugs[2].as_str(), slugs[0].as_str()]);
    }

    #[test]
    fn test_apply_counts_every_verdict_and_the_unjudged() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 10, 10);
        let slugs: Vec<String> = prefiltered
            .candidates()
            .iter()
            .map(|c| c.slug.clone())
            .collect();
        let parsed = rank::parse_verdicts(
            &scores(
                &prefiltered.candidates(),
                &[
                    (&slugs[0], "governs"),
                    (&slugs[1], "related"),
                    (&slugs[2], "unrelated"),
                ],
            ),
            &prefiltered.candidates(),
        )
        .unwrap();

        let selection = prefiltered.apply(&parsed);
        #[rustfmt::skip]
        let Stage2::Applied { governs, related, unrelated, unjudged, candidates } = selection.stage2 else { unreachable!("expected an applied rank") };
        assert_eq!((governs, related, unrelated), (1, 1, 1));
        assert_eq!(unjudged, slugs.len() - 3);
        assert_eq!(candidates, slugs.len());
        assert!(selection.stage2.is_applied());
        assert!(selection.stage2.summary().contains("1 governs"));
    }

    /// Every selected rule has a reason, ranked or not, and it is the
    /// stage-1 evidence: the ranker writes only scores.
    #[test]
    fn test_apply_gives_every_rule_the_stage_one_reason() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 10, 10);
        let slug = prefiltered.candidates()[0].slug.clone();
        let parsed = rank::parse_verdicts(
            &scores(&prefiltered.candidates(), &[(&slug, "governs")]),
            &prefiltered.candidates(),
        )
        .unwrap();
        let selection = prefiltered.apply(&parsed);
        for (rule, hit) in selection.selected.iter().zip(&prefiltered.candidates) {
            assert_eq!(rule.reason, prefilter_reason(hit), "{}", rule.slug);
        }
        assert!(selection.selected[0].reason.contains(" on "));
    }

    /// Every stage-1 candidate is listed, in stage-1 order, with the score the
    /// ranker gave it — the dropped and the capped too, so another limit or
    /// cutoff can be tried on the same answer.
    #[test]
    fn test_apply_lists_every_candidate_with_its_rank_score() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 1, 10);
        let candidates = prefiltered.candidates();
        assert!(candidates.len() >= 3, "{}", candidates.len());
        let (first, second) = (candidates[0].slug.clone(), candidates[1].slug.clone());
        let parsed = rank::parse_verdicts(
            &scores(&candidates, &[(&first, "unrelated"), (&second, "governs")]),
            &candidates,
        )
        .unwrap();
        let selection = prefiltered.apply(&parsed);

        assert_eq!(selection.selected.len(), 1);
        let slugs: Vec<&str> = selection
            .considered
            .iter()
            .map(|c| c.slug.as_str())
            .collect();
        let expected: Vec<&str> = candidates.iter().map(|c| c.slug.as_str()).collect();
        assert_eq!(slugs, expected);
        assert_eq!(selection.considered[0].rank_score, Some(0));
        assert_eq!(selection.considered[1].rank_score, Some(rank::MAX_SCORE));
        assert_eq!(selection.considered[2].rank_score, None);
        assert_eq!(
            selection.considered[0].score,
            prefiltered.candidates[0].score
        );
    }

    /// Without a rank the candidates are still listed, with no rank score.
    #[test]
    fn test_finish_lists_the_candidates_without_rank_scores() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 1, 10);
        let selection = prefiltered.finish(Stage2::NotRequested);
        assert_eq!(selection.considered.len(), prefiltered.len());
        assert!(selection.considered.iter().all(|c| c.rank_score.is_none()));
    }

    // ── the two stages together ─────────────────────────────────────────

    #[tokio::test]
    async fn test_select_skips_the_runner_when_the_prefilter_fits_the_cap() {
        let (_root, index) = corpus();
        let runner = FakeRunner::ok(serde_json::json!({}));
        let selection = select(&index, &token_query(), 50, 50, &runner, None, None).await;
        assert!(
            !runner.was_called(),
            "stage 2 must not run without a surplus"
        );
        assert!(matches!(selection.stage2, Stage2::NotNeeded { .. }));
    }

    /// The gate belongs to `rank_with`, not to `select`. Asserting it here is
    /// what makes it true for every caller: `rules select` and
    /// `rules eval --rank` both reach stage 2 through this method, and an
    /// earlier version that gated in `select` alone left the eval path
    /// ungated while this file's tests still passed.
    #[tokio::test]
    async fn test_rank_with_skips_the_runner_when_the_prefilter_fits_the_cap() {
        let (_root, index) = corpus();
        let runner = FakeRunner::ok(serde_json::json!({}));
        let prefiltered = prefilter(&index, &token_query(), 50, 50);
        assert!(!prefiltered.needs_rank());

        let selection = prefiltered.rank_with(&runner, None, None).await;
        assert!(
            !runner.was_called(),
            "stage 2 must not run without a surplus"
        );
        assert!(matches!(selection.stage2, Stage2::NotNeeded { .. }));
        // And the answer is the whole prefilter, untrimmed — an ungated rank
        // would have dropped whatever it judged `unrelated`.
        assert_eq!(selection.selected.len(), prefiltered.len());
    }

    #[tokio::test]
    async fn test_rank_with_calls_the_runner_when_there_is_a_surplus() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 1, DEFAULT_CANDIDATES);
        assert!(prefiltered.needs_rank());
        let slug = prefiltered.candidates()[1].slug.clone();
        let runner = FakeRunner::ok(scores(&prefiltered.candidates(), &[(&slug, "governs")]));

        let selection = prefiltered.rank_with(&runner, None, None).await;
        assert!(runner.was_called());
        assert!(selection.stage2.is_applied());
        assert_eq!(selection.selected[0].slug, slug);
    }

    /// A path-only query with a surplus still must not reach the runner:
    /// there is no plan prose to judge candidates against. Asserted here, on
    /// the shared trigger, because `rules eval --rank` reaches stage 2 through
    /// this method without passing the command's own check.
    #[tokio::test]
    async fn test_rank_with_skips_the_runner_for_a_path_only_query() {
        // Two documents sharing one verify path, so a path-only query has a
        // surplus. The shared corpus gives verify paths to one document only.
        let root = tempdir().unwrap();
        let dir = rules_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "cross-cutting-signing-1c57.md",
            "cross-cutting-keys-2d68.md",
        ] {
            std::fs::write(dir.join(name), OAUTH).unwrap();
        }
        let report = load_rule_set(root.path()).unwrap();
        let index = ScopeIndex::build(&report, root.path(), "test".to_string());
        let query = Query::new("").with_paths(["services/auth/oauth/token.ts".to_string()]);
        let prefiltered = prefilter(&index, &query, 1, DEFAULT_CANDIDATES);
        assert!(prefiltered.needs_rank(), "fixture must have a surplus");
        let runner = FakeRunner::ok(serde_json::json!({ "scores": {} }));

        let selection = prefiltered.rank_with(&runner, None, None).await;

        assert!(
            !runner.was_called(),
            "stage 2 must not run without plan prose"
        );
        assert_eq!(selection.stage2, Stage2::NoPlan);
        assert_eq!(selection.selected.len(), 1);
    }

    #[tokio::test]
    async fn test_select_calls_the_runner_when_there_is_a_surplus() {
        let (_root, index) = corpus();
        let prefiltered = prefilter(&index, &token_query(), 1, DEFAULT_CANDIDATES);
        let slug = prefiltered.candidates()[1].slug.clone();
        let runner = FakeRunner::ok(scores(&prefiltered.candidates(), &[(&slug, "governs")]));

        let selection = select(
            &index,
            &token_query(),
            1,
            DEFAULT_CANDIDATES,
            &runner,
            None,
            None,
        )
        .await;
        assert!(runner.was_called());
        assert!(selection.stage2.is_applied());
        assert_eq!(selection.selected[0].slug, slug);
        assert!(selection.selected[0].reason.contains(" on "));
    }

    /// The degraded path: the runner is reachable and useless, and the caller
    /// still gets the deterministic answer rather than an error.
    #[tokio::test]
    async fn test_select_falls_back_to_stage_one_when_the_runner_fails() {
        let (_root, index) = corpus();
        let runner = FakeRunner::failing();
        let selection = select(
            &index,
            &token_query(),
            2,
            DEFAULT_CANDIDATES,
            &runner,
            None,
            None,
        )
        .await;
        assert!(runner.was_called());
        #[rustfmt::skip]
        let Stage2::Failed { ref reason } = selection.stage2 else { unreachable!("expected a failed rank") };
        assert!(reason.contains("runner is down"));
        assert_eq!(selection.selected.len(), 2);
        for rule in &selection.selected {
            assert_eq!(rule.stage, Stage::Prefilter);
            assert!(!rule.reason.is_empty());
        }
    }

    #[tokio::test]
    async fn test_select_falls_back_when_the_ranker_keeps_nothing() {
        let (_root, index) = corpus();
        // The only number the ranker scores names no candidate, so nothing
        // survives validation and the rank is treated as a failure.
        let runner = FakeRunner::ok(serde_json::json!({ "scores": { "99": 9 } }));

        let selection = select(
            &index,
            &token_query(),
            2,
            DEFAULT_CANDIDATES,
            &runner,
            None,
            None,
        )
        .await;
        assert!(matches!(selection.stage2, Stage2::Failed { .. }));
        assert_eq!(selection.selected.len(), 2);
    }

    // ── reasons ─────────────────────────────────────────────────────────

    #[test]
    fn test_reason_names_the_matched_glob_and_the_terms() {
        let hit = Match {
            slug: "slug".to_string(),
            adr: None,
            root: None,
            adr_id: None,
            candidate_group_id: None,
            relative_path: "p".to_string(),
            title: None,
            score: 1.0,
            contributions: vec![FieldContribution {
                field: Field::Scope,
                coverage: 0.5,
                weighted: 1.0,
                matched: vec!["oauth".to_string(), "token".to_string()],
            }],
            matched_globs: vec![GlobMatch {
                glob: "services/auth/**".to_string(),
                query_path: "services/auth/oauth".to_string(),
                segments: 2,
                exact: true,
                declared: false,
            }],
        };
        let reason = prefilter_reason(&hit);
        assert!(reason.contains("verify path `services/auth/**` matches `services/auth/oauth`"));
        assert!(reason.contains("scope matches on oauth, token"));
        assert!(
            !reason.contains("scope match on"),
            "one field takes a singular verb"
        );
    }

    /// Two signals take a plural verb, one takes a singular. A reason line is
    /// read by a person deciding whether the selection is right.
    #[test]
    fn test_reason_agrees_with_the_number_of_signals_it_names() {
        let contribution = |field, matched: &[&str]| FieldContribution {
            field,
            coverage: 0.5,
            weighted: 1.0,
            matched: matched.iter().map(|s| s.to_string()).collect(),
        };
        let hit = Match {
            slug: "slug".to_string(),
            adr: None,
            root: None,
            adr_id: None,
            candidate_group_id: None,
            relative_path: "p".to_string(),
            title: None,
            score: 1.0,
            contributions: vec![
                contribution(Field::Scope, &["oauth"]),
                contribution(Field::Title, &["token"]),
            ],
            matched_globs: Vec::new(),
        };
        assert!(prefilter_reason(&hit).contains("scope and title match on oauth, token"));
    }

    #[test]
    fn test_reason_says_contains_for_a_partial_path_agreement() {
        let hit = Match {
            slug: "slug".to_string(),
            adr: None,
            root: None,
            adr_id: None,
            candidate_group_id: None,
            relative_path: "p".to_string(),
            title: None,
            score: 1.0,
            contributions: Vec::new(),
            matched_globs: vec![GlobMatch {
                glob: "services/auth/**".to_string(),
                query_path: "services".to_string(),
                segments: 1,
                exact: false,
                declared: false,
            }],
        };
        assert!(prefilter_reason(&hit).contains("contains `services`"));
    }

    #[test]
    fn test_reason_caps_the_terms_it_names() {
        let hit = Match {
            slug: "slug".to_string(),
            adr: None,
            root: None,
            adr_id: None,
            candidate_group_id: None,
            relative_path: "p".to_string(),
            title: None,
            score: 1.0,
            contributions: vec![FieldContribution {
                field: Field::Scope,
                coverage: 0.5,
                weighted: 1.0,
                matched: (0..10).map(|i| format!("t{i}")).collect(),
            }],
            matched_globs: Vec::new(),
        };
        let reason = prefilter_reason(&hit);
        assert_eq!(reason.matches(", ").count(), MAX_REASON_TERMS - 1);
        assert!(reason.contains("t0"));
        assert!(!reason.contains("t9"));
    }

    #[test]
    fn test_reason_for_a_hit_with_no_attributable_signal() {
        let hit = Match {
            slug: "slug".to_string(),
            adr: None,
            root: None,
            adr_id: None,
            candidate_group_id: None,
            relative_path: "p".to_string(),
            title: None,
            score: 1.0,
            contributions: Vec::new(),
            matched_globs: Vec::new(),
        };
        assert_eq!(
            prefilter_reason(&hit),
            "ranked by the scope index; no single signal carried it"
        );
    }

    /// A path score with no glob behind it is a whole-repository document
    /// matching a plan that names no file, and the reason says so.
    #[test]
    fn test_reason_for_a_whole_repository_hit_on_a_plan_without_paths() {
        let hit = Match {
            slug: "slug".to_string(),
            adr: None,
            root: None,
            adr_id: None,
            candidate_group_id: None,
            relative_path: "p".to_string(),
            title: None,
            score: 0.3,
            contributions: vec![FieldContribution {
                field: Field::Path,
                coverage: 0.1,
                weighted: 0.3,
                matched: Vec::new(),
            }],
            matched_globs: Vec::new(),
        };
        assert_eq!(prefilter_reason(&hit), "governs the whole repository");
    }

    /// A rank that skipped more candidates than it judged is padding with
    /// prefilter hits, and the summary should not call that "ranked".
    #[test]
    fn test_a_mostly_unjudged_rank_says_so() {
        let mostly_unjudged = Stage2::Applied {
            candidates: 12,
            governs: 1,
            related: 0,
            unrelated: 0,
            unjudged: 11,
        };
        assert!(mostly_unjudged.summary().starts_with("partly ranked"));
        assert!(mostly_unjudged.summary().contains("kept at prefilter rank"));

        let fully_judged = Stage2::Applied {
            candidates: 12,
            governs: 3,
            related: 4,
            unrelated: 5,
            unjudged: 0,
        };
        assert!(fully_judged.summary().starts_with("ranked 12"));
        // Both are still `Applied`: the wording changed, not the status.
        assert!(mostly_unjudged.is_applied() && fully_judged.is_applied());
    }

    #[test]
    fn test_stage_and_status_labels() {
        assert_eq!(Stage::Prefilter.as_str(), "prefilter");
        assert_eq!(Stage::Ranked.as_str(), "ranked");
        assert_eq!(Stage2::NotRequested.summary(), "not requested");
        assert_eq!(
            Stage2::NoPlan.summary(),
            "no plan — no plan prose to rank against"
        );
        assert!(Stage2::Failed {
            reason: "boom".to_string()
        }
        .summary()
        .contains("failed — boom"));
    }
}
