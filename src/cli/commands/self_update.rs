//! `actual self-update`: replace a copy of `actual` someone downloaded by
//! hand with the latest release, once the release's signature checks out.
//!
//! Homebrew, npm, bun and pnpm keep a record of the files they install, so
//! for their global installs it runs that tool's upgrade instead, after asking the
//! person at the terminal, or at once with `--yes`; with no one there to ask
//! and no `--yes`, it prints the command. A build from source gets cargo's
//! command. It never writes where only an administrator can, never runs
//! `sudo`, and never runs under CI or inside a command `actual` started. It
//! doesn't run with update checks turned off either, unless this release is
//! below the oldest one supported.

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::cli::args::SelfUpdateArgs;
use crate::cli::ui::real_terminal::RealTerminal;
use crate::cli::ui::terminal::TerminalIO;
use crate::config::types::Config;
use crate::error::ActualError;
use crate::release_verify::{self, ReleaseKey, SIGNATURE_FILE, SUMS_FILE};
use crate::update_check::{self, Channel, Latest, CARGO_COMMAND, CURRENT_VERSION};

/// Every release's files are at `<base>/v<version>/<file>`, on the mirror the
/// manual install and Homebrew download from too.
const DOWNLOAD_BASE: &str = "https://github.com/actual-software/actual-releases/releases/download";

/// The one file in each release archive.
const BINARY: &str = "actual";

/// The npm package every Node package manager installs actual from.
const PACKAGE: &str = "@actualai/actual";

const LOCK_FILENAME: &str = "self-update.lock";
const STAGING_PREFIX: &str = ".actual-self-update-";
/// Older than any live run's scratch directory, since every download gives
/// up at its timeout well before this.
const LEFTOVER_AGE: Duration = Duration::from_secs(3600);
const SMALL_FILE_TIMEOUT: Duration = Duration::from_secs(30);
const SMALL_FILE_LIMIT: u64 = 64 * 1024;
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(600);
const ARCHIVE_LIMIT: u64 = 256 * 1024 * 1024;
/// How long one package manager command may run for `actual update --auto`,
/// such as `brew update`, before it's stopped as timed out.
const TOOL_STEP_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long the upgraded binary may take to report its version.
const VERSION_LIMIT: Duration = Duration::from_secs(30);

const REPORT_HINT: &str = "Report it at https://github.com/actual-software/actual-cli/security";

/// What `actual self-update` reads from the machine it runs on.
struct Setup<'a> {
    config: Option<Config>,
    in_ci: bool,
    in_subprocess: bool,
    /// The running binary, with symlinks resolved.
    exe: Option<PathBuf>,
    /// Whether the release workflow built it: [`update_check::RELEASE_BUILD`].
    release_build: bool,
    os: &'a str,
    arch: &'a str,
    registry_url: &'a str,
    download_base: &'a str,
    keys: &'a [ReleaseKey],
    lock_path: Option<PathBuf>,
    cache_path: Option<PathBuf>,
    progress: bool,
    /// Who owns a path: [`owner_of`], or a stand-in a test can make say root.
    owner: fn(&Path) -> std::io::Result<u32>,
    /// A person can answer a question: stdin and stderr are a terminal.
    interactive: bool,
    /// Where that question is asked.
    terminal: &'a dyn TerminalIO,
    /// The `PATH` that npm, bun and pnpm, and each command a package manager
    /// runs, are found on.
    path: OsString,
    /// `--yes`: upgrade without asking, also with no terminal to ask in.
    yes: bool,
    /// The cache says this release is below the oldest one supported, so
    /// actual refuses to run anything else until it is upgraded.
    below_minimum: bool,
    /// The latest release, when `actual update --auto` just looked it up, so
    /// it isn't asked for twice.
    latest: Option<&'a str>,
    /// How long each package manager command may run: [`TOOL_STEP_LIMIT`]
    /// for `actual update --auto`, which runs with no one watching. `None`
    /// for a person running `actual self-update`, who can stop it.
    step_limit: Option<Duration>,
}

pub fn exec(args: &SelfUpdateArgs) -> Result<(), ActualError> {
    exec_with(args.yes, None, &mut std::io::stdout())
}

/// `actual self-update --yes` for `actual update --auto`, which found
/// `latest`: never asks, shows no progress bar, and reports on stderr.
pub(crate) fn auto(latest: &str) -> Result<(), ActualError> {
    exec_with(true, Some(latest), &mut std::io::stderr())
}

/// `auto` holds the latest release `actual update --auto` found.
fn exec_with(yes: bool, auto: Option<&str>, out: &mut dyn Write) -> Result<(), ActualError> {
    let unattended = auto.is_some();
    let keys = release_verify::committed_keys().map_err(|message| failed(message, None))?;
    let terminal = RealTerminal::default();
    let registry_url = update_check::registry_url();
    let cache_path = update_check::cache_path();
    let minimum = update_check::cached_minimum(cache_path.as_deref());
    let at_terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let setup = Setup {
        config: crate::config::paths::load().ok(),
        in_ci: update_check::env_is_set("CI"),
        in_subprocess: update_check::env_is_set(crate::runner::subprocess::SUBPROCESS_MARKER_ENV),
        exe: std::env::current_exe().and_then(std::fs::canonicalize).ok(),
        release_build: update_check::RELEASE_BUILD,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        registry_url: &registry_url,
        download_base: DOWNLOAD_BASE,
        keys: &keys,
        lock_path: crate::config::paths::config_dir()
            .ok()
            .map(|dir| dir.join(LOCK_FILENAME)),
        cache_path,
        progress: !unattended && std::io::stderr().is_terminal(),
        owner: owner_of,
        interactive: !unattended && at_terminal,
        terminal: &terminal,
        path: std::env::var_os("PATH").unwrap_or_default(),
        yes,
        below_minimum: minimum.is_some_and(|m| update_check::is_newer(&m, CURRENT_VERSION)),
        latest: auto,
        step_limit: auto.map(|_| TOOL_STEP_LIMIT),
    };
    run(&setup, out, &mut std::io::stderr())
}

/// Check every precondition that needs no write, find the latest release,
/// then download, check and install it under the lock. The installed binary
/// doesn't change until the archive has passed both checks.
fn run(setup: &Setup, out: &mut dyn Write, err: &mut dyn Write) -> Result<(), ActualError> {
    check_allowed(setup)?;
    let exe = setup
        .exe
        .clone()
        .ok_or_else(|| failed("Couldn't find the path of the running actual binary.", None))?;
    if let Some(manager) = PackageManager::of(Channel::of_executable(&exe)) {
        return delegate(setup, &exe, manager, out, err);
    }
    check_release_build(setup.release_build)?;
    let archive_name = archive_for(setup.os, setup.arch).ok_or_else(|| {
        refused(
            format!(
                "There's no release build of actual for {} on {}.",
                setup.os, setup.arch
            ),
            CARGO_COMMAND,
        )
    })?;
    let Some(latest) = newer_release(setup, out)? else {
        return Ok(());
    };

    let staging = staging_dir(&exe, &latest)?;
    let user = (setup.owner)(staging.path())?;
    check_not_root(user)?;
    check_owned_by(&exe, (setup.owner)(&exe)?, user, &latest)?;
    sweep_leftovers(staging.path(), SystemTime::now());
    let before = identity(&exe)?;
    let _lock = lock(setup.lock_path.as_deref(), err)?;
    if identity(&exe)? != before {
        let replaced = format!(
            "Another actual self-update replaced {} while this one waited.",
            exe.display()
        );
        writeln!(out, "{replaced}")?;
        return Ok(());
    }

    let tag = format!("v{latest}");
    let base = format!("{}/{tag}", setup.download_base);
    writeln!(err, "Downloading actual {latest} ({archive_name})…")?;
    let sums = fetch(&base, SUMS_FILE, &latest)?;
    let signature = fetch(&base, SIGNATURE_FILE, &latest)?;
    let key = release_verify::verify_sums(
        &sums,
        &String::from_utf8_lossy(&signature),
        &tag,
        setup.keys,
    )
    .map_err(|message| failed(message, Some(REPORT_HINT.to_string())))?;
    let archive = staging.path().join(archive_name);
    download(&base, archive_name, &latest, &archive, setup.progress)?;
    release_verify::check_archive(&String::from_utf8_lossy(&sums), archive_name, &archive)
        .map_err(|message| failed(message, Some(REPORT_HINT.to_string())))?;
    let binary = unpack(&archive, staging.path())?;
    install(&binary, &exe)?;
    let updated = format!(
        "Updated actual at {} from {CURRENT_VERSION} to {latest}, signed with the {} release key.",
        exe.display(),
        key.name()
    );
    writeln!(out, "{updated}")?;
    Ok(())
}

fn refused(message: impl Into<String>, hint: impl Into<String>) -> ActualError {
    ActualError::SelfUpdateRefused {
        message: message.into(),
        hint: hint.into(),
    }
}

fn failed(message: impl Into<String>, hint: Option<String>) -> ActualError {
    ActualError::SelfUpdateFailed {
        message: message.into(),
        hint,
    }
}

/// Refuse when no person is the one asking, or update checks are off. A
/// config file that couldn't load may be the one turning them off. Below the
/// oldest supported release, turning update checks off doesn't stop it: actual
/// runs nothing else until it is upgraded.
fn check_allowed(setup: &Setup) -> Result<(), ActualError> {
    if setup.in_ci {
        return Err(refused(
            "actual self-update doesn't run under CI, and CI is set.",
            "Install a pinned release in the pipeline instead.",
        ));
    }
    if setup.in_subprocess {
        return Err(refused(
            "actual self-update doesn't run inside a command actual started itself.",
            "Run it from your own terminal.",
        ));
    }
    if setup.below_minimum {
        return Ok(());
    }
    match &setup.config {
        None => Err(refused(
            "The config file couldn't be loaded, and it may be what turns update checks off, so actual self-update won't run.",
            "Run actual config show to see the problem.",
        )),
        Some(config) if update_check::is_disabled(config) => Err(refused(
            "Update checks are turned off, so actual self-update won't run.",
            format!(
                "Unset {} and set update_check.enabled to true.",
                update_check::OPT_OUT_ENV
            ),
        )),
        Some(_) => Ok(()),
    }
}

/// A build from source, wherever it's installed, may be one made for a
/// system the release builds don't run on, such as a Linux with a glibc older
/// than theirs.
fn check_release_build(release_build: bool) -> Result<(), ActualError> {
    if release_build {
        return Ok(());
    }
    Err(refused(
        "This copy of actual was built from source, and a release build may not run on this system, so it upgrades by rebuilding.",
        CARGO_COMMAND,
    ))
}

/// The release npm has when it's newer than this one, the same lookup the
/// daily notice makes, so what gets installed is what the notice announced.
/// Otherwise says this is the latest and returns `None`.
fn newer_release(setup: &Setup, out: &mut dyn Write) -> Result<Option<String>, ActualError> {
    let latest = latest_version(setup)?;
    if update_check::is_newer(&latest, CURRENT_VERSION) {
        return Ok(Some(latest));
    }
    writeln!(out, "actual {CURRENT_VERSION} is the latest release.")?;
    Ok(None)
}

/// A package manager that keeps a record of the files it installs, so
/// `actual self-update` runs it rather than replacing its copy.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PackageManager {
    Homebrew,
    Npm,
    Bun,
    Pnpm,
}

