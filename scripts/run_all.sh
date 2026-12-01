#!/usr/bin/env bash
# Every case of #985's proof, one after another (they share the marketplace
# pointer, the dist-tags stand-in and Linuxbrew). Log: /tmp/run_all.log
set -u
O=/home/user/workspace/repo/.amp/in/orb-backup/cl
P=/home/user/workspace/proof
cp $P/target-after/debug/actual $P/bin/actual-final
echo "after build: $($P/bin/actual-final --version), head $(cat $P/final/.head)"
echo "before build: $($P/bin/actual-main --version), main 48b0b3f"
rm -rf $P/cl/*-before $P/cl/*-after $P/cl/misc* $P/cl/brew $P/cl/npm-term-* $P/cl/proj-local $P/cl/pnpm-global
for c in migrate update npm refuse; do for s in before after; do
  echo "== claude $c $s"; $O/cases.sh $c $s >/dev/null 2>&1
done; done
for c in oldplugin minimum; do for s in before after; do
  echo "== claude $c $s"; $O/cases2.sh $c $s >/dev/null 2>&1
done; done
for c in selfupdate decline auto notice brewnotice npm edge; do
  echo "== brew/npm $c"; $O/brew_cases.sh $c >/dev/null 2>&1
done
for c in plugin-update lock oldtrigger daily refuse signed recovery; do
  echo "== misc $c"; $O/misc_cases.sh $c >/dev/null 2>&1
done
echo ALL DONE
