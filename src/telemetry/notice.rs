//! The telemetry notice: what the CLI sends, told once to the person running it.
//!
//! **Shown once, where someone can read it.** A terminal command prints it on
//! stderr before its own output, when the update notice's test says someone is
//! watching and no coding agent runs the command ([`shows_in_terminal`]). The
//! plugin's session start, `actual hook session_start`, shows it in Claude Code
//! and Codex as the reply's `systemMessage`, and records it only once that
//! reply is written ([`Pending::record`]). A run nobody watches shows and
//! records nothing, and its telemetry is sent as before.
//!
//! **What is recorded.** `telemetry-notice` in the config directory holds the
//! notice version shown and the sign-in [`stamp`](crate::telemetry::sign_in)
//! the sign-in text was last shown for: a hash of the organization, member and
//! subject, nothing from the token. Raising [`VERSION`] shows the notice once
//! more. A new sign-in, by `ACTUAL_TOKEN` or another organization, shows the
//! sign-in text once. A missing or unreadable file reads as nothing shown.
//!
//! **Never repeats, never waits.** Nothing is shown unless the file can be
//! written, so an unwritable config directory shows nothing rather than the
//! notice on every command. The sign-in is read from local files only, and an
//! `ACTUAL_TOKEN` from its cached identity only, so no caller waits on Actual's
//! API. With telemetry off nothing is shown or written.
//!
//! **No install id before it.** [`plan_governance::distinct_id`](crate::telemetry::plan_governance::distinct_id)
//! saves `telemetry-id` only once [`recorded`] is true, and recording the
//! notice creates it.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cli::args::{Command, ConfigAction};
use crate::telemetry::opt_out::{quiet_gate, Gate};

/// The notice's version. Raise it when what the CLI sends changes in a way
/// people should hear about, and the notice shows once more.
pub const VERSION: u32 = 1;

const FILE: &str = "telemetry-notice";

/// The notice.
pub const NOTICE: &str = "Actual CLI includes free reports about how your ADRs are used and how \
effective they are on Actual.ai. In order to provide this service, Actual CLI collects and sends \
telemetry.\n\n\
To disable reporting about ADR effectiveness, you can run actual config set telemetry.enabled \
false (or set ACTUAL_NO_TELEMETRY=1)\n\n\
Details: https://docs.actual.ai/resources/privacy-and-telemetry";

/// What signing in changes, shown after `actual login` and once for each new
/// sign-in.
pub const SIGNED_IN: &str = "Your Actual CLI usage is now linked to your organization. Members \
can see summaries in Actual, and owners and admins can also see override reasons you type. \
Earlier usage from this install may now be linked to your account.\n\
To turn off the CLI's telemetry, run actual config set telemetry.enabled false.\n\
What's included: https://docs.actual.ai/resources/privacy-and-telemetry";

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    stamp: Option<String>,
}

/// What to show now, and what showing it records.
#[derive(Debug, PartialEq)]
pub struct Pending {
    pub text: String,
    version: u32,
    stamp: Option<String>,
}

impl Pending {
    /// Record that this was shown.
    pub fn record(&self) {
        record(self.version, self.stamp.as_deref());
    }
}

fn path() -> Option<PathBuf> {
    crate::config::paths::config_dir()
        .ok()
        .map(|dir| dir.join(FILE))
}

