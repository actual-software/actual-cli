#!/usr/bin/env python3
"""
Build a rule-selection golden set from a repository's merged pull requests.

`actual rules eval` scores a selector against a golden set: plans, the paths
they touch, and the rule documents that govern them. The fixture corpus is
synthetic. This script builds cases from a real repository instead:

1. Freezes the repository's `.actual/rules` at one commit (default: the fetched
   tip of the default branch) into `<out>/corpus`, so every arm is scored
   against the same rule set however the repository moves on.
2. Pulls the most recent merged pull requests into the default branch with
   `gh`, skipping rule-sync PRs and any PR that only touches rule or context
   files.
3. Writes one case per PR. The plan is the linked Linear issue when
   LINEAR_API_KEY is set and the PR names one, otherwise the PR title. The PR
   body is kept in cases.jsonl but never used as the plan: it is written after
   the change and tends to give the answer away.

`expected` is left empty in every case. Labelling which rules govern each PR
is a separate pass; until then `rules eval` runs but its scores mean nothing.

Outputs, under --out (keep it outside this repository: it holds the other
repository's PR text):

    corpus/.actual/rules/       the frozen rule set; pass corpus/ as --repo
    golden.json                 plan + changed paths, in the rules eval format
    golden.plan-only.json       the same cases with paths removed
    cases.jsonl                 one line per case with the PR's metadata
    manifest.json               freeze commit, rule count, filters, PRs skipped

Usage:
    python3 evals/golden-from-prs.py --repo ~/repos/<repo> \\
        [--limit 50] [--freeze REV] [--out ~/actual-eval/<repo>]

    actual rules eval --golden ~/actual-eval/<repo>/golden.json \\
        --repo ~/actual-eval/<repo>/corpus --limit 5

Requires git and an authenticated gh.
"""

import argparse
import datetime
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import urllib.error
import urllib.request

RULES_DIR = ".actual/rules"

# A PR whose every file sits under one of these is a rule or context sync, not
# a product change, and has no plan to select rules for.
CONTEXT_PREFIXES = (".actual/", "docs/adr/", ".claude/rules/", ".cursor/rules/")
CONTEXT_NAMES = ("CLAUDE.md", "AGENTS.md")
SYNC_BRANCH = re.compile(r"^rule-files-sync")

LINEAR_ID = re.compile(r"\b([A-Za-z]{2,10})-(\d+)\b")
LINEAR_BRANCH = re.compile(r"linear-([a-z]{2,10})-(\d+)", re.IGNORECASE)
LINEAR_URL = re.compile(r"linear\.app/[^/\s]+/issue/([A-Za-z]{2,10}-\d+)")

# GraphQL's `files` connection on `gh pr list` stops at 100.
GH_FILES_CAP = 100
PR_FIELDS = "number,title,body,url,headRefName,mergedAt,mergeCommit,baseRefOid,files"


def run(cmd, cwd=None):
    result = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    if result.returncode != 0:
        sys.exit(f"error: {' '.join(cmd)} failed:\n{result.stderr.strip()}")
    return result.stdout


def git(repo, *args):
    return run(["git", *args], cwd=repo).strip()


def github_slug(repo):
    url = git(repo, "remote", "get-url", "origin")
    match = re.search(r"github\.com[:/]([^/]+/[^/]+?)(?:\.git)?$", url)
    if not match:
        sys.exit(f"error: origin is not a GitHub remote: {url}")
    return match.group(1)


def default_branch(repo):
    ref = git(repo, "symbolic-ref", "--short", "refs/remotes/origin/HEAD")
    return ref.removeprefix("origin/")


def is_context_path(path):
    return path.startswith(CONTEXT_PREFIXES) or os.path.basename(path) in CONTEXT_NAMES


def freeze_rules(repo, commit, corpus):
    """Extract `.actual/rules` at `commit` into `corpus`, replacing what was there."""
    if os.path.exists(corpus):
        shutil.rmtree(corpus)
    os.makedirs(corpus)
    archive = subprocess.run(
        ["git", "archive", "--format=tar", commit, RULES_DIR],
        cwd=repo,
        capture_output=True,
    )
    if archive.returncode != 0:
        sys.exit(f"error: no {RULES_DIR} at {commit}: {archive.stderr.decode().strip()}")
    with tarfile.open(fileobj=io.BytesIO(archive.stdout)) as tar:
        tar.extractall(corpus, filter="data")
    rules = os.path.join(corpus, RULES_DIR)
    return sorted(f for f in os.listdir(rules) if f.endswith(".md"))


def merged_prs(slug, base, fetch):
    out = run([
        "gh", "pr", "list", "--repo", slug, "--state", "merged", "--base", base,
        "--limit", str(fetch), "--json", PR_FIELDS,
    ])
    prs = json.loads(out)
    prs.sort(key=lambda pr: pr["mergedAt"], reverse=True)
    return prs


def changed_files(slug, pr):
    files = [f["path"] for f in pr["files"]]
    if len(files) < GH_FILES_CAP:
        return files
    out = run([
        "gh", "api", "--paginate", f"repos/{slug}/pulls/{pr['number']}/files",
        "--jq", ".[].filename",
    ])
    return [line for line in out.splitlines() if line]


def linear_identifier(pr):
    """The Linear issue a PR names, from its branch, a linear.app URL or its title."""
    branch = LINEAR_BRANCH.search(pr["headRefName"])
    if branch:
        return f"{branch.group(1).upper()}-{branch.group(2)}"
    url = LINEAR_URL.search(pr.get("body") or "")
    if url:
        return url.group(1).upper()
    title = LINEAR_ID.search(pr["title"])
    if title and title.group(1).isupper():
        return f"{title.group(1)}-{title.group(2)}"
    return None


