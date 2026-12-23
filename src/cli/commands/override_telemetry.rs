//! The OpenTelemetry event `actual check-override` sends when a human
//! overrides rules: one [`otlp::GATE_EVALUATED`] record per logical ADR among
//! the rule files the override names, with `actual.gate.outcome` set to
//! `overridden`.
//!
//! # Design
//!
//! **Every override is sent.** Each run is a separate human act, so nothing
//! is deduplicated: two rules of one ADR in one run make one record, and the
//! same override run twice makes two. A rule file without a v2 header has no
//! ADR id, so it sends nothing.
//!
//! **Which gates had denied it.** `actual.gate.denied_types` names each gate,
//! `planning` or `implementation`, whose loop in this session had denied one
//! of the rules the record's ADR was overridden for at any point, read from
//! the deny counts the gates keep. Empty means the human overrode before any
//! denial. Its meaning is unchanged since 0.11.0, so stored records read the
//! same across versions.
//!
//! **Which gates it was blocking.** `actual.override.blocking_types` names
//! the gates whose latest decision denied one of those rules (see
//! [`LoopState::blocking`](super::governance_session::LoopState::blocking)).
//! Empty means none was blocking when overridden — overridden before any
//! denial, or after a later round stopped denying it — which tells a
//! pre-emptive override from the override of a live breach.
//!
//! **How it was issued.** `actual.override.source` is `terminal`,
//! `session_prompt` or `session_dialog`, or `agent` when the agent overrode the
//! rule itself, whose code is always `other` and whose words are never sent.
//!
//! **Why.** `actual.override.reason` is the override's reason code
//! (`misread`, `not-here`, `adr-wrong`, `adr-outdated`, `accepted`, or
//! `other` for typed text that names no code), empty when no reason was
//! given. Only an `other` override also records its typed text, as
//! `actual.override.reason_text`, stripped of anything that looks like a
//! secret and cut to [`reason_text::MAX_CHARS`] characters, and the uploader
//! sends it only in a request carrying the sign-in's token. Text typed with
//! a named code is never sent.
//!
//! **Nothing without an output.** With telemetry opted out, or no output
//! resolved (a release build has its default), [`report`] returns before it
//! reads the rules, the session or any id.

use std::path::Path;

use super::brief_telemetry::{self, BriefedAdr};
use super::check_engine::override_keys;
use super::governance_session::{
    self, GovernanceSession, LoopState, OverrideReasonCode, OverrideSource,
};
use crate::reason_text;
use crate::rules::types::RuleDocument;
use crate::telemetry::otlp;

/// Report the override of `keys` that `check-override` just recorded for
/// `session_id`, issued via `source` with `reason_code` and the typed
/// `reason`. Best-effort and silent, like the override's other events.
pub(super) fn report(
    rules_dir: &Path,
    session_id: &str,
    keys: &[String],
    source: OverrideSource,
    reason_code: Option<OverrideReasonCode>,
    reason: Option<&str>,
) {
    let Some(destination) = brief_telemetry::Destination::resolve() else {
        return;
    };
    let documents = crate::rules::read_rule_sources_in(rules_dir)
        .map(|sources| crate::rules::parse_rule_sources(sources).documents)
        .unwrap_or_default();
    let session = governance_session::load(session_id, rules_dir);
    let adrs = overridden_adrs(&documents, keys, &session);
    if adrs.is_empty() {
        return;
    }
    let text = match reason_code {
        Some(OverrideReasonCode::Other) => reason.and_then(reason_text::shareable),
        _ => None,
    };
    let reason = otlp::OverrideReason {
        code: reason_code.map(OverrideReasonCode::as_str),
        text: text.as_deref(),
    };
    let origin = otlp::Origin::resolve();
    let records = adrs
        .iter()
        .map(|(adr, gates)| {
            let gates = otlp::OverriddenGates {
                denied: &gates.denied,
                blocking: &gates.blocking,
            };
            origin.overridden(
                session_id,
                &adr.key,
                &adr.adr_ids,
                gates,
                source.as_str(),
                reason,
            )
        })
        .collect();
    destination.deliver(records);
}

/// The gates, planning first, an override record names.
#[derive(Debug, Default, PartialEq, Eq)]
struct Gates {
    /// Gates whose loop in the session had denied an overridden rule.
    denied: Vec<&'static str>,
    /// Gates whose latest decision denied an overridden rule.
    blocking: Vec<&'static str>,
}

