use std::collections::HashMap;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, ETAG, IF_NONE_MATCH, RETRY_AFTER, USER_AGENT};

use crate::analysis::signals::CanonicalIR;
use crate::analysis::static_analyzer::registry::all_framework_names;
use crate::analysis::types::{FrameworkCategory, Language, RepoAnalysis};
use crate::api::types::{
    AdvisorPoll, AdvisorQueryRequest, AdvisorQueryStarted, AdvisorQueryStatus, ApiErrorResponse,
    CanonicalIRFacet, CanonicalIRPayload, CategoriesResponse, ConnectedReposErrorBody,
    ConnectedRepository, FrameworksResponse, GetConnectedReposResponse, HealthResponse,
    LanguagesResponse, MatchFramework, MatchOptions, MatchProject, MatchRequest, MatchResponse,
    PlanGovernanceEventRequest, PlanGovernanceEventResponse, PlanGovernanceReply,
    RegisterRepoRequest, RegisteredRepo, TelemetryRequest, UpdateRepoRequest,
};

use crate::config::types::Config;
use crate::error::{sanitize_server_text, ActualError};

mod adr;

/// Why adding or updating a repository didn't happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoWriteError {
    /// The api-service has no such route yet.
    Unsupported,
    /// Actual AI couldn't be reached, or failed (5xx): worth trying again.
    Unavailable(String),
    /// Actual AI turned the request down (4xx), with its `error` code, its
    /// message, and the organization's name when the body carries it.
    Refused {
        status: u16,
        code: String,
        message: String,
        organization_name: Option<String>,
    },
}

impl std::fmt::Display for RepoWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => {
                f.write_str("Your Actual AI doesn't support adding repositories from the CLI yet.")
            }
            Self::Unavailable(reason) => write!(f, "Actual AI couldn't be reached ({reason})"),
            Self::Refused {
                status, message, ..
            } if message.is_empty() => write!(f, "Actual AI turned this down (HTTP {status})"),
            Self::Refused { message, .. } => write!(f, "Actual AI turned this down: {message}"),
        }
    }
}

/// The flat `{error, message}` body the repository routes answer errors with.
#[derive(serde::Deserialize, Default)]
struct RepoErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    organization_name: Option<String>,
}

pub const DEFAULT_API_URL: &str = "https://api-service.api.prod.actual.ai";

