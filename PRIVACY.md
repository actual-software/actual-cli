# Privacy & Telemetry

Actual CLI collects minimal telemetry to help us understand usage patterns and
improve the product. How your data is handled depends on whether you are logged
in and on who processes it. This notice is explicit about both:

- **Logged-in events link to your Actual account.** When you are logged in,
  plan-governance events carry one-way `user_id_hash`/`org_id_hash` values.
  Because the CLI computes them deterministically from your account and
  organization ids, Actual's backend resolves them back to your account and
  organization — so logged-in telemetry is first-party, identity-linked data,
  **not** anonymous. Plan-governance events never carry the raw ids, but
  hashing alone does not make identity-linked data anonymous. OpenTelemetry
  events sent to the API address `actual advisor` uses while you're logged in
  carry your sign-in's access token, which names your account as well as the
  organization you signed in to, so Actual can tie them to that organization.
  With the `ACTUAL_TOKEN` environment variable set to a personal access token,
  as on a CI runner, you count as logged in the same way, so those events,
  hooks' included, are identity-linked too.
- **Logged-out events are pseudonymous, not anonymous.** A logged-out run sends
  no account credential, but it still carries the installation's persistent
  `distinct_id` (saved once you've been shown the telemetry notice; before that
  each run sends a new one) — the same id its logged-in runs use, which is not reset on
  logout — and may carry repository-derived hashes such as `repo_id_hash`. Once
  an installation has ever sent a logged-in event, Actual can link that
  `distinct_id`, and so the installation's logged-out events, back to the
  account.
- **Third-party analytics (PostHog) cannot recover your raw ids, but can match
  events to a known repository.** Before telemetry reaches PostHog, the
  account/org/repo identity hashes are peppered
  server-side (the pepper and the hash→account map are never shared), so PostHog
  cannot reverse them to raw account, user, or organization ids. The
  repository-derived keys — `repo_hash`, `repo_url_hash`, and the logged-out
  `org_id` — are **not** peppered: they are deterministic hashes of the
  repository URL/slug that anyone who knows the repository can recompute, so
  someone with access to the analytics data could correlate events to a known
  repository (and a repository under a personal account names its owner).

**One setting turns telemetry off.** `actual config set telemetry.enabled false`
stops every telemetry event in this notice: the counters, the plan-governance
events that reach PostHog through Actual's proxy, and the ADR, check and session-end events.
You don't need a second switch for any of them. The one exception is the records Actual's server keeps of what you do in the Actual web app, which no setting stops (see the `actual adr` events below). The setting covers telemetry, not every
network request: "How to opt out of telemetry" below says what it leaves running.

**You're told once.** The CLI shows a short notice saying what it sends and how
to turn it off: in Claude Code or Codex at the start of a session, through the
plugin, or on your first `actual` command in a terminal. "When you're told about
telemetry" below says where it appears and what it records.

This document describes exactly what data is collected, its privacy class, where
it goes, who can attribute it to you, how long it is kept, and how to opt out.

## What data is collected

### Telemetry counters (pseudonymous)

On each successful run of `actual adr-bot`, the CLI sends counter metrics:

| Metric | Description |
|--------|-------------|
| `cli.sync.adrs_fetched` | Number of ADRs returned by the API |
| `cli.sync.adrs_tailored` | Number of ADRs successfully tailored by the LLM |
| `cli.sync.adrs_rejected` | Number of ADRs filtered out |
| `cli.sync.adrs_written` | Number of ADRs written to output files |
| `cli.sync.adrs_recommended` | Number of ADRs matched and recommended for this repo (only emitted when > 0) |

Each metric includes these tags:

| Tag | Description |
|-----|-------------|
| `repo_hash` | SHA-256 hash of `(repo_url + commit_hash)` -- the counter **never** carries the raw URL or commit |
| `repo_url_hash` | SHA-256 hash of the normalized repo URL alone -- stable across commits, used to count unique repos |
| `source` | Always `"actual-cli"` |
| `version` | CLI version string (e.g. `"0.1.2"`) |

The `cli.sync.adrs_recommended` metric also includes:

| Tag | Description |
|-----|-------------|
| `adr_ids` | Comma-separated list of ADR IDs that were matched for this repo (e.g. `"adr-001,adr-002"`) |

ADR IDs are internal Actual AI identifiers and are not sensitive. Repository identity
remains one-way hashed -- counters never carry raw URLs.

Counters carry no account identity, but they are **pseudonymous, not
anonymous**: `repo_url_hash` is a stable key that links a repository's counters
to each other, anyone who knows the repository can recompute it, and
plan-governance events carry the same hash beside `user_id_hash` when you are
logged in.

Telemetry does not include raw usernames, email addresses, IP addresses, file
contents, file paths, or source code, with one exception: an agent's explanation
or a reason you type for an `other` override, which a signed-in run sends as
`actual.override.reason_text` and which can hold any of these (see below). When you are logged in, plan-governance
events include one-way identity hashes that let Actual, as the first party,
attribute activity to your Actual account, organization, and connected
repository; the events never carry the raw identifiers, but these hashes are
**identity-linked, not anonymous** — see "First-party identity data" below. When
you are not logged in, no account credential is included, but the event still
carries the installation's persistent `distinct_id` (once the telemetry notice
has been shown) and may carry repository-derived hashes, so it is **pseudonymous rather than anonymous** — see
"Logged-out runs" below.

We do not sell or share telemetry with third parties for their own purposes.
Telemetry is sent to PostHog only as Actual's analytics service provider, and
only for operating Actual's product analytics. Before anything reaches PostHog,
the account/org/repo identity hashes are peppered
server-side (the pepper and the hash→account map are never shared), so PostHog
cannot reverse them to raw account, user, or organization ids, and never
receives raw identifiers or customer content. The repository-derived keys
(`repo_hash`, `repo_url_hash`, and the logged-out `org_id`) are **not** peppered,
however: they are deterministic hashes of the repository URL/slug that anyone who
knows the repository can recompute, so events can be correlated to a known
repository.

### Plan-governance events (pseudonymous when logged out; first-party identity-linked when logged in)

When `actual plan-check` or `actual impl-check` (including each command's
`--claude-hook` path Claude Code drives automatically, and the `--codex-hook`
path Codex drives) reaches a verdict --
i.e. it actually judged the plan or diff against at least one selected rule
-- and on `actual check-override`, the CLI sends discrete events describing
the governance outcome, proxied through `api-service.api.prod.actual.ai` to
PostHog. The CLI never talks to PostHog directly and holds no PostHog
credentials — the proxy is its only outbound path for this data.

A run that ends before reaching a verdict -- no rule applies, no runner is
available, the check itself fails, or the diff is empty, couldn't be read or
had every file left out -- sends no plan-governance events at all. This stream cannot be used to measure how often `plan-check`/`impl-check`
run in total, or how often either fails open versus produces a verdict; it
only describes verdicts that were actually reached.

| Event | Sent when |
|-------|-----------|
| `plan_governance_check_started` | Built and queued together with `plan_governance_check_completed` once a run has reached a verdict (the uploader may send the two in different requests) -- not emitted separately at the actual start of the check |
| `plan_governance_check_completed` | A `plan-check` or `impl-check` run reaches a verdict |
| `plan_governance_rule_violation` | One rule did not conform (once per violating rule) |
| `plan_governance_rule_override` | `check-override` clears a rule (once per cleared rule) |
| `plan_governance_scope_select` | A `rules select` / signals-workflow run selected which local ADRs apply (once per run) |

Each event includes a subset of these properties:

| Property | Description |
|----------|--------------|
| `cli_version` | CLI version string |
| `command` | Which subcommand/mode ran (e.g. `"plan-check"`, `"plan-check --claude-hook"`, `"plan-check --codex-hook"`, `"impl-check"`, `"impl-check --claude-hook"`, `"impl-check --codex-hook"`, `"check-override"`, `"rules select"`) |
| `rule_id` | The internal id of the specific rule involved -- an Actual-internal identifier, same category as `adr_ids` above, not a file path |
| `rule_source` | The rule document's internal slug, derived from its filename -- not a filesystem path |
| `decision` | `allow`, `warn`, or `block` -- the outcome for this rule or run |
| `duration_ms` | How long the check or selection took |
| `exit_code` | The process exit code |
| `round_index` / `round_total` | `--claude-hook` revision-loop round and configured maximum, on completion events only |
| `repo_hash` | Same one-way SHA-256 as the sync counters above -- a plain hash of the repo URL + commit, **not** peppered, so recomputable by anyone who knows the repository |
| `repo_url_hash` | Same one-way SHA-256 as the sync counters above -- a plain hash of the repo URL, **not** peppered, so recomputable by anyone who knows the repository |
| `datetime_utc` | RFC3339 UTC timestamp of the event |
| `user_id_hash` | One-way SHA-256 of `"user:"+<user id>`, only when logged in -- the event **never** carries the raw user id; peppered server-side before PostHog |
| `org_id_hash` | One-way SHA-256 of `"org:"+<organization id>`, only when logged in -- the event **never** carries the raw org id; peppered server-side before PostHog |
| `repo_id_hash` | One-way SHA-256 of `"repo:"+<connected-repo id>`, sent whenever that id is known locally -- **including logged-out runs where a repository pin persists**; the event **never** carries the raw id; peppered server-side before PostHog |
| `org_id` | A synthetic, repo-derived org identifier (a UUID from the repo slug), sent **only when not logged in**, so logged-out runs still have an org-shaped grouping key -- derived deterministically from the repo slug and **not** peppered, so recomputable from the repository |
| `reason_length_bucket` | `check-override` only: a coarse length bucket of the override reason (`empty`/`short`/`medium`/`long`) -- derived from length, never the text |
| `reason_len` | `check-override` only: the character length of the override reason |
| `override_source` | `check-override` only: how the override was issued -- `terminal`, `session_prompt` (typed as `/actual:override` in the Claude Code session) or `session_dialog` (chosen in the dialog the plugin shows when a gate denies), or `agent` when the agent overrode the rule itself at the end of its turn |
| `override_gate` | `check-override` only: which gate was blocking the rule when it was overridden (that gate's latest check in the session denied it) -- `plan`, `impl`, or `both` (absent if neither was) |
| `scope_run_id` | `rules select` only: a random per-run correlation id (not derived from any data) |
| `rules_scanned` / `stage1_candidates` / `selected` | `rules select` only: counts of rules scanned, stage-1 candidates, and rules finally selected -- numbers only |
| `stage2_invoked` / `stage2_status` | `rules select` only: whether the LLM rank ran, and its status/degradation (`applied`/`not-needed`/`unavailable`/…) |
| `cache_hit` | `rules select` only: whether the scope index came from cache |
| `runner` | `rules select` only: the rank runner label when stage 2 ran |

**Plan-governance events never carry plan text, diff content, matched rule file
paths, or conflicting plan/diff spans** -- only the rule's internal id/slug and
a coarse allow/warn/block verdict. The check itself does send plan and diff text
to your AI provider: see "Plan and diff checks" below.

#### First-party identity data (logged-in runs)

The `user_id_hash` and `org_id_hash` fields are present only when you are logged
in; `repo_id_hash` is present whenever a connected-repo id is known locally,
which can include logged-out runs where a repository pin persists. All three are
one-way SHA-256 digests of Actual-internal ids, so these events never carry the
raw ids. They let Actual group metrics by account, organization, and repository
without putting those ids in the payload.

These hashes are **first-party, identity-linked data — not anonymous**. Because
the CLI computes them deterministically, Actual's backend can match a hash to
the originating account, organization, and repository, and it applies a secret
server-side pepper to maintain that association. Treat logged-in
plan-governance telemetry as attributable to your Actual account:

- **Who can attribute it:** Actual, as the first party, via its authorized
  backend systems and personnel. The raw-id → hash mapping and the pepper live
  only in Actual's backend.
- **Third parties cannot recover raw ids:** the pepper and the mapping are never
  shared, so PostHog cannot reverse `user_id_hash`/`org_id_hash`/`repo_id_hash`
  to raw account, user, or organization ids. This protection covers the peppered
  identity hashes only — the unpeppered, repository-derived keys (`repo_hash`,
  `repo_url_hash`, and the logged-out `org_id`) stay recomputable from a known
  repository, so events can still be correlated to that repository.
- **Purpose:** to attribute product-analytics activity to an account/org/repo so
  Actual can measure and improve governance features per customer.
- **Retention & deletion:** the association is kept for as long as needed to
  provide product analytics for your account and is deleted, or the link
  severed, on account deletion or a verified deletion request.

#### Logged-out runs

Logged-out runs carry no account credential and no `user_id_hash`/`org_id_hash`,
but they are **pseudonymous, not anonymous**, for two reasons. First, they still
send the installation's persistent `distinct_id` (once the telemetry notice has
been shown) — the same id used on logged-in
runs, since logout removes stored credentials but does not reset it — so once an
installation has ever sent a logged-in event, Actual can link that `distinct_id`,
and therefore the installation's logged-out events, back to the account. Second,
they can still carry a `repo_id_hash` (when a repository pin persists) and the
repo-derived `repo_hash`/`repo_url_hash`/`org_id`, which are recomputable from a
known repository.

