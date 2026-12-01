//! Ephemeral loopback HTTP listener that captures the OAuth redirect.
//!
//! Per RFC 8252 (OAuth for native apps), the CLI binds an ephemeral port on
//! `127.0.0.1`, uses it as the `redirect_uri`, and waits for the browser to
//! deliver the authorization `code` (and `state`) via a single GET request.
//! This is a minimal HTTP/1.1 responder — just enough to read the request
//! line, validate `state`, and show the user a "you can close this tab" page.
//!
//! The pages carry the Actual AI brand (actual.ai's black page, Inter and
//! white pill button, and the logo the actual-plugin repository uses), inverted
//! to a white page when the system is set to light, and load
//! nothing from the network: the logo is embedded and the
//! styles are inline, under a Content-Security-Policy that allows only those.
//! The success page also offers a button to the app the user signed in to.
//! Its tab's URL holds the one-time code, so the page and the link both stop
//! the browser sending that URL on as a `Referer`.

use std::net::SocketAddr;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::error::{sanitize_server_text, ActualError};

/// The authorization code + state returned on the redirect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRedirect {
    pub code: String,
    pub state: String,
}

/// A bound loopback listener awaiting the OAuth redirect.
pub struct LoopbackServer {
    listener: TcpListener,
    addr: SocketAddr,
    app_url: Option<String>,
}

impl LoopbackServer {
    /// Bind an ephemeral port on `127.0.0.1`.
    pub async fn bind() -> Result<Self, ActualError> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| ActualError::ApiError(format!("Failed to bind loopback listener: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| ActualError::ApiError(format!("Failed to read loopback address: {e}")))?;
        Ok(Self {
            listener,
            addr,
            app_url: None,
        })
    }

    /// The `redirect_uri` to register with the authorization request.
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.addr.port())
    }

    /// The app the success page offers a button to: the auth server the user
    /// signed in at, such as `https://app.actual.ai`. Only an `http(s)` URL is
    /// linked; anything else leaves the page without the button.
    pub fn with_app_url(mut self, url: &str) -> Self {
        self.app_url = Some(url.to_string());
        self
    }

    fn app_link(&self) -> Option<&str> {
        let url = self.app_url.as_deref()?;
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        (!rest.is_empty()).then_some(url)
    }

    /// The bound port (mainly for tests/diagnostics).
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Wait for the browser redirect, bounded by `timeout`. Validates that the
    /// returned `state` matches `expected_state` (CSRF protection).
    pub async fn wait_for_code(
        self,
        expected_state: &str,
        timeout: Duration,
    ) -> Result<AuthRedirect, ActualError> {
        tokio::time::timeout(timeout, self.accept_until_callback(expected_state))
            .await
            .map_err(|_| {
                ActualError::ApiError(
                    "Timed out waiting for the browser redirect. \
                     Re-run `actual login` and complete sign-in in the browser. \
                     If your account belongs to multiple organizations, \
                     pass `--org <id>`."
                        .to_string(),
                )
            })?
    }

    /// Accept connections until one carries our callback (or a stray request,
    /// e.g. `/favicon.ico`, which we 404 and keep waiting past).
    async fn accept_until_callback(
        &self,
        expected_state: &str,
    ) -> Result<AuthRedirect, ActualError> {
        loop {
            let (mut stream, _) = self
                .listener
                .accept()
                .await
                .map_err(|e| ActualError::ApiError(format!("Loopback accept failed: {e}")))?;

            let request_line = read_request_line(&mut stream).await?;
            let target = request_target(&request_line);
            let params = parse_query(query_string(target));

            if let Some(err) = params
                .iter()
                .find(|(k, _)| k == "error")
                .map(|(_, v)| sanitize_server_text(v))
            {
                let desc = param(&params, "error_description")
                    .map(|desc| sanitize_server_text(&desc))
                    .unwrap_or_default();
                write_html(
                    &mut stream,
                    "400 Bad Request",
                    "Sign-in failed",
                    "Authorization failed. You can close this tab and return to the terminal.",
                    None,
                )
                .await;
                return Err(ActualError::ApiError(format!(
                    "Authorization failed: {err}{}",
                    if desc.is_empty() {
                        String::new()
                    } else {
                        format!(" — {desc}")
                    }
                )));
            }

            match (param(&params, "code"), param(&params, "state")) {
                (Some(code), Some(state)) => {
                    if state != expected_state {
                        write_html(
                            &mut stream,
                            "400 Bad Request",
                            "Sign-in failed",
                            "Security check failed. Close this tab and try again.",
                            None,
                        )
                        .await;
                        return Err(ActualError::ApiError(
                            "OAuth state mismatch — possible CSRF; aborting login.".to_string(),
                        ));
                    }
                    // The code exchange hasn't run yet and can still fail, so
                    // this page must not claim the user is signed in.
                    write_html(
                        &mut stream,
                        "200 OK",
                        "Almost done",
                        "Return to the terminal to finish signing in to Actual AI. You can close this tab.",
                        self.app_link(),
                    )
                    .await;
                    return Ok(AuthRedirect { code, state });
                }
                _ => {
                    // Stray request (favicon, prefetch, etc.) — 404 and keep waiting.
                    write_html(&mut stream, "404 Not Found", "Not found", "", None).await;
                    continue;
                }
            }
        }
    }
}