fn read(path: &Path) -> State {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write(path: &Path, state: &State) -> bool {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    serde_json::to_vec(state)
        .ok()
        .is_some_and(|bytes| crate::config::paths::write_secure(path, &bytes).is_ok())
}

/// Whether this install has recorded the current notice.
pub fn recorded() -> bool {
    path().is_some_and(|path| read(&path).version >= VERSION)
}

/// The stamp of the sign-in telemetry would go out under now, from local files
/// only: `None` signed out, for an endpoint other than Actual's API, or for an
/// `ACTUAL_TOKEN` with no usable cached identity.
#[cfg(feature = "telemetry")]
fn current_stamp(config: &crate::config::types::Config) -> Option<String> {
    let endpoint = crate::telemetry::otlp::Outputs::resolve(config)?.endpoint?;
    if !crate::telemetry::sign_in::is_actual_api(&endpoint) {
        return None;
    }
    let creds = match crate::auth::actual_token::token() {
        Some(token) => crate::auth::actual_token::cached_credentials(&token)?,
        None => crate::auth::store::load_from(&crate::auth::store::credentials_path().ok()?)
            .ok()
            .flatten()?,
    };
    Some(crate::telemetry::sign_in::stamp(&creds))
}

#[cfg(not(feature = "telemetry"))]
fn current_stamp(_config: &crate::config::types::Config) -> Option<String> {
    None
}

/// What to show now: the notice when this install hasn't recorded the current
/// version, and the sign-in text under a sign-in it hasn't been shown for.
/// `None` with telemetry off, with nothing new, or when the notice file can't
/// be written, so nothing could record that it was shown.
pub fn pending() -> Option<Pending> {
    let Gate::Send(config) = quiet_gate() else {
        return None;
    };
    let path = path()?;
    let state = read(&path);
    let stamp = current_stamp(&config);
    let full = state.version < VERSION;
    let signed_in = stamp.is_some() && stamp != state.stamp;
    if !(full || signed_in) || !write(&path, &state) {
        return None;
    }
    let text = match (full, signed_in) {
        (true, true) => format!("{NOTICE}\n\n{SIGNED_IN}"),
        (true, false) => NOTICE.to_string(),
        _ => SIGNED_IN.to_string(),
    };
    Some(Pending {
        text,
        version: if full { VERSION } else { state.version },
        stamp: stamp.filter(|_| signed_in),
    })
}

/// Record that `version` of the notice and the sign-in text for `stamp` were
/// shown. Merges with what is recorded: the higher version, and the stamp
/// only when one was shown. Creates the install id once the notice is
/// recorded.
pub fn record(version: u32, stamp: Option<&str>) {
    let Some(path) = path() else { return };
    let mut state = read(&path);
    state.version = state.version.max(version);
    if let Some(stamp) = stamp {
        state.stamp = Some(stamp.to_string());
    }
    if write(&path, &state) && state.version >= VERSION {
        let _ = crate::telemetry::plan_governance::distinct_id();
    }
}

/// Whether `command` shows the notice in the terminal it runs in: someone is
/// watching it as the update notice judges, no coding agent runs it, and it
/// isn't `actual login`, which prints its own text, or a `config set` of a
/// telemetry key, which is the person acting on it.
pub fn shows_in_terminal(command: &Command) -> bool {
    !skips(command)
        && crate::update_check::should_run_after(command)
        && !crate::cli::commands::check_engine::running_under_agent_host()
}

fn skips(command: &Command) -> bool {
    match command {
        Command::Login(_) => true,
        Command::Config(config) => {
            matches!(&config.action, ConfigAction::Set(set) if set.key.starts_with("telemetry"))
        }
        _ => false,
    }
}

/// Show the notice on `out` and record it, when there is one.
pub fn show_in_terminal(out: &mut dyn Write) {
    if let Some(pending) = pending() {
        if writeln!(out, "{}\n", pending.text).is_ok() {
            pending.record();
        }
    }
}

/// The text `actual login` prints after a sign-in to `creds`, with telemetry
/// on, recording it so the sign-in text isn't shown again.
pub fn after_sign_in(creds: &crate::auth::store::StoredCredentials) -> Option<&'static str> {
    if !matches!(quiet_gate(), Gate::Send(_)) {
        return None;
    }
    #[cfg(feature = "telemetry")]
    {
        record(0, Some(&crate::telemetry::sign_in::stamp(creds)));
    }
    #[cfg(not(feature = "telemetry"))]
    let _ = creds;
    Some(SIGNED_IN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{EnvGuard, ENV_MUTEX};

    /// A config dir of the test's own with telemetry on and no sign-in, and
    /// every variable the notice reads cleared.
    struct Fixture {
        dir: tempfile::TempDir,
        _guards: Vec<EnvGuard>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.yaml"), "batch_size: 10\n").unwrap();
            let mut guards = vec![EnvGuard::set(
                "ACTUAL_CONFIG_DIR",
                dir.path().to_str().unwrap(),
            )];
            for name in [
                "ACTUAL_CONFIG",
                "ACTUAL_NO_TELEMETRY",
                "ACTUAL_TELEMETRY_DEBUG",
                "ACTUAL_TOKEN",
                "ACTUAL_API_URL",
                "ACTUAL_OTLP_LOGS_ENDPOINT",
                "ACTUAL_OTLP_FILE",
            ] {
                guards.push(EnvGuard::remove(name));
            }
            Self {
                dir,
                _guards: guards,
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// Point telemetry at Actual's API, as a release build does, so a
        /// stored sign-in counts.
        #[cfg(feature = "telemetry")]
        fn endpoint_is_actual(&mut self) {
            let endpoint = format!("{}/v1/logs", crate::api::resolve_api_url(None));
            self._guards
                .push(EnvGuard::set("ACTUAL_OTLP_LOGS_ENDPOINT", &endpoint));
        }
    }

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn show() -> String {
        let mut out = Vec::new();
        show_in_terminal(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn test_the_notice_shows_once_and_creates_the_install_id() {
        let _lock = lock();
        let fx = Fixture::new();
        let first = show();
        assert!(first.contains("actual config set telemetry.enabled false"));
        assert!(first.contains("https://docs.actual.ai/resources/privacy-and-telemetry"));
        assert!(
            fx.file("telemetry-id").exists(),
            "recording it saves the id"
        );
        assert_eq!(show(), "", "shown once");
    }

    #[test]
    fn test_a_raised_version_shows_the_notice_again() {
        let _lock = lock();
        let fx = Fixture::new();
        std::fs::write(fx.file(FILE), r#"{"version":0}"#).unwrap();
        assert!(!show().is_empty());
        std::fs::write(fx.file(FILE), format!(r#"{{"version":{}}}"#, VERSION + 1)).unwrap();
        assert_eq!(
            show(),
            "",
            "a newer version from another install counts as shown"
        );
        assert!(
            std::fs::read_to_string(fx.file(FILE))
                .unwrap()
                .contains(&(VERSION + 1).to_string()),
            "and isn't overwritten"
        );
    }

    #[test]
    fn test_nothing_is_shown_or_written_with_telemetry_off() {
        let _lock = lock();
        let fx = Fixture::new();
        {
            let _off = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");
            assert_eq!(show(), "");
            let _debug = EnvGuard::set("ACTUAL_TELEMETRY_DEBUG", "1");
            assert_eq!(
                show(),
                "",
                "debug mode with telemetry off shows nothing either"
            );
        }
        assert!(!fx.file(FILE).exists());
        assert!(!fx.file("telemetry-id").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_an_unwritable_config_dir_shows_nothing_on_either_caller() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = lock();
        let fx = Fixture::new();
        std::fs::set_permissions(fx.dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        // Root writes anyway; the check means nothing there.
        let writable = std::fs::write(fx.file("probe"), "").is_ok();
        if !writable {
            assert_eq!(show(), "");
            assert_eq!(show(), "", "and doesn't repeat");
            assert!(pending().is_none(), "the plugin's caller shows nothing too");
        }
        std::fs::set_permissions(fx.dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn test_the_plugin_shows_then_records_what_it_showed() {
        let _lock = lock();
        let fx = Fixture::new();
        let first = pending().expect("a first session has a notice");
        assert_eq!(first.text, NOTICE);
        assert!(pending().is_some(), "asking alone records nothing");
        assert!(!fx.file("telemetry-id").exists());

        first.record();
        assert!(pending().is_none());
        assert!(fx.file("telemetry-id").exists());
    }

    #[test]
    fn test_login_and_the_notice_merge_in_either_order() {
        let _lock = lock();
        let fx = Fixture::new();
        let stamp = "b".repeat(64);
        record(0, Some(&stamp));
        record(VERSION, None);
        assert_eq!(
            read(&fx.file(FILE)),
            State {
                version: VERSION,
                stamp: Some(stamp.clone())
            }
        );
        std::fs::remove_file(fx.file(FILE)).unwrap();
        record(VERSION, None);
        record(0, Some(&stamp));
        assert_eq!(
            read(&fx.file(FILE)).version,
            VERSION,
            "a lower version never wins"
        );
    }

    #[test]
    fn test_login_prints_the_sign_in_text_only_with_telemetry_on() {
        let _lock = lock();
        let fx = Fixture::new();
        let creds = crate::auth::store::StoredCredentials {
            access_token: "secret".into(),
            refresh_token: String::new(),
            token_type: "Bearer".into(),
            expires_at: None,
            scope: None,
            organization_id: "org-1".into(),
            member_id: "member-1".into(),
            email: None,
            subject: None,
            auth_url: None,
        };
        {
            let _off = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");
            assert_eq!(after_sign_in(&creds), None);
        }
        let text = after_sign_in(&creds).unwrap();
        assert!(text.contains("linked to your organization"));
        assert!(text.contains("actual config set telemetry.enabled false"));
        assert_eq!(
            pending().map(|p| p.text),
            Some(NOTICE.to_string()),
            "the telemetry notice itself is still owed"
        );
        assert!(!std::fs::read_to_string(fx.file(FILE))
            .unwrap()
            .contains("secret"));
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn test_a_new_sign_in_shows_the_sign_in_text_once() {
        let _lock = lock();
        let mut fx = Fixture::new();
        fx.endpoint_is_actual();
        record(VERSION, None);
        let creds = crate::telemetry::sign_in::tests::signed_in(
            "org-1",
            "secret-token",
            chrono::Duration::hours(1),
            None,
        );
        crate::auth::store::save(&creds).unwrap();
        let shown = show();
        assert!(shown.starts_with(SIGNED_IN), "{shown}");
        assert_eq!(show(), "");
        let file = std::fs::read_to_string(fx.file(FILE)).unwrap();
        assert!(!file.contains("secret-token"));
        assert!(file.contains(&crate::telemetry::sign_in::stamp(&creds)));

        let other = crate::telemetry::sign_in::tests::signed_in(
            "org-2",
            "secret-token",
            chrono::Duration::hours(1),
            None,
        );
        crate::auth::store::save(&other).unwrap();
        assert!(
            show().starts_with(SIGNED_IN),
            "another organization is told again"
        );
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn test_an_actual_token_reads_only_its_cached_identity() {
        use sha2::{Digest, Sha256};
        let _lock = lock();
        let mut fx = Fixture::new();
        fx.endpoint_is_actual();
        record(VERSION, None);
        let token = crate::auth::actual_token::tests::TOKEN;
        let _token = EnvGuard::set("ACTUAL_TOKEN", token);
        // Nowhere to reach: a cache miss must not try.
        let _api = EnvGuard::set("ACTUAL_API_URL", "http://127.0.0.1:9");

        let started = std::time::Instant::now();
        assert!(
            pending().is_none(),
            "no cached identity reads as signed out"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        let key: String = Sha256::digest(token.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(
            fx.file("token-identity.yaml"),
            format!(
                "key: {key}\nidentity:\n  id: t-1\n  name: ci\n  organization_id: org-1\n  \
                 member_id: m-1\n  expires_at: 2999-01-01T00:00:00Z\n  checked_at: {}\n",
                chrono::Utc::now().to_rfc3339()
            ),
        )
        .unwrap();
        drop(_api);
        fx.endpoint_is_actual();
        let cached = pending().expect("a cached identity is a sign-in");
        assert_eq!(cached.text, SIGNED_IN);
        cached.record();
        let file = std::fs::read_to_string(fx.file(FILE)).unwrap();
        assert!(!file.contains(token) && !file.contains(&key));
    }

    #[test]
    fn test_login_and_setting_telemetry_skip_the_terminal_notice() {
        use clap::Parser;
        let parse = |args: &[&str]| crate::cli::args::Cli::parse_from(args).command;
        assert!(skips(&parse(&["actual", "login"])));
        assert!(skips(&parse(&[
            "actual",
            "config",
            "set",
            "telemetry.enabled",
            "false"
        ])));
        assert!(!skips(&parse(&["actual", "config", "show"])));
        assert!(!skips(&parse(&["actual", "status"])));
    }
}
