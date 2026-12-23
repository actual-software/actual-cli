//! The OpenTelemetry events `plan-check` and `impl-check` send once the judge
//! has answered. Every run that reaches a verdict sends an
//! [`otlp::ACTION_STARTED`] record, stamped when the check started, and an
//! [`otlp::ACTION_COMPLETED`] record with its outcome, what made a `warn` one,
//! and its duration. A hook round also sends, between those two, one
//! [`otlp::ADR_DETECTED`] record per logical ADR it judged a rule of, with the
//! gate as how it was detected and the ADR's verdict, and one
//! [`otlp::GATE_EVALUATED`] record per logical ADR it blocked on, with the
//! outcome `breached` and the gate.
//!
//! Every hook round, verdict or not, also sends one [`otlp::FILTER_EVALUATED`]
//! record accounting for what its selection kept and dropped, with the gate as
//! the selector. A round with a verdict sends it with the records above; one
//! without sends it alone.
//!
//! When a block ends, one [`otlp::GATE_RESOLVED`] record per logical ADR says
//! how: `fixed` or `not_rechecked` from the next round, `round_limit` from the
//! round the limit lets through, `overridden` from an override (terminal
//! `check-override`, the `/override` hook, or Codex's typed override and
//! picker), and `still_open` from the session's end.
//!
//! # Design
//!
//! **Started is stamped at the start and sent at the end.** A run reads the
//! time just before the pipeline that calls the judge, and builds both action
//! records once it has a verdict, so the started record carries the real start
//! and the two share one spool write and one uploader start. The action
//! events are sent on the same runs as the plan-governance `check_started`
//! and `check_completed` events, and with the same outcome, so a run that
//! never reaches a verdict sends neither. Every caller reports them before it
//! hands those to the spool, so the completed record times the check alone.
//!
//! **Used means checked against.** A round uses an ADR when the judge returns
//! a verdict for any of its rules, whatever the verdict, so a blocking verdict
//! sends both events. A rule the session already settled never reaches the
//! judge, so it uses nothing.
//!
//! **An ADR's verdict is its strongest rule's.** The used record carries, as
//! `actual.adr.verdict`, the strongest verdict the round gave any of the ADR's
//! rules, in [`Verdict::strength`]'s order: `conflicting`, then
//! `requires_decision`, then `followed`, then `not_applicable`. Only the
//! verdict word is sent, never the quote that backs a `followed`.
//!
//! **Breached means blocked on.** The two verdicts the hooks deny on,
//! `conflicting` and `requires_decision`, breach their ADR. A round the round
//! limit lets through still breaches, though the denials that reached the
//! limit have normally sent the event already.
//!
//! **Once per ADR per session and stage, and again for a stronger verdict.**
//! impl-check judges again at every Stop, so each event's keys go into the
//! session's brief ledger beside the context event's, one set per stage, and a
//! record is built only for a key that write added. A used ADR is added again
//! when a round's verdict for it is stronger than the one already sent, so a
//! `not_applicable` on an early Stop can't hide a later `followed`. A missed
//! lock or a failed write therefore undercounts, and nothing is sent twice at
//! the same verdict.
//!
//! **No session, no ADR events.** Direct mode, and a hook envelope without a
//! session id, have nothing to count an ADR once against. Their action events
//! still go, with the session id empty.
//!
//! **A block is an episode, per ADR.** A logical ADR's block opens at the
//! first round that denies one of its rules and ends when the last of them
//! stops blocking, so blocked, fixed and blocked again sends two records. A
//! rule ends `fixed` when a later round judges it followed, and `not_rechecked`
//! when a later round decides without that verdict: the selection or the
//! judged window left it out, nothing applied, or the judge found it not
//! applicable. When an ADR's rules end
//! differently the record reports the least resolved of them, in the order
//! of [`Resolution`](super::governance_session::Resolution). The open
//! episodes live in the session file beside the deny counts. A killed session
//! runs no end hook, so its open blocks send nothing, and a `breached` with no
//! resolution reads as unknown.
//!
//! **What the hook pays.** The judge's prompt, output and call count are
//! unchanged. With telemetry opted out, or no output resolved, a round reads
//! the config and builds nothing. Otherwise, which a release build's default
//! makes the usual case, every round appends its records to the spool and
//! starts the detached uploader. A round with no new ADR reads the ledger
//! once, without its lock; only a new key costs the locked write.

use std::collections::BTreeMap;
use std::time::{Instant, SystemTime};

use super::brief_ledger::{self, LedgerKey};
use super::brief_telemetry::{self, BriefedAdr};
use super::check_engine::HookRun;
use super::governance_session::EndedEpisode;
use crate::api::types::PlanGovernanceDecision;
use crate::rules::check::{ArtifactKind, CheckedRule, Verdict};
use crate::rules::scope::FilterTally;
use crate::rules::types::AdrMeta;
use crate::telemetry::otlp;

/// When a check started: the time its started event carries and the instant
/// its duration counts from, read together.
#[derive(Debug, Clone, Copy)]
pub(super) struct Started {
    pub time: SystemTime,
    pub instant: Instant,
}

impl Started {
    pub(super) fn now() -> Self {
        Self {
            time: SystemTime::now(),
            instant: Instant::now(),
        }
    }
}

/// One plan-check or impl-check run, as its action events describe it.
pub(super) struct Action<'a> {
    pub kind: ArtifactKind,
    /// Whether Claude Code ran it as a hook.
    pub hook: bool,
    pub session_id: Option<&'a str>,
    pub agent_id: Option<&'a str>,
    pub started: Started,
}

/// What made a check `warn`, as `actual.action.warn_reasons` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WarnReason {
    /// Every rule a hook round blocked on had been denied more times than
    /// `--max-rounds` allows, so the round went through.
    RoundLimit,
    /// A direct run judged a rule as needing a decision, which only the hooks
    /// deny on.
    RequiresDecision,
    /// The judge saw only some of the rules that apply.
    PartialCoverage,
    /// A hook round passed while the session carries an override.
    ActiveOverride,
}

