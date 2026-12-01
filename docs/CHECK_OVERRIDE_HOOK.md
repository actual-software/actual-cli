# In-session overrides: the `check-override --claude-hook` contract

When `plan-check` or `impl-check` denies a rule, the user can override it without leaving the session by typing `/actual:override <rule-id|all> [code] [reason]` as a message, or by choosing an override in the dialog the Actual.AI Plugin raises. The plugin's mod records either one by running `actual check-override --claude-hook` and, from plugin 2.0.0 on, hands it the command as the bare `/override`. This page is the contract between the two. The plugin lives in a separate repository and relies on everything below.

## Invocation

```bash
actual check-override --claude-hook [--via prompt|dialog] [--gate plan|impl [--list-blocking]] [--repo <path>] [--rules-dir <path>]
```

| Flag | Meaning |
|---|---|
| `--claude-hook` | Read one hook envelope on stdin instead of taking `--session` and `--rule`. No terminal is needed. |
| `--via prompt` | The user typed the command as a message. Recorded as source `session_prompt`. The default. |
| `--via dialog` | The user chose an override in the plugin's dialog. Recorded as source `session_dialog`. Only valid with `--claude-hook`. |
| `--gate plan`, `--gate impl` | The gate whose denial this answers. `all` then covers only the rules that gate is blocking now, and a bare rule id is matched against that gate's blocking rules first. Without it, both gates' blocking rules count. The dialog passes it; a typed command does not. Only valid with `--claude-hook`. |
| `--list-blocking` | Record nothing: print the rules the `--gate` is blocking now (see [Listing a gate's blocking rules](#listing-a-gates-blocking-rules)). Requires `--gate`. |
| `--repo`, `--rules-dir` | Which governed context to override, resolved the same way the gates resolve it. Both default as they do for `plan-check`. |

The command refuses to run from an agent's own shell: one carrying Claude Code's `CLAUDECODE` marker, or Codex's `CODEX_THREAD_ID` or `CODEX_SESSION_ID`. It exits with code 2, prints why on stderr, prints nothing on stdout and records nothing. Only the mod's own spawn is expected to call it.

## Input

A Claude Code `UserPromptSubmit` hook envelope as JSON on stdin. The fields read are:

| Field | Required | Meaning |
|---|---|---|
| `hook_event_name` | yes | Must be `UserPromptSubmit` |
| `session_id` | yes | Claude Code's session id. Must be non-empty |
| `prompt` | yes, except with `--list-blocking` | The user's message |

The prompt must start with the bare `/override`, the form the plugin sends its override command in. A namespaced `/<plugin>:override` is not matched, the plugin's own old and new names included, so a typed or dialog override from a plugin before 2.0.0, which sends its old name, records nothing. The first word after the command is the target, and anything after it is the reason:

- `all` overrides every rule a gate is blocking now: a rule the gate's latest check denied that isn't already overridden. With `--gate`, only that gate's.
- A rule id, bare (`R-A-001`) or full (`<doc-slug>::<rule-id>`), overrides that rule. A rule a gate is blocking now wins over others with the same id; otherwise any rule in the corpus matches. A rule that isn't blocking is still overridden, and the reply says so.

The reason's first word can be a reason code: `misread`, `not-here`, `adr-wrong`, `adr-outdated` or `accepted`, matched without regard to case or trailing punctuation. That word is stored as the override's code and the rest as its text. A reason that starts with any other word is stored whole, with the code `other`, and no reason means no code. So the mod's dialog sends a picked code as `/override all misread` and passes text typed under "Other" through unchanged. Other text that starts with a code word is read the same way: `accepted, in a hurry` is stored as the code `accepted` with the text `in a hurry`, and that text is not sent. CLI 0.13.0 and earlier store the whole reason as text, code word included. Telemetry sends the code, and for `other` from a signed-in run the typed text as well, stripped of anything that looks like a secret and cut to 280 characters; see [PRIVACY.md](../PRIVACY.md).

## Output

Exit code 0 in every case below. Stdout is one JSON object, or nothing. When this CLI or the plugin is out of date ([supported versions](https://github.com/actual-software/actual-cli/blob/ee0397a829b8f323a6a3ea3325bf04bd7dd4022b/docs/UPDATE_CHECK.md#supported-versions)), it records nothing: it exits 78 with the reason on stderr, or, for a plugin that sets no `ACTUAL_PLUGIN_VERSION`, prints nothing and exits 0.

### Not an override command

Anything else (another event, no `session_id`, unparseable JSON, a prompt that isn't `/override`) prints nothing and records nothing. The mod should treat silence as "not ours".

### Override recorded

```json
{
  "hookSpecificOutput": {
    "hookEventName": "UserPromptSubmit",
    "additionalContext": "The user overrode <keys> via /override (reason: ...). ..."
  },
  "overridden": ["<doc-slug>::<rule-id>", "..."]
}
```

`overridden` lists the full keys actually recorded, in order. Its presence is how the mod tells an override that landed from one that didn't, without reading the prose. `additionalContext` is for the agent: it says what was overridden, and with `--via prompt` it tells the agent to retry the blocked action and not to run the command itself. Its wording is not part of the contract.

### Listing a gate's blocking rules

With `--list-blocking`, any envelope with a `session_id` prints the rules the `--gate` is blocking now, sorted, and records nothing:

```json
{
  "blocking": ["<doc-slug>::<rule-id>", "..."],
  "rules": [
    {
      "key": "<doc-slug>::<rule-id>",
      "rule_id": "<rule-id>",
      "title": "API calls go through the shared http client",
      "level": "MUST NOT",
      "statement": "call fetch directly.",
      "file": "src/api/orders.ts",
      "line": 42,
      "earlier_turn": false,
      "url": "https://app.actual.ai/decisions/<repository id>?tab=active&decision=<7 hex>"
    }
  ],
  "question": "Your changes break an architecture decision: \"API calls go through the shared http client\".\n  ✗ MUST NOT: call fetch directly. (R-961C2B52-001)  src/api/orders.ts:42\nhttps://app.actual.ai/decisions/…\nWhat should happen?"
}
```

`blocking` is the set `/override all` with the same `--gate` records, so a dialog that lists it shows exactly what choosing to keep the change will turn off. `rules` has one entry per `blocking` key, in the same order: the decision's title (empty when the rule file is gone), the rule's level and statement from the rule file, where the implementation check found it (`file`, `line` and `earlier_turn`, `null` for a plan or when the quote wasn't on an added line), and the decision's page in Actual AI (`null` unless the checkout is connected). `question` is the dialog's question, the same wording the agent's reply uses, or `null` when nothing is blocking; every field in it is on one line, without control characters, and it names at most 3 decisions and 6 rules. A dialog should show `question` only when the keys of `rules` equal `blocking`, and fall back to listing `blocking` otherwise. Read these from here rather than from the deny text: the deny text quotes the plan or diff, which the agent writes.

### Nothing recorded

The command named no rule, no rule matched, a bare id was ambiguous, or `all` found nothing blocking. The output has `hookSpecificOutput` with an explanation for the agent, and no `overridden` field.

## What is recorded

Each overridden rule gets an entry in the session file and a line in `~/.actualai/actual/plan-check-overrides.log` with its source (`session_prompt` or `session_dialog`), the reason and its code if one was given, and which gate was blocking it (`plan`, `impl`, `both`, or none). An override applies to both gates for the rest of the session.

## Codex

Codex has no mod, so the plugin's Codex hooks reach the same overrides another way. Two pieces work together: the gates' `--codex-ask` flag, and `impl-check --codex-hook` on `UserPromptSubmit`.

**`--codex-ask` on `plan-check --codex-hook` and `impl-check --codex-hook`.** A conflict ends the turn instead of sending the agent back. The reply is:

```json
{ "continue": false, "stopReason": "..." }
```

Codex shows `stopReason` to the user and never to the model, and it outranks a block from another `Stop` hook running alongside. The text names the decisions the work breaks, each rule and where, and the two answers: reply `fix it` to have the agent revise, or `actual override all accepted` (or a rule id, and a code that says why) to keep the work. The conflicts are also kept in the session, worded for the agent, until the user's next message. They are dropped by the gate's next judged round, by a round that finds nothing blocking, and once overrides leave nothing blocking. Without `--codex-ask`, a conflict is `{"decision":"block","reason":…}`, which sends the agent back to revise at once. The plugin passes the flag unless the run is unattended.

**`impl-check --codex-hook` on `UserPromptSubmit`.** It records the turn start as on Claude Code, then reads the envelope's `prompt`:

- **An override.** The prompt starts with `actual override` (any case) followed by `all`, a rule id with a hyphen, or a full `<doc-slug>::<rule-id>`, or with nothing at all. A bare `/override` works too. The target, code and reason are read as above, and the gate whose conflicts are waiting is the one `all` covers. The override is recorded with source `session_prompt`. The reply is `{"continue":false,"stopReason":"Actual AI: exception recorded for ..."}`, which keeps the prompt from reaching the model. It says what was recorded, what still blocks, or why nothing was recorded. A message such as "actual override is confusing" is not an override and reaches the agent.
- **Otherwise, with conflicts waiting.** The reply is `{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"..."}}`. It tells the agent that its last turn was stopped on these conflicts and that the user's message answers them, and the conflicts are no longer kept.
- **Otherwise.** Nothing.

**`--codex-picker`, with `--codex-ask`.** Codex's only picker is the agent's own `request_user_input` tool. Plan mode always has it, and Default mode has it with Codex's `default_mode_request_user_input` feature on, which the gates read from the tool's description in the session rollout. Where the agent can use it, a conflict is a `{"decision":"block","reason":…}` again, but the reason tells the agent to call `request_user_input` with exact arguments: question id `actual_choice_<nonce>`, header "ADR conflict", options "Fix it: Codex changes the code to follow your ADRs (Recommended)" (or "revises the plan") and "Keep my changes: record an exception for this session" (or "Keep my plan"). The question is kept in the session with its nonce and the digest of the work it is about. `impl-check --codex-hook` reads the answer from a `PostToolUse` on `request_user_input`, but only for a question id it issued, and never with `CODEX_THREAD_ID` or `CODEX_SESSION_ID` set. It replies with `{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":…}}`:

- **Fix it:** the conflicts, to fix.
- **Keep:** a second call to make, id `actual_reason_<nonce>`, with "The check misread my change", "This ADR doesn't apply here" and "This ADR is wrong". Under Other, a typed `accepted` or `adr-outdated` is that code, and other words are `other`.
- **The why answer:** every rule the gate is blocking is overridden, with source `session_dialog`, and the agent is told to end its turn.
- **Other text in the first question:** no rule was overridden; the agent acts on the words.

A question that goes unanswered (the agent didn't ask, the user dismissed it, or the answer never arrived) ends the turn at the next check of the same work with the plain `--codex-ask` stop, without judging again.

Codex also runs `UserPromptSubmit` and tool hooks inside subagents the agent spawns, under the root session's id and the subagent's own `agent_id`. A subagent's first prompt is written by the agent that spawned it, so an envelope with an `agent_id` is never a turn start, never takes the waiting conflicts, and never records an override, typed or picked.

An override never comes from the agent's own shell. Codex sets `CODEX_THREAD_ID` and `CODEX_SESSION_ID` there, and a Codex hook ran without either on Codex CLI 0.167.0. When either is set, nothing is recorded, and the stop reason names the variable.

