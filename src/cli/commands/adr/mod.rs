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

pub(crate) use batch::upload_decisions;
mod cloud;
mod local;
mod record;
pub(crate) mod refresh;
mod signed_out;
mod telemetry;

use std::io::IsTerminal;
use std::path::Path;

use crate::adr::context_file::{ContextFile, Policy};
use crate::adr::files::{self, DECISION_DIR};
use crate::adr::pair::rule_spelling;
use crate::api::adr_types::{LifecycleAction, SaveStatus};
use crate::api::{resolve_api_url, ActualApiClient};
use crate::auth::refresh::ensure_fresh;
use crate::auth::store;
use crate::cli::args::{AdrAction, AdrApiOptions, AdrArgs, AdrContentArgs};
use crate::cli::commands::repo::{
    self,
    identity::{label, Resolution},
    Trigger,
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

/// The decision files under `docs/adr/` in the checkout at `root`, as
/// signed-out `adr list --json` shows them, all of them. Reads only files.
pub(crate) fn decision_files(root: &Path) -> Vec<serde_json::Value> {
    signed_out::file_decisions(root)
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
    let creating_all = matches!(action, AdrAction::Create(a) if a.all);
    let (unconnected, added) = runtime()?.block_on(async {
        let session = session(api).await?;
        Ok::<_, ActualError>(match pick_repo(&session, None, &dir).await? {
            // `create` adds the checkout's repository, unless it may not.
            RepoPick::Unresolved(reason) if command == "create" => {
                match repo::add_automatically(&session, &dir, Trigger::Create).await {
                    Ok(Some(added)) => (None, Some(added)),
                    Ok(None) => (Some((command, reason)), None),
                    Err(problem) => {
                        eprintln!("{} {problem}", theme::hint(&theme::BULLET));
                        (Some((command, reason)), None)
                    }
                }
            }
            RepoPick::Unresolved(reason) => (Some((command, reason)), None),
            RepoPick::Chosen(_) | RepoPick::Ambiguous(_) => (None, None),
        })
    })?;
    if let Some(added) = added {
        eprintln!("{} {}", theme::hint(&theme::BULLET), added.line());
        repo::announced(&added.root);
        if let Some(line) = added.pointer_line() {
            eprintln!("{} {line}", theme::hint(&theme::BULLET));
        }
        // `create --all` sends them itself.
        if !creating_all {
            eprintln!(
                "{} {}",
                theme::hint(&theme::BULLET),
                repo::upload_line(&added.root, api)
            );
        }
    }
    Ok(unconnected)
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
    format!(
        "{} {}. `actual adr {command}` works on \
         the files under {DECISION_DIR}/, as it does signed out, and decisions stay there; run \
         `actual repo add`{repo_flag} to save them there.",
        theme::hint("adr"),
        sanitize_server_text(reason)
    )
}

/// Whether a person is at the terminal, read from standard input. A coding
/// agent's shell tool, a script and CI all run without one.
fn interactive() -> bool {
    std::io::stdin().is_terminal()
}

/// Whether a person, not a coding agent, is at the terminal: [`interactive`],
/// and no agent's variables in this process. An agent that gives its shell a
/// terminal is still an agent.
fn a_person_decides() -> bool {
    interactive() && coding_agent().is_none()
}

/// The coding agent this run was started under (`claude-code`, `codex` or
/// `cursor`), from the variables those agents set on the commands their
/// shell tools run, as telemetry's `actual.agent.host` reads them; `None` at
/// an ordinary terminal, in a script or in CI.
///
/// Not a proof: an agent that clears its own environment passes for a
/// person, and a terminal an agent opened carries its variables. It only
/// picks safe defaults: an explicit command runs as asked, and whether an
/// agent may run one is the agent's permission prompt's to decide.
pub(crate) fn coding_agent() -> Option<&'static str> {
    coding_agent_in(|name| std::env::var(name).ok())
}

fn coding_agent_in(var: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    match crate::cli::commands::hook_host::agent_host(var) {
        "other" => None,
        agent => Some(agent),
    }
}

