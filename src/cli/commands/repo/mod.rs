//! `actual repo`: which repository in Actual AI this checkout uses, and
//! adding it there. Also the automatic add that `login`, `adr create` and
//! `adr refresh` make when someone signed in has decisions in a checkout
//! Actual AI doesn't have yet: never under `CI`, and each add says how to
//! undo it.
//!
//! [`identity`] finds the repository. A lookup that finds one also says,
//! once per checkout, when the checkout uses another repository's
//! decisions, as a fork does. Outside `CI`, at most once a day per checkout,
//! it moves a repository stored without a remote to the checkout's remote,
//! and gives a repository found by remote the checkout's first commit when
//! it has none.
//!
//! An add is recorded for its checkout before the request goes out, and the
//! "Added …" line stays pending until a command has printed it, so a run
//! cut off mid-add still announces it on the next.

pub(crate) mod identity;

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::api::types::{
    ConnectedRepository, RegisterRepoRequest, RegisteredRepo, UpdateRepoRequest,
};
use crate::api::RepoWriteError;
use crate::cli::args::{AdrApiOptions, RepoAction, RepoAddArgs, RepoArgs, RepoLinkArgs};
use crate::cli::commands::adr::{json_text, runtime, session, upload_decisions, Session};
use crate::cli::commands::sync::resolve_cwd;
use crate::cli::ui::theme;
use crate::error::{sanitize_server_text, ActualError};
use identity::{label, write_pointer, Checkout, Remote, Resolution, Via, LOCAL_HOST, POINTER_FILE};

/// What a checkout that isn't in Actual AI reports when it wasn't added
/// under `CI`, or adding couldn't reach Actual AI. The plugin relays it.
pub(crate) const NOT_ADDED: &str = "This repository isn't in Actual AI yet. Run `actual repo add` \
                                    to share its decisions with your team.";

/// How often a checkout's remote and first commit are offered to its
/// repository.
const REMOTE_CHECK_EVERY: chrono::TimeDelta = chrono::TimeDelta::days(1);

pub fn exec(args: &RepoArgs) -> Result<(), ActualError> {
    let dir = resolve_cwd();
    match &args.action {
        None => show(&args.api, &dir),
        Some(RepoAction::Show(a)) => show(&a.api, &dir),
        Some(RepoAction::Add(a)) => add(a, &dir),
        Some(RepoAction::Link(a)) => link(a, &dir),
        Some(RepoAction::Upload(a)) => upload_decisions(&a.root, &a.api).map(|_| ()),
    }
}

// ── lookup ─────────────────────────────────────────────────────────────────

/// A lookup's result, with what the person should hear about it.
pub(crate) struct Found {
    pub(crate) checkout: Checkout,
    pub(crate) resolution: Resolution,
    /// Notices: a `.actual/repo.json` that was ignored, a fork, a remote
    /// that moved. Each is said once.
    pub(crate) notes: Vec<String>,
    /// An add no command has announced yet, with its "Added …" line. Call
    /// [`announced`] once it is printed.
    pub(crate) announce: Option<AddedJson>,
}

/// Find the repository the checkout at `dir` uses: `flag` (`--repo`) when
/// given, else as [`identity`] describes.
pub(crate) async fn find(
    session: &Session,
    flag: Option<&str>,
    dir: &Path,
) -> Result<Found, ActualError> {
    find_in(session, flag, Checkout::read(dir).await).await
}

