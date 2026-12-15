#!/usr/bin/env python3
"""
Measure what the plan and implementation gates hand their judge, and tune it.

Each gate selects rules in two stages before it judges: stage 1 retrieves
--candidates rule documents, stage 2 scores them and keeps up to --limit, and
the judge reads at most --max-rules of the selected documents' rules. This
replays the gates' own selection on labelled pull requests through
`plan-check --selection-only` and `impl-check --selection-only`, which run the
gate's code and stop before the judge, so the judge costs nothing here.

The gates' queries: the plan gate's is the PR's title and description, with no
paths; the implementation gate's is the PR's full diff, with the paths its
headers name (cached under <dir>/hook-diffs/).

Stages, each cached under <dir>/gates/ so a run resumes:

    stage1   stage 1 alone, --depth deep, on both queries: no model
    rank     stage 2 on --runner with --candidates N, both queries
    losses   where each labelled governing rule drops out on the way to the
             judge, for one rank run and its limits
    ceiling  how many labelled governing rules stage 1 retrieves in its top N
    sweep    for every rank run on --runner, its latency and failures, and
             what reaches the judge at each of --limits (rule cap = limit)
    judge    the judge itself on --sample cases at each of --sizes rules (stage
             1's top N, no rank, so the sets nest), plus a repeat at the
             second size, for its latency and whether its verdicts hold
    judge-report  what the judge runs show; with --tag, the tagged runs and
             how their verdicts compare with the untagged runs' on the same
             rules (a judge change measured against the one before it)
    choose   a configuration for each gate: for each rank budget, candidate
             count and document limit (score order, keep >= 3, stage 1's
             order when the rank keeps nothing or runs past the budget), what
             reaches the judge, the gate's time, and the false conflicts the
             judge runs tagged --tag predict (on the judge's sample PRs)
    e2e      each gate end to end with its own defaults (rank and judge) on
             --runner, every case and both queries, timing each part from the
             gate's info log; cached as e2e-<runner><tag>-<query>.jsonl, with
             each applying verdict's rule, quote and reason
    e2e-report  what the e2e runs show, for each of --runners
    policies every way of cutting the recorded scores — candidate count, keep
             threshold, order, limit, and what to send when the rank keeps
             nothing — and the best reach for each number of rules judged

Only the first --first cases are read (default 25): the rest of the labelled
set is held out for validating a configuration chosen on these.

Usage:
    python3 evals/gate-selection.py --dir ~/actual-eval/<repo> \\
        --actual ./target/debug/actual --stage stage1
    python3 evals/gate-selection.py --dir D --actual A --stage rank \\
        --runner codex-cli --candidates 30
    python3 evals/gate-selection.py --dir D --stage losses --runner codex-cli \\
        --candidates 30 [--limit 20] [--max-rules 40]
    python3 evals/gate-selection.py --dir D --stage ceiling
"""

import argparse
import concurrent.futures
import importlib.util
import json
import re
import os
import shutil
import subprocess
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("compare_arms", os.path.join(HERE, "compare-arms.py"))
compare_arms = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(compare_arms)

QUERIES = ("plan", "diff")
CEILING_DEPTHS = (10, 20, 30, 40, 50, 75, 100, 150, 200)
# The order losses are reported in, which is the order a rule meets them.
LOSSES = (
    "not retrieved in the top {depth}",
    "beyond the candidate cap",
    "scored unrelated by the rank",
    "cut by the document limit",
    "cut by the rule cap",
    "reaches the judge",
)


def run_selection(case, query, args, extra):
    """One `--selection-only` run of the gate for `query` on `case`."""
    common = ["--repo", args.corpus, "--selection-only"] + extra
    with tempfile.TemporaryDirectory(prefix="gate-selection-") as tmp:
        if query == "plan":
            plan = os.path.join(tmp, "plan.md")
            with open(plan, "w") as f:
                f.write(f"{case['title']}\n\n{case.get('body') or ''}".strip() + "\n")
            cmd = [args.actual, "plan-check", "--plan-file", plan] + common
        else:
            compare_arms.hook_diff(case, args)
            diff = os.path.join(args.dir, "hook-diffs", f"{case['name']}.diff")
            cmd = [args.actual, "impl-check", "--diff-file", diff] + common
        started = time.monotonic()
        result = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL,
                                env=dict(os.environ, ACTUAL_NO_TELEMETRY="1"))
    seconds = round(time.monotonic() - started, 2)
    report = compare_arms.first_json(result.stdout) if result.returncode == 0 else None
    if report is None:
        error = (result.stderr or result.stdout).strip()[-300:]
        return {"case": case["name"], "error": error, "seconds": seconds}
    selection = report.get("selection") or {}
    stage2 = selection.get("stage2")
    return {
        "case": case["name"],
        "considered": selection.get("considered", []),
        "selected": [s["slug"] for s in selection.get("selected", [])],
        "rules": [r["doc_slug"] for r in report.get("rules", [])],
        "truncated": report.get("truncated"),
        "stage2": stage2.get("status") if isinstance(stage2, dict) else stage2,
        "stage2_detail": stage2,
        "rank_seconds": report.get("rank_seconds"),
        "seconds": seconds,
    }


def run_judge(case, query, size, rep, args):
    """One real judge call: `--json`, no rank, stage 1's top `size` rules."""
    common = ["--repo", args.corpus, "--json", "--no-rank", "--runner", args.runner,
              "--candidates", str(size), "--limit", str(size), "--max-rules", str(size)]
    with tempfile.TemporaryDirectory(prefix="gate-judge-") as tmp:
        if query == "plan":
            plan = os.path.join(tmp, "plan.md")
            with open(plan, "w") as f:
                f.write(f"{case['title']}\n\n{case.get('body') or ''}".strip() + "\n")
            cmd = [args.actual, "plan-check", "--plan-file", plan] + common
        else:
            compare_arms.hook_diff(case, args)
            diff = os.path.join(args.dir, "hook-diffs", f"{case['name']}.diff")
            cmd = [args.actual, "impl-check", "--diff-file", diff] + common
        started = time.monotonic()
        result = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL,
                                env=dict(os.environ, ACTUAL_NO_TELEMETRY="1"))
    seconds = round(time.monotonic() - started, 2)
    record = {"case": case["name"], "size": size, "rep": rep, "seconds": seconds}
    try:
        report = json.loads(result.stdout)
    except json.JSONDecodeError:
        return {**record, "status": "error", "error": result.stderr.strip()[-300:]}
    # A conflict exits non-zero and still prints the report.
    return {**record, "status": report.get("status"), "detail": report.get("detail"),
            "runner": report.get("runner"),
            "verdicts": [{"slug": v.get("doc_slug"), "rule": v.get("rule_id"),
                          "verdict": v.get("verdict")} for v in report.get("verdicts", [])]}


