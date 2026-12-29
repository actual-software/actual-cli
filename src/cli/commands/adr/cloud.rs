//! The `actual adr` commands that act on the organization's decisions in
//! Actual AI: list, show, create, update and the lifecycle actions. Each one
//! reads the decisions as the web app does and runs the web app's workflow on
//! them ([`workflow`]) before it sends a change.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::telemetry::{self, Creation, Reviewed};
use super::{
    a_person_decides, content_from_flags, json_text, missing_level, pick_repo, rule_spelling,
    runtime, save_status, session, Repo, RepoPick, Session,
};
use crate::adr::context_file::{self, js_trim, ContextFile};
use crate::adr::files::{self, DecisionFile, RenameOutcome};
use crate::adr::overlap::{find_overlaps, ExistingDecision};
use crate::adr::workflow::{self, DecisionEdit, LevelEdit, Listed, PolicyEdit};
use crate::api::adr_types::{
    CreateRequest, Decision, DecisionAction, DecisionList, DecisionState, ImportRequest,
    LifecycleAction, NewDecision, SaveStatus, WebDecision,
};
use crate::cli::args::{
    AdrCreateArgs, AdrIdArgs, AdrListArgs, AdrRejectArgs, AdrShowArgs, AdrUpdateArgs,
};
use crate::cli::commands::sync::resolve_cwd;
use crate::cli::ui::theme;
use crate::error::{sanitize_server_lines, sanitize_server_text, ActualError};
use crate::rules::types::RuleLevel;

// ── reading ────────────────────────────────────────────────────────────────

/// The organization's decisions in the web app's lists, for one repository
/// when `repo` is given.
async fn read(session: &Session, repo: Option<&str>) -> Result<Vec<Listed>, ActualError> {
    let response = session
        .client
        .read_decisions(&session.org_id, repo, None)
        .await?;
    Ok(workflow::listed(response))
}

/// The decisions as `list` prints them, for one repository when `repo` is
/// given.
pub(super) async fn decisions(
    session: &Session,
    repo: Option<&str>,
) -> Result<Vec<Decision>, ActualError> {
    Ok(read(session, repo)
        .await?
        .iter()
        .map(workflow::view)
        .collect())
}

/// The decision `id` names in the organization: by its own id, or by one of
/// an AI-grouped decision's rows.
async fn find(session: &Session, id: &str) -> Result<Listed, ActualError> {
    let rows = read(session, None).await?;
    workflow::find(&rows, id)
        .cloned()
        .ok_or_else(|| not_found(id))
}

fn not_found(id: &str) -> ActualError {
    ActualError::AdrNotFound(format!(
        "No decision in your organization has the id {}.",
        sanitize_server_text(id)
    ))
}

// ── list ───────────────────────────────────────────────────────────────────

pub(super) fn exec_list(args: &AdrListArgs) -> Result<(), ActualError> {
    let text = runtime()?.block_on(run_list(args, &resolve_cwd()))?;
    print!("{text}");
    Ok(())
}

async fn run_list(args: &AdrListArgs, dir: &Path) -> Result<String, ActualError> {
    let session = session(&args.api).await?;
    let (repo, scope) = match pick_repo(&session, args.repo.as_deref(), dir).await? {
        RepoPick::Chosen(repo) => {
            let label = sanitize_server_text(&repo.label);
            (Some(repo.id), label)
        }
        RepoPick::Unresolved(reason) | RepoPick::Ambiguous(reason) => {
            if !args.api.json {
                eprintln!(
                    "{} Listing the whole organization: {reason}.",
                    theme::hint("adr")
                );
            }
            (None, "your organization".to_string())
        }
    };
    let matching = decisions(&session, repo.as_deref())
        .await?
        .into_iter()
        .filter(|decision| {
            args.state
                .is_none_or(|state| decision.state == state.as_str())
        })
        .collect();
    let page = workflow::page(matching, args.limit, args.offset);
    Ok(if args.api.json {
        format!("{}\n", json_text(&page))
    } else {
        render_list(&page, &scope, args.offset)
    })
}

pub(super) fn render_list(page: &DecisionList, scope: &str, offset: u64) -> String {
    if page.decisions.is_empty() {
        return format!("No decisions in {scope}.\n");
    }
    let shown = page.decisions.len() as u64;
    let mut out = format!(
        "{} in {scope}: {}-{} of {}\n",
        theme::heading("Decisions"),
        offset + 1,
        offset + shown,
        page.total
    );
    for decision in &page.decisions {
        let count = decision.policies.len();
        let _ = write!(
            out,
            "\n  {}\n    {} · {} · {count} {}\n",
            sanitize_server_text(&decision.title),
            sanitize_server_text(&decision.id),
            sanitize_server_text(&decision.state),
            if count == 1 { "policy" } else { "policies" },
        );
    }
    if let Some(next) = page.next_offset {
        let _ = write!(
            out,
            "\nMore: `actual adr list --offset {next}` with the same options.\n"
        );
    }
    out
}

// ── show ───────────────────────────────────────────────────────────────────

pub(super) fn exec_show(args: &AdrShowArgs) -> Result<(), ActualError> {
    let text = runtime()?.block_on(run_show(args))?;
    print!("{text}");
    Ok(())
}

async fn run_show(args: &AdrShowArgs) -> Result<String, ActualError> {
    let session = session(&args.api).await?;
    let decision = workflow::view(&find(&session, &args.id).await?);
    Ok(if args.api.json {
        format!("{}\n", json_text(&decision))
    } else {
        render_decision(&decision, None)
    })
}

/// A decision as `show` prints it, with the file it came from signed out.
pub(super) fn render_decision(decision: &Decision, file: Option<&str>) -> String {
    let clean = |text: &str| sanitize_server_text(text);
    let mut out = format!("{}\n", theme::heading(clean(&decision.title)));
    let mut row = |label: &str, value: String| {
        let _ = writeln!(out, "  {label:<12} {value}");
    };
    row("ID:", clean(&decision.id));
    row(
        "State:",
        format!("{} ({})", clean(&decision.state), clean(&decision.status)),
    );
    if let Some(file) = file {
        row("File:", clean(file));
    }
    if decision.kind == "group" {
        row("Kind:", "AI-grouped".to_string());
    }
    if let Some(repo) = &decision.repo_unique_id {
        row("Repository:", clean(repo));
    }
    if !decision.date.is_empty() {
        row("Date:", clean(&decision.date));
    }
    if let Some(category) = &decision.category {
        row("Category:", clean(&category.name));
    }
    row("Scope:", scope_text(decision));
    if let Some(base) = &decision.base_adr_id {
        row("Changes:", clean(base));
    }
    if let Some(open) = decision
        .open_version_id
        .as_ref()
        .filter(|open| **open != decision.id)
    {
        row("Open change:", clean(open));
    }
    if let Some(context) = decision.context.as_deref().filter(|c| !c.trim().is_empty()) {
        out.push_str("\nContext\n");
        for point in sanitize_server_lines(context)
            .lines()
            .filter(|l| !l.trim().is_empty())
        {
            let _ = writeln!(out, "  - {}", point.trim());
        }
    }
    out.push_str("\nPolicies\n");
    for policy in &decision.policies {
        let _ = writeln!(
            out,
            "  {:<10} {}\n             id {}",
            policy.level.picked().map_or("WAIVED", rule_spelling),
            clean(&policy.statement),
            clean(&policy.id)
        );
    }
    out
}

/// The decision's scope in words: the whole repository, or its paths, an
/// excluded one keeping its `!` in front of the root.
fn scope_text(decision: &Decision) -> String {
    match &decision.scope {
        Some(scope) if !scope.paths.is_empty() => {
            let root = scope.root.trim_end_matches('/');
            scope
                .paths
                .iter()
                .map(|path| match (root, path.strip_prefix('!')) {
                    ("." | "", _) => sanitize_server_text(path),
                    (_, Some(excluded)) => sanitize_server_text(&format!("!{root}/{excluded}")),
                    (_, None) => sanitize_server_text(&format!("{root}/{path}")),
                })
                .collect::<Vec<_>>()
                .join(", ")
        }
        Some(scope) if scope.root != "." && !scope.root.is_empty() => {
            sanitize_server_text(&scope.root)
        }
        _ => "the whole repository".to_string(),
    }
}

// ── create ─────────────────────────────────────────────────────────────────

/// The decision `create` saved.
#[derive(Debug, Serialize)]
pub(super) struct Created {
    pub(super) adr_id: String,
    /// `accepted` or `draft`, as it was saved.
    pub(super) status: String,
    pub(super) title: String,
    pub(super) repo_unique_id: String,
}

/// What `adr create` did, for `--json`.
#[derive(Debug, Serialize)]
pub(super) struct CreateOutcome {
    #[serde(flatten)]
    pub(super) created: Created,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) files: Option<RenameOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scope_problem: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) publish_problem: Option<String>,
    /// The status the sent files had, when the save gave them another.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) local_status_was: Option<String>,
}

pub(super) fn exec_create(args: &AdrCreateArgs) -> Result<(), ActualError> {
    if args.all {
        return super::batch::exec_create_all(args);
    }
    if args.deciders.is_some() {
        return Err(ActualError::AdrPathway(
            "`--deciders` writes a decision file's Deciders line, and a decision in Actual AI \
             has none. Signed in, `create` saves to Actual AI, so leave it out."
                .to_string(),
        ));
    }
    let run = telemetry::Run::start();
    let mut creation = Creation::cloud(args.file.is_some());
    let dir = args.root.clone().unwrap_or_else(resolve_cwd);
    let result = runtime().and_then(|rt| {
        rt.block_on(run_create_noting(
            args,
            &dir,
            a_person_decides(),
            &mut creation,
        ))
    });
    telemetry::report_create(&run, &creation, &result);
    print!("{}", result?);
    Ok(())
}

/// The decision `create` sends, and the local file it came from.
struct Outgoing {
    doc: ContextFile,
    file: Option<DecisionFile>,
}

/// Read what `create` would send, before anything goes out. A relative
/// `--file` is read from `dir`. Actual AI checks the decision itself when it
/// saves it, but its create route takes no decision without a policy.
fn outgoing(args: &AdrCreateArgs, dir: &Path) -> Result<Outgoing, ActualError> {
    let Some(path) = &args.file else {
        let title = args.title().unwrap_or_default();
        let doc = content_from_flags(title, &args.content)?;
        if doc.policies.is_empty() {
            return Err(ActualError::AdrInvalid {
                reasons: vec![
                    "Add at least one policy with `--policy \"LEVEL: statement\"`.".to_string(),
                ],
            });
        }
        return Ok(Outgoing { doc, file: None });
    };
    let file = files::read_decision_file(&dir.join(path))?;
    let parsed = context_file::parse(&file.body).map_err(|reason| ActualError::AdrInvalid {
        reasons: vec![reason],
    })?;
    Ok(Outgoing {
        doc: parsed.doc,
        file: Some(file),
    })
}

/// The title a save stores: trimmed, or `Untitled` when blank.
fn stored_title(doc: &ContextFile) -> String {
    let title = js_trim(&doc.title);
    if title.is_empty() { "Untitled" } else { title }.to_string()
}

/// Run `create` without noting what it did, for `normalize --push` and the
/// tests.
pub(super) async fn run_create(
    args: &AdrCreateArgs,
    dir: &Path,
    interactive: bool,
) -> Result<String, ActualError> {
    let mut creation = Creation::cloud(args.file.is_some());
    run_create_noting(args, dir, interactive, &mut creation).await
}

/// Run `create`, noting in `creation` what it read and what it saved.
async fn run_create_noting(
    args: &AdrCreateArgs,
    dir: &Path,
    interactive: bool,
    creation: &mut Creation,
) -> Result<String, ActualError> {
    let status = save_status(args.status, interactive);
    creation.status = status.as_str().to_string();
    let outgoing = outgoing(args, dir)?;
    creation.policies = outgoing.doc.policies.len();
    // A pushed file names its own repository through the checkout it sits in.
    let root: PathBuf = match &outgoing.file {
        Some(file) => files::root_of(&file.path).unwrap_or_else(|| dir.to_path_buf()),
        None => dir.to_path_buf(),
    };
    let session = session(&args.api).await?;
    let repo = match pick_repo(&session, args.repo.as_deref(), &root).await? {
        RepoPick::Chosen(repo) => repo,
        RepoPick::Unresolved(reason) | RepoPick::Ambiguous(reason) => {
            return Err(ActualError::AdrRepoRequired(format!(
                "Couldn't tell which repository in Actual AI the decision belongs to: {reason}."
            )))
        }
    };
    if !args.allow_duplicate {
        check_for_duplicates(&session, &repo, &outgoing).await?;
    }
    let outcome = match &outgoing.file {
        None => create_from_flags(&session, &repo, &outgoing.doc, status, &args.scope).await?,
        Some(file) => create_from_file(&session, &repo, &root, file, &outgoing.doc, status).await?,
    };
    creation.status.clone_from(&outcome.created.status);
    creation.partial = outcome.scope_problem.is_some() || outcome.publish_problem.is_some();
    creation.id = Some(outcome.created.adr_id.clone());
    Ok(if args.api.json {
        format!("{}\n", json_text(&outcome))
    } else {
        render_created(&outcome, &repo)
    })
}

