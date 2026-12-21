//! `actual mcp`'s tools: the commands a person runs to check a diff or a
//! plan, read the decisions and rules, brief a file, see how enforcement
//! went and check the machine's setup. The checks, `rules_list`, `adr_list`
//! and `stats` and their tests come from @pdej7's #1175.
//!
//! **They write nothing.** Most run this same binary, with `--json` where
//! the command has it, so a tool answers exactly as the command does, with
//! every record that command would keep switched off: the enforcement log,
//! the scope-index cache, telemetry and the update check. Git objects the
//! diff needs land in a throwaway store read alongside the repository's.
//! `rules_list` and `adr_list` only read files. Two writes stay outside
//! Actual's control: the model a check asks may keep its own record of the
//! request, and signed in, a command renews an expired Actual AI sign-in.
//!
//! **Left out on purpose:** anything that overrides a rule or makes a
//! decision govern (`check-override`, `adr create`, `publish`, `accept`,
//! `adr refresh`), which stay with a person.
//!
//! **`not_checked` is never a pass.** A check that couldn't run exits 0 from
//! the CLI, like a pass. Each check's result carries `checked` and `passed`,
//! and its text starts with "NOT CHECKED" in that case.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

/// One read-only tool: its name, what a client is told, and each argument
/// beside `repo`, with what it is.
pub(super) struct ReadTool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    args: &'static [(&'static str, &'static str)],
    required: &'static [&'static str],
    /// Whether it asks the model Actual is configured to use.
    pub open_world: bool,
}

pub(super) const TOOLS: &[ReadTool] = &[
    ReadTool {
        name: "impl_check",
        title: "Check a diff against the decisions",
        description: "Checks the repository's working-tree changes against its rules, as \
`actual impl-check --json` does: since HEAD, or since `base` (a branch, tag or commit) to check \
a whole branch. Returns each rule's verdict. `checked` false means the check did not run and is \
NOT a pass; `passed` is true only when every rule that applied was judged and none was broken. \
Sends the diff to the model Actual is configured to use. Writes nothing: no session record, \
log, cache or telemetry, and nothing in the repository.",
        args: &[(
            "base",
            "Check the changes since this commit instead of HEAD, such as main.",
        )],
        required: &[],
        open_world: true,
    },
    ReadTool {
        name: "plan_check",
        title: "Check a plan against the decisions",
        description: "Checks plan text against the repository's rules, as `actual plan-check \
--json` does. Returns each rule's verdict, with `checked` and `passed` as impl_check. Sends the \
plan to the model Actual is configured to use. Writes nothing: no session record, log, cache or \
telemetry, and nothing in the repository.",
        args: &[("plan", "The implementation plan to check.")],
        required: &["plan"],
        open_world: true,
    },
    ReadTool {
        name: "rules_list",
        title: "List the rule files",
        description: "Lists the rule files under .actual/rules/ as `actual rules ls --json` does \
(rule ids, levels, scope, file), each with `committed`: false for a file no commit holds as it \
is, which governs the checks all the same. Writes nothing.",
        args: &[],
        required: &[],
        open_world: false,
    },
    ReadTool {
        name: "adr_list",
        title: "List the decisions",
        description: "Lists the decisions under docs/adr/: id, title, status (accepted, draft, \
superseded, ...) and `governs`, whether an active rule file under .actual/rules/ enforces it \
now. Writes nothing.",
        args: &[],
        required: &[],
        open_world: false,
    },
    ReadTool {
        name: "adr_show",
        title: "Show a decision",
        description: "Shows one decision with its policies, as `actual adr show --json` does: \
from its file under docs/adr/ signed out, from Actual AI signed in. Writes nothing; signed in, \
it may renew your stored Actual AI sign-in.",
        args: &[("id", "The decision's id, as adr_list gives it.")],
        required: &["id"],
        open_world: true,
    },
    ReadTool {
        name: "adr_check",
        title: "Check the decision files",
        description: "Checks the decision files under docs/adr/ with Actual AI's save rules and \
lists likely duplicates, as `actual adr check --json` does; signed in, it also compares them with \
the repository's decisions in Actual AI. Writes nothing; signed in, it may renew your stored \
Actual AI sign-in.",
        args: &[],
        required: &[],
        open_world: true,
    },
    ReadTool {
        name: "adr_discover",
        title: "Find the ADRs",
        description: "Sorts every ADR under docs/adr/ by state (synced by Actual AI, managed by \
the CLI, stale, or not yet normalized) and lists files elsewhere that read as ADRs, as `actual \
adr discover --json` does. Writes nothing; signed in, it may renew your stored Actual AI \
sign-in.",
        args: &[],
        required: &[],
        open_world: true,
    },
    ReadTool {
        name: "rules_brief",
        title: "Brief a file's rules",
        description: "The rules that govern one file of the repository, as `actual rules brief \
--file` prints them: what to follow before changing it. Writes nothing.",
        args: &[(
            "file",
            "The file, relative to the repository, such as src/api/users.ts.",
        )],
        required: &["file"],
        open_world: false,
    },
    ReadTool {
        name: "doctor",
        title: "Check the setup",
        description: "Checks this machine's setup for Actual, as `actual doctor` does: the CLI, \
the runners and their sign-in, the environment variables, the config file and the plugin's \
switches. Writes nothing; signed in, it may renew your stored Actual AI sign-in.",
        args: &[],
        required: &[],
        open_world: true,
    },
    ReadTool {
        name: "stats",
        title: "How enforcement went",
        description: "Reports how enforcement went in the repository, as `actual stats --json` \
does: gate rounds, blocks, breaches and overrides per decision, from this machine's local logs. \
Writes nothing.",
        args: &[("since", "24h, 7d, 4w or all. Defaults to 7d.")],
        required: &[],
        open_world: false,
    },
];