/// Repository policy is separate from the user's CLI configuration.
fn default_status(root: &Path) -> Result<SaveStatus, ActualError> {
    use crate::config::paths::{read_capped, MAX_CONFIG_SIZE};

    #[derive(serde::Deserialize, Default)]
    struct RepoConfig {
        #[serde(default)]
        adr: AdrConfig,
    }
    #[derive(serde::Deserialize, Default)]
    struct AdrConfig {
        default_status: Option<SaveStatus>,
    }
    let path = super::impl_check::checkout_root(root).join(".actual/config.yaml");
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Err(ActualError::ConfigError(format!(
                "{} must be a regular file.",
                path.display()
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SaveStatus::Accepted),
        Err(e) => {
            return Err(ActualError::ConfigError(format!(
                "Cannot read {}: {e}",
                path.display()
            )))
        }
    };
    let (bytes, _) = read_capped(&path, MAX_CONFIG_SIZE)
        .map_err(|e| ActualError::ConfigError(format!("Cannot read {}: {e}", path.display())))?;
    if bytes.len() > MAX_CONFIG_SIZE {
        return Err(ActualError::ConfigError(format!(
            "{} exceeds 1 MiB.",
            path.display()
        )));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| ActualError::ConfigError(format!("{} must be UTF-8.", path.display())))?;
    let config: RepoConfig = crate::yaml::from_repo_str(text).map_err(|_| {
        ActualError::ConfigError(format!(
            "Check the YAML in {}. Set adr.default_status to accepted or draft.",
            path.display()
        ))
    })?;
    Ok(config.adr.default_status.unwrap_or(SaveStatus::Accepted))
}

fn create_status(
    root: &Path,
    flag: Option<SaveStatus>,
    agent: bool,
) -> Result<SaveStatus, ActualError> {
    match flag {
        Some(status) => Ok(status),
        None if agent => Ok(SaveStatus::Draft),
        None => default_status(root),
    }
}

/// `normalize --push` still drafts without a person at a terminal.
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
pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, ActualError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| ActualError::InternalError(format!("failed to build tokio runtime: {e}")))
}

/// Pretty JSON for `--json`. The CLI's own types always serialize.
pub(crate) fn json_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"))
}

/// A signed-in client and the organization its token was issued for, which
/// every decision route requires.
pub(crate) struct Session {
    pub(crate) client: ActualApiClient,
    pub(crate) org_id: String,
}

