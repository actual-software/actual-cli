#!/usr/bin/env python3
"""
Replay the read/write hook's briefs over each labelled PR and score them.

The hook is `actual rules brief --claude-hook`, run by the actual-cli plugin
on PostToolUse Read and PreToolUse Edit|Write. It names the rules governing
one file, and remembers per session which decisions it has already briefed.
This script plays one session per PR: every file the PR's diff touches, in
the diff's order, as the agent would meet it. A file the PR modifies is a
Read, so its brief reaches the model before the edit; a file the PR adds is
a Write, whose brief arrives with the tool result, after the write ran. A
deleted file is skipped, since an agent deletes through the shell.

The labels are per PR, not per file, so a session is scored as a whole: what
the briefs had delivered by the end, against the rules labelled as governing
the PR. The real read order is unknown; the diff's is a stand-in.

Stages, each cached under <dir>/briefs/:

    run     replay every case; one line per case in briefs/replay.jsonl
    pool    add each delivered rule to pool.jsonl as source arm:brief, so a
            rule outside the labelled pool can be judged rather than counted
            wrong (judge and merge with label-golden.py, as compare-arms.py's
            doc shows)
    score   score against golden.labelled.json; briefs/results.json

Scores, on the cases with at least one governing rule:

    recall          labelled rules delivered by the session's end, over the
                    labelled rules
    recall on read  the same, counting only briefs delivered on a Read, which
                    reach the model before it writes
    precision       labelled rules delivered, over the rules delivered
    delivered       rules (documents) and characters of brief per session

and on the cases no rule governs, how many rules the session delivered anyway.

Usage:
    python3 evals/brief-replay.py --dir ~/actual-eval/<repo> \\
        --actual ./target/debug/actual [--repo ~/repos/<repo>] \\
        [--stage run|pool|score|all] [--first 25]
"""

import argparse
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("compare_arms", os.path.join(HERE, "compare-arms.py"))
compare_arms = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(compare_arms)

# Each rule in a brief is printed as `[<document slug>/<rule id>]`.
BRIEFED_RULE = re.compile(r"\[([a-z0-9][a-z0-9-]*)/R-[A-Za-z0-9-]+\]")
SOURCE = "arm:brief"


def file_events(diff):
    """(path, event) for each file the diff touches, in the diff's order."""
    events = []
    for block in re.split(r"(?=^diff --git )", diff, flags=re.M):
        if not block.startswith("diff --git "):
            continue
        header = block.split("\n@@", 1)[0]
        if re.search(r"^deleted file mode", header, re.M):
            continue
        paths = compare_arms.diff_header_paths(block)
        if not paths:
            continue
        # A rename names both sides; the agent works on the new one.
        path = paths[-1]
        new = re.search(r"^new file mode", header, re.M) is not None
        events.append((path, "write" if new else "read"))
    return events


def envelope(session, corpus, path, event):
    file_path = os.path.join(corpus, path)
    if event == "read":
        return {"session_id": session, "cwd": corpus, "hook_event_name": "PostToolUse",
                "tool_name": "Read", "tool_input": {"file_path": file_path},
                "tool_response": {"type": "text"}}
    return {"session_id": session, "cwd": corpus, "hook_event_name": "PreToolUse",
            "tool_name": "Write", "tool_input": {"file_path": file_path, "content": ""}}


def replay(case, args):
    diff = compare_arms.hook_diff(case, args)
    events = file_events(diff)
    steps = []
    # A fresh config directory per case: the brief's session memory and
    # ledger live there, and the user's own must stay untouched.
    with tempfile.TemporaryDirectory(prefix="brief-replay-") as config:
        env = dict(os.environ, ACTUAL_CONFIG_DIR=config, ACTUAL_NO_TELEMETRY="1")
        for path, event in events:
            result = subprocess.run(
                [args.actual, "rules", "brief", "--claude-hook", "--repo", args.corpus],
                input=json.dumps(envelope(f"replay-{case['name']}", args.corpus, path, event)),
                capture_output=True, text=True, env=env)
            context = ""
            if result.stdout.strip():
                reply = json.loads(result.stdout)
                context = reply.get("hookSpecificOutput", {}).get("additionalContext", "")
            slugs = list(dict.fromkeys(BRIEFED_RULE.findall(context)))
            steps.append({"path": path, "event": event, "slugs": slugs,
                          "chars": len(context), "exit": result.returncode})
    return {"case": case["name"], "steps": steps}


