//! Every file under `docs/adr/` and `.actual/rules/` sorted into a state, for
//! `actual adr discover` and `actual adr normalize`.
//!
//! # Design
//!
//! Three kinds of decision docs share `docs/adr/`:
//!
//! * Actual AI's repository sync writes a doc and a rule file for each
//!   decision. Both carry a header with the decision's `adr_id`, and the rule
//!   file has no source record ([`crate::adr::provenance`]).
//! * This CLI writes the same pair (`adr new`, `adr normalize`), and its rule
//!   file records the doc it came from and a digest of what it governs. A
//!   doc whose digest no longer matches has been edited since, and its rule
//!   file is stale.
//! * Anything else — a hand-written ADR, one an agent wrote, an index — has
//!   no `adr_id` header at all and governs nothing until it is normalized.
//!
//! `actual adr-bot` also writes ADRs in an older layout, with a
//! `.claude/rules/` file beside each. Those are reported as [`State::Legacy`]
//! and left alone: adr-bot writes them again on its next run, and their ids
//! are decisions in Actual AI already.
//!
//! Classification reads files only. Comparing a synced doc with Actual AI and
//! asking git about uncommitted edits happen in the command, on top of this.
//!
//! [`elsewhere`] looks past `docs/adr/`, in other ADR tools' folders and the
//! rest of `docs/`, for files that read as ADRs, so `actual adr discover` can
//! say where they are. Only `discover` calls it: nothing else reads those
//! files until they are moved into `docs/adr/`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::adr::context_file::{self, h1_title, ContextFile};
use crate::adr::files::{self, DecisionFile, DECISION_DIR, RULES_DIR};
use crate::adr::normalize::{preamble_label, title_without_number};
use crate::adr::overlap::{find_overlaps, ExistingDecision};
use crate::adr::provenance::digest;
use crate::adr::refresh::in_drafts;
use crate::adr::save_check::check_document;

/// Where adr-bot writes the rule file beside each of its ADRs.
pub const LEGACY_RULES_DIR: &str = ".claude/rules";

/// A comment that keeps a file out of discovery.
pub const IGNORE_MARKER: &str = "<!-- actual:ignore -->";

/// File names that are an ADR directory's furniture rather than decisions,
/// compared without case.
const IGNORED_NAMES: &[&str] = &[
    "readme.md",
    "index.md",
    "toc.md",
    "summary.md",
    "template.md",
    "adr-template.md",
    "_template.md",
];

/// A UUID at the start of a file stem, as the sync and adr-bot name files.
static UUID_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})")
        .expect("valid regex")
});

/// The id in an adr-bot rule file's `<rule_activation id="…">` or
/// `adr-id="…"`.
static ACTIVATION_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<rule_activation[^>]*?\b(?:adr-id|id)="([^"]+)""#).expect("valid regex")
});

/// What a file under `docs/adr/` or `.actual/rules/` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// Written by Actual AI's sync: nothing to do here.
    Synced,
    /// Written by the sync and changed since: the next sync overwrites the
    /// change. Set by the command, which compares with Actual AI.
    SyncedEdited,
    /// Written by this CLI, and its rule file matches the doc.
    Managed,
    /// Written by this CLI, and the doc has changed since its rule file was:
    /// re-index.
    Stale,
    /// The doc has a decision header but no rule file: re-index.
    MissingRule,
    /// The doc has a decision header (or had one) but no longer reads as a
    /// decision: re-normalize.
    Broken,
    /// A decision doc in another format: normalize.
    Unmanaged,
    /// Like `Unmanaged`, but it looks like a decision this repository has
    /// already: review before normalizing.
    PossibleDuplicate,
    /// Written by `actual adr-bot` in its older layout: reported only.
    Legacy,
    /// A rule file under `.actual/rules/` that names no decision, or whose
    /// decision has no doc under `docs/adr/`.
    OrphanRule,
    /// An index, a template, or a file marked to be ignored.
    Ignored,
    /// A file that couldn't be read.
    Unreadable,
    /// A file that reads as an ADR, outside `docs/adr/`: move it there.
    Elsewhere,
}

impl State {
    /// What `actual adr normalize` does for a file in this state.
    pub fn action(self) -> Action {
        match self {
            State::Stale | State::MissingRule => Action::Reindex,
            State::Broken => Action::Renormalize,
            State::Unmanaged => Action::Normalize,
            State::PossibleDuplicate => Action::Review,
            State::SyncedEdited => Action::Push,
            State::Elsewhere => Action::Move,
            State::Synced
            | State::Managed
            | State::Legacy
            | State::OrphanRule
            | State::Ignored
            | State::Unreadable => Action::None,
        }
    }

    /// The state as `--json` spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            State::Synced => "synced",
            State::SyncedEdited => "synced-edited",
            State::Managed => "managed",
            State::Stale => "stale",
            State::MissingRule => "missing-rule",
            State::Broken => "broken",
            State::Unmanaged => "unmanaged",
            State::PossibleDuplicate => "possible-duplicate",
            State::Legacy => "legacy",
            State::OrphanRule => "orphan-rule",
            State::Ignored => "ignored",
            State::Unreadable => "unreadable",
            State::Elsewhere => "elsewhere",
        }
    }
}

/// What a file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    None,
    /// Write the rule file again from the doc.
    Reindex,
    /// Convert the doc again, keeping its id.
    Renormalize,
    /// Convert the doc to a Context File and write its rule file.
    Normalize,
    /// Decide whether it duplicates a decision before normalizing it.
    Review,
    /// Save the edit to Actual AI (`actual adr update`) or revert it.
    Push,
    /// Move the file into `docs/adr/`, then normalize it.
    Move,
}

impl Action {
    /// Whether `normalize --all` acts on a file that needs this.
    pub fn normalizes(self) -> bool {
        matches!(
            self,
            Action::Reindex | Action::Renormalize | Action::Normalize | Action::Review
        )
    }
}

/// One file and its state.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    /// The decision doc, or the rule file for an orphan rule.
    pub path: PathBuf,
    pub state: State,
    pub action: Action,
    /// The decision id the header names, or the one it is paired by.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adr_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The paired rule file under `.actual/rules/`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_file: Option<PathBuf>,
    /// Why the file is in its state, for a person.
    pub reason: String,
    /// The file this one looks like, for a possible duplicate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<String>,
    /// adr-bot's files beside a legacy ADR, left as they are.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub legacy_files: Vec<PathBuf>,
    /// The decision the doc reads as, when it reads as one.
    #[serde(skip)]
    pub doc: Option<ContextFile>,
    /// The rule file's `candidate_group_id`, for a synced decision Actual AI
    /// grouped.
    #[serde(skip)]
    pub group_id: Option<String>,
}

impl Entry {
    pub(crate) fn new(path: PathBuf, state: State, reason: impl Into<String>) -> Self {
        Entry {
            path,
            state,
            action: state.action(),
            adr_id: None,
            title: None,
            rule_file: None,
            reason: reason.into(),
            duplicate_of: None,
            legacy_files: Vec::new(),
            doc: None,
            group_id: None,
        }
    }

    /// Move the entry to `state`, with its action and a new reason.
    pub fn set_state(&mut self, state: State, reason: impl Into<String>) {
        self.state = state;
        self.action = state.action();
        self.reason = reason.into();
    }
}

/// `path` relative to `root` with `/` separators, as a source record and the
/// output name it.
pub fn relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

