use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::ActualError;

fn config_error(msg: impl std::fmt::Display) -> ActualError {
    ActualError::ConfigError(msg.to_string())
}

/// Returns the config directory: `~/.actualai/actual/`.
///
/// Resolution order:
/// 1. If `ACTUAL_CONFIG` is set, return its parent directory.
/// 2. If `ACTUAL_CONFIG_DIR` is set, return that path.
/// 3. Otherwise, `$HOME/.actualai/actual`.
pub fn config_dir() -> Result<PathBuf, ActualError> {
    config_dir_with_home(dirs::home_dir())
}

fn validate_actual_config(path: &Path) -> Result<(), ActualError> {
    if !path.is_absolute() {
        return Err(config_error("ACTUAL_CONFIG must be an absolute path"));
    }
    if path
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(config_error(
            "ACTUAL_CONFIG must not contain '..' components",
        ));
    }
    Ok(())
}

fn config_dir_with_home(home: Option<PathBuf>) -> Result<PathBuf, ActualError> {
    if let Ok(config_file) = std::env::var("ACTUAL_CONFIG") {
        let p = PathBuf::from(config_file);
        validate_actual_config(&p)?;
        return p
            .parent()
            .map(|d| d.to_path_buf())
            .ok_or_else(|| config_error("ACTUAL_CONFIG has no parent directory"));
    }

    if let Ok(dir) = std::env::var("ACTUAL_CONFIG_DIR") {
        let dir_path = PathBuf::from(&dir);
        if !dir_path.is_absolute() {
            return Err(config_error("ACTUAL_CONFIG_DIR must be an absolute path"));
        }
        if dir_path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(config_error(
                "ACTUAL_CONFIG_DIR must not contain '..' components",
            ));
        }
        return Ok(dir_path);
    }

    home.map(|h| h.join(".actualai").join("actual"))
        .ok_or_else(|| config_error("Unable to determine home directory"))
}

/// Returns the config file path: `~/.actualai/actual/config.yaml`.
///
/// If `ACTUAL_CONFIG` is set, that exact path is returned.
/// Otherwise returns `config_dir()?.join("config.yaml")`.
pub fn config_path() -> Result<PathBuf, ActualError> {
    if let Ok(path) = std::env::var("ACTUAL_CONFIG") {
        let p = PathBuf::from(path);
        validate_actual_config(&p)?;
        return Ok(p);
    }
    Ok(config_dir()?.join("config.yaml"))
}

/// Load config from disk using the default config path.
///
/// If the file is absent, creates it with [`Config::default()`] and returns that.
/// On unix, sets file permissions to `0600`.
pub fn load() -> Result<Config, ActualError> {
    load_from(&config_path()?)
}

/// Load config from a specific path.
///
/// If the file does not exist, creates it with [`Config::default()`] and returns
/// that default. On unix, the created file has permissions `0600`.
pub fn load_from(path: &Path) -> Result<Config, ActualError> {
    match read_capped(path, MAX_LEGACY_CONFIG_SIZE) {
        Ok((bytes, _)) if bytes.len() > MAX_LEGACY_CONFIG_SIZE => Err(config_error(format!(
            "Config file {} is too large (over 30 MiB). Move it aside and set your settings \
             again with `actual config set`.",
            path.display()
        ))),
        Ok((bytes, read_stamp)) => {
            let oversized = bytes.len() > MAX_CONFIG_SIZE;
            let contents = String::from_utf8(bytes)
                .map_err(|e| config_error(format!("Config file is not valid UTF-8: {e}")))?;
            let config = crate::yaml::from_str(&contents)
                .map_err(|e| config_error(format!("Failed to parse config YAML: {e}")))?;
            let (old_analysis, old_tailoring) = legacy_cache_keys(&contents);
            if oversized || old_analysis || old_tailoring {
                drop_legacy_caches(path, &config, read_stamp, oversized)?;
            }
            Ok(config)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let default = Config::default();
            save_to(&default, path)?;
            Ok(default)
        }
        Err(e) => Err(config_error(format!("Failed to read config file: {e}"))),
    }
}

/// Save config to disk using the default config path.
///
/// Creates the parent directory recursively if needed.
/// On unix, sets file permissions to `0600`.
pub fn save(config: &Config) -> Result<(), ActualError> {
    save_to(config, &config_path()?)
}

