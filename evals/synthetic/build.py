#!/usr/bin/env python3
"""
Build the synthetic eval corpus: a working directory the eval scripts read as
they would one made from a real repository, with nothing to fetch and nothing
to label.

It makes, under --out:

    repo/                   a git repository: a base commit, then each case as a
                            branch merged with a merge commit, so `merge^1..merge`
                            is that PR's diff
    corpus/.actual/rules/   the rule set, copied from tests/fixtures/scope_corpus
    cases.jsonl             one line per PR, in golden-from-prs.py's format
    golden.labelled.json    plan, changed paths and governing rules per case
    golden.labelled.plan-only.json
    labels.jsonl            a verdict for every (case, rule) pair
    pool.jsonl              every pair, so no arm pick counts as unjudged
    manifest.json

The labels are authored, not judged: a rule governs a case when
tests/fixtures/scope_corpus/golden.json says it does, and every other pair is
labelled not-governs. They are complete, so a selector's every pick is scored.
The build needs only git, and is deterministic: the same inputs make the same
commits.

Run the arms against it:

    python3 evals/synthetic/build.py --out ~/actual-eval/synthetic
    python3 evals/compare-arms.py --dir ~/actual-eval/synthetic \\
        --repo ~/actual-eval/synthetic/repo --actual ./target/debug/actual \\
        --arm index --arm diff-index --arm body-index

To evaluate your own repository instead, build the same directory from its
pull requests with golden-from-prs.py and label-golden.py (see evals/README.md).
"""

import argparse
import importlib.util
import json
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
FIXTURE = os.path.join(ROOT, "tests", "fixtures", "scope_corpus")
MARKER = ".synthetic-corpus"

GIT_ENV = {
    "GIT_AUTHOR_NAME": "Synthetic Corpus", "GIT_AUTHOR_EMAIL": "synthetic@example.invalid",
    "GIT_COMMITTER_NAME": "Synthetic Corpus", "GIT_COMMITTER_EMAIL": "synthetic@example.invalid",
}