def run_stage(cases, args):
    os.makedirs(args.briefs_dir, exist_ok=True)
    done = {}
    if os.path.exists(args.replay_path):
        with open(args.replay_path) as f:
            done = {r["case"]: r for r in map(json.loads, f) if r}
    with open(args.replay_path, "a") as f:
        for case in cases:
            if case["name"] in done:
                continue
            record = replay(case, args)
            f.write(json.dumps(record) + "\n")
            f.flush()
            delivered = {s for step in record["steps"] for s in step["slugs"]}
            print(f"  {case['name']}: {len(record['steps'])} files, {len(delivered)} rules briefed")


def load_replays(args, names):
    with open(args.replay_path) as f:
        rows = {r["case"]: r for r in map(json.loads, f) if r}
    missing = sorted(names - set(rows))
    if missing:
        sys.exit(f"error: {len(missing)} case(s) not replayed yet, e.g. {missing[0]}")
    return rows


def pool_stage(cases, args):
    names = {c["name"] for c in cases}
    replays = load_replays(args, names)
    pool_path = os.path.join(args.dir, "pool.jsonl")
    with open(pool_path) as f:
        rows = {(r["case"], r["slug"]): r for r in map(json.loads, f) if r}
    added = 0
    for name, record in replays.items():
        for slug in {s for step in record["steps"] for s in step["slugs"]}:
            row = rows.setdefault((name, slug), {"case": name, "slug": slug, "sources": []})
            if SOURCE not in row["sources"]:
                added += not row["sources"]
                row["sources"] = sorted(set(row["sources"]) | {SOURCE})
    with open(pool_path, "w") as f:
        for key in sorted(rows):
            f.write(json.dumps(rows[key]) + "\n")
    print(f"pool: {added} rules new to the pool; every briefed rule is now tagged {SOURCE}")