/// The Actual API base URL the signed-in commands use: `flag`, a command's
/// `--api-url`, when given, then the `ACTUAL_API_URL` env var, else
/// [`DEFAULT_API_URL`]. An empty env var counts as unset. `advisor` and
/// `auth create-token` send the sign-in here, and the OTLP uploader sends it
/// only to an endpoint at this address.
pub fn resolve_api_url(flag: Option<&str>) -> String {
    flag.map(str::to_string)
        .or_else(|| {
            std::env::var("ACTUAL_API_URL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_API_URL.to_string())
}

pub(crate) const USER_AGENT_VALUE: &str =
    concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

#[derive(Debug)]
pub struct ActualApiClient {
    client: reqwest::Client,
    base_url: String,
    bearer_token: Option<String>,
}

impl ActualApiClient {
    /// Default overall request timeout (30 seconds).
    const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
    /// Default connection establishment timeout (10 seconds).
    const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

    pub fn new(base_url: &str) -> Result<Self, ActualError> {
        Self::new_with_timeout(
            base_url,
            Self::DEFAULT_TIMEOUT,
            Self::DEFAULT_CONNECT_TIMEOUT,
        )
    }

    pub fn new_with_timeout(
        base_url: &str,
        timeout: Duration,
        connect_timeout: Duration,
    ) -> Result<Self, ActualError> {
        // Enforce HTTPS for all non-loopback URLs to protect credentials in
        // transit — see `crate::net::is_loopback_http_url` for why the loopback
        // check must be an exact host match, not a raw string prefix.
        let is_localhost = crate::net::is_loopback_http_url(base_url);
        if !base_url.starts_with("https://") && !is_localhost {
            return Err(ActualError::ConfigError(
                "API URL must use HTTPS (got a non-HTTPS URL). \
                 Use https:// to protect your credentials."
                    .to_string(),
            ));
        }

        let mut default_headers = HeaderMap::new();
        default_headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_VALUE));

        let client = reqwest::Client::builder()
            .default_headers(default_headers)
            .https_only(!is_localhost)
            .timeout(timeout)
            .connect_timeout(connect_timeout)
            .build()
            .map_err(|e| ActualError::ApiError(format!("Failed to build HTTP client: {e}")))?;

        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            bearer_token: None,
        })
    }

    /// Attach a platform bearer token (from `actual login`) to authenticated
    /// requests. Returns the client for chaining.
    pub fn with_bearer(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Apply the bearer token to a request builder, if one is set.
    fn authed(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.bearer_token {
            Some(token) => rb.bearer_auth(token),
            None => rb,
        }
    }

    /// Start an asynchronous advisor query. Returns the `query_id` to poll.
    pub async fn start_advisor_query(
        &self,
        request: &AdvisorQueryRequest,
    ) -> Result<AdvisorQueryStarted, ActualError> {
        let url = format!("{}/v1/advisor/query", self.base_url);
        let response = self
            .authed(self.client.post(&url).json(request))
            .send()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ActualError::NotLoggedIn);
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(Self::forbidden_org_error());
        }
        if !status.is_success() {
            return Err(Self::map_error_response(status, response).await);
        }
        response
            .json::<AdvisorQueryStarted>()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))
    }

    /// Poll an advisor query once. Pass the terminal `ETag` as `if_none_match`
    /// to receive `304 Not Modified` once the result has settled.
    pub async fn poll_advisor_query(
        &self,
        query_id: &str,
        if_none_match: Option<&str>,
    ) -> Result<AdvisorPoll, ActualError> {
        let url = format!("{}/v1/advisor/query/{query_id}", self.base_url);
        let mut builder = self.authed(self.client.get(&url));
        if let Some(etag) = if_none_match {
            builder = builder.header(IF_NONE_MATCH, etag);
        }
        let response = match builder.send().await {
            Ok(r) => r,
            // A transient network/fetch failure while polling — keep the loop
            // alive (bounded by the caller's attempt cap) instead of aborting the
            // query, mirroring the browser reference's keep-alive-on-fetch-error.
            Err(_) => return Ok(AdvisorPoll::Retry { retry_after: None }),
        };
        let status = response.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(AdvisorPoll::NotModified);
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ActualError::NotLoggedIn);
        }
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        // A 5xx while polling is a transient infrastructure error (e.g. the
        // status row could not be loaded) — the job is still running server-side,
        // so retry rather than abort. A 404 (unknown query / no org access) stays
        // terminal below.
        if status.is_server_error() {
            return Ok(AdvisorPoll::Retry { retry_after });
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(Self::forbidden_org_error());
        }
        if !status.is_success() {
            return Err(Self::map_error_response(status, response).await);
        }
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = response
            .json::<AdvisorQueryStatus>()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))?;
        Ok(AdvisorPoll::Update {
            status: body,
            retry_after,
            etag,
        })
    }

    /// List the repositories connected to `org_id` (`GET /v1/connected-repos`).
    /// Lets a caller resolve a repository name to its `repo_unique_id`. The
    /// bearer token's own organization must match `org_id`; the server hides
    /// other organizations behind a 404 rather than revealing their existence.
    pub async fn list_connected_repos(
        &self,
        org_id: &str,
    ) -> Result<Vec<ConnectedRepository>, ActualError> {
        let url = format!("{}/v1/connected-repos", self.base_url);
        let response = self
            .authed(self.client.get(&url).query(&[("org_id", org_id)]))
            .send()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ActualError::NotLoggedIn);
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(Self::forbidden_org_error());
        }
        if !status.is_success() {
            return Err(Self::map_connected_repos_error(status, response).await);
        }
        response
            .json::<GetConnectedReposResponse>()
            .await
            .map(|body| body.repositories)
            .map_err(|e| ActualError::ApiError(e.to_string()))
    }

    /// Add a repository to the organization (`POST
    /// /v1/gcp/product/repositories`), or get the one it already has with the
    /// same remote. Sent once, with no retry, as `start_advisor_query` is.
    pub async fn register_repo(
        &self,
        request: &RegisterRepoRequest,
    ) -> Result<RegisteredRepo, RepoWriteError> {
        let url = format!("{}/v1/gcp/product/repositories", self.base_url);
        self.write_repo(self.client.post(&url).json(request)).await
    }

    /// Move a repository added without GitHub to its checkout's remote
    /// (`PATCH /v1/gcp/product/repositories/{id}`). Sent once, with no retry.
    pub async fn update_repo(
        &self,
        repo_unique_id: &str,
        request: &UpdateRepoRequest,
    ) -> Result<RegisteredRepo, RepoWriteError> {
        let url = format!(
            "{}/v1/gcp/product/repositories/{repo_unique_id}",
            self.base_url
        );
        self.write_repo(self.client.patch(&url).json(request)).await
    }

    async fn write_repo(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<RegisteredRepo, RepoWriteError> {
        use reqwest::StatusCode;
        let response = self
            .authed(request)
            .send()
            .await
            .map_err(|e| RepoWriteError::Unavailable(e.to_string()))?;
        let status = response.status();
        if status.is_success() {
            return response
                .json::<RegisteredRepo>()
                .await
                .map_err(|e| RepoWriteError::Unavailable(e.to_string()));
        }
        if status.is_server_error() {
            return Err(RepoWriteError::Unavailable(format!("HTTP {status}")));
        }
        let body = response.json::<RepoErrorBody>().await.unwrap_or_default();
        // A 404 the route answers carries `not_found`; any other is an
        // api-service without the route.
        if matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) && body.error != "not_found"
        {
            return Err(RepoWriteError::Unsupported);
        }
        Err(RepoWriteError::Refused {
            status: status.as_u16(),
            code: sanitize_server_text(&body.error),
            message: sanitize_server_text(&body.message),
            organization_name: body
                .organization_name
                .map(|name| sanitize_server_text(&name))
                .filter(|name| !name.is_empty()),
        })
    }

    /// Map a non-success connected-repos response to an error. This endpoint
    /// returns a flat `{error, message}` body (unlike the advisor routes' nested
    /// `{error:{code,message}}`), so surface its `message` directly, falling back
    /// to the status line when the body is absent, empty, or unparseable.
    async fn map_connected_repos_error(
        status: reqwest::StatusCode,
        response: reqwest::Response,
    ) -> ActualError {
        let parsed = response.json::<ConnectedReposErrorBody>().await;
        match parsed.map(|body| sanitize_server_text(&body.message)) {
            Ok(message) if !message.is_empty() => {
                ActualError::ApiError(format!("HTTP {status}: {message}"))
            }
            _ => ActualError::ApiError(format!("HTTP {status}")),
        }
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, ActualError> {
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))?;
        Self::handle_response(response).await
    }

    async fn post<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ActualError> {
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .client
            .post(&url)
            .json(body)
            .send()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))?;
        Self::handle_response(response).await
    }

    pub async fn post_match(&self, request: &MatchRequest) -> Result<MatchResponse, ActualError> {
        self.post("/adrs/match", request).await
    }

    pub async fn get_languages(&self) -> Result<LanguagesResponse, ActualError> {
        self.get("/taxonomy/languages").await
    }

    pub async fn get_frameworks(&self) -> Result<FrameworksResponse, ActualError> {
        self.get("/taxonomy/frameworks").await
    }

    pub async fn get_categories(&self) -> Result<CategoriesResponse, ActualError> {
        self.get("/taxonomy/categories").await
    }

    pub async fn get_health(&self) -> Result<HealthResponse, ActualError> {
        self.get("/health").await
    }

    pub async fn post_telemetry(
        &self,
        request: &TelemetryRequest,
        service_key: &str,
    ) -> Result<(), ActualError> {
        let url = format!("{}/counter/record", self.base_url);
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {service_key}"))
            .json(request)
            .send()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))?;
        Self::handle_response_no_body(response).await
    }

    /// Send a batch of plan-governance telemetry events to the proxy route.
    ///
    /// Mirrors [`Self::post_telemetry`]'s shape (same auth header pattern,
    /// same client) but targets `/plan-governance/record`. A 2xx comes back
    /// as its parsed tally, so callers can inspect `failed`/`errors`, and any
    /// other status comes back as a [`PlanGovernanceReply::Status`] rather
    /// than an error, so the caller can tell a refused batch from an outage.
    /// `events` must not exceed 100 per the proxy's
    /// `PlanGovernanceEventRequest` schema
    /// (`z.array(PlanGovernanceEvent).min(1).max(100)`); callers are
    /// expected to stay under that by construction rather than this method
    /// chunking on their behalf.
    pub async fn post_plan_governance_events(
        &self,
        request: &PlanGovernanceEventRequest,
        service_key: &str,
    ) -> Result<PlanGovernanceReply, ActualError> {
        let url = format!("{}/plan-governance/record", self.base_url);
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {service_key}"))
            .json(request)
            .send()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Ok(PlanGovernanceReply::Status(status.as_u16()));
        }
        Self::handle_response::<PlanGovernanceEventResponse>(response)
            .await
            .map(PlanGovernanceReply::Tally)
    }

    /// Send one bug report to `POST /v1/bug-reports` with the sign-in. Any
    /// answer comes back as a [`BugReportReply`], so the command can tell a
    /// refusal it can explain from an outage; only a request that never got an
    /// answer is an error.
    pub async fn post_bug_report<B: serde::Serialize>(
        &self,
        body: &B,
    ) -> Result<BugReportReply, ActualError> {
        let url = format!("{}/v1/bug-reports", self.base_url);
        let response = self
            .authed(self.client.post(&url))
            .json(body)
            .send()
            .await
            .map_err(|e| ActualError::ApiError(e.to_string()))?;
        let status = response.status().as_u16();
        let retry_after_seconds = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
        let text = |key: &str| {
            body.get(key)
                .and_then(|v| v.as_str())
                .map(sanitize_server_text)
        };
        if status == 202 {
            if let Some(id) = text("id") {
                return Ok(BugReportReply::Sent { id });
            }
        }
        Ok(BugReportReply::Refused {
            status,
            error: text("error"),
            message: text("message"),
            retry_after_seconds,
        })
    }

    async fn handle_response_no_body(response: reqwest::Response) -> Result<(), ActualError> {
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(Self::map_error_response(status, response).await)
        }
    }

    async fn handle_response<T: serde::de::DeserializeOwned>(
        response: reqwest::Response,
    ) -> Result<T, ActualError> {
        let status = response.status();
        if status.is_success() {
            response
                .json::<T>()
                .await
                .map_err(|e| ActualError::ApiError(e.to_string()))
        } else {
            Err(Self::map_error_response(status, response).await)
        }
    }

    async fn map_error_response(
        status: reqwest::StatusCode,
        response: reqwest::Response,
    ) -> ActualError {
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return ActualError::ServiceUnavailable;
        }
        if status.is_client_error() {
            match response.json::<ApiErrorResponse>().await {
                Ok(error_response) => ActualError::ApiResponseError {
                    code: sanitize_server_text(&error_response.error.code),
                    message: sanitize_server_text(&error_response.error.message),
                },
                Err(e) => ActualError::ApiError(format!(
                    "HTTP {status}: failed to parse error response: {e}"
                )),
            }
        } else {
            // A 5xx body that isn't the API's JSON error is usually a proxy's
            // error page, which says nothing the status line doesn't.
            match response.json::<ApiErrorResponse>().await {
                Ok(body) => ActualError::ApiError(format!(
                    "HTTP {status}: {}: {}",
                    sanitize_server_text(&body.error.code),
                    sanitize_server_text(&body.error.message)
                )),
                Err(_) => ActualError::ApiError(format!("HTTP {status}")),
            }
        }
    }

    fn forbidden_org_error() -> ActualError {
        ActualError::OrgMismatch {
            message: "Advisor request denied: this session is not authorized for the \
                      requested organization (HTTP 403)."
                .to_string(),
            hint: "actual login  (for the correct organization)".to_string(),
        }
    }
}