/// The version gate in front of every command only reads its cache.
const GATE_CACHE_ONLY: (&str, &str) = (crate::version_gate::CACHE_ONLY_ENV, "1");

/// What a check's command keeps, switched off, so a read-only tool writes
/// nothing in Actual's folder.
const NO_RECORDS: [(&str, &str); 5] = [
    (crate::cli::commands::enforcement_log::OFF_SWITCH, "off"),
    GATE_CACHE_ONLY,
    (crate::rules::scope::cache::OFF_SWITCH, "off"),
    ("ACTUAL_NO_TELEMETRY", "1"),
    (crate::update_check::OPT_OUT_ENV, "1"),
];

/// Git's empty blob as a loose object: where it lives in a store, and its
/// bytes, `blob 0\0` compressed as git writes it.
const EMPTY_BLOB: (&str, &[u8]) = (
    "e6/9de29bb2d1d6434b8b29ae775ad8c2e48c5391",
    &[
        0x78, 0x01, 0x4b, 0xca, 0xc9, 0x4f, 0x52, 0x30, 0x60, 0x00, 0x00, 0x09, 0xb0, 0x01, 0xf0,
    ],
);

/// The longest plan `plan_check` takes.
const MAX_PLAN_BYTES: usize = 512 * 1024;

/// How long a check may run before it is stopped. It asks a model, so this
/// is generous.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

/// How many checks, which each ask a model, run at once; more wait their
/// turn, so a busy client doesn't spend the person's quota all at once.
const MAX_CHECKS: usize = 2;

/// The checks running now, and a signal each time one ends.
static CHECKS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// A check's turn to run; dropping it lets the next one go.
struct CheckTurn;

impl CheckTurn {
    /// Wait for a turn, or `None` once the client cancels the call.
    fn take() -> Option<CheckTurn> {
        let (running, ended) = &CHECKS;
        let mut running = running.lock().unwrap_or_else(|e| e.into_inner());
        while *running >= MAX_CHECKS {
            if super::call_cancelled() {
                return None;
            }
            running = ended
                .wait_timeout(running, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *running += 1;
        Some(CheckTurn)
    }
}

impl Drop for CheckTurn {
    fn drop(&mut self) {
        let (running, ended) = &CHECKS;
        *running.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        ended.notify_one();
    }
}

/// The commands running now and whether the server is stopping, with a signal
/// each time a command ends.
static COMMANDS: (Mutex<(usize, bool)>, Condvar) = (Mutex::new((0, false)), Condvar::new());

/// A command's place among those the server waits for before it stops.
struct Running;

impl Running {
    /// `None` once the server is stopping, so nothing new starts.
    fn start() -> Option<Running> {
        let mut state = COMMANDS.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.1 {
            return None;
        }
        state.0 += 1;
        Some(Running)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        COMMANDS.0.lock().unwrap_or_else(|e| e.into_inner()).0 -= 1;
        COMMANDS.1.notify_all();
    }
}

/// True once the server is stopping.
fn stopping() -> bool {
    COMMANDS.0.lock().unwrap_or_else(|e| e.into_inner()).1
}

/// Stop every running command, as a cancel stops one, and start no more.
/// Returns once they have ended, or after a few seconds if one won't.
#[cfg(unix)]
pub(super) fn stop_all() {
    let (state, ended) = &COMMANDS;
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    state.1 = true;
    let _ = ended.wait_timeout_while(state, Duration::from_secs(5), |state| state.0 > 0);
}

/// Stop `child` and everything it started, such as the model it asked.
fn stop(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: kill(2) only sends a signal. The child isn't reaped yet, so
        // its group, which it leads, is still its own.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl ReadTool {
    pub fn named(name: &str) -> Option<&'static ReadTool> {
        TOOLS.iter().find(|tool| tool.name == name)
    }

    pub fn input_schema(&self) -> Value {
        let mut properties = Map::new();
        properties.insert(
            "repo".into(),
            json!({"type": "string", "description": "The repository's absolute path. Defaults to the client's first root."}),
        );
        for (name, description) in self.args {
            properties.insert(
                name.to_string(),
                json!({"type": "string", "description": description}),
            );
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": self.required,
            "additionalProperties": false
        })
    }

