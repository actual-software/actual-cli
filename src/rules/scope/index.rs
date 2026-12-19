//! The scope index: which rule documents apply to a plan, and why.
//!
//! # Design
//!
//! At plan time there is no diff, so path matching cannot be the only selector
//! and free text cannot be ignored. The index therefore scores every document
//! on **five independently weighted fields** and sums them:
//!
//! | field | source | why it is weighted where it is |
//! |---|---|---|
//! | `path` | verify-block operands | executable evidence the author had to get right |
//! | `scope` | the prose applicability sentence | states applicability outright, in words |
//! | `path_terms` | words inside those operands | reaches path evidence from a plan that names no path |
//! | `title` | the `#` heading | free, and states the subject |
//! | `slug` | the aspect segment of the filename | the status quo's *only* signal, kept as the weakest field |
//!
//! Two properties fall out of that table and are the point of the design.
//!
//! **Every term is weighted by inverse document frequency.** The filename topic
//! prefix that motivated this work — `cross-cutting-`, on all 425 files of the
//! reference corpus — appears in every document, so its IDF is zero and it
//! contributes nothing. That needs no stopword entry, no threshold, and no
//! per-corpus tuning: a segment stops counting exactly when it stops
//! discriminating. [`ScopeIndex::ubiquitous_terms`] reports which terms fell out
//! this way, so the effect is inspectable rather than mysterious.
//!
//! **Path containment is directional both ways.** A plan naming
//! `apps/actual/lib/oauth/token.ts` matches a rule globbing
//! `apps/actual/lib/oauth/**`, and a plan naming `apps/actual/lib/` matches it
//! too. At plan time the author may be more or less specific than the rule
//! file; scoring by the number of agreeing leading segments keeps both useful
//! and still ranks the exact hit higher.
//!
//! Scoring is pure and deterministic — no LLM, no network, no clock. Equal
//! scores are common, because sibling documents generated from one decision
//! share their verify paths, so ties break on specificity before falling back
//! to slug: first the rarest glob among those that reached the document's best
//! path coverage (a glob only a few documents claim says more than one many
//! share), then how few globs the document declares (a document scoped to one
//! tree is narrower than one spanning many). A given index and query always
//! produce the same order.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::rules::scope::language::PlanLanguages;
use crate::rules::scope::signals::{self, DocumentSignals, PathGlob};
use crate::rules::scope::tally::FilterTally;
use crate::rules::{RuleDocument, RuleLevel, RuleSetLoadReport};

/// Bump when the stored shape or the scoring inputs change, so a cached index
/// written by an older build is discarded rather than misread.
///
/// 11: a generated name's 16-hex hash is no longer read as slug terms.
/// 12: a v2 header with no include paths and no derived glob covers its root.
/// 13: proposed, pending, review, open, wip, retired, obsolete, declined,
///     abandoned and superceded no longer govern.
pub const INDEX_FORMAT_VERSION: u32 = 13;

/// Which signal a match came from. Ordered as the fields are documented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Path,
    Scope,
    PathTerms,
    Title,
    Slug,
}

impl Field {
    pub const ALL: &'static [Field] = &[
        Field::Path,
        Field::Scope,
        Field::PathTerms,
        Field::Title,
        Field::Slug,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Field::Path => "path",
            Field::Scope => "scope",
            Field::PathTerms => "path-terms",
            Field::Title => "title",
            Field::Slug => "slug",
        }
    }
}

/// Per-field weights.
///
/// The defaults are set from the table in the module docs — evidence the rule
/// author had to make executable outranks prose, which outranks the filename —
/// not fitted to any golden set. They are a struct rather than constants so the
/// evaluation harness can measure the cost of each signal by zeroing it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Weights {
    pub path: f64,
    pub scope: f64,
    pub path_terms: f64,
    pub title: f64,
    pub slug: f64,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            path: 3.0,
            scope: 2.0,
            path_terms: 1.0,
            title: 1.0,
            slug: 0.5,
        }
    }
}

impl Weights {
    pub fn get(&self, field: Field) -> f64 {
        match field {
            Field::Path => self.path,
            Field::Scope => self.scope,
            Field::PathTerms => self.path_terms,
            Field::Title => self.title,
            Field::Slug => self.slug,
        }
    }

    /// The same weights with `field` zeroed — an ablation, for measuring what
    /// one signal is worth.
    pub fn without(mut self, field: Field) -> Self {
        match field {
            Field::Path => self.path = 0.0,
            Field::Scope => self.scope = 0.0,
            Field::PathTerms => self.path_terms = 0.0,
            Field::Title => self.title = 0.0,
            Field::Slug => self.slug = 0.0,
        }
        self
    }
}

/// One indexed document: its identity and its extracted signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedDocument {
    /// The file stem, the document's stable identity.
    pub slug: String,
    /// Path relative to the scanned repository root, so an index built from the
    /// same rule set is identical on any machine.
    pub relative_path: String,
    pub title: Option<String>,
    /// The decision this document is one aspect of, when its title names one.
    ///
    /// A generated rule set splits one decision across many documents whose
    /// titles share a prefix — `Adopt Pydantic Models…: Database Interactions`
    /// and `Adopt Pydantic Models…: Activity Inputs` are aspects of a single
    /// ADR. The prefix is the only machine-readable link between them the
    /// published files carry, so it is the key here, derived at build time so
    /// the parse happens once rather than per query.
    pub adr: Option<String>,
    /// How many MUST and MUST NOT rules the document states. A brief carries
    /// nothing else (see [`crate::rules::brief`]), so a decision none of whose
    /// documents states one can never be added to context.
    pub obligations: usize,
    pub scope: Option<String>,
    /// Every glob the document is matched on, relative to the repository root.
    pub globs: Vec<String>,
    /// The stable decision id from a v2 header.
    #[serde(default)]
    pub adr_id: Option<String>,
    /// The id of the decision a v2 header's policy belongs to. Policies of one
    /// generated decision each carry their own `adr_id` but share this.
    #[serde(default)]
    pub candidate_group_id: Option<String>,
    /// The repository-relative root a v2 header's paths were written against,
    /// normalized (`.` is the whole repository). Empty for a v1 document.
    #[serde(default)]
    pub root: String,
    /// The subset of `globs` the v2 header declared, already rebased onto the
    /// repository root. Empty when the globs were derived from Verify or prose.
    #[serde(default)]
    pub include_globs: Vec<String>,
    /// Globs a v2 header excludes, rebased onto the repository root. A file one
    /// of these matches is never governed by this document.
    #[serde(default)]
    pub exclude_globs: Vec<String>,
    /// Languages a v2 header says the document applies to.
    #[serde(default)]
    pub languages: Vec<String>,
    /// Terms per field with how often each occurs in that field.
    ///
    /// Frequencies, not a plain set, because inverse document frequency alone
    /// cannot tell a domain term from an ordinary English word: in a corpus of
    /// this size `value` is exactly as rare as `jwks` if each appears in one
    /// document. How often a document says a word is what separates them, so a
    /// saturating term-frequency factor rides alongside IDF in
    /// [`term_coverage`].
    pub field_terms: BTreeMap<Field, BTreeMap<String, u32>>,
}

impl IndexedDocument {
    fn terms(&self, field: Field) -> Option<&BTreeMap<String, u32>> {
        self.field_terms.get(&field)
    }

    /// Whether `path` can be governed by this document given its root: inside
    /// the root, or an ancestor of it (a plan naming `packages` may well touch
    /// `packages/web`). Every document is in scope of a path when it has no
    /// root, or the root is the whole repository.
    fn root_admits(&self, path: &str) -> bool {
        if self.root_admits_all() {
            return true;
        }
        let path: Vec<&str> = path
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        let root: Vec<&str> = self.root.split('/').collect();
        path.iter().zip(root.iter()).all(|(a, b)| a == b)
    }

    /// What this document is grouped under; see [`decision_key`].
    pub fn decision_key(&self) -> String {
        decision_key(
            self.candidate_group_id.as_deref(),
            self.adr_id.as_deref(),
            self.adr.as_deref(),
            &self.slug,
        )
    }

    fn root_admits_all(&self) -> bool {
        self.root.is_empty() || self.root == "."
    }

    /// Whether `path` is excluded: one of this document's `!` excludes matches
    /// it, or matches every one of several differently shaped children of it.
    ///
    /// A directory has no answer of its own from a glob, so "wholly covered" is
    /// approximated: `!src/generated/**` matches all the probes and excludes
    /// `src/generated`, while `!**/*.test.ts`, `!src/x*` and `!src/*` each miss
    /// one (a bare name, a name with an extension, a nested file) and leave the
    /// directory governed. It is a heuristic, not a proof for every pattern.
    fn excludes_path(&self, path: &str) -> bool {
        let dir = path.trim_end_matches('/');
        let probes = [
            format!("{dir}/a"),
            format!("{dir}/zz.q"),
            format!("{dir}/q/zz/a.q"),
        ];
        self.exclude_globs.iter().any(|pattern| {
            let glob = PathGlob {
                pattern: pattern.clone(),
            };
            glob.matcher()
                .is_some_and(|matches| matches(path) || probes.iter().all(|probe| matches(probe)))
        })
    }

    /// Whether a declared glob gives no answer for any path: an unbalanced `{`,
    /// a bad `[`, or a pattern past the brace-expansion limits. Such a
    /// document cannot be ruled out by its paths.
    fn has_unusable_declared_glob(&self) -> bool {
        self.include_globs.iter().any(|pattern| {
            PathGlob {
                pattern: pattern.clone(),
            }
            .matcher()
            .is_none()
        })
    }

    /// The globs, parsed back into the type that knows how to compare them.
    fn path_globs(&self) -> impl Iterator<Item = PathGlob> + '_ {
        self.globs.iter().map(|pattern| PathGlob {
            pattern: pattern.clone(),
        })
    }
}

/// A deterministic, offline index over a rule set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScopeIndex {
    pub format_version: u32,
    /// Digest of the exact rule-file bytes this index was built from. A cached
    /// index whose digest no longer matches the files on disk is discarded.
    pub content_digest: String,
    pub documents: Vec<IndexedDocument>,
    /// term → number of documents containing it, in any field.
    pub document_frequency: BTreeMap<String, usize>,
    /// Documents left out because their v2 `status` says they do not govern
    /// (see [`RuleDocument::is_active`]). Counted so `rules index` can say so.
    #[serde(default)]
    pub inactive_documents: usize,
}

/// A plan to be matched against the index.
///
/// `text` is the plan prose. `paths` are files or directories the plan already
/// names, when the caller has them; they are optional precisely because at plan
/// time there is usually no diff.
/// `min_score` is the floor a document must clear to be worth returning at
/// all. It rides on the query rather than on each search call so that every
/// path — `rules select`, the prefilter feeding stage 2, the grouped search,
/// and the evaluation harness — inherits it from the one place the request is
/// built, and none of them can forget to apply it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    pub text: String,
    pub paths: Vec<String>,
    /// Documents scoring below this are dropped. Zero, the default, keeps
    /// everything that scored at all.
    pub min_score: f64,
    /// Whether the text is a unified diff whose `paths` are its file headers.
    /// Set by [`Query::for_diff`]. A diff names exactly the files it changes, so
    /// a document that declares paths must cover one of them to be a candidate
    /// and the paths mined from the diff body are not changed files. A plan or a
    /// brief's text names paths loosely, and keeps the looser agreement.
    pub diff: bool,
    /// Whether `paths` are exactly the files the query is about, as a diff's
    /// are, with no diff text: a document that declares paths must cover one
    /// of them. Set by [`Query::for_exact_paths`]. `rules brief` asks about one
    /// file, so a document declaring other paths doesn't govern it however
    /// well its words match the file's name.
    pub exact_paths: bool,
    /// The languages a plan touches, set by [`Query::with_plan_languages`].
    /// A document that declares languages none of which the plan touches is
    /// left out. Empty, the default, filters nothing.
    pub languages: PlanLanguages,
}

impl Query {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            paths: Vec::new(),
            min_score: 0.0,
            diff: false,
            exact_paths: false,
            languages: PlanLanguages::default(),
        }
    }

    /// The query for a plan's text, with the plan's languages.
    pub fn for_plan(text: impl Into<String>) -> Self {
        Self::new(text).with_plan_languages()
    }

    /// Read the languages of a plan: those its `Languages:` line states and
    /// those of the files it names, with any given by [`Self::with_paths`].
    /// Call it after those paths are set, as `rules select` does for `--file`.
    pub fn with_plan_languages(mut self) -> Self {
        self.languages = PlanLanguages::of(&self.text, &self.all_paths());
        self
    }

    /// Hold every document that declares paths to the query's paths: one
    /// that covers none of them is out of scope, as for a diff.
    pub fn for_exact_paths(mut self) -> Self {
        self.exact_paths = true;
        self
    }

    /// Drop documents scoring below `min_score`.
    ///
    /// Abstention is the point: a file no rule really governs should get an
    /// empty answer rather than the least bad few. Without a floor a selection
    /// always returns its cap whenever anything scored above zero, which for a
    /// hook means briefing an agent on rules that do not apply to the file it
    /// is editing.
    pub fn with_min_score(mut self, min_score: f64) -> Self {
        self.min_score = min_score;
        self
    }

    pub fn with_paths(mut self, paths: impl IntoIterator<Item = String>) -> Self {
        self.paths = paths.into_iter().collect();
        self
    }

    /// A query for a unified `git diff`: its text, with the paths its file
    /// headers name as explicit paths.
    pub fn for_diff(diff: impl Into<String>) -> Self {
        let text = diff.into();
        let paths = diff_header_paths(&text);
        let mut query = Self::new(text).with_paths(paths);
        query.diff = true;
        query
    }

    /// The paths a document is scored against. For a diff, only the files its
    /// headers name: a path-shaped token in an added line (an import, a
    /// comment) is not a changed file, and must not make a rule cover one the
    /// diff never touches. For anything else, every path the query names.
    fn scoring_paths(&self) -> Vec<String> {
        if !self.diff {
            return self.all_paths();
        }
        let mut out: Vec<String> = Vec::new();
        for path in &self.paths {
            let path = path.trim_start_matches("./").trim_end_matches('/');
            if !path.is_empty() && !out.iter().any(|seen| seen == path) {
                out.push(path.to_string());
            }
        }
        out
    }

    /// Paths the query names: those given explicitly, plus any path-shaped
    /// token found in the prose, so `touch apps/actual/lib/oauth/token.ts` in a
    /// plan sentence counts without the caller having to split it out. A prose
    /// token that is an explicit path behind git's `a/` or `b/` prefix is that
    /// path, not another one, and `/dev/null` is a diff header naming no file,
    /// so both are dropped.
    pub fn all_paths(&self) -> Vec<String> {
        let explicit: Vec<String> = self
            .paths
            .iter()
            .map(|p| p.trim_start_matches("./").trim_end_matches('/').to_string())
            .collect();
        let is_prefixed_explicit = |path: &str| {
            ["a/", "b/"].iter().any(|prefix| {
                path.strip_prefix(prefix)
                    .is_some_and(|rest| explicit.iter().any(|e| e == rest))
            })
        };
        let prose: Vec<String> = signals::globs_from_prose(&self.text)
            .into_iter()
            .map(|g| g.pattern.trim_end_matches("/**").to_string())
            .filter(|path| path != "/dev/null" && !is_prefixed_explicit(path))
            .collect();
        let mut out: Vec<String> = Vec::new();
        for path in explicit.iter().chain(prose.iter()) {
            if !path.is_empty() && !out.contains(path) {
                out.push(path.clone());
            }
        }
        out
    }
}

