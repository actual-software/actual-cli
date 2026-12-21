//! The rule files `actual adr refresh` keeps in step with a repository's
//! decisions, and the decision files under `docs/adr/` it can't read.
//!
//! Signed out, the decisions are the files under `docs/adr/`; signed in, they
//! are the repository's decisions in Actual AI. A governing decision gets a
//! rule file under `.actual/rules/`, written from the CLI's template
//! ([`render_rule_file`]) under the name and header the repository sync uses,
//! and a decision that stops governing loses it.
//!
//! The sync has a model write its rule text, so the template never matches a
//! file the sync wrote. A rule file is therefore rewritten only when its
//! decision changed after the file was written. The [`Record`] keeps, per
//! decision, the [`fingerprint`] the decision had when the refresh last wrote
//! its rule file or first met it, and a fingerprint that moved means the
//! decision changed. A rule file the record doesn't know is recorded as it
//! stands.
//!
//! `actual adr refresh --rewrite` rewrites every rule file that differs from
//! its decision, since a file the sync wrote can't be told from one a CLI
//! wrote. A decision whose policies carry the IDs Actual AI stores prints
//! them; one merged from several rows also removes the rule files that still
//! name those rows, since its own file holds their policies under the same
//! IDs.
//!
//! A rule file written from a decision file under `docs/adr/` records that
//! file as its source ([`crate::adr::provenance`]), as `actual adr new` and
//! `actual adr normalize` write one, so `actual adr discover` reads the pair
//! as this CLI's. One written from Actual AI has no record, as the sync's
//! have none.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adr::context_file::{ContextFile, Policy};
use crate::adr::discovery;
use crate::adr::files::{self, DecisionFile, DECISION_DIR, RULES_DIR};
use crate::adr::header::{description_for, render_header, AdrHeader, REPOSITORY_ROOT};
use crate::adr::names::rule_file_name;
use crate::adr::pair::rule_spelling;
use crate::adr::provenance::{digest, Source};
use crate::adr::rule_body::{policy_rule_id, render_rule_body, rule_id_prefix, scope_line};
use crate::adr::save_check::check_markdown;

/// The header version a normalized decision file carries.
const HEADER_VERSION: &str = "2";

/// The reason a decision file with no ADR header isn't normalized.
pub const NO_HEADER: &str = "It has no ADR header.";

/// The record format this build reads and writes.
pub const RECORD_FORMAT: u32 = 1;

// ── rule files ─────────────────────────────────────────────────────────────

/// What a decision's rule file is written from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSource {
    pub adr_id: String,
    pub title: String,
    /// The status the rule file's header carries, as the decision has it.
    pub status: String,
    /// The scope root, `.` for the whole repository.
    pub scope_root: String,
    /// Globs relative to `scope_root`; a `!` prefix excludes.
    pub scope_paths: Vec<String>,
    pub policies: Vec<Policy>,
    /// The ID Actual AI stores for each policy, in order, which the rule file
    /// prints; `None` to number them from `adr_id` ([`policy_rule_id`]).
    pub policy_ids: Option<Vec<String>>,
    /// The decision file's path from the repository root, for a decision
    /// read from `docs/adr/`; `None` for one from Actual AI.
    pub doc: Option<String>,
}

/// What a decision read from Actual AI asks of the rule file naming it.
// One per decision read, in a list that is planned and dropped, so boxing
// the large variant saves nothing worth the indirection.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudRule {
    /// Active: the rule file says `source`, and the rule files of the rows
    /// `merged` into the decision go, since its one file holds their
    /// policies under the same IDs.
    Governs {
        source: RuleSource,
        merged: Vec<String>,
    },
    /// A draft, a suggestion or archived: the rule file goes.
    Retired,
    /// Updated: a change a person accepts or rejects in Actual AI. The sync
    /// enforces one it reads among the decisions and not one among the
    /// suggestions, and the read doesn't say which, so its rule file stays
    /// as it is and none is written for it.
    Pending,
}

/// `source`'s rule file: its name under `.actual/rules/` and its text. `name`
/// keeps an existing file's name, which its header repeats; `None` takes the
/// name the sync gives the decision.
pub fn render_rule_file(source: &RuleSource, name: Option<&str>) -> (String, String) {
    let name = name.map_or_else(
        || rule_file_name(&source.adr_id, &source.title),
        str::to_string,
    );
    let header = render_header(&AdrHeader {
        name: name.trim_end_matches(".md").to_string(),
        description: description_for(&source.title),
        adr_id: source.adr_id.clone(),
        status: source.status.clone(),
        scope_root: source.scope_root.clone(),
        scope_paths: source.scope_paths.clone(),
        source: source
            .doc
            .as_deref()
            .map(|path| Source::local(path, source_digest(source))),
    });
    let ids = source.policy_ids.clone().unwrap_or_else(|| {
        (1..=source.policies.len())
            .map(|n| policy_rule_id(&source.adr_id, n))
            .collect()
    });
    let rules: Vec<(&str, &str, &str)> = ids
        .iter()
        .zip(&source.policies)
        .map(|(id, policy)| {
            (
                id.as_str(),
                rule_spelling(policy.level),
                policy.statement.as_str(),
            )
        })
        .collect();
    let body = render_rule_body(
        &source.title,
        &scope_line(&source.scope_root, &source.scope_paths),
        &rules,
    );
    (name, format!("{header}\n{body}"))
}

/// `text`, a rule file rendered for `source`, with the rule ids a CLI wrote
/// before they took eight hex digits (`R-0B6F-001` for `R-0B6F2A1E-001`).
fn four_hex_ids(source: &RuleSource, text: &str) -> String {
    let prefix = rule_id_prefix(&source.adr_id);
    let old: String = prefix.chars().take("R-".len() + 4).collect();
    text.replace(&format!("**{prefix}-"), &format!("**{old}-"))
}

/// The [`digest`] a rule file records of what `source` governs.
fn source_digest(source: &RuleSource) -> String {
    let doc = ContextFile {
        title: source.title.clone(),
        policies: source.policies.clone(),
        ..ContextFile::default()
    };
    digest(
        &doc,
        &source.status,
        &source.scope_root,
        &source.scope_paths,
    )
}

/// What the record keeps for `source`: the SHA-256 of its rule file under
/// the sync's name, which moves with anything the file would say, a move of
/// its decision file included.
pub fn fingerprint(source: &RuleSource) -> String {
    sha256_hex(render_rule_file(source, None).1.as_bytes())
}

/// SHA-256 of `bytes`, in hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// ── the record ─────────────────────────────────────────────────────────────

/// Where a decision the record knows came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Origin {
    /// A decision file under `docs/adr/`, read signed out.
    DocsAdr,
    /// A decision in Actual AI, read signed in.
    ActualAi,
}

/// What the record knows about one decision's rule file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The decision's [`fingerprint`] when the refresh last wrote its rule
    /// file or first met it.
    pub fingerprint: String,
    pub origin: Origin,
    /// The decision file's path from the repository root, for a decision
    /// from `docs/adr/`, so a refresh that finds that file unreadable knows
    /// whose it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// The connected repository a signed-in refresh last read, which the next
/// one reuses while the organization and the origin remote are the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedRepo {
    pub org_id: String,
    pub remote: String,
    pub repo_id: String,
}

/// A signed-in refresh's lookup that found no connected repository for the
/// organization and origin remote, and why, which a later refresh repeats
/// only once it's old enough.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unresolved {
    pub org_id: String,
    pub remote: String,
    pub reason: String,
    pub at: DateTime<Utc>,
    /// What adding it ran into, said once until it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

