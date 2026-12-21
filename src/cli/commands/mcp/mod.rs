//! `actual mcp`: the CLI as a local MCP server over stdio, for clients that
//! don't have the Actual plugin.
//!
//! The plugins call `actual hook <kind>` directly. This server lists the same
//! tools from [`hook::TOOLS`] and answers each with the same function, in the
//! neutral input and answer, which is also what a remote Actual MCP would
//! serve. Host reply formats are a hook concern and stay out of it.
//!
//! **Requests run concurrently.** Each `tools/call` gets its own thread, so a
//! rule brief with a two-second budget never waits behind a check that takes
//! minutes. A `notifications/cancelled` drops the cancelled call's answer, as
//! the protocol asks.
//!
//! **Stdout is the protocol.** Before serving, the server keeps the real
//! stdout for itself and points file descriptor 1 at stderr, so a stray
//! `println!` anywhere in shared code lands in the log instead of corrupting
//! a message.
//!
//! **Roots stand in for the working folder.** When the client offers roots,
//! the server asks for them once initialized and again when they change, and
//! a call that names no `cwd` runs in the first one.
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

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::cli::commands::hook;
use crate::error::ActualError;

pub fn exec() -> Result<(), ActualError> {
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
/// What the answer's briefs record waits in the delivery until the reply is
/// sent.
mod read_only;
use read_only::ReadTool;

/// Why a call has no result: a tool this server doesn't have, which is a
/// protocol error, or one that couldn't answer, which is a tool error.
pub(crate) enum Failure {
    Unknown(String),
    Tool(String),
}

fn call(name: &str, arguments: Value) -> Result<hook::Delivery<Value>, Failure> {
    if let Some(tool) = ReadTool::named(name) {
        return tool
            .run(&arguments)
            .map(hook::Delivery::new)
            .map_err(Failure::Tool);
    }
    let tool = hook::Tool::named(name).ok_or_else(|| {
        Failure::Unknown(format!(
            "Unknown tool: {name}. actual mcp has no tool that creates, publishes, accepts, \
             updates or deletes a decision, or overrides a rule: a person does those with the \
             actual CLI."
        ))
    })?;
    let answer = hook::answer_json(tool.kind, arguments);
    Ok(answer.map(|answer| text(&serde_json::to_string(&answer).expect("answers serialize"))))
}

/// A tool result of one text.
fn text(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}]})
}

/// How often a call with a progress token says it is still running.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// The id prefix of this server's own `roots/list` requests.
const ROOTS_REQUEST: &str = "actual-roots-";

