#!/usr/bin/env bash
# self-update through Node version managers and npx, real tools, at a terminal.
#   shims.sh <nvm|volta|npx>
# Each: a fresh HOME, the tool installs the real @actualai/actual@0.17.0, its
# platform binary is replaced by #985's build (reporting 0.16.0), and the
# live npm registry has 0.18.0. Then `actual self-update`, answering y.
set -uo pipefail
O=/home/user/workspace/repo/.amp/in/orb-backup/cl
P=/home/user/workspace/proof
BIN=$P/bin/actual-final
D=$P/cl/shims/$1; rm -rf $D; mkdir -p $D/home; H=$D/home
log() { echo "$*" | tee -a $D/facts.txt; }
plat() { find "$1" -type f -name actual -path '*actual-linux-x64*' | head -1; }
put() { local f; f=$(plat "$1"); chmod u+w "$f"; cp $BIN "$f"; log "replaced $f"; }
BASE="export HOME=$H ACTUAL_NO_TELEMETRY=1"
case $1 in
nvm)
  export HOME=$H PROFILE=/dev/null
  curl -fsSL https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.3/install.sh | bash >$D/install.log 2>&1
  bash -c "source $H/.nvm/nvm.sh && nvm install 22 && npm install -g @actualai/actual@0.17.0" >>$D/install.log 2>&1
  NODEBIN=$(ls -d $H/.nvm/versions/node/*/bin); put $(dirname $NODEBIN)/lib/node_modules/@actualai
  ENV="$BASE PATH=$NODEBIN:/usr/local/bin:/usr/bin:/bin;"
  STATE="$NODEBIN/actual --version; $NODEBIN/npm ls -g @actualai/actual | tail -1; which actual npm" ;;
volta)
  export HOME=$H
  curl -fsSL https://get.volta.sh | bash -s -- --skip-setup >$D/install.log 2>&1
  export VOLTA_HOME=$H/.volta PATH=$H/.volta/bin:$PATH
  { volta install node@22 && volta install @actualai/actual@0.17.0; } >>$D/install.log 2>&1
  put $H/.volta/tools/image/packages
  ENV="$BASE VOLTA_HOME=$H/.volta PATH=$H/.volta/bin:/usr/local/bin:/usr/bin:/bin;"
  STATE="$H/.volta/bin/actual --version; volta list --format plain 2>&1 | grep -i actual; which actual npm" ;;
npx)
  export HOME=$H
  npx -y @actualai/actual@0.17.0 --version >$D/install.log 2>&1
  put $H/.npm/_npx
  ENV="$BASE PATH=/usr/local/bin:/usr/bin:/bin;"
  STATE="npx -y @actualai/actual@0.17.0 --version; ls $H/.npm/_npx/*/node_modules/@actualai"
  CMD="npx -y @actualai/actual@0.17.0 self-update" ;;
esac
log "=== before ($(date -u +%FT%TZ))"; log "$(bash -c "$ENV $STATE" 2>&1)"
$O/term.sh $D self-update-$1 y "$ENV ${CMD:-actual self-update}"
log "=== after ($(date -u +%FT%TZ))"; log "$(bash -c "$ENV $STATE" 2>&1)"
echo DONE
