#!/usr/bin/env python3
"""
Compare rule-selection arms on a labelled golden set.

An arm is one way of answering "which rules govern this plan": the index
alone, the index with a stage-2 rank on some model, or a model reading the
whole rule catalogue. Most arms see what a plan-time hook sees, the plan and
the paths it touches, never the diff or the PR body the labels were made from.
The diff-* arms see what the implementation hook sees at Stop instead: the
PR's full diff as the query, and the paths its file headers name, read from
the repository given by --repo. The body-* arms stand in for the plan the
plan hook gets from ExitPlanMode: the PR's title and description as the query,
and no paths, since `plan-check` passes only the plan's text.

Stages, each cached under <dir>/arms/ so a run resumes and an arm added later
runs alone:

    run     ask every arm for its top --limit rules on every case
    pool    add each arm's picks to pool.jsonl as source arm:<name>, so a pick
            outside the labelled pool can be judged rather than counted wrong
    score   score every arm against golden.labelled.json

Between pool and score, judge the new picks and merge. GPT alone judges them,
which keeps the Claude quota for the arms:

    python3 evals/label-golden.py --dir D --repo R --first 25 --scanned-only \\
        --judge codex: --stage judge
    python3 evals/label-golden.py --dir D --repo R --first 25 --scanned-only \\
        --splits governs --partial --stage merge

Scores, on the cases with at least one governing rule:

    coverage@k   governing rules in the first k, over min(k, governing rules):
                 how much of what fits in k slots the arm filled usefully
    precision@k  governing rules in the first k, over the rules it returned
    vs index     the per-case difference in coverage@k from the index, with a
                 95% interval from resampling cases; the cases are the same for
                 every arm, so this is tighter than comparing two means

and on the cases no rule governs, how many rules the arm returned anyway
(the right answer is none). Latency is wall-clock time per case.

Usage:
    python3 evals/compare-arms.py --dir ~/actual-eval/<repo> \\
        --actual ./target/debug/actual [--arm index --arm rank-haiku ...]
        [--stage run|pool|score|all] [--first 25] [--jobs 4]
        [--repo ~/repos/<repo>] [--baseline index]
"""

import argparse
import atexit
import concurrent.futures
import importlib.util
import json
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("label_golden", os.path.join(HERE, "label-golden.py"))
label_golden = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(label_golden)

# The Claude CLI turns on extended thinking for Haiku 4.5, which writes
# thousands of thinking tokens before the answer and runs past the stage-2
# deadline; Codex inherits the reasoning effort from ~/.codex/config.toml.
# These settings are the arms as they would be deployed.
NO_THINKING = {"thinking": False}
LOW_EFFORT = {"effort": "low"}

# The model the codex arms that name one run on. Unset, codex uses the model in
# its own config, so the table does not go stale as models are retired.
CODEX_MODEL = os.environ.get("ACTUAL_EVAL_CODEX_MODEL") or None

