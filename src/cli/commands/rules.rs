//! `actual rules` — inspect the rule documents under `.actual/rules/`.
//!
//! # Design
//!
//! This is a reporting surface, not a gate: `rules ls` exits 0 even when some
//! files failed to parse, and prints those failures. Deciding that a
//! governance run should *fail* on an unparseable rule file is a separate
//! decision, made where governance is enforced rather than where it is listed.
//!
//! Rendering is split into pure functions taking the report and a width, the
//! way [`crate::cli::commands::runners`] does, so the output can be asserted on
//! without a terminal.

use std::path::Path;

use serde::Serialize;

use crate::adr::pair::rule_spelling;
use crate::cli::args::{RulesAction, RulesArgs, RulesLsArgs};
use crate::cli::ui::panel::Panel;
use crate::cli::ui::term_size;
use crate::error::ActualError;
use crate::rules::{
    load_rule_set, Rule, RuleDocument, RuleIssue, RuleLevel, RuleSetLoadReport, VerifyBlock,
};

pub fn exec(args: &RulesArgs) -> Result<(), ActualError> {
    use crate::cli::commands::{rules_brief, rules_scope};
    match &args.action {
        RulesAction::Ls(ls) => exec_ls(ls),
        RulesAction::Index(index) => rules_scope::exec_index(index),
        RulesAction::Select(select) => rules_scope::exec_select(select),
        RulesAction::Eval(eval) => rules_scope::exec_eval(eval),
        RulesAction::Brief(brief) => rules_brief::exec(brief),
        RulesAction::ReportUse(report) => super::adr_report::exec(report),
    }
}

fn exec_ls(args: &RulesLsArgs) -> Result<(), ActualError> {
    let root = args
        .path
        .clone()
        .unwrap_or_else(crate::cli::commands::sync::resolve_cwd);
    let report = load_rule_set(&root)?;

    if args.json {
        println!("{}", render_json(&report, &root));
    } else {
        println!("{}", render_panel(&report, term_size::terminal_width()));
    }
    Ok(())
}

