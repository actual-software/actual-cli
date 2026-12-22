//! `actual mcp`: the CLI as a local MCP server over stdio, for an agent or
//! app that wants to run what a person runs with the CLI: check a diff or a
//! plan, list and read the decisions and rules, brief a file, see how
//! enforcement went, check the machine's setup.
//!
//! The plugins' hooks don't come through here: they run `actual hook <kind>`.
//! Every tool here only reads, and says so (`readOnlyHint`); none overrides
//! a rule or makes a decision govern, which stay with a person ([`read_only`]).
//!
//! **Requests run concurrently.** Each `tools/call` gets its own thread, so a
//! listing never waits behind a check that takes minutes. A `notifications/cancelled` stops the cancelled call's command,
//! and with it the model call it made, and drops its answer, as the protocol
//! asks. A signal that ends the server, or the end of its input, which
//! means the client has gone, stops every running command the same way.
//!
//! **Stdout is the protocol.** Before serving, the server keeps the real
//! stdout for itself and points file descriptor 1 at stderr, so a stray
//! `println!` anywhere in shared code lands in the log instead of corrupting
//! a message.
//!
//! **Roots stand in for the working folder.** When the client offers roots,
//! the server asks for them once initialized and again when they change, and
//! a call that names no `repo` runs in the first one.
//!
//! **Long calls report progress.** A call that sends a progress token gets a
//! `notifications/progress` every few seconds until it answers, so a client
//! that resets its timeout on progress waits out a check that takes minutes.
//!
//! **The plugin's skills are its prompts.** They stay in the Actual plugin's
//! repository; the server reads them from the copy of the plugin the CLI
//! keeps for Codex (`<config dir>/codex-plugin/current`), so a client gets
//! the skills of the plugin release installed on the machine, and none when
//! there is no copy. `actual plugin update` brings the copy up to date.
//!
//! Scope: `initialize`, `ping`, `tools/list`, `tools/call`, cancellation,
//! roots, progress, `prompts/list` and `prompts/get`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::error::ActualError;

pub fn exec() -> Result<(), ActualError> {
    #[cfg(unix)]
    stop_on_signals();
    let skills = crate::config::paths::config_dir()
        .map(|dir| super::auto_update::current_copy(&dir).join("skills"))
        .ok();
    serve(
        skills,
        std::io::stdin().lock(),
        protocol_output(),
        call,
        PROGRESS_EVERY,
    );
    Ok(())
}

/// Exit on SIGTERM, SIGINT or SIGHUP only once the running commands are
/// stopped. Each runs in a process group of its own, so a Ctrl-C, or a client
/// ending the server, doesn't reach it: left alone, a check would go on asking
/// its model for an answer nobody reads.
#[cfg(unix)]
fn stop_on_signals() {
    use tokio::signal::unix::{signal, SignalKind};
    let (ready, listening) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
        else {
            return;
        };
        let caught = runtime.block_on(async {
            let mut term = signal(SignalKind::terminate()).ok()?;
            let mut int = signal(SignalKind::interrupt()).ok()?;
            let mut hangup = signal(SignalKind::hangup()).ok()?;
            let _ = ready.send(());
            Some(tokio::select! {
                _ = term.recv() => SignalKind::terminate(),
                _ = int.recv() => SignalKind::interrupt(),
                _ = hangup.recv() => SignalKind::hangup(),
            })
        });
        if let Some(caught) = caught {
            read_only::stop_all();
            std::process::exit(128 + caught.as_raw_value());
        }
    });
    // Wait until it listens, or has given up, before any command can start.
    let _ = listening.recv();
}

/// The process's stdout, kept for the protocol, with descriptor 1 pointed at
/// stderr from here on.
#[cfg(unix)]
fn protocol_output() -> Box<dyn Write + Send> {
    use std::os::fd::FromRawFd;
    // SAFETY: `dup` returns a fresh descriptor this process owns, which the
    // `File` takes over; `dup2` only repoints descriptor 1.
    unsafe {
        let fd = libc::dup(1);
        if fd >= 0 && libc::dup2(2, 1) >= 0 {
            return Box::new(std::fs::File::from_raw_fd(fd));
        }
    }
    Box::new(std::io::stdout())
}

#[cfg(not(unix))]
fn protocol_output() -> Box<dyn Write + Send> {
    Box::new(std::io::stdout())
}

/// One tool call: the neutral answer as JSON text, or an error the client
/// reads as a failed call.
mod read_only;
use read_only::ReadTool;