/// Read and return the HTTP request line (first line, sans CRLF).
async fn read_request_line<S>(stream: &mut S) -> Result<String, ActualError>
where
    S: AsyncReadExt + Unpin,
{
    const CAP: usize = 16 * 1024;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| ActualError::ApiError(format!("Loopback read failed: {e}")))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_crlf(&buf) {
            return Ok(String::from_utf8_lossy(&buf[..pos]).into_owned());
        }
        if buf.len() > CAP {
            // A request line this long without a CRLF is malformed; reject it
            // rather than lossy-parsing past the cap (matches the cap's intent).
            return Err(ActualError::ApiError(
                "Loopback request line exceeded 16 KiB without a CRLF; rejecting as malformed"
                    .to_string(),
            ));
        }
    }
    // EOF before any CRLF: best-effort parse of the first line (a truncated but
    // otherwise well-formed request still yields the code).
    Ok(String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .unwrap_or("")
        .to_string())
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

/// Extract the request target (path+query) from a request line like
/// `GET /callback?code=x&state=y HTTP/1.1`.
fn request_target(request_line: &str) -> &str {
    request_line.split_whitespace().nth(1).unwrap_or("")
}

/// Return the query-string portion of a target (after `?`), or "".
fn query_string(target: &str) -> &str {
    match target.split_once('?') {
        Some((_, q)) => q,
        None => "",
    }
}