/// [`find`] for a checkout already read.
pub(crate) async fn find_in(
    session: &Session,
    flag: Option<&str>,
    checkout: Checkout,
) -> Result<Found, ActualError> {
    // A `--repo` id is left to the route to judge, and a checkout with no
    // remote, pointer or commit can match nothing: neither needs the list.
    let nothing_to_match = checkout.remotes.is_empty()
        && checkout.pointer == identity::Pointer::Missing
        && checkout.root_commit.is_none();
    let repos = match flag {
        Some(id) if uuid::Uuid::parse_str(id).is_ok() => Vec::new(),
        None if nothing_to_match => Vec::new(),
        _ => session.client.list_connected_repos(&session.org_id).await?,
    };
    let (resolution, pointer_notes) = identity::resolve(flag, &checkout, &repos)?;
    let mut state = State::load(&checkout.root);
    let mut notes = Vec::new();
    for note in pointer_notes {
        if state.pointer_noted.as_deref() != Some(note.as_str()) {
            state.pointer_noted = Some(note.clone());
            notes.push(note);
        }
    }
    let mut announce = None;
    if let Resolution::Found { repo, via } = &resolution {
        if let Some(note) = identity::fork_note(repo, via, &checkout) {
            if state.fork_noted.as_deref() != Some(&repo.repo_unique_id) {
                state.fork_noted = Some(repo.repo_unique_id.clone());
                notes.push(note);
            }
        }
        if let Some(note) = follow_remote(session, repo, via, &checkout, &mut state).await {
            notes.push(note);
        }
        // Another organization's, another repository's or an old add is
        // never announced here.
        if !state
            .pending_add
            .as_ref()
            .is_none_or(|pending| pending.made(&session.org_id, repo))
        {
            state.pending_add = None;
        }
        announce = state.pending_add.as_ref().map(|pending| AddedJson {
            repo_unique_id: repo.repo_unique_id.clone(),
            name: label(repo),
            created: true,
            message: pending.line.clone().unwrap_or_else(|| {
                added_line(&label(repo), "your organization", &repo.repo_unique_id)
            }),
        });
    }
    state.save(&checkout.root);
    Ok(Found {
        checkout,
        resolution,
        notes,
        announce,
    })
}

/// Offer the checkout's remote and first commit to `repo`, outside `CI` and
/// at most once a day: a repository stored without a remote and found
/// through `.actual/repo.json` or the first commit takes the checkout's
/// remote, and one found by remote with no first commit takes the
/// checkout's. Returns what changed, or why nothing did when another
/// repository has that remote.
async fn follow_remote(
    session: &Session,
    repo: &ConnectedRepository,
    via: &Via,
    checkout: &Checkout,
    state: &mut State,
) -> Option<String> {
    let root_commit = checkout.root_commit.clone()?;
    let moving = match via {
        Via::Pointer | Via::RootCommit if Remote::of(repo).is_local() => {
            Some(checkout.own_remote()?)
        }
        // Only an exact origin match proves the first commit is the
        // repository's; a fork's upstream or a pointer doesn't.
        Via::Remote(name) if name == "origin" && repo.root_commit.is_none() => None,
        _ => return None,
    };
    let now = Utc::now();
    if under_ci()
        || state
            .remote_checked_at
            .is_some_and(|at| (chrono::TimeDelta::zero()..REMOTE_CHECK_EVERY).contains(&(now - at)))
    {
        return None;
    }
    state.remote_checked_at = Some(now);
    let request = UpdateRepoRequest {
        organization_id: session.org_id.clone(),
        host: moving.as_ref().map(|r| r.host.clone()),
        owner: moving.as_ref().map(|r| r.owner.clone()),
        name: moving.as_ref().map(|r| r.name.clone()),
        root_commit: Some(root_commit),
    };
    let result = session
        .client
        .update_repo(&repo.repo_unique_id, &request)
        .await;
    let remote = moving?;
    let name = label(repo);
    match result {
        Ok(_) => Some(format!(
            "{name} is now stored with its remote, {}.",
            remote.slug()
        )),
        Err(RepoWriteError::Refused { code, .. }) if code == "repository_name_taken" => {
            Some(format!(
                "Another repository in your organization already has the remote {}, so both \
                 stay as they are.",
                remote.slug()
            ))
        }
        Err(_) => None,
    }
}

// ── adding ─────────────────────────────────────────────────────────────────

/// What starts an automatic add.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    Login,
    Create,
    Refresh,
}

/// Whether `CI` is set, where nothing is added or updated on its own.
pub(crate) fn under_ci() -> bool {
    std::env::var_os("CI").is_some_and(|v| !v.is_empty())
}

