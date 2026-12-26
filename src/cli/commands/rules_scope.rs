//! `actual rules index`, `rules select` and `rules eval` — the scope index's
//! user-facing surface.
//!
//! # Design
//!
//! Rendering is split into pure functions taking data and a width, the way
//! [`crate::cli::commands::rules`] does, so every panel and every JSON payload
//! is asserted on without a terminal.
//!
//! `select --explain` exists because a selector nobody can interrogate is a
//! selector nobody can fix. It prints, for each hit, which field carried it and
//! on which terms; the globs that matched a named path; the terms the corpus
//! made worthless; and the filename scan's answer beside its own at the same
//! cap, so the two can be compared on the caller's real input rather than only
//! on a golden set.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::cli::args::{RulesEvalArgs, RulesIndexArgs, RulesSelectArgs};
use crate::cli::commands::rules_rank::{self, ResolvedRunner};
use crate::cli::ui::panel::Panel;
use crate::cli::ui::term_size;
use crate::error::ActualError;
use crate::rules::scope::{
    self, baseline,
    eval::{CaseResult, EvaluationReport, GoldenCase, Scores},
    index::{AdrGroup, Field, Match, Query, ScopeIndex, Weights},
    select::{self, Selection, Stage2},
    IndexSource, PlanLanguages, ResolvedIndex,
};

fn repo_root(explicit: Option<&PathBuf>) -> PathBuf {
    explicit
        .cloned()
        .unwrap_or_else(crate::cli::commands::sync::resolve_cwd)
}

// ── rules index ──────────────────────────────────────────────────────────

pub fn exec_index(args: &RulesIndexArgs) -> Result<(), ActualError> {
    let root = repo_root(args.path.as_ref());
    if args.clear {
        let _ = scope::cache::clear_all();
    }
    let resolved = scope::resolve(&root, args.rebuild || args.clear)?;
    if args.json {
        super::write_stdout(format_args!("{}\n", render_index_json(&resolved)))
    } else {
        super::write_stdout(format_args!(
            "{}\n",
            render_index_panel(&resolved, &root, term_size::terminal_width())
        ))
    }
}

/// Documents, globs and terms, plus the terms the corpus rendered worthless.
///
/// The ubiquitous-term line is the headline diagnostic: it is where a corpus
/// admits that a filename prefix, or any other word on every document, carries
/// no signal at all.
fn render_index_panel(resolved: &ResolvedIndex, root: &Path, width: usize) -> String {
    let index = &resolved.index;
    let mut panel = Panel::titled("Scope index");
    panel = panel.line(&crate::rules::rules_dir(root).display().to_string());
    panel = panel.separator();
    panel = panel.kv("Documents", &index.len().to_string());
    panel = panel.kv("Source", resolved.source.label());
    panel = panel.kv(
        "Path globs",
        &index
            .documents
            .iter()
            .map(|doc| doc.globs.len())
            .sum::<usize>()
            .to_string(),
    );
    panel = panel.kv(
        "Inactive documents (not indexed)",
        &index.inactive_documents.to_string(),
    );
    panel = panel.kv(
        "Documents with declared paths",
        &index.declared_path_documents().to_string(),
    );
    panel = panel.kv(
        "Documents with derived paths",
        &index.derived_path_documents().to_string(),
    );
    panel = panel.kv(
        "Distinct terms",
        &index.document_frequency.len().to_string(),
    );
    panel = panel.kv(
        "Documents without a path glob",
        &index
            .documents
            .iter()
            .filter(|doc| doc.globs.is_empty())
            .count()
            .to_string(),
    );

    let ubiquitous = index.ubiquitous_terms();
    panel = panel.separator();
    if ubiquitous.is_empty() {
        panel = panel.line("No term appears in every document.");
    } else {
        panel = panel.line("Terms in every document, contributing nothing:");
        panel = panel.line(&format!("  {}", ubiquitous.join(", ")));
    }

    if let Some(report) = &resolved.report {
        if !report.errors.is_empty() {
            panel = panel.separator().line(&format!(
                "{} file(s) could not be loaded and are not indexed. Run `actual rules ls` to see why.",
                report.errors.len()
            ));
        }
    }
    panel.render(width)
}

#[derive(Serialize)]
struct JsonIndexSummary<'a> {
    source: &'a str,
    content_digest: &'a str,
    format_version: u32,
    documents: usize,
    inactive_documents: usize,
    path_globs: usize,
    documents_with_declared_paths: usize,
    documents_with_derived_paths: usize,
    distinct_terms: usize,
    documents_without_globs: usize,
    ubiquitous_terms: Vec<&'a str>,
}

fn render_index_json(resolved: &ResolvedIndex) -> String {
    let index = &resolved.index;
    let payload = JsonIndexSummary {
        source: match resolved.source {
            IndexSource::Cached => "cached",
            IndexSource::Built => "built",
            IndexSource::Rebuilt => "rebuilt",
        },
        content_digest: &index.content_digest,
        format_version: index.format_version,
        documents: index.len(),
        inactive_documents: index.inactive_documents,
        path_globs: index.documents.iter().map(|d| d.globs.len()).sum(),
        documents_with_declared_paths: index.declared_path_documents(),
        documents_with_derived_paths: index.derived_path_documents(),
        distinct_terms: index.document_frequency.len(),
        documents_without_globs: index
            .documents
            .iter()
            .filter(|d| d.globs.is_empty())
            .count(),
        ubiquitous_terms: index.ubiquitous_terms(),
    };
    to_json(&payload)
}

// ── rules select ─────────────────────────────────────────────────────────

pub fn exec_select(args: &RulesSelectArgs) -> Result<(), ActualError> {
    if args.files.is_empty() && args.plan.iter().all(|p| p.trim().is_empty()) {
        return Err(ActualError::InvalidArgument(
            "rules select needs a PLAN or at least one --file".to_string(),
        ));
    }
    let root = repo_root(args.repo.as_ref());
    let min_score = min_score(args, &root)?;
    let resolved = scope::resolve(&root, args.rebuild)?;
    let query = select_query(args, min_score);
    #[cfg(feature = "telemetry")]
    let started = std::time::Instant::now();

    if args.by_adr {
        let groups = resolved.index.search_adrs(&query, args.limit);
        return super::write_stdout(format_args!(
            "{}\n",
            if args.json {
                render_adr_json(&resolved.index, &query, &groups, args.limit, args.explain)
            } else {
                render_adr_panel(
                    &resolved.index,
                    &query,
                    &groups,
                    args.limit,
                    args.explain,
                    term_size::terminal_width(),
                )
            }
        ));
    }

    let run = run_selection(&resolved.index, &query, args)?;
    #[cfg(feature = "telemetry")]
    emit_scope_telemetry(
        &root,
        &resolved,
        &run,
        started.elapsed().as_secs_f64() * 1000.0,
    );

    if args.json {
        super::write_stdout(format_args!(
            "{}\n",
            render_select_json(&resolved.index, &query, &run, args.explain)
        ))
    } else {
        super::write_stdout(format_args!(
            "{}\n",
            render_select_panel(
                &resolved.index,
                &query,
                &run,
                args.explain,
                term_size::terminal_width(),
            )
        ))
    }
}

/// The query `rules select` runs: the plan, the `--file` paths, the floor, and
/// the plan's languages, as `plan-check` reads them.
fn select_query(args: &RulesSelectArgs, min_score: f64) -> Query {
    Query::new(args.plan.join(" "))
        .with_paths(args.files.clone())
        .with_min_score(min_score)
        .with_plan_languages()
}

#[derive(Serialize)]
struct JsonAdrSelection<'a> {
    plan: &'a str,
    paths: Vec<String>,
    /// The plan's languages, which leave out rules written for others.
    languages: &'a PlanLanguages,
    indexed_documents: usize,
    /// Counted in decisions, not documents, under `--by-adr`.
    limit: usize,
    /// The effective floor after flag/config/default resolution.
    min_score: f64,
    decisions: &'a [AdrGroup],
    #[serde(skip_serializing_if = "Option::is_none")]
    explain: Option<JsonAdrExplain<'a>>,
}

#[derive(Serialize)]
struct JsonAdrExplain<'a> {
    ubiquitous_terms: Vec<&'a str>,
    /// The status quo regrouped to the same decision-level unit and cap.
    filename_scan: Vec<AdrBaselineGroup>,
}

#[derive(Serialize)]
struct AdrBaselineGroup {
    key: String,
    /// The decision's `candidate_group_id`, when `key` is one. Omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate_group_id: Option<String>,
    title: Option<String>,
    documents: Vec<JsonBaselineHit>,
}

fn render_adr_json(
    index: &ScopeIndex,
    query: &Query,
    groups: &[AdrGroup],
    limit: usize,
    explain: bool,
) -> String {
    to_json(&JsonAdrSelection {
        plan: &query.text,
        paths: query.all_paths(),
        languages: &query.languages,
        indexed_documents: index.len(),
        limit,
        min_score: query.min_score,
        decisions: groups,
        explain: explain.then(|| JsonAdrExplain {
            ubiquitous_terms: index.ubiquitous_terms(),
            filename_scan: adr_filename_scan(index, &query.text, limit),
        }),
    })
}

/// The filename-only baseline regrouped by decision.
///
/// The ordinary baseline cap counts documents. Grouped selection counts
/// decisions, so comparing the two at the same numeric cap first retrieves
/// every filename hit, partitions them in baseline rank order, and only then
/// applies the decision cap.
fn adr_filename_scan(index: &ScopeIndex, query_text: &str, limit: usize) -> Vec<AdrBaselineGroup> {
    let mut groups: Vec<AdrBaselineGroup> = Vec::new();
    // By path, not slug, so a duplicated stem cannot resolve to the wrong
    // file. A hit the index no longer holds is skipped, not a panic.
    let hits = baseline::select(index, query_text, index.len())
        .into_iter()
        .filter_map(|hit| {
            let document = index
                .documents
                .iter()
                .find(|doc| doc.relative_path == hit.relative_path)?;
            Some((document, hit))
        });
    for (document, hit) in hits {
        let key = document.decision_key();
        let baseline_hit = JsonBaselineHit {
            slug: hit.slug,
            matched_terms: hit.matched_terms,
        };
        match groups.iter_mut().find(|group| group.key == key) {
            Some(group) => group.documents.push(baseline_hit),
            None => groups.push(AdrBaselineGroup {
                key,
                candidate_group_id: document.candidate_group_id.clone(),
                title: document.adr.clone(),
                documents: vec![baseline_hit],
            }),
        }
    }
    groups.truncate(limit);
    groups
}

/// The `--by-adr` panel: one block per decision, its documents beneath it.
///
/// The document count is printed per decision because it is the number the
/// caller is trading against — a decision carrying eleven near-identical
/// documents costs eleven documents' worth of a brief, and the grouped view
/// would otherwise hide that behind one heading.
fn render_adr_panel(
    index: &ScopeIndex,
    query: &Query,
    groups: &[AdrGroup],
    limit: usize,
    explain: bool,
    width: usize,
) -> String {
    let mut panel = Panel::titled("Rule selection by decision");
    if !query.text.trim().is_empty() {
        panel = panel.kv("Plan", &truncate(&query.text, 72));
    }
    let paths = query.all_paths();
    if !paths.is_empty() {
        panel = panel.kv("Paths", &paths.join(", "));
    }
    panel = panel.kv("Indexed documents", &index.len().to_string());
    if query.min_score > 0.0 {
        panel = panel.kv("Minimum score", &format!("{:.2}", query.min_score));
    }

    if groups.is_empty() {
        let subject = if query.text.trim().is_empty() {
            "these paths"
        } else {
            "this plan"
        };
        return panel
            .separator()
            .line(&format!("No rule document matched {subject}."))
            .render(width);
    }

    panel = panel.separator();
    for group in groups {
        panel = panel.kv(&format!("{:.2}", group.score), &truncate(group.label(), 64));
        for document in &group.documents {
            panel = panel.line(&format!("{STAGE2_INDENT}{}", document.slug));
            if explain {
                panel = append_match_evidence(panel, document, "             ");
            }
        }
    }

    if explain {
        let ubiquitous = index.ubiquitous_terms();
        panel = panel.separator();
        panel = panel.line(&format!(
            "Terms carrying no signal in this corpus: {}",
            if ubiquitous.is_empty() {
                "none".to_string()
            } else {
                ubiquitous.join(", ")
            }
        ));
        panel = panel.separator().line(&format!(
            "Filename scan grouped by decision would have chosen (cap {} decisions):",
            limit
        ));
        let scan = adr_filename_scan(index, &query.text, limit);
        if scan.is_empty() {
            panel = panel.line("  nothing — no filename segment matched");
        } else {
            for group in scan {
                let label = group
                    .title
                    .as_deref()
                    .or(group.candidate_group_id.as_deref())
                    .unwrap_or(&group.key);
                panel = panel.line(&format!("  {label}"));
                for document in group.documents {
                    panel = panel.line(&format!(
                        "    {} ({})",
                        document.slug,
                        document.matched_terms.join(", ")
                    ));
                }
            }
        }
    }

    let documents: usize = groups.iter().map(|group| group.documents.len()).sum();
    panel
        .separator()
        .line(&format!(
            "{} decision(s), {documents} document(s) shown",
            groups.len()
        ))
        .render(width)
}

/// The score floor for this invocation: the flag, else this repository's
/// floor, else the user-wide config key, else none.
///
/// A floor fitted to one rule set does not transfer to another, so the
/// per-repository value (keyed like `rejected_adrs` and `sticky_repo_scope`)
/// wins over the user-wide one. The repo key shells out to git, so it is only
/// computed when a per-repository floor exists.
///
/// An unreadable config is not a reason to refuse a selection — the same
/// reasoning `run_selection` applies to stage 2 — so it degrades to no floor,
/// which returns more rather than silently returning nothing. A configured
/// floor that was read successfully must still be valid: `NaN` would silently
/// reject every document because every comparison against it is false.
fn min_score(args: &RulesSelectArgs, root: &Path) -> Result<f64, ActualError> {
    effective_min_score(args.min_score, root)
}