    /// The tool's result, or what it couldn't do as a tool error. The server
    /// fills in `repo` from the client's first root when the call names none.
    pub fn run(&self, arguments: &Value) -> Result<Value, String> {
        let empty = Map::new();
        let arguments = match arguments {
            Value::Null => &empty,
            Value::Object(arguments) => arguments,
            _ => return Err("arguments must be an object".into()),
        };
        if let Some(extra) = arguments
            .keys()
            .find(|key| key.as_str() != "repo" && !self.args.iter().any(|(name, _)| name == key))
        {
            let mut takes: Vec<&str> = vec!["repo"];
            takes.extend(self.args.iter().map(|(name, _)| *name));
            return Err(format!(
                "{} takes no argument `{extra}`; it takes {}. It only reads.",
                self.name,
                takes.join(", ")
            ));
        }
        let repo = repo(arguments)?;
        match self.name {
            "impl_check" => impl_check(&repo, optional_str(arguments, "base")?),
            "plan_check" => plan_check(&repo, required_str(arguments, "plan")?),
            "rules_list" => rules_list(&repo),
            "adr_list" => adr_list(&repo),
            "adr_show" => {
                let id = required_str(arguments, "id")?;
                if id.is_empty()
                    || id.starts_with('-')
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                {
                    return Err(format!(
                        "id must be a decision's id from adr_list; got `{id}`"
                    ));
                }
                command(&repo, &["adr", "show", id, "--json"])
            }
            "adr_check" => command(
                &repo,
                &["adr", "check", "--root", path_arg(&repo)?, "--json"],
            ),
            "adr_discover" => command(
                &repo,
                &["adr", "discover", "--root", path_arg(&repo)?, "--json"],
            ),
            "rules_brief" => {
                let file = required_str(arguments, "file")?;
                let path = Path::new(file);
                if path.is_absolute()
                    || file.starts_with('-')
                    || path.components().any(|c| c == Component::ParentDir)
                {
                    return Err(format!(
                        "file must be a path inside the repository, relative to it; got `{file}`"
                    ));
                }
                command(
                    &repo,
                    &["rules", "brief", "--repo", path_arg(&repo)?, "--file", file],
                )
            }
            "doctor" => command(&repo, &["doctor"]),
            _ => stats(&repo, optional_str(arguments, "since")?),
        }
    }
}

/// The checkout `repo` names: an absolute path with no `..` to
/// a directory, whose `.actual/rules`, when present, is inside it.
fn repo(arguments: &Map<String, Value>) -> Result<PathBuf, String> {
    let given = required_str(arguments, "repo")?;
    let path = Path::new(given);
    if !path.is_absolute() {
        return Err(format!("repo must be an absolute path, not `{given}`"));
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(format!("repo must not contain `..`: `{given}`"));
    }
    let repo = path
        .canonicalize()
        .ok()
        .filter(|repo| repo.is_dir())
        .ok_or_else(|| format!("repo `{given}` is not a directory this server can read"))?;
    let rules = crate::rules::rules_dir(&repo);
    if let Ok(resolved) = rules.canonicalize() {
        if !resolved.starts_with(&repo) {
            return Err(format!(
                "{} resolves outside repo `{given}`, so it isn't read",
                rules.display()
            ));
        }
    }
    Ok(repo)
}

