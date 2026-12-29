//! A decision doc in another format turned into a Context File, for
//! `actual adr normalize`.
//!
//! # Design
//!
//! Conversion runs in tiers, so most files need neither a model nor a person:
//!
//! 1. [`read`] maps what a known layout already says. A Context File, a
//!    Nygard ADR (Status / Context / Decision / Consequences), a MADR
//!    (front matter, Context and Problem Statement, Decision Outcome …) and
//!    adr-bot's layout (`## Policies`) all map without a model: a decision
//!    line with an upper-case RFC-2119 keyword is a policy, and so is every
//!    bullet under a `## Policies` heading (at MUST, as Actual AI reads a
//!    policy with no level).
//! 2. When that finds no policy — a decision written as prose — a model
//!    fills the gaps. Its answer, or one an agent wrote (`--extracted`), is an
//!    [`Extraction`] laid over what [`read`] found, and so are a person's
//!    answers (`--answers`).
//! 3. [`plan`] turns the result into a decision, or into the questions that
//!    are still open: is this a decision at all, which policies, governing or
//!    draft, which paths. With no person to ask (`--yes`), each open question
//!    takes the safe answer: the decision is written as a draft, which no
//!    check reads, and a file with no policy is not written.
//!
//! Nothing the author wrote is lost. Sections the Context File has no place
//! for are carried over after it, verbatim, under their own headings; a
//! heading the Context File parser reads (such as `Decision`) is renamed
//! `Original Decision` so it doesn't shadow the converted one. A decision
//! section's `###` sub-sections (MADR's `Consequences` and `Confirmation`
//! under `Decision Outcome`) map as their own sections would, front matter
//! keys nothing reads (MADR's `consulted`, `informed`) are carried as a
//! `Front Matter` section, and neutral consequences, which the Context File
//! has no list for, as `Neutral Consequences`. A section a list would
//! flatten (a code block, a table, a sub-heading) is carried whole, and so
//! are a status that says more than its word (`Original Status`) and a date
//! that can't be read as one (`Original Date`).

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::adr::context_file::{
    h1_title, h2_heading, js_trim, split_lines, Consequences, ContextFile, Policy,
};
use crate::adr::files::{header_yaml, split_header};
use crate::adr::pair::rule_spelling;
use crate::adr::save_check::check_document;
use crate::rules::types::{retired_status, RuleLevel};

/// The note [`plan`] gives a decision it drafts because a model or an agent
/// wrote its policies. `normalize` gives no second note saying the same.
pub const MODEL_POLICIES_DRAFTED: &str =
    "The policies were extracted by a model, so it is a draft.";

/// The fields a conversion settles. Every one is optional: [`read`] fills
/// what the file says, a model or an agent fills the rest, and a person's
/// answers override both. The same shape is what `--extracted` and
/// `--answers` take for each file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Extraction {
    /// Whether the file records a decision at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_adr: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// As the file says it (`Accepted`, `Proposed` …) or as the header
    /// takes it (`accepted`, `draft` …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deciders: Option<String>,
    /// `YYYY-MM-DD`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Vec<String>>,
    /// Each as `LEVEL: statement`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policies: Option<Vec<String>>,
    /// Globs from the repository root; `!` excludes; empty for the whole
    /// repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Vec<String>>,
    /// Fields the extractor isn't sure of: `is_adr`, `status`, `policies`
    /// or `scope`. Each is asked about.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub uncertain: Vec<String>,
    /// For a possible duplicate: write it anyway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_duplicate: Option<bool>,
    /// The scope is a model's or an agent's inference, not the file's or a
    /// person's, so [`plan`] checks it. Never read from or written to JSON.
    #[serde(skip)]
    pub scope_inferred: bool,
    /// The policies are a model's or an agent's reading of the prose, not the
    /// file's or a person's, so [`plan`] asks unless `--yes` was given.
    /// Never read from or written to JSON.
    #[serde(skip)]
    pub policies_inferred: bool,
}

impl Extraction {
    /// `self` with every field `top` sets replaced by it. A field `top` sets
    /// is no longer uncertain, unless `top` says so itself.
    pub fn overlay(&self, top: &Extraction) -> Extraction {
        fn pick<T: Clone>(top: &Option<T>, base: &Option<T>) -> Option<T> {
            top.clone().or_else(|| base.clone())
        }
        let set = [
            ("is_adr", top.is_adr.is_some()),
            ("status", top.status.is_some()),
            ("policies", top.policies.is_some()),
            ("scope", top.scope.is_some()),
        ];
        let mut uncertain: Vec<String> = self
            .uncertain
            .iter()
            .filter(|field| !set.iter().any(|(name, is_set)| *is_set && name == field))
            .cloned()
            .collect();
        for field in &top.uncertain {
            if !uncertain.contains(field) {
                uncertain.push(field.clone());
            }
        }
        Extraction {
            is_adr: pick(&top.is_adr, &self.is_adr),
            title: pick(&top.title, &self.title),
            status: pick(&top.status, &self.status),
            deciders: pick(&top.deciders, &self.deciders),
            date: pick(&top.date, &self.date),
            context: pick(&top.context, &self.context),
            policies: pick(&top.policies, &self.policies),
            scope: pick(&top.scope, &self.scope),
            rationale: pick(&top.rationale, &self.rationale),
            uncertain,
            keep_duplicate: pick(&top.keep_duplicate, &self.keep_duplicate),
            scope_inferred: if top.scope.is_some() {
                top.scope_inferred
            } else {
                self.scope_inferred
            },
            policies_inferred: if top.policies.is_some() {
                top.policies_inferred
            } else {
                self.policies_inferred
            },
        }
    }

    pub fn is_uncertain(&self, field: &str) -> bool {
        self.uncertain.iter().any(|f| f == field)
    }

    /// Whether the policies need a model: none were found.
    pub fn needs_model(&self) -> bool {
        self.policies.as_ref().is_none_or(Vec::is_empty)
    }
}

/// What [`read`] found in a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Read {
    /// The fields the file's layout gives.
    pub found: Extraction,
    pub consequences: Option<Consequences>,
    pub references: Vec<String>,
    /// Sections carried over after the Context File, as `(heading, body)`.
    pub carried: Vec<(String, String)>,
}

/// A heading's text, lowered, without a leading `3.` and a trailing `:`.
fn heading_key(heading: &str) -> String {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\d+[.)]?\s+").expect("valid regex"));
    let lowered = js_trim(heading).to_lowercase();
    let unnumbered = NUMBER.replace(&lowered, "");
    unnumbered.trim_end_matches(':').trim().to_string()
}

/// Headings the Context File parser reads; a carried section with one of
/// these is renamed so it doesn't shadow the converted section.
const PARSER_KEYS: &[&str] = &[
    "context",
    "decision",
    "policy block",
    "rationale",
    "consequences",
    "references",
];

const CONTEXT_KEYS: &[&str] = &[
    "context",
    "context and problem statement",
    "problem statement",
    "problem",
    "background",
];
const DECISION_KEYS: &[&str] = &[
    "decision",
    "decisions",
    "decision outcome",
    "policy block",
    "policies",
    "policy",
    "rules",
];
/// Decision headings whose every bullet is a policy, leveled or not.
const POLICY_LIST_KEYS: &[&str] = &["policies", "policy", "rules", "policy block"];
const RATIONALE_KEYS: &[&str] = &["rationale", "decision drivers", "justification"];
const CONSEQUENCE_KEYS: &[&str] = &[
    "consequences",
    "instructions",
    "positive consequences",
    "negative consequences",
];
const REFERENCE_KEYS: &[&str] = &["references", "links", "see also", "related"];

/// An upper-case RFC-2119 keyword, the longer spellings first.
static RFC_KEYWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(MUST NOT|MUST|SHALL NOT|SHALL|SHOULD NOT|SHOULD|NOT RECOMMENDED|RECOMMENDED|REQUIRED|MAY|OPTIONAL)\b",
    )
    .expect("valid regex")
});

/// A list marker or a rule id at the start of a line.
static MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[-*+]\s+|\d+[.)]\s+)?(?:\*\*R-[A-Za-z0-9-]+\*\*\s*)?").expect("valid regex")
});

/// An ADR number before a title: `ADR-0003:`, `7.`, `0007 -`.
static TITLE_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:adr[-\s]?)?\d+\s*[.:)\-]?\s+").expect("valid regex"));

/// A title without the ADR number before it, as `normalize` writes it:
/// `ADR-0003: Cache sessions` is `Cache sessions`.
pub fn title_without_number(title: &str) -> String {
    TITLE_NUMBER.replace(title, "").trim().to_string()
}

/// `line` without its list marker, and whether it had one.
fn unmarked(line: &str) -> (&str, bool) {
    let line = js_trim(line);
    let marker = MARKER.find(line).map_or(0, |found| found.end());
    (js_trim(&line[marker..]), marker > 0)
}

/// A decision line as a policy: one with an upper-case RFC-2119 keyword, or
/// any bullet under a heading that lists policies (at MUST). The keyword is
/// dropped when it leads the line (`MUST: x`), and the whole sentence kept
/// when it doesn't (`Services MUST use x`).
fn policy_line(line: &str) -> Option<String> {
    let (text, _) = unmarked(line);
    let keyword = RFC_KEYWORD.find(text)?.as_str();
    let level = RuleLevel::split_prefix(keyword).map(|(level, _)| level)?;
    let statement = RuleLevel::split_prefix(text)
        .filter(|_| text.starts_with(keyword))
        .map_or(text, |(_, rest)| rest);
    Some(format!("{}: {statement}", rule_spelling(level)))
}

/// A section's items: each non-empty line without its list marker. A
/// section with [`structure`] is carried instead, since items would lose it.
fn items(body: &str) -> Vec<String> {
    split_lines(body)
        .map(|line| unmarked(line).0)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .collect()
}

/// A Markdown heading: one to six `#`, then a space or the line's end. A
/// line such as `#482 timed out` is not one.
fn is_heading(line: &str) -> bool {
    static HEADING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^#{1,6}(?:\s|$)").expect("valid regex"));
    HEADING.is_match(js_trim(line))
}

/// Whether `body` holds what a list of items can't keep: a fenced block, a
/// table or a sub-heading.
fn structure(body: &str) -> bool {
    split_lines(body).any(|line| {
        let line = js_trim(line);
        line.starts_with("```")
            || line.starts_with("~~~")
            || line.starts_with('|')
            || is_heading(line)
    })
}

/// Whether a status says more than its one word, such as `Superseded by
/// ADR-0009` or `Accepted on 2019-03-02`, so the words would be lost.
fn says_more(status: &str) -> bool {
    let (text, _) = unmarked(status);
    js_trim(text)
        .trim_end_matches('.')
        .contains(char::is_whitespace)
}