/// Sort every decision doc under `<root>/docs/adr/` and every rule file
/// under `<root>/.actual/rules/` into a state. Docs come first, by path,
/// then orphan rule files. A doc under `docs/adr/drafts/` is work in
/// progress `actual adr refresh` leaves out, so it is left out here too.
pub fn discover(root: &Path) -> Vec<Entry> {
    let rules = files::rule_files(root);
    let mut paired: HashSet<String> = HashSet::new();
    let mut entries: Vec<Entry> = files::decision_docs(root)
        .into_iter()
        .filter(|read| {
            let path = match read {
                Ok(file) => &file.path,
                Err((path, _)) => path,
            };
            !in_drafts(Path::new(&relative(root, path)))
        })
        .map(|read| match read {
            Ok(file) => classify(root, &file, &rules, &mut paired),
            Err((path, reason)) => Entry::new(path, State::Unreadable, reason),
        })
        .collect();
    mark_duplicates(root, &mut entries);
    for rule in &rules {
        let Some(id) = rule.adr_id() else {
            // Only a file the checks load as a rule document governs; a
            // README or notes file beside the rules is none of discover's.
            let governs = std::fs::read_to_string(&rule.path).is_ok_and(|text| {
                crate::rules::parse::parse_rule_document(&rule.path, &text).is_ok()
            });
            if governs {
                entries.push(Entry::new(
                    rule.path.clone(),
                    State::OrphanRule,
                    "This rule file names no decision, so no `actual adr refresh` updates or \
                     removes it, yet plan-check and impl-check enforce its rules.",
                ));
            }
            continue;
        };
        if paired.contains(id) {
            continue;
        }
        let mut entry = Entry::new(
            rule.path.clone(),
            State::OrphanRule,
            format!("No decision doc under {DECISION_DIR}/ names this rule file's decision."),
        );
        entry.adr_id = Some(id.to_string());
        entries.push(entry);
    }
    entries
}

/// Whether a doc is furniture or marked to be ignored.
fn ignored(file: &DecisionFile) -> bool {
    let name = file
        .path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    IGNORED_NAMES.contains(&name.as_str())
        || name
            .strip_prefix("0000")
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
        || file.body.contains(IGNORE_MARKER)
}

/// The UUID a file stem starts with, lowercased.
fn uuid_prefix(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy();
    UUID_PREFIX
        .captures(&stem)
        .map(|found| found[1].to_ascii_lowercase())
}

fn classify(
    root: &Path,
    file: &DecisionFile,
    rules: &[DecisionFile],
    paired: &mut HashSet<String>,
) -> Entry {
    if ignored(file) {
        return Entry::new(
            file.path.clone(),
            State::Ignored,
            format!("An index, a template, or marked {IGNORE_MARKER}."),
        );
    }
    let rule_for = |id: &str| rules.iter().find(|rule| rule.adr_id() == Some(id));
    if let Some(id) = file.adr_id() {
        paired.insert(id.to_string());
        return classify_headed(root, file, id, rule_for(id));
    }
    if let Some(entry) = legacy(root, file) {
        if let Some(id) = &entry.adr_id {
            paired.insert(id.clone());
        }
        return entry;
    }
    let parsed = context_file::parse(&file.body)
        .ok()
        .map(|parsed| parsed.doc);
    let title = parsed
        .as_ref()
        .map(|doc| doc.title.as_str())
        .or_else(|| h1_title(&file.body))
        .map(title_without_number);
    // A doc that lost its header, paired with its rule file by the id in its
    // name, or by the source record of a rule file this CLI wrote from it.
    let rel = relative(root, &file.path);
    let by_name = uuid_prefix(&file.path).and_then(|id| Some((id.clone(), rule_for(&id)?)));
    let by_source = || {
        rules.iter().find_map(|rule| {
            let source = rule.source.as_ref()?;
            (source.is_local() && source.path == rel)
                .then(|| Some((rule.adr_id()?.to_string(), rule)))
                .flatten()
        })
    };
    if let Some((id, rule)) = by_name.or_else(by_source) {
        paired.insert(id.clone());
        let mut entry = Entry::new(
            file.path.clone(),
            State::Broken,
            "Its decision header is gone; its rule file still names the decision.",
        );
        entry.adr_id = Some(id);
        entry.rule_file = Some(rule.path.clone());
        entry.title = title;
        return entry;
    }
    let mut entry = Entry::new(
        file.path.clone(),
        State::Unmanaged,
        "No decision header: written outside Actual, so nothing enforces it yet.",
    );
    entry.title = title;
    entry.doc = parsed;
    entry
}

fn classify_headed(
    root: &Path,
    file: &DecisionFile,
    id: &str,
    rule: Option<&DecisionFile>,
) -> Entry {
    let meta = file.meta.clone().unwrap_or_default();
    let parsed = context_file::parse(&file.body).map(|parsed| parsed.doc);
    let mut entry = Entry::new(file.path.clone(), State::Synced, "");
    entry.adr_id = Some(id.to_string());
    entry.title = parsed.as_ref().ok().map(|doc| doc.title.clone());
    entry.rule_file = rule.map(|rule| rule.path.clone());
    entry.group_id = rule.and_then(|rule| rule.meta.as_ref()?.candidate_group_id.clone());

    // Actual AI's sync writes a doc only with its rule file, drafts included
    // (it writes neither), so a doc without one is never the sync's.
    // A decision that isn't accepted has no rule file: the checks skip one,
    // `actual adr refresh` removes it, and `publish` writes it on accepting.
    // A retired decision isn't waiting to be accepted, so it isn't offered
    // to `publish`, which refuses it.
    let not_accepted = match meta.retired_status() {
        Some(status) => {
            format!("It's {status}, so it has no rule file and no check reads it.")
        }
        None => format!(
            "It isn't accepted, so it has no rule file and no check reads it; \
             `actual adr publish {id}` accepts it."
        ),
    };
    let Some(rule) = rule else {
        if meta.is_active() {
            entry.set_state(
                State::MissingRule,
                format!(
                    "No rule file under {RULES_DIR}/ names this decision, so no check reads it."
                ),
            );
        } else {
            entry.set_state(State::Managed, not_accepted);
        }
        entry.doc = parsed.ok();
        return entry;
    };
    let Some(source) = rule.source.as_ref().filter(|source| source.is_local()) else {
        entry.set_state(State::Synced, "Written by Actual AI's sync.");
        entry.doc = parsed.ok();
        return entry;
    };

    let doc = match parsed {
        Ok(doc) => doc,
        Err(reason) => {
            entry.set_state(State::Broken, reason);
            return entry;
        }
    };
    let status = meta
        .status
        .clone()
        .unwrap_or_else(|| "accepted".to_string());
    let as_draft = !status.trim().eq_ignore_ascii_case("accepted");
    if let Err(reasons) = check_document(&doc, as_draft, "1970-01-01") {
        entry.set_state(State::Broken, reasons.join(" "));
        return entry;
    }
    // A rule file an older CLI wrote for it is left to `actual adr refresh`,
    // which removes it; re-indexing would only write it again.
    if !meta.is_active() {
        entry.set_state(State::Managed, not_accepted);
        entry.doc = Some(doc);
        return entry;
    }
    let root_dir = meta.root.clone().unwrap_or_else(|| ".".to_string());
    let current = digest(&doc, &status, &root_dir, &meta.paths);
    let path = relative(root, &file.path);
    if current != source.digest {
        entry.set_state(
            State::Stale,
            "The doc's title, status, scope or policies changed since its rule file was written.",
        );
    } else if path != source.path {
        entry.set_state(
            State::Stale,
            format!(
                "The doc moved since its rule file was written (from {}).",
                source.path
            ),
        );
    } else {
        entry.set_state(State::Managed, "Written by this CLI and up to date.");
    }
    entry.doc = Some(doc);
    entry
}

