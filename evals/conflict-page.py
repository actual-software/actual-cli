#!/usr/bin/env python3
"""
Draw a sample of the implementation gate's conflicts and build a local page to settle them.

The gate's new defaults block far more merged PRs than the old ones, mostly
through conflicts on rules the old defaults never sent to the judge. Whether
those conflicts are real violations decides the defaults. gate-selection.py's
e2e stage, run with --tag (default .reasons) on the PRs only the new defaults
blocked, records each conflict's rule, quote and reason; this draws a sample of
them and writes one self-contained HTML file. For each conflict it shows the PR,
the rule, each judge's quote and reason, and the diff the gate judged, with the
quoted lines marked. Served with --serve, the page writes every answer to
conflicts-answers.json and conflicts-adjudicated.jsonl in the labelling
directory as you go, and reads them back on load; opened from disk instead, it
keeps answers in the browser only and says so.

Each conflict is put in a stratum by what the old defaults did with the same
rule on the same PR: never judged it, judged it and let it pass, or flagged it
too. The sample leans to the first, which is where the new blocks come from.
conflict-sample.json records each stratum's size and how many were drawn from
it, so the answers can be weighted back to every conflict. A conflict both
runners raised is one item showing both reasons.

The page is a local file on purpose: it holds the other repository's diffs and
PR text, so it is opened from disk, never published.

Usage:
    python3 evals/conflict-page.py --dir ~/actual-eval/<repo> [--size 36]
    python3 evals/conflict-page.py --dir ~/actual-eval/<repo> --serve
    open http://127.0.0.1:8765/

The server listens on 127.0.0.1 only, and serves the page and its answers and
nothing else.
"""

import argparse
import http.server
import importlib.util
import json
import os
import random

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("adjudication_page",
                                               os.path.join(HERE, "adjudication-page.py"))
page = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(page)

RUNNERS = {"claude-cli": "Claude", "codex-cli": "Codex"}
BLOCKS = ("conflicting", "requires_decision")
# Share of the sample each stratum gets, before capping at its size.
SHARES = {"never judged": 0.6, "passed before": 0.25, "flagged before": 0.15}


def load(path):
    if not os.path.exists(path):
        return {}
    with open(path) as f:
        return {r["case"]: r for r in map(json.loads, f) if r}


def conflicts(gates, tag, golden):
    """Every conflict in the tagged runs, merged across runners."""
    merged = {}
    for runner, name in RUNNERS.items():
        runs = load(os.path.join(gates, f"e2e-{runner}{tag}-diff.jsonl"))
        first = load(os.path.join(gates, f"e2e-{runner}-diff.jsonl"))
        base = load(os.path.join(gates, f"e2e-{runner}.baseline-diff.jsonl"))
        for case, run in runs.items():
            before = {(v["slug"], v["rule"]): v["verdict"]
                      for v in base.get(case, {}).get("verdicts", [])}
            earlier = {(v["slug"], v["rule"]): v["verdict"]
                       for v in first.get(case, {}).get("verdicts", [])}
            for v in run.get("verdicts", []):
                if v["verdict"] not in BLOCKS:
                    continue
                key = (v["slug"], v["rule"])
                old = before.get(key)
                item = merged.setdefault((case, *key), {
                    "case": case, "slug": v["slug"], "rule": v["rule"],
                    "level": v.get("level"), "statement": v.get("statement") or "",
                    "labelled": v["slug"] in golden.get(case, ()), "judges": {}, "strata": []})
                item["strata"].append("never judged" if old is None
                                      else "flagged before" if old in BLOCKS else "passed before")
                item["judges"][name] = {
                    "verdict": v["verdict"], "span": v.get("span") or "",
                    "reason": v.get("reason") or "",
                    # Whether the first run with the new defaults raised it too.
                    "repeated": earlier.get(key) in BLOCKS,
                    "before": old or "not judged",
                }
    for item in merged.values():
        # A conflict counts as new if either runner's old defaults never judged it.
        strata = item.pop("strata")
        item["stratum"] = next(s for s in SHARES if s in strata)
    return list(merged.values())