STAGE2_LOG = re.compile(r"stage 2: (\d+) of (\d+) candidates kept in ([\d.]+) s \((.*)\)")
JUDGE_LOG = re.compile(r"judge: (\d+) rules in (\d+) calls, ([\d.]+) s, (\w+)")


def run_gate(case, query, args):
    """One gate end to end, with its own defaults plus `--extra`."""
    with tempfile.TemporaryDirectory(prefix="gate-e2e-") as tmp:
        if query == "plan":
            plan = os.path.join(tmp, "plan.md")
            with open(plan, "w") as f:
                f.write(f"{case['title']}\n\n{case.get('body') or ''}".strip() + "\n")
            cmd = [args.actual, "plan-check", "--plan-file", plan]
        else:
            compare_arms.hook_diff(case, args)
            cmd = [args.actual, "impl-check", "--diff-file",
                   os.path.join(args.dir, "hook-diffs", f"{case['name']}.diff")]
        cmd += ["--repo", args.corpus, "--json", "--runner", args.runner] + args.extra.split()
        started = time.monotonic()
        result = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL,
                                env=dict(os.environ, ACTUAL_NO_TELEMETRY="1",
                                         RUST_LOG="warn,actual_cli=info"))
    record = {"case": case["name"], "seconds": round(time.monotonic() - started, 2)}
    stage2 = STAGE2_LOG.search(result.stderr)
    if stage2:
        record.update(rank_kept=int(stage2[1]), candidates=int(stage2[2]),
                      rank_seconds=float(stage2[3]), rank_status=stage2[4])
    judge = JUDGE_LOG.search(result.stderr)
    if judge:
        record.update(judged=int(judge[1]), calls=int(judge[2]),
                      judge_seconds=float(judge[3]), judge_status=judge[4])
    record["retries"] = result.stderr.count("making it again")
    try:
        report = json.loads(result.stdout)
    except json.JSONDecodeError:
        return {**record, "status": "error", "error": result.stderr.strip()[-300:]}
    return {**record, "status": report.get("status"), "detail": report.get("detail"),
            "runner": report.get("runner"),
            "verdicts": [gate_verdict(v) for v in report.get("verdicts", [])]}


def gate_verdict(v):
    """A verdict as recorded: what it says, and why when the rule applies."""
    out = {"slug": v.get("doc_slug"), "rule": v.get("rule_id"), "verdict": v.get("verdict")}
    if v.get("verdict") != "not_applicable":
        out.update(level=v.get("level"), statement=v.get("statement"), span=v.get("span"),
                   reason=v.get("reason"))
    return out


def e2e_stage(args, cases):
    os.makedirs(args.gates_dir, exist_ok=True)
    for query in args.queries.split(","):
        path = os.path.join(args.gates_dir, f"e2e-{args.runner}{args.tag}-{query}.jsonl")
        done = set()
        if os.path.exists(path):
            with open(path) as f:
                done = {r["case"] for r in map(json.loads, f) if r}
        todo = [c for c in cases if c["name"] not in done]
        print(f"e2e-{args.runner}{args.tag}-{query}: {len(todo)} to run, {len(done)} cached")
        lock = threading.Lock()

        def one(case, query=query, path=path):
            record = run_gate(case, query, args)
            with lock, open(path, "a") as f:
                f.write(json.dumps(record) + "\n")
            print(f"  {case['name']}: {record['status']}, {len(record.get('verdicts', []))} "
                  f"verdicts, rank {record.get('rank_seconds', '-')}s, judge "
                  f"{record.get('judge_seconds', '-')}s, total {record['seconds']}s"
                  + (f", {record['retries']} retried" if record["retries"] else ""))

        with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
            list(pool.map(one, todo))


