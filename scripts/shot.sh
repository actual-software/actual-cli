#!/usr/bin/env bash
# Screenshot a tmux pane as it looks: shot.sh <tmux socket> <target> <out.png> [title]
# Writes <out>.txt (plain text) and <out>.html beside the PNG.
set -euo pipefail
sock=$1 target=$2 out=$3 title=${4:-}
base=${out%.png}
tmux -L "$sock" capture-pane -p -t "$target" > "$base.txt"
tmux -L "$sock" capture-pane -e -p -t "$target" > "$base.ans"
python3 - "$base.ans" "$base.html" "$title" <<'EOF'
import sys
from ansi2html import Ansi2HTMLConverter
src, dst, title = sys.argv[1], sys.argv[2], sys.argv[3]
conv = Ansi2HTMLConverter(dark_bg=True, scheme="xterm", title=title)
import re
raw = open(src, errors="replace").read()
raw = re.sub(r"\x1b\]8;[^\x07\x1b]*(\x07|\x1b\\)", "", raw)  # hyperlinks
html = conv.convert(raw)
style = ("<style>body{margin:0;background:#1e1e1e} .body_foreground{font:13px/1.25 'DejaVu Sans Mono',monospace}"
         " pre{padding:10px 12px;margin:0;white-space:pre} .cap{font:12px sans-serif;color:#ccc;background:#333;padding:4px 12px}</style>")
cap = f"<div class='cap'>{title}</div>" if title else ""
html = html.replace("</head>", style + "</head>").replace("<pre class=\"ansi2html-content\">", cap + "<pre class=\"ansi2html-content\">")
open(dst, "w").write(html)
EOF
rm -f "$base.ans"
agent-browser --session shots open "file://$base.html" >/dev/null
agent-browser --session shots set viewport 1240 760 2 >/dev/null
agent-browser --session shots screenshot --full "$out" >/dev/null
echo "$out"
