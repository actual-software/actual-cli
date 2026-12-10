//! Fingerprinting and on-disk caching of a built [`ScopeIndex`].
//!
//! # Design
//!
//! The index must be cheap enough to sit in front of an interactive command, so
//! it is cached; it must never be *stale*, so the cache is keyed by a digest of
//! the rule files' **contents** rather than by a timestamp or a TTL.
//!
//! An earlier version keyed on each file's path, byte length and modification
//! time. That is not a content identity: a rewrite that preserves both size and
//! mtime — `cp -p`, `rsync -t`, an unpacked archive, or any edit at all on a
//! filesystem with coarse mtime granularity, such as a network mount — reused an
//! index built from text that no longer existed. For a governance tool, silently
//! selecting rules from deleted text is the worst available failure, and the
//! measured cost of reading 425 files to hash them is a few milliseconds against
//! a build of roughly 130.
//!
//! So [`crate::rules::read_rule_sources`] reads the files once and hands back
//! both their text and a digest of it. On a hit the parse and the index build
//! are skipped, which is where the time actually goes; on a miss the bytes are
//! already in hand. Hashing and parsing therefore see one snapshot, so the cache
//! can never be keyed to bytes that were not the ones indexed.
//!
//! The cache lives under the user's config directory, **never** inside the
//! repository. `.actual/rules/` is committed, and writing a derived artifact
//! next to committed source invites it into a commit. One file is stored per
//! rules directory and root, so [`clear_all`] is the prune for entries left by
//! repositories that are no longer in play.
//!
//! Every cache operation is best-effort. A cache that cannot be read, written
//! or parsed degrades to a rebuild, which is slower and always correct. Cache
//! I/O therefore returns no errors to the caller — there is nothing a caller
//! could usefully do with one.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::rules::scope::index::{ScopeIndex, INDEX_FORMAT_VERSION};

/// Subdirectory of the config directory holding cached indexes.
pub const CACHE_DIR_NAME: &str = "scope-index";

/// Directory holding cached indexes, under the user's config directory.
pub fn cache_dir() -> Option<PathBuf> {
    crate::config::paths::config_dir()
        .ok()
        .map(|dir| dir.join(CACHE_DIR_NAME))
}

/// Where the cache entry for the rule set under `rules_dir`, indexed from
/// `root`, lives.
///
/// The file is named for a hash of the absolute rules directory and the
/// canonical root. The index stores rule paths relative to the root it was
/// built with, so one rules directory used from two roots needs two entries,
/// and two checkouts of the same repository cache independently.
pub fn cache_path(rules_dir: &Path, root: &Path) -> Option<PathBuf> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(rules_dir.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(root.as_os_str().as_encoded_bytes());
    let key = hex(&hasher.finalize());
    cache_dir().map(|dir| dir.join(format!("{key}.json")))
}

/// Load a cached index, if one exists and still matches `content_digest`.
///
/// Returns `None` for every failure mode — absent, unreadable, unparseable,
/// written by an older format, or stale — because all of them have the same
/// remedy: rebuild.
pub fn load(rules_dir: &Path, root: &Path, content_digest: &str) -> Option<ScopeIndex> {
    let path = cache_path(rules_dir, root)?;
    let text = std::fs::read_to_string(path).ok()?;
    let index: ScopeIndex = serde_json::from_str(&text).ok()?;
    if index.format_version != INDEX_FORMAT_VERSION || index.content_digest != content_digest {
        return None;
    }
    Some(index)
}

