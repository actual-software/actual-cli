#!/usr/bin/env bash
# macOS live Codex proof for actual-cli#985 (375c9ba) with Homebrew.
# Homebrew keg = #985 375c9ba as 0.18.0; tap remote has 0.19.0 (same commit).
# Plugin 2.0.1 (plugin-thin-client 89e599d) from the local marketplace.
#   T1: `actual plugin update` sets up the hooks; first thread, trust once
#       (registry latest 0.18.0, nothing due).
#   T2: registry latest 0.19.0: the session-start preflight runs
#       `update --auto --agent codex --budget 20` -> brew update + brew upgrade.
#   T3: next thread on the upgraded CLI.
# Codex auth: /Users/runner/.codex-proof/auth.json, used on this Mac only; copied back
# after the run so a refreshed token is kept.
set -uo pipefail
P=~/p; W=$P/cl/mac-codex; H=$W/home
TAP=$(brew --repo actual-software/actual)
rm -rf $W; mkdir -p $H/.codex $W/repo $W/logbin $W/log
ms() { python3 -c 'import time;print(time.strftime("%H:%M:%S",time.gmtime())+".%03d"%(time.time()*1000%1000))'; }
log() { echo "$*" | tee -a $W/facts.txt; }

# Homebrew: published 0.18.0, keg binary replaced by #985; tap remote -> local 0.19.0.
git -C $TAP remote set-url origin https://github.com/actual-software/homebrew-actual
git -C $TAP fetch -q origin && git -C $TAP reset -q --hard origin/HEAD
brew uninstall --force actual >/dev/null 2>&1
HOMEBREW_NO_AUTO_UPDATE=1 brew install actual-software/actual/actual >$W/brew-install.log 2>&1
K=$(brew --cellar actual)/0.18.0/bin/actual; chmod u+w $K; cp $P/actual-0.18.0 $K
git -C $TAP remote set-url origin file://$P/tap.git
log "keg: $(readlink /opt/homebrew/bin/actual) ($(/opt/homebrew/bin/actual --version), #985 375c9ba build); local tap HEAD $(git -C $TAP log --format=%h -1) (0.18.0), tap remote $(git -C $P/tap.git log --format='%h %s' -1)"

cp /Users/runner/.codex-proof/auth.json $H/.codex/; chmod 600 $H/.codex/auth.json
printf '[projects."%s"]\ntrust_level = "trusted"\n' "$W/repo" > $H/.codex/config.toml
cp -R $P/rules-repo/. $W/repo/
( cd $W/repo && git init -q && git -c user.email=p@e.com -c user.name=p add -A && git -c user.email=p@e.com -c user.name=p -c commit.gpgsign=false commit -qm init )
cat > $W/logbin/actual <<EOF
#!/usr/bin/env bash
echo "\$(python3 -c 'import time;print(time.strftime("%H:%M:%S",time.gmtime()))') v=\${ACTUAL_PLUGIN_VERSION:--} host=\${ACTUAL_HOOK_HOST:--} keg=\$(readlink /opt/homebrew/bin/actual) \$*" >> $W/log/cli
exec /opt/homebrew/bin/actual "\$@"
EOF
chmod +x $W/logbin/actual
REALCODEX=$(command -v codex)
export HOME=$H CODEX_HOME=$H/.codex ACTUAL_NO_TELEMETRY=1 ACTUAL_UPDATE_REGISTRY_URL=http://127.0.0.1:8767/a/tags \
  PATH=$W/logbin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin TERM=xterm-256color
unset CI ACTUAL_NO_UPDATE_CHECK
codex plugin marketplace add http://127.0.0.1:8765/cl-skill.git > $W/log/mkt.out 2>&1
codex plugin add actual-cli@actual-cli-skills >> $W/log/mkt.out 2>&1
log "codex plugin add: $(tail -1 $W/log/mkt.out)"
actual plugin update > $W/pu.out 2> $W/pu.err; log "actual plugin update exit=$? stdout=[$(tr '\n' ' ' < $W/pu.out)]"

T="tmux -L cx"
killd() { for p in $(ps -axo pid,args | awk -v h="$H/.codex" 'index($0,h) && /app-server/ {print $1}'); do kill $p; done; sleep 2; }
thread() { # $1 label $2 trust|look
  $T kill-server 2>/dev/null; : > $W/log/cli
  $T new-session -d -s s -x 160 -y 46 -c $W/repo "env HOME=$H CODEX_HOME=$H/.codex PATH=$PATH TERM=$TERM ACTUAL_NO_TELEMETRY=1 ACTUAL_UPDATE_REGISTRY_URL=$ACTUAL_UPDATE_REGISTRY_URL asciinema rec -q --overwrite -c $REALCODEX $W/$1.cast; sleep 900"
  sleep 14
  if $T capture-pane -p -t s | grep -q 'Hooks need review'; then
    log "  [$1] review prompt: YES ($($T capture-pane -p -t s | grep -o '[0-9]* hooks\{0,1\} [a-z]* new or changed'))"
    $T capture-pane -e -p -t s > $W/$1.review.ans
    if [ "$2" = trust ]; then sleep 2; $T send-keys -t s Down; sleep 1; $T send-keys -t s Enter; else $T send-keys -t s Down; $T send-keys -t s Down; sleep 0.5; $T send-keys -t s Enter; fi
    sleep 4
  else log "  [$1] review prompt: no"; fi
  $T send-keys -t s -l 'Run: actual --version  and then: cat README.md  then reply with the version it printed and the first line of README.md'; sleep 1; $T send-keys -t s Enter
  for _ in $(seq 1 40); do sleep 3; $T capture-pane -p -t s | grep -q 'Proof repo' && $T capture-pane -p -t s | grep -qv 'Working' && break; done; sleep 10
  $T capture-pane -p -S -300 -t s > $W/$1.screen.txt; $T capture-pane -e -p -t s > $W/$1.end.ans
  cp $W/log/cli $W/$1.cli.log
  log "  [$1] hook CLI calls: $(wc -l < $W/log/cli | tr -d ' ') by keg: $(awk '{print $4}' $W/log/cli | sort | uniq -c | tr -s ' ' | tr '\n' ';')"
  log "  [$1] update --auto calls: $(grep 'update --auto' $W/log/cli | cut -d' ' -f1,4- | tr '\n' '|')"
  log "  [$1] hook errors on screen: $(grep -c -i 'hook failed\|No such file\|not a directory\|Blocked by hook' $W/$1.screen.txt)"
  log "  [$1] after: $(brew list --versions actual); $(readlink /opt/homebrew/bin/actual); $(/opt/homebrew/bin/actual --version)"
  $T kill-server 2>/dev/null
}
log "== T1 first thread (registry latest 0.18.0)"; thread t1 trust
killd; rm -f $H/.actualai/actual/update-check.yaml; export ACTUAL_UPDATE_REGISTRY_URL=http://127.0.0.1:8767/b/tags
log "== T2 registry latest 0.19.0"; thread t2 look
log "  local tap HEAD now: $(git -C $TAP log --format='%h %s' -1)"
log "== T3 next thread"; thread t3 look
killd
# keep a refreshed token
if ! cmp -s $H/.codex/auth.json /Users/runner/.codex-proof/auth.json; then cp $H/.codex/auth.json /Users/runner/.codex-proof/auth.json; log "auth refreshed during run; kept"; fi
echo DONE