/// Save a decision built from flags in one request, as the web app's New
/// Decision does: a draft, or an active decision that governs at once. With
/// a scope it is saved as a draft, given the scope, then published when it
/// was to be accepted, as a file's decision is.
async fn create_from_flags(
    session: &Session,
    repo: &Repo,
    doc: &ContextFile,
    status: SaveStatus,
    scope: &[String],
) -> Result<CreateOutcome, ActualError> {
    let staged = if scope.is_empty() {
        status
    } else {
        SaveStatus::Draft
    };
    let adr = NewDecision {
        title: doc.title.clone(),
        context: (!doc.context.is_empty()).then(|| doc.context.join("\n")),
        policies: doc.policies.iter().map(|p| p.statement.clone()).collect(),
        policy_levels: doc.policies.iter().map(|p| p.level).collect(),
        status: (staged == SaveStatus::Draft).then_some("draft"),
    };
    let adr_id = session
        .client
        .create_decision(&CreateRequest {
            organization_id: session.org_id.clone(),
            repo_unique_id: repo.id.clone(),
            adr,
        })
        .await?;
    let finished = if scope.is_empty() {
        Finished {
            saved: status,
            scope_problem: None,
            publish_problem: None,
        }
    } else {
        scope_and_publish(
            session,
            repo,
            &adr_id,
            scope,
            status == SaveStatus::Accepted,
        )
        .await
    };
    Ok(CreateOutcome {
        created: Created {
            adr_id,
            status: finished.saved.as_str().to_string(),
            title: stored_title(doc),
            repo_unique_id: repo.id.clone(),
        },
        files: None,
        scope_problem: finished.scope_problem,
        publish_problem: finished.publish_problem,
        local_status_was: None,
    })
}

/// How the steps after a draft's save ended: the status the decision has
/// now, and what failed with how to finish it.
#[derive(Debug)]
struct Finished {
    saved: SaveStatus,
    scope_problem: Option<String>,
    publish_problem: Option<String>,
}

/// Set `paths` as the scope of the draft just saved as `adr_id`, then
/// publish it when `publish` asks. A step that fails leaves a draft, and its
/// problem says how to finish.
async fn scope_and_publish(
    session: &Session,
    repo: &Repo,
    adr_id: &str,
    paths: &[String],
    publish: bool,
) -> Finished {
    let id = sanitize_server_text(adr_id);
    let scope_problem = if paths.is_empty() {
        None
    } else {
        set_scope(session, repo, adr_id, paths)
            .await
            .err()
            .map(|e| {
                let flags: Vec<String> = paths
                    .iter()
                    .map(|path| format!("--scope '{path}'"))
                    .collect();
                let mut problem = format!(
                    "The decision was saved, but its scope wasn't set ({e}). Run `actual adr \
                     update {id} {}` to set it.",
                    flags.join(" ")
                );
                if publish {
                    let _ = write!(
                        problem,
                        " It stays a draft until then; `actual adr publish {id}` publishes it."
                    );
                }
                problem
            })
    };
    let publish_problem = if publish && scope_problem.is_none() {
        let write = workflow::publish_write(adr_id, &session.org_id);
        session.client.write_decision(&write).await.err().map(|e| {
            format!(
                "The decision was saved as a draft, but publishing it failed ({e}). Run \
                 `actual adr publish {id}` to publish it."
            )
        })
    } else {
        None
    };
    let saved = if publish && scope_problem.is_none() && publish_problem.is_none() {
        SaveStatus::Accepted
    } else {
        SaveStatus::Draft
    };
    Finished {
        saved,
        scope_problem,
        publish_problem,
    }
}

/// Save a decision file as the web app's Import does, which keeps the whole
/// document and always saves a draft; then finish the save as
/// [`finish_file_save`] does. Only an accepted save renames the pair, so a
/// draft leaves both files as they were.
async fn create_from_file(
    session: &Session,
    repo: &Repo,
    root: &Path,
    file: &DecisionFile,
    doc: &ContextFile,
    status: SaveStatus,
) -> Result<CreateOutcome, ActualError> {
    let imported = session
        .client
        .import_decision(&ImportRequest {
            organization_id: session.org_id.clone(),
            repo_unique_id: repo.id.clone(),
            markdown: file.body.clone(),
            source_path: None,
        })
        .await?;
    Ok(finish_file_save(session, repo, root, file, doc, status, &imported.adr_id).await)
}

/// After a file's import as `adr_id`: set the scope its header names, and
/// publish it for an accepted save. A step that fails leaves a draft and
/// says how to finish. A save that ends accepted then gives the pair the
/// names the repository sync gives the decision. A draft keeps its files as
/// they were: a file under `docs/adr/` stays accepted, and the sync deletes
/// a merged file named for a draft.
pub(super) async fn finish_file_save(
    session: &Session,
    repo: &Repo,
    root: &Path,
    file: &DecisionFile,
    doc: &ContextFile,
    status: SaveStatus,
    adr_id: &str,
) -> CreateOutcome {
    let paths = file
        .meta
        .as_ref()
        .map(|meta| meta.paths.clone())
        .unwrap_or_default();
    let finished = scope_and_publish(
        session,
        repo,
        adr_id,
        &paths,
        status == SaveStatus::Accepted,
    )
    .await;
    let saved = finished.saved;
    let title = stored_title(doc);
    let files = (saved == SaveStatus::Accepted)
        .then(|| files::rename_pair(root, file, adr_id, &title, saved.as_str()));
    let local_status_was = file
        .meta
        .as_ref()
        .and_then(|meta| meta.status.clone())
        .filter(|was| {
            was != saved.as_str()
                && files
                    .as_ref()
                    .is_some_and(|files| !files.renamed.is_empty())
        });
    CreateOutcome {
        created: Created {
            adr_id: adr_id.to_string(),
            status: saved.as_str().to_string(),
            title,
            repo_unique_id: repo.id.clone(),
        },
        files,
        scope_problem: finished.scope_problem,
        publish_problem: finished.publish_problem,
        local_status_was,
    }
}

/// Give a just-saved decision the scope `paths`, as the web app's Edit does:
/// read the decision, then save it whole with the new paths.
async fn set_scope(
    session: &Session,
    repo: &Repo,
    adr_id: &str,
    paths: &[String],
) -> Result<(), ActualError> {
    let rows = read(session, Some(&repo.id)).await?;
    let listed = workflow::find(&rows, adr_id).ok_or_else(|| {
        ActualError::AdrNotFound(format!(
            "the saved decision {} isn't in the repository's decisions",
            sanitize_server_text(adr_id)
        ))
    })?;
    listed.check_write_id(adr_id)?;
    let edit = DecisionEdit {
        scope: Some(paths.to_vec()),
        ..DecisionEdit::default()
    };
    let write =
        workflow::edit_write(listed, &edit, &session.org_id).map_err(ActualError::AdrNotAllowed)?;
    session.client.write_decision(&write).await.map(|_| ())
}

/// Refuse to send a decision the repository already has: the file's own
/// decision, or one whose title or a policy overlaps it. Reading the
/// repository's decisions must succeed first, or nothing is sent.
async fn check_for_duplicates(
    session: &Session,
    repo: &Repo,
    outgoing: &Outgoing,
) -> Result<(), ActualError> {
    let existing = decisions(session, Some(&repo.id))
        .await
        .map_err(|e| match e {
            ActualError::NotLoggedIn | ActualError::AdrAccessDenied { .. } => e,
            other => ActualError::AdrNotSaved(format!(
                "Couldn't read the repository's decisions to check for duplicates, so nothing \
                 was sent: {other}"
            )),
        })?;
    refuse_duplicates(
        outgoing.file.as_ref().and_then(DecisionFile::adr_id),
        &outgoing.doc,
        &existing,
    )
}

fn refuse_duplicates(
    own_id: Option<&str>,
    doc: &ContextFile,
    existing: &[Decision],
) -> Result<(), ActualError> {
    if let Some(found) = own_id.and_then(|id| existing.iter().find(|d| d.id == id)) {
        let id = sanitize_server_text(&found.id);
        return Err(ActualError::AdrDuplicate {
            message: format!(
                "This file is already decision {id} in Actual AI (\"{}\", {}), so nothing was sent.",
                sanitize_server_text(&found.title),
                sanitize_server_text(&found.state)
            ),
            hint: format!("actual adr show {id}"),
        });
    }
    let candidates: Vec<ExistingDecision> = existing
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
    let policies: Vec<String> = doc.policies.iter().map(|p| p.statement.clone()).collect();
    let overlaps = find_overlaps(&doc.title, &policies, &candidates);
    if overlaps.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "This decision looks like {} the repository already has, so nothing was sent:",
        if overlaps.len() == 1 { "one" } else { "some" }
    );
    for overlap in &overlaps {
        let _ = write!(
            message,
            "\n  - {} \"{}\"",
            sanitize_server_text(&overlap.adr_id),
            sanitize_server_text(&overlap.title)
        );
    }
    Err(ActualError::AdrDuplicate {
        message,
        hint: "Run the same command with --allow-duplicate to save it anyway".to_string(),
    })
}

fn render_created(outcome: &CreateOutcome, repo: &Repo) -> String {
    let created = &outcome.created;
    let mut out = format!(
        "{} Saved \"{}\" in {} as {}: {}\n",
        theme::success(&theme::SUCCESS),
        sanitize_server_text(&created.title),
        sanitize_server_text(&repo.label),
        created.status,
        sanitize_server_text(&created.adr_id),
    );
    if created.status == "accepted" {
        out.push_str("`actual adr refresh` writes its rule file.\n");
    } else {
        let _ = writeln!(
            out,
            "It governs nothing in Actual AI until `actual adr publish {}`.",
            sanitize_server_text(&created.adr_id)
        );
    }
    if let Some(files) = &outcome.files {
        for renamed in &files.renamed {
            if renamed.from != renamed.to {
                let _ = writeln!(
                    out,
                    "  renamed {} -> {}",
                    renamed.from.display(),
                    renamed.to.display()
                );
            }
        }
        for problem in &files.problems {
            let _ = writeln!(out, "  {} {problem}", theme::warning("note:"));
        }
    }
    if let Some(was) = &outcome.local_status_was {
        let _ = writeln!(
            out,
            "  The local files now say {}, as Actual AI saved it (they said {}).",
            created.status,
            sanitize_server_text(was)
        );
    }
    for problem in [&outcome.scope_problem, &outcome.publish_problem]
        .into_iter()
        .flatten()
    {
        let _ = writeln!(out, "{} {problem}", theme::warning("warning:"));
    }
    out
}

// ── update ─────────────────────────────────────────────────────────────────

/// What `adr update` did, for `--json`: the change, and the decision read
/// back after it.
#[derive(Debug, Serialize)]
struct UpdateOutcome {
    update: DecisionAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<Decision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_back_problem: Option<String>,
}

pub(super) fn exec_update(args: &AdrUpdateArgs) -> Result<(), ActualError> {
    let run = telemetry::Run::start();
    let mut found = None;
    let result = runtime().and_then(|rt| rt.block_on(run_update(args, &mut found)));
    print_and_report(&run, telemetry::CLOUD, "update", found.as_ref(), result)
}

/// Print what a review command run on `pathway` returned, then report the
/// run.
pub(super) fn print_and_report(
    run: &telemetry::Run,
    pathway: &str,
    action: &str,
    found: Option<&Reviewed>,
    result: Result<String, ActualError>,
) -> Result<(), ActualError> {
    if let Ok(text) = &result {
        print!("{text}");
    }
    telemetry::report_review(run, pathway, action, found, &result);
    result.map(drop)
}

