#!/usr/bin/env python3
"""
Draw a sample of the judges' splits and build a local page to settle them.

label-golden.py leaves the pairs its two judges split on in adjudicate.jsonl.
Settling every one by hand is not realistic, so this draws a stratified sample
of them and writes one self-contained HTML file: for each pair, the PR, the
rule, both judges' verdicts and reasons, and the diff of the files that bear on
it. Answers are kept in the browser as you go, and a button downloads them as
adjudicated.jsonl, the format label-golden.py's merge reads.

The sample is stratified by which judge said governs, because the splits lean
heavily one way and a plain random sample would barely see the other side.
sample.json records each stratum's size and how many were drawn from it, so
the answers can be weighted back to all the splits.

The page is a local file on purpose: it holds the other repository's diffs and
PR text, so it is opened from disk, never published.

Usage:
    python3 evals/adjudication-page.py --dir ~/actual-eval/<repo> \\
        [--size 40] [--per-case 4] [--seed 1]
    open ~/actual-eval/<repo>/adjudicate.html

    mv ~/Downloads/adjudicated.jsonl ~/actual-eval/<repo>/
    python3 evals/label-golden.py --dir ~/actual-eval/<repo> \\
        --repo ~/repos/<repo> --stage merge --first 25 --scanned-only
"""

import argparse
import fnmatch
import json
import os
import random
import re

OPUS, GPT = "claude:opus", "codex:"
DIFF_LINES_CAP = 220


def stratum(split):
    if split[OPUS] == "governs":
        return "opus-governs"
    if split[GPT] == "governs" and split[OPUS] == "related":
        return "gpt-governs-opus-related"
    return "gpt-governs-opus-unrelated"


# Share of the sample each stratum gets, before capping at its size. The
# minority directions are oversampled so each is seen often enough to judge.
SHARES = {
    "gpt-governs-opus-related": 0.6,
    "opus-governs": 0.25,
    "gpt-governs-opus-unrelated": 0.15,
}


def draw(splits, size, per_case, seed):
    rng = random.Random(seed)
    by_stratum = {}
    for s in splits:
        by_stratum.setdefault(stratum(s), []).append(s)
    targets = {k: min(len(by_stratum.get(k, [])), round(size * share))
               for k, share in SHARES.items()}
    # Give any shortfall from a small stratum to the largest one.
    short = size - sum(targets.values())
    biggest = max(by_stratum, key=lambda k: len(by_stratum[k]))
    targets[biggest] = min(len(by_stratum[biggest]), targets[biggest] + short)

    picked, per = [], {}
    for name, target in targets.items():
        pool = list(by_stratum.get(name, []))
        rng.shuffle(pool)
        taken = 0
        for s in pool:
            if taken == target:
                break
            # A cap per PR keeps the few very large PRs from filling the sample.
            if per.get(s["case"], 0) >= per_case:
                continue
            per[s["case"]] = per.get(s["case"], 0) + 1
            picked.append({**s, "stratum": name})
            taken += 1
    rng.shuffle(picked)
    strata = {k: {"splits": len(by_stratum.get(k, [])),
                  "sampled": sum(p["stratum"] == k for p in picked)} for k in SHARES}
    return picked, strata


def rule_parts(corpus, slug):
    with open(os.path.join(corpus, ".actual", "rules", f"{slug}.md")) as f:
        text = f.read()
    front, body = "", text
    if text.startswith("---\n"):
        end = text.find("\n---\n", 4)
        if end != -1:
            front, body = text[4:end], text[end + 5:]
    root = re.search(r"^\s+root:\s*(\S+)\s*$", front, re.M)
    paths = re.findall(r"^\s+-\s+(\S+)\s*$", front.split("paths:", 1)[1], re.M) \
        if "paths:" in front else []
    title = re.search(r"^# (.+)$", body, re.M)
    statements = re.search(r"^### Rules\s*\n(.*?)(?=^### |\Z)", body, re.M | re.S)
    prefix = f"{root.group(1)}/" if root else ""
    return {
        "title": title.group(1).strip() if title else slug,
        "globs": [prefix + p for p in paths],
        "statements": statements.group(1).strip() if statements else "",
        "body": body.strip(),
    }