/// Write `index` to the cache. Best-effort: failure is silent, and costs only a
/// rebuild next time.
pub fn store(rules_dir: &Path, root: &Path, index: &ScopeIndex) {
    let Some(path) = cache_path(rules_dir, root) else {
        return;
    };
    // `ScopeIndex` is plain owned data with no map keys that can fail to
    // serialize, so this cannot return `Err`. Asserting that is honest about
    // the contract, and leaves no dead error arm pretending to be reachable.
    let json = serde_json::to_string(index)
        .expect("scope index is serializable — this is a programmer error");
    // `cache_path` builds `<config>/scope-index/<key>.json`, so a parent always
    // exists. Naming that is honest about the contract and leaves no dead arm.
    let parent = path
        .parent()
        .expect("cache path always has a parent — this is a programmer error");
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    // 0600 and stage-then-rename, consistent with everything else the CLI
    // writes into the config directory (see `write_secure`'s own doc). Rule
    // text is not secret, but the directory's posture is uniform, and this
    // also removes the write-then-chmod window a plain `std::fs::write` +
    // `set_permissions` pair used to leave open.
    let _ = crate::config::paths::write_secure(&path, json.as_bytes());
}

/// Remove the cached index for `rules_dir` and `root`. Best-effort.
pub fn clear(rules_dir: &Path, root: &Path) {
    if let Some(path) = cache_path(rules_dir, root) {
        let _ = std::fs::remove_file(path);
    }
}

