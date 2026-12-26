pub mod adr;
pub mod analysis;
pub mod api;
pub mod auth;
pub mod branding;
pub(crate) mod child_limit;
pub mod cli;
pub mod config;
pub mod error;
pub mod generation;
pub mod model_cache;
pub mod net;
pub mod plugin_verify;
pub(crate) mod reason_text;
pub mod release_verify;
pub mod rules;
pub mod runner;
pub mod tailoring;
#[cfg(feature = "telemetry")]
pub mod telemetry;
pub mod update_check;
pub mod version_gate;
pub(crate) mod yaml;

pub use cli::commands::handle_result;

#[cfg(test)]
pub(crate) mod testutil;

pub use error::ActualError;

// Re-export CLI types for backward compatibility with tests
pub use cli::args::{
    AdvisorArgs, AuthArgs, AuthCommand, CacheAction, CacheArgs, Cli, Command, ConfigAction,
    ConfigArgs, ConfigSetArgs, CreateTokenArgs, ImplCheckArgs, LoginArgs, ModelsArgs,
    PlanCheckArgs, PlanCheckOverrideArgs, RulesAction, RulesArgs, RulesEvalArgs, RulesIndexArgs,
    RulesLsArgs, RulesSelectArgs, RunnerChoice, StatusArgs, SyncArgs,
};