impl Unresolved {
    /// Whether `self` found what `last` did, for the same organization and
    /// remote, so a person has heard about it already.
    pub fn repeats(&self, last: &Unresolved) -> bool {
        self.org_id == last.org_id
            && self.remote == last.remote
            && self.reason == last.reason
            && self.problem == last.problem
    }
}

/// What the refresh remembers about one checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub format_version: u32,
    /// Each decision's entry, by its id.
    #[serde(default)]
    pub rules: BTreeMap<String, Entry>,
    /// [`list_fingerprint`] of the unnormalized list last reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unnormalized: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_repo: Option<ConnectedRepo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<Unresolved>,
    /// [`paths_fingerprint`] of the files `create --all` would send, as a
    /// signed-in refresh last listed them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_all: Option<String>,
    /// What the last refresh that read its decisions found, so a refresh
    /// says that none governs only when that's news.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub governing: Option<Governing>,
    /// Where the next signed-in read can start from instead of reading every
    /// decision, for the connected repository it was read for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_since: Option<ChangedSince>,
    /// When a refresh last started a read of every decision in the
    /// background, because its own ran out of time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_read_at: Option<DateTime<Utc>>,
    /// The reads of every decision that failed or ran out of time in a row,
    /// so the next waits longer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_read_failures: Option<FullReadFailures>,
}

/// Reads of every decision of one connected repository that failed or ran
/// out of time in a row, and when the last did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullReadFailures {
    pub repo_id: String,
    pub count: u32,
    pub last_at: DateTime<Utc>,
}

/// A signed-in read's `as_of` for one connected repository, and when the
/// last read of all its decisions was, which the next read uses to ask only
/// for what changed since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedSince {
    pub repo_id: String,
    /// The last read's `as_of`, sent back as `updated_since`.
    pub as_of: String,
    /// When the last read of every decision was.
    pub full_read_at: DateTime<Utc>,
}

/// Which decisions a refresh read, and whether any of them governs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Governing {
    pub origin: Origin,
    pub any: bool,
}

impl Governing {
    /// Whether a refresh that found `self` should say that no decision
    /// governs, after the last one found `last`: the first time it finds
    /// none, and again once some governed or the other decisions were read.
    pub fn none_is_news(self, last: Option<Governing>) -> bool {
        !self.any && last != Some(self)
    }
}

impl Record {
    /// Drop and set entries as a refresh decided.
    pub fn apply_edits(&mut self, set: &BTreeMap<String, Entry>, drop: &[String]) {
        for id in drop {
            self.rules.remove(id);
        }
        for (id, entry) in set {
            self.rules.insert(id.clone(), entry.clone());
        }
    }
}

// ── docs/adr ───────────────────────────────────────────────────────────────

/// A file under `docs/adr/` that isn't normalized, and why. A normalized
/// file has a version 2 ADR header naming its id and passes the save check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unnormalized {
    /// Its path from the repository root.
    pub path: String,
    /// The id its header names, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adr_id: Option<String>,
    pub reasons: Vec<String>,
    /// Whether `actual adr-bot` wrote it, so only `normalize --legacy`
    /// converts it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
}

/// A normalized decision file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocDecision {
    pub path: PathBuf,
    pub source: RuleSource,
    /// Whether its status governs, which gives it a rule file.
    pub governs: bool,
}

/// What [`scan_docs`] read under `docs/adr/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocScan {
    pub decisions: Vec<DocDecision>,
    pub unnormalized: Vec<Unnormalized>,
}

/// Read every decision file under `<root>/docs/adr/`, three levels down, as
/// a normalized decision or an unnormalized file with its reasons. Anything
/// under `docs/adr/drafts/` is left out, and so is an index, a README or a
/// template that carries no ADR header. `today` dates the save check, as the
/// server's save does.
pub fn scan_docs(root: &Path, today: &str) -> DocScan {
    let mut paths = Vec::new();
    files::collect_markdown(&root.join(DECISION_DIR), files::MAX_DEPTH, &mut paths);
    paths.sort();
    let mut scan = DocScan::default();
    let mut first_with: HashMap<String, String> = HashMap::new();
    for path in paths {
        let shown = relative(root, &path);
        if in_drafts(Path::new(&shown)) {
            continue;
        }
        let file = match files::read_decision_file(&path) {
            Ok(file) => file,
            Err(e) => {
                if !listed_apart(&path) {
                    scan.unnormalized.push(Unnormalized {
                        path: shown,
                        adr_id: None,
                        reasons: vec![e.to_string()],
                        legacy: false,
                    });
                }
                continue;
            }
        };
        let adr_id = file.adr_id().map(str::to_string);
        if adr_id.is_none() && listed_apart(&path) {
            continue;
        }
        if let Some(first) = adr_id.as_ref().and_then(|id| first_with.get(id)) {
            scan.unnormalized.push(Unnormalized {
                path: shown,
                adr_id,
                reasons: vec![format!("It has the same id as {first}.")],
                legacy: false,
            });
            continue;
        }
        if let Some(id) = &adr_id {
            first_with.insert(id.clone(), shown.clone());
        }
        match read_normalized(&file, file.is_draft(), today) {
            Ok(source) => scan.decisions.push(DocDecision {
                governs: file.meta.as_ref().is_some_and(|meta| meta.is_active()),
                source: RuleSource {
                    doc: Some(discovery::relative(root, &path)),
                    ..source
                },
                path,
            }),
            Err(reasons) => scan.unnormalized.push(Unnormalized {
                legacy: adr_id.is_none() && discovery::is_legacy(root, &file),
                path: shown,
                adr_id,
                reasons,
            }),
        }
    }
    scan
}

/// Whether `path`, from the repository root, is under `docs/adr/drafts/`,
/// which keeps work in progress.
pub fn in_drafts(path: &Path) -> bool {
    path.starts_with(Path::new(DECISION_DIR).join("drafts"))
}

/// Whether a file is an index, a README or a template by its name. Only a
/// file with no ADR header is judged so.
fn listed_apart(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    stem == "readme" || stem == "index" || stem.ends_with("template")
}

/// Whether a file under `docs/adr/` with no ADR header could be a decision
/// someone has yet to normalize: not a draft in progress, an index, a README
/// or a template.
pub fn is_decision_candidate(path: &Path) -> bool {
    !in_drafts(path) && !listed_apart(path)
}

/// The rule source a normalized file gives, or every reason it isn't
/// normalized. `as_draft` runs the save check the way a draft's save does.
pub fn read_normalized(
    file: &DecisionFile,
    as_draft: bool,
    today: &str,
) -> Result<RuleSource, Vec<String>> {
    let (Some(meta), Some(adr_id)) = (file.meta.as_ref(), file.adr_id()) else {
        return Err(vec![NO_HEADER.to_string()]);
    };
    let mut reasons = Vec::new();
    match meta.version.as_deref() {
        Some(HEADER_VERSION) => {}
        Some(other) => reasons.push(format!(
            "Its ADR header is version {other}, not {HEADER_VERSION}."
        )),
        None => reasons.push(format!(
            "Its ADR header has no `version: {HEADER_VERSION}` line."
        )),
    }
    match check_markdown(&file.body, as_draft, today).result {
        Ok(doc) if reasons.is_empty() => Ok(RuleSource {
            adr_id: adr_id.to_string(),
            title: doc.title,
            status: meta
                .status
                .clone()
                .unwrap_or_else(|| "accepted".to_string()),
            scope_root: meta
                .root
                .clone()
                .unwrap_or_else(|| REPOSITORY_ROOT.to_string()),
            scope_paths: meta.paths.clone(),
            policies: doc.policies,
            policy_ids: None,
            doc: None,
        }),
        Ok(_) => Err(reasons),
        Err(problems) => {
            reasons.extend(problems);
            Err(reasons)
        }
    }
}

