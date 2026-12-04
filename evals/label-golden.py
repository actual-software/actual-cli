#!/usr/bin/env python3
"""
Label a golden set built by golden-from-prs.py: pool candidate rules for each
PR, have two judges from different providers say which ones govern the PR's
diff, and write the agreed labels back in the rules eval format.

Nobody can judge all of a repository's rules against every PR, so the labels
come from a pool, as in TREC: the union of what several selectors return. A
rule outside every pool is taken not to govern. That makes the pool the
labels' recall ceiling, so it is drawn from more than one source:

    index:plan+paths   `rules select --no-rank` top N, plan and changed files
    index:plan         the same, plan alone
    index:paths        the same, changed files alone
    scan:<judge>       each judge reads every rule's title against the PR

Each judge then sees the PR's title, body, changed files and diff, and a short
form of each pooled rule (title, scope, rule statements), and gives every one a
verdict: governs, related or unrelated. A rule both judges say governs is a
label. A rule they split on goes to adjudicate.jsonl for a person to decide;
their answers, in adjudicated.jsonl, override the judges on the next merge.

Every stage caches what it produced and skips work already done, so a run can
be interrupted and resumed, and a later source (another arm's selections) adds
only its new candidates to the pool and only those get judged.

Reads, from --dir: cases.jsonl, corpus/. Writes, to --dir:

    diffs/pr-N.diff             the PR's diff as the judges saw it
    scans.jsonl                 each judge's title scan
    pool.jsonl                  one line per (case, rule) with its sources
    judgements.jsonl            one line per (case, rule, judge)
    labels.jsonl                one line per (case, rule) with both verdicts
    adjudicate.jsonl            the splits, for a person to settle
    golden.labelled.json        expected = agreed and adjudicated governs
    golden.labelled.plan-only.json
    label-summary.json          agreement, kappa, and what each source found

To settle a split, add a line to adjudicated.jsonl:

    {"case": "pr-935", "slug": "cross-cutting-...", "governs": true}

Usage:
    python3 evals/label-golden.py --dir ~/actual-eval/<repo> \\
        --repo ~/repos/<repo> [--only pr-935 --only pr-934] [--jobs 4]
        [--stage pool|judge|merge] [--first 25] [--scanned-only]

Merge writes the golden set for the cases selected by --only and --first.

A split nobody has settled counts as not governing by default, so the labels
are the rules both judges agree on. --splits governs counts it as governing
instead, so the labels are every rule either judge says governs. Use that when
a sample of settled splits shows the person siding with "governs": on the
first sample they did, in 10 of 10. An answer in adjudicated.jsonl
overrides either policy.

Requires an `actual` binary (--actual, default: on PATH), and the claude and
codex CLIs logged in. Both judges run with no tools and no hooks, in an empty
directory, so they judge only what the prompt shows them.
"""

import argparse
import concurrent.futures
import datetime
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading

VERDICTS = ("governs", "related", "unrelated")
INDEX_SOURCES = {
    "index:plan+paths": (True, True),
    "index:plan": (True, False),
    "index:paths": (False, True),
}

# Left out of the diff: generated, or the rule set itself.
DIFF_EXCLUDES = (
    ":(exclude).actual", ":(exclude)docs/adr", ":(exclude)**/pnpm-lock.yaml",
    ":(exclude)**/package-lock.json", ":(exclude)**/yarn.lock", ":(exclude)**/*.lock",
)
DIFF_FILE_CAP = 12_000
DIFF_TOTAL_CAP = 80_000
RULE_TEXT_CAP = 1_500
CALL_TIMEOUT = 900

VERDICT_SCHEMA = {
    "type": "object",
    "additionalProperties": False,
    "required": ["verdicts"],
    "properties": {
        "verdicts": {
            "type": "array",
            "items": {
                "type": "object",
                "additionalProperties": False,
                "required": ["slug", "verdict", "reason"],
                "properties": {
                    "slug": {"type": "string"},
                    "verdict": {"type": "string", "enum": list(VERDICTS)},
                    "reason": {"type": "string"},
                },
            },
        }
    },
}

