//! Discovery and reading of the `.actual/rules/` directory.
//!
//! # Design
//!
//! The repository root is **injected**, never discovered. `run_sync` in
//! [`crate::cli::commands::sync`] takes its `root_dir` the same way, and that is
//! what lets the whole path be exercised against a temporary directory.
//!
//! The governing guarantee is that one bad file never costs the rest of the
//! set. That is enforced structurally rather than by discipline: the per-file
//! loop contains **no `?` operator**. Every fallible step is an explicit match
//! that records a [`RuleFileError`] and continues, so the invariant can be
//! checked by looking for `?` inside the loop. The one `?`-equivalent is on
//! `read_dir` itself, before the loop begins.
//!
//! A missing `.actual/rules/` is not an error. A repository that has never been
//! synced is an ordinary state, and the useful response is an empty rule set,
//! not a failed command.

use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::ActualError;
use crate::rules::parse::parse_rule_document;
use crate::rules::types::{
    RuleDocument, RuleFileError, RuleIssue, RuleIssueKind, RuleSetLoadReport,
};

/// Directory, relative to the repository root, holding rule files.
pub const RULES_DIR_NAME: &str = ".actual/rules";

/// Per-file size cap, mirroring the config loader's limit in
/// [`crate::config::paths`]. Enforced against the bytes actually read, not
/// `metadata().len()`, so a failed stat cannot bypass it. The read itself is
/// limited to one byte past the cap so a huge file cannot be fully buffered.
pub const MAX_RULE_FILE_SIZE: u64 = 1024 * 1024; // 1 MiB

/// The rules directory for a repository rooted at `root_dir`.
pub fn rules_dir(root_dir: &Path) -> PathBuf {
    root_dir.join(RULES_DIR_NAME)
}

/// One rule file as read from disk, before parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSource {
    pub path: PathBuf,
    /// The file's text, or the failure that stopped it being read.
    pub text: Result<String, RuleFileError>,
}

/// Everything under `.actual/rules/`, read but not yet parsed, with a digest of
/// exactly those bytes.
///
/// Reading and parsing are separate steps so the scope-index cache can hash
/// what it is about to parse and then skip the parse on a hit. Hashing one
/// snapshot and parsing another would leave the cache keyed to bytes that were
/// never indexed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSources {
    pub rules_dir: PathBuf,
    pub sources: Vec<RuleSource>,
    /// Directory-listing failures, which belong to no single file.
    pub errors: Vec<RuleFileError>,
    /// SHA-256 over every rule file's name and content, in path order.
    pub digest: String,
}

/// Bump when the digest's construction changes, so a digest computed by an
/// older build can never compare equal to a new one.
const DIGEST_VERSION: u32 = 1;

/// Read every rule file under `<root_dir>/.actual/rules/` without parsing it.
///
/// Returns `Err` on the same two conditions as [`load_rule_set`]: a repository
/// root that does not exist or is not a directory, and a rules directory that
/// cannot be listed at all.
pub fn read_rule_sources(root_dir: &Path) -> Result<RuleSources, ActualError> {
    validate_root(root_dir)?;
    read_rule_sources_in(&rules_dir(root_dir))
}

/// Read every rule file directly out of `dir`, without parsing it and without
/// deriving `dir` from a repository root.
///
/// [`read_rule_sources`] is the convention-based entry point most callers
/// want, and it validates that the repository root itself is real before
/// deriving `<root>/.actual/rules` from it. This one exists because the
/// plan-stage hook resolves the rules directory itself — it honors
/// `ACTUAL_RULES_DIR` so a monorepo can point the gate at a subproject — and
/// passes the resolved path straight in; rediscovering it from a root here
/// would make that override a no-op. There is no root to validate on this
/// path, so a `dir` that does not exist reads the same as an empty one, the
/// same way a never-synced repository does under the convention path.
pub fn read_rule_sources_in(dir: &Path) -> Result<RuleSources, ActualError> {
    let dir = dir.to_path_buf();
    let mut listing_errors: Vec<RuleFileError> = Vec::new();

    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RuleSources {
                digest: digest_of(&[]),
                rules_dir: dir,
                sources: Vec::new(),
                errors: listing_errors,
            })
        }
        Err(e) => {
            return Err(ActualError::IoError(std::io::Error::new(
                e.kind(),
                format!("Failed to read rules directory {}: {e}", dir.display()),
            )))
        }
    };

    // Collect first, then sort, so the digest and both result lists come back in
    // a stable order regardless of what the filesystem hands back. Listing
    // errors are recorded, not dropped: `flatten()` would hide a vanished entry.
    let files = collect_rule_files(&dir, entries, &mut listing_errors);

    let mut sources = Vec::with_capacity(files.len());
    for (path, refused) in files {
        // INVARIANT: no `?` below this line. Every failure becomes a
        // `RuleFileError` carried on the source, so one unreadable document
        // never costs the set.
        let text = match refused.map_or_else(|| read_rule_file(&path), Err) {
            Ok(bytes) => String::from_utf8(bytes).map_err(|e| {
                RuleFileError::new(
                    &path,
                    RuleIssueKind::NotUtf8,
                    None,
                    format!("file is not valid UTF-8: {e}"),
                )
            }),
            Err(err) => Err(err),
        };
        sources.push(RuleSource { path, text });
    }

    Ok(RuleSources {
        digest: digest_of(&sources),
        rules_dir: dir,
        sources,
        errors: listing_errors,
    })
}

