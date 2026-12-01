#!/usr/bin/env bash
# More Claude Code proof cases for #985 (the version gate). cases2.sh <case> <before|after>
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
oldplugin)
  # A plugin reporting 1.13.1 (below the CLI's minimum plugin, 1.13.2):
  # plugin-thin-client 89e599d loaded with --plugin-dir, manifest set to 1.13.1.
  tags '{"latest":"0.16.0"}'
  $O/home.sh $name $BIN direct >/dev/null
  mkdir -p $C/plugin
  git -C /home/user/workspace/repos/actual-skill archive 89e599d | tar -x -C $C/plugin
  python3 - $C/plugin <<'EOF'
import json, sys
f = sys.argv[1] + '/.claude-plugin/plugin.json'
m = json.load(open(f)); m['version'] = '1.13.1'; json.dump(m, open(f, 'w'), indent=2)
EOF
  $O/facts.sh $name "before s1: --plugin-dir plugin-thin-client as 1.13.1"
  $O/session.sh $name s1 "Read README.md and tell me its first line." --plugin-dir $C/plugin
  ;;
minimum)
  # The registry's minimum tag is 0.17.0; this copy is 0.16.0. Plugin 2.0.1.
  # Update checks are off, so update --auto doesn't upgrade it first.
  tags '{"latest":"0.17.0","minimum":"0.17.0"}'
  $O/mkt.sh point t201; $O/home.sh $name $BIN direct >/dev/null; install_from_mkt
  echo 'export ACTUAL_NO_UPDATE_CHECK=1' >> $C/env
  $O/facts.sh $name "before s1: registry minimum 0.17.0, copy 0.16.0, update checks off"
  $O/session.sh $name s1 "Read README.md and tell me its first line."
  tags '{"latest":"0.16.0"}'
  ;;
esac