/// Save config to a specific path.
///
/// Creates the parent directory recursively if needed.
/// On unix, creates the file with permissions `0600` atomically (no TOCTOU gap).
pub fn save_to(config: &Config, path: &Path) -> Result<(), ActualError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| config_error(format!("Failed to create config directory: {e}")))?;
    }

    let yaml = config_yaml(config, path)?;
    write_config_secure(path, &yaml)?;

    Ok(())
}

/// The largest config file this version writes or loads as-is. The file
/// holds settings and per-repo state only; caches live in their own files
/// (see [`crate::config::cache_file`]).
pub const MAX_CONFIG_SIZE: usize = 1024 * 1024;

/// The largest config file an earlier version could write: two caches of up
/// to [`CACHE_MAX_SIZE_BYTES`](crate::config::types::CACHE_MAX_SIZE_BYTES)
/// each, measured before they gained a level of indentation inside the file
/// (at most half again on the shortest lines). Such a file still loads, and
/// [`drop_legacy_caches`] rewrites it without the caches, as it does a
/// smaller file that still holds them.
///
/// Remove this, [`drop_legacy_caches`] and the old-entry scrub in
/// `actual cache clear` once the update check's `minimum_version` is at or
/// past the release that moved the caches out (actual-cli #1107). The empty
/// `config.yaml.lock` a rewrite leaves beside the config can stay: holders
/// only ever `try_lock` it, and a later release can delete it.
pub(crate) const MAX_LEGACY_CONFIG_SIZE: usize = 30 * 1024 * 1024;

/// Whether config text an earlier version wrote still holds its top-level
/// `cached_analysis` and `cached_tailoring` blocks.
pub(crate) fn legacy_cache_keys(contents: &str) -> (bool, bool) {
    let has = |key: &str| contents.lines().any(|line| line.starts_with(key));
    (has("cached_analysis:"), has("cached_tailoring:"))
}

/// What a mtime and length looked like when a file was read, to tell whether
/// another process rewrote it since.
type ReadStamp = (u64, Option<std::time::SystemTime>);

fn stamp(metadata: &std::fs::Metadata) -> ReadStamp {
    (metadata.len(), metadata.modified().ok())
}

/// Read at most `limit + 1` bytes of `path` through one open handle, with
/// the handle's stamp. A result longer than `limit` means the file is too
/// large; memory stays bounded however large the file is.
pub(crate) fn read_capped(path: &Path, limit: usize) -> std::io::Result<(Vec<u8>, ReadStamp)> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let read_stamp = stamp(&file.metadata()?);
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    Ok((bytes, read_stamp))
}

/// `config` as YAML, or an error naming `path` when it would be over
/// [`MAX_CONFIG_SIZE`]. Every config write goes through this.
fn config_yaml(config: &Config, path: &Path) -> Result<String, ActualError> {
    let yaml = crate::yaml::to_string(config)
        .map_err(|e| config_error(format!("Failed to serialize config to YAML: {e}")))?;
    if yaml.len() > MAX_CONFIG_SIZE {
        return Err(config_error(format!(
            "Config file {} is too large (over 1 MiB). Run `actual adr-bot --reset-rejections` \
             in repositories whose rejected ADRs you no longer need, or move the file aside and \
             set your settings again with `actual config set`.",
            path.display()
        )));
    }
    Ok(yaml)
}

/// Rewrite a config file that still holds the cache blocks an earlier
/// version kept in it, once: the rewritten file has none, so later loads
/// neither rewrite nor write. `config` was parsed from it, so the caches are
/// already gone; settings too large on their own still fail.
///
/// Several `actual` processes can load the same file at once (agent hooks),
/// so only the one holding `config.yaml.lock` rewrites it, and only if the
/// file is unchanged since `read_stamp`. Any other outcome leaves the file to
/// the next load; the parsed config is good either way.
fn drop_legacy_caches(
    path: &Path,
    config: &Config,
    read_stamp: ReadStamp,
    oversized: bool,
) -> Result<(), ActualError> {
    let yaml = config_yaml(config, path)?;
    let mut lock_name = path.file_name().unwrap_or_default().to_os_string();
    lock_name.push(".lock");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let Ok(lock) = options.open(path.with_file_name(lock_name)) else {
        if oversized {
            warn_not_rewritten(path);
        }
        return Ok(());
    };
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let unchanged = std::fs::metadata(path).is_ok_and(|m| stamp(&m) == read_stamp);
    if unchanged && write_config_secure(path, &yaml).is_err() && oversized {
        warn_not_rewritten(path);
    }
    Ok(())
}

