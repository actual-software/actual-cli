//! What every hook kind reads before it answers: the person's switches, the
//! repository and its rules, the ADR refresh and its news, and whether Claude
//! Code is running in print mode.
//!
//! These were the plugin's shell (`hooks/lib/bootstrap.sh`) until the plugin
//! became a wrapper around `actual hook`. Names, defaults and texts are kept,
//! so a setting means what it always has.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::cli::args::HookHostName;

/// How often a tool hook refreshes the rule files, unless
/// `ACTUAL_ADR_REFRESH_EVERY` says otherwise. A turn hook always refreshes.
const TOOL_REFRESH_EVERY_SECS: u64 = 300;

/// The most refresh reports kept for a later hook to tell the agent about.
const KEPT_NEWS: usize = 20;

/// When a hook refreshes the rule files, and how long the refresh may wait
/// for Actual AI.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tier {
    /// A prompt, a plan, a turn's end or a session's start: always, 1 s.
    Turn,
    /// A tool call: at most every few minutes, 500 ms.
    Tool,
}

/// One hook's view of its environment. Every read of a variable goes through
/// `var`, so tests can pass their own.
pub(super) struct Ctx<'a> {
    pub host: HookHostName,
    var: &'a dyn Fn(&str) -> Option<String>,
    cwd: PathBuf,
    /// Answering the neutral form, for a client without the plugin: nothing
    /// that updates or speaks for a plugin runs.
    pub neutral: bool,
}

/// The variable `name` from the environment, else the value the CLI's
/// config gives it (`hooks.*`, [`crate::config::types::HooksConfig`]), so
/// every host gets the same switches with or without a settings form. The
/// config is read once, the first time a switch is asked for. Strict mode
/// ignores a value that would switch a check off.
pub(super) fn env_then_config() -> impl Fn(&str) -> Option<String> {
    switches(
        |name| std::env::var(name).ok(),
        || {
            crate::config::paths::load()
                .ok()
                .and_then(|config| config.hooks)
        },
        crate::cli::commands::strict_mode::ignores,
    )
}

fn switches(
    env: impl Fn(&str) -> Option<String>,
    config: impl Fn() -> Option<crate::config::types::HooksConfig>,
    ignores: impl Fn(&str, &str) -> bool,
) -> impl Fn(&str) -> Option<String> {
    let hooks = std::cell::OnceCell::new();
    move |name: &str| {
        env(name)
            .filter(|value| !value.is_empty() && !ignores(name, value))
            .or_else(|| {
                hooks
                    .get_or_init(&config)
                    .as_ref()
                    .and_then(|hooks| hooks.as_var(name))
                    .filter(|value| !ignores(name, value))
                    .map(String::from)
            })
    }
}

impl<'a> Ctx<'a> {
    pub fn new(host: HookHostName, var: &'a dyn Fn(&str) -> Option<String>, cwd: PathBuf) -> Self {
        Self {
            host,
            var,
            cwd,
            neutral: false,
        }
    }

    pub fn var(&self, name: &str) -> Option<String> {
        (self.var)(name).filter(|value| !value.is_empty())
    }

    fn is(&self, name: &str, value: &str) -> bool {
        self.var(name).as_deref() == Some(value)
    }

    /// `on` or `off` in the variable wins; otherwise the plugin's setting,
    /// which is on unless it is `false`.
    pub(super) fn switch_on(&self, var: &str, setting: &str) -> bool {
        match self.var(var).as_deref() {
            Some("on") => true,
            Some("off") => false,
            _ => self.var(setting).as_deref() != Some("false"),
        }
    }

    /// Every hook stands down: switched off, or inside a command Actual
    /// itself started, such as a judge, whose reads and turns are not the
    /// person's.
    pub fn hooks_off(&self) -> bool {
        self.is("ACTUAL_PLAN_GATE", "off")
            || !self.switch_on("ACTUAL_HOOKS", "CLAUDE_PLUGIN_OPTION_ALLHOOKS")
            || self.is(crate::runner::subprocess::SUBPROCESS_MARKER_ENV, "1")
    }

    pub fn plan_check_off(&self) -> bool {
        self.hooks_off() || !self.switch_on("ACTUAL_PLAN_CHECK", "CLAUDE_PLUGIN_OPTION_PLANCHECK")
    }