/// The logical ADRs among the files `keys` name, each with the gates in
/// `session` that had denied, and that were blocking, a rule it was
/// overridden for.
fn overridden_adrs(
    documents: &[RuleDocument],
    keys: &[String],
    session: &GovernanceSession,
) -> Vec<(BriefedAdr, Gates)> {
    let named: Vec<(&RuleDocument, Vec<String>)> = documents
        .iter()
        .map(|document| {
            let named: Vec<String> = override_keys(document)
                .filter(|key| keys.contains(key))
                .collect();
            (document, named)
        })
        .filter(|(_, named)| !named.is_empty())
        .collect();
    brief_telemetry::logical_adrs(named.iter().map(|(document, _)| *document))
        .into_iter()
        .map(|adr| {
            let overridden: Vec<&String> = named
                .iter()
                .filter(|(document, _)| adr_key(document).as_deref() == Some(adr.key.as_str()))
                .flat_map(|(_, named)| named)
                .collect();
            let stages = |hit: fn(&LoopState, &str) -> bool| -> Vec<&'static str> {
                [
                    ("planning", &session.plan),
                    ("implementation", &session.diff),
                ]
                .into_iter()
                .filter(|(_, state)| overridden.iter().any(|key| hit(state, key)))
                .map(|(stage, _)| stage)
                .collect()
            };
            let gates = Gates {
                denied: stages(|state, key| state.deny_counts.get(key).is_some_and(|&n| n > 0)),
                blocking: stages(LoopState::is_blocking),
            };
            (adr, gates)
        })
        .collect()
}