# name -> (kind, runner or judge spec, model, settings)
ARMS = {
    "index": ("index", None, None, {}),
    "rank-haiku": ("rank", "claude-cli", "haiku", {}),
    "rank-haiku-nothink": ("rank", "claude-cli", "haiku", NO_THINKING),
    "rank-sonnet": ("rank", "claude-cli", "sonnet", {}),
    "rank-gpt": ("rank", "codex-cli", None, {}),
    "rank-gpt-low": ("rank", "codex-cli", None, LOW_EFFORT),
    "catalogue-haiku": ("catalogue", "claude:haiku", None, {}),
    "catalogue-haiku-nothink": ("catalogue", "claude:haiku", None, NO_THINKING),
    "compact-haiku": ("compact", "claude", "haiku", NO_THINKING),
    "compact-sonnet": ("compact", "claude", "sonnet", NO_THINKING),
    "compact-gpt": ("compact", "codex", CODEX_MODEL, LOW_EFFORT),
    # The shipped stage 2 with nothing named: the CLI's own model defaults and
    # tuning. Run these against a build that has them.
    "stage2-claude": ("rank", "claude-cli", None, {}),
    "stage2-codex": ("rank", "codex-cli", None, {}),
    # The implementation hook's query: the diff, as `impl-check` reads it.
    "diff-index": ("index", None, None, {"query": "diff"}),
    "diff-stage2-claude": ("rank", "claude-cli", None, {"query": "diff"}),
    "diff-stage2-codex": ("rank", "codex-cli", None, {"query": "diff"}),
    # The plan hook's query, with the PR description standing in for a plan.
    "body-index": ("index", None, None, {"query": "body"}),
    "body-stage2-claude": ("rank", "claude-cli", None, {"query": "body"}),
    "body-stage2-codex": ("rank", "codex-cli", None, {"query": "body"}),
}
# The compact arm reranks the same candidates stage 2 sees, but asks for one
# digit per candidate instead of a slug, verdict and reason for each, and keeps
# the candidates that score at least COMPACT_KEEP. Nothing scoring that high
# means no rule applies, and the arm returns none.
COMPACT_CANDIDATES = 30
COMPACT_KEEP = 6
# What `--arm` omitted runs: the index and the stage 2 the CLI ships, on each of
# the queries a hook sends. The rest are experiments, named with --arm.
DEFAULT_ARMS = [
    "index", "stage2-claude", "stage2-codex",
    "diff-index", "diff-stage2-claude", "diff-stage2-codex",
    "body-index", "body-stage2-claude", "body-stage2-codex",
]
CATALOGUE_SCHEMA = {
    "type": "object",
    "additionalProperties": False,
    "required": ["slugs"],
    "properties": {"slugs": {"type": "array", "items": {"type": "string"}}},
}


_codex_wrappers = {}


def codex_with_effort(effort):
    """A codex wrapper that sets the reasoning effort on `codex exec`.

    The codex-cli runner has no effort setting but honours CODEX_BINARY, so
    the arm points it at this wrapper.
    """
    if effort not in _codex_wrappers:
        codex = shutil.which("codex")
        if not codex:
            sys.exit("error: codex is not on PATH")
        folder = tempfile.mkdtemp(prefix="compare-arms-")
        atexit.register(shutil.rmtree, folder, True)
        path = os.path.join(folder, "codex")
        with open(path, "w") as f:
            f.write(f"""#!/bin/sh
if [ "$1" = exec ]; then
  shift
  exec "{codex}" exec -c model_reasoning_effort={effort} "$@"
fi
exec "{codex}" "$@"
""")
        os.chmod(path, 0o755)
        _codex_wrappers[effort] = path
    return _codex_wrappers[effort]


def hook_diff(case, args):
    """The PR's diff as `impl-check` reads the working tree: every file, no
    exclusions, three lines of context. Cached under <dir>/hook-diffs/.
    """
    folder = os.path.join(args.dir, "hook-diffs")
    path = os.path.join(folder, f"{case['name']}.diff")
    if not os.path.exists(path):
        merge = case["merge_commit"]
        result = subprocess.run(
            ["git", "diff", "--no-ext-diff", "--unified=3", "--inter-hunk-context=0",
             "--src-prefix=a/", "--dst-prefix=b/", f"{merge}^1", merge, "--"],
            cwd=args.repo, capture_output=True, text=True, errors="replace")
        if result.returncode != 0:
            sys.exit(f"error: git diff for {case['name']} failed: {result.stderr.strip()}")
        os.makedirs(folder, exist_ok=True)
        with open(path, "w") as f:
            f.write(result.stdout)
    with open(path) as f:
        return f.read()


