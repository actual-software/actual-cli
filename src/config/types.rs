use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::analysis::types::RepoAnalysis;
use crate::generation::OutputFormat;
use crate::tailoring::types::TailoringOutput;

/// Default API endpoint URL.
pub const DEFAULT_API_URL: &str = "https://api-service.api.prod.actual.ai";

/// Default batch size for ADR tailoring.
pub const DEFAULT_BATCH_SIZE: usize = 15;

/// Default maximum concurrent projects during tailoring.
pub const DEFAULT_CONCURRENCY: usize = 10;

/// Default per-project tailoring timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;

/// Default model for Claude/Anthropic-based runners.
pub const DEFAULT_MODEL: &str = "claude-sonnet-4-6";

/// Default model for OpenAI-based runners (openai-api).
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-5.2";

/// Maximum age of a cached value before it is considered stale (7 days).
pub const CACHE_TTL_DAYS: i64 = 7;

/// Maximum serialized size of a cached value in bytes (10 MiB).
pub const CACHE_MAX_SIZE_BYTES: usize = 10 * 1024 * 1024;

fn default_api_url() -> Option<String> {
    Some(DEFAULT_API_URL.to_string())
}

/// Top-level configuration for the actual CLI.
///
/// Stored as YAML at `~/.actualai/actual/config.yaml`.
/// All fields are optional; missing fields use sensible defaults.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Config {
    /// API endpoint URL.
    #[serde(default = "default_api_url", skip_serializing_if = "Option::is_none")]
    pub api_url: Option<String>,

    /// Default model used by ALL runners (e.g. "sonnet", "haiku", "opus", "gpt-5", "gpt-5.2").
    ///
    /// The runner is automatically inferred from the model name, so a single
    /// `model` key covers Claude-based runners (`claude-cli`, `anthropic-api`) and
    /// OpenAI-based runners (`openai-api`, `codex-cli`) alike.
    /// The `--model` CLI flag overrides this value.
    ///
    /// The `cursor_model` YAML key is accepted as an alias for backward compatibility
    /// with configs written before `cursor_model` was removed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "cursor_model"
    )]
    pub model: Option<String>,

    /// Categories to always include.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_categories: Option<Vec<String>>,

    /// Categories to always exclude.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_categories: Option<Vec<String>>,

    /// Whether to include general (language-agnostic) ADRs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_general: Option<bool>,

    /// Maximum number of ADRs to return per framework.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_framework: Option<u32>,

    /// Maximum budget per tailoring invocation (USD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_budget_usd: Option<f64>,

    /// Batch size for ADR tailoring (default: 15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<usize>,

    /// Max concurrent projects during tailoring (default: 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,

    /// Per-project tailoring timeout in seconds (default: 600).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_timeout_secs: Option<u64>,

    /// Output file format (default: `claude-md`).
    ///
    /// Supported values:
    /// - `claude-md`    — write `CLAUDE.md` (Claude Code)
    /// - `agents-md`    — write `AGENTS.md` (Codex CLI)
    /// - `cursor-rules` — write `.cursor/rules/actual-policies.mdc` (Cursor IDE)
    ///
    /// Set via CLI: `actual adr-bot --output-format agents-md`
    /// Set persistently: `actual config set output_format agents-md`
    ///
    /// Only one format is active per run.  Teams that need multiple output
    /// files (e.g., both `CLAUDE.md` and `AGENTS.md`) should run `actual adr-bot`
    /// twice with different `--output-format` values, or configure separate CI
    /// jobs.  A future `output_formats: Vec<String>` field may be added to
    /// support this natively; if so, `output_format` (singular) will be read
    /// with a deprecation warning and users will be asked to migrate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_format: Option<OutputFormat>,

    /// Telemetry settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetryConfig>,

    /// Rejected ADR IDs per repo (keyed by SHA-256 of origin URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_adrs: Option<HashMap<String, Vec<String>>>,

    /// Remembered `actual advisor` repo scope per repo (keyed by SHA-256 of
    /// origin URL, the same key `rejected_adrs` uses). See [`crate::config::sticky`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky_repo_scope: Option<HashMap<String, StickyScope>>,

    /// AI backend runner for tailoring (default: "claude-cli").
    ///
    /// Supported values: "claude-cli", "anthropic-api", "openai-api", "codex-cli", "cursor-cli"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,

    /// Fallback Anthropic API key (used when runner = "anthropic-api" and ANTHROPIC_API_KEY not set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_api_key: Option<String>,

    /// Fallback OpenAI API key (used when runner = "openai-api" and OPENAI_API_KEY not set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_api_key: Option<String>,

    /// Fallback Cursor API key (used when runner = "cursor-cli" and CURSOR_API_KEY not set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_api_key: Option<String>,

    /// Maximum number of agentic turns per tailoring invocation (default: 10).
    /// Only applies to the claude-cli runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,

    /// Maximum number of output tokens for the Anthropic API runner (default: 16384).
    ///
    /// Increase this if responses are being truncated for large repositories
    /// with many ADRs. Only applies to the `anthropic-api` runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,

    /// Score a rule document must reach before `rules select` will return it.
    ///
    /// Selection returns its cap whenever anything scored above zero, which on
    /// a file no rule really governs means returning the least bad few. This
    /// floor is what lets a selection answer "nothing". It is corpus-dependent
    /// — scores are sums of weighted 0..1 coverages, so a rule set with deeper
    /// verify paths scores higher throughout — hence configurable rather than
    /// a constant. This is the user-wide default; a repository's own floor
    /// (`rules_min_score_by_repo`) takes precedence, and `--min-score`
    /// overrides both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_min_score: Option<f64>,

    /// Per-repository `rules select` score floors (keyed by SHA-256 of origin
    /// URL, the same key `rejected_adrs` and `sticky_repo_scope` use). A floor
    /// fitted to one rule set does not transfer to another, so this takes
    /// precedence over the user-wide [`Config::rules_min_score`]. See
    /// [`crate::config::rules_floor`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_min_score_by_repo: Option<HashMap<String, f64>>,

    /// Update check settings. See [`crate::update_check`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_check: Option<UpdateCheckConfig>,

    /// The plugins' switches, for every host. See [`HooksConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<HooksConfig>,
}

