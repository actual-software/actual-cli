#!/usr/bin/env bash
# The local git marketplace for the Claude Code proof, served by the orb
# service githttp at http://127.0.0.1:8765/cl-skill.git.
#   mkt.sh init         builds the commits: c115 (real 1.15.0, actual-skill main),
#                       t201 and t202 (plugin-thin-client 89e599d as 2.0.1 / 2.0.2)
#   mkt.sh point <ref>  points the marketplace's main at c115, t201 or t202
set -euo pipefail
G=/home/user/workspace/proof/vg/git/cl-skill.git
W=/home/user/workspace/proof/cl/mkt-work
SKILL=/home/user/workspace/repos/actual-skill
case "$1" in
init)
  rm -rf "$G" "$W"
  git init -q --bare "$G"
  git -C "$G" config http.receivepack true
  git clone -q "$SKILL" "$W"
  cd "$W"
  git config user.email proof@example.com; git config user.name proof; git config commit.gpgsign false
  git push -q "$G" 0726b25:refs/heads/c115
  git checkout -q 89e599d
  for v in 2.0.1 2.0.2; do
    python3 - "$v" <<'EOF'
import json, sys
v = sys.argv[1]
for f in ('.claude-plugin/plugin.json', '.codex-plugin/plugin.json'):
    m = json.load(open(f)); m['version'] = v
    json.dump(m, open(f, 'w'), indent=2); open(f, 'a').write('\n')
EOF
    git commit -qam "proof: plugin-thin-client 89e599d as $v"
    git push -q "$G" HEAD:refs/heads/t${v//./}
  done
  git -C "$G" for-each-ref --format='%(refname:short) %(objectname:short) %(subject)'
  ;;
point)
  git -C "$G" update-ref refs/heads/main "$(git -C "$G" rev-parse "$2")"
  git -C "$G" symbolic-ref HEAD refs/heads/main
  echo "marketplace main -> $2 ($(git -C "$G" log --format='%h %s' -1 main))"
  ;;
esac