/// `MUST 7 · MUST NOT 2 · MAY 1`, listing only the levels the document uses so
/// a mostly-MUST corpus does not print four zeroes on every row.
fn level_histogram(doc: &RuleDocument) -> String {
    const ORDER: &[RuleLevel] = &[
        RuleLevel::Must,
        RuleLevel::MustNot,
        RuleLevel::Should,
        RuleLevel::ShouldNot,
        RuleLevel::May,
    ];
    ORDER
        .iter()
        .filter_map(|level| {
            let count = doc.rules.iter().filter(|rule| rule.level == *level).count();
            (count > 0).then(|| format!("{} {count}", rule_spelling(*level)))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// `1 document` / `2 documents`. Zero uses the plural, like English counts.
fn counted(n: usize, singular: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {singular}s")
    }
}

fn render_panel(report: &RuleSetLoadReport, width: usize) -> String {
    let mut panel = Panel::titled("Rules");
    panel = panel.line(&report.rules_dir.display().to_string());

    if report.is_empty() {
        panel = panel.separator().line("No rule documents found.");
        return panel.render(width);
    }

    if !report.documents.is_empty() {
        panel = panel.separator();
        for doc in &report.documents {
            let name = doc.slug().unwrap_or("<unnamed>");
            let mut detail = level_histogram(doc);
            if !doc.is_active() {
                let status = doc.meta.as_ref().and_then(|m| m.status.as_deref());
                detail.push_str(&format!(
                    " ({}, not enforced)",
                    status.unwrap_or_default().trim()
                ));
            }
            panel = panel.kv(name, &detail);
        }
    }

    if report.warning_count() > 0 {
        panel = panel.separator().line("Warnings:");
        for doc in &report.documents {
            let name = doc.slug().unwrap_or("<unnamed>");
            for warning in &doc.warnings {
                panel = panel.line(&format!("  {name}: {warning}"));
            }
        }
    }

    if !report.errors.is_empty() {
        panel = panel.separator().line("Failed to parse:");
        for error in &report.errors {
            panel = panel.line(&format!("  {error}"));
        }
    }

    let inactive = report.documents.iter().filter(|d| !d.is_active()).count();
    let mut summary = format!(
        "{} · {} · {} · {}",
        counted(report.documents.len(), "document"),
        counted(report.rule_count(), "rule"),
        counted(report.warning_count(), "warning"),
        counted(report.errors.len(), "error"),
    );
    if inactive > 0 {
        summary.push_str(&format!(" · {inactive} not enforced"));
    }
    panel = panel.separator().line(&summary);
    panel.render(width)
}

/// Serializable view of a load report.
///
/// Neither [`RuleSetLoadReport`] nor [`RuleDocument`] is serialized straight to
/// the wire. Both carry the absolute on-disk path a document was read from, so
/// serializing them directly makes `--json` differ between machines for an
/// identical rule set. The shape is declared here instead, where it is a
/// user-facing contract rather than an accident of the data model.
///
/// `rules_dir` is the one deliberately machine-specific field: it records which
/// checkout was scanned, and is the anchor every relative path below resolves
/// against. Dropping it would make the relative paths uninterpretable.
#[derive(Serialize)]
struct JsonReport<'a> {
    rules_dir: String,
    summary: JsonSummary,
    documents: Vec<JsonDocument<'a>>,
    errors: Vec<JsonError<'a>>,
}

#[derive(Serialize)]
struct JsonSummary {
    documents: usize,
    rules: usize,
    warnings: usize,
    errors: usize,
}

/// One parsed document.
///
/// `path` is relative to the scanned root, so an identical rule set serializes
/// identically wherever it is checked out. `slug` is the stable identity the
/// scope index keys on, which the document type computes rather than storing
/// as a field of its own.
#[derive(Serialize)]
struct JsonDocument<'a> {
    path: String,
    slug: Option<&'a str>,
    title: Option<&'a str>,
    /// The stable decision id from a v2 header; omitted for a v1 document.
    #[serde(skip_serializing_if = "Option::is_none")]
    adr_id: Option<&'a str>,
    /// The decision's `metadata.actual.status`; omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    /// The decision this policy belongs to, from a v2 header; omitted for v1.
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate_group_id: Option<&'a str>,
    /// The root a v2 document's declared paths are relative to, normalized, as
    /// `rules select` shows it; omitted for a v1 document and for a v2 one that
    /// declares no paths.
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    scope: Option<&'a str>,
    rules: &'a [Rule],
    verify: &'a [VerifyBlock],
    accept_when: &'a [String],
    enforcement: Option<&'a str>,
    warnings: &'a [RuleIssue],
}

#[derive(Serialize)]
struct JsonError<'a> {
    path: String,
    issue: &'a RuleIssue,
}

