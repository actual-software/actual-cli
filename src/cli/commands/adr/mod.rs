//! `actual adr`: write and check ADRs in this repository, and manage the
//! organization's decisions in Actual AI.
//!
//! Each command that creates, reads, updates or deletes a decision has two
//! pathways. Signed out it works on the files under `docs/adr/`
//! ([`signed_out`], with `create` in [`local`]), and each change brings the
//! decision's rule file in step at once ([`refresh`]). Signed in it calls the
//! decision routes with the session's token ([`cloud`]), and `create --all`
//! sends the files under `docs/adr/` that Actual AI doesn't have yet
//! ([`batch`]). `check`, `discover`, `normalize` and `refresh` read the files
//! either way; for `discover` and `normalize` ([`adopt`]) a sign-in adds a
//! comparison with Actual AI, and `normalize --push`.
//!
//! Signed in, a checkout with no connected repository has nowhere in Actual
//! AI to keep its decisions, so `create` with no `--repo`, and `update` or
//! `publish` of an id a file under `docs/adr/` carries, take the files'
//! pathway there and say so.

mod adopt;
mod batch;
mod cloud;
mod local;
mod record;
pub(crate) mod refresh;
mod signed_out;
mod telemetry;

use std::io::IsTerminal;
use std::path::Path;

use uuid::Uuid;

use crate::adr::context_file::{ContextFile, Policy};
use crate::adr::files::{self, DECISION_DIR};
use crate::adr::pair::rule_spelling;
use crate::api::adr_types::{LifecycleAction, SaveStatus};
use crate::api::{resolve_api_url, ActualApiClient};
use crate::auth::refresh::ensure_fresh;
use crate::auth::store;
use crate::cli::args::{AdrAction, AdrApiOptions, AdrArgs, AdrContentArgs};
use crate::cli::commands::advisor::{
    match_remote_to_repos, origin_remote_url, parse_git_remote_url, qualified_name,
    resolve_repo_name, RepoRemote,
};
use crate::cli::commands::sync::resolve_cwd;
use crate::cli::ui::theme;
use crate::error::{sanitize_server_text, ActualError};
use crate::rules::types::RuleLevel;

/// Run an `adr` command on Actual AI's pathway with a sign-in, else on the
/// files'. `check`, `discover`, `normalize` and `refresh` read the files on
/// both.
pub fn exec(args: &AdrArgs) -> Result<(), ActualError> {
    if signed_in() {
        exec_signed_in(&args.action)
    } else {
        signed_out::exec(&args.action)
    }
}

/// Whether a sign-in is stored. A credentials file that can't be read
/// counts, so the command takes Actual AI's pathway and says what's wrong
/// with it.
fn signed_in() -> bool {
    !matches!(store::load(), Ok(None))
}

fn exec_signed_in(action: &AdrAction) -> Result<(), ActualError> {
    exec_signed_in_at(action, &resolve_cwd())
}

/// [`exec_signed_in`] from the checkout at `cwd`.
fn exec_signed_in_at(action: &AdrAction, cwd: &Path) -> Result<(), ActualError> {
    if let Some((command, reason)) = unconnected(action, cwd)? {
        eprintln!("{}", unconnected_note(command, &reason));
        return match action {
            AdrAction::Create(a) => local::exec_create_unconnected(a),
            _ => signed_out::exec_at(action, cwd),
        };
    }
    match action {
        AdrAction::Create(a) => cloud::exec_create(a),
        AdrAction::List(a) => cloud::exec_list(a),
        AdrAction::Show(a) => cloud::exec_show(a),
        AdrAction::Update(a) => cloud::exec_update(a),
        AdrAction::Publish(a) => cloud::exec_lifecycle(a, LifecycleAction::Publish),
        AdrAction::Unpublish(a) => cloud::exec_lifecycle(a, LifecycleAction::Unpublish),
        AdrAction::Delete(a) => cloud::exec_lifecycle(a, LifecycleAction::Archive),
        AdrAction::Restore(a) => cloud::exec_lifecycle(a, LifecycleAction::Restore),
        AdrAction::Accept(a) => cloud::exec_lifecycle(a, LifecycleAction::Accept),
        AdrAction::Reject(a) => cloud::exec_reject(a),
        AdrAction::Check(a) => local::exec_check(a),
        AdrAction::Discover(a) => adopt::exec_discover(a),
        AdrAction::Normalize(a) => adopt::exec_normalize(a),
        AdrAction::Refresh(a) => refresh::exec_refresh(a),
    }
}

/// The command and why its checkout has no connected repository, when a
/// signed-in `action` should take the files' pathway: `create` with no
/// `--repo`, and `update` or `publish` of an id that a decision file under
/// `docs/adr/` in `cwd` carries. Any other id is left to Actual AI, and so is
/// a remote that matches several connected repositories, where `--repo`
/// picks one.
fn unconnected(
    action: &AdrAction,
    cwd: &Path,
) -> Result<Option<(&'static str, String)>, ActualError> {
    let (command, api, dir) = match action {
        AdrAction::Create(a) if a.repo.is_none() => {
            let dir = a.root.clone().unwrap_or_else(|| cwd.to_path_buf());
            let dir = match &a.file {
                Some(path) => files::root_of(&dir.join(path)).unwrap_or(dir),
                None => dir,
            };
            ("create", &a.api, dir)
        }
        AdrAction::Update(a) if has_file(cwd, &a.id) => ("update", &a.api, cwd.to_path_buf()),
        AdrAction::Publish(a) if has_file(cwd, &a.id) => ("publish", &a.api, cwd.to_path_buf()),
        _ => return Ok(None),
    };
    runtime()?.block_on(async {
        let session = session(api).await?;
        Ok(match pick_repo(&session, None, &dir).await? {
            RepoPick::Unresolved(reason) => Some((command, reason)),
            RepoPick::Chosen(_) | RepoPick::Ambiguous(_) => None,
        })
    })
}