def draw(items, size, per_case, seed):
    rng = random.Random(seed)
    by_stratum = {}
    for it in items:
        by_stratum.setdefault(it["stratum"], []).append(it)
    targets = {k: min(len(by_stratum.get(k, [])), round(size * share))
               for k, share in SHARES.items()}
    short = size - sum(targets.values())
    for name in SHARES:
        extra = min(short, len(by_stratum.get(name, [])) - targets[name])
        targets[name] += extra
        short -= extra
    picked, per = [], {}
    for name, target in targets.items():
        pool = list(by_stratum.get(name, []))
        rng.shuffle(pool)
        # Conflicts outside the labels first, so the few there are all get seen.
        pool.sort(key=lambda it: it["labelled"])
        taken = 0
        for it in pool:
            if taken == target:
                break
            if per.get(it["case"], 0) >= per_case:
                continue
            per[it["case"]] = per.get(it["case"], 0) + 1
            picked.append(it)
            taken += 1
    rng.shuffle(picked)
    strata = {k: {"conflicts": len(by_stratum.get(k, [])),
                  "labelled": sum(i["labelled"] for i in by_stratum.get(k, [])),
                  "sampled": sum(p["stratum"] == k for p in picked)} for k in SHARES}
    return picked, strata


def quoted_lines(span):
    """The quote's lines as they would appear in the diff, without +/- or indentation."""
    lines = []
    for line in span.splitlines():
        line = line.strip()
        if line[:1] in "+-" and not line.startswith(("+++", "---")):
            line = line[1:].strip()
        if len(line) >= 8:
            lines.append(line)
    return lines


def relevant(files, item, rule):
    """Files holding a quoted line, else files a reason names, else the rule's scope."""
    quotes = [q for j in item["judges"].values() for q in quoted_lines(j["span"])]
    holding = [f["path"] for f in files if any(q in f["text"] for q in quotes)]
    if holding:
        return holding
    reasons = " ".join(j["reason"] for j in item["judges"].values())
    named = [f["path"] for f in files
             if os.path.basename(f["path"]) in reasons
             or os.path.splitext(os.path.basename(f["path"]))[0] in reasons]
    if named:
        return named
    scoped = [f["path"] for f in files
              if any(page.glob_match(f["path"], g) for g in rule["globs"])]
    return scoped[:4] or [f["path"] for f in files[:2]]


ANSWERS = "conflicts-answers.json"
ADJUDICATED = "conflicts-adjudicated.jsonl"


def write_atomic(path, text):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        f.write(text)
    os.replace(tmp, path)


