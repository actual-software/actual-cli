//! `actual impl-check` — evaluate a `git diff` against the rule documents
//! that govern it.
//!
//! # Design
//!
//! `plan-check`'s implementation-stage counterpart (AK-755): the same
//! committed `.actual/rules/` corpus, the same shared pipeline
//! (`crate::cli::commands::check_engine::run_pipeline`), and the same
//! `--claude-hook` revision loop — see `plan_check`'s own module doc for the
//! full design rationale (the advisory-gate posture, the fail-open
//! conditions, the round-limit/override machinery), all of which applies
//! here unchanged. This module only differs in *what* it resolves to hand
//! the pipeline: a `git diff` instead of plan text.
//!
//! **Diff resolution has no envelope-carried source.** `plan-check
//! --claude-hook` can read `tool_input.plan` straight out of the
//! `PreToolUse` envelope, because Claude Code injects the plan there itself.
//! There is no equivalent for an implementation diff — no tool call carries
//! one — so `--claude-hook` mode here always shells out to
//! [`working_tree_diff`] in the resolved repository. Direct mode additionally
//! accepts `--diff-file` (for scripting/testing) and piped stdin, in that
//! priority order, falling back to [`working_tree_diff`] when neither is
//! given and stdin is not an explicit diff source — a TTY, or a non-terminal
//! character device such as `/dev/null` (CI, nohup, a hook with no pipe).
//! Those two are not pipes; treating them as empty stdin would skip the
//! working-tree diff and report "nothing to check" on a dirty tree. An empty
//! *pipe* is still "nothing to check," same as an empty `--diff-file` — see
//! [`resolve_direct_diff`]. A pipe is read until it closes, so stderr says
//! when one stays silent, and when an empty one left a dirty tree unchecked
//! — see [`read_stdin_diff`].
//!
//! **A turn's commits are part of the hook's diff.** Against `HEAD`, work the
//! agent committed during the turn is already in `HEAD`, so a turn that
//! commits (or commits and pushes) everything it wrote ends with an empty
//! diff and is never checked. `--claude-hook` run from a `UserPromptSubmit`
//! hook (the envelope's `hook_event_name`) checks nothing and records `HEAD`
//! in the session at the start of each turn, and the check that ends the
//! turn diffs against that commit instead — see [`resolve_turn_base`] for
//! the history it follows, what falls back to `HEAD`, and when that fallback
//! tells the user the turn's commits weren't checked. In a repository with no commit yet it records the empty
//! tree instead, kept until a fetch brings history in.
//!
//! **Untracked files are part of the default diff.** Plain `git diff HEAD`
//! only shows tracked-file changes, so an agent that only creates files
//! would produce an empty diff and skip the gate. [`working_tree_diff`]
//! copies `HEAD` into a throwaway index, `git add --intent-to-add` against
//! that index (gitignore still applies), then `git diff HEAD` — the user's
//! real index is never touched. Before the first commit the index starts
//! empty and the diff is against the empty tree. `--diff-file` and piped
//! stdin are unchanged.
//!
//! **What isn't judged is named.** A file too large to check, or not UTF-8,
//! is left out of the text the judge sees rather than failing the check, and
//! so is a nested repository or submodule, whose section of the diff carries
//! only a `Subproject commit` line and none of the files inside it. Each is
//! named in a note, and `--json` lists each with its reason (`left_out`) and
//! counts what was judged against what changed (`coverage`). A change made
//! only of such paths judged nothing, and is reported as not checked.
//!
//! **An empty diff is not a user error.** `plan-check`'s direct mode refuses
//! an empty plan outright (`resolve_direct_plan` returns
//! `ActualError::ConfigError`): a plan is something a human or agent is
//! expected to have written, so nothing at all is almost always a mistake. A
//! diff is different — the working-tree diff is legitimately empty the
//! moment the working tree matches `HEAD` and there are no untracked
//! (non-ignored) files, which is an entirely ordinary state (freshly cloned,
//! freshly committed, nothing touched yet), not a missing argument. So an
//! empty diff from *any* source here (including an explicitly empty
//! `--diff-file` or empty piped stdin, for the same uniform-treatment
//! reason) is handled as "nothing to check": direct mode
//! prints a clean, informational result and exits 0 rather than erroring,
//! and `--claude-hook` mode emits a non-blocking notice and returns, mirroring
//! exactly how `plan_check_hook::resolve_plan` returning `None` is handled in
//! `plan_check::exec_hook_checked`.
//!
//! **The revision loop needs no plan-check bootstrap.** `GovernanceSession`
//! is still one file per `(session_id, rules_dir)` so a human override
//! recorded against the conversation applies to both gates, but deny counts,
//! rounds, and clearances are per [`ArtifactKind`] — `impl-check --claude-hook`
//! run with a `session_id` no `plan-check` session has ever touched simply
//! starts from `GovernanceSession::default()`, and a session that *has* run
//! plan-check still starts impl-check with a fresh deny budget. There is
//! nothing here to wire up for that to work.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use crate::cli::args::ImplCheckArgs;
use crate::cli::commands::check_engine::{
    self, capped_read, check_json, deny_summary, direct_decision, emit, emit_status,
    finish_hook_checked, record_direct_round, record_not_checked, render_panel, run_pipeline,
    run_pipeline_filtered, HookRun, Outcome,
};
use crate::cli::commands::codex_rollout;
use crate::cli::commands::governance_session::{self, GovernanceSession, TurnStart};
use crate::cli::commands::hook_host::HookHost;
use crate::cli::commands::impl_check_hook::HookEnvelope;
use crate::cli::commands::plan_check::repo_root;
use crate::cli::ui::term_size;
use crate::error::ActualError;
use crate::rules::check::{ArtifactKind, CheckedRule};
use crate::rules::scope::DIFF_PART_BYTES;

#[cfg(feature = "telemetry")]
use crate::cli::commands::check_engine::send_governance_events;

impl ImplCheckArgs {
    /// How many parts this check may judge a diff in: see
    /// [`crate::rules::check::diff_parts_allowed`].
    fn parts_allowed(&self) -> usize {
        crate::rules::check::diff_parts_allowed(
            usize::try_from(self.max_rules).unwrap_or(usize::MAX),
        )
    }

    /// Project this command's own scalar fields into the shape
    /// [`run_pipeline`] actually consumes — see
    /// `check_engine::CheckKnobs`'s own doc for why this exists instead of
    /// `run_pipeline` depending on `PlanCheckArgs` directly.
    fn check_knobs(&self) -> check_engine::CheckKnobs<'_> {
        check_engine::CheckKnobs {
            rebuild: self.rebuild,
            limit: self.limit,
            candidates: self.candidates,
            runner: self.runner.as_ref(),
            model: self.model.as_deref(),
            default_runners: crate::cli::commands::rules_rank::DEFAULT_RUNNERS,
            rank_budget: crate::rules::scope::rank::RANK_BUDGET,
            max_rules: usize::try_from(self.max_rules).unwrap_or(usize::MAX),
            rank_sink: None,
        }
    }
}

pub fn exec(args: &ImplCheckArgs) -> Result<(), ActualError> {
    if let Some(host) = HookHost::select(args.claude_hook, args.codex_hook) {
        return exec_hook(args, host);
    }
    exec_direct(args)
}

// ── direct mode ──────────────────────────────────────────────────────────

fn exec_direct(args: &ImplCheckArgs) -> Result<(), ActualError> {
    // An earlier run's report must not stand for this one: a run that stops
    // on an error leaves no report. Only a regular file that isn't the diff
    // being checked is removed, so `/dev/stdout` or the input stay.
    if let Some(path) = &args.report {
        let is_file = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
        let is_diff = args.diff_file.as_ref().is_some_and(|diff| {
            std::fs::canonicalize(diff).ok() == std::fs::canonicalize(path).ok()
        });
        if is_file && !is_diff {
            let _ = std::fs::remove_file(path);
        }
    }
    let root = repo_root(args.repo.as_ref());
    let mut diff = match resolve_direct_diff(args, &root) {
        Ok(diff) => diff,
        Err(e @ ActualError::ConfigError(_)) if !args.selection_only => {
            return diff_unreadable(args, &e)
        }
        Err(e) => return Err(e),
    };
    if diff.text.trim().is_empty() {
        let write_res = print_nothing_to_check(args, &diff);
        // A change made only of left-out files is one nobody judged; an empty
        // one has nothing to judge, which fails only under `--strict`.
        // `--selection-only` never judges, so it keeps exit 0.
        let result = if !args.selection_only && (args.strict || !diff.left_out().is_empty()) {
            Err(ActualError::Reported(check_engine::NOT_CHECKED_EXIT))
        } else {
            Ok(())
        };
        return super::keep_answer(result, write_res);
    }
    let note = skipped_note(&diff);
    let diff_text = std::mem::take(&mut diff.text);
    let rules_dir = args
        .rules_dir
        .clone()
        .unwrap_or_else(|| crate::rules::rules_dir(&root));

    if args.selection_only {
        let report = check_engine::selection_report(
            &diff_text,
            &root,
            &rules_dir,
            &args.check_knobs(),
            ArtifactKind::Diff,
            !args.no_rank,
        )?;
        super::write_stdout(format_args!("{report}\n"))?;
        if let Some(note) = &note {
            super::write_stdout(format_args!("{note}\n"))?;
        }
        return Ok(());
    }

    #[cfg(feature = "telemetry")]
    let started = super::check_telemetry::Started::now();

    let outcome = run_pipeline(
        &diff_text,
        &root,
        &rules_dir,
        &args.check_knobs(),
        ArtifactKind::Diff,
        !args.no_rank,
        &GovernanceSession::default(),
    )?;

    let width = term_size::terminal_width();
    let report = (args.json || args.report.is_some()).then(|| ImplJson {
        check: check_json(&outcome, ArtifactKind::Diff).locate(&rules_dir, &root, Some(&diff_text)),
        skipped_files: diff.left_out(),
        left_out: diff.left_out_with_reasons(),
        // Coverage says how much of the change the rules were judged
        // against, so a run that judged nothing gives none.
        coverage: matches!(outcome, Outcome::Verdicts { .. }).then(|| diff.coverage(&diff_text)),
    });
    if let Some(report) = &report {
        // The report reads a `Value`; `--json` prints the struct itself, so
        // its keys keep their declared order.
        write_report(
            args,
            &serde_json::to_value(report)
                .expect("impl check report is serializable — this is a programmer error"),
        );
    }
    let write_res = if let (true, Some(report)) = (args.json, &report) {
        super::write_stdout(format_args!(
            "{}\n",
            serde_json::to_string_pretty(report)
                .expect("impl check report is serializable — this is a programmer error")
        ))
    } else {
        super::write_stdout(format_args!(
            "{}\n",
            render_panel(&outcome, &diff_text, &rules_dir, width, ArtifactKind::Diff)
        ))
        .and_then(|()| {
            if let Some(note) = &note {
                super::write_stdout(format_args!("{note}\n"))
            } else {
                Ok(())
            }
        })
    };

    let result = if let Outcome::Verdicts { verdicts, .. } = &outcome {
        let conflicts: Vec<&CheckedRule> = verdicts.iter().filter(|v| v.verdict.blocks()).collect();
        if !conflicts.is_empty() {
            Err(ActualError::ImplNotConforming(deny_summary(&conflicts)))
        } else {
            Ok(())
        }
    } else {
        Ok(())
    };
    let result = super::keep_answer(
        result.and_then(|()| check_engine::direct_exit(&outcome, args.strict)),
        write_res,
    );

    // Same reasoning as `plan_check::exec_direct`'s identical block: only
    // `Outcome::Verdicts` is a real governance decision, and
    // `RequiresDecision` maps to `warn` here via `verdict.blocks()`.
    if let Outcome::Verdicts {
        verdicts, partial, ..
    } = &outcome
    {
        let decision = direct_decision(verdicts, partial.is_some());
        record_direct_round(ArtifactKind::Diff, &rules_dir, decision, verdicts);
        #[cfg(feature = "telemetry")]
        {
            let warn_reasons =
                super::check_telemetry::direct_warn_reasons(verdicts, partial.is_some());
            let exit_code = result.as_ref().err().map(|e| e.exit_code()).unwrap_or(0);
            let violations: Vec<(&str, &str, crate::api::types::PlanGovernanceDecision)> = verdicts
                .iter()
                .filter(|v| !v.verdict.passes())
                .map(|v| {
                    (
                        v.rule_id.as_str(),
                        v.doc_slug.as_str(),
                        crate::telemetry::plan_governance::rule_decision(
                            v.verdict,
                            v.verdict.blocks(),
                        ),
                    )
                })
                .collect();
            let action = super::check_telemetry::Action {
                kind: ArtifactKind::Diff,
                hook: false,
                session_id: None,
                agent_id: None,
                started,
            };
            super::check_telemetry::report(&action, decision, &warn_reasons, Vec::new());
            send_governance_events(
                "impl-check",
                &root,
                started.instant,
                decision,
                exit_code,
                &violations,
                None,
            );
        }
    }

    result
}

/// A diff that couldn't be read is a check that couldn't run: `--json` says
/// so as `not_checked`, a panel run shows the error, and both exit
/// [`check_engine::NOT_CHECKED_EXIT`] rather than a conflict's 1.
fn diff_unreadable(args: &ImplCheckArgs, error: &ActualError) -> Result<(), ActualError> {
    let report = diff_unreadable_report(error);
    write_report(args, &report);
    let written = if args.json {
        super::write_stdout(format_args!("{report}\n"))
    } else {
        eprintln!(
            "{}",
            super::render_error(error, term_size::terminal_width())
        );
        Ok(())
    };
    super::keep_answer(
        Err(ActualError::Reported(check_engine::NOT_CHECKED_EXIT)),
        written,
    )
}

/// The `--json` result for a diff that couldn't be read.
fn diff_unreadable_report(error: &ActualError) -> serde_json::Value {
    let detail = match error {
        ActualError::ConfigError(msg) => msg.clone(),
        other => other.to_string(),
    };
    serde_json::json!({
        "status": "not_checked",
        "reason": "diff_unreadable",
        "detail": detail,
        "documents_selected": 0,
    })
}

/// The `--json` result when there is nothing to judge. When everything was
/// left out, `skipped_files` names each path, `left_out` gives its reason,
/// and `coverage` counts them, with none judged.
fn not_checked_report(diff: &Diff) -> serde_json::Value {
    let skipped = diff.left_out();
    let mut report = serde_json::json!({
        "status": "not_checked",
        "reason": if skipped.is_empty() { "empty_diff" } else { "files_skipped" },
        "detail": if skipped.is_empty() {
            "the diff is empty -- nothing to check"
        } else if diff.too_large_files.len() == skipped.len() {
            "every changed file is too large to check"
        } else {
            "every changed path was left out of the check"
        },
        "documents_selected": 0,
    });
    if !skipped.is_empty() {
        report["skipped_files"] = serde_json::json!(skipped);
        report["left_out"] = serde_json::json!(diff.left_out_with_reasons());
        report["coverage"] = serde_json::json!(diff.coverage(&diff.text));
    }
    report
}

/// Print the "nothing to check" result for an empty diff: not an error (see
/// the module doc), just a clean, exit-0 report distinct from
/// `Outcome::NothingApplies` (which means "rules exist, but none apply to
/// this material" — a different fact than "there is no material at all").
fn print_nothing_to_check(args: &ImplCheckArgs, diff: &Diff) -> Result<(), ActualError> {
    let report = not_checked_report(diff);
    write_report(args, &report);
    if args.json {
        return super::write_stdout(format_args!("{report}\n"));
    }
    let width = term_size::terminal_width();
    let panel = crate::cli::ui::panel::Panel::titled("Implementation check").separator();
    let panel = match skipped_note(diff) {
        Some(note) => panel.wrapped(&note),
        None => panel.line("Nothing to check: the diff is empty."),
    };
    super::write_stdout(format_args!("{}\n", panel.render(width)))
}

/// Write `--report`'s Markdown for `report`, the value `--json` prints, when
/// the run asked for one. A report that can't be written is said on stderr
/// and leaves the exit code the check's own: the check ran, and a job that
/// publishes the file finds it missing.
fn write_report(args: &ImplCheckArgs, report: &serde_json::Value) {
    let Some(path) = &args.report else { return };
    if let Err(error) = std::fs::write(path, super::check_report::markdown(report)) {
        eprintln!(
            "warning: couldn't write the report to {}: {error}",
            path.display()
        );
    }
}

/// Direct mode's `--json`: the check, and beside it what the diff left out
/// and how much of the change was judged.
///
/// `skipped_files` lists the paths left out, as it always has; `left_out`
/// lists the same paths in the same order, each with its
/// [`LeftOutReason`]. Both are absent when nothing was left out.
/// `coverage` is present when the judge ran, and absent for `no_rules_apply`,
/// `no_runner` and `check_failed`: see [`Coverage`].
#[derive(serde::Serialize)]
struct ImplJson<'a> {
    #[serde(flatten)]
    check: check_engine::CheckJson,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped_files: Vec<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    left_out: Vec<LeftOut<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<Coverage>,
}

/// The diff text for direct-mode use: `--diff-file`, then an explicit stdin
/// source (a pipe or redirected file), then [`working_tree_diff`] in the
/// resolved repo root.
///
/// Stdin is *not* an explicit source just because it fails
/// [`IsTerminal`]. `/dev/null` (and other non-terminal character devices)
/// also fail that check, and reading them yields immediate EOF — which this
/// command would otherwise treat as an empty diff and skip the working-tree
/// diff, a silent pass in CI, nohup, and hooks that attach stdin to
/// `/dev/null`. A real pipe or redirected file is not a character device;
/// those still count as the diff, including an empty one. A TTY is skipped
/// so an interactive run does not block waiting for a keyboard that will
/// never supply a diff. A pipe left open and silent still blocks; see
/// [`read_stdin_diff`] for what stderr says then.
///
/// An empty result is "nothing to check," not an error — see the module doc
/// for why, unlike `plan_check::resolve_direct_plan`'s treatment of an empty
/// plan.
fn resolve_direct_diff(args: &ImplCheckArgs, root: &Path) -> Result<Diff, ActualError> {
    let diff = if let Some(path) = &args.diff_file {
        let file = std::fs::File::open(path).map_err(ActualError::IoError)?;
        read_diff(file, &path.display().to_string())?
    } else if let Some(base) = &args.base {
        working_tree_diff_from(root, &branch_start(root, base)?)?
    } else if stdin_is_explicit_diff_source() {
        read_stdin_diff(root)?
    } else {
        working_tree_diff(root)?
    };
    Ok(diff.fit_parts(args.parts_allowed()))
}

/// How long stdin may stay silent before [`read_stdin_diff`] says it is
/// waiting.
const STDIN_WAIT_NOTE_AFTER: std::time::Duration = std::time::Duration::from_secs(3);

/// Read the diff from stdin, which is read until it closes. A pipe a script or
/// agent leaves open and never writes to would otherwise look frozen, so
/// after [`STDIN_WAIT_NOTE_AFTER`] with nothing yet, stderr says what it waits
/// for. An empty pipe stays "nothing to check", but when the working tree
/// has changes, stderr says they weren't checked.
fn read_stdin_diff(root: &Path) -> Result<Diff, ActualError> {
    use std::io::{BufRead, Write};
    let (first_input, waiting) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            waiting.recv_timeout(STDIN_WAIT_NOTE_AFTER)
        {
            let _ = writeln!(
                std::io::stderr(),
                "Waiting for a diff on stdin. To check your uncommitted changes instead, run the same command with `< /dev/null` added."
            );
        }
    });
    let mut stdin = std::io::stdin().lock();
    // Returns once the first bytes or the end arrive; `read_diff` reads them
    // from the lock's buffer.
    let first = stdin.fill_buf().map(|_| ()).map_err(ActualError::IoError);
    drop(first_input);
    first?;
    let diff = read_diff(stdin, "stdin")?;
    if diff.text.trim().is_empty() && working_tree_is_clean(root) == Some(false) {
        let _ = writeln!(
            std::io::stderr(),
            "Nothing came in on stdin, so your uncommitted changes weren't checked. To check them, run the same command with `< /dev/null` added."
        );
    }
    Ok(diff)
}

/// Whether `git status` lists no change and no untracked file, leaving out
/// the rules folder as [`working_tree_diff`] does, so a clean tree has an
/// empty diff too. `None` when `git status` fails.
fn working_tree_is_clean(root: &Path) -> Option<bool> {
    let not_rules = format!(":(exclude,literal){}", crate::rules::RULES_DIR_NAME);
    git_command(root, None)
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            not_rules.as_str(),
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| output.stdout.is_empty())
}

/// True when stdin is a pipe or redirected file the caller supplied as the
/// diff. False for a TTY and for a non-terminal character device (`/dev/null`
/// in CI): neither is an explicit diff, so [`resolve_direct_diff`] falls
/// through to [`working_tree_diff`].
fn stdin_is_explicit_diff_source() -> bool {
    is_explicit_diff_source(std::io::stdin().is_terminal(), stdin_is_char_device())
}

fn is_explicit_diff_source(is_terminal: bool, is_char_device: bool) -> bool {
    !is_terminal && !is_char_device
}

/// Whether stdin itself is a character device. A TTY is one; so is
/// `/dev/null`. Callers that already know stdin is not a TTY use this to
/// tell "no input attached" apart from a pipe.
fn stdin_is_char_device() -> bool {
    #[cfg(unix)]
    {
        use std::mem::ManuallyDrop;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileTypeExt;
        use std::os::unix::io::FromRawFd;

        let fd = std::io::stdin().as_raw_fd();
        // SAFETY: stdin stays open for the process lifetime. `ManuallyDrop`
        // keeps `File`'s destructor from closing that fd after `metadata`.
        let file = ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
        file.metadata()
            .map(|m| m.file_type().is_char_device())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// The default diff: working tree vs `HEAD`, including untracked files that
/// gitignore would not hide.
///
/// Plain `git diff HEAD` cannot see new files, and an implementation gate
/// that misses those is a hole — agents create files more often than they
/// edit tracked ones. Copying `HEAD` into a throwaway `GIT_INDEX_FILE` and
/// `git add --intent-to-add` against *that* index makes those files show up
/// as new-file hunks without touching the user's real index (a crash here
/// must not leave `git add -N` entries behind in the repo they are checking).
///
/// Read through [`read_diff`], so files too large to check are left out and
/// named rather than failing the whole diff. Synchronous, deliberately: this
/// is a local git operation with no network involved, unlike this repo's
/// async git-remote calls in `advisor.rs` / `sync/cache.rs`.
fn working_tree_diff(root: &Path) -> Result<Diff, ActualError> {
    working_tree_diff_from(root, "HEAD")
}

/// A diff to judge, and what was left out of it: files whose changes were too
/// large to check or are not UTF-8, repositories with no commit, and
/// repositories inside the working tree that the diff records only by their
/// commit.
#[derive(Debug, Default)]
pub(super) struct Diff {
    pub text: String,
    /// Paths from the too-large files' `diff --git` headers, in diff order.
    pub too_large_files: Vec<String>,
    /// Paths of files whose changes are not valid UTF-8, in diff order.
    pub not_utf8: Vec<String>,
    /// Paths of repositories inside the working tree that have no commit,
    /// which git cannot add.
    pub no_commit: Vec<String>,
    /// Paths of nested repositories and submodules, in diff order. Git
    /// records each as a gitlink (mode `160000`): its section carries only a
    /// `Subproject commit` line, never the files inside it, so there is
    /// nothing in it to judge. See [`is_gitlink`].
    pub gitlinks: Vec<String>,
    /// The gitlinks' sections, in diff order: not judged, but read by
    /// [`Diff::digest`], so a submodule moved to another commit is a change.
    pub gitlink_text: String,
    /// Whether a file was left out for the size of the whole diff, rather
    /// than only for its own.
    pub too_large: bool,
}

/// Why a path was left out of the check, as `--json`'s `left_out` names it.
/// Each reason is one list on [`Diff`], and [`Diff::left_out_with_reasons`]
/// chains them in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum LeftOutReason {
    /// The file's changes, or the whole diff, were too large to check.
    TooLarge,
    /// The file's changes are not valid UTF-8 text.
    NotUtf8,
    /// A repository inside the working tree with no commit, which git
    /// cannot add.
    NoCommit,
    /// A nested repository or submodule: the diff carries only its commit.
    NestedRepository,
}

impl LeftOutReason {
    /// The name `--json` gives the reason.
    fn as_str(self) -> &'static str {
        match self {
            LeftOutReason::TooLarge => "too_large",
            LeftOutReason::NotUtf8 => "not_utf8",
            LeftOutReason::NoCommit => "no_commit",
            LeftOutReason::NestedRepository => "nested_repository",
        }
    }
}

/// One path left out of the check, and why, in `--json`'s `left_out`.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct LeftOut<'a> {
    path: &'a str,
    reason: LeftOutReason,
}

/// How much of a change was handed to the judge, in `--json`'s `coverage`.
///
/// Both counts are of `diff --git` sections, the way [`read_diff`] and
/// [`Diff::fit_parts`] split a diff, so a path changed in two sections (a
/// file replaced by a submodule) counts twice. `judged_files` is the
/// sections left in the text the rules were checked against;
/// `changed_files` is those plus every path left out (see
/// [`Diff::left_out`]). Whether the rules were then judged at all, and all
/// of them, is `status` and `partial`, not this. Line counts are not given:
/// a file too large to check is dropped as it is read, before its lines can
/// be counted.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct Coverage {
    changed_files: usize,
    judged_files: usize,
}

impl Diff {
    /// Every path left out, whatever the reason.
    fn left_out(&self) -> Vec<&str> {
        let entries = self.left_out_with_reasons();
        entries.into_iter().map(|entry| entry.path).collect()
    }

    /// Every path left out, each with its reason, in the order of
    /// [`LeftOutReason`].
    fn left_out_with_reasons(&self) -> Vec<LeftOut<'_>> {
        fn with(paths: &[String], reason: LeftOutReason) -> impl Iterator<Item = LeftOut<'_>> {
            paths.iter().map(move |path| LeftOut { path, reason })
        }
        with(&self.too_large_files, LeftOutReason::TooLarge)
            .chain(with(&self.not_utf8, LeftOutReason::NotUtf8))
            .chain(with(&self.no_commit, LeftOutReason::NoCommit))
            .chain(with(&self.gitlinks, LeftOutReason::NestedRepository))
            .collect()
    }

    /// A key over the paths left out of the check, each with its reason,
    /// or `None` when nothing was left out. Two rounds that leave out the
    /// same set have the same key, in whatever order the diff lists them
    /// and whatever else changed.
    pub(super) fn left_out_key(&self) -> Option<String> {
        let mut entries: Vec<(&str, &str)> = self
            .left_out_with_reasons()
            .iter()
            .map(|entry| (entry.reason.as_str(), entry.path))
            .collect();
        if entries.is_empty() {
            return None;
        }
        entries.sort_unstable();
        // A path can hold a tab or a newline, never a NUL.
        let mut material = String::new();
        for (reason, path) in entries {
            material.push_str(reason);
            material.push('\0');
            material.push_str(path);
            material.push('\0');
        }
        Some(governance_session::content_digest(&material))
    }

    /// How much of the change `judged` holds, the text taken from
    /// [`Self::text`] for the judge: see [`Coverage`].
    fn coverage(&self, judged: &str) -> Coverage {
        let judged_files = crate::rules::scope::diff_sections(judged)
            .iter()
            .filter(|(section, _)| section.starts_with("diff --git "))
            .count();
        Coverage {
            changed_files: judged_files + self.left_out().len(),
            judged_files,
        }
    }

    /// The digest that tells this change from another: of [`Self::text`]
    /// alone when nothing was left out, as before anything could be; else of
    /// the text, each path left out with its reason in
    /// [`Self::left_out_with_reasons`]'s order, and the gitlinks' sections.
    /// The text alone would read a turn that only moves a submodule, or only
    /// leaves out another file, as the same change as before. A file already
    /// left out that changes again keeps its path and reason, so it doesn't
    /// change the digest.
    pub(super) fn digest(&self) -> String {
        let left_out = self.left_out_with_reasons();
        if left_out.is_empty() {
            return governance_session::content_digest(&self.text);
        }
        let mut material = self.text.clone();
        material.push_str("\0left out\0");
        for entry in &left_out {
            material.push_str(entry.reason.as_str());
            material.push('\t');
            material.push_str(entry.path);
            material.push('\n');
        }
        material.push('\0');
        material.push_str(&self.gitlink_text);
        governance_session::content_digest(&material)
    }

    /// Leave out the largest files until the diff is judged in at most
    /// `max_parts` [`DIFF_PART_BYTES`] parts, which keeps the judge's calls
    /// within its deadline (see [`crate::rules::check::diff_parts_allowed`]).
    pub(super) fn fit_parts(self, max_parts: usize) -> Diff {
        use crate::rules::scope::{leave_out_largest, part_count};
        let (text, left_out) = leave_out_largest(&self.text, |lens| {
            part_count(lens, DIFF_PART_BYTES) <= max_parts
        });
        let too_large = self.too_large || !left_out.is_empty();
        let mut too_large_files = self.too_large_files;
        too_large_files.extend(left_out.iter().map(|line| header_path(line.as_bytes())));
        Diff {
            text,
            too_large_files,
            too_large,
            ..self
        }
    }
}

/// The most diff `impl-check` holds in memory while it reads; past it, the
/// largest files are left out as it reads. How much it judges is set after
/// reading: at most [`crate::rules::check::diff_parts_allowed`] parts of
/// [`DIFF_PART_BYTES`], which [`Diff::fit_parts`] enforces.
const MAX_DIFF_BYTES: usize = 1024 * 1024;

/// Read a diff, keeping it within [`MAX_DIFF_BYTES`] by leaving out whole
/// files instead of refusing it: one lockfile or generated file must not stop
/// the rest of the change from being checked. A file whose text is not UTF-8
/// is left out the same way, and so named, as is a nested repository or
/// submodule ([`is_gitlink`]), whose section holds nothing to judge. Neither
/// counts against the budget. A file over [`DIFF_PART_BYTES`]
/// by itself, too large for one judge call, goes as soon as it is; otherwise,
/// as each file ends, the largest files go until the rest fits. Streamed, so
/// no more than about twice the limit is held at once. Text before the first
/// `diff --git` header belongs to no file; when it alone is over
/// [`DIFF_PART_BYTES`] or is not UTF-8, this errors.
fn read_diff<R: Read>(reader: R, source: &str) -> Result<Diff, ActualError> {
    use std::collections::BinaryHeap;
    use std::io::BufRead;
    const HEADER: &[u8] = b"diff --git ";
    let cap = MAX_DIFF_BYTES;
    let part = DIFF_PART_BYTES;
    let over = || {
        ActualError::ConfigError(format!(
            "{source} can't be checked: it has over {} KiB of text before its first `diff --git` line. Pass the output of `git diff`, or a smaller diff",
            part / 1024
        ))
    };
    let mut too_large = false;
    let mut reader = std::io::BufReader::new(reader);
    let mut preamble = Vec::new();
    // Each file section's path and what became of it.
    let mut files: Vec<(String, Section)> = Vec::new();
    // The kept sections read in full, largest on top.
    let mut finished = BinaryHeap::new();
    // Bytes kept in the preamble and finished sections.
    let mut kept = 0usize;
    // Drop the largest finished sections until what is kept fits.
    let settle = |files: &mut Vec<(String, Section)>,
                  finished: &mut BinaryHeap<(usize, usize)>,
                  kept: &mut usize,
                  too_large: &mut bool|
     -> Result<(), ActualError> {
        // A section that isn't UTF-8, or is a gitlink, is left out before it
        // counts against the budget, so it can't push a valid file out.
        let last = files.len().wrapping_sub(1);
        if let Some((_, section @ Section::Reading(_))) = files.last_mut() {
            let Section::Reading(bytes) = std::mem::replace(section, Section::NotUtf8) else {
                unreachable!()
            };
            if let Ok(text) = String::from_utf8(bytes) {
                if is_gitlink(&text) {
                    *section = Section::Gitlink(text);
                    return Ok(());
                }
                finished.push((text.len(), last));
                *kept += text.len();
                *section = Section::Text(text);
            }
        }
        while *kept > cap {
            let (len, i) = finished.pop().ok_or_else(over)?;
            files[i].1 = Section::TooLarge;
            *kept -= len;
            *too_large = true;
        }
        Ok(())
    };
    let mut chunk = Vec::new();
    let mut line_start = true;
    loop {
        chunk.clear();
        // A bounded chunk, so one enormous line is never buffered whole.
        let n = (&mut reader)
            .take(64 * 1024)
            .read_until(b'\n', &mut chunk)
            .map_err(ActualError::IoError)?;
        if n == 0 {
            break;
        }
        if line_start && chunk.starts_with(HEADER) {
            if files.is_empty() {
                kept = preamble.len();
            }
            settle(&mut files, &mut finished, &mut kept, &mut too_large)?;
            files.push((header_path(&chunk), Section::Reading(Vec::new())));
        }
        line_start = chunk.ends_with(b"\n");
        match files.last_mut() {
            None if preamble.len() + n > part => return Err(over()),
            None => preamble.extend_from_slice(&chunk),
            Some((_, slot)) => {
                if let Section::Reading(bytes) = slot {
                    bytes.extend_from_slice(&chunk);
                    if bytes.len() > part {
                        *slot = Section::TooLarge;
                    }
                }
            }
        }
    }
    if files.is_empty() {
        kept = preamble.len();
    }
    settle(&mut files, &mut finished, &mut kept, &mut too_large)?;
    let mut text = String::from_utf8(preamble)
        .map_err(|_| ActualError::ConfigError(format!("{source} is not valid UTF-8")))?;
    let mut skipped = Vec::new();
    let mut not_utf8 = Vec::new();
    let mut gitlinks = Vec::new();
    let mut gitlink_text = String::new();
    for (path, section) in files {
        match section {
            Section::Text(section) => text.push_str(&section),
            Section::NotUtf8 => not_utf8.push(path),
            Section::Gitlink(section) => {
                gitlinks.push(path);
                gitlink_text.push_str(&section);
            }
            Section::TooLarge | Section::Reading(_) => skipped.push(path),
        }
    }
    Ok(Diff {
        text,
        too_large_files: skipped,
        not_utf8,
        gitlinks,
        gitlink_text,
        too_large,
        ..Diff::default()
    })
}