def diff_header_paths(diff):
    """The paths a diff's file headers name, as `Query::for_diff` reads them."""
    paths, in_header = [], False
    for line in diff.splitlines():
        if line.startswith("diff --git "):
            in_header = True
            continue
        if line.startswith("@@"):
            in_header = False
        if not in_header:
            continue
        name = None
        for key, prefix in (("--- ", "a/"), ("+++ ", "b/"), ("rename from ", ""),
                            ("rename to ", ""), ("copy from ", ""), ("copy to ", "")):
            if line.startswith(key):
                name = line[len(key):].rstrip("\t")
                if len(name) > 1 and name[0] == name[-1] == '"':
                    name = name[1:-1]
                if name == "/dev/null":
                    name = None
                elif prefix and name.startswith(prefix):
                    name = name[len(prefix):]
                break
        if name and name not in paths:
            paths.append(name)
    return paths


def arm_env(settings):
    env = {}
    if settings.get("thinking") is False:
        env["MAX_THINKING_TOKENS"] = "0"
    if "effort" in settings:
        env["CODEX_BINARY"] = codex_with_effort(settings["effort"])
    return env


def catalogue_prompt(case, rules, limit):
    catalogue = "\n".join(f"{r['slug']} | {r['title']} | {label_golden.scope_text(r)}"
                          for r in rules.values())
    paths = "\n".join(case["paths"]) or "(none named)"
    return f"""A developer is about to make a change. Choose the repository rules that govern it.

A rule governs the change when the change will do something the rule constrains,
so the developer has to follow it. Rules that only share a topic do not count.
Return at most {limit} slugs from the catalogue, most certain first. Return an
empty list if no rule governs the change. Return slugs exactly as written.

Plan:
{label_golden.fence(case["plan"])}

Paths the change touches:
{label_golden.fence(paths)}

Rule catalogue, one rule per line as `slug | title | scope`:
{catalogue}
"""


def compact_prompt(case, candidates, rules):
    lines = []
    for i, slug in enumerate(candidates, 1):
        rule = rules.get(slug, {"title": slug, "paths": [], "root": None})
        lines.append(f"{i}. {rule['title']}\n   scope: {label_golden.scope_text(rule)}")
    paths = "\n".join(case["paths"]) or "(none named)"
    return f"""A developer is about to make a change. Score how strongly each candidate rule
governs it.

Plan:
{label_golden.fence(case["plan"])}

Paths the change touches:
{label_golden.fence(paths)}

Candidate rules:
{chr(10).join(lines)}

Score every candidate from 0 to 9:
9  following the rule will change how this plan is implemented
5  the rule covers the same area but does not constrain this change
0  the rule does not apply

Reply on one line with a number:score pair for every candidate, like
1:7 2:0 3:5, and nothing else. Do not explain.
"""


def ask_claude_text(model, prompt, env):
    """One plain-text Claude CLI turn: no tools, no schema, no hooks."""
    env = {k: v for k, v in os.environ.items()
           if k not in ("CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT")} | env
    env["ACTUAL_CLI_SUBPROCESS"] = "1"
    cmd = [
        "claude", "--print", "--model", model, "--max-turns", "1",
        "--output-format", "json", "--tools", "", "--no-session-persistence",
        "--strict-mcp-config", "--settings", json.dumps({"disableAllHooks": True}),
    ]
    with tempfile.TemporaryDirectory(prefix="compare-arms-") as cwd:
        result = subprocess.run(cmd, input=prompt, capture_output=True, text=True,
                                cwd=cwd, env=env, timeout=label_golden.CALL_TIMEOUT)
    envelope = json.loads(result.stdout)
    if envelope.get("is_error"):
        raise RuntimeError(f"claude: {str(envelope.get('result'))[:300]}")
    return envelope


