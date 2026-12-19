#!/usr/bin/env bash
# Smoke-test the eval scripts without a model, a repository or a binary: every
# script compiles and answers --help, and run.sh parses. CI runs this.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fail=0
for f in "$HERE"/*.py; do
  name="$(basename "$f")"
  # -B keeps the checkout free of __pycache__.
  if python3 -I -B -c 'import ast,sys; ast.parse(open(sys.argv[1]).read())' "$f" \
     && python3 -I -B "$f" --help >/dev/null 2>&1; then
    echo "ok   $name"
  else
    echo "FAIL $name" >&2; fail=1
  fi
done
bash -n "$HERE/run.sh" && "$HERE/run.sh" --help >/dev/null && echo "ok   run.sh" || { echo "FAIL run.sh" >&2; fail=1; }
# run.sh must refuse to spend model calls without a terminal or --yes, and must
# refuse a working directory inside the checkout.
if out="$("$HERE/run.sh" label --repo "$HERE/.." --dir "$HERE/../x" --dry-run 2>&1)"; then
  echo "FAIL run.sh accepted a --dir inside the checkout" >&2; fail=1
elif echo "$out" | grep -q "inside this checkout"; then
  echo "ok   run.sh rejects --dir inside the checkout"
else
  echo "FAIL run.sh did not give the --dir error: $out" >&2; fail=1
fi
# The same guard on a relative --dir, which used to slip past it.
if out="$(cd "$HERE/.." && "$HERE/run.sh" label --repo . --dir x --dry-run 2>&1)"; then
  echo "FAIL run.sh accepted a relative --dir inside the checkout" >&2; fail=1
elif echo "$out" | grep -q "inside this checkout"; then
  echo "ok   run.sh rejects a relative --dir inside the checkout"
else
  echo "FAIL run.sh did not give the --dir error for a relative path: $out" >&2; fail=1
fi
# A dry run on the synthetic corpus needs no gh and no model CLI. A stub binary
# that names every flag run.sh probes for stands in for actual.
stub="$(mktemp -d)"
printf '#!/bin/sh\necho "--no-rank --selection-only --claude-hook"\n' >"$stub/actual"
chmod +x "$stub/actual"
for stage in arms gates; do
  if env PATH="$(dirname "$(command -v python3)"):$(dirname "$(command -v git)"):/usr/bin:/bin" \
     "$HERE/run.sh" "$stage" --synthetic --dir "$stub/syn" --actual "$stub/actual" --dry-run --yes >/dev/null 2>&1; then
    echo "ok   run.sh $stage --synthetic --dry-run without gh or model CLIs"
  else
    echo "FAIL run.sh $stage --synthetic --dry-run needs gh or a model CLI" >&2; fail=1
  fi
done
rm -rf "$stub"
# judge-eval.sh parses, refuses bad options before any run, and scores a stub
# `actual`'s --json answers: STUB says how it answers each case in the corpus.
bash -n "$HERE/judge-eval.sh" && "$HERE/judge-eval.sh" --help >/dev/null \
  && echo "ok   judge-eval.sh parses and answers --help" || { echo "FAIL judge-eval.sh --help" >&2; fail=1; }
for bad in "claude-cli --pause abc" "claude-cli --effort" "claude-cli --effort fast" "anthropic-api --effort high" "claude-cli 0"; do
  # shellcheck disable=SC2086
  if ACTUAL_BIN=false "$HERE/judge-eval.sh" $bad >/dev/null 2>&1; then rc=0; else rc=$?; fi
  [ "$rc" = 2 ] && echo "ok   judge-eval.sh $bad is a usage error" \
    || { echo "FAIL judge-eval.sh $bad exited $rc, not 2" >&2; fail=1; }
done
if ACTUAL_JUDGE_EFFORT=fast ACTUAL_BIN=false "$HERE/judge-eval.sh" claude-cli 1 >/dev/null 2>&1; then rc=0; else rc=$?; fi
[ "$rc" = 2 ] && echo "ok   judge-eval.sh refuses ACTUAL_JUDGE_EFFORT=fast" \
  || { echo "FAIL judge-eval.sh ACTUAL_JUDGE_EFFORT=fast exited $rc, not 2" >&2; fail=1; }
stub="$(mktemp -d)"
cat >"$stub/actual" <<'SH'
#!/usr/bin/env bash
# Answers impl-check --json for the case in the current directory. "missthenlimit"
# answers the first run of a case with a miss and every later one rate-limited.
read -r want rule <expect
mode=$STUB
if [ "$STUB" = missthenlimit ]; then
  seen="$STUB_DIR/$(basename "$PWD")"
  if [ -e "$seen" ]; then mode=limit; else touch "$seen"; mode=miss; fi
fi
case "$mode:$want" in
  miss:*) echo '{"status":"requires_decision","runner":"claude-cli (stub)","verdicts":[]}' ;;
  right:conflict) printf '{"status":"conflicting","runner":"claude-cli (stub)","verdicts":[{"rule_id":"%s","verdict":"conflicting"}]}\n' "$rule" ;;
  decide:conflict) printf '{"status":"requires_decision","runner":"claude-cli (stub)","verdicts":[{"rule_id":"%s","verdict":"requires_decision"}]}\n' "$rule" ;;
  right:pass | decide:pass) echo '{"status":"conforming","runner":"claude-cli (stub)","verdicts":[]}' ;;
  limit:*) echo '{"status":"not_checked","reason":"check_failed","detail":"Runner failed: Claude Code returned an error: You'"'"'ve hit your limit · resets 7pm\nstderr: "}' ;;
  echo:*) echo '{"status":"not_checked","reason":"check_failed","detail":"Runner failed: Codex CLI exited with code 1: 401 Unauthorized\nstderr: +class RateLimiter: 429 Too Many Requests"}' ;;
esac
SH
chmod +x "$stub/actual"
# STUB, the exit code wanted, and text the output must hold.
while IFS='|' read -r mode want_rc expect_text; do
  out="$(STUB=$mode STUB_DIR="$stub" ACTUAL_BIN="$stub/actual" "$HERE/judge-eval.sh" claude-cli 2 --effort Medium --pause 0 2>&1)" && rc=0 || rc=$?
  if [ "$rc" = "$want_rc" ] && grep -qF -- "$expect_text" <<<"$out"; then
    echo "ok   judge-eval.sh scores $mode (exit $rc)"
  else
    echo "FAIL judge-eval.sh scores $mode: exit $rc, want $want_rc and \"$expect_text\":" >&2
    echo "$out" >&2; fail=1
  fi
done <<'CASES'
right|0|mongo-vs-postgres claude-cli (stub) effort medium: 2/2 conflict, blocked 2/2
decide|1|0/2 conflict, blocked 2/2 (2 requires_decision)
limit|3|incomplete: 2 rate-limited
echo|1|0/2 pass (2 not_checked)
missthenlimit|1|0/2 pass (1 rate_limited, 1 requires_decision), median
CASES
rm -rf "$stub"
# The synthetic corpus builds, and what it builds is consistent: every case has a
# non-empty diff, every (case, rule) pair is labelled, and the labels name only
# rules that exist.
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
if python3 -I -B "$HERE/synthetic/build.py" --out "$tmp/syn" >/dev/null \
   && python3 -I -B - "$tmp/syn" <<'PY'
import json, os, subprocess, sys
d = sys.argv[1]
cases = [json.loads(l) for l in open(os.path.join(d, "cases.jsonl"))]
rules = {n[:-3] for n in os.listdir(os.path.join(d, "corpus/.actual/rules")) if n.endswith(".md")}
labels = [json.loads(l) for l in open(os.path.join(d, "labels.jsonl"))]
golden = json.load(open(os.path.join(d, "golden.labelled.json")))
assert len(labels) == len(cases) * len(rules), "labels are not complete"
assert {r["slug"] for r in labels} == rules, "labels name an unknown rule"
assert any(not g["expected"] for g in golden) and any(g["expected"] for g in golden), \
    "need governed and ungoverned cases"
for c in cases:
    diff = subprocess.run(["git", "diff", f"{c['merge_commit']}^1", c["merge_commit"]],
                          cwd=os.path.join(d, "repo"), capture_output=True, text=True, check=True).stdout
    assert diff.strip(), f"{c['name']}: empty diff"
PY
then echo "ok   synthetic corpus builds and is consistent"
else echo "FAIL synthetic corpus" >&2; fail=1; fi
exit "$fail"
