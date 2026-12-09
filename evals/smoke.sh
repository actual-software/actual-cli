#!/usr/bin/env bash
# Smoke-test the eval scripts without a model, a repository or a binary: every
# script compiles and answers --help, and run.sh parses. CI runs this.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fail=0
for f in "$HERE"/*.py; do
  name="$(basename "$f")"
  # -B and PYTHONDONTWRITEBYTECODE keep the checkout free of __pycache__.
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
exit "$fail"