/// Each load of a config that can't be rewritten parses all of it again, so
/// say how to make loads fast.
fn warn_not_rewritten(path: &Path) {
    tracing::warn!(
        "{} still holds old caches and couldn't be shrunk, so every command reads all of it. \
         Make it writable, or run `actual cache clear` where it is.",
        path.display()
    );
}

/// Write config content to a file, ensuring it is never world-readable.
fn write_config_secure(path: &Path, content: &str) -> Result<(), ActualError> {
    write_secure(path, content.as_bytes())
        .map_err(|e| config_error(format!("Failed to write config file: {e}")))
}

/// The sibling path `write_secure` stages its content at before renaming into
/// place: `<path>` with `.tmp` appended to the file name (not the extension —
/// a path already ending in `.json` must not become `.tmp` by replacing it).
pub(super) fn tmp_sibling(path: &Path) -> PathBuf {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    path.with_file_name(tmp_name)
}

/// Write `bytes` to `path` atomically, ensuring the file is never
/// world-readable.
///
/// On unix, stages the content at a sibling `.tmp` path (`O_CREAT |
/// mode(0o600)`, so it is created with restricted permissions from the
/// start — no TOCTOU gap between an ordinary write and a later `chmod`),
/// `fsync`s it, and renames it into place — `rename(2)` on the same
/// filesystem is atomic, so `path` is either the previous complete content
/// or the new complete content, never a partial write. Without this, a
/// process killed mid-write leaves `path` truncated; for a caller like
/// `governance_session::store` that treats an unparseable file as "start
/// fresh," a truncated write would silently reset session state — including
/// dropping a recorded human override — rather than merely losing this one
/// write. On non-unix, falls back to a plain (non-atomic) write. Shared by
/// every module under `config_dir()` that writes a file of its own (config,
/// tokens, credentials, plan-check session/audit state, the scope and model
/// caches) so the secure-creation idiom is written once rather than
/// re-implemented per caller — `crate::auth::store` still keeps a thin
/// wrapper of its own, but only to create a parent directory and translate
/// the error type, not to re-implement the write itself.
#[cfg(unix)]
pub fn write_secure(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp_path = tmp_sibling(path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp_path, path)
}

/// Append `bytes` to `path`, leaving it readable and writable by the owner
/// only. A missing file is created that way, and an existing one is
/// restricted before anything is written, so a file made by another tool or
/// under a looser umask stops exposing what is appended to it. Unlike
/// [`write_secure`], never truncates — for an append-only log where every
/// prior line must survive. A path that is not a regular file, or whose mode
/// this account cannot change, gets nothing.
#[cfg(unix)]
pub fn append_secure(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
    // Opening a pipe to write waits for a reader, so one is refused unopened.
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_fifo()) {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)
}

#[cfg(not(unix))]
pub fn write_secure(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // No 0600 mode bit off unix, but still atomic: stage-then-rename is what
    // actually matters for the crash-safety property `write_secure` exists
    // for (see the unix doc comment above).
    let tmp_path = tmp_sibling(path);
    std::fs::write(&tmp_path, bytes)?;
    std::fs::rename(&tmp_path, path)
}

#[cfg(not(unix))]
pub fn append_secure(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?;
    file.write_all(bytes)
}