/// What makes a direct run that blocks on nothing `warn`.
pub(super) fn direct_warn_reasons(verdicts: &[CheckedRule], partial: bool) -> Vec<WarnReason> {
    let requires_decision = verdicts
        .iter()
        .any(|v| v.verdict == Verdict::RequiresDecision);
    [
        requires_decision.then_some(WarnReason::RequiresDecision),
        partial.then_some(WarnReason::PartialCoverage),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Report a run that came to `decision`: its started record, then `records`,
/// then its completed record, in one dispatch. `warn_reasons` go out only on
/// a `warn`. Best-effort and silent, like the hook's other telemetry.
pub(super) fn report(
    action: &Action<'_>,
    decision: PlanGovernanceDecision,
    warn_reasons: &[WarnReason],
    records: Vec<otlp::LogRecord>,
) {
    let Some(destination) = brief_telemetry::Destination::resolve() else {
        return;
    };
    let origin = otlp::Origin::resolve();
    let session_id = action.session_id.unwrap_or_default();
    let action_type = action_type(action.kind);
    let mode = if action.hook { "hook" } else { "direct" };
    let warn_reasons: Vec<&str> = match decision {
        PlanGovernanceDecision::Warn => warn_reasons.iter().map(|&r| warn_reason(r)).collect(),
        PlanGovernanceDecision::Allow | PlanGovernanceDecision::Block => Vec::new(),
    };
    let mut all = vec![origin.action_started(
        action.started.time,
        session_id,
        action.agent_id,
        action_type,
        mode,
    )];
    all.extend(records);
    all.push(origin.action_completed(
        session_id,
        action.agent_id,
        action_type,
        mode,
        outcome(decision),
        &warn_reasons,
        action.started.instant.elapsed(),
    ));
    if action.hook && destination.sends() {
        if let Some(session_id) = action.session_id.filter(|id| !id.is_empty()) {
            super::session_end::record_check(session_id, decision == PlanGovernanceDecision::Block);
        }
    }
    destination.deliver(all);
}

/// [`report`] for a hook round, with the round's ADR records.
pub(super) fn report_round(
    run: &HookRun<'_>,
    decision: PlanGovernanceDecision,
    warn_reasons: &[WarnReason],
    records: Vec<otlp::LogRecord>,
) {
    let action = Action {
        kind: run.kind,
        hook: true,
        session_id: run.session_id,
        agent_id: run.agent_id,
        started: run.started,
    };
    report(&action, decision, warn_reasons, records);
}

/// The gate selector's [`otlp::FILTER_EVALUATED`] record for a hook round,
/// with the gate as the selector, or `None` when the round has no account or
/// nowhere to send it.
pub(super) fn filter_record(run: &HookRun<'_>) -> Option<otlp::LogRecord> {
    let tally = run.filter?;
    brief_telemetry::Destination::resolve_quietly()?;
    Some(filter_evaluated(run, tally))
}

/// Send a hook round's [`filter_record`] on its own, for a round that stops
/// before a verdict and so sends no other record.
pub(super) fn report_filter(run: &HookRun<'_>) {
    let Some(tally) = run.filter else {
        return;
    };
    let Some(destination) = brief_telemetry::Destination::resolve() else {
        return;
    };
    destination.deliver(vec![filter_evaluated(run, tally)]);
}

fn filter_evaluated(run: &HookRun<'_>, tally: &FilterTally) -> otlp::LogRecord {
    otlp::Origin::resolve().filter_evaluated(
        run.session_id.unwrap_or_default(),
        run.agent_id,
        gate(run.kind),
        tally,
    )
}

/// The [`otlp::GATE_RESOLVED`] records for the blocks `ended` in `session_id`,
/// each with the kind of the loop it was in, or none without a session or
/// anywhere to send them. `agent_id` is the subagent whose round ended them,
/// absent for an override or the session's end.
pub(super) fn resolved_records(
    session_id: Option<&str>,
    agent_id: Option<&str>,
    ended: &[(ArtifactKind, EndedEpisode)],
) -> Vec<otlp::LogRecord> {
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return Vec::new();
    };
    if ended.is_empty() || brief_telemetry::Destination::resolve_quietly().is_none() {
        return Vec::new();
    }
    let origin = otlp::Origin::resolve();
    ended
        .iter()
        .map(|(kind, episode)| {
            origin.resolved(
                session_id,
                agent_id,
                &otlp::GateResolution {
                    adr_ref: &episode.adr_ref,
                    adr_ids: &episode.adr_ids,
                    gate: gate(*kind),
                    mechanism: mechanism(*kind),
                    resolution: episode.resolution.as_str(),
                    rounds: episode.rounds,
                    denials: episode.denials,
                    block_action_id: &episode.action_id,
                },
            )
        })
        .collect()
}

/// Send [`resolved_records`] on their own, for a run that sends no other
/// record with them.
pub(super) fn report_resolved(
    session_id: Option<&str>,
    agent_id: Option<&str>,
    ended: &[(ArtifactKind, EndedEpisode)],
) {
    let records = resolved_records(session_id, agent_id, ended);
    if records.is_empty() {
        return;
    }
    if let Some(destination) = brief_telemetry::Destination::resolve() {
        destination.deliver(records);
    }
}

/// The records for the logical ADRs a hook round judged, and those it blocked
/// on, that are new to this session at this stage. `headers` names each
/// judged rule's ADR.
pub(super) fn adr_records(
    run: &HookRun<'_>,
    headers: &BTreeMap<String, AdrMeta>,
    verdicts: &[CheckedRule],
    blocking: &[&CheckedRule],
) -> Vec<otlp::LogRecord> {
    let Some(session_id) = run.session_id.filter(|id| !id.is_empty()) else {
        return Vec::new();
    };
    let Some(destination) = brief_telemetry::Destination::resolve_quietly() else {
        return Vec::new();
    };
    let used = adrs_of(headers, verdicts.iter());
    if used.is_empty() {
        return Vec::new();
    }
    let strongest = strongest_verdicts(headers, verdicts);
    let used_verdicts: Vec<(&str, Verdict)> = used
        .iter()
        .filter_map(|adr| Some((adr.key.as_str(), *strongest.get(&adr.key)?)))
        .collect();
    let breached = adrs_of(headers, blocking.iter().copied());
    let rules_dir = super::rules_brief::resolve(run.rules_dir);
    let key = LedgerKey {
        session_id,
        rules_dir: &rules_dir,
    };
    let stage = stage(run.kind);
    let report = if destination.sends() {
        brief_ledger::report_checks
    } else {
        brief_ledger::unreported_checks
    };
    let (new_used, new_breached) = brief_ledger::ledger_dir()
        .map(|dir| report(&dir, &key, stage, &used_verdicts, &keys(&breached)))
        .unwrap_or_default();
    if new_used.is_empty() && new_breached.is_empty() {
        return Vec::new();
    }
    let origin = otlp::Origin::resolve();
    let gate = gate(run.kind);
    let mut records = Vec::new();
    for adr in used.iter().filter(|adr| new_used.contains(&adr.key)) {
        if let Some(verdict) = strongest.get(&adr.key) {
            records.push(origin.used(
                session_id,
                run.agent_id,
                &adr.key,
                &adr.adr_ids,
                gate,
                verdict.as_str(),
            ));
        }
    }
    for adr in breached
        .iter()
        .filter(|adr| new_breached.contains(&adr.key))
    {
        records.push(origin.breached(session_id, run.agent_id, &adr.key, &adr.adr_ids, gate));
    }
    records
}

/// The logical ADRs whose rules `judged` holds verdicts for, in verdict order.
/// A rule from a file without a v2 header names none.
fn adrs_of<'a>(
    headers: &'a BTreeMap<String, AdrMeta>,
    judged: impl Iterator<Item = &'a CheckedRule>,
) -> Vec<BriefedAdr> {
    brief_telemetry::group_headers(judged.filter_map(|verdict| headers.get(&verdict.doc_slug)))
}

