//! `actual report-bug` — report a bug in actual to Actual.
//!
//! Without `--send` nothing leaves this machine: the command prints the exact
//! report and an id computed from it. `--send <id>` builds the report again
//! from the same arguments and sends it only when it still has that id, so
//! what is sent is what was shown. The id is the report's `client_report_id`,
//! so sending the same report twice records it once.
//!
//! The report holds the summary and error with secrets, emails and home
//! directories removed, the `actual` subcommand and flag names (never their
//! values), rule keys, the exit code, the CLI version, the OS, the coding
//! agent, and the signed-in organization. Nothing is read from disk.

use clap::CommandFactory;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::api::client::BugReportReply;
use crate::api::{resolve_api_url, ActualApiClient};
use crate::auth::{refresh, store};
use crate::cli::args::{Cli, ReportBugArgs};
use crate::error::ActualError;
use crate::reason_text::shareable_within;

/// The most characters of the summary and of the error a report carries.
const MAX_SUMMARY: usize = 4_000;
const MAX_ERROR: usize = 2_000;
/// The most rules, and the most words of a command, the server takes.
const MAX_RULES: usize = 20;
const MAX_COMMAND_WORDS: usize = 16;

#[derive(Serialize, Debug, Clone, PartialEq)]
struct Context {
    cli_version: &'static str,
    os: &'static str,
    agent: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    rule_ids: Vec<String>,
}

/// The report as it is sent: `POST /v1/bug-reports`'s body.
#[derive(Serialize, Debug, Clone, PartialEq)]
struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    organization_id: Option<String>,
    client_report_id: String,
    text: String,
    context: Context,
}

pub fn exec(args: &ReportBugArgs) -> Result<(), ActualError> {
    let organization = store::load()?.map(|creds| creds.organization_id);
    let report = build(
        args,
        organization,
        super::hook_host::agent_host(|name| std::env::var(name).ok()),
    )?;
    match &args.send {
        None => {
            print!("{}", preview(&report, args.json)?);
            Ok(())
        }
        Some(id) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| ActualError::InternalError(format!("failed to build tokio runtime: {e}")))?
            .block_on(send(report, id, args.json)),
    }
}

/// The report `args` describe, for `organization` when signed in.
fn build(
    args: &ReportBugArgs,
    organization: Option<String>,
    agent: &'static str,
) -> Result<Report, ActualError> {
    let text = shareable_within(&args.summary, MAX_SUMMARY).ok_or_else(|| {
        ActualError::InvalidArgument("Write a summary of what went wrong.".to_string())
    })?;
    if args.rules.len() > MAX_RULES {
        return Err(ActualError::InvalidArgument(format!(
            "Name at most {MAX_RULES} rules in one report."
        )));
    }
    let mut rule_ids = args.rules.clone();
    rule_ids.dedup();
    let context = Context {
        cli_version: env!("CARGO_PKG_VERSION"),
        os: match std::env::consts::OS {
            "linux" => "linux",
            "macos" => "macos",
            "windows" => "windows",
            _ => "other",
        },
        agent,
        command: args.command.as_deref().map(reduce_command),
        exit_code: args.exit_code,
        error: args
            .error
            .as_deref()
            .and_then(|e| shareable_within(e, MAX_ERROR))
            .map(|e| fit_utf16(&e, MAX_ERROR)),
        rule_ids,
    };
    let mut report = Report {
        organization_id: organization,
        client_report_id: String::new(),
        text,
        context,
    };
    report.client_report_id = report_id(&report);
    Ok(report)
}

/// A UUID made from the report itself, so the same report always has the
/// same id and any change to it, its organization included, changes the id.
fn report_id(report: &Report) -> String {
    let mut unsigned = report.clone();
    unsigned.client_report_id = String::new();
    let canonical = serde_json::to_vec(&unsigned).expect("a report always serializes");
    let digest = Sha256::digest(&canonical);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// At most `max` UTF-16 code units of `text`, as the server counts them.
fn fit_utf16(text: &str, max: usize) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

/// `command` reduced to the `actual` subcommand path and the flag names it
/// passed, read against actual's own command tree: every value, path,
/// positional and unknown word is dropped. A command that names no `actual`
/// subcommand is `<unknown>`.
fn reduce_command(command: &str) -> String {
    let words = split_words(command);
    let mut words = words.iter().map(String::as_str).peekable();
    if words
        .peek()
        .is_some_and(|w| *w == "actual" || w.ends_with("/actual"))
    {
        words.next();
    }
    let mut tree = Cli::command();
    tree.build();
    let mut current = &tree;
    let mut out: Vec<String> = Vec::new();
    while let Some(word) = words.peek() {
        match current.find_subcommand(word) {
            Some(sub) => {
                out.push(sub.get_name().to_string());
                current = sub;
                words.next();
            }
            None => break,
        }
    }
    if out.is_empty() {
        return "<unknown>".to_string();
    }
    let flag_name = |name: &str| {
        let mut chars = name.chars();
        chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    while let Some(word) = words.next() {
        let (arg, inline_value) = if let Some(long) = word.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, _)) => (name, true),
                None => (long, false),
            };
            let arg = current.get_arguments().find(|a| {
                a.get_long() == Some(name)
                    || a.get_all_aliases().is_some_and(|all| all.contains(&name))
            });
            (arg.map(|a| (a, format!("--{name}"))), value)
        } else if let Some(short) = word.strip_prefix('-').filter(|s| !s.is_empty()) {
            let c = short.chars().next().unwrap();
            let arg = current.get_arguments().find(|a| a.get_short() == Some(c));
            (arg.map(|a| (a, format!("-{c}"))), short.len() > 1)
        } else {
            (None, false)
        };
        if let Some((arg, name)) = arg {
            if flag_name(name.trim_start_matches('-')) {
                out.push(name);
            }
            if arg.get_action().takes_values() && !inline_value {
                words.next();
            }
        }
    }
    out.truncate(MAX_COMMAND_WORDS);
    out.join(" ")
}

