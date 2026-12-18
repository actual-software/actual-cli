//! `actual adr create --all`: a person's way to send every decision file
//! under `docs/adr/` that Actual AI doesn't hold yet, such as the files a
//! repository already kept when it was first signed in.
//!
//! A file is sent when it carries an ADR header and passes `actual adr
//! check`, and nothing under `docs/adr/drafts/` ever is. A file whose id, in
//! its header or its name, is one of the repository's decisions is skipped
//! and listed, and so is one whose status doesn't govern and one that looks
//! like a decision already there. Each save names the file's path, so a
//! second save of one file, from any checkout, returns the decision the
//! first made, and a draft takes the new text. A draft, proposed, pending,
//! review, open or wip file becomes a cloud draft and keeps its name. An
//! accepted file is accepted at once and renamed to the decision's own
//! names, from a terminal or an agent's shell alike; one whose publish
//! fails stays a draft that the next run sends again and accepts.
//!
//! A run reads the repository's decisions once, then takes the files in path
//! order. It stops at the first save whose outcome is unknown, and at the
//! first error that isn't about the file being saved. [`super::record`] keeps
//! what each file last did, and [`unsent_paths`] tells the signed-in refresh
//! which files a run would send.

use std::fmt::Write as _;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use uuid::Uuid;

use super::cloud::{decisions, finish_file_save, CreateOutcome};
use super::record::{self, Entry, Key, Outcome, Record};
use super::{json_text, pick_repo, runtime, session, today, Repo, RepoPick, Session};
use crate::adr::context_file::{self, ContextFile};
use crate::adr::files::{self, DecisionFile, DECISION_DIR};
use crate::adr::overlap::{find_overlaps, ExistingDecision};
use crate::adr::refresh::in_drafts;
use crate::adr::save_check::check_markdown;
use crate::api::adr_types::{Decision, ImportRequest, ImportResponse, SaveStatus};
use crate::cli::args::{AdrApiOptions, AdrCreateArgs};
use crate::cli::commands::sync::resolve_cwd;
use crate::cli::ui::theme;
use crate::error::{sanitize_server_text, ActualError};

/// A file saved, with what `create --file` reports for it.
#[derive(Debug, Serialize)]
struct Saved {
    file: String,
    /// The file's path was saved before, so this is that save's decision.
    #[serde(skip_serializing_if = "is_false")]
    already_saved: bool,
    #[serde(flatten)]
    outcome: CreateOutcome,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// A file the run left alone or couldn't save, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FileNote {
    file: String,
    reason: String,
}

/// What a `create --all` run did, for `--json`.
#[derive(Debug, Default, Serialize)]
struct BatchReport {
    /// The connected repository the files went to, once one was chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_unique_id: Option<String>,
    #[serde(skip)]
    repo_label: String,
    /// Decision files found under `docs/adr/`, unreadable ones included and
    /// `docs/adr/drafts/` left out.
    files: usize,
    saved: Vec<Saved>,
    skipped: Vec<FileNote>,
    not_saved: Vec<FileNote>,
    /// The file the run stopped at, and why; `not_sent` lists the files
    /// after it.
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped: Option<FileNote>,
    not_sent: Vec<String>,
    /// Markdown under `docs/adr/` with no ADR header, which `create` can't
    /// send.
    other_files: Vec<String>,
    /// Why the run's record wasn't kept, when an entry couldn't be saved.
    #[serde(skip_serializing_if = "Option::is_none")]
    record_problem: Option<String>,
}

pub(super) fn exec_create_all(args: &AdrCreateArgs) -> Result<(), ActualError> {
    let run = Run {
        allow_duplicate: args.allow_duplicate,
    };
    let target = Target {
        repo: args.repo.as_deref(),
        api: &args.api,
    };
    let root = args.root.clone().unwrap_or_else(resolve_cwd);
    let mut progress = std::io::stderr();
    let (report, stop) =
        runtime()?.block_on(run_publish(&target, &root, run, &today(), &mut progress))?;
    if args.api.json {
        println!("{}", json_text(&report));
    } else {
        print!("{}", render(&report));
    }
    finish(&report, stop)
}

/// Send the decision files under `root/docs/adr/` that Actual AI doesn't
/// have yet to the checkout's repository, as `create --all` does, without
/// printing, and return how many were saved.
pub(crate) fn upload_decisions(root: &Path, api: &AdrApiOptions) -> Result<usize, ActualError> {
    let run = Run {
        allow_duplicate: false,
    };
    let target = Target { repo: None, api };
    let (report, stop) = runtime()?.block_on(run_publish(
        &target,
        root,
        run,
        &today(),
        &mut std::io::sink(),
    ))?;
    match stop {
        Some(e) => Err(e),
        None => Ok(report.saved.len()),
    }
}

/// The run's outcome: the error that stopped it, else a failure when a file
/// wasn't saved.
fn finish(report: &BatchReport, stop: Option<ActualError>) -> Result<(), ActualError> {
    match stop {
        Some(e) => Err(e),
        None if report.not_saved.is_empty() => Ok(()),
        None => Err(ActualError::AdrCheckFailed(format!(
            "{} of {} decision files weren't saved",
            report.not_saved.len(),
            report.files
        ))),
    }
}

/// How a run treats its files.
#[derive(Debug, Clone, Copy)]
struct Run {
    allow_duplicate: bool,
}

/// The repository flag and API options a run calls Actual AI with.
struct Target<'a> {
    repo: Option<&'a str>,
    api: &'a AdrApiOptions,
}

/// Why a file isn't sent.
enum Unsent {
    Skip(String),
    NotSaved(String),
}

/// A file to send: its path as the repository names it, the file, and its
/// whole text, which the record keeps a hash of.
struct Pending<'a> {
    name: String,
    file: &'a DecisionFile,
    text: String,
}

/// The repository's decisions as they were read, and the ones a file can
/// look like: every one that isn't archived.
struct Known {
    existing: Vec<Decision>,
    comparable: Vec<ExistingDecision>,
}

impl Known {
    fn new(existing: Vec<Decision>) -> Self {
        let comparable = existing
            .iter()
            .filter(|decision| decision.state != "archived")
            .map(|decision| ExistingDecision {
                id: decision.id.clone(),
                title: decision.title.clone(),
                policies: decision
                    .policies
                    .iter()
                    .map(|p| p.statement.clone())
                    .collect(),
            })
            .collect();
        Self {
            existing,
            comparable,
        }
    }

    /// The decision `id` names, when the read holds one that is no draft.
    fn owned(&self, id: &str) -> Option<&Decision> {
        self.existing
            .iter()
            .find(|decision| decision.id == id && decision.state != "draft")
    }
}

/// Where a run sends: the signed-in session, the repository, and the
/// repository's decisions as they were read once at the start.
struct Cloud {
    session: Session,
    repo: Repo,
    known: Known,
}

/// The run's record and where it is saved. A run with no repository to name
/// the record by keeps none.
struct Book {
    place: Option<(PathBuf, Key)>,
    record: Record,
    /// Whether an entry couldn't be saved.
    unsaved: bool,
}

impl Book {
    /// The record `dir` keeps for organization `org_id` and `repo`; an empty
    /// one, saved nowhere, without both.
    fn at(dir: Option<PathBuf>, org_id: &str, repo: Option<String>) -> Self {
        let place = dir.zip(repo.map(|repo| Key {
            org_id: org_id.to_string(),
            repo,
        }));
        let record = place
            .as_ref()
            .map(|(dir, key)| record::load(dir, key))
            .unwrap_or_default();
        Self {
            place,
            record,
            unsaved: false,
        }
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        self.record.files.get(name)
    }

    /// The decision `name` was saved as, which is never its own duplicate.
    fn own_id(&self, name: &str) -> Option<String> {
        self.entry(name).and_then(|entry| entry.adr_id.clone())
    }

    fn note(&mut self, name: &str, entry: Entry) {
        if let Some((dir, key)) = &self.place {
            self.unsaved |= !record::save(dir, key, name, entry.clone());
        }
        self.record.files.insert(name.to_string(), entry);
    }
}

/// The files under `root/docs/adr/` the next `create --all` would send, as
/// the repository names them and in path order, judged with no request
/// against `decisions`, the repository's decisions as the caller read them.
/// A file is listed when it passes `create --all`'s own test of a file, its
/// record doesn't show this text as sent already (a skip's reason can lapse,
/// so a skipped file is weighed again), and the decision it was saved as, if
/// any, is a draft in `decisions` or missing from it. The record is the one
/// for organization `org_id` and the repository `repo_id`, under
/// `record_dir`, or [`record::dir`] when that is `None`.
pub(super) fn unsent_paths(
    root: &Path,
    decisions: &[Decision],
    org_id: &str,
    repo_id: &str,
    today: &str,
    record_dir: Option<&Path>,
) -> Vec<String> {
    let dir = record_dir.map(Path::to_path_buf).or_else(record::dir);
    let book = Book::at(dir, org_id, Some(repo_id.to_string()));
    let known = Known::new(decisions.to_vec());
    let mut paths = Vec::new();
    for file in files::discover(root).decisions {
        let name = source_path(root, &file.path);
        if in_drafts(Path::new(&name)) {
            continue;
        }
        let text = std::fs::read_to_string(&file.path).unwrap_or_default();
        let entry = book.entry(&name);
        let own = entry.and_then(|entry| entry.adr_id.as_deref());
        let held = entry.is_some_and(|entry| entry.sent(&text))
            || own.is_some_and(|id| known.owned(id).is_some());
        let resend = entry.is_some_and(Entry::unconfirmed);
        if !held && plan(&file, &known, own, resend, today).is_ok() {
            paths.push(name);
        }
    }
    paths
}

