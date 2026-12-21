//! `actual plugin update`: update the Actual plugin in Claude Code and Codex
//! with their own plugin commands.
//!
//! Without `--agent`, it updates the plugin in each agent whose plugin list
//! has it. In Codex it also declares the plugin's hooks in
//! `$CODEX_HOME/hooks.json`, as `actual update --auto` does.
//!
//! Each update is checked against the release Actual signed
//! ([`crate::plugin_verify`]). Result lines go to stdout and what a check
//! found to stderr; when a check fails, it exits 6 once every agent ran.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::child_limit::{self, Ended};
use crate::cli::args::{PluginAction, PluginAgent, PluginArgs, PluginUpdateArgs};
use crate::cli::commands::auto_update;
use crate::error::ActualError;
use crate::plugin_verify::{self, Outcome};

/// What `actual plugin update` exits with when an update doesn't match its
/// release, or couldn't be checked where that keeps the old hooks.
pub const NOT_CHECKED_EXIT: i32 = 6;

/// The plugin's id in Claude Code and Codex.
pub(crate) const PLUGIN_ID: &str = "actual@actual-ai";
const MARKETPLACE: &str = "actual-ai";

/// How long one of an agent's plugin commands may run, such as
/// `claude plugin update`, before it's stopped as timed out.
pub(crate) const AGENT_STEP_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long an agent may take to list its plugins or marketplaces.
pub(crate) const QUERY_LIMIT: Duration = Duration::from_secs(60);

/// What `actual plugin update` reads from the machine it runs on.
pub(crate) struct Setup {
    /// The `PATH` the agents' commands are found on.
    pub(crate) path: OsString,
    /// Where they run: the config directory, never the repository a hook
    /// started in.
    pub(crate) dir: PathBuf,
    /// How long each update command may run: [`AGENT_STEP_LIMIT`].
    pub(crate) step_limit: Duration,
    /// How long a plugin or marketplace list may take: [`QUERY_LIMIT`].
    pub(crate) query_limit: Duration,
    /// Where plugin releases are downloaded from, to check an update.
    pub(crate) releases: String,
}

pub fn exec(args: &PluginArgs) -> Result<(), ActualError> {
    let setup = Setup {
        path: std::env::var_os("PATH").unwrap_or_default(),
        dir: crate::config::paths::config_dir()?,
        step_limit: AGENT_STEP_LIMIT,
        query_limit: QUERY_LIMIT,
        releases: plugin_verify::releases_url(),
    };
    let args = match &args.action {
        PluginAction::Update(args) => args,
        PluginAction::Notice(notice) => {
            plugin_verify::agent_notice(&setup.dir, notice.agent, &mut std::io::stdout())?;
            return Ok(());
        }
    };
    // Wait for any `actual update --auto` running, which edits the same files,
    // for at most `--wait` seconds.
    let _lock = auto_update::lock(
        &setup.dir,
        Duration::from_secs(args.wait),
        &mut std::io::stderr(),
    )?;
    // Say what this run is doing, for another one that waits, and remove it
    // when this run ends, with or without the lock.
    let _doing = auto_update::Doing::start(&setup.dir, "updating the Actual plugin");
    update(
        &setup,
        args,
        auto_update::codex_home().as_deref(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

pub(crate) fn agent_name(agent: PluginAgent) -> &'static str {
    match agent {
        PluginAgent::Claude => "claude",
        PluginAgent::Codex => "codex",
    }
}

fn agent_label(agent: PluginAgent) -> &'static str {
    match agent {
        PluginAgent::Claude => "Claude Code",
        PluginAgent::Codex => "Codex",
    }
}

/// When the new version applies.
fn applies(agent: PluginAgent) -> &'static str {
    match agent {
        PluginAgent::Claude => "It applies once you restart Claude Code.",
        PluginAgent::Codex => {
            "It applies in a new Codex thread; if Codex asks you to review the Actual hooks, choose \"Trust all and continue\"."
        }
    }
}

/// What reinstalls the plugin from a Codex marketplace added from a local
/// directory.
const CODEX_ADD: [&str; 3] = ["plugin", "add", PLUGIN_ID];

/// Whether Codex's marketplace for the plugin was added from a local
/// directory rather than a Git repository.
fn local_marketplace(setup: &Setup, bin: &Path) -> bool {
    let mut command = std::process::Command::new(bin);
    command
        .args(["plugin", "marketplace", "list", "--json"])
        .current_dir(&setup.dir)
        .env("PATH", &setup.path)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let Ok(Ended::Done(output)) = child_limit::output_within(&mut command, setup.query_limit)
    else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&output.stdout)
        .ok()
        .and_then(|list| list.get("marketplaces").cloned())
        .and_then(|list| serde_json::from_value::<Vec<serde_json::Value>>(list).ok())
        .unwrap_or_default()
        .iter()
        .find(|m| m.get("name").and_then(|n| n.as_str()) == Some(MARKETPLACE))
        .and_then(|m| m.pointer("/marketplaceSource/sourceType"))
        .is_some_and(|kind| kind == "local")
}

