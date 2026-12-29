use std::sync::Mutex;

/// Global mutex to serialize tests that manipulate environment variables.
///
/// Multiple test modules modify the same env vars (e.g. `ACTUAL_CONFIG`,
/// `ACTUAL_CONFIG_DIR`). Each module previously had its own `ENV_MUTEX`,
/// but those only serialized within a single module — tests across modules
/// still raced. This single shared mutex prevents that.
pub static ENV_MUTEX: Mutex<()> = Mutex::new(());

/// RAII guard that saves and restores (or removes) an environment variable.
///
/// On construction, saves the previous value and sets the new one.
/// On drop, restores the previous value (or removes the variable if it
/// was absent before). Requires `ENV_MUTEX` to be held by the caller.
pub struct EnvGuard {
    key: String,
    old: Option<String>,
}

impl EnvGuard {
    /// Set `key` to `val`, saving the previous value for restoration on drop.
    ///
    /// The caller must hold `ENV_MUTEX` (or equivalent) before calling this
    /// function to serialise access, as required by the deprecated
    /// `set_var`/`remove_var` APIs.
    pub fn set(key: &str, val: &str) -> Self {
        let old = std::env::var(key).ok();
        // SAFETY: caller holds ENV_MUTEX before calling this.
        #[allow(deprecated)]
        unsafe {
            std::env::set_var(key, val)
        };
        Self {
            key: key.to_string(),
            old,
        }
    }

    /// Remove `key`, saving the previous value for restoration on drop.
    ///
    /// The caller must hold `ENV_MUTEX` (or equivalent) before calling this
    /// function to serialise access, as required by the deprecated
    /// `set_var`/`remove_var` APIs.
    pub fn remove(key: &str) -> Self {
        let old = std::env::var(key).ok();
        // SAFETY: caller holds ENV_MUTEX before calling this.
        #[allow(deprecated)]
        unsafe {
            std::env::remove_var(key)
        };
        Self {
            key: key.to_string(),
            old,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(v) => {
                // SAFETY: caller holds ENV_MUTEX for the lifetime of this guard.
                #[allow(deprecated)]
                unsafe {
                    std::env::set_var(&self.key, v)
                }
            }
            None => {
                // SAFETY: caller holds ENV_MUTEX for the lifetime of this guard.
                #[allow(deprecated)]
                unsafe {
                    std::env::remove_var(&self.key)
                }
            }
        }
    }
}

/// Remove every variable a coding agent sets (as `hook_host::agent_host`
/// reads them), so code under test sees an ordinary terminal or script
/// whatever shell started cargo. Requires `ENV_MUTEX` to be held by the
/// caller for as long as the guards live.
pub fn without_coding_agent() -> Vec<EnvGuard> {
    use crate::cli::commands::hook_host::{
        CLAUDE_CODE_MARKERS, CODEX_SHELL_MARKERS, HOOK_HOST_ENV,
    };
    CLAUDE_CODE_MARKERS
        .iter()
        .chain(&CODEX_SHELL_MARKERS)
        .chain(&["CURSOR_AGENT", HOOK_HOST_ENV])
        .map(|name| EnvGuard::remove(name))
        .collect()
}

/// A config file holding `telemetry.enabled: false` beside an invalid value.
/// The whole file fails to load, the opt-out with it, so a telemetry sender
/// must treat it as opted out.
#[cfg(feature = "telemetry")]
pub const UNLOADABLE_TELEMETRY_OPT_OUT: &str = "telemetry:\n  enabled: false\nbatch_size: lots\n";

/// The positive control for [`UNLOADABLE_TELEMETRY_OPT_OUT`]: the same
/// unrelated key with a valid value, which loads with telemetry on.
#[cfg(feature = "telemetry")]
pub const LOADABLE_TELEMETRY_ON: &str = "batch_size: 10\n";

/// Records the telemetry notice as shown in config dir `dir`, so a sender
/// saves the install's `telemetry-id` as it does once someone has seen it.
pub fn notice_recorded(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("telemetry-notice"),
        format!(r#"{{"version":{}}}"#, crate::telemetry::notice::VERSION),
    )
    .unwrap();
}

/// Two v2 rule documents with one file stem (`same-stem.md`) in different
/// directories, each a distinct decision with its own `adr_id`,
/// `candidate_group_id` and root, so only the path tells them apart. Discovery
/// does not descend into subdirectories, so this bypasses it on purpose to test
/// the index and the output over a slug collision.
pub fn colliding_index() -> crate::rules::scope::index::ScopeIndex {
    use std::path::{Path, PathBuf};

    let text = |id: &str, title: &str| {
        format!(
            "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: {id}\n    candidate_group_id: grp-{id}\n  scope:\n    root: packages/{id}\n    paths:\n      - \"src/**\"\n---\n\n# {title}\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n"
        )
    };
    let documents = [("one", "Alpha Rules"), ("two", "Beta Rules")]
        .iter()
        .map(|(id, title)| {
            crate::rules::parse_rule_document(
                &PathBuf::from(format!("/repo/.actual/rules/{id}/same-stem.md")),
                &text(id, title),
            )
            .unwrap()
        })
        .collect();
    crate::rules::scope::index::ScopeIndex::build(
        &crate::rules::RuleSetLoadReport {
            rules_dir: PathBuf::from("/repo/.actual/rules"),
            documents,
            errors: Vec::new(),
            digest: String::new(),
        },
        Path::new("/repo"),
        "fp".to_string(),
    )
}

/// Write a shell script to `path` with executable permissions, using an
/// atomic rename to prevent ETXTBSY (os error 26) under CI load.
///
/// The sequence is: write to `.tmp` sibling → `sync_all` → close fd →
/// `chmod 755` → rename to final path → `fsync` parent directory.
/// The parent-dir fsync ensures the rename is visible to subsequent
/// `exec` calls on Linux, where directory metadata can lag behind.
#[cfg(unix)]
pub fn write_executable_script(path: &std::path::Path, content: &[u8]) {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let tmp = path.with_extension("sh.tmp");
    let mut file = std::fs::File::create(&tmp).unwrap();
    file.write_all(content).unwrap();
    file.sync_all().unwrap();
    drop(file);
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&tmp, path).unwrap();
    // Fsync the parent directory so the rename is durable and visible
    // to exec on Linux (prevents ETXTBSY under heavy parallel CI load).
    let parent = path.parent().expect("test script path must have a parent");
    let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
}

/// What [`one_request_server`] does once it has read the request.
pub enum ServerReply {
    /// Never answer, so the client times out waiting for the headers.
    Nothing,
    /// Send 200 headers that promise more body than `body`, send `body`, and
    /// keep the connection open, so the client times out reading the body.
    StallAfter(&'static str),
    /// The same headers and `body`, then close the connection, so reading the
    /// body fails without a timeout.
    CloseAfter(&'static str),
}

/// Serve one HTTP request on a local port and return its base URL.
///
/// An open connection is held until the client hangs up, so a test waits only
/// for its own client's timeout.
pub async fn one_request_server(reply: ServerReply) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 8192];
        let _ = socket.read(&mut buf).await;
        let (body, close) = match reply {
            ServerReply::Nothing => (None, false),
            ServerReply::StallAfter(body) => (Some(body), false),
            ServerReply::CloseAfter(body) => (Some(body), true),
        };
        if let Some(body) = body {
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                body.len() + 100
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body.as_bytes()).await.unwrap();
        }
        if close {
            return;
        }
        while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
    });
    url
}
