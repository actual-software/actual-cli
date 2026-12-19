//! `impl-check --report`: the check's result as a Markdown document a person
//! reads where the change is reviewed, such as a pull request's artifact, a
//! CI job summary or a comment.
//!
//! # Design
//!
//! **Rendered from the `--json` report, nothing else.** Every path that ends
//! a direct run already builds the value `--json` prints, including the ones
//! that judged nothing, so the document is that value read aloud. It can't
//! say anything `--json` doesn't, and a script and a reviewer always see the
//! same result.
//!
//! **No host of its own.** It writes a file. Publishing it is the job's: a
//! GitHub pull request artifact, `$GITHUB_STEP_SUMMARY`, a GitLab note. The
//! CLI needs no token and no API that's still in preview.
//!
//! **Text from the change stays text.** A quoted span is put in a code fence
//! longer than any run of backticks inside it, and every other string from a
//! rule, a judge or a path is escaped, so a diff can't add markup, links or
//! HTML to the report.

use serde_json::Value;

/// The report for `report`, the JSON value a direct `impl-check` prints with
/// `--json`.
pub(super) fn markdown(report: &Value) -> String {
    let mut out = String::new();
    let status = str_field(report, "status").unwrap_or("not_checked");
    let verdicts: Vec<&Value> = report
        .get("verdicts")
        .and_then(Value::as_array)
        .map(|v| v.iter().collect())
        .unwrap_or_default();
    let with = |verdict: &str| -> Vec<&Value> {
        verdicts
            .iter()
            .copied()
            .filter(|v| str_field(v, "verdict") == Some(verdict))
            .collect()
    };
    let conflicts = with("conflicting");
    let decisions = with("requires_decision");
    let followed = with("followed");
    let not_applicable = with("not_applicable").len();

    out.push_str("## Architecture check\n\n");
    out.push_str(&format!(
        "**{}**\n\n",
        headline(
            status,
            str_field(report, "reason"),
            conflicts.len(),
            decisions.len()
        )
    ));

    let nothing_to_say = matches!(
        str_field(report, "reason"),
        Some("no_rules_apply" | "empty_diff")
    );
    if status == "not_checked" && !nothing_to_say {
        if let Some(detail) = str_field(report, "detail") {
            // A runner's error can span lines and end in an empty `stderr:`.
            let detail = one_line(detail);
            let detail = detail.strip_suffix(" stderr:").unwrap_or(&detail);
            out.push_str(&format!("{}\n\n", sentence(&detail_text(detail))));
        }
    } else if status != "not_checked" {
        out.push_str(&summary_line(report, verdicts.len()));
        if let Some(partial) = report.get("partial") {
            let judged = partial.get("judged").and_then(Value::as_u64).unwrap_or(0);
            let total = partial.get("total").and_then(Value::as_u64).unwrap_or(0);
            out.push_str(&format!(
                "> [!WARNING]\n> Only {judged} of the {total} rules that apply were judged, so \
                 a conflict with one of the other {} wouldn't show here.\n\n",
                total.saturating_sub(judged)
            ));
        }
    }

    if !conflicts.is_empty() {
        out.push_str("### Conflicts\n\n");
        for verdict in &conflicts {
            out.push_str(&verdict_block(verdict));
        }
    }
    if !decisions.is_empty() {
        out.push_str("### Needs a decision\n\n");
        out.push_str(
            "The change replaces what these decisions say. A person decides whether the \
             decision changes with it.\n\n",
        );
        for verdict in &decisions {
            out.push_str(&verdict_block(verdict));
        }
    }
    if !followed.is_empty() {
        out.push_str(&format!(
            "<details>\n<summary>{} followed</summary>\n\n| Rule | Level | Statement |\n| --- | --- | --- |\n",
            count(followed.len(), "rule", "rules")
        ));
        for verdict in &followed {
            out.push_str(&format!(
                "| {} | {} | {} |\n",
                // A table splits a row on `|` even inside a code span.
                code(str_field(verdict, "rule_id").unwrap_or("")).replace('|', "\\|"),
                level_words(str_field(verdict, "level").unwrap_or("")),
                cell(str_field(verdict, "statement").unwrap_or(""))
            ));
        }
        out.push_str("\n</details>\n\n");
    }
    if not_applicable > 0 {
        out.push_str(&format!(
            "{} didn't apply to the change.\n\n",
            count(not_applicable, "other rule", "other rules")
        ));
    }

    if let Some(unjudged) = report.get("unjudged_covering") {
        let rules = unjudged.get("rules").and_then(Value::as_u64).unwrap_or(0);
        let documents = string_list(unjudged.get("documents"));
        if rules > 0 {
            out.push_str(&format!(
                "{} from decisions that cover a changed file weren't judged: {}.\n\n",
                count(rules as usize, "rule", "rules"),
                documents
                    .iter()
                    .map(|d| code(d))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let skipped = string_list(report.get("skipped_files"));
    if !skipped.is_empty() {
        out.push_str("**Left out of the check**, so review them yourself:\n\n");
        let left_out = report.get("left_out").and_then(Value::as_array);
        for file in &skipped {
            let why = left_out
                .and_then(|entries| {
                    entries
                        .iter()
                        .find(|e| str_field(e, "path") == Some(file.as_str()))
                })
                .and_then(|e| str_field(e, "reason"))
                .and_then(left_out_words);
            match why {
                Some(why) => out.push_str(&format!("- {}: {why}\n", code(file))),
                None => out.push_str(&format!("- {}\n", code(file))),
            }
        }
        out.push('\n');
    }

    out.push_str(&format!(
        "<sub>`actual impl-check` {}</sub>\n",
        env!("CARGO_PKG_VERSION")
    ));
    out
}

/// A not-checked detail as text, with each `(install: …)` command the
/// runner probe gives kept in a code span, so it copies as it reads.
fn detail_text(detail: &str) -> String {
    let mut out = String::new();
    let mut rest = detail;
    while let Some(start) = rest.find("(install: ") {
        let command_start = start + "(install: ".len();
        let Some(end) = rest[command_start..].find(')') else {
            break;
        };
        out.push_str(&escape(&rest[..start]));
        out.push_str(&format!(
            "(install: {})",
            code(&rest[command_start..command_start + end])
        ));
        rest = &rest[command_start + end + 1..];
    }
    out.push_str(&escape(rest));
    out
}

/// Why `--json`'s `left_out` says a path wasn't judged, in words.
fn left_out_words(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "too_large" => "its changes are too large to check",
        "not_utf8" => "its changes aren't text",
        "no_commit" => "a repository inside this one with no commit",
        "nested_repository" => "a repository of its own, so the changes inside it weren't checked",
        _ => return None,
    })
}

/// The report's first line: what a reviewer needs before anything else.
fn headline(status: &str, reason: Option<&str>, conflicts: usize, decisions: usize) -> String {
    match (status, reason) {
        (_, Some("no_rules_apply")) => "No architecture rule applies to this change.".to_string(),
        (_, Some("empty_diff")) => {
            "The change is empty, so there was nothing to check.".to_string()
        }
        _ => match status {
            "conflicting" => format!(
                "❌ The change conflicts with {}.",
                count(conflicts, "architecture rule", "architecture rules")
            ),
            "requires_decision" => format!(
                "⚠️ The change replaces {} and needs a person to decide.",
                count(decisions, "rule", "rules")
            ),
            "conforming" => {
                "✅ The change conforms to the architecture rules that apply.".to_string()
            }
            _ => "⏭️ The change wasn't checked.".to_string(),
        },
    }
}

/// How much was judged, and by which runner.
fn summary_line(report: &Value, judged: usize) -> String {
    let documents = report
        .get("documents_selected")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let mut line = format!(
        "{} judged from {}",
        count(judged, "rule", "rules"),
        count(documents, "decision", "decisions")
    );
    if let Some(runner) = str_field(report, "runner") {
        line.push_str(&format!(" by {}", code(runner)));
    }
    line.push_str(".\n\n");
    line
}

/// One conflict or decision: the rule, where the change breaks it, the
/// judge's reason and the quote it rests on.
fn verdict_block(verdict: &Value) -> String {
    let rule_id = str_field(verdict, "rule_id").unwrap_or("");
    let level = str_field(verdict, "level").unwrap_or("");
    let mut block = format!("#### {}", code(rule_id));
    if let Some(title) = str_field(verdict, "title") {
        match str_field(verdict, "url").filter(|url| is_web_link(url)) {
            Some(url) => block.push_str(&format!(": [{}]({url})", escape(&one_line(title)))),
            None => block.push_str(&format!(": {}", escape(&one_line(title)))),
        }
    }
    block.push_str("\n\n");
    if let Some(statement) = str_field(verdict, "statement") {
        block.push_str(&format!(
            "> **{}** {}\n\n",
            level_words(level),
            prose(&one_line(statement))
        ));
    }
    if let Some(file) = str_field(verdict, "file") {
        let place = match verdict.get("line").and_then(Value::as_u64) {
            Some(line) => format!("{file}:{line}"),
            None => file.to_string(),
        };
        block.push_str(&format!("In {}. ", code(&place)));
    }
    if let Some(reason) = str_field(verdict, "reason").filter(|r| !r.trim().is_empty()) {
        block.push_str(&sentence(&prose(&one_line(reason))));
    }
    block.push_str("\n\n");
    if let Some(span) = str_field(verdict, "span").filter(|s| !s.trim().is_empty()) {
        block.push_str(&fenced(span));
    }
    block
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `text` as a sentence: a capital first letter, and a full stop unless it
/// already ends one. `--json`'s details are lowercase clauses.
fn sentence(text: &str) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Plain text that renders as itself in GitHub-flavoured Markdown: the
/// characters that start markup or HTML are backslash-escaped or written as
/// entities, so a rule or a judge's reason can't format, link or embed
/// anything.
///
/// GitHub also links text no escape reaches: `@login` mentions (and
/// notifies), and `#12`, `GH-12` and `owner/repo#12` become issue links even
/// as `\#12`. A zero-width space after the `@`, `#` or `GH-` breaks each of
/// those, and a backslash before the `:` of `://` or the `.` of `www.` stops a
/// bare URL from becoming a link. A `$` is written as `<span>$</span>`, the
/// form GitHub gives for a dollar sign that doesn't start math.
fn escape(text: &str) -> String {
    const ZWSP: char = '\u{200B}';
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.char_indices() {
        let rest = &text[i + c.len_utf8()..];
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '#' => {
                out.push_str("\\#");
                out.push(ZWSP);
            }
            '@' => {
                out.push('@');
                out.push(ZWSP);
            }
            '-' if ends_with_ignore_case(&out, "gh")
                && !text[..i.saturating_sub(2)]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric()) =>
            {
                out.push('-');
                out.push(ZWSP);
            }
            // `$…$` renders as math, which a backslash doesn't stop.
            '$' => out.push_str("<span>$</span>"),
            ':' if rest.starts_with("//") => out.push_str("\\:"),
            '.' if ends_with_ignore_case(&out, "www") => out.push_str("\\."),
            '\\' | '`' | '*' | '_' | '[' | ']' | '|' | '~' | '!' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn ends_with_ignore_case(text: &str, suffix: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= suffix.len()
        && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// Text for a table cell: one line, as [`prose`], with no `|` that could end
/// the cell, even inside a code span.
fn cell(text: &str) -> String {
    prose(&one_line(text))
        .replace('|', "\\|")
        .replace("\\\\|", "\\|")
}

/// A rule's level as its words, `MUST_NOT` as `MUST NOT`. Only the letters
/// and the underscore a level has are kept.
fn level_words(level: &str) -> String {
    level
        .chars()
        .filter(|c| c.is_ascii_alphabetic() || *c == '_')
        .collect::<String>()
        .replace('_', " ")
}

/// A rule's statement or a judge's reason: its balanced code spans kept as
/// written, since a code span renders its content literally, and the text
/// around them [`escape`]d. A backtick run with no closing run of the same
/// length is escaped text.
fn prose(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        out.push_str(&escape(&rest[..start]));
        let run = rest[start..].len() - rest[start..].trim_start_matches('`').len();
        let after = &rest[start + run..];
        match closing_run(after, run) {
            Some(end) => {
                out.push_str(&rest[start..start + run + end + run]);
                rest = &after[end + run..];
            }
            None => {
                out.push_str(&"\\`".repeat(run));
                rest = after;
            }
        }
    }
    out.push_str(&escape(rest));
    out
}

/// Where in `text` a run of exactly `run` backticks starts.
fn closing_run(text: &str, run: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut j = i;
            while j < bytes.len() && bytes[j] == b'`' {
                j += 1;
            }
            if j - i == run {
                return Some(i);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    None
}

/// Inline code that holds `text` verbatim, whatever backticks it contains.
fn code(text: &str) -> String {
    let text = one_line(text);
    let ticks = "`".repeat(longest_backtick_run(&text) + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{ticks}{pad}{text}{pad}{ticks}")
}

/// A fenced block holding `text` verbatim: the fence is longer than any run
/// of backticks inside it, so the quote can't close it early.
fn fenced(text: &str) -> String {
    let fence = "`".repeat(longest_backtick_run(text).max(2) + 1);
    format!("{fence}text\n{}\n{fence}\n\n", text.trim_end_matches('\n'))
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// Only an `https:` link becomes a link; anything else stays text.
fn is_web_link(url: &str) -> bool {
    url.starts_with("https://")
        && !url.contains(|c: char| c.is_whitespace() || c == ')' || c == '<')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn conflict() -> Value {
        json!({
            "status": "conflicting",
            "runner": "anthropic-api",
            "documents_selected": 2,
            "verdicts": [
                {
                    "doc_slug": "use-postgres",
                    "rule_id": "use-postgres/1",
                    "level": "MUST",
                    "statement": "Services MUST store state in Postgres.",
                    "verdict": "conflicting",
                    "span": "let cache = redis::Client::open(url)?;",
                    "reason": "The change keeps session state in Redis",
                    "title": "Store state in Postgres",
                    "file": "src/session.rs",
                    "line": 42,
                    "url": "https://app.actual.ai/decisions/1"
                },
                {
                    "doc_slug": "logging",
                    "rule_id": "logging/2",
                    "level": "SHOULD",
                    "statement": "Log through the tracing crate.",
                    "verdict": "followed",
                    "span": "tracing::info!(\"saved\");",
                    "reason": ""
                },
                {
                    "doc_slug": "logging",
                    "rule_id": "logging/3",
                    "level": "MAY",
                    "statement": "Use spans for requests.",
                    "verdict": "not_applicable",
                    "span": "",
                    "reason": ""
                }
            ]
        })
    }

    #[test]
    fn a_conflict_leads_with_the_rule_its_place_reason_and_quote() {
        let md = markdown(&conflict());
        assert!(
            md.contains("❌ The change conflicts with 1 architecture rule."),
            "{md}"
        );
        assert!(
            md.contains("3 rules judged from 2 decisions by `anthropic-api`."),
            "{md}"
        );
        assert!(md.contains(
            "#### `use-postgres/1`: [Store state in Postgres](https://app.actual.ai/decisions/1)"
        ));
        assert!(md.contains("> **MUST** Services MUST store state in Postgres."));
        assert!(md.contains("In `src/session.rs:42`. The change keeps session state in Redis."));
        assert!(md.contains("```text\nlet cache = redis::Client::open(url)?;\n```"));
        assert!(md.contains("<summary>1 rule followed</summary>"));
        assert!(md.contains("| `logging/2` | SHOULD | Log through the tracing crate. |"));
        assert!(md.contains("1 other rule didn't apply to the change."));
        assert!(md.find("### Conflicts") < md.find("<details>"));
    }

    #[test]
    fn a_conforming_change_says_so_and_lists_no_conflict() {
        let mut report = conflict();
        report["status"] = json!("conforming");
        report["verdicts"][0]["verdict"] = json!("followed");
        let md = markdown(&report);
        assert!(md.contains("✅ The change conforms"), "{md}");
        assert!(!md.contains("### Conflicts"));
        assert!(md.contains("<summary>2 rules followed</summary>"));
    }

    #[test]
    fn a_decision_is_kept_apart_from_conflicts() {
        let mut report = conflict();
        report["status"] = json!("requires_decision");
        report["verdicts"][0]["verdict"] = json!("requires_decision");
        report["verdicts"][1]["doc_slug"] = json!("use-postgres");
        report["verdicts"][1]["verdict"] = json!("requires_decision");
        report["documents_selected"] = json!(1);
        let md = markdown(&report);
        // Two rules from one decision: the headline counts rules.
        assert!(
            md.contains("⚠️ The change replaces 2 rules and needs a person to decide."),
            "{md}"
        );
        assert!(md.contains("### Needs a decision"));
        assert!(!md.contains("### Conflicts"));
    }

    #[test]
    fn a_change_nobody_checked_says_why_and_names_the_files_left_out() {
        let md = markdown(&json!({
            "status": "not_checked",
            "reason": "files_skipped",
            "detail": "every changed file is too large to check",
            "documents_selected": 0,
            "skipped_files": ["assets/big.json", "vendor/lib"],
            "left_out": [
                {"path": "assets/big.json", "reason": "too_large"},
                {"path": "vendor/lib", "reason": "nested_repository"}
            ]
        }));
        assert!(md.contains("⏭️ The change wasn't checked."), "{md}");
        assert!(
            md.contains("\nEvery changed file is too large to check.\n"),
            "{md}"
        );
        assert!(md.contains("- `assets/big.json`: its changes are too large to check\n"));
        assert!(
            md.contains("- `vendor/lib`: a repository of its own"),
            "{md}"
        );
        assert!(!md.contains("judged from"));
    }

    #[test]
    fn a_partial_check_warns_that_it_covers_part_of_the_change() {
        let mut report = conflict();
        report["partial"] = json!({"judged": 40, "total": 55});
        report["unjudged_covering"] = json!({"rules": 15, "documents": ["api-versioning"]});
        let md = markdown(&report);
        assert!(
            md.contains(
                "Only 40 of the 55 rules that apply were judged, so a conflict with one of the \
                 other 15 wouldn't show here."
            ),
            "{md}"
        );
        assert!(md.contains(
            "15 rules from decisions that cover a changed file weren't judged: `api-versioning`."
        ));
    }

    #[test]
    fn text_from_the_change_cannot_add_markup_links_or_html() {
        let mut report = conflict();
        report["verdicts"][0]["reason"] =
            json!("see [here](https://evil.example) <img src=x onerror=alert(1)>");
        report["verdicts"][0]["span"] = json!("```\n</details><script>x</script>\n```");
        report["verdicts"][0]["url"] = json!("javascript:alert(1)");
        report["verdicts"][1]["statement"] = json!("a | b");
        report["verdicts"][1]["rule_id"] = json!("X|<img src=x> @a");
        let md = markdown(&report);
        // A rule id can't end its table cell and spill out as HTML.
        assert!(md.contains("| `X\\|<img src=x> @a` | SHOULD |"), "{md}");
        assert!(!md.contains("<img src=x onerror"), "{md}");
        assert!(md.contains("\\[here\\](https\\://evil.example) &lt;img"));
        assert!(!md.contains("](javascript:"));
        assert!(md.contains("#### `use-postgres/1`: Store state in Postgres\n"));
        // The quote's own ``` can't close its fence, so the script stays inside it.
        assert!(md.contains("````text\n```\n</details><script>x</script>\n```\n````"));
        assert!(md.contains("| a \\| b |"));
    }

    #[test]
    fn text_from_the_change_cannot_mention_people_or_link_issues_or_urls() {
        // GitHub links these even when backslash-escaped; each must come out
        // broken by a zero-width space or an escaped `:` or `.`.
        let md = escape(
            "cc @backlineint @actual-software/maintainers, fixes #1 and gh-2, \
             also actual-software/actual-cli#1186, see https://evil.example and www.evil.example",
        );
        for live in [
            "@backlineint",
            "@actual-software",
            "#1",
            "gh-2",
            "cli#1186",
            "https://",
            "www.",
        ] {
            assert!(!md.contains(live), "{live} stays live in {md}");
        }
        assert!(md.contains("@\u{200B}backlineint"), "{md}");
        assert!(md.contains("\\#\u{200B}1 "), "{md}");
        assert!(md.contains("https\\://evil.example"), "{md}");
        // `$…$` would render as math.
        assert_eq!(escape("$x$"), "<span>$</span>x<span>$</span>");
        // GitHub links `GH-2` after any letter but an ASCII one.
        assert_eq!(escape("éGH-2").matches("GH-\u{200B}").count(), 1);
        // Ordinary hyphens, colons and dots are left alone.
        assert_eq!(escape("a-b c: d.e high-level"), "a-b c: d.e high-level");
    }

    #[test]
    fn a_change_no_rule_applies_to_reads_as_settled_not_failed() {
        let md = markdown(&json!({
            "status": "not_checked",
            "reason": "no_rules_apply",
            "detail": "no committed rule document applies to this diff",
            "documents_selected": 0
        }));
        assert!(
            md.contains("**No architecture rule applies to this change.**"),
            "{md}"
        );
        assert!(
            !md.contains("wasn't checked") && !md.contains("committed rule"),
            "{md}"
        );
    }

    #[test]
    fn an_install_hint_copies_as_written() {
        let md = markdown(&json!({
            "status": "not_checked",
            "reason": "no_runner",
            "detail": "no runner available: claude-cli: binary not found (install: npm install -g @anthropic-ai/claude-code)",
        }));
        assert!(
            md.contains("(install: `npm install -g @anthropic-ai/claude-code`)."),
            "{md}"
        );
    }

    #[test]
    fn a_runners_multi_line_error_reads_as_one_sentence() {
        let md = markdown(&json!({
            "status": "not_checked",
            "reason": "check_failed",
            "detail": "Runner failed: Claude Code exited without producing a result\nstderr: ",
        }));
        assert!(
            md.contains("\nRunner failed: Claude Code exited without producing a result.\n"),
            "{md}"
        );
    }

    #[test]
    fn a_rules_own_code_spans_stay_code_and_the_rest_is_escaped() {
        assert_eq!(
            prose("use the `sessions` table"),
            "use the `sessions` table"
        );
        assert_eq!(prose("a `<b>` c <i>"), "a `<b>` c &lt;i&gt;");
        assert_eq!(prose("one ` left open *x*"), "one \\` left open \\*x\\*");
        assert_eq!(prose("``a ` b``"), "``a ` b``");
        assert_eq!(cell("a `x|y` b | c"), "a `x\\|y` b \\| c");
        assert_eq!(level_words("MUST_NOT"), "MUST NOT");
    }

    #[test]
    fn code_holds_backticks_verbatim() {
        assert_eq!(code("a`b"), "``a`b``");
        assert_eq!(code("`x`"), "`` `x` ``");
        assert_eq!(code("plain"), "`plain`");
    }
}