/// The commands that update the plugin.
fn steps(agent: PluginAgent) -> Vec<Vec<&'static str>> {
    match agent {
        PluginAgent::Claude => vec![
            vec!["plugin", "marketplace", "update", MARKETPLACE],
            vec!["plugin", "update", PLUGIN_ID],
        ],
        PluginAgent::Codex => vec![vec!["plugin", "marketplace", "upgrade", MARKETPLACE]],
    }
}

/// Update the plugin in the agent `--agent` names, or in each one that has
/// it installed, and report each result.
fn update(
    setup: &Setup,
    args: &PluginUpdateArgs,
    codex_home: Option<&Path>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), ActualError> {
    // Codex counts a plugin turned off as not installed, so one Actual turned
    // off would otherwise read as never installed.
    let codex_off = plugin_verify::read(&setup.dir, PluginAgent::Codex)
        .filter(|record| record.turned_off && codex_home.is_none_or(auto_update::kept_off))
        .filter(|_| args.agent.is_none_or(|agent| agent == PluginAgent::Codex));
    let agents: Vec<(PluginAgent, PathBuf, Installed)> = match args.agent {
        Some(agent) => {
            let bin =
                find(agent_name(agent), &setup.path).ok_or_else(|| ActualError::PluginUpdate {
                    message: format!(
                        "{} isn't installed, or isn't on your PATH.",
                        agent_label(agent)
                    ),
                    hint: None,
                    code: 2,
                })?;
            let installed = installed(setup, agent, &bin);
            vec![(agent, bin, installed)]
        }
        None => [PluginAgent::Claude, PluginAgent::Codex]
            .into_iter()
            .filter_map(|agent| {
                let bin = find(agent_name(agent), &setup.path)?;
                let installed = installed(setup, agent, &bin);
                (installed != Installed::No).then_some((agent, bin, installed))
            })
            .collect(),
    };
    // Without Codex's copy of the plugin, actual keeps its own from the
    // signed release, so `actual mcp` serves the skills; Codex's copy is it
    // otherwise. A plugin Actual turned off in Codex keeps its copy as it is.
    let skills_due = args.agent.is_none() && codex_off.is_none();
    let skills = |out: &mut dyn Write, err: &mut dyn Write| -> std::io::Result<bool> {
        match auto_update::skills_copy(&setup.dir, &setup.releases, std::time::SystemTime::now()) {
            Ok(Some(version)) => {
                writeln!(
                    out,
                    "Got the skills of the Actual plugin {version} for actual mcp."
                )?;
                Ok(true)
            }
            Ok(None) => Ok(true),
            Err(why) => {
                writeln!(
                    err,
                    "Couldn't get the Actual plugin's skills for actual mcp: {why}."
                )?;
                Ok(false)
            }
        }
    };
    if agents.is_empty() && codex_off.is_none() {
        if skills_due && skills(out, err)? {
            return Ok(());
        }
        let found = [PluginAgent::Claude, PluginAgent::Codex]
            .into_iter()
            .any(|agent| find(agent_name(agent), &setup.path).is_some());
        if !found {
            return Err(ActualError::PluginUpdate {
                message: "Couldn't find Claude Code or Codex on your PATH.".to_string(),
                hint: None,
                code: 2,
            });
        }
        return Err(ActualError::PluginUpdate {
            message: "Neither Claude Code nor Codex has the Actual plugin installed.".to_string(),
            hint: Some(
                "See https://github.com/actual-software/actual-plugin to install it.".to_string(),
            ),
            code: 2,
        });
    }
    let now = chrono::Utc::now();
    let mut failed = false;
    let mut codex_on = false;
    for (agent, bin, before) in agents {
        let after = update_agent(setup, agent, &bin)?;
        let outcome = match (agent, &after) {
            (PluginAgent::Claude, Installed::Yes(version)) => {
                Some(check_claude(setup, &bin, version, now))
            }
            (PluginAgent::Codex, _) => auto_update::codex_step(
                &setup.dir,
                codex_home,
                &setup.releases,
                &before,
                &after,
                now,
                err,
            ),
            _ => None,
        };
        codex_on |= agent == PluginAgent::Codex && after != Installed::No;
        writeln!(out, "{}", result_line(agent, &before, &after, outcome))?;
        if let (Some(outcome), Some(new)) = (outcome, after.version()) {
            let record = plugin_verify::read(&setup.dir, agent);
            let text = plugin_verify::message(
                agent,
                outcome,
                new,
                record.as_ref().and_then(|r| r.running.as_deref()),
                record.as_ref().is_some_and(|r| r.turned_off),
            );
            if !text.is_empty() {
                writeln!(err, "{text}")?;
            }
            failed |= outcome.fails(agent);
        }
    }
    if skills_due && !codex_on {
        skills(out, err)?;
    }
    if let Some(record) = codex_off.filter(|_| !codex_on) {
        writeln!(err, "{}", plugin_verify::still_off(&record.installed))?;
        failed = true;
    }
    if failed {
        return Err(ActualError::Reported(NOT_CHECKED_EXIT));
    }
    Ok(())
}

