#!/usr/bin/env bash
# Linux: a real npm reinstall window during a live Claude Code turn.
# actual installed with the real npm (0.17.0's package, #985 build inside,
# reporting 0.16.0), plugin 2.0.1. The session starts with nothing due. While
# Claude makes 12 tool calls (each fires the plugin's hooks), a second
# terminal runs `actual self-update --yes` with the registry saying 0.18.0:
# the real `npm install -g --prefix … @actualai/actual@latest` replaces the
# package mid-turn. No logging shim here: during the window the package's
# own bin link is briefly gone, and a shim would fail where the hook would not.
set -uo pipefail
O=/home/user/workspace/repo/.amp/in/orb-backup/cl
P=/home/user/workspace/proof
name=npm-window; C=$P/cl/$name
tags() { printf '%s' "$1" > $P/vg/tags/tags.json; }
tags '{"latest":"0.16.0"}'
$O/mkt.sh point t201 >/dev/null; $O/home.sh $name $P/bin/actual-final npm >/dev/null
sed -i "s#^export PATH=.*#export PATH=$C/home/npm/bin:/home/user/.local/bin:/usr/local/bin:/usr/bin:/bin#" $C/env
( source $C/env
  claude plugin marketplace add http://127.0.0.1:8765/cl-skill.git >/dev/null 2>&1
  claude plugin install actual-cli@actual-cli-skills >/dev/null 2>&1 )
log() { echo "$*" | tee -a $C/facts.txt; }
log "before: $(source $C/env; actual --version); npm ls: $(source $C/env; npm ls -g --prefix $C/home/npm 2>/dev/null | grep actual)"
S=clp T=w1; tmux -L $S kill-session -t $T 2>/dev/null
tmux -L $S new-session -d -s $T -x 150 -y 42 "bash -c \"source $C/env; cd $C/repo; exec asciinema rec -q --overwrite -c claude $C/w1.cast\""
pane() { tmux -L $S capture-pane -p -t $T 2>/dev/null; }
settle() { local q=0 t=0; while [ $t -lt $1 ]; do sleep 1; t=$((t+1));
  if pane | grep -qE 'esc to interrupt|Running [A-Za-z]+ hook'; then q=0; else q=$((q+1)); fi
  [ $q -ge 3 ] && return 0; done; }
sleep 4; settle 60
log "session started $(date -u +%T.%3N)"
tmux -L $S send-keys -t $T -l "Do these one at a time, one tool call each, and do not batch them: 12 times in a row, run the shell command 'sleep 1; cat README.md'. Then run actual --version and tell me what it printed."; sleep 0.5
tmux -L $S send-keys -t $T Enter
sleep 8
tags '{"latest":"0.18.0"}'
log "self-update started $(date -u +%T.%3N)"
( source $C/env; cd $C/repo; actual self-update --yes > $C/self-update.out 2>&1
  echo "exit=$? at $(date -u +%T.%3N)" >> $C/self-update.out ) &
SU=$!
sleep 3; settle 300; wait $SU
log "self-update ended: $(tail -1 $C/self-update.out)"
$O/shot.sh $S $T $C/w1.png "Linux: actual self-update --yes (real npm 0.16.0 -> 0.18.0) during a live Claude Code turn, #985 $(cut -c1-7 $P/final/.head)" >/dev/null
tmux -L $S send-keys -t $T -l "/exit"; sleep 0.5; tmux -L $S send-keys -t $T Enter
for _ in $(seq 1 20); do tmux -L $S has-session -t $T 2>/dev/null || break; sleep 1; done
tmux -L $S kill-session -t $T 2>/dev/null
cp "$(ls -t $C/home/.claude/projects/*/*.jsonl | head -1)" $C/w1.jsonl
log "after: $(source $C/env; actual --version); npm ls: $(source $C/env; npm ls -g --prefix $C/home/npm 2>/dev/null | grep actual)"
python3 - $C/w1.jsonl <<'EOF' | tee -a $C/facts.txt
import json, sys
tools, errs, stops = [], 0, 0
for l in open(sys.argv[1]):
    d = json.loads(l)
    if d.get("subtype") == "stop_hook_summary": stops += 1; errs += len(d.get("hookErrors") or [])
    m = d.get("message") or {}
    if isinstance(m.get("content"), list):
        for c in m["content"]:
            if c.get("type") == "tool_use": tools.append((d["timestamp"][11:23], c["input"].get("command", "")[:40]))
            if c.get("type") == "tool_result" and c.get("is_error"): errs += 1
print("tool calls (UTC):", "; ".join(f"{t} {c}" for t, c in tools))
print("tool errors + Stop hook errors in transcript:", errs)
EOF
tags '{"latest":"0.16.0"}'
echo DONE