/// Whether `file`, a doc with no ADR header, is one `actual adr-bot` wrote,
/// which discovery reports as [`State::Legacy`].
pub fn is_legacy(root: &Path, file: &DecisionFile) -> bool {
    legacy(root, file).is_some()
}

/// adr-bot's layout: a doc with no header, and a `.claude/rules/` file
/// beside it that opens `<rule_activation`, named after the doc or after the
/// UUID its name starts with.
fn legacy(root: &Path, file: &DecisionFile) -> Option<Entry> {
    let stem = file.path.file_stem()?.to_string_lossy().to_string();
    let dir = root.join(LEGACY_RULES_DIR);
    let mut names = vec![stem];
    names.extend(uuid_prefix(&file.path));
    let (rule_path, text) = names.iter().find_map(|name| {
        let path = dir.join(format!("{name}.md"));
        let text = std::fs::read_to_string(&path).ok()?;
        text.contains("<rule_activation").then_some((path, text))
    })?;
    let id = ACTIVATION_ID
        .captures(&text)
        .map(|found| found[1].to_string())
        .or_else(|| uuid_prefix(&file.path));
    let mut entry = Entry::new(
        file.path.clone(),
        State::Legacy,
        "Written by `actual adr-bot`, which writes it again on its next run. Actual AI's \
         sync replaces it; `actual adr normalize --legacy` converts it in place.",
    );
    entry.adr_id = id;
    entry.title = h1_title(&file.body).map(title_without_number);
    entry.legacy_files = vec![rule_path];
    Some(entry)
}

impl Entry {
    /// The doc as the duplicate comparison reads it, named by its path from
    /// `root`: its parsed title and policies, or for a doc written as prose,
    /// its title alone. `None` for a doc with no title. `discover` and
    /// `actual adr check` both compare through this, so they find the same
    /// duplicates.
    pub fn comparable(&self, root: &Path) -> Option<ExistingDecision> {
        let (title, policies) = match &self.doc {
            Some(doc) => (
                doc.title.clone(),
                doc.policies.iter().map(|p| p.statement.clone()).collect(),
            ),
            None => (self.title.clone()?, Vec::new()),
        };
        Some(ExistingDecision {
            id: relative(root, &self.path),
            title,
            policies,
        })
    }
}

/// Mark each unmanaged doc that overlaps a decision doc already governing
/// (synced, managed or stale) as a possible duplicate.
fn mark_duplicates(root: &Path, entries: &mut [Entry]) {
    let existing: Vec<ExistingDecision> = entries
        .iter()
        .filter(|entry| matches!(entry.state, State::Synced | State::Managed | State::Stale))
        .filter(|entry| entry.doc.is_some())
        .filter_map(|entry| entry.comparable(root))
        .collect();
    if existing.is_empty() {
        return;
    }
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.state == State::Unmanaged)
    {
        let Some(this) = entry.comparable(root) else {
            continue;
        };
        if let Some(found) = find_overlaps(&this.title, &this.policies, &existing)
            .into_iter()
            .next()
        {
            entry.set_state(
                State::PossibleDuplicate,
                format!("It looks like {} (\"{}\").", found.adr_id, found.title),
            );
            entry.duplicate_of = Some(found.adr_id);
        }
    }
}

/// Other ADR tools' usual folders outside `docs/adr/`, relative to the
/// repository root. The rest of `docs/` is searched as well.
const OTHER_ADR_DIRS: &[&str] = &[
    "doc/adr",
    "doc/decisions",
    "docs/adrs",
    "docs/decisions",
    "docs/decision-records",
    "docs/architecture/decisions",
    "architecture/decisions",
    "adr",
    "adrs",
    "decisions",
    "decision-records",
];

/// Where the plugin's adr-bootstrap skill moves ADRs it has converted, so
/// that nothing reads them again. [`elsewhere`] leaves it out.
const ARCHIVE_DIR: &str = "docs/adr-archive";

/// How deep under `docs/` [`elsewhere`] looks.
const DOCS_DEPTH: usize = 5;

/// A file name numbered as ADR tools number them, such as
/// `0001-use-postgres.md` or `adr-012-cache.md`.
static NUMBERED_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:adr[-_]?)?\d{3,}[-_]\S").expect("valid regex"));

/// A name that starts with a date, as blog posts and meeting notes are
/// named: not an ADR number.
static DATED_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}").expect("valid regex"));

/// Every file outside `docs/adr/` that reads as an ADR, by path: in
/// [`OTHER_ADR_DIRS`] and under `docs/`, skipping `docs/adr-archive/`, hidden
/// folders and `node_modules`. Each is [`State::Elsewhere`], with a hint to move it into
/// `docs/adr/`. Nothing is moved or written.
pub fn elsewhere(root: &Path) -> Vec<Entry> {
    elsewhere_within(root, usize::MAX)
}

/// [`elsewhere`], reading at most `limit` Markdown files: other ADR tools'
/// folders first, then the rest of `docs/`. `refresh` runs in the plugin's
/// hooks, which a huge `docs/` would otherwise outlast.
pub fn elsewhere_within(root: &Path, limit: usize) -> Vec<Entry> {
    let Ok(real_root) = root.canonicalize() else {
        return Vec::new();
    };
    let skip: Vec<PathBuf> = [DECISION_DIR, ARCHIVE_DIR]
        .iter()
        .filter_map(|dir| root.join(dir).canonicalize().ok())
        .collect();
    let mut paths = std::collections::BTreeSet::new();
    for dir in OTHER_ADR_DIRS {
        let dir = root.join(dir);
        walk(&dir, files::MAX_DEPTH, &real_root, &skip, limit, &mut paths);
    }
    let docs = root.join("docs");
    walk(&docs, DOCS_DEPTH, &real_root, &skip, limit, &mut paths);
    let found: Vec<DecisionFile> = paths
        .into_iter()
        .filter_map(|path| {
            let text = files::read_text(&path).ok()?;
            let file = files::decision_file_from_text(&path, &text);
            let in_adr_folder = OTHER_ADR_DIRS
                .iter()
                .any(|dir| path.starts_with(root.join(dir)));
            (!ignored(&file) && reads_as_adr(&path, &text, in_adr_folder)).then_some(file)
        })
        .collect();
    let mut names: HashMap<&std::ffi::OsStr, usize> = HashMap::new();
    for file in &found {
        if let Some(name) = file.path.file_name() {
            *names.entry(name).or_default() += 1;
        }
    }
    found
        .iter()
        .map(|file| {
            let shared = file.path.file_name().is_some_and(|name| names[name] > 1);
            elsewhere_entry(root, file, shared)
        })
        .collect()
}

/// Push every `.md` file under `dir`, `depth` levels down, except under
/// `skip` (`docs/adr/`, which [`discover`] reads, and the archive), hidden
/// folders and `node_modules`. Folders are compared by their real path, so
/// `dir` is skipped when it leads outside `root`, as a symlink can, or into
/// `skip`, as a symlink or `docs/ADR/` on a case-insensitive file system can.
/// Symlinks below `dir` are not followed.
fn walk(
    dir: &Path,
    depth: usize,
    root: &Path,
    skip: &[PathBuf],
    limit: usize,
    out: &mut std::collections::BTreeSet<PathBuf>,
) {
    let Ok(real) = dir.canonicalize() else {
        return;
    };
    if !real.starts_with(root) || skip.iter().any(|skip| real.starts_with(skip)) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= limit {
            return;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind.is_dir() {
            if depth > 1 && !name.starts_with('.') && name != "node_modules" {
                walk(&path, depth - 1, root, skip, limit, out);
            }
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "md") {
            out.insert(path);
        }
    }
}

