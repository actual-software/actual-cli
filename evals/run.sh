#!/usr/bin/env bash
# Run the rule-selection evals with sensible defaults, and say what a stage will
# cost before it spends anything. See evals/README.md for what each stage is.
#
#   evals/run.sh <stage> --repo PATH [options] [-- passthrough args]
#
# Stages (run in this order; `check` is free):
#   synthetic build the bundled synthetic corpus: no repository, no labelling
#            cost; the arms and gates stages can then run on it with --synthetic
#   check    are the tools there, and can the binary run what the scripts need
#   golden   freeze the repo's rules and turn its merged PRs into cases (no model)
#   label    pool candidate rules and have two judges label them (models)
#   arms     score the selector arms on the labelled cases (models)
#   gates    pool the gates' own queries, then measure stage 1 on them (models
#            for the pooling's judge step only; stage 1 itself uses none)
#
# Options:
#   --repo PATH     local clone of the repository under test (required, except
#                   with --synthetic)
#   --synthetic     use the synthetic corpus: --dir defaults to
#                   ~/actual-eval/synthetic, the repository is its repo/, and
#                   --first defaults to all 21 cases
#   --dir PATH      working directory (default: ~/actual-eval/<repo name>);
#                   keep it outside this checkout, it holds the repo's PR text
#   --actual PATH   actual binary (default: ./target/debug/actual, else on PATH)
#   --first N       cases to use (default 10; the scripts' own default is 25)
#   --dry-run       print the commands and the model calls they would make
#   --yes           do not ask before a stage that calls models
#   --              pass what follows to the stage's main script
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(dirname "$HERE")"

usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'; }
die() { echo "error: $*" >&2; exit 1; }

stage="${1:-}"
[ -n "$stage" ] || { usage; exit 2; }
case "$stage" in -h|--help|help) usage; exit 0 ;; esac
shift

repo="" dir="" actual="" first="" synthetic=0 dry=0 yes=0 extra=()
while [ $# -gt 0 ]; do
  case "$1" in
    --repo) repo="${2:?--repo needs a path}"; shift 2 ;;
    --dir) dir="${2:?--dir needs a path}"; shift 2 ;;
    --actual) actual="${2:?--actual needs a path}"; shift 2 ;;
    --first) first="${2:?--first needs a number}"; shift 2 ;;
    --synthetic) synthetic=1; shift ;;
    --dry-run) dry=1; shift ;;
    --yes) yes=1; shift ;;
    --) shift; extra=("$@"); break ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option: $1" ;;
  esac
done

if [ "$stage" = synthetic ]; then synthetic=1; fi
if [ "$synthetic" = 1 ]; then
  [ -z "$repo" ] || die "--repo and --synthetic are exclusive: the synthetic corpus brings its own repository"
  dir="${dir:-$HOME/actual-eval/synthetic}"
  dir="${dir/#\~/$HOME}"
  repo="$dir/repo"
  first="${first:-21}"