/// A date as `YYYY-MM-DD`, from the spellings ADRs use: `2019-03-02`,
/// `2019/03/02`, `March 2, 2019`, `2 March 2019` and their short months.
/// `None` for anything else, which is carried as written.
pub fn iso_date(text: &str) -> Option<String> {
    const FORMATS: &[&str] = &[
        "%Y-%m-%d",
        "%Y/%m/%d",
        "%Y.%m.%d",
        "%B %d, %Y",
        "%b %d, %Y",
        "%B %d %Y",
        "%b %d %Y",
        "%d %B %Y",
        "%d %b %Y",
    ];
    let text = js_trim(text);
    FORMATS
        .iter()
        .find_map(|format| chrono::NaiveDate::parse_from_str(text, format).ok())
        .map(|date| date.format("%Y-%m-%d").to_string())
}

/// A bullet under a policy-list heading with no keyword, at MUST.
fn unleveled_policy(line: &str) -> Option<String> {
    let (text, bulleted) = unmarked(line);
    (bulleted && !text.is_empty()).then(|| format!("MUST: {text}"))
}

/// The status a header takes for what a file says: `accepted`, `draft`,
/// `superseded`, `deprecated` or `rejected`; `None` when it says nothing this
/// recognises.
pub fn header_status(said: &str) -> Option<&'static str> {
    let lowered = js_trim(said).to_lowercase();
    let (word, _) = unmarked(&lowered);
    let word = word
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .find(|w| !w.is_empty())?;
    Some(match word {
        "accepted"
        | "approved"
        | "adopted"
        | "decided"
        | "active"
        | "implemented"
        | "created-from-user"
        | "created-from-suggestion"
        | "updated" => "accepted",
        w if crate::rules::types::is_draft_status(w) => "draft",
        // adr-tools spells it `Superceded`.
        "superseded" | "superceded" => "superseded",
        "deprecated" | "retired" | "obsolete" => "deprecated",
        "rejected" | "declined" | "abandoned" => "rejected",
        _ => return None,
    })
}

/// Front matter keys [`front_matter`] reads into the decision.
const FRONT_MATTER_READ: &[&str] = &["title", "status", "date", "deciders", "decision-makers"];
/// Keys of a decision header, which the new header replaces.
const HEADER_KEYS: &[&str] = &["version", "name", "description", "metadata"];

/// Front matter fields a MADR or a hand-written ADR may carry (MADR 3 names
/// its deciders `deciders`, MADR 4 `decision-makers`), and the status a
/// broken decision header still names. Every other key is returned as a
/// section to carry, since the new header replaces the front matter.
fn front_matter(header: &str) -> (Extraction, Option<(String, String)>) {
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(&header_yaml(header)) else {
        return (Extraction::default(), None);
    };
    let text = |v: &serde_yaml::Value| match v {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Sequence(items) => Some(
            items
                .iter()
                .filter_map(serde_yaml::Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        _ => None,
    };
    let found = Extraction {
        title: text(&value["title"]),
        status: text(&value["status"]).or_else(|| text(&value["metadata"]["actual"]["status"])),
        date: text(&value["date"]),
        deciders: text(&value["deciders"]).or_else(|| text(&value["decision-makers"])),
        ..Extraction::default()
    };
    (found, unread_front_matter(&value))
}

/// The front matter keys nothing reads, such as MADR's `consulted` and
/// `informed`, as a `Front Matter` section: a `- key: value` line each, or
/// the YAML itself when a value is nested. Empty values are left out, and so
/// are a decision header's own keys.
fn unread_front_matter(value: &serde_yaml::Value) -> Option<(String, String)> {
    use serde_yaml::Value;
    let mapping = value.as_mapping()?;
    let decision_header = mapping.contains_key("metadata");
    let unread = |key: &Value| {
        key.as_str().is_none_or(|key| {
            !FRONT_MATTER_READ.contains(&key) && !(decision_header && HEADER_KEYS.contains(&key))
        })
    };
    let empty = |value: &Value| match value {
        Value::Null => true,
        Value::String(s) => js_trim(s).is_empty(),
        Value::Sequence(items) => items.is_empty(),
        _ => false,
    };
    let rest: serde_yaml::Mapping = mapping
        .iter()
        .filter(|(key, value)| unread(key) && !empty(value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if rest.is_empty() {
        return None;
    }
    fn scalar(value: &Value) -> Option<String> {
        match value {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }
    let flat = |value: &Value| {
        scalar(value).or_else(|| {
            let items: Option<Vec<String>> = value.as_sequence()?.iter().map(scalar).collect();
            items.map(|items| items.join(", "))
        })
    };
    let lines: Option<Vec<String>> = rest
        .iter()
        .map(|(key, value)| Some(format!("- {}: {}", scalar(key)?, flat(value)?)))
        .collect();
    let body = match lines {
        Some(lines) => lines.join("\n"),
        None => format!(
            "```yaml\n{}```",
            serde_yaml::to_string(&rest).unwrap_or_default()
        ),
    };
    Some(("Front Matter".to_string(), body))
}

/// The preamble's `Label:` field, with an optional list marker before it.
pub(crate) fn preamble_label<'a>(line: &'a str, label: &str) -> Option<&'a str> {
    let (text, _) = unmarked(line);
    let head = text.get(..label.len())?;
    head.eq_ignore_ascii_case(label)
        .then(|| js_trim(text[label.len()..].trim_start_matches(':')))
}

/// Read what a decision doc's layout says. `text` is the whole file.
pub fn read(text: &str) -> Read {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = Read::default();
    let (mut found, body) = match split_header(text) {
        Some((header, body)) => {
            let (found, unread) = front_matter(header);
            out.carried.extend(unread);
            (found, body)
        }
        None => (Extraction::default(), text),
    };

    let mut preamble: Vec<&str> = Vec::new();
    let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in split_lines(body) {
        match h2_heading(line).map(js_trim).filter(|h| !h.is_empty()) {
            Some(heading) => sections.push((heading, Vec::new())),
            None => match sections.last_mut() {
                Some((_, lines)) => lines.push(line),
                None => preamble.push(line),
            },
        }
    }

    // The preamble: the title, its fields, and any prose, which is context.
    let preamble_text = preamble.join("\n");
    if let Some(title) = h1_title(&preamble_text) {
        found.title = Some(title_without_number(title));
    }
    let mut context: Vec<String> = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    for line in &preamble {
        let trimmed = js_trim(line);
        if h1_title(trimmed).is_some() || trimmed.starts_with("---") {
            continue;
        }
        if let Some(value) = preamble_label(line, "Status") {
            found.status.get_or_insert_with(|| value.to_string());
        } else if let Some(value) = preamble_label(line, "Date") {
            found.date.get_or_insert_with(|| value.to_string());
        } else if let Some(value) = preamble_label(line, "Deciders") {
            found.deciders.get_or_insert_with(|| value.to_string());
        } else {
            prose.push(line);
        }
    }
    let prose = js_trim(&prose.join("\n")).to_string();
    if structure(&prose) {
        out.carried.push(("Original Context".to_string(), prose));
    } else {
        context.extend(items(&prose));
    }

    let mut policies: Vec<String> = Vec::new();
    let mut scope: Vec<String> = Vec::new();
    let mut scope_partial = false;
    let mut rationale: Vec<String> = Vec::new();
    let mut neutral: Vec<String> = Vec::new();
    let mut status_carried = false;
    for (heading, lines) in sections {
        let key = heading_key(heading);
        let body = js_trim(&lines.join("\n")).to_string();
        let carry_as = |out: &mut Read, kept: String| {
            let renamed = if PARSER_KEYS.contains(&key.as_str()) {
                format!("Original {heading}")
            } else {
                heading.to_string()
            };
            out.carried.push((renamed, kept));
        };
        let k = key.as_str();
        let structured = structure(&body);
        if k == "status" {
            let mut said = lines.iter().map(|l| js_trim(l)).filter(|l| !l.is_empty());
            if let Some(line) = said.next() {
                found.status = Some(line.to_string());
                if says_more(line) || said.next().is_some() {
                    status_carried = true;
                    out.carried.push(("Original Status".to_string(), body));
                }
            }
        } else if structured
            && (CONTEXT_KEYS.contains(&k)
                || RATIONALE_KEYS.contains(&k)
                || REFERENCE_KEYS.contains(&k))
        {
            carry_as(&mut out, body);
        } else if CONTEXT_KEYS.contains(&k) {
            context.extend(items(&body));
        } else if DECISION_KEYS.contains(&k) {
            let decision = read_decision(&lines, POLICY_LIST_KEYS.contains(&k));
            policies.extend(decision.policies);
            context.extend(decision.context);
            scope.extend(decision.scope);
            scope_partial |= decision.scope_partial;
            rationale.extend(decision.rationale);
            for mapped in decision.consequences {
                add_consequences(&mut out, &mut neutral, mapped);
            }
            if let Some(kept) = decision.kept {
                carry_as(&mut out, kept);
            }
            out.carried.extend(decision.own_sections);
        } else if RATIONALE_KEYS.contains(&k) {
            rationale.extend(items(&body));
        } else if CONSEQUENCE_KEYS.contains(&k) {
            match consequences(&body) {
                Some(mapped) => add_consequences(&mut out, &mut neutral, mapped),
                None if !body.is_empty() => carry_as(&mut out, body),
                None => {}
            }
        } else if REFERENCE_KEYS.contains(&k) {
            out.references.extend(items(&body));
        } else {
            carry_as(&mut out, body);
        }
    }
    // A status or date the header can't hold all of is kept as written.
    if let Some(status) = found
        .status
        .as_deref()
        .filter(|s| !status_carried && says_more(s))
    {
        out.carried
            .push(("Original Status".to_string(), js_trim(status).to_string()));
    }
    if let Some(date) = found.date.clone() {
        match iso_date(&date) {
            Some(iso) => found.date = Some(iso),
            None => out
                .carried
                .push(("Original Date".to_string(), js_trim(&date).to_string())),
        }
    }
    if !neutral.is_empty() {
        let items: Vec<String> = neutral.iter().map(|item| format!("- {item}")).collect();
        out.carried
            .push(("Neutral Consequences".to_string(), items.join("\n")));
    }
    if !context.is_empty() {
        found.context = Some(context);
    }
    // A Policy Block that restates the Decision's policies gives each once.
    let mut seen: Vec<String> = Vec::new();
    policies.retain(|policy| {
        let key = policy
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let new = !seen.contains(&key);
        seen.push(key);
        new
    });
    if !policies.is_empty() {
        found.policies = Some(policies);
    }
    // The paths the scope lists name; asked about when an in-scope item
    // names none, since then they're only part of what the decision covers,
    // or, when no item names one, the whole repository would be a guess.
    if !scope.is_empty() {
        scope.dedup();
        found.scope = Some(scope);
    }
    if scope_partial {
        found.uncertain.push("scope".to_string());
    }
    if !rationale.is_empty() {
        found.rationale = Some(rationale);
    }
    out.found = found;
    out
}

/// A `### ` heading's text.
fn h3_heading(line: &str) -> Option<&str> {
    line.strip_prefix("###")
        .filter(|rest| rest.starts_with([' ', '\t']))
}

/// What a decision section gives once its `###` sub-sections are mapped.
#[derive(Debug, Default)]
struct DecisionSection {
    policies: Vec<String>,
    rationale: Vec<String>,
    consequences: Vec<MappedConsequences>,
    /// The section as it is carried, less the sub-sections mapped
    /// elsewhere; `None` when its policies were all there was.
    kept: Option<String>,
    /// Sub-sections carried as sections of their own, such as MADR's
    /// `Confirmation`.
    own_sections: Vec<(String, String)>,
    /// Globs from the paths an `In scope:` or `Out of scope:` list names.
    scope: Vec<String>,
    /// Whether an `In scope:` item names no path, so [`Self::scope`] is
    /// only part of what the decision covers.
    scope_partial: bool,
    /// The `In scope:`, `Out of scope:` and `Exceptions:` items, as context.
    context: Vec<String>,
}

/// Which list of a decision section a line belongs to: its policies, or a
/// list that bounds them (`In scope:`, `Out of scope:`, `Exceptions:`),
/// whose items are never policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    InScope,
    OutOfScope,
    Exceptions,
}

impl Bound {
    /// The list a label names, and any item on the label's own line:
    /// `In scope:`, `**Out of scope:** x`, `- Exceptions:`.
    fn label(line: &str) -> Option<(Bound, &str)> {
        static LABEL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^\**\s*(in[-\s]scope|out[-\s]of[-\s]scope|exceptions?)\s*:?\s*\**\s*:?\s*(.*)$")
                .expect("valid regex")
        });
        let (text, _) = unmarked(line);
        let found = LABEL.captures(text)?;
        let name = found.get(1)?.as_str().to_lowercase();
        let rest = js_trim(found.get(2).map_or("", |m| m.as_str()));
        // `Exceptions are rare.` is prose, not a label: a label ends in a
        // colon or is the whole line.
        if !rest.is_empty() && !text.contains(':') {
            return None;
        }
        Bound::from_key(&name).map(|bound| (bound, rest))
    }

    /// The list a `###` heading names.
    fn from_key(key: &str) -> Option<Bound> {
        match key.replace('-', " ").as_str() {
            "in scope" => Some(Bound::InScope),
            "out of scope" => Some(Bound::OutOfScope),
            "exception" | "exceptions" => Some(Bound::Exceptions),
            _ => None,
        }
    }

    /// An item of this list as a context point.
    fn context(self, item: &str) -> String {
        let label = match self {
            Bound::InScope => "In scope",
            Bound::OutOfScope => "Out of scope",
            Bound::Exceptions => "Exception",
        };
        format!("{label}: {item}")
    }
}