def e2e_report(args, cases):
    names = {c["name"] for c in cases}
    golden = labels(args, names)
    applies = {"followed", "conflicting", "requires_decision"}
    pct = compare_arms.percentile
    out = {}
    for runner in args.runners.split(","):
        for query in QUERIES:
            path = os.path.join(args.gates_dir, f"e2e-{runner}{args.tag}-{query}.jsonl")
            if not os.path.exists(path):
                continue
            with open(path) as f:
                rows = [r for r in map(json.loads, f) if r and r["case"] in names]
            ok = [r for r in rows if r.get("verdicts")]
            total = sorted(r["seconds"] for r in rows)
            rank = sorted(r["rank_seconds"] for r in rows if "rank_seconds" in r)
            judge = sorted(r["judge_seconds"] for r in rows if "judge_seconds" in r)
            over = sum(x > args.hook_rank_budget for x in rank)
            governed = [r for r in ok if golden.get(r["case"])]
            reach, found, false, judged = [], [], [], []
            for r in governed:
                gov = golden[r["case"]]
                seen = {v["slug"] for v in r["verdicts"]}
                reach.append(len(seen & gov) / len(gov))
                found.append(len({v["slug"] for v in r["verdicts"]
                                  if v["slug"] in gov and v["verdict"] in applies}))
                false.append(sum(v["verdict"] == "conflicting" and v["slug"] not in gov
                                 for v in r["verdicts"]))
                judged.append(len(r["verdicts"]))
            statuses = {}
            for r in rows:
                statuses[r.get("status")] = statuses.get(r.get("status"), 0) + 1
            mean = lambda xs: sum(xs) / len(xs) if xs else 0
            row = {
                "runs": len(rows), "answered": len(ok),
                "total_p50": pct(total, 0.5), "total_p95": pct(total, 0.95),
                "total_max": total[-1] if total else None,
                "rank_p50": pct(rank, 0.5), "rank_p95": pct(rank, 0.95), "rank_over_hook": over,
                "judge_p50": pct(judge, 0.5), "judge_p95": pct(judge, 0.95),
                "retried_runs": sum(1 for r in rows if r.get("retries")),
                "judged_mean": mean(judged), "reach": mean(reach), "found_per_pr": mean(found),
                "false_per_pr": mean(false),
                "prs_with_false": sum(x > 0 for x in false), "governed": len(governed),
                "statuses": statuses,
            }
            out.setdefault(runner, {})[query] = row
            print(f"{runner}{args.tag}, {query} gate: {len(ok)}/{len(rows)} answered; "
                  f"statuses {statuses}")
            print(f"  total   p50 {row['total_p50'] or 0:5.1f}s  p95 {row['total_p95'] or 0:5.1f}s  "
                  f"max {row['total_max'] or 0:5.1f}s")
            print(f"  rank    p50 {row['rank_p50'] or 0:5.1f}s  p95 {row['rank_p95'] or 0:5.1f}s  "
                  f"over the hook's {args.hook_rank_budget}s: {over}")
            print(f"  judge   p50 {row['judge_p50'] or 0:5.1f}s  p95 {row['judge_p95'] or 0:5.1f}s  "
                  f"runs with a retry: {row['retried_runs']}")
            print(f"  on {len(governed)} PRs with labels: {row['judged_mean']:.1f} rules judged, "
                  f"{row['reach']:.0%} of the governing rules judged, {row['found_per_pr']:.1f} "
                  f"found applying, {row['false_per_pr']:.2f} conflicts outside the labels "
                  f"({row['prs_with_false']} PRs)\n")
    with open(os.path.join(args.gates_dir, f"e2e-report{args.tag}.json"), "w") as f:
        json.dump(out, f, indent=2)


def judge_sample(args, cases):
    """--sample cases spread across diff sizes, smallest to largest."""
    for case in cases:
        compare_arms.hook_diff(case, args)
    by_size = sorted(cases, key=lambda c: os.path.getsize(
        os.path.join(args.dir, "hook-diffs", f"{c['name']}.diff")))
    step = (len(by_size) - 1) / max(1, args.sample - 1)
    return [by_size[round(i * step)] for i in range(args.sample)]


def judge_stage(args, cases):
    sample = judge_sample(args, cases)
    sizes = [int(x) for x in args.sizes.split(",")]
    jobs = [(size, 1) for size in sizes] + [(sizes[1], 2)]
    os.makedirs(args.gates_dir, exist_ok=True)
    for query in QUERIES:
        path = os.path.join(args.gates_dir, f"judge-{args.runner}{args.tag}-{query}.jsonl")
        done = set()
        if os.path.exists(path):
            with open(path) as f:
                done = {(r["case"], r["size"], r["rep"]) for r in map(json.loads, f) if r}
        todo = [(c, size, rep) for c in sample for size, rep in jobs
                if (c["name"], size, rep) not in done]
        print(f"judge-{args.runner}{args.tag}-{query}: {len(todo)} to run, {len(done)} cached")
        lock = threading.Lock()

        def one(job, query=query, path=path):
            case, size, rep = job
            record = run_judge(case, query, size, rep, args)
            with lock, open(path, "a") as f:
                f.write(json.dumps(record) + "\n")
            print(f"  {case['name']} {size} rules rep {rep}: {record['status']}, "
                  f"{len(record.get('verdicts', []))} verdicts, {record['seconds']}s")

        with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
            list(pool.map(one, todo))


