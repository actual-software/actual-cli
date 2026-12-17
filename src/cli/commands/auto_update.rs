//! `actual update --auto`: bring actual and the Actual plugin to their latest
//! releases with no one there to ask, as a plugin's SessionStart hook and a
//! terminal command's update notice start it.
//!
//! In order, under one lock: actual itself, when the registry has a newer
//! release (what `actual self-update --yes` does); the plugin in Claude Code
//! and Codex, at most once a day each; then Codex's hooks. Codex keys its
//! trust in a hook by the file, event and position the hook is declared at, and
//! every plugin upgrade moves the plugin's directory, which asks for trust
//! again. So the plugin no longer declares its Codex hooks: actual copies the
//! installed plugin to `<config dir>/codex-plugin/<version>`, points
//! `codex-plugin/current` at it, and declares the hooks once in
//! `$CODEX_HOME/hooks.json`, calling the scripts through `current`.
//!
//! It never refuses with an error: what it can't do (under CI, inside a
//! command actual started, as root, with update checks off, offline) is said
//! on stderr, and it exits 0 with nothing on stdout. `actual plugin update`
//! does the Codex step too, which is how a new Codex install gets its hooks.

use std::ffi::OsString;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use crate::cli::args::{PluginAgent, UpdateArgs};
use crate::cli::commands::plugin_update::{self, Installed};
use crate::config::types::Config;
use crate::error::ActualError;
use crate::update_check::{self, CURRENT_VERSION};

const LOCK_FILENAME: &str = "auto-update.lock";
/// What the run holding the lock is doing, in a few words, for a command
/// waiting on it (`actual plugin update`) to show. Beside the lock, and gone
/// once the run ends.
const STATUS_FILENAME: &str = "auto-update.status";
/// What a waiting command shows when the run holding the lock didn't say.
const UNKNOWN_STEP: &str = "running an actual update";
/// How often a waiting command says it is still waiting.
const PROGRESS_EVERY: Duration = Duration::from_secs(10);
/// The copies of the Codex plugin, under the config directory.
const COPIES: &str = "codex-plugin";
const CURRENT: &str = "current";
/// The file that marks a directory in Codex's cache as actual's copy for
/// threads still running a removed version, not a version Codex installed.
const BRIDGE_MARK: &str = ".actual-bridge";
/// Where Codex keeps each installed version of the plugin, under
/// `$CODEX_HOME`.
const CODEX_CACHE: &str = "plugins/cache/actual-ai/actual";
/// The plugin's Codex hooks, in `hooks.json`'s shape, with [`PLACEHOLDER`]
/// for the absolute path of `codex-plugin/current`.
const TEMPLATE: &str = "hooks/codex-user-hooks.json";
const PLACEHOLDER: &str = "${ACTUAL_CODEX_PLUGIN}";
/// How long a copy that is no longer current is kept, for the Codex threads
/// still running its scripts.
const KEEP: Duration = Duration::from_secs(24 * 3600);
/// A failed upgrade is recorded this long before it happened, so the next try
/// comes an hour later, not a day ([`claim`] waits a day from the stamp).
const RETRY_AFTER_FAILURE: chrono::TimeDelta = chrono::TimeDelta::hours(23);

/// What `actual update --auto` reads from the machine it runs on.
struct Context {
    /// The config directory, where the lock, stamps and copies live.
    dir: PathBuf,
    /// The `PATH` the agents' commands are found on.
    path: OsString,
    /// Codex's home: `$CODEX_HOME`, else `~/.codex`.
    codex_home: Option<PathBuf>,
    config: Option<Config>,
    in_ci: bool,
    in_subprocess: bool,
    root: bool,
    now: DateTime<Utc>,
    /// The latest release, looked up when the CLI step asks.
    latest: fn(&Context) -> Option<String>,
    /// Upgrade actual to the latest release found:
    /// [`crate::cli::commands::self_update::auto`].
    upgrade: fn(&str) -> Result<(), ActualError>,
}

pub fn exec(args: &UpdateArgs) -> Result<(), ActualError> {
    let mut err = std::io::stderr();
    let Ok(dir) = crate::config::paths::config_dir() else {
        let _ = writeln!(err, "actual update: couldn't find the config directory.");
        return Ok(());
    };
    if let Some(budget) = args.budget {
        let child = std::env::current_exe()
            .ok()
            .and_then(|exe| spawn(&exe, &dir, args.agent));
        wait(child, Duration::from_secs(budget));
        return Ok(());
    }
    let context = Context {
        root: is_root(&dir),
        path: std::env::var_os("PATH").unwrap_or_default(),
        codex_home: codex_home(),
        config: crate::config::paths::load().ok(),
        in_ci: update_check::env_is_set("CI"),
        in_subprocess: update_check::env_is_set(crate::runner::subprocess::SUBPROCESS_MARKER_ENV),
        now: Utc::now(),
        latest: look_up_latest,
        upgrade: crate::cli::commands::self_update::auto,
        dir,
    };
    run(&context, args.agent, &mut err);
    Ok(())
}

/// The latest release, from the cache or the registry.
fn look_up_latest(context: &Context) -> Option<String> {
    update_check::fresh_latest(
        context.config.as_ref(),
        &update_check::registry_url(),
        update_check::cache_path().as_deref(),
        context.now,
    )
}

/// For a plugin released before `update --auto`, which never runs it: its
/// session-start brief (`rules brief --claude-session-start` or
/// `--codex-session-start`) and its ADR refresh (`adr refresh`, which Claude
/// Code's preflight runs) start a detached `actual update --auto` for its
/// agent, unless that agent's plugin step already ran today. A plugin that
/// reports its version runs `update --auto` itself, so it starts nothing.
pub fn for_older_plugins(command: &crate::cli::args::Command) {
    use crate::cli::args::{AdrAction, Command, RulesAction};
    let codex_host = std::env::var_os(crate::cli::commands::hook_host::HOOK_HOST_ENV).as_deref()
        == Some("codex".as_ref());
    let agent = match command {
        Command::Rules(rules) => match &rules.action {
            RulesAction::Brief(args) if args.claude_session_start => PluginAgent::Claude,
            RulesAction::Brief(args) if args.codex_session_start => PluginAgent::Codex,
            _ => return,
        },
        Command::Adr(adr) if matches!(adr.action, AdrAction::Refresh(_)) && codex_host => {
            PluginAgent::Codex
        }
        Command::Adr(adr) if matches!(adr.action, AdrAction::Refresh(_)) => PluginAgent::Claude,
        _ => return,
    };
    // A run with its own config directory, as in tests, or under CI or a
    // command actual started, starts nothing.
    if ["ACTUAL_CONFIG", "ACTUAL_CONFIG_DIR", "CI"]
        .into_iter()
        .chain([crate::version_gate::PLUGIN_VERSION_ENV])
        .chain([crate::runner::subprocess::SUBPROCESS_MARKER_ENV])
        .any(update_check::env_is_set)
    {
        return;
    }
    start_unless_done_today(
        std::env::current_exe().ok(),
        crate::config::paths::config_dir().ok(),
        agent,
        Utc::now(),
    );
}

/// Start `update --auto --agent <agent>` unless its plugin step ran within
/// the day: one file read on the hook's path, and no process at all.
fn start_unless_done_today(
    exe: Option<PathBuf>,
    dir: Option<PathBuf>,
    agent: PluginAgent,
    now: DateTime<Utc>,
) {
    let (Some(exe), Some(dir)) = (exe, dir) else {
        return;
    };
    if !update_check::within_a_day(stamped(&dir, &stamp(agent)), now) {
        spawn(&exe, &dir, Some(agent));
    }
}

/// Start `actual update --auto [--agent X]` as a detached child that outlives
/// this process, with null stdio, in its own process group, from the config
/// directory. `None` when it couldn't start.
pub(crate) fn spawn(
    exe: &Path,
    dir: &Path,
    agent: Option<PluginAgent>,
) -> Option<std::process::Child> {
    std::fs::create_dir_all(dir).ok()?;
    let mut child = std::process::Command::new(exe);
    child.args(["update", "--auto"]);
    if let Some(agent) = agent {
        child.args(["--agent", plugin_update::agent_name(agent)]);
    }
    child
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut child, 0);
    child.spawn().ok()
}