/// [`min_score`] over a bare flag value, shared with `rules brief` so the hook
/// and the command cannot disagree about which floor is in force.
pub(crate) fn effective_min_score(flag: Option<f64>, root: &Path) -> Result<f64, ActualError> {
    let score = match flag {
        Some(score) => score,
        None => {
            let cfg = crate::config::paths::load().ok();
            cfg.as_ref()
                .filter(|cfg| cfg.rules_min_score_by_repo.is_some())
                .and_then(|cfg| {
                    let key = crate::cli::commands::sync::compute_repo_key(root);
                    crate::config::rules_floor::get_floor(cfg, &key)
                })
                .or_else(|| cfg.and_then(|cfg| cfg.rules_min_score))
                .unwrap_or(0.0)
        }
    };
    crate::config::types::validate_rules_min_score(score).map_err(ActualError::ConfigError)
}

/// A selection, and the runner that shaped it.
///
/// The runner label lives beside the selection rather than inside it because
/// which backend answered is a fact about this invocation, not about the
/// selection — the library type stays free of CLI wiring.
pub struct SelectionRun {
    pub selection: Selection,
    pub runner: Option<String>,
    /// The number of candidates the deterministic stage-1 prefilter produced,
    /// BEFORE the selection is capped to `limit`. Captured here because the
    /// selection itself only records the pre-cap count on the `NotNeeded`/`Applied`
    /// stage-2 statuses; degraded statuses (`NotRequested`/`NoPlan`/`Unavailable`/
    /// `Failed`) would otherwise lose it, and the capped `selected` length is a
    /// wrong substitute for `stage1_candidates` telemetry.
    pub stage1_candidates: usize,
}

/// Derive the scope-telemetry stage-2 signals from a [`Stage2`] status:
/// `(stage2_invoked, stage2_status)`. The stage-1 candidate count is NOT derived
/// here — it comes from `SelectionRun::stage1_candidates` (the true pre-cap
/// prefilter length), so a degraded status never reports the capped selection.
#[cfg(feature = "telemetry")]
fn scope_stage_stats(stage2: &Stage2) -> (bool, &'static str) {
    match stage2 {
        Stage2::NotNeeded { .. } => (false, "not-needed"),
        Stage2::NotRequested => (false, "not-requested"),
        Stage2::NoPlan => (false, "no-plan"),
        Stage2::Unavailable { .. } => (false, "unavailable"),
        Stage2::Failed { .. } => (false, "failed"),
        Stage2::Applied { .. } => (true, "applied"),
    }
}

/// Publish one `scope_select` event for this run, fire-and-forget, through the
/// PostHog proxy path. Honors the opt-out gate and never blocks or fails the
/// command (a slow/failed send is swallowed) — same contract as the governance
/// stream. Reads repo identity locally (no network beyond the git subprocess the
/// rest of the pipeline already runs).
#[cfg(feature = "telemetry")]
fn emit_scope_telemetry(
    root: &std::path::Path,
    resolved: &ResolvedIndex,
    run: &SelectionRun,
    duration_ms: f64,
) {
    use crate::telemetry::plan_governance;
    use crate::telemetry::scope::{new_scope_run_id, ScopeMetrics};

    let Some((cfg, send)) = plan_governance::gate() else {
        return;
    };

    let repo_url = crate::analysis::cache::get_git_remote_origin_url(root).unwrap_or_default();
    let commit = crate::analysis::cache::get_git_head(root).unwrap_or_default();
    let repo_hash = crate::telemetry::identity::hash_repo_identity(&repo_url, &commit);
    let repo_url_hash = crate::telemetry::identity::hash_repo_url(&repo_url);

    let selection = &run.selection;
    let selected = selection.selected.len() as u32;
    let (stage2_invoked, stage2_status) = scope_stage_stats(&selection.stage2);

    let metrics = ScopeMetrics {
        scope_run_id: new_scope_run_id(),
        rules_scanned: resolved.index.len() as u32,
        // The true pre-cap prefilter count, never the capped selection length.
        stage1_candidates: run.stage1_candidates as u32,
        stage2_invoked,
        stage2_status: stage2_status.to_string(),
        selected,
        cache_hit: matches!(resolved.source, IndexSource::Cached),
        duration_ms,
        runner: run.runner.clone(),
        repo_hash: Some(repo_hash),
        repo_url_hash: Some(repo_url_hash),
        // Same hashed identity/timestamp envelope every other governance event carries.
        identity: crate::telemetry::identity::IdentityEnvelope::resolve(&cfg, &repo_url),
    };

    // `cfg` is no longer needed past this point; dispatch persists the event and
    // hands delivery to a process that outlives this command.
    drop(cfg);
    let event = metrics.to_event_with_id(plan_governance::distinct_id_for(send));
    if send {
        dispatch_scope_event(event);
    } else {
        plan_governance::hold_back(&[event]);
    }
}

/// Spawn the detached uploader child process that drains the telemetry spool
/// (APR-004). `rules select` calls it once its scope event is spooled, and
/// `plan-check`, `impl-check` and `check-override` once theirs are.
///
/// A detached OS thread is not guaranteed to outlive `main`, so a background
/// *thread* could be terminated before its send finished, silently dropping the
/// event. A child *process* is reparented on the parent's exit rather than killed
/// with it, so it is a delivery owner that survives the short-lived command that
/// spooled the event. The parent does not wait for it — `spawn` returns
/// immediately and the handle is dropped — so the command's result and its exit
/// never depend on the send. `stdin`/`stdout`/`stderr` are detached to null so
/// the child cannot touch the user's terminal.
#[cfg(all(feature = "telemetry", not(test)))]
pub(super) fn spawn_uploader() {
    spawn_uploader_from(std::env::current_exe());
}

/// Spawn the detached uploader for a resolved executable path, or do nothing
/// when the path could not be resolved.
///
/// Split from [`spawn_uploader`] so the `current_exe()` failure branch — which
/// cannot be provoked in situ — is exercised deterministically by passing an
/// `Err` (and a bogus `Ok` path, whose `spawn` fails harmlessly) in tests.
#[cfg(feature = "telemetry")]
fn spawn_uploader_from(exe: std::io::Result<std::path::PathBuf>) {
    let Ok(exe) = exe else {
        return;
    };
    let _ = uploader_command(exe).spawn();
}

/// The uploader's command: the subcommand and nothing else. It inherits this
/// process's environment, plus this run's telemetry debug id in debug mode so
/// its outcomes land in this run's log, and reads any sign-in it sends from
/// the credentials file when it sends, so no credential is ever on its
/// command line or in its environment.
#[cfg(feature = "telemetry")]
fn uploader_command(exe: std::path::PathBuf) -> std::process::Command {
    let mut child = std::process::Command::new(exe);
    child
        .arg("__telemetry-flush")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some((key, id)) = crate::telemetry::debug::child_env() {
        child.env(key, id);
    }
    // Its own process group, as the update check's child has. Codex kills a
    // command's process group once the command returns, and a command that leads
    // its terminal's session hangs that group up when it exits. Either way the
    // uploader would die partway through a send.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut child, 0);
    child
}

/// Dispatch one scope event: persist it best-effort, then kick off delivery.
///
/// The event is first appended to the on-disk spool — an owner that survives this
/// process — so an event the spool accepts is not lost even if delivery cannot
/// complete before exit (APR-004). Spooling is best-effort: if the spool's
/// coordination lock cannot be acquired the append fails open and the event is
/// dropped rather than written unlocked (APR-007); that outcome is observed here,
/// not silently ignored, and never blocks or fails the command. Delivery is then
/// handed to a detached uploader process via [`spawn_uploader`], which the command
/// does not wait for (APR-003). The `#[cfg(test)]` twin below captures into a
/// thread-local instead, so in-process unit tests neither write the real spool nor
/// spawn a child — the real path is exercised by the subprocess integration test
/// and the spool's own unit tests.
#[cfg(all(feature = "telemetry", not(test)))]
fn dispatch_scope_event(event: crate::api::types::PlanGovernanceEvent) {
    // Persist first: durability does not depend on the send completing.
    observe_spool_result(crate::telemetry::spool::append(&event));
    // Then hand delivery to a process that outlives this command.
    spawn_uploader();
}

/// Record the outcome of a best-effort spool append so a dropped event is an
/// observed event, not a silent one. A lock-unavailable fail-open (APR-007) is
/// logged at debug and otherwise ignored — the event is intentionally dropped,
/// never retried unlocked, and the command is never failed by telemetry.
#[cfg(feature = "telemetry")]
fn observe_spool_result(result: std::io::Result<()>) {
    if let Err(e) = result {
        tracing::debug!("scope telemetry: event not spooled, dropped (best-effort): {e}");
    }
}

#[cfg(all(feature = "telemetry", test))]
fn dispatch_scope_event(event: crate::api::types::PlanGovernanceEvent) {
    tests::CAPTURED_SCOPE_EVENTS.with(|cell| cell.borrow_mut().push(event));
}

/// Run both stages, degrading to stage 1 whenever stage 2 cannot help.
///
/// Every branch here returns `Ok`. A missing config, an absent runner, a runner
/// that fails: each is recorded in the selection's [`Stage2`] status and the
/// deterministic answer is returned. The only `Err` a caller sees comes from
/// being unable to read the rule set at all, which is raised before this.
fn run_selection(
    index: &ScopeIndex,
    query: &Query,
    args: &RulesSelectArgs,
) -> Result<SelectionRun, ActualError> {
    let prefiltered = select::prefilter(index, query, args.limit, args.candidates);
    // The pre-cap stage-1 count, preserved across every branch below (including
    // the degraded ones) so telemetry reports it rather than the capped selection.
    let stage1_candidates = prefiltered.len();

    // Resolving a runner probes the environment and can spawn a subprocess, so
    // it is skipped whenever stage 2 would not be asked anyway. `finish`
    // reports `NotNeeded` on its own when the prefilter already fits inside the
    // cap, so both of these produce the honest status.
    //
    // A path-only query is skipped for a different reason: stage 2 judges
    // candidates against the plan prose, and there is none to judge against, so
    // the call would spend a model round trip to rank on nothing. `--no-rank`
    // stays `NotRequested`; the empty plan is `NoPlan`.
    if args.no_rank || query.text.trim().is_empty() || !prefiltered.needs_rank() {
        let stage2 = if !args.no_rank && query.text.trim().is_empty() {
            Stage2::NoPlan
        } else {
            Stage2::NotRequested
        };
        return Ok(SelectionRun {
            selection: prefiltered.finish(stage2),
            runner: None,
            stage1_candidates,
        });
    }

    // An unreadable config is not a reason to refuse a selection: stage 1 needs
    // nothing from it, and stage 2 degrades the same way it would with no
    // runner configured at all.
    let cfg = crate::config::paths::load().unwrap_or_default();
    let resolved_runner = match rules_rank::resolve_for_rank(
        args.runner.as_ref(),
        args.model.as_deref(),
        &cfg,
        rules_rank::DEFAULT_RUNNERS,
    ) {
        Ok(runner) => runner,
        Err(reason) => {
            return Ok(SelectionRun {
                selection: prefiltered.finish(Stage2::Unavailable { reason }),
                runner: None,
                stage1_candidates,
            })
        }
    };

    Ok(SelectionRun {
        runner: Some(resolved_runner.label()),
        selection: rank_with(&resolved_runner, &prefiltered)?,
        stage1_candidates,
    })
}

/// Drive one rank call on its own runtime.
///
/// `rules select` is a synchronous command, so the async runner is bridged here
/// rather than colouring the whole command surface — the same shape `login` and
/// `mint-token` use.
fn rank_with(
    resolved: &ResolvedRunner,
    prefiltered: &select::Prefiltered,
) -> Result<Selection, ActualError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| ActualError::InternalError(format!("failed to build tokio runtime: {e}")))?;
    Ok(runtime.block_on(prefiltered.rank_with(
        &resolved.runner,
        resolved.model.as_deref(),
        resolved.max_budget_usd,
    )))
}

/// `0.83  governs  cross-cutting-access-tokens-include-e410`, with the reason
/// beneath it and the index's own evidence too when `--explain` is on.
///
/// The reason is printed unconditionally. A selection nobody can justify is the
/// failure this command exists to fix, so it is not put behind a flag.
fn render_select_panel(
    index: &ScopeIndex,
    query: &Query,
    run: &SelectionRun,
    explain: bool,
    width: usize,
) -> String {
    let selection = &run.selection;
    let mut panel = Panel::titled("Rule selection");
    // A path-only selection has no plan; an empty `Plan:` row would suggest one
    // was given and matched nothing.
    if !query.text.trim().is_empty() {
        panel = panel.kv("Plan", &truncate(&query.text, 72));
    }
    let paths = query.all_paths();
    if !paths.is_empty() {
        panel = panel.kv("Paths", &paths.join(", "));
    }
    panel = panel.kv("Indexed documents", &index.len().to_string());
    if query.min_score > 0.0 {
        panel = panel.kv("Minimum score", &format!("{:.2}", query.min_score));
    }
    let (headline, rest) = stage2_rows(&selection.stage2.summary(), width);
    panel = panel.kv("Stage 2", &headline);
    for line in rest {
        panel = panel.line(&format!("{STAGE2_INDENT}{line}"));
    }
    if let Some(runner) = &run.runner {
        panel = panel.kv("Runner", runner);
    }

    if selection.selected.is_empty() {
        let subject = if query.text.trim().is_empty() {
            "these paths"
        } else {
            "this plan"
        };
        return panel
            .separator()
            .line(&format!("No rule document matched {subject}."))
            .render(width);
    }

    let evidence = index_evidence(index, query, selection);
    panel = panel.separator();
    for (position, rule) in selection.selected.iter().enumerate() {
        let verdict = rule
            .verdict
            .map(|v| format!("{:<9}", v.as_str()))
            .unwrap_or_default();
        panel = panel.kv(
            &format!("{:.2}", rule.score),
            &format!("{verdict}{}", rule.slug),
        );
        panel = panel.line(&format!("      {}", truncate(&rule.reason, 68)));
        if !explain {
            continue;
        }
        panel = append_match_evidence(panel, &evidence[position], "      ");
    }

    if explain {
        let ubiquitous = index.ubiquitous_terms();
        panel = panel.separator();
        panel = panel.line(&format!(
            "Terms carrying no signal in this corpus: {}",
            if ubiquitous.is_empty() {
                "none".to_string()
            } else {
                ubiquitous.join(", ")
            }
        ));
        panel = panel.separator();
        panel = panel.line(&format!(
            "Filename scan would have chosen (cap {}):",
            selection.limit
        ));
        // Same budget as this invocation. Comparing against the status-quo
        // cap of 5 while `--limit` is 10 (the default) or 20 would make the
        // two answers look different for a reason that is not the selector.
        let scan = baseline::select(index, &query.text, selection.limit);
        if scan.is_empty() {
            panel = panel.line("  nothing — no filename segment matched");
        } else {
            for hit in &scan {
                panel = panel.line(&format!(
                    "  {} ({})",
                    hit.slug,
                    hit.matched_terms.join(", ")
                ));
            }
        }
    }

    panel = panel.separator().line(&format!(
        "{} of {} documents shown",
        selection.selected.len(),
        index.len()
    ));
    panel.render(width)
}

