# Instructions for coding agents

This repository is the Actual CLI, the `actual` binary, written in Rust: the code is in `src/`, and `crates/` holds the TUI test library and the release-signing tool. The documentation for the CLI and the Actual.AI Plugin is at [docs.actual.ai](https://docs.actual.ai). Its [llms.txt](https://docs.actual.ai/llms.txt) lists every page, and each page also serves its markdown at its address with `.md` added.

- The repository's architecture decisions are in [`docs/adr/`](docs/adr/), and the rule files the plugin's checks read are in `.actual/rules/`. Two apply to most changes: [document every user-facing change on docs.actual.ai](docs/adr/01da20f8-3923-4a2e-bd3f-1449f44f1fbf-document-every-user-facing-change-on-docs-actual-ai.md) and [account for telemetry on every user-facing command path](docs/adr/c0af831b-64e7-4dcc-9750-f7866e0686b5-account-for-telemetry-on-every-user-facing-command-path.md).
- [CONTRIBUTING.md](CONTRIBUTING.md) covers building, testing, the checks CI runs and how to submit a change.
