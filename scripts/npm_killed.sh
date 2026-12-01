#!/usr/bin/env bash
# Real npm stopped mid-install during `actual self-update --yes`:
#   npm_killed.sh <TERM|KILL>
# actual from the real npm package (0.17.0's, #985 build inside reporting
# 0.16.0), live registry latest 0.18.0. The npm process actual starts gets
# the signal 0.3 s after it appears. Records actual's message and exit status.
set -uo pipefail
O=/home/user/workspace/repo/.amp/in/orb-backup/cl
P=/home/user/workspace/proof
name=npm-killed-$1; C=$P/cl/$name
$O/home.sh $name $P/bin/actual-final npm >/dev/null
H=$C/home
pat="np""m install @actualai/actual@latest"
( HOME=$H PATH=$H/npm/bin:/usr/local/bin:/usr/bin:/bin ACTUAL_NO_TELEMETRY=1 \
  actual self-update --yes > $C/out.txt 2>&1; echo "actual exit status: $?" >> $C/out.txt ) &
A=$!
for _ in $(seq 1 400); do p=$(pgrep -f "$pat" | head -1); [ -n "$p" ] && break; sleep 0.05; done
sleep 0.3; echo "npm pid $p: $(ps -o args= -p $p | cut -c1-120)" > $C/facts.txt
kill -$1 $p; echo "sent SIG$1 at $(date -u +%T.%3N)" >> $C/facts.txt
wait $A
echo "after: $(HOME=$H $H/npm/bin/actual --version 2>&1); npm ls: $(npm ls -g --prefix $H/npm 2>/dev/null | grep actual)" >> $C/facts.txt
cat $C/facts.txt; echo ---; cat $C/out.txt