/// Whether a decision file under `docs/adr/` in `root` has the id `id`.
fn has_file(root: &Path, id: &str) -> bool {
    files::discover(root)
        .decisions
        .iter()
        .any(|file| file.adr_id() == Some(id))
}

/// The line that says a signed-in `command` works on the files, and why.
fn unconnected_note(command: &str, reason: &str) -> String {
    let repo_flag = if command == "create" {
        " or pass `--repo`"
    } else {
        ""
    };
    // A reason that says where to add the repository already says how.
    let connect = if reason.contains(ADD_AT) {
        "add the repository"
    } else {
        "connect the repository in Actual AI"
    };
    format!(
        "{} No connected repository in Actual AI for this checkout: {}. `actual adr {command}` \
         works on the files under {DECISION_DIR}/, as it does signed out, and decisions stay \
         there; {connect}{repo_flag} to save them there.",
        theme::hint("adr"),
        sanitize_server_text(reason)
    )
}

/// Whether a person is at the terminal, read from standard input. A coding
/// agent's shell tool, a script and CI all run without one.
fn interactive() -> bool {
    std::io::stdin().is_terminal()
}

/// The status a signed-in save uses: the flag, else accepted at a terminal
/// and draft with no person at one, so an agent run never publishes a
/// governing decision in Actual AI on its own. A signed-out create writes an
/// accepted file unless told otherwise.
fn save_status(flag: Option<SaveStatus>, interactive: bool) -> SaveStatus {
    flag.unwrap_or(if interactive {
        SaveStatus::Accepted
    } else {
        SaveStatus::Draft
    })
}

/// Today's date in UTC, as a Context File's `Date:` line carries it.
fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// A single-threaded runtime for the async client, as `advisor` uses.
fn runtime() -> Result<tokio::runtime::Runtime, ActualError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| ActualError::InternalError(format!("failed to build tokio runtime: {e}")))
}

/// Pretty JSON for `--json`. The CLI's own types always serialize.
fn json_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"))
}

/// A signed-in client and the organization its token was issued for, which
/// every decision route requires.
struct Session {
    client: ActualApiClient,
    org_id: String,
    /// The Actual AI web app, for links ([`super::conflict_copy::app_url`]).
    app: Option<String>,
}

/// The stored sign-in, renewed if it is about to expire.
async fn session(api: &AdrApiOptions) -> Result<Session, ActualError> {
    let creds = store::load()?.ok_or(ActualError::NotLoggedIn)?;
    let creds = ensure_fresh(creds).await?;
    let client = ActualApiClient::new(&resolve_api_url(api.api_url.as_deref()))?
        .with_bearer(&creds.access_token);
    Ok(Session {
        client,
        app: super::conflict_copy::app_url(creds.auth_url.clone()),
        org_id: creds.organization_id,
    })
}

/// A connected repository: its id, and how to name it to a person.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Repo {
    id: String,
    label: String,
}

/// The repository a command acts on, or why none could be picked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RepoPick {
    Chosen(Repo),
    /// No connected repository is the checkout's.
    Unresolved(String),
    /// The origin remote matches more than one connected repository.
    Ambiguous(String),
}

/// `--repo` (an id, a name or `owner/name`) when given, else the connected
/// repository the origin remote of `dir` names. A `--repo` value that
/// matches nothing is an error; a remote that matches no connected
/// repository is `Unresolved`, and one that matches several is `Ambiguous`,
/// with the reason.
async fn pick_repo(
    session: &Session,
    flag: Option<&str>,
    dir: &Path,
) -> Result<RepoPick, ActualError> {
    if let Some(value) = flag {
        if Uuid::parse_str(value).is_ok() {
            return Ok(RepoPick::Chosen(Repo {
                id: value.to_string(),
                label: value.to_string(),
            }));
        }
        let repos = session.client.list_connected_repos(&session.org_id).await?;
        let id = resolve_repo_name(value, &repos)?;
        let label = repos
            .iter()
            .find(|repo| repo.repo_unique_id == id)
            .map_or_else(|| id.clone(), qualified_name);
        return Ok(RepoPick::Chosen(Repo { id, label }));
    }
    let Some(url) = origin_remote_url(dir).await else {
        return Ok(RepoPick::Unresolved(
            "this directory has no origin remote".to_string(),
        ));
    };
    let Some(remote) = parse_git_remote_url(&url) else {
        return Ok(RepoPick::Unresolved(format!(
            "its origin remote ({}) doesn't name a repository",
            sanitize_server_text(&url)
        )));
    };
    let repos = session.client.list_connected_repos(&session.org_id).await?;
    Ok(match match_remote_to_repos(&remote, &repos).as_slice() {
        [one] => RepoPick::Chosen(Repo {
            id: one.repo_unique_id.clone(),
            label: qualified_name(one),
        }),
        [] => RepoPick::Unresolved(not_connected(session, &url, &remote)),
        many => RepoPick::Ambiguous(format!(
            "{} matches {} connected repositories",
            remote.slug(),
            many.len()
        )),
    })
}

