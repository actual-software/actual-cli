//! `actual mcp` over real stdio, against the binary: the tool list, round
//! trips, and that no tool writes. The checks' and lists' tests are ported
//! from @pdej7's #1175.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const RULE: &str = "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: log the raw signing key.\n";

const VERDICTS: &str = r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"followed","span":"sign_with_rs256","reason":"uses RS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"not_applicable","span":"","reason":"no logging"}]}}"#;

const SYNCED_RULE: &str = "---\nversion: 2\nname: use-postgres-0b6f\ndescription: Use Postgres\nmetadata:\n  actual:\n    adr_id: 0b6f1c2e-5d0a-4c7e-9d8e-3f1a2b4c5d6e\n    status: accepted\n  scope:\n    root: .\n    paths:\n      - db/**\n---\n\n# Use Postgres\n\n### Rules\n\n- **R-0B6F-001** MUST: Store data in Postgres.\n";

const SYNCED_ADR: &str = "---\nversion: 2\nname: 0b6f1c2e-5d0a-4c7e-9d8e-3f1a2b4c5d6e-use-postgres\ndescription: Use Postgres\nmetadata:\n  actual:\n    adr_id: 0b6f1c2e-5d0a-4c7e-9d8e-3f1a2b4c5d6e\n    status: accepted\n  scope:\n    root: .\n    paths:\n      - db/**\n---\n\n# Use Postgres\n\n## Context\n\n- One database.\n\n## Policies\n\n- MUST: Store data in Postgres.\n";

const TOOLS: [&str; 10] = [
    "impl_check",
    "plan_check",
    "rules_list",
    "adr_list",
    "adr_show",
    "adr_check",
    "adr_discover",
    "rules_brief",
    "doctor",
    "stats",
];

type Files = BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)>;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A scratch machine: a home, Actual's folder in it, and the fake judge as
/// the Claude runner. Telemetry and the update check stay as a person has
/// them, so a test sees whatever the tools would write.
struct Machine {
    home: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        Self::judging(&format!("printf '%s' '{VERDICTS}'"))
    }

    /// A machine whose fake judge runs `judge` after answering the sign-in
    /// question.
    fn judging(judge: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".actualai/actual");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.yaml"), "runner: claude-cli\n").unwrap();
        let fake = home.path().join("fake-claude.sh");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\n{judge}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { home }
    }

    /// `actual` with nothing from this shell but `PATH`, so an agent's
    /// variables or a real sign-in can't change what it does.
    fn actual(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_actual"));
        command
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.home.path())
            .env(
                "ACTUAL_CONFIG_DIR",
                self.home.path().join(".actualai/actual"),
            )
            .env("CLAUDE_BINARY", self.home.path().join("fake-claude.sh"));
        command
    }
}

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Session {
    fn start(machine: &Machine) -> Self {
        let mut child = machine
            .actual()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut session = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let init = session.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "actual", "{init}");
        session.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        session
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            self.stdout.read_line(&mut line).unwrap();
            let reply: Value =
                serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
            if reply["id"] == id {
                return reply;
            }
        }
    }

    /// Call `tool`, expecting a result that isn't a tool error.
    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let reply = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        let result = reply["result"].clone();
        assert!(result.get("isError").is_none(), "{tool}: {reply}");
        assert!(result["content"][0]["text"].is_string(), "{tool}: {reply}");
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A checkout with one committed rule file, a change it governs and a new
/// empty file, which a diff that includes it makes git store as an object.
fn governed_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    std::fs::write(repo.path().join("oauth.rs"), "fn sign() {}\n").unwrap();
    let rules = repo.path().join(".actual/rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), RULE).unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "baseline"]);
    std::fs::write(
        repo.path().join("oauth.rs"),
        "fn sign() { sign_with_rs256(); }\n",
    )
    .unwrap();
    std::fs::write(repo.path().join("keys.rs"), "").unwrap();
    // The repository already holds that empty blob, as most do: git touches
    // an object it would write again, even in another store it reads.
    git(repo.path(), &["hash-object", "-w", "keys.rs"]);
    repo
}

/// Every file under `dirs`, with its bytes and modification time.
fn snapshot(dirs: &[&Path]) -> Files {
    fn walk(dir: &Path, into: &mut Files) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                walk(&path, into);
            } else {
                let bytes = std::fs::read(&path).unwrap_or_default();
                into.insert(path, (bytes, meta.modified().unwrap()));
            }
        }
    }
    let mut files = BTreeMap::new();
    for dir in dirs {
        walk(dir, &mut files);
    }
    files
}

