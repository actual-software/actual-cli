//! Which repository in Actual AI a checkout is. The first of these that
//! matches wins:
//!
//! 1. `--repo`;
//! 2. the `origin` remote, by the same host, owner and name. An SSH host
//!    alias from `~/.ssh/config` (`git@github-work:acme/api.git`) counts as
//!    the host it names, as `ssh -G` reads it;
//! 3. `.actual/repo.json`, which names the repository by id. One that isn't
//!    in the organization, or whose first commit isn't the checkout's, is
//!    ignored with a notice;
//! 4. the other remotes, `upstream` first, then the rest by name;
//! 5. the checkout's first commit (skipped in a shallow clone), when exactly
//!    one repository in the organization has it.
//!
//! Nothing matching means the repository isn't in Actual AI yet.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::types::ConnectedRepository;
use crate::cli::commands::advisor::resolve_repo_name;
use crate::error::{sanitize_server_text, ActualError};

/// The file a checkout names its repository in, relative to its root.
pub(crate) const POINTER_FILE: &str = ".actual/repo.json";

/// The host a repository added without a remote is stored with.
pub(crate) const LOCAL_HOST: &str = "local";

/// How long one git read may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// A git remote reduced to what names its repository: the
/// `gitlab.com` / `acme/platform` / `api` of
/// `git@gitlab.com:acme/platform/api.git`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remote {
    pub(crate) host: String,
    /// The whole owner path, so a GitLab subgroup keeps every level.
    pub(crate) owner: String,
    pub(crate) name: String,
}

impl Remote {
    /// Parse a remote URL: SSH (`git@host:owner/name.git`), HTTPS, `ssh://`
    /// and `git://`, with or without `user@`, a port and `.git`. The host is
    /// lower-cased, loses `www.`, and `ssh.github.com` is `github.com`. A
    /// path on disk, or a URL with fewer than two path segments, names no
    /// repository.
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let url = url.trim().trim_end_matches('/');
        let url = url.strip_suffix(".git").unwrap_or(url);
        let (authority, path) = match url.split_once("://") {
            Some((scheme, rest)) => {
                if scheme.eq_ignore_ascii_case("file") {
                    return None;
                }
                rest.split_once('/')?
            }
            // scp-like `[user@]host:path`, which has a colon before any slash.
            None => {
                let (authority, path) = url.split_once(':')?;
                if authority.is_empty() || authority.contains('/') {
                    return None;
                }
                (authority, path)
            }
        };
        let host = authority.rsplit('@').next()?;
        let host = host.split(':').next()?.to_ascii_lowercase();
        let host = host.strip_prefix("www.").unwrap_or(&host);
        let host = match host {
            "ssh.github.com" => "github.com",
            other => other,
        };
        if host.is_empty() {
            return None;
        }
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let (name, owner) = segments.split_last()?;
        if owner.is_empty() {
            return None;
        }
        Some(Self {
            host: host.to_string(),
            owner: owner.join("/"),
            name: (*name).to_string(),
        })
    }

    /// The remote a repository in Actual AI is stored with, read from its
    /// URL: `https://<host>/<owner>/<name>`, or `local:<name>` for one
    /// added without a remote. A row with no URL, from an older
    /// api-service, is a GitHub repository.
    pub(crate) fn of(repo: &ConnectedRepository) -> Self {
        if let Some(name) = repo.url.strip_prefix("local:") {
            return Self {
                host: LOCAL_HOST.to_string(),
                owner: repo.external_owner.clone(),
                name: name.to_string(),
            };
        }
        Self::parse(&repo.url).unwrap_or_else(|| Self {
            host: "github.com".to_string(),
            owner: repo.external_owner.clone(),
            name: repo.name.clone(),
        })
    }

    /// The same repository: the same host, and the same owner and name
    /// whatever their case.
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.host == other.host
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.name.eq_ignore_ascii_case(&other.name)
    }

    pub(crate) fn is_local(&self) -> bool {
        self.host == LOCAL_HOST
    }

    /// `owner/name`, as people name a repository.
    pub(crate) fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// How a person names a repository in Actual AI: `owner/name`, or only its
/// name for one added without a remote.
pub(crate) fn label(repo: &ConnectedRepository) -> String {
    // A `--repo` id the organization's list didn't hold is named by itself.
    if repo.url.is_empty() && repo.external_owner.is_empty() {
        return sanitize_server_text(&repo.name);
    }
    let remote = Remote::of(repo);
    sanitize_server_text(&if remote.is_local() {
        remote.name
    } else {
        remote.slug()
    })
}