SCAN_SCHEMA = {
    "type": "object",
    "additionalProperties": False,
    "required": ["slugs"],
    "properties": {"slugs": {"type": "array", "items": {"type": "string"}}},
}

GOVERNS_DEFINITION = """\
- governs: the diff does something the rule's statements constrain: it adds or
  changes code of the kind the rule requires, forbids or prescribes, so a
  reviewer enforcing this rule would have to check this diff against it.
  Whether the diff complies does not matter. When a statement applies only
  under a condition (adopting a dependency, adding an endpoint, introducing a
  new state), the rule governs only if the diff meets that condition. Sharing a
  module, file or topic with the rule is not enough. The rule's declared scope
  is a hint, not decisive.
- related: the rule covers the same area, but the diff does not do what it
  constrains, or does not meet its condition.
- unrelated: the rule does not apply."""

# Bumped whenever the judge prompt changes meaning, so verdicts given under an
# older prompt are neither reused nor merged with newer ones.
PROMPT_VERSION = 2


# ---------------------------------------------------------------- corpus


def load_rules(corpus):
    """Each rule's slug, title, scope and rule statements, keyed by slug."""
    rules_dir = os.path.join(corpus, ".actual", "rules")
    rules = {}
    for name in sorted(os.listdir(rules_dir)):
        if not name.endswith(".md"):
            continue
        with open(os.path.join(rules_dir, name)) as f:
            text = f.read()
        slug = name[:-3]
        front, body = "", text
        if text.startswith("---\n"):
            end = text.find("\n---\n", 4)
            if end != -1:
                front, body = text[4:end], text[end + 5:]
        if re.search(r"^\s+status:\s*(rejected|superseded|deprecated)\s*$", front, re.M):
            continue
        root = re.search(r"^\s+root:\s*(\S+)\s*$", front, re.M)
        paths = re.findall(r"^\s+-\s+(\S+)\s*$", front.split("paths:", 1)[1], re.M) \
            if "paths:" in front else []
        title = re.search(r"^# (.+)$", body, re.M)
        statements = re.search(r"^### Rules\s*\n(.*?)(?=^### |\Z)", body, re.M | re.S)
        rules[slug] = {
            "slug": slug,
            "title": title.group(1).strip() if title else slug,
            "root": root.group(1) if root else None,
            "paths": paths,
            "statements": (statements.group(1).strip() if statements else "")[:RULE_TEXT_CAP],
        }
    return rules


def scope_text(rule):
    if not rule["paths"]:
        return "repository-wide"
    prefix = f"{rule['root']}/" if rule["root"] else ""
    return ", ".join(prefix + p for p in rule["paths"])


# ---------------------------------------------------------------- inputs


def pr_diff(repo, case, diffs_dir):
    """The PR's net diff, capped per file and in total, cached on disk."""
    path = os.path.join(diffs_dir, f"{case['name']}.diff")
    if os.path.exists(path):
        with open(path) as f:
            return f.read()
    merge = case["merge_commit"]
    raw = subprocess.run(
        ["git", "diff", "--no-color", "-M", f"{merge}^1", merge, "--", ".", *DIFF_EXCLUDES],
        cwd=repo, capture_output=True, text=True, errors="replace",
    )
    if raw.returncode != 0:
        sys.exit(f"error: git diff for {case['name']} failed: {raw.stderr.strip()}")
    blocks = re.split(r"(?=^diff --git )", raw.stdout, flags=re.M)
    kept, total, omitted = [], 0, 0
    for block in (b for b in blocks if b.strip()):
        if len(block) > DIFF_FILE_CAP:
            block = block[:DIFF_FILE_CAP] + "\n[... this file's diff is truncated]\n"
        if total + len(block) > DIFF_TOTAL_CAP:
            omitted += 1
            continue
        kept.append(block)
        total += len(block)
    text = "".join(kept)
    if omitted:
        text += f"\n[... {omitted} more file(s) changed; their diffs are omitted]\n"
    with open(path, "w") as f:
        f.write(text)
    return text