/// Send the decision files under `root/docs/adr/` that the run takes,
/// writing a progress line per file. Returns the report and the error that
/// stopped the run partway, if one did; an error before the first file comes
/// back on its own.
async fn run_publish(
    target: &Target<'_>,
    root: &Path,
    run: Run,
    today: &str,
    progress: &mut dyn Write,
) -> Result<(BatchReport, Option<ActualError>), ActualError> {
    let found = files::discover(root);
    let outside_drafts = |path: &Path| !in_drafts(Path::new(&source_path(root, path)));
    let candidates: Vec<&DecisionFile> = found
        .decisions
        .iter()
        .filter(|file| outside_drafts(&file.path))
        .collect();
    let unreadable: Vec<FileNote> = found
        .unreadable
        .iter()
        .filter(|(path, _)| outside_drafts(path))
        .map(|(path, reason)| FileNote {
            file: source_path(root, path),
            reason: reason.clone(),
        })
        .collect();
    let mut report = BatchReport {
        files: candidates.len() + unreadable.len(),
        not_saved: unreadable,
        other_files: found
            .skipped
            .iter()
            .filter(|path| outside_drafts(path))
            .map(|path| source_path(root, path))
            .collect(),
        ..BatchReport::default()
    };
    if candidates.is_empty() {
        return Ok((report, None));
    }

    let cloud = open_cloud(target, root).await?;
    // The record is the repository's, by its id, so a checkout that moves
    // to another repository (`actual repo add --separate`) sends there too.
    let book = Book::at(
        record::dir(),
        &cloud.session.org_id,
        Some(cloud.repo.id.clone()),
    );
    let pending: Vec<Pending<'_>> = candidates
        .into_iter()
        .filter_map(|file| {
            let name = source_path(root, &file.path);
            let text = std::fs::read_to_string(&file.path).ok()?;
            Some(Pending { name, file, text })
        })
        .collect();

    report.repo_unique_id = Some(cloud.repo.id.clone());
    report.repo_label = cloud.repo.label.clone();
    let mut publishing = Publishing {
        run,
        root,
        today,
        progress,
        cloud,
        book,
        report,
    };
    let total = pending.len();
    for (index, item) in pending.iter().enumerate() {
        let step = format!("[{}/{total}] {}", index + 1, item.name);
        if let Err(e) = publishing.send(&step, item).await {
            let rest = pending[index + 1..]
                .iter()
                .map(|item| item.name.clone())
                .collect();
            return Ok(publishing.stop(item.name.clone(), e, rest));
        }
    }
    Ok(publishing.finished(None))
}

/// A run past its sign-in, with the repository's decisions read.
struct Publishing<'a> {
    run: Run,
    root: &'a Path,
    today: &'a str,
    progress: &'a mut dyn Write,
    cloud: Cloud,
    book: Book,
    report: BatchReport,
}

impl Publishing<'_> {
    /// Send one file, or list why not. An error stops the run.
    async fn send(&mut self, step: &str, item: &Pending<'_>) -> Result<(), ActualError> {
        if let Some(id) = self.unchanged_draft(item) {
            // The draft holds this text already, and a person may have edited
            // it in Actual AI since, so the file stays where it is.
            let reason = format!(
                "unchanged since it was saved as draft {}",
                sanitize_server_text(&id)
            );
            let _ = writeln!(self.progress, "{step}: skipped, {reason}");
            self.report.skipped.push(FileNote {
                file: item.name.clone(),
                reason,
            });
            return Ok(());
        }
        let own = self.book.own_id(&item.name);
        let resend = self.book.entry(&item.name).is_some_and(Entry::unconfirmed);
        let planned = plan(
            item.file,
            &self.cloud.known,
            own.as_deref(),
            self.run.allow_duplicate || resend,
            self.today,
        );
        let (doc, status) = match planned {
            Ok(planned) => planned,
            Err(Unsent::Skip(reason)) => {
                self.skip(step, item, reason, Outcome::Skipped, own.as_deref());
                return Ok(());
            }
            Err(Unsent::NotSaved(reason)) => {
                self.not_saved(step, item, reason, own.as_deref());
                return Ok(());
            }
        };
        let imported = match import(&self.cloud, &item.name, &item.file.body).await {
            Ok(imported) => imported,
            Err(e) => {
                if matches!(e, ActualError::AdrCreateUnconfirmed { .. }) {
                    let entry = Entry::new(&item.text, Outcome::Unconfirmed, own.as_deref());
                    self.book.note(&item.name, entry);
                }
                let reason = self.refused(step, e)?;
                self.not_saved(step, item, reason, own.as_deref());
                return Ok(());
            }
        };
        if let Some(found) = no_longer_draft(&self.cloud.known, &imported) {
            // The path's decision is no draft, so Actual AI owns it and the
            // file's text stays out of it.
            let (reason, outcome) = (already(found), owned(found));
            self.skip(step, item, reason, outcome, Some(&imported.adr_id));
            return Ok(());
        }
        // Noted before the scope and publish steps, so the next run sends a
        // file cut off during them again, knowing its draft as its own.
        self.book.note(
            &item.name,
            Entry::new(&item.text, Outcome::Unconfirmed, Some(&imported.adr_id)),
        );
        let outcome = finish_file_save(
            &self.cloud.session,
            &self.cloud.repo,
            self.root,
            item.file,
            &doc,
            status,
            &imported.adr_id,
        )
        .await;
        let _ = writeln!(self.progress, "{step}: {}", saved_text(&outcome));
        let recorded = match (
            status,
            outcome.created.status == SaveStatus::Accepted.as_str(),
        ) {
            (_, true) => Outcome::Accepted,
            // Its publish failed: the next run sends it again.
            (SaveStatus::Accepted, false) => Outcome::Unconfirmed,
            (SaveStatus::Draft, false) => Outcome::Draft,
        };
        self.book.note(
            &item.name,
            Entry::new(&item.text, recorded, Some(&imported.adr_id)),
        );
        self.cloud.known.comparable.push(ExistingDecision {
            id: imported.adr_id.clone(),
            title: doc.title.clone(),
            policies: statements(&doc),
        });
        self.report.saved.push(Saved {
            file: item.name.clone(),
            already_saved: imported.already_saved,
            outcome,
        });
        Ok(())
    }

    /// The draft `item` was saved as, when the record shows its current text
    /// went up and the read at the start shows that decision as a draft or
    /// not at all.
    fn unchanged_draft(&self, item: &Pending<'_>) -> Option<String> {
        let entry = self.book.entry(&item.name)?;
        let id = entry.adr_id.as_deref()?;
        (entry.outcome == Outcome::Draft
            && entry.sent(&item.text)
            && self.cloud.known.owned(id).is_none())
        .then(|| id.to_string())
    }

    /// The reason Actual AI refused a file, so the run goes on to the next;
    /// any other error stops the run at `step`, with a progress line.
    fn refused(&mut self, step: &str, e: ActualError) -> Result<String, ActualError> {
        match e {
            ActualError::AdrInvalid { reasons } => {
                Ok(format!("Actual AI refused it: {}", reasons.join("; ")))
            }
            e => {
                let _ = writeln!(self.progress, "{step}: stopped, {e}");
                Err(e)
            }
        }
    }

    fn skip(
        &mut self,
        step: &str,
        item: &Pending<'_>,
        reason: String,
        outcome: Outcome,
        adr_id: Option<&str>,
    ) {
        let _ = writeln!(self.progress, "{step}: skipped, {reason}");
        self.book
            .note(&item.name, Entry::new(&item.text, outcome, adr_id));
        self.report.skipped.push(FileNote {
            file: item.name.clone(),
            reason,
        });
    }

    fn not_saved(&mut self, step: &str, item: &Pending<'_>, reason: String, own: Option<&str>) {
        let _ = writeln!(self.progress, "{step}: not saved, {reason}");
        self.book
            .note(&item.name, Entry::new(&item.text, Outcome::Skipped, own));
        self.report.not_saved.push(FileNote {
            file: item.name.clone(),
            reason,
        });
    }

    /// End the run at `file`, which `e` stopped, with `rest` never sent.
    fn stop(
        mut self,
        file: String,
        e: ActualError,
        rest: Vec<String>,
    ) -> (BatchReport, Option<ActualError>) {
        self.report.stopped = Some(FileNote {
            file,
            reason: e.to_string(),
        });
        self.report.not_sent = rest;
        self.finished(Some(e))
    }

    /// The report the run leaves, saying so when its record wasn't kept.
    fn finished(mut self, stop: Option<ActualError>) -> (BatchReport, Option<ActualError>) {
        if self.book.unsaved {
            self.report.record_problem = Some(UNSAVED_RECORD.to_string());
        }
        (self.report, stop)
    }
}

/// Why a record the run couldn't keep matters: the next run reads it to tell
/// a file's own draft from a look-alike.
const UNSAVED_RECORD: &str =
    "Couldn't save the record under adr-create-all/ in the user config directory, so the next \
     run can take a file saved now for its own draft's look-alike and skip it; once the record \
     can be saved, `actual adr create --all --allow-duplicate` sends such a file again, and any \
     other look-alike with it.";

