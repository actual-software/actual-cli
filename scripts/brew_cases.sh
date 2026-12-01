#!/usr/bin/env bash
# Terminal Homebrew cases on real Linuxbrew 7.0.16 and the live tap
# actual-software/actual (at v0.18.0) with the live npm registry (latest 0.18.0).
# Each case resets the keg to 0.16.0 from the tap's v0.16.0 commit and puts
# the build under test in it.
set -uo pipefail
O=/home/user/workspace/repo/.amp/in/orb-backup/cl
P=/home/user/workspace/proof
D=$P/cl/brew
TAP=https://github.com/actual-software/homebrew-actual
mkdir -p $D/home
ENV="export HOME=$D/home PATH=/home/linuxbrew/.linuxbrew/bin:/usr/local/bin:/usr/bin:/bin HOMEBREW_NO_ENV_HINTS=1 ACTUAL_NO_TELEMETRY=1;"
state() { { echo "=== $1"; PATH=/home/linuxbrew/.linuxbrew/bin:$PATH brew list --versions actual; git -C "$(PATH=/home/linuxbrew/.linuxbrew/bin:$PATH brew --repo actual-software/actual)" log --oneline -1; /home/linuxbrew/.linuxbrew/bin/actual --version; } 2>&1 | tee -a $D/facts.txt; }
reset() { rm -rf $D/home; mkdir -p $D/home; $O/brew_reset.sh $TAP "$1" | tee -a $D/facts.txt; }

case $1 in
selfupdate)
  for side in before after; do
    bin=$P/bin/actual-main; [ $side = after ] && bin=$P/bin/actual-final
    reset $bin; state "before: self-update-$side"
    $O/term.sh $D self-update-$side y "$ENV actual self-update"
    state "after: self-update-$side"
  done ;;
refusals)
  # The kept refusals, on a Homebrew install with 0.18.0 out: CI, inside an
  # actual subprocess, update checks off, root, and no terminal (piped).
  for side in before after; do
    bin=$P/bin/actual-main; [ $side = after ] && bin=$P/bin/actual-final
    reset $bin; state "before: refusals-$side"
    $O/term.sh $D refuse-ci-$side - "$ENV CI=1 actual self-update"
    $O/term.sh $D refuse-subprocess-$side - "$ENV ACTUAL_CLI_SUBPROCESS=1 actual self-update"
    $O/term.sh $D refuse-checks-off-$side - "$ENV ACTUAL_NO_UPDATE_CHECK=1 actual self-update"
    $O/term.sh $D refuse-root-$side - "$ENV sudo env PATH=\$PATH HOME=$D/home actual self-update"
    $O/term.sh $D refuse-no-terminal-$side - "$ENV actual self-update < /dev/null 2>&1 | cat; echo \"actual exit: \${PIPESTATUS[0]}\""
    state "after: refusals-$side"
  done ;;
decline)
  reset $P/bin/actual-final; state "before: decline"
  $O/term.sh $D decline n "$ENV actual self-update"
  state "after: decline" ;;
auto)
  reset $P/bin/actual-final; state "before: update-auto"
  $O/term.sh $D update-auto - "$ENV actual update --auto --agent claude > $D/update-auto.stdout; echo \"exit \$?; bytes on stdout: \$(wc -c < $D/update-auto.stdout)\""
  state "after: update-auto" ;;
notice)
  for side in before after; do
    bin=$P/bin/actual-main; [ $side = after ] && bin=$P/bin/actual-final
    reset $bin
    $O/term.sh $D version-$side - "$ENV actual version; actual version --json | grep upgrade_command"
  done ;;
npm)
  # A user-owned npm prefix holding the real @actualai/actual@0.17.0 package,
  # its platform binary replaced by the build under test (reporting 0.16.0).
  for side in before after; do
    bin=$P/bin/actual-main; [ $side = after ] && bin=$P/bin/actual-final
    N=$P/cl/npm-term-$side; rm -rf $N; mkdir -p $N/home
    npm install -g --prefix $N/prefix @actualai/actual@0.17.0 >/dev/null 2>&1
    PLAT=$(find $N/prefix/lib/node_modules/@actualai -type f -name actual -path '*actual-linux*' | head -1)
    chmod u+w $PLAT; cp $bin $PLAT
    NENV="export HOME=$N/home PATH=$N/prefix/bin:/usr/local/bin:/usr/bin:/bin ACTUAL_NO_TELEMETRY=1;"
    { echo "=== before: npm self-update-$side"; $N/prefix/bin/actual --version; npm ls -g --prefix $N/prefix 2>&1 | grep actual; } | tee -a $D/facts.txt
    $O/term.sh $D npm-self-update-$side y "$NENV actual self-update"
    { echo "=== after: npm self-update-$side"; $N/prefix/bin/actual --version; npm ls -g --prefix $N/prefix 2>&1 | grep actual; } | tee -a $D/facts.txt
  done ;;
