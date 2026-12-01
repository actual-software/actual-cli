//! `actual plugin update`: update the Actual plugin in Claude Code and Codex
//! with their own plugin commands.
//!
//! Without `--agent`, it updates the plugin in each agent whose plugin list
//! has it. In Codex it also declares the plugin's hooks in
//! `$CODEX_HOME/hooks.json`, as `actual update --auto` does.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::cli::args::{PluginAction, PluginAgent, PluginArgs, PluginUpdateArgs};
use crate::cli::commands::auto_update;
use crate::error::ActualError;

/// A name the plugin is published under, in Claude Code and Codex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Name {
    pub(crate) plugin: &'static str,
    pub(crate) marketplace: &'static str,
}

impl Name {
    pub(crate) fn id(self) -> String {
        format!("{}@{}", self.plugin, self.marketplace)
    }
}

/// The plugin's name from 2.0.0.
pub(crate) const NAME: Name = Name {
    plugin: "actual",
    marketplace: "actual-ai",
};
/// Its name through 1.x, which installs from then keep until moved to
/// [`NAME`].
pub(crate) const OLD_NAME: Name = Name {
    plugin: "actual-cli",
    marketplace: "actual-cli-skills",
};
/// The plugin's GitHub repository, under its old name and its new one.
/// Only an install from the old repository moves to the new name, and only
/// from the new repository.
const OLD_REPO: &str = "actual-software/actual-skill";
const REPO: &str = "actual-software/actual-plugin";

/// What `actual plugin update` reads from the machine it runs on.
pub(crate) struct Setup {
    /// The `PATH` the agents' commands are found on.
    pub(crate) path: OsString,
    /// Where they run: the config directory, never the repository a hook
    /// started in.
    pub(crate) dir: PathBuf,
    /// Claude Code's config directory: `$CLAUDE_CONFIG_DIR`, else
    /// `~/.claude`.
    pub(crate) claude_dir: Option<PathBuf>,
}

/// Claude Code's config directory.
pub(crate) fn claude_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))
}