/// One `--policy` value for `update`: `LEVEL: statement`, with an optional
/// `<policy id>=` in front to keep that policy. A blank statement is refused
/// here, because the AI-grouped decisions' route drops it without an error.
fn parse_policy_edit(n: usize, text: &str) -> Result<PolicyEdit, String> {
    let kept = text.split_once('=').and_then(|(id, rest)| {
        let id = id.trim();
        if id.is_empty() || id.contains(char::is_whitespace) {
            return None;
        }
        let (level, statement) = RuleLevel::split_prefix(rest)?;
        Some(PolicyEdit {
            id: Some(id.to_string()),
            level,
            statement: statement.to_string(),
        })
    });
    let edit = match kept {
        Some(edit) => edit,
        None => {
            let (level, statement) =
                RuleLevel::split_prefix(text).ok_or_else(|| missing_level(n))?;
            PolicyEdit {
                id: None,
                level,
                statement: statement.to_string(),
            }
        }
    };
    if js_trim(&edit.statement).is_empty() {
        return Err(format!("Policy {n} has no statement."));
    }
    Ok(edit)
}

/// One `--level` value: `<policy id>=LEVEL`.
fn parse_level_edit(text: &str) -> Result<LevelEdit, String> {
    text.rsplit_once('=')
        .and_then(|(id, level)| {
            let id = id.trim();
            let level = RuleLevel::parse(level.trim())?;
            (!id.is_empty()).then(|| LevelEdit {
                id: id.to_string(),
                level,
            })
        })
        .ok_or_else(|| {
            format!(
                "`--level {text}` should be `<policy id>=LEVEL`, as `actual adr show` prints \
                 the ids, with LEVEL one of MUST, MUST NOT, SHOULD, SHOULD NOT or MAY."
            )
        })
}

/// The change the flags describe.
pub(super) fn update_edit(args: &AdrUpdateArgs) -> Result<DecisionEdit, ActualError> {
    let mut reasons = Vec::new();
    let policies: Vec<PolicyEdit> = args
        .policies
        .iter()
        .enumerate()
        .filter_map(|(i, text)| {
            parse_policy_edit(i + 1, text)
                .map_err(|e| reasons.push(e))
                .ok()
        })
        .collect();
    let levels: Vec<LevelEdit> = args
        .levels
        .iter()
        .filter_map(|text| parse_level_edit(text).map_err(|e| reasons.push(e)).ok())
        .collect();
    if args
        .title
        .as_deref()
        .is_some_and(|title| js_trim(title).is_empty())
    {
        reasons.insert(0, "Add a title.".to_string());
    }
    if !reasons.is_empty() {
        return Err(ActualError::AdrInvalid { reasons });
    }
    let scope = if args.clear_scope {
        Some(Vec::new())
    } else {
        (!args.scope.is_empty()).then(|| args.scope.clone())
    };
    Ok(DecisionEdit {
        title: args.title.clone(),
        context: (!args.context.is_empty()).then(|| args.context.join("\n")),
        policies: (!policies.is_empty()).then_some(policies),
        levels,
        scope,
    })
}

/// Never replay a write against a newer decision. Point to the replacement
/// change when the server knows it, otherwise the decision we read.
fn write_conflict(error: ActualError, id: &str) -> ActualError {
    let id = sanitize_server_text(id);
    match error {
        ActualError::AdrVersionChanged { open, .. } => {
            let target = open.unwrap_or(id);
            ActualError::AdrNotAllowed(format!(
                "This decision changed. Run `actual adr show {target}` before trying again."
            ))
        }
        ActualError::AdrOrderChanged => ActualError::AdrNotAllowed(format!(
            "The policy order changed. Run `actual adr show {id}` before editing again."
        )),
        other => other,
    }
}

/// Run `update`, setting `found` once the decision is found.
async fn run_update(
    args: &AdrUpdateArgs,
    found: &mut Option<Reviewed>,
) -> Result<String, ActualError> {
    let edit = update_edit(args)?;
    let session = session(&args.api).await?;
    let listed = find(&session, &args.id).await?;
    *found = Some(Reviewed::listed(&listed));
    listed.check_write_id(&args.id)?;
    let write = workflow::edit_write(&listed, &edit, &session.org_id)
        .map_err(ActualError::AdrNotAllowed)?;
    let target = listed.id();
    let saved_version = session
        .client
        .write_decision(&write)
        .await
        .map_err(|e| write_conflict(e, target))?;
    // An active decision keeps its rule ID. An edited draft or proposal has a new ID.
    let target = if listed.decision.open_version_id.as_deref() == Some(target) {
        saved_version.as_deref().unwrap_or(target)
    } else {
        target
    };
    let id = sanitize_server_text(target);
    // A policy-list edit can give the policies new ids, so read the
    // decision back for the next edit.
    let (decision, read_back_problem) = match find(&session, target).await {
        Ok(read_back) => (Some(workflow::view(&read_back)), None),
        Err(e) => (
            None,
            Some(format!(
                "The change was saved, but reading the decision back failed ({e}). Run \
                 `actual adr show {id}` before the next edit."
            )),
        ),
    };
    let outcome = UpdateOutcome {
        update: DecisionAction {
            success: true,
            adr_id: target.to_string(),
            reason_saved: None,
        },
        decision,
        read_back_problem,
    };
    if args.api.json {
        return Ok(format!("{}\n", json_text(&outcome)));
    }
    let mut out = format!("{} Updated {id}.\n", theme::success(&theme::SUCCESS));
    if let Some(decision) = &outcome.decision {
        out.push('\n');
        out.push_str(&render_decision(decision, None));
    }
    if let Some(problem) = &outcome.read_back_problem {
        let _ = writeln!(out, "{} {problem}", theme::warning("warning:"));
    }
    Ok(out)
}

// ── lifecycle and reject ───────────────────────────────────────────────────

pub(super) fn exec_lifecycle(args: &AdrIdArgs, action: LifecycleAction) -> Result<(), ActualError> {
    let run = telemetry::Run::start();
    let mut found = None;
    let result = runtime().and_then(|rt| rt.block_on(run_lifecycle(args, action, &mut found)));
    print_and_report(
        &run,
        telemetry::CLOUD,
        telemetry::command(action),
        found.as_ref(),
        result,
    )
}

/// Send `action`'s change for the decision, once its state allows it.
async fn change(
    session: &Session,
    listed: &Listed,
    action: LifecycleAction,
) -> Result<DecisionAction, ActualError> {
    let write = workflow::lifecycle_write(listed, action, &session.org_id)
        .map_err(ActualError::AdrNotAllowed)?;
    session
        .client
        .write_decision(&write)
        .await
        .map_err(|e| write_conflict(e, listed.id()))?;
    if action == LifecycleAction::Publish && write.route == "adr-group-action" {
        confirm_published(session, &listed.decision.id).await?;
    }
    Ok(DecisionAction {
        success: true,
        adr_id: listed.id().to_string(),
        reason_saved: None,
    })
}

/// Read an AI-grouped decision back after its publish. The group's accept
/// answers success even when it moves no row, so only a decision that reads
/// back active was published.
async fn confirm_published(session: &Session, id: &str) -> Result<(), ActualError> {
    let shown = sanitize_server_text(id);
    let problem = match find(session, id).await {
        Ok(read_back) if read_back.state == DecisionState::Active => return Ok(()),
        Ok(_) => format!("{shown} isn't active when read back, so it wasn't published"),
        Err(e) => {
            format!("reading {shown} back failed ({e}), so it isn't known whether it was published")
        }
    };
    Err(ActualError::AdrPublishUnconfirmed(format!(
        "Actual AI answered the publish, but {problem}. Run `actual adr show {shown}` to see \
         its state."
    )))
}

/// Accept or reject (`action`) what `id` names, setting `found` once the
/// decision is found, and return what was done with the decision it was
/// done to. A decision the read holds is changed once its state allows it
/// and, when it has a change waiting for review, only when `id` is that
/// change. From an API that keeps one row per rule, a change's ID the read
/// doesn't hold, such as one updated since it was shown, is sent as it is:
/// Actual AI accepts it only while it is still the change waiting for
/// review, and otherwise answers `version_changed`.
async fn review(
    session: &Session,
    id: &str,
    action: LifecycleAction,
    found: &mut Option<Reviewed>,
) -> Result<(DecisionAction, WebDecision), ActualError> {
    let verb = if action == LifecycleAction::Reject {
        "reject"
    } else {
        "accept"
    };
    let rows = read(session, None).await?;
    let (write, decision) = match workflow::find(&rows, id) {
        Some(listed) => {
            *found = Some(Reviewed::listed(listed));
            if let Some(refusal) = workflow::review_refusal(listed, id, verb) {
                return Err(refusal);
            }
            let write = workflow::lifecycle_write(listed, action, &session.org_id)
                .map_err(ActualError::AdrNotAllowed)?;
            (write, listed.decision.clone())
        }
        None if workflow::keeps_versions(&rows) => (
            workflow::version_review_write(id, action, &session.org_id),
            WebDecision {
                id: id.to_string(),
                ..WebDecision::default()
            },
        ),
        None => return Err(not_found(id)),
    };
    session
        .client
        .write_decision(&write)
        .await
        .map_err(|e| match e {
            ActualError::AdrVersionChanged { open, .. } => {
                ActualError::AdrVersionChanged { open, action: verb }
            }
            e => e,
        })?;
    let result = DecisionAction {
        success: true,
        adr_id: decision.id.clone(),
        reason_saved: None,
    };
    Ok((result, decision))
}

/// Run lifecycle `action`, setting `found` once the decision is found.
async fn run_lifecycle(
    args: &AdrIdArgs,
    action: LifecycleAction,
    found: &mut Option<Reviewed>,
) -> Result<String, ActualError> {
    let session = session(&args.api).await?;
    let mut grouped = false;
    let result = if matches!(action, LifecycleAction::Accept | LifecycleAction::Reject) {
        review(&session, &args.id, action, found).await?.0
    } else {
        let listed = find(&session, &args.id).await?;
        *found = Some(Reviewed::listed(&listed));
        if action == LifecycleAction::Publish && listed.state == DecisionState::Draft {
            listed.check_write_id(&args.id)?;
        }
        grouped = workflow::is_group(&listed.decision);
        change(&session, &listed, action).await?
    };
    if args.api.json {
        return Ok(format!("{}\n", json_text(&result)));
    }
    let id = sanitize_server_text(&result.adr_id);
    let done = match action {
        LifecycleAction::Publish => format!("Published {id}"),
        LifecycleAction::Unpublish => format!("Moved {id} back to draft"),
        LifecycleAction::Archive if grouped => {
            format!("Archived {id}. A grouped decision can't be restored yet")
        }
        LifecycleAction::Archive => {
            format!("Archived {id}. `actual adr restore {id}` brings it back")
        }
        LifecycleAction::Restore => format!("Restored {id}"),
        LifecycleAction::Accept => format!("Accepted {id}"),
        LifecycleAction::Reject => format!("Rejected {id}"),
    };
    Ok(format!("{} {done}.\n", theme::success(&theme::SUCCESS)))
}

pub(super) fn exec_reject(args: &AdrRejectArgs) -> Result<(), ActualError> {
    let run = telemetry::Run::start();
    let mut found = None;
    let result = runtime().and_then(|rt| rt.block_on(run_reject(args, &mut found)));
    print_and_report(&run, telemetry::CLOUD, "reject", found.as_ref(), result)
}

