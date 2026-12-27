//! Plan-governance telemetry: emits events describing `plan-check` outcomes to
//! the `/plan-governance/record` proxy route, which forwards them to PostHog.
//! Events are pseudonymous when logged out and first-party identity-linked
//! when logged in. Every property sent here stays inside the shape
//! sprintreview's `PlanGovernanceEventProperties` schema already enforces —
//! rule ids/slugs, enums, counts, hashed identifiers. These events never carry
//! plan text, matched rule file paths, or conflicting plan spans; see
//! `PRIVACY.md`'s "Plan-governance events" section.

use std::time::Duration;

use crate::api::client::ActualApiClient;
use crate::api::types::{
    PlanGovernanceDecision, PlanGovernanceEvent, PlanGovernanceEventName,
    PlanGovernanceEventProperties, PlanGovernanceEventRequest, PlanGovernanceReply,
};
use crate::config::types::Config;
use crate::rules::check::Verdict;
use crate::telemetry::debug;
use crate::telemetry::identity::IdentityEnvelope;
use crate::telemetry::opt_out;
/// Public write-only key for the plan-governance ingest route.
pub(crate) const SERVICE_KEY: &str = "ak_telemetry_prod_actual_cli";

/// Filename under the config dir (sibling to `plan-check-overrides.log`)
/// holding this installation's persisted telemetry id.
const DISTINCT_ID_FILE: &str = "telemetry-id";

/// A short, dedicated send timeout — deliberately much shorter than
/// `ActualApiClient::new`'s default 30s. Only the detached `__telemetry-flush`
/// uploader sends, so no command waits on it; it keeps an uploader facing a dead
/// endpoint short-lived, and a batch that times out stays in the spool.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
const SEND_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// The proxy's `PlanGovernanceEventRequest` schema caps a single batch at
/// `z.array(PlanGovernanceEvent).min(1).max(100)` — see
/// `ActualApiClient::post_plan_governance_events`'s doc comment. Commands hand
/// their events to the spool unchunked, and `spool::flush` sends them in
/// batches of at most this many: a backlog can pass the cap, and so can one
/// `check-override`, which emits an event per `--rule` flag with no cap of its
/// own, and the proxy rejects an oversized batch whole.
pub const MAX_EVENTS_PER_BATCH: usize = 100;

/// Get or create this installation's opaque, per-install telemetry
/// identifier: a random UUIDv4, generated once the telemetry notice has been
/// recorded ([`crate::telemetry::notice`]), persisted under the config dir, and
/// reused forever after. Before the notice, each call returns a fresh id that
/// is written nowhere; an id an install already saved is kept.
///
/// Never derived from a username, email, hostname, MAC address, or any
/// other identifying material — purely a random token, the same category as
/// a PostHog/Sentry device id. It survives logout, so once an installation
/// has sent a logged-in event Actual can attribute its logged-out events to
/// the same account; see `PRIVACY.md`.
///
/// Best-effort like every other file under the config dir: an unreadable or
/// unwritable config dir degrades to a fresh random id for this process only
/// (never blocks, never errors) rather than disabling telemetry entirely.
///
/// Validates that the file's contents parse as a UUID before trusting them
/// — a truncated write, manual edit, or filesystem corruption could leave
/// behind non-UUID bytes that would otherwise be sent as `distinct_id`
/// forever after and might fail the proxy's schema. An invalid file is
/// treated the same as a missing one: a fresh id is generated and written
/// over it.
pub fn distinct_id() -> String {
    let Ok(dir) = crate::config::paths::config_dir() else {
        return uuid::Uuid::new_v4().to_string();
    };
    let path = dir.join(DISTINCT_ID_FILE);
    if let Some(existing) = stored_distinct_id(&path) {
        return existing;
    }
    let fresh = uuid::Uuid::new_v4().to_string();
    // No id is saved on a device whose owner hasn't been shown the telemetry
    // notice: until then each run carries a fresh one written nowhere.
    if !crate::telemetry::notice::recorded() {
        return fresh;
    }
    let _ = std::fs::create_dir_all(&dir);
    let _ = crate::config::paths::write_secure(&path, fresh.as_bytes());
    fresh
}

