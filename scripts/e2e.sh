#!/usr/bin/env bash
# End-to-end test for actual CLI.
#
# Usage:
#   scripts/e2e.sh <path-to-actual-binary>
#
# Environment:
#   CLAUDE_CODE_OAUTH_TOKEN  - required: OAuth token for Claude Code auth
#
# Exit codes:
#   0 - all scenarios passed
#   1 - one or more scenarios failed

set -euo pipefail

# ── Config ───────────────────────────────────────────────────────────────────

ACTUAL_BIN="$(cd "$(dirname "${1:?Usage: $0 <path-to-actual-binary>}")" && pwd)/$(basename "$1")"
RESULTS_FILE="$(mktemp)"
trap 'rm -f "$RESULTS_FILE"' EXIT

# ── Helpers ──────────────────────────────────────────────────────────────────

log()  { echo "  $*"; }
ok()   { echo "  [PASS] $*"; echo "PASS" >> "$RESULTS_FILE"; }
fail() { echo "  [FAIL] $*"; echo "FAIL" >> "$RESULTS_FILE"; }

# Create a temp directory, run a test function inside it, clean up afterward.
# Usage: run_scenario <name> <setup_function>
run_scenario() {
    local name="$1"
    local setup_fn="$2"
    local dir
    dir="$(mktemp -d)"

    echo ""
    echo "Scenario: $name"

    local before_fail_count scenario_exit=0
    before_fail_count=$(grep -c '^FAIL$' "$RESULTS_FILE" 2>/dev/null || echo 0)

    (
        cd "$dir"
        "$setup_fn" "$dir"
    ) || scenario_exit=$?

    rm -rf "$dir"

    if [[ "$scenario_exit" -ne 0 ]]; then
        local after_fail_count
        after_fail_count=$(grep -c '^FAIL$' "$RESULTS_FILE" 2>/dev/null || echo 0)
        if [[ "$after_fail_count" -eq "$before_fail_count" ]]; then
            # Crash with no fail() call — record the failure
            echo "FAIL" >> "$RESULTS_FILE"
            echo "  [FAIL] $name: scenario aborted with exit $scenario_exit (no fail() recorded)"
        fi
    fi
}

scenario_auth_check() {
    local _dir="$1"
    log "Checking Claude Code authentication..."
    if "$ACTUAL_BIN" auth | grep -qi "uthenticat"; then
        ok "auth: actual auth reports authenticated"
    else
        fail "auth: actual auth did not report authenticated"
    fi
}

# ── Preflight ─────────────────────────────────────────────────────────────────

echo "actual CLI E2E"
echo "=============="
echo "Binary : $ACTUAL_BIN"

if [[ ! -x "$ACTUAL_BIN" ]]; then
    echo "ERROR: binary not found or not executable: $ACTUAL_BIN" >&2
    exit 1
fi

# Verify Claude Code is installed and authenticated
if ! claude auth status --json 2>/dev/null | grep -q '"loggedIn": *true'; then
    echo "ERROR: Claude Code not authenticated (CLAUDE_CODE_OAUTH_TOKEN set?)" >&2
    exit 1
fi
echo "Claude : authenticated"

# ── Run scenarios ─────────────────────────────────────────────────────────────

run_scenario "auth_check"                  scenario_auth_check

# ── Summary ───────────────────────────────────────────────────────────────────

PASS=$(grep -c '^PASS$' "$RESULTS_FILE" || true)
FAIL=$(grep -c '^FAIL$' "$RESULTS_FILE" || true)

echo ""
echo "Results: $PASS passed, $FAIL failed"

if [[ "$FAIL" -gt 0 ]]; then
    exit 1
fi