def linear_issue(identifier, api_key):
    query = "query($id: String!) { issue(id: $id) { identifier title description url } }"
    request = urllib.request.Request(
        "https://api.linear.app/graphql",
        data=json.dumps({"query": query, "variables": {"id": identifier}}).encode(),
        headers={"Content-Type": "application/json", "Authorization": api_key},
    )
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            body = json.load(response)
    except (urllib.error.URLError, TimeoutError) as e:
        print(f"warning: Linear {identifier}: {e}", file=sys.stderr)
        return None
    return (body.get("data") or {}).get("issue")


def build_plan(pr, identifier, api_key):
    if identifier and api_key:
        issue = linear_issue(identifier, api_key)
        if issue:
            text = issue["title"].strip()
            description = (issue.get("description") or "").strip()
            if description:
                text = f"{text}\n\n{description}"
            return text, "linear", issue.get("url")
    return pr["title"].strip(), "pr-title", None


def skip_reason(pr, files):
    if SYNC_BRANCH.search(pr["headRefName"]):
        return "rule-sync branch"
    if not files:
        return "no changed files"
    if all(is_context_path(f) for f in files):
        return "only rule or context files"
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--repo", required=True, help="local clone of the repository")
    parser.add_argument("--limit", type=int, default=50, help="cases to build (default 50)")
    parser.add_argument("--freeze", help="commit to freeze the rule set at "
                        "(default: the fetched tip of the default branch)")
    parser.add_argument("--out", help="output directory (default ~/actual-eval/<repo name>)")
    parser.add_argument("--no-fetch", action="store_true",
                        help="do not run git fetch first")
    args = parser.parse_args()

    repo = os.path.abspath(os.path.expanduser(args.repo))
    out = os.path.abspath(os.path.expanduser(
        args.out or os.path.join("~/actual-eval", os.path.basename(repo))))
    slug = github_slug(repo)
    base = default_branch(repo)

    # Fetch only updates remote-tracking refs; the clone's checkout is untouched.
    if not args.no_fetch:
        git(repo, "fetch", "--quiet", "origin")
    freeze = git(repo, "rev-parse", "--verify", f"{args.freeze or 'origin/' + base}^{{commit}}")
    freeze_date = git(repo, "show", "-s", "--format=%cI", freeze)

    os.makedirs(out, exist_ok=True)
    rules = freeze_rules(repo, freeze, os.path.join(out, "corpus"))
    print(f"froze {len(rules)} rule files at {freeze[:12]} ({freeze_date})")

    api_key = os.environ.get("LINEAR_API_KEY")
    if not api_key:
        print("LINEAR_API_KEY is not set: plans fall back to PR titles", file=sys.stderr)

    # Fetch generously: some of the recent PRs are rule syncs and get skipped.
    prs = merged_prs(slug, base, max(args.limit * 3, 100))
    cases, skipped = [], []
    for pr in prs:
        if len(cases) == args.limit:
            break
        files = changed_files(slug, pr)
        reason = skip_reason(pr, files)
        if reason:
            skipped.append({"number": pr["number"], "title": pr["title"], "reason": reason})
            continue
        merge = (pr.get("mergeCommit") or {}).get("oid")
        identifier = linear_identifier(pr)
        plan, plan_source, linear_url = build_plan(pr, identifier, api_key)
        # A PR merged after the freeze was not in the history any rule was
        # written from, so it is a clean held-out case.
        in_history = bool(merge) and subprocess.run(
            ["git", "merge-base", "--is-ancestor", merge, freeze], cwd=repo,
        ).returncode == 0
        cases.append({
            "name": f"pr-{pr['number']}",
            "plan": plan,
            "paths": sorted(f for f in files if not f.startswith(".actual/")),
            "expected": [],
            "number": pr["number"],
            "url": pr["url"],
            "title": pr["title"],
            "body": pr.get("body") or "",
            "branch": pr["headRefName"],
            "merged_at": pr["mergedAt"],
            "merge_commit": merge,
            "base_commit": pr.get("baseRefOid"),
            "linear": identifier,
            "linear_url": linear_url,
            "plan_source": plan_source,
            "held_out": not in_history,
        })

    if len(cases) < args.limit:
        print(f"warning: only {len(cases)} eligible PRs found", file=sys.stderr)

    golden = [{k: c[k] for k in ("name", "plan", "paths", "expected")} for c in cases]
    with open(os.path.join(out, "golden.json"), "w") as f:
        json.dump(golden, f, indent=2)
        f.write("\n")
    with open(os.path.join(out, "golden.plan-only.json"), "w") as f:
        json.dump([{**g, "paths": []} for g in golden], f, indent=2)
        f.write("\n")
    with open(os.path.join(out, "cases.jsonl"), "w") as f:
        for case in cases:
            f.write(json.dumps(case) + "\n")
    with open(os.path.join(out, "manifest.json"), "w") as f:
        json.dump({
            "repository": slug,
            "base_branch": base,
            "freeze_commit": freeze,
            "freeze_date": freeze_date,
            "rule_files": len(rules),
            "cases": len(cases),
            "held_out": sum(c["held_out"] for c in cases),
            "plan_sources": {s: sum(c["plan_source"] == s for c in cases)
                             for s in sorted({c["plan_source"] for c in cases})},
            "skipped": skipped,
            "generated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        }, f, indent=2)
        f.write("\n")

    print(f"wrote {len(cases)} cases ({len(skipped)} PRs skipped) to {out}")


if __name__ == "__main__":
    main()
