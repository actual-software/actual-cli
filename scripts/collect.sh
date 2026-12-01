#!/usr/bin/env bash
# Copy the proof evidence into the pr985-proof branch worktree of actual-cli.
#   collect.sh            copies (screens, recordings, transcripts, facts, CLI call logs)
set -euo pipefail
P=/home/user/workspace/proof
A=$P/assets
R=/home/user/workspace/repos/actual-cli
if [ ! -d $A/.git ] && [ ! -f $A/.git ]; then
  git -C $R worktree add -q --detach $A
  git -C $A checkout -q --orphan pr985-proof
  git -C $A rm -rqf . >/dev/null
fi
find $A -mindepth 1 -maxdepth 1 ! -name .git -exec rm -rf {} +
# Claude Code sessions
for d in $P/cl/*-before $P/cl/*-after; do
  n=$(basename $d); [ -d $d/home ] || continue
  case $n in npm-term-*) continue ;; esac
  mkdir -p $A/claude/$n
  cp $d/*.png $d/*.txt $d/*.cast $d/*.jsonl $A/claude/$n/ 2>/dev/null || true
  cp $d/facts.txt $d/calls.log $A/claude/$n/ 2>/dev/null || true
  rm -f $A/claude/$n/*.html
done
# Terminal runs
for g in brew misc; do
  [ -d $P/cl/$g ] || continue
  mkdir -p $A/terminal/$g
  for f in $P/cl/$g/*.png; do b=${f%.png}; n=$(basename $b)
    cp $f $A/terminal/$g/; cp $b.full.txt $A/terminal/$g/$n.txt; cp $b.cast $A/terminal/$g/ 2>/dev/null || true
  done
  cp $P/cl/$g/facts.txt $A/terminal/$g/ 2>/dev/null || true
done
cp /home/user/workspace/repo/.amp/in/orb-backup/cl/*.sh $A/ 2>/dev/null; mkdir -p $A/scripts; mv $A/*.sh $A/scripts/
du -sh $A; find $A -type f ! -path '*/.git/*' | wc -l
