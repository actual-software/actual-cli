//! Extraction of applicability signal from a parsed rule document.
//!
//! # Design
//!
//! A rule file says where it applies in three places, none of which the
//! status-quo filename scan reads:
//!
//! * the **`### Verify` block**, whose `grep`/`find`/`test` operands name
//!   concrete paths (`apps/actual/lib/oauth/`) — the strongest signal, because
//!   it is the one the rule's own author had to make executable;
//! * the **prose scope sentence** under the title, which names the domain in
//!   words ("OAuth token issuance and verification");
//! * the **aspect slug**, the middle segment of the filename.
//!
//! Everything here is a pure function of text. No I/O, no globals, no ordering
//! dependence — so the extractors are exercised entirely from string fixtures,
//! and a caller holding rule text from elsewhere can use them directly.
//!
//! The shell tokenizer is deliberately partial. It is not a shell: it splits on
//! unquoted whitespace and pipeline separators, honours quotes and backslash
//! escapes, and stops there. A verify block is a hint about where a rule
//! applies, so mis-reading one line costs a little recall on one document,
//! never correctness.

use std::collections::BTreeSet;

/// Words carrying no discriminating power in any corpus.
///
/// Deliberately short. Terms that are ubiquitous *in a particular rule set* —
/// `rules`, `always`, `active`, and the `cross-cutting` filename prefix that
/// motivated this task — are neutralized by inverse document frequency at index
/// time, which needs no list and adapts to the corpus at hand. This list only
/// covers closed-class English words, where the judgement is not corpus-specific.
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "any", "are", "as", "at", "be", "but", "by", "for", "from", "has", "have",
    "in", "into", "is", "it", "its", "of", "on", "or", "that", "the", "their", "them", "then",
    "there", "these", "they", "this", "to", "was", "were", "when", "where", "which", "while",
    "who", "will", "with", "within",
];

/// True for a token that carries no signal on its own.
fn is_stopword(token: &str) -> bool {
    STOPWORDS.binary_search(&token).is_ok()
}

/// Fold an English plural to its singular so `tokens` and `token` match.
///
/// A three-rule s-stemmer, not a real stemmer. It is applied to both documents
/// and queries, so an over-aggressive fold costs nothing as long as it is
/// consistent: both sides land on the same string.
fn singularize(token: &str) -> String {
    if token.len() > 4 && token.ends_with("ies") {
        return format!("{}y", &token[..token.len() - 3]);
    }
    if token.len() > 4
        && (token.ends_with("sses") || token.ends_with("shes") || token.ends_with("ches"))
    {
        return token[..token.len() - 2].to_string();
    }
    if token.len() > 3
        && token.ends_with('s')
        && !token.ends_with("ss")
        && !token.ends_with("us")
        && !token.ends_with("is")
    {
        return token[..token.len() - 1].to_string();
    }
    token.to_string()
}

/// Split an identifier on case and separator boundaries.
///
/// `signInWithPassword` becomes `sign in with password`, `mcp-gateway` becomes
/// `mcp gateway`, `OAuthToken` becomes `oauth token`. An acronym run followed by
/// a word (`JWKSKey`) splits before the final capital, which is the usual
/// convention and the one that keeps `JWKS` intact.
fn split_identifier(raw: &str, out: &mut Vec<String>) {
    let chars: Vec<char> = raw.chars().collect();
    let mut start = 0usize;
    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let cur = chars[i];
        let next = chars.get(i + 1).copied();
        let boundary = (prev.is_lowercase() && cur.is_uppercase())
            || (prev.is_ascii_digit() != cur.is_ascii_digit())
            || (prev.is_uppercase()
                && cur.is_uppercase()
                && next.is_some_and(|n| n.is_lowercase()));
        if boundary {
            out.push(chars[start..i].iter().collect());
            start = i;
        }
    }
    out.push(chars[start..].iter().collect());
}

/// Normalize free text into matchable terms.
///
/// Lowercased, split on non-alphanumeric boundaries and then on case
/// boundaries, singularized, with stopwords, single characters and bare numbers
/// dropped. The same function runs over documents and over queries, which is
/// the only thing that makes the two comparable.
pub fn terms(text: &str) -> Vec<String> {
    let mut pieces: Vec<String> = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        split_identifier(raw, &mut pieces);
    }
    pieces
        .into_iter()
        .map(|piece| singularize(&piece.to_lowercase()))
        .filter(|term| {
            term.chars().count() > 1
                && !term.chars().all(|c| c.is_ascii_digit())
                && !is_stopword(term)
        })
        .collect()
}

/// A path pattern a rule file points at, normalized to a repository-relative
/// glob.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathGlob {
    /// The normalized pattern, e.g. `apps/actual/lib/oauth/**`.
    pub pattern: String,
}

impl PathGlob {
    /// The leading path segments before the first wildcard.
    ///
    /// `apps/actual/lib/oauth/**` yields `["apps", "actual", "lib", "oauth"]`.
    /// This is what makes containment comparable in both directions: a plan
    /// naming a file below the prefix matches, and so does a plan naming an
    /// ancestor of it.
    pub fn literal_segments(&self) -> Vec<&str> {
        self.pattern
            .split('/')
            .take_while(|seg| !seg.contains(['*', '?', '[', '{']))
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .collect()
    }

    /// Brace-expanded alternatives this glob compiles as.
    ///
    /// `{ts,tsx}` is one author-facing glob and two patterns: `glob::Pattern`
    /// does not expand a brace list, so matching has to. No `{` yields the
    /// original. An unbalanced `{` yields nothing, the same as a pattern that
    /// would not compile. A pattern that expands past [`MAX_BRACE_DEPTH`] or
    /// [`MAX_BRACE_ALTERNATIVES`] yields nothing for the same reason: the
    /// expansion is not an answer this can stand on.
    pub(crate) fn alternatives(&self) -> Vec<String> {
        expand_braces_bounded(&self.pattern).unwrap_or_default()
    }

    /// This glob compiled for matching, after expanding brace lists. Build it
    /// once and test it against every path: expanding and compiling do not
    /// depend on the path.
    ///
    /// The matcher answers true if any alternative matches the path, false if
    /// none does — the glob has answered no. `None` if expansion failed or an
    /// alternative is not valid glob-crate syntax, so there is no answer to
    /// stand on.
    pub(crate) fn matcher(&self) -> Option<impl Fn(&str) -> bool + use<>> {
        let alternatives = self.alternatives();
        if alternatives.is_empty() {
            return None;
        }
        let compiled: Vec<glob::Pattern> = alternatives
            .iter()
            .map(|pattern| glob::Pattern::new(pattern).ok())
            .collect::<Option<Vec<_>>>()?;
        Some(move |path: &str| compiled.iter().any(|pattern| pattern.matches(path)))
    }
}

/// How many brace lists one alternative may pass through (nested or in
/// sequence), how many alternatives one pattern may expand to, and how long a
/// pattern with a brace list may be.
///
/// A `{a,b}` repeated n times is 2^n strings from n×5 bytes: 20 pairs (100
/// bytes) is 1 048 576 and 30 pairs is over a billion. Every alternative is
/// about as long as the pattern, so the length limit keeps 4096 of them small.
/// All three sit far above any author-facing glob — a real one has two or
/// three pairs — and all three stop the expansion instead of letting it grow
/// without bound.
const MAX_BRACE_DEPTH: usize = 8;
const MAX_BRACE_ALTERNATIVES: usize = 4096;
const MAX_BRACE_PATTERN_BYTES: usize = 1024;

