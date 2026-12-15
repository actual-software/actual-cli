# Judge corpus

Cases for `scripts/judge-eval.sh`, which runs the conformance judge behind
`plan-check` and `impl-check` on each one several times with a chosen runner.

Each case is a folder: `rules/` (the rule files the judge reads), `change.diff`
(the change it judges) and `expect`, either `conflict <rule-id>` or `pass`.
Every case that expects a conflict should have a control beside it that
expects a pass, so a judge that blocks everything fails too.

- `mongo-vs-postgres`, `postgres-ok`: a one-line Spring Data repository on
  MongoDB, and the same one on Postgres, against "MUST: Services store
  relational data in Postgres." From
  [#1112](https://github.com/actual-software/actual-cli/issues/1112), reported
  by @saikumar040060, where the codex-cli judge passed the MongoDB one.