/// Add one stage-1 match's title, weighted signals and strongest path evidence.
///
/// Both document and decision views use the same evidence; only indentation
/// differs because grouped documents sit one level beneath their decision.
fn append_match_evidence(mut panel: Panel, hit: &Match, indent: &str) -> Panel {
    if let Some(title) = &hit.title {
        panel = panel.line(&format!("{indent}{}", truncate(title, 68)));
    }
    for contribution in &hit.contributions {
        let detail = if contribution.matched.is_empty() {
            String::new()
        } else {
            format!(" — {}", contribution.matched.join(", "))
        };
        panel = panel.line(&format!(
            "{indent}{:<11} {:.2}{}",
            contribution.field.as_str(),
            contribution.weighted,
            detail
        ));
    }
    for glob in hit.matched_globs.iter().take(3) {
        panel = panel.line(&format!(
            "{indent}glob        {} ~ {} ({} segments{})",
            glob.glob,
            glob.query_path,
            glob.segments,
            if glob.exact { ", exact" } else { "" }
        ));
    }
    panel
}

/// Aligns a wrapped stage-2 line under the `Stage 2: ` label.
const STAGE2_INDENT: &str = "         ";

/// Split the stage-2 status into the `Stage 2:` row and any continuation lines.
///
/// The panel truncates a row that does not fit, and the stage-2 status is the
/// one row here that can legitimately run long: it carries the reason a runner
/// was unavailable, which is the only thing telling a reader why they got a
/// degraded answer. Truncating that turns an actionable message into a mystery,
/// so it wraps instead.
fn stage2_rows(summary: &str, width: usize) -> (String, Vec<String>) {
    // The panel's own frame and padding take four columns, and the `Stage 2: `
    // label takes the indent's worth on top of that.
    let available = width.saturating_sub(4).saturating_sub(STAGE2_INDENT.len());
    let mut lines = crate::cli::ui::tui::log::wrap_line(summary, available).into_iter();
    let headline = lines.next().unwrap_or_default();
    (headline, lines.collect())
}

/// The index's own evidence for each selected rule, aligned with the selection.
///
/// Recomputed from the index rather than carried through the selection, because
/// stage 2 may reorder and drop rules and the evidence has to follow the rule
/// rather than the rank it originally had.
fn index_evidence(index: &ScopeIndex, query: &Query, selection: &Selection) -> Vec<Match> {
    // Searching the whole index, not the cap: a rule stage 2 promoted may sit
    // below the cap in the raw ranking.
    let ranked = index.search(query, index.len().max(1));
    selection
        .selected
        .iter()
        .map(|rule| {
            // One entry per selected rule, so the result stays aligned with the
            // selection. By path, not slug: a stem shared by two files must not
            // give one the other's evidence. Every selected rule came from this
            // same index, so a miss would mean the two disagreed about their
            // own contents; it gets an evidence-free entry rather than a panic.
            ranked
                .iter()
                .find(|hit| hit.relative_path == rule.relative_path)
                .cloned()
                .unwrap_or_else(|| Match {
                    slug: rule.slug.clone(),
                    relative_path: rule.relative_path.clone(),
                    title: rule.title.clone(),
                    adr: None,
                    adr_id: rule.adr_id.clone(),
                    candidate_group_id: rule.candidate_group_id.clone(),
                    root: rule.root.clone(),
                    score: rule.score,
                    contributions: Vec::new(),
                    matched_globs: Vec::new(),
                })
        })
        .collect()
}

#[derive(Serialize)]
struct JsonSelection<'a> {
    /// The plan's languages, which leave out rules written for others.
    languages: &'a PlanLanguages,
    #[serde(flatten)]
    selection: &'a Selection,
    /// The effective floor after flag/config/default resolution.
    min_score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    explain: Option<JsonExplain<'a>>,
}

#[derive(Serialize)]
struct JsonExplain<'a> {
    ubiquitous_terms: Vec<&'a str>,
    /// The index's per-signal attribution for the rules that were selected.
    evidence: Vec<Match>,
    filename_scan: Vec<JsonBaselineHit>,
}

#[derive(Serialize)]
struct JsonBaselineHit {
    slug: String,
    matched_terms: Vec<String>,
}

fn render_select_json(
    index: &ScopeIndex,
    query: &Query,
    run: &SelectionRun,
    explain: bool,
) -> String {
    let payload = JsonSelection {
        languages: &query.languages,
        selection: &run.selection,
        min_score: query.min_score,
        runner: run.runner.as_deref(),
        explain: explain.then(|| JsonExplain {
            ubiquitous_terms: index.ubiquitous_terms(),
            evidence: index_evidence(index, query, &run.selection),
            filename_scan: baseline::select(index, &query.text, run.selection.limit)
                .into_iter()
                .map(|hit| JsonBaselineHit {
                    slug: hit.slug,
                    matched_terms: hit.matched_terms,
                })
                .collect(),
        }),
    };
    to_json(&payload)
}

// ── rules eval ───────────────────────────────────────────────────────────

pub fn exec_eval(args: &RulesEvalArgs) -> Result<(), ActualError> {
    let root = repo_root(args.repo.as_ref());
    let cases = load_golden_set(&args.golden)?;
    let resolved = scope::resolve(&root, args.rebuild)?;
    let weights = ablated_weights(&args.ablate)?;
    let mut comparison = run_evaluation(
        &resolved.index,
        &cases,
        args.limit,
        args.min_score,
        &weights,
    );
    if args.rank {
        comparison.two_stage = Some(evaluate_two_stage(&resolved.index, &cases, args)?);
    }

    if args.json {
        super::write_stdout(format_args!("{}\n", to_json(&comparison)))
    } else {
        super::write_stdout(format_args!(
            "{}\n",
            render_eval_panel(&comparison, term_size::terminal_width())
        ))
    }
}

/// Apply `--ablate` switches to the default weights.
///
/// An unknown field name is an error rather than a silent no-op: an ablation
/// that quietly measured nothing would be reported as a result.
pub(crate) fn ablated_weights(ablate: &[String]) -> Result<Weights, ActualError> {
    let mut weights = Weights::default();
    for name in ablate {
        let field = Field::ALL
            .iter()
            .find(|field| field.as_str() == name.to_ascii_lowercase())
            .ok_or_else(|| {
                ActualError::InvalidArgument(format!(
                    "unknown signal `{name}`; expected one of: {}",
                    Field::ALL
                        .iter()
                        .map(|f| f.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
        weights = weights.without(*field);
    }
    Ok(weights)
}

/// Read a golden set from JSON, reporting the file that failed rather than the
/// bare serde message — a golden set is usually hand-written, and "which file"
/// is half the fix.
pub(crate) fn load_golden_set(path: &Path) -> Result<Vec<GoldenCase>, ActualError> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        ActualError::InvalidArgument(format!("failed to read golden set {}: {e}", path.display()))
    })?;
    serde_json::from_str(&text).map_err(|e| {
        ActualError::InvalidArgument(format!(
            "failed to parse golden set {}: {e}",
            path.display()
        ))
    })
}

/// Both selectors, over the same cases, at the same cap.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Comparison {
    pub(crate) limit: usize,
    /// The floor used by the scope index and the optional two-stage selector.
    pub(crate) min_score: f64,
    pub(crate) cases: usize,
    pub(crate) weights: Weights,
    pub(crate) scope_index: EvaluationReport,
    pub(crate) filename_scan: EvaluationReport,
    /// The two-stage selector, present only under `--rank`. It costs one runner
    /// call per case, so it is never scored by default: the offline comparison
    /// is what CI can afford to run on every commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) two_stage: Option<EvaluationReport>,
}

impl Comparison {
    /// True when the index beats the filename scan on pooled F1 — the single
    /// claim this task has to support.
    pub fn index_wins(&self) -> bool {
        self.scope_index.micro.f1 > self.filename_scan.micro.f1
    }
}

/// Score both selectors on `cases`, each allowed `limit` documents.
///
/// The cap is shared deliberately. Giving the index a larger budget than the
/// status quo would buy recall with an advantage the status quo never had, and
/// the comparison would prove nothing.
pub(crate) fn run_evaluation(
    index: &ScopeIndex,
    cases: &[GoldenCase],
    limit: usize,
    min_score: f64,
    weights: &Weights,
) -> Comparison {
    let mut index_cases = Vec::with_capacity(cases.len());
    let mut scan_cases = Vec::with_capacity(cases.len());

    for case in cases {
        let query = Query::new(case.plan.clone())
            .with_paths(case.paths.clone())
            .with_min_score(min_score)
            .with_plan_languages();
        let selected: Vec<String> = index
            .search_weighted(&query, limit, weights)
            .into_iter()
            .map(|hit| hit.slug)
            .collect();
        index_cases.push(CaseResult {
            name: case.name.clone(),
            scores: Scores::measure(&selected, &case.expected),
            selected,
            expected: case.expected.clone(),
        });

        let scanned: Vec<String> = baseline::select(index, &case.plan, limit)
            .into_iter()
            .map(|hit| hit.slug)
            .collect();
        scan_cases.push(CaseResult {
            name: case.name.clone(),
            scores: Scores::measure(&scanned, &case.expected),
            selected: scanned,
            expected: case.expected.clone(),
        });
    }

    Comparison {
        limit,
        min_score,
        cases: cases.len(),
        weights: *weights,
        scope_index: EvaluationReport::new("scope-index", index_cases),
        filename_scan: EvaluationReport::new("filename-scan", scan_cases),
        two_stage: None,
    }
}

/// Score the two-stage selector on the same cases, at the same cap.
///
/// The cap is shared with the other two selectors for the same reason they
/// share it with each other: a selector given a larger budget than the status
/// quo would buy recall with an advantage the status quo never had.
///
/// A runner that cannot be resolved is an error here, unlike in `rules select`.
/// Asking to measure the ranked selector and silently measuring the prefilter
/// instead would report a number for something that never ran.
fn evaluate_two_stage(
    index: &ScopeIndex,
    cases: &[GoldenCase],
    args: &RulesEvalArgs,
) -> Result<EvaluationReport, ActualError> {
    let cfg = crate::config::paths::load().unwrap_or_default();
    let resolved = rules_rank::resolve_for_rank(
        args.runner.as_ref(),
        args.model.as_deref(),
        &cfg,
        rules_rank::DEFAULT_RUNNERS,
    )
    .map_err(ActualError::ConfigError)?;

    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        let query = Query::new(case.plan.clone())
            .with_paths(case.paths.clone())
            .with_min_score(args.min_score)
            .with_plan_languages();
        let prefiltered = select::prefilter(index, &query, args.limit, args.candidates);
        // The same call `rules select` makes, gate included. A measurement that
        // ranked cases the command would have left alone would be reporting a
        // number for a path nobody takes.
        //
        // A case whose rank fails degrades to the prefilter inside `rank_with`
        // rather than aborting the run: a partial measurement across ten plans
        // is worth more than no measurement because the ninth timed out, and
        // the reason is recorded on the selection either way.
        let selection = rank_with(&resolved, &prefiltered)?;
        if let Stage2::Failed { reason } = &selection.stage2 {
            tracing::warn!(case = %case.name, "rank failed, scoring the prefilter: {reason}");
        }
        let selected: Vec<String> = selection
            .selected
            .iter()
            .map(|rule| rule.slug.clone())
            .collect();
        results.push(CaseResult {
            name: case.name.clone(),
            scores: Scores::measure(&selected, &case.expected),
            selected,
            expected: case.expected.clone(),
        });
    }
    Ok(EvaluationReport::new("two-stage", results))
}

fn render_eval_panel(comparison: &Comparison, width: usize) -> String {
    let mut panel = Panel::titled("Scope index evaluation");
    panel = panel.kv("Cases", &comparison.cases.to_string());
    panel = panel.kv("Documents per selection", &comparison.limit.to_string());
    if comparison.min_score > 0.0 {
        panel = panel.kv("Minimum score", &format!("{:.2}", comparison.min_score));
    }
    let disabled: Vec<&str> = Field::ALL
        .iter()
        .filter(|field| comparison.weights.get(**field) == 0.0)
        .map(|field| field.as_str())
        .collect();
    if !disabled.is_empty() {
        panel = panel.kv("Signals switched off", &disabled.join(", "));
    }
    panel = panel.separator();
    panel = panel.line(&comparison.scope_index.summary_line());
    panel = panel.line(&comparison.filename_scan.summary_line());
    if let Some(two_stage) = &comparison.two_stage {
        panel = panel.line(&two_stage.summary_line());
    }
    panel = panel.separator();
    panel = panel.line(&format!(
        "Scope index {} the filename scan on pooled F1 ({:.2} vs {:.2}).",
        if comparison.index_wins() {
            "beats"
        } else {
            "does not beat"
        },
        comparison.scope_index.micro.f1,
        comparison.filename_scan.micro.f1,
    ));

    let misses = comparison.scope_index.total_misses();
    if !misses.is_empty() {
        panel = panel
            .separator()
            .line("Plans that retrieved no expected rule:");
        for case in misses {
            panel = panel.line(&format!("  {}", case.name));
        }
    }
    panel.render(width)
}

