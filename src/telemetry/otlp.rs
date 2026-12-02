//! ADR telemetry as OpenTelemetry log events in Actual's `actual.*` event
//! catalog, over OTLP/HTTP with protobuf encoding: ADRs entering an agent's
//! context and meeting the gates, the selections that chose them, the gate
//! checks themselves, and session ends.
//!
//! # Design
//!
//! **Events, not spans.** Each event is one `LogRecord` with `eventName` set.
//! An ADR entering context happens at a point in time and has no duration,
//! which is what the semantic conventions reserve events for, and an event
//! needs no enclosing span. A check, which does take time, is two events, one
//! when it starts and one when it completes, and the second carries the
//! duration.
//!
//! **No identity on the record.** A record names no user, organization,
//! repository or installation, hashed or otherwise. It carries ids that
//! correlate events instead: one per event, one per CLI execution, and the
//! agent session's.
//!
//! **Protobuf on the wire, OTLP/JSON on disk.** Records are built and spooled
//! as OTLP/JSON. The uploader builds each request from the official
//! `opentelemetry-proto` messages and POSTs it as binary protobuf on the
//! existing HTTP client, while the file sink keeps the same request as a line
//! of OTLP/JSON a person can read. The OpenTelemetry SDK would add a
//! background exporter to a process that lives for milliseconds. A test
//! decodes what the endpoint receives with the official types and checks it
//! against the file's line.
//!
//! **On by default in release builds.** With no endpoint set, a release build
//! sends to `/v1/logs` on the API address the CLI's other telemetry uses, and
//! turning telemetry off stops it. Debug builds and unit tests, which is
//! what `cargo test` and the coverage job build, send only to an endpoint
//! someone sets, so the CLI's own tests never post these events to Actual's
//! API. Only this CLI's own settings are read, never `OTEL_EXPORTER_OTLP_*`,
//! which a shell or CI job may set for other tools.
//!
//! **The hook spools, a detached uploader sends.** The hook appends records to
//! [`OTLP_LOGS`] and spawns `__telemetry-flush`, whose [`flush`] takes them
//! out a request at a time for up to [`SEND_BUDGET`], writes each request to
//! the file sink, and POSTs it. Nothing here prints: every outcome is logged
//! at debug and dropped.
//!
//! **Signed in, a request to Actual's API says whose events it holds.** When
//! the endpoint is at the address the advisor uses, the records recorded under
//! the current sign-in go in a request carrying its access token as the
//! bearer, and Actual attributes them from the token. The records themselves
//! gain no identity field. [`crate::telemetry::sign_in`] decides which records
//! the token covers, and a 401 sends the batch again once, signed out.
//!
//! **Typed reason text, decision ids and reported file paths go only with
//! the token.** A request without it, and the file sink's copy of that
//! request, leaves out the attributes in [`SIGNED_IN_ONLY`], since Actual
//! can restrict and delete only events it can tie to an organization.

use std::borrow::Cow;
use std::future::Future;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use opentelemetry_proto::tonic::collector::logs::v1 as collector;
use opentelemetry_proto::tonic::common::v1 as common;
use opentelemetry_proto::tonic::logs::v1 as logs;
use opentelemetry_proto::tonic::resource::v1 as resource;
use prost::Message;
use serde::{Deserialize, Serialize};

use crate::cli::commands::hook_host::{CLAUDE_CODE_MARKERS, CODEX_SHELL_MARKERS, HOOK_HOST_ENV};
use crate::config::types::{validate_otlp_file, validate_otlp_logs_endpoint, Config};
use crate::rules::scope::FilterTally;
use crate::telemetry::debug::{self, Entry, Stage, Stream};
use crate::telemetry::opt_out;
use crate::telemetry::sign_in::{self, SignIn};
use crate::telemetry::spool::OTLP_LOGS;
use crate::update_check::Channel;
use crate::version_gate::PLUGIN_VERSION_ENV;

/// The event sent when an ADR is detected: by entering a session's context
/// for the first time, or by a gate judging any of its rules.
pub(crate) const ADR_DETECTED: &str = "actual.adr.detected";

/// The event sent when a gate is evaluated: a gate blocking on an ADR's rules,
/// or a human overriding them with `check-override`.
pub(crate) const GATE_EVALUATED: &str = "actual.gate.evaluated";

/// The event a `plan-check` or `impl-check` run sends for its start.
pub(crate) const ACTION_STARTED: &str = "actual.action.started";

/// The event the same run sends once it has a verdict.
pub(crate) const ACTION_COMPLETED: &str = "actual.action.completed";

pub(crate) const SESSION_ENDED: &str = "actual.session.ended";

/// The event an `actual adr check` run sends once it has checked the files.
pub(crate) const ADR_DISCOVERED: &str = "actual.adr.discovered";

/// The event a run of an `actual adr` review command sends: `accept`,
/// `reject`, `publish`, `unpublish`, `delete`, `restore` or `update`.
pub(crate) const ADR_REVIEWED: &str = "actual.adr.reviewed";

/// The event a run of `actual adr new` or `actual adr create` sends.
pub(crate) const ADR_CREATED: &str = "actual.adr.created";

/// The event an `actual adr discover` run sends once it has sorted the files.
pub(crate) const ADR_SURVEYED: &str = "actual.adr.surveyed";

/// The event an `actual adr normalize` run sends once it has dealt with the
/// files.
pub(crate) const ADR_NORMALIZED: &str = "actual.adr.normalized";

/// The event `rules report-use` sends for each ADR the agent says it used in
/// a turn, in answer to the Stop hook's question.
pub(crate) const ADR_REPORTED: &str = "actual.adr.reported";

/// The event the rules brief and the gates send for each selection that
/// reaches the agent or the judge: what they kept, and what they dropped at
/// each step and why.
pub(crate) const FILTER_EVALUATED: &str = "actual.filter.evaluated";

/// The event a gate sends once per logical ADR when a block on it ends: how
/// it ended, and how long and how hard it held.
pub(crate) const GATE_RESOLVED: &str = "actual.gate.resolved";

/// The typed reason of an `other` override, which only a request carrying the
/// sign-in's token holds.
const REASON_TEXT: &str = "actual.override.reason_text";

/// The decision a review command acted on, which only a request carrying the
/// sign-in's token holds.
const DECISION_ID: &str = "actual.adr.decision_id";

/// The repository path an agent's report anchors a claim to, which only a
/// request carrying the sign-in's token holds.
const REPORT_FILE_PATH: &str = "actual.report.file_path";

/// Where a session's token totals came from, and the totals: one entry per
/// model in each list, in the same order. Only a request carrying the
/// sign-in's token holds them.
const USAGE_SOURCE: &str = "actual.usage.source";
const USAGE_MODELS: &str = "actual.usage.models";
const USAGE_INPUT: &str = "actual.usage.input_tokens";
const USAGE_OUTPUT: &str = "actual.usage.output_tokens";
const USAGE_CACHE_READ: &str = "actual.usage.cache_read_tokens";
const USAGE_CACHE_WRITE: &str = "actual.usage.cache_write_tokens";

/// The attributes [`LogRecord::signed_out`] leaves out.
const SIGNED_IN_ONLY: [&str; 9] = [
    REASON_TEXT,
    DECISION_ID,
    REPORT_FILE_PATH,
    USAGE_SOURCE,
    USAGE_MODELS,
    USAGE_INPUT,
    USAGE_OUTPUT,
    USAGE_CACHE_READ,
    USAGE_CACHE_WRITE,
];

/// The version of the attributes below, sent as `actual.event.schema_version`.
/// 2 adds `actual.override.reason` and `actual.override.reason_text`; 3 adds
/// the [`ADR_DISCOVERED`] and [`ADR_REVIEWED`] events; 4 adds
/// `actual.adr.verdict`; 5 adds [`ADR_REPORTED`] and its `actual.turn.index`
/// and `actual.report.*` attributes; 6 adds [`FILTER_EVALUATED`] and its
/// `actual.filter.*` attributes; 7 adds [`GATE_RESOLVED`] and its
/// `actual.gate.mechanism`, `actual.gate.resolution`, `actual.gate.rounds`,
/// `actual.gate.denials` and `actual.gate.block_action_id` attributes; 8 is
/// the web app's `actual.adr.reviewed` attributes, which the CLI doesn't
/// send; 9 adds [`ADR_CREATED`] and its `actual.adr.create.*` attributes; 10
/// adds `actual.adr.review.pathway` and `actual.adr.review.prior_status` to
/// [`ADR_REVIEWED`]; 11 adds the `actual.usage.*` token totals to
/// [`SESSION_ENDED`]; 13 adds [`ADR_SURVEYED`] and [`ADR_NORMALIZED`] and
/// their `actual.adr.survey.*` and `actual.adr.normalize.*` attributes; 14
/// widens what `actual.filter.dropped.excluded_path` counts to the rule files a
/// diff's changed files fall outside the declared paths of; 15 adds
/// `actual.plugin.version`, `actual.agent.host` and `actual.install.channel`
/// to every record.
const SCHEMA_VERSION: i64 = 15;

/// `deployment.environment.name`: release builds are the ones users run.
const ENVIRONMENT: &str = if cfg!(debug_assertions) {
    "development"
} else {
    "production"
};

/// `actual.surface`: the kind of producer this CLI is.
const SURFACE: &str = "coding-agent";

/// Overrides `telemetry.otlp_logs_endpoint`.
const ENDPOINT_ENV: &str = "ACTUAL_OTLP_LOGS_ENDPOINT";

/// Overrides `telemetry.otlp_file`.
const FILE_ENV: &str = "ACTUAL_OTLP_FILE";

/// Whether a run with no endpoint set sends to [`default_endpoint`]: release
/// builds do, and debug builds and unit tests don't.
const SENDS_BY_DEFAULT: bool = !cfg!(any(test, debug_assertions));

/// Records per request.
pub(crate) const MAX_RECORDS_PER_REQUEST: usize = 100;

/// How long one upload may take in all, every request and retry included.
/// The batches it hasn't reached by then stay in the spool for the next one.
pub(crate) const SEND_BUDGET: Duration = Duration::from_secs(5);

/// The first retry's nominal wait, doubled for each retry after it.
const BACKOFF_BASE: Duration = Duration::from_millis(500);

/// `SEVERITY_NUMBER_INFO`.
const SEVERITY_INFO: i32 = 9;

/// The service, SDK and instrumentation scope name. Never `opentelemetry`,
/// which is reserved for OpenTelemetry's own SDKs.
const NAME: &str = env!("CARGO_PKG_NAME");

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where this run's records go. At least one is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outputs {
    /// The OTLP/HTTP logs URL, used as-is.
    pub(crate) endpoint: Option<String>,
    /// The file each request body is appended to, one per line.
    pub(crate) file: Option<PathBuf>,
}

impl Outputs {
    /// This run's outputs, or `None` when telemetry is opted out or nothing
    /// usable is set. The opt-out is checked first. Each setting is its env
    /// override when that is non-empty, else the config value. An endpoint set
    /// in neither falls back to [`default_endpoint`] in a release build. A
    /// value that fails validation, the default included, sends nothing to its
    /// output, so a broken endpoint never falls back to Actual's API.
    pub(crate) fn resolve(config: &Config) -> Option<Self> {
        Self::resolve_with(config, SENDS_BY_DEFAULT)
    }

    /// [`Outputs::resolve`], with `by_default` in place of
    /// [`SENDS_BY_DEFAULT`].
    fn resolve_with(config: &Config, by_default: bool) -> Option<Self> {
        if opt_out::is_disabled(config) {
            return None;
        }
        Self::settings(config, by_default)
    }

    /// The outputs this run would have with telemetry on, for debug mode to
    /// build what it would send.
    pub(crate) fn resolve_ignoring_opt_out(config: &Config) -> Option<Self> {
        Self::settings(config, SENDS_BY_DEFAULT)
    }

    fn settings(config: &Config, by_default: bool) -> Option<Self> {
        let telemetry = config.telemetry.as_ref();
        let endpoint = setting(
            ENDPOINT_ENV,
            telemetry.and_then(|t| t.otlp_logs_endpoint.as_deref()),
        )
        .or_else(|| by_default.then(|| default_endpoint(config)))
        .filter(|url| validate_otlp_logs_endpoint(url).is_ok());
        let file = setting(FILE_ENV, telemetry.and_then(|t| t.otlp_file.as_deref()))
            .filter(|path| validate_otlp_file(path).is_ok())
            .map(PathBuf::from);
        (endpoint.is_some() || file.is_some()).then_some(Self { endpoint, file })
    }
}

/// `/v1/logs` on the API address the CLI's other telemetry uses: the config
/// file's `api_url`, else the built-in one.
fn default_endpoint(config: &Config) -> String {
    let api_url = crate::telemetry::spool::resolved_api_url(config);
    format!("{}/v1/logs", api_url.trim_end_matches('/'))
}

fn setting(env: &str, configured: Option<&str>) -> Option<String> {
    std::env::var(env)
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            configured
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
}

/// One `LogRecord` in OTLP/JSON: lowerCamelCase keys, 64-bit integers as
/// decimal strings, ids as hex. An absent field reads as its default. This is
/// the form the file sink holds, and the spool with a [`Spooled`] stamp beside
/// it; the endpoint gets [`LogRecord::to_proto`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LogRecord {
    time_unix_nano: String,
    observed_time_unix_nano: String,
    severity_number: i32,
    event_name: String,
    attributes: Vec<KeyValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    span_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flags: Option<u32>,
}

impl LogRecord {
    /// The official message for this record, or `None` when a spooled copy
    /// was damaged: a time that isn't a count of nanoseconds, or an id that
    /// isn't hex.
    fn to_proto(&self) -> Option<logs::LogRecord> {
        Some(logs::LogRecord {
            time_unix_nano: self.time_unix_nano.parse().ok()?,
            observed_time_unix_nano: self.observed_time_unix_nano.parse().ok()?,
            severity_number: self.severity_number,
            event_name: self.event_name.clone(),
            attributes: self.attributes.iter().map(KeyValue::to_proto).collect(),
            trace_id: hex_bytes(self.trace_id.as_deref().unwrap_or_default())?,
            span_id: hex_bytes(self.span_id.as_deref().unwrap_or_default())?,
            flags: self.flags.unwrap_or_default(),
            ..Default::default()
        })
    }

    /// This record as a request without the sign-in's token carries it:
    /// without the attributes in [`SIGNED_IN_ONLY`].
    fn signed_out(mut self) -> Self {
        self.attributes
            .retain(|kv| !SIGNED_IN_ONLY.contains(&kv.key.as_str()));
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeyValue {
    key: String,
    value: AnyValue,
}

impl KeyValue {
    fn to_proto(&self) -> common::KeyValue {
        common::KeyValue {
            key: self.key.clone(),
            value: Some(self.value.to_proto()),
            ..Default::default()
        }
    }
}

// The variants spell OTLP/JSON's keys: stringValue, intValue, doubleValue,
// arrayValue.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum AnyValue {
    StringValue(String),
    BoolValue(bool),
    IntValue(#[serde(with = "decimal")] i64),
    DoubleValue(f64),
    ArrayValue { values: Vec<AnyValue> },
}

impl AnyValue {
    fn to_proto(&self) -> common::AnyValue {
        let value = match self {
            Self::StringValue(value) => common::any_value::Value::StringValue(value.clone()),
            Self::BoolValue(value) => common::any_value::Value::BoolValue(*value),
            Self::IntValue(value) => common::any_value::Value::IntValue(*value),
            Self::DoubleValue(value) => common::any_value::Value::DoubleValue(*value),
            Self::ArrayValue { values } => {
                common::any_value::Value::ArrayValue(common::ArrayValue {
                    values: values.iter().map(Self::to_proto).collect(),
                })
            }
        };
        common::AnyValue { value: Some(value) }
    }
}

/// OTLP/JSON's 64-bit integers, which it writes as decimal strings.
mod decimal {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

fn text(key: &'static str, value: Option<&str>) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AnyValue::StringValue(value.unwrap_or_default().to_string()),
    }
}

fn strings(key: &'static str, values: &[impl AsRef<str>]) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AnyValue::ArrayValue {
            values: values
                .iter()
                .map(|value| AnyValue::StringValue(value.as_ref().to_string()))
                .collect(),
        },
    }
}

fn int(key: &'static str, value: i64) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AnyValue::IntValue(value),
    }
}

/// A list of integers, each past `i64::MAX` sent as `i64::MAX`.
fn ints(key: &'static str, values: impl Iterator<Item = u64>) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AnyValue::ArrayValue {
            values: values
                .map(|value| AnyValue::IntValue(i64::try_from(value).unwrap_or(i64::MAX)))
                .collect(),
        },
    }
}

/// A double. NaN and the infinities, which JSON cannot hold and no score is,
/// go as 0.
fn double(key: &'static str, value: f64) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: finite(value),
    }
}

fn doubles(key: &'static str, values: &[f64]) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AnyValue::ArrayValue {
            values: values.iter().copied().map(finite).collect(),
        },
    }
}

fn finite(value: f64) -> AnyValue {
    AnyValue::DoubleValue(if value.is_finite() { value } else { 0.0 })
}

fn count(key: &'static str, value: usize) -> KeyValue {
    int(key, i64::try_from(value).unwrap_or(i64::MAX))
}

fn boolean(key: &'static str, value: bool) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: AnyValue::BoolValue(value),
    }
}

/// The bytes `hex` spells, or `None` when it isn't whole hex digit pairs.
fn hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let digit = |byte: u8| char::from(byte).to_digit(16);
    hex.as_bytes()
        .chunks(2)
        .map(|pair| match *pair {
            [high, low] => Some((digit(high)? * 16 + digit(low)?) as u8),
            _ => None,
        })
        .collect()
}

/// The gates an override record names, each `planning` or `implementation`,
/// planning first.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OverriddenGates<'a> {
    /// Gates whose loop in the session had denied an overridden rule at any
    /// point: `actual.gate.denied_types`.
    pub denied: &'a [&'a str],
    /// Gates whose latest check denied an overridden rule, so it was
    /// blocking when overridden: `actual.override.blocking_types`.
    pub blocking: &'a [&'a str],
}

/// Why a human overrode, as an override record names it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OverrideReason<'a> {
    /// The reason code: `actual.override.reason`, sent empty when none was
    /// given.
    pub code: Option<&'a str>,
    /// The typed text, already stripped and cut: `actual.override.reason_text`,
    /// left out when `None`. Only an `other` override passes one.
    pub text: Option<&'a str>,
}

/// How one run of an `actual adr` command ended, which its event records.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdrRun<'a> {
    /// `actual.adr.command.outcome`.
    pub outcome: &'a str,
    /// The exit code the run ends with: `actual.adr.command.exit_code`.
    pub exit_code: i32,
    /// Whether standard input was a terminal:
    /// `actual.adr.command.stdin_is_terminal`.
    pub interactive: bool,
    pub duration: Duration,
}

/// What an `adr check` run found, as its [`ADR_DISCOVERED`] record counts it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CheckCounts {
    /// Decision files checked, unreadable ones included.
    pub files: usize,
    /// Those that failed the save rules.
    pub failed: usize,
    /// Likely duplicates listed.
    pub duplicates: usize,
}

/// What an `adr discover` run found, as its [`ADR_SURVEYED`] record counts
/// it: the files, by what `adr normalize` would do with each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SurveyCounts {
    /// Every file listed, ignored and unreadable ones included.
    pub files: usize,
    /// Docs to convert, for the first time or again.
    pub to_normalize: usize,
    /// Docs whose rule file is missing or older than the doc.
    pub to_reindex: usize,
    /// Docs that look like a decision the repository already has.
    pub to_review: usize,
    /// Synced docs edited since, to save to Actual AI or revert.
    pub to_push: usize,
    /// Whether the run compared synced docs with Actual AI.
    pub compared: bool,
}

/// What an `adr normalize` run did, as its [`ADR_NORMALIZED`] record counts
/// it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NormalizeCounts {
    /// Every file the run reported on.
    pub files: usize,
    /// Docs converted, or that `--dry-run` would convert.
    pub converted: usize,
    /// Rule files written again, or that `--dry-run` would write.
    pub reindexed: usize,
    /// Docs left with questions for a person.
    pub needs_input: usize,
    pub skipped: usize,
    pub unchanged: usize,
    pub dry_run: bool,
    /// Whether `--push` asked for each written doc to be saved to Actual AI.
    pub push: bool,
    /// Docs saved to Actual AI.
    pub pushed: usize,
    /// Docs written here that weren't saved to Actual AI.
    pub push_failed: usize,
}

