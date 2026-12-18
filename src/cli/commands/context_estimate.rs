//! `plan-check`'s estimate of the context a plan's work will need: the size of
//! the files the plan names, and of the rule documents that govern them.
//!
//! # Design
//!
//! **An estimate from character counts, not a tokenizer.** The figure is the
//! characters of the files and rules divided by
//! [`CHARS_PER_TOKEN`](crate::rules::brief::CHARS_PER_TOKEN), the ratio the
//! brief's own budget was measured at. A real tokenizer would differ by some
//! tens of percent across languages and models; the estimate is there to flag
//! a plan an order of magnitude too large for an agent's window, and an error
//! of that size does not move a plan across that line. No model is called.
//!
//! **The files the plan names, and only those.** The paths are the ones
//! selection reads from the plan, [`Query::all_paths`]. A path naming a file
//! in the checkout is measured. A path naming a folder is left out rather than
//! expanded: a plan that says "the billing service" does not mean to read
//! every file under it, and counting them would turn a mention into a figure.
//! A path with an extension that isn't there, can't be read, or resolves
//! outside the repository root is counted in `missing_files` and never read,
//! so a plan naming `../secrets.env`, `/etc/hosts` or a symlink out of the
//! checkout costs nothing and reveals nothing. A path with no extension that
//! isn't there names a folder the work would create, and counts as neither.
//!
//! **Bounded reads.** A file larger than [`MAX_FILE_READ_BYTES`] is counted
//! by its length on disk, one character per byte, and never opened; a smaller
//! one is read up to that cap and its characters counted. So a plan naming a
//! generated bundle or a database dump costs a `stat`, not a read.
//!
//! **Rules from the scope index plan-check already uses, at brief size.** A
//! rule document counts when [`rules_brief::governing`] says it governs one
//! of the files, the matcher the folder pass and `rules brief` share, so this
//! cannot disagree with them about which rules apply where. A document counts
//! once however many of the files it governs, and at most
//! [`DEFAULT_MAX_CHARS`]: what reaches the agent is the brief, which carries
//! the document's rules and is held to that many characters, not the whole
//! file.
//!
//! **Folders.** Each file counts toward the directory it sits in, `.` at the
//! root, as [`brief_ledger::folder_of`] names them. That function itself is
//! not used, because it leaves out docs and config, which still take up
//! context when an agent reads them. A folder's figure is its files and the
//! rules governing them, so a rule shared by two folders counts in both, and
//! the folders can add up to more than the whole. The largest
//! [`MAX_FOLDERS_SHOWN`] are kept: they are where a plan would split.
//!
//! **Bounded work.** `--json` runs this on every check, so it stops, like the
//! folder pass beside it, at [`ESTIMATE_BOUND`]: a cap on the paths it
//! measures and a deadline. A stopped estimate says so with `partial`, and
//! its figures cover only the paths measured.
//!
//! **Integer arithmetic.** Tokens are characters times 100, divided by
//! [`CHARS_PER_TOKEN_HUNDREDTHS`] and rounded up, so the same counts give the
//! same figure on every platform.
//!
//! **Advice, never a verdict.** The estimate is reported beside the check and
//! never changes its verdict or exit code.
//!
//! [`brief_ledger::folder_of`]: super::brief_ledger::folder_of

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::cli::commands::{rules_brief, rules_scope};
use crate::rules::brief::DEFAULT_MAX_CHARS;
use crate::rules::scope::{self, Query};

/// Largest file read to count its characters. One mebibyte is the cap a
/// diff gets before the judge, and far past any source file an agent should
/// read whole; anything larger is counted by its length instead.
pub(crate) const MAX_FILE_READ_BYTES: u64 = 1024 * 1024;

/// Share of `--context-window` the estimate may reach before plan-check
/// suggests a split. Half, because reading the files and rules is only part
/// of the work: the agent also holds the conversation, its edits and their
/// tool output, and a session whose inputs alone fill half the window is
/// likely to compact before it finishes, which is when briefed rules drop
/// out of context.
pub(crate) const OVER_WINDOW_SHARE: f64 = 0.5;

/// Most folders the estimate lists, largest first.
const MAX_FOLDERS_SHOWN: usize = 5;