/// The repository paths an item names, as globs: `backend/src/x/` is
/// `backend/src/x/**`, and a glob or a file stays as written. A word with
/// one slash and no extension, such as `input/output`, isn't a path.
fn named_paths(item: &str) -> Vec<String> {
    item.split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'))
                .trim_end_matches('.')
        })
        .filter(|word| {
            word.contains('/')
                && !word.contains("://")
                && !word.starts_with('/')
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.' | '*'))
        })
        .map(|word| word.strip_prefix("./").unwrap_or(word))
        .filter(|word| {
            let last = word.rsplit('/').next().unwrap_or("");
            word.ends_with('/')
                || word.contains('*')
                || word.matches('/').count() >= 2
                || (last.contains('.') && !last.starts_with('.'))
        })
        .map(|word| {
            if word.ends_with('/') {
                format!("{word}**")
            } else {
                word.to_string()
            }
        })
        .collect()
}

/// A decision section split at its `###` headings, as MADR nests
/// `Consequences` and `Confirmation` under `Decision Outcome`. The text
/// before the first sub-heading is the decision: its keyword lines are
/// policies, and the reason in a MADR `Chosen option: …, because …` line is
/// rationale. A `Consequences`, `Rationale` or `Policies` sub-section maps
/// as its section would, a `Confirmation` is carried as its own section, and
/// any other sub-section stays in the decision as written.
fn read_decision(lines: &[&str], policy_list: bool) -> DecisionSection {
    let mut parts: Vec<(Option<&str>, Vec<&str>)> = vec![(None, Vec::new())];
    for line in lines {
        match h3_heading(line).map(js_trim).filter(|h| !h.is_empty()) {
            Some(heading) => parts.push((Some(heading), Vec::new())),
            None => parts.last_mut().expect("starts with one").1.push(line),
        }
    }
    let mut out = DecisionSection::default();
    let mut kept: Vec<String> = Vec::new();
    let mut leftover = false;
    for (heading, part) in parts {
        let key = heading.map(heading_key);
        let body = js_trim(&part.join("\n")).to_string();
        match (heading, key.as_deref()) {
            (_, Some(k)) if CONSEQUENCE_KEYS.contains(&k) => {
                if let Some(mapped) = consequences(&body) {
                    out.consequences.push(mapped);
                    continue;
                }
            }
            (Some(heading), Some(k)) if RATIONALE_KEYS.contains(&k) => {
                if structure(&body) {
                    out.own_sections.push((format!("Original {heading}"), body));
                } else {
                    out.rationale.extend(items(&body));
                }
                continue;
            }
            (Some(heading), Some("confirmation")) => {
                if !body.is_empty() {
                    out.own_sections.push((heading.to_string(), body));
                }
                continue;
            }
            _ => {}
        }
        let list = policy_list
            || key
                .as_deref()
                .is_some_and(|k| POLICY_LIST_KEYS.contains(&k));
        let mut part_leftover = false;
        let mut bound = key.as_deref().and_then(Bound::from_key);
        for line in &part {
            let item = match Bound::label(line) {
                Some((label, rest)) => {
                    bound = Some(label);
                    part_leftover = true;
                    Some(rest).filter(|rest| !rest.is_empty())
                }
                None => match bound {
                    // A bound list runs through its bullets and blank lines,
                    // and ends at a line of prose.
                    Some(_) if js_trim(line).is_empty() => continue,
                    Some(_) if unmarked(line).1 => Some(unmarked(line).0),
                    Some(_) => {
                        bound = None;
                        None
                    }
                    None => None,
                },
            };
            if let Some(list_bound) = bound {
                if let Some(item) = item {
                    part_leftover = true;
                    out.context.push(list_bound.context(item));
                    let paths = named_paths(item);
                    match list_bound {
                        Bound::InScope if paths.is_empty() => out.scope_partial = true,
                        Bound::InScope => out.scope.extend(paths),
                        Bound::OutOfScope => {
                            out.scope.extend(paths.iter().map(|p| format!("!{p}")));
                        }
                        Bound::Exceptions => {}
                    }
                }
                continue;
            }
            let policy =
                policy_line(line).or_else(|| list.then(|| unleveled_policy(line)).flatten());
            match policy {
                Some(policy) => out.policies.push(policy),
                None if !js_trim(line).is_empty() => {
                    part_leftover = true;
                    if heading.is_none() {
                        out.rationale.extend(chosen_because(line));
                    }
                }
                None => {}
            }
        }
        // The decision's own text is kept whole when anything in the section
        // is; a sub-section only when it isn't all policies.
        match heading {
            None => kept.extend(part.iter().map(|line| line.to_string())),
            Some(heading) if part_leftover => {
                kept.push(format!("### {heading}"));
                kept.extend(part.iter().map(|line| line.to_string()));
            }
            Some(_) => {}
        }
        leftover |= part_leftover;
    }
    out.kept = leftover.then(|| js_trim(&kept.join("\n")).to_string());
    out
}

/// The reason in a MADR `Chosen option: "X", because Y` line, capitalized.
fn chosen_because(line: &str) -> Option<String> {
    static CHOSEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^chosen option:.*?\bbecause,?\s+(.+)$").expect("valid regex")
    });
    let (text, _) = unmarked(line);
    let reason = js_trim(CHOSEN.captures(text)?.get(1)?.as_str());
    let mut chars = reason.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().chain(chars).collect())
}

/// A Consequences section as the Context File's two lists, and the neutral
/// items it has no list for, which are carried as a section of their own.
#[derive(Debug, Default)]
struct MappedConsequences {
    lists: Consequences,
    neutral: Vec<String>,
}

/// Add `mapped` to what `out` has found, and its neutral items to `neutral`.
fn add_consequences(out: &mut Read, neutral: &mut Vec<String>, mapped: MappedConsequences) {
    if !mapped.lists.positive.is_empty() || !mapped.lists.negative.is_empty() {
        let into = out.consequences.get_or_insert_with(Consequences::default);
        into.positive.extend(mapped.lists.positive);
        into.negative.extend(mapped.lists.negative);
    }
    neutral.extend(mapped.neutral);
}

/// Which list a consequence goes in.
#[derive(Debug, Clone, Copy)]
enum Effect {
    Positive,
    Negative,
    Neutral,
}

/// A Consequences section's items: labeled blocks (`Positive:` then
/// bullets), labeled bullets (`- Positive: x`, adr-bot's layout) and MADR's
/// `Good, because x` / `Neutral, because x` / `Bad, because x`. `None` when
/// any line fits none of these, so the section is carried as written.
fn consequences(body: &str) -> Option<MappedConsequences> {
    static LABELED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(positive|negative|neutral|good|bad|pro|con)\b[,:]?\s*(?:because\s+)?(.*)$",
        )
        .expect("valid regex")
    });
    let mut found = MappedConsequences::default();
    let mut block: Option<Effect> = None;
    for line in split_lines(body) {
        let (text, _) = unmarked(line);
        if text.is_empty() {
            continue;
        }
        let (effect, item) = match LABELED.captures(text) {
            Some(caps) => {
                let effect = match caps[1].to_ascii_lowercase().as_str() {
                    "positive" | "good" | "pro" => Effect::Positive,
                    "neutral" => Effect::Neutral,
                    _ => Effect::Negative,
                };
                let rest = js_trim(caps.get(2).map_or("", |m| m.as_str()));
                if rest.is_empty() {
                    block = Some(effect);
                    continue;
                }
                (effect, rest)
            }
            None => (block?, text),
        };
        let list = match effect {
            Effect::Positive => &mut found.lists.positive,
            Effect::Negative => &mut found.lists.negative,
            Effect::Neutral => &mut found.neutral,
        };
        list.push(item.to_string());
    }
    let any = !found.lists.positive.is_empty()
        || !found.lists.negative.is_empty()
        || !found.neutral.is_empty();
    any.then_some(found)
}

/// One question [`plan`] needs answered. The answer goes in the field of
/// the file's [`Extraction`] that `field` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    /// `keep_duplicate`, `is_adr`, `policies`, `status`, `scope` or
    /// `deciders`.
    pub field: &'static str,
    pub question: String,
    /// The answers to choose from, when there is a fixed set.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// What the conversion would use: the extracted policies or globs, or
    /// the safe answer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggested: Vec<String>,
}

/// A decision ready to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    /// The checked decision.
    pub doc: ContextFile,
    /// The header status.
    pub status: String,
    pub scope: Vec<String>,
    /// Safe answers taken for open questions, for the report.
    pub defaulted: Vec<String>,
}

/// What [`plan`] decided for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    Ready(Box<Ready>),
    NeedsInput(Vec<Question>),
    /// Not written, with the reason.
    Skip(String),
}

