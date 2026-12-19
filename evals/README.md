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

## Try it without a repository: the synthetic corpus

`evals/synthetic/` builds a complete working directory with no repository, no
`gh` and no labelling cost. It is 21 pull requests against a small git
repository, scored against the 42 rules in `tests/fixtures/scope_corpus`. 19
PRs are governed by one or more rules and 2 are governed by none. The labels
come from `tests/fixtures/scope_corpus/golden.json` (the same set the Rust tests
hold the index to) and cover every (PR, rule) pair, so no pick is left unjudged.

    evals/run.sh synthetic                        # builds ~/actual-eval/synthetic
    evals/run.sh arms  --synthetic --dry-run      # the cost of the default arms
    evals/run.sh gates --synthetic --yes          # stage 1 only, no model

The index arms need no model, so this runs offline:

    python3 evals/compare-arms.py --dir ~/actual-eval/synthetic \
        --repo ~/actual-eval/synthetic/repo --actual ./target/debug/actual \
        --arm index --arm diff-index --arm body-index

Read the results as a regression check, not a benchmark. The corpus is small and
easy: the index already finds every governing rule in its top 5, so a change can
only show up as a loss. Use your own corpus (below) to measure improvement.

`evals/synthetic/cases.py` holds the PRs; add a case there (and its rules to
the fixture, with its expected rules in `golden.json`) to extend it.

## Use your own corpus

Every script reads one working directory (`--dir`) and, for diffs, a git
repository (`--repo`). `golden-from-prs.py` and `label-golden.py` build the
directory from a real repository's PRs. To bring a corpus from anywhere else,
supply these:

| File | What it holds |
| --- | --- |
| `corpus/.actual/rules/*.md` | the frozen rule set; `corpus/` is passed to the binary as `--repo` |
| `cases.jsonl` | one JSON object per PR: `name`, `number`, `title`, `body`, `paths`, `plan`, `base_commit`, `merge_commit` |
| `golden.labelled.json` | `[{name, plan, paths, expected}]`, `expected` the slugs of the rules that govern the case; `[]` for a change nothing governs |
| `labels.jsonl` | `{case, slug, label}` for each pair judged, `label` one of `governs`, `not-governs`, `split` or `unjudged`; a pair absent here or `unjudged` is not counted wrong |
| `pool.jsonl` | `{case, slug, sources}` for each pair in the labelled pool |

`--repo` must be a git repository in which `<merge_commit>^1..<merge_commit>` is
each PR's diff. `evals/synthetic/build.py` is a worked example of writing all of
these without GitHub. Check a directory by running
`compare-arms.py --arm index --arm diff-index`: it needs no model.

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

## Judge eval

`judge-eval.sh` measures the judge itself rather than selection: it runs
`impl-check` on each case in `tests/fixtures/judge_corpus/` several times with
one runner and scores the verdicts. CONTRIBUTING.md's "Judge eval" section has
its options and exit codes.

## Checks

`evals/smoke.sh` compiles every script, runs each `--help`, and checks `run.sh`
parses and refuses a `--dir` inside the checkout. It also checks
`judge-eval.sh` refuses bad options and scores a stub `actual`'s answers. It
needs no model, binary or repository. CI runs it
(`.github/workflows/evals.yml`) on pull requests that touch `evals/` or either
corpus.

## Not yet done

- The synthetic corpus is small and easy for the index. A harder one needs
  more near-miss rules and PRs that touch several decisions at once.
- CI checks the scripts parse and the synthetic corpus builds. It does not run
  the arms: that needs an `actual` binary, and the model arms need logins.
