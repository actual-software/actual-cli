//! `actual adr create` signed out, also `adr new`, and `actual adr check`:
//! decisions as files in this repository, with no sign-in needed.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;
use uuid::Uuid;

use super::adopt::{include_globs, unmatched_scope_warning, RepoFiles};
use super::refresh::{record_dir, refresh_decision};
use super::telemetry::{CheckCounts, Creation};
use super::{content_from_flags, json_text, pick_repo, runtime, session, today, RepoPick};
use crate::adr::context_file::{self, ContextFile};
use crate::adr::discovery;
use crate::adr::files::{self, DecisionFile, DECISION_DIR};
use crate::adr::header::REPOSITORY_ROOT;
use crate::adr::names::decision_doc_file_name;
use crate::adr::overlap::{find_overlaps, ExistingDecision, Overlap};
use crate::adr::pair::Decision;
use crate::adr::policy_lint::policy_warnings;
use crate::adr::refresh::Applied;
use crate::adr::save_check::check_document;
use crate::adr::save_check::check_markdown;
use crate::api::adr_types::SaveStatus;
use crate::cli::args::{AdrApiOptions, AdrCheckArgs, AdrCreateArgs};
use crate::cli::commands::sync::resolve_cwd;
use crate::cli::ui::theme;
use crate::error::{sanitize_server_text, ActualError};

// ── create, signed out ─────────────────────────────────────────────────────

/// What a signed-out `adr create` wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Written {
    pub(super) adr_id: String,
    pub(super) status: SaveStatus,
    pub(super) decision_file: PathBuf,
    /// The rule file the checks read, for an accepted decision.
    pub(super) rule_file: Option<PathBuf>,
    /// Why the refresh record couldn't be saved, when it couldn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) record_problem: Option<String>,
    /// What the person writing the decision should know about it, such as
    /// a scope glob that matches no file.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) warnings: Vec<String>,
    /// Whether no file matches any of its include globs, so the checks
    /// apply it to no file yet.
    #[serde(skip)]
    pub(super) applies_nowhere: bool,
}

pub(super) fn exec_create(args: &AdrCreateArgs) -> Result<(), ActualError> {
    refuse_signed_in_flags(args)?;
    create_and_report(args)
}

/// `create` signed in when the checkout has no connected repository: the
/// signed-out create, refusing what only a connected repository can take.
pub(super) fn exec_create_unconnected(args: &AdrCreateArgs) -> Result<(), ActualError> {
    refuse_unconnected_flags(args)?;
    create_and_report(args)
}

fn create_and_report(args: &AdrCreateArgs) -> Result<(), ActualError> {
    let run = super::telemetry::Run::start();
    let mut creation = Creation::local();
    let result = create_and_print(args, &mut creation);
    super::telemetry::report_create(&run, &creation, &result);
    result
}

fn create_and_print(args: &AdrCreateArgs, creation: &mut Creation) -> Result<(), ActualError> {
    let root = args.root.clone().unwrap_or_else(resolve_cwd);
    let written = write_new_noting(
        args,
        &root,
        &today(),
        record_dir().as_deref(),
        super::coding_agent(),
        creation,
    )?;
    if args.api.json {
        println!("{}", json_text(&written));
    } else {
        print!("{}", render_written(&written));
    }
    Ok(())
}

/// Refuse the flags only a signed-in `create` can use, each with what to
/// do instead.
fn refuse_signed_in_flags(args: &AdrCreateArgs) -> Result<(), ActualError> {
    let refusal = if args.file.is_some() {
        "`--file` sends a decision file to Actual AI, which needs `actual login`. Signed out, \
         a file under docs/adr/ needs no sending: `actual adr check` checks it, and once it's \
         normalized `actual adr refresh` (which the plugin's hooks run) writes its rule file."
    } else if args.all {
        "`--all` sends every decision file under docs/adr/ that Actual AI doesn't have yet, \
         which needs `actual login`. Signed out, the files need no sending: `actual adr check` \
         checks them, and `actual adr refresh` (which the plugin's hooks run) writes the rule \
         file of each normalized one."
    } else if args.repo.is_some() {
        "`--repo` picks a connected repository in Actual AI, which needs `actual login`. \
         Signed out, `create` writes into docs/adr/ under `--root`."
    } else {
        return Ok(());
    };
    Err(ActualError::AdrPathway(refusal.to_string()))
}

/// Refuse the flags that need a connected repository, signed in in a
/// checkout that has none, each with what to do instead. `--repo` never gets
/// here: it picks the repository.
fn refuse_unconnected_flags(args: &AdrCreateArgs) -> Result<(), ActualError> {
    let refusal = if args.file.is_some() {
        "`--file` sends a decision file to this checkout's repository in Actual AI, and it \
         has none, so the file stays in docs/adr/, where it needs no sending: `actual adr \
         publish <id>` accepts a draft, and `actual adr refresh` writes an accepted file's \
         rule file. Run `actual repo add` to add this checkout's repository, or pass `--repo` to send it to another."
    } else if args.all {
        "`--all` sends the decision files under docs/adr/ to this checkout's repository in \
         Actual AI, and it has none, so they stay in docs/adr/, where they need no sending: \
         `actual adr check` checks them, and `actual adr refresh` writes the rule file of \
         each accepted one. Run `actual repo add` to add this checkout's repository, or pass `--repo` to send them to another."
    } else if args.status == Some(SaveStatus::Draft) {
        "`--status draft` saves a draft in this checkout's repository in Actual AI, and it \
         has none. In docs/adr/ `create` writes an accepted decision, or a draft with no \
         rule file in a coding agent's shell, so leave `--status` out, or run `actual repo add` first, or pass `--repo` to save a draft in another repository."
    } else {
        return Ok(());
    };
    Err(ActualError::AdrPathway(refusal.to_string()))
}

/// [`write_new_noting`], for a test with no creation to note.
#[cfg(test)]
pub(super) fn write_new(
    args: &AdrCreateArgs,
    root: &Path,
    today: &str,
    record: Option<&Path>,
) -> Result<Written, ActualError> {
    write_new_noting(args, root, today, record, None, &mut Creation::local())
}

/// Check the decision the flags describe, then write its file under
/// `docs/adr/` with a new local id, as the repository sync lays it out, and
/// bring its rule file in step. It has the `--status` the flags give; without
/// one it is accepted, unless coding agent `agent` runs it: then it is a
/// draft with no rule file, for a person to publish. Nothing is left behind
/// when the rule file can't be written. `creation` notes the status and
/// policy count as they're known.
fn write_new_noting(
    args: &AdrCreateArgs,
    root: &Path,
    today: &str,
    record: Option<&Path>,
    agent: Option<&str>,
    creation: &mut Creation,
) -> Result<Written, ActualError> {
    let status = args.status.unwrap_or(match agent {
        Some(_) => SaveStatus::Draft,
        None => SaveStatus::Accepted,
    });
    creation.status = status.as_str().to_string();
    let doc = ContextFile {
        deciders: args.deciders.clone().unwrap_or_default(),
        ..content_from_flags(args.title().unwrap_or_default(), &args.content)?
    };
    creation.policies = doc.policies.len();
    let doc = check_document(&doc, false, today)
        .map_err(|reasons| ActualError::AdrInvalid { reasons })?;
    if !args.allow_duplicate {
        refuse_local_duplicates(root, &doc)?;
    }
    let adr_id = Uuid::new_v4().to_string();
    // Read before the decision file is written, which a scope could match.
    let unmatched = RepoFiles::new(root).unmatched(REPOSITORY_ROOT, &args.scope);
    let includes = include_globs(&args.scope).count();
    let (doc_name, doc_text) = render_decision_doc(&doc, &adr_id, status, &args.scope);
    let decision_file = root.join(DECISION_DIR).join(doc_name);
    write_new_file(&decision_file, &doc_text)?;
    let applied = refresh_decision(root, &adr_id, today, record, true);
    if let Some(problem) = applied.problems.first() {
        // Never leave a decision behind without the rule file it should have.
        let _ = std::fs::remove_file(&decision_file);
        return Err(ActualError::IoError(std::io::Error::other(format!(
            "Couldn't write the decision's rule file, so nothing was written: {problem}"
        ))));
    }
    Ok(Written {
        status,
        decision_file,
        rule_file: applied.written.first().map(|path| root.join(path)),
        record_problem: applied.record_problem,
        applies_nowhere: !unmatched.is_empty() && unmatched.len() == includes,
        warnings: if unmatched.is_empty() {
            Vec::new()
        } else {
            vec![unmatched_scope_warning(
                Some(&adr_id),
                &args.scope,
                &unmatched,
            )]
        },
        adr_id,
    })
}