/// Validate the score floor shared by CLI flags, config mutation and config
/// consumption.
///
/// Zero disables the floor. Negative and non-finite values are invalid; in
/// particular, comparing any document score with `NaN` would silently reject
/// every document.
pub(crate) fn validate_rules_min_score(value: f64) -> Result<f64, String> {
    if value < 0.0 || !value.is_finite() {
        return Err(format!(
            "rules_min_score must be a non-negative finite number, got {value}"
        ));
    }
    Ok(value)
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_url: default_api_url(),
            model: None,
            include_categories: None,
            exclude_categories: None,
            include_general: None,
            max_per_framework: None,
            max_budget_usd: None,
            batch_size: None,
            concurrency: None,
            invocation_timeout_secs: None,
            output_format: None,
            telemetry: None,
            rejected_adrs: None,
            sticky_repo_scope: None,
            runner: None,
            anthropic_api_key: None,
            openai_api_key: None,
            cursor_api_key: None,
            max_turns: None,
            max_tokens: None,
            rules_min_score: None,
            rules_min_score_by_repo: None,
            update_check: None,
            hooks: None,
        }
    }
}

/// Update check configuration.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct UpdateCheckConfig {
    /// Whether the CLI may ask the npm registry for its latest version
    /// (default: true, opt-out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// The switches `actual hook` honours in every host, including hosts with no
/// settings form. An `ACTUAL_*` variable wins either way; otherwise `false`
/// here, like a plugin's own setting saved as off, switches a check off, and
/// `unattended: true` turns unattended mode on.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct HooksConfig {
    /// Every hook (`ACTUAL_HOOKS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The plan check (`ACTUAL_PLAN_CHECK`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_check: Option<bool>,
    /// The check of each turn's changes (`ACTUAL_IMPL_CHECK`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impl_check: Option<bool>,
    /// Briefing the rules on files read (`ACTUAL_RULES_BRIEF_READS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_reads: Option<bool>,
    /// Briefing the rules on files written (`ACTUAL_RULES_BRIEF_WRITES`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_writes: Option<bool>,
    /// Approve plans for an agent nobody is watching (`ACTUAL_UNATTENDED`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended: Option<bool>,
    /// Whether an agent may override a rule itself (`ACTUAL_AGENT_OVERRIDES`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_overrides: Option<AgentOverrides>,
}

