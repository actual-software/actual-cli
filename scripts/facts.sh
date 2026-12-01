#!/usr/bin/env bash
# State facts for a case: facts.sh <case> <heading>  (appends to <case>/facts.txt)
C=/home/user/workspace/proof/cl/$1; source $C/env
{ echo "=== $2 ($(date -u +%FT%TZ))"
  echo "claude plugin list: $(claude plugin list --json 2>/dev/null | python3 -c 'import json,sys; print([(p["id"],p["version"],p["enabled"]) for p in json.load(sys.stdin)])')"
  echo "actual --version (PATH): $(actual --version 2>&1)"
  for f in $HOME/.actualai/actual/*.stamp; do [ -e "$f" ] && echo "stamp $(basename $f): $(cat $f)"; done
  echo "registry stand-in: $(curl -s http://127.0.0.1:8766/tags)"
} | tee -a $C/facts.txt
