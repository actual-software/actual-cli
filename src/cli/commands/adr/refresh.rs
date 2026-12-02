//! `actual adr refresh`: bring `.actual/rules/` in step with the
//! repository's decisions, as the plugin's hooks do before each call, and
//! report the files under `docs/adr/` that aren't normalized, and signed in
//! the files `create --all` would send, when either list changes.
//!
//! Signed out it reads `docs/adr/`. Signed in it reads the repository's
//! decisions in Actual AI within `--timeout-ms`, and leaves every rule file
//! as it is when Actual AI is slow or can't be reached. It always exits 0,
//! so a hook that runs it can't fail on it; what went wrong is in the
//! report.
//!
//! Signed in, a refresh reads only the decisions that changed since the
//! last one (`updated_since`, the last read's `as_of`), and reads every
//! decision when the last full read is [`FULL_READ_EVERY`] old, the
//! connected repository changed, or a changed-since read fails. A full read
//! that fails or runs out of time waits [`full_read_retry`] before the next,
//! doubling each time, and the refreshes in between ask only for what
//! changed. Only a full read removes the rule file of a decision deleted
//! outright, and lists the files `create --all` would send. It reads nothing
//! between calls.
//!
//! It never renews a sign-in itself. Actual AI rotates refresh tokens, so a
//! renewal cut off by the time box, or by the hook's own timeout, would spend
//! the stored refresh token and sign the person out. An access token about to
//! expire starts a detached `actual whoami --check` instead, which renews it
//! under the store's lock and finishes after this process is gone, and the
//! rule files stay as they are until the next refresh.
//!
//! What the refresh remembers about a checkout, [`Record`], lives under the
//! user's config directory, one file per checkout, written under the
//! directory's lock as [`brief_ledger`] writes, so two hooks at once keep
//! each other's entries. A record that can't be read starts empty, which
//! only means existing rule files are met again. One that can't be saved is
//! reported, since rule files then stop following their decisions.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use serde::Serialize;

use super::{json_text, pick_repo, runtime, today, RepoPick, Session};
use crate::adr::context_file::Policy;
use crate::adr::elsewhere::{self, FolderCount};
use crate::adr::files::{rule_files_by_id, DECISION_DIR, RULES_DIR};
use crate::adr::header::REPOSITORY_ROOT;
use crate::adr::refresh::{
    self as core, Applied, ChangedSince, CloudRule, ConnectedRepo, FullReadFailures, Governing,
    Origin, Planner, Record, RuleSource, Unnormalized, Unresolved, RECORD_FORMAT,
};
use crate::api::adr_types::Decision;
use crate::api::{resolve_api_url, ActualApiClient};
use crate::auth::refresh::{needs_refresh, turned_down};
use crate::auth::store::{self, StoredCredentials};
use crate::cli::args::{AdrApiOptions, AdrRefreshArgs};
use crate::cli::commands::advisor::origin_remote_url;
use crate::cli::commands::brief_ledger;
use crate::cli::commands::sync::resolve_cwd;
use crate::cli::ui::theme;
use crate::error::ActualError;

/// The directory under the config directory the records live in.
const DIR_NAME: &str = "adr-refresh";

/// How long a record write waits for another refresh's.
const LOCK_WAIT: Duration = Duration::from_millis(500);

/// How many files that aren't normalized the message names; `--json` lists
/// them all. A repository of hundreds of generated ADRs otherwise put every
/// path in the message, which the plugin hands to its agent.
const LISTED: usize = 10;

/// The plugin skill that drafts a repository's first decisions.
pub(super) const BOOTSTRAP_SKILL: &str = "adr-bootstrap";

/// The recommendation when no decision governs but files under `docs/adr/`
/// record decisions in another format: convert them with `actual adr
/// normalize` before drafting new ones, so the new ones don't repeat them.
pub(super) const NORMALIZE: &str = "normalize";

/// Which decisions the refresh followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Mode {
    /// The files under `docs/adr/`.
    SignedOut,
    /// The repository's decisions in Actual AI.
    SignedIn,
}

/// What a refresh did, for `--json`. `message` is set when a person should
/// hear about it: rule files changed, a list did, or no decision governs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Report {
    pub(super) mode: Mode,
    pub(super) written: Vec<String>,
    pub(super) rewritten: Vec<String>,
    pub(super) removed: Vec<String>,
    /// Signed in, whether `.actual/rules/` was left as it is because Actual
    /// AI couldn't be read in time.
    pub(super) kept: bool,
    pub(super) unnormalized: Vec<Unnormalized>,
    pub(super) unnormalized_changed: bool,
    /// Signed in, when Actual AI was read: the files under `docs/adr/` that
    /// `create --all` would send.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) create_all: Option<Vec<String>>,
    pub(super) create_all_changed: bool,
    /// What to do next when the refresh read the repository's decisions,
    /// none governs, and that's news: `normalize` when files under
    /// `docs/adr/` aren't normalized or other tools' folders hold ADRs
    /// (`normalize --move` brings those in), so they're converted rather
    /// than drafted again, and otherwise the skill that drafts the first
    /// ones. Signed in with no connected repository, those files are all
    /// there is to read, and only `normalize` is recommended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) recommendation: Option<&'static str>,
    pub(super) message: Option<String>,
    pub(super) problems: Vec<String>,
}

pub(super) fn exec_refresh(args: &AdrRefreshArgs) -> Result<(), ActualError> {
    let root = args.root.clone().unwrap_or_else(resolve_cwd);
    let report = refresh(&root, args, &today(), record_dir().as_deref());
    if args.api.json {
        println!("{}", json_text(&report));
    } else {
        print!("{}", render(&report));
    }
    Ok(())
}

/// Refresh `root`'s rule files and check its unnormalized list, keeping the
/// record under `dir`. With no `dir`, or a record that can't be saved there,
/// the report says so among its problems.
pub(super) fn refresh(
    root: &Path,
    args: &AdrRefreshArgs,
    today: &str,
    dir: Option<&Path>,
) -> Report {
    let started_at = Utc::now();
    let record = dir.map(|dir| load(dir, root)).unwrap_or_default();
    let scan = core::scan_docs(root, today);
    // Other tools' folders, read only when a recommendation needs them.
    let other_folders = OnceCell::new();
    let elsewhere = || other_folders.get_or_init(|| elsewhere::find(root).counts());
    let on_disk = rule_files_by_id(root);
    let mut problems = Vec::new();
    let mut repo = record.connected_repo.clone();
    let mut unresolved = record.unresolved.clone();
    // Whether this refresh learned which repository the checkout is, so it
    // writes `repo` and `unresolved` back. One that learned nothing (a read
    // cut off before the lookup) leaves them as the record has them at save
    // time, which a background read may have set meanwhile.
    let mut repo_learned = false;
    let mut create_all = None;
    // Signed in, why no connected repository is the checkout's.
    let mut no_repo: Option<String> = None;
    // What this refresh learned of the changed-since point, applied to the
    // record as it is at save time: a background read may have saved a
    // newer one meanwhile.
    let mut since = Since::Keep;
    let (mode, plan, mut governing) = match store::load() {
        Ok(None) => (
            Mode::SignedOut,
            Some(core::plan_from_docs(root, &scan, &on_disk, &record)),
            Some(Governing {
                origin: Origin::DocsAdr,
                any: scan.decisions.iter().any(|doc| doc.governs),
            }),
        ),
        Ok(Some(creds)) if needs_refresh(&creds) => {
            let problem = if turned_down(&creds) {
                "Actual AI turned down your sign-in's renewal, so the rule files were left as \
                 they are. Sign in again with `actual login`."
            } else {
                // A renewal holding the sign-in's lock is left to finish, so an
                // outage can't queue renewers at the rate the refresh is called.
                if !matches!(store::try_lock(), Ok(None)) {
                    spawn_renewal();
                }
                "Your sign-in is being renewed in the background, so the rule files were left \
                 as they are until the next refresh."
            };
            problems.push(problem.to_string());
            (Mode::SignedIn, None, None)
        }
        Ok(Some(creds)) => {
            let cached = Cached {
                repo: repo.as_ref(),
                unresolved: unresolved.as_ref(),
                changed_since: record.changed_since.as_ref(),
                failures: record.full_read_failures.as_ref(),
                full: args.full,
                missing: record.rules.iter().any(|(id, entry)| {
                    entry.origin == Origin::ActualAi && !on_disk.contains_key(id)
                }),
            };
            match read_cloud(root, &creds, &args.api, args.timeout_ms, cached) {
                Ok(read) => {
                    let sources = rule_sources(&read.decisions);
                    let plan =
                        core::plan_from_cloud(root, &sources, &on_disk, &record, read.complete);
                    since = match (read.as_of, read.complete) {
                        (Some(as_of), false) => Since::Advanced {
                            repo_id: read.connected.repo_id.clone(),
                            as_of,
                        },
                        (as_of, _) => Since::Set(as_of.map(|as_of| ChangedSince {
                            repo_id: read.connected.repo_id.clone(),
                            as_of,
                            full_read_at: Utc::now(),
                        })),
                    };
                    // What every decision says, only a full read knows.
                    let governing = read.complete.then(|| Governing {
                        origin: Origin::ActualAi,
                        any: sources
                            .iter()
                            .any(|(_, rule)| matches!(rule, CloudRule::Governs(_))),
                    });
                    if read.complete {
                        create_all = Some(super::batch::unsent_paths(
                            root,
                            &read.decisions,
                            &read.connected.org_id,
                            &read.connected.remote,
                            today,
                            None,
                        ));
                    }
                    repo = Some(read.connected);
                    unresolved = None;
                    repo_learned = true;
                    (Mode::SignedIn, Some(plan), governing)
                }
                Err(Unread::NoRepo(lookup)) => {
                    // Said once, and again only when the lookup finds
                    // something else.
                    if !unresolved.as_ref().is_some_and(|last| lookup.repeats(last)) {
                        problems.push(format!(
                            "No connected repository to read decisions for: {}, {KEPT}.",
                            lookup.reason
                        ));
                    }
                    // No decision in Actual AI can be read, so the files
                    // under `docs/adr/` say whether none governs, and only
                    // their conversion, or the move of other tools' ADRs,
                    // is worth recommending: `--push` and `create` need
                    // the connected repository. Other tools' folders are
                    // read only for a recommendation that would be news.
                    let found = Governing {
                        origin: Origin::DocsAdr,
                        any: scan.decisions.iter().any(|doc| doc.governs),
                    };
                    let governing = (!scan.unnormalized.is_empty()
                        || (!args.full
                            && found.none_is_news(record.governing)
                            && !elsewhere().is_empty()))
                    .then_some(found);
                    no_repo = Some(lookup.reason.clone());
                    repo = None;
                    unresolved = Some(lookup);
                    repo_learned = true;
                    (Mode::SignedIn, None, governing)
                }
                Err(Unread::Waiting(connected)) => {
                    repo = Some(connected);
                    unresolved = None;
                    repo_learned = true;
                    (Mode::SignedIn, None, None)
                }
                Err(Unread::Failed {
                    problem,
                    found,
                    full_read,
                    cut_off,
                }) => {
                    let full_cut_off = full_read && cut_off;
                    // A read of every decision that never fits the time box
                    // finishes in the background instead, so the repository
                    // gets the as_of its next refresh reads changes from.
                    // The slot is claimed under the record's lock first, so
                    // refreshes cut off together (Codex runs a Stop's hooks at
                    // once) start one between them.
                    // Only the first, on a checkout no read has reached yet,
                    // promises the rule files: one after it may never finish
                    // either.
                    match (full_cut_off && !args.full)
                        .then(|| dir.map(|dir| claim_background_read(dir, root)))
                        .flatten()
                    {
                        Some(Claim::Started { first }) => {
                            spawn_background_read(root, &args.api);
                            problems.push(if first {
                                BACKGROUND_READ_STARTED.to_string()
                            } else {
                                problem
                            });
                        }
                        _ => problems.push(problem),
                    }
                    // A full read of a known repository that fails or is
                    // cut off makes the next wait; a changed-since read that
                    // failed fell back to one already.
                    if let Some(read) = found.as_ref().filter(|_| full_read) {
                        since = Since::FullReadFailed {
                            repo_id: read.repo_id.clone(),
                        };
                    }
                    if found.is_some() {
                        repo = found;
                        unresolved = None;
                        repo_learned = true;
                    }
                    (Mode::SignedIn, None, None)
                }
                Err(Unread::Refused(problem)) => {
                    problems.push(problem);
                    repo = None;
                    repo_learned = true;
                    since = Since::Set(None);
                    (Mode::SignedIn, None, None)
                }
            }
        }
        Err(e) => {
            problems.push(format!(
                "Couldn't read your sign-in ({e}), so the rule files were left as they are."
            ));
            (Mode::SignedIn, None, None)
        }
    };
    // A background read (`--full`) reports to no one, so it leaves the
    // notices' record as it is, and the next foreground refresh says what's
    // news.
    if args.full {
        governing = None;
        create_all = None;
    }
    let kept = plan.is_none();
    let (applied, set, drop) = core::apply(root, plan.unwrap_or_default());
    let list = core::list_fingerprint(&scan.unnormalized);
    let unnormalized_changed = match &record.unnormalized {
        Some(last) => *last != list,
        None => !scan.unnormalized.is_empty(),
    };
    let create_all_print = create_all.as_deref().map(core::paths_fingerprint);
    let create_all_changed = match (&create_all, &record.create_all) {
        (Some(_), Some(last)) => create_all_print.as_ref() != Some(last),
        (Some(list), None) => !list.is_empty(),
        (None, _) => false,
    };
    let recommendation = governing
        .is_some_and(|found| found.none_is_news(record.governing))
        .then(|| {
            if scan.unnormalized.is_empty() && elsewhere().is_empty() {
                BOOTSTRAP_SKILL
            } else {
                NORMALIZE
            }
        });
    let unrecorded = keep(dir, root, |record| {
        record.apply_edits(&set, &drop);
        if !args.full {
            record.unnormalized = Some(list);
        }
        if repo_learned {
            record.connected_repo = repo;
            record.unresolved = unresolved;
        }
        record.governing = governing.or(record.governing);
        match since {
            Since::Keep => {}
            // A full read that came back, or a refused one: the record
            // starts over.
            Since::Set(changed_since) => {
                record.changed_since = changed_since;
                record.full_read_failures = None;
            }
            Since::Advanced { repo_id, as_of } => {
                if let Some(last) = record
                    .changed_since
                    .as_mut()
                    .filter(|last| last.repo_id == repo_id)
                {
                    // ISO times in UTC compare as text; keep the later.
                    if as_of > last.as_of {
                        last.as_of = as_of;
                    }
                }
            }
            Since::FullReadFailed { repo_id } => {
                let now = Utc::now();
                match record
                    .full_read_failures
                    .as_mut()
                    .filter(|last| last.repo_id == repo_id)
                {
                    // Refreshes cut off together count once: one that
                    // started before the last failure was saved adds none.
                    Some(last) if (started_at..=now).contains(&last.last_at) => {}
                    Some(last) => {
                        last.count = last.count.saturating_add(1);
                        last.last_at = now;
                    }
                    None => {
                        record.full_read_failures = Some(FullReadFailures {
                            repo_id,
                            count: 1,
                            last_at: now,
                        })
                    }
                }
            }
        }
        if create_all_print.is_some() {
            record.create_all = create_all_print;
        }
    });
    problems.extend(applied.problems.iter().cloned());
    problems.extend(unrecorded);
    let message = message(
        mode,
        &applied,
        unnormalized_changed.then_some(scan.unnormalized.as_slice()),
        create_all.as_deref().filter(|_| create_all_changed),
        recommendation.map(|next| Recommend {
            next,
            unnormalized: scan.unnormalized.len(),
            legacy: scan.unnormalized.iter().filter(|file| file.legacy).count(),
            elsewhere: if next == NORMALIZE {
                elsewhere().as_slice()
            } else {
                &[]
            },
        }),
        no_repo.as_deref(),
    );
    Report {
        mode,
        written: applied.written,
        rewritten: applied.rewritten,
        removed: applied.removed,
        kept,
        unnormalized: scan.unnormalized,
        unnormalized_changed,
        create_all,
        create_all_changed,
        recommendation,
        message,
        problems,
    }
}