/// A content digest over the rule files, in path order.
///
/// Every component is length-prefixed, so no rearrangement of names and bodies
/// can produce the same byte stream. A file that could not be read contributes
/// its failure *kind* rather than the error text, which keeps the digest stable
/// across runs while still changing when a file becomes readable.
fn digest_of(sources: &[RuleSource]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("digest-v{DIGEST_VERSION}\n").as_bytes());
    for source in sources {
        let name = source
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        update_field(&mut hasher, name.as_bytes());
        match &source.text {
            Ok(text) => {
                update_field(&mut hasher, b"ok");
                update_field(&mut hasher, text.as_bytes());
            }
            Err(err) => {
                update_field(&mut hasher, b"err");
                update_field(&mut hasher, format!("{:?}", err.issue.kind).as_bytes());
            }
        }
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Feed one length-prefixed field into the digest.
fn update_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Parse sources that have already been read.
pub fn parse_rule_sources(sources: RuleSources) -> RuleSetLoadReport {
    let mut report = RuleSetLoadReport {
        rules_dir: sources.rules_dir,
        documents: Vec::new(),
        errors: sources.errors,
        digest: sources.digest,
    };
    for source in sources.sources {
        match source.text {
            Ok(text) => match parse_rule_document(&source.path, &text) {
                Ok(doc) => report.documents.push(doc),
                Err(err) => report.errors.push(err),
            },
            Err(err) => report.errors.push(err),
        }
    }
    let rules_dir = report.rules_dir.clone();
    flag_duplicate_slugs(&mut report.documents, &rules_dir);
    report
}

/// A document's slug (its file stem) is its identity throughout the scope
/// index, the ranker and the session state. A second file with the same stem
/// cannot be told apart by any of those, so each member of the collision carries
/// a warning naming the others rather than the set quietly resolving to
/// whichever came first. Nothing is dropped.
///
/// Discovery reads `.md` files directly under the rules directory, matching the
/// extension without regard to case. The collision this can see is therefore
/// `a.md` beside `a.MD`, on a filesystem that keeps them apart. Other files are
/// named relative to `rules_dir`, so the warning, which `rules ls --json`
/// emits, never carries a path that names this machine.
fn flag_duplicate_slugs(documents: &mut [RuleDocument], rules_dir: &Path) {
    let mut by_slug: std::collections::BTreeMap<String, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (at, doc) in documents.iter().enumerate() {
        if let Some(slug) = doc.slug() {
            by_slug.entry(slug.to_string()).or_default().push(at);
        }
    }
    for (slug, members) in by_slug.into_iter().filter(|(_, m)| m.len() > 1) {
        // A decision is keyed on its group id, then its id, so the members
        // differ in a way that matters when either does.
        let ids_differ = {
            let ids: std::collections::BTreeSet<(Option<&str>, Option<&str>)> = members
                .iter()
                .map(|&m| {
                    let meta = documents[m].meta.as_ref();
                    (
                        meta.and_then(|meta| meta.candidate_group_id.as_deref()),
                        meta.and_then(|meta| meta.adr_id.as_deref()),
                    )
                })
                .collect();
            ids.len() > 1
        };
        for &at in &members {
            let others: Vec<String> = members
                .iter()
                .filter(|&&other| other != at)
                .map(|&other| relative_to_rules_dir(&documents[other].source_path, rules_dir))
                .collect();
            let detail = format!(
                "slug `{slug}` is shared with {}{}; lookups by slug can pick the wrong file",
                others.join(", "),
                if ids_differ {
                    " (and their adr_id or candidate_group_id differs)"
                } else {
                    ""
                },
            );
            documents[at].warnings.push(RuleIssue {
                kind: RuleIssueKind::DuplicateSlug,
                line: None,
                detail,
            });
        }
    }
}

/// `path` as the warning names it: relative to the rules directory, or just the
/// file name for a path outside it (which discovery cannot produce), so no
/// absolute path ever reaches the output.
fn relative_to_rules_dir(path: &Path, rules_dir: &Path) -> String {
    let relative = path
        .strip_prefix(rules_dir)
        .unwrap_or_else(|_| Path::new(path.file_name().unwrap_or_default()));
    relative.display().to_string()
}

/// Load every rule document under `<root_dir>/.actual/rules/`.
///
/// Returns `Err` when the supplied repository root does not exist or is not a
/// directory, and when the rules directory exists but cannot be listed at all.
/// Per-file failures are collected in [`RuleSetLoadReport::errors`] and do not
/// stop the scan.
pub fn load_rule_set(root_dir: &Path) -> Result<RuleSetLoadReport, ActualError> {
    Ok(parse_rule_sources(read_rule_sources(root_dir)?))
}

/// Reject a repository root that does not exist or is not a directory.
///
/// This exists to keep two states apart that are otherwise indistinguishable in
/// the result. A real repository with no `.actual/rules` is an ordinary state —
/// it has never been synced — and yields an empty report. A root that is not
/// there at all is a bad argument. Without this check both collapse into the
/// same successful empty report, so a typo or a stale checkout path reports
/// "no governance documents" rather than "no such directory", and the CLI exits
/// zero while having scanned nothing.
///
/// The check is here rather than in the CLI so that a direct library caller and
/// the command get the same contract. `metadata` follows symlinks, so a
/// symlinked checkout is still accepted.
fn validate_root(root_dir: &Path) -> Result<(), ActualError> {
    match std::fs::metadata(root_dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(ActualError::IoError(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("Repository root {} is not a directory", root_dir.display()),
        ))),
        Err(e) => Err(ActualError::IoError(std::io::Error::new(
            e.kind(),
            format!("Failed to read repository root {}: {e}", root_dir.display()),
        ))),
    }
}

