#!/usr/bin/env python3
"""
Add the gates' own queries, at depth, to the labelling pool.

label-golden.py pools each PR's candidate rules from the index (the title with
and without the PR's paths, the paths alone, 50 deep) and from each judge's
title scan. The gates query differently: the plan gate with a plan and no
paths, the implementation gate with the diff and the paths its headers name.
Tuning how many candidates the gates retrieve means scoring stage 1 hundreds
deep on those queries, and a rule outside the pool counts as not governing, so
this adds each query's top --top rules as sources the judges then rule on:

    index:gate-plan   `rules select --no-rank`, the PR's title and description
    index:gate-diff   the same, the PR's full diff and its header paths

Then judge the new pairs with both judges and merge, as label-golden.py's
docstring shows (without --scanned-only, which would skip index sources).

Usage:
    python3 evals/pool-gate-queries.py --dir ~/actual-eval/<repo> \\
        --actual ./target/debug/actual [--repo ~/repos/<repo>] \\
        [--first 50] [--top 200]
"""

import argparse
import importlib.util
import json
import os
import shutil
import subprocess

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("compare_arms", os.path.join(HERE, "compare-arms.py"))
compare_arms = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(compare_arms)


def gate_queries(case, args):
    """(source, query text, paths) for each gate's query on this PR."""
    plan = f"{case['title']}\n\n{case.get('body') or ''}".strip()
    diff = compare_arms.hook_diff(case, args)
    return [("index:gate-plan", plan, []),
            ("index:gate-diff", diff, compare_arms.diff_header_paths(diff))]


def top_rules(args, query, paths):
    cmd = [args.actual, "rules", "select", "--repo", args.corpus, "--no-rank",
           "--limit", str(args.top), "--candidates", str(args.top), "--json"]
    for path in paths:
        cmd += ["--file", path]
    cmd.append(query)
    result = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL,
                            env=dict(os.environ, ACTUAL_NO_TELEMETRY="1"), check=True)
    return [s["slug"] for s in json.loads(result.stdout)["selected"]]


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", required=True, help="the labelling directory")
    parser.add_argument("--actual", default=shutil.which("actual") or "actual",
                        help="actual binary (default: on PATH)")
    parser.add_argument("--repo", required=True,
                        help="the labelled repository, for each PR's diff")
    parser.add_argument("--first", type=int, default=50, help="cases to pool (default 50)")
    parser.add_argument("--top", type=int, default=200, help="depth per query (default 200)")
    args = parser.parse_args()
    args.dir = os.path.abspath(os.path.expanduser(args.dir))
    args.repo = os.path.abspath(os.path.expanduser(args.repo))
    args.corpus = os.path.join(args.dir, "corpus")

    with open(os.path.join(args.dir, "cases.jsonl")) as f:
        cases = [json.loads(line) for line in f if line.strip()][:args.first]
    pool_path = os.path.join(args.dir, "pool.jsonl")
    with open(pool_path) as f:
        rows = {(r["case"], r["slug"]): r for r in map(json.loads, f) if r}

    added = 0
    for case in cases:
        for source, query, paths in gate_queries(case, args):
            for slug in top_rules(args, query, paths):
                row = rows.setdefault((case["name"], slug),
                                      {"case": case["name"], "slug": slug, "sources": []})
                if source not in row["sources"]:
                    added += not row["sources"]
                    row["sources"] = sorted(set(row["sources"]) | {source})
        print(f"  {case['name']}: pooled")
    with open(pool_path, "w") as f:
        for key in sorted(rows):
            f.write(json.dumps(rows[key]) + "\n")
    print(f"pool: {added} rules new to the pool from the gates' queries, {args.top} deep")


if __name__ == "__main__":
    main()