`actual check-override` reports a cleared rule by sending a dedicated
`plan_governance_rule_override` event (one per cleared rule), distinct from a
real check's completion so overrides are cleanly separable and override rate has
an unambiguous denominator. **The override reason is customer free text, and
the event never carries it or a hash of it** -- only `reason_length_bucket` and
`reason_len` (see above). A reason is optional; without one,
`reason_length_bucket` is `empty`. The OpenTelemetry override event is the one
place typed or agent-written reason text goes, and only for the `other` code from a signed-in
run (see `actual.override.reason_text` below).

Each event also carries a `distinct_id`: a random, opaque identifier
stored locally (`~/.actualai/actual/telemetry-id`) once you've been shown the
telemetry notice, never derived from a username, email,
hostname, or any other identifying material. It exists so events from the
same installation can be grouped over time. Until the notice has been shown,
nothing is saved and each run sends a new random `distinct_id`, so those events
can't be grouped by installation. **It persists across login and
logout** — it is written once and reused forever, and logging out removes your
stored credentials but does not reset it — so an installation sends the same
`distinct_id` whether or not you are logged in. It is generated independently of
`repo_hash`/`repo_url_hash` (i.e. not cryptographically derived from them),
but **every plan-governance event carries `distinct_id` and
`repo_hash`/`repo_url_hash` together in the same payload** -- that pairing is
how events are grouped per installation, and it also means an installation
can be correlated with the set of repositories it has run `plan-check` or
`impl-check` against over time. On a logged-in run the `distinct_id` travels in
the same event as the `user_id_hash`/`org_id_hash` above, which Actual's backend
resolves to your account; because the id is stable across logout, Actual can
then attribute that installation's **logged-out** events to the same account
too. Do not read `distinct_id` as making any event anonymous.

Each event also carries an `insert_id`: a fresh random UUID generated per
event, used only so the proxy can drop an accidental duplicate delivery of the
same event. It carries no information about the installation, repository, or
user, and is reused verbatim only if the same event is re-sent from the local
spool (below), so a retry collapses into one server-side rather than
double-counting.

Every plan-governance event, from `plan-check`, `impl-check`, `check-override`
and `rules select` alike, is delivered through a small durable outbox rather
than an in-process send, so no command waits on the network: the event is
first written to a local spool file
(`~/.actualai/actual/scope-telemetry-spool.jsonl`, created readable only by the
owner) and then delivered by a separate best-effort uploader, with the entry
removed once the proxy confirms it, or once the proxy rejects it as invalid
sent on its own. An entry stays queued for a later run while the endpoint
can't be reached, when the request fails on its credentials, its route or its
size, and when the proxy reports that it failed to forward any event in the
same request. The spool holds **only** the same
already privacy-filtered event payload that would go on the wire -- counts, enums,
hashed ids, `distinct_id`, `insert_id` -- never plan text, rule text, file
paths, or any raw identifier. It is bounded in size (the oldest entries are
dropped once it is full) and is never written for an opted-out run.

The one setting under "How to opt out of telemetry" stops plan-governance events
too -- they share the exact same opt-out check as the sync counters, and it runs
before any repo-identity hashing or `distinct_id` creation, not just before the
network send: an opted-out run never touches git for telemetry and never writes
`~/.actualai/actual/telemetry-id`.

### ADR, check and session events (OpenTelemetry, sent to Actual's API by default; first-party identity-linked when sent there while you're signed in)

The CLI sends OpenTelemetry log events about ADRs on six occasions:

- `actual.adr.detected`, with `actual.detection.method` set to `context`, the
  first time any of an ADR's rules is added to an agent's context during a
  Claude Code or Codex session, even when the brief has room for only some of
  them. It comes from the `rules brief --claude-hook` path Claude Code drives
  or the `rules brief --codex-hook` path Codex drives, and it
  counts an ADR once per session, whichever agent or subagent it reached and
  however often the context is compacted. A manual `actual rules brief` run
  sends nothing.
- `actual.adr.detected`, with `actual.detection.method` set to the gate,
  `planning` or `implementation`, when `plan-check` or `impl-check` judges any
  of an ADR's rules through `--claude-hook` or `--codex-hook`, whatever the
  verdict, with `actual.adr.verdict` set to the strongest verdict the check
  gave any of those rules. It counts an ADR once per session at each gate, and
  again when a later check at that gate gives it a stronger verdict.
- `actual.gate.evaluated`, with `actual.gate.outcome` set to `breached` and
  `actual.gate.type` naming the gate, when either gate blocks on one of an
  ADR's rules with a `conflicting` or `requires_decision` verdict, counted the
  same way. A blocking verdict sends both a detected and an evaluated event,
  and a check run outside a Claude Code hook sends neither.
- `actual.gate.evaluated`, with `actual.gate.outcome` set to `overridden`, each
  time a human records an override with `actual check-override`: one event per
  ADR with a rule the command names, every time it runs. The agent overriding a
  rule itself, where it may, sends one too, with `actual.override.source` set to
  `agent`.
- `actual.gate.resolved`, once per ADR when a gate's block on it ends, with
  `actual.gate.resolution` saying how: `fixed` when a later check judges its
  rules followed, `not_rechecked` when a later check decides without judging
  them followed (its selection or the judged window left them out, nothing
  applied, or the judge found them not applicable),
  `round_limit` when the round limit lets the check through over them,
  `overridden` when a human or the agent overrides them, and `still_open` when the session
  ends with them still blocking. A block opens at the first check that denies
  one of the ADR's rules and ends when the last of them stops blocking, so a
  block that returns after a fix sends a second event. When the ADR's rules
  end differently, the event reports the least resolved of them. A session
  killed before its end hook runs sends nothing for its open blocks, and
  neither does a session in a Codex older than 0.166 or with an Actual plugin
  older than 3.8.0, which have no end hook.
- `actual.adr.reported`, when the agent answers the end-of-turn question about
  which ADRs it used (described below): one event per listed ADR it names,
  and one more for any names the question never listed.

A rule file without a v2 header sends none of them.

Each `plan-check` or `impl-check` run that reaches a verdict also sends two
events about the check itself, whether Claude Code ran it as a hook or someone
ran the command:

- `actual.action.started`, stamped when the check started, before its judge
  was called.
- `actual.action.completed`, once the check has its verdict, with its outcome,
  what made a `warn` one, and how long it took.

They're sent on the same runs as the plan-governance `check_started` and
`check_completed` events, with the same outcome, but only to the outputs
below. A run outside a Claude Code hook sends them with no session or agent.

The brief and both gates also send `actual.filter.evaluated`, which says how
they narrowed the repository's rule files down to what reached the agent or
the judge. `plan-check` and `impl-check` send one every round of
`--claude-hook` or `--codex-hook`, including a round where nothing applies.
`rules brief` sends one from either hook mode only when its brief adds an ADR
the session hasn't reported yet, alongside that ADR's `actual.adr.detected`, so a brief that
repeats what the agent already has sends nothing. The event counts rule files:
how many the index holds, how many each step dropped and why, and how many
were kept. It names the kept ones only by their ADR reference, with each ADR's
best score. A dropped rule file is never named, and a manual run of any of the
three sends nothing.

The plugin's `SessionEnd` hook also sends `actual.session.ended` at session end, with Claude Code's session id, its coarse end reason (`clear`, `resume`, `logout`, `prompt_input_exit` or `other`), and a boolean saying whether the last completed hook check blocked. A session that hasn't completed a check reports `false`. A completed hook check after an end reopens that session, so its next end reports the updated verdict. Repeated ends without another hook check are suppressed, including a resume with no completed check. Direct checks don't change that state. A killed process can't run its end hook; missing events still need an inactivity fallback. Delivery uses the same best-effort spool and outputs as check events. The end also sends `actual.gate.resolved` with `still_open` for each block still open, once.

Signed in to Actual's API, the end also carries the session's token totals per model: input, output, cache-read and cache-write tokens for each model Claude Code recorded, in the six `actual.usage.*` attributes below. The hook reads them on your machine from the transcript the `SessionEnd` hook names. It uses the last `cost-state` line Claude Code wrote, which also counts subagents and background calls, and otherwise adds up each assistant message's usage in the transcript and its `subagents/` folder. Signed out, the hook never opens the transcript. Only the counts and the model names are sent. A model name is sent exactly as Claude Code recorded it, so a deployment through a cloud provider sends that provider's model id, which can be a name your organization chose. The scan gives up after 500 ms, and an end that can't read the transcript, finds no usage or runs out of time carries no totals and says nothing about why. The totals are cumulative and come from the last end the CLI reported, which isn't always the session's last end: a later end is suppressed as a repeat until a hook check completes, so a session resumed for work that completes no check keeps the totals of its earlier end.

A Codex session's end is sent through the plugin's `SessionEnd` hook (plugin 3.8.0 or later, on Codex 0.166 or later); an older plugin or Codex sends no `actual.session.ended` and nothing for its open blocks. The end is sent as Claude Code's is, with `still_open` for each block still open, and signed in it carries the same six attributes, read from the session rollout the hook names. Its end reason is always `other`, the only one Codex gives. The CLI adds up the usage Codex recorded for each model response, under the model the response's turn ran on, so the requests that compact the history count too. Codex counts cached tokens inside its input, so input is sent less the cached tokens and means what Claude Code's does. The sign-in rule, the 500 ms limit and the repeat suppression above apply unchanged, and a model name is sent exactly as Codex recorded it.

While telemetry is on, or in debug mode, the gates keep each open block in the session's state under `plan-check-sessions/` in the user config directory: the ADR reference and file ids, the rules blocking, the `actual.action.id` of the check that opened it and its counts. A block's entry is removed when its event is sent, or by the next check of that gate once telemetry is off outside debug mode, which sends nothing for it, and the rest of that state is pruned after 7 days.

While telemetry is on, at the end of each Claude Code turn that changed files, `impl-check --claude-hook` asks the agent which of the session's ADRs it used, and the agent answers with `actual rules report-use`, naming an ADR and a line for each claim, with the file's path relative to the repository root. Nothing on your machine reads the answer, so with telemetry off, or in a build without telemetry, the question isn't asked; debug mode still asks, and logs the events it would have sent. The CLI checks each claim on your machine: it holds when the ADR was one the question listed and the line is one the turn added or changed (or within three lines of one, in the same hunk), or a line of the plan `plan-check` judged that turn. For each listed ADR the answer names it sends `actual.adr.reported`, with the turn and the check's verdict on the claim. Every name the question never listed shares one more event, with an empty ADR reference, and the names themselves are never sent. Only a verified diff claim sends its file's repository path, and only in a signed-in request; an unverified claim sends no path. A path outside the repository, one that climbs with `..` and one longer than 1024 bytes name no file, so their claims are unverified and the session state keeps no path for them. The claims, the lines they point to and anything the agent wrote beside them stay in the session's state under `plan-check-sessions/` in the user config directory, which is pruned after 7 days like the rest of that state. So that a claim can point at a plan line, `plan-check` keeps the full text of the plan it judged in the same state until that turn's answer is recorded or the next prompt starts, and then only the plan's line count. A session that ends before either keeps the plan until the 7-day prune. With telemetry off, outside debug mode, no plan is kept. An answer of `--none` sends nothing.