/// How a reason ([`not_connected`]) starts the link that adds the repository.
const ADD_AT: &str = "add it in Actual AI at <";

/// Why `remote` has no connected repository, with where to add it and how to
/// read its decisions at once after, when it can be added: a repository on github.com, which Settings → Repositories in
/// Actual AI lists once the GitHub App can read it. The link is in angle
/// brackets, so the punctuation a caller puts after the reason stays out of it.
fn not_connected(session: &Session, url: &str, remote: &RepoRemote) -> String {
    let reason = format!("{} is not a connected repository", remote.slug());
    match session
        .app
        .as_deref()
        .and_then(|app| add_repo_link(app, &session.org_id, url, remote))
    {
        Some(link) => {
            format!("{reason}; {ADD_AT}{link}>, then run `actual adr refresh --full`")
        }
        None => reason,
    }
}

/// The page that adds `remote` to organization `org_id` in the Actual AI web
/// app `app`: `/settings?section=repositories&add=<owner>/<name>&org=<id>`,
/// which the web app keeps accepting. `None` unless the origin remote `url`
/// is on github.com and owner and name are plain GitHub names, so nothing
/// the remote says beyond them reaches the link.
fn add_repo_link(app: &str, org_id: &str, url: &str, remote: &RepoRemote) -> Option<String> {
    let host = match url.split_once("://") {
        Some(_) => url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase(),
        // scp form, `[user@]host:owner/name`.
        None => {
            let (host, _) = url.split_once(':')?;
            let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
            (!host.contains('/')).then(|| host.to_ascii_lowercase())?
        }
    };
    let plain = |part: &str| {
        !matches!(part, "." | "..")
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    Uuid::parse_str(org_id).ok()?;
    let slug = remote.slug();
    (host == "github.com" && slug.split('/').all(plain))
        .then(|| format!("{app}/settings?section=repositories&add={slug}&org={org_id}"))
}

/// For `actual login`: a line saying where to add the repository the checkout
/// at `dir` is, when its origin is on github.com and no repository connected
/// to the organization `creds` signed in to is it. Quick and best effort: no
/// origin, a connected one, or any failure gives `None`, and login goes on.
pub(crate) async fn add_repo_hint(creds: &store::StoredCredentials, dir: &Path) -> Option<String> {
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    let app = super::conflict_copy::app_url(creds.auth_url.clone())?;
    let url = origin_remote_url(dir).await?;
    let remote = parse_git_remote_url(&url)?;
    let link = add_repo_link(&app, &creds.organization_id, &url, &remote)?;
    let client = ActualApiClient::new_with_timeout(&resolve_api_url(None), WAIT, WAIT)
        .ok()?
        .with_bearer(&creds.access_token);
    let repos = client
        .list_connected_repos(&creds.organization_id)
        .await
        .ok()?;
    match_remote_to_repos(&remote, &repos).is_empty().then(|| {
        format!(
            "{} Add {} in Actual AI to use its decisions here: {link}",
            theme::hint("adr"),
            remote.slug()
        )
    })
}

/// The reason a `--policy` value has no level.
fn missing_level(n: usize) -> String {
    format!(
        "Policy {n} doesn't start with a level: write it as `MUST: …`, `MUST NOT: …`, \
         `SHOULD: …`, `SHOULD NOT: …` or `MAY: …`."
    )
}

/// One `--policy` value, `LEVEL: statement`.
fn parse_policy(n: usize, text: &str) -> Result<Policy, String> {
    match RuleLevel::split_prefix(text) {
        Some((level, statement)) => Ok(Policy {
            level,
            statement: statement.to_string(),
        }),
        None => Err(missing_level(n)),
    }
}

/// A decision built from flags: the title, the `--context` points and the
/// `--policy` values. Every policy without a level is reported at once.
fn content_from_flags(title: &str, content: &AdrContentArgs) -> Result<ContextFile, ActualError> {
    let mut policies = Vec::new();
    let mut reasons = Vec::new();
    for (i, text) in content.policies.iter().enumerate() {
        match parse_policy(i + 1, text) {
            Ok(policy) => policies.push(policy),
            Err(reason) => reasons.push(reason),
        }
    }
    if !reasons.is_empty() {
        return Err(ActualError::AdrInvalid { reasons });
    }
    Ok(ContextFile {
        title: title.to_string(),
        context: content.context.clone(),
        policies,
        ..ContextFile::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::store::StoredCredentials;
    use crate::cli::args::AdrCreateArgs;
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use tempfile::tempdir;

    pub(super) const ORG: &str = "11111111-1111-4111-8111-111111111111";
    pub(super) const REPO: &str = "22222222-2222-4222-8222-222222222222";

    /// A signed-in session whose token expires in an hour, saved under a
    /// temporary config directory the guards point at.
    pub(super) fn sign_in(dir: &Path) -> (EnvGuard, EnvGuard) {
        let g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", dir.to_str().unwrap());
        store::save(&StoredCredentials {
            access_token: "tok".to_string(),
            refresh_token: String::new(),
            token_type: "Bearer".to_string(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            scope: Some("openid adr:query adr:review".to_string()),
            organization_id: ORG.to_string(),
            member_id: "member".to_string(),
            email: None,
            subject: None,
            auth_url: None,
        })
        .unwrap();
        (g1, g2)
    }

    pub(super) fn api(server: &mockito::Server) -> AdrApiOptions {
        AdrApiOptions {
            api_url: Some(server.url()),
            json: false,
        }
    }

    pub(super) const CONNECTED: &str = r#"{"repositories":[
        {"repo_unique_id":"22222222-2222-4222-8222-222222222222","name":"actual-cli","external_owner":"actual-software","url":"https://github.com/actual-software/actual-cli"},
        {"repo_unique_id":"44444444-4444-4444-8444-444444444444","name":"web","external_owner":"actual-software","url":""},
        {"repo_unique_id":"55555555-5555-4555-8555-555555555555","name":"web","external_owner":"fork-owner","url":""}
    ]}"#;

    /// A git checkout in `dir` whose origin remote is `url`.
    pub(super) fn git_repo(dir: &Path, url: Option<&str>) {
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
        };
        run(&["init", "-q"]);
        if let Some(url) = url {
            run(&["remote", "add", "origin", url]);
        }
    }

    #[test]
    fn save_status_defaults_on_who_is_at_the_terminal() {
        assert_eq!(save_status(None, true), SaveStatus::Accepted);
        assert_eq!(save_status(None, false), SaveStatus::Draft);
        assert_eq!(
            save_status(Some(SaveStatus::Accepted), false),
            SaveStatus::Accepted
        );
        assert_eq!(
            save_status(Some(SaveStatus::Draft), true),
            SaveStatus::Draft
        );
    }

    #[test]
    fn today_is_a_date() {
        let date = today();
        assert_eq!(date.len(), 10);
        assert!(chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_ok());
        // The tests run without a terminal on standard input.
        let _ = interactive();
    }

    #[test]
    fn json_text_is_pretty() {
        assert_eq!(json_text(&serde_json::json!({"a": 1})), "{\n  \"a\": 1\n}");
    }

    #[test]
    fn content_from_flags_reads_levels_and_reports_every_bad_policy() {
        let content = AdrContentArgs {
            context: vec!["Why.".to_string()],
            policies: vec![
                "MUST NOT: Skip the check.".to_string(),
                "should prefer Postgres".to_string(),
            ],
        };
        let doc = content_from_flags("Use Postgres", &content).unwrap();
        assert_eq!(doc.title, "Use Postgres");
        assert_eq!(doc.policies[0].level, RuleLevel::MustNot);
        assert_eq!(doc.policies[0].statement, "Skip the check.");
        assert_eq!(doc.policies[1].level, RuleLevel::Should);

        let bad = AdrContentArgs {
            policies: vec![
                "Use it.".to_string(),
                "MUST: ok".to_string(),
                "Never.".to_string(),
            ],
            ..AdrContentArgs::default()
        };
        let err = content_from_flags("T", &bad).err();
        assert!(
            matches!(&err, Some(ActualError::AdrInvalid { reasons })
                if reasons.len() == 2
                    && reasons[0].starts_with("Policy 1 doesn't start with a level")
                    && reasons[1].starts_with("Policy 3 ")),
            "{err:?}"
        );
    }

    fn action(args: &[&str]) -> AdrAction {
        parse(args).action
    }

    fn parse(args: &[&str]) -> AdrArgs {
        use clap::Parser;
        let mut argv = vec!["adr"];
        argv.extend(args.iter().copied());
        AdrArgs::parse_from(argv)
    }

    #[test]
    fn exec_takes_the_signed_out_pathway_without_a_sign_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let tmp = tempdir().unwrap();
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        assert!(!signed_in());
        // Each stops, with the reason, before it reads or writes a file.
        for args in [
            vec!["restore", "x"],
            vec!["accept", "x"],
            vec!["reject", "x", "--reason", "r"],
            vec!["list", "--repo", "web"],
            vec!["list", "--state", "archived"],
            vec!["create", "--file", "docs/adr/a.md"],
        ] {
            let err = exec(&parse(&args)).unwrap_err();
            assert!(
                matches!(err, ActualError::AdrPathway(_)),
                "{args:?}: {err:?}"
            );
        }
        // `new` is `create`, which writes under `--root`; with no policy the
        // save check refuses it.
        let root = tmp.path().to_str().unwrap();
        assert!(matches!(
            exec(&parse(&["new", "T", "--root", root])),
            Err(ActualError::AdrInvalid { .. })
        ));
        exec(&parse(&["check", "--root", root, "--no-cloud"])).unwrap();
        exec(&parse(&["discover", "--root", root, "--no-cloud"])).unwrap();
        // `normalize` of an empty repository has nothing to convert.
        let _ = exec(&parse(&[
            "normalize",
            "--all",
            "--root",
            root,
            "--no-model",
        ]));
        exec(&parse(&["refresh", "--root", root, "--json"])).unwrap();
    }

    #[test]
    fn exec_takes_actual_ais_pathway_with_a_sign_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        assert!(signed_in());
        // A server with no routes, so every request fails after the dispatch.
        let server = mockito::Server::new();
        let _api = EnvGuard::set("ACTUAL_API_URL", &server.url());
        for args in [
            vec!["list", "--repo", REPO],
            vec!["show", "x"],
            vec!["create", "T", "--policy", "MUST: x", "--repo", REPO],
            vec!["update", "x", "--title", "T"],
            vec!["publish", "x"],
            vec!["unpublish", "x"],
            vec!["delete", "x"],
            vec!["restore", "x"],
            vec!["accept", "x"],
            vec!["reject", "x", "--reason", "r"],
        ] {
            let err = exec(&parse(&args)).unwrap_err();
            assert!(
                !matches!(err, ActualError::AdrPathway(_) | ActualError::NotLoggedIn),
                "{args:?}: {err:?}"
            );
        }
        // `--deciders` has nowhere to go in Actual AI.
        let err = exec(&parse(&[
            "create",
            "T",
            "--policy",
            "MUST: x",
            "--deciders",
            "Ana",
            "--repo",
            REPO,
        ]));
        assert!(matches!(err, Err(ActualError::AdrPathway(_))), "{err:?}");
        // `check`, `discover`, `normalize` and `refresh` read the files signed
        // in too.
        let repo = tempdir().unwrap();
        let root = repo.path().to_str().unwrap();
        exec(&parse(&["check", "--root", root, "--no-cloud"])).unwrap();
        exec(&parse(&["discover", "--root", root, "--no-cloud"])).unwrap();
        let _ = exec(&parse(&[
            "normalize",
            "--all",
            "--root",
            root,
            "--no-model",
        ]));
        exec(&parse(&["refresh", "--root", root, "--json"])).unwrap();
    }

    #[test]
    fn pick_repo_prefers_the_flag_then_the_origin_remote() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        // The app the sign-in stored names the add link, not the default.
        let _app = EnvGuard::remove("ACTUAL_AUTH_URL");
        let creds = store::load().unwrap().unwrap();
        store::save(&StoredCredentials {
            auth_url: Some("https://app.staging.actual.ai/".to_string()),
            ..creds
        })
        .unwrap();
        let mut server = mockito::Server::new();
        let _repos = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        let rt = runtime().unwrap();
        let session = rt.block_on(session(&api(&server))).unwrap();
        assert_eq!(session.org_id, ORG);

        let repo_dir = tempdir().unwrap();
        let pick = |flag: Option<&str>, dir: &Path| rt.block_on(pick_repo(&session, flag, dir));

        // An id is taken as given, with no lookup.
        assert_eq!(
            pick(Some(REPO), repo_dir.path()).unwrap(),
            RepoPick::Chosen(Repo {
                id: REPO.to_string(),
                label: REPO.to_string()
            })
        );
        // A name resolves through the connected repositories.
        assert_eq!(
            pick(Some("actual-cli"), repo_dir.path()).unwrap(),
            RepoPick::Chosen(Repo {
                id: REPO.to_string(),
                label: "actual-software/actual-cli".to_string()
            })
        );
        assert!(matches!(
            pick(Some("nope"), repo_dir.path()),
            Err(ActualError::RepoNotFound(_))
        ));

        // No flag: the origin remote decides.
        assert_eq!(
            pick(None, repo_dir.path()).unwrap(),
            RepoPick::Unresolved("this directory has no origin remote".to_string())
        );
        git_repo(
            repo_dir.path(),
            Some("git@github.com:actual-software/actual-cli.git"),
        );
        assert_eq!(
            pick(None, repo_dir.path()).unwrap(),
            RepoPick::Chosen(Repo {
                id: REPO.to_string(),
                label: "actual-software/actual-cli".to_string()
            })
        );
        let other = tempdir().unwrap();
        git_repo(
            other.path(),
            Some("https://github.com/someone/elsewhere.git"),
        );
        assert_eq!(
            pick(None, other.path()).unwrap(),
            RepoPick::Unresolved(format!(
                "someone/elsewhere is not a connected repository; add it in Actual AI at \
                 <https://app.staging.actual.ai/settings?section=repositories\
                 &add=someone/elsewhere&org={ORG}>, then run `actual adr refresh --full`"
            ))
        );
        let shared = tempdir().unwrap();
        git_repo(shared.path(), Some("https://github.com/third/web.git"));
        assert_eq!(
            pick(None, shared.path()).unwrap(),
            RepoPick::Ambiguous("third/web matches 2 connected repositories".to_string())
        );
        let odd = tempdir().unwrap();
        git_repo(odd.path(), Some("odd"));
        assert_eq!(
            pick(None, odd.path()).unwrap(),
            RepoPick::Unresolved("its origin remote (odd) doesn't name a repository".to_string())
        );
    }

    #[test]
    fn unconnected_note_names_the_reason_and_how_to_sync() {
        let create = unconnected_note("create", "this directory has no origin remote");
        assert!(create.contains(
            "No connected repository in Actual AI for this checkout: this directory has no \
             origin remote. `actual adr create` works on the files under docs/adr/, as it does \
             signed out, and decisions stay there; connect the repository in Actual AI or pass \
             `--repo` to save them there."
        ));
        let linked = unconnected_note(
            "create",
            &format!("a/b is not a connected repository; {ADD_AT}https://x/settings>"),
        );
        assert!(linked.contains("; add the repository or pass `--repo` to save them there."));
        assert!(!linked.contains("connect the repository in Actual AI"));
        let publish = unconnected_note("publish", "a/b is not a connected repository");
        assert!(publish.contains("`actual adr publish` works on the files"));
        assert!(publish.contains("connect the repository in Actual AI to save them there."));
        assert!(!publish.contains("--repo"));
        assert!(!create.contains('\n'));
    }

    /// An accepted decision file under `root`'s docs/adr/, with its id.
    fn accepted_file(root: &Path) -> String {
        let args = AdrCreateArgs {
            title: Some("Use Postgres".to_string()),
            content: AdrContentArgs {
                context: vec!["We need one relational store.".to_string()],
                policies: vec!["MUST: Use Postgres.".to_string()],
            },
            ..AdrCreateArgs::default()
        };
        local::write_new(&args, root, &today(), None)
            .unwrap()
            .adr_id
    }

    /// Only an origin on github.com whose owner and name are plain GitHub
    /// names gets a link, and the link keeps their case.
    #[test]
    fn add_repo_link_is_only_for_plain_github_remotes() {
        let link = |url: &str| {
            let remote = parse_git_remote_url(url).unwrap();
            add_repo_link("https://app.actual.ai", ORG, url, &remote)
        };
        let to = |slug: &str| {
            Some(format!(
                "https://app.actual.ai/settings?section=repositories&add={slug}&org={ORG}"
            ))
        };
        assert_eq!(
            link("git@github.com:My-Org/repo.name.git"),
            to("My-Org/repo.name")
        );
        assert_eq!(link("https://github.com/a_b/c"), to("a_b/c"));
        assert_eq!(link("https://GitHub.com/a/b/"), to("a/b"));
        assert_eq!(link("ssh://git@github.com:22/a/b.git"), to("a/b"));
        for other in [
            "git@gitlab.com:a/b.git",
            "https://github.com.evil.io/a/b",
            "git@notgithub.com:a/b",
            "https://gitlab.com/github.com/x",
            "https://github.com/x/y&section=plan",
            "https://github.com/x/..",
        ] {
            assert_eq!(link(other), None, "{other}");
        }
        let remote = parse_git_remote_url("git@github.com:a/b").unwrap();
        assert_eq!(
            add_repo_link(
                "https://app.actual.ai",
                "not-a-uuid",
                "git@github.com:a/b",
                &remote
            ),
            None
        );
    }

    /// After login, a GitHub checkout that isn't connected gets one line with
    /// its link; a connected one, or a lookup that fails, gets none.
    #[test]
    fn add_repo_hint_names_an_unconnected_github_checkout() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let _app = EnvGuard::remove("ACTUAL_AUTH_URL");
        let mut server = mockito::Server::new();
        let _api = EnvGuard::set("ACTUAL_API_URL", &server.url());
        let creds = store::load().unwrap().unwrap();
        let rt = runtime().unwrap();
        let hint = |dir: &Path| {
            rt.block_on(add_repo_hint(&creds, dir))
                .map(|line| console::strip_ansi_codes(&line).into_owned())
        };
        let elsewhere = tempdir().unwrap();
        git_repo(
            elsewhere.path(),
            Some("https://github.com/someone/elsewhere.git"),
        );
        let connected = tempdir().unwrap();
        git_repo(
            connected.path(),
            Some("git@github.com:actual-software/actual-cli.git"),
        );

        let repos = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        let line = hint(elsewhere.path()).unwrap();
        assert!(
            line.ends_with(&format!(
                "Add someone/elsewhere in Actual AI to use its decisions here: \
                 https://app.actual.ai/settings?section=repositories&add=someone/elsewhere&org={ORG}"
            )),
            "{line}"
        );
        assert_eq!(hint(connected.path()), None);
        repos.remove();

        let _down = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(500)
            .create();
        assert_eq!(hint(elsewhere.path()), None);
    }

    #[test]
    fn unconnected_picks_create_and_the_ids_this_checkout_has_files_for() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let _app = EnvGuard::remove("ACTUAL_AUTH_URL");
        let mut server = mockito::Server::new();
        let _repos = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        let _api = EnvGuard::set("ACTUAL_API_URL", &server.url());
        let none = tempdir().unwrap();
        let no_remote = ("create", "this directory has no origin remote".to_string());

        // `create` with no `--repo`, from `--root` or the working directory.
        let root = none.path().to_str().unwrap();
        assert_eq!(
            unconnected(&action(&["create", "T", "--root", root]), Path::new("/")).unwrap(),
            Some(no_remote.clone())
        );
        assert_eq!(
            unconnected(&action(&["create", "T"]), none.path()).unwrap(),
            Some(no_remote.clone())
        );
        // `--file` names its own checkout.
        let file = none.path().join("docs/adr/a.md");
        assert_eq!(
            unconnected(
                &action(&["create", "--file", file.to_str().unwrap()]),
                Path::new("/")
            )
            .unwrap(),
            Some(no_remote)
        );
        // `--repo` picks the repository, and nothing is looked up.
        assert_eq!(
            unconnected(&action(&["create", "T", "--repo", REPO]), none.path()).unwrap(),
            None
        );

        // A connected checkout, and one whose remote matches two, go to Actual AI.
        let connected = tempdir().unwrap();
        git_repo(
            connected.path(),
            Some("git@github.com:actual-software/actual-cli.git"),
        );
        assert_eq!(
            unconnected(&action(&["create", "T"]), connected.path()).unwrap(),
            None
        );
        let shared = tempdir().unwrap();
        git_repo(shared.path(), Some("https://github.com/third/web.git"));
        assert_eq!(
            unconnected(&action(&["create", "T"]), shared.path()).unwrap(),
            None
        );
        let elsewhere = tempdir().unwrap();
        git_repo(
            elsewhere.path(),
            Some("https://github.com/someone/elsewhere.git"),
        );
        assert_eq!(
            unconnected(&action(&["create", "T"]), elsewhere.path()).unwrap(),
            Some((
                "create",
                format!(
                    "someone/elsewhere is not a connected repository; add it in Actual AI at \
                     <https://app.actual.ai/settings?section=repositories&add=someone/elsewhere\
                     &org={ORG}>, then run `actual adr refresh --full`"
                )
            ))
        );

        // `update` and `publish` only for an id a file here carries.
        let id = accepted_file(none.path());
        for (args, command) in [
            (vec!["update", id.as_str(), "--title", "T"], "update"),
            (vec!["publish", id.as_str()], "publish"),
        ] {
            assert_eq!(
                unconnected(&action(&args), none.path()).unwrap(),
                Some((command, "this directory has no origin remote".to_string())),
                "{args:?}"
            );
        }
        for args in [
            vec!["update", "cloud-id", "--title", "T"],
            vec!["publish", "cloud-id"],
            vec!["delete", id.as_str()],
            vec!["list"],
        ] {
            assert_eq!(
                unconnected(&action(&args), none.path()).unwrap(),
                None,
                "{args:?}"
            );
        }
        // A file in a connected checkout goes to Actual AI as before.
        let synced = accepted_file(connected.path());
        assert_eq!(
            unconnected(&action(&["publish", synced.as_str()]), connected.path()).unwrap(),
            None
        );
    }

    #[test]
    fn signed_in_with_no_connected_repository_works_on_the_files() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        #[cfg(feature = "telemetry")]
        let _telemetry = telemetry::tests::sending_to_a_file(tmp.path());
        // A server with no routes: nothing here reaches it.
        let server = mockito::Server::new();
        let _api = EnvGuard::set("ACTUAL_API_URL", &server.url());
        let repo = tempdir().unwrap();
        let root = repo.path();

        // `create` writes an accepted file and its rule file, as signed out,
        // `--deciders` included.
        exec_signed_in_at(
            &action(&[
                "create",
                "Use Redis",
                "--policy",
                "MUST: Use Redis for caching.",
                "--deciders",
                "Ana",
                "--root",
                root.to_str().unwrap(),
            ]),
            root,
        )
        .unwrap();
        let written: Vec<_> = files::discover(root).decisions;
        assert_eq!(written.len(), 1);
        assert_eq!(
            written[0].meta.as_ref().unwrap().status.as_deref(),
            Some("accepted")
        );
        assert!(written[0].body.contains("Deciders: Ana"));
        // Each run sends its event, as a local write or review.
        #[cfg(feature = "telemetry")]
        let sent = |event: &str| {
            let records = crate::cli::commands::brief_telemetry::tests::take_captured();
            assert_eq!(records.len(), 1, "{records:?}");
            assert_eq!(records[0]["eventName"], event);
            telemetry::tests::own(&records[0])
        };
        #[cfg(feature = "telemetry")]
        {
            let created = sent(crate::telemetry::otlp::ADR_CREATED);
            assert_eq!(created["actual.adr.create.target"], "local");
            assert_eq!(created["actual.adr.create.status"], "accepted");
            assert_eq!(created["actual.adr.create.policies"], 1);
            assert_eq!(created["actual.adr.command.outcome"], "succeeded");
            assert_eq!(created["actual.adr.command.exit_code"], 0);
        }
        assert_eq!(
            std::fs::read_dir(root.join(".actual/rules"))
                .unwrap()
                .count(),
            1
        );
        // A flag only a connected repository takes is refused, with no login hint.
        let err = exec_signed_in_at(
            &action(&["create", "T", "--policy", "MUST: x", "--status", "draft"]),
            root,
        )
        .unwrap_err();
        assert!(
            matches!(&err, ActualError::AdrPathway(m) if !m.contains("actual login")),
            "{err:?}"
        );
        // Refused before it runs, as signed out: no event.
        #[cfg(feature = "telemetry")]
        assert!(crate::cli::commands::brief_telemetry::tests::take_captured().is_empty());

        // `publish` accepts a draft file `normalize` left, by its id.
        let id = accepted_file(root);
        let path = files::discover(root)
            .decisions
            .into_iter()
            .find(|file| file.adr_id() == Some(id.as_str()))
            .unwrap()
            .path;
        let text = std::fs::read_to_string(&path).unwrap();
        let draft = text
            .replacen("status: accepted", "status: draft", 1)
            .replacen("Status: accepted", "Status: proposed", 1);
        assert_ne!(draft, text);
        std::fs::write(&path, draft).unwrap();
        exec_signed_in_at(&action(&["publish", id.as_str()]), root).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Status: accepted"), "{text}");
        #[cfg(feature = "telemetry")]
        {
            let published = sent(crate::telemetry::otlp::ADR_REVIEWED);
            assert_eq!(published["actual.adr.review.action"], "publish");
            assert_eq!(published["actual.adr.review.pathway"], "local");
            assert_eq!(published["actual.adr.command.outcome"], "succeeded");
        }
        // `update` changes it on the files too.
        exec_signed_in_at(
            &action(&["update", id.as_str(), "--title", "Use Valkey"]),
            root,
        )
        .unwrap();
        assert!(files::discover(root)
            .decisions
            .iter()
            .any(|file| file.body.contains("# Use Valkey")));
        #[cfg(feature = "telemetry")]
        {
            let updated = sent(crate::telemetry::otlp::ADR_REVIEWED);
            assert_eq!(updated["actual.adr.review.action"], "update");
            assert_eq!(updated["actual.adr.review.pathway"], "local");
            assert_eq!(updated["actual.adr.command.outcome"], "succeeded");
        }
    }

    #[test]
    fn pick_repo_labels_an_unlisted_id_by_itself() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let _repos = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(
                r#"{"repositories":[{"repo_unique_id":"r-1","name":"solo","external_owner":"o"}]}"#,
            )
            .create();
        let rt = runtime().unwrap();
        let session = rt.block_on(session(&api(&server))).unwrap();
        let picked = rt
            .block_on(pick_repo(&session, Some("solo"), tmp.path()))
            .unwrap();
        assert_eq!(
            picked,
            RepoPick::Chosen(Repo {
                id: "r-1".to_string(),
                label: "o/solo".to_string()
            })
        );
    }

    #[test]
    fn session_needs_a_sign_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let tmp = tempdir().unwrap();
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        let rt = runtime().unwrap();
        assert!(matches!(
            rt.block_on(session(&AdrApiOptions::default())),
            Err(ActualError::NotLoggedIn)
        ));
    }

    /// The event each `adr` subcommand sends, or `None` for one PRIVACY.md
    /// names among the commands that send none. `create --all` is a path of
    /// `create` that sends none.
    #[cfg(feature = "telemetry")]
    const COMMAND_EVENTS: &[(&str, Option<&str>)] = {
        use crate::telemetry::otlp::{
            ADR_CREATED, ADR_DISCOVERED, ADR_NORMALIZED, ADR_REVIEWED, ADR_SURVEYED,
        };
        &[
            ("create", Some(ADR_CREATED)),
            ("create --all", None),
            ("list", None),
            ("show", None),
            ("update", Some(ADR_REVIEWED)),
            ("publish", Some(ADR_REVIEWED)),
            ("unpublish", Some(ADR_REVIEWED)),
            ("delete", Some(ADR_REVIEWED)),
            ("restore", Some(ADR_REVIEWED)),
            ("accept", Some(ADR_REVIEWED)),
            ("reject", Some(ADR_REVIEWED)),
            ("check", Some(ADR_DISCOVERED)),
            ("discover", Some(ADR_SURVEYED)),
            ("normalize", Some(ADR_NORMALIZED)),
            ("refresh", None),
            ("new", Some(ADR_CREATED)),
        ]
    };

    /// Every `adr` subcommand clap knows, aliases included, is in
    /// [`COMMAND_EVENTS`], and PRIVACY.md agrees with it: each event's entry
    /// in the `actual adr` section names the commands that send it, and the
    /// sentence after the entries names exactly the commands that send none.
    /// A new subcommand fails here until it sends its family's event or
    /// PRIVACY.md says it sends none.
    #[cfg(feature = "telemetry")]
    #[test]
    fn every_adr_command_sends_its_event_or_privacy_md_says_it_sends_none() {
        use clap::CommandFactory;
        use std::collections::BTreeSet;

        let mut known: BTreeSet<String> = BTreeSet::new();
        for sub in AdrArgs::command().get_subcommands() {
            known.insert(sub.get_name().to_string());
            known.extend(sub.get_all_aliases().map(str::to_string));
        }
        let classified: BTreeSet<String> = COMMAND_EVENTS
            .iter()
            .map(|(name, _)| name.to_string())
            .filter(|name| !name.contains(' '))
            .collect();
        assert_eq!(
            known, classified,
            "add each new `adr` subcommand to COMMAND_EVENTS with the event it sends"
        );

        let privacy = include_str!("../../../../PRIVACY.md");
        let start = privacy
            .find("The `actual adr` commands send one event per run:")
            .expect("PRIVACY.md's `actual adr` section");
        let section = &privacy[start..];
        let end = section
            .find("send none of them.")
            .expect("the sentence naming the `adr` commands that send no event");
        let section = &section[..end];
        let (entries, silent) = section
            .split_once("None of these events carries")
            .expect("the entries, then what they never carry");

        for &(name, event) in COMMAND_EVENTS {
            let Some(event) = event else { continue };
            let entry = entries
                .split("\n- ")
                .find(|entry| entry.starts_with(&format!("`{event}`")))
                .unwrap_or_else(|| panic!("PRIVACY.md has no entry for {event}"));
            let entry = entry.split_whitespace().collect::<Vec<_>>().join(" ");
            let command = name.split(' ').next().unwrap();
            assert!(
                entry.contains(&format!("`{command}`"))
                    || entry.contains(&format!("adr {command}`")),
                "PRIVACY.md's {event} entry doesn't name `{command}`: {entry}"
            );
        }

        let named: BTreeSet<String> = silent
            .split('`')
            .skip(1)
            .step_by(2)
            .filter_map(|quoted| quoted.strip_prefix("adr "))
            .map(str::to_string)
            .collect();
        let expected: BTreeSet<String> = COMMAND_EVENTS
            .iter()
            .filter(|(_, event)| event.is_none())
            .map(|(name, _)| name.to_string())
            .collect();
        assert_eq!(
            named, expected,
            "PRIVACY.md's sentence on the `adr` commands that send no event"
        );
    }
}