    pub fn impl_check_off(&self) -> bool {
        self.hooks_off() || !self.switch_on("ACTUAL_IMPL_CHECK", "CLAUDE_PLUGIN_OPTION_IMPLCHECK")
    }

    /// Briefing on reads, or on writes, is switched off.
    pub fn brief_off(&self, read: bool) -> bool {
        let (var, setting) = if read {
            (
                "ACTUAL_RULES_BRIEF_READS",
                "CLAUDE_PLUGIN_OPTION_BRIEFREADS",
            )
        } else {
            (
                "ACTUAL_RULES_BRIEF_WRITES",
                "CLAUDE_PLUGIN_OPTION_BRIEFWRITES",
            )
        };
        self.hooks_off() || self.is("ACTUAL_RULES_BRIEF", "off") || !self.switch_on(var, setting)
    }

    /// The plugin answers for an agent nobody is watching.
    pub fn unattended(&self) -> bool {
        match self.var("ACTUAL_UNATTENDED").as_deref() {
            Some("on") => true,
            Some("off") => false,
            _ => self.is("CLAUDE_PLUGIN_OPTION_UNATTENDED", "true"),
        }
    }

    /// The repository the session works in: for Claude Code, the deeper of
    /// its project folder and the checkout holding the working folder, when
    /// one holds the other, else the checkout; for Codex, the working folder.
    pub fn repo_root(&self) -> PathBuf {
        let here = self.cwd.canonicalize().unwrap_or_else(|_| self.cwd.clone());
        let project = match self.host {
            HookHostName::Codex => Some(here.clone()),
            HookHostName::ClaudeCode => self
                .var("CLAUDE_PROJECT_DIR")
                .and_then(|dir| Path::new(&dir).canonicalize().ok()),
        };
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&here)
            .args(["rev-parse", "--show-toplevel"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| {
                Path::new(String::from_utf8_lossy(&out.stdout).trim())
                    .canonicalize()
                    .ok()
            });
        match (project, git) {
            (None, None) => here,
            (None, Some(git)) => git,
            (Some(project), None) => project,
            (Some(project), Some(git))
                if !git.starts_with(&project) && project.starts_with(&git) =>
            {
                project
            }
            (Some(_), Some(git)) => git,
        }
    }

    /// The committed rule files: `ACTUAL_RULES_DIR`, else `.actual/rules/`.
    pub fn rules_dir(&self, root: &Path) -> PathBuf {
        self.var("ACTUAL_RULES_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::rules::rules_dir(root))
    }

    /// Whether Claude Code was started with `-p`, so only the agent's last
    /// message is printed: `ACTUAL_PRINT_MODE`, else unattended, else the
    /// command line of the nearest `claude` among this process's ancestors.
    pub fn print_mode(&self) -> bool {
        match self.var("ACTUAL_PRINT_MODE").as_deref() {
            Some("on") => return true,
            Some("off") => return false,
            _ => {}
        }
        if self.unattended() {
            return true;
        }
        let proc = self
            .var("ACTUAL_HOOK_PROC_DIR")
            .unwrap_or_else(|| "/proc".into());
        let mut pid = parent_pid();
        for _ in 0..6 {
            if pid == 0 {
                return false;
            }
            let Some((words, parent)) = process_args(Path::new(&proc), pid) else {
                return false;
            };
            let is_claude = words.iter().take(2).any(|word| {
                matches!(
                    word.rsplit('/').next(),
                    Some("claude" | "claude.exe" | "claude.js" | "cli.js")
                )
            });
            if is_claude {
                for word in &words {
                    match word.as_str() {
                        "--" => return false,
                        "-p" | "--print" => return true,
                        _ => {}
                    }
                }
                return false;
            }
            pid = parent;
        }
        false
    }

    /// Refresh the rule files from the repository's decisions, as the
    /// plugin's hooks always have before they answer. Never fails the hook.
    pub fn refresh(&self, tier: Tier) -> Refresh {
        let mut refresh = Refresh::default();
        if self.hooks_off() {
            return refresh;
        }
        // The refresh writes <root>/.actual/rules/, so a rules folder moved
        // elsewhere names its root only when it is such a folder itself.
        refresh.root = match self.var("ACTUAL_RULES_DIR") {
            Some(dir) => root_of_rules_dir(&lexical(&self.cwd.join(dir))),
            None => Some(self.repo_root()),
        };
        let Some(root) = refresh.root.clone() else {
            return refresh;
        };
        if self.is("ACTUAL_ADR_REFRESH", "off") {
            return refresh;
        }
        let stamp = state_file("refreshed-at", &root);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or(0);
        if tier == Tier::Tool {
            let every = self
                .var("ACTUAL_ADR_REFRESH_EVERY")
                .and_then(|every| every.parse::<u64>().ok())
                .unwrap_or(TOOL_REFRESH_EVERY_SECS);
            let last = stamp
                .as_ref()
                .and_then(|file| std::fs::read_to_string(file).ok())
                .and_then(|text| text.trim().parse::<u64>().ok());
            if every > 0 && last.is_some_and(|last| last <= now && now - last < every) {
                return refresh;
            }
        }
        if let Some(file) = &stamp {
            write_private(file, &format!("{now}\n"));
        }
        let timeout = match tier {
            Tier::Turn => 1000,
            Tier::Tool => 500,
        };
        refresh.report = crate::cli::commands::adr::refresh::report_json(&root, timeout)
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object);
        refresh
    }
}

