# Local scope resolution

This is the retrieval half of `actual rules select`: an offline, model-free
ranking of every committed rule document against a plan. It records how the
index decides, what it was measured against, and where it is weak.

It is also stage 1 of the two-stage selector. When it retrieves more candidates
than the caller may keep, a runner-backed rank judges the surplus; see
[RULE_SELECTION.md](RULE_SELECTION.md). Everything below is the stage that needs
no model and no network, and that stays the whole answer whenever a runner is
absent.

## The problem

At plan time there is no diff, so file-path matching cannot be the primary
selector. What a repository does have is its committed rule set — and until now
nothing indexed it usefully.

- **The filename topic segment is dead weight.** In the reference corpus all 425
  files under `.actual/rules/` are prefixed `cross-cutting-`, so the segment
  meant to carry topic carries nothing.
- **The status quo is an honour-system scan.** `CLAUDE.md` instructs the agent to
  eyeball filenames, match aspect slugs by judgement, and read at most five.
  Nothing verifies the selection or records why a file was chosen.
- **Real applicability is present but unindexed**, in two places the filename
  scan never opens: the prose scope sentence under the title, and the `### Verify`
  block, whose grep and test operands name concrete paths.

## What is indexed

Five signals per document, each weighted separately so `--explain` can attribute
a rank to one of them.

| Signal | Source | Default weight |
|---|---|---|
| `path` | path globs: a v2 header's declared `paths`, else the `### Verify` operands | 3.0 |
| `scope` | the prose applicability sentence | 2.0 |
| `path-terms` | words inside those path operands | 1.0 |
| `title` | the `#` heading | 1.0 |
| `slug` | the aspect segment of the filename | 0.5 |

Weights are set by principle — evidence the rule author had to make executable
outranks prose, which outranks the filename — and are **not** fitted to the
golden set. `--ablate <signal>` re-scores with one switched off.

`title` is a deliberate addition beyond the three signals the ticket named. It
is free, it states the subject, and it measurably helps; it is also the signal
most entangled with the reference corpus's ground truth, so a test asserts the
index still beats the filename scan with `title` switched off.

Two properties do the real work.

**Inverse document frequency retires the dead prefix by itself.** `cross-cutting`
appears in 425 of 425 documents, so `ln(425/425) = 0` and it contributes nothing
to any score — with no stopword entry, no threshold and no per-corpus tuning. A
segment stops counting exactly when it stops discriminating. `rules index` prints
which terms fell out this way.

**Term frequency separates a domain term from an ordinary word.** IDF alone
cannot: in a corpus of this size `value` is exactly as rare as `jwks` if each
occurs once. Each matched term contributes `idf(t) × tf/(tf + 1.5)`, so how often
a document says a word counts alongside how unusual the word is. The factor
saturates, so a document cannot buy rank by repetition.

**Path containment is directional both ways.** A plan naming
`infra/terraform/lambda/reports.tf` matches a rule globbing
`infra/terraform/lambda/**`, and a plan naming `infra/terraform/` matches it too.
Both are scored by *depth* rather than by the fact of matching, because a `**`
glob matches everything beneath it — only depth separates the rule governing the
exact directory from the one governing the whole tree. Partial agreement is
discounted a further 25%.

## ADR file header v2

Generated rule files may open with a YAML block fenced by `---` lines. The CLI
reads it alongside the original format; a file without one (every v1 file) is
indexed exactly as before, and the two can sit in one `.actual/rules/`. A
leading `---` block that contains a heading line is a markdown horizontal rule,
not a header, and is read as document content.

```yaml
---
version: 2
name: cross-cutting-web-components-are-presentational-8a1c
description: "Adopt Presentational Components in the Web Package: ..."
metadata:
  actual:
    adr_id: 0b6f2a1e-...
    status: accepted
    candidate_group_id: 7c1d...
    evidence:
      source: deep
  scope:
    root: packages/web
    paths:
      - "src/components/**"
      - "!src/**/*.test.tsx"
    languages:
      - typescript
---
```

The block is stripped before the body is read, so the title, the scope sentence,
`### Rules` and `### Verify` parse as they always did, and later line numbers
still point at the real file. Every field is optional.

