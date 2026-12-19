//! Local scope resolution: which committed rule documents govern a plan.
//!
//! # Design
//!
//! The status quo asks a coding agent to pick rule files by reading their
//! names. That fails for a structural reason rather than a tuning one: in the
//! reference corpus every one of the 425 filenames carries the same
//! `cross-cutting-` topic prefix, so the segment meant to carry topic carries
//! nothing, and the selection is unverifiable besides — nothing records why a
//! file was chosen or what was passed over.
//!
//! Real applicability *is* present in every one of those files, in two places
//! the filename scan never opens: the prose sentence under the title, and the
//! `### Verify` block, whose grep and test operands name concrete paths. This
//! module reads both.
//!
//! Eight layers, each testable alone:
//!
//! * [`signals`] extracts globs and terms from one document's text. Pure.
//! * [`index`] builds the searchable index and scores a plan against it. Pure,
//!   deterministic, and the ranking half of the answer — no model, no network.
//! * [`cache`] keys a persisted index on a digest of the rule files' contents,
//!   so the build cost is paid once per rule-set change rather than once per
//!   command, and never reuses an index built from text that has changed.
//! * [`baseline`] mechanizes the filename scan, so the claim that this is
//!   better than the status quo is a measurement rather than an assertion.
//! * [`eval`] is the metric both selectors are scored with.
//! * [`rank`] is stage 2: the runner-backed judgement over a prefiltered
//!   candidate set, asked for only when stage 1 leaves more candidates than the
//!   caller may keep.
//! * [`select`] joins the two, and is what a caller wanting an answer should
//!   use. Every failure in stage 2 degrades to the stage-1 answer rather than
//!   to an error.
//! * [`tally`] counts what a selector kept and dropped, and why, for its
//!   telemetry.
//!
//! [`resolve`] is the one entry point most callers want: load, reuse or build
//! the index, and hand back something searchable.

pub mod baseline;
pub mod cache;
pub mod eval;
pub mod index;
pub mod language;
pub mod rank;
pub mod select;
pub mod signals;
pub mod tally;

use std::path::Path;

use crate::error::ActualError;
use crate::rules::{
    parse_rule_sources, read_rule_sources, read_rule_sources_in, rules_dir, RuleSetLoadReport,
};

pub use eval::{CaseResult, EvaluationReport, GoldenCase, Scores};
pub use index::{
    diff_parts, diff_sections, leave_out_largest, part_count, Field, GlobMatch, IndexedDocument,
    Match, Query, ScopeIndex, Weights, DIFF_PART_BYTES,
};
pub use language::PlanLanguages;
pub use rank::{Candidate, RankedVerdict, Verdict};
pub use select::{
    prefilter, select, Prefiltered, SelectedRule, Selection, Stage, Stage2, UnjudgedCovering,
    DEFAULT_CANDIDATES,
};
pub use tally::{FilterTally, KeptFile};

/// Whether a resolved index was reused from cache or built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexSource {
    /// Read from the cache, fingerprint still valid.
    Cached,
    /// Built from the rule files in this call.
    Built,
    /// Built because the caller asked for a rebuild.
    Rebuilt,
}

impl IndexSource {
    pub fn label(self) -> &'static str {
        match self {
            IndexSource::Cached => "(cached)",
            IndexSource::Built => "(built)",
            IndexSource::Rebuilt => "(rebuilt)",
        }
    }
}

/// A resolved index and how it was obtained.
#[derive(Debug)]
pub struct ResolvedIndex {
    pub index: ScopeIndex,
    pub source: IndexSource,
    /// The load report, present only when the rule files were actually parsed.
    /// A cache hit reads them — that is how the digest is checked — but skips
    /// the parse and the index build, which is where the time goes.
    pub report: Option<RuleSetLoadReport>,
}

