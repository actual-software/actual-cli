#!/usr/bin/env bash
# macOS: a real Homebrew reinstall window during a live Claude Code turn.
# Setup as mac_case.sh after (keg = #985 375c9ba as 0.18.0, tap remote has
# 0.19.0), but the session starts with nothing due (registry says 0.18.0).
# While Claude is making tool calls (each fires the plugin's hooks), a second
# terminal runs `actual self-update --yes` against a registry saying 0.19.0:
# brew update + brew upgrade replace the keg mid-turn.
set -uo pipefail
P=~/p; C=$P/cl/mac-window; H=$C/home
# Reuse mac_case.sh's setup by running it up to the session: copy and cut.
sed -n '1,/^facts "before s1"$/p' $P/mac_case.sh | sed 's#C=\$P/cl/mac-\$S#C=$P/cl/mac-window#' > $P/.setup.sh
mkdir -p $P/reg/a $P/reg/b; echo '{"latest":"0.18.0"}' > $P/reg/a/tags; echo '{"latest":"0.19.0"}' > $P/reg/b/tags
(cd $P/reg && python3 -m http.server 8767 >/dev/null 2>&1 &) ; sleep 1
bash $P/.setup.sh after
sed -i '' 's#ACTUAL_UPDATE_REGISTRY_URL=.*#ACTUAL_UPDATE_REGISTRY_URL=http://127.0.0.1:8767/a/tags#' $C/env
log() { echo "$*" | tee -a $C/facts.txt; }
T=w1; tmux kill-session -t $T 2>/dev/null
tmux new-session -d -s $T -x 150 -y 42 "bash -c 'source $C/env; cd $C/repo; exec asciinema rec -q --overwrite -c claude $C/w1.cast'"
pane() { tmux capture-pane -p -t $T 2>/dev/null; }
settle() { local q=0 t=0; while [ $t -lt $1 ]; do sleep 1; t=$((t+1));
  if pane | grep -qE 'esc to interrupt|Running [A-Za-z]+ hook'; then q=0; else q=$((q+1)); fi
  [ $q -ge 3 ] && return 0; done; }
sleep 4; settle 60
log "session started $(date -u +%T); keg: $(readlink /opt/homebrew/bin/actual)"
tmux send-keys -t $T -l "Do these one at a time, one tool call each, and do not batch them: 12 times in a row, run the shell command 'sleep 1; cat README.md'. Then run actual --version and tell me what it printed."; sleep 0.5
tmux send-keys -t $T Enter
sleep 8
log "self-update started $(date -u +%T)"
( source $C/env; cd $C/repo
  ACTUAL_UPDATE_REGISTRY_URL=http://127.0.0.1:8767/b/tags actual self-update --yes > $C/self-update.out 2>&1
  echo "exit=$?" >> $C/self-update.out; date -u +%T >> $C/self-update.out ) &
SU=$!
settle 300; wait $SU
log "self-update ended $(tail -1 $C/self-update.out), $(tail -2 $C/self-update.out | head -1)"
pane > $C/w1.txt; tmux capture-pane -e -p -t $T > $C/w1.ans
tmux send-keys -t $T -l "/exit"; sleep 0.5; tmux send-keys -t $T Enter
for _ in $(seq 1 20); do tmux has-session -t $T 2>/dev/null || break; sleep 1; done
tmux kill-session -t $T 2>/dev/null
cp "$(ls -t $H/.claude/projects/*/*.jsonl | head -1)" $C/w1.jsonl
log "after: $(brew list --versions actual); $(readlink /opt/homebrew/bin/actual); $(/opt/homebrew/bin/actual --version)"
log "hook calls: $(grep -c ' | actual ' $C/calls.log), nonzero exits: $(grep ' | actual ' $C/calls.log | grep -vc 'exit=0 ')"
echo DONE
