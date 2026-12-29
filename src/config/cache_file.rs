//! `actual adr-bot`'s analysis and tailoring caches, each in its own file
//! beside the config file (`analysis-cache.yaml`, `tailoring-cache.yaml`), so
//! a large cache can never make the config too large to load.
//!
//! Every operation but [`clear`] is best-effort: a cache file that is
//! missing, unreadable, not a regular file, over
//! [`CACHE_MAX_SIZE_BYTES`] or unparseable is a cache miss, and a cache that
//! can't be written is skipped with a warning.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::config::paths::{read_capped, remove_secure, tmp_sibling, write_secure};
use crate::config::types::{CachedAnalysis, CachedTailoring, CACHE_MAX_SIZE_BYTES};

const ANALYSIS_FILENAME: &str = "analysis-cache.yaml";
const TAILORING_FILENAME: &str = "tailoring-cache.yaml";

pub fn load_analysis(config_path: &Path) -> Option<CachedAnalysis> {
    load(config_path, ANALYSIS_FILENAME)
}

pub fn save_analysis(config_path: &Path, cached: &CachedAnalysis) {
    save(config_path, ANALYSIS_FILENAME, cached)
}

pub fn load_tailoring(config_path: &Path) -> Option<CachedTailoring> {
    load(config_path, TAILORING_FILENAME)
}

pub fn save_tailoring(config_path: &Path, cached: &CachedTailoring) {
    save(config_path, TAILORING_FILENAME, cached)
}

/// Delete both cache files and any staging copies of them. Returns whether
/// the analysis and the tailoring cache existed.
pub fn clear(config_path: &Path) -> std::io::Result<(bool, bool)> {
    Ok((
        clear_one(config_path, ANALYSIS_FILENAME)?,
        clear_one(config_path, TAILORING_FILENAME)?,
    ))
}

/// Skip this cache if a write or clear would touch the config file, either
/// at the cache destination or at its temporary staging path.
fn path_for(config_path: &Path, name: &str) -> Option<PathBuf> {
    let path = config_path.with_file_name(name);
    (path != config_path && tmp_sibling(&path) != config_path).then_some(path)
}

fn load<T: DeserializeOwned>(config_path: &Path, name: &str) -> Option<T> {
    let path = path_for(config_path, name)?;
    // Opening a pipe waits for a writer, so only a regular file is opened.
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let (bytes, _) = read_capped(&path, CACHE_MAX_SIZE_BYTES).ok()?;
    if bytes.len() > CACHE_MAX_SIZE_BYTES {
        return None;
    }
    crate::yaml::from_str(std::str::from_utf8(&bytes).ok()?).ok()
}

