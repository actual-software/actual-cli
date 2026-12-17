//! `actual mcp` over real stdio: one round trip per tool, against the binary.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const RULE: &str = "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: log the raw signing key.\n";

const VERDICTS: &str = r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"verdicts":[{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-001","verdict":"followed","span":"sign_with_rs256","reason":"uses RS256"},{"doc_slug":"cross-cutting-token-signing-1c57","rule_id":"R-A-002","verdict":"not_applicable","span":"","reason":"no logging"}]}}"#;

/// The variables coding agents set, cleared so the binary acts the same
/// inside an agent's shell and outside one.
const AGENT_VARS: [&str; 6] = [
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CODEX_THREAD_ID",
    "CODEX_SESSION_ID",
    "CURSOR_AGENT",
    "ACTUAL_HOOK_HOST",
];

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

/// `actual` with an isolated config directory, no telemetry, and the fake
/// judge as its Claude runner.
fn actual(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_actual"));
    command
        .env_remove("ACTUAL_TOKEN")
        .env_remove("ACTUAL_CONFIG")
        .env("ACTUAL_CONFIG_DIR", home)
        .env("ACTUAL_NO_TELEMETRY", "1")
        .env("ACTUAL_NO_UPDATE_CHECK", "1")
        .env("CLAUDE_BINARY", home.join("fake-claude.sh"));
    for var in AGENT_VARS {
        command.env_remove(var);
    }
    command
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Session {
    fn start(home: &Path, roots: &[&Path]) -> Self {
        let mut command = actual(home);
        command.arg("mcp");
        for root in roots {
            command.arg("--root").arg(root);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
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
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    /// Call `tool`, expecting a result that isn't a tool error.
    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let reply = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        let result = reply["result"].clone();
        assert_eq!(result["isError"], false, "{tool}: {reply}");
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

/// A config directory whose runner is the fake judge.
fn home() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), "runner: claude-cli\n").unwrap();
    let fake = home.path().join("fake-claude.sh");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{VERDICTS}'\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    home
}

/// A checkout with one committed rule file and an uncommitted change it governs.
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
    repo
}

#[test]
fn tools_list_over_stdio_is_read_only() {
    let home = home();
    let mut session = Session::start(home.path(), &[]);
    let tools = session.request("tools/list", json!({}));
    let tools = tools["result"]["tools"].as_array().unwrap().clone();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "impl_check",
            "plan_check",
            "rules_list",
            "adr_list",
            "stats"
        ]
    );
    assert!(tools
        .iter()
        .all(|tool| tool["annotations"]["readOnlyHint"] == true));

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
    assert_eq!(String::from_utf8(status.stdout).unwrap(), " M oauth.rs\n");
}

#[test]
fn impl_check_round_trip() {
    let home = home();
    let repo = governed_repo();
    let mut session = Session::start(home.path(), &[]);
    let result = session.call("impl_check", json!({"repo": repo.path()}));
    let report = &result["structuredContent"];
    assert_eq!(report["status"], "conforming", "{result}");
    assert_eq!(report["checked"], true);
    assert_eq!(report["passed"], true);
    assert!(report.get("uncommitted_rules").is_none(), "{report}");

    // Against a base: the same diff, from HEAD named explicitly.
    let result = session.call("impl_check", json!({"repo": repo.path(), "base": "HEAD"}));
    assert_eq!(
        result["structuredContent"]["status"], "conforming",
        "{result}"
    );

    // Nothing changed: the check doesn't run, and that is not a pass.
    git(repo.path(), &["checkout", "--", "oauth.rs"]);
    let result = session.call("impl_check", json!({"repo": repo.path()}));
    let report = &result["structuredContent"];
    assert_eq!(report["status"], "not_checked", "{result}");
    assert_eq!(report["checked"], false);
    assert_eq!(report["passed"], false);
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("NOT CHECKED"));

    // A base that isn't a revision is refused as a tool error.
    let reply = session.request(
        "tools/call",
        json!({"name": "impl_check", "arguments": {"repo": repo.path(), "base": "--output=x"}}),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
}

#[test]
fn plan_check_round_trip() {
    let home = home();
    let repo = governed_repo();
    let mut session = Session::start(home.path(), &[]);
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
    let home = home();
    let repo = governed_repo();
    std::fs::write(
        repo.path().join(".actual/rules/new-unreviewed.md"),
        "# Use Redis\n\n### Rules\n\n- **R-B-001** MUST: cache sessions in Redis.\n",
    )
    .unwrap();
    let mut session = Session::start(home.path(), &[repo.path()]);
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

    // A repo outside the served root is refused.
    let elsewhere = tempfile::tempdir().unwrap();
    let reply = session.request(
        "tools/call",
        json!({"name": "rules_list", "arguments": {"repo": elsewhere.path()}}),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
}

#[test]
fn adr_list_round_trip_says_which_decisions_govern() {
    let home = home();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    let create = |title: &str, policy: &str| -> String {
        let output = actual(home.path())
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
    let refreshed = actual(home.path())
        .current_dir(repo.path())
        .args(["adr", "refresh"])
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{refreshed:?}");

    let mut session = Session::start(home.path(), &[]);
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
    let proposed = by_id(&draft);
    assert_eq!(proposed["status"], "draft");
    assert_eq!(proposed["governs"], false, "{proposed}");
    assert_eq!(proposed["rule_file"], Value::Null);
}

#[test]
fn stats_round_trip() {
    let home = home();
    let repo = governed_repo();
    let mut session = Session::start(home.path(), &[]);
    session.call("impl_check", json!({"repo": repo.path()}));
    let result = session.call("stats", json!({"repo": repo.path(), "since": "all"}));
    assert!(result["structuredContent"].is_object(), "{result}");
    let reply = session.request(
        "tools/call",
        json!({"name": "stats", "arguments": {"repo": repo.path(), "since": "forever"}}),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
}