/// Sign in, pick the repository and read its decisions.
async fn open_cloud(target: &Target<'_>, root: &Path) -> Result<Cloud, ActualError> {
    let session = session(target.api).await?;
    let repo = match pick_repo(&session, target.repo, root).await? {
        RepoPick::Chosen(repo) => repo,
        RepoPick::Unresolved(reason) | RepoPick::Ambiguous(reason) => {
            return Err(ActualError::AdrRepoRequired(format!(
                "Couldn't tell which repository in Actual AI the decisions belong to: {reason}."
            )))
        }
    };
    let existing = decisions(&session, Some(&repo.id))
        .await
        .map_err(|e| match e {
            ActualError::NotLoggedIn | ActualError::AdrAccessDenied { .. } => e,
            other => ActualError::AdrNotSaved(format!(
                "Couldn't read the repository's decisions, so nothing was sent: {other}"
            )),
        })?;
    Ok(Cloud {
        session,
        repo,
        known: Known::new(existing),
    })
}

/// Save `markdown` as the file at `name`, keyed on its path.
async fn import(cloud: &Cloud, name: &str, markdown: &str) -> Result<ImportResponse, ActualError> {
    cloud
        .session
        .client
        .import_decision(&ImportRequest {
            organization_id: cloud.session.org_id.clone(),
            repo_unique_id: cloud.repo.id.clone(),
            markdown: markdown.to_string(),
            source_path: Some(name.to_string()),
        })
        .await
}

/// Why a file isn't sent when `found` is its decision in Actual AI.
fn already(found: &Decision) -> String {
    format!(
        "already decision {} in Actual AI ({})",
        sanitize_server_text(&found.id),
        sanitize_server_text(&found.state)
    )
}

/// What the record keeps for a file whose decision, `found`, is no draft:
/// accepted while it governs, else skipped.
fn owned(found: &Decision) -> Outcome {
    if matches!(found.state.as_str(), "active" | "updated") {
        Outcome::Accepted
    } else {
        Outcome::Skipped
    }
}

/// The decision an import returned for a path saved before, when the read
/// at the start shows it is no longer a draft.
fn no_longer_draft<'k>(known: &'k Known, imported: &ImportResponse) -> Option<&'k Decision> {
    if !imported.already_saved {
        return None;
    }
    known.owned(&imported.adr_id)
}