/// `text` split into words as a shell would, honouring single and double
/// quotes and backslashes, so a quoted value stays one word.
fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// What the command prints when it doesn't send.
fn preview(report: &Report, json: bool) -> Result<String, ActualError> {
    let id = &report.client_report_id;
    if json {
        let value = serde_json::json!({
            "sent": false,
            "report_id": id,
            "signed_in": report.organization_id.is_some(),
            "report": report,
        });
        return Ok(format!("{}\n", serde_json::to_string_pretty(&value)?));
    }
    let mut text = String::from("This is the report. Nothing has been sent.\n\n");
    text.push_str(&serde_json::to_string_pretty(report)?);
    text.push_str("\n\n");
    if report.organization_id.is_none() {
        text.push_str(
            "You're signed out, so it has no organization. Run actual login, then show \
             the report again before you send it.\n",
        );
    } else {
        text.push_str(&format!(
            "When you send it, Actual links it to your account, never to your email address.\n\
             To send it, run the same command again in the same place with --send {id}\n"
        ));
    }
    Ok(text)
}

/// Send `report` when it still has `shown_id`; one retry of the same report
/// when api-service or PostHog couldn't take it.
async fn send(report: Report, shown_id: &str, json: bool) -> Result<(), ActualError> {
    if report.organization_id.is_none() {
        return Err(ActualError::NotLoggedIn);
    }
    if report.client_report_id != shown_id.trim() {
        return Err(ActualError::BugReportChanged);
    }
    let creds = store::load()?.ok_or(ActualError::NotLoggedIn)?;
    let creds = refresh::ensure_fresh(creds).await?;
    let client = ActualApiClient::new(&resolve_api_url(None))?.with_bearer(&creds.access_token);
    let unreachable = |_| {
        ActualError::BugReportNotSent(
            "Couldn't reach Actual. Check your connection, then send it again.".to_string(),
        )
    };
    let mut reply = client.post_bug_report(&report).await.map_err(unreachable)?;
    if retryable(&reply) {
        reply = client.post_bug_report(&report).await.map_err(unreachable)?;
    }
    match reply {
        BugReportReply::Sent { id } => {
            if json {
                println!("{}", serde_json::json!({ "sent": true, "id": id }));
            } else {
                println!(
                    "Sent to Actual. Your report ID is {id}; mention it if you contact us about this."
                );
            }
            Ok(())
        }
        BugReportReply::Refused {
            status,
            error,
            message,
            retry_after_seconds,
        } => Err(refusal(status, error, message, retry_after_seconds)),
    }
}

/// Whether an answer may be tried once more: PostHog didn't take it, or
/// api-service couldn't check the sign-in. Never a refusal or a rate limit.
fn retryable(reply: &BugReportReply) -> bool {
    match reply {
        BugReportReply::Refused { status: 502, .. } => true,
        BugReportReply::Refused {
            status: 503, error, ..
        } => error.as_deref() != Some("bug_reports_off"),
        _ => false,
    }
}