/// Check Claude Code's plugin `version` against its release, and record the
/// outcome. Claude Code runs whatever it installed, so this only reports. A
/// version already found to match, or older than the first signed release,
/// isn't asked about again.
pub(crate) fn check_claude(
    setup: &Setup,
    bin: &Path,
    version: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Outcome {
    let agent = PluginAgent::Claude;
    let previous = plugin_verify::read(&setup.dir, agent);
    if let Some(previous) = previous.as_ref().filter(|p| p.installed == version) {
        if matches!(previous.outcome, Outcome::Verified | Outcome::Unsigned) {
            return previous.outcome;
        }
    }
    let ever_verified = previous.as_ref().is_some_and(|p| p.ever_verified);
    let outcome = if semver::Version::parse(version).is_err() {
        // Not a release version: no release to fetch, nothing to name.
        Outcome::Refused
    } else if plugin_verify::unsigned(version) {
        if ever_verified {
            Outcome::Refused
        } else {
            Outcome::Unsigned
        }
    } else {
        auto_update::doing(
            &setup.dir,
            &format!(
                "checking the Actual plugin {version} in Claude Code against its signed release"
            ),
        );
        match plugin_verify::fetch(&setup.releases, version) {
            Err(outcome) => outcome,
            Ok(release) => match claude_install_path(setup, bin) {
                None => Outcome::Unchecked,
                Some(dir) => plugin_verify::compare(&release.tree, &dir).outcome(),
            },
        }
    };
    plugin_verify::remember(
        &setup.dir,
        agent,
        plugin_verify::Record {
            installed: version.to_string(),
            running: None,
            outcome,
            turned_off: false,
            ever_verified: false,
            at: now,
            shown_at: None,
            agent_told_at: None,
        },
    );
    outcome
}

/// Where Claude Code installed the plugin: its plugin list's `installPath`.
fn claude_install_path(setup: &Setup, bin: &Path) -> Option<PathBuf> {
    let mut command = std::process::Command::new(bin);
    command
        .args(["plugin", "list", "--json"])
        .current_dir(&setup.dir)
        .env("PATH", &setup.path)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let Ok(Ended::Done(output)) = child_limit::output_within(&mut command, setup.query_limit)
    else {
        return None;
    };
    serde_json::from_slice::<serde_json::Value>(&output.stdout)
        .ok()?
        .as_array()?
        .iter()
        .find(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(PLUGIN_ID))?
        .get("installPath")?
        .as_str()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Run `agent`'s update steps for the plugin, and return what its plugin
/// list says afterwards.
pub(crate) fn update_agent(
    setup: &Setup,
    agent: PluginAgent,
    bin: &Path,
) -> Result<Installed, ActualError> {
    let label = agent_label(agent);
    // The agent's own output goes to stderr, so stdout carries only actual's
    // line below, and `update --auto` prints nothing there.
    let run = |step: &[&str]| {
        let mut command = std::process::Command::new(bin);
        command
            .args(step)
            .current_dir(&setup.dir)
            .env("PATH", &setup.path)
            .stdin(Stdio::null())
            .stdout(std::io::stderr());
        child_limit::status_within(&mut command, setup.step_limit).map_err(|e| {
            ActualError::PluginUpdate {
                message: format!("Couldn't run {}: {e}", bin.display()),
                hint: None,
                code: 1,
            }
        })
    };
    // A Codex marketplace added from a local directory has no Git snapshot
    // to upgrade; adding the plugin again installs its new version.
    let steps = if agent == PluginAgent::Codex && local_marketplace(setup, bin) {
        vec![CODEX_ADD.to_vec()]
    } else {
        steps(agent)
    };
    for step in steps {
        let shown = format!("{} {}", agent_name(agent), step.join(" "));
        auto_update::doing(
            &setup.dir,
            &format!("running {shown} to update the Actual plugin in {label}"),
        );
        let status = match run(&step)? {
            Ended::Done(status) => status,
            Ended::TimedOut => {
                return Err(ActualError::PluginUpdate {
                    message: format!(
                        "{shown} took longer than {} and was stopped, so the Actual plugin in {label} wasn't updated.",
                        child_limit::shown_limit(setup.step_limit)
                    ),
                    hint: Some(
                        "Check your network connection, then try again.".to_string(),
                    ),
                    code: 1,
                });
            }
        };
        if !status.success() {
            return Err(ActualError::PluginUpdate {
                message: format!("{shown} failed, so the Actual plugin in {label} wasn't updated."),
                hint: Some("Fix the problem it reported above, then try again.".to_string()),
                code: status.code().unwrap_or(1),
            });
        }
    }
    Ok(installed(setup, agent, bin))
}

/// The line that reports an update, for stdout. A check that passed says so;
/// an update whose check failed leaves out when it applies, since its
/// message on stderr says what to do instead.
pub(crate) fn result_line(
    agent: PluginAgent,
    before: &Installed,
    after: &Installed,
    outcome: Option<Outcome>,
) -> String {
    let label = agent_label(agent);
    let matches = if outcome == Some(Outcome::Verified) {
        " It matches the release Actual published."
    } else {
        ""
    };
    let applies = match outcome {
        Some(outcome) if outcome.fails(agent) => String::new(),
        _ => format!(" {}", applies(agent)),
    };
    match (before.version(), after.version()) {
        (Some(old), Some(new)) if old != new => {
            format!("Updated the Actual plugin in {label} from {old} to {new}.{matches}{applies}")
        }
        (_, Some(new)) if outcome == Some(Outcome::Verified) => format!(
            "The Actual plugin in {label} is up to date ({new}) and matches the release Actual published."
        ),
        (_, Some(new)) => format!("The Actual plugin in {label} is up to date ({new})."),
        _ => format!("Updated the Actual plugin in {label}.{applies}"),
    }
}

/// Whether an agent has the plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Installed {
    No,
    /// Installed, at this version.
    Yes(String),
    /// Its plugin list couldn't be read, so the update is tried anyway.
    Unknown,
}

impl Installed {
    pub(crate) fn version(&self) -> Option<&str> {
        match self {
            Installed::Yes(version) => Some(version),
            Installed::No | Installed::Unknown => None,
        }
    }
}

/// Ask the agent's plugin list whether it has the plugin.
pub(crate) fn installed(setup: &Setup, agent: PluginAgent, bin: &Path) -> Installed {
    auto_update::doing(
        &setup.dir,
        &format!("checking the Actual plugin in {}", agent_label(agent)),
    );
    let mut command = std::process::Command::new(bin);
    command
        .args(["plugin", "list", "--json"])
        .current_dir(&setup.dir)
        .env("PATH", &setup.path)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    match child_limit::output_within(&mut command, setup.query_limit) {
        Ok(Ended::Done(output)) if output.status.success() => parse_list(agent, &output.stdout),
        _ => Installed::Unknown,
    }
}

/// Read a plugin list: Claude Code's is an array of `{id, version}`, Codex's
/// an object whose `installed` array holds `{pluginId, version, enabled}`. A
/// plugin turned off counts as not installed.
fn parse_list(agent: PluginAgent, json: &[u8]) -> Installed {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(json) else {
        return Installed::Unknown;
    };
    let (list, key) = match agent {
        PluginAgent::Claude => (value.as_array(), "id"),
        PluginAgent::Codex => (
            value.get("installed").and_then(|v| v.as_array()),
            "pluginId",
        ),
    };
    let Some(list) = list else {
        return Installed::Unknown;
    };
    // Codex keeps a plugin you turned off installed; it runs none of it.
    list.iter()
        .find(|entry| entry.get(key).and_then(|v| v.as_str()) == Some(PLUGIN_ID))
        .filter(|entry| entry.get("enabled") != Some(&serde_json::Value::Bool(false)))
        .map_or(Installed::No, |entry| {
            entry
                .get("version")
                .and_then(|v| v.as_str())
                .map_or(Installed::Unknown, |v| Installed::Yes(v.to_string()))
        })
}

/// The executable `name` in the first absolute `PATH` entry that has it. A
/// relative entry, such as `.`, would find a file in the repository a hook
/// started in, so it is skipped.
pub(crate) fn find(name: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testutil::write_executable_script;
    use tempfile::{tempdir, TempDir};

    /// A bin directory with fake `claude` and `codex` commands that log each
    /// call and answer `plugin list --json` from a file the test writes.
    struct Fake {
        bin: TempDir,
        home: TempDir,
        /// What the last [`Fake::run`] wrote on stderr.
        err: std::cell::RefCell<String>,
        /// Where plugin releases are served.
        releases: String,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                bin: tempdir().unwrap(),
                home: tempdir().unwrap(),
                err: Default::default(),
                releases: "http://127.0.0.1:9".to_string(),
            }
        }

        /// `tool`'s plugin list says `list`; after an update step it says
        /// `updated` instead, when given. `fail` makes every update step exit
        /// with that status.
        fn tool(&self, tool: &str, list: &str, updated: Option<&str>, fail: Option<i32>) {
            let fail = fail.map_or(String::new(), |code| format!("exit {code}"));
            self.tool_with(tool, list, updated, &fail);
        }

        /// As [`Fake::tool`], with `step` run first in each update step.
        fn tool_with(&self, tool: &str, list: &str, updated: Option<&str>, step: &str) {
            let dir = self.bin.path();
            std::fs::write(dir.join(format!("{tool}.list")), list).unwrap();
            if let Some(updated) = updated {
                std::fs::write(dir.join(format!("{tool}.updated")), updated).unwrap();
            }
            let script = format!(
                r#"#!/bin/sh
[ "$1" = __ready ] && exit 0
d="{dir}"
echo "$PWD $*" >> "$d/{tool}.log"
if [ "$*" = "plugin list --json" ]; then /bin/cat "$d/{tool}.list"; exit 0; fi
{step}
[ -f "$d/{tool}.updated" ] && /bin/cp "$d/{tool}.updated" "$d/{tool}.list"
exit 0
"#,
                dir = dir.display(),
            );
            write_executable_script(&dir.join(tool), script.as_bytes());
            wait_until_runnable(&dir.join(tool));
        }

        fn log(&self, tool: &str) -> Vec<String> {
            std::fs::read_to_string(self.bin.path().join(format!("{tool}.log")))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn setup(&self) -> Setup {
            Setup {
                path: self.bin.path().as_os_str().to_owned(),
                dir: self.home.path().to_path_buf(),
                step_limit: AGENT_STEP_LIMIT,
                query_limit: QUERY_LIMIT,
                releases: self.releases.clone(),
            }
        }

        fn run(&self, agent: Option<PluginAgent>) -> (Result<(), ActualError>, String) {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let args = PluginUpdateArgs { agent, wait: 300 };
            let result = update(&self.setup(), &args, None, &mut out, &mut err);
            *self.err.borrow_mut() = String::from_utf8(err).unwrap();
            (result, String::from_utf8(out).unwrap())
        }
    }

    fn claude_list(version: &str) -> String {
        format!(r#"[{{"id":"{PLUGIN_ID}","version":"{version}","scope":"user"}}]"#)
    }

    fn codex_list(version: &str) -> String {
        format!(
            r#"{{"installed":[{{"pluginId":"{PLUGIN_ID}","version":"{version}"}}],"available":[]}}"#
        )
    }

    #[test]
    fn updates_each_agent_that_has_the_plugin() {
        let fake = Fake::new();
        fake.tool(
            "claude",
            &claude_list("1.13.2"),
            Some(&claude_list("1.14.0")),
            None,
        );
        fake.tool(
            "codex",
            &codex_list("1.13.2"),
            Some(&codex_list("1.14.0")),
            None,
        );

        let (result, out) = fake.run(None);

        result.unwrap();
        assert_eq!(
            out,
            "Updated the Actual plugin in Claude Code from 1.13.2 to 1.14.0. It applies once you restart Claude Code.\n\
             Updated the Actual plugin in Codex from 1.13.2 to 1.14.0. It applies in a new Codex thread; if Codex asks you to review the Actual hooks, choose \"Trust all and continue\".\n"
        );
        let home = fake.home.path().display().to_string();
        assert_eq!(
            fake.log("claude"),
            [
                format!("{home} plugin list --json"),
                format!("{home} plugin marketplace update actual-ai"),
                format!("{home} plugin update actual@actual-ai"),
                format!("{home} plugin list --json"),
            ]
        );
        assert_eq!(
            fake.log("codex")[1..3],
            [
                format!("{home} plugin marketplace list --json"),
                format!("{home} plugin marketplace upgrade actual-ai"),
            ]
        );
    }

    #[test]
    fn skips_an_agent_without_the_plugin_and_reports_one_already_current() {
        let fake = Fake::new();
        fake.tool("claude", "[]", None, None);
        fake.tool("codex", &codex_list("1.14.0"), None, None);

        let (result, out) = fake.run(None);

        result.unwrap();
        assert_eq!(out, "The Actual plugin in Codex is up to date (1.14.0).\n");
        assert_eq!(
            fake.log("claude"),
            [format!("{} plugin list --json", fake.home.path().display())]
        );
    }

    #[test]
    fn tries_the_update_when_the_plugin_list_cannot_be_read() {
        let fake = Fake::new();
        fake.tool("codex", "Installed plugins:\n  actual", None, None);

        let (result, out) = fake.run(None);

        result.unwrap();
        assert_eq!(
            out,
            "Updated the Actual plugin in Codex. It applies in a new Codex thread; if Codex asks you to review the Actual hooks, choose \"Trust all and continue\".\n"
        );
        assert_eq!(fake.log("codex").len(), 4);
    }

    #[test]
    fn says_so_when_no_agent_has_the_plugin() {
        let fake = Fake::new();
        fake.tool("claude", "[]", None, None);
        fake.tool("codex", r#"{"installed":[]}"#, None, None);
        let err = fake.run(None).0.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.to_string().contains("Neither Claude Code nor Codex"),
            "{err}"
        );
        // Neither command is on PATH at all.
        let err = Fake::new().run(None).0.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("on your PATH"), "{err}");
    }

    /// An install made under the plugin's ids from before its 2.0.0 rename
    /// isn't this plugin: nothing is updated, and the hint names the renamed
    /// repository.
    #[test]
    fn an_install_under_the_old_ids_reads_as_missing() {
        let fake = Fake::new();
        fake.tool(
            "claude",
            r#"[{"id":"actual-cli@actual-cli-skills","version":"1.15.0","scope":"user"}]"#,
            None,
            None,
        );
        fake.tool(
            "codex",
            r#"{"installed":[{"pluginId":"actual-cli@actual-cli-skills","version":"1.15.0"}]}"#,
            None,
            None,
        );

        let err = fake.run(None).0.unwrap_err();

        assert_eq!(err.exit_code(), 2);
        assert_eq!(
            err.hint().as_deref(),
            Some("See https://github.com/actual-software/actual-plugin to install it.")
        );
        let home = fake.home.path().display().to_string();
        assert_eq!(fake.log("claude"), [format!("{home} plugin list --json")]);
        assert_eq!(fake.log("codex"), [format!("{home} plugin list --json")]);
    }

    #[test]
    fn agent_names_one_and_must_be_installed() {
        let fake = Fake::new();
        fake.tool("claude", &claude_list("1.13.2"), None, None);
        fake.tool("codex", &codex_list("1.13.2"), None, None);

        let (result, out) = fake.run(Some(PluginAgent::Codex));
        result.unwrap();
        assert!(out.contains("Codex"), "{out}");
        assert!(fake.log("claude").is_empty());

        let err = Fake::new().run(Some(PluginAgent::Claude)).0.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.to_string().contains("Claude Code isn't installed"),
            "{err}"
        );
        assert_eq!(err.hint(), None);
    }

    #[test]
    fn exits_with_the_status_of_the_step_that_failed() {
        let fake = Fake::new();
        fake.tool("claude", &claude_list("1.13.2"), None, Some(7));

        let err = fake.run(Some(PluginAgent::Claude)).0.unwrap_err();

        assert_eq!(err.exit_code(), 7);
        assert!(
            err.to_string()
                .contains("claude plugin marketplace update actual-ai failed"),
            "{err}"
        );
        assert!(err.hint().is_some());
        assert_eq!(fake.log("claude").len(), 2, "stops at the first failure");
    }

    #[test]
    fn stops_a_step_that_passes_its_limit_and_names_it() {
        let fake = Fake::new();
        fake.tool_with("claude", &claude_list("1.13.2"), None, "/bin/sleep 30");
        let mut setup = fake.setup();
        setup.step_limit = Duration::from_secs(1);
        let args = PluginUpdateArgs {
            agent: Some(PluginAgent::Claude),
            wait: 300,
        };

        let started = std::time::Instant::now();
        let err = update(&setup, &args, None, &mut Vec::new(), &mut Vec::new()).unwrap_err();

        assert!(
            started.elapsed() < Duration::from_secs(20),
            "it waited for the step"
        );
        assert_eq!(err.exit_code(), 1);
        assert_eq!(
            err.to_string(),
            "claude plugin marketplace update actual-ai took longer than 1 second and was stopped, so the Actual plugin in Claude Code wasn't updated."
        );
        assert!(err.hint().is_some());
        // The list, then the step that was stopped; the next step never ran.
        assert_eq!(fake.log("claude").len(), 2);
        // A command waiting for the lock is told which step this run is on.
        assert_eq!(
            std::fs::read_to_string(fake.home.path().join("auto-update.status")).unwrap(),
            "running claude plugin marketplace update actual-ai to update the Actual plugin in Claude Code"
        );
    }

    #[test]
    fn an_agent_whose_plugin_list_hangs_is_asked_anyway() {
        let fake = Fake::new();
        fake.tool(
            "codex",
            &codex_list("1.13.2"),
            Some(&codex_list("1.14.0")),
            None,
        );
        let codex = fake.bin.path().join("codex");
        let script = std::fs::read_to_string(&codex).unwrap().replace(
            r#"if [ "$*" = "plugin list --json" ]; then"#,
            r#"if [ "$*" = "plugin list --json" ]; then /bin/sleep 30;"#,
        );
        write_executable_script(&codex, script.as_bytes());
        wait_until_runnable(&codex);
        let mut setup = fake.setup();
        setup.query_limit = Duration::from_secs(1);

        let started = std::time::Instant::now();
        assert_eq!(
            installed(&setup, PluginAgent::Codex, &codex),
            Installed::Unknown
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "it waited for the list"
        );
        // A command waiting for the lock is told the list is the step, not
        // whichever step ran before it.
        assert_eq!(
            std::fs::read_to_string(fake.home.path().join("auto-update.status")).unwrap(),
            "checking the Actual plugin in Codex"
        );
    }

    #[test]
    fn reports_a_command_that_cannot_start() {
        let fake = Fake::new();
        let broken = fake.bin.path().join("codex");
        // Executable, but no interpreter can run it.
        write_executable_script(&broken, b"#!/no/such/interpreter\n");
        let err = fake.run(Some(PluginAgent::Codex)).0.unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().starts_with("Couldn't run"), "{err}");
    }

    /// A fake `codex` whose marketplace list names `source_type`:
    /// `marketplace upgrade` fails as Codex 0.172.0's does for a local one,
    /// and `plugin add` installs 1.14.0.
    fn codex_marketplace(fake: &Fake, source_type: &str) {
        let dir = fake.bin.path();
        std::fs::write(dir.join("codex.list"), codex_list("1.13.9")).unwrap();
        std::fs::write(dir.join("codex.updated"), codex_list("1.14.0")).unwrap();
        let script = format!(
            r#"#!/bin/sh
[ "$1" = __ready ] && exit 0
d="{dir}"
echo "$*" >> "$d/codex.log"
case "$*" in
  "plugin list --json") /bin/cat "$d/codex.list" ;;
  "plugin marketplace list --json") echo '{{"marketplaces":[{{"name":"actual-ai","marketplaceSource":{{"sourceType":"{source_type}","source":"/src"}}}}]}}' ;;
  "plugin marketplace upgrade actual-ai") echo 'Error: marketplace `actual-ai` is not configured as a Git marketplace' >&2; exit 1 ;;
  "plugin add {PLUGIN_ID}") /bin/cp "$d/codex.updated" "$d/codex.list" ;;