/// Every tool: the hook kinds, which keep a session's governance and so
/// write, then the read-only tools. Each says in its description what it
/// writes, so a person can turn off the ones they don't want in their client.
fn tools() -> Value {
    let hooks = hook::TOOLS.iter().map(|tool| {
        json!({
            "name": tool.name(),
            "description": tool.description,
            "inputSchema": tool.input_schema(),
            // Every hook kind can refresh the rule files from Actual AI or
            // report telemetry, and the checks ask the configured model.
            "annotations": {"readOnlyHint": false, "destructiveHint": false,
                "idempotentHint": false, "openWorldHint": true},
        })
    });
    let reads = read_only::TOOLS.iter().map(|tool| {
        json!({
            "name": tool.name,
            "title": tool.title,
            "description": tool.description,
            "inputSchema": tool.input_schema(),
            "annotations": {"readOnlyHint": true, "destructiveHint": false,
                "idempotentHint": true, "openWorldHint": tool.open_world},
        })
    });
    hooks.chain(reads).collect()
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

/// Serve newline-delimited JSON-RPC from `input` until it ends, then wait for
/// the calls still running. The plugin's skills under `skills` are its
/// prompts.
pub(crate) fn serve<F>(
    skills: Option<PathBuf>,
    input: impl BufRead,
    output: Box<dyn Write + Send>,
    call: F,
    progress_every: Duration,
) where
    F: Fn(&str, Value) -> Result<hook::Delivery<Value>, Failure> + Send + Sync + 'static,
{
    let out: Output = Arc::new(Mutex::new(output));
    let call = Arc::new(call);
    let cancelled = Arc::new(Mutex::new(HashSet::<String>::new()));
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

    for line in input.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        running.retain(|worker: &std::thread::JoinHandle<()>| !worker.is_finished());
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            error(&out, &Value::Null, -32700, "Parse error");
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = message.get("id").cloned() else {
            match method {
                "notifications/cancelled" => {
                    if let Some(request) = params.get("requestId") {
                        cancelled
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(request.to_string());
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
                        "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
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
                let (out, call, cancelled) = (out.clone(), call.clone(), cancelled.clone());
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
                            .entry("cwd")
                            .or_insert_with(|| json!(root.display().to_string()));
                    }
                    let token = params["_meta"].get("progressToken").cloned();
                    let (done, finished) = mpsc::channel();
                    let worker = std::thread::spawn(move || {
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
                    let was_cancelled = cancelled
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id.to_string());
                    // A cancelled call is never answered, so its briefs
                    // aren't recorded either; nor are those of an answer
                    // that couldn't be written.
                    let answered = |result: Value| {
                        let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
                        if !was_cancelled && send(&out, message) {
                            Ok(())
                        } else {
                            Err(())
                        }
                    };
                    let _ = match outcome {
                        Ok(delivery) => delivery.deliver(|result| answered(result.clone())),
                        Err(Failure::Tool(text)) => answered(
                            json!({"content": [{"type": "text", "text": text}], "isError": true}),
                        ),
                        Err(Failure::Unknown(message)) => {
                            if !was_cancelled {
                                error(&out, &id, -32602, &message);
                            }
                            Ok(())
                        }
                    };
                }));
            }
            _ => error(&out, &id, -32601, "Method not found"),
        }
    }
    for worker in running {
        let _ = worker.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            Ok(hook::Delivery::new(text(name)))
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
            Ok(hook::Delivery::new(text(
                arguments["cwd"].as_str().unwrap_or("none"),
            )))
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
                "params": {"name": "fast", "arguments": {"cwd": "/mine"}}}),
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
        let handler = |_: &str, _: Value| Ok(hook::Delivery::new(text("")));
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

    /// The hook kinds come first, each one `actual hook` takes and marked as
    /// writing; then the five read-only tools, marked read-only and named as
    /// nothing that writes. Every description says what the tool writes.
    #[test]
    fn test_every_tool_says_whether_it_writes() {
        use clap::ValueEnum;
        let tools = tools();
        let tools = tools.as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names[7..],
            [
                "impl_check",
                "plan_check",
                "rules_list",
                "adr_list",
                "stats"
            ]
        );
        for (i, tool) in tools.iter().enumerate() {
            let name = tool["name"].as_str().unwrap();
            let read_only = i >= 7;
            let annotations = &tool["annotations"];
            assert_eq!(annotations["readOnlyHint"], read_only, "{name}");
            assert_eq!(annotations["destructiveHint"], false, "{name}");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{name}");
            let description = tool["description"].as_str().unwrap();
            if read_only {
                assert!(
                    description.ends_with("Writes nothing.")
                        || description.contains("Writes nothing:"),
                    "{name}"
                );
                assert!(
                    WRITING_WORDS.iter().all(|word| !name.contains(word)),
                    "{name} sounds like a tool that writes"
                );
            } else {
                assert!(
                    crate::cli::args::HookKind::from_str(name, false).is_ok(),
                    "{name}"
                );
                assert!(description.contains("Writes"), "{name}");
                assert_eq!(annotations["openWorldHint"], true, "{name}");
            }
        }
        let open: Vec<&str> = tools[7..]
            .iter()
            .filter(|t| t["annotations"]["openWorldHint"] == true)
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            open,
            ["impl_check", "plan_check"],
            "only the checks ask a model"
        );
    }

    /// A tool that writes is a protocol error, a write-shaped argument on a
    /// read-only tool a tool error, and unreadable hook input is never a pass.
    #[test]
    fn test_writes_are_refused_and_failures_are_not_passes() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["adr_publish", "adr_create", "check_override", "rules_write"] {
            match call(name, json!({"repo": dir.path()})) {
                Err(Failure::Unknown(message)) => {
                    assert!(message.contains("a person does those"), "{message}")
                }
                _ => panic!("{name} was not refused"),
            }
        }
        match call(
            "adr_list",
            json!({"repo": dir.path(), "status": "accepted"}),
        ) {
            Err(Failure::Tool(message)) => {
                assert!(message.contains("takes no argument `status`"), "{message}")
            }
            _ => panic!("a write-shaped argument was taken"),
        }
        match call("rules_list", json!({"repo": "relative/path"})) {
            Err(Failure::Tool(message)) => assert!(message.contains("absolute"), "{message}"),
            _ => panic!("a relative repo was taken"),
        }
        let answer = |name: &str, arguments: Value| -> Value {
            let Ok(delivery) = call(name, arguments) else {
                panic!("{name} failed")
            };
            serde_json::from_str(delivery.reply["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        assert_eq!(
            answer(
                "after_tool",
                json!({"tool_kind": "read", "host": "claude-code"})
            )["checked"],
            false,
            "a hook-only field is refused, not ignored"
        );
        assert_eq!(
            answer("before_tool", json!({"tool_kind": "plan"}))["checked"],
            false
        );
    }
}
