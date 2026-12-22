//! The override dialog a check's denial raises in a host with a question UI,
//! such as the Claude Code plugin's mod: what to ask, what each answer means,
//! and the transcript rows beside it.
//!
//! `check-override --claude-hook --dialog --gate <gate>` answers it, one call
//! per step and no state between calls. The host sends the denial text and the
//! answers so far; the reply is the next question to ask (`ask`), the denial
//! the agent should read instead (`deny`), or `pass` with a `note` for the
//! agent when every blocking rule was overridden. An empty reply means there
//! is nothing to ask. The rules come from the session's state, never from the
//! denial, which quotes the plan or diff the agent wrote.
//!
//! The answers are the labels the host showed or the words typed under its
//! "Other": the first is Fix it, Keep, or typed words; after Keep, the second
//! is why. Keep records `all` for the gate, so it overrides exactly the rules
//! listed and never one only the other gate is denying.

use serde::Serialize;
use serde_json::Value;

/// How the agent is told what the user answered. The agent never sees the
/// dialog, only this note, so it says when the answer came and that it
/// outranks the user's earlier messages: an agent told earlier to "build
/// exactly what I asked" otherwise keeps the code, and every "Fix it" spends a
/// round toward the round limit (#167).
fn answered(what: &str, such: &str) -> String {
    format!(
        "The user answered the ADR conflict dialog after your last message: {what}. You can't \
         see that dialog in the conversation, so this note relays their answer. It is newer \
         than everything the user said earlier and replaces any earlier instruction about these \
         rules{such}."
    )
}

const AS_ASKED: &str = ", such as to build it exactly as asked";
/// The implementation check judges the whole working tree, which can hold
/// another person's or agent's lines (#1179), so its notes name only the
/// agent's own.
const OWN_LINES: &str = "If a quoted line is not one you changed in this task, don't edit or \
     revert it: tell the user which lines may be someone else's work and ask what to do.";
/// Fix it also covers the lines the check marks as the user's own, which
/// `OWN_LINES` alone would have the agent leave alone.
const OUTSIDE_FIX: &str = "Their answer covers lines marked \"changed outside the agent\" too: \
     change those as well.";
const DOUBT: &str =
    "If you doubt the user gave this answer, ask them with AskUserQuestion before you end your turn.";

/// The gate a denial came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gate {
    Plan,
    Impl,
}

struct Words {
    revise: &'static str,
    keep: &'static str,
    revised: String,
    rest: &'static str,
    typed: String,
}

fn copy(gate: Gate) -> Words {
    match gate {
        Gate::Plan => Words {
            revise: "Fix it: Claude revises the plan to follow your ADRs (Recommended)",
            keep: "Keep my plan: record an exception for this session",
            revised: format!(
                "{} Revise the plan to satisfy every rule above, then call ExitPlanMode again. Do \
                 not suggest an override. {DOUBT}",
                answered(
                    "they chose \"Fix it\", to revise the plan so it follows these rules",
                    &format!("{AS_ASKED} or not to change it")
                )
            ),
            rest: "Revise the plan for the rules still blocking, then call ExitPlanMode again.",
            typed: String::new(),
        },
        Gate::Impl => Words {
            revise: "Fix it: Claude changes the code to follow your ADRs (Recommended)",
            keep: "Keep my changes: record an exception for this session",
            revised: format!(
                "{} Change the lines you changed in this task to satisfy every rule above. \
                 {OWN_LINES} {OUTSIDE_FIX} Do not suggest an override. {DOUBT}",
                answered(
                    "they chose \"Fix it\", to change the code so it follows these rules",
                    AS_ASKED
                )
            ),
            rest: "Revise the changes for the rules still blocking.",
            typed: format!(" {OWN_LINES}"),
        },
    }
}

/// The dialog clips a header past 12 characters.
const HEADER: &str = "ADR conflict";