pub fn exec(args: &PluginArgs) -> Result<(), ActualError> {
    let setup = Setup {
        path: std::env::var_os("PATH").unwrap_or_default(),
        dir: crate::config::paths::config_dir()?,
        claude_dir: claude_dir(),
    };
    let PluginAction::Update(args) = &args.action;
    // Wait for any `actual update --auto` running, which edits the same files.
    let _lock = auto_update::lock(&setup.dir, &mut std::io::stderr());
    update(
        &setup,
        args,
        auto_update::codex_home().as_deref(),
        &mut std::io::stdout(),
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

/// The marketplaces an agent has, from `<agent> plugin marketplace list
/// --json`: Claude Code's is an array, Codex's an object whose
/// `marketplaces` array holds them. Empty when it can't be read.
fn marketplaces(setup: &Setup, bin: &Path) -> Vec<serde_json::Value> {
    let Ok(output) = std::process::Command::new(bin)
        .args(["plugin", "marketplace", "list", "--json"])
        .current_dir(&setup.dir)
        .env("PATH", &setup.path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let value = serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap_or_default();
    value
        .get("marketplaces")
        .unwrap_or(&value)
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn marketplace(list: &[serde_json::Value], name: Name) -> Option<&serde_json::Value> {
    list.iter()
        .find(|m| m.get("name").and_then(|n| n.as_str()) == Some(name.marketplace))
}

/// Whether a marketplace was added from the GitHub repository `repo`, at
/// its default branch: Claude Code lists `{"source": "github", "repo":
/// "owner/name"}`, Codex `{"marketplaceSource": {"sourceType": "git",
/// "source": "https://github.com/owner/name.git"}}`. A pinned ref, a fork, a
/// mirror or a local directory isn't.
fn from_repo(marketplace: &serde_json::Value, repo: &str) -> bool {
    let codex = marketplace.get("marketplaceSource");
    let pinned = ["ref", "sha"]
        .iter()
        .any(|key| marketplace.get(key).or_else(|| codex?.get(key)).is_some());
    let claude = marketplace.get("source").and_then(|s| s.as_str()) == Some("github")
        && marketplace.get("repo").and_then(|r| r.as_str()) == Some(repo);
    let codex = codex.is_some_and(|source| {
        let url = source
            .get("source")
            .and_then(|s| s.as_str())
            .unwrap_or_default();
        source.get("sourceType").and_then(|t| t.as_str()) == Some("git")
            && url
                .strip_prefix("https://github.com/")
                .is_some_and(|rest| rest.strip_suffix(".git").unwrap_or(rest) == repo)
    });
    !pinned && (claude || codex)
}

/// Whether the `actual-ai` marketplace comes from the plugin's repository.
fn official(markets: &[serde_json::Value]) -> bool {
    marketplace(markets, NAME).is_some_and(|m| from_repo(m, REPO))
}

/// The commands that update the plugin installed under `name`. A Codex
/// marketplace added from a local directory has no Git snapshot to upgrade;
/// adding the plugin again installs its new version.
fn steps(agent: PluginAgent, name: Name, local: bool) -> Vec<Vec<String>> {
    let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    match agent {
        PluginAgent::Claude => vec![
            args(&["plugin", "marketplace", "update", name.marketplace]),
            args(&["plugin", "update", &name.id()]),
        ],
        PluginAgent::Codex if local => vec![args(&["plugin", "add", &name.id()])],
        PluginAgent::Codex => vec![args(&[
            "plugin",
            "marketplace",
            "upgrade",
            name.marketplace,
        ])],
    }
}

/// Update the plugin in the agent `--agent` names, or in each one that has
/// it installed, and report each result.
fn update(
    setup: &Setup,
    args: &PluginUpdateArgs,
    codex_home: Option<&Path>,
    out: &mut dyn Write,
) -> Result<(), ActualError> {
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
    if agents.is_empty() {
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
    for (agent, bin, before) in agents {
        let after = update_agent(setup, agent, &bin, &before, out)?;
        if agent == PluginAgent::Codex {
            auto_update::codex_step(&setup.dir, codex_home, &before, &after, out);
        }
    }
    Ok(())
}

/// Run `agent`'s update steps for the plugin, as installed `before`, report
/// the result on `out`, and return what its plugin list says afterwards. An
/// install under [`OLD_NAME`] whose update fails because the plugin now has
/// its new name moves to [`NAME`].
pub(crate) fn update_agent(
    setup: &Setup,
    agent: PluginAgent,
    bin: &Path,
    before: &Installed,
    out: &mut dyn Write,
) -> Result<Installed, ActualError> {
    let label = agent_label(agent);
    let markets = marketplaces(setup, bin);
    // A plugin list that can't be read names no plugin; the marketplace list
    // says which name it is likely under.
    let name = before
        .name()
        .unwrap_or(if marketplace(&markets, NAME).is_some() {
            NAME
        } else {
            OLD_NAME
        });
    let local = agent == PluginAgent::Codex
        && marketplace(&markets, name)
            .and_then(|m| m.pointer("/marketplaceSource/sourceType"))
            .is_some_and(|kind| kind == "local");
    let updated = steps(agent, name, local)
        .iter()
        .try_for_each(|step| run(setup, agent, bin, step));
    // Someone who installed the plugin under its new name and kept the old
    // one would run every hook twice, also while the update fails.
    if name == NAME && official(&markets) && listed(setup, agent, bin, OLD_NAME).is_some() {
        remove_old_name(setup, agent, bin);
        let (old, new) = (OLD_NAME.id(), NAME.id());
        let line = format!(
            "Removed the Actual plugin's old name, {old}, from {label}; {new} replaces it."
        );
        writeln!(out, "{line}")?;
    }
    if let Err(failed) = updated {
        if name != OLD_NAME {
            return Err(failed);
        }
        let Some(after) = move_to_new_name(setup, agent, bin)? else {
            return Err(failed);
        };
        let from = before
            .version()
            .map(|v| format!(" from {v}"))
            .unwrap_or_default();
        let to = after.version().unwrap_or("its new version");
        let (new, applies) = (NAME.id(), applies(agent));
        let line = format!(
            "Updated the Actual plugin in {label}{from} to {to}, now named {new}. {applies}"
        );
        writeln!(out, "{line}")?;
        return Ok(after);
    }
    let after = installed(setup, agent, bin);
    let line = match (before.version(), after.version()) {
        (Some(old), Some(new)) if old != new => {
            format!(
                "Updated the Actual plugin in {label} from {old} to {new}. {}",
                applies(agent)
            )
        }
        (_, Some(new)) => format!("The Actual plugin in {label} is up to date ({new})."),
        _ => format!("Updated the Actual plugin in {label}. {}", applies(agent)),
    };
    writeln!(out, "{line}")?;
    Ok(after)
}

/// Run one of `agent`'s plugin commands, its output on stderr so stdout
/// carries only actual's own lines, and `update --auto` prints nothing
/// there.
fn run(setup: &Setup, agent: PluginAgent, bin: &Path, step: &[String]) -> Result<(), ActualError> {
    let status = std::process::Command::new(bin)
        .args(step)
        .current_dir(&setup.dir)
        .env("PATH", &setup.path)
        .stdin(Stdio::null())
        .stdout(std::io::stderr())
        .status()
        .map_err(|e| ActualError::PluginUpdate {
            message: format!("Couldn't run {}: {e}", bin.display()),
            hint: None,
            code: 1,
        })?;
    if status.success() {
        return Ok(());
    }
    Err(ActualError::PluginUpdate {
        message: format!(
            "{} {} failed, so the Actual plugin in {} wasn't updated.",
            agent_name(agent),
            step.join(" "),
            agent_label(agent)
        ),
        hint: Some("Fix the problem it reported above, then try again.".to_string()),
        code: status.code().unwrap_or(1),
    })
}

/// Install the plugin under [`NAME`] from the renamed repository, then
/// remove it under [`OLD_NAME`]. None when the plugin hasn't been renamed
/// where it was installed from, or it came from somewhere else: the update's
/// own failure stands, and nothing was removed.
fn move_to_new_name(
    setup: &Setup,
    agent: PluginAgent,
    bin: &Path,
) -> Result<Option<Installed>, ActualError> {
    let markets = marketplaces(setup, bin);
    // Claude Code installs at user scope; one installed for a project stays.
    let user_scope = listed(setup, agent, bin, OLD_NAME)
        .and_then(|entry| entry.get("scope").cloned())
        .is_none_or(|scope| scope == "user");
    if !user_scope || !marketplace(&markets, OLD_NAME).is_some_and(|m| from_repo(m, OLD_REPO)) {
        return Ok(None);
    }
    // Adding a source an agent already has adds nothing, so a retry after a
    // failed install below goes on to the install again. A marketplace named
    // `actual-ai` from anywhere else stops the move.
    let add = ["plugin", "marketplace", "add", REPO].map(String::from);
    let _ = run(setup, agent, bin, &add);
    let markets = marketplaces(setup, bin);
    if !official(&markets) {
        return Ok(None);
    }
    let mut install = match agent {
        PluginAgent::Claude => vec!["plugin".into(), "install".into(), NAME.id()],
        PluginAgent::Codex => vec!["plugin".into(), "add".into(), NAME.id()],
    };
    if agent == PluginAgent::Claude {
        let read = |path: Option<PathBuf>| {
            path.and_then(|path| std::fs::read(path).ok())
                .and_then(|text| serde_json::from_slice(&text).ok())
                .unwrap_or_default()
        };
        let settings = read(
            setup
                .claude_dir
                .as_ref()
                .map(|dir| dir.join("settings.json")),
        );
        let manifest = read(
            marketplace(&markets, NAME)
                .and_then(|m| m.get("installLocation"))
                .and_then(|path| path.as_str())
                .map(|path| Path::new(path).join(".claude-plugin/plugin.json")),
        );
        install.extend(config_args(&settings, &manifest, OLD_NAME));
    }
    // The old install stays until this one is in place.
    run(setup, agent, bin, &install)?;
    remove_old_name(setup, agent, bin);
    Ok(Some(installed(setup, agent, bin)))
}

/// Remove the plugin and its marketplace under [`OLD_NAME`]. The plugin
/// under [`NAME`] is in place, so a step that fails is only reported, on
/// stderr, and the next update tries again.
fn remove_old_name(setup: &Setup, agent: PluginAgent, bin: &Path) {
    let remove = match agent {
        PluginAgent::Claude => "uninstall",
        PluginAgent::Codex => "remove",
    };
    let steps = [
        vec!["plugin".to_string(), remove.into(), OLD_NAME.id()],
        ["plugin", "marketplace", "remove", OLD_NAME.marketplace]
            .map(String::from)
            .to_vec(),
    ];
    for step in steps {
        if run(setup, agent, bin, &step).is_err() {
            eprintln!(
                "Couldn't remove the Actual plugin's old name, {}, from {}: {} {} failed. Run it yourself so its hooks don't run twice.",
                OLD_NAME.id(),
                agent_label(agent),
                agent_name(agent),
                step.join(" ")
            );
        }
    }
}

/// The options set for the plugin under `name` in Claude Code's
/// `settings.json`, as `--config key=value` arguments, so the install under
/// the new name keeps them. Only options the new plugin's `manifest`
/// declares, since Claude Code applies none of them when one is unknown. A
/// string is passed as it is, anything else as JSON.
fn config_args(
    settings: &serde_json::Value,
    manifest: &serde_json::Value,
    name: Name,
) -> Vec<String> {
    let declared = manifest.get("userConfig").and_then(|c| c.as_object());
    settings
        .pointer(&format!("/pluginConfigs/{}/options", name.id()))
        .and_then(|options| options.as_object())
        .into_iter()
        .flatten()
        .filter(|(key, _)| declared.is_some_and(|declared| declared.contains_key(*key)))
        .flat_map(|(key, value)| {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_string);
            ["--config".to_string(), format!("{key}={value}")]
        })
        .collect()
}

/// Whether an agent has the plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Installed {
    No,
    /// Installed under this name, at this version.
    Yes(Name, String),
    /// Its plugin list couldn't be read, so the update is tried anyway.
    Unknown,
}

impl Installed {
    pub(crate) fn version(&self) -> Option<&str> {
        match self {
            Installed::Yes(_, version) => Some(version),
            Installed::No | Installed::Unknown => None,
        }
    }

    pub(crate) fn name(&self) -> Option<Name> {
        match self {
            Installed::Yes(name, _) => Some(*name),
            Installed::No | Installed::Unknown => None,
        }
    }
}

fn plugin_list(setup: &Setup, bin: &Path) -> Option<Vec<u8>> {
    std::process::Command::new(bin)
        .args(["plugin", "list", "--json"])
        .current_dir(&setup.dir)
        .env("PATH", &setup.path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| output.stdout)
}

/// Ask the agent's plugin list whether it has the plugin.
pub(crate) fn installed(setup: &Setup, agent: PluginAgent, bin: &Path) -> Installed {
    plugin_list(setup, bin).map_or(Installed::Unknown, |list| parse_list(agent, &list))
}

/// The agent's plugin list entry for the plugin under `name`, turned on or
/// off.
fn listed(setup: &Setup, agent: PluginAgent, bin: &Path, name: Name) -> Option<serde_json::Value> {
    let list = entries(agent, &plugin_list(setup, bin)?)?;
    entry(&list, agent, name).cloned()
}

/// A plugin list's entries: Claude Code's is an array of `{id, version}`,
/// Codex's an object whose `installed` array holds `{pluginId, version,
/// enabled}`.
fn entries(agent: PluginAgent, json: &[u8]) -> Option<Vec<serde_json::Value>> {
    let value = serde_json::from_slice::<serde_json::Value>(json).ok()?;
    let list = match agent {
        PluginAgent::Claude => value.as_array(),
        PluginAgent::Codex => value.get("installed").and_then(|v| v.as_array()),
    };
    list.cloned()
}

fn entry(list: &[serde_json::Value], agent: PluginAgent, name: Name) -> Option<&serde_json::Value> {
    let key = match agent {
        PluginAgent::Claude => "id",
        PluginAgent::Codex => "pluginId",
    };
    let id = name.id();
    list.iter()
        .find(|entry| entry.get(key).and_then(|v| v.as_str()) == Some(id.as_str()))
}

/// Read a plugin list: the plugin under its new name when it's listed, else
/// under its old one. A plugin turned off counts as not installed.
fn parse_list(agent: PluginAgent, json: &[u8]) -> Installed {
    let Some(list) = entries(agent, json) else {
        return Installed::Unknown;
    };
    let Some((name, entry)) = [NAME, OLD_NAME]
        .into_iter()
        .find_map(|name| Some((name, entry(&list, agent, name)?)))
    else {
        return Installed::No;
    };
    // Codex keeps a plugin you turned off installed; it runs none of it.
    if entry.get("enabled") == Some(&serde_json::Value::Bool(false)) {
        return Installed::No;
    }
    entry
        .get("version")
        .and_then(|v| v.as_str())
        .map_or(Installed::Unknown, |v| Installed::Yes(name, v.to_string()))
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

    const PLUGIN_ID: &str = "actual@actual-ai";

    /// A bin directory with fake `claude` and `codex` commands that log each
    /// call and answer `plugin list --json` from a file the test writes.
    struct Fake {
        bin: TempDir,
        home: TempDir,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                bin: tempdir().unwrap(),
                home: tempdir().unwrap(),
            }
        }

        /// `tool`'s plugin list says `list`; after an update step it says
        /// `updated` instead, when given. `fail` makes every update step exit
        /// with that status.
        fn tool(&self, tool: &str, list: &str, updated: Option<&str>, fail: Option<i32>) {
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
{fail}
[ -f "$d/{tool}.updated" ] && /bin/cp "$d/{tool}.updated" "$d/{tool}.list"
exit 0
"#,
                dir = dir.display(),
                fail = fail.map_or(String::new(), |code| format!("exit {code}")),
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
                claude_dir: Some(self.home.path().join("claude")),
            }
        }

        fn run(&self, agent: Option<PluginAgent>) -> (Result<(), ActualError>, String) {
            let mut out = Vec::new();
            let args = PluginUpdateArgs { agent };
            let result = update(&self.setup(), &args, None, &mut out);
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
                format!("{home} plugin marketplace list --json"),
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
        // The plugin list, the marketplace list, then the step that failed.
        assert_eq!(fake.log("claude").len(), 3, "stops at the first failure");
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
                Installed::Yes(NAME, "1.2.3".into()),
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
                Installed::Yes(NAME, "1.2.3".into()),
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
        let update = PluginArgs {
            action: PluginAction::Update(PluginUpdateArgs { agent: None }),
        };
        assert_eq!(exec(&update).unwrap_err().exit_code(), 2);
    }

    /// A fake `tool` that answers each command its own way: `steps` pairs a
    /// shell `case` pattern for the command line with what it does. A
    /// pattern can copy a state file, `list.<n>` over the plugin list or
    /// `markets.<n>` over the marketplace list, and say whether it fails.
    /// The plugin and marketplace lists start as `list.0` and `markets.0`.
    fn scripted(fake: &Fake, tool: &str, lists: &[&str], markets: &[&str], steps: &[(&str, &str)]) {
        let dir = fake.bin.path();
        for (n, list) in lists.iter().enumerate() {
            std::fs::write(dir.join(format!("{tool}.list.{n}")), list).unwrap();
        }
        for (n, market) in markets.iter().enumerate() {
            std::fs::write(dir.join(format!("{tool}.markets.{n}")), market).unwrap();
        }
        std::fs::copy(
            dir.join(format!("{tool}.list.0")),
            dir.join(format!("{tool}.list")),
        )
        .unwrap();
        std::fs::copy(
            dir.join(format!("{tool}.markets.0")),
            dir.join(format!("{tool}.markets")),
        )
        .unwrap();
        let cases: String = steps
            .iter()
            .map(|(pattern, action)| format!("  {pattern}) {action} ;;\n"))
            .collect();
        let script = format!(
            r#"#!/bin/sh
[ "$1" = __ready ] && exit 0
d="{dir}"
t="$d/{tool}"
echo "$*" >> "$t.log"
case "$*" in
  "plugin list --json") /bin/cat "$t.list" ;;
  "plugin marketplace list --json") /bin/cat "$t.markets" ;;
{cases}  *) echo "unexpected: $*" >&2; exit 99 ;;
esac
"#,
            dir = dir.display(),
        );
        write_executable_script(&dir.join(tool), script.as_bytes());
        wait_until_runnable(&dir.join(tool));
    }

    /// Copy state file `name` over the current one: `list.1`, `markets.2`.
    fn to(tool: &str, name: &str) -> String {
        let current = name.split('.').next().unwrap();
        format!(r#"/bin/cp "$d/{tool}.{name}" "$d/{tool}.{current}""#)
    }

    fn claude_entry(id: &str, version: &str, scope: &str) -> String {
        format!(r#"{{"id":"{id}","version":"{version}","scope":"{scope}"}}"#)
    }

    fn codex_entry(id: &str, version: &str) -> String {
        format!(r#"{{"pluginId":"{id}","version":"{version}"}}"#)
    }

    /// Claude Code's marketplace list for the plugin's old GitHub repository
    /// and, with `new`, the renamed one cloned to `location`.
    fn claude_markets(old: Option<&str>, new: Option<(&str, &Path)>) -> String {
        let old = old.map(|repo| {
            format!(r#"{{"name":"actual-cli-skills","source":"github","repo":"{repo}"}}"#)
        });
        let new = new.map(|(repo, location)| {
            format!(
                r#"{{"name":"actual-ai","source":"github","repo":"{repo}","installLocation":"{}"}}"#,
                location.display()
            )
        });
        let list: Vec<String> = old.into_iter().chain(new).collect();
        format!("[{}]", list.join(","))
    }

    fn codex_markets(old: Option<&str>, new: Option<&str>) -> String {
        let entry = |name: &str, url: &str| {
            format!(
                r#"{{"name":"{name}","marketplaceSource":{{"sourceType":"git","source":"{url}"}}}}"#
            )
        };
        let list: Vec<String> = [("actual-cli-skills", old), ("actual-ai", new)]
            .into_iter()
            .filter_map(|(name, url)| Some(entry(name, url?)))
            .collect();
        format!(r#"{{"marketplaces":[{}]}}"#, list.join(","))
    }

    /// The renamed plugin's clone, declaring the options `limit` and
    /// `unattended`.
    fn new_clone(fake: &Fake) -> PathBuf {
        let clone = fake.home.path().join("clone");
        std::fs::create_dir_all(clone.join(".claude-plugin")).unwrap();
        std::fs::write(
            clone.join(".claude-plugin/plugin.json"),
            r#"{"name":"actual","userConfig":{"limit":{},"unattended":{}}}"#,
        )
        .unwrap();
        clone
    }

    #[test]
    fn claude_moves_an_install_from_the_old_repository_to_the_new_name() {
        let fake = Fake::new();
        let clone = new_clone(&fake);
        let claude_dir = fake.home.path().join("claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"pluginConfigs":{"actual-cli@actual-cli-skills":{"options":{"unattended":true,"limit":7,"dropped":1,"maxChars":"a b=c"}}}}"#,
        )
        .unwrap();
        let old = claude_entry("actual-cli@actual-cli-skills", "1.15.0", "user");
        let new = claude_entry("actual@actual-ai", "2.0.0", "user");
        scripted(
            &fake,
            "claude",
            &[
                &format!("[{old}]"),
                &format!("[{old},{new}]"),
                &format!("[{new}]"),
            ],
            &[
                &claude_markets(Some("actual-software/actual-skill"), None),
                &claude_markets(
                    Some("actual-software/actual-skill"),
                    Some(("actual-software/actual-plugin", &clone)),
                ),
            ],
            &[
                ("\"plugin marketplace update actual-cli-skills\"", "exit 0"),
                ("\"plugin update actual-cli@actual-cli-skills\"", "exit 1"),
                (
                    "\"plugin marketplace add actual-software/actual-plugin\"",
                    &to("claude", "markets.1"),
                ),
                (
                    "\"plugin install actual@actual-ai\"*",
                    &to("claude", "list.1"),
                ),
                (
                    "\"plugin uninstall actual-cli@actual-cli-skills\"",
                    &to("claude", "list.2"),
                ),
                ("\"plugin marketplace remove actual-cli-skills\"", "exit 0"),
            ],
        );

        let (result, out) = fake.run(Some(PluginAgent::Claude));

        result.unwrap();
        assert_eq!(
            out,
            "Updated the Actual plugin in Claude Code from 1.15.0 to 2.0.0, now named actual@actual-ai. It applies once you restart Claude Code.\n"
        );
        assert_eq!(
            fake.log("claude"),
            [
                "plugin list --json",
                "plugin marketplace list --json",
                "plugin marketplace update actual-cli-skills",
                "plugin update actual-cli@actual-cli-skills",
                "plugin marketplace list --json",
                "plugin list --json",
                "plugin marketplace add actual-software/actual-plugin",
                "plugin marketplace list --json",
                // Only options the new plugin declares, or Claude Code
                // applies none of them.
                "plugin install actual@actual-ai --config limit=7 --config unattended=true",
                "plugin uninstall actual-cli@actual-cli-skills",
                "plugin marketplace remove actual-cli-skills",
                "plugin list --json",
            ]
        );
    }

    #[test]
    fn codex_moves_an_install_from_the_old_repository_to_the_new_name() {
        let fake = Fake::new();
        let old = codex_entry("actual-cli@actual-cli-skills", "1.15.0");
        let new = codex_entry("actual@actual-ai", "2.0.0");
        let old_url = "https://github.com/actual-software/actual-skill.git";
        scripted(
            &fake,
            "codex",
            &[
                &format!(r#"{{"installed":[{old}]}}"#),
                &format!(r#"{{"installed":[{new},{old}]}}"#),
                &format!(r#"{{"installed":[{new}]}}"#),
            ],
            &[
                &codex_markets(Some(old_url), None),
                &codex_markets(
                    Some(old_url),
                    Some("https://github.com/actual-software/actual-plugin.git"),
                ),
            ],
            &[
                ("\"plugin marketplace upgrade actual-cli-skills\"", "exit 1"),
                (
                    "\"plugin marketplace add actual-software/actual-plugin\"",
                    &to("codex", "markets.1"),
                ),
                ("\"plugin add actual@actual-ai\"", &to("codex", "list.1")),
                (
                    "\"plugin remove actual-cli@actual-cli-skills\"",
                    &to("codex", "list.2"),
                ),
                ("\"plugin marketplace remove actual-cli-skills\"", "exit 0"),
            ],
        );

        let (result, out) = fake.run(Some(PluginAgent::Codex));

        result.unwrap();
        assert!(
            out.starts_with("Updated the Actual plugin in Codex from 1.15.0 to 2.0.0, now named actual@actual-ai. It applies in a new Codex thread"),
            "{out}"
        );
        let log = fake.log("codex");
        assert_eq!(
            log[log.len() - 5..],
            [
                "plugin marketplace list --json",
                "plugin add actual@actual-ai",
                "plugin remove actual-cli@actual-cli-skills",
                "plugin marketplace remove actual-cli-skills",
                "plugin list --json",
            ]
        );
    }

    /// The install's update fails and it isn't moved: the update's own error
    /// stands and nothing is removed.
    #[test]
    fn an_install_moves_only_from_the_plugins_own_repository() {
        let old = claude_entry("actual-cli@actual-cli-skills", "1.15.0", "user");
        let new = claude_entry("actual@actual-ai", "2.0.0", "user");
        let failing = [
            (
                "\"plugin marketplace update actual-cli-skills\"",
                "exit 0".to_string(),
            ),
            (
                "\"plugin update actual-cli@actual-cli-skills\"",
                "exit 5".to_string(),
            ),
        ];
        // (case, plugin lists, marketplace lists, the add's action, the
        // install's action, the last command run)
        type Case<'a> = (
            &'a str,
            [String; 2],
            [Option<&'a str>; 2],
            &'a str,
            &'a str,
            &'a str,
        );
        let cases: [Case; 5] = [
            (
                "a fork",
                [format!("[{old}]"), String::new()],
                [Some("alice/actual-skill"), None],
                "exit 0",
                "exit 0",
                "plugin list --json",
            ),
            (
                "a project's install",
                [
                    format!(
                        "[{}]",
                        claude_entry("actual-cli@actual-cli-skills", "1.15.0", "project")
                    ),
                    String::new(),
                ],
                [Some("actual-software/actual-skill"), None],
                "exit 0",
                "exit 0",
                "plugin list --json",
            ),
            (
                "an actual-ai marketplace from somewhere else",
                [format!("[{old}]"), String::new()],
                [
                    Some("actual-software/actual-skill"),
                    Some("alice/actual-plugin"),
                ],
                "exit 1",
                "exit 0",
                "plugin marketplace list --json",
            ),
            (
                "the renamed repository missing",
                [format!("[{old}]"), String::new()],
                [Some("actual-software/actual-skill"), None],
                "exit 1",
                "exit 0",
                "plugin marketplace list --json",
            ),
            (
                "the new name's install failing",
                [format!("[{old}]"), format!("[{old},{new}]")],
                [
                    Some("actual-software/actual-skill"),
                    Some("actual-software/actual-plugin"),
                ],
                "exit 0",
                "exit 6",
                "plugin install actual@actual-ai",
            ),
        ];
        for (case, lists, [old_repo, new_repo], add, install, last) in cases {
            let fake = Fake::new();
            let clone = new_clone(&fake);
            let markets = [
                claude_markets(old_repo, None),
                claude_markets(old_repo, new_repo.map(|repo| (repo, clone.as_path()))),
            ];
            // A marketplace from somewhere else is there from the start.
            let first = if case.contains("somewhere else") {
                &markets[1]
            } else {
                &markets[0]
            };
            let mut steps: Vec<(&str, String)> = failing.to_vec();
            let add = if add == "exit 0" {
                to("claude", "markets.1")
            } else {
                add.to_string()
            };
            steps.push((
                "\"plugin marketplace add actual-software/actual-plugin\"",
                add,
            ));
            steps.push(("\"plugin install actual@actual-ai\"*", install.to_string()));
            let steps: Vec<(&str, &str)> = steps.iter().map(|(p, a)| (*p, a.as_str())).collect();
            let lists: Vec<&str> = lists
                .iter()
                .map(String::as_str)
                .filter(|l| !l.is_empty())
                .collect();
            scripted(&fake, "claude", &lists, &[first, &markets[1]], &steps);

            let err = fake.run(Some(PluginAgent::Claude)).0.unwrap_err();

            let log = fake.log("claude");
            assert_eq!(
                log.last().map(String::as_str),
                Some(last),
                "{case}: {log:?}"
            );
            assert!(
                !log.iter()
                    .any(|l| l.contains("uninstall") || l.contains("remove")),
                "{case}: {log:?}"
            );
            let expected = if case.contains("install failing") {
                6
            } else {
                5
            };
            assert_eq!(err.exit_code(), expected, "{case}: {err}");
        }
    }

    #[test]
    fn a_leftover_install_under_the_old_name_is_removed() {
        let fake = Fake::new();
        let clone = new_clone(&fake);
        let old = claude_entry("actual-cli@actual-cli-skills", "1.15.0", "user");
        let new = claude_entry("actual@actual-ai", "2.0.0", "user");
        let markets = claude_markets(
            Some("actual-software/actual-skill"),
            Some(("actual-software/actual-plugin", &clone)),
        );
        scripted(
            &fake,
            "claude",
            &[&format!("[{old},{new}]")],
            &[&markets],
            &[
                ("\"plugin marketplace update actual-ai\"", "exit 0"),
                ("\"plugin update actual@actual-ai\"", "exit 0"),
                // Failing is only reported: the next update tries again.
                (
                    "\"plugin uninstall actual-cli@actual-cli-skills\"",
                    "exit 1",
                ),
                ("\"plugin marketplace remove actual-cli-skills\"", "exit 0"),
            ],
        );

        let (result, out) = fake.run(Some(PluginAgent::Claude));

        result.unwrap();
        assert_eq!(
            out,
            "Removed the Actual plugin's old name, actual-cli@actual-cli-skills, from Claude Code; actual@actual-ai replaces it.\n\
             The Actual plugin in Claude Code is up to date (2.0.0).\n"
        );
        let log = fake.log("claude");
        assert!(
            log.contains(&"plugin uninstall actual-cli@actual-cli-skills".to_string()),
            "{log:?}"
        );
        assert!(
            log.contains(&"plugin marketplace remove actual-cli-skills".to_string()),
            "{log:?}"
        );

        // From a marketplace that isn't the plugin's repository, the old
        // install stays.
        let fake = Fake::new();
        let markets = claude_markets(
            Some("actual-software/actual-skill"),
            Some(("alice/actual-plugin", &clone)),
        );
        scripted(
            &fake,
            "claude",
            &[&format!("[{old},{new}]")],
            &[&markets],
            &[
                ("\"plugin marketplace update actual-ai\"", "exit 0"),
                ("\"plugin update actual@actual-ai\"", "exit 0"),
            ],
        );
        fake.run(Some(PluginAgent::Claude)).0.unwrap();
    }

    #[test]
    fn an_unreadable_plugin_list_takes_its_name_from_the_marketplaces() {
        let fake = Fake::new();
        scripted(
            &fake,
            "codex",
            &["not json"],
            &[&codex_markets(
                None,
                Some("https://github.com/actual-software/actual-plugin.git"),
            )],
            &[("\"plugin marketplace upgrade actual-ai\"", "exit 0")],
        );
        fake.run(Some(PluginAgent::Codex)).0.unwrap();
        assert!(fake
            .log("codex")
            .contains(&"plugin marketplace upgrade actual-ai".to_string()));
    }

    #[test]
    fn only_the_plugins_github_repository_at_its_default_branch_counts() {
        let json = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        let claude = |extra: &str| {
            json(&format!(
                r#"{{"source":"github","repo":"actual-software/actual-skill"{extra}}}"#
            ))
        };
        let codex = |kind: &str, url: &str, extra: &str| {
            json(&format!(
                r#"{{"marketplaceSource":{{"sourceType":"{kind}","source":"{url}"{extra}}}}}"#
            ))
        };
        let gh = "https://github.com/actual-software/actual-skill";
        let cases = [
            (claude(""), true),
            (claude(r#","ref":"v1.15.0""#), false),
            (
                json(r#"{"source":"github","repo":"alice/actual-skill"}"#),
                false,
            ),
            (
                json(
                    r#"{"source":"git","url":"https://github.com/actual-software/actual-skill.git"}"#,
                ),
                false,
            ),
            (codex("git", &format!("{gh}.git"), ""), true),
            (codex("git", gh, ""), true),
            (
                codex("git", &format!("{gh}.git"), r#","ref":"main""#),
                false,
            ),
            (
                codex("git", "https://github.com/alice/actual-skill.git", ""),
                false,
            ),
            (
                codex("git", "git@github.com:actual-software/actual-skill.git", ""),
                false,
            ),
            (codex("local", "/home/me/actual-skill", ""), false),
            (json("{}"), false),
        ];
        for (marketplace, expected) in cases {
            assert_eq!(from_repo(&marketplace, OLD_REPO), expected, "{marketplace}");
        }
    }

    #[test]
    fn carried_options_keep_their_values_and_leave_out_undeclared_ones() {
        let json = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        let settings = json(
            r#"{"pluginConfigs":{"actual-cli@actual-cli-skills":{"options":{"limit":7,"debug":false,"maxChars":"a b=c","gone":1}},"actual@actual-ai":{"options":{"limit":1}}}}"#,
        );
        let manifest = json(r#"{"userConfig":{"limit":{},"debug":{},"maxChars":{}}}"#);
        assert_eq!(
            config_args(&settings, &manifest, OLD_NAME),
            [
                "--config",
                "debug=false",
                "--config",
                "limit=7",
                "--config",
                "maxChars=a b=c"
            ]
        );
        // A manifest that can't be read declares nothing.
        assert!(config_args(&settings, &serde_json::Value::Null, OLD_NAME).is_empty());
        assert!(config_args(&serde_json::Value::Null, &manifest, OLD_NAME).is_empty());
    }
}