// ── shared ───────────────────────────────────────────────────────────────

fn to_json<T: Serialize>(payload: &T) -> String {
    serde_json::to_string_pretty(payload)
        .expect("scope index report is serializable — this is a programmer error")
}

/// Shorten to `width` characters with an ellipsis, counting characters rather
/// than bytes so a multi-byte plan cannot panic.
fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only the tests build verdicts by hand; the command paths reach stage 2
    // through `Prefiltered::rank_with`.
    use crate::rules::scope::rank;

    /// Both arms of the uploader's executable-path resolution: a failed
    /// `current_exe()` (`Err`) must be a silent no-op, and a resolved path whose
    /// `spawn` fails (a bogus executable) must be swallowed too — neither may
    /// panic or block. This covers the error branch `spawn_uploader` cannot reach
    /// in situ, `current_exe()` being effectively infallible in the live process.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_spawn_uploader_from_is_a_silent_noop_on_any_unresolvable_exe() {
        // current_exe() failed: nothing is spawned, nothing panics.
        spawn_uploader_from(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no current exe",
        )));
        // A resolved but non-executable path: spawn returns Err, which is
        // swallowed exactly like the success case.
        spawn_uploader_from(Ok(std::path::PathBuf::from(
            "/nonexistent/actual-cli-uploader-bogus",
        )));
    }

    /// A process that leads its own group has a group id equal to its pid. An
    /// uploader left in this test's group would not, and would die with that
    /// group when an agent kills it or a session-leading parent hangs it up.
    #[cfg(all(unix, feature = "telemetry"))]
    #[test]
    fn test_spawn_uploader_from_starts_the_child_in_its_own_process_group() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let out = dir.path().join("ids");
        let script = dir.path().join("fake-actual");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$$ $(ps -o pgid= -p $$)\" > '{0}.tmp' && mv '{0}.tmp' '{0}'\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        spawn_uploader_from(Ok(script));

        let started = std::time::Instant::now();
        while !out.exists() && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let ids = std::fs::read_to_string(&out).expect("the uploader should have run");
        let ids: Vec<&str> = ids.split_whitespace().collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(ids[0], ids[1], "pid and process group id should match");
    }

    /// The uploader's command line is the subcommand alone, and it sets no
    /// variable of its own, so the uploader starts with no credential on its
    /// command line or in its environment that this process didn't already
    /// have. It reads the sign-in it sends from the credentials file instead.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_the_uploader_command_carries_no_credential() {
        use crate::telemetry::debug::{ENV, ID_ENV};
        let _lock = crate::testutil::ENV_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _debug = crate::testutil::EnvGuard::remove(ENV);
        let command = uploader_command(std::path::PathBuf::from("actual"));

        let args: Vec<&std::ffi::OsStr> = command.get_args().collect();
        assert_eq!(args, ["__telemetry-flush"]);
        assert_eq!(command.get_envs().count(), 0);

        // In debug mode it sets one more: the id its outcomes are logged under.
        let _on = crate::testutil::EnvGuard::set(ENV, "1");
        let _id = crate::testutil::EnvGuard::set(ID_ENV, "parent-id");
        let command = uploader_command(std::path::PathBuf::from("actual"));
        let envs: Vec<_> = command.get_envs().collect();
        assert_eq!(
            envs,
            [(
                std::ffi::OsStr::new(ID_ENV),
                Some(std::ffi::OsStr::new("parent-id"))
            )]
        );
    }

    /// Both outcomes of a best-effort spool append are observed without panicking
    /// or failing the command: a success is a no-op, and a lock-unavailable
    /// fail-open drop (APR-007) is recorded and swallowed.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_observe_spool_result_handles_success_and_dropped_event() {
        observe_spool_result(Ok(()));
        observe_spool_result(Err(std::io::Error::other(
            "spool lock unavailable; dropping event (best-effort)",
        )));
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn test_scope_stage_stats_maps_every_stage2_status() {
        // `applied` is the only invoked case; the rest are skipped/degraded.
        // The stage-1 candidate count is no longer derived here (it comes from
        // SelectionRun::stage1_candidates), so this only maps invoked + status.
        assert_eq!(
            scope_stage_stats(&Stage2::Applied {
                candidates: 30,
                governs: 3,
                related: 2,
                unrelated: 1,
                unjudged: 24,
            }),
            (true, "applied")
        );
        assert_eq!(
            scope_stage_stats(&Stage2::NotNeeded { candidates: 5 }),
            (false, "not-needed")
        );
        assert_eq!(
            scope_stage_stats(&Stage2::NotRequested),
            (false, "not-requested")
        );
        assert_eq!(scope_stage_stats(&Stage2::NoPlan), (false, "no-plan"));
        assert_eq!(
            scope_stage_stats(&Stage2::Unavailable {
                reason: "no runner".into()
            }),
            (false, "unavailable")
        );
        assert_eq!(
            scope_stage_stats(&Stage2::Failed {
                reason: "bad json".into()
            }),
            (false, "failed")
        );
    }

    // Hermetic capture for scope telemetry: `dispatch_scope_event`'s `#[cfg(test)]`
    // twin pushes here instead of hitting the network, so no unit test ever egresses.
    #[cfg(feature = "telemetry")]
    thread_local! {
        pub(super) static CAPTURED_SCOPE_EVENTS:
            std::cell::RefCell<Vec<crate::api::types::PlanGovernanceEvent>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    #[cfg(feature = "telemetry")]
    fn with_captured_scope_events(f: impl FnOnce()) -> Vec<crate::api::types::PlanGovernanceEvent> {
        CAPTURED_SCOPE_EVENTS.with(|cell| cell.borrow_mut().clear());
        f();
        CAPTURED_SCOPE_EVENTS.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn test_emit_scope_telemetry_opt_out_captures_nothing() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _no_tel = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");

        let root = seed(&[("cross-cutting-token-signing-e410.md", OAUTH)]);
        let resolved_index = resolved(root.path());
        let run = run_selection(
            &resolved_index.index,
            &Query::new("rotate the signing key"),
            &select_args(root.path(), 1),
        )
        .expect("selection succeeds");

        let events = with_captured_scope_events(|| {
            emit_scope_telemetry(root.path(), &resolved_index, &run, 1.0)
        });
        assert!(events.is_empty(), "opted-out run must emit nothing");
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn test_emit_scope_telemetry_emits_a_scope_select_event() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _tel_on = EnvGuard::remove("ACTUAL_NO_TELEMETRY");

        let root = seed(&[("cross-cutting-token-signing-e410.md", OAUTH)]);
        let resolved_index = resolved(root.path());
        let run = run_selection(
            &resolved_index.index,
            &Query::new("rotate the signing key"),
            &select_args(root.path(), 1),
        )
        .expect("selection succeeds");

        let events = with_captured_scope_events(|| {
            emit_scope_telemetry(root.path(), &resolved_index, &run, 42.0)
        });
        assert_eq!(events.len(), 1);
        let props = events[0].properties.as_ref().unwrap();
        assert_eq!(
            events[0].event,
            crate::api::types::PlanGovernanceEventName::PlanGovernanceScopeSelect
        );
        assert_eq!(props.command.as_deref(), Some("rules select"));
        assert_eq!(props.duration_ms, Some(42.0));
        assert!(props.scope_run_id.is_some());
        assert!(props.rules_scanned.is_some());
        assert!(props.stage2_status.is_some());
    }

    /// How many scope events one `rules select` run hands off with `config` in
    /// the config file, and whether it wrote a telemetry id.
    #[cfg(feature = "telemetry")]
    fn scope_events_under(config: &str) -> (usize, bool) {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _tel_on = EnvGuard::remove("ACTUAL_NO_TELEMETRY");
        std::fs::write(home.path().join("config.yaml"), config).unwrap();
        crate::testutil::notice_recorded(home.path());

        let root = seed(&[("cross-cutting-token-signing-e410.md", OAUTH)]);
        let resolved_index = resolved(root.path());
        let run = run_selection(
            &resolved_index.index,
            &Query::new("rotate the signing key"),
            &select_args(root.path(), 1),
        )
        .expect("selection succeeds");

        let events = with_captured_scope_events(|| {
            emit_scope_telemetry(root.path(), &resolved_index, &run, 1.0)
        });
        (events.len(), home.path().join("telemetry-id").exists())
    }

    /// `telemetry.enabled: false` in a config file that doesn't load: no
    /// event is built, and no telemetry id is written.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_emit_scope_telemetry_sends_nothing_when_the_config_cannot_load() {
        assert_eq!(
            scope_events_under(crate::testutil::UNLOADABLE_TELEMETRY_OPT_OUT),
            (0, false)
        );
    }

    /// The positive control: a config that loads sends the scope event.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_emit_scope_telemetry_sends_when_the_config_loads() {
        assert_eq!(
            scope_events_under(crate::testutil::LOADABLE_TELEMETRY_ON),
            (1, true)
        );
    }

    /// Privacy regression at the command layer: an event built over a plan that
    /// carries a sentinel string must not carry that text — only counts, enums,
    /// ids and hashes are ever handed off for delivery. (The non-blocking dispatch
    /// and durable delivery are exercised end to end by the subprocess test in
    /// `tests/cli_test.rs` and the spool's own unit tests.)
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_emit_scope_telemetry_hands_off_no_raw_selection_text() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _tel_on = EnvGuard::remove("ACTUAL_NO_TELEMETRY");

        let root = seed(&[("cross-cutting-token-signing-e410.md", OAUTH)]);
        let resolved_index = resolved(root.path());
        let run = run_selection(
            &resolved_index.index,
            &Query::new("rotate the signing key SENTINEL-PLAN-TEXT"),
            &select_args(root.path(), 1),
        )
        .expect("selection succeeds");
        let events = with_captured_scope_events(|| {
            emit_scope_telemetry(root.path(), &resolved_index, &run, 1.0)
        });
        assert_eq!(events.len(), 1);
        assert!(
            !serde_json::to_string(&events[0])
                .unwrap()
                .contains("SENTINEL-PLAN-TEXT"),
            "raw plan text must never reach the wire"
        );
    }

    use tempfile::{tempdir, TempDir};

    use crate::rules::scope::eval::GoldenCase;
    use crate::testutil::{EnvGuard, ENV_MUTEX};

    /// A cache hit carries no load report, because it never reads the rule
    /// files. The panel must still render, and must omit the parse-failure line
    /// it can no longer know about.
    #[test]
    fn test_index_panel_renders_a_cache_hit_without_a_load_report() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = sample();

        scope::resolve(root.path(), true).unwrap();
        let cached = scope::resolve(root.path(), false).unwrap();
        assert!(cached.report.is_none(), "expected a cache hit");

        let out = render_index_panel(&cached, root.path(), 100);
        assert!(out.contains("(cached)"), "{out}");
        assert!(!out.contains("could not be loaded"), "{out}");
    }

    /// The eval panel states a verdict either way. Only the losing wording was
    /// ever rendered, so the winning sentence went out unchecked.
    #[test]
    fn test_eval_panel_states_that_the_index_beats_the_scan() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = sample();
        let index = resolved(root.path()).index;

        // Phrased to avoid every filename segment, so the scan finds nothing
        // while the prose and title signals still reach the right document.
        let cases = vec![GoldenCase {
            name: "rs256-key-rotation".to_string(),
            plan: "rotate RS256 keys used by the public API".to_string(),
            paths: Vec::new(),
            expected: vec!["cross-cutting-token-signing-e410".to_string()],
        }];

        let comparison = run_evaluation(&index, &cases, 5, 0.0, &Weights::default());
        assert!(comparison.index_wins(), "{comparison:?}");
        let out = render_eval_panel(&comparison, 100);
        assert!(out.contains("Scope index beats the filename scan"), "{out}");
    }

    /// The JSON `source` field must report each of the three ways an index can
    /// be obtained. Only the forced rebuild was ever exercised, so a mislabelled
    /// cache hit would have shipped unnoticed.
    #[test]
    fn test_index_json_reports_built_then_cached_then_rebuilt() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = sample();

        for expected in ["built", "cached"] {
            let outcome = scope::resolve(root.path(), false).unwrap();
            let value: serde_json::Value =
                serde_json::from_str(&render_index_json(&outcome)).unwrap();
            assert_eq!(value["source"], expected);
        }

        let outcome = scope::resolve(root.path(), true).unwrap();
        let value: serde_json::Value = serde_json::from_str(&render_index_json(&outcome)).unwrap();
        assert_eq!(value["source"], "rebuilt");
    }

    /// When no term is shared by every document there is nothing to retire, and
    /// `--explain` must say "none" rather than printing an empty list.
    #[test]
    fn test_select_explain_reports_no_worthless_terms_when_none_are_shared() {
        const WIDGETS: &str =
            "# Widgets\n\nGoverns widgets.\n\n### Rules\n\n- **R-W-001** MUST: w.\n";
        const GADGETS: &str =
            "# Gadgets\n\nConcerns gadgets.\n\n### Rules\n\n- **R-G-001** MUST: g.\n";

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        // Two documents with disjoint vocabulary and no shared filename
        // segment, so the ubiquitous set is genuinely empty.
        let root = seed(&[("widgets.md", WIDGETS), ("gadgets.md", GADGETS)]);
        let index = resolved(root.path()).index;
        let ubiquitous = index.ubiquitous_terms();
        assert!(ubiquitous.is_empty(), "{ubiquitous:?}");

        let query = Query::new("widgets");
        let run = SelectionRun {
            selection: select::prefilter(&index, &query, 5, scope::DEFAULT_CANDIDATES)
                .finish(Stage2::NotRequested),
            runner: None,
            stage1_candidates: 0,
        };
        let out = render_select_panel(&index, &query, &run, true, 100);
        assert!(
            out.contains("Terms carrying no signal in this corpus: none"),
            "{out}"
        );

        let groups = index.search_adrs(&query, 5);
        let grouped = render_adr_panel(&index, &query, &groups, 5, true, 100);
        assert!(
            grouped.contains("Terms carrying no signal in this corpus: none"),
            "{grouped}"
        );
    }

    const OAUTH: &str = "# Adopt RS256: Token Signing\n\nThese rules are ALWAYS ACTIVE for OAuth token issuance and token signing in `services/auth/oauth/`.\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n\n### Verify\n\n```bash\ngrep -r \"jwt.sign\" services/auth/oauth/ --include=\"*.ts\"\n```\n";
    const TERRAFORM: &str = "# Pin Terraform Providers\n\nThese rules are ALWAYS ACTIVE for Terraform configuration in `infra/terraform/`.\n\n### Rules\n\n- **R-B-001** MUST: pin providers.\n";
    const BAD: &str = "no rules section here\n";

    /// Helper: an isolated config directory, so no test touches the real cache.
    /// Returns the guards, which must outlive the test body.
    fn isolated_config(home: &TempDir) -> (EnvGuard, EnvGuard) {
        (
            EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap()),
            EnvGuard::remove("ACTUAL_CONFIG"),
        )
    }

    /// Helper: the content digest of a repository's rule files, which is the
    /// cache key.
    fn digest_of(root: &Path) -> String {
        crate::rules::read_rule_sources(root).unwrap().digest
    }

    /// Helper: a repository root whose `.actual/rules/` holds `files`.
    fn seed(files: &[(&str, &str)]) -> TempDir {
        let root = tempdir().unwrap();
        let dir = crate::rules::rules_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for (name, contents) in files {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        root
    }

    /// Helper: the two-cluster sample every rendering test uses.
    fn sample() -> TempDir {
        seed(&[
            ("cross-cutting-token-signing-e410.md", OAUTH),
            ("cross-cutting-provider-pinning-c3d4.md", TERRAFORM),
        ])
    }

    fn resolved(root: &Path) -> ResolvedIndex {
        scope::resolve(root, true).unwrap()
    }

    // ── rules index ──────────────────────────────────────────────────────

    #[test]
    fn test_index_panel_reports_counts_and_the_dead_prefix() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let out = render_index_panel(&resolved(root.path()), root.path(), 100);

        assert!(out.contains("Scope index"));
        assert!(out.contains(".actual/rules"));
        assert!(out.contains("Documents: 2"));
        assert!(out.contains("(rebuilt)"));
        // The headline diagnostic: the shared filename prefix carries nothing.
        assert!(out.contains("Terms in every document, contributing nothing:"));
        assert!(out.contains("cross"));
        assert!(out.contains("cutting"));
    }

    #[test]
    fn test_index_panel_reports_files_that_failed_to_parse() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = seed(&[("a.md", OAUTH), ("b.md", BAD)]);
        let out = render_index_panel(&resolved(root.path()), root.path(), 100);
        assert!(out.contains("1 file(s) could not be loaded"));
        assert!(out.contains("Run `actual rules ls` to see why."));
    }

    #[test]
    fn test_index_panel_for_an_empty_rule_set() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = tempdir().unwrap();
        let out = render_index_panel(&resolved(root.path()), root.path(), 80);
        assert!(out.contains("Documents: 0"));
        assert!(out.contains("No term appears in every document."));
    }

    #[test]
    fn test_index_json_carries_the_summary() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let value: serde_json::Value =
            serde_json::from_str(&render_index_json(&resolved(root.path()))).unwrap();

        assert_eq!(value["documents"], 2);
        assert_eq!(value["source"], "rebuilt");
        assert_eq!(
            value["format_version"],
            crate::rules::scope::index::INDEX_FORMAT_VERSION
        );
        assert!(value["path_globs"].as_u64().unwrap() >= 1);
        assert!(value["content_digest"].as_str().unwrap().len() > 16);
        let ubiquitous = value["ubiquitous_terms"].as_array().unwrap();
        assert!(ubiquitous.iter().any(|t| t == "cross"));
    }

    #[test]
    fn test_exec_index_renders_both_formats() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        for json in [false, true] {
            let args = RulesIndexArgs {
                path: Some(root.path().to_path_buf()),
                rebuild: true,
                clear: false,
                json,
            };
            assert!(exec_index(&args).is_ok());
        }
    }

    /// `--clear` drops every cached index, including those left by other
    /// repositories, then rebuilds this one.
    #[test]
    fn test_exec_index_clear_prunes_every_cached_index() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let other = sample();
        scope::resolve(other.path(), true).unwrap();
        let other_dir = crate::rules::rules_dir(other.path());
        let other_digest = digest_of(other.path());
        assert!(scope::cache::load(&other_dir, other.path(), &other_digest).is_some());

        let root = sample();
        let args = RulesIndexArgs {
            path: Some(root.path().to_path_buf()),
            rebuild: false,
            clear: true,
            json: true,
        };
        assert!(exec_index(&args).is_ok());

        assert!(
            scope::cache::load(&other_dir, other.path(), &other_digest).is_none(),
            "indexes from other repositories must be pruned"
        );
        let dir = crate::rules::rules_dir(root.path());
        assert!(
            scope::cache::load(&dir, root.path(), &digest_of(root.path())).is_some(),
            "this repository's index is rebuilt after the prune"
        );
    }

    // ── rules select ─────────────────────────────────────────────────────

    /// Helper: a stage-1-only run over the sample corpus, and its index.
    fn stage_one_run(
        root: &Path,
        plan: &str,
        files: Vec<String>,
    ) -> (ScopeIndex, Query, SelectionRun) {
        let index = resolved(root).index;
        let query = Query::new(plan).with_paths(files);
        let run = SelectionRun {
            selection: select::prefilter(&index, &query, 5, scope::DEFAULT_CANDIDATES)
                .finish(Stage2::NotRequested),
            runner: None,
            stage1_candidates: 0,
        };
        (index, query, run)
    }

    /// Helper: a select panel for `plan` over the sample corpus.
    fn select_panel(root: &Path, plan: &str, files: Vec<String>, explain: bool) -> String {
        let (index, query, run) = stage_one_run(root, plan, files);
        render_select_panel(&index, &query, &run, explain, 110)
    }

    #[test]
    fn test_select_panel_ranks_the_matching_cluster() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let out = select_panel(
            root.path(),
            "rotate the OAuth signing key",
            Vec::new(),
            false,
        );
        assert!(out.contains("Rule selection"));
        assert!(out.contains("cross-cutting-token-signing-e410"));
        assert!(!out.contains("cross-cutting-provider-pinning-c3d4"));
        assert!(out.contains("of 2 documents shown"));
    }

    #[test]
    fn test_select_panel_reports_no_match() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let out = select_panel(
            root.path(),
            "kubernetes ingress controller",
            Vec::new(),
            false,
        );
        assert!(out.contains("No rule document matched this plan."));
    }

    /// A path-only selection has no plan to print, and an empty `Plan:` row
    /// would read as a plan that matched nothing.
    #[test]
    fn test_select_panel_omits_the_plan_row_for_a_path_only_query() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let out = select_panel(
            root.path(),
            "",
            vec!["services/auth/oauth/token.ts".to_string()],
            false,
        );
        assert!(!out.contains("Plan:"), "{out}");
        assert!(out.contains("services/auth/oauth/token.ts"), "{out}");
        assert!(out.contains("cross-cutting-"), "{out}");
    }

    /// The no-match line names what was actually asked, so a path-only query
    /// does not report on a plan nobody gave.
    #[test]
    fn test_select_panel_reports_no_match_for_a_path_only_query() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let out = select_panel(
            root.path(),
            "",
            vec!["unrelated/tree/file.go".to_string()],
            false,
        );
        assert!(
            out.contains("No rule document matched these paths."),
            "{out}"
        );
    }

    /// Stage 2 ranks candidates against plan prose. A path-only query has
    /// none, so the runner is never resolved and the status says so — asking a
    /// model to rank on an empty plan would spend a round trip on nothing.
    #[test]
    fn test_path_only_selection_skips_stage_two() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        // Two documents sharing one glob, so the prefilter exceeds the cap and
        // stage 2 would otherwise be asked.
        let root = seed(&[
            ("cross-cutting-token-signing-e410.md", OAUTH),
            ("cross-cutting-token-expiry-a1b2.md", OAUTH),
        ]);
        let index = resolved(root.path()).index;
        let paths = vec!["services/auth/oauth/token.ts".to_string()];
        // Naming the backend keeps the plan case below hermetic: left to probe,
        // it would find a machine-local claude install and spend a real rank
        // call proving a point about which branch was taken.
        let _no_key = EnvGuard::remove("ANTHROPIC_API_KEY");
        let args = RulesSelectArgs {
            no_rank: false,
            runner: Some(crate::cli::args::RunnerChoice::AnthropicApi),
            ..select_args(root.path(), 1)
        };

        let path_only = run_selection(&index, &Query::new("").with_paths(paths.clone()), &args)
            .expect("selection succeeds");
        assert!(
            matches!(path_only.selection.stage2, Stage2::NoPlan),
            "{:?}",
            path_only.selection.stage2
        );
        assert!(path_only.runner.is_none());

        // `--no-rank` is the caller's request, so it stays `NotRequested`
        // even when the query is also path-only.
        let skipped = run_selection(
            &index,
            &Query::new("").with_paths(paths.clone()),
            &RulesSelectArgs {
                no_rank: true,
                ..select_args(root.path(), 1)
            },
        )
        .expect("selection succeeds");
        assert_eq!(skipped.selection.stage2, Stage2::NotRequested);

        // The same query with plan text does reach the runner-resolving path,
        // which is what shows the skip above came from the empty plan and not
        // from the prefilter already fitting the cap.
        let with_plan = run_selection(
            &index,
            &Query::new("rotate the signing key").with_paths(paths),
            &args,
        )
        .expect("selection succeeds");
        assert!(
            !matches!(
                with_plan.selection.stage2,
                Stage2::NoPlan | Stage2::NotRequested
            ),
            "{:?}",
            with_plan.selection.stage2
        );
    }

    /// `--explain` is the diagnosability requirement: every hit must show which
    /// signal carried it, and what the status quo would have chosen instead.
    #[test]
    fn test_select_panel_explain_shows_evidence_and_the_status_quo() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let out = select_panel(
            root.path(),
            "rotate the OAuth signing key",
            Vec::new(),
            true,
        );

        assert!(out.contains("scope"));
        assert!(out.contains("token"));
        assert!(out.contains("Terms carrying no signal in this corpus:"));
        assert!(out.contains("Filename scan would have chosen (cap 5):"));
    }

    /// The filename scan is capped at the same `--limit` as the index, so
    /// `--explain` compares the two selectors on equal budget.
    #[test]
    fn test_select_explain_caps_the_filename_scan_at_the_selection_limit() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        // Both filenames carry `cross-cutting-`; a cap of 1 must keep only one
        // of them. `token signing` keeps the index from returning no matches,
        // which would skip the explain block entirely.
        let query = Query::new("token signing cross-cutting");
        let run = SelectionRun {
            selection: select::prefilter(&index, &query, 1, scope::DEFAULT_CANDIDATES)
                .finish(Stage2::NotRequested),
            runner: None,
            stage1_candidates: 0,
        };

        let panel = render_select_panel(&index, &query, &run, true, 110);
        assert!(panel.contains("Filename scan would have chosen (cap 1):"));

        let value: serde_json::Value =
            serde_json::from_str(&render_select_json(&index, &query, &run, true)).unwrap();
        assert_eq!(value["limit"], 1);
        assert_eq!(
            value["explain"]["filename_scan"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn test_select_panel_explain_reports_an_empty_filename_scan() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        // `issuance` appears in the scope prose but in no filename.
        let out = select_panel(root.path(), "issuance", Vec::new(), true);
        assert!(out.contains("nothing — no filename segment matched"));
    }

    #[test]
    fn test_select_panel_shows_a_matched_glob_for_a_named_path() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let out = select_panel(
            root.path(),
            "change signing",
            vec!["services/auth/oauth/token.ts".to_string()],
            true,
        );
        assert!(out.contains("Paths: services/auth/oauth/token.ts"));
        assert!(out.contains("services/auth/oauth/**"));
        assert!(out.contains("exact"));
    }

    /// The `--by-adr` panel groups siblings under one heading and reports both
    /// counts, because the document count is what a brief actually spends.
    #[test]
    fn test_adr_panel_groups_documents_under_their_decision() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = seed(&[
            ("cross-cutting-token-signing-e410.md", OAUTH),
            ("cross-cutting-token-expiry-a1b2.md", OAUTH),
        ]);
        let index = resolved(root.path()).index;
        let query = Query::new("").with_paths(vec!["services/auth/oauth/token.ts".to_string()]);
        let groups = index.search_adrs(&query, 2);

        let out = render_adr_panel(&index, &query, &groups, 2, false, 110);

        assert!(out.contains("Rule selection by decision"), "{out}");
        assert!(out.contains("Adopt RS256"), "{out}");
        assert!(out.contains("cross-cutting-token-signing-e410"), "{out}");
        assert!(out.contains("cross-cutting-token-expiry-a1b2"), "{out}");
        assert!(out.contains("1 decision(s), 2 document(s) shown"), "{out}");
    }

    /// Nothing matching reports it the same way the document panel does, and
    /// names what was actually asked.
    #[test]
    fn test_adr_panel_reports_no_match() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("").with_paths(vec!["unrelated/tree/file.go".to_string()]);

        let out = render_adr_panel(&index, &query, &[], 2, false, 110);
        assert!(
            out.contains("No rule document matched these paths."),
            "{out}"
        );

        let planned = Query::new("kubernetes ingress controller");
        let out = render_adr_panel(&index, &planned, &[], 2, false, 110);
        assert!(out.contains("No rule document matched this plan."), "{out}");
        assert!(out.contains("Plan"), "{out}");
    }

    /// The JSON shape a hook will read: decisions, each with its documents,
    /// and a limit counted in decisions.
    #[test]
    fn test_adr_json_carries_decisions_and_their_documents() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = seed(&[
            ("cross-cutting-token-signing-e410.md", OAUTH),
            ("cross-cutting-token-expiry-a1b2.md", OAUTH),
        ]);
        let index = resolved(root.path()).index;
        let query = Query::new("")
            .with_paths(vec!["services/auth/oauth/token.ts".to_string()])
            .with_min_score(1.5);
        let groups = index.search_adrs(&query, 2);

        let value: serde_json::Value =
            serde_json::from_str(&render_adr_json(&index, &query, &groups, 2, false)).unwrap();

        assert_eq!(value["indexed_documents"], 2);
        assert_eq!(value["limit"], 2);
        assert_eq!(value["min_score"], 1.5);
        assert_eq!(value["decisions"][0]["title"], "Adopt RS256");
        assert_eq!(
            value["decisions"][0]["documents"].as_array().unwrap().len(),
            2
        );
        assert_eq!(value["decisions"][0]["documents"][0]["adr"], "Adopt RS256");
        assert!(value["decisions"][0]["score"].is_number());
        assert!(value.get("explain").is_none());
    }

    /// The filename scan reports a v2 decision the way the grouped search does:
    /// keyed `group:<candidate_group_id>` and carrying that id. A decision
    /// keyed on an `adr_id` or a title has no group id to report.
    #[test]
    fn test_adr_json_filename_scan_reports_the_group_id_for_grouped_decisions_only() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let v2 = "---\nversion: 2\nname: token-signing\nmetadata:\n  actual:\n    adr_id: adr-7\n    candidate_group_id: grp-7\n  scope:\n    root: .\n---\n\n# Adopt RS256: Token Signing\n\n### Rules\n\n- **R-A-001** MUST: sign with RS256.\n";
        let root = seed(&[
            ("cross-cutting-token-signing-e410.md", v2),
            ("token-expiry-a1b2.md", OAUTH),
            ("terraform-providers-c3d4.md", TERRAFORM),
        ]);
        let index = resolved(root.path()).index;
        let query = Query::new("token");
        let groups = index.search_adrs(&query, 5);

        let value: serde_json::Value =
            serde_json::from_str(&render_adr_json(&index, &query, &groups, 5, true)).unwrap();
        let scan = value["explain"]["filename_scan"].as_array().unwrap();
        let grouped = scan
            .iter()
            .find(|group| group["key"] == "group:grp-7")
            .unwrap_or_else(|| panic!("no group-keyed decision in {scan:?}"));
        assert_eq!(grouped["candidate_group_id"], "grp-7");
        let ungrouped = scan
            .iter()
            .find(|group| group["key"] != "group:grp-7")
            .unwrap_or_else(|| panic!("no ungrouped decision in {scan:?}"));
        assert!(ungrouped.get("candidate_group_id").is_none(), "{ungrouped}");
    }

    /// Grouped `--explain` keeps the per-document attribution and compares it
    /// with a filename scan regrouped under the same decision-level cap.
    #[test]
    fn test_adr_panel_and_json_explain_grouped_evidence() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = seed(&[
            ("cross-cutting-token-signing-e410.md", OAUTH),
            ("cross-cutting-token-expiry-a1b2.md", OAUTH),
        ]);
        let index = resolved(root.path()).index;
        let query = Query::new("token signing")
            .with_paths(vec!["services/auth/oauth/token.ts".to_string()]);
        let groups = index.search_adrs(&query, 2);

        let panel = render_adr_panel(&index, &query, &groups, 2, true, 110);
        assert!(panel.contains("Adopt RS256: Token Signing"), "{panel}");
        assert!(panel.contains("services/auth/oauth/**"), "{panel}");
        assert!(
            panel.contains("Filename scan grouped by decision would have chosen (cap 2 decisions)"),
            "{panel}"
        );
        assert!(panel.contains("Terms carrying no signal"), "{panel}");

        let value: serde_json::Value =
            serde_json::from_str(&render_adr_json(&index, &query, &groups, 2, true)).unwrap();
        assert!(value["explain"]["ubiquitous_terms"].is_array());
        assert_eq!(value["explain"]["filename_scan"][0]["title"], "Adopt RS256");
        assert!(value["explain"]["filename_scan"][0]["documents"]
            .as_array()
            .is_some_and(|documents| !documents.is_empty()));

        let path_only = Query::new("").with_paths(vec!["services/auth/oauth/token.ts".to_string()]);
        let path_groups = index.search_adrs(&path_only, 2);
        let panel = render_adr_panel(&index, &path_only, &path_groups, 2, true, 110);
        assert!(
            panel.contains("nothing — no filename segment matched"),
            "{panel}"
        );
    }

    /// `rules select` leaves out a rule written for a language the plan
    /// doesn't touch, as `plan-check` does, and both JSON shapes say which
    /// languages the plan got. Without the Python file, both rules match.
    #[test]
    fn test_select_leaves_out_rules_for_languages_the_plan_does_not_touch() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let doc = |slug: &str, language: &str, title: &str| {
            format!("---\nversion: 2\nname: {slug}\nmetadata:\n  actual:\n    adr_id: id-{slug}\n  scope:\n    root: .\n    languages: [{language}]\n---\n\n# {title}: Invoice Paid Column\n\nScope: applies to the invoice paid column.\n\n### Rules\n\n- **R-A-001** MUST: a rule.\n")
        };
        let root = seed(&[
            (
                "cross-cutting-invoice-migrations-5a5a.md",
                &doc("cross-cutting-invoice-migrations-5a5a", "sql", "Migrations"),
            ),
            (
                "cross-cutting-invoice-models-6b6b.md",
                &doc("cross-cutting-invoice-models-6b6b", "python", "Models"),
            ),
        ]);
        let index = resolved(root.path()).index;
        let plan = vec!["add the invoice paid column".to_string()];
        let selected = |files: Vec<String>| {
            let args = RulesSelectArgs {
                plan: plan.clone(),
                files,
                ..select_args(root.path(), 5)
            };
            let query = select_query(&args, 0.0);
            let run = run_selection(&index, &query, &args).expect("selection succeeds");
            let plain: serde_json::Value =
                serde_json::from_str(&render_select_json(&index, &query, &run, false)).unwrap();
            let groups = index.search_adrs(&query, 5);
            let by_adr: serde_json::Value =
                serde_json::from_str(&render_adr_json(&index, &query, &groups, 5, false)).unwrap();
            assert_eq!(plain["languages"], by_adr["languages"]);
            let mut slugs: Vec<String> = plain["selected"]
                .as_array()
                .unwrap()
                .iter()
                .map(|hit| hit["slug"].as_str().unwrap().to_string())
                .collect();
            slugs.sort();
            (
                slugs,
                plain["languages"].clone(),
                by_adr["decisions"].as_array().unwrap().len(),
            )
        };

        let (slugs, languages, decisions) = selected(vec!["app/invoices.py".to_string()]);
        assert_eq!(slugs, vec!["cross-cutting-invoice-models-6b6b"]);
        assert_eq!(languages["from_paths"], serde_json::json!(["python"]));
        assert_eq!(decisions, 1);

        let (slugs, _, decisions) = selected(Vec::new());
        assert_eq!(slugs.len(), 2);
        assert_eq!(decisions, 2);
    }

    #[test]
    fn test_select_json_carries_matches_and_explanation() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let (index, query, run) =
            stage_one_run(root.path(), "rotate the OAuth signing key", Vec::new());

        let value: serde_json::Value =
            serde_json::from_str(&render_select_json(&index, &query, &run, true)).unwrap();
        assert_eq!(value["indexed_documents"], 2);
        assert_eq!(value["min_score"], 0.0);
        assert_eq!(
            value["selected"][0]["slug"],
            "cross-cutting-token-signing-e410"
        );
        // Every selection carries a reason, whether or not `--explain` is on.
        assert!(!value["selected"][0]["reason"].as_str().unwrap().is_empty());
        assert_eq!(value["selected"][0]["stage"], "prefilter");
        assert_eq!(value["stage2"]["status"], "not-needed");
        assert!(value["explain"]["ubiquitous_terms"].is_array());
        assert!(value["explain"]["filename_scan"].is_array());
        // The index's own attribution is carried under `--explain`, aligned
        // with the rules that were actually selected.
        assert_eq!(
            value["explain"]["evidence"][0]["slug"],
            "cross-cutting-token-signing-e410"
        );

        // Without `--explain` the diagnostic block is absent, not empty.
        let plain: serde_json::Value =
            serde_json::from_str(&render_select_json(&index, &query, &run, false)).unwrap();
        assert!(plain.get("explain").is_none());
        assert!(plain.get("runner").is_none());
    }

    /// The degraded path, end to end through the command layer: a rank is
    /// warranted, no runner can be resolved, and the caller still gets the
    /// deterministic answer with the reason recorded rather than an error.
    /// A fake Claude backend on disk: answers the auth probe as logged in, and
    /// every other invocation with a rank verdict for `slug`.
    ///
    /// This is what lets the stage-2 command paths run end to end — the runner
    /// resolution, the runtime bridge, and the verdict application — without a
    /// model, a key or a network.
    #[cfg(unix)]
    fn fake_claude(dir: &Path, number: usize) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let envelope = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "structured_output": {
                "scores": { number.to_string(): rank::MAX_SCORE },
            },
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

    /// Stage 2 end to end through the command: a runner is resolved, the rank
    /// runs on the blocking bridge, and its verdict shapes the answer.
    #[test]
    #[cfg(unix)]
    fn test_run_selection_applies_a_rank_from_a_resolved_runner() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("rotate the OAuth signing key and pin providers");
        // The rule the ranker will affirm is the one stage 1 ranked second, so
        // a promotion is visible rather than a coincidence.
        let prefiltered = select::prefilter(&index, &query, 1, scope::DEFAULT_CANDIDATES);
        let promoted = prefiltered.candidates()[1].slug.clone();

        let bin = tempdir().unwrap();
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), 2).to_str().unwrap(),
        );

        let args = RulesSelectArgs {
            limit: 1,
            no_rank: false,
            runner: Some(crate::cli::args::RunnerChoice::ClaudeCli),
            ..select_args(root.path(), 1)
        };
        let run = run_selection(&index, &query, &args).unwrap();

        assert!(
            run.selection.stage2.is_applied(),
            "{:?}",
            run.selection.stage2
        );
        // The model comes from config, so only the backend is pinned here.
        let label = run.runner.as_deref().expect("a runner answered");
        assert!(label.starts_with("claude-cli ("), "{label}");
        assert_eq!(run.selection.selected.len(), 1);
        assert_eq!(run.selection.selected[0].slug, promoted);
        // The ranker writes only scores, so the reason is stage 1's evidence.
        assert!(!run.selection.selected[0].reason.is_empty());
    }

    /// A long stage-2 status reaches the panel across several lines. The
    /// wrapping helper has its own test; this is the row actually using it,
    /// and the row is where a truncation would hide the reason.
    #[test]
    fn test_select_panel_wraps_a_long_stage_two_status() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        // Both documents must match, or the prefilter fits the cap and the
        // status becomes `not needed` instead of the long one under test.
        let query = Query::new("rotate the OAuth signing key and pin providers");
        let long = "no runner available: claude-cli: binary not found (install: \
                    npm install -g @anthropic-ai/claude-code); anthropic-api: \
                    ANTHROPIC_API_KEY not set";
        let run = SelectionRun {
            selection: select::prefilter(&index, &query, 1, scope::DEFAULT_CANDIDATES).finish(
                Stage2::Unavailable {
                    reason: long.to_string(),
                },
            ),
            runner: None,
            stage1_candidates: 0,
        };

        let panel = render_select_panel(&index, &query, &run, false, 90);
        assert!(panel.contains("Stage 2: unavailable"));
        // The reason spans several rows, so it is reassembled before checking:
        // the property is that nothing was dropped, not where the breaks fell.
        let rejoined: String = panel
            .lines()
            .map(|l| l.trim_matches(|c| c == '│' || c == ' '))
            .collect::<Vec<_>>()
            .join(" ");
        let flattened: Vec<&str> = rejoined.split_whitespace().collect();
        for word in long.split_whitespace() {
            assert!(flattened.contains(&word), "lost `{word}` from:\n{panel}");
        }
        // And it really did wrap, rather than fitting on the one row.
        assert!(
            panel.lines().filter(|l| l.contains("ANTHROPIC_API_KEY")).count() == 1
                && !panel.contains("Stage 2: unavailable — no runner available: claude-cli: binary not found (install: npm install"),
            "{panel}"
        );
    }

    /// A case whose rank fails is scored as a prefilter result rather than
    /// aborting the run, so one timeout does not throw away the other cases.
    #[test]
    #[cfg(unix)]
    fn test_evaluate_two_stage_degrades_a_failed_case() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        // A backend that authenticates and then answers with the wrong shape,
        // so the rank fails validation rather than the transport.
        let bin = tempdir().unwrap();
        let script = bin.path().join("fake-claude.sh");
        let envelope = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "structured_output": {"nonsense": true},
        })
        .to_string();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{envelope}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _binary = EnvGuard::set("CLAUDE_BINARY", script.to_str().unwrap());

        let root = sample();
        let index = resolved(root.path()).index;
        let golden_dir = tempdir().unwrap();
        // The plan must match both documents, or the prefilter fits the cap and
        // no rank is attempted — there would be no failure to degrade from.
        let case = GoldenCase {
            plan: "rotate the OAuth signing key and pin providers".to_string(),
            ..oauth_case()
        };
        let args = RulesEvalArgs {
            limit: 1,
            rank: true,
            runner: Some(crate::cli::args::RunnerChoice::ClaudeCli),
            ..eval_args(
                root.path(),
                write_golden(&golden_dir, std::slice::from_ref(&case)),
            )
        };

        let report = evaluate_two_stage(&index, &[case], &args).expect("the run survives");
        assert_eq!(report.cases.len(), 1);
        // The prefilter's answer was scored, so the case still counts.
        assert_eq!(report.cases[0].selected.len(), 1);
    }

    /// `rules eval --rank` end to end: the ranked column is scored through the
    /// same call `rules select` makes.
    #[test]
    #[cfg(unix)]
    fn test_exec_eval_rank_scores_the_two_stage_selector() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        let case = oauth_case();
        let query = Query::new(case.plan.clone());
        let prefiltered = select::prefilter(&index, &query, 1, scope::DEFAULT_CANDIDATES);
        let promoted = prefiltered.candidates()[0].slug.clone();

        let bin = tempdir().unwrap();
        let _binary = EnvGuard::set(
            "CLAUDE_BINARY",
            fake_claude(bin.path(), 1).to_str().unwrap(),
        );

        let golden_dir = tempdir().unwrap();
        let args = RulesEvalArgs {
            limit: 1,
            rank: true,
            runner: Some(crate::cli::args::RunnerChoice::ClaudeCli),
            ..eval_args(root.path(), write_golden(&golden_dir, &[case]))
        };
        let comparison = {
            let cases = load_golden_set(&args.golden).unwrap();
            let mut c = run_evaluation(
                &index,
                &cases,
                args.limit,
                args.min_score,
                &Weights::default(),
            );
            c.two_stage = Some(evaluate_two_stage(&index, &cases, &args).unwrap());
            c
        };

        let two_stage = comparison.two_stage.as_ref().expect("scored");
        assert_eq!(two_stage.selector, "two-stage");
        assert_eq!(two_stage.cases.len(), 1);
        assert_eq!(two_stage.cases[0].selected, vec![promoted]);
        // The panel gains a third line when the column is present.
        let panel = render_eval_panel(&comparison, 110);
        assert!(panel.contains("two-stage"), "{panel}");

        assert!(exec_eval(&args).is_ok());
    }

    /// A runner that cannot be resolved is an error for `--rank`, unlike for
    /// `rules select`: silently scoring the prefilter would report a number for
    /// something that never ran.
    #[test]
    fn test_exec_eval_rank_fails_when_no_runner_resolves() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _no_key = EnvGuard::remove("ANTHROPIC_API_KEY");

        let root = sample();
        let golden_dir = tempdir().unwrap();
        let args = RulesEvalArgs {
            rank: true,
            runner: Some(crate::cli::args::RunnerChoice::AnthropicApi),
            ..eval_args(root.path(), write_golden(&golden_dir, &[oauth_case()]))
        };
        let err = exec_eval(&args).unwrap_err();
        assert!(err.to_string().contains("ANTHROPIC_API_KEY"), "{err}");
    }

    #[test]
    fn test_run_selection_degrades_when_no_runner_can_be_resolved() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        // Naming the backend explicitly keeps the test hermetic: the Anthropic
        // probe reads an environment variable and nothing else, so no
        // subprocess is spawned and no machine-local install is consulted.
        let _no_key = EnvGuard::remove("ANTHROPIC_API_KEY");

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("rotate the OAuth signing key and pin providers");
        let args = RulesSelectArgs {
            limit: 1,
            no_rank: false,
            runner: Some(crate::cli::args::RunnerChoice::AnthropicApi),
            ..select_args(root.path(), 1)
        };

        let run = run_selection(&index, &query, &args).unwrap();
        #[rustfmt::skip]
        let Stage2::Unavailable { ref reason } = run.selection.stage2 else { unreachable!("expected an unavailable runner") };
        assert!(reason.contains("ANTHROPIC_API_KEY"));
        assert!(run.runner.is_none());
        assert_eq!(run.selection.selected.len(), 1);
        assert!(!run.selection.selected[0].reason.is_empty());
    }

    /// `--no-rank` must not reach for a runner at all, even when the prefilter
    /// leaves a surplus.
    #[test]
    fn test_run_selection_honours_no_rank() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("rotate the OAuth signing key and pin providers");
        let run = run_selection(&index, &query, &select_args(root.path(), 1)).unwrap();
        assert_eq!(run.selection.stage2, Stage2::NotRequested);
        assert!(run.runner.is_none());
    }

    // The pre-cap stage-1 count is the same fact across every degraded stage-2
    // status, so the four tests below share one shape: a run whose prefilter
    // finds two candidates while the cap keeps one. `stage1_candidates` must
    // report the two the prefilter found, never the one the cap kept -- the
    // capped `selected` length is a wrong substitute (it would read `1`). Only
    // `needs_rank()` runs reach these statuses; a run that already fits the cap
    // is rewritten to `NotNeeded` by `finish`, so each case really does exercise
    // candidates-greater-than-limit.

    /// `--no-rank` (`Stage2::NotRequested`): the surplus is not ranked, but it
    /// was still found.
    #[test]
    fn test_stage1_candidates_is_pre_cap_when_rank_not_requested() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        // Both documents match, so stage 1 finds two candidates and the cap of
        // one leaves a surplus to rank -- the gap the count must not collapse.
        let query = Query::new("rotate the OAuth signing key and pin providers");
        let run = run_selection(&index, &query, &select_args(root.path(), 1)).unwrap();

        assert_eq!(run.selection.stage2, Stage2::NotRequested);
        assert_eq!(run.stage1_candidates, 2);
        assert_eq!(run.selection.selected.len(), 1);
    }

    /// A path-only query (`Stage2::NoPlan`): no prose to rank against, but the
    /// paths still matched two documents.
    #[test]
    fn test_stage1_candidates_is_pre_cap_with_no_plan() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        // Empty plan, but one path into each cluster, so both documents match
        // and the surplus survives to be counted.
        let query = Query::new("").with_paths([
            "services/auth/oauth/token.ts".to_string(),
            "infra/terraform/main.tf".to_string(),
        ]);
        let args = RulesSelectArgs {
            no_rank: false,
            ..select_args(root.path(), 1)
        };
        let run = run_selection(&index, &query, &args).unwrap();

        assert_eq!(run.selection.stage2, Stage2::NoPlan);
        assert_eq!(run.stage1_candidates, 2);
        assert_eq!(run.selection.selected.len(), 1);
    }

    /// No runner resolves (`Stage2::Unavailable`): the rank never ran, so the
    /// only honest candidate count is the prefilter's.
    #[test]
    fn test_stage1_candidates_is_pre_cap_when_runner_unavailable() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        // The Anthropic probe reads only an env var, so no subprocess is spawned.
        let _no_key = EnvGuard::remove("ANTHROPIC_API_KEY");

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("rotate the OAuth signing key and pin providers");
        let args = RulesSelectArgs {
            limit: 1,
            no_rank: false,
            runner: Some(crate::cli::args::RunnerChoice::AnthropicApi),
            ..select_args(root.path(), 1)
        };
        let run = run_selection(&index, &query, &args).unwrap();

        assert!(
            matches!(run.selection.stage2, Stage2::Unavailable { .. }),
            "{:?}",
            run.selection.stage2
        );
        assert_eq!(run.stage1_candidates, 2);
        assert_eq!(run.selection.selected.len(), 1);
    }

    /// The runner resolves but its answer fails validation (`Stage2::Failed`):
    /// the prefilter count is still the true stage-1 total.
    #[test]
    #[cfg(unix)]
    fn test_stage1_candidates_is_pre_cap_when_runner_fails() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        // Authenticates, then answers with the wrong shape, so the rank fails
        // validation rather than the transport -- a `Failed`, not `Unavailable`.
        let bin = tempdir().unwrap();
        let script = bin.path().join("fake-claude.sh");
        let envelope = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "structured_output": {"nonsense": true},
        })
        .to_string();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then printf '%s' '{{\"loggedIn\":true}}'; exit 0; fi\nprintf '%s' '{envelope}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _binary = EnvGuard::set("CLAUDE_BINARY", script.to_str().unwrap());

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("rotate the OAuth signing key and pin providers");
        let args = RulesSelectArgs {
            limit: 1,
            no_rank: false,
            runner: Some(crate::cli::args::RunnerChoice::ClaudeCli),
            ..select_args(root.path(), 1)
        };
        let run = run_selection(&index, &query, &args).unwrap();

        assert!(
            matches!(run.selection.stage2, Stage2::Failed { .. }),
            "{:?}",
            run.selection.stage2
        );
        assert_eq!(run.stage1_candidates, 2);
        assert_eq!(run.selection.selected.len(), 1);
    }

    /// A ranked selection prints the verdict and the ranker's own reason.
    /// A long stage-2 reason wraps rather than being truncated. It carries the
    /// only explanation of why the answer is degraded, so losing its tail to an
    /// ellipsis would defeat the point of writing it.
    #[test]
    fn test_stage2_rows_wrap_a_long_reason_instead_of_dropping_it() {
        let summary = Stage2::Unavailable {
            reason: "no runner available: openai-api: OPENAI_API_KEY not set.                      `runner: openai-api` in the config pins stage 2 to that backend,                      so no other was tried."
                .to_string(),
        }
        .summary();

        let (headline, rest) = stage2_rows(&summary, 80);
        assert!(!rest.is_empty(), "a long reason should wrap");
        assert!(headline.len() <= 80 - 4 - STAGE2_INDENT.len());
        for line in &rest {
            assert!(line.len() <= 80 - 4 - STAGE2_INDENT.len(), "{line}");
        }
        // Nothing is lost: every word of the reason survives the split.
        let rejoined = std::iter::once(headline)
            .chain(rest)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            rejoined.split_whitespace().collect::<Vec<_>>(),
            summary.split_whitespace().collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_stage2_rows_leave_a_short_status_on_one_line() {
        let (headline, rest) = stage2_rows(&Stage2::NotRequested.summary(), 80);
        assert_eq!(headline, "not requested");
        assert!(rest.is_empty());
    }

    #[test]
    fn test_select_panel_shows_the_verdict_and_the_stage_one_reason() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("rotate the OAuth signing key and pin providers");
        let prefiltered = select::prefilter(&index, &query, 1, scope::DEFAULT_CANDIDATES);
        let slug = prefiltered.candidates()[1].slug.clone();
        let verdicts = rank::parse_verdicts(
            &serde_json::json!({"scores": {"2": rank::MAX_SCORE}}),
            &prefiltered.candidates(),
        )
        .unwrap();

        let stage1_candidates = prefiltered.len();
        let run = SelectionRun {
            selection: prefiltered.apply(&verdicts),
            runner: Some("anthropic-api (claude-sonnet-4-6)".to_string()),
            stage1_candidates,
        };
        let out = render_select_panel(&index, &query, &run, false, 110);
        assert!(out.contains("governs"));
        // The promoted rule's reason line is the index's evidence for it.
        let reason = &run.selection.selected[0].reason;
        assert!(reason.contains(" match on "), "{reason}");
        assert!(out.contains(reason.as_str()), "{out}");
        assert!(out.contains("Runner: anthropic-api (claude-sonnet-4-6)"));
        assert!(out.contains("1 governs"));

        // The evidence under `--explain` follows the promoted rule, not the
        // rank it originally had.
        let explained = render_select_panel(&index, &query, &run, true, 110);
        assert!(explained.contains(&slug));
    }

    #[test]
    fn test_exec_select_renders_both_formats() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        for (json, explain) in [(false, false), (false, true), (true, true)] {
            let args = RulesSelectArgs {
                files: vec!["services/auth/oauth/token.ts".to_string()],
                explain,
                json,
                rebuild: true,
                ..select_args(root.path(), 5)
            };
            assert!(exec_select(&args).is_ok());
        }
    }

    #[test]
    fn test_exec_select_refuses_a_blank_plan_without_a_file() {
        let root = sample();
        for plan in [vec![String::new()], vec!["  ".to_string()]] {
            let args = RulesSelectArgs {
                plan,
                ..select_args(root.path(), 5)
            };
            let err = exec_select(&args).unwrap_err();
            assert!(matches!(err, ActualError::InvalidArgument(_)), "{err:?}");
        }
    }

    #[test]
    fn test_exec_select_accepts_a_blank_plan_beside_a_file() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let args = RulesSelectArgs {
            plan: vec![String::new()],
            files: vec!["services/auth/oauth/token.ts".to_string()],
            ..select_args(root.path(), 5)
        };
        assert!(exec_select(&args).is_ok());
    }

    /// Precedence: the flag wins, the config key answers when the flag is
    /// absent, and no floor is the default. The corpus decides what a useful
    /// floor is, so it has to be settable without passing a flag every call.
    #[test]
    fn test_min_score_prefers_the_flag_then_the_config() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = sample();

        assert_eq!(
            min_score(&select_args(root.path(), 5), root.path()).unwrap(),
            0.0
        );

        let mut cfg = crate::config::paths::load().unwrap_or_default();
        cfg.rules_min_score = Some(1.5);
        crate::config::paths::save(&cfg).unwrap();

        assert_eq!(
            min_score(&select_args(root.path(), 5), root.path()).unwrap(),
            1.5
        );
        assert_eq!(
            min_score(
                &RulesSelectArgs {
                    min_score: Some(2.25),
                    ..select_args(root.path(), 5)
                },
                root.path()
            )
            .unwrap(),
            2.25
        );
    }

    /// The repository's own floor beats the user-wide one, and another
    /// repository's floor does not leak across.
    #[test]
    fn test_min_score_prefers_the_repo_floor_over_the_user_wide_one() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = sample();
        let other = sample();

        let mut cfg = crate::config::paths::load().unwrap_or_default();
        cfg.rules_min_score = Some(1.5);
        let key = crate::cli::commands::sync::compute_repo_key(root.path());
        crate::config::rules_floor::set_floor(&mut cfg, &key, 0.5).unwrap();
        crate::config::paths::save(&cfg).unwrap();

        assert_eq!(
            min_score(&select_args(root.path(), 5), root.path()).unwrap(),
            0.5
        );
        assert_eq!(
            min_score(&select_args(other.path(), 5), other.path()).unwrap(),
            1.5
        );
    }

    /// Config is user-edited YAML and bypasses clap's value parser. Reject an
    /// invalid persisted floor rather than letting `NaN` silently empty every
    /// selection.
    #[test]
    fn test_min_score_rejects_an_invalid_configured_value() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let root = sample();

        let mut cfg = crate::config::paths::load().unwrap_or_default();
        cfg.rules_min_score = Some(f64::NAN);
        crate::config::paths::save(&cfg).unwrap();

        let error = min_score(&select_args(root.path(), 5), root.path()).unwrap_err();
        assert!(error.to_string().contains("non-negative finite"), "{error}");
    }

    /// A floor in force is printed, so an empty selection is attributable to
    /// it rather than looking like an index that found nothing.
    #[test]
    fn test_select_panel_reports_an_active_floor() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("rotate the OAuth signing key").with_min_score(1.5);
        let run = SelectionRun {
            selection: select::prefilter(&index, &query, 5, scope::DEFAULT_CANDIDATES)
                .finish(Stage2::NotRequested),
            runner: None,
            stage1_candidates: 0,
        };

        let out = render_select_panel(&index, &query, &run, false, 110);
        assert!(out.contains("Minimum score"), "{out}");
        assert!(out.contains("1.50"), "{out}");
        let json: serde_json::Value =
            serde_json::from_str(&render_select_json(&index, &query, &run, false)).unwrap();
        assert_eq!(json["min_score"], 1.5);

        // No floor, no row: the common case stays uncluttered.
        let plain = Query::new("rotate the OAuth signing key");
        let run = SelectionRun {
            selection: select::prefilter(&index, &plain, 5, scope::DEFAULT_CANDIDATES)
                .finish(Stage2::NotRequested),
            runner: None,
            stage1_candidates: 0,
        };
        assert!(
            !render_select_panel(&index, &plain, &run, false, 110).contains("Minimum score"),
            "an inactive floor must not be advertised"
        );
    }

    /// The grouped panel reports the floor the same way.
    #[test]
    fn test_adr_panel_reports_an_active_floor() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let index = resolved(root.path()).index;
        let query = Query::new("")
            .with_paths(vec!["services/auth/oauth/token.ts".to_string()])
            .with_min_score(1.5);
        let groups = index.search_adrs(&query, 2);

        let out = render_adr_panel(&index, &query, &groups, 2, false, 110);
        assert!(out.contains("Minimum score"), "{out}");
    }

    /// `--by-adr` takes its own path out of `exec_select`, in both renderings.
    #[test]
    fn test_exec_select_renders_both_formats_by_adr() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        for json in [false, true] {
            let args = RulesSelectArgs {
                files: vec!["services/auth/oauth/token.ts".to_string()],
                by_adr: true,
                json,
                rebuild: true,
                ..select_args(root.path(), 2)
            };
            assert!(exec_select(&args).is_ok());
        }
    }

    // ── rules eval ───────────────────────────────────────────────────────

    /// Helper: `rules select` arguments with stage 2 off, so a test that is
    /// about rendering never reaches for a runner.
    fn select_args(root: &Path, limit: usize) -> RulesSelectArgs {
        RulesSelectArgs {
            min_score: None,
            by_adr: false,
            plan: vec![
                "rotate".to_string(),
                "signing".to_string(),
                "keys".to_string(),
            ],
            repo: Some(root.to_path_buf()),
            files: Vec::new(),
            limit,
            candidates: scope::DEFAULT_CANDIDATES,
            no_rank: true,
            runner: None,
            model: None,
            explain: false,
            json: false,
            rebuild: true,
        }
    }

    /// Helper: `rules eval` arguments with the ranked column off.
    fn eval_args(root: &Path, golden: PathBuf) -> RulesEvalArgs {
        RulesEvalArgs {
            min_score: 0.0,
            golden,
            repo: Some(root.to_path_buf()),
            limit: 5,
            ablate: Vec::new(),
            rank: false,
            candidates: scope::DEFAULT_CANDIDATES,
            runner: None,
            model: None,
            json: false,
            rebuild: false,
        }
    }

    /// Helper: a golden set written to a temp file, and its path.
    fn write_golden(dir: &TempDir, cases: &[GoldenCase]) -> PathBuf {
        let path = dir.path().join("golden.json");
        std::fs::write(&path, serde_json::to_string(cases).unwrap()).unwrap();
        path
    }

    fn oauth_case() -> GoldenCase {
        GoldenCase {
            name: "oauth".to_string(),
            plan: "rotate the OAuth signing key and shorten token lifetime".to_string(),
            paths: Vec::new(),
            expected: vec!["cross-cutting-token-signing-e410".to_string()],
        }
    }

    #[test]
    fn test_run_evaluation_scores_both_selectors_at_the_same_cap() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let comparison = run_evaluation(
            &resolved(root.path()).index,
            &[oauth_case()],
            2,
            0.0,
            &Weights::default(),
        );
        assert_eq!(comparison.cases, 1);
        assert_eq!(comparison.limit, 2);
        assert_eq!(comparison.min_score, 0.0);
        assert_eq!(comparison.scope_index.cases.len(), 1);
        assert_eq!(comparison.filename_scan.cases.len(), 1);
        assert_eq!(comparison.scope_index.micro.true_positives, 1);
    }

    #[test]
    fn test_eval_panel_states_the_comparison_and_lists_misses() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let mut miss = oauth_case();
        miss.name = "impossible".to_string();
        miss.plan = "kubernetes ingress controller".to_string();

        let comparison = run_evaluation(
            &resolved(root.path()).index,
            &[oauth_case(), miss],
            2,
            0.0,
            &Weights::default(),
        );
        let out = render_eval_panel(&comparison, 110);
        assert!(out.contains("Scope index evaluation"));
        assert!(out.contains("Cases: 2"));
        assert!(out.contains("scope-index"));
        assert!(out.contains("filename-scan"));
        assert!(out.contains("Plans that retrieved no expected rule:"));
        assert!(out.contains("impossible"));
    }

    #[test]
    fn test_eval_panel_names_the_signals_switched_off() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let weights = Weights::default()
            .without(Field::Scope)
            .without(Field::Title);
        let comparison = run_evaluation(
            &resolved(root.path()).index,
            &[oauth_case()],
            2,
            0.0,
            &weights,
        );
        let out = render_eval_panel(&comparison, 110);
        assert!(out.contains("Signals switched off: scope, title"));
    }

    /// Evaluation output records the floor that shaped its metrics, in both
    /// human and machine-readable forms.
    #[test]
    fn test_eval_output_reports_an_active_floor() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let comparison = run_evaluation(
            &resolved(root.path()).index,
            &[oauth_case()],
            2,
            1.5,
            &Weights::default(),
        );

        let panel = render_eval_panel(&comparison, 110);
        assert!(panel.contains("Minimum score: 1.50"), "{panel}");
        let json: serde_json::Value =
            serde_json::from_str(&to_json(&comparison)).expect("comparison JSON");
        assert_eq!(json["min_score"], 1.5);
    }

    #[test]
    fn test_ablated_weights_zeroes_named_signals() {
        let weights = ablated_weights(&["path".to_string(), "SLUG".to_string()]).unwrap();
        assert_eq!(weights.get(Field::Path), 0.0);
        assert_eq!(weights.get(Field::Slug), 0.0);
        assert_eq!(
            weights.get(Field::Scope),
            Weights::default().get(Field::Scope)
        );
        assert_eq!(ablated_weights(&[]).unwrap(), Weights::default());
    }

    /// An unknown signal name is an error, not a silent no-op: an ablation that
    /// measured nothing would be reported as a result.
    #[test]
    fn test_ablated_weights_rejects_an_unknown_signal() {
        let err = ablated_weights(&["nonsense".to_string()]).unwrap_err();
        assert!(matches!(err, ActualError::InvalidArgument(_)), "{err:?}");
        assert!(err.to_string().contains("unknown signal `nonsense`"));
        assert!(err.to_string().contains("path-terms"));
    }

    #[test]
    fn test_load_golden_set_reads_cases() {
        let dir = tempdir().unwrap();
        let path = write_golden(&dir, &[oauth_case()]);
        let cases = load_golden_set(&path).unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].name, "oauth");
    }

    #[test]
    fn test_load_golden_set_names_the_file_it_could_not_read_or_parse() {
        let missing = load_golden_set(Path::new("/no/such/golden.json")).unwrap_err();
        assert!(
            matches!(missing, ActualError::InvalidArgument(_)),
            "{missing:?}"
        );
        assert!(missing.to_string().contains("failed to read golden set"));
        assert!(missing.to_string().contains("golden.json"));

        let dir = tempdir().unwrap();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, "{ not json").unwrap();
        let broken = load_golden_set(&path).unwrap_err();
        assert!(broken.to_string().contains("failed to parse golden set"));
        assert!(broken.to_string().contains("broken.json"));
    }

    #[test]
    fn test_exec_eval_renders_both_formats() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let golden_dir = tempdir().unwrap();
        let golden = write_golden(&golden_dir, &[oauth_case()]);

        for json in [false, true] {
            let args = RulesEvalArgs {
                ablate: vec!["slug".to_string()],
                json,
                ..eval_args(root.path(), golden.clone())
            };
            assert!(exec_eval(&args).is_ok());
        }
    }

    #[test]
    fn test_exec_eval_rejects_an_unknown_ablation() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let golden_dir = tempdir().unwrap();
        let golden = write_golden(&golden_dir, &[oauth_case()]);

        let args = RulesEvalArgs {
            ablate: vec!["nope".to_string()],
            ..eval_args(root.path(), golden)
        };
        assert!(exec_eval(&args).is_err());
    }

    /// `--rebuild` skips a still-valid cache, so a measurement cannot silently
    /// score against stale signal data.
    #[test]
    fn test_exec_eval_rebuild_ignores_a_cached_index() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);

        let root = sample();
        let first = scope::resolve(root.path(), true).unwrap();
        assert_eq!(first.index.len(), 2);

        let dir = crate::rules::rules_dir(root.path());
        let mut tampered = first.index.clone();
        tampered.documents.clear();
        tampered.document_frequency.clear();
        scope::cache::store(&dir, root.path(), &tampered);
        assert!(
            scope::cache::load(&dir, root.path(), &tampered.content_digest)
                .unwrap()
                .is_empty()
        );

        let golden_dir = tempdir().unwrap();
        let args = RulesEvalArgs {
            json: true,
            rebuild: true,
            ..eval_args(root.path(), write_golden(&golden_dir, &[oauth_case()]))
        };
        assert!(exec_eval(&args).is_ok());

        let rebuilt = scope::cache::load(&dir, root.path(), &digest_of(root.path())).unwrap();
        assert_eq!(rebuilt.len(), 2);
    }

    // ── shared helpers ───────────────────────────────────────────────────

    #[test]
    fn test_truncate_counts_characters_not_bytes() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdef", 4), "abc…");
        // A multi-byte plan must not panic on a byte-boundary slice.
        assert_eq!(truncate("ααααα", 3), "αα…");
        assert_eq!(truncate("", 0), "");
    }

    // ── slug collisions and adr_id/root in the output ────────────────────

    #[test]
    fn test_filename_scan_over_a_shared_stem_reports_both_without_panicking() {
        let groups = adr_filename_scan(&crate::testutil::colliding_index(), "same stem", 5);
        let keys: Vec<&str> = groups.iter().map(|g| g.key.as_str()).collect();
        assert_eq!(keys, vec!["group:grp-one", "group:grp-two"]);
    }

    #[test]
    fn test_evidence_follows_the_selected_path_when_stems_collide() {
        let index = crate::testutil::colliding_index();
        let query = Query::new("").with_paths(["packages/two/src/x.ts".to_string()]);
        let run = SelectionRun {
            selection: select::prefilter(&index, &query, 5, scope::DEFAULT_CANDIDATES)
                .finish(Stage2::NotRequested),
            runner: None,
            stage1_candidates: 0,
        };
        let evidence = index_evidence(&index, &query, &run.selection);
        assert_eq!(evidence.len(), run.selection.selected.len());
        assert_eq!(
            evidence[0].relative_path,
            run.selection.selected[0].relative_path
        );
        assert_eq!(evidence[0].adr_id.as_deref(), Some("two"));
    }

    #[test]
    fn test_evidence_for_a_rule_the_search_did_not_return_is_empty_not_a_panic() {
        let index = crate::testutil::colliding_index();
        let query = Query::new("").with_paths(["packages/two/src/x.ts".to_string()]);
        let mut selection = select::prefilter(&index, &query, 5, scope::DEFAULT_CANDIDATES)
            .finish(Stage2::NotRequested);
        selection.selected[0].relative_path = "gone.md".to_string();
        let evidence = index_evidence(&index, &query, &selection);
        assert_eq!(evidence[0].relative_path, "gone.md");
        assert!(evidence[0].contributions.is_empty());
    }

    #[test]
    fn test_select_json_adds_adr_id_and_root_and_keeps_the_existing_fields() {
        let index = crate::testutil::colliding_index();
        let query = Query::new("").with_paths(["packages/two/src/x.ts".to_string()]);
        let run = SelectionRun {
            selection: select::prefilter(&index, &query, 5, scope::DEFAULT_CANDIDATES)
                .finish(Stage2::NotRequested),
            runner: None,
            stage1_candidates: 0,
        };
        let value: serde_json::Value =
            serde_json::from_str(&render_select_json(&index, &query, &run, false)).unwrap();
        let rule = &value["selected"][0];
        assert_eq!(rule["adr_id"], "two");
        assert_eq!(rule["candidate_group_id"], "grp-two");
        assert_eq!(rule["root"], "packages/two");
        for key in ["slug", "relative_path", "title", "score", "stage", "reason"] {
            assert!(rule.get(key).is_some(), "{key}");
        }
    }

    /// Telemetry off in debug mode: the scope event is built and logged as
    /// not sent, nothing is handed to the spool, and no telemetry id is
    /// written.
    #[cfg(feature = "telemetry")]
    #[test]
    fn test_emit_scope_telemetry_in_debug_mode_with_telemetry_off_logs_the_event() {
        use crate::telemetry::debug::{self, tests::logged};
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _guards = isolated_config(&home);
        let _no_tel = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");
        let _debug = EnvGuard::set(debug::ENV, "1");
        let _id = EnvGuard::set(debug::ID_ENV, "scope-off");

        let root = seed(&[("cross-cutting-token-signing-e410.md", OAUTH)]);
        let resolved_index = resolved(root.path());
        let run = run_selection(
            &resolved_index.index,
            &Query::new("rotate the signing key"),
            &select_args(root.path(), 1),
        )
        .expect("selection succeeds");

        let events = with_captured_scope_events(|| {
            emit_scope_telemetry(root.path(), &resolved_index, &run, 1.0)
        });

        assert!(events.is_empty());
        assert!(!home.path().join("telemetry-id").exists());
        let lines = logged("scope-off");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["stage"], "not_sent");
        assert_eq!(lines[0]["event"]["event"], "plan_governance_scope_select");
    }
}
