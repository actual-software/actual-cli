//! `actual report-bug` as an agent runs it: the preview sends nothing, and
//! `--send <id>` sends exactly the report the preview showed, or nothing.

use assert_cmd::Command;
use serde_json::Value;

const ORG: &str = "22222222-2222-4222-8222-222222222222";

fn signed_in(org: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("credentials.yaml"),
        format!(
            "access_token: cli-token\nrefresh_token: r\norganization_id: {org}\nmember_id: m\n"
        ),
    )
    .unwrap();
    dir
}

fn report_bug(config: &tempfile::TempDir, api: &str, extra: &[&str]) -> Command {
    let mut cmd = assert_cmd::cargo::cargo_bin_cmd!("actual");
    cmd.args([
        "report-bug",
        "--summary",
        "impl-check blocked on a rule that doesn't apply",
        "--command",
        "impl-check --json",
        "--rule",
        "cross-cutting-token-signing-1c57/R-A-001",
        "--exit-code",
        "1",
        "--json",
    ])
    .args(extra)
    .env("ACTUAL_CONFIG_DIR", config.path())
    .env("ACTUAL_API_URL", api)
    .env("ACTUAL_NO_TELEMETRY", "1")
    .env_remove("ACTUAL_CONFIG");
    cmd
}

fn preview(config: &tempfile::TempDir, api: &str) -> Value {
    let out = report_bug(config, api, &[])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

#[test]
fn the_preview_sends_nothing_and_send_sends_exactly_it() {
    let mut server = mockito::Server::new();
    let config = signed_in(ORG);
    let none = server.mock("POST", "/v1/bug-reports").expect(0).create();
    let shown = preview(&config, &server.url());
    none.assert();
    assert_eq!(shown["sent"], false);
    assert_eq!(shown["report"]["organization_id"], ORG);
    assert_eq!(
        shown["report"]["context"]["rule_ids"][0],
        "cross-cutting-token-signing-1c57::R-A-001"
    );
    let id = shown["report_id"].as_str().unwrap().to_string();
    assert_eq!(shown["report"]["client_report_id"], id.as_str());

    let sent = server
        .mock("POST", "/v1/bug-reports")
        .match_header("authorization", "Bearer cli-token")
        .match_body(mockito::Matcher::Json(shown["report"].clone()))
        .with_status(202)
        .with_body(r#"{"id":"0193aaaa-0000-4000-8000-000000000009"}"#)
        .expect(1)
        .create();
    let out = report_bug(&config, &server.url(), &["--send", &id])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    sent.assert();
    let answer: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(answer["id"], "0193aaaa-0000-4000-8000-000000000009");
}

#[test]
fn a_changed_report_or_another_sign_in_sends_nothing() {
    let mut server = mockito::Server::new();
    let shown_for = signed_in(ORG);
    let id = preview(&shown_for, &server.url())["report_id"]
        .as_str()
        .unwrap()
        .to_string();
    let none = server.mock("POST", "/v1/bug-reports").expect(0).create();
    // Signed in to another organization since it was shown.
    let other = signed_in("33333333-3333-4333-8333-333333333333");
    report_bug(&other, &server.url(), &["--send", &id])
        .assert()
        .code(2);
    // The same sign-in, but the summary changed.
    report_bug(
        &shown_for,
        &server.url(),
        &["--send", &id, "--error", "added later"],
    )
    .assert()
    .code(2);
    none.assert();
}

#[test]
fn signed_out_shows_the_report_and_refuses_to_send() {
    let mut server = mockito::Server::new();
    let none = server.mock("POST", "/v1/bug-reports").expect(0).create();
    let config = tempfile::tempdir().unwrap();
    let shown = preview(&config, &server.url());
    assert_eq!(shown["signed_in"], false);
    assert!(shown["report"].get("organization_id").is_none());
    let id = shown["report_id"].as_str().unwrap().to_string();
    let out = report_bug(&config, &server.url(), &["--send", &id])
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    assert!(String::from_utf8_lossy(&out).contains("actual login"));
    none.assert();
}

#[test]
fn refusals_say_what_to_do_and_only_outages_are_retried_once() {
    for (status, body, retry_after, calls, says) in [
        (
            429,
            r#"{"message":"Too many"}"#,
            Some("120"),
            1,
            "Wait 2 minutes,",
        ),
        (
            429,
            r#"{"message":"Too many"}"#,
            Some("60"),
            1,
            "Wait 1 minute,",
        ),
        (
            500,
            r#"{"message":"boom db"}"#,
            None,
            1,
            "Try again in a few minutes",
        ),
        (
            503,
            r#"{"error":"bug_reports_off","message":"off"}"#,
            None,
            1,
            "can't be sent from",
        ),
        (
            502,
            r#"{"error":"not_sent","message":"Couldn't send your report. Try again."}"#,
            None,
            2,
            "Try again",
        ),
    ] {
        let mut server = mockito::Server::new();
        let config = signed_in(ORG);
        let id = preview(&config, &server.url())["report_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut mock = server
            .mock("POST", "/v1/bug-reports")
            .with_status(status)
            .with_body(body);
        if let Some(seconds) = retry_after {
            mock = mock.with_header("retry-after", seconds);
        }
        let mock = mock.expect(calls).create();
        let out = report_bug(&config, &server.url(), &["--send", &id])
            .assert()
            .code(3)
            .get_output()
            .stderr
            .clone();
        mock.assert();
        let stderr = String::from_utf8_lossy(&out);
        assert!(stderr.contains(says), "HTTP {status}: {stderr}");
        // The CLI's own words, never the server's internals.
        assert!(
            !stderr.contains("API returned") && !stderr.contains("boom"),
            "HTTP {status}: {stderr}"
        );
    }
}

#[test]
fn an_unreachable_api_or_a_bad_argument_sends_nothing_and_says_what_to_do() {
    let config = signed_in(ORG);
    let unreachable = "http://127.0.0.1:1";
    let id = preview(&config, unreachable)["report_id"]
        .as_str()
        .unwrap()
        .to_string();
    let out = report_bug(&config, unreachable, &["--send", &id])
        .assert()
        .code(3)
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8_lossy(&out);
    assert!(stderr.contains("Couldn't reach Actual"), "{stderr}");
    assert!(!stderr.contains("127.0.0.1"), "{stderr}");

    let rules: Vec<String> = (0..21)
        .flat_map(|n| ["--rule".to_string(), format!("doc-{n}::R-A-001")])
        .collect();
    let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
    let out = report_bug(&config, unreachable, &rules)
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8_lossy(&out);
    assert!(stderr.contains("at most 20"), "{stderr}");
    assert!(!stderr.contains("config.yaml"), "{stderr}");
}

#[test]
fn a_404_says_whether_the_sign_in_lost_access_or_actual_takes_no_reports() {
    for (body, code, says) in [
        (
            r#"{"error":"not_found","message":"organization not found or not accessible"}"#,
            2,
            "no longer has access",
        ),
        (
            r#"{"message":"Route POST:/v1/bug-reports not found","error":"Not Found"}"#,
            3,
            "can't be sent to this Actual installation yet",
        ),
    ] {
        let mut server = mockito::Server::new();
        let config = signed_in(ORG);
        let id = preview(&config, &server.url())["report_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mock = server
            .mock("POST", "/v1/bug-reports")
            .with_status(404)
            .with_body(body)
            .expect(1)
            .create();
        let out = report_bug(&config, &server.url(), &["--send", &id])
            .assert()
            .code(code)
            .get_output()
            .stderr
            .clone();
        mock.assert();
        let stderr = String::from_utf8_lossy(&out);
        assert!(stderr.contains(says), "{body}: {stderr}");
    }
}