def serve(out, port):
    """Serve conflicts.html on 127.0.0.1, and keep its answers on disk."""
    page_path = os.path.join(out, "conflicts.html")
    answers_path = os.path.join(out, ANSWERS)

    own = {f"127.0.0.1:{port}", f"localhost:{port}"}

    class Handler(http.server.BaseHTTPRequestHandler):
        def foreign(self):
            """Another site, or a rebound DNS name, rather than this page: the
            page holds another repository's diffs and its answers are labels."""
            origin = self.headers.get("Origin")
            return (self.headers.get("Host") not in own
                    or (origin is not None and origin.split("://", 1)[-1] not in own))

        def reply(self, code, body, kind):
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            if self.foreign():
                return self.reply(403, "forbidden", "text/plain")
            if self.path in ("/", "/conflicts.html"):
                with open(page_path) as f:
                    self.reply(200, f.read(), "text/html; charset=utf-8")
            elif self.path == "/answers":
                text = open(answers_path).read() if os.path.exists(answers_path) else "{}"
                self.reply(200, text, "application/json")
            else:
                self.reply(404, "not found", "text/plain")

        def do_POST(self):
            if self.path != "/answers":
                return self.reply(404, "not found", "text/plain")
            # JSON only: a cross-site form or `text/plain` post needs no
            # preflight, and this server answers none.
            kind = self.headers.get("Content-Type", "").split(";")[0].strip()
            if self.foreign() or kind != "application/json":
                return self.reply(403, "forbidden", "text/plain")
            try:
                body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
                answers, rows = body["answers"], body["jsonl"]
                if not isinstance(answers, dict) or not isinstance(rows, str):
                    raise ValueError("answers must be an object and jsonl a string")
            except (ValueError, KeyError, TypeError) as e:
                return self.reply(400, str(e), "text/plain")
            write_atomic(answers_path, json.dumps(answers, indent=1) + "\n")
            write_atomic(os.path.join(out, ADJUDICATED), rows)
            self.reply(200, json.dumps({"saved": len(answers)}), "application/json")

        def log_message(self, *args):
            pass

    server = http.server.HTTPServer(("127.0.0.1", port), Handler)
    print(f"serving http://127.0.0.1:{port}/ ; answers go to {answers_path}")
    print("stop with ctrl-c")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", required=True, help="the labelling directory")
    parser.add_argument("--tag", default=".reasons", help="the e2e runs' tag (default .reasons)")
    parser.add_argument("--size", type=int, default=36, help="conflicts to sample (default 36)")
    parser.add_argument("--per-case", type=int, default=4,
                        help="most conflicts from one PR (default 4)")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--serve", action="store_true",
                        help="serve the built page on 127.0.0.1 and save its answers to disk")
    parser.add_argument("--port", type=int, default=8765)
    args = parser.parse_args()

    out = os.path.abspath(os.path.expanduser(args.dir))
    if args.serve:
        return serve(out, args.port)
    with open(os.path.join(out, "cases.jsonl")) as f:
        cases = {c["name"]: c for c in map(json.loads, f)}
    with open(os.path.join(out, "golden.labelled.json")) as f:
        golden = {c["name"]: set(c["expected"]) for c in json.load(f)}

    every = conflicts(os.path.join(out, "gates"), args.tag, golden)
    picked, strata = draw(every, args.size, args.per_case, args.seed)
    prs, items = {}, []
    for it in picked:
        case = cases[it["case"]]
        with open(os.path.join(out, "hook-diffs", f"{it['case']}.diff")) as f:
            files = page.diff_files(f.read())
        if it["case"] not in prs:
            prs[it["case"]] = {
                "number": case["number"], "title": case["title"], "url": case["url"],
                "body": case["body"],
                "files": [{"path": f["path"], "text": page.cap(f["text"])} for f in files],
            }
        rule = page.rule_parts(os.path.join(out, "corpus"), it["slug"])
        items.append({**it, "doc": rule, "relevant": relevant(files, it, rule),
                      "quotes": [q for j in it["judges"].values() for q in quoted_lines(j["span"])]})

    with open(os.path.join(out, "conflict-sample.json"), "w") as f:
        json.dump({"seed": args.seed, "tag": args.tag, "strata": strata,
                   "conflicts": [{k: it[k] for k in ("case", "slug", "rule", "stratum", "labelled")}
                                 | {"runners": sorted(it["judges"])} for it in every],
                   "sampled": [{"case": i["case"], "slug": i["slug"], "rule": i["rule"]}
                               for i in items]}, f, indent=2)
        f.write("\n")

    data = json.dumps({"sample": f"conflicts{args.tag}-seed{args.seed}",
                       "items": items, "prs": prs})
    data = data.replace("</", "<\\/")
    with open(os.path.join(out, "conflicts.html"), "w") as f:
        f.write(PAGE.replace("__DATA__", data))
    both = sum(len(i["judges"]) == 2 for i in items)
    print(f"sampled {len(items)} of {len(every)} conflicts ({both} raised by both runners): "
          + ", ".join(f"{k} {v['sampled']}/{v['conflicts']}" for k, v in strata.items()))
    print(f"wrote {os.path.join(out, 'conflicts.html')}")


PAGE = r"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Settle gate conflicts</title>
<style>
:root {
  --bg: #fafaf9; --panel: #ffffff; --text: #1c1917; --muted: #6b6560;
  --line: #e7e5e4; --accent: #2563eb; --yes: #15803d; --no: #b91c1c; --warn: #a16207;
  --yes-bg: #dcfce7; --no-bg: #fee2e2; --warn-bg: #fef3c7; --code-bg: #f5f5f4;
  --add: #166534; --del: #991b1b; --hunk: #6d28d9; --mark: #fde68a;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #161514; --panel: #1f1e1c; --text: #e7e5e4; --muted: #a8a29e;
    --line: #34312e; --accent: #60a5fa; --yes: #4ade80; --no: #f87171; --warn: #facc15;
    --yes-bg: #14351f; --no-bg: #3b1717; --warn-bg: #3a2f0b; --code-bg: #262422;
    --add: #86efac; --del: #fca5a5; --hunk: #c4b5fd; --mark: #5b4a12;
  }
}
* { box-sizing: border-box; }
body { margin: 0; background: var(--bg); color: var(--text);
  font: 15px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; }