/// The paths a `git diff`'s file headers name, in order and without
/// duplicates, with git's `a/` and `b/` prefixes removed. Only the lines
/// between a `diff --git` line and that file's first `@@` are read, so an added
/// line that happens to start `++ b/` is not taken for a header.
fn diff_header_paths(diff: &str) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    let mut in_header = false;
    for line in diff.lines() {
        if let Some(names) = line.strip_prefix("diff --git ") {
            in_header = true;
            // A binary file and a mode-only change have no `---`/`+++` lines,
            // so this line is their only name for the file. Both sides are
            // the same name unless the file was renamed or copied, and then
            // the `rename`/`copy` lines name both.
            if let Some(path) = same_name_both_sides(names) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            continue;
        }
        if line.starts_with("@@") {
            in_header = false;
        }
        if !in_header {
            continue;
        }
        let path = if let Some(name) = line.strip_prefix("--- ") {
            header_name(name, "a/")
        } else if let Some(name) = line.strip_prefix("+++ ") {
            header_name(name, "b/")
        } else {
            ["rename from ", "rename to ", "copy from ", "copy to "]
                .iter()
                .find_map(|key| line.strip_prefix(key))
                .and_then(|name| header_name(name, ""))
        };
        if let Some(path) = path {
            if !path.is_empty() && !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

/// The most diff one judge or rank call reads, set by the smallest context
/// window a judge runs in (200K tokens). Dense text such as a lockfile's
/// hashes or encoded data takes about one token per byte, so 160 KiB of it,
/// with the rules and the runner's own instructions, still fits; more let
/// such a call overflow the window and fail. A larger diff is judged in
/// [`diff_parts`] of at most this many bytes.
pub const DIFF_PART_BYTES: usize = 160 * 1024;

/// `diff` packed into parts of at most `max` bytes, its [`diff_sections`] in
/// order and never cut. A section over `max` by itself is a part of its own,
/// so the parts always join back to `diff`.
pub fn diff_parts(diff: &str, max: usize) -> Vec<String> {
    let sections = diff_sections(diff);
    let lens: Vec<usize> = sections.iter().map(|(text, _)| text.len()).collect();
    pack(&lens, max)
        .into_iter()
        .map(|run| {
            sections[run]
                .iter()
                .map(|(text, _)| text.as_str())
                .collect()
        })
        .collect()
}

/// How many [`diff_parts`] sections of these lengths, in order, pack into.
pub fn part_count(lens: &[usize], max: usize) -> usize {
    pack(lens, max).len()
}

/// The runs of consecutive sections [`diff_parts`] puts in each part.
fn pack(lens: &[usize], max: usize) -> Vec<std::ops::Range<usize>> {
    let mut parts: Vec<std::ops::Range<usize>> = Vec::new();
    let mut size = 0;
    for (i, &len) in lens.iter().enumerate() {
        match parts.last_mut() {
            Some(part) if size + len <= max => {
                part.end = i + 1;
                size += len;
            }
            _ => {
                parts.push(i..i + 1);
                size = len;
            }
        }
    }
    parts
}

/// `diff` with its largest file sections left out, of two equal ones the
/// later first, until `fits` accepts the lengths of the sections kept, in
/// order. The preamble is kept. Returns the text kept and the header line of
/// each section left out, in diff order. This is how `impl-check` cuts a diff
/// too large to check, and how the rank cuts one to a single call.
pub fn leave_out_largest(diff: &str, fits: impl Fn(&[usize]) -> bool) -> (String, Vec<String>) {
    let sections = diff_sections(diff);
    let mut largest: Vec<usize> = (0..sections.len())
        .filter(|&i| sections[i].0.starts_with("diff --git "))
        .collect();
    largest.sort_by_key(|&i| std::cmp::Reverse((sections[i].0.len(), i)));
    let mut kept = vec![true; sections.len()];
    let kept_lens = |kept: &[bool]| -> Vec<usize> {
        sections
            .iter()
            .zip(kept)
            .filter(|(_, keep)| **keep)
            .map(|((text, _), _)| text.len())
            .collect()
    };
    for i in largest {
        if fits(&kept_lens(&kept)) {
            break;
        }
        kept[i] = false;
    }
    let mut text = String::new();
    let mut left_out = Vec::new();
    for ((section, _), keep) in sections.iter().zip(&kept) {
        if *keep {
            text.push_str(section);
        } else {
            left_out.push(section.lines().next().unwrap_or_default().to_string());
        }
    }
    (text, left_out)
}

/// A unified diff cut into one section per file, each with the paths its own
/// header names. A section starts at a `diff --git ` line in column 0 and runs
/// to the next one, so an added line that merely reads `diff --git` (it starts
/// with `+`) never starts one. Text before the first such line is the
/// preamble, a section with no paths. Joining the sections' text gives the
/// diff back.
pub fn diff_sections(diff: &str) -> Vec<(String, Vec<String>)> {
    let mut starts: Vec<usize> = Vec::new();
    let mut offset = 0;
    for line in diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    let mut out = Vec::new();
    let first = starts.first().copied().unwrap_or(diff.len());
    if first > 0 {
        out.push((diff[..first].to_string(), Vec::new()));
    }
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(diff.len());
        let text = &diff[start..end];
        out.push((text.to_string(), diff_header_paths(text)));
    }
    out
}

/// The file a `diff --git a/X b/X` line names, when both sides are the same
/// `X`: the line's middle is the space between the two. Quoted names are
/// decoded first. Two different names, or one that does not decode, give `None`.
pub(crate) fn same_name_both_sides(names: &str) -> Option<String> {
    if let Some(rest) = names.strip_prefix('"') {
        // Both names are quoted, git quotes by content. The two are split at
        // the `" "` between them, and each is decoded like a header name.
        let (old, new) = rest.split_once("\" \"")?;
        let old = crate::rules::git_path::unquote(&format!("\"{old}\""))?;
        let new = crate::rules::git_path::unquote(&format!("\"{new}"))?;
        let old = old.strip_prefix("a/")?;
        let new = new.strip_prefix("b/")?;
        return (old == new && !old.is_empty()).then(|| old.to_string());
    }
    if names.len().is_multiple_of(2) {
        return None;
    }
    let (old, new) = names.split_at(names.len() / 2);
    let new = new.strip_prefix(' ')?;
    let old = old.strip_prefix("a/")?;
    let new = new.strip_prefix("b/")?;
    (old == new && !old.is_empty()).then(|| old.to_string())
}

/// One header line's file name: unquoted, without the trailing tab git writes
/// after a name containing a space, and without `prefix`. `None` for
/// `/dev/null`, the side of an added or deleted file that has no file.
fn header_name(name: &str, prefix: &str) -> Option<String> {
    let name = name.trim_end_matches('\t');
    // C-quoted when the name holds unusual bytes: `"b/docs/\303\251/x.md"` is
    // `b/docs/é/x.md`. A name that does not decode keeps its quotes stripped,
    // as it was read before.
    let name = match crate::rules::git_path::unquote(name) {
        Some(decoded) => decoded,
        None if name == "/dev/null" => return None,
        None => name
            .strip_prefix('"')
            .and_then(|n| n.strip_suffix('"'))
            .unwrap_or(name)
            .to_string(),
    };
    if name == "/dev/null" {
        return None;
    }
    Some(name.strip_prefix(prefix).unwrap_or(&name).to_string())
}

/// What one field contributed to a document's score, and on the strength of
/// which terms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldContribution {
    pub field: Field,
    /// The field's own 0..1 coverage of the query, before weighting.
    pub coverage: f64,
    /// `coverage * weight` — what actually entered the total.
    pub weighted: f64,
    /// The query terms this field matched, strongest first.
    pub matched: Vec<String>,
}

/// One ranked document, with the evidence for its rank.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Match {
    pub slug: String,
    pub relative_path: String,
    pub title: Option<String>,
    /// The decision this document belongs to, when its title names one.
    pub adr: Option<String>,
    /// The stable decision id from a v2 header. Absent for a v1 document, and
    /// then omitted from the JSON form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adr_id: Option<String>,
    /// The decision this policy belongs to, from a v2 header. Absent for a v1
    /// document, and then omitted from the JSON form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_group_id: Option<String>,
    /// The repository root a v2 document's declared paths are relative to
    /// (`.` is the whole repository); see [`signals::declared_root`]. Absent,
    /// and then omitted from JSON, for a v1 document and for a v2 one that
    /// declares no paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub score: f64,
    pub contributions: Vec<FieldContribution>,
    /// Document globs that matched a path the query named, with the number of
    /// agreeing leading segments.
    pub matched_globs: Vec<GlobMatch>,
}

impl Match {
    /// The changed files this document's declared globs match outright, in
    /// first-seen order and without duplicates. Empty unless it covers one.
    pub fn covered_files(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for glob in &self.matched_globs {
            if glob.is_cover() && !out.contains(&glob.query_path) {
                out.push(glob.query_path.clone());
            }
        }
        out
    }

    /// Whether one of the globs this document's header declares matches a path
    /// the query named outright. Agreement by shared prefix, an extensionless
    /// file the glob could not answer, a glob that would not compile, and a
    /// glob read from a Verify block or the prose do not count: those are
    /// guesses, and "covering" is the claim that a rule governs a file.
    pub fn covers_changed_file(&self) -> bool {
        self.matched_globs.iter().any(GlobMatch::is_cover)
    }
}

/// One decision a query matched, and the documents that carry it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdrGroup {
    /// What documents were grouped on: the v2 header's `candidate_group_id`
    /// (as `group:<id>`), else its `adr_id` (as `id:<adr_id>`), else the
    /// decision name from the title, else the slug of a document whose title
    /// names none. The prefixes keep an id from meeting a title or slug.
    pub key: String,
    /// The decision's `candidate_group_id`, when `key` is one. This is the id
    /// the app lists the decision under. Absent otherwise, and then omitted
    /// from the JSON form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_group_id: Option<String>,
    /// The decision's name, absent for a document that stands alone.
    pub title: Option<String>,
    /// The best score among this group's documents, which is what it ranks at.
    pub score: f64,
    /// Its matching documents, in document rank order.
    pub documents: Vec<Match>,
}

impl AdrGroup {
    /// What to call the decision to a reader: its title, else its group id,
    /// else the `adr_id` of its first document, else the key, which is then a
    /// slug. Never a namespaced key.
    pub fn label(&self) -> &str {
        self.title
            .as_deref()
            .or(self.candidate_group_id.as_deref())
            .or_else(|| self.documents.first()?.adr_id.as_deref())
            .unwrap_or(&self.key)
    }

    /// Whether the decision is keyed on an identifier a v2 header carries,
    /// rather than on a title or filename.
    pub fn keyed_on_id(&self) -> bool {
        self.candidate_group_id.is_some()
            || self
                .documents
                .first()
                .is_some_and(|document| document.adr_id.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobMatch {
    pub glob: String,
    pub query_path: String,
    pub segments: usize,
    /// True when the glob matches the query path outright, rather than the two
    /// merely sharing a prefix.
    pub exact: bool,
    /// True when the document's header declared this glob, rather than it being
    /// read from a Verify block or the prose.
    #[serde(default)]
    pub declared: bool,
}

impl GlobMatch {
    /// Whether this match is a document's own declared glob matching a changed
    /// file outright: the one thing "covering" means.
    pub fn is_cover(&self) -> bool {
        self.exact && self.declared
    }
}

/// Term-frequency half-saturation point. At `tf == TF_SATURATION` a term
/// contributes half its IDF weight; the curve is flat well before ten, so
/// repeating a word cannot carry a document on its own.
const TF_SATURATION: f64 = 1.5;

/// What partial path agreement is worth relative to an outright glob match.
const CONTAINMENT_DISCOUNT: f64 = 0.75;

/// Depth at which path agreement is considered total. Four segments is
/// `apps/actual/lib/oauth` — specific enough that more agreement adds nothing.
const PATH_SATURATION_SEGMENTS: usize = 4;

/// Coverage of an exact glob match that names no literal directory (`**`,
/// `**/*.ts`). It governs every file it matches, so it must score above zero or
/// a path-only query drops it; it stays below one segment of depth
/// (`1 / PATH_SATURATION_SEGMENTS`) so any rule naming a directory outranks it.
const WILDCARD_EXACT_COVERAGE: f64 = 0.1;

impl ScopeIndex {
    /// Build an index from a loaded rule set.
    ///
    /// `root` is the repository root the documents were discovered under; paths
    /// are stored relative to it so the index is machine-independent.
    /// `fingerprint` identifies the rule files the index was built from.
    pub fn build(
        report: &RuleSetLoadReport,
        root: &std::path::Path,
        content_digest: String,
    ) -> Self {
        // An inactive decision never enters the index, so nothing downstream —
        // selection, the ranker, the brief, the X-of-Y count — can reach it.
        let inactive_documents = report
            .documents
            .iter()
            .filter(|doc| !doc.is_active())
            .count();
        let mut documents: Vec<IndexedDocument> = report
            .documents
            .iter()
            .filter(|doc| doc.is_active())
            .map(|doc| index_document(doc, root))
            .collect();
        documents.sort_by(|a, b| a.slug.cmp(&b.slug));

        let mut document_frequency: BTreeMap<String, usize> = BTreeMap::new();
        for doc in &documents {
            let mut seen: BTreeSet<&str> = BTreeSet::new();
            for field in Field::ALL {
                for term in doc.terms(*field).into_iter().flatten().map(|(t, _)| t) {
                    seen.insert(term.as_str());
                }
            }
            for term in seen {
                *document_frequency.entry(term.to_string()).or_insert(0) += 1;
            }
        }

        Self {
            format_version: INDEX_FORMAT_VERSION,
            content_digest,
            documents,
            document_frequency,
            inactive_documents,
        }
    }

    pub fn len(&self) -> usize {
        self.documents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Inverse document frequency, smoothed so a term present in every document
    /// scores exactly zero.
    ///
    /// This is the whole answer to the dead filename prefix: `cross-cutting`
    /// occurs in 425 of 425 documents, `ln(425/425) == 0`, and it drops out of
    /// every score without being named anywhere.
    pub fn idf(&self, term: &str) -> f64 {
        let n = self.documents.len() as f64;
        if n == 0.0 {
            return 0.0;
        }
        let df = *self.document_frequency.get(term).unwrap_or(&0) as f64;
        if df <= 0.0 {
            return 0.0;
        }
        (n / df).ln().max(0.0)
    }

    /// What a query term is worth when ranking, which is inverse document
    /// frequency everywhere the corpus can support the question.
    ///
    /// [`Self::idf`] asks which document a term *discriminates towards*. A
    /// corpus of one document cannot answer that: every term it contains is a
    /// term in every document, so `ln(1/1)` is zero, every field's coverage is
    /// zero, and a freshly synced repository holding a single rule selects
    /// nothing at all for a plan that obviously matches it.
    ///
    /// So below two documents the question changes from "which rule matches
    /// best" to "does this rule match", and each term the corpus knows counts
    /// the same. A term the corpus has never seen still scores zero, so an
    /// unrelated plan still matches nothing.
    ///
    /// This deliberately does **not** smooth `idf` into never reaching zero.
    /// Zero for a term on every document is the property the whole index rests
    /// on — it is what retires the dead `cross-cutting` filename prefix across
    /// 425 of 425 documents with no stopword list — and a floor would resurrect
    /// it. The fallback fires only where ranking is impossible anyway.
    pub fn term_weight(&self, term: &str) -> f64 {
        if self.documents.len() > 1 {
            return self.idf(term);
        }
        if self.document_frequency.contains_key(term) {
            1.0
        } else {
            0.0
        }
    }

    /// Documents whose globs come from a v2 header's declared paths.
    pub fn declared_path_documents(&self) -> usize {
        self.documents
            .iter()
            .filter(|doc| !doc.include_globs.is_empty())
            .count()
    }

    /// Documents whose globs were derived from Verify blocks or prose.
    pub fn derived_path_documents(&self) -> usize {
        self.documents
            .iter()
            .filter(|doc| doc.include_globs.is_empty() && !doc.globs.is_empty())
            .count()
    }

    /// Terms present in every indexed document, and therefore contributing
    /// nothing. Reported by `--explain` so a wrong selection is diagnosable.
    pub fn ubiquitous_terms(&self) -> Vec<&str> {
        let n = self.documents.len();
        if n == 0 {
            return Vec::new();
        }
        self.document_frequency
            .iter()
            .filter(|(_, df)| **df == n)
            .map(|(term, _)| term.as_str())
            .collect()
    }

    /// Rank every document against `query`, best first, keeping at most `limit`
    /// with a non-zero score.
    pub fn search(&self, query: &Query, limit: usize) -> Vec<Match> {
        self.search_weighted(query, limit, &Weights::default())
    }

    /// [`Self::search`] with explicit weights, for ablation measurements.
    pub fn search_weighted(&self, query: &Query, limit: usize, weights: &Weights) -> Vec<Match> {
        self.search_tallied_weighted(query, limit, weights).0
    }

    /// [`Self::search`], with a tally of the files it dropped and why. The
    /// matches it returns are in no bucket yet: what keeps or drops them is
    /// the caller's to count.
    pub fn search_tallied(&self, query: &Query, limit: usize) -> (Vec<Match>, FilterTally) {
        self.search_tallied_weighted(query, limit, &Weights::default())
    }

    fn search_tallied_weighted(
        &self,
        query: &Query,
        limit: usize,
        weights: &Weights,
    ) -> (Vec<Match>, FilterTally) {
        let mut tally = FilterTally {
            index_size: self.documents.len() + self.inactive_documents,
            min_score: query.min_score,
            inactive: self.inactive_documents,
            ..FilterTally::default()
        };
        let query_terms: Vec<String> = dedup(signals::terms(&query.text));
        let query_paths = query.scoring_paths();

        // Normalizing by the query's own total IDF makes coverage a 0..1
        // fraction, so scores are comparable across queries of different
        // lengths and a weight means the same thing everywhere.
        let idf: HashMap<&str, f64> = query_terms
            .iter()
            .map(|t| (t.as_str(), self.term_weight(t)))
            .collect();
        // Summed over the sorted term list, never over the map's values.
        // `HashMap` seeds each instance from a thread-local counter, so its
        // iteration order differs between two maps holding identical keys in
        // one process; floating-point addition is not associative, so summing
        // in that order makes scores differ in their last bits from one call to
        // the next. Determinism is an acceptance criterion here, not a nicety.
        let total_idf: f64 = query_terms
            .iter()
            .map(|term| idf.get(term.as_str()).copied().unwrap_or(0.0))
            .sum();

        let mut matches: Vec<Match> = Vec::new();
        for doc in &self.documents {
            match self.score_document(
                doc,
                &query_terms,
                &idf,
                total_idf,
                QueryPaths {
                    paths: &query_paths,
                    diff: query.diff || query.exact_paths,
                    languages: &query.languages,
                },
                weights,
            ) {
                // Both are "this document's paths rule out every file the
                // query names": the root or an exclude does, or the declared
                // paths cover none of a diff's changed files.
                Scored::Excluded | Scored::OutOfScope => tally.excluded_path += 1,
                Scored::OtherLanguage => tally.excluded_language += 1,
                Scored::NoMatch => tally.no_match += 1,
                // Applied here rather than inside the cap so it is a statement
                // about the match, not about the budget: a document below the
                // floor is dropped whether or not there is room for it.
                Scored::Hit(hit) if hit.score < query.min_score => tally.below_floor += 1,
                Scored::Hit(hit) => matches.push(*hit),
            }
        }

        let glob_frequency = self.glob_document_frequency();
        let declared_globs: HashMap<&str, usize> = self
            .documents
            .iter()
            .map(|doc| (doc.slug.as_str(), distinct_globs(doc).len()))
            .collect();
        matches.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    rarest_matched_glob(a, &glob_frequency)
                        .cmp(&rarest_matched_glob(b, &glob_frequency))
                })
                .then_with(|| {
                    scope_breadth(a, &declared_globs).cmp(&scope_breadth(b, &declared_globs))
                })
                .then_with(|| a.slug.cmp(&b.slug))
        });
        tally.capped = matches.len().saturating_sub(limit);
        matches.truncate(limit);
        (matches, tally)
    }