/// One file's part of a diff while [`read_diff`] reads it.
enum Section {
    Reading(Vec<u8>),
    Text(String),
    TooLarge,
    NotUtf8,
    Gitlink(String),
}

/// Whether a file's section of a diff is a gitlink: a nested repository with
/// a commit, or a submodule, added, removed or moved to another commit. Two
/// things must hold. The header, before the first `@@` line, says mode
/// `160000` (`new file mode 160000`, `deleted file mode 160000`,
/// `new mode 160000`, or the mode at the end of the `index` line), and its
/// other lines are only the mode, `index`, `---` and `+++` lines git writes.
/// And it has hunks, every line of which is a bare `@@ -a,b +c,d @@` line or
/// an added or removed `Subproject commit <hash>` line, which is all git
/// writes for one. A section that says `160000` but carries anything else,
/// as a hand-made diff can, is judged like any file, and so is a header
/// without modes.
fn is_gitlink(section: &str) -> bool {
    let header: Vec<&str> = section
        .lines()
        .skip(1)
        .take_while(|line| !line.starts_with("@@"))
        .collect();
    let header_says_so = header.iter().any(|line| {
        matches!(
            *line,
            "new file mode 160000" | "deleted file mode 160000" | "new mode 160000"
        ) || (line.starts_with("index ") && line.ends_with(" 160000"))
    });
    let header_is_git_s = header.iter().all(|line| {
        [
            "old mode ",
            "new mode ",
            "new file mode ",
            "deleted file mode ",
            "index ",
            "--- ",
            "+++ ",
        ]
        .iter()
        .any(|start| line.starts_with(start))
    });
    // `@@ -1 +1 @@`, `@@ -0,0 +1 @@`: ranges only, with no text after them.
    let hunk_header = |line: &str| {
        let range = |part: Option<&str>, sign: char| {
            part.and_then(|part| part.strip_prefix(sign))
                .is_some_and(|range| {
                    !range.is_empty()
                        && range.split(',').count() <= 2
                        && range
                            .split(',')
                            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
        };
        let mut parts = line.split(' ');
        parts.next() == Some("@@")
            && range(parts.next(), '-')
            && range(parts.next(), '+')
            && parts.next() == Some("@@")
            && parts.next().is_none()
    };
    let commit_line = |line: &str| {
        let hash = line
            .strip_prefix(['+', '-'])
            .and_then(|rest| rest.strip_prefix("Subproject commit "))
            .map(|hash| hash.strip_suffix("-dirty").unwrap_or(hash));
        hash.is_some_and(|hash| {
            (7..=64).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit())
        })
    };
    let mut hunks = section
        .lines()
        .skip_while(|line| !line.starts_with("@@"))
        .peekable();
    let has_hunks = hunks.peek().is_some();
    header_says_so
        && header_is_git_s
        && has_hunks
        && hunks.all(|line| hunk_header(line) || commit_line(line))
}

/// The file a `diff --git` line names: the one name both sides share, read
/// the way rule selection reads it, or a rename's new side.
fn header_path(line: &[u8]) -> String {
    let line = String::from_utf8_lossy(line);
    let names = line
        .trim_end_matches(['\n', '\r'])
        .trim_start_matches("diff --git ");
    if let Some(path) = crate::rules::scope::index::same_name_both_sides(names) {
        return path;
    }
    let new = match (names.rfind(" \"b/"), names.rfind(" b/")) {
        (Some(i), _) | (None, Some(i)) => &names[i + 1..],
        (None, None) => names,
    };
    let path = crate::rules::git_path::unquote(new).unwrap_or_else(|| new.to_string());
    path.strip_prefix("b/").unwrap_or(&path).to_string()
}

/// What to tell the user about files [`read_diff`] or [`Diff::fit_parts`]
/// left out, if any: a sentence for each reason.
fn skipped_note(diff: &Diff) -> Option<String> {
    let size = if diff.too_large {
        left_out_note(
            &diff.too_large_files,
            "This change is too large to check in full against your rules, so this file was left out.",
            "This change is too large to check in full against your rules, so these files were left out.",
        )
    } else {
        left_out_note(
            &diff.too_large_files,
            "The changes to this file are too large to check against your rules, so it was left out.",
            "The changes to these files are too large to check against your rules, so they were left out.",
        )
    };
    let text = left_out_note(
        &diff.not_utf8,
        "This file is not valid UTF-8 text, so it was left out.",
        "These files are not valid UTF-8 text, so they were left out.",
    );
    let no_commit = left_out_note(
        &diff.no_commit,
        "Git found no commit in this nested repository, so it was left out.",
        "Git found no commit in these nested repositories, so they were left out.",
    );
    let repositories = left_out_note(
        &diff.gitlinks,
        "This folder is a repository of its own, so the changes inside it weren't checked.",
        "These folders are repositories of their own, so the changes inside them weren't checked.",
    );
    let sentences: Vec<String> = [size, text, no_commit, repositories]
        .into_iter()
        .flatten()
        .collect();
    (!sentences.is_empty()).then(|| sentences.join("\n"))
}

/// The note for a session already told which paths were left out: how
/// many still are, without naming them again.
fn left_out_again_note(diff: &Diff) -> Option<String> {
    let count = diff.left_out_with_reasons().len();
    match count {
        0 => None,
        1 => Some(
            "1 path is still left out of the check, as named earlier in this session.".to_string(),
        ),
        n => Some(format!(
            "{n} paths are still left out of the check, as named earlier in this session."
        )),
    }
}

/// Why `paths` were left out, then which to review: ten names, then a count.
fn left_out_note(paths: &[String], one: &str, many: &str) -> Option<String> {
    const SHOWN: usize = 10;
    if paths.is_empty() {
        return None;
    }
    let mut names = paths
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > SHOWN {
        names.push_str(&format!(", and {} more", paths.len() - SHOWN));
    }
    let (why, pronoun) = if paths.len() == 1 {
        (one, "it")
    } else {
        (many, "them")
    };
    Some(format!("{why} Review {pronoun} yourself: {names}"))
}

/// [`working_tree_diff`] against `base` instead of `HEAD`. The throwaway
/// index still starts from `HEAD`, so a file committed since `base` is
/// tracked there and shows up as added, and one deleted since as deleted.
///
/// `.actual/rules/` is left out: `actual adr refresh` rewrites it from the
/// repository's decisions, and its files are the rules the diff is judged
/// against, not part of the change. Only the `git diff` call leaves it out:
/// given to `git add` as well, an exclude that names a gitignored path, as
/// `.actual` is under a `.gitignore` line such as `.actual/` or `*.actual`,
/// makes it fail, where `git add .` alone skips ignored files.
///
/// On a branch with no commit yet there is no `HEAD` to start from, so the
/// throwaway index starts empty and the diff is against the empty tree: the
/// whole working tree is the change. A branch whose commit is missing is a
/// damaged repository, not a new one, and still fails.
pub(super) fn working_tree_diff_from(root: &Path, base: &str) -> Result<Diff, ActualError> {
    let tmp = tempfile::tempdir().map_err(ActualError::IoError)?;
    let index = tmp.path().join("index");
    let not_rules = format!(":(exclude,literal){}", crate::rules::RULES_DIR_NAME);
    let unborn = head_is_unborn(root)?;
    let empty_tree;
    let base = if unborn && base == "HEAD" {
        empty_tree = empty_tree_id(root)?;
        empty_tree.as_str()
    } else {
        base
    };
    let start = if unborn { "--empty" } else { "HEAD" };
    let read_tree = format!("git read-tree {start}");
    git_ok(root, Some(&index), &["read-tree", start], &read_tree)?;
    let no_commit = add_intent_to_add(root, &index)?;

    let mut child = git_command(root, Some(&index))
        .args([
            "diff",
            "--no-ext-diff",
            // Pinned so a user's diff.context can't move the hunk bounds a
            // report-use claim's line tolerance stays within.
            "--unified=3",
            "--inter-hunk-context=0",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            // Pinned so a user's diff.submodule can't turn a nested
            // repository into a line `is_gitlink` doesn't know, or inline
            // its files as if they were this repository's.
            "--submodule=short",
            base,
            "--",
            not_rules.as_str(),
        ])
        .spawn()
        .map_err(ActualError::IoError)?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let diff = match read_diff(stdout, "working-tree diff") {
        Ok(diff) => diff,
        Err(e) => {
            // Unreadable: git may still be writing. Stop it and reap it
            // rather than leaving a zombie behind the error.
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    let status = child.wait().map_err(ActualError::IoError)?;
    if !status.success() {
        return Err(ActualError::ConfigError(format!(
            "working-tree diff failed in {}: {}",
            root.display(),
            stderr.trim()
        )));
    }
    Ok(Diff { no_commit, ..diff })
}

/// `git add --intent-to-add` for the working tree, leaving out the
/// repositories inside it that have no commit, which are returned to be named.
/// Git 2.52 and older refuse the add over such a repository, and 2.53 and
/// newer accept it and then fail the diff, so they are found first rather than
/// from a refusal.
fn add_intent_to_add(root: &Path, index: &Path) -> Result<Vec<String>, ActualError> {
    let no_commit = repositories_without_commit(root, index);
    let mut args = vec!["add", "--intent-to-add", "--", "."];
    let excluded: Vec<String> = no_commit
        .iter()
        .map(|path| format!(":(exclude,literal){path}"))
        .collect();
    args.extend(excluded.iter().map(String::as_str));
    git_ok(root, Some(index), &args, "git add --intent-to-add")?;
    // One among the rules is out of the diff anyway, so it isn't named.
    let rules = format!("{}/", crate::rules::RULES_DIR_NAME);
    let outside_rules = |path: &String| !format!("{path}/").starts_with(&rules);
    Ok(no_commit.into_iter().filter(outside_rules).collect())
}

/// The repositories inside the working tree that have no commit. Git lists
/// each as one untracked entry ending in `/`. One whose `HEAD` git can't read
/// for another reason is listed too, so the note says git found no commit.
fn repositories_without_commit(root: &Path, index: &Path) -> Vec<String> {
    let Ok(listing) = git_command(root, Some(index))
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()
    else {
        return Vec::new();
    };
    let has_commit = |dir: &str| {
        git_command(&root.join(dir), None)
            .args(["rev-parse", "--quiet", "--verify", "HEAD"])
            .output()
            .is_ok_and(|output| output.status.success())
    };
    listing
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|entry| std::str::from_utf8(entry.strip_suffix(b"/")?).ok())
        .filter(|dir| !has_commit(dir))
        .map(str::to_string)
        .collect()
}

/// True when `HEAD` names a branch that has no commit yet: a new repository,
/// or a branch made with `git checkout --orphan`. Only that exact answer
/// counts (`rev-parse -q --verify HEAD` exits 1 and `HEAD` is a branch name),
/// so a broken ref or a git that fails to run reads as born and fails later.
fn head_is_unborn(root: &Path) -> Result<bool, ActualError> {
    let status = |args: &[&str]| {
        git_command(root, None)
            .args(args)
            .output()
            .map(|output| output.status)
            .map_err(ActualError::IoError)
    };
    Ok(
        status(&["rev-parse", "-q", "--verify", "HEAD"])?.code() == Some(1)
            && status(&["symbolic-ref", "-q", "HEAD"])?.success(),
    )
}

/// The commit `--base <base>` diffs against: where `HEAD`'s history parted
/// from `base`, as `git diff base...` finds it. A base branch that has moved on
/// since would otherwise read as this branch undoing its newer commits. A
/// commit `HEAD` already holds, such as `HEAD~3`, is its own start.
///
/// `base` has to name a commit, so a mistyped one is an error here rather than
/// whatever git makes of it.
fn branch_start(root: &Path, base: &str) -> Result<String, ActualError> {
    let id = |args: &[&str]| -> Result<Option<String>, ActualError> {
        let output = git_command(root, None)
            .args(args)
            .output()
            .map_err(ActualError::IoError)?;
        let id = String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        Ok((output.status.success() && is_object_id(&id)).then_some(id))
    };
    let commit = format!("{base}^{{commit}}");
    let Some(tip) = id(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &commit,
    ])?
    else {
        return Err(ActualError::ConfigError(format!(
            "--base `{base}` is not a branch, tag or commit in {}",
            root.display()
        )));
    };
    // With no commit on this branch yet, there is no shared history to find.
    if head_is_unborn(root)? {
        return Ok(tip);
    }
    id(&["merge-base", &tip, "HEAD"])?.ok_or_else(|| {
        ActualError::ConfigError(format!(
            "--base `{base}` shares no commit with HEAD in {}. In a shallow clone, fetch more \
             history first, such as with `git fetch --unshallow`",
            root.display()
        ))
    })
}

/// The empty tree's id in the repository's object format (SHA-1 or SHA-256).
fn empty_tree_id(root: &Path) -> Result<String, ActualError> {
    let output = git_command(root, None)
        .args(["hash-object", "-t", "tree", "--stdin"])
        .output()
        .map_err(ActualError::IoError)?;
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && is_object_id(&id) {
        Ok(id)
    } else {
        Err(ActualError::ConfigError(format!(
            "git hash-object failed in {}: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// The variables that tell git which repository, index or object store to use
/// instead of finding them from the folder it runs in: git's own
/// `git rev-parse --local-env-vars`, less the two that carry `-c` settings,
/// which git also keeps when it runs inside a submodule. Those two still reach
/// git, so a caller's `git -c core.worktree=...` would too: that is the
/// caller's own setting, kept as git keeps it.
const GIT_REPOSITORY_VARIABLES: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Names a scratch git object store for the diff's writes; see [`git_command`].
pub(crate) const SCRATCH_OBJECTS: &str = "ACTUAL_GIT_OBJECT_DIRECTORY";

/// `--no-pager` and `color.ui=never` keep the captured text free of a pager
/// and ANSI escapes even when the user's config says `color.ui=always`.
/// (`--no-ext-diff` is a `diff` option, so it lives on the `diff` call.)
///
/// Git finds the repository from `root` alone: the [`GIT_REPOSITORY_VARIABLES`]
/// are cleared. A git hook exports `GIT_DIR` and `GIT_INDEX_FILE` for the
/// repository it runs in, and inherited, they would make a call in a nested
/// repository answer for the outer one.
fn git_command(root: &Path, index: Option<&Path>) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["--no-pager", "-c", "color.ui=never"])
        .current_dir(root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for name in GIT_REPOSITORY_VARIABLES {
        cmd.env_remove(name);
    }
    // A store whose `info/alternates` names the repository's own: what the
    // diff writes, a new file's empty blob, lands there instead, so `actual
    // mcp`'s read-only check leaves the repository as it was.
    if let Some(store) = std::env::var_os(SCRATCH_OBJECTS) {
        cmd.env("GIT_OBJECT_DIRECTORY", store);
    }
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    cmd
}

fn git_ok(root: &Path, index: Option<&Path>, args: &[&str], what: &str) -> Result<(), ActualError> {
    let output = git_command(root, index)
        .args(args)
        .output()
        .map_err(ActualError::IoError)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ActualError::ConfigError(format!(
            "{what} failed in {}: {}",
            root.display(),
            stderr.trim()
        )));
    }
    Ok(())
}

// ── --claude-hook mode ───────────────────────────────────────────────────

/// Read the hook payload from real stdin and hand it to [`exec_hook_checked`].
///
/// See `plan_check::exec_hook`'s own doc comment for why this is kept to one
/// fallible line: the same real-stdin-in-a-test-harness hazard applies here.
fn exec_hook(args: &ImplCheckArgs, host: HookHost) -> Result<(), ActualError> {
    let raw = match capped_read(std::io::stdin(), "the hook payload") {
        Ok(text) => text,
        Err(_) => {
            return emit(host.notice("impl-check could not read the hook payload on stdin"));
        }
    };
    exec_hook_checked(args, host, &raw)
}

#[cfg(test)]
fn exec_hook_with(args: &ImplCheckArgs, host: HookHost, raw: &str) {
    exec_hook_checked(args, host, raw).unwrap();
}

/// The reply hook mode gives `raw` for `host`, without printing it.
pub(crate) fn hook_reply(args: &ImplCheckArgs, host: HookHost, raw: &str) -> Option<String> {
    // Captured, the reply is never written, so the check can't fail on it.
    check_engine::captured(|| {
        let _ = exec_hook_checked(args, host, raw);
    })
}

/// Run the `--claude-hook` path against an already-read payload.
///
/// Only resolving the diff and running the pipeline live here; everything
/// after the pipeline's outcome (session bookkeeping, deny, round limit,
/// notices, telemetry) is `check_engine::finish_hook_checked`, shared with
/// `plan-check` so the two gates cannot drift.
///
/// INVARIANT: same as `plan_check::exec_hook_checked` — every fallible step
/// below is matched explicitly and turned into a fail-open notice (or, for a
/// real violation, a deny) rather than propagating an error, except an
/// unwritable stdout (`IoError`, exit 5).
fn exec_hook_checked(args: &ImplCheckArgs, host: HookHost, raw: &str) -> Result<(), ActualError> {
    let envelope: HookEnvelope = match serde_json::from_str(raw) {
        Ok(envelope) => envelope,
        Err(_) => {
            return emit(host.notice("impl-check could not parse the hook payload as JSON"));
        }
    };
    // Codex runs `UserPromptSubmit` and tool hooks inside spawned subagents
    // too, under the root session's id and the subagent's own `agent_id`. A
    // subagent's prompt is not a turn start (it would move the base past the
    // turn's earlier commits, and the `Stop` that judges the turn belongs to
    // the root), nor the user's answer: its prompt was written by the agent
    // that spawned it, so it must neither take the pending conflicts nor
    // record an override typed into it. Claude Code sends no `agent_id` here.
    let from_subagent = envelope
        .agent_id
        .as_deref()
        .is_some_and(|id| !id.is_empty());
    if host == HookHost::Codex && envelope.is_picker_answer() {
        if !from_subagent {
            if let Some(reply) = codex_answer(args, &envelope) {
                return emit(reply);
            }
        }
        return Ok(());
    }
    if envelope.is_turn_start() {
        if from_subagent {
            return Ok(());
        }
        record_turn_start(args, &envelope);
        start_prompt_rank(args, host, &envelope);
        if host == HookHost::Codex {
            if let Some(reply) = codex_turn_start_reply(args, &envelope) {
                return emit(reply);
            }
        }
        return Ok(());
    }
    let root = repo_root(args.repo.as_ref());
    let rules_dir = args
        .rules_dir
        .clone()
        .unwrap_or_else(|| crate::rules::rules_dir(&root));
    // The session a main agent's `Stop` records the turn's end in.
    let turn_end_session = envelope
        .session_id
        .as_deref()
        .filter(|id| !id.is_empty() && !from_subagent)
        .filter(|_| envelope.hook_event_name.as_deref() == Some("Stop"));

    // A Codex Plan-mode turn makes no edits, and its `Stop` belongs to the
    // plan gate. An unknown mode still runs the check: skipping it would let
    // a rollout format change switch the implementation gate off.
    let facts = match host {
        HookHost::Codex => codex_facts(&envelope),
        HookHost::Claude => codex_rollout::TurnFacts::default(),
    };
    if facts.plan_mode == Some(true) {
        // A Plan-mode turn edits nothing: a record from the turn just before
        // still describes the agent's work, now as of this turn. An older
        // one stays stale, since a turn in between may have had no `Stop`.
        if let Some(id) = turn_end_session {
            governance_session::update(id, &rules_dir, |session| {
                let turn = session.turn;
                if let Some(end) = session.turn_end.as_mut() {
                    if end.turn + 1 == turn {
                        end.turn = turn;
                    }
                }
            });
        }
        return Ok(());
    }

    // The revision loop keys on `(session_id, rules_dir)` for the file, then
    // on `ArtifactKind::Diff` for deny counts / rounds / clearances — a
    // session no prior `impl-check` call has ever touched starts this loop
    // fresh, even if `plan-check` already wrote overrides into the same file.
    // See the module doc.
    let session_id = envelope.session_id.as_deref();
    #[cfg(feature = "telemetry")]
    if let Some(id) = session_id {
        crate::telemetry::debug::use_session(id);
    }
    let mut session = session_id
        .map(|id| governance_session::load(id, &rules_dir))
        .unwrap_or_default();

    // Unlike plan text, the diff is never carried on the envelope -- always
    // the working-tree diff in the resolved repo, against the commit this
    // turn started from when the session recorded one. See the module doc.
    let resolved = resolve_turn_base(&session, &root);
    let commits_unchecked = matches!(resolved, TurnBase::Unchecked { .. });
    let unchecked = match &resolved {
        TurnBase::Unchecked { start, switched } => Some(unchecked_commits_note(start, *switched)),
        TurnBase::Start(_) | TurnBase::Head => None,
    };
    let base = resolved.into_base();
    let diff = working_tree_diff_from(&root, base.as_deref().unwrap_or("HEAD"));
    if let Some(id) = turn_end_session {
        record_turn_end(id, &rules_dir, &root, base.clone(), diff.as_ref().ok());
    }
    let diff = match diff {
        Ok(diff) => diff.fit_parts(args.parts_allowed()),
        Err(e) => {
            record_not_checked(session_id, &rules_dir, ArtifactKind::Diff);
            return emit(host.notice(&format!(
                "impl-check could not read the working-tree diff in {}: {e}",
                root.display()
            )));
        }
    };
    // A turn whose commits can't be told from other history is checked on
    // what is left uncommitted, and told its commits weren't; with nothing
    // left, the round counts as not checked (#1104).
    let with_unchecked = |skipped: Option<String>| match (skipped, unchecked.as_deref()) {
        (Some(skipped), Some(unchecked)) => Some(format!("{unchecked}\n\n{skipped}")),
        (skipped, unchecked) => skipped.or_else(|| unchecked.map(str::to_string)),
    };
    let note = with_unchecked(skipped_note(&diff));
    // A session already told which paths were left out is given a count
    // instead, until the set changes (#1189).
    let left_out_key = diff.left_out_key();
    let note_again = left_out_key
        .as_deref()
        .filter(|key| session.left_out_named.as_deref() == Some(*key))
        .and_then(|_| with_unchecked(left_out_again_note(&diff)));
    // With nothing left out, the set is forgotten: paths left out again
    // later are named again.
    if left_out_key.is_none() && session.left_out_named.is_some() {
        if let Some(id) = session_id.filter(|id| !id.is_empty()) {
            governance_session::update(id, &rules_dir, |s| s.left_out_named = None);
        }
    }
    let diff_digest = diff.digest();
    let diff_text = diff.text;
    if diff_text.trim().is_empty() {
        if let Some(note) = &note {
            record_not_checked(session_id, &rules_dir, ArtifactKind::Diff);
            emit(host.notice(note_again.as_deref().unwrap_or(note)))?;
            if let (Some(key), None) = (&left_out_key, &note_again) {
                check_engine::remember_left_out(session_id, &rules_dir, key);
            }
            return Ok(());
        }
        return emit_status(
            host,
            if base.is_some() {
                "impl-check found no diff to check (nothing has changed since this turn started and there are no untracked files)."
            } else {
                "impl-check found no diff to check (working tree matches HEAD and there are no untracked files)."
            },
        );
    }
    if super::adr_report::settled(&session, &diff_digest) {
        return Ok(());
    }
    // Rules are judged, cleared and asked about against the text the judge
    // reads; `diff_digest` also covers what was left out, so it tells turns
    // apart but would make a cleared rule look stale.
    let text_digest = governance_session::content_digest(&diff_text);
    let ask = super::adr_report::prepare(
        session_id,
        &session,
        &root,
        &rules_dir,
        base.as_deref(),
        &diff_digest,
    );
    // A picker question about this same diff went unanswered: end the turn
    // with the text choices instead of judging it again.
    if let Some(reply) = check_engine::codex_unanswered_picker(
        host,
        ArtifactKind::Diff,
        session_id,
        &rules_dir,
        &session,
        &text_digest,
    ) {
        return emit(reply);
    }

    #[cfg(feature = "telemetry")]
    let started = super::check_telemetry::Started::now();

    // Stage 2 runs here, unless `--no-rank`, inside the hook's shorter rank
    // budget, as in `plan_check::exec_hook_with`.
    // `filter` only feeds telemetry.
    #[cfg_attr(not(feature = "telemetry"), allow(unused_variables))]
    let (outcome, filter) = match run_pipeline_filtered(
        &diff_text,
        &root,
        &rules_dir,
        &args.check_knobs().for_host(host).with_rank_sink(session_id),
        ArtifactKind::Diff,
        !args.no_rank,
        &session,
    ) {
        Ok(run) => run,
        Err(e) => {
            record_not_checked(session_id, &rules_dir, ArtifactKind::Diff);
            return emit(host.notice(&format!(
                "impl-check could not read {}: {e}",
                rules_dir.display()
            )));
        }
    };

    // A round that judged only some of the rules saves the diff it judged, for
    // the command in its note that checks the rest; one that judged them all
    // has no use for it. A round that could not judge at all (no runner, a
    // failed check) leaves an earlier round's saved diff where it is.
    if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
        match &outcome {
            Outcome::Verdicts {
                partial: Some(_), ..
            } => super::adr_report::keep_diff(session_id, &diff_text),
            Outcome::NoRunner { .. } | Outcome::CheckFailed { .. } => {}
            _ => super::adr_report::discard_diff(session_id),
        }
    }

    // Each file's content when the turn started, to tell a line this turn
    // wrote from one an earlier turn left or the user changed between
    // turns; only a turn-based diff has it.
    let turn_start = session
        .turn_start
        .clone()
        .filter(|start| base.as_deref() == Some(start.head.as_str()));
    finish_hook_checked(
        &HookRun {
            host,
            kind: ArtifactKind::Diff,
            command: match host {
                HookHost::Claude => "impl-check --claude-hook",
                HookHost::Codex => "impl-check --codex-hook",
            },
            session_id,
            agent_id: envelope.agent_id.as_deref(),
            artifact_digest: &text_digest,
            root: &root,
            rules_dir: &rules_dir,
            max_rounds: args.max_rounds,
            ask: ask.as_ref(),
            note: note.as_deref(),
            note_once: left_out_key.as_deref().map(|key| check_engine::NoteOnce {
                key,
                again: note_again.as_deref(),
            }),
            diff: Some(&diff_text),
            turn_start: turn_start.as_ref(),
            commits_unchecked,
            codex_ask: args.codex_ask,
            picker: args.codex_picker && facts.picker == Some(true),
            #[cfg(feature = "telemetry")]
            started,
            #[cfg(feature = "telemetry")]
            filter: filter.as_ref(),
        },
        &mut session,
        outcome,
    )
}

/// What the rollout says about the turn a Codex `Stop` envelope ends: its
/// mode (a Plan-mode turn makes no edits) and whether the agent can show a
/// picker in it. See `codex_rollout`'s module doc.
fn codex_facts(envelope: &HookEnvelope) -> codex_rollout::TurnFacts {
    let (Some(path), Some(turn_id)) = (&envelope.transcript_path, &envelope.turn_id) else {
        return codex_rollout::TurnFacts::default();
    };
    codex_rollout::turn_facts(Path::new(path), turn_id)
}

/// The user's answer to a picker a gate asked the agent to show, from a
/// Codex `PostToolUse` on `request_user_input` (see
/// `check_engine::codex_answer_reply`).
fn codex_answer(args: &ImplCheckArgs, envelope: &HookEnvelope) -> Option<String> {
    let session_id = envelope.session_id.as_deref().filter(|id| !id.is_empty())?;
    let root = repo_root(args.repo.as_ref());
    let rules_dir = args
        .rules_dir
        .clone()
        .unwrap_or_else(|| crate::rules::rules_dir(&root));
    check_engine::codex_answer_reply(
        session_id,
        envelope.tool_input.as_ref(),
        envelope.tool_response.as_ref(),
        &root,
        &rules_dir,
    )
}

/// What a Codex `UserPromptSubmit` answers once the turn start is recorded:
/// a typed override, or the conflicts a `--codex-ask` check stopped the last
/// turn on (see `check_engine::codex_prompt_reply`). Claude Code's turn start
/// answers nothing: its plugin's mod handles overrides and asks the user
/// itself.
fn codex_turn_start_reply(args: &ImplCheckArgs, envelope: &HookEnvelope) -> Option<String> {
    let session_id = envelope.session_id.as_deref().filter(|id| !id.is_empty())?;
    let root = repo_root(args.repo.as_ref());
    let rules_dir = args
        .rules_dir
        .clone()
        .unwrap_or_else(|| crate::rules::rules_dir(&root));
    check_engine::codex_prompt_reply(session_id, envelope.prompt.as_deref(), &root, &rules_dir)
}

/// A `UserPromptSubmit` envelope: record `HEAD` as the commit this turn
/// starts from, and drop the last turn's plan. Emits nothing itself: on Claude Code a `UserPromptSubmit`
/// hook's stdout is added to the prompt, and on Codex the one reply comes from
/// [`codex_turn_start_reply`]. In a repository with no commit yet the record
/// names the empty tree. When no commit can be named otherwise (an orphan
/// branch in a repository with history, or not a repository), the record is
/// cleared and the next check diffs against `HEAD`. An envelope without a session id leaves the
/// previous turn's record in place, so the next check re-reads that turn's
/// commits too rather than skipping this one's.
fn record_turn_start(args: &ImplCheckArgs, envelope: &HookEnvelope) {
    let Some(session_id) = envelope.session_id.as_deref() else {
        return;
    };
    let root = repo_root(args.repo.as_ref());
    let rules_dir = args
        .rules_dir
        .clone()
        .unwrap_or_else(|| crate::rules::rules_dir(&root));
    let head = head_commit(&root).or_else(|| empty_repository_base(&root));
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let checkout = checkout_root(&root);
    let last = governance_session::load(session_id, &rules_dir);
    let turn_start = head.map(|head| {
        let (diff_digest, file_digests, lines) = turn_start_digests(&root, &head);
        let outside = outside_edits(&checkout, &last, &head, &file_digests, &lines);
        TurnStart {
            root: checkout.clone(),
            diff_digest,
            file_digests,
            outside,
            started: Some(started),
            head,
        }
    });
    // Under the session lock, on a fresh copy: `/override` runs on the same
    // event, and storing a copy loaded before it would drop the override.
    governance_session::update(session_id, &rules_dir, |session| {
        session.turn_start = turn_start;
        session.turn = session.turn.saturating_add(1);
        session.turn_plan = None;
    });
    super::adr_report::discard_diff(session_id);
}

/// Record the diff a main agent's `Stop` judges, taken against `base`, for
/// the next turn start to tell which added lines appeared outside the
/// agent's work in between (see [`outside_edits`]). A diff that couldn't be
/// read clears the record. Every `Stop` of the turn overwrites it, whatever
/// its check finds, so the last one wins.
fn record_turn_end(
    session_id: &str,
    rules_dir: &Path,
    root: &Path,
    base: Option<String>,
    diff: Option<&Diff>,
) {
    let checkout = checkout_root(root);
    let head = head_or_empty(root);
    let end = base.or_else(|| head.clone()).zip(diff).map(|(base, diff)| {
        let mut file_digests = file_digests(&diff.text);
        let (lines, too_many) = line_keys(&diff.text);
        for path in too_many
            .iter()
            .chain(&diff.too_large_files)
            .chain(&diff.not_utf8)
        {
            file_digests.insert(path.clone(), String::new());
        }
        governance_session::TurnEnd {
            root: checkout,
            base,
            head: head.unwrap_or_default(),
            turn: 0,
            file_digests,
            lines,
        }
    });
    governance_session::update(session_id, rules_dir, |session| {
        session.turn_end = end.map(|end| governance_session::TurnEnd {
            turn: session.turn,
            ..end
        });
    });
}

/// `HEAD`, or the empty tree in a repository with no commit yet.
fn head_or_empty(root: &Path) -> Option<String> {
    head_commit(root).or_else(|| empty_repository_base(root))
}

/// Each changed file's added lines in `diff`, by [`governance_session::line_key`],
/// and the files left out for adding more than
/// [`governance_session::MAX_LINE_KEYS`].
fn line_keys(diff: &str) -> (FileLines, Vec<String>) {
    let mut keys = FileLines::new();
    let mut too_many = Vec::new();
    for (file, changed) in super::adr_report::changed_lines(diff) {
        if changed.lines.len() > governance_session::MAX_LINE_KEYS {
            too_many.push(file);
        } else {
            let lines = changed.lines.values();
            keys.insert(
                file,
                lines
                    .map(|(_, text)| governance_session::line_key(text))
                    .collect(),
            );
        }
    }
    (keys, too_many)
}

/// The added lines, by file and key, that appeared outside the agent's
/// work, for a turn starting with `now` (each changed file's digest against
/// `head`) and `lines` (its added lines), from the session as the last turn
/// left it (`last`):
///
/// - [`OutsideEdit::SinceLastTurn`]: an added line the last turn's last
///   `Stop` didn't see in any file. Only a record from that turn, in this
///   checkout, with `HEAD` where it left it, says so; a turn whose `Stop`
///   never ran tells nothing, and nor does a file that diff left out.
/// - [`OutsideEdit::Earlier`]: a line the last turn started with outside,
///   still there, in a file that turn didn't change.
fn outside_edits(
    checkout: &Path,
    last: &GovernanceSession,
    head: &str,
    now: &FileDigests,
    lines: &FileLines,
) -> BTreeMap<String, BTreeMap<String, governance_session::OutsideEdit>> {
    use governance_session::OutsideEdit;
    let end = last
        .turn_end
        .as_ref()
        .filter(|end| end.root == checkout && end.turn == last.turn);
    let start = last
        .turn_start
        .as_ref()
        .filter(|start| start.root == checkout);
    // The last `Stop` saw a line in any file: one the user only moved or
    // renamed is still the agent's.
    let seen: std::collections::BTreeSet<&String> = end
        .iter()
        .flat_map(|end| end.lines.values().flatten())
        .collect();
    let mut outside = BTreeMap::new();
    for (file, keys) in lines.iter().filter(|(file, _)| now.contains_key(*file)) {
        let mut marked = BTreeMap::new();
        if let Some(start) = start {
            // Whether the last turn left the file as it started: its `Stop`
            // judged the same part, or, with no `Stop`, it is the same now
            // against the same commit.
            let kept = match end {
                Some(end) if end.base == start.head => {
                    end.file_digests.get(file) == start.file_digests.get(file)
                }
                Some(_) => false,
                None => head == start.head && now.get(file) == start.file_digests.get(file),
            };
            if kept {
                for key in start.outside.get(file).into_iter().flat_map(BTreeMap::keys) {
                    if keys.contains(key) {
                        marked.insert(key.clone(), OutsideEdit::Earlier);
                    }
                }
            }
        }
        if end.is_some_and(|end| {
            end.head == head && end.file_digests.get(file).map(String::as_str) != Some("")
        }) {
            for key in keys.iter().filter(|key| !seen.contains(key)) {
                marked.insert(key.clone(), OutsideEdit::SinceLastTurn);
            }
        }
        if !marked.is_empty() {
            outside.insert(file.clone(), marked);
        }
    }
    outside
}

/// The empty tree's id when no branch, tag or worktree in the repository has
/// a commit yet, so any commit seen later was made or brought in after this
/// point. `None` otherwise, or when git fails.
fn empty_repository_base(root: &Path) -> Option<String> {
    let output = git_command(root, None)
        .args(["rev-list", "-n", "1", "--all"])
        .output()
        .ok()?;
    if output.status.success() && output.stdout.is_empty() {
        empty_tree_id(root).ok()
    } else {
        None
    }
}

/// Start ranking the session's rules against its first substantive prompt, in
/// a detached child, so `rules brief` can order what it briefs by the task. See
/// [`super::task_rank`]. Returns at once and prints nothing: a
/// `UserPromptSubmit` hook's stdout is added to the prompt on Claude Code.
fn start_prompt_rank(args: &ImplCheckArgs, host: HookHost, envelope: &HookEnvelope) {
    let (Some(session_id), Some(prompt)) =
        (envelope.session_id.as_deref(), envelope.prompt.as_deref())
    else {
        return;
    };
    let root = repo_root(args.repo.as_ref());
    let rules_dir = args
        .rules_dir
        .clone()
        .unwrap_or_else(|| crate::rules::rules_dir(&root));
    // A checkout with no rules has nothing to rank, and no reason to spawn.
    if !rules_dir.is_dir() {
        return;
    }
    super::task_rank::start_prompt_rank(
        session_id,
        prompt,
        &root,
        &rules_dir,
        host == HookHost::Codex,
    );
}

/// Each changed file's digest of its part of a diff, by path.
type FileDigests = BTreeMap<String, String>;

/// Each changed file's added lines, by path (see [`line_keys`]).
type FileLines = BTreeMap<String, std::collections::BTreeSet<String>>;

/// The digest of the working-tree diff against `head`, which is `HEAD` (see
/// [`Diff::digest`]), of each changed file's part of it (see [`file_digests`]),
/// and each changed file's added lines (see [`line_keys`]). A tree `git
/// status` reports clean has an empty diff, so the digest skips the
/// throwaway-index diff, which rehashes every tracked file.
fn turn_start_digests(root: &Path, head: &str) -> (Option<String>, FileDigests, FileLines) {
    if working_tree_is_clean(root) == Some(true) {
        let diff = String::new();
        return (
            Some(governance_session::content_digest(&diff)),
            file_digests(&diff),
            BTreeMap::new(),
        );
    }
    working_tree_diff_from(root, head)
        .ok()
        .map_or_else(Default::default, |diff| {
            (
                Some(diff.digest()),
                file_digests(&diff.text),
                line_keys(&diff.text).0,
            )
        })
}

/// Each changed file's [`governance_session::content_digest`] of its part of
/// `diff`, by path. A part that names two paths (a rename) counts for both.
pub(super) fn file_digests(diff: &str) -> BTreeMap<String, String> {
    let mut digests = BTreeMap::new();
    for (text, paths) in crate::rules::scope::diff_sections(diff) {
        let digest = governance_session::content_digest(&text);
        for path in paths {
            digests.insert(path, digest.clone());
        }
    }
    digests
}

/// What the check that ends a turn diffs against. See [`resolve_turn_base`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TurnBase {
    /// The commit (or, before the first commit, the tree) to diff from: the
    /// turn's start, an orphan branch's source, or the commit a rebase put
    /// the turn's own commits on.
    Start(String),
    /// `HEAD`: no turn was recorded in this checkout, or the turn made no
    /// commit the diff against it leaves out.
    Head,
    /// `HEAD`, and the turn's commits went unchecked: the history since its
    /// start can't be told apart from commits brought in from elsewhere.
    /// `switched` when the turn moved to another branch or commit.
    Unchecked { start: String, switched: bool },
}

impl TurnBase {
    /// The commit to diff from, or `None` for `HEAD`.
    pub(super) fn into_base(self) -> Option<String> {
        match self {
            TurnBase::Start(base) => Some(base),
            TurnBase::Head | TurnBase::Unchecked { .. } => None,
        }
    }
}

/// What the hook tells the user when [`TurnBase::Unchecked`].
fn unchecked_commits_note(start: &str, switched: bool) -> String {
    let start = &start[..start.len().min(12)];
    if switched {
        format!(
            "This turn's commits weren't checked, because the turn switched to another branch or commit. To check them, run `git diff {start} | actual impl-check` on the branch that holds them."
        )
    } else {
        format!(
            "This turn's commits weren't checked, because the branch's history changed during the turn. To check everything that changed since it started, including any commits pulled in from elsewhere, run `git diff {start} | actual impl-check`."
        )
    }
}

/// [`resolve_turn_base`]'s commit to diff from, or `None` for `HEAD`.
pub(super) fn turn_base(session: &GovernanceSession, root: &Path) -> Option<String> {
    resolve_turn_base(session, root).into_base()
}

/// The commit this turn started from, when the session recorded one in this
/// repository and the moves of `HEAD` since then bring in nothing from
/// elsewhere: see [`reflog_since`]. The diff against it is then exactly the
/// turn's work, also after an amend or a squash replaced the start commit.
/// After a rebase of only the turn's own commits onto upstream work, the
/// base is the commit they were put on.
///
/// Otherwise `HEAD`, as before turns were recorded: diffing from the start
/// would hand the judge commits this turn may not have written, such as
/// everything a pull brought in. When the turn may have made commits that
/// leaves out, the result is [`TurnBase::Unchecked`], so the hook can say so.
/// A start still behind `HEAD` with no reflog to read is kept.
///
/// A turn that started in a repository with no commit recorded the empty
/// tree. Every commit there now was made during the turn, on whatever
/// branch, unless a fetch or pull brought history in. That is read from
/// `FETCH_HEAD` existing, since it names only the latest fetch: once it does,
/// the check diffs against `HEAD` as before rather than hand the judge a
/// whole fetched project. The cost is that the turn's own commits go
/// unjudged after any fetch, also one that only brought back a commit the
/// turn pushed, or one an earlier turn made.
///
/// On an orphan branch made during the turn, the base is the commit the
/// branch was made from while the index still holds any of its files, which
/// are not the turn's work. Once they are all removed, as `git rm -rf .` or
/// `git switch --orphan` does, the base is the empty tree, so the judge sees
/// the new files rather than every old one as a deletion. A commit the turn
/// made before it moved to the orphan branch goes unjudged.
pub(super) fn resolve_turn_base(session: &GovernanceSession, root: &Path) -> TurnBase {
    let Some(start) = session.turn_start.as_ref() else {
        return TurnBase::Head;
    };
    if start.root != checkout_root(root) || !is_object_id(&start.head) {
        return TurnBase::Head;
    }
    let head = head_commit(root);
    if head.as_deref() == Some(start.head.as_str()) {
        return TurnBase::Start(start.head.clone());
    }
    if head.is_some_and(|head| is_ancestor(root, &start.head, &head)) {
        return reflog_since(root, start).unwrap_or(TurnBase::Start(start.head.clone()));
    }
    if empty_tree_id(root).is_ok_and(|id| id == start.head) {
        let fetched = git_command(root, None)
            .args(["rev-parse", "-q", "--verify", "FETCH_HEAD"])
            .output()
            .is_ok_and(|output| output.status.success());
        return if fetched {
            TurnBase::Head
        } else {
            TurnBase::Start(start.head.clone())
        };
    }
    if head_is_unborn(root).unwrap_or(false) {
        return orphan_base(root).map_or(TurnBase::Head, TurnBase::Start);
    }
    reflog_since(root, start).unwrap_or(TurnBase::Unchecked {
        start: start.head.clone(),
        switched: false,
    })
}

/// How many of `HEAD`'s newest reflog entries [`reflog_since`] reads before
/// it gives up on finding the start.
const REFLOG_LIMIT: &str = "500";

/// The turn's base from `HEAD`'s reflog, read from the newest entry back to
/// the newest one at `start`:
///
/// - `start`, when every move was the turn's own (see [`own_moves`]);
/// - the commit a rebase put the turn's commits on (see [`rebased_onto`]);
/// - otherwise [`TurnBase::Unchecked`] when the turn may have committed: a
///   move made a commit, or `HEAD` holds commits made since the turn started
///   that are neither behind `start` nor on any remote-tracking branch,
///   which also catches commits moved to without a commit entry; else
///   [`TurnBase::Head`]. A branch made before the turn, switched to or
///   merged in, isn't the turn's. A commit the turn dates before its start
///   (`GIT_COMMITTER_DATE`, `--committer-date-is-author-date`) and reaches
///   without a commit entry, or a commit it pushed, reads as not the turn's.
///
/// `None` when the reflog can't be read or holds no entry at `start` in its
/// newest [`REFLOG_LIMIT`] entries, as when it is turned off or expired.
/// Reads through `git log -g` rather than the `logs/HEAD` file
/// [`orphan_source`] reads, so a reftable repository works too.
fn reflog_since(root: &Path, turn: &TurnStart) -> Option<TurnBase> {
    let start = turn.head.as_str();
    let output = git_command(root, None)
        .args([
            "log",
            "-g",
            "--no-show-signature",
            "-n",
            REFLOG_LIMIT,
            "--format=%H %gs",
            "HEAD",
            "--",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let log = String::from_utf8_lossy(&output.stdout);
    let entries: Vec<(&str, &str)> = log
        .lines()
        .map(|line| line.split_once(' ').unwrap_or((line, "")))
        .collect();
    let end = entries.iter().position(|&(id, _)| id == start)?;
    let entries = &entries[..=end];
    if own_moves(root, entries, start) {
        return Some(TurnBase::Start(start.to_string()));
    }
    if let Some(onto) = rebased_onto(root, entries, start) {
        return Some(TurnBase::Start(onto));
    }
    let moves = &entries[..end];
    let switched = moves
        .iter()
        .enumerate()
        .any(|(i, &(id, subject))| entries[i + 1].0 != id && subject.starts_with("checkout: "));
    // Committer dates have one-second precision: a little slack keeps a
    // commit made in the turn's first second. Every commit's date is read,
    // since `--since` would stop at an old-dated commit and miss newer ones
    // beneath it.
    let since = turn.started.map_or(0, |started| started.saturating_sub(2));
    let committed = moves.iter().any(|&(_, subject)| {
        ["commit", "cherry-pick", "revert", "am: "]
            .iter()
            .any(|word| subject.starts_with(word))
    }) || git_command(root, None)
        .args([
            "log",
            "--no-show-signature",
            "-n",
            REFLOG_LIMIT,
            "--format=%ct",
            "HEAD",
            "--not",
            start,
            "--remotes",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|date| date.trim().parse::<u64>().is_ok_and(|date| date >= since))
        });
    Some(if committed {
        TurnBase::Unchecked {
            start: start.to_string(),
            switched,
        }
    } else {
        TurnBase::Head
    })
}

/// Whether every entry of `entries` but the last, newest first, was the
/// turn's own move: a `commit`, `commit (amend)` or `revert`, a `reset` to a
/// commit `HEAD` was on since the last entry or to one behind `base`, or any
/// entry that left `HEAD` on the commit it was already on (`git stash`,
/// `git reset` with no commit, `git switch -c`). None of those can bring in
/// a commit from elsewhere, whatever the entry's text says.
fn own_moves(root: &Path, entries: &[(&str, &str)], base: &str) -> bool {
    (0..entries.len().saturating_sub(1)).all(|i| {
        let (id, subject) = entries[i];
        let older = &entries[i + 1..];
        older[0].0 == id
            || subject.starts_with("commit: ")
            || subject.starts_with("commit (amend): ")
            || subject.starts_with("revert: ")
            || (subject.starts_with("reset: ")
                && (older.iter().any(|&(seen, _)| seen == id) || is_ancestor(root, id, base)))
    })
}

/// The commit the newest rebase in `entries` (newest first, ending at
/// `start`), a `git pull --rebase` or `git rebase`, put the turn's commits
/// on, when it replayed only those. Its `(start)` entry names that commit,
/// `onto`. It holds when:
///
/// - the rebase only replayed commits (`pick`, `continue`), no more of them
///   than the turn made: an edited todo list writes the same entries;
/// - `start` is where `onto` and `HEAD` before the rebase meet, so `onto`
///   holds the start and none of the turn's commits, also one it pushed;
/// - a remote-tracking branch holds `onto`: a fast-forwarded first pick
///   makes it a commit the turn may have built itself;
/// - every other move was the turn's own (see [`own_moves`]).
fn rebased_onto(root: &Path, entries: &[(&str, &str)], start: &str) -> Option<String> {
    let begun = entries[..entries.len().saturating_sub(1)]
        .iter()
        .position(|&(_, subject)| rebase_step(subject) == Some("start"))?;
    let finished = entries[..begun]
        .iter()
        .rposition(|&(_, subject)| rebase_step(subject) == Some("finish"))?;
    let (onto, before) = (entries[begun].0, entries[begun + 1].0);
    if !is_object_id(onto) || !is_object_id(before) {
        return None;
    }
    let steps = &entries[finished + 1..begun];
    let git = |args: &[&str]| {
        git_command(root, None)
            .args(args)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let replayed_only = steps
        .iter()
        .all(|&(_, subject)| matches!(rebase_step(subject), Some("pick" | "continue")));
    (replayed_only
        && git(&["merge-base", onto, before]).as_deref() == Some(start)
        && git(&["rev-list", "--count", &format!("{onto}..{before}")])
            .and_then(|count| count.parse::<usize>().ok())
            .is_some_and(|count| steps.len() <= count)
        && git(&[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "--contains",
            onto,
            "refs/remotes",
        ])
        .is_some_and(|refs| !refs.is_empty())
        && own_moves(root, &entries[begun + 1..], start)
        && own_moves(root, &entries[..=finished], onto))
    .then(|| onto.to_string())
}

/// The step a rebase's reflog entry records (`start`, `pick`, `continue`,
/// `finish`), as `git pull --rebase` and `git rebase` write it. `None` for
/// any other entry, such as an interactive rebase's `squash` or `exec`.
fn rebase_step(subject: &str) -> Option<&'static str> {
    ["start", "pick", "continue", "finish"]
        .into_iter()
        .find(|step| {
            subject
                .find(&format!("({step}): "))
                .map(|at| &subject[..at])
                .is_some_and(|action| {
                    !action.contains(':') && (action == "rebase " || action.starts_with("pull "))
                })
        })
}

/// Whether `commit` is `of` or behind it. Both must be object ids, since
/// they come from a file or the reflog and go to git as arguments.
fn is_ancestor(root: &Path, commit: &str, of: &str) -> bool {
    is_object_id(commit)
        && is_object_id(of)
        && git_command(root, None)
            .args(["merge-base", "--is-ancestor", commit, of])
            .output()
            .is_ok_and(|output| output.status.success())
}

/// The base on an orphan branch: its source commit while the index still
/// holds any of the source's files, else `None`, and the diff is against
/// `HEAD`, which on the unborn branch is the empty tree.
fn orphan_base(root: &Path) -> Option<String> {
    let source = orphan_source(root)?;
    let paths = |args: &[&str]| {
        git_command(root, None)
            .args(args)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| output.stdout)
            .unwrap_or_default()
    };
    let index = paths(&["ls-files", "-z"]);
    let index: std::collections::HashSet<&[u8]> = index.split(|&b| b == 0).collect();
    paths(&["ls-tree", "-r", "-z", "--name-only", &source])
        .split(|&b| b == 0)
        .any(|path| !path.is_empty() && index.contains(path))
        .then_some(source)
}

/// The commit `HEAD` last pointed at, from the last line of its reflog. On an
/// orphan branch that is the commit whose files the branch started with:
/// `git checkout --orphan` writes no reflog entry of its own. With a start
/// point (`git checkout --orphan <branch> <start>`) the files come from
/// `<start>`, which the reflog does not name, and the base is the commit
/// before it. `None` without a reflog file, as in a reftable repository.
fn orphan_source(root: &Path) -> Option<String> {
    let path = git_command(root, None)
        .args(["rev-parse", "--git-path", "logs/HEAD"])
        .output()
        .ok()?;
    let log =
        std::fs::read_to_string(root.join(String::from_utf8_lossy(&path.stdout).trim())).ok()?;
    let id = log.lines().last()?.split_whitespace().nth(1)?;
    is_object_id(id).then(|| id.to_string())
}

/// The canonical top level of the checkout `root` sits in, falling back to
/// `root` itself (canonicalized when possible) outside a repository. The hook
/// runs from whatever directory the session is in, so the recorded turn and
/// the check that ends it can see different paths for one checkout: a
/// subdirectory, a symlink, a relative `--repo`. Both sides compare this.
pub(super) fn checkout_root(root: &Path) -> PathBuf {
    git_command(root, None)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
        .and_then(|top| top.canonicalize().ok())
        .or_else(|| root.canonicalize().ok())
        .unwrap_or_else(|| root.to_path_buf())
}

/// `HEAD`'s full commit id in `root`, or `None` on an unborn branch or
/// outside a repository.
fn head_commit(root: &Path) -> Option<String> {
    let output = git_command(root, None)
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .output()
        .ok()?;
    let head = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && is_object_id(&head)).then_some(head)
}