/// What `POST /v1/bug-reports` answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BugReportReply {
    /// Recorded; `id` is the report's id at Actual.
    Sent { id: String },
    /// Any other answer, with the server's error code and message when it
    /// sent them.
    Refused {
        status: u16,
        error: Option<String>,
        message: Option<String>,
        retry_after_seconds: Option<u64>,
    },
}

/// Serialize a [`Language`] enum variant to its lowercase string representation.
///
/// Uses the direct `as_str()` method which produces lowercase strings like
/// `"typescript"`, `"rust"`, etc.
fn serialize_language(lang: &Language) -> String {
    lang.as_str().to_string()
}

/// Serialize a [`FrameworkCategory`] enum variant to its kebab-case string representation.
///
/// Uses the direct `as_str()` method which produces kebab-case strings for known variants
/// (e.g. `"web-frontend"`, `"web-backend"`) and the raw string for `Other`.
fn serialize_framework_category(category: &FrameworkCategory) -> String {
    category.as_str().to_string()
}

/// Convert a [`RepoAnalysis`] and [`Config`] into a [`MatchRequest`] suitable for the API.
///
/// Maps each analyzed project to a [`MatchProject`] with serialized language and framework
/// strings, and builds [`MatchOptions`] from the config's filtering fields.
///
/// `signals` maps project path → [`CanonicalIR`] from the signals pipeline. Pass an empty
/// map when signals analysis was not run or not available.
pub fn build_match_request(
    analysis: &RepoAnalysis,
    config: &Config,
    signals: &HashMap<String, CanonicalIR>,
) -> MatchRequest {
    let projects = analysis
        .projects
        .iter()
        .map(|project| {
            let (languages, frameworks) = if let Some(ref sel) = project.selection {
                // Selection exists: send only the selected language + framework
                let langs = vec![serialize_language(&sel.language.language)];
                let fws = sel
                    .framework
                    .iter()
                    .flat_map(|fw| {
                        let category = serialize_framework_category(&fw.category);
                        all_framework_names(&fw.name)
                            .into_iter()
                            .map(move |name| MatchFramework {
                                name,
                                category: category.clone(),
                            })
                    })
                    .collect();
                (langs, fws)
            } else {
                // No selection (backward compat): send all
                let langs = project
                    .languages
                    .iter()
                    .map(|ls| serialize_language(&ls.language))
                    .collect();
                let fws = project
                    .frameworks
                    .iter()
                    .flat_map(|fw| {
                        let category = serialize_framework_category(&fw.category);
                        all_framework_names(&fw.name)
                            .into_iter()
                            .map(move |name| MatchFramework {
                                name,
                                category: category.clone(),
                            })
                    })
                    .collect();
                (langs, fws)
            };

            let canonical_ir = signals.get(&project.path).map(|ir| CanonicalIRPayload {
                ir_hash: ir.ir_hash.clone(),
                taxonomy_version: ir.taxonomy_version.clone(),
                facets: ir
                    .facets_by_leaf_id
                    .values()
                    .map(|f| CanonicalIRFacet {
                        facet_slot: f.facet_slot.clone(),
                        rule_ids: f.rule_ids.clone(),
                        confidence: f.confidence,
                    })
                    .collect(),
            });

            MatchProject {
                path: project.path.clone(),
                name: project.name.clone(),
                languages,
                frameworks,
                canonical_ir,
            }
        })
        .collect();

    let options = if config.include_categories.is_some()
        || config.exclude_categories.is_some()
        || config.include_general.is_some()
        || config.max_per_framework.is_some()
    {
        Some(MatchOptions {
            categories: config.include_categories.clone(),
            exclude_categories: config.exclude_categories.clone(),
            include_general: config.include_general,
            max_per_framework: config.max_per_framework,
        })
    } else {
        None
    };

    MatchRequest { projects, options }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::types::{
        Framework, FrameworkCategory, Language, LanguageStat, Project, ProjectSelection,
        RepoAnalysis, WorkspaceType,
    };
    use crate::api::types::{
        AdvisorJobStatus, AdvisorSink, AdvisorSurface, PlanGovernanceEvent, PlanGovernanceEventName,
    };
    use crate::testutil::{EnvGuard, ENV_MUTEX};

    #[test]
    fn test_resolve_api_url() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());

        // The --api-url flag wins even when ACTUAL_API_URL is set.
        let g = EnvGuard::set("ACTUAL_API_URL", "http://env:9999");
        assert_eq!(
            resolve_api_url(Some("http://localhost:3099")),
            "http://localhost:3099"
        );
        drop(g);

        // No flag → the ACTUAL_API_URL env var is used when present.
        let g = EnvGuard::set("ACTUAL_API_URL", "http://env:9999");
        assert_eq!(resolve_api_url(None), "http://env:9999");
        drop(g);

        // No flag, empty env var → treated as unset, falls back to the default.
        let g = EnvGuard::set("ACTUAL_API_URL", "");
        assert_eq!(resolve_api_url(None), DEFAULT_API_URL);
        drop(g);

        // No flag, env unset → the api-service default.
        let g = EnvGuard::remove("ACTUAL_API_URL");
        assert_eq!(resolve_api_url(None), DEFAULT_API_URL);
        drop(g);
    }

    /// Helper: create a minimal project with the given languages and frameworks.
    fn make_project(
        path: &str,
        name: &str,
        languages: Vec<Language>,
        frameworks: Vec<Framework>,
    ) -> Project {
        Project {
            path: path.to_string(),
            name: name.to_string(),
            languages: languages
                .into_iter()
                .map(|language| LanguageStat { language, loc: 0 })
                .collect(),
            frameworks,
            package_manager: None,
            description: None,
            dep_count: 0,
            dev_dep_count: 0,
            selection: None,
        }
    }

    #[test]
    fn test_monorepo_three_projects() {
        let analysis = RepoAnalysis {
            is_monorepo: true,
            workspace_type: Some(WorkspaceType::Pnpm),
            projects: vec![
                make_project("apps/web", "web", vec![Language::TypeScript], vec![]),
                make_project("apps/api", "api", vec![Language::Rust], vec![]),
                make_project("libs/shared", "shared", vec![Language::JavaScript], vec![]),
            ],
        };

        let request = build_match_request(&analysis, &Config::default(), &HashMap::new());
        assert_eq!(request.projects.len(), 3);
    }

    #[test]
    fn test_config_with_include_categories() {
        let analysis = RepoAnalysis {
            is_monorepo: false,
            workspace_type: None,
            projects: vec![make_project(".", "app", vec![Language::Rust], vec![])],
        };

        let config = Config {
            include_categories: Some(vec!["security".to_string(), "testing".to_string()]),
            ..Config::default()
        };

        let request = build_match_request(&analysis, &config, &HashMap::new());
        assert!(request.options.is_some());
        let options = request.options.unwrap();
        assert_eq!(
            options.categories,
            Some(vec!["security".to_string(), "testing".to_string()])
        );
    }

    #[test]
    fn test_config_with_max_per_framework() {
        let analysis = RepoAnalysis {
            is_monorepo: false,
            workspace_type: None,
            projects: vec![make_project(".", "app", vec![Language::Rust], vec![])],
        };
        let config = Config {
            max_per_framework: Some(5),
            ..Config::default()
        };
        let request = build_match_request(&analysis, &config, &HashMap::new());
        assert!(request.options.is_some());
        let options = request.options.unwrap();
        assert_eq!(options.max_per_framework, Some(5));
    }

    #[test]
    fn test_default_config_options_none() {
        let analysis = RepoAnalysis {
            is_monorepo: false,
            workspace_type: None,
            projects: vec![make_project(".", "app", vec![Language::Rust], vec![])],
        };

        let request = build_match_request(&analysis, &Config::default(), &HashMap::new());
        assert!(request.options.is_none());
    }

    #[test]
    fn test_language_typescript_serializes_correctly() {
        let analysis = RepoAnalysis {
            is_monorepo: false,
            workspace_type: None,
            projects: vec![make_project(
                ".",
                "app",
                vec![Language::TypeScript],
                vec![Framework {
                    name: "nextjs".to_string(),
                    category: FrameworkCategory::WebFrontend,
                    source: None,
                }],
            )],
        };

        let request = build_match_request(&analysis, &Config::default(), &HashMap::new());
        assert!(request.projects[0]
            .languages
            .contains(&"typescript".to_string()));
    }

    // --- ActualApiClient tests ---

    fn sample_match_request() -> MatchRequest {
        MatchRequest {
            projects: vec![MatchProject {
                path: "apps/web".to_string(),
                name: "web-app".to_string(),
                languages: vec!["typescript".to_string()],
                frameworks: vec![MatchFramework {
                    name: "nextjs".to_string(),
                    category: "frontend".to_string(),
                }],
                canonical_ir: None,
            }],
            options: None,
        }
    }

    #[tokio::test]
    async fn test_post_match_success() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
            "matched_adrs": [{
                "id": "550e8400-e29b-41d4-a716-446655440000",
                "title": "Use App Router for all new pages",
                "context": "Next.js 13+ introduced the App Router",
                "policies": ["Use the App Router (app/ directory) for all new pages"],
                "instructions": ["New routes go in app/"],
                "category": {"id": "cat-123", "name": "Rendering Model", "path": "Frontend > Rendering Model"},
                "applies_to": {"languages": ["typescript"], "frameworks": ["nextjs"]},
                "matched_projects": ["apps/web"]
            }],
            "metadata": {"total_matched": 1, "by_framework": {"nextjs": 1}, "deduplicated_count": 1}
        }"#;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.post_match(&sample_match_request()).await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.matched_adrs.len(), 1);
        assert_eq!(
            response.matched_adrs[0].id,
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(
            response.matched_adrs[0].title,
            "Use App Router for all new pages"
        );
        assert_eq!(response.metadata.total_matched, 1);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_api_error_response() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{"error": {"code": "INVALID_REQUEST", "message": "At least one project is required", "details": null}}"#;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.post_match(&sample_match_request()).await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiResponseError { ref code, ref message } if code == "INVALID_REQUEST" && message == "At least one project is required")
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_server_error() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.post_match(&sample_match_request()).await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("500"))
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_server_error_page_reports_only_the_status() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(502)
            .with_header("content-type", "text/html")
            .with_body("<html><head><title>502 Server Error</title></head><body></body></html>")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let err = client
            .post_match(&sample_match_request())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref msg) if msg == "HTTP 502 Bad Gateway"),
            "got {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_server_error_json_reports_code_and_message() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(500)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"error": {"code": "INTERNAL", "message": "matcher crashed", "details": null}}"#,
            )
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let err = client
            .post_match(&sample_match_request())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref msg)
                if msg == "HTTP 500 Internal Server Error: INTERNAL: matcher crashed"),
            "got {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_api_error_drops_control_characters() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{"error": {"code": "INVALID\u0007_REQUEST", "message": "\u001b[31mno\u007f projects", "details": null}}"#;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let err = client
            .post_match(&sample_match_request())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ActualError::ApiResponseError { ref code, ref message }
                if code == "INVALID_REQUEST" && message == "[31mno projects"),
            "got {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_server_error_drops_control_characters() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(500)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"error": {"code": "INTER\u0007NAL", "message": "\u001b[31mmatcher\u007f crashed", "details": null}}"#,
            )
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let err = client
            .post_match(&sample_match_request())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref msg)
                if msg == "HTTP 500 Internal Server Error: INTERNAL: [31mmatcher crashed"),
            "got {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_service_unavailable() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(503)
            .with_body("Service Unavailable")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.post_match(&sample_match_request()).await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ServiceUnavailable),
            "expected ServiceUnavailable for 503 response"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_user_agent_header_sent() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
            "matched_adrs": [],
            "metadata": {"total_matched": 0, "by_framework": {}, "deduplicated_count": 0}
        }"#;

        let mock = server
            .mock("POST", "/adrs/match")
            .match_header("user-agent", mockito::Matcher::Regex("actual-cli/".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.post_match(&sample_match_request()).await;
        assert!(result.is_ok());
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_client_error_unparseable_body() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(422)
            .with_body("not valid json")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.post_match(&sample_match_request()).await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("422") && msg.contains("failed to parse error response"))
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_success_unparseable_response() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("POST", "/adrs/match")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("not valid json")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.post_match(&sample_match_request()).await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("error decoding response body"))
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_match_network_error() {
        let client = ActualApiClient::new("http://127.0.0.1:1").unwrap();
        let result = client.post_match(&sample_match_request()).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ApiError(_)));
    }

    #[test]
    fn test_new_trims_trailing_slash() {
        let client = ActualApiClient::new("https://example.com/").unwrap();
        assert_eq!(client.base_url, "https://example.com");
    }

    #[test]
    fn test_new_returns_valid_client() {
        let client = ActualApiClient::new("https://example.com");
        assert!(client.is_ok());
    }

    #[test]
    fn test_new_rejects_http_non_localhost() {
        let result = ActualApiClient::new("http://example.com");
        assert!(
            matches!(result, Err(ActualError::ConfigError(ref msg)) if msg.contains("HTTPS")),
            "expected ConfigError for HTTP non-localhost URL, got: {:?}",
            result
        );
    }

    #[test]
    fn test_new_allows_localhost_http() {
        let result = ActualApiClient::new("http://127.0.0.1:8080");
        assert!(
            result.is_ok(),
            "localhost HTTP should be allowed for testing"
        );
    }

    #[test]
    fn test_default_api_url() {
        assert_eq!(DEFAULT_API_URL, "https://api-service.api.prod.actual.ai");
    }

    #[test]
    fn test_user_agent_value() {
        assert!(USER_AGENT_VALUE.starts_with("actual-cli/"));
    }

    // --- get_languages tests ---

    #[tokio::test]
    async fn test_get_languages_success() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
            "languages": [
                {"id": "rust", "display_name": "Rust", "aliases": ["rs"]},
                {"id": "typescript", "display_name": "TypeScript", "aliases": ["ts", "tsx"]}
            ]
        }"#;

        let mock = server
            .mock("GET", "/taxonomy/languages")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_languages().await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.languages.len(), 2);
        assert_eq!(response.languages[0].id, "rust");
        assert_eq!(response.languages[0].display_name, "Rust");
        assert_eq!(response.languages[0].aliases, vec!["rs"]);
        assert_eq!(response.languages[1].id, "typescript");
        assert_eq!(response.languages[1].display_name, "TypeScript");
        assert_eq!(response.languages[1].aliases, vec!["ts", "tsx"]);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_languages_api_error() {
        let mut server = mockito::Server::new_async().await;
        let body =
            r#"{"error": {"code": "UNAUTHORIZED", "message": "Invalid API key", "details": null}}"#;

        let mock = server
            .mock("GET", "/taxonomy/languages")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_languages().await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiResponseError { ref code, ref message } if code == "UNAUTHORIZED" && message == "Invalid API key")
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_languages_server_error() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("GET", "/taxonomy/languages")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_languages().await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("500"))
        );
        mock.assert_async().await;
    }

    // --- get_frameworks tests ---

    #[tokio::test]
    async fn test_get_frameworks_success() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
            "frameworks": [
                {
                    "id": "nextjs",
                    "display_name": "Next.js",
                    "category": "frontend",
                    "languages": ["typescript", "javascript"]
                },
                {
                    "id": "actix-web",
                    "display_name": "Actix Web",
                    "category": "backend",
                    "languages": ["rust"]
                }
            ]
        }"#;

        let mock = server
            .mock("GET", "/taxonomy/frameworks")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_frameworks().await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.frameworks.len(), 2);
        assert_eq!(response.frameworks[0].id, "nextjs");
        assert_eq!(response.frameworks[0].display_name, "Next.js");
        assert_eq!(response.frameworks[0].category, "frontend");
        assert_eq!(
            response.frameworks[0].languages,
            vec!["typescript", "javascript"]
        );
        assert_eq!(response.frameworks[1].id, "actix-web");
        assert_eq!(response.frameworks[1].display_name, "Actix Web");
        assert_eq!(response.frameworks[1].category, "backend");
        assert_eq!(response.frameworks[1].languages, vec!["rust"]);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_frameworks_api_error() {
        let mut server = mockito::Server::new_async().await;
        let body =
            r#"{"error": {"code": "UNAUTHORIZED", "message": "Invalid API key", "details": null}}"#;

        let mock = server
            .mock("GET", "/taxonomy/frameworks")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_frameworks().await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiResponseError { ref code, ref message } if code == "UNAUTHORIZED" && message == "Invalid API key")
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_frameworks_server_error() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("GET", "/taxonomy/frameworks")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_frameworks().await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("500"))
        );
        mock.assert_async().await;
    }

    // --- get_categories tests ---

    #[tokio::test]
    async fn test_get_categories_success() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
            "categories": [
                {
                    "id": "frontend",
                    "name": "Frontend",
                    "path": "Frontend",
                    "level": 0,
                    "children": [
                        {
                            "id": "rendering",
                            "name": "Rendering Model",
                            "path": "Frontend > Rendering Model",
                            "level": 1,
                            "children": [
                                {
                                    "id": "ssr",
                                    "name": "Server-Side Rendering",
                                    "path": "Frontend > Rendering Model > Server-Side Rendering",
                                    "level": 2,
                                    "children": []
                                }
                            ]
                        },
                        {
                            "id": "styling",
                            "name": "Styling",
                            "path": "Frontend > Styling",
                            "level": 1,
                            "children": []
                        }
                    ]
                }
            ]
        }"#;

        let mock = server
            .mock("GET", "/taxonomy/categories")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_categories().await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.categories.len(), 1);

        let frontend = &response.categories[0];
        assert_eq!(frontend.id, "frontend");
        assert_eq!(frontend.name, "Frontend");
        assert_eq!(frontend.path, "Frontend");
        assert_eq!(frontend.level, 0);
        assert_eq!(frontend.children.len(), 2);

        let rendering = &frontend.children[0];
        assert_eq!(rendering.id, "rendering");
        assert_eq!(rendering.name, "Rendering Model");
        assert_eq!(rendering.path, "Frontend > Rendering Model");
        assert_eq!(rendering.level, 1);
        assert_eq!(rendering.children.len(), 1);

        let ssr = &rendering.children[0];
        assert_eq!(ssr.id, "ssr");
        assert_eq!(ssr.name, "Server-Side Rendering");
        assert_eq!(
            ssr.path,
            "Frontend > Rendering Model > Server-Side Rendering"
        );
        assert_eq!(ssr.level, 2);
        assert!(ssr.children.is_empty());

        let styling = &frontend.children[1];
        assert_eq!(styling.id, "styling");
        assert_eq!(styling.name, "Styling");
        assert!(styling.children.is_empty());

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_categories_api_error() {
        let mut server = mockito::Server::new_async().await;
        let body =
            r#"{"error": {"code": "UNAUTHORIZED", "message": "Invalid API key", "details": null}}"#;

        let mock = server
            .mock("GET", "/taxonomy/categories")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_categories().await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiResponseError { ref code, ref message } if code == "UNAUTHORIZED" && message == "Invalid API key")
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_categories_server_error() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("GET", "/taxonomy/categories")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_categories().await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("500"))
        );
        mock.assert_async().await;
    }

    // --- get_health tests ---

    #[tokio::test]
    async fn test_get_health_success() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{"status": "ok", "version": "1.2.3"}"#;

        let mock = server
            .mock("GET", "/health")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_health().await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.status, "ok");
        assert_eq!(response.version, "1.2.3");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_health_api_error() {
        let mut server = mockito::Server::new_async().await;
        let body =
            r#"{"error": {"code": "UNAUTHORIZED", "message": "Invalid API key", "details": null}}"#;

        let mock = server
            .mock("GET", "/health")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_health().await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiResponseError { ref code, ref message } if code == "UNAUTHORIZED" && message == "Invalid API key")
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_get_health_server_error() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("GET", "/health")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let result = client.get_health().await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("500"))
        );
        mock.assert_async().await;
    }

    // --- Network error tests for GET endpoints ---

    #[tokio::test]
    async fn test_get_languages_network_error() {
        let client = ActualApiClient::new("http://127.0.0.1:1").unwrap();
        let result = client.get_languages().await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ApiError(_)));
    }

    #[tokio::test]
    async fn test_get_frameworks_network_error() {
        let client = ActualApiClient::new("http://127.0.0.1:1").unwrap();
        let result = client.get_frameworks().await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ApiError(_)));
    }

    #[tokio::test]
    async fn test_get_categories_network_error() {
        let client = ActualApiClient::new("http://127.0.0.1:1").unwrap();
        let result = client.get_categories().await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ApiError(_)));
    }

    #[tokio::test]
    async fn test_get_health_network_error() {
        let client = ActualApiClient::new("http://127.0.0.1:1").unwrap();
        let result = client.get_health().await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ApiError(_)));
    }

    // --- post_telemetry tests ---

    #[tokio::test]
    async fn test_post_telemetry_success() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/counter/record")
            .match_header("authorization", "Bearer test-key")
            .match_header("content-type", "application/json")
            .with_status(200)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let request = TelemetryRequest { metrics: vec![] };
        let result = client.post_telemetry(&request, "test-key").await;
        assert!(result.is_ok());
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_telemetry_server_error() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/counter/record")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let request = TelemetryRequest { metrics: vec![] };
        let result = client.post_telemetry(&request, "test-key").await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("500"))
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_telemetry_network_error() {
        let client = ActualApiClient::new("http://127.0.0.1:1").unwrap();
        let request = TelemetryRequest { metrics: vec![] };
        let result = client.post_telemetry(&request, "test-key").await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ApiError(_)));
    }

    #[tokio::test]
    async fn test_post_telemetry_api_error_response() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{"error": {"code": "UNAUTHORIZED", "message": "Invalid service key", "details": null}}"#;

        let mock = server
            .mock("POST", "/counter/record")
            .with_status(401)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let request = TelemetryRequest { metrics: vec![] };
        let result = client.post_telemetry(&request, "bad-key").await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiResponseError { ref code, ref message } if code == "UNAUTHORIZED" && message == "Invalid service key")
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_telemetry_client_error_unparseable_body() {
        let mut server = mockito::Server::new_async().await;

        let mock = server
            .mock("POST", "/counter/record")
            .with_status(400)
            .with_body("not valid json")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let request = TelemetryRequest { metrics: vec![] };
        let result = client.post_telemetry(&request, "test-key").await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ActualError::ApiError(ref msg) if msg.contains("400") && msg.contains("failed to parse error response"))
        );
        mock.assert_async().await;
    }

    // --- post_plan_governance_events tests ---

    fn sample_plan_governance_request() -> PlanGovernanceEventRequest {
        PlanGovernanceEventRequest {
            events: vec![PlanGovernanceEvent {
                event: PlanGovernanceEventName::PlanGovernanceCheckStarted,
                distinct_id: "install-abc123".to_string(),
                properties: None,
                timestamp: None,
                insert_id: "idempotency-key-1".to_string(),
            }],
        }
    }

    #[tokio::test]
    async fn test_post_plan_governance_events_success() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/plan-governance/record")
            .match_header("authorization", "Bearer test-key")
            .match_header("content-type", "application/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"recorded": 1, "failed": 0}"#)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let request = sample_plan_governance_request();
        let result = client
            .post_plan_governance_events(&request, "test-key")
            .await;
        assert_eq!(
            result.unwrap(),
            PlanGovernanceReply::Tally(PlanGovernanceEventResponse {
                recorded: 1,
                failed: 0,
                errors: vec![],
            })
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_plan_governance_events_partial_failure_body_parsed() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/plan-governance/record")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"recorded": 1, "failed": 1, "errors": ["timeout"]}"#)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let request = sample_plan_governance_request();
        let response = client
            .post_plan_governance_events(&request, "test-key")
            .await
            .unwrap();
        assert_eq!(
            response,
            PlanGovernanceReply::Tally(PlanGovernanceEventResponse {
                recorded: 1,
                failed: 1,
                errors: vec!["timeout".to_string()],
            })
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_plan_governance_events_server_error_returns_its_status() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/plan-governance/record")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let request = sample_plan_governance_request();
        let result = client
            .post_plan_governance_events(&request, "test-key")
            .await;
        assert_eq!(result.unwrap(), PlanGovernanceReply::Status(500));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_post_plan_governance_events_network_error() {
        let client = ActualApiClient::new("http://127.0.0.1:1").unwrap();
        let request = sample_plan_governance_request();
        let result = client
            .post_plan_governance_events(&request, "test-key")
            .await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ActualError::ApiError(_)));
    }

    #[tokio::test]
    async fn test_post_plan_governance_events_client_error_returns_its_status() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{"error": {"code": "UNAUTHORIZED", "message": "Invalid service key", "details": null}}"#;

        let mock = server
            .mock("POST", "/plan-governance/record")
            .with_status(401)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = ActualApiClient::new(&server.url()).unwrap();
        let request = sample_plan_governance_request();
        let result = client
            .post_plan_governance_events(&request, "bad-key")
            .await;
        assert_eq!(result.unwrap(), PlanGovernanceReply::Status(401));
        mock.assert_async().await;
    }

    // --- build_match_request with ProjectSelection tests ---

    #[test]
    fn test_build_match_request_uses_selection() {
        let analysis = RepoAnalysis {
            is_monorepo: false,
            workspace_type: None,
            projects: vec![Project {
                path: ".".to_string(),
                name: "test".to_string(),
                languages: vec![
                    LanguageStat {
                        language: Language::Rust,
                        loc: 5000,
                    },
                    LanguageStat {
                        language: Language::Python,
                        loc: 200,
                    },
                ],
                frameworks: vec![
                    Framework {
                        name: "actix-web".to_string(),
                        category: FrameworkCategory::WebBackend,
                        source: None,
                    },
                    Framework {
                        name: "diesel".to_string(),
                        category: FrameworkCategory::Data,
                        source: None,
                    },
                ],
                package_manager: None,
                description: None,
                dep_count: 0,
                dev_dep_count: 0,
                selection: Some(ProjectSelection {
                    language: LanguageStat {
                        language: Language::Rust,
                        loc: 5000,
                    },
                    framework: Some(Framework {
                        name: "actix-web".to_string(),
                        category: FrameworkCategory::WebBackend,
                        source: None,
                    }),
                    auto_selected: true,
                }),
            }],
        };
        let request = build_match_request(&analysis, &Config::default(), &HashMap::new());
        assert_eq!(request.projects.len(), 1);
        assert_eq!(request.projects[0].languages, vec!["rust".to_string()]);
        assert_eq!(request.projects[0].frameworks.len(), 1);
        assert_eq!(request.projects[0].frameworks[0].name, "actix-web");
    }

    #[test]
    fn test_build_match_request_no_selection_sends_all() {
        let analysis = RepoAnalysis {
            is_monorepo: false,
            workspace_type: None,
            projects: vec![Project {
                path: ".".to_string(),
                name: "test".to_string(),
                languages: vec![
                    LanguageStat {
                        language: Language::Rust,
                        loc: 5000,
                    },
                    LanguageStat {
                        language: Language::Python,
                        loc: 200,
                    },
                ],
                frameworks: vec![
                    Framework {
                        name: "actix-web".to_string(),
                        category: FrameworkCategory::WebBackend,
                        source: None,
                    },
                    Framework {
                        name: "diesel".to_string(),
                        category: FrameworkCategory::Data,
                        source: None,
                    },
                ],
                package_manager: None,
                description: None,
                dep_count: 0,
                dev_dep_count: 0,
                selection: None,
            }],
        };
        let request = build_match_request(&analysis, &Config::default(), &HashMap::new());
        assert_eq!(request.projects.len(), 1);
        assert_eq!(request.projects[0].languages.len(), 2);
        assert!(request.projects[0].languages.contains(&"rust".to_string()));
        assert!(request.projects[0]
            .languages
            .contains(&"python".to_string()));
        assert_eq!(request.projects[0].frameworks.len(), 2);
    }

    // --- Timeout tests ---

    #[test]
    fn test_new_with_timeout_creates_client() {
        let client = ActualApiClient::new_with_timeout(
            "https://example.com",
            Duration::from_secs(5),
            Duration::from_secs(2),
        );
        assert!(client.is_ok());
    }

    #[test]
    fn test_new_with_timeout_rejects_http_non_localhost() {
        let result = ActualApiClient::new_with_timeout(
            "http://example.com",
            Duration::from_secs(5),
            Duration::from_secs(2),
        );
        assert!(matches!(result, Err(ActualError::ConfigError(ref msg)) if msg.contains("HTTPS")),);
    }

    #[test]
    fn test_new_with_timeout_allows_localhost_http() {
        let result = ActualApiClient::new_with_timeout(
            "http://127.0.0.1:8080",
            Duration::from_secs(5),
            Duration::from_secs(2),
        );
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_request_timeout() {
        // Create a TCP listener that accepts connections but never responds,
        // which will trigger the request timeout.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Keep listener alive but don't handle connections
        let _listener = listener;

        let client = ActualApiClient::new_with_timeout(
            &format!("http://127.0.0.1:{}", addr.port()),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap();

        let start = std::time::Instant::now();
        let result = client.get_health().await;
        let elapsed = start.elapsed();

        assert!(result.is_err());
        // Should timeout well before 5 seconds (configured for 1 second)
        assert!(
            elapsed < Duration::from_secs(5),
            "expected timeout within 5s, took {elapsed:?}"
        );
    }

    #[test]
    fn test_default_timeout_constants() {
        assert_eq!(ActualApiClient::DEFAULT_TIMEOUT, Duration::from_secs(30));
        assert_eq!(
            ActualApiClient::DEFAULT_CONNECT_TIMEOUT,
            Duration::from_secs(10)
        );
    }

    #[test]
    fn test_serialize_language_all_variants() {
        let all_languages = vec![
            Language::TypeScript,
            Language::JavaScript,
            Language::Python,
            Language::Rust,
            Language::Go,
            Language::Java,
            Language::Kotlin,
            Language::Swift,
            Language::Ruby,
            Language::Php,
            Language::C,
            Language::Cpp,
            Language::CSharp,
            Language::Scala,
            Language::Elixir,
            Language::Other("haskell".to_string()),
        ];
        for lang in &all_languages {
            let result = serialize_language(lang);
            assert!(
                !result.is_empty(),
                "serialize_language should return non-empty string for {lang:?}"
            );
        }
    }

    #[test]
    fn test_serialize_framework_category_all_variants() {
        let all_categories = vec![
            FrameworkCategory::WebFrontend,
            FrameworkCategory::WebBackend,
            FrameworkCategory::Mobile,
            FrameworkCategory::Desktop,
            FrameworkCategory::Cli,
            FrameworkCategory::Library,
            FrameworkCategory::Data,
            FrameworkCategory::Ml,
            FrameworkCategory::Devops,
            FrameworkCategory::Testing,
            FrameworkCategory::BuildSystem,
            FrameworkCategory::Other("embedded".to_string()),
        ];
        for cat in &all_categories {
            let result = serialize_framework_category(cat);
            assert!(
                !result.is_empty(),
                "serialize_framework_category should return non-empty string for {cat:?}"
            );
        }
    }

    #[test]
    fn test_build_match_request_selection_no_framework() {
        let analysis = RepoAnalysis {
            is_monorepo: false,
            workspace_type: None,
            projects: vec![Project {
                path: ".".to_string(),
                name: "test".to_string(),
                languages: vec![
                    LanguageStat {
                        language: Language::Rust,
                        loc: 5000,
                    },
                    LanguageStat {
                        language: Language::Python,
                        loc: 200,
                    },
                ],
                frameworks: vec![Framework {
                    name: "actix-web".to_string(),
                    category: FrameworkCategory::WebBackend,
                    source: None,
                }],
                package_manager: None,
                description: None,
                dep_count: 0,
                dev_dep_count: 0,
                selection: Some(ProjectSelection {
                    language: LanguageStat {
                        language: Language::Python,
                        loc: 200,
                    },
                    framework: None,
                    auto_selected: false,
                }),
            }],
        };
        let request = build_match_request(&analysis, &Config::default(), &HashMap::new());
        assert_eq!(request.projects.len(), 1);
        assert_eq!(request.projects[0].languages, vec!["python".to_string()]);
        assert!(request.projects[0].frameworks.is_empty());
    }

    // --- Advisor query client tests ---

    fn sample_advisor_request() -> AdvisorQueryRequest {
        AdvisorQueryRequest::new(
            "11111111-1111-1111-1111-111111111111".to_string(),
            None,
            "why no global mutable state?".to_string(),
            AdvisorSurface::cli(),
            AdvisorSink::None,
            None,
        )
    }

    #[tokio::test]
    async fn test_start_advisor_query_success_sends_bearer() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/advisor/query")
            .match_header("authorization", "Bearer tok-123")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"query_id":"q1","workflow_id":"wf1","status":"pending"}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("tok-123");
        let started = client
            .start_advisor_query(&sample_advisor_request())
            .await
            .unwrap();
        assert_eq!(started.query_id, "q1");
        assert_eq!(started.workflow_id.as_deref(), Some("wf1"));
        assert_eq!(started.status, AdvisorJobStatus::Pending);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_start_advisor_query_without_bearer_omits_header() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/advisor/query")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"query_id":"q2","status":"pending"}"#)
            .create_async()
            .await;
        // No bearer → exercises the `authed` None branch; workflow_id default.
        let client = ActualApiClient::new(&server.url()).unwrap();
        let started = client
            .start_advisor_query(&sample_advisor_request())
            .await
            .unwrap();
        assert_eq!(started.query_id, "q2");
        assert_eq!(started.workflow_id, None);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_start_advisor_query_unauthorized_maps_to_not_logged_in() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/advisor/query")
            .with_status(401)
            .with_body("unauthorized")
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("bad");
        let err = client
            .start_advisor_query(&sample_advisor_request())
            .await
            .unwrap_err();
        assert!(matches!(err, ActualError::NotLoggedIn));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_start_advisor_query_error_status() {
        let mut server = mockito::Server::new_async().await;
        let body =
            r#"{"error":{"code":"BAD_REQUEST","message":"org_id must be a uuid","details":null}}"#;
        let mock = server
            .mock("POST", "/v1/advisor/query")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let err = client
            .start_advisor_query(&sample_advisor_request())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ActualError::ApiResponseError { ref code, .. } if code == "BAD_REQUEST")
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_poll_advisor_query_pending_with_retry_after() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/advisor/query/q1")
            .match_header("authorization", "Bearer t")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("retry-after", "2")
            .with_body(r#"{"query_id":"q1","status":"running","result":null,"error":null}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let poll = client.poll_advisor_query("q1", None).await.unwrap();
        match poll {
            AdvisorPoll::Update {
                status,
                retry_after,
                etag,
            } => {
                assert_eq!(status.status, AdvisorJobStatus::Running);
                assert!(!status.status.is_terminal());
                assert_eq!(retry_after, Some(2));
                assert_eq!(etag, None);
                assert!(status.result.is_none());
            }
            other => panic!("expected Update, got {other:?}"),
        }
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_poll_advisor_query_terminal_with_etag_and_result() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{"query_id":"q1","status":"succeeded","result":{"summary":"S","interpreter":{"summary":"IS","related_adrs":[{"id":"a1","name":"n","title":"t","policy":"p","instructions":"i","scope":"sc","relevance_reason":"r","confidence":0.9}]}},"error":null}"#;
        let mock = server
            .mock("GET", "/v1/advisor/query/q1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("etag", "\"v1\"")
            .with_body(body)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let poll = client.poll_advisor_query("q1", None).await.unwrap();
        match poll {
            AdvisorPoll::Update {
                status,
                retry_after,
                etag,
            } => {
                assert_eq!(status.status, AdvisorJobStatus::Succeeded);
                assert_eq!(retry_after, None);
                assert_eq!(etag.as_deref(), Some("\"v1\""));
                let out = status.result.expect("result present");
                assert_eq!(out.summary, "S");
                assert_eq!(out.interpreter.summary, "IS");
                assert_eq!(out.interpreter.related_adrs.len(), 1);
                assert_eq!(out.interpreter.related_adrs[0].confidence, 0.9);
            }
            other => panic!("expected Update, got {other:?}"),
        }
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_poll_advisor_query_not_modified() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/advisor/query/q1")
            .match_header("if-none-match", "\"v1\"")
            .with_status(304)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let poll = client
            .poll_advisor_query("q1", Some("\"v1\""))
            .await
            .unwrap();
        assert_eq!(poll, AdvisorPoll::NotModified);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_poll_advisor_query_unauthorized_maps_to_not_logged_in() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/advisor/query/q1")
            .with_status(401)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("bad");
        let err = client.poll_advisor_query("q1", None).await.unwrap_err();
        assert!(matches!(err, ActualError::NotLoggedIn));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_poll_advisor_query_5xx_is_retryable() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/advisor/query/q1")
            .with_status(500)
            .with_body("boom")
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        // A 5xx mid-poll is a transient infra error → retry, not a fatal error.
        let poll = client.poll_advisor_query("q1", None).await.unwrap();
        assert!(matches!(poll, AdvisorPoll::Retry { .. }));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_poll_advisor_query_404_is_terminal() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/advisor/query/q1")
            .with_status(404)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":"not found"}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        // A 404 (unknown query / no org access) is terminal — surfaces as an
        // error rather than being retried.
        let err = client.poll_advisor_query("q1", None).await.unwrap_err();
        assert!(matches!(err, ActualError::ApiError(_)));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_poll_advisor_query_network_error_is_retryable() {
        // Unroutable address → the request can't complete (connection refused).
        // A transient fetch failure mid-poll should retry, not abort the query.
        let client = ActualApiClient::new("http://127.0.0.1:1")
            .unwrap()
            .with_bearer("t");
        let poll = client.poll_advisor_query("q1", None).await.unwrap();
        assert!(matches!(poll, AdvisorPoll::Retry { .. }));
    }

    #[tokio::test]
    async fn test_start_advisor_query_forbidden_maps_to_org_mismatch() {
        let mut server = mockito::Server::new_async().await;
        // api-service fail-closes a cross-org token with 403 on the start call.
        let mock = server
            .mock("POST", "/v1/advisor/query")
            .with_status(403)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":{"code":"FORBIDDEN","message":"cross-org","details":null}}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let err = client
            .start_advisor_query(&sample_advisor_request())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ActualError::OrgMismatch { .. }),
            "expected OrgMismatch for 403, got {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_poll_advisor_query_forbidden_is_terminal_org_mismatch() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/advisor/query/q1")
            .with_status(403)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":{"code":"FORBIDDEN","message":"cross-org","details":null}}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        // A 403 mid-poll is terminal (cross-org), NOT retried like a 5xx.
        let err = client.poll_advisor_query("q1", None).await.unwrap_err();
        assert!(
            matches!(err, ActualError::OrgMismatch { .. }),
            "expected OrgMismatch for 403, got {err:?}"
        );
        mock.assert_async().await;
    }

    // --- Connected-repos client tests ---

    const CONNECTED_REPOS_BODY: &str = r#"{
        "repositories": [
            {
                "repo_unique_id": "33333333-3333-3333-3333-333333333333",
                "name": "actual-cli",
                "external_owner": "actual-software",
                "url": "https://github.com/actual-software/actual-cli"
            },
            {
                "repo_unique_id": "44444444-4444-4444-4444-444444444444",
                "name": "web-app",
                "external_owner": "actual-software",
                "url": "https://github.com/actual-software/web-app"
            }
        ]
    }"#;

    #[tokio::test]
    async fn test_list_connected_repos_success_sends_bearer_and_org_id() {
        let mut server = mockito::Server::new_async().await;
        let org = "11111111-1111-1111-1111-111111111111";
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_header("authorization", "Bearer tok-123")
            .match_query(mockito::Matcher::UrlEncoded("org_id".into(), org.into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(CONNECTED_REPOS_BODY)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("tok-123");
        let repos = client.list_connected_repos(org).await.unwrap();
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].name, "actual-cli");
        assert_eq!(
            repos[0].repo_unique_id,
            "33333333-3333-3333-3333-333333333333"
        );
        assert_eq!(repos[0].external_owner, "actual-software");
        assert_eq!(repos[1].name, "web-app");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_empty_list() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"repositories":[]}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let repos = client
            .list_connected_repos("11111111-1111-1111-1111-111111111111")
            .await
            .unwrap();
        assert!(repos.is_empty());
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_unauthorized_maps_to_not_logged_in() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(401)
            .with_body(r#"{"error":"unauthorized","message":"authentication required"}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("bad");
        let err = client.list_connected_repos("org").await.unwrap_err();
        assert!(matches!(err, ActualError::NotLoggedIn));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_forbidden_maps_to_org_mismatch() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(403)
            .with_body(r#"{"error":"forbidden","message":"cross-org"}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let err = client.list_connected_repos("org").await.unwrap_err();
        assert!(
            matches!(err, ActualError::OrgMismatch { .. }),
            "expected OrgMismatch for 403, got {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_not_found_surfaces_flat_message() {
        let mut server = mockito::Server::new_async().await;
        // The connected-repos endpoint returns a flat {error, message} body; the
        // human-readable message is surfaced (map_connected_repos_error message arm).
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"error":"not_found","message":"organization not found or not accessible"}"#,
            )
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let err = client.list_connected_repos("org").await.unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref m) if m.contains("404") && m.contains("organization not found")),
            "got: {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_error_drops_control_characters() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"error":"not_found","message":"\u001b[31morganization\u0007 not found\u007f"}"#,
            )
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let err = client.list_connected_repos("org").await.unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref m)
                if m == "HTTP 404 Not Found: [31morganization not found"),
            "got: {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_empty_message_falls_back_to_status() {
        let mut server = mockito::Server::new_async().await;
        // A parseable body with a blank message → the guard is false, so the
        // status-only fallback arm is taken.
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":"bad_request","message":""}"#)
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let err = client.list_connected_repos("org").await.unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref m) if m.contains("400")),
            "got: {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_unparseable_error_body_falls_back_to_status() {
        let mut server = mockito::Server::new_async().await;
        // A non-JSON error body → the parse fails and the status-only fallback
        // arm is taken (map_connected_repos_error catch-all).
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(500)
            .with_body("boom")
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let err = client.list_connected_repos("org").await.unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref m) if m.contains("500")),
            "got: {err:?}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_success_unparseable_body_is_api_error() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/v1/connected-repos")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("not valid json")
            .create_async()
            .await;
        let client = ActualApiClient::new(&server.url())
            .unwrap()
            .with_bearer("t");
        let err = client.list_connected_repos("org").await.unwrap_err();
        assert!(matches!(err, ActualError::ApiError(_)), "got: {err:?}");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_list_connected_repos_network_error() {
        let client = ActualApiClient::new("http://127.0.0.1:1")
            .unwrap()
            .with_bearer("t");
        let err = client.list_connected_repos("org").await.unwrap_err();
        assert!(matches!(err, ActualError::ApiError(_)));
    }

    #[tokio::test]
    async fn repo_writes_tell_a_missing_route_from_a_refusal() {
        let request = RegisterRepoRequest {
            organization_id: "org".to_string(),
            host: "gitlab.com".to_string(),
            owner: "acme/platform".to_string(),
            name: "api".to_string(),
            default_branch: None,
            root_commit: Some("abc".to_string()),
            automatic: true,
        };
        type Expected = fn(&RepoWriteError) -> bool;
        let cases: [(usize, &str, Expected); 6] = [
            // An api-service without the route answers its own 404.
            (404, "Cannot POST", |e| {
                matches!(e, RepoWriteError::Unsupported)
            }),
            // Fastify's, as an api-service released before the route sends it.
            (
                404,
                r#"{"message":"Route POST:/v1/gcp/product/repositories not found","error":"Not Found","statusCode":404}"#,
                |e| matches!(e, RepoWriteError::Unsupported),
            ),
            // The route's 404 says the caller isn't a member.
            (
                404,
                r#"{"error":"not_found","message":"Not found"}"#,
                |e| matches!(e, RepoWriteError::Refused { status: 404, code, .. } if code == "not_found"),
            ),
            (
                409,
                r#"{"error":"repository_removed","message":"m","organization_name":"Acme"}"#,
                |e| {
                    matches!(e, RepoWriteError::Refused { status: 409, code, organization_name: Some(org), .. }
                        if code == "repository_removed" && org == "Acme")
                },
            ),
            (403, "{}", |e| {
                matches!(e, RepoWriteError::Refused { status: 403, .. })
            }),
            (503, "", |e| matches!(e, RepoWriteError::Unavailable(_))),
        ];
        for (status, body, expected) in cases {
            let mut server = mockito::Server::new_async().await;
            // Sent once: a write is never retried.
            let mock = server
                .mock("POST", "/v1/gcp/product/repositories")
                .with_status(status)
                .with_body(body)
                .expect(1)
                .create_async()
                .await;
            let client = ActualApiClient::new(&server.url())
                .unwrap()
                .with_bearer("t");
            let err = client.register_repo(&request).await.unwrap_err();
            assert!(expected(&err), "HTTP {status} {body}: {err:?}");
            mock.assert_async().await;
        }
    }
}