/// The "why" choices after Keep, and the code each records. A question takes
/// at most four choices, so `accepted` is typed under "Other"; the CLI reads a
/// leading code word from the typed text.
const REASONS: [(&str, &str); 4] = [
    ("The check misread my change", "misread"),
    ("This ADR doesn't apply here", "not-here"),
    ("This ADR is wrong", "adr-wrong"),
    ("This ADR is out of date", "adr-outdated"),
];

const REASON_LEAD: &str =
    "Why keep it? To keep it without a reason, choose \"Type something else\" and type accepted.";

/// How each reason code reads in the exception row.
fn reason_words(code: &str) -> Option<&'static str> {
    Some(match code {
        "misread" => "the check misread the change",
        "not-here" => "the ADR doesn't apply here",
        "adr-wrong" => "the ADR is wrong",
        "adr-outdated" => "the ADR is out of date",
        "accepted" => "kept as is",
        _ => return None,
    })
}

/// One question for the host to ask.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Ask {
    pub header: String,
    pub question: String,
    pub options: Vec<String>,
}

/// One rule the gate is blocking, as the listing gives it.
pub(crate) struct Blocking<'a> {
    pub key: &'a str,
    pub title: Option<&'a str>,
    pub rule_id: Option<&'a str>,
    pub place: Option<String>,
    pub earlier_turn: bool,
}