def fence(text):
    """A fence the text cannot close, so PR text cannot end the block early."""
    ticks = "`" * max(3, max((len(m) for m in re.findall(r"`+", text)), default=0) + 1)
    return f"{ticks}\n{text}\n{ticks}"


def pr_context(case, diff):
    return (
        f"Pull request #{case['number']}: {case['title']}\n\n"
        f"Description (as written by the author):\n{fence(case['body'] or '(none)')}\n\n"
        f"Changed files:\n{fence(chr(10).join(case['paths']))}\n\n"
        f"Diff:\n{fence(diff)}"
    )


# ---------------------------------------------------------------- judges


class Judge:
    def __init__(self, name, kind, model, env=None):
        self.name, self.kind, self.model = name, kind, model
        # Extra environment for the CLI, e.g. MAX_THINKING_TOKENS=0.
        self.env = env or {}

    def ask(self, prompt, schema):
        with tempfile.TemporaryDirectory(prefix="label-judge-") as cwd:
            if self.kind == "claude":
                return self._claude(prompt, schema, cwd)
            return self._codex(prompt, schema, cwd)

    def _claude(self, prompt, schema, cwd):
        env = {k: v for k, v in os.environ.items()
               if k not in ("CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT")}
        # Keeps the actual-cli plugin's hooks from recursing if hooks still run.
        env["ACTUAL_CLI_SUBPROCESS"] = "1"
        env.update(self.env)
        cmd = [
            "claude", "--print", "--model", self.model, "--max-turns", "3",
            "--output-format", "json", "--json-schema", json.dumps(schema),
            "--tools", "", "--no-session-persistence", "--strict-mcp-config",
            "--settings", json.dumps({"disableAllHooks": True}),
        ]
        result = subprocess.run(cmd, input=prompt, capture_output=True, text=True,
                                cwd=cwd, env=env, timeout=CALL_TIMEOUT)
        try:
            envelope = json.loads(result.stdout)
        except json.JSONDecodeError:
            raise RuntimeError(f"claude: {result.stderr.strip() or result.stdout[:500]}")
        if envelope.get("is_error") or "structured_output" not in envelope:
            raise RuntimeError(f"claude: {str(envelope.get('result'))[:500]}")
        return envelope["structured_output"]

    def _codex(self, prompt, schema, cwd):
        schema_file = os.path.join(cwd, "schema.json")
        out_file = os.path.join(cwd, "out.json")
        with open(schema_file, "w") as f:
            json.dump(schema, f)
        env = dict(os.environ, ACTUAL_CLI_SUBPROCESS="1", **self.env)
        cmd = [
            "codex", "exec", "--sandbox", "read-only", "-c", "features.hooks=false",
            "--skip-git-repo-check", "--ephemeral", "--color", "never",
            "--output-schema", schema_file, "--output-last-message", out_file,
        ]
        if self.model:
            cmd += ["--model", self.model]
        result = subprocess.run(cmd, input=prompt, capture_output=True, text=True,
                                cwd=cwd, env=env, timeout=CALL_TIMEOUT)
        if result.returncode != 0 or not os.path.exists(out_file):
            raise RuntimeError(f"codex: {result.stderr.strip()[-500:]}")
        with open(out_file) as f:
            return json.load(f)


def parse_judges(specs):
    judges = []
    for spec in specs:
        kind, _, model = spec.partition(":")
        if kind not in ("claude", "codex"):
            sys.exit(f"error: judge {spec!r}: expected claude:<model> or codex:<model>")
        judges.append(Judge(spec, kind, model or None))
    return judges


def ask_with_retry(judge, prompt, schema, label):
    for attempt in (1, 2):
        try:
            return judge.ask(prompt, schema)
        except (RuntimeError, subprocess.TimeoutExpired, json.JSONDecodeError) as e:
            print(f"  {judge.name} {label}: attempt {attempt} failed: {e}", file=sys.stderr)
    return None


# ---------------------------------------------------------------- storage