/// Whether a Markdown file outside `docs/adr/` reads as an ADR: with Status,
/// Context and Decision headings, with MADR's front matter, or, in another ADR
/// tool's folder (`in_adr_folder`), numbered as ADR tools name them. Elsewhere
/// under `docs/` a number alone doesn't count: tutorials and release notes are
/// numbered too.
fn reads_as_adr(path: &Path, text: &str, in_adr_folder: bool) -> bool {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let numbered = NUMBERED_NAME.is_match(&name) && !DATED_NAME.is_match(&name);
    (in_adr_folder && numbered) || has_adr_headings(text) || has_madr_front_matter(text)
}

/// Whether `text` has a Status, a Context and a Decision heading, matched
/// by their first word, as Nygard's template and MADR's ("Context and
/// Problem Statement", "Decision Outcome") spell them. A `Status:` line before
/// the first `##` heading, as MADR 2 writes it (`* Status: accepted`), stands
/// in for the Status heading: the line `normalize` reads the status from.
/// Front matter and lines inside code fences don't count.
fn has_adr_headings(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = files::split_header(text).map_or(text, |(_, body)| body);
    let mut preamble = true;
    let mut fenced = false;
    let mut found = [false; 3];
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        preamble &= !line.starts_with("##");
        found[0] |= preamble && preamble_label(line, "Status:").is_some();
        let Some(heading) = line.strip_prefix('#') else {
            continue;
        };
        let heading = heading.trim_start_matches('#').trim().to_ascii_lowercase();
        let first = heading
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or_default();
        for (i, word) in ["status", "context", "decision"].iter().enumerate() {
            found[i] |= first == *word;
        }
    }
    found.iter().all(|&found| found)
}

/// Whether `text` opens with MADR's YAML front matter: a `status` key and a
/// `date`, `deciders` or `decision-makers` key.
fn has_madr_front_matter(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some((header, _)) = files::split_header(text) else {
        return false;
    };
    let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Mapping>(&files::header_yaml(header)) else {
        return false;
    };
    let has = |key: &str| yaml.contains_key(key);
    has("status") && (has("date") || has("deciders") || has("decision-makers"))
}

/// `shared`: another file outside `docs/adr/` has the same name, so both
/// can't move there under it.
fn elsewhere_entry(root: &Path, file: &DecisionFile, shared: bool) -> Entry {
    let rel = relative(root, &file.path);
    let name = file
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let target = format!("{DECISION_DIR}/{name}");
    // A name a terminal or Markdown would act on gets no command to copy.
    if rel.chars().any(|c| c.is_control() || c == '`') {
        let reason = format!(
            "Outside {DECISION_DIR}/, so no check reads it. Its name holds a control character \
             or a backtick: give it a plain name, move it into {DECISION_DIR}/, then run \
             `actual adr normalize` on it there."
        );
        let mut entry = Entry::new(file.path.clone(), State::Elsewhere, reason);
        entry.title = h1_title(&file.body).map(title_without_number);
        return entry;
    }
    // `git mv` doesn't create the folder it moves into.
    let mkdir = if root.join(DECISION_DIR).is_dir() {
        String::new()
    } else {
        format!("mkdir -p {DECISION_DIR} && ")
    };
    let clash = if root.join(DECISION_DIR).join(&name).exists() {
        Some(format!("{target} exists already"))
    } else if shared {
        Some(format!(
            "Another file outside {DECISION_DIR}/ is named {name} too"
        ))
    } else {
        None
    };
    let reason = if let Some(clash) = clash {
        format!(
            "Outside {DECISION_DIR}/, so no check reads it. {clash}, so move it \
             there under another name, for example with `{mkdir}git mv {} {DECISION_DIR}/<new name>`, \
             then run `actual adr normalize {DECISION_DIR}/<new name>`.",
            quoted(&rel)
        )
    } else {
        format!(
            "Outside {DECISION_DIR}/, so no check reads it. Move it there, for example with \
             `{mkdir}git mv {} {target}`, then run `actual adr normalize {target}`.",
            quoted(&rel),
            target = quoted(&target)
        )
    };
    let mut entry = Entry::new(file.path.clone(), State::Elsewhere, reason);
    entry.title = h1_title(&file.body).map(title_without_number);
    entry
}

/// A path as a shell reads it: in single quotes when it holds anything but
/// plain characters.
fn quoted(path: &str) -> String {
    if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "@/._=:+-".contains(c))
    {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}