/// The files added, changed or removed between two snapshots.
fn changed(before: &Files, after: &Files) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = after
        .iter()
        .filter(|(path, now)| before.get(*path) != Some(*now))
        .map(|(path, _)| path.clone())
        .collect();
    paths.extend(
        before
            .keys()
            .filter(|path| !after.contains_key(*path))
            .cloned(),
    );
    paths
}

#[test]
fn tools_list_holds_only_read_only_tools() {
    let machine = Machine::new();
    let mut session = Session::start(&machine);
    let tools = session.request("tools/list", json!({}));
    let tools = tools["result"]["tools"].as_array().unwrap().clone();
    let read_only: Vec<&str> = tools
        .iter()
        .filter(|tool| tool["annotations"]["readOnlyHint"] == true)
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(read_only.len(), tools.len(), "{tools:?}");
    assert_eq!(read_only, TOOLS);
    assert!(tools
        .iter()
        .all(|tool| tool["annotations"]["destructiveHint"] == false));

    // A write-shaped call is refused, and nothing is written.
    let repo = governed_repo();
    let reply = session.request(
        "tools/call",
        json!({"name": "adr_publish", "arguments": {"repo": repo.path()}}),
    );
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(status.stdout).unwrap(),
        " M oauth.rs\n?? keys.rs\n"
    );
}

/// Each tool, called the way a client would, leaves every file in the home,
/// Actual's folder in it and the checkout, its git store included, as it
/// was. The same check run from a terminal does write, so the snapshot sees
/// writes.
#[test]
fn no_tool_writes() {
    let machine = Machine::new();
    let repo = governed_repo();
    let dirs = [machine.home.path(), repo.path()];
    // A decision file as Actual AI's sync writes it, committed, whose time
    // then changes but not its content, as after a checkout or an editor's
    // save: a `git status` over it would rewrite the index.
    let decision = repo
        .path()
        .join("docs/adr/0b6f1c2e-5d0a-4c7e-9d8e-3f1a2b4c5d6e-use-postgres.md");
    std::fs::create_dir_all(decision.parent().unwrap()).unwrap();
    std::fs::write(&decision, SYNCED_ADR).unwrap();
    std::fs::write(
        repo.path().join(".actual/rules/use-postgres-0b6f.md"),
        SYNCED_RULE,
    )
    .unwrap();
    git(repo.path(), &["add", "docs", ".actual"]);
    git(repo.path(), &["commit", "-q", "-m", "decision"]);
    std::fs::File::options()
        .write(true)
        .open(&decision)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        .unwrap();
    let mut session = Session::start(&machine);
    let before = snapshot(&dirs);
    let repo_arg = json!(repo.path());
    for (tool, arguments) in [
        ("impl_check", json!({"repo": repo_arg})),
        ("impl_check", json!({"repo": repo_arg, "base": "HEAD"})),
        (
            "plan_check",
            json!({"repo": repo_arg, "plan": "Sign every OAuth token with RS256."}),
        ),
        ("rules_list", json!({"repo": repo_arg})),
        ("adr_list", json!({"repo": repo_arg})),
        ("adr_check", json!({"repo": repo_arg})),
        ("adr_discover", json!({"repo": repo_arg})),
        ("rules_brief", json!({"repo": repo_arg, "file": "oauth.rs"})),
        ("doctor", json!({"repo": repo_arg})),
        ("stats", json!({"repo": repo_arg, "since": "all"})),
    ] {
        let result = session.call(tool, arguments);
        if matches!(tool, "impl_check" | "plan_check") {
            assert_eq!(
                result["structuredContent"]["checked"], true,
                "{tool}: {result}"
            );
        }
    }
    assert_eq!(changed(&before, &snapshot(&dirs)), Vec::<PathBuf>::new());

    let terminal = machine
        .actual()
        .current_dir(repo.path())
        .args(["impl-check", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(terminal.status.success(), "{terminal:?}");
    assert_ne!(
        changed(&before, &snapshot(&dirs)),
        Vec::<PathBuf>::new(),
        "a check from a terminal keeps its records"
    );
}

#[test]
fn impl_check_round_trip() {
    let machine = Machine::new();
    let repo = governed_repo();
    let mut session = Session::start(&machine);
    let result = session.call("impl_check", json!({"repo": repo.path()}));
    let report = &result["structuredContent"];
    assert_eq!(report["status"], "conforming", "{result}");
    assert_eq!(report["checked"], true);
    assert_eq!(report["passed"], true);

    // Nothing changed since HEAD: the check doesn't run, and that is not a
    // pass.
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "change"]);
    let result = session.call("impl_check", json!({"repo": repo.path()}));
    let report = &result["structuredContent"];
    assert_eq!(report["status"], "not_checked", "{result}");
    assert_eq!(report["checked"], false);
    assert_eq!(report["passed"], false);
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("NOT CHECKED"));

    // Since the first commit, the committed change is checked again.
    let result = session.call("impl_check", json!({"repo": repo.path(), "base": "HEAD~1"}));
    assert_eq!(
        result["structuredContent"]["status"], "conforming",
        "{result}"
    );

    // A base that isn't a revision is refused as a tool error.
    let reply = session.request(
        "tools/call",
        json!({"name": "impl_check", "arguments": {"repo": repo.path(), "base": "--output=x"}}),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
}