/// Wait up to `budget` for `child` to finish, then leave it running.
fn wait(child: Option<std::process::Child>, budget: Duration) {
    let Some(mut child) = child else {
        return;
    };
    // 50 ms tries; `any` stops at the first one that finds it finished.
    let _ = (0..budget.as_millis() / 50).any(|_| {
        let done = matches!(child.try_wait(), Ok(Some(_)));
        std::thread::sleep(Duration::from_millis(if done { 0 } else { 50 }));
        done
    });
}

pub(crate) fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
}

/// Whether this process runs as root: a file it creates is owned by user 0.
#[cfg(unix)]
fn is_root(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::create_dir_all(dir).is_ok()
        && tempfile::tempfile_in(dir)
            .and_then(|file| file.metadata())
            .is_ok_and(|meta| meta.uid() == 0)
}

#[cfg(not(unix))]
fn is_root(_dir: &Path) -> bool {
    false
}

/// Why this run does nothing, if it doesn't.
fn refusal(context: &Context) -> Option<&'static str> {
    if context.in_ci {
        Some("actual update --auto doesn't run under CI.")
    } else if context.in_subprocess {
        Some("actual update --auto doesn't run inside a command actual started.")
    } else if context.root {
        Some("actual update --auto doesn't run as root. Run it as yourself.")
    } else if context
        .config
        .as_ref()
        .is_none_or(update_check::is_disabled)
    {
        Some("Automatic updates are off, because update checks are turned off.")
    } else {
        None
    }
}

fn run(context: &Context, agent: Option<PluginAgent>, err: &mut dyn Write) {
    if let Some(why) = refusal(context) {
        let _ = writeln!(err, "{why}");
        return;
    }
    let Some(_lock) = try_lock(&context.dir.join(LOCK_FILENAME)) else {
        let _ = writeln!(err, "Another actual update is already running.");
        return;
    };
    let _doing = Doing::start(&context.dir, "checking for a newer actual");
    // One try for each release, so a channel that doesn't have it yet isn't
    // asked again at every session start: the next is a day later, or an hour
    // after a try that failed, since npm's registry can take minutes to offer
    // a release it just published. A refused try (a copy no package manager
    // owns, say) leaves no stamp, so the session after it's fixed upgrades.
    let upgraded = (context.latest)(context)
        .filter(|latest| update_check::is_newer(latest, CURRENT_VERSION))
        .map(|latest| (format!("cli-{latest}.stamp"), latest))
        .filter(|(stamp, _)| claim(&context.dir, stamp, context.now))
        .is_some_and(|(stamp, latest)| {
            let result = (context.upgrade)(&latest);
            match &result {
                Ok(()) => {}
                Err(ActualError::SelfUpdateRefused { .. }) => {
                    let _ = std::fs::remove_file(context.dir.join(&stamp));
                }
                Err(_) => {
                    let retry = context.now - RETRY_AFTER_FAILURE;
                    let _ = crate::config::paths::write_secure(
                        &context.dir.join(&stamp),
                        retry.to_rfc3339().as_bytes(),
                    );
                }
            }
            report(result, err)
        });
    let setup = plugin_update::Setup {
        path: context.path.clone(),
        dir: context.dir.clone(),
        step_limit: plugin_update::AGENT_STEP_LIMIT,
        query_limit: plugin_update::QUERY_LIMIT,
    };
    let agents = agent.map_or(vec![PluginAgent::Claude, PluginAgent::Codex], |a| vec![a]);
    for agent in agents {
        // A new actual may need a newer plugin, so it doesn't wait for the
        // day to pass. Otherwise nothing is asked of the agent, so a session
        // start with nothing to do starts no other program.
        let due = claim(&context.dir, &stamp(agent), context.now) || upgraded;
        let (before, after) =
            match plugin_update::find(plugin_update::agent_name(agent), &context.path) {
                Some(bin) if due => {
                    let before = plugin_update::installed(&setup, agent, &bin);
                    let after = match &before {
                        Installed::No => Installed::No,
                        _ => plugin_update::update_agent(&setup, agent, &bin, &before, err)
                            .unwrap_or_else(|e| {
                                report(Err(e), err);
                                before.clone()
                            }),
                    };
                    (before, after)
                }
                // Not due: Codex isn't asked, so this run only notices that
                // it removed the plugin, and never declares hooks a plugin
                // turned off would get back.
                _ => match context.codex_home.as_deref().map(cached_codex_plugin) {
                    Some(Installed::No) => (Installed::No, Installed::No),
                    _ => continue,
                },
            };
        if agent == PluginAgent::Codex {
            doing(&context.dir, "declaring the Actual hooks in Codex");
            codex_step(
                &context.dir,
                context.codex_home.as_deref(),
                &before,
                &after,
                err,
            );
        }
    }
}

/// The Codex plugin version in Codex's cache, read without starting Codex:
/// the newest version directory there (not one of actual's bridges), or none
/// once Codex removed the plugin or `config.toml` turns it off.
fn cached_codex_plugin(codex_home: &Path) -> Installed {
    let turned_off = std::fs::read_to_string(codex_home.join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|config| {
            config
                .get("plugins")?
                .get(plugin_update::PLUGIN_ID)?
                .get("enabled")?
                .as_bool()
        })
        == Some(false);
    let Ok(entries) = std::fs::read_dir(codex_home.join(CODEX_CACHE)) else {
        return Installed::No;
    };
    entries
        .flatten()
        .filter(|_| !turned_off)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| !entry.path().join(BRIDGE_MARK).exists())
        .filter_map(|entry| semver::Version::parse(&entry.file_name().to_string_lossy()).ok())
        .max()
        .map_or(Installed::No, |version| Installed::Yes(version.to_string()))
}

fn stamp(agent: PluginAgent) -> String {
    format!("plugin-update-{}.stamp", plugin_update::agent_name(agent))
}

/// Print a step's failure, with its hint, and carry on. True when it
/// succeeded.
fn report(result: Result<(), ActualError>, err: &mut dyn Write) -> bool {
    let Err(e) = result else {
        return true;
    };
    let _ = writeln!(err, "{e}");
    if let Some(hint) = e.hint() {
        let _ = writeln!(err, "{hint}");
    }
    false
}

/// Take `lock_path`'s lock without waiting. `None` when another process
/// holds it or it can't be opened.
fn try_lock(lock_path: &Path) -> Option<std::fs::File> {
    std::fs::create_dir_all(lock_path.parent()?).ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// The lock `update --auto` holds, for `actual plugin update`. When another
/// run holds it, wait for it, saying what that run is doing and how long this
/// one has waited, for at most `bound`; then give up with an error that says
/// how to go on. `Ok(None)` when the lock can't be opened or its filesystem
/// can't lock, as before: the command goes on without it.
pub(crate) fn lock(
    dir: &Path,
    bound: Duration,
    err: &mut dyn Write,
) -> Result<Option<std::fs::File>, ActualError> {
    wait_for_lock(dir, bound, PROGRESS_EVERY, err)
}

fn wait_for_lock(
    dir: &Path,
    bound: Duration,
    every: Duration,
    err: &mut dyn Write,
) -> Result<Option<std::fs::File>, ActualError> {
    let Ok(file) = std::fs::create_dir_all(dir).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(LOCK_FILENAME))
    }) else {
        return Ok(None);
    };
    // Wait only while another process holds the lock. A filesystem that
    // can't lock at all means going on without it, as before the wait had a
    // bound.
    let taken = |file: &std::fs::File| match file.try_lock() {
        Ok(()) => Some(true),
        Err(std::fs::TryLockError::WouldBlock) => Some(false),
        Err(std::fs::TryLockError::Error(_)) => None,
    };
    match taken(&file) {
        Some(true) => return Ok(Some(file)),
        None => return Ok(None),
        Some(false) => {}
    }
    let _ = writeln!(
        err,
        "Waiting for a background actual update to finish: it is {}.",
        current_step(dir)
    );
    let started = std::time::Instant::now();
    let mut next_report = every;
    loop {
        std::thread::sleep(Duration::from_millis(100).min(bound));
        match taken(&file) {
            Some(true) => return Ok(Some(file)),
            None => return Ok(None),
            Some(false) => {}
        }
        let waited = started.elapsed();
        if waited >= bound {
            return Err(ActualError::PluginUpdate {
                message: format!(
                    "Gave up after waiting {} for a background actual update, which is still {}.",
                    crate::child_limit::shown_elapsed(waited),
                    current_step(dir)
                ),
                hint: Some(format!(
                    "Run actual plugin update again once it finishes, or wait longer with --wait <SECONDS>. To stop background updates from starting, set {}=1 where your coding agent starts.",
                    update_check::OPT_OUT_ENV
                )),
                code: 1,
            });
        }
        if waited >= next_report {
            let _ = writeln!(
                err,
                "Still waiting after {}: the background update is {}.",
                crate::child_limit::shown_elapsed(waited),
                current_step(dir)
            );
            next_report += every;
        }
    }
}

