#!/usr/bin/env bash
# Claude Code proof cases for #985. cases.sh <case> <before|after>
# before = main 48b0b3f, after = #985 head e6cf293; both release builds as 0.16.0.
set -uo pipefail
O=/home/user/workspace/repo/.amp/in/orb-backup/cl
P=/home/user/workspace/proof
case $2 in before) BIN=$P/bin/actual-main ;; after) BIN=$P/bin/actual-final ;; esac
name=$1-$2
C=$P/cl/$name
tags() { printf '%s' "$1" > $P/vg/tags/tags.json; }
install_from_mkt() {
  source $C/env
  claude plugin marketplace add http://127.0.0.1:8765/cl-skill.git >/dev/null 2>&1
  claude plugin install actual-cli@actual-cli-skills >/dev/null 2>&1
}
case $1 in
migrate)
  # An installed 1.15.0 (sets no ACTUAL_PLUGIN_VERSION) while the marketplace
  # has 2.0.1 (plugin-thin-client): the old plugin's own hooks move it.
  tags '{"latest":"0.16.0"}'
  $O/mkt.sh point c115; $O/home.sh $name $BIN direct >/dev/null; install_from_mkt
  $O/mkt.sh point t201
  $O/facts.sh $name "before s1: installed 1.15.0, marketplace at 2.0.1"
  $O/session.sh $name s1 "Read README.md and tell me its first line."
  sleep 10; $O/facts.sh $name "after s1"
  $O/session.sh $name s2 "Read README.md and tell me its first line."
  $O/facts.sh $name "after s2"
  ;;
update)
  # Installed 2.0.1 whose plugin step is due; the marketplace has 2.0.2.
  tags '{"latest":"0.16.0"}'
  $O/mkt.sh point t201; $O/home.sh $name $BIN direct >/dev/null; install_from_mkt
  $O/mkt.sh point t202
  $O/facts.sh $name "before s1: installed 2.0.1, marketplace at 2.0.2, no stamps"
  $O/session.sh $name s1 "Read README.md and tell me its first line."
  sleep 5; $O/facts.sh $name "after s1"
  # Same day, nothing due: the next session start does nothing.
  $O/session.sh $name s2 "Read README.md and tell me its first line."
  $O/facts.sh $name "after s2 (nothing due)"
  ;;
npm)
  # actual installed with npm (0.17.0's package, this build in it, reporting
  # 0.16.0); the registry says 0.18.0 is out. Installed plugin 2.0.1.
  tags '{"latest":"0.18.0"}'
  $O/mkt.sh point t201; $O/home.sh $name $BIN npm >/dev/null; install_from_mkt
  $O/facts.sh $name "before s1: npm install reporting 0.16.0, registry latest 0.18.0"
  $O/session.sh $name s1 "Run actual --version in the shell and tell me what it prints."
  sleep 5; $O/facts.sh $name "after s1"
  tags '{"latest":"0.16.0"}'
  ;;
refuse)
  # CI=1 and ACTUAL_NO_UPDATE_CHECK=1 sessions: a newer plugin waits.
  tags '{"latest":"0.16.0"}'
  $O/mkt.sh point t201; $O/home.sh $name $BIN direct >/dev/null; install_from_mkt
  $O/mkt.sh point t202
  echo 'export CI=1' >> $C/env
  $O/facts.sh $name "before s1 (CI=1): installed 2.0.1, marketplace at 2.0.2"
  $O/session.sh $name ci "Read README.md and tell me its first line."
  sleep 5; $O/facts.sh $name "after the CI=1 session"
  sed -i 's/^export CI=1$/export ACTUAL_NO_UPDATE_CHECK=1/' $C/env
  $O/session.sh $name off "Read README.md and tell me its first line."
  sleep 5; $O/facts.sh $name "after the ACTUAL_NO_UPDATE_CHECK=1 session"
  ;;
esac
