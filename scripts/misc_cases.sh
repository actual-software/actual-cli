#!/usr/bin/env bash
# Terminal cases for #985's other claims, on the after build (e6cf293 as 0.16.0).
#   misc_cases.sh plugin-update | lock | oldtrigger | daily
set -uo pipefail
O=/home/user/workspace/repo/.amp/in/orb-backup/cl
P=/home/user/workspace/proof
D=$P/cl/misc; mkdir -p $D
tags() { printf '%s' "$1" > $P/vg/tags/tags.json; }
fresh() { # fresh() <case> <bin>: a Claude home with plugin 2.0.1 from the marketplace
  $O/mkt.sh point t201 >/dev/null; $O/home.sh $1 $2 direct >/dev/null
  ( source $P/cl/$1/env
    claude plugin marketplace add http://127.0.0.1:8765/cl-skill.git >/dev/null 2>&1
    claude plugin install actual-cli@actual-cli-skills >/dev/null 2>&1 )
}
envline() { echo "source $P/cl/$1/env; export PATH=\$HOME/opt:\$PATH; cd $P/cl/$1/repo;"; }
case $1 in
plugin-update)
  # `actual plugin update` at a terminal: installed 2.0.1, marketplace 2.0.2.
  tags '{"latest":"0.16.0"}'
  for side in before after; do
    bin=$P/bin/actual-main; [ $side = after ] && bin=$P/bin/actual-final
    fresh misc-pu-$side $bin; $O/mkt.sh point t202 >/dev/null
    $O/term.sh $D plugin-update-$side - "$(envline misc-pu-$side) actual plugin update; echo; claude plugin list | grep -A2 actual-cli@"
  done ;;
lock)
  # While a background update holds the lock, `actual plugin update` says it waits.
  tags '{"latest":"0.16.0"}'
  fresh misc-lock $P/bin/actual-final; $O/mkt.sh point t202 >/dev/null
  mkdir -p $P/cl/misc-lock/home/.actualai/actual
  $O/term.sh $D plugin-update-waits - "$(envline misc-lock) flock \$HOME/.actualai/actual/auto-update.lock sleep 4 & sleep 0.5; echo \"\$(date +%T.%3N) start\"; actual plugin update --agent claude 2>&1 | while IFS= read -r l; do echo \"\$(date +%T.%3N) \$l\"; done"
  ;;
oldtrigger)
  # A plugin with no ACTUAL_PLUGIN_VERSION calls `adr refresh`: the first call of
  # the day starts update --auto in the background; the second starts nothing.
  tags '{"latest":"0.16.0"}'
  fresh misc-old $P/bin/actual-final; $O/mkt.sh point t202 >/dev/null
  $O/term.sh $D old-plugin-trigger - "$(envline misc-old) S=\$HOME/.actualai/actual/plugin-update-claude.stamp; ls \$S 2>&1; time actual adr refresh --json --root . --timeout-ms 1000 >/dev/null; sleep 8; echo \"stamp: \$(cat \$S)\"; claude plugin list | grep -A1 actual-cli@; time actual adr refresh --json --root . --timeout-ms 1000 >/dev/null; sleep 3; echo \"stamp: \$(cat \$S)\"; ps -eo args | grep -c '^/[^ ]*/opt/actual update --auto' | sed 's/^/update --auto processes running: /'"
  ;;
daily)
  # At a terminal, a command whose last lookup is two days old: the daily
  # lookup starts in the background, and once it records its answer it starts
  # update --auto (no agent: both plugins), which updates the Claude plugin.
  tags '{"latest":"0.16.0"}'
  fresh misc-daily $P/bin/actual-final; $O/mkt.sh point t202 >/dev/null
  A=$P/cl/misc-daily/home/.actualai/actual; mkdir -p $A
  T=$(date -u -d '-2 days' +%Y-%m-%dT%H:%M:%S.000000000Z)
  printf 'checked_at: "%s"\nlatest_version: "0.16.0"\nfetched_at: "%s"\n' $T $T > $A/update-check.yaml
  $O/term.sh $D daily-trigger - "$(envline misc-daily) A=\$HOME/.actualai/actual; cat \$A/update-check.yaml; ls \$A; actual config path; sleep 12; echo; cat \$A/update-check.yaml; ls \$A; claude plugin list | grep -A1 actual-cli@"
  ;;
refuse)
  # The refusals, run by hand (no --budget, so the reasons show on stderr).
  tags '{"latest":"0.16.0"}'
  fresh misc-refuse $P/bin/actual-final; $O/mkt.sh point t202 >/dev/null
  $O/term.sh $D update-auto-refusals - "$(envline misc-refuse) for e in CI=1 ACTUAL_CLI_SUBPROCESS=1 ACTUAL_NO_UPDATE_CHECK=1; do echo \"== \$e\"; env \$e actual update --auto --agent claude > out.txt; echo \"exit \$?, stdout bytes \$(wc -c < out.txt)\"; done; echo '== as root'; sudo -n env HOME=\$HOME PATH=\$PATH \$HOME/opt/actual update --auto --agent claude > out.txt; echo \"exit \$?, stdout bytes \$(wc -c < out.txt)\"; claude plugin list | grep -A1 actual-cli@"
  ;;
signed)
  # A hand-downloaded copy (no package manager): update --auto downloads the
  # release, checks SHA256SUMS against SHA256SUMS.minisig, and swaps it in.
  # 0.17.0 is signed; 0.18.0 has no SHA256SUMS.minisig and must be refused.
  for v in 0.17.0 0.18.0; do
    tags "{\"latest\":\"$v\"}"
    fresh misc-signed-$v $P/bin/actual-final
    $O/term.sh $D update-auto-direct-${v//./-} - "$(envline misc-signed-$v) actual --version; actual update --auto --agent claude > out.txt; echo \"exit \$?, stdout bytes \$(wc -c < out.txt)\"; actual --version; echo; actual update --auto --agent claude; echo \"second run the same day: exit \$?\""
  done
  tags '{"latest":"0.16.0"}' ;;
notice)
  # The daily notice after a command at a terminal, with 0.18.0 in the cache.
  tags '{"latest":"0.16.0"}'
  for side in before after; do
    bin=$P/bin/actual-main; [ $side = after ] && bin=$P/bin/actual-final
    fresh misc-notice-$side $bin
    A=$P/cl/misc-notice-$side/home/.actualai/actual; mkdir -p $A
    printf 'checked_at: "%s"\nlatest_version: "0.18.0"\nfetched_at: "%s"\n' $(date -u +%Y-%m-%dT%H:%M:%SZ) $(date -u +%Y-%m-%dT%H:%M:%SZ) > $A/update-check.yaml
    $O/term.sh $D notice-$side - "$(envline misc-notice-$side) actual config path"
  done ;;
recovery)
  # Below the supported minimum every command is refused, but self-update
  # still runs and gets a supported release (a hand-downloaded copy here).
  tags '{"latest":"0.17.0","minimum":"0.17.0"}'
  fresh misc-recovery $P/bin/actual-final
  $O/term.sh $D below-minimum-recovery y "$(envline misc-recovery) actual rules ls; echo \"exit \$?\"; echo; actual self-update; echo \"exit \$?\"; echo; actual --version; actual rules ls >/dev/null; echo \"rules ls exit \$?\""
  tags '{"latest":"0.16.0"}' ;;
esac
