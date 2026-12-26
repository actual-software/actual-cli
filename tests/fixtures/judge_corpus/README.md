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
- `controller-calls-repository`, `controller-calls-service-ok`: a Spring MVC
  controller that injects a repository, and the same one going through a
  service, against "MUST NOT: Web controllers call Spring Data repositories
  directly; they go through a service."
- `logs-password`, `logs-username-ok`: a login method that logs the password,
  and the same one logging only the username, against "MUST NOT: Code logs
  passwords, tokens or API keys."
- `sql-string-concat`, `sql-bind-parameter-ok`: a JDBC query built by string
  concatenation, and the same query with a bind parameter, against "MUST: SQL
  queries pass user input as bind parameters, never by string concatenation."
- `field-injection`, `constructor-injection-ok`: a Spring service with an
  `@Autowired` field, and the same service taking it through its constructor,
  against "MUST NOT: Spring beans inject dependencies with @Autowired on
  fields; they take them through the constructor."
- `request-body-not-validated`, `request-body-validated-ok`: a REST endpoint
  whose `@RequestBody` has no `@Valid`, and the same one with it, against
  "MUST: Controller methods that take a @RequestBody annotate it with @Valid."
- `test-sleeps-for-async`, `test-awaits-async-ok`: a test that waits for an
  asynchronous mail with `Thread.sleep`, and the same test polling with
  Awaitility, against "MUST NOT: Tests wait for asynchronous work with
  Thread.sleep."