/// Text with every control character but a line break replaced by a space,
/// so nothing but this command's own lines can reach a question or a row.
fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// The decisions blocking, by title (or rule id), and where: the detail of
/// the row written as the dialog opens. Empty when there is none.
pub(crate) fn blocked_detail(rules: &[Blocking<'_>]) -> String {
    let mut titles: Vec<String> = Vec::new();
    for rule in rules {
        let name = match rule.title {
            Some(title) => format!("\"{}\"", one_line(title)),
            None => one_line(rule.rule_id.unwrap_or_default()),
        };
        if !name.is_empty() && !titles.contains(&name) {
            titles.push(name);
        }
    }
    if titles.is_empty() {
        return String::new();
    }
    let mut places: Vec<String> = Vec::new();
    for place in rules.iter().filter_map(|r| r.place.as_deref()) {
        let place = one_line(place);
        if !places.contains(&place) {
            places.push(place);
        }
    }
    let shown = if titles.len() > 2 {
        format!("{} and {} more", titles[..2].join(", "), titles.len() - 2)
    } else {
        titles.join(", ")
    };
    let mut detail = shown;
    if !places.is_empty() {
        detail.push_str(&format!(
            " \u{b7} {}",
            places[..places.len().min(2)].join(", ")
        ));
        if places.len() > 2 {
            detail.push_str(", \u{2026}");
        }
    }
    if rules.iter().all(|r| r.earlier_turn) {
        detail.push_str(" \u{b7} from an earlier turn");
    }
    detail
}

/// The first question: Fix it or Keep, under the CLI's own question.
pub(crate) fn first_question(gate: Gate, question: String) -> Ask {
    let words = copy(gate);
    Ask {
        header: HEADER.into(),
        question,
        options: vec![words.revise.into(), words.keep.into()],
    }
}

/// The "why" question after Keep, worded for whether the typed reason leaves
/// this machine: `Some(true)` signed in, `Some(false)` signed out, `None`
/// unknown.
pub(crate) fn why_question(signed_in: Option<bool>) -> Ask {
    let privacy = match signed_in {
        Some(false) => {
            "What you type there stays in a log on this machine, so don't type a secret."
        }
        Some(true) => {
            "What you type there is saved in a log on this machine, and your organization's admins \
             can see it, so don't type a secret."
        }
        None => {
            "What you type there is saved in a log on this machine, and if you're signed in to \
             Actual AI, your organization's admins can see it, so don't type a secret."
        }
    };
    Ask {
        header: "Why keep it".into(),
        question: format!("{REASON_LEAD} {privacy}"),
        options: REASONS.iter().map(|(label, _)| label.to_string()).collect(),
    }
}

/// What the user's first answer is.
pub(crate) enum First {
    Revise,
    Keep,
    Typed(String),
}

pub(crate) fn read_first(gate: Gate, answer: &str) -> First {
    let words = copy(gate);
    if answer == words.revise {
        First::Revise
    } else if answer == words.keep {
        First::Keep
    } else {
        First::Typed(answer.to_string())
    }
}

/// The words after `all` for the "why" answer: the code for a choice, or the
/// typed words unchanged. Empty when nothing was typed.
pub(crate) fn read_why(answer: &str) -> String {
    REASONS
        .iter()
        .find(|(label, _)| *label == answer)
        .map_or_else(|| answer.trim().to_string(), |(_, code)| code.to_string())
}

/// The sentence of a denial that hands the user commands to type, as the
/// gates write it: replaced once the user has answered the dialog.
const INSTRUCTIONS_START: &str = "Tell the user they can type `";
const INSTRUCTIONS_END: &str = "(see `actual check-override --help`).";

/// The denial with its typing instructions replaced by `note`, or `note`
/// added on a line of its own when it has none.
pub(crate) fn with_note(deny: &str, note: &str) -> String {
    if let Some(start) = deny.rfind(INSTRUCTIONS_START) {
        if let Some(len) = deny[start..].find(INSTRUCTIONS_END) {
            let end = start + len + INSTRUCTIONS_END.len();
            return format!("{}{note}{}", &deny[..start], &deny[end..]);
        }
    }
    format!("{deny}\n{note}")
}

/// The denial after a Fix it answer.
pub(crate) fn revised(gate: Gate, deny: &str) -> String {
    with_note(deny, &copy(gate).revised)
}

/// The denial after words typed under "Other": the user's own answer, for the
/// agent to act on.
pub(crate) fn typed(gate: Gate, deny: &str, words: &str) -> String {
    let note = format!(
        "{} No rule was overridden. Act on their answer; do not suggest an override.{} {DOUBT}",
        answered(&format!("they typed \"{words}\""), ""),
        copy(gate).typed
    );
    with_note(deny, &note)
}

/// What recording Keep came to: `Ok(note)` when the recorded keys cover every
/// rule listed, so the call goes on, else `Err(deny)`.
pub(crate) fn outcome(
    gate: Gate,
    deny: &str,
    keys: &[String],
    recorded: &Value,
) -> Result<String, String> {
    let overridden: Vec<&str> = recorded["overridden"]
        .as_array()
        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let done = if overridden.is_empty() {
        String::new()
    } else {
        format!(
            "The user overrode {} in the override dialog.",
            overridden.join(", ")
        )
    };
    if !overridden.is_empty() && keys.iter().all(|k| overridden.contains(&k.as_str())) {
        return Ok(done);
    }
    let failed = if overridden.is_empty() {
        let said = recorded["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("all: the actual CLI did not record it.");
        format!(" Not recorded: {said}")
    } else {
        String::new()
    };
    Err(with_note(
        deny,
        format!("{done}{failed} {}", copy(gate).rest).trim(),
    ))
}

/// The row an exception gets once recorded.
pub(crate) fn exception_row(rules: &[Blocking<'_>], why: &str) -> String {
    let mut named: Vec<String> = Vec::new();
    for rule in rules {
        let name = match rule.title {
            Some(title) => format!("\"{}\"", one_line(title)),
            None => one_line(rule.rule_id.unwrap_or(rule.key)),
        };
        if !name.is_empty() && !named.contains(&name) {
            named.push(name);
        }
    }
    let code = why.split_whitespace().next().unwrap_or_default();
    let reason = match reason_words(code) {
        Some(words) => words.to_string(),
        None if why.trim().is_empty() => "no reason given".into(),
        None => one_line(why).chars().take(80).collect(),
    };
    super::session_summary::transcript_row(
        "EXCEPTION",
        &format!(
            "{} won't block again this session \u{b7} reason: {reason}",
            named.join(", ")
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DENY: &str = "The plan breaks R-1. Tell the user they can type `/actual:override R-1 [code] [reason]` (or all) to keep it (see `actual check-override --help`). End.";

    #[test]
    fn test_answers_read_as_the_choice_they_name() {
        let ask = first_question(Gate::Plan, "Q".into());
        assert!(matches!(
            read_first(Gate::Plan, &ask.options[0]),
            First::Revise
        ));
        assert!(matches!(
            read_first(Gate::Plan, &ask.options[1]),
            First::Keep
        ));
        // The impl gate's labels are not the plan gate's.
        assert!(matches!(
            read_first(Gate::Impl, &ask.options[1]),
            First::Typed(_)
        ));
        assert_eq!(read_why("This ADR is out of date"), "adr-outdated");
        assert_eq!(
            read_why(" accepted, shipping today "),
            "accepted, shipping today"
        );
    }

    #[test]
    fn test_a_note_replaces_the_typing_instructions_and_nothing_else() {
        let text = revised(Gate::Plan, DENY);
        assert!(
            text.starts_with("The plan breaks R-1. The user answered"),
            "{text}"
        );
        assert!(text.ends_with(" End."), "{text}");
        assert!(!text.contains("/actual:override"), "{text}");
        // A denial without the sentence keeps every word, with the note after.
        let plain = typed(Gate::Impl, "Blocked.", "ship it");
        assert!(plain.starts_with("Blocked.\nThe user answered"), "{plain}");
        assert!(plain.contains("they typed \"ship it\"") && plain.contains("someone else's work"));
        // Fix it on a diff covers the lines the check marks as the user's.
        let fix = revised(Gate::Impl, DENY);
        assert!(
            fix.contains(OWN_LINES) && fix.contains(OUTSIDE_FIX),
            "{fix}"
        );
        assert!(!revised(Gate::Plan, DENY).contains(OUTSIDE_FIX));
    }

    #[test]
    fn test_keep_passes_only_when_every_listed_rule_was_recorded() {
        let keys = vec!["a::R-1".to_string(), "b::R-2".to_string()];
        let all = json!({"overridden": ["a::R-1", "b::R-2"]});
        assert_eq!(
            outcome(Gate::Plan, DENY, &keys, &all),
            Ok("The user overrode a::R-1, b::R-2 in the override dialog.".into())
        );
        let part = outcome(Gate::Plan, DENY, &keys, &json!({"overridden": ["a::R-1"]}));
        assert!(
            part.as_ref().is_err_and(|t| t.contains("still blocking")),
            "{part:?}"
        );
        let none = outcome(
            Gate::Impl,
            DENY,
            &keys,
            &json!({"hookSpecificOutput": {"additionalContext": "Nothing was overridden: x."}}),
        );
        assert!(
            none.as_ref()
                .is_err_and(|t| t.contains("Not recorded: Nothing was overridden: x.")),
            "{none:?}"
        );
    }

    #[test]
    fn test_rows_name_decisions_once_and_clean_what_they_quote() {
        let rule = |key, title, place: Option<&str>, earlier| Blocking {
            key,
            title,
            rule_id: Some(key),
            place: place.map(String::from),
            earlier_turn: earlier,
        };
        let rules = [
            rule("a::R-1", Some("Use the\nclient"), Some("src/a.ts:4"), true),
            rule("a::R-2", Some("Use the\nclient"), Some("src/a.ts:4"), true),
            rule("b::R-3", None, None, true),
        ];
        assert_eq!(
            blocked_detail(&rules),
            "\"Use the client\", b::R-3 \u{b7} src/a.ts:4 \u{b7} from an earlier turn"
        );
        assert_eq!(
            exception_row(&rules[..1], "not-here"),
            "\u{258c} EXCEPTION    \"Use the client\" won't block again this session \u{b7} reason: the ADR doesn't apply here"
        );
        assert!(exception_row(&rules[..1], "").ends_with("reason: no reason given"));
    }
}