/// Whether a signed-in `trigger` may add the checkout at `root` without
/// asking: never under `CI`, and only when the checkout has a decision under
/// `docs/adr/` or `.actual/rules/`, or the command creates one.
pub(crate) fn may_add(root: &Path, trigger: Trigger) -> bool {
    !under_ci()
        && (trigger == Trigger::Create
            || !crate::adr::files::discover(root).decisions.is_empty()
            || !crate::adr::files::rule_files_by_id(root).is_empty())
}

/// The line that says a repository was added, where, and how to undo it.
fn added_line(name: &str, org: &str, repo_id: &str) -> String {
    format!(
        "Added {name} to {org}. Its decisions are now shared with your team: {}. To undo, an \
         admin can remove it in Settings → Repositories.",
        web_link(repo_id)
    )
}

/// A repository this command added, or found already there.
pub(crate) struct Added {
    pub(crate) repo: RegisteredRepo,
    /// The top of the checkout it was added from.
    pub(crate) root: PathBuf,
    /// Whether `.actual/repo.json` was written.
    pub(crate) pointer: bool,
}

impl Added {
    /// What to tell the person: added, or there already.
    pub(crate) fn line(&self) -> String {
        let name = label(&ConnectedRepository::from(&self.repo));
        let org = self
            .repo
            .organization_name
            .as_deref()
            .filter(|org| !org.is_empty())
            .map_or_else(|| "your organization".to_string(), sanitize_server_text);
        if self.repo.created {
            added_line(&name, &org, &self.repo.repo_unique_id)
        } else {
            format!(
                "{name} is already in {org}: {}",
                web_link(&self.repo.repo_unique_id)
            )
        }
    }

    /// What to do with `.actual/repo.json`, when this add wrote it.
    pub(crate) fn pointer_line(&self) -> Option<String> {
        self.pointer.then(|| {
            format!("Wrote {POINTER_FILE}. Commit it so your teammates use the same repository.")
        })
    }
}

/// Where the repository's decisions are in the web app.
fn web_link(repo_id: &str) -> String {
    let app = crate::auth::store::load()
        .ok()
        .flatten()
        .and_then(|creds| creds.auth_url)
        .or_else(|| crate::auth::oauth::resolve_auth_url(None).ok())
        .unwrap_or_else(|| "https://app.actual.ai".to_string());
    // The app's decisions page; app.actual.ai has no `/rules` page yet.
    format!("{}/decisions/{repo_id}", app.trim_end_matches('/'))
}

/// Add the checkout's repository to the organization: its own remote, or
/// with no remote its directory name and first commit, with its default
/// branch. `.actual/repo.json` is written only for a checkout without a
/// remote: a fork's pointer merged into the original would move the whole
/// team. `separate` adds the checkout's own remote even when it uses
/// another repository's decisions; its origin then finds it first.
/// `automatic` marks an add the person didn't ask for.
pub(crate) async fn add_checkout(
    session: &Session,
    checkout: &Checkout,
    automatic: bool,
) -> Result<Added, RepoWriteError> {
    let remote = checkout.own_remote();
    let (host, owner, name) = match &remote {
        Some(remote) => (
            remote.host.clone(),
            remote.owner.clone(),
            remote.name.clone(),
        ),
        None if checkout.root_commit.is_none() => {
            return Err(RepoWriteError::Refused {
                status: 400,
                code: "no_commit".to_string(),
                message: "This checkout has no remote and no commits yet, so Actual AI can't \
                          tell it apart. Make its first commit, then run `actual repo add`."
                    .to_string(),
                organization_name: None,
            })
        }
        None => (LOCAL_HOST.to_string(), String::new(), checkout.dir_name()),
    };
    let request = RegisterRepoRequest {
        organization_id: session.org_id.clone(),
        host,
        owner,
        name,
        default_branch: checkout.default_branch.clone(),
        root_commit: checkout.root_commit.clone(),
        automatic,
    };
    let mut state = State::load(&checkout.root);
    state.pending_add = Some(PendingAdd {
        line: None,
        org_id: session.org_id.clone(),
        repo_unique_id: None,
        sent_at: Some(Utc::now()),
    });
    state.save(&checkout.root);
    let repo = match session.client.register_repo(&request).await {
        Ok(repo) => repo,
        Err(e) => {
            // One that may have been made is announced once it's found.
            if !matches!(e, RepoWriteError::Unavailable(_)) {
                state.pending_add = None;
                state.save(&checkout.root);
            }
            return Err(e);
        }
    };
    let pointer = remote.is_none();
    let added = Added {
        repo,
        root: checkout.root.clone(),
        pointer,
    };
    if let Some(pending) = state.pending_add.as_mut() {
        pending.line = Some(added.line());
        pending.repo_unique_id = Some(added.repo.repo_unique_id.clone());
    }
    state.save(&checkout.root);
    if pointer {
        write_pointer(&checkout.root, &added.repo.repo_unique_id).map_err(|e| {
            RepoWriteError::Refused {
                status: 0,
                code: "pointer".to_string(),
                message: e.to_string(),
                organization_name: None,
            }
        })?;
    }
    Ok(added)
}

