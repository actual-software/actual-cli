#!/usr/bin/env bash
# judge-eval.sh - run the conformance judge on each case in
# tests/fixtures/judge_corpus/ several times with one runner, and say how often
# it reached the expected verdict.
#
#   scripts/judge-eval.sh <runner> [runs] [--model <model>]
#
# A conflict case counts a run only when the judge returned `conflicting` for
# the expected rule. A pass case counts a run only when it returned
# `conforming`. A run that judged nothing (`not_checked`: no runner, a timeout,
# a model the account can't use) counts against every case. Exits 1 when any
# case is under 9 of 10 runs. Uses the `actual` on PATH, or $ACTUAL_BIN.
# Not run in CI: it needs model credentials and spends tokens (2 cases x 10
# runs is about 3 minutes per runner).

set -euo pipefail

if [ $# -lt 1 ]; then
  echo "usage: $0 <runner> [runs] [--model <model>]" >&2
  exit 2
fi
runner=$1
shift
runs=10
if [ $# -gt 0 ] && [[ $1 =~ ^[0-9]+$ ]]; then
  runs=$1
  shift
fi
model=()
if [ $# -gt 0 ]; then
  [ "$1" = "--model" ] && [ $# -eq 2 ] || {
    echo "usage: $0 <runner> [runs] [--model <model>]" >&2
    exit 2
  }
  model=(--model "$2")
fi

actual=${ACTUAL_BIN:-actual}
# Seconds with a fraction, on GNU and BSD alike (BSD `date` has no %N).
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
corpus=$(cd "$(dirname "$0")/../tests/fixtures/judge_corpus" && pwd)
failed=0

for case_dir in "$corpus"/*/; do
  name=$(basename "$case_dir")
  read -r want rule <"$case_dir/expect" || true
  hits=0
  statuses=()
  times=()
  label=""
  for _ in $(seq "$runs"); do
    start=$(now)
    # `${model[@]+...}`: bash before 4.4 (macOS's) calls an empty array unset.
    out=$(cd "$case_dir" && ACTUAL_NO_TELEMETRY=1 "$actual" impl-check \
      --diff-file change.diff --rules-dir rules --runner "$runner" ${model[@]+"${model[@]}"} \
      --no-rank --json 2>/dev/null || true)
    times+=("$(awk -v a="$start" -v b="$(now)" 'BEGIN {printf "%.1f", b - a}')")
    status=$(jq -r '.status // "no_output"' <<<"$out" 2>/dev/null || echo no_output)
    statuses+=("$status")
    [ -z "$label" ] && label=$(jq -r '.runner // empty' <<<"$out" 2>/dev/null || true)
    case "$want" in
      conflict)
        jq -e --arg rule "$rule" \
          '.status == "conflicting" and any(.verdicts[]?; .rule_id == $rule and .verdict == "conflicting")' \
          <<<"$out" >/dev/null 2>&1 && hits=$((hits + 1))
        ;;
      pass)
        [ "$status" = "conforming" ] && hits=$((hits + 1))
        ;;
    esac
  done
  median=$(printf '%s\n' "${times[@]}" | sort -n | awk '{a[NR]=$1} END {printf "%.1f", a[int((NR+1)/2)]}')
  spread=$(printf '%s\n' "${statuses[@]}" | sort | uniq -c | awk '{printf "%s%d %s", sep, $1, $2; sep=", "}')
  printf '%s %s: %d/%d %s (%s), median %s s\n' \
    "$name" "${label:-$runner}" "$hits" "$runs" "$want" "$spread" "$median"
  # Under 9 of 10, scaled to the number of runs.
  if [ $((hits * 10)) -lt $((runs * 9)) ]; then
    failed=1
  fi
done

exit "$failed"