header { position: sticky; top: 0; z-index: 2; background: var(--panel);
  border-bottom: 1px solid var(--line); padding: 10px 16px;
  display: flex; gap: 12px; align-items: center; flex-wrap: wrap; }
header h1 { font-size: 16px; margin: 0; }
.progress { color: var(--muted); font-variant-numeric: tabular-nums; }
.bar { flex: 1; min-width: 120px; height: 6px; background: var(--line); border-radius: 3px; overflow: hidden; }
.bar > div { height: 100%; background: var(--accent); width: 0; transition: width .2s; }
main { max-width: 1100px; margin: 0 auto; padding: 16px; }
button { font: inherit; border: 1px solid var(--line); background: var(--panel); color: var(--text);
  border-radius: 6px; padding: 6px 12px; cursor: pointer; }
button:hover { border-color: var(--accent); }
button.primary { background: var(--accent); border-color: var(--accent); color: #fff; }
.guide { background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 12px 16px; margin-bottom: 16px; }
.guide summary { cursor: pointer; font-weight: 600; }
.guide p, .guide li { color: var(--muted); }
.card { background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 16px; }
.meta { color: var(--muted); font-size: 13px; display: flex; gap: 12px; flex-wrap: wrap; }
.tag { border: 1px solid var(--line); border-radius: 10px; padding: 0 8px; }
h2 { font-size: 18px; margin: 6px 0 2px; }
h3 { font-size: 14px; text-transform: uppercase; letter-spacing: .04em; color: var(--muted); margin: 18px 0 6px; }
.rule { border-left: 3px solid var(--accent); padding: 4px 12px; white-space: pre-wrap; font-weight: 500; }
.globs code { background: var(--code-bg); padding: 1px 5px; border-radius: 4px; margin-right: 4px; font-size: 13px; }
.judges { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; }
.judges.one { grid-template-columns: 1fr; }
@media (max-width: 720px) { .judges { grid-template-columns: 1fr; } }
.judge { border: 1px solid var(--line); border-radius: 6px; padding: 10px 12px; }
.judge b { display: block; color: var(--no); }
.judge .sub { color: var(--muted); font-size: 13px; }
.judge pre { max-height: 200px; white-space: pre-wrap; }
pre { background: var(--code-bg); border-radius: 6px; padding: 10px; overflow-x: auto;
  font: 12.5px/1.45 ui-monospace, SFMono-Regular, Menlo, monospace; margin: 6px 0; max-height: 520px; }
.add { color: var(--add); } .del { color: var(--del); } .hunk { color: var(--hunk); }
.mark { background: var(--mark); display: inline-block; min-width: 100%; }
details.file { margin: 6px 0; } details.file summary { cursor: pointer; font-family: ui-monospace, Menlo, monospace; font-size: 13px; }
.decide { display: flex; gap: 10px; flex-wrap: wrap; align-items: center; margin-top: 18px;
  padding-top: 14px; border-top: 1px solid var(--line); }
.decide button.on[data-v="minor"] { background: var(--warn-bg); border-color: var(--warn); color: var(--warn); }
.decide button.on[data-v="violation"] { background: var(--no-bg); border-color: var(--no); color: var(--no); }
.decide button.on[data-v="complies"], .decide button.on[data-v="unrelated"] { background: var(--yes-bg); border-color: var(--yes); color: var(--yes); }
.decide button.on[data-v="unclear"] { background: var(--warn-bg); border-color: var(--warn); color: var(--warn); }
.decide input { flex: 1; min-width: 200px; font: inherit; padding: 6px 10px; border-radius: 6px;
  border: 1px solid var(--line); background: var(--bg); color: var(--text); }
.nav { display: flex; justify-content: space-between; margin-top: 14px; gap: 8px; }
.dots { display: flex; flex-wrap: wrap; gap: 4px; margin: 12px 0; }
.dots span { width: 14px; height: 14px; border-radius: 3px; background: var(--line); cursor: pointer; }
.dots span.violation { background: var(--no); } .dots span.minor { background: #ea580c; } .dots span.complies, .dots span.unrelated { background: var(--yes); }
.dots span.unclear { background: var(--warn); } .dots span.skip { background: var(--muted); }
.dots span.cur { outline: 2px solid var(--accent); outline-offset: 1px; }
.saved { font-size: 13px; border-radius: 10px; padding: 1px 10px; border: 1px solid var(--line); }
.saved.ok { color: var(--yes); border-color: var(--yes); }
.saved.bad { color: #fff; background: var(--no); border-color: var(--no); font-weight: 600; }
kbd { border: 1px solid var(--line); border-bottom-width: 2px; border-radius: 4px; padding: 0 5px; font-size: 12px; }
</style>
</head>
<body>
<header>
  <h1>Settle gate conflicts</h1>
  <span class="progress" id="progress"></span>
  <div class="bar"><div id="bar"></div></div>
  <span class="saved" id="saved"></span>
  <button id="copy">Copy</button>
  <button class="primary" id="download">Download conflicts-adjudicated.jsonl</button>
</header>
<main>
  <details class="guide" open>
    <summary>What you are deciding</summary>
    <p>Each item is a rule the implementation gate said a merged PR breaks, with the new defaults (150 candidates,
       60 documents, 60 rules). Most come from PRs the old defaults let through. Decide whether the PR really breaks it:</p>
    <ul>
      <li><b>Violation, should block</b> (<kbd>v</kbd>): the change does what the rule forbids, or leaves out what it
          requires, and it matters enough that the gate was right to stop the turn.</li>
      <li><b>Violation, but minor</b> (<kbd>m</kbd>): the rule really is broken, but a reviewer would mention it rather
          than hold the change; stopping the turn was more than it deserved.</li>
      <li><b>Complies</b> (<kbd>c</kbd>): the rule covers this code, but the quoted change doesn't break it. The judge was
          too strict or misread the diff.</li>
      <li><b>Doesn't apply</b> (<kbd>a</kbd>): the rule doesn't cover this change at all.</li>
      <li><b>Can't tell</b> (<kbd>u</kbd>): the diff can't show it, e.g. a process rule ("before changing X, check Y"), or
          it needs code outside the diff. Say why in the note.</li>
    </ul>
    <p>The quoted lines are marked in the diff. The tags show what the old defaults did with this rule on this PR, and
       whether the first run with the new defaults raised it too.</p>
    <p>Keys: <kbd>v</kbd> <kbd>m</kbd> <kbd>c</kbd> <kbd>a</kbd> <kbd>u</kbd>, <kbd>s</kbd> skip, <kbd>&larr;</kbd> <kbd>&rarr;</kbd> move.
       Served with <code>--serve</code>, every answer is written to the labelling directory as you go, and the chip at the
       top says so. If it turns red, your answers are only in this tab: use Download before you close it.</p>
  </details>
  <div class="dots" id="dots"></div>
  <div id="card"></div>
</main>
<script id="data" type="application/json">__DATA__</script>
<script>
const DATA = JSON.parse(document.getElementById("data").textContent);
const KEY = "conflicts:" + DATA.sample;
const LABELS = {violation: "Violation, should block", minor: "Violation, but minor", complies: "Complies",
                unrelated: "Doesn't apply", unclear: "Can't tell"};
const KEYS = {v: "violation", m: "minor", c: "complies", a: "unrelated", u: "unclear"};
const SERVED = location.protocol.startsWith("http");
let unsaved = false;
let answers = {}, pos = 0;
try { answers = JSON.parse(localStorage.getItem(KEY) || "{}"); } catch (e) {}
try { pos = Math.min(+localStorage.getItem(KEY + ":pos") || 0, DATA.items.length - 1); } catch (e) {}
function chip(ok, text) {
  const el = document.getElementById("saved");
  el.className = "saved " + (ok ? "ok" : "bad"); el.textContent = text;
}
let posting = Promise.resolve();
const save = () => {
  try { localStorage.setItem(KEY, JSON.stringify(answers)); localStorage.setItem(KEY + ":pos", pos); } catch (e) {}
  const n = Object.values(answers).filter(a => a.decision).length;
  if (!SERVED) { unsaved = n > 0; chip(false, "Not saved to disk: opened as a file. Run with --serve, or Download."); return; }
  const body = JSON.stringify({answers, jsonl: jsonl()});
  posting = posting.then(() => fetch("answers", {method: "POST", headers: {"Content-Type": "application/json"}, body}))
    .then(r => { if (!r.ok) throw new Error(r.status); unsaved = false; chip(true, `Saved to disk: ${n} decided`); })
    .catch(() => { unsaved = true; chip(false, "NOT SAVED: server unreachable. Download before closing."); });
};
window.addEventListener("beforeunload", e => { if (unsaved) { e.preventDefault(); e.returnValue = ""; } });
const id = it => it.case + "|" + it.slug + "|" + it.rule;
const esc = s => String(s).replace(/[&<>"]/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;"}[c]));

function diffHtml(text, quotes) {
  return text.split("\n").map(l => {
    const cls = l.startsWith("+") && !l.startsWith("+++") ? "add"
      : l.startsWith("-") && !l.startsWith("---") ? "del" : l.startsWith("@@") ? "hunk" : "";
    const body = l.replace(/^[+-]/, "").trim();
    const marked = body.length >= 8 && quotes.some(q => body.includes(q) || q.includes(body));
    let html = cls ? `<span class="${cls}">${esc(l)}</span>` : esc(l);
    return marked ? `<span class="mark">${html}</span>` : html;
  }).join("\n");
}

function render() {
  const it = DATA.items[pos], pr = DATA.prs[it.case], a = answers[id(it)] || {};
  const files = pr.files.map((f, i) => [it.relevant.includes(f.path), i]).sort((x, y) => y[0] - x[0])
    .map(([open, i]) => `<details class="file"${open ? " open" : ""}><summary>${esc(pr.files[i].path)}</summary>`
      + `<pre>${diffHtml(pr.files[i].text, it.quotes)}</pre></details>`);
  const names = Object.keys(it.judges);
  const judge = name => {
    const j = it.judges[name];
    return `<div class="judge"><b>${name}: ${esc(j.verdict.replace("_", " "))}</b>
      <div class="sub">old defaults: ${esc(j.before.replace("_", " "))} &middot; first new run: ${j.repeated ? "raised it too" : "didn't"}</div>
      <p>${esc(j.reason)}</p><pre>${esc(j.span)}</pre></div>`;
  };
  document.getElementById("card").innerHTML = `
  <div class="card">
    <div class="meta"><span>${pos + 1} of ${DATA.items.length}</span>
      <a href="${esc(pr.url)}" target="_blank" rel="noopener">PR #${pr.number}</a>
      <span class="tag">${esc(it.stratum)}</span>
      <span class="tag">${it.labelled ? "labelled as governing" : "outside the labels"}</span>
      <span>${esc(it.slug)}</span></div>
    <h2>${esc(pr.title)}</h2>
    <details><summary>PR description</summary><pre style="white-space:pre-wrap">${esc(pr.body || "(none)")}</pre></details>
    <h3>Rule ${esc(it.rule)}${it.level ? " (" + esc(it.level) + ")" : ""}</h3>
    <div class="rule">${esc(it.statement)}</div>
    <div style="margin-top:8px"><b>${esc(it.doc.title)}</b></div>
    <div class="globs">${it.doc.globs.length ? it.doc.globs.map(g => `<code>${esc(g)}</code>`).join("") : "<code>repository-wide</code>"}</div>
    <details><summary>Full rule document</summary><pre style="white-space:pre-wrap">${esc(it.doc.body)}</pre></details>
    <h3>${names.length === 2 ? "Both judges" : "Judge"}</h3>
    <div class="judges${names.length === 1 ? " one" : ""}">${names.map(judge).join("")}</div>
    <h3>Diff the gate judged (${pr.files.length} files; quoted lines marked)</h3>
    ${files.join("")}
    <div class="decide">
      ${Object.entries(KEYS).map(([k, v]) => `<button data-v="${v}" class="${a.decision === v ? "on" : ""}">${LABELS[v]} (${k})</button>`).join("")}
      <button data-v="skip">Skip (s)</button>
      <input id="note" placeholder="Note (optional)" value="${esc(a.note || "")}">
    </div>
    <div class="nav"><button id="prev">&larr; Previous</button><button id="next">Next &rarr;</button></div>
  </div>`;
  document.querySelectorAll(".decide button").forEach(b => b.onclick = () => decide(b.dataset.v));
  document.getElementById("note").oninput = e => {
    answers[id(it)] = {...(answers[id(it)] || {}), note: e.target.value}; save();
  };
  document.getElementById("prev").onclick = () => move(-1);
  document.getElementById("next").onclick = () => move(1);
  status();
}

function decide(v) {
  const it = DATA.items[pos], prev = answers[id(it)] || {};
  answers[id(it)] = v === "skip" ? {note: prev.note, skipped: true} : {note: prev.note, decision: v};
  save(); move(1, true);
}
function move(d, after) {
  const next = pos + d;
  if (next >= 0 && next < DATA.items.length) { pos = next; save(); render(); window.scrollTo(0, 0); }
  else if (after) render();
}
function status() {
  const done = DATA.items.filter(it => (answers[id(it)] || {}).decision).length;
  document.getElementById("progress").textContent = `${done} of ${DATA.items.length} decided`;
  document.getElementById("bar").style.width = (100 * done / DATA.items.length) + "%";
  document.getElementById("dots").innerHTML = DATA.items.map((it, i) => {
    const a = answers[id(it)] || {};
    return `<span class="${a.decision || (a.skipped ? "skip" : "")}${i === pos ? " cur" : ""}" data-i="${i}" title="${i + 1}"></span>`;
  }).join("");
  document.querySelectorAll(".dots span").forEach(s => s.onclick = () => { pos = +s.dataset.i; save(); render(); });
}
function jsonl() {
  return DATA.items.filter(it => (answers[id(it)] || {}).decision).map(it => {
    const a = answers[id(it)];
    const row = {case: it.case, slug: it.slug, rule: it.rule,
                 decision: a.decision === "minor" ? "violation" : a.decision,
                 worth_blocking: a.decision === "violation" ? true : a.decision === "minor" ? false : null,
                 by: "human",
                 stratum: it.stratum, labelled: it.labelled, runners: Object.keys(it.judges)};
    if (a.note) row.note = a.note;
    return JSON.stringify(row);
  }).join("\n") + "\n";
}
document.getElementById("download").onclick = () => {
  const url = URL.createObjectURL(new Blob([jsonl()], {type: "application/x-ndjson"}));
  const link = Object.assign(document.createElement("a"), {href: url, download: "conflicts-adjudicated.jsonl"});
  document.body.appendChild(link); link.click(); link.remove(); URL.revokeObjectURL(url);
};
document.getElementById("copy").onclick = async e => {
  try { await navigator.clipboard.writeText(jsonl()); e.target.textContent = "Copied"; }
  catch (err) { e.target.textContent = "Copy failed"; }
  setTimeout(() => e.target.textContent = "Copy", 1500);
};
document.addEventListener("keydown", e => {
  if (e.target.tagName === "INPUT") return;
  if (KEYS[e.key]) decide(KEYS[e.key]); else if (e.key === "s") decide("skip");
  else if (e.key === "ArrowRight") move(1); else if (e.key === "ArrowLeft") move(-1);
});
if (SERVED) {
  fetch("answers").then(r => r.ok ? r.json() : Promise.reject(r.status)).then(disk => {
    const count = o => Object.values(o).filter(a => a.decision).length;
    if (count(disk) >= count(answers)) answers = disk;
    render(); chip(true, `Saved to disk: ${count(answers)} decided`);
    if (count(answers) > count(disk)) save();
  }).catch(() => { render(); chip(false, "NOT SAVED: server unreachable. Download before closing."); unsaved = true; });
} else {
  render(); chip(false, "Not saved to disk: opened as a file. Run with --serve, or Download.");
}
</script>
</body>
</html>
"""


if __name__ == "__main__":
    main()