/// When an agent may override a rule that blocks its changes, from least to
/// most.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentOverrides {
    /// Only a person overrides.
    Never,
    /// In the modes where nobody approves the agent's actions.
    #[default]
    Auto,
    /// In every mode.
    Always,
}

impl std::str::FromStr for AgentOverrides {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "never" => Ok(Self::Never),
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            _ => Err(format!("expected auto, always or never, got \"{value}\"")),
        }
    }
}

impl std::fmt::Display for AgentOverrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Never => "never",
            Self::Auto => "auto",
            Self::Always => "always",
        })
    }
}

impl HooksConfig {
    /// The value the `ACTUAL_*` variable `name` takes from this config, as
    /// `actual hook` reads it, or `None` when the config leaves it alone.
    pub fn as_var(&self, name: &str) -> Option<&'static str> {
        let (value, turns_on) = match name {
            "ACTUAL_HOOKS" => (self.enabled, false),
            "ACTUAL_PLAN_CHECK" => (self.plan_check, false),
            "ACTUAL_IMPL_CHECK" => (self.impl_check, false),
            "ACTUAL_RULES_BRIEF_READS" => (self.brief_reads, false),
            "ACTUAL_RULES_BRIEF_WRITES" => (self.brief_writes, false),
            "ACTUAL_UNATTENDED" => (self.unattended, true),
            _ => return None,
        };
        // A switch that is on by default only turns off here, so a plugin
        // setting saved as off still counts; unattended mode only turns on.
        match (value?, turns_on) {
            (false, false) => Some("off"),
            (true, true) => Some("on"),
            _ => None,
        }
    }
}

/// A repository scope remembered for the `actual advisor` command, stored per
/// repo in [`Config::sticky_repo_scope`].
///
/// A stored entry with `repo_unique_id` set pins the advisor to that repo; an
/// entry with `repo_unique_id` `None` records an explicit org-level pin (the
/// user opted out of repo scoping). No entry at all means "not pinned" — the
/// advisor auto-detects from the git remote.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StickyScope {
    /// The pinned repo's unique id. `None` records an explicit org-level pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_unique_id: Option<String>,
    /// The pinned repo's `owner/name`, kept for display. Unused for an org pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
}

impl StickyScope {
    /// A pin to a specific connected repository.
    pub fn repo(repo_unique_id: impl Into<String>, qualified_name: Option<String>) -> Self {
        Self {
            repo_unique_id: Some(repo_unique_id.into()),
            qualified_name,
        }
    }

    /// An explicit org-level pin (opt out of repo scoping).
    pub fn org_level() -> Self {
        Self {
            repo_unique_id: None,
            qualified_name: None,
        }
    }
}

/// Telemetry configuration.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TelemetryConfig {
    /// Whether telemetry is enabled (default: true, opt-out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The OTLP/HTTP logs URL ADR, check and session-end events are sent to, used as-is.
    /// Unset, a release build sends them to `/v1/logs` on `api_url`, and a
    /// debug build sends nothing. `ACTUAL_OTLP_LOGS_ENDPOINT` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otlp_logs_endpoint: Option<String>,
    /// A local file each OTLP request body is appended to, one per line.
    /// Unset by default. `ACTUAL_OTLP_FILE` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otlp_file: Option<String>,
}

/// Validate an OTLP logs endpoint by the rule the API URL follows: HTTPS, or
/// plain HTTP only to a loopback host.
pub(crate) fn validate_otlp_logs_endpoint(value: &str) -> Result<(), String> {
    let https = url::Url::parse(value).is_ok_and(|url| url.scheme() == "https");
    if https || crate::net::is_loopback_http_url(value) {
        return Ok(());
    }
    Err(format!(
        "expected an https:// URL (http:// only to localhost, 127.0.0.1 or [::1]), got \"{value}\""
    ))
}

/// Validate the OTLP file sink. It must be absolute: the uploader is spawned
/// from a hook, whose working directory is whatever the agent last moved to.
pub(crate) fn validate_otlp_file(value: &str) -> Result<(), String> {
    if std::path::Path::new(value).is_absolute() {
        return Ok(());
    }
    Err(format!("expected an absolute path, got \"{value}\""))
}