/// Record what the run holding the lock is doing now, for a waiting command
/// to show. Best effort: a status that can't be written leaves the waiting
/// command saying less.
pub(crate) fn doing(dir: &Path, step: &str) {
    let _ = crate::config::paths::write_secure(&dir.join(STATUS_FILENAME), step.as_bytes());
}

/// What the run holding the lock last said it is doing.
fn current_step(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(STATUS_FILENAME))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| UNKNOWN_STEP.to_string())
}

/// The status of a run that holds the lock: written when it starts, removed
/// when it ends, so a later wait never shows a finished run's step.
pub(crate) struct Doing(PathBuf);

impl Doing {
    pub(crate) fn start(dir: &Path, step: &str) -> Self {
        doing(dir, step);
        Self(dir.to_path_buf())
    }
}

impl Drop for Doing {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.join(STATUS_FILENAME));
    }
}

/// True once this run has recorded `stamp` at `now`. False when it was
/// recorded within a day of `now`, or can't be written. Called under the
/// lock.
fn claim(dir: &Path, stamp: &str, now: DateTime<Utc>) -> bool {
    !update_check::within_a_day(stamped(dir, stamp), now)
        && crate::config::paths::write_secure(&dir.join(stamp), now.to_rfc3339().as_bytes()).is_ok()
}

/// When `stamp` was last recorded.
fn stamped(dir: &Path, stamp: &str) -> Option<DateTime<Utc>> {
    std::fs::read_to_string(dir.join(stamp))
        .ok()
        .and_then(|text| DateTime::parse_from_rfc3339(text.trim()).ok())
        .map(|at| at.with_timezone(&Utc))
}

/// After Codex's plugin step: keep the hooks declared for the installed
/// plugin, or remove them once Codex no longer has it or has it turned off.
pub(crate) fn codex_step(
    dir: &Path,
    codex_home: Option<&Path>,
    before: &Installed,
    after: &Installed,
    err: &mut dyn Write,
) {
    let Some(home) = codex_home else {
        return;
    };
    let result = match after {
        Installed::No => remove_codex_hooks(home),
        Installed::Yes(version) => {
            let old = before.version().filter(|old| old != version);
            codex_hooks(dir, home, version, old, SystemTime::now())
        }
        Installed::Unknown => Ok(()),
    };
    if let Err(why) = result {
        let _ = writeln!(err, "Couldn't set up the Actual hooks for Codex: {why}");
    }
}

/// The text that marks a hook command as actual's, wherever the config
/// directory is.
fn owned_suffix() -> String {
    format!("/{COPIES}/{CURRENT}")
}

/// Codex no longer has the plugin, or has it turned off: actual's entries
/// go. The copy stays, unused, for any thread still running its scripts.
fn remove_codex_hooks(codex_home: &Path) -> Result<(), String> {
    reconcile(&codex_home.join("hooks.json"), &Map::new())
}

/// Copy the installed Codex plugin `version` and point `current` at the
/// copy. When the plugin was just upgraded from `old`, whose hooks a running
/// thread may still call, fill Codex's removed directory for `old` with the
/// new copy ([`bridge`]). Then declare the copy's hooks in `hooks.json`, or remove
/// actual's entries there while the installed plugin declares its own, so no
/// hook runs twice.
fn codex_hooks(
    dir: &Path,
    codex_home: &Path,
    version: &str,
    old: Option<&str>,
    now: SystemTime,
) -> Result<(), String> {
    for v in std::iter::once(version).chain(old) {
        if semver::Version::parse(v).is_err() {
            return Err(format!("Codex reports plugin version {v:?}."));
        }
    }
    let cache = codex_home.join(CODEX_CACHE);
    let installed = cache.join(version);
    if !installed.join(".codex-plugin").is_dir() {
        return Err(format!("{} isn't there.", installed.display()));
    }
    let copies = dir.join(COPIES);
    let copy = install_copy(&installed, &copies, version, now).map_err(|e| e.to_string())?;
    let current = copies.join(CURRENT);
    if let Some(old) = old {
        let gone = cache.join(old);
        if std::fs::symlink_metadata(&gone).is_err() {
            let _ = bridge(&copy, &gone);
        }
    }
    // Under the home directory, never a shared one such as /tmp, where
    // another user could put scripts the hooks would run.
    let home = dirs::home_dir().unwrap_or_default();
    let marker = current
        .to_str()
        .filter(|path| !path.contains(['"', '`', '$', '\\']))
        .filter(|_| home.is_absolute() && current.starts_with(&home))
        .ok_or_else(|| format!("{} can't be written in a hook command: it must be under your home directory, with no quotes, $, ` or \\.", current.display()))?;
    let wanted = if declares_hooks(&installed) {
        Map::new()
    } else {
        template(&copy, marker)?
    };
    reconcile(&codex_home.join("hooks.json"), &wanted)
}

/// Fill Codex's removed directory `gone` with a copy of `copy`, marked as
/// actual's, so a thread still running the old plugin's hooks finds its
/// scripts there. A real directory, since Codex's app server refuses a
/// plugin root that is a symlink.
fn bridge(copy: &Path, gone: &Path) -> std::io::Result<()> {
    let mut staging = gone.as_os_str().to_owned();
    staging.push(format!(".tmp-{}", std::process::id()));
    let staging = PathBuf::from(staging);
    let _ = std::fs::remove_dir_all(&staging);
    copy_tree(copy, &staging)?;
    std::fs::write(staging.join(BRIDGE_MARK), "")?;
    std::fs::rename(&staging, gone)
}

/// Copy `from` to `copies/<version>` unless that is there, then swap the
/// `current` symlink to it, mark the copy it replaces as retired now, and
/// remove copies and leftovers untouched for more than [`KEEP`]. Returns the
/// copy.
fn install_copy(
    from: &Path,
    copies: &Path,
    version: &str,
    now: SystemTime,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(copies)?;
    let copy = copies.join(version);
    let pid = std::process::id();
    if !copy.join(".codex-plugin/plugin.json").is_file() {
        let staging = copies.join(format!("{version}.tmp-{pid}"));
        let _ = std::fs::remove_dir_all(&staging);
        copy_tree(from, &staging)?;
        if !staging.join(".codex-plugin/plugin.json").is_file() {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(std::io::Error::other(format!(
                "{} has no .codex-plugin/plugin.json.",
                from.display()
            )));
        }
        let _ = std::fs::remove_dir_all(&copy);
        std::fs::rename(&staging, &copy)?;
    }
    let current = copies.join(CURRENT);
    let previous = std::fs::read_link(&current).ok();
    if previous.as_deref() != Some(Path::new(version)) {
        let link = copies.join(format!("{CURRENT}.tmp-{pid}"));
        let _ = std::fs::remove_file(&link);
        symlink(Path::new(version), &link)?;
        std::fs::rename(&link, &current)?;
        if let Some(previous) = previous {
            let _ = std::fs::File::open(copies.join(previous)).and_then(|f| f.set_modified(now));
        }
    }
    for entry in std::fs::read_dir(copies)?.flatten() {
        let name = entry.file_name();
        let retired = std::fs::symlink_metadata(entry.path())
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > KEEP);
        if retired && name != CURRENT && name != version {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    Ok(copy)
}

/// Copy a directory tree, leaving out `.git`.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if entry.file_name() == ".git" {
            continue;
        } else if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_symlink() {
            symlink(&std::fs::read_link(&source)?, &target)?;
        } else {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(ErrorKind::Unsupported))
}