/// How [`plan`] settles a file.
pub struct Settings<'a> {
    /// The file looks like a decision the repository has already.
    pub duplicate: bool,
    /// `--allow-duplicate`.
    pub allow_duplicate: bool,
    /// `--yes`: take the safe answer to every open question.
    pub yes: bool,
    /// The repository asks for drafts when a model supplies policies.
    pub draft_inferred: bool,
    /// Today, `YYYY-MM-DD`, for a decision whose file has no date.
    pub today: &'a str,
    /// The title when the file has none, from its name.
    pub fallback_title: &'a str,
    /// Whether a glob matches a file in the repository.
    pub matches: &'a dyn Fn(&str) -> bool,
    /// Whether a glob matches a file other than configuration or docs.
    pub matches_code: &'a dyn Fn(&str) -> bool,
}

/// The repository paths a policy names, such as `backend/src/workflows` or
/// `apps/temporal-worker-*`: words with a `/` that aren't URLs or absolute
/// paths. Words like `input/output` are left to the caller, which keeps only
/// the paths the repository has.
fn paths_named(policies: &[Policy]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for policy in policies {
        for word in policy.statement.split_whitespace() {
            let word = word
                .trim_matches(|c: char| "`\"'()[],;:.".contains(c))
                .trim_start_matches("./")
                .trim_end_matches('/');
            if word.contains('/')
                && !word.contains("://")
                && !word.starts_with('/')
                && !paths.iter().any(|path| path == word)
            {
                paths.push(word.to_string());
            }
        }
    }
    paths
}

/// Whether `scope` reaches `path`: a positive glob matches it or a file in
/// it, or names it or a folder above it. A scope with no positive glob is
/// the whole repository.
fn covers(scope: &[String], path: &str) -> bool {
    let mut positive = scope
        .iter()
        .filter(|glob| !glob.starts_with('!'))
        .peekable();
    positive.peek().is_none()
        || positive.any(|glob| {
            let glob = glob.trim_start_matches("./");
            let matcher = crate::rules::scope::signals::PathGlob {
                pattern: glob.to_string(),
            }
            .matcher();
            let folder = glob.trim_end_matches("/**").trim_end_matches('/');
            matcher
                .as_ref()
                .is_some_and(|matches| matches(path) || matches(&format!("{path}/file")))
                || path == folder
                || path.starts_with(&format!("{folder}/"))
        })
}

/// The glob for a path a policy names: the file itself, or everything in a
/// folder.
fn glob_for(path: &str) -> String {
    let last = path.rsplit('/').next().unwrap_or(path);
    if last.contains('.') && !last.ends_with('*') {
        path.to_string()
    } else {
        format!("{path}/**")
    }
}

/// Settle a file: the decision to write, the questions still open, or why
/// it isn't written.
pub fn plan(read: &Read, merged: &Extraction, settings: &Settings) -> Plan {
    let mut questions: Vec<Question> = Vec::new();
    let mut defaulted: Vec<String> = Vec::new();
    let mut draft = false;

    if settings.duplicate && !settings.allow_duplicate {
        match merged.keep_duplicate {
            Some(true) => {}
            Some(false) => return Plan::Skip("Kept out as a duplicate.".to_string()),
            None if settings.yes => {
                return Plan::Skip(
                    "It looks like a decision this repository has already; answer \
                     keep_duplicate or pass --allow-duplicate to write it anyway."
                        .to_string(),
                )
            }
            None => questions.push(Question {
                field: "keep_duplicate",
                question: "It looks like a decision this repository already has. Write it anyway?"
                    .to_string(),
                options: vec!["true".to_string(), "false".to_string()],
                suggested: vec!["false".to_string()],
            }),
        }
    }

    if merged.is_adr == Some(false) {
        return Plan::Skip("It doesn't record a decision.".to_string());
    }
    if merged.is_uncertain("is_adr") {
        if settings.yes {
            return Plan::Skip(
                "It may not record a decision; answer is_adr to convert it.".to_string(),
            );
        }
        questions.push(Question {
            field: "is_adr",
            question: "Does this file record an architecture decision?".to_string(),
            options: vec!["true".to_string(), "false".to_string()],
            suggested: Vec::new(),
        });
    }

    // A superseded, deprecated or rejected decision keeps its status when a
    // field is defaulted, so its notes don't call it a draft.
    let retired = merged
        .status
        .as_deref()
        .and_then(header_status)
        .and_then(retired_status);

    let mut policies: Vec<Policy> = Vec::new();
    let mut unleveled: Vec<String> = Vec::new();
    for text in merged.policies.iter().flatten() {
        match RuleLevel::split_prefix(text) {
            Some((level, statement)) if !statement.is_empty() => policies.push(Policy {
                level,
                statement: statement.to_string(),
            }),
            _ => unleveled.push(text.clone()),
        }
    }
    let ask_policies = |question: String, suggested: Vec<String>| Question {
        field: "policies",
        question,
        options: Vec::new(),
        suggested,
    };
    if policies.is_empty() || !unleveled.is_empty() {
        if settings.yes {
            return Plan::Skip(if policies.is_empty() {
                "No policy found: answer policies (each `LEVEL: statement`) to convert it."
                    .to_string()
            } else {
                format!("A policy has no level: {}", unleveled.join("; "))
            });
        }
        questions.push(ask_policies(
            "What does this decision require? Give each policy as `LEVEL: statement`, LEVEL \
             being MUST, MUST NOT, SHOULD, SHOULD NOT or MAY."
                .to_string(),
            merged.policies.clone().unwrap_or_default(),
        ));
    } else if merged.policies_inferred || merged.is_uncertain("policies") {
        if settings.yes {
            if settings.draft_inferred && merged.policies_inferred && retired.is_none() {
                draft = true;
                defaulted.push(MODEL_POLICIES_DRAFTED.to_string());
            }
        } else {
            questions.push(ask_policies(
                "Are these the decision's policies? Answer with the list to use.".to_string(),
                merged.policies.clone().unwrap_or_default(),
            ));
        }
    }

    let mut status = merged.status.as_deref().and_then(header_status);
    if status.is_none() || merged.is_uncertain("status") {
        if settings.yes {
            status = Some(status.unwrap_or("draft"));
            if let Some(retired) = &retired {
                defaulted.push(format!(
                    "Its status, {retired}, was a guess; check it in the doc."
                ));
            } else if merged.is_uncertain("status") || merged.status.is_none() {
                draft = true;
                defaulted
                    .push("The file doesn't say whether it governs, so it is a draft.".to_string());
            } else {
                defaulted.push(format!(
                    "Its status \"{}\" isn't one Actual knows, so it is a draft.",
                    merged.status.clone().unwrap_or_default()
                ));
            }
        } else {
            questions.push(Question {
                field: "status",
                question: "Should this decision govern now (accepted), or wait as a draft?"
                    .to_string(),
                options: vec!["accepted".to_string(), "draft".to_string()],
                suggested: vec!["draft".to_string()],
            });
        }
    }

    let mut scope: Vec<String> = merged
        .scope
        .iter()
        .flatten()
        .map(|glob| js_trim(glob).to_string())
        .filter(|glob| !glob.is_empty())
        .collect();
    let unmatched: Vec<String> = scope
        .iter()
        .filter(|glob| !glob.starts_with('!') && !(settings.matches)(glob))
        .cloned()
        .collect();
    // A scope a model or an agent inferred should reach the paths the
    // policies name, and code rather than only configuration or docs.
    let (config_only, uncovered) = if merged.scope_inferred {
        let config_only: Vec<String> = scope
            .iter()
            .filter(|glob| {
                !glob.starts_with('!')
                    && !unmatched.contains(glob)
                    && !(settings.matches_code)(glob)
            })
            .cloned()
            .collect();
        let uncovered: Vec<String> = paths_named(&policies)
            .into_iter()
            .filter(|path| (settings.matches)(path) && !covers(&scope, path))
            .collect();
        (config_only, uncovered)
    } else {
        (Vec::new(), Vec::new())
    };
    let mut reasons: Vec<String> = Vec::new();
    if !unmatched.is_empty() {
        reasons.push(format!("No file matches {}.", unmatched.join(", ")));
    }
    if !config_only.is_empty() {
        reasons.push(format!(
            "Only configuration or docs files match {}.",
            config_only.join(", ")
        ));
    }
    if !uncovered.is_empty() {
        reasons.push(format!(
            "Its policies name {}, which the scope doesn't cover.",
            uncovered.join(", ")
        ));
    }
    if !reasons.is_empty() || merged.is_uncertain("scope") {
        let mut suggested: Vec<String> = scope
            .iter()
            .filter(|glob| !unmatched.contains(glob) && !config_only.contains(glob))
            .cloned()
            .collect();
        for glob in uncovered.iter().map(|path| glob_for(path)) {
            if !suggested.contains(&glob) {
                suggested.push(glob);
            }
        }
        if settings.yes {
            draft = true;
            // A retired decision stays as it is, so its note gives only the
            // reason.
            let (guessed, dropped, instead) = if retired.is_some() {
                ("", "", "")
            } else {
                (
                    ", so it is a draft",
                    " and the decision is a draft",
                    ", and the decision is a draft",
                )
            };
            defaulted.push(if reasons.is_empty() {
                format!("Its scope was a guess{guessed}.")
            } else if config_only.is_empty() && uncovered.is_empty() {
                format!(
                    "No file matches {}, so it was dropped{dropped}.",
                    unmatched.join(", ")
                )
            } else {
                format!(
                    "{} Its scope is {} instead{instead}.",
                    reasons.join(" "),
                    if suggested.iter().all(|glob| glob.starts_with('!')) {
                        "the whole repository".to_string()
                    } else {
                        suggested.join(", ")
                    }
                )
            });
            scope = suggested;
        } else {
            questions.push(Question {
                field: "scope",
                question: format!(
                    "{}Which paths does this decision apply to? An empty list is the whole \
                     repository.",
                    reasons
                        .iter()
                        .map(|reason| format!("{reason} "))
                        .collect::<String>()
                ),
                options: Vec::new(),
                suggested,
            });
        }
    }

    // Asked only alongside other questions: a blank Deciders line alone
    // doesn't hold a decision up.
    if !questions.is_empty() && merged.deciders.is_none() {
        questions.push(Question {
            field: "deciders",
            question: "Who made this decision? Leave it empty to keep the Deciders line blank."
                .to_string(),
            options: Vec::new(),
            suggested: Vec::new(),
        });
    }

    if !questions.is_empty() {
        return Plan::NeedsInput(questions);
    }
    let mut status = status.unwrap_or("draft").to_string();
    if draft && status == "accepted" {
        status = "draft".to_string();
    }

    let title = merged
        .title
        .as_deref()
        .map(js_trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(settings.fallback_title)
        .to_string();
    let doc = ContextFile {
        title,
        deciders: merged.deciders.clone().unwrap_or_default(),
        context: merged.context.clone().unwrap_or_default(),
        policies,
        rationale: merged.rationale.clone().unwrap_or_default(),
        consequences: read.consequences.clone(),
        references: read.references.clone(),
        ..ContextFile::default()
    };
    let mut doc = match check_document(&doc, status != "accepted", settings.today) {
        Ok(doc) => doc,
        Err(reasons) => return Plan::Skip(reasons.join(" ")),
    };
    if let Some(date) = merged.date.as_deref().and_then(iso_date) {
        doc.date = date;
    }
    // The save check writes a decision Actual AI would hold: proposed or
    // accepted. A retired one's Status line says what the header does, so it
    // doesn't read as a proposal waiting to be accepted.
    if let Some(retired) = retired {
        doc.status = retired;
    }
    Plan::Ready(Box::new(Ready {
        doc,
        status,
        scope,
        defaulted,
    }))
}

/// A title from a file name: `0007-use-postgres.md` gives `Use postgres`.
pub fn title_from_name(stem: &str) -> String {
    static LEADING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}|(?i:adr)?[-_]?\d+)[-_ .]*")
            .expect("valid regex")
    });
    let rest = LEADING.replace(stem, "");
    let words = rest.replace(['-', '_'], " ");
    let words = js_trim(&words);
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Untitled".to_string(),
    }
}