edge)
  # The failure paths, end to end, on the after build.
  bin=$P/bin/actual-final
  # 11: brew update itself fails (the tap's remote can't be reached).
  reset $bin; git -C "$(PATH=/home/linuxbrew/.linuxbrew/bin:$PATH brew --repo actual-software/actual)" remote set-url origin http://127.0.0.1:9/homebrew-actual.git
  state "before: brew-update-fails"
  $O/term.sh $D brew-update-fails y "$ENV actual self-update"
  state "after: brew-update-fails"
  # 12: the tap lags npm: its remote is a mirror stuck at the v0.16.0 commit.
  M=$P/vg/git/tap-stale.git; rm -rf $M; git clone -q --bare $TAP $M; git -C $M update-ref refs/heads/main 01d176a
  reset $bin; git -C "$(PATH=/home/linuxbrew/.linuxbrew/bin:$PATH brew --repo actual-software/actual)" remote set-url origin file://$M
  state "before: tap-lags"
  $O/term.sh $D tap-lags y "$ENV actual self-update"
  state "after: tap-lags"
  # 13: two runs at once, both answer y.
  reset $bin; state "before: two-at-once"
  $O/term.sh $D two-at-once-1 y "$ENV actual self-update" > $D/two1.st &
  sleep 0.3
  $O/term.sh $D two-at-once-2 y "$ENV actual self-update" > $D/two2.st &
  wait
  echo "upgrades across both: $(cat $D/two-at-once-1.full.txt $D/two-at-once-2.full.txt | grep -c '==> Upgrading')" | tee -a $D/facts.txt
  state "after: two-at-once"
  # 7: an npm prefix owned by root.
  R=/opt/npm-root-985; sudo -n rm -rf $R; sudo -n npm install -g --prefix $R @actualai/actual@0.17.0 >/dev/null 2>&1
  PLAT=$(sudo -n find $R/lib/node_modules/@actualai -type f -name actual -path '*actual-linux*' | head -1); sudo -n cp $bin $PLAT
  echo "=== before: npm-root-prefix: $($R/bin/actual --version)" | tee -a $D/facts.txt
  $O/term.sh $D npm-root-prefix y "export HOME=$D/home PATH=$R/bin:/usr/local/bin:/usr/bin:/bin ACTUAL_NO_TELEMETRY=1; actual self-update"
  echo "=== after: npm-root-prefix: $($R/bin/actual --version)" | tee -a $D/facts.txt
  # 8: a project's own node_modules copy, with a planted npm first on PATH.
  J=$P/cl/proj-local; rm -rf $J; mkdir -p $J/plant; cd $J; npm init -y >/dev/null; npm install @actualai/actual@0.17.0 >/dev/null 2>&1
  PLAT=$(find $J/node_modules/@actualai -type f -name actual -path '*actual-linux*' | head -1); cp $bin $PLAT
  printf '#!/bin/sh\necho planted npm ran >> %s/planted.log\n' $J > $J/plant/npm; chmod +x $J/plant/npm; cp $J/plant/npm $J/npm
  $O/term.sh $D project-local - "export HOME=$D/home PATH=$J/plant:/usr/local/bin:/usr/bin:/bin ACTUAL_NO_TELEMETRY=1; cd $J; ./node_modules/.bin/actual self-update; echo; ls $J/planted.log 2>&1"
  # 14: a pnpm global install, with a decoy npm first on PATH.
  Q=$P/cl/pnpm-global; rm -rf $Q; mkdir -p $Q/pnpm $Q/plant
  PNPM_HOME=$Q/pnpm PATH=$Q/pnpm/bin:$Q/pnpm:$PATH pnpm add -g @actualai/actual@0.17.0 >/dev/null 2>&1
  PLAT=$(find $Q/pnpm -type f -name actual -path '*actual-linux*' | head -1); cp $bin $PLAT
  printf '#!/bin/sh\necho decoy npm ran >> %s/decoy.log\n' $Q > $Q/plant/npm; chmod +x $Q/plant/npm
  $O/term.sh $D pnpm-global - "export HOME=$D/home PNPM_HOME=$Q/pnpm PATH=$Q/plant:$Q/pnpm/bin:/usr/local/bin:/usr/bin:/bin ACTUAL_NO_TELEMETRY=1; actual self-update; echo; ls $Q/decoy.log 2>&1"
  ;;
brewnotice)
  # The daily notice on a Homebrew install, with 0.18.0 in the cache.
  for side in before after; do
    bin=$P/bin/actual-main; [ $side = after ] && bin=$P/bin/actual-final
    reset $bin; A=$D/home/.actualai/actual; mkdir -p $A
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    printf 'checked_at: "%s"\nlatest_version: "0.18.0"\nfetched_at: "%s"\n' $now $now > $A/update-check.yaml
    $O/term.sh $D brew-notice-$side - "$ENV actual config path"
  done ;;
esac