/// The decision a review command acted on, as its [`ADR_REVIEWED`] record
/// names it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReviewedDecision<'a> {
    /// `local` for a run on the files under `docs/adr/`, signed out, or
    /// `cloud` for one on Actual AI's decisions, signed in.
    pub pathway: &'a str,
    /// The decision's id, once the run found it: [`DECISION_ID`], sent empty
    /// before then.
    pub id: Option<&'a str>,
    /// The state the decision was in before the run changed anything, once
    /// the run found it, sent empty before then.
    pub prior_status: Option<&'a str>,
    /// Whether it is an AI-grouped decision, which takes the group routes.
    pub grouped: bool,
    /// For a grouped decision, the rows its group action covers, else 0.
    pub group_rows: usize,
}

/// The decision an `adr new` or `adr create` run wrote or saved, as its
/// [`ADR_CREATED`] record describes it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CreatedDecision<'a> {
    /// `local` for a signed-out `adr create`, `cloud` for a signed-in one.
    pub target: &'a str,
    /// `flags`, or `file` for `adr create --file`.
    pub source: &'a str,
    /// `accepted` or `draft`: as saved, or as asked for when nothing was.
    pub status: &'a str,
    pub policies: usize,
    /// A cloud save whose scope or publish step after it failed.
    pub partial: bool,
    /// The saved decision's id: [`DECISION_ID`], sent empty signed out and by
    /// a run that saved nothing.
    pub id: Option<&'a str>,
}

/// One model's token totals for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelTokens {
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// A session's token totals per model, as [`SESSION_ENDED`] sends them, and
/// where they came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionUsage {
    pub source: &'static str,
    pub models: Vec<ModelTokens>,
}

/// What the records from one run share: the CLI execution that sends them,
/// when, the trace they belong to, and what started it: the plugin release,
/// the coding agent and how the CLI was installed.
///
/// These are read in the run that records the events, not in the uploader
/// that later sends them, which may send records several runs recorded.
pub(crate) struct Origin {
    action_id: String,
    time_unix_nano: String,
    trace: Option<TraceContext>,
    plugin_version: String,
    agent_host: &'static str,
    install_channel: &'static str,
}

impl Origin {
    /// The origin of a run about to emit: this execution's action id, the
    /// current time, the trace in `TRACEPARENT`, if any, and what started it.
    pub(crate) fn resolve() -> Self {
        let var = |name: &str| std::env::var(name).ok();
        Self {
            action_id: action_id().to_string(),
            time_unix_nano: unix_nanos(SystemTime::now()),
            trace: var("TRACEPARENT").and_then(|value| TraceContext::parse(&value)),
            plugin_version: plugin_version(var(PLUGIN_VERSION_ENV).as_deref()),
            agent_host: agent_host(var),
            install_channel: install_channel(Channel::current()),
        }
    }

    /// The [`SESSION_ENDED`] record: how the session ended, whether its last
    /// completed check blocked, and, when given, its token totals per model.
    pub(crate) fn session_ended(
        &self,
        session_id: &str,
        reason: &str,
        last_check_blocked: bool,
        usage: Option<&SessionUsage>,
    ) -> LogRecord {
        let mut record = self.record(SESSION_ENDED, session_id, None);
        record.attributes.extend([
            text("actual.session.end_reason", Some(reason)),
            boolean("actual.session.last_check_blocked", last_check_blocked),
        ]);
        if let Some(usage) = usage {
            let column =
                |key, value: fn(&ModelTokens) -> u64| ints(key, usage.models.iter().map(value));
            record.attributes.extend([
                text(USAGE_SOURCE, Some(usage.source)),
                strings(
                    USAGE_MODELS,
                    &usage.models.iter().map(|m| &m.model).collect::<Vec<_>>(),
                ),
                column(USAGE_INPUT, |m| m.input),
                column(USAGE_OUTPUT, |m| m.output),
                column(USAGE_CACHE_READ, |m| m.cache_read),
                column(USAGE_CACHE_WRITE, |m| m.cache_write),
            ]);
        }
        record
    }

    /// The [`ADR_DETECTED`] record for one logical ADR entering a session's
    /// context.
    pub(crate) fn context_added(
        &self,
        session_id: &str,
        agent_id: Option<&str>,
        adr_ref: &str,
        adr_ids: &[String],
    ) -> LogRecord {
        let mut record = self.adr_record(ADR_DETECTED, session_id, agent_id, adr_ref, adr_ids);
        record
            .attributes
            .push(text("actual.detection.method", Some("context")));
        record
    }

    /// The [`GATE_EVALUATED`] record for one logical ADR a human overrode:
    /// no agent, since a human ran the command, then the outcome, the gates
    /// whose loop in this session had denied the overridden rules at any
    /// point (`actual.gate.denied_types`, unchanged since 0.11.0), the gates
    /// that were blocking them when they were overridden, how the override
    /// was issued, its reason code, empty when none was given, and its typed
    /// text when it has one to send.
    pub(crate) fn overridden(
        &self,
        session_id: &str,
        adr_ref: &str,
        adr_ids: &[String],
        gates: OverriddenGates<'_>,
        source: &str,
        reason: OverrideReason<'_>,
    ) -> LogRecord {
        let mut record = self.adr_record(GATE_EVALUATED, session_id, None, adr_ref, adr_ids);
        record.attributes.extend([
            text("actual.gate.outcome", Some("overridden")),
            strings("actual.gate.denied_types", gates.denied),
            strings("actual.override.blocking_types", gates.blocking),
            text("actual.override.source", Some(source)),
            text("actual.override.reason", reason.code),
        ]);
        if let Some(reason_text) = reason.text {
            record.attributes.push(text(REASON_TEXT, Some(reason_text)));
        }
        record
    }

    /// The [`ADR_DETECTED`] record for one logical ADR a gate judged rules of,
    /// with that gate, `planning` or `implementation`, as how it was detected,
    /// and the strongest verdict the round gave any of its rules.
    pub(crate) fn used(
        &self,
        session_id: &str,
        agent_id: Option<&str>,
        adr_ref: &str,
        adr_ids: &[String],
        gate: &str,
        verdict: &str,
    ) -> LogRecord {
        let mut record = self.adr_record(ADR_DETECTED, session_id, agent_id, adr_ref, adr_ids);
        record.attributes.extend([
            text("actual.detection.method", Some(gate)),
            text("actual.adr.verdict", Some(verdict)),
        ]);
        record
    }

    /// The [`GATE_EVALUATED`] record for one logical ADR a gate blocked on:
    /// the outcome, then the gate, `planning` or `implementation`.
    pub(crate) fn breached(
        &self,
        session_id: &str,
        agent_id: Option<&str>,
        adr_ref: &str,
        adr_ids: &[String],
        gate: &str,
    ) -> LogRecord {
        let mut record = self.adr_record(GATE_EVALUATED, session_id, agent_id, adr_ref, adr_ids);
        record.attributes.extend([
            text("actual.gate.outcome", Some("breached")),
            text("actual.gate.type", Some(gate)),
        ]);
        record
    }

    /// The [`ACTION_STARTED`] record for a check that began at `started`:
    /// `action_type` names the check, `plan-check` or `impl-check`, and `mode`
    /// says how it ran, `hook` or `direct`.
    pub(crate) fn action_started(
        &self,
        started: SystemTime,
        session_id: &str,
        agent_id: Option<&str>,
        action_type: &str,
        mode: &str,
    ) -> LogRecord {
        let mut record = self.record(ACTION_STARTED, session_id, agent_id);
        record.time_unix_nano = unix_nanos(started);
        record.observed_time_unix_nano = record.time_unix_nano.clone();
        record.attributes.extend([
            text("actual.action.type", Some(action_type)),
            text("actual.action.mode", Some(mode)),
        ]);
        record
    }

    /// The [`ACTION_COMPLETED`] record for the same check: its type and mode,
    /// then its outcome, `allow`, `warn` or `block`, what made a `warn` one,
    /// and how long it took.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn action_completed(
        &self,
        session_id: &str,
        agent_id: Option<&str>,
        action_type: &str,
        mode: &str,
        outcome: &str,
        warn_reasons: &[&str],
        duration: Duration,
    ) -> LogRecord {
        let mut record = self.record(ACTION_COMPLETED, session_id, agent_id);
        record.attributes.extend([
            text("actual.action.type", Some(action_type)),
            text("actual.action.mode", Some(mode)),
            text("actual.action.outcome", Some(outcome)),
            strings("actual.action.warn_reasons", warn_reasons),
            int(
                "actual.action.duration_ms",
                i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
            ),
        ]);
        record
    }

    /// The [`ADR_DISCOVERED`] record for one `adr check` run: what it found,
    /// then how the run ended.
    pub(crate) fn adr_discovered(&self, counts: CheckCounts, run: AdrRun<'_>) -> LogRecord {
        let mut record = self.record(ADR_DISCOVERED, "", None);
        record.attributes.extend([
            count("actual.adr.check.files", counts.files),
            count("actual.adr.check.failed_files", counts.failed),
            count("actual.adr.check.duplicates", counts.duplicates),
        ]);
        record.attributes.extend(adr_run(run));
        record
    }

    /// The [`ADR_REVIEWED`] record for one run of review command `action`:
    /// the command, the decision it acted on, then how the run ended.
    pub(crate) fn adr_reviewed(
        &self,
        action: &str,
        decision: ReviewedDecision<'_>,
        run: AdrRun<'_>,
    ) -> LogRecord {
        let mut record = self.record(ADR_REVIEWED, "", None);
        record.attributes.extend([
            text("actual.adr.review.action", Some(action)),
            text("actual.adr.review.pathway", Some(decision.pathway)),
            text("actual.adr.review.prior_status", decision.prior_status),
            text(DECISION_ID, decision.id),
            boolean("actual.adr.review.grouped", decision.grouped),
            count("actual.adr.review.group_rows", decision.group_rows),
        ]);
        record.attributes.extend(adr_run(run));
        record
    }

    /// The [`ADR_CREATED`] record for one `adr new` or `adr create` run: the
    /// decision it wrote or saved, then how the run ended.
    pub(crate) fn adr_created(&self, decision: CreatedDecision<'_>, run: AdrRun<'_>) -> LogRecord {
        let mut record = self.record(ADR_CREATED, "", None);
        record.attributes.extend([
            text("actual.adr.create.target", Some(decision.target)),
            text("actual.adr.create.source", Some(decision.source)),
            text("actual.adr.create.status", Some(decision.status)),
            count("actual.adr.create.policies", decision.policies),
            boolean("actual.adr.create.partial", decision.partial),
            text(DECISION_ID, decision.id),
        ]);
        record.attributes.extend(adr_run(run));
        record
    }

    /// The [`ADR_SURVEYED`] record for one `adr discover` run: what it found,
    /// then how the run ended.
    pub(crate) fn adr_surveyed(&self, counts: SurveyCounts, run: AdrRun<'_>) -> LogRecord {
        let mut record = self.record(ADR_SURVEYED, "", None);
        record.attributes.extend([
            count("actual.adr.survey.files", counts.files),
            count("actual.adr.survey.to_normalize", counts.to_normalize),
            count("actual.adr.survey.to_reindex", counts.to_reindex),
            count("actual.adr.survey.to_review", counts.to_review),
            count("actual.adr.survey.to_push", counts.to_push),
            boolean("actual.adr.survey.compared", counts.compared),
        ]);
        record.attributes.extend(adr_run(run));
        record
    }

    /// The [`ADR_NORMALIZED`] record for one `adr normalize` run: what it did
    /// with the files, then how the run ended.
    pub(crate) fn adr_normalized(&self, counts: NormalizeCounts, run: AdrRun<'_>) -> LogRecord {
        let mut record = self.record(ADR_NORMALIZED, "", None);
        record.attributes.extend([
            count("actual.adr.normalize.files", counts.files),
            count("actual.adr.normalize.converted", counts.converted),
            count("actual.adr.normalize.reindexed", counts.reindexed),
            count("actual.adr.normalize.needs_input", counts.needs_input),
            count("actual.adr.normalize.skipped", counts.skipped),
            count("actual.adr.normalize.unchanged", counts.unchanged),
            boolean("actual.adr.normalize.dry_run", counts.dry_run),
            boolean("actual.adr.normalize.push", counts.push),
            count("actual.adr.normalize.pushed", counts.pushed),
            count("actual.adr.normalize.push_failed", counts.push_failed),
        ]);
        record.attributes.extend(adr_run(run));
        record
    }

    /// The [`ADR_REPORTED`] record for one ADR an agent named in its answer
    /// to the Stop hook's question. `report.adr` is `None` for a name that
    /// matched no ADR in the session, sent with an empty ref and no ids.
    pub(crate) fn reported(&self, session_id: &str, report: &AdrReport<'_>) -> LogRecord {
        let (adr_ref, adr_ids) = report.adr.unwrap_or_default();
        let mut record = self.adr_record(ADR_REPORTED, session_id, None, adr_ref, adr_ids);
        record.attributes.extend([
            int(
                "actual.turn.index",
                i64::try_from(report.turn).unwrap_or(i64::MAX),
            ),
            text(
                "actual.report.check_action_id",
                Some(report.check_action_id),
            ),
            text("actual.report.evidence", Some(report.evidence)),
            text("actual.report.evidence_reason", report.reason),
            text("actual.report.anchor", Some(report.anchor)),
        ]);
        if let Some(path) = report.file_path {
            record.attributes.push(text(REPORT_FILE_PATH, Some(path)));
        }
        record
    }

    /// The [`FILTER_EVALUATED`] record for one selection by `selector`,
    /// `context` for the brief or the gate's `planning` or `implementation`:
    /// the floor it applied, the index it searched, its drops by reason, and
    /// the logical ADRs it kept with their scores, in rank order. Counts are
    /// in rule files, so `kept_count` can exceed the ADRs named.
    pub(crate) fn filter_evaluated(
        &self,
        session_id: &str,
        agent_id: Option<&str>,
        selector: &str,
        tally: &FilterTally,
    ) -> LogRecord {
        let (refs, scores): (Vec<&str>, Vec<f64>) = tally.kept_adrs().into_iter().unzip();
        let mut record = self.record(FILTER_EVALUATED, session_id, agent_id);
        record.attributes.extend([
            text("actual.filter.selector", Some(selector)),
            double("actual.filter.min_score", tally.min_score),
            count("actual.filter.index_size", tally.index_size),
            count("actual.filter.dropped.inactive", tally.inactive),
            count("actual.filter.dropped.excluded_path", tally.excluded_path),
            count("actual.filter.dropped.no_match", tally.no_match),
            count("actual.filter.dropped.below_floor", tally.below_floor),
            count("actual.filter.dropped.capped", tally.capped),
            count("actual.filter.dropped.unrelated", tally.unrelated),
            count("actual.filter.dropped.session", tally.session),
            count("actual.filter.dropped.window", tally.window),
            count("actual.filter.dropped.brief_cap", tally.brief_cap),
            count("actual.filter.kept_count", tally.kept.len()),
            strings("actual.filter.kept_refs", &refs),
            doubles("actual.filter.kept_scores", &scores),
        ]);
        record
    }

    /// The [`GATE_RESOLVED`] record for one logical ADR's ended block.
    pub(crate) fn resolved(
        &self,
        session_id: &str,
        agent_id: Option<&str>,
        resolved: &GateResolution<'_>,
    ) -> LogRecord {
        let mut record = self.adr_record(
            GATE_RESOLVED,
            session_id,
            agent_id,
            resolved.adr_ref,
            resolved.adr_ids,
        );
        record.attributes.extend([
            text("actual.gate.type", Some(resolved.gate)),
            text("actual.gate.mechanism", Some(resolved.mechanism)),
            text("actual.gate.resolution", Some(resolved.resolution)),
            int("actual.gate.rounds", i64::from(resolved.rounds)),
            int("actual.gate.denials", i64::from(resolved.denials)),
            text(
                "actual.gate.block_action_id",
                Some(resolved.block_action_id),
            ),
        ]);
        record
    }

    /// A record carrying the attributes every event shares, each present on
    /// every record and an empty string when unknown: its own event id, which
    /// `log.record.uid` repeats, the schema version, and the action, session
    /// and subagent it belongs to.
    fn record(&self, event_name: &str, session_id: &str, agent_id: Option<&str>) -> LogRecord {
        let event_id = uuid::Uuid::now_v7().to_string();
        LogRecord {
            time_unix_nano: self.time_unix_nano.clone(),
            observed_time_unix_nano: self.time_unix_nano.clone(),
            severity_number: SEVERITY_INFO,
            event_name: event_name.to_string(),
            attributes: vec![
                text("log.record.uid", Some(&event_id)),
                text("actual.event.id", Some(&event_id)),
                int("actual.event.schema_version", SCHEMA_VERSION),
                text("actual.action.id", Some(&self.action_id)),
                text("actual.session.id", Some(session_id)),
                text("actual.agent.id", agent_id),
                text("actual.plugin.version", Some(&self.plugin_version)),
                text("actual.agent.host", Some(self.agent_host)),
                text("actual.install.channel", Some(self.install_channel)),
            ],
            trace_id: self.trace.as_ref().map(|t| t.trace_id.clone()),
            span_id: self.trace.as_ref().map(|t| t.span_id.clone()),
            flags: self.trace.as_ref().map(|t| t.flags),
        }
    }

    /// [`Self::record`] for an ADR event, followed by `adr_ref` naming the
    /// logical ADR and the `adr_id` of each of its files.
    fn adr_record(
        &self,
        event_name: &str,
        session_id: &str,
        agent_id: Option<&str>,
        adr_ref: &str,
        adr_ids: &[String],
    ) -> LogRecord {
        let mut record = self.record(event_name, session_id, agent_id);
        record.attributes.extend([
            text("actual.adr.ref", Some(adr_ref)),
            strings("actual.adr.ids", adr_ids),
        ]);
        record
    }
}

/// The attributes every `actual adr` event ends with.
fn adr_run(run: AdrRun<'_>) -> [KeyValue; 4] {
    [
        text("actual.adr.command.outcome", Some(run.outcome)),
        int("actual.adr.command.exit_code", i64::from(run.exit_code)),
        boolean("actual.adr.command.stdin_is_terminal", run.interactive),
        int(
            "actual.adr.command.duration_ms",
            i64::try_from(run.duration.as_millis()).unwrap_or(i64::MAX),
        ),
    ]
}

/// One ADR an agent reported using, as an [`ADR_REPORTED`] record names it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AdrReport<'a> {
    /// The logical ADR's ref and the `adr_id` of each of its files.
    pub adr: Option<(&'a str, &'a [String])>,
    /// The session's turn the question was asked in: `actual.turn.index`.
    pub turn: u64,
    /// The `actual.action.id` of the `impl-check` run that asked.
    pub check_action_id: &'a str,
    /// `verified` or `unverified`. Verified means the ADR was listed and the
    /// line is one the turn changed or planned, not that the ADR shaped it.
    pub evidence: &'a str,
    /// Why a claim is unverified, sent empty when it is verified.
    pub reason: Option<&'a str>,
    /// `diff` or `plan`.
    pub anchor: &'a str,
    /// The file a verified diff claim names, sent only signed in.
    pub file_path: Option<&'a str>,
}

/// One logical ADR's ended block, as a [`GATE_RESOLVED`] record names it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GateResolution<'a> {
    pub adr_ref: &'a str,
    pub adr_ids: &'a [String],
    /// `planning` or `implementation`.
    pub gate: &'a str,
    /// How the gate blocked: `plan_deny` or `stop_block`.
    pub mechanism: &'a str,
    /// `fixed`, `overridden`, `round_limit`, `not_rechecked` or `still_open`.
    pub resolution: &'a str,
    /// Judged rounds from the block's first deny to its outcome, inclusive.
    pub rounds: u32,
    /// Denials the ADR's rules took while it was blocked.
    pub denials: u32,
    /// The `actual.action.id` of the round that opened the block.
    pub block_action_id: &'a str,
}

/// `actual.plugin.version`: the release the plugin's hooks report in
/// `ACTUAL_PLUGIN_VERSION` for every `actual` they start, as
/// `major.minor.patch`. Empty when the run wasn't started by a hook that sets
/// it, or when the value isn't a version, so no free text is ever sent.
fn plugin_version(value: Option<&str>) -> String {
    value
        .and_then(|value| semver::Version::parse(value).ok())
        .map(|v| format!("{}.{}.{}", v.major, v.minor, v.patch))
        .unwrap_or_default()
}

/// `actual.agent.host`: the coding agent this run was started under, from the
/// variables the agents set on what they start, checked in this order:
/// `codex` for the plugin's Codex hooks (`ACTUAL_HOOK_HOST=codex`),
/// `claude-code` for Claude Code's hooks and shell, `codex` for Codex's
/// shell, `cursor` for Cursor's agent, and `other` for anything else: a
/// terminal, CI, or an agent that sets none of them. A run nested in two
/// agents reports the first one this order finds.
fn agent_host(var: impl Fn(&str) -> Option<String>) -> &'static str {
    let set = |names: &[&str]| names.iter().any(|name| var(name).is_some());
    if var(HOOK_HOST_ENV).as_deref() == Some("codex") {
        "codex"
    } else if set(&CLAUDE_CODE_MARKERS) {
        "claude-code"
    } else if set(&CODEX_SHELL_MARKERS) {
        "codex"
    } else if set(&["CURSOR_AGENT"]) {
        "cursor"
    } else {
        "other"
    }
}

