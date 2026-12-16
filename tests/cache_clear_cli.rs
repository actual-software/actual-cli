use assert_cmd::Command;
use predicates::prelude::*;

/// The binary, with no machine sign-in or update check involved.
fn cmd() -> Command {
    let mut cmd = assert_cmd::cargo::cargo_bin_cmd!("actual");
    cmd.env_remove("ACTUAL_TOKEN");
    cmd.env_remove("ACTUAL_CONFIG_DIR");
    cmd.env("ACTUAL_NO_UPDATE_CHECK", "1");
    cmd
}

fn clear(config_file: &std::path::Path) -> assert_cmd::assert::Assert {
    cmd()
        .args(["cache", "clear"])
        .env("ACTUAL_CONFIG", config_file.to_str().unwrap())
        .assert()
}

/// A malformed legacy config fails to drop its cached blocks. `cache clear`
/// says so, and must not also claim there was nothing to clear.
#[test]
fn test_cache_clear_malformed_legacy_config_reports_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    let original = "cached_analysis: {{{{ not yaml\n";
    std::fs::write(&config_file, original).unwrap();

    clear(&config_file)
        .success()
        .stdout(predicate::str::contains("No cache entries to clear.").not())
        .stdout(predicate::str::contains("Cleared cached").not())
        .stderr(predicate::str::contains(
            "Cache cleanup incomplete: legacy cache entries remain.",
        ));

    assert_eq!(std::fs::read_to_string(&config_file).unwrap(), original);
}

/// With nothing cached and nothing failing, `cache clear` says so, and
/// doesn't call the clear incomplete.
#[test]
fn test_cache_clear_empty_reports_nothing_to_clear() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    std::fs::write(&config_file, "model: opus\n").unwrap();

    clear(&config_file)
        .success()
        .stdout(predicate::str::contains("No cache entries to clear."))
        .stderr(predicate::str::contains("incomplete").not());
}

/// A read-only directory stops the legacy rewrite. The warning is reported,
/// the cache is still there, and the output must say cleanup is incomplete.
#[test]
#[cfg(unix)]
fn test_cache_clear_readonly_dir_reports_incomplete() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    let original = "model: opus\nbatch_size: 20\ncached_tailoring:\n  cache_key: old\n";
    std::fs::write(&config_file, original).unwrap();

    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    // Root ignores directory permissions, so the rewrite would succeed and
    // there is no failure to report; skip in that environment.
    let probe = dir.path().join("probe");
    if std::fs::write(&probe, b"x").is_ok() {
        let _ = std::fs::remove_file(&probe);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }

    let assert = clear(&config_file)
        .success()
        .stdout(predicate::str::contains("No cache entries to clear.").not())
        .stderr(predicate::str::contains(
            "Cache cleanup incomplete: legacy cache entries remain.",
        ));
    drop(assert);

    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(std::fs::read_to_string(&config_file).unwrap(), original);
}

/// A standalone cache file is cleared even when legacy cleanup fails; both
/// outcomes are reported.
#[test]
fn test_cache_clear_partial_reports_cleared_and_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yaml");
    let original = "cached_analysis: {{{{ not yaml\n";
    std::fs::write(&config_file, original).unwrap();
    let analysis_cache = dir.path().join("analysis-cache.yaml");
    std::fs::write(&analysis_cache, "repo_path: /repo\n").unwrap();

    clear(&config_file)
        .success()
        .stdout(predicate::str::contains("Cleared cached analysis."))
        .stdout(predicate::str::contains("No cache entries to clear.").not())
        .stderr(predicate::str::contains(
            "Cache cleanup incomplete: legacy cache entries remain.",
        ));

    assert!(!analysis_cache.exists());
    assert_eq!(std::fs::read_to_string(&config_file).unwrap(), original);
}