/// Cached tailoring result, keyed by a hash of all tailoring inputs.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct CachedTailoring {
    /// SHA-256 hash of the composite tailoring inputs.
    pub cache_key: String,
    /// Repo path (for display/debugging).
    pub repo_path: String,
    /// The tailoring output (typed).
    pub tailoring: TailoringOutput,
    /// When the tailoring was performed.
    pub tailored_at: chrono::DateTime<chrono::Utc>,
}

impl CachedTailoring {
    /// Returns `true` if the cached entry has exceeded the 7-day TTL, or is
    /// dated in the future, as after the system clock moves back.
    pub fn is_expired(&self) -> bool {
        let age = chrono::Utc::now() - self.tailored_at;
        age < chrono::Duration::zero() || age >= chrono::Duration::days(CACHE_TTL_DAYS)
    }
}

/// Cached repository analysis result.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct CachedAnalysis {
    /// Path to the repository.
    pub repo_path: String,

    /// HEAD commit hash (`None` if not a git repo).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_commit: Option<String>,

    /// SHA-256 hash of the config fields that affect analysis results
    /// (`include_categories`, `exclude_categories`, `include_general`, `max_per_framework`).
    /// A missing value is treated as a cache miss so that caches created before this
    /// field existed are automatically invalidated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<String>,

    /// The typed repository analysis result.
    pub analysis: RepoAnalysis,

    /// When the analysis was performed.
    pub analyzed_at: chrono::DateTime<chrono::Utc>,
}