To show you what a check found and how the session's checks went, the gates also keep, in the same session state under `plan-check-sessions/`, with telemetry on or off and also after a round that couldn't check anything: for each rule a check is blocking, the changed file and line the check quoted, the quoted code (one sanitized line, at most 240 characters), a digest of that file's changes when it was found, whether an earlier turn left it there, and the judge's explanation (one sanitized line); the next judged round replaces these, or keeps them while that file's changes are the same; a digest of each changed file's content when the turn started, which is how a check tells an earlier turn's conflict from this one's; how many of the session's checks passed, were fixed, were let through at the round limit or couldn't run; and the latest check's gate, outcome, rule counts and the titles of the decisions it blocked on. Each override also keeps the turn it was made in and whether you've been shown it. None of this is sent anywhere, and it is pruned after 7 days with the rest of that state. `actual session summary` and `actual check-override --list-blocking` read it to show you the session line and the dialog's question, and send no telemetry: they only read state on your machine for display, run on every turn and every block, and the check events already describe the same rounds. `actual check-override --dialog` sends none for the questions it gives either, for the same reasons; the override it records when you keep your changes sends the override event, with `actual.override.source` `session_dialog`, as the plugin's dialog did before. `actual doctor` sends no telemetry event, signed in or out: it only reports how this machine is set up, which is what a person runs it to see, and an event about that would describe the machine rather than how the CLI's ADR guidance works.

`actual mcp` sends no telemetry event for any of its tools, signed in or out, and runs each command behind a tool with telemetry, the enforcement log and the scope-index cache off (`ACTUAL_NO_TELEMETRY`, `ACTUAL_ENFORCEMENT_LOG=off`, `ACTUAL_SCOPE_CACHE=off`). Every tool is marked read-only for the client, and an MCP client may run one on every step without a person asking, so a tool that recorded an event or a log line would be writing on your machine and sending data each time, which a read-only tool must not do. `doctor` runs with your own settings, and sends nothing as above. The plugin's hooks, which run the same checks through `actual hook`, send their events as before.

When an `impl-check` hook round judges only some of the rules that apply, it also keeps the diff it judged, in a `.diff` file beside the session's state under `plan-check-sessions/` in the user config directory, readable only by you (`0600`). The note it prints names that file in the command that checks the rest, `actual impl-check --diff-file <that file> --max-rules N`, so the command reads the same diff however the work has moved on since. The next prompt of the session removes the file, so does a round that judges every rule, and it is pruned after 7 days with the rest of that state. With telemetry off, outside debug mode, no diff is kept and the note names no file. The diff stays on your machine; the file is not sent anywhere.

A verified claim is weaker evidence than the word suggests. The check confirms two things: the ADR was one the question listed, and the line is one the turn added or changed (or within three lines of one, in the same hunk), or a line of that turn's plan. Nothing ties the ADR to the line, so any listed ADR verifies on any changed line. `verified` means the agent's report points at real work from that turn, and the agent's word is still the only evidence that the ADR shaped it.

The `actual adr` commands send one event per run:

- `actual.adr.discovered` from each `actual adr check` run, signed in or not:
  how many decision files it checked, how many failed the save rules, how many
  likely duplicates it listed, its outcome and exit code, whether standard
  input was a terminal, and how long it took.
- `actual.adr.reviewed` from each run of `accept`, `reject`, `publish`,
  `unpublish`, `delete`, `restore` and `update`: the command, its pathway
  (`local` signed out, on the files under `docs/adr/`, or `cloud` signed in,
  on Actual AI's decisions), the state the decision was in before the run,
  the decision it acted on, whether that decision is AI-grouped and how many
  rows its group action covers, then the same outcome, exit code, terminal
  flag and duration. Signed out, `publish`, `delete` and `update` work on the
  files and send no decision id, while `accept`, `reject`, `restore` and
  `unpublish` stop before they read a decision and send the outcome
  `not_signed_in` with no decision.
- `actual.adr.created` from each run of `adr create` (and its alias
  `adr new`): where the decision went (`local` files under `docs/adr/` signed
  out, Actual AI signed in), whether it came from flags or from
  `create --file`, the status it was written or saved with, how many policies
  it has, whether a signed-in save left its scope or publish step unfinished,
  and the id a signed-in run saved it under, then the same outcome, exit code,
  terminal flag and duration. A signed-out run has no id to send. A flag the
  pathway can't take is refused before the run starts, and sends no event.
- `actual.adr.surveyed` from each `actual adr discover` run, signed in or
  not: how many files it listed, and how many of them need converting,
  re-indexing, a check for a duplicate, or saving to Actual AI after an edit
  to a synced decision; whether it compared synced decisions with Actual AI;
  then the same outcome, exit code, terminal flag and duration.
- `actual.adr.normalized` from each `actual adr normalize` run, signed in or
  not: how many files it reported on, and how many it converted, re-indexed,
  left with questions, skipped or left unchanged (with `--dry-run`, how many
  it would have converted or re-indexed); whether it ran with `--dry-run` and
  with `--push`, how many decisions `--push` saved to Actual AI and how many
  it couldn't save; then the same outcome, exit code, terminal flag and
  duration. A `--push` save sends no `actual.adr.created` event of its own.

None of these events carries a decision's title, context, policy text or
scope globs, a file path, or the text of `reject --reason`. `adr list`,
`adr show`, `adr refresh` and `adr create --all` send none of them.

Actual's server also records the same kinds of action when you take them in the Actual web app. Each accept, reject, publish, move to draft, delete, restore or edit of a decision there records one `actual.adr.reviewed` event tied to your organization, and so does publishing or editing a signal's draft decision. It holds the action, the decision's id (or the signal's), whether it acted on a decision or a signal's draft, your Actual user id, the outcome and how long the action took, plus whether the decision is AI-grouped and how many rows its group action covers, whether an accept saved edits first and whether a grouped delete was permanent. Each decision you create or import there records one `actual.adr.created` event with the decision's id, your Actual user id, whether it came from the form or a file, the status it was saved with and how many policies it has. Neither has an exit code or terminal flag, and neither carries a title, policy text or rejection reason. An action you run from the CLI is reported by the CLI alone, so it's never counted twice: the server records only requests signed in through the web app's session, and a request made with a CLI sign-in token leaves no record. An Actual administrator acting inside your organization leaves none either.

The CLI's telemetry setting doesn't reach these records: `telemetry.enabled false` and `ACTUAL_NO_TELEMETRY` stop what the CLI sends, and the server records a web action whatever either is set to, with no setting of its own to stop it. Each record also carries a raw account identifier, your Actual user id. These records are first-party, identity-linked data:

- **Who can attribute them:** Actual, as the first party, via its authorized backend systems and personnel. They're stored with the other events Actual's API receives and don't go to PostHog or any other third-party analytics service.
- **Purpose:** to measure how each organization creates and reviews its decisions in the web app, alongside what the CLI reports.
- **Retention & deletion:** they have no end date, and are deleted when the organization is deleted or on a verified deletion request for it. Deleting your Actual account alone doesn't remove them.