/// Bring decision `adr_id`'s rule file in step with its file under
/// `docs/adr/` at once, as each signed-out change does. `changed` says the
/// caller changed what the rule file says, so a file the record doesn't know
/// is rewritten too. A decision whose file is gone, or no longer governs,
/// loses whatever rule file names it.
pub(super) fn refresh_decision(
    root: &Path,
    adr_id: &str,
    today: &str,
    dir: Option<&Path>,
    changed: bool,
) -> Applied {
    let scan = core::scan_docs(root, today);
    if let Some(file) = scan
        .unnormalized
        .iter()
        .find(|file| file.adr_id.as_deref() == Some(adr_id))
    {
        // As on a hook's refresh, the rule file stays until the file reads again.
        return Applied {
            problems: vec![format!(
                "{} isn't normalized ({}), so its rule file was left as it is",
                file.path,
                file.reasons.join(" ")
            )],
            ..Applied::default()
        };
    }
    let record = dir.map(|dir| load(dir, root)).unwrap_or_default();
    let on_disk = rule_files_by_id(root);
    let mut planner = Planner::new(root, &on_disk, &record);
    let doc = scan
        .decisions
        .iter()
        .find(|doc| doc.source.adr_id == adr_id);
    let source = doc.filter(|doc| doc.governs).map(|doc| &doc.source);
    planner.decision(adr_id, source, Origin::DocsAdr, changed);
    let (mut applied, set, drop) = core::apply(root, planner.plan);
    applied.record_problem = keep(dir, root, |record| record.apply_edits(&set, &drop));
    applied
}

// ── Actual AI ──────────────────────────────────────────────────────────────

/// What a refresh that couldn't read Actual AI leaves the rule files as.
const KEPT: &str = "so the rule files were left as they are";

/// How long a lookup that found no connected repository holds, for the same
/// organization and origin remote, before a refresh looks again.
const RECHECK_UNRESOLVED: chrono::TimeDelta = chrono::TimeDelta::minutes(10);

/// How old the last read of every decision gets before a refresh reads every
/// decision again instead of only what changed, so a decision deleted
/// outright loses its rule file. Counted when a refresh runs; nothing runs
/// in between.
const FULL_READ_EVERY: chrono::TimeDelta = chrono::TimeDelta::minutes(10);

/// The time box of a read of every decision started in the background.
const BACKGROUND_TIMEOUT_MS: u64 = 60_000;

/// How long after starting a background read a refresh waits before it
/// starts another, longer than one can take, so at most one runs.
const BACKGROUND_READ_EVERY: chrono::TimeDelta = chrono::TimeDelta::minutes(2);

/// What a refresh cut off while a background read brings the rule files up
/// to date reports instead of the time-out.
const BACKGROUND_READ_STARTED: &str = "Your rule files will be up to date within a minute.";

/// How a refresh changes the record's changed-since point.
enum Since {
    Keep,
    Set(Option<ChangedSince>),
    /// A read of every decision of this repository failed or was cut off.
    FullReadFailed {
        repo_id: String,
    },
    /// A changed-since read: the as_of it got, applied to the record as it is
    /// at save time, so a newer full read a background refresh saved
    /// meanwhile keeps its as_of and when it was.
    Advanced {
        repo_id: String,
        as_of: String,
    },
}

/// What the record remembers of the last signed-in read.
#[derive(Clone, Copy)]
struct Cached<'a> {
    repo: Option<&'a ConnectedRepo>,
    unresolved: Option<&'a Unresolved>,
    changed_since: Option<&'a ChangedSince>,
    failures: Option<&'a FullReadFailures>,
    /// Read every decision (`--full`), whatever else holds.
    full: bool,
    /// A rule file written from Actual AI is gone from disk (a branch
    /// switch, a clean), which only a full read brings back: one is due.
    missing: bool,
}

/// A signed-in read of a connected repository's decisions.
#[derive(Debug)]
struct CloudRead {
    decisions: Vec<Decision>,
    connected: ConnectedRepo,
    /// The read's `as_of`, when the api-service sent one.
    as_of: Option<String>,
    /// Whether these are every decision, or only those changed since the
    /// last read.
    complete: bool,
}

/// Why a signed-in refresh read no decisions.
#[derive(Debug)]
enum Unread {
    /// No connected repository is the checkout's: found now, or by a lookup
    /// recent enough to stand for one.
    NoRepo(Unresolved),
    /// Actual AI couldn't be read, with the connected repository found
    /// before the read failed, if any.
    Failed {
        problem: String,
        found: Option<ConnectedRepo>,
        /// The read was of every decision.
        full_read: bool,
        /// The time box cut it off.
        cut_off: bool,
    },
    /// A full read is due but the last ones failed, and this repository has
    /// no as_of to ask for only the changes from, so nothing is read until
    /// [`full_read_retry`] has passed.
    Waiting(ConnectedRepo),
    /// Actual AI turned the read down, as it would for a repository no
    /// longer connected, so the next refresh looks the repository up again.
    Refused(String),
}

impl Unread {
    fn failed(problem: String) -> Self {
        Self::Failed {
            problem,
            found: None,
            full_read: false,
            cut_off: false,
        }
    }
}

/// How long after `failures` full reads in a row failed or ran out of time
/// the next is tried: two minutes, doubling up to an hour.
fn full_read_retry(failures: u32) -> chrono::TimeDelta {
    let minutes = 2_i64 << failures.saturating_sub(1).min(5);
    chrono::TimeDelta::minutes(minutes.min(60))
}

/// Whether the full reads of `repo_id` failed recently enough that the next
/// waits. A failure saved in the future (a clock set back) doesn't hold.
fn waiting(failures: Option<&FullReadFailures>, repo_id: &str) -> bool {
    failures.is_some_and(|last| {
        last.repo_id == repo_id
            && (chrono::TimeDelta::zero()..full_read_retry(last.count))
                .contains(&(Utc::now() - last.last_at))
    })
}

/// The repository's decisions in Actual AI, read within `timeout_ms`, and
/// the connected repository they came from; or why they couldn't be read.
fn read_cloud(
    root: &Path,
    creds: &StoredCredentials,
    api: &AdrApiOptions,
    timeout_ms: u64,
    cached: Cached<'_>,
) -> Result<CloudRead, Unread> {
    // Set while the read is of every decision, so a cut-off one is told apart.
    let full = std::cell::Cell::new(cached.full || cached.changed_since.is_none());
    // The repository being read, once known, so a cut-off read keeps it
    // and is counted against it.
    let reading = std::cell::RefCell::new(None);
    let rt =
        runtime().map_err(|e| Unread::failed(format!("Couldn't read Actual AI ({e}), {KEPT}.")))?;
    match within(
        rt,
        timeout_ms,
        read_decisions(root, creds, api, cached, &full, &reading),
    ) {
        Some(Ok(read)) => Ok(read),
        Some(Err(Unread::Failed { problem, found, .. })) => Err(Unread::Failed {
            problem: format!("{problem}, {KEPT}."),
            found,
            full_read: full.get(),
            cut_off: false,
        }),
        Some(Err(Unread::Refused(problem))) => Err(Unread::Refused(format!("{problem}, {KEPT}."))),
        Some(Err(no_repo)) => Err(no_repo),
        None => {
            let problem = format!("Actual AI didn't answer within {timeout_ms} ms, {KEPT}.");
            Err(Unread::Failed {
                problem,
                found: reading.take(),
                full_read: full.get(),
                cut_off: true,
            })
        }
    }
}

/// `work`'s output when it finishes within `timeout_ms`. The runtime is let
/// go without waiting for blocking work it started: a host name lookup can't
/// be cancelled, and dropping the runtime would wait for it.
fn within<T>(
    rt: tokio::runtime::Runtime,
    timeout_ms: u64,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    let timed = async { tokio::time::timeout(Duration::from_millis(timeout_ms), work).await };
    let done = rt.block_on(timed);
    rt.shutdown_background();
    done.ok()
}

/// The decisions of the connected repository the cached one names while the
/// organization and origin remote are the same, else of the one a lookup
/// finds; a recent lookup that found none stands in for a new one.
async fn read_decisions(
    root: &Path,
    creds: &StoredCredentials,
    api: &AdrApiOptions,
    cached: Cached<'_>,
    full: &std::cell::Cell<bool>,
    reading: &std::cell::RefCell<Option<ConnectedRepo>>,
) -> Result<CloudRead, Unread> {
    let unread = |e: ActualError| format!("Couldn't read your decisions in Actual AI ({e})");
    let session = Session {
        client: ActualApiClient::new(&resolve_api_url(api.api_url.as_deref()))
            .map_err(|e| Unread::failed(unread(e)))?
            .with_bearer(&creds.access_token),
        org_id: creds.organization_id.clone(),
    };
    let remote = origin_remote_url(root).await.unwrap_or_default();
    let reuse = cached.repo.filter(|repo| {
        !remote.is_empty() && repo.remote == remote && repo.org_id == session.org_id
    });
    let repo_id = match reuse {
        Some(repo) => repo.repo_id.clone(),
        None => {
            let now = Utc::now();
            if let Some(last) = cached.unresolved.filter(|last| {
                last.org_id == session.org_id
                    && last.remote == remote
                    && now - last.at < RECHECK_UNRESOLVED
            }) {
                return Err(Unread::NoRepo(last.clone()));
            }
            match pick_repo(&session, None, root)
                .await
                .map_err(|e| Unread::failed(unread(e)))?
            {
                RepoPick::Chosen(repo) => repo.id,
                RepoPick::Unresolved(reason) | RepoPick::Ambiguous(reason) => {
                    return Err(Unread::NoRepo(Unresolved {
                        org_id: session.org_id,
                        remote,
                        reason,
                        at: now,
                    }))
                }
            }
        }
    };
    let connected = ConnectedRepo {
        org_id: session.org_id.clone(),
        remote,
        repo_id,
    };
    reading.replace(Some(connected.clone()));
    // Only what changed since the last read, while it was of this repository
    // and no full read is due, or the last ones failed recently. A
    // changed-since read that fails, such as one an api-service without it
    // turns down, falls back to a full read.
    let wait = !cached.full && waiting(cached.failures, &connected.repo_id);
    let since = cached
        .changed_since
        .filter(|last| {
            reuse.is_some()
                && !cached.full
                && last.repo_id == connected.repo_id
                && (wait || (!cached.missing && Utc::now() - last.full_read_at < FULL_READ_EVERY))
        })
        .map(|last| last.as_of.as_str());
    if since.is_none() && wait {
        return Err(Unread::Waiting(connected));
    }
    if let Some(since) = since {
        let changed = session
            .client
            .read_decisions(&session.org_id, Some(&connected.repo_id), Some(since))
            .await;
        // While full reads wait, one that fails doesn't fall back to one.
        if let (Err(e), true) = (&changed, wait) {
            return Err(Unread::Failed {
                problem: format!("Couldn't read your decisions in Actual AI ({e})"),
                found: Some(connected),
                full_read: false,
                cut_off: false,
            });
        }
        if let Ok(response) = changed {
            // An api-service that ignores `updated_since` answers with every
            // decision and no `as_of`: that's a full read.
            let as_of = response.as_of.clone();
            return Ok(CloudRead {
                decisions: views(response),
                connected,
                complete: as_of.is_none(),
                as_of,
            });
        }
    }
    full.set(true);
    match session
        .client
        .read_decisions(&session.org_id, Some(&connected.repo_id), None)
        .await
    {
        Ok(response) => {
            let as_of = response.as_of.clone();
            Ok(CloudRead {
                decisions: views(response),
                connected,
                as_of,
                complete: true,
            })
        }
        Err(e) if refused(&e) => Err(Unread::Refused(unread(e))),
        Err(e) => Err(Unread::Failed {
            problem: unread(e),
            found: Some(connected),
            full_read: true,
            cut_off: false,
        }),
    }
}

/// The decisions of a read as `list` prints them.
fn views(response: crate::api::adr_types::DecisionsResponse) -> Vec<Decision> {
    crate::adr::workflow::listed(response)
        .iter()
        .map(crate::adr::workflow::view)
        .collect()
}

/// Whether Actual AI answered the read by turning it down, rather than
/// failing to answer it.
fn refused(e: &ActualError) -> bool {
    match e {
        ActualError::NotLoggedIn
        | ActualError::AdrAccessDenied { .. }
        | ActualError::AdrInvalid { .. } => true,
        ActualError::ApiError(message) => message.starts_with("HTTP 4"),
        _ => false,
    }
}

/// Whether this refresh may start a background read: none started in the
/// last [`BACKGROUND_READ_EVERY`], checked and recorded under the record's
/// lock. A record that can't be saved starts none, since the read couldn't
/// keep what it read either.
fn claim_background_read(dir: &Path, root: &Path) -> Claim {
    let mut claim = Claim::Skipped;
    save(dir, root, |record| {
        let now = Utc::now();
        if record
            .background_read_at
            .is_none_or(|at| now - at >= BACKGROUND_READ_EVERY)
        {
            claim = Claim::Started {
                first: record.background_read_at.is_none() && record.changed_since.is_none(),
            };
            record.background_read_at = Some(now);
        }
    })
    .map_or(Claim::Skipped, |()| claim)
}