def diff_files(diff):
    """The diff split into (path, text) per file."""
    files = []
    for block in re.split(r"(?=^diff --git )", diff, flags=re.M):
        match = re.match(r"diff --git a/(\S+) b/(\S+)", block)
        if match:
            files.append({"path": match.group(2), "text": block})
    return files


def glob_match(path, glob):
    # fnmatch's `*` already crosses `/`, so `**` needs no special case, except
    # that `dir/**` should also match `dir` itself.
    return fnmatch.fnmatch(path, glob) or fnmatch.fnmatch(path, glob.rstrip("/*"))


def relevant(files, split, rule):
    """Files a reason names, else files the rule's scope covers, else the first two."""
    reasons = " ".join(split["reasons"].values())
    named = [f["path"] for f in files
             if os.path.basename(f["path"]) in reasons
             or os.path.splitext(os.path.basename(f["path"]))[0] in reasons]
    if named:
        return named
    scoped = [f["path"] for f in files if any(glob_match(f["path"], g) for g in rule["globs"])]
    return scoped[:4] or [f["path"] for f in files[:2]]


def cap(text):
    lines = text.splitlines()
    if len(lines) <= DIFF_LINES_CAP:
        return text
    return "\n".join(lines[:DIFF_LINES_CAP]) + f"\n[... {len(lines) - DIFF_LINES_CAP} more lines]"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", required=True, help="the labelling directory")
    parser.add_argument("--size", type=int, default=40, help="pairs to sample (default 40)")
    parser.add_argument("--per-case", type=int, default=4, help="most pairs from one PR (default 4)")
    parser.add_argument("--seed", type=int, default=1)
    args = parser.parse_args()

    out = os.path.abspath(os.path.expanduser(args.dir))
    with open(os.path.join(out, "adjudicate.jsonl")) as f:
        splits = [json.loads(line) for line in f if line.strip()]
    with open(os.path.join(out, "cases.jsonl")) as f:
        cases = {c["name"]: c for c in map(json.loads, f)}

    picked, strata = draw(splits, args.size, args.per_case, args.seed)
    prs, items = {}, []
    for s in picked:
        case = cases[s["case"]]
        with open(os.path.join(out, "diffs", f"{s['case']}.diff")) as f:
            files = diff_files(f.read())
        if s["case"] not in prs:
            prs[s["case"]] = {
                "number": case["number"], "title": case["title"], "url": case["url"],
                "body": case["body"], "files": [{"path": f["path"], "text": cap(f["text"])}
                                                for f in files],
                "changed": case["paths"],
            }
        rule = rule_parts(os.path.join(out, "corpus"), s["slug"])
        items.append({
            "case": s["case"], "slug": s["slug"], "stratum": s["stratum"],
            "rule": rule, "relevant": relevant(files, s, rule),
            "verdicts": {"Opus": s[OPUS], "GPT": s[GPT]},
            "reasons": {"Opus": s["reasons"][OPUS], "GPT": s["reasons"][GPT]},
        })

    with open(os.path.join(out, "sample.json"), "w") as f:
        json.dump({"seed": args.seed, "strata": strata,
                   "pairs": [{"case": i["case"], "slug": i["slug"], "stratum": i["stratum"]}
                             for i in items]}, f, indent=2)
        f.write("\n")

    data = json.dumps({"sample": f"{os.path.basename(out)}-seed{args.seed}",
                       "items": items, "prs": prs})
    # Keep a `</script>` inside PR text from closing the data block.
    data = data.replace("</", "<\\/")
    with open(os.path.join(out, "adjudicate.html"), "w") as f:
        f.write(PAGE.replace("__DATA__", data))
    print(f"sampled {len(items)} of {len(splits)} splits: "
          + ", ".join(f"{k} {v['sampled']}/{v['splits']}" for k, v in strata.items()))
    print(f"wrote {os.path.join(out, 'adjudicate.html')}")