/// Forget the pending "Added …" line of the checkout at `root`, once a
/// command has printed it.
pub(crate) fn announced(root: &Path) {
    let mut state = State::load(root);
    if state.pending_add.take().is_some() {
        state.save(root);
    }
}

/// The problem an automatic add that failed with `e` reports, for the
/// repository `name` (`owner/name`). Each one a person can act on names the
/// command that fixes it, `actual repo add` or `actual login`, which the
/// plugin relays on.
fn add_failure(e: &RepoWriteError, name: &str) -> String {
    let RepoWriteError::Refused {
        status,
        code,
        message,
        organization_name,
    } = e
    else {
        return match e {
            RepoWriteError::Unsupported => e.to_string(),
            _ => NOT_ADDED.to_string(),
        };
    };
    let org = organization_name.as_deref().unwrap_or("your organization");
    match (*status, code.as_str()) {
        (404, _) if organization_name.is_none() => "You're not a member of the organization \
             you signed in to anymore. Run `actual login` to sign in to an organization you \
             belong to."
            .to_string(),
        (409, "repository_removed") => format!(
            "An admin removed this repository from {org}. Run `actual repo add` to add it again."
        ),
        (409, "repository_name_taken") => format!(
            "{name} is already in {org} on another host. Run `actual repo add` for details."
        ),
        // A role that can't edit decisions; the sign-in itself is fine.
        (403, "forbidden") => format!(
            "Your role in {org} can't add repositories. Ask an admin to run `actual repo add` \
             here, or to give you a role that can edit decisions."
        ),
        (401 | 403, _) => {
            "Actual AI refused this sign-in. Run `actual login` to sign in again.".to_string()
        }
        (404, _) => format!(
            "You're not a member of {org} anymore. Run `actual login` to sign in to an \
             organization you belong to."
        ),
        _ if message.is_empty() => e.to_string(),
        _ => message.clone(),
    }
}

/// What `actual repo add` says when adding `name` failed with `e`: a 409 in
/// full, with which repository and who to ask.
fn add_error(e: &RepoWriteError, name: &str) -> ActualError {
    let text = match e {
        RepoWriteError::Refused {
            status: 409,
            code,
            organization_name,
            ..
        } if code == "repository_name_taken" => {
            let org = organization_name.as_deref().unwrap_or("your organization");
            format!(
                "{org} already has a repository named {name} on another host, so this checkout \
                 can't be added under that name. Ask an admin of {org} to remove the other one \
                 in Settings → Repositories, or run `actual repo link {name}` to use it here."
            )
        }
        RepoWriteError::Refused {
            status: 401 | 403 | 404,
            ..
        } => add_failure(e, name),
        RepoWriteError::Unavailable(_) => format!(
            "Couldn't reach Actual AI, so {name} wasn't added. Check your connection and run \
             `actual repo add` again."
        ),
        other => other.to_string(),
    };
    ActualError::AdrNotSaved(text)
}

/// The `owner/name`, or directory name, an add of `checkout` sends.
fn add_name(checkout: &Checkout) -> String {
    checkout
        .own_remote()
        .map_or_else(|| checkout.dir_name(), |remote| remote.slug())
}

