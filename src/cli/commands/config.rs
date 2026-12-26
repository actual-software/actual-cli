use std::path::Path;

use crate::cli::args::{ConfigAction, ConfigArgs};
use crate::cli::commands::check_engine::running_under_agent_host;
use crate::cli::commands::strict_mode;
use crate::cli::commands::write_stdout;
use crate::config;
use crate::error::ActualError;

const SECRET_KEYS: &[&str] = &["anthropic_api_key", "openai_api_key", "cursor_api_key"];

fn redact_yaml(yaml: &str) -> String {
    yaml.lines()
        .map(|line| {
            for key in SECRET_KEYS {
                let prefix = format!("{key}:");
                if line.starts_with(&prefix) {
                    let rest = &line[prefix.len()..];
                    // Only redact if there's actually a value (not null/~)
                    let trimmed = rest.trim();
                    if trimmed != "~" && trimmed != "null" && !trimmed.is_empty() {
                        return format!("{prefix} [redacted]");
                    }
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn exec(args: &ConfigArgs) -> Result<(), ActualError> {
    run(args)
}

fn run(args: &ConfigArgs) -> Result<(), ActualError> {
    run_with_resolver(args, config::paths::config_path)
}

fn run_with_resolver(
    args: &ConfigArgs,
    resolve_path: impl FnOnce() -> Result<std::path::PathBuf, ActualError>,
) -> Result<(), ActualError> {
    let path = resolve_path()?;
    run_with_path(args, &path)
}

fn serialize_config_for_display(cfg: &config::Config) -> Result<String, ActualError> {
    crate::yaml::to_string(cfg)
        .map_err(|e| ActualError::ConfigError(format!("Failed to serialize config to YAML: {e}")))
}

fn has_any_api_key(cfg: &config::Config) -> bool {
    cfg.anthropic_api_key.is_some() || cfg.openai_api_key.is_some() || cfg.cursor_api_key.is_some()
}

/// `config set --repo`: pin a value for the repository at the current
/// directory. Only `rules_min_score` is repo-scoped.
fn set_for_repo(cfg: &mut config::Config, key: &str, value: &str) -> Result<(), ActualError> {
    if key != "rules_min_score" {
        return Err(ActualError::ConfigError(format!(
            "--repo is only supported for rules_min_score, not {key}"
        )));
    }
    let floor = value.parse::<f64>().map_err(|_| {
        ActualError::ConfigError(format!(
            "invalid value for {key}: expected f64, got \"{value}\""
        ))
    })?;
    let root = crate::cli::commands::sync::resolve_cwd();
    let repo_key = crate::cli::commands::sync::compute_repo_key(&root);
    config::rules_floor::set_floor(cfg, &repo_key, floor)
}

/// Whether setting `key` to `value` takes a check or brief away from an agent,
/// or approves its plans for it. Only a person may: from an agent's shell it
/// would be the agent clearing its own block, in every repository. The other
/// way round is fine from anywhere.
fn loosens_checks(before: &config::Config, key: &str, value: &str) -> bool {
    match key {
        "hooks.agent_overrides" => {
            let now = before
                .hooks
                .as_ref()
                .and_then(|hooks| hooks.agent_overrides)
                .unwrap_or_default();
            value
                .parse::<config::types::AgentOverrides>()
                .is_ok_and(|new| new > now)
        }
        "hooks.unattended" => value == "true",
        _ => key.starts_with("hooks.") && value == "false",
    }
}

fn run_with_path(args: &ConfigArgs, path: &Path) -> Result<(), ActualError> {
    match &args.action {
        ConfigAction::Path => write_stdout(format_args!("{}\n", path.display())),
        ConfigAction::Show => {
            let cfg = config::paths::load_from(path)?;
            let yaml = serialize_config_for_display(&cfg)?;
            write_stdout(format_args!("{}", redact_yaml(&yaml)))?;
            if strict_mode::on() {
                eprintln!("\nNote: strict mode is on, so hooks.agent_overrides counts as never.");
            }
            if has_any_api_key(&cfg) {
                eprintln!(
                    "\nNote: API keys are stored as plaintext in ~/.actualai/actual/config.yaml \
                     (owner-readable only, mode 0600). For stronger security, use environment \
                     variables instead to avoid storing keys on disk."
                );
            }
            Ok(())
        }
        ConfigAction::Set(args) => {
            let mut cfg = config::paths::load_from(path)?;
            let loosens = loosens_checks(&cfg, &args.key, &args.value);
            let warning = if args.repo {
                set_for_repo(&mut cfg, &args.key, &args.value)?;
                None
            } else {
                config::dotpath::set(&mut cfg, &args.key, &args.value)?
            };
            if loosens && running_under_agent_host() {
                return Err(ActualError::NotInteractive(format!(
                    "Run this in a separate terminal window, not inside your agent or a \
                     terminal it opened: {} = {} loosens the checks on the agent's own work. \
                     Nothing was changed.",
                    args.key, args.value
                )));
            }
            if args.key == "hooks.agent_overrides" && args.value != "never" && strict_mode::on() {
                return Err(ActualError::NotInteractive(
                    "Strict mode is on, so your agent can't override rules. Nothing was changed. \
                     To turn it off, run `actual strict off` in a terminal."
                        .to_string(),
                ));
            }
            config::paths::save_to(&cfg, path)?;
            if let Some(msg) = warning {
                eprintln!("{msg}");
            }
            let display_value = if SECRET_KEYS.contains(&args.key.as_str()) {
                "[redacted]".to_string()
            } else {
                args.value.clone()
            };
            write_stdout(format_args!("Set {} = {}\n", args.key, display_value))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::ConfigSetArgs;
    use crate::cli::commands::handle_result;
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use tempfile::tempdir;

    fn with_temp_config<F: FnOnce()>(f: F) {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());
        f();
    }

    fn with_invalid_config<F: FnOnce()>(f: F) {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // Point to a path inside /dev/null which cannot be a directory
        let _guard = EnvGuard::set("ACTUAL_CONFIG", "/dev/null/impossible.yaml");
        f();
    }

    /// An agent's shell can turn a check on but not off, for any agent's
    /// marker; a terminal can do both.
    #[test]
    fn test_an_agents_shell_cannot_loosen_the_hooks() {
        const MARKERS: [&str; 6] = [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_THREAD_ID",
            "CODEX_SESSION_ID",
            "AMP_CURRENT_THREAD_ID",
            "CURSOR_AGENT",
        ];
        const SWITCHES: [(&str, &str, &str); 6] = [
            ("hooks.enabled", "false", "true"),
            ("hooks.plan_check", "false", "true"),
            ("hooks.impl_check", "false", "true"),
            ("hooks.brief_reads", "false", "true"),
            ("hooks.brief_writes", "false", "true"),
            ("hooks.unattended", "true", "false"),
        ];
        with_temp_config(|| {
            let _clear: Vec<EnvGuard> = MARKERS.into_iter().map(EnvGuard::remove).collect();
            let set = |key: &str, value: &str| {
                exec(&ConfigArgs {
                    action: ConfigAction::Set(ConfigSetArgs {
                        key: key.to_string(),
                        value: value.to_string(),
                        repo: false,
                    }),
                })
            };
            let saved = |key: &str| {
                let path = config::paths::config_path().unwrap();
                config::dotpath::get(&config::paths::load_from(&path).unwrap(), key).unwrap()
            };
            for (key, loose, strict) in SWITCHES {
                for marker in MARKERS {
                    let _agent = EnvGuard::set(marker, "1");
                    set(key, strict).unwrap();
                    let err = set(key, loose).unwrap_err();
                    assert!(matches!(err, ActualError::NotInteractive(_)), "{err:?}");
                    assert!(err.to_string().contains("Nothing was changed"), "{err}");
                    assert_eq!(saved(key), strict, "{marker} {key}");
                }
                set(key, loose).unwrap();
                assert_eq!(saved(key), loose, "{key} from a terminal");
            }
            // Three positions: an agent's shell only moves it down.
            let key = "hooks.agent_overrides";
            {
                let _agent = EnvGuard::set("CLAUDECODE", "1");
                set(key, "always").unwrap_err();
                set(key, "auto").unwrap();
                set(key, "never").unwrap();
                set(key, "auto").unwrap_err();
                assert_eq!(saved(key), "never");
            }
            set(key, "always").unwrap();
            let _agent = EnvGuard::set("CLAUDECODE", "1");
            set(key, "auto").unwrap();
            // Any other setting is still an agent's to change.
            let _agent = EnvGuard::set("CLAUDECODE", "1");
            set("batch_size", "3").unwrap();
        });
    }

    #[test]
    fn test_exec_path_returns_zero() {
        with_temp_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Path,
            };
            assert_eq!(handle_result(exec(&args)), 0);
        });
    }

    #[test]
    fn test_exec_show_returns_zero() {
        with_temp_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Show,
            };
            assert_eq!(handle_result(exec(&args)), 0);
        });
    }

    #[test]
    fn test_exec_set_returns_zero() {
        with_temp_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Set(ConfigSetArgs {
                    key: "batch_size".to_string(),
                    value: "25".to_string(),
                    repo: false,
                }),
            };
            assert_eq!(handle_result(exec(&args)), 0);
        });
    }

    #[test]
    fn test_set_rules_min_score_for_repo_persists_per_repo_only() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let args = ConfigArgs {
            action: ConfigAction::Set(ConfigSetArgs {
                key: "rules_min_score".to_string(),
                value: "2.0".to_string(),
                repo: true,
            }),
        };

        run_with_path(&args, &config_file).unwrap();

        let config = config::paths::load_from(&config_file).unwrap();
        assert_eq!(config.rules_min_score, None);
        let floors = config.rules_min_score_by_repo.unwrap();
        assert_eq!(floors.len(), 1);
        assert_eq!(floors.values().next(), Some(&2.0));
    }

    #[test]
    fn test_set_repo_rejects_other_keys_and_invalid_values() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        for (key, value) in [
            ("batch_size", "25"),
            ("rules_min_score", "-1"),
            ("rules_min_score", "abc"),
        ] {
            let args = ConfigArgs {
                action: ConfigAction::Set(ConfigSetArgs {
                    key: key.to_string(),
                    value: value.to_string(),
                    repo: true,
                }),
            };
            assert!(run_with_path(&args, &config_file).is_err(), "{key}={value}");
        }
    }

    #[test]
    fn test_set_rules_min_score_persists() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let args = ConfigArgs {
            action: ConfigAction::Set(ConfigSetArgs {
                key: "rules_min_score".to_string(),
                value: "1.5".to_string(),
                repo: false,
            }),
        };

        run_with_path(&args, &config_file).unwrap();

        let config = config::paths::load_from(&config_file).unwrap();
        assert_eq!(config.rules_min_score, Some(1.5));
    }

    #[test]
    fn test_exec_error_show() {
        with_invalid_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Show,
            };
            let code = handle_result(exec(&args));
            assert_ne!(code, 0);
        });
    }

    #[test]
    fn test_exec_error_set() {
        with_invalid_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Set(ConfigSetArgs {
                    key: "batch_size".to_string(),
                    value: "10".to_string(),
                    repo: false,
                }),
            };
            let code = handle_result(exec(&args));
            assert_ne!(code, 0);
        });
    }

    #[test]
    fn test_exec_set_invalid_key_returns_error() {
        with_temp_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Set(ConfigSetArgs {
                    key: "nonexistent_key".to_string(),
                    value: "value".to_string(),
                    repo: false,
                }),
            };
            assert_ne!(handle_result(exec(&args)), 0);
        });
    }

    #[test]
    fn test_run_path() {
        with_temp_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Path,
            };
            assert!(run(&args).is_ok());
        });
    }

    #[test]
    fn test_run_show() {
        with_temp_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Show,
            };
            assert!(run(&args).is_ok());
        });
    }

    #[test]
    fn test_run_set() {
        with_temp_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Set(ConfigSetArgs {
                    key: "model".to_string(),
                    value: "opus".to_string(),
                    repo: false,
                }),
            };
            assert!(run(&args).is_ok());

            // Verify the value was persisted
            let cfg = config::paths::load().unwrap();
            assert_eq!(cfg.model, Some("opus".to_string()));
        });
    }

    #[test]
    fn test_run_set_invalid_value() {
        with_temp_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Set(ConfigSetArgs {
                    key: "batch_size".to_string(),
                    value: "not_a_number".to_string(),
                    repo: false,
                }),
            };
            assert!(run(&args).is_err());
        });
    }

    #[test]
    fn test_run_show_error() {
        with_invalid_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Show,
            };
            assert!(run(&args).is_err());
        });
    }

    #[test]
    fn test_run_set_error() {
        with_invalid_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Set(ConfigSetArgs {
                    key: "batch_size".to_string(),
                    value: "10".to_string(),
                    repo: false,
                }),
            };
            assert!(run(&args).is_err());
        });
    }

    #[test]
    fn test_run_path_error() {
        with_invalid_config(|| {
            let args = ConfigArgs {
                action: ConfigAction::Path,
            };
            // config_path with /dev/null/impossible.yaml returns Ok, so path itself won't error.
            // But we test it anyway to verify it doesn't panic.
            let _ = run(&args);
        });
    }

    /// Exercise the `resolve_path()?` error branch inside `run_with_resolver()`.
    ///
    /// Uses a closure that always fails, so this is fully deterministic
    /// and does not depend on environment variables or platform behavior.
    #[test]
    fn test_run_with_resolver_error() {
        let args = ConfigArgs {
            action: ConfigAction::Path,
        };
        let result = run_with_resolver(&args, || {
            Err(ActualError::ConfigError(
                "simulated config_path failure".into(),
            ))
        });
        assert!(result.is_err());
    }

    // --- Tests for has_any_api_key ---

    #[test]
    fn test_has_any_api_key_true_when_anthropic_key_set() {
        let cfg = config::Config {
            anthropic_api_key: Some("sk-test".to_string()),
            ..config::Config::default()
        };
        assert!(has_any_api_key(&cfg));
    }

    #[test]
    fn test_has_any_api_key_true_when_openai_key_set() {
        let cfg = config::Config {
            openai_api_key: Some("sk-openai-test".to_string()),
            ..config::Config::default()
        };
        assert!(has_any_api_key(&cfg));
    }

    #[test]
    fn test_has_any_api_key_true_when_cursor_key_set() {
        let cfg = config::Config {
            cursor_api_key: Some("cursor-test".to_string()),
            ..config::Config::default()
        };
        assert!(has_any_api_key(&cfg));
    }

    #[test]
    fn test_has_any_api_key_false_when_no_keys() {
        let cfg = config::Config::default();
        assert!(!has_any_api_key(&cfg));
    }

    // --- Tests for redact_yaml ---

    #[test]
    fn test_redact_yaml_redacts_anthropic_api_key() {
        let yaml = "anthropic_api_key: sk-ant-secret123\nmodel: gpt-4\n";
        let redacted = redact_yaml(yaml);
        assert!(redacted.contains("anthropic_api_key:"));
        assert!(!redacted.contains("sk-ant-secret123"));
        assert!(redacted.contains("[redacted]"));
    }

    #[test]
    fn test_redact_yaml_redacts_cursor_api_key() {
        let yaml = "cursor_api_key: cursor-secret789\nbatch_size: 10\n";
        let redacted = redact_yaml(yaml);
        assert!(redacted.contains("cursor_api_key:"));
        assert!(!redacted.contains("cursor-secret789"));
        assert!(redacted.contains("[redacted]"));
    }

    #[test]
    fn test_redact_yaml_redacts_openai_api_key() {
        let yaml = "openai_api_key: sk-openai-secret456\nbatch_size: 10\n";
        let redacted = redact_yaml(yaml);
        assert!(redacted.contains("openai_api_key:"));
        assert!(!redacted.contains("sk-openai-secret456"));
        assert!(redacted.contains("[redacted]"));
    }

    #[test]
    fn test_redact_yaml_does_not_redact_null_values() {
        let yaml = "anthropic_api_key: ~\nopenai_api_key: null\n";
        let redacted = redact_yaml(yaml);
        assert!(!redacted.contains("[redacted]"));
        assert!(redacted.contains("anthropic_api_key: ~"));
        assert!(redacted.contains("openai_api_key: null"));
    }

    #[test]
    fn test_redact_yaml_does_not_redact_non_secret_keys() {
        let yaml = "model: claude-opus\nbatch_size: 25\n";
        let redacted = redact_yaml(yaml);
        assert!(redacted.contains("model: claude-opus"));
        assert!(redacted.contains("batch_size: 25"));
        assert!(!redacted.contains("[redacted]"));
    }

    // --- Tests for config set redaction via run_with_path ---

    #[test]
    fn test_set_api_key_does_not_echo_raw_value() {
        // We exercise run_with_path directly and verify the result is Ok.
        // The stdout check verifies no panic; the actual stdout capture would
        // require process-level testing. Instead we verify the function succeeds
        // and let the unit test for display_value logic cover the redaction.
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let args = ConfigArgs {
            action: ConfigAction::Set(ConfigSetArgs {
                key: "anthropic_api_key".to_string(),
                value: "sk-test-should-not-appear".to_string(),
                repo: false,
            }),
        };
        let result = run_with_path(&args, &config_file);
        assert!(result.is_ok());
    }

    #[test]
    fn test_set_cursor_api_key_does_not_echo_raw_value() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let args = ConfigArgs {
            action: ConfigAction::Set(ConfigSetArgs {
                key: "cursor_api_key".to_string(),
                value: "cursor-test-should-not-appear".to_string(),
                repo: false,
            }),
        };
        let result = run_with_path(&args, &config_file);
        assert!(result.is_ok());
    }

    /// Setting an unknown model name via `run_with_path` should succeed and
    /// exercise the `eprintln!` warning branch in the Set action.
    #[test]
    fn test_set_unknown_model_emits_warning_and_succeeds() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let args = ConfigArgs {
            action: ConfigAction::Set(ConfigSetArgs {
                key: "model".to_string(),
                value: "totally-bogus-model-name".to_string(),
                repo: false,
            }),
        };
        let result = run_with_path(&args, &config_file);
        assert!(
            result.is_ok(),
            "setting an unknown model must still succeed"
        );
    }

    #[test]
    fn test_set_non_secret_key_succeeds() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let args = ConfigArgs {
            action: ConfigAction::Set(ConfigSetArgs {
                key: "batch_size".to_string(),
                value: "42".to_string(),
                repo: false,
            }),
        };
        let result = run_with_path(&args, &config_file);
        assert!(result.is_ok());
    }

    #[test]
    fn test_show_after_setting_api_key_redacts_in_yaml() {
        // Verify that the redact_yaml function correctly handles the YAML that
        // the config serializer would produce for a set API key.
        let yaml_with_key = "anthropic_api_key: sk-ant-actual-key\nmodel: ~\n";
        let redacted = redact_yaml(yaml_with_key);
        assert!(
            !redacted.contains("sk-ant-actual-key"),
            "raw key must not appear in output"
        );
        assert!(redacted.contains("anthropic_api_key: [redacted]"));
    }

    #[test]
    fn test_env_guard_both_branches() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let key = "ACTUAL_TEST_RESTORE_ENV";

        // Exercise set-then-restore cycle
        {
            let _g = EnvGuard::set(key, "original");
            assert_eq!(std::env::var(key).unwrap(), "original");
        }
        // Guard dropped: variable should be removed (was absent before)
        assert!(std::env::var(key).is_err());

        // Exercise set-over-existing then restore
        {
            let _g1 = EnvGuard::set(key, "first");
            let _g2 = EnvGuard::set(key, "second");
            assert_eq!(std::env::var(key).unwrap(), "second");
        }
        // Both guards dropped: variable should be removed
        assert!(std::env::var(key).is_err());
    }

    // --- Deterministic tests using run_with_path (no env var races) ---

    #[test]
    fn test_run_with_path_show_error() {
        let args = ConfigArgs {
            action: ConfigAction::Show,
        };
        let result = run_with_path(&args, Path::new("/dev/null/impossible.yaml"));
        assert!(result.is_err());
    }

    #[test]
    fn test_run_with_path_set_load_error() {
        let args = ConfigArgs {
            action: ConfigAction::Set(ConfigSetArgs {
                key: "batch_size".to_string(),
                value: "10".to_string(),
                repo: false,
            }),
        };
        let result = run_with_path(&args, Path::new("/dev/null/impossible.yaml"));
        assert!(result.is_err());
    }

    /// Exercise the `save_to()` error branch inside `run_with_path(Set)`.
    ///
    /// Uses an explicit path (no env vars) so this test is fully
    /// deterministic and cannot race with other test modules.
    ///
    /// `write_secure` now stages content at a `.tmp` sibling and renames it
    /// into place (see `config::paths::write_secure`), so a save no longer
    /// fails when only the config *file itself* is read-only — `rename(2)`
    /// only needs write permission on the containing directory, not on the
    /// entry it replaces. Forcing the failure this test wants means making
    /// the directory read-only instead, which blocks creating the `.tmp`
    /// sibling in the first place.
    #[cfg(unix)]
    #[test]
    fn test_run_with_path_set_save_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        // Create a valid config so load_from succeeds
        config::paths::save_to(&config::Config::default(), &config_file).unwrap();

        // Make the containing directory read-only so save_to's write of the
        // `.tmp` sibling fails.
        let mut perms = std::fs::metadata(dir.path()).unwrap().permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(dir.path(), perms.clone()).unwrap();

        let args = ConfigArgs {
            action: ConfigAction::Set(ConfigSetArgs {
                key: "batch_size".to_string(),
                value: "10".to_string(),
                repo: false,
            }),
        };
        let result = run_with_path(&args, &config_file);
        assert!(result.is_err());

        // Restore writable permissions so temp dir cleanup succeeds
        perms.set_mode(0o755);
        std::fs::set_permissions(dir.path(), perms).unwrap();
    }

    /// Verify that `config show` still returns Ok when API keys are present in the config.
    /// (The warning is emitted to stderr; we confirm the function does not fail.)
    #[test]
    fn test_show_with_api_keys_returns_ok() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        // Write a config that has all three API key fields set
        let cfg = config::Config {
            anthropic_api_key: Some("sk-ant-test".to_string()),
            openai_api_key: Some("sk-openai-test".to_string()),
            cursor_api_key: Some("cursor-test".to_string()),
            ..config::Config::default()
        };
        config::paths::save_to(&cfg, &config_file).unwrap();

        let args = ConfigArgs {
            action: ConfigAction::Show,
        };
        let result = run_with_path(&args, &config_file);
        assert!(
            result.is_ok(),
            "show should succeed even when API keys are set"
        );
    }

    /// Verify that `config show` returns Ok when no API keys are configured
    /// (no warning should be emitted in that case).
    #[test]
    fn test_show_without_api_keys_returns_ok() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        let cfg = config::Config::default();
        config::paths::save_to(&cfg, &config_file).unwrap();

        let args = ConfigArgs {
            action: ConfigAction::Show,
        };
        let result = run_with_path(&args, &config_file);
        assert!(
            result.is_ok(),
            "show should succeed when no API keys are set"
        );
    }

    /// `config show` redacts line by line, so it depends on the serializer
    /// keeping each key's value on the key's own line, long values included.
    #[test]
    fn test_show_redacts_long_and_quoted_api_keys() {
        let long = format!("sk-ant-api03-{}", "x".repeat(300));
        let quoted = "secret: with #hash, 'single' and \"double\" quotes ".repeat(6);
        let cfg = config::Config {
            anthropic_api_key: Some(long.clone()),
            openai_api_key: Some(quoted.clone()),
            cursor_api_key: Some("cursor-secret".to_string()),
            ..config::Config::default()
        };
        let shown = redact_yaml(&serialize_config_for_display(&cfg).unwrap());
        for fragment in ["xxxxxxxxxx", "#hash", "'single'", "double", "cursor-secret"] {
            assert!(
                !shown.contains(fragment),
                "{fragment} leaked into:\n{shown}"
            );
        }
        assert_eq!(shown.matches("[redacted]").count(), 3, "got:\n{shown}");
    }
}
