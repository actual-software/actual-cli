//! Policies a save accepts but no check can enforce: one that repeats another
//! policy of the same decision, and one whose statement states no
//! requirement, such as a scope or exception bullet read as a policy
//! (`MUST: All Python modules under backend/activities/`).
//!
//! The server saves both, so `actual adr check` reports them as warnings and
//! not as problems: the check's pass or fail stays the server's.
//!
//! "States no requirement" is a heuristic, kept narrow so it rarely flags a
//! real policy: a statement names a requirement when any of its words is a
//! verb or a modal. Without a part-of-speech model, a verb is one of the
//! common verbs below in any of its forms, or a word built to be one
//! (`-ize`, `-ify`). A statement left with no such word, once code spans and
//! paths are set aside, reads as a noun phrase: what a rule covers, not what
//! it requires.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::adr::context_file::ContextFile;

/// Modals, auxiliaries and the adverbs that carry a requirement on their own
/// (`Never block the event loop`).
const MODALS: &str = "must should may might can cannot could shall will would \
     is are was were be been being has have had do does did need needs never always";

/// Common verbs, in their base form, as ADR policies use them.
const VERBS: &str = "\
    abort accept access accommodate acquire activate add adhere aggregate alert allocate allow \
    annotate apply assign associate assume audit authenticate authorize avoid await batch become \
    belong bind block bound bubble build cache calculate call cancel cap capture carry catch \
    check choose clean cleanup clone close come commit communicate compare comply compute \
    configure conform connect consider consume contain control convert coordinate copy cover \
    create deactivate decode default define degrade delegate delete depend deploy deprecate \
    derive describe disconnect discard dispatch display dispose document drop duplicate emit \
    encode encrypt enforce ensure escape evaluate exclude execute exist exit expect expire \
    explain export expose extend fail fall fallback favor favour fetch filter fit flow follow \
    forbid fork format forward free generate get give go govern grant group guard handle \
    happen hash hide hold honor import include indicate infer inherit inject instantiate \
    integrate interact invalidate invoke isolate iterate join keep launch limit lint listen \
    live load locate lock log maintain make manage map match measure merge migrate mirror mock \
    monitor mount move name normalize notify observe omit open operate orchestrate override \
    own parse pass perform persist pick pin poll populate precede prefer prefix prevent produce \
    propagate protect provide publish pull push put query queue raise reach react read receive \
    record redirect reflect register reject relate release rely remain remove rename render \
    replace reply report require reserve reside resolve respect respond restrict retry return \
    reuse revoke rotate route run sanitize save schedule scope select send separate serialize \
    serve set share show sign sit skip sort spawn split start stay stop store stream stub \
    subscribe succeed suffix support surface take talk terminate test throw time timeout trace \
    track transform translate treat trigger trim truncate type unwrap update upgrade use \
    validate verify version wait want watch wrap write";

static MODAL_WORDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| MODALS.split_whitespace().collect());

static VERB_WORDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| VERBS.split_whitespace().collect());

/// The inflections a verb takes, as (ending, what replaces it to give the
/// base form): `retries` → `retry`, `stores` → `store`, `cached` → `cache`.
const INFLECTIONS: &[(&str, &str)] = &[
    ("ies", "y"),
    ("ied", "y"),
    ("es", ""),
    ("s", ""),
    ("ed", ""),
    ("ed", "e"),
    ("d", ""),
    ("ing", ""),
    ("ing", "e"),
];