/// After a signed-in `trigger` found no repository for the checkout at
/// `dir`, add it when [`may_add`] allows. `Ok(None)` when it may not; the
/// problem to report when adding failed.
pub(crate) async fn add_automatically(
    session: &Session,
    dir: &Path,
    trigger: Trigger,
) -> Result<Option<Added>, String> {
    let checkout = Checkout::read(dir).await;
    if !may_add(&checkout.root, trigger) {
        return Ok(None);
    }
    add_checkout(session, &checkout, true)
        .await
        .map(Some)
        .map_err(|e| add_failure(&e, &add_name(&checkout)))
}

/// The decisions under `docs/adr/` that Actual AI doesn't have yet, sent to
/// the repository just added, and the line that says how many went.
pub(crate) fn upload_line(root: &Path, api: &AdrApiOptions) -> String {
    let dir = crate::adr::files::DECISION_DIR;
    match upload_decisions(root, api) {
        Ok(0) => format!("No decisions under {dir}/ needed uploading."),
        Ok(1) => format!("Uploaded 1 decision from {dir}/."),
        Ok(n) => format!("Uploaded {n} decisions from {dir}/."),
        Err(e) => format!(
            "Couldn't upload the decisions under {dir}/ ({e}). Run `actual adr create --all` to \
             send them."
        ),
    }
}

/// After `actual login`: add the checkout the person is in when it has
/// decisions and Actual AI doesn't have it, then upload them; or say whose
/// decisions a fork uses. Prints what happened; never fails the sign-in.
pub(crate) fn after_login(api: &AdrApiOptions) {
    let dir = resolve_cwd();
    let Ok(rt) = runtime() else { return };
    let outcome = rt.block_on(async {
        let session = session(api).await.ok()?;
        let found = find(&session, None, &dir).await.ok()?;
        let added = match found.resolution {
            Resolution::NotAdded(_) if !under_ci() => {
                Some(add_automatically(&session, &dir, Trigger::Login).await)
            }
            _ => None,
        };
        Some((found.notes, found.announce, found.checkout.root, added))
    });
    drop(rt);
    let Some((notes, announce, root, added)) = outcome else {
        return;
    };
    for note in notes {
        println!("{} {note}", theme::hint(&theme::BULLET));
    }
    if let Some(added) = announce {
        println!("{} {}", theme::success(&theme::SUCCESS), added.message);
        announced(&root);
    }
    match added {
        Some(Ok(Some(added))) => {
            println!("{} {}", theme::success(&theme::SUCCESS), added.line());
            announced(&added.root);
            if let Some(line) = added.pointer_line() {
                println!("{} {line}", theme::hint(&theme::BULLET));
            }
            println!(
                "{} {}",
                theme::hint(&theme::BULLET),
                upload_line(&added.root, api)
            );
        }
        Some(Err(e)) => println!("{} {}", theme::hint(&theme::BULLET), e),
        Some(Ok(None)) | None => {}
    }
}

// ── commands ───────────────────────────────────────────────────────────────

/// What `actual repo show`, `add` and `link` print with `--json`.
#[derive(Debug, Default, Serialize)]
struct Shown {
    /// `found`, `not-added` or `ambiguous`.
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_unique_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    /// How the checkout finds it.
    #[serde(skip_serializing_if = "Option::is_none")]
    via: Option<Via>,
    /// Why there's no repository to show.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    notes: Vec<String>,
    /// What this command added, if anything.
    #[serde(skip_serializing_if = "Option::is_none")]
    added: Option<AddedJson>,
    /// Whether this command wrote `.actual/repo.json`.
    pointer_written: bool,
}

/// An add, for `--json`.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub(crate) struct AddedJson {
    pub(crate) repo_unique_id: String,
    pub(crate) name: String,
    /// `false` when the organization had it already.
    pub(crate) created: bool,
    pub(crate) message: String,
}

impl Added {
    pub(crate) fn json(&self) -> AddedJson {
        AddedJson {
            repo_unique_id: self.repo.repo_unique_id.clone(),
            name: label(&ConnectedRepository::from(&self.repo)),
            created: self.repo.created,
            message: self.line(),
        }
    }
}