/// The JSON schema a model answers with: an [`Extraction`].
pub const MODEL_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "is_adr": {"type": "boolean"},
    "title": {"type": "string"},
    "status": {"type": "string", "enum": ["accepted", "draft", "superseded", "deprecated", "rejected", "unknown"]},
    "context": {"type": "array", "items": {"type": "string"}},
    "policies": {"type": "array", "items": {"type": "string"}},
    "scope": {"type": "array", "items": {"type": "string"}},
    "uncertain": {"type": "array", "items": {"type": "string", "enum": ["is_adr", "status", "policies", "scope"]}}
  },
  "required": ["is_adr", "title", "status", "context", "policies", "scope", "uncertain"]
}"#;

/// The longest file a model is shown, in bytes.
const MODEL_INPUT_MAX: usize = 60_000;

/// The prompt that asks a model to extract a decision from `text`, the file
/// at `path`. `dirs` are the repository's top-level directories, for scope.
pub fn model_prompt(path: &str, text: &str, dirs: &[String]) -> String {
    let mut cut = text.len().min(MODEL_INPUT_MAX);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "You convert an architecture decision record (ADR) into structured fields. Answer only \
         from what the file says; never invent a requirement.\n\n\
         Fields:\n\
         - is_adr: false when the file records no decision (an index, notes, a template).\n\
         - title: the decision's title on one line, without an ADR number.\n\
         - status: accepted, draft (proposed or undecided), superseded, deprecated or rejected; \
           unknown when the file doesn't say.\n\
         - context: why the decision was needed, one short point per item.\n\
         - policies: what the decision requires, each as `LEVEL: statement` on one line. LEVEL is \
           MUST, MUST NOT, SHOULD, SHOULD NOT or MAY. Write each statement as a checkable rule \
           about the code (\"Services store relational data in Postgres\"), not as history \
           (\"We chose Postgres\"). A Confirmation section (MADR) says how compliance is \
           checked, and often states the rule most directly.\n\
         - scope: globs from the repository root for the code the decision governs, only when \
           the file names specific paths or packages; an empty list means the whole repository. \
           Top-level directories: {dirs}.\n\
         - uncertain: every field you had to guess.\n\n\
         File {path}:\n<adr>\n{body}\n</adr>\n",
        dirs = if dirs.is_empty() {
            "(none)".to_string()
        } else {
            dirs.join(", ")
        },
        body = &text[..cut],
    )
}

/// A model's answer as an [`Extraction`]. A status of `unknown` is left out,
/// so it is asked about.
pub fn from_model(value: serde_json::Value) -> Result<Extraction, String> {
    let mut extraction: Extraction = serde_json::from_value(value)
        .map_err(|e| format!("The model's answer didn't fit the schema: {e}"))?;
    if extraction.status.as_deref() == Some("unknown") {
        extraction.status = None;
    }
    Ok(extraction)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: &str = "2026-11-19";

    fn settings<'a>(matches: &'a dyn Fn(&str) -> bool) -> Settings<'a> {
        Settings {
            duplicate: false,
            allow_duplicate: false,
            yes: false,
            draft_inferred: false,
            today: TODAY,
            fallback_title: "From name",
            matches,
            matches_code: &any,
        }
    }

    fn any(_: &str) -> bool {
        true
    }

    fn none(_: &str) -> bool {
        false
    }

    fn ready(p: Plan) -> Ready {
        assert!(matches!(p, Plan::Ready(_)), "{p:#?}");
        let Plan::Ready(r) = p else { panic!() };
        *r
    }

    fn asked(p: Plan) -> Vec<Question> {
        assert!(matches!(p, Plan::NeedsInput(_)), "{p:#?}");
        let Plan::NeedsInput(q) = p else { panic!() };
        q
    }

    /// The fields asked about, less the Deciders question that rides along
    /// with any other (see `deciders_are_asked_only_alongside_other_questions`).
    fn questions(plan: Plan) -> Vec<&'static str> {
        asked(plan)
            .iter()
            .map(|q| q.field)
            .filter(|field| *field != "deciders")
            .collect()
    }

    fn policy(statement: &str) -> Policy {
        Policy {
            level: RuleLevel::Must,
            statement: statement.to_string(),
        }
    }

    #[test]
    fn paths_named_keeps_path_like_words_only() {
        let policies = [
            policy("Start jobs on a queue served by apps/temporal-worker-* or backend/src/python/workers."),
            policy("Keep `src/lib.rs` small; see https://example.com/a/b and /etc/hosts (input/output)."),
            policy("Again: ./backend/src/python/workers/ only."),
        ];
        assert_eq!(
            paths_named(&policies),
            [
                "apps/temporal-worker-*",
                "backend/src/python/workers",
                "src/lib.rs",
                "input/output"
            ]
        );
        assert_eq!(
            glob_for("apps/temporal-worker-*"),
            "apps/temporal-worker-*/**"
        );
        assert_eq!(glob_for("src/lib.rs"), "src/lib.rs");
        let scope = |globs: &[&str]| globs.iter().map(|g| g.to_string()).collect::<Vec<_>>();
        assert!(covers(&scope(&[]), "anything/here"));
        assert!(covers(&scope(&["!vendor/**"]), "src/x"));
        assert!(covers(
            &scope(&["apps/temporal-worker-*/**"]),
            "apps/temporal-worker-*"
        ));
        assert!(covers(
            &scope(&["backend/**"]),
            "backend/src/python/workers"
        ));
        assert!(covers(&scope(&["src/*.rs"]), "src/lib.rs"));
        assert!(!covers(&scope(&["apps/**"]), "backend/src/python/workers"));
    }

    #[test]
    fn an_inferred_scope_is_checked_against_the_policies_and_the_code() {
        let text =
            "# Run jobs as workflows\n\nStatus: accepted\nDeciders: Platform\n\n## Context\n\n\
                    - Jobs run long.\n\n## Decision\n\n1. MUST: Start jobs on a queue served by \
                    backend/src/python/workers.\n";
        let read = read(text);
        let mut merged = read.found.overlay(&Extraction {
            scope: Some(vec!["deploy/**".to_string(), "apps/**".to_string()]),
            scope_inferred: true,
            ..Extraction::default()
        });
        // deploy/ holds only Helm charts; apps/ has code.
        let code = |glob: &str| glob != "deploy/**";
        let mut s = settings(&any);
        s.matches_code = &code;
        let questions = asked(plan(&read, &merged, &s));
        assert_eq!(questions.len(), 1, "{questions:#?}");
        assert_eq!(questions[0].field, "scope");
        assert_eq!(
            questions[0].question,
            "Only configuration or docs files match deploy/**. Its policies name \
             backend/src/python/workers, which the scope doesn't cover. Which paths does this \
             decision apply to? An empty list is the whole repository."
        );
        assert_eq!(
            questions[0].suggested,
            ["apps/**", "backend/src/python/workers/**"]
        );

        // --yes takes the suggestion, as a draft.
        let mut yes = settings(&any);
        yes.matches_code = &code;
        yes.yes = true;
        let r = ready(plan(&read, &merged, &yes));
        assert_eq!(r.scope, ["apps/**", "backend/src/python/workers/**"]);
        assert_eq!(r.status, "draft");
        assert!(r.defaulted[0].ends_with(
            "Its scope is apps/**, backend/src/python/workers/** instead, and the decision is a draft."
        ));

        // When only configuration matched and the policies name nothing it
        // misses, --yes leaves the whole repository.
        let deploy_only = read.found.overlay(&Extraction {
            scope: Some(vec!["deploy/**".to_string()]),
            scope_inferred: true,
            policies: Some(vec!["MUST: Jobs run as workflows.".to_string()]),
            ..Extraction::default()
        });
        let r = ready(plan(&read, &deploy_only, &yes));
        assert!(r.scope.is_empty(), "{:?}", r.scope);
        assert!(r.defaulted[0]
            .ends_with("Its scope is the whole repository instead, and the decision is a draft."));

        // A person's answer, or the file's own scope, isn't second-guessed.
        let answered = merged.overlay(&Extraction {
            scope: Some(vec!["deploy/**".to_string()]),
            ..Extraction::default()
        });
        assert!(!answered.scope_inferred);
        assert_eq!(ready(plan(&read, &answered, &s)).scope, ["deploy/**"]);
        merged.scope_inferred = false;
        assert!(matches!(plan(&read, &merged, &s), Plan::Ready(_)));

        // A covering scope that reaches code passes.
        let fine = read.found.overlay(&Extraction {
            scope: Some(vec!["backend/**".to_string()]),
            scope_inferred: true,
            ..Extraction::default()
        });
        assert_eq!(ready(plan(&read, &fine, &s)).status, "accepted");
    }

    #[test]
    fn deciders_are_asked_only_alongside_other_questions() {
        let text = "# Use Postgres\n\n## Context\n\n- Data is relational.\n\n## Decision\n\n\
                    1. MUST: Store data in Postgres.\n";
        let read = read(text);
        assert_eq!(read.found.deciders, None);
        let fields: Vec<_> = asked(plan(&read, &read.found, &settings(&any)))
            .iter()
            .map(|q| q.field)
            .collect();
        assert_eq!(fields, ["status", "deciders"]);

        // Answered, it's written; nothing else open, it isn't asked.
        let answered = read.found.overlay(&Extraction {
            status: Some("accepted".to_string()),
            deciders: Some("Platform team".to_string()),
            ..Extraction::default()
        });
        assert_eq!(
            ready(plan(&read, &answered, &settings(&any))).doc.deciders,
            "Platform team"
        );
        let status_only = read.found.overlay(&Extraction {
            status: Some("accepted".to_string()),
            ..Extraction::default()
        });
        assert_eq!(
            ready(plan(&read, &status_only, &settings(&any)))
                .doc
                .deciders,
            ""
        );
    }

    fn skip(p: Plan) -> String {
        assert!(matches!(p, Plan::Skip(_)), "{p:#?}");
        let Plan::Skip(r) = p else { panic!() };
        r
    }

    const NYGARD: &str = "# 7. Use Postgres for storage

Date: 2024-03-02

## Status

Accepted

## Context

Each service picked its own database.
Backups differ per service.

## Decision

We will use one relational database.

- Services MUST store relational data in Postgres.
- MUST NOT: open SQLite files outside tests.

## Consequences