fn impl_check(repo: &Path, base: Option<&str>) -> Result<Value, String> {
    let mut args = vec!["impl-check", "--repo", path_arg(repo)?, "--json"];
    if let Some(base) = base {
        verify_base(repo, base)?;
        args.extend(["--base", base]);
    }
    check_result(run(repo, &args, None)?)
}

fn plan_check(repo: &Path, plan: &str) -> Result<Value, String> {
    if plan.trim().is_empty() {
        return Err("plan is empty".into());
    }
    if plan.len() > MAX_PLAN_BYTES {
        return Err(format!("plan is longer than {MAX_PLAN_BYTES} bytes"));
    }
    let args = ["plan-check", "--repo", path_arg(repo)?, "--json"];
    check_result(run(repo, &args, Some(plan.as_bytes().to_vec()))?)
}

fn stats(repo: &Path, since: Option<&str>) -> Result<Value, String> {
    let since = since.unwrap_or("7d");
    let valid = since == "all"
        || (since.len() > 1
            && since.len() <= 8
            && since[..since.len() - 1].bytes().all(|b| b.is_ascii_digit())
            && since.ends_with(['h', 'd', 'w']));
    if !valid {
        return Err(format!(
            "since must be a period such as 24h, 7d or 4w, or all; got `{since}`"
        ));
    }
    let args = [
        "stats",
        "--repo",
        path_arg(repo)?,
        "--since",
        since,
        "--json",
    ];
    let run = run(repo, &args, None)?;
    let report = run.json().ok_or_else(|| run.failure("stats"))?;
    Ok(tool_result(
        serde_json::to_string_pretty(&report).unwrap_or_default(),
        report,
    ))
}

/// A command's report: its JSON, or its text when it prints text. A
/// command that prints nothing failed, and says why on stderr.
fn command(repo: &Path, args: &[&str]) -> Result<Value, String> {
    let run = run(repo, args, None)?;
    if run.stdout.trim().is_empty() {
        return Err(run.failure(&args[..args.len().min(2)].join(" ")));
    }
    Ok(match run.json() {
        Some(report) => tool_result(
            serde_json::to_string_pretty(&report).unwrap_or_default(),
            report,
        ),
        None => json!({"content": [{"type": "text", "text": run.stdout}]}),
    })
}

/// What a command printed and how it exited.
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn json(&self) -> Option<Value> {
        serde_json::from_str::<Value>(&self.stdout)
            .ok()
            .filter(Value::is_object)
    }

    fn failure(&self, command: &str) -> String {
        let said = self.stderr.trim();
        format!(
            "actual {command} exited {} without a report{}",
            self.code,
            if said.is_empty() {
                String::new()
            } else {
                format!(": {said}")
            }
        )
    }
}