/// Refuse a decision that looks like one the repository's decision docs
/// already hold, before anything is written. The docs are read and compared
/// as `actual adr check` compares them, so `create` refuses what `check`
/// would list as a likely duplicate; signed in, `create` compares with the
/// repository's decisions in Actual AI instead. `--allow-duplicate` skips it.
fn refuse_local_duplicates(root: &Path, doc: &ContextFile) -> Result<(), ActualError> {
    let existing: Vec<ExistingDecision> = discovery::discover(root)
        .into_iter()
        .filter_map(|entry| entry.comparable(root))
        .collect();
    let policies: Vec<String> = doc.policies.iter().map(|p| p.statement.clone()).collect();
    let overlaps = find_overlaps(&doc.title, &policies, &existing);
    if overlaps.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "This decision looks like {} already under {DECISION_DIR}/, so nothing was written:",
        if overlaps.len() == 1 { "one" } else { "some" }
    );
    for overlap in &overlaps {
        message.push_str(&format!(
            "\n  - {} \"{}\"",
            sanitize_server_text(&overlap.adr_id),
            sanitize_server_text(&overlap.title)
        ));
    }
    Err(ActualError::AdrDuplicate {
        message,
        hint: "Run the same command with --allow-duplicate to write it anyway".to_string(),
    })
}

/// The decision file for `doc` under `adr_id`, as `normalize` writes one:
/// its name and its text.
pub(super) fn render_decision_doc(
    doc: &ContextFile,
    adr_id: &str,
    status: SaveStatus,
    scope: &[String],
) -> (String, String) {
    let name = decision_doc_file_name(adr_id, &doc.title);
    let decision = Decision {
        doc,
        adr_id,
        status: status.as_str(),
        root: REPOSITORY_ROOT,
        scope,
    };
    let text = decision.doc_text(&name, &[]);
    (name, text)
}

/// Write `text` to a new file at `path`, creating its directory; an
/// existing file is never replaced.
fn write_new_file(path: &Path, text: &str) -> Result<(), ActualError> {
    path.parent().map(std::fs::create_dir_all).transpose()?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

fn render_written(written: &Written) -> String {
    let mut out = format!(
        "{} Wrote decision {}\n  {}\n",
        theme::success(&theme::SUCCESS),
        written.adr_id,
        written.decision_file.display(),
    );
    if let Some(rule_file) = &written.rule_file {
        out.push_str(&format!("  {}\n", rule_file.display()));
    }
    if written.status == SaveStatus::Draft {
        out.push_str(&format!(
            "It is a draft, so no check enforces it until `actual adr publish {}` accepts \
             it.\n",
            written.adr_id
        ));
    } else if written.applies_nowhere {
        out.push_str(
            "It is accepted, but no file matches its scope yet, so plan-check and impl-check \
             don't apply it.\n",
        );
    } else {
        out.push_str("It is accepted, so plan-check and impl-check enforce it now.\n");
    }
    for warning in &written.warnings {
        out.push_str(&format!("{} {warning}\n", theme::warning("warning:")));
    }
    out.push_str("Next: `actual adr check` checks it with Actual AI's save rules.\n");
    out.push_str(&record_warning(written.record_problem.as_deref()));
    out
}

/// One line per rule file a signed-out change wrote, rewrote or removed.
pub(super) fn render_applied(applied: &Applied) -> String {
    let mut out = String::new();
    for (verb, paths) in [
        ("Wrote", &applied.written),
        ("Rewrote", &applied.rewritten),
        ("Removed", &applied.removed),
    ] {
        for path in paths {
            out.push_str(&format!("  {verb} rule file {path}\n"));
        }
    }
    for problem in &applied.problems {
        out.push_str(&format!(
            "{} Couldn't update a rule file ({problem}); `actual adr refresh` tries again.\n",
            theme::warning("warning:")
        ));
    }
    out.push_str(&record_warning(applied.record_problem.as_deref()));
    out
}

/// The warning line for a refresh record that couldn't be saved, if any.
fn record_warning(problem: Option<&str>) -> String {
    problem.map_or_else(String::new, |problem| {
        format!("{} {problem}\n", theme::warning("warning:"))
    })
}

// ── check ──────────────────────────────────────────────────────────────────

/// One file's result.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct FileResult {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    adr_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    ok: bool,
    problems: Vec<String>,
    warnings: Vec<String>,
}

/// A likely duplicate of one checked file: another file in the repository
/// (`other_file`), or a decision in Actual AI (`other_decision`).
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Duplicate {
    file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    other_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    other_decision: Option<String>,
    overlap: Overlap,
}

/// Whether the cloud comparison ran, against what, and why not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct CloudComparison {
    pub(super) compared: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scope: Option<String>,
    pub(super) decisions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct CheckReport {
    files: Vec<FileResult>,
    duplicates: Vec<Duplicate>,
    /// Markdown under `docs/adr/` with no ADR header, left unchecked.
    skipped: Vec<String>,
    cloud: CloudComparison,
}

impl CheckReport {
    fn failed(&self) -> usize {
        self.files.iter().filter(|file| !file.ok).count()
    }
}

pub(super) fn exec_check(args: &AdrCheckArgs) -> Result<(), ActualError> {
    let run = super::telemetry::Run::start();
    let mut counts = CheckCounts::default();
    let result = check_and_print(args, &mut counts);
    super::telemetry::report_check(&run, counts, &result);
    result
}

fn check_and_print(args: &AdrCheckArgs, counts: &mut CheckCounts) -> Result<(), ActualError> {
    let root = args.root.clone().unwrap_or_else(resolve_cwd);
    let report = runtime()?.block_on(run_check(args, &root, &today()));
    *counts = CheckCounts {
        files: report.files.len(),
        failed: report.failed(),
        duplicates: report.duplicates.len(),
    };
    if args.api.json {
        println!("{}", json_text(&report));
    } else {
        print!("{}", render_report(&report));
    }
    match report.failed() {
        0 => Ok(()),
        failed => Err(ActualError::AdrCheckFailed(format!(
            "{failed} of {} decision files failed the check",
            report.files.len()
        ))),
    }
}

/// A file checked, with the decision it describes when it parses.
struct Checked {
    result: FileResult,
    doc: Option<ContextFile>,
}

async fn run_check(args: &AdrCheckArgs, root: &Path, today: &str) -> CheckReport {
    let (files, unreadable, skipped) = if args.files.is_empty() {
        let found = files::discover(root);
        (found.decisions, found.unreadable, found.skipped)
    } else {
        let mut files = Vec::new();
        let mut unreadable = Vec::new();
        for path in &args.files {
            match files::read_decision_file(path) {
                Ok(file) => files.push(file),
                Err(e) => unreadable.push((path.clone(), e.to_string())),
            }
        }
        (files, unreadable, Vec::new())
    };

    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let checked_paths: HashSet<PathBuf> = files.iter().map(|file| canonical(&file.path)).collect();
    let repo_files = RepoFiles::new(root);
    let mut checked: Vec<Checked> = files
        .iter()
        .map(|file| check_file(root, &repo_files, file, today))
        .collect();
    checked.extend(unreadable.into_iter().map(|(path, reason)| Checked {
        result: FileResult {
            path: display_path(root, &path),
            adr_id: None,
            title: None,
            ok: false,
            problems: vec![reason],
            warnings: Vec::new(),
        },
        doc: None,
    }));

    let (cloud, cloud_decisions) =
        cloud_decisions(args.no_cloud, args.repo.as_deref(), &args.api, root).await;
    // Every other decision doc the repository holds, those with no ADR
    // header included, read as `discover` reads them: the same comparison
    // `discover` makes, so the two commands find the same duplicates.
    let repository: Vec<ExistingDecision> = discovery::discover(root)
        .into_iter()
        .filter(|entry| !checked_paths.contains(&canonical(&entry.path)))
        .filter_map(|entry| entry.comparable(root))
        .collect();
    let duplicates = find_duplicates(&checked, &repository, &cloud_decisions);
    CheckReport {
        files: checked.into_iter().map(|c| c.result).collect(),
        duplicates,
        skipped: skipped
            .iter()
            .map(|path| display_path(root, path))
            .collect(),
        cloud,
    }
}