impl CachedAnalysis {
    /// Returns `true` if the cached entry has exceeded the 7-day TTL, or is
    /// dated in the future, as after the system clock moves back.
    pub fn is_expired(&self) -> bool {
        let age = chrono::Utc::now() - self.analyzed_at;
        age < chrono::Duration::zero() || age >= chrono::Duration::days(CACHE_TTL_DAYS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-trip test: create Config with values, serialize to YAML string, deserialize back, assert equality.
    #[test]
    fn test_round_trip_with_values() {
        let mut rejected = HashMap::new();
        rejected.insert(
            "abc123def456".to_string(),
            vec!["adr-001".to_string(), "adr-002".to_string()],
        );

        let config = Config {
            api_url: Some("https://api.example.com".to_string()),
            model: Some("sonnet".to_string()),
            include_categories: Some(vec!["testing".to_string(), "security".to_string()]),
            exclude_categories: Some(vec!["deprecated".to_string()]),
            include_general: Some(true),
            max_per_framework: Some(10),
            max_budget_usd: Some(0.50),
            batch_size: Some(20),
            concurrency: Some(5),
            invocation_timeout_secs: Some(300),
            telemetry: Some(TelemetryConfig {
                enabled: Some(false),
                ..Default::default()
            }),
            rejected_adrs: Some(rejected),
            sticky_repo_scope: None,
            output_format: None,
            runner: None,
            anthropic_api_key: None,
            openai_api_key: None,
            cursor_api_key: None,
            max_turns: Some(10),
            max_tokens: Some(32768),
            rules_min_score: Some(1.5),
            rules_min_score_by_repo: Some(HashMap::from([("repo-key".to_string(), 2.0)])),
            update_check: Some(UpdateCheckConfig {
                enabled: Some(false),
            }),
            hooks: Some(HooksConfig {
                impl_check: Some(false),
                unattended: Some(true),
                ..HooksConfig::default()
            }),
        };

        let yaml = crate::yaml::to_string(&config).expect("serialize to YAML");
        let deserialized: Config = crate::yaml::from_str(&yaml).expect("deserialize from YAML");
        assert_eq!(config, deserialized);
    }

    /// Default Config serializes to valid YAML.
    #[test]
    fn test_default_config_serializes_to_valid_yaml() {
        let config = Config::default();
        let yaml = crate::yaml::to_string(&config).expect("serialize default to YAML");
        let _parsed: Config = crate::yaml::from_str(&yaml).expect("deserialize default YAML");
    }

    /// Empty YAML `{}` deserializes to default Config.
    #[test]
    fn test_empty_yaml_deserializes_to_default() {
        let config: Config = crate::yaml::from_str("{}").expect("deserialize empty YAML");
        assert_eq!(config, Config::default());
    }

    /// Partial YAML (only some fields set) deserializes correctly with remaining fields as None.
    #[test]
    fn test_partial_yaml_deserializes_with_defaults() {
        let yaml = "model: opus\nbatch_size: 10\n";
        let config: Config = crate::yaml::from_str(yaml).expect("deserialize partial YAML");
        assert_eq!(config.model, Some("opus".to_string()));
        assert_eq!(config.batch_size, Some(10));
        assert_eq!(
            config.api_url,
            Some(DEFAULT_API_URL.to_string()),
            "api_url should default to DEFAULT_API_URL when not specified in YAML"
        );
        assert_eq!(config.telemetry, None);
        assert_eq!(config.concurrency, None);
    }

    /// Round-trip test: output_format = claude-md serializes and deserializes correctly.
    #[test]
    fn test_round_trip_output_format_claude_md() {
        let config = Config {
            output_format: Some(OutputFormat::ClaudeMd),
            ..Config::default()
        };
        let yaml = crate::yaml::to_string(&config).expect("serialize to YAML");
        assert!(
            yaml.contains("claude-md"),
            "YAML must contain 'claude-md': {yaml}"
        );
        let deserialized: Config = crate::yaml::from_str(&yaml).expect("deserialize from YAML");
        assert_eq!(config, deserialized);
    }

    /// Round-trip test: output_format = agents-md serializes and deserializes correctly.
    #[test]
    fn test_round_trip_output_format_agents_md() {
        let config = Config {
            output_format: Some(OutputFormat::AgentsMd),
            ..Config::default()
        };
        let yaml = crate::yaml::to_string(&config).expect("serialize to YAML");
        assert!(
            yaml.contains("agents-md"),
            "YAML must contain 'agents-md': {yaml}"
        );
        let deserialized: Config = crate::yaml::from_str(&yaml).expect("deserialize from YAML");
        assert_eq!(config, deserialized);
    }

    /// Round-trip test: output_format = cursor-rules serializes and deserializes correctly.
    #[test]
    fn test_round_trip_output_format_cursor_rules() {
        let config = Config {
            output_format: Some(OutputFormat::CursorRules),
            ..Config::default()
        };
        let yaml = crate::yaml::to_string(&config).expect("serialize to YAML");
        assert!(
            yaml.contains("cursor-rules"),
            "YAML must contain 'cursor-rules': {yaml}"
        );
        let deserialized: Config = crate::yaml::from_str(&yaml).expect("deserialize from YAML");
        assert_eq!(config, deserialized);
    }

    /// Partial YAML with output_format set deserializes correctly.
    #[test]
    fn test_partial_yaml_with_output_format() {
        let yaml = "output_format: agents-md\n";
        let config: Config = crate::yaml::from_str(yaml).expect("deserialize partial YAML");
        assert_eq!(config.output_format, Some(OutputFormat::AgentsMd));
    }

    /// Round-trip test: config with runner field round-trips through YAML.
    #[test]
    fn test_round_trip_runner_field() {
        let config = Config {
            runner: Some("anthropic-api".to_string()),
            ..Config::default()
        };
        let yaml = crate::yaml::to_string(&config).expect("serialize to YAML");
        assert!(
            yaml.contains("anthropic-api"),
            "YAML must contain 'anthropic-api': {yaml}"
        );
        let deserialized: Config = crate::yaml::from_str(&yaml).expect("deserialize from YAML");
        assert_eq!(config, deserialized);
    }

    /// Round-trip test: config with both API key fields round-trips through YAML.
    #[test]
    fn test_round_trip_api_keys() {
        let config = Config {
            anthropic_api_key: Some("sk-ant-test123".to_string()),
            openai_api_key: Some("sk-openai-test456".to_string()),
            ..Config::default()
        };
        let yaml = crate::yaml::to_string(&config).expect("serialize to YAML");
        assert!(
            yaml.contains("sk-ant-test123"),
            "YAML must contain anthropic key: {yaml}"
        );
        assert!(
            yaml.contains("sk-openai-test456"),
            "YAML must contain openai key: {yaml}"
        );
        let deserialized: Config = crate::yaml::from_str(&yaml).expect("deserialize from YAML");
        assert_eq!(config, deserialized);
    }

    /// `cursor_model` YAML key must deserialize into the `model` field via serde alias.
    #[test]
    fn test_cursor_model_yaml_alias_loads_into_model() {
        let yaml = "cursor_model: cursor-fast\n";
        let config: Config = crate::yaml::from_str(yaml).expect("deserialize cursor_model alias");
        assert_eq!(
            config.model,
            Some("cursor-fast".to_string()),
            "cursor_model YAML key must deserialize into model field"
        );
    }

    #[test]
    fn test_cached_tailoring_and_analysis_expire_when_dated_ahead_or_7_days_old() {
        use crate::tailoring::types::{TailoringOutput, TailoringSummary};
        let tailoring = |offset: chrono::Duration| CachedTailoring {
            cache_key: "key".to_string(),
            repo_path: "/repo".to_string(),
            tailoring: TailoringOutput {
                files: vec![],
                skipped_adrs: vec![],
                summary: TailoringSummary::default(),
            },
            tailored_at: chrono::Utc::now() + offset,
        };
        let analysis = |offset: chrono::Duration| CachedAnalysis {
            repo_path: "/repo".to_string(),
            head_commit: Some("abc123".to_string()),
            config_hash: Some("hash".to_string()),
            analysis: RepoAnalysis {
                is_monorepo: false,
                workspace_type: None,
                projects: vec![],
            },
            analyzed_at: chrono::Utc::now() + offset,
        };
        let cases = [
            (chrono::Duration::zero(), false),
            (chrono::Duration::seconds(1), true),
            (chrono::Duration::days(1), true),
            (chrono::Duration::days(30), true),
            (-chrono::Duration::days(6), false),
            (-chrono::Duration::days(7), true),
        ];
        for (offset, expired) in cases {
            assert_eq!(
                tailoring(offset).is_expired(),
                expired,
                "tailoring at {offset}"
            );
            assert_eq!(
                analysis(offset).is_expired(),
                expired,
                "analysis at {offset}"
            );
        }
    }

    /// Round-trip test: config with max_tokens set serializes and deserializes correctly.
    #[test]
    fn test_round_trip_max_tokens() {
        let config = Config {
            max_tokens: Some(32768),
            ..Config::default()
        };
        let yaml = crate::yaml::to_string(&config).expect("serialize to YAML");
        assert!(yaml.contains("32768"), "YAML must contain '32768': {yaml}");
        let deserialized: Config = crate::yaml::from_str(&yaml).expect("deserialize from YAML");
        assert_eq!(config, deserialized);
    }

    /// Partial YAML with max_tokens set deserializes correctly.
    #[test]
    fn test_partial_yaml_with_max_tokens() {
        let yaml = "max_tokens: 8192\n";
        let config: Config = crate::yaml::from_str(yaml).expect("deserialize partial YAML");
        assert_eq!(config.max_tokens, Some(8192));
    }

    /// max_tokens defaults to None when not specified in YAML.
    #[test]
    fn test_max_tokens_defaults_to_none() {
        let config = Config::default();
        assert_eq!(config.max_tokens, None);
    }

    /// A config file serde_yml 0.0.12 wrote, which every install before the
    /// serde-saphyr swap has, reads back to the value serde_yml read it as.
    #[test]
    fn test_reads_config_written_by_serde_yml() {
        let yaml = include_str!("../../tests/fixtures/serde_yml/config.yaml");
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/serde_yml/config.json"))
                .expect("fixture JSON");
        let config: Config = crate::yaml::from_str(yaml).expect("parse serde_yml output");
        assert_eq!(serde_json::to_value(&config).expect("to JSON"), expected);

        let rewritten = crate::yaml::to_string(&config).expect("serialize to YAML");
        let reread: Config = crate::yaml::from_str(&rewritten).expect("reparse");
        assert_eq!(reread, config);
    }

    /// A config an earlier version wrote, with cache blocks (one valid, one
    /// not), still parses and keeps its settings: the caches moved to their
    /// own files, and a stricter `Config` would lock every such user out.
    #[test]
    fn test_legacy_cache_blocks_are_ignored() {
        let yaml = "model: kept\ncached_analysis:\n  repo_path: /r\n  analysis:\n    is_monorepo: false\n    projects: []\n  analyzed_at: 2026-01-01T00:00:00Z\ncached_tailoring: 42\n";
        let config: Config = crate::yaml::from_str(yaml).expect("config should still parse");
        assert_eq!(config.model.as_deref(), Some("kept"));
        let rewritten = crate::yaml::to_string(&config).expect("serialize");
        assert!(!rewritten.contains("cached_"), "{rewritten}");
    }
}
