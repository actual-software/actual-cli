#!/usr/bin/env bash
# macOS with two Homebrew prefixes: actual is in /opt/homebrew, and a second,
# real Homebrew at ~/hb2 comes first on PATH. `actual self-update --yes` must
# use /opt/homebrew's own brew; the other prefix must stay untouched.
set -uo pipefail
P=~/p; C=$P/cl/mac-twobrew; rm -rf $C; mkdir -p $C/home
TAP=$(brew --repo actual-software/actual)
[ -x ~/hb2/bin/brew ] || git clone -q --depth 1 https://github.com/Homebrew/brew ~/hb2
git -C $TAP remote set-url origin https://github.com/actual-software/homebrew-actual
git -C $TAP fetch -q origin && git -C $TAP reset -q --hard origin/HEAD
brew uninstall --force actual >/dev/null 2>&1
HOMEBREW_NO_AUTO_UPDATE=1 brew install actual-software/actual/actual >/dev/null 2>&1
K=$(brew --cellar actual)/0.18.0/bin/actual; chmod u+w $K; cp $P/actual-0.18.0 $K
git -C $TAP remote set-url origin file://$P/tap.git
{
echo "second Homebrew: $(~/hb2/bin/brew --prefix) ($(~/hb2/bin/brew --version 2>/dev/null | head -1)); Cellar/actual there: $(ls ~/hb2/Cellar/actual 2>&1)"
echo "PATH order: ~/hb2/bin first; which brew: $(PATH=$HOME/hb2/bin:/opt/homebrew/bin:/usr/bin:/bin which brew)"
echo "before: $(brew list --versions actual); $(readlink /opt/homebrew/bin/actual)"
echo '$ actual self-update --yes'
HOME=$C/home PATH=$HOME/hb2/bin:/opt/homebrew/bin:/usr/bin:/bin ACTUAL_NO_TELEMETRY=1 \
  ACTUAL_UPDATE_REGISTRY_URL=http://127.0.0.1:8767/b/tags /opt/homebrew/bin/actual self-update --yes 2>&1
echo "[exit status $?]"
echo "after: $(brew list --versions actual); $(readlink /opt/homebrew/bin/actual); $(/opt/homebrew/bin/actual --version)"
echo "second Homebrew afterwards: Cellar/actual: $(ls ~/hb2/Cellar/actual 2>&1); taps: $(ls ~/hb2/Library/Taps 2>&1)"
} 2>&1 | tee $C/run.txt