/// A full SHA-1 or SHA-256 object id. The recorded commit is read back from
/// a file and handed to git as an argument, so nothing else gets through: a
/// value starting with `-` would be read as an option.
fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::cli::args::DEFAULT_MAX_ROUNDS;
    use std::path::{Path as StdPath, PathBuf};
    use tempfile::{tempdir, TempDir};

    use crate::cli::commands::check_engine::tests::assert_one_direct_round;
    use crate::cli::commands::enforcement_log::{self, Decision, Gate};
    use crate::rules::check::Verdict;
    use crate::testutil::{EnvGuard, ENV_MUTEX};

    #[cfg(feature = "telemetry")]
    use crate::cli::commands::check_engine::tests::with_captured_plan_governance_events;

    const OAUTH_DOC: &str = "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: log the raw signing key.\n";

    /// A second document the token-signing plan and diff both match, so the
    /// prefilter returns more candidates than a `--limit` of 1 and stage 2
    /// has something to rank.
    const KEY_ROTATION_DOC: &str = "# Rotate Signing Keys: Signing Key Rotation\n\nThese rules are ALWAYS ACTIVE for signing key handling.\n\n### Rules\n\n- **R-B-001** MUST: rotate the signing key every year.\n";

    fn seed(files: &[(&str, &str)]) -> TempDir {
        let root = tempdir().unwrap();
        let dir = crate::rules::rules_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for (name, contents) in files {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        root
    }

    fn base_args() -> ImplCheckArgs {
        ImplCheckArgs {
            diff_file: None,
            base: None,
            repo: None,
            rules_dir: None,
            claude_hook: false,
            codex_hook: false,
            codex_ask: false,
            codex_picker: false,
            limit: 20,
            candidates: crate::rules::scope::DEFAULT_CANDIDATES,
            no_rank: false,
            max_rules: 40,
            selection_only: false,
            runner: None,
            model: None,
            json: false,
            report: None,
            strict: false,
            rebuild: false,
            max_rounds: DEFAULT_MAX_ROUNDS,
        }
    }

    fn isolated_config(home: &TempDir) -> (EnvGuard, EnvGuard) {
        (
            EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap()),
            EnvGuard::remove("ACTUAL_CONFIG"),
        )
    }

    /// Run a git command in `cwd`, asserting it succeeds — mirrors
    /// `advisor.rs`'s own `run_git` test helper (private to that module, so
    /// not reusable directly) for building throwaway test repos.
    fn run_git(cwd: &StdPath, git_args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(git_args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git is available in the test environment");
        assert!(status.success(), "git {git_args:?} failed");
    }

    fn git_stdout(cwd: &StdPath, git_args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(git_args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git is available in the test environment");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {git_args:?} failed: {stderr}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// A real throwaway git repo with a committed baseline, so a working-tree
    /// diff has `HEAD` to compare against. `oauth.rs` is committed at
    /// baseline so tracked-edit tests can overwrite it; untracked files are
    /// included too (see [`working_tree_diff`]), and those tests write a
    /// brand-new file instead of modifying this fixture.
    fn git_repo_with_baseline() -> TempDir {
        let dir = tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join("service.rs"), "fn handler() {}\n").unwrap();
        std::fs::write(dir.path().join("oauth.rs"), "fn sign() {}\n").unwrap();
        run_git(dir.path(), &["add", "."]);
        run_git(dir.path(), &["commit", "-q", "-m", "baseline"]);
        dir
    }

    #[cfg(unix)]
    fn fake_claude(dir: &StdPath, structured_output: &serde_json::Value) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let envelope = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "structured_output": structured_output,
        })
        .to_string();
        let script = dir.join("fake-claude.sh");
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{envelope}'\n"
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// A fake Claude Code binary that tells a stage-2 rank from a judge call
    /// by the rank prompt's opening words, answers each in its own shape, and
    /// appends `rank` or `judge` to `log` for every call it answers.
    #[cfg(unix)]
    fn rank_and_judge_claude(
        dir: &StdPath,
        judge_output: &serde_json::Value,
        log: &StdPath,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let envelope = |output: serde_json::Value| {
            serde_json::json!({
                "type": "result",
                "subtype": "success",
                "is_error": false,
                "structured_output": output,
            })
            .to_string()
        };
        let rank = envelope(serde_json::json!({"scores": {"1": 9, "2": 9}}));
        let judge = envelope(judge_output.clone());
        let log = log.display();
        let script = dir.join("fake-claude.sh");
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\n\
             prompt=$(/bin/cat)\n\
             case \"$prompt\" in\n\
             *'Score how strongly'*) echo rank >> '{log}'; printf '%s' '{rank}' ;;\n\
             *) echo judge >> '{log}'; printf '%s' '{judge}' ;;\n\
             esac\n"
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// [`fake_claude`] with a judge that takes 300 ms to answer, so a test can
    /// tell a time read before the judge ran from one read after it.
    #[cfg(all(unix, feature = "telemetry"))]
    fn slow_fake_claude(dir: &StdPath, structured_output: &serde_json::Value) -> PathBuf {
        let script = fake_claude(dir, structured_output);
        let body = std::fs::read_to_string(&script).unwrap();
        std::fs::write(&script, body.replacen("fi\n", "fi\nsleep 0.3\n", 1)).unwrap();
        script
    }

    fn check_output(entries: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "verdicts": entries })
    }

    // ── resolve_direct_diff / working_tree_diff ──────────────────────────

    #[test]
    fn test_resolve_direct_diff_reads_diff_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("the.diff");
        std::fs::write(&file, "diff --git a/x b/x\n+hello\n").unwrap();
        let mut args = base_args();
        args.diff_file = Some(file);
        let repo = tempdir().unwrap();
        let diff = resolve_direct_diff(&args, repo.path()).unwrap();
        assert_eq!(diff.text, "diff --git a/x b/x\n+hello\n");
    }

    #[test]
    fn test_resolve_direct_diff_file_empty_is_nothing_to_check() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("empty.diff");
        std::fs::write(&file, "   \n\n").unwrap();
        let mut args = base_args();
        args.diff_file = Some(file);
        let repo = tempdir().unwrap();
        assert_eq!(
            resolve_direct_diff(&args, repo.path()).unwrap().text.trim(),
            ""
        );
    }

    #[test]
    fn test_resolve_direct_diff_errors_when_the_diff_file_does_not_exist() {
        let mut args = base_args();
        args.diff_file = Some(PathBuf::from("/no/such/diff-file.diff"));
        let repo = tempdir().unwrap();
        let err = resolve_direct_diff(&args, repo.path()).unwrap_err();
        assert!(matches!(err, ActualError::IoError(_)));
    }

    /// A file section over the limit is left out and named; the rest of the
    /// diff is kept, in order. Text with no `diff --git` header belongs to no
    /// file, so over the limit it still fails.
    #[test]
    fn test_resolve_direct_diff_leaves_out_a_file_over_the_size_limit() {
        let cap = DIFF_PART_BYTES;
        let dir = tempdir().unwrap();
        let file = dir.path().join("big.diff");
        let small_a = "diff --git a/src/a.rs b/src/a.rs\n+fn a() {}\n";
        let big = format!(
            "diff --git a/package-lock.json b/package-lock.json\n+{}\n",
            "x".repeat(cap)
        );
        let small_b = "diff --git a/src/b.rs b/src/b.rs\n+fn b() {}\n";
        std::fs::write(&file, format!("{small_a}{big}{small_b}")).unwrap();
        let mut args = base_args();
        args.diff_file = Some(file.clone());
        let repo = tempdir().unwrap();

        let diff = resolve_direct_diff(&args, repo.path()).unwrap();
        assert_eq!(diff.too_large_files, vec!["package-lock.json"]);
        assert_eq!(diff.text, format!("{small_a}{small_b}"));

        std::fs::write(&file, "x".repeat(cap + 1)).unwrap();
        let err = resolve_direct_diff(&args, repo.path()).unwrap_err();
        assert!(
            err.to_string()
                .contains("KiB of text before its first `diff --git` line"),
            "{err}"
        );
    }

    /// Files that each fit a judge call but not, together, the most a check
    /// reads: the largest goes, not the one being read when the total went
    /// over, so as much of the change as possible is still checked.
    #[test]
    fn test_read_diff_leaves_out_the_largest_file_when_the_total_is_over() {
        let part = DIFF_PART_BYTES;
        let section = |path: &str, len: usize| {
            format!("diff --git a/{path} b/{path}\n+{}\n", "x".repeat(len))
        };
        let mediums: String = (1..=6)
            .map(|i| section(&format!("medium{i}.rs"), part * 19 / 20))
            .collect();
        let large = section("dir with space/large.rs", part * 39 / 40);
        let small = section("small.rs", 10);
        let input = format!("{large}{mediums}{small}");
        assert!(input.len() > MAX_DIFF_BYTES && input.len() - large.len() <= MAX_DIFF_BYTES);

        let diff = read_diff(input.as_bytes(), "test").unwrap();

        assert_eq!(diff.too_large_files, vec!["dir with space/large.rs"]);
        assert!(diff.too_large);
        assert!(
            diff.text == format!("{mediums}{small}"),
            "kept the wrong sections"
        );
    }

    /// A diff over the parts one check may judge loses its largest files,
    /// named after any file left out for its own size, until the rest fits;
    /// one that fits is kept whole. `--max-rules 100` allows 3 parts.
    #[test]
    fn test_a_diff_file_over_the_parts_allowed_loses_its_largest_files() {
        let part = DIFF_PART_BYTES;
        let section = |path: &str, len: usize| {
            format!("diff --git a/{path} b/{path}\n+{}\n", "x".repeat(len))
        };
        // Five files of just over half a part: no two share one, so five parts.
        let files: Vec<String> = (1..=5)
            .map(|i| section(&format!("f{i}.rs"), part / 2 + i))
            .collect();
        let lock = section("huge.lock", part + 1);
        let dir = tempdir().unwrap();
        let file = dir.path().join("change.diff");
        std::fs::write(&file, format!("{lock}{}", files.concat())).unwrap();
        let mut args = base_args();
        args.diff_file = Some(file);
        args.max_rules = 100;
        assert_eq!(args.parts_allowed(), 3);

        let fitted = resolve_direct_diff(&args, dir.path()).unwrap();
        assert_eq!(fitted.too_large_files, vec!["huge.lock", "f4.rs", "f5.rs"]);
        assert_eq!(fitted.text, files[..3].concat());
        assert!(fitted.too_large);

        args.max_rules = 10;
        let whole = resolve_direct_diff(&args, dir.path()).unwrap();
        assert_eq!(whole.text, files.concat());
        assert_eq!(whole.too_large_files, vec!["huge.lock"]);
        assert!(!whole.too_large);
    }

    /// A lockfile larger than the budget, though well under the 1 MiB read
    /// cap, is left out rather than sent: the judge's context could not hold it.
    #[test]
    fn test_read_diff_leaves_out_a_file_the_judge_prompt_could_not_carry() {
        let small = "diff --git a/src/a.rs b/src/a.rs\n+fn a() {}\n";
        let lock = format!(
            "diff --git a/pnpm-lock.yaml b/pnpm-lock.yaml\n+{}\n",
            "x".repeat(DIFF_PART_BYTES + 1)
        );
        let diff = read_diff(format!("{lock}{small}").as_bytes(), "test").unwrap();
        assert_eq!(diff.too_large_files, vec!["pnpm-lock.yaml"]);
        assert_eq!(diff.text, small);
    }

    /// The note names at most ten files, then counts the rest, and says
    /// whether the whole change or only the files' own changes were too large.
    #[test]
    fn test_skipped_note_names_ten_files_and_counts_the_rest() {
        let diff = |skipped: Vec<String>, too_large| Diff {
            text: String::new(),
            too_large_files: skipped,
            too_large,
            ..Diff::default()
        };
        let skipped: Vec<String> = (1..=12).map(|i| format!("gen{i:02}.txt")).collect();
        let note = skipped_note(&diff(skipped.clone(), true)).unwrap();
        assert!(
            note.starts_with("This change is too large to check in full against your rules, so these files were left out. Review them yourself"),
            "{note}"
        );
        assert!(note.ends_with("gen09.txt, gen10.txt, and 2 more"), "{note}");
        let note = skipped_note(&diff(skipped[..1].to_vec(), true)).unwrap();
        assert_eq!(
            note,
            "This change is too large to check in full against your rules, so this file was left out. Review it yourself: gen01.txt"
        );
        let note = skipped_note(&diff(skipped[..2].to_vec(), false)).unwrap();
        assert_eq!(
            note,
            "The changes to these files are too large to check against your rules, so they were left out. Review them yourself: gen01.txt, gen02.txt"
        );
        let note = skipped_note(&diff(vec!["pnpm-lock.yaml".into()], false)).unwrap();
        assert_eq!(
            note,
            "The changes to this file are too large to check against your rules, so it was left out. Review it yourself: pnpm-lock.yaml"
        );
        assert_eq!(skipped_note(&diff(Vec::new(), false)), None);
    }

    /// A header without `a/` and `b/` prefixes is named as written.
    #[test]
    fn test_read_diff_names_an_unprefixed_header() {
        let input = format!("diff --git old new\n+{}\n", "x".repeat(DIFF_PART_BYTES));
        let diff = read_diff(input.as_bytes(), "test").unwrap();
        assert_eq!(diff.too_large_files, vec!["old new"]);
    }

    const GOOD_A: &str = "diff --git a/a.rs b/a.rs\n+fn a() {}\n";
    const GOOD_Z: &str = "diff --git a/z.rs b/z.rs\n+fn z() {}\n";

    fn latin1_section(path: &str) -> Vec<u8> {
        format!("diff --git a/{path} b/{path}\n+caf")
            .into_bytes()
            .into_iter()
            .chain(*b"\xe9\n")
            .collect()
    }

    /// A file that is not UTF-8 is left out and named; the files around it
    /// are kept.
    #[test]
    fn test_read_diff_leaves_out_a_file_that_is_not_utf8() {
        let input = [
            GOOD_A.as_bytes(),
            &latin1_section("notes.txt"),
            GOOD_Z.as_bytes(),
        ]
        .concat();
        let diff = read_diff(&input[..], "test").unwrap();
        assert_eq!(diff.text, format!("{GOOD_A}{GOOD_Z}"));
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "This file is not valid UTF-8 text, so it was left out. Review it yourself: notes.txt"
        );
    }

    #[test]
    fn test_read_diff_names_every_file_that_is_not_utf8() {
        let input = [
            latin1_section("a.txt").as_slice(),
            GOOD_Z.as_bytes(),
            &latin1_section("b.txt"),
        ]
        .concat();
        let diff = read_diff(&input[..], "test").unwrap();
        assert_eq!(diff.text, GOOD_Z);
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "These files are not valid UTF-8 text, so they were left out. Review them yourself: a.txt, b.txt"
        );
    }

    /// A file too large and a file that is not UTF-8 each get their own
    /// sentence in the one note.
    #[test]
    fn test_read_diff_names_a_file_too_large_and_a_file_that_is_not_utf8() {
        let big = format!(
            "diff --git a/big.json b/big.json\n+{}\n",
            "x".repeat(DIFF_PART_BYTES)
        );
        let input = [
            big.as_bytes(),
            &latin1_section("notes.txt"),
            GOOD_Z.as_bytes(),
        ]
        .concat();
        let diff = read_diff(&input[..], "test").unwrap();
        assert_eq!(diff.text, GOOD_Z);
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "The changes to this file are too large to check against your rules, so it was left out. Review it yourself: big.json\n\
             This file is not valid UTF-8 text, so it was left out. Review it yourself: notes.txt"
        );
    }

    /// Text before the first header belongs to no file, so one that is not
    /// UTF-8 can't be left out.
    #[test]
    fn test_read_diff_refuses_a_preamble_that_is_not_utf8() {
        let input = [&b"caf\xe9\n"[..], GOOD_A.as_bytes()].concat();
        let err = read_diff(&input[..], "test").unwrap_err();
        assert!(err.to_string().contains("not valid UTF-8"), "{err}");
    }

    /// Bytes of a section that is dropped for not being UTF-8 must not count
    /// against the budget, or a valid file is evicted as too large.
    #[test]
    fn test_read_diff_does_not_count_files_that_are_not_utf8_against_the_budget() {
        let mut input = Vec::new();
        for i in 0..6 {
            input.extend(format!("diff --git a/l{i}.txt b/l{i}.txt\n+").into_bytes());
            input.extend(std::iter::repeat_n(b'\xe9', 150 * 1024));
            input.push(b'\n');
        }
        let good = format!(
            "diff --git a/good.rs b/good.rs\n+{}\n",
            "x".repeat(155 * 1024)
        );
        input.extend(good.as_bytes());
        let diff = read_diff(&input[..], "test").unwrap();
        assert_eq!(diff.text, good);
        assert!(
            diff.too_large_files.is_empty(),
            "{:?}",
            diff.too_large_files
        );
        assert!(!diff.too_large);
        assert_eq!(diff.not_utf8.len(), 6);
    }

    /// A fake `git` in `dir`: a call with the argument `arg` runs `commands`,
    /// every other call goes to the real git.
    #[cfg(unix)]
    fn fake_git(dir: &StdPath, arg: &str, commands: &str) {
        use std::os::unix::fs::PermissionsExt;
        let real = String::from_utf8(
            std::process::Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let script = dir.join("git");
        let body = format!(
            "#!/bin/sh\ncase \" $* \" in\n*\" {arg} \"*) {commands} ;;\nesac\nexec {} \"$@\"\n",
            real.trim()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Set in the child test process `run_with_fake_git` starts, to the
    /// folder that holds the fake `git`.
    #[cfg(unix)]
    const FAKE_GIT_DIR: &str = "ACTUAL_TEST_FAKE_GIT_DIR";

    /// Runs the test `name` again in a child test process whose `PATH` starts
    /// with a fake `git` (see [`fake_git`]) in a new folder, and checks that it
    /// passed. `commands` gets that folder. The fake has to come first on
    /// `PATH`, which every test that runs git reads, so changing it in this
    /// process would hand the fake to tests running beside this one. Holds
    /// `ENV_MUTEX` meanwhile, since tests that clear `PATH` hold it.
    #[cfg(unix)]
    fn run_with_fake_git(name: &str, arg: &str, commands: impl FnOnce(&StdPath) -> String) {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let bin = tempdir().unwrap();
        fake_git(bin.path(), arg, &commands(bin.path()));
        let bin = bin.path();
        let path = std::env::var("PATH").unwrap_or_default();
        let (_, module) = module_path!().split_once("::").unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{name}"), "--test-threads=1"])
            .env("PATH", format!("{}:{path}", bin.display()))
            .env(FAKE_GIT_DIR, bin)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success(), "{out}");
        assert!(out.contains("1 passed"), "{out}");
    }

    /// When the diff can't be read, git is stopped and reaped, not left
    /// running or as a zombie behind the error.
    #[cfg(unix)]
    #[test]
    fn test_working_tree_diff_stops_and_reaps_git_when_the_diff_is_unreadable() {
        let Some(bin) = std::env::var_os(FAKE_GIT_DIR).map(PathBuf::from) else {
            // Text before any header, over the limit, then git keeps running.
            run_with_fake_git(
                "test_working_tree_diff_stops_and_reaps_git_when_the_diff_is_unreadable",
                "diff",
                |bin| {
                    format!(
                        "echo $$ > {}; head -c {} /dev/zero | tr '\\0' x; exec sleep 60",
                        bin.join("pid").display(),
                        DIFF_PART_BYTES + 128 * 1024
                    )
                },
            );
            return;
        };
        let repo = git_repo_with_baseline();
        let pid_file = bin.join("pid");
        let started = std::time::Instant::now();
        let err = working_tree_diff(repo.path()).unwrap_err();
        assert!(err.to_string().contains("can't be checked"), "{err}");
        assert!(
            started.elapsed().as_secs() < 30,
            "git was waited on, not stopped"
        );
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        // `kill -0` succeeds on a zombie too, so this also fails if git was not reaped.
        let alive = std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "git {} is still running or not reaped", pid.trim());
    }

    /// Direct mode with files left out, as text and `--json`, with and
    /// without anything left to judge, and with `--selection-only`. No
    /// runner is available here, so a run that reaches the judge, like one
    /// with every file left out, couldn't check and exits 6.
    #[test]
    fn test_exec_direct_reports_files_too_large_to_check() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _no_claude = EnvGuard::set("CLAUDE_BINARY", "/nonexistent/path/to/claude");
        let root = seed(&[("cross-cutting-token-signing-1c57.md", OAUTH_DOC)]);
        let big = format!(
            "diff --git a/package-lock.json b/package-lock.json\n+{}\n",
            "x".repeat(DIFF_PART_BYTES)
        );
        let small = "diff --git a/services/auth/oauth/sign.rs b/services/auth/oauth/sign.rs\n--- a/services/auth/oauth/sign.rs\n+++ b/services/auth/oauth/sign.rs\n@@ -1 +1 @@\n+sign_rs256();\n";
        let diff_dir = tempdir().unwrap();
        let with_small = diff_dir.path().join("with-small.diff");
        std::fs::write(&with_small, format!("{small}{big}")).unwrap();
        let only_big = diff_dir.path().join("only-big.diff");
        std::fs::write(&only_big, &big).unwrap();

        let mut args = base_args();
        args.repo = Some(root.path().to_path_buf());
        args.rules_dir = Some(crate::rules::rules_dir(root.path()));
        args.no_rank = true;
        for (file, json, selection_only, exit) in [
            (&with_small, false, true, 0),
            (&only_big, false, true, 0),
            (&with_small, false, false, 6),
            (&with_small, true, false, 6),
            (&only_big, false, false, 6),
            (&only_big, true, false, 6),
        ] {
            args.diff_file = Some(file.clone());
            args.json = json;
            args.selection_only = selection_only;
            assert_eq!(
                exit_code_of(exec(&args)),
                exit,
                "{file:?} json={json} selection_only={selection_only}"
            );
        }
    }

    /// The exit code `handle_result` turns `result` into.
    fn exit_code_of(result: Result<(), ActualError>) -> i32 {
        result.err().map_or(0, |e| e.exit_code())
    }

    /// Direct mode treats a file that is not UTF-8 like one too large: it is
    /// named, and a change made only of such files couldn't be checked.
    #[test]
    fn test_exec_direct_names_a_file_that_is_not_utf8() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _no_claude = EnvGuard::set("CLAUDE_BINARY", "/nonexistent/path/to/claude");
        let root = seed(&[("cross-cutting-token-signing-1c57.md", OAUTH_DOC)]);
        let diff_dir = tempdir().unwrap();
        let only_latin1 = diff_dir.path().join("only-latin1.diff");
        std::fs::write(&only_latin1, latin1_section("notes.txt")).unwrap();

        let mut args = base_args();
        args.repo = Some(root.path().to_path_buf());
        args.rules_dir = Some(crate::rules::rules_dir(root.path()));
        args.no_rank = true;
        args.diff_file = Some(only_latin1);
        for json in [false, true] {
            args.json = json;
            assert_eq!(exit_code_of(exec(&args)), 6, "json={json}");
        }

        let diff = resolve_direct_diff(&args, root.path()).unwrap();
        assert_eq!(diff.text, "");
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "This file is not valid UTF-8 text, so it was left out. Review it yourself: notes.txt"
        );
        assert_eq!(
            not_checked_report(&diff),
            serde_json::json!({
                "status": "not_checked",
                "reason": "files_skipped",
                "detail": "every changed path was left out of the check",
                "documents_selected": 0,
                "skipped_files": ["notes.txt"],
                "left_out": [{"path": "notes.txt", "reason": "not_utf8"}],
                "coverage": {"changed_files": 1, "judged_files": 0},
            })
        );
    }

    /// A changed file that is not UTF-8 is left out of the working-tree diff
    /// and named; the other changes are kept.
    #[test]
    fn test_working_tree_diff_leaves_out_a_file_that_is_not_utf8() {
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("latin1.txt"), b"caf\xe9\n").unwrap();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 1 }\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap();
        assert!(diff.text.contains("service.rs"), "{}", diff.text);
        assert!(!diff.text.contains("latin1.txt"), "{}", diff.text);
        assert!(skipped_note(&diff).unwrap().ends_with("latin1.txt"));
    }

    /// The turn-start record reads the diff the same way, so a file that is
    /// not UTF-8 does not leave the turn without a digest.
    #[test]
    fn test_turn_start_digests_leave_out_a_file_that_is_not_utf8() {
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("latin1.txt"), b"caf\xe9\n").unwrap();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 1 }\n").unwrap();
        let (digest, files, _) = turn_start_digests(repo.path(), "HEAD");
        assert!(digest.is_some());
        assert_eq!(files.keys().collect::<Vec<_>>(), vec!["service.rs"]);
    }

    /// A repository inside the working tree, committed or not.
    fn nested_repo(parent: &StdPath, name: &str, committed: bool) {
        let dir = parent.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("lib.rs"), "fn nested() {}\n").unwrap();
        if committed {
            run_git(&dir, &["add", "."]);
            run_git(&dir, &["commit", "-q", "-m", "inner"]);
        }
    }

    /// Git 2.52 and older refuse to add a repository that has no commit yet and
    /// 2.53 and newer fail the diff over it, either of which used to fail the
    /// whole diff. It is left out and named; the rest is kept.
    #[test]
    fn test_working_tree_diff_leaves_out_a_nested_repository_with_no_commit() {
        let repo = git_repo_with_baseline();
        nested_repo(repo.path(), "nested", false);
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 1 }\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap();
        assert!(diff.text.contains("service.rs"), "{}", diff.text);
        assert!(!diff.text.contains("nested"), "{}", diff.text);
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "Git found no commit in this nested repository, so it was left out. Review it yourself: nested"
        );
    }

    /// Names the repository the child run of
    /// [`test_working_tree_diff_ignores_a_git_hooks_repository_variables`] checks.
    const HOOK_REPO: &str = "ACTUAL_TEST_HOOK_REPO";

    /// A git hook exports `GIT_DIR` and `GIT_INDEX_FILE` for the repository it
    /// runs in, and sometimes `GIT_WORK_TREE`. Inherited, they would make
    /// every git call answer for that repository, so the nested one would read
    /// as having the outer repository's commit and be handed to git again.
    /// The variables are set only on a child run of this test, so no other
    /// test's git ever sees them.
    #[test]
    fn test_working_tree_diff_ignores_a_git_hooks_repository_variables() {
        let Some(root) = std::env::var_os(HOOK_REPO).map(PathBuf::from) else {
            let repo = git_repo_with_baseline();
            nested_repo(repo.path(), "nested", false);
            std::fs::write(repo.path().join("service.rs"), "fn handler() { 1 }\n").unwrap();
            let git_dir = repo.path().join(".git");
            let (_, module) = module_path!().split_once("::").unwrap();
            let name = "test_working_tree_diff_ignores_a_git_hooks_repository_variables";
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("{module}::{name}"), "--test-threads=1"])
                .env(HOOK_REPO, repo.path())
                .env("GIT_DIR", &git_dir)
                .env("GIT_WORK_TREE", repo.path())
                .env("GIT_INDEX_FILE", git_dir.join("index"))
                .output()
                .unwrap();
            let out = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success(), "{out}");
            assert!(out.contains("1 passed"), "{out}");
            return;
        };
        let diff = working_tree_diff(&root).unwrap();
        assert!(diff.text.contains("service.rs"), "{}", diff.text);
        assert!(!diff.text.contains("nested"), "{}", diff.text);
        assert_eq!(diff.no_commit, vec!["nested"]);
    }

    /// The list is git's own, less the two variables that carry `-c` settings,
    /// so a git that adds a repository variable fails here rather than letting
    /// it through.
    #[test]
    fn test_git_repository_variables_match_gits_own_list() {
        let output = std::process::Command::new("git")
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .expect("git is available in the test environment");
        let mut gits: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|name| !matches!(*name, "GIT_CONFIG_PARAMETERS" | "GIT_CONFIG_COUNT"))
            .map(str::to_string)
            .collect();
        let mut ours: Vec<String> = GIT_REPOSITORY_VARIABLES
            .iter()
            .map(|name| name.to_string())
            .collect();
        gits.sort();
        ours.sort();
        assert_eq!(ours, gits);
    }

    /// Every such repository is left out, not only the first one git would
    /// name, including one with a space and one in a folder. The repository
    /// with a commit beside them is left out too, with its own reason.
    #[test]
    fn test_working_tree_diff_leaves_out_every_nested_repository_with_no_commit() {
        let repo = git_repo_with_baseline();
        nested_repo(repo.path(), "a nested", false);
        nested_repo(repo.path(), "deep/b", false);
        nested_repo(repo.path(), "c", true);
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 1 }\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap();
        assert!(diff.text.contains("service.rs"), "{}", diff.text);
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "Git found no commit in these nested repositories, so they were left out. Review them yourself: a nested, deep/b\nThis folder is a repository of its own, so the changes inside it weren't checked. Review it yourself: c"
        );
    }

    #[test]
    fn test_working_tree_diff_on_an_unborn_branch_leaves_out_a_nested_repository() {
        let repo = tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        std::fs::write(repo.path().join("new.rs"), "fn new_file() {}\n").unwrap();
        nested_repo(repo.path(), "nested", false);
        let diff = working_tree_diff(repo.path()).unwrap();
        assert!(diff.text.contains("new.rs"), "{}", diff.text);
        assert!(skipped_note(&diff).unwrap().ends_with("nested"));
    }

    /// A repository with no commit among the rules is left out of the add like
    /// any other, and isn't named: the rules are never part of the diff.
    #[test]
    fn test_working_tree_diff_does_not_name_a_nested_repository_among_the_rules() {
        let repo = git_repo_with_baseline();
        nested_repo(
            &repo.path().join(crate::rules::RULES_DIR_NAME),
            "drafts",
            false,
        );
        let diff = working_tree_diff(repo.path()).unwrap();
        assert_eq!(diff.text, "");
        assert!(diff.left_out().is_empty(), "{:?}", diff.left_out());
    }

    /// When every changed path is a repository with no commit, there is
    /// nothing to judge: the report says so and names the repository.
    #[test]
    fn test_working_tree_diff_of_only_a_nested_repository_with_no_commit_is_not_checked() {
        let repo = git_repo_with_baseline();
        nested_repo(repo.path(), "scratch", false);
        let diff = working_tree_diff(repo.path()).unwrap();
        assert_eq!(diff.text, "");
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "Git found no commit in this nested repository, so it was left out. Review it yourself: scratch"
        );
        assert_eq!(
            not_checked_report(&diff),
            serde_json::json!({
                "status": "not_checked",
                "reason": "files_skipped",
                "detail": "every changed path was left out of the check",
                "documents_selected": 0,
                "skipped_files": ["scratch"],
                "left_out": [{"path": "scratch", "reason": "no_commit"}],
                "coverage": {"changed_files": 1, "judged_files": 0},
            })
        );
    }

    /// A glob character in the repository's name excludes only that path, not
    /// the untracked files the glob would match.
    #[test]
    fn test_working_tree_diff_excludes_only_a_nested_repository_named_like_a_glob() {
        let repo = git_repo_with_baseline();
        nested_repo(repo.path(), "fresh*", false);
        std::fs::write(repo.path().join("fresh_file.rs"), "fn handler() { 1 }\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap();
        assert!(diff.text.contains("fresh_file.rs"), "{}", diff.text);
        assert!(skipped_note(&diff).unwrap().ends_with(": fresh*"));
    }

    /// When git refuses the add, its message is reported and the add is not
    /// tried a second time.
    #[cfg(unix)]
    #[test]
    fn test_working_tree_diff_reports_the_refusal_of_the_add_beside_a_nested_repository() {
        let Some(bin) = std::env::var_os(FAKE_GIT_DIR).map(PathBuf::from) else {
            run_with_fake_git(
                "test_working_tree_diff_reports_the_refusal_of_the_add_beside_a_nested_repository",
                "--intent-to-add",
                |bin| {
                    format!(
                        "echo x >> {0}; echo \"refused $(wc -l < {0} | tr -d ' ')\" >&2; exit 1",
                        bin.join("calls").display()
                    )
                },
            );
            return;
        };
        let repo = git_repo_with_baseline();
        nested_repo(repo.path(), "nested", false);
        let err = working_tree_diff(repo.path()).unwrap_err().to_string();
        assert!(err.contains("refused 1"), "{err}");
        let calls = std::fs::read_to_string(bin.join("calls")).unwrap();
        assert_eq!(calls.lines().count(), 1);
    }

    /// A repository inside `parent` at `name`, with one commit.
    fn repository_with_a_commit(parent: &StdPath, name: &str) -> PathBuf {
        let dir = parent.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("lib.rs"), "fn nested() {}\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "inner"]);
        dir
    }

    /// A submodule's section from `git diff`: the pointer moved, and the
    /// only change is the `Subproject commit` line.
    const GITLINK_MOVED: &str = "diff --git a/vendor/lib b/vendor/lib\nindex 0bcbea2..fa1f64d 160000\n--- a/vendor/lib\n+++ b/vendor/lib\n@@ -1 +1 @@\n-Subproject commit 0bcbea2a61752d56aee16b44a434fca40361ce4f\n+Subproject commit fa1f64d876f1ac62d7cd11b7fa5d83146a5c43fe\n";

    /// A gitlink's section holds nothing to judge: it is left out of the
    /// text, named, and given its reason; the files around it are kept.
    #[test]
    fn test_read_diff_leaves_out_a_gitlink_and_names_it() {
        let input = format!("{GOOD_A}{GITLINK_MOVED}{GOOD_Z}");
        let diff = read_diff(input.as_bytes(), "test").unwrap();
        assert_eq!(diff.text, format!("{GOOD_A}{GOOD_Z}"));
        assert_eq!(diff.gitlinks, vec!["vendor/lib"]);
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "This folder is a repository of its own, so the changes inside it weren't checked. Review it yourself: vendor/lib"
        );
        assert_eq!(
            diff.left_out_with_reasons(),
            vec![LeftOut {
                path: "vendor/lib",
                reason: LeftOutReason::NestedRepository
            }]
        );
        assert_eq!(
            diff.coverage(&diff.text),
            Coverage {
                changed_files: 3,
                judged_files: 2
            }
        );
    }

    /// Only the header's mode makes a gitlink: a file whose text says
    /// `Subproject commit`, or a hand-made diff with no modes, is judged.
    #[test]
    fn test_is_gitlink_reads_the_mode_in_the_header_only() {
        assert!(is_gitlink(GITLINK_MOVED));
        assert!(is_gitlink(
            "diff --git a/n b/n\nnew file mode 160000\nindex 0000000..0bcbea2\n--- /dev/null\n+++ b/n\n@@ -0,0 +1 @@\n+Subproject commit 0bcbea2\n"
        ));
        assert!(is_gitlink(
            "diff --git a/n b/n\ndeleted file mode 160000\nindex 0bcbea2..0000000\n--- a/n\n+++ /dev/null\n@@ -1 +0,0 @@\n-Subproject commit 0bcbea2\n"
        ));
        assert!(is_gitlink(
            "diff --git a/n b/n\nold mode 100644\nnew mode 160000\n--- a/n\n+++ b/n\n@@ -1 +1 @@\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d\n"
        ));
        assert!(!is_gitlink(
            "diff --git a/n b/n\n--- a/n\n+++ b/n\n@@ -1 +1 @@\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d\n"
        ));
        // A 160000 header with code that is not a commit line is judged: no
        // hunk header, code after the hash, or code on a context line.
        for hidden in [
            "diff --git a/v b/v\nnew mode 160000\n--- a/v\n+++ b/v\n+fn smuggled() {}\n",
            "diff --git a/v b/v\nnew mode 160000\n--- a/v\n+++ b/v\n@@ -1 +1 @@\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d; fn smuggled() {}\n",
            "diff --git a/v b/v\nnew mode 160000\n--- a/v\n+++ b/v\n@@ -1 +1,2 @@\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d\n fn smuggled() {}\n",
            "diff --git a/v b/v\nnew mode 160000\n+fn smuggled() {}\n--- a/v\n+++ b/v\n@@ -1 +1 @@\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d\n",
            "diff --git a/v b/v\nnew mode 160000\n--- a/v\n+++ b/v\n@@ -1 +1 @@ fn smuggled() {}\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d\n",
            "diff --git a/v b/v\nnew mode 160000\n--- a/v\n+++ b/v\n@@ -1 +1 @@\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d\n@@ +fn smuggled() {}\n",
        ] {
            assert!(!is_gitlink(hidden), "{hidden}");
        }
        assert!(is_gitlink(
            "diff --git a/n b/n\nindex 0bcbea2..fa1f64d 160000\n--- a/n\n+++ b/n\n@@ -1 +1 @@\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d-dirty\n"
        ));
        assert!(!is_gitlink(
            "diff --git a/notes.md b/notes.md\nindex 1111111..2222222 100644\n--- a/notes.md\n+++ b/notes.md\n@@ -1 +1 @@\n+index 0bcbea2..fa1f64d 160000\n"
        ));
    }

    /// A section whose header says `160000` but whose hunks change other
    /// lines, as a hand-made diff can, is judged like any file: nothing in it
    /// is dropped.
    #[test]
    fn test_read_diff_judges_a_160000_header_with_real_hunk_lines() {
        let section = "diff --git a/vendor/lib b/vendor/lib\nnew mode 160000\n--- a/vendor/lib\n+++ b/vendor/lib\n@@ -1 +1,2 @@\n-Subproject commit 0bcbea2\n+Subproject commit fa1f64d\n+fn smuggled() {}\n";
        assert!(!is_gitlink(section));
        let diff = read_diff(format!("{GOOD_A}{section}").as_bytes(), "test").unwrap();
        assert_eq!(diff.text, format!("{GOOD_A}{section}"));
        assert!(diff.left_out().is_empty(), "{:?}", diff.left_out());
        assert_eq!(
            diff.coverage(&diff.text),
            Coverage {
                changed_files: 2,
                judged_files: 2
            }
        );
    }

    /// A nested repository with a commit reaches the diff only as its
    /// commit. It is left out and named, and the rest is judged: one of the
    /// two changed paths.
    #[test]
    fn test_working_tree_diff_leaves_out_a_nested_repository_with_a_commit() {
        let repo = git_repo_with_baseline();
        repository_with_a_commit(repo.path(), "vendor/lib");
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 1 }\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap();
        assert!(diff.text.contains("service.rs"), "{}", diff.text);
        assert!(!diff.text.contains("Subproject commit"), "{}", diff.text);
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "This folder is a repository of its own, so the changes inside it weren't checked. Review it yourself: vendor/lib"
        );
        assert_eq!(
            diff.coverage(&diff.text),
            Coverage {
                changed_files: 2,
                judged_files: 1
            }
        );
    }

    /// A committed submodule whose commit moved is left out and named the
    /// same way, whatever `diff.submodule` the user set.
    #[test]
    fn test_working_tree_diff_leaves_out_a_submodule_whose_commit_moved() {
        let repo = git_repo_with_baseline();
        let inner = repository_with_a_commit(repo.path(), "vendor/lib");
        run_git(repo.path(), &["add", "vendor/lib"]);
        run_git(repo.path(), &["commit", "-q", "-m", "add vendor/lib"]);
        std::fs::write(inner.join("lib.rs"), "fn nested() { 2 }\n").unwrap();
        run_git(&inner, &["commit", "-q", "-am", "move"]);
        // A user's own submodule format doesn't change what is left out.
        run_git(repo.path(), &["config", "diff.submodule", "log"]);
        let diff = working_tree_diff(repo.path()).unwrap();
        assert_eq!(diff.text, "");
        assert_eq!(diff.gitlinks, vec!["vendor/lib"]);
        assert_eq!(
            skipped_note(&diff).unwrap(),
            "This folder is a repository of its own, so the changes inside it weren't checked. Review it yourself: vendor/lib"
        );
        assert_eq!(
            diff.coverage(&diff.text),
            Coverage {
                changed_files: 1,
                judged_files: 0
            }
        );
    }

    /// The digest that tells one turn's change from another's reads what was
    /// left out: a submodule moved again, with the same judged text, is a
    /// different change, and so is one with no submodule at all. With nothing
    /// left out it is the text's digest, as it always was.
    #[test]
    fn test_diff_digest_reads_a_moved_gitlink() {
        let moved_again = GITLINK_MOVED.replace(
            "+Subproject commit fa1f64d876f1ac62d7cd11b7fa5d83146a5c43fe",
            "+Subproject commit 5d7a1c0e3b9f42d6a8e1c7b0f2d4e6a8c0b2d4f6",
        );
        let read =
            |gitlink: &str| read_diff(format!("{GOOD_A}{gitlink}").as_bytes(), "test").unwrap();
        let (first, second, none) = (read(GITLINK_MOVED), read(&moved_again), read(""));
        assert_eq!(first.text, second.text);
        assert_eq!(first.text, none.text);
        assert_ne!(first.digest(), second.digest());
        assert_ne!(first.digest(), none.digest());
        assert_eq!(none.digest(), governance_session::content_digest(GOOD_A));
        assert_eq!(first.digest(), read(GITLINK_MOVED).digest());
    }

    /// The turn-start record digests what was left out too, so a turn that
    /// only moves a submodule is not read as unchanged since it started.
    #[test]
    fn test_turn_start_digest_changes_when_a_submodule_moves() {
        let repo = git_repo_with_baseline();
        let inner = repository_with_a_commit(repo.path(), "vendor/lib");
        let (before, _, _) = turn_start_digests(repo.path(), "HEAD");
        std::fs::write(inner.join("lib.rs"), "fn nested() { 2 }\n").unwrap();
        run_git(&inner, &["commit", "-q", "-am", "move"]);
        let (after, _, _) = turn_start_digests(repo.path(), "HEAD");
        assert!(before.is_some() && after.is_some());
        assert_ne!(before, after);
    }

    /// When every change is a nested repository, nothing was judged: the
    /// report says so and gives the reason, and direct mode exits 6.
    #[test]
    fn test_exec_direct_of_only_a_nested_repository_is_not_checked() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _no_claude = EnvGuard::set("CLAUDE_BINARY", "/nonexistent/path/to/claude");
        let repo = git_repo_with_baseline();
        repository_with_a_commit(repo.path(), "vendor/lib");

        let diff = working_tree_diff(repo.path()).unwrap();
        assert_eq!(diff.text, "");
        assert_eq!(
            not_checked_report(&diff),
            serde_json::json!({
                "status": "not_checked",
                "reason": "files_skipped",
                "detail": "every changed path was left out of the check",
                "documents_selected": 0,
                "skipped_files": ["vendor/lib"],
                "left_out": [{"path": "vendor/lib", "reason": "nested_repository"}],
                "coverage": {"changed_files": 1, "judged_files": 0},
            })
        );

        let diff_dir = tempdir().unwrap();
        let only_gitlink = diff_dir.path().join("only-gitlink.diff");
        std::fs::write(&only_gitlink, GITLINK_MOVED).unwrap();
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.diff_file = Some(only_gitlink);
        args.no_rank = true;
        for json in [false, true] {
            args.json = json;
            assert_eq!(exit_code_of(exec(&args)), 6, "json={json}");
        }
    }

    /// A file that fits stays even when a larger one follows it: the
    /// lockfile goes, not the source file read before it.
    #[test]
    fn test_read_diff_keeps_a_file_that_fits_when_a_larger_one_follows() {
        let section = |path: &str, len: usize| {
            format!("diff --git a/{path} b/{path}\n+{}\n", "x".repeat(len))
        };
        let handler = section("apps/api/src/handler.ts", DIFF_PART_BYTES / 2);
        let lock = section("pnpm-lock.yaml", DIFF_PART_BYTES);
        let small = section("src/small.ts", 100);
        let diff = read_diff(format!("{handler}{lock}{small}").as_bytes(), "test").unwrap();
        assert_eq!(diff.too_large_files, vec!["pnpm-lock.yaml"]);
        assert!(
            diff.text == format!("{handler}{small}"),
            "kept the wrong sections"
        );
    }

    /// Text before the first header is never left out, but a file is left out
    /// to make room for it; only a preamble over a part by itself fails.
    #[test]
    fn test_read_diff_keeps_a_preamble_and_leaves_out_a_file_instead() {
        let part = DIFF_PART_BYTES;
        let preamble = format!("{}\n", "p".repeat(part * 6 / 10));
        let files: Vec<String> = (1..=7)
            .map(|i| {
                format!(
                    "diff --git a/f{i}.rs b/f{i}.rs\n+{}\n",
                    "x".repeat(part * 9 / 10)
                )
            })
            .collect();
        let diff = read_diff(format!("{preamble}{}", files.concat()).as_bytes(), "test").unwrap();
        assert_eq!(diff.too_large_files, vec!["f7.rs"]);
        assert!(
            diff.text == format!("{preamble}{}", files[..6].concat()),
            "kept the wrong text"
        );
    }

    /// The note names the real file: a path holding ` b/` stays whole, and a
    /// name git C-quotes comes back unquoted.
    #[test]
    fn test_read_diff_names_paths_with_spaces_and_quoted_bytes() {
        let big = "x".repeat(DIFF_PART_BYTES);
        let input = format!(
            "diff --git a/docs b/big.json b/docs b/big.json\n+{big}\n\
             diff --git \"a/donn\\303\\251es/caf\\303\\251.json\" \"b/donn\\303\\251es/caf\\303\\251.json\"\n+{big}\n\
             diff --git a/old name.rs b/new name.rs\n+{big}\n"
        );
        let diff = read_diff(input.as_bytes(), "test").unwrap();
        assert_eq!(
            diff.too_large_files,
            vec!["docs b/big.json", "données/café.json", "new name.rs"]
        );
    }

    #[test]
    fn test_working_tree_diff_reads_a_real_working_tree_change() {
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { todo!() }\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(diff.contains("service.rs"));
        assert!(diff.contains("todo!()"));
    }

    /// Rule selection reads the header paths behind `a/` and `b/`, so a git
    /// config that changes the prefixes must not change them here.
    #[test]
    fn test_working_tree_diff_keeps_a_and_b_prefixes_whatever_the_git_config() {
        for key in ["diff.noprefix", "diff.mnemonicPrefix"] {
            let repo = git_repo_with_baseline();
            run_git(repo.path(), &["config", key, "true"]);
            std::fs::write(repo.path().join("service.rs"), "fn handler() { 1 }\n").unwrap();
            let diff = working_tree_diff(repo.path()).unwrap().text;
            assert!(
                diff.contains("--- a/service.rs\n+++ b/service.rs\n"),
                "{key}: {diff}"
            );
        }
    }

    #[test]
    fn test_working_tree_diff_includes_an_untracked_new_file() {
        let repo = git_repo_with_baseline();
        std::fs::write(
            repo.path().join("brand_new.rs"),
            "fn freshly_created() {}\n",
        )
        .unwrap();
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(
            diff.contains("brand_new.rs"),
            "untracked files must appear in the default diff, got: {diff}"
        );
        assert!(diff.contains("freshly_created"));
    }

    #[test]
    fn test_working_tree_diff_omits_a_gitignored_untracked_file() {
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(repo.path().join("ignored.rs"), "fn secret() {}\n").unwrap();
        std::fs::write(repo.path().join("visible.rs"), "fn ok() {}\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(diff.contains("visible.rs"));
        assert!(
            !diff.contains("+++ b/ignored.rs"),
            "gitignored untracked files must stay out of the default diff, got: {diff}"
        );
        assert!(!diff.contains("fn secret()"));
    }

    /// A turn that changed nothing, after a refresh wrote rule files, has
    /// nothing to check.
    #[test]
    fn test_working_tree_diff_leaves_out_rule_files_refresh_wrote() {
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(crate::rules::RULES_DIR_NAME);
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("from-actual-ai.md"), "# Use Kafka\n").unwrap();
        assert_eq!(working_tree_diff(repo.path()).unwrap().text, "");

        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "rules"]);
        std::fs::write(rules.join("from-actual-ai.md"), "# Use Pulsar\n").unwrap();
        std::fs::write(rules.join("another.md"), "# Use Postgres\n").unwrap();
        std::fs::create_dir_all(repo.path().join("src/rules")).unwrap();
        std::fs::write(repo.path().join("src/rules/kafka.rs"), "fn produce() {}\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(diff.contains("+++ b/src/rules/kafka.rs"), "{diff}");
        assert!(!diff.contains(".actual/rules"), "{diff}");
    }

    /// A `.gitignore` line that hides the rules directory still leaves the
    /// rest of the change readable (#1092, moved from actual-plugin#151).
    #[test]
    fn test_working_tree_diff_reads_when_rules_dir_is_gitignored() {
        for pattern in ["*.actual", ".actual/rules/"] {
            let repo = git_repo_with_baseline();
            let rules = repo.path().join(crate::rules::RULES_DIR_NAME);
            std::fs::create_dir_all(&rules).unwrap();
            std::fs::write(rules.join("kafka.md"), "# Use Kafka\n").unwrap();
            std::fs::write(repo.path().join(".gitignore"), format!("{pattern}\n")).unwrap();
            std::fs::write(repo.path().join("producer.rs"), "fn produce() {}\n").unwrap();

            let diff = working_tree_diff(repo.path())
                .unwrap_or_else(|e| panic!("{pattern}: {e}"))
                .text;
            assert!(diff.contains("+fn produce() {}"), "{pattern}: {diff}");
            assert!(!diff.contains("Use Kafka"), "{pattern}: {diff}");
        }
    }

    /// The two fixes together: the add leaves out a repository with no commit,
    /// and must not hand git the rules exclude, which fails when `.gitignore`
    /// hides `.actual`.
    #[test]
    fn test_working_tree_diff_reads_a_gitignored_rules_dir_beside_a_nested_repository_with_no_commit(
    ) {
        for pattern in ["*.actual", ".actual/", ".actual/rules/"] {
            let repo = git_repo_with_baseline();
            let rules = repo.path().join(crate::rules::RULES_DIR_NAME);
            std::fs::create_dir_all(&rules).unwrap();
            std::fs::write(rules.join("kafka.md"), "# Use Kafka\n").unwrap();
            std::fs::write(repo.path().join(".gitignore"), format!("{pattern}\n")).unwrap();
            let nested = repo.path().join("nested");
            std::fs::create_dir(&nested).unwrap();
            run_git(&nested, &["init", "-q"]);
            std::fs::write(nested.join("lib.rs"), "fn nested() {}\n").unwrap();
            std::fs::write(repo.path().join("producer.rs"), "fn produce() {}\n").unwrap();

            let diff = working_tree_diff(repo.path()).unwrap_or_else(|e| panic!("{pattern}: {e}"));
            assert!(
                diff.text.contains("+fn produce() {}"),
                "{pattern}: {}",
                diff.text
            );
            assert!(!diff.text.contains("Use Kafka"), "{pattern}: {}", diff.text);
            assert!(!diff.text.contains("nested"), "{pattern}: {}", diff.text);
            assert!(
                skipped_note(&diff).unwrap().ends_with(": nested"),
                "{pattern}"
            );
        }
    }

    /// A rule file committed during the turn stays out of the diff against
    /// the turn's start too.
    #[test]
    fn test_working_tree_diff_from_leaves_out_rule_files_committed_in_the_turn() {
        let repo = git_repo_with_baseline();
        let base = git_stdout(repo.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        let rules = repo.path().join(crate::rules::RULES_DIR_NAME);
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("kafka.md"), "# Use Kafka\n").unwrap();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 5 }\n").unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "work and rules"]);

        let diff = working_tree_diff_from(repo.path(), &base).unwrap().text;
        assert!(diff.contains("+++ b/service.rs"), "{diff}");
        assert!(!diff.contains(".actual/rules"), "{diff}");
    }

    /// The base branch's newer commits aren't this branch's doing, so
    /// `--base` leaves them out, and a commit in this branch's own history is
    /// still diffed against as it is.
    #[test]
    fn test_base_leaves_out_what_the_base_branch_gained_since() {
        let repo = git_repo_with_baseline();
        let path = repo.path();
        run_git(path, &["branch", "-M", "trunk"]);
        run_git(path, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(path.join("mine.rs"), "fn mine() {}\n").unwrap();
        run_git(path, &["add", "."]);
        run_git(path, &["commit", "-q", "-m", "mine"]);
        run_git(path, &["checkout", "-q", "trunk"]);
        std::fs::write(path.join("theirs.rs"), "fn theirs() {}\n").unwrap();
        run_git(path, &["add", "."]);
        run_git(path, &["commit", "-q", "-m", "theirs"]);
        run_git(path, &["checkout", "-q", "feature"]);
        std::fs::write(path.join("unsaved.rs"), "fn unsaved() {}\n").unwrap();

        for (base, mine) in [("trunk", true), ("HEAD~1", true), ("HEAD", false)] {
            let args = ImplCheckArgs {
                base: Some(base.to_string()),
                ..base_args()
            };
            let diff = resolve_direct_diff(&args, path).unwrap().text;
            assert_eq!(diff.contains("+fn mine() {}"), mine, "{base}: {diff}");
            assert!(diff.contains("+fn unsaved() {}"), "{base}: {diff}");
            assert!(!diff.contains("theirs"), "{base}: {diff}");
        }
    }

    /// A base that names no commit, or shares no history with this branch, is
    /// an error and never an empty diff.
    #[test]
    fn test_base_must_name_a_commit_this_branch_shares_history_with() {
        let repo = git_repo_with_baseline();
        let path = repo.path();
        let blob = git_stdout(path, &["rev-parse", "HEAD:service.rs"]);
        let error = |base: &str| {
            let args = ImplCheckArgs {
                base: Some(base.to_string()),
                ..base_args()
            };
            resolve_direct_diff(&args, path)
                .map(|diff| diff.text)
                .unwrap_err()
                .to_string()
        };
        for base in ["--cached", "", "no-such-branch", blob.trim()] {
            let error = error(base);
            assert!(error.contains("is not a branch, tag or commit"), "{error}");
        }

        let branch = git_stdout(path, &["symbolic-ref", "--short", "HEAD"]);
        run_git(path, &["checkout", "-q", "--orphan", "island"]);
        run_git(path, &["commit", "-q", "-m", "island"]);
        let error = error(branch.trim());
        assert!(error.contains("shares no commit with HEAD"), "{error}");
    }

    #[test]
    fn test_working_tree_diff_does_not_mutate_the_real_index() {
        let repo = git_repo_with_baseline();
        std::fs::write(
            repo.path().join("service.rs"),
            "fn handler() { staged() }\n",
        )
        .unwrap();
        run_git(repo.path(), &["add", "service.rs"]);
        std::fs::write(repo.path().join("brand_new.rs"), "fn untracked() {}\n").unwrap();

        let cached_before = git_stdout(repo.path(), &["diff", "--cached"]);
        let staged_before = git_stdout(repo.path(), &["ls-files", "--stage"]);
        assert!(
            cached_before.contains("staged()"),
            "precondition: the real index must hold the staged edit"
        );

        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(diff.contains("brand_new.rs"));
        assert!(diff.contains("staged()"));

        assert_eq!(
            git_stdout(repo.path(), &["diff", "--cached"]),
            cached_before,
            "working_tree_diff must not change git diff --cached"
        );
        assert_eq!(
            git_stdout(repo.path(), &["ls-files", "--stage"]),
            staged_before,
            "working_tree_diff must not change the real index"
        );
        let status = git_stdout(repo.path(), &["status", "--porcelain"]);
        assert!(
            status.contains("?? brand_new.rs"),
            "the new file must still be untracked in the real repo, got: {status}"
        );
    }

    #[test]
    fn test_working_tree_diff_empty_when_nothing_changed() {
        let repo = git_repo_with_baseline();
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert_eq!(diff.trim(), "");
    }

    /// A repository with no commit yet: everything in the working tree that
    /// gitignore would not hide is the change, staged or not.
    #[test]
    fn test_working_tree_diff_on_an_unborn_branch_holds_the_whole_tree() {
        let repo = tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        let write = |name: &str, text: &str| std::fs::write(repo.path().join(name), text).unwrap();
        write(".gitignore", "ignored.rs\n");
        write("ignored.rs", "fn secret() {}\n");
        write("untracked.rs", "fn new_file() {}\n");
        write("staged.rs", "fn staged() {}\n");
        write("edited.rs", "fn first() {}\n");
        write("deleted.rs", "fn gone() {}\n");
        run_git(
            repo.path(),
            &["add", "staged.rs", "edited.rs", "deleted.rs"],
        );
        write("edited.rs", "fn second() {}\n");
        std::fs::remove_file(repo.path().join("deleted.rs")).unwrap();
        let rules = repo.path().join(crate::rules::RULES_DIR_NAME);
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("kafka.md"), "# Use Kafka\n").unwrap();
        std::fs::write(rules.join("staged.md"), "# Use Pulsar\n").unwrap();
        run_git(repo.path(), &["add", ".actual/rules/staged.md"]);
        let index_before = std::fs::read(repo.path().join(".git/index")).unwrap();

        let diff = working_tree_diff(repo.path()).unwrap().text;

        for line in ["+fn new_file() {}", "+fn staged() {}", "+fn second() {}"] {
            assert!(diff.contains(line), "{line} missing: {diff}");
        }
        for text in ["first", "gone", "secret", ".actual/rules"] {
            assert!(!diff.contains(text), "{text} must stay out: {diff}");
        }
        assert_eq!(
            std::fs::read(repo.path().join(".git/index")).unwrap(),
            index_before,
            "the real index must not change"
        );
    }

    #[test]
    fn test_working_tree_diff_on_an_empty_unborn_branch_is_empty() {
        let repo = tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        assert_eq!(working_tree_diff(repo.path()).unwrap().text, "");
        assert!(
            !repo.path().join(".git/index").exists(),
            "no real index may be created"
        );
    }

    /// An orphan branch in a repository with history has no commit of its
    /// own yet, so every file in the tree is new on it.
    #[test]
    fn test_working_tree_diff_on_an_orphan_branch_holds_the_whole_tree() {
        let repo = git_repo_with_baseline();
        run_git(repo.path(), &["checkout", "-q", "--orphan", "fresh"]);
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(diff.contains("+fn handler() {}"), "{diff}");
        assert!(diff.contains("+fn sign() {}"), "{diff}");
    }

    #[test]
    fn test_working_tree_diff_on_an_unborn_sha256_branch() {
        let repo = tempdir().unwrap();
        run_git(repo.path(), &["init", "-q", "--object-format=sha256"]);
        std::fs::write(repo.path().join("new.rs"), "fn new_file() {}\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(diff.contains("+++ b/new.rs"), "{diff}");
    }

    /// A branch whose commit is missing is a damaged repository, not a new
    /// one: the diff still fails instead of judging the whole tree.
    #[cfg(unix)]
    #[test]
    fn test_working_tree_diff_errors_when_the_branch_commit_is_missing() {
        let repo = git_repo_with_baseline();
        let head = head_of(repo.path());
        let objects = git_stdout(repo.path(), &["rev-parse", "--git-path", "objects"]);
        let object = repo
            .path()
            .join(objects.trim())
            .join(&head[..2])
            .join(&head[2..]);
        std::fs::remove_file(object).unwrap();
        let err = working_tree_diff(repo.path()).unwrap_err();
        assert!(matches!(err, ActualError::ConfigError(_)), "{err}");
    }

    #[test]
    fn test_working_tree_diff_errors_outside_a_git_repository() {
        let not_a_repo = tempdir().unwrap();
        let err = working_tree_diff(not_a_repo.path()).unwrap_err();
        assert!(matches!(err, ActualError::ConfigError(_)));
    }

    /// The working-tree diff leaves out a file too large to check instead of
    /// failing, and the hook still judges the rest and names the file. This
    /// also reads past the left-out file to the end, so a regression that
    /// stopped reading and left `git` blocked on a full pipe would hang here.
    #[test]
    fn test_working_tree_diff_leaves_out_a_file_over_the_size_limit() {
        let repo = git_repo_with_baseline();
        let oversized = "x".repeat(DIFF_PART_BYTES + 1);
        std::fs::write(repo.path().join("huge.txt"), oversized).unwrap();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 7 }\n").unwrap();

        let diff = working_tree_diff(repo.path()).unwrap();

        assert_eq!(diff.too_large_files, vec!["huge.txt"]);
        assert!(diff.text.contains("fn handler() { 7 }"), "{}", diff.text);
        assert!(!diff.text.contains("huge.txt"), "{}", diff.text);
        assert!(diff.text.len() < 1000, "the left-out file's lines are gone");
    }

    /// `git diff` itself exiting non-zero (here: HEAD's copy of a modified
    /// file is missing from the object store) is reported with git's own
    /// stderr, not swallowed into an empty diff that would pass the gate.
    #[cfg(unix)]
    #[test]
    fn test_working_tree_diff_errors_when_git_diff_exits_nonzero() {
        let repo = git_repo_with_baseline();
        let blob = git_stdout(repo.path(), &["rev-parse", "HEAD:service.rs"]);
        let blob = blob.trim();
        let object = repo
            .path()
            .join(".git/objects")
            .join(&blob[..2])
            .join(&blob[2..]);
        std::fs::remove_file(object).unwrap();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 5 }\n").unwrap();

        let err = working_tree_diff(repo.path()).unwrap_err();

        assert!(
            err.to_string().contains("working-tree diff failed in"),
            "{err}"
        );
    }

    #[test]
    fn test_is_explicit_diff_source_skips_tty_and_char_devices() {
        assert!(
            !is_explicit_diff_source(true, false),
            "a TTY is not an explicit diff — fall through to git diff HEAD"
        );
        assert!(
            !is_explicit_diff_source(true, true),
            "a TTY is a char device too; still not an explicit diff"
        );
        assert!(
            !is_explicit_diff_source(false, true),
            "/dev/null is a non-TTY char device — fall through to git diff HEAD"
        );
        assert!(
            is_explicit_diff_source(false, false),
            "a pipe or redirected file is an explicit diff source"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_dev_null_is_a_character_device() {
        use std::os::unix::fs::FileTypeExt;
        let meta = std::fs::metadata("/dev/null").unwrap();
        assert!(
            meta.file_type().is_char_device(),
            "the /dev/null case in stdin_is_char_device depends on this"
        );
    }

    #[test]
    fn test_resolve_direct_diff_falls_back_to_working_tree_diff_with_no_file_and_a_terminal_stdin()
    {
        // `IsTerminal` and the stdin fd's file type cannot be faked from an
        // in-process test the same way `check_engine::exec_override`'s own
        // doc explains -- this exercises the fallback shape indirectly, via
        // `working_tree_diff` itself. The subprocess-driven integration test
        // (`tests/cli_test.rs`) covers `/dev/null` vs an empty pipe, which
        // *is* controllable there.
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 1 }\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(!diff.trim().is_empty());
    }

    // ── exec / exec_direct: dispatch and the conforming/conflict outcomes ───

    #[test]
    fn test_exec_direct_prints_nothing_to_check_on_an_empty_diff() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        // An explicit empty `--diff-file`, not the fallback chain: with no
        // file, direct mode consults the real stdin, which a test harness does
        // not control (an empty pipe on CI reads as an empty diff, a
        // character device falls through to the working tree).
        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("empty.diff");
        std::fs::write(&diff_file, "  \n").unwrap();
        let mut args = base_args();
        args.diff_file = Some(diff_file);
        args.repo = Some(repo.path().to_path_buf());
        assert!(exec(&args).is_ok());
    }

    /// The pipeline runs and finds nothing that applies: an `Ok` that is not a
    /// verdict, so neither the conflict exit nor a telemetry decision applies.
    /// Needs a real diff supplied explicitly for the same reason as above --
    /// otherwise CI's stdin would short-circuit this into "nothing to check"
    /// before the pipeline ever ran.
    #[test]
    fn test_exec_direct_dispatch_with_no_applicable_rules_returns_ok() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("the.diff");
        std::fs::write(
            &diff_file,
            "diff --git a/service.rs b/service.rs\n+fn handler() { 2 }\n",
        )
        .unwrap();
        let mut args = base_args();
        args.diff_file = Some(diff_file);
        args.repo = Some(repo.path().to_path_buf());
        assert!(exec(&args).is_ok());
    }

    #[test]
    fn test_exec_direct_selection_only_stops_before_the_judge() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _no_claude = EnvGuard::set("CLAUDE_BINARY", "/nonexistent/path/to/claude");
        let root = seed(&[("cross-cutting-token-signing-1c57.md", OAUTH_DOC)]);
        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("the.diff");
        std::fs::write(
            &diff_file,
            "diff --git a/services/auth/oauth/sign.rs b/services/auth/oauth/sign.rs\n--- a/services/auth/oauth/sign.rs\n+++ b/services/auth/oauth/sign.rs\n@@ -1 +1 @@\n+sign_rs256();\n",
        )
        .unwrap();
        let mut args = base_args();
        args.diff_file = Some(diff_file);
        args.repo = Some(root.path().to_path_buf());
        args.rules_dir = Some(crate::rules::rules_dir(root.path()));
        args.selection_only = true;
        args.no_rank = true;
        assert!(exec(&args).is_ok());

        let not_a_dir = root.path().join("rules-dir-is-a-file");
        std::fs::write(&not_a_dir, "x").unwrap();
        args.rules_dir = Some(not_a_dir);
        assert!(exec(&args).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_exec_direct_returns_ok_on_a_conforming_diff() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = seed(&[("cross-cutting-token-signing-1c57.md", OAUTH_DOC)]);
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let mut args = base_args();
        args.diff_file = None;
        args.repo = Some(root.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        args.no_rank = true;

        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("the.diff");
        std::fs::write(
            &diff_file,
            "diff --git a/oauth.rs b/oauth.rs\n+sign access tokens with RS256\n",
        )
        .unwrap();
        args.diff_file = Some(diff_file);

        #[cfg(feature = "telemetry")]
        let events = with_captured_plan_governance_events(|| assert!(exec(&args).is_ok()));
        #[cfg(not(feature = "telemetry"))]
        assert!(exec(&args).is_ok());

        #[cfg(feature = "telemetry")]
        {
            let completed = events
                .iter()
                .find(|e| {
                    e.event
                        == crate::api::types::PlanGovernanceEventName::PlanGovernanceCheckCompleted
                })
                .expect("a completed event must be emitted");
            let props = completed.properties.as_ref().unwrap();
            assert_eq!(
                props.decision,
                Some(crate::api::types::PlanGovernanceDecision::Allow)
            );
            assert_eq!(props.command.as_deref(), Some("impl-check"));
        }
    }

    /// A direct run sends the two action events as well, with no session or
    /// agent, the start stamped before its 300 ms judge ran and the end before
    /// the plan-governance events. A diff with a conflicting rule comes to
    /// `block`.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_direct_sends_the_run_s_action_events() {
        use crate::cli::commands::brief_telemetry::tests::{attribute, take_captured};
        use crate::cli::commands::check_telemetry::tests::{
            assert_completed_before_governance, duration_ms,
        };
        use crate::telemetry::otlp;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _env: Vec<EnvGuard> = [
            "ACTUAL_NO_TELEMETRY",
            "ACTUAL_OTLP_LOGS_ENDPOINT",
            "ACTUAL_OTLP_FILE",
            "TRACEPARENT",
        ]
        .into_iter()
        .map(EnvGuard::remove)
        .collect();
        std::fs::write(
            home.path().join("config.yaml"),
            "telemetry:\n  otlp_file: /tmp/actual-otlp-impl-check-test.jsonl\n",
        )
        .unwrap();
        let root = seed(&[("cross-cutting-token-signing-1c57.md", OAUTH_DOC)]);
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            slow_fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("the.diff");
        std::fs::write(
            &diff_file,
            "diff --git a/oauth.rs b/oauth.rs\n+log the signing key\n",
        )
        .unwrap();
        let mut args = base_args();
        args.diff_file = Some(diff_file);
        args.repo = Some(root.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        args.no_rank = true;
        take_captured();

        let governance = with_captured_plan_governance_events(|| assert!(exec(&args).is_err()));

        let records = take_captured();
        let events: Vec<&str> = records
            .iter()
            .map(|record| record["eventName"].as_str().unwrap())
            .collect();
        assert_eq!(events, [otlp::ACTION_STARTED, otlp::ACTION_COMPLETED]);
        for record in &records {
            assert_eq!(attribute(record, "actual.session.id"), "");
            assert_eq!(attribute(record, "actual.agent.id"), "");
            assert_eq!(attribute(record, "actual.action.type"), "impl-check");
            assert_eq!(attribute(record, "actual.action.mode"), "direct");
        }
        assert_eq!(attribute(&records[1], "actual.action.outcome"), "block");
        assert_completed_before_governance(&records[1], &governance);
        let nanos = |record: &serde_json::Value| -> u128 {
            record["timeUnixNano"].as_str().unwrap().parse().unwrap()
        };
        let apart_ms = (nanos(&records[1]) - nanos(&records[0])) / 1_000_000;
        assert!(apart_ms >= 300, "started {apart_ms} ms before completing");
        assert!(duration_ms(&records[1]) >= 300);
    }

    #[cfg(unix)]
    #[test]
    fn test_exec_direct_returns_impl_not_conforming_on_a_real_conflict() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _on = EnvGuard::remove(enforcement_log::OFF_SWITCH);
        // The log is local, so it's written with telemetry off too.
        let _no_telemetry = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");
        let root = seed(&[("cross-cutting-token-signing-1c57.md", OAUTH_DOC)]);
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("the.diff");
        std::fs::write(
            &diff_file,
            "diff --git a/oauth.rs b/oauth.rs\n+sign access tokens with RS256\n",
        )
        .unwrap();

        let mut args = base_args();
        args.diff_file = Some(diff_file);
        args.repo = Some(root.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        args.no_rank = true;

        let err = exec(&args).unwrap_err();
        assert!(matches!(err, ActualError::ImplNotConforming(_)));
        assert_one_direct_round(
            Gate::Impl,
            &crate::rules::rules_dir(root.path()),
            Decision::Block,
            Verdict::Conflicting,
        );
    }

    /// `--json` on an empty diff is the same clean, exit-0 "not checked"
    /// result as the panel, just machine-readable.
    #[test]
    fn test_exec_direct_json_prints_not_checked_on_an_empty_diff() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        // An explicit empty `--diff-file`, not the fallback chain: that would
        // consult the real stdin, which a test harness does not control.
        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("empty.diff");
        std::fs::write(&diff_file, "  \n").unwrap();
        let mut args = base_args();
        args.diff_file = Some(diff_file);
        args.repo = Some(repo.path().to_path_buf());
        args.json = true;
        assert!(exec(&args).is_ok());
    }

    /// Direct mode's exit code for each outcome, with and without
    /// `--strict`: 1 for a conflict, 6 for a check that couldn't run (and,
    /// under `--strict`, for one with nothing to judge or only some rules
    /// judged), 0 otherwise. `--json` names why nothing was judged.
    #[cfg(unix)]
    #[test]
    fn test_exec_direct_exit_code_for_each_outcome() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let governed = seed(&[("cross-cutting-token-signing-1c57.md", OAUTH_DOC)]);
        let ungoverned = seed(&[]);
        let files = tempdir().unwrap();
        let write = |name: &str, body: &[u8]| {
            let path = files.path().join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        let change = write(
            "change.diff",
            b"diff --git a/services/auth/oauth/sign.rs b/services/auth/oauth/sign.rs\n--- a/services/auth/oauth/sign.rs\n+++ b/services/auth/oauth/sign.rs\n@@ -1 +1 @@\n+sign_rs256();\n",
        );
        let empty = write("empty.diff", b"  \n");
        let only_latin1 = write("only-latin1.diff", &latin1_section("notes.txt"));
        let unreadable = write("unreadable.diff", b"caf\xe9 before any header\n");
        let followed = |id: &str| serde_json::json!({"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": id, "verdict": "followed", "span": "sign_rs256", "reason": "ok"});
        let both_followed = check_output(serde_json::json!([
            followed("R-A-001"),
            followed("R-A-002")
        ]));
        let conflicting = check_output(serde_json::json!([
            followed("R-A-001"),
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "sign_rs256", "reason": "forbidden"},
        ]));
        let first_followed = check_output(serde_json::json!([followed("R-A-001")]));

        // (case, rules, diff, judge answer or none for no runner, max rules,
        //  exit by default, exit with --strict, --json reason)
        let cases: [(
            &str,
            &TempDir,
            &PathBuf,
            Option<&serde_json::Value>,
            u64,
            i32,
            i32,
            Option<&str>,
        ); 8] = [
            (
                "conforming",
                &governed,
                &change,
                Some(&both_followed),
                40,
                0,
                0,
                None,
            ),
            (
                "conflicting",
                &governed,
                &change,
                Some(&conflicting),
                40,
                1,
                1,
                None,
            ),
            (
                "partial",
                &governed,
                &change,
                Some(&first_followed),
                1,
                0,
                6,
                None,
            ),
            (
                "no rule applies",
                &ungoverned,
                &change,
                None,
                40,
                0,
                6,
                Some("no_rules_apply"),
            ),
            (
                "no runner",
                &governed,
                &change,
                None,
                40,
                6,
                6,
                Some("no_runner"),
            ),
            (
                "empty diff",
                &governed,
                &empty,
                None,
                40,
                0,
                6,
                Some("empty_diff"),
            ),
            (
                "every file left out",
                &governed,
                &only_latin1,
                None,
                40,
                6,
                6,
                Some("files_skipped"),
            ),
            (
                "diff unreadable",
                &governed,
                &unreadable,
                None,
                40,
                6,
                6,
                Some("diff_unreadable"),
            ),
        ];
        for (case, root, diff, answer, max_rules, default_exit, strict_exit, reason) in cases {
            let bin = tempdir().unwrap();
            let claude = match answer {
                Some(answer) => fake_claude(bin.path(), answer),
                None => PathBuf::from("/nonexistent/path/to/claude"),
            };
            let _claude = EnvGuard::set("CLAUDE_BINARY", claude.to_str().unwrap());
            let mut args = base_args();
            args.repo = Some(root.path().to_path_buf());
            args.rules_dir = Some(crate::rules::rules_dir(root.path()));
            args.no_rank = true;
            args.max_rules = max_rules;
            args.diff_file = Some(diff.clone());
            if answer.is_some() {
                args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
            }
            for (strict, exit) in [(false, default_exit), (true, strict_exit)] {
                args.strict = strict;
                args.json = strict;
                assert_eq!(exit_code_of(exec(&args)), exit, "{case}, strict={strict}");
            }
            if let Some(reason) = reason {
                let report = match resolve_direct_diff(&args, root.path()) {
                    Ok(d) if d.text.trim().is_empty() => not_checked_report(&d),
                    Ok(d) => {
                        let outcome = run_pipeline(
                            &d.text,
                            root.path(),
                            &crate::rules::rules_dir(root.path()),
                            &args.check_knobs(),
                            ArtifactKind::Diff,
                            false,
                            &GovernanceSession::default(),
                        )
                        .unwrap();
                        serde_json::to_value(check_json(&outcome, ArtifactKind::Diff)).unwrap()
                    }
                    Err(e) => diff_unreadable_report(&e),
                };
                assert_eq!(report["reason"], reason, "{case}");
            }
        }
    }

    /// A `requires_decision` verdict does not fail direct mode (only a real
    /// conflict does), but it is not a clean pass either: `--json` reports it,
    /// the telemetry decision is `warn`, and the completed action record names
    /// the verdict as the reason.
    #[cfg(unix)]
    #[test]
    fn test_exec_direct_json_requires_decision_exits_ok_and_warns() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _on = EnvGuard::remove(enforcement_log::OFF_SWITCH);
        let root = seed(&[("cross-cutting-token-signing-1c57.md", OAUTH_DOC)]);
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "requires_decision", "span": "logs the key", "reason": "deliberately supersedes the rule"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("the.diff");
        std::fs::write(
            &diff_file,
            "diff --git a/oauth.rs b/oauth.rs\n+log the signing key\n",
        )
        .unwrap();

        let mut args = base_args();
        args.diff_file = Some(diff_file);
        args.repo = Some(root.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        args.no_rank = true;
        args.json = true;

        #[cfg(feature = "telemetry")]
        {
            use crate::cli::commands::brief_telemetry::tests::{attribute, take_captured};

            let _env: Vec<EnvGuard> = [
                "ACTUAL_NO_TELEMETRY",
                "ACTUAL_OTLP_LOGS_ENDPOINT",
                "ACTUAL_OTLP_FILE",
                "TRACEPARENT",
            ]
            .into_iter()
            .map(EnvGuard::remove)
            .collect();
            std::fs::write(
                home.path().join("config.yaml"),
                "telemetry:\n  otlp_file: /tmp/actual-otlp-impl-check-decision-test.jsonl\n",
            )
            .unwrap();
            take_captured();

            let events = with_captured_plan_governance_events(|| assert!(exec(&args).is_ok()));
            let completed = events
                .iter()
                .find(|e| {
                    e.event
                        == crate::api::types::PlanGovernanceEventName::PlanGovernanceCheckCompleted
                })
                .expect("a completed event must be emitted");
            assert_eq!(
                completed.properties.as_ref().unwrap().decision,
                Some(crate::api::types::PlanGovernanceDecision::Warn)
            );
            let records = take_captured();
            assert_eq!(attribute(&records[1], "actual.action.outcome"), "warn");
            assert_eq!(
                attribute(&records[1], "actual.action.warn_reasons"),
                serde_json::json!(["requires_decision"])
            );
        }
        #[cfg(not(feature = "telemetry"))]
        assert!(exec(&args).is_ok());
        assert_one_direct_round(
            Gate::Impl,
            &crate::rules::rules_dir(root.path()),
            Decision::Warn,
            Verdict::RequiresDecision,
        );
    }

    #[test]
    fn test_exec_direct_errors_when_the_rules_directory_cannot_be_read() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = tempdir().unwrap();
        let not_a_dir = root.path().join("rules-dir-is-a-file");
        std::fs::write(&not_a_dir, "not a directory").unwrap();

        let diff_dir = tempdir().unwrap();
        let diff_file = diff_dir.path().join("the.diff");
        std::fs::write(&diff_file, "+something").unwrap();

        let mut args = base_args();
        args.diff_file = Some(diff_file);
        args.rules_dir = Some(not_a_dir);
        assert!(exec(&args).is_err());
    }

    /// A user's `color.ui=always` and `diff.external` must not reach the text
    /// the judge reads: ANSI escapes and a non-unified external diff would
    /// both corrupt it.
    #[cfg(unix)]
    #[test]
    fn test_working_tree_diff_ignores_color_and_external_diff_config() {
        use std::os::unix::fs::PermissionsExt;

        let repo = git_repo_with_baseline();
        let bin = tempdir().unwrap();
        let ext = bin.path().join("ext-diff.sh");
        std::fs::write(&ext, "#!/bin/sh\necho EXTERNAL-DIFF-OUTPUT\n").unwrap();
        std::fs::set_permissions(&ext, std::fs::Permissions::from_mode(0o755)).unwrap();
        run_git(repo.path(), &["config", "color.ui", "always"]);
        run_git(
            repo.path(),
            &["config", "diff.external", ext.to_str().unwrap()],
        );
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 4 }\n").unwrap();

        let diff = working_tree_diff(repo.path()).unwrap().text;

        assert!(
            diff.contains("diff --git a/service.rs b/service.rs"),
            "{diff}"
        );
        assert!(!diff.contains("EXTERNAL-DIFF-OUTPUT"), "{diff}");
        assert!(!diff.contains('\u{1b}'), "no ANSI escapes: {diff:?}");
    }

    // ── exec_hook_with: notice/deny branches ────────────────────────────

    #[test]
    fn test_exec_hook_with_malformed_json_is_a_silent_fail_open() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        exec_hook_with(&base_args(), HookHost::Claude, "not json");
    }

    #[test]
    fn test_exec_hook_with_reports_a_git_diff_failure_outside_a_repo() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let not_a_repo = tempdir().unwrap();
        let mut args = base_args();
        args.repo = Some(not_a_repo.path().to_path_buf());
        exec_hook_with(&args, HookHost::Claude, "{}");
    }

    #[test]
    fn test_exec_hook_with_empty_diff_is_a_silent_fail_open() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        exec_hook_with(&args, HookHost::Claude, "{}");
    }

    #[test]
    fn test_exec_hook_with_reports_a_rules_directory_load_failure() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 3 }\n").unwrap();
        let not_a_dir = repo.path().join("rules-dir-is-a-file");
        std::fs::write(&not_a_dir, "not a directory").unwrap();

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.rules_dir = Some(not_a_dir);
        exec_hook_with(&args, HookHost::Claude, "{}");
    }

    #[test]
    fn test_exec_hook_with_nothing_applies() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 4 }\n").unwrap();
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        exec_hook_with(&args, HookHost::Claude, "{}");
    }

    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_denies_a_real_conflict() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); log_signing_key(); }\n",
        )
        .unwrap();

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        let raw = serde_json::json!({"session_id": "sess-impl-1"}).to_string();
        exec_hook_with(&args, HookHost::Claude, &raw);

        let session = governance_session::load("sess-impl-1", &rules);
        assert_eq!(
            session.diff.deny_counts.get(&governance_session::key(
                "cross-cutting-token-signing-1c57",
                "R-A-002"
            )),
            Some(&1)
        );
    }

    /// A round that judges only some of the rules keeps the diff it judged,
    /// for the command in its note; a round that judges them all removes it.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_a_partly_judged_hook_round_keeps_its_diff_and_a_full_one_removes_it() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _on = EnvGuard::remove("ACTUAL_NO_TELEMETRY");
        std::fs::write(
            home.path().join("config.yaml"),
            "telemetry:\n  enabled: true\n",
        )
        .unwrap();
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();
        let bin = tempdir().unwrap();
        let judge = serde_json::json!({"verdicts": {"1": "not_applicable", "2": "not_applicable"}});
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &judge).to_str().unwrap(),
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        args.no_rank = true;
        args.max_rules = 1;
        let raw = serde_json::json!({"session_id": "sess-partial"}).to_string();
        exec_hook_with(&args, HookHost::Claude, &raw);
        let saved = super::super::adr_report::saved_diff_path("sess-partial").unwrap();
        let kept = std::fs::read_to_string(&saved).expect("the partial round kept its diff");
        assert!(kept.contains("sign_with_rs256"), "{kept}");

        // Judging every rule has no use for it.
        args.max_rules = 40;
        exec_hook_with(&args, HookHost::Claude, &raw);
        assert!(!saved.exists());
    }

    /// A file too large to check no longer turns the whole check off: the
    /// rest of the diff is still judged and denied, and the user is told
    /// which file was left out.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_judges_the_rest_and_names_a_file_too_large_to_check() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); log_signing_key(); }\n",
        )
        .unwrap();
        let oversized = "x".repeat(DIFF_PART_BYTES + 1);
        std::fs::write(repo.path().join("bundle.min.js"), oversized).unwrap();

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);

        let out = stop(&args, "sess-impl-big");

        assert_eq!(out.len(), 1, "{out:?}");
        assert!(deny_reason(&out[0]).contains("R-A-002"), "{out:?}");
        let notice = out[0]["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains("too large to check") && notice.contains("bundle.min.js"),
            "{out:?}"
        );
    }

    /// A clean pass usually answers nothing; with a file left out it must
    /// still tell the user which one. So must a change whose every file was
    /// left out, where nothing is judged at all.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_names_a_left_out_file_on_a_clean_pass_and_when_nothing_is_left() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();
        std::fs::write(
            repo.path().join("bundle.min.js"),
            "x".repeat(DIFF_PART_BYTES + 1),
        )
        .unwrap();
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "sign_with_rs256()", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": ""},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);

        let out = stop(&args, "sess-impl-big-pass");
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(
            out[0]["hookSpecificOutput"]["permissionDecision"].is_null(),
            "{out:?}"
        );
        let notice = out[0]["systemMessage"].as_str().unwrap_or_default();
        assert!(notice.contains("bundle.min.js"), "{out:?}");

        // Only the oversized file changed: nothing is judged, the note alone.
        let bare = git_repo_with_baseline();
        std::fs::write(
            bare.path().join("bundle.min.js"),
            "x".repeat(DIFF_PART_BYTES + 1),
        )
        .unwrap();
        args.repo = Some(bare.path().to_path_buf());
        let out = stop(&args, "sess-impl-big-only");
        assert_eq!(out.len(), 1, "{out:?}");
        let notice = out[0]["systemMessage"].as_str().unwrap_or_default();
        assert_eq!(
            notice,
            "The changes to this file are too large to check against your rules, so it was left out. Review it yourself: bundle.min.js",
            "{out:?}"
        );

        // No rules at all: the "nothing applies" status keeps the note.
        std::fs::write(bare.path().join("service.rs"), "fn handler() { 9 }\n").unwrap();
        let out = stop(&args, "sess-impl-big-bare");
        let notice = out[0]["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.starts_with("No committed rule")
                && notice.ends_with("Review it yourself: bundle.min.js"),
            "{out:?}"
        );
    }

    /// The same set of left-out paths has the same key in any order; another
    /// reason or another path is another set.
    #[test]
    fn test_left_out_key_names_the_set_whatever_its_order() {
        let of = |too_large: &[&str], not_utf8: &[&str]| {
            Diff {
                too_large_files: too_large.iter().map(|p| p.to_string()).collect(),
                not_utf8: not_utf8.iter().map(|p| p.to_string()).collect(),
                ..Diff::default()
            }
            .left_out_key()
        };
        assert_eq!(of(&[], &[]), None);
        assert_eq!(of(&["a.js", "b.js"], &[]), of(&["b.js", "a.js"], &[]));
        assert_ne!(of(&["a.js"], &[]), of(&[], &["a.js"]));
        assert_ne!(of(&["a.js"], &[]), of(&["a.js", "b.js"], &[]));
        assert_ne!(of(&["a\tb"], &[]), of(&["a", "b"], &[]));
    }

    /// The hook names a set of left-out paths once per session (#1189): a
    /// later round that leaves out the same set gives a count, a changed set
    /// is named again, and another session is told in full.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_names_left_out_paths_once_per_session() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        std::fs::write(
            repo.path().join("bundle.min.js"),
            "x".repeat(DIFF_PART_BYTES + 1),
        )
        .unwrap();
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        let notice = |out: &[serde_json::Value]| {
            assert_eq!(out.len(), 1, "{out:?}");
            out[0]["systemMessage"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        let named = "The changes to this file are too large to check against your rules, so it was left out. Review it yourself: bundle.min.js";

        assert_eq!(notice(&stop(&args, "sess-once")), named);
        assert_eq!(
            notice(&stop(&args, "sess-once")),
            "1 path is still left out of the check, as named earlier in this session."
        );
        // Another session has not been told.
        assert_eq!(notice(&stop(&args, "sess-once-other")), named);

        // A new path changes the set, so both are named again, then counted.
        std::fs::write(repo.path().join("notes.txt"), b"caf\xe9\n").unwrap();
        let again = notice(&stop(&args, "sess-once"));
        assert!(
            again.contains("bundle.min.js") && again.ends_with("notes.txt"),
            "{again}"
        );
        assert_eq!(
            notice(&stop(&args, "sess-once")),
            "2 paths are still left out of the check, as named earlier in this session."
        );

        // A round with nothing left out forgets the set, so the same paths
        // left out later are named again.
        std::fs::remove_file(repo.path().join("bundle.min.js")).unwrap();
        std::fs::remove_file(repo.path().join("notes.txt")).unwrap();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 4 }\n").unwrap();
        stop(&args, "sess-once");
        std::fs::remove_file(repo.path().join("service.rs")).unwrap();
        std::fs::write(
            repo.path().join("bundle.min.js"),
            "x".repeat(DIFF_PART_BYTES + 1),
        )
        .unwrap();
        std::fs::write(repo.path().join("notes.txt"), b"caf\xe9\n").unwrap();
        let back = notice(&stop(&args, "sess-once"));
        assert!(
            back.contains("bundle.min.js") && back.ends_with("notes.txt"),
            "{back}"
        );
    }

    /// A clean pass shows the count once the session was told; a deny keeps
    /// the paths named in full beside its reason, so the agent's next step
    /// stays clear (#1189).
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_counts_left_out_paths_on_a_pass_and_names_them_on_a_deny() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("bundle.min.js"),
            "x".repeat(DIFF_PART_BYTES + 1),
        )
        .unwrap();
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        let bin = tempdir().unwrap();
        let judge = |verdict: &str| {
            check_output(serde_json::json!([
                {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "sign_with_rs256()", "reason": "uses RS256"},
                {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": verdict, "span": "logs the key", "reason": "forbidden"},
            ]))
        };
        let round = |body: &str, verdict: &str| {
            std::fs::write(repo.path().join("oauth.rs"), body).unwrap();
            let _binary = EnvGuard::set(
                "CLAUDE_BINARY",
                fake_claude(bin.path(), &judge(verdict)).to_str().unwrap(),
            );
            let out = stop(&args, "sess-once-judged");
            assert_eq!(out.len(), 1, "{out:?}");
            out[0].clone()
        };

        let first = round("fn sign() { sign_with_rs256(); }\n", "not_applicable");
        let notice = first["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains("Review it yourself: bundle.min.js"),
            "{first}"
        );

        let pass = round("fn sign() { sign_with_rs256(); 1 }\n", "not_applicable");
        assert!(
            pass["hookSpecificOutput"]["permissionDecision"].is_null(),
            "{pass}"
        );
        let notice = pass["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains(
                "1 path is still left out of the check, as named earlier in this session."
            ) && !notice.contains("bundle.min.js"),
            "{pass}"
        );

        // A changed set is named again on a judged round, then counted.
        std::fs::write(repo.path().join("notes.txt"), b"caf\xe9\n").unwrap();
        let changed = round("fn sign() { sign_with_rs256(); 2 }\n", "not_applicable");
        let notice = changed["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains("bundle.min.js") && notice.contains("notes.txt"),
            "{changed}"
        );
        let counted = round("fn sign() { sign_with_rs256(); 3 }\n", "not_applicable");
        let notice = counted["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains("2 paths are still left out of the check")
                && !notice.contains("notes.txt"),
            "{counted}"
        );

        let deny = round(
            "fn sign() { sign_with_rs256(); log_signing_key(); }\n",
            "conflicting",
        );
        assert!(deny_reason(&deny).contains("R-A-002"), "{deny}");
        let notice = deny["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains("Review it yourself: bundle.min.js"),
            "{deny}"
        );
    }

    /// A round that judged nothing still ends the turn unchecked, so the
    /// session summary must count it. Runs one Stop in `repo` and returns the
    /// notice it showed and the count it left.
    #[cfg(feature = "telemetry")]
    fn stop_and_count_not_checked(args: &mut ImplCheckArgs, repo: &StdPath) -> (String, u32) {
        args.repo = Some(repo.to_path_buf());
        let out = stop(args, "sess-not-checked");
        assert_eq!(out.len(), 1, "{out:?}");
        let rules_dir = args
            .rules_dir
            .clone()
            .unwrap_or_else(|| crate::rules::rules_dir(repo));
        let stored = governance_session::load("sess-not-checked", &rules_dir);
        assert_eq!(stored.last_check.unwrap().gate, "impl");
        let count = stored.checks.not_checked;
        let notice = out[0]["systemMessage"].as_str().unwrap_or_default();
        (notice.to_string(), count)
    }

    /// The diff is unknown when git fails outright, here outside a
    /// repository: the notice says so and the turn is counted.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_counts_a_diff_it_cannot_read_as_not_checked() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let not_a_repo = tempdir().unwrap();

        let (notice, count) = stop_and_count_not_checked(&mut base_args(), not_a_repo.path());

        assert!(
            notice.starts_with("impl-check could not read the working-tree diff"),
            "{notice}"
        );
        assert_eq!(count, 1);
    }

    /// Without a session id there is no session to count in, and none is made.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_counts_nothing_without_a_session_id() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let not_a_repo = tempdir().unwrap();
        let mut args = base_args();
        args.repo = Some(not_a_repo.path().to_path_buf());

        super::super::check_engine::tests::take_emitted();
        exec_hook_with(&args, HookHost::Claude, "{}");

        assert_eq!(super::super::check_engine::tests::take_emitted().len(), 1);
        let sessions = governance_session::sessions_dir().unwrap();
        assert!(!sessions.exists() || sessions.read_dir().unwrap().next().is_none());
    }

    /// Rules that cannot be read leave the turn unchecked too.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_counts_unreadable_rules_as_not_checked() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 3 }\n").unwrap();
        let not_a_dir = repo.path().join("rules-dir-is-a-file");
        std::fs::write(&not_a_dir, "not a directory").unwrap();
        let mut args = base_args();
        args.rules_dir = Some(not_a_dir);

        let (notice, count) = stop_and_count_not_checked(&mut args, repo.path());

        assert!(notice.contains("rules-dir-is-a-file"), "{notice}");
        assert!(!notice.contains("working-tree diff"), "{notice}");
        assert_eq!(count, 1);
    }

    /// A Stop that judges nothing because there is nothing to judge is not an
    /// unchecked turn: the session summary counts none and records no check.
    #[cfg(feature = "telemetry")]
    fn assert_stop_counts_nothing(repo: &StdPath) {
        let mut args = base_args();
        args.repo = Some(repo.to_path_buf());
        let out = stop(&args, "sess-clean");
        assert_eq!(out.len(), 1, "{out:?}");
        let stored = governance_session::load("sess-clean", &crate::rules::rules_dir(repo));
        assert_eq!(stored.checks.not_checked, 0);
        assert!(stored.last_check.is_none());
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_leaves_a_clean_repository_uncounted() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();

        assert_stop_counts_nothing(repo.path());
    }

    /// A change that no rule covers is a normal pass, not a missed check.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_leaves_a_change_no_rule_applies_to_uncounted() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 3 }\n").unwrap();

        assert_stop_counts_nothing(repo.path());
    }

    /// A repository with no commit is left out and named, so a change made of
    /// nothing else judges nothing and is counted.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_counts_a_nested_repository_without_a_commit_as_not_checked() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let nested = repo.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        run_git(&nested, &["init", "-q"]);
        std::fs::write(nested.join("lib.rs"), "fn nested() {}\n").unwrap();

        let (notice, count) = stop_and_count_not_checked(&mut base_args(), repo.path());

        assert!(
            notice.contains("found no commit") && notice.ends_with("nested"),
            "{notice}"
        );
        assert_eq!(count, 1);
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_counts_a_file_that_is_not_utf8_as_not_checked() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("notes.txt"), b"caf\xe9\n").unwrap();

        let (notice, count) = stop_and_count_not_checked(&mut base_args(), repo.path());

        assert!(notice.contains("not valid UTF-8"), "{notice}");
        assert_eq!(count, 1);
    }

    /// Every changed file was left out for size, so nothing was judged.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_counts_a_change_with_every_file_too_large_as_not_checked() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        std::fs::write(
            repo.path().join("bundle.min.js"),
            "x".repeat(DIFF_PART_BYTES + 1),
        )
        .unwrap();

        let (notice, count) = stop_and_count_not_checked(&mut base_args(), repo.path());

        assert!(notice.contains("bundle.min.js"), "{notice}");
        assert_eq!(count, 1);
    }

    /// A file that is not UTF-8 no more turns the check off than one that is
    /// too large: the rest is judged and the file is named.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_judges_the_rest_and_names_a_file_that_is_not_utf8() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); log_signing_key(); }\n",
        )
        .unwrap();
        std::fs::write(repo.path().join("notes.txt"), b"caf\xe9\n").unwrap();
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);

        let out = stop(&args, "sess-impl-latin1");

        assert_eq!(out.len(), 1, "{out:?}");
        assert!(deny_reason(&out[0]).contains("R-A-002"), "{out:?}");
        let notice = out[0]["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains("not valid UTF-8") && notice.contains("notes.txt"),
            "{out:?}"
        );
    }

    /// A nested repository with no commit no more turns the check off than a
    /// file too large: the rest is judged and the repository is named.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_judges_the_rest_and_names_a_nested_repository_with_no_commit() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); log_signing_key(); }\n",
        )
        .unwrap();
        nested_repo(repo.path(), "scratch", false);
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);

        let out = stop(&args, "sess-impl-nested");

        assert_eq!(out.len(), 1, "{out:?}");
        assert!(deny_reason(&out[0]).contains("R-A-002"), "{out:?}");
        let notice = out[0]["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains("found no commit") && notice.contains("scratch"),
            "{out:?}"
        );
    }

    /// A nested repository no more turns the check off than a file too
    /// large: the rest is judged and denied, and the repository is named.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_judges_the_rest_and_names_a_nested_repository() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); log_signing_key(); }\n",
        )
        .unwrap();
        repository_with_a_commit(repo.path(), "vendor/lib");
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);

        let out = stop(&args, "sess-impl-gitlink");

        assert_eq!(out.len(), 1, "{out:?}");
        assert!(deny_reason(&out[0]).contains("R-A-002"), "{out:?}");
        let notice = out[0]["systemMessage"].as_str().unwrap_or_default();
        assert!(
            notice.contains("repository of its own") && notice.contains("vendor/lib"),
            "{out:?}"
        );
    }

    /// A rule cleared against a diff that left something out stays cleared
    /// while nothing changes: the next Stop does not ask the judge again.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_keeps_a_rule_cleared_beside_a_nested_repository() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();
        repository_with_a_commit(repo.path(), "vendor/lib");
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);

        stop(&args, "sess-cleared-nested");
        stop(&args, "sess-cleared-nested");

        let rounds = governance_session::load("sess-cleared-nested", &rules)
            .diff
            .rounds;
        assert_eq!(rounds, 1, "an unchanged diff is not judged again");
    }

    /// Only a nested repository changed: nothing was judged, and the turn is
    /// counted as not checked.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_exec_hook_with_counts_only_a_nested_repository_as_not_checked() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        repository_with_a_commit(repo.path(), "vendor/lib");

        let (notice, count) = stop_and_count_not_checked(&mut base_args(), repo.path());

        assert!(notice.ends_with("vendor/lib"), "{notice}");
        assert_eq!(count, 1);
    }

    /// The implementation gate ranks before it judges, and `--no-rank` leaves
    /// the judge as the hook's only model call.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_ranks_before_judging_unless_no_rank() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            rules.join("cross-cutting-key-rotation-77aa.md"),
            KEY_ROTATION_DOC,
        )
        .unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); rotate_signing_key(); }\n",
        )
        .unwrap();

        let bin = tempdir().unwrap();
        let log = bin.path().join("calls.log");
        // A numbered answer is valid whichever rule the limit of one keeps;
        // an answer keyed to the other rule would be rejected, and the judge
        // made a second time.
        let judge = serde_json::json!({"verdicts": {"1": "not_applicable", "2": "not_applicable"}});
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            rank_and_judge_claude(bin.path(), &judge, &log)
                .to_str()
                .unwrap(),
        );
        let calls = || std::fs::read_to_string(&log).unwrap_or_default();

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        args.limit = 1;
        // A session of its own per run: a second run in the same session
        // would find the first run's clearance and judge nothing.
        let raw = serde_json::json!({"session_id": "sess-rank-1"}).to_string();
        exec_hook_with(&args, HookHost::Claude, &raw);
        assert_eq!(calls(), "rank\njudge\n");
        // What the rank scored is kept for the session, for `rules brief`.
        let ranks = crate::cli::commands::task_rank::ranks_dir().unwrap();
        assert!(!crate::cli::commands::task_rank::load(&ranks, "sess-rank-1", &rules).is_empty());

        std::fs::remove_file(&log).unwrap();
        args.no_rank = true;
        let raw = serde_json::json!({"session_id": "sess-rank-2"}).to_string();
        exec_hook_with(&args, HookHost::Claude, &raw);
        assert_eq!(calls(), "judge\n");
        assert!(crate::cli::commands::task_rank::load(&ranks, "sess-rank-2", &rules).is_empty());
    }

    /// The acceptance criterion from the module doc: a `session_id` no prior
    /// `plan-check` session has ever touched must still produce a real
    /// verdict, not bootstrap-fail — `GovernanceSession::default()` starts
    /// the loop the same way any brand-new session does.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_produces_a_verdict_for_a_session_id_no_plan_check_session_ever_used() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        // A session id that is guaranteed to be brand-new: no `plan-check`
        // call (or anything else) has ever stored state under it.
        let novel_session_id = "sess-impl-check-never-seen-before-anywhere";
        assert_eq!(
            governance_session::load(novel_session_id, &rules),
            GovernanceSession::default(),
            "sanity check: this session id must start with no prior state"
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        let raw = serde_json::json!({"session_id": novel_session_id}).to_string();
        exec_hook_with(&args, HookHost::Claude, &raw);

        // A verdict was reached and persisted -- proof the pipeline actually
        // ran to completion rather than failing to bootstrap.
        let session = governance_session::load(novel_session_id, &rules);
        assert_eq!(session.diff.rounds, 1);
        assert!(session.diff.cleared.contains_key(&governance_session::key(
            "cross-cutting-token-signing-1c57",
            "R-A-001"
        )));
    }

    /// An untracked new file, with no tracked-file edits, must still reach
    /// the judge — the hole `working_tree_diff` exists to close. Rules are
    /// committed first so they are not themselves the untracked material
    /// that makes the diff non-empty.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_judges_an_untracked_new_file() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "rules"]);
        std::fs::write(
            repo.path().join("brand_new.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        let raw = serde_json::json!({"session_id": "sess-impl-untracked-1"}).to_string();
        exec_hook_with(&args, HookHost::Claude, &raw);

        let session = governance_session::load("sess-impl-untracked-1", &rules);
        assert_eq!(
            session.diff.rounds, 1,
            "an untracked-only change must be judged, not skipped as an empty diff"
        );
    }

    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_deny_emits_block_governance_events_with_impl_check_command() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { log_signing_key(); }\n",
        )
        .unwrap();

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        let raw = serde_json::json!({"session_id": "sess-impl-telemetry-1"}).to_string();

        let events = with_captured_plan_governance_events(|| {
            exec_hook_with(&args, HookHost::Claude, &raw);
        });

        let completed = events
            .iter()
            .find(|e| {
                e.event == crate::api::types::PlanGovernanceEventName::PlanGovernanceCheckCompleted
            })
            .expect("a completed event must be emitted");
        let props = completed.properties.as_ref().unwrap();
        assert_eq!(
            props.decision,
            Some(crate::api::types::PlanGovernanceDecision::Block)
        );
        assert_eq!(
            props.command.as_deref(),
            Some("impl-check --claude-hook"),
            "impl-check's hook telemetry must not be mislabeled as plan-check's"
        );
    }

    /// A denied Stop sends its ADR's used and breached events at the
    /// implementation stage, between the round's action events, and the next
    /// Stop, denying the same rule again, sends its action events alone. Each
    /// round's start is stamped before its 300 ms judge runs, and its end
    /// before the plan-governance events.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_exec_hook_with_deny_sends_used_and_breached_once_per_session() {
        use crate::cli::commands::brief_telemetry::tests::{attribute, take_captured};
        use crate::cli::commands::check_telemetry::tests::{
            assert_completed_before_governance, duration_ms, with_header,
        };
        use crate::telemetry::otlp;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _env: Vec<EnvGuard> = [
            "ACTUAL_NO_TELEMETRY",
            "ACTUAL_OTLP_LOGS_ENDPOINT",
            "ACTUAL_OTLP_FILE",
            "TRACEPARENT",
        ]
        .into_iter()
        .map(EnvGuard::remove)
        .collect();
        std::fs::write(
            home.path().join("config.yaml"),
            "telemetry:\n  otlp_file: /tmp/actual-otlp-impl-check-test.jsonl\n",
        )
        .unwrap();
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("cross-cutting-token-signing-1c57.md"),
            with_header("adr-sign-1", Some("grp-sign"), OAUTH_DOC),
        )
        .unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { log_signing_key(); }\n",
        )
        .unwrap();
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            slow_fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        let raw = serde_json::json!({"session_id": "sess-impl-otlp-1", "hook_event_name": "Stop"})
            .to_string();
        let events = |records: &[serde_json::Value]| -> Vec<String> {
            records
                .iter()
                .map(|record| record["eventName"].as_str().unwrap().to_string())
                .collect()
        };
        // The action records of a round, after checking what they say about
        // the check and that the start was stamped before the judge ran.
        let action = |started: &serde_json::Value, completed: &serde_json::Value| {
            for record in [started, completed] {
                assert_eq!(attribute(record, "actual.session.id"), "sess-impl-otlp-1");
                assert_eq!(attribute(record, "actual.agent.id"), "");
                assert_eq!(attribute(record, "actual.action.type"), "impl-check");
                assert_eq!(attribute(record, "actual.action.mode"), "hook");
            }
            assert_eq!(attribute(completed, "actual.action.outcome"), "block");
            let nanos = |record: &serde_json::Value| -> u128 {
                record["timeUnixNano"].as_str().unwrap().parse().unwrap()
            };
            let apart_ms = (nanos(completed) - nanos(started)) / 1_000_000;
            assert!(apart_ms >= 300, "started {apart_ms} ms before completing");
            let took = duration_ms(completed);
            assert!(took.abs_diff(apart_ms) < 100, "{took} vs {apart_ms}");
        };
        take_captured();

        let governance = with_captured_plan_governance_events(|| {
            exec_hook_with(&args, HookHost::Claude, &raw);
        });

        let records = take_captured();
        assert_eq!(
            events(&records),
            [
                otlp::ACTION_STARTED,
                otlp::FILTER_EVALUATED,
                otlp::ADR_DETECTED,
                otlp::GATE_EVALUATED,
                otlp::ACTION_COMPLETED
            ]
        );
        action(&records[0], &records[4]);
        assert_completed_before_governance(&records[4], &governance);
        assert_eq!(
            attribute(&records[1], "actual.filter.selector"),
            "implementation"
        );
        assert_eq!(
            attribute(&records[1], "actual.action.id"),
            attribute(&records[2], "actual.action.id"),
            "the selection joins the verdicts it led to"
        );
        let records: Vec<serde_json::Value> = [&records[0], &records[2], &records[3], &records[4]]
            .into_iter()
            .cloned()
            .collect();
        for record in &records[1..3] {
            assert_eq!(attribute(record, "actual.session.id"), "sess-impl-otlp-1");
            assert_eq!(attribute(record, "actual.agent.id"), "");
            assert_eq!(
                attribute(record, "actual.adr.ids"),
                serde_json::json!(["adr-sign-1"])
            );
        }
        assert_eq!(
            attribute(&records[1], "actual.detection.method"),
            "implementation"
        );
        assert_eq!(attribute(&records[1], "actual.adr.verdict"), "conflicting");
        assert_eq!(attribute(&records[2], "actual.gate.outcome"), "breached");
        assert_eq!(attribute(&records[2], "actual.gate.type"), "implementation");

        let governance = with_captured_plan_governance_events(|| {
            exec_hook_with(&args, HookHost::Claude, &raw);
        });
        let session =
            governance_session::load("sess-impl-otlp-1", &crate::rules::rules_dir(repo.path()));
        assert_eq!(session.diff.rounds, 2, "the next Stop was judged too");
        let records = take_captured();
        assert_eq!(
            events(&records),
            [
                otlp::ACTION_STARTED,
                otlp::FILTER_EVALUATED,
                otlp::ACTION_COMPLETED
            ],
            "and sent no ADR event again, though the round's selection goes"
        );
        action(&records[0], &records[2]);
        assert_completed_before_governance(&records[2], &governance);
    }

    /// The gap this guards: plan-stage denials used to live in the same
    /// `deny_counts` map impl-check read, so an exhausted plan-check budget
    /// made the first impl-check of that rule fail open.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_plan_denials_do_not_exhaust_impl_check_budget() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { log_signing_key(); }\n",
        )
        .unwrap();

        let key = governance_session::key("cross-cutting-token-signing-1c57", "R-A-002");
        let mut prior = GovernanceSession::default();
        for _ in 0..4 {
            prior.record_denial(ArtifactKind::Plan, &key);
        }
        prior.plan.rounds = 4;
        governance_session::store("sess-impl-budget-1", &rules, &prior);
        assert!(prior.deny_limit_exceeded(ArtifactKind::Plan, &key, DEFAULT_MAX_ROUNDS));
        assert!(!prior.deny_limit_exceeded(ArtifactKind::Diff, &key, DEFAULT_MAX_ROUNDS));

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        let raw = serde_json::json!({"session_id": "sess-impl-budget-1"}).to_string();
        exec_hook_with(&args, HookHost::Claude, &raw);

        let session = governance_session::load("sess-impl-budget-1", &rules);
        assert_eq!(session.plan.deny_counts.get(&key), Some(&4));
        assert_eq!(session.diff.deny_counts.get(&key), Some(&1));
        assert!(
            !session.deny_limit_exceeded(ArtifactKind::Diff, &key, args.max_rounds),
            "the first impl-check denial must not already be exhausted"
        );
        let log = std::fs::read_to_string(governance_session::audit_log_path().unwrap())
            .unwrap_or_default();
        assert!(
            !log.contains("round_limit"),
            "a plan-exhausted rule must still deny at impl-check: {log}"
        );
    }

    /// The revision loop, end to end: a denied round, an override clearing
    /// the denied rule, and a re-run that no longer blocks on it.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_honors_an_override_recorded_via_check_override() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { log_signing_key(); }\n",
        )
        .unwrap();

        governance_session::record_override(
            "sess-impl-override-1",
            &rules,
            &[
                governance_session::key("cross-cutting-token-signing-1c57", "R-A-001"),
                governance_session::key("cross-cutting-token-signing-1c57", "R-A-002"),
            ],
            "reviewed and accepted by the security team",
        );

        // A working runner that would *deny* R-A-001 if it were ever asked. If
        // the override failed to exclude the rule, the judge runs and the
        // denial is recorded; a missing binary could not tell the two apart,
        // since a failed exclusion would just fail open as `NoRunner`.
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        let raw = serde_json::json!({"session_id": "sess-impl-override-1"}).to_string();
        exec_hook_with(&args, HookHost::Claude, &raw);

        let session = governance_session::load("sess-impl-override-1", &rules);
        assert_eq!(session.overrides.len(), 2);
        assert_eq!(
            session.diff.rounds, 0,
            "both rules are overridden, so no judge round should have run"
        );
        assert!(
            session.diff.deny_counts.is_empty(),
            "an overridden rule must not be denied: {:?}",
            session.diff.deny_counts
        );
    }

    // ── The turn marker and the turn's diff base ───────────────────────────

    fn head_of(repo: &StdPath) -> String {
        git_stdout(repo, &["rev-parse", "HEAD"]).trim().to_string()
    }

    fn turn_start_args(repo: &StdPath) -> ImplCheckArgs {
        let mut args = base_args();
        args.claude_hook = true;
        args.repo = Some(repo.to_path_buf());
        args
    }

    /// Work committed after `base` is in the diff from `base` and missing
    /// from the diff against `HEAD`, which is the gap a turn base closes.
    #[test]
    fn test_working_tree_diff_from_a_base_includes_commits_made_since() {
        let repo = git_repo_with_baseline();
        let base = head_of(repo.path());
        std::fs::write(
            repo.path().join("service.rs"),
            "fn handler() { committed() }\n",
        )
        .unwrap();
        std::fs::write(
            repo.path().join("added.rs"),
            "fn added_and_committed() {}\n",
        )
        .unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(
            repo.path(),
            &["commit", "-q", "-m", "work done in the turn"],
        );
        run_git(repo.path(), &["rm", "-q", "oauth.rs"]);
        run_git(
            repo.path(),
            &["commit", "-q", "-m", "a deletion in the turn"],
        );
        std::fs::write(repo.path().join("untracked.rs"), "fn not_yet_added() {}\n").unwrap();

        let diff = working_tree_diff_from(repo.path(), &base).unwrap().text;
        assert!(diff.contains("committed()"), "{diff}");
        assert!(diff.contains("added_and_committed"), "{diff}");
        assert!(diff.contains("deleted file mode"), "{diff}");
        assert!(diff.contains("not_yet_added"), "{diff}");

        let against_head = working_tree_diff(repo.path()).unwrap().text;
        assert!(!against_head.contains("committed()"), "{against_head}");
        assert!(against_head.contains("not_yet_added"), "{against_head}");
    }

    /// A file named `HEAD` must not turn the revision into a path.
    #[test]
    fn test_working_tree_diff_is_not_confused_by_a_file_named_head() {
        let repo = git_repo_with_baseline();
        std::fs::write(repo.path().join("HEAD"), "not a revision\n").unwrap();
        let diff = working_tree_diff(repo.path()).unwrap().text;
        assert!(diff.contains("not a revision"), "{diff}");
    }

    /// The first substantive prompt of a session starts a rank, once; a short
    /// prompt, a later one, `ACTUAL_PROMPT_RANK=off`, a subagent and a checkout
    /// with no rules start none.
    #[test]
    fn test_a_turn_start_ranks_the_first_substantive_prompt_once() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let args = turn_start_args(repo.path());
        let prompt = |session: &str, text: &str| {
            serde_json::json!({
                "session_id": session,
                "hook_event_name": "UserPromptSubmit",
                "prompt": text,
            })
            .to_string()
        };
        let task = "Add a retry with backoff to the OAuth token refresh";
        crate::cli::commands::task_rank::take_spawned();

        // No rules directory: nothing to rank.
        exec_hook_with(&args, HookHost::Claude, &prompt("s1", task));
        assert!(crate::cli::commands::task_rank::take_spawned().is_empty());

        std::fs::create_dir_all(crate::rules::rules_dir(repo.path())).unwrap();
        exec_hook_with(&args, HookHost::Claude, &prompt("s1", "ok"));
        assert!(
            crate::cli::commands::task_rank::take_spawned().is_empty(),
            "too short"
        );

        exec_hook_with(&args, HookHost::Claude, &prompt("s1", task));
        let started = crate::cli::commands::task_rank::take_spawned();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].session_id, "s1");
        assert_eq!(started[0].prompt, task);
        assert!(!started[0].codex);

        exec_hook_with(&args, HookHost::Claude, &prompt("s1", task));
        assert!(
            crate::cli::commands::task_rank::take_spawned().is_empty(),
            "once per session"
        );

        exec_hook_with(&args, HookHost::Codex, &prompt("s2", task));
        assert!(crate::cli::commands::task_rank::take_spawned()[0].codex);

        let subagent = serde_json::json!({
            "session_id": "s3", "agent_id": "a1",
            "hook_event_name": "UserPromptSubmit", "prompt": task,
        })
        .to_string();
        exec_hook_with(&args, HookHost::Codex, &subagent);
        assert!(crate::cli::commands::task_rank::take_spawned().is_empty());

        {
            let _off = EnvGuard::set(crate::cli::commands::task_rank::PROMPT_RANK_ENV, "off");
            exec_hook_with(&args, HookHost::Claude, &prompt("s4", task));
            assert!(crate::cli::commands::task_rank::take_spawned().is_empty());
        }
        // Off did not claim the session: turning it back on ranks it.
        exec_hook_with(&args, HookHost::Claude, &prompt("s4", task));
        assert_eq!(crate::cli::commands::task_rank::take_spawned().len(), 1);
    }

    /// The marker stores `HEAD` against the session, keeps it while a later
    /// turn starts from the same commit, and follows `HEAD` once it moves.
    #[test]
    fn test_record_turn_start_stores_head_for_the_session() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = crate::rules::rules_dir(repo.path());
        let raw = serde_json::json!({
            "session_id": "sess-turn-1",
            "hook_event_name": "UserPromptSubmit",
            "prompt": "do the thing",
        })
        .to_string();
        // The start time is the clock's: checked for being set, then left out.
        let loaded = || {
            governance_session::load("sess-turn-1", &rules)
                .turn_start
                .map(|start| {
                    assert!(start.started.is_some_and(|started| started > 1_700_000_000));
                    TurnStart {
                        started: None,
                        ..start
                    }
                })
        };
        let recorded = |head: String| {
            Some(TurnStart {
                outside: Default::default(),
                root: checkout_root(repo.path()),
                head,
                diff_digest: Some(governance_session::content_digest("")),
                file_digests: Default::default(),
                started: None,
            })
        };

        exec_hook_with(&turn_start_args(repo.path()), HookHost::Claude, &raw);
        let first = head_of(repo.path());
        assert_eq!(loaded(), recorded(first.clone()));

        // The next prompt also drops the plan the last turn kept.
        governance_session::update("sess-turn-1", &rules, |session| {
            session.turn_plan = Some(super::super::adr_report::TurnPlan {
                turn: session.turn,
                text: Some("# Plan\n".to_string()),
                lines: 1,
            });
        });
        // And the diff a partly-judged round of the last turn saved.
        let saved = super::super::adr_report::saved_diff_path("sess-turn-1").unwrap();
        std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
        std::fs::write(&saved, "diff --git a/x b/x\n+one\n").unwrap();
        exec_hook_with(&turn_start_args(repo.path()), HookHost::Claude, &raw);
        assert_eq!(loaded(), recorded(first.clone()));
        assert_eq!(
            governance_session::load("sess-turn-1", &rules).turn_plan,
            None
        );
        assert!(!saved.exists(), "the next prompt discards the saved diff");

        std::fs::write(repo.path().join("service.rs"), "fn handler() { 7 }\n").unwrap();
        run_git(
            repo.path(),
            &["commit", "-q", "-am", "the previous turn's work"],
        );
        exec_hook_with(&turn_start_args(repo.path()), HookHost::Claude, &raw);
        let second = head_of(repo.path());
        assert_ne!(first, second);
        assert_eq!(loaded(), recorded(second.clone()));

        // Work an earlier turn left uncommitted is in the recorded digest.
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 8 }\n").unwrap();
        exec_hook_with(&turn_start_args(repo.path()), HookHost::Claude, &raw);
        let dirty = working_tree_diff_from(repo.path(), &second).unwrap().text;
        assert_eq!(
            governance_session::load("sess-turn-1", &rules)
                .turn_start
                .and_then(|start| start.diff_digest),
            Some(governance_session::content_digest(&dirty))
        );
    }

    /// An orphan branch in a repository with history has no commit to name,
    /// and the empty tree would be wrong once the turn moves to a branch that
    /// already existed: the last turn's record is cleared instead.
    #[test]
    fn test_record_turn_start_clears_the_record_on_an_orphan_branch() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let unborn = git_repo_with_baseline();
        run_git(unborn.path(), &["checkout", "-q", "--orphan", "fresh"]);
        let rules = crate::rules::rules_dir(unborn.path());
        let mut stale = GovernanceSession::default();
        stale.turn_start = Some(TurnStart {
            outside: Default::default(),
            root: checkout_root(unborn.path()),
            head: "a".repeat(40),
            diff_digest: None,
            file_digests: Default::default(),
            started: None,
        });
        governance_session::store("sess-turn-unborn", &rules, &stale);

        let raw = serde_json::json!({"session_id": "sess-turn-unborn", "hook_event_name": "UserPromptSubmit"}).to_string();
        exec_hook_with(&turn_start_args(unborn.path()), HookHost::Claude, &raw);

        assert_eq!(
            governance_session::load("sess-turn-unborn", &rules).turn_start,
            None
        );
    }

    /// A turn that starts in a repository with no commit records the empty
    /// tree, and that stays its base after the first commit whatever the
    /// branch is called: a branch made before it, or a rename after it.
    #[test]
    fn test_turn_base_in_a_new_repository_survives_branch_changes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        let rules = crate::rules::rules_dir(repo.path());
        let raw = serde_json::json!({"session_id": "sess-turn-new", "hook_event_name": "UserPromptSubmit"}).to_string();
        exec_hook_with(&turn_start_args(repo.path()), HookHost::Claude, &raw);
        let session = governance_session::load("sess-turn-new", &rules);
        let empty = Some(empty_tree_id(repo.path()).unwrap());
        assert_eq!(turn_base(&session, repo.path()), empty);

        run_git(repo.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.path().join("a.rs"), "fn a() {}\n").unwrap();
        run_git(repo.path(), &["add", "a.rs"]);
        run_git(repo.path(), &["commit", "-q", "-m", "first"]);
        assert_eq!(turn_base(&session, repo.path()), empty, "checkout -b");
        run_git(repo.path(), &["branch", "-M", "renamed"]);
        assert_eq!(turn_base(&session, repo.path()), empty, "branch -M");
    }

    /// History a fetch brought into a new repository is not the turn's work,
    /// even after a later fetch replaces `FETCH_HEAD`: the check falls back to
    /// `HEAD`. A push writes remote-tracking refs but no `FETCH_HEAD`, so a
    /// pushed first commit is still judged from the empty tree.
    #[test]
    fn test_turn_base_in_a_new_repository_leaves_fetched_history_out() {
        let upstream = git_repo_with_baseline();
        let other = git_repo_with_baseline();
        let turn = |steps: &[&[&str]]| {
            let repo = tempdir().unwrap();
            run_git(repo.path(), &["init", "-q", "-b", "main"]);
            let mut session = GovernanceSession::default();
            session.turn_start = Some(TurnStart {
                outside: Default::default(),
                root: checkout_root(repo.path()),
                head: empty_tree_id(repo.path()).unwrap(),
                diff_digest: None,
                file_digests: Default::default(),
                started: None,
            });
            std::fs::write(repo.path().join("mine.rs"), "fn mine() {}\n").unwrap();
            for step in steps {
                run_git(repo.path(), step);
            }
            (repo, session)
        };
        let up = upstream.path().to_str().unwrap();

        let bare = tempdir().unwrap();
        run_git(bare.path(), &["init", "-q", "--bare"]);
        let (repo, session) = turn(&[
            &["add", "mine.rs"],
            &["commit", "-q", "-m", "first"],
            &["remote", "add", "origin", bare.path().to_str().unwrap()],
            &["push", "-q", "-u", "origin", "main"],
        ]);
        git_stdout(
            repo.path(),
            &["rev-parse", "--verify", "refs/remotes/origin/main"],
        );
        assert_eq!(
            turn_base(&session, repo.path()),
            Some(empty_tree_id(repo.path()).unwrap()),
            "pushed"
        );

        let (repo, session) = turn(&[&["pull", "-q", up, "HEAD"]]);
        assert_eq!(
            resolve_turn_base(&session, repo.path()),
            TurnBase::Head,
            "pulled"
        );

        let (repo, session) = turn(&[
            &["pull", "-q", up, "HEAD"],
            &["add", "mine.rs"],
            &["commit", "-q", "-m", "mine"],
            &["fetch", "-q", other.path().to_str().unwrap(), "HEAD"],
        ]);
        assert_eq!(
            resolve_turn_base(&session, repo.path()),
            TurnBase::Head,
            "fetched again"
        );
    }

    /// An orphan branch made during the turn starts with the files of the
    /// commit it was made from, which are not the turn's work: that commit
    /// is the base, also when the turn switched to another branch first.
    /// Once those files are removed from the index, the base is the empty
    /// tree, so they do not reach the judge as deletions.
    #[test]
    fn test_turn_base_on_an_orphan_branch_is_the_commit_it_was_made_from() {
        let turn = |repo: &StdPath| {
            let mut session = GovernanceSession::default();
            session.turn_start = Some(TurnStart {
                outside: Default::default(),
                root: checkout_root(repo),
                head: head_of(repo),
                diff_digest: None,
                file_digests: Default::default(),
                started: None,
            });
            session
        };
        let repo = git_repo_with_baseline();
        let session = turn(repo.path());
        let start = head_of(repo.path());
        run_git(repo.path(), &["checkout", "-q", "--orphan", "fresh"]);
        std::fs::write(repo.path().join("notes.md"), "# notes\n").unwrap();
        let base = turn_base(&session, repo.path());
        assert_eq!(base, Some(start), "made from the turn's own branch");
        let diff = working_tree_diff_from(repo.path(), &base.unwrap())
            .unwrap()
            .text;
        assert!(diff.contains("+# notes"), "{diff}");
        assert!(
            !diff.contains("handler"),
            "carried-over file judged: {diff}"
        );

        run_git(repo.path(), &["rm", "-rqf", "service.rs", "oauth.rs"]);
        run_git(repo.path(), &["add", "notes.md"]);
        let base = turn_base(&session, repo.path());
        assert_eq!(base, None, "old files removed, new one staged");
        let diff = working_tree_diff_from(repo.path(), "HEAD").unwrap().text;
        assert!(diff.contains("+# notes"), "{diff}");
        assert!(!diff.contains("handler"), "removed file judged: {diff}");

        let repo = git_repo_with_baseline();
        run_git(repo.path(), &["checkout", "-q", "-b", "other"]);
        std::fs::write(repo.path().join("oauth.rs"), "fn sign() { hs256() }\n").unwrap();
        run_git(repo.path(), &["commit", "-q", "-am", "other"]);
        let other = head_of(repo.path());
        run_git(repo.path(), &["checkout", "-q", "-"]);
        let session = turn(repo.path());
        run_git(repo.path(), &["checkout", "-q", "other"]);
        run_git(repo.path(), &["checkout", "-q", "--orphan", "fresh"]);
        assert_eq!(
            turn_base(&session, repo.path()),
            Some(other),
            "made from a branch that existed before the turn"
        );
    }

    /// No session id means nothing to key a record on: it is ignored, and
    /// nothing is written.
    #[test]
    fn test_record_turn_start_ignores_a_payload_without_a_session_id() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();

        let no_id = r#"{"hook_event_name":"UserPromptSubmit"}"#;
        exec_hook_with(&turn_start_args(repo.path()), HookHost::Claude, no_id);

        assert!(!home.path().join("plan-check-sessions").exists());
    }

    #[test]
    fn test_turn_base_uses_the_recorded_commit_only_while_it_is_behind_head() {
        let repo = git_repo_with_baseline();
        let root = repo.path().to_path_buf();
        let canonical = checkout_root(&root);
        let start = head_of(repo.path());
        let mut session = GovernanceSession::default();
        assert_eq!(turn_base(&session, &root), None, "nothing recorded");

        session.turn_start = Some(TurnStart {
            outside: Default::default(),
            root: canonical.clone(),
            head: start.clone(),
            diff_digest: None,
            file_digests: Default::default(),
            started: None,
        });
        assert_eq!(
            turn_base(&session, &root),
            Some(start.clone()),
            "HEAD itself"
        );

        std::fs::write(repo.path().join("service.rs"), "fn handler() { 8 }\n").unwrap();
        run_git(
            repo.path(),
            &["commit", "-q", "-am", "a commit in the turn"],
        );
        assert_eq!(
            turn_base(&session, &root),
            Some(start.clone()),
            "a commit behind HEAD"
        );

        let subdir = repo.path().join("nested");
        std::fs::create_dir_all(&subdir).unwrap();
        assert_eq!(
            turn_base(&session, &subdir),
            Some(start.clone()),
            "the same checkout reached from a subdirectory"
        );

        let elsewhere = tempdir().unwrap();
        assert_eq!(
            turn_base(&session, elsewhere.path()),
            None,
            "recorded in another checkout"
        );

        session.turn_start = Some(TurnStart {
            outside: Default::default(),
            root: canonical.clone(),
            head: head_of(repo.path()),
            diff_digest: None,
            file_digests: Default::default(),
            started: None,
        });
        run_git(repo.path(), &["commit", "-q", "--amend", "-m", "rewritten"]);
        assert_eq!(
            turn_base(&session, &root),
            session.turn_start.as_ref().map(|start| start.head.clone()),
            "the turn amended its start commit"
        );

        session.turn_start = Some(TurnStart {
            outside: Default::default(),
            root: canonical,
            head: "--output=/tmp/injected".to_string(),
            diff_digest: None,
            file_digests: Default::default(),
            started: None,
        });
        assert_eq!(turn_base(&session, repo.path()), None, "not an object id");
    }

    /// How each way of rewriting history across a turn sets its base: the
    /// turn's own commits, amends and resets keep the start; anything that
    /// could bring in other commits falls back to `HEAD`, as unchecked when
    /// the turn committed.
    #[test]
    fn test_turn_base_follows_the_turns_own_history_rewrites() {
        let start_with = |setup: &[&[&str]], turn: &[&[&str]]| {
            let repo = git_repo_with_baseline();
            run_git(
                repo.path(),
                &["commit", "-q", "--allow-empty", "-m", "previous"],
            );
            for command in setup {
                run_git(repo.path(), command);
            }
            let start = head_of(repo.path());
            let mut session = GovernanceSession::default();
            session.turn_start = Some(TurnStart {
                outside: Default::default(),
                root: checkout_root(repo.path()),
                head: start.clone(),
                diff_digest: None,
                file_digests: Default::default(),
                started: None,
            });
            std::fs::write(repo.path().join("service.rs"), "fn handler() { 9 }\n").unwrap();
            for command in turn {
                run_git(repo.path(), command);
            }
            (resolve_turn_base(&session, repo.path()), start)
        };
        let amend: &[&str] = &["commit", "-q", "-a", "--amend", "--no-edit"];
        let side: &[&[&str]] = &[
            &["checkout", "-q", "-b", "side", "HEAD~1"],
            &["commit", "-q", "--allow-empty", "-m", "side"],
            &["checkout", "-q", "-"],
        ];
        type Commands<'a> = &'a [&'a [&'a str]];
        let own: &[(&str, Commands, Commands)] = &[
            ("amend", &[], &[amend]),
            (
                "commit, then amend",
                &[],
                &[&["commit", "-q", "-am", "a"], amend],
            ),
            (
                "squash into the start",
                &[],
                &[
                    &["commit", "-q", "-am", "a"],
                    &["reset", "-q", "--soft", "HEAD~2"],
                    &["commit", "-q", "-m", "squashed"],
                ],
            ),
            (
                "stash, then amend",
                &[],
                &[&["stash", "-q"], &["stash", "pop", "-q"], amend],
            ),
            ("amend, then unstage", &[], &[amend, &["reset", "-q"]]),
            (
                "amend, then a new branch",
                &[],
                &[amend, &["switch", "-q", "-c", "feat"]],
            ),
            (
                "reset past the start",
                &[],
                &[&["reset", "-q", "--hard", "HEAD~1"]],
            ),
            (
                "amend, then reset back to it",
                &[],
                &[
                    amend,
                    &["commit", "-q", "--allow-empty", "-m", "b"],
                    &["reset", "-q", "--hard", "HEAD~1"],
                ],
            ),
            (
                "commit, then revert it",
                &[],
                &[
                    &["commit", "-q", "-am", "a"],
                    &["revert", "--no-edit", "HEAD"],
                ],
            ),
            (
                "amend with signatures shown",
                &[&["config", "log.showSignature", "true"]],
                &[amend],
            ),
        ];
        for (name, setup, turn) in own {
            let (base, start) = start_with(setup, turn);
            assert_eq!(base, TurnBase::Start(start), "{name}");
        }

        let (base, start) = start_with(
            side,
            &[
                amend,
                &[
                    "merge",
                    "-q",
                    "--no-edit",
                    "--allow-unrelated-histories",
                    "side",
                ],
            ],
        );
        let unchecked = |start: String, switched| TurnBase::Unchecked { start, switched };
        assert_eq!(base, unchecked(start, false), "amend, then a merge");
        let (base, start) = start_with(side, &[amend, &["checkout", "-q", "side"]]);
        assert_eq!(
            base,
            unchecked(start, true),
            "amend, then a switch to another commit"
        );
        // Without the turn's start time, from a session recorded by an older
        // CLI, unpushed commits on the branch switched to can't be told from
        // the turn's own.
        let (base, start) = start_with(side, &[&["checkout", "-q", "side"]]);
        assert_eq!(base, unchecked(start, true), "a switch to unpushed commits");
        // A detour back to the start doesn't hide the commit made before it.
        let (base, start) = start_with(
            &[],
            &[
                &["commit", "-q", "-am", "a"],
                &["checkout", "-q", "HEAD~1"],
                &["checkout", "-q", "-"],
            ],
        );
        assert_eq!(
            base,
            unchecked(start, true),
            "commit, then a look back at the start"
        );
        let (base, start) = start_with(
            &[&["config", "core.logAllRefUpdates", "false"]],
            &[&["reflog", "expire", "--expire=now", "--all"], amend],
        );
        assert_eq!(base, unchecked(start, false), "amend with no reflog");

        // A commit built with plumbing and moved to without a commit entry is
        // the turn's; a branch made before the turn, switched to or merged
        // in, isn't.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let session_at = |repo: &StdPath, started| {
            let mut session = GovernanceSession::default();
            session.turn_start = Some(TurnStart {
                outside: Default::default(),
                root: checkout_root(repo),
                head: head_of(repo),
                diff_digest: None,
                file_digests: Default::default(),
                started,
            });
            session
        };
        for started in [None, Some(now)] {
            let repo = git_repo_with_baseline();
            let start = head_of(repo.path());
            let session = session_at(repo.path(), started);
            std::fs::write(repo.path().join("service.rs"), "fn handler() { 9 }\n").unwrap();
            run_git(repo.path(), &["add", "."]);
            let tree = git_stdout(repo.path(), &["write-tree"]);
            let built = git_stdout(
                repo.path(),
                &["commit-tree", tree.trim(), "-p", "HEAD", "-m", "built"],
            );
            run_git(repo.path(), &["reset", "-q", "--hard", built.trim()]);
            assert_eq!(
                resolve_turn_base(&session, repo.path()),
                unchecked(start, false),
                "a commit moved to with reset, started {started:?}"
            );
        }
        // An old-dated commit on top doesn't hide a fresh one beneath it.
        let repo = git_repo_with_baseline();
        let start = head_of(repo.path());
        let session = session_at(repo.path(), Some(now));
        run_git(repo.path(), &["checkout", "-q", "-b", "work"]);
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 9 }\n").unwrap();
        run_git(repo.path(), &["commit", "-q", "-am", "fresh"]);
        let status = std::process::Command::new("git")
            .args(["commit", "-q", "--allow-empty", "-m", "old"])
            .current_dir(repo.path())
            .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success());
        run_git(repo.path(), &["checkout", "-q", "-"]);
        run_git(repo.path(), &["reset", "-q", "--hard", "work"]);
        assert_eq!(
            resolve_turn_base(&session, repo.path()),
            unchecked(start, false),
            "a fresh commit under an old-dated one"
        );

        for (name, turn) in [
            (
                "a switch to a branch made before the turn",
                &["checkout", "-q", "side"][..],
            ),
            (
                "a merge of a branch made before the turn",
                &["merge", "-q", "--ff-only", "side"][..],
            ),
        ] {
            let repo = git_repo_with_baseline();
            run_git(repo.path(), &["branch", "side"]);
            run_git(repo.path(), &["checkout", "-q", "side"]);
            run_git(
                repo.path(),
                &["commit", "-q", "--allow-empty", "-m", "side"],
            );
            run_git(repo.path(), &["checkout", "-q", "-"]);
            // As if the turn started later than the side branch's commit.
            let session = session_at(repo.path(), Some(now + 10));
            run_git(repo.path(), turn);
            assert_eq!(
                resolve_turn_base(&session, repo.path()),
                TurnBase::Head,
                "{name}"
            );
        }
    }

    /// A rebase that replays only the turn's own commits onto commits from
    /// elsewhere is judged from where it replayed them, so the judge sees the
    /// turn's work and nothing it pulled in. A pull it can't account for that
    /// way falls back to `HEAD`, as unchecked when the turn committed.
    #[test]
    fn test_turn_base_leaves_out_what_a_pull_brought_in() {
        let pulled = |setup: &[&[&str]], turn: &[&[&str]], pull: &[&str]| {
            let repo = git_repo_with_baseline();
            let upstream = tempdir().unwrap();
            run_git(
                upstream.path(),
                &["clone", "-q", repo.path().to_str().unwrap(), "."],
            );
            std::fs::write(upstream.path().join("upstream.rs"), "fn theirs() {}\n").unwrap();
            run_git(upstream.path(), &["add", "."]);
            run_git(upstream.path(), &["commit", "-q", "-m", "upstream"]);
            let branch = git_stdout(upstream.path(), &["rev-parse", "--abbrev-ref", "HEAD"]);
            run_git(
                repo.path(),
                &["remote", "add", "origin", upstream.path().to_str().unwrap()],
            );
            for command in setup {
                run_git(repo.path(), command);
            }
            let start = head_of(repo.path());
            let mut session = GovernanceSession::default();
            session.turn_start = Some(TurnStart {
                outside: Default::default(),
                root: checkout_root(repo.path()),
                head: start.clone(),
                diff_digest: None,
                file_digests: Default::default(),
                started: None,
            });
            std::fs::write(repo.path().join("service.rs"), "fn handler() { 9 }\n").unwrap();
            for command in turn {
                run_git(repo.path(), command);
            }
            if !pull.is_empty() {
                let mut pull = pull.to_vec();
                pull.extend(["origin", branch.trim()]);
                run_git(repo.path(), &pull);
            }
            let base = resolve_turn_base(&session, repo.path());
            let diff = match &base {
                TurnBase::Start(base) => working_tree_diff_from(repo.path(), base).unwrap().text,
                _ => String::new(),
            };
            (base, start, diff)
        };
        let commit: &[&str] = &["commit", "-q", "-am", "mine"];
        let rebase: &[&str] = &["pull", "-q", "--rebase"];

        for (name, turn) in [
            ("commit, then pull --rebase", vec![commit]),
            (
                "two commits, then pull --rebase",
                vec![commit, &["commit", "-q", "--allow-empty", "-m", "more"]],
            ),
        ] {
            let (base, start, diff) = pulled(&[], &turn, rebase);
            assert!(
                matches!(&base, TurnBase::Start(onto) if *onto != start),
                "{name}: {base:?}"
            );
            assert!(diff.contains("+fn handler() { 9 }"), "{name}: {diff}");
            assert!(!diff.contains("upstream.rs"), "{name}: {diff}");
        }

        let unpushed: &[&[&str]] = &[&["commit", "-q", "--allow-empty", "-m", "unpushed"]];
        let (base, start, _) = pulled(unpushed, &[commit], rebase);
        assert_eq!(
            base,
            TurnBase::Unchecked {
                start,
                switched: false
            },
            "pull --rebase that also replays a commit from before the turn"
        );
        // A commit the turn pushed is in the base the rebase put its next
        // commit on, so the base would hide it.
        let (base, start, _) = pulled(
            &[],
            &[
                commit,
                &["push", "-q", "origin", "HEAD:refs/heads/pushed"],
                &["mv", "oauth.rs", "moved.rs"],
                &["commit", "-q", "-m", "more"],
                &["fetch", "-q", "origin"],
                &["rebase", "-q", "--force-rebase", "origin/pushed"],
            ],
            &[],
        );
        assert_eq!(
            base,
            TurnBase::Unchecked {
                start,
                switched: false
            },
            "a rebase onto a commit the turn pushed"
        );
        let (base, start, _) = pulled(&[], &[commit], &["pull", "-q", "--no-rebase", "--no-edit"]);
        assert_eq!(
            base,
            TurnBase::Unchecked {
                start,
                switched: false
            },
            "commit, then a merging pull"
        );
        let (base, _, _) = pulled(
            &[],
            &[&["checkout", "-q", "service.rs"]],
            &["pull", "-q", "--ff-only"],
        );
        assert_eq!(
            base,
            TurnBase::Head,
            "a fast-forward pull with no commit in the turn"
        );

        // A todo list edited to pick a commit from another branch: git moves
        // straight onto it, so the rebase names it as its base, but no
        // remote holds it.
        let side: &[&[&str]] = &[
            &["checkout", "-q", "-b", "side"],
            &["mv", "oauth.rs", "side.rs"],
            &["commit", "-q", "-m", "side"],
            &["checkout", "-q", "-"],
        ];
        let (base, start, _) = pulled(
            side,
            &[
                commit,
                &[
                    "-c",
                    "sequence.editor=sed -i '1i pick side'",
                    "rebase",
                    "-q",
                    "-i",
                    "HEAD~1",
                ],
            ],
            &[],
        );
        assert_eq!(
            base,
            TurnBase::Unchecked {
                start,
                switched: false
            },
            "a rebase that picks another branch's commit"
        );
    }

    /// The reported gap: everything the turn wrote is committed, so the tree
    /// matches `HEAD`. With the turn's start recorded the check still judges
    /// that work; without a record, the same tree reads as nothing to check.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_judges_work_committed_since_the_turn_started() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        let svc_rules = repo.path().join("svc/.actual/rules");
        std::fs::create_dir_all(&svc_rules).unwrap();
        std::fs::write(
            svc_rules.join("cross-cutting-token-signing-1c57.md"),
            OAUTH_DOC,
        )
        .unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "rules"]);

        let prompt = |id: &str| {
            serde_json::json!({"session_id": id, "hook_event_name": "UserPromptSubmit"}).to_string()
        };
        let stop =
            |id: &str| serde_json::json!({"session_id": id, "hook_event_name": "Stop"}).to_string();
        exec_hook_with(
            &turn_start_args(repo.path()),
            HookHost::Claude,
            &prompt("sess-turn-committed"),
        );

        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();
        run_git(repo.path(), &["commit", "-q", "-am", "the turn's work"]);

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "Sign every access token with RS256.", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        exec_hook_with(&args, HookHost::Claude, &stop("sess-turn-committed"));
        exec_hook_with(&args, HookHost::Claude, &stop("sess-turn-unmarked"));

        assert_eq!(
            governance_session::load("sess-turn-committed", &rules)
                .diff
                .rounds,
            1,
            "work committed during the turn must be judged"
        );
        assert_eq!(
            governance_session::load("sess-turn-unmarked", &rules)
                .diff
                .rounds,
            0,
            "against HEAD, the committed work is invisible"
        );

        // The turn starts under the root's rules, and the agent moves into a
        // subproject with rules of its own: its commit is still the turn's
        // work (actual-plugin#170).
        exec_hook_with(
            &turn_start_args(repo.path()),
            HookHost::Claude,
            &prompt("sess-turn-subproject"),
        );
        std::fs::write(
            repo.path().join("svc/oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(
            repo.path(),
            &["commit", "-q", "-m", "the turn's work in svc"],
        );
        let mut svc_args = base_args();
        svc_args.repo = Some(repo.path().to_path_buf());
        svc_args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        svc_args.rules_dir = Some(svc_rules.clone());
        exec_hook_with(&svc_args, HookHost::Claude, &stop("sess-turn-subproject"));
        assert_eq!(
            governance_session::load("sess-turn-subproject", &svc_rules)
                .diff
                .rounds,
            1,
            "a commit judged under another folder's rules than the prompt's"
        );

        // Amended into the commit the turn started from, the work is judged
        // the same; a message-only amend has nothing to judge.
        let turn = |id: &str, git: &[&[&str]]| {
            exec_hook_with(&turn_start_args(repo.path()), HookHost::Claude, &prompt(id));
            for command in git {
                run_git(repo.path(), command);
            }
            exec_hook_with(&args, HookHost::Claude, &stop(id));
            governance_session::load(id, &rules)
        };
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); sign_again(); }\n",
        )
        .unwrap();
        let amended = turn(
            "sess-turn-amended",
            &[&["commit", "-q", "-a", "--amend", "--no-edit"]],
        );
        assert_eq!(amended.diff.rounds, 1, "an amend is judged");
        let reworded = turn(
            "sess-turn-reworded",
            &[&["commit", "-q", "--amend", "-m", "reworded"]],
        );
        assert_eq!(
            reworded.diff.rounds, 0,
            "a reworded commit has nothing to judge"
        );
        assert_eq!(reworded.checks.not_checked, 0);

        // A turn that commits and then moves to another commit's history:
        // nothing left to judge, and the round counts as not checked.
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); sign_twice(); }\n",
        )
        .unwrap();
        let moved = turn(
            "sess-turn-moved",
            &[
                &["commit", "-q", "-am", "the turn's work"],
                &["checkout", "-q", "-b", "elsewhere", "HEAD~2"],
                &["commit", "-q", "--allow-empty", "-m", "someone else's"],
            ],
        );
        assert_eq!(moved.diff.rounds, 0, "commits from elsewhere aren't judged");
        assert_eq!(
            moved.checks.not_checked, 1,
            "the turn's commits weren't checked"
        );

        // With an uncommitted change left, that change is judged, but a pass
        // still counts as not checked: the commits weren't.
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); sign_thrice(); }\n",
        )
        .unwrap();
        let partly = turn(
            "sess-turn-partly",
            &[
                &["commit", "-q", "--allow-empty", "-m", "the turn's commit"],
                &["checkout", "-q", "-b", "another", "HEAD~2"],
            ],
        );
        assert_eq!(partly.diff.rounds, 1, "the uncommitted change is judged");
        assert_eq!(
            partly.checks.passed, 0,
            "a partly checked round isn't a pass"
        );
        assert_eq!(partly.checks.not_checked, 1);
    }

    /// A rule id repeated in one document shares one clearance, whichever line
    /// the judge's answer is kept for, so an unchanged diff is judged once.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_judges_a_repeated_rule_id_once_while_nothing_changes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        let doc = OAUTH_DOC.replace(
            "- **R-A-002** MUST NOT: log the raw signing key.",
            "- **R-A-001** MUST: sign with ES256.",
        );
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), doc).unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "rules"]);
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();
        let answer = serde_json::json!({"verdict": "followed", "span": "fn sign() { sign_with_rs256(); }", "reason": "uses RS256"});
        for line in ["1", "2"] {
            let bin = tempdir().unwrap();
            let response = check_output(serde_json::Value::Object(
                [(line.to_string(), answer.clone())].into_iter().collect(),
            ));
            let _binary = EnvGuard::set(
                "CLAUDE_BINARY",
                fake_claude(bin.path(), &response).to_str().unwrap(),
            );
            let session = format!("sess-repeated-{line}");
            for _ in 0..3 {
                let mut args = base_args();
                args.repo = Some(repo.path().to_path_buf());
                args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
                let raw = serde_json::json!({"session_id": session, "hook_event_name": "Stop"});
                exec_hook_with(&args, HookHost::Claude, &raw.to_string());
            }
            let rounds = governance_session::load(&session, &rules).diff.rounds;
            assert_eq!(rounds, 1, "answer kept for line {line}");
        }
    }

    /// A rule reworded after a passing turn is judged again at the next Stop,
    /// though the diff is the same; with the rule unchanged it is not.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_rejudges_a_cleared_rule_once_its_statement_changes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        let doc = rules.join("cross-cutting-token-signing-1c57.md");
        std::fs::write(&doc, OAUTH_DOC).unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "rules"]);
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();
        let stop = || {
            let mut args = base_args();
            args.repo = Some(repo.path().to_path_buf());
            args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
            let raw = serde_json::json!({"session_id": "sess-reworded", "hook_event_name": "Stop"});
            exec_hook_with(&args, HookHost::Claude, &raw.to_string());
        };
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "followed", "span": "fn sign() { sign_with_rs256(); }", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        stop();
        stop();
        let rounds = |s: &str| governance_session::load(s, &rules).diff.rounds;
        assert_eq!(
            rounds("sess-reworded"),
            1,
            "an unchanged rule stays cleared"
        );

        std::fs::write(
            &doc,
            OAUTH_DOC.replace("sign with RS256", "sign with ES256"),
        )
        .unwrap();
        stop();
        assert_eq!(
            rounds("sess-reworded"),
            2,
            "the reworded rule must be judged again"
        );
    }

    /// A rule whose document covers the changed files: an unchanged rule stays
    /// cleared over later Stops, whatever the file names, and is judged again
    /// once its header covers different files.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_keeps_a_cleared_covering_rule_until_its_files_change() {
        const DOC: &str = "---\nversion: 2\nname: signing-0001\ndescription: Signing\nmetadata:\n  actual:\n    adr_id: 0001\n    status: accepted\n  scope:\n    root: .\n    paths:\n      - src/**\n---\n\n# Signing\n\nScope: applies to `src/**`.\n\n### Rules\n\n- **R-K-001** MUST: sign with RS256.\n- **R-K-002** MUST NOT: log the raw signing key.\n";
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("signing-0001.md"), DOC).unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "rules"]);
        std::fs::create_dir_all(repo.path().join("src/deep/er")).unwrap();
        for (name, body) in [
            ("src/z last.rs", "fn z() {}\n"),
            ("src/\u{e9}t\u{e9}.rs", "fn e() {}\n"),
            ("src/a.rs", "fn sign() { sign_with_rs256(); }\n"),
            ("src/deep/er/b.rs", "fn b() {}\n"),
        ] {
            std::fs::write(repo.path().join(name), body).unwrap();
        }
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "signing-0001", "rule_id": "R-K-001", "verdict": "followed", "span": "fn sign() { sign_with_rs256(); }", "reason": "uses RS256"},
            {"doc_slug": "signing-0001", "rule_id": "R-K-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let stop = || {
            let mut args = base_args();
            args.repo = Some(repo.path().to_path_buf());
            args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
            let raw = serde_json::json!({"session_id": "sess-covering", "hook_event_name": "Stop"});
            exec_hook_with(&args, HookHost::Claude, &raw.to_string());
        };
        let rounds = || {
            governance_session::load("sess-covering", &rules)
                .diff
                .rounds
        };
        stop();
        stop();
        stop();
        assert_eq!(rounds(), 1, "an unchanged covering rule stays cleared");

        std::fs::write(
            rules.join("signing-0001.md"),
            DOC.replace("      - src/**\n", "      - src/a.rs\n"),
        )
        .unwrap();
        stop();
        assert_eq!(rounds(), 2, "fewer governed files: judged again");
    }

    /// Before a repository's first commit the check that ends a turn judges
    /// the working tree instead of failing to read a diff.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_judges_a_turn_on_an_unborn_branch() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        let session = "sess-turn-unborn-stop";
        let event = |name: &str| {
            serde_json::json!({"session_id": session, "hook_event_name": name}).to_string()
        };
        exec_hook_with(
            &turn_start_args(repo.path()),
            HookHost::Claude,
            &event("UserPromptSubmit"),
        );
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_hs256(); }\n",
        )
        .unwrap();

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "conflicting", "span": "Sign every access token with RS256.", "reason": "uses HS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        exec_hook_with(&args, HookHost::Claude, &event("Stop"));

        let session = governance_session::load(session, &rules);
        assert_eq!(session.diff.rounds, 1, "the turn must be judged");
        assert_eq!(
            session.diff.deny_counts.len(),
            1,
            "{:?}",
            session.diff.deny_counts
        );
    }

    /// The agent makes the repository's first commit during the turn: the
    /// check still judges that work instead of finding no diff.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_judges_a_first_commit_made_during_the_turn() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        let session = "sess-turn-first-commit";
        let event = |name: &str| {
            serde_json::json!({"session_id": session, "hook_event_name": name}).to_string()
        };
        exec_hook_with(
            &turn_start_args(repo.path()),
            HookHost::Claude,
            &event("UserPromptSubmit"),
        );
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_hs256(); }\n",
        )
        .unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-q", "-m", "first commit"]);

        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "conflicting", "span": "Sign every access token with RS256.", "reason": "uses HS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "not_applicable", "span": "", "reason": "no logging"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        exec_hook_with(&args, HookHost::Claude, &event("Stop"));

        let session = governance_session::load(session, &rules);
        assert_eq!(session.diff.rounds, 1, "the committed work must be judged");
        assert_eq!(
            session.diff.deny_counts.len(),
            1,
            "{:?}",
            session.diff.deny_counts
        );
    }

    /// A turn that changed nothing since its recorded start is nothing to
    /// check, the same as a clean tree against `HEAD`.
    #[test]
    fn test_exec_hook_with_nothing_changed_since_the_turn_started() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = crate::rules::rules_dir(repo.path());
        let prompt = serde_json::json!({"session_id": "sess-turn-clean", "hook_event_name": "UserPromptSubmit"}).to_string();
        let stop = serde_json::json!({"session_id": "sess-turn-clean", "hook_event_name": "Stop"})
            .to_string();
        exec_hook_with(&turn_start_args(repo.path()), HookHost::Claude, &prompt);

        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        exec_hook_with(&args, HookHost::Claude, &stop);

        let session = governance_session::load("sess-turn-clean", &rules);
        assert!(session.turn_start.is_some());
        assert_eq!(session.diff.rounds, 0);
    }

    // ── a file changed outside the agent between turns (#1224) ─────────

    /// A repo with the token-signing rules, run one turn at a time in `host`.
    #[cfg(all(unix, feature = "telemetry"))]
    struct Turns {
        repo: TempDir,
        bin: TempDir,
        host: HookHost,
    }

    #[cfg(all(unix, feature = "telemetry"))]
    impl Turns {
        fn new(host: HookHost) -> Self {
            let repo = git_repo_with_baseline();
            let rules = repo.path().join(".actual/rules");
            std::fs::create_dir_all(&rules).unwrap();
            std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
            Self {
                repo,
                bin: tempdir().unwrap(),
                host,
            }
        }

        /// One turn: the prompt, the agent writing `files`, then the `Stop`
        /// of a turn in Codex's `mode`, with the judge finding R-A-002
        /// `verdict` on `log(key);`. What the `Stop` printed, and how its
        /// round was recorded.
        fn turn(
            &self,
            files: &[(&str, &str)],
            verdict: &str,
            mode: &str,
        ) -> (String, Option<governance_session::CheckOutcome>) {
            let root = self.repo.path();
            let response = check_output(serde_json::json!([
                {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "conforming", "span": "", "reason": "uses RS256"},
                {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": verdict, "span": "log(key);", "reason": "logs the key"},
            ]));
            let _binary = EnvGuard::set(
                "CLAUDE_BINARY",
                fake_claude(self.bin.path(), &response).to_str().unwrap(),
            );
            let mut args = base_args();
            args.repo = Some(root.to_path_buf());
            args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
            args.max_rounds = 10;
            let prompt = serde_json::json!({"session_id": "sess-codex-impl", "hook_event_name": "UserPromptSubmit", "prompt": "go"});
            exec_hook_with(&args, self.host, &prompt.to_string());
            for (file, text) in files {
                std::fs::write(root.join(file), text).unwrap();
            }
            super::super::check_engine::tests::take_emitted();
            exec_hook_with(&args, self.host, &codex_stop(root, mode));
            let out = super::super::check_engine::tests::take_emitted().join("\n");
            let outcome = governance_session::load("sess-codex-impl", &root.join(".actual/rules"))
                .last_check
                .map(|check| check.outcome);
            (out, outcome)
        }

        /// A turn the user interrupts: the prompt, the agent writing
        /// `files`, and no `Stop`.
        fn interrupted(&self, files: &[(&str, &str)]) {
            let root = self.repo.path();
            let mut args = base_args();
            args.repo = Some(root.to_path_buf());
            let prompt = serde_json::json!({"session_id": "sess-codex-impl", "hook_event_name": "UserPromptSubmit", "prompt": "go"});
            exec_hook_with(&args, self.host, &prompt.to_string());
            for (file, text) in files {
                std::fs::write(root.join(file), text).unwrap();
            }
        }
    }

    /// The agent's own line still reads as an earlier turn's after the user
    /// renames its file, after the user un-commits it, and (Codex) after an
    /// interrupted turn followed by a Plan-mode turn.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_agent_lines_moved_or_uncommitted_are_not_outside_the_agent() {
        use governance_session::CheckOutcome::StillBlocked;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let logged = "fn sign() { sign_with_rs256(); log(key); }\n";
        let earlier = |out: &str, outcome| {
            assert!(out.contains("from an earlier turn, still breaks"), "{out}");
            assert!(!out.contains("changed outside the agent"), "{out}");
            assert_eq!(outcome, Some(StillBlocked));
        };

        // Renamed by hand between turns.
        let turns = Turns::new(HookHost::Claude);
        let root = turns.repo.path();
        turns.turn(&[("keys.rs", logged)], "conflicting", "default");
        std::fs::rename(root.join("keys.rs"), root.join("signing.rs")).unwrap();
        let (out, outcome) = turns.turn(&[("README.md", "# app\n")], "conflicting", "default");
        earlier(&out, outcome);

        // Committed, then un-committed by hand between turns.
        let turns = Turns::new(HookHost::Claude);
        let root = turns.repo.path();
        turns.turn(&[("oauth.rs", logged)], "conflicting", "default");
        run_git(root, &["add", "oauth.rs"]);
        run_git(root, &["commit", "-q", "-m", "oauth"]);
        turns.turn(&[("c.rs", "fn c() {}\n")], "conflicting", "default");
        run_git(root, &["reset", "-q", "--soft", "HEAD~1"]);
        let (out, outcome) = turns.turn(&[("README.md", "# app\n")], "conflicting", "default");
        earlier(&out, outcome);

        // Codex: the agent writes the line in a turn the user interrupts,
        // then a Plan-mode turn runs.
        let turns = Turns::new(HookHost::Codex);
        turns.turn(&[("c.rs", "fn c() {}\n")], "conforming", "default");
        turns.interrupted(&[("oauth.rs", logged)]);
        turns.turn(&[], "conflicting", "plan");
        let (out, outcome) = turns.turn(&[("README.md", "# app\n")], "conflicting", "default");
        earlier(&out, outcome);
    }

    /// A line the user wrote by hand between turns breaks a rule. The check
    /// says the file changed outside the agent, not that an earlier turn left
    /// it, and counts a plain block. A turn in between that checks nothing
    /// (Codex: a Plan-mode turn) doesn't lose the edit. With `later_turns`:
    /// the mark holds while nobody touches the file, also across a commit of
    /// other files; once a turn changes it, it is that turn's, and then an
    /// earlier turn's.
    #[cfg(all(unix, feature = "telemetry"))]
    fn hand_edit_between_turns_is_not_an_earlier_turns(
        host: HookHost,
        quiet_turn_mode: &str,
        later_turns: bool,
    ) {
        use governance_session::CheckOutcome::{Blocked, Passed, StillBlocked};
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let turns = Turns::new(host);
        let signed = "fn sign() { sign_with_rs256(); }\n";
        let logged = "fn sign() { sign_with_rs256(); log(key); }\n";

        assert_eq!(
            turns
                .turn(&[("oauth.rs", signed)], "conforming", "default")
                .1,
            Some(Passed)
        );
        turns.turn(&[], "conforming", quiet_turn_mode);
        std::fs::write(turns.repo.path().join("oauth.rs"), logged).unwrap();

        let (out, outcome) = turns.turn(&[("README.md", "# app\n")], "conflicting", "default");
        assert!(
            out.contains("oauth.rs, changed outside the agent since the last turn, breaks an architecture decision"),
            "{out}"
        );
        assert!(!out.contains("earlier turn"), "{out}");
        assert_eq!(outcome, Some(Blocked));
        if !later_turns {
            return;
        }

        // The agent commits its other work; nobody's touched oauth.rs.
        run_git(turns.repo.path(), &["add", "README.md"]);
        run_git(turns.repo.path(), &["commit", "-q", "-m", "readme"]);
        for file in ["c.rs", "d.rs"] {
            let (out, outcome) = turns.turn(&[(file, "fn c() {}\n")], "conflicting", "default");
            assert!(
                out.contains(
                    "oauth.rs, changed outside the agent, still breaks an architecture decision"
                ),
                "{file}: {out}"
            );
            assert_eq!(outcome, Some(Blocked));
        }

        // This turn changes the file: it's this turn's change.
        let (out, outcome) = turns.turn(
            &[(
                "oauth.rs",
                "fn sign() { sign_with_rs256(); log(key); x(); }\n",
            )],
            "conflicting",
            "default",
        );
        assert!(
            out.contains("The changes in this working tree break"),
            "{out}"
        );
        assert!(!out.contains("changed outside the agent"), "{out}");
        assert_eq!(outcome, Some(Blocked));
        let (out, outcome) = turns.turn(&[("e.rs", "fn e() {}\n")], "conflicting", "default");
        assert!(
            out.contains("oauth.rs, from an earlier turn, still breaks"),
            "{out}"
        );
        assert_eq!(outcome, Some(StillBlocked));
    }

    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_claude_hand_edit_between_turns_is_not_an_earlier_turns() {
        hand_edit_between_turns_is_not_an_earlier_turns(HookHost::Claude, "default", true);
    }

    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_codex_hand_edit_between_turns_is_not_an_earlier_turns() {
        hand_edit_between_turns_is_not_an_earlier_turns(HookHost::Codex, "plan", false);
    }

    /// The agent's own conflict, left by an earlier turn, still reads as
    /// that turn's, also after the user commits other work between turns.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_an_earlier_turns_conflict_is_not_outside_the_agent() {
        use governance_session::CheckOutcome::{Blocked, StillBlocked};
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let turns = Turns::new(HookHost::Claude);
        let logged = "fn sign() { sign_with_rs256(); log(key); }\n";

        let (_, outcome) = turns.turn(
            &[("oauth.rs", logged), ("service.rs", "fn handler() { 1 }\n")],
            "conflicting",
            "default",
        );
        assert_eq!(outcome, Some(Blocked));
        run_git(
            turns.repo.path(),
            &["commit", "-q", "-m", "handler", "service.rs"],
        );

        let (out, outcome) = turns.turn(&[("README.md", "# app\n")], "conflicting", "default");
        assert!(
            out.contains("oauth.rs, from an earlier turn, still breaks an architecture decision"),
            "{out}"
        );
        assert_eq!(outcome, Some(StillBlocked));

        // The user adds a line of their own to that file: the agent's line
        // is still the agent's.
        let tidied = format!("// tidy\n{logged}");
        std::fs::write(turns.repo.path().join("oauth.rs"), tidied).unwrap();
        let (out, outcome) = turns.turn(&[("c.rs", "fn c() {}\n")], "conflicting", "default");
        assert!(
            out.contains("oauth.rs, from an earlier turn, still breaks an architecture decision"),
            "{out}"
        );
        assert!(!out.contains("changed outside the agent"), "{out}");
        assert_eq!(outcome, Some(StillBlocked));
    }

    /// A file the end-of-turn diff left out (here, not UTF-8) or kept no line
    /// keys for (too many added lines) has unknown content then, so a change
    /// to it later is never taken for the user's.
    #[test]
    fn test_a_file_left_out_at_the_turn_end_is_never_outside() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = crate::rules::rules_dir(repo.path());
        let event = |name: &str| {
            serde_json::json!({"session_id": "sess-left-out", "hook_event_name": name}).to_string()
        };
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        exec_hook_with(
            &turn_start_args(repo.path()),
            HookHost::Claude,
            &event("UserPromptSubmit"),
        );
        std::fs::write(repo.path().join("blob.rs"), b"fn b() {}\n\xff\xfe\n").unwrap();
        let generated: String = (0..=governance_session::MAX_LINE_KEYS)
            .map(|i| format!("const C{i}: u32 = {i};\n"))
            .collect();
        std::fs::write(repo.path().join("gen.rs"), &generated).unwrap();
        exec_hook_with(&args, HookHost::Claude, &event("Stop"));
        let end = governance_session::load("sess-left-out", &rules).turn_end;
        assert_eq!(
            end.map(|end| (end.file_digests, end.lines)),
            Some((
                BTreeMap::from([
                    ("blob.rs".to_string(), String::new()),
                    ("gen.rs".to_string(), String::new())
                ]),
                BTreeMap::new()
            ))
        );

        std::fs::write(repo.path().join("blob.rs"), "fn b() { changed() }\n").unwrap();
        std::fs::write(
            repo.path().join("service.rs"),
            "fn handler() { by_hand() }\n",
        )
        .unwrap();
        exec_hook_with(
            &turn_start_args(repo.path()),
            HookHost::Claude,
            &event("UserPromptSubmit"),
        );
        let start = governance_session::load("sess-left-out", &rules)
            .turn_start
            .unwrap();
        assert_eq!(
            start.outside,
            BTreeMap::from([(
                "service.rs".to_string(),
                BTreeMap::from([(
                    governance_session::line_key("fn handler() { by_hand() }"),
                    governance_session::OutsideEdit::SinceLastTurn
                )])
            )])
        );
    }

    // ── the ADR question (agent-reported ADR use) ──────────────────────

    /// A repo whose one rule file has a v2 header and is briefed in
    /// `session`, a fake judge answering `verdict` for both rules that counts
    /// its calls in the returned file, and args pointing at both.
    #[cfg(all(unix, feature = "telemetry"))]
    fn briefed_repo(
        session: &str,
        verdict: &str,
    ) -> (TempDir, TempDir, PathBuf, ImplCheckArgs, EnvGuard) {
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("cross-cutting-token-signing-1c57.md"),
            super::super::check_telemetry::tests::with_header("adr-sign", None, OAUTH_DOC),
        )
        .unwrap();
        let index = crate::rules::scope::resolve_in(&rules, repo.path(), false)
            .unwrap()
            .index;
        let ledger_rules = super::super::rules_brief::resolve(&rules);
        crate::cli::commands::brief_ledger::record(
            &crate::cli::commands::brief_ledger::ledger_dir().unwrap(),
            &crate::cli::commands::brief_ledger::LedgerKey {
                session_id: session,
                rules_dir: &ledger_rules,
            },
            index
                .documents
                .iter()
                .map(|document| document.decision_key())
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str),
        );
        let bin = tempdir().unwrap();
        let calls = bin.path().join("calls");
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": verdict, "span": "", "reason": "judged"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conforming", "span": "", "reason": "judged"},
        ]));
        let script = fake_claude(bin.path(), &response);
        let body = std::fs::read_to_string(&script).unwrap();
        let counted = body.replacen(
            "fi\n",
            &format!("fi\necho call >> '{}'\n", calls.display()),
            1,
        );
        std::fs::write(&script, counted).unwrap();
        let binary = EnvGuard::set("CLAUDE_BINARY", script.to_str().unwrap());
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);
        (repo, bin, calls, args, binary)
    }

    #[cfg(feature = "telemetry")]
    fn judge_calls(calls: &StdPath) -> usize {
        std::fs::read_to_string(calls).map_or(0, |text| text.lines().count())
    }

    #[cfg(feature = "telemetry")]
    fn stop(args: &ImplCheckArgs, session: &str) -> Vec<serde_json::Value> {
        super::super::check_engine::tests::take_emitted();
        exec_hook_with(
            args,
            HookHost::Claude,
            &serde_json::json!({"session_id": session, "hook_event_name": "Stop"}).to_string(),
        );
        super::super::check_engine::tests::take_emitted()
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[cfg(feature = "telemetry")]
    fn deny_reason(output: &serde_json::Value) -> &str {
        assert_eq!(
            output["hookSpecificOutput"]["permissionDecision"], "deny",
            "{output}"
        );
        output["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
    }

    #[cfg(feature = "telemetry")]
    const QUESTION: &str = "Which of these ADRs did you use this turn?";

    /// A passing turn blocks once with the question. The Stop after the
    /// answer changes no file, so it finds every rule cleared and calls no
    /// judge, and asks nothing. The next turn asks again.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_a_passing_turn_asks_once_and_the_stop_after_the_answer_calls_no_judge() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let (repo, _bin, calls, mut args, _binary) = briefed_repo("sess-ask", "conforming");
        let start = |args: &ImplCheckArgs| {
            let mut start_args = turn_start_args(repo.path());
            start_args.runner = args.runner.clone();
            exec_hook_with(&start_args, HookHost::Claude, &serde_json::json!({"session_id": "sess-ask", "hook_event_name": "UserPromptSubmit"}).to_string());
        };
        start(&args);
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();

        let first = stop(&args, "sess-ask");
        assert_eq!(first.len(), 1);
        let reason = deny_reason(&first[0]);
        // The question blocks to be answered, so it says first that the
        // changes passed, and which runner judged them.
        let (passed, reason) = reason.split_once("\n\n").unwrap();
        assert_eq!(
            passed,
            "Nothing for you to do: this turn's changes follow your ADRs. Checked with \
             claude-cli (claude-sonnet-5-5). For the agent:"
        );
        assert!(reason.starts_with(QUESTION), "{reason}");
        assert!(
            reason.contains("- `cross-cutting-token-signing-1c57`: Sign With Asymmetric Keys"),
            "{reason}"
        );
        assert!(
            reason.contains("--claude-session sess-ask --turn 1-"),
            "{reason}"
        );
        assert_eq!(judge_calls(&calls), 1);

        assert!(
            stop(&args, "sess-ask").is_empty(),
            "the second Stop is a silent pass"
        );
        assert_eq!(judge_calls(&calls), 1, "and calls no judge");

        start(&args);
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); sign_again(); }\n",
        )
        .unwrap();
        let next = stop(&args, "sess-ask");
        assert!(deny_reason(&next[0]).contains("--turn 2-"), "{next:?}");
        assert_eq!(judge_calls(&calls), 2);

        // A turn that only reads, with the earlier turns' edits still
        // uncommitted, has a diff but changed nothing, so it is not asked.
        start(&args);
        assert!(
            stop(&args, "sess-ask").is_empty(),
            "a read-only turn is not asked"
        );
        assert_eq!(judge_calls(&calls), 2);

        // Reworded, the turn's commit is still diffed from the turn's start,
        // so a turn that only changed a message changed nothing to ask about.
        start(&args);
        run_git(repo.path(), &["commit", "-q", "--amend", "-m", "reworded"]);
        assert!(
            stop(&args, "sess-ask").is_empty(),
            "a reworded commit is not asked"
        );
        assert_eq!(judge_calls(&calls), 2);

        // A pass that left a file out asks, and still tells the user which.
        start(&args);
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); sign_once_more(); }\n",
        )
        .unwrap();
        std::fs::write(repo.path().join("gen.txt"), "x".repeat(200_000)).unwrap();
        let skipped = stop(&args, "sess-ask");
        assert!(
            deny_reason(&skipped[0]).contains("--turn 5-"),
            "{skipped:?}"
        );
        assert!(skipped[0].to_string().contains("gen.txt"), "{skipped:?}");

        // A session nothing was briefed in is never asked.
        args.rules_dir = None;
        let quiet = stop(&args, "sess-never-briefed");
        assert!(
            quiet
                .iter()
                .all(|out| out["hookSpecificOutput"]["permissionDecision"] != "deny"),
            "{quiet:?}"
        );
    }

    /// On a block the question follows the judge's reason, asks for the
    /// answer once that is fixed, and the block after the fix asks nothing
    /// more.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_a_blocked_turn_carries_the_question_after_the_judges_reason() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let (repo, _bin, calls, args, _binary) = briefed_repo("sess-block", "conflicting");
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_hs256(); }\n",
        )
        .unwrap();

        let first = stop(&args, "sess-block");
        let reason = deny_reason(&first[0]);
        let (judge, question) = reason.split_once("\n\nWhich of these ADRs").unwrap();
        assert!(judge.contains("R-A-001"), "{judge}");
        assert!(
            question.starts_with(" did you use this turn?"),
            "{question}"
        );
        assert!(
            question.contains(
                "\n\nAfter fixing the above, answer with one command, then end your turn:\n"
            ),
            "{question}"
        );

        // Answering the question settles nothing: the same diff is judged,
        // and blocked, again.
        let same = stop(&args, "sess-block");
        assert!(!deny_reason(&same[0]).contains(QUESTION), "{same:?}");
        assert_eq!(judge_calls(&calls), 2);

        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_hs512(); }\n",
        )
        .unwrap();
        let again = stop(&args, "sess-block");
        assert!(!deny_reason(&again[0]).contains(QUESTION), "{again:?}");
    }

    /// A round that would only have shown a notice blocks with the question
    /// instead, and the notice stays beside it for the user.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_a_notice_round_asks_and_keeps_the_notice() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let (repo, _bin, _calls, args, _binary) = briefed_repo("sess-notice", "conforming");
        let _no_claude = EnvGuard::set("CLAUDE_BINARY", "/nonexistent/path/to/claude");
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); }\n",
        )
        .unwrap();

        let out = stop(&args, "sess-notice");
        assert!(deny_reason(&out[0]).starts_with(QUESTION), "{out:?}");
        assert!(!deny_reason(&out[0]).contains("After fixing"), "{out:?}");
        let notice = out[0]["systemMessage"].as_str().unwrap();
        assert!(
            notice.starts_with("Actual couldn't check this turn's changes against your ADRs"),
            "{notice}"
        );

        // The answer changed no file, so the next Stop ends the turn without
        // running the check again, and without repeating the notice.
        assert!(stop(&args, "sess-notice").is_empty());
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs512(); }\n",
        )
        .unwrap();
        let changed = stop(&args, "sess-notice");
        assert!(
            changed[0]["systemMessage"]
                .as_str()
                .unwrap()
                .contains("Nothing was blocked."),
            "{changed:?}"
        );
    }

    #[test]
    fn test_is_object_id_accepts_only_full_hex_ids() {
        assert!(is_object_id(&"0123456789abcdef".repeat(4)[..40]));
        assert!(is_object_id(&"f".repeat(64)));
        assert!(!is_object_id(&"f".repeat(39)));
        assert!(!is_object_id(&"g".repeat(40)));
        assert!(!is_object_id("HEAD"));
    }

    // ── --codex-hook ───────────────────────────────────────────────────────

    fn codex_stop(dir: &StdPath, mode: &str) -> String {
        let path = dir.join("rollout.jsonl");
        std::fs::write(
            &path,
            serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t1","collaboration_mode_kind":mode}}).to_string(),
        )
        .unwrap();
        serde_json::json!({
            "session_id": "sess-codex-impl",
            "turn_id": "t1",
            "transcript_path": path.to_string_lossy(),
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        })
        .to_string()
    }

    #[test]
    fn test_codex_plan_turn_reads_the_rollout() {
        let dir = tempdir().unwrap();
        let read =
            |raw: String| codex_facts(&serde_json::from_str(&raw).unwrap()).plan_mode == Some(true);
        assert!(read(codex_stop(dir.path(), "plan")));
        assert!(!read(codex_stop(dir.path(), "default")));
        // Unknown is not Plan mode: the implementation gate still runs.
        assert!(!read(
            r#"{"turn_id":"t1","transcript_path":"/nonexistent"}"#.to_string()
        ));
        assert!(!read(r#"{"turn_id":"t1"}"#.to_string()));
    }

    /// A Plan-mode turn's `Stop` belongs to the plan gate: no diff is read
    /// and nothing is recorded, even with a conflicting change on disk.
    #[test]
    fn test_exec_hook_with_codex_skips_a_plan_mode_turn() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); log_signing_key(); }\n",
        )
        .unwrap();
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());

        exec_hook_with(&args, HookHost::Codex, &codex_stop(repo.path(), "plan"));
        assert_eq!(
            governance_session::load("sess-codex-impl", &rules),
            GovernanceSession::default()
        );
        exec_hook_with(&args, HookHost::Codex, "not json");
    }

    /// Any other turn is checked, and a conflict is counted.
    #[cfg(unix)]
    #[test]
    fn test_exec_hook_with_codex_checks_a_default_turn() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let rules = repo.path().join(".actual/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("cross-cutting-token-signing-1c57.md"), OAUTH_DOC).unwrap();
        std::fs::write(
            repo.path().join("oauth.rs"),
            "fn sign() { sign_with_rs256(); log_signing_key(); }\n",
        )
        .unwrap();
        let bin = tempdir().unwrap();
        let response = check_output(serde_json::json!([
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-001", "verdict": "conforming", "span": "", "reason": "uses RS256"},
            {"doc_slug": "cross-cutting-token-signing-1c57", "rule_id": "R-A-002", "verdict": "conflicting", "span": "logs the key", "reason": "forbidden"},
        ]));
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), &response).to_str().unwrap(),
        );
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        args.runner = Some(crate::cli::args::RunnerChoice::ClaudeCli);

        exec_hook_with(&args, HookHost::Codex, &codex_stop(repo.path(), "default"));
        let session = governance_session::load("sess-codex-impl", &rules);
        assert_eq!(
            session.diff.deny_counts.get(&governance_session::key(
                "cross-cutting-token-signing-1c57",
                "R-A-002"
            )),
            Some(&1)
        );
    }

    /// With nothing changed, Codex hears nothing: the status line is
    /// Claude-only.
    #[test]
    fn test_exec_hook_with_codex_and_no_diff() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let repo = git_repo_with_baseline();
        let mut args = base_args();
        args.repo = Some(repo.path().to_path_buf());
        exec_hook_with(&args, HookHost::Codex, &codex_stop(repo.path(), "default"));
    }

    /// A Codex subagent's prompt arrives under the root session's id with its
    /// own `agent_id`. It is not a turn start, it doesn't take the conflicts
    /// waiting for the user, and an override typed into it records nothing:
    /// the agent that spawned it wrote that prompt.
    #[test]
    fn test_codex_a_subagent_prompt_is_not_a_turn_start_or_an_answer() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _codex: Vec<EnvGuard> = ["CODEX_THREAD_ID", "CODEX_SESSION_ID"]
            .into_iter()
            .map(EnvGuard::remove)
            .collect();
        let repo = git_repo_with_baseline();
        let rules = crate::rules::rules_dir(repo.path());
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("doc.md"),
            "# Sign With Asymmetric Keys: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n",
        )
        .unwrap();
        let mut args = turn_start_args(repo.path());
        args.claude_hook = false;
        args.codex_hook = true;
        let prompt = |agent: Option<&str>, text: &str| {
            let mut raw = serde_json::json!({
                "session_id": "sess-sub",
                "hook_event_name": "UserPromptSubmit",
                "prompt": text,
            });
            if let Some(agent) = agent {
                raw["agent_id"] = agent.into();
            }
            raw.to_string()
        };

        exec_hook_with(&args, HookHost::Codex, &prompt(None, "build it"));
        let base = governance_session::load("sess-sub", &rules).turn_start;
        assert!(base.is_some());
        governance_session::update("sess-sub", &rules, |s| {
            s.diff
                .record_denial(&governance_session::key("doc", "R-A-001"));
            s.diff.pending = Some(governance_session::Pending::new(
                "CONFLICT R-A-001".to_string(),
            ));
        });
        std::fs::write(repo.path().join("service.rs"), "fn handler() { 8 }\n").unwrap();
        run_git(
            repo.path(),
            &["commit", "-q", "-am", "work earlier in the turn"],
        );

        exec_hook_with(
            &args,
            HookHost::Codex,
            &prompt(Some("agent-7"), "actual override all accepted"),
        );
        let picker_answer = serde_json::json!({
            "session_id": "sess-sub",
            "agent_id": "agent-7",
            "hook_event_name": "PostToolUse",
            "tool_name": "request_user_input",
        })
        .to_string();
        exec_hook_with(&args, HookHost::Codex, &picker_answer);

        let session = governance_session::load("sess-sub", &rules);
        assert_eq!(session.turn_start, base, "the root turn's base stays");
        assert!(
            session.overrides.is_empty(),
            "no override from a subagent's prompt"
        );
        assert!(
            session.diff.pending.is_some(),
            "the conflicts still wait for the user"
        );
    }
}