fn check_file(root: &Path, repo_files: &RepoFiles, file: &DecisionFile, today: &str) -> Checked {
    let checked = check_markdown(&file.body, file.is_draft(), today);
    let doc = context_file::parse(&file.body)
        .ok()
        .map(|parsed| parsed.doc);
    let (ok, problems) = match checked.result {
        Ok(_) => (true, Vec::new()),
        Err(reasons) => (false, reasons),
    };
    Checked {
        result: FileResult {
            path: display_path(root, &file.path),
            adr_id: file.adr_id().map(str::to_string),
            title: doc.as_ref().map(|doc| doc.title.clone()),
            ok,
            problems,
            warnings: checked
                .warnings
                .into_iter()
                .chain(doc.as_ref().map(policy_warnings).unwrap_or_default())
                .chain(unmatched_scope(repo_files, file))
                .collect(),
        },
        doc,
    }
}

/// The warning for `file`'s scope globs that match no file, if any. A
/// decision set aside gets none: the code it was about is often gone. Only
/// an accepted decision, which `update` can rewrite, is given the `update`
/// that fixes it.
fn unmatched_scope(repo_files: &RepoFiles, file: &DecisionFile) -> Option<String> {
    let meta = file.meta.as_ref()?;
    if meta.retired_status().is_some() {
        return None;
    }
    let root = meta.root.as_deref().unwrap_or(REPOSITORY_ROOT);
    let unmatched = repo_files.unmatched(root, &meta.paths);
    let update_id = file
        .adr_id()
        .filter(|_| meta.is_active() && !file.is_draft());
    (!unmatched.is_empty()).then(|| unmatched_scope_warning(update_id, &meta.paths, &unmatched))
}

/// `path` relative to `root` when it is inside it.
fn display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// The organization's decisions to compare with, for the repository when
/// one is known, and a note when the comparison was skipped or failed. Never
/// an error: the local check stands on its own.
pub(super) async fn cloud_decisions(
    no_cloud: bool,
    repo_flag: Option<&str>,
    api: &AdrApiOptions,
    root: &Path,
) -> (CloudComparison, Vec<ExistingDecision>) {
    let skipped = |note: String| {
        (
            CloudComparison {
                note: Some(note),
                ..CloudComparison::default()
            },
            Vec::new(),
        )
    };
    if no_cloud {
        return skipped("Skipped with --no-cloud.".to_string());
    }
    let session = match session(api).await {
        Ok(session) => session,
        Err(ActualError::NotLoggedIn) => {
            return skipped(
                "Not signed in, so only this repository's files were compared. \
                 `actual login` adds your decisions in Actual AI."
                    .to_string(),
            )
        }
        Err(e) => return skipped(format!("Couldn't read your decisions in Actual AI: {e}")),
    };
    let (repo, scope, note) = match pick_repo(&session, repo_flag, root).await {
        Ok(RepoPick::Chosen(repo)) => (Some(repo.id), sanitize_server_text(&repo.label), None),
        Ok(RepoPick::Unresolved(reason) | RepoPick::Ambiguous(reason)) => (
            None,
            "the whole organization".to_string(),
            Some(format!("Compared with the whole organization: {reason}.")),
        ),
        Err(e) => return skipped(format!("Couldn't read your decisions in Actual AI: {e}")),
    };
    match super::cloud::decisions(&session, repo.as_deref()).await {
        Ok(decisions) => {
            let compared: Vec<ExistingDecision> = decisions
                .into_iter()
                .filter(|decision| decision.state != "archived")
                .map(|decision| ExistingDecision {
                    id: decision.id,
                    title: decision.title,
                    policies: decision.policies.into_iter().map(|p| p.statement).collect(),
                })
                .collect();
            (
                CloudComparison {
                    compared: true,
                    scope: Some(scope),
                    decisions: compared.len(),
                    note,
                },
                compared,
            )
        }
        Err(e) => skipped(format!("Couldn't read your decisions in Actual AI: {e}")),
    }
}

fn comparable(id: String, doc: &ContextFile) -> ExistingDecision {
    ExistingDecision {
        id,
        title: doc.title.clone(),
        policies: doc.policies.iter().map(|p| p.statement.clone()).collect(),
    }
}

/// Likely duplicates for each file that parses: among the files after it,
/// so each pair is reported once; among the repository's other decision
/// docs (`repository`), headerless ones included; and among the cloud
/// decisions other than the file's own (a synced file shares its decision's
/// id).
fn find_duplicates(
    checked: &[Checked],
    repository: &[ExistingDecision],
    cloud: &[ExistingDecision],
) -> Vec<Duplicate> {
    let local: Vec<(usize, ExistingDecision)> = checked
        .iter()
        .enumerate()
        .filter_map(|(i, c)| Some((i, comparable(c.result.path.clone(), c.doc.as_ref()?))))
        .collect();
    let mut duplicates = Vec::new();
    for (n, (i, this)) in local.iter().enumerate() {
        let file = &checked[*i].result;
        let later: Vec<ExistingDecision> = local[n + 1..]
            .iter()
            .map(|(_, d)| d.clone())
            .chain(repository.iter().cloned())
            .collect();
        for overlap in find_overlaps(&this.title, &this.policies, &later) {
            duplicates.push(Duplicate {
                file: file.path.clone(),
                other_file: Some(overlap.adr_id.clone()),
                other_decision: None,
                overlap,
            });
        }
        let others: Vec<ExistingDecision> = cloud
            .iter()
            .filter(|d| Some(d.id.as_str()) != file.adr_id.as_deref())
            .cloned()
            .collect();
        for overlap in find_overlaps(&this.title, &this.policies, &others) {
            duplicates.push(Duplicate {
                file: file.path.clone(),
                other_file: None,
                other_decision: Some(overlap.adr_id.clone()),
                overlap,
            });
        }
    }
    duplicates
}