def ask_codex_text(model, prompt, effort):
    """One `codex exec` turn, read-only, with no hooks; returns the last message."""
    with tempfile.TemporaryDirectory(prefix="compare-arms-") as cwd:
        out_file = os.path.join(cwd, "out.txt")
        cmd = [
            "codex", "exec", "--sandbox", "read-only", "-c", "features.hooks=false",
            "-c", f"model_reasoning_effort={effort}",
            "--skip-git-repo-check", "--ephemeral", "--color", "never",
            "--output-last-message", out_file,
        ]
        if model:
            cmd += ["--model", model]
        started = time.monotonic()
        result = subprocess.run(cmd, input=prompt, capture_output=True, text=True, cwd=cwd,
                                env=dict(os.environ, ACTUAL_CLI_SUBPROCESS="1"),
                                timeout=label_golden.CALL_TIMEOUT)
        if result.returncode != 0 or not os.path.exists(out_file):
            raise RuntimeError(f"codex: {result.stderr.strip()[-300:]}")
        with open(out_file) as f:
            text = f.read()
    return {"result": text, "duration_ms": (time.monotonic() - started) * 1000}


def first_json(text):
    """The JSON report at the start of `text`, or None. `impl-check` can print
    a note after it, such as the files it left out as too large."""
    try:
        return json.JSONDecoder().raw_decode(text.lstrip())[0]
    except json.JSONDecodeError:
        return None


def run_compact(case, args, rules, backend, model, settings, record):
    cmd = [args.actual, "rules", "select", "--repo", args.corpus, "--no-rank",
           "--limit", str(COMPACT_CANDIDATES), "--json"]
    for path in case["paths"]:
        cmd += ["--file", path]
    cmd.append(case["plan"])
    result = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL,
                            env=dict(os.environ, ACTUAL_NO_TELEMETRY="1"), check=True)
    candidates = [s["slug"] for s in json.loads(result.stdout)["selected"]]
    try:
        prompt = compact_prompt(case, candidates, rules)
        envelope = (ask_codex_text(model, prompt, settings.get("effort", "low"))
                    if backend == "codex" else ask_claude_text(model, prompt, arm_env(settings)))
    except (RuntimeError, subprocess.TimeoutExpired, json.JSONDecodeError) as e:
        record.update(selected=candidates[:args.limit], status="failed", error=str(e)[:300])
        return
    text = envelope.get("result") or ""
    # Keyed pairs, so a miscount or a preamble cannot shift the scores; a
    # number scored twice keeps its last score.
    pairs = {int(n): int(d) for n, d in re.findall(r"\b(\d{1,2})\s*:\s*(\d)\b", text)}
    scores = [pairs.get(i) for i in range(1, len(candidates) + 1)]
    usage = envelope.get("usage") or {}
    record.update(candidates=candidates, scores=scores, reply=text[:400],
                  output_tokens=usage.get("output_tokens"),
                  model_seconds=round((envelope.get("duration_ms") or 0) / 1000, 2))
    if None in scores:
        # Like stage 2, an unusable answer falls back to the index.
        record.update(selected=candidates[:args.limit], status="malformed")
        return
    ranked = sorted(range(len(candidates)), key=lambda i: (-scores[i], i))
    record["selected"] = [candidates[i] for i in ranked
                          if scores[i] >= COMPACT_KEEP][:args.limit]
    record["status"] = "ok"


