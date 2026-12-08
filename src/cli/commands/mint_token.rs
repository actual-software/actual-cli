//! `actual mint-token` — the fully-headless RFC 7523 jwt-bearer client.
//!
//! Signs a short-lived service-account assertion with a registered private key
//! and exchanges it for an access token, with **no browser and no human**. This
//! is the unattended agent path: contrast `login` (browser OAuth) and `login
//! --device` (a human approves a code), which enroll a *human-delegated*
//! session. Here the agent already holds a private key whose matching public
//! key is registered server-side.
//!
//! Output contract (mirrors `auth create-token` / the advisor command): the raw
//! access token is the **only** thing written to stdout, so
//! `TOKEN=$(actual mint-token …)` captures exactly the token. All status goes
//! to stderr. `--json` swaps stdout for the full token response as one JSON
//! line. The token never appears on stderr and is never logged.

use std::path::Path;

use crate::auth::jwt_bearer::{
    self, AssertionAlgorithm, AssertionParams, DEFAULT_ASSERTION_LIFETIME_SECONDS,
};
use crate::auth::oauth;
use crate::cli::args::MintTokenArgs;
use crate::cli::ui::theme;
use crate::error::{sanitize_server_text, ActualError};

/// Environment variable holding the private key PEM inline (used when no key
/// file is given). Preferred with a secret manager — keeps the key off argv.
const KEY_INLINE_ENV: &str = "ACTUAL_SERVICE_ACCOUNT_KEY";

pub fn exec(args: &MintTokenArgs) -> Result<(), ActualError> {
    // Resolve the issuer base URL (flag > ACTUAL_AUTH_URL > prod default) and
    // strip any trailing slash so URL/audience construction is stable.
    let base_url = oauth::resolve_auth_url(args.issuer.as_deref())?
        .trim_end_matches('/')
        .to_string();

    // The HTTPS transport guard lives in `build_http_client`: a non-HTTPS,
    // non-loopback issuer is rejected before any assertion is sent.
    let http = oauth::build_http_client(&base_url)?;
    let runtime = build_runtime()?;
    runtime.block_on(ensure_jwt_bearer_offered(&http, &base_url))?;

    let key_pem = load_key_pem(
        args.key.as_deref(),
        std::env::var(KEY_INLINE_ENV).ok().as_deref(),
    )?;
    let algorithm = resolve_algorithm(args.alg.as_deref(), &key_pem)?;
    let audience = resolve_audience(args.aud.as_deref(), &base_url);
    let scope = resolve_scope(&args.scopes);

    let lifetime = resolve_lifetime(args.assertion_ttl_seconds);

    let assertion = jwt_bearer::build_and_sign_assertion(
        &AssertionParams {
            service_account_id: args.service_account_id.trim(),
            audience: &audience,
            kid: args.kid.trim(),
            algorithm,
            lifetime_seconds: lifetime,
        },
        &key_pem,
        now_unix()?,
    )?;

    eprintln!(
        "{} minting a token via jwt-bearer ({}) as {}…",
        theme::hint("mint-token"),
        algorithm.as_str(),
        args.service_account_id.trim()
    );

    let token = runtime.block_on(jwt_bearer::mint_token(
        &http,
        &base_url,
        &assertion,
        scope.as_deref(),
    ))?;

    // Token → stdout, ONLY the token (or the full JSON with --json).
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    jwt_bearer::write_token_output(&mut handle, &token, args.json)
        .map_err(|e| ActualError::InternalError(format!("failed to write token to stdout: {e}")))?;

    // Non-sensitive success summary → stderr. Never the token itself.
    eprintln!(
        "{} minted token ({})",
        theme::success(&theme::SUCCESS),
        minted_summary(&token)
    );

    Ok(())
}

/// The expiry and scope the success summary reports, with control characters
/// dropped from the scope the server granted.
fn minted_summary(token: &jwt_bearer::MintedToken) -> String {
    let expiry = token
        .expires_in
        .map(|s| format!("expires in {s}s"))
        .unwrap_or_else(|| "no expiry reported".to_string());
    let scope_note = token
        .scope
        .as_deref()
        .map(|s| format!("scope: {}", sanitize_server_text(s)))
        .unwrap_or_else(|| "scope: (server default)".to_string());
    format!("{expiry}; {scope_note}")
}

/// Load the private key PEM. A key **file** (`--key` / its env) wins when given;
/// otherwise the `inline` PEM (from [`KEY_INLINE_ENV`]) is used. Errors cleanly
/// when neither is supplied or the file cannot be read.
fn load_key_pem(key_path: Option<&Path>, inline: Option<&str>) -> Result<Vec<u8>, ActualError> {
    if let Some(path) = key_path {
        return std::fs::read(path).map_err(|e| {
            ActualError::ConfigError(format!(
                "Failed to read the private key file '{}': {e}",
                path.display()
            ))
        });
    }
    if let Some(pem) = inline {
        if !pem.trim().is_empty() {
            return Ok(pem.as_bytes().to_vec());
        }
    }
    Err(ActualError::ConfigError(format!(
        "No private key provided. Pass --key <PATH>, or set {KEY_INLINE_ENV} \
         (the PEM contents) or ACTUAL_SERVICE_ACCOUNT_KEY_FILE (a path)."
    )))
}