fn render_report(report: &CheckReport) -> String {
    let mut out = String::new();
    if report.files.is_empty() {
        out.push_str(&format!(
            "No decision files to check under {DECISION_DIR}/.\n"
        ));
    } else {
        out.push_str(&format!(
            "{} {} decision {}\n",
            theme::heading("Checked"),
            report.files.len(),
            if report.files.len() == 1 {
                "file"
            } else {
                "files"
            }
        ));
        for file in &report.files {
            let mark = if file.ok {
                theme::success(&theme::SUCCESS).to_string()
            } else {
                theme::error_prefix().to_string()
            };
            let title = file
                .title
                .as_deref()
                .map(sanitize_server_text)
                .unwrap_or_default();
            out.push_str(&format!("  {mark} {}  {title}\n", file.path));
            for problem in &file.problems {
                out.push_str(&format!("      - {problem}\n"));
            }
            for warning in &file.warnings {
                out.push_str(&format!("      {} {warning}\n", theme::warning("warning:")));
            }
        }
    }
    if !report.duplicates.is_empty() {
        out.push_str(&format!("\n{}\n", theme::heading("Likely duplicates")));
        for duplicate in &report.duplicates {
            let other = match (&duplicate.other_file, &duplicate.other_decision) {
                (Some(path), _) => path.clone(),
                (None, _) => format!(
                    "decision {} in Actual AI",
                    sanitize_server_text(&duplicate.overlap.adr_id)
                ),
            };
            out.push_str(&format!(
                "  {} and {other}: \"{}\"\n",
                duplicate.file,
                sanitize_server_text(&duplicate.overlap.title)
            ));
        }
    }
    if !report.skipped.is_empty() {
        out.push_str(&format!(
            "\nNot checked: {} {} under {DECISION_DIR}/ with no ADR header. Name a file to check \
             it, or run `actual adr discover` to see which can be normalized.\n",
            report.skipped.len(),
            if report.skipped.len() == 1 {
                "file"
            } else {
                "files"
            }
        ));
    }
    let cloud = &report.cloud;
    if cloud.compared {
        out.push_str(&format!(
            "\nCompared with {} {} in {}.\n",
            cloud.decisions,
            if cloud.decisions == 1 {
                "decision"
            } else {
                "decisions"
            },
            cloud.scope.as_deref().unwrap_or_default()
        ));
    }
    if let Some(note) = &cloud.note {
        out.push_str(&format!("{note}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::tests::{api, git_repo, sign_in, CONNECTED, REPO};
    use super::*;
    use crate::cli::args::{AdrApiOptions, AdrContentArgs};
    use crate::rules::parse_rule_document;
    use crate::rules::types::RuleLevel;
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use mockito::Matcher;
    use tempfile::tempdir;

    const TODAY: &str = "2026-11-11";

    fn new_args(title: &str, policies: &[&str], scope: &[&str]) -> AdrCreateArgs {
        AdrCreateArgs {
            title: Some(title.to_string()),
            content: AdrContentArgs {
                context: vec!["We need one relational store.".to_string()],
                policies: policies.iter().map(|p| p.to_string()).collect(),
            },
            deciders: Some("Ana".to_string()),
            scope: scope.iter().map(|s| s.to_string()).collect(),
            ..AdrCreateArgs::default()
        }
    }

    fn check_args(files: &[PathBuf]) -> AdrCheckArgs {
        AdrCheckArgs {
            files: files.to_vec(),
            no_cloud: true,
            repo: None,
            root: None,
            api: AdrApiOptions::default(),
        }
    }

    fn block<T>(future: impl std::future::Future<Output = T>) -> T {
        runtime().unwrap().block_on(future)
    }

    /// `ENV_MUTEX`, held with the config dir pointed at a scratch directory,
    /// for a test whose command reports telemetry and so loads the config.
    /// Fields drop in order, restoring the env before the lock is released.
    struct ScratchConfig {
        _env: [EnvGuard; 3],
        _agent: Vec<EnvGuard>,
        _home: tempfile::TempDir,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    fn scratch_config() -> ScratchConfig {
        let lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        ScratchConfig {
            _env: [
                EnvGuard::remove("ACTUAL_CONFIG"),
                EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap()),
                EnvGuard::remove("ACTUAL_TOKEN"),
            ],
            _agent: crate::testutil::without_coding_agent(),
            _home: home,
            _lock: lock,
        }
    }

    #[test]
    fn create_writes_an_accepted_file_and_the_rule_file_the_checks_enforce() {
        let tmp = tempdir().unwrap();
        let records = tempdir().unwrap();
        let args = new_args(
            "Use Postgres for storage",
            &[
                "MUST: Store relational data in Postgres.",
                "MUST NOT: Add a second database.",
            ],
            &["src/**"],
        );
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/lib.rs"), "").unwrap();
        // The tests run with no person at the terminal: signed out, a new
        // decision is accepted all the same.
        let written = write_new(&args, tmp.path(), TODAY, Some(records.path())).unwrap();
        assert_eq!(written.status, SaveStatus::Accepted);
        assert!(written
            .decision_file
            .starts_with(tmp.path().join(DECISION_DIR)));
        let name = written.decision_file.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            name,
            decision_doc_file_name(&written.adr_id, "Use Postgres for storage")
        );

        // Ending with one newline, as `normalize` writes one.
        let text = std::fs::read_to_string(&written.decision_file).unwrap();
        assert!(text.ends_with('\n') && !text.ends_with("\n\n"), "{text:?}");
        let doc = files::read_decision_file(&written.decision_file).unwrap();
        assert_eq!(doc.adr_id(), Some(written.adr_id.as_str()));
        assert_eq!(doc.meta.as_ref().unwrap().paths, ["src/**"]);
        assert_eq!(doc.meta.as_ref().unwrap().version.as_deref(), Some("2"));
        let parsed = context_file::parse(&doc.body).unwrap().doc;
        assert_eq!(parsed.title, "Use Postgres for storage");
        assert_eq!(parsed.deciders, "Ana");
        assert_eq!(parsed.policies.len(), 2);

        let rule_file = written.rule_file.clone().unwrap();
        assert!(rule_file.starts_with(tmp.path().join(".actual/rules")));
        let rule_text = std::fs::read_to_string(&rule_file).unwrap();
        let rules = parse_rule_document(&rule_file, &rule_text).unwrap();
        assert!(rules.is_active());
        assert_eq!(rules.rules.len(), 2, "{rule_text}");
        assert_eq!(rules.rules[1].level, RuleLevel::MustNot);
        assert!(rules.warnings.is_empty(), "{:?}", rules.warnings);
        assert_eq!(
            rules.meta.as_ref().unwrap().adr_id.as_deref(),
            Some(written.adr_id.as_str())
        );
        let text = render_written(&written);
        assert!(text.contains("enforce it now"), "{text}");
        assert!(text.contains(&rule_file.display().to_string()), "{text}");
        assert!(!text.contains("warning:"), "{text}");
        assert!(!json_text(&written).contains("record_problem"));
        // The refresh recorded the rule file it wrote.
        let record = super::super::refresh::load(records.path(), tmp.path());
        assert!(record.rules.contains_key(&written.adr_id));

        // The rule file records the doc it came from, so `discover` tells
        // the pair from a synced one and sees it current.
        let rule = files::read_decision_file(&rule_file).unwrap();
        let source = rule.source.unwrap();
        assert_eq!(source.path, format!("{DECISION_DIR}/{name}"));
        let entries = crate::adr::discovery::discover(tmp.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].state, crate::adr::discovery::State::Managed);
    }

    #[test]
    fn create_and_check_warn_of_a_scope_glob_that_matches_no_file() {
        let _config = scratch_config();
        let tmp = tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("services/cache")).unwrap();
        std::fs::write(tmp.path().join("services/cache/client.py"), "").unwrap();
        let records = tempdir().unwrap();
        let create = |title: &str, policy: &str, scope: &[&str]| {
            let args = new_args(title, &[policy], scope);
            write_new(&args, tmp.path(), TODAY, Some(records.path())).unwrap()
        };

        // One glob of three is a typo: the decision is enforced on the rest,
        // and the fix keeps them.
        let partial = create(
            "Use gRPC between services",
            "MUST: Services call each other over gRPC.",
            &["services/**", "servcies/**", "!nothing/**"],
        );
        let fix = format!(
            "No file matches servcies/**. Fix it with `actual adr update {} --scope \
             'services/**' --scope <GLOB> --scope '!nothing/**'`",
            partial.adr_id
        );
        assert_eq!(partial.warnings.len(), 1, "{:?}", partial.warnings);
        assert!(
            partial.warnings[0].starts_with(&fix),
            "{}",
            partial.warnings[0]
        );
        let text = render_written(&partial);
        assert!(text.contains("enforce it now"), "{text}");
        assert!(text.contains(&format!("warning: {fix}")), "{text}");

        // Every include glob is a typo: written all the same, but not said
        // to be enforced.
        let nowhere = create(
            "Cache through Redis",
            "MUST: Cache reads through Redis.",
            &["servcies/**"],
        );
        let text = render_written(&nowhere);
        assert!(!text.contains("enforce it now"), "{text}");
        assert!(text.contains("no file matches its scope yet"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&json_text(&nowhere)).unwrap();
        assert!(json["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("No file matches servcies/**."));
        assert!(nowhere.decision_file.exists());

        // An exclusion alone, or no scope, covers the whole repository.
        for (title, policy, scope) in [
            (
                "Log as JSON",
                "MUST: Log each line as JSON.",
                &["!gen/**"][..],
            ),
            ("Two-space indent", "MUST: Indent with two spaces.", &[][..]),
        ] {
            let written = create(title, policy, scope);
            let text = render_written(&written);
            assert!(
                text.contains("enforce it now") && !text.contains("warning:"),
                "{text}"
            );
            assert!(!json_text(&written).contains("warnings"));
        }

        // `check` says the same of the file, and still passes it; a glob a
        // decision file holds is printed with no control characters.
        let path = nowhere.decision_file.clone();
        let report = block(run_check(
            &check_args(std::slice::from_ref(&path)),
            tmp.path(),
            TODAY,
        ));
        assert!(report.files[0].ok, "{:#?}", report.files);
        assert_eq!(report.files[0].warnings.len(), 1, "{:#?}", report.files);
        assert!(report.files[0].warnings[0].starts_with("No file matches servcies/**."));
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("- servcies/**", "- \"lib/\\e[2J**\"")).unwrap();
        let report = block(run_check(
            &check_args(std::slice::from_ref(&path)),
            tmp.path(),
            TODAY,
        ));
        let text = render_report(&report);
        assert!(text.contains("No file matches lib/[2J**."), "{text}");
        assert!(!text.contains('\u{1b}'), "{text:?}");

        // `update` can't rewrite a draft, so its warning names no command;
        // a decision set aside gets none.
        let accepted = std::fs::read_to_string(&path).unwrap();
        let warnings = |status: &str| {
            std::fs::write(&path, accepted.replacen("status: accepted", status, 1)).unwrap();
            let report = block(run_check(
                &check_args(std::slice::from_ref(&path)),
                tmp.path(),
                TODAY,
            ));
            report.files[0].warnings.clone()
        };
        let draft = warnings("status: proposed");
        assert!(
            draft
                .iter()
                .any(|w| w.starts_with("No file matches lib/[2J**. Fix the glob in")),
            "{draft:?}"
        );
        let superseded = warnings("status: superseded");
        assert!(
            !superseded.iter().any(|w| w.contains("No file matches")),
            "{superseded:?}"
        );

        let partial = block(run_check(
            &check_args(&[partial.decision_file]),
            tmp.path(),
            TODAY,
        ));
        assert!(
            partial.files[0].warnings[0].starts_with(&fix),
            "{:#?}",
            partial.files
        );
    }

    #[test]
    fn create_with_nowhere_to_keep_the_record_writes_and_says_so() {
        let tmp = tempdir().unwrap();
        let args = new_args("Page every list read", &["MUST: Bound each read."], &[]);
        let written = write_new(&args, tmp.path(), TODAY, None).unwrap();
        assert_eq!(written.status, SaveStatus::Accepted);
        assert!(written.rule_file.is_some());
        let text = render_written(&written);
        // With nowhere to keep the refresh record, the decision is written
        // all the same, and both outputs say what that costs.
        assert!(
            text.contains("warning: Couldn't save the refresh record (there's no config directory"),
            "{text}"
        );
        assert!(json_text(&written).contains("\"record_problem\": \"Couldn't save"));
    }

    #[test]
    fn create_refuses_a_decision_the_save_check_fails() {
        let tmp = tempdir().unwrap();
        let mut args = new_args("  ", &[], &[]);
        args.content.context.clear();
        let err = write_new(&args, tmp.path(), TODAY, None).err();
        assert!(
            matches!(&err, Some(ActualError::AdrInvalid { reasons })
                if reasons == &["Add a title.", "Add at least one policy."]),
            "{err:?}"
        );
        let bad = new_args("Use Postgres", &["Use it."], &[]);
        assert!(matches!(
            write_new(&bad, tmp.path(), TODAY, None),
            Err(ActualError::AdrInvalid { .. })
        ));
        assert!(!tmp.path().join(DECISION_DIR).exists());
    }

    #[test]
    fn create_leaves_nothing_behind_when_the_rule_file_fails() {
        let tmp = tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".actual")).unwrap();
        // A file where the rules directory should be.
        std::fs::write(tmp.path().join(".actual/rules"), "").unwrap();
        let args = new_args("Use Postgres", &["MUST: Use it."], &[]);
        let err = write_new(&args, tmp.path(), TODAY, None).unwrap_err();
        // A local file that couldn't be written, with no config hint.
        assert!(
            matches!(&err, ActualError::IoError(e) if e.to_string().contains("nothing was written")),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), 5);
        assert!(err.hint().is_none(), "{:?}", err.hint());
        let docs: Vec<_> = std::fs::read_dir(tmp.path().join(DECISION_DIR))
            .unwrap()
            .collect();
        assert!(docs.is_empty(), "the decision file was removed again");

        let blocked = tempdir().unwrap();
        std::fs::create_dir_all(blocked.path().join("docs")).unwrap();
        std::fs::write(blocked.path().join(DECISION_DIR), "").unwrap();
        assert!(write_new(&args, blocked.path(), TODAY, None).is_err());
    }

    #[test]
    fn write_new_file_never_replaces_a_file() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("a.md");
        write_new_file(&path, "one").unwrap();
        assert!(write_new_file(&path, "two").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
    }

    #[test]
    fn exec_create_prints_text_or_json() {
        let _config = scratch_config();
        let tmp = tempdir().unwrap();
        let mut args = new_args("Use Postgres", &["MUST: Use it."], &[]);
        args.root = Some(tmp.path().to_path_buf());
        exec_create(&args).unwrap();
        args.api.json = true;
        args.title = None;
        args.title_flag = Some("Use Redis for caching".to_string());
        exec_create(&args).unwrap();
        let docs: Vec<_> = std::fs::read_dir(tmp.path().join(DECISION_DIR))
            .unwrap()
            .collect();
        assert_eq!(docs.len(), 2);
        assert!(exec_create(&new_args("", &[], &[])).is_err());
    }

    fn files_in(dir: &Path) -> usize {
        std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
    }

    /// Signed out, `create` refuses what `adr check` would list as a likely
    /// duplicate, naming the file it looks like, and writes neither the
    /// decision nor its rule file (#1125).
    #[test]
    fn create_refuses_a_likely_duplicate_and_writes_nothing() {
        let tmp = tempdir().unwrap();
        let args = new_args(
            "Use Postgres for storage",
            &["MUST: Store relational data in Postgres."],
            &[],
        );
        let first = write_new(&args, tmp.path(), TODAY, None).unwrap();

        let err = write_new(&args, tmp.path(), TODAY, None).unwrap_err();
        let first_name = first.decision_file.file_name().unwrap().to_string_lossy();
        assert!(
            matches!(&err, ActualError::AdrDuplicate { message, hint }
                if message.contains("nothing was written")
                    && message.contains(&format!("{DECISION_DIR}/{first_name}"))
                    && message.contains("\"Use Postgres for storage\"")
                    && hint.contains("--allow-duplicate")),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), 1);
        assert_eq!(files_in(&tmp.path().join(DECISION_DIR)), 1);
        assert_eq!(files_in(&tmp.path().join(".actual/rules")), 1);

        // A policy alone is enough, as `adr check` reads it.
        let same_policy = new_args(
            "Relational storage",
            &["MUST: Store relational data in Postgres."],
            &[],
        );
        assert!(matches!(
            write_new(&same_policy, tmp.path(), TODAY, None),
            Err(ActualError::AdrDuplicate { .. })
        ));
        assert_eq!(files_in(&tmp.path().join(DECISION_DIR)), 1);
    }

    /// `--allow-duplicate` writes the look-alike signed out, and `adr check`
    /// then lists the pair, as it did before `create` refused it.
    #[test]
    fn create_with_allow_duplicate_writes_a_likely_duplicate() {
        let tmp = tempdir().unwrap();
        let args = new_args(
            "Use Postgres for storage",
            &["MUST: Store relational data in Postgres."],
            &[],
        );
        write_new(&args, tmp.path(), TODAY, None).unwrap();
        let again = AdrCreateArgs {
            allow_duplicate: true,
            ..args
        };
        let written = write_new(&again, tmp.path(), TODAY, None).unwrap();
        assert!(written.decision_file.exists());
        assert_eq!(files_in(&tmp.path().join(DECISION_DIR)), 2);
        assert_eq!(files_in(&tmp.path().join(".actual/rules")), 2);
        let report = block(run_check(&check_args(&[]), tmp.path(), TODAY));
        assert_eq!(report.duplicates.len(), 1, "{:#?}", report.duplicates);
    }

    /// A decision that doesn't look like any other is written as before.
    #[test]
    fn create_writes_a_decision_unlike_the_others() {
        let tmp = tempdir().unwrap();
        write_new(
            &new_args(
                "Use Postgres for storage",
                &["MUST: Store relational data in Postgres."],
                &[],
            ),
            tmp.path(),
            TODAY,
            None,
        )
        .unwrap();
        write_new(
            &new_args(
                "Cache sessions in Redis",
                &["MUST: Keep session state in Redis."],
                &[],
            ),
            tmp.path(),
            TODAY,
            None,
        )
        .unwrap();
        assert_eq!(files_in(&tmp.path().join(DECISION_DIR)), 2);
    }

    /// `adr check` leaves `docs/adr/drafts/` out, so a look-alike there
    /// doesn't stop `create`.
    #[test]
    fn create_writes_a_decision_whose_only_look_alike_is_a_draft() {
        let tmp = tempdir().unwrap();
        let drafts = tmp.path().join(DECISION_DIR).join("drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        std::fs::write(
            drafts.join("0001-use-postgres.md"),
            "# Use Postgres for storage\n\n## Decision\n\nWe store relational data in Postgres.\n",
        )
        .unwrap();
        let written = write_new(
            &new_args(
                "Use Postgres for storage",
                &["MUST: Store relational data in Postgres."],
                &[],
            ),
            tmp.path(),
            TODAY,
            None,
        )
        .unwrap();
        assert!(written.decision_file.exists());
    }

    /// `create` compares with every decision doc `adr check` compares with,
    /// one with no ADR header included.
    #[test]
    fn create_refuses_a_likely_duplicate_of_a_headerless_doc() {
        let tmp = tempdir().unwrap();
        let adr_dir = tmp.path().join(DECISION_DIR);
        std::fs::create_dir_all(&adr_dir).unwrap();
        std::fs::write(
            adr_dir.join("0007-use-postgres.md"),
            "# Use Postgres for storage\n\n## Decision\n\nWe store relational data in Postgres.\n",
        )
        .unwrap();
        let err = write_new(
            &new_args(
                "Use Postgres for storage",
                &["MUST: Store relational data in Postgres."],
                &[],
            ),
            tmp.path(),
            TODAY,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrDuplicate { message, .. }
                if message.contains("docs/adr/0007-use-postgres.md")),
            "{err:?}"
        );
        assert_eq!(files_in(&adr_dir), 1);
    }

    /// The command itself: signed out and signed in with no connected
    /// repository, a second `create` of the same decision is refused, and
    /// `--allow-duplicate` is taken rather than refused as a sign-in flag.
    #[test]
    fn exec_create_refuses_a_duplicate_unless_allowed() {
        let _config = scratch_config();
        let tmp = tempdir().unwrap();
        let mut args = new_args("Use Postgres", &["MUST: Store data in Postgres."], &[]);
        args.root = Some(tmp.path().to_path_buf());
        exec_create(&args).unwrap();
        for create in [exec_create, exec_create_unconnected] {
            assert!(matches!(
                create(&args),
                Err(ActualError::AdrDuplicate { .. })
            ));
        }
        assert_eq!(files_in(&tmp.path().join(DECISION_DIR)), 1);
        args.allow_duplicate = true;
        exec_create(&args).unwrap();
        exec_create_unconnected(&args).unwrap();
        assert_eq!(files_in(&tmp.path().join(DECISION_DIR)), 3);
    }

    #[test]
    fn unconnected_create_refuses_each_flag_only_a_connected_repository_takes() {
        let tmp = tempdir().unwrap();
        let root = Some(tmp.path().to_path_buf());
        let file = AdrCreateArgs {
            file: Some(PathBuf::from("docs/adr/a.md")),
            root: root.clone(),
            ..AdrCreateArgs::default()
        };
        let all = AdrCreateArgs {
            all: true,
            root: root.clone(),
            ..AdrCreateArgs::default()
        };
        let draft = AdrCreateArgs {
            status: Some(SaveStatus::Draft),
            root: root.clone(),
            ..new_args("T", &["MUST: x"], &[])
        };
        for (args, flag) in [
            (file, "`--file`"),
            (all, "`--all`"),
            (draft, "`--status draft`"),
        ] {
            let err = exec_create_unconnected(&args).unwrap_err();
            assert!(
                matches!(&err, ActualError::AdrPathway(m)
                    if m.starts_with(flag) && !m.contains("actual login")),
                "{err:?}"
            );
            assert_eq!(err.exit_code(), 2);
        }
        // Nothing was written.
        assert!(!tmp.path().join(DECISION_DIR).exists());
        // `--status accepted` is what a file under docs/adr/ is anyway.
        let accepted = AdrCreateArgs {
            status: Some(SaveStatus::Accepted),
            ..new_args("T", &["MUST: x"], &[])
        };
        refuse_unconnected_flags(&accepted).unwrap();
    }

    #[test]
    fn signed_out_create_refuses_each_flag_only_actual_ai_takes() {
        let file = AdrCreateArgs {
            file: Some(PathBuf::from("docs/adr/a.md")),
            ..AdrCreateArgs::default()
        };
        let repo = AdrCreateArgs {
            repo: Some("web".to_string()),
            ..new_args("T", &["MUST: x"], &[])
        };
        let tmp = tempdir().unwrap();
        let all = AdrCreateArgs {
            all: true,
            root: Some(tmp.path().to_path_buf()),
            ..AdrCreateArgs::default()
        };
        for (args, flag) in [(file, "`--file`"), (all, "`--all`"), (repo, "`--repo`")] {
            let err = exec_create(&args).unwrap_err();
            assert!(
                matches!(&err, ActualError::AdrPathway(m) if m.starts_with(flag) && m.contains("actual login")),
                "{err:?}"
            );
            assert_eq!(err.exit_code(), 2);
        }
        // Refused before anything is written.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    /// The status a signed-out `create` writes: the `--status` given, by a
    /// person or an agent alike; without one, accepted, or a draft when a
    /// coding agent runs it. A draft gets no rule file.
    #[test]
    fn signed_out_create_writes_the_status_asked_and_drafts_for_an_agent() {
        for (status, agent, expected) in [
            (None, None, SaveStatus::Accepted),
            (None, Some("claude-code"), SaveStatus::Draft),
            (Some(SaveStatus::Draft), None, SaveStatus::Draft),
            (Some(SaveStatus::Draft), Some("codex"), SaveStatus::Draft),
            (Some(SaveStatus::Accepted), None, SaveStatus::Accepted),
            (
                Some(SaveStatus::Accepted),
                Some("cursor"),
                SaveStatus::Accepted,
            ),
        ] {
            let tmp = tempdir().unwrap();
            let args = AdrCreateArgs {
                status,
                ..new_args(
                    "Use Redis for sessions",
                    &["MUST: Store sessions in Redis."],
                    &[],
                )
            };
            let mut creation = Creation::local();
            let written =
                write_new_noting(&args, tmp.path(), TODAY, None, agent, &mut creation).unwrap();
            let case = format!("{status:?} under {agent:?}");
            assert_eq!(written.status, expected, "{case}");
            assert_eq!(creation.status, expected.as_str(), "{case}");
            let governs = expected == SaveStatus::Accepted;
            assert_eq!(written.rule_file.is_some(), governs, "{case}");
            assert_eq!(
                files_in(&tmp.path().join(".actual/rules")),
                usize::from(governs),
                "{case}"
            );
            let rendered = render_written(&written);
            assert_eq!(
                rendered.contains("It is a draft"),
                !governs,
                "{case}: {rendered}"
            );
        }
    }

    /// `create` reads the agent from the environment: under Claude Code's
    /// variable it saves a draft, and an explicit `--status accepted` runs as
    /// asked, since whether an agent may run it is its permission prompt's to
    /// decide.
    #[test]
    fn create_in_a_coding_agents_shell_drafts_unless_told_otherwise() {
        let _config = scratch_config();
        let _agent = EnvGuard::set("CLAUDECODE", "1");
        assert_eq!(super::super::coding_agent(), Some("claude-code"));
        let drafted = tempdir().unwrap();
        let mut args = new_args(
            "Use Redis for sessions",
            &["MUST: Store sessions in Redis."],
            &[],
        );
        args.root = Some(drafted.path().to_path_buf());
        exec_create(&args).unwrap();
        assert_eq!(files_in(&drafted.path().join(DECISION_DIR)), 1);
        assert_eq!(files_in(&drafted.path().join(".actual/rules")), 0);

        let accepted = tempdir().unwrap();
        args.root = Some(accepted.path().to_path_buf());
        args.status = Some(SaveStatus::Accepted);
        exec_create(&args).unwrap();
        assert_eq!(files_in(&accepted.path().join(".actual/rules")), 1);
    }

    /// A repository with a good pair, a decision file that fails the check,
    /// a README with no header and an unreadable file.
    fn mixed_repository(root: &Path) -> PathBuf {
        let good = write_new(
            &new_args(
                "Use Postgres for storage",
                &["MUST: Store relational data in Postgres."],
                &[],
            ),
            root,
            TODAY,
            None,
        )
        .unwrap();
        let bad = root.join(DECISION_DIR).join("bad.md");
        std::fs::write(
            &bad,
            "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: bad-1\n    status: draft\n---\n\n# Bad\n\n## Context\n\n- Why.\n",
        )
        .unwrap();
        std::fs::write(root.join(DECISION_DIR).join("README.md"), "# Decisions\n").unwrap();
        std::fs::write(root.join(DECISION_DIR).join("binary.md"), [0xff, 0xfe]).unwrap();
        good.decision_file
    }

    #[test]
    fn check_reports_each_file_and_what_it_skipped() {
        let tmp = tempdir().unwrap();
        mixed_repository(tmp.path());
        let report = block(run_check(&check_args(&[]), tmp.path(), TODAY));
        assert_eq!(report.files.len(), 3, "{:#?}", report.files);
        assert_eq!(report.failed(), 2);
        let bad = report
            .files
            .iter()
            .find(|f| f.path.ends_with("bad.md"))
            .unwrap();
        assert_eq!(bad.adr_id.as_deref(), Some("bad-1"));
        assert!(!bad.problems.is_empty());
        assert_eq!(report.skipped, [format!("{DECISION_DIR}/README.md")]);
        assert_eq!(
            report.cloud.note.as_deref(),
            Some("Skipped with --no-cloud.")
        );

        let text = render_report(&report);
        assert!(text.contains("Checked 3 decision files"), "{text}");
        assert!(
            text.contains("Not checked: 1 file under docs/adr/"),
            "{text}"
        );
        assert!(text.contains("Skipped with --no-cloud."));
    }

    #[test]
    fn check_of_named_files_reads_only_those() {
        let tmp = tempdir().unwrap();
        let good = mixed_repository(tmp.path());
        let missing = tmp.path().join("missing.md");
        let report = block(run_check(
            &check_args(&[good.clone(), missing]),
            tmp.path(),
            TODAY,
        ));
        assert_eq!(report.files.len(), 2);
        assert!(report.files[0].ok);
        assert!(!report.files[1].ok);
        assert!(report.skipped.is_empty());
        let text = render_report(&report);
        assert!(text.contains("Checked 2 decision files"), "{text}");
    }

    #[test]
    fn check_lists_each_local_duplicate_pair_once() {
        let tmp = tempdir().unwrap();
        for _ in 0..2 {
            write_new(
                &AdrCreateArgs {
                    allow_duplicate: true,
                    ..new_args(
                        "Use Postgres for storage",
                        &["MUST: Store relational data in Postgres."],
                        &[],
                    )
                },
                tmp.path(),
                TODAY,
                None,
            )
            .unwrap();
        }
        let report = block(run_check(&check_args(&[]), tmp.path(), TODAY));
        assert_eq!(report.duplicates.len(), 1, "{:#?}", report.duplicates);
        assert!(report.duplicates[0].other_file.is_some());
        let text = render_report(&report);
        assert!(text.contains("Likely duplicates"), "{text}");
        assert!(text.contains(" and docs/adr/"), "{text}");
    }

    #[test]
    fn check_warns_of_repeated_policies_and_policies_that_state_no_requirement() {
        let _config = scratch_config();
        let tmp = tempdir().unwrap();
        let new = write_new(
            &new_args(
                "Keep I/O in activities",
                &[
                    "MUST: Do network and file I/O inside activities.",
                    "MUST: All Python modules under backend/src/python/activities/",
                    "MUST: Do network and file I/O inside activities.",
                ],
                &[],
            ),
            tmp.path(),
            TODAY,
            None,
        )
        .unwrap();

        let report = block(run_check(
            &check_args(std::slice::from_ref(&new.decision_file)),
            tmp.path(),
            TODAY,
        ));
        // The server saves both, so the file still passes.
        assert!(report.files[0].ok, "{:#?}", report.files);
        assert_eq!(report.files[0].warnings.len(), 2, "{:#?}", report.files);
        assert!(report.files[0].warnings[0].starts_with("Policy 2 states no requirement"));
        assert_eq!(
            report.files[0].warnings[1],
            "Policy 3 repeats policy 1; remove one of them."
        );
        let text = render_report(&report);
        assert!(text.contains("Policy 3 repeats policy 1"), "{text}");
    }

    #[test]
    fn check_compares_with_every_other_decision_doc_headerless_ones_included() {
        let _config = scratch_config();
        let tmp = tempdir().unwrap();
        let adr_dir = tmp.path().join(DECISION_DIR);
        std::fs::create_dir_all(&adr_dir).unwrap();
        // An ADR written elsewhere, with no ADR header: discover reads it.
        std::fs::write(
            adr_dir.join("0007-use-postgres.md"),
            "# Use Postgres for storage\n\n## Decision\n\nWe store relational data in Postgres.\n",
        )
        .unwrap();
        let new = write_new(
            &AdrCreateArgs {
                allow_duplicate: true,
                ..new_args(
                    "Use Postgres for storage",
                    &["MUST: Store relational data in Postgres."],
                    &[],
                )
            },
            tmp.path(),
            TODAY,
            None,
        )
        .unwrap();

        // Every file, and the new file alone (as adr-draft checks it): both
        // find the headerless doc, as discover does.
        for files in [vec![], vec![new.decision_file.clone()]] {
            let report = block(run_check(&check_args(&files), tmp.path(), TODAY));
            assert_eq!(report.duplicates.len(), 1, "{:#?}", report.duplicates);
            assert_eq!(
                report.duplicates[0].other_file.as_deref(),
                Some("docs/adr/0007-use-postgres.md")
            );
        }
        let entries = discovery::discover(tmp.path());
        assert!(entries
            .iter()
            .any(|e| e.state == discovery::State::PossibleDuplicate));

        // A file named alone is compared with the headed files it wasn't
        // given too, and never with itself.
        let other = write_new(
            &AdrCreateArgs {
                allow_duplicate: true,
                ..new_args(
                    "Use Postgres for storage",
                    &["MUST: Store relational data in Postgres."],
                    &[],
                )
            },
            tmp.path(),
            TODAY,
            None,
        )
        .unwrap();
        let report = block(run_check(
            &check_args(std::slice::from_ref(&other.decision_file)),
            tmp.path(),
            TODAY,
        ));
        let others: Vec<_> = report
            .duplicates
            .iter()
            .filter_map(|d| d.other_file.clone())
            .collect();
        assert_eq!(others.len(), 2, "{others:?}");
        let own = discovery::relative(tmp.path(), &other.decision_file);
        assert!(!others.contains(&own), "{others:?}");
    }

    #[test]
    fn check_of_an_empty_repository_passes() {
        let _config = scratch_config();
        let tmp = tempdir().unwrap();
        let mut args = check_args(&[]);
        args.root = Some(tmp.path().to_path_buf());
        exec_check(&args).unwrap();
        args.api.json = true;
        exec_check(&args).unwrap();
        let report = block(run_check(&args, tmp.path(), TODAY));
        assert_eq!(
            render_report(&report).lines().next(),
            Some("No decision files to check under docs/adr/.")
        );
    }

    #[test]
    fn exec_check_fails_when_a_file_fails() {
        let _config = scratch_config();
        let tmp = tempdir().unwrap();
        mixed_repository(tmp.path());
        let mut args = check_args(&[]);
        args.root = Some(tmp.path().to_path_buf());
        let err = exec_check(&args).err();
        assert!(
            matches!(&err, Some(ActualError::AdrCheckFailed(message)) if message == "2 of 3 decision files failed the check"),
            "{err:?}"
        );
    }

    #[test]
    fn check_compares_with_cloud_decisions_but_not_a_files_own() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let written = write_new(
            &new_args(
                "Use Postgres for storage",
                &["MUST: Store relational data in Postgres."],
                &[],
            ),
            tmp.path(),
            TODAY,
            None,
        )
        .unwrap();
        let decision = |id: &str, title: &str, status: &str| {
            format!(
                r#"{{"id":"{id}","title":"{title}","status":"{status}","policyRules":[{{"id":"r","adrId":"{id}","level":"MUST","statement":"Store relational data in Postgres."}}]}}"#
            )
        };
        let mut server = mockito::Server::new();
        let list = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded("repository_id".into(), REPO.into()))
            .with_status(200)
            .with_body(format!(
                r#"{{"adrs":[{},{},{}],"suggestions":[]}}"#,
                decision(&written.adr_id, "Use Postgres for storage", "accepted"),
                decision("cloud-2", "Postgres for storage", "draft"),
                decision("cloud-3", "Use Postgres for storage", "deleted"),
            ))
            .create();
        let mut args = check_args(&[]);
        args.no_cloud = false;
        args.repo = Some(REPO.to_string());
        args.api = api(&server);
        let report = block(run_check(&args, tmp.path(), TODAY));
        list.assert();
        assert!(report.cloud.compared);
        // The archived cloud-3 isn't compared, so it isn't counted.
        assert_eq!(report.cloud.decisions, 2);
        let others: Vec<_> = report
            .duplicates
            .iter()
            .filter_map(|d| d.other_decision.as_deref())
            .collect();
        assert_eq!(others, ["cloud-2"]);
        let text = render_report(&report);
        assert!(text.contains("decision cloud-2 in Actual AI"), "{text}");
        assert!(
            text.contains(&format!("Compared with 2 decisions in {REPO}.")),
            "{text}"
        );
    }

    #[test]
    fn check_compares_with_the_organization_when_no_repository_is_known() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let mut server = mockito::Server::new();
        let org = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(r#"{"adrs":[{"id":"c1","title":"T","status":"accepted"}],"suggestions":[]}"#)
            .create();
        let mut args = check_args(&[]);
        args.no_cloud = false;
        args.api = api(&server);
        let report = block(run_check(&args, tmp.path(), TODAY));
        org.assert();
        assert!(report.cloud.compared);
        assert_eq!(
            report.cloud.scope.as_deref(),
            Some("the whole organization")
        );
        let text = render_report(&report);
        assert!(
            text.contains("Compared with 1 decision in the whole organization."),
            "{text}"
        );
        assert!(text.contains("isn't in Actual AI yet"), "{text}");
    }

    #[test]
    fn check_notes_why_it_skipped_the_cloud() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let mut args = check_args(&[]);
        args.no_cloud = false;

        // Signed out.
        let empty = tempdir().unwrap();
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", empty.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let report = block(run_check(&args, tmp.path(), TODAY));
        assert!(report.cloud.note.unwrap().contains("Not signed in"));
        drop(g2);

        // A credentials file that can't be read.
        let broken = tempdir().unwrap();
        let _g3 = EnvGuard::set("ACTUAL_CONFIG_DIR", broken.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let creds = crate::auth::store::credentials_path().unwrap();
        std::fs::create_dir_all(creds.parent().unwrap()).unwrap();
        std::fs::write(&creds, "not json").unwrap();
        let report = block(run_check(&args, tmp.path(), TODAY));
        assert!(report
            .cloud
            .note
            .unwrap()
            .starts_with("Couldn't read your decisions"));
    }

    #[test]
    fn check_notes_a_repository_or_list_it_could_not_read() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        git_repo(
            tmp.path(),
            Some("git@github.com:actual-software/actual-cli.git"),
        );
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(500)
            .create();
        let mut args = check_args(&[]);
        args.no_cloud = false;
        args.api = api(&server);
        let report = block(run_check(&args, tmp.path(), TODAY));
        assert!(!report.cloud.compared);
        assert!(report.cloud.note.unwrap().contains("HTTP 500"));

        args.repo = Some("not-connected".to_string());
        let report = block(run_check(&args, tmp.path(), TODAY));
        assert!(report
            .cloud
            .note
            .unwrap()
            .contains("No connected repository"));
    }

    #[test]
    fn render_report_uses_singular_counts() {
        let report = CheckReport {
            files: vec![FileResult {
                path: "docs/adr/a.md".to_string(),
                adr_id: None,
                title: None,
                ok: true,
                problems: Vec::new(),
                warnings: vec!["No title".to_string()],
            }],
            duplicates: Vec::new(),
            skipped: vec!["a".to_string(), "b".to_string()],
            cloud: CloudComparison {
                compared: true,
                scope: Some("o/r".to_string()),
                decisions: 1,
                note: None,
            },
        };
        let text = render_report(&report);
        assert!(text.contains("Checked 1 decision file\n"), "{text}");
        assert!(text.contains("warning: No title"), "{text}");
        assert!(text.contains("2 files under"), "{text}");
        assert!(text.contains("Compared with 1 decision in o/r."), "{text}");
    }

    /// A check run, end to end, sends one event counting what it found, and
    /// none of the files' paths, titles or text.
    #[cfg(feature = "telemetry")]
    #[test]
    fn check_sends_one_event_with_counts_and_no_content() {
        use super::super::telemetry::tests::{own, sending_to_a_file};
        use crate::cli::commands::brief_telemetry::tests::take_captured;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let _telemetry = sending_to_a_file(home.path());
        let tmp = tempdir().unwrap();
        mixed_repository(tmp.path());
        for _ in 0..2 {
            write_new(
                &AdrCreateArgs {
                    allow_duplicate: true,
                    ..new_args("Zeta title", &["MUST: Zeta policy."], &["zeta/**"])
                },
                tmp.path(),
                TODAY,
                None,
            )
            .unwrap();
        }
        let mut args = check_args(&[]);
        args.root = Some(tmp.path().to_path_buf());

        assert!(exec_check(&args).is_err());

        let records = take_captured();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0]["eventName"],
            crate::telemetry::otlp::ADR_DISCOVERED
        );
        assert_eq!(
            serde_json::Value::Object(own(&records[0])),
            serde_json::json!({
                "actual.adr.check.files": 5,
                "actual.adr.check.failed_files": 2,
                "actual.adr.check.duplicates": 1,
                "actual.adr.command.outcome": "failed",
                "actual.adr.command.exit_code": 1,
                "actual.adr.command.stdin_is_terminal": super::super::interactive(),
            })
        );
        let sent = records[0].to_string().to_lowercase();
        for content in ["zeta", "postgres", "docs/adr", "bad.md"] {
            assert!(!sent.contains(content), "{content} in {sent}");
        }
    }

    /// A signed-out `adr create` run sends one event saying it wrote locally
    /// from flags, with the status and policy count, and none of the
    /// decision's text or paths. A run the save rules refuse says so, and a
    /// flag only a sign-in takes is refused before the run, which sends none.
    #[cfg(feature = "telemetry")]
    #[test]
    fn create_sends_one_local_event_with_counts_and_no_content() {
        use super::super::telemetry::tests::{own, sending_to_a_file};
        use crate::cli::commands::brief_telemetry::tests::take_captured;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let _telemetry = sending_to_a_file(home.path());
        let tmp = tempdir().unwrap();
        let mut args = new_args(
            "Zeta title",
            &["MUST: Zeta policy.", "SHOULD: Zeta second."],
            &["zeta/**"],
        );
        args.root = Some(tmp.path().to_path_buf());
        args.status = Some(SaveStatus::Accepted);

        exec_create(&args).unwrap();
        args.title = None;
        assert!(exec_create(&args).is_err());
        args.file = Some(PathBuf::from("docs/adr/zeta.md"));
        assert!(matches!(
            exec_create(&args),
            Err(ActualError::AdrPathway(_))
        ));

        let records = take_captured();
        assert_eq!(records.len(), 2);
        for (record, outcome, code) in [(&records[0], "succeeded", 0), (&records[1], "invalid", 1)]
        {
            assert_eq!(record["eventName"], crate::telemetry::otlp::ADR_CREATED);
            assert_eq!(
                serde_json::Value::Object(own(record)),
                serde_json::json!({
                    "actual.adr.create.target": "local",
                    "actual.adr.create.source": "flags",
                    "actual.adr.create.status": "accepted",
                    "actual.adr.create.policies": 2,
                    "actual.adr.create.partial": false,
                    "actual.adr.decision_id": "",
                    "actual.adr.command.outcome": outcome,
                    "actual.adr.command.exit_code": code,
                    "actual.adr.command.stdin_is_terminal": super::super::interactive(),
                })
            );
            let sent = record.to_string().to_lowercase();
            for content in ["zeta", "relational", "ana", "docs/adr"] {
                assert!(!sent.contains(content), "{content} in {sent}");
            }
        }
    }

    #[test]
    fn render_applied_lists_each_change_and_warns_about_a_rule_file_it_could_not_update() {
        let applied = Applied {
            written: vec![".actual/rules/a.md".to_string()],
            problems: vec!["disk full".to_string()],
            ..Applied::default()
        };
        let text = render_applied(&applied);
        assert!(
            text.contains("  Wrote rule file .actual/rules/a.md\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "Couldn't update a rule file (disk full); `actual adr refresh` tries again."
            ),
            "{text}"
        );
        assert!(!text.contains("refresh record"), "{text}");
        let unrecorded = Applied {
            record_problem: Some("Couldn't save the refresh record (x).".to_string()),
            ..Applied::default()
        };
        assert_eq!(
            render_applied(&unrecorded),
            "warning: Couldn't save the refresh record (x).\n"
        );
    }
}
