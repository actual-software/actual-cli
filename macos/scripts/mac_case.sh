#!/usr/bin/env bash
# macOS live Claude Code proof for actual-cli#985 (375c9ba).
#   mac_case.sh <before|after>
# before: the published Homebrew actual 0.18.0 (built from main before #985).
# after:  the same keg with its binary replaced by #985 at 375c9ba (as 0.18.0).
# Both: the tap's local copy is stale (0.18.0); its remote is a local repo
# whose formula is 0.19.0 (#985 at 375c9ba built as 0.19.0). Registry stand-in
# says latest 0.19.0. Plugin 2.0.1 (actual-skill plugin-thin-client 89e599d)
# installed from the local marketplace. One live interactive claude session.
set -uo pipefail
S=$1
P=~/p
C=$P/cl/mac-$S
H=$C/home
TAP=$(brew --repo actual-software/actual)
log() { echo "$*" | tee -a $C/facts.txt; }
facts() {
  log "=== $1 ($(date -u +%FT%TZ))"
  log "brew list --versions actual: $(brew list --versions actual)"
  log "which actual: $(readlink /opt/homebrew/bin/actual)"
  log "actual --version: $(/opt/homebrew/bin/actual --version 2>&1)"
  log "local tap HEAD: $(git -C $TAP log --format='%h %s' -1)"
  log "claude plugin list: $(HOME=$H claude plugin list --json 2>/dev/null | python3 -c 'import json,sys; print([(p["id"],p["version"],p["enabled"]) for p in json.load(sys.stdin)])')"
  log "registry stand-in: $(curl -s http://127.0.0.1:8766/tags)"
  for f in "$H"/.actualai/actual/*.stamp "$H/Library/Application Support"/*/*.stamp; do [ -e "$f" ] && log "stamp $(basename "$f"): $(cat "$f")"; done
}

rm -rf $C; mkdir -p $H/.local/bin $C/repo/.actual/rules

# 1. Homebrew: published 0.18.0 from GitHub, tap at its real origin.
git -C $TAP remote set-url origin https://github.com/actual-software/homebrew-actual
git -C $TAP fetch -q origin && git -C $TAP reset -q --hard origin/HEAD
brew uninstall --force actual >/dev/null 2>&1
HOMEBREW_NO_AUTO_UPDATE=1 brew install actual-software/actual/actual >$C/brew-install.log 2>&1
log "brew install (published, from GitHub) exit=$?: $(brew list --versions actual)"
if [ "$S" = after ]; then
  K=$(brew --cellar actual)/0.18.0/bin/actual
  chmod u+w $K; cp $P/actual-0.18.0 $K
  log "keg binary replaced by #985 375c9ba build: $(shasum -a 256 $K | cut -c1-16)"
fi
# 2. The tap's remote moves to a local repo with 0.19.0; the local tap stays stale.
rm -rf $P/tap.git $P/tapw; git clone -q --bare $TAP $P/tap.git; git clone -q $P/tap.git $P/tapw
SHA=$(shasum -a 256 $P/actual-darwin-arm64-0.19.0.tar.gz | cut -d' ' -f1)
python3 - $P/tapw/Formula/actual.rb "$SHA" <<'EOF'
import re, sys
f, sha = sys.argv[1], sys.argv[2]
s = open(f).read()
s = s.replace('version "0.18.0"', 'version "0.19.0"')
s = re.sub(r'(on_arm do\n\s+url )"[^"]+"(\n\s+sha256 )"[^"]+"',
           r'\1"file:///Users/runner/p/actual-darwin-arm64-0.19.0.tar.gz"\2"' + sha + '"', s, count=1)
open(f, 'w').write(s)
EOF
git -C $P/tapw -c user.email=proof@example.com -c user.name=proof commit -qam "actual v0.19.0 (proof: #985 375c9ba)"
git -C $P/tapw push -q origin HEAD
git -C $TAP remote set-url origin file://$P/tap.git
log "tap remote: file://$P/tap.git at $(git -C $P/tap.git log --format='%h %s' -1)"

# 3. A fresh Claude Code home trusting a repo with one rule.
cat > $H/.claude.json <<EOF
{"hasCompletedOnboarding": true, "theme": "dark", "autoUpdates": false,
 "projects": {"$C/repo": {"hasTrustDialogAccepted": true, "hasCompletedProjectOnboarding": true}}}
EOF
cp -R $P/rules-repo/. $C/repo/
( cd $C/repo && git init -q && git -c user.email=p@e.com -c user.name=p add -A && git -c user.email=p@e.com -c user.name=p -c commit.gpgsign=false commit -qm init )
cat > $H/.local/bin/actual <<EOF
#!/usr/bin/env bash
start=\$(python3 -c 'import time;print(int(time.time()*1000))'); err=\$(mktemp)
/opt/homebrew/bin/actual "\$@" 2>"\$err"; st=\$?; cat "\$err" >&2
end=\$(python3 -c 'import time;print(int(time.time()*1000))')
{ printf '%s | actual %s | plugin=%s | exit=%s | %sms | %s\n' "\$(date -u +%H:%M:%S)" "\$*" "\${ACTUAL_PLUGIN_VERSION:-unset}" "\$st" "\$((end-start))" "\$(readlink /opt/homebrew/bin/actual)"
  sed 's/^/    stderr: /' "\$err"; } >> "$C/calls.log"
rm -f "\$err"; exit \$st
EOF
chmod +x $H/.local/bin/actual; touch $C/calls.log
cat > $C/env <<EOF
export HOME=$H
export PATH=$H/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
export ACTUAL_UPDATE_REGISTRY_URL=http://127.0.0.1:8766/tags
export ACTUAL_NO_TELEMETRY=1 DISABLE_AUTOUPDATER=1 GIT_TERMINAL_PROMPT=0
export CLAUDE_CODE_OAUTH_TOKEN=\$(cat $P/.cc-token)
export TERM=xterm-256color
EOF
( source $C/env
  claude plugin marketplace add http://127.0.0.1:8765/cl-skill.git >/dev/null 2>&1
  claude plugin install actual-cli@actual-cli-skills >/dev/null 2>&1 )
facts "before s1"

# 4. One live interactive session.
T=s1; tmux kill-session -t $T 2>/dev/null
tmux new-session -d -s $T -x 150 -y 42 "bash -c 'source $C/env; cd $C/repo; exec asciinema rec -q --overwrite -c claude $C/s1.cast'"
pane() { tmux capture-pane -p -t $T 2>/dev/null; }
settle() { local q=0 t=0; while [ $t -lt $1 ]; do sleep 1; t=$((t+1));
  if pane | grep -qE 'esc to interrupt|Running [A-Za-z]+ hook'; then q=0; else q=$((q+1)); fi
  [ $q -ge 3 ] && return 0; done; }
sleep 4; settle 60; sleep 15   # the session-start update runs in the background
tmux send-keys -t $T -l "Run actual --version in the shell, then read README.md, and tell me both results."; sleep 0.5
tmux send-keys -t $T Enter; sleep 5; settle 180
pane > $C/s1.txt; tmux capture-pane -e -p -t $T > $C/s1.ans
tmux send-keys -t $T -l "/exit"; sleep 0.5; tmux send-keys -t $T Enter
for _ in $(seq 1 20); do tmux has-session -t $T 2>/dev/null || break; sleep 1; done
tmux kill-session -t $T 2>/dev/null
cp "$(ls -t $H/.claude/projects/*/*.jsonl | head -1)" $C/s1.jsonl 2>/dev/null
sleep 3; facts "after s1"
log "brew outdated/actual keg dirs: $(ls $(brew --cellar actual))"
echo DONE