/// The strongest verdict `verdicts` gave any rule of each logical ADR, by key.
fn strongest_verdicts(
    headers: &BTreeMap<String, AdrMeta>,
    verdicts: &[CheckedRule],
) -> BTreeMap<String, Verdict> {
    let mut strongest = BTreeMap::new();
    for judged in verdicts {
        for adr in adrs_of(headers, std::iter::once(judged)) {
            strongest
                .entry(adr.key)
                .and_modify(|held: &mut Verdict| {
                    if judged.verdict.strength() > held.strength() {
                        *held = judged.verdict;
                    }
                })
                .or_insert(judged.verdict);
        }
    }
    strongest
}

fn keys(adrs: &[BriefedAdr]) -> Vec<&str> {
    adrs.iter().map(|adr| adr.key.as_str()).collect()
}

/// The stage a gate judges `kind` at, as the ledger keys its events.
fn stage(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Plan => "plan",
        ArtifactKind::Diff => "implementation",
    }
}

/// The gate that judges `kind`, as the events name it.
fn gate(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Plan => "planning",
        ArtifactKind::Diff => "implementation",
    }
}

/// How the gate that judges `kind` blocks: `plan-check` denies ExitPlanMode
/// (in Codex it blocks a Plan-mode turn's Stop), and `impl-check` blocks the Stop.
fn mechanism(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Plan => "plan_deny",
        ArtifactKind::Diff => "stop_block",
    }
}

/// The command that judges `kind`, as the action events name it.
fn action_type(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Plan => "plan-check",
        ArtifactKind::Diff => "impl-check",
    }
}

/// What a check came to, in the plan-governance events' words.
fn outcome(decision: PlanGovernanceDecision) -> &'static str {
    match decision {
        PlanGovernanceDecision::Allow => "allow",
        PlanGovernanceDecision::Warn => "warn",
        PlanGovernanceDecision::Block => "block",
    }
}