/// At most two checks ask a model at once, and a cancelled check stops,
/// with the model call it made, whether it was running or waiting its turn.
#[test]
fn cancelled_checks_stop_their_model_calls() {
    let pids = tempfile::tempdir().unwrap();
    let pid_file = pids.path().join("pids");
    let machine = Machine::judging(&format!(
        "echo $$ >> '{}'\nexec sleep 300",
        pid_file.display()
    ));
    let repo = governed_repo();
    let mut session = Session::start(&machine);
    let judges = || -> Vec<String> {
        std::fs::read_to_string(&pid_file)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    let alive = |pid: &str| {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    for id in [101, 102, 103] {
        session.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "impl_check", "arguments": {"repo": repo.path()}}}));
    }
    let started = std::time::Instant::now();
    while judges().len() < 2 && started.elapsed() < std::time::Duration::from_secs(60) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::thread::sleep(std::time::Duration::from_secs(2));
    let running = judges();
    assert_eq!(running.len(), 2, "{running:?}");
    for id in [101, 102, 103] {
        session.send(
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": id}}),
        );
    }
    let stopping = std::time::Instant::now();
    while running.iter().any(|pid| alive(pid))
        && stopping.elapsed() < std::time::Duration::from_secs(10)
    {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    for pid in &running {
        assert!(!alive(pid), "judge {pid} still runs after the cancel");
    }
    // No cancelled call answers; the next reply is the ping's.
    let pong = session.request("ping", json!({}));
    assert_eq!(pong["result"], json!({}), "{pong}");
    assert_eq!(judges().len(), 2, "the waiting check never asked the model");
}

/// A signal that ends the server ends its checks too: they run in groups of
/// their own, so it wouldn't reach them otherwise. So does the end of its
/// input, which means the client has gone.
#[test]
fn stopping_the_server_stops_the_running_checks() {
    use std::time::{Duration, Instant};
    for (name, code) in [("TERM", 143), ("INT", 130), ("HUP", 129), ("EOF", 0)] {
        let pids = tempfile::tempdir().unwrap();
        let machine = Machine::judging(&format!(
            "touch \"{}/$$\"; exec sleep 300",
            pids.path().display()
        ));
        let repo = governed_repo();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();
        let mut session = Session::start(&machine);
        session.send(&json!({"jsonrpc": "2.0", "id": 101, "method": "tools/call",
            "params": {"name": "impl_check", "arguments": {"repo": repo.path()}}}));
        let judge = || {
            let entry = std::fs::read_dir(pids.path()).unwrap().next()?;
            Some(entry.unwrap().file_name().into_string().unwrap())
        };
        let started = Instant::now();
        while judge().is_none() && started.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let judge = judge().expect("the check asks the judge");
        let signal = |signal: &str, pid: &str| {
            Command::new("kill")
                .args([signal, pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        if name == "EOF" {
            drop(session.stdin.take());
        } else {
            assert!(signal(&format!("-{name}"), &session.child.id().to_string()));
        }
        assert_eq!(session.child.wait().unwrap().code(), Some(code), "{name}");
        let stopping = Instant::now();
        while signal("-0", &judge) && stopping.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let outlived = signal("-0", &judge);
        if outlived {
            signal("-9", &judge);
        }
        assert!(!outlived, "{name}: the judge outlived the server");
    }
}

/// A line that isn't UTF-8 is a parse error, and the server goes on.
#[test]
fn a_line_that_is_not_utf8_is_a_parse_error() {
    let mut session = Session::start(&Machine::new());
    session
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"\xff\xfe\n")
        .unwrap();
    let mut line = String::new();
    session.stdout.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["error"]["code"], -32700, "{reply}");
    let pong = session.request("ping", json!({}));
    assert_eq!(pong["result"], json!({}), "{pong}");
}

#[test]
fn plan_check_round_trip() {
    let machine = Machine::new();
    let repo = governed_repo();
    let mut session = Session::start(&machine);
    let result = session.call(
        "plan_check",
        json!({"repo": repo.path(), "plan": "Sign every OAuth access token with RS256 in services/auth/oauth/."}),
    );
    let report = &result["structuredContent"];
    assert_eq!(report["status"], "conforming", "{result}");
    assert_eq!(report["passed"], true);
}

#[test]
fn rules_list_round_trip_says_which_files_are_committed() {
    let machine = Machine::new();
    let repo = governed_repo();
    std::fs::write(
        repo.path().join(".actual/rules/new-unreviewed.md"),
        "# Use Redis\n\n### Rules\n\n- **R-B-001** MUST: cache sessions in Redis.\n",
    )
    .unwrap();
    let mut session = Session::start(&machine);
    let result = session.call("rules_list", json!({"repo": repo.path()}));
    let listed = &result["structuredContent"];
    assert_eq!(listed["git"], true);
    let committed: Vec<(String, Value)> = listed["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|doc| {
            (
                doc["path"].as_str().unwrap().to_string(),
                doc["committed"].clone(),
            )
        })
        .collect();
    assert_eq!(
        committed,
        [
            (
                ".actual/rules/cross-cutting-token-signing-1c57.md".to_string(),
                json!(true)
            ),
            (".actual/rules/new-unreviewed.md".to_string(), json!(false)),
        ],
        "{listed}"
    );
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("2 rule files, 1 of them not committed."));
}

