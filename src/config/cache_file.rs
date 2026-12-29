//! Read legacy analysis metadata for status and remove both caches on explicit request.

use std::path::{Path, PathBuf};

use crate::config::paths::{read_capped, remove_secure};
use crate::config::types::{CachedAnalysis, CACHE_MAX_SIZE_BYTES};

const ANALYSIS_FILENAME: &str = "analysis-cache.yaml";
const TAILORING_FILENAME: &str = "tailoring-cache.yaml";

pub fn load_analysis(config_path: &Path) -> Option<CachedAnalysis> {
    load(config_path, ANALYSIS_FILENAME)
}

/// Delete both cache files and any staging copies of them. Returns whether
/// the analysis and the tailoring cache existed.
pub fn clear(config_path: &Path) -> std::io::Result<(bool, bool)> {
    Ok((
        clear_one(config_path, ANALYSIS_FILENAME)?,
        clear_one(config_path, TAILORING_FILENAME)?,
    ))
}

/// The cache file `name` beside `config_path`, or `None` when that is the
/// config file itself (`ACTUAL_CONFIG` pointing at a cache file name), which
/// a cache write must never replace.
fn path_for(config_path: &Path, name: &str) -> Option<PathBuf> {
    let path = config_path.with_file_name(name);
    (path != config_path).then_some(path)
}

fn load(config_path: &Path, name: &str) -> Option<CachedAnalysis> {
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

fn clear_one(config_path: &Path, name: &str) -> std::io::Result<bool> {
    let Some(path) = path_for(config_path, name) else {
        return Ok(false);
    };
    let existed = path.exists();
    remove_secure(&path)?;
    Ok(existed)
}
