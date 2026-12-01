#!/usr/bin/env bash
# Render a saved `tmux capture-pane -e` file: render.sh <in.ans> <out.png> [title]
set -euo pipefail
src=$1 out=$2 title=${3:-}; base=${out%.png}
python3 - "$src" "$base.html" "$title" <<'PY'
import sys, re
from ansi2html import Ansi2HTMLConverter
src, dst, title = sys.argv[1:4]
raw = re.sub(r"\x1b\]8;[^\x07\x1b]*(\x07|\x1b\\)", "", open(src, errors="replace").read())
html = Ansi2HTMLConverter(dark_bg=True, scheme="xterm", title=title).convert(raw)
style = ("<style>body{margin:0;background:#1e1e1e} .body_foreground{font:13px/1.25 'DejaVu Sans Mono',monospace}"
         " pre{padding:10px 12px;margin:0;white-space:pre} .cap{font:12px sans-serif;color:#ccc;background:#333;padding:4px 12px}</style>")
cap = f"<div class='cap'>{title}</div>" if title else ""
html = html.replace("</head>", style + "</head>").replace('<pre class="ansi2html-content">', cap + '<pre class="ansi2html-content">')
open(dst, "w").write(html)
PY
agent-browser --session shots open "file://$base.html" >/dev/null
agent-browser --session shots set viewport 1240 760 2 >/dev/null
agent-browser --session shots screenshot --full "$out" >/dev/null
rm -f "$base.html"; echo "$out"
