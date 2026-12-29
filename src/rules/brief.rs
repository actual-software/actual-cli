//! Rendering a selection as a brief an agent reads before it edits.
//!
//! # Design
//!
//! A brief is spent context: every line competes with the work the agent is
//! actually doing, which is the inflation this epic exists to avoid. So it
//! carries obligations and nothing else — one heading per decision, then its
//! MUST rules. `SHOULD` and `MAY` are left out deliberately: they are advice,
//! and advice is what a capable agent already has.
//!
//! Two properties of a generated rule set shape the format.
//!
//! **Sibling documents repeat themselves.** Documents of one decision overlap
//! heavily, so identical statements are stated once, under the decision that
//! owns them.
//!
//! **Rule ids are not unique.** On the reference corpus 314 of 694 ids appear
//! in more than one document — `R-CACHE-001` means six different things — so
//! every line is keyed by document *and* id. An id alone would name six rules
//! at once, which is worse than useless in a brief the agent may quote back.
//!
//! Truncation is disclosed rather than silent: a brief showing four of eleven
//! rules says so, because an agent told nothing about the remainder would
//! reasonably read the four as the whole obligation.
//!
//! The brief is bounded twice: rules per decision, and total characters.

use crate::rules::types::{RuleDocument, RuleLevel};

/// One decision's documents, in the order the index ranked them.
pub struct BriefDecision<'a> {
    /// The decision's name, or the slug of a document that names none.
    pub heading: &'a str,
    pub documents: Vec<&'a RuleDocument>,
}

/// Default ceiling on a brief's size, in characters. The reference corpus
/// tokenizes at 2.62 characters per token, so this is about 1.5k tokens: above
/// the median top-5 brief (~1.0k) and the p90 (~1.4k) of the AK-769 set, and
/// well under the ~2.6k that two uncapped decisions cost.
pub const DEFAULT_MAX_CHARS: usize = 4000;

/// Characters per token on the reference corpus, the measurement behind
/// [`DEFAULT_MAX_CHARS`]. Used to turn the characters Actual counts into a
/// token figure for people to read. It is an estimate: the real count depends
/// on the model's tokenizer and on the text, and Actual never tokenizes.
pub const CHARS_PER_TOKEN: f64 = 2.62;

/// Room kept free for the note that names decisions left out entirely.
const OMISSION_NOTE_RESERVE: usize = 64;

/// Render decisions as a brief, or `None` when there is nothing to say: no
/// decisions, none of them stating an obligation, or a cap too small for any
/// rule to fit.
///
/// `rules_per_decision` caps each decision; `max_chars` caps the whole brief.
/// Rules are kept or dropped whole, in rank order, never cut mid-line. The
/// first decision that cannot place a rule ends the brief, so what is left out
/// is always the lowest-ranked tail, and a note says how many decisions it was.
///
/// The brief opens with a sentence saying what it is and which file it is
/// about. Hook context is meant to be project information, and a bare run of
/// `MUST` lines reads like a command arriving from nowhere — which is what an
/// injection looks like. The rule lines themselves keep the rules' own words.
pub fn render_brief(
    file: &str,
    decisions: &[BriefDecision<'_>],
    rules_per_decision: usize,
    max_chars: usize,
) -> Option<String> {
    render_brief_shown(file, decisions, rules_per_decision, max_chars)
        .map(|rendered| rendered.brief)
}

/// A rendered brief, and what it gave the agent.
pub struct ShownBrief<'a> {
    pub brief: String,
    /// Which of the decisions the brief contributed everything it could, by
    /// position. A caller that remembers what an agent has been told records
    /// only those. That means a decision shown in full, and one trimmed only
    /// to `rules_per_decision` — the cap is a ceiling on what the decision can
    /// ever contribute, so a later read cannot show more. A decision
    /// `max_chars` left out or trimmed is not named: a read with less
    /// competition can still fit it whole.
    pub shown: Vec<usize>,
    /// Every document with at least one rule line in the brief, in brief
    /// order, however its decision was trimmed.
    pub reached: Vec<&'a RuleDocument>,
}