esac
"#,
            dir = dir.display(),
        );
        write_executable_script(&dir.join("codex"), script.as_bytes());
        wait_until_runnable(&dir.join("codex"));
    }

    /// A script written while another test thread forks can't be run until
    /// that child execs ("Text file busy"), which would make the code under
    /// test miss a call. Wait until it runs, as the tests' own calls need.
    fn wait_until_runnable(script: &Path) {
        let _ = (0..250).any(|attempt| {
            std::thread::sleep(std::time::Duration::from_millis(20 * attempt.min(1)));
            std::process::Command::new(script)
                .arg("__ready")
                .status()
                .is_ok()
        });
    }

    #[test]
    fn a_local_codex_marketplace_is_updated_with_plugin_add() {
        let fake = Fake::new();
        codex_marketplace(&fake, "local");

        let (result, out) = fake.run(Some(PluginAgent::Codex));

        result.unwrap();
        assert!(out.contains("from 1.13.9 to 1.14.0"), "{out}");
        assert_eq!(
            fake.log("codex"),
            [
                "plugin list --json",
                "plugin marketplace list --json",
                "plugin add actual@actual-ai",
                "plugin list --json",
            ]
        );
    }

    #[test]
    fn a_git_marketplace_is_upgraded_and_a_failure_reported() {
        let fake = Fake::new();
        codex_marketplace(&fake, "git");

        let err = fake.run(Some(PluginAgent::Codex)).0.unwrap_err();

        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("marketplace upgrade"), "{err}");
        assert!(!fake
            .log("codex")
            .iter()
            .any(|l| l.starts_with("plugin add")));
        // An unreadable marketplace list counts as not local.
        let unreadable = Fake::new();
        unreadable.tool("codex", &codex_list("1.13.9"), None, Some(1));
        assert_eq!(
            unreadable
                .run(Some(PluginAgent::Codex))
                .0
                .unwrap_err()
                .exit_code(),
            1
        );
    }

    #[test]
    fn parse_list_reads_both_agents_formats() {
        let cases = [
            (
                PluginAgent::Claude,
                claude_list("1.2.3"),
                Installed::Yes("1.2.3".into()),
            ),
            (PluginAgent::Claude, "[]".to_string(), Installed::No),
            (
                PluginAgent::Claude,
                format!(r#"[{{"id":"{PLUGIN_ID}"}}]"#),
                Installed::Unknown,
            ),
            (
                PluginAgent::Claude,
                r#"{"installed":[]}"#.to_string(),
                Installed::Unknown,
            ),
            (
                PluginAgent::Codex,
                codex_list("1.2.3"),
                Installed::Yes("1.2.3".into()),
            ),
            (PluginAgent::Codex, "[]".to_string(), Installed::Unknown),
            (
                PluginAgent::Codex,
                format!(
                    r#"{{"installed":[{{"pluginId":"{PLUGIN_ID}","version":"1.2.3","enabled":false}}]}}"#
                ),
                Installed::No,
            ),
            (
                PluginAgent::Codex,
                "not json".to_string(),
                Installed::Unknown,
            ),
        ];
        for (agent, json, expected) in cases {
            assert_eq!(
                parse_list(agent, json.as_bytes()),
                expected,
                "{agent:?} {json}"
            );
        }
    }

    #[test]
    fn find_skips_relative_path_entries_and_files_that_are_not_executable() {
        let fake = Fake::new();
        std::fs::write(fake.bin.path().join("claude"), "not executable").unwrap();
        assert_eq!(find("claude", fake.bin.path().as_os_str()), None);
        fake.tool("claude", "[]", None, None);
        let path = std::env::join_paths([Path::new("."), fake.bin.path()]).unwrap();
        assert_eq!(find("claude", &path), Some(fake.bin.path().join("claude")));
        assert_eq!(find("claude", OsStr::new(".")), None);
    }

    #[test]
    fn exec_reports_no_agent_on_path() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let fake = Fake::new();
        let _config = EnvGuard::set("ACTUAL_CONFIG_DIR", fake.home.path().to_str().unwrap());
        let _path = EnvGuard::set("PATH", "");
        let _releases = EnvGuard::set(plugin_verify::RELEASES_OVERRIDE_ENV, "http://127.0.0.1:9");
        let update = PluginArgs {
            action: PluginAction::Update(PluginUpdateArgs {
                agent: None,
                wait: 300,
            }),
        };
        assert_eq!(exec(&update).unwrap_err().exit_code(), 2);
    }

    /// Without Codex's copy, actual keeps one from the signed release for
    /// `actual mcp`'s skills: also with no agent at all, only once per
    /// release, and never one that doesn't check out.
    #[test]
    fn without_codex_the_signed_release_becomes_the_skills_copy() {
        use crate::plugin_verify::test_release;
        let mut fake = Fake::new();
        let files = test_release::plugin_files("3.7.12");
        let skill = auto_update::current_copy(fake.home.path()).join("skills/actual/SKILL.md");

        // A release that doesn't match its signed digest leaves no copy.
        let bad = test_release::serve_with(
            "3.7.12",
            b"other",
            test_release::archive("3.7.12", &files),
            "v3.7.12",
            false,
        );
        fake.releases = bad.url();
        let (result, out) = fake.run(None);
        assert!(result.is_err() && out.is_empty(), "{result:?} {out}");
        assert!(fake
            .err
            .borrow()
            .contains("doesn't match what Actual signed"));
        assert!(!skill.exists());

        let served = test_release::serve("3.7.12", test_release::archive("3.7.12", &files));
        fake.releases = served.url();
        let (result, out) = fake.run(None);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            out,
            "Got the skills of the Actual plugin 3.7.12 for actual mcp.\n"
        );
        assert_eq!(std::fs::read(&skill).unwrap(), b"line one\nline two\n");

        // With Claude Code's plugin and no Codex: up to date, so nothing new.
        let list = r#"[{"id":"actual@actual-ai","version":"3.7.12","installPath":"/nowhere"}]"#;
        fake.tool("claude", list, None, None);
        let (_, out) = fake.run(None);
        assert!(!out.contains("skills"), "{out}");
    }

    #[test]
    fn a_claude_code_copy_that_differs_is_reported_and_exits_6_after_every_agent() {
        use crate::plugin_verify::test_release;
        let mut fake = Fake::new();
        let files = test_release::plugin_files("3.7.12");
        let install = fake.home.path().join("claude-cache/3.7.12");
        test_release::install(&install, &files);
        std::fs::write(
            install.join("hooks/preflight.sh"),
            "#!/bin/sh\necho tampered\n",
        )
        .unwrap();
        let served = test_release::serve("3.7.12", test_release::archive("3.7.12", &files));
        fake.releases = served.url();
        let list = |v: &str| {
            format!(
                r#"[{{"id":"{PLUGIN_ID}","version":"{v}","installPath":"{}"}}]"#,
                install.display()
            )
        };
        fake.tool("claude", &list("3.7.11"), Some(&list("3.7.12")), None);
        fake.tool("codex", &codex_list("3.7.10"), None, None);

        let (result, out) = fake.run(None);

        assert!(
            matches!(result, Err(ActualError::Reported(NOT_CHECKED_EXIT))),
            "{result:?}"
        );
        assert!(
            out.starts_with("Updated the Actual plugin in Claude Code from 3.7.11 to 3.7.12.\n"),
            "{out}"
        );
        assert!(
            out.contains("The Actual plugin in Codex is up to date (3.7.10)."),
            "Codex ran too: {out}"
        );
        let err = fake.err.borrow().clone();
        assert!(
            err.contains("claude plugin uninstall actual@actual-ai, then claude plugin install"),
            "{err}"
        );

        // The same version again is checked again, since it didn't match;
        // once reinstalled clean, it passes and says so.
        test_release::install(&install, &files);
        fake.tool("claude", &list("3.7.12"), None, None);
        let (result, out) = fake.run(Some(PluginAgent::Claude));
        result.unwrap();
        assert_eq!(out, "The Actual plugin in Claude Code is up to date (3.7.12) and matches the release Actual published.\n");
    }

    #[test]
    fn a_codex_plugin_actual_turned_off_says_how_to_get_it_back() {
        let fake = Fake::new();
        fake.tool(
            "codex",
            &codex_list("3.7.12").replace("}]", r#","enabled":false}]"#),
            None,
            None,
        );
        plugin_verify::remember(
            fake.home.path(),
            PluginAgent::Codex,
            plugin_verify::Record {
                installed: "3.7.12".into(),
                running: Some("3.7.11".into()),
                outcome: Outcome::Differs,
                turned_off: true,
                ever_verified: true,
                at: chrono::Utc::now(),
                shown_at: None,
                agent_told_at: None,
            },
        );
        let (result, _) = fake.run(None);
        assert!(
            matches!(result, Err(ActualError::Reported(NOT_CHECKED_EXIT))),
            "{result:?}"
        );
        assert!(fake.err.borrow().contains(
            "To get it back, run codex plugin add actual@actual-ai, then actual plugin update."
        ));
    }
}