Operations get simpler, but migrations need care.
";

    #[test]
    fn reads_a_nygard_adr_and_carries_what_it_cannot_map() {
        let read = read(NYGARD);
        let found = &read.found;
        assert_eq!(found.title.as_deref(), Some("Use Postgres for storage"));
        assert_eq!(found.status.as_deref(), Some("Accepted"));
        assert_eq!(found.date.as_deref(), Some("2024-03-02"));
        assert_eq!(
            found.context.as_deref(),
            Some(
                &[
                    "Each service picked its own database.".to_string(),
                    "Backups differ per service.".to_string()
                ][..]
            )
        );
        assert_eq!(
            found.policies.as_deref(),
            Some(
                &[
                    "MUST: Services MUST store relational data in Postgres.".to_string(),
                    "MUST NOT: open SQLite files outside tests.".to_string()
                ][..]
            )
        );
        assert!(!found.needs_model());
        let headings: Vec<&str> = read.carried.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(headings, ["Original Decision", "Original Consequences"]);
        assert!(read.carried[0]
            .1
            .contains("We will use one relational database."));

        let plan = ready(plan(&read, &read.found, &settings(&any)));
        assert_eq!(plan.status, "accepted");
        assert_eq!(plan.doc.date, "2024-03-02");
        assert_eq!(plan.doc.policies.len(), 2);
        assert_eq!(plan.doc.policies[1].level, RuleLevel::MustNot);
        assert!(plan.defaulted.is_empty());
    }

    const MADR: &str = "---
status: proposed
date: 2025-01-10
deciders:
  - Ana
  - Bo
---
# Use structured logging

## Context and Problem Statement

Logs are hard to search.

## Decision Drivers

* Searchability

## Considered Options

* JSON lines
* Plain text

## Decision Outcome

Chosen option: JSON lines.

* Services MUST log JSON lines.

### Consequences

* Good, because logs are searchable.
* Bad, because they are harder to read raw.

## Pros and Cons of the Options

* Good, because one format
* Bad, because tooling

## More Information

See the wiki.
";

    #[test]
    fn reads_a_madr_with_front_matter() {
        let read = read(MADR);
        let found = &read.found;
        assert_eq!(found.title.as_deref(), Some("Use structured logging"));
        assert_eq!(found.status.as_deref(), Some("proposed"));
        assert_eq!(found.date.as_deref(), Some("2025-01-10"));
        assert_eq!(found.deciders.as_deref(), Some("Ana, Bo"));
        assert_eq!(
            found.context.as_deref(),
            Some(&["Logs are hard to search.".to_string()][..])
        );
        assert_eq!(
            found.rationale.as_deref(),
            Some(&["Searchability".to_string()][..])
        );
        assert_eq!(
            found.policies.as_deref(),
            Some(&["MUST: Services MUST log JSON lines.".to_string()][..])
        );
        // The `### Consequences` under Decision Outcome are the decision's;
        // the pros and cons of the options aren't.
        let consequences = read.consequences.clone().unwrap();
        assert_eq!(consequences.positive, ["logs are searchable."]);
        assert_eq!(consequences.negative, ["they are harder to read raw."]);
        let headings: Vec<&str> = read.carried.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(
            headings,
            [
                "Considered Options",
                "Decision Outcome",
                "Pros and Cons of the Options",
                "More Information"
            ]
        );
        assert_eq!(
            read.carried[1].1,
            "Chosen option: JSON lines.\n\n* Services MUST log JSON lines."
        );
        assert!(read.carried[2].1.contains("Good, because one format"));

        let plan = ready(plan(&read, &read.found, &settings(&any)));
        assert_eq!(plan.status, "draft");
        assert_eq!(plan.doc.deciders, "Ana, Bo");
    }

    /// MADR 4's template, filled in.
    const MADR4: &str = "---
status: accepted
date: 2026-04-10
decision-makers: [alice, bob]
consulted: [carol]
informed: platform team
---
# Return RFC 7807 problem details from the API

## Context and Problem Statement

API errors come back in three shapes.

## Considered Options

* RFC 7807 problem details
* A custom envelope

## Decision Outcome

Chosen option: \"RFC 7807 problem details\", because clients already parse it.

### Consequences

* Good, because clients share one error parser.
* Neutral, because the payload grows slightly.
* Bad, because existing clients need a migration.

### Confirmation

A contract test checks every error response for application/problem+json.

## Pros and Cons of the Options

### RFC 7807 problem details

* Good, because it is a standard.
* Bad, because it is verbose.
";

    #[test]
    fn reads_madr_4_sub_sections_and_front_matter() {
        let read = read(MADR4);
        let found = &read.found;
        assert_eq!(found.deciders.as_deref(), Some("alice, bob"));
        assert_eq!(
            found.rationale.as_deref(),
            Some(&["Clients already parse it.".to_string()][..])
        );
        // A prose outcome: the policies still need a model or a person.
        assert!(found.needs_model());
        let consequences = read.consequences.clone().unwrap();
        assert_eq!(consequences.positive, ["clients share one error parser."]);
        assert_eq!(
            consequences.negative,
            ["existing clients need a migration."]
        );
        assert_eq!(
            read.carried,
            [
                (
                    "Front Matter".to_string(),
                    "- consulted: carol\n- informed: platform team".to_string()
                ),
                (
                    "Considered Options".to_string(),
                    "* RFC 7807 problem details\n* A custom envelope".to_string()
                ),
                (
                    "Decision Outcome".to_string(),
                    "Chosen option: \"RFC 7807 problem details\", because clients already parse it."
                        .to_string()
                ),
                (
                    "Confirmation".to_string(),
                    "A contract test checks every error response for application/problem+json."
                        .to_string()
                ),
                (
                    "Pros and Cons of the Options".to_string(),
                    "### RFC 7807 problem details\n\n* Good, because it is a standard.\n\
                     * Bad, because it is verbose."
                        .to_string()
                ),
                (
                    "Neutral Consequences".to_string(),
                    "- the payload grows slightly.".to_string()
                ),
            ]
        );
    }

    #[test]
    fn decision_sub_sections_map_or_stay() {
        let text =
            "# T\n\n## Decision\n\nWe keep one store.\n\n### Policies\n\n- Use Postgres.\n\n\
                    ### Rationale\n\n- Fewer backups.\n\n### Notes\n\nAsk ops first.\n\n\
                    ### Consequences\n\nOps get simpler.\n\n### Confirmation\n\n";
        let read = read(text);
        assert_eq!(
            read.found.policies.as_deref(),
            Some(&["MUST: Use Postgres.".to_string()][..])
        );
        assert_eq!(
            read.found.rationale.as_deref(),
            Some(&["Fewer backups.".to_string()][..])
        );
        // A Notes sub-section and unlabeled consequences stay in the decision;
        // the policy list, the rationale and an empty Confirmation don't.
        assert_eq!(
            read.carried,
            [(
                "Original Decision".to_string(),
                "We keep one store.\n\n### Notes\n\nAsk ops first.\n\n\
                 ### Consequences\n\nOps get simpler."
                    .to_string()
            )]
        );

        // A decision of policies alone carries nothing, sub-sections or not.
        let read = super::read(
            "# T\n\n## Decision\n\n- MUST: Use Postgres.\n\n### Policies\n\n- Back up nightly.\n",
        );
        assert_eq!(read.found.policies.as_ref().unwrap().len(), 2);
        assert!(read.carried.is_empty());
        // A chosen option without a reason gives no rationale.
        assert_eq!(chosen_because("Chosen option: \"X\""), None);
        assert_eq!(h3_heading("#### Deeper"), None);
    }

    #[test]
    fn unread_front_matter_is_carried() {
        // Empty values are dropped, and nested ones carried as YAML.
        let read = super::read(
            "---\nstatus: accepted\nconsulted: []\ninformed:\ntags: [a, 1, true]\n\
             links:\n  issue: 42\n---\n# T\n",
        );
        assert_eq!(
            read.carried,
            [(
                "Front Matter".to_string(),
                "```yaml\ntags:\n- a\n- 1\n- true\nlinks:\n  issue: 42\n```".to_string()
            )]
        );
        let read = super::read("---\nstatus: accepted\ntags: [a, 1, true]\nnote: ''\n---\n# T\n");
        assert_eq!(read.carried[0].1, "- tags: a, 1, true");
        // A decision header's own keys aren't carried; the same key elsewhere is.
        let read = super::read(
            "---\nversion: 2\nname: n\ndescription: d\nmetadata:\n  actual:\n    status: draft\n---\n# T\n",
        );
        assert!(read.carried.is_empty());
        let read = super::read("---\nname: n\n---\n# T\n");
        assert_eq!(read.carried[0].1, "- name: n");
        // Front matter that isn't a mapping carries nothing.
        assert!(super::read("---\n- a\n---\n# T\n").carried.is_empty());
    }

    const LEGACY: &str = "The codebase requires consistent testing.