/// The fingerprint the record keeps of an unnormalized list, so a refresh
/// reports the list only when it changed.
pub fn list_fingerprint(list: &[Unnormalized]) -> String {
    sha256_hex(serde_json::to_string(list).unwrap_or_default().as_bytes())
}

/// The fingerprint the record keeps of a list of paths, so a refresh lists
/// them only when they changed.
pub fn paths_fingerprint(paths: &[String]) -> String {
    sha256_hex(paths.join("\n").as_bytes())
}

// ── planning ───────────────────────────────────────────────────────────────

/// One change to a rule file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A governing decision with no rule file yet.
    Write { path: PathBuf, text: String },
    /// A rule file whose decision changed after it was written.
    Rewrite { path: PathBuf, text: String },
    /// A rule file whose decision no longer governs.
    Remove { path: PathBuf },
    /// The rule file of a row merged into a decision that has its own file,
    /// with how many of its policy IDs that file doesn't print.
    Merged { path: PathBuf, changed_ids: usize },
}

/// What a refresh does: each change with the decision it is for, and the
/// record entries to set and drop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub changes: Vec<(String, Change)>,
    pub set: BTreeMap<String, Entry>,
    pub drop: Vec<String>,
}

/// Builds a [`Plan`] against the rule files on disk, by the id each names,
/// and the record.
pub struct Planner<'a> {
    root: &'a Path,
    on_disk: &'a BTreeMap<String, PathBuf>,
    record: &'a Record,
    /// Rewrite every rule file that says anything but what its decision
    /// would write, whoever wrote it (`actual adr refresh --rewrite`).
    pub rewrite: bool,
    pub plan: Plan,
}

/// Whether the file at `path` says anything but what `source` writes under
/// that name.
fn differs(root: &Path, path: &Path, source: &RuleSource) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    std::fs::read_to_string(root.join(path))
        .map_or(true, |text| text != render_rule_file(source, name).1)
}

/// Whether the file at `path` is, byte for byte, what a CLI whose rule ids
/// took four hex digits wrote for `source` under that name. TODO(rule-id
/// rename): remove in 0.20, with `four_hex_ids` and `width_only`.
fn written_with_four_hex_ids(root: &Path, path: &Path, source: &RuleSource) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    let new = render_rule_file(source, name).1;
    let old = four_hex_ids(source, &new);
    old != new && std::fs::read_to_string(root.join(path)).is_ok_and(|text| text == old)
}

/// Whether the rule file at `path` records, as this CLI writes it, the
/// digest of a doc that no longer matches `source`: the doc changed after
/// the file was written, and the record took the file as it stood, as on a
/// checkout that pulled both. `actual adr discover` calls this stale.
fn stale_local_digest(root: &Path, path: &Path, source: &RuleSource) -> bool {
    files::read_decision_file(&root.join(path))
        .ok()
        .and_then(|file| file.source)
        .is_some_and(|recorded| recorded.is_local() && recorded.digest != source_digest(source))
}

impl<'a> Planner<'a> {
    pub fn new(root: &'a Path, on_disk: &'a BTreeMap<String, PathBuf>, record: &'a Record) -> Self {
        Self {
            root,
            on_disk,
            record,
            rewrite: false,
            plan: Plan::default(),
        }
    }

    /// Weigh decision `adr_id` from `origin`: `source` while it governs, else
    /// `None`. A governing decision with no rule file gets one; one whose
    /// file the record knows is rewritten when its fingerprint moved, or
    /// whenever `changed` says the caller just changed the decision; one
    /// whose file the record doesn't know is recorded as the file stands,
    /// unless it is the text a CLI wrote with four-digit rule ids, which is
    /// rewritten once, or [`Self::rewrite`] is set and it differs. A file
    /// this CLI wrote from a doc that has changed since is rewritten either
    /// way. A
    /// decision that doesn't govern loses the rule file naming it.
    pub fn decision(
        &mut self,
        adr_id: &str,
        source: Option<&RuleSource>,
        origin: Origin,
        changed: bool,
    ) {
        let plan = &mut self.plan;
        let Some(source) = source else {
            if let Some(path) = self.on_disk.get(adr_id) {
                plan.changes
                    .push((adr_id.to_string(), Change::Remove { path: path.clone() }));
            }
            if self.record.rules.contains_key(adr_id) {
                plan.drop.push(adr_id.to_string());
            }
            return;
        };
        let fingerprint = fingerprint(source);
        let known = self
            .record
            .rules
            .get(adr_id)
            .filter(|entry| entry.origin == origin);
        // A fingerprint that moved only because rule ids went from four hex
        // digits to eight is no change to the decision: the file is renamed
        // only when it is this CLI's four-digit text, as it wrote it.
        let width_only = known.is_some_and(|entry| {
            let four =
                sha256_hex(four_hex_ids(source, &render_rule_file(source, None).1).as_bytes());
            entry.fingerprint == four && four != fingerprint
        });
        match (self.on_disk.get(adr_id), known) {
            (None, _) => {
                let (name, text) = render_rule_file(source, None);
                let path = self.root.join(RULES_DIR).join(name);
                plan.changes
                    .push((adr_id.to_string(), Change::Write { path, text }));
            }
            (Some(path), known)
                if changed
                    || (known.is_some_and(|entry| entry.fingerprint != fingerprint)
                        && !width_only)
                    || ((known.is_none() || width_only)
                        && written_with_four_hex_ids(self.root, path, source))
                    || (self.rewrite && differs(self.root, path, source))
                    || (origin == Origin::DocsAdr
                        && stale_local_digest(self.root, path, source)) =>
            {
                let name = path.file_name().and_then(|name| name.to_str());
                let (_, text) = render_rule_file(source, name);
                plan.changes.push((
                    adr_id.to_string(),
                    Change::Rewrite {
                        path: path.clone(),
                        text,
                    },
                ));
            }
            // A file left as it is keeps its entry, or takes the eight-digit
            // fingerprint when only the id width moved it.
            (Some(_), Some(_)) if !width_only => return,
            (Some(_), _) => {}
        }
        plan.set.insert(
            adr_id.to_string(),
            Entry {
                fingerprint,
                origin,
                path: None,
            },
        );
    }

    /// Record that governing decision `adr_id`'s file is at `path`, from the
    /// repository root, when the plan or the record doesn't say so already.
    fn locate(&mut self, adr_id: &str, path: &str) {
        let path = Some(path.to_string());
        if let Some(entry) = self.plan.set.get_mut(adr_id) {
            entry.path = path;
        } else if let Some(entry) = self
            .record
            .rules
            .get(adr_id)
            .filter(|entry| entry.origin == Origin::DocsAdr && entry.path != path)
        {
            let entry = Entry {
                path,
                ..entry.clone()
            };
            self.plan.set.insert(adr_id.to_string(), entry);
        }
    }

    /// A decision `origin` no longer has. Its rule file goes only when the
    /// record shows the refresh wrote or met it for that decision, so a rule
    /// file from elsewhere is never removed.
    fn gone(&mut self, adr_id: &str, origin: Origin) {
        if !self
            .record
            .rules
            .get(adr_id)
            .is_some_and(|entry| entry.origin == origin)
        {
            return;
        }
        if let Some(path) = self.on_disk.get(adr_id) {
            self.plan
                .changes
                .push((adr_id.to_string(), Change::Remove { path: path.clone() }));
        }
        self.plan.drop.push(adr_id.to_string());
    }
}