impl Shown {
    fn of(resolution: &Resolution, notes: &[String]) -> Self {
        let mut shown = Self {
            notes: notes.to_vec(),
            ..Self::default()
        };
        match resolution {
            Resolution::Found { repo, via } => {
                shown.status = "found";
                shown.repo_unique_id = Some(repo.repo_unique_id.clone());
                shown.name = Some(label(repo));
                shown.url = Some(sanitize_server_text(&repo.url));
                shown.via = Some(via.clone());
            }
            Resolution::NotAdded(reason) => {
                shown.status = "not-added";
                shown.reason = Some(reason.clone());
            }
            Resolution::Ambiguous(reason) => {
                shown.status = "ambiguous";
                shown.reason = Some(reason.clone());
            }
        }
        shown
    }
}

/// Print `shown` as JSON, or `lines` for a person: notices on standard
/// error, the answer on standard output.
fn print(json: bool, shown: &Shown, lines: &[String]) {
    if json {
        println!("{}", json_text(shown));
        return;
    }
    for note in &shown.notes {
        eprintln!("{} {note}", theme::hint(&theme::BULLET));
    }
    for line in lines {
        println!("{line}");
    }
}

fn show(api: &AdrApiOptions, dir: &Path) -> Result<(), ActualError> {
    let found = runtime()?.block_on(async {
        let session = session(api).await?;
        find(&session, None, dir).await
    })?;
    let mut notes = found.notes.clone();
    notes.extend(found.announce.as_ref().map(|added| added.message.clone()));
    let shown = Shown::of(&found.resolution, &notes);
    let line = match &found.resolution {
        Resolution::Found { repo, via } => format!(
            "{} This checkout uses {} ({}): {}.",
            theme::success(&theme::SUCCESS),
            label(repo),
            repo.repo_unique_id,
            via.describe()
        ),
        Resolution::NotAdded(reason) => format!(
            "{} {}. Run `actual repo add` to share its decisions with your team.",
            theme::hint(&theme::BULLET),
            reason
        ),
        Resolution::Ambiguous(reason) => format!("{} {reason}.", theme::hint(&theme::BULLET)),
    };
    print(api.json, &shown, &[line]);
    if found.announce.is_some() {
        announced(&found.checkout.root);
    }
    Ok(())
}

fn add(args: &RepoAddArgs, dir: &Path) -> Result<(), ActualError> {
    let (found, added) = runtime()?.block_on(async {
        let session = session(&args.api).await?;
        let found = find(&session, None, dir).await?;
        let added = match &found.resolution {
            Resolution::Found { .. } if !args.separate => None,
            Resolution::Ambiguous(reason) if !args.separate => {
                return Err(ActualError::RepoChoice(format!("{reason}.")))
            }
            _ => Some(
                add_checkout(&session, &found.checkout, false)
                    .await
                    .map_err(|e| add_error(&e, &add_name(&found.checkout)))?,
            ),
        };
        Ok::<_, ActualError>((found, added))
    })?;
    let Some(added) = added else {
        let shown = Shown::of(&found.resolution, &found.notes);
        let mut lines = Vec::new();
        if let Resolution::Found { repo, via } = &found.resolution {
            lines.push(format!(
                "{} {} is already in Actual AI: {}.",
                theme::success(&theme::SUCCESS),
                label(repo),
                via.describe()
            ));
        }
        print(args.api.json, &shown, &lines);
        return Ok(());
    };
    let repo = ConnectedRepository::from(&added.repo);
    let via = if added.pointer {
        Via::Pointer
    } else {
        Via::Remote("origin".to_string())
    };
    let mut shown = Shown::of(&Resolution::Found { repo, via }, &found.notes);
    shown.added = Some(added.json());
    shown.pointer_written = added.pointer;
    let mut lines = vec![added.line()];
    announced(&added.root);
    lines.extend(added.pointer_line());
    lines.push(upload_line(&added.root, &args.api));
    let lines: Vec<String> = lines
        .into_iter()
        .map(|line| format!("{} {line}", theme::success(&theme::SUCCESS)))
        .collect();
    print(args.api.json, &shown, &lines);
    Ok(())
}