def judge_report(args, cases):
    names = {c["name"] for c in cases}
    golden = labels(args, names)
    applies = {"followed", "conflicting", "requires_decision"}
    blocks = {"conflicting"}
    sizes = [int(x) for x in args.sizes.split(",")]
    report = {}
    for runner in args.runners.split(","):
        for query in QUERIES:
            def read(tag, runner=runner, query=query):
                path = os.path.join(args.gates_dir, f"judge-{runner}{tag}-{query}.jsonl")
                if not os.path.exists(path):
                    return None
                with open(path) as f:
                    return [r for r in map(json.loads, f) if r and r["case"] in names]

            rows = read(args.tag)
            if rows is None:
                continue
            runs = {(r["case"], r["size"], r["rep"]): r for r in rows}
            before = {(r["case"], r["size"], r["rep"]): r for r in (read("") or [])} if args.tag else {}
            print(f"{runner}{args.tag}, {query} query ({len({r['case'] for r in rows})} PRs)")
            print(f"  {'rules':>5} {'p50 s':>6} {'p95 s':>6} {'max s':>6} {'failed':>6}  "
                  f"{'governing judged applying':>25} {'other flagged conflicting':>25}")
            for size in sizes:
                mine = [r for r in rows if r["size"] == size]
                ok = [r for r in mine if r.get("status") not in ("error", "check_failed")
                      and r.get("verdicts")]
                secs = sorted(r["seconds"] for r in ok)
                gov = gov_apply = other = other_block = 0
                for r in ok:
                    for v in r["verdicts"]:
                        if v["slug"] in golden.get(r["case"], set()):
                            gov += 1
                            gov_apply += v["verdict"] in applies
                        else:
                            other += 1
                            other_block += v["verdict"] in blocks
                failed = len(mine) - len(ok)
                print(f"  {size:5} {compare_arms.percentile(secs, 0.5) or 0:6.1f} "
                      f"{compare_arms.percentile(secs, 0.95) or 0:6.1f} {secs[-1] if secs else 0:6.1f} "
                      f"{failed:3}/{len(mine):<2}  "
                      f"{(gov_apply / gov if gov else 0):17.0%} of {gov:<5} "
                      f"{(other_block / other if other else 0):17.0%} of {other:<5}")
                report.setdefault(runner, {}).setdefault(query, {})[size] = {
                    "p50": compare_arms.percentile(secs, 0.5),
                    "p95": compare_arms.percentile(secs, 0.95), "failed": failed,
                    "runs": len(mine), "governing_applying": gov_apply / gov if gov else None,
                    "other_conflicting": other_block / other if other else None}

            def agreement(a, b, from_a, from_b):
                """Share of rules both runs judged that got the same verdict,
                and the same blocks-or-not: run `a` from `from_a` against run
                `b` from `from_b`."""
                same = same_block = both = 0
                for case in {r["case"] for r in rows}:
                    ra, rb = from_a.get((case,) + a), from_b.get((case,) + b)
                    if not ra or not rb or not ra.get("verdicts") or not rb.get("verdicts"):
                        continue
                    va = {(v["slug"], v["rule"]): v["verdict"] for v in ra["verdicts"]}
                    vb = {(v["slug"], v["rule"]): v["verdict"] for v in rb["verdicts"]}
                    for key in va.keys() & vb.keys():
                        both += 1
                        same += va[key] == vb[key]
                        same_block += (va[key] in blocks) == (vb[key] in blocks)
                return (same / both if both else None, same_block / both if both else None, both)

            base = sizes[1]
            pairs = [(f"repeat at {base}", (base, 1), (base, 2))] + [
                (f"{sizes[0]} vs {size}", (sizes[0], 1), (size, 1)) for size in sizes[1:]] + [
                (f"{base} vs {size}", (base, 1), (size, 1)) for size in sizes[2:]]
            pairs = [(label, a, b, runs, runs) for label, a, b in pairs]
            if before:
                # The untagged runs' own repeat is the noise floor to read
                # "before vs now" against.
                pairs += [(f"before: repeat at {base}", (base, 1), (base, 2), before, before)]
                pairs += [(f"before vs now at {size}", (size, 1), (size, 1), before, runs)
                          for size in sizes]
            print(f"  {'verdicts on the same rules':28} {'same verdict':>12} {'same block':>10} {'rules':>6}")
            for label, a, b, from_a, from_b in pairs:
                same, same_block, both = agreement(a, b, from_a, from_b)
                if same is None:
                    continue
                print(f"  {label:28} {same:12.0%} {same_block:10.0%} {both:6}")
                report[runner][query][label] = {"same": same, "same_block": same_block, "rules": both}
            print()
    with open(os.path.join(args.gates_dir, f"judge-report{args.tag}.json"), "w") as f:
        json.dump(report, f, indent=2)


def run_file(args, name, cases, work):
    """Run `work(case)` for every case not already cached in gates/<name>.jsonl."""
    os.makedirs(args.gates_dir, exist_ok=True)
    path = os.path.join(args.gates_dir, f"{name}.jsonl")
    done = set()
    if os.path.exists(path):
        with open(path) as f:
            done = {json.loads(line)["case"] for line in f if line.strip()}
    todo = [c for c in cases if c["name"] not in done]
    print(f"{name}: {len(todo)} to run, {len(done)} cached")
    lock = threading.Lock()

    def one(case):
        record = work(case)
        with lock, open(path, "a") as f:
            f.write(json.dumps(record) + "\n")
        status = record.get("error") or record.get("stage2")
        print(f"  {case['name']}: {len(record.get('considered', []))} considered, "
              f"{len(record.get('selected', []))} selected, {status}, {record['seconds']}s")

    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        list(pool.map(one, todo))


def load(args, name):
    path = os.path.join(args.gates_dir, f"{name}.jsonl")
    if not os.path.exists(path):
        raise SystemExit(f"error: {path} does not exist; run its stage first")
    with open(path) as f:
        return {r["case"]: r for r in map(json.loads, f) if r}


def labels(args, names):
    with open(os.path.join(args.dir, "golden.labelled.json")) as f:
        return {g["name"]: set(g["expected"]) for g in json.load(f) if g["name"] in names}


def rank_name(args, query):
    return f"rank-{args.runner}-n{args.candidates}-{query}"


def cut(run, args):
    """(selected slugs, slugs whose rules the judge reads) for one run.

    With no --limit, the run's own selection and gathered rules. With one, the
    run's candidates are cut again the way `Prefiltered::apply` cuts them:
    scored unrelated dropped, then governs, related and unscored, each in
    stage-1 order, up to the limit. A run whose rank failed has no scores, so
    that is stage 1's top `limit`, as the gate falls back to. Every document
    in this corpus holds one rule, so the rule cap counts documents.
    """
    if args.limit is None:
        return set(run["selected"]), set(run["rules"][:args.max_rules])

    def tier(candidate):
        score = candidate.get("rank_score")
        return 2 if score is None else 0 if score >= args.governs_at else 1

    kept = [(i, c) for i, c in enumerate(run["considered"])
            if c.get("rank_score") is None or c["rank_score"] >= args.related_at]
    order = [c["slug"] for i, c in sorted(kept, key=lambda p: (tier(p[1]), p[0]))][:args.limit]
    return set(order), set(order[:args.max_rules])


