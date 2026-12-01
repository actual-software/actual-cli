# actual — Getting Started

`actual` checks your coding agent's plans and changes against your team's architecture decisions. This guide takes you from installing the Actual.AI Plugin, through an optional sign-in and adding your decisions, to your first check, then lists every command and configuration setting.

## Installation

### Actual.AI Plugin

The checks run in Claude Code through the Actual.AI Plugin. Run each command on its own, in a Claude Code session:

```
/plugin marketplace add actual-software/actual-skill
```

```
/plugin install actual-cli@actual-cli-skills
```

```
/reload-plugins
```

The first time you run `/actual`, the plugin offers to install the CLI with npm. If you'd rather install the CLI yourself, or you need it in CI, use one of the methods below.

**Linux:** every method below installs a prebuilt binary that needs glibc 2.39 or newer: Ubuntu 24.04, Debian 13, Fedora 40, RHEL 10, or a later release of any of them. Check yours with `ldd --version`. Ubuntu 22.04, Debian 12, RHEL 9 and Amazon Linux 2023 ship an older glibc, where the arm64 binary exits with ``version `GLIBC_2.39' not found`` and the x64 binary runs but prints ``weak version `GLIBC_2.39' not found`` every time it starts. On any glibc older than 2.39, build from source instead with `cargo install --git https://github.com/actual-software/actual-cli.git actual-cli`, which needs a Rust toolchain and a C compiler.

### Homebrew (recommended)

```bash
brew install actual-software/actual/actual
```

### npm

```bash
npm install -g @actualai/actual
```