/// [`CHARS_PER_TOKEN`](crate::rules::brief::CHARS_PER_TOKEN) in hundredths,
/// so tokens are worked out in integers.
const CHARS_PER_TOKEN_HUNDREDTHS: u64 = 262;

/// How far the estimate may go: at most `path_cap` paths measured, and none
/// once `deadline` has passed since it began.
#[derive(Clone, Copy)]
pub(crate) struct EstimateBound {
    pub path_cap: usize,
    pub deadline: Duration,
}

/// The folder pass's own bound, for the same reasons: 500 files is more than
/// a plan names outside generated or fixture output, and three seconds is
/// about a tenth of what the hook's timeout leaves around the judge.
pub(crate) const ESTIMATE_BOUND: EstimateBound = EstimateBound {
    path_cap: 500,
    deadline: Duration::from_secs(3),
};

/// What the files a plan names, and the rules governing them, come to.
#[derive(Debug, Default, PartialEq, Serialize)]
pub(crate) struct ContextEstimate {
    /// Files the plan names that were measured.
    pub files: usize,
    /// Files the plan names that weren't there, couldn't be read, or resolve
    /// outside the repository root.
    pub missing_files: usize,
    pub file_chars: u64,
    /// Rule documents governing any of the files, each counted once.
    pub rules: usize,
    /// The brief's size for those documents: each one's characters, up to
    /// [`DEFAULT_MAX_CHARS`], the most a brief carries.
    pub rule_chars: u64,
    pub estimated_tokens: u64,
    /// The largest folders, largest first.
    pub by_folder: Vec<FolderEstimate>,
    /// Whether [`ESTIMATE_BOUND`] stopped the estimate before every path the
    /// plan names was measured, so the figures cover only those that were.
    pub partial: bool,
    /// Whether the estimate passes [`OVER_WINDOW_SHARE`] of
    /// `--context-window`. Absent without the flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_window: Option<bool>,
}

/// One folder's share of the estimate.
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct FolderEstimate {
    pub folder: String,
    pub files: usize,
    pub estimated_tokens: u64,
}

/// Estimate the context the plan's work will need in the repository at
/// `root`, governed by the rules in `rules_dir`. When the rules can't be
/// read, only the files are counted.
pub(crate) fn estimate(
    plan: &str,
    root: &Path,
    rules_dir: &Path,
    bound: EstimateBound,
) -> ContextEstimate {
    let started = Instant::now();
    let paths = Query::new(plan).all_paths();
    if paths.is_empty() {
        return ContextEstimate::default();
    }
    let index = scope::resolve_in(rules_dir, root, false)
        .ok()
        .map(|resolved| resolved.index)
        .filter(|index| !index.is_empty());
    let floor = rules_scope::effective_min_score(None, root).unwrap_or(0.0);
    estimate_paths(root, &paths, bound, started, |relative| {
        index.as_ref().map_or_else(Vec::new, |index| {
            rules_brief::governing(index, relative, floor)
                .into_iter()
                .flat_map(|decision| decision.documents)
                .map(|document| document.relative_path)
                .collect()
        })
    })
}