/// A code span, which names something rather than requiring it.
static CODE_SPAN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`[^`]*`").expect("valid regex"));

/// A path, glob, URL or dotted name: any run holding `/`, `\` or an inner `.`.
static PATH_LIKE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\S*(?:[/\\]|\w\.\w)\S*").expect("valid regex"));

/// A word: letters, with inner apostrophes and hyphens.
static WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z][A-Za-z'-]*").expect("valid regex"));

/// A word built to be a verb.
static VERB_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:ize|izes|ized|ify|ifies|ified)$").expect("valid regex"));

/// A bound a policy block lists beside its policies, read as a policy.
static BOUND_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:in scope|out of scope|exceptions?|scope|applies to)\s*:")
        .expect("valid regex")
});

fn is_verb(word: &str) -> bool {
    if MODAL_WORDS.contains(word) || VERB_WORDS.contains(word) || word.ends_with("n't") {
        return true;
    }
    if VERB_SUFFIX.is_match(word) {
        return true;
    }
    INFLECTIONS.iter().any(|(ending, base_ending)| {
        word.strip_suffix(ending)
            .is_some_and(|stem| VERB_WORDS.contains(format!("{stem}{base_ending}").as_str()))
    })
}

/// Whether `statement` states no requirement: a scope or exception label, a
/// lead-in that ends in a colon, or words with no verb among them.
pub fn states_no_requirement(statement: &str) -> bool {
    if BOUND_LABEL.is_match(statement) || statement.trim_end().ends_with(':') {
        return true;
    }
    let prose = CODE_SPAN.replace_all(statement, " ");
    let prose = PATH_LIKE.replace_all(&prose, " ");
    !WORD
        .find_iter(&prose)
        .any(|word| is_verb(&word.as_str().to_lowercase()))
}

/// A statement as two policies compare: case and runs of whitespace aside,
/// and without a closing full stop.
fn comparable(statement: &str) -> String {
    statement
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches('.')
        .to_lowercase()
}

/// One warning per policy that repeats an earlier one, and per policy that
/// states no requirement, numbered as the decision numbers them.
pub fn policy_warnings(doc: &ContextFile) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut seen: Vec<(String, usize)> = Vec::new();
    for (index, policy) in doc.policies.iter().enumerate() {
        let number = index + 1;
        let statement = policy.statement.trim();
        if statement.is_empty() {
            // The save check refuses it already.
            continue;
        }
        let key = comparable(statement);
        if let Some((_, first)) = seen.iter().find(|(seen_key, _)| *seen_key == key) {
            let earlier = &doc.policies[first - 1];
            warnings.push(if earlier.level == policy.level {
                format!("Policy {number} repeats policy {first}; remove one of them.")
            } else {
                format!(
                    "Policy {number} repeats policy {first}'s statement at another level ({} \
                     and {}); keep the one that holds.",
                    earlier.level.as_str(),
                    policy.level.as_str()
                )
            });
            continue;
        }
        seen.push((key, number));
        if states_no_requirement(statement) {
            warnings.push(format!(
                "Policy {number} states no requirement (\"{statement}\"): it reads as what a \
                 rule covers, such as a scope or exception item. Say what the code must do, \
                 or move the item to the context or the scope."
            ));
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adr::context_file::Policy;
    use crate::rules::types::RuleLevel;

    fn doc(policies: &[(RuleLevel, &str)]) -> ContextFile {
        ContextFile {
            title: "T".to_string(),
            policies: policies
                .iter()
                .map(|(level, statement)| Policy {
                    level: *level,
                    statement: statement.to_string(),
                })
                .collect(),
            ..ContextFile::default()
        }
    }

    #[test]
    fn a_noun_phrase_states_no_requirement() {
        for statement in [
            "All Python modules under backend/src/python/activities/",
            "Database models and ORM entities",
            "Command handlers",
            "In scope: services/**",
            "Out of scope: generated code",
            "Exceptions: test fixtures",
            "The following modules:",
            "`src/legacy/**`",
            "Request classifiers per tenant",
        ] {
            assert!(states_no_requirement(statement), "{statement}");
        }
    }

    #[test]
    fn a_statement_with_a_verb_or_a_modal_states_a_requirement() {
        for statement in [
            "Use Postgres",
            "Services store relational data in Postgres.",
            "Prefer composition over inheritance",
            "Memoize selectors",
            "The gateway classifies requests by tenant",
            "Personal data classified by sensitivity",
            "Never block the event loop",
            "All workflow input and output types MUST inherit from Pydantic BaseModel",
            "Workflow code performs network, database, or file I/O directly.",
            "Work involving network, database, or file I/O happens inside activities.",
            "Webhook handlers retries with backoff",
            "Handlers don't touch `db/`",
            "Errors are cached for a minute",
            "Clients relying on the old API keep working",
        ] {
            assert!(!states_no_requirement(statement), "{statement}");
        }
    }

    #[test]
    fn warns_for_each_repeated_policy_and_each_with_no_requirement() {
        let warnings = policy_warnings(&doc(&[
            (
                RuleLevel::Must,
                "Use the repository layer for database access.",
            ),
            (
                RuleLevel::Must,
                "All Python modules under backend/activities/",
            ),
            (
                RuleLevel::Must,
                "use the repository  layer for database access",
            ),
            (
                RuleLevel::Should,
                "Use the repository layer for database access.",
            ),
            (
                RuleLevel::Must,
                "All Python modules under backend/activities/",
            ),
            (RuleLevel::May, ""),
        ]));
        assert_eq!(
            warnings,
            [
                "Policy 2 states no requirement (\"All Python modules under \
                 backend/activities/\"): it reads as what a rule covers, such as a scope or \
                 exception item. Say what the code must do, or move the item to the context or \
                 the scope.",
                "Policy 3 repeats policy 1; remove one of them.",
                "Policy 4 repeats policy 1's statement at another level (MUST and SHOULD); keep \
                 the one that holds.",
                "Policy 5 repeats policy 2; remove one of them.",
            ]
        );
    }

    #[test]
    fn distinct_policies_that_state_requirements_raise_nothing() {
        assert!(policy_warnings(&doc(&[
            (RuleLevel::Must, "Use Postgres."),
            (RuleLevel::MustNot, "Call the database from handlers."),
        ]))
        .is_empty());
    }
}