/// [`render_brief`], also saying which decisions it contributed everything it
/// could and which documents' rules it carried.
pub fn render_brief_shown<'a>(
    file: &str,
    decisions: &[BriefDecision<'a>],
    rules_per_decision: usize,
    max_chars: usize,
) -> Option<ShownBrief<'a>> {
    let candidates: Vec<(usize, &str, Vec<Line<'a>>)> = decisions
        .iter()
        .enumerate()
        .filter_map(|(position, decision)| {
            let lines = decision_lines(decision);
            (!lines.is_empty()).then_some((position, decision.heading, lines))
        })
        .collect();

    let frame = format!("This repository's own rules that apply to `{file}`:");
    // Keeping room for the omission note can cost a decision that would fit
    // alone, so a brief that comes out empty is packed again without it.
    pack(&frame, &candidates, rules_per_decision, max_chars, true)
        .or_else(|| pack(&frame, &candidates, rules_per_decision, max_chars, false))
}

/// One packing pass. With `reserve_note`, room is kept for the omission note
/// whenever it is or may yet be owed; without, the note is added only if it
/// still fits, so the cap holds either way.
fn pack<'a>(
    frame: &str,
    candidates: &[(usize, &str, Vec<Line<'a>>)],
    rules_per_decision: usize,
    max_chars: usize,
    reserve_note: bool,
) -> Option<ShownBrief<'a>> {
    let mut used = frame.chars().count();
    let mut blocks: Vec<String> = Vec::new();
    let mut shown: Vec<usize> = Vec::new();
    let mut reached: Vec<&'a RuleDocument> = Vec::new();
    let mut omitted = 0usize;

    for (at, (position, heading, lines)) in candidates.iter().enumerate() {
        let later = candidates.len() - at - 1;
        // The note is owed if this is not the last decision.
        let reserve = if reserve_note && later > 0 {
            OMISSION_NOTE_RESERVE
        } else {
            0
        };
        let total = lines.len();
        let fit = (1..=total.min(rules_per_decision)).rev().find_map(|shown| {
            let block = decision_block(heading, &lines[..shown], total);
            // +2 for the blank line that joins blocks.
            (used + 2 + block.chars().count() + reserve <= max_chars).then_some((block, shown))
        });
        match fit {
            Some((block, placed)) => {
                used += 2 + block.chars().count();
                blocks.push(block);
                for &(_, source) in &lines[..placed] {
                    if !reached.iter().any(|seen| std::ptr::eq(*seen, source)) {
                        reached.push(source);
                    }
                }
                // Briefed means "everything this decision could contribute
                // was shown". `rules_per_decision` is a ceiling on that: a
                // decision cut only by the per-decision cap can never show
                // more on a later read, so repeating it adds no rule and the
                // once-per-session promise would never be kept. A cut by
                // `max_chars` is different — a read with less competition can
                // fit the decision whole — so that one stays eligible.
                if placed == total.min(rules_per_decision) {
                    shown.push(*position);
                }
            }
            None => {
                omitted = candidates.len() - at;
                break;
            }
        }
    }

    if blocks.is_empty() {
        return None;
    }
    if omitted > 0 {
        let noun = if omitted == 1 {
            "decision"
        } else {
            "decisions"
        };
        let note = format!("({omitted} more {noun} not shown)");
        if used + 2 + note.chars().count() <= max_chars {
            blocks.push(note);
        }
    }
    Some(ShownBrief {
        brief: format!("{frame}\n\n{}", blocks.join("\n\n")),
        shown,
        reached,
    })
}