/// `path` under `root` as the repository names it, with `/` between its
/// parts: `docs/adr/use-postgres.md`.
fn source_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .filter_map(|part| match part {
            Component::Normal(part) => Some(part.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The decision id a file's name starts with, as the sync names a decision
/// doc: `<id>-<slug>.md`.
fn name_id(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let id = stem.get(..36)?;
    let rest = &stem[36..];
    if !rest.is_empty() && !rest.starts_with('-') {
        return None;
    }
    Uuid::parse_str(id).ok().map(|id| id.to_string())
}

/// The decision to send from `file` and the status its header names; or,
/// for a file Actual AI already has by an id in its header or name, one
/// that doesn't govern, one that fails the check, or a likely duplicate
/// without `allow_duplicate`, why not. The decision `own` names, the one the
/// file was saved as, is never its duplicate.
fn plan(
    file: &DecisionFile,
    known: &Known,
    own: Option<&str>,
    allow_duplicate: bool,
    today: &str,
) -> Result<(ContextFile, SaveStatus), Unsent> {
    let ids = [file.adr_id().map(str::to_string), name_id(&file.path)];
    if let Some(found) = ids.iter().flatten().find_map(|id| {
        known
            .existing
            .iter()
            .find(|decision| decision.id.eq_ignore_ascii_case(id))
    }) {
        return Err(Unsent::Skip(already(found)));
    }
    let status = own_status(file).map_err(Unsent::Skip)?;
    if let Err(reasons) = check_markdown(&file.body, file.is_draft(), today).result {
        return Err(Unsent::NotSaved(format!(
            "it doesn't pass `actual adr check`: {}",
            reasons.join("; ")
        )));
    }
    let doc = context_file::parse(&file.body)
        .map_err(Unsent::NotSaved)?
        .doc;
    let others: Vec<ExistingDecision> = known
        .comparable
        .iter()
        .filter(|decision| Some(decision.id.as_str()) != own)
        .cloned()
        .collect();
    let overlaps = find_overlaps(&doc.title, &statements(&doc), &others);
    if !allow_duplicate && !overlaps.is_empty() {
        let like: Vec<String> = overlaps
            .iter()
            .map(|overlap| {
                format!(
                    "{} \"{}\"",
                    sanitize_server_text(&overlap.adr_id),
                    sanitize_server_text(&overlap.title)
                )
            })
            .collect();
        return Err(Unsent::Skip(format!("looks like {}", like.join(", "))));
    }
    Ok((doc, status))
}

fn statements(doc: &ContextFile) -> Vec<String> {
    doc.policies.iter().map(|p| p.statement.clone()).collect()
}

/// What a file becomes, by its own status: a draft, proposed or other
/// not-yet-accepted file a cloud draft, and a file under a status that
/// governs here an accepted decision. Any other status keeps the file from
/// being sent.
fn own_status(file: &DecisionFile) -> Result<SaveStatus, String> {
    let meta = file.meta.clone().unwrap_or_default();
    if file.is_draft() {
        Ok(SaveStatus::Draft)
    } else if meta.is_active() {
        Ok(SaveStatus::Accepted)
    } else {
        Err(format!(
            "its status is {}, under which it doesn't govern",
            sanitize_server_text(meta.status.as_deref().unwrap_or_default())
        ))
    }
}

/// One saved file's progress line.
fn saved_text(outcome: &CreateOutcome) -> String {
    let created = &outcome.created;
    let mut text = format!(
        "saved as {}, {}",
        if created.status == SaveStatus::Accepted.as_str() {
            "accepted"
        } else {
            "a draft"
        },
        sanitize_server_text(&created.adr_id)
    );
    if outcome.scope_problem.is_some() {
        text.push_str(" (its scope wasn't set)");
    } else if outcome.publish_problem.is_some() {
        text.push_str(" (publishing it failed)");
    }
    text
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The run's summary.
fn render(report: &BatchReport) -> String {
    let mut out = String::new();
    if report.repo_unique_id.is_none() {
        let _ = writeln!(out, "No decision files under {DECISION_DIR}/ to send.");
    } else {
        let accepted = report
            .saved
            .iter()
            .filter(|saved| saved.outcome.created.status == SaveStatus::Accepted.as_str())
            .count();
        let _ = writeln!(
            out,
            "{} Saved {} of {} in {}: {} accepted, {}.",
            theme::success(&theme::SUCCESS),
            report.saved.len(),
            count(report.files, "decision file", "decision files"),
            sanitize_server_text(&report.repo_label),
            accepted,
            count(report.saved.len() - accepted, "draft", "drafts"),
        );
        if accepted > 0 {
            out.push_str(
                "`actual adr refresh` writes the accepted decisions' rule files; for a repository \
                 connected through GitHub, Actual AI also opens a pull request with them.\n",
            );
        }
    }
    out.push_str(&render_notes(report));
    for saved in &report.saved {
        let outcome = &saved.outcome;
        for problem in [&outcome.scope_problem, &outcome.publish_problem]
            .into_iter()
            .flatten()
        {
            let _ = writeln!(
                out,
                "{} {}: {problem}",
                theme::warning("warning:"),
                saved.file
            );
        }
        for problem in outcome.files.iter().flat_map(|files| &files.problems) {
            let _ = writeln!(out, "{} {}: {problem}", theme::warning("note:"), saved.file);
        }
    }
    if let Some(problem) = &report.record_problem {
        let _ = writeln!(out, "{} {problem}", theme::warning("warning:"));
    }
    out.push_str(&render_stopped(report));
    if !report.other_files.is_empty() {
        let _ = writeln!(
            out,
            "\n{} under {DECISION_DIR}/ {} no ADR header, which `create --all` needs; \
             `actual adr check --json` lists each one.",
            count(report.other_files.len(), "markdown file", "markdown files"),
            if report.other_files.len() == 1 {
                "has"
            } else {
                "have"
            }
        );
    }
    out
}

fn render_notes(report: &BatchReport) -> String {
    let mut out = String::new();
    for (heading, notes) in [
        ("Skipped", &report.skipped),
        ("Not saved", &report.not_saved),
    ] {
        if !notes.is_empty() {
            let _ = writeln!(out, "\n{heading} ({}):", notes.len());
        }
        for note in notes {
            let _ = writeln!(out, "  {}: {}", note.file, note.reason);
        }
    }
    out
}

fn render_stopped(report: &BatchReport) -> String {
    let mut out = String::new();
    if let Some(stopped) = &report.stopped {
        let _ = writeln!(
            out,
            "\nStopped at {}, so {} after it {} sent.",
            stopped.file,
            count(report.not_sent.len(), "file", "files"),
            if report.not_sent.len() == 1 {
                "wasn't"
            } else {
                "weren't"
            }
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::cloud::Created;
    use super::super::tests::{api, git_repo, sign_in, CONNECTED, ORG, REPO};
    use super::*;
    use crate::adr::files::RenameOutcome;
    use crate::auth::store;
    use crate::cli::args::{AdrArgs, AdrContentArgs};
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use clap::Parser;
    use mockito::Matcher;
    use serde_json::json;
    use std::path::PathBuf;
    use tempfile::tempdir;

    const READ: &str = "/v1/gcp/product/decisions";
    const IMPORT: &str = "/v1/gcp/product/adr-import";
    const PUBLISH: &str = "/v1/gcp/product/adr-publish";
    const ORIGIN: &str = "https://github.com/actual-software/actual-cli";
    const TODAY: &str = "2026-11-18";
    const SYNCED: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const KAFKA: &str = "aaaaaaaa-0000-4000-8000-000000000002";
    const NEW_A: &str = "bbbbbbbb-0000-4000-8000-00000000000a";
    const NEW_B: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
    const NEW_I: &str = "bbbbbbbb-0000-4000-8000-00000000000c";
    const NEW_H: &str = "bbbbbbbb-0000-4000-8000-00000000000d";

    /// A decision as the list read returns it.
    fn web_json(id: &str, title: &str, status: &str, policy: &str) -> String {
        format!(
            r#"{{"id":"{id}","date":"2026-11-02T09:00:00.000Z","title":"{title}","context":"Why.",
                "status":"{status}","scope":{{"root":".","paths":[]}},"sourceRepoUniqueId":"{REPO}",
                "schemaVersion":2,"policyRules":[{{"id":"rule-1","adrId":"{id}","level":"MUST",
                "statement":"{policy}"}}],"candidateGroupId":"{id}","memberAdrIds":["{id}"],
                "kind":"single","primaryAdrId":"{id}"}}"#
        )
    }

    fn read_body(adrs: &[String]) -> String {
        format!(
            r#"{{"adrs":[{}],"suggestions":[],"version":1,"repository_summaries":[]}}"#,
            adrs.join(",")
        )
    }

    fn all_args(server: &mockito::Server) -> AdrCreateArgs {
        AdrCreateArgs {
            all: true,
            api: api(server),
            ..AdrCreateArgs::default()
        }
    }

    fn create_all(allow_duplicate: bool) -> Run {
        Run { allow_duplicate }
    }

    /// One run over `root`, as `args` names the repository.
    fn publish(
        args: &AdrCreateArgs,
        root: &Path,
        run: Run,
        progress: &mut Vec<u8>,
    ) -> Result<(BatchReport, Option<ActualError>), ActualError> {
        let target = Target {
            repo: args.repo.as_deref(),
            api: &args.api,
        };
        block(run_publish(&target, root, run, TODAY, progress))
    }

    /// A pair a signed-out `create` writes, its decision doc then moved to
    /// `docs/adr/<name>` so the run takes the files in a known order. A draft
    /// is the same file with its header's status set to draft by hand, and no
    /// rule file.
    fn pair(
        root: &Path,
        name: &str,
        title: &str,
        policy: &str,
        scope: &[&str],
        draft: bool,
    ) -> PathBuf {
        let args = AdrCreateArgs {
            title: Some(title.to_string()),
            content: AdrContentArgs {
                context: vec!["Why.".to_string()],
                policies: vec![policy.to_string()],
            },
            scope: scope.iter().map(|s| s.to_string()).collect(),
            root: Some(root.to_path_buf()),
            allow_duplicate: true,
            ..AdrCreateArgs::default()
        };
        let written = super::super::local::write_new(&args, root, "2026-11-11", None).unwrap();
        let to = root.join(DECISION_DIR).join(name);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::rename(&written.decision_file, &to).unwrap();
        if draft {
            let text = std::fs::read_to_string(&to).unwrap();
            std::fs::write(
                &to,
                text.replacen("    status: accepted\n", "    status: draft\n", 1),
            )
            .unwrap();
            std::fs::remove_file(written.rule_file.unwrap()).unwrap();
        }
        to
    }

    /// A decision doc written by hand, with no rule file.
    fn doc(root: &Path, name: &str, id: &str, status: &str, body: &str) {
        let header = format!(
            "---\nversion: 2\nname: n\ndescription: d\nmetadata:\n  actual:\n    adr_id: {id}\n    \
             status: {status}\n  scope:\n    root: .\n---\n\n"
        );
        let path = root.join(DECISION_DIR).join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, header + body).unwrap();
    }

    const DECISION: &str =
        "# Use Redis\n\n## Context\n\nWhy.\n\n## Decision\n\n1. MUST: Cache reads.\n";

    fn markdown(path: &Path) -> String {
        files::read_decision_file(path).unwrap().body
    }

    /// The import of `path` under `root`, keyed on its path.
    fn import(
        server: &mut mockito::Server,
        root: &Path,
        path: &Path,
        status: usize,
        body: &str,
    ) -> mockito::Mock {
        // Each save carries the signed-in session's token, as `create --file`'s does.
        server
            .mock("POST", IMPORT)
            .match_header("authorization", "Bearer tok")
            .match_body(Matcher::PartialJson(json!({
                "markdown": markdown(path),
                "source_path": source_path(root, path),
            })))
            .with_status(status)
            .with_body(body)
            .expect(1)
            .create()
    }

    fn saved(id: &str, already: bool) -> String {
        format!(r#"{{"success":true,"adr_id":"{id}","already_saved":{already}}}"#)
    }

    fn connected(server: &mut mockito::Server) -> mockito::Mock {
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create()
    }

    fn read(server: &mut mockito::Server, adrs: &[String]) -> mockito::Mock {
        server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(read_body(adrs))
            .create()
    }

    fn published(server: &mut mockito::Server, id: &str) -> mockito::Mock {
        server
            .mock("POST", PUBLISH)
            .match_body(Matcher::Json(json!({"organization_id": ORG, "adr_id": id})))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .expect(1)
            .create()
    }

    /// A server whose mocks fail the test when a run sends it any request.
    fn quiet_server() -> (mockito::ServerGuard, [mockito::Mock; 2]) {
        let mut server = mockito::Server::new();
        let mocks = ["GET", "POST"].map(|method| {
            server
                .mock(method, Matcher::Any)
                .with_status(500)
                .expect(0)
                .create()
        });
        (server, mocks)
    }

    fn block<T>(future: impl std::future::Future<Output = T>) -> T {
        runtime().unwrap().block_on(future)
    }

    /// The test checkout's record key: its repository's id.
    fn key() -> Key {
        Key {
            org_id: ORG.to_string(),
            repo: REPO.to_string(),
        }
    }

    /// The record the runs keep for the test checkout, by file.
    fn recorded(config: &Path) -> std::collections::BTreeMap<String, Entry> {
        record::load(&config.join("adr-create-all"), &key()).files
    }

    #[test]
    fn create_all_sends_new_files_with_their_own_status_and_lists_the_rest() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        let a = pair(
            root,
            "a-postgres.md",
            "Use Postgres for storage",
            "MUST: Store relational data in Postgres.",
            &["src/**"],
            false,
        );
        let b = pair(
            root,
            "b-sessions.md",
            "Cache sessions in memory",
            "SHOULD: Keep session state in process memory.",
            &[],
            true,
        );
        doc(root, "c-synced.md", SYNCED, "accepted", DECISION);
        doc(root, "d-retired.md", "local-d", "superseded", DECISION);
        doc(
            root,
            "e-broken.md",
            "local-e",
            "accepted",
            "# Broken\n\nNo decision here.\n",
        );
        pair(
            root,
            "f-kafka.md",
            "Use Kafka for events",
            "MUST: Publish domain events to Kafka.",
            &[],
            false,
        );
        pair(
            root,
            "g-postgres-again.md",
            "Use Postgres for storage",
            "MUST: Keep backups for thirty days.",
            &[],
            false,
        );
        let h = pair(
            root,
            "h-graphql.md",
            "Adopt GraphQL",
            "SHOULD: Serve the web API with GraphQL.",
            &[],
            true,
        );
        let i = pair(
            root,
            "i-json-logs.md",
            "Write structured logs",
            "MUST: Write log lines as JSON objects.",
            &[],
            true,
        );
        std::fs::write(root.join("docs/adr/README.md"), "# Decisions\n").unwrap();
        // Nothing under docs/adr/drafts/ is sent or listed.
        pair(
            root,
            "drafts/later.md",
            "Use Rust everywhere",
            "MUST: Write services in Rust.",
            &[],
            true,
        );
        std::fs::write(root.join("docs/adr/drafts/notes.md"), "# Notes\n").unwrap();

        let mut server = mockito::Server::new();
        connected(&mut server);
        let cloud = [
            web_json(SYNCED, "Use Redis for caching", "accepted", "Cache reads."),
            web_json(KAFKA, "Use Kafka for events", "accepted", "Publish events."),
        ];
        let first_read = server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(read_body(&cloud))
            .expect(1)
            .create();
        let saved_a = web_json(
            NEW_A,
            "Use Postgres for storage",
            "draft",
            "Store relational data in Postgres.",
        );
        let scope_read = server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(read_body(&[cloud[0].clone(), cloud[1].clone(), saved_a]))
            .expect(1)
            .create();
        let imports = [
            import(&mut server, root, &a, 200, &saved(NEW_A, false)),
            import(&mut server, root, &b, 200, &saved(NEW_B, false)),
            import(
                &mut server,
                root,
                &h,
                400,
                r#"{"message":"The title is too short."}"#,
            ),
            import(&mut server, root, &i, 200, &saved(NEW_I, false)),
        ];
        let scope = server
            .mock("POST", "/v1/gcp/product/adr-group-update")
            .match_body(Matcher::PartialJson(json!({
                "group_id": NEW_A,
                "content": {"scope": {"root": ".", "paths": ["src/**"]}}
            })))
            .with_status(200)
            .with_body(format!(
                r#"{{"success":true,"members":[{{"adr_id":"{NEW_A}"}}]}}"#
            ))
            .expect(1)
            .create();
        let publish_a = published(&mut server, NEW_A);

        let mut progress = Vec::new();
        let (report, stop) =
            publish(&all_args(&server), root, create_all(false), &mut progress).unwrap();

        first_read.assert();
        scope_read.assert();
        for mock in &imports {
            mock.assert();
        }
        scope.assert();
        publish_a.assert();
        assert!(stop.is_none());
        let progress = String::from_utf8(progress).unwrap();
        let lines: Vec<&str> = progress.lines().collect();
        assert_eq!(lines.len(), 9, "{progress}");
        assert_eq!(
            lines[0],
            format!("[1/9] docs/adr/a-postgres.md: saved as accepted, {NEW_A}")
        );
        assert_eq!(
            lines[1],
            format!("[2/9] docs/adr/b-sessions.md: saved as a draft, {NEW_B}")
        );
        assert_eq!(
            lines[2],
            format!("[3/9] docs/adr/c-synced.md: skipped, already decision {SYNCED} in Actual AI (active)")
        );
        assert_eq!(
            lines[3],
            "[4/9] docs/adr/d-retired.md: skipped, its status is superseded, under which it doesn't govern"
        );
        assert!(
            lines[4].starts_with(
                "[5/9] docs/adr/e-broken.md: not saved, it doesn't pass `actual adr check`: No policies found."
            ),
            "{progress}"
        );
        assert_eq!(
            lines[5],
            format!(
                "[6/9] docs/adr/f-kafka.md: skipped, looks like {KAFKA} \"Use Kafka for events\""
            )
        );
        assert_eq!(
            lines[6],
            format!("[7/9] docs/adr/g-postgres-again.md: skipped, looks like {NEW_A} \"Use Postgres for storage\"")
        );
        assert_eq!(
            lines[7],
            "[8/9] docs/adr/h-graphql.md: not saved, Actual AI refused it: The title is too short."
        );
        assert_eq!(
            lines[8],
            format!("[9/9] docs/adr/i-json-logs.md: saved as a draft, {NEW_I}")
        );

        assert_eq!(report.files, 9);
        assert_eq!(report.saved.len(), 3);
        assert_eq!((report.skipped.len(), report.not_saved.len()), (4, 2));
        assert_eq!(report.other_files, ["docs/adr/README.md"]);
        // The accepted pair took its new id at once; the drafts keep their
        // names, which the server ties to their drafts.
        assert!(!a.exists());
        assert!(files::find_rule_file(root, NEW_A).is_some());
        assert!(b.exists() && i.exists());
        assert!(files::read_decision_file(&b).unwrap().is_draft());
        assert!(root.join("docs/adr/drafts/later.md").exists());
        let record = recorded(tmp.path());
        assert_eq!(record["docs/adr/a-postgres.md"].outcome, Outcome::Accepted);
        assert_eq!(record["docs/adr/b-sessions.md"].outcome, Outcome::Draft);
        assert_eq!(
            record["docs/adr/b-sessions.md"].adr_id.as_deref(),
            Some(NEW_B)
        );
        assert_eq!(record["docs/adr/c-synced.md"].outcome, Outcome::Skipped);
        assert_eq!(record["docs/adr/h-graphql.md"].outcome, Outcome::Skipped);
        assert!(!record.contains_key("docs/adr/drafts/later.md"));

        let text = render(&report);
        assert!(
            text.contains(
                "Saved 3 of 9 decision files in actual-software/actual-cli: 1 accepted, 2 drafts."
            ),
            "{text}"
        );
        assert!(text.contains("opens a pull request"), "{text}");
        assert!(!text.contains("until"), "{text}");
        assert!(
            text.contains("\nSkipped (4):\n  docs/adr/c-synced.md: already decision"),
            "{text}"
        );
        assert!(
            text.contains("\nNot saved (2):\n  docs/adr/e-broken.md: "),
            "{text}"
        );
        assert!(
            text.contains("1 markdown file under docs/adr/ has no ADR header"),
            "{text}"
        );
        assert!(!text.contains("note:"), "{text}");
        let finished = finish(&report, stop).err();
        assert!(
            matches!(&finished, Some(ActualError::AdrCheckFailed(m)) if m == "2 of 9 decision files weren't saved"),
            "{finished:?}"
        );
        let json: serde_json::Value = serde_json::from_str(&json_text(&report)).unwrap();
        assert_eq!(json["saved"][0]["file"], "docs/adr/a-postgres.md");
        assert_eq!(json["saved"][0]["adr_id"], NEW_A);
        assert_eq!(json["saved"][0]["status"], "accepted");
        assert!(json["saved"][0].get("already_saved").is_none());
        assert_eq!(json["repo_unique_id"], REPO);
        assert!(json.get("stopped").is_none());
        assert!(json.get("merged").is_none());
        assert!(json["saved"][0].get("waits_for_merge").is_none());
    }

    #[test]
    fn create_all_sends_an_accepted_file_whose_publish_failed_again_and_accepts_it() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &[],
            false,
        );
        let mut server = mockito::Server::new();
        connected(&mut server);
        let first_read = read(&mut server, &[]);
        let first = import(&mut server, root, &a, 200, &saved(NEW_A, false));
        let refused = server
            .mock("POST", PUBLISH)
            .with_status(500)
            .expect(1)
            .create();
        let mut progress = Vec::new();
        let (report, stop) =
            publish(&all_args(&server), root, create_all(false), &mut progress).unwrap();
        first.assert();
        refused.assert();
        refused.remove();
        first_read.remove();
        assert!(stop.is_none(), "{stop:?}");
        assert_eq!(report.saved[0].outcome.created.status, "draft");
        assert!(report.saved[0].outcome.publish_problem.is_some());
        assert!(String::from_utf8(progress).unwrap().contains(
            "saved as a draft, bbbbbbbb-0000-4000-8000-00000000000a (publishing it failed)"
        ),);
        assert!(a.exists(), "a draft keeps its file's name");
        assert_eq!(
            recorded(tmp.path())["docs/adr/a.md"].outcome,
            Outcome::Unconfirmed
        );

        // The file is unchanged and its draft looks just like it, yet the
        // next run sends it again and accepts it.
        read(
            &mut server,
            &[web_json(
                NEW_A,
                "Use Postgres for storage",
                "draft",
                "Store data in Postgres.",
            )],
        );
        let resent = import(&mut server, root, &a, 200, &saved(NEW_A, true));
        let accept = published(&mut server, NEW_A);
        let (report, _) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        resent.assert();
        accept.assert();
        assert_eq!(
            report.saved[0].outcome.created.status, "accepted",
            "{report:?}"
        );
        assert!(!a.exists());
        assert!(files::find_rule_file(root, NEW_A).is_some());
        assert_eq!(
            recorded(tmp.path())["docs/adr/a.md"].outcome,
            Outcome::Accepted
        );
    }
    #[test]
    fn create_all_leaves_an_unchanged_draft_to_actual_ai() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        connected(&mut server);
        let first_read = read(&mut server, &[]);
        let first = import(&mut server, root, &a, 200, &saved(NEW_A, false));
        publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        first.assert();
        first_read.remove();

        // The file is as it went up and its decision still a draft, which a
        // person may have edited since: nothing is sent.
        read(
            &mut server,
            &[web_json(
                NEW_A,
                "Use Postgres for storage",
                "draft",
                "Store data in Postgres.",
            )],
        );
        let never = server.mock("POST", IMPORT).expect(0).create();
        let mut progress = Vec::new();
        let (report, stop) =
            publish(&all_args(&server), root, create_all(false), &mut progress).unwrap();
        never.assert();
        never.remove();
        assert!(stop.is_none());
        assert!(report.saved.is_empty(), "{report:?}");
        let reason = format!("unchanged since it was saved as draft {NEW_A}");
        assert_eq!(
            report.skipped,
            [FileNote {
                file: "docs/adr/a.md".to_string(),
                reason: reason.clone(),
            }]
        );
        assert_eq!(
            String::from_utf8(progress).unwrap(),
            format!("[1/1] docs/adr/a.md: skipped, {reason}\n")
        );
        let entry = &recorded(tmp.path())["docs/adr/a.md"];
        assert_eq!(
            (entry.outcome, entry.adr_id.as_deref()),
            (Outcome::Draft, Some(NEW_A))
        );

        // Edited since: the file goes up again, and its draft takes the text.
        let text = std::fs::read_to_string(&a).unwrap();
        std::fs::write(&a, text.replacen("Why.", "Why, now.", 1)).unwrap();
        let again = import(&mut server, root, &a, 200, &saved(NEW_A, true));
        let (report, _) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        again.assert();
        assert_eq!(report.saved.len(), 1, "{report:?}");
        assert!(report.saved[0].already_saved);
    }

    #[test]
    fn create_all_says_when_its_record_wasnt_kept() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(&mut server, &[]);
        let sent = import(&mut server, root, &a, 200, &saved(NEW_A, false));
        // Another run holds the record's lock past the wait.
        let dir = tmp.path().join("adr-create-all");
        std::fs::create_dir_all(&dir).unwrap();
        let _held =
            crate::cli::commands::brief_ledger::lock(&dir, std::time::Duration::ZERO).unwrap();
        let (report, stop) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        sent.assert();
        assert!(stop.is_none());
        assert_eq!(report.saved.len(), 1, "{report:?}");
        let problem = report.record_problem.clone().unwrap();
        assert!(problem.starts_with("Couldn't save the record"), "{problem}");
        assert!(problem.contains("--allow-duplicate"), "{problem}");
        assert!(render(&report).contains(&format!("warning: {problem}")));
        let json: serde_json::Value = serde_json::from_str(&json_text(&report)).unwrap();
        assert_eq!(json["record_problem"], problem.as_str());
        assert!(recorded(tmp.path()).is_empty());
        // Kept, it says nothing.
        assert!(!json_text(&BatchReport::default()).contains("record_problem"));
    }

    #[test]
    fn create_all_stops_at_an_unknown_outcome_and_names_what_it_never_sent() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &[],
            true,
        );
        pair(
            root,
            "b.md",
            "Use Kafka for events",
            "MUST: Publish events to Kafka.",
            &[],
            true,
        );
        pair(
            root,
            "c.md",
            "Write structured logs",
            "MUST: Log JSON.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        read(&mut server, &[]);
        let sent = import(&mut server, root, &a, 200, "not json");
        let args = AdrCreateArgs {
            repo: Some(REPO.to_string()),
            ..all_args(&server)
        };
        let mut progress = Vec::new();
        let (report, stop) = publish(&args, root, create_all(false), &mut progress).unwrap();
        sent.assert();
        assert!(
            matches!(&stop, Some(ActualError::AdrCreateUnconfirmed { .. })),
            "{stop:?}"
        );
        assert_eq!(
            report.stopped.as_ref().map(|s| s.file.as_str()),
            Some("docs/adr/a.md")
        );
        assert_eq!(report.not_sent, ["docs/adr/b.md", "docs/adr/c.md"]);
        assert!(a.exists(), "a file whose save is unknown keeps its name");
        let progress = String::from_utf8(progress).unwrap();
        assert!(
            progress.starts_with("[1/3] docs/adr/a.md: stopped, "),
            "{progress}"
        );
        let text = render(&report);
        assert!(text.contains("Saved 0 of 3 decision files in"), "{text}");
        assert!(
            text.contains("Stopped at docs/adr/a.md, so 2 files after it weren't sent."),
            "{text}"
        );
        let one_left = BatchReport {
            not_sent: vec!["docs/adr/c.md".to_string()],
            ..report
        };
        assert!(render(&one_left).contains("so 1 file after it wasn't sent."));
        let finished = finish(&one_left, stop).err();
        assert!(matches!(
            finished,
            Some(ActualError::AdrCreateUnconfirmed { .. })
        ));
    }

    #[test]
    fn create_all_sends_a_file_whose_save_had_no_answer_again_for_its_own_draft() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(&mut server, &[]);
        let lost = import(&mut server, root, &a, 200, "not json");
        let (_, stop) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        lost.assert();
        assert!(
            matches!(stop, Some(ActualError::AdrCreateUnconfirmed { .. })),
            "{stop:?}"
        );
        let entry = &recorded(tmp.path())["docs/adr/a.md"];
        assert_eq!(
            (entry.outcome, entry.adr_id.as_deref()),
            (Outcome::Unconfirmed, None)
        );

        // That save made a draft, which looks like the file. The refresh
        // lists the file, and the next run sends it again, getting the
        // draft back by its path.
        let draft = web_json(
            NEW_A,
            "Use Postgres for storage",
            "draft",
            "Store data in Postgres.",
        );
        let records = tmp.path().join("adr-create-all");
        let decisions = [decision(NEW_A, "Use Postgres for storage", "draft")];
        let listed = unsent_paths(root, &decisions, ORG, REPO, TODAY, Some(&records));
        assert_eq!(listed, ["docs/adr/a.md"]);
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(&mut server, &[draft]);
        let again = import(&mut server, root, &a, 200, &saved(NEW_A, true));
        let (report, stop) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        again.assert();
        assert!(stop.is_none(), "{stop:?}");
        assert!(report.saved[0].already_saved, "{report:?}");
        let entry = &recorded(tmp.path())["docs/adr/a.md"];
        assert_eq!(
            (entry.outcome, entry.adr_id.as_deref()),
            (Outcome::Draft, Some(NEW_A))
        );
    }

    #[test]
    fn create_all_cut_off_after_a_save_still_knows_the_draft_as_the_files_own() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &[],
            false,
        );
        // The publish answers too late: the run is cut off while it waits,
        // as a person's Ctrl-C would cut it off.
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(&mut server, &[]);
        import(&mut server, root, &a, 200, &saved(NEW_A, false));
        server
            .mock("POST", PUBLISH)
            .with_status(200)
            .with_body_from_request(|_| {
                std::thread::sleep(std::time::Duration::from_millis(2_000));
                br#"{"success":true}"#.to_vec()
            })
            .create();
        let args = all_args(&server);
        let target = Target {
            repo: None,
            api: &args.api,
        };
        let mut progress = Vec::new();
        let run = run_publish(&target, root, create_all(false), TODAY, &mut progress);
        let cut = block(async {
            tokio::time::timeout(std::time::Duration::from_millis(1_000), run).await
        });
        assert!(cut.is_err(), "the run should still wait for the publish");
        let entry = &recorded(tmp.path())["docs/adr/a.md"];
        assert_eq!(
            (entry.outcome, entry.adr_id.as_deref()),
            (Outcome::Unconfirmed, Some(NEW_A))
        );

        // The next run with a person at the terminal sends it again and
        // publishes its draft, which doesn't count as its look-alike.
        let draft = web_json(
            NEW_A,
            "Use Postgres for storage",
            "draft",
            "Store data in Postgres.",
        );
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(&mut server, &[draft]);
        import(&mut server, root, &a, 200, &saved(NEW_A, true));
        let publish_it = published(&mut server, NEW_A);
        let (report, stop) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        publish_it.assert();
        assert!(stop.is_none() && report.skipped.is_empty(), "{report:?}");
        assert_eq!(
            recorded(tmp.path())["docs/adr/a.md"].outcome,
            Outcome::Accepted
        );
    }

    #[test]
    fn create_all_cut_off_before_a_drafts_scope_sends_it_again_and_sets_the_scope() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &["src/**"],
            true,
        );
        let draft = web_json(
            NEW_A,
            "Use Postgres for storage",
            "draft",
            "Store data in Postgres.",
        );
        let scope = |server: &mut mockito::Server, slow: bool| {
            let mock = server
                .mock("POST", "/v1/gcp/product/adr-group-update")
                .match_body(Matcher::PartialJson(json!({
                    "group_id": NEW_A,
                    "content": {"scope": {"root": ".", "paths": ["src/**"]}}
                })));
            let answer = format!(r#"{{"success":true,"members":[{{"adr_id":"{NEW_A}"}}]}}"#);
            if slow {
                mock.with_body_from_request(move |_| {
                    std::thread::sleep(std::time::Duration::from_millis(2_000));
                    answer.clone().into_bytes()
                })
                .create()
            } else {
                mock.with_body(answer).expect(1).create()
            }
        };
        // The scope write answers too late, and the run is cut off waiting.
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(&mut server, &[]);
        read(&mut server, std::slice::from_ref(&draft));
        import(&mut server, root, &a, 200, &saved(NEW_A, false));
        scope(&mut server, true);
        let args = all_args(&server);
        let target = Target {
            repo: None,
            api: &args.api,
        };
        let mut progress = Vec::new();
        let run = run_publish(&target, root, create_all(false), TODAY, &mut progress);
        let cut = block(async {
            tokio::time::timeout(std::time::Duration::from_millis(1_000), run).await
        });
        assert!(cut.is_err(), "the run should still wait for the scope");

        // The next run sends the file again and sets the draft's scope.
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(&mut server, &[draft]);
        import(&mut server, root, &a, 200, &saved(NEW_A, true));
        let scoped = scope(&mut server, false);
        let (report, stop) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        scoped.assert();
        assert!(stop.is_none() && report.skipped.is_empty(), "{report:?}");
        let entry = &recorded(tmp.path())["docs/adr/a.md"];
        assert_eq!(
            (entry.outcome, entry.adr_id.as_deref()),
            (Outcome::Draft, Some(NEW_A))
        );
    }

    #[test]
    fn create_all_sends_a_look_alike_when_told_to() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        let a = pair(
            root,
            "a.md",
            "Use Kafka for events",
            "MUST: Publish events to Kafka.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        let archived = read(
            &mut server,
            &[web_json(
                KAFKA,
                "Use Kafka for events",
                "archived-draft",
                "x",
            )],
        );
        let sent = import(&mut server, root, &a, 200, &saved(NEW_A, false));
        let args = AdrCreateArgs {
            repo: Some(REPO.to_string()),
            ..all_args(&server)
        };
        // An archived decision is no duplicate.
        let (report, _) = publish(&args, root, create_all(false), &mut Vec::new()).unwrap();
        assert_eq!(report.saved.len(), 1);
        sent.assert();
        archived.remove();

        let b = pair(
            root,
            "b.md",
            "Use Kafka for events",
            "MUST: Publish events to Kafka.",
            &[],
            true,
        );
        // An edit since its save, so the run weighs a.md again.
        let text = std::fs::read_to_string(&a).unwrap();
        std::fs::write(&a, text.replacen("Why.", "Why, again.", 1)).unwrap();
        read(
            &mut server,
            &[
                web_json(KAFKA, "Use Kafka for events", "draft", "x"),
                web_json(
                    NEW_A,
                    "Use Kafka for events",
                    "draft",
                    "Publish events to Kafka.",
                ),
            ],
        );
        // a.md is the draft NEW_A was saved from, so that draft is no duplicate
        // of it; KAFKA is, until --allow-duplicate.
        let (report, _) = publish(&args, root, create_all(false), &mut Vec::new()).unwrap();
        let reasons: Vec<&str> = report.skipped.iter().map(|n| n.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                format!("looks like {KAFKA} \"Use Kafka for events\""),
                format!(
                    "looks like {KAFKA} \"Use Kafka for events\", {NEW_A} \"Use Kafka for events\""
                )
            ],
            "{report:?}"
        );
        let again = [
            import(&mut server, root, &a, 200, &saved(NEW_A, true)),
            import(&mut server, root, &b, 200, &saved(NEW_B, false)),
        ];
        let args = AdrCreateArgs {
            allow_duplicate: true,
            ..args
        };
        let (report, _) = publish(&args, root, create_all(true), &mut Vec::new()).unwrap();
        for mock in &again {
            mock.assert();
        }
        assert_eq!(report.saved.len(), 2, "{report:?}");
        assert!(report.saved[0].already_saved);
        assert!(!report.saved[1].already_saved);
    }

    #[test]
    fn create_all_reads_its_files_before_signing_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let tmp = tempdir().unwrap();
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let server = mockito::Server::new();
        let repo = tempdir().unwrap();
        let root = repo.path();
        std::fs::create_dir_all(root.join(DECISION_DIR)).unwrap();
        std::fs::write(root.join("docs/adr/0001-old.md"), "# Old\n").unwrap();
        std::fs::write(
            root.join("docs/adr/big.md"),
            "x".repeat(files::MAX_FILE_SIZE as usize + 1),
        )
        .unwrap();
        let (report, stop) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        assert!(stop.is_none());
        assert_eq!((report.files, report.not_saved.len()), (1, 1));
        let text = render(&report);
        assert!(
            text.starts_with("No decision files under docs/adr/ to send.\n"),
            "{text}"
        );
        assert!(text.contains("\n  docs/adr/big.md: "), "{text}");
        assert!(
            text.contains("1 markdown file under docs/adr/ has no ADR header"),
            "{text}"
        );
        assert!(matches!(
            finish(&report, None),
            Err(ActualError::AdrCheckFailed(_))
        ));

        // With a file to send, signing in comes next.
        pair(
            root,
            "a.md",
            "Use Postgres",
            "MUST: Use Postgres.",
            &[],
            true,
        );
        let err = publish(&all_args(&server), root, create_all(false), &mut Vec::new()).err();
        assert!(matches!(err, Some(ActualError::NotLoggedIn)), "{err:?}");
    }

    #[test]
    fn create_all_needs_a_repository_and_its_decisions_first() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        pair(
            root,
            "a.md",
            "Use Postgres",
            "MUST: Use Postgres.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        let err = publish(&all_args(&server), root, create_all(false), &mut Vec::new()).err();
        assert!(
            matches!(&err, Some(ActualError::AdrRepoRequired(m)) if m.contains("isn't in Actual AI yet")),
            "{err:?}"
        );
        let args = AdrCreateArgs {
            repo: Some(REPO.to_string()),
            ..all_args(&server)
        };
        let failing = server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(500)
            .create();
        let err = publish(&args, root, create_all(false), &mut Vec::new()).err();
        assert!(
            matches!(&err, Some(ActualError::AdrNotSaved(m)) if m.starts_with("Couldn't read the repository's decisions")),
            "{err:?}"
        );
        failing.remove();
        server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(401)
            .create();
        let err = publish(&args, root, create_all(false), &mut Vec::new()).err();
        assert!(matches!(err, Some(ActualError::NotLoggedIn)), "{err:?}");
    }

    #[test]
    fn create_all_leaves_a_path_saved_as_an_accepted_decision_alone() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        let a = pair(
            root,
            "a.md",
            "Use Postgres",
            "MUST: Use Postgres.",
            &[],
            true,
        );
        let b = pair(
            root,
            "b.md",
            "Write structured logs",
            "MUST: Log JSON.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        connected(&mut server);
        // A teammate's save of a.md was accepted and rewritten since, and
        // b.md's was archived.
        read(
            &mut server,
            &[
                web_json(NEW_A, "Keep events in Kafka", "accepted", "x"),
                web_json(NEW_B, "Retired", "archived-draft", "y"),
            ],
        );
        let sent = [
            import(&mut server, root, &a, 200, &saved(NEW_A, true)),
            import(&mut server, root, &b, 200, &saved(NEW_B, true)),
        ];
        let never = server.mock("POST", PUBLISH).expect(0).create();
        let (report, _) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        for mock in &sent {
            mock.assert();
        }
        never.assert();
        assert!(report.saved.is_empty());
        assert_eq!(
            report.skipped[0].reason,
            format!("already decision {NEW_A} in Actual AI (active)")
        );
        assert_eq!(
            report.skipped[1].reason,
            format!("already decision {NEW_B} in Actual AI (archived)")
        );
        let record = recorded(tmp.path());
        assert_eq!(record["docs/adr/a.md"].adr_id.as_deref(), Some(NEW_A));
        assert_eq!(record["docs/adr/a.md"].outcome, Outcome::Accepted);
        assert_eq!(record["docs/adr/b.md"].outcome, Outcome::Skipped);
    }

    #[test]
    fn create_all_skips_a_file_named_for_a_decision() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some(ORIGIN));
        doc(
            root,
            &format!("{SYNCED}-use-redis.md"),
            "local-x",
            "accepted",
            DECISION,
        );
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(
            &mut server,
            &[web_json(SYNCED, "Cache with Redis", "draft", "x")],
        );
        let sent = import(&mut server, root, &a, 200, &saved(NEW_A, false));
        let (report, _) =
            publish(&all_args(&server), root, create_all(false), &mut Vec::new()).unwrap();
        sent.assert();
        assert_eq!(report.saved.len(), 1);
        assert_eq!(
            report.skipped[0].reason,
            format!("already decision {SYNCED} in Actual AI (draft)")
        );
    }
    #[test]
    fn a_sign_in_that_cannot_be_read_stops_create_all() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let tmp = tempdir().unwrap();
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        std::fs::write(store::credentials_path().unwrap(), "{ not: [yaml").unwrap();
        let repo = tempdir().unwrap();
        let root = repo.path();
        pair(
            root,
            "a.md",
            "Use Postgres",
            "MUST: Use Postgres.",
            &[],
            true,
        );
        let (quiet, mocks) = quiet_server();
        let err = publish(&all_args(&quiet), root, create_all(false), &mut Vec::new()).err();
        assert!(err.is_some(), "{err:?}");
        for mock in &mocks {
            mock.assert();
        }
    }

    #[test]
    fn a_run_keeps_the_record_of_the_repository_it_sends_to() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo = tempdir().unwrap();
        let root = repo.path();
        git_repo(root, Some("https://github.com/someone/elsewhere"));
        let a = pair(
            root,
            "a.md",
            "Use Postgres",
            "MUST: Use Postgres.",
            &[],
            true,
        );
        let mut server = mockito::Server::new();
        connected(&mut server);
        read(&mut server, &[]);
        let sent = import(&mut server, root, &a, 200, &saved(NEW_A, false));
        let args = AdrCreateArgs {
            repo: Some("actual-software/actual-cli".to_string()),
            ..all_args(&server)
        };
        let (report, stop) = publish(&args, root, create_all(false), &mut Vec::new()).unwrap();
        sent.assert();
        assert!(stop.is_none() && report.saved.len() == 1, "{report:?}");
        assert_eq!(
            recorded(tmp.path())["docs/adr/a.md"].outcome,
            Outcome::Draft
        );
        let origin = Key {
            org_id: ORG.to_string(),
            repo: "someone/elsewhere".to_string(),
        };
        assert!(record::load(&tmp.path().join("adr-create-all"), &origin)
            .files
            .is_empty());
    }

    #[test]
    fn names_read_as_the_repository_writes_them() {
        let root = Path::new("/repo");
        assert_eq!(
            source_path(root, &root.join("docs/adr/imported/doc-adr/0001-x.md")),
            "docs/adr/imported/doc-adr/0001-x.md"
        );
        assert_eq!(
            source_path(root, Path::new("/elsewhere/docs/adr/x.md")),
            "elsewhere/docs/adr/x.md"
        );
        assert_eq!(
            name_id(Path::new(&format!("docs/adr/{SYNCED}-use-redis.md"))).as_deref(),
            Some(SYNCED)
        );
        assert_eq!(
            name_id(Path::new(&format!("docs/adr/{}.md", SYNCED.to_uppercase()))).as_deref(),
            Some(SYNCED)
        );
        for name in ["0001-use-redis.md", "use-redis.md", "short.md"] {
            assert_eq!(name_id(Path::new(name)), None, "{name}");
        }
        assert_eq!(name_id(Path::new(&format!("{SYNCED}x.md"))), None);
    }

    #[test]
    fn own_status_keeps_the_files_status() {
        let file = |status: Option<&str>| DecisionFile {
            path: PathBuf::from("x.md"),
            meta: Some(crate::rules::types::AdrMeta {
                status: status.map(str::to_string),
                ..Default::default()
            }),
            source: None,
            body: String::new(),
        };
        assert_eq!(own_status(&file(Some("Draft"))), Ok(SaveStatus::Draft));
        for draft in ["Proposed", "pending", "review", "open", " WIP "] {
            assert_eq!(
                own_status(&file(Some(draft))),
                Ok(SaveStatus::Draft),
                "{draft}"
            );
        }
        for set_aside in ["deferred", "suggested", "retired", "abandoned"] {
            assert_eq!(
                own_status(&file(Some(set_aside))),
                Err(format!(
                    "its status is {set_aside}, under which it doesn't govern"
                )),
            );
        }
        assert_eq!(
            own_status(&file(Some("Accepted"))),
            Ok(SaveStatus::Accepted)
        );
        assert_eq!(
            own_status(&file(Some("created-from-user"))),
            Ok(SaveStatus::Accepted)
        );
        assert_eq!(own_status(&file(None)), Ok(SaveStatus::Accepted));
        assert_eq!(
            own_status(&file(Some("rejected"))),
            Err("its status is rejected, under which it doesn't govern".to_string())
        );
    }

    #[test]
    fn render_names_each_problem_a_saved_file_left() {
        let saved = |status: &str,
                     scope: Option<&str>,
                     publish: Option<&str>,
                     problems: Vec<String>| Saved {
            file: "docs/adr/x.md".to_string(),
            already_saved: false,
            outcome: CreateOutcome {
                created: Created {
                    adr_id: "id-1".to_string(),
                    status: status.to_string(),
                    title: "T".to_string(),
                    repo_unique_id: REPO.to_string(),
                },
                files: Some(RenameOutcome {
                    renamed: Vec::new(),
                    problems,
                }),
                scope_problem: scope.map(str::to_string),
                publish_problem: publish.map(str::to_string),
                local_status_was: None,
            },
        };
        let report = BatchReport {
            repo_unique_id: Some(REPO.to_string()),
            repo_label: "o/r".to_string(),
            files: 2,
            saved: vec![
                saved(
                    "draft",
                    Some("Scope failed."),
                    None,
                    vec!["No rule file.".to_string()],
                ),
                saved("draft", None, Some("Publish failed."), Vec::new()),
            ],
            ..BatchReport::default()
        };
        assert_eq!(
            saved_text(&report.saved[0].outcome),
            "saved as a draft, id-1 (its scope wasn't set)"
        );
        assert_eq!(
            saved_text(&report.saved[1].outcome),
            "saved as a draft, id-1 (publishing it failed)"
        );
        let text = render(&report);
        assert!(
            text.contains("Saved 2 of 2 decision files in o/r: 0 accepted, 2 drafts."),
            "{text}"
        );
        assert!(!text.contains("pull request"), "{text}");
        assert!(
            text.contains("warning: docs/adr/x.md: Scope failed.\n"),
            "{text}"
        );
        assert!(
            text.contains("note: docs/adr/x.md: No rule file.\n"),
            "{text}"
        );
        assert!(
            text.contains("warning: docs/adr/x.md: Publish failed.\n"),
            "{text}"
        );
        let one = BatchReport {
            saved: vec![saved("accepted", None, None, Vec::new())],
            files: 1,
            ..report
        };
        assert!(render(&one).contains("Saved 1 of 1 decision file in o/r: 1 accepted, 0 drafts."));
        let unheaded = BatchReport {
            other_files: vec![
                "docs/adr/README.md".to_string(),
                "docs/adr/x.md".to_string(),
            ],
            ..BatchReport::default()
        };
        assert!(render(&unheaded).contains(
            "2 markdown files under docs/adr/ have no ADR header, which `create --all` needs"
        ));
    }

    #[test]
    fn create_all_takes_no_title_policy_or_status() {
        for extra in [
            vec!["--title", "T"],
            vec!["--policy", "MUST: x"],
            vec!["--context", "Why."],
            vec!["--status", "draft"],
            vec!["--file", "docs/adr/x.md"],
        ] {
            let mut argv = vec!["adr", "create", "--all"];
            argv.extend(extra.iter().copied());
            assert!(AdrArgs::try_parse_from(&argv).is_err(), "{argv:?}");
        }
        let parsed =
            AdrArgs::try_parse_from(["adr", "create", "--all", "--allow-duplicate", "--repo", "r"]);
        assert!(parsed.is_ok());
    }

    /// A decision as a read returns it, with only what the test of a file
    /// reads.
    fn decision(id: &str, title: &str, state: &str) -> Decision {
        Decision {
            id: id.to_string(),
            kind: "single".to_string(),
            repo_unique_id: Some(REPO.to_string()),
            title: title.to_string(),
            state: state.to_string(),
            status: state.to_string(),
            date: String::new(),
            context: None,
            policies: Vec::new(),
            scope: None,
            category: None,
            base_adr_id: None,
            open_version_id: None,
            merged_ids: Vec::new(),
        }
    }

    #[test]
    fn unsent_paths_lists_what_the_next_run_would_send() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let repo = tempdir().unwrap();
        let root = repo.path();
        let records = tempdir().unwrap();
        let a = pair(
            root,
            "a.md",
            "Use Postgres for storage",
            "MUST: Store data in Postgres.",
            &[],
            false,
        );
        let b = pair(
            root,
            "b.md",
            "Publish events to Kafka",
            "MUST: Send domain events to Kafka.",
            &[],
            false,
        );
        let c = pair(
            root,
            "c.md",
            "Write structured logs",
            "SHOULD: Log lines as JSON objects.",
            &[],
            true,
        );
        let d = pair(
            root,
            "d.md",
            "Serve the API over HTTP",
            "MUST: Serve the API over HTTPS.",
            &[],
            false,
        );
        let e = pair(
            root,
            "e.md",
            "Keep a changelog",
            "MUST: Note each change.",
            &[],
            false,
        );
        doc(
            root,
            &format!("{SYNCED}-use-redis.md"),
            "local-x",
            "accepted",
            DECISION,
        );
        doc(root, "f.md", "local-f", "superseded", DECISION);
        doc(root, "drafts/g.md", "local-g", "accepted", DECISION);
        let h = pair(
            root,
            "h.md",
            "Version the API in its path",
            "MUST: Put the API version in the path.",
            &[],
            false,
        );
        let save = |path: &Path, outcome: Outcome, id: &str| {
            let text = std::fs::read_to_string(path).unwrap();
            let entry = Entry::new(&text, outcome, Some(id));
            assert!(record::save(
                records.path(),
                &key(),
                &source_path(root, path),
                entry
            ));
        };
        // b.md went up with this text; c.md and d.md changed after they went
        // up, c.md's decision a draft still and d.md's accepted since.
        save(&b, Outcome::Draft, NEW_B);
        save(&c, Outcome::Draft, NEW_I);
        // d.md and h.md went up as drafts an earlier build left waiting for
        // the default branch; h.md is unchanged, and its draft is listed
        // though it looks just like the file.
        save(&d, Outcome::Unconfirmed, KAFKA);
        save(&h, Outcome::Unconfirmed, NEW_H);
        let file = std::fs::read_dir(records.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.matches("\"unconfirmed\"").count(), 2, "{text}");
        std::fs::write(
            &file,
            text.replace("\"unconfirmed\"", "\"waits-for-merge\""),
        )
        .unwrap();
        for path in [&c, &d] {
            let text = std::fs::read_to_string(path).unwrap();
            std::fs::write(path, text.replace("Why.", "Why, now.")).unwrap();
        }
        let decisions = [
            decision(NEW_B, "Publish events to Kafka", "draft"),
            decision(NEW_I, "Write structured logs", "draft"),
            decision(KAFKA, "Serve the API over HTTP", "active"),
            decision(SYNCED, "Cache with Redis", "draft"),
            decision(NEW_A, "Keep a changelog", "active"),
            decision(NEW_H, "Version the API in its path", "draft"),
        ];
        let listed = unsent_paths(root, &decisions, ORG, REPO, TODAY, Some(records.path()));
        // e.md looks like decision NEW_A, the Redis file is named for one,
        // f.md doesn't govern, and drafts/ is left out.
        assert_eq!(listed, ["docs/adr/a.md", "docs/adr/c.md", "docs/adr/h.md"]);
        assert!(e.exists() && a.exists());

        // A skip holds nothing back: once the decision e.md looked like is
        // archived, e.md is listed with the very text a run skipped.
        let text = std::fs::read_to_string(&e).unwrap();
        let skipped = Entry::new(&text, Outcome::Skipped, None);
        assert!(record::save(
            records.path(),
            &key(),
            &source_path(root, &e),
            skipped
        ));
        let mut lapsed = decisions.to_vec();
        lapsed[4] = decision(NEW_A, "Keep a changelog", "archived");
        let listed = unsent_paths(root, &lapsed, ORG, REPO, TODAY, Some(records.path()));
        assert_eq!(
            listed,
            [
                "docs/adr/a.md",
                "docs/adr/c.md",
                "docs/adr/e.md",
                "docs/adr/h.md"
            ]
        );

        // With no record, for another repository or in an empty config
        // directory, each file sent before looks like the decision it
        // became.
        let config = tempdir().unwrap();
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", config.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        for repo in ["another-repository", REPO] {
            let listed = unsent_paths(root, &decisions, ORG, repo, TODAY, None);
            assert_eq!(listed, ["docs/adr/a.md"], "{repo}");
        }
    }

    #[test]
    fn exec_create_all_prints_text_or_json() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let tmp = tempdir().unwrap();
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let server = mockito::Server::new();
        // An empty root holds no file with an ADR header, so nothing is sent
        // either way.
        let repo = tempdir().unwrap();
        for json in [false, true] {
            let mut args = all_args(&server);
            args.root = Some(repo.path().to_path_buf());
            args.api.json = json;
            assert!(exec_create_all(&args).is_ok());
            // Signed in, `create` hands `--all` to the run.
            assert!(super::super::cloud::exec_create(&args).is_ok());
        }
    }
}