/// Reject a suggestion, then save the reason with it, as the web app does,
/// setting `found` once the decision is found.
async fn run_reject(
    args: &AdrRejectArgs,
    found: &mut Option<Reviewed>,
) -> Result<String, ActualError> {
    let session = session(&args.api).await?;
    let (mut result, decision) = review(&session, &args.id, LifecycleAction::Reject, found).await?;
    let feedback = workflow::rejection_feedback(&decision, &session.org_id, &args.reason);
    result.reason_saved = Some(session.client.write_decision(&feedback).await.is_ok());
    if args.api.json {
        return Ok(format!("{}\n", json_text(&result)));
    }
    let mut out = format!(
        "{} Rejected {}.\n",
        theme::success(&theme::SUCCESS),
        sanitize_server_text(&result.adr_id)
    );
    if result.reason_saved == Some(false) {
        let _ = writeln!(
            out,
            "{} The reason wasn't saved; add it in the web app.",
            theme::warning("warning:")
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{api, git_repo, sign_in, CONNECTED, ORG, REPO};
    use super::*;
    use crate::api::adr_types::{DecisionCategory, DecisionPolicy, DecisionScope};
    use crate::cli::args::{AdrApiOptions, AdrContentArgs};
    use crate::testutil::ENV_MUTEX;
    use mockito::Matcher;
    use serde_json::json;
    use tempfile::tempdir;

    const ADR: &str = "33333333-3333-4333-8333-333333333333";
    const TODAY: &str = "2026-11-11";
    const READ: &str = "/v1/gcp/product/decisions";

    /// A person's decision as the list read returns it, with `id` its own
    /// row.
    fn web_json(id: &str, title: &str, status: &str, policies: &[(&str, &str)]) -> String {
        let rules: Vec<String> = policies
            .iter()
            .enumerate()
            .map(|(i, (level, statement))| {
                format!(
                    r#"{{"id":"rule-{}","adrId":"{id}","level":"{level}","statement":"{statement}"}}"#,
                    i + 1
                )
            })
            .collect();
        format!(
            r#"{{"id":"{id}","date":"2026-11-02T09:00:00.000Z","title":"{title}","context":"Why.",
                "status":"{status}","scope":{{"root":".","paths":[]}},"sourceRepoUniqueId":"{REPO}",
                "schemaVersion":2,"policyRules":[{}],"candidateGroupId":"{id}",
                "memberAdrIds":["{id}"],"kind":"single","primaryAdrId":"{id}"}}"#,
            rules.join(",")
        )
    }

    fn read_body(adrs: &[String]) -> String {
        format!(
            r#"{{"adrs":[{}],"suggestions":[],"version":1,"repository_summaries":[]}}"#,
            adrs.join(",")
        )
    }

    /// The read every command but `list` and `create` makes: the whole
    /// organization.
    fn org_read() -> Matcher {
        Matcher::Exact(format!("organization_id={ORG}&include_summaries=false"))
    }

    fn repo_read() -> Matcher {
        Matcher::Exact(format!(
            "organization_id={ORG}&repository_id={REPO}&include_summaries=false"
        ))
    }

    fn block<T>(future: impl std::future::Future<Output = T>) -> T {
        runtime().unwrap().block_on(future)
    }

    fn sample_decision() -> Decision {
        Decision {
            id: ADR.to_string(),
            kind: "group".to_string(),
            repo_unique_id: Some(REPO.to_string()),
            title: "Use \u{1b}[31mPostgres".to_string(),
            state: "active".to_string(),
            status: "accepted".to_string(),
            date: "2026-11-02".to_string(),
            context: Some("First.\n\nSecond.".to_string()),
            policies: vec![DecisionPolicy {
                id: format!("{ADR}:rule-1"),
                level: crate::api::adr_types::WebLevel::Level(RuleLevel::MustNot),
                statement: "Skip it.".to_string(),
                policy_id: None,
            }],
            scope: Some(DecisionScope {
                root: "backend".to_string(),
                paths: vec!["src/**".to_string(), "!src/gen/**".to_string()],
            }),
            category: Some(DecisionCategory {
                id: "c".to_string(),
                name: "Storage".to_string(),
                path: "storage".to_string(),
            }),
            base_adr_id: Some("base-1".to_string()),
            open_version_id: None,
            merged_ids: Vec::new(),
        }
    }

    // ── list ──

    #[test]
    fn list_names_the_repository_it_listed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", READ)
            .match_header("authorization", "Bearer tok")
            .match_query(repo_read())
            .with_status(200)
            .with_body(read_body(&[
                web_json(
                    ADR,
                    "Use Postgres",
                    "accepted",
                    &[("MUST", "Store data in it.")],
                ),
                web_json("d2", "Page reads", "draft", &[]),
                web_json("d3", "Cache reads", "created-from-user", &[]),
                web_json("d4", "Log reads", "accepted", &[]),
            ]))
            .create();
        let args = AdrListArgs {
            repo: Some(REPO.to_string()),
            state: Some(crate::api::adr_types::DecisionState::Active),
            limit: 2,
            offset: 0,
            api: api(&server),
        };
        let text = block(run_list(&args, tmp.path())).unwrap();
        mock.assert();
        assert!(text.contains(&format!("in {REPO}: 1-2 of 3")), "{text}");
        assert!(text.contains("Use Postgres") && text.contains("Cache reads"));
        assert!(!text.contains("Page reads"), "{text}");
        assert!(text.contains("1 policy"));
        assert!(text.contains("0 policies"));
        assert!(text.contains("actual adr list --offset 2"));
    }

    #[test]
    fn list_without_a_known_repository_reads_the_organization() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(read_body(&[]))
            .expect(2)
            .create();
        let mut args = AdrListArgs {
            repo: None,
            state: None,
            limit: 50,
            offset: 0,
            api: api(&server),
        };
        let text = block(run_list(&args, tmp.path())).unwrap();
        assert_eq!(text, "No decisions in your organization.\n");
        args.api.json = true;
        let json = block(run_list(&args, tmp.path())).unwrap();
        assert!(json.contains("\"total\": 0"), "{json}");
        mock.assert();
    }

    #[test]
    fn list_signed_out_stops_before_any_request() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _g1 = crate::testutil::EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = crate::testutil::EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        let _no_token = crate::testutil::EnvGuard::remove("ACTUAL_TOKEN");
        let args = AdrListArgs {
            repo: None,
            state: None,
            limit: 50,
            offset: 0,
            api: AdrApiOptions::default(),
        };
        assert!(matches!(
            block(run_list(&args, tmp.path())),
            Err(ActualError::NotLoggedIn)
        ));
    }

    // ── show ──

    #[test]
    fn show_prints_the_decision_or_its_json() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(read_body(&[
                web_json("d0", "Other", "accepted", &[]),
                web_json(
                    ADR,
                    "Use Postgres",
                    "draft",
                    &[("SHOULD_NOT", "Use MySQL.")],
                ),
            ]))
            .expect(2)
            .create();
        let mut args = AdrShowArgs {
            id: ADR.to_string(),
            api: api(&server),
        };
        let text = block(run_show(&args)).unwrap();
        assert!(text.contains("SHOULD NOT"), "{text}");
        assert!(text.contains(&format!("id {ADR}:rule-1")));
        assert!(text.contains("State:       draft (draft)"), "{text}");
        args.api.json = true;
        let json = block(run_show(&args)).unwrap();
        assert!(json.contains("\"level\": \"SHOULD_NOT\""), "{json}");
    }

    #[test]
    fn show_finds_an_ai_group_by_a_row_and_names_an_unknown_id() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(
                r#"{"adrs":[],"suggestions":[{"id":"g1","date":"","title":"Page reads","status":"suggested",
                    "policyRules":[{"id":"R-1","adrId":"m1","level":"MUST","statement":"Page."}],
                    "candidateGroupId":"g1","memberAdrIds":["m1"],"kind":"group","primaryAdrId":"m1"}]}"#,
            )
            .expect(2)
            .create();
        let mut args = AdrShowArgs {
            id: "m1".to_string(),
            api: api(&server),
        };
        let text = block(run_show(&args)).unwrap();
        assert!(text.contains("ID:          g1"), "{text}");
        assert!(text.contains("Kind:        AI-grouped"), "{text}");
        assert!(text.contains("id m1:R-1"));
        args.id = "nope".to_string();
        let err = block(run_show(&args)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrNotFound(m) if m == "No decision in your organization has the id nope."),
            "{err:?}"
        );
    }

    #[test]
    fn render_decision_shows_every_field_it_has() {
        let text = render_decision(&sample_decision(), None);
        assert!(!text.contains('\u{1b}'), "server text is cleaned: {text:?}");
        for expected in [
            "Kind:        AI-grouped",
            &format!("Repository:  {REPO}"),
            "Date:        2026-11-02",
            "Category:    Storage",
            "Scope:       backend/src/**, !backend/src/gen/**",
            "Changes:     base-1",
            "  - First.\n  - Second.\n",
            "MUST NOT   Skip it.",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }

        let mut bare = sample_decision();
        bare.kind = "single".to_string();
        bare.repo_unique_id = None;
        bare.date = String::new();
        bare.category = None;
        bare.base_adr_id = None;
        bare.context = Some("  ".to_string());
        bare.scope = None;
        let text = render_decision(&bare, None);
        assert!(
            !text.contains("Kind:") && !text.contains("Repository:") && !text.contains("Date:")
        );
        assert!(!text.contains("Context"));
        assert!(text.contains("Scope:       the whole repository"));
    }

    #[test]
    fn scope_text_reads_each_scope_shape() {
        let mut decision = sample_decision();
        decision.scope = Some(DecisionScope {
            root: ".".to_string(),
            paths: vec!["src/**".to_string()],
        });
        assert_eq!(scope_text(&decision), "src/**");
        decision.scope = Some(DecisionScope {
            root: "apps/web".to_string(),
            paths: Vec::new(),
        });
        assert_eq!(scope_text(&decision), "apps/web");
        decision.scope = Some(DecisionScope {
            root: ".".to_string(),
            paths: Vec::new(),
        });
        assert_eq!(scope_text(&decision), "the whole repository");
    }

    // ── create ──

    fn create_args(server: &mockito::Server) -> AdrCreateArgs {
        AdrCreateArgs {
            title_flag: Some("Use Postgres for storage".to_string()),
            content: AdrContentArgs {
                context: vec!["We need one relational store.".to_string()],
                policies: vec!["MUST: Store relational data in Postgres.".to_string()],
            },
            repo: Some(REPO.to_string()),
            api: api(server),
            ..AdrCreateArgs::default()
        }
    }

    fn created_body() -> String {
        format!(
            r#"{{"success":true,"data":{{"id":"{ADR}","date":"d","title":"Use Postgres for storage","status":"draft"}}}}"#
        )
    }

    #[test]
    fn create_from_flags_checks_for_duplicates_then_sends_once() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let list = server
            .mock("GET", READ)
            .match_query(repo_read())
            .with_status(200)
            .with_body(read_body(&[web_json(
                "d9",
                "Cache every read",
                "accepted",
                &[("MAY", "Cache reads.")],
            )]))
            .create();
        let create = server
            .mock("POST", "/v1/gcp/product/adr-create")
            .match_body(Matcher::Json(json!({
                "organization_id": ORG,
                "repo_unique_id": REPO,
                "adr": {
                    "title": "Use Postgres for storage",
                    "context": "We need one relational store.",
                    "policies": ["Store relational data in Postgres."],
                    "policyLevels": ["MUST"],
                    "status": "draft"
                }
            })))
            .with_status(200)
            .with_body(created_body())
            .expect(1)
            .create();
        let text = block(run_create(&create_args(&server), tmp.path(), false)).unwrap();
        list.assert();
        create.assert();
        assert!(text.contains(&format!("as draft: {ADR}")), "{text}");
        assert!(text.contains(&format!("actual adr publish {ADR}")));
    }

    #[test]
    fn create_from_flags_with_a_scope_saves_a_draft_scopes_it_then_publishes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let create = server
            .mock("POST", "/v1/gcp/product/adr-create")
            .match_body(Matcher::PartialJson(json!({"adr": {"status": "draft"}})))
            .with_status(200)
            .with_body(created_body())
            .expect(1)
            .create();
        let read = server
            .mock("GET", READ)
            .match_query(repo_read())
            .with_status(200)
            .with_body(read_body(&[web_json(
                ADR,
                "Use Postgres for storage",
                "draft",
                &[("MUST", "Store relational data in Postgres.")],
            )]))
            .expect(1)
            .create();
        let scope = server
            .mock("POST", "/v1/gcp/product/adr-group-update")
            .match_body(Matcher::PartialJson(json!({
                "group_id": ADR,
                "content": {"scope": {"root": ".", "paths": ["src/**"]}}
            })))
            .with_status(200)
            .with_body(format!(
                r#"{{"success":true,"members":[{{"adr_id":"{ADR}"}}]}}"#
            ))
            .expect(1)
            .create();
        let publish = server
            .mock("POST", "/v1/gcp/product/adr-publish")
            .match_body(Matcher::Json(
                json!({"organization_id": ORG, "adr_id": ADR}),
            ))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .expect(1)
            .create();
        let args = AdrCreateArgs {
            scope: vec!["src/**".to_string()],
            allow_duplicate: true,
            ..create_args(&server)
        };
        let text = block(run_create(&args, tmp.path(), true)).unwrap();
        create.assert();
        read.assert();
        scope.assert();
        publish.assert();
        assert!(text.contains("as accepted"), "{text}");
    }

    #[test]
    fn create_at_a_terminal_saves_an_active_decision_and_prints_json() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let create = server
            .mock("POST", "/v1/gcp/product/adr-create")
            .match_body(Matcher::Json(json!({
                "organization_id": ORG,
                "repo_unique_id": REPO,
                "adr": {
                    "title": "  ",
                    "policies": ["Store relational data in Postgres."],
                    "policyLevels": ["MUST"]
                }
            })))
            .with_status(200)
            .with_body(created_body())
            .expect(2)
            .create();
        let mut args = create_args(&server);
        args.allow_duplicate = true;
        args.title = Some("  ".to_string());
        args.content.context.clear();
        let text = block(run_create(&args, tmp.path(), true)).unwrap();
        assert!(text.contains("\"Untitled\""), "{text}");
        assert!(text.contains("as accepted"), "{text}");
        assert!(
            text.contains("`actual adr refresh` writes its rule file.\n"),
            "{text}"
        );
        assert!(!text.contains("pull request"), "{text}");
        args.api.json = true;
        let json = block(run_create(&args, tmp.path(), true)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            (value["adr_id"].as_str(), value["status"].as_str()),
            (Some(ADR), Some("accepted"))
        );
        assert!(value.get("files").is_none());
        create.assert();
    }

    #[test]
    fn create_refuses_a_likely_duplicate_and_sends_nothing() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(repo_read())
            .with_status(200)
            .with_body(read_body(&[web_json(
                "d1",
                "Use Postgres for storage",
                "accepted",
                &[("MUST", "Store relational data in Postgres.")],
            )]))
            .create();
        let create = server
            .mock("POST", "/v1/gcp/product/adr-create")
            .expect(0)
            .create();
        let err = block(run_create(&create_args(&server), tmp.path(), true)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrDuplicate { message, hint }
                if message.contains("d1 \"Use Postgres for storage\"")
                    && hint.contains("--allow-duplicate")),
            "{err:?}"
        );
        create.assert();
    }

    #[test]
    fn create_fails_closed_when_the_duplicate_check_cannot_read() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let list = server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(500)
            .create();
        let create = server
            .mock("POST", "/v1/gcp/product/adr-create")
            .expect(0)
            .create();
        let err = block(run_create(&create_args(&server), tmp.path(), true)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrNotSaved(m)
                if m == "Couldn't read the repository's decisions to check for duplicates, so \
                         nothing was sent: API request failed: HTTP 500 Internal Server Error"),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), 3);
        list.remove();
        server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(401)
            .create();
        let err = block(run_create(&create_args(&server), tmp.path(), true)).unwrap_err();
        assert!(matches!(err, ActualError::NotLoggedIn), "{err:?}");
        create.assert();
    }

    #[test]
    fn create_needs_a_repository() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let server = mockito::Server::new();
        let mut args = create_args(&server);
        args.repo = None;
        let err = block(run_create(&args, tmp.path(), true)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrRepoRequired(message) if message.contains("isn't in Actual AI yet")),
            "{err:?}"
        );
    }

    #[test]
    fn create_reads_its_input_before_signing_in() {
        let mut args = create_args(&mockito::Server::new());
        args.content.policies = vec!["Store data.".to_string()];
        // No sign-in is set up: the policy without a level fails first.
        let err = block(run_create(&args, Path::new("."), true)).unwrap_err();
        assert!(matches!(err, ActualError::AdrInvalid { .. }), "{err:?}");

        // Flags with no policy at all: the create route takes none.
        args.content.policies.clear();
        let err = block(run_create(&args, Path::new("."), true)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrInvalid { reasons }
                if reasons == &["Add at least one policy with `--policy \"LEVEL: statement\"`."]),
            "{err:?}"
        );

        let tmp = tempdir().unwrap();
        let bad = tmp.path().join("bad.md");
        std::fs::write(&bad, "# Title only\n").unwrap();
        args.file = Some(bad);
        let err = block(run_create(&args, tmp.path(), true)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrInvalid { reasons } if reasons[0].contains("No policies found")),
            "{err:?}"
        );
    }

    /// Write a pair with `adr new` into `root`, as a person at a terminal would.
    fn new_pair(root: &Path, scope: &[&str]) -> PathBuf {
        let args = AdrCreateArgs {
            title: Some("Use Postgres for storage".to_string()),
            content: AdrContentArgs {
                context: vec!["We need one relational store.".to_string()],
                policies: vec!["MUST: Store relational data in Postgres.".to_string()],
            },
            scope: scope.iter().map(|s| s.to_string()).collect(),
            status: Some(SaveStatus::Accepted),
            root: Some(root.to_path_buf()),
            allow_duplicate: true,
            ..AdrCreateArgs::default()
        };
        super::super::local::write_new(&args, root, TODAY, None)
            .unwrap()
            .decision_file
    }

    fn file_args(server: &mockito::Server, file: PathBuf) -> AdrCreateArgs {
        AdrCreateArgs {
            file: Some(file),
            api: api(server),
            ..AdrCreateArgs::default()
        }
    }

    fn imported_body() -> String {
        format!(r#"{{"success":true,"adr_id":"{ADR}"}}"#)
    }

    #[test]
    fn create_from_a_file_imports_it_sets_its_scope_and_publishes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo_dir = tempdir().unwrap();
        git_repo(
            repo_dir.path(),
            Some("https://github.com/actual-software/actual-cli"),
        );
        let doc = new_pair(repo_dir.path(), &["src/**"]);
        let markdown = crate::adr::files::read_decision_file(&doc).unwrap().body;
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        let saved = web_json(
            ADR,
            "Use Postgres for storage",
            "draft",
            &[("MUST", "Store relational data in Postgres.")],
        );
        let reads = server
            .mock("GET", READ)
            .match_query(repo_read())
            .with_status(200)
            .with_body(read_body(&[saved]))
            .expect(2)
            .create();
        let import = server
            .mock("POST", "/v1/gcp/product/adr-import")
            .match_body(Matcher::Json(json!({
                "organization_id": ORG,
                "repo_unique_id": REPO,
                "markdown": markdown,
            })))
            .with_status(200)
            .with_body(imported_body())
            .expect(1)
            .create();
        let scope = server
            .mock("POST", "/v1/gcp/product/adr-group-update")
            .match_body(Matcher::PartialJson(json!({
                "group_id": ADR,
                "content": {"title": "Use Postgres for storage", "scope": {"root": ".", "paths": ["src/**"]}}
            })))
            .with_status(200)
            .with_body(format!(r#"{{"success":true,"members":[{{"adr_id":"{ADR}"}}]}}"#))
            .expect(1)
            .create();
        let publish = server
            .mock("POST", "/v1/gcp/product/adr-publish")
            .match_body(Matcher::Json(
                json!({"organization_id": ORG, "adr_id": ADR}),
            ))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .expect(1)
            .create();
        let args = AdrCreateArgs {
            allow_duplicate: false,
            ..file_args(&server, doc.clone())
        };
        // The file's own checkout names the repository, wherever the command runs.
        let err = block(run_create(&args, tmp.path(), true)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrDuplicate { message, .. } if message.contains("looks like one")),
            "the saved copy reads as a likely duplicate: {err:?}"
        );
        let args = AdrCreateArgs {
            allow_duplicate: true,
            ..args
        };
        let text = block(run_create(&args, tmp.path(), true)).unwrap();
        reads.assert();
        import.assert();
        scope.assert();
        publish.assert();
        assert!(!doc.exists());
        assert!(
            text.contains("in actual-software/actual-cli as accepted"),
            "{text}"
        );
        assert!(text.contains("renamed"), "{text}");
        assert!(!text.contains("warning"), "{text}");
        let moved = crate::adr::files::find_rule_file(repo_dir.path(), ADR);
        assert!(moved.is_some(), "the rule file now names the new id");
    }

    #[test]
    fn create_from_a_relative_file_with_no_terminal_saves_a_draft_and_leaves_the_files() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let repo_dir = tempdir().unwrap();
        git_repo(
            repo_dir.path(),
            Some("https://github.com/actual-software/actual-cli"),
        );
        let doc = new_pair(repo_dir.path(), &[]);
        let relative = doc.strip_prefix(repo_dir.path()).unwrap().to_path_buf();
        let before = decision_and_rule_files(repo_dir.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(read_body(&[]))
            .expect(1)
            .create();
        let import = server
            .mock("POST", "/v1/gcp/product/adr-import")
            .with_status(200)
            .with_body(imported_body())
            .expect(1)
            .create();
        let publish = server
            .mock("POST", "/v1/gcp/product/adr-publish")
            .expect(0)
            .create();
        let text = block(run_create(
            &file_args(&server, relative),
            repo_dir.path(),
            false,
        ))
        .unwrap();
        import.assert();
        publish.assert();
        assert!(
            text.contains("in actual-software/actual-cli as draft"),
            "{text}"
        );
        // Both files stay as they were, accepted under their own names.
        assert!(
            !text.contains("renamed") && !text.contains("now say"),
            "{text}"
        );
        assert_eq!(decision_and_rule_files(repo_dir.path()), before);
    }

    /// Every file under `root`'s `docs/adr/` and `.actual/`, with its bytes.
    fn decision_and_rule_files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut dirs = vec![root.join("docs/adr"), root.join(".actual")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push((path.clone(), std::fs::read(&path).unwrap()));
                }
            }
        }
        files.sort();
        assert!(files.len() >= 2, "{files:?}");
        files
    }

    #[test]
    fn create_from_a_file_leaves_a_draft_when_its_scope_is_not_set() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let root = tmp.path().join("repo");
        let doc = new_pair(&root, &["src/**", "!src/gen/**"]);
        let mut server = mockito::Server::new();
        server
            .mock("POST", "/v1/gcp/product/adr-import")
            .with_status(200)
            .with_body(imported_body())
            .create();
        let reads = server
            .mock("GET", READ)
            .match_query(repo_read())
            .with_status(200)
            .with_body(read_body(&[]))
            .expect(1)
            .create();
        let publish = server
            .mock("POST", "/v1/gcp/product/adr-publish")
            .expect(0)
            .create();
        let args = AdrCreateArgs {
            status: Some(SaveStatus::Accepted),
            repo: Some(REPO.to_string()),
            allow_duplicate: true,
            ..file_args(&server, doc)
        };
        let text = block(run_create(&args, tmp.path(), false)).unwrap();
        reads.assert();
        publish.assert();
        assert!(text.contains("as draft"), "{text}");
        assert!(
            text.contains("isn't in the repository's decisions"),
            "{text}"
        );
        assert!(
            text.contains("--scope 'src/**' --scope '!src/gen/**'"),
            "{text}"
        );
        assert!(
            text.contains(&format!("`actual adr publish {ADR}` publishes it")),
            "{text}"
        );
    }

    #[test]
    fn create_from_a_file_reports_a_publish_that_failed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let root = tmp.path().join("repo");
        let doc = new_pair(&root, &[]);
        let mut server = mockito::Server::new();
        server
            .mock("POST", "/v1/gcp/product/adr-import")
            .with_status(200)
            .with_body(imported_body())
            .create();
        server
            .mock("POST", "/v1/gcp/product/adr-publish")
            .with_status(500)
            .with_body(r#"{"error":"internal_error","message":"failed to publish draft ADR"}"#)
            .create();
        let mut args = AdrCreateArgs {
            status: Some(SaveStatus::Accepted),
            repo: Some(REPO.to_string()),
            allow_duplicate: true,
            ..file_args(&server, doc)
        };
        args.api.json = true;
        let json = block(run_create(&args, tmp.path(), false)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["status"], "draft");
        assert!(
            value["publish_problem"]
                .as_str()
                .unwrap()
                .contains(&format!("Run `actual adr publish {ADR}`")),
            "{json}"
        );
        // A draft leaves both files as they were.
        assert!(value.get("files").is_none(), "{json}");
        assert!(value.get("local_status_was").is_none(), "{json}");
    }

    #[test]
    fn create_refuses_a_file_that_is_already_a_decision() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let root = tmp.path().join("repo");
        let doc = new_pair(&root, &[]);
        let own_id = crate::adr::files::read_decision_file(&doc)
            .unwrap()
            .adr_id()
            .unwrap()
            .to_string();
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(read_body(&[web_json(
                &own_id,
                "Renamed since",
                "deleted",
                &[],
            )]))
            .create();
        let args = AdrCreateArgs {
            repo: Some(REPO.to_string()),
            ..file_args(&server, doc)
        };
        let err = block(run_create(&args, tmp.path(), true)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrDuplicate { message, hint }
                if message.contains("already decision")
                    && message.contains("archived")
                    && *hint == format!("actual adr show {own_id}")),
            "{err:?}"
        );
    }

    #[test]
    fn refuse_duplicates_ignores_archived_decisions() {
        let mut archived = sample_decision();
        archived.id = "d1".to_string();
        archived.title = "Use Postgres for storage".to_string();
        archived.state = "archived".to_string();
        let doc = ContextFile {
            title: "Use Postgres for storage".to_string(),
            ..ContextFile::default()
        };
        assert!(refuse_duplicates(None, &doc, std::slice::from_ref(&archived)).is_ok());
        let mut active = archived.clone();
        active.state = "active".to_string();
        let mut second = active.clone();
        second.id = "d2".to_string();
        let err = refuse_duplicates(Some("other"), &doc, &[active, second]).err();
        assert!(
            matches!(&err, Some(ActualError::AdrDuplicate { message, .. }) if message.contains("looks like some")),
            "{err:?}"
        );
    }

    #[test]
    fn render_created_skips_unmoved_files_and_lists_problems() {
        let outcome = CreateOutcome {
            created: Created {
                adr_id: ADR.to_string(),
                status: "accepted".to_string(),
                title: "Use Postgres".to_string(),
                repo_unique_id: REPO.to_string(),
            },
            files: Some(RenameOutcome {
                renamed: vec![crate::adr::files::Renamed {
                    from: PathBuf::from("same.md"),
                    to: PathBuf::from("same.md"),
                }],
                problems: vec!["No rule file".to_string()],
            }),
            scope_problem: Some("scope".to_string()),
            publish_problem: Some("publish".to_string()),
            local_status_was: Some("draft".to_string()),
        };
        let text = render_created(
            &outcome,
            &Repo {
                id: REPO.to_string(),
                label: "o/r".to_string(),
            },
        );
        assert!(!text.contains("renamed"), "{text}");
        assert!(text.contains("No rule file"));
        assert!(
            text.contains("warning: scope\n") && text.contains("warning: publish\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "The local files now say accepted, as Actual AI saved it (they said draft)."
            ),
            "{text}"
        );
    }

    // ── update ──

    #[test]
    fn parse_policy_edit_reads_an_optional_id() {
        let kept = parse_policy_edit(1, "d1:rule-1=MUST NOT: Skip it.").unwrap();
        assert_eq!(kept.id.as_deref(), Some("d1:rule-1"));
        assert_eq!(kept.level, RuleLevel::MustNot);
        assert_eq!(kept.statement, "Skip it.");
        let new = parse_policy_edit(2, "SHOULD: Set x=1 first.").unwrap();
        assert_eq!(new.id, None);
        assert_eq!(new.statement, "Set x=1 first.");
        let odd = parse_policy_edit(3, "MAY:x=1").unwrap();
        assert_eq!((odd.id, odd.level), (None, RuleLevel::May));
        assert!(parse_policy_edit(4, "=MUST: no id").is_err());
        assert!(parse_policy_edit(5, "Just prose.")
            .unwrap_err()
            .starts_with("Policy 5 "));
        for blank in ["MUST:  ", "d1:rule-1=MAY: \u{3000}"] {
            assert_eq!(
                parse_policy_edit(6, blank).unwrap_err(),
                "Policy 6 has no statement.",
                "{blank:?}"
            );
        }
    }

    #[test]
    fn parse_level_edit_needs_an_id_and_a_level() {
        let edit = parse_level_edit("d1:rule-2=should not").unwrap();
        assert_eq!(edit.id, "d1:rule-2");
        assert_eq!(edit.level, RuleLevel::ShouldNot);
        for bad in ["d1:rule-2", "=MUST", "d1=LOUD"] {
            assert!(parse_level_edit(bad).unwrap_err().contains(bad), "{bad}");
        }
    }

    fn update_args(server: &mockito::Server) -> AdrUpdateArgs {
        AdrUpdateArgs {
            id: ADR.to_string(),
            title: None,
            context: Vec::new(),
            policies: Vec::new(),
            levels: Vec::new(),
            scope: Vec::new(),
            clear_scope: false,
            api: api(server),
        }
    }

    #[test]
    fn update_edit_holds_only_what_the_flags_set() {
        let server = mockito::Server::new();
        let mut args = update_args(&server);
        args.title = Some("T".to_string());
        args.context = vec!["One.".to_string(), "Two.".to_string()];
        args.policies = vec!["MUST: A.".to_string()];
        args.scope = vec!["src/**".to_string()];
        let edit = update_edit(&args).unwrap();
        assert_eq!(edit.context.as_deref(), Some("One.\nTwo."));
        assert_eq!(edit.policies.unwrap().len(), 1);
        assert!(edit.levels.is_empty());
        assert_eq!(edit.scope.unwrap(), ["src/**"]);

        let mut args = update_args(&server);
        args.clear_scope = true;
        args.levels = vec!["d1:rule-1=MAY".to_string()];
        let edit = update_edit(&args).unwrap();
        assert!(edit.scope.unwrap().is_empty());
        assert_eq!(edit.levels[0].level, RuleLevel::May);
        assert_eq!(
            (edit.title, edit.context, edit.policies),
            (None, None, None)
        );

        let mut args = update_args(&server);
        args.policies = vec!["no level".to_string()];
        args.levels = vec!["bad".to_string()];
        let err = update_edit(&args).err();
        assert!(
            matches!(&err, Some(ActualError::AdrInvalid { reasons }) if reasons.len() == 2),
            "{err:?}"
        );

        // A blank title is refused before anything is sent; an empty
        // context is kept, so the save clears the context.
        let mut args = update_args(&server);
        args.title = Some(" \u{A0}".to_string());
        args.context = vec![String::new()];
        let err = update_edit(&args).err();
        assert!(
            matches!(&err, Some(ActualError::AdrInvalid { reasons }) if reasons == &["Add a title."]),
            "{err:?}"
        );
        args.title = None;
        assert_eq!(update_edit(&args).unwrap().context.as_deref(), Some(""));
    }

    #[test]
    fn update_saves_the_whole_decision_and_reads_it_back() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let reads = server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(read_body(&[web_json(
                ADR,
                "New title",
                "accepted",
                &[("MUST", "A.")],
            )]))
            .expect(4)
            .create();
        let update = server
            .mock("POST", "/v1/gcp/product/adr-group-update")
            .match_body(Matcher::Json(json!({
                "organization_id": ORG,
                "group_id": ADR,
                "content": {
                    "title": "New title",
                    "context": "Why.",
                    "scope": {"root": ".", "paths": []},
                    "schemaVersion": 2,
                    "policyRules": [{"adrId": ADR, "statement": "A.", "level": "MUST"}]
                }
            })))
            .with_status(200)
            .with_body(format!(
                r#"{{"success":true,"members":[{{"adr_id":"{ADR}"}}]}}"#
            ))
            .expect(2)
            .create();
        let mut args = update_args(&server);
        args.title = Some("New title".to_string());
        let text = block(run_update(&args, &mut None)).unwrap();
        assert!(text.contains(&format!("Updated {ADR}.")), "{text}");
        assert!(text.contains("New title"));
        args.api.json = true;
        let json = block(run_update(&args, &mut None)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["decision"]["title"], "New title");
        assert_eq!(value["update"], json!({"success": true, "adr_id": ADR}));
        reads.assert();
        update.assert();
    }

    #[test]
    fn update_says_when_the_read_back_failed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let listed = read_body(&[web_json(ADR, "T", "draft", &[("MUST", "A.")])]);
        // The first read finds the decision; the read back after the change fails.
        let read = server
            .mock("GET", READ)
            .match_query(org_read())
            .with_body_from_request(move |_| {
                match reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => listed.clone().into(),
                    _ => b"not json".to_vec(),
                }
            })
            .expect(2)
            .create();
        server
            .mock("POST", "/v1/gcp/product/adr-group-update")
            .with_status(200)
            .with_body(r#"{"success":true,"members":[]}"#)
            .create();
        let mut args = update_args(&server);
        args.levels = vec![format!("{ADR}:rule-1=SHOULD")];
        let text = block(run_update(&args, &mut None)).unwrap();
        read.assert();
        assert!(text.contains(&format!("actual adr show {ADR}")), "{text}");
    }

    #[test]
    fn update_sends_nothing_for_a_bad_flag_or_an_archived_decision() {
        let mut args = update_args(&mockito::Server::new());
        args.policies = vec!["nope".to_string()];
        assert!(matches!(
            block(run_update(&args, &mut None)),
            Err(ActualError::AdrInvalid { .. })
        ));

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(read_body(&[web_json(
                ADR,
                "T",
                "deleted",
                &[("MUST", "A.")],
            )]))
            .create();
        let write = server
            .mock("POST", "/v1/gcp/product/adr-group-update")
            .expect(0)
            .create();
        let mut args = update_args(&server);
        args.title = Some("U".to_string());
        let err = block(run_update(&args, &mut None)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrNotAllowed(m) if m.starts_with("An archived decision")),
            "{err:?}"
        );
        write.assert();
    }

    // ── lifecycle and reject ──

    #[test]
    fn lifecycle_actions_send_their_route_and_say_what_they_did() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let cases = [
            (
                LifecycleAction::Publish,
                "draft",
                "adr-publish",
                "Published",
            ),
            (
                LifecycleAction::Unpublish,
                "accepted",
                "adr-move-to-draft",
                "back to draft",
            ),
            (
                LifecycleAction::Archive,
                "accepted",
                "adr-archive",
                "actual adr restore",
            ),
            (
                LifecycleAction::Restore,
                "archived-draft",
                "adr-restore",
                "Restored",
            ),
            (
                LifecycleAction::Accept,
                "suggested",
                "adr-accept",
                "Accepted",
            ),
            (LifecycleAction::Reject, "updated", "adr-reject", "Rejected"),
        ];
        for (action, status, route, expected) in cases {
            let mut server = mockito::Server::new();
            server
                .mock("GET", READ)
                .match_query(org_read())
                .with_status(200)
                .with_body(read_body(&[web_json(ADR, "T", status, &[("MUST", "A.")])]))
                .create();
            let write = server
                .mock("POST", format!("/v1/gcp/product/{route}").as_str())
                .with_status(200)
                .with_body(r#"{"success":true}"#)
                .expect(2)
                .create();
            let mut args = AdrIdArgs {
                id: ADR.to_string(),
                api: api(&server),
            };
            let text = block(run_lifecycle(&args, action, &mut None)).unwrap();
            assert!(text.contains(expected), "{text}");
            args.api.json = true;
            let json = block(run_lifecycle(&args, action, &mut None)).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json).unwrap(),
                json!({"success": true, "adr_id": ADR})
            );
            write.assert();
        }
    }

    #[test]
    fn deleting_a_grouped_decision_offers_no_restore() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(
                r#"{"adrs":[{"id":"g1","date":"","title":"Page reads","status":"accepted",
                    "policyRules":[{"id":"R-1","adrId":"m1","level":"MUST","statement":"Page."}],
                    "candidateGroupId":"g1","memberAdrIds":["m1","m2"],"kind":"group",
                    "primaryAdrId":"m1"}],"suggestions":[]}"#,
            )
            .create();
        let archive = server
            .mock("POST", "/v1/gcp/product/adr-group-action")
            .match_body(Matcher::Json(
                json!({"organization_id": ORG, "source_candidate_id": "g1", "action": "archive"}),
            ))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .create();
        let args = AdrIdArgs {
            id: "m2".to_string(),
            api: api(&server),
        };
        let text = block(run_lifecycle(&args, LifecycleAction::Archive, &mut None)).unwrap();
        assert_eq!(
            text,
            format!(
                "{} Archived g1. A grouped decision can't be restored yet.\n",
                theme::success(&theme::SUCCESS)
            )
        );
        archive.assert();
    }

    /// The organization's read, holding AI group g1 of m1 and m2 in `status`.
    fn group_read(status: &str) -> String {
        format!(
            r#"{{"adrs":[{{"id":"g1","date":"","title":"Page reads","status":"{status}",
                "policyRules":[{{"id":"R-1","adrId":"m1","level":"MUST","statement":"Page."}}],
                "candidateGroupId":"g1","memberAdrIds":["m1","m2"],"kind":"group",
                "primaryAdrId":"m1"}}],"suggestions":[]}}"#
        )
    }

    /// A server for one grouped publish: its first read finds g1 a draft, the
    /// read back after g1's accept answers `read_back`, and the accept answers
    /// success. Returns the server, then the read and accept mocks.
    fn grouped_publish_server(
        read_back: String,
    ) -> (mockito::ServerGuard, mockito::Mock, mockito::Mock) {
        let mut server = mockito::Server::new();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let draft = group_read("draft");
        let read = server
            .mock("GET", READ)
            .match_query(org_read())
            .with_body_from_request(move |_| {
                match reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => draft.clone().into(),
                    _ => read_back.clone().into(),
                }
            })
            .expect(2)
            .create();
        let accept = server
            .mock("POST", "/v1/gcp/product/adr-group-action")
            .match_body(Matcher::Json(
                json!({"organization_id": ORG, "source_candidate_id": "g1", "action": "accept"}),
            ))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .create();
        (server, read, accept)
    }

    #[test]
    fn a_grouped_publish_is_read_back_and_fails_unless_active() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        // The first read finds the draft; the read back after the accept finds
        // it published, still a draft, or can't be parsed.
        let cases = [
            (group_read("accepted"), "Published g1."),
            (group_read("draft"), "g1 isn't active when read back"),
            ("not json".to_string(), "reading g1 back failed"),
        ];
        for (read_back, expected) in cases {
            let (server, read, accept) = grouped_publish_server(read_back);
            let args = AdrIdArgs {
                id: "m2".to_string(),
                api: api(&server),
            };
            let text = match block(run_lifecycle(&args, LifecycleAction::Publish, &mut None)) {
                Ok(text) => text,
                Err(err) => {
                    assert!(
                        matches!(err, ActualError::AdrPublishUnconfirmed(_)),
                        "{err:?}"
                    );
                    assert!(err
                        .to_string()
                        .ends_with("`actual adr show g1` to see its state."));
                    err.to_string()
                }
            };
            assert!(text.contains(expected), "{text}");
            read.assert();
            accept.assert();
        }
    }

    /// A grouped `publish`, end to end through `adr::exec`, sends one review
    /// event naming the group and the rows its accept covers: `succeeded`
    /// when the read back finds it active, and `failed` with the command's
    /// exit code when it doesn't or can't be read.
    #[cfg(feature = "telemetry")]
    #[test]
    fn a_grouped_publish_sends_one_event_with_its_outcome() {
        use super::super::telemetry::tests::{own, sending_to_a_file};
        use crate::cli::commands::brief_telemetry::tests::take_captured;
        use clap::Parser;
        use serde_json::Value;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let _telemetry = sending_to_a_file(tmp.path());
        let cases = [
            (group_read("accepted"), "succeeded", 0),
            (group_read("draft"), "failed", 3),
            ("not json".to_string(), "failed", 3),
        ];
        for (read_back, outcome, code) in cases {
            let (server, read, accept) = grouped_publish_server(read_back);
            let url = server.url();
            let argv = ["adr", "publish", "m2", "--api-url", url.as_str()];
            let result = super::super::exec(&crate::cli::args::AdrArgs::parse_from(argv));
            assert_eq!(
                result.as_ref().err().map_or(0, ActualError::exit_code),
                code
            );
            let records = take_captured();
            assert_eq!(records.len(), 1, "{outcome}");
            assert_eq!(
                records[0]["eventName"],
                crate::telemetry::otlp::ADR_REVIEWED
            );
            assert_eq!(
                Value::Object(own(&records[0])),
                json!({
                    "actual.adr.review.action": "publish",
                    "actual.adr.review.pathway": "cloud",
                    "actual.adr.review.prior_status": "draft",
                    "actual.adr.decision_id": "g1",
                    "actual.adr.review.grouped": true,
                    "actual.adr.review.group_rows": 2,
                    "actual.adr.command.outcome": outcome,
                    "actual.adr.command.exit_code": code,
                    "actual.adr.command.stdin_is_terminal": super::super::interactive(),
                }),
                "{outcome}"
            );
            read.assert();
            accept.assert();
        }
    }

    #[test]
    fn a_change_the_state_does_not_allow_sends_nothing() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(read_body(&[web_json(ADR, "T", "accepted", &[])]))
            .create();
        let write = server
            .mock("POST", Matcher::Regex("^/v1/gcp/product/adr-".to_string()))
            .expect(0)
            .create();
        let args = AdrIdArgs {
            id: ADR.to_string(),
            api: api(&server),
        };
        let err = block(run_lifecycle(&args, LifecycleAction::Publish, &mut None)).unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrNotAllowed(m) if m.ends_with("this decision is active.")),
            "{err:?}"
        );
        let reject = AdrRejectArgs {
            id: ADR.to_string(),
            reason: "r".to_string(),
            api: api(&server),
        };
        let err = block(run_reject(&reject, &mut None)).unwrap_err();
        assert!(matches!(err, ActualError::AdrNotAllowed(_)), "{err:?}");
        write.assert();
    }

    #[test]
    fn reject_saves_the_reason_and_warns_when_it_could_not() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(read_body(&[web_json(
                ADR,
                "T",
                "suggested",
                &[("MUST", "A.")],
            )]))
            .create();
        let reject = server
            .mock("POST", "/v1/gcp/product/adr-reject")
            .match_body(Matcher::Json(
                json!({"organization_id": ORG, "suggestion_id": ADR}),
            ))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .expect(3)
            .create();
        let saved = server
            .mock("POST", "/v1/gcp/product/adr-rejection-feedback")
            .match_body(Matcher::Json(
                json!({"organization_id": ORG, "adr_id": ADR, "reason": "We use MySQL."}),
            ))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .expect(1)
            .create();
        let mut args = AdrRejectArgs {
            id: ADR.to_string(),
            reason: "We use MySQL.".to_string(),
            api: api(&server),
        };
        let text = block(run_reject(&args, &mut None)).unwrap();
        assert_eq!(
            text,
            format!("{} Rejected {ADR}.\n", theme::success(&theme::SUCCESS))
        );
        saved.assert();
        saved.remove();
        server
            .mock("POST", "/v1/gcp/product/adr-rejection-feedback")
            .with_status(404)
            .with_body(r#"{"error":"not_found","message":"ADR not found or not accessible"}"#)
            .create();
        let text = block(run_reject(&args, &mut None)).unwrap();
        assert!(text.contains("reason wasn't saved"), "{text}");
        args.api.json = true;
        let json = block(run_reject(&args, &mut None)).unwrap();
        assert!(json.contains("\"reason_saved\": false"), "{json}");
        reject.assert();
    }

    /// Each command's exec wrapper, end to end through `adr::exec`.
    #[test]
    fn exec_wrappers_print_what_the_commands_return() {
        use clap::Parser;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(read_body(&[
                web_json(ADR, "T", "draft", &[("MUST", "A.")]),
                web_json("s1", "S", "suggested", &[("MUST", "B.")]),
            ]))
            .create();
        server
            .mock("POST", Matcher::Regex("^/v1/gcp/product/adr-".to_string()))
            .with_status(200)
            .with_body(format!(
                r#"{{"success":true,"data":{{"id":"{ADR}","date":"d"}},"members":[]}}"#
            ))
            .create();
        let url = server.url();
        let runs: Vec<Vec<&str>> = vec![
            vec!["list", "--repo", REPO],
            vec!["show", ADR],
            vec![
                "create",
                "--title",
                "Brand new thing",
                "--context",
                "Why.",
                "--policy",
                "MUST: Do the new thing.",
                "--repo",
                REPO,
            ],
            vec!["update", ADR, "--title", "T"],
            vec!["publish", ADR],
            vec!["reject", "s1", "--reason", "r"],
        ];
        for args in runs {
            let mut argv = vec!["actual", "adr"];
            argv.extend(args.iter().copied());
            argv.extend(["--api-url", url.as_str()]);
            let adr = crate::cli::args::AdrArgs::parse_from(&argv[1..]);
            super::super::exec(&adr).unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
        }
    }

    /// Each review command, end to end through `adr::exec`, sends one event
    /// naming the command, the decision it found and how the run ended, and
    /// nothing of the decision's content, the flags' text or the typed reason.
    #[cfg(feature = "telemetry")]
    #[test]
    fn review_commands_send_one_event_and_none_of_the_content() {
        use super::super::telemetry::tests::{own, sending_to_a_file};
        use crate::cli::commands::brief_telemetry::tests::take_captured;
        use clap::Parser;
        use serde_json::Value;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let _telemetry = sending_to_a_file(tmp.path());
        let decision = |id: &str, status: &str, group: &str, members: &[&str]| {
            json!({
                "id": id, "date": "", "status": status,
                "title": "Zeta-title", "context": "Zeta-context",
                "scope": {"root": "zeta-root", "paths": ["zeta/glob/**"]},
                "policyRules": [{"id": "rule-1", "adrId": members[0], "level": "MUST",
                                 "statement": "Zeta-policy"}],
                "candidateGroupId": group, "memberAdrIds": members,
                "primaryAdrId": members[0],
            })
        };
        let body = json!({
            "adrs": [
                decision("a1", "accepted", "a1", &["a1"]),
                decision("s1", "suggested", "s1", &["s1"]),
                decision("g1", "suggested", "g1", &["m1", "m2"]),
            ],
            "suggestions": [],
        });
        let mut server = mockito::Server::new();
        server
            .mock("GET", READ)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(body.to_string())
            .create();
        server
            .mock("POST", Matcher::Regex("^/v1/gcp/product/adr-".to_string()))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .create();
        let url = server.url();
        let runs: [(Vec<&str>, Value); 5] = [
            (
                vec!["reject", "s1", "--reason", "Zeta-reason"],
                json!(["reject", "s1", false, 0, "succeeded", 0]),
            ),
            (
                vec!["publish", "a1"],
                json!(["publish", "a1", false, 0, "refused", 3]),
            ),
            (
                vec!["accept", "m2"],
                json!(["accept", "g1", true, 2, "succeeded", 0]),
            ),
            (
                vec![
                    "update",
                    "a1",
                    "--title",
                    "Zeta-flag-title",
                    "--context",
                    "Zeta-flag-context",
                    "--policy",
                    "MUST: Zeta-flag-policy",
                    "--scope",
                    "zeta/flag/**",
                ],
                json!(["update", "a1", false, 0, "succeeded", 0]),
            ),
            (
                vec!["delete", "nope"],
                json!(["delete", "", false, 0, "failed", 3]),
            ),
        ];
        for (args, expected) in runs {
            let mut argv = vec!["actual", "adr"];
            argv.extend(args.iter().copied());
            argv.extend(["--api-url", url.as_str()]);
            let adr = crate::cli::args::AdrArgs::parse_from(&argv[1..]);
            let _ = super::super::exec(&adr);
            let records = take_captured();
            assert_eq!(records.len(), 1, "{argv:?}");
            assert_eq!(
                records[0]["eventName"],
                crate::telemetry::otlp::ADR_REVIEWED
            );
            let own = own(&records[0]);
            let got = json!([
                own["actual.adr.review.action"],
                own["actual.adr.decision_id"],
                own["actual.adr.review.grouped"],
                own["actual.adr.review.group_rows"],
                own["actual.adr.command.outcome"],
                own["actual.adr.command.exit_code"],
            ]);
            assert_eq!(got, expected, "{argv:?}");
            let sent = records[0].to_string().to_lowercase();
            assert!(!sent.contains("zeta"), "{argv:?} sent content: {sent}");
        }
    }

    /// A `create` run sends one event naming the decision it saved and its
    /// status and policy count. A run refused as a likely duplicate says so
    /// and names no decision. Neither sends the decision's text, and
    /// `--deciders`, which a signed-in `create` refuses before the run, sends
    /// nothing.
    #[cfg(feature = "telemetry")]
    #[test]
    fn create_sends_one_event_and_none_of_the_content() {
        use super::super::telemetry::tests::{own, sending_to_a_file};
        use crate::cli::commands::brief_telemetry::tests::take_captured;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let _telemetry = sending_to_a_file(tmp.path());
        let mut server = mockito::Server::new();
        let list = server
            .mock("GET", READ)
            .match_query(repo_read())
            .with_status(200)
            .with_body(read_body(&[]))
            .create();
        server
            .mock("POST", "/v1/gcp/product/adr-create")
            .with_status(200)
            .with_body(created_body())
            .create();
        let mut args = create_args(&server);
        args.status = Some(SaveStatus::Draft);

        exec_create(&args).unwrap();
        list.remove();
        server
            .mock("GET", READ)
            .match_query(repo_read())
            .with_status(200)
            .with_body(read_body(&[web_json(
                "d1",
                "Use Postgres for storage",
                "accepted",
                &[("MUST", "Store relational data in Postgres.")],
            )]))
            .create();
        assert!(exec_create(&args).is_err());
        args.deciders = Some("Ana".to_string());
        assert!(matches!(
            exec_create(&args),
            Err(ActualError::AdrPathway(_))
        ));

        let records = take_captured();
        assert_eq!(records.len(), 2);
        let expected = [
            ("succeeded", 0, ADR),
            (
                "duplicate",
                ActualError::AdrDuplicate {
                    message: String::new(),
                    hint: String::new(),
                }
                .exit_code(),
                "",
            ),
        ];
        for (record, (outcome, code, id)) in records.iter().zip(expected) {
            assert_eq!(record["eventName"], crate::telemetry::otlp::ADR_CREATED);
            let own = own(record);
            assert_eq!(
                serde_json::Value::Object(own),
                json!({
                    "actual.adr.create.target": "cloud",
                    "actual.adr.create.source": "flags",
                    "actual.adr.create.status": "draft",
                    "actual.adr.create.policies": 1,
                    "actual.adr.create.partial": false,
                    "actual.adr.decision_id": id,
                    "actual.adr.command.outcome": outcome,
                    "actual.adr.command.exit_code": code,
                    "actual.adr.command.stdin_is_terminal": super::super::interactive(),
                })
            );
            let sent = record.to_string().to_lowercase();
            assert!(!sent.contains("postgres"), "sent content: {sent}");
        }
    }

    /// `create --file` sends the status the decision was saved with, whether
    /// a step after the save failed, and the saved id: a publish that fails
    /// leaves an accepted file a draft and the save partial, and one that
    /// succeeds leaves it accepted and complete.
    #[cfg(feature = "telemetry")]
    #[test]
    fn create_from_a_file_sends_the_saved_status_partial_and_id() {
        use super::super::telemetry::tests::{own, sending_to_a_file};
        use crate::cli::commands::brief_telemetry::tests::take_captured;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let _telemetry = sending_to_a_file(tmp.path());
        let mut server = mockito::Server::new();
        server
            .mock("POST", "/v1/gcp/product/adr-import")
            .with_status(200)
            .with_body(imported_body())
            .create();
        let failing = server
            .mock("POST", "/v1/gcp/product/adr-publish")
            .with_status(500)
            .with_body(r#"{"error":"internal_error","message":"failed to publish draft ADR"}"#)
            .create();
        let api = api(&server);
        let args = |doc: PathBuf| AdrCreateArgs {
            file: Some(doc),
            title: None,
            content: AdrContentArgs::default(),
            status: Some(SaveStatus::Accepted),
            repo: Some(REPO.to_string()),
            allow_duplicate: true,
            api: api.clone(),
            ..AdrCreateArgs::default()
        };

        exec_create(&args(new_pair(&tmp.path().join("first"), &[]))).unwrap();
        failing.remove();
        server
            .mock("POST", "/v1/gcp/product/adr-publish")
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .create();
        exec_create(&args(new_pair(&tmp.path().join("second"), &[]))).unwrap();

        let records = take_captured();
        assert_eq!(records.len(), 2);
        for (record, (status, partial)) in
            records.iter().zip([("draft", true), ("accepted", false)])
        {
            assert_eq!(record["eventName"], crate::telemetry::otlp::ADR_CREATED);
            let own = own(record);
            assert_eq!(own["actual.adr.create.source"], "file");
            assert_eq!(own["actual.adr.create.status"], status);
            assert_eq!(own["actual.adr.create.partial"], partial);
            assert_eq!(own["actual.adr.decision_id"], ADR);
            assert_eq!(own["actual.adr.command.outcome"], "succeeded");
        }
    }

    // ── one row per rule: changes by version ID ──

    const RULE: &str = "44444444-4444-4444-8444-444444444444";
    const V1: &str = "55555555-5555-4555-8555-555555555551";
    const V2: &str = "55555555-5555-4555-8555-555555555552";

    /// A suggested rule as an API that keeps one row per rule reads it:
    /// identified by its change waiting for review, `open`.
    fn suggested_rule(open: &str) -> String {
        format!(
            r#"{{"id":"{open}","title":"Page reads","status":"suggested","ruleId":"{RULE}",
                "openVersionId":"{open}","primaryAdrId":"{open}","memberAdrIds":["{open}"],
                "kind":"single","sourceRepoUniqueId":"{REPO}","policyRules":[
                {{"id":"R-44444444-001","adrId":"{open}","policyId":"R-44444444-001",
                  "level":"MUST","statement":"Page every read."}}]}}"#
        )
    }

    fn read_with(
        server: &mut mockito::Server,
        adrs: &[String],
        suggestions: &[String],
    ) -> mockito::Mock {
        server
            .mock("GET", READ)
            .match_query(org_read())
            .with_status(200)
            .with_body(format!(
                r#"{{"adrs":[{}],"suggestions":[{}]}}"#,
                adrs.join(","),
                suggestions.join(",")
            ))
            .create()
    }

    fn accept_args(server: &mockito::Server, id: &str) -> AdrIdArgs {
        AdrIdArgs {
            id: id.to_string(),
            api: api(server),
        }
    }

    #[test]
    fn update_reads_back_the_saved_draft_version() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let reads = [V1, V2].map(|id| {
            read_with(
                &mut server,
                &[suggested_rule(id).replace("suggested", "draft")],
                &[],
            )
        });
        let post = server
            .mock("POST", "/v1/gcp/product/adr-group-update")
            .match_body(Matcher::PartialJson(json!({"group_id": V1})))
            .with_body(
                json!({"success":true,"members":[{"adr_id":RULE,"version_id":V2}]}).to_string(),
            )
            .create();
        let mut args = update_args(&server);
        args.id = V1.to_string();
        args.title = Some("New title".to_string());
        let output = block(run_update(&args, &mut None)).unwrap();
        assert!(output.contains(&format!("Updated {V2}.")), "{output}");
        assert!(
            !output.contains("reading the decision back failed"),
            "{output}"
        );
        post.assert();
        for read in reads {
            read.assert();
        }
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn stale_draft_ids_and_write_conflicts_report_one_refusal_without_retargeting() {
        use super::super::telemetry::tests::{own, sending_to_a_file};
        use crate::cli::commands::brief_telemetry::tests::take_captured;
        use clap::Parser;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let _telemetry = sending_to_a_file(tmp.path());
        for (verb, id, conflict, show) in [
            ("publish", RULE, None, V1),
            ("update", ADR, None, V1),
            ("publish", V1, Some("version_changed"), V2),
            ("update", V1, Some("version_changed"), V2),
            ("update", V1, Some("order_changed"), V1),
        ] {
            let mut server = mockito::Server::new();
            let mut draft: serde_json::Value = serde_json::from_str(&suggested_rule(V1)).unwrap();
            draft["status"] = json!("draft");
            draft["memberAdrIds"] = json!([V1, ADR, RULE]);
            let read = read_with(&mut server, &[draft.to_string()], &[]);
            let url = server.url();
            let mut args = vec!["adr", verb, id, "--api-url", &url];
            let (route, body) = if verb == "update" {
                args.extend(["--title", "Changed"]);
                (
                    "adr-group-update",
                    json!({"group_id": V1, "policy_order": ["R-44444444-001"]}),
                )
            } else {
                ("adr-publish", json!({"adr_id": V1}))
            };
            let post = server
                .mock("POST", format!("/v1/gcp/product/{route}").as_str())
                .match_body(Matcher::PartialJson(body))
                .with_status(409)
                .with_body(json!({"error": conflict, "open_version_id": V2}).to_string())
                .expect(usize::from(conflict.is_some()))
                .create();
            let err = super::super::exec(&crate::cli::args::AdrArgs::parse_from(args)).unwrap_err();
            assert_eq!(err.exit_code(), 3);
            assert!(
                err.to_string().contains(&format!("actual adr show {show}")),
                "{err}"
            );
            read.assert();
            post.assert();
            let records = take_captured();
            assert_eq!(records.len(), 1);
            assert_eq!(
                records[0]["eventName"],
                crate::telemetry::otlp::ADR_REVIEWED
            );
            let attrs = own(&records[0]);
            assert_eq!(attrs["actual.adr.command.outcome"], "refused");
            assert_eq!(attrs["actual.adr.review.action"], verb);
            assert_eq!(attrs["actual.adr.decision_id"], V1);
        }
    }

    #[test]
    fn accept_sends_the_change_id_it_was_given_and_refuses_a_rule_id() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        read_with(&mut server, &[], &[suggested_rule(V2)]);
        let accept = server
            .mock("POST", "/v1/gcp/product/adr-accept")
            .match_body(Matcher::Json(
                json!({"organization_id": ORG, "suggestion_id": V2}),
            ))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .expect(1)
            .create();
        let text = block(run_lifecycle(
            &accept_args(&server, V2),
            LifecycleAction::Accept,
            &mut None,
        ))
        .unwrap();
        assert!(text.contains(&format!("Accepted {V2}.")), "{text}");

        // The rule's own ID could mean a change folded in after it was read,
        // so it's refused and names the change to review; nothing is sent.
        let err = block(run_lifecycle(
            &accept_args(&server, RULE),
            LifecycleAction::Accept,
            &mut None,
        ))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "{RULE} is a rule with a change waiting for review, and accept takes the \
                 change's ID: review it with `actual adr show {V2}`, then run \
                 `actual adr accept {V2}`."
            )
        );
        assert_eq!(err.exit_code(), 3);
        accept.assert();
    }

    #[test]
    fn a_change_updated_since_it_was_read_is_refused_with_exit_code_3() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        // V1 was folded into V2, so the read no longer holds it: it's sent
        // as it is, and Actual AI refuses it.
        let read = read_with(&mut server, &[], &[suggested_rule(V2)]);
        let mut refused = |route: &str| {
            server
                .mock("POST", format!("/v1/gcp/product/{route}").as_str())
                .match_body(Matcher::PartialJson(json!({"suggestion_id": V1})))
                .with_status(409)
                // As api-service answers: the open change under both spellings.
                .with_body(format!(
                    r#"{{"error":"version_changed","message":"Changed.","openVersionId":"{V2}","open_version_id":"{V2}"}}"#
                ))
                .expect(1)
                .create()
        };
        let (accept, reject) = (refused("adr-accept"), refused("adr-reject"));
        let err = block(run_lifecycle(
            &accept_args(&server, V1),
            LifecycleAction::Accept,
            &mut None,
        ))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("This change was updated after you read it; review {V2} and accept again.")
        );
        assert_eq!(err.exit_code(), 3);
        let args = AdrRejectArgs {
            id: V1.to_string(),
            reason: "Not ours.".to_string(),
            api: api(&server),
        };
        let err = block(run_reject(&args, &mut None)).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("This change was updated after you read it; review {V2} and reject again.")
        );
        accept.assert();
        reject.assert();

        // An accepted rule keeps its earlier change's ID; naming it while a
        // newer change waits is refused the same way, before anything is
        // sent.
        read.remove();
        read_with(
            &mut server,
            &[format!(
                r#"{{"id":"{RULE}","title":"Page reads","status":"accepted","openVersionId":"{V2}",
                    "memberAdrIds":["{RULE}","{V1}"],"policyRules":[]}}"#
            )],
            &[],
        );
        let err = block(run_lifecycle(
            &accept_args(&server, V1),
            LifecycleAction::Accept,
            &mut None,
        ))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("This change was updated after you read it; review {V2} and accept again.")
        );
        accept.assert();
    }

    #[test]
    fn an_unknown_id_from_todays_api_is_not_sent() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        read_with(
            &mut server,
            &[web_json(ADR, "T", "suggested", &[("MUST", "A.")])],
            &[],
        );
        let accept = server
            .mock("POST", "/v1/gcp/product/adr-accept")
            .expect(0)
            .create();
        let err = block(run_lifecycle(
            &accept_args(&server, V1),
            LifecycleAction::Accept,
            &mut None,
        ))
        .unwrap_err();
        assert!(matches!(err, ActualError::AdrNotFound(_)), "{err:?}");
        accept.assert();
    }

    #[test]
    fn show_finds_an_accepted_rule_by_the_change_id_it_was_accepted_by() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let before = read_with(&mut server, &[], &[suggested_rule(V1)]);
        server
            .mock("POST", "/v1/gcp/product/adr-accept")
            .match_body(Matcher::PartialJson(json!({"suggestion_id": V1})))
            .with_status(200)
            .with_body(r#"{"success":true}"#)
            .create();
        block(run_lifecycle(
            &accept_args(&server, V1),
            LifecycleAction::Accept,
            &mut None,
        ))
        .unwrap();
        // Accepted, the rule reads by its own ID and keeps V1 among its
        // members; a newer change V2 has opened on it since.
        before.remove();
        read_with(
            &mut server,
            &[format!(
                r#"{{"id":"{RULE}","title":"Page reads","status":"accepted","openVersionId":"{V2}",
                    "memberAdrIds":["{RULE}","{V1}"],"policyRules":[
                    {{"id":"R-44444444-001","adrId":"{RULE}","policyId":"R-44444444-001",
                      "level":"MUST","statement":"Page every read."}}]}}"#
            )],
            &[],
        );
        let mut args = AdrShowArgs {
            id: V1.to_string(),
            api: api(&server),
        };
        let text = block(run_show(&args)).unwrap();
        assert!(text.contains(&format!("ID:          {RULE}")), "{text}");
        assert!(text.contains(&format!("Open change: {V2}")), "{text}");
        args.api.json = true;
        let json: serde_json::Value =
            serde_json::from_str(&block(run_show(&args)).unwrap()).unwrap();
        assert_eq!(json["id"], RULE);
        assert_eq!(json["open_version_id"], V2);
        assert_eq!(json["policies"][0]["policy_id"], "R-44444444-001");
    }
}