fn decision_block(heading: &str, shown: &[Line<'_>], total: usize) -> String {
    let lines: Vec<&str> = shown.iter().map(|(line, _)| line.as_str()).collect();
    let mut block = format!("## {heading}\n{}", lines.join("\n"));
    if total > shown.len() {
        block.push_str(&format!("\n- ({} of {total} rules shown)", shown.len()));
    }
    block
}

/// `RuleLevel::as_str` is the serialized form (`MUST_NOT`); a brief is prose
/// the model reads, so it gets the written form.
fn level_word(level: RuleLevel) -> &'static str {
    match level {
        RuleLevel::MustNot => "MUST NOT",
        _ => "MUST",
    }
}

/// A rule line, and the document it was written under.
type Line<'a> = (String, &'a RuleDocument);

/// Every obligation of a decision as a line, identical statements merged
/// under the first document that stated them.
fn decision_lines<'a>(decision: &BriefDecision<'a>) -> Vec<Line<'a>> {
    let mut lines: Vec<Line<'a>> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();

    for &document in &decision.documents {
        let slug = document.slug().unwrap_or("<unnamed>");
        for rule in &document.rules {
            if !matches!(rule.level, RuleLevel::Must | RuleLevel::MustNot) {
                continue;
            }
            if seen.contains(&rule.statement.as_str()) {
                continue;
            }
            seen.push(&rule.statement);
            let line = format!(
                "- [{slug}/{}] {} {}",
                rule.id,
                level_word(rule.level),
                rule.statement
            );
            lines.push((line, document));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use crate::rules::parse_rule_document;

    const FILE: &str = "services/auth/token.ts";

    fn doc(slug: &str, title: &str, rules: &str) -> RuleDocument {
        let text = format!(
            "# {title}\n\nThese rules are ALWAYS ACTIVE everywhere.\n\n### Rules\n\n{rules}\n"
        );
        parse_rule_document(
            &PathBuf::from(format!("/repo/.actual/rules/{slug}.md")),
            &text,
        )
        .expect("fixture parses")
    }

    fn decision<'a>(heading: &'a str, documents: Vec<&'a RuleDocument>) -> BriefDecision<'a> {
        BriefDecision { heading, documents }
    }

    #[test]
    fn test_brief_carries_obligations_under_the_decision() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: sign with HS256.",
        );
        let brief = render_brief(
            FILE,
            &[decision("Adopt RS256", vec![&a])],
            8,
            DEFAULT_MAX_CHARS,
        )
        .expect("a brief");

        assert!(brief.contains("\n\n## Adopt RS256\n"), "{brief}");
        assert!(brief.contains("- [cross-cutting-signing-e410/R-A-001] MUST sign with RS256."));
        assert!(brief.contains("[cross-cutting-signing-e410/R-A-002] MUST NOT sign with HS256."));
    }

    /// Advice is left out: a brief states obligations only.
    #[test]
    fn test_brief_leaves_out_should_and_may() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.\n- **R-A-002** SHOULD: rotate quarterly.\n- **R-A-003** MAY: cache the key.",
        );
        let brief = render_brief(
            FILE,
            &[decision("Adopt RS256", vec![&a])],
            8,
            DEFAULT_MAX_CHARS,
        )
        .expect("a brief");

        assert!(brief.contains("R-A-001"));
        assert!(!brief.contains("R-A-002"), "{brief}");
        assert!(!brief.contains("R-A-003"), "{brief}");
    }

    /// Siblings restate the same obligation; the agent needs it once. The
    /// line keeps the document that stated it first.
    #[test]
    fn test_identical_statements_across_siblings_are_stated_once() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        let b = doc(
            "cross-cutting-verification-a1b2",
            "Adopt RS256: Token Verification",
            "- **R-B-001** MUST: sign with RS256.\n- **R-B-002** MUST: check revocation.",
        );
        let brief = render_brief(
            FILE,
            &[decision("Adopt RS256", vec![&a, &b])],
            8,
            DEFAULT_MAX_CHARS,
        )
        .expect("a brief");

        assert_eq!(brief.matches("sign with RS256.").count(), 1, "{brief}");
        assert!(
            brief.contains("cross-cutting-signing-e410/R-A-001"),
            "{brief}"
        );
        assert!(
            brief.contains("cross-cutting-verification-a1b2/R-B-002"),
            "{brief}"
        );
    }

    /// Rule ids repeat across documents, so a line names both. Two documents
    /// carrying `R-A-001` for different rules must stay distinguishable.
    #[test]
    fn test_lines_are_keyed_by_document_and_rule_id() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        let b = doc(
            "cross-cutting-caching-a1b2",
            "Adopt RS256: Key Caching",
            "- **R-A-001** MUST: cache public keys for an hour.",
        );
        let brief = render_brief(
            FILE,
            &[decision("Adopt RS256", vec![&a, &b])],
            8,
            DEFAULT_MAX_CHARS,
        )
        .expect("a brief");

        assert!(
            brief.contains("[cross-cutting-signing-e410/R-A-001]"),
            "{brief}"
        );
        assert!(
            brief.contains("[cross-cutting-caching-a1b2/R-A-001]"),
            "{brief}"
        );
    }

    /// A truncated brief says what it left out.
    #[test]
    fn test_truncation_is_disclosed() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: one.\n- **R-A-002** MUST: two.\n- **R-A-003** MUST: three.",
        );
        let brief = render_brief(
            FILE,
            &[decision("Adopt RS256", vec![&a])],
            2,
            DEFAULT_MAX_CHARS,
        )
        .expect("a brief");

        assert!(brief.contains("R-A-001"));
        assert!(brief.contains("R-A-002"));
        assert!(!brief.contains("R-A-003"), "{brief}");
        assert!(brief.contains("(2 of 3 rules shown)"), "{brief}");
    }

    /// An untruncated brief does not carry the disclosure.
    #[test]
    fn test_untruncated_brief_says_nothing_about_counts() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: one.",
        );
        let brief = render_brief(
            FILE,
            &[decision("Adopt RS256", vec![&a])],
            8,
            DEFAULT_MAX_CHARS,
        )
        .expect("a brief");

        assert!(!brief.contains("rules shown"), "{brief}");
    }

    /// Several decisions are separated, each under its own heading.
    #[test]
    fn test_decisions_are_separate_blocks() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        let b = doc(
            "cross-cutting-pinning-c3d4",
            "Pin Providers: Terraform",
            "- **R-B-001** MUST: pin providers.",
        );
        let brief = render_brief(
            FILE,
            &[
                decision("Adopt RS256", vec![&a]),
                decision("Pin Providers", vec![&b]),
            ],
            8,
            DEFAULT_MAX_CHARS,
        )
        .expect("a brief");

        assert!(brief.contains("## Adopt RS256"));
        assert!(brief.contains("\n\n## Pin Providers"), "{brief}");
    }

    /// Nothing to say is `None`, not an empty heading: the hook turns this
    /// into silence.
    #[test]
    fn test_nothing_to_say_is_none() {
        assert_eq!(render_brief(FILE, &[], 8, DEFAULT_MAX_CHARS), None);

        let advice_only = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** SHOULD: rotate quarterly.",
        );
        assert_eq!(
            render_brief(
                FILE,
                &[decision("Adopt RS256", vec![&advice_only])],
                8,
                DEFAULT_MAX_CHARS
            ),
            None
        );
    }

    /// A cap of zero is the same as nothing to say, rather than a heading
    /// with no rules under it.
    #[test]
    fn test_a_cap_of_zero_says_nothing() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        assert_eq!(
            render_brief(
                FILE,
                &[decision("Adopt RS256", vec![&a])],
                0,
                DEFAULT_MAX_CHARS
            ),
            None
        );
    }

    /// The brief says what it is and which file it is about before any rule,
    /// so it reads as project information rather than a bare command.
    #[test]
    fn test_brief_opens_with_a_factual_frame() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        let brief = render_brief(
            FILE,
            &[decision("Adopt RS256", vec![&a])],
            8,
            DEFAULT_MAX_CHARS,
        )
        .expect("a brief");

        assert!(
            brief.starts_with(
                "This repository's own rules that apply to `services/auth/token.ts`:\n\n"
            ),
            "{brief}"
        );
    }

    /// The total cap drops whole rules, never half a line, and says so.
    #[test]
    fn test_total_cap_drops_whole_rules_and_discloses() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: one.\n- **R-A-002** MUST: two.\n- **R-A-003** MUST: three.",
        );
        let full = render_brief(FILE, &[decision("Adopt RS256", vec![&a])], 8, 10_000).unwrap();
        let cap = full.chars().count() - 5;
        let brief = render_brief(FILE, &[decision("Adopt RS256", vec![&a])], 8, cap).unwrap();

        assert!(brief.chars().count() <= cap, "{brief}");
        assert!(brief.contains("R-A-001"), "{brief}");
        assert!(!brief.contains("R-A-003"), "{brief}");
        assert!(brief.contains("rules shown)"), "{brief}");
    }

    /// A decision that does not fit is named as left out, not dropped quietly.
    #[test]
    fn test_decisions_beyond_the_cap_are_disclosed() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        let b = doc(
            "cross-cutting-pinning-c3d4",
            "Pin Providers: Terraform",
            "- **R-B-001** MUST: pin providers.",
        );
        let decisions = [
            decision("Adopt RS256", vec![&a]),
            decision("Pin Providers", vec![&b]),
        ];
        let both = render_brief(FILE, &decisions, 8, 10_000).unwrap();
        let brief = render_brief(FILE, &decisions, 8, both.chars().count() - 1).unwrap();

        assert!(brief.contains("## Adopt RS256"), "{brief}");
        assert!(!brief.contains("## Pin Providers"), "{brief}");
        assert!(brief.contains("(1 more decision not shown)"), "{brief}");
    }

    /// More than one decision left out is disclosed in the plural.
    #[test]
    fn test_several_decisions_beyond_the_cap_are_disclosed_in_the_plural() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        let b = doc(
            "cross-cutting-pinning-c3d4",
            "Pin Providers: Terraform",
            "- **R-B-001** MUST: pin every provider to an exact version in the lockfile.",
        );
        let c = doc(
            "cross-cutting-logging-f5a6",
            "Structured Logging: Services",
            "- **R-C-001** MUST: emit structured JSON logs with a correlation id attached.",
        );
        let decisions = [
            decision("Adopt RS256", vec![&a]),
            decision("Pin Providers", vec![&b]),
            decision("Structured Logging", vec![&c]),
        ];
        let first_only = render_brief(FILE, &decisions[..1], 8, 10_000).unwrap();
        let cap = first_only.chars().count() + OMISSION_NOTE_RESERVE;
        let brief = render_brief(FILE, &decisions, 8, cap).unwrap();

        assert!(brief.contains("## Adopt RS256"), "{brief}");
        assert!(brief.contains("(2 more decisions not shown)"), "{brief}");
    }

    /// A smaller decision never fills a gap left by a higher-ranked one that
    /// did not fit: what is left out is the tail, so the note's count is true.
    #[test]
    fn test_a_lower_decision_is_not_shown_past_a_higher_one_that_did_not_fit() {
        let long = doc(
            "cross-cutting-pinning-c3d4",
            "Pin Providers: Terraform",
            "- **R-B-001** MUST: pin every provider to an exact version in the lockfile and never use a floating range.",
        );
        let short = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign.",
        );
        let decisions = [
            decision("Pin Providers", vec![&long]),
            decision("Adopt RS256", vec![&short]),
        ];
        let short_only = render_brief(FILE, &decisions[1..], 8, 10_000).unwrap();
        let cap = short_only.chars().count();

        assert_eq!(render_brief(FILE, &decisions, 8, cap), None);
    }

    /// The per-decision cap is a ceiling on what a decision can contribute,
    /// so a decision trimmed only by that cap is reported shown: a later read
    /// could not add a rule, and leaving it eligible would repeat the same
    /// block for the whole session.
    #[test]
    fn test_a_decision_cut_only_by_rules_per_decision_is_reported_shown() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: sign with HS256.",
        );
        let b = doc(
            "cross-cutting-pinning-c3d4",
            "Pin Providers: Terraform",
            "- **R-B-001** MUST: pin every provider.",
        );
        let decisions = [
            decision("Adopt RS256", vec![&a]),
            decision("Pin Providers", vec![&b]),
        ];
        let ShownBrief { brief, shown, .. } =
            render_brief_shown(FILE, &decisions, 1, DEFAULT_MAX_CHARS).expect("a brief");

        assert!(brief.contains("(1 of 2 rules shown)"), "{brief}");
        // Both: the first trimmed to the cap, the second whole.
        assert_eq!(shown, vec![0, 1]);
    }

    /// The same holds when the character cap, not the per-decision cap, is
    /// what trimmed the decision.
    #[test]
    fn test_a_decision_cut_by_the_character_cap_is_not_reported_shown() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: sign with HS256 or any shared secret algorithm at all.",
        );
        let decisions = [decision("Adopt RS256", vec![&a])];
        let full = render_brief_shown(FILE, &decisions, 8, DEFAULT_MAX_CHARS).unwrap();
        assert_eq!(full.shown, vec![0]);

        let one_rule = render_brief(FILE, &decisions, 1, DEFAULT_MAX_CHARS).unwrap();
        let ShownBrief { brief, shown, .. } =
            render_brief_shown(FILE, &decisions, 8, one_rule.chars().count()).expect("a brief");

        assert!(brief.contains("(1 of 2 rules shown)"), "{brief}");
        assert!(shown.is_empty(), "{shown:?}");
    }

    fn slugs<'a>(reached: &[&'a RuleDocument]) -> Vec<&'a str> {
        reached
            .iter()
            .map(|document| document.slug().unwrap())
            .collect()
    }

    /// Three documents with a rule each that no other states: two for one
    /// decision, one for another.
    fn reach_fixture() -> [RuleDocument; 3] {
        [
            doc(
                "cross-cutting-signing-e410",
                "Adopt RS256: Token Signing",
                "- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: sign with HS256.",
            ),
            doc(
                "cross-cutting-verification-a1b2",
                "Adopt RS256: Token Verification",
                "- **R-B-001** MUST: check revocation before trusting any token.",
            ),
            doc(
                "cross-cutting-pinning-c3d4",
                "Pin Providers: Terraform",
                "- **R-C-001** MUST: pin every provider.",
            ),
        ]
    }

    #[test]
    fn test_reached_names_every_document_of_a_whole_brief_in_order() {
        let [a, b, c] = reach_fixture();
        let decisions = [
            decision("Adopt RS256", vec![&a, &b]),
            decision("Pin Providers", vec![&c]),
        ];

        let rendered = render_brief_shown(FILE, &decisions, 8, DEFAULT_MAX_CHARS).unwrap();

        assert_eq!(
            slugs(&rendered.reached),
            [
                "cross-cutting-signing-e410",
                "cross-cutting-verification-a1b2",
                "cross-cutting-pinning-c3d4"
            ]
        );
    }

    /// A decision the character cap cut after its first rule is not shown,
    /// but the document that rule came from was reached. The document whose
    /// rule was cut, and the decision left out, were not.
    #[test]
    fn test_reached_counts_a_decision_the_character_cap_cut_short() {
        let [a, b, c] = reach_fixture();
        let decisions = [
            decision("Adopt RS256", vec![&a, &b]),
            decision("Pin Providers", vec![&c]),
        ];
        let first_rule = render_brief(FILE, &decisions[..1], 1, DEFAULT_MAX_CHARS).unwrap();

        let rendered = render_brief_shown(FILE, &decisions, 8, first_rule.chars().count()).unwrap();

        assert!(
            rendered.brief.contains("(1 of 3 rules shown)"),
            "{}",
            rendered.brief
        );
        assert!(rendered.shown.is_empty(), "{:?}", rendered.shown);
        assert_eq!(slugs(&rendered.reached), ["cross-cutting-signing-e410"]);
    }

    /// The per-decision cap works the same way: a document none of whose
    /// rules made the cut was not reached.
    #[test]
    fn test_reached_leaves_out_a_document_the_per_decision_cap_cut() {
        let [a, b, c] = reach_fixture();
        let decisions = [
            decision("Adopt RS256", vec![&a, &b]),
            decision("Pin Providers", vec![&c]),
        ];

        let rendered = render_brief_shown(FILE, &decisions, 2, DEFAULT_MAX_CHARS).unwrap();

        assert_eq!(rendered.shown, vec![0, 1]);
        assert_eq!(
            slugs(&rendered.reached),
            ["cross-cutting-signing-e410", "cross-cutting-pinning-c3d4"]
        );
    }

    /// A document whose only obligation repeats one an earlier document
    /// stated has no line of its own, so it was not reached.
    #[test]
    fn test_reached_leaves_out_a_document_whose_rules_were_all_merged() {
        let [a, _, _] = reach_fixture();
        let repeat = doc(
            "cross-cutting-verification-a1b2",
            "Adopt RS256: Token Verification",
            "- **R-B-001** MUST: sign with RS256.",
        );

        let rendered = render_brief_shown(
            FILE,
            &[decision("Adopt RS256", vec![&a, &repeat])],
            8,
            DEFAULT_MAX_CHARS,
        )
        .unwrap();

        assert_eq!(slugs(&rendered.reached), ["cross-cutting-signing-e410"]);
    }

    /// The invariant: whatever the cap, a brief never exceeds it.
    #[test]
    fn test_a_brief_never_exceeds_its_cap() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.\n- **R-A-002** MUST NOT: sign with HS256.",
        );
        let b = doc(
            "cross-cutting-pinning-c3d4",
            "Pin Providers: Terraform",
            "- **R-B-001** MUST: pin every provider to an exact version in the lockfile and never use a floating range.",
        );
        let c = doc(
            "cross-cutting-logging-f5a6",
            "Structured Logging: Services",
            "- **R-C-001** MUST: log.",
        );
        let decisions = [
            decision("Adopt RS256", vec![&a]),
            decision("Pin Providers", vec![&b]),
            decision("Structured Logging", vec![&c]),
        ];
        for cap in 0..=600 {
            if let Some(brief) = render_brief(FILE, &decisions, 8, cap) {
                assert!(brief.chars().count() <= cap, "cap {cap}: {brief}");
            }
        }
    }

    /// A decision that fits the cap alone is shown even when a lower one
    /// does not fit, and the cap holds.
    #[test]
    fn test_a_fitting_decision_survives_a_lower_one_that_does_not_fit() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        let b = doc(
            "cross-cutting-pinning-c3d4",
            "Pin Providers: Terraform",
            "- **R-B-001** MUST: pin every provider to an exact version in the lockfile.",
        );
        let top_only = render_brief(FILE, &[decision("Adopt RS256", vec![&a])], 8, 10_000).unwrap();
        let cap = top_only.chars().count();
        let decisions = [
            decision("Adopt RS256", vec![&a]),
            decision("Pin Providers", vec![&b]),
        ];
        let brief = render_brief(FILE, &decisions, 8, cap).expect("the top decision fits");

        assert!(brief.contains("## Adopt RS256"), "{brief}");
        assert!(brief.chars().count() <= cap, "{brief}");
    }

    /// A cap too small for any rule is silence, like a cap of zero rules.
    #[test]
    fn test_a_cap_too_small_for_any_rule_says_nothing() {
        let a = doc(
            "cross-cutting-signing-e410",
            "Adopt RS256: Token Signing",
            "- **R-A-001** MUST: sign with RS256.",
        );
        assert_eq!(
            render_brief(FILE, &[decision("Adopt RS256", vec![&a])], 8, 10),
            None
        );
    }
}