/// Run this binary with `args` in `repo`, `stdin` on its standard input (or
/// /dev/null), with its records off. Stop it, and what it started, after
/// [`COMMAND_TIMEOUT`], or once the client cancels the call or the server is
/// told to stop.
fn run(repo: &Path, args: &[&str], stdin: Option<Vec<u8>>) -> Result<Run, String> {
    let _turn = if matches!(args[0], "impl-check" | "plan-check") {
        Some(CheckTurn::take().ok_or_else(|| "cancelled".to_string())?)
    } else {
        None
    };
    let _running = Running::start().ok_or_else(|| "cancelled".to_string())?;
    // `doctor` writes nothing on its own, and reports the switches it finds,
    // so it runs with the person's own, except that the version gate in
    // front of it only reads its cache.
    let records = if args[0] == "doctor" {
        std::slice::from_ref(&GATE_CACHE_ONLY)
    } else {
        &NO_RECORDS[..]
    };
    let exe = std::env::current_exe().map_err(|e| format!("couldn't find actual: {e}"))?;
    let objects =
        tempfile::tempdir().map_err(|e| format!("couldn't make a scratch folder: {e}"))?;
    let mut command = Command::new(exe);
    command
        .args(args)
        .envs(records.iter().copied())
        // No `git status` may refresh the index, which is a write.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(repo);
    // Git stores what the diff adds, the empty blob each new file stands
    // for, in the scratch store, and reads the repository's own. An object
    // git would write but finds already stored it touches instead, in the
    // first store that has it, so the scratch store starts with that blob.
    if let Some(store) = git_objects(repo) {
        let info = objects.path().join("info");
        let blob = objects.path().join(EMPTY_BLOB.0);
        std::fs::create_dir_all(&info)
            .and_then(|()| {
                std::fs::write(info.join("alternates"), format!("{}\n", store.display()))
            })
            .and_then(|()| std::fs::create_dir_all(blob.parent().expect("a folder")))
            .and_then(|()| std::fs::write(&blob, EMPTY_BLOB.1))
            .map_err(|e| format!("couldn't make a scratch git store: {e}"))?;
        command.env(
            crate::cli::commands::impl_check::SCRATCH_OBJECTS,
            objects.path(),
        );
    }
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own group, so stopping it reaches the model it asks too.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .spawn()
        .map_err(|e| format!("couldn't run actual {}: {e}", args[0]))?;
    let writer = stdin.and_then(|bytes| {
        let mut pipe = child.stdin.take()?;
        Some(std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        }))
    });
    let stdout = read_in_thread(child.stdout.take());
    let stderr = read_in_thread(child.stderr.take());
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if super::call_cancelled() || stopping() => {
                stop(&mut child);
                return Err("cancelled".to_string());
            }
            Ok(None) if started.elapsed() < COMMAND_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                stop(&mut child);
                return Err(format!(
                    "actual {} took longer than {} seconds and was stopped",
                    args[0],
                    COMMAND_TIMEOUT.as_secs()
                ));
            }
            Err(e) => return Err(format!("couldn't wait for actual {}: {e}", args[0])),
        }
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    Ok(Run {
        code: status.code().unwrap_or(-1),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// The repository's object store, when `repo` is in a git checkout.
fn git_objects(repo: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let store = String::from_utf8(output.stdout).ok()?;
    Some(PathBuf::from(store.trim_end_matches(['\n', '\r'])))
}

fn read_in_thread(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    })
}