class JsonlStore:
    def __init__(self, path):
        self.path = path
        self.lock = threading.Lock()

    def read(self):
        if not os.path.exists(self.path):
            return []
        with open(self.path) as f:
            return [json.loads(line) for line in f if line.strip()]

    def append(self, rows):
        with self.lock, open(self.path, "a") as f:
            for row in rows:
                f.write(json.dumps(row) + "\n")


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


# ---------------------------------------------------------------- pool


def index_select(actual, corpus, case, use_plan, use_paths, top):
    cmd = [actual, "rules", "select", "--repo", corpus, "--no-rank",
           "--limit", str(top), "--json"]
    if use_paths:
        for path in case["paths"]:
            cmd += ["--file", path]
    if use_plan:
        cmd.append(case["plan"])
    if not use_plan and not use_paths:
        return []
    result = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL)
    if result.returncode != 0:
        print(f"  {case['name']}: rules select failed: {result.stderr.strip()[:300]}",
              file=sys.stderr)
        return []
    return [s["slug"] for s in json.loads(result.stdout)["selected"]]


def scan_prompt(case, diff, rules):
    catalogue = "\n".join(f"{r['slug']} | {r['title']} | {scope_text(r)}" for r in rules.values())
    return f"""You are helping label a benchmark for selecting a repository's architectural rules.

Below is one merged pull request, then the repository's full rule catalogue, one
rule per line as `slug | title | scope`. List the slugs of every rule that could
plausibly govern this change. Favour recall: a later pass judges each one
carefully, and a rule you leave out here is never considered. Return only slugs
from the catalogue, exactly as written.

{pr_context(case, diff)}

Rule catalogue:
{catalogue}
"""


def run_scans(cases, judges, rules, diffs, store, jobs):
    done = {(s["case"], s["judge"]) for s in store.read()}
    tasks = [(c, j) for c in cases for j in judges if (c["name"], j.name) not in done]
    print(f"title scans: {len(tasks)} to run, {len(done)} cached")

    def work(task):
        case, judge = task
        out = ask_with_retry(judge, scan_prompt(case, diffs[case["name"]], rules),
                             SCAN_SCHEMA, f"{case['name']} scan")
        if out is None:
            return
        slugs = sorted({s for s in out.get("slugs", []) if s in rules})
        invented = len(set(out.get("slugs", [])) - set(rules))
        store.append([{"case": case["name"], "judge": judge.name, "slugs": slugs,
                       "invented": invented, "at": now()}])
        print(f"  {case['name']} scan by {judge.name}: {len(slugs)} rules")

    with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
        list(pool.map(work, tasks))


def build_pool(cases, rules, args, scans, pool_store):
    existing = {(p["case"], p["slug"]): p for p in pool_store.read()}
    by_case = {}
    for case in cases:
        found = {}
        for source, (use_plan, use_paths) in INDEX_SOURCES.items():
            for slug in index_select(args.actual, args.corpus, case, use_plan, use_paths, args.top):
                if slug in rules:
                    found.setdefault(slug, set()).add(source)
        for scan in scans:
            if scan["case"] == case["name"]:
                for slug in scan["slugs"]:
                    found.setdefault(slug, set()).add(f"scan:{scan['judge']}")
        by_case[case["name"]] = found

    # Rewrite the whole file: sources only ever grow, and a rewrite keeps one
    # line per (case, rule) however many runs added to it.
    rows = []
    for (name, slug), row in existing.items():
        by_case.setdefault(name, {}).setdefault(slug, set()).update(row["sources"])
    for name, found in sorted(by_case.items()):
        for slug, sources in sorted(found.items()):
            rows.append({"case": name, "slug": slug, "sources": sorted(sources)})
    with open(pool_store.path, "w") as f:
        for row in rows:
            f.write(json.dumps(row) + "\n")
    sizes = [len(f) for n, f in by_case.items() if n in {c["name"] for c in cases}]
    if sizes:
        print(f"pool: {sum(sizes)} (case, rule) pairs, "
              f"{min(sizes)}–{max(sizes)} per case, median {sorted(sizes)[len(sizes) // 2]}")
    return rows


# ---------------------------------------------------------------- judge