def load_cases():
    spec = importlib.util.spec_from_file_location("synthetic_cases", os.path.join(HERE, "cases.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.CASES


def git(repo, *args, when=None):
    env = dict(os.environ, **GIT_ENV, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull)
    if when:
        env.update(GIT_AUTHOR_DATE=when, GIT_COMMITTER_DATE=when)
    result = subprocess.run(["git", *args], cwd=repo, env=env, capture_output=True, text=True)
    if result.returncode != 0:
        sys.exit(f"error: git {' '.join(args)}: {result.stderr.strip()}")
    return result.stdout.strip()


def write(repo, path, content):
    full = os.path.join(repo, path)
    os.makedirs(os.path.dirname(full) or repo, exist_ok=True)
    with open(full, "w") as f:
        f.write(content)


def write_json(out, name, value):
    with open(os.path.join(out, name), "w") as f:
        json.dump(value, f, indent=2)
        f.write("\n")


def write_jsonl(out, name, rows):
    with open(os.path.join(out, name), "w") as f:
        for row in rows:
            f.write(json.dumps(row) + "\n")


def check_cases(cases, golden):
    names = [c["name"] for c in cases]
    if len(set(names)) != len(names):
        sys.exit("error: duplicate case names")
    paths = [p for c in cases for p, _, _ in c["files"]]
    if len(set(paths)) != len(paths):
        sys.exit("error: two cases touch the same path: diffs would depend on merge order")
    missing = sorted(set(golden) - set(names))
    if missing:
        sys.exit(f"error: golden.json cases with no PR in cases.py: {', '.join(missing)}")
    for c in cases:
        if c["name"] not in golden and "plan" not in c:
            sys.exit(f"error: {c['name']} is not in golden.json and has no plan")
        for path, before, after in c["files"]:
            if before == after:
                sys.exit(f"error: {c['name']}: {path} does not change")
        wanted = set(golden.get(c["name"], {}).get("paths", []))
        if wanted - {p for p, _, _ in c["files"]}:
            sys.exit(f"error: {c['name']}: golden.json names paths the PR does not touch")


def main():
    parser = argparse.ArgumentParser(description="Build the synthetic eval corpus.")
    parser.add_argument("--out", required=True, help="working directory to build (replaced if it is a previous build)")
    args = parser.parse_args()
    out = os.path.abspath(os.path.expanduser(args.out))

    if os.path.exists(out) and os.listdir(out):
        if not os.path.exists(os.path.join(out, MARKER)):
            sys.exit(f"error: {out} exists and is not a synthetic corpus build; pick another --out")
        shutil.rmtree(out)
    os.makedirs(out)
    with open(os.path.join(out, MARKER), "w") as f:
        f.write("built by evals/synthetic/build.py\n")

    with open(os.path.join(FIXTURE, "golden.json")) as f:
        golden = {g["name"]: g for g in json.load(f)}
    cases = load_cases()
    check_cases(cases, golden)

    rules_src = os.path.join(FIXTURE, ".actual", "rules")
    rules_dst = os.path.join(out, "corpus", ".actual", "rules")
    shutil.copytree(rules_src, rules_dst)
    slugs = sorted(n[:-3] for n in os.listdir(rules_dst) if n.endswith(".md"))
    unknown = sorted({s for g in golden.values() for s in g["expected"]} - set(slugs))
    if unknown:
        sys.exit(f"error: golden.json names rules that do not exist: {unknown[:3]}")

    repo = os.path.join(out, "repo")
    os.makedirs(repo)
    git(repo, "init", "-q", "-b", "main")
    for c in cases:
        for path, before, _ in c["files"]:
            if before is not None:
                write(repo, path, before)
    git(repo, "add", "-A")
    git(repo, "commit", "-q", "-m", "Base", when="2026-01-01T00:00:00+0000")

    rows, golden_out = [], []
    for number, case in enumerate(cases, start=1):
        when = f"2026-01-{number + 1:02d}T12:00:00+0000"
        branch = f"pr/{case['name']}"
        base = git(repo, "rev-parse", "HEAD")
        git(repo, "checkout", "-q", "-b", branch)
        for path, _, after in case["files"]:
            write(repo, path, after)
        git(repo, "add", "-A")
        git(repo, "commit", "-q", "-m", case["title"], when=when)
        git(repo, "checkout", "-q", "main")
        git(repo, "merge", "-q", "--no-ff", "-m", f"Merge pull request #{number} from {branch}", branch, when=when)
        merge = git(repo, "rev-parse", "HEAD")
        paths = sorted(p for p, _, _ in case["files"])
        entry = golden.get(case["name"], {})
        plan = entry.get("plan") or case["plan"]
        expected = sorted(entry.get("expected", []))
        rows.append({
            "name": case["name"], "number": number, "title": case["title"], "body": case["body"],
            "branch": branch, "base_commit": base, "merge_commit": merge, "merged_at": when,
            "paths": paths, "plan": plan, "plan_source": "synthetic", "expected": [],
            "held_out": False, "linear": None, "linear_url": None, "url": "",
        })
        golden_out.append({"name": case["name"], "plan": plan, "paths": paths, "expected": expected})

    write_jsonl(out, "cases.jsonl", rows)
    write_json(out, "golden.labelled.json", golden_out)
    write_json(out, "golden.labelled.plan-only.json", [{**g, "paths": []} for g in golden_out])
    pairs = [(g["name"], s) for g in golden_out for s in slugs]
    governs = {(g["name"], s) for g in golden_out for s in g["expected"]}
    write_jsonl(out, "pool.jsonl", [{"case": c, "slug": s, "sources": ["synthetic"]} for c, s in pairs])
    write_jsonl(out, "labels.jsonl", [
        {"case": c, "slug": s, "sources": ["synthetic"],
         "label": "governs" if (c, s) in governs else "not-governs"}
        for c, s in pairs])
    write_json(out, "manifest.json", {
        "kind": "synthetic", "rule_files": len(slugs), "cases": len(rows),
        "governed_cases": sum(bool(g["expected"]) for g in golden_out),
        "ungoverned_cases": sum(not g["expected"] for g in golden_out),
        "labelled_pairs": len(pairs), "governing_pairs": len(governs),
    })
    print(f"built {len(rows)} cases, {len(slugs)} rules, {len(governs)} governing pairs in {out}")
    print(f"next: python3 evals/compare-arms.py --dir {out} --repo {out}/repo --actual <actual> --arm index --arm diff-index --arm body-index")


if __name__ == "__main__":
    main()