def run_arm_case(arm, case, args, rules):
    kind, backend, model, settings = ARMS[arm]
    env = arm_env(settings)
    started = time.monotonic()
    record = {"case": case["name"], "arm": arm}
    if kind == "compact":
        run_compact(case, args, rules, backend, model, settings, record)
    elif kind == "catalogue":
        judge = label_golden.parse_judges([backend])[0]
        judge.env = env
        out = label_golden.ask_with_retry(judge, catalogue_prompt(case, rules, args.limit),
                                          CATALOGUE_SCHEMA, f"{case['name']} {arm}")
        slugs = (out or {}).get("slugs", [])
        record["selected"] = [s for s in dict.fromkeys(slugs) if s in rules][:args.limit]
        record["invented"] = len([s for s in slugs if s not in rules])
        record["status"] = "ok" if out is not None else "failed"
    elif settings.get("query") == "diff":
        # The implementation gate's own selection: `impl-check` builds its
        # query from the diff (`Query::for_diff`), which `rules select` does
        # not, and keeps the documents that cover a changed file.
        diff = hook_diff(case, args)
        record["diff_bytes"] = len(diff.encode())
        cmd = [args.actual, "impl-check", "--diff-file",
               os.path.join(args.dir, "hook-diffs", f"{case['name']}.diff"),
               "--repo", args.corpus, "--selection-only", "--limit", str(args.limit)]
        cmd += (["--no-rank"] if kind == "index"
                else ["--runner", backend] + (["--model", model] if model else []))
        result = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL,
                                env=dict(os.environ, ACTUAL_NO_TELEMETRY="1", **env))
        report = first_json(result.stdout) if result.returncode == 0 else None
        if report is None:
            record["selected"], record["status"] = [], "error"
            record["error"] = (result.stderr or result.stdout).strip()[-300:]
        else:
            selection = report.get("selection") or {}
            record["selected"] = [s["slug"] for s in selection.get("selected", [])]
            stage2 = selection.get("stage2")
            record["stage2"] = stage2
            record["status"] = (stage2.get("status") if isinstance(stage2, dict)
                                else str(stage2)).lower()
    else:
        cmd = [args.actual, "rules", "select", "--repo", args.corpus,
               "--limit", str(args.limit), "--json"]
        if settings.get("query") == "body":
            # Title first, so the query never starts with a `-` the CLI
            # would read as a flag.
            query = f"{case['title']}\n\n{case.get('body') or ''}".strip()
            paths = []
        else:
            query, paths = case["plan"], case["paths"]
        for path in paths:
            cmd += ["--file", path]
        if kind == "index":
            cmd.append("--no-rank")
        else:
            cmd += ["--runner", backend] + (["--model", model] if model else [])
        cmd.append(query)
        env = dict(os.environ, ACTUAL_NO_TELEMETRY="1", **env)
        result = subprocess.run(cmd, capture_output=True, text=True,
                                stdin=subprocess.DEVNULL, env=env)
        if result.returncode != 0:
            record["selected"], record["status"] = [], "error"
            record["error"] = result.stderr.strip()[-300:]
        else:
            body = json.loads(result.stdout)
            record["selected"] = [s["slug"] for s in body["selected"]]
            stage2 = body.get("stage2")
            record["stage2"] = stage2
            record["status"] = (stage2.get("status") if isinstance(stage2, dict)
                                else str(stage2)).lower()
    record["seconds"] = round(time.monotonic() - started, 2)
    return record


def run_stage(arms, cases, args, rules):
    os.makedirs(args.arms_dir, exist_ok=True)
    lock = threading.Lock()
    for arm in arms:
        path = os.path.join(args.arms_dir, f"{arm}.jsonl")
        done = set()
        if os.path.exists(path):
            with open(path) as f:
                done = {json.loads(line)["case"] for line in f if line.strip()}
        todo = [c for c in cases if c["name"] not in done]
        print(f"{arm}: {len(todo)} cases to run, {len(done)} cached")

        def work(case, arm=arm, path=path):
            record = run_arm_case(arm, case, args, rules)
            with lock, open(path, "a") as f:
                f.write(json.dumps(record) + "\n")
            print(f"  {arm} {case['name']}: {len(record['selected'])} rules, "
                  f"{record['status']}, {record['seconds']}s")

        # The index is local and instant; only model arms need the pool.
        jobs = 1 if ARMS[arm][0] == "index" else args.jobs
        with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
            list(pool.map(work, todo))


def load_arm(args, arm, names):
    path = os.path.join(args.arms_dir, f"{arm}.jsonl")
    if not os.path.exists(path):
        return {}
    with open(path) as f:
        rows = [json.loads(line) for line in f if line.strip()]
    return {r["case"]: r for r in rows if r["case"] in names}


