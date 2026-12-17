//! The rule files under a rules directory that no commit holds as they are.
//!
//! The checks read `.actual/rules/` from the working tree, so a rule file
//! governs as soon as it is on disk, before anyone has reviewed or committed
//! it. Each check names such files in its output, the way it names a check
//! that did not run, so a person can see which rules nobody has committed.

use std::path::{Path, PathBuf};
use std::process::Command;

/// How many uncommitted rule files a note names before it counts the rest.
const NAMED: usize = 5;

/// The `.md` files under `rules_dir` that differ from `HEAD` in the git
/// checkout at `root`: new, changed, staged but not committed, or ignored.
/// Each is the path git prints, from the top of the repository, sorted.
/// Empty when `root` isn't in a git checkout or git can't be run, since then
/// there is no commit to compare with.
pub fn uncommitted_rule_files(root: &Path, rules_dir: &Path) -> Vec<String> {
    uncommitted_in(root, rules_dir)
        .map(|(_, files)| files)
        .unwrap_or_default()
}

/// [`uncommitted_rule_files`] with the top of the checkout they are relative
/// to, or `None` when there is no git checkout to compare with.
pub fn uncommitted_in(root: &Path, rules_dir: &Path) -> Option<(PathBuf, Vec<String>)> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=traditional",
            "--no-renames",
            "--",
        ])
        .arg(rules_dir)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let top = git_top(root)?;
    let mut files: Vec<String> = parse_porcelain(&output.stdout)
        .into_iter()
        .filter(|path| path.ends_with(".md"))
        // A deleted rule file governs nothing.
        .filter(|path| top.join(path).is_file())
        .collect();
    files.sort();
    files.dedup();
    Some((top, files))
}

/// The top of the git checkout `root` is in.
fn git_top(root: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let top = String::from_utf8(output.stdout).ok()?;
    Some(PathBuf::from(top.trim_end_matches(['\n', '\r'])))
}

/// The paths of `git status --porcelain=v1 -z --no-renames` output: each
/// entry is two status letters, a space, and the path, ended by NUL.
fn parse_porcelain(stdout: &[u8]) -> Vec<String> {
    stdout
        .split(|byte| *byte == 0)
        .filter(|entry| entry.len() > 3)
        .filter_map(|entry| std::str::from_utf8(&entry[3..]).ok())
        .map(str::to_string)
        .collect()
}

/// The note a check adds to its output when `files` isn't empty: which rule
/// files it enforced that no commit holds.
pub fn uncommitted_note(files: &[String]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut named = files
        .iter()
        .take(NAMED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > NAMED {
        named.push_str(&format!(" and {} more", files.len() - NAMED));
    }
    let (noun, they, is, them) = if files.len() == 1 {
        ("rule file", "it", "isn't", "it")
    } else {
        ("rule files", "they", "aren't", "them")
    };
    let mut sentence = format!("{they} {is}");
    sentence[..1].make_ascii_uppercase();
    Some(format!(
        "Uncommitted {noun} governed this check: {named}. {sentence} committed, so nobody may \
         have reviewed {them}. Review and commit {them}, or remove {them} if {they} shouldn't \
         govern."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn names_new_changed_staged_and_ignored_rule_files_only() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let rules = root.join(".actual/rules");
        git(root, &["init", "-q"]);
        write(&rules.join("committed.md"), "a");
        write(&rules.join("changed.md"), "a");
        write(&rules.join("gone.md"), "a");
        write(&root.join("src/lib.rs"), "");
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "init"]);
        assert!(uncommitted_rule_files(root, &rules).is_empty());

        write(&rules.join("changed.md"), "b");
        write(&rules.join("new.md"), "a");
        write(&rules.join("staged.md"), "a");
        git(root, &["add", ".actual/rules/staged.md"]);
        write(&rules.join("notes.txt"), "not a rule file");
        std::fs::remove_file(rules.join("gone.md")).unwrap();
        write(&root.join("src/lib.rs"), "changed, but not a rule");
        write(&rules.join("ignored.md"), "a");
        write(&root.join(".gitignore"), ".actual/rules/ignored.md\n");

        assert_eq!(
            uncommitted_rule_files(root, &rules),
            [
                ".actual/rules/changed.md",
                ".actual/rules/ignored.md",
                ".actual/rules/new.md",
                ".actual/rules/staged.md",
            ]
        );
    }

    #[test]
    fn a_subproject_is_named_from_the_top_of_the_repository() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let sub = root.join("packages/api");
        write(&sub.join(".actual/rules/r.md"), "a");
        assert_eq!(
            uncommitted_rule_files(&sub, &sub.join(".actual/rules")),
            ["packages/api/.actual/rules/r.md"]
        );
    }

    #[test]
    fn outside_git_there_is_nothing_to_compare_with() {
        let dir = tempdir().unwrap();
        write(&dir.path().join(".actual/rules/r.md"), "a");
        assert!(uncommitted_rule_files(dir.path(), &dir.path().join(".actual/rules")).is_empty());
    }

    #[test]
    fn the_note_names_a_few_and_counts_the_rest() {
        assert_eq!(uncommitted_note(&[]), None);
        let one = uncommitted_note(&["a.md".to_string()]).unwrap();
        assert_eq!(
            one,
            "Uncommitted rule file governed this check: a.md. It isn't committed, so nobody may \
             have reviewed it. Review and commit it, or remove it if it shouldn't govern."
        );
        let many: Vec<String> = (1..=7).map(|n| format!("{n}.md")).collect();
        let note = uncommitted_note(&many).unwrap();
        assert!(
            note.starts_with("Uncommitted rule files governed this check: 1.md, 2.md, 3.md, 4.md, 5.md and 2 more. They aren't committed"),
            "{note}"
        );
        assert!(
            note.ends_with("remove them if they shouldn't govern."),
            "{note}"
        );
    }
}