/// `actual.install.channel`: how the running binary was installed, in the
/// words `actual version --json` uses for its `channel`.
fn install_channel(channel: Channel) -> &'static str {
    match channel {
        Channel::Homebrew => "homebrew",
        Channel::Npm => "npm",
        Channel::Bun => "bun",
        Channel::Pnpm => "pnpm",
        Channel::Other => "other",
    }
}

/// This execution's `actual.action.id`, the one its records carry.
pub(crate) fn current_action_id() -> &'static str {
    action_id()
}

/// This execution's `actual.action.id`: a UUIDv7 made the first time a record
/// asks, and shared by every record the process builds after that.
fn action_id() -> &'static str {
    static ACTION_ID: OnceLock<String> = OnceLock::new();
    ACTION_ID.get_or_init(|| uuid::Uuid::now_v7().to_string())
}

fn unix_nanos(time: SystemTime) -> String {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_string()
}

/// The W3C trace context a record links to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TraceContext {
    trace_id: String,
    span_id: String,
    flags: u32,
}

impl TraceContext {
    /// Parse a W3C `traceparent` value. A malformed one is `None`, ignored
    /// whole rather than half-used. Fields past the flags are allowed only
    /// for a version after `00`, as the recommendation asks.
    fn parse(value: &str) -> Option<Self> {
        let fields: Vec<&str> = value.trim().split('-').collect();
        let [version, trace_id, span_id, flags, rest @ ..] = fields.as_slice() else {
            return None;
        };
        let valid = is_lower_hex(version, 2)
            && *version != "ff"
            && (rest.is_empty() || *version != "00")
            && is_lower_hex(trace_id, 32)
            && !is_all_zero(trace_id)
            && is_lower_hex(span_id, 16)
            && !is_all_zero(span_id)
            && is_lower_hex(flags, 2);
        valid.then(|| Self {
            trace_id: trace_id.to_string(),
            span_id: span_id.to_string(),
            flags: u32::from_str_radix(flags, 16).unwrap_or_default(),
        })
    }
}