fn warn_reason(reason: WarnReason) -> &'static str {
    match reason {
        WarnReason::RoundLimit => "round_limit",
        WarnReason::RequiresDecision => "requires_decision",
        WarnReason::PartialCoverage => "partial_coverage",
        WarnReason::ActiveOverride => "active_override",
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    use std::path::Path;

    use super::super::brief_telemetry::tests::{attribute, take_captured};
    use crate::rules::types::RuleLevel;
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use serde_json::json;
    use tempfile::tempdir;

    /// `body` behind a v2 header naming `adr_id`, in `group` when one is given.
    pub(in crate::cli::commands) fn with_header(
        adr_id: &str,
        group: Option<&str>,
        body: &str,
    ) -> String {
        let group = group.map_or(String::new(), |g| format!("    candidate_group_id: {g}\n"));
        format!(
            "---\nversion: 2\nname: {adr_id}\ndescription: \"{adr_id}\"\nmetadata:\n  actual:\n    adr_id: {adr_id}\n    status: accepted\n{group}---\n{body}"
        )
    }

    const WITH_FILE: &str = "telemetry:\n  otlp_file: /tmp/actual-otlp-check-test.jsonl\n";

    /// The headers of two files in the group `grp-sign` and one with no group.
    /// `legacy`, a file without a v2 header, has none.
    fn headers() -> BTreeMap<String, AdrMeta> {
        [
            ("signing-a1", "adr-sign-1", Some("grp-sign")),
            ("signing-a2", "adr-sign-2", Some("grp-sign")),
            ("rotation", "adr-rotate", None),
        ]
        .into_iter()
        .map(|(slug, adr_id, group)| {
            let header = AdrMeta {
                adr_id: Some(adr_id.to_string()),
                candidate_group_id: group.map(str::to_string),
                ..Default::default()
            };
            (slug.to_string(), header)
        })
        .collect()
    }

    fn judged(slug: &str, verdict: Verdict) -> CheckedRule {
        CheckedRule {
            doc_slug: slug.to_string(),
            rule_id: "R-1".to_string(),
            level: RuleLevel::Must,
            statement: "follow it.".to_string(),
            verdict,
            span: String::new(),
            reason: String::new(),
            files: Vec::new(),
        }
    }

    /// Run `body` with a scratch config dir whose config sets `config`.
    fn with_config(config: &str, body: impl FnOnce(&Path)) {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _guards: Vec<EnvGuard> = [
            "ACTUAL_CONFIG",
            "ACTUAL_NO_TELEMETRY",
            "ACTUAL_OTLP_LOGS_ENDPOINT",
            "ACTUAL_OTLP_FILE",
            "TRACEPARENT",
            crate::telemetry::debug::ENV,
            crate::telemetry::debug::ID_ENV,
        ]
        .into_iter()
        .map(EnvGuard::remove)
        .collect();
        std::fs::write(home.path().join("config.yaml"), config).unwrap();
        take_captured();
        body(home.path());
    }

    /// Dispatch the ADR records of a round that judged `verdicts` at `kind`'s
    /// stage in `session`, blocking on the ones the hooks deny on, as
    /// `finish_verdicts` does.
    fn round(home: &Path, kind: ArtifactKind, session: Option<&str>, verdicts: &[CheckedRule]) {
        let rules_dir = home.join("rules");
        let run = HookRun {
            host: crate::cli::commands::hook_host::HookHost::Claude,
            kind,
            command: "test --claude-hook",
            session_id: session,
            agent_id: Some("agent-1"),
            artifact_digest: "digest-1",
            root: home,
            rules_dir: &rules_dir,
            max_rounds: 3,
            ask: None,
            note: None,
            filter: None,
            codex_ask: false,
            picker: false,
            agent_may_override: None,
            started: Started::now(),
            diff: None,
            turn_files: None,
            commits_unchecked: false,
        };
        let blocking: Vec<&CheckedRule> = verdicts
            .iter()
            .filter(|v| matches!(v.verdict, Verdict::Conflicting | Verdict::RequiresDecision))
            .collect();
        let outputs = otlp::Outputs {
            endpoint: None,
            file: None,
        };
        brief_telemetry::dispatch(&outputs, adr_records(&run, &headers(), verdicts, &blocking));
    }

    /// One reported record as (event, gate, ADR ref, ADR ids, verdict).
    type Reported = (String, String, String, serde_json::Value, String);

    /// The records reported since the last call, after checking the session
    /// and agent each carries. A detected record names its gate as how it was
    /// detected, beside the ADR's verdict, and an evaluated one as its gate
    /// type, beside the outcome `breached` and no verdict.
    fn reported(session: &str) -> Vec<Reported> {
        take_captured()
            .iter()
            .map(|record| {
                assert_eq!(attribute(record, "actual.session.id"), session);
                assert_eq!(attribute(record, "actual.agent.id"), "agent-1");
                let event = record["eventName"].as_str().unwrap().to_string();
                let (gate, verdict) = if event == otlp::GATE_EVALUATED {
                    assert_eq!(attribute(record, "actual.gate.outcome"), "breached");
                    (attribute(record, "actual.gate.type"), String::new())
                } else {
                    let verdict = attribute(record, "actual.adr.verdict");
                    let verdict = verdict.as_str().unwrap().to_string();
                    (attribute(record, "actual.detection.method"), verdict)
                };
                (
                    event,
                    gate.as_str().unwrap().to_string(),
                    attribute(record, "actual.adr.ref")
                        .as_str()
                        .unwrap()
                        .to_string(),
                    attribute(record, "actual.adr.ids"),
                    verdict,
                )
            })
            .collect()
    }

    fn detected(gate: &str, adr_ref: &str, ids: serde_json::Value, verdict: &str) -> Reported {
        (
            otlp::ADR_DETECTED.to_string(),
            gate.to_string(),
            adr_ref.to_string(),
            ids,
            verdict.to_string(),
        )
    }

    fn breached(gate: &str, adr_ref: &str, ids: serde_json::Value) -> Reported {
        (
            otlp::GATE_EVALUATED.to_string(),
            gate.to_string(),
            adr_ref.to_string(),
            ids,
            String::new(),
        )
    }

    /// Every ADR the round judged a rule of is used, listing the files judged
    /// and carrying the strongest verdict of its rules, and each it blocked on
    /// is breached too, listing the files blocked on. A file without a v2
    /// header names no ADR either way.
    #[test]
    fn test_a_round_uses_each_judged_adr_and_breaches_each_blocking_one() {
        with_config(WITH_FILE, |home| {
            round(
                home,
                ArtifactKind::Plan,
                Some("s1"),
                &[
                    judged("signing-a1", Verdict::Conflicting),
                    judged("rotation", Verdict::NotApplicable),
                    judged("signing-a2", Verdict::Followed),
                    judged("legacy", Verdict::Conflicting),
                ],
            );

            assert_eq!(
                reported("s1"),
                [
                    detected(
                        "planning",
                        "grp-sign",
                        json!(["adr-sign-1", "adr-sign-2"]),
                        "conflicting"
                    ),
                    detected(
                        "planning",
                        "adr-rotate",
                        json!(["adr-rotate"]),
                        "not_applicable"
                    ),
                    breached("planning", "grp-sign", json!(["adr-sign-1"])),
                ]
            );
        });
    }

    /// The hooks deny on `requires_decision` as on `conflicting`, so it is a
    /// breach too, and a round with nothing blocking breaches nothing.
    #[test]
    fn test_requires_decision_breaches_and_a_passing_verdict_only_uses() {
        with_config(WITH_FILE, |home| {
            round(
                home,
                ArtifactKind::Diff,
                Some("s1"),
                &[judged("rotation", Verdict::RequiresDecision)],
            );
            assert_eq!(
                reported("s1"),
                [
                    detected(
                        "implementation",
                        "adr-rotate",
                        json!(["adr-rotate"]),
                        "requires_decision"
                    ),
                    breached("implementation", "adr-rotate", json!(["adr-rotate"])),
                ]
            );

            round(
                home,
                ArtifactKind::Diff,
                Some("s2"),
                &[judged("rotation", Verdict::NotApplicable)],
            );
            assert_eq!(
                reported("s2"),
                [detected(
                    "implementation",
                    "adr-rotate",
                    json!(["adr-rotate"]),
                    "not_applicable"
                )]
            );
        });
    }

    /// An ADR's verdict is its strongest rule's even when that rule is judged
    /// after a weaker one, so the first rule's verdict does not stick.
    #[test]
    fn test_a_stronger_verdict_judged_second_replaces_the_first() {
        with_config(WITH_FILE, |home| {
            round(
                home,
                ArtifactKind::Plan,
                Some("s1"),
                &[
                    judged("signing-a2", Verdict::Followed),
                    judged("signing-a1", Verdict::RequiresDecision),
                ],
            );
            assert_eq!(
                reported("s1"),
                [
                    detected(
                        "planning",
                        "grp-sign",
                        json!(["adr-sign-2", "adr-sign-1"]),
                        "requires_decision"
                    ),
                    breached("planning", "grp-sign", json!(["adr-sign-1"])),
                ]
            );
        });
    }

    /// Each event goes once per ADR per session and stage: a plan breach and
    /// a later implementation breach of one ADR are two of each, and the next
    /// Stop that blocks on it again sends nothing. Another session, the
    /// control, sends again.
    #[test]
    fn test_each_event_is_sent_once_per_session_and_stage() {
        with_config(WITH_FILE, |home| {
            let blocking = [judged("signing-a1", Verdict::Conflicting)];
            let both = |stage: &str| {
                [
                    detected(stage, "grp-sign", json!(["adr-sign-1"]), "conflicting"),
                    breached(stage, "grp-sign", json!(["adr-sign-1"])),
                ]
            };

            round(home, ArtifactKind::Plan, Some("s1"), &blocking);
            assert_eq!(reported("s1"), both("planning"));
            round(home, ArtifactKind::Plan, Some("s1"), &blocking);
            assert_eq!(reported("s1"), []);

            round(home, ArtifactKind::Diff, Some("s1"), &blocking);
            assert_eq!(reported("s1"), both("implementation"));
            round(home, ArtifactKind::Diff, Some("s1"), &blocking);
            assert_eq!(reported("s1"), [], "impl-check's next Stop");

            round(home, ArtifactKind::Diff, Some("s2"), &blocking);
            assert_eq!(reported("s2"), both("implementation"));
        });
    }

    /// The two events count apart: an ADR used on a clean round is still
    /// breached when a later round blocks on it. The blocking round's verdict
    /// is stronger, so the ADR is used again with it, beside the breach.
    #[test]
    fn test_a_used_adr_is_still_breached_later() {
        with_config(WITH_FILE, |home| {
            round(
                home,
                ArtifactKind::Diff,
                Some("s1"),
                &[judged("signing-a2", Verdict::Followed)],
            );
            assert_eq!(
                reported("s1"),
                [detected(
                    "implementation",
                    "grp-sign",
                    json!(["adr-sign-2"]),
                    "followed"
                )]
            );

            round(
                home,
                ArtifactKind::Diff,
                Some("s1"),
                &[
                    judged("signing-a1", Verdict::Conflicting),
                    judged("signing-a2", Verdict::Followed),
                ],
            );
            assert_eq!(
                reported("s1"),
                [
                    detected(
                        "implementation",
                        "grp-sign",
                        json!(["adr-sign-1", "adr-sign-2"]),
                        "conflicting"
                    ),
                    breached("implementation", "grp-sign", json!(["adr-sign-1"])),
                ]
            );
        });
    }

    /// A rule that didn't apply on an early Stop and is followed on a later
    /// one sends the ADR again with `followed`. Going back to `not_applicable`,
    /// or judging `followed` again, sends nothing.
    #[test]
    fn test_a_later_followed_verdict_is_sent_after_not_applicable() {
        with_config(WITH_FILE, |home| {
            let at = |verdict| [judged("rotation", verdict)];
            let rotation = |verdict| {
                [detected(
                    "implementation",
                    "adr-rotate",
                    json!(["adr-rotate"]),
                    verdict,
                )]
            };

            round(
                home,
                ArtifactKind::Diff,
                Some("s1"),
                &at(Verdict::NotApplicable),
            );
            assert_eq!(reported("s1"), rotation("not_applicable"));
            round(home, ArtifactKind::Diff, Some("s1"), &at(Verdict::Followed));
            assert_eq!(reported("s1"), rotation("followed"));
            for verdict in [Verdict::NotApplicable, Verdict::Followed] {
                round(home, ArtifactKind::Diff, Some("s1"), &at(verdict));
                assert_eq!(reported("s1"), [], "{verdict:?}");
            }
        });
    }

    /// No session id, or an empty one, has nothing to count once against: no
    /// record, no ledger and no install id.
    #[test]
    fn test_a_round_without_a_session_sends_nothing() {
        with_config(WITH_FILE, |home| {
            for session in [None, Some("")] {
                round(
                    home,
                    ArtifactKind::Plan,
                    session,
                    &[judged("signing-a1", Verdict::Conflicting)],
                );
            }

            assert!(take_captured().is_empty());
            assert!(!home.join("brief-ledger").exists());
            assert!(!home.join("telemetry-id").exists());
        });
    }

    /// Rules from files without a v2 header name no ADR, so a round of only
    /// those, or of none, sends nothing and leaves the ledger alone.
    #[test]
    fn test_a_round_naming_no_adr_sends_nothing() {
        with_config(WITH_FILE, |home| {
            round(
                home,
                ArtifactKind::Plan,
                Some("s1"),
                &[judged("legacy", Verdict::Conflicting)],
            );
            round(home, ArtifactKind::Plan, Some("s1"), &[]);

            assert!(take_captured().is_empty());
            assert!(!home.join("brief-ledger").exists());
            assert!(!home.join("telemetry-id").exists());
        });
    }

    /// No output set, or opted out by config or env: nothing is built, the
    /// ledger is never written and no install id is created.
    #[test]
    fn test_a_round_unconfigured_or_opted_out_does_nothing() {
        let blocking = [judged("signing-a1", Verdict::Conflicting)];
        let opted_out = format!("{WITH_FILE}  enabled: false\n");
        for config in ["", opted_out.as_str()] {
            with_config(config, |home| {
                round(home, ArtifactKind::Plan, Some("s1"), &blocking);

                assert!(take_captured().is_empty());
                assert!(!home.join("brief-ledger").exists());
                assert!(!home.join("telemetry-id").exists());
            });
        }
        with_config(WITH_FILE, |home| {
            let _no = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");

            round(home, ArtifactKind::Plan, Some("s1"), &blocking);

            assert!(take_captured().is_empty());
            assert!(!home.join("brief-ledger").exists());
            assert!(!home.join("telemetry-id").exists());
        });
    }

    /// How many records one blocking round builds with `config` in the config
    /// file, and whether it wrote the ledger. `ACTUAL_OTLP_FILE` names an
    /// output, so the config alone decides whether anything is sent.
    fn report_one_blocking_round_under(config: &str) -> (usize, bool) {
        let mut outcome = (0, false);
        with_config(config, |home| {
            let sink = home.join("otlp.jsonl");
            let _file = EnvGuard::set("ACTUAL_OTLP_FILE", sink.to_str().unwrap());
            round(
                home,
                ArtifactKind::Plan,
                Some("s1"),
                &[judged("rotation", Verdict::Conflicting)],
            );
            outcome = (take_captured().len(), home.join("brief-ledger").exists());
        });
        outcome
    }

    /// `telemetry.enabled: false` in a config file that doesn't load: nothing
    /// is built, and the ledger is never written.
    #[test]
    fn test_a_round_sends_nothing_when_the_config_cannot_load() {
        assert_eq!(
            report_one_blocking_round_under(crate::testutil::UNLOADABLE_TELEMETRY_OPT_OUT),
            (0, false)
        );
    }

    /// The positive control: a config that loads sends the round's used and
    /// breached events.
    #[test]
    fn test_a_round_sends_when_the_config_loads() {
        assert_eq!(
            report_one_blocking_round_under(crate::testutil::LOADABLE_TELEMETRY_ON),
            (2, true)
        );
    }

    /// Assert that `completed`, a check's completed record, was stamped no
    /// later than the plan-governance `check_completed` event among `events`,
    /// so the run read its end before it built and sent that event.
    pub(in crate::cli::commands) fn assert_completed_before_governance(
        completed: &serde_json::Value,
        events: &[crate::api::types::PlanGovernanceEvent],
    ) {
        let governance = events
            .iter()
            .find(|e| {
                e.event == crate::api::types::PlanGovernanceEventName::PlanGovernanceCheckCompleted
            })
            .expect("a check_completed event");
        let sent = chrono::DateTime::parse_from_rfc3339(governance.timestamp.as_deref().unwrap())
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap();
        let stamped: i64 = completed["timeUnixNano"].as_str().unwrap().parse().unwrap();
        assert!(
            stamped <= sent,
            "completed at {stamped}, after check_completed at {sent}"
        );
    }

    /// The milliseconds a completed record says its check took.
    pub(in crate::cli::commands) fn duration_ms(record: &serde_json::Value) -> u128 {
        let attributes = record["attributes"].as_array().unwrap();
        let duration = attributes
            .iter()
            .find(|kv| kv["key"] == "actual.action.duration_ms")
            .unwrap();
        duration["value"]["intValue"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// A run that started 250 ms ago at `time`, as a plan-check hook round in
    /// session `s1` for `agent-1`.
    fn hook_action(time: SystemTime) -> Action<'static> {
        Action {
            kind: ArtifactKind::Plan,
            hook: true,
            session_id: Some("s1"),
            agent_id: Some("agent-1"),
            started: Started {
                time,
                instant: Instant::now() - std::time::Duration::from_millis(250),
            },
        }
    }

    /// A run reports its started record, stamped when the check started, then
    /// the records it was given, then its completed record with the outcome and
    /// how long the check took. All of them share the run's action id.
    #[test]
    fn test_a_run_reports_started_then_its_records_then_completed() {
        with_config(WITH_FILE, |home| {
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_792_446_915);
            let used = otlp::Origin::resolve().used(
                "s1",
                Some("agent-1"),
                "grp-sign",
                &["adr-sign-1".to_string()],
                "planning",
                "followed",
            );

            report(
                &hook_action(time),
                PlanGovernanceDecision::Block,
                &[],
                vec![used],
            );

            let records = take_captured();
            let events: Vec<&str> = records
                .iter()
                .map(|record| record["eventName"].as_str().unwrap())
                .collect();
            assert_eq!(
                events,
                [
                    otlp::ACTION_STARTED,
                    otlp::ADR_DETECTED,
                    otlp::ACTION_COMPLETED
                ]
            );
            let (started, completed) = (&records[0], &records[2]);
            assert_eq!(started["timeUnixNano"], "1792446915000000000");
            for record in [started, completed] {
                assert_eq!(attribute(record, "actual.session.id"), "s1");
                assert_eq!(attribute(record, "actual.agent.id"), "agent-1");
                assert_eq!(attribute(record, "actual.action.type"), "plan-check");
                assert_eq!(attribute(record, "actual.action.mode"), "hook");
                assert_eq!(
                    attribute(record, "actual.action.id"),
                    attribute(&records[1], "actual.action.id")
                );
            }
            assert_eq!(attribute(completed, "actual.action.outcome"), "block");
            let took = duration_ms(completed);
            assert!((250..60_000).contains(&took), "{took}");
            assert!(!home.join("telemetry-id").exists());
        });
    }

    #[test]
    fn test_completed_duration_excludes_session_state_lock_wait() {
        with_config(WITH_FILE, |home| {
            use sha2::Digest;
            use std::cell::Cell;
            use std::rc::Rc;

            let dir = home.join("session-telemetry");
            std::fs::create_dir(&dir).unwrap();
            let held = brief_ledger::lock(&dir, std::time::Duration::ZERO).unwrap();
            let action = hook_action(SystemTime::now());
            let started = action.started.instant;
            let before_wait = Rc::new(Cell::new(None));
            let observed = Rc::clone(&before_wait);
            brief_ledger::tests::release_on_retry(
                move || {
                    observed.set(Some(started.elapsed()));
                    drop(held);
                },
                || report(&action, PlanGovernanceDecision::Block, &[], Vec::new()),
            );

            let records = take_captured();
            let completed = records.last().unwrap();
            assert_eq!(completed["eventName"], otlp::ACTION_COMPLETED);
            assert!(
                duration_ms(completed) <= before_wait.get().unwrap().as_millis(),
                "the check duration includes the session-state lock wait"
            );
            let state = dir.join(format!("{:x}.json", sha2::Sha256::digest(b"s1")));
            let state: serde_json::Value =
                serde_json::from_slice(&std::fs::read(state).unwrap()).unwrap();
            assert_eq!(state["last_check_blocked"], true);
            assert_eq!(state["ended"], false);
        });
    }

    /// Each decision reaches the completed record in the plan-governance
    /// events' words, with the warn reasons on a `warn` only, and a direct run
    /// sends its session and agent empty.
    #[test]
    fn test_a_direct_run_reports_each_outcome_with_no_session() {
        with_config(WITH_FILE, |_| {
            let reasons = [WarnReason::RequiresDecision, WarnReason::PartialCoverage];
            for (decision, outcome, sent) in [
                (PlanGovernanceDecision::Allow, "allow", json!([])),
                (
                    PlanGovernanceDecision::Warn,
                    "warn",
                    json!(["requires_decision", "partial_coverage"]),
                ),
                (PlanGovernanceDecision::Block, "block", json!([])),
            ] {
                let action = Action {
                    kind: ArtifactKind::Diff,
                    hook: false,
                    session_id: None,
                    agent_id: None,
                    started: Started::now(),
                };

                report(&action, decision, &reasons, Vec::new());

                let records = take_captured();
                assert_eq!(records.len(), 2, "{outcome}");
                for record in &records {
                    assert_eq!(attribute(record, "actual.session.id"), "");
                    assert_eq!(attribute(record, "actual.agent.id"), "");
                    assert_eq!(attribute(record, "actual.action.type"), "impl-check");
                    assert_eq!(attribute(record, "actual.action.mode"), "direct");
                }
                assert_eq!(attribute(&records[1], "actual.action.outcome"), outcome);
                assert_eq!(
                    attribute(&records[1], "actual.action.warn_reasons"),
                    sent,
                    "{outcome}"
                );
            }
        });
    }

    /// A direct run warns for a rule that needs a decision and for a judge
    /// that saw only some of the rules, naming both when both hold. A
    /// conflict is a block, never a warn reason.
    #[test]
    fn test_a_direct_run_warns_for_a_decision_and_for_partial_coverage() {
        let decision = judged("signing-a1", Verdict::RequiresDecision);
        let followed = judged("signing-a2", Verdict::Followed);
        let conflicting = judged("rotation", Verdict::Conflicting);
        for (verdicts, partial, expected) in [
            (vec![followed.clone()], false, vec![]),
            (vec![conflicting], false, vec![]),
            (
                vec![followed.clone(), decision.clone()],
                false,
                vec![WarnReason::RequiresDecision],
            ),
            (
                vec![followed.clone()],
                true,
                vec![WarnReason::PartialCoverage],
            ),
            (
                vec![decision, followed],
                true,
                vec![WarnReason::RequiresDecision, WarnReason::PartialCoverage],
            ),
        ] {
            assert_eq!(direct_warn_reasons(&verdicts, partial), expected);
        }
    }

    /// A hook round reports the run its `HookRun` describes: its kind, its
    /// session and agent, and when it started, beside the outcome and warn
    /// reasons it was given.
    #[test]
    fn test_a_round_reports_the_run_it_describes() {
        with_config(WITH_FILE, |home| {
            let rules_dir = home.join("rules");
            let run = HookRun {
                host: crate::cli::commands::hook_host::HookHost::Claude,
                kind: ArtifactKind::Diff,
                command: "impl-check --claude-hook",
                session_id: Some("s2"),
                agent_id: None,
                artifact_digest: "digest-1",
                root: home,
                rules_dir: &rules_dir,
                max_rounds: 3,
                ask: None,
                note: None,
                filter: None,
                codex_ask: false,
                picker: false,
                agent_may_override: None,
                started: Started {
                    time: std::time::UNIX_EPOCH + std::time::Duration::from_secs(7),
                    instant: Instant::now(),
                },
                diff: None,
                turn_files: None,
                commits_unchecked: false,
            };

            report_round(
                &run,
                PlanGovernanceDecision::Warn,
                &[WarnReason::RoundLimit],
                Vec::new(),
            );

            let records = take_captured();
            assert_eq!(records[0]["timeUnixNano"], "7000000000");
            assert_eq!(attribute(&records[0], "actual.session.id"), "s2");
            assert_eq!(attribute(&records[1], "actual.agent.id"), "");
            assert_eq!(attribute(&records[1], "actual.action.type"), "impl-check");
            assert_eq!(attribute(&records[1], "actual.action.mode"), "hook");
            assert_eq!(attribute(&records[1], "actual.action.outcome"), "warn");
            assert_eq!(
                attribute(&records[1], "actual.action.warn_reasons"),
                json!(["round_limit"])
            );
        });
    }

    /// No output set, or opted out by config or env: a run builds no action
    /// record either.
    #[test]
    fn test_a_run_unconfigured_or_opted_out_reports_nothing() {
        let opted_out = format!("{WITH_FILE}  enabled: false\n");
        for config in ["", opted_out.as_str()] {
            with_config(config, |home| {
                report(
                    &hook_action(SystemTime::now()),
                    PlanGovernanceDecision::Allow,
                    &[],
                    Vec::new(),
                );

                assert!(take_captured().is_empty());
                assert!(!home.join("telemetry-id").exists());
            });
        }
        with_config(WITH_FILE, |_| {
            let _no = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");

            report(
                &hook_action(SystemTime::now()),
                PlanGovernanceDecision::Allow,
                &[],
                Vec::new(),
            );

            assert!(take_captured().is_empty());
        });
    }

    /// How many action records one run's report builds with `config` in the
    /// config file. `ACTUAL_OTLP_FILE` names an output, so the config alone
    /// decides whether anything is sent.
    fn report_one_run_under(config: &str) -> usize {
        let mut built = 0;
        with_config(config, |home| {
            let sink = home.join("otlp.jsonl");
            let _file = EnvGuard::set("ACTUAL_OTLP_FILE", sink.to_str().unwrap());
            report(
                &hook_action(SystemTime::now()),
                PlanGovernanceDecision::Allow,
                &[],
                Vec::new(),
            );
            built = take_captured().len();
        });
        built
    }

    /// `telemetry.enabled: false` in a config file that doesn't load: no
    /// action record is built.
    #[test]
    fn test_a_run_reports_nothing_when_the_config_cannot_load() {
        assert_eq!(
            report_one_run_under(crate::testutil::UNLOADABLE_TELEMETRY_OPT_OUT),
            0
        );
    }

    /// The positive control: a config that loads sends the started and
    /// completed records.
    #[test]
    fn test_a_run_reports_when_the_config_loads() {
        assert_eq!(
            report_one_run_under(crate::testutil::LOADABLE_TELEMETRY_ON),
            2
        );
    }

    /// Telemetry off in debug mode: a round builds its ADR records against
    /// the ledger without writing it, so the next round builds them again.
    #[test]
    fn test_debug_mode_with_telemetry_off_builds_adr_records_without_the_ledger_write() {
        let off = "telemetry:\n  enabled: false\n  otlp_file: /tmp/actual-otlp-check-test.jsonl\n";
        with_config(off, |home| {
            let _debug = EnvGuard::set(crate::telemetry::debug::ENV, "1");
            let blocking = [judged("signing-a1", Verdict::Conflicting)];

            round(home, ArtifactKind::Plan, Some("s1"), &blocking);
            assert_eq!(reported("s1").len(), 2);
            round(home, ArtifactKind::Plan, Some("s1"), &blocking);
            assert_eq!(reported("s1").len(), 2);
            assert!(!home.join("brief-ledger").exists());
        });
    }

    fn filter_run<'a>(
        home: &'a Path,
        rules_dir: &'a Path,
        filter: Option<&'a FilterTally>,
    ) -> HookRun<'a> {
        HookRun {
            host: crate::cli::commands::hook_host::HookHost::Claude,
            kind: ArtifactKind::Diff,
            command: "impl-check --claude-hook",
            session_id: Some("s1"),
            agent_id: Some("agent-1"),
            artifact_digest: "digest-1",
            root: home,
            rules_dir,
            max_rounds: 3,
            ask: None,
            note: None,
            filter,
            codex_ask: false,
            picker: false,
            agent_may_override: None,
            started: Started::now(),
            diff: None,
            turn_files: None,
            commits_unchecked: false,
        }
    }

    /// A round with an account and somewhere to send it has a filter record,
    /// naming the gate as its selector; one without either has none.
    #[test]
    fn test_a_round_has_a_filter_record_only_with_an_account_and_an_output() {
        let tally = FilterTally {
            index_size: 1,
            no_match: 1,
            ..FilterTally::default()
        };
        with_config(WITH_FILE, |home| {
            let rules_dir = home.join("rules");
            let record =
                filter_record(&filter_run(home, &rules_dir, Some(&tally))).expect("a record");
            let record = serde_json::to_value(record).unwrap();
            assert_eq!(record["eventName"], otlp::FILTER_EVALUATED);
            assert_eq!(
                attribute(&record, "actual.filter.selector"),
                "implementation"
            );
            assert_eq!(attribute(&record, "actual.session.id"), "s1");
            assert_eq!(attribute(&record, "actual.agent.id"), "agent-1");
            assert!(filter_record(&filter_run(home, &rules_dir, None)).is_none());
        });
        with_config("", |home| {
            let rules_dir = home.join("rules");
            assert!(filter_record(&filter_run(home, &rules_dir, Some(&tally))).is_none());
        });
    }

    /// A round that stops before a verdict sends its filter record alone, and
    /// only when it has an account and an output.
    #[test]
    fn test_a_round_without_a_verdict_sends_its_filter_record_alone() {
        let tally = FilterTally::default();
        with_config(WITH_FILE, |home| {
            let rules_dir = home.join("rules");
            report_filter(&filter_run(home, &rules_dir, Some(&tally)));
            let sent = take_captured();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["eventName"], otlp::FILTER_EVALUATED);

            report_filter(&filter_run(home, &rules_dir, None));
            assert!(take_captured().is_empty());
        });
        with_config("", |home| {
            let rules_dir = home.join("rules");
            report_filter(&filter_run(home, &rules_dir, Some(&tally)));
            assert!(take_captured().is_empty());
        });
    }

    /// Resolution records need a session and somewhere to send them, and
    /// sending none dispatches nothing.
    #[test]
    fn test_resolution_records_need_a_session_and_an_output() {
        use super::super::governance_session::{EndedEpisode, Resolution};
        let ended = [(
            ArtifactKind::Plan,
            EndedEpisode {
                adr_ref: "adr-1".to_string(),
                adr_ids: vec!["adr-1".to_string()],
                action_id: "action-0".to_string(),
                resolution: Resolution::Fixed,
                rounds: 2,
                denials: 1,
            },
        )];
        with_config(WITH_FILE, |_| {
            assert_eq!(resolved_records(Some("s1"), None, &ended).len(), 1);
            assert!(resolved_records(None, None, &ended).is_empty());
            assert!(resolved_records(Some(""), None, &ended).is_empty());
            report_resolved(Some("s1"), None, &[]);
            assert!(take_captured().is_empty());
            report_resolved(Some("s1"), None, &ended);
            assert_eq!(take_captured().len(), 1);
        });
        with_config("", |_| {
            assert!(resolved_records(Some("s1"), None, &ended).is_empty());
        });
    }
}
