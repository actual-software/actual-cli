//! `actual mcp`: the read-only checks as an MCP server over stdio.
//!
//! # Design
//!
//! A chat agent with no shell (a release channel, a reviewer agent, Claude
//! Desktop) can ask Actual what a coding session's hooks ask it: does this
//! diff or plan follow the repository's decisions, which rules govern here
//! and which are only on disk, which decisions are accepted. The server
//! answers those questions and nothing else.
//!
//! **Read-only by design.** No tool creates, publishes, accepts, updates or
//! deletes a decision, writes a rule file, or overrides a rule: those are a
//! person's decisions (actual-software/actual-plugin#155). The checks still
//! keep what they keep when run from a terminal, in `actual`'s own config
//! directory: the local enforcement log `stats` reads, the scope-index cache
//! and telemetry. Nothing is written in the repository.
//!
//! **Same answers as the CLI.** `impl_check`, `plan_check` and `stats` run
//! this same binary with `--json` and return its report, so a tool answers
//! exactly as the command does. `rules_list` and `adr_list` read files with
//! the functions `rules ls --json` and signed-out `adr list --json` use, and
//! add what those don't say: whether each rule file is committed, and whether
//! each decision governs.
//!
//! **`not_checked` is never a pass.** A check that couldn't run exits 0 from
//! the CLI, like a pass. Each check's result here carries `checked` and
//! `passed`, and its text starts with "NOT CHECKED" in that case.
//!
//! **Transport.** MCP's stdio transport: one JSON-RPC 2.0 message per line
//! on stdin, one reply per line on stdout, logs only on stderr. There is no
//! network listener. It is hand-rolled on `serde_json`, which the CLI already
//! depends on, rather than adding an MCP crate for three methods.
//!
//! **Paths.** Every tool takes `repo`, an absolute path with no `..`, and
//! reads that checkout's `.actual/rules/` and `docs/adr/` only. A
//! `.actual/rules` that resolves outside `repo` (a symlink) is refused, and
//! with `--root` so is a `repo` outside every root.