/// Why a call has no result: a tool this server doesn't have, which is a
/// protocol error, or one that couldn't answer, which is a tool error.
pub(crate) enum Failure {
    Unknown(String),
    Tool(String),
}

fn call(name: &str, arguments: Value) -> Result<Value, Failure> {
    let tool = ReadTool::named(name).ok_or_else(|| {
        Failure::Unknown(format!(
            "Unknown tool: {name}. actual mcp only reads: it has no tool that creates, \
             publishes, accepts, updates or deletes a decision, or overrides a rule. A person \
             does those with the actual CLI."
        ))
    })?;
    tool.run(&arguments).map_err(Failure::Tool)
}

/// How often a call with a progress token says it is still running.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// The id prefix of this server's own `roots/list` requests.
const ROOTS_REQUEST: &str = "actual-roots-";

/// Every tool, each marked read-only, with what it reads in its description.
fn tools() -> Value {
    read_only::TOOLS
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "title": tool.title,
                "description": tool.description,
                "inputSchema": tool.input_schema(),
                "annotations": {"readOnlyHint": true, "destructiveHint": false,
                    "idempotentHint": true, "openWorldHint": tool.open_world},
            })
        })
        .collect()
}

/// The local folders of a `roots/list` result: its `file://` URIs, decoded.
fn root_paths(result: &Value) -> Vec<PathBuf> {
    let decode = |text: &str| {
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let hex = bytes
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            match (bytes[i], hex) {
                (b'%', Some(byte)) => {
                    out.push(byte);
                    i += 3;
                }
                (byte, _) => {
                    out.push(byte);
                    i += 1;
                }
            }
        }
        String::from_utf8(out).ok()
    };
    result["roots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|root| root["uri"].as_str()?.strip_prefix("file://"))
        .filter_map(|path| decode(path.strip_prefix("localhost").unwrap_or(path)))
        .filter(|path| path.starts_with('/'))
        .map(PathBuf::from)
        .collect()
}

type Output = Arc<Mutex<Box<dyn Write + Send>>>;

/// Whether the message was written.
fn send(out: &Output, message: Value) -> bool {
    // One write per message, so nothing can land between its parts.
    let line = format!("{message}\n");
    let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
    out.write_all(line.as_bytes())
        .and_then(|()| out.flush())
        .is_ok()
}