def score_stage(cases, args):
    names = {c["name"] for c in cases}
    with open(os.path.join(args.dir, "golden.labelled.json")) as f:
        golden = {g["name"]: set(g["expected"]) for g in json.load(f) if g["name"] in names}
    with open(os.path.join(args.dir, "labels.jsonl")) as f:
        judged = {(r["case"], r["slug"]) for r in map(json.loads, f) if r["label"] != "unjudged"}
    replays = load_replays(args, set(golden))
    governed = sorted(n for n, e in golden.items() if e)
    ungoverned = sorted(n for n, e in golden.items() if not e)

    per_case = {}
    for name in golden:
        steps = replays[name]["steps"]
        delivered = {s for step in steps for s in step["slugs"]}
        on_read = {s for step in steps if step["event"] == "read" for s in step["slugs"]}
        expected = golden[name]
        per_case[name] = {
            "files": len(steps),
            "writes": sum(step["event"] == "write" for step in steps),
            "files_briefed": sum(bool(step["slugs"]) for step in steps),
            "delivered": len(delivered),
            "chars": sum(step["chars"] for step in steps),
            "hits": len(delivered & expected),
            "hits_on_read": len(on_read & expected),
            "expected": len(expected),
            "recall": len(delivered & expected) / len(expected) if expected else None,
            "recall_on_read": len(on_read & expected) / len(expected) if expected else None,
            "precision": len(delivered & expected) / len(delivered) if delivered else None,
            "unjudged": len({(name, s) for s in delivered} - judged),
            "missed": sorted(expected - delivered),
        }

    def mean(key, names_):
        values = [per_case[n][key] for n in names_ if per_case[n][key] is not None]
        return sum(values) / len(values) if values else None

    recall = [per_case[n]["recall"] for n in governed]
    results = {
        "cases": len(governed),
        "ungoverned_cases": len(ungoverned),
        "recall": mean("recall", governed),
        "recall_ci": compare_arms.bootstrap(recall),
        "recall_on_read": mean("recall_on_read", governed),
        "precision": mean("precision", governed),
        "delivered_mean": mean("delivered", governed),
        "delivered_p50": compare_arms.percentile([per_case[n]["delivered"] for n in governed], 0.5),
        "chars_p50": compare_arms.percentile([per_case[n]["chars"] for n in governed], 0.5),
        "chars_max": max(per_case[n]["chars"] for n in governed),
        "files_mean": mean("files", governed),
        "files_briefed_share": (sum(per_case[n]["files_briefed"] for n in governed)
                                / max(1, sum(per_case[n]["files"] for n in governed))),
        "delivered_on_ungoverned": [per_case[n]["delivered"] for n in ungoverned],
        "unjudged_picks": sum(per_case[n]["unjudged"] for n in golden),
        "per_case": per_case,
    }
    with open(os.path.join(args.briefs_dir, "results.json"), "w") as f:
        json.dump(results, f, indent=2)
        f.write("\n")

    lo, hi = results["recall_ci"]
    print(f"\n{len(governed)} cases with governing rules, {len(ungoverned)} with none\n")
    print(f"recall            {results['recall']:.2f}  [{lo:.2f}, {hi:.2f}]")
    print(f"recall on read    {results['recall_on_read']:.2f}")
    print(f"precision         {results['precision']:.2f}")
    print(f"rules delivered   mean {results['delivered_mean']:.1f}, median {results['delivered_p50']}")
    print(f"brief characters  median {results['chars_p50']}, max {results['chars_max']}")
    print(f"files per case    mean {results['files_mean']:.1f}, "
          f"{results['files_briefed_share']:.0%} of files got a brief")
    print(f"none-governs      {results['delivered_on_ungoverned']}")
    print(f"\n{'case':8} {'files':>5} {'rules':>5} {'hits':>4} {'of':>3} {'recall':>6} "
          f"{'on read':>7} {'prec':>5} {'chars':>6}")
    for name in governed:
        r = per_case[name]
        prec = f"{r['precision']:.2f}" if r["precision"] is not None else "—"
        print(f"{name:8} {r['files']:5} {r['delivered']:5} {r['hits']:4} {r['expected']:3} "
              f"{r['recall']:6.2f} {r['recall_on_read']:7.2f} {prec:>5} {r['chars']:6}")
    if results["unjudged_picks"]:
        print(f"\nwarning: {results['unjudged_picks']} briefed rules no judge has seen, scored as "
              "not governing. Run the pool stage, judge, merge, then score again.")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", required=True, help="the labelling directory")
    parser.add_argument("--actual", default=shutil.which("actual") or "actual",
                        help="actual binary (default: on PATH)")
    parser.add_argument("--repo", required=True,
                        help="the labelled repository, for each PR's diff")
    parser.add_argument("--stage", choices=("run", "pool", "score", "all"), default="all")
    parser.add_argument("--first", type=int, default=25, help="cases to use (default 25)")
    args = parser.parse_args()

    args.dir = os.path.abspath(os.path.expanduser(args.dir))
    args.repo = os.path.abspath(os.path.expanduser(args.repo))
    args.corpus = os.path.join(args.dir, "corpus")
    args.briefs_dir = os.path.join(args.dir, "briefs")
    args.replay_path = os.path.join(args.briefs_dir, "replay.jsonl")
    with open(os.path.join(args.dir, "cases.jsonl")) as f:
        cases = [json.loads(line) for line in f if line.strip()][:args.first]

    if args.stage in ("run", "all"):
        run_stage(cases, args)
    if args.stage in ("pool", "all"):
        pool_stage(cases, args)
    if args.stage in ("score", "all"):
        score_stage(cases, args)


if __name__ == "__main__":
    main()