/// Markdown rule files in `dir`, sorted by path. Per-entry listing failures are
/// recorded on `report` and skipped so they cannot hide a sibling file.
/// The `.md` files directly under `dir`, sorted by the caller.
///
/// **Flat by design: a subdirectory is skipped, not descended into.** The rules
/// directory is generated, and everything that writes it writes one flat level,
/// so recursion would only ever pick up files something else put there — a
/// vendored copy, an editor backup directory, someone's notes — and silently
/// govern the repository by them. A rule file that does not appear in
/// `rules ls` is a visible absence; one that appears from a directory nobody
/// meant to scan is not.
///
/// The cost is that a hand-organised `.actual/rules/auth/` is ignored without
/// comment. If that stops being the right trade, the fix is to descend *and*
/// report what was found, not to descend quietly.
///
/// **Only regular files are read.** Any other `.md` entry comes back with the
/// error it is reported under and is never opened:
///
/// * A symlink is not followed. A committed link can point anywhere on the
///   machine running the check, refresh replaces a link with a file when it
///   rewrites one, and Git on Windows checks a link out as a text file holding
///   its target, so following links would let the same commit govern
///   differently from one checkout to the next.
/// * A named pipe would block `open` until something writes to it, hanging
///   every command and hook that loads rules.
/// * A directory, socket or device holds no rule text.
///
/// An entry whose type can't be read is reported as an `Io` error and not
/// opened either. Refresh's lookup, `adr::files::collect_markdown`,
/// keeps only regular files too.
fn collect_rule_files(
    dir: &Path,
    entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
    errors: &mut Vec<RuleFileError>,
) -> Vec<(PathBuf, Option<RuleFileError>)> {
    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                errors.push(RuleFileError::new(
                    dir,
                    RuleIssueKind::Io,
                    None,
                    format!("failed to read directory entry: {e}"),
                ));
                continue;
            }
        };
        let path = entry.path();
        if !is_markdown(&path) {
            continue;
        }
        let refused = match entry.file_type() {
            Ok(kind) if kind.is_file() => None,
            Ok(kind) => Some(RuleFileError::new(
                &path,
                RuleIssueKind::NotRegularFile,
                None,
                if kind.is_symlink() {
                    "a symlink, so its rules are not loaded. Replace the link with a copy of the file it points to."
                } else if kind.is_dir() {
                    "a folder, so nothing in it is loaded. Move its rule files directly into the rules folder."
                } else {
                    "not a regular file, so it is not loaded. Remove it, or replace it with a Markdown rule file."
                },
            )),
            Err(e) => Some(RuleFileError::new(
                &path,
                RuleIssueKind::Io,
                None,
                format!(
                    "couldn't tell what kind of file this is, so its rules are not loaded. Check that you can read it: {e}"
                ),
            )),
        };
        files.push((path, refused));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