/// The stored sign-in, renewed if it is about to expire.
pub(crate) async fn session(api: &AdrApiOptions) -> Result<Session, ActualError> {
    let creds = store::load()?.ok_or(ActualError::NotLoggedIn)?;
    let creds = ensure_fresh(creds).await?;
    let base = resolve_api_url(api.api_url.as_deref());
    crate::auth::actual_token::ensure_destination(&base)?;
    let client = ActualApiClient::new(&base)?.with_bearer(&creds.access_token);
    Ok(Session {
        client,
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
    /// The checkout's repository isn't in Actual AI yet.
    Unresolved(String),
    /// Several repositories could be the checkout's, or `.actual/repo.json`
    /// names one that can't be used: only the person can pick.
    Ambiguous(String),
}

impl From<&Resolution> for RepoPick {
    fn from(resolution: &Resolution) -> Self {
        match resolution {
            Resolution::Found { repo, .. } => Self::Chosen(Repo {
                id: repo.repo_unique_id.clone(),
                label: label(repo),
            }),
            Resolution::NotAdded(reason) => Self::Unresolved(reason.clone()),
            Resolution::Ambiguous(reason) => Self::Ambiguous(reason.clone()),
        }
    }
}

/// `--repo` (an id, a name or `owner/name`) when given, else the repository
/// the checkout at `dir` uses, as [`repo::identity`] finds it. A `--repo`
/// value that matches nothing is an error. What the lookup has to say, such
/// as that the checkout is a fork, goes to standard error.
async fn pick_repo(
    session: &Session,
    flag: Option<&str>,
    dir: &Path,
) -> Result<RepoPick, ActualError> {
    let found = repo::find(session, flag, dir).await?;
    for note in &found.notes {
        eprintln!("{} {note}", theme::hint(&theme::BULLET));
    }
    if let Some(added) = &found.announce {
        eprintln!("{} {}", theme::hint(&theme::BULLET), added.message);
        repo::announced(&found.checkout.root);
    }
    Ok(RepoPick::from(&found.resolution))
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
    /// temporary config directory the guards point at. `ACTUAL_TOKEN` and
    /// `CI` are cleared, as at a person's terminal, so a CI runner neither
    /// signs in another way nor turns off adding.
    pub(super) fn sign_in(dir: &Path) -> (EnvGuard, EnvGuard, EnvGuard, EnvGuard) {
        let g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", dir.to_str().unwrap());
        let g3 = EnvGuard::remove("ACTUAL_TOKEN");
        let g4 = EnvGuard::remove("CI");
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
        (g1, g2, g3, g4)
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
    fn an_agent_is_read_from_the_variables_agents_set() {
        let none = |_: &str| None;
        assert_eq!(coding_agent_in(none), None);
        let claude = |name: &str| (name == "CLAUDECODE").then(|| "1".to_string());
        assert_eq!(coding_agent_in(claude), Some("claude-code"));
        let codex = |name: &str| (name == "CODEX_THREAD_ID").then(|| "t".to_string());
        assert_eq!(coding_agent_in(codex), Some("codex"));
        let cursor = |name: &str| (name == "CURSOR_AGENT").then(|| "1".to_string());
        assert_eq!(coding_agent_in(cursor), Some("cursor"));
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
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let _no_agent = crate::testutil::without_coding_agent();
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
        let _no_agent = crate::testutil::without_coding_agent();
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
            RepoPick::Unresolved("This checkout isn't in Actual AI yet".to_string())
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
            RepoPick::Unresolved("someone/elsewhere isn't in Actual AI yet".to_string())
        );
        // A fork's owner no longer matches another owner's repository by
        // its name alone.
        let fork = tempdir().unwrap();
        git_repo(fork.path(), Some("https://github.com/third/web.git"));
        assert_eq!(
            pick(None, fork.path()).unwrap(),
            RepoPick::Unresolved("third/web isn't in Actual AI yet".to_string())
        );
        let odd = tempdir().unwrap();
        git_repo(odd.path(), Some("odd"));
        assert_eq!(
            pick(None, odd.path()).unwrap(),
            RepoPick::Unresolved("This checkout isn't in Actual AI yet".to_string())
        );
    }

    #[test]
    fn unconnected_note_names_the_reason_and_how_to_sync() {
        let create = unconnected_note("create", "This checkout isn't in Actual AI yet");
        assert!(create.contains(
            "This checkout isn't in Actual AI yet. `actual adr create` works on the files under docs/adr/, as it does signed out, and \
             decisions stay there; run `actual repo add` or pass `--repo` to save them there."
        ));
        let publish = unconnected_note("publish", "a/b isn't in Actual AI yet");
        assert!(publish.contains("`actual adr publish` works on the files"));
        assert!(publish.contains("run `actual repo add` to save them there."));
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
            allow_duplicate: true,
            ..AdrCreateArgs::default()
        };
        local::write_new(&args, root, &today(), None)
            .unwrap()
            .adr_id
    }

    #[test]
    fn unconnected_picks_create_and_the_ids_this_checkout_has_files_for() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let mut server = mockito::Server::new();
        let _repos = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        let _api = EnvGuard::set("ACTUAL_API_URL", &server.url());
        let none = tempdir().unwrap();
        let no_remote = ("create", "This checkout isn't in Actual AI yet".to_string());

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

        // A connected checkout goes to Actual AI.
        let connected = tempdir().unwrap();
        git_repo(
            connected.path(),
            Some("git@github.com:actual-software/actual-cli.git"),
        );
        assert_eq!(
            unconnected(&action(&["create", "T"]), connected.path()).unwrap(),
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
                "someone/elsewhere isn't in Actual AI yet".to_string()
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
                Some((command, "This checkout isn't in Actual AI yet".to_string())),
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

    /// An address nothing listens on.
    fn closed_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    /// Only the server's answer that the repository isn't connected takes the
    /// files' pathway. A lookup or a sign-in renewal that fails stops the
    /// command with its error.
    #[test]
    fn unconnected_stops_on_a_failed_lookup_instead_of_taking_the_files() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let _guards = sign_in(tmp.path());
        let checkout = tempdir().unwrap();
        git_repo(
            checkout.path(),
            Some("git@github.com:actual-software/actual-cli.git"),
        );
        let create = action(&["create", "T"]);
        let exit_code = |api_url: &str, case: &str| {
            let _api = EnvGuard::set("ACTUAL_API_URL", api_url);
            match unconnected(&create, checkout.path()) {
                Err(err) => err.exit_code(),
                Ok(pick) => panic!("{case}: expected an error, got {pick:?}"),
            }
        };

        assert_eq!(exit_code(&closed_url(), "connection refused"), 3);
        for (status, body, case, code) in [
            (500, r#"{"error":"internal","message":"boom"}"#, "500", 3),
            (503, "", "503", 3),
            (200, "<html>Sign in</html>", "non-JSON 200", 3),
            (401, "", "401", 2),
        ] {
            let mut server = mockito::Server::new();
            let _repos = server
                .mock("GET", "/v1/connected-repos")
                .match_query(mockito::Matcher::Any)
                .with_status(status)
                .with_body(body)
                .create();
            assert_eq!(exit_code(&server.url(), case), code, "{case}");
        }

        // An expired sign-in whose renewal fails never reaches a lookup that
        // would answer "not connected".
        let mut server = mockito::Server::new();
        let lookup = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"{"repositories":[]}"#)
            .expect(0)
            .create();
        let mut auth = mockito::Server::new();
        let _turned_down = auth
            .mock("POST", "/api/oauth/token")
            .with_status(400)
            .with_body(r#"{"error":"invalid_grant"}"#)
            .create();
        for (auth_url, case, code) in [
            (closed_url(), "auth server unreachable", 3),
            (auth.url(), "renewal turned down", 2),
        ] {
            let mut creds = store::load().unwrap().unwrap();
            creds.expires_at = Some(chrono::Utc::now() - chrono::Duration::hours(1));
            creds.refresh_token = "refresh".to_string();
            creds.auth_url = Some(auth_url);
            store::save(&creds).unwrap();
            assert_eq!(exit_code(&server.url(), case), code, "{case}");
        }
        lookup.assert();
    }

    #[test]
    fn pick_repo_stops_on_a_lookup_that_times_out() {
        // Connections queue in the backlog and are never answered.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = ActualApiClient::new_with_timeout(
            &format!("http://{}", listener.local_addr().unwrap()),
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(300),
        )
        .unwrap()
        .with_bearer("tok");
        let session = Session {
            client,
            org_id: ORG.to_string(),
        };
        let checkout = tempdir().unwrap();
        git_repo(
            checkout.path(),
            Some("git@github.com:actual-software/actual-cli.git"),
        );
        let err = runtime()
            .unwrap()
            .block_on(pick_repo(&session, None, checkout.path()))
            .unwrap_err();
        assert_eq!(err.exit_code(), 3, "{err:?}");
    }

    #[test]
    fn signed_in_with_no_connected_repository_works_on_the_files() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _no_agent = crate::testutil::without_coding_agent();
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
        // The same decision again is a likely duplicate: refused, with
        // nothing written, until `--allow-duplicate` writes it (#1125).
        let again = |extra: &[&str]| {
            let mut args = vec![
                "create",
                "Use Redis",
                "--policy",
                "MUST: Use Redis for caching.",
                "--root",
                root.to_str().unwrap(),
            ];
            args.extend_from_slice(extra);
            exec_signed_in_at(&action(&args), root)
        };
        let err = again(&[]).unwrap_err();
        assert!(matches!(err, ActualError::AdrDuplicate { .. }), "{err:?}");
        assert_eq!(files::discover(root).decisions.len(), 1);
        #[cfg(feature = "telemetry")]
        assert_eq!(
            sent(crate::telemetry::otlp::ADR_CREATED)["actual.adr.command.outcome"],
            "duplicate"
        );
        again(&["--allow-duplicate"]).unwrap();
        assert_eq!(files::discover(root).decisions.len(), 2);
        #[cfg(feature = "telemetry")]
        assert_eq!(
            sent(crate::telemetry::otlp::ADR_CREATED)["actual.adr.command.outcome"],
            "succeeded"
        );
        // A flag only a connected repository takes is refused, with no login hint.
        let err = exec_signed_in_at(&action(&["create", "--all"]), root).unwrap_err();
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
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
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