/// Expand the first balanced brace list and recurse, so
/// `app/{lib,hooks}/*.{ts,tsx}` becomes four glob-crate patterns, within
/// those limits.
///
/// `None` means the pattern went past them or has an unbalanced `{`, which the
/// caller treats the same as a pattern that would not compile: there is no
/// answer to stand on.
fn expand_braces_bounded(pattern: &str) -> Option<Vec<String>> {
    if pattern.contains('{') && pattern.len() > MAX_BRACE_PATTERN_BYTES {
        return None;
    }
    let mut out = Vec::new();
    expand_braces_into(pattern, 0, &mut out)?;
    Some(out)
}

fn expand_braces_into(pattern: &str, depth: usize, out: &mut Vec<String>) -> Option<()> {
    let Some(open) = pattern.find('{') else {
        out.push(pattern.to_string());
        return (out.len() <= MAX_BRACE_ALTERNATIVES).then_some(());
    };
    if depth >= MAX_BRACE_DEPTH {
        return None;
    }
    let mut braces = 0i32;
    let mut close = None;
    for (at, c) in pattern[open..].char_indices() {
        let at = open + at;
        match c {
            '{' => braces += 1,
            '}' => {
                braces -= 1;
                if braces == 0 {
                    close = Some(at);
                    break;
                }
            }
            _ => {}
        }
    }
    // An unbalanced `{` has no well-formed expansion. It sits in the suffix
    // every choice shares, so every branch would end here: stop the whole
    // expansion now, before walking the others for nothing.
    let close = close?;
    let prefix = &pattern[..open];
    let inside = &pattern[open + '{'.len_utf8()..close];
    let suffix = &pattern[close + '}'.len_utf8()..];
    for choice in split_brace_choices(inside) {
        expand_braces_into(&format!("{prefix}{choice}{suffix}"), depth + 1, out)?;
    }
    Some(())
}

/// Split a brace list's inside on commas that are not themselves inside a
/// nested `{…}`.
fn split_brace_choices(inside: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    for (at, c) in inside.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                out.push(&inside[start..at]);
                start = at + ','.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&inside[start..]);
    out
}

/// Everything one document says about where it applies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentSignals {
    /// Path globs from the `### Verify` operands, and from any path written
    /// into the prose scope sentence.
    pub globs: Vec<PathGlob>,
    /// Globs the document declares itself as excluded (`!` paths in its v2
    /// header, with the `!` removed), rebased onto the repository root. Empty
    /// for v1 documents.
    pub excludes: Vec<PathGlob>,
    /// The subset of `globs` that came from the v2 header rather than being
    /// derived from Verify or prose, including the `<root>/**` a header with no
    /// include paths stands for when nothing else gives a glob. Empty when the
    /// header declares none.
    pub declared_globs: Vec<PathGlob>,
    /// The repository-relative root the header's paths were written against,
    /// normalized: `.` for the whole repository.
    pub root: String,
    /// File-extension globs from `--include=` filters, e.g. `*.ts`.
    pub extensions: Vec<String>,
    /// Terms from the prose scope sentence.
    pub scope_terms: Vec<String>,
    /// Terms from the aspect slug — the filename minus its topic prefix and
    /// content hash.
    pub slug_terms: Vec<String>,
    /// Terms from the document title.
    pub title_terms: Vec<String>,
    /// Terms from the path segments named in the verify block, so a plan that
    /// says "OAuth token signing" reaches a rule that greps `lib/oauth/`
    /// without naming the directory.
    pub path_terms: Vec<String>,
}

/// Characters a shell operand may escape that are still legal inside a path.
const SHELL_ESCAPABLE_IN_PATH: &[char] = &['(', ')', '[', ']', '{', '}', ' ', '&', ',', '\''];

/// Strip shell escaping from a token, but only where the escaped character is
/// legal in a path.
///
/// The corpus writes route groups as `apps/actual/app/\(public\)`: the
/// parentheses are escaped because the *shell* would otherwise read them as
/// syntax, and the escape is no part of the path. Those come off.
///
/// Escapes of characters that are not path syntax are deliberately left alone.
/// `jwt\.sign` and `\d` keep their backslash, so [`is_path_like`] still
/// rejects them on it, which is the check that keeps grep patterns out of the
/// path index.
fn unescape_shell_path(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.peek().copied() {
                if SHELL_ESCAPABLE_IN_PATH.contains(&next) {
                    out.push(next);
                    chars.next();
                    continue;
                }
            }
        }
        out.push(c);
    }
    out
}

/// True for a token that looks like a repository path rather than a flag, a
/// URL, a regex, or a bare word.
///
/// Requires either a `/` or a known source-file extension, which is what keeps
/// grep patterns such as `signInWithPassword` and `@dataclass` out.
fn is_path_like(token: &str) -> bool {
    // Judged on the unescaped form: a shell escape of a path-legal character
    // says nothing about whether the operand is a path.
    let token = &unescape_shell_path(token);
    if token.is_empty() || token.starts_with('-') || token.contains("://") {
        return false;
    }
    // A regex alternation or anchor is a pattern, not a path.
    if token.contains(['|', '^', '$', '\\', '+', '"', '\'', '=', '<', '>', '`']) {
        return false;
    }
    if token.starts_with('@') {
        return false;
    }
    let has_slash = token.contains('/');
    let has_source_extension = std::path::Path::new(token)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_source_extension);
    // A comma is path-legal here only because a comma between two separate
    // paths never reaches this function: split_prose_tokens breaks on one
    // outside braces, and the verify tokenizer treats it as a separator too.
    // So a comma still present is inside a brace list -- `{ts,tsx}` -- and
    // rejecting it would throw away the whole pattern, which is what happened
    // before: the list was split first, and only the comma-free fragment
    // `app/lib/*-screen.{ts` survived to become a glob.
    (has_slash || has_source_extension)
        && token
            .chars()
            .all(|c| c.is_alphanumeric() || "._-/*?()[]{}~,".contains(c))
}

/// Extensions worth treating as evidence that a token names a file.
fn is_source_extension(ext: &str) -> bool {
    const EXTS: &[&str] = &[
        "c", "cfg", "cjs", "cpp", "cs", "css", "go", "graphql", "h", "hcl", "hpp", "html", "ini",
        "java", "js", "json", "jsx", "kt", "lock", "md", "mjs", "php", "prisma", "proto", "py",
        "rb", "rs", "scss", "sh", "sql", "swift", "tf", "tfvars", "toml", "ts", "tsx", "vue",
        "yaml", "yml",
    ];
    EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

/// Normalize a path operand into a glob.
///
/// Strips shell escaping and a `./` prefix, drops a trailing slash, and turns a
/// bare directory into a recursive glob. A token that already carries a
/// wildcard is left alone.
fn normalize_path(token: &str) -> Option<PathGlob> {
    let unescaped = unescape_shell_path(token);
    let trimmed = unescaped.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let looks_like_file = std::path::Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_source_extension);
    let has_wildcard = trimmed.contains(['*', '?']);
    let pattern = if looks_like_file || has_wildcard {
        trimmed.to_string()
    } else {
        // A bare directory operand governs everything beneath it.
        format!("{trimmed}/**")
    };
    Some(PathGlob { pattern })
}

/// Split one verify-block line into commands, honouring quotes and escapes.
///
/// Pipeline and list separators (`|`, `;`, `&&`, `||`) start a new command, so
/// `grep -r "x" dir/ | wc -l` does not hand `wc` the directory. A comment
/// (`#`) outside quotes ends the line.
fn shell_commands(line: &str) -> Vec<Vec<String>> {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();

    let flush_token = |token: &mut String, current: &mut Vec<String>| {
        if !token.is_empty() {
            current.push(std::mem::take(token));
        }
    };

    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    token.push(c);
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => {
                    // Keep the escape so `normalize_path` can strip it, and so
                    // `is_path_like` still rejects a regex escape.
                    token.push('\\');
                    if let Some(next) = chars.next() {
                        token.push(next);
                    }
                }
                '#' if token.is_empty() && current.is_empty() => break,
                '|' | ';' | '&' => {
                    flush_token(&mut token, &mut current);
                    if !current.is_empty() {
                        commands.push(std::mem::take(&mut current));
                    }
                    // Consume a doubled separator (`&&`, `||`) as one.
                    if chars.peek() == Some(&c) {
                        chars.next();
                    }
                }
                '>' | '<' => {
                    flush_token(&mut token, &mut current);
                    // Everything after a redirection is a stream, not an operand.
                    if !current.is_empty() {
                        commands.push(std::mem::take(&mut current));
                    }
                    for next in chars.by_ref() {
                        if next == ';' || next == '|' {
                            break;
                        }
                    }
                }
                c if c.is_whitespace() => flush_token(&mut token, &mut current),
                c => token.push(c),
            },
        }
    }
    flush_token(&mut token, &mut current);
    if !current.is_empty() {
        commands.push(current);
    }
    commands
}