/// What `.actual/repo.json` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pointer {
    Missing,
    Repo(String),
    /// It's there but doesn't name a repository, and why.
    Unreadable(String),
}

#[derive(Serialize, Deserialize)]
struct PointerFile {
    repo: String,
}

/// What a lookup needs to know about a checkout, read with git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checkout {
    /// The top of the working tree, or the directory itself outside git.
    pub(crate) root: PathBuf,
    /// Each remote's name and URL: `origin`, `upstream`, then the rest by
    /// name.
    pub(crate) remotes: Vec<(String, String)>,
    /// The SHA of the first commit; `None` in a shallow clone or before the
    /// first commit.
    pub(crate) root_commit: Option<String>,
    /// The branch `origin/HEAD` names, else the one checked out.
    pub(crate) default_branch: Option<String>,
    pub(crate) pointer: Pointer,
}

impl Checkout {
    /// Read the checkout `dir` is in.
    pub(crate) async fn read(dir: &Path) -> Self {
        let root = git(dir, &["rev-parse", "--show-toplevel"])
            .await
            .map_or_else(|| dir.to_path_buf(), PathBuf::from);
        let mut remotes = remotes(&root).await;
        remotes.sort_by_key(|(name, _)| match name.as_str() {
            "origin" => (0, String::new()),
            "upstream" => (1, String::new()),
            other => (2, other.to_string()),
        });
        let shallow = git(&root, &["rev-parse", "--is-shallow-repository"])
            .await
            .is_some_and(|out| out == "true");
        let root_commit = if shallow {
            None
        } else {
            // A history that merged another has several; the oldest is last.
            git(&root, &["rev-list", "--max-parents=0", "HEAD"])
                .await
                .and_then(|out| out.lines().last().map(str::to_string))
        };
        let default_branch = match git(
            &root,
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        )
        .await
        {
            Some(branch) => branch.strip_prefix("origin/").map(str::to_string),
            None => git(&root, &["branch", "--show-current"]).await,
        };
        let pointer = read_pointer(&root);
        Self {
            root,
            remotes,
            root_commit,
            default_branch,
            pointer,
        }
    }

    /// Only what a cached lookup is keyed by: the remotes and
    /// `.actual/repo.json`, plus the first commit when it has no origin
    /// remote and no pointer. One or two git runs, where [`Self::read`] takes six.
    pub(crate) async fn read_key(dir: &Path) -> Self {
        let remotes = remotes(dir).await;
        let pointer = read_pointer(dir);
        let has_origin = remotes.iter().any(|(name, _)| name == "origin");
        let root_commit = if !has_origin && !matches!(pointer, Pointer::Repo(_)) {
            git(dir, &["rev-list", "--max-parents=0", "HEAD"])
                .await
                .and_then(|out| out.lines().last().map(str::to_string))
        } else {
            None
        };
        Self {
            root: dir.to_path_buf(),
            remotes,
            root_commit,
            default_branch: None,
            pointer,
        }
    }

    /// The URL of the `origin` remote.
    pub(crate) fn origin_url(&self) -> Option<&str> {
        self.remotes
            .iter()
            .find(|(name, _)| name == "origin")
            .map(|(_, url)| url.as_str())
    }

    /// The remote the checkout itself is: `origin`, else the first remote
    /// that names a repository.
    pub(crate) fn own_remote(&self) -> Option<Remote> {
        self.remotes.iter().find_map(|(_, url)| Remote::parse(url))
    }

    /// The name a repository added without a remote gets: the checkout's
    /// directory name, lower-cased.
    /// Characters a repository name can't hold become `-`.
    pub(crate) fn dir_name(&self) -> String {
        let lowered = self
            .root
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let mut name = String::new();
        for c in lowered.chars() {
            let c = if c.is_ascii_alphanumeric() || "._~-".contains(c) {
                c
            } else {
                '-'
            };
            if !(c == '-' && name.ends_with('-')) {
                name.push(c);
            }
        }
        let name = name.trim_matches(|c| c == '-' || c == '.').to_string();
        if name.is_empty() {
            "repository".to_string()
        } else {
            name
        }
    }
}

