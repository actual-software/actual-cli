# Contributing to Actual CLI

Thank you for your interest in contributing to Actual CLI. This document
covers the development workflow, coding standards, and how to submit changes.

## Start with a Prompt Request

The most useful contribution is a clear problem, so we ask you to open a
[Prompt Request](https://github.com/actual-software/actual-cli/issues/new?template=prompt_request.yml)
before you write code. A Prompt Request is an issue that says what's wrong or
missing and what should be true instead. You don't need to be a developer or
know how to write prompts. A prompt, a prototype branch, command output or a
failing test help, but none of them is required.

Here's what happens to it:

1. **Refine.** A maintainer reads it, reproduces or investigates it, and
   replies with what we found, a proposed scope and acceptance criteria. We
   settle the scope together in the issue. While that's open, the issue carries
   `status: needs refinement`.
2. **Approve.** A maintainer decides whether the change fits the CLI's
   direction. `status: approved` means yes. If it doesn't fit, we say why and
   close it.
3. **Implement.** Once the scope and criteria are settled, a maintainer adds
   `status: ready for agent`. Only then does a coding agent build it, working
   in our development environment under this repository's rules, tests and
   architecture decisions.
4. **Review.** The agent opens a pull request that links your issue and shows
   how each acceptance criterion was checked. A maintainer reviews it and
   decides whether to merge, as with any pull request.
5. **Credit.** The pull request names you, and its commits carry a
   `Co-authored-by` trailer with your GitHub account, so the change counts
   toward your profile even though you didn't write the code.

Bug reports follow the same steps; see [Reporting Bugs](#reporting-bugs).

We still accept pull requests. If you've already written a fix, open it, and
link the issue it solves if there is one;
[What happens to your pull request](#what-happens-to-your-pull-request) says
how we land it. For anything bigger than a small fix, a Prompt Request first
saves you building something we'd ask you to change. We're trying this way of
contributing for a couple of months and will revisit it based on how it goes.

## Getting Started

### Prerequisites

- **Rust** (stable toolchain) — install via [rustup](https://rustup.rs/):
  ```bash
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  ```
- **Clippy and rustfmt** — installed with the default Rust toolchain; add them if they're missing:
  ```bash
  rustup component add clippy rustfmt
  ```
- **Git** — for version control

### Building

```bash
# Debug build
cargo build

# Release build (with LTO + stripping)
cargo build --release
```

The binary is named `actual` and lives in `target/debug/actual` or
`target/release/actual`.

### Running the local build

Run the binary you built without installing it, or put `target/debug` first on your `PATH` for the session:

```bash
./target/debug/actual --version
export PATH="$PWD/target/debug:$PATH"
```

For a quick check against a real repository, `./target/debug/actual adr discover` lists its ADRs and writes nothing.

### Running Tests

```bash
# Unit tests only (fast, no external dependencies)
cargo test --workspace

# Unit tests + integration tests
cargo test --workspace --features integration
```

Integration tests are gated behind the `integration` feature flag. Without
it, only unit tests run. They start a mock HTTP server (`mockito`) and run the whole CLI pipeline end to end without calling the real API.

### Linting and Formatting

```bash
# Check formatting (must pass before committing)
cargo fmt --check

# Fix formatting
cargo fmt

# Run clippy (all warnings are errors)
cargo clippy -- -D warnings
```

The project uses default `rustfmt` and `clippy` settings — no custom
configuration files.

### Coverage

CI does not measure coverage. To measure it locally, run the command below from the repository root. It selects library tests and the integration tests listed below, excluding `tui_e2e` because its terminal interactions hang under coverage instrumentation. The exclusions also omit the interactive `cli/commands/login.rs` shell, whose logic is tested in the auth modules.

```bash
cargo install cargo-llvm-cov
cargo llvm-cov --lib \
  --test cli_test \
  --test integration_errors \
  --test integration_http_runners \
  --test integration_no_tailor \
  --test integration_smoke \
  --test integration_scope_index \
  --test integration_scope_select \
  --test integration_static_analyzer \
  --test integration_sync_modes \
  --test integration_tailor \
  --test lib_test \
  --test mint_token_cli \
  --ignore-filename-regex '(src/main\.rs|tests/|real_terminal\.rs|sync_kb_poller\.rs|tui/renderer\.rs|pty\.rs|session\.rs|test_support\.rs|cli/commands/login\.rs)' \
  --lcov --output-path lcov.info
```

After that run, this writes an HTML report of the same data, with the same exclusions, and opens it:

```bash
cargo llvm-cov report \
  --ignore-filename-regex '(src/main\.rs|tests/|real_terminal\.rs|sync_kb_poller\.rs|tui/renderer\.rs|pty\.rs|session\.rs|test_support\.rs|cli/commands/login\.rs)' \
  --html --open
```

### Judge eval

`evals/judge-eval.sh <runner> [runs] [--model <model>] [--effort <level>] [--pause <seconds>]` runs the conformance judge behind `plan-check` and `impl-check` on each case in `tests/fixtures/judge_corpus/`, 10 times by default, and prints how often it reached the expected verdict, with the spread of statuses and the median time. A conflict case passes at 9 of 10 runs that name its rule `conflicting`, and also shows how often the turn would have been blocked (`conflicting` or `requires_decision`); a pass case passes only when every run is `conforming`. `--effort` sets `ACTUAL_JUDGE_EFFORT` (claude-cli and codex-cli). A run stopped by the runner's usage limit counts as `rate_limited`, not as a miss; a case whose rate-limited runs could still decide it is incomplete, and `--pause` spaces the runs out to stay under that limit. It exits 0 when every case passes, 1 when one fails and 3 when none failed but some were incomplete. It needs that runner's credentials and spends tokens (about 3 minutes per runner), so CI doesn't run it: run it before changing a judge's model, effort or prompt. Add a case as a folder with `rules/`, `change.diff` and `expect` (`conflict <rule-id>` or `pass`), and give every conflict case a control that should pass.

### End-to-end tests

`scripts/e2e.sh` runs end-to-end tests against the real API, with a `CLAUDE_CODE_OAUTH_TOKEN` and a live API endpoint. The merge queue runs them, so run them locally only to debug a case that reproduces against the real API:

```bash
cargo build --release
CLAUDE_CODE_OAUTH_TOKEN=<token> \
ACTUAL_E2E_API_URL=<api-url> \
  scripts/e2e.sh ./target/release/actual
```

### Iterating quickly

- `cargo check` gives compiler feedback without a full build.
- `cargo test --workspace <name-fragment>` runs only the tests whose names contain the fragment.
- `cargo test --workspace --features integration -- --nocapture` shows `println!` and `tracing` output from tests.
- `RUST_LOG=debug ./target/debug/actual adr discover` turns on the binary's own tracing output.

## Project Structure

```
src/
├── analysis/      # Static code analysis (language detection, frameworks)
├── api/           # HTTP client for the Actual API
├── branding/      # CLI branding and terminal output
├── cli/           # Command definitions and argument parsing
├── config/        # Configuration loading and paths
├── generation/    # Output file generation (CLAUDE.md, AGENTS.md, etc.)
├── runner/        # AI provider runners (Anthropic, OpenAI, Claude Code, etc.)
├── tailoring/     # ADR tailoring via LLM
├── telemetry/     # Usage telemetry (see PRIVACY.md)
├── main.rs        # Entry point
├── lib.rs         # Library root
├── error.rs       # Error types
├── model_cache.rs # OpenAI/Anthropic model list caching
└── testutil.rs    # Shared test utilities
crates/
└── tui-test/      # TUI E2E testing library (PTY-based screenshot comparison)
tests/             # Integration tests
scripts/           # E2E and helper scripts
```

## Coding Standards

- Use `thiserror` for error types
- Use `tracing` for structured logging (not `println!`)
- Use `serde` for serialization
- Use `tokio` for the async runtime
- Prefer `anyhow::Result` in binary code, typed errors in library code
- Unit tests go in the same file as the code they test
  (`#[cfg(test)] mod tests`)
- Integration tests go in `tests/`

## Submitting Changes

1. **Fork the repository** and create a branch from `main`
2. **Make your changes** — keep commits focused and atomic
3. **Run the full check suite locally** before pushing:
   ```bash
   cargo fmt --check
   cargo clippy -- -D warnings
   cargo test --workspace --features integration
   ```
4. **Open a pull request** targeting `main`

### What happens in CI

Every PR runs these checks:

| Check | What it does |
|-------|-------------|
| **Lint** | `cargo fmt --check` + `cargo clippy -- -D warnings` |
| **Build** | Release builds for x86_64 and aarch64 Linux |
| **Test** | `cargo test --workspace --features integration` |

PRs enter a **merge queue** before landing on `main`. The merge queue also
runs live E2E tests against the real API.

### PR Guidelines

- Keep PRs small and focused — one logical change per PR
- Include tests for new functionality
- Update documentation if behavior changes
- Make sure all CI checks pass before requesting review

### What happens to your pull request

A maintainer reviews your pull request, reproduces the problem it fixes and may
ask you for changes. To land it, we open a pull request of our own that starts
at your exact commits and adds ours on top, such as a changelog line or a test.
Your commits keep you as their author, and our pull request's title and
description name you and the pull request it lands. Pull requests don't change
the version; a separate release pull request does that later.

The merge queue rebases commits onto `main`, so your commits land with new SHAs
and GitHub doesn't mark your pull request as merged. Once ours merges, we close
yours with a comment that links it and lists each of your commits' old and new
SHAs.

If `main` has moved and your branch conflicts with it, we'll ask you to rebase.
If we rebase it for you instead, we keep you as the author, change only the
conflicting lines and list them in our pull request's description.

For your commits to count toward your GitHub profile, their email has to be one
you've added under GitHub Settings → Emails.

## Reporting Bugs

Open a
[Bug report](https://github.com/actual-software/actual-cli/issues/new?template=bug_report.yml)
with:

- Steps to reproduce
- Expected vs actual behavior
- CLI version (`actual --version`)
- OS and architecture

## Security Vulnerabilities

Do **not** open a public issue for security vulnerabilities. See
[SECURITY.md](SECURITY.md) for reporting instructions.

## License

By contributing, you agree that your contributions will be licensed under
the [MIT License](LICENSE).