/// `grep` options that consume the following argument, so the argument is never
/// mistaken for a path operand.
const GREP_OPTIONS_WITH_VALUE: &[&str] = &[
    "-e",
    "-f",
    "-m",
    "-A",
    "-B",
    "-C",
    "-d",
    "--regexp",
    "--file",
    "--max-count",
    "--after-context",
    "--before-context",
    "--context",
    "--include",
    "--exclude",
    "--include-dir",
    "--exclude-dir",
    "--binary-files",
    "--devices",
    "--directories",
    "--color",
    "--colour",
    "--label",
];

/// Pull path globs and extension filters out of one command's tokens.
///
/// The command name decides how operands are read:
///
/// * `grep`/`rg` — the first bare operand is the *pattern* and is skipped,
///   unless the pattern was already given with `-e`. `--include=GLOB` is an
///   extension filter, not a path.
/// * `find` — operands before the first `-predicate` are paths; `-name` and
///   `-path` take globs.
/// * `test` / `[` — the operand after a file test is a path.
/// * anything else — every path-shaped token is taken, which is how the
///   `python -c "... open('apps/x/y.py') ..."` lines in the corpus are read.
fn extract_from_command(
    tokens: &[String],
    globs: &mut Vec<PathGlob>,
    extensions: &mut Vec<String>,
) {
    let Some(name) = tokens.first().map(|t| command_name(t)) else {
        return;
    };
    match name {
        "grep" | "egrep" | "fgrep" | "rg" | "ag" => {
            extract_from_grep(&tokens[1..], globs, extensions);
        }
        "find" | "fd" => extract_from_find(&tokens[1..], globs, extensions),
        "test" | "[" | "[[" => {
            let mut expect_path = false;
            for token in &tokens[1..] {
                if matches!(
                    token.as_str(),
                    "-f" | "-d" | "-e" | "-s" | "-r" | "-x" | "-L"
                ) {
                    expect_path = true;
                    continue;
                }
                if expect_path {
                    push_path(token, globs);
                    expect_path = false;
                }
            }
        }
        _ => {
            for token in &tokens[1..] {
                collect_option_value(token, extensions);
                push_path(token, globs);
            }
        }
    }
}

/// The command name with any leading path stripped: `/usr/bin/grep` is `grep`.
fn command_name(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn extract_from_grep(args: &[String], globs: &mut Vec<PathGlob>, extensions: &mut Vec<String>) {
    let mut pattern_seen = false;
    let mut skip_next = false;
    for token in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if token.starts_with('-') && token.len() > 1 {
            collect_option_value(token, extensions);
            if GREP_OPTIONS_WITH_VALUE.contains(&token.as_str()) {
                // `-e PATTERN` supplies the pattern, so the first bare operand
                // after it is already a path.
                if matches!(token.as_str(), "-e" | "--regexp" | "-f" | "--file") {
                    pattern_seen = true;
                }
                skip_next = true;
            }
            continue;
        }
        if !pattern_seen {
            pattern_seen = true;
            continue;
        }
        push_path(token, globs);
    }
}

fn extract_from_find(args: &[String], globs: &mut Vec<PathGlob>, extensions: &mut Vec<String>) {
    let mut in_predicates = false;
    let mut expect_glob = false;
    for token in args {
        if expect_glob {
            expect_glob = false;
            record_extension(token, extensions);
            if token.contains('/') {
                push_path(token, globs);
            }
            continue;
        }
        if token.starts_with('-') {
            in_predicates = true;
            if matches!(
                token.as_str(),
                "-name" | "-iname" | "-path" | "-ipath" | "-wholename"
            ) {
                expect_glob = true;
            }
            continue;
        }
        if !in_predicates {
            push_path(token, globs);
        }
    }
}

/// Divert `--include=*.ts` style filters away from the path globs.
///
/// The extensions are collected rather than scored. Nothing ranks on them: a
/// `*.ts` filter says which language a rule polices, not which plan it governs,
/// and at plan time there is no file list to match one against. What this
/// exists for is the diversion itself — without it `*.ts` reaches `push_path`
/// and becomes a path glob matching every TypeScript file in the repository,
/// which would make the strongest signal the least discriminating one.
///
/// They are therefore extracted and dropped, not extracted and stored: an
/// `IndexedDocument` that carried them would imply a sixth signal that does not
/// exist.
fn collect_option_value(token: &str, extensions: &mut Vec<String>) {
    if let Some((flag, value)) = token.split_once('=') {
        if flag.starts_with("--include") || flag == "--glob" || flag == "-g" || flag == "--type" {
            record_extension(value, extensions);
        }
    }
}

/// Keep an extension glob in its canonical `*.ext` form.
fn record_extension(value: &str, extensions: &mut Vec<String>) {
    let cleaned = value.trim_matches(['"', '\'']).trim_start_matches("*.");
    let cleaned = cleaned.trim_start_matches('.');
    if !cleaned.is_empty() && is_source_extension(cleaned) {
        let glob = format!("*.{}", cleaned.to_ascii_lowercase());
        if !extensions.contains(&glob) {
            extensions.push(glob);
        }
    }
}

fn push_path(token: &str, globs: &mut Vec<PathGlob>) {
    if is_path_like(token) {
        record_path(token, globs);
        return;
    }
    // A path can sit inside a larger token: the corpus verifies some rules with
    // `python -c "... open('services/x/registry.py') ..."`, where the operand is
    // a whole expression. Split on the delimiters a path never contains and
    // retry the pieces. Nothing is lost by trying: a regex fragment still fails
    // `is_path_like` after the split.
    for piece in token.split(['\'', '"', '(', ')', '[', ']', '{', '}', ',']) {
        if is_path_like(piece) {
            record_path(piece, globs);
        }
    }
}

fn record_path(token: &str, globs: &mut Vec<PathGlob>) {
    if let Some(glob) = normalize_path(token) {
        if !globs.contains(&glob) {
            globs.push(glob);
        }
    }
}

/// Path globs and extension filters named anywhere in a verify block body.
pub fn globs_from_verify(body: &str) -> (Vec<PathGlob>, Vec<String>) {
    let mut globs = Vec::new();
    let mut extensions = Vec::new();
    for line in body.lines() {
        for command in shell_commands(line) {
            extract_from_command(&command, &mut globs, &mut extensions);
        }
    }
    (globs, extensions)
}