/// A check's report with `checked` and `passed` beside its `status`, and a
/// first line that says plainly what it means: a check that didn't run is
/// "NOT CHECKED", never a pass. A conflict is an answer, not a tool error.
fn check_result(run: Run) -> Result<Value, String> {
    let mut report = run.json().ok_or_else(|| run.failure("check"))?;
    let status = report["status"].as_str().unwrap_or_default().to_string();
    let partial = report.get("partial").is_some();
    let checked = !status.is_empty() && status != "not_checked";
    let passed = status == "conforming" && !partial;
    let detail = report["detail"].as_str().unwrap_or_default();
    let summary = match status.as_str() {
        "not_checked" => format!("NOT CHECKED, so this is not a pass: {detail}"),
        "conforming" if partial => "Conforming as far as it was judged, but not every rule that \
applied was judged, so this is not a full pass."
            .to_string(),
        "conforming" => "PASSED: no selected rule was violated.".to_string(),
        "requires_decision" => {
            "REQUIRES A DECISION: a rule needs a person's call before this can pass.".to_string()
        }
        "conflicting" => {
            let ids: Vec<&str> = report["verdicts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["verdict"] == "conflicting")
                .filter_map(|v| v["rule_id"].as_str())
                .collect();
            format!("CONFLICTING: violates {}.", ids.join(", "))
        }
        other => format!("Unrecognized status `{other}`: treat it as not a pass."),
    };
    if let Some(object) = report.as_object_mut() {
        object.insert("checked".into(), json!(checked));
        object.insert("passed".into(), json!(passed));
        object.insert("exit_code".into(), json!(run.code));
    }
    let text = format!(
        "{summary}\n\n{}",
        serde_json::to_string_pretty(&report).unwrap_or_default()
    );
    Ok(tool_result(text, report))
}

/// The rule files under `repo`'s `.actual/rules/`, as `rules ls --json`
/// lists them, each with `committed`: whether a commit holds it as it is
/// (`null` outside a git checkout).
fn rules_list(repo: &Path) -> Result<Value, String> {
    let report = crate::rules::load_rule_set(repo).map_err(|e| e.to_string())?;
    let mut listed: Value =
        serde_json::from_str(&crate::cli::commands::rules::render_json(&report, repo))
            .map_err(|e| e.to_string())?;
    let uncommitted = uncommitted(repo, &report.rules_dir);
    let mut count = 0;
    for document in listed["documents"].as_array_mut().into_iter().flatten() {
        let here = repo
            .join(document["path"].as_str().unwrap_or_default())
            .canonicalize()
            .unwrap_or_default();
        let committed = uncommitted
            .as_ref()
            .map(|uncommitted| !uncommitted.contains(&here));
        count += usize::from(committed == Some(false));
        if let Some(object) = document.as_object_mut() {
            object.insert("committed".into(), json!(committed));
        }
    }
    if let Some(object) = listed.as_object_mut() {
        object.insert("git".into(), json!(uncommitted.is_some()));
    }
    let documents = listed["documents"].as_array().map_or(0, Vec::len);
    let summary = match &uncommitted {
        None => {
            format!("{documents} rule files; not a git checkout, so none is known to be committed.")
        }
        Some(_) => format!("{documents} rule files, {count} of them not committed."),
    };
    Ok(tool_result(
        format!(
            "{summary}\n\n{}",
            serde_json::to_string_pretty(&listed).unwrap_or_default()
        ),
        listed,
    ))
}

/// The rule files under `rules_dir` that no commit holds as they are: new,
/// changed, staged or ignored. `None` outside a git checkout. Git is told
/// not to refresh its index, which would be a write.
fn uncommitted(repo: &Path, rules_dir: &Path) -> Option<Vec<PathBuf>> {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("--no-optional-locks")
            .arg("-C")
            .arg(repo)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    let top = git(&["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(String::from_utf8(top).ok()?.trim_end_matches(['\n', '\r']));
    let rules = rules_dir.to_str()?;
    let status = git(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignored=traditional",
        "--no-renames",
        "--",
        rules,
    ])?;
    Some(
        status
            .split(|byte| *byte == 0)
            .filter(|entry| entry.len() > 3)
            .filter_map(|entry| std::str::from_utf8(&entry[3..]).ok())
            .filter(|path| path.ends_with(".md"))
            .filter_map(|path| top.join(path).canonicalize().ok())
            .collect(),
    )
}

/// The decision files under `repo`'s `docs/adr/`, each with whether an
/// active rule file under `.actual/rules/` enforces it now.
fn adr_list(repo: &Path) -> Result<Value, String> {
    let rules = crate::rules::load_rule_set(repo).map_err(|e| e.to_string())?;
    let governing: Vec<(String, String)> = rules
        .documents
        .iter()
        .filter(|doc| doc.is_active())
        .filter_map(|doc| {
            let id = doc.meta.as_ref()?.adr_id.clone()?;
            let path = doc
                .source_path
                .strip_prefix(repo)
                .unwrap_or(&doc.source_path)
                .display()
                .to_string();
            Some((id, path))
        })
        .collect();
    let decisions: Vec<Value> = crate::cli::commands::adr::decision_files(repo)
        .into_iter()
        .map(|decision| {
            let id = decision["id"].as_str().unwrap_or_default().to_string();
            let rule_file = governing
                .iter()
                .find(|(adr_id, _)| *adr_id == id)
                .map(|(_, path)| path.clone());
            json!({
                "id": id,
                "title": decision["title"],
                "status": decision["status"],
                "state": decision["state"],
                "file": decision["file"],
                "governs": rule_file.is_some(),
                "rule_file": rule_file,
                "policies": decision["policies"],
            })
        })
        .collect();
    let governs = decisions.iter().filter(|d| d["governs"] == true).count();
    let listed = json!({ "total": decisions.len(), "decisions": decisions });
    Ok(tool_result(
        format!(
            "{} decisions under docs/adr/, {governs} of them enforced by a rule file now.\n\n{}",
            listed["total"],
            serde_json::to_string_pretty(&listed).unwrap_or_default()
        ),
        listed,
    ))
}

/// Refuse a `base` that isn't a plain revision naming a commit in `repo`.
fn verify_base(repo: &Path, base: &str) -> Result<(), String> {
    let plain = !base.is_empty()
        && base.len() <= 200
        && !base.starts_with('-')
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/@^~-".contains(&b));
    if !plain {
        return Err(format!(
            "base must be a branch, tag or commit such as main or HEAD~3; got `{base}`"
        ));
    }
    let found = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{base}^{{commit}}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if found {
        Ok(())
    } else {
        Err(format!(
            "base `{base}` is not a commit in {}",
            repo.display()
        ))
    }
}

fn path_arg(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", path.display()))
}

fn required_str<'a>(arguments: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    optional_str(arguments, key)?.ok_or_else(|| format!("`{key}` is required"))
}

fn optional_str<'a>(
    arguments: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn tool_result(text: String, structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
    })
}