/// Whether the installed plugin declares hooks of its own, as Codex reads
/// them: the file its manifest's `hooks` names, hooks given there inline, or,
/// with no `hooks` at all, `hooks/hooks.json`. A manifest or hooks file that
/// can't be read counts as declaring them, so actual's entries never run
/// beside the plugin's.
fn declares_hooks(plugin: &Path) -> bool {
    let read = |path: PathBuf| -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    };
    let Some(manifest) = read(plugin.join(".codex-plugin/plugin.json")) else {
        return true;
    };
    let declared = match manifest.get("hooks") {
        Some(Value::String(file)) => plugin.join(file),
        None => plugin.join("hooks/hooks.json"),
        // Hooks given inline, in whatever shape.
        Some(_) => return true,
    };
    if !declared.is_file() {
        return false;
    }
    read(declared)
        .and_then(|hooks| hooks.get("hooks")?.as_object().cloned())
        .is_none_or(|events| {
            events
                .values()
                .any(|groups| groups.as_array().is_none_or(|g| !g.is_empty()))
        })
}

/// The copy's hooks, with [`PLACEHOLDER`] replaced by `marker`, the absolute
/// path of `codex-plugin/current`. Every hook must run through it, which is
/// how actual finds its own entries again, and no command may still name the
/// placeholder's variable, which the shell would expand to nothing.
fn template(copy: &Path, marker: &str) -> Result<Map<String, Value>, String> {
    let path = copy.join(TEMPLATE);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("couldn't read {}: {e}", path.display()))?;
    let events = serde_json::from_str::<Value>(&text.replace(PLACEHOLDER, marker))
        .ok()
        .and_then(|value| value.get("hooks")?.as_object().cloned())
        .ok_or_else(|| format!("{} isn't a hooks file.", path.display()))?;
    let invalid = events.values().any(|groups| {
        groups.as_array().is_none_or(|groups| {
            !groups.iter().all(is_ours)
                || commands(groups).any(|command| {
                    !command.contains(marker) || command.contains("ACTUAL_CODEX_PLUGIN")
                })
        })
    });
    if invalid {
        return Err(format!(
            "{} has a hook that doesn't run through {marker}, so none was written.",
            path.display()
        ));
    }
    Ok(events)
}

/// Each hook command in `groups`.
fn commands(groups: &[Value]) -> impl Iterator<Item = &str> {
    groups
        .iter()
        .filter_map(|group| group.get("hooks")?.as_array())
        .flatten()
        .map(|hook| hook.get("command").and_then(Value::as_str).unwrap_or(""))
}

/// Whether a group is actual's: it has hooks, and each runs a script
/// through a `codex-plugin/current` directory.
fn is_ours(group: &Value) -> bool {
    let suffix = owned_suffix();
    let group = std::slice::from_ref(group);
    commands(group).next().is_some() && commands(group).all(|command| command.contains(&suffix))
}

/// Make actual's groups in `hooks.json` at `path` what `wanted` lists, and
/// write the file only when that changes it. Codex keys its trust in a hook
/// by its position, so the user's groups never move: actual's are replaced
/// where they are, extra ones go after the user's, and only removing one of
/// actual's moves the groups after it.
fn reconcile(path: &Path, wanted: &Map<String, Value>) -> Result<(), String> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut root = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| format!("{} isn't valid JSON, so it was left alone.", path.display()))?,
        Err(e) if e.kind() == ErrorKind::NotFound => Value::Object(Map::new()),
        Err(e) => return Err(format!("couldn't read {}: {e}", path.display())),
    };
    let before = root
        .get("hooks")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut events = before
        .as_object()
        .cloned()
        .ok_or_else(|| format!("{}'s hooks aren't an object.", path.display()))?;
    let names: Vec<String> = events
        .keys()
        .chain(wanted.keys().filter(|name| !events.contains_key(*name)))
        .cloned()
        .collect();
    for name in names {
        let groups = match events.get(&name) {
            None => Vec::new(),
            Some(Value::Array(groups)) => groups.clone(),
            Some(_) => return Err(format!("{}'s {name} isn't a list.", path.display())),
        };
        let mut want = wanted
            .get(&name)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter();
        let mut merged: Vec<Value> = groups
            .into_iter()
            .filter_map(|group| {
                if is_ours(&group) {
                    want.next()
                } else {
                    Some(group)
                }
            })
            .collect();
        merged.extend(want);
        if merged.is_empty() {
            events.remove(&name);
        } else {
            events.insert(name, Value::Array(merged));
        }
    }
    let events = Value::Object(events);
    if events == before {
        return Ok(());
    }
    root["hooks"] = events;
    write_json(&path, &root).map_err(|e| format!("couldn't write {}: {e}", path.display()))
}