`adr create --all` saves each decision file with its path in the repository,
so a second save of the same file returns the decision the first one made. It
keeps what it last did with each file (the path, a SHA-256 hash of the text,
the outcome and the decision's id) in `adr-create-all/` under the user config
directory, one file per organization and repository named by a hash of the
two. Nothing sends that record; the next `create --all` and `adr refresh`
read it.

Local session state stores only that boolean, a duplicate-suppression flag and the rules directories a gate opened a block under, so the end can find those blocks, in `session-telemetry/` under the user config directory (by default `~/.actualai/actual/`), under a filename hashed from the session id. A file untouched for 7 days is deleted the next time any session's state is written. Telemetry opt-out prevents both recording and sending this state, except that debug mode still records the rules directories, so its end can log the blocks still open. The hook never sends the transcript, its path, its text, the working directory, a rules directory or free-form end reasons; signed in, it reads the transcript only for the token counts and model names described above.

The events exist to evaluate the CLI: whoever receives them can see which ADRs
each session's agents were given, which ones the gates checked work against and
blocked on, which of them a human or the agent overrode and why (as a code, plus, from a
signed-in run, the agent's explanation or the text you typed for an `other` override), how each check came out
and what made a check warn, how long it took, and when and how a session ended and whether its last completed hook check blocked, plus, from a signed-in session, how many tokens each model used in it.

**Release builds send these events to Actual's API by default.** They go to
`/v1/logs` on the address the CLI's other telemetry uses: the config file's
`api_url`, which is `https://api-service.api.prod.actual.ai` unless you've
changed it. Turning telemetry off stops them before anything is built. A debug
build, which is what `cargo build` and `cargo test` make without `--release`,
sends them only to an endpoint you set, so the CLI's own test runs never send
them to Actual's API. Two settings change where they go:

- `telemetry.otlp_logs_endpoint` (or the `ACTUAL_OTLP_LOGS_ENDPOINT` env var):
  an OTLP/HTTP logs URL used as-is in place of the default. Events are sent to
  it as binary protobuf (`Content-Type: application/x-protobuf`). It must use
  HTTPS unless it's localhost, and the CLI doesn't follow redirects, so events
  reach that URL and no other. A URL that breaks those rules sends them
  nowhere, never to the default. The standard `OTEL_EXPORTER_OTLP_*` variables
  aren't read.
- `telemetry.otlp_file` (or `ACTUAL_OTLP_FILE`): an absolute path on your
  machine, unset by default. Each request is appended to it as one line of
  OTLP/JSON, in a file readable only by the owner, and is still sent to the
  endpoint. A file that already exists is restricted to its owner before
  anything is added, and nothing is written to a path that isn't a regular
  file or whose permissions can't be changed.

Set either with `actual config set`. Setting the endpoint to `""` returns it to
the default, so turning telemetry off is the way to stop these events. They
don't go to PostHog.

**Signed in, events sent to Actual's API carry your sign-in.** When the
endpoint has the scheme, host and port of the address `actual advisor` uses
(`ACTUAL_API_URL` when it's set, otherwise
`https://api-service.api.prod.actual.ai`) and you've signed in with
`actual login` or set `ACTUAL_TOKEN`, each request carries your sign-in's
access token, or the `ACTUAL_TOKEN` token, in its `Authorization` header. The token names your account as well as the organization
you signed in to, and Actual ties its events to that organization. Events you
recorded while signed out, or signed in to another
account or organization, go in a request of their own without the token. A
request Actual refuses with a 401 is sent once more without it. Any other
endpoint, a custom one included, never gets the token. The default endpoint is
at that address unless the config file's `api_url` or `ACTUAL_API_URL` names
another one. Override reason text, `actual.override.reason_text`, the decision a
review or create command acted on, `actual.adr.decision_id`, a reported claim's file
path, `actual.report.file_path`, and a session end's token totals, the six
`actual.usage.*` attributes, go only in a request that carries the token:
every request without it, and the file sink's copy of that request, leaves
those attributes out and keeps the rest, the reason code included.

Every event carries the first nine attributes below. An ADR event adds
`actual.adr.ref` and `actual.adr.ids`, then its own: `actual.detection.method`
on `actual.adr.detected` events, plus `actual.adr.verdict` on those from a
gate, `actual.gate.outcome` on
`actual.gate.evaluated` events, `actual.gate.type` on breach events and
`actual.gate.denied_types`, `actual.override.blocking_types`,
`actual.override.source` and `actual.override.reason` on override events, plus
`actual.override.reason_text` on an override whose code is `other`, in a
request that carries your sign-in's token. A check event adds
`actual.action.type` and `actual.action.mode`, and the completed one
`actual.action.outcome`, `actual.action.warn_reasons` and
`actual.action.duration_ms`. A session-end event adds `actual.session.end_reason` and `actual.session.last_check_blocked`, plus, in a request that carries your sign-in's token, `actual.usage.source`, `actual.usage.models`, `actual.usage.input_tokens`, `actual.usage.output_tokens`, `actual.usage.cache_read_tokens` and `actual.usage.cache_write_tokens` when the transcript gave totals. An `actual adr` check
event adds `actual.adr.check.files`, `actual.adr.check.failed_files` and
`actual.adr.check.duplicates`; a review event adds `actual.adr.review.action`,
`actual.adr.review.pathway`, `actual.adr.review.prior_status`,
`actual.adr.review.grouped` and `actual.adr.review.group_rows`, plus
`actual.adr.decision_id` in a request that carries your sign-in's token; a
create event adds `actual.adr.create.target`, `actual.adr.create.source`,
`actual.adr.create.status`, `actual.adr.create.policies` and
`actual.adr.create.partial`, plus `actual.adr.decision_id` the same way; a
discover event adds `actual.adr.survey.files`,
`actual.adr.survey.to_normalize`, `actual.adr.survey.to_reindex`,
`actual.adr.survey.to_review`, `actual.adr.survey.to_push` and
`actual.adr.survey.compared`; a normalize event adds
`actual.adr.normalize.files`, `actual.adr.normalize.converted`,
`actual.adr.normalize.reindexed`, `actual.adr.normalize.needs_input`,
`actual.adr.normalize.skipped`, `actual.adr.normalize.unchanged`,
`actual.adr.normalize.dry_run`, `actual.adr.normalize.push`,
`actual.adr.normalize.pushed` and `actual.adr.normalize.push_failed`; and
all five add `actual.adr.command.outcome`, `actual.adr.command.exit_code`,
`actual.adr.command.stdin_is_terminal` and `actual.adr.command.duration_ms`.
A report event adds `actual.adr.ref` and `actual.adr.ids`, then `actual.turn.index`, `actual.report.check_action_id`, `actual.report.evidence`, `actual.report.evidence_reason` and `actual.report.anchor`, plus `actual.report.file_path` in a signed-in request.
A filter event adds `actual.filter.selector`, `actual.filter.min_score`, `actual.filter.index_size`, the ten `actual.filter.dropped.*` counts, `actual.filter.kept_count`, `actual.filter.kept_refs` and `actual.filter.kept_scores`.
A resolution event adds `actual.adr.ref` and `actual.adr.ids`, then `actual.gate.type`, `actual.gate.mechanism`, `actual.gate.resolution`, `actual.gate.rounds`, `actual.gate.denials` and `actual.gate.block_action_id`.
An unknown value is sent as an empty string. Apart from
`actual.override.reason_text`, which holds a person's or agent's explanation,
`actual.adr.decision_id`, `actual.report.file_path` and the six
`actual.usage.*` attributes, all of which go only in a signed-in request,
none of them names you, your organization, your
repository or this installation, so an event
carries the same other fields signed in or out. Only the token on a signed-in request to Actual's API, described above,
says whose events they are, and it makes every event in that request
first-party identity-linked. Sent signed out or to another endpoint, an event
has only the classes its fields carry below:

| Attribute | What it is | Privacy class |
|-----------|------------|---------------|
| `log.record.uid` | The event's `actual.event.id`, repeated under the name OpenTelemetry tools use to drop a duplicate delivery | anonymous |
| `actual.event.id` | A fresh random UUIDv7 per event | anonymous |
| `actual.event.schema_version` | The version of this attribute set, currently `20` (2 added `actual.override.reason` and `actual.override.reason_text`, 3 added the `actual.adr.discovered` and `actual.adr.reviewed` events, 4 added `actual.adr.verdict`, 5 added `actual.adr.reported` and its attributes, 6 added `actual.filter.evaluated` and its attributes, 7 added `actual.gate.resolved` and its attributes, 8 changed only what Actual's web app records, 9 added `actual.adr.created` and its attributes, 10 added `actual.adr.review.pathway` and `actual.adr.review.prior_status`, 11 added the `actual.usage.*` attributes, 13 added the `actual.adr.surveyed` and `actual.adr.normalized` events and their attributes, 14 widened `actual.filter.dropped.excluded_path` to count a rule file whose declared paths cover none of a diff's changed files, and 15 added `actual.plugin.version`, `actual.agent.host` and `actual.install.channel`, 16 removed email addresses and home directories from `actual.override.reason_text`, 17 and 18 are ADR Enforce v2's, which shares this line, and 19 added `actual.filter.dropped.excluded_language` and moved the rule files it counts out of `actual.filter.dropped.excluded_path`, and 20 added `agent` to `actual.override.source`) | anonymous |
| `actual.action.id` | A fresh random UUIDv7 per run of the CLI, shared by every event that run sends | anonymous |
| `actual.session.id` | Claude Code's id for the conversation: random, generated by Claude Code, never derived from account data. It groups one conversation's events. An override event carries the id the human passed to `check-override --session`, which the gate's denial printed, and a check run outside a hook and every `actual adr` event send it empty | first-party identity-linked |
| `actual.agent.id` | Claude Code's id for the subagent that was briefed, or whose plan or diff a gate checked, empty for the main agent, on every override event and `actual adr` event, and on a check run outside a hook. On `actual.gate.resolved` it names the agent whose check ended the block, which can differ from the one the block stopped, because a session's agents share each gate's blocks; it is empty for an override and at the session's end: random, generated by Claude Code | first-party identity-linked |
| `actual.plugin.version` | The plugin release that started the run, as the plugin reports it in `ACTUAL_PLUGIN_VERSION` to every `actual` it runs, sent as its three numbers (`3.5.0`) with any prerelease tag or build metadata dropped. Empty when the plugin didn't start the run, such as a command the agent or you run in a shell, or when the value isn't a version | anonymous |
| `actual.agent.host` | The coding agent the run was started under, from the variables agents set on the processes they start, checked in this order: `codex` when the plugin's Codex hooks started it (`ACTUAL_HOOK_HOST=codex`), `claude-code` when `CLAUDECODE` or `CLAUDE_CODE_ENTRYPOINT` is set, as on Claude Code's hooks and shell, `codex` when `CODEX_THREAD_ID` or `CODEX_SESSION_ID` is set, as on Codex's shell, `cursor` when `CURSOR_AGENT` is set, as on Cursor's agent, and `other` for anything else: a terminal, CI, or an agent that sets none of them. Another agent that sets one of these variables reports as that agent. A run started under two agents reports the first this order finds. Only the word is sent, never a variable's value | anonymous |
| `actual.install.channel` | How the running `actual` was installed, judged from where its binary is: `homebrew`, `npm`, `bun`, `pnpm` or `other` (such as a downloaded release or a build from source), the words `actual version --json` prints. The binary's path isn't sent | anonymous |
| `actual.adr.ref` | The ADR: its group id from its rule files' header, or its one file's `adr_id` when they name no group | first-party identity-linked |
| `actual.adr.ids` | The `adr_id` of each of the ADR's rule files with at least one rule in the brief that added it; on an event from a gate, with at least one rule the gate judged, or for a breach blocked on; on an override event, with at least one rule the override named | first-party identity-linked |
| `actual.detection.method` | How the ADR was detected: `context` when a brief added it to an agent's context, or the gate that judged its rules, `planning` for `plan-check` and `implementation` for `impl-check` | anonymous |
| `actual.adr.verdict` | The strongest verdict a gate's check gave any of the ADR's rules, strongest first: `conflicting`, `requires_decision`, `followed` (the change falls within the rule's domain and meets it) or `not_applicable`. Only the word is sent; the line a `followed` verdict quotes stays on your machine | anonymous |
| `actual.gate.outcome` | What the evaluation came to: `breached` when a gate blocked on the ADR's rules, `overridden` when a human, or the agent itself, overrode them | anonymous |
| `actual.gate.type` | The gate that blocked on the rules: `planning` for `plan-check`, `implementation` for `impl-check` | anonymous |
| `actual.gate.denied_types` | Which gates, `planning` and `implementation`, had denied any of the overridden rules at any point in the session, and an empty list when none had: overridden before any denial | anonymous |
| `actual.override.blocking_types` | Which gates, `planning` and `implementation`, were blocking any of the overridden rules when they were overridden (the gate's latest check in the session denied it), and an empty list when none was: overridden before any denial, or after a later check stopped denying it | anonymous |
| `actual.override.source` | How the override was issued: `terminal` when a human ran `actual check-override`, `session_prompt` when they typed the override command in the session, `session_dialog` when they chose it in the plugin's dialog, `agent` when the agent overrode the rule itself | anonymous |
| `actual.override.reason` | Why the rule was overridden, as a code: `misread`, `not-here`, `adr-wrong`, `adr-outdated` or `accepted`, `other` for an agent's override or when the typed reason names no code, and empty when none was given | anonymous |
| `actual.override.reason_text` | Includes agent-written override reasons and reasons you type under `other`. Text you add after a predefined code stays local. The CLI sends reason text only through Actual’s authenticated telemetry when you’re signed in with telemetry enabled. It never sends the text to PostHog. Before sending, the CLI replaces suspected secrets and email addresses with `[redacted]`, replaces your home directory with `~`, and limits the result to 280 characters. Your organization’s owners, admins and Actual staff supporting your organization can read the text. | first-party identity-linked: customer free text |
| `actual.session.end_reason` | The coarse reason Claude Code ended the session: `clear`, `resume`, `logout`, `prompt_input_exit` or `other` | anonymous |
| `actual.session.last_check_blocked` | Whether the last completed hook check blocked; `false` when none completed | anonymous |
| `actual.usage.source` | Where a signed-in end's token totals came from: `session_totals` for Claude Code's last `cost-state` line, `messages` for the sum of assistant messages, `responses` for the sum of a Codex rollout's per-response usage. Sent only in a request that carries your sign-in's token, and only when the transcript gave totals | first-party identity-linked |
| `actual.usage.models` | The models the session used, each once, sorted by name, as Claude Code or Codex recorded them (a cloud provider's model id or deployment name included). Sent only in a signed-in request | first-party identity-linked |
| `actual.usage.input_tokens` | Each model's input tokens, in the order of `actual.usage.models`. A count past the largest signed 64-bit integer is sent as that integer. Sent only in a signed-in request | first-party identity-linked |
| `actual.usage.output_tokens` | Each model's output tokens, in the same order. Sent only in a signed-in request | first-party identity-linked |
| `actual.usage.cache_read_tokens` | Each model's tokens read from the prompt cache, in the same order. Sent only in a signed-in request | first-party identity-linked |
| `actual.usage.cache_write_tokens` | Each model's tokens written to the prompt cache, in the same order. Sent only in a signed-in request | first-party identity-linked |
| `actual.action.type` | The check: `plan-check` or `impl-check` | anonymous |
| `actual.action.mode` | How the check ran: `hook` when Claude Code ran it as a hook, `direct` when someone ran the command | anonymous |
| `actual.action.outcome` | What the check came to, as its plan-governance `check_completed` event records it: `allow`, `warn` or `block` | anonymous |
| `actual.action.warn_reasons` | What made a `warn` one, and an empty list for `allow` and `block`: `round_limit` when a hook let a round through because every rule it blocked on had been denied more times than `--max-rounds` allows, `requires_decision` when a run outside a hook judged a rule as needing a decision, `partial_coverage` when the judge saw only some of the rules that apply, and `active_override` when a hook round passed while the session carries an override. A round the round limit let through names only `round_limit`, even when the judge saw only some of the rules or the session carries an override. Any other check that warns for more than one of these names each | anonymous |
| `actual.action.duration_ms` | How long the check took, in milliseconds | anonymous |
| `actual.adr.check.files` | How many decision files an `adr check` run checked, unreadable ones included | anonymous |
| `actual.adr.check.failed_files` | How many of them failed the save rules | anonymous |
| `actual.adr.check.duplicates` | How many likely duplicates it listed, between two files or between a file and a decision in Actual AI | anonymous |
| `actual.adr.review.action` | The review command that ran: `accept`, `reject`, `publish`, `unpublish`, `delete`, `restore` or `update` | anonymous |
| `actual.adr.review.pathway` | Where the review command ran: `local` signed out, on the decision files under `docs/adr/`, or `cloud` signed in, on Actual AI's decisions | anonymous |
| `actual.adr.review.prior_status` | The state the decision was in before the run, as `actual adr list` names it: `active`, `draft`, `suggested`, `updated` or `archived`, or `other` for a file under `docs/adr/` whose status none of these covers, such as `superseded`. Empty when the run stopped before it found a decision | anonymous |
| `actual.adr.decision_id` | The id of the decision a signed-in review command acted on or a signed-in `adr create` saved, the one `actual adr list` prints, empty when the run stopped before it found or saved one, and always empty from a signed-out run. Sent only in a request that carries your sign-in's token, and left out of every request without it | first-party identity-linked |
| `actual.adr.review.grouped` | Whether the decision is AI-grouped, so the change went through its group's route | anonymous |
| `actual.adr.review.group_rows` | For an AI-grouped decision, how many rows its group action covers, and `0` otherwise | anonymous |
| `actual.adr.create.target` | Where the decision went: `local` for `adr create` (or `adr new`) signed out, which writes its file under `docs/adr/`, or `cloud` signed in, which saves it to Actual AI | anonymous |
| `actual.adr.create.source` | `file` for `adr create --file`, `flags` otherwise | anonymous |
| `actual.adr.create.status` | `accepted` or `draft`: the status the decision was written or saved with, or the one the run asked for when it stopped first. A signed-in `create` that can't set the scope or publish is saved as a draft | anonymous |
| `actual.adr.create.policies` | How many policies the decision has, `0` when the run stopped before it read them | anonymous |
| `actual.adr.create.partial` | Whether a signed-in `create` saved the decision but couldn't set its scope or publish it. Always `false` signed out | anonymous |
| `actual.adr.survey.files` | How many files an `adr discover` run listed under `docs/adr/` and `.actual/rules/`, ignored and unreadable ones included | anonymous |
| `actual.adr.survey.to_normalize` | How many of them `adr normalize` would convert, for the first time or again | anonymous |
| `actual.adr.survey.to_reindex` | How many have a rule file that is missing or older than the doc, which `adr normalize` writes again | anonymous |
| `actual.adr.survey.to_review` | How many look like a decision the repository already has, to check before converting | anonymous |
| `actual.adr.survey.to_push` | How many are decisions Actual AI's sync wrote and that were edited since, to save to Actual AI or revert | anonymous |
| `actual.adr.survey.compared` | Whether the run compared the synced decisions with the ones Actual AI keeps. It doesn't when no doc is synced, with `--no-cloud`, signed out, or when Actual AI's decisions couldn't be read | anonymous |
| `actual.adr.normalize.files` | How many files an `adr normalize` run reported on | anonymous |
| `actual.adr.normalize.converted` | How many docs it converted, or with `--dry-run` would have converted | anonymous |
| `actual.adr.normalize.reindexed` | How many rule files it wrote again, or with `--dry-run` would have written | anonymous |
| `actual.adr.normalize.needs_input` | How many docs it left with questions for a person to answer | anonymous |
| `actual.adr.normalize.skipped` | How many files it left alone, such as one Actual AI's sync owns | anonymous |
| `actual.adr.normalize.unchanged` | How many were already up to date | anonymous |
| `actual.adr.normalize.dry_run` | Whether the run had `--dry-run`, so it wrote nothing | anonymous |
| `actual.adr.normalize.push` | Whether the run had `--push`, which saves each decision it writes to Actual AI | anonymous |
| `actual.adr.normalize.pushed` | How many decisions `--push` saved to Actual AI | anonymous |
| `actual.adr.normalize.push_failed` | How many decisions it wrote here that `--push` couldn't save to Actual AI | anonymous |
| `actual.adr.command.outcome` | How the run ended. For `adr check`: `passed`, `failed` when a file failed the save rules, or `error` when the check couldn't run. For a review command: `succeeded`, `refused` when the CLI's check of the decision's state, or of the edit `update` asks for, turns the change down before anything is sent, `not_signed_in`, or `failed` for any other error. For `adr create` (and `adr new`): `succeeded`, `invalid` when the decision fails the save rules, `duplicate` when `create` finds it likely already exists, in Actual AI signed in or under `docs/adr/` when it writes there, `not_signed_in`, or `failed` for any other error. For `adr discover`: `succeeded`, or `failed` when it couldn't run. For `adr normalize`: `succeeded`, `not_saved` when `--push` left decisions written here but not saved to Actual AI, or `failed` for any other error | anonymous |
| `actual.adr.command.exit_code` | The exit code the run ended with, `0` on success | anonymous |
| `actual.adr.command.stdin_is_terminal` | Whether standard input was a terminal, which tells a person at the keyboard from a coding agent, script or CI job | anonymous |
| `actual.adr.command.duration_ms` | How long the run took, in milliseconds | anonymous |
| `actual.turn.index` | Which turn of the session the agent's report answers, counted from the session's first prompt | anonymous |
| `actual.report.check_action_id` | The `actual.action.id` of the `impl-check` run that asked the question, so a report can be read beside that run's verdict | anonymous |
| `actual.report.evidence` | Whether the claim checked out on your machine: `verified` or `unverified`. `verified` means the ADR was one the question listed and the line is one the turn added or changed, or within three lines of one in the same hunk, or a line of the plan judged that turn. It does not check that the ADR relates to the line | anonymous |
| `actual.report.evidence_reason` | Why a claim is unverified, and empty when it is verified: `adr_not_in_session` (the ADR wasn't one the question listed), `file_not_changed` (the file has no change this turn, or no plan was judged this turn) or `line_not_in_diff` (the line isn't one the turn added or changed or within three lines of one in the same hunk, or isn't a line of the plan) | anonymous |
| `actual.report.anchor` | What the claim's line is a line of: `diff` or `plan` | anonymous |
| `actual.report.file_path` | The repository-relative path of the file a verified `diff` claim names, sent only in a request that carries your sign-in's token. An unverified claim sends no path. The line itself, its text and anything the agent wrote are never sent | first-party identity-linked |
| `actual.filter.selector` | Which selection the event describes: `context` for the brief, `planning` for `plan-check`'s, `implementation` for `impl-check`'s, the same words `actual.detection.method` uses | anonymous |
| `actual.filter.min_score` | The score floor the selection applied, `0` for none | anonymous |
| `actual.filter.index_size` | How many rule files the scope index holds, retired ones included. Every file lands in exactly one of the counts below, so they add up to this | anonymous |
| `actual.filter.dropped.inactive` | Rule files left out for a retired status (draft, deferred, archived and the like), or that no longer read or parse when the selection went to use them | anonymous |
| `actual.filter.dropped.excluded_path` | Rule files whose own scope excludes every path the plan, diff or read names, or whose root holds none of them, and, for a diff, rule files that declare paths none of the diff's changed files match. A file a plan's languages leave out counts under `excluded_language` instead | anonymous |
| `actual.filter.dropped.excluded_language` | Rule files that declare languages a plan doesn't touch, by the plan's `Languages:` line and the paths it names | anonymous |
| `actual.filter.dropped.no_match` | Rule files that matched nothing in the plan, diff or path. For the brief this includes files that matched on fewer than two words when the path alone matched nothing | anonymous |
| `actual.filter.dropped.below_floor` | Rule files that matched but scored under `actual.filter.min_score` | anonymous |
| `actual.filter.dropped.capped` | Rule files cut by the candidate cap or the selection's limit | anonymous |
| `actual.filter.dropped.unrelated` | Rule files stage 2's rank judged unrelated. `0` when no rank ran: the first pass found no more rules than the limit keeps, the rank failed or missed its deadline, or `--no-rank` was given | anonymous |
| `actual.filter.dropped.session` | Gates only: rule files whose every rule was already cleared or overridden in this session | anonymous |
| `actual.filter.dropped.window` | Gates only: rule files with a rule still to judge, none of them inside the rules the judge sees in one round (`--max-rules`: 40 for `plan-check` and 60 for `impl-check` by default) | anonymous |
| `actual.filter.dropped.brief_cap` | Brief only: rule files cut by the brief's decision limit, by what the agent was already briefed on, or by the brief's size budget | anonymous |
| `actual.filter.kept_count` | Rule files that reached the agent, or whose rules reached the judge | anonymous |
| `actual.filter.kept_refs` | The ADRs of the kept rule files, each once, best first, named as `actual.adr.ref` names them. A kept file without a v2 header has no reference and isn't listed, so this can be shorter than `actual.filter.kept_count` | first-party identity-linked |
| `actual.filter.kept_scores` | Each listed ADR's best selection score, in the same order | anonymous |
| `actual.gate.mechanism` | How the gate blocked: `plan_deny` when `plan-check` blocked a plan, by denying leaving plan mode in Claude Code or by blocking the `Stop` of a Plan-mode turn in Codex, `stop_block` when `impl-check` kept the agent from stopping | anonymous |
| `actual.gate.resolution` | How the ADR's block ended: `fixed`, `overridden`, `not_rechecked`, `round_limit` or `still_open`, as described above | anonymous |
| `actual.gate.rounds` | The gate's judged checks from the one that opened the block to the one that ended it, both included | anonymous |
| `actual.gate.denials` | How many times the gate denied the ADR's rules while the block was open | anonymous |
| `actual.gate.block_action_id` | The `actual.action.id` of the check that opened the block, which joins the event to that check's other events (including its `breached` event, when the block was the ADR's first at that gate in the session) and, when that check asked the end-of-turn question, to a report's `actual.report.check_action_id` | anonymous |

The ADR references name ADRs Actual generated for your repository, so Actual
can map them back to that repository and its organization. Each event also
names the CLI, its version, the deployment environment (`production` for
release builds) and the surface (`coding-agent`), all four describing the
`actual` that sends it. It records when it happened
(when the ADR entered context, when the gate's judge answered, when the
override was recorded, when a check started or completed, when a selection was made, when a block ended, when the session ended, or when an `actual adr` run finished), and, when the
environment carries a W3C `TRACEPARENT`, copies its trace id, span id and flags.
`actual.plugin.version`, `actual.agent.host` and `actual.install.channel`
describe the run that recorded the event, which can be an earlier run than the
one that sends it.
**Apart from the `actual.override.reason_text` of an `other` override, the
`actual.report.file_path` of a verified, signed-in report and the Actual user id in the web app's records, no event carries rule text,
plan or diff text, override reasons, decision titles, context, policies or
scope globs, rejection reasons, file paths, raw account identifiers, identity
hashes or installation id.**

`actual.override.reason_text` carries the agent's explanation or whatever the human typed under "Other"
in the override dialog, as a typed `/actual:override` reason whose first
word is no code, or as a `check-override --reason` with no `--reason-code`, so
it can hold anything they wrote, file paths included. The CLI strips it
before sending: a token with a well-known prefix (Actual, GitHub, Anthropic,
OpenAI, Slack, GitLab, AWS, Google), a JSON Web Token, the value after
`Bearer` or `Basic` when it looks like a credential (it holds a digit, `=` or
`.`, or a capital letter after its first character), the value after `=` or
`:` following a key, quoted or not, whose name ends in `password`, `passwd`,
`pwd`, `secret`, `token`, `api_key`, `access_key`, `private_key`, `secret_key`
(with `_`, `-` or nothing between the words), `credential`, `credentials` or
`auth`, credentials in a URL, with or without a user name, a PEM private key, 32 or more hex
digits, 32 or more base64 characters that mix digits with upper and lower
case, and an email address each become `[redacted]`, and a home directory
(`/home/<name>`, `/Users/<name>` or `C:\Users\<name>`) becomes `~`. The stripped text is then cut to 280
characters. Stripping matches patterns, so it can miss a secret in an unusual
shape; don't type one. A run that isn't signed in to Actual, a request whose
token Actual refuses, and any other endpoint send the code without the text, so
the text reaches Actual only with your organization attached. Actual shows it
to your organization's owners, admins and Actual staff supporting your organization. Text typed with `misread`, `not-here`, `adr-wrong`, `adr-outdated` or
`accepted` is never sent, and the plan-governance analytics event carries no
reason text or hash for any code.

None of these runs contacts the endpoint itself. Each writes its events to a
local spool (`~/.actualai/actual/otlp-logs-spool.jsonl`, readable only by the
owner, bounded like the scope spool) and starts the same detached uploader,
which sends them in batches for up to five seconds in all, retries included. A
batch still being sent when the time runs out is dropped, and the batches it
hasn't reached stay in the spool for its next run. When the endpoint is at
the address `actual advisor` uses, each spooled event also keeps a hash of
the sign-in it was recorded under, which is never sent, and the uploader
reads your sign-in from
`~/.actualai/actual/credentials.yaml` when it sends, renewing it first when it's
within a minute of expiring, as `actual advisor` does, or, with `ACTUAL_TOKEN`
set, uses that token, which it never renews. Turning telemetry off
stops these events before anything is built: an opted-out run reads no ids or
sign-in and writes no spool. Building and sending them reads no installation id
either. Only the plan-governance events a run also builds need it, so a
`plan-check`, `impl-check` or `check-override` run reads it, and creates
`telemetry-id` when it's missing and the telemetry notice has been shown, while a `rules brief --claude-hook` run and
an `actual adr` run never do. What Actual does with the events its API receives, signed in or out, is
covered next. Whoever operates any other endpoint you set decides how long it
keeps them.

#### Signed-in events sent to Actual's API

The events in a signed-in request to Actual's API are first-party,
identity-linked data:

- **Who can attribute them:** Actual, as the first party, via its authorized
  backend systems and personnel. They don't go to PostHog or any other
  third-party analytics service.
- **Purpose:** to tie these events to an organization so Actual can measure and
  improve the CLI's ADR guidance and checks for each customer. The token
  totals on a session end let Actual set that guidance against what the
  session spent, per model.
- **Retention & deletion:** they're kept for as long as needed to provide
  product analytics for the organization, and are deleted
  when the organization is deleted or on a verified deletion request for it.

#### Signed-out events sent to Actual's API

A request to Actual's API without your sign-in names no account or
organization, and Actual records its events as signed out. That happens when
you recorded them while signed out or under another sign-in, when you've
signed out by the time they're sent or your sign-in has expired and can't be
renewed, when Actual refused the token, and when the endpoint isn't at the
address `actual advisor` uses, as when the config file's `api_url` or
`ACTUAL_API_URL` names another one. The events still carry the fields in the
table above, with the classes given there, except `actual.override.reason_text`,
`actual.adr.decision_id`, `actual.report.file_path` and the six
`actual.usage.*` attributes, which a request without your sign-in never
carries:

- **Who can attribute them:** Actual, as the first party, via its authorized
  backend systems and personnel. The ADR references lead to the repository the
  ADRs were generated for and to its organization, and a session that also sent
  a signed-in request links its signed-out events to that request's
  organization. They don't go to PostHog or any other third-party analytics
  service.
- **Purpose:** to measure and improve the CLI's ADR guidance and checks across
  everyone who uses it.
- **Retention & deletion:** they're kept for as long as needed for that purpose.
  They aren't stored with an account or organization, so a deletion request
  can't remove them.

### Project metadata (sent to the Actual API)

When fetching ADRs, the CLI sends a match request containing:

| Field | Description |
|-------|-------------|
| `path` | Relative path of each detected project (e.g. `"."`, `"packages/api"`) |
| `name` | The package name in the project's `package.json`, `Cargo.toml` or `pyproject.toml`, or the last segment of the module path in its `go.mod`, not counting a major-version suffix such as `/v2`. The directory name is the fallback when none of those gives one |
| `languages` | Detected programming languages (e.g. `["typescript", "python"]`) |
| `frameworks` | Detected frameworks with categories (e.g. `[{"name": "nextjs", "category": "web-framework"}]`) |
| `canonical_ir` | What the CLI's built-in analysis rules found in the project: `ir_hash`, a SHA-256 hash of the full result; `taxonomy_version`; and `facets`, each with a category (`facet_slot`), the ids of the rules that matched (`rule_ids`) and a `confidence` score. The request leaves out the matched values and the files they came from |
| `options` | The ADR filters you've set in the config file, if any: `categories` (from `include_categories`), `exclude_categories`, `include_general` and `max_per_framework`. One per request, where the fields above repeat per project |

This metadata is used to match relevant ADRs to your project. **The request
carries no source code or repository URLs.**

### Advisor questions (sent to the Actual API)

`actual advisor` sends your question to Actual's API exactly as you typed it, so
anything you put in it goes too. The request also carries your sign-in's access
token, the raw id of your organization or of the one you named with `--org`,
and, when the question is scoped to a connected repository, that repository's
raw id. These are the ids themselves, not the hashes telemetry uses.

To find the repository, the CLI can fetch your organization's connected
repositories from the API and compare your `origin` remote with that list on
your machine, so the remote's URL isn't sent. The request goes to
`https://api-service.api.prod.actual.ai` unless `--api-url` or `ACTUAL_API_URL`
names another address. It isn't telemetry, so turning telemetry off doesn't stop
it.

### Repositories and decisions added to Actual AI (sent to the Actual API)

Signed in, `actual login`, `actual adr create` and `actual adr refresh` add the
checkout's repository to your organization in Actual AI when it isn't there
yet and the checkout has a decision under `docs/adr/` or `.actual/rules/` (or
the command creates one), unless `CI` is set. `actual repo add` does the same
when you run it. Adding sends:

| Field | Description |
|-------|-------------|
| `host`, `owner`, `name` | The repository's remote reduced to its host, owner path and name, such as `gitlab.com`, `acme/platform` and `api`. The scheme, any user name, password or token, and the port are dropped first, so the raw remote URL is never sent. A checkout without a remote sends `local` and its directory name |
| `default_branch` | The branch `origin/HEAD` names, else the one checked out |
| `root_commit` | The SHA of the checkout's first commit (`git rev-list --max-parents=0 HEAD`), left out in a shallow clone |
| `automatic` | Whether the add was automatic |

After an add, the CLI uploads the text of each decision file under `docs/adr/`
that Actual AI doesn't have yet, as `actual adr create --all` does; a
refresh does this in the background. Once a day per checkout, outside `CI`, a
repository added without a remote is sent the checkout's remote and first
commit once it has them, and a repository found by its `origin` remote with
no first commit recorded is sent the checkout's. `actual repo link` sends the
checkout's first commit for a repository that has none. To find a checkout's
repository, the CLI compares its remotes, `.actual/repo.json` and first commit
with your organization's repository list on your machine.

These requests aren't telemetry, so turning telemetry off doesn't stop them.
`actual repo show`, `add` and `link` send no telemetry event: they read and
write which repository a checkout uses, which isn't a decision, a check or a
session, and the add they make is recorded in Actual AI itself.

### Bug reports (sent to the Actual API only with `--send`)

`actual report-bug` reports a bug in actual to Actual, usually run by your
coding agent through the plugin's `report-bug` skill. Without `--send` it sends
no report: it prints the report and an id made from it. Its only request is the
sign-in check every command makes when `ACTUAL_TOKEN` is set and its identity
isn't cached. `actual report-bug ... --send <id>` sends that report, and only
when the report built from the same arguments, in the same place, still has
that id, so what is sent is what you were shown. Signed out, it sends nothing.

A report holds:

| Field | What it is | Class |
|-------|------------|-------|
| `text` | The summary, as given with `--summary`, cut to 4,000 characters | customer free text |
| `context.error` | The error, as given with `--error`, cut to 2,000 characters | customer free text |
| `context.command` | The `actual` subcommand and the names of the flags it was given, such as `plan-check --plan-file --json`; never a flag's value, a path or other words | anonymous |
| `context.rule_ids` | The rules given with `--rule`, as `<doc-slug>::<rule-id>`; never their text | anonymous |
| `context.exit_code` | As given with `--exit-code` | anonymous |
| `context.cli_version`, `context.os`, `context.agent` | This CLI's version, `linux`, `macos`, `windows` or `other`, and the coding agent it runs under (`claude-code`, `codex`, `cursor` or `other`, read from the markers each one sets) | anonymous |
| `organization_id` | Your signed-in organization's raw id | first-party identity-linked |
| `client_report_id` | The report's id, made from everything above | anonymous |

The summary and the error are stripped before they're shown or sent, as
`actual.override.reason_text` is (see above): a secret becomes `[redacted]`,
an email address becomes `[redacted]` and a home directory becomes `~`.
Stripping matches patterns, so it can miss something in an unusual shape; read
the report before you send it. The command reads no file, so nothing from
your repository goes unless it's in the summary or error you wrote.

The request carries your sign-in's access token and goes to
`https://api-service.api.prod.actual.ai` unless `ACTUAL_API_URL` names another
address. Actual's API records the report as one response to a PostHog survey,
under your account's analytics id (a random id Actual can delete to sever the
report from you), never your user id, email or IP address, together with which
sign-in sent it, the CLI's user agent (`actual-cli/<version>`) and a request id. It isn't stored in Actual's API. A
notification goes to an internal Slack channel at Actual with the report's
organization, CLI version, agent, OS, command, rules, exit code and id, and a
link to it; never the summary or error.
Sending the same report again records it once. To have a report deleted,
contact Actual with its report id.

It isn't telemetry, so `telemetry.enabled false` doesn't change it: nothing is
sent without `--send`. The command sends no telemetry event of its own.

### LLM tailoring (sent to your configured AI provider)

During the tailoring step of `actual adr-bot`, the CLI sends prompts through a
runner: the one you set with `--runner` or the `runner` config key, or else one
it detects on your machine. `anthropic-api` and `openai-api` post them to that
provider's API. `claude-cli`, `codex-cli` and `cursor-cli` hand them to the
`claude`, `codex` or `cursor-agent` tool on your machine, which sends them
according to its own settings. `codex-cli` has one exception: if `codex` exits
normally with no answer and an error that reads like a model problem, such as
`model not found` or `does not exist`, and an OpenAI API key is set
(`OPENAI_API_KEY` or the `openai_api_key` config key), the CLI retries through
`openai-api`, asking you again first unless you passed `--force`. That runner
posts the prompts straight to OpenAI's API under that key, whatever `codex` is
set to use. None of this passes through Actual's servers.
Refer to your AI provider's privacy policy for how they handle this data:

- [Anthropic Usage Policy](https://www.anthropic.com/policies)
- [OpenAI Privacy Policy](https://openai.com/policies/privacy-policy)
- [Cursor Privacy Policy](https://cursor.com/privacy)

Each prompt holds:

- The ADRs being tailored.
- The detected project: its path, name, languages with their line counts,
  frameworks, package manager and dependency counts.
- The text of the repository's existing output files (`CLAUDE.md`, `AGENTS.md`
  or `.cursor/rules/actual-policies.mdc`, whichever you're generating), with no
  length limit.
- A file tree of up to 200 file and directory names.
- The contents of key files: manifests such as `package.json` and `Cargo.toml`
  and config files such as `tsconfig.json` and `vite.config.ts` in the
  repository root, plus up to five entrypoints such as `main.rs` or `index.ts`
  from anywhere in it. Each file is cut at 200 lines, and together they're
  capped at 32 KB.

Key files go as they are, so a manifest's `repository` field or a `go.mod`
module path tells the provider where your repository lives. The tree and the key
files leave out `.env`, `.npmrc`, `.netrc`, private keys and any file with
`credential` or `secret` in its name. That check reads file names only, so a
secret inside a file the CLI does send goes with it.

Those limits describe what the CLI puts in a prompt, and an agent can read past
them. `claude-cli` gives the model file tools including Read, Glob and Grep for
up to 10 turns, or the `max_turns` you set in the config. `codex-cli` and
`cursor-cli` run as agents in your repository, and the prompt lets all three
read files it left out. Whatever they read goes to their provider.
`anthropic-api` and `openai-api` have no such tools, so their provider gets the
prompt alone.

`actual adr-bot --no-tailor` skips this step, and no prompt is sent.

### Plan and diff checks (sent to your configured AI provider)

`actual plan-check` and `actual impl-check` ask your AI provider whether a plan
or a diff follows the rules that apply to it, and `actual rules select` can ask
it to rank rules against a plan. They use the same runners as tailoring, so
their prompts reach the provider the same way and don't pass through Actual's
servers. Only tailoring makes the `codex-cli` retry. Claude Code runs both
checks through their `--claude-hook` paths, so with those hooks installed this
text goes out as you work, without anyone typing a command.

| Command | What the prompt holds |
|---------|-----------------------|
| `plan-check` | The plan's full text, and each judged rule's document slug, id, level and statement |
| `impl-check` | The diff's text, including the whole of any new file git doesn't ignore, and the same rule fields. Rules whose declared paths match a changed file see only the part of the diff for the files they govern (see below); every other rule sees the whole diff. A diff over 160 KiB is sent in parts of up to 160 KiB, whole files kept together, each part in its own prompts (see below). A file whose own changes are over 160 KiB is left out, and so are the largest files of a diff past the most one check judges (4 parts with the default 60 rules, fewer with a larger `--max-rules`, more with a smaller one, and never more than 1 MiB): no prompt holds their content, and their paths appear only in the report and the hook's notice |
| `rules select` | The plan, the paths it names or `--file` adds, and each candidate rule's title (its slug when it has none), scope and up to four path patterns. Sent only when the first pass finds more rules than `--limit` keeps |

`claude-cli` runs these calls with no tools, and the API runners have no file
tools. `codex-cli` and `cursor-cli` still run as agents in your repository,
`codex-cli` in Codex's read-only sandbox, which stops it changing files but not
reading them. These prompts don't ask them to open other files, but the CLI
doesn't stop them, and anything they read goes to their provider.

A `plan-check` or `impl-check` can make that `rules select` call first, with
the diff standing in for the plan on `impl-check`, whether you run it yourself
or a hook does. That rank prompt holds the whole plan, or at most 160 KiB of
the diff (see below), and the candidate rules' titles, scopes and path patterns. `--no-rank` skips
it (the plugin passes it when `ACTUAL_GATE_RANK=off`), and so does
`rules select --by-adr`. A check with more than 10 rules to judge sends the
plan or diff in several prompts at once, each with up to 10 of the rules, and
sends a prompt once more on the same runner when its answer fails or takes
longer than 75 seconds. For a plan, every one holds the same plan. For a diff,
the rules whose declared paths match a changed file are grouped by the files
they govern (at most six groups), and a group's prompts hold only the diff
sections of those files; the rules that name no file are judged against the
whole diff. When the diff a prompt would hold is over 160 KiB, it is cut into
parts of up to 160 KiB of whole files, and each part goes in its own prompts
with the same rules, told which files the other parts change; one check then
sends up to 640 KiB of the diff with the default 60 rules (up to 1 MiB with a
smaller `--max-rules`), each part once per 10 rules. A rank prompt holds at
most 160 KiB of the diff, its largest files left out, and names only the files
it holds. No file is sent that a whole-diff prompt would not have sent. The
claude-cli, codex-cli and cursor-cli runners get each prompt on stdin, so it
doesn't show in the process list.
`rules eval --rank` can make it for each case in the file you give it. No prompt
goes out when no rule applies or no runner is available. Turning telemetry off
doesn't stop any of these calls.

When the CLI starts `claude` inside a Claude Code session on Linux (from a hook
such as `plan-check`, `impl-check` or `rules select`, or from any command run in
the session, such as `actual status` or `actual sync`) without
`CLAUDE_CODE_OAUTH_TOKEN` (Claude Code withholds a
`claude setup-token` sign-in from its hooks), the CLI reads that one variable
from the environment of the Claude Code process named in `CLAUDE_PID`,
and only when that process started the CLI. It passes the token to the `claude`
it starts and nowhere else: it doesn't store, log or send it.
It reads nothing when `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` is on, or in GitHub
Actions unless that variable turns it off, as Claude Code decides it.

From `impl-check`'s `UserPromptSubmit` turn start, the first prompt of a session
that is 20 characters or more also goes to your AI provider, once, to rank the
session's rules against it. That prompt holds the first 4,000 characters of what
you typed and the candidate rules' titles, scopes and path patterns, the same
fields as a rank prompt above. It runs in a detached process, with the prompt on
its stdin, so the prompt is never on a command line or in a file. Only rule
slugs and their scores 0 to 9 are kept, in `~/.actualai/actual/task-ranks/`,
beside your other session state. `ACTUAL_PROMPT_RANK=off` stops the call. No
prompt goes out when no rule applies, the rule set is small, or no runner is
available.

`actual check-override` keeps the reason you give, and its code, in two files on your machine:
the session's record under `~/.actualai/actual/plan-check-sessions/` and
`~/.actualai/actual/plan-check-overrides.log`. The reason stays out of every
prompt above, but it does come back to the agent. Later `--claude-hook` rounds
in that session that reach a verdict repeat it, word for word, in what they
return to Claude Code: a round that blocks puts it in the denial the agent
reads, and a round that lets the plan or diff through shows it as a notice. From
there it can reach the provider running the agent.

An override the agent makes itself is kept in the same two files, with the
agent's reason, its permission mode and the files it covers. The hook reads it
from the agent's last message. The mode and files stay local. PostHog gets
only the reason's length. Signed-in telemetry can send the redacted explanation
to Actual as `actual.override.reason_text`.

`actual strict` sends no event, like the `actual config` commands: it changes
one file on this computer.

### Local enforcement log (stays on your machine)

`plan-check` and `impl-check` add one line to `enforcement.jsonl` in the user config directory (by default `~/.actualai/actual/`) for each round that reaches a verdict, whether a Claude Code or Codex hook ran the check or you ran the command. A round that reaches no verdict, because nothing applied, no runner was available or the judge call failed, adds nothing. `actual stats` reads this file, along with `plan-check-overrides.log`, to show how enforcement went on your machine. The CLI never uploads it and no telemetry event reads it.

| Field | Contents |
|-------|----------|
| `v` | The line format's version, `1` |
| `at` | When the round was recorded, in UTC |
| `gate` | `plan` or `impl` |
| `mode` | `hook` for a round an agent hook ran, `direct` for one you ran |
| `session_id`, `round` | The agent session's id and that gate's round count in the session, on hook rounds inside a session only. A call with every applicable rule already cleared or overridden has the id and no round |
| `rules_dir` | The absolute path of the rules directory the check read |
| `decision` | `allow`, `warn` or `block` |
| `adrs` | Each ADR the round judged, by its rule file's document slug, with the strongest verdict any of its rules got: `followed`, `not_applicable`, `conflicting` or `requires_decision`. Empty on a hook call whose applicable rules were all already cleared or overridden in the session |

The log holds no plan, diff, rule text or judge's reasoning, and no override reason. It and its lock file, `enforcement.lock`, are readable only by you (`0600`). It keeps at most 90 days and 10 MB of rounds: when a new line would pass either limit, the oldest lines are dropped until about 89 days and 9 MB remain.

The telemetry setting doesn't change it. The log is written with telemetry off and in a build without telemetry. Set `ACTUAL_ENFORCEMENT_LOG=off` (in any case) in the environment the checks run in to stop new lines. The lines already written stay until you delete the file, and `actual stats` says the log is off.

### Normalize's kept model answers (stay on your machine)

When `actual adr normalize --dry-run` asks a model for the policies of a decision written as prose, it keeps the answer (the decision's title, status, context, policies and scope as the model read them) in `normalize-extractions/` in the user config directory (by default `~/.actualai/actual/`), readable only by you (`0600`), in a file named by a hash of the doc's path and text. The run that writes uses that answer, so it writes what the dry run showed, and then deletes the file; an edit to the doc asks the model again. A dry run that's never followed by a run that writes leaves its files there. The CLI never uploads them and no telemetry event reads them.

### Sign-in commands and the ACTUAL_TOKEN identity cache (stays on your machine)

`actual login`, `actual logout`, `actual whoami` and `actual auth create-token`
send no telemetry event, signed in or out, and neither does the identity check
`ACTUAL_TOKEN` makes: they only change or report which account the CLI acts
as, and an event about that would carry the account itself and nothing about
how the CLI's ADR guidance works.

With `ACTUAL_TOKEN` set, the answer to "who does this token belong to" (the
token's id and name, your organization and member ids, your email when
Actual has one, the token's scopes and expiry, and when it was last checked or
refused) is kept in `~/.actualai/actual/token-identity.yaml`, readable only by
you (`0600`). It's keyed by a SHA-256 hash of the token, holds nothing from the
token itself, holds only the current token's entry, and is removed by
`actual logout`. It's never uploaded.

### Update check (sent to the npm registry)

At most once a day, after a command run at a terminal, the CLI asks the npm
registry for the latest published version of `@actualai/actual`. It is one
HTTPS `GET` of `https://registry.npmjs.org/-/package/@actualai/actual/dist-tags`
with a `User-Agent: actual-cli/<version>` header, made by a background process
so the command never waits for it. It carries no account, repository, file or
telemetry data; like any web request, it shows npm your IP address.
`actual version --check` and `actual self-update` make the same request when
you run them, and so does `actual update --auto` each time a Claude Code or
Codex session starts, except within an hour of a request that got no answer. The answer, the latest version and the oldest supported one, is
kept in `~/.actualai/actual/update-check.yaml`.

A release build also makes that request before a command, waiting at most 1.5
seconds, when the cached answer is more than a week old or says the running
version is no longer supported. While the request keeps failing, it is tried
again at most once an hour. This one runs with update checks turned off, since
it decides whether `actual` may run at all. A run it refuses ends before its
command starts, so it sends none of that command's telemetry. See
[Supported versions](https://docs.actual.ai/install-cli#supported-versions).

`actual plugin update` runs `claude plugin marketplace update` and `claude
plugin update`, or `codex plugin marketplace upgrade`. Those tools then fetch
the plugin's marketplace from where it was added, usually GitHub, under their
own settings; `actual` adds nothing to their requests. For Codex it also keeps
a copy of the installed plugin in `~/.actualai/actual/codex-plugin/` (an old
copy is removed a day after a newer one replaces it) and adds the plugin's
hooks to your Codex hooks file, `~/.codex/hooks.json` (or `$CODEX_HOME`),
after any hooks of your own, which it leaves where they are. Once Codex no
longer has the plugin, or has it turned off, the next run removes those
hooks; the copy stays, unused.

Each plugin update is also checked against the release Actual signed. `actual
plugin update`, and `actual update --auto` when it updates the plugin or
retries a check that couldn't run, download that release's `SHA256SUMS`, its
signature and its archive from `github.com`, which redirects each download to
`release-assets.githubusercontent.com`. The requests carry no account,
repository or file data; like any web request, they show GitHub your IP
address. A release before 3.7.11 carries no signature and makes no request.
The result is kept in `~/.actualai/actual/plugin-verify-claude.json` or
`plugin-verify-codex.json`. When Codex's copy of the plugin doesn't match the
release, `actual` turns the plugin off in Codex by adding `enabled = false`
under `[plugins."actual@actual-ai"]` in `~/.codex/config.toml` (or
`$CODEX_HOME`), leaving the rest of the file as it was.

On a Homebrew, npm, bun or pnpm install, `actual self-update` runs `brew
update` and `brew upgrade`, `npm install -g`, `bun add -g` or `pnpm add -g`,
once you confirm or with `--yes`; to find bun's or pnpm's global install it
first runs `bun pm bin -g`, or `pnpm root -g` and `pnpm bin -g`. Those tools
then contact the servers they're configured to use, under their own settings,
including Homebrew's analytics and the registry credentials npm, bun and pnpm
use; `actual` adds nothing to their requests. On a Mac, after bun upgrades
actual, when bun lists the `@actualai/actual-darwin-<arch>` package's install
script as untrusted, it runs `bun pm -g trust` for that one package, which adds
it to `trustedDependencies` in bun's global `package.json`: that script signs
the binary ad hoc, and bun runs it on later installs of that package.

`actual update --auto` does both without asking: when the plugin's hooks start
a Claude Code or Codex session, when a plugin from an older release runs its
session-start brief or ADR refresh (at most once a day), and once a day after a command you run at a
terminal. When a newer CLI release is out, it upgrades actual as `actual
self-update --yes` does (once a day for each release, an hour after a try that
failed, and at the next session after one that was refused), then updates the
plugin at most once a day. It doesn't run under CI, inside a command `actual`
started, or as root. While it runs, and while `actual plugin update` runs, it
keeps the step it's on (such as `running brew update to upgrade actual to
<version>`) in `~/.actualai/actual/auto-update.status`, so a waiting `actual
plugin update` can show it; the file is removed when the run ends.

None of these commands sends a telemetry event: they change only the CLI's own
files, the coding agents' plugin files, Codex's hooks file and `config.toml`
and, on a Mac, bun's trusted packages as above, never a
repository or its decisions; most of their runs happen where no one is
watching for them to finish; and an upgrade shows in the CLI version that
later events already carry.

`actual plugin notice` sends no telemetry event either, signed in or out. The
plugin runs it at every session start, and it only prints what the
`plugin-verify-claude.json` and `plugin-verify-codex.json` files above record,
noting in the same file that the agent was told, so it has nothing of its own
to report, and an event from it would only count session starts.

`ACTUAL_NO_UPDATE_CHECK=1`, or `update_check.enabled: false` in the config
file, stops the daily and on-demand requests and `actual update --auto`, but
not the supported-version check before a command, nor the plugin check that
`actual plugin update` makes when you run it. See [the update notice](https://docs.actual.ai/install-cli#the-update-notice).

## Where data is sent

| Destination | Data | Protocol |
|-------------|------|----------|
| `api-service.api.prod.actual.ai` | Telemetry counters, project metadata, `actual advisor` questions, `actual report-bug --send` reports, `actual auth create-token` requests (your sign-in's access token, plus the new token's name and scopes), with `ACTUAL_TOKEN` set the token itself on each signed-in request and, at most once a day per token (more often only after a failure, or when you run `actual whoami --check`), a request asking who the token belongs to that holds nothing else, plan-governance events, ADR, check and session-end events from release builds unless you set another OTLP endpoint, and the decision requests the signed-in `actual adr` commands send, including the read of the connected repository's decisions that `actual adr refresh` makes each time the plugin's hooks run it (or, when the hook's time box cuts that read off, makes in the background for up to a minute after) and the path in the repository of each file `actual adr create --all` saves | HTTPS (enforced) |
| PostHog (via the `api-service.api.prod.actual.ai` proxy only) | Plan-governance events and `actual report-bug` reports, forwarded server-side | N/A -- the CLI never contacts PostHog directly |
| `app.actual.ai`, Actual's sign-in server, unless `actual login --api-url`, `actual mint-token --issuer` or `ACTUAL_AUTH_URL` names another address | Sign-in requests, with no repository or project data. `actual login` sends a one-time code and then the access token it gets back, after opening the sign-in page in your browser. `actual logout` sends the token it revokes, and `actual mint-token` sends a signed service-account assertion. Renewing an access token that expires within a minute sends your refresh token, which `actual advisor`, `actual auth create-token` and the telemetry uploader do for you | HTTPS (enforced; plain HTTP only to localhost) |
| `files.pythonhosted.org`, PyPI's file host | A download of the `semgrep-core` scanner: a fixed file for your OS and CPU, requested by `actual adr-bot` when the CLI has no copy of its own, even if you've installed Semgrep yourself, and kept on your machine afterwards. It carries no account or repository data; like any web request, it shows PyPI your IP address. Turning telemetry off doesn't stop it | HTTPS |
| `registry.npmjs.org` | A request for the latest and oldest supported CLI versions: at most once a day in the background, each time you run `actual version --check` or `actual self-update`, each time `actual update --auto` runs (when a coding agent's session starts) unless a request within the last hour got no answer, and in a release build before a command when the cached answer is a week old or says this version is unsupported (at most hourly while it fails, also with update checks off); no account or repository data | HTTPS |
| `github.com` (the actual-releases mirror and the actual-plugin releases, which redirect each download to `release-assets.githubusercontent.com`) | When `actual self-update`, or `actual update --auto`, upgrades a hand-downloaded copy to a newer release: downloads of that release's `SHA256SUMS`, its signature and your platform's archive. When `actual plugin update` or `actual update --auto` checks a plugin update from 3.7.11 on: the same three files of that plugin release. No account or repository data | HTTPS |
| Your AI provider (Anthropic, OpenAI or Cursor) | ADR content + repo context for tailoring, plan or diff text + rule text for `plan-check`, `impl-check` and `rules select`, and, for `actual models`, a request for the model list that holds only your API key | HTTPS for the API runners, including tailoring's `codex-cli` retry through `openai-api`, and for `actual models`; the tool's own connection for `claude`, `codex` and `cursor-agent` |
| The OTLP logs endpoint: `/v1/logs` on `api_url` in release builds, or the one you set | ADR context, use, breach and override events, check events and session-end events, plus your sign-in's access token when the endpoint is at the address `actual advisor` uses and you're signed in | OTLP/HTTP with binary protobuf over HTTPS (enforced; plain HTTP only to localhost) |
| The local file you configure (none by default) | ADR context, use, breach and override events, check events and session-end events, one OTLP/JSON request per line | Local file, readable only by the owner |
| The telemetry debug log, only with `ACTUAL_TELEMETRY_DEBUG=1` | Every telemetry event the CLI queues, sends or holds back, as it goes out, plus your account and organization on signed-in runs; never a token. See "Seeing what telemetry sends" below | Local file, readable only by the owner |

All non-localhost API communication enforces HTTPS. The CLI will reject
non-HTTPS API URLs.

## When you're told about telemetry

The CLI shows this notice once:

> Actual CLI includes free reports about how your ADRs are used and how effective they are on Actual.ai. In order to provide this service, Actual CLI collects and sends telemetry.
>
> To disable reporting about ADR effectiveness, you can run `actual config set telemetry.enabled false` (or set `ACTUAL_NO_TELEMETRY=1`)
>
> Details: https://docs.actual.ai/resources/privacy-and-telemetry

It appears where someone can read it:

- In Claude Code and Codex, the Actual plugin shows it when a session starts.
  Plugin 4.0 and later show it; 3.8.0 and earlier don't, so you see it on your
  first `actual` command in a terminal instead.
- In a terminal, the first `actual` command you run prints it on stderr, before
  its own output. `actual login` and `actual config set telemetry…` don't, so
  you can turn telemetry off before you're told.
- A `claude -p` session, and a terminal command whose output is piped or that
  runs under CI, shows nothing and records nothing. Its telemetry is sent as
  before, and a later session or command that someone watches still shows the
  notice. The plugin can't tell a `codex exec` run from an interactive Codex
  session, so a first `codex exec` run may show the notice and record it as
  shown. Set `ACTUAL_NO_TELEMETRY=1` for runs nobody watches to send nothing.

With telemetry off, the notice isn't shown. When the config directory can't be
written, it isn't shown either, so it doesn't repeat on every command.

`actual login` ends by saying what signing in changes: your usage is linked to
your organization, whose members see summaries and whose owners and admins also
see override reasons you type, and that usage this install sent before may now
be linked to your account: signed-out events that carry its saved install id
can be, while events sent before you were shown the telemetry notice carry no
saved id. When you sign in another way, with `ACTUAL_TOKEN` or to
another organization, the CLI tells you this once, the same way as the notice.

What's shown is recorded in `~/.actualai/actual/telemetry-notice`: the notice's
version and a one-way hash of the organization, member and subject the sign-in
text was shown for, nothing from your sign-in's token. A later version of the
notice, for a change people should hear about, shows once more. Reading your
sign-in for this uses only local files, and for `ACTUAL_TOKEN` only its cached
identity, so it never waits on Actual's API.

The plugin shows the notice through `actual hook session_start`, which reads
only these local files and makes no network request for it, and records it
only once its reply has been written. Showing it sends no telemetry event: it
only tells you about telemetry, and an event about that would say nothing about
how the CLI's ADR guidance works.

## How to opt out of telemetry

One setting turns telemetry off:

```bash
actual config set telemetry.enabled false
```

It writes this to `~/.actualai/actual/config.yaml`:

```yaml
telemetry:
  enabled: false
```

The setting lasts across shells and applies to every run that reads that file,
including the `--claude-hook` paths Claude Code runs for you.

**This one setting stops every telemetry event**: the counters, the
plan-governance events that reach PostHog through Actual's proxy, and the ADR, check and session-end events, whether they go to Actual's API or to an endpoint or file you set. You don't need a second switch for any of them. The one exception is the records Actual's server keeps of what you do in the Actual web app, which no setting stops (see the `actual adr` events above).

Events an earlier run left queued in the local spools stay on your machine,
unsent, while telemetry is off, and the uploader sends them if you turn it back
on. An upload already running when you change the setting finishes.

A run of `actual adr-bot` that's already going when you change the setting
still sends its counters.

The setting covers telemetry, not every network request. The update check has
its own switch (see "Update check" above), and so does the local enforcement
log, which is never sent (see "Local enforcement log" above). The requests that do the work you
asked for still go out, such as `actual adr-bot`'s match request and
`semgrep-core` download, `actual advisor` questions, sign-in, and prompts to your
AI provider.

For CI and one-off runs, set `ACTUAL_NO_TELEMETRY` instead. It has the same
effect on the process it's set for and the commands that process starts, and any
non-empty value works:

```bash
export ACTUAL_NO_TELEMETRY=1
```

If you build from source, `cargo build --release --no-default-features` leaves
telemetry out of the binary.

## Seeing what telemetry sends

Set `ACTUAL_TELEMETRY_DEBUG=1` and each run that records an event prints one line on stderr:

```
telemetry debug: 7f3c2a91 -> ~/.actualai/actual/telemetry-debug/7f3c2a91.jsonl
```

The file holds one JSON line for each stage of each event: `queued` when it enters a spool, then `sent`, `refused` (with the status), `retained` for a later run, or `dropped` when it reached nobody. `event` is the record, batch or request body in the form the endpoint receives, with OTLP in its JSON encoding. A coding-agent hook logs under its session id, so one session's hooks share a file. The Actual plugin's gate hooks show the line in the session; its session-end hook and `/actual:override` log without showing it.

Signed in, a line whose event goes out tied to your account carries `local_only`, naming the account and organization. That field is written only to this file. A request that carried your sign-in's token says `"authorization": "bearer (stored sign-in)"` and never holds the token. Signed out, the log holds the pseudonymous form that goes out.

With telemetry off, the CLI still builds each event in the form your sign-in would send and logs it as `not_sent` with `reason: telemetry_off`. Nothing is spooled or sent, and no telemetry id or session state is written. Without that state, a record that goes out once per session is logged again on every run that would send it: each `rules brief` run logs its ADRs again, each check round its ADR use and breach records, and each repeated session end its record. An off-mode log can therefore hold more records than the same session would send with telemetry on. A config file that won't load sends nothing, and the log says so with `reason: config_unreadable` and no event.

The directory is readable only by you (`0700`, files `0600`). Nothing deletes the logs, so remove `~/.actualai/actual/telemetry-debug/` when you're done.

## Data retention

Telemetry counters are aggregated and carry no account identity. Both
`repo_hash` and `repo_url_hash` are one-way SHA-256 hashes -- the original
repository URL cannot be *recovered* from a hash. They are not peppered, though,
so anyone who already knows a candidate repository URL can recompute its hash and
match its events; they identify a repository to someone who can guess it, not a
person directly.

First-party, identity-linked logged-in data is covered above under "First-party
identity data": the raw-id → hash association and the server-side pepper are
held only by Actual's authorized backend systems, are used solely for product
analytics, and are deleted or de-linked on account deletion or a verified
deletion request. Peppering prevents PostHog from reversing the account/org/repo
identity hashes to raw ids, but the unpeppered repository-derived keys reach
PostHog recomputable, as described above. Opting out of telemetry stops these
events at the source, so no identity hashes are produced at all.

Signed-in OpenTelemetry events sent to Actual's API are covered above under
"Signed-in events sent to Actual's API": they're held only by Actual's
authorized backend systems, are used solely for product analytics, and are
deleted when the organization is deleted or on a verified deletion
request for it. Signed-out ones are covered under "Signed-out events sent to
Actual's API": they aren't stored with an account or organization, so a deletion
request can't remove them. Opting out of telemetry stops both before they're
built.

The records Actual's server keeps of what you do in the web app are covered above with the `actual adr` events: they have no end date, are deleted when the organization is deleted or on a verified deletion request for it, and no telemetry setting stops them.

## Reviewing changes to telemetry identity

Any change that adds, removes, or alters a telemetry field or identifier — or
how identifiers are hashed, peppered, or mapped — must re-check this notice
before it ships. The pull-request template carries the checklist; at minimum:

- Every new or changed field is listed above with an explicit privacy class
  (**anonymous**, **pseudonymous**, or **first-party identity-linked**).
  Pseudonymous means the field carries no account identity, but a stable key
  such as an installation id or a repository hash can link events to each other,
  to a known repository, or, once that installation has sent a logged-in event,
  to an account.
- No field Actual can attribute to an account is described as "anonymous" or as
  carrying "no PII"; hashing alone is never treated as anonymization.
- For any identity-linked field, this notice states who can attribute it, the
  purpose, and the retention/deletion behavior.
- Wording is coordinated with the paired backend (`sprintreview`) change, and
  privacy/product approval is obtained for identity-field or classification
  changes.

## Changes to this policy

Material changes to data collection will be documented in this file and
noted in release changelogs.