def judge_prompt(case, diff, candidates):
    listed = "\n\n".join(
        f"### {r['slug']}\nTitle: {r['title']}\nScope: {scope_text(r)}\n{r['statements']}"
        for r in candidates
    )
    return f"""You are labelling ground truth for a benchmark that measures how well a tool
selects the architectural rules that govern a code change.

Below is one merged pull request, then a list of candidate rules. Give every
candidate exactly one verdict, by its slug:

{GOVERNS_DEFINITION}

Judge from the diff, not from the title alone. Judge only the candidates listed,
each exactly once. Give a one-sentence reason that names the file, symbol or
behaviour your verdict rests on.

{pr_context(case, diff)}

Candidate rules:

{listed}
"""


def run_judging(cases, judges, rules, diffs, pool_rows, store, chunk, jobs):
    done = {(j["case"], j["slug"], j["judge"]) for j in store.read()
            if j.get("prompt") == PROMPT_VERSION}
    tasks = []
    for case in cases:
        slugs = [p["slug"] for p in pool_rows if p["case"] == case["name"]]
        for judge in judges:
            todo = [s for s in slugs if (case["name"], s, judge.name) not in done]
            for i in range(0, len(todo), chunk):
                tasks.append((case, judge, todo[i:i + chunk]))
    print(f"judging: {len(tasks)} calls to make, {len(done)} verdicts cached")

    def work(task):
        case, judge, slugs = task
        remaining = list(slugs)
        # A second pass asks again for anything the first answer skipped.
        for attempt in (1, 2):
            out = ask_with_retry(judge, judge_prompt(case, diffs[case["name"]],
                                                     [rules[s] for s in remaining]),
                                 VERDICT_SCHEMA, f"{case['name']} chunk")
            if out is None:
                break
            rows, seen = [], set()
            for v in out.get("verdicts", []):
                slug = v.get("slug")
                if slug in remaining and slug not in seen and v.get("verdict") in VERDICTS:
                    seen.add(slug)
                    rows.append({"case": case["name"], "slug": slug, "judge": judge.name,
                                 "verdict": v["verdict"], "reason": v.get("reason", ""),
                                 "prompt": PROMPT_VERSION, "at": now()})
            store.append(rows)
            remaining = [s for s in remaining if s not in seen]
            if not remaining:
                break
        print(f"  {case['name']} by {judge.name}: {len(slugs) - len(remaining)}/{len(slugs)} judged")

    with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
        list(pool.map(work, tasks))


# ---------------------------------------------------------------- merge


def kappa(pairs):
    """Cohen's kappa on governs / not governs, over pairs both judges answered."""
    n = len(pairs)
    if n == 0:
        return None
    agree = sum(a == b for a, b in pairs) / n
    pa = sum(a for a, _ in pairs) / n
    pb = sum(b for _, b in pairs) / n
    expected = pa * pb + (1 - pa) * (1 - pb)
    return None if expected == 1 else round((agree - expected) / (1 - expected), 3)