def pool_stage(arms, cases, args):
    names = {c["name"] for c in cases}
    pool_path = os.path.join(args.dir, "pool.jsonl")
    with open(pool_path) as f:
        rows = {(r["case"], r["slug"]): r for r in map(json.loads, f) if r}
    added = 0
    for arm in arms:
        for name, record in load_arm(args, arm, names).items():
            for slug in record["selected"]:
                row = rows.setdefault((name, slug), {"case": name, "slug": slug, "sources": []})
                if f"arm:{arm}" not in row["sources"]:
                    added += not row["sources"]
                    row["sources"] = sorted(set(row["sources"]) | {f"arm:{arm}"})
    with open(pool_path, "w") as f:
        for key in sorted(rows):
            f.write(json.dumps(rows[key]) + "\n")
    print(f"pool: {added} rules new to the pool; every arm pick is now tagged arm:<name>")


def bootstrap(values, rounds=4000, seed=0):
    rng = random.Random(seed)
    means = sorted(sum(rng.choice(values) for _ in values) / len(values) for _ in range(rounds))
    return means[int(rounds * 0.025)], means[int(rounds * 0.975) - 1]


def percentile(values, q):
    values = sorted(values)
    return values[min(len(values) - 1, int(q * len(values)))] if values else None


def score_stage(arms, cases, args):
    names = {c["name"] for c in cases}
    with open(os.path.join(args.dir, "golden.labelled.json")) as f:
        golden = {g["name"]: set(g["expected"]) for g in json.load(f) if g["name"] in names}
    with open(os.path.join(args.dir, "labels.jsonl")) as f:
        judged = {(r["case"], r["slug"]) for r in map(json.loads, f)
                  if r["label"] != "unjudged"}
    governed = sorted(n for n, e in golden.items() if e)
    ungoverned = sorted(n for n, e in golden.items() if not e)

    def per_case(records, k):
        cov, prec = {}, {}
        for name in governed:
            picks = records[name]["selected"][:k]
            hits = len(set(picks) & golden[name])
            cov[name] = hits / min(k, len(golden[name]))
            if picks:
                prec[name] = hits / len(picks)
        return cov, prec

    data = {arm: load_arm(args, arm, names) for arm in arms}
    missing = {arm: sorted(set(golden) - set(rows)) for arm, rows in data.items()}
    for arm, gone in missing.items():
        if gone:
            sys.exit(f"error: {arm} has not run on {len(gone)} case(s), e.g. {gone[0]}")
    baseline = ({k: per_case(data[args.baseline], k)[0] for k in (5, 10)}
                if args.baseline in data else None)

    results = {}
    for arm in arms:
        records = data[arm]
        result = {"cases": len(governed), "ungoverned_cases": len(ungoverned)}
        for k in (5, 10):
            cov, prec = per_case(records, k)
            values = list(cov.values())
            result[f"coverage@{k}"] = sum(values) / len(values)
            result[f"coverage@{k}_ci"] = bootstrap(values)
            result[f"precision@{k}"] = sum(prec.values()) / len(prec) if prec else None
            if baseline and arm != args.baseline:
                diffs = [cov[n] - baseline[k][n] for n in governed]
                result[f"vs_index@{k}"] = sum(diffs) / len(diffs)
                result[f"vs_index@{k}_ci"] = bootstrap(diffs)
        result["returned_mean"] = sum(len(records[n]["selected"]) for n in governed) / len(governed)
        result["returned_on_ungoverned"] = [len(records[n]["selected"]) for n in ungoverned]
        seconds = [r["seconds"] for n, r in records.items() if n in golden]
        result["seconds_p50"] = percentile(seconds, 0.5)
        result["seconds_p95"] = percentile(seconds, 0.95)
        result["seconds_max"] = max(seconds)
        statuses = {}
        for n in golden:
            statuses[records[n]["status"]] = statuses.get(records[n]["status"], 0) + 1
        result["status"] = statuses
        picks = [(n, s) for n in golden for s in records[n]["selected"]]
        result["unjudged_picks"] = sum(p not in judged for p in picks)
        results[arm] = result

    with open(os.path.join(args.arms_dir, "results.json"), "w") as f:
        json.dump(results, f, indent=2)
        f.write("\n")

    def ci(lo_hi):
        return f"[{lo_hi[0]:+.2f}, {lo_hi[1]:+.2f}]"

    print(f"\n{len(governed)} cases with governing rules, {len(ungoverned)} with none; "
          f"\"vs\" is against {args.baseline}\n")
    print(f"{'arm':18} {'cov@5':>6} {'cov@10':>6} {'P@10':>5} {'vs @5':>20} "
          f"{'vs @10':>20} {'p50 s':>6} {'p95 s':>6}  none-governs  status")
    for arm, r in results.items():
        vs5 = f"{r['vs_index@5']:+.2f} {ci(r['vs_index@5_ci'])}" if "vs_index@5" in r else "—"
        vs10 = f"{r['vs_index@10']:+.2f} {ci(r['vs_index@10_ci'])}" if "vs_index@10" in r else "—"
        p10 = f"{r['precision@10']:.2f}" if r["precision@10"] is not None else "—"
        print(f"{arm:18} {r['coverage@5']:6.2f} {r['coverage@10']:6.2f} {p10:>5} {vs5:>20} "
              f"{vs10:>20} {r['seconds_p50']:6.1f} {r['seconds_p95']:6.1f}  "
              f"{str(r['returned_on_ungoverned']):12}  {r['status']}")
    unjudged = {a: r["unjudged_picks"] for a, r in results.items() if r["unjudged_picks"]}
    if unjudged:
        print(f"\nwarning: picks no judge has seen, scored as not governing: {unjudged}. "
              "Run the pool stage, judge, merge, then score again.")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", required=True, help="the labelling directory")
    parser.add_argument("--actual", default=shutil.which("actual") or "actual",
                        help="actual binary (default: on PATH)")
    parser.add_argument("--arm", action="append", dest="arms", choices=list(ARMS),
                        help=f"arm to include; repeatable (default: {', '.join(DEFAULT_ARMS)}; "
                             f"also available: {', '.join(a for a in ARMS if a not in DEFAULT_ARMS)})")
    parser.add_argument("--stage", choices=("run", "pool", "score", "all"), default="all")
    parser.add_argument("--first", type=int, default=25, help="cases to use (default 25)")
    parser.add_argument("--limit", type=int, default=10, help="rules each arm returns (default 10)")
    parser.add_argument("--jobs", type=int, default=4, help="model calls in flight (default 4)")
    parser.add_argument("--repo", required=True,
                        help="the labelled repository, for the diff-* arms' diffs")
    parser.add_argument("--baseline", default="index", choices=list(ARMS),
                        help="the arm every other arm is compared with (default index)")
    args = parser.parse_args()

    args.dir = os.path.abspath(os.path.expanduser(args.dir))
    args.corpus = os.path.join(args.dir, "corpus")
    args.arms_dir = os.path.join(args.dir, "arms")
    args.repo = os.path.abspath(os.path.expanduser(args.repo))
    arms = args.arms or DEFAULT_ARMS
    if args.stage in ("score", "all") and args.baseline not in arms:
        arms = [args.baseline] + arms
    with open(os.path.join(args.dir, "cases.jsonl")) as f:
        cases = [json.loads(line) for line in f if line.strip()][:args.first]
    rules = label_golden.load_rules(args.corpus)

    if args.stage in ("run", "all"):
        run_stage(arms, cases, args, rules)
    if args.stage in ("pool", "all"):
        pool_stage(arms, cases, args)
    if args.stage in ("score", "all"):
        score_stage(arms, cases, args)


if __name__ == "__main__":
    main()