    /// Glob pattern → number of documents declaring it.
    ///
    /// Computed per search rather than stored: it is a pass over a few hundred
    /// short strings, and keeping it out of the index leaves the cache format
    /// unchanged.
    fn glob_document_frequency(&self) -> HashMap<&str, usize> {
        let mut frequency: HashMap<&str, usize> = HashMap::new();
        for doc in &self.documents {
            for glob in distinct_globs(doc) {
                *frequency.entry(glob).or_insert(0) += 1;
            }
        }
        frequency
    }

    /// Rank the *decisions* a query matches, best first, keeping at most
    /// `limit` of them with every document each one matched.
    ///
    /// The unit matters as much as the ranking. A generated rule set splits one
    /// decision across many near-identical documents that share their verify
    /// paths, so a document-level top five can be five aspects of the same
    /// decision while the second relevant decision never appears. Ranking
    /// decisions and keeping their documents puts the caller's budget on
    /// distinct subjects, which is what a brief wants.
    ///
    /// Keeping *one* document per decision would be the other way to
    /// de-duplicate, and it measured worse: the documents that genuinely govern
    /// an edit are usually siblings, so dropping them loses real hits.
    ///
    /// A decision ranks where its best document ranked, and documents retain
    /// their relative rank within that decision. Making each group contiguous
    /// can change the flattened document order when decisions were interleaved.
    pub fn search_adrs(&self, query: &Query, limit: usize) -> Vec<AdrGroup> {
        self.search_adrs_weighted(query, limit, &Weights::default())
    }

    /// [`Self::search_adrs`] with explicit weights, for ablation measurements.
    pub fn search_adrs_weighted(
        &self,
        query: &Query,
        limit: usize,
        weights: &Weights,
    ) -> Vec<AdrGroup> {
        self.search_adrs_tallied_weighted(query, limit, weights).0
    }

    /// [`Self::search_adrs`], with a tally of the files it dropped and why,
    /// as [`Self::search_tallied`] keeps one.
    pub fn search_adrs_tallied(&self, query: &Query, limit: usize) -> (Vec<AdrGroup>, FilterTally) {
        self.search_adrs_tallied_weighted(query, limit, &Weights::default())
    }

    fn search_adrs_tallied_weighted(
        &self,
        query: &Query,
        limit: usize,
        weights: &Weights,
    ) -> (Vec<AdrGroup>, FilterTally) {
        // Every scoring document, not the top `limit`: the cap counts
        // decisions here, and the documents of the second decision can sit
        // below any number of documents of the first.
        let (matches, mut tally) =
            self.search_tallied_weighted(query, self.documents.len(), weights);
        let matched = matches.len();
        let groups = group_matches(matches, limit);
        tally.capped += matched - groups.iter().map(|g| g.documents.len()).sum::<usize>();
        (groups, tally)
    }

    /// The decisions a brief can add to context: those with at least one MUST
    /// or MUST NOT rule, keyed the way [`Self::search_adrs`] groups them.
    pub fn decision_keys(&self) -> BTreeSet<String> {
        self.documents
            .iter()
            .filter(|doc| doc.obligations > 0)
            .map(IndexedDocument::decision_key)
            .collect()
    }

    /// How many decisions [`Self::decision_keys`] holds: the Y of "X of Y
    /// ADRs added to context".
    pub fn decision_count(&self) -> usize {
        self.decision_keys().len()
    }

    fn score_document(
        &self,
        doc: &IndexedDocument,
        query_terms: &[String],
        idf: &HashMap<&str, f64>,
        total_idf: f64,
        query: QueryPaths<'_>,
        weights: &Weights,
    ) -> Scored {
        let QueryPaths {
            paths: query_paths,
            diff,
            languages,
        } = query;
        let mut contributions: Vec<FieldContribution> = Vec::new();
        let mut score = 0.0;

        // A document written for other languages than the plan's is out,
        // decided first like the root and excludes below, so no signal brings
        // it back.
        if languages.rules_out(&doc.languages) {
            return Scored::OtherLanguage;
        }

        // An exclude, or a path outside the document's root, is a hard
        // negative, decided before any signal is scored so that no path to a
        // score — glob, words, or the brief's text retry, which carries the
        // same path — can bring the document back. A query naming several
        // files keeps the document for those it can govern.
        let kept_paths: Vec<String>;
        let query_paths = if doc.exclude_globs.is_empty() && doc.root_admits_all() {
            query_paths
        } else {
            kept_paths = query_paths
                .iter()
                .filter(|path| doc.root_admits(path) && !doc.excludes_path(path))
                .cloned()
                .collect();
            if kept_paths.is_empty() && !query_paths.is_empty() {
                return Scored::Excluded;
            }
            &kept_paths
        };

        // Computed once and reused: it is the only field whose evidence is also
        // reported on the match itself.
        let (path_coverage_value, matched_globs) = path_coverage(doc, query_paths);

        // A diff changes exactly the files its headers name, so a document
        // that declares paths and matches none of them does not govern this
        // change, however well its words match. A document declaring no paths
        // (its globs came from Verify blocks or prose) stays word-selectable,
        // and so does one with a declared glob that gave no answer: with no
        // answer to stand on it is a candidate, judged like any other.
        if diff
            && !query_paths.is_empty()
            && !doc.include_globs.is_empty()
            && !matched_globs.iter().any(GlobMatch::is_cover)
            && !doc.has_unusable_declared_glob()
        {
            return Scored::OutOfScope;
        }

        for field in Field::ALL {
            let weight = weights.get(*field);
            if weight == 0.0 {
                continue;
            }
            let (coverage, matched) = if *field == Field::Path {
                (path_coverage_value, Vec::new())
            } else {
                term_coverage(doc.terms(*field), query_terms, idf, total_idf)
            };
            if coverage <= 0.0 {
                continue;
            }
            let weighted = coverage * weight;
            score += weighted;
            contributions.push(FieldContribution {
                field: *field,
                coverage,
                weighted,
                matched,
            });
        }

        if score <= 0.0 {
            return Scored::NoMatch;
        }
        contributions.sort_by(|a, b| {
            b.weighted
                .partial_cmp(&a.weighted)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.field.cmp(&b.field))
        });

        Scored::Hit(Box::new(Match {
            slug: doc.slug.clone(),
            relative_path: doc.relative_path.clone(),
            title: doc.title.clone(),
            adr: doc.adr.clone(),
            adr_id: doc.adr_id.clone(),
            candidate_group_id: doc.candidate_group_id.clone(),
            root: Some(doc.root.clone()).filter(|root| !root.is_empty()),
            score,
            contributions,
            matched_globs,
        }))
    }
}

/// The paths a search scores documents against, and whether they are a diff's
/// changed files.
#[derive(Clone, Copy)]
struct QueryPaths<'a> {
    paths: &'a [String],
    diff: bool,
    languages: &'a PlanLanguages,
}

/// What scoring one document came to.
enum Scored {
    Hit(Box<Match>),
    /// Every path the query names is outside the document's root or excluded
    /// by it.
    Excluded,
    /// A diff changes files none of the document's declared paths match.
    OutOfScope,
    /// The document declares languages, and the plan touches none of them.
    OtherLanguage,
    /// No signal scored.
    NoMatch,
}

/// Partition ranked documents into contiguous decision groups.
///
/// Groups appear where their best document first appeared. Documents preserve
/// their relative order within a group, but flattening the groups can differ
/// from the original global document order: `A1, B1, A2` becomes
/// `A=[A1, A2], B=[B1]`.
fn group_matches(matches: Vec<Match>, limit: usize) -> Vec<AdrGroup> {
    let mut groups: Vec<AdrGroup> = Vec::new();
    for hit in matches {
        let key = decision_key(
            hit.candidate_group_id.as_deref(),
            hit.adr_id.as_deref(),
            hit.adr.as_deref(),
            &hit.slug,
        );
        match groups.iter_mut().find(|group| group.key == key) {
            Some(group) => group.documents.push(hit),
            None => groups.push(AdrGroup {
                key,
                candidate_group_id: hit.candidate_group_id.clone(),
                // The first hit of a group is its best, because `matches` is
                // already in rank order.
                score: hit.score,
                title: hit.adr.clone(),
                documents: vec![hit],
            }),
        }
    }
    groups.truncate(limit);
    groups
}

/// Prefixes that keep a decision keyed on an identifier apart from one keyed
/// on a title prefix or slug. Without them a v1 document titled or named
/// `ADR-001` would merge into the group of a v2 document whose id is `ADR-001`.
const GROUP_KEY_PREFIX: &str = "group:";
const ADR_ID_KEY_PREFIX: &str = "id:";

/// What a document is grouped under: the `candidate_group_id` its v2 header
/// carries, which the app lists one decision under whatever its policies'
/// `adr_id`s; else the `adr_id`; else the decision its title names; else its own
/// slug when it names none, since pooling every unnamed document under one
/// heading would present unrelated rules as one subject. Identifiers are
/// namespaced by [`GROUP_KEY_PREFIX`] and [`ADR_ID_KEY_PREFIX`]. Grouping and
/// [`ScopeIndex::decision_keys`] both key on this, so the decisions briefed
/// and the decisions counted cannot drift apart.
fn decision_key(
    candidate_group_id: Option<&str>,
    adr_id: Option<&str>,
    adr: Option<&str>,
    slug: &str,
) -> String {
    match (candidate_group_id, adr_id) {
        (Some(group), _) => format!("{GROUP_KEY_PREFIX}{group}"),
        (None, Some(id)) => format!("{ADR_ID_KEY_PREFIX}{id}"),
        (None, None) => adr.unwrap_or(slug).to_string(),
    }
}

/// First tie-break: how many documents declare the rarest glob that reached
/// this match's best path coverage. Fewer is more specific. A weaker agreeing
/// glob did not produce the score, so it does not count. A match with no
/// positive path evidence (it scored on words alone) has nothing to be
/// specific about and sorts last.
fn rarest_matched_glob(m: &Match, glob_frequency: &HashMap<&str, usize>) -> usize {
    let best = m
        .matched_globs
        .iter()
        .map(|g| glob_match_coverage(g.segments, g.exact))
        .fold(0.0, f64::max);
    if best <= 0.0 {
        return usize::MAX;
    }
    m.matched_globs
        .iter()
        .filter(|g| glob_match_coverage(g.segments, g.exact) == best)
        .filter_map(|g| glob_frequency.get(g.glob.as_str()).copied())
        .min()
        .unwrap_or(usize::MAX)
}

/// Distinct glob patterns a document declares. Scoring and both tie-breaks
/// count a repeated pattern once, so a hand-built fixture cannot buy breadth
/// or frequency by listing the same glob twice.
fn distinct_globs(doc: &IndexedDocument) -> BTreeSet<&str> {
    doc.globs.iter().map(String::as_str).collect()
}

/// Second tie-break: how many distinct globs the document declares. Fewer is
/// narrower. A document declaring none is unscoped, not narrow, so it sorts
/// last.
fn scope_breadth(m: &Match, declared_globs: &HashMap<&str, usize>) -> usize {
    match declared_globs.get(m.slug.as_str()).copied() {
        Some(0) | None => usize::MAX,
        Some(count) => count,
    }
}

/// How much of the query's weighted term mass this field covers, and which
/// terms it covered.
///
/// Each matched term contributes `idf(t) * tf/(tf + TF_SATURATION)`. The IDF
/// factor asks how unusual the term is in this corpus; the term-frequency
/// factor asks how much this document is actually *about* it. Both are needed:
/// IDF alone ranks a document that says `value` once level with one that says
/// `token` four times, which is the failure this factor exists to prevent. The
/// factor saturates rather than growing linearly, so a document cannot buy rank
/// by repetition.
fn term_coverage(
    field_terms: Option<&BTreeMap<String, u32>>,
    query_terms: &[String],
    idf: &HashMap<&str, f64>,
    total_idf: f64,
) -> (f64, Vec<String>) {
    let Some(field_terms) = field_terms else {
        return (0.0, Vec::new());
    };
    if total_idf <= 0.0 || field_terms.is_empty() {
        return (0.0, Vec::new());
    }
    let mut matched: Vec<(String, f64)> = Vec::new();
    let mut hit_mass = 0.0;
    for term in query_terms {
        let Some(frequency) = field_terms.get(term.as_str()) else {
            continue;
        };
        let weight = *idf.get(term.as_str()).unwrap_or(&0.0);
        if weight <= 0.0 {
            // A term in every document. Recorded nowhere, because counting it
            // would let a ubiquitous word inflate coverage.
            continue;
        }
        let frequency = *frequency as f64;
        let contribution = weight * (frequency / (frequency + TF_SATURATION));
        hit_mass += contribution;
        matched.push((term.clone(), contribution));
    }
    matched.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    (
        (hit_mass / total_idf).min(1.0),
        matched.into_iter().map(|(term, _)| term).collect(),
    )
}

/// Coverage of one glob agreement. Depth saturates, and partial agreement is
/// discounted. Scoring and the rarity tie-break both use this, so a glob that
/// did not produce the score cannot win a tie.
fn glob_match_coverage(segments: usize, exact: bool) -> f64 {
    let depth = (segments as f64 / PATH_SATURATION_SEGMENTS as f64).min(1.0);
    if exact {
        depth.max(WILDCARD_EXACT_COVERAGE)
    } else {
        depth * CONTAINMENT_DISCOUNT
    }
}

/// Path agreement between a document's globs and the paths a query names.
///
/// Returns a 0..1 coverage and the glob matches behind it. Coverage is the best
/// single agreement rather than an average: a plan that touches one governed
/// directory and four ungoverned ones is still governed.
fn path_coverage(doc: &IndexedDocument, query_paths: &[String]) -> (f64, Vec<GlobMatch>) {
    if query_paths.is_empty() {
        // A plan that names no file still changes the repository, so a
        // document governing all of it applies to every plan.
        let whole_repository = doc.globs.iter().any(|glob| glob == "**" || glob == "**/*");
        let coverage = if whole_repository {
            WILDCARD_EXACT_COVERAGE
        } else {
            0.0
        };
        return (coverage, Vec::new());
    }
    let mut best = 0.0f64;
    let mut matches: Vec<GlobMatch> = Vec::new();
    for glob in doc.path_globs() {
        let literal: Vec<&str> = glob.literal_segments();
        let matcher = glob.matcher();
        for query_path in query_paths {
            let query_segments: Vec<&str> = query_path
                .split('/')
                .filter(|s| !s.is_empty() && *s != ".")
                .collect();
            let agreeing = literal
                .iter()
                .zip(query_segments.iter())
                .take_while(|(a, b)| a == b)
                .count();
            // Brace lists are expanded before compiling: `glob::Pattern` does
            // not understand `{ts,tsx}`, and compiling the braces as literals
            // would decline every real file, then `glob_declined` would
            // suppress the prefix that was the only remaining match.
            let answer = matcher.as_ref().map(|matches| matches(query_path));
            // A declared file with no extension git or the index recognizes
            // (`Dockerfile`, `mix.exs`) is rewritten to the directory glob
            // `Dockerfile/**`, which does not match the file itself. The rule
            // names that file, so it matches outright.
            let names_the_file = glob.pattern.strip_suffix("/**") == Some(query_path.as_str());
            let exact = answer == Some(true) || names_the_file;
            // Partial agreement, in the two directions it can run:
            //
            //   query is an ancestor of the glob's literal prefix -- a plan
            //     naming `app/lib` against a rule for `app/lib/*-screen.ts`.
            //     Still useful: the plan may well touch that subtree.
            //   the glob's literal prefix is an ancestor of the query -- a
            //     rule for `app/lib/*-screen.ts` against the file
            //     `app/lib/apiAuth.ts`.
            //
            // The second direction is only an inference about a path the glob
            // could have matched and did not. When the glob answered, it has
            // already decided: `app/lib/*-screen.{ts,tsx}` does not match
            // `apiAuth.ts`, and treating the shared `app/lib` prefix as
            // agreement overrides that answer with a guess. Measured on a
            // 187-document corpus, it made every rule whose glob began
            // `app/lib/` govern every file under `app/lib/`, so reading an
            // auth helper briefed three query-cache rules and three
            // Presenter-component rules, none of which applied to it.
            //
            // A glob that did not compile keeps the old behaviour in both
            // directions: with no pattern to consult there is no answer to
            // override, and a prefix is the only signal left.
            let descends = agreeing > 0 && agreeing == literal.len();
            // Only a file query is decided by the glob's answer. For a
            // directory the answer is about the directory itself:
            // `app/**/*.tsx` says no to `app/components`, yet a plan naming it
            // may well touch the files below.
            let names_a_file = std::path::Path::new(query_path).extension().is_some();
            let glob_declined = answer == Some(false) && names_a_file;
            let contained =
                agreeing > 0 && (agreeing == query_segments.len() || (descends && !glob_declined));
            if !contained && !exact {
                continue;
            }
            // Both kinds of agreement are scored by *depth*, never by the mere
            // fact of matching. A `**` glob matches anything below it, so
            // `infra/terraform/**` matches a Lambda file just as outright as
            // `infra/terraform/lambda/**` does; only depth separates the rule
            // that governs the exact directory from the one that governs the
            // whole tree. Partial agreement is discounted on top, because a
            // plan naming an ancestor of the rule's directory may never touch
            // that subtree at all.
            let segments = if exact {
                agreeing.max(literal.len())
            } else {
                agreeing
            };
            let coverage = glob_match_coverage(segments, exact);
            best = best.max(coverage);
            matches.push(GlobMatch {
                glob: glob.pattern.clone(),
                query_path: query_path.clone(),
                segments,
                exact,
                declared: doc.include_globs.contains(&glob.pattern),
            });
        }
    }
    matches.sort_by(|a, b| {
        b.segments
            .cmp(&a.segments)
            .then_with(|| b.exact.cmp(&a.exact))
            .then_with(|| a.glob.cmp(&b.glob))
    });
    matches.dedup();
    (best, matches)
}