def merge(cases, judges, pool_rows, pooled, judgements, adjudicated, splits_govern, partial,
          out_dir):
    verdicts = {(j["case"], j["slug"], j["judge"]): j for j in judgements
                if j.get("prompt") == PROMPT_VERSION}
    settled = {(a["case"], a["slug"]): bool(a["governs"]) for a in adjudicated}
    names = [j.name for j in judges]
    labels, splits, pairs = [], [], []
    for p in pool_rows:
        key = (p["case"], p["slug"])
        got = {n: verdicts.get((*key, n)) for n in names}
        row = {"case": p["case"], "slug": p["slug"], "sources": p["sources"],
               **{n: (got[n] or {}).get("verdict") for n in names}}
        answered = [n for n in names if got[n] is not None]
        if not answered or (len(answered) < len(names) and not partial):
            row["label"] = "unjudged"
        elif len(answered) < len(names):
            # Judged by some judges only (an arm's pick labelled later, by the
            # judge that is cheap to run): label it from the verdicts it has.
            governs = any(got[n]["verdict"] == "governs" for n in answered)
            row["label"] = "governs" if governs else "not-governs"
            row["partial"] = answered
        else:
            governs = [got[n]["verdict"] == "governs" for n in names]
            pairs.append(tuple(governs[:2]))
            if all(governs):
                row["label"] = "governs"
            elif not any(governs):
                row["label"] = "not-governs"
            else:
                row["label"] = "split"
                splits.append({**row, "reasons": {n: got[n]["reason"] for n in names}})
        if key in settled:
            row["adjudicated"] = settled[key]
        labels.append(row)

    def is_expected(row):
        if "adjudicated" in row:
            return row["adjudicated"]
        return row["label"] == "governs" or (splits_govern and row["label"] == "split")

    # A case is ready once it has been pooled and every rule in its pool is
    # judged; the rest stay out rather than enter with an expected set that is
    # not done. A pooled case with an empty pool is ready, with nothing
    # expected: a change no rule governs is a case a selector can get wrong.
    ready = [c for c in cases
             if c["name"] in pooled
             and not any(r["case"] == c["name"] and r["label"] == "unjudged" for r in labels)]
    golden = []
    for case in ready:
        expected = sorted(r["slug"] for r in labels if r["case"] == case["name"] and is_expected(r))
        golden.append({"name": case["name"], "plan": case["plan"],
                       "paths": case["paths"], "expected": expected})

    def write_jsonl(name, rows):
        with open(os.path.join(out_dir, name), "w") as f:
            for row in rows:
                f.write(json.dumps(row) + "\n")

    def write_json(name, value):
        with open(os.path.join(out_dir, name), "w") as f:
            json.dump(value, f, indent=2)
            f.write("\n")

    write_jsonl("labels.jsonl", labels)
    write_jsonl("adjudicate.jsonl", [s for s in splits if (s["case"], s["slug"]) not in settled])
    write_json("golden.labelled.json", golden)
    write_json("golden.labelled.plan-only.json", [{**g, "paths": []} for g in golden])

    expected_rows = [r for r in labels if is_expected(r)]
    sources = sorted({s for r in labels for s in r["sources"]})
    summary = {
        "cases": len(cases),
        "cases_labelled": len(golden),
        "pool_pairs": len(labels),
        "judges": names,
        "prompt_version": PROMPT_VERSION,
        "labels": {k: sum(r["label"] == k for r in labels)
                   for k in ("governs", "not-governs", "split", "unjudged")},
        "adjudicated": len(settled),
        "splits_govern": splits_govern,
        "partial": sum("partial" in r for r in labels),
        "awaiting_adjudication": sum((s["case"], s["slug"]) not in settled for s in splits),
        "governs_per_judge": {n: sum(r.get(n) == "governs" for r in labels) for n in names},
        "related_per_judge": {n: sum(r.get(n) == "related" for r in labels) for n in names},
        "kappa_governs": kappa(pairs) if len(names) >= 2 else None,
        "expected_per_case": sorted(len(g["expected"]) for g in golden),
        # How many labels each source surfaced, and how many only it did: a
        # label found only by a scan is one the index missed at this depth.
        "expected_by_source": {s: sum(s in r["sources"] for r in expected_rows) for s in sources},
        "expected_only_from_source": {
            s: sum(r["sources"] == [s] for r in expected_rows) for s in sources},
        "expected_missed_by_index": sum(
            not any(s.startswith("index:") for s in r["sources"]) for r in expected_rows),
        "generated_at": now(),
    }
    write_json("label-summary.json", summary)
    return summary


