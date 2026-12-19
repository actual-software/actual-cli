//! Which languages a plan touches, so plan review can leave out rule documents
//! written for other languages.
//!
//! A rule document can declare `metadata.scope.languages`. At plan time there
//! are no changed files to read extensions from, so the plan's languages come
//! from two places, joined:
//!
//! * **The agent says so.** The Actual.AI Plugin asks the agent to end every
//!   plan with a line such as `Languages: [typescript, sql]`, naming the
//!   languages of the files it will create or edit by file extension, from
//!   [`NAMES`]. [`stated`] reads it.
//! * **The files the plan names**, by extension ([`of_path`]), with or
//!   without a directory.
//!
//! The stated line adds to the files' languages and never removes one, so a
//! plan that names `db/migrations/001.sql` is a SQL plan whatever its line
//! says. When neither source gives a language, or the plan's last
//! `Languages:` line can't be read, nothing is filtered.
//!
//! Matching is by file extension, as for a diff, so a single `index.html` with
//! inline CSS and JavaScript is `html` only: a rule for `css` or `javascript`
//! files does not apply to it.
//!
//! Only names this module knows count, on either side: an unknown name in the
//! plan's line adds nothing, and a document that declares only unknown names
//! is treated as declaring none, so it is never filtered out.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;

use crate::analysis::signals::language_resolver::resolve_language;
use crate::analysis::static_analyzer::languages::normalize_language;

/// The canonical language names, the list the plugin asks the agent to use.
pub const NAMES: &[&str] = &[
    "typescript",
    "javascript",
    "python",
    "rust",
    "go",
    "java",
    "kotlin",
    "swift",
    "ruby",
    "php",
    "c",
    "cpp",
    "csharp",
    "scala",
    "elixir",
    "sql",
    "shell",
    "terraform",
    "yaml",
    "html",
    "css",
    "dockerfile",
    "markdown",
    "json",
    "toml",
];

/// The canonical name for a language name or alias, case-insensitively, or
/// `None` for a name this module doesn't know. The programming languages and
/// their aliases come from the analyzer's table ([`normalize_language`]).
pub fn normalize(name: &str) -> Option<&'static str> {
    let name = name.trim().to_lowercase();
    normalize_language(&name).or(match name.as_str() {
        "sql" | "postgres" | "postgresql" | "plpgsql" | "mysql" | "sqlite" => Some("sql"),
        "shell" | "sh" | "bash" | "zsh" => Some("shell"),
        "terraform" | "tf" | "tfvars" | "hcl" => Some("terraform"),
        "yaml" | "yml" => Some("yaml"),
        "html" | "htm" => Some("html"),
        "css" | "scss" | "sass" | "less" => Some("css"),
        "dockerfile" | "docker" => Some("dockerfile"),
        "markdown" | "md" | "mdx" => Some("markdown"),
        "json" => Some("json"),
        "toml" => Some("toml"),
        "ex" | "exs" => Some("elixir"),
        _ => None,
    })
}

/// The language of a file, from its name: `Dockerfile` and `Dockerfile.*` by
/// name, everything else by extension. `None` for a file with no extension or
/// one this module doesn't know.
pub fn of_path(path: &str) -> Option<&'static str> {
    let path = Path::new(path.trim_end_matches('/'));
    let name = path.file_name()?.to_str()?;
    if name == "Dockerfile" || name.starts_with("Dockerfile.") {
        return Some("dockerfile");
    }
    if let Some(found) = resolve_language(path, None) {
        return normalize_language(found.as_str());
    }
    normalize(path.extension()?.to_str()?)
}

/// The known languages the plan's last `Languages:` line names: none when it
/// has no such line, and `None` when its last one can't be read.
///
/// The line must be a line of its own, outside a fenced code block, starting
/// with the label `Languages:` (after a heading mark, a list bullet or number,
/// or bold or backticks), followed only by the list: `[typescript, sql]`, a
/// JSON array, or `typescript, sql`. A sentence that mentions the label, such
/// as one quoting the format, is not the line, and neither is a YAML
/// `languages:` key. A line that starts with the label but whose list isn't
/// one, such as `**Languages:**` with the list on the lines below, or
/// `Languages: SQL (migrations)`, can't be read.
pub fn stated(plan: &str) -> Option<Vec<&'static str>> {
    let mut found = Some(Vec::new());
    let mut fenced = false;
    for line in plan.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if let Some(names) = language_line(trimmed) {
            found = names;
        }
    }
    let mut known: Vec<&'static str> = Vec::new();
    for name in found? {
        if let Some(name) = normalize(&name) {
            if !known.contains(&name) {
                known.push(name);
            }
        }
    }
    Some(known)
}