fn link(args: &RepoLinkArgs, dir: &Path) -> Result<(), ActualError> {
    let (root, repo) = runtime()?.block_on(async {
        let session = session(&args.api).await?;
        let checkout = Checkout::read(dir).await;
        let repos = session.client.list_connected_repos(&session.org_id).await?;
        // A name no repository has gets `link`'s own message, not the one
        // for `--repo`, which `link` doesn't take.
        let resolution = identity::resolve(Some(&args.repo), &checkout, &repos)
            .map(|(resolution, _)| resolution)
            .ok();
        match resolution {
            Some(Resolution::Found { repo, .. })
                if repos
                    .iter()
                    .any(|r| r.repo_unique_id == repo.repo_unique_id) =>
            {
                // Linking is the person's choice, so it gives a repository
                // added by name in the web app this checkout's first commit.
                if let (None, Some(root_commit)) = (&repo.root_commit, &checkout.root_commit) {
                    let request = UpdateRepoRequest {
                        organization_id: session.org_id.clone(),
                        host: None,
                        owner: None,
                        name: None,
                        root_commit: Some(root_commit.clone()),
                    };
                    let _ = session
                        .client
                        .update_repo(&repo.repo_unique_id, &request)
                        .await;
                }
                Ok((checkout.root, repo))
            }
            _ => Err(ActualError::RepoChoice(format!(
                "No repository in your organization matches {}. Run `actual repo show` in its \
                 checkout to see its id, or `actual repo add` to add this checkout's repository.",
                sanitize_server_text(&args.repo)
            ))),
        }
    })?;
    write_pointer(&root, &repo.repo_unique_id)?;
    let line = format!(
        "{} This checkout now uses {}: {POINTER_FILE} names it. Commit it so your teammates use \
         the same repository.",
        theme::success(&theme::SUCCESS),
        label(&repo)
    );
    let mut shown = Shown::of(
        &Resolution::Found {
            repo,
            via: Via::Pointer,
        },
        &[],
    );
    shown.pointer_written = true;
    print(args.api.json, &shown, &[line]);
    Ok(())
}

// ── per-checkout state ─────────────────────────────────────────────────────

/// What `actual` remembers about one checkout's repository, under the
/// config directory, one file per checkout.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct State {
    /// The repository the fork note was said for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fork_noted: Option<String>,
    /// The `.actual/repo.json` notice last said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pointer_noted: Option<String>,
    /// When the checkout's remote and first commit were last offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_checked_at: Option<DateTime<Utc>>,
    /// An add no command has announced yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_add: Option<PendingAdd>,
}

/// An add sent for a checkout, and its "Added …" line once the answer came.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingAdd {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line: Option<String>,
    /// The organization it was sent to.
    #[serde(default)]
    org_id: String,
    /// The repository made, once the answer came.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo_unique_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent_at: Option<DateTime<Utc>>,
}

/// How long an add whose answer never came may still be announced.
const PENDING_ADD_FOR: chrono::TimeDelta = chrono::TimeDelta::days(1);

impl PendingAdd {
    /// Whether this is the add that made `repo` in `org_id`: the same
    /// organization, the repository it made once known, and recent.
    fn made(&self, org_id: &str, repo: &ConnectedRepository) -> bool {
        self.org_id == org_id
            && self
                .repo_unique_id
                .as_deref()
                .is_none_or(|id| id == repo.repo_unique_id)
            && self.sent_at.is_some_and(|at| {
                (chrono::TimeDelta::zero()..PENDING_ADD_FOR).contains(&(Utc::now() - at))
            })
    }
}

impl State {
    fn path(root: &Path) -> Option<PathBuf> {
        let dir = crate::config::paths::config_dir()
            .ok()?
            .join("repo-checkouts");
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let name = crate::adr::refresh::sha256_hex(root.to_string_lossy().as_bytes());
        Some(dir.join(format!("{name}.json")))
    }

