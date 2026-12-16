use crate::cli::args::{CacheAction, CacheArgs};
use crate::config;
use crate::error::ActualError;

pub fn exec(args: &CacheArgs) -> Result<(), ActualError> {
    run_with_resolver(args, config::paths::config_path)
}

fn run_with_resolver(
    args: &CacheArgs,
    resolve_path: impl FnOnce() -> Result<std::path::PathBuf, ActualError>,
) -> Result<(), ActualError> {
    let path = resolve_path()?;
    run_with_path(args, &path)
}

fn run_with_path(args: &CacheArgs, path: &std::path::Path) -> Result<(), ActualError> {
    match &args.action {
        CacheAction::Clear => {
            let (mut had_analysis, mut had_tailoring) = config::cache_file::clear(path)
                .map_err(|e| ActualError::ConfigError(format!("Failed to clear cache: {e}")))?;
            let mut legacy_cleanup_failed = false;

            // Earlier versions kept the caches in the config file itself.
            // Loading and saving it drops them; a config that won't load
            // still had its cache files cleared above.
            let raw = config::paths::read_capped(path, config::paths::MAX_LEGACY_CONFIG_SIZE)
                .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            let (old_analysis, old_tailoring) = config::paths::legacy_cache_keys(&raw);
            if old_analysis || old_tailoring {
                match config::paths::load_from(path)
                    .and_then(|cfg| config::paths::save_to(&cfg, path))
                {
                    Ok(()) => {
                        had_analysis |= old_analysis;
                        had_tailoring |= old_tailoring;
                    }
                    Err(e) => {
                        legacy_cleanup_failed = true;
                        eprintln!(
                            "Couldn't remove old cache entries from {}: {e}\nFix or move that file, \
                             then run `actual cache clear` again.",
                            path.display()
                        );
                    }
                }
            }

            match (had_analysis, had_tailoring) {
                (false, false) if !legacy_cleanup_failed => {
                    println!("No cache entries to clear.");
                }
                _ => {
                    if had_analysis {
                        println!("Cleared cached analysis.");
                    }
                    if had_tailoring {
                        println!("Cleared cached tailoring.");
                    }
                }
            }

            if legacy_cleanup_failed {
                eprintln!("Cache cleanup incomplete: legacy cache entries remain.");
            }

            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::types::RepoAnalysis;
    use crate::cli::args::{CacheAction, CacheArgs};
    use crate::cli::commands::handle_result;
    use crate::config::types::{CachedAnalysis, CachedTailoring};
    use crate::tailoring::types::{TailoringOutput, TailoringSummary};
    use tempfile::tempdir;

    fn make_args_clear() -> CacheArgs {
        CacheArgs {
            action: CacheAction::Clear,
        }
    }

    fn sample_analysis() -> CachedAnalysis {
        CachedAnalysis {
            repo_path: "/repo".to_string(),
            head_commit: Some("abc123".to_string()),
            config_hash: Some("hash".to_string()),
            analysis: RepoAnalysis {
                is_monorepo: false,
                workspace_type: None,
                projects: vec![],
            },
            analyzed_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn test_clear_when_no_cache_reports_nothing_to_clear() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        config::paths::save_to(&config::Config::default(), &config_file).unwrap();

        run_with_path(&make_args_clear(), &config_file).unwrap();
        config::paths::load_from(&config_file).unwrap();
    }

    /// Both cache files, a staging copy, and the cache blocks an earlier
    /// version left in the config all go; the settings stay.
    #[test]
    fn test_clear_removes_cache_files_and_old_config_blocks() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        std::fs::write(
            &config_file,
            "model: opus\nbatch_size: 20\ncached_tailoring:\n  cache_key: old\n",
        )
        .unwrap();
        config::cache_file::save_analysis(&config_file, &sample_analysis());
        config::cache_file::save_tailoring(
            &config_file,
            &CachedTailoring {
                cache_key: "key".to_string(),
                repo_path: "/repo".to_string(),
                tailoring: TailoringOutput {
                    files: vec![],
                    skipped_adrs: vec![],
                    summary: TailoringSummary::default(),
                },
                tailored_at: chrono::Utc::now(),
            },
        );
        std::fs::write(dir.path().join("tailoring-cache.yaml.tmp"), "staged").unwrap();

        run_with_path(&make_args_clear(), &config_file).unwrap();

        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        // The empty lock is what rewriting the old config leaves behind.
        assert_eq!(left, ["config.yaml", "config.yaml.lock"]);
        let raw = std::fs::read_to_string(&config_file).unwrap();
        assert!(!raw.contains("cached_"), "{raw}");
        let loaded = config::paths::load_from(&config_file).unwrap();
        assert_eq!(loaded.model.as_deref(), Some("opus"));
        assert_eq!(loaded.batch_size, Some(20));
    }

    /// A config that won't load can't stop `cache clear` from deleting the
    /// cache files.
    #[test]
    fn test_clear_works_when_config_does_not_load() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        std::fs::write(&config_file, "cached_analysis: {{{{ not yaml").unwrap();
        config::cache_file::save_analysis(&config_file, &sample_analysis());

        run_with_path(&make_args_clear(), &config_file).unwrap();

        assert!(!dir.path().join("analysis-cache.yaml").exists());
    }

    #[test]
    fn test_exec_returns_ok() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        let args = make_args_clear();
        let result = run_with_resolver(&args, || Ok(config_file.clone()));
        assert!(result.is_ok());
    }

    #[test]
    fn test_exec_error_on_invalid_path() {
        let args = make_args_clear();
        let result = run_with_resolver(&args, || {
            Err(ActualError::ConfigError("simulated failure".into()))
        });
        assert!(result.is_err());
    }

    #[test]
    fn test_handle_result_exec_returns_zero() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let args = make_args_clear();
        let result = run_with_path(&args, &config_file);
        assert_eq!(handle_result(result), 0);
    }

    #[test]
    fn test_exec_uses_config_path_via_env_var() {
        use crate::testutil::{EnvGuard, ENV_MUTEX};

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // Redirect the real config path to a temp file via ACTUAL_CONFIG.
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        config::paths::save_to(&config::Config::default(), &config_file).unwrap();

        let _guard = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());
        let args = make_args_clear();
        let result = exec(&args);

        assert!(result.is_ok());
    }
}