/// A refresh's outcome: the root it refreshed, and its report when it ran.
#[derive(Default)]
pub(super) struct Refresh {
    pub root: Option<PathBuf>,
    pub report: Option<Value>,
}

impl Refresh {
    /// Keep this refresh's news for the next hook that can pass it on, when
    /// this hook's reply has no room for it.
    pub fn keep_news(&self) {
        let (Some(root), Some(report)) = (&self.root, &self.report) else {
            return;
        };
        if !report["message"].is_string() {
            return;
        }
        let Some(dir) = state_file("news", root) else {
            return;
        };
        let kept = std::fs::read_dir(&dir)
            .map(|entries| entries.count())
            .unwrap_or(0);
        if kept >= KEPT_NEWS {
            return;
        }
        let name = format!(
            "report.{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or(0)
        );
        write_private(&dir.join(name), &report.to_string());
    }

    /// What the refreshes since the last time had for the user, this one's
    /// included, as text for the agent, or `None` when they had nothing.
    /// `with_problems` adds the sign-in and repository problems this refresh
    /// reported, which a session's start passes on.
    pub fn news(&self, with_problems: bool) -> Option<String> {
        let root = self.root.as_ref()?;
        let mut reports: Vec<(SystemTime, Value)> = Vec::new();
        if let Some(dir) = state_file("news", root) {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                // Another hook is still writing this one.
                if path.extension().is_some_and(|ext| ext == "tmp") {
                    continue;
                }
                let modified = entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .unwrap_or(UNIX_EPOCH);
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let _ = std::fs::remove_file(&path);
                if let Ok(report) = serde_json::from_str(&text) {
                    reports.push((modified, report));
                }
            }
        }
        reports.sort_by_key(|(modified, _)| *modified);
        let mut all: Vec<&Value> = reports.iter().map(|(_, report)| report).collect();
        all.extend(self.report.as_ref());

        let mut messages: Vec<&str> = Vec::new();
        let mut recommends = None;
        for report in &all {
            let Some(message) = report["message"].as_str().filter(|m| !m.is_empty()) else {
                continue;
            };
            if messages.contains(&message) {
                continue;
            }
            messages.push(message);
            match report["recommendation"].as_str() {
                Some("adr-bootstrap") => recommends = Some("bootstrap"),
                Some("normalize") => recommends = Some("normalize"),
                _ => {}
            }
        }
        let problems: Vec<&str> = match (&self.report, with_problems) {
            (Some(report), true) => report["problems"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|item| {
                    item.contains("`actual login`")
                        || item.contains("`actual repo ")
                        || item.starts_with("No connected repository")
                })
                .collect(),
            _ => Vec::new(),
        };
        if messages.is_empty() && problems.is_empty() {
            return None;
        }
        let lead = "The actual CLI's ADR refresh, which this plugin runs before each of its hooks,";
        let listed: String = problems.iter().map(|item| format!("\n- {item}")).collect();
        let mut text = if messages.is_empty() {
            format!("{lead} reported:{listed}")
        } else {
            let mut text = format!("{lead} has news for the user:\n\n{}", messages.join("\n\n"));
            if !problems.is_empty() {
                text.push_str(&format!("\n\nIt also reported:{listed}"));
            }
            text
        };
        match recommends {
            Some("bootstrap") => text.push_str("\n\nThe adr-bootstrap skill it names sets up this repository's ADRs: it converts any it finds in another ADR tool's folder after one question, then asks whether to draft a first set for what they don't cover. Ask the user once, at the end of your next reply, whether they want it, and start it only if they say yes. After a no, don't offer it again this session."),
            Some("normalize") => text.push_str("\n\nThe files it counts under docs/adr/ are ADRs in another format, which no check reads yet. Offer once, at the end of your next reply, to convert them with the adr-bootstrap skill, and start it only if they say yes. It converts the ones the CLI reads on its own after one question, goes through the rest with the user, then asks whether to draft ADRs for what they don't cover, so it never drafts these files again beside the originals. After a no, don't offer it again this session."),
            _ => {}
        }
        text.push_str("\n\nPass this on to the user in your next reply, briefly and in your own words, then carry on with what they asked. Don't edit docs/adr/ or .actual/rules/ because of it unless they ask you to.");
        Some(text)
    }
}