else
  [ -n "$repo" ] || die "--repo is required (or --synthetic)"
  repo="$(cd "${repo/#\~/$HOME}" 2>/dev/null && pwd)" || die "--repo is not a directory"
  dir="${dir:-$HOME/actual-eval/$(basename "$repo")}"
  dir="${dir/#\~/$HOME}"
  first="${first:-10}"
fi
realpath_of() { python3 -I -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$1"; }
dir="$(realpath_of "$dir")"
case "$dir" in "$(realpath_of "$ROOT")"|"$(realpath_of "$ROOT")"/*) die "--dir is inside this checkout; it holds another repository's PR text" ;; esac
if [ -z "$actual" ]; then
  if [ -x "$ROOT/target/debug/actual" ]; then actual="$ROOT/target/debug/actual"
  else actual="$(command -v actual || true)"; fi
fi
case "$first" in ''|*[!0-9]*) die "--first must be a number" ;; esac


# Print a command; run it unless --dry-run.
run() {
  printf '+'; printf ' %q' "$@"; printf '\n'
  [ "$dry" = 1 ] || "$@"
}

need() { command -v "$1" >/dev/null 2>&1 || die "$1 is not on PATH ($2)"; }

# Say how many model calls a stage makes and ask before making them.
confirm() {
  echo "model calls: $1"
  echo "  (calls, not dollars; each is a claude or codex turn on your own login)"
  [ "$dry" = 1 ] || [ "$yes" = 1 ] && return 0
  [ -t 0 ] || die "this stage calls models; pass --yes to run it without a prompt"
  printf 'continue? [y/N] '; read -r ans
  case "$ans" in y|Y|yes) ;; *) die "stopped" ;; esac
}

rule_count() {
  if [ -d "$dir/corpus/.actual/rules" ]; then
    find "$dir/corpus/.actual/rules" -type f | wc -l | tr -d ' '
  else echo 0; fi
}

ceil_div() { echo $(( ($1 + $2 - 1) / $2 )); }

# The model CLIs, for a stage that calls models.
need_judges() {
  need claude "one of the two labelling judges"
  need codex "the other labelling judge"
}

# What every stage needs; a real repository also needs gh for its PRs.
stage_check() {
  need python3 "the scripts use only the standard library"
  need git "needed to freeze the rules and read diffs"
  [ "$synthetic" = 1 ] || need gh "authenticate with gh auth login"
  [ -n "$actual" ] && [ -x "$actual" ] || die "no actual binary: build one (cargo build) or pass --actual"
  flag_in() { "$actual" "${@:2}" --help 2>&1 | grep -q -- "$1" \
    || die "$actual lacks $1 on \`${*:2}\`: build from this branch (cargo build)"; }
  flag_in --no-rank rules select
  flag_in --selection-only plan-check
  flag_in --selection-only impl-check
  flag_in --claude-hook rules brief
  [ -n "${LINEAR_API_KEY:-}" ] || echo "note: LINEAR_API_KEY is not set; plans fall back to PR titles"
  echo "ok: tools found; binary $actual"
}

stage_synthetic() {
  need python3 "the build uses only the standard library"
  need git "the build makes a small repository"
  run python3 -I "$HERE/synthetic/build.py" --out "$dir"
  echo "next: evals/run.sh arms --synthetic   (--dry-run first to see the cost)"
}

stage_golden() {
  [ "$synthetic" = 0 ] || die "the synthetic corpus is built by the synthetic stage, not golden"
  stage_check
  run python3 -I "$HERE/golden-from-prs.py" --repo "$repo" --limit "$first" --out "$dir" ${extra[@]+"${extra[@]}"}
}

stage_label() {
  [ "$synthetic" = 0 ] || die "the synthetic corpus is already labelled; run arms or gates"
  stage_check
  need_judges
  local rules chunk=40 pool=200 scan pooled
  rules="$(rule_count)"
  if [ "$rules" = 0 ]; then rules=100; echo "note: no frozen rules in $dir yet; assuming 100 for the estimate"; fi
  scan="$(ceil_div "$rules" "$chunk")"; pooled="$(ceil_div "$pool" "$chunk")"
  confirm "up to $(( first * 2 * (scan + pooled) )) ($first PRs x 2 judges x ($scan scan + up to $pooled judge chunks of $chunk rules))"
  run python3 -I "$HERE/label-golden.py" --dir "$dir" --repo "$repo" --actual "$actual" --first "$first" ${extra[@]+"${extra[@]}"}
  echo "next: settle the judges' splits (evals/adjudication-page.py), then re-run label-golden.py --stage merge"
}

stage_arms() {
  stage_check
  [ "$dry" = 1 ] || need_judges
  [ -f "$dir/golden.labelled.json" ] || [ "$dry" = 1 ] || die "no $dir/golden.labelled.json: run the label stage and merge first"
  # The default arms: three index arms (no model) and six stage-2 arms that call a model once per case.
  confirm "up to $(( first * 6 )) ($first PRs x 6 default arms that call a model; the index arms need none)"
  run python3 -I "$HERE/compare-arms.py" --dir "$dir" --repo "$repo" --actual "$actual" --first "$first" ${extra[@]+"${extra[@]}"}
}

stage_gates() {
  stage_check
  [ "$synthetic" = 1 ] || [ "$dry" = 1 ] || need_judges
  [ -f "$dir/golden.labelled.json" ] || [ "$dry" = 1 ] || die "no $dir/golden.labelled.json: run the label stage and merge first"
  if [ "$synthetic" = 0 ]; then
    run python3 -I "$HERE/pool-gate-queries.py" --dir "$dir" --repo "$repo" --actual "$actual" --first "$first"
    confirm "up to $(( first * 2 * 5 )) to judge the new pairs, then none for stage 1"
    run python3 -I "$HERE/label-golden.py" --dir "$dir" --repo "$repo" --actual "$actual" --first "$first" --stage judge
    run python3 -I "$HERE/label-golden.py" --dir "$dir" --repo "$repo" --actual "$actual" --first "$first" --stage merge
  else
    echo "synthetic corpus: every (case, rule) pair is already labelled, so nothing to pool or judge"
  fi
  run python3 -I "$HERE/gate-selection.py" --dir "$dir" --repo "$repo" --actual "$actual" --first "$first" --stage stage1 ${extra[@]+"${extra[@]}"}
}

case "$stage" in
  check) stage_check; [ "$synthetic" = 1 ] || need_judges ;;
  synthetic) stage_synthetic ;;
  golden) stage_golden ;;
  label) stage_label ;;
  arms) stage_arms ;;
  gates) stage_gates ;;
  *) usage; die "unknown stage: $stage" ;;
esac