def losses_stage(args, cases):
    names = {c["name"] for c in cases}
    golden = labels(args, names)
    governed = [n for n in sorted(golden) if golden[n]]
    results = {}
    for query in QUERIES:
        depth = load(args, f"stage1-d{args.depth}-{query}")
        ranked = load(args, rank_name(args, query))
        counts = {loss: 0 for loss in LOSSES}
        per_case = {}
        for name in governed:
            positions = {c["slug"]: i for i, c in enumerate(depth[name]["considered"], 1)}
            run = ranked[name]
            scores = {c["slug"]: c.get("rank_score") for c in run["considered"]}
            selected, judged = cut(run, args)
            buckets = {loss: 0 for loss in LOSSES}
            for slug in golden[name]:
                position = positions.get(slug)
                if position is None:
                    loss = LOSSES[0]
                elif position > args.candidates:
                    loss = LOSSES[1]
                elif slug not in selected:
                    score = scores.get(slug)
                    loss = LOSSES[2] if score is not None and score < args.related_at else LOSSES[3]
                elif slug not in judged:
                    loss = LOSSES[4]
                else:
                    loss = LOSSES[5]
                buckets[loss] += 1
                counts[loss] += 1
            per_case[name] = {"governing": len(golden[name]), **buckets,
                              "judged": len(judged), "stage2": run.get("stage2")}
        total = sum(counts.values())
        reach = [per_case[n][LOSSES[5]] / len(golden[n]) for n in governed]
        capacity = [per_case[n][LOSSES[5]] / min(len(golden[n]), per_case[n]["judged"] or 1)
                    for n in governed]
        results[query] = {"governing_labels": total, "losses": counts,
                          "reach_macro": sum(reach) / len(reach),
                          "reach_of_capacity_macro": sum(capacity) / len(capacity),
                          "judged_mean": sum(per_case[n]["judged"] for n in governed) / len(governed),
                          "per_case": per_case}
    out = os.path.join(args.gates_dir, f"losses-{args.runner}-n{args.candidates}"
                       f"-l{args.limit or 'run'}-r{args.max_rules}.json")
    with open(out, "w") as f:
        json.dump(results, f, indent=2)
    print(f"\n{len(governed)} cases; {args.runner}, {args.candidates} candidates, "
          f"limit {args.limit or 'as run'}, rule cap {args.max_rules}\n")
    for query, r in results.items():
        print(f"{query} query: {r['governing_labels']} governing labels, "
              f"{r['judged_mean']:.1f} rules judged per PR")
        for loss in LOSSES:
            n = r["losses"][loss]
            print(f"  {loss.format(depth=args.depth):34} {n:5}  {n / r['governing_labels']:6.1%}")
        print(f"  reach per PR (mean)                {r['reach_macro']:.1%}")
        print(f"  reach of what fits (mean)          {r['reach_of_capacity_macro']:.1%}\n")


def sweep_stage(args, cases):
    names = {c["name"] for c in cases}
    golden = labels(args, names)
    governed = [n for n in sorted(golden) if golden[n]]
    prefix = f"rank-{args.runner}-n"
    counts = sorted({int(f[len(prefix):].split("-")[0]) for f in os.listdir(args.gates_dir)
                     if f.startswith(prefix) and f.endswith(".jsonl")})
    limits = [int(x) for x in args.limits.split(",")]
    results = {}
    for query in QUERIES:
        for n in counts:
            path = os.path.join(args.gates_dir, f"{prefix}{n}-{query}.jsonl")
            if not os.path.exists(path):
                continue
            runs = load(args, f"{prefix}{n}-{query}")
            if not names <= set(runs):
                continue
            seconds = sorted(r["rank_seconds"] for r in runs.values() if r.get("rank_seconds"))
            statuses = {}
            for r in runs.values():
                status = r.get("stage2") or "error"
                if status == "failed":
                    reason = str((r.get("stage2_detail") or {}).get("reason", ""))
                    status = ("kept none" if "kept none" in reason
                              else "timed out" if "timed out" in reason.lower()
                              else "failed")
                statuses[status] = statuses.get(status, 0) + 1
            row = {"rank_p50": compare_arms.percentile(seconds, 0.5),
                   "rank_p95": compare_arms.percentile(seconds, 0.95),
                   "rank_max": seconds[-1] if seconds else None, "status": statuses}
            # What the rank keeps (scored at least related_at), uncapped.
            kept_hits = kept = governs_hits = governs = 0
            for name in governed:
                for c in runs[name]["considered"]:
                    score = c.get("rank_score")
                    if score is not None and score >= args.related_at:
                        kept += 1
                        kept_hits += c["slug"] in golden[name]
                    if score is not None and score >= args.governs_at:
                        governs += 1
                        governs_hits += c["slug"] in golden[name]
            row["kept_per_pr"] = kept / len(governed)
            row["kept_precision"] = kept_hits / kept if kept else None
            row["governs_per_pr"] = governs / len(governed)
            row["governs_precision"] = governs_hits / governs if governs else None
            for limit in limits:
                cut_args = argparse.Namespace(**{**vars(args), "limit": limit, "max_rules": limit})
                reach, judged_total, hits_total = [], 0, 0
                for name in governed:
                    _, judged = cut(runs[name], cut_args)
                    hits = len(judged & golden[name])
                    reach.append(hits / len(golden[name]))
                    judged_total += len(judged)
                    hits_total += hits
                row[f"limit_{limit}"] = {
                    "reach": sum(reach) / len(reach),
                    "judged_per_pr": judged_total / len(governed),
                    "precision": hits_total / judged_total if judged_total else None,
                }
            results.setdefault(query, {})[n] = row
    with open(os.path.join(args.gates_dir, f"sweep-{args.runner}.json"), "w") as f:
        json.dump(results, f, indent=2)
    print(f"\n{len(governed)} cases; rank on {args.runner}; reach = governing rules the judge "
          f"reads, per PR, averaged\n")
    for query, rows in results.items():
        print(f"{query} query")
        head = (f"{'N':>4} {'rank p50':>8} {'p95':>6} {'max':>6}  {'kept/PR':>7} {'kept prec':>9}  "
                + "  ".join(f"{'L' + str(l) + ' reach':>9} {'judged':>6} {'prec':>5}" for l in limits)
                + "  status")
        print(head)
        for n, r in rows.items():
            cells = "  ".join(
                f"{r[f'limit_{l}']['reach']:9.1%} {r[f'limit_{l}']['judged_per_pr']:6.1f} "
                f"{(r[f'limit_{l}']['precision'] or 0):5.0%}" for l in limits)
            kp = f"{r['kept_precision']:.0%}" if r["kept_precision"] is not None else "—"
            print(f"{n:4} {r['rank_p50'] or 0:8.1f} {r['rank_p95'] or 0:6.1f} {r['rank_max'] or 0:6.1f}  "
                  f"{r['kept_per_pr']:7.1f} {kp:>9}  {cells}  {r['status']}")
        print()