PAGE = r"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Settle judge splits</title>
<style>
:root {
  --bg: #fafaf9; --panel: #ffffff; --text: #1c1917; --muted: #6b6560;
  --line: #e7e5e4; --accent: #2563eb; --yes: #15803d; --no: #b91c1c;
  --yes-bg: #dcfce7; --no-bg: #fee2e2; --code-bg: #f5f5f4;
  --add: #166534; --del: #991b1b; --hunk: #6d28d9;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #161514; --panel: #1f1e1c; --text: #e7e5e4; --muted: #a8a29e;
    --line: #34312e; --accent: #60a5fa; --yes: #4ade80; --no: #f87171;
    --yes-bg: #14351f; --no-bg: #3b1717; --code-bg: #262422;
    --add: #86efac; --del: #fca5a5; --hunk: #c4b5fd;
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
h2 { font-size: 18px; margin: 6px 0 2px; }
h3 { font-size: 14px; text-transform: uppercase; letter-spacing: .04em; color: var(--muted); margin: 18px 0 6px; }
.rule { border-left: 3px solid var(--accent); padding: 4px 12px; white-space: pre-wrap; }
.globs code { background: var(--code-bg); padding: 1px 5px; border-radius: 4px; margin-right: 4px; font-size: 13px; }
.judges { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; }
@media (max-width: 720px) { .judges { grid-template-columns: 1fr; } }
.judge { border: 1px solid var(--line); border-radius: 6px; padding: 10px 12px; }
.judge b { display: block; }
.v-governs { color: var(--yes); } .v-related, .v-unrelated { color: var(--no); }
pre { background: var(--code-bg); border-radius: 6px; padding: 10px; overflow-x: auto;
  font: 12.5px/1.45 ui-monospace, SFMono-Regular, Menlo, monospace; margin: 6px 0; max-height: 480px; }
.add { color: var(--add); } .del { color: var(--del); } .hunk { color: var(--hunk); }
details.file { margin: 6px 0; } details.file summary { cursor: pointer; font-family: ui-monospace, Menlo, monospace; font-size: 13px; }
.decide { display: flex; gap: 10px; flex-wrap: wrap; align-items: center; margin-top: 18px;
  padding-top: 14px; border-top: 1px solid var(--line); }
.decide button.yes.on { background: var(--yes-bg); border-color: var(--yes); color: var(--yes); }
.decide button.no.on { background: var(--no-bg); border-color: var(--no); color: var(--no); }
.decide input { flex: 1; min-width: 200px; font: inherit; padding: 6px 10px; border-radius: 6px;
  border: 1px solid var(--line); background: var(--bg); color: var(--text); }
.nav { display: flex; justify-content: space-between; margin-top: 14px; gap: 8px; }
.dots { display: flex; flex-wrap: wrap; gap: 4px; margin: 12px 0; }
.dots span { width: 14px; height: 14px; border-radius: 3px; background: var(--line); cursor: pointer; }
.dots span.yes { background: var(--yes); } .dots span.no { background: var(--no); }
.dots span.skip { background: var(--muted); } .dots span.cur { outline: 2px solid var(--accent); outline-offset: 1px; }
kbd { border: 1px solid var(--line); border-bottom-width: 2px; border-radius: 4px; padding: 0 5px; font-size: 12px; }
.blind .judges { display: none; } .reveal { display: none; } .blind .reveal { display: inline-block; }
</style>
</head>
<body>
<header>
  <h1>Settle judge splits</h1>
  <span class="progress" id="progress"></span>
  <div class="bar"><div id="bar"></div></div>
  <label><input type="checkbox" id="blind" checked> Hide judges until I decide</label>
  <button id="copy">Copy</button>
  <button class="primary" id="download">Download adjudicated.jsonl</button>
</header>
<main>
  <details class="guide" open>
    <summary>What you are deciding</summary>
    <p>Each pair is a rule and a merged PR where one judge said the rule <b>governs</b> the change and the other did not.
       Decide whether it governs: the change does something the rule constrains, so a reviewer enforcing the rule would
       have to check this PR against it. Whether the PR complies does not matter.</p>
    <p>Many splits are <b>process rules</b> ("before changing X, inspect the lock file"). A diff cannot show the check
       was done, so one judge tends to say related and the other governs. Your calls on those set the policy for the rest.</p>
    <p>Keys: <kbd>g</kbd> governs, <kbd>n</kbd> does not govern, <kbd>s</kbd> skip, <kbd>&larr;</kbd> <kbd>&rarr;</kbd> move.
       Answers are kept in this browser; download when done and move the file into the labelling directory.</p>
  </details>
  <div class="dots" id="dots"></div>
  <div id="card"></div>
</main>
<script id="data" type="application/json">__DATA__</script>
<script>
const DATA = JSON.parse(document.getElementById("data").textContent);
const KEY = "adjudicate:" + DATA.sample;
let answers = {}, pos = 0;
try { answers = JSON.parse(localStorage.getItem(KEY) || "{}"); } catch (e) {}
try { pos = Math.min(+localStorage.getItem(KEY + ":pos") || 0, DATA.items.length - 1); } catch (e) {}
const save = () => {
  try { localStorage.setItem(KEY, JSON.stringify(answers)); localStorage.setItem(KEY + ":pos", pos); } catch (e) {}
};
const id = it => it.case + "|" + it.slug;
const esc = s => String(s).replace(/[&<>"]/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;"}[c]));

