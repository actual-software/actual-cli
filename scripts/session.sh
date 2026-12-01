#!/usr/bin/env bash
# One live interactive Claude Code session for a proof case, recorded.
#   session.sh <case> <label> "<prompt or empty>" [claude args...]
# Runs claude in tmux (socket clp, 150x42) under asciinema, inside the case's
# env (home.sh). Waits for the session to settle, sends the prompt, waits for
# the answer, screenshots the screen, exits with /exit, and keeps:
#   <case>/<label>.png/.txt/.html  the screen
#   <case>/<label>.cast            the recording
#   <case>/<label>.jsonl           Claude Code's own transcript of the session
set -uo pipefail
case_=$1 label=$2 prompt=$3; shift 3
C=/home/user/workspace/proof/cl/$case_
SHOT=/home/user/workspace/repo/.amp/in/orb-backup/cl/shot.sh
S=clp T=$label
tmux -L $S kill-session -t "$T" 2>/dev/null
before=$(ls "$C"/home/.claude/projects/*/*.jsonl 2>/dev/null | sort)
cmd="source $C/env; cd $C/repo; exec asciinema rec -q --overwrite -c 'claude $*' $C/$label.cast"
tmux -L $S new-session -d -s "$T" -x 150 -y 42 "bash -c \"$cmd\""
pane() { tmux -L $S capture-pane -p -t "$T" 2>/dev/null; }
settle() { # until no spinner text for 3 checks in a row, at most $1 s
  local quiet=0 t=0
  while [ $t -lt "$1" ]; do
    sleep 1; t=$((t+1))
    if pane | grep -qE 'esc to interrupt|Running [A-Za-z]+ hook'; then quiet=0; else quiet=$((quiet+1)); fi
    [ $quiet -ge 3 ] && return 0
  done
}
tmux -L $S set -g focus-events on 2>/dev/null
sleep 4; settle 60
if [ -n "$prompt" ]; then
  tmux -L $S send-keys -t "$T" -l "$prompt"; sleep 0.5
  tmux -L $S send-keys -t "$T" Enter
  sleep 5; settle 180
fi
$SHOT $S "$T" "$C/$label.png" "$case_ / $label: claude $* $(date -u +%FT%TZ)" >/dev/null
tmux -L $S send-keys -t "$T" -l "/exit"; sleep 0.5; tmux -L $S send-keys -t "$T" Enter
for _ in $(seq 1 20); do tmux -L $S has-session -t "$T" 2>/dev/null || break; sleep 1; done
tmux -L $S kill-session -t "$T" 2>/dev/null
after=$(ls "$C"/home/.claude/projects/*/*.jsonl 2>/dev/null | sort)
new=$(comm -13 <(echo "$before") <(echo "$after") | head -1)
[ -n "$new" ] && cp "$new" "$C/$label.jsonl"
echo "$C/$label.png ${new:+transcript $C/$label.jsonl}"