/// Parse a query string into decoded key/value pairs.
fn parse_query(query: &str) -> Vec<(String, String)> {
    if query.is_empty() {
        return Vec::new();
    }
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

fn param(params: &[(String, String)], key: &str) -> Option<String> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

/// Minimal percent-decoding for query values (`%XX` → byte). A literal `+` is
/// left as-is (OAuth query params are percent-encoded, not form-encoded).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The Actual AI logo with its white wordmark, for dark backgrounds: the
/// actual-plugin repository's `assets/logo-white-text.png` at 480×136, shown at
/// 240×68 so it stays sharp on 2× screens. Embedded so the page loads nothing
/// from the network.
const LOGO_PNG: &[u8] = include_bytes!("assets/actual-logo.png");

/// The same logo with its black wordmark (actual-plugin's `assets/logo-black-text.png`, same size), for the
/// light page.
const LOGO_LIGHT_PNG: &[u8] = include_bytes!("assets/actual-logo-light.png");

/// actual.ai's look: black page, white text, Inter, white pill button, green focus ring. A system set to light
/// gets the same page inverted: white page, black text and button, and the black-wordmark logo.
const PAGE_STYLE: &str = "body{margin:0;min-height:100vh;display:flex;align-items:center;\
justify-content:center;background:#000;color:#fff;\
font-family:Inter,-apple-system,BlinkMacSystemFont,\"Segoe UI\",system-ui,sans-serif;\
-webkit-font-smoothing:antialiased}\
main{max-width:28rem;padding:2rem;text-align:center}\
h1{margin:24px 0 12px;font-size:28px;font-weight:600;letter-spacing:-.02em;line-height:1.2}\
p{margin:0;font-size:16px;line-height:1.5;color:rgba(255,255,255,.75)}\
a{display:inline-flex;margin-top:32px;padding:12px 24px;border-radius:9999px;background:#fff;\
color:#000;font-size:16px;font-weight:500;line-height:1.5;text-decoration:none}\
a:hover{background:rgba(255,255,255,.9)}\
a:focus-visible{outline:2px solid #4ade80;outline-offset:2px}\
@media (prefers-color-scheme:light){body{background:#fff;color:#000}\
p{color:rgba(0,0,0,.65)}a{background:#000;color:#fff}a:hover{background:rgba(0,0,0,.85)}}";

/// Only the inline styles and the embedded logo may load.
const PAGE_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'";

/// Escape text for HTML element content and double-quoted attributes.
fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// The branded page: logo, title, message and, when `app_url` is given, a
/// button to the app.
fn render_page(title: &str, message: &str, app_url: Option<&str>) -> String {
    let button = app_url
        .map(|url| {
            format!(
                "<a href=\"{}\" rel=\"noreferrer\">Continue to Actual AI</a>",
                html_escape(url)
            )
        })
        .unwrap_or_default();
    let message = if message.is_empty() {
        String::new()
    } else {
        format!("<p>{}</p>", html_escape(message))
    };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"dark light\">\
         <title>Actual AI · {title}</title><style>{PAGE_STYLE}</style></head>\
         <body><main><picture><source media=\"(prefers-color-scheme: light)\" srcset=\"data:image/png;base64,{logo_light}\">\
         <img alt=\"Actual AI\" width=\"240\" height=\"68\" src=\"data:image/png;base64,{logo}\"></picture>\
         <h1>{title}</h1>{message}{button}</main></body></html>",
        title = html_escape(title),
        logo = BASE64.encode(LOGO_PNG),
        logo_light = BASE64.encode(LOGO_LIGHT_PNG),
    )
}