/// The global install of a package manager that holds the running binary.
struct GlobalInstall {
    /// Where its commands run: Homebrew's and npm's prefix, bun's global
    /// directory, pnpm's global root.
    prefix: PathBuf,
    /// The directory it rewrites to upgrade actual, which this user must be
    /// able to write.
    dir: PathBuf,
    /// The `actual` it puts on `PATH`, which reports the version installed.
    linked: PathBuf,
}

impl PackageManager {
    fn of(channel: Channel) -> Option<Self> {
        match channel {
            Channel::Homebrew => Some(Self::Homebrew),
            Channel::Npm => Some(Self::Npm),
            Channel::Bun => Some(Self::Bun),
            Channel::Pnpm => Some(Self::Pnpm),
            Channel::Other => None,
        }
    }

    fn channel(self) -> Channel {
        match self {
            Self::Homebrew => Channel::Homebrew,
            Self::Npm => Channel::Npm,
            Self::Bun => Channel::Bun,
            Self::Pnpm => Channel::Pnpm,
        }
    }

    fn label(self) -> &'static str {
        self.channel().label()
    }

    /// Its own upgrade command, for a person to run.
    fn command(self) -> &'static str {
        self.channel()
            .upgrade_command()
            .expect("every package manager has an upgrade command")
    }

    /// The global install that holds `exe`, or `None` when `exe` is some
    /// other copy. Homebrew's binary is `<prefix>/Cellar/actual/<version>/
    /// bin/actual`, and npm's is under `<prefix>/lib/node_modules/@actualai`;
    /// each links `<prefix>/bin/actual` there. bun's global directory can be
    /// anywhere, so bun says where its `bin` is (`bun pm bin -g`), and its
    /// `actual` there must link into the `node_modules` holding `exe`. pnpm
    /// says where its global packages are (`pnpm root -g`), whose actual must
    /// lead to `exe` (see [`pnpm_installed`]), and where its `bin` is
    /// (`pnpm bin -g`), whose `actual` is a script rather than a link. A project's own `node_modules`, and npx's,
    /// bunx's and pnpm dlx's caches, get `None`, and so does anything that
    /// only looks like one. bun and pnpm run from the folder that holds
    /// `exe`'s `node_modules`, never a project the person happens to be in.
    fn global_install(
        self,
        exe: &Path,
        path: &OsStr,
    ) -> Result<Option<GlobalInstall>, ActualError> {
        let Some(modules) = update_check::outermost_node_modules(exe) else {
            return Ok(self.prefixed_install(exe));
        };
        let home = modules.parent().unwrap_or(modules);
        let found = match self {
            Self::Homebrew | Self::Npm => return Ok(self.prefixed_install(exe)),
            Self::Bun => {
                let linked = self.ask(&["pm", "bin", "-g"], home, path)?.join(BINARY);
                let dir = modules.join("@actualai");
                std::fs::canonicalize(&linked)
                    .is_ok_and(|real| real.starts_with(&dir))
                    .then(|| GlobalInstall {
                        prefix: home.to_path_buf(),
                        dir,
                        linked,
                    })
            }
            Self::Pnpm => {
                let root = std::fs::canonicalize(self.ask(&["root", "-g"], home, path)?).ok();
                let linked = self.ask(&["bin", "-g"], home, path)?.join(BINARY);
                root.filter(|root| pnpm_installed(root, exe) && linked.is_file())
                    .map(|root| GlobalInstall {
                        prefix: root.clone(),
                        dir: root,
                        linked,
                    })
            }
        };
        Ok(found)
    }

    /// Homebrew's and npm's global install: see [`Self::global_install`].
    fn prefixed_install(self, exe: &Path) -> Option<GlobalInstall> {
        let (prefix, dir) = match self {
            Self::Homebrew => {
                let rack = exe.ancestors().find(|dir| dir.ends_with("Cellar/actual"))?;
                (rack.parent()?.parent()?, rack.to_path_buf())
            }
            Self::Npm => {
                let modules = update_check::outermost_node_modules(exe)?;
                let lib = modules
                    .parent()
                    .filter(|dir| dir.file_name() == Some(OsStr::new("lib")))?;
                (lib.parent()?, modules.join("@actualai"))
            }
            Self::Bun | Self::Pnpm => return None,
        };
        let linked = prefix.join("bin").join(BINARY);
        std::fs::canonicalize(&linked)
            .ok()?
            .starts_with(&dir)
            .then(|| GlobalInstall {
                prefix: prefix.to_path_buf(),
                dir,
                linked,
            })
    }

    /// The directory bun or pnpm prints for `args`, run from `dir`.
    fn ask(self, args: &[&str], dir: &Path, path: &OsStr) -> Result<PathBuf, ActualError> {
        let label = self.label();
        let output = tool_output(label, args, dir, path).filter(|output| output.status.success());
        let printed = output
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .filter(|printed| !printed.is_empty());
        printed.map(PathBuf::from).ok_or_else(|| {
            refused(
                format!(
                    "actual was installed with {label}, but `{label} {}` didn't run here. Upgrade it with {label} yourself:",
                    args.join(" ")
                ),
                self.command(),
            )
        })
    }

    /// The commands that upgrade `install` to `latest`, each a program and
    /// its arguments, never through a shell. Homebrew's own `brew`, so a Mac
    /// with Homebrew in both `/usr/local` and `/opt/homebrew` upgrades the one
    /// that holds this copy. npm from `PATH`, told this install's prefix, so
    /// it replaces this copy whichever node it belongs to. bun and pnpm from
    /// `PATH`, asked for a release newer than this one and no newer than
    /// `latest`: `@latest` would let a minimum release age they're set to keep
    /// (pnpm's default) pick an older release than this one, and naming the
    /// version alone would get past that age.
    fn steps(self, install: &GlobalInstall, latest: &str) -> Vec<Vec<OsString>> {
        let range = || format!("{PACKAGE}@>{CURRENT_VERSION} <={latest}").into();
        match self {
            Self::Homebrew => {
                let brew = install.prefix.join("bin").join("brew");
                vec![
                    vec![brew.clone().into(), "update".into()],
                    vec![
                        brew.into(),
                        "upgrade".into(),
                        "actual-software/actual/actual".into(),
                    ],
                ]
            }
            Self::Npm => vec![vec![
                "npm".into(),
                "install".into(),
                "-g".into(),
                "--prefix".into(),
                install.prefix.clone().into(),
                format!("{PACKAGE}@latest").into(),
            ]],
            Self::Bun => vec![vec!["bun".into(), "add".into(), "-g".into(), range()]],
            Self::Pnpm => vec![vec!["pnpm".into(), "add".into(), "-g".into(), range()]],
        }
    }

    /// What to do before saying yes, if anything.
    fn warning(self) -> Option<&'static str> {
        match self {
            Self::Homebrew => None,
            Self::Npm | Self::Bun | Self::Pnpm => Some("Close any Claude Code or Codex session that uses actual first, or its checks can fail while the upgrade runs."),
        }
    }

    /// The refusal when this user can't write `dir`, where the package
    /// manager keeps actual, such as npm's prefix under `/usr`, which only
    /// `sudo` changes.
    fn unwritable(self, dir: &Path, latest: &str) -> ActualError {
        let place = format!(
            "actual {latest} is out, but you can't write to {}",
            dir.display()
        );
        match self {
            Self::Homebrew => refused(
                format!("{place}, where Homebrew keeps it."),
                "Run actual self-update as the user who owns Homebrew.",
            ),
            Self::Npm => refused(
                format!("{place}, where npm keeps it. Have npm install into a folder you own with npm config set prefix ~/.local, put ~/.local/bin first on your PATH, then reinstall:"),
                self.command(),
            ),
            Self::Bun | Self::Pnpm => refused(
                format!(
                    "{place}, where {} keeps it. Run actual self-update as the user who installed it.",
                    self.label()
                ),
                self.command(),
            ),
        }
    }
}

/// Whether pnpm's global packages under `root` (`pnpm root -g`) hold `exe`:
/// their `@actualai/actual` leads to a platform package beside it whose
/// binary is `exe`. pnpm 9 and 10 link `<root>/@actualai/actual` into a
/// `.pnpm` folder next to `root`; from pnpm 11 each global install is a
/// folder under `root` whose `node_modules/@actualai/actual` links into pnpm's
/// store, so `exe` needn't be under `root` at all.
fn pnpm_installed(root: &Path, exe: &Path) -> bool {
    let Some(platform) = exe
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
    else {
        return false;
    };
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let installs = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join("node_modules"));
    std::iter::once(root.to_path_buf())
        .chain(installs)
        .filter_map(|modules| std::fs::canonicalize(modules.join(PACKAGE)).ok())
        .filter_map(|package| {
            std::fs::canonicalize(package.with_file_name(platform).join("bin").join(BINARY)).ok()
        })
        .any(|binary| binary == exe)
}

