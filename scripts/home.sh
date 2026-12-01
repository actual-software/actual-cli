#!/usr/bin/env bash
# A fresh machine for one Claude Code proof case.
#   home.sh <case> <actual binary> [direct|npm]
# Makes /home/user/workspace/proof/cl/<case>/{home,repo,calls.log}:
#   - home: Claude Code onboarded and trusting repo; nothing else of the user's.
#   - repo: a git repo with one rule under .actual/rules/ governing README.md.
#   - actual on PATH at home/.local/bin/actual: a shim that logs each call
#     (time, argv, ACTUAL_PLUGIN_VERSION, exit, duration, stderr) to calls.log,
#     then runs the real binary:
#       direct: home/opt/actual (a hand-downloaded copy)
#       npm:    the real @actualai/actual@0.17.0 installed with npm into
#               home/npm, with its platform binary replaced by <binary>
# Prints the env file to source for claude: <case>/env.
set -euo pipefail
C=/home/user/workspace/proof/cl/$1 BIN=$2 KIND=${3:-direct}
rm -rf "$C"; mkdir -p "$C/home/.local/bin" "$C/repo/.actual/rules"
H=$C/home
cat > "$H/.claude.json" <<EOF
{"hasCompletedOnboarding": true, "theme": "dark", "autoUpdates": false,
 "projects": {"$C/repo": {"hasTrustDialogAccepted": true, "hasCompletedProjectOnboarding": true}}}
EOF
cd "$C/repo"
git init -q; git config user.email proof@example.com; git config user.name proof; git config commit.gpgsign false
printf '# Proof repo\n\nA file the rule below governs.\n' > README.md
cat > .actual/rules/readme-proof.md <<'EOF'
---
version: 2
name: readme-proof
description: Keep the README short
metadata:
  actual:
    adr_id: 00000000-0000-4000-8000-000000000001
    status: accepted
  scope:
    root: .
    paths:
      - README.md
---

# Keep the README short

Scope: applies to `README.md`.

### Rules

- **R-00000000-001** MUST: README.md stays under 20 lines.
EOF
git add -A; git commit -qm init
case $KIND in
direct)
  mkdir -p "$H/opt"; cp "$BIN" "$H/opt/actual"; REAL=$H/opt/actual ;;
npm)
  npm install -g --prefix "$H/npm" @actualai/actual@0.17.0 >/dev/null 2>&1
  REAL=$(readlink -f "$H/npm/bin/actual")
  # The launcher runs the platform package's binary; replace that.
  PLAT=$(find "$H/npm/lib/node_modules/@actualai" -type f -name actual -path '*actual-linux*' | head -1)
  chmod u+w "$PLAT"; cp "$BIN" "$PLAT"; REAL=$H/npm/bin/actual ;;
esac
cat > "$H/.local/bin/actual" <<EOF
#!/usr/bin/env bash
start=\$(date +%s%3N); err=\$(mktemp)
"$REAL" "\$@" 2>"\$err"; st=\$?; cat "\$err" >&2
end=\$(date +%s%3N)
{ printf '%s | actual %s | plugin=%s | exit=%s | %sms\n' "\$(date -u +%H:%M:%S)" "\$*" "\${ACTUAL_PLUGIN_VERSION:-unset}" "\$st" "\$((end-start))"
  sed 's/^/    stderr: /' "\$err"; } >> "$C/calls.log"
rm -f "\$err"; exit \$st
EOF
chmod +x "$H/.local/bin/actual"
cat > "$C/env" <<EOF
export HOME=$H
export PATH=$H/.local/bin:$H/npm/bin:/home/user/.local/bin:/usr/local/bin:/usr/bin:/bin
export ACTUAL_UPDATE_REGISTRY_URL=http://127.0.0.1:8766/tags
export ACTUAL_NO_TELEMETRY=1 DISABLE_AUTOUPDATER=1 GIT_TERMINAL_PROMPT=0
export CLAUDE_CODE_OAUTH_TOKEN=\$CLAUDE_CODE_OAUTH_TOKEN
EOF
touch "$C/calls.log"
echo "$C/env"