/// The rule files in `dir` as the checks count them: regular `.md` files,
/// any case, hidden ones included, not symlinks and not a bare `.md`.
pub(super) fn rule_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            name.ends_with(".md")
                && name != ".md"
                && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .count()
}

/// `<root>` for a `<root>/.actual/rules` path, else `None`.
fn root_of_rules_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.ends_with(crate::rules::RULES_DIR_NAME) {
        return None;
    }
    Some(
        dir.parent()?
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/")),
    )
}

/// `path` with `.` and `..` collapsed, without touching the filesystem.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// A file or folder of this hook's state for `root`, under the CLI's config.
fn state_file(name: &str, root: &Path) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    let key: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let dir = crate::config::paths::config_dir().ok()?.join("hook-state");
    Some(dir.join(format!("{name}-{key}")))
}

/// Write `text` to `file`, making its folders private to this user. A
/// failure leaves the hook as it would be without the file.
fn write_private(file: &Path, text: &str) {
    let Some(dir) = file.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let _ = crate::config::paths::write_secure(file, text.as_bytes());
}

#[cfg(unix)]
fn parent_pid() -> u32 {
    std::os::unix::process::parent_id()
}

#[cfg(not(unix))]
fn parent_pid() -> u32 {
    0
}

/// Whether an `actual` command started this process, as it does its judges.
pub fn started_by_actual() -> bool {
    descends_from_actual(parent_pid(), process_program)
}

/// Whether `pid` or a process above it runs `actual`, where `look` gives a
/// process's program and its parent. Yes when not even `pid` can be read,
/// since a judge that judged its own turn would never end. Further up, one that
/// can't be read is another user's, and Actual starts its judges as its own.
fn descends_from_actual(pid: u32, look: impl Fn(u32) -> Option<(String, u32)>) -> bool {
    let Some(mut at) = look(pid) else {
        return true;
    };
    loop {
        let (program, parent) = at;
        if program == "actual" {
            return true;
        }
        match look(parent) {
            Some(above) => at = above,
            None => return false,
        }
    }
}

/// The file name of the program `pid` runs, and its parent. It is the
/// system's own record: the process's arguments can claim any name.
fn process_program(pid: u32) -> Option<(String, u32)> {
    if pid == 0 {
        return None;
    }
    let (_, parent) = process_args(Path::new("/proc"), pid)?;
    let path = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|exe| exe.to_string_lossy().into_owned())
        .ok()
        .or_else(|| ps("ucomm=", pid))?;
    // Linux marks a program replaced since it started, as by an update.
    let path = path.strip_suffix(" (deleted)").unwrap_or(&path);
    let name = path.rsplit('/').next().unwrap_or(path);
    Some((name.to_string(), parent))
}

/// A process's arguments and its parent: `/proc` where it exists, else `ps`.
fn process_args(proc: &Path, pid: u32) -> Option<(Vec<String>, u32)> {
    let dir = proc.join(pid.to_string());
    if dir.join("cmdline").exists() {
        let raw = std::fs::read(dir.join("cmdline")).ok()?;
        let words = raw
            .split(|byte| *byte == 0)
            .filter(|word| !word.is_empty())
            .map(|word| String::from_utf8_lossy(word).into_owned())
            .collect();
        let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
        let parent = status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        return Some((words, parent));
    }
    let words = ps("args=", pid)?
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let parent = ps("ppid=", pid)?.parse().ok()?;
    Some((words, parent))
}

