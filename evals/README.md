# Rule-selection evals

Scripts that measure how well the CLI picks the ADR rules that govern a change,
on a real repository's merged pull requests. They use only the Python standard
library and drive the `actual` binary, `gh`, `git`, and the `claude` and `codex`
CLIs.

`actual rules eval` (in the binary) scores the scope index against a small
synthetic golden set in `tests/fixtures/scope_corpus`. These scripts do the same
on a real repository, and also cover stage-2 reranking, the plan and
implementation gates, and the hooks' briefs.

## Prerequisites

- Python 3.9 or later.
- An `actual` binary built from this branch (`cargo build`, then
  `--actual ./target/debug/actual`), or one on `PATH`. The scripts use
  `rules select --no-rank`, `plan-check --selection-only`,
  `impl-check --selection-only` and `rules brief`.
- `gh`, authenticated, with read access to the repository under test.
- A local clone of that repository, for its diffs (`--repo`).
- `claude` and `codex` on `PATH`. Labelling needs both: two judges from
  different providers decide which rules govern each PR.
- Optional: `LINEAR_API_KEY`, so a case's plan is the linked Linear issue
  rather than the PR title.

## Cost

Labelling and the arms call models, and the judge and e2e stages call them per
PR. Start with `--first 5`. Every stage caches its output under `--dir` and
skips work already done, so a run can be interrupted and resumed.

## Keep the data out of this repository

`--dir` holds the evaluated repository's PR titles, bodies, diffs, plans and
rules, and the model logs. Keep it outside this checkout
(`~/actual-eval/<repo>` in the examples) and do not commit or share it unless
that repository's owners agree.

## Quick start: `run.sh`

`evals/run.sh` chains the stages below with defaults, prints how many model
calls a stage makes before it makes them, and asks first.

    evals/run.sh check  --repo ~/repos/<repo>                 # tools and binary, free
    evals/run.sh golden --repo ~/repos/<repo> --first 10      # no model
    evals/run.sh label  --repo ~/repos/<repo> --first 10      # models; then settle splits
    evals/run.sh arms   --repo ~/repos/<repo> --first 10      # models
    evals/run.sh gates  --repo ~/repos/<repo> --first 10      # models for the pooling judge

`--dry-run` prints the commands and call counts and runs nothing. `--yes` skips
the prompt (required without a terminal). `--dir` defaults to
`~/actual-eval/<repo name>` and may not be inside this checkout. Anything after
`--` goes to the stage's main script. Adjudicating the judges' splits, comparing
a change before and after, and the other `gate-selection.py` stages stay manual;
the steps below show them.

## Pipeline

Run from the repository root. `D` is the working directory, `R` the clone.

1. **Build the golden set.** Freezes the repository's `.actual/rules` into
   `D/corpus`, takes its recent merged PRs, and writes cases with `expected`
   empty.

       python3 evals/golden-from-prs.py --repo R --limit 50 --out D

2. **Label it.** Pools candidate rules for each PR from several selectors, has
   two judges say which govern, and writes `golden.labelled.json`. A rule both
   judges call governing is a label; splits go to a person.

       python3 evals/label-golden.py --dir D --repo R --first 25

3. **Settle the splits.** Builds a local page, then merges your answers.

       python3 evals/adjudication-page.py --dir D
       open D/adjudicate.html
       # save adjudicated.jsonl into D, then:
       python3 evals/label-golden.py --dir D --repo R --stage merge --first 25

4. **Measure.** Any of these, against the labelled set:

       # selector arms: the index, stage-2 rerank on each model, a full-catalogue model
       python3 evals/compare-arms.py --dir D --repo R --actual ./target/debug/actual

       # what the plan and implementation gates hand their judge
       python3 evals/pool-gate-queries.py --dir D --repo R
       python3 evals/gate-selection.py --dir D --repo R --stage stage1

       # the read/write hook's briefs
       python3 evals/brief-replay.py --dir D --repo R

   With no `--arm`, it runs the index and the stage 2 the CLI ships, on each
   query a hook sends. The other arms are experiments, named with `--arm`. Arms
   that name a codex model use `ACTUAL_EVAL_CODEX_MODEL`, else codex's own
   configured model.

   Picks from a new arm that fall outside the labelled pool are judged and
   merged before scoring, so they are not counted wrong. See the docstring in
   `compare-arms.py`.

5. **Compare a change.** Run `gate-selection.py --stage e2e` with the old binary
   (`--tag .before`) and the new one (`--tag .after`), then:

       python3 evals/before-after.py --dir D --before .before --after .after

   It reports each metric before and after, the mean paired difference with a
   bootstrap 95% interval, and how many PRs got better, stayed the same or got
   worse.

   `conflict-page.py --dir D --serve` builds a page for settling the
   implementation gate's new conflicts by hand.

Every script documents its flags and stages in its docstring and `--help`.

## Checks

`evals/smoke.sh` compiles every script, runs each `--help`, and checks `run.sh`
parses and refuses a `--dir` inside the checkout. It needs no model, binary or
repository. CI runs it (`.github/workflows/evals.yml`) on pull requests that
touch `evals/`.

## Not yet done

- There is no shared example corpus yet, so every run starts by labelling a
  repository's PRs.
- Nothing runs a stage end to end in CI, since every stage needs a labelled
  corpus and model logins.