/// Split prose into candidate path tokens on whitespace, backticks and commas
/// -- but not on a comma inside a brace list, because `{ts,tsx}` is one path
/// pattern and not two. Splitting it produced `app/lib/*-screen.{ts`, a glob
/// that compiles to nothing and whose literal prefix is still `app/lib`, so a
/// rule scoped to screen files was harvested as one scoped to a directory.
/// The verify-block tokenizer already knows a comma can sit inside a path (see
/// SHELL_ESCAPABLE_IN_PATH); this is the prose side learning the same thing.
fn split_prose_tokens(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    for (at, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = (depth - 1).max(0),
            // A brace list never spans whitespace or a backtick, so an
            // unclosed `{` (inline Rust such as `match self {`) must not
            // outlive its token.
            w if w.is_whitespace() || w == '`' => depth = 0,
            _ => {}
        }
        let is_break = c.is_whitespace() || c == '`' || (c == ',' && depth == 0);
        if is_break {
            if start < at {
                out.push(&text[start..at]);
            }
            start = at + c.len_utf8();
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Path globs written into prose — the scope sentence often names a directory
/// outright, in backticks or bare.
pub fn globs_from_prose(text: &str) -> Vec<PathGlob> {
    let mut globs = Vec::new();
    for raw in split_prose_tokens(text) {
        let token = raw
            .trim_end_matches(['.', ')', ':', ';'])
            .trim_start_matches('(');
        // A `!` token is an exclude. It is never an include, whatever else it
        // looks like.
        if token.starts_with('!') {
            continue;
        }
        // Prose paths must carry a slash: a bare `auth.ts` in a sentence is
        // usually an example, and a bare word is never a path.
        if token.contains('/') && is_path_like(token) {
            push_path(token, &mut globs);
        }
    }
    globs
}

/// `text` with its `!` exclude tokens removed.
///
/// An excluded path is where the document does *not* apply, so its words
/// (`test`, `ts` from `!src/**/*.test.ts`) must not become scope terms that
/// boost a text-only query naming the excluded area. This is the term-side
/// counterpart of [`globs_from_prose`] skipping `!` tokens.
fn without_excludes(text: &str) -> String {
    split_prose_tokens(text)
        .into_iter()
        .filter(|raw| {
            !raw.trim_start_matches('(')
                .trim_start_matches('"')
                .starts_with('!')
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The aspect segments of a rule filename.
///
/// A rule file is named `<topic>-<aspect>-<hash>`. The trailing hash is dropped
/// here because it is provably not a word; the topic prefix is *not* dropped,
/// because which segments are topic is corpus-specific — a prefix shared by
/// every file is neutralized by its inverse document frequency at index time,
/// which needs no rule and no threshold.
pub fn slug_terms(slug: &str) -> Vec<String> {
    let mut segments: Vec<&str> = slug.split('-').collect();
    if segments.last().is_some_and(|last| is_content_hash(last)) {
        segments.pop();
    }
    terms(&segments.join(" "))
}

/// Hex characters of the hash every name the context sync generates ends in
/// (8 bytes of a SHA-256).
const GENERATED_NAME_HASH_LENGTH: usize = 16;

/// True for a short all-hex segment, the shape of a content hash: 4 to 12 hex
/// characters with a letter (older names), or the generated names' 16.
fn is_content_hash(segment: &str) -> bool {
    if !segment.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    match segment.len() {
        // At this length an all-digit run is still a hash, not a word or a version.
        GENERATED_NAME_HASH_LENGTH => true,
        4..=12 => segment.chars().any(|c| c.is_ascii_alphabetic()),
        _ => false,
    }
}

/// A header `root` as clean repository-relative segments: empty and `.`
/// segments (`./x`, `x//y`, `/x`, a trailing `/`) are collapsed away. `.` when it
/// names the whole repository or is absent. A root that climbs out with `..`
/// cannot name a place in the repository, so it is read as the whole
/// repository, and the parser warns.
pub fn normalize_root(root: Option<&str>) -> String {
    let segments: Vec<&str> = root
        .unwrap_or(".")
        .trim()
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if segments.is_empty() || segments.contains(&"..") {
        ".".to_string()
    } else {
        segments.join("/")
    }
}

/// The root a document's declared paths are written against, normalized, or
/// `None` when the root does not apply: a v1 document, or a v2 header that
/// declares no usable include path. A header without declared paths has
/// repository-relative globs: derived from Verify or prose, which enforcing the
/// root would shut the document out of, or else `<root>/**` (see [`extract`]),
/// which already keeps to the root. `.` is the whole
/// repository. The index and every output that shows a root use this, so they
/// cannot disagree.
pub fn declared_root(doc: &crate::rules::RuleDocument) -> Option<String> {
    let meta = doc.meta.as_ref()?;
    let root = normalize_root(meta.root.as_deref());
    let declares = meta
        .include_paths()
        .into_iter()
        .any(|path| normalize_path(&rebase_onto_root(&root, path)).is_some());
    declares.then_some(root)
}

/// A header path, which is relative to the root, rebased onto the repository.
///
/// A leading `/` anchors the pattern at the root in gitignore style, so it is
/// dropped before prefixing. Root `.` adds no prefix.
pub(crate) fn rebase_onto_root(root: &str, pattern: &str) -> String {
    let pattern = pattern.trim_start_matches('/');
    if root == "." {
        pattern.to_string()
    } else {
        format!("{root}/{pattern}")
    }
}

/// Extract every applicability signal from one parsed document.
pub fn extract(doc: &crate::rules::RuleDocument) -> DocumentSignals {
    let mut globs: Vec<PathGlob> = Vec::new();
    let mut extensions: Vec<String> = Vec::new();

    // A v2 header's `paths` are the author's own statement of scope, so when it
    // names includes they replace every derived glob. The body's generated
    // `Scope:` line restates them, which is why prose is not read either once a
    // header is present. Extensions still come from Verify: they say which
    // language a rule polices, and the header does not.
    let meta = doc.meta.as_ref();
    // Header paths are relative to the header's root; every other glob is
    // already repository-relative, so only these are rebased.
    let root = normalize_root(meta.and_then(|m| m.root.as_deref()));
    let rebase = |path: &str| normalize_path(&rebase_onto_root(&root, path));
    let declared: Vec<PathGlob> = meta
        .map(|m| m.include_paths())
        .unwrap_or_default()
        .into_iter()
        .filter_map(rebase)
        .collect();
    let excludes: Vec<PathGlob> = meta
        .map(|m| m.exclude_paths())
        .unwrap_or_default()
        .into_iter()
        .filter_map(rebase)
        .collect();
    let has_declared = !declared.is_empty();

    for block in &doc.verify {
        let (block_globs, block_extensions) = globs_from_verify(&block.body);
        if !has_declared {
            for glob in block_globs {
                if !globs.contains(&glob) {
                    globs.push(glob);
                }
            }
        }
        for ext in block_extensions {
            if !extensions.contains(&ext) {
                extensions.push(ext);
            }
        }
    }

    let scope_text = doc.scope.as_deref().unwrap_or_default();
    let mut declared_globs = declared.clone();
    if has_declared {
        for glob in declared {
            if !globs.contains(&glob) {
                globs.push(glob);
            }
        }
    } else {
        // No declared includes, so the Scope: line has no header paths to
        // restate and its prose is read as for a v1 document. `!` tokens (a
        // restated exclude) are never read as includes.
        for glob in globs_from_prose(scope_text) {
            if !globs.contains(&glob) {
                globs.push(glob);
            }
        }
    }
    // A header that declares no include paths, and leaves nothing else to
    // derive a glob from, declares its whole root, as the sync reads it.
    // Without this, `root: .` with no paths, which `actual adr create` writes
    // when no `--scope` is given, would govern no file at all.
    if meta.is_some() && globs.is_empty() {
        globs.extend(rebase("**"));
        declared_globs.clone_from(&globs);
    }

    // Path segments become terms so a plan phrased in words ("OAuth token
    // signing") reaches a rule that only ever names `lib/oauth/`.
    let mut path_terms: BTreeSet<String> = BTreeSet::new();
    for glob in &globs {
        for segment in glob.literal_segments() {
            path_terms.extend(terms(segment));
        }
    }

    DocumentSignals {
        globs,
        excludes,
        declared_globs,
        root,
        extensions,
        scope_terms: terms(&without_excludes(scope_text)),
        slug_terms: doc.slug().map(slug_terms).unwrap_or_default(),
        title_terms: terms(doc.title.as_deref().unwrap_or_default()),
        path_terms: path_terms.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    /// Helper: the pattern strings from a verify body, for terse assertions.
    fn patterns(body: &str) -> Vec<String> {
        globs_from_verify(body)
            .0
            .into_iter()
            .map(|g| g.pattern)
            .collect()
    }

    // ── shell tokenizer edge shapes ──────────────────────────────────────

    /// The reference corpus contains `apps/actual/app/\(public\)`: a path
    /// whose parentheses are shell-escaped. The escape must survive tokenizing
    /// so `normalize_path` can strip it, or the whole operand is lost.
    #[test]
    fn test_verify_reads_a_path_with_shell_escaped_characters() {
        let found = patterns(r#"grep -r "useRouter" apps/actual/app/\(public\)"#);
        assert_eq!(found, vec!["apps/actual/app/(public)/**"]);
    }

    /// Unescaping must not turn a grep pattern into a path. The corpus contains
    /// `class.*\(BaseModel\)`, `status\(\)` and `.accept\(\)`; none carries a
    /// separator, so each still fails the path-shape check after its escapes
    /// come off.
    #[test]
    fn test_escaped_parens_in_a_regex_are_still_not_a_path() {
        for pattern in [
            r"class.*\(BaseModel\)",
            r"status\(\)",
            r".accept\(\)",
            r"jwt\.sign",
        ] {
            assert!(!is_path_like(pattern), "wrongly read as a path: {pattern}");
        }
        // The escape only comes off where the result is still path-shaped.
        assert!(is_path_like(r"apps/actual/app/\(public\)"));
    }

    /// A trailing backslash with nothing after it must not run off the end of
    /// the input.
    #[test]
    fn test_verify_tolerates_a_trailing_backslash() {
        assert!(patterns(r#"grep -r x lib/ \"#).contains(&"lib/**".to_string()));
    }

    /// Everything after a redirection is a stream rather than an operand, but a
    /// separator ends the redirection and the next command is read normally.
    #[test]
    fn test_verify_resumes_reading_after_a_redirection() {
        let found = patterns("grep -r x lib/ > /dev/null; grep -r y services/api/");
        assert!(found.contains(&"lib/**".to_string()), "{found:?}");
        assert!(found.contains(&"services/api/**".to_string()), "{found:?}");
    }

    /// A command with no tokens at all yields nothing and must not panic.
    #[test]
    fn test_extract_from_an_empty_command_is_a_no_op() {
        let (mut globs, mut extensions) = (Vec::new(), Vec::new());
        extract_from_command(&[], &mut globs, &mut extensions);
        assert!(globs.is_empty());
        assert!(extensions.is_empty());
    }

    /// `find -path` takes a glob rather than a bare name, and a glob carrying a
    /// separator is a path worth indexing.
    #[test]
    fn test_verify_reads_a_find_path_predicate_as_a_path() {
        let found = patterns("find . -path 'packages/*/src' -name '*.ts'");
        assert!(found.contains(&"packages/*/src".to_string()), "{found:?}");
    }

    /// A repeated `--include` must not be recorded twice, and the duplicate
    /// path must fall through the containment check rather than being pushed.
    #[test]
    fn test_verify_deduplicates_repeated_extensions_and_paths() {
        let body = "grep -r x lib/ --include=\"*.ts\"\ngrep -r y lib/ --include=\"*.ts\"";
        let (globs, extensions) = globs_from_verify(body);
        assert_eq!(extensions, vec!["*.ts"]);
        assert_eq!(
            globs.iter().filter(|g| g.pattern == "lib/**").count(),
            1,
            "{globs:?}"
        );
    }

    /// A token that survives the path-shape check but normalizes to nothing —
    /// a bare `./` — is dropped without being recorded.
    #[test]
    fn test_verify_drops_a_token_that_normalizes_to_nothing() {
        let mut globs = Vec::new();
        record_path("./", &mut globs);
        record_path(".", &mut globs);
        assert!(globs.is_empty(), "{globs:?}");
    }

    // ── terms ────────────────────────────────────────────────────────────

    #[test]
    fn test_terms_lowercases_splits_and_drops_stopwords() {
        assert_eq!(
            terms("Token signing IS in the module"),
            vec!["token", "signing", "module"]
        );
    }

    #[test]
    fn test_terms_splits_camel_case_and_separators() {
        // `with` is a stopword, so the split survives but the word does not.
        assert_eq!(terms("signInWithPassword"), vec!["sign", "password"]);
        assert_eq!(terms("mcp-gateway"), vec!["mcp", "gateway"]);
        assert_eq!(terms("mcp_gateway"), vec!["mcp", "gateway"]);
    }

    /// An acronym run followed by a word splits before the final capital, so
    /// the acronym survives whole.
    #[test]
    fn test_terms_splits_acronym_runs_before_a_trailing_word() {
        assert_eq!(terms("JWKSKeyRotation"), vec!["jwk", "key", "rotation"]);
    }

    #[test]
    fn test_terms_drops_single_characters_and_bare_numbers() {
        assert_eq!(terms("a b 42 ok"), vec!["ok"]);
        assert_eq!(terms(""), Vec::<String>::new());
    }

    /// Singular and plural must land on the same term, or a plan saying
    /// "tokens" never reaches a rule saying "token".
    #[test]
    fn test_terms_folds_plurals_onto_the_singular() {
        assert_eq!(terms("tokens"), terms("token"));
        assert_eq!(terms("policies"), terms("policy"));
        assert_eq!(terms("classes"), terms("class"));
    }

    /// The fold must not chew words that merely end in `s`.
    #[test]
    fn test_singularize_leaves_non_plurals_alone() {
        for word in ["access", "status", "analysis", "bus", "class"] {
            assert_eq!(singularize(word), word, "mangled: {word}");
        }
    }

    #[test]
    fn test_stopwords_are_sorted_for_binary_search() {
        let mut sorted = STOPWORDS.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, STOPWORDS, "STOPWORDS must stay sorted");
        assert!(is_stopword("the"));
        assert!(!is_stopword("token"));
    }

    // ── path shape ───────────────────────────────────────────────────────

    #[test]
    fn test_is_path_like_accepts_paths_and_source_files() {
        assert!(is_path_like("apps/actual/lib/oauth/"));
        assert!(is_path_like("registry.py"));
        assert!(is_path_like("packages/*/src"));
    }

    /// The discriminating case: a grep pattern must never be read as a path.
    #[test]
    fn test_is_path_like_rejects_patterns_flags_and_urls() {
        for token in [
            "signInWithPassword",
            "@dataclass",
            "jwt\\.sign.*RS256",
            "-r",
            "--include=*.ts",
            "https://example.com/x",
            "class.*Input(BaseModel)|other",
            "process.env.OAUTH_TOKEN_ISSUER",
            "",
        ] {
            assert!(!is_path_like(token), "accepted a non-path: {token}");
        }
    }

    #[test]
    fn test_normalize_path_turns_a_directory_into_a_recursive_glob() {
        assert_eq!(
            normalize_path("apps/actual/lib/oauth/").unwrap().pattern,
            "apps/actual/lib/oauth/**"
        );
        assert_eq!(
            normalize_path("./backend/db").unwrap().pattern,
            "backend/db/**"
        );
    }

    #[test]
    fn test_normalize_path_leaves_files_and_wildcards_alone() {
        assert_eq!(
            normalize_path("lib/auth.ts").unwrap().pattern,
            "lib/auth.ts"
        );
        assert_eq!(
            normalize_path("packages/*/src").unwrap().pattern,
            "packages/*/src"
        );
    }

    #[test]
    fn test_normalize_path_strips_shell_escapes() {
        assert_eq!(
            normalize_path("web/app/\\(public\\)").unwrap().pattern,
            "web/app/(public)/**"
        );
    }

    #[test]
    fn test_normalize_path_rejects_degenerate_operands() {
        assert!(normalize_path(".").is_none());
        assert!(normalize_path("..").is_none());
        assert!(normalize_path("/").is_none());
    }

    #[test]
    fn test_literal_segments_stop_at_the_first_wildcard() {
        let glob = PathGlob {
            pattern: "apps/actual/lib/oauth/**".to_string(),
        };
        assert_eq!(
            glob.literal_segments(),
            vec!["apps", "actual", "lib", "oauth"]
        );
        let wild = PathGlob {
            pattern: "packages/*/src".to_string(),
        };
        assert_eq!(wild.literal_segments(), vec!["packages"]);
    }

    fn glob(pattern: &str) -> PathGlob {
        PathGlob {
            pattern: pattern.to_string(),
        }
    }

    /// `{ts,tsx}` is two glob-crate patterns, not one that compiles as
    /// literals and then declines every real file.
    #[test]
    fn test_brace_lists_expand_into_glob_crate_patterns() {
        assert_eq!(
            glob("app/lib/*-screen.{ts,tsx}").alternatives(),
            vec!["app/lib/*-screen.ts", "app/lib/*-screen.tsx"]
        );
        assert_eq!(
            glob("app/{lib,hooks}/*.{ts,tsx}").alternatives(),
            vec![
                "app/lib/*.ts",
                "app/lib/*.tsx",
                "app/hooks/*.ts",
                "app/hooks/*.tsx"
            ]
        );
        assert_eq!(glob("{a,{b,c}}").alternatives(), vec!["a", "b", "c"]);
        assert_eq!(
            glob("app/lib/*-screen.ts").alternatives(),
            vec!["app/lib/*-screen.ts"]
        );
        assert!(glob("app/lib/{ts").alternatives().is_empty());
    }

    /// Matching expands first, so a brace list answers about the files the
    /// author named, and a sibling it declined stays declined.
    #[test]
    fn test_matcher_expands_a_brace_list_before_compiling() {
        let answer = |pattern: &str, path: &str| glob(pattern).matcher().map(|m| m(path));
        let screens = "app/lib/*-screen.{ts,tsx}";
        assert_eq!(answer(screens, "app/lib/stats-screen.ts"), Some(true));
        assert_eq!(answer(screens, "app/lib/stats-screen.tsx"), Some(true));
        assert_eq!(answer(screens, "app/lib/apiAuth.ts"), Some(false));
        assert_eq!(
            answer("app/lib/*-screen.ts", "app/lib/stats-screen.ts"),
            Some(true)
        );
        assert_eq!(answer("app/lib/{ts", "app/lib/ts"), None);
        // `**` must be its own path component; `glob::Pattern` rejects `**a`.
        assert_eq!(answer("app/**a", "app/a"), None);
    }

    // ── shell tokenizing ─────────────────────────────────────────────────

    #[test]
    fn test_shell_commands_honours_quotes_and_whitespace() {
        assert_eq!(
            shell_commands(r#"grep -r "a b" dir/"#),
            vec![vec!["grep", "-r", "a b", "dir/"]]
        );
    }

    /// A pipeline must not hand the next command the previous one's operands.
    #[test]
    fn test_shell_commands_splits_on_pipelines_and_lists() {
        assert_eq!(
            shell_commands("grep -r x dir/ | wc -l"),
            vec![vec!["grep", "-r", "x", "dir/"], vec!["wc", "-l"]]
        );
        assert_eq!(
            shell_commands("test -d a && echo ok"),
            vec![vec!["test", "-d", "a"], vec!["echo", "ok"]]
        );
    }

    #[test]
    fn test_shell_commands_ignores_a_leading_comment() {
        assert!(shell_commands("# Verify RS256 usage").is_empty());
    }

    #[test]
    fn test_shell_commands_stops_at_a_redirection() {
        assert_eq!(
            shell_commands("grep -r x dir/ > out.txt"),
            vec![vec!["grep", "-r", "x", "dir/"]]
        );
    }

    // ── verify extraction ────────────────────────────────────────────────

    /// The load-bearing case: grep's first bare operand is the pattern, and
    /// only what follows is a path.
    #[test]
    fn test_globs_from_verify_skips_the_grep_pattern() {
        assert_eq!(
            patterns(
                r#"grep -r "jwt\.sign.*RS256" apps/actual/lib/oauth/ apps/actual/lib/github/"#
            ),
            vec!["apps/actual/lib/oauth/**", "apps/actual/lib/github/**"]
        );
    }

    /// With `-e`, the pattern is already supplied, so the first bare operand
    /// is a path rather than a second pattern.
    #[test]
    fn test_globs_from_verify_handles_an_explicit_pattern_flag() {
        assert_eq!(
            patterns("grep -r -e RS256 services/auth/"),
            vec!["services/auth/**"]
        );
    }

    #[test]
    fn test_globs_from_verify_reads_include_filters_as_extensions() {
        let (globs, extensions) =
            globs_from_verify(r#"grep -r "x" web/lib --include="*.ts" --include=*.tsx"#);
        assert_eq!(
            globs.iter().map(|g| &g.pattern).collect::<Vec<_>>(),
            vec!["web/lib/**"]
        );
        assert_eq!(extensions, vec!["*.ts", "*.tsx"]);
    }

    /// An option that consumes its argument must not let that argument be read
    /// as a path.
    #[test]
    fn test_globs_from_verify_skips_option_arguments() {
        assert_eq!(
            patterns("grep -r --exclude-dir node_modules/ pat src/"),
            vec!["src/**"]
        );
    }

    #[test]
    fn test_globs_from_verify_reads_find_paths_and_name_globs() {
        let (globs, extensions) = globs_from_verify("find infra/terraform -name '*.tf'");
        assert_eq!(globs[0].pattern, "infra/terraform/**");
        assert_eq!(extensions, vec!["*.tf"]);
    }

    #[test]
    fn test_globs_from_verify_reads_file_tests() {
        assert_eq!(
            patterns("test -f .terraform.lock.hcl"),
            vec![".terraform.lock.hcl"]
        );
        assert_eq!(
            patterns("test -d backend/db/ && echo ok"),
            vec!["backend/db/**"]
        );
    }

    /// Unrecognized commands fall back to taking every path-shaped token,
    /// which is how the corpus's `python -c "... open('x/y.py') ..."` lines are
    /// read.
    #[test]
    fn test_globs_from_verify_falls_back_for_unknown_commands() {
        assert_eq!(
            patterns("python -c \"open('services/gateway/routing/registry.py').read()\""),
            vec!["services/gateway/routing/registry.py"]
        );
    }

    #[test]
    fn test_globs_from_verify_deduplicates_across_lines() {
        assert_eq!(patterns("grep -r a src/\ngrep -r b src/"), vec!["src/**"]);
    }

    #[test]
    fn test_globs_from_verify_on_an_empty_body() {
        assert!(patterns("").is_empty());
        assert!(patterns("echo hello").is_empty());
    }

    // ── prose extraction ─────────────────────────────────────────────────

    #[test]
    fn test_globs_from_prose_reads_a_directory_in_a_sentence() {
        let globs = globs_from_prose(
            "These rules are ALWAYS ACTIVE for activities in `backend/workers/activities/`, and their models.",
        );
        assert_eq!(
            globs.iter().map(|g| &g.pattern).collect::<Vec<_>>(),
            vec!["backend/workers/activities/**"]
        );
    }

    /// Prose paths must carry a slash: a bare filename in a sentence is an
    /// example, not a scope.
    #[test]
    fn test_globs_from_prose_ignores_bare_words_and_filenames() {
        assert!(globs_from_prose("These rules apply to auth.ts and tokens.").is_empty());
        assert!(globs_from_prose("no paths at all here").is_empty());
    }

    /// A brace list is one pattern, not two. Splitting prose on every comma
    /// turned `app/lib/*-screen.{ts,tsx}` into `app/lib/*-screen.{ts` plus a
    /// stray `tsx}`: a glob that compiles to nothing, whose literal prefix is
    /// still `app/lib`. The verify-block tokenizer already treats a comma as
    /// escapable inside a path; this is the prose side agreeing with it.
    #[test]
    fn test_globs_from_prose_keeps_a_brace_list_whole() {
        let globs =
            globs_from_prose("ALWAYS ACTIVE for all code matching: app/lib/*-screen.{ts,tsx}");
        assert_eq!(
            globs.iter().map(|g| &g.pattern).collect::<Vec<_>>(),
            vec!["app/lib/*-screen.{ts,tsx}"]
        );
    }

    /// An unclosed brace earlier in the prose must not glue later commas on.
    #[test]
    fn test_globs_from_prose_ignores_an_unclosed_brace_before_paths() {
        let globs = globs_from_prose("add an arm to match self { in src/a/b.rs, src/c/d.rs");
        assert_eq!(
            globs.iter().map(|g| &g.pattern).collect::<Vec<_>>(),
            vec!["src/a/b.rs", "src/c/d.rs"]
        );
    }

    /// Commas between separate paths still separate them.
    #[test]
    fn test_globs_from_prose_still_splits_a_comma_between_paths() {
        let globs = globs_from_prose("code under `app/hooks/`, `app/lib/`, and nowhere else");
        assert_eq!(
            globs.iter().map(|g| &g.pattern).collect::<Vec<_>>(),
            vec!["app/hooks/**", "app/lib/**"]
        );
    }

    #[test]
    fn test_globs_from_prose_trims_trailing_punctuation() {
        let globs = globs_from_prose("code in services/auth/oauth/.");
        assert_eq!(globs[0].pattern, "services/auth/oauth/**");
    }

    // ── slug ─────────────────────────────────────────────────────────────

    #[test]
    fn test_slug_terms_drops_the_trailing_content_hash() {
        assert_eq!(
            slug_terms("cross-cutting-access-tokens-include-e410"),
            vec!["cross", "cutting", "access", "token", "include"]
        );
    }

    /// The topic prefix is deliberately *kept*: which segments are topic is
    /// corpus-specific, and inverse document frequency neutralizes a
    /// ubiquitous one at index time without a rule here.
    #[test]
    fn test_slug_terms_keeps_the_topic_prefix() {
        assert!(slug_terms("cross-cutting-x-ab12").contains(&"cross".to_string()));
    }

    #[test]
    fn test_is_content_hash_requires_a_short_hex_run_with_a_letter() {
        assert!(is_content_hash("e410"));
        assert!(is_content_hash("0aee"));
        // All digits is a version or a number, not a hash.
        assert!(!is_content_hash("2024"));
        assert!(!is_content_hash("tokens"));
        assert!(!is_content_hash("ab"));
    }

    /// Rule files the context sync writes end in 16 hex characters (8 bytes of a
    /// SHA-256 that covers the ADR id), the one length every generated name uses.
    #[test]
    fn test_slug_terms_drops_a_16_hex_content_hash() {
        assert_eq!(
            slug_terms(
                "cross-cutting-activities-returning-validation-errors-pass-f7bf6500768f7b2f"
            ),
            vec![
                "cross",
                "cutting",
                "activity",
                "returning",
                "validation",
                "error",
                "pass"
            ]
        );
    }

    /// One 16-hex hash in about 1,800 has no letter; at that length it is still a
    /// hash, not a word or a version.
    #[test]
    fn test_is_content_hash_accepts_an_all_digit_16_hex_hash() {
        assert!(is_content_hash("f7bf6500768f7b2f"));
        assert!(is_content_hash("1234567890123456"));
        assert!(!is_content_hash("f7bf6500768f7b2f0"));
    }

    #[test]
    fn test_slug_terms_without_a_hash_segment() {
        assert_eq!(slug_terms("oauth-tokens"), vec!["oauth", "token"]);
    }

    // ── extract ──────────────────────────────────────────────────────────

    const DOC: &str = r#"# Adopt RS256 Signing: Access Tokens

These rules are ALWAYS ACTIVE for OAuth token issuance in `services/auth/oauth/`.

### Rules

- **R-A-001** MUST: sign with RS256.

### Verify

```bash
grep -r "jwt.sign" services/auth/jwks/ --include="*.ts"
```
"#;

    #[test]
    fn test_extract_collects_every_signal_from_a_document() {
        let doc = crate::rules::parse_rule_document(
            Path::new("/repo/.actual/rules/cross-cutting-access-tokens-e410.md"),
            DOC,
        )
        .unwrap();
        let signals = extract(&doc);

        // Verify operands and the prose path both land in `globs`.
        assert!(signals
            .globs
            .iter()
            .any(|g| g.pattern == "services/auth/jwks/**"));
        assert!(signals
            .globs
            .iter()
            .any(|g| g.pattern == "services/auth/oauth/**"));
        assert_eq!(signals.extensions, vec!["*.ts"]);
        assert!(signals.scope_terms.contains(&"oauth".to_string()));
        assert!(signals.title_terms.contains(&"rs".to_string()));
        assert!(signals.slug_terms.contains(&"token".to_string()));
        // Path segments become terms so a worded plan reaches a path-only rule.
        assert!(signals.path_terms.contains(&"oauth".to_string()));
        assert!(signals.path_terms.contains(&"jwk".to_string()));
    }

    #[test]
    fn test_extract_on_a_document_with_no_verify_or_scope() {
        let doc = crate::rules::parse_rule_document(
            Path::new("/repo/.actual/rules/bare.md"),
            "# T\n\n### Rules\n\n- **R-A-001** MUST: x.\n",
        )
        .unwrap();
        let signals = extract(&doc);
        assert!(signals.globs.is_empty());
        assert!(signals.extensions.is_empty());
        assert!(signals.scope_terms.is_empty());
        assert!(signals.path_terms.is_empty());
        assert_eq!(signals.slug_terms, vec!["bare"]);
        assert_eq!(signals, signals.clone());
    }

    // ── v2 declared paths ────────────────────────────────────────────────

    const V2_HEAD: &str = "---\nversion: 2\nname: fin-1234\nmetadata:\n  actual:\n    adr_id: a\n  scope:\n    root: .\n    paths:\n      - src/finance/**\n      - \"!src/finance/**/*.test.ts\"\n---\n\n";

    const V2_BODY: &str = "# Finance\n\nScope: applies to `src/finance/**`; excludes `!src/finance/**/*.test.ts`. These rules govern `lib/legacy/` code.\n\n### Rules\n\n- **R-F-001** MUST: x.\n\n### Verify\n\n```bash\ngrep -r x services/other/ --include=\"*.ts\"\n```\n";

    fn doc_from(text: &str) -> crate::rules::RuleDocument {
        crate::rules::parse_rule_document(Path::new("/repo/.actual/rules/fin-1234.md"), text)
            .unwrap()
    }

    #[test]
    fn test_v2_declared_paths_split_into_includes_and_excludes() {
        let signals = extract(&doc_from(&format!("{V2_HEAD}{V2_BODY}")));
        let globs: Vec<&str> = signals.globs.iter().map(|g| g.pattern.as_str()).collect();
        let excludes: Vec<&str> = signals
            .excludes
            .iter()
            .map(|g| g.pattern.as_str())
            .collect();
        assert_eq!(globs, vec!["src/finance/**"]);
        assert_eq!(excludes, vec!["src/finance/**/*.test.ts"]);
        assert!(globs.iter().all(|g| !g.starts_with('!')));
    }

    #[test]
    fn test_v2_declared_paths_replace_verify_and_prose_globs() {
        let signals = extract(&doc_from(&format!("{V2_HEAD}{V2_BODY}")));
        let globs: Vec<&str> = signals.globs.iter().map(|g| g.pattern.as_str()).collect();
        assert!(!globs.contains(&"services/other/**"), "{globs:?}");
        assert!(!globs.contains(&"lib/legacy/**"), "{globs:?}");
        // Extensions still come from Verify, and the Scope line still feeds terms.
        assert_eq!(signals.extensions, vec!["*.ts"]);
        assert!(signals.scope_terms.contains(&"finance".to_string()));
    }

    #[test]
    fn test_excluded_paths_contribute_no_scope_terms() {
        let signals = extract(&doc_from(&format!("{V2_HEAD}{V2_BODY}")));
        assert!(signals.scope_terms.contains(&"finance".to_string()));
        for word in ["test", "ts"] {
            assert!(
                !signals.scope_terms.contains(&word.to_string()),
                "{word} leaked from the exclude: {:?}",
                signals.scope_terms
            );
        }
    }

    #[test]
    fn test_unusual_roots_are_normalized_to_clean_segments() {
        for (raw, want) in [
            ("./packages/web/", "packages/web"),
            ("/packages/web", "packages/web"),
            ("packages//web", "packages/web"),
            ("packages/./web", "packages/web"),
            ("", "."),
            ("/", "."),
            ("../outside", "."),
            ("packages/../..", "."),
        ] {
            assert_eq!(normalize_root(Some(raw)), want, "{raw:?}");
        }
        assert_eq!(normalize_root(None), ".");
    }

    #[test]
    fn test_v2_without_paths_keeps_verify_and_prose_globs() {
        let head = "---\nversion: 2\nmetadata:\n  scope:\n    root: .\n---\n\n";
        let signals = extract(&doc_from(&format!("{head}{V2_BODY}")));
        let globs: Vec<&str> = signals.globs.iter().map(|g| g.pattern.as_str()).collect();
        assert!(globs.contains(&"services/other/**"), "{globs:?}");
        assert!(globs.contains(&"lib/legacy/**"), "{globs:?}");
        assert!(signals.excludes.is_empty());
    }

    #[test]
    fn test_v2_with_only_excludes_reads_no_glob_from_the_restated_exclude() {
        let head = "---\nversion: 2\nmetadata:\n  scope:\n    root: .\n    paths:\n      - \"!src/finance/**/*.test.ts\"\n---\n\n";
        let body = "# Finance\n\nScope: excludes `!src/finance/**/*.test.ts`.\n\n### Rules\n\n- **R-F-001** MUST: x.\n";
        let signals = extract(&doc_from(&format!("{head}{body}")));
        // No include paths, so the header stands for its whole root.
        let globs: Vec<&str> = signals.globs.iter().map(|g| g.pattern.as_str()).collect();
        assert_eq!(globs, vec!["**"]);
        assert_eq!(signals.excludes.len(), 1);
    }

    #[test]
    fn test_v1_derivation_is_unchanged_by_the_scope_line() {
        let signals = extract(&doc_from(V2_BODY));
        let globs: Vec<&str> = signals.globs.iter().map(|g| g.pattern.as_str()).collect();
        assert!(globs.contains(&"services/other/**"), "{globs:?}");
        assert!(globs.contains(&"src/finance/**"), "{globs:?}");
        assert!(globs.contains(&"lib/legacy/**"), "{globs:?}");
        assert!(globs.iter().all(|g| !g.starts_with('!')), "{globs:?}");
        assert!(signals.excludes.is_empty());
    }

    #[test]
    fn test_prose_never_yields_an_exclude_as_an_include() {
        let found = globs_from_prose("Applies to `src/a/**` excluding `!src/a/gen/**`.");
        let patterns: Vec<&str> = found.iter().map(|g| g.pattern.as_str()).collect();
        assert_eq!(patterns, vec!["src/a/**"]);
    }

    /// A brace list that would expand to 2^n alternatives is refused rather
    /// than built. Twenty `{a,b}` pairs is 100 bytes of input and 1 048 576
    /// strings if nothing stops it; a rule file is untrusted input.
    #[test]
    fn test_expand_braces_refuses_an_exponential_pattern() {
        let pattern = "{a,b}".repeat(20);
        assert_eq!(pattern.len(), 100);
        assert!(
            expand_braces_bounded(&pattern).is_none(),
            "a 2^20 expansion must be refused, not built"
        );
    }

    /// Brace lists that end in an unbalanced `{` never produce an alternative,
    /// so a limit on alternatives alone never fires; walking every branch of
    /// seven 10-choice lists before giving up is 10^7 steps (k^7 grows without
    /// bound in k). Refused at the first branch instead, with the same empty
    /// answer as before.
    #[test]
    fn test_expand_braces_refuses_an_unbalanced_tail_without_walking_it() {
        let list = format!("{{{}}}", ["x"; 10].join(","));
        let pattern = format!("{}{{", list.repeat(7));
        assert!(pattern.len() <= MAX_BRACE_PATTERN_BYTES);
        let started = std::time::Instant::now();
        assert!(expand_braces_bounded(&pattern).is_none());
        assert!(glob(&pattern).alternatives().is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    /// Every alternative is about as long as its pattern, so a long pattern
    /// times 4096 alternatives is refused before anything is built. A long
    /// pattern without a brace list is still itself.
    #[test]
    fn test_expand_braces_refuses_a_long_braced_pattern() {
        let tail = "x".repeat(MAX_BRACE_PATTERN_BYTES);
        assert!(expand_braces_bounded(&format!("{{a,b}}{tail}")).is_none());
        assert_eq!(
            expand_braces_bounded(&tail).expect("no braces"),
            vec![tail.clone()]
        );
    }

    /// Nesting past the depth limit is refused for the same reason.
    #[test]
    fn test_expand_braces_refuses_deep_nesting() {
        let mut pattern = String::new();
        for _ in 0..(MAX_BRACE_DEPTH + 2) {
            pattern.push_str("{a,");
        }
        pattern.push('a');
        for _ in 0..(MAX_BRACE_DEPTH + 2) {
            pattern.push('}');
        }
        assert!(expand_braces_bounded(&pattern).is_none());
    }

    /// An ordinary author-facing glob still expands, and expands to what it did
    /// before the limits existed.
    #[test]
    fn test_expand_braces_keeps_ordinary_patterns() {
        let expanded = expand_braces_bounded("app/{lib,hooks}/*.{ts,tsx}").expect("expands");
        assert_eq!(
            expanded,
            vec![
                "app/lib/*.ts",
                "app/lib/*.tsx",
                "app/hooks/*.ts",
                "app/hooks/*.tsx",
            ]
        );
    }

    /// A pattern at exactly the alternative ceiling still expands: the limit is
    /// a ceiling, not an off-by-one.
    ///
    /// Four choices over six pairs is 4^6 = 4096 alternatives at depth 6, so it
    /// exercises the alternative limit without touching the depth limit. A
    /// `{a,b}` pair cannot reach 4096 inside the depth limit at all — twelve of
    /// them would be depth 12 — which is why this uses four choices.
    #[test]
    fn test_expand_braces_allows_the_ceiling() {
        let pattern = "{a,b,c,d}".repeat(6);
        let expanded = expand_braces_bounded(&pattern).expect("4096 fits");
        assert_eq!(expanded.len(), MAX_BRACE_ALTERNATIVES);
    }

    /// One alternative past the ceiling is refused. Four choices over seven
    /// pairs is 4^7 = 16384, still inside the depth limit, so this is the
    /// alternative limit firing and not the depth limit.
    #[test]
    fn test_expand_braces_refuses_past_the_ceiling() {
        let pattern = "{a,b,c,d}".repeat(7);
        assert!(
            expand_braces_bounded(&pattern).is_none(),
            "4^7 = 16384 must be refused"
        );
    }
}