def policy_cut(run, threshold, order, limit, fallback):
    """The slugs the judge reads when the run's scores are cut this way.

    `order` is "tier" (governs, then related, each in stage-1 order, as the
    gate orders them) or "score" (highest score first, stage-1 order on ties).
    A run whose rank kept nothing has no scores: "prefilter" sends stage 1's
    top `limit`, as the gate does; "none" sends nothing, trusting the rank.
    """
    considered = run["considered"]
    if not any(c.get("rank_score") is not None for c in considered):
        return [] if fallback == "none" else [c["slug"] for c in considered[:limit]]
    kept = [(i, c) for i, c in enumerate(considered)
            if c.get("rank_score") is not None and c["rank_score"] >= threshold]
    if order == "tier":
        key = lambda p: (0 if p[1]["rank_score"] >= 7 else 1, p[0])
    else:
        key = lambda p: (-p[1]["rank_score"], p[0])
    return [c["slug"] for _, c in sorted(kept, key=key)][:limit]


def policies_stage(args, cases):
    names = {c["name"] for c in cases}
    golden = labels(args, names)
    governed = [n for n in sorted(golden) if golden[n]]
    prefix = f"rank-{args.runner}-n"
    counts = sorted({int(f[len(prefix):].split("-")[0]) for f in os.listdir(args.gates_dir)
                     if f.startswith(prefix) and f.endswith(".jsonl")})
    limits = (20, 30, 40, 50, 60, 80)
    rows = []
    for query in QUERIES:
        for n in counts:
            path = os.path.join(args.gates_dir, f"{prefix}{n}-{query}.jsonl")
            if not os.path.exists(path):
                continue
            runs = load(args, f"{prefix}{n}-{query}")
            if not names <= set(runs):
                continue
            seconds = sorted(r["rank_seconds"] for r in runs.values() if r.get("rank_seconds"))
            for threshold in range(1, 8):
                for order in ("tier", "score"):
                    for limit in limits:
                        for fallback in ("prefilter", "none"):
                            reach, judged, hits = [], [], 0
                            for name in governed:
                                picked = set(policy_cut(runs[name], threshold, order, limit,
                                                        fallback))
                                got = len(picked & golden[name])
                                reach.append(got / len(golden[name]))
                                judged.append(len(picked))
                                hits += got
                            rows.append({
                                "query": query, "candidates": n, "threshold": threshold,
                                "order": order, "limit": limit, "fallback": fallback,
                                "reach": sum(reach) / len(reach),
                                "judged_mean": sum(judged) / len(judged),
                                "judged_p95": compare_arms.percentile(judged, 0.95),
                                "precision": hits / sum(judged) if sum(judged) else None,
                                "rank_p95": compare_arms.percentile(seconds, 0.95),
                            })
    with open(os.path.join(args.gates_dir, f"policies-{args.runner}.json"), "w") as f:
        json.dump(rows, f, indent=1)

    def describe(r):
        return (f"N={r['candidates']:<3} keep>={r['threshold']} {r['order']:5} L={r['limit']:<2} "
                f"{'fallback' if r['fallback'] == 'prefilter' else 'no-fallback'}")

    budgets = (15, 20, 25, 30, 40, 50, 60)
    print(f"\n{len(governed)} cases; rank on {args.runner}. Best reach for a mean number of "
          f"rules judged per PR; rank p95 is the rank's own time\n")
    for query in QUERIES:
        print(f"{query} query")
        print(f"  {'judged <=':>9} {'reach':>6} {'judged':>6} {'p95':>4} {'prec':>5} {'rank p95':>8}  "
              f"configuration")
        mine = [r for r in rows if r["query"] == query]
        for budget in budgets:
            fit = [r for r in mine if r["judged_mean"] <= budget]
            if not fit:
                continue
            best = max(fit, key=lambda r: (round(r["reach"], 3), -r["judged_mean"]))
            print(f"  {budget:9} {best['reach']:6.1%} {best['judged_mean']:6.1f} "
                  f"{best['judged_p95']:4} {(best['precision'] or 0):5.0%} "
                  f"{best['rank_p95'] or 0:7.1f}s  {describe(best)}")
        base = next(r for r in mine if r["candidates"] == 30 and r["threshold"] == 3
                    and r["order"] == "tier" and r["limit"] == 20 and r["fallback"] == "prefilter")
        print(f"  today: {base['reach']:.1%} reach, {base['judged_mean']:.1f} judged, "
              f"{(base['precision'] or 0):.0%} precise  ({describe(base)})\n")


def conflict_rates(args, runner, query, names, verdicts=("conflicting",)):
    """{(case, slug): share of the judge runs that gave it one of `verdicts`},
    from the --tag judge runs on `runner`, or None when there are none."""
    path = os.path.join(args.gates_dir, f"judge-{runner}{args.tag}-{query}.jsonl")
    if not os.path.exists(path):
        return None
    seen = {}
    with open(path) as f:
        for r in map(json.loads, f):
            if not r or r["case"] not in names:
                continue
            for v in r.get("verdicts") or []:
                seen.setdefault((r["case"], v["slug"]), []).append(v["verdict"] in verdicts)
    return {key: sum(xs) / len(xs) for key, xs in seen.items()}


def judge_p95(args, runner, query, judged):
    """The --tag judge runs' p95 seconds at the smallest size covering `judged`."""
    path = os.path.join(args.gates_dir, f"judge-{runner}{args.tag}-{query}.jsonl")
    if not os.path.exists(path):
        return None
    with open(path) as f:
        rows = [r for r in map(json.loads, f) if r and r.get("verdicts")]
    sizes = sorted({r["size"] for r in rows})
    size = next((x for x in sizes if x >= judged), sizes[-1])
    return compare_arms.percentile(sorted(r["seconds"] for r in rows if r["size"] == size), 0.95)