/// Remove `path` and, best-effort, the `.tmp` staging sibling
/// [`write_secure`] may have left behind — a process killed between staging
/// and rename leaves that sibling holding the same plaintext content `path`
/// would have received, so a caller deleting `path` for its content (secrets,
/// credentials) must not leave a readable copy behind under a different
/// name. Idempotent: a missing `path` or missing sibling is success either
/// way, matching `write_secure`'s own best-effort staging.
pub fn remove_secure(path: &Path) -> std::io::Result<()> {
    remove_if_present(path)?;
    remove_if_present(&tmp_sibling(path))
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use tempfile::tempdir;

    #[test]
    fn test_env_guard_restores_both_config_vars() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // Set both env vars
        {
            let _g1 = EnvGuard::set("ACTUAL_CONFIG", "/tmp/saved_config.yaml");
            let _g2 = EnvGuard::set("ACTUAL_CONFIG_DIR", "/tmp/saved_dir");
            assert_eq!(
                std::env::var("ACTUAL_CONFIG").unwrap(),
                "/tmp/saved_config.yaml"
            );
            assert_eq!(
                std::env::var("ACTUAL_CONFIG_DIR").unwrap(),
                "/tmp/saved_dir"
            );
        }
        // Guards dropped: both should be removed (were absent before)
        assert!(std::env::var("ACTUAL_CONFIG").is_err());
        assert!(std::env::var("ACTUAL_CONFIG_DIR").is_err());
    }

    #[test]
    fn test_load_creates_file_when_absent() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        assert!(!config_file.exists());

        let config = load_from(&config_file).unwrap();
        assert_eq!(config, Config::default());
        assert!(config_file.exists());
    }

    #[test]
    fn test_load_from_nonexistent_path_creates_default() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("subdir").join("config.yaml");
        assert!(!config_file.exists());
        let config = load_from(&config_file).unwrap();
        assert_eq!(config, Config::default());
        assert!(config_file.exists());
    }

    #[test]
    fn test_load_reads_existing_config() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        let yaml = "model: opus\nbatch_size: 10\n";
        std::fs::write(&config_file, yaml).unwrap();

        let config = load_from(&config_file).unwrap();
        assert_eq!(config.model, Some("opus".to_string()));
        assert_eq!(config.batch_size, Some(10));
        assert_eq!(
            config.api_url,
            Some(crate::config::types::DEFAULT_API_URL.to_string()),
            "api_url should default to DEFAULT_API_URL when not specified in YAML"
        );
    }

    #[test]
    fn test_load_from_invalid_yaml() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        std::fs::write(&config_file, "{{{{not valid yaml").unwrap();

        let err = load_from(&config_file).unwrap_err();
        assert!(err.to_string().contains("Failed to parse config YAML"));
    }

    #[cfg(unix)]
    #[test]
    fn test_file_permissions_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        save_to(&Config::default(), &config_file).unwrap();

        let metadata = std::fs::metadata(&config_file).unwrap();
        let mode = metadata.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn test_save_then_load_roundtrip() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        let config = Config {
            api_url: Some("https://api.example.com".to_string()),
            model: Some("sonnet".to_string()),
            batch_size: Some(20),
            concurrency: Some(5),
            include_general: Some(true),
            ..Config::default()
        };

        save_to(&config, &config_file).unwrap();
        let loaded = load_from(&config_file).unwrap();
        assert_eq!(config, loaded);
    }

    #[test]
    fn test_config_dir_default() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let dir = config_dir().unwrap();
        assert!(dir.ends_with(".actualai/actual"));
    }

    #[test]
    fn test_config_dir_with_actual_config_env() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp = tempdir().unwrap();
        let config_file = tmp.path().join("myconfig.yaml");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());

        let dir = config_dir().unwrap();
        assert_eq!(dir, tmp.path());
    }

    #[test]
    fn test_config_dir_with_actual_config_dir_env() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());

        let dir = config_dir().unwrap();
        assert_eq!(dir, tmp.path());
    }

    #[test]
    fn test_config_path_default() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let path = config_path().unwrap();
        assert!(path.ends_with(".actualai/actual/config.yaml"));
    }

    #[test]
    fn test_config_path_with_actual_config_env() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp = tempdir().unwrap();
        let config_file = tmp.path().join("custom.yaml");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());

        let path = config_path().unwrap();
        assert_eq!(path, config_file);
    }

    #[test]
    fn test_load_and_save_via_env_var() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp = tempdir().unwrap();
        let config_file = tmp.path().join("config.yaml");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());

        // save() should create the file at the env-var path
        let config = Config {
            model: Some("haiku".to_string()),
            ..Config::default()
        };
        save(&config).unwrap();
        assert!(config_file.exists());

        // load() should read it back
        let loaded = load().unwrap();
        assert_eq!(loaded.model, Some("haiku".to_string()));
    }

    #[test]
    fn test_save_creates_nested_directories() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("a").join("b").join("c").join("config.yaml");

        save_to(&Config::default(), &config_file).unwrap();
        assert!(config_file.exists());
    }

    #[test]
    fn test_config_dir_actual_config_takes_precedence_over_config_dir() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp1 = tempdir().unwrap();
        let tmp2 = tempdir().unwrap();
        let config_file = tmp1.path().join("config.yaml");
        let _ga = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());
        let _gb = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp2.path().to_str().unwrap());

        // ACTUAL_CONFIG should take precedence
        let dir = config_dir().unwrap();
        assert_eq!(dir, tmp1.path());
    }

    #[test]
    fn test_load_from_unreadable_directory() {
        // Attempt to read from a path inside a nonexistent restricted location.
        // On any OS, reading a file that exists but contains invalid YAML triggers
        // the parse error path; reading from a nonexistent file triggers auto-create.
        // We test the read error by making the file a directory instead.
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        std::fs::create_dir_all(&config_file).unwrap();

        let err = load_from(&config_file).unwrap_err();
        // The read_to_string will fail because config_file is a directory
        assert!(err.to_string().contains("Failed to read config file"));
    }

    #[test]
    fn test_save_to_invalid_path() {
        // Try to save to a path that can't be created (under /dev/null on unix)
        #[cfg(unix)]
        {
            let path = PathBuf::from("/dev/null/impossible/config.yaml");
            let err = save_to(&Config::default(), &path).unwrap_err();
            assert!(err
                .to_string()
                .contains("Failed to create config directory"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_save_to_readonly_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let readonly_dir = dir.path().join("readonly");
        std::fs::create_dir_all(&readonly_dir).unwrap();

        // Create the file first, then make the directory read-only
        let config_file = readonly_dir.join("config.yaml");
        std::fs::write(&config_file, "old content").unwrap();
        // Make file read-only
        std::fs::set_permissions(&config_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        // Make directory read-only
        std::fs::set_permissions(&readonly_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let err = save_to(&Config::default(), &config_file).unwrap_err();
        // With write_secure, the open() call fails on read-only file; the
        // shared helper wraps both open and write failures under one message.
        assert!(
            err.to_string().contains("Failed to write config file"),
            "Unexpected error: {err}"
        );

        // Restore permissions for cleanup
        std::fs::set_permissions(&readonly_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&config_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn test_config_dir_actual_config_bare_filename() {
        // A bare filename (relative path) is rejected by validation.
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", "config.yaml");

        let err = config_dir().unwrap_err();
        assert!(
            err.to_string().contains("must be an absolute path"),
            "Expected absolute-path error, got: {err}"
        );
    }

    #[test]
    fn test_config_dir_actual_config_empty_string() {
        // An empty string is not absolute and is rejected.
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", "");

        let err = config_dir().unwrap_err();
        assert!(
            err.to_string().contains("must be an absolute path"),
            "Expected absolute-path error, got: {err}"
        );
    }

    #[test]
    fn test_load_via_env_var_absent_creates_default() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp = tempdir().unwrap();
        let config_file = tmp.path().join("new_config.yaml");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());

        // load() with env var pointing to nonexistent file should auto-create
        let config = load().unwrap();
        assert_eq!(config, Config::default());
        assert!(config_file.exists());
    }

    #[test]
    fn test_config_path_with_config_dir_env() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());

        let path = config_path().unwrap();
        assert_eq!(path, tmp.path().join("config.yaml"));
    }

    #[test]
    fn test_config_dir_no_home_directory() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let err = config_dir_with_home(None).unwrap_err();
        assert!(err
            .to_string()
            .contains("Unable to determine home directory"));
    }

    #[test]
    fn test_config_dir_with_home_provided() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let home = PathBuf::from("/fake/home");
        let dir = config_dir_with_home(Some(home)).unwrap();
        assert_eq!(dir, PathBuf::from("/fake/home/.actualai/actual"));
    }

    #[test]
    fn test_save_to_path_without_parent() {
        // When path.parent() returns None (root path), save_to skips
        // directory creation. On unix "/" has no writable location so
        // the write itself will fail, but the important thing is we
        // exercise the None branch of `if let Some(parent)`.
        let path = Path::new("/");
        let err = save_to(&Config::default(), path).unwrap_err();
        // The error is from std::fs::write, not from create_dir_all
        assert!(!err
            .to_string()
            .contains("Failed to create config directory"));
    }

    // Tests for g5j.3: secure config write (no TOCTOU)
    #[cfg(unix)]
    #[test]
    fn test_save_to_creates_file_with_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        save_to(&Config::default(), &config_file).unwrap();

        let mode = std::fs::metadata(&config_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "Config file must be created with mode 0600");
    }

    #[test]
    fn test_write_secure_writes_the_exact_content() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_secure(&path, b"hello").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
    }

    /// The gap this guards: a crash between an ordinary truncating write and
    /// its data landing on disk leaves the target half-written, which a
    /// caller like `governance_session::load` treats as corrupt and silently
    /// resets state. Staging at a `.tmp` sibling and renaming means the
    /// target is only ever the previous complete content or the new complete
    /// content -- this test cannot simulate a mid-write crash directly, but
    /// it does assert the sibling never survives a successful call, which
    /// is what proves the rename actually happened rather than a plain copy.
    #[test]
    fn test_write_secure_leaves_no_tmp_sibling_after_success() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_secure(&path, b"hello").unwrap();
        assert!(!tmp_sibling(&path).exists());
    }

    #[test]
    fn test_write_secure_overwrites_existing_content_atomically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_secure(&path, b"first").unwrap();
        write_secure(&path, b"second, and shorter than \"first\" was not").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "second, and shorter than \"first\" was not"
        );
        assert!(!tmp_sibling(&path).exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_write_secure_result_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_secure(&path, b"hello").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// A file that already exists keeps its lines and loses any access it gave
    /// other accounts before the new line lands.
    #[cfg(unix)]
    #[test]
    fn test_append_secure_restricts_an_existing_file_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        std::fs::write(&path, b"earlier\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        append_secure(&path, b"later\n").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "earlier\nlater\n");
    }

    /// A pipe is refused without waiting for a reader, so an uploader pointed
    /// at one nobody reads still returns, and the pipe keeps its mode.
    #[cfg(unix)]
    #[test]
    fn test_append_secure_refuses_a_pipe_without_waiting_for_a_reader() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let fifo = dir.path().join("events.fifo");
        let made = std::process::Command::new("mkfifo")
            .args(["-m", "644"])
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        let before = std::fs::metadata(&fifo).unwrap().permissions().mode();

        let (sent, received) = std::sync::mpsc::channel();
        let target = fifo.clone();
        std::thread::spawn(move || {
            let _ = sent.send(append_secure(&target, b"line\n").is_err());
        });
        let refused = received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the append waited for a reader");

        assert!(refused);
        let after = std::fs::metadata(&fifo).unwrap().permissions().mode();
        assert_eq!(after, before);
    }

    /// The type is checked again once the path is open, so a device gets
    /// nothing and keeps its mode as well.
    #[cfg(unix)]
    #[test]
    fn test_append_secure_refuses_a_device() {
        use std::os::unix::fs::PermissionsExt;
        let null = Path::new("/dev/null");
        let before = std::fs::metadata(null).unwrap().permissions().mode();

        let error = append_secure(null, b"line\n").unwrap_err();

        assert_eq!(error.to_string(), "not a regular file");
        let after = std::fs::metadata(null).unwrap().permissions().mode();
        assert_eq!(after, before);
    }

    #[test]
    fn test_tmp_sibling_appends_rather_than_replaces_the_extension() {
        let path = Path::new("/x/y/session.json");
        assert_eq!(tmp_sibling(path), Path::new("/x/y/session.json.tmp"));
    }

    #[test]
    fn test_remove_secure_deletes_both_the_target_and_its_tmp_sibling() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("credentials.yaml");
        std::fs::write(&path, b"final content").unwrap();
        // Simulate a prior write that staged but never got to rename.
        std::fs::write(tmp_sibling(&path), b"stale plaintext tokens").unwrap();

        remove_secure(&path).unwrap();

        assert!(!path.exists());
        assert!(!tmp_sibling(&path).exists());
    }

    /// The gap this guards: a caller must be able to clean up after a save
    /// that never got far enough to create the real file at all (crashed
    /// while staging, before the rename) — not just the common case where
    /// both files exist.
    #[test]
    fn test_remove_secure_is_idempotent_when_only_the_tmp_sibling_exists() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("credentials.yaml");
        std::fs::write(tmp_sibling(&path), b"stale plaintext tokens").unwrap();

        remove_secure(&path).unwrap();

        assert!(!tmp_sibling(&path).exists());
    }

    #[test]
    fn test_remove_secure_succeeds_when_neither_file_exists() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("credentials.yaml");
        remove_secure(&path).unwrap();
    }

    /// A config of `rejected_adrs` entries just over [`MAX_CONFIG_SIZE`]:
    /// settings too large on their own, with no cache to drop.
    fn oversized_settings_yaml() -> String {
        let mut yaml = String::from("model: opus\nrejected_adrs:\n  repo-key:\n");
        while yaml.len() <= MAX_CONFIG_SIZE {
            yaml.push_str("  - 01da20f8-3923-4a2e-bd3f-1449f44f1fbf\n");
        }
        yaml
    }

    /// The reported bug (#1107): an earlier version left a config over
    /// 1 MiB because of its cache blocks. It loads with its settings, and is
    /// rewritten without the caches.
    #[test]
    fn test_load_from_drops_caches_from_oversized_legacy_config() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let section =
            "    - adr_id: adr-1\n      content: Use the repository's error type everywhere.\n";
        let mut yaml = String::from(
            "model: opus\nbatch_size: 20\ncached_tailoring:\n  cache_key: k\n  repo_path: /r\n  tailored_at: 2026-12-01T00:00:00Z\n  tailoring:\n    skipped_adrs: []\n    files:\n    - path: CLAUDE.md\n      reasoning: r\n      sections:\n",
        );
        while yaml.len() <= MAX_CONFIG_SIZE {
            yaml.push_str(section);
        }
        std::fs::write(&config_file, &yaml).unwrap();

        let loaded = load_from(&config_file).unwrap();

        assert_eq!(loaded.model.as_deref(), Some("opus"));
        assert_eq!(loaded.batch_size, Some(20));
        let rewritten = std::fs::read_to_string(&config_file).unwrap();
        assert!(
            rewritten.len() < MAX_CONFIG_SIZE,
            "{} bytes",
            rewritten.len()
        );
        assert!(!rewritten.contains("cached_"), "{rewritten}");
        assert_eq!(load_from(&config_file).unwrap(), loaded);
    }

    /// A config under 1 MiB that still holds an earlier version's cache
    /// blocks loses them on its first load, and later loads write nothing.
    #[test]
    fn test_load_from_drops_legacy_caches_once_from_small_config() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        std::fs::write(
            &config_file,
            "model: opus\ncached_analysis:\n  repo_path: /r\ncached_tailoring:\n  cache_key: k\n",
        )
        .unwrap();

        let first = load_from(&config_file).unwrap();
        assert_eq!(first.model.as_deref(), Some("opus"));
        let rewritten = std::fs::read_to_string(&config_file).unwrap();
        assert!(!rewritten.contains("cached_"), "{rewritten}");

        // Backdate the file: any later write would move its mtime.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&config_file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        for _ in 0..3 {
            assert_eq!(load_from(&config_file).unwrap(), first);
        }
        assert_eq!(
            std::fs::metadata(&config_file).unwrap().modified().unwrap(),
            old
        );
        assert_eq!(std::fs::read_to_string(&config_file).unwrap(), rewritten);
    }

    /// While another process holds the rewrite lock, a legacy config still
    /// loads, and only the lock holder rewrites it.
    #[test]
    fn test_load_from_leaves_legacy_config_to_the_lock_holder() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let yaml = format!(
            "model: opus\ncached_tailoring: '{}'\n",
            "x".repeat(MAX_CONFIG_SIZE)
        );
        std::fs::write(&config_file, &yaml).unwrap();
        let held = std::fs::File::create(dir.path().join("config.yaml.lock")).unwrap();
        held.try_lock().unwrap();

        let loaded = load_from(&config_file).unwrap();

        assert_eq!(loaded.model.as_deref(), Some("opus"));
        assert_eq!(std::fs::read_to_string(&config_file).unwrap(), yaml);
    }

    #[test]
    fn test_load_from_rejects_oversized_settings_and_leaves_file() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let yaml = oversized_settings_yaml();
        std::fs::write(&config_file, &yaml).unwrap();

        let err = load_from(&config_file).unwrap_err().to_string();

        assert!(err.contains("is too large"), "{err}");
        assert!(err.contains(&config_file.display().to_string()), "{err}");
        assert_eq!(std::fs::read_to_string(&config_file).unwrap(), yaml);
    }

    #[test]
    fn test_load_from_rejects_file_over_legacy_limit_without_parsing() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        let file = std::fs::File::create(&config_file).unwrap();
        file.set_len(MAX_LEGACY_CONFIG_SIZE as u64 + 1).unwrap();

        let err = load_from(&config_file).unwrap_err().to_string();

        assert!(err.contains("is too large"), "{err}");
        assert_eq!(
            std::fs::metadata(&config_file).unwrap().len(),
            MAX_LEGACY_CONFIG_SIZE as u64 + 1
        );
    }

    #[test]
    fn test_save_to_refuses_oversized_config_and_keeps_previous_file() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");
        save_to(
            &Config {
                model: Some("kept".into()),
                ..Config::default()
            },
            &config_file,
        )
        .unwrap();
        let before = std::fs::read_to_string(&config_file).unwrap();
        let big: Config = crate::yaml::from_str(&oversized_settings_yaml()).unwrap();

        let err = save_to(&big, &config_file).unwrap_err().to_string();

        assert!(err.contains("is too large"), "{err}");
        assert_eq!(std::fs::read_to_string(&config_file).unwrap(), before);
    }

    #[test]
    fn test_load_from_accepts_file_exactly_at_limit() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        // 1 MiB exactly — should not be rejected by the size check.
        // Use `{` repeated to produce invalid YAML, so we get a parse error
        // rather than a size-limit error.
        let content = vec![b'{'; 1024 * 1024];
        std::fs::write(&config_file, &content).unwrap();

        let err = load_from(&config_file).unwrap_err();
        assert!(
            !err.to_string().contains("is too large"),
            "A file exactly at the limit should not trigger the size-limit error, got: {err}"
        );
        assert!(
            err.to_string().contains("Failed to parse config YAML"),
            "Expected YAML parse error, got: {err}"
        );
    }

    // Tests for g5j.21: ACTUAL_CONFIG_DIR validation
    #[test]
    fn test_config_dir_rejects_relative_actual_config_dir() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", "relative/path");

        let err = config_dir().unwrap_err();
        assert!(
            err.to_string().contains("must be an absolute path"),
            "Expected absolute-path error, got: {err}"
        );
    }

    #[test]
    fn test_config_dir_accepts_absolute_actual_config_dir() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());

        let dir = config_dir().unwrap();
        assert_eq!(dir, tmp.path());
    }

    #[test]
    fn test_config_dir_rejects_actual_config_dir_with_dotdot() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", "/some/path/../etc");

        let err = config_dir().unwrap_err();
        assert!(
            err.to_string().contains("must not contain '..'"),
            "Expected traversal error, got: {err}"
        );
    }

    // Tests for ACTUAL_CONFIG validation
    #[test]
    fn test_config_dir_rejects_relative_actual_config() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", "relative/path/config.yaml");

        let err = config_dir().unwrap_err();
        assert!(
            err.to_string().contains("must be an absolute path"),
            "Expected absolute-path error, got: {err}"
        );
    }

    #[test]
    fn test_config_dir_rejects_actual_config_with_dotdot() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", "/some/path/../etc/config.yaml");

        let err = config_dir().unwrap_err();
        assert!(
            err.to_string().contains("must not contain '..'"),
            "Expected traversal error, got: {err}"
        );
    }

    #[test]
    fn test_config_path_rejects_relative_actual_config() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", "relative/config.yaml");

        let err = config_path().unwrap_err();
        assert!(
            err.to_string().contains("must be an absolute path"),
            "Expected absolute-path error, got: {err}"
        );
    }

    #[test]
    fn test_config_path_rejects_actual_config_with_dotdot() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", "/some/../etc/config.yaml");

        let err = config_path().unwrap_err();
        assert!(
            err.to_string().contains("must not contain '..'"),
            "Expected traversal error, got: {err}"
        );
    }

    #[test]
    fn test_config_path_accepts_valid_absolute_actual_config() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _g1 = EnvGuard::remove("ACTUAL_CONFIG");
        let _g2 = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let tmp = tempdir().unwrap();
        let config_file = tmp.path().join("config.yaml");
        let _guard = EnvGuard::set("ACTUAL_CONFIG", config_file.to_str().unwrap());

        let path = config_path().unwrap();
        assert_eq!(path, config_file);
    }

    #[test]
    fn test_load_from_rejects_invalid_utf8() {
        let dir = tempdir().unwrap();
        let config_file = dir.path().join("config.yaml");

        // Write invalid UTF-8 bytes
        std::fs::write(&config_file, [0xFF, 0xFE, 0x00, 0x01]).unwrap();

        let err = load_from(&config_file).unwrap_err();
        assert!(
            err.to_string().contains("not valid UTF-8"),
            "Expected UTF-8 error, got: {err}"
        );
    }
}