use std::io::{BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::cli::args::McpArgs;
use crate::error::ActualError;
use crate::rules::uncommitted::{uncommitted_in, uncommitted_note};

/// The MCP protocol versions this server speaks, newest first. A client
/// asking for one of them gets it; any other gets the newest.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The longest message read from a client. A longer line is answered with an
/// error and skipped.
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// The longest plan `plan_check` takes.
const MAX_PLAN_BYTES: usize = 512 * 1024;

/// How long a wrapped command may run before it is stopped. A check calls
/// the configured model, so this is generous.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

/// The tools, every one of them read-only. A test asserts no other tool is
/// ever listed.
pub(crate) const TOOL_NAMES: [&str; 5] = [
    "impl_check",
    "plan_check",
    "rules_list",
    "adr_list",
    "stats",
];

pub fn exec(args: &McpArgs) -> Result<(), ActualError> {
    let exe = std::env::current_exe().map_err(ActualError::IoError)?;
    let server = Server::new(&args.roots, exe)?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    server.serve(stdin.lock(), stdout.lock())
}

/// The server's settings: the roots a `repo` must sit in (any, when empty)
/// and the `actual` binary the checks run.
pub(crate) struct Server {
    roots: Vec<PathBuf>,
    exe: PathBuf,
}

/// A JSON-RPC error: its code and message.
type RpcError = (i64, String);

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

impl Server {
    pub(crate) fn new(roots: &[PathBuf], exe: PathBuf) -> Result<Self, ActualError> {
        let roots = roots
            .iter()
            .map(|root| {
                root.canonicalize().map_err(|e| {
                    ActualError::InvalidArgument(format!(
                        "--root {} can't be read: {e}",
                        root.display()
                    ))
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { roots, exe })
    }

    /// Answer each message on `input` on `output` until `input` ends.
    pub(crate) fn serve(
        &self,
        mut input: impl BufRead,
        mut output: impl Write,
    ) -> Result<(), ActualError> {
        loop {
            let mut line = Vec::new();
            let read = input
                .by_ref()
                .take(MAX_MESSAGE_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(ActualError::IoError)?;
            if read == 0 {
                return Ok(());
            }
            let reply = if line.len() > MAX_MESSAGE_BYTES && !line.ends_with(b"\n") {
                // Drop the rest of the oversized line.
                let mut rest = Vec::new();
                input
                    .read_until(b'\n', &mut rest)
                    .map_err(ActualError::IoError)?;
                Some(error_reply(
                    Value::Null,
                    (
                        INVALID_REQUEST,
                        format!("message longer than {MAX_MESSAGE_BYTES} bytes"),
                    ),
                ))
            } else {
                self.reply_to(&line)
            };
            if let Some(reply) = reply {
                writeln!(output, "{reply}").map_err(ActualError::IoError)?;
                output.flush().map_err(ActualError::IoError)?;
            }
        }
    }

    /// The reply to one line, or `None` for a notification or a blank line.
    pub(crate) fn reply_to(&self, line: &[u8]) -> Option<Value> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return None;
        }
        let message: Value = match serde_json::from_slice(line) {
            Ok(message) => message,
            Err(e) => {
                return Some(error_reply(
                    Value::Null,
                    (PARSE_ERROR, format!("not JSON: {e}")),
                ))
            }
        };
        let Some(object) = message.as_object() else {
            return Some(error_reply(
                Value::Null,
                (INVALID_REQUEST, "expected one JSON-RPC object".to_string()),
            ));
        };
        let method = object.get("method").and_then(Value::as_str);
        // A notification, such as `notifications/initialized`, has no reply;
        // so has a client's reply to a request, which this server never makes.
        let id = object.get("id")?.clone();
        let Some(method) = method else {
            return Some(error_reply(
                id,
                (INVALID_REQUEST, "missing method".to_string()),
            ));
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => Ok(initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => self.call(&params),
            other => Err((METHOD_NOT_FOUND, format!("no method {other}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => error_reply(id, error),
        })
    }

    /// `tools/call`: an unknown tool is a protocol error; a tool that can't
    /// do what was asked answers with `isError`.
    fn call(&self, params: &Value) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((INVALID_PARAMS, "tools/call needs a tool name".to_string()))?;
        if !TOOL_NAMES.contains(&name) {
            return Err((
                INVALID_PARAMS,
                format!(
                    "no tool {name}. actual mcp is read-only: it checks and lists, and has no \
                     tool that creates, publishes, accepts, updates or deletes a decision or \
                     overrides a rule. A person does those with the actual CLI."
                ),
            ));
        }
        let empty = Map::new();
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(arguments)) => arguments,
            Some(_) => return Err((INVALID_PARAMS, "arguments must be an object".to_string())),
        };
        Ok(match self.run_tool(name, arguments) {
            Ok(result) => result,
            Err(message) => tool_error(&message),
        })
    }

    fn run_tool(&self, name: &str, arguments: &Map<String, Value>) -> Result<Value, String> {
        let allowed: &[&str] = match name {
            "impl_check" => &["repo", "base"],
            "plan_check" => &["repo", "plan"],
            "stats" => &["repo", "since"],
            _ => &["repo"],
        };
        if let Some(extra) = arguments
            .keys()
            .find(|key| !allowed.contains(&key.as_str()))
        {
            return Err(format!(
                "{name} takes no argument `{extra}`; it takes {}. It only reads.",
                allowed.join(", ")
            ));
        }
        let repo = self.repo(arguments)?;
        match name {
            "impl_check" => self.impl_check(&repo, optional_str(arguments, "base")?),
            "plan_check" => self.plan_check(&repo, required_str(arguments, "plan")?),
            "rules_list" => rules_list(&repo),
            "adr_list" => adr_list(&repo),
            _ => self.stats(&repo, optional_str(arguments, "since")?),
        }
    }

    /// The checkout `repo` names, refused unless it is an absolute path with
    /// no `..`, a directory, inside a `--root` when there are any, and its
    /// `.actual/rules` (when present) inside it.
    fn repo(&self, arguments: &Map<String, Value>) -> Result<PathBuf, String> {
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
        if !self.roots.is_empty() && !self.roots.iter().any(|root| repo.starts_with(root)) {
            return Err(format!(
                "repo `{given}` is outside the folders this server serves ({})",
                self.roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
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

    fn impl_check(&self, repo: &Path, base: Option<&str>) -> Result<Value, String> {
        let diff = match base {
            None => None,
            Some(base) => {
                verify_base(repo, base)?;
                let diff = super::impl_check::working_tree_diff_from(repo, base)
                    .map_err(|e| format!("couldn't read the diff from {base}: {e}"))?;
                Some(diff.text.into_bytes())
            }
        };
        let args = ["impl-check", "--repo", path_arg(repo)?, "--json"];
        // With no base, stdin is /dev/null, so impl-check diffs the working
        // tree against HEAD, as it does from a terminal.
        let run = self.run(&args, diff)?;
        check_result(run)
    }

    fn plan_check(&self, repo: &Path, plan: &str) -> Result<Value, String> {
        if plan.trim().is_empty() {
            return Err("plan is empty".to_string());
        }
        if plan.len() > MAX_PLAN_BYTES {
            return Err(format!("plan is longer than {MAX_PLAN_BYTES} bytes"));
        }
        let args = ["plan-check", "--repo", path_arg(repo)?, "--json"];
        let run = self.run(&args, Some(plan.as_bytes().to_vec()))?;
        check_result(run)
    }

    fn stats(&self, repo: &Path, since: Option<&str>) -> Result<Value, String> {
        let since = since.unwrap_or("7d");
        let valid = since == "all"
            || (since.len() <= 8
                && since.len() > 1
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
        let run = self.run(&args, None)?;
        let report = run.json().ok_or_else(|| run.failure("stats"))?;
        Ok(tool_result(
            serde_json::to_string_pretty(&report).unwrap_or_default(),
            report,
        ))
    }

    /// Run this binary with `args`, `stdin` on its standard input (or
    /// /dev/null), and stop it after [`COMMAND_TIMEOUT`].
    fn run(&self, args: &[&str], stdin: Option<Vec<u8>>) -> Result<Run, String> {
        let mut child = Command::new(&self.exe)
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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
                Ok(None) if started.elapsed() < COMMAND_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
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
}

/// What a wrapped command printed and how it exited.
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    /// Its standard output as one JSON object, when it is one.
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
    let mut summary = match status.as_str() {
        "not_checked" => format!("NOT CHECKED, so this is not a pass: {detail}"),
        "conforming" if partial => {
            "Conforming as far as it was judged, but not every rule that applied was judged, so \
             this is not a full pass."
                .to_string()
        }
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
    let uncommitted: Vec<String> = report["uncommitted_rules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str().map(str::to_string))
        .collect();
    if let Some(note) = uncommitted_note(&uncommitted) {
        summary.push_str(&format!("\n{note}"));
    }
    if let Some(object) = report.as_object_mut() {
        object.insert("checked".to_string(), json!(checked));
        object.insert("passed".to_string(), json!(passed));
        object.insert("exit_code".to_string(), json!(run.code));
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
    let mut listed: Value = serde_json::from_str(&super::rules::render_json(&report, repo))
        .map_err(|e| e.to_string())?;
    let uncommitted = uncommitted_in(repo, &report.rules_dir).map(|(top, files)| {
        files
            .iter()
            .filter_map(|file| top.join(file).canonicalize().ok())
            .collect::<Vec<_>>()
    });
    let mut count = 0;
    for document in listed["documents"].as_array_mut().into_iter().flatten() {
        let path = document["path"].as_str().unwrap_or_default();
        let committed = uncommitted.as_ref().map(|uncommitted| {
            let here = repo.join(path).canonicalize().unwrap_or_default();
            !uncommitted.contains(&here)
        });
        count += usize::from(committed == Some(false));
        if let Some(object) = document.as_object_mut() {
            object.insert("committed".to_string(), json!(committed));
        }
    }
    if let Some(object) = listed.as_object_mut() {
        object.insert("git".to_string(), json!(uncommitted.is_some()));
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
    let decisions: Vec<Value> = super::adr::decision_files(repo)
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
        "isError": false,
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true,
    })
}

fn error_reply(id: Value, (code, message): RpcError) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn initialize(params: &Value) -> Value {
    let asked = params["protocolVersion"].as_str().unwrap_or_default();
    let version = PROTOCOL_VERSIONS
        .iter()
        .find(|version| **version == asked)
        .unwrap_or(&PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "actual",
            "title": "Actual",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": "Read-only checks of a repository against its architecture decisions. \
            Every tool takes `repo`, the repository's absolute path. A check whose `checked` is \
            false did not run and is not a pass. Nothing here can create, publish, accept or \
            change a decision, or override a rule: a person does that with the actual CLI.",
    })
}

/// The tool definitions `tools/list` returns. Every one is read-only.
fn tools() -> Vec<Value> {
    let repo = json!({
        "type": "string",
        "description": "The repository's absolute path. Its .actual/rules/ and docs/adr/ are read.",
    });
    let read_only = |open_world: bool| {
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": open_world,
        })
    };
    vec![
        json!({
            "name": "impl_check",
            "title": "Check a diff against the decisions",
            "description": "Runs `actual impl-check --json` on the repository's working-tree \
                diff: against HEAD, or against `base` (a branch, tag or commit) to check a whole \
                branch. Returns each rule's verdict. `checked` false means the check did not run \
                (no runner, nothing to check, a judge failure) and is NOT a pass; `passed` is \
                true only when every applicable rule was judged and none was violated. Asks the \
                model actual is configured to use.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo,
                    "base": { "type": "string", "description": "Diff from this commit instead of HEAD, e.g. main." },
                },
                "required": ["repo"],
                "additionalProperties": false,
            },
            "annotations": read_only(true),
        }),
        json!({
            "name": "plan_check",
            "title": "Check a plan against the decisions",
            "description": "Runs `actual plan-check --json` on plan text. Returns each rule's \
                verdict, with `checked` and `passed` as impl_check. Asks the model actual is \
                configured to use.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo,
                    "plan": { "type": "string", "description": "The implementation plan to check." },
                },
                "required": ["repo", "plan"],
                "additionalProperties": false,
            },
            "annotations": read_only(true),
        }),
        json!({
            "name": "rules_list",
            "title": "List the rule files",
            "description": "Lists the rule files under .actual/rules/ as `actual rules ls --json` \
                does (rule ids, levels, scope, file), each with `committed`: false for a file no \
                commit holds as it is, which governs the checks all the same.",
            "inputSchema": {
                "type": "object",
                "properties": { "repo": repo },
                "required": ["repo"],
                "additionalProperties": false,
            },
            "annotations": read_only(false),
        }),
        json!({
            "name": "adr_list",
            "title": "List the decisions",
            "description": "Lists the decisions under docs/adr/: id, title, status (accepted, \
                draft, superseded, ...) and `governs`, whether an active rule file under \
                .actual/rules/ enforces it now.",
            "inputSchema": {
                "type": "object",
                "properties": { "repo": repo },
                "required": ["repo"],
                "additionalProperties": false,
            },
            "annotations": read_only(false),
        }),
        json!({
            "name": "stats",
            "title": "How enforcement went",
            "description": "Runs `actual stats --json` for the repository: gate rounds, blocks, \
                breaches and overrides per decision, from this machine's local logs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo,
                    "since": { "type": "string", "description": "24h, 7d, 4w or all. Defaults to 7d." },
                },
                "required": ["repo"],
                "additionalProperties": false,
            },
            "annotations": read_only(false),
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn server(roots: &[PathBuf]) -> Server {
        Server::new(roots, PathBuf::from("/nonexistent/actual")).unwrap()
    }

    fn ask(server: &Server, message: Value) -> Value {
        server
            .reply_to(message.to_string().as_bytes())
            .expect("a request gets a reply")
    }

    fn call(server: &Server, name: &str, arguments: Value) -> Value {
        ask(
            server,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": name, "arguments": arguments}}),
        )
    }

    /// The words a tool that writes would carry in its name.
    const WRITING_WORDS: [&str; 12] = [
        "create",
        "publish",
        "accept",
        "update",
        "delete",
        "write",
        "override",
        "reject",
        "normalize",
        "refresh",
        "push",
        "set",
    ];

    #[test]
    fn tools_list_holds_only_read_only_tools() {
        let reply = ask(
            &server(&[]),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        );
        let tools = reply["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOL_NAMES);
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            assert_eq!(tool["annotations"]["readOnlyHint"], true, "{name}");
            assert_eq!(tool["annotations"]["destructiveHint"], false, "{name}");
            assert!(
                WRITING_WORDS.iter().all(|word| !name.contains(word)),
                "{name} sounds like a tool that writes"
            );
            assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{name}");
            assert!(
                tool["inputSchema"]["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("repo")),
                "{name}"
            );
        }
    }

    #[test]
    fn a_tool_that_writes_is_refused() {
        let dir = tempdir().unwrap();
        let server = server(&[]);
        for name in ["adr_publish", "adr_create", "check_override", "rules_write"] {
            let reply = call(&server, name, json!({"repo": dir.path()}));
            assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{reply}");
            assert!(
                reply["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("read-only"),
                "{reply}"
            );
        }
        // A write-shaped argument on a read-only tool is refused too.
        let reply = call(
            &server,
            "adr_list",
            json!({"repo": dir.path(), "status": "accepted"}),
        );
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("takes no argument `status`"));
    }

    #[test]
    fn repo_must_be_an_absolute_path_inside_the_roots() {
        let served = tempdir().unwrap();
        let other = tempdir().unwrap();
        let inside = served.path().join("app");
        std::fs::create_dir_all(&inside).unwrap();
        let server = server(&[served.path().to_path_buf()]);
        let refused = |repo: Value, says: &str| {
            let reply = call(&server, "rules_list", json!({ "repo": repo }));
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(says), "{text}");
        };
        refused(json!("relative/path"), "absolute path");
        refused(
            json!(format!("{}/app/../app", served.path().display())),
            "`..`",
        );
        refused(json!(other.path()), "outside the folders");
        refused(json!(served.path().join("missing")), "not a directory");
        refused(json!(7), "must be a string");
        refused(Value::Null, "`repo` is required");
        let reply = call(&server, "rules_list", json!({ "repo": inside }));
        assert_eq!(reply["result"]["isError"], false, "{reply}");
    }

    #[cfg(unix)]
    #[test]
    fn a_rules_folder_that_leaves_the_repo_is_refused() {
        let repo = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".actual")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), repo.path().join(".actual/rules")).unwrap();
        let reply = call(&server(&[]), "adr_list", json!({ "repo": repo.path() }));
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("resolves outside repo"));
    }

    #[test]
    fn the_protocol_answers_requests_and_ignores_notifications() {
        let server = server(&[]);
        let init = ask(
            &server,
            json!({"jsonrpc": "2.0", "id": "a", "method": "initialize",
                   "params": {"protocolVersion": "2025-06-18", "capabilities": {}}}),
        );
        assert_eq!(init["id"], "a");
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], "actual");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        let newest = ask(
            &server,
            json!({"jsonrpc": "2.0", "id": 2, "method": "initialize",
                   "params": {"protocolVersion": "1999-01-01"}}),
        );
        assert_eq!(newest["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
        assert_eq!(
            server.reply_to(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            None
        );
        assert_eq!(server.reply_to(b"   \n"), None);
        let ping = ask(
            &server,
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        );
        assert_eq!(ping["result"], json!({}));
        let unknown = ask(
            &server,
            json!({"jsonrpc": "2.0", "id": 4, "method": "resources/list"}),
        );
        assert_eq!(unknown["error"]["code"], METHOD_NOT_FOUND);
        let garbage = server.reply_to(b"{not json").unwrap();
        assert_eq!(garbage["error"]["code"], PARSE_ERROR);
        let batch = server.reply_to(b"[]").unwrap();
        assert_eq!(batch["error"]["code"], INVALID_REQUEST);
    }

    #[test]
    fn serve_answers_line_by_line_and_skips_an_oversized_line() {
        let server = server(&[]);
        let mut input = Vec::new();
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
        input.extend(std::iter::repeat_n(b'x', MAX_MESSAGE_BYTES + 10));
        input.extend_from_slice(b"\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
        let mut output = Vec::new();
        server.serve(&input[..], &mut output).unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 3, "{replies:?}");
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[1]["error"]["code"], INVALID_REQUEST);
        assert_eq!(replies[2]["id"], 2);
    }

    fn run(code: i32, stdout: Value) -> Run {
        Run {
            code,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    #[test]
    fn not_checked_never_reads_as_a_pass() {
        let result = check_result(run(
            0,
            json!({"status": "not_checked", "detail": "no runner available: none", "documents_selected": 1}),
        ))
        .unwrap();
        assert_eq!(result["structuredContent"]["checked"], false);
        assert_eq!(result["structuredContent"]["passed"], false);
        assert_eq!(result["structuredContent"]["exit_code"], 0);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("NOT CHECKED, so this is not a pass"),
            "{text}"
        );

        let partial = check_result(run(
            0,
            json!({"status": "conforming", "partial": {"judged": 2, "total": 5}}),
        ))
        .unwrap();
        assert_eq!(partial["structuredContent"]["checked"], true);
        assert_eq!(partial["structuredContent"]["passed"], false);

        let odd = check_result(run(0, json!({"status": "something_new"}))).unwrap();
        assert_eq!(odd["structuredContent"]["passed"], false);

        let passed = check_result(run(0, json!({"status": "conforming"}))).unwrap();
        assert_eq!(passed["structuredContent"]["passed"], true);
        assert!(passed["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("PASSED"));

        let conflict = check_result(run(
            1,
            json!({"status": "conflicting", "verdicts": [
                {"rule_id": "R-A-001", "verdict": "conflicting"},
                {"rule_id": "R-A-002", "verdict": "followed"}]}),
        ))
        .unwrap();
        assert_eq!(conflict["isError"], false, "a conflict is an answer");
        assert_eq!(conflict["structuredContent"]["passed"], false);
        assert!(conflict["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("CONFLICTING: violates R-A-001."));

        assert!(check_result(Run {
            code: 2,
            stdout: "not json".to_string(),
            stderr: "boom".to_string(),
        })
        .unwrap_err()
        .contains("boom"));
    }

    #[test]
    fn a_base_must_be_a_plain_revision() {
        let dir = tempdir().unwrap();
        for base in ["", "--output=/tmp/x", "main; rm -rf /", "a b", "$(x)"] {
            assert!(verify_base(dir.path(), base).is_err(), "{base:?}");
        }
        // Plain, but no commit by that name.
        let err = verify_base(dir.path(), "main").unwrap_err();
        assert!(err.contains("is not a commit"), "{err}");
    }
}