/// Each remote's name and URL, as one git run reads them from the config,
/// with an SSH host alias replaced by the host `~/.ssh/config` names.
async fn remotes(dir: &Path) -> Vec<(String, String)> {
    let config = git(
        dir,
        &[
            "config",
            "--get-regexp",
            r"^(remote\..*\.url|url\..*\.insteadof)$",
        ],
    )
    .await
    .unwrap_or_default();
    let mut remotes = remotes_from_config(&config);
    let mut resolved: Vec<(String, Option<String>)> = Vec::new();
    for (_, url) in &mut remotes {
        let Some(span) = ssh_host_span(url) else {
            continue;
        };
        let alias = url[span.clone()].to_string();
        let hostname = match resolved.iter().find(|(host, _)| *host == alias) {
            Some((_, hostname)) => hostname.clone(),
            None => {
                let hostname = ssh_hostname(&alias).await;
                resolved.push((alias.clone(), hostname.clone()));
                hostname
            }
        };
        if let Some(hostname) = hostname.filter(|h| !h.eq_ignore_ascii_case(&alias)) {
            url.replace_range(span, &hostname);
        }
    }
    remotes
}

/// Where the host of an SSH remote (`[user@]host:path`, `ssh://[user@]host[:port]/path`)
/// sits in `url`, when it is a name ssh could hold an alias for.
fn ssh_host_span(url: &str) -> Option<std::ops::Range<usize>> {
    let (start, rest) = match url.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.to_ascii_lowercase();
            if !matches!(scheme.as_str(), "ssh" | "git+ssh" | "ssh+git") {
                return None;
            }
            (url.len() - rest.len(), rest)
        }
        None => {
            let (authority, _) = url.split_once(':')?;
            if authority.is_empty() || authority.contains('/') {
                return None;
            }
            (0, url)
        }
    };
    let end = rest.find(['/', ':']).unwrap_or(rest.len());
    let host_start = rest[..end].rfind('@').map_or(0, |at| at + 1);
    let host = &rest[host_start..end];
    // Only a plain host name, which ssh can't read as an option.
    plain_host(host).then_some(start + host_start..start + end)
}

/// A host name of letters, digits, `.`, `-` and `_`, not starting with `-`.
fn plain_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
}

/// The host `~/.ssh/config` sends `alias` to, as `ssh -G` prints it: read
/// locally, with no connection made. `None` when ssh isn't there or fails.
async fn ssh_hostname(alias: &str) -> Option<String> {
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(["-G", "--", alias])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let child = cmd.spawn().ok()?;
    let output = match tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) if output.status.success() => output,
        _ => return None,
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(|host| host.trim().to_string())
        .filter(|host| plain_host(host))
}

/// The remotes `git config --get-regexp` printed, each URL rewritten by
/// the longest `url.<base>.insteadOf` prefix it starts with, as
/// `git remote get-url` rewrites it.
fn remotes_from_config(config: &str) -> Vec<(String, String)> {
    let mut rewrites: Vec<(&str, &str)> = Vec::new();
    let mut remotes = Vec::new();
    for line in config.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let value = value.trim();
        if let Some(base) = key
            .strip_prefix("url.")
            .and_then(|rest| rest.strip_suffix(".insteadof"))
        {
            rewrites.push((value, base));
        } else if let Some(name) = key
            .strip_prefix("remote.")
            .and_then(|rest| rest.strip_suffix(".url"))
        {
            remotes.push((name.to_string(), value.to_string()));
        }
    }
    remotes
        .into_iter()
        .filter(|(_, url)| !url.is_empty())
        .map(|(name, url)| {
            let url = rewrites
                .iter()
                .filter(|(prefix, _)| !prefix.is_empty() && url.starts_with(prefix))
                .max_by_key(|(prefix, _)| prefix.len())
                .map_or(url.clone(), |(prefix, base)| {
                    format!("{base}{}", &url[prefix.len()..])
                });
            (name, url)
        })
        .collect()
}