/// Read one rule file, stopping one byte past [`MAX_RULE_FILE_SIZE`].
fn read_rule_file(path: &Path) -> Result<Vec<u8>, RuleFileError> {
    let file = std::fs::File::open(path).map_err(|e| {
        RuleFileError::new(
            path,
            RuleIssueKind::Io,
            None,
            format!("failed to read file: {e}"),
        )
    })?;
    let mut bytes = Vec::new();
    let mut limited = file.take(MAX_RULE_FILE_SIZE + 1);
    limited.read_to_end(&mut bytes).map_err(|e| {
        RuleFileError::new(
            path,
            RuleIssueKind::Io,
            None,
            format!("failed to read file: {e}"),
        )
    })?;
    let size = bytes.len() as u64;
    if size > MAX_RULE_FILE_SIZE {
        return Err(RuleFileError::new(
            path,
            RuleIssueKind::TooLarge,
            None,
            format!("file is {size} bytes, over the {MAX_RULE_FILE_SIZE} byte limit"),
        ));
    }
    Ok(bytes)
}

/// True for a `.md` path, case-insensitively — a case-insensitive checkout can
/// hand back `.MD`.
fn is_markdown(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::{tempdir, TempDir};

    const DOC_A: &str = "# Alpha\n\nScope A.\n\n### Rules\n\n- **R-A-001** MUST: alpha.\n";
    const DOC_B: &str = "# Beta\n\nScope B.\n\n### Rules\n\n- **R-B-001** SHOULD: beta.\n";
    const NOT_A_RULE_FILE: &str = "just some prose, no rules section at all\n";

    /// Helper: a temp dir with `<root>/.actual/rules/` populated from `files`.
    fn seed(files: &[(&str, &str)]) -> TempDir {
        let root = tempdir().unwrap();
        let dir = rules_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for (name, contents) in files {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        root
    }

    #[test]
    fn test_rules_dir_appends_the_rules_directory_name() {
        assert_eq!(
            rules_dir(Path::new("/repo")),
            PathBuf::from("/repo/.actual/rules")
        );
        assert_eq!(RULES_DIR_NAME, ".actual/rules");
    }

    // ── content digest ───────────────────────────────────────────────────

    /// Helper: the content digest of the rule set at `root`.
    fn digest(root: &Path) -> String {
        read_rule_sources(root).unwrap().digest
    }

    #[test]
    fn test_digest_is_stable_for_an_unchanged_directory() {
        let root = seed(&[("a.md", DOC_A), ("b.md", DOC_B)]);
        assert_eq!(digest(root.path()), digest(root.path()));
    }

    /// The defect this digest exists to prevent, and the case a
    /// size-and-timestamp fingerprint gets wrong: content is replaced with
    /// **different bytes of the same length** and the modification time is put
    /// back. Nothing observable about the file's metadata changed, so a stat
    /// key would reuse an index built from text that is no longer on disk.
    #[test]
    fn test_digest_changes_when_content_changes_at_constant_size_and_mtime() {
        let original =
            "# Alpha\n\nGoverns oauth token signing.\n\n### Rules\n\n- **R-A-001** MUST: a.\n";
        let rewritten =
            "# Alpha\n\nGoverns terraform provider pins.\n\n### Rules\n\n- **R-A-001** MUST: a.\n";
        // Pad to equal length so size cannot be what distinguishes them.
        let width = original.len().max(rewritten.len());
        let original = format!("{original:width$}");
        let rewritten = format!("{rewritten:width$}");
        assert_eq!(original.len(), rewritten.len());

        let root = seed(&[("a.md", &original)]);
        let path = rules_dir(root.path()).join("a.md");
        let before = digest(root.path());
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

        std::fs::write(&path, &rewritten).unwrap();
        // Restore the timestamp, exactly as `cp -p`, `rsync -t` or an unpacked
        // archive would.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();

        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(after.len() as usize, original.len(), "size must be equal");
        assert_eq!(after.modified().unwrap(), mtime, "mtime must be restored");
        assert_ne!(
            digest(root.path()),
            before,
            "digest must follow content, not metadata"
        );
    }

    #[test]
    fn test_digest_changes_when_a_file_is_added_or_removed() {
        let root = seed(&[("a.md", DOC_A)]);
        let before = digest(root.path());

        let extra = rules_dir(root.path()).join("b.md");
        std::fs::write(&extra, DOC_B).unwrap();
        assert_ne!(digest(root.path()), before);

        std::fs::remove_file(&extra).unwrap();
        assert_eq!(digest(root.path()), before);
    }

    /// Identical content under a different name must digest differently, or a
    /// rename would go unnoticed.
    #[test]
    fn test_digest_covers_file_names_not_only_content() {
        let a = seed(&[("a.md", DOC_A)]);
        let b = seed(&[("b.md", DOC_A)]);
        assert_ne!(digest(a.path()), digest(b.path()));
    }

    #[test]
    fn test_digest_ignores_non_markdown_files() {
        let root = seed(&[("a.md", DOC_A)]);
        let before = digest(root.path());
        std::fs::write(rules_dir(root.path()).join("notes.txt"), "irrelevant").unwrap();
        assert_eq!(digest(root.path()), before);
    }

    /// A directory named like a rule file is a read failure that
    /// [`load_rule_set`] reports, so the digest must cover it too. Otherwise the
    /// cached index and the reported errors could disagree.
    #[test]
    fn test_digest_covers_a_directory_named_like_a_rule_file() {
        let root = seed(&[("a.md", DOC_A)]);
        let before = digest(root.path());
        std::fs::create_dir(rules_dir(root.path()).join("b-dir.md")).unwrap();
        assert_ne!(digest(root.path()), before);
        assert_eq!(load_rule_set(root.path()).unwrap().errors.len(), 1);
    }

    /// An absent rules directory and an empty one are the same rule set, so
    /// they must digest alike.
    #[test]
    fn test_digest_of_an_absent_directory_matches_an_empty_one() {
        let missing = tempdir().unwrap();
        let empty = seed(&[]);
        assert_eq!(digest(missing.path()), digest(empty.path()));
    }

    /// A file that cannot be read contributes its failure kind, so the digest
    /// still changes when it becomes readable.
    #[test]
    fn test_digest_covers_files_that_could_not_be_read() {
        let root = seed(&[("a.md", DOC_A)]);
        let dir = rules_dir(root.path());
        let before = digest(root.path());

        let big = "x".repeat((MAX_RULE_FILE_SIZE + 1) as usize);
        std::fs::write(dir.join("b.md"), &big).unwrap();
        let with_unreadable = digest(root.path());
        assert_ne!(with_unreadable, before);

        std::fs::write(dir.join("b.md"), DOC_B).unwrap();
        assert_ne!(digest(root.path()), with_unreadable);
    }

    #[test]
    fn test_parse_rule_sources_carries_the_digest_onto_the_report() {
        let root = seed(&[("a.md", DOC_A)]);
        let sources = read_rule_sources(root.path()).unwrap();
        let expected = sources.digest.clone();
        let report = parse_rule_sources(sources);
        assert_eq!(report.digest, expected);
        assert_eq!(report.documents.len(), 1);
    }

    #[test]
    fn test_load_rule_set_missing_directory_is_an_empty_report() {
        let root = tempdir().unwrap();
        let report = load_rule_set(root.path()).unwrap();
        assert!(report.is_empty());
        assert_eq!(report.rules_dir, rules_dir(root.path()));
    }

    /// The distinction APR-002 is about: a root that exists but was never
    /// synced is an empty report, while a root that does not exist is an error.
    /// Collapsing the two makes a mistyped path look like a governed repository
    /// with nothing in it.
    #[test]
    fn test_load_rule_set_rejects_a_missing_root() {
        let root = tempdir().unwrap();
        let missing = root.path().join("no-such-checkout");

        let err = load_rule_set(&missing).unwrap_err();
        assert!(matches!(err, ActualError::IoError(_)));
        let message = err.to_string();
        assert!(
            message.contains("Failed to read repository root"),
            "unexpected message: {message}"
        );
        assert!(message.contains("no-such-checkout"), "{message}");
    }

    #[test]
    fn test_load_rule_set_rejects_a_root_that_is_a_file() {
        let root = tempdir().unwrap();
        let file = root.path().join("a-file");
        std::fs::write(&file, "not a checkout").unwrap();

        let err = load_rule_set(&file).unwrap_err();
        assert!(matches!(err, ActualError::IoError(_)));
        let message = err.to_string();
        assert!(
            message.contains("is not a directory"),
            "unexpected message: {message}"
        );
        assert!(message.contains("a-file"), "{message}");
    }

    /// A root reached through a symlink is a normal checkout layout, so the
    /// validation must follow the link rather than reject it.
    #[cfg(unix)]
    #[test]
    fn test_load_rule_set_accepts_a_symlinked_root() {
        let real = seed(&[("a.md", DOC_A)]);
        let parent = tempdir().unwrap();
        let link = parent.path().join("linked-root");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        let report = load_rule_set(&link).unwrap();
        assert_eq!(report.documents.len(), 1);
    }

    #[test]
    fn test_load_rule_set_empty_directory_is_an_empty_report() {
        let root = seed(&[]);
        let report = load_rule_set(root.path()).unwrap();
        assert!(report.is_empty());
    }

    #[test]
    fn test_load_rule_set_returns_documents_sorted_by_path() {
        let root = seed(&[("c.md", DOC_A), ("a.md", DOC_B), ("b.md", DOC_A)]);
        let report = load_rule_set(root.path()).unwrap();
        let slugs: Vec<&str> = report.documents.iter().map(|d| d.slug().unwrap()).collect();
        assert_eq!(slugs, vec!["a", "b", "c"]);
        assert_eq!(report.rule_count(), 3);
        assert_eq!(report.warning_count(), 0);
    }

    #[test]
    fn test_load_rule_set_skips_non_markdown_and_accepts_uppercase_extension() {
        let root = seed(&[
            ("keep.md", DOC_A),
            ("keep-too.MD", DOC_B),
            ("skip.txt", DOC_A),
            ("skip-no-extension", DOC_A),
        ]);
        let report = load_rule_set(root.path()).unwrap();
        assert_eq!(report.documents.len(), 2);
        assert!(report.errors.is_empty());
    }

    /// The headline acceptance criterion: a file that fails to parse is
    /// reported and skipped, and the rest of the set still loads.
    #[test]
    fn test_load_rule_set_reports_a_bad_file_and_still_loads_the_rest() {
        let root = seed(&[
            ("a-good.md", DOC_A),
            ("b-bad.md", NOT_A_RULE_FILE),
            ("c-good.md", DOC_B),
        ]);
        let report = load_rule_set(root.path()).unwrap();

        assert_eq!(report.documents.len(), 2);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(
            report.errors[0].path,
            rules_dir(root.path()).join("b-bad.md")
        );
        assert_eq!(
            report.errors[0].issue.kind,
            RuleIssueKind::MissingRulesSection
        );
        assert!(!report.is_empty());
    }

    #[test]
    fn test_load_rule_set_reports_an_oversize_file() {
        let root = seed(&[("a-good.md", DOC_A)]);
        let big = "x".repeat((MAX_RULE_FILE_SIZE + 1) as usize);
        std::fs::write(rules_dir(root.path()).join("b-big.md"), &big).unwrap();

        let report = load_rule_set(root.path()).unwrap();
        assert_eq!(report.documents.len(), 1);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].issue.kind, RuleIssueKind::TooLarge);
        assert!(report.errors[0].to_string().contains("over the"));
    }

    /// A `read_dir` entry error is recorded instead of being dropped by
    /// `flatten()`, so a vanished entry cannot hide the rest of the set.
    #[test]
    fn test_collect_rule_files_records_a_listing_error() {
        let mut errors: Vec<RuleFileError> = Vec::new();
        let files = collect_rule_files(
            Path::new("/x/.actual/rules"),
            std::iter::once(Err(std::io::Error::other("entry vanished"))),
            &mut errors,
        );
        assert!(files.is_empty());
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].issue.kind, RuleIssueKind::Io);
        assert!(errors[0].to_string().contains("directory entry"));
        assert!(errors[0].to_string().contains("entry vanished"));
    }

    #[test]
    fn test_load_rule_set_reports_a_non_utf8_file() {
        let root = seed(&[("a-good.md", DOC_A)]);
        std::fs::write(
            rules_dir(root.path()).join("b-binary.md"),
            [0xff, 0xfe, 0x00, 0x41],
        )
        .unwrap();

        let report = load_rule_set(root.path()).unwrap();
        assert_eq!(report.documents.len(), 1);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].issue.kind, RuleIssueKind::NotUtf8);
    }

    /// A directory whose name ends in `.md` survives the extension filter and
    /// is reported as not a regular file, without being opened or descended.
    #[test]
    fn test_load_rule_set_reports_a_directory_named_like_a_rule_file() {
        let root = seed(&[("a-good.md", DOC_A)]);
        std::fs::create_dir(rules_dir(root.path()).join("b-dir.md")).unwrap();

        let report = load_rule_set(root.path()).unwrap();
        assert_eq!(report.documents.len(), 1);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].issue.kind, RuleIssueKind::NotRegularFile);
        assert!(report.errors[0].issue.detail.contains("a folder"));
    }

    #[test]
    fn test_read_rule_file_reports_an_open_failure() {
        let err = read_rule_file(Path::new("/no/such/actual-rule-file.md")).unwrap_err();
        assert_eq!(err.issue.kind, RuleIssueKind::Io);
        assert!(err.to_string().contains("failed to read file"));
    }

    /// A symlink is not followed, so it never loads a second copy of the rule
    /// it points to, and it is reported rather than dropped silently. The
    /// digest covers it, so the cached index and the reported errors agree.
    #[cfg(unix)]
    #[test]
    fn test_load_rule_set_reports_a_symlink_without_following_it() {
        let root = seed(&[("a-good.md", DOC_A)]);
        let dir = rules_dir(root.path());
        let before = digest(root.path());
        std::os::unix::fs::symlink(dir.join("a-good.md"), dir.join("b-link.md")).unwrap();

        let report = load_rule_set(root.path()).unwrap();
        assert_eq!(report.documents.len(), 1);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].path, dir.join("b-link.md"));
        assert_eq!(report.errors[0].issue.kind, RuleIssueKind::NotRegularFile);
        assert!(report.errors[0].issue.detail.contains("a symlink"));
        assert_ne!(digest(root.path()), before);
    }

    /// A named pipe would block `open` until something writes to it, so it is
    /// reported without being opened; a socket is reported the same way. The
    /// load runs on a thread so a regression fails here instead of hanging.
    #[cfg(unix)]
    #[test]
    fn test_load_rule_set_reports_a_pipe_and_a_socket_without_opening_them() {
        let root = seed(&[("a-good.md", DOC_A)]);
        let dir = rules_dir(root.path());
        let made = std::process::Command::new("mkfifo")
            .arg(dir.join("b-pipe.md"))
            .status()
            .unwrap();
        assert!(made.success());
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("c-sock.md")).unwrap();

        let (sent, received) = std::sync::mpsc::channel();
        let target = root.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = sent.send(load_rule_set(&target).unwrap());
        });
        let report = received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("loading the rules waited on the pipe");

        assert_eq!(report.documents.len(), 1);
        let reported: Vec<_> = report
            .errors
            .iter()
            .map(|e| (e.path.clone(), e.issue.kind))
            .collect();
        assert_eq!(
            reported,
            [
                (dir.join("b-pipe.md"), RuleIssueKind::NotRegularFile),
                (dir.join("c-sock.md"), RuleIssueKind::NotRegularFile),
            ]
        );
        assert!(report.errors[0].issue.detail.contains("not a regular file"));
    }

    /// A rules path that is a file rather than a directory fails with
    /// `ENOTDIR`, which is not `NotFound`, so it surfaces as a hard error.
    #[test]
    fn test_load_rule_set_errors_when_the_rules_path_is_a_file() {
        let root = tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".actual")).unwrap();
        std::fs::write(rules_dir(root.path()), "not a directory").unwrap();

        let err = load_rule_set(root.path()).unwrap_err();
        assert!(matches!(err, ActualError::IoError(_)));
        assert!(err.to_string().contains("Failed to read rules directory"));
    }

    #[test]
    fn test_is_markdown_requires_an_extension() {
        assert!(is_markdown(Path::new("a.md")));
        assert!(is_markdown(Path::new("a.MD")));
        assert!(!is_markdown(Path::new("a.markdown")));
        assert!(!is_markdown(Path::new("a")));
    }

    // ── duplicate slugs ──────────────────────────────────────────────────

    fn source(path: &str, text: &str) -> RuleSource {
        RuleSource {
            path: PathBuf::from(path),
            text: Ok(text.to_string()),
        }
    }

    fn sources_of(sources: Vec<RuleSource>) -> RuleSources {
        RuleSources {
            rules_dir: PathBuf::from("/repo/.actual/rules"),
            sources,
            errors: Vec::new(),
            digest: String::new(),
        }
    }

    #[test]
    fn test_documents_sharing_a_file_stem_each_report_the_collision() {
        let report = parse_rule_sources(sources_of(vec![
            source("/repo/.actual/rules/a.md", DOC_A),
            source("/repo/.actual/rules/sub/a.md", DOC_A),
            source("/repo/.actual/rules/b.md", DOC_A),
        ]));
        assert_eq!(report.documents.len(), 3, "nothing is dropped");
        let dup = |i: usize| -> Vec<&RuleIssue> {
            report.documents[i]
                .warnings
                .iter()
                .filter(|w| w.kind == RuleIssueKind::DuplicateSlug)
                .collect()
        };
        assert_eq!(dup(0).len(), 1);
        assert_eq!(dup(1).len(), 1);
        assert!(dup(2).is_empty());
        // Named relative to the rules directory, never by an absolute path.
        let (first, second) = (&dup(0)[0].detail, &dup(1)[0].detail);
        assert!(first.contains("shared with sub/a.md;"), "{first}");
        assert!(second.contains("shared with a.md;"), "{second}");
        assert!(!first.contains("/repo"), "{first}");
    }

    #[test]
    fn test_a_duplicate_stem_with_different_adr_ids_says_so() {
        let with_id = |id: &str| {
            format!(
                "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: {id}\n---\n\n# T\n\n### Rules\n\n- **R-A-001** MUST: x.\n"
            )
        };
        let report = parse_rule_sources(sources_of(vec![
            source("/repo/.actual/rules/a.md", &with_id("id-1")),
            source("/repo/.actual/rules/sub/a.md", &with_id("id-2")),
        ]));
        let detail = &report.documents[0].warnings[0].detail;
        assert!(detail.contains("differs"), "{detail}");

        let same = parse_rule_sources(sources_of(vec![
            source("/repo/.actual/rules/a.md", &with_id("id-1")),
            source("/repo/.actual/rules/sub/a.md", &with_id("id-1")),
        ]));
        assert!(!same.documents[0].warnings[0].detail.contains("differs"));

        // Two policies with one `adr_id` but different groups are different
        // decisions, which is the difference that matters now.
        let in_group = |group: &str| {
            format!(
                "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: id-1\n    candidate_group_id: {group}\n---\n\n# T\n\n### Rules\n\n- **R-A-001** MUST: x.\n"
            )
        };
        let groups = parse_rule_sources(sources_of(vec![
            source("/repo/.actual/rules/a.md", &in_group("grp-1")),
            source("/repo/.actual/rules/sub/a.md", &in_group("grp-2")),
        ]));
        assert!(groups.documents[0].warnings[0].detail.contains("differs"));
    }

    #[test]
    fn test_a_path_outside_the_rules_dir_is_named_by_file_name_only() {
        let dir = Path::new("/repo/.actual/rules");
        assert_eq!(
            relative_to_rules_dir(Path::new("/repo/.actual/rules/sub/a.md"), dir),
            "sub/a.md"
        );
        assert_eq!(
            relative_to_rules_dir(Path::new("/elsewhere/a.md"), dir),
            "a.md"
        );
    }

    #[test]
    fn test_unique_stems_get_no_duplicate_warning() {
        let report = parse_rule_sources(sources_of(vec![
            source("/repo/.actual/rules/a.md", DOC_A),
            source("/repo/.actual/rules/b.md", DOC_A),
        ]));
        assert!(report.documents.iter().all(|d| d
            .warnings
            .iter()
            .all(|w| w.kind != RuleIssueKind::DuplicateSlug)));
    }
}