fn is_lower_hex(field: &str, len: usize) -> bool {
    field.len() == len
        && field
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_all_zero(field: &str) -> bool {
    field.bytes().all(|b| b == b'0')
}

/// One line of the spool: a record, and the [`sign_in::stamp`] of the sign-in
/// it was recorded under when it was bound for Actual's API. The stamp is the
/// uploader's own bookkeeping, so neither the file sink nor the endpoint gets
/// it, and a line without one reads as recorded signed out.
#[derive(Serialize, Deserialize)]
struct Spooled<R> {
    #[serde(flatten)]
    record: R,
    #[serde(
        rename = "actualSignIn",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    sign_in: Option<String>,
}

/// Append `records` to the OTLP spool for the uploader, best-effort: records
/// the spool turns away are logged at debug and dropped. Records bound for
/// Actual's API in `outputs` are stamped with the current sign-in, if any.
/// Without a stamp no request will carry the token, so [`REASON_TEXT`] isn't
/// spooled either.
pub(crate) fn spool(outputs: &Outputs, records: &[LogRecord]) {
    let lines = spool_lines(outputs, records);
    if let Err(e) = OTLP_LOGS.append_lines(&lines) {
        tracing::debug!("otlp logs: {} records not spooled: {e}", lines.len());
    }
}

/// Log `records` in debug mode as telemetry kept them back, each in the form
/// [`spool`] would have queued it for `outputs`.
pub(crate) fn hold_back(outputs: &Outputs, records: &[LogRecord]) {
    if debug::enabled() {
        debug::held_back(
            Stream::Otlp,
            &spool_lines(outputs, records),
            debug::Reason::TelemetryOff,
        );
    }
}

/// The spool lines for `records` bound for `outputs`.
fn spool_lines(outputs: &Outputs, records: &[LogRecord]) -> Vec<String> {
    let sign_in = sign_in::recording_stamp(outputs.endpoint.as_deref());
    records
        .iter()
        .filter_map(|record| {
            let record = match sign_in {
                Some(_) => Cow::Borrowed(record),
                None => Cow::Owned(record.clone().signed_out()),
            };
            serde_json::to_string(&Spooled {
                record,
                sign_in: sign_in.clone(),
            })
            .ok()
        })
        .collect()
}

/// The records spooled `lines` hold, with their stamps. A line is dropped when
/// it isn't a record, or when its time or ids won't encode.
fn records(lines: &[String]) -> Vec<Spooled<LogRecord>> {
    lines.iter().filter_map(|line| decode(line)).collect()
}

/// The spooled `lines` [`records`] drops.
fn unreadable(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter(|line| decode(line).is_none())
        .cloned()
        .collect()
}

/// The record a spool line holds, when it is one that will encode.
fn decode(line: &str) -> Option<Spooled<LogRecord>> {
    serde_json::from_str::<Spooled<LogRecord>>(line)
        .ok()
        .filter(|spooled| spooled.record.to_proto().is_some())
}

/// The requests `spooled` goes out in: the records `sign_in` covers, flagged
/// to carry its token, then the rest, [`LogRecord::signed_out`]. An empty one
/// is left out, so a batch sent signed out is one request, as it always was.
fn requests(
    spooled: Vec<Spooled<LogRecord>>,
    sign_in: Option<&SignIn>,
) -> Vec<(Vec<LogRecord>, bool)> {
    let (covered, rest): (Vec<_>, Vec<_>) = spooled.into_iter().partition(|spooled| {
        sign_in.is_some_and(|sign_in| sign_in.covers(spooled.sign_in.as_deref()))
    });
    let covered: Vec<LogRecord> = covered.into_iter().map(|s| s.record).collect();
    let rest: Vec<LogRecord> = rest.into_iter().map(|s| s.record.signed_out()).collect();
    [(covered, true), (rest, false)]
        .into_iter()
        .filter(|(group, _)| !group.is_empty())
        .collect()
}

/// What every request says about its sender: this CLI, as the service and as
/// the SDK.
fn resource_attributes() -> Vec<KeyValue> {
    vec![
        text("service.name", Some(NAME)),
        text("service.version", Some(VERSION)),
        text("deployment.environment.name", Some(ENVIRONMENT)),
        text("actual.surface", Some(SURFACE)),
        text("telemetry.sdk.name", Some(NAME)),
        text("telemetry.sdk.language", Some("rust")),
        text("telemetry.sdk.version", Some(VERSION)),
    ]
}

/// `records` as one `ExportLogsServiceRequest` in OTLP/JSON, the line the
/// file sink appends.
fn json_request(records: &[LogRecord]) -> String {
    json_request_value(records).to_string()
}

/// [`json_request`], before it is written out.
fn json_request_value(records: &[LogRecord]) -> serde_json::Value {
    serde_json::json!({
        "resourceLogs": [{
            "resource": {"attributes": resource_attributes()},
            "scopeLogs": [{
                "scope": {"name": NAME, "version": VERSION},
                "logRecords": records,
            }],
        }],
    })
}

/// `records` as one `ExportLogsServiceRequest` built from the official
/// messages, in the binary protobuf encoding the endpoint receives.
fn protobuf_request(records: &[LogRecord]) -> Vec<u8> {
    collector::ExportLogsServiceRequest {
        resource_logs: vec![logs::ResourceLogs {
            resource: Some(resource::Resource {
                attributes: resource_attributes()
                    .iter()
                    .map(KeyValue::to_proto)
                    .collect(),
                ..Default::default()
            }),
            scope_logs: vec![logs::ScopeLogs {
                scope: Some(common::InstrumentationScope {
                    name: NAME.to_string(),
                    version: VERSION.to_string(),
                    ..Default::default()
                }),
                log_records: records.iter().filter_map(LogRecord::to_proto).collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

/// Send what the OTLP spool holds, a request at a time, for up to
/// [`SEND_BUDGET`] in all, then return.
///
/// Each request's records are taken out of the spool before it is sent, so
/// they are gone whatever the outcome. A request gets what is left of the
/// budget. The upload ends when the budget runs out or a request is dropped,
/// since a dropped request means the time left can't hold another try. The
/// records it hadn't taken stay in the spool for the next one, and the rest of
/// the batch it had taken is dropped with it. The
/// request is appended to the file sink as OTLP/JSON when one is set and
/// POSTed as protobuf when an endpoint is. A batch with no record left in it
/// sends nothing, since a sender should not send an empty envelope. An
/// opted-out run, or one with no usable output, leaves the spool alone.
///
/// Bound for Actual's API, a batch is split by sign-in: the records recorded
/// under the current one go with its token, the rest go signed out in a
/// request of their own. Actual answering 401 to a signed request sends it
/// once more without the token, and the rest of the upload goes signed out.
pub(crate) async fn flush(config: &Config) {
    flush_within(config, SEND_BUDGET).await;
}

/// [`flush`] with `budget` in place of [`SEND_BUDGET`], so a test can scale
/// it down.
async fn flush_within(config: &Config, budget: Duration) {
    let deadline = Instant::now() + budget;
    let Some(outputs) = Outputs::resolve(config) else {
        return;
    };
    if OTLP_LOGS.is_empty() {
        return;
    }
    let client = outputs.endpoint.as_deref().and_then(client_for);
    let mut sign_in = match (&client, outputs.endpoint.as_deref()) {
        (Some(_), Some(endpoint)) => sign_in::for_upload(endpoint, deadline).await,
        _ => None,
    };
    while Instant::now() < deadline {
        let lines = OTLP_LOGS.take(MAX_RECORDS_PER_REQUEST);
        if lines.is_empty() {
            return;
        }
        if debug::enabled() {
            debug::spooled(Stream::Otlp, &unreadable(&lines), false);
        }
        let mut pending = requests(records(&lines), sign_in.as_ref()).into_iter();
        while let Some((records, signed)) = pending.next() {
            let filed = outputs.file.as_ref().is_some_and(|file| {
                let line = format!("{}\n", json_request(&records));
                crate::config::paths::append_secure(file, line.as_bytes()).is_ok()
            });
            let (Some(client), Some(endpoint)) = (&client, &outputs.endpoint) else {
                log_request(&records, false, None, filed, &outputs);
                continue;
            };
            let body = protobuf_request(&records);
            let token = sign_in.as_ref().filter(|_| signed).map(SignIn::token);
            let left = deadline.saturating_duration_since(Instant::now());
            let mut sent = post(client, endpoint, body, token, left, tokio::time::sleep).await;
            log_request(&records, token.is_some(), Some(sent), filed, &outputs);
            if token.is_some() && sent == Sent::Rejected(401) {
                sign_in = None;
                let unsigned: Vec<LogRecord> =
                    records.iter().cloned().map(LogRecord::signed_out).collect();
                let body = protobuf_request(&unsigned);
                let left = deadline.saturating_duration_since(Instant::now());
                sent = post(client, endpoint, body, None, left, tokio::time::sleep).await;
                log_request(&unsigned, false, Some(sent), filed, &outputs);
            }
            tracing::debug!("otlp logs: {} records: {sent:?}", records.len());
            if sent == Sent::Dropped {
                for (records, signed) in pending {
                    log_request(&records, signed, Some(Sent::Dropped), false, &outputs);
                }
                return;
            }
        }
    }
}

/// Log one request in debug mode, in its OTLP/JSON form: `sent` when the
/// endpoint accepted it, `refused` with the status it gave, `dropped` when it
/// got no answer in time or was never tried. With no `sent`, the request went
/// nowhere over the network: `sent` to the file sink when `filed` says it was
/// written there, else `dropped`, since nobody got it.
fn log_request(
    records: &[LogRecord],
    signed: bool,
    sent: Option<Sent>,
    filed: bool,
    outputs: &Outputs,
) {
    if !debug::enabled() {
        return;
    }
    let event = json_request_value(records);
    let endpoint = outputs.endpoint.clone();
    let file = outputs
        .file
        .as_ref()
        .map(|file| format!("file:{}", file.display()));
    let (entry, to) = match sent {
        Some(Sent::Accepted) => (Entry::new(Stream::Otlp, Stage::Sent), endpoint),
        Some(Sent::Rejected(status)) => (
            Entry::new(Stream::Otlp, Stage::Refused).status(status),
            endpoint,
        ),
        Some(Sent::Dropped) => (Entry::new(Stream::Otlp, Stage::Dropped), endpoint),
        None if filed => (Entry::new(Stream::Otlp, Stage::Sent), file),
        None => (Entry::new(Stream::Otlp, Stage::Dropped), endpoint.or(file)),
    };
    let entry = to.into_iter().fold(entry, |entry, to| entry.to(to));
    debug::record(entry.signed_in(signed).bearer(signed).event(event));
}

/// A client with the API client's User-Agent that refuses plain HTTP unless
/// `endpoint` is loopback, and follows no redirect: the relaxed check covers
/// `endpoint` alone, so a 3xx is the final answer and the body goes nowhere
/// else.
fn client_for(endpoint: &str) -> Option<reqwest::Client> {
    client_builder(endpoint).build().ok()
}

fn client_builder(endpoint: &str) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(crate::api::client::USER_AGENT_VALUE)
        .https_only(!crate::net::is_loopback_http_url(endpoint))
        .redirect(reqwest::redirect::Policy::none())
}

/// How one request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sent {
    /// Any 2xx, partial success included.
    Accepted,
    /// A status OTLP says not to retry.
    Rejected(u16),
    /// The budget ran out first.
    Dropped,
}

/// POST `body` to `endpoint`, with `token` as its bearer when one is given,
/// retrying what OTLP/HTTP says to retry for no longer than `budget`.
///
/// 429, 502, 503 and 504, and a connection refused or dropped before an
/// answer, are retried after [`retry_delay`]. Every other status is final, as
/// is a 2xx carrying a partial success and a request that cannot be built. `sleep` does the waiting, so a test can
/// record the waits instead of sitting through them; the budget counts each
/// wait whether or not it was slept.
pub(crate) async fn post<S, F>(
    client: &reqwest::Client,
    endpoint: &str,
    body: Vec<u8>,
    token: Option<&str>,
    budget: Duration,
    mut sleep: S,
) -> Sent
where
    S: FnMut(Duration) -> F,
    F: Future<Output = ()>,
{
    let mut spent = Duration::ZERO;
    let mut retries = 0;
    loop {
        let started = Instant::now();
        let request = client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/x-protobuf")
            .timeout(budget.saturating_sub(spent))
            .body(body.clone());
        let request = match token {
            Some(token) => request.bearer_auth(token),
            None => request,
        };
        let response = request.send().await;
        spent += started.elapsed();
        let retry_after = match response {
            Ok(response) if response.status().is_success() => return Sent::Accepted,
            Ok(response) if is_retryable(response.status()) => {
                crate::runner::http_retry::parse_retry_after_delay(
                    response.headers(),
                    SystemTime::now(),
                )
            }
            Ok(response) => return Sent::Rejected(response.status().as_u16()),
            Err(error) if error.is_timeout() || error.is_builder() => return Sent::Dropped,
            Err(_) => None,
        };
        retries += 1;
        let Some(wait) = retry_delay(retries, retry_after, budget.saturating_sub(spent), jitter())
        else {
            return Sent::Dropped;
        };
        spent += wait;
        sleep(wait).await;
    }
}

fn is_retryable(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

/// The wait before retry number `retry`, counting from 1: exponential backoff
/// from [`BACKOFF_BASE`], jittered to a point between half and all of the
/// nominal wait, or the server's `Retry-After` when that is longer. `None`
/// when the wait would leave no time to try again.
fn retry_delay(
    retry: u32,
    retry_after: Option<Duration>,
    remaining: Duration,
    jitter: f64,
) -> Option<Duration> {
    let backoff = BACKOFF_BASE
        .saturating_mul(1 << retry.saturating_sub(1).min(16))
        .mul_f64(0.5 + jitter / 2.0);
    let wait = retry_after.unwrap_or_default().max(backoff);
    (wait < remaining).then_some(wait)
}

/// A uniform draw from [0, 1), from the low 53 bits of a v4 UUID: random bits
/// from the OS RNG `uuid` already uses, clear of the version and variant bits.
fn jitter() -> f64 {
    let bits = uuid::Uuid::new_v4().as_u128() & ((1 << 53) - 1);
    bits as f64 / (1u64 << 53) as f64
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
    use serde_json::Value;
    use tempfile::tempdir;

    /// Every env var these tests read, cleared so the machine's own shell
    /// cannot leak into a test.
    fn clear_env() -> Vec<EnvGuard> {
        [
            ENDPOINT_ENV,
            FILE_ENV,
            "ACTUAL_API_URL",
            "ACTUAL_NO_TELEMETRY",
            "TRACEPARENT",
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            debug::ENV,
            debug::ID_ENV,
            PLUGIN_VERSION_ENV,
            HOOK_HOST_ENV,
            "CURSOR_AGENT",
        ]
        .into_iter()
        .chain(CLAUDE_CODE_MARKERS)
        .chain(CODEX_SHELL_MARKERS)
        .map(EnvGuard::remove)
        .collect()
    }

    fn config(endpoint: Option<&str>, file: Option<&str>) -> Config {
        Config {
            telemetry: Some(TelemetryConfig {
                otlp_logs_endpoint: endpoint.map(str::to_string),
                otlp_file: file.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn origin(trace: Option<TraceContext>) -> Origin {
        Origin {
            action_id: "action-1".to_string(),
            time_unix_nano: "1792446915838119000".to_string(),
            trace,
            plugin_version: "3.5.0".to_string(),
            agent_host: "claude-code",
            install_channel: "npm",
        }
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn record_json(record: &LogRecord) -> Value {
        serde_json::to_value(record).unwrap()
    }

    /// The record's attributes as `key -> value`, in order.
    fn attributes(record: &Value) -> Vec<(String, Value)> {
        record["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kv| (kv["key"].as_str().unwrap().to_string(), kv["value"].clone()))
            .collect()
    }

    /// Outputs with no endpoint, which spool records with no sign-in stamp.
    fn no_outputs() -> Outputs {
        Outputs {
            endpoint: None,
            file: None,
        }
    }

    fn lines(records: &[LogRecord]) -> Vec<String> {
        records
            .iter()
            .map(|record| serde_json::to_string(record).unwrap())
            .collect()
    }

    // ── settings ────────────────────────────────────────────────────────

    /// A unit-test build applies no default, so with nothing set there is no
    /// output, and no test here reaches Actual's API by leaving one unset.
    #[test]
    fn test_nothing_set_resolves_to_no_outputs_in_a_test_build() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        assert_eq!(Outputs::resolve(&Config::default()), None);
        assert_eq!(Outputs::resolve(&config(None, None)), None);
        assert_eq!(Outputs::resolve(&config(Some(""), Some(""))), None);
    }

    /// The endpoint `config` resolves to with the default on, as in a
    /// release build.
    fn endpoint_by_default(config: &Config) -> Option<String> {
        Outputs::resolve_with(config, true).and_then(|outputs| outputs.endpoint)
    }

    /// With the default on, an endpoint set nowhere, or set empty, is
    /// `/v1/logs` on the configured `api_url`, and a file sink still gets its
    /// copy.
    #[test]
    fn test_an_unset_endpoint_defaults_to_the_api_url() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let built_in = format!("{}/v1/logs", crate::api::DEFAULT_API_URL);
        for unset in [
            Config::default(),
            config(None, None),
            config(Some(""), None),
        ] {
            assert_eq!(endpoint_by_default(&unset), Some(built_in.clone()));
        }

        let _empty = EnvGuard::set(ENDPOINT_ENV, "");
        let mut moved = config(None, Some("/tmp/otlp.jsonl"));
        moved.api_url = Some("https://api.example.com/".to_string());
        assert_eq!(
            Outputs::resolve_with(&moved, true),
            Some(Outputs {
                endpoint: Some("https://api.example.com/v1/logs".to_string()),
                file: Some(PathBuf::from("/tmp/otlp.jsonl")),
            })
        );
        moved.api_url = None;
        assert_eq!(endpoint_by_default(&moved), Some(built_in));
    }

    /// A set endpoint, from config or env, wins over the default.
    #[test]
    fn test_a_set_endpoint_wins_over_the_default() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let configured = config(Some("https://collector.example.com/v1/logs"), None);
        assert_eq!(
            endpoint_by_default(&configured).as_deref(),
            Some("https://collector.example.com/v1/logs")
        );
        let _endpoint = EnvGuard::set(ENDPOINT_ENV, "http://127.0.0.1:4318/v1/logs");
        assert_eq!(
            endpoint_by_default(&configured).as_deref(),
            Some("http://127.0.0.1:4318/v1/logs")
        );
    }

    /// An endpoint set to something the rules refuse sends nothing rather
    /// than falling back to Actual's API, and so does an `api_url` the same
    /// rules refuse.
    #[test]
    fn test_a_refused_endpoint_or_api_url_never_falls_back_to_the_default() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut plain = config(None, None);
        plain.api_url = Some("http://api.example.com".to_string());
        assert_eq!(Outputs::resolve_with(&plain, true), None);
        plain.api_url = Some("http://127.0.0.1:8080".to_string());
        assert_eq!(
            endpoint_by_default(&plain).as_deref(),
            Some("http://127.0.0.1:8080/v1/logs")
        );

        let refused = config(Some("http://collector.example.com/v1/logs"), None);
        assert_eq!(Outputs::resolve_with(&refused, true), None);
        let _endpoint = EnvGuard::set(ENDPOINT_ENV, "http://collector.example.com/v1/logs");
        assert_eq!(Outputs::resolve_with(&config(None, None), true), None);
    }

    #[test]
    fn test_configured_outputs_resolve() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let outputs = Outputs::resolve(&config(
            Some("https://collector.example.com/v1/logs"),
            Some("/tmp/otlp.jsonl"),
        ))
        .unwrap();
        assert_eq!(
            outputs.endpoint.as_deref(),
            Some("https://collector.example.com/v1/logs")
        );
        assert_eq!(outputs.file, Some(PathBuf::from("/tmp/otlp.jsonl")));
    }

    /// The env overrides win over config, and an empty one counts as unset.
    #[test]
    fn test_env_overrides_win_and_empty_ones_fall_back() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let configured = config(Some("https://configured.example.com/v1/logs"), None);

        let _endpoint = EnvGuard::set(ENDPOINT_ENV, "http://127.0.0.1:4318/v1/logs");
        let _file = EnvGuard::set(FILE_ENV, "/tmp/from-env.jsonl");
        let outputs = Outputs::resolve(&configured).unwrap();
        assert_eq!(
            outputs.endpoint.as_deref(),
            Some("http://127.0.0.1:4318/v1/logs")
        );
        assert_eq!(outputs.file, Some(PathBuf::from("/tmp/from-env.jsonl")));

        let _endpoint = EnvGuard::set(ENDPOINT_ENV, "");
        let _file = EnvGuard::set(FILE_ENV, "");
        let outputs = Outputs::resolve(&configured).unwrap();
        assert_eq!(
            outputs.endpoint.as_deref(),
            Some("https://configured.example.com/v1/logs")
        );
        assert_eq!(outputs.file, None);
    }

    /// A value that `config set` would refuse, reaching the run through a
    /// hand-edited config or an env var, sends nothing to that output.
    #[test]
    fn test_invalid_values_count_as_unset() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        assert_eq!(
            Outputs::resolve(&config(
                Some("http://collector.example.com/v1/logs"),
                Some("relative.jsonl")
            )),
            None
        );
        let outputs = Outputs::resolve(&config(
            Some("http://collector.example.com/v1/logs"),
            Some("/tmp/otlp.jsonl"),
        ))
        .unwrap();
        assert_eq!(outputs.endpoint, None);
        assert_eq!(outputs.file, Some(PathBuf::from("/tmp/otlp.jsonl")));
    }

    /// Each runtime opt-out stops a set endpoint and the default alike.
    #[test]
    fn test_every_opt_out_resolves_to_no_outputs() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        for endpoint in [Some("https://c.example.com/v1/logs"), None] {
            let mut opted_out = config(endpoint, None);
            opted_out.telemetry.as_mut().unwrap().enabled = Some(false);
            assert_eq!(Outputs::resolve_with(&opted_out, true), None);
        }

        let _no = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");
        for endpoint in [Some("https://c.example.com/v1/logs"), None] {
            assert_eq!(Outputs::resolve_with(&config(endpoint, None), true), None);
        }
        assert_eq!(Outputs::resolve_with(&Config::default(), true), None);
    }

    /// The standard exporter variables configure other tools, never this one.
    #[test]
    fn test_otel_exporter_variables_are_ignored() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let _a = EnvGuard::set("OTEL_EXPORTER_OTLP_ENDPOINT", "https://other.example.com");
        let _b = EnvGuard::set(
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            "https://other.example.com/v1/logs",
        );
        assert_eq!(Outputs::resolve(&Config::default()), None);
        assert_eq!(
            endpoint_by_default(&Config::default()),
            Some(format!("{}/v1/logs", crate::api::DEFAULT_API_URL))
        );
    }

    // ── the record ──────────────────────────────────────────────────────

    #[test]
    fn test_context_added_is_an_info_event_with_no_body() {
        let record = record_json(&origin(None).context_added(
            "session-1",
            None,
            "grp-1",
            &ids(&["adr-1", "adr-2"]),
        ));

        assert_eq!(record["eventName"], ADR_DETECTED);
        assert_eq!(record["severityNumber"], 9);
        assert_eq!(record["timeUnixNano"], "1792446915838119000");
        assert_eq!(record["observedTimeUnixNano"], record["timeUnixNano"]);
        for absent in ["body", "severityText", "traceId", "spanId", "flags"] {
            assert!(record.get(absent).is_none(), "{absent} must be absent");
        }
    }

    #[test]
    fn test_context_added_carries_every_attribute_in_order() {
        let record = record_json(&origin(None).context_added(
            "session-1",
            Some("agent-7"),
            "grp-1",
            &ids(&["adr-1", "adr-2"]),
        ));
        let attributes = attributes(&record);

        let keys: Vec<&str> = attributes.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "log.record.uid",
                "actual.event.id",
                "actual.event.schema_version",
                "actual.action.id",
                "actual.session.id",
                "actual.agent.id",
                "actual.plugin.version",
                "actual.agent.host",
                "actual.install.channel",
                "actual.adr.ref",
                "actual.adr.ids",
                "actual.detection.method",
            ]
        );
        let value = |key: &str| {
            attributes
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let event_id = value("actual.event.id")["stringValue"].clone();
        let event_id = uuid::Uuid::parse_str(event_id.as_str().unwrap()).unwrap();
        assert_eq!(event_id.get_version_num(), 7);
        assert_eq!(value("log.record.uid"), value("actual.event.id"));
        assert_eq!(
            value("actual.event.schema_version"),
            serde_json::json!({"intValue": "15"})
        );
        assert_eq!(value("actual.action.id")["stringValue"], "action-1");
        assert_eq!(value("actual.session.id")["stringValue"], "session-1");
        assert_eq!(value("actual.agent.id")["stringValue"], "agent-7");
        assert_eq!(value("actual.plugin.version")["stringValue"], "3.5.0");
        assert_eq!(value("actual.agent.host")["stringValue"], "claude-code");
        assert_eq!(value("actual.install.channel")["stringValue"], "npm");
        assert_eq!(value("actual.adr.ref")["stringValue"], "grp-1");
        assert_eq!(
            value("actual.adr.ids"),
            serde_json::json!({"arrayValue": {"values": [{"stringValue": "adr-1"}, {"stringValue": "adr-2"}]}})
        );
        assert_eq!(value("actual.detection.method")["stringValue"], "context");
    }

    /// A record names no user, organization, repository or installation, and
    /// the main agent's record carries the agent id empty.
    #[test]
    fn test_a_record_carries_no_identity() {
        let record = record_json(&origin(None).context_added("s", None, "adr-9", &ids(&["adr-9"])));
        let attributes = attributes(&record);

        // `actual.install.channel` says how the CLI was installed, which many
        // installations share; it names no installation.
        for (key, _) in attributes
            .iter()
            .filter(|(key, _)| key != "actual.install.channel")
        {
            for identity in ["user", "org", "repo", "install", "hash", "fallback"] {
                assert!(!key.contains(identity), "{key} names an identity");
            }
        }
        let agent = &attributes
            .iter()
            .find(|(key, _)| key == "actual.agent.id")
            .unwrap()
            .1;
        assert_eq!(agent["stringValue"], "");
    }

    /// An override record carries the same attributes as a context record, in
    /// the same order and with no agent, then its outcome, the gates that had
    /// denied the overridden rules, the gates blocking them, its source, its
    /// reason code and its typed text.
    #[test]
    fn test_overridden_carries_the_common_attributes_then_the_outcome_and_gates() {
        let origin = origin(None);
        let record = record_json(&origin.overridden(
            "session-1",
            "grp-1",
            &ids(&["adr-1", "adr-2"]),
            OverriddenGates {
                denied: &["planning", "implementation"],
                blocking: &["implementation"],
            },
            "session_dialog",
            OverrideReason {
                code: Some("other"),
                text: Some("the ADR predates the new client"),
            },
        ));
        let context = record_json(&origin.context_added(
            "session-1",
            None,
            "grp-1",
            &ids(&["adr-1", "adr-2"]),
        ));
        // Everything but the per-record ids.
        let shared = |record: &Value| -> Vec<(String, Value)> {
            attributes(record)
                .into_iter()
                .filter(|(key, _)| key != "log.record.uid" && key != "actual.event.id")
                .collect()
        };

        assert_eq!(record["eventName"], GATE_EVALUATED);
        assert_eq!(record["severityNumber"], 9);
        let mut overridden = shared(&record);
        assert_eq!(
            overridden.pop().unwrap(),
            (
                "actual.override.reason_text".to_string(),
                serde_json::json!({"stringValue": "the ADR predates the new client"})
            )
        );
        assert_eq!(
            overridden.pop().unwrap(),
            (
                "actual.override.reason".to_string(),
                serde_json::json!({"stringValue": "other"})
            )
        );
        assert_eq!(
            overridden.pop().unwrap(),
            (
                "actual.override.source".to_string(),
                serde_json::json!({"stringValue": "session_dialog"})
            )
        );
        assert_eq!(
            overridden.pop().unwrap(),
            (
                "actual.override.blocking_types".to_string(),
                serde_json::json!({"arrayValue": {"values": [{"stringValue": "implementation"}]}})
            )
        );
        assert_eq!(
            overridden.pop().unwrap(),
            (
                "actual.gate.denied_types".to_string(),
                serde_json::json!({"arrayValue": {"values": [{"stringValue": "planning"}, {"stringValue": "implementation"}]}})
            )
        );
        assert_eq!(
            overridden.pop().unwrap(),
            (
                "actual.gate.outcome".to_string(),
                serde_json::json!({"stringValue": "overridden"})
            )
        );
        let mut context = shared(&context);
        assert_eq!(context.pop().unwrap().0, "actual.detection.method");
        assert_eq!(overridden, context);
    }

    /// An override before any denial sends both gate lists empty, not absent.
    #[test]
    fn test_overridden_with_no_denial_sends_empty_lists() {
        let record = record_json(&origin(None).overridden(
            "s",
            "adr-9",
            &ids(&["adr-9"]),
            OverriddenGates::default(),
            "terminal",
            OverrideReason::default(),
        ));
        let attributes = attributes(&record);
        let empty = serde_json::json!({"arrayValue": {"values": []}});
        for key in ["actual.gate.denied_types", "actual.override.blocking_types"] {
            assert!(
                attributes.contains(&(key.to_string(), empty.clone())),
                "{key} must be sent as an empty list"
            );
        }
        // No reason given: the code is sent empty, not left out, and there
        // is no text.
        assert!(attributes.contains(&(
            "actual.override.reason".to_string(),
            serde_json::json!({"stringValue": ""})
        )));
        assert!(!attributes
            .iter()
            .any(|(key, _)| key == "actual.override.reason_text"));
    }

    /// Used and breached records carry the same attributes as a context
    /// record, in the same order and with the gate's agent, then what each
    /// says about the gate: how a used ADR was detected, and a breach's
    /// outcome and gate.
    #[test]
    fn test_used_and_breached_carry_the_common_attributes_then_the_gate() {
        let origin = origin(None);
        let context = record_json(&origin.context_added(
            "session-1",
            Some("agent-1"),
            "grp-1",
            &ids(&["adr-1", "adr-2"]),
        ));
        // Everything but the per-record ids.
        let shared = |record: &Value| -> Vec<(String, Value)> {
            attributes(record)
                .into_iter()
                .filter(|(key, _)| key != "log.record.uid" && key != "actual.event.id")
                .collect()
        };
        let mut context = shared(&context);
        assert_eq!(context.pop().unwrap().0, "actual.detection.method");

        let used = record_json(&origin.used(
            "session-1",
            Some("agent-1"),
            "grp-1",
            &ids(&["adr-1", "adr-2"]),
            "planning",
            "not_applicable",
        ));
        assert_eq!(used["eventName"], ADR_DETECTED);
        assert_eq!(used["severityNumber"], 9);
        let mut used = shared(&used);
        assert_eq!(
            used.pop().unwrap(),
            (
                "actual.adr.verdict".to_string(),
                serde_json::json!({"stringValue": "not_applicable"})
            )
        );
        assert_eq!(
            used.pop().unwrap(),
            (
                "actual.detection.method".to_string(),
                serde_json::json!({"stringValue": "planning"})
            )
        );
        assert_eq!(used, context);

        let breached = record_json(&origin.breached(
            "session-1",
            Some("agent-1"),
            "grp-1",
            &ids(&["adr-1", "adr-2"]),
            "implementation",
        ));
        assert_eq!(breached["eventName"], GATE_EVALUATED);
        assert_eq!(breached["severityNumber"], 9);
        let mut breached = shared(&breached);
        assert_eq!(
            breached.pop().unwrap(),
            (
                "actual.gate.type".to_string(),
                serde_json::json!({"stringValue": "implementation"})
            )
        );
        assert_eq!(
            breached.pop().unwrap(),
            (
                "actual.gate.outcome".to_string(),
                serde_json::json!({"stringValue": "breached"})
            )
        );
        assert_eq!(breached, context);
    }

    /// A check's two records carry the attributes every record shares, in a
    /// context record's order without its ADR attributes, then the check's
    /// type and mode, and the completed record its outcome, warn reasons and
    /// duration. The started record is stamped when the check started, the
    /// completed one when the record is made.
    #[test]
    fn test_the_action_records_carry_the_common_attributes_then_the_check() {
        let origin = origin(None);
        let started = UNIX_EPOCH + Duration::from_secs(1_792_446_915);
        // Everything but the per-record ids.
        let shared = |record: &Value| -> Vec<(String, Value)> {
            attributes(record)
                .into_iter()
                .filter(|(key, _)| key != "log.record.uid" && key != "actual.event.id")
                .collect()
        };
        let mut common = shared(&record_json(&origin.context_added(
            "session-1",
            Some("agent-1"),
            "grp-1",
            &ids(&["adr-1"]),
        )));
        let adr: Vec<String> = common
            .split_off(7)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(
            adr,
            [
                "actual.adr.ref",
                "actual.adr.ids",
                "actual.detection.method"
            ]
        );
        let check = |action_type: &str, mode: &str| {
            [
                (
                    "actual.action.type".to_string(),
                    serde_json::json!({"stringValue": action_type}),
                ),
                (
                    "actual.action.mode".to_string(),
                    serde_json::json!({"stringValue": mode}),
                ),
            ]
        };

        let start = record_json(&origin.action_started(
            started,
            "session-1",
            Some("agent-1"),
            "plan-check",
            "hook",
        ));
        assert_eq!(start["eventName"], ACTION_STARTED);
        assert_eq!(start["severityNumber"], 9);
        assert_eq!(start["timeUnixNano"], "1792446915000000000");
        assert_eq!(start["observedTimeUnixNano"], start["timeUnixNano"]);
        let mut start = shared(&start);
        assert_eq!(start.split_off(7), check("plan-check", "hook"));
        assert_eq!(start, common);

        let done = record_json(&origin.action_completed(
            "session-1",
            Some("agent-1"),
            "plan-check",
            "hook",
            "warn",
            &["partial_coverage", "active_override"],
            Duration::from_millis(1234),
        ));
        assert_eq!(done["eventName"], ACTION_COMPLETED);
        assert_eq!(done["severityNumber"], 9);
        assert_eq!(done["timeUnixNano"], "1792446915838119000");
        assert_eq!(done["observedTimeUnixNano"], done["timeUnixNano"]);
        let mut done = shared(&done);
        let mut tail = done.split_off(7);
        assert_eq!(
            tail.split_off(2),
            [
                (
                    "actual.action.outcome".to_string(),
                    serde_json::json!({"stringValue": "warn"})
                ),
                (
                    "actual.action.warn_reasons".to_string(),
                    serde_json::json!({"arrayValue": {"values": [{"stringValue": "partial_coverage"}, {"stringValue": "active_override"}]}})
                ),
                (
                    "actual.action.duration_ms".to_string(),
                    serde_json::json!({"intValue": "1234"})
                ),
            ]
        );
        assert_eq!(tail, check("plan-check", "hook"));
        assert_eq!(done, common);

        let forever = record_json(&origin.action_completed(
            "s",
            None,
            "impl-check",
            "direct",
            "allow",
            &[],
            Duration::MAX,
        ));
        assert_eq!(
            attributes(&forever).last().unwrap().1,
            serde_json::json!({"intValue": i64::MAX.to_string()})
        );
    }

    /// The action records survive the official types' round trip as the ADR
    /// records do, the warn reasons as a list and the duration as a 64-bit
    /// integer.
    #[test]
    fn test_the_action_records_round_trip_through_the_official_types() {
        let origin = origin(None);
        let records = [
            origin.action_started(
                UNIX_EPOCH + Duration::from_secs(1),
                "s",
                None,
                "impl-check",
                "direct",
            ),
            origin.action_completed(
                "s",
                None,
                "impl-check",
                "direct",
                "warn",
                &["requires_decision"],
                Duration::from_millis(7),
            ),
        ];
        let request = decoded(&records);
        let line: Value = serde_json::from_str(&json_request(&records)).unwrap();

        assert_eq!(official_json(&request, &line), line);
        let log_records = &request.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(log_records[0].event_name, ACTION_STARTED);
        assert_eq!(log_records[0].time_unix_nano, 1_000_000_000);
        let duration = log_records[1].attributes.last().unwrap();
        assert_eq!(duration.key, "actual.action.duration_ms");
        assert_eq!(
            duration
                .value
                .as_ref()
                .and_then(|value| value.value.as_ref()),
            Some(&common::any_value::Value::IntValue(7))
        );
    }

    /// Each record gets its own event id, which `log.record.uid` repeats, and
    /// every record from one run shares the run's action id.
    #[test]
    fn test_each_record_gets_its_own_event_id_and_shares_the_action_id() {
        let origin = origin(None);
        let ids_of = |record: &LogRecord| {
            let attributes = attributes(&record_json(record));
            let text = |key: &str| {
                let value = &attributes.iter().find(|(k, _)| k == key).unwrap().1;
                value["stringValue"].as_str().unwrap().to_string()
            };
            (
                text("log.record.uid"),
                text("actual.event.id"),
                text("actual.action.id"),
            )
        };
        let a = ids_of(&origin.context_added("s", None, "g1", &ids(&["x"])));
        let b = ids_of(&origin.context_added("s", None, "g1", &ids(&["x"])));

        assert_eq!(a.0, a.1);
        assert_eq!(b.0, b.1);
        assert_ne!(a.1, b.1);
        assert_eq!((a.2.as_str(), b.2.as_str()), ("action-1", "action-1"));
    }

    #[test]
    fn test_a_trace_context_links_the_record() {
        let trace = TraceContext::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01");
        let record = record_json(&origin(trace).context_added("s", None, "x", &ids(&["x"])));
        assert_eq!(record["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(record["spanId"], "00f067aa0ba902b7");
        assert_eq!(record["flags"], 1);
    }

    #[test]
    fn test_agent_host_names_the_first_agent_its_markers_find() {
        let cases: [(&[(&str, &str)], &str); 9] = [
            (&[], "other"),
            (&[("ACTUAL_HOOK_HOST", "codex")], "codex"),
            (&[("ACTUAL_HOOK_HOST", "claude")], "other"),
            (&[("CLAUDECODE", "1")], "claude-code"),
            (&[("CLAUDE_CODE_ENTRYPOINT", "cli")], "claude-code"),
            (&[("CODEX_SESSION_ID", "t")], "codex"),
            (&[("CURSOR_AGENT", "1")], "cursor"),
            // The plugin's Codex hooks win over a Claude Code shell they were
            // started from, and Claude Code over Codex's shell markers.
            (
                &[("CLAUDECODE", "1"), ("ACTUAL_HOOK_HOST", "codex")],
                "codex",
            ),
            (
                &[("CODEX_THREAD_ID", "t"), ("CLAUDECODE", "1")],
                "claude-code",
            ),
        ];
        for (env, want) in cases {
            let var = |name: &str| {
                env.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            };
            assert_eq!(agent_host(var), want, "{env:?}");
        }
    }

    /// Only a version reaches the event, as its three numbers: a prerelease
    /// tag or build metadata, which can hold any text, is dropped, and
    /// anything else is sent empty.
    #[test]
    fn test_plugin_version_sends_only_the_release_numbers() {
        let long = format!("3.5.0-{}", "a".repeat(10_000));
        for (value, want) in [
            (Some("3.5.0"), "3.5.0"),
            (Some("10.0.12"), "10.0.12"),
            (Some("3.5.0-rc.1"), "3.5.0"),
            (Some("3.5.0+build.jdoe.laptop"), "3.5.0"),
            (Some(long.as_str()), "3.5.0"),
            (Some("v3.5.0"), ""),
            (Some("3.5"), ""),
            (Some("my plugin"), ""),
            (Some(""), ""),
            (None, ""),
        ] {
            assert_eq!(plugin_version(value), want, "{value:?}");
        }
    }

    /// The channel goes in the words `actual version --json` prints.
    #[test]
    fn test_install_channel_matches_version_json() {
        for channel in [
            Channel::Homebrew,
            Channel::Npm,
            Channel::Bun,
            Channel::Pnpm,
            Channel::Other,
        ] {
            assert_eq!(
                serde_json::json!(install_channel(channel)),
                serde_json::to_value(channel).unwrap()
            );
        }
    }

    /// An origin reads `TRACEPARENT` and takes this execution's action id, a
    /// UUIDv7 every origin in the process shares, and what started the run.
    /// It reads no install id, so the file that holds one is never created.
    #[test]
    fn test_origin_resolve_reads_traceparent_and_the_action_id() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let _trace = EnvGuard::set(
            "TRACEPARENT",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00",
        );
        let _plugin = EnvGuard::set(PLUGIN_VERSION_ENV, "3.5.0");
        let _host = EnvGuard::set("ACTUAL_HOOK_HOST", "codex");

        let origin = Origin::resolve();
        assert_eq!(origin.plugin_version, "3.5.0");
        assert_eq!(origin.agent_host, "codex");
        assert_eq!(origin.install_channel, "other");

        assert_eq!(origin.action_id, action_id());
        assert_eq!(Origin::resolve().action_id, origin.action_id);
        let action = uuid::Uuid::parse_str(&origin.action_id).unwrap();
        assert_eq!(action.get_version_num(), 7);
        assert_eq!(origin.trace.unwrap().flags, 0);
        assert!(origin.time_unix_nano.parse::<u128>().unwrap() > 0);
        assert!(!home.path().join("telemetry-id").exists());
    }

    #[test]
    fn test_traceparent_parsing() {
        let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert_eq!(
            TraceContext::parse(valid),
            Some(TraceContext {
                trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_string(),
                span_id: "00f067aa0ba902b7".to_string(),
                flags: 1,
            })
        );
        assert!(TraceContext::parse(&format!("  {valid}\n")).is_some());
        // A later version may append fields; version 00 may not.
        assert!(TraceContext::parse(&format!("{}-extra", valid.replacen("00", "01", 1))).is_some());
        for malformed in [
            "",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            &format!("{valid}-extra"),
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "0-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-4bf92f3577b34da6a3ce929d0e0e473-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-1",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0g",
        ] {
            assert_eq!(TraceContext::parse(malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn test_unix_nanos_counts_from_the_epoch() {
        assert_eq!(unix_nanos(UNIX_EPOCH + Duration::from_nanos(42)), "42");
        assert_eq!(unix_nanos(UNIX_EPOCH - Duration::from_secs(1)), "0");
    }

    // ── the request ─────────────────────────────────────────────────────

    fn sample_records() -> Vec<LogRecord> {
        let trace = TraceContext::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01");
        let origin = origin(trace);
        vec![
            origin.context_added("session-1", None, "grp-1", &ids(&["adr-1", "adr-2"])),
            origin.context_added("session-1", Some("agent-2"), "adr-3", &ids(&["adr-3"])),
            origin.used(
                "session-1",
                None,
                "grp-1",
                &ids(&["adr-1"]),
                "planning",
                "followed",
            ),
            origin.breached(
                "session-1",
                Some("agent-2"),
                "adr-3",
                &ids(&["adr-3"]),
                "implementation",
            ),
        ]
    }

    /// The protobuf request for `records`, decoded by the official types the
    /// way a receiver decodes it.
    fn decoded(records: &[LogRecord]) -> collector::ExportLogsServiceRequest {
        collector::ExportLogsServiceRequest::decode(protobuf_request(records).as_slice())
            .expect("the official types decode the request")
    }

    /// The text of a string value.
    fn string(value: Option<&common::AnyValue>) -> &str {
        let value = value.and_then(|value| value.value.as_ref());
        #[rustfmt::skip]
        let Some(common::any_value::Value::StringValue(text)) = value else { panic!("not a string: {value:?}") };
        text
    }

    #[test]
    fn test_the_request_wraps_records_in_the_resource_and_scope() {
        let request = decoded(&sample_records());

        let resource_logs = &request.resource_logs[0];
        let resource: Vec<(&str, &str)> = resource_logs
            .resource
            .as_ref()
            .unwrap()
            .attributes
            .iter()
            .map(|kv| (kv.key.as_str(), string(kv.value.as_ref())))
            .collect();
        assert_eq!(
            resource,
            [
                ("service.name", "actual-cli"),
                ("service.version", VERSION),
                ("deployment.environment.name", ENVIRONMENT),
                ("actual.surface", "coding-agent"),
                ("telemetry.sdk.name", "actual-cli"),
                ("telemetry.sdk.language", "rust"),
                ("telemetry.sdk.version", VERSION),
            ]
        );
        let scope_logs = &resource_logs.scope_logs[0];
        let scope = scope_logs.scope.as_ref().unwrap();
        assert_eq!(
            (scope.name.as_str(), scope.version.as_str()),
            ("actual-cli", VERSION)
        );
        assert_eq!(scope_logs.log_records.len(), 4);
    }

    /// Each record reaches the endpoint whole: the 64-bit times as integers,
    /// the trace and span ids as their 16 and 8 bytes, and every attribute,
    /// the ADR id list included.
    #[test]
    fn test_the_request_carries_each_record_as_the_official_message() {
        let request = decoded(&sample_records());
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];

        assert_eq!(record.event_name, ADR_DETECTED);
        assert_eq!(record.severity_number, 9);
        assert_eq!(record.time_unix_nano, 1_792_446_915_838_119_000);
        assert_eq!(record.observed_time_unix_nano, record.time_unix_nano);
        assert_eq!(
            record.trace_id,
            [
                0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e,
                0x47, 0x36
            ]
        );
        assert_eq!(
            record.span_id,
            [0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7]
        );
        assert_eq!(record.flags, 1);
        let keys: Vec<&str> = record.attributes.iter().map(|kv| kv.key.as_str()).collect();
        assert_eq!(keys.len(), 12);
        assert_eq!(keys[2], "actual.event.schema_version");
        assert_eq!(
            record.attributes[2]
                .value
                .as_ref()
                .and_then(|value| value.value.as_ref()),
            Some(&common::any_value::Value::IntValue(15))
        );
        assert_eq!(keys[4], "actual.session.id");
        assert_eq!(string(record.attributes[4].value.as_ref()), "session-1");
        assert_eq!(keys[10], "actual.adr.ids");
        let ids = record.attributes[10]
            .value
            .as_ref()
            .and_then(|value| value.value.as_ref());
        #[rustfmt::skip]
        let Some(common::any_value::Value::ArrayValue(ids)) = ids else { panic!("actual.adr.ids is not a list: {ids:?}") };
        let ids: Vec<&str> = ids.values.iter().map(|id| string(Some(id))).collect();
        assert_eq!(ids, ["adr-1", "adr-2"]);

        let used = &request.resource_logs[0].scope_logs[0].log_records[2];
        let verdict = used.attributes.last().unwrap();
        assert_eq!(verdict.key, "actual.adr.verdict");
        assert_eq!(string(verdict.value.as_ref()), "followed");
    }

    /// A record with no trace context goes out with no ids and no flags.
    #[test]
    fn test_a_record_outside_a_trace_has_no_ids() {
        let records = [origin(None).context_added("s", None, "x", &ids(&["x"]))];
        let request = decoded(&records);
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];
        assert!(record.trace_id.is_empty());
        assert!(record.span_id.is_empty());
        assert_eq!(record.flags, 0);
    }

    fn filter_tally() -> FilterTally {
        use crate::rules::scope::KeptFile;
        FilterTally {
            index_size: 9,
            min_score: 0.25,
            inactive: 1,
            excluded_path: 1,
            no_match: 1,
            below_floor: 1,
            capped: 1,
            session: 1,
            window: 1,
            kept: vec![
                KeptFile::new(Some("grp-1"), Some("adr-1"), 2.5),
                KeptFile::new(None, None, 1.5),
            ],
            ..FilterTally::default()
        }
    }

    /// The selection event carries the selector, the floor, every count, and
    /// the kept ADRs with their scores, and nothing naming a file, a path or
    /// a rule's text. It encodes as the official message, doubles included.
    #[test]
    fn test_a_filter_record_counts_the_selection_and_encodes() {
        let record = origin(None).filter_evaluated("s1", Some("a1"), "planning", &filter_tally());
        assert_eq!(record.event_name, FILTER_EVALUATED);
        let json = serde_json::to_value(&record).unwrap();
        let value = |key: &str| -> Value {
            json["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|kv| kv["key"] == key)
                .unwrap_or_else(|| panic!("no {key}"))["value"]
                .clone()
        };
        assert_eq!(
            value("actual.filter.selector"),
            serde_json::json!({"stringValue": "planning"})
        );
        assert_eq!(
            value("actual.filter.min_score"),
            serde_json::json!({"doubleValue": 0.25})
        );
        assert_eq!(
            value("actual.filter.index_size"),
            serde_json::json!({"intValue": "9"})
        );
        assert_eq!(
            value("actual.filter.dropped.window"),
            serde_json::json!({"intValue": "1"})
        );
        assert_eq!(
            value("actual.filter.dropped.brief_cap"),
            serde_json::json!({"intValue": "0"})
        );
        assert_eq!(
            value("actual.filter.kept_count"),
            serde_json::json!({"intValue": "2"})
        );
        assert_eq!(
            value("actual.filter.kept_refs"),
            serde_json::json!({"arrayValue": {"values": [{"stringValue": "grp-1"}]}})
        );
        assert_eq!(
            value("actual.filter.kept_scores"),
            serde_json::json!({"arrayValue": {"values": [{"doubleValue": 2.5}]}})
        );
        let keys: Vec<&str> = record.attributes.iter().map(|kv| kv.key.as_str()).collect();
        assert!(
            keys.iter()
                .skip(9)
                .all(|key| key.starts_with("actual.filter.")),
            "{keys:?}"
        );

        let request = decoded(&[record]);
        let decoded = &request.resource_logs[0].scope_logs[0].log_records[0];
        let min_score = decoded
            .attributes
            .iter()
            .find(|kv| kv.key == "actual.filter.min_score")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|value| value.value.as_ref());
        assert_eq!(
            min_score,
            Some(&common::any_value::Value::DoubleValue(0.25))
        );
    }

    /// The resolution event names the ADR, the gate and how it blocked, how
    /// the block ended, its rounds and denials, and the round that opened it,
    /// after the shared envelope and nothing else. It encodes as the official
    /// message.
    #[test]
    fn test_a_resolution_record_names_the_block_and_how_it_ended() {
        let ids = vec!["adr-1".to_string()];
        let record = origin(None).resolved(
            "s1",
            Some("a1"),
            &GateResolution {
                adr_ref: "grp-1",
                adr_ids: &ids,
                gate: "implementation",
                mechanism: "stop_block",
                resolution: "not_rechecked",
                rounds: 3,
                denials: 2,
                block_action_id: "action-0",
            },
        );
        assert_eq!(record.event_name, GATE_RESOLVED);
        let json = serde_json::to_value(&record).unwrap();
        let attributes: Vec<(String, Value)> = json["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .skip(9)
            .map(|kv| (kv["key"].as_str().unwrap().to_string(), kv["value"].clone()))
            .collect();
        let string = |value: &str| serde_json::json!({ "stringValue": value });
        let int = |value: &str| serde_json::json!({ "intValue": value });
        assert_eq!(
            attributes,
            [
                ("actual.adr.ref".to_string(), string("grp-1")),
                (
                    "actual.adr.ids".to_string(),
                    serde_json::json!({"arrayValue": {"values": [string("adr-1")]}})
                ),
                ("actual.gate.type".to_string(), string("implementation")),
                ("actual.gate.mechanism".to_string(), string("stop_block")),
                (
                    "actual.gate.resolution".to_string(),
                    string("not_rechecked")
                ),
                ("actual.gate.rounds".to_string(), int("3")),
                ("actual.gate.denials".to_string(), int("2")),
                (
                    "actual.gate.block_action_id".to_string(),
                    string("action-0")
                ),
            ]
        );

        let request = decoded(&[record]);
        let decoded = &request.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(decoded.event_name, GATE_RESOLVED);
        assert_eq!(decoded.attributes.len(), 17);
    }

    /// A score JSON can't hold goes as 0 rather than breaking the spool line.
    #[test]
    fn test_a_non_finite_score_goes_as_zero() {
        let tally = FilterTally {
            min_score: f64::INFINITY,
            kept: vec![crate::rules::scope::KeptFile::new(
                None,
                Some("adr-1"),
                f64::NAN,
            )],
            ..FilterTally::default()
        };
        let record = origin(None).filter_evaluated("s1", None, "context", &tally);
        let line = serde_json::to_string(&record).unwrap();
        assert!(
            line.contains(r#""key":"actual.filter.min_score","value":{"doubleValue":0.0}"#),
            "{line}"
        );
        assert!(line.contains(r#"{"doubleValue":0.0}]"#), "{line}");
    }

    /// A damaged spool line is dropped: one that isn't a record, and one whose
    /// time or ids won't encode. A batch of nothing else is empty.
    #[test]
    fn test_records_drops_damaged_lines() {
        let spooled = lines(&sample_records());
        let whole = &spooled[0];
        let mut damaged = vec![
            "not json".to_string(),
            "[1, 2]".to_string(),
            whole.replace("\"1792446915838119000\"", "\"soon\""),
            whole.replace(
                "4bf92f3577b34da6a3ce929d0e0e4736",
                "4bf92f3577b34da6a3ce929d0e0e473",
            ),
            whole.replace("00f067aa0ba902b7", "00f067aa0ba902bz"),
            whole.replace(r#"{"intValue":"15"}"#, r#"{"intValue":"fifteen"}"#),
        ];
        assert!(damaged[2..].iter().all(|line| line != whole), "{damaged:?}");
        assert!(records(&damaged).is_empty(), "{damaged:?}");

        damaged.extend(spooled);
        assert_eq!(records(&damaged).len(), 4);
        assert!(records(&[]).is_empty());
    }

    #[test]
    fn test_hex_bytes() {
        assert_eq!(hex_bytes(""), Some(Vec::new()));
        assert_eq!(hex_bytes("00ff7A"), Some(vec![0x00, 0xff, 0x7a]));
        for malformed in ["abc", "0g", "+f", "é"] {
            assert_eq!(hex_bytes(malformed), None, "{malformed:?}");
        }
    }

    /// `official` with each field the CLI omitted removed, when it holds its
    /// proto3 default, so what is left can be compared with what was sent.
    fn without_omitted_defaults(official: &Value, sent: &Value) -> Value {
        match (official, sent) {
            (Value::Object(official), Value::Object(sent)) => Value::Object(
                official
                    .iter()
                    .filter(|(key, value)| sent.contains_key(*key) || !is_proto_default(value))
                    .map(|(key, value)| {
                        let pruned = sent.get(key).map_or_else(
                            || value.clone(),
                            |sent| without_omitted_defaults(value, sent),
                        );
                        (key.clone(), pruned)
                    })
                    .collect(),
            ),
            (Value::Array(official), Value::Array(sent)) if official.len() == sent.len() => {
                Value::Array(
                    official
                        .iter()
                        .zip(sent)
                        .map(|(official, sent)| without_omitted_defaults(official, sent))
                        .collect(),
                )
            }
            _ => official.clone(),
        }
    }

    /// The proto3 defaults the official encoding writes for the fields the CLI
    /// leaves out: null messages, zero numbers, empty strings and lists.
    fn is_proto_default(value: &Value) -> bool {
        [
            Value::Null,
            Value::from(0),
            Value::from(""),
            Value::Array(Vec::new()),
        ]
        .contains(value)
    }

    /// `request` in the official types' own OTLP/JSON encoding, less the
    /// defaults the file sink's `line` leaves out, so the two can be compared.
    fn official_json(request: &collector::ExportLogsServiceRequest, line: &Value) -> Value {
        without_omitted_defaults(&serde_json::to_value(request).unwrap(), line)
    }

    /// The protobuf request decodes, with the official types, into the request
    /// the file sink's line holds: their own OTLP/JSON encoding of what they
    /// decoded is that line. A receiver ignores a JSON key it does not know,
    /// so decoding the line alone could not catch a misspelled one; this
    /// comparison can.
    #[test]
    fn test_the_request_round_trips_through_the_official_types() {
        let records = sample_records();
        let request = decoded(&records);
        let line: Value = serde_json::from_str(&json_request(&records)).unwrap();

        assert_eq!(official_json(&request, &line), line);
        let records = &request.resource_logs[0].scope_logs[0].log_records;
        let names: Vec<&str> = records.iter().map(|r| r.event_name.as_str()).collect();
        assert_eq!(
            names,
            [ADR_DETECTED, ADR_DETECTED, ADR_DETECTED, GATE_EVALUATED]
        );
        let record = &records[0];
        assert_eq!(record.time_unix_nano, 1_792_446_915_838_119_000);
        assert_eq!(record.trace_id.len(), 16);
    }

    /// Override records round-trip too, with the gate list full and empty.
    #[test]
    fn test_an_override_request_round_trips_through_the_official_types() {
        let origin = origin(None);
        let records = [
            origin.overridden(
                "session-1",
                "grp-1",
                &ids(&["adr-1"]),
                OverriddenGates {
                    denied: &["planning"],
                    blocking: &["planning"],
                },
                "session_prompt",
                OverrideReason {
                    code: Some("misread"),
                    text: None,
                },
            ),
            origin.overridden(
                "session-1",
                "adr-3",
                &ids(&["adr-3"]),
                OverriddenGates::default(),
                "terminal",
                OverrideReason {
                    code: Some("other"),
                    text: Some("typed"),
                },
            ),
        ];
        let request = decoded(&records);
        let line: Value = serde_json::from_str(&json_request(&records)).unwrap();

        assert_eq!(official_json(&request, &line), line);
        let decoded = &request.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(decoded.len(), 2);
        assert!(decoded
            .iter()
            .all(|record| record.event_name == GATE_EVALUATED));
    }

    /// The negative control: one renamed key in the line, and the comparison
    /// fails.
    #[test]
    fn test_the_round_trip_catches_a_renamed_key() {
        let records = sample_records();
        let request = decoded(&records);
        let line = json_request(&records);
        for (key, renamed) in [
            ("\"eventName\"", "\"event_name\""),
            ("\"timeUnixNano\"", "\"timeUnixNanos\""),
            ("\"logRecords\"", "\"logRecord\""),
        ] {
            let mangled: Value = serde_json::from_str(&line.replacen(key, renamed, 1)).unwrap();
            assert_ne!(
                official_json(&request, &mangled),
                mangled,
                "{key} -> {renamed}"
            );
        }
    }

    // ── spooling ────────────────────────────────────────────────────────

    #[test]
    fn test_spool_appends_records_for_the_uploader() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");

        spool(&no_outputs(), &sample_records());

        let taken = OTLP_LOGS.take(MAX_RECORDS_PER_REQUEST);
        assert_eq!(taken.len(), 4);
        assert!(taken[0].contains(ADR_DETECTED));
        assert!(OTLP_LOGS.take(MAX_RECORDS_PER_REQUEST).is_empty());
    }

    /// A spool that refuses the records drops them without failing anything.
    #[test]
    fn test_spool_drops_records_the_spool_turns_away() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        std::fs::create_dir_all(home.path().join("otlp-logs-spool.lock")).unwrap();

        spool(&no_outputs(), &sample_records());

        assert!(!home.path().join("otlp-logs-spool.jsonl").exists());
    }

    // ── sending ─────────────────────────────────────────────────────────

    fn loopback_client() -> reqwest::Client {
        client_for("http://127.0.0.1:1").unwrap()
    }

    /// Records the waits `post` asks for instead of sleeping through them.
    async fn post_recording(endpoint: &str, budget: Duration) -> (Sent, Vec<Duration>) {
        post_recording_with(&loopback_client(), endpoint, budget).await
    }

    /// What the sending tests POST. `post` sends whatever bytes it is given.
    const BODY: &[u8] = b"\x0a\x00";

    async fn post_recording_with(
        client: &reqwest::Client,
        endpoint: &str,
        budget: Duration,
    ) -> (Sent, Vec<Duration>) {
        let mut waits = Vec::new();
        let sent = post(client, endpoint, BODY.to_vec(), None, budget, |wait| {
            waits.push(wait);
            std::future::ready(())
        })
        .await;
        (sent, waits)
    }

    #[tokio::test]
    async fn test_post_sends_protobuf_with_the_cli_user_agent() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/logs")
            .match_header("content-type", "application/x-protobuf")
            .match_header("user-agent", crate::api::client::USER_AGENT_VALUE)
            .match_body(BODY.to_vec())
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let (sent, waits) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Accepted);
        assert!(waits.is_empty());
        mock.assert_async().await;
    }

    /// A partial success is a 2xx and final: the client must not retry it.
    #[tokio::test]
    async fn test_a_partial_success_is_accepted_and_not_retried() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/logs")
            .with_status(200)
            .with_body(
                r#"{"partialSuccess":{"rejectedLogRecords":"1","errorMessage":"dropped one"}}"#,
            )
            .expect(1)
            .create_async()
            .await;

        let (sent, _) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Accepted);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_non_retryable_statuses_are_final() {
        for status in [400, 401, 404, 413, 500] {
            let mut server = mockito::Server::new_async().await;
            let mock = server
                .mock("POST", "/v1/logs")
                .with_status(status)
                .expect(1)
                .create_async()
                .await;

            let (sent, waits) =
                post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

            assert_eq!(sent, Sent::Rejected(status as u16));
            assert!(waits.is_empty(), "{status} must not be retried");
            mock.assert_async().await;
        }
    }

    /// A 503 with `Retry-After: 2` waits exactly two seconds, then retries.
    #[tokio::test]
    async fn test_retry_after_sets_the_wait() {
        let mut server = mockito::Server::new_async().await;
        let throttled = server
            .mock("POST", "/v1/logs")
            .with_status(503)
            .with_header("retry-after", "2")
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", "/v1/logs")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let (sent, waits) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Accepted);
        assert_eq!(waits, [Duration::from_secs(2)]);
        throttled.assert_async().await;
        accepted.assert_async().await;
    }

    /// Each retryable status backs off and retries until the budget runs out,
    /// and no wait is planned past it.
    #[tokio::test]
    async fn test_retryable_statuses_back_off_until_the_budget_runs_out() {
        for status in [429, 502, 503, 504] {
            let mut server = mockito::Server::new_async().await;
            let mock = server
                .mock("POST", "/v1/logs")
                .with_status(status)
                .expect_at_least(3)
                .create_async()
                .await;

            let (sent, waits) =
                post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

            assert_eq!(sent, Sent::Dropped, "{status}");
            assert!(waits.len() >= 2, "{status}: {waits:?}");
            assert!(waits.iter().sum::<Duration>() < SEND_BUDGET, "{waits:?}");
            mock.assert_async().await;
        }
    }

    /// A `Retry-After` longer than the budget has left drops the batch now
    /// rather than waiting for nothing.
    #[tokio::test]
    async fn test_a_retry_after_past_the_budget_drops_the_batch() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/logs")
            .with_status(429)
            .with_header("retry-after", "60")
            .expect(1)
            .create_async()
            .await;

        let (sent, waits) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Dropped);
        assert!(waits.is_empty());
        mock.assert_async().await;
    }

    /// `at` as an IMF-fixdate, the HTTP-date form servers send.
    fn http_date(at: SystemTime) -> String {
        chrono::DateTime::<chrono::Utc>::from(at)
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string()
    }

    /// A 503 whose `Retry-After` is an HTTP-date three seconds out waits until
    /// that moment, then retries. The date drops the fraction of a second, so
    /// the wait is a little under three seconds.
    #[tokio::test]
    async fn test_an_http_date_retry_after_sets_the_wait() {
        let mut server = mockito::Server::new_async().await;
        let throttled = server
            .mock("POST", "/v1/logs")
            .with_status(503)
            .with_header(
                "retry-after",
                &http_date(SystemTime::now() + Duration::from_secs(3)),
            )
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", "/v1/logs")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let (sent, waits) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Accepted);
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(
            waits[0] > Duration::from_secs(1) && waits[0] <= Duration::from_secs(3),
            "{waits:?}"
        );
        throttled.assert_async().await;
        accepted.assert_async().await;
    }

    /// An HTTP-date further out than the budget reaches drops the batch at
    /// once instead of retrying early.
    #[tokio::test]
    async fn test_an_http_date_past_the_budget_drops_the_batch() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/logs")
            .with_status(429)
            .with_header(
                "retry-after",
                &http_date(SystemTime::now() + Duration::from_secs(60)),
            )
            .expect(1)
            .create_async()
            .await;

        let (sent, waits) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Dropped);
        assert!(waits.is_empty());
        mock.assert_async().await;
    }

    /// `Retry-After: 0` waits the first backoff step, so a collector that
    /// keeps throttling can't drive back-to-back retries.
    #[tokio::test]
    async fn test_a_zero_retry_after_still_backs_off() {
        let mut server = mockito::Server::new_async().await;
        let throttled = server
            .mock("POST", "/v1/logs")
            .with_status(503)
            .with_header("retry-after", "0")
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", "/v1/logs")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let (sent, waits) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Accepted);
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(
            waits[0] >= Duration::from_millis(250) && waits[0] < Duration::from_millis(500),
            "{waits:?}"
        );
        throttled.assert_async().await;
        accepted.assert_async().await;
    }

    /// An HTTP-date already past, as a clock running ahead of the collector's
    /// sees one, waits the first backoff step too.
    #[tokio::test]
    async fn test_a_past_http_date_backs_off() {
        let mut server = mockito::Server::new_async().await;
        let throttled = server
            .mock("POST", "/v1/logs")
            .with_status(503)
            .with_header("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT")
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", "/v1/logs")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let (sent, waits) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Accepted);
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(
            waits[0] >= Duration::from_millis(250) && waits[0] < Duration::from_millis(500),
            "{waits:?}"
        );
        throttled.assert_async().await;
        accepted.assert_async().await;
    }

    /// A `Retry-After` in neither form counts as absent, so the retry backs
    /// off as it would without one.
    #[tokio::test]
    async fn test_a_malformed_retry_after_backs_off() {
        let mut server = mockito::Server::new_async().await;
        let throttled = server
            .mock("POST", "/v1/logs")
            .with_status(503)
            .with_header("retry-after", "soon")
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", "/v1/logs")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let (sent, waits) = post_recording(&format!("{}/v1/logs", server.url()), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Accepted);
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(
            waits[0] >= Duration::from_millis(250) && waits[0] < Duration::from_millis(500),
            "{waits:?}"
        );
        throttled.assert_async().await;
        accepted.assert_async().await;
    }

    /// A refused connection is retried like a 503.
    #[tokio::test]
    async fn test_a_refused_connection_is_retried() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };

        let (sent, waits) =
            post_recording(&format!("http://127.0.0.1:{port}/v1/logs"), SEND_BUDGET).await;

        assert_eq!(sent, Sent::Dropped);
        assert!(waits.len() >= 2, "{waits:?}");
    }

    /// An endpoint that accepts the connection and never answers is given up
    /// on when the budget ends. Scaled down from [`SEND_BUDGET`] so the test
    /// does not sit through five seconds.
    #[tokio::test]
    async fn test_an_endpoint_that_never_answers_is_dropped_at_the_budget() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1/logs", listener.local_addr().unwrap());
        let budget = Duration::from_millis(300);

        let started = Instant::now();
        let (sent, waits) = post_recording(&endpoint, budget).await;

        assert_eq!(sent, Sent::Dropped);
        assert!(waits.is_empty());
        let elapsed = started.elapsed();
        assert!(elapsed >= budget, "{elapsed:?}");
        assert!(elapsed < budget + Duration::from_secs(5), "{elapsed:?}");
        drop(listener);
    }

    /// Five seconds for a whole upload, in requests of up to 100 records.
    #[test]
    fn test_the_budget_is_five_seconds_an_upload() {
        assert_eq!(SEND_BUDGET, Duration::from_secs(5));
        assert_eq!(MAX_RECORDS_PER_REQUEST, 100);
    }

    #[test]
    fn test_retry_delay() {
        let ten = Duration::from_secs(10);
        assert_eq!(
            retry_delay(1, Some(Duration::from_secs(2)), ten, 0.7),
            Some(Duration::from_secs(2))
        );
        // A `Retry-After` shorter than the backoff step waits the step.
        assert_eq!(
            retry_delay(1, Some(Duration::ZERO), ten, 0.0),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            retry_delay(3, Some(Duration::from_millis(100)), ten, 0.0),
            Some(Duration::from_secs(1))
        );
        assert_eq!(retry_delay(1, Some(ten), ten, 0.7), None);
        // Half to all of 500 ms, doubling per retry.
        assert_eq!(
            retry_delay(1, None, ten, 0.0),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            retry_delay(2, None, ten, 0.0),
            Some(Duration::from_millis(500))
        );
        assert_eq!(retry_delay(3, None, ten, 0.0), Some(Duration::from_secs(1)));
        let near_all = retry_delay(1, None, ten, 0.999_999).unwrap();
        assert!(near_all < Duration::from_millis(500) && near_all > Duration::from_millis(499));
        assert_eq!(retry_delay(4, None, Duration::from_secs(1), 0.0), None);
        // A huge retry count saturates instead of overflowing.
        assert_eq!(retry_delay(u32::MAX, None, ten, 0.0), None);
    }

    #[test]
    fn test_jitter_is_a_unit_fraction() {
        for _ in 0..1000 {
            let j = jitter();
            assert!((0.0..1.0).contains(&j), "{j}");
        }
    }

    #[test]
    fn test_only_the_four_otlp_codes_are_retryable() {
        let retryable: Vec<u16> = (100..600)
            .filter(|&code| is_retryable(reqwest::StatusCode::from_u16(code).unwrap()))
            .collect();
        assert_eq!(retryable, [429, 502, 503, 504]);
    }

    /// A non-loopback endpoint gets a client that refuses plain HTTP, even to
    /// loopback, and a request the client refuses to build is final, not
    /// retried.
    #[tokio::test]
    async fn test_the_client_refuses_plain_http_off_loopback() {
        let client = client_for("https://collector.example.com/v1/logs").unwrap();

        let (sent, waits) =
            post_recording_with(&client, "http://127.0.0.1:1/v1/logs", SEND_BUDGET).await;

        assert_eq!(sent, Sent::Dropped);
        assert!(waits.is_empty());
    }

    /// A loopback endpoint that redirects to a plain-HTTP host elsewhere gets
    /// a final answer, not a resend: nothing reaches the host it names, by
    /// POST or by GET, and nothing is retried.
    #[tokio::test]
    async fn test_a_redirect_is_final_and_sends_nothing_to_its_target() {
        let mut remote = mockito::Server::new_async().await;
        let remote_posts = remote
            .mock("POST", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let remote_gets = remote
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let location = format!(
            "http://collector.example:{}/v1/logs",
            remote.socket_address().port()
        );
        let mut local = mockito::Server::new_async().await;
        let endpoint = format!("{}/v1/logs", local.url());
        let client = client_builder(&endpoint)
            .resolve("collector.example", remote.socket_address())
            .build()
            .unwrap();

        for status in [301, 302, 303, 307, 308] {
            let redirect = local
                .mock("POST", "/v1/logs")
                .with_status(status)
                .with_header("location", &location)
                .create_async()
                .await;

            let (sent, waits) = post_recording_with(&client, &endpoint, SEND_BUDGET).await;

            assert_eq!(sent, Sent::Rejected(status as u16));
            assert!(waits.is_empty());
            redirect.assert_async().await;
            redirect.remove_async().await;
        }
        remote_posts.assert_async().await;
        remote_gets.assert_async().await;
    }

    // ── the uploader ────────────────────────────────────────────────────

    /// 150 spooled records go out as two protobuf requests, 100 and 50, each
    /// also appended to the file sink as one line, and the spool ends empty.
    /// The bytes the endpoint received decode, with the official types, into
    /// the request on the matching line.
    #[tokio::test]
    async fn test_flush_sends_in_requests_of_100_and_writes_the_file() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/logs")
            .match_header("content-type", "application/x-protobuf")
            .match_request({
                let received = received.clone();
                move |request| {
                    received
                        .lock()
                        .unwrap()
                        .push(request.body().unwrap().clone());
                    true
                }
            })
            .with_status(200)
            .expect(2)
            .create_async()
            .await;
        let origin = origin(None);
        let records: Vec<LogRecord> = (0..150)
            .map(|i| {
                let adr = format!("adr-{i}");
                origin.context_added("s", None, &adr, &ids(&[&adr]))
            })
            .collect();
        spool(&no_outputs(), &records);
        let file = home.path().join("otlp.jsonl");

        flush(&config(
            Some(&format!("{}/v1/logs", server.url())),
            Some(file.to_str().unwrap()),
        ))
        .await;

        mock.assert_async().await;
        let written = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let requests: Vec<collector::ExportLogsServiceRequest> = received
            .lock()
            .unwrap()
            .iter()
            .map(|body| collector::ExportLogsServiceRequest::decode(body.as_slice()).unwrap())
            .collect();
        let counts: Vec<usize> = requests
            .iter()
            .map(|request| request.resource_logs[0].scope_logs[0].log_records.len())
            .collect();
        assert_eq!(counts, [100, 50]);
        assert_eq!(lines.len(), requests.len());
        for (request, line) in requests.iter().zip(&lines) {
            assert_eq!(&official_json(request, line), line);
        }
        assert!(OTLP_LOGS.take(1).is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// The budget covers the whole upload, not each request. A full spool is
    /// three batches, here against an endpoint that answers the first request
    /// in half a second and every later one in 1.2 seconds, with the budget
    /// scaled down to one second. The first batch lands, the second gets the
    /// half second left and is cut off when the budget ends, and the upload
    /// returns then, with the third batch still spooled for the next one.
    #[tokio::test]
    async fn test_one_budget_covers_every_request_of_an_upload() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let answered = AtomicUsize::new(0);
        let mut server = mockito::Server::new_async().await;
        let _slow = server
            .mock("POST", "/v1/logs")
            .with_status(200)
            .with_body_from_request(move |_| {
                let first = answered.fetch_add(1, Ordering::SeqCst) == 0;
                std::thread::sleep(Duration::from_millis(if first { 500 } else { 1200 }));
                Vec::new()
            })
            .create_async()
            .await;
        let origin = origin(None);
        let records: Vec<LogRecord> = (0..crate::telemetry::spool::MAX_SPOOL_EVENTS)
            .map(|i| {
                let adr = format!("adr-{i}");
                origin.context_added("s", None, &adr, &ids(&[&adr]))
            })
            .collect();
        spool(&no_outputs(), &records);
        let budget = Duration::from_secs(1);

        let started = Instant::now();
        flush_within(
            &config(Some(&format!("{}/v1/logs", server.url())), None),
            budget,
        )
        .await;
        let elapsed = started.elapsed();

        assert!(elapsed >= budget, "{elapsed:?}");
        assert!(elapsed < budget + Duration::from_millis(250), "{elapsed:?}");
        assert_eq!(
            OTLP_LOGS.take(usize::MAX),
            lines(&records[2 * MAX_RECORDS_PER_REQUEST..])
        );
    }

    /// An endpoint that refuses every connection: the first batch retries
    /// until the budget left can't hold another try, and the upload ends
    /// there, so the two batches after it stay spooled rather than being
    /// taken and dropped in the time that is left.
    #[tokio::test]
    async fn test_an_upload_ends_at_the_first_dropped_request() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let origin = origin(None);
        let records: Vec<LogRecord> = (0..crate::telemetry::spool::MAX_SPOOL_EVENTS)
            .map(|i| {
                let adr = format!("adr-{i}");
                origin.context_added("s", None, &adr, &ids(&[&adr]))
            })
            .collect();
        spool(&no_outputs(), &records);

        flush_within(
            &config(Some(&format!("http://127.0.0.1:{port}/v1/logs")), None),
            Duration::from_millis(600),
        )
        .await;

        assert_eq!(
            OTLP_LOGS.take(usize::MAX),
            lines(&records[MAX_RECORDS_PER_REQUEST..])
        );
    }

    /// Once the budget has run out, no batch is taken, even for a file sink
    /// alone.
    #[tokio::test]
    async fn test_an_upload_with_no_time_left_takes_nothing() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let records = sample_records();
        spool(&no_outputs(), &records);
        let file = home.path().join("otlp.jsonl");

        flush_within(&config(None, Some(file.to_str().unwrap())), Duration::ZERO).await;

        assert!(!file.exists());
        assert_eq!(OTLP_LOGS.take(usize::MAX), lines(&records));
    }

    /// With a file and no endpoint, the file is written and nothing is sent.
    #[tokio::test]
    async fn test_flush_with_only_a_file_writes_it() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        spool(&no_outputs(), &sample_records());
        let file = home.path().join("otlp.jsonl");

        flush(&config(None, Some(file.to_str().unwrap()))).await;

        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), 1);
        assert!(OTLP_LOGS.take(1).is_empty());
    }

    /// A file sink that already exists and is readable by other accounts is
    /// restricted to its owner before the uploader appends to it, and keeps
    /// what it held.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_flush_restricts_an_existing_file_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        spool(&no_outputs(), &sample_records());
        let file = home.path().join("otlp.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        flush(&config(None, Some(file.to_str().unwrap()))).await;

        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), 2);
    }

    /// Opted out, or with no output left, the uploader touches nothing.
    #[tokio::test]
    async fn test_flush_without_outputs_leaves_the_spool_alone() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        spool(&no_outputs(), &sample_records());

        flush(&Config::default()).await;
        let _no = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");
        flush(&config(None, Some("/tmp/never-written.jsonl"))).await;

        assert_eq!(OTLP_LOGS.take(MAX_RECORDS_PER_REQUEST).len(), 4);
    }

    /// A batch of damaged lines is dropped without a request, and the
    /// uploader carries on to the next one.
    #[tokio::test]
    async fn test_flush_skips_a_batch_with_no_valid_record() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _dir = EnvGuard::set("ACTUAL_CONFIG_DIR", home.path().to_str().unwrap());
        let _no_token = EnvGuard::remove("ACTUAL_TOKEN");
        let damaged: Vec<String> = (0..MAX_RECORDS_PER_REQUEST)
            .map(|i| format!("damaged {i}"))
            .collect();
        OTLP_LOGS.append_lines(&damaged).unwrap();
        spool(&no_outputs(), &sample_records());
        let file = home.path().join("otlp.jsonl");

        flush(&config(None, Some(file.to_str().unwrap()))).await;

        let written = std::fs::read_to_string(&file).unwrap();
        assert_eq!(written.lines().count(), 1, "{written}");
        assert!(OTLP_LOGS.take(1).is_empty());
    }

    // ── the sign-in ─────────────────────────────────────────────────────

    use crate::auth::store::{self, StoredCredentials};
    use crate::telemetry::sign_in::tests::{isolated, reads, rotated, signed_in};
    use chrono::Duration as ChronoDuration;

    /// The bodies a mock received, one per request it answered.
    type Received = std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>;

    /// A mock of the logs endpoint answering `status`, `hits` times, to
    /// requests whose `Authorization` header is `authorization` (or that have
    /// none), keeping each body it answers.
    async fn logs(
        server: &mut mockito::ServerGuard,
        authorization: Option<&str>,
        status: usize,
        hits: usize,
    ) -> (mockito::Mock, Received) {
        let received = Received::default();
        let kept = received.clone();
        let header = match authorization {
            Some(value) => mockito::Matcher::Exact(value.to_string()),
            None => mockito::Matcher::Missing,
        };
        let mock = server
            .mock("POST", "/v1/logs")
            .match_header("content-type", "application/x-protobuf")
            .match_header("user-agent", crate::api::client::USER_AGENT_VALUE)
            .match_header("authorization", header)
            .with_status(status)
            .with_body_from_request(move |request| {
                kept.lock().unwrap().push(request.body().unwrap().clone());
                Vec::new()
            })
            .expect(hits)
            .create_async()
            .await;
        (mock, received)
    }

    /// The `actual.adr.ref` of each record in each request `received` holds.
    fn refs(received: &Received) -> Vec<Vec<String>> {
        received
            .lock()
            .unwrap()
            .iter()
            .map(|body| {
                collector::ExportLogsServiceRequest::decode(body.as_slice())
                    .unwrap()
                    .resource_logs[0]
                    .scope_logs[0]
                    .log_records
                    .iter()
                    .map(|record| {
                        let adr = record
                            .attributes
                            .iter()
                            .find(|kv| kv.key == "actual.adr.ref");
                        string(adr.and_then(|kv| kv.value.as_ref())).to_string()
                    })
                    .collect()
            })
            .collect()
    }

    /// `n` ADR records whose refs start with `prefix`.
    fn adrs(prefix: &str, n: usize) -> Vec<LogRecord> {
        let origin = origin(None);
        (0..n)
            .map(|i| {
                let adr = format!("{prefix}-{i}");
                origin.context_added("s", None, &adr, &ids(&[&adr]))
            })
            .collect()
    }

    fn adr_refs(prefix: &str, n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{prefix}-{i}")).collect()
    }

    /// Outputs and config for an endpoint at `server`, which is Actual's API
    /// once `isolated` points the API address there.
    fn at(server: &mockito::ServerGuard) -> (Outputs, Config) {
        let endpoint = format!("{}/v1/logs", server.url());
        let outputs = Outputs {
            endpoint: Some(endpoint.clone()),
            file: None,
        };
        (outputs, config(Some(&endpoint), None))
    }

    fn save(creds: &StoredCredentials) {
        store::save(creds).unwrap();
    }

    /// Signed in, an upload to Actual's API carries the sign-in's token as its
    /// bearer, and is otherwise the request it always was.
    #[tokio::test]
    async fn test_a_signed_in_upload_to_actual_api_carries_the_token() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let (signed, received) = logs(&mut server, Some("Bearer token-a"), 200, 1).await;
        let (outputs, config) = at(&server);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &adrs("a", 3));

        flush(&config).await;

        signed.assert_async().await;
        assert_eq!(refs(&received), [adr_refs("a", 3)]);
        assert!(OTLP_LOGS.is_empty());
    }

    /// Signed out, the upload is today's request: one per batch, no token.
    #[tokio::test]
    async fn test_a_signed_out_upload_carries_no_token() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let (unsigned, received) = logs(&mut server, None, 200, 1).await;
        let (outputs, config) = at(&server);
        spool(&outputs, &adrs("a", 3));
        reads();

        flush(&config).await;

        unsigned.assert_async().await;
        assert_eq!(refs(&received), [adr_refs("a", 3)]);
        assert_eq!(reads(), 1, "the uploader looked and found no sign-in");
    }

    /// Opted out by the env var or by config, the uploader reads no sign-in,
    /// renews none and sends nothing, even with one about to expire. Opted
    /// back in, the same upload reads it, which shows the count is live.
    #[tokio::test]
    async fn test_an_opted_out_upload_reads_renews_and_sends_nothing() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let token = server
            .mock("POST", "/api/oauth/token")
            .expect(0)
            .create_async()
            .await;
        let (sent, _) = logs(&mut server, Some("Bearer token-a"), 200, 0).await;
        let (outputs, config) = at(&server);
        let stale = signed_in(
            "org-a",
            "token-a",
            ChronoDuration::seconds(30),
            Some(server.url()),
        );
        save(&stale);
        spool(&outputs, &adrs("a", 2));
        reads();

        let disabled = Config {
            telemetry: Some(TelemetryConfig {
                enabled: Some(false),
                otlp_logs_endpoint: outputs.endpoint.clone(),
                ..Default::default()
            }),
            ..Default::default()
        };
        flush(&disabled).await;
        {
            let _off = EnvGuard::set("ACTUAL_NO_TELEMETRY", "1");
            flush(&config).await;
        }

        assert_eq!(reads(), 0);
        token.assert_async().await;
        sent.assert_async().await;
        assert_eq!(store::load().unwrap(), Some(stale));
        assert_eq!(OTLP_LOGS.take(usize::MAX).len(), 2);

        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &adrs("a", 1));
        reads();
        flush_within(&config, Duration::ZERO).await;
        assert_eq!(reads(), 1);
    }

    /// An upload with nothing spooled reads no sign-in and renews none.
    #[tokio::test]
    async fn test_an_upload_with_nothing_spooled_reads_no_sign_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let token = server
            .mock("POST", "/api/oauth/token")
            .expect(0)
            .create_async()
            .await;
        let (_, config) = at(&server);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::seconds(30),
            Some(server.url()),
        ));
        reads();

        flush(&config).await;

        assert_eq!(reads(), 0);
        token.assert_async().await;
    }

    /// An endpoint anywhere but Actual's API, here the same host on another
    /// port, gets no token, and the sign-in isn't read for it, at record time
    /// or at send time.
    #[tokio::test]
    async fn test_an_upload_to_another_endpoint_carries_no_token() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let api = mockito::Server::new_async().await;
        let mut collector = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&api.url());
        let (unsigned, received) = logs(&mut collector, None, 200, 1).await;
        let (outputs, config) = at(&collector);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        reads();

        spool(&outputs, &adrs("a", 2));
        flush(&config).await;

        unsigned.assert_async().await;
        assert_eq!(refs(&received), [adr_refs("a", 2)]);
        assert_eq!(reads(), 0);
    }

    /// Actual's API answering a signed request with a redirect gets a final
    /// answer: nothing, token or body, reaches the host it names.
    #[tokio::test]
    async fn test_a_signed_redirect_is_final_and_sends_nothing_to_its_target() {
        let mut remote = mockito::Server::new_async().await;
        let remote_posts = remote
            .mock("POST", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let remote_gets = remote
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let location = format!("{}/v1/logs", remote.url());
        let mut local = mockito::Server::new_async().await;
        let endpoint = format!("{}/v1/logs", local.url());
        let client = client_for(&endpoint).unwrap();

        for status in [301, 302, 303, 307, 308] {
            let redirect = local
                .mock("POST", "/v1/logs")
                .match_header("authorization", "Bearer token-a")
                .with_status(status)
                .with_header("location", &location)
                .expect(1)
                .create_async()
                .await;

            let sent = post(
                &client,
                &endpoint,
                BODY.to_vec(),
                Some("token-a"),
                SEND_BUDGET,
                tokio::time::sleep,
            )
            .await;

            assert_eq!(sent, Sent::Rejected(status as u16));
            redirect.assert_async().await;
            redirect.remove_async().await;
        }
        remote_posts.assert_async().await;
        remote_gets.assert_async().await;
    }

    /// Records go with the sign-in they were recorded under. Those recorded
    /// signed out, or under another organization, go in a request of their
    /// own without the token; the current sign-in's go with it.
    #[tokio::test]
    async fn test_records_go_with_the_sign_in_they_were_recorded_under() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let (signed, signed_bodies) = logs(&mut server, Some("Bearer token-a"), 200, 1).await;
        let (unsigned, unsigned_bodies) = logs(&mut server, None, 200, 1).await;
        let (outputs, config) = at(&server);

        spool(&outputs, &adrs("before", 2));
        save(&signed_in(
            "org-b",
            "token-b",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &adrs("org-b", 3));
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &adrs("org-a", 4));

        flush(&config).await;

        signed.assert_async().await;
        unsigned.assert_async().await;
        assert_eq!(refs(&signed_bodies), [adr_refs("org-a", 4)]);
        let mut rest = adr_refs("before", 2);
        rest.extend(adr_refs("org-b", 3));
        assert_eq!(refs(&unsigned_bodies), [rest]);
    }

    /// The token never lands in the spool, the file sink or the debug log, a
    /// renewal included. The spool holds only the stamp, the file sink not
    /// even that, and the upload did log.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_the_token_lands_in_no_file_or_log() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (home, _api) = isolated(&server.url());
        let _token = server
            .mock("POST", "/api/oauth/token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(rotated("token-new"))
            .create_async()
            .await;
        let (signed, _) = logs(&mut server, Some("Bearer token-new"), 200, 1).await;
        let (outputs, _) = at(&server);
        let file = home.path().join("otlp.jsonl");
        let config = config(outputs.endpoint.as_deref(), Some(file.to_str().unwrap()));
        let stale = signed_in(
            "org-a",
            "token-old",
            ChronoDuration::seconds(30),
            Some(server.url()),
        );
        save(&stale);
        spool(&outputs, &adrs("a", 2));
        let spooled = std::fs::read_to_string(home.path().join("otlp-logs-spool.jsonl")).unwrap();

        flush(&config).await;

        signed.assert_async().await;
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(spooled.contains(&crate::telemetry::sign_in::stamp(&stale)));
        assert!(!written.contains("actualSignIn"));
        assert!(logs_contain("otlp logs: 2 records: Accepted"));
        for secret in ["token-old", "token-new"] {
            assert!(!spooled.contains(secret), "spool: {spooled}");
            assert!(!written.contains(secret), "file: {written}");
            assert!(!logs_contain(secret));
        }
    }

    /// Actual refusing the token with a 401 costs nothing: the batch goes
    /// again without it, and the rest of the upload goes signed out.
    #[tokio::test]
    async fn test_a_refused_token_resends_the_batch_signed_out_once() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let (signed, signed_bodies) = logs(&mut server, Some("Bearer token-a"), 401, 1).await;
        let (unsigned, unsigned_bodies) = logs(&mut server, None, 200, 2).await;
        let (outputs, config) = at(&server);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &adrs("a", 150));

        flush(&config).await;

        signed.assert_async().await;
        unsigned.assert_async().await;
        let all = adr_refs("a", 150);
        assert_eq!(refs(&signed_bodies), [all[..100].to_vec()]);
        assert_eq!(
            refs(&unsigned_bodies),
            [all[..100].to_vec(), all[100..].to_vec()]
        );
        assert!(OTLP_LOGS.is_empty());
    }

    /// `n` override records whose refs start with `prefix`, each with typed
    /// reason text.
    fn overrides(prefix: &str, n: usize) -> Vec<LogRecord> {
        let origin = origin(None);
        (0..n)
            .map(|i| {
                let adr = format!("{prefix}-{i}");
                origin.overridden(
                    "s",
                    &adr,
                    &ids(&[&adr]),
                    OverriddenGates::default(),
                    "terminal",
                    OverrideReason {
                        code: Some("other"),
                        text: Some("typed words"),
                    },
                )
            })
            .collect()
    }

    /// Whether each record in each request `received` holds has reason text.
    fn reason_texts(received: &Received) -> Vec<Vec<bool>> {
        received
            .lock()
            .unwrap()
            .iter()
            .map(|body| {
                collector::ExportLogsServiceRequest::decode(body.as_slice())
                    .unwrap()
                    .resource_logs[0]
                    .scope_logs[0]
                    .log_records
                    .iter()
                    .map(|record| record.attributes.iter().any(|kv| kv.key == REASON_TEXT))
                    .collect()
            })
            .collect()
    }

    /// Typed reason text goes only in a request carrying the token. Records
    /// from signed-out runs, or from another organization's sign-in, reach
    /// neither the endpoint nor the file sink with it, and keep their code.
    #[tokio::test]
    async fn test_reason_text_goes_only_with_the_token() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (home, _api) = isolated(&server.url());
        let (signed, signed_bodies) = logs(&mut server, Some("Bearer token-a"), 200, 1).await;
        let (unsigned, unsigned_bodies) = logs(&mut server, None, 200, 1).await;
        let (outputs, _) = at(&server);
        let file = home.path().join("otlp.jsonl");
        let config = config(outputs.endpoint.as_deref(), Some(file.to_str().unwrap()));

        spool(&outputs, &overrides("before", 2));
        save(&signed_in(
            "org-b",
            "token-b",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &overrides("org-b", 1));
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &overrides("org-a", 2));

        flush(&config).await;

        signed.assert_async().await;
        unsigned.assert_async().await;
        assert_eq!(refs(&signed_bodies), [adr_refs("org-a", 2)]);
        assert_eq!(reason_texts(&signed_bodies), [vec![true; 2]]);
        let mut rest = adr_refs("before", 2);
        rest.extend(adr_refs("org-b", 1));
        assert_eq!(refs(&unsigned_bodies), [rest]);
        assert_eq!(reason_texts(&unsigned_bodies), [vec![false; 3]]);
        let written = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains(REASON_TEXT) && lines[0].contains("typed words"));
        assert!(!lines[1].contains(REASON_TEXT) && !lines[1].contains("typed words"));
        assert_eq!(lines[1].matches("\"other\"").count(), 3, "{}", lines[1]);
    }

    /// Recorded signed out, the text never reaches the spool, since no
    /// request will carry the token for it. Signed in, it waits there.
    #[test]
    fn test_reason_text_is_spooled_only_under_a_sign_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let (home, _api) = isolated("https://api.example.test");
        let outputs = Outputs {
            endpoint: Some("https://api.example.test/v1/logs".to_string()),
            file: None,
        };
        let spool_file = home.path().join("otlp-logs-spool.jsonl");

        spool(&outputs, &overrides("out", 1));
        let signed_out = std::fs::read_to_string(&spool_file).unwrap();
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &overrides("in", 1));
        let both = std::fs::read_to_string(&spool_file).unwrap();

        assert!(!signed_out.contains(REASON_TEXT), "{signed_out}");
        assert!(signed_out.contains("\"other\""), "{signed_out}");
        assert_eq!(both.matches(REASON_TEXT).count(), 1, "{both}");
    }

    /// A session end's token totals go out as lists in model order, and only
    /// spooled under a sign-in; the rest of the end is spooled either way.
    #[test]
    fn test_session_usage_is_spooled_only_under_a_sign_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let (home, _api) = isolated("https://api.example.test");
        let outputs = Outputs {
            endpoint: Some("https://api.example.test/v1/logs".to_string()),
            file: None,
        };
        let spool_file = home.path().join("otlp-logs-spool.jsonl");
        let model = |model: &str, n: u64| ModelTokens {
            model: model.to_string(),
            input: n,
            output: n + 1,
            cache_read: n + 2,
            cache_write: u64::MAX,
        };
        let usage = SessionUsage {
            source: "messages",
            models: vec![model("claude-haiku", 1), model("claude-opus", 10)],
        };
        let ended = origin(None).session_ended("session-1", "other", false, Some(&usage));
        let attrs = record_json(&ended)["attributes"].clone();
        let value = |key: &str| {
            attrs
                .as_array()
                .unwrap()
                .iter()
                .find(|kv| kv["key"] == key)
                .unwrap()["value"]
                .clone()
        };
        let ints = |key: &str| -> Vec<Value> {
            value(key)["arrayValue"]["values"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["intValue"].clone())
                .collect()
        };
        assert_eq!(value(USAGE_SOURCE)["stringValue"], "messages");
        assert_eq!(
            value(USAGE_MODELS)["arrayValue"]["values"],
            serde_json::json!([{"stringValue": "claude-haiku"}, {"stringValue": "claude-opus"}])
        );
        assert_eq!(ints(USAGE_INPUT), ["1", "10"]);
        assert_eq!(ints(USAGE_OUTPUT), ["2", "11"]);
        assert_eq!(ints(USAGE_CACHE_READ), ["3", "12"]);
        assert_eq!(
            ints(USAGE_CACHE_WRITE),
            [i64::MAX.to_string(), i64::MAX.to_string()]
        );
        assert!(ended.to_proto().is_some());

        spool(&outputs, std::slice::from_ref(&ended));
        let signed_out = std::fs::read_to_string(&spool_file).unwrap();
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &[ended]);
        let both = std::fs::read_to_string(&spool_file).unwrap();

        assert!(!signed_out.contains("actual.usage."), "{signed_out}");
        assert!(
            signed_out.contains("actual.session.end_reason"),
            "{signed_out}"
        );
        for key in [
            USAGE_SOURCE,
            USAGE_MODELS,
            USAGE_INPUT,
            USAGE_OUTPUT,
            USAGE_CACHE_READ,
            USAGE_CACHE_WRITE,
        ] {
            assert_eq!(both.matches(key).count(), 1, "{key}: {both}");
        }
    }

    fn reported_record(file_path: Option<&str>) -> LogRecord {
        let ids = ids(&["adr-1"]);
        origin(None).reported(
            "session-1",
            &AdrReport {
                adr: Some(("grp-1", &ids)),
                turn: 3,
                check_action_id: "check-1",
                evidence: "verified",
                reason: None,
                anchor: "diff",
                file_path,
            },
        )
    }

    /// A report's attributes, and the file path only a request carrying the
    /// token keeps: a signed-out copy drops it and nothing else.
    #[test]
    fn test_a_reported_record_keeps_its_file_path_only_signed_in() {
        let built = reported_record(Some("src/orders.rs"));
        let record = serde_json::to_value(&built).unwrap();
        assert_eq!(record["eventName"], ADR_REPORTED);
        let keys: Vec<&str> = record["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kv| kv["key"].as_str().unwrap())
            .collect();
        assert_eq!(
            keys[9..],
            [
                "actual.adr.ref",
                "actual.adr.ids",
                "actual.turn.index",
                "actual.report.check_action_id",
                "actual.report.evidence",
                "actual.report.evidence_reason",
                "actual.report.anchor",
                REPORT_FILE_PATH,
            ]
        );
        let signed_out = serde_json::to_value(built.signed_out()).unwrap();
        let mut expected = record.clone();
        expected["attributes"].as_array_mut().unwrap().pop();
        assert_eq!(signed_out, expected);
        let plan = serde_json::to_string(&reported_record(None)).unwrap();
        assert!(!plan.contains(REPORT_FILE_PATH), "{plan}");
        let unknown =
            serde_json::to_string(&origin(None).reported("s", &AdrReport::default())).unwrap();
        assert!(
            unknown.contains(r#"{"key":"actual.adr.ref","value":{"stringValue":""}}"#),
            "{unknown}"
        );
    }

    /// Recorded signed out, a report's file path never reaches the spool.
    #[test]
    fn test_a_reported_file_path_is_spooled_only_under_a_sign_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let (home, _api) = isolated("https://api.example.test");
        let outputs = Outputs {
            endpoint: Some("https://api.example.test/v1/logs".to_string()),
            file: None,
        };
        let spool_file = home.path().join("otlp-logs-spool.jsonl");
        spool(&outputs, &[reported_record(Some("src/out.rs"))]);
        let signed_out = std::fs::read_to_string(&spool_file).unwrap();
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &[reported_record(Some("src/in.rs"))]);
        let both = std::fs::read_to_string(&spool_file).unwrap();
        assert!(!signed_out.contains(REPORT_FILE_PATH), "{signed_out}");
        assert!(
            signed_out.contains("actual.report.evidence"),
            "{signed_out}"
        );
        assert!(
            both.contains("src/in.rs") && !both.contains("src/out.rs"),
            "{both}"
        );
    }

    /// Signed in, a custom endpoint still never gets the text: it never gets
    /// the token.
    #[tokio::test]
    async fn test_a_custom_endpoint_never_gets_reason_text() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let api = mockito::Server::new_async().await;
        let mut custom = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&api.url());
        let (unsigned, bodies) = logs(&mut custom, None, 200, 1).await;
        let (outputs, config) = at(&custom);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &overrides("a", 2));

        flush(&config).await;

        unsigned.assert_async().await;
        assert_eq!(reason_texts(&bodies), [vec![false; 2]]);
    }

    /// A 401 resends the batch signed out, so without the text.
    #[tokio::test]
    async fn test_a_refused_token_resends_without_reason_text() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let (signed, signed_bodies) = logs(&mut server, Some("Bearer token-a"), 401, 1).await;
        let (unsigned, unsigned_bodies) = logs(&mut server, None, 200, 1).await;
        let (outputs, config) = at(&server);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &overrides("a", 2));

        flush(&config).await;

        signed.assert_async().await;
        unsigned.assert_async().await;
        assert_eq!(reason_texts(&signed_bodies), [vec![true; 2]]);
        assert_eq!(reason_texts(&unsigned_bodies), [vec![false; 2]]);
        assert_eq!(refs(&unsigned_bodies), [adr_refs("a", 2)]);
    }

    /// Every other final answer to a signed request stays final: nothing is
    /// sent again.
    #[tokio::test]
    async fn test_other_refusals_of_a_signed_request_are_final() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let (outputs, config) = at(&server);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        let (unsigned, _) = logs(&mut server, None, 200, 0).await;

        for status in [400, 403, 404, 413, 500, 307] {
            let (signed, _) = logs(&mut server, Some("Bearer token-a"), status, 1).await;
            spool(&outputs, &adrs("a", 2));

            flush(&config).await;

            signed.assert_async().await;
            signed.remove_async().await;
            assert!(OTLP_LOGS.is_empty(), "{status}");
        }
        unsigned.assert_async().await;
    }

    /// A sign-in within a minute of expiry is renewed and saved before the
    /// upload, and the renewed token goes. One with longer left is sent as it
    /// is.
    #[tokio::test]
    async fn test_an_expiring_sign_in_is_renewed_before_the_upload() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let token = server
            .mock("POST", "/api/oauth/token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(rotated("token-new"))
            .expect(1)
            .create_async()
            .await;
        let (renewed, _) = logs(&mut server, Some("Bearer token-new"), 200, 2).await;
        let (outputs, config) = at(&server);
        save(&signed_in(
            "org-a",
            "token-old",
            ChronoDuration::seconds(30),
            Some(server.url()),
        ));
        spool(&outputs, &adrs("a", 2));

        flush(&config).await;

        let saved = store::load().unwrap().unwrap();
        assert_eq!(saved.access_token, "token-new");
        assert_eq!(saved.refresh_token, "token-new-refresh");

        // Two minutes left: no renewal, and the saved token goes as it is.
        let mut later = saved;
        later.expires_at = Some(chrono::Utc::now() + ChronoDuration::minutes(2));
        save(&later);
        spool(&outputs, &adrs("a", 2));
        flush(&config).await;

        token.assert_async().await;
        renewed.assert_async().await;
    }

    /// A renewal the server refuses sends the upload signed out and leaves the
    /// stored sign-in for the next command to report.
    #[tokio::test]
    async fn test_a_refused_renewal_sends_the_upload_signed_out() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let _token = server
            .mock("POST", "/api/oauth/token")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":"invalid_grant"}"#)
            .create_async()
            .await;
        let (unsigned, received) = logs(&mut server, None, 200, 1).await;
        let (outputs, config) = at(&server);
        let stale = signed_in(
            "org-a",
            "token-a",
            ChronoDuration::seconds(30),
            Some(server.url()),
        );
        save(&stale);
        spool(&outputs, &adrs("a", 2));

        flush(&config).await;

        unsigned.assert_async().await;
        assert_eq!(refs(&received), [adr_refs("a", 2)]);
        assert_eq!(store::load().unwrap(), Some(stale));
    }

    /// Records bound for Actual's API are spooled with the sign-in's stamp
    /// beside the record, which is otherwise the line it always was. Others
    /// carry none.
    #[test]
    fn test_spool_stamps_records_bound_for_actual_api() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let (_home, _api) = isolated("https://api.example.com");
        let creds = signed_in("org-a", "token-a", ChronoDuration::hours(1), None);
        save(&creds);
        let records = adrs("a", 1);
        let to_api = Outputs {
            endpoint: Some("https://api.example.com/v1/logs".to_string()),
            file: None,
        };

        spool(&to_api, &records);
        spool(&no_outputs(), &records);

        let taken = OTLP_LOGS.take(usize::MAX);
        let mut stamped: Value = serde_json::from_str(&taken[0]).unwrap();
        let stamp = stamped.as_object_mut().unwrap().remove("actualSignIn");
        assert_eq!(
            stamp,
            Some(Value::String(crate::telemetry::sign_in::stamp(&creds)))
        );
        assert_eq!(stamped, record_json(&records[0]));
        assert_eq!(taken[1], lines(&records)[0]);
        let parsed = super::records(&taken);
        assert_eq!(
            parsed[0].sign_in.as_deref(),
            stamp.as_ref().and_then(Value::as_str)
        );
        assert_eq!(parsed[1].sign_in, None);
    }

    // ── the `actual adr` events ─────────────────────────────────────────

    /// One event of each `actual adr` kind, the review and create ones
    /// naming decision `id`.
    fn adr_events(id: &str) -> Vec<LogRecord> {
        let origin = origin(None);
        let run = AdrRun {
            outcome: "succeeded",
            exit_code: 0,
            interactive: false,
            duration: Duration::from_millis(5),
        };
        let decision = ReviewedDecision {
            pathway: "cloud",
            id: Some(id),
            prior_status: Some("draft"),
            grouped: true,
            group_rows: 2,
        };
        let created = CreatedDecision {
            target: "cloud",
            source: "flags",
            status: "accepted",
            policies: 1,
            partial: false,
            id: Some(id),
        };
        vec![
            origin.adr_discovered(CheckCounts::default(), run),
            origin.adr_reviewed("accept", decision, run),
            origin.adr_created(created, run),
            origin.adr_surveyed(SurveyCounts::default(), run),
            origin.adr_normalized(NormalizeCounts::default(), run),
        ]
    }

    /// Each record in each request `received` holds, as its event name and
    /// its decision id, if it carries one.
    fn adr_events_received(received: &Received) -> Vec<Vec<(String, Option<String>)>> {
        received
            .lock()
            .unwrap()
            .iter()
            .map(|body| {
                collector::ExportLogsServiceRequest::decode(body.as_slice())
                    .unwrap()
                    .resource_logs[0]
                    .scope_logs[0]
                    .log_records
                    .iter()
                    .map(|record| {
                        let id = record
                            .attributes
                            .iter()
                            .find(|kv| kv.key == DECISION_ID)
                            .map(|kv| string(kv.value.as_ref()).to_string());
                        (record.event_name.clone(), id)
                    })
                    .collect()
            })
            .collect()
    }

    /// The events carry the same attributes signed in or out, except the
    /// decision id, which a signed-out copy leaves out.
    #[test]
    fn test_adr_events_name_a_decision_only_signed_in() {
        let events = adr_events("d-1");
        let keys = |record: &LogRecord| -> Vec<String> {
            record.attributes.iter().map(|kv| kv.key.clone()).collect()
        };
        assert_eq!(events[0].event_name, ADR_DISCOVERED);
        assert_eq!(events[1].event_name, ADR_REVIEWED);
        assert_ne!(ADR_DISCOVERED, ADR_DETECTED);
        assert_ne!(ADR_REVIEWED, ADR_DETECTED);
        assert_eq!(events[2].event_name, ADR_CREATED);
        assert_eq!(events[3].event_name, ADR_SURVEYED);
        assert_eq!(events[4].event_name, ADR_NORMALIZED);
        for event in [&events[0], &events[3], &events[4]] {
            assert_eq!(keys(event), keys(&event.clone().signed_out()));
        }
        for event in &events[1..3] {
            let signed_in = keys(event);
            let signed_out = keys(&event.clone().signed_out());
            assert!(signed_in.iter().any(|key| key == DECISION_ID));
            assert_eq!(
                signed_in
                    .into_iter()
                    .filter(|key| key != DECISION_ID)
                    .collect::<Vec<_>>(),
                signed_out
            );
        }
    }

    /// Recorded signed out, no event gets a stamp and the review and create
    /// events are spooled without their decision id. Recorded signed in, all
    /// are stamped and the id waits in the spool.
    #[test]
    fn test_adr_events_are_spooled_with_the_sign_in_they_were_recorded_under() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let (_home, _api) = isolated("https://api.example.test");
        let outputs = Outputs {
            endpoint: Some("https://api.example.test/v1/logs".to_string()),
            file: None,
        };
        let creds = signed_in("org-a", "token-a", ChronoDuration::hours(1), None);

        spool(&outputs, &adr_events("out-1"));
        save(&creds);
        spool(&outputs, &adr_events("in-1"));

        let spooled = records(&OTLP_LOGS.take(usize::MAX));
        let stamp = crate::telemetry::sign_in::stamp(&creds);
        let seen: Vec<(Option<&str>, &str, bool)> = spooled
            .iter()
            .map(|line| {
                (
                    line.sign_in.as_deref(),
                    line.record.event_name.as_str(),
                    line.record
                        .attributes
                        .iter()
                        .any(|kv| kv.key == DECISION_ID),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (None, ADR_DISCOVERED, false),
                (None, ADR_REVIEWED, false),
                (None, ADR_CREATED, false),
                (None, ADR_SURVEYED, false),
                (None, ADR_NORMALIZED, false),
                (Some(stamp.as_str()), ADR_DISCOVERED, false),
                (Some(stamp.as_str()), ADR_REVIEWED, true),
                (Some(stamp.as_str()), ADR_CREATED, true),
                (Some(stamp.as_str()), ADR_SURVEYED, false),
                (Some(stamp.as_str()), ADR_NORMALIZED, false),
            ]
        );
    }

    /// The events recorded under the current sign-in go with its token and
    /// name the decision. Those recorded signed out go without it, and the
    /// review and create events among them name none.
    #[tokio::test]
    async fn test_adr_events_go_with_the_token_only_when_recorded_signed_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (_home, _api) = isolated(&server.url());
        let (signed, signed_bodies) = logs(&mut server, Some("Bearer token-a"), 200, 1).await;
        let (unsigned, unsigned_bodies) = logs(&mut server, None, 200, 1).await;
        let (outputs, config) = at(&server);

        spool(&outputs, &adr_events("out-1"));
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &adr_events("in-1"));

        flush(&config).await;

        signed.assert_async().await;
        unsigned.assert_async().await;
        assert_eq!(
            adr_events_received(&signed_bodies),
            [vec![
                (ADR_DISCOVERED.to_string(), None),
                (ADR_REVIEWED.to_string(), Some("in-1".to_string())),
                (ADR_CREATED.to_string(), Some("in-1".to_string())),
                (ADR_SURVEYED.to_string(), None),
                (ADR_NORMALIZED.to_string(), None),
            ]]
        );
        assert_eq!(
            adr_events_received(&unsigned_bodies),
            [vec![
                (ADR_DISCOVERED.to_string(), None),
                (ADR_REVIEWED.to_string(), None),
                (ADR_CREATED.to_string(), None),
                (ADR_SURVEYED.to_string(), None),
                (ADR_NORMALIZED.to_string(), None),
            ]]
        );
    }

    // ── telemetry debug mode ────────────────────────────────────────────

    use crate::telemetry::debug::tests::{debug_on, logged};

    /// The lines logged at `stage`.
    fn at_stage(lines: &[Value], stage: &str) -> Vec<Value> {
        lines
            .iter()
            .filter(|line| line["stage"] == stage)
            .cloned()
            .collect()
    }

    /// The spool's lines as the endpoint gets their records: without the
    /// sign-in stamp.
    fn spooled_records(home: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(home.join("otlp-logs-spool.jsonl"))
            .unwrap()
            .lines()
            .map(|line| {
                let mut record: Value = serde_json::from_str(line).unwrap();
                record.as_object_mut().unwrap().remove("actualSignIn");
                record
            })
            .collect()
    }

    /// Signed in and opted in: each record is logged as queued exactly as the
    /// spool holds it, and the request as sent exactly as the endpoint got it,
    /// both in the signed-in form with the account they're tied to. The token
    /// goes in the request's header and nowhere in the log.
    #[tokio::test]
    async fn test_debug_mode_logs_a_signed_in_upload_as_sent_without_the_token() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (home, _api) = isolated(&server.url());
        let _debug = debug_on(home.path(), "signed-in");
        let (signed, received) = logs(&mut server, Some("Bearer tok-SECRET-123"), 200, 1).await;
        let (outputs, config) = at(&server);
        save(&signed_in(
            "org-a",
            "tok-SECRET-123",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &overrides("a", 2));
        let spooled = spooled_records(home.path());

        flush(&config).await;

        signed.assert_async().await;
        let lines = logged("signed-in");
        let queued = at_stage(&lines, "queued");
        assert_eq!(queued.len(), 2);
        for (line, record) in queued.iter().zip(&spooled) {
            assert_eq!(&line["event"], record);
            assert_eq!(line["auth"], "signed_in");
            assert_eq!(line["stream"], "otlp");
            assert_eq!(
                line["local_only"],
                serde_json::json!({"account": "dev@example.com", "org": "org-a"})
            );
        }
        let sent = at_stage(&lines, "sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["auth"], "signed_in");
        assert_eq!(sent[0]["authorization"], debug::BEARER);
        assert_eq!(sent[0]["to"], outputs.endpoint.clone().unwrap());
        let body = received.lock().unwrap()[0].clone();
        let request = collector::ExportLogsServiceRequest::decode(body.as_slice()).unwrap();
        assert_eq!(official_json(&request, &sent[0]["event"]), sent[0]["event"]);
        // The signed-in form keeps the typed reason text the request carried.
        assert!(sent[0]["event"].to_string().contains(REASON_TEXT));
        let raw = std::fs::read_to_string(debug::path_for("signed-in").unwrap()).unwrap();
        assert!(!raw.contains("tok-SECRET-123"));
        assert!(!raw.contains("actualSignIn"));
    }

    /// Signed out: the pseudonymized form, as on the wire, with no account and
    /// no bearer, and one sent line for each request the endpoint received.
    #[tokio::test]
    async fn test_debug_mode_logs_a_signed_out_upload_as_on_the_wire() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (home, _api) = isolated(&server.url());
        let _debug = debug_on(home.path(), "signed-out");
        let (unsigned, received) = logs(&mut server, None, 200, 2).await;
        let (outputs, config) = at(&server);
        spool(&outputs, &overrides("a", 150));
        let spooled = spooled_records(home.path());

        flush(&config).await;

        unsigned.assert_async().await;
        let lines = logged("signed-out");
        let queued = at_stage(&lines, "queued");
        assert_eq!(queued.len(), 150);
        for (line, record) in queued.iter().zip(&spooled) {
            assert_eq!(&line["event"], record);
            assert_eq!(line["auth"], "signed_out");
            assert!(line.get("local_only").is_none());
            assert!(!line["event"].to_string().contains(REASON_TEXT));
        }
        let sent = at_stage(&lines, "sent");
        let bodies = received.lock().unwrap().clone();
        assert_eq!(sent.len(), bodies.len());
        for (line, body) in sent.iter().zip(&bodies) {
            let request = collector::ExportLogsServiceRequest::decode(body.as_slice()).unwrap();
            assert_eq!(official_json(&request, &line["event"]), line["event"]);
            assert_eq!(line["auth"], "signed_out");
            assert!(line.get("authorization").is_none());
        }
    }

    /// A refusal is logged with its status, and a 401 to a signed request
    /// logs the refusal and then the signed-out resend.
    #[tokio::test]
    async fn test_debug_mode_logs_refusals_and_the_signed_out_resend() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (home, _api) = isolated(&server.url());
        let _debug = debug_on(home.path(), "refused");
        let (signed, _) = logs(&mut server, Some("Bearer token-a"), 401, 1).await;
        let (unsigned, _) = logs(&mut server, None, 400, 1).await;
        let (outputs, config) = at(&server);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &adrs("a", 1));

        flush(&config).await;

        signed.assert_async().await;
        unsigned.assert_async().await;
        let refused = at_stage(&logged("refused"), "refused");
        assert_eq!(refused.len(), 2);
        assert_eq!(refused[0]["status"], 401);
        assert_eq!(refused[0]["auth"], "signed_in");
        assert_eq!(refused[0]["authorization"], debug::BEARER);
        assert_eq!(refused[1]["status"], 400);
        assert_eq!(refused[1]["auth"], "signed_out");
        assert!(refused[1].get("authorization").is_none());
    }

    /// Records the uploader took out and then couldn't deliver in its budget
    /// are dropped: they left the spool and reached nobody.
    #[tokio::test]
    async fn test_debug_mode_logs_a_request_with_no_answer_as_dropped() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _debug = debug_on(home.path(), "dropped");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1/logs", listener.local_addr().unwrap());
        spool(&no_outputs(), &adrs("a", 1));

        flush_within(&config(Some(&endpoint), None), Duration::from_millis(300)).await;

        let lines = logged("dropped");
        let dropped = at_stage(&lines, "dropped");
        assert_eq!(dropped.len(), 1, "{lines:?}");
        assert_eq!(dropped[0]["to"], endpoint);
        drop(listener);
    }

    /// With only a file sink, the request is sent to the file.
    #[tokio::test]
    async fn test_debug_mode_logs_a_file_only_upload_as_sent_to_the_file() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _debug = debug_on(home.path(), "file-only");
        let file = home.path().join("otlp.jsonl");
        spool(&no_outputs(), &adrs("a", 1));

        flush(&config(None, Some(file.to_str().unwrap()))).await;

        let sent = at_stage(&logged("file-only"), "sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["to"], format!("file:{}", file.display()));
        let written: Value =
            serde_json::from_str(std::fs::read_to_string(&file).unwrap().trim()).unwrap();
        assert_eq!(sent[0]["event"], written);
    }

    /// A file sink that can't be written is not sent to: with only that sink,
    /// the request is dropped and names the file it missed.
    #[tokio::test]
    async fn test_debug_mode_logs_a_failed_file_write_as_dropped() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _debug = debug_on(home.path(), "file-failed");
        let file = home.path().join("missing").join("otlp.jsonl");
        spool(&no_outputs(), &adrs("a", 1));

        flush(&config(None, Some(file.to_str().unwrap()))).await;

        assert!(!file.exists());
        let lines = logged("file-failed");
        assert!(at_stage(&lines, "sent").is_empty(), "{lines:?}");
        let dropped = at_stage(&lines, "dropped");
        assert_eq!(dropped.len(), 1, "{lines:?}");
        assert_eq!(dropped[0]["to"], format!("file:{}", file.display()));
    }

    /// When the signed request is dropped, the signed-out request the upload
    /// had already taken from the spool is dropped with it, and says so.
    #[tokio::test]
    async fn test_debug_mode_logs_the_request_after_a_dropped_one_as_dropped() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (home, _api) = isolated(&server.url());
        let _debug = debug_on(home.path(), "abandoned");
        let (signed, _) = logs(&mut server, Some("Bearer token-a"), 503, 1).await;
        let (unsigned, _) = logs(&mut server, None, 200, 0).await;
        let (outputs, config) = at(&server);
        spool(&outputs, &adrs("before", 2));
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        spool(&outputs, &adrs("org-a", 1));

        flush_within(&config, Duration::from_millis(200)).await;

        signed.assert_async().await;
        unsigned.assert_async().await;
        assert!(OTLP_LOGS.is_empty());
        let lines = logged("abandoned");
        assert!(at_stage(&lines, "sent").is_empty(), "{lines:?}");
        let dropped = at_stage(&lines, "dropped");
        assert_eq!(dropped.len(), 2, "{lines:?}");
        assert_eq!(dropped[0]["auth"], "signed_in");
        assert_eq!(dropped[1]["auth"], "signed_out");
        assert!(dropped[1].get("authorization").is_none());
        assert_eq!(dropped[1]["to"], outputs.endpoint.clone().unwrap());
        let event = dropped[1]["event"].to_string();
        assert!(adr_refs("before", 2).iter().all(|adr| event.contains(adr)));
    }

    /// A spool line the uploader can't read leaves the spool unsent, and is
    /// logged as dropped.
    #[tokio::test]
    async fn test_debug_mode_logs_an_unreadable_spool_line_as_dropped() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _debug = debug_on(home.path(), "unreadable");
        OTLP_LOGS
            .append_lines(&["not json".to_string(), "[1, 2]".to_string()])
            .unwrap();
        spool(&no_outputs(), &adrs("a", 1));
        let file = home.path().join("otlp.jsonl");

        flush(&config(None, Some(file.to_str().unwrap()))).await;

        let lines = logged("unreadable");
        assert_eq!(at_stage(&lines, "queued").len(), 3);
        assert_eq!(at_stage(&lines, "sent").len(), 1);
        let dropped = at_stage(&lines, "dropped");
        assert_eq!(dropped.len(), 2, "{lines:?}");
        assert!(dropped[0].get("event").is_none());
        assert_eq!(dropped[1]["event"], serde_json::json!([1, 2]));
    }

    /// Telemetry off: the records are built in the form the current sign-in
    /// would send, logged as not sent, and never spooled or sent.
    #[tokio::test]
    async fn test_debug_mode_holds_back_records_in_the_form_they_would_go_in() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let mut server = mockito::Server::new_async().await;
        let (home, _api) = isolated(&server.url());
        let _debug = debug_on(home.path(), "held");
        let (nothing, _) = logs(&mut server, None, 200, 0).await;
        let (outputs, _) = at(&server);
        save(&signed_in(
            "org-a",
            "token-a",
            ChronoDuration::hours(1),
            None,
        ));
        let records = overrides("a", 2);
        let would_spool: Vec<Value> = spool_lines(&outputs, &records)
            .iter()
            .map(|line| {
                let mut record: Value = serde_json::from_str(line).unwrap();
                record.as_object_mut().unwrap().remove("actualSignIn");
                record
            })
            .collect();

        hold_back(&outputs, &records);

        nothing.assert_async().await;
        assert!(OTLP_LOGS.is_empty());
        let lines = logged("held");
        assert_eq!(lines.len(), 2);
        for (line, record) in lines.iter().zip(&would_spool) {
            assert_eq!(line["stage"], "not_sent");
            assert_eq!(line["sent"], false);
            assert_eq!(line["reason"], "telemetry_off");
            assert_eq!(line["auth"], "signed_in");
            assert_eq!(&line["event"], record);
            assert!(line["event"].to_string().contains(REASON_TEXT));
        }
    }

    /// Outside debug mode the uploader writes no log at all.
    #[tokio::test]
    async fn test_without_debug_mode_the_uploader_logs_nothing() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = clear_env();
        let home = tempdir().unwrap();
        let _debug = debug_on(home.path(), "quiet");
        let _off = EnvGuard::remove(debug::ENV);
        let file = home.path().join("otlp.jsonl");
        spool(&no_outputs(), &adrs("a", 1));

        flush(&config(None, Some(file.to_str().unwrap()))).await;

        assert!(file.exists());
        assert!(!home.path().join("telemetry-debug").exists());
    }
}