It should be modular.
## Policies
- Implement a modular library architecture.
- Tests MUST use the shared fixtures.
## Instructions
- Positive: Clear separation of concerns
- Negative: More modules to organise
";

    #[test]
    fn a_policy_block_bounds_its_policies_with_scope_and_exceptions() {
        let text = "# Use Field()\n\nStatus: Accepted\n\n## Decision\n\n\
            1. SHOULD: Field definitions SHOULD use Field()\n\n\
            ## Policy Block\n\n\
            - SHOULD Field definitions SHOULD use Field()\n\n\
            In scope:\n\
            - All modules under `backend/src/activities/`\n\
            - Files in ./apps/web/*.tsx, input/output types and https://x.io/a/b/c\n\n\
            **Out of scope:**\n\
            - Models in backend/src/activities/models.py\n\
            - Internal helpers\n\n\
            - Exceptions: EXC-001: activities with no parameters\n\
            - EXC-002: legacy activities\n\n\
            Exceptions are reviewed yearly.\n";
        let read = read(text);
        let found = &read.found;
        // The restated policy is given once, and no bound item is a policy.
        assert_eq!(
            found.policies.as_deref(),
            Some(&["SHOULD: Field definitions SHOULD use Field()".to_string()][..])
        );
        assert_eq!(
            found.scope.as_deref(),
            Some(
                &[
                    "backend/src/activities/**".to_string(),
                    "apps/web/*.tsx".to_string(),
                    "!backend/src/activities/models.py".to_string(),
                ][..]
            )
        );
        // Every in-scope item named a path, so the scope isn't a guess.
        assert!(!found.is_uncertain("scope"), "{found:?}");
        let context = found.context.clone().unwrap();
        assert_eq!(
            context,
            [
                "In scope: All modules under `backend/src/activities/`",
                "In scope: Files in ./apps/web/*.tsx, input/output types and https://x.io/a/b/c",
                "Out of scope: Models in backend/src/activities/models.py",
                "Out of scope: Internal helpers",
                "Exception: EXC-001: activities with no parameters",
                "Exception: EXC-002: legacy activities",
            ]
        );
        // The prose after the lists ends them and is kept with the block.
        let (heading, kept) = &read.carried[0];
        assert_eq!(heading, "Original Policy Block");
        assert!(kept.ends_with("Exceptions are reviewed yearly."), "{kept}");
    }

    #[test]
    fn an_in_scope_item_with_no_path_leaves_the_scope_to_ask_about() {
        let text = "# T\n\n## Policy Block\n\n- MUST use queues\n\n### In scope\n\n\
            - backend/src/workers/\n- Command handlers\n\n### Exception\n\n- Auth flows\n";
        let found = read(text).found;
        assert_eq!(
            found.policies.as_deref(),
            Some(&["MUST: use queues".to_string()][..])
        );
        assert_eq!(
            found.scope.as_deref(),
            Some(&["backend/src/workers/**".to_string()][..])
        );
        assert!(found.is_uncertain("scope"));
        assert_eq!(
            found.context.unwrap(),
            [
                "In scope: backend/src/workers/",
                "In scope: Command handlers",
                "Exception: Auth flows"
            ]
        );

        // Only out-of-scope paths: everything else is in scope.
        let only_out = "# T\n\n## Decision\n\n- MUST: use queues\n\nOut-of-scope: legacy/old/\n";
        let found = read(only_out).found;
        assert_eq!(
            found.scope.as_deref(),
            Some(&["!legacy/old/**".to_string()][..])
        );
        assert!(!found.is_uncertain("scope"));
        // A list naming no path gives no scope, and asks for one.
        let no_paths = "# T\n\n## Decision\n\n- MUST: use queues\n\nIn scope:\n- Handlers\n";
        let found = read(no_paths).found;
        assert_eq!(found.scope, None);
        assert!(found.is_uncertain("scope"));
        // No scope list at all is still the whole repository, unasked.
        let found = read("# T\n\n## Decision\n\n- MUST: use queues\n").found;
        assert_eq!(found.scope, None);
        assert!(!found.is_uncertain("scope"));
    }

    #[test]
    fn named_paths_reads_only_what_looks_like_a_path() {
        assert_eq!(
            named_paths("under backend/src/x/, (apps/*/lib) and `a/b/c` or src/main.rs."),
            ["backend/src/x/**", "apps/*/lib", "a/b/c", "src/main.rs"]
        );
        assert!(named_paths("input/output and/or /etc/hosts and .github/x and a/.env").is_empty());
        assert_eq!(Bound::label("Exceptions are rare."), None);
        assert_eq!(
            Bound::label("- **In scope**: x/"),
            Some((Bound::InScope, "x/"))
        );
        assert_eq!(Bound::from_key("rules"), None);
    }

    #[test]
    fn reads_adr_bot_layout() {
        let read = read(LEGACY);
        let found = &read.found;
        assert_eq!(found.title, None);
        assert_eq!(found.status, None);
        assert_eq!(found.context.as_ref().unwrap().len(), 2);
        assert_eq!(
            found.policies.as_deref(),
            Some(
                &[
                    "MUST: Implement a modular library architecture.".to_string(),
                    "MUST: Tests MUST use the shared fixtures.".to_string()
                ][..]
            )
        );
        let consequences = read.consequences.clone().unwrap();
        assert_eq!(consequences.positive, ["Clear separation of concerns"]);
        assert_eq!(consequences.negative, ["More modules to organise"]);
        assert!(read.carried.is_empty());

        // No status: asked, or a draft with --yes; the title comes from the name.
        assert_eq!(
            questions(plan(&read, &read.found, &settings(&any))),
            ["status"]
        );
        let mut yes = settings(&any);
        yes.yes = true;
        let plan = ready(plan(&read, &read.found, &yes));
        assert_eq!(plan.status, "draft");
        assert_eq!(plan.doc.title, "From name");
        assert_eq!(plan.defaulted.len(), 1);
    }

    #[test]
    fn reads_a_context_file_and_block_consequences() {
        let text = "# Use API keys\n\nStatus: accepted\nDeciders: Platform\n\n## Context\n\n- Users need auth.\n\n\
                    ## Decision\n\n1. MUST: Require an API key.\n\n## Rationale\n\n- Simple.\n\n\
                    ## Consequences\n\nPositive:\n- Easy.\n\nNegative:\n- Rotation.\n\n## References\n\n- RFC 6750\n";
        let read = read(text);
        assert_eq!(read.found.deciders.as_deref(), Some("Platform"));
        assert_eq!(
            read.found.policies.as_deref(),
            Some(&["MUST: Require an API key.".to_string()][..])
        );
        assert_eq!(
            read.found.rationale.as_deref(),
            Some(&["Simple.".to_string()][..])
        );
        assert_eq!(read.consequences.clone().unwrap().negative, ["Rotation."]);
        assert_eq!(read.references, ["RFC 6750"]);
        assert!(read.carried.is_empty());
        let plan = ready(plan(&read, &read.found, &settings(&any)));
        assert_eq!(plan.doc.references, ["RFC 6750"]);
        assert_eq!(plan.doc.date, TODAY);
    }

    #[test]
    fn prose_decisions_need_a_model_and_empty_sections_are_dropped() {
        let read = read("\u{feff}# ADR-0003: Cache sessions\n\n* Status: Proposed\n\n## Decision\n\nWe cache sessions in Redis.\n\n## Consequences\n\n## Notes\n");
        assert_eq!(read.found.title.as_deref(), Some("Cache sessions"));
        assert_eq!(read.found.status.as_deref(), Some("Proposed"));
        assert!(read.found.needs_model());
        let headings: Vec<&str> = read.carried.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(headings, ["Original Decision", "Notes"]);
        // Without policies a person is asked; with --yes it isn't written.
        assert_eq!(
            questions(plan(&read, &read.found, &settings(&any))),
            ["policies"]
        );
        let mut yes = settings(&any);
        yes.yes = true;
        assert!(skip(plan(&read, &read.found, &yes)).contains("No policy found"));
    }

    #[test]
    fn unreadable_front_matter_and_heading_variants() {
        let read = read("---\n: [\n---\n# T\n\n## 3. Decision:\n\n- SHOULD prefer small modules.\n\n## Links\n\n- x\n\n## Status\n\n");
        assert_eq!(read.found.status, None);
        assert_eq!(
            read.found.policies.as_deref(),
            Some(&["SHOULD: prefer small modules.".to_string()][..])
        );
        assert_eq!(read.references, ["x"]);
        let read = super::read("---\nmetadata:\n  actual:\n    status: accepted\n---\n# T\n");
        assert_eq!(read.found.status.as_deref(), Some("accepted"));
        let read = super::read("---\ntitle: 7\n---\n");
        assert_eq!(read.found.title, None);
    }

    #[test]
    fn header_status_maps_what_files_say() {
        for (said, status) in [
            ("Accepted", Some("accepted")),
            ("- approved on 2024-01-01", Some("accepted")),
            ("Proposed", Some("draft")),
            ("In review", None),
            ("review", Some("draft")),
            ("Superseded by ADR-0009", Some("superseded")),
            (
                "Superceded by [2. Use MySQL](0002-use-mysql.md)",
                Some("superseded"),
            ),
            ("Deprecated", Some("deprecated")),
            ("Rejected", Some("rejected")),
            ("created-from-user", Some("accepted")),
            ("mystery", None),
            ("", None),
        ] {
            assert_eq!(header_status(said), status, "{said}");
        }
    }

    /// A header word governs exactly when normalize would make it accepted,
    /// so editing a header by hand and normalizing it agree. `header_status`
    /// reads its draft words from `DRAFT_STATUSES`; every word in
    /// `RETIRED_STATUSES` must have an arm in `header_status`, or this fails.
    #[test]
    fn a_header_word_governs_only_when_normalize_reads_it_as_accepted() {
        use crate::rules::types::{
            is_draft_status, retired_status, AdrMeta, DRAFT_STATUSES, RETIRED_STATUSES,
        };
        let accepted = [
            "accepted",
            "approved",
            "adopted",
            "decided",
            "active",
            "implemented",
            "created-from-user",
            "created-from-suggestion",
            "updated",
        ];
        for word in accepted
            .iter()
            .chain(DRAFT_STATUSES)
            .chain(RETIRED_STATUSES)
        {
            let status = header_status(word).unwrap_or_else(|| panic!("{word} is unmapped"));
            let meta = AdrMeta {
                status: Some(word.to_string()),
                ..AdrMeta::default()
            };
            assert_eq!(meta.is_active(), status == "accepted", "{word}");
            assert_eq!(is_draft_status(word), status == "draft", "{word}");
            assert_eq!(
                retired_status(word).is_some(),
                !matches!(status, "accepted" | "draft"),
                "{word}"
            );
        }
    }

    #[test]
    fn overlay_replaces_fields_and_settles_uncertainty() {
        let base = Extraction {
            title: Some("A".to_string()),
            status: Some("draft".to_string()),
            uncertain: vec!["status".to_string(), "scope".to_string()],
            ..Extraction::default()
        };
        let top = Extraction {
            status: Some("accepted".to_string()),
            uncertain: vec!["policies".to_string(), "scope".to_string()],
            ..Extraction::default()
        };
        let merged = base.overlay(&top);
        assert_eq!(merged.title.as_deref(), Some("A"));
        assert_eq!(merged.status.as_deref(), Some("accepted"));
        assert_eq!(merged.uncertain, ["scope", "policies"]);
    }

    fn found(policies: &[&str]) -> Extraction {
        Extraction {
            title: Some("Use Postgres".to_string()),
            status: Some("accepted".to_string()),
            policies: Some(policies.iter().map(|p| p.to_string()).collect()),
            ..Extraction::default()
        }
    }

    #[test]
    fn duplicates_are_asked_about_unless_allowed() {
        let read = Read::default();
        let merged = found(&["MUST: Use Postgres."]);
        let mut s = settings(&any);
        s.duplicate = true;
        assert_eq!(questions(plan(&read, &merged, &s)), ["keep_duplicate"]);
        let keep = merged.overlay(&Extraction {
            keep_duplicate: Some(true),
            ..Extraction::default()
        });
        ready(plan(&read, &keep, &s));
        let drop = merged.overlay(&Extraction {
            keep_duplicate: Some(false),
            ..Extraction::default()
        });
        assert!(skip(plan(&read, &drop, &s)).contains("duplicate"));
        s.yes = true;
        assert!(skip(plan(&read, &merged, &s)).contains("allow-duplicate"));
        s.allow_duplicate = true;
        ready(plan(&read, &merged, &s));
    }

    #[test]
    fn not_an_adr_is_skipped_and_doubt_is_asked() {
        let read = Read::default();
        let mut merged = found(&["MUST: Use Postgres."]);
        merged.is_adr = Some(false);
        assert!(skip(plan(&read, &merged, &settings(&any))).contains("doesn't record"));
        merged.is_adr = None;
        merged.uncertain = vec!["is_adr".to_string()];
        assert_eq!(questions(plan(&read, &merged, &settings(&any))), ["is_adr"]);
        let mut yes = settings(&any);
        yes.yes = true;
        assert!(skip(plan(&read, &merged, &yes)).contains("is_adr"));
    }

    #[test]
    fn inferred_policies_follow_the_repository_default_only_with_yes() {
        // The doc says accepted and its prose holds no levelled policy, so a
        // model writes them, and says it is sure of every field.
        let text = "# Use Postgres\n\nStatus: accepted\n\n## Context\n\nWe need a store.\n\n\
                    ## Decision\n\nWe will keep all state in Postgres.\n";
        let read = read(text);
        let merged = read.found.overlay(&Extraction {
            policies: Some(vec!["MUST: Keep all state in Postgres.".to_string()]),
            policies_inferred: true,
            ..Extraction::default()
        });
        assert!(!merged.is_uncertain("policies"));
        assert!(merged.policies_inferred);

        // Asked, a person confirms the wording.
        assert!(questions(plan(&read, &merged, &settings(&any))).contains(&"policies"));
        let mut yes = settings(&any);
        yes.yes = true;
        assert_eq!(ready(plan(&read, &merged, &yes)).status, "accepted");
        yes.draft_inferred = true;
        let drafted = ready(plan(&read, &merged, &yes));
        assert_eq!(drafted.status, "draft");
        assert!(drafted
            .defaulted
            .iter()
            .any(|note| note == MODEL_POLICIES_DRAFTED));

        // A person's answer replaces the model's reading, and the doc's own
        // status stands.
        let answered = merged.overlay(&Extraction {
            policies: Some(vec!["MUST: Keep all state in Postgres.".to_string()]),
            ..Extraction::default()
        });
        assert!(!answered.policies_inferred);
        assert_eq!(ready(plan(&read, &answered, &yes)).status, "accepted");

        // Policies the doc itself states, in its own words, still govern.
        let stated = read_text_with_policy();
        assert_eq!(ready(plan(&stated.0, &stated.1, &yes)).status, "accepted");
    }

    fn read_text_with_policy() -> (Read, Extraction) {
        let read = read(
            "# Use Postgres\n\nStatus: accepted\n\n## Context\n\nWe need a store.\n\n\
             ## Decision\n\n1. MUST: Keep all state in Postgres.\n",
        );
        let merged = read.found.clone();
        (read, merged)
    }

    #[test]
    fn uncertainty_does_not_change_the_default_for_inferred_policies() {
        let read = Read::default();
        let mut merged = found(&["MUST: Use Postgres."]);
        merged.policies_inferred = true;
        merged.uncertain = vec!["policies".to_string()];
        assert_eq!(
            questions(plan(&read, &merged, &settings(&any))),
            ["policies"]
        );
        let mut yes = settings(&any);
        yes.yes = true;
        assert_eq!(ready(plan(&read, &merged, &yes)).status, "accepted");
        yes.draft_inferred = true;
        let drafted = ready(plan(&read, &merged, &yes));
        assert_eq!(drafted.status, "draft");
        assert_eq!(drafted.defaulted.len(), 1);

        // A superseded decision stays superseded, so no note calls it a draft.
        merged.status = Some("Superseded by ADR-0009".to_string());
        merged.uncertain = ["policies", "status", "scope"].map(String::from).to_vec();
        let retired = ready(plan(&read, &merged, &yes));
        assert_eq!(retired.status, "superseded");
        assert_eq!(
            retired.defaulted,
            [
                "Its status, superseded, was a guess; check it in the doc.",
                "Its scope was a guess."
            ]
        );
    }

    #[test]
    fn unleveled_policies_are_asked_about() {
        let read = Read::default();
        let merged = found(&["MUST: Use Postgres.", "Prefer small modules."]);
        assert_eq!(
            questions(plan(&read, &merged, &settings(&any))),
            ["policies"]
        );
        let mut yes = settings(&any);
        yes.yes = true;
        assert!(skip(plan(&read, &merged, &yes)).contains("Prefer small modules."));
    }

    #[test]
    fn status_doubt_and_unknown_statuses() {
        let read = Read::default();
        let mut merged = found(&["MUST: Use Postgres."]);
        merged.uncertain = vec!["status".to_string()];
        assert_eq!(questions(plan(&read, &merged, &settings(&any))), ["status"]);
        let mut yes = settings(&any);
        yes.yes = true;
        assert_eq!(ready(plan(&read, &merged, &yes)).status, "draft");
        merged.uncertain.clear();
        merged.status = Some("mystery".to_string());
        let r = ready(plan(&read, &merged, &yes));
        assert_eq!(r.status, "draft");
        assert!(r.defaulted[0].contains("mystery"));
    }

    #[test]
    fn scope_globs_must_match_a_file() {
        let read = Read::default();
        let mut merged = found(&["MUST: Use Postgres."]);
        merged.scope = Some(vec![
            "services/**".to_string(),
            "!services/legacy/**".to_string(),
            " ".to_string(),
        ]);
        assert_eq!(
            ready(plan(&read, &merged, &settings(&any))).scope,
            ["services/**", "!services/legacy/**"]
        );
        let q = asked(plan(&read, &merged, &settings(&none)));
        assert_eq!(q[0].field, "scope");
        assert!(q[0].question.contains("services/**"));
        assert_eq!(q[0].suggested, ["!services/legacy/**"]);
        let mut yes = settings(&none);
        yes.yes = true;
        let r = ready(plan(&read, &merged, &yes));
        assert_eq!(r.scope, ["!services/legacy/**"]);
        assert_eq!(r.status, "draft");
        // A guessed scope is asked about too.
        merged.scope = Some(Vec::new());
        merged.uncertain = vec!["scope".to_string()];
        let q = asked(plan(&read, &merged, &settings(&any)));
        assert!(q[0].question.starts_with("Which paths"));
        assert!(ready(plan(&read, &merged, &yes)).defaulted[0].contains("guess"));
    }

    #[test]
    fn a_decision_the_save_check_refuses_is_skipped() {
        let read = Read::default();
        let mut merged = found(&["MUST: Use Postgres."]);
        merged.title = Some("Two\nlines".to_string());
        assert!(skip(plan(&read, &merged, &settings(&any))).contains("one line"));
    }

    #[test]
    fn titles_from_names() {
        assert_eq!(title_from_name("0007-use-postgres"), "Use postgres");
        assert_eq!(title_from_name("adr-12_cache_sessions"), "Cache sessions");
        assert_eq!(
            title_from_name("0b6f2a1e-1111-4222-8333-444455556666-adopt-modules"),
            "Adopt modules"
        );
        assert_eq!(title_from_name("0007"), "Untitled");
    }

    #[test]
    fn model_prompt_and_answer() {
        let prompt = model_prompt(
            "docs/adr/a.md",
            &format!("a{}", "é".repeat(MODEL_INPUT_MAX)),
            &["src".to_string()],
        );
        assert!(prompt.contains("Top-level directories: src."));
        assert!(prompt.contains("File docs/adr/a.md:"));
        assert!(model_prompt("a", "x", &[]).contains("(none)"));
        let schema: serde_json::Value = serde_json::from_str(MODEL_SCHEMA).unwrap();
        assert_eq!(schema["type"], "object");

        let answer = from_model(serde_json::json!({
            "is_adr": true, "title": "T", "status": "unknown", "context": [],
            "policies": ["MUST: x"], "scope": [], "uncertain": ["status"]
        }))
        .unwrap();
        assert_eq!(answer.status, None);
        assert_eq!(
            answer.policies.as_deref(),
            Some(&["MUST: x".to_string()][..])
        );
        assert!(from_model(serde_json::json!({"surprise": 1})).is_err());
    }

    #[test]
    fn a_status_or_date_the_header_cannot_hold_is_carried() {
        let carried = |read: &Read, heading: &str| {
            read.carried
                .iter()
                .find(|(h, _)| h == heading)
                .map(|(_, body)| body.clone())
        };
        let superseded = read(
            "# Use Postgres\n\nDate: March 2, 2019\n\n## Status\n\nSuperseded by ADR-0009\n\n\
             ## Decision\n\nServices MUST use Postgres.\n",
        );
        assert_eq!(superseded.found.date.as_deref(), Some("2019-03-02"));
        assert_eq!(
            carried(&superseded, "Original Status").as_deref(),
            Some("Superseded by ADR-0009")
        );
        assert_eq!(carried(&superseded, "Original Date"), None);
        let planned = ready(plan(&superseded, &superseded.found, &settings(&any)));
        assert_eq!(planned.status, "superseded");
        assert_eq!(planned.doc.date, "2019-03-02");
        // Its Status line says superseded too, not "proposed", which would
        // read as a proposal waiting to be accepted.
        assert_eq!(planned.doc.status, "superseded");
        assert!(crate::adr::context_file::render(&planned.doc).contains("\nStatus: superseded\n"));

        // Two lines of status, a prose date and a MADR front matter status.
        let amended = read(
            "# Cache\n\nDate: sometime in 2019\n\n## Status\n\nAccepted\n\nAmended by ADR-0012\n",
        );
        assert_eq!(
            carried(&amended, "Original Status").as_deref(),
            Some("Accepted\n\nAmended by ADR-0012")
        );
        assert_eq!(
            carried(&amended, "Original Date").as_deref(),
            Some("sometime in 2019")
        );
        let madr = read("---\nstatus: superseded by ADR-0123\n---\n# Cache\n");
        assert_eq!(
            carried(&madr, "Original Status").as_deref(),
            Some("superseded by ADR-0123")
        );
        let bare = read("# Cache\n\n* Status: Accepted.\n");
        assert_eq!(carried(&bare, "Original Status"), None);

        // An answer's date in another spelling is taken too.
        let answered = Extraction {
            date: Some("2 Mar 2019".to_string()),
            ..superseded.found.clone()
        };
        let planned = ready(plan(&superseded, &answered, &settings(&any)));
        assert_eq!(planned.doc.date, "2019-03-02");
    }

    #[test]
    fn iso_date_reads_the_spellings_adrs_use() {
        for said in [
            "2019-03-02",
            "2019/03/02",
            "2019.03.02",
            "March 2, 2019",
            "Mar 2, 2019",
            "March 2 2019",
            "Mar 2 2019",
            "2 March 2019",
            "2 Mar 2019",
        ] {
            assert_eq!(iso_date(said).as_deref(), Some("2019-03-02"), "{said}");
        }
        assert_eq!(iso_date("02/03/2019"), None);
        assert_eq!(iso_date("Q1 2019"), None);
    }

    #[test]
    fn sections_a_list_would_lose_are_carried_whole() {
        let read = read(
            "# Deploy with scripts\n\nSee the runbook.\n\n### Note\n\nWritten after #482.\n\n\
             ## Context\n\nWe deploy by hand:\n\n```sh\n# build first\nmake deploy\n```\n\n\
             ## Decision Outcome\n\nDeploys MUST run from CI.\n\n### Rationale\n\n\
             | Option | Cost |\n|---|---|\n| CI | low |\n\n\
             ## References\n\n- #482 reported the timeout\n",
        );
        let headings: Vec<&str> = read.carried.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(
            headings,
            ["Original Context", "Original Context", "Original Rationale"]
        );
        assert!(read.carried[0]
            .1
            .contains("### Note\n\nWritten after #482."));
        assert!(read.carried[1]
            .1
            .contains("```sh\n# build first\nmake deploy\n```"));
        assert!(read.carried[2].1.starts_with("| Option | Cost |"));
        assert_eq!(read.found.context, None);
        assert_eq!(read.found.rationale, None);
        assert_eq!(read.references, ["#482 reported the timeout"]);
        assert!(!is_heading("#482 reported"));
        assert!(is_heading("###"));
    }
}
