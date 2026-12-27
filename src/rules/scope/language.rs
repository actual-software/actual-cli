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
//! * **The files the plan names**, by extension ([`of_path`]): paths with a
//!   directory, and a file name on its own in inline code, such as
//!   `` `schema.sql` ``. A word in prose such as Next.js, a pair of names such
//!   as React/Next.js, and a call in a code block such as `resp.json()` are
//!   not files.
//!
//! The stated line adds to the files' languages and never removes one, so a
//! plan that names `db/migrations/001.sql` is a SQL plan whatever its line
//! says. Configuration and documentation files (json, yaml, toml, markdown)
//! add their language but never narrow on their own: a plan that names only
//! `tsconfig.json` keeps every rule. When neither source gives a language, or
//! the plan's last `Languages:` line can't be read, nothing is filtered.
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
/// `None` for a name this module does not know.
pub fn normalize(name: &str) -> Option<&'static str> {
    let name = name.trim().to_lowercase();
    match name.as_str() {
        "c#" | "c_sharp" | "c-sharp" | "cs" | "csharp" => Some("csharp"),
        "js" | "jsx" | "javascript" => Some("javascript"),
        "ts" | "tsx" | "typescript" => Some("typescript"),
        "py" | "python" => Some("python"),
        "golang" | "go" => Some("go"),
        "c++" | "cxx" | "cpp" => Some("cpp"),
        "rs" | "rust" => Some("rust"),
        "java" => Some("java"),
        "kt" | "kotlin" => Some("kotlin"),
        "swift" => Some("swift"),
        "rb" | "ruby" => Some("ruby"),
        "php" => Some("php"),
        "c" => Some("c"),
        "scala" => Some("scala"),
        "elixir" => Some("elixir"),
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
    }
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
    let ext = path.extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "mjs" | "cjs" => Some("javascript"),
        "mts" | "cts" => Some("typescript"),
        "pyi" => Some("python"),
        "kts" => Some("kotlin"),
        "h" => Some("c"),
        "cc" | "hpp" | "hh" | "hxx" => Some("cpp"),
        _ => normalize(ext),
    }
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

/// The files a plan's text names: a path with a directory in prose or on a
/// line of its own in a code block, such as `db/x.sql`, `src/**/*.ts` or
/// `src/invoice.ts:120`, and a file name standing alone in inline code, such
/// as `` `schema.sql` ``. A word with a dot in prose is as often a product
/// name, such as Next.js, as a file, and code is as often a call, such as
/// `resp.json()`, or an import, so neither counts; nor does a pair of names in
/// prose such as React/Next.js.
fn named_files(plan: &str) -> impl Iterator<Item = &str> {
    const SPLIT: &str = "`'\"()[]<>;";
    const END: &[char] = &['.', ',', ':', '!', '?'];
    let alone = plan
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::trim)
        .filter(|code| !code.contains(|c: char| c.is_whitespace() || SPLIT.contains(c)));
    // Inside a code block, only a line that is one word, such as a file in a
    // list or tree, can name a file.
    let mut fenced = false;
    let prose = plan.lines().map(move |line| {
        let fence = line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~");
        fenced ^= fence;
        match (fence, fenced) {
            (true, _) => "",
            (false, false) => line,
            (false, true) => {
                let entry = line
                    .trim()
                    .trim_start_matches(|c: char| "│├└─-+* ".contains(c));
                if entry.contains(char::is_whitespace) {
                    ""
                } else {
                    entry
                }
            }
        }
    });
    let with_directory = prose
        .flat_map(|line| line.split(|c: char| c.is_whitespace() || SPLIT.contains(c)))
        .map(|word| word.trim_end_matches(END))
        .filter(|word| word.contains(['/', '\\']) && !is_name_pair(word));
    alone
        .chain(with_directory)
        .map(|word| without_line_number(word.trim_end_matches(END)))
        .filter(|word| word.contains('.') && !word.contains("://"))
}

/// `path` without a trailing `:120` or `:120:7`.
fn without_line_number(path: &str) -> &str {
    let mut path = path;
    for _ in 0..2 {
        match path.rsplit_once(':') {
            Some((head, line)) if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) => {
                path = head
            }
            _ => break,
        }
    }
    path
}

/// Whether a word reads as two names joined by a slash, such as
/// React/Next.js or Express/Node.js: one directory, both parts capitalized,
/// ending in `.js`. `Controllers/HomeController.cs` is a path.
fn is_name_pair(path: &str) -> bool {
    if !path.ends_with(".js") {
        return false;
    }
    let mut parts = path.split('/');
    let capitalized = |part: Option<&str>| part.is_some_and(|p| p.starts_with(char::is_uppercase));
    capitalized(parts.next()) && capitalized(parts.next()) && parts.next().is_none()
}

/// Languages of configuration and documentation files. A plan that names only
/// such files, such as `package.json` or `README.md`, usually changes code in
/// a language it doesn't name, so these never narrow a plan's languages on
/// their own; they join when something else does. HTML, CSS and Dockerfiles
/// still narrow: a plan for one `index.html` is an HTML plan.
const CONFIG_AND_DOCS: &[&str] = &["json", "yaml", "toml", "markdown"];

/// A plan's languages and where each came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PlanLanguages {
    /// The languages decisions are filtered by, sorted: the stated ones and
    /// the ones the plan's files give. Empty means unknown, and every
    /// decision is checked: also when the files give only configuration or
    /// documentation languages and the plan states none.
    pub languages: Vec<&'static str>,
    /// What the plan's `Languages:` line named, as the plan ordered them.
    pub stated: Vec<&'static str>,
    /// Every language the files the plan names give, sorted, including
    /// configuration and documentation ones that didn't narrow. Empty when
    /// the line can't be read.
    pub from_paths: Vec<&'static str>,
    /// The plan's last `Languages:` line couldn't be read, so its languages
    /// are unknown and nothing is filtered.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unreadable_line: bool,
}

