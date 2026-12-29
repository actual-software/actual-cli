use std::path::Path;

use sha2::{Digest, Sha256};

pub(crate) fn compute_repo_key(root_dir: &Path) -> String {
    compute_repo_key_with_timeout(root_dir, std::time::Duration::from_secs(5))
}

pub(crate) fn compute_repo_key_with_timeout(
    root_dir: &Path,
    timeout: std::time::Duration,
) -> String {
    let root_dir_buf = root_dir.to_path_buf();

    // Use tokio::process::Command with kill_on_drop(true) so that when the
    // timeout fires the child is sent SIGKILL rather than left as an orphan.
    // A single-threaded runtime is used to keep this function synchronous.
    let url = (|| -> Option<String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;

        rt.block_on(async move {
            let mut cmd = tokio::process::Command::new("git");
            cmd.args(["remote", "get-url", "origin"]);
            cmd.current_dir(&root_dir_buf);
            cmd.stdin(std::process::Stdio::null());
            cmd.kill_on_drop(true);

            let child = cmd
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .ok()?;

            let result = tokio::time::timeout(timeout, child.wait_with_output()).await;

            match result {
                Ok(Ok(output)) if output.status.success() => {
                    let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                }
                _ => None,
            }
        })
    })();

    let input = url.unwrap_or_else(|| root_dir.to_string_lossy().to_string());

    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(crate) fn resolve_cwd() -> std::path::PathBuf {
    match std::env::current_dir() {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("current_dir() failed ({e}), falling back to '.'");
            std::path::PathBuf::from(".")
        }
    }
}

/// Parse the output of `git rev-parse HEAD` into a commit hash.
///
/// Returns `None` if the output is not a successful command, not valid UTF-8,
/// or the trimmed output is empty.
#[cfg(any(feature = "telemetry", test))]
fn parse_git_head_output(output: std::process::Output) -> Option<String> {
    if !output.status.success() {
        return None;
    }

    let hash = String::from_utf8(output.stdout).ok()?;
    let trimmed = hash.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// Get the current HEAD commit hash for a git repository.
///
/// Returns `None` if the path is not a git repo, git is not installed,
/// or the command fails for any reason.
#[cfg(any(feature = "telemetry", test))]
pub fn get_git_head(repo_path: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_path)
        .output()
        .ok()?;

    parse_git_head_output(output)
}

/// Get the `origin` remote URL for a git repository.
///
/// `git remote get-url` reads local config only (no network call), so this
/// is safe to call synchronously without a timeout — same as
/// [`get_git_head`]. Returns `None` if there is no `origin` remote, git is
/// not installed, or the command fails for any reason.
#[cfg(any(feature = "telemetry", test))]
pub fn get_git_remote_origin_url(repo_path: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo_path)
        .output()
        .ok()?;

    parse_git_head_output(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    // -- Helpers --

    /// Create a real git repo in a temp directory and return the HEAD hash.
    fn create_git_repo(dir: &Path) -> String {
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(dir)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(dir)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(dir)
            .output()
            .unwrap();
        std::fs::write(dir.join("file.txt"), "content").unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(dir)
            .output()
            .unwrap();
        let output = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    // -- Tests --

    /// Helper: create a fake successful process output with given stdout.
    fn fake_output_success(stdout: &[u8]) -> std::process::Output {
        std::process::Command::new("true")
            .output()
            .map(|mut o| {
                o.stdout = stdout.to_vec();
                o
            })
            .unwrap()
    }

    /// Helper: create a fake failed process output.
    fn fake_output_failure() -> std::process::Output {
        std::process::Command::new("false").output().unwrap()
    }

    #[test]
    fn test_parse_git_head_output_success() {
        let output = fake_output_success(b"abc123def456\n");
        assert_eq!(
            parse_git_head_output(output),
            Some("abc123def456".to_string())
        );
    }

    #[test]
    fn test_parse_git_head_output_failure_status() {
        let output = fake_output_failure();
        assert_eq!(parse_git_head_output(output), None);
    }

    #[test]
    fn test_parse_git_head_output_empty_stdout() {
        let output = fake_output_success(b"");
        assert_eq!(parse_git_head_output(output), None);
    }

    #[test]
    fn test_parse_git_head_output_whitespace_only() {
        let output = fake_output_success(b"  \n  ");
        assert_eq!(parse_git_head_output(output), None);
    }

    #[test]
    fn test_parse_git_head_output_invalid_utf8() {
        let output = fake_output_success(&[0xff, 0xfe, 0xfd]);
        assert_eq!(parse_git_head_output(output), None);
    }

    #[test]
    fn test_get_git_head_returns_hash_for_git_repo() {
        let dir = tempdir().unwrap();
        let expected_hash = create_git_repo(dir.path());

        let result = get_git_head(dir.path());
        assert_eq!(result, Some(expected_hash));
    }

    #[test]
    fn test_get_git_head_returns_none_for_non_git_dir() {
        let dir = tempdir().unwrap();

        let result = get_git_head(dir.path());
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_git_remote_origin_url_returns_url_when_set() {
        let dir = tempdir().unwrap();
        create_git_repo(dir.path());
        std::process::Command::new("git")
            .args(["remote", "add", "origin", "https://github.com/org/repo.git"])
            .current_dir(dir.path())
            .output()
            .unwrap();

        let result = get_git_remote_origin_url(dir.path());
        assert_eq!(result, Some("https://github.com/org/repo.git".to_string()));
    }

    #[test]
    fn test_get_git_remote_origin_url_returns_none_without_remote() {
        let dir = tempdir().unwrap();
        create_git_repo(dir.path());

        let result = get_git_remote_origin_url(dir.path());
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_git_remote_origin_url_returns_none_for_non_git_dir() {
        let dir = tempdir().unwrap();

        let result = get_git_remote_origin_url(dir.path());
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_git_head_returns_none_for_nonexistent_path() {
        let result = get_git_head(Path::new("/nonexistent/path/that/does/not/exist"));
        assert_eq!(result, None);
    }
}