/// Remove every cached index. Best-effort.
///
/// One file is stored per rules directory and root ever seen, so a machine that
/// works in many repositories accumulates stale entries. This is the prune.
/// Returns how many entries were present; an absent or unreadable cache is
/// zero, not an error.
///
/// Removal itself is a single `remove_dir_all` on the whole cache directory,
/// so it is not limited to `.json` entries: a `<key>.json.tmp` sibling
/// [`write_secure`](crate::config::paths::write_secure) may have staged and
/// left behind (a write that failed after staging but before the rename into
/// place) is removed along with everything else, not orphaned. The count
/// below is counted the same way, so it doesn't undersell what actually gets
/// cleared.
pub fn clear_all() -> usize {
    let Some(dir) = cache_dir() else {
        return 0;
    };
    let count = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".json") || name.ends_with(".json.tmp")
            })
            .count(),
        Err(_) => 0,
    };
    let _ = std::fs::remove_dir_all(&dir);
    count
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Nanoseconds since the Unix epoch, or `None` when the filesystem has no
#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::{tempdir, TempDir};

    use crate::rules::scope::index::ScopeIndex;
    use crate::rules::{parse_rule_sources, read_rule_sources, rules_dir};
    use crate::testutil::{EnvGuard, ENV_MUTEX};

    const DOC: &str = "# T\n\nScope.\n\n### Rules\n\n- **R-A-001** MUST: a.\n";

    /// Helper: a repository root whose `.actual/rules/` holds `files`.
    fn seed(files: &[(&str, &str)]) -> TempDir {
        let root = tempdir().unwrap();
        let dir = rules_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for (name, contents) in files {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        root
    }

    /// Helper: an index built from the rule set at `root`.
    fn build(root: &Path) -> ScopeIndex {
        let report = parse_rule_sources(read_rule_sources(root).unwrap());
        let key = report.digest.clone();
        ScopeIndex::build(&report, root, key)
    }

    /// With no resolvable config directory there is nowhere to cache. Both the
    /// single-entry write and the prune must degrade quietly rather than fail:
    /// the only cost is a rebuild.
    #[test]
    fn test_cache_is_inert_without_a_resolvable_config_directory() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // A relative `ACTUAL_CONFIG` is rejected by the config loader, so
        // `config_dir()` errors and every cache path resolves to `None`.
        let _guard = EnvGuard::set("ACTUAL_CONFIG", "relative/config.yaml");
        let _clear = EnvGuard::remove("ACTUAL_CONFIG_DIR");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());

        assert!(cache_dir().is_none());
        assert!(cache_path(&dir, repo.path()).is_none());
        // Must not panic, and must report nothing pruned.
        store(&dir, repo.path(), &build(repo.path()));
        clear(&dir, repo.path());
        assert_eq!(clear_all(), 0);
        assert!(load(&dir, repo.path(), "anything").is_none());
    }

    // ── cache location ───────────────────────────────────────────────────

    /// The cache must never land inside the repository: `.actual/rules/` is
    /// committed, and a derived artifact beside committed source gets committed
    /// with it.
    #[test]
    fn test_cache_path_is_outside_the_repository() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let path = cache_path(&rules_dir(repo.path()), repo.path()).unwrap();
        assert!(path.starts_with(home.path()));
        assert!(!path.starts_with(repo.path()));
        assert_eq!(path.parent().unwrap().file_name().unwrap(), CACHE_DIR_NAME);
    }

    #[test]
    fn test_cache_path_differs_per_rules_directory() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = Path::new("/repo");
        let a = cache_path(Path::new("/repo-one/.actual/rules"), root).unwrap();
        let b = cache_path(Path::new("/repo-two/.actual/rules"), root).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn test_cache_path_differs_per_root_for_one_rules_directory() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        let sub = repo.path().join("pkg");
        std::fs::create_dir(&sub).unwrap();
        let dotted = sub.join("..").join("pkg");

        assert_ne!(cache_path(&dir, repo.path()), cache_path(&dir, &sub));
        // The same root spelled two ways is one entry.
        assert_eq!(cache_path(&dir, &sub), cache_path(&dir, &dotted));
    }

    // ── store and load ───────────────────────────────────────────────────

    #[test]
    fn test_store_then_load_returns_the_same_index() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        let index = build(repo.path());
        store(&dir, repo.path(), &index);

        let loaded = load(&dir, repo.path(), &index.content_digest).expect("cache hit");
        assert_eq!(loaded, index);
    }

    #[test]
    fn test_store_then_load_keeps_the_v2_fields_and_the_inactive_count() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let v2 = |status: &str| {
            format!(
                "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: adr-1\n    status: {status}\n  scope:\n    root: packages/web\n    paths:\n      - \"src/**\"\n      - \"!src/**/*.test.ts\"\n    languages:\n      - typescript\n---\n\n# Web Rules: Components\n\n### Rules\n\n- **R-W-001** MUST: a rule.\n"
            )
        };
        let repo = seed(&[
            ("a.md", &v2("accepted")),
            ("b.md", &v2("superseded")),
            ("c.md", DOC),
        ]);
        let dir = rules_dir(repo.path());
        let index = build(repo.path());
        assert_eq!(index.inactive_documents, 1);
        store(&dir, repo.path(), &index);

        let loaded = load(&dir, repo.path(), &index.content_digest).expect("cache hit");
        assert_eq!(loaded, index);
        let web = loaded.documents.iter().find(|d| d.slug == "a").unwrap();
        assert_eq!(web.root, "packages/web");
        assert_eq!(web.include_globs, vec!["packages/web/src/**"]);
        assert_eq!(web.exclude_globs, vec!["packages/web/src/**/*.test.ts"]);
        assert_eq!(web.languages, vec!["typescript"]);
        assert_eq!(web.adr_id.as_deref(), Some("adr-1"));
        assert_eq!(loaded.inactive_documents, 1);
    }

    #[test]
    fn test_load_misses_when_the_digest_no_longer_matches() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        store(&dir, repo.path(), &build(repo.path()));

        assert!(load(&dir, repo.path(), "some-other-digest").is_none());
    }

    #[test]
    fn test_load_misses_on_an_older_format_version() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        let mut index = build(repo.path());
        index.format_version = INDEX_FORMAT_VERSION + 1;
        store(&dir, repo.path(), &index);

        assert!(load(&dir, repo.path(), &index.content_digest).is_none());
    }

    #[test]
    fn test_load_misses_on_a_previous_version_index_so_it_rebuilds() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        let mut index = build(repo.path());
        // v9 held inactive documents; it must rebuild, not be misread.
        index.format_version = INDEX_FORMAT_VERSION - 1;
        store(&dir, repo.path(), &index);

        assert!(load(&dir, repo.path(), &index.content_digest).is_none());
    }

    /// v10 read a generated name's 16-hex hash as words, so its slug terms
    /// hold fragments such as `bf` from `...-pass-f7bf6500768f7b2f`. Upgrading
    /// with unchanged rule files must rebuild such an index, not serve it.
    #[test]
    fn test_load_misses_on_a_v10_index_that_read_16_hex_hashes_as_words() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        let mut index = build(repo.path());
        index.format_version = 10;
        store(&dir, repo.path(), &index);

        assert!(load(&dir, repo.path(), &index.content_digest).is_none());
    }

    #[test]
    fn test_load_misses_on_an_absent_or_corrupt_entry() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        assert!(load(&dir, repo.path(), "anything").is_none());

        let path = cache_path(&dir, repo.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        assert!(load(&dir, repo.path(), "anything").is_none());
    }

    #[test]
    fn test_clear_removes_the_entry() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        let index = build(repo.path());
        store(&dir, repo.path(), &index);
        assert!(load(&dir, repo.path(), &index.content_digest).is_some());

        clear(&dir, repo.path());
        assert!(load(&dir, repo.path(), &index.content_digest).is_none());
        // Clearing an absent entry is a no-op, not a failure.
        clear(&dir, repo.path());
    }

    /// One file per rules directory and root, so a machine that works in many
    /// repositories accumulates stale entries. `clear_all` is the prune.
    #[test]
    fn test_clear_all_removes_every_entry() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let a = seed(&[("a.md", DOC)]);
        let b = seed(&[("b.md", DOC)]);
        let dir_a = rules_dir(a.path());
        let dir_b = rules_dir(b.path());
        let index_a = build(a.path());
        let index_b = build(b.path());
        store(&dir_a, a.path(), &index_a);
        store(&dir_b, b.path(), &index_b);
        assert!(load(&dir_a, a.path(), &index_a.content_digest).is_some());
        assert!(load(&dir_b, b.path(), &index_b.content_digest).is_some());

        assert_eq!(clear_all(), 2);
        assert!(load(&dir_a, a.path(), &index_a.content_digest).is_none());
        assert!(load(&dir_b, b.path(), &index_b.content_digest).is_none());
        // Clearing an empty cache is a no-op, not a failure.
        assert_eq!(clear_all(), 0);
    }

    /// A `<key>.json.tmp` sibling left behind by a `write_secure` call that
    /// staged its content but failed before the rename into place must not
    /// survive `--clear`, and the count `clear_all` returns must include it
    /// — `clear_all` removes the whole cache directory in one
    /// `remove_dir_all`, not just the entries its own count-filter matches,
    /// so a mismatch there would only misreport, not under-clear.
    #[test]
    fn test_clear_all_removes_and_counts_a_staged_tmp_sibling() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let a = seed(&[("a.md", DOC)]);
        let dir_a = rules_dir(a.path());
        store(&dir_a, a.path(), &build(a.path()));
        assert!(load(&dir_a, a.path(), &build(a.path()).content_digest).is_some());

        let orphan = cache_dir()
            .unwrap()
            .join("orphan-from-a-failed-write.json.tmp");
        std::fs::write(&orphan, b"partial").unwrap();

        assert_eq!(clear_all(), 2);
        assert!(!orphan.exists());
        assert!(load(&dir_a, a.path(), &build(a.path()).content_digest).is_none());
    }

    /// Every cache operation is best-effort: an unwritable location degrades to
    /// a rebuild rather than failing the command.
    #[test]
    fn test_store_is_silent_when_the_cache_cannot_be_written() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let blocker = tempdir().unwrap();
        let file = blocker.path().join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", file.to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        // Must not panic; the next load simply misses.
        store(&dir, repo.path(), &build(repo.path()));
        assert!(load(&dir, repo.path(), "anything").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn test_stored_cache_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let repo = seed(&[("a.md", DOC)]);
        let dir = rules_dir(repo.path());
        store(&dir, repo.path(), &build(repo.path()));

        let mode = std::fs::metadata(cache_path(&dir, repo.path()).unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