/// Runs `tool` with `args` in `dir`, with no input, for its output; `None`
/// when it can't run or is still running after [`TOOL_STEP_LIMIT`].
fn tool_output(
    tool: &str,
    args: &[&str],
    dir: &Path,
    path: &OsStr,
) -> Option<std::process::Output> {
    let mut command = std::process::Command::new(tool);
    command
        .args(args)
        .current_dir(dir)
        .env("PATH", path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match crate::child_limit::output_within(&mut command, TOOL_STEP_LIMIT).ok()? {
        crate::child_limit::Ended::Done(output) => Some(output),
        crate::child_limit::Ended::TimedOut => None,
    }
}

/// bun doesn't run a package's install script until it's trusted, and the
/// macOS platform package's signs the binary ad hoc. So a bun upgrade on a
/// Mac also trusts that package, named here, when bun lists it as untrusted.
fn bun_platform_package(manager: PackageManager, setup: &Setup) -> Option<String> {
    archive_for(setup.os, setup.arch)
        .filter(|_| manager == PackageManager::Bun && setup.os == "macos")
        .and_then(|archive| archive.strip_suffix(".tar.gz"))
        .map(|name| format!("@actualai/{name}"))
}

/// Trust `package` (see [`bun_platform_package`]) when bun lists it as
/// untrusted. The binary runs without it, so this never fails the upgrade.
fn trust_platform_package(
    setup: &Setup,
    install: &GlobalInstall,
    package: &str,
    err: &mut dyn Write,
) {
    let run = |args: &[&str]| tool_output("bun", args, &install.prefix, &setup.path);
    let untrusted = run(&["pm", "-g", "untrusted"])
        .is_some_and(|output| String::from_utf8_lossy(&output.stdout).contains(package));
    if untrusted
        && !run(&["pm", "-g", "trust", package]).is_some_and(|output| output.status.success())
    {
        let _ = writeln!(
            err,
            "actual is upgraded. To finish setting it up on this Mac, run: bun pm -g trust {package}"
        );
    }
}

/// Upgrade a global install with its package manager once the person at the
/// terminal agrees, or with no one there to ask, print its command. Exits
/// with the package manager's status when it fails.
fn delegate(
    setup: &Setup,
    exe: &Path,
    manager: PackageManager,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), ActualError> {
    let label = manager.label();
    if !setup.interactive && !setup.yes {
        return Err(refused(
            format!("actual self-update needs your OK before it runs {label}. Run it in your terminal, run actual self-update --yes to upgrade now, or upgrade with {label} yourself:"),
            manager.command(),
        ));
    }
    let install = manager.global_install(exe, &setup.path)?.ok_or_else(|| {
        refused(
            format!(
                "actual self-update upgrades only your global {label} install of actual, not the copy at {}.",
                exe.display()
            ),
            "Upgrade that copy with the tool that put it there.",
        )
    })?;
    let Some(latest) = newer_release(setup, out)? else {
        return Ok(());
    };
    let probe = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempfile_in(&install.dir)
        .map_err(|_| manager.unwritable(&install.dir, &latest))?;
    check_not_root((setup.owner)(probe.path())?)?;
    drop(probe);

    let steps = manager.steps(&install, &latest);
    let plan = format!(
        "actual {latest} is out (you have {CURRENT_VERSION}). To upgrade, actual self-update runs:"
    );
    writeln!(err, "{plan}")?;
    for step in &steps {
        writeln!(err, "  {}", shown(step))?;
    }
    let trust = bun_platform_package(manager, setup);
    if let Some(package) = &trust {
        writeln!(
            err,
            "  bun pm -g trust {package}   (if bun lists it as untrusted)"
        )?;
    }
    if let Some(warning) = manager.warning() {
        writeln!(err, "{warning}")?;
    }
    let before = identity(exe)?;
    if !setup.yes && !setup.terminal.confirm(&format!("Run {label} now?"))? {
        writeln!(err, "Nothing was changed.")?;
        return Err(ActualError::UserCancelled);
    }
    let _lock = lock(setup.lock_path.as_deref(), err)?;
    // npm, bun and pnpm remove the old binary before or after they write the
    // new one, so a run that waited may find no file at all: that also means
    // another run upgraded it.
    if identity(exe).ok() != Some(before) {
        let upgraded = "Another actual self-update upgraded actual while this one waited.";
        writeln!(out, "{upgraded}")?;
        return Ok(());
    }

    for step in &steps {
        let mut command = std::process::Command::new(&step[0]);
        command
            .args(&step[1..])
            .current_dir(&install.prefix)
            .env("PATH", &setup.path);
        // With no one at the terminal, its output is a report, kept off
        // stdout, which a hook or script reads.
        if !setup.interactive {
            command.stdout(std::io::stderr());
        }
        let couldnt_run = |e: std::io::Error| {
            failed(
                format!("Couldn't run {}: {e}", shown(&step[..1])),
                Some(manager.command().to_string()),
            )
        };
        let status = match setup.step_limit {
            None => command.status().map_err(couldnt_run)?,
            Some(limit) => {
                // A command waiting for `update --auto` shows this step.
                if let Some(dir) = setup.lock_path.as_deref().and_then(Path::parent) {
                    crate::cli::commands::auto_update::doing(
                        dir,
                        &format!("running {} to upgrade actual to {latest}", shown(step)),
                    );
                }
                match crate::child_limit::status_within(&mut command, limit).map_err(couldnt_run)? {
                    crate::child_limit::Ended::Done(status) => status,
                    crate::child_limit::Ended::TimedOut => {
                        return Err(ActualError::SelfUpdateToolFailed {
                            message: format!(
                                "{} took longer than {} and was stopped, so actual wasn't upgraded.",
                                shown(step),
                                crate::child_limit::shown_limit(limit)
                            ),
                            code: 1,
                        });
                    }
                }
            }
        };
        if !status.success() {
            let how = if status.code().is_some() {
                "failed"
            } else {
                "was stopped"
            };
            return Err(ActualError::SelfUpdateToolFailed {
                message: format!("{} {how}, so actual wasn't upgraded.", shown(step)),
                code: status.code().unwrap_or(1),
            });
        }
    }
    if let Some(package) = &trust {
        trust_platform_package(setup, &install, package, err);
    }

    let linked = &install.linked;
    match installed_version(linked, &setup.path) {
        Some(now) if update_check::is_newer(&now, CURRENT_VERSION) => {
            let updated = format!(
                "Updated actual at {} from {CURRENT_VERSION} to {now} with {label}.",
                linked.display()
            );
            writeln!(out, "{updated}")?;
            Ok(())
        }
        Some(now) => Err(failed(
            format!("{label} finished, but {} is still actual {now}: {label} may not offer actual {latest} yet, or it's holding actual back.", linked.display()),
            Some("Try again later.".to_string()),
        )),
        None => Err(failed(
            format!("{label} finished, but {} didn't report its version.", linked.display()),
            Some("Run actual --version to check it.".to_string()),
        )),
    }
}

/// A command as the person is shown it, as they could paste it into a shell:
/// an argument a shell would split or read differently, such as bun's and
/// pnpm's version range, is in single quotes.
fn shown(step: &[OsString]) -> String {
    step.iter()
        .map(|arg| {
            let arg = arg.to_string_lossy();
            let plain = |c: char| c.is_ascii_alphanumeric() || "@/._=:+-".contains(c);
            if arg.chars().all(plain) {
                arg.into_owned()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The version `actual --version` at `path` reports, or `None` when it
/// doesn't run or report one.
fn installed_version(path: &Path, search_path: &OsStr) -> Option<String> {
    let mut command = std::process::Command::new(path);
    command
        .arg("--version")
        .env("PATH", search_path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let crate::child_limit::Ended::Done(output) =
        crate::child_limit::output_within(&mut command, VERSION_LIMIT).ok()?
    else {
        return None;
    };
    let output = Some(output).filter(|output| output.status.success())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.split_whitespace().last()?;
    semver::Version::parse(version).ok().map(|v| v.to_string())
}

/// The release archive built for `os` and `arch`, as `std::env::consts`
/// names them.
fn archive_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("actual-darwin-arm64.tar.gz"),
        ("macos", "x86_64") => Some("actual-darwin-x64.tar.gz"),
        ("linux", "aarch64") => Some("actual-linux-arm64.tar.gz"),
        ("linux", "x86_64") => Some("actual-linux-x64.tar.gz"),
        _ => None,
    }
}

/// The latest version npm has, the same lookup the daily notice makes, so
/// the release this installs is the one the notice announced.
fn latest_version(setup: &Setup) -> Result<String, ActualError> {
    if let Some(latest) = setup.latest {
        return Ok(latest.to_string());
    }
    // Below the minimum the lookup goes out whatever the configuration says,
    // as the version gate's does.
    let latest = if setup.below_minimum {
        update_check::look_up_regardless(setup.registry_url, setup.cache_path.as_deref())
    } else {
        update_check::look_up(
            true,
            setup.config.as_ref(),
            setup.registry_url,
            setup.cache_path.as_deref(),
        )
    };
    match latest {
        Latest::Found(version) => Ok(version),
        _ => Err(failed(
            "Couldn't find the latest release: the npm registry didn't answer.",
            Some("Check your connection and try again.".to_string()),
        )),
    }
}

/// A scratch directory beside the binary, so the new one is renamed into
/// place within one filesystem. Making it is also the check that this user
/// can write there: a directory only an administrator can change, such as
/// `/usr/local/bin`, is left alone.
fn staging_dir(exe: &Path, latest: &str) -> Result<tempfile::TempDir, ActualError> {
    let dir = exe.parent().unwrap_or(exe);
    tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(dir)
        .map_err(|e| {
            refused(
                format!(
                    "actual {latest} is out, but actual self-update can't write to {} ({e}).",
                    dir.display()
                ),
                "Move actual to a directory you own, such as ~/.local/bin, and retry.",
            )
        })
}

/// Remove the scratch directories that runs killed mid-download, as by Ctrl-C,
/// left beside the binary. Each stays until it is [`LEFTOVER_AGE`] old, so a
/// run still downloading next to this one keeps its own.
fn sweep_leftovers(staging: &Path, now: SystemTime) {
    let dir = staging.parent().unwrap_or(staging);
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if is_leftover(&entry, staging, now) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn is_leftover(entry: &std::fs::DirEntry, staging: &Path, now: SystemTime) -> bool {
    let age = entry
        .metadata()
        .and_then(|meta| meta.modified())
        .map(|modified| now.duration_since(modified).unwrap_or_default());
    entry
        .file_name()
        .to_string_lossy()
        .starts_with(STAGING_PREFIX)
        && entry.path() != staging
        && entry.file_type().is_ok_and(|kind| kind.is_dir())
        && age.is_ok_and(|age| age > LEFTOVER_AGE)
}

/// A directory this process just made belongs to its effective user.
#[cfg(unix)]
fn owner_of(path: &Path) -> std::io::Result<u32> {
    let meta = std::fs::metadata(path)?;
    Ok(std::os::unix::fs::MetadataExt::uid(&meta))
}

#[cfg(not(unix))]
fn owner_of(_path: &Path) -> std::io::Result<u32> {
    Ok(u32::MAX)
}

/// Root can write anywhere, including where only an administrator should.
fn check_not_root(owner: u32) -> Result<(), ActualError> {
    if owner == 0 {
        return Err(refused(
            "actual self-update doesn't run as root.",
            "Run it as the user who installed actual.",
        ));
    }
    Ok(())
}

/// A binary another user owns, such as one copied into place with `sudo cp`,
/// stays theirs to replace, even in a directory this user can write.
fn check_owned_by(exe: &Path, owner: u32, user: u32, latest: &str) -> Result<(), ActualError> {
    if owner != user {
        return Err(refused(
            format!(
                "actual {latest} is out, but another user owns {}, so actual self-update leaves it alone.",
                exe.display()
            ),
            "Install your own copy in a directory you own, such as ~/.local/bin.",
        ));
    }
    Ok(())
}

/// Tells this binary apart from one another run renamed over it, since the
/// rename gives the path a new inode.
#[cfg(unix)]
fn identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn identity(path: &Path) -> std::io::Result<(u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.len(), meta.modified().ok()))
}

/// Hold the self-update lock until the returned file drops, waiting for
/// another run to finish first. The process exiting releases it too, so a
/// crash leaves nothing held.
fn lock(path: Option<&Path>, err: &mut dyn Write) -> Result<std::fs::File, ActualError> {
    let path = path.ok_or_else(|| {
        failed(
            "Couldn't find the config directory, where actual self-update keeps its lock.",
            None,
        )
    })?;
    std::fs::create_dir_all(path.parent().unwrap_or(path))?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    if file.try_lock().is_err() {
        writeln!(err, "Waiting for another actual self-update to finish…")?;
        file.lock()?;
    }
    Ok(file)
}

/// One small file from the release page, read into memory.
fn fetch(base: &str, file: &str, latest: &str) -> Result<Vec<u8>, ActualError> {
    let mut body = Vec::new();
    ::self_update::Download::from_url(format!("{base}/{file}"))
        .timeout(SMALL_FILE_TIMEOUT)
        .max_download_size(SMALL_FILE_LIMIT)
        .download_to(&mut body)
        .map_err(|e| download_error(e, file, latest))?;
    Ok(body)
}

/// The archive, streamed to `dest`, with a progress bar when `progress`.
fn download(
    base: &str,
    file: &str,
    latest: &str,
    dest: &Path,
    progress: bool,
) -> Result<(), ActualError> {
    let out = std::fs::File::create(dest)?;
    ::self_update::Download::from_url(format!("{base}/{file}"))
        .timeout(ARCHIVE_TIMEOUT)
        .max_download_size(ARCHIVE_LIMIT)
        .show_download_progress(progress)
        .download_to(out)
        .map_err(|e| download_error(e, file, latest))
}

/// A file missing from the release page means the release isn't finished:
/// someone signs it by hand once the release workflow has published the rest.
fn download_error(e: ::self_update::errors::Error, file: &str, latest: &str) -> ActualError {
    match e {
        ::self_update::errors::Error::NotFound { .. } => failed(
            format!("The release page for actual {latest} has no {file} yet, so actual self-update can't check that release."),
            Some("Try again later.".to_string()),
        ),
        other => failed(format!("Couldn't download {file} for actual {latest}: {other}"), None),
    }
}

/// Unpack the binary from the archive, already checked against its signed
/// SHA-256, and make sure what came out is a regular file.
fn unpack(archive: &Path, dir: &Path) -> Result<PathBuf, ActualError> {
    ::self_update::Extract::from_source(archive)
        .archive(::self_update::ArchiveKind::Tar(Some(
            ::self_update::Compression::Gz,
        )))
        .extract_file(dir, BINARY)
        .map_err(|e| {
            failed(
                format!("Couldn't unpack {BINARY} from the release archive: {e}"),
                None,
            )
        })?;
    let binary = dir.join(BINARY);
    if !std::fs::symlink_metadata(&binary)?.is_file() {
        return Err(failed(
            format!("The release archive's {BINARY} isn't a regular file."),
            None,
        ));
    }
    Ok(binary)
}

/// Rename the new binary over the old one, with the old one's permissions,
/// so a process starting `actual` at that moment runs one or the other and
/// never a file still being written.
fn install(new: &Path, exe: &Path) -> Result<(), ActualError> {
    std::fs::set_permissions(new, std::fs::metadata(exe)?.permissions())?;
    std::fs::File::open(new)?.sync_all()?;
    ::self_update::Move::from_source(new)
        .to_dest(exe)
        .map_err(|e| {
            failed(
                format!(
                    "Couldn't move the new binary into place at {}: {e}",
                    exe.display()
                ),
                None,
            )
        })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cli::ui::test_utils::MockTerminal;
    use crate::config::types::UpdateCheckConfig;
    use crate::release_verify::test_key::{comment, TestKey};
    use crate::testutil::{write_executable_script, EnvGuard, ENV_MUTEX};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex, MutexGuard};
    use tempfile::{tempdir, TempDir};

    /// A version newer than any this crate will be built as.
    const FUTURE: &str = "999.0.0";
    const ARCHIVE: &str = "actual-linux-x64.tar.gz";
    const NEW_BINARY: &[u8] = b"the new actual";

    /// Hold the env lock with update checks on, for any test that reaches
    /// the opt-out check. The guard restores the variable before the lock
    /// drops, since a tuple drops its first element first.
    fn quiet_env() -> (EnvGuard, MutexGuard<'static, ()>) {
        let lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        (EnvGuard::remove(update_check::OPT_OUT_ENV), lock)
    }

    /// What a release archive holds where the binary belongs.
    enum Entry {
        File(&'static [u8]),
        Link,
        Missing,
    }

    /// A gzipped tar archive like the ones the release workflow builds.
    fn archive(entry: Entry) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        match entry {
            Entry::File(content) => {
                header.set_size(content.len() as u64);
                tar.append_data(&mut header, BINARY, content).unwrap();
            }
            Entry::Link => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                tar.append_link(&mut header, BINARY, "/etc/hosts").unwrap();
            }
            Entry::Missing => {
                header.set_size(3);
                tar.append_data(&mut header, "README", &b"abc"[..]).unwrap();
            }
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    /// The files a release page serves, `None` for one it doesn't have yet.
    struct Page {
        sums: Vec<u8>,
        signature: Option<String>,
        archive: Vec<u8>,
    }

    impl Page {
        /// A release of [`FUTURE`] signed by `key`, listing `archive` under
        /// [`ARCHIVE`] beside another platform's archive.
        fn signed_by(key: &TestKey, archive: Vec<u8>) -> Self {
            let sums = format!(
                "{:x}  actual-darwin-arm64.tar.gz\n{:x}  {ARCHIVE}\n",
                Sha256::digest(b"another platform's archive"),
                Sha256::digest(&archive)
            )
            .into_bytes();
            let signature = Some(key.sign(&sums, &comment(&format!("v{FUTURE}"))));
            Self {
                sums,
                signature,
                archive,
            }
        }
    }

    struct Fixture {
        server: mockito::ServerGuard,
        install: TempDir,
        home: TempDir,
        exe: PathBuf,
        primary: TestKey,
        spare: TestKey,
        keys: Vec<ReleaseKey>,
        registry_url: String,
        download_base: String,
        /// No one there: every question goes unanswered.
        nobody: MockTerminal,
    }

    impl Fixture {
        /// A hand-downloaded `actual` in a directory its user owns.
        fn new() -> Self {
            let server = mockito::Server::new();
            let install = tempdir().unwrap();
            let exe = install.path().join(BINARY);
            std::fs::write(&exe, b"the old actual").unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
            let primary = TestKey::generate(1);
            let spare = TestKey::generate(2);
            let keys = vec![primary.release_key("primary"), spare.release_key("spare")];
            Self {
                registry_url: format!("{}/registry", server.url()),
                download_base: server.url(),
                server,
                exe: std::fs::canonicalize(exe).unwrap(),
                install,
                home: tempdir().unwrap(),
                primary,
                spare,
                keys,
                nobody: MockTerminal::new(vec![]),
            }
        }

        fn setup(&self) -> Setup<'_> {
            Setup {
                config: Some(Config::default()),
                in_ci: false,
                in_subprocess: false,
                exe: Some(self.exe.clone()),
                release_build: true,
                os: "linux",
                arch: "x86_64",
                registry_url: &self.registry_url,
                download_base: &self.download_base,
                keys: &self.keys,
                lock_path: Some(self.lock_path()),
                cache_path: Some(self.home.path().join("update-check.yaml")),
                progress: false,
                owner: owner_of,
                interactive: false,
                terminal: &self.nobody,
                path: OsString::new(),
                yes: false,
                below_minimum: false,
                latest: None,
                step_limit: None,
            }
        }

        fn lock_path(&self) -> PathBuf {
            self.home.path().join(LOCK_FILENAME)
        }

        /// npm's latest version, asked for `hits` times.
        fn latest(&mut self, version: &str, hits: usize) -> mockito::Mock {
            self.server
                .mock("GET", "/registry")
                .with_body(format!(r#"{{"latest":"{version}"}}"#))
                .expect(hits)
                .create()
        }

        /// Serve `page` as the release page of [`FUTURE`], expecting each of
        /// `SHA256SUMS`, its signature and the archive `hits` times.
        fn publish(&mut self, page: &Page, hits: [usize; 3]) -> Vec<mockito::Mock> {
            vec![
                self.serve(SUMS_FILE, Some(&page.sums), 200, hits[0]),
                self.serve(
                    SIGNATURE_FILE,
                    page.signature.as_deref().map(str::as_bytes),
                    200,
                    hits[1],
                ),
                self.serve(ARCHIVE, Some(&page.archive), 200, hits[2]),
            ]
        }

        /// One file of the release page of [`FUTURE`], a 404 when `body` is
        /// `None`.
        fn serve(
            &mut self,
            name: &str,
            body: Option<&[u8]>,
            status: usize,
            hits: usize,
        ) -> mockito::Mock {
            self.server
                .mock("GET", format!("/v{FUTURE}/{name}").as_str())
                .with_status(if body.is_some() { status } else { 404 })
                .with_body(body.unwrap_or_default())
                .expect(hits)
                .create()
        }

        /// The names in the install directory, which a finished run leaves
        /// holding only the binary.
        fn installed(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.install.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    /// One row of a default 80-column error panel, inside its border and
    /// padding. A hint that fits is never cut short or split across rows.
    const PANEL_INNER: usize = 80 - 4;

    /// Every refusal and failure the tests reach comes back through here, so
    /// each one's hint is held to one row after "Fix: ". The cargo command is
    /// the one exception: it has to name the package, and no spelling that
    /// does fits in one row.
    fn update(setup: &Setup) -> (Result<(), ActualError>, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = run(setup, &mut out, &mut err);
        if let Some(hint) = result.as_ref().err().and_then(ActualError::hint) {
            assert!(
                hint == CARGO_COMMAND || hint.len() + "Fix: ".len() <= PANEL_INNER,
                "the error panel would cut or wrap this hint: {hint}"
            );
        }
        (
            result,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn assert_all(mocks: Vec<mockito::Mock>) {
        for mock in mocks {
            mock.assert();
        }
    }

    // ---- a release that checks out ----

    #[test]
    fn replaces_a_hand_downloaded_binary_with_the_signed_release() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.latest(FUTURE, 1);
        let page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        let files = f.publish(&page, [1, 1, 1]);
        let before = identity(&f.exe).unwrap();

        let (result, out, err) = update(&f.setup());

        result.unwrap();
        assert_eq!(std::fs::read(&f.exe).unwrap(), NEW_BINARY);
        let mode = std::fs::metadata(&f.exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "the old binary's permissions");
        assert_ne!(identity(&f.exe).unwrap(), before, "renamed into place");
        assert_eq!(
            out,
            format!(
                "Updated actual at {} from {CURRENT_VERSION} to {FUTURE}, signed with the primary release key.\n",
                f.exe.display()
            )
        );
        assert_eq!(err, format!("Downloading actual {FUTURE} ({ARCHIVE})…\n"));
        assert_eq!(f.installed(), [BINARY]);
        registry.assert();
        assert_all(files);
    }

    /// A scratch directory another run left, as if it was made `hours_ago`.
    fn leftover(dir: &Path, name: &str, hours_ago: u64) -> PathBuf {
        let path = dir.join(format!("{STAGING_PREFIX}{name}"));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join(ARCHIVE), b"half an archive").unwrap();
        let then = SystemTime::now() - Duration::from_secs(hours_ago * 3600);
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(then)
            .unwrap();
        path
    }

    #[test]
    fn a_run_removes_what_an_interrupted_run_left_behind() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        f.publish(&page, [1, 1, 1]);
        let dir = f.exe.parent().unwrap().to_path_buf();
        let stale = leftover(&dir, "killed", 2);
        let recent = leftover(&dir, "running", 0);

        update(&f.setup()).0.unwrap();

        assert!(!stale.exists(), "an hour-old leftover is removed");
        assert!(recent.exists(), "a recent one may belong to a live run");
        assert_eq!(std::fs::read(&f.exe).unwrap(), NEW_BINARY);
    }

    #[test]
    fn sweep_leftovers_removes_only_old_scratch_directories_beside_the_binary() {
        let dir = tempdir().unwrap();
        let ours = leftover(dir.path(), "ours", 2);
        let old = leftover(dir.path(), "old", 2);
        let fresh = leftover(dir.path(), "fresh", 0);
        let file = dir.path().join(format!("{STAGING_PREFIX}file"));
        std::fs::write(&file, b"").unwrap();
        let unrelated = dir.path().join("other");
        std::fs::create_dir(&unrelated).unwrap();

        sweep_leftovers(&ours, SystemTime::now());

        assert!(!old.exists());
        for kept in [&ours, &fresh, &file, &unrelated] {
            assert!(kept.exists(), "{}", kept.display());
        }
        // A clock set back before the directory's time counts it as new.
        sweep_leftovers(&ours, SystemTime::UNIX_EPOCH);
        assert!(fresh.exists());
    }

    #[test]
    fn accepts_a_release_the_spare_key_signed() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let page = Page::signed_by(&f.spare, archive(Entry::File(NEW_BINARY)));
        f.publish(&page, [1, 1, 1]);

        let (result, out, _) = update(&f.setup());

        result.unwrap();
        assert!(
            out.ends_with("signed with the spare release key.\n"),
            "{out}"
        );
        assert_eq!(std::fs::read(&f.exe).unwrap(), NEW_BINARY);
    }

    #[test]
    fn concurrent_runs_leave_one_complete_binary() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        // Unasserted: how many runs download depends on how they interleave.
        f.latest(FUTURE, 4);
        let page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        f.publish(&page, [1, 1, 1]);

        let setup = f.setup();
        let outcomes: Vec<(Result<(), ActualError>, String, String)> =
            std::thread::scope(|scope| {
                let runs: Vec<_> = (0..4).map(|_| scope.spawn(|| update(&setup))).collect();
                runs.into_iter().map(|run| run.join().unwrap()).collect()
            });

        assert_eq!(std::fs::read(&f.exe).unwrap(), NEW_BINARY);
        assert_eq!(f.installed(), [BINARY]);
        for (result, out, _) in outcomes {
            assert!(result.is_ok(), "{result:?}");
            assert!(
                out.starts_with("Updated actual at ")
                    || out.starts_with("Another actual self-update replaced "),
                "{out}"
            );
        }
    }

    // ---- a release that doesn't check out ----

    /// Run against `page`, expect `message` in the error, and check the old
    /// binary is untouched and nothing is left beside it.
    fn assert_refused_release(
        f: &mut Fixture,
        page: Page,
        hits: [usize; 3],
        message: &str,
    ) -> ActualError {
        f.latest(FUTURE, 1);
        let files = f.publish(&page, hits);

        let (result, out, _) = update(&f.setup());

        let err = result.unwrap_err();
        assert!(err.to_string().contains(message), "{err}");
        assert_eq!(err.exit_code(), 1);
        assert_eq!(out, "");
        assert_eq!(std::fs::read(&f.exe).unwrap(), b"the old actual");
        assert_eq!(f.installed(), [BINARY]);
        assert_all(files);
        err
    }

    #[test]
    fn refuses_a_signature_from_a_key_it_does_not_trust() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let stranger = TestKey::generate(1);
        let page = Page::signed_by(&stranger, archive(Entry::File(NEW_BINARY)));
        let _ = assert_refused_release(
            &mut f,
            page,
            [1, 1, 0],
            "doesn't verify against the release keys",
        );
    }

    #[test]
    fn refuses_another_release_signature_replayed_for_this_one() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let mut page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        page.signature = Some(f.primary.sign(&page.sums, &comment("v0.1.0")));
        let _ = assert_refused_release(&mut f, page, [1, 1, 0], "is for another release");
    }

    #[test]
    fn refuses_an_archive_that_does_not_match_its_signed_digest() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let mut page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        page.archive = archive(Entry::File(b"something else"));
        let _ = assert_refused_release(&mut f, page, [1, 1, 1], "but SHA256SUMS lists");
    }

    #[test]
    fn refuses_an_archive_without_the_binary_or_with_a_link_in_its_place() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let page = Page::signed_by(&f.primary, archive(Entry::Missing));
        let _ = assert_refused_release(&mut f, page, [1, 1, 1], "Couldn't unpack actual");

        let mut f = Fixture::new();
        let page = Page::signed_by(&f.primary, archive(Entry::Link));
        let _ = assert_refused_release(&mut f, page, [1, 1, 1], "isn't a regular file");
    }

    #[test]
    fn waits_for_a_release_nobody_has_signed_yet() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let mut page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        page.signature = None;
        let err = assert_refused_release(&mut f, page, [1, 1, 0], "has no SHA256SUMS.minisig yet");
        assert_eq!(err.hint().as_deref(), Some("Try again later."));
    }

    #[test]
    fn reports_a_download_that_fails() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        let sums = f.serve(SUMS_FILE, Some(&page.sums), 200, 1);
        let signature = page.signature.unwrap();
        let signed = f.serve(SIGNATURE_FILE, Some(signature.as_bytes()), 200, 1);
        let broken = f.serve(ARCHIVE, Some(&page.archive), 500, 1);

        let err = update(&f.setup()).0.unwrap_err();

        assert!(
            err.to_string().starts_with(&format!(
                "Couldn't download {ARCHIVE} for actual {FUTURE}: "
            )),
            "{err}"
        );
        assert_eq!(err.hint(), None);
        assert_eq!(std::fs::read(&f.exe).unwrap(), b"the old actual");
        assert_all(vec![sums, signed, broken]);
    }

    #[test]
    fn reports_a_binary_it_cannot_move_into_place() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        f.publish(&page, [1, 1, 1]);
        // A non-empty directory where the binary should be can't be renamed over.
        let occupied = f.install.path().join("occupied");
        std::fs::create_dir(&occupied).unwrap();
        std::fs::write(occupied.join("file"), b"").unwrap();
        let mut setup = f.setup();
        setup.exe = Some(std::fs::canonicalize(&occupied).unwrap());

        let err = update(&setup).0.unwrap_err();

        assert!(
            err.to_string()
                .starts_with("Couldn't move the new binary into place at "),
            "{err}"
        );
        assert!(occupied.join("file").exists());
    }

    // ---- nothing to do ----

    #[test]
    fn stops_when_this_is_the_latest_release() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.latest(CURRENT_VERSION, 1);

        let (result, out, err) = update(&f.setup());

        result.unwrap();
        assert_eq!(
            out,
            format!("actual {CURRENT_VERSION} is the latest release.\n")
        );
        assert_eq!(err, "");
        assert_eq!(f.installed(), [BINARY]);
        registry.assert();
    }

    #[test]
    fn reports_a_registry_that_does_not_answer() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.server.mock("GET", "/registry").with_status(500).create();

        let err = update(&f.setup()).0.unwrap_err();

        assert_eq!(
            err.to_string(),
            "Couldn't find the latest release: the npm registry didn't answer."
        );
        assert_eq!(err.exit_code(), 1);
        registry.assert();
    }

    // ---- where it won't run ----

    /// Run with `change` applied and expect a refusal naming `message`,
    /// before any request.
    fn assert_refused(change: impl FnOnce(&mut Setup), message: &str) -> ActualError {
        let mut f = Fixture::new();
        let registry = f.latest(FUTURE, 0);
        let mut setup = f.setup();
        change(&mut setup);

        let err = update(&setup).0.unwrap_err();

        assert!(err.to_string().contains(message), "{err}");
        assert_eq!(err.exit_code(), 2);
        assert_eq!(std::fs::read(&f.exe).unwrap(), b"the old actual");
        registry.assert();
        err
    }

    #[test]
    fn refuses_under_ci_and_inside_its_own_subprocesses() {
        let _env = quiet_env();
        let brew = Global::new(Channel::Homebrew);
        // Never asked: each run is refused first.
        let answer: &'static MockTerminal = Box::leak(Box::new(MockTerminal::new(vec!["y"])));
        for exe in [None, Some(brew.exe.clone())] {
            let place = |s: &mut Setup| {
                if let Some(exe) = &exe {
                    s.exe = Some(exe.clone());
                }
                s.interactive = true;
                s.terminal = answer;
            };
            assert_refused(
                |s| {
                    place(s);
                    s.in_ci = true;
                },
                "doesn't run under CI",
            );
            assert_refused(
                |s| {
                    place(s);
                    s.in_subprocess = true;
                },
                "inside a command actual started",
            );
        }
        assert_eq!(brew.runs(), Vec::<String>::new());
    }

    #[test]
    fn refuses_with_update_checks_off_or_a_config_that_cannot_load() {
        let _env = quiet_env();
        let off = || Config {
            update_check: Some(UpdateCheckConfig {
                enabled: Some(false),
            }),
            ..Config::default()
        };
        let err = assert_refused(|s| s.config = Some(off()), "Update checks are turned off");
        assert!(err.hint().unwrap().contains("ACTUAL_NO_UPDATE_CHECK"));
        assert_refused(|s| s.config = None, "config file couldn't be loaded");
        let _on = EnvGuard::set(update_check::OPT_OUT_ENV, "1");
        assert_refused(|_| {}, "Update checks are turned off");
    }

    #[test]
    fn prints_the_package_manager_command_with_no_one_to_answer() {
        let _env = quiet_env();
        for (path, command) in [
            (
                "/opt/homebrew/Cellar/actual/0.9.0/bin/actual",
                "brew update && brew upgrade actual-software/actual/actual",
            ),
            (
                "/usr/local/lib/node_modules/@actualai/actual-linux-x64/bin/actual",
                "npm install -g @actualai/actual@latest",
            ),
        ] {
            for release_build in [true, false] {
                let err = assert_refused(
                    |s| {
                        s.exe = Some(PathBuf::from(path));
                        s.release_build = release_build;
                    },
                    "needs your OK before it runs",
                );
                assert_eq!(err.hint().as_deref(), Some(command));
            }
        }
    }

    #[test]
    fn refuses_a_build_from_source_wherever_it_is_installed() {
        let _env = quiet_env();
        for path in [
            "/home/me/.cargo/bin/actual",
            "/home/me/.local/bin/actual",
            "/home/me/src/actual-cli/target/release/actual",
        ] {
            let err = assert_refused(
                |s| {
                    s.exe = Some(PathBuf::from(path));
                    s.release_build = false;
                },
                "built from source",
            );
            assert_eq!(err.hint().as_deref(), Some(CARGO_COMMAND));
        }
    }

    #[test]
    fn refuses_a_platform_with_no_release_build() {
        let _env = quiet_env();
        let err = assert_refused(
            |s| s.os = "windows",
            "There's no release build of actual for windows on x86_64.",
        );
        assert_eq!(err.hint().as_deref(), Some(CARGO_COMMAND));
    }

    #[test]
    fn fails_without_the_path_of_the_running_binary() {
        let _env = quiet_env();
        let f = Fixture::new();
        let mut setup = f.setup();
        setup.exe = None;
        let err = update(&setup).0.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Couldn't find the path of the running actual binary."
        );
    }

    #[test]
    fn leaves_a_directory_this_user_cannot_write() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.latest(FUTURE, 1);
        let dir = f.exe.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let result = update(&f.setup()).0;

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = result.unwrap_err();
        assert!(
            err.to_string().starts_with(&format!(
                "actual {FUTURE} is out, but actual self-update can't write to {} (",
                dir.display()
            )),
            "{err}"
        );
        assert_eq!(err.exit_code(), 2);
        assert!(err.hint().unwrap().contains("~/.local/bin"));
        assert_eq!(f.installed(), [BINARY]);
        registry.assert();
    }

    /// Reports the installed binary, and only it, as another user's.
    fn binary_owned_by_someone_else(path: &Path) -> std::io::Result<u32> {
        let real = owner_of(path)?;
        Ok(if path.ends_with(BINARY) {
            real + 1
        } else {
            real
        })
    }

    #[test]
    fn leaves_a_binary_another_user_installed() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.latest(FUTURE, 1);
        let mut setup = f.setup();
        setup.owner = binary_owned_by_someone_else;

        let err = update(&setup).0.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "actual {FUTURE} is out, but another user owns {}, so actual self-update leaves it alone.",
                f.exe.display()
            )
        );
        assert_eq!(err.exit_code(), 2);
        assert!(err.hint().unwrap().contains("~/.local/bin"));
        assert_eq!(std::fs::read(&f.exe).unwrap(), b"the old actual");
        assert_eq!(f.installed(), [BINARY]);
        registry.assert();
    }

    #[test]
    fn refuses_to_run_as_root() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.latest(FUTURE, 1);
        let mut setup = f.setup();
        setup.owner = |_| Ok(0);

        let err = update(&setup).0.unwrap_err();

        assert_eq!(err.to_string(), "actual self-update doesn't run as root.");
        assert_eq!(err.exit_code(), 2);
        assert!(err
            .hint()
            .unwrap()
            .starts_with("Run it as the user who installed actual"));
        assert_eq!(f.installed(), [BINARY]);
        registry.assert();
    }

    // ---- Homebrew and npm ----

    /// A global install of actual under a fresh prefix, laid out the way
    /// `channel` lays one out, with `<prefix>/bin/actual` linked to its
    /// binary: a script reporting [`CURRENT_VERSION`]. Fake tools log each
    /// run to `log` as their path and arguments.
    struct Global {
        _root: TempDir,
        prefix: PathBuf,
        exe: PathBuf,
        /// The only directory on the `PATH` a run gets.
        path_dir: PathBuf,
        log: PathBuf,
    }

    impl Global {
        fn new(channel: Channel) -> Self {
            let root = tempdir().unwrap();
            let base = std::fs::canonicalize(root.path()).unwrap();
            let prefix = base.join("prefix");
            let exe = prefix.join(if channel == Channel::Homebrew {
                "Cellar/actual/0.1.0/bin/actual"
            } else {
                "lib/node_modules/@actualai/actual/node_modules/@actualai/actual-linux-x64/bin/actual"
            });
            let path_dir = base.join("path");
            for dir in [exe.parent().unwrap(), &prefix.join("bin"), &path_dir] {
                std::fs::create_dir_all(dir).unwrap();
            }
            write_executable_script(&exe, Self::reporting(CURRENT_VERSION).as_bytes());
            std::os::unix::fs::symlink(&exe, prefix.join("bin").join(BINARY)).unwrap();
            Self {
                log: base.join("runs.log"),
                _root: root,
                prefix,
                exe,
                path_dir,
            }
        }

        /// A binary whose `--version` reports `version`.
        fn reporting(version: &str) -> String {
            format!("#!/bin/sh\necho actual {version}\n")
        }

        /// Put a fake `name` in `dir` that logs its run, then runs `body`.
        fn tool(&self, dir: &Path, name: &str, body: &str) {
            let script = format!(
                "#!/bin/sh\necho \"$0 $*\" >> '{}'\n{body}\n",
                self.log.display()
            );
            write_executable_script(&dir.join(name), script.as_bytes());
        }

        /// A tool body that upgrades the binary to [`FUTURE`].
        fn upgrades(&self) -> String {
            format!(
                "printf '{}' > '{}'",
                Self::reporting(FUTURE).replace('\n', "\\n"),
                self.exe.display()
            )
        }

        fn brew(&self, body: &str) {
            self.tool(&self.prefix.join("bin"), "brew", body);
        }

        fn npm(&self, body: &str) {
            self.tool(&self.path_dir, "npm", body);
        }

        fn runs(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log)
                .map(|log| log.lines().map(str::to_string).collect())
                .unwrap_or_default()
        }

        /// `f`'s setup run from this install by someone answering with `terminal`.
        fn setup<'a>(&'a self, f: &'a Fixture, terminal: &'a MockTerminal) -> Setup<'a> {
            let mut setup = f.setup();
            setup.exe = Some(self.exe.clone());
            setup.interactive = true;
            setup.terminal = terminal;
            setup.path = self.path_dir.clone().into_os_string();
            setup
        }

        fn brew_runs(&self) -> [String; 2] {
            let brew = self.prefix.join("bin/brew");
            [
                format!("{} update", brew.display()),
                format!("{} upgrade actual-software/actual/actual", brew.display()),
            ]
        }

        /// The npm command as the person is shown it; the log holds npm's
        /// path in `path_dir`.
        fn npm_run(&self) -> String {
            format!(
                "npm install -g --prefix {} @actualai/actual@latest",
                self.prefix.display()
            )
        }
    }

    #[test]
    fn runs_brew_update_then_upgrade_once_the_person_agrees() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.latest(FUTURE, 1);
        let g = Global::new(Channel::Homebrew);
        g.brew(&format!(
            "if [ \"$1\" = upgrade ]; then {}; fi",
            g.upgrades()
        ));
        // A brew on PATH belongs to some other Homebrew.
        g.tool(&g.path_dir, "brew", "exit 0");
        let yes = MockTerminal::new(vec!["y"]);

        let (result, out, err) = update(&g.setup(&f, &yes));

        result.unwrap();
        assert_eq!(g.runs(), g.brew_runs());
        assert_eq!(
            out,
            format!(
                "Updated actual at {} from {CURRENT_VERSION} to {FUTURE} with Homebrew.\n",
                g.prefix.join("bin/actual").display()
            )
        );
        let [update, upgrade] = g.brew_runs();
        assert_eq!(
            err,
            format!("actual {FUTURE} is out (you have {CURRENT_VERSION}). To upgrade, actual self-update runs:\n  {update}\n  {upgrade}\n")
        );
        registry.assert();
    }

    #[test]
    fn runs_npm_for_this_install_prefix_after_a_warning() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let g = Global::new(Channel::Npm);
        g.npm(&g.upgrades());
        let yes = MockTerminal::new(vec!["yes"]);

        let (result, out, err) = update(&g.setup(&f, &yes));

        result.unwrap();
        assert_eq!(
            g.runs(),
            [format!("{}/{}", g.path_dir.display(), g.npm_run())]
        );
        assert!(out.ends_with(&format!("to {FUTURE} with npm.\n")), "{out}");
        assert!(
            err.contains("Close any Claude Code or Codex session that uses actual first"),
            "{err}"
        );
    }

    #[test]
    fn yes_upgrades_without_asking_and_without_a_terminal() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.latest(FUTURE, 1);
        let g = Global::new(Channel::Homebrew);
        g.brew(&format!(
            "if [ \"$1\" = upgrade ]; then {}; fi",
            g.upgrades()
        ));
        // No answers: asking at all would fail the run.
        let nobody = MockTerminal::new(vec![]);
        let mut setup = g.setup(&f, &nobody);
        setup.interactive = false;
        setup.yes = true;

        let (result, out, _) = update(&setup);

        result.unwrap();
        assert!(out.starts_with("Updated actual at"), "{out}");
        assert_eq!(g.runs(), g.brew_runs());
        registry.assert();
    }

    #[test]
    fn below_the_minimum_it_runs_with_update_checks_off_but_never_under_ci() {
        let _env = quiet_env();
        let off = Config {
            update_check: Some(UpdateCheckConfig {
                enabled: Some(false),
            }),
            ..Config::default()
        };
        for (config, opt_out) in [
            (Some(off), false),
            (None, false),
            (Some(Config::default()), true),
        ] {
            let _on = opt_out.then(|| EnvGuard::set(update_check::OPT_OUT_ENV, "1"));
            let mut f = Fixture::new();
            let registry = f.latest(FUTURE, 1);
            let g = Global::new(Channel::Npm);
            g.npm(&g.upgrades());
            let nobody = MockTerminal::new(vec![]);
            let mut setup = g.setup(&f, &nobody);
            setup.config = config;
            setup.yes = true;
            setup.below_minimum = true;

            let (result, out, _) = update(&setup);

            result.unwrap();
            assert!(out.contains(&format!("to {FUTURE} with npm")), "{out}");
            registry.assert();
        }
        assert_refused(
            |s| {
                s.below_minimum = true;
                s.yes = true;
                s.in_ci = true;
            },
            "doesn't run under CI",
        );
    }

    #[test]
    fn declining_runs_nothing() {
        let _env = quiet_env();
        for channel in [Channel::Homebrew, Channel::Npm] {
            let mut f = Fixture::new();
            f.latest(FUTURE, 1);
            let g = Global::new(channel);
            g.brew(&g.upgrades());
            g.npm(&g.upgrades());
            let no = MockTerminal::new(vec!["n"]);

            let (result, out, err) = update(&g.setup(&f, &no));

            let err_value = result.unwrap_err();
            assert!(matches!(err_value, ActualError::UserCancelled));
            assert_eq!(err_value.exit_code(), 4);
            assert_eq!(out, "");
            assert!(err.ends_with("Nothing was changed.\n"), "{err}");
            assert_eq!(g.runs(), Vec::<String>::new());
        }
    }

    #[test]
    fn exits_with_the_status_of_the_step_that_failed() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 2);
        let yes = || MockTerminal::new(vec!["y"]);

        // brew update fails: brew upgrade never runs.
        let g = Global::new(Channel::Homebrew);
        g.brew("[ \"$1\" = update ] && exit 3; exit 0");
        let answer = yes();
        let err = update(&g.setup(&f, &answer)).0.unwrap_err();
        let [update_run, _] = g.brew_runs();
        assert_eq!(err.exit_code(), 3);
        assert_eq!(
            err.to_string(),
            format!("{update_run} failed, so actual wasn't upgraded.")
        );
        assert_eq!(g.runs(), [update_run]);

        // npm killed by a signal.
        let g = Global::new(Channel::Npm);
        g.npm("kill -9 $$");
        let answer = yes();
        let err = update(&g.setup(&f, &answer)).0.unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(
            err.to_string(),
            format!("{} was stopped, so actual wasn't upgraded.", g.npm_run())
        );
    }

    #[test]
    fn stops_a_step_that_passes_its_limit_and_names_it_for_update_auto() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let g = Global::new(Channel::Homebrew);
        g.brew("[ \"$1\" = update ] && /bin/sleep 30; exit 0");
        let answer = MockTerminal::new(vec!["y"]);
        let mut setup = g.setup(&f, &answer);
        setup.step_limit = Some(Duration::from_secs(1));

        let started = std::time::Instant::now();
        let err = update(&setup).0.unwrap_err();

        assert!(
            started.elapsed() < Duration::from_secs(20),
            "it waited for brew"
        );
        let [update_run, _] = g.brew_runs();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(
            err.to_string(),
            format!("{update_run} took longer than 1 second and was stopped, so actual wasn't upgraded.")
        );
        // brew upgrade never ran.
        assert_eq!(g.runs(), std::slice::from_ref(&update_run));
        // `actual plugin update`, waiting on `update --auto`, is told this step.
        assert_eq!(
            std::fs::read_to_string(f.home.path().join("auto-update.status")).unwrap(),
            format!("running {update_run} to upgrade actual to {FUTURE}")
        );
    }

    #[test]
    fn reports_a_package_manager_that_left_the_old_version() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 2);
        let linked = |g: &Global| g.prefix.join("bin/actual").display().to_string();

        // The tap doesn't have the release npm announced yet.
        let g = Global::new(Channel::Homebrew);
        g.brew("exit 0");
        let yes = MockTerminal::new(vec!["y"]);
        let err = update(&g.setup(&f, &yes)).0.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("Homebrew finished, but {} is still actual {CURRENT_VERSION}: Homebrew may not offer actual {FUTURE} yet, or it's holding actual back.", linked(&g))
        );
        assert_eq!(err.hint().as_deref(), Some("Try again later."));
        assert_eq!(err.exit_code(), 1);

        // What it left behind doesn't say what it is.
        let g = Global::new(Channel::Npm);
        g.npm(&format!("echo 'exit 1' > '{}'", g.exe.display()));
        let yes = MockTerminal::new(vec!["y"]);
        let err = update(&g.setup(&f, &yes)).0.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "npm finished, but {} didn't report its version.",
                linked(&g)
            )
        );
    }

    #[test]
    fn reports_a_package_manager_it_cannot_find() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let g = Global::new(Channel::Npm);
        let yes = MockTerminal::new(vec!["y"]);

        let err = update(&g.setup(&f, &yes)).0.unwrap_err();

        assert!(err.to_string().starts_with("Couldn't run npm: "), "{err}");
        assert_eq!(err.hint().as_deref(), Channel::Npm.upgrade_command());
        assert_eq!(err.exit_code(), 1);
    }

    #[test]
    fn stops_when_the_install_is_the_latest_release() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(CURRENT_VERSION, 1);
        let g = Global::new(Channel::Homebrew);
        g.brew("exit 0");
        let yes = MockTerminal::new(vec!["y"]);

        let (result, out, _) = update(&g.setup(&f, &yes));

        result.unwrap();
        assert_eq!(
            out,
            format!("actual {CURRENT_VERSION} is the latest release.\n")
        );
        assert_eq!(g.runs(), Vec::<String>::new());
    }

    #[test]
    fn leaves_a_copy_no_global_install_links_to() {
        let _env = quiet_env();
        // A project's own node_modules: no lib/ above it.
        let project = tempdir().unwrap();
        let base = std::fs::canonicalize(project.path()).unwrap();
        let local = base.join("node_modules/@actualai/actual-linux-x64/bin/actual");
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(&local, b"").unwrap();
        // A Homebrew prefix whose bin/actual links elsewhere.
        let g = Global::new(Channel::Homebrew);
        std::fs::remove_file(g.prefix.join("bin/actual")).unwrap();
        std::os::unix::fs::symlink(&local, g.prefix.join("bin/actual")).unwrap();
        g.brew("exit 0");
        // Never asked: each run is refused first.
        let yes: &'static MockTerminal = Box::leak(Box::new(MockTerminal::new(vec!["y"])));

        for (exe, label) in [(local.clone(), "npm"), (g.exe.clone(), "Homebrew")] {
            let err = assert_refused(
                |s| {
                    s.exe = Some(exe.clone());
                    s.interactive = true;
                    s.terminal = yes;
                },
                &format!("upgrades only your global {label} install of actual, not the copy at"),
            );
            assert!(
                err.to_string().contains(&exe.display().to_string()),
                "{err}"
            );
        }
        assert_eq!(g.runs(), Vec::<String>::new());
    }

    /// Where pnpm puts a global install, as pnpm 9.15, 12.0 and 11.29 (and
    /// 12.25) do: `pnpm root -g`, the `node_modules` linking
    /// `@actualai/actual`, and the folders holding actual's package and its
    /// platform package, under the data directory.
    const PNPM_LAYOUTS: [[&str; 4]; 3] = [
        [
            "pnpm/global/5/node_modules",
            "pnpm/global/5/node_modules",
            "pnpm/global/5/.pnpm/@actualai+actual@0.19.1/node_modules",
            "pnpm/global/5/.pnpm/@actualai+actual-linux-x64@0.19.1/node_modules",
        ],
        [
            "pnpm/global/v11",
            "pnpm/global/v11/3f2a-0/node_modules",
            "pnpm/global/v11/3f2a-0/node_modules/.pnpm/@actualai+actual@0.19.1/node_modules",
            "pnpm/global/v11/3f2a-0/node_modules/.pnpm/@actualai+actual-linux-x64@0.19.1/node_modules",
        ],
        [
            "pnpm/global/v11",
            "pnpm/global/v11/6514d-0/node_modules",
            "pnpm/store/v11/links/@actualai/actual/0.19.1/e668/node_modules",
            "pnpm/store/v11/links/@actualai/actual-linux-x64/0.19.1/748d/node_modules",
        ],
    ];

    /// A bun or pnpm global install laid out as those tools lay one out, with
    /// fake `bun` and `pnpm` on the run's `PATH` that log each run with the
    /// directory it ran in. bun's global directory is `global`, beside a
    /// `bun.lock`, and its `bin` (`bun pm bin -g`) elsewhere, linking to the
    /// launcher; pnpm's binary sits in its store, laid out as in
    /// [`PNPM_LAYOUTS`], and its `bin` holds a script that runs it.
    struct Node {
        g: Global,
        exe: PathBuf,
        bin: PathBuf,
        global: PathBuf,
    }

    impl Node {
        fn bun(global: &str) -> Self {
            let g = Global::new(Channel::Npm);
            let base = g.prefix.parent().unwrap().to_path_buf();
            let global = base.join(global);
            let exe = global.join("node_modules/@actualai/actual-linux-x64/bin/actual");
            let launcher = global.join("node_modules/@actualai/actual/bin/actual.js");
            let bin = base.join(".bun/bin");
            for dir in [exe.parent().unwrap(), launcher.parent().unwrap(), &bin] {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(global.join("bun.lock"), "{}").unwrap();
            write_executable_script(&exe, Global::reporting(CURRENT_VERSION).as_bytes());
            write_executable_script(
                &launcher,
                format!("#!/bin/sh\nexec '{}' \"$@\"\n", exe.display()).as_bytes(),
            );
            std::os::unix::fs::symlink(&launcher, bin.join(BINARY)).unwrap();
            Self {
                g,
                exe,
                bin,
                global,
            }
        }

        /// pnpm's global install laid out as `layout` of [`PNPM_LAYOUTS`].
        fn pnpm(layout: [&str; 4]) -> Self {
            let [root, modules, package, platform] = layout;
            let g = Global::new(Channel::Npm);
            let base = g.prefix.parent().unwrap().to_path_buf();
            let global = base.join(root);
            let package = base.join(package).join(PACKAGE);
            let platform = base.join(platform).join("@actualai/actual-linux-x64");
            let exe = platform.join("bin/actual");
            let bin = base.join("pnpm/bin");
            let link = base.join(modules).join(PACKAGE);
            for dir in [
                exe.parent().unwrap(),
                &package,
                link.parent().unwrap(),
                &bin,
            ] {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::os::unix::fs::symlink(&package, &link).unwrap();
            std::os::unix::fs::symlink(&platform, package.with_file_name("actual-linux-x64"))
                .unwrap();
            write_executable_script(&exe, Global::reporting(CURRENT_VERSION).as_bytes());
            write_executable_script(
                &bin.join(BINARY),
                format!("#!/bin/sh\nexec '{}' \"$@\"\n", exe.display()).as_bytes(),
            );
            Self {
                g,
                exe,
                bin,
                global,
            }
        }

        /// A fake `name` that logs `cwd: args`, answers the directory
        /// queries, and runs `add` as `on_add`.
        fn tool(&self, name: &str, on_add: &str, extra: &str) {
            let body = format!(
                "echo \"$(pwd): $*\" >> '{log}.cwd'\ncase \"$*\" in\n  'pm bin -g') echo '{bin}' ;;\n  'bin -g') echo '{bin}' ;;\n  'root -g') echo '{global}' ;;\n  add*) {on_add} ;;\n{extra}\nesac",
                log = self.g.log.display(),
                bin = self.bin.display(),
                global = self.global.display(),
            );
            self.g.tool(&self.g.path_dir, name, &body);
        }

        fn upgrades(&self) -> String {
            format!(
                "printf '{}' > '{}'",
                Global::reporting(FUTURE).replace('\n', "\\n"),
                self.exe.display()
            )
        }

        fn cwds(&self) -> Vec<String> {
            std::fs::read_to_string(format!("{}.cwd", self.g.log.display()))
                .map(|log| log.lines().map(str::to_string).collect())
                .unwrap_or_default()
        }

        fn setup<'a>(&'a self, f: &'a Fixture, terminal: &'a MockTerminal) -> Setup<'a> {
            let mut setup = self.g.setup(f, terminal);
            setup.exe = Some(self.exe.clone());
            setup.interactive = false;
            setup.yes = true;
            setup
        }
    }

    #[test]
    fn upgrades_a_bun_install_wherever_its_global_dir_is() {
        let _env = quiet_env();
        // bun's default global directory, and one set to the home directory.
        for global in [".bun/install/global", "home"] {
            let mut f = Fixture::new();
            let registry = f.latest(FUTURE, 1);
            let n = Node::bun(global);
            n.tool("bun", &n.upgrades(), "");
            let nobody = MockTerminal::new(vec![]);
            // From inside a project, whose bun settings must not apply.
            let (result, out, err) = update(&n.setup(&f, &nobody));

            result.unwrap();
            let range = format!("@actualai/actual@>{CURRENT_VERSION} <={FUTURE}");
            let global = std::fs::canonicalize(&n.global).unwrap();
            assert_eq!(
                n.cwds(),
                [
                    format!("{}: pm bin -g", global.display()),
                    format!("{}: add -g {range}", global.display()),
                ]
            );
            assert!(err.contains(&format!("  bun add -g '{range}'\n")), "{err}");
            assert_eq!(
                out,
                format!(
                    "Updated actual at {} from {CURRENT_VERSION} to {FUTURE} with bun.\n",
                    n.bin.join(BINARY).display()
                )
            );
            registry.assert();
        }
    }

    #[test]
    fn update_auto_upgrades_to_the_release_it_found_without_asking_again() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        let registry = f.latest("0.0.1", 0);
        let n = Node::bun("home");
        n.tool("bun", &n.upgrades(), "");
        let nobody = MockTerminal::new(vec![]);
        let mut setup = n.setup(&f, &nobody);
        setup.latest = Some(FUTURE);

        let (result, out, _) = update(&setup);

        result.unwrap();
        assert!(out.contains(&format!("to {FUTURE} with bun")), "{out}");
        registry.assert();
    }

    #[test]
    fn on_a_mac_trusts_the_platform_package_only_when_bun_lists_it() {
        let _env = quiet_env();
        for listed in [true, false] {
            let mut f = Fixture::new();
            f.latest(FUTURE, 1);
            let n = Node::bun("home");
            let untrusted = if listed {
                "./node_modules/@actualai/actual-darwin-arm64 @1.0.0"
            } else {
                "Found 0 untrusted dependencies with scripts."
            };
            // bun's trust exits 1 when it ran no script.
            n.tool(
                "bun",
                &n.upgrades(),
                &format!("  'pm -g untrusted') echo '{untrusted}' ;;\n  'pm -g trust'*) exit 1 ;;"),
            );
            let nobody = MockTerminal::new(vec![]);
            let mut setup = n.setup(&f, &nobody);
            setup.os = "macos";
            setup.arch = "aarch64";

            let (result, out, err) = update(&setup);

            result.unwrap();
            assert!(out.contains(&format!("to {FUTURE} with bun")), "{out}");
            let runs: Vec<String> = n
                .cwds()
                .into_iter()
                .map(|run| run.split(": ").nth(1).unwrap().to_string())
                .collect();
            let trust = "pm -g trust @actualai/actual-darwin-arm64".to_string();
            assert_eq!(runs.contains(&trust), listed, "{runs:?}");
            assert!(runs.contains(&"pm -g untrusted".to_string()), "{runs:?}");
            // Listed in the plan before anything runs, whether or not it's needed.
            let planned = "  bun pm -g trust @actualai/actual-darwin-arm64   (if bun lists it as untrusted)\n";
            assert!(
                matches!(
                    (err.find(planned), err.find("Close any Claude Code")),
                    (Some(plan), Some(warning)) if plan < warning
                ),
                "{err}"
            );
            assert_eq!(
                err.contains("To finish setting it up on this Mac"),
                listed,
                "{err}"
            );
        }
        // Off a Mac, bun isn't asked about scripts at all.
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let n = Node::bun("home");
        n.tool("bun", &n.upgrades(), "");
        let nobody = MockTerminal::new(vec![]);
        let (result, _, err) = update(&n.setup(&f, &nobody));
        result.unwrap();
        assert_eq!(n.cwds().len(), 2);
        assert!(!err.contains("trust"), "{err}");
    }

    #[test]
    fn upgrades_a_pnpm_install_with_a_newer_release_than_this_one() {
        let _env = quiet_env();
        for layout in PNPM_LAYOUTS {
            let mut f = Fixture::new();
            let registry = f.latest(FUTURE, 1);
            let n = Node::pnpm(layout);
            n.tool("pnpm", &n.upgrades(), "");
            let nobody = MockTerminal::new(vec![]);

            let (result, out, err) = update(&n.setup(&f, &nobody));

            result.unwrap_or_else(|e| panic!("{layout:?}: {e}"));
            let range = format!("@actualai/actual@>{CURRENT_VERSION} <={FUTURE}");
            let runs: Vec<String> = n
                .cwds()
                .into_iter()
                .map(|run| run.split(": ").nth(1).unwrap().to_string())
                .collect();
            assert_eq!(runs, ["root -g", "bin -g", &format!("add -g {range}")]);
            assert!(err.contains(&format!("  pnpm add -g '{range}'\n")), "{err}");
            assert_eq!(
                out,
                format!(
                    "Updated actual at {} from {CURRENT_VERSION} to {FUTURE} with pnpm.\n",
                    n.bin.join(BINARY).display()
                )
            );
            registry.assert();
        }
    }

    #[test]
    fn leaves_a_bun_or_pnpm_copy_outside_their_global_install() {
        let _env = quiet_env();
        // A project's own node_modules, which bun installed, beside a bun.lock:
        // `bun pm bin -g` links to the global install, not here.
        let bun = Node::bun(".bun/install/global");
        let project = bun.global.parent().unwrap().join("project");
        let local = project.join("node_modules/@actualai/actual-linux-x64/bin/actual");
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(project.join("bun.lock"), "{}").unwrap();
        std::fs::write(&local, b"").unwrap();
        bun.tool("bun", "exit 1", "");
        // A project's pnpm store, which `pnpm root -g` doesn't lead to.
        let pnpm = Node::pnpm(PNPM_LAYOUTS[0]);
        let elsewhere = project.join("node_modules/.pnpm/@actualai+actual-linux-x64@0.19.1/node_modules/@actualai/actual-linux-x64/bin/actual");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::write(&elsewhere, b"").unwrap();
        pnpm.tool("pnpm", "exit 1", "");
        for (n, exe, label) in [(&bun, local, "bun"), (&pnpm, elsewhere, "pnpm")] {
            let mut f = Fixture::new();
            f.latest(FUTURE, 0);
            let nobody = MockTerminal::new(vec![]);
            let mut setup = n.setup(&f, &nobody);
            setup.exe = Some(exe);
            let err = update(&setup).0.unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("upgrades only your global {label} install")),
                "{err}"
            );
            assert!(
                !n.cwds().iter().any(|run| run.contains(": add")),
                "{:?}",
                n.cwds()
            );
        }
    }

    #[test]
    fn names_the_tool_it_could_not_run_and_its_command() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 0);
        let n = Node::bun("home");
        // No bun on PATH.
        let nobody = MockTerminal::new(vec![]);

        let err = update(&n.setup(&f, &nobody)).0.unwrap_err();

        assert_eq!(err.exit_code(), 2);
        assert!(
            err.to_string().contains("`bun pm bin -g` didn't run here"),
            "{err}"
        );
        assert_eq!(err.hint().unwrap(), "bun add -g @actualai/actual@latest");
    }

    #[test]
    fn leaves_an_install_this_user_cannot_write() {
        let _env = quiet_env();
        for (channel, hint) in [
            (
                Channel::Homebrew,
                "Run actual self-update as the user who owns Homebrew.",
            ),
            (Channel::Npm, "npm install -g @actualai/actual@latest"),
        ] {
            let mut f = Fixture::new();
            f.latest(FUTURE, 1);
            let g = Global::new(channel);
            g.brew("exit 0");
            g.npm("exit 0");
            let dir = if channel == Channel::Homebrew {
                g.prefix.join("Cellar/actual")
            } else {
                g.prefix.join("lib/node_modules/@actualai")
            };
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let yes = MockTerminal::new(vec!["y"]);

            let result = update(&g.setup(&f, &yes)).0;

            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let err = result.unwrap_err();
            assert!(
                err.to_string().starts_with(&format!(
                    "actual {FUTURE} is out, but you can't write to {}, where ",
                    dir.display()
                )),
                "{err}"
            );
            assert_eq!(err.exit_code(), 2);
            assert_eq!(err.hint().as_deref(), Some(hint));
            if channel == Channel::Npm {
                assert!(
                    err.to_string().contains("npm config set prefix ~/.local"),
                    "{err}"
                );
            }
            assert_eq!(g.runs(), Vec::<String>::new());
        }
    }

    #[test]
    fn runs_no_package_manager_as_root() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let g = Global::new(Channel::Npm);
        g.npm("exit 0");
        let yes = MockTerminal::new(vec!["y"]);
        let mut setup = g.setup(&f, &yes);
        setup.owner = |_| Ok(0);

        let err = update(&setup).0.unwrap_err();

        assert_eq!(err.to_string(), "actual self-update doesn't run as root.");
        assert_eq!(g.runs(), Vec::<String>::new());
        let leftovers: Vec<_> = std::fs::read_dir(g.prefix.join("lib/node_modules/@actualai"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, [OsString::from("actual")], "the probe is gone");
    }

    #[test]
    fn stops_when_another_run_upgraded_the_install_while_it_waited() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let g = Global::new(Channel::Npm);
        g.npm("exit 0");
        let yes = MockTerminal::new(vec!["y"]);

        let (result, out) = run_after_waiting(&f, g.setup(&f, &yes), || {
            let other = g.exe.with_file_name("from-another-run");
            write_executable_script(&other, Global::reporting(FUTURE).as_bytes());
            std::fs::rename(&other, &g.exe).unwrap();
        });

        result.unwrap();
        assert_eq!(
            out.text(),
            "Another actual self-update upgraded actual while this one waited.\n"
        );
        assert_eq!(g.runs(), Vec::<String>::new());
    }

    // ---- the lock ----

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }

        /// Whether `text` shows up within 30 seconds.
        fn shows(&self, text: &str) -> bool {
            (0..3000).any(|_| {
                std::thread::sleep(Duration::from_millis(10));
                self.text().contains(text)
            })
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn hold_lock(path: &Path) -> std::fs::File {
        let file = std::fs::File::create(path).unwrap();
        file.lock().unwrap();
        file
    }

    /// Start a run while another holds the lock, wait for it to say so, do
    /// `meanwhile`, then let it go.
    fn run_after_waiting(
        f: &Fixture,
        setup: Setup,
        meanwhile: impl FnOnce(),
    ) -> (Result<(), ActualError>, SharedBuf) {
        let held = hold_lock(&f.lock_path());
        let (mut out, mut err) = (SharedBuf::default(), SharedBuf::default());
        let watch = err.clone();
        let result = std::thread::scope(|scope| {
            let output = out.clone();
            let run = scope.spawn(move || run(&setup, &mut output.clone(), &mut err));
            assert!(watch.shows("Waiting for another actual self-update to finish…"));
            meanwhile();
            drop(held);
            run.join().unwrap()
        });
        out.flush().unwrap();
        (result, out)
    }

    #[test]
    fn waits_for_another_run_then_updates() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        let files = f.publish(&page, [1, 1, 1]);

        let (result, out) = run_after_waiting(&f, f.setup(), || {});

        result.unwrap();
        let printed = out.text();
        assert!(printed.starts_with("Updated actual at "), "{printed}");
        assert_eq!(std::fs::read(&f.exe).unwrap(), NEW_BINARY);
        assert_all(files);
    }

    #[test]
    fn stops_when_another_run_replaced_the_binary_while_it_waited() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 1);
        let page = Page::signed_by(&f.primary, archive(Entry::File(NEW_BINARY)));
        let files = f.publish(&page, [0, 0, 0]);

        let (result, out) = run_after_waiting(&f, f.setup(), || {
            let other = f.install.path().join("from-another-run");
            std::fs::write(&other, b"another run's actual").unwrap();
            std::fs::rename(&other, &f.exe).unwrap();
        });

        result.unwrap();
        assert_eq!(
            out.text(),
            format!(
                "Another actual self-update replaced {} while this one waited.\n",
                f.exe.display()
            )
        );
        assert_eq!(std::fs::read(&f.exe).unwrap(), b"another run's actual");
        assert_all(files);
    }

    #[test]
    fn fails_without_a_place_for_the_lock() {
        let _env = quiet_env();
        let mut f = Fixture::new();
        f.latest(FUTURE, 2);
        let mut setup = f.setup();
        setup.lock_path = None;
        let err = update(&setup).0.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Couldn't find the config directory, where actual self-update keeps its lock."
        );

        // A lock path under a regular file can't be created.
        let blocker = f.home.path().join("file");
        std::fs::write(&blocker, b"").unwrap();
        let mut setup = f.setup();
        setup.lock_path = Some(blocker.join(LOCK_FILENAME));
        assert!(matches!(update(&setup).0, Err(ActualError::IoError(_))));
        assert_eq!(std::fs::read(&f.exe).unwrap(), b"the old actual");
    }

    // ---- the glue ----

    #[test]
    fn archive_for_names_the_four_release_builds() {
        assert_eq!(
            archive_for("macos", "aarch64"),
            Some("actual-darwin-arm64.tar.gz")
        );
        assert_eq!(
            archive_for("macos", "x86_64"),
            Some("actual-darwin-x64.tar.gz")
        );
        assert_eq!(
            archive_for("linux", "aarch64"),
            Some("actual-linux-arm64.tar.gz")
        );
        assert_eq!(
            archive_for("linux", "x86_64"),
            Some("actual-linux-x64.tar.gz")
        );
        assert_eq!(archive_for("windows", "x86_64"), None);
        assert_eq!(archive_for("linux", "riscv64"), None);
    }

    #[test]
    fn exec_reads_ci_its_subprocess_marker_and_the_opt_out_from_the_environment() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _config = EnvGuard::remove("ACTUAL_CONFIG");
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let marker = crate::runner::subprocess::SUBPROCESS_MARKER_ENV;
        let cases = [
            ("CI", "doesn't run under CI"),
            (marker, "inside a command actual started"),
            (update_check::OPT_OUT_ENV, "Update checks are turned off"),
        ];
        for (name, message) in cases {
            let _clear: Vec<EnvGuard> = cases.iter().map(|(n, _)| EnvGuard::remove(n)).collect();
            let _set = EnvGuard::set(name, "1");
            let err = exec(&SelfUpdateArgs::default()).unwrap_err();
            assert!(err.to_string().contains(message), "{name}: {err}");
        }
        assert!(!home.path().join(LOCK_FILENAME).exists());
    }
}