    fn load(root: &Path) -> Self {
        Self::path(root)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Best effort: a state that can't be saved only repeats a notice.
    fn save(&self, root: &Path) {
        let Some(path) = Self::path(root) else { return };
        if Self::load(root) == *self {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string(self) {
            let _ = crate::config::paths::write_secure(&path, json.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_added_line_links_the_repositorys_decisions_page() {
        let _lock = crate::testutil::ENV_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let config = tempfile::tempdir().unwrap();
        let _g1 = crate::testutil::EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 =
            crate::testutil::EnvGuard::set("ACTUAL_CONFIG_DIR", config.path().to_str().unwrap());
        let _g3 = crate::testutil::EnvGuard::set("ACTUAL_AUTH_URL", "https://app.example.test/");
        assert_eq!(
            web_link("3d02c182-4125-54af-9866-014455563b49"),
            "https://app.example.test/decisions/3d02c182-4125-54af-9866-014455563b49"
        );
    }

    fn refused(status: u16, code: &str, org: Option<&str>) -> RepoWriteError {
        RepoWriteError::Refused {
            status,
            code: code.to_string(),
            message: "server text".to_string(),
            organization_name: org.map(str::to_string),
        }
    }

    #[test]
    fn each_refusal_names_the_command_that_fixes_it() {
        let name = "acme/api";
        assert_eq!(
            add_failure(&refused(409, "repository_removed", Some("Acme")), name),
            "An admin removed this repository from Acme. Run `actual repo add` to add it again."
        );
        assert_eq!(
            add_failure(&refused(409, "repository_name_taken", Some("Acme")), name),
            "acme/api is already in Acme on another host. Run `actual repo add` for details."
        );
        // A role that can't edit isn't a bad sign-in: signing in again
        // wouldn't help.
        let role = add_failure(&refused(403, "forbidden", Some("Acme")), name);
        assert!(role.contains("Your role in Acme") && role.contains("`actual repo add`"));
        assert!(!role.contains("actual login"), "{role}");
        assert_eq!(
            add_failure(&refused(401, "unauthorized", None), name),
            "Actual AI refused this sign-in. Run `actual login` to sign in again."
        );
        assert_eq!(
            add_failure(&refused(404, "not_found", Some("Acme")), name),
            "You're not a member of Acme anymore. Run `actual login` to sign in to an \
             organization you belong to."
        );
        assert!(!add_failure(&refused(404, "not_found", None), name)
            .contains("member of your organization"));
        assert_eq!(
            add_failure(&RepoWriteError::Unavailable("HTTP 503".to_string()), name),
            NOT_ADDED
        );
        assert_eq!(
            add_failure(&RepoWriteError::Unsupported, name),
            "Your Actual AI doesn't support adding repositories from the CLI yet."
        );
        // `actual repo add` itself keeps the route and status out of view.
        let offline = add_error(&RepoWriteError::Unavailable("HTTP 502".to_string()), name);
        assert!(!offline.to_string().contains("HTTP"), "{offline}");
    }

    #[test]
    fn a_pending_add_is_announced_only_for_the_add_that_made_the_repository() {
        let repo = ConnectedRepository {
            repo_unique_id: "22222222-2222-4222-8222-222222222222".to_string(),
            name: "api".to_string(),
            external_owner: "acme".to_string(),
            url: "https://github.com/acme/api".to_string(),
            root_commit: None,
        };
        let pending = |org: &str, id: Option<&str>, ago: Option<i64>| PendingAdd {
            line: None,
            org_id: org.to_string(),
            repo_unique_id: id.map(str::to_string),
            sent_at: ago.map(|hours| Utc::now() - chrono::TimeDelta::hours(hours)),
        };
        // Cut off before the answer, or answered with this repository.
        assert!(pending("org-a", None, Some(1)).made("org-a", &repo));
        assert!(pending("org-a", Some(&repo.repo_unique_id), Some(1)).made("org-a", &repo));
        // Another organization's add, another repository, an old add, or a
        // record from before adds were dated: never announced.
        assert!(!pending("org-a", None, Some(1)).made("org-b", &repo));
        assert!(!pending(
            "org-a",
            Some("33333333-3333-4333-8333-333333333333"),
            Some(1)
        )
        .made("org-a", &repo));
        assert!(!pending("org-a", None, Some(25)).made("org-a", &repo));
        assert!(!pending("org-a", None, None).made("org-a", &repo));
    }
}