/// [`estimate`] over `paths`, with `governing` naming the rule documents that
/// govern a repository-relative file, as paths relative to `root` or absolute.
fn estimate_paths(
    root: &Path,
    paths: &[String],
    bound: EstimateBound,
    started: Instant,
    governing: impl Fn(&str) -> Vec<String>,
) -> ContextEstimate {
    let mut estimate = ContextEstimate::default();
    let mut measured: BTreeSet<String> = BTreeSet::new();
    let mut folders: BTreeMap<String, (usize, u64, BTreeSet<String>)> = BTreeMap::new();
    let mut rules: BTreeMap<String, u64> = BTreeMap::new();

    for (examined, path) in paths.iter().enumerate() {
        if examined == bound.path_cap || started.elapsed() >= bound.deadline {
            estimate.partial = true;
            break;
        }
        let names_a_file = Path::new(path).extension().is_some();
        let Some(relative) = rules_brief::relative_to_root(root, path) else {
            estimate.missing_files += usize::from(names_a_file);
            continue;
        };
        if measured.contains(&relative) {
            continue;
        }
        let on_disk = root.join(&relative);
        if on_disk.is_dir() || (!on_disk.exists() && !names_a_file) {
            continue;
        }
        let Some(chars) = char_count(&on_disk) else {
            estimate.missing_files += 1;
            continue;
        };
        measured.insert(relative.clone());
        estimate.files += 1;
        estimate.file_chars += chars;

        let folder = relative
            .rsplit_once('/')
            .map_or(".", |(folder, _)| folder)
            .to_string();
        let entry = folders.entry(folder).or_default();
        entry.0 += 1;
        entry.1 += chars;
        for document in governing(&relative) {
            if !rules.contains_key(&document) {
                let chars = char_count(&root.join(&document))
                    .unwrap_or(0)
                    .min(DEFAULT_MAX_CHARS as u64);
                rules.insert(document.clone(), chars);
            }
            entry.2.insert(document);
        }
    }

    estimate.rules = rules.len();
    estimate.rule_chars = rules.values().sum();
    estimate.estimated_tokens = tokens(estimate.file_chars + estimate.rule_chars);
    let mut by_folder: Vec<FolderEstimate> = folders
        .into_iter()
        .map(|(folder, (files, file_chars, documents))| {
            let rule_chars: u64 = documents.iter().map(|document| rules[document]).sum();
            FolderEstimate {
                folder,
                files,
                estimated_tokens: tokens(file_chars + rule_chars),
            }
        })
        .collect();
    by_folder.sort_by(|a, b| {
        b.estimated_tokens
            .cmp(&a.estimated_tokens)
            .then_with(|| a.folder.cmp(&b.folder))
    });
    by_folder.truncate(MAX_FOLDERS_SHOWN);
    estimate.by_folder = by_folder;
    estimate
}

impl ContextEstimate {
    /// Whether the estimate passes [`OVER_WINDOW_SHARE`] of `window` tokens.
    pub(crate) fn exceeds(&self, window: u64) -> bool {
        self.estimated_tokens as f64 > window as f64 * OVER_WINDOW_SHARE
    }

    /// The line plain output adds when the estimate passes its share of
    /// `window`, naming the largest folders as places to split the plan.
    /// `None` when it doesn't.
    pub(crate) fn split_advice(&self, window: u64) -> Option<String> {
        if !self.exceeds(window) {
            return None;
        }
        let share = (OVER_WINDOW_SHARE * 100.0).round();
        let mut line = format!(
            "Context: the files this plan names and the rules that govern them come to about {} tokens, over {share}% of the {}-token window.",
            short(self.estimated_tokens),
            short(window),
        );
        let folders: Vec<String> = self
            .by_folder
            .iter()
            .take(3)
            .map(|folder| {
                format!(
                    "{} (about {})",
                    folder.folder,
                    short(folder.estimated_tokens)
                )
            })
            .collect();
        match folders.as_slice() {
            [] => line.push_str(" Consider splitting it."),
            [only] => line.push_str(&format!(" Consider splitting it at {only}.")),
            [rest @ .., last] => line.push_str(&format!(
                " Consider splitting it at {} or {last}.",
                rest.join(", ")
            )),
        }
        Some(line)
    }
}

/// Characters in the file at `path`: by its length when it's larger than
/// [`MAX_FILE_READ_BYTES`], by reading it otherwise. `None` when it isn't a
/// file or can't be read.
fn char_count(path: &Path) -> Option<u64> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    if metadata.len() > MAX_FILE_READ_BYTES {
        return Some(metadata.len());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_FILE_READ_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).chars().count() as u64)
}

/// `chars` as estimated tokens, rounded up.
fn tokens(chars: u64) -> u64 {
    chars
        .saturating_mul(100)
        .div_ceil(CHARS_PER_TOKEN_HUNDREDTHS)
}