fn index_document(doc: &RuleDocument, root: &std::path::Path) -> IndexedDocument {
    let extracted: DocumentSignals = signals::extract(doc);
    let mut field_terms: BTreeMap<Field, BTreeMap<String, u32>> = BTreeMap::new();
    field_terms.insert(Field::Scope, tally(extracted.scope_terms));
    field_terms.insert(Field::PathTerms, tally(extracted.path_terms));
    field_terms.insert(Field::Title, tally(extracted.title_terms));
    field_terms.insert(Field::Slug, tally(extracted.slug_terms));

    let declared: Vec<String> = extracted
        .declared_globs
        .into_iter()
        .map(|g| g.pattern)
        .collect();

    IndexedDocument {
        slug: doc.slug().unwrap_or("<unnamed>").to_string(),
        relative_path: doc
            .source_path
            .strip_prefix(root)
            .unwrap_or(&doc.source_path)
            .display()
            .to_string(),
        title: doc.title.clone(),
        adr: adr_key(doc.title.as_deref()),
        obligations: doc
            .rules
            .iter()
            .filter(|rule| matches!(rule.level, RuleLevel::Must | RuleLevel::MustNot))
            .count(),
        scope: doc.scope.clone(),
        globs: extracted.globs.into_iter().map(|g| g.pattern).collect(),
        adr_id: doc
            .meta
            .as_ref()
            .and_then(|m| m.adr_id.clone())
            .filter(|id| !id.trim().is_empty()),
        candidate_group_id: doc
            .meta
            .as_ref()
            .and_then(|m| m.candidate_group_id.clone())
            .filter(|id| !id.trim().is_empty()),
        // See [`signals::declared_root`] for when the root applies.
        root: signals::declared_root(doc).unwrap_or_default(),
        include_globs: declared,
        exclude_globs: extracted.excludes.into_iter().map(|g| g.pattern).collect(),
        languages: doc
            .meta
            .as_ref()
            .map(|m| m.languages.clone())
            .unwrap_or_default(),
        field_terms,
    }
}

/// The decision a document's title names, which is everything before the last
/// colon.
///
/// The aspect suffix is the last segment, so an earlier colon can remain part
/// of the decision's own name. A title with no colon names no decision — the
/// document stands alone. [`ScopeIndex::search_adrs`] groups it under its own
/// slug rather than inventing a shared key that would pool unrelated documents.
fn adr_key(title: Option<&str>) -> Option<String> {
    let (decision, _) = title?.rsplit_once(':')?;
    let decision = decision.trim();
    (!decision.is_empty()).then(|| decision.to_string())
}

/// Count occurrences into a sorted map — so a stored index is byte-stable for a
/// given rule set.
fn tally(terms: Vec<String>) -> BTreeMap<String, u32> {
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for term in terms {
        *counts.entry(term).or_insert(0) += 1;
    }
    counts
}