/// Run git in `dir` and return its trimmed output, or `None` when it fails,
/// prints nothing, or takes longer than [`GIT_TIMEOUT`].
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let child = cmd.spawn().ok()?;
    match tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) if output.status.success() => {
            let out = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

/// The largest `.actual/repo.json` read.
const POINTER_MAX_BYTES: u64 = 4096;

fn read_pointer(root: &Path) -> Pointer {
    let path = root.join(POINTER_FILE);
    // Only a small regular file: a committed symlink could point anywhere.
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() <= POINTER_MAX_BYTES => {}
        Ok(_) => return Pointer::Unreadable("it isn't a small regular file".to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Pointer::Missing,
        Err(e) => return Pointer::Unreadable(e.to_string()),
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => return Pointer::Unreadable(e.to_string()),
    };
    match serde_json::from_str::<PointerFile>(&text) {
        Ok(file) if Uuid::parse_str(&file.repo).is_ok() => Pointer::Repo(file.repo),
        Ok(_) => Pointer::Unreadable("its \"repo\" isn't a repository id".to_string()),
        Err(e) => Pointer::Unreadable(e.to_string()),
    }
}

/// Write `.actual/repo.json` under `root` naming `repo_id`.
pub(crate) fn write_pointer(root: &Path, repo_id: &str) -> Result<(), ActualError> {
    let path = root.join(POINTER_FILE);
    let text = serde_json::to_string_pretty(&PointerFile {
        repo: repo_id.to_string(),
    })
    .map_err(|e| ActualError::InternalError(e.to_string()))?;
    // Never write through a symlink a checkout committed: `.actual` must be
    // a directory, and the file is replaced, not written into.
    let dir = root.join(".actual");
    if std::fs::symlink_metadata(&dir).is_ok_and(|meta| !meta.is_dir()) {
        return Err(ActualError::ConfigError(format!(
            "Couldn't write {}: {} isn't a directory.",
            path.display(),
            dir.display()
        )));
    }
    crate::adr::files::write_atomic(&path, &format!("{text}\n"))
        .map_err(|e| ActualError::ConfigError(format!("Couldn't write {}: {e}", path.display())))
}

/// How a lookup found the checkout's repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "kind", content = "remote")]
pub(crate) enum Via {
    Flag,
    Pointer,
    /// A remote, by its name.
    Remote(String),
    RootCommit,
}

impl Via {
    /// Why the lookup picked the repository, for `actual repo show`.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Flag => "--repo names it".to_string(),
            Self::Pointer => format!("{POINTER_FILE} names it"),
            Self::Remote(name) => format!("the {name} remote matches it"),
            Self::RootCommit => "the checkout's first commit matches it".to_string(),
        }
    }
}

/// What a lookup found.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Resolution {
    Found {
        repo: ConnectedRepository,
        via: Via,
    },
    /// No repository in the organization is the checkout's, and why.
    NotAdded(String),
    /// Several are, and how to pick one.
    Ambiguous(String),
}

/// Find the checkout's repository among the organization's `repos`, with
/// the notices the lookup has for the person: a `.actual/repo.json` it
/// ignored, and why. A `--repo` value that matches none is an error.
pub(crate) fn resolve(
    flag: Option<&str>,
    checkout: &Checkout,
    repos: &[ConnectedRepository],
) -> Result<(Resolution, Vec<String>), ActualError> {
    let found = |repo: &ConnectedRepository, via| Resolution::Found {
        repo: repo.clone(),
        via,
    };
    let mut notes = Vec::new();
    if let Some(value) = flag {
        let id = if Uuid::parse_str(value).is_ok() {
            value.to_string()
        } else {
            resolve_repo_name(value, repos)?
        };
        let resolution = match repos.iter().find(|repo| repo.repo_unique_id == id) {
            Some(repo) => found(repo, Via::Flag),
            // An id the list doesn't hold is left to the route to judge.
            None => found(
                &ConnectedRepository {
                    repo_unique_id: id.clone(),
                    name: id,
                    external_owner: String::new(),
                    url: String::new(),
                    root_commit: None,
                },
                Via::Flag,
            ),
        };
        return Ok((resolution, notes));
    }
    let (origin, others): (Vec<_>, Vec<_>) = checkout
        .remotes
        .iter()
        .partition(|(name, _)| name == "origin");
    // The origin remote comes before the pointer, so a fork's pointer merged
    // into the original can't move the original's checkouts.
    if let Some(resolution) = match_remotes(&origin, repos) {
        return Ok((resolution, notes));
    }
    match &checkout.pointer {
        Pointer::Repo(id) => match repos.iter().find(|repo| &repo.repo_unique_id == id) {
            Some(repo)
                if repo.root_commit.is_some()
                    && checkout.root_commit.is_some()
                    && repo.root_commit != checkout.root_commit =>
            {
                notes.push(format!(
                    "{POINTER_FILE} names {}, whose first commit isn't this checkout's, so it \
                     was ignored. Run `actual repo link <owner/name>` to name the right one.",
                    label(repo)
                ));
            }
            Some(repo) => return Ok((found(repo, Via::Pointer), notes)),
            None => notes.push(format!(
                "{POINTER_FILE} names a repository that isn't in your organization in Actual AI, \
                 so it was ignored. Run `actual repo link <owner/name>` to name the right one."
            )),
        },
        Pointer::Unreadable(_) => notes.push(format!(
            "{POINTER_FILE} doesn't name a repository id, so it was ignored. Run `actual repo \
             link <owner/name>` to write it again."
        )),
        Pointer::Missing => {}
    }
    if let Some(resolution) = match_remotes(&others, repos) {
        return Ok((resolution, notes));
    }
    if let Some(root_commit) = &checkout.root_commit {
        let matches: Vec<&ConnectedRepository> = repos
            .iter()
            .filter(|repo| repo.root_commit.as_deref() == Some(root_commit.as_str()))
            .collect();
        match matches.as_slice() {
            [] => {}
            [one] => return Ok((found(one, Via::RootCommit), notes)),
            many => {
                let reason = pick_one("This checkout's first commit matches", many);
                return Ok((Resolution::Ambiguous(reason), notes));
            }
        }
    }
    let reason = match checkout.own_remote() {
        Some(remote) => format!("{} isn't in Actual AI yet", remote.slug()),
        None => "This checkout isn't in Actual AI yet".to_string(),
    };
    Ok((Resolution::NotAdded(reason), notes))
}