def choose_stage(args, cases):
    names = {c["name"] for c in cases}
    golden = labels(args, names)
    governed = [n for n in sorted(golden) if golden[n]]
    sample = {c["name"] for c in judge_sample(args, cases)} & set(governed)
    prefix = f"rank-{args.runner}-n"
    counts = sorted({int(f[len(prefix):].split("-")[0]) for f in os.listdir(args.gates_dir)
                     if f.startswith(prefix) and f.endswith(".jsonl")})
    judges = args.runners.split(",")
    budgets = [int(x) for x in args.rank_budgets.split(",")]
    limits = (20, 30, 40, 50, 60, 80, 100)
    rows = []
    for query in QUERIES:
        rates = {j: conflict_rates(args, j, query, sample) for j in judges}
        applying = {j: conflict_rates(args, j, query, sample,
                                      ("followed", "conflicting", "requires_decision"))
                    for j in judges}
        # The share of judged governing rules a judge finds applying, for
        # governing rules the judge runs never saw.
        base_apply = {}
        for j, rate in applying.items():
            gov = [x for (case, slug), x in (rate or {}).items() if slug in golden[case]]
            base_apply[j] = sum(gov) / len(gov) if gov else 0.0
        # The share of judged rules outside the labels that a judge flags,
        # for rules the judge runs never saw.
        base = {}
        for j, rate in rates.items():
            other = [x for (case, slug), x in (rate or {}).items() if slug not in golden[case]]
            base[j] = sum(other) / len(other) if other else 0.0
        for n in counts:
            if not os.path.exists(os.path.join(args.gates_dir, f"{prefix}{n}-{query}.jsonl")):
                continue
            runs = load(args, f"{prefix}{n}-{query}")
            if not names <= set(runs):
                continue
            for budget in budgets:
                timed = {}
                for name, run in runs.items():
                    over = (run.get("rank_seconds") or 0) > budget
                    timed[name] = ({**run, "considered": [{**c, "rank_score": None}
                                                          for c in run["considered"]]}
                                   if over else run)
                spent = sorted(min(r.get("rank_seconds") or 0, budget)
                               for r in runs.values() if r["case"] in names)
                over = sum((runs[x].get("rank_seconds") or 0) > budget for x in names)
                for limit in limits:
                    reach, judged, hits = [], [], 0
                    false = {j: [] for j in judges}
                    found = {j: [] for j in judges}
                    seen = total = 0
                    for name in governed:
                        picked = policy_cut(timed[name], 3, "score", limit, "prefilter")
                        got = len(set(picked) & golden[name])
                        reach.append(got / len(golden[name]))
                        judged.append(len(picked))
                        hits += got
                        if name not in sample:
                            continue
                        others = [s for s in picked if s not in golden[name]]
                        mine_gov = [s for s in picked if s in golden[name]]
                        for j, rate in applying.items():
                            if rate is None:
                                continue
                            known = [rate[(name, s)] for s in mine_gov if (name, s) in rate]
                            found[j].append(sum(known)
                                            + base_apply[j] * (len(mine_gov) - len(known)))
                        total += len(others)
                        for j, rate in rates.items():
                            if rate is None:
                                continue
                            known = [rate[(name, s)] for s in others if (name, s) in rate]
                            false[j].append(sum(known) + base[j] * (len(others) - len(known)))
                        seen += sum((name, s) in (rates[judges[0]] or {}) for s in others)
                    mean_judged = sum(judged) / len(judged)
                    row = {"query": query, "candidates": n, "rank_budget": budget,
                           "limit": limit, "reach": sum(reach) / len(reach),
                           "judged_mean": mean_judged,
                           "judged_p95": compare_arms.percentile(sorted(judged), 0.95),
                           "precision": hits / sum(judged) if sum(judged) else None,
                           "rank_p50": compare_arms.percentile(spent, 0.5),
                           "rank_p95": compare_arms.percentile(spent, 0.95),
                           "rank_over_budget": over,
                           "false_seen": seen / total if total else None}
                    for j in judges:
                        if false[j]:
                            row[f"false_{j}"] = sum(false[j]) / len(false[j])
                            row[f"found_{j}"] = sum(found[j]) / len(found[j])
                            jp = judge_p95(args, j, query, row["judged_p95"] or 0)
                            row[f"gate_p95_{j}"] = (row["rank_p95"] or 0) + (jp or 0)
                    rows.append(row)
    with open(os.path.join(args.gates_dir, f"choose-{args.runner}{args.tag}.json"), "w") as f:
        json.dump(rows, f, indent=1)

    print(f"\n{len(governed)} cases; rank on {args.runner}, score order, keep >= 3. Found: "
          f"governing rules the judge finds applying, per PR; false: conflicts per PR on rules "
          f"outside the labels; gate p95: rank p95 + judge p95. These three "
          f"use the {args.tag or 'untagged'} judge runs on {len(sample)} PRs.\n")
    for query in QUERIES:
        print(f"{query} query")
        head = "".join(f" {'found ' + j.split('-')[0]:>12} {'false':>5} {'gate p95':>8}"
                       for j in judges)
        print(f"  {'budget':>6} {'N':>4} {'L':>4} {'reach':>6} {'judged':>6} {'p95':>4} "
              f"{'prec':>5} {'rank p50':>8} {'rank p95':>8} {'over':>4}{head} {'seen':>5}")
        mine = [r for r in rows if r["query"] == query]
        for budget in budgets:
            for n in counts:
                for r in mine:
                    if r["rank_budget"] != budget or r["candidates"] != n:
                        continue
                    if r["limit"] > n:
                        continue
                    cells = "".join(
                        f" {r.get('found_' + j, float('nan')):12.1f} "
                        f"{r.get('false_' + j, float('nan')):5.2f} {r.get('gate_p95_' + j, 0):7.0f}s"
                        for j in judges)
                    print(f"  {budget:5}s {n:4} {r['limit']:4} {r['reach']:6.1%} "
                          f"{r['judged_mean']:6.1f} {r['judged_p95']:4} "
                          f"{(r['precision'] or 0):5.0%} {r['rank_p50']:7.1f}s {r['rank_p95']:7.1f}s "
                          f"{r['rank_over_budget']:4}{cells} {(r['false_seen'] or 0):5.0%}")
            print()