/// Replace `path` with `value` in one rename, keeping the file's permissions.
fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    file.write_all(text.as_bytes())?;
    if let Ok(meta) = std::fs::metadata(path) {
        file.as_file().set_permissions(meta.permissions())?;
    }
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testutil::{write_executable_script, EnvGuard, ENV_MUTEX};
    use serde_json::json;
    use tempfile::{tempdir, TempDir};

    #[test]
    fn a_free_lock_is_taken_at_once_and_says_nothing() {
        let dir = tempdir().unwrap();
        let mut err = Vec::new();
        let lock = wait_for_lock(dir.path(), Duration::from_secs(5), PROGRESS_EVERY, &mut err);
        assert!(lock.unwrap().is_some());
        assert!(err.is_empty());
    }

    #[test]
    fn a_wait_for_the_lock_gives_up_at_its_bound_and_says_what_holds_it() {
        let dir = tempdir().unwrap();
        let _held = try_lock(&dir.path().join(LOCK_FILENAME)).unwrap();
        let _doing = Doing::start(dir.path(), "running brew update to upgrade actual to 9.9.9");
        let mut err = Vec::new();

        let started = std::time::Instant::now();
        let e = wait_for_lock(
            dir.path(),
            Duration::from_millis(1500),
            Duration::from_millis(500),
            &mut err,
        )
        .unwrap_err();

        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(1500), "{waited:?}");
        assert!(waited < Duration::from_secs(10), "{waited:?}");
        assert_eq!(e.exit_code(), 1);
        assert_eq!(
            e.to_string(),
            "Gave up after waiting 1s for a background actual update, which is still running brew update to upgrade actual to 9.9.9."
        );
        let hint = e.hint().unwrap();
        assert!(hint.contains("--wait <SECONDS>"), "{hint}");
        assert!(hint.contains("ACTUAL_NO_UPDATE_CHECK=1"), "{hint}");
        let err = String::from_utf8(err).unwrap();
        let mut lines = err.lines();
        assert_eq!(
            lines.next(),
            Some("Waiting for a background actual update to finish: it is running brew update to upgrade actual to 9.9.9.")
        );
        let progress: Vec<&str> = lines.collect();
        assert!(progress.len() >= 2, "{err}");
        assert!(progress.iter().all(|line| line.starts_with("Still waiting after ")
            && line.ends_with(": the background update is running brew update to upgrade actual to 9.9.9.")), "{err}");
    }

    #[test]
    fn a_wait_ends_when_the_holder_finishes_and_its_status_goes_with_it() {
        let dir = tempdir().unwrap();
        let held = try_lock(&dir.path().join(LOCK_FILENAME)).unwrap();
        let doing = Doing::start(dir.path(), "declaring the Actual hooks in Codex");
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(doing);
            drop(held);
        });
        let mut err = Vec::new();

        let lock = wait_for_lock(
            dir.path(),
            Duration::from_secs(20),
            PROGRESS_EVERY,
            &mut err,
        );

        holder.join().unwrap();
        assert!(lock.unwrap().is_some());
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "Waiting for a background actual update to finish: it is declaring the Actual hooks in Codex.\n"
        );
        assert!(!dir.path().join(STATUS_FILENAME).exists());
        // A holder that never said what it does is still named.
        assert_eq!(current_step(dir.path()), UNKNOWN_STEP);
    }

    /// A home directory with the config directory, `CODEX_HOME`, a bin
    /// directory for fake agents, and Codex's cache of plugin versions.
    /// `HOME` is restored before the lock is released, since a tuple drops
    /// its first element first.
    struct Machine {
        home: TempDir,
        _env: (EnvGuard, std::sync::MutexGuard<'static, ()>),
    }

    impl Machine {
        fn new() -> Self {
            let lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
            let home = tempdir().unwrap();
            let guard = EnvGuard::set("HOME", home.path().to_str().unwrap());
            for dir in ["config", "codex", "bin"] {
                std::fs::create_dir_all(home.path().join(dir)).unwrap();
            }
            Machine {
                home,
                _env: (guard, lock),
            }
        }
        fn dir(&self) -> PathBuf {
            self.home.path().join("config")
        }
        fn codex(&self) -> PathBuf {
            self.home.path().join("codex")
        }
        fn bin(&self) -> PathBuf {
            self.home.path().join("bin")
        }
        fn marker(&self) -> String {
            self.dir()
                .join("codex-plugin/current")
                .display()
                .to_string()
        }
        fn hooks(&self) -> Value {
            serde_json::from_str(&std::fs::read_to_string(self.codex().join("hooks.json")).unwrap())
                .unwrap()
        }

        /// Put plugin `version` in Codex's cache: bundling hooks, or with the
        /// template, whose Stop hook times out after `timeout`.
        fn plugin(&self, version: &str, bundled: bool, timeout: u64) -> PathBuf {
            let dir = self.codex().join(CODEX_CACHE).join(version);
            std::fs::create_dir_all(dir.join(".codex-plugin")).unwrap();
            std::fs::create_dir_all(dir.join("hooks")).unwrap();
            std::fs::create_dir_all(dir.join(".git")).unwrap();
            std::fs::write(dir.join(".git/HEAD"), "ref").unwrap();
            let manifest = json!({"name": "actual-cli", "version": version, "hooks": "./hooks/codex-hooks.json"});
            std::fs::write(dir.join(".codex-plugin/plugin.json"), manifest.to_string()).unwrap();
            let bundled_hooks = if bundled {
                json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "x"}]}]}})
            } else {
                json!({"hooks": {}})
            };
            std::fs::write(
                dir.join("hooks/codex-hooks.json"),
                bundled_hooks.to_string(),
            )
            .unwrap();
            std::fs::write(dir.join("hooks/preflight.sh"), "#!/bin/sh\n").unwrap();
            std::os::unix::fs::symlink("preflight.sh", dir.join("hooks/start.sh")).unwrap();
            std::fs::write(dir.join(TEMPLATE), template_text(timeout)).unwrap();
            dir
        }
    }

    fn template_text(timeout: u64) -> String {
        json!({"hooks": {
            "SessionStart": [{"matcher": "startup", "hooks": [
                {"type": "command", "command": format!("ACTUAL_HOOK_HOST=codex \"{PLACEHOLDER}\"/hooks/preflight.sh"), "timeout": 30}]}],
            "Stop": [{"hooks": [
                {"type": "command", "command": format!("ACTUAL_HOOK_HOST=codex \"{PLACEHOLDER}\"/hooks/plan-gate.sh"), "timeout": timeout}]}]
        }})
        .to_string()
    }

    fn user_group(name: &str) -> Value {
        json!({"hooks": [{"type": "command", "command": format!("/usr/local/bin/{name}")}]})
    }

    fn ours(marker: &str, script: &str, timeout: u64) -> Value {
        json!({"hooks": [{"type": "command", "command": format!("ACTUAL_HOOK_HOST=codex \"{marker}\"/hooks/{script}"), "timeout": timeout}]})
    }

    fn set_up(m: &Machine, version: &str, old: Option<&str>) -> Result<(), String> {
        codex_hooks(&m.dir(), &m.codex(), version, old, SystemTime::now())
    }

    #[test]
    fn declares_the_template_once_and_leaves_an_unchanged_file_alone() {
        let m = Machine::new();
        m.plugin("1.15.0", false, 200);
        set_up(&m, "1.15.0", None).unwrap();

        let marker = m.marker();
        assert_eq!(
            m.hooks()["hooks"]["Stop"],
            json!([ours(&marker, "plan-gate.sh", 200)])
        );
        assert_eq!(
            m.hooks()["hooks"]["SessionStart"][0]["matcher"],
            json!("startup")
        );
        let copy = m.dir().join("codex-plugin/1.15.0");
        assert!(copy.join("hooks/preflight.sh").is_file());
        assert!(!copy.join(".git").exists());
        assert_eq!(
            std::fs::read_link(copy.join("hooks/start.sh")).unwrap(),
            Path::new("preflight.sh")
        );
        assert_eq!(
            std::fs::read_link(m.dir().join("codex-plugin/current")).unwrap(),
            Path::new("1.15.0")
        );

        // A second run writes nothing: the file is the same inode, untouched.
        use std::os::unix::fs::MetadataExt;
        let path = m.codex().join("hooks.json");
        let before = std::fs::metadata(&path).unwrap();
        set_up(&m, "1.15.0", None).unwrap();
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (before.ino(), before.mtime_nsec()),
            (after.ino(), after.mtime_nsec())
        );
    }

    #[test]
    fn a_changed_hook_is_replaced_where_it_is_and_the_users_hooks_never_move() {
        let m = Machine::new();
        let marker = m.marker();
        let file = json!({"other": true, "hooks": {
            "Stop": [user_group("first"), ours(&marker, "plan-gate.sh", 200), user_group("guard")],
            "PreToolUse": [ours(&marker, "gone.sh", 3), user_group("mine")],
            // A group the user added one of their own hooks to is theirs.
            "PostToolUse": [{"hooks": [
                {"type": "command", "command": format!("\"{marker}\"/hooks/brief.sh")},
                {"type": "command", "command": "/usr/local/bin/mine"}]}]
        }});
        std::fs::write(m.codex().join("hooks.json"), file.to_string()).unwrap();
        m.plugin("1.15.0", false, 250);

        set_up(&m, "1.15.0", None).unwrap();

        let hooks = m.hooks();
        assert_eq!(hooks["other"], json!(true));
        assert_eq!(
            hooks["hooks"]["Stop"],
            json!([
                user_group("first"),
                ours(&marker, "plan-gate.sh", 250),
                user_group("guard")
            ])
        );
        // Removing one of actual's is the one change that moves a later group.
        assert_eq!(hooks["hooks"]["PreToolUse"], json!([user_group("mine")]));
        assert_eq!(hooks["hooks"]["PostToolUse"], file["hooks"]["PostToolUse"]);
        assert_eq!(hooks["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn entries_from_another_config_directory_are_replaced_not_doubled() {
        let m = Machine::new();
        let elsewhere = m.home.path().join("old/codex-plugin/current");
        let file = json!({"hooks": {"Stop": [ours(&elsewhere.display().to_string(), "plan-gate.sh", 200)]}});
        std::fs::write(m.codex().join("hooks.json"), file.to_string()).unwrap();
        m.plugin("1.15.0", false, 200);
        set_up(&m, "1.15.0", None).unwrap();
        assert_eq!(
            m.hooks()["hooks"]["Stop"],
            json!([ours(&m.marker(), "plan-gate.sh", 200)])
        );
    }

    #[test]
    fn a_plugin_that_declares_its_own_hooks_gets_none_from_actual() {
        let m = Machine::new();
        let marker = m.marker();
        let file =
            json!({"hooks": {"Stop": [ours(&marker, "plan-gate.sh", 200), user_group("guard")]}});
        std::fs::write(m.codex().join("hooks.json"), file.to_string()).unwrap();
        let plugin = m.plugin("1.14.1", true, 200);
        set_up(&m, "1.14.1", None).unwrap();
        assert_eq!(m.hooks()["hooks"], json!({"Stop": [user_group("guard")]}));

        // An unreadable manifest counts as declaring them; a hooks file
        // that isn't there, or declares none, doesn't.
        assert!(declares_hooks(&m.home.path().join("nowhere")));
        std::fs::write(
            plugin.join("hooks/codex-hooks.json"),
            r#"{"hooks":{"Stop":[]}}"#,
        )
        .unwrap();
        assert!(!declares_hooks(&plugin));
        std::fs::remove_file(plugin.join("hooks/codex-hooks.json")).unwrap();
        assert!(!declares_hooks(&plugin));
        // With no `hooks` in the manifest, Codex reads hooks/hooks.json.
        let manifest = plugin.join(".codex-plugin/plugin.json");
        std::fs::write(&manifest, r#"{"name":"actual-cli","version":"1.14.1"}"#).unwrap();
        assert!(!declares_hooks(&plugin));
        std::fs::write(
            plugin.join("hooks/hooks.json"),
            r#"{"hooks":{"Stop":[{"hooks":[]}]}}"#,
        )
        .unwrap();
        assert!(declares_hooks(&plugin));
        std::fs::write(&manifest, r#"{"hooks":{"hooks":{}}}"#).unwrap();
        assert!(declares_hooks(&plugin), "inline hooks");
    }

    #[test]
    fn a_template_hook_that_would_not_run_through_current_writes_nothing() {
        let m = Machine::new();
        let plugin = m.plugin("1.15.0", false, 200);
        let marker = m.marker();
        let cases = [
            // The variable without its braces is left for the shell.
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"\"${ACTUAL_CODEX_PLUGIN}\"/hooks/a.sh $ACTUAL_CODEX_PLUGIN"}]}]}}"#,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/bin/wrapper"}]}]}}"#,
            r#"{"hooks":{"Stop":{}}}"#,
            r#"{"hooks":[]}"#,
        ];
        for case in cases {
            std::fs::write(plugin.join(TEMPLATE), case).unwrap();
            assert!(template(&plugin, &marker).is_err(), "{case}");
        }
        std::fs::remove_file(plugin.join(TEMPLATE)).unwrap();
        assert!(template(&plugin, &marker)
            .unwrap_err()
            .contains("couldn't read"));
        // A copy that is already there is reused, so the hooks it has decide.
        set_up(&m, "1.15.0", None).unwrap_err();
        assert!(!m.codex().join("hooks.json").exists());
    }

    #[test]
    fn hooks_json_that_isnt_codexs_shape_is_left_alone() {
        let m = Machine::new();
        let path = m.codex().join("hooks.json");
        let wanted = Map::new();
        for text in [
            "{not json",
            "[]",
            r#"{"hooks":[]}"#,
            r#"{"hooks":{"Stop":{}}}"#,
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(reconcile(&path, &wanted).is_err(), "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(reconcile(&path, &wanted)
            .unwrap_err()
            .contains("couldn't read"));
    }

    #[test]
    fn a_symlinked_hooks_json_keeps_its_link_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let m = Machine::new();
        let target = m.home.path().join("dotfiles-hooks.json");
        std::fs::write(&target, "{}").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&target, m.codex().join("hooks.json")).unwrap();
        m.plugin("1.15.0", false, 200);
        set_up(&m, "1.15.0", None).unwrap();
        assert!(std::fs::symlink_metadata(m.codex().join("hooks.json"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::read_to_string(&target)
            .unwrap()
            .contains("plan-gate.sh"));
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn an_upgrade_swaps_current_keeps_the_old_copy_a_day_and_bridges_codexs_old_directory() {
        let m = Machine::new();
        m.plugin("1.15.0", false, 200);
        set_up(&m, "1.15.0", None).unwrap();
        // Codex upgrades: the old version's directory is gone.
        m.plugin("1.16.0", false, 200);
        std::fs::remove_dir_all(m.codex().join(CODEX_CACHE).join("1.15.0")).unwrap();
        let copies = m.dir().join(COPIES);
        std::fs::create_dir(copies.join("1.9.0.tmp-1")).unwrap();
        let file = std::fs::File::open(copies.join("1.9.0.tmp-1")).unwrap();
        file.set_modified(SystemTime::now() - 2 * KEEP).unwrap();

        set_up(&m, "1.16.0", Some("1.15.0")).unwrap();

        assert_eq!(
            std::fs::read_link(copies.join(CURRENT)).unwrap(),
            Path::new("1.16.0")
        );
        assert!(copies.join("1.15.0").is_dir(), "kept for a day");
        assert!(
            !copies.join("1.9.0.tmp-1").exists(),
            "a stale leftover goes"
        );
        // Codex's old directory holds the new copy as a real directory, which
        // Codex's app server accepts as a plugin root where it refuses a
        // symlink, and it never counts as an installed version.
        let bridge = m.codex().join(CODEX_CACHE).join("1.15.0");
        assert!(!std::fs::symlink_metadata(&bridge)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(bridge.join("hooks/preflight.sh").is_file());
        assert_eq!(
            std::fs::read_to_string(bridge.join(".codex-plugin/plugin.json")).unwrap(),
            std::fs::read_to_string(copies.join("1.16.0/.codex-plugin/plugin.json")).unwrap()
        );
        // An old version Codex kept isn't touched.
        m.plugin("1.17.0", false, 200);
        set_up(&m, "1.17.0", Some("1.16.0")).unwrap();
        assert!(!m
            .codex()
            .join(CODEX_CACHE)
            .join("1.16.0")
            .join(BRIDGE_MARK)
            .exists());
        // Once Codex removes the plugin, the bridge left in its cache doesn't
        // count as installed, so the next run removes actual's entries.
        for v in ["1.16.0", "1.17.0"] {
            std::fs::remove_dir_all(m.codex().join(CODEX_CACHE).join(v)).unwrap();
        }
        assert_eq!(cached_codex_plugin(&m.codex()), Installed::No);
        // A version cached under the plugin's ids from before its 2.0.0
        // rename isn't this plugin's.
        std::fs::create_dir_all(
            m.codex()
                .join("plugins/cache/actual-cli-skills/actual-cli/1.17.0"),
        )
        .unwrap();
        assert_eq!(cached_codex_plugin(&m.codex()), Installed::No);

        // More than a day later, the retired copy goes.
        install_copy(
            &m.codex().join(CODEX_CACHE).join("1.16.0"),
            &copies,
            "1.16.0",
            SystemTime::now() + 2 * KEEP,
        )
        .unwrap();
        assert!(!copies.join("1.15.0").exists());
        assert!(copies.join("1.16.0").is_dir());
    }

    #[test]
    fn refuses_odd_versions_missing_plugins_and_shared_directories() {
        let m = Machine::new();
        assert!(set_up(&m, "../1", None).unwrap_err().contains("version"));
        assert!(set_up(&m, "1.0.0", Some("x"))
            .unwrap_err()
            .contains("version"));
        assert!(set_up(&m, "1.0.0", None)
            .unwrap_err()
            .contains("isn't there"));
        // A plugin directory without a manifest isn't copied over current.
        let broken = m.home.path().join("broken");
        std::fs::create_dir(&broken).unwrap();
        assert!(install_copy(&broken, &m.dir().join(COPIES), "2.0.0", SystemTime::now()).is_err());
        assert!(!m.dir().join(COPIES).join("2.0.0").exists());
        // Copies outside the home directory are never written into a hook.
        m.plugin("1.15.0", false, 200);
        let shared = tempdir().unwrap();
        let err =
            codex_hooks(shared.path(), &m.codex(), "1.15.0", None, SystemTime::now()).unwrap_err();
        assert!(err.contains("home directory"), "{err}");
        assert!(!m.codex().join("hooks.json").exists());
    }

    /// A fake agent: `plugin list --json` answers from `<name>.list`; an
    /// update step logs itself, then installs `<name>.next`, and for Codex
    /// replaces the old cached version with the new one, as Codex does.
    fn agent(m: &Machine, name: &str, installed: &str, next: Option<&str>) {
        let bin = m.bin();
        std::fs::write(bin.join(format!("{name}.list")), installed).unwrap();
        if let Some(next) = next {
            std::fs::write(bin.join(format!("{name}.next")), next).unwrap();
        }
        let script = format!(
            r#"#!/bin/sh
[ "$1" = __ready ] && exit 0
d="{bin}"
case "$*" in
  "plugin list --json") /bin/cat "$d/{name}.list"; exit 0 ;;
  "plugin marketplace list --json") exit 0 ;;
esac
echo "$*" >> "$d/{name}.log"
[ -f "$d/fail" ] && exit 3
[ -f "$d/{name}.next" ] && /bin/mv "$d/{name}.next" "$d/{name}.list" && [ -f "$d/{name}.swap" ] && /bin/sh "$d/{name}.swap"
exit 0
"#,
            bin = bin.display()
        );
        write_executable_script(&bin.join(name), script.as_bytes());
        let _ = (0..250).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            std::process::Command::new(bin.join(name))
                .arg("__ready")
                .status()
                .is_ok()
        });
    }

    fn log(m: &Machine, name: &str) -> Vec<String> {
        std::fs::read_to_string(m.bin().join(format!("{name}.log")))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn codex_list(version: &str) -> String {
        format!(r#"{{"installed":[{{"pluginId":"actual@actual-ai","version":"{version}"}}]}}"#)
    }

    fn claude_list(version: &str) -> String {
        format!(r#"[{{"id":"actual@actual-ai","version":"{version}"}}]"#)
    }

    static UPGRADES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn context(m: &Machine, latest: fn(&Context) -> Option<String>) -> Context {
        Context {
            dir: m.dir(),
            path: m.bin().into_os_string(),
            codex_home: Some(m.codex()),
            config: Some(Config::default()),
            in_ci: false,
            in_subprocess: false,
            root: false,
            now: Utc::now(),
            latest,
            upgrade: |_| {
                UPGRADES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(ActualError::SelfUpdateFailed {
                    message: "brew upgrade failed".into(),
                    hint: Some("Try again later.".into()),
                })
            },
        }
    }

    fn run_once(context: &Context, agent: Option<PluginAgent>) -> String {
        let mut err = Vec::new();
        run(context, agent, &mut err);
        String::from_utf8(err).unwrap()
    }

    #[test]
    fn updates_each_plugin_once_a_day_and_moves_codex_to_actuals_hooks() {
        let m = Machine::new();
        m.plugin("1.14.1", true, 200);
        agent(
            &m,
            "claude",
            &claude_list("1.14.1"),
            Some(&claude_list("1.15.0")),
        );
        agent(
            &m,
            "codex",
            &codex_list("1.14.1"),
            Some(&codex_list("1.15.0")),
        );
        // Codex's upgrade replaces the cached version with one that has no
        // hooks of its own.
        m.plugin("1.15.0", false, 200);
        let cache = m.codex().join(CODEX_CACHE);
        std::fs::write(
            m.bin().join("codex.swap"),
            format!("/bin/rm -r {}/1.14.1\n", cache.display()),
        )
        .unwrap();
        let context = context(&m, |_| None);

        let err = run_once(&context, None);

        assert!(err.contains("Claude Code from 1.14.1 to 1.15.0"), "{err}");
        assert_eq!(log(&m, "claude").len(), 2);
        assert_eq!(log(&m, "codex"), ["plugin marketplace upgrade actual-ai"]);
        assert!(m.hooks()["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(&m.marker()));
        assert!(cache.join("1.14.1").join(BRIDGE_MARK).is_file());

        // The same day: no agent is asked anything, and the hooks stay as
        // they are.
        std::fs::write(m.bin().join("codex.list"), "list was read").unwrap();
        let err = run_once(&context, Some(PluginAgent::Codex));
        assert!(err.is_empty(), "{err}");
        assert_eq!(log(&m, "codex").len(), 1);
        assert_eq!(
            std::fs::read_to_string(m.bin().join("codex.list")).unwrap(),
            "list was read"
        );

        // Once Codex removes the plugin, the next run removes the hooks,
        // still without asking Codex.
        std::fs::remove_dir_all(cache.join("1.15.0")).unwrap();
        run_once(&context, Some(PluginAgent::Codex));
        assert_eq!(m.hooks()["hooks"], json!({}));
        assert_eq!(log(&m, "codex").len(), 1);
    }

    #[test]
    fn a_failed_step_is_reported_and_the_rest_still_runs() {
        let m = Machine::new();
        agent(&m, "claude", &claude_list("1.14.1"), None);
        agent(&m, "codex", r#"{"installed":[]}"#, None);
        std::fs::write(m.bin().join("fail"), "").unwrap();
        let marker = m.marker();
        let file =
            json!({"hooks": {"Stop": [ours(&marker, "plan-gate.sh", 200), user_group("guard")]}});
        std::fs::write(m.codex().join("hooks.json"), file.to_string()).unwrap();
        std::fs::create_dir_all(m.dir().join("codex-plugin/1.15.0")).unwrap();
        let before = UPGRADES.load(std::sync::atomic::Ordering::SeqCst);
        let context = context(&m, |_| Some("999.0.0".into()));

        let err = run_once(&context, None);

        assert!(
            err.contains("brew upgrade failed\nTry again later.\n"),
            "{err}"
        );
        assert!(err.contains("claude plugin marketplace update"), "{err}");
        // Codex no longer has the plugin: actual's hooks go, the copy stays.
        assert_eq!(m.hooks()["hooks"], json!({"Stop": [user_group("guard")]}));
        assert!(m.dir().join("codex-plugin/1.15.0").exists());

        // A new actual that failed tries again later, and the
        // plugin step follows an upgrade whatever its own stamp says.
        run_once(&context, Some(PluginAgent::Claude));
        let later = Context {
            now: context.now + chrono::Duration::hours(25),
            ..context
        };
        run_once(&later, Some(PluginAgent::Claude));
        assert_eq!(
            UPGRADES.load(std::sync::atomic::Ordering::SeqCst) - before,
            2
        );
        assert_eq!(log(&m, "claude").len(), 2);
        // A failure with no hint prints just its message.
        let mut err = Vec::new();
        let failure = ActualError::PluginUpdate {
            message: "no luck".into(),
            hint: None,
            code: 1,
        };
        assert!(!report(Err(failure), &mut err));
        assert_eq!(String::from_utf8(err).unwrap(), "no luck\n");
    }

    static TRIES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// How many times `upgrade` ran in four session starts: now, 30 minutes
    /// later, 61 minutes later, and the next day.
    fn tries(upgrade: fn(&str) -> Result<(), ActualError>) -> Vec<usize> {
        let m = Machine::new();
        let start = Utc::now();
        [0, 30, 61, 24 * 60 + 70]
            .into_iter()
            .map(|minutes| {
                let before = TRIES.load(std::sync::atomic::Ordering::SeqCst);
                let session = Context {
                    now: start + chrono::Duration::minutes(minutes),
                    ..context(&m, |_| Some("999.0.0".into()))
                };
                run_once(&Context { upgrade, ..session }, Some(PluginAgent::Claude));
                TRIES.load(std::sync::atomic::Ordering::SeqCst) - before
            })
            .collect()
    }

    #[test]
    fn a_release_is_tried_once_a_day_an_hour_after_a_failure_and_again_after_a_refusal() {
        // Each `Machine` holds the environment lock, so no other test runs
        // an upgrade while `tries` counts.
        fn upgraded(latest: &str) -> Result<(), ActualError> {
            assert_eq!(latest, "999.0.0");
            TRIES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn failed(_: &str) -> Result<(), ActualError> {
            TRIES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ActualError::SelfUpdateToolFailed {
                message: "bun add -g failed".into(),
                code: 1,
            })
        }
        fn refused(_: &str) -> Result<(), ActualError> {
            TRIES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ActualError::SelfUpdateRefused {
                message: "not that copy".into(),
                hint: "Upgrade it yourself.".into(),
            })
        }
        assert_eq!(tries(upgraded), [1, 0, 0, 1]);
        assert_eq!(tries(failed), [1, 0, 1, 1]);
        assert_eq!(tries(refused), [1, 1, 1, 1]);
    }

    #[test]
    fn a_plugin_turned_off_in_codex_never_gets_its_hooks_back() {
        let m = Machine::new();
        m.plugin("1.15.0", false, 200);
        let off =
            r#"{"installed":[{"pluginId":"actual@actual-ai","version":"1.15.0","enabled":false}]}"#;
        agent(&m, "codex", off, None);
        let marker = m.marker();
        let file =
            json!({"hooks": {"Stop": [ours(&marker, "plan-gate.sh", 200), user_group("guard")]}});
        std::fs::write(m.codex().join("hooks.json"), file.to_string()).unwrap();
        let context = context(&m, |_| None);
        // The day's run asks Codex; the next ones don't, and add nothing.
        for _ in 0..3 {
            run_once(&context, Some(PluginAgent::Codex));
            assert_eq!(m.hooks()["hooks"], json!({"Stop": [user_group("guard")]}));
        }
    }

    #[test]
    fn turning_the_plugin_off_in_codex_removes_its_hooks_at_the_next_run() {
        let m = Machine::new();
        m.plugin("1.15.0", false, 200);
        agent(&m, "codex", &codex_list("1.15.0"), None);
        let context = context(&m, |_| None);
        run_once(&context, Some(PluginAgent::Codex));
        assert!(m.hooks()["hooks"]["Stop"].is_array());
        let off = "[plugins.\"actual@actual-ai\"]\nenabled = false\n";
        std::fs::write(m.codex().join("config.toml"), off).unwrap();
        // The same day, without asking Codex.
        run_once(&context, Some(PluginAgent::Codex));
        assert_eq!(m.hooks()["hooks"], json!({}));
        assert_eq!(
            log(&m, "codex").len(),
            1,
            "only the day's first run asked Codex"
        );
    }

    #[test]
    fn an_older_plugin_starts_an_update_at_most_once_a_day() {
        let m = Machine::new();
        let exe = m.bin().join("actual");
        let calls = m.bin().join("calls");
        write_executable_script(
            &exe,
            format!("#!/bin/sh\necho \"$*\" >> {}\n", calls.display()).as_bytes(),
        );
        let now = Utc::now();
        start_unless_done_today(Some(exe.clone()), Some(m.dir()), PluginAgent::Claude, now);
        let _ = (0..250).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            calls.exists()
        });
        assert!(claim(&m.dir(), &stamp(PluginAgent::Claude), now));
        start_unless_done_today(Some(exe.clone()), Some(m.dir()), PluginAgent::Claude, now);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap(),
            "update --auto --agent claude\n"
        );
        start_unless_done_today(None, Some(m.dir()), PluginAgent::Codex, now);
    }

    #[test]
    fn an_upgraded_actual_updates_the_plugin_the_same_day() {
        let m = Machine::new();
        agent(&m, "claude", &claude_list("1.14.1"), None);
        let mut context = context(&m, |_| Some("999.0.0".into()));
        context.upgrade = |_| Ok(());
        run_once(&context, Some(PluginAgent::Claude));
        // A newer release still: its own stamp lets it try once more.
        context.latest = |_| Some("999.1.0".into());
        run_once(&context, Some(PluginAgent::Claude));
        assert_eq!(log(&m, "claude").len(), 4, "the plugin step ran both times");
    }

    #[test]
    fn the_codex_step_reports_what_it_couldnt_do_and_skips_an_unreadable_list() {
        let m = Machine::new();
        let mut err = Vec::new();
        let unknown = Installed::Unknown;
        codex_step(&m.dir(), Some(&m.codex()), &unknown, &unknown, &mut err);
        codex_step(&m.dir(), None, &unknown, &Installed::No, &mut err);
        assert!(err.is_empty());
        codex_step(
            &m.dir(),
            Some(&m.codex()),
            &unknown,
            &Installed::Yes("x".into()),
            &mut err,
        );
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.starts_with("Couldn't set up the Actual hooks for Codex:"),
            "{err}"
        );
    }

    #[test]
    fn plugin_update_says_when_it_waits_for_a_background_run() {
        let m = Machine::new();
        let held = try_lock(&m.dir().join(LOCK_FILENAME)).unwrap();
        let mut err = Vec::new();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                drop(held);
            });
            assert!(lock(&m.dir(), Duration::from_secs(20), &mut err)
                .unwrap()
                .is_some());
        });
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "Waiting for a background actual update to finish: it is running an actual update.\n"
        );
        let mut quiet = Vec::new();
        assert!(lock(&m.dir(), Duration::from_secs(20), &mut quiet)
            .unwrap()
            .is_some());
        assert!(quiet.is_empty());
    }

    #[test]
    fn says_why_it_does_nothing() {
        let m = Machine::new();
        agent(&m, "claude", &claude_list("1.14.1"), None);
        let base = || context(&m, |_| None);
        let cases: [(Context, &str); 5] = [
            (
                Context {
                    in_ci: true,
                    ..base()
                },
                "under CI",
            ),
            (
                Context {
                    in_subprocess: true,
                    ..base()
                },
                "inside a command",
            ),
            (
                Context {
                    root: true,
                    ..base()
                },
                "as root",
            ),
            (
                Context {
                    config: None,
                    ..base()
                },
                "are off",
            ),
            (
                Context {
                    config: Some(Config {
                        update_check: Some(crate::config::types::UpdateCheckConfig {
                            enabled: Some(false),
                        }),
                        ..Config::default()
                    }),
                    ..base()
                },
                "are off",
            ),
        ];
        for (context, why) in cases {
            assert!(run_once(&context, None).contains(why), "{why}");
        }
        let _held = try_lock(&m.dir().join(LOCK_FILENAME)).unwrap();
        assert!(run_once(&base(), None).contains("already running"));
        assert!(log(&m, "claude").is_empty());
        std::fs::write(m.home.path().join("file"), "").unwrap();
        assert!(try_lock(&m.home.path().join("file/lock")).is_none());
    }

    #[test]
    fn budget_returns_while_the_update_carries_on() {
        let m = Machine::new();
        let exe = m.bin().join("actual");
        let gate = m.bin().join("go");
        write_executable_script(
            &exe,
            format!(
                "#!/bin/sh\necho \"$PWD $*\" > {0}/args\nwhile [ ! -f {1} ]; do sleep 0.05; done\necho done > {0}/finished\n",
                m.bin().display(),
                gate.display()
            )
            .as_bytes(),
        );
        let started = std::time::Instant::now();
        wait(
            spawn(&exe, &m.dir(), Some(PluginAgent::Codex)),
            Duration::from_millis(300),
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!m.bin().join("finished").exists());
        std::fs::write(&gate, "").unwrap();
        // A child that finishes ends the wait early.
        wait(spawn(&exe, &m.dir(), None), Duration::from_secs(10));
        assert!(started.elapsed() < Duration::from_secs(8));
        assert!(m.bin().join("finished").exists());
        let args = std::fs::read_to_string(m.bin().join("args")).unwrap();
        assert_eq!(args.trim(), format!("{} update --auto", m.dir().display()));
        wait(None, Duration::from_secs(1));
        assert!(spawn(&exe, &m.home.path().join("bin/actual/x"), None).is_none());
    }

    #[test]
    fn exec_and_the_session_start_trigger_start_nothing_in_a_test_run() {
        let m = Machine::new();
        let _config = EnvGuard::set("ACTUAL_CONFIG_DIR", m.dir().to_str().unwrap());
        let _ci = EnvGuard::set("CI", "1");
        let _codex = EnvGuard::set("CODEX_HOME", m.codex().to_str().unwrap());
        assert_eq!(codex_home(), Some(m.codex()));
        let args = |budget| UpdateArgs {
            auto: true,
            agent: None,
            budget,
        };
        exec(&args(None)).unwrap();
        // The test binary is what starts: it exits at once on the unknown flag.
        exec(&args(Some(0))).unwrap();
        let _off = EnvGuard::set(update_check::OPT_OUT_ENV, "1");
        // With update checks off, neither looks anything up.
        assert_eq!(look_up_latest(&context(&m, |_| None)), None);
        assert!(crate::cli::commands::self_update::auto("999.0.0").is_err());
        for argv in [
            vec!["actual", "rules", "brief", "--claude-session-start"],
            vec!["actual", "rules", "brief", "--codex-session-start"],
            vec!["actual", "rules", "brief", "--codex-hook"],
            vec!["actual", "adr", "refresh"],
            vec!["actual", "adr", "list"],
            vec!["actual", "rules", "ls"],
            vec!["actual", "version"],
        ] {
            use clap::Parser;
            for_older_plugins(&crate::cli::args::Cli::parse_from(argv).command);
        }
        assert!(!is_root(&m.dir()));
        {
            // Outside a test's own config directory and CI, it starts the
            // update: here the test binary, which exits on the unknown flag.
            use clap::Parser;
            let _a = EnvGuard::remove("ACTUAL_CONFIG_DIR");
            let _b = EnvGuard::remove("ACTUAL_CONFIG");
            let _c = EnvGuard::remove("CI");
            let _d = EnvGuard::remove(crate::runner::subprocess::SUBPROCESS_MARKER_ENV);
            let _e = EnvGuard::remove(crate::version_gate::PLUGIN_VERSION_ENV);
            let start = ["actual", "rules", "brief", "--codex-session-start"];
            for_older_plugins(&crate::cli::args::Cli::parse_from(start).command);
            // An older Codex plugin's refresh names its host; the day's
            // stamp then keeps it from starting anything.
            let _host = EnvGuard::set("ACTUAL_HOOK_HOST", "codex");
            assert!(claim(&m.dir(), &stamp(PluginAgent::Codex), Utc::now()));
            let refresh = ["actual", "adr", "refresh"];
            for_older_plugins(&crate::cli::args::Cli::parse_from(refresh).command);
        }
        let _none = EnvGuard::remove("CODEX_HOME");
        assert_eq!(codex_home(), Some(m.home.path().join(".codex")));
        let _bad = EnvGuard::set("ACTUAL_CONFIG_DIR", "relative");
        exec(&args(None)).unwrap();
    }
}