/// Deduplicate while preserving nothing but membership, for query terms.
fn dedup(terms: Vec<String>) -> Vec<String> {
    let set: BTreeSet<String> = terms.into_iter().collect();
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A field absent from a document's term map scores zero rather than
    /// panicking. An index deserialized from an older cache entry can be
    /// missing a field the current build knows about.
    #[test]
    fn test_term_coverage_of_an_absent_field_is_zero() {
        let idf: HashMap<&str, f64> = HashMap::from([("token", 1.0)]);
        let (coverage, matched) = term_coverage(None, &["token".to_string()], &idf, 1.0);
        assert_eq!(coverage, 0.0);
        assert!(matched.is_empty());
    }

    use std::path::{Path, PathBuf};

    use crate::rules::{parse_rule_document, RuleSetLoadReport};

    /// Helper: a rule document with the given title, scope sentence and verify
    /// body, named `<slug>.md` under a fixed root.
    fn doc(slug: &str, title: &str, scope: &str, verify: &str) -> RuleDocument {
        let text = format!(
            "# {title}\n\n{scope}\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n\n### Verify\n\n```bash\n{verify}\n```\n"
        );
        parse_rule_document(
            &PathBuf::from(format!("/repo/.actual/rules/{slug}.md")),
            &text,
        )
        .expect("fixture parses")
    }

    /// Helper: an index over the given documents, rooted at `/repo`.
    fn index_of(documents: Vec<RuleDocument>) -> ScopeIndex {
        let report = RuleSetLoadReport {
            rules_dir: PathBuf::from("/repo/.actual/rules"),
            documents,
            errors: Vec::new(),
            digest: String::new(),
        };
        ScopeIndex::build(&report, Path::new("/repo"), "fp".to_string())
    }

    /// Helper: a three-document corpus with one clear OAuth cluster, one
    /// Terraform document, and a shared `cross-cutting` prefix on every name.
    fn sample_index() -> ScopeIndex {
        index_of(vec![
            doc(
                "cross-cutting-token-signing-e410",
                "Adopt RS256: Token Signing",
                "These rules are ALWAYS ACTIVE for OAuth token issuance, token signing and token verification.",
                "grep -r \"jwt.sign\" services/auth/oauth/ --include=\"*.ts\"",
            ),
            doc(
                "cross-cutting-token-expiry-a1b2",
                "Adopt RS256: Token Expiry",
                "These rules are ALWAYS ACTIVE for OAuth token lifetime configuration.",
                "grep -r \"expiresIn\" services/auth/oauth/",
            ),
            doc(
                "cross-cutting-provider-pinning-c3d4",
                "Pin Terraform Providers",
                "These rules are ALWAYS ACTIVE for Terraform configuration in infra/terraform/.",
                "find infra/terraform -name '*.tf'",
            ),
        ])
    }

    /// Helper: the slugs of a search, in rank order.
    fn slugs(matches: &[Match]) -> Vec<&str> {
        matches.iter().map(|m| m.slug.as_str()).collect()
    }

    // ── building ─────────────────────────────────────────────────────────

    #[test]
    fn test_build_indexes_every_document_sorted_by_slug() {
        let index = sample_index();
        assert_eq!(index.len(), 3);
        assert!(!index.is_empty());
        assert_eq!(index.format_version, INDEX_FORMAT_VERSION);
        assert_eq!(index.content_digest, "fp");
        assert_eq!(
            index
                .documents
                .iter()
                .map(|d| d.slug.as_str())
                .collect::<Vec<_>>(),
            vec![
                "cross-cutting-provider-pinning-c3d4",
                "cross-cutting-token-expiry-a1b2",
                "cross-cutting-token-signing-e410",
            ]
        );
    }

    #[test]
    fn test_build_stores_paths_relative_to_the_scanned_root() {
        let index = sample_index();
        assert!(index
            .documents
            .iter()
            .all(|doc| doc.relative_path.starts_with(".actual/rules/")));
    }

    #[test]
    fn test_build_extracts_globs_and_extensions_onto_the_document() {
        let index = sample_index();
        let signing = index
            .documents
            .iter()
            .find(|d| d.slug.ends_with("e410"))
            .unwrap();
        assert_eq!(signing.globs, vec!["services/auth/oauth/**"]);
    }

    #[test]
    fn test_build_on_an_empty_rule_set() {
        let index = index_of(Vec::new());
        assert!(index.is_empty());
        assert_eq!(index.idf("anything"), 0.0);
        assert!(index.ubiquitous_terms().is_empty());
        assert!(index.search(&Query::new("a plan"), 5).is_empty());
    }

    // ── inverse document frequency ───────────────────────────────────────

    /// The whole answer to the dead filename prefix: a term on every document
    /// scores exactly zero, with no stopword entry naming it.
    #[test]
    fn test_idf_is_zero_for_a_term_in_every_document() {
        let index = sample_index();
        assert_eq!(index.idf("cross"), 0.0);
        assert_eq!(index.idf("cutting"), 0.0);
        assert!(index.idf("token") > 0.0);
    }

    #[test]
    fn test_idf_is_zero_for_an_absent_term() {
        assert_eq!(sample_index().idf("kubernetes"), 0.0);
    }

    #[test]
    fn test_idf_rises_as_a_term_gets_rarer() {
        let index = sample_index();
        // `terraform` is on one document, `token` on two.
        assert!(index.idf("terraform") > index.idf("token"));
    }

    // ── term_weight: IDF, and what replaces it when IDF cannot speak ────

    /// Above one document `term_weight` is inverse document frequency and
    /// nothing else, so none of the measured behaviour changes.
    #[test]
    fn test_term_weight_is_idf_on_a_corpus_that_can_discriminate() {
        let index = sample_index();
        for term in ["token", "terraform", "cross", "kubernetes"] {
            assert_eq!(index.term_weight(term), index.idf(term), "{term}");
        }
    }

    /// A one-document corpus scores `ln(1/1) == 0` for every term it holds, so
    /// IDF alone makes a freshly synced repository unsearchable. Each known
    /// term counts the same instead.
    #[test]
    fn test_term_weight_falls_back_to_uniform_on_a_single_document() {
        let index = index_of(vec![doc(
            "cross-cutting-token-signing-e410",
            "Adopt RS256: Token Signing",
            "These rules are ALWAYS ACTIVE for OAuth token signing.",
            "grep -r \"jwt.sign\" services/auth/oauth/",
        )]);
        assert_eq!(index.idf("token"), 0.0, "IDF is structurally zero here");
        assert_eq!(index.term_weight("token"), 1.0);
        // A term the corpus has never seen is still worth nothing, so an
        // unrelated plan cannot match by default.
        assert_eq!(index.term_weight("kubernetes"), 0.0);
    }

    /// The behaviour the fallback exists for: one rule, a plan that plainly
    /// matches it, and no path named. Before the fallback this returned
    /// nothing.
    #[test]
    fn test_a_single_document_corpus_is_searchable() {
        let index = index_of(vec![doc(
            "cross-cutting-token-signing-e410",
            "Adopt RS256: Token Signing",
            "These rules are ALWAYS ACTIVE for OAuth token signing.",
            "grep -r \"jwt.sign\" services/auth/oauth/",
        )]);

        let hits = index.search(&Query::new("rotate the OAuth token signing keypair"), 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slug, "cross-cutting-token-signing-e410");
        assert!(hits[0].score > 0.0);

        // An unrelated plan still selects nothing, so the fallback bought
        // recall without giving up the ability to say "no rule applies".
        assert!(index
            .search(&Query::new("kubernetes ingress controller"), 5)
            .is_empty());
    }

    /// An empty corpus has no terms, so nothing is worth anything and the
    /// single-document branch cannot divide by a corpus that is not there.
    #[test]
    fn test_term_weight_on_an_empty_corpus() {
        let index = index_of(Vec::new());
        assert_eq!(index.term_weight("token"), 0.0);
        assert!(index.search(&Query::new("token"), 5).is_empty());
    }

    /// The dead-prefix property is the reason IDF was not simply smoothed, so
    /// it is asserted next to the fallback that could have broken it.
    #[test]
    fn test_the_fallback_does_not_resurrect_a_ubiquitous_term() {
        let index = sample_index();
        assert_eq!(index.term_weight("cross"), 0.0);
        assert_eq!(index.term_weight("cutting"), 0.0);
    }

    /// Extensions are extracted so they never become path globs, and then
    /// dropped because nothing scores them. The diversion is the point, so it
    /// is asserted here now that no field records it.
    #[test]
    fn test_an_extension_filter_never_becomes_a_path_glob() {
        let index = index_of(vec![doc(
            "cross-cutting-token-signing-e410",
            "Adopt RS256: Token Signing",
            "These rules are ALWAYS ACTIVE for OAuth token signing.",
            "grep -r \"jwt.sign\" services/auth/oauth/ --include=\"*.ts\"",
        )]);
        let globs = &index.documents[0].globs;
        assert!(
            globs.iter().all(|g| !g.contains("*.ts")),
            "an extension filter leaked into the path globs: {globs:?}"
        );
        assert!(globs.iter().any(|g| g.starts_with("services/auth/oauth")));
    }

    #[test]
    fn test_ubiquitous_terms_lists_the_dead_prefix() {
        let index = sample_index();
        let ubiquitous = index.ubiquitous_terms();
        assert!(ubiquitous.contains(&"cross"));
        assert!(ubiquitous.contains(&"cutting"));
        assert!(!ubiquitous.contains(&"token"));
    }

    // ── searching ────────────────────────────────────────────────────────

    #[test]
    fn test_search_ranks_the_matching_cluster_first() {
        let index = sample_index();
        let hits = index.search(&Query::new("rotate the OAuth signing key"), 3);
        assert_eq!(hits[0].slug, "cross-cutting-token-signing-e410");
        assert!(hits[0].score > 0.0);
    }

    #[test]
    fn test_search_excludes_documents_that_match_nothing() {
        let index = sample_index();
        let hits = index.search(&Query::new("terraform provider version"), 10);
        assert_eq!(slugs(&hits), vec!["cross-cutting-provider-pinning-c3d4"]);
    }

    #[test]
    fn test_search_respects_the_limit() {
        let index = sample_index();
        assert_eq!(index.search(&Query::new("token"), 1).len(), 1);
        assert_eq!(index.search(&Query::new("token"), 0).len(), 0);
    }

    /// A query made only of terms every document carries must select nothing,
    /// rather than returning the whole corpus in filename order.
    #[test]
    fn test_search_on_ubiquitous_terms_alone_selects_nothing() {
        let index = sample_index();
        assert!(index
            .search(&Query::new("cross cutting rules"), 10)
            .is_empty());
    }

    #[test]
    fn test_search_is_deterministic_and_breaks_ties_on_slug() {
        let index = sample_index();
        let query = Query::new("token");
        let first = index.search(&query, 10);
        for _ in 0..5 {
            assert_eq!(index.search(&query, 10), first);
        }
        // Equal-scoring documents come back in slug order.
        let scores: Vec<f64> = first.iter().map(|m| m.score).collect();
        for pair in scores.windows(2) {
            assert!(pair[0] >= pair[1], "not sorted by descending score");
        }
    }

    /// Term frequency, not just rarity: a document that says `token` three
    /// times outranks one that says it once, all else equal.
    #[test]
    fn test_search_prefers_the_document_that_says_the_term_more_often() {
        let index = index_of(vec![
            doc(
                "a-often-1111",
                "Tokens",
                "These rules are ALWAYS ACTIVE for token issuance, token signing and token expiry.",
                "echo x",
            ),
            doc(
                "b-once-2222",
                "Tokens",
                "These rules are ALWAYS ACTIVE for token issuance.",
                "echo x",
            ),
            // A third document that never says `token`, so the term is rare
            // rather than ubiquitous and carries a non-zero weight.
            doc(
                "c-other-3333",
                "Terraform",
                "These rules are ALWAYS ACTIVE for Terraform configuration.",
                "echo x",
            ),
        ]);
        let hits = index.search(&Query::new("token"), 3);
        assert_eq!(hits[0].slug, "a-often-1111");
        assert!(hits[0].score > hits[1].score);
    }

    // ── explanation ──────────────────────────────────────────────────────

    #[test]
    fn test_match_reports_contributions_strongest_first() {
        let index = sample_index();
        let hits = index.search(&Query::new("OAuth token signing"), 1);
        let contributions = &hits[0].contributions;
        assert!(!contributions.is_empty());
        for pair in contributions.windows(2) {
            assert!(pair[0].weighted >= pair[1].weighted);
        }
        let scope = contributions
            .iter()
            .find(|c| c.field == Field::Scope)
            .unwrap();
        assert!(scope.matched.contains(&"token".to_string()));
        assert!(scope.coverage > 0.0 && scope.coverage <= 1.0);
    }

    /// A ubiquitous term is never listed as evidence, because counting it would
    /// let a word that discriminates nothing appear to justify a rank.
    #[test]
    fn test_match_never_credits_a_ubiquitous_term() {
        let index = sample_index();
        let hits = index.search(&Query::new("cross cutting token"), 3);
        for hit in &hits {
            for contribution in &hit.contributions {
                assert!(!contribution.matched.contains(&"cross".to_string()));
            }
        }
    }

    // ── path matching ────────────────────────────────────────────────────

    #[test]
    fn test_search_scores_a_path_the_query_names() {
        let index = sample_index();
        let query = Query::new("change signing")
            .with_paths(vec!["services/auth/oauth/token.ts".to_string()]);
        let hits = index.search(&query, 3);
        assert_eq!(hits[0].slug, "cross-cutting-token-signing-e410");
        let glob = &hits[0].matched_globs[0];
        assert_eq!(glob.glob, "services/auth/oauth/**");
        assert!(glob.exact);
    }

    /// Both directions matter: at plan time the author may be broader or
    /// narrower than the rule file.
    #[test]
    fn test_path_coverage_matches_an_ancestor_and_a_descendant() {
        let index = sample_index();
        let signing = index
            .documents
            .iter()
            .find(|d| d.slug.ends_with("e410"))
            .unwrap();

        // Descendant of the rule's directory: an outright glob match, scored
        // at the glob's own depth of three segments.
        let (deep, deep_globs) =
            path_coverage(signing, &["services/auth/oauth/jwks/keys.ts".to_string()]);
        assert!(deep_globs[0].exact);
        assert_eq!(deep_globs[0].segments, 3);
        assert_eq!(deep, 3.0 / PATH_SATURATION_SEGMENTS as f64);

        // Ancestor of it: partial agreement, discounted.
        let (shallow, shallow_globs) = path_coverage(signing, &["services/auth".to_string()]);
        assert!(!shallow_globs[0].exact);
        assert!(shallow > 0.0 && shallow < deep);
    }

    /// A glob that answered no is not overruled by a shared prefix.
    ///
    /// `app/lib/*-screen.{ts,tsx}` does not match `app/lib/apiAuth.ts`, and the
    /// two sharing their first two segments is not evidence that it does.
    /// The verify body names no path: `grep … app/lib/` would harvest
    /// `app/lib/**` and mask both the exact match and the decline.
    ///
    /// The ancestor direction is untouched: a plan naming a directory above
    /// the rule's own still agrees partially, because it may yet touch it.
    #[test]
    fn test_a_compiled_glob_that_declines_is_not_overruled_by_a_prefix() {
        let index = index_of(vec![doc(
            "app-screens-1234",
            "Screens",
            "These rules are ALWAYS ACTIVE for all code matching: app/lib/*-screen.{ts,tsx}",
            "",
        )]);
        let screens = &index.documents[0];
        assert_eq!(
            screens
                .path_globs()
                .map(|g| g.pattern.clone())
                .collect::<Vec<_>>(),
            vec!["app/lib/*-screen.{ts,tsx}"],
            "the brace list is the only glob, so coverage cannot hide behind app/lib/**"
        );

        let (named, named_globs) = path_coverage(screens, &["app/lib/stats-screen.ts".to_string()]);
        assert!(named > 0.0);
        assert!(named_globs
            .iter()
            .any(|g| g.exact && g.glob == "app/lib/*-screen.{ts,tsx}"));

        let (tsx, tsx_globs) = path_coverage(screens, &["app/lib/stats-screen.tsx".to_string()]);
        assert!(tsx > 0.0);
        assert!(tsx_globs.iter().any(|g| g.exact));

        assert_eq!(
            path_coverage(screens, &["app/lib/apiAuth.ts".to_string()]).0,
            0.0,
            "a sibling the brace list declined is not pulled back by the shared prefix"
        );

        // An ancestor still agrees partially: a plan naming `app/lib` may
        // touch the screen helpers below it.
        let (ancestor, _) = path_coverage(screens, &["app/lib".to_string()]);
        assert!(ancestor > 0.0);
    }

    /// A directory query below a filename-tailed glob keeps its prefix credit:
    /// the glob's "no" is about the directory path, not the files beneath it.
    #[test]
    fn test_a_directory_query_below_a_filename_tailed_glob_keeps_prefix_credit() {
        let index = index_of(vec![doc(
            "app-tsx-1234",
            "Tsx",
            "These rules are ALWAYS ACTIVE for all code matching: app/**/*.tsx",
            "",
        )]);
        let tsx = &index.documents[0];
        let (dir, _) = path_coverage(tsx, &["app/components".to_string()]);
        assert!(
            dir > 0.0,
            "a plan naming app/components may touch .tsx files"
        );
        assert_eq!(
            path_coverage(tsx, &["app/components/util.ts".to_string()]).0,
            0.0,
            "a file the glob declined is still declined"
        );
    }

    #[test]
    fn test_path_coverage_is_zero_without_query_paths_or_agreement() {
        let index = sample_index();
        let signing = index
            .documents
            .iter()
            .find(|d| d.slug.ends_with("e410"))
            .unwrap();
        assert_eq!(path_coverage(signing, &[]).0, 0.0);
        assert_eq!(
            path_coverage(signing, &["web/app/page.tsx".to_string()]).0,
            0.0
        );
    }

    /// An exact glob match is complete evidence and beats deeper-but-partial
    /// agreement, which is what keeps a rule scoped to the exact directory
    /// above one scoped to the whole tree.
    #[test]
    fn test_exact_match_outscores_containment() {
        let index = index_of(vec![
            doc(
                "narrow-1111",
                "Narrow",
                "Scope.",
                "grep -r x infra/terraform/lambda/",
            ),
            doc(
                "broad-2222",
                "Broad",
                "Scope.",
                "grep -r x infra/terraform/",
            ),
        ]);
        let query = Query::new("a change")
            .with_paths(vec!["infra/terraform/lambda/reports.tf".to_string()]);
        let hits = index.search(&query, 2);
        assert_eq!(hits[0].slug, "narrow-1111");
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn test_query_reads_paths_out_of_the_plan_prose() {
        let query = Query::new("update services/auth/oauth/token.ts to rotate keys");
        assert_eq!(query.all_paths(), vec!["services/auth/oauth/token.ts"]);
    }

    #[test]
    fn test_query_merges_explicit_paths_and_prose_paths_without_duplicates() {
        let query = Query::new("touch backend/db/ again")
            .with_paths(vec!["backend/db/".to_string(), "web/app".to_string()]);
        assert_eq!(query.all_paths(), vec!["backend/db", "web/app"]);
    }

    #[test]
    fn test_query_without_paths_is_empty() {
        assert!(Query::new("no paths here").all_paths().is_empty());
        assert_eq!(Query::default().text, "");
    }

    // ── the score floor ──────────────────────────────────────────────────

    /// Helper: the scores a path-only query produces against the sample
    /// corpus, so a floor can be set relative to real numbers rather than
    /// guessed.
    fn oauth_path_query() -> Query {
        Query::new("").with_paths(["services/auth/oauth/token.ts".to_string()])
    }

    /// A floor above everything returns nothing: abstention, not the least
    /// bad few.
    #[test]
    fn test_min_score_above_every_score_selects_nothing() {
        let index = sample_index();
        let top = index.search(&oauth_path_query(), 5)[0].score;

        let hits = index.search(&oauth_path_query().with_min_score(top + 0.01), 5);

        assert!(hits.is_empty());
    }

    /// The floor is inclusive, so a document scoring exactly the floor is
    /// kept. A floor set from an observed score would otherwise drop the very
    /// document it was read from.
    #[test]
    fn test_min_score_keeps_a_document_scoring_exactly_the_floor() {
        let index = sample_index();
        let top = index.search(&oauth_path_query(), 5)[0].score;

        let hits = index.search(&oauth_path_query().with_min_score(top), 5);

        assert!(!hits.is_empty());
        assert!(hits.iter().all(|hit| hit.score >= top));
    }

    /// A floor between the best and worst score keeps the better documents
    /// and drops the rest.
    #[test]
    fn test_min_score_drops_only_what_scores_below_it() {
        let index = sample_index();
        let query = Query::new("OAuth token signing and terraform providers");
        let all = index.search(&query, index.len());
        assert!(all.len() > 1, "fixture must spread scores");
        let floor = all[all.len() - 1].score + 0.001;

        let hits = index.search(&query.clone().with_min_score(floor), index.len());

        assert_eq!(hits.len(), all.len() - 1);
        assert!(hits.iter().all(|hit| hit.score >= floor));
    }

    /// Zero, the default, is not a floor: everything that scored at all is
    /// still returned.
    #[test]
    fn test_min_score_of_zero_keeps_every_scoring_document() {
        let index = sample_index();
        let query = Query::new("OAuth token signing");

        assert_eq!(
            index.search(&query, 5),
            index.search(&query.clone().with_min_score(0.0), 5)
        );
    }

    /// The floor applies before grouping too, so a decision whose documents
    /// all fall below it does not appear.
    #[test]
    fn test_min_score_applies_to_grouped_selection() {
        let index = sample_index();
        let top = index.search(&oauth_path_query(), 5)[0].score;

        assert!(!index.search_adrs(&oauth_path_query(), 5).is_empty());
        assert!(index
            .search_adrs(&oauth_path_query().with_min_score(top + 0.01), 5)
            .is_empty());
    }

    // ── decisions ────────────────────────────────────────────────────────

    /// A title's decision name is everything before the last colon; the
    /// aspect suffix after it is what distinguishes siblings.
    #[test]
    fn test_adr_key_is_the_title_prefix() {
        assert_eq!(
            adr_key(Some("Adopt RS256: Token Signing")).as_deref(),
            Some("Adopt RS256")
        );
    }

    /// A colon inside the decision title is part of its identity, not the
    /// aspect separator. Splitting at the first colon would merge distinct
    /// decisions such as `Cache: Use Redis` and `Cache: Use Memcached`.
    #[test]
    fn test_adr_key_preserves_colons_in_the_decision_title() {
        assert_eq!(
            adr_key(Some("Cache: Use Redis: Reads")).as_deref(),
            Some("Cache: Use Redis")
        );
        assert_eq!(
            adr_key(Some("Cache: Use Memcached: Reads")).as_deref(),
            Some("Cache: Use Memcached")
        );
    }

    /// A title naming no decision, or none at all, yields no key — the
    /// document stands alone rather than joining a pool of unrelated rules.
    #[test]
    fn test_adr_key_is_absent_without_a_named_decision() {
        assert_eq!(adr_key(Some("Pin Terraform Providers")), None);
        assert_eq!(adr_key(Some(":  aspect only")), None);
        assert_eq!(adr_key(None), None);
    }

    /// Building an index derives the key once per document, so a query never
    /// re-parses titles.
    #[test]
    fn test_build_derives_the_decision_key() {
        let index = sample_index();
        let keyed: Vec<(&str, Option<&str>)> = index
            .documents
            .iter()
            .map(|d| (d.slug.as_str(), d.adr.as_deref()))
            .collect();
        assert_eq!(
            keyed,
            vec![
                // `Pin Terraform Providers` names no decision: no colon.
                ("cross-cutting-provider-pinning-c3d4", None),
                ("cross-cutting-token-expiry-a1b2", Some("Adopt RS256")),
                ("cross-cutting-token-signing-e410", Some("Adopt RS256")),
            ]
        );
    }

    /// Sibling documents of one decision collapse into a single group, ranked
    /// at their best document's score, and the group keeps every one of them.
    #[test]
    fn test_search_adrs_groups_siblings_of_one_decision() {
        let index = sample_index();
        let groups = index.search_adrs(&Query::new("OAuth token signing"), 5);

        assert_eq!(groups[0].title.as_deref(), Some("Adopt RS256"));
        assert_eq!(groups[0].documents.len(), 2);
        assert_eq!(groups[0].score, groups[0].documents[0].score);
        assert!(groups[0].documents[0].score >= groups[0].documents[1].score);
    }

    /// The cap counts decisions, not documents: one decision's siblings can
    /// fill any number of document slots without crowding out the next
    /// decision, which is the whole point of grouping.
    #[test]
    fn test_search_adrs_limit_counts_decisions() {
        let index = sample_index();
        // A path both RS256 siblings glob, so one decision holds two documents.
        let query = Query::new("").with_paths(["services/auth/oauth/token.ts".to_string()]);
        let groups = index.search_adrs(&query, 1);

        assert_eq!(groups.len(), 1);
        // The one decision keeps both its siblings: the cap did not spend
        // itself on documents.
        assert_eq!(groups[0].documents.len(), 2);
    }

    /// A document whose title names no decision is its own group, keyed by
    /// slug, rather than pooled with every other unnamed document.
    #[test]
    fn test_search_adrs_gives_an_unnamed_document_its_own_group() {
        let index = index_of(vec![
            doc(
                "cross-cutting-standalone-a1b2",
                "Pin Terraform Providers",
                "These rules are ALWAYS ACTIVE for Terraform configuration in infra/terraform/.",
                "find infra/terraform -name '*.tf'",
            ),
            doc(
                "cross-cutting-other-c3d4",
                "Lock Terraform State",
                "These rules are ALWAYS ACTIVE for Terraform state in infra/terraform/.",
                "find infra/terraform -name '*.tfstate'",
            ),
        ]);
        // Matched on the path both documents glob: `terraform` is in every
        // title here, so its IDF is zero and a word query would match nothing.
        let query = Query::new("").with_paths(["infra/terraform/main.tf".to_string()]);
        let groups = index.search_adrs(&query, 5);

        assert_eq!(groups.len(), 2);
        for group in &groups {
            assert_eq!(group.title, None);
            assert_eq!(group.documents.len(), 1);
            assert_eq!(group.key, group.documents[0].slug);
        }
    }

    /// Decisions appear where their best document ranked, while later
    /// documents preserve their relative order inside that decision. Making
    /// groups contiguous deliberately changes a flattened interleaved order.
    #[test]
    fn test_group_matches_preserves_group_and_within_group_rank_order() {
        let hit = |slug: &str, adr: &str, score: f64| Match {
            slug: slug.to_string(),
            relative_path: format!(".actual/rules/{slug}.md"),
            title: Some(format!("{adr}: aspect")),
            root: None,
            adr: Some(adr.to_string()),
            adr_id: None,
            candidate_group_id: None,
            score,
            contributions: Vec::new(),
            matched_globs: Vec::new(),
        };
        let matches = vec![
            hit("a-first", "Decision A", 3.0),
            hit("b-first", "Decision B", 2.0),
            hit("a-second", "Decision A", 1.0),
        ];

        let groups = group_matches(matches.clone(), 5);

        assert_eq!(
            groups
                .iter()
                .map(|group| group.key.as_str())
                .collect::<Vec<_>>(),
            vec!["Decision A", "Decision B"]
        );
        assert_eq!(
            groups[0]
                .documents
                .iter()
                .map(|document| document.slug.as_str())
                .collect::<Vec<_>>(),
            vec!["a-first", "a-second"]
        );
        assert_eq!(groups[0].score, 3.0);
        assert_eq!(groups[1].documents[0].slug, "b-first");
        assert_eq!(groups, group_matches(matches, 5));
    }

    /// Helper: a document stating `rules`, one bullet per line, with no
    /// verify block.
    fn ruled(slug: &str, title: &str, rules: &str) -> RuleDocument {
        parse_rule_document(
            &PathBuf::from(format!("/repo/.actual/rules/{slug}.md")),
            &format!(
                "# {title}\n\nThese rules are ALWAYS ACTIVE everywhere.\n\n### Rules\n\n{rules}\n"
            ),
        )
        .expect("fixture parses")
    }

    /// Only MUST and MUST NOT rules are obligations; advice is not.
    #[test]
    fn test_build_counts_each_documents_obligations() {
        let index = index_of(vec![ruled(
            "mixed",
            "Mixed",
            "- **R-1** MUST: a.\n- **R-2** MUST NOT: b.\n- **R-3** SHOULD: c.\n- **R-4** MAY: d.",
        )]);
        assert_eq!(index.documents[0].obligations, 2);
    }

    /// Siblings of one decision count once, and a document whose title names
    /// no decision counts on its own.
    #[test]
    fn test_decision_count_groups_siblings_and_counts_an_unnamed_document_alone() {
        let index = sample_index();
        assert_eq!(index.decision_count(), 2);
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["Adopt RS256", "cross-cutting-provider-pinning-c3d4"]
        );
    }

    /// A decision counts once any of its documents states an obligation, in
    /// either polarity, and a decision stating only advice never counts,
    /// because a brief would have nothing to say about it.
    #[test]
    fn test_decision_count_leaves_out_decisions_that_state_only_advice() {
        let advice = ruled(
            "caching-reads",
            "Advise Caching: Reads",
            "- **R-1** SHOULD: cache reads.\n- **R-2** MAY: warm the cache.",
        );
        let index = index_of(vec![
            advice.clone(),
            ruled(
                "signing-rotation",
                "Adopt RS256: Rotation",
                "- **R-1** SHOULD: rotate quarterly.",
            ),
            ruled(
                "signing-algorithm",
                "Adopt RS256: Algorithm",
                "- **R-1** MUST: sign with RS256.",
            ),
            ruled(
                "provider-pinning",
                "Pin Providers",
                "- **R-1** MUST NOT: float a provider version.",
            ),
        ]);

        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["Adopt RS256", "provider-pinning"]
        );
        assert_eq!(index.decision_count(), 2);
        // The same line a brief draws: it has nothing to say about advice.
        let briefed = crate::rules::brief::BriefDecision {
            heading: "Advise Caching",
            documents: vec![&advice],
        };
        assert_eq!(
            crate::rules::brief::render_brief(
                "src/cache.rs",
                &[briefed],
                8,
                crate::rules::brief::DEFAULT_MAX_CHARS
            ),
            None
        );
    }

    /// Every decision a search can return is one the count holds, under the
    /// same key: the X a brief records is always part of the Y.
    #[test]
    fn test_every_searched_decision_is_a_counted_decision() {
        let index = sample_index();
        let everything = Query::new("").with_paths([
            "services/auth/oauth/token.ts".to_string(),
            "infra/terraform/main.tf".to_string(),
        ]);
        let searched: BTreeSet<String> = index
            .search_adrs(&everything, 10)
            .into_iter()
            .map(|group| group.key)
            .collect();

        assert_eq!(searched, index.decision_keys());
    }

    #[test]
    fn test_an_empty_index_counts_no_decisions() {
        assert_eq!(index_of(Vec::new()).decision_count(), 0);
    }

    /// Nothing matching means no groups, not an empty group.
    #[test]
    fn test_search_adrs_returns_nothing_when_no_document_matches() {
        let index = sample_index();
        assert!(index
            .search_adrs(&Query::new("kubernetes ingress"), 5)
            .is_empty());
    }

    // ── tie-breaking ─────────────────────────────────────────────────────

    /// Helper: a document declaring exactly `globs` and no terms, so a
    /// path-only query scores it on path agreement alone and ties are exact.
    fn globbed(slug: &str, globs: &[&str]) -> IndexedDocument {
        IndexedDocument {
            slug: slug.to_string(),
            relative_path: format!(".actual/rules/{slug}.md"),
            title: None,
            adr: None,
            obligations: 1,
            scope: None,
            globs: globs.iter().map(|g| g.to_string()).collect(),
            adr_id: None,
            candidate_group_id: None,
            root: String::new(),
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            languages: Vec::new(),
            field_terms: BTreeMap::new(),
        }
    }

    /// Helper: an index over hand-built documents.
    fn index_with(documents: Vec<IndexedDocument>) -> ScopeIndex {
        ScopeIndex {
            format_version: INDEX_FORMAT_VERSION,
            content_digest: "fp".to_string(),
            documents,
            document_frequency: BTreeMap::new(),
            inactive_documents: 0,
        }
    }

    /// Helper: a path-only query for one file under `services/api/`.
    fn api_file() -> Query {
        Query::new("").with_paths(["services/api/handlers/orders.ts".to_string()])
    }

    /// Among equal scores, a document whose matched glob few documents declare
    /// outranks one whose glob many share — even when its slug sorts last.
    #[test]
    fn test_ties_prefer_the_rarest_matched_glob() {
        let index = index_with(vec![
            globbed("a-shared-one", &["services/api/**"]),
            globbed("b-shared-two", &["services/api/**"]),
            globbed("z-rare", &["services/api/*/*.ts"]),
        ]);
        let hits = index.search(&api_file(), 3);
        assert!(
            hits.iter().all(|h| h.score == hits[0].score),
            "fixture must tie"
        );
        assert_eq!(slugs(&hits), ["z-rare", "a-shared-one", "b-shared-two"]);
    }

    /// When two globs tie for the coverage that produced the score, the rarer
    /// one still wins the tie-break.
    #[test]
    fn test_rarity_counts_every_glob_that_tied_for_best_coverage() {
        let index = index_with(vec![
            globbed("a-shared", &["services/api/**"]),
            globbed("b-shared", &["services/api/**"]),
            globbed("z-both", &["services/api/**", "services/api/*/*.ts"]),
        ]);
        let hits = index.search(&api_file(), 3);
        assert!(
            hits.iter().all(|h| h.score == hits[0].score),
            "fixture must tie"
        );
        assert_eq!(slugs(&hits)[0], "z-both");
    }

    /// A rarer glob that agrees more weakly than the glob behind the score does
    /// not win the tie. Breadth then demotes the document that declared it.
    #[test]
    fn test_rarity_ignores_a_weaker_matching_glob() {
        let index = index_with(vec![
            globbed("a-shared", &["services/api/handlers/**"]),
            globbed("b-shared", &["services/api/handlers/**"]),
            globbed(
                "z-shared-plus-parent",
                &["services/api/handlers/**", "services/**"],
            ),
        ]);
        let hits = index.search(&api_file(), 3);
        assert!(
            hits.iter().all(|h| h.score == hits[0].score),
            "fixture must tie"
        );
        assert_eq!(
            slugs(&hits),
            ["a-shared", "b-shared", "z-shared-plus-parent"]
        );
    }

    /// Among equal scores and equally rare globs, the document declaring fewer
    /// globs is narrower and ranks first.
    #[test]
    fn test_ties_prefer_the_narrower_document() {
        let index = index_with(vec![
            globbed("a-broad", &["services/api/**", "infra/**", "web/**"]),
            globbed("z-narrow", &["services/api/**"]),
        ]);
        let hits = index.search(&api_file(), 2);
        assert_eq!(hits[0].score, hits[1].score, "fixture must tie");
        assert_eq!(slugs(&hits), ["z-narrow", "a-broad"]);
    }

    /// Rarity is the first tie-break and breadth the second: a rare glob on a
    /// broad document still beats a common glob on a narrow one.
    #[test]
    fn test_glob_rarity_outranks_document_breadth() {
        let index = index_with(vec![
            globbed("a-common-narrow", &["services/api/**"]),
            globbed("b-common-narrow", &["services/api/**"]),
            globbed(
                "z-rare-broad",
                &["services/api/*/*.ts", "infra/**", "web/**"],
            ),
        ]);
        let hits = index.search(&api_file(), 3);
        assert_eq!(slugs(&hits)[0], "z-rare-broad");
    }

    /// Tie-breaks never override score: a deeper, better-agreeing glob wins
    /// regardless of how common it is.
    #[test]
    fn test_tie_breaks_never_override_a_higher_score() {
        let index = index_with(vec![
            globbed("a-deep-common", &["services/api/handlers/**"]),
            globbed("b-deep-common", &["services/api/handlers/**"]),
            globbed("z-shallow-rare", &["services/**"]),
        ]);
        let hits = index.search(&api_file(), 3);
        assert!(hits[0].score > hits[2].score);
        assert_eq!(
            slugs(&hits),
            ["a-deep-common", "b-deep-common", "z-shallow-rare"]
        );
    }

    /// When every tie-break is equal, slug still decides, so order stays
    /// deterministic.
    #[test]
    fn test_full_ties_fall_back_to_slug() {
        let index = index_with(vec![
            globbed("c-third", &["services/api/**"]),
            globbed("a-first", &["services/api/**"]),
            globbed("b-second", &["services/api/**"]),
        ]);
        let hits = index.search(&api_file(), 3);
        assert_eq!(slugs(&hits), ["a-first", "b-second", "c-third"]);
        assert_eq!(index.search(&api_file(), 3), hits);
    }

    /// Path evidence on an equal word score outranks a match that agreed with
    /// no query path, even when slug would put the words-only document first.
    /// Path is zeroed so the extra glob cannot change the score.
    #[test]
    fn test_path_evidence_outranks_a_words_only_tie() {
        let index = index_of(vec![
            doc(
                "a-words-only-aaaa",
                "Token",
                "These rules are ALWAYS ACTIVE for token handling.",
                "grep -r x web/app/",
            ),
            doc(
                "z-with-path-bbbb",
                "Token",
                "These rules are ALWAYS ACTIVE for token handling.",
                "grep -r x services/api/handlers/",
            ),
            doc(
                "decoy-cccc",
                "Pin Terraform Providers",
                "These rules are ALWAYS ACTIVE for Terraform configuration.",
                "find infra/terraform -name '*.tf'",
            ),
        ]);
        let query = Query::new("token").with_paths(["services/api/handlers/orders.ts".to_string()]);
        let hits = index.search_weighted(&query, 2, &Weights::default().without(Field::Path));
        assert_eq!(hits[0].score, hits[1].score, "fixture must tie");
        assert_eq!(slugs(&hits), ["z-with-path-bbbb", "a-words-only-aaaa"]);
    }

    /// A document that declares a glob outranks an unscoped sibling on an
    /// equal word score, even when neither matched a query path.
    #[test]
    fn test_declared_globs_outrank_an_unscoped_tie() {
        let index = index_of(vec![
            doc(
                "a-unscoped-aaaa",
                "Token",
                "These rules are ALWAYS ACTIVE for token handling.",
                "echo ok",
            ),
            doc(
                "z-scoped-bbbb",
                "Token",
                "These rules are ALWAYS ACTIVE for token handling.",
                "grep -r x services/api/",
            ),
            doc(
                "decoy-cccc",
                "Pin Terraform Providers",
                "These rules are ALWAYS ACTIVE for Terraform configuration.",
                "find infra/terraform -name '*.tf'",
            ),
        ]);
        let hits = index.search(&Query::new("token"), 2);
        assert_eq!(hits[0].score, hits[1].score, "fixture must tie");
        assert_eq!(slugs(&hits), ["z-scoped-bbbb", "a-unscoped-aaaa"]);
    }

    /// A match with no path evidence, and a document declaring no globs, have
    /// nothing to be specific about: both sort after anything that does.
    #[test]
    fn test_unscoped_matches_sort_last_on_tie_breaks() {
        let frequency: HashMap<&str, usize> = HashMap::from([("services/api/**", 2)]);
        let declared: HashMap<&str, usize> = HashMap::from([("scoped", 1), ("unscoped", 0)]);
        let with_path = Match {
            slug: "scoped".to_string(),
            relative_path: String::new(),
            title: None,
            root: None,
            adr: None,
            adr_id: None,
            candidate_group_id: None,
            score: 1.0,
            contributions: Vec::new(),
            matched_globs: vec![GlobMatch {
                glob: "services/api/**".to_string(),
                query_path: "services/api/x.ts".to_string(),
                segments: 2,
                exact: true,
                declared: false,
            }],
        };
        let words_only = Match {
            slug: "unscoped".to_string(),
            matched_globs: Vec::new(),
            ..with_path.clone()
        };
        assert_eq!(rarest_matched_glob(&with_path, &frequency), 2);
        assert_eq!(rarest_matched_glob(&words_only, &frequency), usize::MAX);
        assert_eq!(scope_breadth(&with_path, &declared), 1);
        assert_eq!(scope_breadth(&words_only, &declared), usize::MAX);
    }

    /// Glob frequency and breadth both count distinct patterns: a document
    /// repeating a glob counts once, so it ties a sibling that listed it once
    /// and falls through to slug.
    #[test]
    fn test_glob_document_frequency_counts_each_document_once() {
        let index = index_with(vec![
            globbed("z-duped", &["services/api/**", "services/api/**"]),
            globbed("a-once", &["services/api/**"]),
        ]);
        let frequency = index.glob_document_frequency();
        assert_eq!(frequency.get("services/api/**"), Some(&2));
        let hits = index.search(&api_file(), 2);
        assert_eq!(hits[0].score, hits[1].score, "fixture must tie");
        assert_eq!(slugs(&hits), ["a-once", "z-duped"]);
    }

    // ── weights ──────────────────────────────────────────────────────────

    #[test]
    fn test_default_weights_rank_evidence_above_prose_above_filename() {
        let weights = Weights::default();
        assert!(weights.get(Field::Path) > weights.get(Field::Scope));
        assert!(weights.get(Field::Scope) > weights.get(Field::Title));
        assert!(weights.get(Field::Title) > weights.get(Field::Slug));
    }

    #[test]
    fn test_without_zeroes_exactly_one_field() {
        for field in Field::ALL {
            let weights = Weights::default().without(*field);
            assert_eq!(weights.get(*field), 0.0, "{} not zeroed", field.as_str());
            for other in Field::ALL.iter().filter(|f| *f != field) {
                assert_eq!(weights.get(*other), Weights::default().get(*other));
            }
        }
    }

    #[test]
    fn test_search_weighted_drops_a_disabled_field_from_the_explanation() {
        let index = sample_index();
        let query = Query::new("OAuth token signing");
        let hits = index.search_weighted(&query, 3, &Weights::default().without(Field::Scope));
        assert!(hits
            .iter()
            .all(|hit| hit.contributions.iter().all(|c| c.field != Field::Scope)));
    }

    #[test]
    fn test_search_with_every_field_disabled_selects_nothing() {
        let index = sample_index();
        let mut weights = Weights::default();
        for field in Field::ALL {
            weights = weights.without(*field);
        }
        assert!(index
            .search_weighted(&Query::new("token"), 5, &weights)
            .is_empty());
    }

    #[test]
    fn test_field_names_are_stable() {
        let names: Vec<&str> = Field::ALL.iter().map(|f| f.as_str()).collect();
        assert_eq!(names, vec!["path", "scope", "path-terms", "title", "slug"]);
        assert_eq!(
            serde_json::to_string(&Field::PathTerms).unwrap(),
            "\"path_terms\""
        );
    }

    // ── serialization ────────────────────────────────────────────────────

    /// The index is cached as JSON, so a round trip must be lossless — a lossy
    /// one would silently degrade every cache hit.
    #[test]
    fn test_index_serde_round_trip_is_lossless() {
        let index = sample_index();
        let json = serde_json::to_string(&index).unwrap();
        let back: ScopeIndex = serde_json::from_str(&json).unwrap();
        assert_eq!(back, index);
        assert_eq!(
            back.search(&Query::new("token signing"), 5),
            index.search(&Query::new("token signing"), 5)
        );
    }

    /// Two builds of the same rule set must serialize byte-identically, or the
    /// cache churns for no reason.
    #[test]
    fn test_index_serialization_is_byte_stable() {
        let a = serde_json::to_string(&sample_index()).unwrap();
        let b = serde_json::to_string(&sample_index()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn test_match_is_serializable() {
        let index = sample_index();
        let hits = index.search(&Query::new("OAuth token"), 1);
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&hits).unwrap()).unwrap();
        assert!(value[0]["slug"].is_string());
        assert!(value[0]["score"].is_number());
        assert!(value[0]["contributions"][0]["field"].is_string());
    }

    // ── v2 root-relative scope and excludes ──────────────────────────────

    /// Helper: a v2 document rooted at `root` declaring `paths`, with a title
    /// and scope sentence that share no words with the path-only queries below.
    fn v2_doc(slug: &str, root: &str, paths: &[&str]) -> RuleDocument {
        let paths: String = paths.iter().map(|p| format!("      - \"{p}\"\n")).collect();
        let text = format!(
            "---\nversion: 2\nname: {slug}\nmetadata:\n  actual:\n    adr_id: id-{slug}\n  scope:\n    root: {root}\n    paths:\n{paths}    languages:\n      - typescript\n---\n\n# Quux\n\nScope: applies to the lot.\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n"
        );
        parse_rule_document(
            &PathBuf::from(format!("/repo/.actual/rules/{slug}.md")),
            &text,
        )
        .expect("fixture parses")
    }

    fn slugs_for(index: &ScopeIndex, path: &str) -> Vec<String> {
        index
            .search(&Query::new("").with_paths([path.to_string()]), 10)
            .into_iter()
            .map(|hit| hit.slug)
            .collect()
    }

    /// A rooted header with no `paths` takes its globs from Verify, which are
    /// repository-relative, so the root must not shut the document out of a
    /// Verify path that sits outside it.
    #[test]
    fn test_root_without_declared_paths_does_not_block_verify_globs() {
        let text = "---\nversion: 2\nname: shared-rules\nmetadata:\n  actual:\n    adr_id: id-shared\n  scope:\n    root: packages/web\n---\n\n# Quux\n\nScope: applies to the lot.\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n\n### Verify\n\n```bash\ngrep -r foo shared/lib/\n```\n";
        let doc = parse_rule_document(&PathBuf::from("/repo/.actual/rules/shared-rules.md"), text)
            .expect("fixture parses");
        let index = index_of(vec![doc]);
        assert_eq!(slugs_for(&index, "shared/lib/x.ts"), vec!["shared-rules"]);
    }

    /// A header with a root and no paths, and nothing to derive a glob from,
    /// governs its whole root, as `actual adr create` without `--scope` means
    /// it. Root `.` governs every file and every plan, below any rule naming a
    /// directory; another root only the files under it.
    #[test]
    fn test_root_without_paths_or_derived_globs_governs_the_whole_root() {
        let bare = |slug: &str, title: &str, root: &str| {
            let text = format!(
                "---\nversion: 2\nname: {slug}\nmetadata:\n  actual:\n    adr_id: id-{slug}\n    status: accepted\n  scope:\n    root: {root}\n---\n\n# {title}\n\nScope: applies to the whole repository.\n\n### Rules\n\n- **R-A-001** MUST: Services store relational data in Postgres.\n"
            );
            parse_rule_document(
                &PathBuf::from(format!("/repo/.actual/rules/{slug}.md")),
                &text,
            )
            .expect("fixture parses")
        };
        let index = index_of(vec![
            bare("postgres", "Use Postgres for storage", "."),
            bare("scripts", "Name scripts by verb", "scripts"),
            v2_doc("src-rules", ".", &["src/**"]),
        ]);
        assert_eq!(index.declared_path_documents(), 3);

        assert_eq!(
            slugs_for(&index, "src/orders.ts"),
            vec!["src-rules", "postgres"]
        );
        assert_eq!(
            slugs_for(&index, "scripts/seed.ts"),
            vec!["scripts", "postgres"]
        );

        let plan = Query::new("Add an orders service that keeps its data in MongoDB.");
        let hits: Vec<String> = index
            .search(&plan, 10)
            .into_iter()
            .map(|hit| hit.slug)
            .collect();
        assert_eq!(hits, vec!["postgres"]);
    }

    /// An exclude that wholly covers a directory excludes a query naming that
    /// directory, as it does a file inside it. One that covers only some of its
    /// files does not, and a sibling sharing the name prefix is untouched.
    #[test]
    fn test_directory_query_is_excluded_only_when_wholly_covered() {
        let index = index_of(vec![v2_doc(
            "w",
            "packages/web",
            &["src/**", "!src/generated/**", "!**/*.test.ts"],
        )]);
        assert!(slugs_for(&index, "packages/web/src/generated").is_empty());
        assert!(slugs_for(&index, "packages/web/src/generated/a.ts").is_empty());
        assert_eq!(slugs_for(&index, "packages/web/src"), vec!["w"]);
        assert_eq!(
            slugs_for(&index, "packages/web/src/generated-other"),
            vec!["w"]
        );
    }

    /// A document with excludes but no root still asks `root_admits`, which
    /// must admit every path rather than filter on an empty root.
    #[test]
    fn test_unrooted_document_admits_every_path_and_still_applies_excludes() {
        let index = index_of(vec![v2_doc("w", ".", &["src/**", "!src/generated/**"])]);
        assert_eq!(slugs_for(&index, "src/a.ts"), vec!["w"]);
        assert_eq!(slugs_for(&index, "other/a.ts"), Vec::<String>::new());
        assert!(slugs_for(&index, "src/generated/a.ts").is_empty());
        let doc = &index.documents[0];
        assert!(doc.root_admits("anything/at/all"));
    }

    /// Partial excludes do not drop a directory that still holds governed
    /// files: a name prefix or a character class. (The glob matcher's `*`
    /// crosses `/`, so `!src/*` covers the subtree and does exclude it.)
    #[test]
    fn test_partial_excludes_leave_a_directory_query_governed() {
        for exclude in ["!src/x*", "!src/[a-m]*"] {
            let index = index_of(vec![v2_doc("w", ".", &["src/**", exclude])]);
            assert_eq!(slugs_for(&index, "src"), vec!["w"], "{exclude}");
        }
        let index = index_of(vec![v2_doc("w", ".", &["src/**", "!src/*"])]);
        assert!(slugs_for(&index, "src").is_empty());
    }

    /// A declared wildcard-first include has no literal prefix but governs every
    /// file it matches, with or without an exclude, and ranks below a rule that
    /// names a directory.
    #[test]
    fn test_wildcard_first_includes_are_selectable_and_rank_below_specific() {
        for paths in [vec!["**"], vec!["**/*.ts"], vec!["**", "!**/*.test.ts"]] {
            let index = index_of(vec![v2_doc("all", ".", &paths)]);
            assert_eq!(slugs_for(&index, "src/a.ts"), vec!["all"], "{paths:?}");
        }
        let index = index_of(vec![
            v2_doc("all", ".", &["**"]),
            v2_doc("specific", ".", &["src/lib/**"]),
        ]);
        assert_eq!(slugs_for(&index, "src/lib/a.ts"), vec!["specific", "all"]);
    }

    #[test]
    fn test_rooted_adr_is_selected_inside_its_root_and_not_outside() {
        let index = index_of(vec![
            v2_doc("web-rules", "packages/web", &["src/**"]),
            v2_doc("api-rules", "packages/api", &["src/**"]),
        ]);
        assert_eq!(
            slugs_for(&index, "packages/web/src/x.ts"),
            vec!["web-rules"]
        );
        assert_eq!(
            slugs_for(&index, "packages/api/src/x.ts"),
            vec!["api-rules"]
        );
        assert!(slugs_for(&index, "packages/other/src/x.ts").is_empty());
    }

    #[test]
    fn test_header_paths_are_rebased_and_root_is_normalized() {
        let index = index_of(vec![v2_doc(
            "web-rules",
            "./packages/web/",
            &["src/**", "/lib/*.ts"],
        )]);
        let doc = &index.documents[0];
        assert_eq!(doc.root, "packages/web");
        assert_eq!(
            doc.include_globs,
            vec!["packages/web/src/**", "packages/web/lib/*.ts"]
        );
        assert_eq!(doc.globs, doc.include_globs);
        assert_eq!(doc.adr_id.as_deref(), Some("id-web-rules"));
        assert_eq!(doc.languages, vec!["typescript"]);
    }

    #[test]
    fn test_whole_repository_root_adds_no_prefix() {
        let index = index_of(vec![v2_doc("all", ".", &["src/**"])]);
        assert_eq!(index.documents[0].root, ".");
        assert_eq!(index.documents[0].include_globs, vec!["src/**"]);
        assert_eq!(slugs_for(&index, "src/x.ts"), vec!["all"]);
    }

    #[test]
    fn test_excluded_file_never_gets_the_adr() {
        let index = index_of(vec![v2_doc(
            "web-rules",
            "packages/web",
            &["src/**", "!src/**/*.test.ts"],
        )]);
        assert_eq!(
            index.documents[0].exclude_globs,
            vec!["packages/web/src/**/*.test.ts"]
        );
        assert_eq!(
            slugs_for(&index, "packages/web/src/a/x.ts"),
            vec!["web-rules"]
        );
        assert!(slugs_for(&index, "packages/web/src/a/x.test.ts").is_empty());
    }

    #[test]
    fn test_exclusion_beats_a_word_match() {
        let index = index_of(vec![v2_doc(
            "web-rules",
            "packages/web",
            &["src/**", "!src/**/*.test.ts"],
        )]);
        let query =
            Query::new("quux applies lot").with_paths(["packages/web/src/x.test.ts".to_string()]);
        assert!(index.search(&query, 10).is_empty());
        // Without the excluded path the same words still match.
        assert!(!index.search(&Query::new("quux applies lot"), 10).is_empty());
    }

    #[test]
    fn test_query_naming_an_excluded_and_a_governed_file_keeps_the_adr() {
        let index = index_of(vec![v2_doc(
            "web-rules",
            "packages/web",
            &["src/**", "!src/**/*.test.ts"],
        )]);
        let query = Query::new("").with_paths([
            "packages/web/src/x.test.ts".to_string(),
            "packages/web/src/x.ts".to_string(),
        ]);
        let hits = index.search(&query, 10);
        assert_eq!(hits.len(), 1);
        assert!(hits[0]
            .matched_globs
            .iter()
            .all(|m| m.query_path == "packages/web/src/x.ts"));
    }

    #[test]
    fn test_declared_and_derived_path_documents_are_counted() {
        let index = index_of(vec![
            v2_doc("declared", "packages/web", &["src/**"]),
            doc("derived", "T: A", "Scope.", "grep -r x lib/oauth/"),
            doc("neither", "U: B", "Scope.", "echo hi"),
        ]);
        assert_eq!(index.declared_path_documents(), 1);
        assert_eq!(index.derived_path_documents(), 1);
    }

    #[test]
    fn test_a_v1_document_has_no_root_or_declared_globs() {
        let index = index_of(vec![doc("old", "T: A", "Scope.", "grep -r x lib/oauth/")]);
        let doc = &index.documents[0];
        assert!(
            doc.root.is_empty() && doc.include_globs.is_empty() && doc.exclude_globs.is_empty()
        );
        assert_eq!(doc.globs, vec!["lib/oauth/**"]);
    }

    #[test]
    fn test_an_index_json_without_the_v7_fields_still_deserialises() {
        let mut value = serde_json::to_value(sample_index()).unwrap();
        for doc in value["documents"].as_array_mut().unwrap() {
            let obj = doc.as_object_mut().unwrap();
            for key in [
                "adr_id",
                "candidate_group_id",
                "root",
                "include_globs",
                "exclude_globs",
                "languages",
            ] {
                obj.remove(key);
            }
        }
        let back: ScopeIndex = serde_json::from_value(value).unwrap();
        assert!(back.documents.iter().all(|d| d.exclude_globs.is_empty()));
    }

    #[test]
    fn test_outside_root_is_a_hard_negative_even_on_a_word_match() {
        let index = index_of(vec![v2_doc("web-rules", "packages/web", &["src/**"])]);
        let query =
            Query::new("quux applies lot").with_paths(["packages/api/src/x.ts".to_string()]);
        assert!(index.search(&query, 10).is_empty());
    }

    #[test]
    fn test_an_ancestor_of_the_root_is_still_in_range() {
        let index = index_of(vec![v2_doc("web-rules", "packages/web", &["src/**"])]);
        assert_eq!(slugs_for(&index, "packages"), vec!["web-rules"]);
        assert_eq!(slugs_for(&index, "packages/web"), vec!["web-rules"]);
    }

    // ── a git diff as the query ──────────────────────────────────────────

    /// What `git diff` prints for one added file whose single line is `line`.
    fn added_file_diff(path: &str, line: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\nindex 0000000..1111111\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+{line}\n"
        )
    }

    #[test]
    fn test_diff_header_paths_read_every_header_shape_without_git_prefixes() {
        let diff = "\
--- a/commit-message-separator.txt
diff --git a/src/edited.rs b/src/edited.rs
index 1..2 100644
--- a/src/edited.rs
+++ b/src/edited.rs
@@ -1 +1,2 @@
 fn kept() {}
+++ b/src/added-line-not-a-header.rs
diff --git a/src/gone.rs b/src/gone.rs
deleted file mode 100644
--- a/src/gone.rs
+++ /dev/null
diff --git a/old/name.rs b/new/name.rs
similarity index 100%
rename from old/name.rs
rename to new/name.rs
diff --git a/my file.rs b/my file.rs
--- \"a/my file.rs\"\t
+++ b/my file.rs\t
diff --git a/src/edited.rs b/src/copy.rs
copy from src/edited.rs
copy to src/copy.rs
";
        assert_eq!(
            diff_header_paths(diff),
            vec![
                "src/edited.rs",
                "src/gone.rs",
                "old/name.rs",
                "new/name.rs",
                "my file.rs",
                "src/copy.rs",
            ]
        );
    }

    #[test]
    fn test_for_diff_names_the_header_paths_and_drops_their_prefixed_copies() {
        let query = Query::for_diff(added_file_diff("packages/api/src/handler.ts", "x"));
        assert_eq!(query.paths, vec!["packages/api/src/handler.ts"]);
        assert_eq!(query.all_paths(), vec!["packages/api/src/handler.ts"]);
        // A prefixed token that is not a header path is still a path.
        let query = Query::for_diff(added_file_diff("src/x.ts", "see b/other/y.ts"));
        assert_eq!(query.all_paths(), vec!["src/x.ts", "b/other/y.ts"]);
    }

    /// A rooted rule governs a diff of a file inside its root. Read as prose,
    /// the same diff names only `a/packages/...` and `b/packages/...`, which
    /// sit outside `packages/api`, so the rule dropped before any scoring.
    #[test]
    fn test_a_rooted_document_governs_a_git_diff_inside_its_root_and_not_outside() {
        let index = index_of(vec![v2_doc("api-rules", "packages/api", &["src/**"])]);
        let inside = added_file_diff("packages/api/src/handler.ts", "quux");
        let hits = index.search(&Query::for_diff(inside.clone()), 10);
        assert_eq!(
            hits.into_iter().map(|h| h.slug).collect::<Vec<_>>(),
            vec!["api-rules"]
        );
        assert!(index.search(&Query::new(inside), 10).is_empty());

        let outside = added_file_diff("packages/web/src/handler.ts", "quux");
        assert!(index.search(&Query::for_diff(outside), 10).is_empty());
    }

    /// The `b/` copy of an excluded file's path is not excluded, so it used to
    /// keep the document on the diff's words.
    #[test]
    fn test_an_excluded_file_in_a_git_diff_drops_the_document() {
        let index = index_of(vec![v2_doc("w", ".", &["src/**", "!src/generated/**"])]);
        let diff = added_file_diff("src/generated/a.ts", "quux applies lot");
        assert!(index.search(&Query::for_diff(diff.clone()), 10).is_empty());
        assert!(!index.search(&Query::new(diff), 10).is_empty());
    }

    // ── a diff must be covered by a rule's declared paths ───────────────

    fn slugs_for_diff(index: &ScopeIndex, diff: &str) -> Vec<String> {
        index
            .search(&Query::for_diff(diff), 10)
            .into_iter()
            .map(|hit| hit.slug)
            .collect()
    }

    /// 5c55's shape: the changed file is inside the rule's root and outside its
    /// declared paths, and the diff's words match the rule. Before the gate the
    /// words alone carried it to the judge.
    #[test]
    fn test_a_diff_outside_a_rules_declared_paths_does_not_select_it_on_words() {
        let index = index_of(vec![v2_doc(
            "handlers",
            "apps/api-service",
            &["src/handlers/**", "src/utils/**"],
        )]);
        let outside = added_file_diff(
            "apps/api-service/src/bugReports/route.ts",
            "quux applies lot",
        );
        assert!(
            !index
                .search(
                    &Query::new("quux applies lot")
                        .with_paths(["apps/api-service/src/bugReports/route.ts".to_string()]),
                    10
                )
                .is_empty(),
            "the words alone do match, so this tests the path gate"
        );
        let (hits, tally) = index.search_tallied(&Query::for_diff(outside), 10);
        assert!(hits.is_empty());
        assert_eq!(tally.excluded_path, 1);
        assert_eq!(tally.accounted(), tally.index_size);

        let inside = added_file_diff("apps/api-service/src/handlers/x.ts", "quux applies lot");
        assert_eq!(slugs_for_diff(&index, &inside), vec!["handlers"]);
    }

    /// A path-shaped string in an added line is not a changed file: it must not
    /// make a rule cover a file the diff never touches.
    #[test]
    fn test_a_path_named_in_the_diff_body_is_not_a_changed_file() {
        let index = index_of(vec![v2_doc(
            "handlers",
            "apps/api-service",
            &["src/handlers/**"],
        )]);
        let diff = added_file_diff(
            "apps/api-service/src/bugReports/route.ts",
            "import x from 'apps/api-service/src/handlers/x.ts'; quux applies lot",
        );
        assert!(slugs_for_diff(&index, &diff).is_empty());
    }

    /// Plan and brief queries keep their loose agreement: a plan naming a
    /// directory, or no path at all, still selects a rule that governs files
    /// below it.
    #[test]
    fn test_a_plan_query_keeps_prefix_agreement_and_does_not_cover() {
        let index = index_of(vec![v2_doc(
            "handlers",
            "apps/api-service",
            &["src/handlers/**"],
        )]);
        let by_dir =
            Query::new("quux applies lot").with_paths(["apps/api-service/src".to_string()]);
        let hits = index.search(&by_dir, 10);
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].covers_changed_file());
        assert_eq!(index.search(&Query::new("quux applies lot"), 10).len(), 1);
    }

    #[test]
    fn test_a_covering_match_names_a_glob_that_matched_outright() {
        let index = index_of(vec![v2_doc("handlers", ".", &["src/handlers/**"])]);
        let diff = added_file_diff("src/handlers/x.ts", "quux");
        let hits = index.search(&Query::for_diff(diff), 10);
        assert!(hits[0].covers_changed_file());
    }

    /// A document with no declared paths (its globs come from prose or Verify)
    /// has nothing to rule a diff out by, so words still select it.
    #[test]
    fn test_a_document_without_declared_paths_stays_selectable_on_words() {
        let text = "---\nversion: 2\nname: loose\nmetadata:\n  actual:\n    adr_id: id-loose\n  scope:\n    root: .\n---\n\n# Quux\n\nScope: applies to the lot.\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n";
        let doc = parse_rule_document(&PathBuf::from("/repo/.actual/rules/loose.md"), text)
            .expect("fixture parses");
        let index = index_of(vec![doc]);
        let diff = added_file_diff("somewhere/else.ts", "quux applies lot");
        assert_eq!(slugs_for_diff(&index, &diff), vec!["loose"]);
    }

    /// A declared glob that gives no answer cannot rule a diff out: the rule
    /// stays a candidate, and is not "covering".
    #[test]
    fn test_a_declared_glob_that_gives_no_answer_keeps_the_document_a_candidate() {
        let index = index_of(vec![v2_doc("broken", ".", &["src/{a"])]);
        let diff = added_file_diff("src/x.ts", "quux applies lot");
        let hits = index.search(&Query::for_diff(diff), 10);
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].covers_changed_file());
    }

    /// An extensionless file is not decided by a glob that names extensions,
    /// and sharing a prefix is not covering it.
    #[test]
    fn test_an_extensionless_file_is_not_covered_by_an_extension_glob() {
        let index = index_of(vec![v2_doc("ts", ".", &["src/handlers/**/*.ts"])]);
        let diff = added_file_diff("src/handlers/Makefile", "quux applies lot");
        assert!(slugs_for_diff(&index, &diff).is_empty());
    }

    /// What git writes before the first file, and a name that does not decode,
    /// are read without naming a file.
    #[test]
    fn test_diff_text_before_the_first_file_and_undecodable_names_name_no_file() {
        let diff = "From abc\nSubject: patch\n\ndiff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n";
        let sections = diff_sections(diff);
        assert_eq!(sections.len(), 2);
        assert!(sections[0].0.starts_with("From abc"));
        assert!(sections[0].1.is_empty());
        assert_eq!(sections[1].1, vec!["x.rs".to_string()]);
        assert_eq!(
            sections
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<String>(),
            diff
        );

        // A quoted name that is not UTF-8 keeps its quotes stripped; one that
        // decodes to `/dev/null` is no file.
        assert_eq!(header_name("\"b/\\377x\"", "b/").as_deref(), Some("\\377x"));
        assert_eq!(header_name("\"/dev/null\"", ""), None);
        // Names of different lengths are two names.
        assert_eq!(same_name_both_sides("a/x b/xx"), None);
    }

    /// A declared file with no recognized extension names that file: the rule
    /// covers a diff that touches it.
    #[test]
    fn test_a_declared_extensionless_file_covers_a_diff_that_touches_it() {
        for file in ["Dockerfile", "mix.exs", "app/Makefile"] {
            let index = index_of(vec![v2_doc("named", ".", &[file])]);
            let diff = added_file_diff(file, "quux applies lot");
            let hits = index.search(&Query::for_diff(diff), 10);
            assert_eq!(hits.len(), 1, "{file}");
            assert!(hits[0].covers_changed_file(), "{file}");
        }
        // Naming one file does not cover a neighbor.
        let index = index_of(vec![v2_doc("named", ".", &["Dockerfile"])]);
        let other = added_file_diff("Dockerfile.dev", "quux applies lot");
        assert!(slugs_for_diff(&index, &other).is_empty());
    }

    /// A binary file or mode change with a quoted name has only the
    /// `diff --git` line to name it.
    #[test]
    fn test_a_quoted_mode_only_or_binary_section_names_its_file() {
        let diff = "diff --git \"a/d/\\303\\251.bin\" \"b/d/\\303\\251.bin\"\nindex 1..2 100644\nBinary files \"a/d/\\303\\251.bin\" and \"b/d/\\303\\251.bin\" differ\n";
        assert_eq!(diff_header_paths(diff), vec!["d/é.bin"]);
        let index = index_of(vec![v2_doc("bins", ".", &["d/**"])]);
        assert_eq!(slugs_for_diff(&index, diff), vec!["bins"]);
        // A rename between two quoted names is not one file.
        assert_eq!(same_name_both_sides("\"a/\\303\\251\" \"b/x\""), None);
    }

    /// git quotes a name with non-ASCII bytes or a quote in it. The declared
    /// glob has to match the decoded name, or a governed file escapes its rule.
    #[test]
    fn test_a_quoted_header_name_is_decoded_before_it_is_matched() {
        let index = index_of(vec![v2_doc("docs", ".", &["docs/é/**"])]);
        let diff = "diff --git \"a/docs/\\303\\251/x.md\" \"b/docs/\\303\\251/x.md\"\nnew file mode 100644\nindex 0000000..1111111\n--- /dev/null\n+++ \"b/docs/\\303\\251/x.md\"\n@@ -0,0 +1 @@\n+quux applies lot\n";
        assert_eq!(diff_header_paths(diff), vec!["docs/é/x.md"]);
        assert_eq!(slugs_for_diff(&index, diff), vec!["docs"]);

        let escaped = "diff --git \"a/we\\\"ird\\n.md\" \"b/we\\\"ird\\n.md\"\n--- \"a/we\\\"ird\\n.md\"\n+++ \"b/we\\\"ird\\n.md\"\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(diff_header_paths(escaped), vec!["we\"ird\n.md"]);
    }

    /// An added line that reads like a header is a line of the file.
    #[test]
    fn test_an_added_line_that_looks_like_a_diff_header_names_no_file() {
        let diff = added_file_diff("src/a.ts", "diff --git a/x b/x");
        assert_eq!(diff_header_paths(&diff), vec!["src/a.ts"]);
    }

    /// A mode-only change and a binary file have no `---`/`+++` lines; the
    /// `diff --git` line is the only name the file has.
    #[test]
    fn test_a_mode_only_or_binary_section_names_its_file_from_the_diff_line() {
        let diff = "diff --git a/scripts/deploy.sh b/scripts/deploy.sh\nold mode 100644\nnew mode 100755\ndiff --git a/img/logo.png b/img/logo.png\nindex 1..2 100644\nBinary files a/img/logo.png and b/img/logo.png differ\n";
        assert_eq!(
            diff_header_paths(diff),
            vec!["scripts/deploy.sh", "img/logo.png"]
        );
        let index = index_of(vec![v2_doc("scripts", ".", &["scripts/**"])]);
        assert_eq!(slugs_for_diff(&index, diff), vec!["scripts"]);
        // Two different names are a rename, which the rename lines name.
        assert_eq!(same_name_both_sides("a/x b/y"), None);
        assert_eq!(
            same_name_both_sides("\"a/x y\" \"b/x y\"").as_deref(),
            Some("x y")
        );
    }

    // ── adr_id as the decision key ───────────────────────────────────────

    /// Helper: a v2 document with a title, carrying `adr_id`.
    fn id_doc(slug: &str, adr_id: &str, title: &str) -> RuleDocument {
        let text = format!(
            "---\nversion: 2\nname: {slug}\nmetadata:\n  actual:\n    adr_id: {adr_id}\n  scope:\n    root: .\n    paths:\n      - \"lib/**\"\n---\n\n# {title}\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n"
        );
        parse_rule_document(
            &PathBuf::from(format!("/repo/.actual/rules/{slug}.md")),
            &text,
        )
        .expect("fixture parses")
    }

    #[test]
    fn test_documents_sharing_an_adr_id_are_one_decision_whatever_their_titles() {
        let index = index_of(vec![
            id_doc("one", "adr-1", "Sign Tokens: Algorithm"),
            id_doc("two", "adr-1", "Rotate Keys: Cadence"),
        ]);
        assert_eq!(index.decision_count(), 1);
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["id:adr-1"]
        );
    }

    #[test]
    fn test_documents_sharing_a_title_prefix_but_not_an_adr_id_are_two_decisions() {
        let index = index_of(vec![
            id_doc("one", "adr-1", "Sign Tokens: Algorithm"),
            id_doc("two", "adr-2", "Sign Tokens: Expiry"),
        ]);
        assert_eq!(index.decision_count(), 2);
    }

    #[test]
    fn test_search_adrs_groups_on_the_adr_id_when_there_is_no_group_id() {
        let index = index_of(vec![
            id_doc("one", "adr-1", "Sign Tokens: Algorithm"),
            id_doc("two", "adr-1", "Sign Tokens: Expiry"),
            // Without a document lacking the query's words they would be in
            // every document, and so worth nothing.
            id_doc("three", "adr-3", "Pin Providers: Versions"),
        ]);
        let groups = index.search_adrs(&Query::new("sign tokens"), 5);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].key, "id:adr-1");
        assert!(groups[0].candidate_group_id.is_none());
        assert_eq!(groups[0].documents[0].adr_id.as_deref(), Some("adr-1"));
        assert_eq!(groups[0].title.as_deref(), Some("Sign Tokens"));
        assert_eq!(groups[0].documents.len(), 2);
    }

    /// A v1 document titled or named like some `adr_id` is not that decision.
    #[test]
    fn test_a_title_or_slug_equal_to_an_adr_id_does_not_join_its_group() {
        let by_title = index_of(vec![
            id_doc("with-id", "adr-1", "Sign Tokens: Algorithm"),
            doc("old", "adr-1: Expiry", "Scope.", "grep -r x lib/"),
        ]);
        assert_eq!(
            by_title.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["adr-1", "id:adr-1"]
        );
        let by_slug = index_of(vec![
            id_doc("with-id", "adr-1", "Sign Tokens: Algorithm"),
            doc("adr-1", "Standalone Rules", "Scope.", "grep -r x lib/"),
        ]);
        assert_eq!(by_slug.decision_count(), 2);
    }

    #[test]
    fn test_the_decision_key_survives_renaming_a_file() {
        let before = index_of(vec![id_doc("old-name", "adr-1", "Sign Tokens: Algorithm")]);
        let after = index_of(vec![id_doc("new-name", "adr-1", "Sign Tokens: Algorithm")]);
        assert_eq!(before.decision_keys(), after.decision_keys());
    }

    #[test]
    fn test_a_v1_group_has_no_ids_and_keeps_its_json_shape() {
        let index = index_of(vec![doc(
            "old",
            "Sign Tokens: Algorithm",
            "Scope.",
            "grep -r x lib/",
        )]);
        let groups = index.search_adrs(&Query::new("sign tokens"), 5);
        assert_eq!(groups[0].key, "Sign Tokens");
        assert!(groups[0].candidate_group_id.is_none());
        let json = serde_json::to_value(&groups[0]).unwrap();
        assert!(json.get("candidate_group_id").is_none());
        assert!(json["documents"][0].get("adr_id").is_none());
        assert!(json["documents"][0].get("candidate_group_id").is_none());
    }

    #[test]
    fn test_a_blank_adr_id_falls_back_to_the_title_prefix() {
        let index = index_of(vec![id_doc("one", "\"  \"", "Sign Tokens: Algorithm")]);
        assert!(index.documents[0].adr_id.is_none());
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["Sign Tokens"]
        );
    }

    /// A partly migrated rule set: the document with an id is keyed on it and
    /// the one without on its title prefix, so the decision splits in two.
    /// Deliberate, since joining by title would make a document's group depend
    /// on which other documents exist and is ambiguous when two ids share a
    /// title. Regenerating the remaining files is the fix.
    #[test]
    fn test_a_partly_migrated_decision_splits_into_two() {
        let index = index_of(vec![
            id_doc("with-id", "adr-1", "Sign Tokens: Algorithm"),
            doc(
                "without-id",
                "Sign Tokens: Expiry",
                "Scope.",
                "grep -r x lib/",
            ),
            // A document lacking the query's words, so they are worth something.
            id_doc("other", "adr-3", "Pin Providers: Versions"),
        ]);
        assert_eq!(index.decision_count(), 3);
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["Sign Tokens", "id:adr-1", "id:adr-3"]
        );
        let groups = index.search_adrs(&Query::new("sign tokens"), 5);
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups
                .iter()
                .filter(|g| g.documents[0].adr_id.is_some())
                .count(),
            1,
            "only the migrated document carries an id"
        );
    }

    // ── candidate_group_id as the decision key ───────────────────────────

    /// Helper: a v2 policy carrying `adr_id` and, when given, the
    /// `candidate_group_id` of the decision it belongs to.
    fn policy_doc(slug: &str, adr_id: &str, group: Option<&str>, title: &str) -> RuleDocument {
        let group = group
            .map(|id| format!("    candidate_group_id: {id}\n"))
            .unwrap_or_default();
        let text = format!(
            "---\nversion: 2\nname: {slug}\nmetadata:\n  actual:\n    adr_id: {adr_id}\n{group}  scope:\n    root: .\n    paths:\n      - \"lib/**\"\n---\n\n# {title}\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n"
        );
        parse_rule_document(
            &PathBuf::from(format!("/repo/.actual/rules/{slug}.md")),
            &text,
        )
        .expect("fixture parses")
    }

    /// The SaaS gives each policy of a generated decision its own `adr_id`, so
    /// the group id is what makes them one decision.
    #[test]
    fn test_policies_sharing_a_group_id_are_one_decision_whatever_their_adr_ids() {
        let index = index_of(vec![
            policy_doc("one", "adr-1", Some("grp-1"), "Sign Tokens: Algorithm"),
            policy_doc("two", "adr-2", Some("grp-1"), "Rotate Keys: Cadence"),
            policy_doc("three", "adr-3", Some("grp-1"), "Pin Providers: Versions"),
        ]);
        assert_eq!(index.decision_count(), 1);
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["group:grp-1"]
        );
    }

    #[test]
    fn test_policies_with_different_group_ids_are_different_decisions_even_with_one_adr_id() {
        let index = index_of(vec![
            policy_doc("one", "adr-1", Some("grp-1"), "Sign Tokens: Algorithm"),
            policy_doc("two", "adr-1", Some("grp-2"), "Sign Tokens: Expiry"),
        ]);
        assert_eq!(index.decision_count(), 2);
    }

    #[test]
    fn test_search_adrs_groups_on_the_group_id_and_reports_it() {
        let index = index_of(vec![
            policy_doc("one", "adr-1", Some("grp-1"), "Sign Tokens: Algorithm"),
            policy_doc("two", "adr-2", Some("grp-1"), "Sign Tokens: Expiry"),
            policy_doc("three", "adr-3", Some("grp-3"), "Pin Providers: Versions"),
        ]);
        let groups = index.search_adrs(&Query::new("sign tokens"), 5);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].key, "group:grp-1");
        assert_eq!(groups[0].candidate_group_id.as_deref(), Some("grp-1"));
        assert_eq!(groups[0].documents.len(), 2);
        assert!(groups[0].keyed_on_id());
        let json = serde_json::to_value(&groups[0]).unwrap();
        assert_eq!(json["candidate_group_id"], "grp-1");
        assert_eq!(json["documents"][0]["candidate_group_id"], "grp-1");
    }

    /// The cap counts decisions, so one decision's many policies must not
    /// fill it.
    #[test]
    fn test_one_decisions_policies_do_not_fill_the_decision_cap() {
        let index = index_of(vec![
            policy_doc("one", "adr-1", Some("grp-1"), "Sign Tokens: Algorithm"),
            policy_doc("two", "adr-2", Some("grp-1"), "Sign Tokens: Expiry"),
            policy_doc("three", "adr-3", Some("grp-1"), "Sign Tokens: Audience"),
            policy_doc("four", "adr-4", Some("grp-2"), "Sign Requests: Headers"),
            policy_doc("five", "adr-5", Some("grp-3"), "Pin Providers: Versions"),
        ]);
        let groups = index.search_adrs(&Query::new("sign"), 2);
        let mut keys: Vec<&str> = groups.iter().map(|g| g.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["group:grp-1", "group:grp-2"]);
    }

    #[test]
    fn test_a_policy_with_an_adr_id_and_no_group_id_falls_back_to_the_adr_id() {
        let index = index_of(vec![policy_doc(
            "one",
            "adr-1",
            None,
            "Sign Tokens: Algorithm",
        )]);
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["id:adr-1"]
        );
    }

    #[test]
    fn test_a_blank_group_id_falls_back_to_the_adr_id() {
        let index = index_of(vec![policy_doc(
            "one",
            "adr-1",
            Some("\"  \""),
            "Sign Tokens: Algorithm",
        )]);
        assert!(index.documents[0].candidate_group_id.is_none());
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["id:adr-1"]
        );
    }

    /// A partly regenerated set: a policy without a group id is keyed on its
    /// own `adr_id`, so it is not part of the decision its siblings form.
    /// Deliberate, for the same reason as the partly migrated case above.
    #[test]
    fn test_a_policy_missing_its_group_id_splits_from_the_decision() {
        let index = index_of(vec![
            policy_doc("one", "adr-1", Some("grp-1"), "Sign Tokens: Algorithm"),
            policy_doc("two", "adr-2", None, "Sign Tokens: Expiry"),
        ]);
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["group:grp-1", "id:adr-2"]
        );
    }

    /// Group ids, adr ids, title prefixes and slugs are four namespaces.
    #[test]
    fn test_a_group_id_an_adr_id_a_title_and_a_slug_with_one_value_are_four_decisions() {
        let index = index_of(vec![
            policy_doc("grouped", "adr-9", Some("x"), "Sign Tokens: Algorithm"),
            policy_doc("identified", "x", None, "Rotate Keys: Cadence"),
            doc("titled", "x: Expiry", "Scope.", "grep -r y lib/"),
            doc("x", "Standalone Rules", "Scope.", "grep -r z lib/"),
        ]);
        // The title prefix `x` and the slug `x` share a namespace, as before.
        assert_eq!(
            index.decision_keys().into_iter().collect::<Vec<_>>(),
            vec!["group:x", "id:x", "x"]
        );
    }

    // ── slug collisions and the new output fields ────────────────────────

    #[test]
    fn test_a_shared_stem_does_not_give_one_document_the_others_evidence() {
        let index = crate::testutil::colliding_index();
        let query = Query::new("").with_paths(["packages/two/src/x.ts".to_string()]);
        let prefiltered = crate::rules::scope::select::prefilter(&index, &query, 5, 5);
        let selection = prefiltered.finish(crate::rules::scope::select::Stage2::NotRequested);
        assert_eq!(selection.selected.len(), 1);
        assert_eq!(selection.selected[0].adr_id.as_deref(), Some("two"));
        assert_eq!(selection.selected[0].root.as_deref(), Some("packages/two"));
        assert!(selection.selected[0].relative_path.contains("/two/"));
        // The candidate the ranker would see carries `two`'s globs, not `one`'s.
        let globs: Vec<String> = prefiltered
            .candidates()
            .iter()
            .flat_map(|c| c.globs.clone())
            .collect();
        assert!(
            globs.iter().all(|g| g.starts_with("packages/two/")),
            "{globs:?}"
        );
    }

    #[test]
    fn test_match_and_group_carry_ids_and_root_for_v2_only() {
        let index = crate::testutil::colliding_index();
        let groups = index.search_adrs(
            &Query::new("").with_paths(["packages/one/src/x.ts".to_string()]),
            5,
        );
        assert_eq!(groups[0].key, "group:grp-one");
        assert_eq!(groups[0].candidate_group_id.as_deref(), Some("grp-one"));
        assert_eq!(
            groups[0].documents[0].candidate_group_id.as_deref(),
            Some("grp-one")
        );
        assert_eq!(groups[0].documents[0].adr_id.as_deref(), Some("one"));
        assert_eq!(groups[0].documents[0].root.as_deref(), Some("packages/one"));
        // Existing fields keep their names.
        let json = serde_json::to_value(&groups[0]).unwrap();
        for key in ["key", "title", "score", "documents"] {
            assert!(json.get(key).is_some(), "{key}");
        }
        assert_eq!(json["documents"][0]["slug"], "same-stem");

        let v1 = index_of(vec![doc("old", "T: A", "Scope.", "grep -r x lib/")]);
        let json = serde_json::to_value(v1.search_adrs(&Query::new("t"), 5)).unwrap();
        assert!(json[0].get("root").is_none() && json[0].get("candidate_group_id").is_none());
    }

    // ── inactive decisions ───────────────────────────────────────────────

    fn status_doc(slug: &str, adr_id: &str, status: &str) -> RuleDocument {
        let text = format!(
            "---\nversion: 2\nname: {slug}\nmetadata:\n  actual:\n    adr_id: {adr_id}\n    status: {status}\n  scope:\n    root: .\n    paths:\n      - \"src/**\"\n---\n\n# Title {adr_id}\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n"
        );
        parse_rule_document(
            &PathBuf::from(format!("/repo/.actual/rules/{slug}.md")),
            &text,
        )
        .expect("fixture parses")
    }

    #[test]
    fn test_inactive_decisions_are_not_indexed_and_are_counted() {
        let index = index_of(vec![
            status_doc("live", "adr-live", "accepted"),
            status_doc("old", "adr-old", "superseded"),
            status_doc("gone", "adr-gone", "rejected"),
        ]);
        assert_eq!(index.len(), 1);
        assert_eq!(index.inactive_documents, 2);
        assert_eq!(index.documents[0].slug, "live");
    }

    #[test]
    fn test_an_inactive_decision_is_never_selected_or_counted() {
        let index = index_of(vec![
            status_doc("live", "adr-live", "accepted"),
            status_doc("old", "adr-old", "superseded"),
        ]);
        let query = Query::new("").with_paths(["src/x.ts".to_string()]);
        assert_eq!(
            index
                .search(&query, 10)
                .into_iter()
                .map(|h| h.slug)
                .collect::<Vec<_>>(),
            vec!["live"]
        );
        assert_eq!(index.decision_count(), 1);
    }

    #[test]
    fn test_a_v1_corpus_has_no_inactive_documents() {
        assert_eq!(sample_index().inactive_documents, 0);
    }
}