def ceiling_stage(args, cases):
    names = {c["name"] for c in cases}
    golden = labels(args, names)
    governed = [n for n in sorted(golden) if golden[n]]
    results = {}
    for query in QUERIES:
        depth = load(args, f"stage1-d{args.depth}-{query}")
        rows = {}
        for n in CEILING_DEPTHS:
            if n > args.depth:
                continue
            hits = {name: len({c["slug"] for c in depth[name]["considered"][:n]} & golden[name])
                    for name in governed}
            micro = sum(hits.values()) / sum(len(golden[x]) for x in governed)
            macro = sum(hits[x] / len(golden[x]) for x in governed) / len(governed)
            precision = sum(hits[x] / max(1, min(n, len(depth[x]["considered"])))
                            for x in governed) / len(governed)
            rows[n] = {"recall_micro": micro, "recall_macro": macro, "precision": precision}
        results[query] = rows
    with open(os.path.join(args.gates_dir, f"ceiling-d{args.depth}.json"), "w") as f:
        json.dump(results, f, indent=2)
    sizes = sorted(len(golden[n]) for n in governed)
    print(f"\n{len(governed)} cases; governing labels per PR: median {sizes[len(sizes) // 2]}, "
          f"min {sizes[0]}, max {sizes[-1]}\n")
    print(f"{'top N':>6}  " + "  ".join(f"{q + ' recall':>13} {q + ' prec':>10}" for q in QUERIES))
    for n in CEILING_DEPTHS:
        if n > args.depth:
            continue
        cells = [f"{results[q][n]['recall_macro']:13.1%} {results[q][n]['precision']:10.1%}"
                 for q in QUERIES]
        print(f"{n:6}  " + "  ".join(cells))
    print("\nrecall is per PR, then averaged; prec is the share of the top N that govern")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", required=True, help="the labelling directory")
    parser.add_argument("--actual", default=shutil.which("actual") or "actual",
                        help="actual binary with --selection-only (default: on PATH)")
    parser.add_argument("--repo", required=True,
                        help="the labelled repository, for each PR's diff")
    parser.add_argument("--stage", choices=("stage1", "rank", "losses", "ceiling", "sweep",
                                            "policies", "judge", "judge-report", "choose", "e2e",
                                            "e2e-report"),
                        required=True)
    parser.add_argument("--first", type=int, default=25, help="cases to use (default 25)")
    parser.add_argument("--depth", type=int, default=200, help="stage-1 depth (default 200)")
    parser.add_argument("--runner", default="codex-cli", help="stage-2 runner (default codex-cli)")
    parser.add_argument("--candidates", type=int, default=30, help="stage-2 candidates (default 30)")
    parser.add_argument("--limit", type=int, default=None,
                        help="losses: re-cut at this document limit (default: the run's own, 20)")
    parser.add_argument("--max-rules", type=int, default=40, help="losses: rule cap (default 40)")
    parser.add_argument("--limits", default="20,40,60",
                        help="sweep: document limits to cut at, comma-separated (default 20,40,60)")
    parser.add_argument("--sample", type=int, default=8, help="judge: cases to sample (default 8)")
    parser.add_argument("--sizes", default="20,40,60,80",
                        help="judge: rules per call, comma-separated (default 20,40,60,80)")
    parser.add_argument("--runners", default="claude-cli,codex-cli",
                        help="judge-report: runners to report (default claude-cli,codex-cli)")
    parser.add_argument("--tag", default="",
                        help="judge, judge-report: a suffix for the run files, so a changed "
                             "judge's runs sit beside the earlier ones (e.g. .compact)")
    parser.add_argument("--queries", default="plan,diff",
                        help="rank: the gate queries to run (default plan,diff)")
    parser.add_argument("--extra", default="",
                        help="e2e: more gate arguments, space-separated (e.g. a baseline's "
                             "'--candidates 30 --limit 20 --max-rules 40')")
    parser.add_argument("--cases", default="",
                        help="only these cases, comma-separated, from the first --first")
    parser.add_argument("--hook-rank-budget", type=float, default=35,
                        help="e2e-report: the hook's rank deadline, to flag ranks past it")
    parser.add_argument("--rank-budgets", default="15,25,35",
                        help="choose: gate rank budgets in seconds (default 15,25,35)")
    parser.add_argument("--governs-at", type=int, default=7)
    parser.add_argument("--related-at", type=int, default=3)
    parser.add_argument("--jobs", type=int, default=4, help="runs in flight (default 4)")
    args = parser.parse_args()
    args.dir = os.path.abspath(os.path.expanduser(args.dir))
    args.repo = os.path.abspath(os.path.expanduser(args.repo))
    args.corpus = os.path.join(args.dir, "corpus")
    args.gates_dir = os.path.join(args.dir, "gates")
    with open(os.path.join(args.dir, "cases.jsonl")) as f:
        cases = [json.loads(line) for line in f if line.strip()][:args.first]
    if args.cases:
        wanted = set(args.cases.split(","))
        cases = [c for c in cases if c["name"] in wanted]

    if args.stage == "stage1":
        extra = ["--no-rank", "--candidates", str(args.depth), "--limit", str(args.depth),
                 "--max-rules", str(args.depth)]
        for query in QUERIES:
            run_file(args, f"stage1-d{args.depth}-{query}", cases,
                     lambda c, q=query: run_selection(c, q, args, extra))
    elif args.stage == "rank":
        extra = ["--runner", args.runner, "--candidates", str(args.candidates)]
        for query in args.queries.split(","):
            run_file(args, rank_name(args, query), cases,
                     lambda c, q=query: run_selection(c, q, args, extra))
    elif args.stage == "losses":
        losses_stage(args, cases)
    elif args.stage == "sweep":
        sweep_stage(args, cases)
    elif args.stage == "policies":
        policies_stage(args, cases)
    elif args.stage == "judge":
        judge_stage(args, cases)
    elif args.stage == "judge-report":
        judge_report(args, cases)
    elif args.stage == "choose":
        choose_stage(args, cases)
    elif args.stage == "e2e":
        e2e_stage(args, cases)
    elif args.stage == "e2e-report":
        e2e_report(args, cases)
    else:
        ceiling_stage(args, cases)


if __name__ == "__main__":
    main()