/// What [`claim_background_read`] found.
#[derive(Debug, PartialEq)]
enum Claim {
    /// This refresh starts the background read; `first` when no read of
    /// this checkout has finished or been tried in the background before.
    Started { first: bool },
    /// One started within [`BACKGROUND_READ_EVERY`], or the record couldn't
    /// be saved, so none starts.
    Skipped,
}

/// Run `actual` with `args` detached, in its own process group as the
/// telemetry uploader is, so it outlives this process and a hook that kills
/// its group. Best effort: one that can't start is left to a later refresh.
#[cfg(not(test))]
fn spawn_detached(args: &[std::ffi::OsString]) {
    if let Ok(exe) = std::env::current_exe() {
        let mut child = std::process::Command::new(exe);
        child
            .args(args)
            .env(crate::update_check::OPT_OUT_ENV, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut child, 0);
        let _ = child.spawn();
    }
}

/// The test binary isn't `actual`, so a test only records what it would run.
#[cfg(test)]
fn spawn_detached(args: &[std::ffi::OsString]) {
    let args = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    tests::SPAWNED.with(|spawned| spawned.borrow_mut().push(args));
}

/// Renew the stored sign-in in a detached `actual whoami --check`.
fn spawn_renewal() {
    spawn_detached(&["whoami".into(), "--check".into()]);
}

/// Finish a read of every decision that the time box cut off in a detached
/// `actual adr refresh` with a longer one.
fn spawn_background_read(root: &Path, api: &AdrApiOptions) {
    let mut args: Vec<std::ffi::OsString> = vec![
        "adr".into(),
        "refresh".into(),
        "--full".into(),
        "--timeout-ms".into(),
        BACKGROUND_TIMEOUT_MS.to_string().into(),
        {
            let mut root_arg = std::ffi::OsString::from("--root=");
            root_arg.push(root);
            root_arg
        },
    ];
    args.extend(
        api.api_url
            .iter()
            .flat_map(|url| ["--api-url".into(), url.into()]),
    );
    spawn_detached(&args);
}

/// Each decision's id, with what it asks of its rule file: what the file
/// says while the decision is active, to be left as it is while it is
/// updated, and gone otherwise.
fn rule_sources(decisions: &[Decision]) -> Vec<(String, CloudRule)> {
    decisions
        .iter()
        .map(|decision| {
            let rule = match decision.state.as_str() {
                "active" => CloudRule::Governs(rule_source(decision)),
                "updated" => CloudRule::Pending,
                _ => CloudRule::Retired,
            };
            (decision.id.clone(), rule)
        })
        .collect()
}

/// What an active decision's rule file says.
fn rule_source(decision: &Decision) -> RuleSource {
    RuleSource {
        adr_id: decision.id.clone(),
        title: decision.title.clone(),
        status: decision.status.clone(),
        scope_root: decision
            .scope
            .as_ref()
            .map_or(REPOSITORY_ROOT, |scope| scope.root.as_str())
            .to_string(),
        scope_paths: decision
            .scope
            .as_ref()
            .map(|scope| scope.paths.clone())
            .unwrap_or_default(),
        policies: decision
            .policies
            .iter()
            .map(|policy| Policy {
                level: policy.level,
                statement: policy.statement.clone(),
            })
            .collect(),
        doc: None,
    }
}

// ── the record ─────────────────────────────────────────────────────────────

/// The directory the records live in, under the user's config directory.
pub(super) fn record_dir() -> Option<PathBuf> {
    crate::config::paths::config_dir()
        .ok()
        .map(|dir| dir.join(DIR_NAME))
}

/// The record file for checkout `root`, named from its full path.
fn record_path(dir: &Path, root: &Path) -> PathBuf {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let name = core::sha256_hex(root.to_string_lossy().as_bytes());
    dir.join(format!("{name}.json"))
}

/// The record for `root`, or an empty one when it is missing, damaged or
/// another format's. A read takes no lock: every write replaces the file
/// whole.
pub(super) fn load(dir: &Path, root: &Path) -> Record {
    std::fs::read_to_string(record_path(dir, root))
        .ok()
        .and_then(|text| serde_json::from_str::<Record>(&text).ok())
        .filter(|record| record.format_version == RECORD_FORMAT)
        .unwrap_or_default()
}

/// The Actual AI repository a signed-in refresh last connected checkout
/// `root` to, by its id, or `None` when no refresh has.
pub(crate) fn connected_repo_id(root: &Path) -> Option<String> {
    let dir = record_dir()?;
    load(&dir, root).connected_repo.map(|repo| repo.repo_id)
}

/// Save `change` to the record for `root` under `dir`, or say why it
/// couldn't be saved and what that means.
fn keep(dir: Option<&Path>, root: &Path, change: impl FnOnce(&mut Record)) -> Option<String> {
    let reason = match dir {
        Some(dir) => save(dir, root, change).err()?,
        None => "there's no config directory to keep it in".to_string(),
    };
    Some(format!(
        "Couldn't save the refresh record ({reason}), so rule files won't follow later edits \
         or deletions of decisions until it can be saved."
    ))
}

/// Apply `change` to the record for `root` under the directory's lock,
/// writing only a record that changed; or why the record doesn't hold it.
fn save(dir: &Path, root: &Path, change: impl FnOnce(&mut Record)) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let _lock = brief_ledger::lock(dir, LOCK_WAIT)
        .ok_or_else(|| format!("its lock in {} couldn't be taken", dir.display()))?;
    let before = load(dir, root);
    let mut record = before.clone();
    change(&mut record);
    record.format_version = RECORD_FORMAT;
    if record == before {
        return Ok(());
    }
    let path = record_path(dir, root);
    serde_json::to_string(&record)
        .map_err(|e| e.to_string())
        .and_then(|json| {
            crate::config::paths::write_secure(&path, json.as_bytes())
                .map_err(|e| format!("{}: {e}", path.display()))
        })
}

// ── output ─────────────────────────────────────────────────────────────────

/// What a refresh recommends, with what its message counts.
struct Recommend<'a> {
    next: &'static str,
    /// The files under `docs/adr/` that aren't normalized.
    unnormalized: usize,
    /// How many of those adr-bot wrote.
    legacy: usize,
    /// The other tools' folders holding ADRs, which `normalize --move`
    /// brings into `docs/adr/`.
    elsewhere: &'a [FolderCount],
}