/// Write the branded HTML response and close the connection.
async fn write_html<S>(
    stream: &mut S,
    status: &str,
    title: &str,
    message: &str,
    app_url: Option<&str>,
) where
    S: AsyncWriteExt + Unpin,
{
    let body = render_page(title, message, app_url);
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Security-Policy: {PAGE_CSP}\r\nReferrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    #[test]
    fn test_request_target() {
        assert_eq!(
            request_target("GET /callback?code=a&state=b HTTP/1.1"),
            "/callback?code=a&state=b"
        );
        assert_eq!(request_target("GET / HTTP/1.1"), "/");
        assert_eq!(request_target("garbage"), "");
    }

    #[test]
    fn test_query_string() {
        assert_eq!(query_string("/callback?code=a&state=b"), "code=a&state=b");
        assert_eq!(query_string("/callback"), "");
    }

    #[test]
    fn test_parse_query() {
        let q = parse_query("code=abc&state=xyz");
        assert_eq!(param(&q, "code"), Some("abc".to_string()));
        assert_eq!(param(&q, "state"), Some("xyz".to_string()));
        assert_eq!(param(&q, "missing"), None);
    }

    #[test]
    fn test_parse_query_empty() {
        assert!(parse_query("").is_empty());
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(percent_decode("a%2Fb"), "a/b");
        assert_eq!(percent_decode("hello%20world"), "hello world");
        assert_eq!(percent_decode("plain"), "plain");
        // Malformed trailing percent is left intact.
        assert_eq!(percent_decode("bad%2"), "bad%2");
        assert_eq!(percent_decode("base64url-_value"), "base64url-_value");
    }

    #[tokio::test]
    async fn test_wait_for_code_happy_path() {
        let server = LoopbackServer::bind().await.unwrap();
        let port = server.port();
        let handle =
            tokio::spawn(async move { server.wait_for_code("xyz", Duration::from_secs(5)).await });

        // Simulate the browser redirect.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /callback?code=the-code&state=xyz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        // Drain the response so the server can finish writing.
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.code, "the-code");
        assert_eq!(result.state, "xyz");
        let page = String::from_utf8_lossy(&resp);
        assert!(
            page.contains("Return to the terminal to finish signing in"),
            "browser should be sent back to the terminal: {page}"
        );
        assert!(
            !page.to_lowercase().contains("signed in"),
            "the code exchange hasn't run yet, so the page must not say signed in: {page}"
        );
    }

    /// Send one raw request to the loopback and return the whole response.
    async fn fetch(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;
        String::from_utf8_lossy(&resp).into_owned()
    }

    /// The page a callback with `code`/`state` gets, from a server set up by `setup`.
    async fn callback_page(
        setup: impl FnOnce(LoopbackServer) -> LoopbackServer,
        state: &str,
    ) -> String {
        let server = setup(LoopbackServer::bind().await.unwrap());
        let port = server.port();
        let handle =
            tokio::spawn(async move { server.wait_for_code("s", Duration::from_secs(5)).await });
        let page = fetch(
            port,
            &format!("GET /callback?code=c&state={state} HTTP/1.1\r\nHost: x\r\n\r\n"),
        )
        .await;
        let _ = handle.await.unwrap();
        page
    }

    #[tokio::test]
    async fn test_success_page_offers_a_button_to_the_app() {
        let page = callback_page(|s| s.with_app_url("https://app.actual.ai"), "s").await;
        assert!(page.contains(r#"href="https://app.actual.ai""#), "{page}");
        assert!(page.contains("Continue to Actual AI"), "{page}");
        // The tab's URL carries the one-time code: following the link must not
        // send it to the app as a Referer.
        assert!(page.contains(r#"rel="noreferrer""#), "{page}");
        assert!(
            page.contains("\r\nReferrer-Policy: no-referrer\r\n"),
            "{page}"
        );
        assert!(
            page.contains("Return to the terminal to finish signing in"),
            "{page}"
        );
    }

    #[tokio::test]
    async fn test_success_page_without_an_app_url_has_no_button() {
        let page = callback_page(|s| s, "s").await;
        assert!(page.contains("Return to the terminal"), "{page}");
        assert!(!page.contains("<a "), "{page}");
    }

    #[tokio::test]
    async fn test_failure_page_never_offers_the_button() {
        let page = callback_page(|s| s.with_app_url("https://app.actual.ai"), "WRONG").await;
        assert!(page.contains("Security check failed"), "{page}");
        assert!(!page.contains("<a "), "{page}");
    }

    #[tokio::test]
    async fn test_pages_carry_the_actual_ai_brand() {
        for state in ["s", "WRONG"] {
            let page = callback_page(|s| s.with_app_url("https://app.actual.ai"), state).await;
            assert!(page.contains(r#"<img alt="Actual AI""#), "logo: {page}");
            assert!(
                page.contains("src=\"data:image/png;base64,iVBOR"),
                "embedded logo: {page}"
            );
            assert!(page.contains("background:#000"), "black page: {page}");
            assert!(page.contains("font-family:Inter,"), "Inter: {page}");
            assert!(page.contains("<title>Actual AI · "), "title: {page}");
        }
    }

    #[tokio::test]
    async fn test_pages_follow_the_system_light_or_dark_setting() {
        for state in ["s", "WRONG"] {
            let page = callback_page(|s| s.with_app_url("https://app.actual.ai"), state).await;
            assert!(
                page.contains(r#"<meta name="color-scheme" content="dark light">"#),
                "both schemes: {page}"
            );
            // Light: a white page, black text and button, and the black-wordmark logo.
            let light = page
                .split_once("@media (prefers-color-scheme:light){")
                .map(|(_, rest)| rest)
                .unwrap_or_else(|| panic!("no light rules: {page}"));
            assert!(
                light.contains("body{background:#fff;color:#000}"),
                "{light}"
            );
            assert!(light.contains("a{background:#000;color:#fff}"), "{light}");
            let source = format!(
                r#"<source media="(prefers-color-scheme: light)" srcset="data:image/png;base64,{}">"#,
                BASE64.encode(LOGO_LIGHT_PNG)
            );
            assert!(page.contains(&source), "light logo: {page}");
            // Dark (and a browser without the setting): the white-wordmark logo.
            assert!(
                page.contains(&format!(
                    r#"src="data:image/png;base64,{}""#,
                    BASE64.encode(LOGO_PNG)
                )),
                "dark logo: {page}"
            );
            assert_ne!(LOGO_PNG, LOGO_LIGHT_PNG);
        }
    }

    #[tokio::test]
    async fn test_pages_load_nothing_from_the_network() {
        let page = callback_page(|s| s.with_app_url("https://app.actual.ai"), "s").await;
        assert!(
            page.contains("\r\nContent-Security-Policy: default-src 'none'; img-src data:; style-src 'unsafe-inline'\r\n"),
            "{page}"
        );
    }

    #[tokio::test]
    async fn test_app_url_is_escaped_and_must_be_http() {
        let page = callback_page(
            |s| s.with_app_url(r#"https://x.test/"><script>x</script>"#),
            "s",
        )
        .await;
        assert!(!page.contains("<script>"), "{page}");
        assert!(page.contains("&quot;&gt;&lt;script&gt;"), "{page}");

        for bad in [
            "javascript:alert(1)",
            "data:text/html,x",
            "",
            "app.actual.ai",
        ] {
            let page = callback_page(|s| s.with_app_url(bad), "s").await;
            assert!(!page.contains("<a "), "{bad}: {page}");
        }
    }

    #[tokio::test]
    async fn test_wait_for_code_state_mismatch() {
        let server = LoopbackServer::bind().await.unwrap();
        let port = server.port();
        let handle = tokio::spawn(async move {
            server
                .wait_for_code("expected-state", Duration::from_secs(5))
                .await
        });

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /callback?code=c&state=WRONG HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;

        let err = handle.await.unwrap().unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref m) if m.contains("state mismatch")),
            "expected state-mismatch error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_wait_for_code_error_param() {
        let server = LoopbackServer::bind().await.unwrap();
        let port = server.port();
        let handle =
            tokio::spawn(async move { server.wait_for_code("s", Duration::from_secs(5)).await });

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /callback?error=access_denied&error_description=nope HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;

        let err = handle.await.unwrap().unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref m) if m.contains("access_denied")),
            "expected authorization-failed error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_wait_for_code_error_param_drops_control_characters() {
        let server = LoopbackServer::bind().await.unwrap();
        let port = server.port();
        let handle =
            tokio::spawn(async move { server.wait_for_code("s", Duration::from_secs(5)).await });

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(
                b"GET /callback?error=access%1B[31m_denied%07&error_description=no%7Fpe HTTP/1.1\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;

        let err = handle.await.unwrap().unwrap_err();
        assert!(
            matches!(err, ActualError::ApiError(ref m)
                if m == "Authorization failed: access[31m_denied — nope"),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_wait_for_code_times_out() {
        let server = LoopbackServer::bind().await.unwrap();
        // No client connects; should time out quickly.
        let result = server.wait_for_code("s", Duration::from_millis(150)).await;
        assert!(
            matches!(result, Err(ActualError::ApiError(ref m)) if m.contains("Timed out")),
            "expected timeout error, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_redirect_uri_shape() {
        let server = LoopbackServer::bind().await.unwrap();
        let uri = server.redirect_uri();
        assert!(uri.starts_with("http://127.0.0.1:"));
        assert!(uri.ends_with("/callback"));
    }

    #[test]
    fn test_parse_query_bare_key() {
        // A param with no `=` exercises the `None` split branch.
        let q = parse_query("flag&code=c");
        assert_eq!(param(&q, "flag"), Some(String::new()));
        assert_eq!(param(&q, "code"), Some("c".to_string()));
    }

    #[test]
    fn test_percent_decode_invalid_hex_passthrough() {
        // %ZZ: to_digit returns None → bytes pass through unchanged.
        assert_eq!(percent_decode("%ZZ"), "%ZZ");
        assert_eq!(percent_decode("a%2"), "a%2");
    }

    #[tokio::test]
    async fn test_wait_for_code_skips_stray_request_then_succeeds() {
        let server = LoopbackServer::bind().await.unwrap();
        let port = server.port();
        let handle =
            tokio::spawn(async move { server.wait_for_code("s", Duration::from_secs(5)).await });

        // A stray request with no code/state (e.g. favicon) → 404, loop continues.
        let mut stray = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stray
            .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut sresp = Vec::new();
        let _ = stray.read_to_end(&mut sresp).await;
        assert!(String::from_utf8_lossy(&sresp).contains("404 Not Found"));

        // Then the real callback.
        let mut ok = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        ok.write_all(b"GET /callback?code=c&state=s HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut oresp = Vec::new();
        let _ = ok.read_to_end(&mut oresp).await;

        let redirect = handle.await.unwrap().unwrap();
        assert_eq!(redirect.code, "c");
    }

    #[tokio::test]
    async fn test_wait_for_code_error_without_description() {
        let server = LoopbackServer::bind().await.unwrap();
        let port = server.port();
        let handle =
            tokio::spawn(async move { server.wait_for_code("s", Duration::from_secs(5)).await });
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        // error param but NO error_description → exercises the empty-desc branch.
        stream
            .write_all(b"GET /callback?error=access_denied HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;
        let err = handle.await.unwrap().unwrap_err();
        assert!(matches!(err, ActualError::ApiError(ref m) if m.contains("access_denied")));
    }

    #[tokio::test]
    async fn test_wait_for_code_eof_without_crlf_uses_fallback_parse() {
        // Bytes with no CRLF, then EOF → read hits n==0 and the fallback
        // first-line parse runs, still extracting the code.
        let server = LoopbackServer::bind().await.unwrap();
        let port = server.port();
        let handle =
            tokio::spawn(
                async move { server.wait_for_code("s", Duration::from_millis(500)).await },
            );
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /callback?code=c&state=s")
            .await
            .unwrap(); // no CRLF
        stream.shutdown().await.unwrap(); // EOF
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;
        let result = handle.await.unwrap();
        assert!(
            result.is_ok(),
            "fallback parse should extract code: {result:?}"
        );
        assert_eq!(result.unwrap().code, "c");
    }

    #[tokio::test]
    async fn test_wait_for_code_oversized_without_crlf_is_rejected() {
        // >16 KiB with no CRLF → the cap branch rejects the request as
        // malformed rather than lossy-parsing past the cap.
        let server = LoopbackServer::bind().await.unwrap();
        let port = server.port();
        let handle =
            tokio::spawn(async move { server.wait_for_code("s", Duration::from_secs(5)).await });
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let big = vec![b'x'; 17 * 1024];
        stream.write_all(&big).await.unwrap();
        let _ = stream.shutdown().await;
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;
        let result = handle.await.unwrap();
        assert!(
            matches!(result, Err(ActualError::ApiError(ref m)) if m.contains("exceeded 16 KiB")),
            "expected malformed-rejection error, got: {result:?}"
        );
    }
}