`actual` keeps itself and the Actual plugin up to date in the background (see [Automatic updates](UPDATE_CHECK.md#automatic-updates)). To upgrade a Homebrew or npm install yourself, run `actual self-update` in your terminal. It shows the commands it will run and asks before it runs them. See [Self-update](SELF_UPDATE.md#homebrew-and-npm-installs).

### Manual download

Download the archive for your platform from the [releases repository](https://github.com/actual-software/actual-releases/releases): `actual-darwin-arm64.tar.gz`, `actual-darwin-x64.tar.gz`, `actual-linux-arm64.tar.gz`, or `actual-linux-x64.tar.gz`. Extract it and move the binary onto your `PATH`. On Apple Silicon:

```bash
curl -fsSLO https://github.com/actual-software/actual-releases/releases/latest/download/actual-darwin-arm64.tar.gz
tar -xzf actual-darwin-arm64.tar.gz
sudo mv ./actual /usr/local/bin/actual
```

**macOS only:** if you downloaded the archive in a browser, remove quarantine before running:

```bash
xattr -dr com.apple.quarantine /usr/local/bin/actual
```

Verify it works: `actual --version`

`actual self-update` upgrades a binary installed this way after checking the new release's signature, but only in a directory you can write without `sudo`. To use it, put `actual` somewhere you own, such as `~/.local/bin`, instead of `/usr/local/bin`. See [SELF_UPDATE.md](SELF_UPDATE.md).

### Check a downloaded release

From v0.12.0, the release workflow publishes `SHA256SUMS`, which lists every archive, on both the [source release page](https://github.com/actual-software/actual-cli/releases) and the [releases mirror](https://github.com/actual-software/actual-releases/releases). A signer adds `SHA256SUMS.minisig`, a [minisign](https://jedisct1.github.io/minisign/) signature over that list, by hand after publication. A new release can remain unsigned until that step finishes; if the signature is missing, try again later. Releases through v0.11.0 carry neither file. For a signed release, check the signature first:

```bash
curl -fsSLO https://github.com/actual-software/actual-releases/releases/latest/download/SHA256SUMS
curl -fsSLO https://github.com/actual-software/actual-releases/releases/latest/download/SHA256SUMS.minisig
curl -fsSL -o actual-release.pub https://raw.githubusercontent.com/actual-software/actual-cli/main/release-keys/primary.pub
minisign -Vm SHA256SUMS -p actual-release.pub
shasum -a 256 --check --ignore-missing SHA256SUMS
```

`minisign` then prints the signed trusted comment, which should name the tag of the release you downloaded, because a signature from an older release still verifies. If it reports a different key id, check against the spare key in [Release signing](RELEASE_SIGNING.md).

### Build from source

To build from source you need a C compiler for the tree-sitter native dependencies:

```bash
# macOS: Xcode command-line tools (usually already installed)
xcode-select --install

# Debian/Ubuntu
sudo apt-get install build-essential

cargo install --git https://github.com/actual-software/actual-cli.git actual-cli
```

## Signing in (optional)

The checks and `rules` run signed out. To sign in to your Actual AI account through your browser:

```bash
actual login
actual whoami   # show the signed-in account and organization
```

## Prerequisites

The checks judge your rules with an AI runner. Pick one:

**Claude Code CLI (default)**
```bash
claude auth login
```

**Anthropic API**
```bash
export ANTHROPIC_API_KEY="sk-ant-..."
actual config set runner anthropic-api
```

**OpenAI API**
```bash
export OPENAI_API_KEY="sk-..."
actual config set runner openai-api
```

**Codex CLI**
```bash
# Requires the `codex` binary on your PATH
actual config set runner codex-cli
```

**Cursor CLI**
```bash
# Requires `cursor-agent` on your PATH (falls back to `agent` if not found)
actual config set runner cursor-cli
```

## Adding decisions

Keep your team's architecture decisions under `docs/adr/`. From your own terminal, `actual adr new` (CLI 0.14.0 or later) writes one there, with the rule file the checks read beside it under `.actual/rules/`:

```bash
actual adr new "Use Postgres for storage" --policy "MUST: Services store relational data in Postgres."
```

From a coding agent's shell, it writes a draft instead, which no check reads until its status is accepted. To accept a draft, change `status: draft` to `status: accepted` in the header of both files, and the decision file's `Status: proposed` line to `Status: accepted`. An agent that passes `--status accepted` writes an accepted decision to begin with; [ADR commands](ADR_COMMANDS.md) covers the other flags. You can also manage your decisions at [app.actual.ai](https://app.actual.ai) and merge the pull request it opens, which writes the same two files for each accepted decision. Then see what the CLI read:

```bash
actual rules ls
```

## Running the checks

In Claude Code, the plugin runs them for you: `actual plan-check` on your agent's plan when it leaves plan mode, and `actual impl-check` on its changes at the end of every turn. To run them yourself, from inside the repository:

```bash
actual plan-check --plan-file plan.md
actual impl-check
```

Only a `conflicting` verdict exits non-zero, so a CI job that has to tell "checked and clean" from "could not check" should read the `status` field from `--json`. [Governance](HOW_IT_WORKS.md#governance) covers the other outcomes and how to override a rule.

## Commands

```bash
actual plan-check     # check a plan against the rules selected for it
actual impl-check     # check a git diff against the rules selected for it
actual check-override # human override for a rule plan-check/impl-check denied
actual rules          # list, index, select and brief rule documents under .actual/rules/
actual login          # sign in to your Actual AI account via browser OAuth
actual logout         # sign out and clear local credentials
actual whoami         # show the signed-in account and organization
actual adr            # write and check ADRs locally; list, create and publish decisions in Actual AI
actual adr-bot        # analyze repo & write AI context files
actual status         # check output file state (managed markers, staleness)
actual auth           # verify the configured AI runner is authenticated
actual advisor        # ask the Advisor an org-scoped architecture question
actual config show    # view current configuration
actual config set     # set a config value (e.g. actual config set runner anthropic-api)
actual config path    # print config file location
actual runners        # list available AI backend runners
actual models         # list known model names grouped by runner
actual cache clear    # clear local analysis and tailoring caches
actual version        # print the version and how to upgrade it (--check compares with the latest)
```

[ADR commands](ADR_COMMANDS.md) covers `adr`, and [adr-bot and the Advisor](ADR_BOT_AND_ADVISOR.md) covers `adr-bot`, `status` and `advisor`.

## Configuration

Config lives at `~/.actualai/actual/config.yaml` and is created automatically
on first run. All fields are optional — missing fields use sensible defaults.

### Config file keys

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `api_url` | string | `https://api-service.api.prod.actual.ai` | Actual API endpoint |
| `runner` | string | `claude-cli` | AI backend: `claude-cli`, `anthropic-api`, `openai-api`, `codex-cli`, `cursor-cli` |
| `model` | string | `claude-sonnet-4-6` (Claude) / `gpt-5.2` (OpenAI) | Model for tailoring |
| `output_format` | string | `claude-md` | Output format: `claude-md`, `agents-md`, `cursor-rules` |
| `anthropic_api_key` | string | — | Fallback Anthropic key (if `ANTHROPIC_API_KEY` env var not set) |
| `openai_api_key` | string | — | Fallback OpenAI key (if `OPENAI_API_KEY` env var not set) |
| `cursor_api_key` | string | — | Fallback Cursor key (if `CURSOR_API_KEY` env var not set) |
| `max_budget_usd` | float | — | Maximum budget per tailoring invocation (USD) |
| `max_turns` | integer | 10 | Max agentic turns per invocation (claude-cli only) |
| `max_tokens` | integer | 16384 | Max output tokens (anthropic-api only) |
| `batch_size` | integer | 15 | Number of ADRs per tailoring batch |
| `concurrency` | integer | 10 | Max concurrent projects during tailoring |
| `invocation_timeout_secs` | integer | 600 | Per-project tailoring timeout |
| `include_categories` | list | — | ADR categories to always include |
| `exclude_categories` | list | — | ADR categories to always exclude |
| `include_general` | boolean | — | Whether to include language-agnostic ADRs |
| `max_per_framework` | integer | — | Max ADRs per framework |
| `update_check.enabled` | boolean | `true` | Daily update notice, [automatic updates](UPDATE_CHECK.md#automatic-updates) and `actual version --check`, not the supported-version check (see [UPDATE_CHECK.md](UPDATE_CHECK.md#supported-versions)) |
| `telemetry.enabled` | boolean | `true` | Set to `false` to stop every telemetry event (see [PRIVACY.md](../PRIVACY.md)) |
| `telemetry.otlp_logs_endpoint` | string | `/v1/logs` on `api_url` | OTLP/HTTP logs URL for ADR context, use, breach and override events, check events and session-end events, used as-is with no redirects followed: HTTPS, or plain HTTP to localhost only. Unset, release builds send to the default and debug builds send nothing; turning telemetry off stops both. When it is at the address `actual advisor` uses (`ACTUAL_API_URL` when it's set, otherwise `https://api-service.api.prod.actual.ai`) and you're signed in, requests carry your sign-in (see [PRIVACY.md](../PRIVACY.md)) |
| `telemetry.otlp_file` | string | — | Absolute path of a local file each ADR, check and session-end event request is appended to (see [PRIVACY.md](../PRIVACY.md)) |

### Example config

```yaml
runner: anthropic-api
model: claude-sonnet-4-6
output_format: claude-md
max_budget_usd: 0.50
telemetry:
  enabled: false
```

### Environment variable overrides

| Variable | Effect |
|----------|--------|
| `ACTUAL_CONFIG` | Exact path to the config file |
| `ACTUAL_CONFIG_DIR` | Directory containing `config.yaml` |
| `ANTHROPIC_API_KEY` | Anthropic API key (overrides config file) |
| `OPENAI_API_KEY` | OpenAI API key (overrides config file) |
| `CURSOR_API_KEY` | Cursor API key (overrides config file) |
| `ACTUAL_NO_UPDATE_CHECK` | Set to any non-empty value to turn off the daily update notice, [automatic updates](UPDATE_CHECK.md#automatic-updates) and `actual version --check`; the [supported-version check](UPDATE_CHECK.md#supported-versions) still runs |
| `ACTUAL_NO_TELEMETRY` | Set to any non-empty value for the same effect as `telemetry.enabled: false`, for CI and one-off runs |
| `ACTUAL_OTLP_LOGS_ENDPOINT` | OTLP logs URL for ADR context, use, breach and override events, check events and session-end events (overrides config file) |
| `ACTUAL_OTLP_FILE` | Local file for ADR context, use, breach and override events, check events and session-end events (overrides config file) |
| `ACTUAL_TELEMETRY_DEBUG` | Set to `1` to log every telemetry event a run queues, sends or holds back, telemetry off included, under `~/.actualai/actual/telemetry-debug/` (see [PRIVACY.md](../PRIVACY.md#seeing-what-telemetry-sends)) |