fn reply(out: &Output, id: &Value, result: Value) {
    send(out, json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn error(out: &Output, id: &Value, code: i64, message: &str) {
    send(
        out,
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    );
}

/// A skill of the plugin: its folder's name, the description its
/// `SKILL.md` front matter gives, and the instructions after it.
struct Skill {
    name: String,
    description: String,
    body: String,
}

/// The skills under `dir`, by name; none when it can't be read.
fn skills(dir: &std::path::Path) -> Vec<Skill> {
    #[derive(serde::Deserialize)]
    struct Front {
        description: Option<String>,
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut skills: Vec<Skill> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let text = std::fs::read_to_string(entry.path().join("SKILL.md")).ok()?;
            let rest = text.strip_prefix("---\n")?;
            let end = rest.find("\n---")?;
            let front: Front = crate::yaml::from_str(&rest[..end]).ok()?;
            let body = rest[end + 4..].trim_start_matches(['-', '\n']).to_string();
            Some(Skill {
                name,
                description: front.description.unwrap_or_default().trim().to_string(),
                body,
            })
        })
        .collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

fn prompt_list(dir: Option<&std::path::Path>) -> Value {
    let prompts: Vec<Value> = dir
        .map(skills)
        .unwrap_or_default()
        .into_iter()
        .map(|skill| json!({"name": skill.name, "description": skill.description}))
        .collect();
    json!({ "prompts": prompts })
}

/// A skill as one user message: its instructions, after where its other
/// files are, which they name by relative path.
fn prompt_get(dir: Option<&std::path::Path>, name: &str) -> Option<Value> {
    let dir = dir?;
    let skill = skills(dir).into_iter().find(|skill| skill.name == name)?;
    let text = format!(
        "Follow these instructions from the Actual plugin's {name} skill. Paths in them are relative to {}.\n\n{}",
        dir.join(name).display(),
        skill.body
    );
    Some(json!({
        "description": skill.description,
        "messages": [{"role": "user", "content": {"type": "text", "text": text}}]
    }))
}

/// The protocol versions this server speaks, newest first. A client asking
/// for another gets the newest, and decides whether to go on.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

thread_local! {
    /// Set once the client cancels the call this thread answers.
    static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// True once the client cancelled the call this thread is answering.
pub(super) fn call_cancelled() -> bool {
    CANCEL.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    })
}

/// Serve newline-delimited JSON-RPC from `input` until it ends, then stop the
/// commands still running, since the client that would read their answers has
/// gone, and wait for their calls. The plugin's skills under `skills` are its
/// prompts.
pub(crate) fn serve<F>(
    skills: Option<PathBuf>,
    input: impl BufRead,
    output: Box<dyn Write + Send>,
    call: F,
    progress_every: Duration,
) where
    F: Fn(&str, Value) -> Result<Value, Failure> + Send + Sync + 'static,
{
    let out: Output = Arc::new(Mutex::new(output));
    let call = Arc::new(call);
    // Each call still running, by request id: set when the client cancels it.
    let open = Arc::new(Mutex::new(HashMap::<String, Arc<AtomicBool>>::new()));
    let roots = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let mut client_roots = false;
    let mut roots_asked = 0u64;
    let mut running = Vec::new();
    let mut ask_roots = |out: &Output| {
        roots_asked += 1;
        send(
            out,
            json!({"jsonrpc": "2.0", "id": format!("{ROOTS_REQUEST}{roots_asked}"), "method": "roots/list"}),
        );
    };

    // Bytes, not `lines()`: a line that isn't UTF-8 is one message that can't
    // be parsed, not the end of the input.
    for line in input.split(b'\n') {
        let Ok(line) = line else { break };
        if line.trim_ascii().is_empty() {
            continue;
        }
        running.retain(|worker: &std::thread::JoinHandle<()>| !worker.is_finished());
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            error(&out, &Value::Null, -32700, "Parse error");
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = message.get("id").cloned() else {
            match method {
                "notifications/cancelled" => {
                    if let Some(flag) = params.get("requestId").and_then(|request| {
                        open.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&request.to_string())
                            .cloned()
                    }) {
                        flag.store(true, Ordering::Relaxed);
                    }
                }
                "notifications/initialized" | "notifications/roots/list_changed"
                    if client_roots =>
                {
                    ask_roots(&out)
                }
                _ => {}
            }
            continue;
        };
        match method {
            // A response: only this server's roots requests get one.
            "" => {
                if id.as_str().is_some_and(|id| id.starts_with(ROOTS_REQUEST)) {
                    if let Some(result) = message.get("result") {
                        *roots.lock().unwrap_or_else(|e| e.into_inner()) = root_paths(result);
                    }
                }
            }
            "initialize" => {
                client_roots = params["capabilities"].get("roots").is_some();
                reply(
                    &out,
                    &id,
                    json!({
                        "protocolVersion": params["protocolVersion"]
                            .as_str()
                            .filter(|asked| PROTOCOL_VERSIONS.contains(asked))
                            .unwrap_or(PROTOCOL_VERSIONS[0]),
                        "capabilities": {"tools": {}, "prompts": {}},
                        "serverInfo": {"name": "actual", "version": env!("CARGO_PKG_VERSION")}
                    }),
                )
            }
            "ping" => reply(&out, &id, json!({})),
            "tools/list" => reply(&out, &id, json!({"tools": tools()})),
            "prompts/list" => reply(&out, &id, prompt_list(skills.as_deref())),
            "prompts/get" => {
                let name = params["name"].as_str().unwrap_or_default();
                match prompt_get(skills.as_deref(), name) {
                    Some(prompt) => reply(&out, &id, prompt),
                    None => error(&out, &id, -32602, &format!("Unknown prompt: {name}")),
                }
            }
            "tools/call" => {
                let cancel = Arc::new(AtomicBool::new(false));
                open.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.to_string(), cancel.clone());
                let (out, call, open) = (out.clone(), call.clone(), open.clone());
                let root = roots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .first()
                    .cloned();
                running.push(std::thread::spawn(move || {
                    let name = params["name"].as_str().unwrap_or_default().to_string();
                    let mut arguments = params.get("arguments").cloned().unwrap_or(json!({}));
                    if let (Some(fields), Some(root)) = (arguments.as_object_mut(), root) {
                        fields
                            .entry("repo")
                            .or_insert_with(|| json!(root.display().to_string()));
                    }
                    let token = params["_meta"].get("progressToken").cloned();
                    let (done, finished) = mpsc::channel();
                    let flag = cancel.clone();
                    let worker = std::thread::spawn(move || {
                        CANCEL.with(|cell| *cell.borrow_mut() = Some(flag));
                        let _ = done.send(call(&name, arguments));
                    });
                    let mut ticks = 0u64;
                    let outcome = loop {
                        match finished.recv_timeout(progress_every) {
                            Ok(outcome) => break outcome,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                if let Some(token) = &token {
                                    ticks += 1;
                                    send(
                                        &out,
                                        json!({"jsonrpc": "2.0", "method": "notifications/progress",
                                            "params": {"progressToken": token, "progress": ticks,
                                                "message": "Actual is still checking."}}),
                                    );
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                break Err(Failure::Tool(
                                    "Actual stopped before it answered.".to_string(),
                                ))
                            }
                        }
                    };
                    let _ = worker.join();
                    open.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id.to_string());
                    // A cancelled call is never answered.
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let result = match outcome {
                        Ok(result) => result,
                        Err(Failure::Tool(text)) => {
                            json!({"content": [{"type": "text", "text": text}], "isError": true})
                        }
                        Err(Failure::Unknown(message)) => {
                            return error(&out, &id, -32602, &message);
                        }
                    };
                    send(&out, json!({"jsonrpc": "2.0", "id": id, "result": result}));
                }));
            }
            _ => error(&out, &id, -32601, "Method not found"),
        }
    }
    read_only::stop_all();
    for worker in running {
        let _ = worker.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool result of one text.
    fn text(text: &str) -> Value {
        json!({"content": [{"type": "text", "text": text}]})
    }
    use std::time::{Duration, Instant};

    /// A writer the test can read back, which records when each line landed.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<(Instant, Value)>>>);

    impl Write for Lines {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            for line in String::from_utf8_lossy(buf).lines() {
                if let Ok(value) = serde_json::from_str(line) {
                    self.0.lock().unwrap().push((Instant::now(), value));
                }
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn request(id: u64, tool: &str) -> String {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": {}}})
            .to_string()
    }

    /// A slow check stands in for impl-check: a brief sent after it is
    /// answered at once, and a cancelled call is never answered.
    #[test]
    fn test_a_fast_call_does_not_wait_behind_a_slow_one_and_cancelled_calls_stay_silent() {
        let slow = Duration::from_millis(1500);
        let handler = move |name: &str, _: Value| {
            if name == "slow" {
                std::thread::sleep(slow);
            }
            Ok(text(name))
        };
        let input = [
            request(1, "slow"),
            request(2, "fast"),
            request(3, "slow"),
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 3}})
                .to_string(),
        ]
        .join("\n");
        let lines = Lines::default();
        let start = Instant::now();
        serve(
            None,
            input.as_bytes(),
            Box::new(lines.clone()),
            handler,
            Duration::from_secs(60),
        );

        let got = lines.0.lock().unwrap();
        let ids: Vec<u64> = got.iter().map(|(_, v)| v["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, [2, 1], "the fast answer comes first and 3 is dropped");
        assert!(
            got[0].0 - start < slow / 3,
            "the fast call waited behind the slow one"
        );
    }

    /// A client with roots gets asked for them once initialized, and a call
    /// that names no folder runs in the first root; a long call with a
    /// progress token reports progress until it answers.
    #[test]
    fn test_roots_fill_in_the_folder_and_long_calls_report_progress() {
        let handler = |name: &str, arguments: Value| {
            if name == "slow" {
                std::thread::sleep(Duration::from_millis(400));
            }
            Ok(text(arguments["repo"].as_str().unwrap_or("none")))
        };
        let input = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"capabilities": {"roots": {"listChanged": true}}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": "actual-roots-1",
                "result": {"roots": [{"uri": "file:///work/my%20repo"}, {"uri": "file:///other"}]}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "fast", "arguments": {}}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "fast", "arguments": {"repo": "/mine"}}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {"name": "slow", "arguments": {}, "_meta": {"progressToken": "t"}}}),
        ]
        .map(|m| m.to_string())
        .join("\n");
        let lines = Lines::default();
        serve(
            None,
            input.as_bytes(),
            Box::new(lines.clone()),
            handler,
            Duration::from_millis(100),
        );
        let got: Vec<Value> = lines
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, v)| v.clone())
            .collect();
        assert_eq!(got[1]["method"], "roots/list", "{got:?}");
        let answer = |id: u64| {
            got.iter()
                .find(|m| m["id"] == id)
                .map(|m| m["result"]["content"][0]["text"].clone())
        };
        assert_eq!(answer(2), Some(json!("/work/my repo")));
        assert_eq!(
            answer(3),
            Some(json!("/mine")),
            "a folder the call names wins"
        );
        let progress: Vec<&Value> = got
            .iter()
            .filter(|m| m["method"] == "notifications/progress")
            .collect();
        assert!(progress.len() >= 2, "{progress:?}");
        assert!(progress.iter().all(|m| m["params"]["progressToken"] == "t"));
        let last_progress = got
            .iter()
            .rposition(|m| m["method"] == "notifications/progress");
        let slow_answer = got.iter().position(|m| m["id"] == 4);
        assert!(last_progress < slow_answer, "no progress after the answer");
    }

    /// The plugin copy's skills are the prompts, with their descriptions
    /// and instructions; a folder without a readable SKILL.md is none, and
    /// with no copy there are none.
    #[test]
    fn test_the_plugins_skills_are_its_prompts() {
        let copy = tempfile::tempdir().unwrap();
        let skill = |name: &str, text: &str| {
            std::fs::create_dir_all(copy.path().join(name)).unwrap();
            std::fs::write(copy.path().join(name).join("SKILL.md"), text).unwrap();
        };
        skill("adr-draft", "---\nname: adr-draft\ndescription: >-\n  Draft an ADR\n  with the user.\n---\n\n# Draft\n\nRun scripts/x.sh.\n");
        skill(
            "actual",
            "---\nname: actual\ndescription: The CLI companion.\n---\n# Actual\n",
        );
        skill("broken", "no front matter\n");
        let input = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "prompts/list"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "prompts/get", "params": {"name": "adr-draft"}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "prompts/get", "params": {"name": "../actual"}}),
        ]
        .map(|m| m.to_string())
        .join("\n");
        let lines = Lines::default();
        let handler = |_: &str, _: Value| Ok(text(""));
        serve(
            Some(copy.path().to_path_buf()),
            input.as_bytes(),
            Box::new(lines.clone()),
            handler,
            Duration::from_secs(60),
        );
        let got: Vec<Value> = lines
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, v)| v.clone())
            .collect();
        assert_eq!(
            got[0]["result"]["prompts"],
            json!([{"name": "actual", "description": "The CLI companion."},
                   {"name": "adr-draft", "description": "Draft an ADR with the user."}])
        );
        let text = got[1]["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap();
        assert!(
            text.contains(&copy.path().join("adr-draft").display().to_string()),
            "{text}"
        );
        assert!(text.ends_with("# Draft\n\nRun scripts/x.sh.\n"), "{text}");
        assert!(!text.contains("name: adr-draft"), "no front matter");
        assert_eq!(got[2]["error"]["code"], -32602);
        assert_eq!(prompt_list(None), json!({"prompts": []}));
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

    /// Every tool is marked read-only, is named as nothing that writes, and
    /// says in its description that it writes nothing; only those that ask a
    /// model or Actual AI are open-world.
    #[test]
    fn test_every_tool_reads_and_says_so() {
        let tools = tools();
        let tools = tools.as_array().unwrap();
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            assert_eq!(tool["annotations"]["readOnlyHint"], true, "{name}");
            assert_eq!(tool["annotations"]["destructiveHint"], false, "{name}");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{name}");
            assert!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .contains("Writes nothing"),
                "{name}"
            );
            assert!(
                WRITING_WORDS.iter().all(|word| !name.contains(word)),
                "{name} sounds like a tool that writes"
            );
        }
        let closed: Vec<&str> = tools
            .iter()
            .filter(|t| t["annotations"]["openWorldHint"] == false)
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(closed, ["rules_list", "adr_list", "rules_brief", "stats"]);
    }

    /// A tool that writes, a hook kind included, is a protocol error; a
    /// write-shaped argument or a path outside the repository is a tool error.
    #[test]
    fn test_writes_and_hooks_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "adr_publish",
            "adr_create",
            "check_override",
            "rules_write",
            "turn_end",
            "before_tool",
        ] {
            match call(name, json!({"repo": dir.path()})) {
                Err(Failure::Unknown(message)) => {
                    assert!(message.contains("only reads"), "{message}")
                }
                _ => panic!("{name} was not refused"),
            }
        }
        let refused = |name: &str, arguments: Value, says: &str| match call(name, arguments) {
            Err(Failure::Tool(message)) => assert!(message.contains(says), "{message}"),
            _ => panic!("{name} took what it should refuse"),
        };
        refused(
            "adr_list",
            json!({"repo": dir.path(), "status": "accepted"}),
            "takes no argument `status`",
        );
        refused("rules_list", json!({"repo": "relative/path"}), "absolute");
        refused(
            "rules_brief",
            json!({"repo": dir.path(), "file": "../outside.rs"}),
            "inside the repository",
        );
        refused(
            "adr_show",
            json!({"repo": dir.path(), "id": "--json"}),
            "a decision's id",
        );
    }
}