| Field | Used for |
|---|---|
| `metadata.scope.root` | The repository-relative directory the `paths` are written against; `.` is the whole repository. Normalised (`./` and a trailing `/` dropped). |
| `metadata.scope.paths` | The document's path globs, relative to `root`. A `!` prefix makes an exclude. |
| `metadata.actual.status` | Whether the decision governs at all; see below. |
| `metadata.actual.adr_id` | The decision key (see `--by-adr`), and `adr_id` in JSON output. |
| `version` | Only to warn when it is not `2`; the fields it knows are still read. |
| `metadata.scope.languages` | Stored in the index. Not used for ranking or selection yet. |
| `metadata.actual.candidate_group_id` | The decision key when present: files sharing it are one decision (see `--by-adr`), and it is printed as `candidate_group_id` in JSON output. |
| `name`, `description`, `metadata.actual.evidence.source` | Parsed into the document; no command uses them yet. |
| `metadata.actual.source` (`origin`, `path`, `digest`) | Written only by this CLI (`adr normalize`, and signed out `adr create` and `adr refresh`): the decision doc the rule file came from and a digest of what it governs. The index ignores it; `adr discover` uses it to tell a CLI-written decision from a synced one and to spot a doc that changed. See [ADRs written elsewhere](https://github.com/actual-software/actual-cli/blob/f4c65f7e472b6ee69d55da015b89358a9a69d08d/docs/ADR_COMMANDS.md#adrs-written-elsewhere) in the last full copy of `ADR_COMMANDS.md`. |

**Declared paths replace derived globs.** When the header declares at least one
include, those are the document's globs, and neither the `### Verify` operands
nor path-like tokens in the prose scope sentence contribute any. The body's
generated `Scope: applies to ...` line restates the header, which is why prose
is not read for globs once the header declares an include. The prose still
feeds the `scope` terms. A v2 document with no include `paths` keeps the globs
derived from its Verify operands and its prose. When neither gives one, the
header stands for its whole root, as the sync reads it: `<root>/**`, or `**`
for root `.`, which is what `actual adr create` writes without `--scope`. A
`**` document governs every file, ranked below any rule naming a directory,
and is a candidate for every plan, including one that names no file. On the
path alone it scores 0.3, so `--limit`, a `--min-score` above 0.3, or a
candidate window filled by better matches can still leave it out. A v1
document is unchanged.

**Root.** Each declared glob is prefixed with `root/` when the index is built,
so everything downstream sees repository-relative globs and path matching is
unchanged. When the header declares include paths, a file outside the document's
root is never governed by it, whatever the words say: a decision rooted at `packages/web` is selected for
`packages/web/src/x.ts` and not for `packages/api/src/x.ts`. A path that is an
ancestor of the root (`packages`) is still in range, because a plan naming it
may touch the root. A leading `/` on a path anchors it at the root and is
dropped before prefixing. A document that declares no usable paths does not
restrict by root: a decision rooted at `packages/web` with no `paths` still
governs `shared/lib/x.ts` through its derived globs, and its `root` is left out
of the JSON output.

**Excludes.** A file matching a `!` glob never gets that decision. This is a
hard negative decided before any signal is scored, so it holds for the path
signal, for word matches, and for the brief's text fallback alike. A query that
names several files keeps the decision for the ones it can still govern.

**A diff as the query.** `impl-check` takes the files a diff touches from its
file headers, with git's `a/` and `b/` prefixes removed, so root and excludes
judge `packages/web/src/x.ts` and not `b/packages/web/src/x.ts`. The prefixed
copies those headers leave in the diff's text, and `/dev/null`, are not read as
paths. Paths named in the diff's lines (an import, a comment) are not changed
files and are never scored. A document that declares `paths` is selected for a
diff only when one of those globs matches a changed file; otherwise it is
dropped and counted under `excluded_path`, however well its words match. A
document that declares no paths, or whose glob can't be evaluated, is still
selected on its words. See "Rules that name the changed file" in
`RULE_SELECTION.md`.

**The brief's text fallback.** `rules brief` asks about one file, so its text
fallback holds the decisions it finds to that file the same way
(`Query::for_exact_paths`): a decision that declares `paths` covering none of
them is dropped, however many of its words the file's path shares. Before, a
decision scoped to `apps/temporal-worker-*/**` could be briefed on a test helper
elsewhere because its title shared `workflow` and `test` with the path, though
`rules select` and the checks never apply it there.

**Status.** `deleted`, `draft`, `archived-draft`, `deferred`, `rejected` and
`suggested` mark a decision that does not govern, as do `superseded` and `deprecated`, which no
generator emits today. Such a document is left out of the index, so it is never
selected, ranked, briefed, judged by `plan-check` or `impl-check`, or counted in
"X of Y ADRs"; `rules index` reports how many were left out. Any other status,
including one this build does not know, and a missing status, is active: wrongly
briefing an agent on a rule is a smaller failure than silently dropping one a
newer generator meant to be enforced. `deleted`, `draft`, `archived-draft` and
`deferred` are the statuses the generator already withholds from enforcement.

**A bad header is a warning, not an error.** Malformed YAML, or YAML that is not
a mapping, is recorded as a `malformed_frontmatter` warning on the document and
the body is still read. The same kind is reported for a list entry that is not a
plain value (it is dropped), a glob in `paths` that does not compile (an exclude
never excludes; an include still counts as declared, so it replaces the derived
globs, restricts the decision to its root and matches only by its literal
prefix), a `root` containing `..` (it is ignored), and a `status` this build
does not know (the document is still treated as active). `status` is matched
case-insensitively with surrounding whitespace trimmed. An unrecognised `version` is an `unknown_version`
warning. Two files that share a file stem are each given a `duplicate_slug`
warning naming the other, with a note when their `adr_id`s differ.

## Measurements

Both selectors are scored on the same cases at the same cap; giving the index a
larger budget would prove nothing. Micro pools hits across cases, so a case
expecting many rules counts for more; macro averages the per-case scores, so
every plan counts the same.

Reproduce with:

```bash
cargo run -- rules eval --golden tests/fixtures/scope_corpus/golden.json --repo tests/fixtures/scope_corpus --limit 5
```

**Fixture corpus** — 42 rule files, 16 decisions, 19 plans, cap 5:

| selector | micro P | micro R | micro F1 |
|---|---|---|---|
| scope index | 0.62 | 0.89 | **0.73** |
| filename scan | 0.58 | 0.63 | 0.60 |

**Reference corpus** — the private 425-file rule set, 10 plans:

| cap | index F1 | scan F1 | index P | scan P |
|---|---|---|---|---|
| 5 | **0.25** | 0.20 | 0.80 | 0.64 |
| 10 | **0.41** | 0.26 | 0.77 | 0.49 |
| 20 | **0.56** | 0.31 | 0.67 | 0.39 |

Recall is low at cap 5 on the reference corpus because its expected sets run to
73 files; both selectors face that ceiling equally.

Precision at the status-quo cap is the number to read: **0.80 against 0.64**. Of
five rule files an agent is allowed to open, the index wastes one and the
filename scan wastes nearly two.

## Honest limits

- **The fixture corpus is synthetic**, written to reproduce the shapes of the
  reference corpus. It is the CI regression gate, not evidence on its own. The
  reference-corpus numbers above are the independent check, and they were
  produced from a golden set whose ground truth is defined by ADR title.
- **That ground truth is partly circular for the `title` signal**, which is why
  the no-title ablation is asserted separately.
- **The prose scope sentence underperforms its weight on the reference corpus.**
  Ablating it *improves* F1 there by 0.005, because near-duplicate ADRs share
  near-identical scope sentences and it cannot separate them. It helps on the
  fixture corpus. The weight was left alone rather than fitted to ten cases.
- **The `path` signal barely fires when the caller names no paths.** At plan
  time most callers do not, and then only a document governing the whole
  repository (`**` or `**/*`) gets a path score, the floor of 0.3. It is what
  makes the index sharp once a plan does name a file.
- **Discovery is flat.** Only `.md` files directly under `.actual/rules/` are
  indexed; a subdirectory is skipped without comment. The directory is
  generated and written one level deep, so this avoids governing a repository
  by a vendored copy or an editor backup that happened to land there. A
  hand-organised `.actual/rules/auth/` is ignored.
- **The v2 header is read, not validated against a schema.** Unknown keys are
  ignored. A number or boolean is read as its text, a single value where a list
  is expected (`paths: src/**`) is a one-item list, and any other field of the
  wrong type is read as absent. `languages`, the evidence source, `name` and
  `description` are parsed and carried but do not influence any selection yet.
- **A decision split across v1 and v2 files is two decisions.** Files group on
  `candidate_group_id`, else `adr_id`, when they have one and on their title
  prefix otherwise, so a decision
  whose siblings are only partly converted counts twice in "X of Y ADRs". The
  generator writes a whole decision at a time, so this arises only in a
  hand-mixed rule set.
- **Two files with one stem cannot be told apart by the ranker.** Its schema is
  keyed by slug by design, so the duplicate-stem warning is the remedy. Only
  `.md` files are read and the stem is the filename, so this needs something
  like `a.md` beside `a.MD` on a case-sensitive filesystem.
- **Retrieval is lexical.** A plan that paraphrases its whole domain without
  naming it will not match, and no amount of weighting fixes that.
- **Inverse document frequency needs documents to compare.** It scores a term by
  how well it separates one document from the rest, so it says less as the
  corpus shrinks and nothing at all at a single document, where every term is on
  every document and `ln(1/1) = 0`. Below two documents the index weights each
  known term equally instead — the same fallback would be wrong at scale, since
  it is exactly the zero on a ubiquitous term that retires the dead
  `cross-cutting` prefix. Both numbers above are from corpora far past that
  boundary.

## Cost

Building an index over 425 files takes about 130 ms; a query against a built
index is sub-millisecond. The index is cached under the user's config directory
(`<config>/scope-index/`, one entry per rules directory) — never inside the
repository, where a derived artifact beside committed source would get committed
with it. It is keyed by a SHA-256 over the exact bytes of every rule file, so any
edit, add, remove or rename invalidates it, and a content change that keeps a
file's size and timestamp cannot be missed. The stored index also carries a
format version. A cache written by a build with a different version is
discarded and rebuilt rather than misread, and the v2 work bumped it. The
per-session brief memory and ledger are versioned the same way and were bumped
too, because their keys changed, so an agent can be briefed once more on a
decision after an upgrade. Every cache operation is best-effort: an unreadable
or unwritable cache degrades to a rebuild. `actual rules index --clear` removes every cached index —
including those left by other repositories — and rebuilds this one.

## JSON additions

The v2 work only adds fields; none is renamed or removed. Per-document and
per-rule fields are left out for a v1 document. `rules index --json` prints
its three counts for every rule set, and its `format_version` changed with the
cache format.

| Command | Added |
|---|---|
| `rules ls --json` | per document: `adr_id`, `candidate_group_id`, `status`, `root` (`root` only when the header declares paths); new warning kinds `malformed_frontmatter`, `unknown_version`, `duplicate_slug` |
| `rules index --json` | `inactive_documents`, `documents_with_declared_paths`, `documents_with_derived_paths` |
| `rules select --json` | per selected rule: `adr_id`, `candidate_group_id`, `root` (`root` only when the header declares paths) |
| `rules select --by-adr --json` | per document: `adr_id`, `candidate_group_id`, `root` (`root` only when the header declares paths); per decision: `candidate_group_id` when the decision is keyed on it; the decision's `key` is `group:<candidate_group_id>`, else `id:<adr_id>` |

Judge schemas and override ids are unchanged: they stay `doc_slug::rule_id`.

## Commands

```bash
actual rules index [PATH] [--rebuild] [--clear] [--json]
actual rules select [<PLAN>...] [--repo PATH] [--file PATH]... [--limit N] [--min-score S] [--by-adr] [--explain] [--json]
actual rules eval --golden FILE [--repo PATH] [--limit N] [--min-score S] [--ablate SIGNAL]... [--rebuild] [--json]
actual rules brief --claude-hook [--repo PATH] [--rules-dir PATH] [--limit N] [--rules-per-decision N] [--max-chars N] [--min-score S]
actual rules brief --claude-session-start [--repo PATH] [--rules-dir PATH]
actual rules brief --codex-hook [--repo PATH] [--rules-dir PATH] [--limit N] [--rules-per-decision N] [--max-chars N] [--min-score S] [--max-session-chars N] [--no-brief-notice]
actual rules brief --codex-session-start [--repo PATH] [--rules-dir PATH]
actual rules brief --file PATH [--repo PATH] [--limit N] [--rules-per-decision N] [--max-chars N] [--min-score S]
actual session summary --claude-hook [--repo PATH] [--rules-dir PATH]
actual session summary --codex-hook [--repo PATH] [--rules-dir PATH]
actual session summary --session ID [--repo PATH] [--rules-dir PATH] [--json]
```

`rules brief --help` ends with a line naming the capability marker
`adr-header-v2`. The Actual Skill greps for that literal to learn that the CLI
reads the v2 header, the same way it probes `UserPromptSubmit` in
`impl-check --help`; a CLI without it is not asked to read v2 files. A test pins
the literal, so it changes only together with that probe. The Codex hooks probe
the same way for `codex-hook`, which `plan-check --help`, `impl-check --help`
and `rules brief --help` each name as `Capability marker: codex-hook`.

`rules brief` is the hook's form of a selection: given the file an agent is
about to touch, it names the decisions that govern it and their MUST rules.
Under `--claude-hook` it reads a Claude Code envelope from stdin and answers
with `hookSpecificOutput.additionalContext` naming the event it was sent —
`PostToolUse` on `Read`, which reaches the model before its first edit, or
`PreToolUse` on `Edit`/`Write`, the reminder for files that were never read.
It never emits a `permissionDecision`: the output type has no such field, so
the hook cannot grant or deny a tool call even by mistake. It is stage 1 only
— no runner, no network — and every failure (an unreadable envelope, a path
outside the repository, a missing rule set) is empty stdout and exit 0, so a
broken brief never breaks an agent's edit loop. `--file` runs the same
selection at a terminal and prints the brief as text.

`--codex-hook` is the same brief for Codex, which has no file-reading tool and
names files only inside a command. `PostToolUse` on `Bash` briefs the files a
read-only shell command reads: every pipeline stage must start with a program
that only prints what it reads (`cat`, `sed`, `head`, `tail`, `grep`, `rg`,
`nl`, `wc` and a few more), with no `sed -i`, no output redirection other than
to `/dev/null` or another descriptor, and no command substitution, heredoc or
background job. Words are split the way a shell splits them, so a `|` inside a
quoted pattern is not a pipe, and a leading `cd` chain moves the base the paths
resolve from; a `cd` later in the command makes it ambiguous and briefs
nothing. Of the words that look like a file with an extension, the first two
that exist are briefed. `PreToolUse` on `apply_patch` briefs up to three files a
patch's `*** Add File:`, `*** Update File:` and `*** Move to:` headers name,
absolute or relative. The files of one call are briefed in turn against the
same memory and arrive as one `additionalContext`, in the same reply shape
Claude Code gets plus a leading top-level `systemMessage`; both are keys
Codex's strict hook parser accepts. Codex shows `additionalContext` to the
model only, and Claude Code's per-brief transcript row comes from the plugin's
mod, which Codex has no equivalent of, so the `systemMessage` is the user's
sign that a brief arrived: `Actual AI: briefed 2 ADRs · 7 rules · src/a.ts`,
counted from the brief itself and naming only the files that got one, or a
line saying briefing stopped when the budget note replaced a brief. Codex shows
it to the user and keeps it out of the model's context. `--no-brief-notice`
leaves it out. Codex's tool hooks inside a spawned subagent carry the root session's id and
the subagent's own `agent_id`, so, as on Claude Code, each subagent has a
memory of its own: it starts from its spawn prompt, without its parent's
briefs.
`--codex-session-start` is `--claude-session-start` for a Codex `SessionStart`
envelope.

`--max-session-chars N` caps the characters of brief one session receives,
counted in the session's record below across every agent. A brief that would
cross the cap is dropped whole and is not recorded as delivered, so it stays
eligible; the first time that happens the reply is a note that briefing has
stopped, and after that the hook is silent (`no-brief=budget-spent`). `0` turns
briefing off without the note. It applies in either hook mode and only with a
`session_id`. A compaction or clear of the main agent's context starts the
budget over (see `--claude-session-start` below). The Codex hooks pass it; on
Claude Code the actual-cli mod keeps its own budget instead, so the flag is
deliberately not read from `ACTUAL_RULES_BRIEF_MAX_SESSION_CHARS`.

Every path is placed from the repository root: `--repo`, else `<root>` when
`--rules-dir` is `<root>/.actual/rules`, else the envelope's `cwd` under
`--claude-hook` or the working directory under `--file`. The envelope's `cwd`
follows the agent's `cd`, so a hook that passes the conventional `--rules-dir`
and no `--repo` still places files from the root after the agent changes
directory.

Hook-mode stdout stays empty whenever there is no brief, so the model never
reads the explanation as governance. The reason is one stderr line,
`actual rules brief: no-brief=<token> <path>`, which the shell hook keeps
for `--debug` and a reader can match on. The tokens are `ungoverned` (searched,
and no rule document claims the file — including a repository with no rule
set), `already-briefed`, `outside-root`, `no-rules` (an index that will not
build, not an absent directory), and `nothing-to-show`. `--file` prints the
matching sentence on stdout and does not also write that line.

The brief is held to three budgets: `--limit` counts decisions,
`--rules-per-decision` caps what each contributes, and `--max-chars` (4000 by
default) caps the whole text. Under the character cap rules are dropped whole,
lowest-ranked first: a decision that cannot place a rule ends the brief, so what
is left out is always the tail, and a closing line says how many decisions that
was. A cap too small for even one rule yields no brief. Whether a file is
governed is settled before any budget applies, so a budget of 0 briefs nothing,
reports `nothing-to-show`, and still notes the file's folder as covered.

Under `--claude-hook` a decision is briefed **once per session**: state keyed
by `session_id`, the subagent's `agent_id` when the envelope has one, and the
rules directory lives in `brief-sessions/` under the user config directory
(never in the repository), and a read whose decisions were all briefed already
is silence. `--limit` is applied first and the already-briefed are dropped
after, so a fully briefed read is silent even when a lower-ranked decision
exists: the brief never promotes the runner-up, and a fresh session gets the
same top N. A decision counts as briefed once it has contributed everything
it can: shown in full, or trimmed only by `--rules-per-decision`, which caps
what it could ever state. A decision `--max-chars` left out or trimmed stays
eligible, because a read with less competing for the budget can still fit it
whole. Files untouched for a week are pruned. A context compaction
empties the context the brief lived in, so a `SessionStart` hook should run
`actual rules brief --claude-session-start`: on source `compact` or `clear` it
forgets what was briefed to the agent that envelope names (a subagent's
`agent_id` clears that subagent, never the parent), and for the main agent
starts the session's `--max-session-chars` budget over; for `startup` and
`resume` it does nothing.
Damaged state reads as nothing briefed, so the failure mode is a repeated brief,
never a missing one. Concurrent hook runs are last-write-wins: a lost update only
drops a record, so a decision is briefed again. The reset depends on the
`SessionStart` hook being installed — this repository ships the command, and
the plugin must register `actual rules brief --claude-session-start`; until it
does, a compacted context is not briefed again on what it already saw.

Beside that memory, `--claude-hook` keeps a session-wide record of every
decision it has briefed, so a summary can say how many decisions a whole
session was given: one file per `session_id` and rules directory in
`brief-ledger/` under the user config directory, with no `agent_id`, so the main
agent and its subagents add to one record. A decision enters it by the
memory, and a reset leaves it in place: `--claude-session-start` clears the
memory and, for the main agent, only the record's budget, and a decision
briefed again after a compaction is already counted.
Every write holds a lock from its read to its rename, so concurrent hook runs
lose neither the file nor each other's decisions, and a run that cannot take
the lock within a short wait skips its write. Damaged or older-format state
reads as an empty session, which can only lower the count. Files untouched for
a week are pruned. The record itself stays on the machine, though the
OpenTelemetry events in [PRIVACY.md](../PRIVACY.md) name the same ADRs.

The record also notes the folders the session worked in. A folder is the
directory a file sits in, named from the repository root, with `.` for the root
itself. Each file the hook is asked about counts toward its folder: the folder
is covered once a decision governs any of those files, and a gap while none
does, whatever order the reads arrive in. Docs (`*.md`, `*.mdx`, `*.rst`,
`*.txt`), config (`*.json`, `*.yaml`, `*.yml`, `*.toml`, `*.ini`, `*.config.*`,
and any path with a part that starts with a dot), lockfiles (`*.lock`,
`go.sum`, `bun.lockb`) and generated output (anything under `node_modules/`,
`dist/`, `build/`, `target/`, `vendor/`, `__pycache__/` or `.next/`, plus
`*.min.*` and `*.generated.*`) never count, matched on the path alone. A rule
set that will not build, or holds no documents, notes no folders. A read writes
nothing when its folder is already covered, or when no decision governs its
file and the folder is already noted as uncovered.

`plan-check --claude-hook` adds the folders a plan names to the same record,
before its judge runs and with no model call. The plan's paths are the ones its
selection reads, the tokens that carry a slash. A path names a folder when it
is a directory in the checkout or, when it is not there yet, has no extension.
That folder counts when a file directly in it would, and those files decide it,
each given the check a read file gets: the folder is covered when a decision
governs any of them, and a decision for a subfolder alone leaves it a gap. Any
other path counts toward the folder it sits in, once that folder exists, and
gets that check itself. Either way, a folder both planned and read is one
entry. So prose that only looks like a path (`and/or`) notes nothing, a glob
counts only toward a folder it spells out, and neither a path outside the
repository nor a plan with no session notes anything. A folder the plan would
create is noted when the agent first writes a file there.

The pass is bounded, because it runs inside the hook's timeout ahead of the
judge. Each folder is decided once, by every file any planned path brings to
it, smallest folder first. In one folder it searches at most 500 files, the
ones the plan names first and then the rest in name order, and it searches
nothing once 3 seconds have passed since it started. A folder either limit
stops before a governed file turns up is undecided, and the record notes it as
neither covered nor a gap. `plan-check --json` runs the same pass without
noting anything and reports it as `folders`: `elapsed_ms`, `files_searched`,
the `covered` folders, the `gaps`, and the `undecided` ones, each with the
`reason` (`file_cap` or `deadline`), its `files` and how many were `searched`.

`session summary` turns that record into one line for the end of a response.
Y is the number of decisions the rule set can add to context at all, meaning
those with at least one MUST or MUST NOT rule. They are keyed the way the brief
groups them, so the documents of one decision count once and a document whose
title names no decision counts on its own. X is the recorded decisions still
among them, so a rule set edited mid-session can lower X but never lift it past
Y. The gaps are the folders the record holds with no decision governing any
file the session worked on there, and every other folder it holds is covered.
The line takes one of five forms:

| Session | Line |
|---|---|
| Gaps found, and X above 0 or a folder covered | `Actual AI: 3 of 12 ADRs added to context · 2 areas with no ADR` |
| X above 0, no gap | `Actual AI: 3 of 12 ADRs added to context` |
| X is 0, gaps found, no folder covered | `Actual AI: no ADR covers the 3 areas you worked in` |
| X is 0, no gap | `Actual AI: 0 of 12 ADRs added to context` |
| Y is 0 | no line |

Once the session has a check or an exception, a `checks:` clause follows the
ADR count, most urgent first and without the empty ones:
`Actual AI: 1 of 2 ADRs added to context · checks: 1 let through · 2 not checked · 2 exceptions (1 from a terminal) · 1 fixed · 3 passed · 2 areas with no ADR`.
An exception counts each decision kept once. With a checks clause, an X of 0
keeps the count form rather than `no ADR covers …`.

A folder is covered whether or not its decision reached context, so
`--limit 0`, a budget too small for any rule, or a document holding only advice
can leave X at 0 beside a covered folder. That session's line keeps the count,
as in `Actual AI: 0 of 12 ADRs added to context · 1 area with no ADR`, because
its gaps are not every area it worked in.

"ADRs" is singular when Y is 1, and a single gap reads `1 area with no ADR` or
`no ADR covers the area you worked in`. Under `--claude-hook` the command reads
the `session_id` of a `Stop` envelope and nothing else. The rules directory is
`--rules-dir`, else `<repo>/.actual/rules` with `--repo` or the working
directory, the same resolution `impl-check` uses; the envelope's `cwd` is never
read, because it follows the agent's `cd`. The hook prints a line only when X
is above 0, a gap was found, or the session has a check or exception, and the line differs from the one made by the
counts last shown, which are recorded under the record's lock before printing.
Counts missing from an older record read as 0. Everything
else, every failure included, is empty stdout and exit 0. A cold index is built
on the spot, and there is no network, runner or model call. `--session ID`
prints the current line, the `0 of 12` form included, and never records it as
shown; `--json` prints `{x, y, decisions, gaps, areas_without_adr, checks,
exceptions, exceptions_from_terminal, turn, last_check, line}` instead, where
`last_check` is the latest check's gate, outcome, decision titles and rule
counts, where `decisions` names the decisions X counted, `areas_without_adr`
lists the gaps sorted, and `line` is what plain output prints, or `null`. The
folder names stay on the machine, and nothing sends them anywhere.

One of `PLAN` or `--file` is required. `--file` alone is a valid query — a
path and no plan, the hook case — and is the whole answer from this stage;
stage 2 is skipped then because it ranks against plan prose. `--explain`
prints, per hit, which signal carried it and on which terms, the globs that
matched a named path, the terms the corpus made worthless, and what the
filename scan would have chosen instead at the same `--limit` — so a wrong
selection is diagnosable rather than mysterious. `--no-rank` holds
`rules select` to this stage alone even when a plan is present; the stage-2
flags are documented in [RULE_SELECTION.md](RULE_SELECTION.md).

`--min-score` is the floor a document must reach to be returned at all.
Without one a selection returns its cap whenever anything scored above zero,
so a file no rule governs still gets the least bad few — for a hook, that is a
brief about rules that do not apply. The floor is what lets a selection answer
"nothing". It rides on the query, so every path applies it: the command, the
prefilter feeding stage 2, the grouped search and `rules eval`. It defaults to
the `rules_min_score` config key, and the panel prints it whenever one is in
force, so an empty answer is attributable to the floor rather than looking
like an index that found nothing. JSON selections always include the effective
`min_score`, including `0.0` when no floor is active, and evaluation output
records the same value so its metrics are reproducible.

Persist a floor with the validated config interface. `rules_min_score` is
user-wide, so it is only a default: a floor fitted to one rule set does not
transfer to another (a path-only score is capped by the depth of a rule's
verify globs, so a rule scoped to `src/**` tops out well below one scoped four
segments deep). Pin the corpus-specific value per repository with `--repo`,
which keys it by the origin URL the same way remembered scopes and rejected
ADRs are keyed:

```bash
actual config set --repo rules_min_score 1.5   # this repository only
actual config set rules_min_score 1.0          # user-wide default
```

Precedence is `--min-score`, then the repository's floor, then the user-wide
`rules_min_score`, then no floor.

Scores are sums of weighted 0..1 coverages, so a useful floor is
corpus-dependent and belongs in config rather than in a constant. Measured on
the 425-document reference corpus over the edited files of 35 merged pull
requests, at cap 5 by document:

| floor | precision | recall | files with no governing rule that still get a brief |
|---|---|---|---|
| none | 31% | 30% | 19 of 33 |
| 1.5 | 40% | 30% | 13 of 33 |
| 2.0 | 34% | 23% | 10 of 33 |
| 2.5 | 45% | 12% | 2 of 33 |

A floor of 1.5 buys the abstention for nothing: recall is unchanged. Past it,
recall is what is being spent. Combined with `--by-adr` at two decisions, the
same corpus gives 53% precision at 56% recall.

`--by-adr` changes the unit: it groups the result by the decision each
document belongs to, ranks decisions at their best document's score, and
counts `--limit` in decisions rather than documents. A generated rule set
splits one decision across many near-identical documents that share their
verify paths, so a document-level cap can spend itself on aspects of a single
subject while the next relevant decision never appears. The decision name is
the title prefix before the last colon, derived at index time so colons within
the decision title remain part of its identity; a document
whose title has no colon names no decision and forms its own group rather
than pooling with other unnamed ones. A document whose v2 header carries a
`candidate_group_id` is grouped on that id instead, whatever its title or
filename say. That is the id the app lists one decision under, and the generator
gives each policy of a decision its own `adr_id`, so grouping on `adr_id` would
count a decision with nine policies as nine. A v2 document with an `adr_id` but
no group id is grouped on its `adr_id`; one with neither falls back to its title
as above. Renaming a file does not make it a new decision. In `--by-adr --json`
each decision's `key` is therefore `group:<candidate_group_id>`, `id:<adr_id>`,
the title prefix, or the filename, in that order (the prefixes keep an id from
meeting a document whose title prefix or filename happens to equal it). A
decision keyed on a group id also carries a `candidate_group_id` field, as do
its documents; both are omitted otherwise, so v1 output is unchanged. The same
key is what the brief's once-per-session state and `session summary` record, so
`session summary --json` lists these keys, such as `id:adr-1`, in `decisions`.
A rule set only partly regenerated splits a decision: a policy missing its group
id is keyed on its own `adr_id`, and regenerating the remaining files is the
fix. The brief's heading stays the decision's title.

Decisions appear where their best
document ranked, and documents retain their relative rank within each
decision. Making each group contiguous can change the flattened document
order when decisions were interleaved. Grouping is stage 1 only, since what
is being capped is decisions while the rank judges documents. Measured on the
425-document reference corpus, over the edited files of 35 merged pull
requests: the top two decisions reach 38% precision at 56% recall, against
31%/30% for the top five documents.

A v2 header's `metadata.actual.status` decides whether a decision governs at
all. `deleted`, `draft`, `archived-draft`, `deferred`, `rejected` and `suggested` (and the
not-yet-defined `superseded` and `deprecated`) are inactive: such a document is
left out of the index, so it is never selected, ranked, briefed, judged by
`plan-check` or `impl-check`, or counted in "X of Y ADRs". `rules index` reports
how many were left out. Any other status, including one this build does not
know, and a missing status (every v1 file) is active. The first four mirror the
statuses sprintreview itself withholds from enforcement. `suggested` is an AI
proposal nobody has accepted. A status this build does not know stays active but
raises a `rules ls` warning, so a typo of a retired status is visible. `rules ls`
marks retired documents `(<status>, not enforced)`. Status is read per file, so a
decision whose files carry different statuses enforces only its active files; as
with a partly regenerated rule set, regenerating the remaining files is the fix.

Because grouped selection is stage 1 only, `--runner`, `--model`, and
`--candidates` conflict with `--by-adr` instead of being silently ignored.
`--no-rank` remains valid and explicit. `--explain` shows each grouped
document's signal attribution and path evidence, then compares it with the
filename scan regrouped and capped in decisions so both sides use the same
unit.