/// The names on one `Languages:` line: `None` when the line isn't one, and
/// `Some(None)` when it starts with the label but its list can't be read.
fn language_line(line: &str) -> Option<Option<Vec<String>>> {
    const MARKUP: &[char] = &['*', '_', '`'];
    let line = line.trim_start_matches('#').trim_start();
    let number = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let line = match line[number..].strip_prefix(['.', ')']) {
        Some(rest) if number > 0 => rest,
        _ => line,
    };
    let line = line.trim_start_matches(|c: char| "-+>*_` ".contains(c));
    let rest = line
        .strip_prefix("Languages")?
        .trim_start_matches(MARKUP)
        .strip_prefix(':')?;
    let list = rest
        .trim_start_matches(MARKUP)
        .trim()
        .trim_end_matches(MARKUP)
        .trim_end_matches('.')
        .trim();
    Some(list_names(list))
}

/// The names in a `[a, b]` or `a, b` list, or `None` when it isn't one. A name
/// is one word, such as `c++` or `c#`.
fn list_names(list: &str) -> Option<Vec<String>> {
    let (inner, bracketed) = match list.strip_prefix('[') {
        Some(inner) => (inner.strip_suffix(']')?, true),
        None => (list, false),
    };
    let names: Vec<String> = inner
        .split(',')
        .map(|name| name.trim().trim_matches(['"', '\'', '`']).to_string())
        .filter(|name| !name.is_empty())
        .collect();
    let readable = (bracketed || !names.is_empty())
        && !names.iter().any(|name| name.contains(char::is_whitespace));
    readable.then_some(names)
}

/// The files a plan names, as words with an extension, with or without a
/// directory: `db/migrations/002_x.sql`, `` `schema.sql` `` or `index.html`.
fn named_files(plan: &str) -> impl Iterator<Item = &str> {
    plan.split(|c: char| c.is_whitespace() || "`'\"()[]{},;:<>*".contains(c))
        .map(|word| word.trim_end_matches(['.', '!', '?']))
        .filter(|word| word.contains('.') && !word.contains("://"))
}

/// A plan's languages and where each came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PlanLanguages {
    /// Every language the plan touches, sorted: the stated ones and the ones
    /// the plan's paths give. Empty means unknown, and nothing is filtered.
    pub languages: Vec<&'static str>,
    /// What the plan's `Languages:` line named, as the plan ordered them.
    pub stated: Vec<&'static str>,
    /// What the files the plan names give, sorted.
    pub from_paths: Vec<&'static str>,
    /// The plan's last `Languages:` line couldn't be read, so its languages
    /// are unknown and nothing is filtered.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unreadable_line: bool,
}

impl PlanLanguages {
    /// The languages of a plan with this text that names these paths, as
    /// well as any file it names in its text.
    pub fn of(plan: &str, paths: &[String]) -> Self {
        let Some(stated) = stated(plan) else {
            return Self {
                unreadable_line: true,
                ..Self::default()
            };
        };
        let from_paths: BTreeSet<&'static str> = paths
            .iter()
            .map(String::as_str)
            .chain(named_files(plan))
            .filter_map(of_path)
            .collect();
        let languages: BTreeSet<&'static str> = stated
            .iter()
            .copied()
            .chain(from_paths.iter().copied())
            .collect();
        Self {
            languages: languages.into_iter().collect(),
            stated,
            from_paths: from_paths.into_iter().collect(),
            unreadable_line: false,
        }
    }