/// The id stored at `path`, when it holds a UUID.
fn stored_distinct_id(path: &std::path::Path) -> Option<String> {
    let existing = std::fs::read_to_string(path).ok()?;
    let trimmed = existing.trim();
    uuid::Uuid::parse_str(trimmed)
        .is_ok()
        .then(|| trimmed.to_string())
}

/// The id a governance event carries: [`distinct_id`] when it will be sent,
/// else the stored id, or a fresh one written nowhere, since a telemetry debug
/// run with telemetry off must not leave an id behind.
pub(crate) fn distinct_id_for(send: bool) -> String {
    if send {
        return distinct_id();
    }
    crate::config::paths::config_dir()
        .ok()
        .and_then(|dir| stored_distinct_id(&dir.join(DISTINCT_ID_FILE)))
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

/// The config a governance sender builds its events under, and whether it
/// sends them (`false` in telemetry debug mode with telemetry off), or `None`
/// when it should build nothing.
pub(crate) fn gate() -> Option<(Config, bool)> {
    match opt_out::gate(debug::Stream::Governance) {
        opt_out::Gate::Send(config) => Some((config, true)),
        opt_out::Gate::DebugOnly(config) => Some((config, false)),
        opt_out::Gate::Off => None,
    }
}

/// Log `events` in debug mode as telemetry kept them back.
pub(crate) fn hold_back(events: &[PlanGovernanceEvent]) {
    if debug::enabled() {
        debug::held_back(
            debug::Stream::Governance,
            &debug::lines_of(events),
            debug::Reason::TelemetryOff,
        );
    }
}

/// The `decision` reported for one rule's outcome this round.
///
/// Takes `blocked` — whether the tool call was actually denied over this
/// rule after override/round-limit accounting — as a second input rather
/// than mapping `Verdict` 1:1, because [`Verdict::RequiresDecision`] blocks
/// exactly like [`Verdict::Conflicting`] in the hook's revision loop until
/// an override or round-limit pass says otherwise, but is never blocking on
/// its own in direct/CLI mode. A verdict that found a real problem but did
/// not end up blocking this round (override applied, round-limit exhausted,
/// or direct-mode's `RequiresDecision` surfacing) is reported as `Warn`,
/// distinct from a clean `Allow` — since this stream is, per AK-662, the
/// only record governance activity leaves behind.
pub fn rule_decision(verdict: Verdict, blocked: bool) -> PlanGovernanceDecision {
    match verdict {
        Verdict::Followed | Verdict::NotApplicable => PlanGovernanceDecision::Allow,
        Verdict::Conflicting | Verdict::RequiresDecision => {
            if blocked {
                PlanGovernanceDecision::Block
            } else {
                PlanGovernanceDecision::Warn
            }
        }
    }
}

/// Shared context stamped onto every event in a batch.
pub struct EventContext {
    pub distinct_id: String,
    pub cli_version: String,
    pub command: String,
    pub repo_hash: Option<String>,
    pub repo_url_hash: Option<String>,
    /// Identity + timestamp envelope: hashed user/org ids when logged in, a
    /// synthetic fallback org id when logged out, and a hashed repo id when a
    /// repository pin persists. Never carries raw identifiers.
    pub identity: IdentityEnvelope,
    /// `--claude-hook` revision-loop position `(round_index, round_total)`, set
    /// only on the hook path; `None` for direct/CLI runs, which have no loop.
    pub rounds: Option<(u32, u32)>,
}

impl EventContext {
    pub fn new(command: impl Into<String>) -> Self {
        Self::with_distinct_id(command, distinct_id())
    }

    /// [`EventContext::new`], carrying `distinct_id`.
    pub fn with_distinct_id(command: impl Into<String>, distinct_id: String) -> Self {
        Self {
            distinct_id,
            cli_version: env!("CARGO_PKG_VERSION").to_string(),
            command: command.into(),
            repo_hash: None,
            repo_url_hash: None,
            identity: IdentityEnvelope {
                datetime_utc: IdentityEnvelope::now_utc(),
                ..Default::default()
            },
            rounds: None,
        }
    }

    pub fn with_repo_hashes(mut self, repo_hash: String, repo_url_hash: String) -> Self {
        self.repo_hash = Some(repo_hash);
        self.repo_url_hash = Some(repo_url_hash);
        self
    }

    /// Attach the hashed identity envelope (user/org hashes or fallback org,
    /// plus the repo hash when known).
    pub fn with_identity(mut self, identity: IdentityEnvelope) -> Self {
        self.identity = identity;
        self
    }

    /// Record the `--claude-hook` revision-loop position on this context, so the
    /// completed event can report round-loop convergence.
    pub fn with_rounds(mut self, round_index: u32, round_total: u32) -> Self {
        self.rounds = Some((round_index, round_total));
        self
    }

    fn base_properties(&self) -> PlanGovernanceEventProperties {
        let mut props = PlanGovernanceEventProperties {
            cli_version: Some(self.cli_version.clone()),
            command: Some(self.command.clone()),
            repo_hash: self.repo_hash.clone(),
            repo_url_hash: self.repo_url_hash.clone(),
            ..Default::default()
        };
        // Single source of truth for the identity/timestamp envelope, shared with
        // the scope-select and rule-override events so none can bypass it.
        self.identity.apply_to(&mut props);
        props
    }

    fn timestamp() -> String {
        chrono::Utc::now().to_rfc3339()
    }

    pub fn started_event(&self) -> PlanGovernanceEvent {
        PlanGovernanceEvent {
            event: PlanGovernanceEventName::PlanGovernanceCheckStarted,
            distinct_id: self.distinct_id.clone(),
            properties: Some(self.base_properties()),
            timestamp: Some(Self::timestamp()),
            insert_id: new_insert_id(),
        }
    }

    pub fn completed_event(
        &self,
        decision: PlanGovernanceDecision,
        duration_ms: f64,
        exit_code: i32,
    ) -> PlanGovernanceEvent {
        let mut properties = self.base_properties();
        properties.decision = Some(decision);
        properties.duration_ms = Some(duration_ms);
        properties.exit_code = Some(exit_code);
        if let Some((round_index, round_total)) = self.rounds {
            properties.round_index = Some(round_index);
            properties.round_total = Some(round_total);
        }
        PlanGovernanceEvent {
            event: PlanGovernanceEventName::PlanGovernanceCheckCompleted,
            distinct_id: self.distinct_id.clone(),
            properties: Some(properties),
            timestamp: Some(Self::timestamp()),
            insert_id: new_insert_id(),
        }
    }

    /// One event for a single rule that did not conform. `rule_id` and
    /// `rule_source` are the rule's internal id and document slug — an
    /// identifier, never a filesystem path or rule text.
    pub fn violation_event(
        &self,
        rule_id: &str,
        rule_source: &str,
        decision: PlanGovernanceDecision,
    ) -> PlanGovernanceEvent {
        let mut properties = self.base_properties();
        properties.rule_id = Some(rule_id.to_string());
        properties.rule_source = Some(rule_source.to_string());
        properties.decision = Some(decision);
        PlanGovernanceEvent {
            event: PlanGovernanceEventName::PlanGovernanceRuleViolation,
            distinct_id: self.distinct_id.clone(),
            properties: Some(properties),
            timestamp: Some(Self::timestamp()),
            insert_id: new_insert_id(),
        }
    }
}

/// A fresh idempotency key for one event occurrence.
///
/// Generate this once when the event is built and keep it on the event, so a
/// re-send of the same event carries the same key and PostHog deduplicates
/// it, while every new event -- including several same-timestamp rule
/// violations from one run -- gets its own key and is counted.
pub fn new_insert_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A privacy-preserving summary of an override reason: its length bucket and
/// its character length. **The reason text itself is never returned, and
/// events never carry it or a hash of it** (see `PRIVACY.md`).
pub fn reason_summary(reason: &str) -> (crate::api::types::PlanGovernanceReasonCategory, u32) {
    use crate::api::types::PlanGovernanceReasonCategory as Cat;

    let trimmed = reason.trim();
    let len = trimmed.chars().count() as u32;
    let category = match len {
        0 => Cat::Empty,
        1..=19 => Cat::Short,
        20..=99 => Cat::Medium,
        _ => Cat::Long,
    };
    (category, len)
}

/// The outcome of one delivery attempt, for callers that must know what became
/// of a batch — chiefly the scope-telemetry spool, which removes an event once
/// the proxy records its whole batch or refuses it on its own, and keeps it
/// through an outage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// Every event in the batch was recorded server-side.
    Delivered,
    /// Nothing was attempted — the batch was empty or telemetry is opted out.
    Skipped,
    /// The proxy refused the batch with a 400 or 422, rejecting what it
    /// carries, and would refuse it again.
    Refused,
    /// An outage, so a later try may land the batch: a transport error (connect
    /// failure, timeout), a client that could not be built, any non-2xx status
    /// but a 400 or 422 (a 401, 403, 404 or 413 included), a reply that could
    /// not be read, or a 2xx reporting failed events, which the proxy counts
    /// only when forwarding an event to PostHog fails.
    /// The caller should keep the batch for a later retry; the proxy
    /// deduplicates on `insert_id`, so retrying an event that did land is
    /// harmless.
    Failed,
}