fn refusal(
    status: u16,
    error: Option<String>,
    message: Option<String>,
    retry_after_seconds: Option<u64>,
) -> ActualError {
    let not_sent = |text: &str| ActualError::BugReportNotSent(text.to_string());
    match (status, error.as_deref()) {
        (401, _) => ActualError::NotLoggedIn,
        (403, _) => ActualError::OrgMismatch {
            message: message
                .unwrap_or_else(|| "Your sign-in can't report for this organization.".to_string()),
            hint: "actual login  (for your organization), then show the report again".to_string(),
        },
        (429, _) => {
            let minutes = retry_after_seconds.map_or(10, |s| s.div_ceil(60).max(1));
            let unit = if minutes == 1 { "minute" } else { "minutes" };
            not_sent(&format!(
                "Too many reports right now. Wait {minutes} {unit}, then send it again."
            ))
        }
        (503, Some("bug_reports_off")) => {
            not_sent("Bug reports can't be sent from this installation. Contact your Actual admin.")
        }
        // Actual answers this when the sign-in's membership in its organization is gone.
        (404, Some("not_found")) => ActualError::OrgMismatch {
            message: "Your sign-in no longer has access to this organization.".to_string(),
            hint: "actual login  (for your organization), then show the report again".to_string(),
        },
        (404, _) => not_sent("Bug reports can't be sent to this Actual installation yet."),
        _ => not_sent("Couldn't send the report. Try again in a few minutes."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn args(extra: &[&str]) -> ReportBugArgs {
        let mut argv = vec!["actual", "report-bug"];
        if !extra.contains(&"--summary") {
            argv.extend(["--summary", "plan-check panicked"]);
        }
        argv.extend_from_slice(extra);
        match Cli::parse_from(argv).command {
            crate::cli::args::Command::ReportBug(args) => args,
            other => panic!("expected report-bug, got {other:?}"),
        }
    }

    #[test]
    fn a_command_keeps_only_its_subcommands_and_flag_names() {
        for (command, reduced) in [
            (
                "plan-check --plan-file x.md --json",
                "plan-check --plan-file --json",
            ),
            (
                "actual plan-check --plan-file=/home/jane/plan.md",
                "plan-check --plan-file",
            ),
            (
                "/usr/local/bin/actual impl-check --json",
                "impl-check --json",
            ),
            // A value that looks like a flag is still the flag's value.
            ("plan-check --plan-file --json", "plan-check --plan-file"),
            ("rules brief --file src/payments.ts", "rules brief --file"),
            ("adr show 1c57-token-signing", "adr show"),
            ("advisor \"why is acme-billing slow\"", "advisor"),
            ("whoami --check --token=abc --not-a-flag", "whoami --check"),
            ("plan-check-override --rule a::R-1", "check-override --rule"),
            ("cat ~/.ssh/id_rsa", "<unknown>"),
            ("", "<unknown>"),
        ] {
            assert_eq!(reduce_command(command), reduced, "{command}");
        }
    }

    #[test]
    fn rules_are_taken_in_both_forms_and_refused_without_their_document() {
        let a = args(&[
            "--rule",
            "cross-cutting-token-signing-1c57/R-A-001",
            "--rule",
            "doc::EXC-2",
        ]);
        assert_eq!(
            a.rules,
            ["cross-cutting-token-signing-1c57::R-A-001", "doc::EXC-2"]
        );
        let refused = Cli::try_parse_from([
            "actual",
            "report-bug",
            "--summary",
            "x",
            "--rule",
            "R-A-001",
        ]);
        assert!(refused.is_err());
    }

    #[test]
    fn the_summary_and_error_lose_secrets_and_the_error_is_cut() {
        let token = format!("ghp_{}", "xY7".repeat(12));
        // Two UTF-16 units each, as the server counts them.
        let error = format!(
            "{token} at /home/jane/app for jane@acme.com {}",
            "😀".repeat(3_000)
        );
        let report = build(
            &args(&["--error", &error, "--summary", "fails for jane@acme.com"]),
            Some("org".into()),
            "other",
        )
        .unwrap();
        assert_eq!(report.text, "fails for [redacted]");
        let sent = report.context.error.unwrap();
        assert!(
            sent.starts_with("[redacted] at ~/app for [redacted] 😀"),
            "{sent}"
        );
        // Cut on a character, never inside one: an emoji can't fill the last unit.
        assert_eq!(sent.encode_utf16().count(), MAX_ERROR - 1);
    }

    #[test]
    fn the_id_is_the_reports_own_and_changes_with_it() {
        let a = build(&args(&["--error", "boom"]), Some("org-a".into()), "codex").unwrap();
        let again = build(&args(&["--error", "boom"]), Some("org-a".into()), "codex").unwrap();
        assert_eq!(a.client_report_id, again.client_report_id);
        assert!(uuid::Uuid::parse_str(&a.client_report_id).is_ok());
        for other in [
            build(&args(&["--error", "boom!"]), Some("org-a".into()), "codex").unwrap(),
            build(&args(&["--error", "boom"]), Some("org-b".into()), "codex").unwrap(),
            build(&args(&["--error", "boom"]), None, "codex").unwrap(),
        ] {
            assert_ne!(a.client_report_id, other.client_report_id);
        }
    }

    #[test]
    fn a_blank_summary_is_refused() {
        let refused = Cli::try_parse_from(["actual", "report-bug", "--summary", "   "]);
        assert!(refused.is_err());
    }
}