/// The plan that brings `.actual/rules/` in step with the decision files
/// under `docs/adr/`. An unnormalized file keeps the rule file its decision
/// last had.
pub fn plan_from_docs(
    root: &Path,
    scan: &DocScan,
    on_disk: &BTreeMap<String, PathBuf>,
    record: &Record,
    rewrite: bool,
) -> Plan {
    let mut planner = Planner::new(root, on_disk, record);
    planner.rewrite = rewrite;
    for doc in &scan.decisions {
        planner.decision(
            &doc.source.adr_id,
            doc.governs.then_some(&doc.source),
            Origin::DocsAdr,
            false,
        );
        if doc.governs {
            planner.locate(&doc.source.adr_id, &relative(root, &doc.path));
        }
    }
    // A followed decision whose file is still there but can't be read, or
    // lost its header, keeps its rule file until the file reads again.
    let unread: HashSet<&str> = scan
        .unnormalized
        .iter()
        .filter(|u| u.adr_id.is_none())
        .map(|u| u.path.as_str())
        .collect();
    let present: HashSet<&str> = scan
        .decisions
        .iter()
        .map(|doc| doc.source.adr_id.as_str())
        .chain(scan.unnormalized.iter().filter_map(|u| u.adr_id.as_deref()))
        .chain(record.rules.iter().filter_map(|(id, entry)| {
            let path = entry.path.as_deref()?;
            unread.contains(path).then_some(id.as_str())
        }))
        .collect();
    for id in record.rules.keys() {
        if !present.contains(id.as_str()) {
            planner.gone(id, Origin::DocsAdr);
        }
    }
    planner.plan
}

/// The plan that brings `.actual/rules/` in step with the repository's
/// decisions in Actual AI: each decision's id with what it asks of its rule
/// file. A decision listed twice counts once. `rewrite` rewrites every rule
/// file that differs from its decision.
///
/// `complete` says `decisions` is every decision of the repository, so a
/// rule file the record wrote from Actual AI for a decision not among them
/// goes. A changed-since read isn't complete: a decision it leaves out only
/// didn't change, and keeps its rule file.
///
/// A governing decision's merged rows lose the rule files naming them, after
/// its own file's change, so a failed write keeps them. A row that is itself
/// a listed decision, or whose file is the decision's own, keeps its file.
pub fn plan_from_cloud(
    root: &Path,
    decisions: &[(String, CloudRule)],
    on_disk: &BTreeMap<String, PathBuf>,
    record: &Record,
    complete: bool,
    rewrite: bool,
) -> Plan {
    let mut planner = Planner::new(root, on_disk, record);
    planner.rewrite = rewrite;
    let mut listed = HashSet::new();
    for (id, rule) in decisions {
        if !listed.insert(id.as_str()) {
            continue;
        }
        match rule {
            CloudRule::Governs { source, .. } => {
                planner.decision(id, Some(source), Origin::ActualAi, false)
            }
            CloudRule::Retired => planner.decision(id, None, Origin::ActualAi, false),
            // An updated decision keeps whatever rule file it has; with
            // none, the record forgets it, so its missing file doesn't make
            // every refresh read every decision until the update is settled.
            CloudRule::Pending => {
                if !on_disk.contains_key(id.as_str()) && record.rules.contains_key(id.as_str()) {
                    planner.plan.drop.push(id.clone());
                }
            }
        }
    }
    let mut merged = HashSet::new();
    for (id, rule) in decisions {
        let CloudRule::Governs {
            source,
            merged: rows,
        } = rule
        else {
            continue;
        };
        let own = on_disk.get(id).cloned().unwrap_or_else(|| {
            root.join(RULES_DIR)
                .join(rule_file_name(&source.adr_id, &source.title))
        });
        for row in rows {
            if listed.contains(row.as_str()) || !merged.insert(row.as_str()) {
                continue;
            }
            if let Some(path) = on_disk.get(row).filter(|path| **path != own) {
                let kept = source.policy_ids.as_deref().unwrap_or_default();
                let changed_ids = policy_ids_in(path)
                    .iter()
                    .filter(|id| !kept.contains(id))
                    .count();
                planner.plan.changes.push((
                    id.clone(),
                    Change::Merged {
                        path: path.clone(),
                        changed_ids,
                    },
                ));
            }
            if record.rules.contains_key(row) {
                planner.plan.drop.push(row.clone());
            }
        }
    }
    if complete {
        for id in record.rules.keys() {
            if !listed.contains(id.as_str()) && !merged.contains(id.as_str()) {
                planner.gone(id, Origin::ActualAi);
            }
        }
    }
    planner.plan
}

// ── applying ───────────────────────────────────────────────────────────────

/// What applying a plan did to `.actual/rules/`, each path from the
/// repository root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Applied {
    pub written: Vec<String>,
    pub rewritten: Vec<String>,
    pub removed: Vec<String>,
    /// The rule files of rows merged into one decision's file, removed.
    pub merged: Vec<String>,
    /// How many policy IDs those files printed that the decisions' own
    /// files don't.
    pub merged_changed_ids: usize,
    /// Each change that failed, with the reason.
    pub problems: Vec<String>,
    /// Why the record of these changes couldn't be saved, when it couldn't:
    /// rule files then stop following their decisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_problem: Option<String>,
}

impl Applied {
    /// How many rule files changed.
    pub fn changed(&self) -> usize {
        self.written.len() + self.rewritten.len() + self.removed.len()
    }
}

/// Make the plan's changes. Returns what happened, and the plan's record
/// edits less those of any decision whose change failed, so the next
/// refresh tries it again. A decision's later changes wait for a failed one.
pub fn apply(root: &Path, plan: Plan) -> (Applied, BTreeMap<String, Entry>, Vec<String>) {
    let mut applied = Applied::default();
    let mut failed = HashSet::new();
    for (id, change) in &plan.changes {
        if failed.contains(id) {
            continue;
        }
        let (path, result, done) = match change {
            Change::Write { path, text } => {
                (path, files::write_atomic(path, text), &mut applied.written)
            }
            Change::Rewrite { path, text } => (
                path,
                files::write_atomic(path, text),
                &mut applied.rewritten,
            ),
            Change::Remove { path } => (path, remove(path), &mut applied.removed),
            Change::Merged { path, changed_ids } => {
                let result = remove(path);
                if result.is_ok() {
                    applied.merged_changed_ids += changed_ids;
                }
                (path, result, &mut applied.merged)
            }
        };
        match result {
            Ok(()) => done.push(relative(root, path)),
            Err(e) => {
                applied
                    .problems
                    .push(format!("{}: {e}", relative(root, path)));
                failed.insert(id.clone());
            }
        }
    }
    let set = plan
        .set
        .into_iter()
        .filter(|(id, _)| !failed.contains(id))
        .collect();
    let drop = plan
        .drop
        .into_iter()
        .filter(|id| !failed.contains(id))
        .collect();
    (applied, set, drop)
}

/// The policy IDs the rule file at `path` prints; none when it can't be read.
fn policy_ids_in(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| crate::rules::parse::parse_rule_document(path, &text).ok())
        .map(|doc| doc.rules.into_iter().map(|rule| rule.id).collect())
        .unwrap_or_default()
}

