#!/usr/bin/env bash
# judge-eval.sh - run the conformance judge on each case in
# tests/fixtures/judge_corpus/ several times with one runner, and say how often
# it reached the expected verdict.
#
#   evals/judge-eval.sh <runner> [runs] [--model <model>] [--effort <level>] [--pause <seconds>]
#
# --effort sets ACTUAL_JUDGE_EFFORT for the runs (claude-cli and codex-cli
# only, the runners that take an effort). --pause waits that many seconds
# between runs, to stay under a subscription's rate limit.
#
# A conflict case counts a run for `verdict` only when the judge returned
# `conflicting` for the expected rule, and for `blocked` when the check would
# have blocked the turn (`conflicting` or `requires_decision`). It passes at 9
# of 10 `verdict` runs, scaled to the number of runs. A pass case counts a run
# only when the judge returned `conforming`, and passes only when every run
# did. A run the runner's usage limit stopped is counted as `rate_limited`,
# not as a miss; a case with one and no failure yet is incomplete. Any other
# run that judged nothing (`not_checked`) is a miss.
#
# Exits 0 when every case passes, 1 when any fails, 3 when none failed but
# some were incomplete (rerun them with a longer --pause), and 2 on a usage
# error. Uses the `actual` on PATH, or $ACTUAL_BIN. Not run in CI: it needs
# model credentials and spends tokens (2 cases x 10 runs is about 3 minutes
# per runner).

set -euo pipefail

usage() {
  echo "usage: $0 <runner> [runs] [--model <model>] [--effort <level>] [--pause <seconds>]" >&2
  exit 2
}

case ${1:-} in
  -h | --help)
    sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
    exit 0
    ;;
  "" | -*) usage ;;
esac
runner=$1
shift
runs=10
if [ $# -gt 0 ] && [[ $1 =~ ^[0-9]+$ ]]; then
  runs=$1
  shift
fi
[ "$runs" -ge 1 ] || usage
model=()
pause=0
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case "$1" in
    --model) model=(--model "$2") ;;
    --effort)
      case "$runner" in
        claude-cli | codex-cli) ;;
        *)
          echo "--effort applies only to claude-cli and codex-cli" >&2
          usage
          ;;
      esac
      export ACTUAL_JUDGE_EFFORT="$2"
      ;;
    --pause)
      [[ $2 =~ ^[0-9]+$ ]] || usage
      pause=$2
      ;;
    *) usage ;;
  esac
  shift 2
done
# The level the runs ask for, from --effort or the environment, checked here so
# a typo fails before any run: the levels ACTUAL_JUDGE_EFFORT takes
# (JUDGE_EFFORTS in src/cli/commands/check_engine.rs). "default" is the CLI's
# own level for the runner.
level=$(tr -d '[:space:]' <<<"${ACTUAL_JUDGE_EFFORT:-}" | tr '[:upper:]' '[:lower:]')
case "$level" in
  "" | low | medium | high | xhigh | max) ;;
  *)
    echo "ACTUAL_JUDGE_EFFORT and --effort take low, medium, high, xhigh or max" >&2
    usage
    ;;
esac
effort=""
case "$runner" in
  claude-cli | codex-cli) effort=" effort ${level:-default}" ;;
esac

actual=${ACTUAL_BIN:-actual}
# Seconds with a fraction, on GNU and BSD alike (BSD `date` has no %N).
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
corpus=$(cd "$(dirname "$0")/../tests/fixtures/judge_corpus" && pwd)
failed=0
incomplete=0
first=1

# A run the runner's usage limit stopped: the phrases of `names_rate_limit` in
# src/error.rs, read as the CLI's not-checked notice reads them
# (`rate_limit_message` in src/cli/commands/conflict_copy.rs): only the text
# before "\nstderr:", where codex exec echoes the prompt. Read a --json reason
# instead if the CLI gains one (actual-cli#1222).
rate_limited='.status == "not_checked" and .reason == "check_failed"
  and ((.detail // "") | split("\nstderr:")[0] | ascii_downcase
       | test("too many requests|rate limit|rate-limit|ratelimit|hit your limit"))'

for case_dir in "$corpus"/*/; do
  name=$(basename "$case_dir")
  read -r want rule <"$case_dir/expect" || true
  hits=0
  blocked=0
  limited=0
  statuses=()
  times=()
  label=""
  for _ in $(seq "$runs"); do
    if [ "$first" = 1 ]; then first=0; else sleep "$pause"; fi
    start=$(now)
    # `${model[@]+...}`: bash before 4.4 (macOS's) calls an empty array unset.
    out=$(cd "$case_dir" && ACTUAL_NO_TELEMETRY=1 "$actual" impl-check \
      --diff-file change.diff --rules-dir rules --runner "$runner" ${model[@]+"${model[@]}"} \
      --no-rank --json 2>/dev/null || true)
    times+=("$(awk -v a="$start" -v b="$(now)" 'BEGIN {printf "%.1f", b - a}')")
    status=$(jq -r '.status // "no_output"' <<<"$out" 2>/dev/null || echo no_output)
    if jq -e "$rate_limited" <<<"$out" >/dev/null 2>&1; then
      status=rate_limited
      limited=$((limited + 1))
    fi
    statuses+=("$status")
    [ -z "$label" ] && label=$(jq -r '.runner // empty' <<<"$out" 2>/dev/null || true)
    case "$want" in
      conflict)
        jq -e --arg rule "$rule" \
          '.status == "conflicting" and any(.verdicts[]?; .rule_id == $rule and .verdict == "conflicting")' \
          <<<"$out" >/dev/null 2>&1 && hits=$((hits + 1))
        case "$status" in conflicting | requires_decision) blocked=$((blocked + 1)) ;; esac
        ;;
      pass)
        [ "$status" = "conforming" ] && hits=$((hits + 1))
        ;;
    esac
  done
  median=$(printf '%s\n' "${times[@]}" | sort -n | awk '{a[NR]=$1} END {printf "%.1f", a[int((NR+1)/2)]}')
  spread=$(printf '%s\n' "${statuses[@]}" | sort | uniq -c | awk '{printf "%s%d %s", sep, $1, $2; sep=", "}')
  # What the case would score if every rate-limited run had gone its way.
  best=$((hits + limited))
  if [ "$want" = conflict ]; then
    score="$hits/$runs conflict, blocked $blocked/$runs"
    passed=$([ $((hits * 10)) -ge $((runs * 9)) ] && echo 1 || echo 0)
    possible=$([ $((best * 10)) -ge $((runs * 9)) ] && echo 1 || echo 0)
  else
    score="$hits/$runs pass"
    passed=$([ "$hits" -eq "$runs" ] && echo 1 || echo 0)
    possible=$([ "$best" -eq "$runs" ] && echo 1 || echo 0)
  fi
  result=""
  if [ "$passed" = 0 ] && [ "$possible" = 1 ]; then
    result=", incomplete: $limited rate-limited, rerun with a longer --pause"
    incomplete=1
  elif [ "$passed" = 0 ]; then
    failed=1
  fi
  printf '%s %s%s: %s (%s), median %s s%s\n' \
    "$name" "${label:-$runner}" "$effort" "$score" "$spread" "$median" "$result"
done

if [ "$failed" = 1 ]; then exit 1; fi
if [ "$incomplete" = 1 ]; then exit 3; fi
exit 0
