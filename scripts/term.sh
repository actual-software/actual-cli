#!/usr/bin/env bash
# A terminal command run as a person would, recorded and screenshotted.
#   term.sh <dir> <label> <answer|-> <command...>
# Runs the command in tmux (socket term, 150x40) under asciinema, types
# <answer> + Enter at the first "[y/N]" prompt (- for none), waits for it to
# exit, and keeps <dir>/<label>.png/.txt/.html/.cast. The pane shows the
# command line and its exit status.
set -uo pipefail
dir=$1 label=$2 answer=$3; shift 3
SHOT=/home/user/workspace/repo/.amp/in/orb-backup/cl/shot.sh
mkdir -p "$dir"; S=term T=${label//./-}
tmux -L $S kill-session -t "$T" 2>/dev/null
printf '%s\n' "$*" > "$dir/$label.cmd"
cat > "$dir/$label.run" <<EOF
#!/usr/bin/env bash
printf '\$ %s\n' "\$(sed 's/^export [^;]*; *//' $dir/$label.cmd)"
bash $dir/$label.cmd
echo "[exit status \$?]"
sleep 600
EOF
chmod +x "$dir/$label.run"
tmux -L $S new-session -d -s "$T" -x 150 -y 40 "asciinema rec -q --overwrite -c $dir/$label.run $dir/$label.cast"
answered=0
for _ in $(seq 1 600); do
  sleep 1
  text=$(tmux -L $S capture-pane -p -t "$T" -S -200)
  if [ $answered = 0 ] && [ "$answer" != - ] && grep -q '\[y/N\]' <<<"$text"; then
    sleep 1; tmux -L $S send-keys -t "$T" -l "$answer"; tmux -L $S send-keys -t "$T" Enter; answered=1
  fi
  grep -q '^\[exit status [0-9]*\]' <<<"$text" && break
done
tmux -L $S capture-pane -p -t "$T" -S -500 > "$dir/$label.full.txt"
$SHOT $S "$T" "$dir/$label.png" "$label: $(date -u +%FT%TZ)" >/dev/null
tmux -L $S kill-session -t "$T"
grep '^\[exit status' "$dir/$label.full.txt"