/// A token count for a sentence, rounded half up: exact under a thousand,
/// to a tenth of a thousand under ten thousand (`1.5k`), else in whole
/// thousands (`16k`).
fn short(tokens: u64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    let tenths = (tokens + 50) / 100;
    if tenths < 100 {
        return format!("{}.{}k", tenths / 10, tenths % 10);
    }
    format!("{}k", (tokens + 500) / 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::{tempdir, TempDir};

    use crate::testutil::{EnvGuard, ENV_MUTEX};

    /// An isolated config directory, so the score floor and the index cache
    /// never come from or go to the real `~/.actualai`.
    fn isolated_config(home: &TempDir) -> (EnvGuard, EnvGuard) {
        (
            EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap()),
            EnvGuard::remove("ACTUAL_CONFIG"),
        )
    }

    /// A checkout holding `files`, each as its contents.
    fn checkout(files: &[(&str, &str)]) -> TempDir {
        let root = tempdir().unwrap();
        for (path, contents) in files {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        root
    }

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|path| path.to_string()).collect()
    }

    fn no_rules(_: &str) -> Vec<String> {
        Vec::new()
    }

    /// [`estimate_paths`] within [`ESTIMATE_BOUND`], starting now.
    fn measure(
        root: &Path,
        paths: &[String],
        governing: impl Fn(&str) -> Vec<String>,
    ) -> ContextEstimate {
        estimate_paths(root, paths, ESTIMATE_BOUND, Instant::now(), governing)
    }

    #[test]
    fn test_estimate_counts_files_present_and_missing() {
        let root = checkout(&[
            ("services/billing/invoice.rs", "fn invoice() {}\n"),
            ("README.md", "# Billing\n"),
        ]);
        let estimate = measure(
            root.path(),
            &paths(&[
                "services/billing/invoice.rs",
                "README.md",
                "services/billing/refund.rs",
                "services/billing/new_module",
            ]),
            no_rules,
        );
        assert_eq!(estimate.files, 2);
        assert_eq!(estimate.missing_files, 1);
        assert_eq!(estimate.file_chars, 16 + 10);
        assert_eq!(estimate.rules, 0);
        assert_eq!(estimate.estimated_tokens, tokens(26));
        assert_eq!(estimate.estimated_tokens, 10);
    }

    #[test]
    fn test_estimate_counts_a_file_named_twice_once() {
        let root = checkout(&[("src/lib.rs", "pub fn a() {}\n")]);
        let absolute = root.path().join("src/lib.rs");
        let estimate = measure(
            root.path(),
            &[
                "src/lib.rs".to_string(),
                absolute.to_string_lossy().to_string(),
            ],
            no_rules,
        );
        assert_eq!(estimate.files, 1);
        assert_eq!(estimate.file_chars, 14);
    }

    #[test]
    fn test_estimate_leaves_out_a_named_folder() {
        let root = checkout(&[("services/billing/invoice.rs", "fn invoice() {}\n")]);
        let estimate = measure(root.path(), &paths(&["services/billing"]), no_rules);
        assert_eq!(estimate, ContextEstimate::default());
    }

    #[test]
    fn test_estimate_counts_a_rule_once_across_the_files_it_governs() {
        let root = checkout(&[
            ("services/billing/invoice.rs", "aaaa"),
            ("services/billing/refund.rs", "bbbb"),
            ("services/auth/token.rs", "cc"),
            (".actual/rules/billing.md", "0123456789"),
            (".actual/rules/everywhere.md", "01234"),
        ]);
        let estimate = measure(
            root.path(),
            &paths(&[
                "services/billing/invoice.rs",
                "services/billing/refund.rs",
                "services/auth/token.rs",
            ]),
            |file| {
                let mut docs = vec![".actual/rules/everywhere.md".to_string()];
                if file.starts_with("services/billing/") {
                    docs.push(".actual/rules/billing.md".to_string());
                }
                docs
            },
        );
        assert_eq!(estimate.files, 3);
        assert_eq!(estimate.file_chars, 10);
        assert_eq!(estimate.rules, 2);
        assert_eq!(estimate.rule_chars, 15);
        assert_eq!(estimate.estimated_tokens, tokens(25));
    }

    #[test]
    fn test_estimate_ranks_folders_largest_first_and_keeps_a_few() {
        let mut files: Vec<(String, String)> = (0..7)
            .map(|n| (format!("pkg{n}/main.rs"), "x".repeat(100 * (n + 1))))
            .collect();
        files.push(("main.rs".to_string(), "x".repeat(50)));
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, contents)| (path.as_str(), contents.as_str()))
            .collect();
        let root = checkout(&borrowed);
        let named: Vec<String> = files.iter().map(|(path, _)| path.clone()).collect();

        let estimate = measure(root.path(), &named, no_rules);

        let folders: Vec<&str> = estimate
            .by_folder
            .iter()
            .map(|folder| folder.folder.as_str())
            .collect();
        assert_eq!(folders, ["pkg6", "pkg5", "pkg4", "pkg3", "pkg2"]);
        assert_eq!(estimate.by_folder[0].estimated_tokens, tokens(700));
        assert_eq!(estimate.by_folder[0].files, 1);
        assert_eq!(estimate.files, 8);
    }

    #[test]
    fn test_estimate_names_a_root_file_folder_dot() {
        let root = checkout(&[("build.rs", "fn main() {}\n")]);
        let estimate = measure(root.path(), &paths(&["build.rs"]), no_rules);
        assert_eq!(estimate.by_folder[0].folder, ".");
    }

    #[test]
    fn test_estimate_refuses_paths_outside_the_root() {
        let outside = checkout(&[("secret.env", "TOKEN=abc\n")]);
        let parent = outside.path().join("repo");
        std::fs::create_dir_all(&parent).unwrap();
        let root = parent.as_path();
        let absolute = outside.path().join("secret.env");

        let estimate = measure(
            root,
            &[
                "../secret.env".to_string(),
                absolute.to_string_lossy().to_string(),
                "src/../../secret.env".to_string(),
            ],
            |_| panic!("a path outside the root is never matched"),
        );

        assert_eq!(estimate.files, 0);
        assert_eq!(estimate.missing_files, 3);
        assert_eq!(estimate.file_chars, 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_estimate_refuses_a_symlink_out_of_the_root() {
        let outside = checkout(&[("secret.env", "TOKEN=abc\n")]);
        let root = tempdir().unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.env"),
            root.path().join("linked.env"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("vendor")).unwrap();

        let estimate = measure(
            root.path(),
            &paths(&["linked.env", "vendor/secret.env"]),
            no_rules,
        );

        assert_eq!(estimate.files, 0);
        assert_eq!(estimate.missing_files, 2);
    }

    #[test]
    fn test_estimate_counts_a_large_file_by_its_length() {
        let root = tempdir().unwrap();
        let large = root.path().join("dump.sql");
        let file = std::fs::File::create(&large).unwrap();
        // Sparse: no disk is written, and a read would see only zeros.
        file.set_len(MAX_FILE_READ_BYTES * 4).unwrap();

        let estimate = measure(root.path(), &paths(&["dump.sql"]), no_rules);

        assert_eq!(estimate.files, 1);
        assert_eq!(estimate.file_chars, MAX_FILE_READ_BYTES * 4);
    }

    #[test]
    fn test_estimate_reads_the_rules_plan_check_selects_from_the_index() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = checkout(&[
            ("services/auth/oauth/token.ts", "export const sign = 1;\n"),
            (
                ".actual/rules/token-signing.md",
                "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n",
            ),
        ]);
        let rules_dir = crate::rules::rules_dir(root.path());
        let doc_chars = std::fs::read_to_string(rules_dir.join("token-signing.md"))
            .unwrap()
            .chars()
            .count() as u64;

        let estimate = estimate(
            "Change services/auth/oauth/token.ts to sign with RS256.",
            root.path(),
            &rules_dir,
            ESTIMATE_BOUND,
        );

        assert_eq!(estimate.files, 1);
        assert_eq!(estimate.rules, 1);
        assert_eq!(estimate.rule_chars, doc_chars);
        assert_eq!(estimate.by_folder[0].folder, "services/auth/oauth");
    }

    #[test]
    fn test_estimate_with_no_paths_is_empty() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = tempdir().unwrap();
        let estimate = estimate(
            "Add a caching layer.",
            root.path(),
            &root.path().join(".actual/rules"),
            ESTIMATE_BOUND,
        );
        assert_eq!(estimate, ContextEstimate::default());
    }

    #[test]
    fn test_split_advice_only_past_the_share_and_names_the_largest_folders() {
        let estimate = ContextEstimate {
            estimated_tokens: 120_000,
            by_folder: vec![
                FolderEstimate {
                    folder: "services/billing".to_string(),
                    files: 20,
                    estimated_tokens: 80_000,
                },
                FolderEstimate {
                    folder: "services/auth".to_string(),
                    files: 5,
                    estimated_tokens: 30_000,
                },
            ],
            ..ContextEstimate::default()
        };
        assert!(estimate.exceeds(200_000));
        assert!(!estimate.exceeds(240_000));
        assert_eq!(estimate.split_advice(240_000), None);
        assert_eq!(
            estimate.split_advice(200_000).unwrap(),
            "Context: the files this plan names and the rules that govern them come to about 120k tokens, over 50% of the 200k-token window. Consider splitting it at services/billing (about 80k) or services/auth (about 30k)."
        );
    }

    #[test]
    fn test_estimate_counts_a_rule_document_at_most_at_the_brief_cap() {
        let large = "r".repeat(DEFAULT_MAX_CHARS * 3);
        let root = checkout(&[
            ("services/billing/invoice.rs", "aaaa"),
            (".actual/rules/billing.md", large.as_str()),
            (".actual/rules/small.md", "0123456789"),
        ]);
        let estimate = measure(
            root.path(),
            &paths(&["services/billing/invoice.rs"]),
            |_| {
                vec![
                    ".actual/rules/billing.md".to_string(),
                    ".actual/rules/small.md".to_string(),
                ]
            },
        );
        assert_eq!(estimate.rules, 2);
        assert_eq!(estimate.rule_chars, DEFAULT_MAX_CHARS as u64 + 10);
        assert_eq!(
            estimate.by_folder[0].estimated_tokens,
            tokens(4 + DEFAULT_MAX_CHARS as u64 + 10)
        );
    }

    #[test]
    fn test_estimate_stops_at_the_path_cap_and_says_it_is_partial() {
        let root = checkout(&[("a.rs", "aa"), ("b.rs", "bb"), ("c.rs", "cc")]);
        let bound = EstimateBound {
            path_cap: 2,
            deadline: Duration::from_secs(60),
        };
        let estimate = estimate_paths(
            root.path(),
            &paths(&["a.rs", "b.rs", "c.rs"]),
            bound,
            Instant::now(),
            no_rules,
        );
        assert!(estimate.partial);
        assert_eq!(estimate.files, 2);
        assert_eq!(estimate.file_chars, 4);

        let whole = measure(root.path(), &paths(&["a.rs", "b.rs", "c.rs"]), no_rules);
        assert!(!whole.partial);
        assert_eq!(whole.files, 3);
    }

    #[test]
    fn test_estimate_stops_at_the_deadline_and_says_it_is_partial() {
        let root = checkout(&[("a.rs", "aa")]);
        let bound = EstimateBound {
            path_cap: 500,
            deadline: Duration::ZERO,
        };
        let estimate = estimate_paths(
            root.path(),
            &paths(&["a.rs"]),
            bound,
            Instant::now(),
            |_| panic!("nothing is matched past the deadline"),
        );
        assert!(estimate.partial);
        assert_eq!(estimate.files, 0);
    }

    #[test]
    fn test_tokens_round_up_in_integers_at_the_measured_ratio() {
        assert_eq!(
            CHARS_PER_TOKEN_HUNDREDTHS as f64,
            crate::rules::brief::CHARS_PER_TOKEN * 100.0
        );
        assert_eq!(tokens(0), 0);
        assert_eq!(tokens(262), 100);
        assert_eq!(tokens(263), 101);
        assert_eq!(tokens(1), 1);
    }

    #[test]
    fn test_short_rounds_half_up_to_a_tenth_under_ten_thousand() {
        assert_eq!(short(999), "999");
        assert_eq!(short(1000), "1.0k");
        assert_eq!(short(1449), "1.4k");
        assert_eq!(short(1450), "1.5k");
        assert_eq!(short(1500), "1.5k");
        assert_eq!(short(9949), "9.9k");
        assert_eq!(short(9950), "10k");
        assert_eq!(short(15_499), "15k");
        assert_eq!(short(15_500), "16k");
        assert_eq!(short(120_000), "120k");
    }
}
