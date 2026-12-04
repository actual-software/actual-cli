#!/usr/bin/env python3
"""
Compare the gates before and after a change, PR by PR, on a labelled golden set.

"Before" is a set of e2e runs (gate-selection.py --stage e2e) made with the old
binary in the configuration its hooks used; "after" is one or more sets made
with the new binary. Both are scored against the same labels: for each PR, the
rules that govern it.

For every gate, runner and PR it counts:

    missed      governing rules that never reached the judge
    reached     governing rules the judge was given
    applying    governing rules the judge found followed or broken
    surfaced    governing rules the judge found broken: what the agent is told
    outside     conflicts on rules outside the labels
    blocked     whether the check blocked
    seconds     the whole check's time

and reports each as before, after, the mean paired difference with a bootstrap
95% interval, and how many PRs got better, stayed the same, or got worse. A PR
whose check failed on either side is left out of the pairing for that gate and
runner, and counted.

Usage:
    python3 evals/before-after.py --dir ~/actual-eval/<repo> \\
        --before .before --after .chunk10,.heldout [--cases pr-1,pr-2] [--set tuning=1-25]
"""

import argparse
import json
import os
import random

APPLIES = {"followed", "conflicting", "requires_decision"}
BREAKS = {"conflicting", "requires_decision"}
METRICS = ("missed", "reached", "share", "applying", "surfaced", "outside", "blocked", "seconds")
# For these, fewer is better.
LOWER_IS_BETTER = {"missed", "outside", "seconds"}
# Neither: reported as up, same and down.
NEUTRAL = {"blocked"}


def load(gates, runner, tags, query):
    rows = {}
    for tag in tags:
        path = os.path.join(gates, f"e2e-{runner}{tag}-{query}.jsonl")
        if os.path.exists(path):
            with open(path) as f:
                for r in map(json.loads, f):
                    if r:
                        rows[r["case"]] = r
    return rows


def score(row, governing):
    verdicts = row.get("verdicts") or []
    seen = {v["slug"] for v in verdicts}
    reached = len(seen & governing)
    return {
        "missed": len(governing) - reached,
        "reached": reached,
        "share": reached / len(governing),
        "applying": len({v["slug"] for v in verdicts
                         if v["slug"] in governing and v["verdict"] in APPLIES}),
        "surfaced": len({v["slug"] for v in verdicts
                         if v["slug"] in governing and v["verdict"] in BREAKS}),
        "outside": sum(v["verdict"] in BREAKS and v["slug"] not in governing for v in verdicts),
        "blocked": int(row.get("status") in BREAKS),
        "seconds": row["seconds"],
    }


def bootstrap(diffs, n=4000, seed=7):
    if not diffs:
        return (0.0, 0.0)
    rnd = random.Random(seed)
    means = sorted(sum(rnd.choice(diffs) for _ in diffs) / len(diffs) for _ in range(n))
    return means[int(0.025 * n)], means[int(0.975 * n)]


def compare(pairs):
    out = {}
    for m in METRICS:
        b = [p[0][m] for p in pairs]
        a = [p[1][m] for p in pairs]
        d = [y - x for x, y in zip(b, a)]
        sign = -1 if m in LOWER_IS_BETTER else 1
        out[m] = {
            "before": sum(b) / len(b), "after": sum(a) / len(a),
            "diff": sum(d) / len(d), "ci": bootstrap(d),
            "better": sum(sign * x > 0 for x in d), "same": sum(x == 0 for x in d),
            "worse": sum(sign * x < 0 for x in d),
        }
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", required=True)
    parser.add_argument("--before", default=".before", help="tag of the before runs")
    parser.add_argument("--after", default=".chunk10,.heldout",
                        help="comma-separated tags of the after runs; later tags win per case")
    parser.add_argument("--runners", default="codex-cli,claude-cli")
    parser.add_argument("--queries", default="diff,plan")
    parser.add_argument("--cases", default="", help="comma-separated cases (default: every labelled one)")
    parser.add_argument("--set", action="append", default=[],
                        help="NAME=FROM-TO, a named slice of cases.jsonl by position (1-based); repeatable")
    args = parser.parse_args()

    out_dir = os.path.abspath(os.path.expanduser(args.dir))
    gates = os.path.join(out_dir, "gates")
    with open(os.path.join(out_dir, "cases.jsonl")) as f:
        order = [json.loads(l)["name"] for l in f]
    with open(os.path.join(out_dir, "golden.labelled.json")) as f:
        golden = {c["name"]: set(c["expected"]) for c in json.load(f)}
    wanted = set(args.cases.split(",")) if args.cases else set(order)
    slices = {"all": [c for c in order if c in wanted]}
    for spec in args.set:
        name, span = spec.split("=")
        lo, hi = map(int, span.split("-"))
        slices[name] = [c for c in order[lo - 1:hi] if c in wanted]

    report = {}
    for query in args.queries.split(","):
        for runner in args.runners.split(","):
            before = load(gates, runner, [args.before], query)
            after = load(gates, runner, args.after.split(","), query)
            for name, cases in slices.items():
                pairs, failed, unlabelled = [], [], 0
                for case in cases:
                    gov = golden.get(case)
                    if not gov:
                        unlabelled += 1
                        continue
                    b, a = before.get(case), after.get(case)
                    if not b or not a or not b.get("verdicts") or not a.get("verdicts"):
                        failed.append(case)
                        continue
                    pairs.append((score(b, gov), score(a, gov)))
                if not pairs:
                    continue
                result = compare(pairs)
                key = f"{query}/{runner}/{name}"
                report[key] = {"prs": len(pairs), "failed_or_missing": failed,
                               "unlabelled": unlabelled, "metrics": result}
                print(f"\n{'impl-check' if query == 'diff' else 'plan-check'}, {runner}, {name}: "
                      f"{len(pairs)} PRs paired"
                      + (f", left out {len(failed)} ({', '.join(failed)})" if failed else ""))
                for m in METRICS:
                    r = result[m]
                    fmt = "{:.0%}" if m in ("share", "blocked") else "{:.1f}"
                    lo, hi = r["ci"]
                    words = ("up", "same", "down") if m in NEUTRAL else ("better", "same", "worse")
                    print(f"  {m:9} before {fmt.format(r['before']):>6}  after {fmt.format(r['after']):>6}  "
                          f"diff {fmt.format(r['diff']):>6} [{fmt.format(lo)}, {fmt.format(hi)}]  "
                          f"{words[0]} {r['better']:2} {words[1]} {r['same']:2} {words[2]} {r['worse']:2}")
    with open(os.path.join(gates, f"before-after{args.before}.json"), "w") as f:
        json.dump(report, f, indent=2)
        f.write("\n")


if __name__ == "__main__":
    main()