/// How many entries are in each state, in the order [`State`] lists them.
pub fn counts(entries: &[Entry]) -> Vec<(State, usize)> {
    let mut counts: HashMap<State, usize> = HashMap::new();
    for entry in entries {
        *counts.entry(entry.state).or_default() += 1;
    }
    let mut counts: Vec<(State, usize)> = counts.into_iter().collect();
    counts.sort();
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adr::context_file::Policy;
    use crate::adr::header::{render_header, AdrHeader, REPOSITORY_ROOT};
    use crate::adr::pair::Decision;
    use crate::rules::types::RuleLevel;
    use tempfile::tempdir;

    const ID: &str = "0b6f2a1e-1111-4222-8333-444455556666";
    const OTHER: &str = "c357aaaa-bbbb-4ccc-8ddd-eeeeffff0000";

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn doc(title: &str, statement: &str) -> ContextFile {
        ContextFile {
            title: title.to_string(),
            status: "accepted".to_string(),
            date: "2026-11-19".to_string(),
            context: vec!["Why.".to_string()],
            policies: vec![Policy {
                level: RuleLevel::Must,
                statement: statement.to_string(),
            }],
            ..ContextFile::default()
        }
    }

    /// A pair as `adr new` writes it, with the doc at `docs/adr/<name>`.
    fn local_pair(root: &Path, name: &str, id: &str, doc: &ContextFile) -> (PathBuf, PathBuf) {
        let decision = Decision {
            doc,
            adr_id: id,
            status: "accepted",
            root: REPOSITORY_ROOT,
            scope: &[],
        };
        let doc_path = root.join(DECISION_DIR).join(name);
        let rule_path = root.join(RULES_DIR).join(format!("rule-{name}"));
        write(&doc_path, &decision.doc_text(name, &[]));
        write(
            &rule_path,
            &decision.rule_text(&format!("rule-{name}"), &format!("docs/adr/{name}")),
        );
        (doc_path, rule_path)
    }

    fn header(id: &str, status: &str, group: bool) -> String {
        let mut header = render_header(&AdrHeader {
            name: "x".to_string(),
            description: "x".to_string(),
            adr_id: id.to_string(),
            status: status.to_string(),
            scope_root: ".".to_string(),
            scope_paths: Vec::new(),
            source: None,
        });
        if group {
            header = header.replace(
                "  scope:\n",
                "    candidate_group_id: 34467253-1dfe-5f7a-9f93-241807d9852a\n  scope:\n",
            );
        }
        header
    }

    /// A pair as the sync writes it.
    fn synced_pair(root: &Path, id: &str, doc: &ContextFile, status: &str) -> PathBuf {
        let doc_path = root.join(DECISION_DIR).join(format!("{id}-synced.md"));
        write(
            &doc_path,
            &format!(
                "{}\n{}",
                header(id, status, false),
                context_file::render(doc)
            ),
        );
        write(
            &root.join(RULES_DIR).join("synced.md"),
            &format!("{}\n# Rule\n\n### Verify\n", header(id, status, true)),
        );
        doc_path
    }

    fn find<'a>(entries: &'a [Entry], name: &str) -> &'a Entry {
        entries
            .iter()
            .find(|entry| entry.path.ends_with(name))
            .unwrap_or_else(|| panic!("no entry for {name}: {entries:#?}"))
    }

    const NYGARD_ADR: &str = "# 1. Use Postgres\n\n## Status\n\nAccepted\n\n## Context\n\nOne store.\n\n## Decision\n\nServices MUST store relational data in Postgres.\n";

    fn names(entries: &[Entry], root: &Path) -> Vec<String> {
        entries.iter().map(|e| relative(root, &e.path)).collect()
    }

    #[test]
    fn elsewhere_lists_adrs_kept_only_in_docs_decision_records() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let records = root.join("docs/decision-records");
        write(&records.join("0001-use-postgres.md"), NYGARD_ADR);
        // MADR: named by topic, with its front matter and headings.
        write(
            &records.join("use-kafka.md"),
            "---\nstatus: accepted\ndate: 2026-01-02\n---\n# Use Kafka\n\n## Context and Problem Statement\n\nEvents.\n\n## Decision Outcome\n\nKafka.\n",
        );
        write(&records.join("README.md"), "# Decision records\n");
        write(&records.join("template.md"), NYGARD_ADR);

        let found = elsewhere(root);
        assert_eq!(
            names(&found, root),
            [
                "docs/decision-records/0001-use-postgres.md",
                "docs/decision-records/use-kafka.md"
            ]
        );
        let postgres = &found[0];
        assert_eq!(postgres.state, State::Elsewhere);
        assert_eq!(postgres.action, Action::Move);
        assert_eq!(postgres.title.as_deref(), Some("Use Postgres"));
        assert!(
            postgres.reason.contains(
                "`mkdir -p docs/adr && git mv docs/decision-records/0001-use-postgres.md docs/adr/0001-use-postgres.md`"
            ),
            "{}",
            postgres.reason
        );
        // A bare `actual adr normalize` exits 2: the hint names the moved file.
        assert!(
            postgres
                .reason
                .contains("then run `actual adr normalize docs/adr/0001-use-postgres.md`"),
            "{}",
            postgres.reason
        );
        assert!(!postgres.action.normalizes());
        // Nothing reads them in place: discover and normalize see docs/adr/ only.
        assert!(discover(root).is_empty());
        assert!(records.join("0001-use-postgres.md").exists());
        assert!(!root.join(DECISION_DIR).exists());
    }

    #[test]
    fn elsewhere_leaves_out_markdown_in_docs_that_isnt_an_adr() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let docs = root.join("docs");
        write(&docs.join("guide.md"), "# Guide\n\n## Install\n\nRun it.\n");
        write(
            &docs.join("api/reference.md"),
            "# API\n\n## Status codes\n\n200.\n\n## Context object\n\nFields.\n",
        );
        write(&docs.join("blog/2024-01-15-launch.md"), "# Launch\n");
        // Numbered, but outside any ADR tool's folder and with no ADR headings.
        write(
            &docs.join("tutorial/001-getting-started.md"),
            "# Getting started\n\nInstall it.\n",
        );
        write(&docs.join("changelog/100-release.md"), "# v100\n");
        write(
            &docs.join("contributing.md"),
            "# Writing an ADR\n\n```md\n## Status\n## Context\n## Decision\n```\n",
        );
        write(
            &docs.join("site.md"),
            "---\ntitle: Home\nstatus: published\n---\n# Home\n",
        );
        write(&docs.join("node_modules/pkg/0001-x.md"), NYGARD_ADR);
        write(&docs.join(".cache/0001-x.md"), NYGARD_ADR);
        // adr-bootstrap moves converted originals here so nothing reads them.
        write(&docs.join("adr-archive/0001-use-postgres.md"), NYGARD_ADR);
        write(
            &docs.join("0002-ignored.md"),
            &format!("{NYGARD_ADR}\n{IGNORE_MARKER}\n"),
        );
        write(&docs.join("notes.txt"), NYGARD_ADR);
        // docs/adr/ reads only lowercase .md, so neither does this.
        write(&docs.join("decisions/0003-upper.MD"), NYGARD_ADR);
        assert!(
            elsewhere(root).is_empty(),
            "{:?}",
            names(&elsewhere(root), root)
        );
    }

    #[test]
    fn elsewhere_leaves_docs_adr_to_discover_and_looks_in_other_tools_folders() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join(DECISION_DIR).join("0001-use-postgres.md"),
            NYGARD_ADR,
        );
        write(&root.join("docs/adr/drafts/0002-x.md"), NYGARD_ADR);
        assert!(elsewhere(root).is_empty());

        write(&root.join("adr/0003-use-redis.md"), "# 3. Use Redis\n");
        write(&root.join("doc/adr/0001-use-postgres.md"), NYGARD_ADR);
        write(
            &root.join("docs/architecture/decisions/my decision.md"),
            NYGARD_ADR,
        );
        write(&root.join("src/0004-not-a-docs-folder.md"), NYGARD_ADR);
        let found = elsewhere(root);
        assert_eq!(
            names(&found, root),
            [
                "adr/0003-use-redis.md",
                "doc/adr/0001-use-postgres.md",
                "docs/architecture/decisions/my decision.md",
            ]
        );
        // A path a shell would split is quoted.
        assert!(
            found[2].reason.contains(
                "`git mv 'docs/architecture/decisions/my decision.md' 'docs/adr/my decision.md'`"
            ),
            "{}",
            found[2].reason
        );
        // docs/adr/ has that name already, so the hint asks for another.
        assert!(
            found[1]
                .reason
                .contains("docs/adr/0001-use-postgres.md exists already"),
            "{}",
            found[1].reason
        );
    }

    #[cfg(unix)]
    #[test]
    fn elsewhere_reads_no_folder_through_a_symlink_into_docs_adr_or_out_of_the_repository() {
        use std::os::unix::fs::symlink;
        // A folder left as a link to docs/adr/ after a move lists nothing twice.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(&root.join("docs/adr/0001-use-postgres.md"), NYGARD_ADR);
        std::fs::create_dir_all(root.join("doc")).unwrap();
        symlink("../docs/adr", root.join("doc/adr")).unwrap();
        symlink("docs/adr", root.join("adr")).unwrap();
        assert!(
            elsewhere(root).is_empty(),
            "{:?}",
            names(&elsewhere(root), root)
        );

        // docs/adr/ as a link to another tool's folder: that folder is docs/adr/.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(&root.join("doc/adr/0001-use-postgres.md"), NYGARD_ADR);
        std::fs::create_dir_all(root.join("docs")).unwrap();
        symlink("../doc/adr", root.join("docs/adr")).unwrap();
        assert!(
            elsewhere(root).is_empty(),
            "{:?}",
            names(&elsewhere(root), root)
        );

        // Links out of the repository are not read.
        let outside = tempdir().unwrap();
        write(&outside.path().join("0001-secret.md"), NYGARD_ADR);
        let dir = tempdir().unwrap();
        let root = dir.path();
        symlink(outside.path(), root.join("decisions")).unwrap();
        symlink(outside.path(), root.join("docs")).unwrap();
        assert!(
            elsewhere(root).is_empty(),
            "{:?}",
            names(&elsewhere(root), root)
        );
    }

    #[test]
    fn elsewhere_gives_no_command_for_a_name_a_terminal_would_act_on() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        for name in [
            "0001-a\u{1b}]0;x\u{7}.md",
            "0002-a\nb.md",
            "0003-a` touch x #.md",
        ] {
            write(&root.join("decisions").join(name), NYGARD_ADR);
        }
        let found = elsewhere(root);
        assert_eq!(found.len(), 3);
        for entry in &found {
            assert!(
                !entry.reason.contains("git mv") && !entry.reason.chars().any(char::is_control),
                "{:?}",
                entry.reason
            );
            assert!(
                entry.reason.contains("give it a plain name"),
                "{}",
                entry.reason
            );
        }
    }

    #[test]
    fn elsewhere_within_reads_other_tools_folders_before_the_rest_of_docs() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        for i in 0..5 {
            write(&root.join(format!("docs/guide/page-{i}.md")), "# Page\n");
        }
        write(
            &root.join("docs/decision-records/0001-use-postgres.md"),
            NYGARD_ADR,
        );
        write(&root.join("adr/0002-use-kafka.md"), NYGARD_ADR);
        // Past the limit: an ADR elsewhere under docs/ waits for discover.
        write(&root.join("docs/notes/redis.md"), NYGARD_ADR);
        let found = elsewhere_within(root, 2);
        assert_eq!(
            names(&found, root),
            [
                "adr/0002-use-kafka.md",
                "docs/decision-records/0001-use-postgres.md"
            ]
        );
        assert_eq!(elsewhere(root).len(), 3);
    }

    #[test]
    fn elsewhere_asks_for_another_name_when_two_files_outside_share_one() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(&root.join("doc/adr/0001-use-postgres.md"), NYGARD_ADR);
        write(
            &root.join("docs/decisions/0001-use-postgres.md"),
            NYGARD_ADR,
        );
        write(&root.join("docs/decisions/0002-use-kafka.md"), NYGARD_ADR);
        let found = elsewhere(root);
        assert_eq!(found.len(), 3);
        for shared in &found[..2] {
            assert!(
                shared.reason.contains(
                    "Another file outside docs/adr/ is named 0001-use-postgres.md too, so move it \
                     there under another name"
                ),
                "{}",
                shared.reason
            );
            assert!(
                !shared.reason.contains("docs/adr/0001-use-postgres.md"),
                "{}",
                shared.reason
            );
        }
        assert!(
            found[2]
                .reason
                .contains("`mkdir -p docs/adr && git mv docs/decisions/0002-use-kafka.md docs/adr/0002-use-kafka.md`"),
            "{}",
            found[2].reason
        );
    }

    #[test]
    fn a_file_reads_as_an_adr_by_its_number_its_headings_or_madr_front_matter() {
        let plain = "# Notes\n\nText.\n";
        // A number counts in another ADR tool's folder.
        assert!(reads_as_adr(Path::new("0001-use-postgres.md"), plain, true));
        assert!(reads_as_adr(Path::new("ADR-012-cache.md"), plain, true));
        assert!(!reads_as_adr(
            Path::new("2024-01-15-launch.md"),
            plain,
            true
        ));
        assert!(!reads_as_adr(Path::new("12-tips.md"), plain, true));
        assert!(!reads_as_adr(Path::new("notes.md"), plain, true));
        // Elsewhere under docs/ it doesn't, but headings still do.
        assert!(!reads_as_adr(
            Path::new("0001-use-postgres.md"),
            plain,
            false
        ));
        assert!(reads_as_adr(
            Path::new("0001-use-postgres.md"),
            NYGARD_ADR,
            false
        ));
        assert!(reads_as_adr(Path::new("notes.md"), NYGARD_ADR, false));
        assert!(!reads_as_adr(
            Path::new("notes.md"),
            "# X\n\n## Status\n\n## Context\n",
            true
        ));
        // MADR 2 writes its status as a list item, not a heading.
        let madr2 = "# Use Postgres\n\n* Status: accepted\n* Deciders: a\n\n## Context and Problem Statement\n\nOne store.\n\n## Decision Outcome\n\nPostgres.\n";
        assert!(reads_as_adr(Path::new("use-postgres.md"), madr2, false));
        // Each status line discover counts is one normalize reads.
        for line in [
            "* Status: accepted",
            "- Status: accepted",
            "Status: accepted",
        ] {
            let text = madr2.replace("* Status: accepted", line);
            assert!(
                reads_as_adr(Path::new("use-postgres.md"), &text, false),
                "{line}"
            );
            let read = crate::adr::normalize::read(&text);
            assert_eq!(read.found.status.as_deref(), Some("accepted"), "{line}");
        }
        // Only before the first `##` heading, outside front matter: an API
        // page, status page or changelog with Context and Decision headings
        // isn't an ADR for a Status line elsewhere.
        for text in [
            "# API\n\n## Context\n\n## Decision codes\n\nStatus: 200\n",
            "# Log\n\n## Context menu\n\n- Status: fixed crash\n\n## Decision log\n",
            "---\nstatus: published\n---\n# Page\n\n## Context\n\n## Decision\n",
        ] {
            assert!(!reads_as_adr(Path::new("page.md"), text, false), "{text}");
        }
        assert!(!reads_as_adr(
            Path::new("howto.md"),
            "# How\n\n```\n* Status: accepted\n```\n\n## Context\n\n## Decision\n",
            false
        ));
        assert!(reads_as_adr(
            Path::new("notes.md"),
            "---\r\nstatus: proposed\r\ndecision-makers: [a]\r\n---\r\n# X\r\n",
            false
        ));
        assert!(!reads_as_adr(
            Path::new("notes.md"),
            "# X\n---\nstatus: proposed\ndate: 2026-01-01\n---\n",
            true
        ));
        // Only top-level keys count, as normalize reads them.
        assert!(!reads_as_adr(
            Path::new("notes.md"),
            "---\npage:\n  status: draft\n  date: 2026-01-01\n---\n# X\n",
            false
        ));
    }

    #[test]
    fn an_empty_repository_has_nothing() {
        let dir = tempdir().unwrap();
        assert!(discover(dir.path()).is_empty());
    }

    #[test]
    fn a_pair_this_cli_wrote_is_managed_until_its_doc_changes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let (doc_path, rule_path) = local_pair(
            root,
            "a.md",
            ID,
            &doc("Use Postgres", "Store data in Postgres."),
        );
        let entries = discover(root);
        let entry = find(&entries, "a.md");
        assert_eq!(entry.state, State::Managed, "{entry:#?}");
        assert_eq!(entry.action, Action::None);
        assert_eq!(entry.rule_file.as_deref(), Some(rule_path.as_path()));
        assert_eq!(entry.title.as_deref(), Some("Use Postgres"));

        // Prose edits don't make it stale.
        let text = std::fs::read_to_string(&doc_path).unwrap();
        write(&doc_path, &text.replace("- Why.", "- A better why."));
        assert_eq!(find(&discover(root), "a.md").state, State::Managed);

        // A policy edit does.
        write(
            &doc_path,
            &text.replace("Store data in Postgres.", "Store data in MySQL."),
        );
        let entries = discover(root);
        let entry = find(&entries, "a.md");
        assert_eq!(entry.state, State::Stale);
        assert_eq!(entry.action, Action::Reindex);
        assert!(entry.action.normalizes());
    }

    #[test]
    fn a_moved_doc_is_stale() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let (doc_path, _) = local_pair(
            root,
            "a.md",
            ID,
            &doc("Use Postgres", "Store data in Postgres."),
        );
        std::fs::rename(&doc_path, root.join(DECISION_DIR).join("b.md")).unwrap();
        let entries = discover(root);
        let entry = find(&entries, "b.md");
        assert_eq!(entry.state, State::Stale);
        assert!(entry.reason.contains("moved"), "{}", entry.reason);
    }

    #[test]
    fn a_headed_doc_that_no_longer_parses_or_checks_is_broken() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let (doc_path, _) = local_pair(
            root,
            "a.md",
            ID,
            &doc("Use Postgres", "Store data in Postgres."),
        );
        let text = std::fs::read_to_string(&doc_path).unwrap();
        write(&doc_path, &text.replace("## Decision", "## Outcome"));
        assert_eq!(find(&discover(root), "a.md").state, State::Broken);
        assert_eq!(State::Broken.action(), Action::Renormalize);

        // Parses, but the save check refuses a Context File over its size cap.
        write(
            &doc_path,
            &text.replace("- Why.", &format!("- {}", "x".repeat(110_000))),
        );
        let entries = discover(root);
        assert_eq!(find(&entries, "a.md").state, State::Broken);
    }

    #[test]
    fn a_synced_pair_is_synced_and_carries_its_group() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        synced_pair(
            root,
            ID,
            &doc("Use Postgres", "Store data in Postgres."),
            "accepted",
        );
        let entries = discover(root);
        let entry = find(&entries, &format!("{ID}-synced.md"));
        assert_eq!(entry.state, State::Synced);
        assert_eq!(entry.action, Action::None);
        assert!(entry.group_id.is_some());
        assert!(entry.doc.is_some());
    }

    #[test]
    fn a_headed_doc_without_a_rule_file_misses_one_unless_it_is_not_accepted() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let body = context_file::render(&doc("Use Postgres", "Store data in Postgres."));
        write(
            &root.join(DECISION_DIR).join("active.md"),
            &format!("{}\n{body}", header(ID, "accepted", false)),
        );
        write(
            &root.join(DECISION_DIR).join("draft.md"),
            &format!("{}\n{body}", header(OTHER, "draft", false)),
        );
        let entries = discover(root);
        let active = find(&entries, "active.md");
        assert_eq!(active.state, State::MissingRule);
        assert_eq!(active.action, Action::Reindex);
        assert!(active.reason.ends_with("so no check reads it."));
        // A draft has no rule file, as `refresh` and `publish` keep it, so it
        // misses nothing.
        let draft = find(&entries, "draft.md");
        assert_eq!(draft.state, State::Managed);
        assert_eq!(draft.action, Action::None);
        assert!(draft
            .reason
            .starts_with("It isn't accepted, so it has no rule file"));
        assert!(draft.reason.contains("`actual adr publish "));
    }

    #[test]
    fn a_retired_doc_is_not_offered_to_publish() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let body = context_file::render(&doc("Use gRPC", "Services call each other with gRPC."));
        write(
            &root.join(DECISION_DIR).join("old.md"),
            &format!("{}\n{body}", header(ID, "superseded", false)),
        );
        let entries = discover(root);
        let old = find(&entries, "old.md");
        assert_eq!(old.state, State::Managed);
        assert_eq!(old.action, Action::None);
        assert_eq!(
            old.reason,
            "It's superseded, so it has no rule file and no check reads it."
        );
    }

    #[test]
    fn a_doc_under_drafts_is_left_out_as_refresh_leaves_it() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let drafts = root.join(DECISION_DIR).join("drafts");
        write(
            &drafts.join("0009-use-kafka.md"),
            "# Use Kafka\n\n## Decision\n\n1. MUST: Publish events to Kafka.\n",
        );
        std::fs::write(drafts.join("bad.md"), [0xff, 0xfe]).unwrap();
        // A pair this CLI wrote, its doc since moved into drafts/: only the
        // rule file is left, with no doc to pair with.
        let (doc_path, rule_path) = local_pair(root, "a.md", ID, &doc("Logging", "Log JSON."));
        std::fs::rename(&doc_path, drafts.join("a.md")).unwrap();
        let entries = discover(root);
        assert_eq!(entries.len(), 1, "{entries:#?}");
        assert_eq!(entries[0].path, rule_path);
        assert_eq!(entries[0].state, State::OrphanRule);
        assert_eq!(entries[0].adr_id.as_deref(), Some(ID));
    }

    #[test]
    fn a_doc_without_a_header_is_unmanaged_or_a_duplicate() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        synced_pair(
            root,
            ID,
            &doc(
                "Use Postgres for storage",
                "Store relational data in Postgres.",
            ),
            "accepted",
        );
        write(
            &root.join(DECISION_DIR).join("0007-use-postgres.md"),
            "# Use Postgres for storage\n\n## Decision\n\nWe store relational data in Postgres.\n",
        );
        write(
            &root.join(DECISION_DIR).join("0008-logging.md"),
            "# Structured logging\n\n## Decision\n\n1. MUST: Log JSON lines.\n",
        );
        write(
            &root.join(DECISION_DIR).join("notes.md"),
            "Just some notes.\n",
        );
        let entries = discover(root);
        let dup = find(&entries, "0007-use-postgres.md");
        assert_eq!(dup.state, State::PossibleDuplicate, "{dup:#?}");
        assert_eq!(dup.action, Action::Review);
        assert_eq!(
            dup.duplicate_of.as_deref(),
            Some(format!("docs/adr/{ID}-synced.md").as_str())
        );
        let logging = find(&entries, "0008-logging.md");
        assert_eq!(logging.state, State::Unmanaged);
        assert_eq!(logging.action, Action::Normalize);
        assert_eq!(logging.title.as_deref(), Some("Structured logging"));
        let notes = find(&entries, "notes.md");
        assert_eq!(notes.state, State::Unmanaged);
        assert_eq!(notes.title, None);
    }

    #[test]
    fn titles_lose_their_adr_number_for_display_and_duplicates() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        synced_pair(
            root,
            ID,
            &doc(
                "Choose Postgres as the storage engine for teams",
                "Store relational data in Postgres.",
            ),
            "accepted",
        );
        // "adr" and "0012" would count as title words, and dilute the match
        // below the threshold.
        write(
            &root.join(DECISION_DIR).join("0012-postgres.md"),
            "# ADR-0012: Postgres storage\n\nWe keep one store.\n",
        );
        write(
            &root.join(DECISION_DIR).join("0001-logging.md"),
            "# 1. Structured logging\n\nLogs are JSON.\n",
        );
        let entries = discover(root);
        let dup = find(&entries, "0012-postgres.md");
        assert_eq!(dup.state, State::PossibleDuplicate, "{dup:#?}");
        assert_eq!(dup.title.as_deref(), Some("Postgres storage"));
        let logging = find(&entries, "0001-logging.md");
        assert_eq!(logging.title.as_deref(), Some("Structured logging"));
    }

    #[test]
    fn furniture_and_marked_files_are_ignored() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        for name in ["README.md", "0000-template.md", "0000.md", "index.md"] {
            write(&root.join(DECISION_DIR).join(name), "# Index\n");
        }
        write(
            &root.join(DECISION_DIR).join("skip.md"),
            &format!("# Skip\n{IGNORE_MARKER}\n"),
        );
        // Five-digit numbering's first decisions are decisions.
        write(
            &root.join(DECISION_DIR).join("00001-use-postgres.md"),
            "# Use Postgres\n",
        );
        let entries = discover(root);
        assert_eq!(entries.len(), 6);
        let (decisions, ignored): (Vec<&Entry>, Vec<&Entry>) = entries
            .iter()
            .partition(|entry| entry.path.ends_with("00001-use-postgres.md"));
        assert!(ignored.iter().all(|entry| entry.state == State::Ignored));
        assert_eq!(decisions[0].state, State::Unmanaged);
        assert_eq!(State::Ignored.action(), Action::None);
    }

    #[test]
    fn adr_bot_files_are_legacy_by_name_or_by_id() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let by_id = format!("{ID}-adopt-modular-libraries.md");
        write(
            &root.join(DECISION_DIR).join(&by_id),
            "The codebase needs modules.\n## Policies\n- Implement modules.\n",
        );
        write(
            &root.join(LEGACY_RULES_DIR).join(format!("{ID}.md")),
            &format!("<rule_activation id=\"{ID}\" title=\"Adopt\" applies_to=\"**/*\">\n"),
        );
        write(
            &root.join(DECISION_DIR).join("use-postgres.md"),
            "# Use Postgres\n\n## Policies\n\n- Use Postgres\n",
        );
        write(
            &root.join(LEGACY_RULES_DIR).join("use-postgres.md"),
            &format!("---\nglob: \"**/*\"\n---\n\n<rule_activation adr-id=\"{OTHER}\">\n"),
        );
        // A `.claude/rules/` file that isn't adr-bot's doesn't count.
        write(&root.join(DECISION_DIR).join("plain.md"), "# Plain\n");
        write(&root.join(LEGACY_RULES_DIR).join("plain.md"), "Be nice.\n");

        let entries = discover(root);
        let first = find(&entries, &by_id);
        assert_eq!(first.state, State::Legacy);
        assert_eq!(first.adr_id.as_deref(), Some(ID));
        assert_eq!(
            first.legacy_files,
            vec![root.join(LEGACY_RULES_DIR).join(format!("{ID}.md"))]
        );
        assert_eq!(first.action, Action::None);
        let second = find(&entries, "use-postgres.md");
        assert_eq!(second.state, State::Legacy);
        assert_eq!(second.adr_id.as_deref(), Some(OTHER));
        assert_eq!(second.title.as_deref(), Some("Use Postgres"));
        assert_eq!(find(&entries, "plain.md").state, State::Unmanaged);
    }

    #[test]
    fn a_legacy_rule_without_an_id_falls_back_to_the_file_name() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let name = format!("{ID}-x.md");
        write(&root.join(DECISION_DIR).join(&name), "Text.\n");
        write(
            &root.join(LEGACY_RULES_DIR).join(format!("{ID}.md")),
            "<rule_activation>\n",
        );
        let entries = discover(root);
        assert_eq!(find(&entries, &name).adr_id.as_deref(), Some(ID));
    }

    #[test]
    fn a_doc_that_lost_its_header_pairs_by_name_and_orphans_are_reported() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let (doc_path, rule_path) = local_pair(
            root,
            &format!("{ID}-use-postgres.md"),
            ID,
            &doc("Use Postgres", "Store data in Postgres."),
        );
        let text = std::fs::read_to_string(&doc_path).unwrap();
        let (_, body) = files::split_header(&text).unwrap();
        write(&doc_path, body);
        local_pair(root, "gone.md", OTHER, &doc("Gone", "Do a thing."));
        std::fs::remove_file(root.join(DECISION_DIR).join("gone.md")).unwrap();

        let entries = discover(root);
        let broken = find(&entries, &format!("{ID}-use-postgres.md"));
        assert_eq!(broken.state, State::Broken);
        assert_eq!(broken.adr_id.as_deref(), Some(ID));
        assert_eq!(broken.rule_file.as_deref(), Some(rule_path.as_path()));
        assert_eq!(broken.title.as_deref(), Some("Use Postgres"));
        // Without an id in its name, the rule file's source record pairs it.
        let (plain, _) = local_pair(
            root,
            "plain.md",
            "a1b2c3d4-0000-4000-8000-000000000001",
            &doc("Plain", "Do it."),
        );
        let text = std::fs::read_to_string(&plain).unwrap();
        write(&plain, files::split_header(&text).unwrap().1);
        let entries = discover(root);
        let paired = find(&entries, "plain.md");
        assert_eq!(paired.state, State::Broken);
        assert_eq!(
            paired.adr_id.as_deref(),
            Some("a1b2c3d4-0000-4000-8000-000000000001")
        );
        assert!(!entries.iter().any(|e| e.path.ends_with("rule-plain.md")));
        let orphan = find(&entries, "rule-gone.md");
        assert_eq!(orphan.state, State::OrphanRule);
        assert_eq!(orphan.adr_id.as_deref(), Some(OTHER));
        // A rule file without an id names no decision at all, and a synced
        // rule file has no source to pair by: both are orphans.
        write(
            &root.join(RULES_DIR).join("v1.md"),
            "# A v1 rule file\n\n### Rules\n\n- **R-0A0B0C0D-001** MUST: Log in JSON.\n",
        );
        // Notes beside the rules, which the checks don't load, aren't listed.
        write(
            &root.join(RULES_DIR).join("notes.md"),
            "# Notes\n\nWhy we keep rules.\n",
        );
        write(
            &root.join(RULES_DIR).join("sourceless.md"),
            &format!(
                "{}\n# R\n",
                header("dddddddd-0000-4000-8000-000000000002", "accepted", false)
            ),
        );
        let more = discover(root);
        assert_eq!(more.len(), entries.len() + 2);
        let v1 = find(&more, "v1.md");
        assert_eq!((v1.state, v1.action), (State::OrphanRule, Action::None));
        assert_eq!(v1.adr_id, None);
        assert!(v1.reason.contains("names no decision"), "{}", v1.reason);
        assert!(!more.iter().any(|e| e.path.ends_with("notes.md")));
    }

    #[test]
    fn unreadable_docs_are_reported() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let big = root.join(DECISION_DIR).join("big.md");
        write(&big, &"x".repeat(files::MAX_FILE_SIZE as usize + 1));
        let entries = discover(root);
        assert_eq!(find(&entries, "big.md").state, State::Unreadable);
    }

    #[test]
    fn states_spell_their_names_and_count() {
        for (state, name) in [
            (State::Synced, "synced"),
            (State::SyncedEdited, "synced-edited"),
            (State::Managed, "managed"),
            (State::Stale, "stale"),
            (State::MissingRule, "missing-rule"),
            (State::Broken, "broken"),
            (State::Unmanaged, "unmanaged"),
            (State::PossibleDuplicate, "possible-duplicate"),
            (State::Legacy, "legacy"),
            (State::OrphanRule, "orphan-rule"),
            (State::Ignored, "ignored"),
            (State::Unreadable, "unreadable"),
        ] {
            assert_eq!(state.as_str(), name);
            assert_eq!(serde_json::to_value(state).unwrap(), name);
        }
        assert_eq!(State::SyncedEdited.action(), Action::Push);
        assert!(!Action::Push.normalizes());
        let mut a = Entry::new(PathBuf::from("a"), State::Synced, "");
        let b = Entry::new(PathBuf::from("b"), State::Unmanaged, "");
        a.set_state(State::Unmanaged, "now unmanaged");
        assert_eq!(a.action, Action::Normalize);
        assert_eq!(
            counts(&[a, b, Entry::new(PathBuf::from("c"), State::Synced, "")]),
            vec![(State::Synced, 1), (State::Unmanaged, 2)]
        );
    }

    #[test]
    fn relative_paths_use_slashes() {
        assert_eq!(
            relative(Path::new("/r"), Path::new("/r/docs/adr/a.md")),
            "docs/adr/a.md"
        );
        assert_eq!(relative(Path::new("/r"), Path::new("/x/a.md")), "/x/a.md");
    }
}