/// The ADRs `folders` hold, for a person: "3 in doc/adr/ (adr-tools) and 1
/// in decisions/".
fn held(folders: &[FolderCount]) -> String {
    let parts: Vec<String> = folders
        .iter()
        .map(|folder| {
            let tool = folder
                .tool
                .label()
                .map(|tool| format!(" ({tool})"))
                .unwrap_or_default();
            format!("{} in {}/{tool}", folder.files, folder.path)
        })
        .collect();
    match parts.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// What a person should hear about a refresh: the rule files it changed;
/// the files that aren't normalized and the files `create --all` would send,
/// each list when it changed; and, when `recommend` names what to do next,
/// that no decision governs and how to get the first.
fn message(
    mode: Mode,
    applied: &Applied,
    unnormalized: Option<&[Unnormalized]>,
    create_all: Option<&[String]>,
    recommend: Option<Recommend<'_>>,
    no_repo: Option<&str>,
) -> Option<String> {
    let mut lines = Vec::new();
    if applied.changed() > 0 {
        let from = match mode {
            Mode::SignedOut => format!("{DECISION_DIR}/"),
            Mode::SignedIn => "your decisions in Actual AI".to_string(),
        };
        let mut counts = Vec::new();
        for (verb, paths) in [
            ("wrote", &applied.written),
            ("rewrote", &applied.rewritten),
            ("removed", &applied.removed),
        ] {
            if !paths.is_empty() {
                counts.push(format!("{verb} {}", paths.len()));
            }
        }
        lines.push(format!(
            "Updated {RULES_DIR}/ from {from}: {} rule {}.",
            counts.join(", "),
            if applied.changed() == 1 {
                "file"
            } else {
                "files"
            }
        ));
    }
    match unnormalized {
        Some([]) => lines.push(format!(
            "Every decision file under {DECISION_DIR}/ is normalized now."
        )),
        Some(list) => {
            let (legacy, others): (Vec<_>, Vec<_>) = list.iter().partition(|file| file.legacy);
            if !others.is_empty() {
                let one = others.len() == 1;
                lines.push(format!("{}:", not_normalized(others.len())));
                for file in others.iter().take(LISTED) {
                    lines.push(format!("  {}: {}", file.path, file.reasons.join(" ")));
                }
                if others.len() > LISTED {
                    lines.push(format!(
                        "  and {} more; `actual adr discover` lists them all.",
                        others.len() - LISTED
                    ));
                }
                lines.push(format!(
                    "Normalize each one to a version 2 ADR header naming its id and a body that \
                     passes `actual adr check`: `actual adr normalize --all --dry-run` shows how \
                     {} would convert, and the same command without `--dry-run` converts {}.",
                    if one { "it" } else { "they" },
                    if one { "it" } else { "them" },
                ));
            }
            if !legacy.is_empty() {
                lines.push(legacy_line(legacy.len(), !others.is_empty()));
            }
        }
        None => {}
    }
    match create_all {
        Some([]) => lines.push(format!(
            "`actual adr create --all` has no file under {DECISION_DIR}/ to send now."
        )),
        Some(paths) => {
            let one = paths.len() == 1;
            lines.push(format!(
                "{} {} under {DECISION_DIR}/ {} in Actual AI yet:",
                paths.len(),
                if one { "file" } else { "files" },
                if one { "isn't" } else { "aren't" },
            ));
            for path in paths {
                lines.push(format!("  {path}"));
            }
            lines.push(format!(
                "`actual adr create --all` sends {}.",
                if one { "it" } else { "them" }
            ));
        }
        None => {}
    }
    match recommend {
        Some(Recommend {
            next: NORMALIZE,
            unnormalized: 0,
            elsewhere,
            ..
        }) => lines.push(move_message(mode, no_repo, elsewhere)),
        Some(Recommend {
            next: NORMALIZE,
            unnormalized: count,
            legacy,
            elsewhere,
        }) => {
            lines.push(normalize_message(
                mode,
                no_repo,
                count,
                legacy,
                !elsewhere.is_empty(),
            ));
            if !elsewhere.is_empty() {
                lines.push(format!(
                    "The `--move` in it brings this repository's other ADRs into \
                     {DECISION_DIR}/ first: {}.",
                    held(elsewhere)
                ));
            }
        }
        Some(_) => lines.push(match mode {
            Mode::SignedOut => format!(
                "No decision under {DECISION_DIR}/ governs yet. To draft this repository's \
                 first ADRs, run the plugin's `{BOOTSTRAP_SKILL}` skill: `actual adr create` \
                 writes each one you pick into {DECISION_DIR}/."
            ),
            Mode::SignedIn => format!(
                "None of this repository's decisions in Actual AI governs yet. To draft its \
                 first ADRs, run the plugin's `{BOOTSTRAP_SKILL}` skill: `actual adr create` \
                 saves each one you pick to Actual AI."
            ),
        }),
        None => {}
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The recommendation for `count` files under `docs/adr/` in another
/// format, `legacy` of them adr-bot's, and with `--move` in its command when
/// other tools' folders hold ADRs too.
fn normalize_message(
    mode: Mode,
    no_repo: Option<&str>,
    count: usize,
    legacy: usize,
    moving: bool,
) -> String {
    let (files, record, them, they_dont) = if count == 1 {
        ("1 file".to_string(), "records", "it", "it doesn't")
    } else {
        (format!("{count} files"), "record", "them", "they don't")
    };
    let all = format!(
        "--all{}{}",
        if legacy > 0 { " --legacy" } else { "" },
        if moving { " --move" } else { "" }
    );
    match (mode, no_repo) {
        (Mode::SignedOut, _) => format!(
            "No decision under {DECISION_DIR}/ governs yet, and {files} there {record} \
             decisions in another format. Convert {them} before drafting new ones: \
             `actual adr normalize {all} --dry-run` shows what it would write, and the \
             same command without `--dry-run` writes it. The plugin's \
             `{BOOTSTRAP_SKILL}` skill can then draft ADRs for what {they_dont} cover."
        ),
        (Mode::SignedIn, Some(reason)) => format!(
            "Signed in, rule files come from a connected repository's decisions in Actual \
             AI, and none is this checkout's: {reason}. No decision under \
             {DECISION_DIR}/ governs yet, and {files} there {record} decisions in another \
             format. Convert {them} before drafting new ones: `actual adr normalize {all} \
             --dry-run` shows what it would write, and the same command without \
             `--dry-run` writes it under {DECISION_DIR}/. Saving {them} to Actual AI with \
             `--push` needs an origin remote that names a connected repository."
        ),
        (Mode::SignedIn, None) => format!(
            "None of this repository's decisions in Actual AI governs yet, and {files} \
             under {DECISION_DIR}/ {record} decisions in another format. Convert {them} \
             before drafting new ones: `actual adr normalize {all} --dry-run` shows what \
             it would write, and the same command with `--push` in place of `--dry-run` \
             writes it and saves each to Actual AI. The plugin's \
             `{BOOTSTRAP_SKILL}` skill can then draft ADRs for what {they_dont} cover."
        ),
    }
}

/// The recommendation for a repository whose ADRs sit only in other tools'
/// folders, `folders`: move them into `docs/adr/` and convert them.
fn move_message(mode: Mode, no_repo: Option<&str>, folders: &[FolderCount]) -> String {
    let count: usize = folders.iter().map(|folder| folder.files).sum();
    let (them, they_dont) = if count == 1 {
        ("it", "it doesn't")
    } else {
        ("them", "they don't")
    };
    let sit = format!("ADRs sit in other tools' folders: {}", held(folders));
    let preview = "`actual adr normalize --all --move --dry-run` shows what it would move and \
                   write";
    match (mode, no_repo) {
        (Mode::SignedOut, _) => format!(
            "No decision under {DECISION_DIR}/ governs yet, and this repository's {sit}. Move \
             and convert {them} before drafting new ones: {preview}, and the same command \
             without `--dry-run` moves {them} into {DECISION_DIR}/ and converts {them}. The \
             plugin's `{BOOTSTRAP_SKILL}` skill can then draft ADRs for what {they_dont} cover."
        ),
        (Mode::SignedIn, Some(reason)) => format!(
            "Signed in, rule files come from a connected repository's decisions in Actual \
             AI, and none is this checkout's: {reason}. No decision under {DECISION_DIR}/ \
             governs yet, and this repository's {sit}. Move and convert {them} before \
             drafting new ones: {preview}, and the same command without `--dry-run` moves \
             {them} into {DECISION_DIR}/ and converts {them} there. Saving {them} to Actual AI \
             with `--push` needs an origin remote that names a connected repository."
        ),
        (Mode::SignedIn, None) => format!(
            "None of this repository's decisions in Actual AI governs yet, and its {sit}. \
             Move and convert {them} before drafting new ones: {preview}, and the same command \
             with `--push` in place of `--dry-run` moves {them} into {DECISION_DIR}/, \
             converts {them} and saves each to Actual AI. The plugin's `{BOOTSTRAP_SKILL}` \
             skill can then draft ADRs for what {they_dont} cover."
        ),
    }
}

/// "N files under docs/adr/ aren't normalized, so they get no rule file".
fn not_normalized(count: usize) -> String {
    let one = count == 1;
    format!(
        "{count} {} under {DECISION_DIR}/ {} normalized, so {} no rule file",
        if one { "file" } else { "files" },
        if one { "isn't" } else { "aren't" },
        if one { "it gets" } else { "they get" },
    )
}

/// The files `actual adr-bot` wrote, which `normalize --all` leaves alone,
/// and the flag that converts them; `after` says another count came first.
fn legacy_line(count: usize, after: bool) -> String {
    let one = count == 1;
    let head = if after {
        format!(
            "{count} more {} normalized",
            if one { "isn't" } else { "aren't" }
        )
    } else {
        not_normalized(count)
    };
    format!(
        "{head}: `actual adr-bot` wrote {them}, so `actual adr normalize --all` leaves {them} \
         alone; `actual adr normalize --all --legacy --dry-run` shows how {they} would \
         convert in place.",
        them = if one { "it" } else { "them" },
        they = if one { "it" } else { "they" },
    )
}

fn render(report: &Report) -> String {
    let mut out = match &report.message {
        Some(message) => format!("{message}\n"),
        // Nothing changed, but a problem says the files may not match.
        None if report.kept || !report.problems.is_empty() => String::new(),
        None => format!(
            "{RULES_DIR}/ already matches {}.\n",
            match report.mode {
                Mode::SignedOut => format!("{DECISION_DIR}/"),
                Mode::SignedIn => "your decisions in Actual AI".to_string(),
            }
        ),
    };
    // The list is news only when it changes, so the message leaves it out
    // the rest of the time; a person running the refresh still hears how
    // many files no rule file comes from, and what converts them.
    let legacy = report
        .unnormalized
        .iter()
        .filter(|file| file.legacy)
        .count();
    let others = report.unnormalized.len() - legacy;
    if !report.unnormalized_changed {
        if others > 0 {
            out.push_str(&format!(
                "{}. `actual adr normalize --all --dry-run` shows how {} convert, and \
                 `actual adr discover` lists {}.\n",
                not_normalized(others),
                if others == 1 {
                    "it would"
                } else {
                    "they would"
                },
                if others == 1 { "it" } else { "them" },
            ));
        }
        if legacy > 0 {
            out.push_str(&format!("{}\n", legacy_line(legacy, others > 0)));
        }
    }
    for problem in &report.problems {
        out.push_str(&format!("{} {problem}\n", theme::warning("warning:")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::tests::{git_repo, sign_in, CONNECTED, ORG, REPO};
    use super::*;
    use crate::adr::files::read_decision_file;
    use crate::adr::names::rule_file_name;
    use crate::testutil::{EnvGuard, ENV_MUTEX};
    use mockito::Matcher;
    use tempfile::tempdir;

    const TODAY: &str = "2026-11-20";
    const ID: &str = "0b6f7e2a-1111-4111-8111-111111111111";
    const OTHER: &str = "0b6f7e2a-2222-4222-8222-222222222222";

    thread_local! {
        /// The arguments of each detached `actual` this thread's refreshes
        /// started.
        pub(super) static SPAWNED: std::cell::RefCell<Vec<Vec<String>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// As if the wait after the last failed full read were over.
    fn wait_over(records: &Path, root: &Path) {
        save(records, root, |record| {
            if let Some(last) = record.full_read_failures.as_mut() {
                last.last_at = Utc::now() - chrono::TimeDelta::hours(1);
            }
        })
        .unwrap();
    }

    /// How many detached runs this thread started whose arguments begin
    /// with `first`.
    fn spawned(first: &str) -> usize {
        SPAWNED.with(|s| s.borrow().iter().filter(|args| args[0] == first).count())
    }

    fn decision_file(id: &str, status: &str, title: &str, policy: &str) -> String {
        format!(
            "---\nversion: 2\nname: {id}-x\nmetadata:\n  actual:\n    adr_id: {id}\n    status: {status}\n  scope:\n    root: .\n---\n\n# {title}\n\nStatus: accepted\nDate: 2026-11-19\nDeciders: \n\n## Context\n\n- Why.\n\n## Decision\n\n1. {policy}\n"
        )
    }

    fn write(root: &Path, relative: &str, text: &str) -> PathBuf {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn args(server: Option<&mockito::Server>) -> AdrRefreshArgs {
        AdrRefreshArgs {
            root: None,
            timeout_ms: 5_000,
            full: false,
            api: AdrApiOptions {
                api_url: server.map(mockito::Server::url),
                json: true,
            },
        }
    }

    /// Signed out: a config directory with no sign-in, which the guards
    /// point at.
    fn signed_out(config: &Path) -> (EnvGuard, EnvGuard) {
        (
            EnvGuard::remove("ACTUAL_CONFIG"),
            EnvGuard::set("ACTUAL_CONFIG_DIR", config.to_str().unwrap()),
        )
    }

    #[test]
    fn signed_out_refresh_follows_docs_adr_and_reports_the_list_when_it_changes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let records = config.path().join(DIR_NAME);
        write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        let plain = write(root, "docs/adr/plain.md", "# Use Kafka\n");

        let first = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(first.mode, Mode::SignedOut);
        assert_eq!(
            first.written,
            [format!(
                "{RULES_DIR}/{}",
                rule_file_name(ID, "Use Postgres")
            )]
        );
        assert!(first.unnormalized_changed);
        let message = first.message.clone().unwrap();
        assert!(
            message.contains("Updated .actual/rules/ from docs/adr/: wrote 1 rule file."),
            "{message}"
        );
        assert!(
            message.contains("1 file under docs/adr/ isn't normalized, so it gets no rule file:"),
            "{message}"
        );
        assert!(
            message.contains("  docs/adr/plain.md: It has no ADR header."),
            "{message}"
        );
        assert!(render(&first).starts_with("Updated"));

        // The same state again: nothing to say.
        let quiet = refresh(root, &args(None), TODAY, Some(&records));
        assert!(quiet.written.is_empty() && !quiet.unnormalized_changed);
        assert_eq!(quiet.message, None);
        assert_eq!(quiet.unnormalized.len(), 1);
        // A person running it still hears about the file, in the terminal only.
        assert_eq!(
            render(&quiet),
            ".actual/rules/ already matches docs/adr/.\n1 file under docs/adr/ isn't normalized, \
             so it gets no rule file. `actual adr normalize --all --dry-run` shows how it would \
             convert, and `actual adr discover` lists it.\n"
        );
        let mut two = quiet.clone();
        two.unnormalized.push(two.unnormalized[0].clone());
        let text = render(&two);
        assert!(
            text.contains(
                "2 files under docs/adr/ aren't normalized, so they get no rule file. \
                 `actual adr normalize --all --dry-run` shows how they would convert, and \
                 `actual adr discover` lists them.\n"
            ),
            "{text}"
        );

        // The list empties: said once.
        std::fs::remove_file(plain).unwrap();
        let fixed = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(
            fixed.message.as_deref(),
            Some("Every decision file under docs/adr/ is normalized now.")
        );
        let json = json_text(&fixed);
        assert!(json.contains("\"mode\": \"signed-out\""), "{json}");
    }

    #[test]
    fn a_refresh_without_a_record_still_writes_and_reports() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let tmp = tempdir().unwrap();
        write(
            tmp.path(),
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        let report = refresh(tmp.path(), &args(None), TODAY, None);
        assert_eq!(report.written.len(), 1);
        assert!(!report.kept);
        assert_eq!(
            report.problems,
            [
                "Couldn't save the refresh record (there's no config directory to keep it in), so \
              rule files won't follow later edits or deletions of decisions until it can be \
              saved."
            ]
        );
        // Nothing to update this time, but the files may not match: no
        // "already matches" line.
        let again = refresh(tmp.path(), &args(None), TODAY, None);
        assert!(again.message.is_none() && !again.kept, "{again:?}");
        let text = render(&again);
        assert!(
            text.starts_with("warning: Couldn't save the refresh record"),
            "{text}"
        );
        assert!(!text.contains("already matches"), "{text}");
    }

    #[test]
    fn a_record_that_cant_be_saved_is_reported_each_way_it_fails() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        let unrecorded = |dir: &Path| {
            let report = refresh(root, &args(None), TODAY, Some(dir));
            let problem = report.problems.last().cloned().unwrap_or_default();
            assert!(
                problem.starts_with("Couldn't save the refresh record ("),
                "{report:?}"
            );
            problem
        };
        // A file where the record directory should be.
        let blocked = config.path().join("blocked");
        std::fs::write(&blocked, "").unwrap();
        assert!(unrecorded(&blocked).contains("blocked: "));
        // Another refresh holds the record's lock.
        let records = config.path().join(DIR_NAME);
        std::fs::create_dir_all(&records).unwrap();
        let held = brief_ledger::lock(&records, LOCK_WAIT).unwrap();
        assert!(unrecorded(&records).contains("couldn't be taken"));
        drop(held);
        // A directory where the record file should be.
        let path = record_path(&records, root);
        std::fs::create_dir_all(&path).unwrap();
        assert!(unrecorded(&records).contains(&path.display().to_string()));
        std::fs::remove_dir(&path).unwrap();
        // Saved: no problem, and the next refresh follows the file.
        let saved = refresh(root, &args(None), TODAY, Some(&records));
        assert!(saved.problems.is_empty(), "{saved:?}");
    }

    #[test]
    fn a_damaged_record_reads_as_empty_and_the_next_save_replaces_it() {
        let dir = tempdir().unwrap();
        let root = tempdir().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(record_path(dir.path(), root.path()), "not json").unwrap();
        assert_eq!(load(dir.path(), root.path()), Record::default());
        save(dir.path(), root.path(), |record| {
            record.unnormalized = Some("x".to_string());
        })
        .unwrap();
        let record = load(dir.path(), root.path());
        assert_eq!(record.format_version, RECORD_FORMAT);
        assert_eq!(record.unnormalized.as_deref(), Some("x"));
        // Another checkout has its own record.
        let other = tempdir().unwrap();
        assert_eq!(load(dir.path(), other.path()), Record::default());
        // A file where the directory should be: nothing is written.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "").unwrap();
        assert!(save(&blocked, root.path(), |_| {}).is_err());
    }

    /// One active decision, one archived, for the connected repository.
    const DECISIONS: &str = r#"{"adrs":[
        {"id":"0b6f7e2a-1111-4111-8111-111111111111","title":"Use Postgres","status":"accepted","scope":{"root":".","paths":["src/**"]},"policyRules":[{"id":"r1","adrId":"0b6f7e2a-1111-4111-8111-111111111111","level":"MUST_NOT","statement":"Add a second database."}]},
        {"id":"archived-1","title":"Old","status":"deleted","policyRules":[{"id":"r2","adrId":"archived-1","level":"MUST","statement":"Old."}]}
    ],"suggestions":[]}"#;

    #[test]
    fn signed_in_refresh_writes_active_decisions_and_reuses_the_repository_it_found() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        let archived = write(
            root,
            ".actual/rules/old.md",
            "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: archived-1\n---\n# Old\n",
        );
        // Each read carries the stored sign-in's access token.
        let mut server = mockito::Server::new();
        let repos = server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .match_header("authorization", "Bearer tok")
            .with_status(200)
            .with_body(CONNECTED)
            .expect(1)
            .create();
        let list = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded("repository_id".into(), REPO.into()))
            .match_header("authorization", "Bearer tok")
            .with_status(200)
            .with_body(DECISIONS)
            .expect(2)
            .create();
        let records = config.path().join(DIR_NAME);

        let first = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert_eq!(first.mode, Mode::SignedIn, "{first:?}");
        assert!(first.problems.is_empty(), "{first:?}");
        let name = rule_file_name(ID, "Use Postgres");
        assert_eq!(first.written, [format!("{RULES_DIR}/{name}")]);
        assert_eq!(first.removed, [".actual/rules/old.md"]);
        assert!(!archived.exists());
        let rule = read_decision_file(&root.join(RULES_DIR).join(&name)).unwrap();
        assert_eq!(rule.adr_id(), Some(ID));
        assert_eq!(rule.meta.unwrap().paths, ["src/**"]);
        assert!(first
            .message
            .unwrap()
            .contains("from your decisions in Actual AI: wrote 1, removed 1 rule files."));
        let record = load(&records, root);
        assert_eq!(record.connected_repo.as_ref().unwrap().org_id, ORG);

        // The second refresh skips the repository lookup and changes nothing.
        let second = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert!(
            second.written.is_empty() && second.message.is_none(),
            "{second:?}"
        );
        assert_eq!(
            render(&second),
            ".actual/rules/ already matches your decisions in Actual AI.\n"
        );
        repos.assert();
        list.assert();
    }

    #[test]
    fn signed_in_refresh_reads_only_what_changed_until_a_full_read_is_due() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        let full_query =
            format!("organization_id={ORG}&repository_id={REPO}&include_summaries=false");
        let with_as_of = |as_of: &str| {
            DECISIONS.replacen(
                "\"suggestions\":[]",
                &format!("\"suggestions\":[],\"as_of\":\"{as_of}\""),
                1,
            )
        };
        let full = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query.clone()))
            .with_status(200)
            .with_body(with_as_of("2026-11-25T10:00:00.000Z"))
            .expect(1)
            .create();
        let records = config.path().join(DIR_NAME);
        let dir = Some(records.as_path());
        let name = rule_file_name(ID, "Use Postgres");
        let rule = root.join(RULES_DIR).join(&name);

        // The first read is full and keeps its as_of.
        let first = refresh(root, &args(Some(&server)), TODAY, dir);
        assert_eq!(first.written, [format!("{RULES_DIR}/{name}")], "{first:?}");
        assert!(first.create_all.is_some());
        let since = load(&records, root).changed_since.unwrap();
        assert_eq!(since.as_of, "2026-11-25T10:00:00.000Z");
        assert_eq!(since.repo_id, REPO);
        full.assert();
        full.remove();
        // `--full`, which the background read passes, reads every decision
        // though a changed-since read would do.
        let forced = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query.clone()))
            .with_status(200)
            .with_body(with_as_of("2026-11-25T10:00:00.000Z"))
            .expect(1)
            .create();
        let mut full_args = args(Some(&server));
        full_args.full = true;
        let again = refresh(root, &full_args, TODAY, dir);
        // It reports to no one, so it leaves the notices for a foreground
        // refresh to give.
        assert!(again.create_all.is_none(), "{again:?}");
        forced.assert();
        forced.remove();
        let since = load(&records, root).changed_since.unwrap();

        // The next asks only for what changed since then: the decision's
        // policy did, so its rule file is rewritten. The archived decision
        // the delta leaves out keeps its place, and the list create --all
        // sends isn't rebuilt.
        let changed = with_as_of("2026-11-25T10:01:00.000Z")
            .replace("Add a second database.", "Add a third database.");
        let delta = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:00:00.000Z".into(),
            ))
            .with_status(200)
            .with_body(changed)
            .expect(1)
            .create();
        let second = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(
            second.problems.is_empty() && second.removed.is_empty(),
            "{second:?}"
        );
        assert_eq!(
            second.rewritten,
            [format!("{RULES_DIR}/{name}")],
            "{second:?}"
        );
        assert!(std::fs::read_to_string(&rule)
            .unwrap()
            .contains("third database"));
        assert!(second.create_all.is_none() && second.recommendation.is_none());
        // An unchanged decision left out of a delta keeps its rule file.
        delta.remove();
        let quiet = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:01:00.000Z".into(),
            ))
            .with_status(200)
            .with_body(r#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:01:00.000Z"}"#)
            .expect(1)
            .create();
        let unchanged = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(
            unchanged.removed.is_empty() && rule.exists(),
            "{unchanged:?}"
        );
        quiet.assert();
        quiet.remove();
        let after = load(&records, root).changed_since.unwrap();
        assert_eq!(after.as_of, "2026-11-25T10:01:00.000Z");
        assert_eq!(after.full_read_at, since.full_read_at);

        // A rule file deleted locally is written back by a full read, though a
        // changed-since read would otherwise do. When that full read fails,
        // the next still asks only for what changed.
        std::fs::remove_file(&rule).unwrap();
        let full_fails = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query.clone()))
            .with_status(500)
            .expect(1)
            .create();
        let still_delta = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:01:00.000Z".into(),
            ))
            .with_status(200)
            .with_body(r#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:01:00.000Z"}"#)
            .expect(1)
            .create();
        assert!(refresh(root, &args(Some(&server)), TODAY, dir).kept);
        refresh(root, &args(Some(&server)), TODAY, dir);
        full_fails.assert();
        still_delta.assert();
        full_fails.remove();
        still_delta.remove();
        wait_over(&records, root);
        let no_delta = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:01:00.000Z".into(),
            ))
            .with_status(200)
            .with_body(r#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:01:00.000Z"}"#)
            .expect(0)
            .create();
        let restore = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query.clone()))
            .with_status(200)
            .with_body(with_as_of("2026-11-25T10:01:00.000Z"))
            .expect(1)
            .create();
        let restored = refresh(root, &args(Some(&server)), TODAY, dir);
        assert_eq!(
            restored.written,
            [format!("{RULES_DIR}/{name}")],
            "{restored:?}"
        );
        no_delta.assert();
        restore.assert();
        no_delta.remove();
        restore.remove();

        // A changed-since read that fails, as an older api-service turns
        // `updated_since` down, falls back to a full read.
        let refused = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:01:00.000Z".into(),
            ))
            .with_status(400)
            .with_body(r#"{"error":"bad_request"}"#)
            .expect(1)
            .create();
        let gone = r#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:02:00.000Z"}"#;
        let emptied = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query.clone()))
            .with_status(200)
            .with_body(gone)
            .expect(1)
            .create();
        let third = refresh(root, &args(Some(&server)), TODAY, dir);
        // A full read that no longer lists the decision removes its rule file.
        assert_eq!(third.removed, [format!("{RULES_DIR}/{name}")], "{third:?}");
        assert!(third.problems.is_empty(), "{third:?}");
        refused.assert();
        emptied.assert();
        refused.remove();
        emptied.remove();

        // Once the last full read is older than FULL_READ_EVERY, the next
        // read is full though an as_of is kept.
        save(&records, root, |record| {
            let since = record.changed_since.as_mut().unwrap();
            since.full_read_at = Utc::now() - FULL_READ_EVERY - chrono::TimeDelta::seconds(1);
        })
        .unwrap();
        let skipped = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:02:00.000Z".into(),
            ))
            .with_status(200)
            .with_body(gone)
            .expect(0)
            .create();
        // The due full read fails: the rule files stay, the as_of is kept.
        let failing = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query.clone()))
            .with_status(500)
            .expect(1)
            .create();
        let fourth = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(fourth.kept, "{fourth:?}");
        skipped.assert();
        failing.assert();
        skipped.remove();
        failing.remove();
        let kept = load(&records, root);
        assert_eq!(
            kept.changed_since.unwrap().as_of,
            "2026-11-25T10:02:00.000Z"
        );
        assert_eq!(kept.full_read_failures.unwrap().count, 1);

        // So for the next two minutes, refreshes ask only for what changed,
        // though a full read is due...
        let catch_up = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:02:00.000Z".into(),
            ))
            .with_status(200)
            .with_body(r#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:03:00.000Z"}"#)
            .expect(1)
            .create();
        let fifth = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(!fifth.kept && fifth.create_all.is_none(), "{fifth:?}");
        catch_up.assert();
        catch_up.remove();

        // ...and after them a refresh reads every decision again.
        save(&records, root, |record| {
            record.full_read_failures.as_mut().unwrap().last_at =
                Utc::now() - full_read_retry(1) - chrono::TimeDelta::seconds(1);
        })
        .unwrap();
        let due = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query))
            .with_status(200)
            .with_body(gone)
            .expect(1)
            .create();
        let sixth = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(sixth.create_all.is_some(), "{sixth:?}");
        assert!(
            Utc::now() - load(&records, root).changed_since.unwrap().full_read_at < FULL_READ_EVERY
        );
        due.assert();
        due.remove();
        assert!(load(&records, root).full_read_failures.is_none());

        // A checkout whose remote now names another connected repository
        // reads all of that repository's decisions, not the changes since
        // the other's as_of.
        let other = "55555555-5555-4555-8555-555555555555";
        std::process::Command::new("git")
            .args([
                "remote",
                "set-url",
                "origin",
                "git@github.com:fork-owner/web.git",
            ])
            .current_dir(root)
            .output()
            .unwrap();
        let not_since = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Regex("updated_since".into()))
            .expect(0)
            .create();
        let other_full = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(format!(
                "organization_id={ORG}&repository_id={other}&include_summaries=false"
            )))
            .with_status(200)
            .with_body(r#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:04:00.000Z"}"#)
            .expect(1)
            .create();
        let moved = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(!moved.kept, "{moved:?}");
        not_since.assert();
        other_full.assert();
        assert_eq!(load(&records, root).changed_since.unwrap().repo_id, other);
    }

    #[test]
    fn a_background_read_leaves_its_notices_to_the_next_refresh_and_failures_count() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        // No decision governs: the bootstrap recommendation is news.
        let none = r#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:00:00.000Z"}"#;
        let full_query =
            format!("organization_id={ORG}&repository_id={REPO}&include_summaries=false");
        let full = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query.clone()))
            .with_status(200)
            .with_body(none)
            .create();
        let records = config.path().join(DIR_NAME);
        let dir = Some(records.as_path());
        // The background read finds it, and says nothing.
        let mut background = args(Some(&server));
        background.full = true;
        let quiet = refresh(root, &background, TODAY, dir);
        assert_eq!(quiet.recommendation, None, "{quiet:?}");
        // The next foreground refresh that reads every decision says it.
        let mut forced = args(Some(&server));
        forced.full = false;
        save(&records, root, |record| {
            record.changed_since.as_mut().unwrap().full_read_at =
                Utc::now() - FULL_READ_EVERY - chrono::TimeDelta::seconds(1);
        })
        .unwrap();
        let told = refresh(root, &forced, TODAY, dir);
        assert_eq!(told.recommendation, Some(BOOTSTRAP_SKILL), "{told:?}");
        full.remove();

        // A failed full read counts, and so does a background read's that
        // started after it.
        server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query))
            .with_status(500)
            .create();
        save(&records, root, |record| {
            record.changed_since.as_mut().unwrap().full_read_at =
                Utc::now() - FULL_READ_EVERY - chrono::TimeDelta::seconds(1);
        })
        .unwrap();
        refresh(root, &args(Some(&server)), TODAY, dir);
        refresh(root, &background, TODAY, dir);
        assert_eq!(load(&records, root).full_read_failures.unwrap().count, 2);
    }

    #[test]
    fn a_full_read_that_keeps_failing_is_tried_less_and_less_often() {
        // Two minutes, doubling up to an hour.
        let minutes = |n| full_read_retry(n).num_minutes();
        assert_eq!([1, 2, 3, 6, 7, 40].map(minutes), [2, 4, 8, 60, 60, 60]);
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        let records = config.path().join(DIR_NAME);
        let dir = Some(records.as_path());
        let failures = || load(&records, root).full_read_failures;
        let mut slow = mockito::Server::new();
        slow.mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        slow.mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_chunked_body(|w| {
                std::thread::sleep(Duration::from_millis(800));
                w.write_all(DECISIONS.as_bytes())
            })
            .create();
        let mut hurried = args(Some(&slow));
        hurried.timeout_ms = 200;
        let started = spawned("adr");

        // A repository whose full read never fits: the first is cut off and
        // counted, and a background read starts.
        let first = refresh(root, &hurried, TODAY, dir);
        assert_eq!(first.problems, [BACKGROUND_READ_STARTED], "{first:?}");
        assert_eq!(spawned("adr"), started + 1);
        assert_eq!(failures().unwrap().count, 1);
        // With no as_of to ask for only the changes from, the refreshes in
        // the next two minutes read nothing, at once and quietly.
        let mut idle = mockito::Server::new();
        let none = idle
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .expect(0)
            .create();
        let quiet = refresh(root, &args(Some(&idle)), TODAY, dir);
        assert!(quiet.kept && quiet.problems.is_empty(), "{quiet:?}");
        none.assert();
        assert_eq!(spawned("adr"), started + 1);
        // The background read, cut off too, counts a second failure: four
        // minutes now.
        let mut background = args(Some(&slow));
        background.timeout_ms = 200;
        background.full = true;
        refresh(root, &background, TODAY, dir);
        assert_eq!(failures().unwrap().count, 2);
        let back = |by: chrono::TimeDelta| {
            save(&records, root, |record| {
                let last = record.full_read_failures.as_mut().unwrap();
                last.last_at = Utc::now() - by;
                record.background_read_at = Some(Utc::now() - by);
            })
            .unwrap();
        };
        back(chrono::TimeDelta::minutes(3));
        assert!(refresh(root, &hurried, TODAY, dir).problems.is_empty());
        assert_eq!(spawned("adr"), started + 1);
        // After them, the foreground tries again, and a background read with
        // it, without promising anything this time.
        back(full_read_retry(2) + chrono::TimeDelta::seconds(1));
        let again = refresh(root, &hurried, TODAY, dir);
        assert!(
            again.problems[0].contains("didn't answer within 200 ms"),
            "{again:?}"
        );
        assert_eq!(spawned("adr"), started + 2);
        assert_eq!(failures().unwrap().count, 3);

        // Refreshes cut off together count once: one that started before
        // another's failure was saved adds none.
        let mut racing = mockito::Server::new();
        let (meanwhile, checkout) = (records.clone(), root.to_path_buf());
        racing
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(500)
            .with_chunked_body(move |_| {
                save(&meanwhile, &checkout, |record| {
                    record.full_read_failures.as_mut().unwrap().last_at = Utc::now();
                })
                .unwrap();
                Ok(())
            })
            .expect(1)
            .create();
        let mut forced = args(Some(&racing));
        forced.full = true;
        refresh(root, &forced, TODAY, dir);
        assert_eq!(failures().unwrap().count, 3);

        // With an as_of, a refresh in the wait asks only for the changes, and
        // one that fails doesn't fall back to a full read.
        save(&records, root, |record| {
            record.changed_since = Some(ChangedSince {
                repo_id: REPO.to_string(),
                as_of: "2026-11-25T10:00:00.000Z".to_string(),
                full_read_at: Utc::now() - FULL_READ_EVERY,
            });
            record.full_read_failures.as_mut().unwrap().last_at = Utc::now();
        })
        .unwrap();
        let mut flaky = mockito::Server::new();
        let changes = flaky
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Regex("updated_since".into()))
            .with_status(500)
            .expect(1)
            .create();
        let no_full = flaky
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .expect(0)
            .create();
        assert!(refresh(root, &args(Some(&flaky)), TODAY, dir).kept);
        changes.assert();
        no_full.assert();
        assert_eq!(failures().unwrap().count, 3);
        // A failure saved in the future (a clock set back) doesn't hold the
        // wait, and the next failure counts and is saved at the present.
        save(&records, root, |record| {
            record.full_read_failures.as_mut().unwrap().last_at =
                Utc::now() + chrono::TimeDelta::hours(1);
        })
        .unwrap();
        let mut failing = mockito::Server::new();
        failing
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(500)
            .create();
        let mut forced = args(Some(&failing));
        forced.full = true;
        refresh(root, &forced, TODAY, dir);
        let last = failures().unwrap();
        assert_eq!(last.count, 4);
        assert!(last.last_at <= Utc::now());

        // A full read that comes back clears them.
        let mut fast = mockito::Server::new();
        fast.mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(DECISIONS)
            .expect(1)
            .create();
        let mut full = args(Some(&fast));
        full.full = true;
        assert!(!refresh(root, &full, TODAY, dir).kept);
        assert!(failures().is_none());
    }

    #[test]
    fn an_updated_decision_without_a_rule_file_doesnt_force_every_read_to_be_full() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        let full_query =
            format!("organization_id={ORG}&repository_id={REPO}&include_summaries=false");
        let active = DECISIONS.replacen(
            "\"suggestions\":[]",
            "\"suggestions\":[],\"as_of\":\"2026-11-25T10:00:00.000Z\"",
            1,
        );
        let first = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query.clone()))
            .with_status(200)
            .with_body(active.clone())
            .create();
        let records = config.path().join(DIR_NAME);
        let dir = Some(records.as_path());
        let wrote = refresh(root, &args(Some(&server)), TODAY, dir);
        assert_eq!(wrote.written.len(), 1, "{wrote:?}");
        first.remove();
        // Its rule file goes, and the decision is updated, waiting in Actual AI.
        std::fs::remove_file(root.join(&wrote.written[0])).unwrap();
        let pending = active.replacen("\"status\":\"accepted\"", "\"status\":\"updated\"", 1);
        let full = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Exact(full_query))
            .with_status(200)
            .with_body(pending)
            .expect(1)
            .create();
        let delta = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:00:00.000Z".into(),
            ))
            .with_status(200)
            .with_body(r#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:00:00.000Z"}"#)
            .expect(2)
            .create();
        // One full read for the missing file, then changed-since reads.
        for _ in 0..3 {
            refresh(root, &args(Some(&server)), TODAY, dir);
        }
        full.assert();
        delta.assert();
    }

    #[test]
    fn signed_in_refresh_leaves_an_updated_decisions_rule_file_as_it_is() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        // The sync's file for a decision it reads as updated.
        let synced = "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: updated-1\n    status: updated\n---\n# Use Redis\n";
        let rule = write(root, ".actual/rules/use-redis.md", synced);
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(
                r#"{"adrs":[
                {"id":"updated-1","title":"Use Redis","status":"updated","policyRules":[{"id":"r3","adrId":"updated-1","level":"MUST","statement":"Cache in Redis."}]}
            ],"suggestions":[
                {"id":"updated-2","title":"Use Kafka","status":"updated","policyRules":[{"id":"r4","adrId":"updated-2","level":"MUST","statement":"Publish to Kafka."}]}
            ]}"#,
            )
            .create();
        let records = config.path().join(DIR_NAME);
        for _ in 0..2 {
            let report = refresh(root, &args(Some(&server)), TODAY, Some(&records));
            assert!(report.problems.is_empty(), "{report:?}");
            assert!(
                report.written.is_empty() && report.rewritten.is_empty(),
                "{report:?}"
            );
            assert!(report.removed.is_empty(), "{report:?}");
            assert_eq!(std::fs::read_to_string(&rule).unwrap(), synced);
        }
        assert_eq!(rule_files_by_id(root).len(), 1);
    }

    #[test]
    fn signed_in_refresh_lists_the_files_create_all_would_send_when_that_list_changes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        // One file Actual AI holds, one it doesn't, and one kept as a draft in progress.
        let held = decision_file(
            ID,
            "accepted",
            "Use Postgres",
            "MUST NOT: Add a second database.",
        );
        write(root, "docs/adr/a.md", &held);
        let new = decision_file(
            OTHER,
            "accepted",
            "Use Redis",
            "MUST: Cache sessions in Redis.",
        );
        let new = write(root, "docs/adr/b.md", &new);
        write(
            root,
            "docs/adr/drafts/c.md",
            &decision_file("c", "accepted", "C", "MUST: C."),
        );
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(DECISIONS)
            .create();
        let records = config.path().join(DIR_NAME);

        let first = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert_eq!(first.create_all, Some(vec!["docs/adr/b.md".to_string()]));
        assert!(first.create_all_changed);
        let message = first.message.clone().unwrap();
        assert!(
            message.ends_with(
                "1 file under docs/adr/ isn't in Actual AI yet:\n  docs/adr/b.md\n\
                 `actual adr create --all` sends it."
            ),
            "{message}"
        );

        // The same list again: nothing to say.
        let quiet = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert!(
            !quiet.create_all_changed && quiet.message.is_none(),
            "{quiet:?}"
        );

        // A read that fails lists nothing and keeps the record's list.
        let mut failing = mockito::Server::new();
        failing
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(500)
            .create();
        let kept = refresh(root, &args(Some(&failing)), TODAY, Some(&records));
        assert!(kept.create_all.is_none() && !kept.create_all_changed);
        let json = json_text(&kept);
        assert!(json.contains("\"create_all_changed\": false"), "{json}");
        assert!(!json.contains("\"create_all\": "), "{json}");

        // The list empties: said once.
        wait_over(&records, root);
        std::fs::remove_file(new).unwrap();
        let empty = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert_eq!(empty.create_all, Some(Vec::new()));
        assert_eq!(
            empty.message.as_deref(),
            Some("`actual adr create --all` has no file under docs/adr/ to send now.")
        );
        let files = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert!(files.message.is_none(), "{files:?}");
    }

    #[test]
    fn the_create_all_message_counts_its_files() {
        let paths = ["docs/adr/a.md".to_string(), "docs/adr/b.md".to_string()];
        let text = message(
            Mode::SignedIn,
            &Applied::default(),
            None,
            Some(&paths),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            text,
            "2 files under docs/adr/ aren't in Actual AI yet:\n  docs/adr/a.md\n  docs/adr/b.md\n\
             `actual adr create --all` sends them."
        );
    }

    #[test]
    fn signed_in_refresh_keeps_the_rule_files_when_actual_ai_fails_or_is_slow() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let kept = write(
            root,
            ".actual/rules/kept.md",
            "---\nversion: 2\nmetadata:\n  actual:\n    adr_id: archived-1\n---\n# Kept\n",
        );
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(500)
            .create();
        let records = config.path().join(DIR_NAME);
        let dir = Some(records.as_path());
        let mut failing = args(Some(&server));
        failing.api.json = false;
        // `--repo` isn't a refresh flag, so the remote decides: there is none.
        let report = refresh(root, &failing, TODAY, dir);
        assert!(report.kept);
        assert!(
            report.problems[0].contains("No connected repository"),
            "{report:?}"
        );
        assert!(report.problems[0].ends_with("so the rule files were left as they are."));
        let rendered = render(&report);
        assert!(rendered.starts_with("warning: "), "{rendered}");

        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        // A repository lookup that fails keeps the rule files, and remembers
        // no repository.
        let lookup_fails = server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(503)
            .create();
        let report = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(
            report.kept && report.problems[0].starts_with("Couldn't read your decisions"),
            "{report:?}"
        );
        assert!(load(&records, root).connected_repo.is_none());
        lookup_fails.remove();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        let report = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(
            report.kept && report.problems[0].contains("HTTP 500"),
            "{report:?}"
        );
        assert!(kept.exists());
        // The repository the lookup found stays for the next refresh.
        let found = load(&records, root).connected_repo.unwrap();
        assert_eq!(found.repo_id, REPO);
        assert!(load(&records, root).unresolved.is_none());

        // A server that answers after the time box.
        wait_over(&records, root);
        let mut slow = mockito::Server::new();
        let decisions = |server: &mut mockito::Server| {
            server
                .mock("GET", "/v1/gcp/product/decisions")
                .match_query(Matcher::Any)
                .with_status(200)
                .with_chunked_body(|w| {
                    std::thread::sleep(Duration::from_millis(800));
                    w.write_all(DECISIONS.as_bytes())
                })
                .create()
        };
        decisions(&mut slow);
        let no_lookup = slow
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .expect(0)
            .create();
        let mut hurried = args(Some(&slow));
        hurried.timeout_ms = 200;
        let started = spawned("adr");
        let report = refresh(root, &hurried, TODAY, dir);
        assert!(report.kept);
        // A read of every decision cut off before the repository's first
        // as_of finishes in the background, so a repository whose full read
        // never fits the time box still gets one.
        assert_eq!(report.problems, [BACKGROUND_READ_STARTED]);
        assert_eq!(spawned("adr"), started + 1);
        assert!(kept.exists());
        // A refresh cut off by the time box keeps the repository too.
        assert_eq!(load(&records, root).connected_repo, Some(found));
        no_lookup.assert();
        // The refreshes right after it read nothing; once the wait is over,
        // one tries again and starts another background read, without
        // promising anything, since the first may never have finished.
        let timed_out = |report: &Report| {
            report.problems == ["Actual AI didn't answer within 200 ms, so the rule files were left as they are."]
        };
        let report = refresh(root, &hurried, TODAY, dir);
        assert!(report.kept && report.problems.is_empty(), "{report:?}");
        assert_eq!(spawned("adr"), started + 1);
        // A refresh cut off while that read can still be running, as one of
        // several cut off together is, starts no other.
        wait_over(&records, root);
        let report = refresh(root, &hurried, TODAY, dir);
        assert!(timed_out(&report), "{report:?}");
        assert_eq!(spawned("adr"), started + 1);
        wait_over(&records, root);
        save(&records, root, |record| {
            record.background_read_at =
                Some(Utc::now() - BACKGROUND_READ_EVERY - chrono::TimeDelta::seconds(1));
        })
        .unwrap();
        let report = refresh(root, &hurried, TODAY, dir);
        assert!(timed_out(&report), "{report:?}");
        assert_eq!(spawned("adr"), started + 2);
        // It reads every decision of this checkout, for at most 60 s.
        let last = SPAWNED.with(|s| s.borrow().last().cloned().unwrap());
        assert_eq!(
            last[..5],
            ["adr", "refresh", "--full", "--timeout-ms", "60000"]
        );
        // One argument, so a root that starts with `-` isn't read as a flag.
        assert_eq!(last[5], format!("--root={}", root.to_string_lossy()));
        // A background read's own refresh (`--full`), cut off too, starts no
        // other.
        save(&records, root, |record| record.background_read_at = None).unwrap();
        let mut background = args(Some(&slow));
        background.timeout_ms = 200;
        background.full = true;
        let report = refresh(root, &background, TODAY, dir);
        assert!(report.kept && !report.problems[0].contains(BACKGROUND_READ_STARTED));
        assert_eq!(spawned("adr"), started + 2);
        // An as_of a background read saves while a refresh is reading isn't
        // lost when that refresh fails.
        save(&records, root, |record| {
            record.background_read_at = Some(Utc::now());
            record.changed_since = None;
        })
        .unwrap();
        let mut racing = mockito::Server::new();
        let (meanwhile, checkout) = (records.clone(), root.to_path_buf());
        racing
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(500)
            .with_chunked_body(move |_| {
                save(&meanwhile, &checkout, |record| {
                    record.changed_since = Some(ChangedSince {
                        repo_id: REPO.to_string(),
                        as_of: "2026-11-25T10:09:00.000Z".to_string(),
                        full_read_at: Utc::now(),
                    });
                })
                .unwrap();
                Ok(())
            })
            .expect(1)
            .create();
        wait_over(&records, root);
        let report = refresh(root, &args(Some(&racing)), TODAY, dir);
        assert!(report.kept, "{report:?}");
        let kept_since = load(&records, root).changed_since.unwrap();
        assert_eq!(kept_since.as_of, "2026-11-25T10:09:00.000Z");
        // Now a read of only the changes is due; cut off, it starts no
        // background read.
        save(&records, root, |record| record.background_read_at = None).unwrap();
        let report = refresh(root, &hurried, TODAY, dir);
        assert!(
            !report.problems[0].contains(BACKGROUND_READ_STARTED),
            "{report:?}"
        );
        assert_eq!(spawned("adr"), started + 2);
        // A read of only the changes doesn't bring back an as_of that a
        // refresh of another repository dropped meanwhile: it has no full
        // read behind it.
        let mut dropping = mockito::Server::new();
        let (meanwhile, checkout) = (records.clone(), root.to_path_buf());
        let delta = dropping
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:09:00.000Z".into(),
            ))
            .with_status(200)
            .with_chunked_body(move |w| {
                save(&meanwhile, &checkout, |record| record.changed_since = None).unwrap();
                w.write_all(br#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:10:00.000Z"}"#)
            })
            .expect(1)
            .create();
        let report = refresh(root, &args(Some(&dropping)), TODAY, dir);
        assert!(!report.kept, "{report:?}");
        delta.assert();
        assert!(load(&records, root).changed_since.is_none());
        // Nor does it move back an as_of a background read saved meanwhile.
        let since_then = |as_of: &str| ChangedSince {
            repo_id: REPO.to_string(),
            as_of: as_of.to_string(),
            full_read_at: Utc::now(),
        };
        save(&records, root, |record| {
            record.changed_since = Some(since_then("2026-11-25T10:09:00.000Z"));
        })
        .unwrap();
        let mut later = mockito::Server::new();
        let (meanwhile, checkout) = (records.clone(), root.to_path_buf());
        let delta = later
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::UrlEncoded(
                "updated_since".into(),
                "2026-11-25T10:09:00.000Z".into(),
            ))
            .with_status(200)
            .with_chunked_body(move |w| {
                save(&meanwhile, &checkout, |record| {
                    record.changed_since = Some(since_then("2026-11-25T10:30:00.000Z"));
                })
                .unwrap();
                w.write_all(br#"{"adrs":[],"suggestions":[],"as_of":"2026-11-25T10:10:00.000Z"}"#)
            })
            .expect(1)
            .create();
        refresh(root, &args(Some(&later)), TODAY, dir);
        delta.assert();
        let kept_since = load(&records, root).changed_since.unwrap();
        assert_eq!(kept_since.as_of, "2026-11-25T10:30:00.000Z");
        save(&records, root, |record| record.changed_since = None).unwrap();

        // A read Actual AI turns down, as for a repository no longer
        // connected, lets the next refresh look the repository up again.
        let mut gone = mockito::Server::new();
        gone.mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(404)
            .create();
        wait_over(&records, root);
        let report = refresh(root, &args(Some(&gone)), TODAY, dir);
        assert!(
            report.kept && report.problems[0].contains("HTTP 404"),
            "{report:?}"
        );
        assert!(load(&records, root).connected_repo.is_none());
        assert!(kept.exists());
    }

    #[test]
    fn a_read_turned_down_is_told_apart_from_one_that_failed() {
        for turned_down in [
            ActualError::NotLoggedIn,
            ActualError::AdrAccessDenied {
                message: "denied".to_string(),
                hint: String::new(),
            },
            ActualError::AdrInvalid {
                reasons: Vec::new(),
            },
            ActualError::ApiError("HTTP 404 Not Found".to_string()),
        ] {
            assert!(refused(&turned_down), "{turned_down:?}");
        }
        for failed in [
            ActualError::ApiError("HTTP 502 Bad Gateway".to_string()),
            ActualError::ApiError("error sending request".to_string()),
            ActualError::ServiceUnavailable,
        ] {
            assert!(!refused(&failed), "{failed:?}");
        }
    }

    #[test]
    fn a_checkout_with_no_connected_repository_is_looked_up_again_only_when_that_can_change() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:someone/elsewhere.git"));
        let mut server = mockito::Server::new();
        let lookups = server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .expect(3)
            .create();
        let reads = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .expect(0)
            .create();
        let records = config.path().join(DIR_NAME);
        let dir = Some(records.as_path());
        let mut text = args(Some(&server));
        text.api.json = false;

        let first = refresh(root, &text, TODAY, dir);
        assert!(first.kept);
        assert_eq!(
            first.problems,
            [
                "No connected repository to read decisions for: someone/elsewhere is not a \
              connected repository, so the rule files were left as they are."
            ]
        );
        let lookup = load(&records, root).unresolved.unwrap();
        assert_eq!(lookup.org_id, ORG);

        // Right after, the lookup stands, so nothing is asked or said.
        let second = refresh(root, &text, TODAY, dir);
        assert!(second.kept && second.problems.is_empty(), "{second:?}");
        assert_eq!(render(&second), "");
        assert_eq!(load(&records, root).unresolved, Some(lookup.clone()));

        // Once it's old, the refresh looks again, and finding the same says
        // nothing new.
        save(&records, root, |record| {
            record.unresolved.as_mut().unwrap().at -= chrono::TimeDelta::minutes(11);
        })
        .unwrap();
        let third = refresh(root, &text, TODAY, dir);
        assert!(third.problems.is_empty(), "{third:?}");
        assert!(load(&records, root).unresolved.unwrap().at >= lookup.at);

        // Another remote is looked up at once, and said.
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap()
        };
        git(&[
            "remote",
            "set-url",
            "origin",
            "git@github.com:someone/other.git",
        ]);
        let fourth = refresh(root, &text, TODAY, dir);
        assert!(
            fourth.problems[0].contains("someone/other is not a connected repository"),
            "{fourth:?}"
        );
        lookups.assert();
        reads.assert();
    }

    /// A sign-in whose access token expires within the renewal leeway.
    fn expiring_sign_in() -> StoredCredentials {
        StoredCredentials {
            access_token: "tok".to_string(),
            refresh_token: "refresh".to_string(),
            token_type: "Bearer".to_string(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::seconds(30)),
            scope: None,
            organization_id: ORG.to_string(),
            member_id: "member".to_string(),
            email: None,
            subject: None,
            auth_url: None,
        }
    }

    #[test]
    fn an_access_token_about_to_expire_is_renewed_apart_and_the_files_kept() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let creds = expiring_sign_in();
        store::save(&creds).unwrap();
        let tmp = tempdir().unwrap();
        let before = spawned("whoami");
        // No server: a read would fail with another problem.
        let report = refresh(tmp.path(), &args(None), TODAY, None);
        assert_eq!(spawned("whoami"), before + 1);
        assert_eq!(report.mode, Mode::SignedIn);
        assert!(report.kept);
        assert!(
            report.problems[0].starts_with("Your sign-in is being renewed in the background"),
            "{report:?}"
        );

        // The auth server turned the renewal down: no refresh asks again.
        crate::auth::refresh::note_turned_down(&creds);
        for _ in 0..2 {
            let report = refresh(tmp.path(), &args(None), TODAY, None);
            assert!(report.kept);
            assert_eq!(
                report.problems[0],
                "Actual AI turned down your sign-in's renewal, so the rule files were left as \
                 they are. Sign in again with `actual login`."
            );
        }
        assert_eq!(spawned("whoami"), before + 1);
    }

    #[test]
    fn a_renewal_holding_the_sign_in_lock_gets_no_second_one() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        store::save(&expiring_sign_in()).unwrap();
        let tmp = tempdir().unwrap();
        let before = spawned("whoami");

        // Another process's renewal holds the lock, as one waiting out an
        // outage does: each refresh reports the renewal and starts none.
        let held = store::lock().unwrap();
        for _ in 0..3 {
            let report = refresh(tmp.path(), &args(None), TODAY, None);
            assert!(report.kept);
            assert!(
                report.problems[0].starts_with("Your sign-in is being renewed in the background"),
                "{report:?}"
            );
        }
        assert_eq!(spawned("whoami"), before);

        // Once the lock is free, the next refresh starts exactly one.
        drop(held);
        refresh(tmp.path(), &args(None), TODAY, None);
        assert_eq!(spawned("whoami"), before + 1);
    }

    #[test]
    fn the_time_box_lets_go_of_blocking_work_still_running() {
        // A lookup that outlasts the box: blocking work the runtime can't cancel.
        let stall = || tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(3)));
        let started = std::time::Instant::now();
        let done = within(runtime().unwrap(), 50, async { stall().await });
        assert!(done.is_none());
        let took = started.elapsed();
        assert!(took < Duration::from_secs(2), "{took:?}");
        assert_eq!(within(runtime().unwrap(), 50, async { 7 }), Some(7));
    }

    #[test]
    fn a_sign_in_that_cannot_be_read_leaves_the_rule_files() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let creds = store::credentials_path().unwrap();
        std::fs::create_dir_all(creds.parent().unwrap()).unwrap();
        std::fs::write(&creds, "not yaml: [").unwrap();
        let tmp = tempdir().unwrap();
        write(
            tmp.path(),
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        let report = refresh(tmp.path(), &args(None), TODAY, None);
        assert_eq!(report.mode, Mode::SignedIn);
        assert!(report.kept && report.written.is_empty());
        assert!(report.problems[0].starts_with("Couldn't read your sign-in"));
    }

    #[test]
    fn exec_refresh_prints_json_or_text_and_never_fails() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let tmp = tempdir().unwrap();
        let mut args = args(None);
        args.root = Some(tmp.path().to_path_buf());
        exec_refresh(&args).unwrap();
        args.api.json = false;
        exec_refresh(&args).unwrap();
        assert!(record_dir().unwrap().ends_with(DIR_NAME));
    }

    #[test]
    fn refresh_decision_writes_rewrites_and_removes_one_decisions_rule_file() {
        let tmp = tempdir().unwrap();
        let records = tempdir().unwrap();
        let root = tmp.path();
        let dir = Some(records.path());
        let doc = write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        // Another accepted decision waits for a hook: this refresh is for one.
        write(
            root,
            "docs/adr/b.md",
            &decision_file("id-b", "accepted", "Use Redis", "MUST: Use Redis."),
        );
        let written = refresh_decision(root, ID, TODAY, dir, true);
        assert_eq!(written.written.len(), 1, "{written:?}");
        std::fs::write(
            &doc,
            decision_file(ID, "accepted", "Use Postgres", "SHOULD: Use Postgres."),
        )
        .unwrap();
        assert_eq!(
            refresh_decision(root, ID, TODAY, dir, true).rewritten.len(),
            1
        );
        std::fs::remove_file(&doc).unwrap();
        assert_eq!(
            refresh_decision(root, ID, TODAY, dir, false).removed.len(),
            1
        );
        assert!(load(records.path(), root).rules.is_empty());
        assert_eq!(rule_files_by_id(root).len(), 0);

        // With nowhere to keep the record, the rule file is written all the
        // same and the record's problem comes back apart from the files'.
        let applied = refresh_decision(root, "id-b", TODAY, None, true);
        assert_eq!(applied.written.len(), 1, "{applied:?}");
        assert!(applied.problems.is_empty(), "{applied:?}");
        assert!(applied
            .record_problem
            .unwrap()
            .starts_with("Couldn't save the refresh record"));
    }

    #[test]
    fn refresh_decision_leaves_the_rule_file_of_a_file_that_isnt_normalized() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        // The header names the decision, but its one policy has no level.
        write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "Use it."),
        );
        let applied = refresh_decision(root, ID, TODAY, None, true);
        assert!(applied.written.is_empty(), "{applied:?}");
        assert!(
            applied.problems[0].starts_with("docs/adr/a.md isn't normalized ("),
            "{applied:?}"
        );
    }

    #[test]
    fn a_refresh_that_finds_no_governing_decision_recommends_the_skill_when_that_is_news() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let records = config.path().join(DIR_NAME);
        // A file that isn't normalized isn't a decision yet, so both show, and
        // the recommendation is to convert it rather than draft it again.
        let plain = write(root, "docs/adr/plain.md", "# Use Kafka\n");

        let first = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(first.recommendation, Some(NORMALIZE));
        let message = first.message.clone().unwrap();
        assert!(message.contains("isn't normalized"), "{message}");
        assert!(
            message.ends_with(
                "No decision under docs/adr/ governs yet, and 1 file there records decisions \
                 in another format. Convert it before drafting new ones: `actual adr \
                 normalize --all --dry-run` shows what it would write, and the same command \
                 without `--dry-run` writes it. The plugin's `adr-bootstrap` skill can then \
                 draft ADRs for what it doesn't cover."
            ),
            "{message}"
        );
        let json = json_text(&first);
        assert!(json.contains("\"recommendation\": \"normalize\""), "{json}");

        // Still none governs, since a draft doesn't: nothing new to say.
        std::fs::remove_file(plain).unwrap();
        let draft = decision_file(OTHER, "draft", "Use Redis", "MUST: Use Redis.");
        write(root, "docs/adr/b.md", &draft);
        let quiet = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(quiet.recommendation, None);
        assert!(!quiet.message.as_deref().unwrap().contains("adr-bootstrap"));
        assert!(!json_text(&quiet).contains("recommendation"));

        // A decision that governs ends it, and losing the last one says it again.
        let accepted = decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres.");
        let accepted = write(root, "docs/adr/a.md", &accepted);
        let governed = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(governed.recommendation, None);
        assert_eq!(
            load(&records, root).governing,
            Some(Governing {
                origin: Origin::DocsAdr,
                any: true
            })
        );
        // With every file normalized, the recommendation is the skill.
        std::fs::remove_file(accepted).unwrap();
        let again = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(again.recommendation, Some(BOOTSTRAP_SKILL), "{again:?}");
        assert!(
            again.message.as_deref().unwrap().ends_with(
                "No decision under docs/adr/ governs yet. To draft this repository's first \
                 ADRs, run the plugin's `adr-bootstrap` skill: `actual adr create` writes each \
                 one you pick into docs/adr/."
            ),
            "{again:?}"
        );
        assert!(
            json_text(&again).contains("\"recommendation\": \"adr-bootstrap\""),
            "{again:?}"
        );
    }

    #[test]
    fn decisions_in_another_format_are_recommended_for_normalizing_in_both_modes() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        let records = tmp.path().join("records");
        write(root, "docs/adr/0001-use-kafka.md", "# Use Kafka\n");
        write(root, "docs/adr/0002-use-redis.md", "# Use Redis\n");
        {
            let config = tempdir().unwrap();
            let _guards = signed_out(config.path());
            let out = refresh(root, &args(None), TODAY, Some(&records));
            assert_eq!(out.recommendation, Some(NORMALIZE), "{out:?}");
            let message = out.message.unwrap();
            assert!(
                message
                    .contains("governs yet, and 2 files there record decisions in another format."),
                "{message}"
            );
            assert!(!message.contains("--push"), "{message}");
        }
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(r#"{"adrs":[],"suggestions":[]}"#)
            .create();
        let signed_in = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert_eq!(signed_in.recommendation, Some(NORMALIZE), "{signed_in:?}");
        assert!(
            signed_in.message.as_deref().unwrap().ends_with(
                "None of this repository's decisions in Actual AI governs yet, and 2 files \
                 under docs/adr/ record decisions in another format. Convert them before \
                 drafting new ones: `actual adr normalize --all --dry-run` shows what it would \
                 write, and the same command with `--push` in place of `--dry-run` writes it \
                 and saves each to Actual AI. The plugin's `adr-bootstrap` skill can then draft \
                 ADRs for what they don't cover."
            ),
            "{signed_in:?}"
        );
    }

    #[test]
    fn signed_in_with_no_connected_repository_recommends_normalizing_the_local_files() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, None);
        let mut server = mockito::Server::new();
        let reads = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .expect(0)
            .create();
        let records = config.path().join(DIR_NAME);
        let dir = Some(records.as_path());
        let plain = write(root, "docs/adr/0001-use-kafka.md", "# Use Kafka\n");
        write(root, "docs/adr/0002-use-redis.md", "# Use Redis\n");

        let first = refresh(root, &args(Some(&server)), TODAY, dir);
        assert!(first.kept, "{first:?}");
        assert_eq!(first.recommendation, Some(NORMALIZE), "{first:?}");
        assert!(
            first.message.as_deref().unwrap().ends_with(
                "Signed in, rule files come from a connected repository's decisions in Actual \
                 AI, and none is this checkout's: this directory has no origin remote. No \
                 decision under docs/adr/ governs yet, and 2 files there record decisions in \
                 another format. Convert them before drafting new ones: `actual adr normalize \
                 --all --dry-run` shows what it would write, and the same command without \
                 `--dry-run` writes it under docs/adr/. Saving them to Actual AI with `--push` \
                 needs an origin remote that names a connected repository."
            ),
            "{first:?}"
        );
        assert!(json_text(&first).contains("\"recommendation\": \"normalize\""));

        // Said once: the next refresh finds the same and says nothing.
        let second = refresh(root, &args(Some(&server)), TODAY, dir);
        assert_eq!(second.recommendation, None, "{second:?}");
        assert_eq!(second.message, None, "{second:?}");

        // With every file normalized and none accepted, nothing is recommended:
        // drafting new ones needs the connected repository too.
        std::fs::remove_file(plain).unwrap();
        std::fs::remove_file(root.join("docs/adr/0002-use-redis.md")).unwrap();
        let draft = decision_file(OTHER, "draft", "Use Redis", "MUST: Use Redis.");
        write(root, "docs/adr/b.md", &draft);
        let normalized = refresh(root, &args(Some(&server)), TODAY, dir);
        assert_eq!(normalized.recommendation, None, "{normalized:?}");
        reads.assert();
    }

    #[test]
    fn adrs_only_in_other_tools_folders_are_recommended_for_moving_once() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let records = config.path().join(DIR_NAME);
        write(
            root,
            "doc/adr/0001-record-decisions.md",
            "# 1. Record decisions\n",
        );
        write(root, "doc/adr/0002-use-kafka.md", "# 2. Use Kafka\n");
        write(root, "decisions/0001-use-redis.md", "# Use Redis\n");
        elsewhere::tests::finds();

        let first = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(elsewhere::tests::finds(), 1);
        assert_eq!(first.recommendation, Some(NORMALIZE), "{first:?}");
        assert_eq!(
            first.message.as_deref(),
            Some(
                "No decision under docs/adr/ governs yet, and this repository's ADRs sit in \
                 other tools' folders: 2 in doc/adr/ (adr-tools) and 1 in decisions/. Move and \
                 convert them before drafting new ones: `actual adr normalize --all --move \
                 --dry-run` shows what it would move and write, and the same command without \
                 `--dry-run` moves them into docs/adr/ and converts them. The plugin's \
                 `adr-bootstrap` skill can then draft ADRs for what they don't cover."
            )
        );
        assert!(json_text(&first).contains("\"recommendation\": \"normalize\""));
        // Said once, like the other recommendations, and the folders aren't
        // read again for a recommendation that isn't news.
        let second = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(second.recommendation, None, "{second:?}");
        assert_eq!(elsewhere::tests::finds(), 0);

        // Files under docs/adr/ in another format lead, and `--move` joins
        // their command.
        let fresh = tempdir().unwrap();
        let root = fresh.path();
        write(root, "docs/adr/plain.md", "# Use Kafka\n");
        write(root, "docs/decisions/0003-use-s3.md", "# Use S3\n");
        let mixed = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(mixed.recommendation, Some(NORMALIZE), "{mixed:?}");
        let message = mixed.message.unwrap();
        assert!(
            message.ends_with(
                "No decision under docs/adr/ governs yet, and 1 file there records decisions \
                 in another format. Convert it before drafting new ones: `actual adr \
                 normalize --all --move --dry-run` shows what it would write, and the same \
                 command without `--dry-run` writes it. The plugin's `adr-bootstrap` skill can \
                 then draft ADRs for what it doesn't cover.\nThe `--move` in it brings this \
                 repository's other ADRs into docs/adr/ first: 1 in docs/decisions/ (MADR)."
            ),
            "{message}"
        );
    }

    #[test]
    fn signed_in_with_no_connected_repository_recommends_moving_other_tools_adrs() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, None);
        let mut server = mockito::Server::new();
        let reads = server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .expect(0)
            .create();
        let records = config.path().join(DIR_NAME);
        let dir = Some(records.as_path());
        write(root, ".adr-dir", "architecture/decisions\n");
        write(
            root,
            "architecture/decisions/0001-use-kafka.md",
            "# Use Kafka\n",
        );
        elsewhere::tests::finds();

        // A background read recommends nothing, so it doesn't look through
        // other tools' folders, though the recommendation would be news.
        let mut full = args(Some(&server));
        full.full = true;
        assert_eq!(refresh(root, &full, TODAY, dir).recommendation, None);
        assert_eq!(elsewhere::tests::finds(), 0);

        let first = refresh(root, &args(Some(&server)), TODAY, dir);
        assert_eq!(elsewhere::tests::finds(), 1);
        assert!(first.kept, "{first:?}");
        assert_eq!(first.recommendation, Some(NORMALIZE), "{first:?}");
        assert!(
            first.message.as_deref().unwrap().ends_with(
                "Signed in, rule files come from a connected repository's decisions in Actual \
                 AI, and none is this checkout's: this directory has no origin remote. No \
                 decision under docs/adr/ governs yet, and this repository's ADRs sit in other \
                 tools' folders: 1 in architecture/decisions/ (adr-tools). Move and convert it \
                 before drafting new ones: `actual adr normalize --all --move --dry-run` shows \
                 what it would move and write, and the same command without `--dry-run` moves \
                 it into docs/adr/ and converts it there. Saving it to Actual AI with `--push` \
                 needs an origin remote that names a connected repository."
            ),
            "{first:?}"
        );
        // Once said, it isn't news, and once a decision governs there's
        // nothing to recommend, so neither refresh looks again.
        let second = refresh(root, &args(Some(&server)), TODAY, dir);
        assert_eq!(second.recommendation, None, "{second:?}");
        write(
            root,
            "docs/adr/a.md",
            &decision_file(ID, "accepted", "Use Postgres", "MUST: Use Postgres."),
        );
        let governed = refresh(root, &args(Some(&server)), TODAY, dir);
        assert_eq!(governed.recommendation, None, "{governed:?}");
        assert_eq!(elsewhere::tests::finds(), 0);
        reads.assert();
    }

    #[test]
    fn the_move_recommendation_reads_for_a_connected_repository_and_names_each_folder() {
        use crate::adr::elsewhere::Tool;
        let folder = |path: &str, tool, files| FolderCount {
            path: path.to_string(),
            tool,
            files,
        };
        let folders = [
            folder("doc/adr", Tool::AdrTools, 2),
            folder("docs/decisions", Tool::Madr, 1),
            folder("decisions", Tool::Common, 3),
        ];
        assert_eq!(
            held(&folders),
            "2 in doc/adr/ (adr-tools), 1 in docs/decisions/ (MADR) and 3 in decisions/"
        );
        let recommend = |unnormalized, legacy| Recommend {
            next: NORMALIZE,
            unnormalized,
            legacy,
            elsewhere: &folders[..1],
        };
        let text = message(
            Mode::SignedIn,
            &Applied::default(),
            None,
            None,
            Some(recommend(0, 0)),
            None,
        )
        .unwrap();
        assert_eq!(
            text,
            "None of this repository's decisions in Actual AI governs yet, and its ADRs sit in \
             other tools' folders: 2 in doc/adr/ (adr-tools). Move and convert them before \
             drafting new ones: `actual adr normalize --all --move --dry-run` shows what it \
             would move and write, and the same command with `--push` in place of `--dry-run` \
             moves them into docs/adr/, converts them and saves each to Actual AI. The \
             plugin's `adr-bootstrap` skill can then draft ADRs for what they don't cover."
        );
        let text = message(
            Mode::SignedOut,
            &Applied::default(),
            None,
            None,
            Some(recommend(2, 1)),
            None,
        )
        .unwrap();
        assert!(
            text.contains("`actual adr normalize --all --legacy --move --dry-run`"),
            "{text}"
        );
    }

    #[test]
    fn signed_in_refresh_recommends_the_skill_for_its_own_decisions_and_never_when_kept() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, Some("git@github.com:actual-software/actual-cli.git"));
        let records = tmp.path().join("records");
        // Signed out first, with nothing under docs/adr/.
        {
            let config = tempdir().unwrap();
            let _guards = signed_out(config.path());
            let out = refresh(root, &args(None), TODAY, Some(&records));
            assert_eq!(out.recommendation, Some(BOOTSTRAP_SKILL));
        }
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/connected-repos")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(CONNECTED)
            .create();
        // Only an archived decision: none governs.
        let archived = r#"{"adrs":[{"id":"archived-1","title":"Old","status":"deleted","policyRules":[]}],"suggestions":[]}"#;
        server
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(archived)
            .expect(2)
            .create();

        // The decisions it follows changed, so it says so again, signed in.
        let first = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert_eq!(first.recommendation, Some(BOOTSTRAP_SKILL), "{first:?}");
        assert_eq!(
            first.message.as_deref(),
            Some(
                "None of this repository's decisions in Actual AI governs yet. To draft its \
                 first ADRs, run the plugin's `adr-bootstrap` skill: `actual adr create` saves \
                 each one you pick to Actual AI."
            )
        );
        let second = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert_eq!(second.recommendation, None);

        // A read that fails reads nothing, so it says nothing and keeps the record.
        let mut failing = mockito::Server::new();
        failing
            .mock("GET", "/v1/gcp/product/decisions")
            .match_query(Matcher::Any)
            .with_status(500)
            .create();
        let kept = refresh(root, &args(Some(&failing)), TODAY, Some(&records));
        assert!(kept.kept && kept.recommendation.is_none(), "{kept:?}");
        assert_eq!(
            load(&records, root).governing,
            Some(Governing {
                origin: Origin::ActualAi,
                any: false
            })
        );
    }

    #[test]
    fn the_list_message_counts_its_files() {
        let file = |path: &str| Unnormalized {
            path: path.to_string(),
            adr_id: None,
            reasons: vec!["It has no ADR header.".to_string()],
            legacy: false,
        };
        let list = [file("docs/adr/a.md"), file("docs/adr/b.md")];
        let text = message(
            Mode::SignedOut,
            &Applied::default(),
            Some(&list),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(
            text.starts_with(
                "2 files under docs/adr/ aren't normalized, so they get no rule file:"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_unnormalized_message_names_ten_files_and_counts_the_rest() {
        let list: Vec<Unnormalized> = (0..12)
            .map(|n| Unnormalized {
                path: format!("docs/adr/{n:02}.md"),
                adr_id: None,
                reasons: vec!["It has no ADR header.".to_string()],
                legacy: false,
            })
            .collect();
        let text = message(
            Mode::SignedOut,
            &Applied::default(),
            Some(&list),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(
            text.starts_with("12 files under docs/adr/ aren't normalized"),
            "{text}"
        );
        assert!(
            text.contains("  docs/adr/09.md: It has no ADR header.\n"),
            "{text}"
        );
        assert!(!text.contains("docs/adr/10.md"), "{text}");
        assert!(
            text.contains("\n  and 2 more; `actual adr discover` lists them all.\n"),
            "{text}"
        );

        // Ten are named with nothing more to count.
        let text = message(
            Mode::SignedOut,
            &Applied::default(),
            Some(&list[..10]),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(
            text.contains("docs/adr/09.md") && !text.contains("more;"),
            "{text}"
        );
    }

    #[test]
    fn the_list_message_counts_adr_bot_files_apart_and_names_normalize_legacy() {
        let file = |path: &str, legacy: bool| Unnormalized {
            path: path.to_string(),
            adr_id: None,
            reasons: vec!["It has no ADR header.".to_string()],
            legacy,
        };
        let list = [
            file("docs/adr/a.md", false),
            file("docs/adr/b.md", true),
            file("docs/adr/c.md", false),
            file("docs/adr/d.md", true),
            file("docs/adr/e.md", true),
        ];
        let text = message(
            Mode::SignedIn,
            &Applied::default(),
            Some(&list),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            text,
            "2 files under docs/adr/ aren't normalized, so they get no rule file:\n  \
             docs/adr/a.md: It has no ADR header.\n  docs/adr/c.md: It has no ADR header.\n\
             Normalize each one to a version 2 ADR header naming its id and a body that passes \
             `actual adr check`: `actual adr normalize --all --dry-run` shows how they would \
             convert, and the same command without `--dry-run` converts them.\n\
             3 more aren't normalized: `actual adr-bot` wrote them, so `actual adr normalize \
             --all` leaves them alone; `actual adr normalize --all --legacy --dry-run` shows how \
             they would convert in place."
        );

        // Only adr-bot's: no list, one line with the flag that converts them.
        let text = message(
            Mode::SignedIn,
            &Applied::default(),
            Some(&list[1..2]),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            text,
            "1 file under docs/adr/ isn't normalized, so it gets no rule file: `actual adr-bot` \
             wrote it, so `actual adr normalize --all` leaves it alone; `actual adr normalize \
             --all --legacy --dry-run` shows how it would convert in place."
        );
    }

    #[test]
    fn signed_out_refresh_counts_adr_bot_files_apart_and_recommends_normalize_legacy() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = signed_out(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let records = config.path().join(DIR_NAME);
        // adr-bot's layout: a doc with no header, and a `.claude/rules/` file
        // beside it that opens `<rule_activation`.
        for id in [ID, OTHER] {
            write(
                root,
                &format!("docs/adr/{id}-use-kafka.md"),
                "# Use Kafka\n\n## Policies\n\n- Use Kafka\n",
            );
            write(
                root,
                &format!(".claude/rules/{id}.md"),
                &format!("<rule_activation id=\"{id}\" applies_to=\"**/*\">\n"),
            );
        }

        let first = refresh(root, &args(None), TODAY, Some(&records));
        assert_eq!(first.recommendation, Some(NORMALIZE));
        assert!(
            first.unnormalized.iter().all(|file| file.legacy),
            "{first:?}"
        );
        let message = first.message.clone().unwrap();
        assert!(
            message.starts_with(
                "2 files under docs/adr/ aren't normalized, so they get no rule file: \
                 `actual adr-bot` wrote them, so `actual adr normalize --all` leaves them alone; \
                 `actual adr normalize --all --legacy --dry-run` shows how they would convert \
                 in place.\n"
            ),
            "{message}"
        );
        assert!(
            message.contains("Convert them before drafting new ones: `actual adr normalize --all --legacy --dry-run` shows what it would write"),
            "{message}"
        );
        let json = json_text(&first);
        assert_eq!(json.matches("\"legacy\": true").count(), 2, "{json}");

        // A hand-written file joins them: it's listed, and adr-bot's are counted after it.
        write(root, "docs/adr/plain.md", "# Use Redis\n");
        let quiet = refresh(root, &args(None), TODAY, Some(&records));
        assert!(quiet.unnormalized_changed, "{quiet:?}");
        assert!(!json_text(&quiet).contains("\"legacy\": false"));
        let mut again = quiet.clone();
        again.unnormalized_changed = false;
        again.message = None;
        assert_eq!(
            render(&again),
            ".actual/rules/ already matches docs/adr/.\n1 file under docs/adr/ isn't normalized, \
             so it gets no rule file. `actual adr normalize --all --dry-run` shows how it would \
             convert, and `actual adr discover` lists it.\n2 more aren't normalized: `actual \
             adr-bot` wrote them, so `actual adr normalize --all` leaves them alone; `actual adr \
             normalize --all --legacy --dry-run` shows how they would convert in place.\n"
        );
    }

    #[test]
    fn signed_in_with_no_connected_repository_names_normalize_legacy_for_adr_bot_files() {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let config = tempdir().unwrap();
        let _guards = sign_in(config.path());
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        git_repo(root, None);
        let server = mockito::Server::new();
        let records = config.path().join(DIR_NAME);
        for id in [ID, OTHER] {
            write(
                root,
                &format!("docs/adr/{id}-use-kafka.md"),
                "# Use Kafka\n\n## Policies\n\n- Use Kafka\n",
            );
            write(
                root,
                &format!(".claude/rules/{id}.md"),
                &format!("<rule_activation id=\"{id}\" applies_to=\"**/*\">\n"),
            );
        }

        let first = refresh(root, &args(Some(&server)), TODAY, Some(&records));
        assert_eq!(first.recommendation, Some(NORMALIZE), "{first:?}");
        let message = first.message.unwrap();
        assert!(
            message.contains(
                "none is this checkout's: this directory has no origin remote. No decision \
                 under docs/adr/ governs yet, and 2 files there record decisions in another \
                 format. Convert them before drafting new ones: `actual adr normalize --all \
                 --legacy --dry-run` shows what it would write"
            ),
            "{message}"
        );
    }

    #[test]
    fn a_record_another_refresh_holds_is_left_as_it_is() {
        let records = tempdir().unwrap();
        let root = tempdir().unwrap();
        let held = brief_ledger::lock(records.path(), LOCK_WAIT).unwrap();
        // Never called: `save` gives up before it reads the record.
        let change = |record: &mut Record| record.unnormalized = Some("x".to_string());
        assert!(save(records.path(), root.path(), change)
            .unwrap_err()
            .contains("couldn't be taken"));
        drop(held);
        assert_eq!(load(records.path(), root.path()), Record::default());
    }
}