/// Resolve the signing algorithm: the explicit `--alg` flag when present,
/// otherwise inferred from the key PEM.
fn resolve_algorithm(
    alg_flag: Option<&str>,
    key_pem: &[u8],
) -> Result<AssertionAlgorithm, ActualError> {
    match alg_flag {
        Some(value) => AssertionAlgorithm::parse(value),
        None => AssertionAlgorithm::infer_from_pem(key_pem),
    }
}

/// Resolve the assertion audience: the explicit `--aud` flag (trailing slash
/// trimmed) when present, otherwise the issuer base URL (which the server
/// accepts alongside `<issuer>/api/oauth/token`).
fn resolve_audience(aud_flag: Option<&str>, base_url: &str) -> String {
    match aud_flag {
        Some(value) => value.trim_end_matches('/').to_string(),
        None => base_url.to_string(),
    }
}

/// Join repeated `--scope` flags into a single space-delimited string, or `None`
/// when no scope was requested (the server then mints the principal's full
/// whitelist).
fn resolve_scope(scopes: &[String]) -> Option<String> {
    let joined = scopes
        .iter()
        .flat_map(|s| s.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// Resolve the assertion lifetime. The flag carries clap's own
/// `default_value_t = 60`, so an omitted flag arrives here as `60`, never as
/// `0` — the only way to reach the `0` arm is to pass
/// `--assertion-ttl-seconds 0` explicitly, which is read as "give me the
/// default" rather than clamped up to `1`. Any other value is used as given
/// (`build_and_sign_assertion` clamps it to the server cap).
fn resolve_lifetime(ttl_seconds: u64) -> u64 {
    if ttl_seconds == 0 {
        DEFAULT_ASSERTION_LIFETIME_SECONDS
    } else {
        ttl_seconds
    }
}

/// Convert a `SystemTime` to whole seconds since the Unix epoch, erroring
/// cleanly if the instant precedes the epoch. Split out from [`now_unix`] so the
/// (otherwise unreachable) pre-epoch branch is unit-testable with an injected
/// time, mirroring how [`jwt_bearer::build_and_sign_assertion`] takes `now` as a
/// parameter for testability.
fn unix_seconds(time: std::time::SystemTime) -> Result<u64, ActualError> {
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|e| {
            ActualError::InternalError(format!("system clock is before the Unix epoch: {e}"))
        })
}

/// Current time in seconds since the Unix epoch.
fn now_unix() -> Result<u64, ActualError> {
    unix_seconds(std::time::SystemTime::now())
}

/// The part of the auth server's metadata (RFC 8414) that lists its grants.
#[derive(serde::Deserialize)]
struct ServerMetadata {
    grant_types_supported: Option<Vec<String>>,
}

/// Refuse with [`ActualError::NotAvailable`] when the auth server's metadata
/// reads and doesn't list the jwt-bearer grant. A server that omits
/// `grant_types_supported` offers only the RFC 8414 defaults, which don't
/// include it. When the metadata can't be read, the mint goes ahead and the
/// token endpoint's answer decides, so a server that adds the grant later
/// works without a new CLI release.
async fn ensure_jwt_bearer_offered(
    http: &reqwest::Client,
    base_url: &str,
) -> Result<(), ActualError> {
    let url = format!("{base_url}/.well-known/oauth-authorization-server");
    let Ok(response) = http.get(&url).send().await else {
        return Ok(());
    };
    if !response.status().is_success() {
        return Ok(());
    }
    let Ok(metadata) = response.json::<ServerMetadata>().await else {
        return Ok(());
    };
    let offered = metadata
        .grant_types_supported
        .iter()
        .flatten()
        .any(|grant| grant == jwt_bearer::JWT_BEARER_GRANT_TYPE);
    if offered {
        return Ok(());
    }
    Err(ActualError::NotAvailable {
        message: "`actual mint-token` isn't available on Actual AI yet".to_string(),
        hint: "On a computer where you're signed in, create a token with \
               `actual auth create-token --name <agent> --scopes <scopes>`, then set it as ACTUAL_TOKEN"
            .to_string(),
    })
}

/// Build a single-threaded tokio runtime so the sync CLI dispatch path can drive
/// the async mint (mirrors `commands::login`).
fn build_runtime() -> Result<tokio::runtime::Runtime, ActualError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| ActualError::InternalError(format!("failed to build tokio runtime: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_scope_joins_and_normalizes() {
        assert_eq!(resolve_scope(&[]), None);
        assert_eq!(
            resolve_scope(&["adr:query".to_string(), "adr:review".to_string()]),
            Some("adr:query adr:review".to_string())
        );
        // A single space-delimited value is also accepted and normalized.
        assert_eq!(
            resolve_scope(&["adr:query adr:review".to_string()]),
            Some("adr:query adr:review".to_string())
        );
        // Whitespace-only collapses to None.
        assert_eq!(resolve_scope(&["   ".to_string()]), None);
    }

    #[test]
    fn resolve_lifetime_uses_default_only_for_zero() {
        // An explicit 0 is read as "give me the default"; clap's own default of
        // 60 never reaches here as 0. Every other value passes through.
        assert_eq!(resolve_lifetime(0), DEFAULT_ASSERTION_LIFETIME_SECONDS);
        assert_eq!(resolve_lifetime(1), 1);
        assert_eq!(resolve_lifetime(300), 300);
    }

    #[test]
    fn resolve_audience_defaults_to_issuer_and_trims() {
        assert_eq!(
            resolve_audience(None, "https://app.example.test"),
            "https://app.example.test"
        );
        assert_eq!(
            resolve_audience(
                Some("https://aud.example.test/"),
                "https://issuer.example.test"
            ),
            "https://aud.example.test"
        );
    }

    #[test]
    fn resolve_algorithm_honors_flag_then_infers() {
        // Explicit flag wins and rejects forbidden algorithms.
        assert_eq!(
            resolve_algorithm(Some("es256"), b"unused").unwrap(),
            AssertionAlgorithm::Es256
        );
        assert!(resolve_algorithm(Some("HS256"), b"unused").is_err());
        // With no flag and an unrecognizable key, inference errors cleanly.
        assert!(resolve_algorithm(None, b"not a pem").is_err());
    }

    #[test]
    fn load_key_pem_prefers_file_then_inline_then_errors() {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"-----BEGIN PRIVATE KEY-----\nFILE\n-----END PRIVATE KEY-----\n")
            .unwrap();

        // File wins over inline.
        let got = load_key_pem(Some(file.path()), Some("INLINE-PEM")).unwrap();
        assert!(String::from_utf8(got).unwrap().contains("FILE"));

        // Inline used when no file.
        let got = load_key_pem(None, Some("INLINE-PEM")).unwrap();
        assert_eq!(got, b"INLINE-PEM");

        // Neither → clean error.
        let err = load_key_pem(None, None).unwrap_err();
        assert!(matches!(err, ActualError::ConfigError(ref m) if m.contains("No private key")));

        // Whitespace-only inline is treated as absent.
        let err = load_key_pem(None, Some("   ")).unwrap_err();
        assert!(matches!(err, ActualError::ConfigError(_)));
    }

    #[test]
    fn load_key_pem_missing_file_is_a_clean_error() {
        let err = load_key_pem(Some(Path::new("/no/such/key.pem")), None).unwrap_err();
        assert!(matches!(err, ActualError::ConfigError(ref m) if m.contains("Failed to read")));
    }

    #[test]
    fn build_runtime_succeeds() {
        assert!(build_runtime().is_ok());
    }

    #[test]
    fn now_unix_is_after_2020() {
        // 2020-01-01T00:00:00Z
        assert!(now_unix().unwrap() > 1_577_836_800);
    }

    #[test]
    fn unix_seconds_converts_epoch_and_later() {
        assert_eq!(unix_seconds(std::time::UNIX_EPOCH).unwrap(), 0);
        assert!(unix_seconds(std::time::SystemTime::now()).unwrap() > 1_577_836_800);
    }

    #[test]
    fn unix_seconds_errors_before_epoch() {
        // A time one second before the epoch surfaces a clean InternalError
        // rather than panicking — the pre-epoch branch is otherwise unreachable
        // with the real clock.
        let before = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        let err = unix_seconds(before).unwrap_err();
        assert!(
            matches!(err, ActualError::InternalError(ref m) if m.contains("before the Unix epoch"))
        );
    }

    #[tokio::test]
    async fn minted_summary_drops_control_characters_from_the_granted_scope() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("POST", "/api/oauth/token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"token_type":"Bearer","access_token":"minted-abc","expires_in":300,"scope":"adr:query\u0007 \u001b]0;pwned\u0007adr:review\u007f"}"#,
            )
            .create_async()
            .await;
        let http = oauth::build_http_client(&server.url()).unwrap();
        let token = jwt_bearer::mint_token(&http, &server.url(), "assertion", None)
            .await
            .unwrap();
        assert_eq!(
            minted_summary(&token),
            "expires in 300s; scope: adr:query ]0;pwnedadr:review"
        );

        let bare = jwt_bearer::MintedToken {
            access_token: "t".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: None,
            scope: None,
        };
        assert_eq!(
            minted_summary(&bare),
            "no expiry reported; scope: (server default)"
        );
    }
}