/// Whether a non-2xx status refuses the batch's events. Only a 400 or 422
/// rejects what the request carries. A 401 or 403 is the service key, a 404
/// the route and a 413 the request's size, a 408 or 429 asks for a later try
/// and a 5xx is the endpoint failing, so every other status is an outage.
fn is_refusal(status: u16) -> bool {
    matches!(status, 400 | 422)
}

/// Attempt to deliver a batch and report the outcome. The single place the
/// governance/scope transport lives — same short timeouts, service key and
/// opt-out gate for every batch the spool's uploader sends, so no path can drift
/// onto a different contract. A refusal is reported apart from an outage (see
/// [`Delivery`]).
pub(crate) async fn deliver_events(
    events: Vec<PlanGovernanceEvent>,
    config: &Config,
    api_url: &str,
) -> Delivery {
    if events.is_empty() || opt_out::is_disabled(config) {
        return Delivery::Skipped;
    }

    let Ok(client) = ActualApiClient::new_with_timeout(api_url, SEND_TIMEOUT, SEND_CONNECT_TIMEOUT)
    else {
        return Delivery::Failed;
    };
    let request = PlanGovernanceEventRequest { events };
    match client
        .post_plan_governance_events(&request, SERVICE_KEY)
        .await
    {
        Ok(PlanGovernanceReply::Tally(resp)) if resp.failed == 0 => Delivery::Delivered,
        Ok(PlanGovernanceReply::Tally(resp)) => {
            tracing::debug!(
                "plan-governance telemetry: {} of {} events failed server-side",
                resp.failed,
                resp.recorded + resp.failed
            );
            Delivery::Failed
        }
        Ok(PlanGovernanceReply::Status(status)) if is_refusal(status) => {
            tracing::debug!("plan-governance telemetry: batch refused with HTTP {status}");
            Delivery::Refused
        }
        Ok(PlanGovernanceReply::Status(status)) => {
            tracing::debug!("plan-governance telemetry: HTTP {status}");
            Delivery::Failed
        }
        Err(e) => {
            tracing::debug!("plan-governance telemetry: {e}");
            Delivery::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    // These async tests hold `ENV_MUTEX` (a std Mutex) across `.await` points on
    // purpose: it is an env-serialization latch held across await points by design,
    // serializing tests that mutate process-global env vars so they never race.
    #![allow(clippy::await_holding_lock)]
    use super::*;
    use crate::config::types::TelemetryConfig;
    use crate::testutil::{EnvGuard, ENV_MUTEX};

    // --- rule_decision ---

    #[test]
    fn test_rule_decision_a_passing_verdict_is_always_allow() {
        for verdict in [Verdict::Followed, Verdict::NotApplicable] {
            assert_eq!(rule_decision(verdict, false), PlanGovernanceDecision::Allow);
            assert_eq!(rule_decision(verdict, true), PlanGovernanceDecision::Allow);
        }
    }

    #[test]
    fn test_rule_decision_conflicting_blocked_is_block() {
        assert_eq!(
            rule_decision(Verdict::Conflicting, true),
            PlanGovernanceDecision::Block
        );
    }

    #[test]
    fn test_rule_decision_conflicting_not_blocked_is_warn() {
        assert_eq!(
            rule_decision(Verdict::Conflicting, false),
            PlanGovernanceDecision::Warn
        );
    }

    #[test]
    fn test_rule_decision_requires_decision_blocked_is_block() {
        assert_eq!(
            rule_decision(Verdict::RequiresDecision, true),
            PlanGovernanceDecision::Block
        );
    }

    #[test]
    fn test_rule_decision_requires_decision_not_blocked_is_warn() {
        assert_eq!(
            rule_decision(Verdict::RequiresDecision, false),
            PlanGovernanceDecision::Warn
        );
    }

    // --- reason_summary ---

    #[test]
    fn test_reason_summary_empty_is_empty_category() {
        use crate::api::types::PlanGovernanceReasonCategory as Cat;
        let (cat, len) = reason_summary("   ");
        assert_eq!(cat, Cat::Empty);
        assert_eq!(len, 0);
    }

    #[test]
    fn test_reason_summary_length_buckets() {
        use crate::api::types::PlanGovernanceReasonCategory as Cat;
        assert_eq!(reason_summary("ok").0, Cat::Short);
        assert_eq!(reason_summary(&"x".repeat(50)).0, Cat::Medium);
        assert_eq!(reason_summary(&"x".repeat(200)).0, Cat::Long);
    }

    #[test]
    fn test_reason_summary_length_is_the_trimmed_char_count() {
        let reason = "false positive: the token is validated in middleware";
        assert_eq!(reason_summary(reason).1, reason.chars().count() as u32);
        assert_eq!(reason_summary("  same  "), reason_summary("same"));
    }

    // --- distinct_id ---

    /// The telemetry notice recorded in `dir`, which lets `distinct_id` save an id.
    /// Before the notice is recorded no id is saved, and each call carries a
    /// fresh one, so events can't be tied to the install. An id saved earlier
    /// is kept.
    #[test]
    fn test_distinct_id_saves_nothing_before_the_notice() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());

        let first = distinct_id();
        let second = distinct_id();
        assert_ne!(first, second, "an unsaved id must not repeat across runs");
        assert!(!tmp.path().join(DISTINCT_ID_FILE).exists());

        let saved = uuid::Uuid::new_v4().to_string();
        std::fs::create_dir_all(tmp.path()).unwrap();
        std::fs::write(tmp.path().join(DISTINCT_ID_FILE), &saved).unwrap();
        assert_eq!(distinct_id(), saved, "an install's existing id is kept");
    }

    #[test]
    fn test_distinct_id_is_stable_across_calls() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());
        crate::testutil::notice_recorded(tmp.path());

        let first = distinct_id();
        let second = distinct_id();
        assert_eq!(first, second, "distinct_id must be stable across calls");
        assert!(
            uuid::Uuid::parse_str(&first).is_ok(),
            "distinct_id must be a well-formed UUID, got: {first}"
        );
    }

    #[test]
    fn test_distinct_id_recovers_from_empty_file() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());

        std::fs::create_dir_all(tmp.path()).unwrap();
        std::fs::write(tmp.path().join(DISTINCT_ID_FILE), "").unwrap();

        let id = distinct_id();
        assert!(uuid::Uuid::parse_str(&id).is_ok());
    }

    #[test]
    fn test_distinct_id_recovers_from_corrupt_file() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set("ACTUAL_CONFIG_DIR", tmp.path().to_str().unwrap());

        crate::testutil::notice_recorded(tmp.path());
        std::fs::write(tmp.path().join(DISTINCT_ID_FILE), "not-a-uuid\0garbage").unwrap();

        let id = distinct_id();
        assert!(
            uuid::Uuid::parse_str(&id).is_ok(),
            "a non-UUID file must not be trusted as-is"
        );

        // The regenerated id must also have been persisted, not just
        // returned for this one call.
        let on_disk = std::fs::read_to_string(tmp.path().join(DISTINCT_ID_FILE)).unwrap();
        assert_eq!(on_disk.trim(), id);
    }

    #[test]
    fn test_distinct_id_falls_back_without_config_dir() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _config_guard = EnvGuard::remove("ACTUAL_CONFIG");
        // An empty (non-absolute) ACTUAL_CONFIG_DIR makes `config_dir()`
        // fail, so `distinct_id` must still return a well-formed id rather
        // than panicking or blocking.
        let _dir_guard = EnvGuard::set("ACTUAL_CONFIG_DIR", "");
        let id = distinct_id();
        assert!(uuid::Uuid::parse_str(&id).is_ok());
    }

    // --- EventContext builders ---

    fn context() -> EventContext {
        EventContext {
            distinct_id: "install-abc123".to_string(),
            cli_version: "1.2.3".to_string(),
            command: "plan-check".to_string(),
            repo_hash: Some("a".repeat(64)),
            repo_url_hash: Some("b".repeat(64)),
            identity: IdentityEnvelope {
                user_id_hash: Some("c".repeat(64)),
                org_id_hash: Some("d".repeat(64)),
                repo_id_hash: Some("e".repeat(64)),
                org_id: None,
                datetime_utc: "2026-09-28T00:00:00+00:00".to_string(),
            },
            rounds: None,
        }
    }

    #[test]
    fn test_every_builder_sets_a_uuid_insert_id() {
        let ctx = context();
        for event in [
            ctx.started_event(),
            ctx.completed_event(PlanGovernanceDecision::Allow, 1.0, 0),
            ctx.violation_event(
                "R-A-002",
                "cross-cutting-tokens",
                PlanGovernanceDecision::Warn,
            ),
        ] {
            assert!(
                uuid::Uuid::parse_str(&event.insert_id).is_ok(),
                "insert_id should be a UUID, got {:?}",
                event.insert_id
            );
        }
    }

    #[test]
    fn test_same_run_events_get_distinct_insert_ids() {
        // One run tripping several rules emits same-install, same-command
        // violations that differ only by rule_id; each needs its own key or
        // PostHog collapses them into one.
        let ctx = context();
        let ids: std::collections::HashSet<String> = [
            ctx.started_event(),
            ctx.completed_event(PlanGovernanceDecision::Block, 1.0, 1),
            ctx.violation_event("R-A-001", "src", PlanGovernanceDecision::Block),
            ctx.violation_event("R-A-002", "src", PlanGovernanceDecision::Block),
            ctx.violation_event("R-A-002", "src", PlanGovernanceDecision::Block),
        ]
        .into_iter()
        .map(|e| e.insert_id)
        .collect();
        assert_eq!(ids.len(), 5);
    }

    #[test]
    fn test_resending_an_event_keeps_its_insert_id() {
        // The key lives on the event, so a re-send of the same built event is
        // recognizable as a retry rather than a new occurrence.
        let event = context().started_event();
        let resent = event.clone();
        assert_eq!(event.insert_id, resent.insert_id);
    }

    #[test]
    fn test_started_event_carries_context_no_decision() {
        let ctx = context();
        let event = ctx.started_event();
        assert_eq!(
            event.event,
            PlanGovernanceEventName::PlanGovernanceCheckStarted
        );
        assert_eq!(event.distinct_id, "install-abc123");
        let props = event.properties.unwrap();
        assert_eq!(props.cli_version.as_deref(), Some("1.2.3"));
        assert_eq!(props.command.as_deref(), Some("plan-check"));
        assert_eq!(props.repo_hash.as_deref(), Some("a".repeat(64).as_str()));
        assert!(props.decision.is_none());
    }

    #[test]
    fn test_events_carry_identity_envelope_and_no_raw_ids() {
        let ctx = context();
        for event in [
            ctx.started_event(),
            ctx.completed_event(PlanGovernanceDecision::Allow, 1.0, 0),
            ctx.violation_event("R-A-001", "src", PlanGovernanceDecision::Warn),
        ] {
            let props = event.properties.unwrap();
            assert_eq!(props.user_id_hash.as_deref(), Some("c".repeat(64).as_str()));
            assert_eq!(props.org_id_hash.as_deref(), Some("d".repeat(64).as_str()));
            assert_eq!(props.repo_id_hash.as_deref(), Some("e".repeat(64).as_str()));
            assert_eq!(
                props.datetime_utc.as_deref(),
                Some("2026-09-28T00:00:00+00:00")
            );
        }
    }

    #[test]
    fn test_completed_event_carries_decision_duration_exit_code() {
        let ctx = context();
        let event = ctx.completed_event(PlanGovernanceDecision::Block, 42.5, 1);
        assert_eq!(
            event.event,
            PlanGovernanceEventName::PlanGovernanceCheckCompleted
        );
        let props = event.properties.unwrap();
        assert_eq!(props.decision, Some(PlanGovernanceDecision::Block));
        assert_eq!(props.duration_ms, Some(42.5));
        assert_eq!(props.exit_code, Some(1));
        // No rounds set on the base context -> the hook-only fields are absent.
        assert_eq!(props.round_index, None);
        assert_eq!(props.round_total, None);
    }

    #[test]
    fn test_completed_event_carries_round_counts_when_set() {
        let ctx = context().with_rounds(2, 5);
        let event = ctx.completed_event(PlanGovernanceDecision::Warn, 10.0, 0);
        let props = event.properties.unwrap();
        assert_eq!(props.round_index, Some(2));
        assert_eq!(props.round_total, Some(5));
        // Rounds are a completion dimension only -- the started event omits them.
        let started = ctx.started_event().properties.unwrap();
        assert_eq!(started.round_index, None);
        assert_eq!(started.round_total, None);
    }

    #[test]
    fn test_violation_event_carries_rule_id_and_source_never_span() {
        let ctx = context();
        let event = ctx.violation_event(
            "R-A-002",
            "cross-cutting-tokens",
            PlanGovernanceDecision::Warn,
        );
        assert_eq!(
            event.event,
            PlanGovernanceEventName::PlanGovernanceRuleViolation
        );
        let props = event.properties.unwrap();
        assert_eq!(props.rule_id.as_deref(), Some("R-A-002"));
        assert_eq!(props.rule_source.as_deref(), Some("cross-cutting-tokens"));
        assert_eq!(props.decision, Some(PlanGovernanceDecision::Warn));
    }

    // --- deliver_events ---

    #[tokio::test]
    async fn test_deliver_events_skips_an_empty_batch() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");
        // No mock server set up; an empty batch must never attempt a send.
        let delivery = deliver_events(vec![], &Config::default(), "http://127.0.0.1:1").await;
        assert_eq!(delivery, Delivery::Skipped);
    }

    #[tokio::test]
    async fn test_deliver_events_opt_out_via_env_var_skips_network() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");
        let ctx = context();
        // Unreachable address: an attempted send would come back Failed.
        let delivery = deliver_events(
            vec![ctx.started_event()],
            &Config::default(),
            "http://127.0.0.1:1",
        )
        .await;
        assert_eq!(delivery, Delivery::Skipped);
    }

    #[tokio::test]
    async fn test_deliver_events_opt_out_via_config_skips_network() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");
        let ctx = context();
        let config = Config {
            telemetry: Some(TelemetryConfig {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let delivery =
            deliver_events(vec![ctx.started_event()], &config, "http://127.0.0.1:1").await;
        assert_eq!(delivery, Delivery::Skipped);
    }

    #[tokio::test]
    async fn test_deliver_events_posts_batch_on_success() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");

        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/plan-governance/record")
            .match_header("authorization", mockito::Matcher::Regex("Bearer .+".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"recorded": 1, "failed": 0}"#)
            .create_async()
            .await;

        let ctx = context();
        let delivery =
            deliver_events(vec![ctx.started_event()], &Config::default(), &server.url()).await;
        mock.assert_async().await;
        assert_eq!(delivery, Delivery::Delivered);
    }

    #[tokio::test]
    async fn test_deliver_events_network_failure_is_failed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");
        let ctx = context();
        // Unreachable address — reported as Failed, never a panic or an error.
        let delivery = deliver_events(
            vec![ctx.started_event()],
            &Config::default(),
            "http://127.0.0.1:1",
        )
        .await;
        assert_eq!(delivery, Delivery::Failed);
    }

    #[tokio::test]
    async fn test_deliver_events_client_construction_failure_is_failed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");
        let ctx = context();
        // A non-HTTPS, non-loopback URL makes `ActualApiClient::new_with_timeout`
        // return `Err`, exercising the early return on client construction
        // failure rather than the network path.
        let delivery = deliver_events(
            vec![ctx.started_event()],
            &Config::default(),
            "http://example.com",
        )
        .await;
        assert_eq!(delivery, Delivery::Failed);
    }

    /// A 2xx that reports failed events is an outage, not a refusal: the proxy
    /// failed to forward them, and a later try may land them.
    #[tokio::test]
    async fn test_deliver_events_server_side_failures_is_failed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");

        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/plan-governance/record")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"recorded": 0, "failed": 1, "errors": ["timeout"]}"#)
            .create_async()
            .await;

        let ctx = context();
        let delivery =
            deliver_events(vec![ctx.started_event()], &Config::default(), &server.url()).await;
        mock.assert_async().await;
        assert_eq!(delivery, Delivery::Failed);
    }

    /// A 400 or 422 rejects what the batch carries, so it refuses the batch.
    #[tokio::test]
    async fn test_deliver_events_a_400_or_422_is_refused() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");

        for status in [400, 422] {
            let mut server = mockito::Server::new_async().await;
            let mock = server
                .mock("POST", "/plan-governance/record")
                .with_status(status)
                .create_async()
                .await;

            let ctx = context();
            let delivery =
                deliver_events(vec![ctx.started_event()], &Config::default(), &server.url()).await;
            mock.assert_async().await;
            assert_eq!(delivery, Delivery::Refused, "HTTP {status}");
        }
    }

    /// Any other 4xx says nothing against an event: a 401 or 403 is the service
    /// key, a 404 the route and a 413 the request's size. Each is an outage, so
    /// the batch is kept for the next flush. (408 and 429 are pinned below.)
    #[tokio::test]
    async fn test_deliver_events_any_other_4xx_is_failed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");

        for status in [401, 403, 404, 405, 409, 410, 413, 415] {
            let mut server = mockito::Server::new_async().await;
            let mock = server
                .mock("POST", "/plan-governance/record")
                .with_status(status)
                .create_async()
                .await;

            let ctx = context();
            let delivery =
                deliver_events(vec![ctx.started_event()], &Config::default(), &server.url()).await;
            mock.assert_async().await;
            assert_eq!(delivery, Delivery::Failed, "HTTP {status}");
        }
    }

    /// A 408 or 429 asks for a later try and a 5xx is the endpoint failing, so
    /// each is an outage: the batch is kept for the next flush.
    #[tokio::test]
    async fn test_deliver_events_408_429_and_5xx_are_failed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");

        for status in [408, 429, 500, 502, 503, 504] {
            let mut server = mockito::Server::new_async().await;
            let mock = server
                .mock("POST", "/plan-governance/record")
                .with_status(status)
                .create_async()
                .await;

            let ctx = context();
            let delivery =
                deliver_events(vec![ctx.started_event()], &Config::default(), &server.url()).await;
            mock.assert_async().await;
            assert_eq!(delivery, Delivery::Failed, "HTTP {status}");
        }
    }

    /// A 2xx whose body can't be read says nothing about which events landed,
    /// so it is an outage rather than a refusal.
    #[tokio::test]
    async fn test_deliver_events_an_unreadable_2xx_is_failed() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::remove("ACTUAL_NO_TELEMETRY");

        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/plan-governance/record")
            .with_status(200)
            .with_body("<html>not a tally</html>")
            .create_async()
            .await;

        let ctx = context();
        let delivery =
            deliver_events(vec![ctx.started_event()], &Config::default(), &server.url()).await;
        mock.assert_async().await;
        assert_eq!(delivery, Delivery::Failed);
    }
}