pub fn run(cli: Cli) -> Result<(), ActualError> {
    match &cli.command {
        Command::AdrBot(args) => cli::commands::sync::exec(args),
        Command::Status(args) => cli::commands::status::exec(args),
        Command::Doctor => cli::commands::doctor::exec(),
        Command::Auth(args) => cli::commands::auth::exec(args),
        Command::Login(args) => cli::commands::login::exec(args),
        Command::Logout => cli::commands::logout::exec(),
        Command::Whoami(args) => cli::commands::whoami::exec(args),
        Command::ReportBug(args) => cli::commands::report_bug::exec(args),
        Command::Advisor(args) => cli::commands::advisor::exec(args),
        Command::MintToken(args) => cli::commands::mint_token::exec(args),
        Command::Config(args) => cli::commands::config::exec(args),
        Command::Strict(args) => cli::commands::strict_mode::exec(args),
        Command::Runners => cli::commands::runners::exec(),
        Command::Models(args) => cli::commands::models::exec(args.no_fetch),
        Command::Cache(args) => cli::commands::cache::exec(args),
        Command::Rules(args) => cli::commands::rules::exec(args),
        Command::Adr(args) => cli::commands::adr::exec(args),
        Command::Repo(args) => cli::commands::repo::exec(args),
        Command::PlanCheck(args) => cli::commands::plan_check::exec(args),
        Command::PlanCheckOverride(args) => cli::commands::check_engine::exec_override(args),
        Command::ImplCheck(args) => cli::commands::impl_check::exec(args),
        Command::Session(args) => cli::commands::session_summary::exec(args),
        Command::Stats(args) => cli::commands::stats::exec(args),
        Command::TelemetryFlush => cli::commands::telemetry_flush::exec(),
        Command::RankPrompt => cli::commands::task_rank::exec_rank_prompt(),
        Command::SessionEnded => cli::commands::session_end::exec(),
        Command::Hook(args) => cli::commands::hook::exec(args),
        Command::Mcp => cli::commands::mcp::exec(),
        Command::Version(args) => cli::commands::version::exec(args),
        Command::SelfUpdate(args) => cli::commands::self_update::exec(args),
        Command::Plugin(args) => cli::commands::plugin_update::exec(args),
        Command::Update(args) => cli::commands::auto_update::exec(args),
        Command::UpdateCheck => cli::commands::version::exec_refresh(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn test_run_runners_returns_ok() {
        let cli = Cli::parse_from(["actual", "runners"]);
        assert!(run(cli).is_ok());
    }

    #[test]
    fn test_run_plan_check_dispatch_with_no_applicable_rules_returns_ok() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        // Exercises the Command::PlanCheck dispatch arm. A repo root with no
        // `.actual/rules/` resolves to "nothing applies", which needs no
        // runner and no network access, so the arm is covered hermetically.
        // Still reaches `scope::resolve_in`, which caches an index under
        // `config_dir()` regardless of outcome, so this must not run against
        // the real `$HOME` or race a concurrently-running test that has its
        // own `ACTUAL_CONFIG_DIR` set.
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");
        let repo = tempdir().unwrap();
        let cli = Cli::parse_from([
            "actual",
            "plan-check",
            "--repo",
            repo.path().to_str().unwrap(),
            "a plan",
        ]);
        assert!(run(cli).is_ok());
    }

    #[test]
    fn test_run_session_summary_dispatch_returns_ok() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        // Direct mode over a repository with no rules: no record and no rule
        // set, so nothing beyond the scratch config directory is touched.
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");
        let repo = tempdir().unwrap();
        let cli = Cli::parse_from([
            "actual",
            "session",
            "summary",
            "--session",
            "s1",
            "--repo",
            repo.path().to_str().unwrap(),
        ]);
        assert!(run(cli).is_ok());
    }

    #[test]
    fn test_run_cache_clear_returns_ok() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        config::paths::save_to(&config::Config::default(), &config_file).unwrap();

        // Redirect config path via env var so the live ~/.actualai config is not used.
        let _guard = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());
        let cli = Cli::parse_from(["actual", "cache", "clear"]);
        let result = run(cli);

        assert!(result.is_ok());
    }

    #[test]
    fn test_run_whoami_logged_out_returns_err() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let tmp = tempdir().unwrap();
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");

        // Exercises the Command::Whoami dispatch arm (not signed in → error).
        let cli = Cli::parse_from(["actual", "whoami"]);
        assert!(run(cli).is_err());
    }

    #[test]
    fn test_run_logout_not_signed_in_returns_ok() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let tmp = tempdir().unwrap();
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");

        // Exercises the Command::Logout dispatch arm (not signed in → ok).
        let cli = Cli::parse_from(["actual", "logout"]);
        assert!(run(cli).is_ok());
    }

    #[test]
    fn test_run_login_bad_url_returns_err() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g = EnvGuard::remove("ACTUAL_AUTH_URL");
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");

        // Exercises the Command::Login dispatch arm. resolve_auth_url now defaults
        // to the prod OAuth URL, so login no longer errors on a missing URL — pass
        // a non-HTTPS, non-loopback URL, which is rejected at the HTTPS check
        // before any network/browser work.
        let cli = Cli::parse_from([
            "actual",
            "login",
            "--no-browser",
            "--api-url",
            "http://example.com",
        ]);
        assert!(run(cli).is_err());
    }

    #[test]
    fn test_run_advisor_logged_out_returns_err() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let tmp = tempdir().unwrap();
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");

        // Exercises the Command::Advisor dispatch arm (not signed in → error,
        // before any network).
        let cli = Cli::parse_from(["actual", "advisor", "why?"]);
        assert!(run(cli).is_err());
    }

    #[test]
    fn test_run_mint_token_missing_key_returns_err() {
        // Exercises the Command::MintToken dispatch arm in-process. The
        // subprocess end-to-end tests (tests/mint_token_cli.rs) cannot cover
        // this arm: the binary exits via process::exit, which drops the
        // coverage profile before it is written. Here an explicit HTTPS issuer
        // and a --key path that does not exist make exec() fail cleanly at key
        // load — before any HTTP client is built or any request is sent — so
        // the arm is covered hermetically and deterministically, with no
        // network and no dependence on ambient environment variables (the
        // explicit --key wins over ACTUAL_SERVICE_ACCOUNT_KEY_FILE, and the
        // Some(path) read short-circuits before ACTUAL_SERVICE_ACCOUNT_KEY).
        let cli = Cli::parse_from([
            "actual",
            "mint-token",
            "--service-account-id",
            "00000000-0000-0000-0000-000000000000",
            "--kid",
            "test-kid",
            "--issuer",
            "https://issuer.example.test",
            "--key",
            "/no/such/mint-token-key.pem",
        ]);
        assert!(run(cli).is_err());
    }

    #[test]
    fn test_run_version_and_update_check_dispatch_return_ok() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        // Exercises the Command::Version and Command::UpdateCheck arms with
        // update checks turned off, so neither touches the network.
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let _off = EnvGuard::set(update_check::OPT_OUT_ENV, "1");
        assert!(run(Cli::parse_from(["actual", "version", "--check"])).is_ok());
        assert!(run(Cli::parse_from(["actual", "__update-check"])).is_ok());
    }

    #[test]
    fn test_run_self_update_dispatch_refuses_with_update_checks_off() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        // Exercises the Command::SelfUpdate arm. With update checks off it
        // refuses before any request, so the test binary is never replaced.
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let _off = EnvGuard::set(update_check::OPT_OUT_ENV, "1");
        let result = run(Cli::parse_from(["actual", "self-update"]));
        assert!(
            matches!(result, Err(ActualError::SelfUpdateRefused { .. })),
            "self-update with update checks off should return SelfUpdateRefused"
        );
    }

    #[test]
    fn test_run_plugin_update_dispatch_reports_no_agent() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};
        use tempfile::tempdir;

        // Exercises the Command::Plugin arm. With nothing on PATH neither
        // agent is found, so no plugin command runs.
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _path = EnvGuard::set("PATH", "");
        // No plugin release to keep for `actual mcp` either.
        let _releases = EnvGuard::set(
            crate::plugin_verify::RELEASES_OVERRIDE_ENV,
            "http://127.0.0.1:9",
        );
        let result = run(Cli::parse_from(["actual", "plugin", "update"]));
        assert_eq!(result.map_err(|e| e.exit_code()), Err(2));
        // Exercises the Command::Update arm: with update checks off it does
        // nothing, and exits 0 as it always does.
        let _off = EnvGuard::set(update_check::OPT_OUT_ENV, "1");
        assert!(run(Cli::parse_from(["actual", "update", "--auto"])).is_ok());
        assert!(Cli::try_parse_from(["actual", "update"]).is_err());
    }
}
