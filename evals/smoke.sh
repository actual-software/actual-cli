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