/// The key `document` counts under in [`brief_telemetry::logical_adrs`].
fn adr_key(document: &RuleDocument) -> Option<String> {
    brief_telemetry::logical_adrs([document])
        .pop()
        .map(|adr| adr.key)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    use super::super::brief_telemetry::tests::{attribute, take_captured};
    use crate::rules::check::ArtifactKind;
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use serde_json::json;
    use tempfile::tempdir;

    /// A v2 rule file with rules `R-<adr_id>-1` and `R-<adr_id>-2`, in
    /// `group` when one is given.
    pub(in crate::cli::commands) fn v2_rule(adr_id: &str, group: Option<&str>) -> String {
        let group = group.map_or(String::new(), |g| format!("    candidate_group_id: {g}\n"));
        format!(
            "---\nversion: 2\nname: {adr_id}\ndescription: \"{adr_id}\"\nmetadata:\n  actual:\n    adr_id: {adr_id}\n    status: accepted\n{group}---\n# Token Handling: {adr_id}\n\nThese rules are ALWAYS ACTIVE for OAuth token handling in `services/auth/oauth/`.\n\n### Rules\n\n- **R-{adr_id}-1** MUST: follow {adr_id}.\n- **R-{adr_id}-2** MUST NOT: skip {adr_id}.\n"
        )
    }

    const LEGACY: &str = "# Pin Providers: Terraform\n\nThese rules are ALWAYS ACTIVE for Terraform configuration in `infra/terraform/`.\n\n### Rules\n\n- **R-B-001** MUST: pin providers.\n";

    const WITH_FILE: &str = "telemetry:\n  otlp_file: /tmp/actual-otlp-override-test.jsonl\n";

    const SESSION: &str = "s1";

    /// Run `body` with a scratch config dir whose config sets `config`, and a
    /// rules dir holding two files of the group `grp-sign`, one file with no
    /// group, and one without a v2 header.
    fn with_rules(config: &str, body: impl FnOnce(&Path, &Path)) {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _guards: Vec<EnvGuard> = [
            "ACTUAL_CONFIG",
            "ACTUAL_NO_TELEMETRY",
            "ACTUAL_OTLP_LOGS_ENDPOINT",
            "ACTUAL_OTLP_FILE",
            "TRACEPARENT",
        ]
        .into_iter()
        .map(EnvGuard::remove)
        .collect();
        std::fs::write(home.path().join("config.yaml"), config).unwrap();
        let rules = tempdir().unwrap();
        for (file, text) in [
            ("signing-a1.md", v2_rule("adr-sign-1", Some("grp-sign"))),
            ("signing-a2.md", v2_rule("adr-sign-2", Some("grp-sign"))),
            ("rotation.md", v2_rule("adr-rotate", None)),
            ("legacy.md", LEGACY.to_string()),
        ] {
            std::fs::write(rules.path().join(file), text).unwrap();
        }
        take_captured();
        body(home.path(), rules.path());
    }

    /// The `--rule` key for rule `n` of the v2 file `slug`, whose ADR is `adr_id`.
    fn rule(slug: &str, adr_id: &str, n: u8) -> String {
        governance_session::key(slug, &format!("R-{adr_id}-{n}"))
    }

    /// [`report`] for an override issued from a terminal.
    fn report_from_terminal(rules: &Path, session_id: &str, keys: &[String]) {
        report(
            rules,
            session_id,
            keys,
            OverrideSource::Terminal,
            None,
            None,
        );
    }

    fn deny(rules: &Path, kind: ArtifactKind, key: &str) {
        let mut session = governance_session::load(SESSION, rules);
        session.record_denial(kind, key);
        governance_session::store(SESSION, rules, &session);
    }

    /// The records reported since the last call as (ADR ref, ADR ids, denied
    /// gates, blocking gates), sorted by ref. Each was issued from a terminal.
    fn reported() -> Vec<(
        String,
        serde_json::Value,
        serde_json::Value,
        serde_json::Value,
    )> {
        let mut reported: Vec<_> = take_captured()
            .iter()
            .map(|record| {
                assert_eq!(record["eventName"], otlp::GATE_EVALUATED);
                assert_eq!(attribute(record, "actual.gate.outcome"), "overridden");
                assert_eq!(attribute(record, "actual.session.id"), SESSION);
                assert_eq!(attribute(record, "actual.agent.id"), "");
                assert_eq!(attribute(record, "actual.override.source"), "terminal");
                (
                    attribute(record, "actual.adr.ref")
                        .as_str()
                        .unwrap()
                        .to_string(),
                    attribute(record, "actual.adr.ids"),
                    attribute(record, "actual.gate.denied_types"),
                    attribute(record, "actual.override.blocking_types"),
                )
            })
            .collect();
        reported.sort_by(|a, b| a.0.cmp(&b.0));
        reported
    }

    /// Files sharing a group make one record listing each file's id, and a
    /// file with no group makes its own. With no denial in the session, both
    /// send an empty gate list.
    #[test]
    fn test_one_record_per_adr_listing_each_named_file() {
        with_rules(WITH_FILE, |_, rules| {
            report_from_terminal(
                rules,
                SESSION,
                &[
                    rule("signing-a1", "adr-sign-1", 1),
                    rule("signing-a2", "adr-sign-2", 1),
                    rule("rotation", "adr-rotate", 1),
                ],
            );

            assert_eq!(
                reported(),
                [
                    (
                        "adr-rotate".to_string(),
                        json!(["adr-rotate"]),
                        json!([]),
                        json!([])
                    ),
                    (
                        "grp-sign".to_string(),
                        json!(["adr-sign-1", "adr-sign-2"]),
                        json!([]),
                        json!([])
                    ),
                ]
            );
        });
    }

    /// Two rules of one file are one record, and the same override run again
    /// is a second human act, so it sends again.
    #[test]
    fn test_each_run_sends_one_record_per_adr_with_no_dedupe() {
        with_rules(WITH_FILE, |_, rules| {
            let keys = [
                rule("signing-a1", "adr-sign-1", 1),
                rule("signing-a1", "adr-sign-1", 2),
            ];
            report_from_terminal(rules, SESSION, &keys);
            report_from_terminal(rules, SESSION, &keys);

            let expected = (
                "grp-sign".to_string(),
                json!(["adr-sign-1"]),
                json!([]),
                json!([]),
            );
            assert_eq!(reported(), [expected.clone(), expected]);
        });
    }

    /// Rule files without a v2 header have no id to send: nothing is built,
    /// and no install id is created.
    #[test]
    fn test_files_without_a_v2_header_send_nothing() {
        with_rules(WITH_FILE, |home, rules| {
            report_from_terminal(
                rules,
                SESSION,
                &[governance_session::key("legacy", "R-B-001")],
            );

            assert!(take_captured().is_empty());
            assert!(!home.join("telemetry-id").exists());
        });
    }

    /// Each record names the gates, planning first, that had denied, and that
    /// are blocking, one of the rules its ADR was overridden for, and only
    /// those rules.
    #[test]
    fn test_denied_gates_name_each_gate_that_denied_an_overridden_rule() {
        with_rules(WITH_FILE, |_, rules| {
            deny(
                rules,
                ArtifactKind::Diff,
                &rule("signing-a2", "adr-sign-2", 1),
            );
            deny(
                rules,
                ArtifactKind::Plan,
                &rule("signing-a1", "adr-sign-1", 1),
            );
            deny(
                rules,
                ArtifactKind::Diff,
                &rule("rotation", "adr-rotate", 2),
            );

            report_from_terminal(
                rules,
                SESSION,
                &[
                    rule("signing-a1", "adr-sign-1", 1),
                    rule("signing-a2", "adr-sign-2", 1),
                    rule("rotation", "adr-rotate", 1),
                ],
            );

            assert_eq!(
                reported(),
                [
                    (
                        "adr-rotate".to_string(),
                        json!(["adr-rotate"]),
                        json!([]),
                        json!([])
                    ),
                    (
                        "grp-sign".to_string(),
                        json!(["adr-sign-1", "adr-sign-2"]),
                        json!(["planning", "implementation"]),
                        json!(["planning", "implementation"])
                    ),
                ]
            );

            report_from_terminal(rules, SESSION, &[rule("rotation", "adr-rotate", 2)]);
            assert_eq!(
                reported(),
                [(
                    "adr-rotate".to_string(),
                    json!(["adr-rotate"]),
                    json!(["implementation"]),
                    json!(["implementation"])
                )]
            );
        });
    }

    /// A gate that denied the rule in an earlier round, but not its latest,
    /// still counts as having denied it (`actual.gate.denied_types` keeps its
    /// 0.11.0 meaning) but is not reported as blocking.
    #[test]
    fn test_blocking_gates_skip_a_gate_whose_latest_round_did_not_deny() {
        with_rules(WITH_FILE, |_, rules| {
            let key = rule("rotation", "adr-rotate", 1);
            deny(rules, ArtifactKind::Plan, &key);
            deny(rules, ArtifactKind::Diff, &key);
            let mut session = governance_session::load(SESSION, rules);
            session.plan.begin_round();
            governance_session::store(SESSION, rules, &session);

            report_from_terminal(rules, SESSION, &[key]);

            assert_eq!(
                reported(),
                [(
                    "adr-rotate".to_string(),
                    json!(["adr-rotate"]),
                    json!(["planning", "implementation"]),
                    json!(["implementation"])
                )]
            );
        });
    }

    /// A denial in another session doesn't count.
    #[test]
    fn test_denied_gates_come_from_the_overridden_session() {
        with_rules(WITH_FILE, |_, rules| {
            deny(
                rules,
                ArtifactKind::Plan,
                &rule("rotation", "adr-rotate", 1),
            );

            report_from_terminal(rules, "s2", &[rule("rotation", "adr-rotate", 1)]);

            let records = take_captured();
            assert_eq!(records.len(), 1);
            assert_eq!(attribute(&records[0], "actual.session.id"), "s2");
            assert_eq!(
                attribute(&records[0], "actual.gate.denied_types"),
                json!([])
            );
        });
    }

    /// The record says how the override was issued.
    #[test]
    fn test_record_names_how_the_override_was_issued() {
        with_rules(WITH_FILE, |_, rules| {
            let keys = [rule("rotation", "adr-rotate", 1)];
            for source in [
                OverrideSource::Terminal,
                OverrideSource::SessionPrompt,
                OverrideSource::SessionDialog,
                OverrideSource::Agent,
            ] {
                report(rules, SESSION, &keys, source, None, None);
                let records = take_captured();
                assert_eq!(records.len(), 1);
                assert_eq!(
                    attribute(&records[0], "actual.override.source"),
                    source.as_str()
                );
            }
        });
    }

    /// The typed text `report` sends for `code` and `reason`, or `None` when
    /// the record leaves it out. Checks the record carries the code too.
    fn sent_text(code: Option<OverrideReasonCode>, reason: Option<&str>) -> Option<String> {
        let mut sent = None;
        with_rules(WITH_FILE, |_, rules| {
            let keys = [rule("rotation", "adr-rotate", 1)];
            report(
                rules,
                SESSION,
                &keys,
                OverrideSource::SessionDialog,
                code,
                reason,
            );
            let records = take_captured();
            assert_eq!(records.len(), 1);
            assert_eq!(
                attribute(&records[0], "actual.override.reason"),
                code.map_or("", OverrideReasonCode::as_str)
            );
            sent = records[0]["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|kv| kv["key"] == "actual.override.reason_text")
                .map(|kv| kv["value"]["stringValue"].as_str().unwrap().to_string());
        });
        sent
    }

    /// An `other` override sends its typed text, stripped and cut to
    /// [`reason_text::MAX_CHARS`] characters.
    #[test]
    fn test_other_sends_its_text_stripped_and_cut() {
        assert_eq!(
            sent_text(
                Some(OverrideReasonCode::Other),
                Some("legacy client, ADR predates it")
            ),
            Some("legacy client, ADR predates it".to_string())
        );
        let long = format!("password=hunter2 {}", "y".repeat(400));
        let sent = sent_text(Some(OverrideReasonCode::Other), Some(&long)).unwrap();
        assert_eq!(sent.chars().count(), reason_text::MAX_CHARS);
        assert!(sent.starts_with("password=[redacted] yyy"), "{sent}");
    }

    /// A planted fake token is stripped from what an `other` override sends.
    #[test]
    fn test_other_strips_a_planted_token() {
        let token = format!("ghp_{}", "Zx9".repeat(12));
        let sent = sent_text(
            Some(OverrideReasonCode::Other),
            Some(&format!("used {token} to reproduce")),
        );
        assert_eq!(sent.as_deref(), Some("used [redacted] to reproduce"));
    }

    /// The five named codes send no text, even when words were typed with
    /// them, and neither does an override with no reason or nothing left to
    /// send.
    #[test]
    fn test_named_codes_send_no_text() {
        for code in [
            OverrideReasonCode::Misread,
            OverrideReasonCode::NotHere,
            OverrideReasonCode::AdrWrong,
            OverrideReasonCode::AdrOutdated,
            OverrideReasonCode::Accepted,
        ] {
            assert_eq!(sent_text(Some(code), Some("in a hurry")), None, "{code:?}");
        }
        assert_eq!(sent_text(None, None), None);
        assert_eq!(sent_text(Some(OverrideReasonCode::Other), None), None);
        assert_eq!(sent_text(Some(OverrideReasonCode::Other), Some("  ")), None);
    }

    /// No output set: nothing is built, and no install id is created.
    #[test]
    fn test_report_without_an_output_does_nothing() {
        with_rules("", |home, rules| {
            report_from_terminal(rules, SESSION, &[rule("rotation", "adr-rotate", 1)]);

            assert!(take_captured().is_empty());
            assert!(!home.join("telemetry-id").exists());
        });
    }

    /// Opted out by config or env: nothing is built or written, and no
    /// install id is created.
    #[test]
    fn test_report_when_opted_out_does_nothing() {
        let opted_out = format!("{WITH_FILE}  enabled: false\n");
        with_rules(&opted_out, |home, rules| {
            report_from_terminal(rules, SESSION, &[rule("rotation", "adr-rotate", 1)]);

            assert!(take_captured().is_empty());
            assert!(!home.join("telemetry-id").exists());
        });
        with_rules(WITH_FILE, |home, rules| {
            let _no = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");

            report_from_terminal(rules, SESSION, &[rule("rotation", "adr-rotate", 1)]);

            assert!(take_captured().is_empty());
            assert!(!home.join("telemetry-id").exists());
        });
    }

    /// How many records `report` builds for one overridden rule with `config`
    /// in the config file. `ACTUAL_OTLP_FILE` names an output, so the config
    /// alone decides whether anything is sent.
    fn report_one_override_under(config: &str) -> usize {
        let mut built = 0;
        with_rules(config, |home, rules| {
            let sink = home.join("otlp.jsonl");
            let _file = EnvGuard::set("ACTUAL_OTLP_FILE", sink.to_str().unwrap());
            report_from_terminal(rules, SESSION, &[rule("rotation", "adr-rotate", 1)]);
            built = take_captured().len();
        });
        built
    }

    /// `telemetry.enabled: false` in a config file that doesn't load: nothing
    /// is built.
    #[test]
    fn test_report_sends_nothing_when_the_config_cannot_load() {
        assert_eq!(
            report_one_override_under(crate::testutil::UNLOADABLE_TELEMETRY_OPT_OUT),
            0
        );
    }

    /// The positive control: a config that loads sends the override.
    #[test]
    fn test_report_sends_when_the_config_loads() {
        assert_eq!(
            report_one_override_under(crate::testutil::LOADABLE_TELEMETRY_ON),
            1
        );
    }
}