fn save<T: Serialize>(config_path: &Path, name: &str, value: &T) {
    let Some(path) = path_for(config_path, name) else {
        tracing::warn!("{name} would replace the config file; skipping cache write");
        return;
    };
    let yaml = match crate::yaml::to_string(value) {
        Ok(yaml) => yaml,
        Err(e) => {
            tracing::warn!("failed to serialize {name}: {e}; skipping cache write");
            return;
        }
    };
    if yaml.len() > CACHE_MAX_SIZE_BYTES {
        tracing::warn!(
            "{name} would be {} bytes, over the {CACHE_MAX_SIZE_BYTES}-byte limit; skipping cache write",
            yaml.len()
        );
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = write_secure(&path, yaml.as_bytes()) {
        tracing::warn!("failed to write {}: {e}", path.display());
    }
}

fn clear_one(config_path: &Path, name: &str) -> std::io::Result<bool> {
    let Some(path) = path_for(config_path, name) else {
        return Ok(false);
    };
    let existed = path.exists();
    remove_secure(&path)?;
    Ok(existed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tailoring::types::{AdrSection, FileOutput, TailoringOutput, TailoringSummary};
    use tempfile::tempdir;

    /// A tailoring cache whose YAML is about `target` bytes.
    fn tailoring_of_size(target: usize) -> CachedTailoring {
        let body = "Use the repository's error type for every fallible call. ".repeat(20);
        let sections = target / body.len() + 1;
        CachedTailoring {
            cache_key: "key-1107".to_string(),
            repo_path: "/repo".to_string(),
            tailoring: TailoringOutput {
                files: vec![FileOutput {
                    path: "CLAUDE.md".to_string(),
                    sections: (0..sections)
                        .map(|i| AdrSection {
                            adr_id: format!("adr-{i}"),
                            content: body.clone(),
                        })
                        .collect(),
                    reasoning: String::new(),
                }],
                skipped_adrs: vec![],
                summary: TailoringSummary::default(),
            },
            tailored_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn cache_over_config_limit_round_trips_and_config_still_loads() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.yaml");
        let config = crate::config::Config {
            model: Some("opus".to_string()),
            ..Default::default()
        };
        crate::config::paths::save_to(&config, &config_path).unwrap();

        let cached = tailoring_of_size(2 * 1024 * 1024);
        save_tailoring(&config_path, &cached);

        let file_len = std::fs::metadata(dir.path().join(TAILORING_FILENAME))
            .unwrap()
            .len();
        assert!(file_len > crate::config::paths::MAX_CONFIG_SIZE as u64);
        assert_eq!(load_tailoring(&config_path), Some(cached));
        let loaded = crate::config::paths::load_from(&config_path).unwrap();
        assert_eq!(loaded.model.as_deref(), Some("opus"));
    }

    #[test]
    fn cache_over_cache_limit_is_not_written() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.yaml");
        save_tailoring(&config_path, &tailoring_of_size(CACHE_MAX_SIZE_BYTES + 1));
        assert!(!dir.path().join(TAILORING_FILENAME).exists());
    }

    fn sample_analysis() -> CachedAnalysis {
        CachedAnalysis {
            repo_path: "/repo".to_string(),
            head_commit: Some("abc123".to_string()),
            config_hash: Some("hash".to_string()),
            analysis: crate::analysis::types::RepoAnalysis {
                is_monorepo: false,
                workspace_type: None,
                projects: vec![],
            },
            analyzed_at: chrono::Utc::now(),
        }
    }

    /// An oversized or garbage cache file is a miss, and only for its own
    /// cache: the other cache still loads.
    #[test]
    fn bad_cache_file_is_a_miss_that_spares_the_other_cache() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.yaml");
        let analysis = sample_analysis();
        let tailoring = tailoring_of_size(10);

        save_analysis(&config_path, &analysis);
        let big = std::fs::File::create(dir.path().join(TAILORING_FILENAME)).unwrap();
        big.set_len(CACHE_MAX_SIZE_BYTES as u64 + 1).unwrap();
        assert_eq!(load_tailoring(&config_path), None);
        assert_eq!(load_analysis(&config_path), Some(analysis));

        save_tailoring(&config_path, &tailoring);
        std::fs::write(dir.path().join(ANALYSIS_FILENAME), "repo_path: [not, a").unwrap();
        assert_eq!(load_analysis(&config_path), None);
        assert_eq!(load_tailoring(&config_path), Some(tailoring));
    }

    #[test]
    fn config_collision_skips_only_the_affected_cache() {
        let config = b"model: opus\n";
        for name in [ANALYSIS_FILENAME, TAILORING_FILENAME] {
            for suffix in ["", ".tmp"] {
                let dir = tempdir().unwrap();
                let path = dir.path().join(format!("{name}{suffix}"));
                // A valid cache may predate the switch to a custom config path.
                let old = dir.path().join("config.yaml");
                if name == ANALYSIS_FILENAME {
                    save_analysis(&old, &sample_analysis());
                } else {
                    save_tailoring(&old, &tailoring_of_size(10));
                }
                std::fs::write(&path, config).unwrap();
                let original = std::fs::read(dir.path().join(name)).unwrap();

                let analysis = sample_analysis();
                let tailoring = tailoring_of_size(20);
                save_analysis(&path, &analysis);
                save_tailoring(&path, &tailoring);
                assert_eq!(std::fs::read(&path).unwrap(), config);
                let use_analysis = name != ANALYSIS_FILENAME;
                let use_tailoring = name != TAILORING_FILENAME;
                assert_eq!(load_analysis(&path), use_analysis.then_some(analysis));
                assert_eq!(load_tailoring(&path), use_tailoring.then_some(tailoring));

                assert_eq!(clear(&path).unwrap(), (use_analysis, use_tailoring));
                assert_eq!(std::fs::read(&path).unwrap(), config);
                assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), original);
                assert_eq!(load_analysis(&path), None);
                assert_eq!(load_tailoring(&path), None);
            }
        }
    }
}