/// Load the index for the repository at `root`, building it if the cache is
/// absent or stale.
///
/// `force_rebuild` skips the cache read but still writes the freshly built
/// index back, so a forced rebuild repairs the cache rather than bypassing it.
pub fn resolve(root: &Path, force_rebuild: bool) -> Result<ResolvedIndex, ActualError> {
    let dir = rules_dir(root);
    // One read per invocation. The digest covers exactly these bytes, so a hit
    // can never be keyed to text other than the text that was indexed.
    let sources = read_rule_sources(root)?;

    if !force_rebuild {
        if let Some(index) = cache::load(&dir, root, &sources.digest) {
            return Ok(ResolvedIndex {
                index,
                source: IndexSource::Cached,
                report: None,
            });
        }
    }

    let report = parse_rule_sources(sources);
    let index = ScopeIndex::build(&report, root, report.digest.clone());
    cache::store(&dir, root, &index);
    Ok(ResolvedIndex {
        index,
        source: if force_rebuild {
            IndexSource::Rebuilt
        } else {
            IndexSource::Built
        },
        report: Some(report),
    })
}

/// Resolve the index for an explicitly named rules directory.
///
/// [`resolve`] is the convention-based entry point and the one most callers
/// want, and it validates that the repository root itself is real before
/// deriving `<root>/.actual/rules` from it. This one takes the rules
/// directory directly, because the plan-stage hook has already resolved it —
/// `ACTUAL_RULES_DIR`, then `<repo>/.actual/rules` — and forwards the answer
/// as `--rules-dir`. Deriving the directory again from `root` here would
/// silently ignore that override, and re-validating `root` would reject the
/// legitimate case of a rules directory that lives outside this checkout.
///
/// `root` shortens the paths stored in the index, so it is part of the cache
/// key too: one rules directory indexed from two roots gets two entries. A rules
/// directory outside `root` keeps its absolute paths, which is the honest
/// rendering for a directory that is not part of this checkout.
pub fn resolve_in(
    dir: &Path,
    root: &Path,
    force_rebuild: bool,
) -> Result<ResolvedIndex, ActualError> {
    // Same one-read-per-invocation shape as `resolve`: the digest requires the
    // bytes in hand, so there is nothing cheaper to check first.
    let sources = read_rule_sources_in(dir)?;

    if !force_rebuild {
        if let Some(index) = cache::load(dir, root, &sources.digest) {
            return Ok(ResolvedIndex {
                index,
                source: IndexSource::Cached,
                report: None,
            });
        }
    }

    let report = parse_rule_sources(sources);
    let index = ScopeIndex::build(&report, root, report.digest.clone());
    cache::store(dir, root, &index);
    Ok(ResolvedIndex {
        index,
        source: if force_rebuild {
            IndexSource::Rebuilt
        } else {
            IndexSource::Built
        },
        report: Some(report),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::{tempdir, TempDir};

    use crate::testutil::{EnvGuard, ENV_MUTEX};

    const DOC: &str = "# Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n";
    const OTHER: &str = "# Terraform\n\nThese rules are ALWAYS ACTIVE for Terraform configuration.\n\n### Rules\n\n- **R-B-001** MUST: pin providers.\n";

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

    #[test]
    fn test_resolve_builds_then_reuses_the_cached_index() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = seed(&[("a.md", DOC), ("b.md", OTHER)]);

        let first = resolve(root.path(), false).unwrap();
        assert_eq!(first.source, IndexSource::Built);
        assert_eq!(first.index.len(), 2);
        // The build read the rule files, so the load report is available.
        assert!(first.report.is_some());

        let second = resolve(root.path(), false).unwrap();
        assert_eq!(second.source, IndexSource::Cached);
        assert_eq!(second.index, first.index);
        // A cache hit does not read the rule files, which is the point of it.
        assert!(second.report.is_none());
    }

    /// Rule paths in the index are relative to the root it was built with, so
    /// one rules directory used from two roots must not share an entry, in
    /// either order.
    #[test]
    fn test_resolve_in_keeps_a_separate_index_per_root() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let top = seed(&[("a.md", DOC)]);
        let dir = rules_dir(top.path());
        let sub = top.path().join("pkg");
        std::fs::create_dir(&sub).unwrap();
        let path_under = |root: &Path| {
            resolve_in(&dir, root, true).unwrap().index.documents[0]
                .relative_path
                .clone()
        };
        let (top_path, sub_path) = (path_under(top.path()), path_under(&sub));
        assert_ne!(top_path, sub_path);

        for (first, second, expected) in [
            (top.path(), sub.as_path(), &sub_path),
            (sub.as_path(), top.path(), &top_path),
        ] {
            cache::clear_all();
            resolve_in(&dir, first, false).unwrap();
            let resolved = resolve_in(&dir, second, false).unwrap();
            assert_eq!(resolved.source, IndexSource::Built);
            assert_eq!(&resolved.index.documents[0].relative_path, expected);
        }
    }

    #[test]
    fn test_resolve_rebuilds_after_a_rule_file_changes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = seed(&[("a.md", DOC)]);
        assert_eq!(resolve(root.path(), false).unwrap().index.len(), 1);

        std::fs::write(rules_dir(root.path()).join("b.md"), OTHER).unwrap();
        let after = resolve(root.path(), false).unwrap();
        assert_eq!(after.source, IndexSource::Built);
        assert_eq!(after.index.len(), 2);
    }

    /// A forced rebuild repairs the cache rather than bypassing it, so the next
    /// ordinary call is a hit.
    #[test]
    fn test_resolve_force_rebuild_rewrites_the_cache() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = seed(&[("a.md", DOC)]);
        resolve(root.path(), false).unwrap();

        let forced = resolve(root.path(), true).unwrap();
        assert_eq!(forced.source, IndexSource::Rebuilt);
        assert_eq!(
            resolve(root.path(), false).unwrap().source,
            IndexSource::Cached
        );
    }

    #[test]
    fn test_resolve_on_a_repository_with_no_rules_directory() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = tempdir().unwrap();
        let resolved = resolve(root.path(), false).unwrap();
        assert!(resolved.index.is_empty());
        assert!(resolved.index.search(&Query::new("anything"), 5).is_empty());
    }

    #[test]
    fn test_resolve_propagates_a_load_failure() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".actual")).unwrap();
        std::fs::write(rules_dir(root.path()), "not a directory").unwrap();

        assert!(resolve(root.path(), false).is_err());
    }

    // ── resolve_in: the explicit-directory path `--rules-dir` drives ────────

    #[test]
    fn test_resolve_in_builds_then_reuses_the_cached_index() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        // An explicit directory that is not the `<root>/.actual/rules`
        // convention path — exactly the shape `--rules-dir` /
        // `ACTUAL_RULES_DIR` produces for a monorepo subproject.
        let root = tempdir().unwrap();
        let explicit_dir = root.path().join("subproject-rules");
        std::fs::create_dir_all(&explicit_dir).unwrap();
        std::fs::write(explicit_dir.join("a.md"), DOC).unwrap();
        std::fs::write(explicit_dir.join("b.md"), OTHER).unwrap();

        let first = resolve_in(&explicit_dir, root.path(), false).unwrap();
        assert_eq!(first.source, IndexSource::Built);
        assert_eq!(first.index.len(), 2);
        assert!(first.report.is_some());

        let second = resolve_in(&explicit_dir, root.path(), false).unwrap();
        assert_eq!(second.source, IndexSource::Cached);
        assert_eq!(second.index, first.index);
        assert!(second.report.is_none());
    }

    #[test]
    fn test_resolve_in_rebuilds_after_a_rule_file_changes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = tempdir().unwrap();
        let explicit_dir = root.path().join("subproject-rules");
        std::fs::create_dir_all(&explicit_dir).unwrap();
        std::fs::write(explicit_dir.join("a.md"), DOC).unwrap();

        assert_eq!(
            resolve_in(&explicit_dir, root.path(), false)
                .unwrap()
                .index
                .len(),
            1
        );

        std::fs::write(explicit_dir.join("b.md"), OTHER).unwrap();
        let after = resolve_in(&explicit_dir, root.path(), false).unwrap();
        assert_eq!(after.source, IndexSource::Built);
        assert_eq!(after.index.len(), 2);
    }

    #[test]
    fn test_resolve_in_force_rebuild_rewrites_the_cache() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = tempdir().unwrap();
        let explicit_dir = root.path().join("subproject-rules");
        std::fs::create_dir_all(&explicit_dir).unwrap();
        std::fs::write(explicit_dir.join("a.md"), DOC).unwrap();
        resolve_in(&explicit_dir, root.path(), false).unwrap();

        let forced = resolve_in(&explicit_dir, root.path(), true).unwrap();
        assert_eq!(forced.source, IndexSource::Rebuilt);
        assert_eq!(
            resolve_in(&explicit_dir, root.path(), false)
                .unwrap()
                .source,
            IndexSource::Cached
        );
    }

    /// A directory that is not `<root>/.actual/rules` must not collide with
    /// the convention path's own cache entry — this is the whole point of
    /// `--rules-dir`: a monorepo subproject's rules are governed
    /// independently of anything the outer root's convention path might find.
    #[test]
    fn test_resolve_in_does_not_collide_with_the_convention_path_cache() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = seed(&[("a.md", DOC)]);
        let explicit_dir = root.path().join("subproject-rules");
        std::fs::create_dir_all(&explicit_dir).unwrap();
        std::fs::write(explicit_dir.join("a.md"), DOC).unwrap();
        std::fs::write(explicit_dir.join("b.md"), OTHER).unwrap();

        let via_convention = resolve(root.path(), false).unwrap();
        let via_explicit_dir = resolve_in(&explicit_dir, root.path(), false).unwrap();

        assert_eq!(via_convention.index.len(), 1);
        assert_eq!(via_explicit_dir.index.len(), 2);
        assert_eq!(via_convention.source, IndexSource::Built);
        assert_eq!(via_explicit_dir.source, IndexSource::Built);
    }

    #[test]
    fn test_resolve_in_on_a_directory_that_does_not_exist() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = tempdir().unwrap();
        let missing_dir = root.path().join("no-such-rules-dir");
        let resolved = resolve_in(&missing_dir, root.path(), false).unwrap();
        assert!(resolved.index.is_empty());
    }

    #[test]
    fn test_resolve_in_propagates_a_load_failure() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let root = tempdir().unwrap();
        // A path that exists but is a file, not a directory: `read_dir` fails
        // with something other than `NotFound`.
        let not_a_dir = root.path().join("rules-dir-is-a-file");
        std::fs::write(&not_a_dir, "not a directory").unwrap();

        assert!(resolve_in(&not_a_dir, root.path(), false).is_err());
    }

    #[test]
    fn test_index_source_labels() {
        assert_eq!(IndexSource::Cached.label(), "(cached)");
        assert_eq!(IndexSource::Built.label(), "(built)");
        assert_eq!(IndexSource::Rebuilt.label(), "(rebuilt)");
        assert_eq!(IndexSource::Cached, IndexSource::Cached);
    }

    /// The cache key keeps the rules directory as spelled. An index built
    /// through a symlink stores `link/a.md`; once the symlink moves, that
    /// path names another folder, so a reader spelling the real folder must
    /// rebuild rather than reuse it.
    #[cfg(unix)]
    #[test]
    fn test_resolve_in_does_not_share_an_index_across_rules_dir_spellings() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = EnvGuard::remove("ACTUAL_CONFIG");

        let top = tempdir().unwrap();
        let (real, other) = (top.path().join("real"), top.path().join("other"));
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(real.join("a.md"), DOC).unwrap();
        std::fs::write(other.join("a.md"), OTHER).unwrap();
        let link = top.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        resolve_in(&link, top.path(), false).unwrap();

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let resolved = resolve_in(&real, top.path(), false).unwrap();
        let path = top.path().join(&resolved.index.documents[0].relative_path);
        assert_eq!(std::fs::read_to_string(path).unwrap(), DOC);
    }
}