/// One `field` of a process as `ps` prints it: on macOS the system's own,
/// whatever `PATH` says.
fn ps(field: &str, pid: u32) -> Option<String> {
    let program = if cfg!(target_os = "macos") {
        "/bin/ps"
    } else {
        "ps"
    };
    std::process::Command::new(program)
        .args(["-o", field, "-p", &pid.to_string()])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Run this same binary with `args`, for at most `limit`, and return what it
/// printed when it finished in time and succeeded.
pub(super) fn run_self(args: &[&str], limit: Duration) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut child = std::process::Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                use std::io::Read;
                child.stdout.take()?.read_to_string(&mut out).ok()?;
                return status.success().then_some(out);
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    fn with<R>(pairs: &[(&str, &str)], body: impl FnOnce(&Ctx) -> R) -> R {
        let var = env(pairs);
        let ctx = Ctx::new(HookHostName::ClaudeCode, &var, PathBuf::from("/"));
        body(&ctx)
    }

    /// The plugin's switches, read as its shell read them: a variable beats
    /// the plugin's setting, and a narrower switch leaves the others alone.
    #[test]
    fn test_switches_turn_off_only_what_they_name() {
        with(&[], |ctx| {
            assert!(!ctx.hooks_off() && !ctx.brief_off(true) && !ctx.impl_check_off());
        });
        with(&[("ACTUAL_CLI_SUBPROCESS", "1")], |ctx| {
            assert!(ctx.hooks_off())
        });
        with(&[("CLAUDE_PLUGIN_OPTION_BRIEFWRITES", "false")], |ctx| {
            assert!(ctx.brief_off(false) && !ctx.brief_off(true));
        });
        with(
            &[
                ("CLAUDE_PLUGIN_OPTION_BRIEFWRITES", "false"),
                ("ACTUAL_RULES_BRIEF_WRITES", "on"),
            ],
            |ctx| assert!(!ctx.brief_off(false)),
        );
        with(
            &[
                ("ACTUAL_HOOKS", "off"),
                ("CLAUDE_PLUGIN_OPTION_ALLHOOKS", "true"),
            ],
            |ctx| {
                assert!(ctx.hooks_off());
            },
        );
        with(&[("CLAUDE_PLUGIN_OPTION_IMPLCHECK", "false")], |ctx| {
            assert!(ctx.impl_check_off() && !ctx.plan_check_off());
        });
        with(
            &[
                ("ACTUAL_UNATTENDED", "off"),
                ("CLAUDE_PLUGIN_OPTION_UNATTENDED", "true"),
            ],
            |ctx| {
                assert!(!ctx.unattended());
            },
        );
    }

    /// An off switch strict mode ignores counts from neither place it can be
    /// set.
    #[test]
    fn test_switches_leave_out_what_strict_mode_ignores() {
        let read = |env: Option<&'static str>, strict: bool| {
            let config = || {
                Some(crate::config::types::HooksConfig {
                    impl_check: Some(false),
                    ..Default::default()
                })
            };
            let ignores = move |_: &str, value: &str| strict && value == "off";
            switches(move |_| env.map(String::from), config, ignores)("ACTUAL_IMPL_CHECK")
        };
        assert_eq!(read(None, false).as_deref(), Some("off"));
        assert_eq!(read(Some("off"), false).as_deref(), Some("off"));
        assert_eq!(read(Some("on"), false).as_deref(), Some("on"));
        assert_eq!(read(None, true), None);
        assert_eq!(read(Some("off"), true), None);
    }

    /// The program counts, not a path among the arguments, and the walk ends
    /// where a process can't be read.
    #[test]
    fn test_descends_from_actual() {
        let tree = |rows: &'static [(u32, &'static str, u32)]| {
            move |pid: u32| {
                let row = rows.iter().find(|row| row.0 == pid)?;
                Some((row.1.to_string(), row.2))
            }
        };
        let judge = tree(&[(9, "sh", 8), (8, "claude", 7), (7, "actual", 1)]);
        assert!(descends_from_actual(9, judge));
        let shell = tree(&[(9, "sh", 8), (8, "claude", 1), (1, "init", 0)]);
        assert!(!descends_from_actual(9, shell));
        let container = tree(&[(9, "sh", 8), (8, "claude", 0)]);
        assert!(!descends_from_actual(9, container));
        assert!(descends_from_actual(0, tree(&[])));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_process_program_is_not_what_the_arguments_claim() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sleep")
            .arg0("/usr/bin/actual")
            .arg("30")
            .spawn()
            .unwrap();
        let found = process_program(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        let (program, parent) = found.unwrap();
        assert_ne!(program, "actual");
        assert_eq!(parent, std::process::id());
    }

    /// Print mode follows the nearest `claude` above this process, and an
    /// argument after `--` is the prompt, not a flag.
    #[test]
    fn test_print_mode_reads_the_nearest_claude_command_line() {
        let proc = tempfile::tempdir().unwrap();
        let write = |pid: u32, args: &[&str], parent: u32| {
            let dir = proc.path().join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let mut cmdline = args.join("\0");
            cmdline.push('\0');
            std::fs::write(dir.join("cmdline"), cmdline).unwrap();
            std::fs::write(dir.join("status"), format!("Name:\tx\nPPid:\t{parent}\n")).unwrap();
        };
        let me = parent_pid();
        let proc_dir = proc.path().to_str().unwrap().to_string();
        let check = |claude: &[&str]| {
            write(me, &["bash", "actual-hook.sh"], 4242);
            write(4242, claude, 1);
            with(&[("ACTUAL_HOOK_PROC_DIR", &proc_dir)], |ctx| {
                ctx.print_mode()
            })
        };
        assert!(check(&["/usr/bin/claude", "-p", "fix it"]));
        assert!(!check(&["/usr/bin/claude", "--", "-p"]));
        assert!(!check(&["/usr/bin/claude", "--resume"]));
        assert!(check(&["node", "/x/claude.js", "--print"]));
    }

    /// The config switches a check off whatever the plugin's setting says,
    /// a setting saved as off still counts when the config says on, and an
    /// `ACTUAL_*` variable beats both.
    #[test]
    fn test_config_switches_sit_under_the_variables() {
        use crate::config::types::HooksConfig;
        let config = HooksConfig {
            impl_check: Some(false),
            plan_check: Some(true),
            unattended: Some(true),
            ..HooksConfig::default()
        };
        let check = |pairs: &[(&str, &str)], body: &dyn Fn(&Ctx) -> bool| {
            let env = env(pairs);
            let var = |name: &str| env(name).or_else(|| config.as_var(name).map(String::from));
            body(&Ctx::new(
                HookHostName::ClaudeCode,
                &var,
                PathBuf::from("/"),
            ))
        };
        assert!(check(&[("CLAUDE_PLUGIN_OPTION_IMPLCHECK", "true")], &|c| c
            .impl_check_off()));
        assert!(!check(&[("ACTUAL_IMPL_CHECK", "on")], &|c| c.impl_check_off()));
        assert!(check(
            &[("CLAUDE_PLUGIN_OPTION_PLANCHECK", "false")],
            &|c| c.plan_check_off()
        ));
        assert!(!check(&[], &|c| c.plan_check_off() || c.hooks_off()));
        assert!(check(&[], &|c| c.unattended()));
        assert!(!check(&[("ACTUAL_UNATTENDED", "off")], &|c| c.unattended()));
        assert_eq!(
            HooksConfig {
                unattended: Some(false),
                ..Default::default()
            }
            .as_var("ACTUAL_UNATTENDED"),
            None
        );
    }

    #[test]
    fn test_rule_files_counts_only_regular_markdown() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "").unwrap();
        std::fs::write(dir.path().join("B.MD"), "").unwrap();
        std::fs::write(dir.path().join(".hidden.md"), "").unwrap();
        std::fs::write(dir.path().join(".md"), "").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "").unwrap();
        std::fs::create_dir(dir.path().join("folder.md")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("a.md"), dir.path().join("link.md")).unwrap();
        assert_eq!(rule_files(dir.path()), 3);
        assert_eq!(rule_files(&dir.path().join("missing")), 0);
    }
}
