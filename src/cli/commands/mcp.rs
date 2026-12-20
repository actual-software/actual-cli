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
//! Scope: `initialize`, `ping`, `tools/list`, `tools/call` and cancellation.
//! No roots or progress yet.

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::cli::commands::hook;
use crate::error::ActualError;

pub fn exec() -> Result<(), ActualError> {
    serve(std::io::stdin().lock(), protocol_output(), call);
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
fn call(name: &str, arguments: Value) -> Result<String, String> {
    let tool = hook::Tool::named(name).ok_or_else(|| format!("Unknown tool: {name}"))?;
    let answer = hook::answer_json(tool.kind, arguments);
    Ok(hook::render(tool.kind, None, &answer))
}

fn tools() -> Value {
    hook::TOOLS
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name(),
                "description": tool.description,
                "inputSchema": hook::input_schema(),
                "annotations": {"readOnlyHint": true}
            })
        })
        .collect()
}

type Output = Arc<Mutex<Box<dyn Write + Send>>>;

fn send(out: &Output, message: Value) {
    let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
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

/// Serve newline-delimited JSON-RPC from `input` until it ends, then wait for
/// the calls still running.
pub(crate) fn serve<F>(input: impl BufRead, output: Box<dyn Write + Send>, call: F)
where
    F: Fn(&str, Value) -> Result<String, String> + Send + Sync + 'static,
{
    let out: Output = Arc::new(Mutex::new(output));
    let call = Arc::new(call);
    let cancelled = Arc::new(Mutex::new(HashSet::<String>::new()));
    let mut running = Vec::new();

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
            if method == "notifications/cancelled" {
                if let Some(request) = params.get("requestId") {
                    cancelled
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(request.to_string());
                }
            }
            continue;
        };
        match method {
            // A response to a request this server never sends.
            "" => {}
            "initialize" => reply(
                &out,
                &id,
                json!({
                    "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "actual", "version": env!("CARGO_PKG_VERSION")}
                }),
            ),
            "ping" => reply(&out, &id, json!({})),
            "tools/list" => reply(&out, &id, json!({"tools": tools()})),
            "tools/call" => {
                let (out, call, cancelled) = (out.clone(), call.clone(), cancelled.clone());
                running.push(std::thread::spawn(move || {
                    let name = params["name"].as_str().unwrap_or_default();
                    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
                    let result = match call(name, arguments) {
                        Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
                        Err(text) => {
                            json!({"content": [{"type": "text", "text": text}], "isError": true})
                        }
                    };
                    let was_cancelled = cancelled
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id.to_string());
                    if !was_cancelled {
                        reply(&out, &id, result);
                    }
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
            Ok(name.to_string())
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
        serve(input.as_bytes(), Box::new(lines.clone()), handler);

        let got = lines.0.lock().unwrap();
        let ids: Vec<u64> = got.iter().map(|(_, v)| v["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, [2, 1], "the fast answer comes first and 3 is dropped");
        assert!(
            got[0].0 - start < slow / 3,
            "the fast call waited behind the slow one"
        );
    }

    /// The server lists exactly the hook kinds `actual hook` takes, and an
    /// unknown tool or unreadable input is never a pass.
    #[test]
    fn test_tools_match_the_hook_kinds_and_failures_are_not_passes() {
        use clap::ValueEnum;
        let listed: Vec<String> = tools()
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        let kinds: Vec<String> = crate::cli::args::HookKind::value_variants()
            .iter()
            .map(|kind| kind.to_possible_value().unwrap().get_name().to_string())
            .collect();
        assert_eq!(listed, kinds);

        assert!(call("impl_check", json!({})).is_err());
        let host: Value = serde_json::from_str(
            &call(
                "after_tool",
                json!({"tool_kind": "read", "host": "claude-code"}),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            host["checked"], false,
            "a hook-only field is refused, not ignored"
        );
        let plan: Value =
            serde_json::from_str(&call("before_tool", json!({"tool_kind": "plan"})).unwrap())
                .unwrap();
        assert_eq!(plan["checked"], false);
    }
}