/// Remove `path`; one already gone counts as removed.
fn remove(path: &Path) -> Result<(), crate::error::ActualError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// `path` from `root` when it is inside it.
pub fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::parse_rule_document;
    use crate::rules::types::RuleLevel;
    use tempfile::tempdir;

    const TODAY: &str = "2026-11-20";
    const ID: &str = "0b6f7e2a-1111-4111-8111-111111111111";

    fn source(title: &str, statement: &str) -> RuleSource {
        RuleSource {
            adr_id: ID.to_string(),
            title: title.to_string(),
            status: "accepted".to_string(),
            scope_root: ".".to_string(),
            scope_paths: Vec::new(),
            policies: vec![Policy {
                level: RuleLevel::MustNot,
                statement: statement.to_string(),
            }],
            policy_ids: None,
            doc: None,
        }
    }

    /// A decision file as `actual adr create` writes one.
    fn decision_file(id: &str, status: &str, title: &str, policy: &str) -> String {
        format!(
            "---\nversion: 2\nname: {id}-x\ndescription: {title}\nmetadata:\n  actual:\n    adr_id: {id}\n    status: {status}\n  scope:\n    root: .\n---\n\n# {title}\n\nStatus: accepted\nDate: 2026-11-19\nDeciders: \n\n## Context\n\n- Why.\n\n## Decision\n\n1. {policy}\n"
        )
    }

    fn write(root: &Path, relative: &str, text: &str) -> PathBuf {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn a_rule_file_parses_with_its_rules_under_the_syncs_name() {
        let src = source("Use Postgres", "Add a second database.");
        let (name, text) = render_rule_file(&src, None);
        assert_eq!(name, rule_file_name(ID, "Use Postgres"));
        let path = PathBuf::from(RULES_DIR).join(&name);
        let doc = parse_rule_document(&path, &text).unwrap();
        assert!(doc.is_active());
        assert_eq!(doc.rules.len(), 1);
        assert_eq!(doc.rules[0].level, RuleLevel::MustNot);
        assert_eq!(doc.rules[0].id, "R-0B6F7E2A-001");
        assert_eq!(policy_rule_id(ID, 1), "R-0B6F7E2A-001");
        assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);

        // An existing file keeps its own name, which its header repeats.
        let (kept, text) = render_rule_file(&src, Some("security-db-1a2b.md"));
        assert_eq!(kept, "security-db-1a2b.md");
        assert!(text.contains("\nname: security-db-1a2b\n"), "{text}");
        // The fingerprint ignores the name and follows the content.
        assert_eq!(fingerprint(&src), fingerprint(&src.clone()));
        assert_ne!(
            fingerprint(&src),
            fingerprint(&source("Use Postgres", "Add a cache."))
        );
    }

    #[test]
    fn a_rule_file_prints_stored_policy_ids_and_numbers_them_without() {
        let mut src = source("Use Postgres", "Add a second database.");
        src.policies.push(Policy {
            level: RuleLevel::Must,
            statement: "Back up nightly.".to_string(),
        });
        let ids = |text: &str| -> Vec<String> {
            let path = PathBuf::from(RULES_DIR).join("r.md");
            let doc = parse_rule_document(&path, text).unwrap();
            doc.rules.iter().map(|rule| rule.id.clone()).collect()
        };
        let numbered = render_rule_file(&src, None).1;
        assert_eq!(ids(&numbered), ["R-0B6F7E2A-001", "R-0B6F7E2A-002"]);
        // Stored IDs print as they are, whatever the decision's own id.
        let stored = RuleSource {
            policy_ids: Some(vec!["R-LM-001".to_string(), "R-AAAAAAAA-007".to_string()]),
            ..src.clone()
        };
        let text = render_rule_file(&stored, None).1;
        assert_eq!(ids(&text), ["R-LM-001", "R-AAAAAAAA-007"]);
        assert!(
            text.contains("- **R-AAAAAAAA-007** MUST: Back up nightly.\n"),
            "{text}"
        );
        assert_ne!(fingerprint(&src), fingerprint(&stored));
    }

    #[test]
    fn a_rule_file_from_a_decision_file_records_it_as_adr_new_does() {
        // Written from Actual AI: no record, as the sync writes none.
        let cloud = source("Use Postgres", "Add a second database.");
        let (name, text) = render_rule_file(&cloud, None);
        let read = files::decision_file_from_text(Path::new(&name), &text);
        assert_eq!(read.source, None);

        // Written from docs/adr/: the rule file `adr new` and `adr normalize`
        // write for the same decision, byte for byte.
        let local = RuleSource {
            doc: Some("docs/adr/a.md".to_string()),
            ..cloud
        };
        let (name, text) = render_rule_file(&local, None);
        let doc = ContextFile {
            title: local.title.clone(),
            policies: local.policies.clone(),
            ..ContextFile::default()
        };
        let decision = crate::adr::pair::Decision {
            doc: &doc,
            adr_id: ID,
            status: "accepted",
            root: REPOSITORY_ROOT,
            scope: &[],
        };
        assert_eq!(text, decision.rule_text(&name, "docs/adr/a.md"));
        let read = files::decision_file_from_text(Path::new(&name), &text);
        assert_eq!(read.source.unwrap().path, "docs/adr/a.md");
        // A decision file that moves moves the fingerprint.
        let moved = RuleSource {
            doc: Some("docs/adr/b.md".to_string()),
            ..local.clone()
        };
        assert_ne!(fingerprint(&local), fingerprint(&moved));
    }

    #[test]
    fn scan_reads_decisions_and_lists_each_unnormalized_file_with_its_reasons() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "docs/adr/a.md",
            &decision_file("id-a", "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        write(
            root,
            "docs/adr/b.md",
            &decision_file("id-b", "draft", "Use Redis", "MUST: Use Redis."),
        );
        write(
            root,
            "docs/adr/plain.md",
            "# Use Kafka\n\n## Decision\n\nKafka.\n",
        );
        write(
            root,
            "docs/adr/v1.md",
            &decision_file("id-c", "accepted", "Use S3", "MUST: Use S3.")
                .replace("version: 2\n", ""),
        );
        write(
            root,
            "docs/adr/copy.md",
            &decision_file("id-a", "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        write(
            root,
            "docs/adr/empty.md",
            &decision_file("id-d", "accepted", "No rules", "Nothing."),
        );
        // Left out: an index, a template, a draft in progress, other files.
        write(root, "docs/adr/README.md", "# Decisions\n");
        write(root, "docs/adr/0000-template.md", "# Title\n");
        // An unreadable index is still an index.
        std::fs::write(root.join("docs/adr/index.md"), [0xff, 0xfe]).unwrap();
        write(root, "docs/adr/drafts/wip.md", "# WIP\n");
        write(root, "docs/adr/notes.txt", "not markdown");
        // A decision named like a template is still a decision.
        write(
            root,
            "docs/adr/id-t-use-one-pr-template.md",
            &decision_file("id-t", "accepted", "Use one PR template", "MUST: Use it."),
        );
        let scan = scan_docs(root, TODAY);
        let ids: Vec<(&str, bool)> = scan
            .decisions
            .iter()
            .map(|d| (d.source.adr_id.as_str(), d.governs))
            .collect();
        assert_eq!(ids, [("id-a", true), ("id-b", false), ("id-t", true)]);
        assert!(is_decision_candidate(Path::new(
            "docs/adr/0007-use-kafka.md"
        )));
        assert!(!is_decision_candidate(Path::new(
            "docs/adr/adr-template.md"
        )));
        assert!(!is_decision_candidate(Path::new("docs/adr/drafts/a.md")));
        assert_eq!(scan.decisions[0].source.title, "Use Postgres");
        let listed: Vec<(&str, &str)> = scan
            .unnormalized
            .iter()
            .map(|u| {
                (
                    u.path.as_str(),
                    u.reasons[0].split(" Expect").next().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("docs/adr/copy.md", "It has the same id as docs/adr/a.md."),
                ("docs/adr/empty.md", "No policies found."),
                ("docs/adr/plain.md", NO_HEADER),
                ("docs/adr/v1.md", "Its ADR header has no `version: 2` line."),
            ],
            "{:#?}",
            scan.unnormalized
        );
        assert_eq!(scan.unnormalized[1].adr_id.as_deref(), Some("id-d"));
        assert!(scan.unnormalized[2].adr_id.is_none());
    }

    #[test]
    fn scan_marks_the_files_adr_bot_wrote() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let id = "0b6f7e2a-3333-4333-8333-333333333333";
        write(
            root,
            &format!("docs/adr/{id}-use-kafka.md"),
            "# Use Kafka\n",
        );
        write(
            root,
            &format!(".claude/rules/{id}.md"),
            &format!("<rule_activation id=\"{id}\">\n"),
        );
        write(root, "docs/adr/plain.md", "# Use Redis\n");
        // A `.claude/rules/` file that isn't adr-bot's doesn't count.
        write(root, "docs/adr/nice.md", "# Be nice\n");
        write(root, ".claude/rules/nice.md", "Be nice.\n");
        let scan = scan_docs(root, TODAY);
        let legacy: Vec<(&str, bool)> = scan
            .unnormalized
            .iter()
            .map(|u| (u.path.as_str(), u.legacy))
            .collect();
        assert_eq!(
            legacy,
            [
                (format!("docs/adr/{id}-use-kafka.md").as_str(), true),
                ("docs/adr/nice.md", false),
                ("docs/adr/plain.md", false),
            ]
        );
        // The flag is news for the record only where a file has it.
        let plain: Vec<Unnormalized> = scan.unnormalized[1..].to_vec();
        assert!(!serde_json::to_string(&plain).unwrap().contains("legacy"));
    }

    #[test]
    fn scan_names_another_header_version_and_an_unreadable_file() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "docs/adr/v3.md",
            &decision_file("id-a", "accepted", "T", "MUST: Do it.")
                .replace("version: 2", "version: 3"),
        );
        std::fs::write(root.join("docs/adr/binary.md"), [0xff, 0xfe]).unwrap();
        let scan = scan_docs(root, TODAY);
        assert!(scan.decisions.is_empty());
        assert_eq!(
            scan.unnormalized[1].reasons[0],
            "Its ADR header is version 3, not 2."
        );
        assert!(scan.unnormalized[0].path.ends_with("binary.md"));
        assert_ne!(
            list_fingerprint(&scan.unnormalized),
            list_fingerprint(&scan.unnormalized[..1])
        );
    }

    fn on_disk(root: &Path) -> BTreeMap<String, PathBuf> {
        files::rule_files_by_id(root)
    }

    fn run(root: &Path, record: &mut Record) -> Applied {
        let scan = scan_docs(root, TODAY);
        let plan = plan_from_docs(root, &scan, &on_disk(root), record, false);
        let (applied, set, drop) = apply(root, plan);
        record.apply_edits(&set, &drop);
        applied
    }

    #[test]
    fn docs_refresh_writes_rewrites_and_removes_accepted_decisions_rule_files() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let doc = write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        write(
            root,
            "docs/adr/b.md",
            &decision_file("id-b", "draft", "Use Redis", "MUST: Use Redis."),
        );
        let mut record = Record::default();

        let first = run(root, &mut record);
        let name = rule_file_name(ID, "Use Postgres");
        assert_eq!(first.written, [format!("{RULES_DIR}/{name}")]);
        assert!(first.problems.is_empty());
        assert_eq!(record.rules[ID].origin, Origin::DocsAdr);
        // Nothing changed, so nothing is written again.
        assert_eq!(run(root, &mut record), Applied::default());
        // The rule file records its decision file, so `adr discover` reads
        // the pair as this CLI's and current.
        let managed = |root: &Path| {
            discovery::discover(root).into_iter().any(|entry| {
                entry.adr_id.as_deref() == Some(ID) && entry.state == discovery::State::Managed
            })
        };
        assert!(managed(root));

        // An edit to the decision rewrites its rule file.
        std::fs::write(
            &doc,
            decision_file(
                ID,
                "accepted",
                "Use Postgres",
                "MUST NOT: Add a second database.",
            ),
        )
        .unwrap();
        let edited = run(root, &mut record);
        assert_eq!(edited.rewritten, [format!("{RULES_DIR}/{name}")]);
        let text = std::fs::read_to_string(root.join(RULES_DIR).join(&name)).unwrap();
        assert!(text.contains("MUST NOT: Add a second database."), "{text}");
        assert!(managed(root));

        // A decision file that moves has its rule file written again, naming
        // the file where it is now.
        let moved = root.join("docs/adr/c.md");
        std::fs::rename(&doc, &moved).unwrap();
        assert_eq!(
            run(root, &mut record).rewritten,
            [format!("{RULES_DIR}/{name}")]
        );
        assert_eq!(record.rules[ID].path.as_deref(), Some("docs/adr/c.md"));
        assert!(managed(root));

        // A deleted decision file takes its rule file with it.
        std::fs::remove_file(&moved).unwrap();
        let gone = run(root, &mut record);
        assert_eq!(gone.removed, [format!("{RULES_DIR}/{name}")]);
        assert!(record.rules.is_empty());
        assert!(!root.join(RULES_DIR).join(&name).exists());
    }

    #[test]
    fn docs_refresh_gives_a_rule_file_written_with_four_hex_ids_the_eight_hex_ones() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        let mut record = Record::default();
        run(root, &mut record);
        let path = root
            .join(RULES_DIR)
            .join(rule_file_name(ID, "Use Postgres"));
        // What a CLI that took four hex digits wrote and recorded for the same decision.
        let old = std::fs::read_to_string(&path)
            .unwrap()
            .replace("R-0B6F7E2A-", "R-0B6F-");
        std::fs::write(&path, &old).unwrap();
        record.rules.get_mut(ID).unwrap().fingerprint = sha256_hex(old.as_bytes());

        assert_eq!(run(root, &mut record).rewritten.len(), 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("- **R-0B6F7E2A-001** MUST: Use Postgres."),
            "{text}"
        );
        assert!(!text.contains("R-0B6F-"), "{text}");
        assert_eq!(run(root, &mut record), Applied::default());
    }

    #[test]
    fn docs_refresh_records_a_file_it_did_not_write_and_rewrites_it_only_after_a_change() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let doc = write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        // A rule file the sync wrote, with its own words and name.
        let synced = write(
            root,
            ".actual/rules/data-postgres-9f9f.md",
            &format!(
                "---\nversion: 2\nname: data-postgres-9f9f\nmetadata:\n  actual:\n    adr_id: {ID}\n    status: accepted\n---\n\n# Postgres\n\n### Rules\n\n- **R-0B6F7E2A-001** MUST: Store data in Postgres.\n"
            ),
        );
        let before = std::fs::read_to_string(&synced).unwrap();
        let mut record = Record::default();
        assert_eq!(run(root, &mut record), Applied::default());
        assert_eq!(std::fs::read_to_string(&synced).unwrap(), before);
        assert!(record.rules.contains_key(ID));

        std::fs::write(
            &doc,
            decision_file(ID, "accepted", "Use Postgres", "SHOULD: Use Postgres."),
        )
        .unwrap();
        let edited = run(root, &mut record);
        assert_eq!(
            edited.rewritten,
            [format!("{RULES_DIR}/data-postgres-9f9f.md")]
        );
        assert!(std::fs::read_to_string(&synced)
            .unwrap()
            .contains("SHOULD: Use Postgres."));
    }

    #[test]
    fn docs_refresh_keeps_the_rule_file_of_a_decision_file_it_can_no_longer_read() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let text = decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres.");
        let doc = write(root, "docs/adr/a.md", &text);
        // A header-less ADR nobody followed, as a repository keeps from
        // before it normalized its files.
        write(
            root,
            "docs/adr/0001-old.md",
            "# Use MySQL\n\nWe chose MySQL.\n",
        );
        let mut record = Record::default();
        assert_eq!(run(root, &mut record).written.len(), 1);
        assert_eq!(record.rules[ID].path.as_deref(), Some("docs/adr/a.md"));
        let rule = root
            .join(RULES_DIR)
            .join(rule_file_name(ID, "Use Postgres"));
        let before = std::fs::read(&rule).unwrap();

        // Saved as UTF-16, conflicted inside its header, then readable again:
        // the rule file stays as it is throughout.
        let broken_header = text.replacen("---\n", "---\n<<<<<<< ours\n", 1);
        for broken in [vec![0xff, 0xfe, 0x23, 0x00], broken_header.into_bytes()] {
            std::fs::write(&doc, broken).unwrap();
            assert_eq!(run(root, &mut record), Applied::default());
            assert_eq!(std::fs::read(&rule).unwrap(), before);
        }
        std::fs::write(&doc, &text).unwrap();
        assert_eq!(run(root, &mut record), Applied::default());
        assert_eq!(std::fs::read(&rule).unwrap(), before);

        // A record from before paths learns this one with no file change, and
        // a deleted file still takes its rule file with it.
        record.rules.get_mut(ID).unwrap().path = None;
        assert_eq!(run(root, &mut record), Applied::default());
        assert_eq!(record.rules[ID].path.as_deref(), Some("docs/adr/a.md"));
        std::fs::remove_file(&doc).unwrap();
        assert_eq!(run(root, &mut record).removed.len(), 1);
        assert!(!rule.exists());
    }

    #[test]
    fn docs_refresh_leaves_rule_files_from_elsewhere_and_an_unnormalized_decisions_file() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let hand = write(
            root,
            ".actual/rules/hand.md",
            "# Our rules\n\n### Rules\n\n- **R-1** MUST: Be kind.\n",
        );
        let cloud = write(
            root,
            ".actual/rules/cloud.md",
            "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: cloud-1\n---\n# T\n",
        );
        let doc = write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        let mut record = Record::default();
        assert_eq!(run(root, &mut record).written.len(), 1);
        // The decision file breaks: its last rule file stays while it's listed.
        std::fs::write(
            &doc,
            decision_file(ID, "accepted", "Use Postgres", "Use it."),
        )
        .unwrap();
        assert_eq!(run(root, &mut record), Applied::default());
        assert!(root
            .join(RULES_DIR)
            .join(rule_file_name(ID, "Use Postgres"))
            .exists());
        assert!(hand.exists() && cloud.exists());
    }

    #[test]
    fn docs_refresh_removes_a_draft_decisions_rule_file_and_any_status_that_stops_governing() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let doc = write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        let mut record = Record::default();
        run(root, &mut record);
        std::fs::write(
            &doc,
            decision_file(ID, "superseded", "Use Postgres", "MUST: Use Postgres."),
        )
        .unwrap();
        let retired = run(root, &mut record);
        assert_eq!(retired.removed.len(), 1);
        assert!(record.rules.is_empty());

        // A decision a person took back for review stops governing too.
        for status in ["proposed", "WIP"] {
            std::fs::write(
                &doc,
                decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
            )
            .unwrap();
            run(root, &mut record);
            assert_eq!(record.rules.len(), 1, "{status}");
            std::fs::write(
                &doc,
                decision_file(ID, status, "Use Postgres", "MUST: Use Postgres."),
            )
            .unwrap();
            assert_eq!(run(root, &mut record).removed.len(), 1, "{status}");
            assert!(record.rules.is_empty(), "{status}");
        }

        // A draft's rule file goes even when the record never met it, as an
        // older `adr new` left one beside each draft.
        let draft_rule = write(
            root,
            ".actual/rules/old-draft.md",
            "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: id-b\n    status: draft\n---\n# T\n",
        );
        write(
            root,
            "docs/adr/b.md",
            &decision_file("id-b", "draft", "Use Redis", "MUST: Use Redis."),
        );
        assert_eq!(
            run(root, &mut record).removed,
            [".actual/rules/old-draft.md"]
        );
        assert!(!draft_rule.exists());
    }

    #[test]
    fn eight_hex_ids_leave_a_sync_written_file_as_it_is_and_rename_the_clis_own_unrecorded_one() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let active = source("Use Postgres", "Add a second database.");
        let decisions = vec![(
            ID.to_string(),
            CloudRule::Governs {
                source: active.clone(),
                merged: Vec::new(),
            },
        )];
        let (name, eight) = render_rule_file(&active, None);
        let four = four_hex_ids(&active, &eight);
        assert!(four.contains("**R-0B6F-001**") && eight.contains("**R-0B6F7E2A-001**"));

        // A file the sync wrote, which a four-digit refresh recorded under its
        // own rendering: kept byte for byte, the entry takes the new fingerprint.
        let sync_text = format!(
            "{}\n# Use Postgres\n\n### Rules\n\n- **R-LM-001** MUST NOT: Sync prose.\n",
            eight.split("\n# ").next().unwrap()
        );
        let path = write(root, &format!("{RULES_DIR}/{name}"), &sync_text);
        let mut record = Record::default();
        record.rules.insert(
            ID.to_string(),
            Entry {
                fingerprint: sha256_hex(four.as_bytes()),
                origin: Origin::ActualAi,
                path: None,
            },
        );
        let plan = plan_from_cloud(root, &decisions, &on_disk(root), &record, true, false);
        let (applied, set, drop) = apply(root, plan);
        record.apply_edits(&set, &drop);
        assert!(applied.rewritten.is_empty(), "{applied:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), sync_text);
        assert_eq!(record.rules[ID].fingerprint, fingerprint(&active));
        assert!(
            plan_from_cloud(root, &decisions, &on_disk(root), &record, true, false)
                .changes
                .is_empty()
        );

        // The CLI's own four-digit file in a checkout whose record never met it
        // (a fresh clone): renamed once.
        std::fs::write(&path, &four).unwrap();
        let mut record = Record::default();
        let plan = plan_from_cloud(root, &decisions, &on_disk(root), &record, true, false);
        let (applied, set, drop) = apply(root, plan);
        record.apply_edits(&set, &drop);
        assert_eq!(applied.rewritten.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), eight);
        assert!(
            plan_from_cloud(root, &decisions, &on_disk(root), &record, true, false)
                .changes
                .is_empty()
        );
    }

    #[test]
    fn a_decision_with_no_rule_ids_is_not_rewritten_on_every_refresh() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let mut bare = source("Use Postgres", "Add a second database.");
        bare.policies.clear();
        let decisions = vec![(
            ID.to_string(),
            CloudRule::Governs {
                source: bare.clone(),
                merged: Vec::new(),
            },
        )];
        let (name, text) = render_rule_file(&bare, None);
        assert!(!text.contains("**R-"));
        write(root, &format!("{RULES_DIR}/{name}"), &text);
        let mut record = Record::default();
        for _ in 0..3 {
            let plan = plan_from_cloud(root, &decisions, &on_disk(root), &record, true, false);
            let (applied, set, drop) = apply(root, plan);
            record.apply_edits(&set, &drop);
            assert!(applied.rewritten.is_empty(), "{applied:?}");
        }
    }

    #[test]
    fn cloud_plan_writes_active_decisions_and_removes_the_ones_that_left() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let active = source("Use Postgres", "Add a second database.");
        let mut record = Record::default();
        let decisions = vec![
            (
                ID.to_string(),
                CloudRule::Governs {
                    source: active.clone(),
                    merged: Vec::new(),
                },
            ),
            ("archived-1".to_string(), CloudRule::Retired),
        ];
        let archived_rule = write(
            root,
            ".actual/rules/archived.md",
            "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: archived-1\n---\n# T\n",
        );
        let plan = plan_from_cloud(root, &decisions, &on_disk(root), &record, true, false);
        let (applied, set, drop) = apply(root, plan);
        record.apply_edits(&set, &drop);
        assert_eq!(applied.written.len(), 1);
        assert_eq!(applied.removed, [".actual/rules/archived.md"]);
        assert!(!archived_rule.exists());
        assert_eq!(record.rules[ID].origin, Origin::ActualAi);

        // Unchanged: nothing. Listed twice: once.
        let twice = vec![
            (
                ID.to_string(),
                CloudRule::Governs {
                    source: active.clone(),
                    merged: Vec::new(),
                },
            ),
            (
                ID.to_string(),
                CloudRule::Governs {
                    source: active.clone(),
                    merged: Vec::new(),
                },
            ),
        ];
        let plan = plan_from_cloud(root, &twice, &on_disk(root), &record, true, false);
        assert!(plan.changes.is_empty() && plan.set.is_empty());

        // Left out of a changed-since read, it only didn't change: it stays.
        let plan = plan_from_cloud(root, &[], &on_disk(root), &record, false, false);
        assert_eq!(plan, Plan::default());

        // Gone from the list: the file the refresh wrote goes too.
        let plan = plan_from_cloud(root, &[], &on_disk(root), &record, true, false);
        let (applied, set, drop) = apply(root, plan);
        record.apply_edits(&set, &drop);
        assert_eq!(applied.removed.len(), 1);
        assert!(record.rules.is_empty());
    }

    #[test]
    fn cloud_plan_leaves_the_rule_file_of_a_pending_decision_as_it_is() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let synced = "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: updated-1\n    status: updated\n---\n# Synced\n";
        let rule = write(root, ".actual/rules/synced.md", synced);
        let pending = || vec![("updated-1".to_string(), CloudRule::Pending)];
        // A file from the sync, which the record doesn't know: none is
        // written, removed or recorded.
        let mut record = Record::default();
        let plan = plan_from_cloud(root, &pending(), &on_disk(root), &record, true, false);
        assert_eq!(plan, Plan::default());
        // One the refresh followed while its decision was active: still
        // listed, so it isn't gone either.
        record.rules.insert(
            "updated-1".to_string(),
            Entry {
                fingerprint: "f".to_string(),
                origin: Origin::ActualAi,
                path: None,
            },
        );
        let plan = plan_from_cloud(root, &pending(), &on_disk(root), &record, true, false);
        assert_eq!(plan, Plan::default());
        let (applied, ..) = apply(root, plan);
        assert_eq!(applied.changed(), 0);
        assert_eq!(std::fs::read_to_string(&rule).unwrap(), synced);
        // With no rule file, none is written.
        std::fs::remove_file(&rule).unwrap();
        let plan = plan_from_cloud(root, &pending(), &on_disk(root), &record, true, false);
        assert!(plan.changes.is_empty(), "{:?}", plan.changes);
    }

    #[test]
    fn a_record_from_the_other_origin_is_met_again_rather_than_trusted() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let active = source("Use Postgres", "Add a second database.");
        let (name, text) = render_rule_file(&active, None);
        write(root, &format!("{RULES_DIR}/{name}"), &text);
        let mut record = Record::default();
        record.rules.insert(
            ID.to_string(),
            Entry {
                fingerprint: "stale".to_string(),
                origin: Origin::DocsAdr,
                path: None,
            },
        );
        let plan = plan_from_cloud(
            root,
            &[(
                ID.to_string(),
                CloudRule::Governs {
                    source: active.clone(),
                    merged: Vec::new(),
                },
            )],
            &on_disk(root),
            &record,
            true,
            false,
        );
        assert!(plan.changes.is_empty(), "{:?}", plan.changes);
        assert_eq!(plan.set[ID].origin, Origin::ActualAi);
        // A decision the caller just changed is rewritten whatever the record says.
        let disk = on_disk(root);
        let mut forced = Planner::new(root, &disk, &record);
        forced.decision(ID, Some(&active), Origin::DocsAdr, true);
        assert!(matches!(forced.plan.changes[0].1, Change::Rewrite { .. }));
    }

    #[test]
    fn a_failed_change_leaves_its_record_entry_for_the_next_refresh() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".actual")).unwrap();
        // A file where the rules folder should be.
        std::fs::write(root.join(RULES_DIR), "").unwrap();
        let plan = plan_from_cloud(
            root,
            &[(
                ID.to_string(),
                CloudRule::Governs {
                    source: source("T", "Do it."),
                    merged: Vec::new(),
                },
            )],
            &BTreeMap::new(),
            &Record::default(),
            true,
            false,
        );
        let (applied, set, drop) = apply(root, plan);
        assert_eq!(applied.problems.len(), 1, "{applied:?}");
        assert!(applied.written.is_empty() && set.is_empty() && drop.is_empty());
        assert_eq!(applied.changed(), 0);
    }

    #[test]
    fn a_record_round_trips_and_applies_edits() {
        let mut record = Record {
            format_version: RECORD_FORMAT,
            ..Record::default()
        };
        let entry = Entry {
            fingerprint: "f".to_string(),
            origin: Origin::ActualAi,
            path: None,
        };
        record.apply_edits(&BTreeMap::from([("a".to_string(), entry.clone())]), &[]);
        record.unnormalized = Some("u".to_string());
        record.connected_repo = Some(ConnectedRepo {
            org_id: "o".to_string(),
            remote: "r".to_string(),
            repo_id: "i".to_string(),
        });
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("\"origin\":\"actual-ai\""), "{json}");
        assert_eq!(serde_json::from_str::<Record>(&json).unwrap(), record);
        record.apply_edits(&BTreeMap::new(), &["a".to_string()]);
        assert!(record.rules.is_empty());
    }

    #[test]
    fn each_pathway_leaves_the_rule_files_the_other_wrote() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let (name, text) =
            render_rule_file(&source("Use Postgres", "Add a second database."), None);
        let rule = write(root, &format!("{RULES_DIR}/{name}"), &text);
        let entry = |origin| Entry {
            fingerprint: "f".to_string(),
            origin,
            path: None,
        };
        // Written while signed in; signed out, with no file under docs/adr/.
        let mut record = Record::default();
        record.rules.insert(ID.to_string(), entry(Origin::ActualAi));
        let plan = plan_from_docs(
            root,
            &scan_docs(root, TODAY),
            &on_disk(root),
            &record,
            false,
        );
        assert!(
            plan.changes.is_empty() && plan.drop.is_empty(),
            "{:?}",
            plan.changes
        );
        // Written from docs/adr/; signed in, with Actual AI listing nothing.
        record.rules.insert(ID.to_string(), entry(Origin::DocsAdr));
        let plan = plan_from_cloud(root, &[], &on_disk(root), &record, true, false);
        assert!(
            plan.changes.is_empty() && plan.drop.is_empty(),
            "{:?}",
            plan.changes
        );
        assert!(rule.exists());
    }

    #[test]
    fn remove_counts_a_file_already_gone_and_reports_one_it_cannot_remove() {
        let tmp = tempdir().unwrap();
        assert!(remove(&tmp.path().join("gone.md")).is_ok());
        // A directory is no file to remove.
        assert!(remove(tmp.path()).is_err());
    }
}