/// The repository the first of `remotes` with a match names, or how to pick
/// between several that one remote matches.
fn match_remotes(
    remotes: &[&(String, String)],
    repos: &[ConnectedRepository],
) -> Option<Resolution> {
    for (name, url) in remotes {
        let Some(remote) = Remote::parse(url) else {
            continue;
        };
        let matches: Vec<&ConnectedRepository> = repos
            .iter()
            .filter(|repo| Remote::of(repo).same(&remote))
            .collect();
        match matches.as_slice() {
            [] => {}
            [one] => {
                return Some(Resolution::Found {
                    repo: (*one).clone(),
                    via: Via::Remote(name.clone()),
                })
            }
            many => {
                return Some(Resolution::Ambiguous(pick_one(
                    &format!("The {name} remote matches"),
                    many,
                )))
            }
        }
    }
    None
}

/// `lead` and the repositories that match, with how to pick one.
fn pick_one(lead: &str, many: &[&ConnectedRepository]) -> String {
    let names: Vec<String> = many.iter().map(|repo| label(repo)).collect();
    format!(
        "{lead} {}. Run `actual repo link <owner/name>` to pick one, or `actual repo add \
         --separate` to give this checkout its own",
        names.join(" and ")
    )
}

/// The line a checkout that uses another repository's decisions prints:
/// one found other than by `--repo` or `origin`, stored with a remote
/// other than the checkout's own `origin`.
pub(crate) fn fork_note(
    repo: &ConnectedRepository,
    via: &Via,
    checkout: &Checkout,
) -> Option<String> {
    if matches!(via, Via::Flag) || matches!(via, Via::Remote(name) if name == "origin") {
        return None;
    }
    let stored = Remote::of(repo);
    let origin = checkout.origin_url().and_then(Remote::parse)?;
    if stored.is_local() || stored.same(&origin) {
        return None;
    }
    let name = label(repo);
    Some(format!(
        "Using {name}'s decisions for this checkout. To give it its own decisions, run `actual \
         repo add --separate`."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(host: &str, owner: &str, name: &str) -> Option<Remote> {
        Some(Remote {
            host: host.to_string(),
            owner: owner.to_string(),
            name: name.to_string(),
        })
    }

    fn repo(
        id: &str,
        url: &str,
        owner: &str,
        name: &str,
        root: Option<&str>,
    ) -> ConnectedRepository {
        ConnectedRepository {
            repo_unique_id: id.to_string(),
            name: name.to_string(),
            external_owner: owner.to_string(),
            url: url.to_string(),
            root_commit: root.map(str::to_string),
        }
    }

    fn checkout(remotes: &[(&str, &str)], root_commit: Option<&str>, pointer: Pointer) -> Checkout {
        Checkout {
            root: PathBuf::from("/work/api"),
            remotes: remotes
                .iter()
                .map(|(n, u)| (n.to_string(), u.to_string()))
                .collect(),
            root_commit: root_commit.map(str::to_string),
            default_branch: Some("main".to_string()),
            pointer,
        }
    }

    const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";

    #[test]
    fn parses_each_remote_form() {
        let gh = remote("github.com", "acme", "api");
        for url in [
            "git@github.com:acme/api.git",
            "git@github.com:acme/api",
            "https://github.com/acme/api.git",
            "https://github.com/acme/api/",
            "https://user:token@github.com/acme/api",
            "https://www.GitHub.com/acme/api",
            "ssh://git@github.com/acme/api.git",
            "ssh://git@ssh.github.com:443/acme/api.git",
            "git://github.com/acme/api",
            "  git@github.com:acme/api.git\n",
        ] {
            assert_eq!(Remote::parse(url), gh, "{url}");
        }
        assert_eq!(
            Remote::parse("git@gitlab.com:acme/platform/api.git"),
            remote("gitlab.com", "acme/platform", "api")
        );
        assert_eq!(
            Remote::parse("https://gitlab.example.com:8443/group/sub/deeper/svc.git"),
            remote("gitlab.example.com", "group/sub/deeper", "svc")
        );
        assert_eq!(
            Remote::parse("git@bitbucket.org:team/tool.git"),
            remote("bitbucket.org", "team", "tool")
        );
        assert_eq!(
            Remote::parse("https://alice@bitbucket.org/team/tool.git"),
            remote("bitbucket.org", "team", "tool")
        );
    }

    #[test]
    fn a_path_or_a_bare_host_names_no_repository() {
        for url in [
            "",
            "/srv/git/api.git",
            "../api",
            "file:///srv/git/acme/api.git",
            "git@github.com:api.git",
            "https://github.com/api",
        ] {
            assert_eq!(Remote::parse(url), None, "{url}");
        }
    }

    fn res(co: &Checkout, repos: &[ConnectedRepository]) -> Resolution {
        resolve(None, co, repos).unwrap().0
    }

    #[test]
    fn a_remote_matches_only_on_the_same_host_owner_and_name() {
        let repos = [
            repo(A, "https://github.com/acme/api", "acme", "api", None),
            repo(B, "https://gitlab.com/other/api", "other", "api", None),
        ];
        // Same owner and name on another host: no match, where the old
        // lookup fell back to the name alone.
        let co = checkout(
            &[("origin", "git@bitbucket.org:acme/api.git")],
            None,
            Pointer::Missing,
        );
        assert_eq!(
            res(&co, &repos),
            Resolution::NotAdded("acme/api isn't in Actual AI yet".to_string())
        );
        // A fork whose owner differs no longer takes the upstream's row by name.
        let co = checkout(
            &[("origin", "git@github.com:my-fork/api.git")],
            None,
            Pointer::Missing,
        );
        assert!(matches!(res(&co, &repos), Resolution::NotAdded(_)));
        let co = checkout(
            &[("origin", "git@github.com:ACME/Api.git")],
            None,
            Pointer::Missing,
        );
        assert!(matches!(
            res(&co, &repos),
            Resolution::Found { repo, via: Via::Remote(r) } if repo.repo_unique_id == A && r == "origin"
        ));
    }

    #[test]
    fn origin_comes_before_the_pointer_which_comes_before_upstream() {
        let repos = [
            repo(A, "https://github.com/acme/api", "acme", "api", None),
            repo(B, "https://github.com/alice/api", "alice", "api", None),
        ];
        // The original's checkout keeps its own row even when a fork's
        // pointer was merged into it.
        let co = checkout(
            &[("origin", "git@github.com:alice/api.git")],
            None,
            Pointer::Repo(A.to_string()),
        );
        assert!(
            matches!(res(&co, &repos), Resolution::Found { repo, via: Via::Remote(_) } if repo.repo_unique_id == B)
        );
        // With no origin match, the pointer wins over upstream.
        let co = checkout(
            &[
                ("origin", "git@github.com:carol/api.git"),
                ("upstream", "git@github.com:alice/api.git"),
            ],
            None,
            Pointer::Repo(A.to_string()),
        );
        assert!(
            matches!(res(&co, &repos), Resolution::Found { repo, via: Via::Pointer } if repo.repo_unique_id == A)
        );
        let co = checkout(
            &[
                ("origin", "git@github.com:carol/api.git"),
                ("upstream", "git@github.com:alice/api.git"),
            ],
            None,
            Pointer::Missing,
        );
        assert!(
            matches!(res(&co, &repos), Resolution::Found { repo, via: Via::Remote(r) } if repo.repo_unique_id == B && r == "upstream")
        );
    }

    #[test]
    fn a_pointer_that_cant_be_used_is_ignored_with_a_notice() {
        let repos = [repo(A, "local:api", "local", "api", Some("r00t"))];
        let bare = |pointer| checkout(&[], Some("r00t"), pointer);
        // Another org's id, then a non-UUID: the root commit still finds A.
        for pointer in [
            Pointer::Repo("cccccccc-0000-4000-8000-000000000003".to_string()),
            Pointer::Unreadable("not a uuid".to_string()),
        ] {
            let (resolution, notes) = resolve(None, &bare(pointer), &repos).unwrap();
            assert!(matches!(
                resolution,
                Resolution::Found {
                    via: Via::RootCommit,
                    ..
                }
            ));
            assert_eq!(notes.len(), 1, "{notes:?}");
            assert!(notes[0].contains("so it was ignored"), "{notes:?}");
        }
        // A pointer at a row whose first commit isn't the checkout's.
        let other = checkout(&[], Some("0ther"), Pointer::Repo(A.to_string()));
        let (resolution, notes) = resolve(None, &other, &repos).unwrap();
        assert!(matches!(resolution, Resolution::NotAdded(_)));
        assert_eq!(
            notes,
            [
                ".actual/repo.json names api, whose first commit isn't this checkout's, so it was \
              ignored. Run `actual repo link <owner/name>` to name the right one."
            ]
        );
        let ok = checkout(&[], Some("r00t"), Pointer::Repo(A.to_string()));
        assert_eq!(
            resolve(None, &ok, &repos).unwrap(),
            (
                Resolution::Found {
                    repo: repos[0].clone(),
                    via: Via::Pointer
                },
                Vec::new()
            )
        );
    }

    #[test]
    fn the_root_commit_matches_one_repository_and_never_two() {
        let one = [repo(
            A,
            "https://gitlab.com/acme/platform/api",
            "acme/platform",
            "api",
            Some("r00t"),
        )];
        let co = checkout(
            &[("origin", "git@github.com:someone/api-fork.git")],
            Some("r00t"),
            Pointer::Missing,
        );
        assert!(matches!(
            res(&co, &one),
            Resolution::Found {
                via: Via::RootCommit,
                ..
            }
        ));
        let two = [
            one[0].clone(),
            repo(
                B,
                "https://github.com/someone/api-fork",
                "someone",
                "api-fork",
                Some("r00t"),
            ),
        ];
        let co = checkout(
            &[("origin", "git@github.com:third/elsewhere.git")],
            Some("r00t"),
            Pointer::Missing,
        );
        assert_eq!(
            res(&co, &two),
            Resolution::Ambiguous(
                "This checkout's first commit matches acme/platform/api and someone/api-fork. Run \
                 `actual repo link <owner/name>` to pick one, or `actual repo add --separate` to \
                 give this checkout its own"
                    .to_string()
            )
        );
        // A shallow clone reads no root commit, so it matches neither.
        let shallow = checkout(
            &[("origin", "git@github.com:third/elsewhere.git")],
            None,
            Pointer::Missing,
        );
        assert!(matches!(res(&shallow, &two), Resolution::NotAdded(_)));
    }

    #[test]
    fn a_fork_says_whose_decisions_it_uses() {
        let original = repo(
            A,
            "https://github.com/acme/api",
            "acme",
            "api",
            Some("r00t"),
        );
        // Contribution fork: through upstream, the pointer or the root commit.
        let fork = checkout(
            &[
                ("origin", "git@github.com:alice/api.git"),
                ("upstream", "git@github.com:acme/api.git"),
            ],
            Some("r00t"),
            Pointer::Missing,
        );
        for via in [
            Via::Remote("upstream".to_string()),
            Via::Pointer,
            Via::RootCommit,
        ] {
            assert_eq!(
                fork_note(&original, &via, &fork).as_deref(),
                Some(
                    "Using acme/api's decisions for this checkout. To give it its own decisions, \
                     run `actual repo add --separate`."
                ),
                "{via:?}"
            );
        }
        // The original's own checkout, a --repo pick, and a checkout without
        // a remote are no forks.
        let own = checkout(
            &[("origin", "https://github.com/acme/api.git")],
            Some("r00t"),
            Pointer::Missing,
        );
        assert_eq!(fork_note(&original, &Via::Pointer, &own), None);
        assert_eq!(fork_note(&original, &Via::Flag, &fork), None);
        let bare = checkout(&[], Some("r00t"), Pointer::Missing);
        assert_eq!(fork_note(&original, &Via::RootCommit, &bare), None);
        // A repository stored without a remote takes the checkout's instead.
        let local = repo(A, "local:api", "local", "api", Some("r00t"));
        assert_eq!(fork_note(&local, &Via::RootCommit, &fork), None);
    }

    #[test]
    fn the_pointer_file_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_pointer(tmp.path()), Pointer::Missing);
        write_pointer(tmp.path(), A).unwrap();
        assert_eq!(read_pointer(tmp.path()), Pointer::Repo(A.to_string()));
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(POINTER_FILE)).unwrap(),
            format!("{{\n  \"repo\": \"{A}\"\n}}\n")
        );
        std::fs::write(tmp.path().join(POINTER_FILE), "{\"repo\": \"acme/api\"}").unwrap();
        assert!(matches!(read_pointer(tmp.path()), Pointer::Unreadable(_)));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_pointer_is_never_read_through_or_written_through() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, "keep").unwrap();
        let root = tmp.path().join("checkout");
        std::fs::create_dir_all(root.join(".actual")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(POINTER_FILE)).unwrap();
        assert!(matches!(read_pointer(&root), Pointer::Unreadable(_)));
        write_pointer(&root, "11111111-1111-4111-8111-111111111111").unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        let meta = std::fs::symlink_metadata(root.join(POINTER_FILE)).unwrap();
        assert!(meta.is_file());
        assert!(matches!(read_pointer(&root), Pointer::Repo(_)));

        // A `.actual` that is itself a symlink is refused.
        let linked = tmp.path().join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(tmp.path(), linked.join(".actual")).unwrap();
        assert!(write_pointer(&linked, "11111111-1111-4111-8111-111111111111").is_err());
        assert!(!tmp.path().join("repo.json").exists());
    }

    #[test]
    fn a_directory_name_becomes_a_name_the_server_takes() {
        let named = |dir: &str| {
            Checkout {
                root: PathBuf::from(dir),
                ..checkout(&[], None, Pointer::Missing)
            }
            .dir_name()
        };
        assert_eq!(named("/x/My Project"), "my-project");
        assert_eq!(named("/x/svc"), "svc");
        assert_eq!(named("/x/a+b  c"), "a-b-c");
        assert_eq!(named("/x/día"), "d-a");
        assert_eq!(named("/x/@@@"), "repository");
    }

    #[test]
    fn finds_the_host_of_ssh_remotes_only() {
        let host = |url: &str| ssh_host_span(url).map(|span| url[span].to_string());
        assert_eq!(
            host("git@github-work:acme/api.git").as_deref(),
            Some("github-work")
        );
        assert_eq!(host("work:acme/api").as_deref(), Some("work"));
        assert_eq!(
            host("ssh://git@gh.work:2222/acme/api.git").as_deref(),
            Some("gh.work")
        );
        assert_eq!(host("git+ssh://gh/acme/api").as_deref(), Some("gh"));
        for url in [
            "https://github.com/acme/api.git",
            "git://example.com/acme/api",
            "/srv/git/api.git",
            "./api",
            "git@-oProxyCommand=x:acme/api",
            "git@a;b:acme/api",
        ] {
            assert_eq!(host(url), None, "{url}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_ssh_host_alias_counts_as_the_host_it_names() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use std::os::unix::fs::PermissionsExt;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        // An ssh whose config sends `github-work` to github.com, and every
        // other name to itself, as `ssh -G` does with no entry.
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ssh = bin.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\n[ \"$1 $2\" = \"-G --\" ] || exit 9\n\
             case \"$3\" in github-work) echo 'hostname github.com' ;; \
             *) echo \"hostname $3\" ;; esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let _path = EnvGuard::set("PATH", &path);
        let root = tmp.path().join("api");
        std::fs::create_dir_all(&root).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["remote", "add", "origin", "git@github-work:acme/api.git"],
            vec![
                "remote",
                "add",
                "upstream",
                "ssh://git@github-work:22/acme/core",
            ],
            vec!["remote", "add", "gl", "git@gitlab.com:acme/api.git"],
            vec!["remote", "add", "web", "https://github-work/acme/web"],
        ] {
            let status = std::process::Command::new("git")
                .args(&args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let checkout = rt.block_on(Checkout::read(&root));
        let urls: Vec<&str> = checkout
            .remotes
            .iter()
            .map(|(_, url)| url.as_str())
            .collect();
        assert_eq!(
            urls,
            [
                "git@github.com:acme/api.git",
                "ssh://git@github.com:22/acme/core",
                "git@gitlab.com:acme/api.git",
                "https://github-work/acme/web",
            ]
        );
        assert_eq!(
            rt.block_on(Checkout::read_key(&root)).remotes,
            checkout.remotes
        );
        let stored = repo(A, "https://github.com/acme/api", "acme", "api", None);
        assert!(matches!(
            match_remotes(&checkout.remotes.iter().collect::<Vec<_>>(), &[stored]),
            Some(Resolution::Found { .. })
        ));
    }

    #[test]
    fn remotes_follow_insteadof_rewrites_as_git_does() {
        let config = "url.git@github.com:.insteadof gh:\n\
                      url.https://gitlab.com/acme/.insteadof gl:acme/\n\
                      url.https://gitlab.com/.insteadof gl:\n\
                      remote.origin.url gh:acme/api\n\
                      remote.upstream.url gl:acme/platform/api.git\n\
                      remote.other.url git@bitbucket.org:x/y.git";
        assert_eq!(
            remotes_from_config(config),
            [
                ("origin".to_string(), "git@github.com:acme/api".to_string()),
                (
                    "upstream".to_string(),
                    "https://gitlab.com/acme/platform/api.git".to_string()
                ),
                ("other".to_string(), "git@bitbucket.org:x/y.git".to_string()),
            ]
        );
    }
}