impl PlanLanguages {
    /// The languages of a plan with this text, given these paths outright,
    /// such as with `--file`, as well as any file it names in its text.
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
        let narrows = !stated.is_empty()
            || from_paths
                .iter()
                .any(|language| !CONFIG_AND_DOCS.contains(language));
        let languages: BTreeSet<&'static str> = if narrows {
            stated.iter().chain(&from_paths).copied().collect()
        } else {
            BTreeSet::new()
        };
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
    use crate::rules::scope::index::Query;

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
            ("types/extra.CTS", Some("typescript")),
            ("build.gradle.kts", Some("kotlin")),
            ("include/item.h", Some("c")),
            ("include/item.hpp", Some("cpp")),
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

    /// A file name on its own in inline code counts, so the line can't drop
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

    /// The languages plan review filters a plan's decisions by, read the way
    /// `plan-check` and `rules select` read them: product names, pairs of
    /// names and calls in code are not files; a plan whose only files are
    /// configuration or documentation filters nothing but still reports them;
    /// those join a plan that names code; and a stated `yaml` narrows.
    #[test]
    fn test_what_a_plans_text_gives_as_its_languages() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "Update the invoice handler in our Next.js app to validate input.",
                &[],
                &[],
            ),
            (
                "Port it from Express.js on Node.js to the Vue.js page.",
                &[],
                &[],
            ),
            ("Move our React/Next.js app to the app router.", &[], &[]),
            ("Hit the ` key, then deploy our Next.js app.", &[], &[]),
            (
                "Fix the query:\n\n```python\ndb.execute(self.sql)\nreturn resp.json()\n```\n",
                &[],
                &[],
            ),
            ("Add migration 002_paid_at.sql.", &[], &[]),
            (
                "Turn on strict in `tsconfig.json` and fix the invoice handler.",
                &[],
                &["json"],
            ),
            (
                "Bump zod in `package.json` and note it in `README.md`.",
                &[],
                &["json", "markdown"],
            ),
            (
                "Pin the actions in .github/workflows/ci.yml.",
                &[],
                &["yaml"],
            ),
            (
                "Edit src/app.ts and .github/workflows/ci.yml.",
                &["typescript", "yaml"],
                &["typescript", "yaml"],
            ),
            ("Add migration `002_paid_at.sql`.", &["sql"], &["sql"]),
            (
                "Edit db/x.sql for invoices.\n\nLanguages: [python]",
                &["python", "sql"],
                &["sql"],
            ),
            ("Pin the actions.\n\nLanguages: [yaml]", &["yaml"], &[]),
            (
                "Add a migration.\r\n\r\nLanguages: [sql]\r\n",
                &["sql"],
                &[],
            ),
            (
                "Bump it to v0.25.0, e.g. for zod, reading .env.local.",
                &[],
                &[],
            ),
            (
                "Edit Controllers/HomeController.cs.\n\nLanguages: [typescript]",
                &["csharp", "typescript"],
                &["csharp"],
            ),
            (
                "Fix `apps/web/src/invoice.ts:120`.\n\nLanguages: [sql]",
                &["sql", "typescript"],
                &["typescript"],
            ),
            (
                "Fix db/x.sql and apps/web/src/invoice.ts:120:7.",
                &["sql", "typescript"],
                &["sql", "typescript"],
            ),
            (
                "Rename the handlers in src/**/*.ts and db/x.sql.",
                &["sql", "typescript"],
                &["sql", "typescript"],
            ),
            (
                "Rename them in `src/components/{Button,Card}.tsx`.\n\nLanguages: [sql]",
                &["sql", "typescript"],
                &["typescript"],
            ),
            (
                "Use the helper:\n\n```ts\nimport { money } from \"./lib/money.js\";\n```\n",
                &[],
                &[],
            ),
            (
                "Files:\n\n```\n├── apps/web/src/invoice.ts\ndb/x.sql\n```\n\nLanguages: [sql]",
                &["sql", "typescript"],
                &["sql", "typescript"],
            ),
            (
                "Fix the handler in `Pages/Index.js`.",
                &["javascript"],
                &["javascript"],
            ),
            // A framework in inline code still reads as a file.
            ("Upgrade `Next.js` to 15.", &["javascript"], &["javascript"]),
        ];
        for (plan, languages, from_paths) in cases {
            let got = Query::for_plan(*plan).languages;
            assert_eq!(&got.languages, languages, "{plan}");
            assert_eq!(&got.from_paths, from_paths, "{plan}");
        }
        let typescript = vec!["typescript".to_string()];
        let config = Query::for_plan("Edit `tsconfig.json`.").languages;
        assert!(!config.rules_out(&typescript));
        let stated = PlanLanguages::of("Languages: [yaml]", &[]);
        assert!(stated.rules_out(&typescript));
        // A path given outright counts whatever its shape.
        let given = Query::new("Languages: [sql]")
            .with_paths(vec![
                "Controllers/HomeController.cs".into(),
                "React/Next.js".into(),
            ])
            .with_plan_languages();
        assert_eq!(
            given.languages.languages,
            vec!["csharp", "javascript", "sql"]
        );
    }

    #[test]
    fn test_every_canonical_name_normalizes_to_itself() {
        for name in NAMES {
            assert_eq!(normalize(name), Some(*name));
        }
    }
}