/// `path` expressed relative to `root`.
///
/// Falls back to the full path when `path` lies outside the scanned root. That
/// cannot happen for a document discovered under `root`, but an unstable path
/// is a better outcome than a panic if it ever does.
fn relative_to(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn render_json(report: &RuleSetLoadReport, root: &Path) -> String {
    let payload = JsonReport {
        rules_dir: report.rules_dir.display().to_string(),
        summary: JsonSummary {
            documents: report.documents.len(),
            rules: report.rule_count(),
            warnings: report.warning_count(),
            errors: report.errors.len(),
        },
        documents: report
            .documents
            .iter()
            .map(|doc| JsonDocument {
                path: relative_to(root, &doc.source_path),
                slug: doc.slug(),
                title: doc.title.as_deref(),
                adr_id: doc
                    .meta
                    .as_ref()
                    .and_then(|m| m.adr_id.as_deref())
                    .filter(|id| !id.trim().is_empty()),
                candidate_group_id: doc
                    .meta
                    .as_ref()
                    .and_then(|m| m.candidate_group_id.as_deref())
                    .filter(|id| !id.trim().is_empty()),
                status: doc.meta.as_ref().and_then(|m| m.status.as_deref()),
                root: crate::rules::scope::signals::declared_root(doc),
                scope: doc.scope.as_deref(),
                rules: &doc.rules,
                verify: &doc.verify,
                accept_when: &doc.accept_when,
                enforcement: doc.enforcement.as_deref(),
                warnings: &doc.warnings,
            })
            .collect(),
        errors: report
            .errors
            .iter()
            .map(|error| JsonError {
                path: relative_to(root, &error.path),
                issue: &error.issue,
            })
            .collect(),
    };
    serde_json::to_string_pretty(&payload)
        .expect("rule report is serializable — this is a programmer error")
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::{tempdir, TempDir};

    const DOC: &str = "# Alpha\n\nScope.\n\n### Rules\n\n- **R-A-001** MUST: a\n- **R-A-002** MAY: b\n- **R-A-003** EXCEPTION: c\n";
    const BAD: &str = "no rules section here\n";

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

    /// Helper: `rules ls` arguments for `root`.
    fn ls_args(root: &Path, json: bool) -> RulesArgs {
        RulesArgs {
            action: RulesAction::Ls(RulesLsArgs {
                path: Some(root.to_path_buf()),
                json,
            }),
        }
    }

    #[test]
    fn test_counted_singular_only_for_one() {
        assert_eq!(counted(0, "document"), "0 documents");
        assert_eq!(counted(1, "document"), "1 document");
        assert_eq!(counted(2, "warning"), "2 warnings");
    }

    #[test]
    fn test_level_histogram_lists_only_used_levels() {
        let root = seed(&[("a.md", DOC)]);
        let report = load_rule_set(root.path()).unwrap();
        assert_eq!(level_histogram(&report.documents[0]), "MUST 1 · MAY 1");
    }

    #[test]
    fn test_level_histogram_spells_levels_as_rule_files_do() {
        let doc = "# Beta\n\nScope.\n\n### Rules\n\n- **R-B-001** MUST NOT: a\n- **R-B-002** SHOULD NOT: b\n";
        let root = seed(&[("b.md", doc)]);
        let report = load_rule_set(root.path()).unwrap();
        assert_eq!(
            level_histogram(&report.documents[0]),
            "MUST NOT 1 · SHOULD NOT 1"
        );
    }

    #[test]
    fn test_render_panel_lists_documents_and_a_summary() {
        let root = seed(&[("a.md", DOC)]);
        let report = load_rule_set(root.path()).unwrap();
        let out = render_panel(&report, 100);

        assert!(out.contains("Rules"));
        assert!(out.contains(".actual/rules"));
        assert!(out.contains("MUST 1 · MAY 1"));
        assert!(out.contains("1 document · 2 rules · 1 warning · 0 errors"));
    }

    /// Dropped bullets (unknown levels, malformed rules) are listed by slug and
    /// rule id, not only counted in the summary.
    #[test]
    fn test_render_panel_lists_warnings() {
        let root = seed(&[("a.md", DOC)]);
        let report = load_rule_set(root.path()).unwrap();
        let out = render_panel(&report, 100);

        assert!(out.contains("Warnings:"));
        assert!(out.contains("a: line 9:"));
        assert!(out.contains("R-A-003"));
        assert!(out.contains("MUST 1 · MAY 1"));
    }

    #[test]
    fn test_render_panel_marks_documents_that_are_not_enforced() {
        let retired =
            format!("---\nversion: 2\nmetadata:\n  actual:\n    status: superseded\n---\n\n{DOC}");
        let root = seed(&[("a.md", &retired), ("b.md", DOC)]);
        let report = load_rule_set(root.path()).unwrap();
        let out = render_panel(&report, 120);

        assert!(out.contains("(superseded, not enforced)"), "{out}");
        assert!(out.contains("2 documents"), "{out}");
        assert!(out.contains("1 not enforced"), "{out}");
    }

    #[test]
    fn test_render_panel_lists_failures() {
        let root = seed(&[("a.md", DOC), ("b.md", BAD)]);
        let report = load_rule_set(root.path()).unwrap();
        let out = render_panel(&report, 120);

        assert!(out.contains("Failed to parse:"));
        assert!(out.contains("no `### Rules` section"));
        assert!(out.contains("1 document · 2 rules · 1 warning · 1 error"));
        let warnings_at = out.find("Warnings:").expect("warnings section");
        let errors_at = out.find("Failed to parse:").expect("errors section");
        assert!(
            warnings_at < errors_at,
            "warnings should be listed before parse failures"
        );
    }

    #[test]
    fn test_render_panel_for_an_empty_rule_set() {
        let root = tempdir().unwrap();
        let report = load_rule_set(root.path()).unwrap();
        let out = render_panel(&report, 80);
        assert!(out.contains("No rule documents found."));
        assert!(!out.contains("Warnings:"));
    }

    /// A report holding only failures still renders the failure list, without a
    /// document section.
    #[test]
    fn test_render_panel_with_errors_only() {
        let root = seed(&[("b.md", BAD)]);
        let report = load_rule_set(root.path()).unwrap();
        let out = render_panel(&report, 120);
        assert!(out.contains("Failed to parse:"));
        assert!(out.contains("0 documents · 0 rules · 0 warnings · 1 error"));
        assert!(!out.contains("Warnings:"));
    }

    #[test]
    fn test_render_json_carries_summary_documents_and_errors() {
        let root = seed(&[("a.md", DOC), ("b.md", BAD)]);
        let report = load_rule_set(root.path()).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&render_json(&report, root.path())).unwrap();

        assert_eq!(value["summary"]["documents"], 1);
        assert_eq!(value["summary"]["rules"], 2);
        assert_eq!(value["summary"]["warnings"], 1);
        assert_eq!(value["summary"]["errors"], 1);
        assert_eq!(value["documents"][0]["title"], "Alpha");
        assert_eq!(value["documents"][0]["scope"], "Scope.");
        assert_eq!(value["documents"][0]["rules"][0]["id"], "R-A-001");
        assert_eq!(value["documents"][0]["rules"][0]["level"], "MUST");
        assert_eq!(
            value["documents"][0]["warnings"][0]["kind"],
            "unknown_level"
        );
        assert_eq!(value["errors"][0]["issue"]["kind"], "missing_rules_section");
        assert!(value["rules_dir"]
            .as_str()
            .unwrap()
            .ends_with(".actual/rules"));
    }

    #[test]
    fn test_render_json_adds_ids_and_root_for_v2_documents_only() {
        const V2: &str = "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: adr-1\n    candidate_group_id: grp-1\n    status: accepted\n  scope:\n    root: packages/web\n    paths:\n      - \"src/**\"\n---\n\n# Beta\n\n### Rules\n\n- **R-B-001** MUST: b\n";
        let root = seed(&[("a.md", DOC), ("b.md", V2)]);
        let report = load_rule_set(root.path()).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&render_json(&report, root.path())).unwrap();

        let v1 = &value["documents"][0];
        assert!(v1.get("adr_id").is_none() && v1.get("root").is_none());
        assert!(v1.get("candidate_group_id").is_none());
        let v2 = &value["documents"][1];
        assert_eq!(v2["adr_id"], "adr-1");
        assert_eq!(v2["candidate_group_id"], "grp-1");
        assert_eq!(v2["root"], "packages/web");
        assert_eq!(v2["status"], "accepted");
        assert!(v1.get("status").is_none());
        // Nothing existing was renamed.
        for key in ["path", "slug", "title", "scope", "rules", "warnings"] {
            assert!(v2.get(key).is_some(), "{key}");
        }
    }

    /// `rules ls` shows the root the index enforces: normalized, and absent for
    /// a v2 header that declares no paths, whose globs are repository-relative.
    #[test]
    fn test_render_json_root_is_the_normalized_declared_root_and_absent_without_paths() {
        let with_paths = "---\nversion: 2\nmetadata:\n  scope:\n    root: ./packages/web/\n    paths:\n      - \"src/**\"\n---\n\n# Beta\n\n### Rules\n\n- **R-B-001** MUST: b\n";
        let without_paths = "---\nversion: 2\nmetadata:\n  scope:\n    root: packages/web\n---\n\n# Gamma\n\n### Rules\n\n- **R-C-001** MUST: c\n";
        let root = seed(&[("b.md", with_paths), ("c.md", without_paths)]);
        let report = load_rule_set(root.path()).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&render_json(&report, root.path())).unwrap();
        assert_eq!(value["documents"][0]["root"], "packages/web");
        assert!(value["documents"][1].get("root").is_none());
    }

    /// A duplicate-slug warning is part of the JSON, so it must not name this
    /// machine either. The collision is built from hand-made sources under the
    /// real root, since `a.md` beside `a.MD` needs a case-sensitive filesystem.
    #[test]
    fn test_render_json_duplicate_slug_warnings_carry_no_absolute_path() {
        use crate::rules::{parse_rule_sources, RuleSource, RuleSources};

        let root = tempdir().unwrap();
        let dir = crate::rules::rules_dir(root.path());
        let source = |name: &str| RuleSource {
            path: dir.join(name),
            text: Ok(DOC.to_string()),
        };
        let report = parse_rule_sources(RuleSources {
            rules_dir: dir.clone(),
            sources: vec![source("a.md"), source("a.MD")],
            errors: Vec::new(),
            digest: String::new(),
        });
        let json = render_json(&report, root.path());
        let root_display = root.path().display().to_string();
        assert_eq!(
            json.matches(root_display.as_str()).count(),
            1,
            "temp root leaked outside rules_dir: {json}"
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let duplicate = value["documents"][0]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|warning| warning["kind"] == "duplicate_slug")
            .unwrap_or_else(|| panic!("no duplicate_slug warning in {json}"));
        let detail = duplicate["detail"].as_str().unwrap();
        assert!(detail.contains("shared with a.MD;"), "{detail}");
    }

    /// The one field that names this machine is `rules_dir`. Every per-file
    /// path is relative to the scanned root, so the same rule set serializes
    /// byte-identically wherever it is checked out.
    #[test]
    fn test_render_json_paths_are_relative_to_the_scanned_root() {
        let root = seed(&[("a.md", DOC), ("b.md", BAD)]);
        let report = load_rule_set(root.path()).unwrap();
        let json = render_json(&report, root.path());
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(value["documents"][0]["path"], ".actual/rules/a.md");
        assert_eq!(value["documents"][0]["slug"], "a");
        assert_eq!(value["errors"][0]["path"], ".actual/rules/b.md");

        // The scanned root is the only place the temp directory may appear.
        let root_display = root.path().display().to_string();
        let occurrences = json.matches(root_display.as_str()).count();
        assert_eq!(occurrences, 1, "temp root leaked outside rules_dir: {json}");
    }

    /// A path outside the scanned root cannot arise from discovery, but it must
    /// degrade to the full path rather than panicking.
    #[test]
    fn test_relative_to_falls_back_to_the_full_path() {
        assert_eq!(
            relative_to(Path::new("/repo"), Path::new("/repo/.actual/rules/a.md")),
            ".actual/rules/a.md"
        );
        assert_eq!(
            relative_to(Path::new("/repo"), Path::new("/elsewhere/a.md")),
            "/elsewhere/a.md"
        );
    }

    #[test]
    fn test_exec_ls_renders_a_panel() {
        let root = seed(&[("a.md", DOC)]);
        assert!(exec(&ls_args(root.path(), false)).is_ok());
    }

    #[test]
    fn test_exec_ls_renders_json() {
        let root = seed(&[("a.md", DOC)]);
        assert!(exec(&ls_args(root.path(), true)).is_ok());
    }

    /// `exec` is the only dispatch point for the four rule subcommands, so each
    /// arm needs to be reached at least once or a mis-wired subcommand ships
    /// silently.
    #[test]
    fn test_exec_dispatches_every_rules_action() {
        use crate::cli::args::{RulesEvalArgs, RulesIndexArgs, RulesSelectArgs};

        let root = seed(&[("a.md", DOC)]);
        let home = tempdir().unwrap();
        let _lock = crate::testutil::ENV_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _guard =
            crate::testutil::EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _clear = crate::testutil::EnvGuard::remove("ACTUAL_CONFIG");

        let index = RulesArgs {
            action: RulesAction::Index(RulesIndexArgs {
                path: Some(root.path().to_path_buf()),
                rebuild: true,
                clear: false,
                json: false,
            }),
        };
        assert!(exec(&index).is_ok());

        let select = RulesArgs {
            action: RulesAction::Select(RulesSelectArgs {
                min_score: None,
                by_adr: false,
                plan: vec!["a".to_string(), "rule".to_string()],
                repo: Some(root.path().to_path_buf()),
                files: Vec::new(),
                limit: 5,
                candidates: crate::rules::scope::DEFAULT_CANDIDATES,
                // Stage 1 only: this test asserts dispatch, and reaching for a
                // runner would make it depend on the machine it runs on.
                no_rank: true,
                runner: None,
                model: None,
                explain: false,
                json: false,
                rebuild: false,
            }),
        };
        assert!(exec(&select).is_ok());

        let golden = home.path().join("golden.json");
        std::fs::write(&golden, "[]").unwrap();
        let eval = RulesArgs {
            action: RulesAction::Eval(RulesEvalArgs {
                min_score: 0.0,
                golden,
                repo: Some(root.path().to_path_buf()),
                limit: 5,
                ablate: Vec::new(),
                rank: false,
                candidates: crate::rules::scope::DEFAULT_CANDIDATES,
                runner: None,
                model: None,
                json: false,
                rebuild: false,
            }),
        };
        assert!(exec(&eval).is_ok());
    }

    #[test]
    fn test_exec_ls_propagates_a_load_failure() {
        let root = tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".actual")).unwrap();
        std::fs::write(crate::rules::rules_dir(root.path()), "not a directory").unwrap();

        let err = exec(&ls_args(root.path(), false)).unwrap_err();
        assert!(matches!(err, ActualError::IoError(_)));
    }

    #[cfg(test)]
    mod brief_dispatch_tests {
        use super::*;
        use crate::cli::args::{RulesAction, RulesArgs, RulesBriefArgs};

        /// `rules brief` is reachable through the subcommand dispatch, in the
        /// direct mode a person would use at a terminal.
        #[test]
        fn test_exec_dispatches_brief() {
            let root = tempfile::tempdir().unwrap();
            let args = RulesArgs {
                action: RulesAction::Brief(RulesBriefArgs {
                    claude_hook: false,
                    claude_session_start: false,
                    codex_hook: false,
                    codex_session_start: false,
                    file: Some("src/main.rs".to_string()),
                    repo: Some(root.path().to_path_buf()),
                    rules_dir: None,
                    limit: 2,
                    rules_per_decision: 8,
                    max_chars: crate::rules::brief::DEFAULT_MAX_CHARS,
                    min_score: Some(0.0),
                    max_session_chars: None,
                    no_brief_notice: false,
                }),
            };
            assert!(exec(&args).is_ok());
        }
    }
}
