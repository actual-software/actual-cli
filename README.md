<p align="center">
  <a href="https://actual.ai/cli">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/logo-white-text.png">
      <img src="assets/logo-black-text.png" alt="Actual AI" width="240">
    </picture>
  </a>
</p>

<h1 align="center">Architectural context for coding agents</h1>

<p align="center"><strong>Align coding agents with your architecture decisions</strong></p>

<p align="center">
  <a href="https://www.npmjs.com/package/@actualai/actual"><img src="https://img.shields.io/npm/v/@actualai/actual?style=flat" alt="npm"></a>
  <a href="https://github.com/actual-software/actual-cli/actions/workflows/build-and-test.yml"><img src="https://github.com/actual-software/actual-cli/actions/workflows/build-and-test.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/actual-software/actual-cli/blob/main/LICENSE"><img src="https://img.shields.io/github/license/actual-software/actual-cli?style=flat" alt="License"></a>
  <a href="https://github.com/actual-software/actual-cli/stargazers"><img src="https://img.shields.io/github/stars/actual-software/actual-cli?style=flat" alt="Stars"></a>
</p>

The Actual CLI checks your coding agent's plans and changes against your team's architecture decisions. In Claude Code, the [Actual.AI Plugin](https://github.com/actual-software/actual-plugin) runs the checks for you: a plan that conflicts with a decision goes back to the agent before you approve it, and so does a change at the end of a turn. The same checks run from your terminal and in CI.

Documentation for the Actual CLI and the plugin is at [docs.actual.ai](https://docs.actual.ai).

## Installation

Install the Actual.AI Plugin for Claude Code. Run each command on its own, in a Claude Code session:

```
/plugin marketplace add actual-software/actual-plugin
```

```
/plugin install actual@actual-ai
```

```
/reload-plugins
```

The first time you run `/actual`, the plugin offers to install the CLI. To install it yourself, or to run it in CI:

```bash
npm install -g @actualai/actual
```

It runs on macOS and Linux. [Install the CLI](https://docs.actual.ai/install-cli) covers Homebrew, prebuilt binaries and building from source. [`actual self-update`](https://docs.actual.ai/cli/self-update) upgrades a Homebrew, npm or hand-downloaded install.

## Signing in (optional)

The checks and `actual rules` run signed out, so you can skip this step. To connect the CLI to your Actual AI account, `actual login` signs you in through your browser and stores your credentials locally. Run in a checkout with decisions that your organization doesn't have yet, it also adds that repository to your organization in Actual AI, with or without GitHub, and says how to undo it; `actual repo` shows which repository a checkout uses. See [Share decisions with your team](https://docs.actual.ai/guides/share-decisions-with-your-team). `actual whoami` shows the signed-in account and organization, and `actual logout` signs you out. On a machine with no browser, such as a CI runner, set `ACTUAL_TOKEN` to a token from `actual auth create-token` instead; see [Unattended agents and CI](https://docs.actual.ai/guides/unattended-agents-and-ci).

## Adding decisions

Signed out, `actual adr new` (an alias for `actual adr create`) saves a decision under `docs/adr/`. To accept a decision you've reviewed and have checks enforce it immediately, specify its status:

```bash
actual adr new "Use Postgres for storage" --policy "MUST: Services store relational data in Postgres." --status accepted
```

Without `--status`, the CLI accepts a signed-out decision in your own terminal. In a shell started by Claude Code, Codex or Cursor, CLI 0.27.0 saves a draft instead. CLI 0.26.0 accepts it in either shell and refuses `--status draft` when signed out.

An accepted local decision gets a rule file under `.actual/rules/`. A draft has no rule file, so checks ignore it until you review it and run `actual adr publish <id>`. Run `actual rules ls` to see what the checks read. For decisions you manage at [app.actual.ai](https://app.actual.ai), the plugin runs `actual adr refresh` while signed in to write the rule files. Commit those files with your changes.

`actual adr check` runs Actual AI's save check on the decision files under `docs/adr/` before you commit them. Signed in, `actual adr new` and `actual adr create` save a decision to your Actual AI account instead: accepted when you run them at a terminal, and a draft when an agent, a script or CI does, unless `--status` says otherwise. `list`, `show`, `update`, `publish` and the other `actual adr` commands manage it there. The [`actual adr` reference](https://docs.actual.ai/cli/adr) covers each one.

## Checking plans and changes

In Claude Code, the plugin runs `actual plan-check` on your agent's plan when it leaves plan mode, before you see the approval dialog, and `actual impl-check` on its changes at the end of every turn. A conflict goes back to the agent with the rule and the reason. The turn continues until it's fixed. To clear a denied rule for the rest of the session, type `/actual:override <rule-id> [code] [reason]` in the session (CLI 0.13.0 or later, and 0.14.0 or later to record the code); [Overrides](https://docs.actual.ai/guides/overrides) has the details.

From a terminal or in CI:

```bash
actual plan-check --plan-file plan.md   # check a plan against .actual/rules/
actual impl-check                       # check the working tree against HEAD, untracked files included
git diff HEAD | actual impl-check       # check a diff from stdin
```

Each check reports one of four outcomes: `conforming`, `conflicting`, `requires_decision` (the plan deliberately supersedes a rule and needs human review) or `not_checked`. A conflict exits 1, and a check that couldn't run, such as one with no runner, exits 6; `--strict` also exits 6 when no rule applied, the diff was empty, or only some rules were judged. `--json`'s `status` and `reason` say what happened. To judge your rules, the checks need a runner: the Claude Code CLI by default, or any other that `actual runners` lists.

`actual stats` shows how enforcement went on your machine: gate rounds from hooks and direct runs, how many blocked, and per ADR the checks, breaches and overrides, with overrides grouped by reason. It reads two local logs and needs no sign-in or network. `--since 24h`, `7d` (the default), `4w` or `all` sets the period, `--repo <path>` keeps one repository's rules, and `--json` prints the same report as JSON.

## Filtering rules

`actual rules` shows which of your rules apply where:

```bash
actual rules ls                         # list rule documents, level counts and warnings
actual rules select "Add a caching layer in front of the user repository."
actual rules brief --file src/api/users.ts
```

`rules select` names the rule documents that govern a plan, and `rules brief` the rules that govern one file. `rules ls`, `rules index` and `rules brief` use no model and no network, and `rules select` asks a runner only to rank more matches than it can keep (`--no-rank` skips that). In Claude Code, the plugin runs `rules brief` as your agent reads a file, so the rules for that file reach it before its first edit.

## Documentation

- [Quickstart](https://docs.actual.ai/quickstart): install the plugin and the CLI, add one decision and watch a check run.
- [How it works](https://docs.actual.ai/concepts/how-it-works): how the CLI and the plugin turn your decisions into checks on your agent's plans and changes.
- [Write and draft decisions](https://docs.actual.ai/guides/write-and-draft-decisions): writing and checking ADRs in your repository, and saving decisions to Actual AI.
- [Ask the Advisor](https://docs.actual.ai/guides/ask-the-advisor): architecture questions answered from your organization's decisions.
- [Context files with adr-bot](https://docs.actual.ai/guides/context-files-with-adr-bot): deprecated; write new decisions with `actual adr create`, and convert the ADRs adr-bot wrote with `actual adr normalize --all --legacy`.
- [CLI reference](https://docs.actual.ai/cli/overview): every command and its options, and the configuration keys and environment variables the CLI reads.
- [Troubleshooting](https://docs.actual.ai/resources/troubleshooting): causes and fixes for the problems people meet most often.

## Privacy & Telemetry

The CLI collects minimal telemetry to improve the product, whether the plugin manages it for you or you run it directly. No event carries raw ids, source code, or file paths, apart from the reason someone types for an `other` override, which a signed-in run sends with secret-looking values stripped, and the Actual user id in the records Actual's server keeps of what you do in the web app. Your sign-in's access token, which names your account, goes with the OpenTelemetry events sent to Actual. Events sent while you're signed in carry identity-linked one-way hashes; signed-out events are pseudonymous, not anonymous. Turn telemetry off with `actual config set telemetry.enabled false`. That one setting stops every telemetry event the CLI sends, including the plan-governance events that reach PostHog, though not the web app's records; `ACTUAL_NO_TELEMETRY=1` does the same for CI and one-off runs. The CLI explains once how to turn off telemetry, at the start of your first Claude Code or Codex session with the plugin or on your first `actual` command in a terminal, and `actual login` says what signing in changes. See [PRIVACY.md](PRIVACY.md) for what the setting leaves running, who can attribute the data and how long it's kept.

Once a day, and each time a Claude Code or Codex session starts, the CLI also asks the npm registry whether a newer version is out, names the upgrade command for how you installed it, and updates itself and the Actual plugin in the background. `ACTUAL_NO_UPDATE_CHECK=1` turns that off; see [the update notice](https://docs.actual.ai/install-cli#the-update-notice) and [automatic updates](https://docs.actual.ai/install-cli#automatic-updates).

## Contributing

Contributions are welcome, and you don't need to write code. Start with a [Prompt Request](https://github.com/actual-software/actual-cli/issues/new?template=prompt_request.yml): describe the problem and what you'd like instead, and once a maintainer approves it, a coding agent builds it in a pull request that credits you. [CONTRIBUTING.md](CONTRIBUTING.md#start-with-a-prompt-request) explains how a request becomes a change, and also covers build instructions, coding standards, and pull request guidelines for anyone who'd rather send a fix. Changes to how agents call the CLI, such as prompts, hooks, and plugin setup, belong in [actual-plugin](https://github.com/actual-software/actual-plugin).

To report a vulnerability, **do not open a public issue**. See [SECURITY.md](SECURITY.md) for responsible disclosure.

## License

MIT