# ---------------------------------------------------------------- main


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", required=True, help="output directory of golden-from-prs.py")
    parser.add_argument("--repo", required=True, help="local clone the PRs came from, for diffs")
    parser.add_argument("--actual", default=shutil.which("actual") or "actual",
                        help="actual binary used to pool (default: on PATH)")
    parser.add_argument("--judge", action="append", dest="judges",
                        help="claude:<model> or codex:<model>; repeatable "
                             "(default: claude:opus and codex with its configured model)")
    parser.add_argument("--only", action="append", help="case name to process; repeatable")
    parser.add_argument("--first", type=int, metavar="N",
                        help="process only the first N cases (the most recent PRs)")
    parser.add_argument("--stage", choices=("pool", "judge", "merge", "all"), default="all")
    parser.add_argument("--top", type=int, default=50, help="index depth per source (default 50)")
    parser.add_argument("--chunk", type=int, default=40, help="rules per judge call (default 40)")
    parser.add_argument("--jobs", type=int, default=4, help="judge calls in flight (default 4)")
    parser.add_argument("--no-scan", action="store_true", help="pool from the index alone")
    parser.add_argument("--splits", choices=("not-governs", "governs"), default="not-governs",
                        help="what a split the person has not settled counts as "
                             "(default not-governs: only agreed rules are labels)")
    parser.add_argument("--scanned-only", action="store_true",
                        help="judge and merge only pooled rules a judge's title scan or an "
                             "arm's selection found (sources scan:* and arm:*); rules only the "
                             "index's pooling depth found count as outside the pool")
    parser.add_argument("--partial", action="store_true",
                        help="label a pair some judges have not answered from the verdicts "
                             "it has, rather than leave it unjudged")
    args = parser.parse_args()

    out_dir = os.path.abspath(os.path.expanduser(args.dir))
    repo = os.path.abspath(os.path.expanduser(args.repo))
    args.corpus = os.path.join(out_dir, "corpus")
    judges = parse_judges(args.judges or ["claude:opus", "codex:"])
    if len(judges) < 2:
        print("warning: one judge gives labels nobody cross-checked", file=sys.stderr)

    with open(os.path.join(out_dir, "cases.jsonl")) as f:
        all_cases = [json.loads(line) for line in f if line.strip()]
    cases = [c for c in all_cases if not args.only or c["name"] in args.only]
    if args.only and len(cases) != len(set(args.only)):
        missing = set(args.only) - {c["name"] for c in cases}
        sys.exit(f"error: no such case(s): {', '.join(sorted(missing))}")
    if args.first is not None:
        cases = cases[:args.first]

    rules = load_rules(args.corpus)
    diffs_dir = os.path.join(out_dir, "diffs")
    os.makedirs(diffs_dir, exist_ok=True)
    diffs = {c["name"]: pr_diff(repo, c, diffs_dir) for c in cases}
    print(f"{len(cases)} cases, {len(rules)} active rules, judges: "
          f"{', '.join(j.name for j in judges)}")

    scans = JsonlStore(os.path.join(out_dir, "scans.jsonl"))
    pool = JsonlStore(os.path.join(out_dir, "pool.jsonl"))
    judgements = JsonlStore(os.path.join(out_dir, "judgements.jsonl"))

    if args.stage in ("pool", "all"):
        if not args.no_scan:
            run_scans(cases, judges, rules, diffs, scans, args.jobs)
        build_pool(cases, rules, args, scans.read(), pool)
    names = {c["name"] for c in cases}

    def judged_pool():
        return [p for p in pool.read() if p["case"] in names and (
            not args.scanned_only
            or any(s.startswith(("scan:", "arm:")) for s in p["sources"]))]

    if args.stage in ("judge", "all"):
        run_judging(cases, judges, rules, diffs, judged_pool(), judgements,
                    args.chunk, args.jobs)
    if args.stage in ("merge", "all"):
        # Pooled means the pool stage ran for the case: it has pool rows, or
        # every judge scanned it and nothing came back from any source.
        scanned = {}
        for scan in scans.read():
            scanned.setdefault(scan["case"], set()).add(scan["judge"])
        pooled = {p["case"] for p in pool.read()} | {
            n for n, by in scanned.items() if by >= {j.name for j in judges}}
        adjudicated = JsonlStore(os.path.join(out_dir, "adjudicated.jsonl")).read()
        summary = merge(cases, judges, judged_pool(), pooled, judgements.read(),
                        adjudicated, args.splits == "governs", args.partial, out_dir)
        print(json.dumps({k: summary[k] for k in (
            "cases_labelled", "pool_pairs", "labels", "governs_per_judge", "kappa_governs",
            "awaiting_adjudication", "expected_missed_by_index")}, indent=2))


if __name__ == "__main__":
    main()