#[test]
fn adr_list_round_trip_says_which_decisions_govern() {
    let machine = Machine::new();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    let create = |title: &str, policy: &str| -> String {
        let output = machine
            .actual()
            .current_dir(repo.path())
            .args(["adr", "create", title, "--policy", policy, "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let created: Value = serde_json::from_slice(&output.stdout).unwrap();
        created["adr_id"].as_str().unwrap().to_string()
    };
    let governing = create("Use Postgres for storage", "MUST: Store data in Postgres.");
    // A decision whose header a person sets back to draft governs nothing:
    // the refresh removes its rule file.
    let draft = create("Use Redis for sessions", "MUST: Use Redis.");
    let doc = std::fs::read_dir(repo.path().join("docs/adr"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().contains(&draft))
        .unwrap();
    let text = std::fs::read_to_string(&doc).unwrap();
    assert!(text.contains("status: accepted"), "{text}");
    std::fs::write(&doc, text.replacen("status: accepted", "status: draft", 1)).unwrap();
    let refreshed = machine
        .actual()
        .current_dir(repo.path())
        .args(["adr", "refresh"])
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{refreshed:?}");

    let mut session = Session::start(&machine);
    let result = session.call("adr_list", json!({"repo": repo.path()}));
    let listed = &result["structuredContent"];
    assert_eq!(listed["total"], 2, "{listed}");
    let by_id = |id: &str| {
        listed["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == id)
            .unwrap_or_else(|| panic!("{id} not listed: {listed}"))
            .clone()
    };
    let accepted = by_id(&governing);
    assert_eq!(accepted["title"], "Use Postgres for storage");
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(accepted["governs"], true, "{accepted}");
    assert!(accepted["rule_file"]
        .as_str()
        .unwrap()
        .starts_with(".actual/rules/"));
    let shown = session.call("adr_show", json!({"repo": repo.path(), "id": governing}));
    assert_eq!(
        shown["structuredContent"]["title"], "Use Postgres for storage",
        "{shown}"
    );
    let missing = session.request(
        "tools/call",
        json!({"name": "adr_show", "arguments": {"repo": repo.path(), "id": "no-such-id"}}),
    );
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    let proposed = by_id(&draft);
    assert_eq!(proposed["status"], "draft");
    assert_eq!(proposed["governs"], false, "{proposed}");
    assert_eq!(proposed["rule_file"], Value::Null);
}

#[test]
fn stats_round_trip() {
    let machine = Machine::new();
    let repo = governed_repo();
    let mut session = Session::start(&machine);
    let result = session.call("stats", json!({"repo": repo.path(), "since": "all"}));
    assert!(result["structuredContent"].is_object(), "{result}");
    let reply = session.request(
        "tools/call",
        json!({"name": "stats", "arguments": {"repo": repo.path(), "since": "forever"}}),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
}