function diffHtml(text) {
  return text.split("\n").map(l => {
    const cls = l.startsWith("+") && !l.startsWith("+++") ? "add"
      : l.startsWith("-") && !l.startsWith("---") ? "del" : l.startsWith("@@") ? "hunk" : "";
    return cls ? `<span class="${cls}">${esc(l)}</span>` : esc(l);
  }).join("\n");
}

function render() {
  const it = DATA.items[pos], pr = DATA.prs[it.case], a = answers[id(it)] || {};
  const files = pr.files.map(f => {
    const open = it.relevant.includes(f.path);
    return `<details class="file"${open ? " open" : ""}><summary>${esc(f.path)}${open ? "" : ""}</summary><pre>${diffHtml(f.text)}</pre></details>`;
  });
  const relevantFirst = pr.files.map((f, i) => [it.relevant.includes(f.path), i])
    .sort((x, y) => y[0] - x[0]).map(([, i]) => files[i]);
  const judge = name => `<div class="judge"><b class="v-${it.verdicts[name]}">${name}: ${it.verdicts[name]}</b>${esc(it.reasons[name])}</div>`;
  document.getElementById("card").innerHTML = `
  <div class="card" id="c">
    <div class="meta"><span>${pos + 1} of ${DATA.items.length}</span>
      <a href="${esc(pr.url)}" target="_blank" rel="noopener">PR #${pr.number}</a><span>${esc(it.slug)}</span></div>
    <h2>${esc(pr.title)}</h2>
    <details><summary>PR description</summary><pre style="white-space:pre-wrap">${esc(pr.body || "(none)")}</pre></details>
    <h3>Rule</h3>
    <div><b>${esc(it.rule.title)}</b></div>
    <div class="globs">${it.rule.globs.length ? it.rule.globs.map(g => `<code>${esc(g)}</code>`).join("") : "<code>repository-wide</code>"}</div>
    <div class="rule">${esc(it.rule.statements)}</div>
    <details><summary>Full rule</summary><pre style="white-space:pre-wrap">${esc(it.rule.body)}</pre></details>
    <h3>Judges <button class="reveal" id="reveal">Show</button></h3>
    <div class="judges">${judge("Opus")}${judge("GPT")}</div>
    <h3>Diff (${pr.files.length} files; the ones the reasons or the rule's scope point to are open)</h3>
    ${relevantFirst.join("")}
    <div class="decide">
      <button class="yes${a.governs === true ? " on" : ""}" data-v="yes">Governs (g)</button>
      <button class="no${a.governs === false ? " on" : ""}" data-v="no">Does not govern (n)</button>
      <button data-v="skip">Skip (s)</button>
      <input id="note" placeholder="Note (optional)" value="${esc(a.note || "")}">
    </div>
    <div class="nav"><button id="prev">&larr; Previous</button><button id="next">Next &rarr;</button></div>
  </div>`;
  const blind = document.getElementById("blind").checked && a.governs === undefined;
  document.getElementById("c").classList.toggle("blind", blind);
  const reveal = document.getElementById("reveal");
  if (reveal) reveal.onclick = () => document.getElementById("c").classList.remove("blind");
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
  if (v === "skip") answers[id(it)] = {note: prev.note, skipped: true};
  else answers[id(it)] = {note: prev.note, governs: v === "yes"};
  save(); move(1, true);
}
function move(d, after) {
  const next = pos + d;
  if (next >= 0 && next < DATA.items.length) { pos = next; save(); render(); window.scrollTo(0, 0); }
  else if (after) render();
}
function status() {
  const done = DATA.items.filter(it => typeof (answers[id(it)] || {}).governs === "boolean").length;
  document.getElementById("progress").textContent = `${done} of ${DATA.items.length} decided`;
  document.getElementById("bar").style.width = (100 * done / DATA.items.length) + "%";
  document.getElementById("dots").innerHTML = DATA.items.map((it, i) => {
    const a = answers[id(it)] || {};
    const cls = a.governs === true ? "yes" : a.governs === false ? "no" : a.skipped ? "skip" : "";
    return `<span class="${cls}${i === pos ? " cur" : ""}" data-i="${i}" title="${i + 1}"></span>`;
  }).join("");
  document.querySelectorAll(".dots span").forEach(s => s.onclick = () => { pos = +s.dataset.i; save(); render(); });
}
function jsonl() {
  return DATA.items.filter(it => typeof (answers[id(it)] || {}).governs === "boolean").map(it => {
    const a = answers[id(it)];
    const row = {case: it.case, slug: it.slug, governs: a.governs, by: "human", stratum: it.stratum};
    if (a.note) row.note = a.note;
    return JSON.stringify(row);
  }).join("\n") + "\n";
}
document.getElementById("download").onclick = () => {
  const url = URL.createObjectURL(new Blob([jsonl()], {type: "application/x-ndjson"}));
  const link = Object.assign(document.createElement("a"), {href: url, download: "adjudicated.jsonl"});
  document.body.appendChild(link); link.click(); link.remove(); URL.revokeObjectURL(url);
};
document.getElementById("copy").onclick = async e => {
  try { await navigator.clipboard.writeText(jsonl()); e.target.textContent = "Copied"; }
  catch (err) { e.target.textContent = "Copy failed"; }
  setTimeout(() => e.target.textContent = "Copy", 1500);
};
document.getElementById("blind").onchange = render;
document.addEventListener("keydown", e => {
  if (e.target.tagName === "INPUT" && e.target.type !== "checkbox") return;
  if (e.key === "g") decide("yes"); else if (e.key === "n") decide("no");
  else if (e.key === "s") decide("skip");
  else if (e.key === "ArrowRight") move(1); else if (e.key === "ArrowLeft") move(-1);
});
render();
</script>
</body>
</html>
"""


if __name__ == "__main__":
    main()