    /// Whether a document that declares `declared` languages is written for
    /// none of this plan's. False when either side names no known language.
    pub fn rules_out(&self, declared: &[String]) -> bool {
        if self.languages.is_empty() {
            return false;
        }
        let mut known = declared
            .iter()
            .filter_map(|name| normalize(name))
            .peekable();
        known.peek().is_some() && !known.any(|name| self.languages.contains(&name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stated_reads_the_line_in_the_shapes_agents_write() {
        let cases: &[(&str, Option<&[&str]>)] = &[
            (
                "Plan.\n\nLanguages: [typescript, sql]",
                Some(&["typescript", "sql"]),
            ),
            (
                "Languages: [\"python\", \"shell\"]",
                Some(&["python", "shell"]),
            ),
            ("Languages: rust, toml", Some(&["rust", "toml"])),
            (
                "**Languages:** [ts, bash, hcl]",
                Some(&["typescript", "shell", "terraform"]),
            ),
            ("**Languages**: [sql]", Some(&["sql"])),
            ("- `Languages: [postgresql, yml]`", Some(&["sql", "yaml"])),
            ("## Languages: [sql]", Some(&["sql"])),
            ("3. Languages: [go]", Some(&["go"])),
            ("Languages: [Go, C#, c++].", Some(&["go", "csharp", "cpp"])),
            // The last line wins.
            (
                "Languages: [python]\n\nRevised.\n\nLanguages: [sql]",
                Some(&["sql"]),
            ),
            // Unknown names add nothing.
            ("Languages: [vue, typescript]", Some(&["typescript"])),
            ("Languages: [none]", Some(&[])),
            ("Languages: []", Some(&[])),
            // Not the line: no label, a quoted format, a YAML key, a fence.
            ("We will use python.", Some(&[])),
            (
                "End it with `Languages: [typescript, sql]` naming them.",
                Some(&[]),
            ),
            ("    languages: [sql]", Some(&[])),
            ("```\nLanguages: [sql]\n```", Some(&[])),
            // The label with a list that isn't one can't be read.
            ("Languages: we will use python and sql", None),
            ("Languages: SQL, Python (models)", None),
            ("**Languages:**\n- sql\n- python", None),
            ("Languages: [sql", None),
        ];
        for (plan, want) in cases {
            assert_eq!(stated(plan).as_deref(), *want, "plan: {plan:?}");
        }
    }

    #[test]
    fn test_of_path_names_a_language_by_extension() {
        let cases: &[(&str, Option<&str>)] = &[
            ("apps/web/src/Page.tsx", Some("typescript")),
            ("stubs/foo.pyi", Some("python")),
            ("lib/a.mjs", Some("javascript")),
            ("supabase/migrations/001_x.sql", Some("sql")),
            ("hooks/plan-gate.sh", Some("shell")),
            ("infra/main.tf", Some("terraform")),
            ("deploy/Dockerfile.prod", Some("dockerfile")),
            ("Dockerfile", Some("dockerfile")),
            ("index.html", Some("html")),
            ("lib/app.ex", Some("elixir")),
            ("infra/prod.tfvars", Some("terraform")),
            ("Makefile", None),
            ("schema.graphql", None),
        ];
        for (path, want) in cases {
            assert_eq!(of_path(path), *want, "path: {path}");
        }
    }

    #[test]
    fn test_the_stated_line_adds_to_the_paths_languages_and_never_removes_one() {
        let plan = "Edit `db/migrations/001.sql` and `src/app.py`.\n\nLanguages: [python, shell]";
        let langs = PlanLanguages::of(plan, &["db/migrations/001.sql".into(), "src/app.py".into()]);
        assert_eq!(langs.languages, vec!["python", "shell", "sql"]);
        assert_eq!(langs.stated, vec!["python", "shell"]);
        assert_eq!(langs.from_paths, vec!["python", "sql"]);
    }

    /// A file named without a directory counts too, so the line can't drop
    /// its language either; and a line that can't be read filters nothing.
    #[test]
    fn test_a_bare_file_name_counts_and_an_unreadable_line_filters_nothing() {
        let langs = PlanLanguages::of(
            "Add migration `002_paid_at.sql`.\n\nLanguages: [python]",
            &[],
        );
        assert_eq!(langs.languages, vec!["python", "sql"]);
        assert_eq!(langs.from_paths, vec!["sql"]);

        let unreadable = PlanLanguages::of("Edit app/a.py.\n\n**Languages:**\n- sql", &[]);
        assert!(unreadable.unreadable_line && unreadable.languages.is_empty());
        assert!(!unreadable.rules_out(&["sql".to_string()]));
    }

    /// A rule written for another language is ruled out; one for this
    /// language, one declaring no languages, one declaring only names this
    /// module doesn't know, and any rule for a plan of unknown languages are
    /// not. A single HTML file with inline CSS and JavaScript is an `html`
    /// plan, so a `css` rule doesn't apply to it.
    #[test]
    fn test_rules_out_only_a_rule_for_known_languages_the_plan_does_not_touch() {
        let owned = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let python = PlanLanguages::of("Languages: [python]", &[]);
        assert!(python.rules_out(&owned(&["sql"])));
        assert!(python.rules_out(&owned(&["sql", "graphql"])));
        assert!(!python.rules_out(&owned(&["Python"])));
        assert!(!python.rules_out(&owned(&["py", "sql"])));
        assert!(!python.rules_out(&owned(&[])));
        assert!(!python.rules_out(&owned(&["graphql"])));
        assert!(!PlanLanguages::of("No line, no paths.", &[]).rules_out(&owned(&["sql"])));

        let page = PlanLanguages::of("Write the page.", &["site/index.html".into()]);
        assert_eq!(page.languages, vec!["html"]);
        assert!(page.rules_out(&owned(&["css"])));
        assert!(page.rules_out(&owned(&["javascript"])));
        assert!(!page.rules_out(&owned(&["html"])));
    }

    #[test]
    fn test_every_canonical_name_normalizes_to_itself() {
        for name in NAMES {
            assert_eq!(normalize(name), Some(*name));
        }
    }
}
