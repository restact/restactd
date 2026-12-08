#!/usr/bin/env python3
"""Guard: every workflow job runs on a GitHub-hosted label or the routed expression. Usage:
check-runner-routing.py [WORKFLOW_DIR [SCAN_DIR...]]. Exit 1 on a finding.

This is a hygiene check on the trusted branch, NOT a security control: a pull request runs its own
copy of the workflows, so it can edit this away. The control is outside the repo (the ARC runners
are not registered to the public repository). The guard keeps our own edits honest.

Routing follows the repository's visibility, which flips in place: `github.event.repository.private`
is true only while the repository is private, so anything else (public, or no payload) is hosted.

Allowlist, over every .github/workflows/*.y*ml:
  * runs-on is a literal GitHub-hosted label (ubuntu-*, macos-*, windows-*), `${{ matrix.os }}` whose
    every value is such a label, or exactly the routed expression for an arc-* label;
  * a routed job's first step is the fail-closed refusal step: off a hosted runner it asks the API
    whether the repository is private and exits 1 unless the answer is exactly `true`;
  * no repository id is a routing key: `github.repository_id` is refused in a workflow, and the id
    of the repository that went public does not appear under the scanned directories;
  * self-hosted, `vars.*` labels, labels from any other expression and reusable-workflow jobs
    (`uses:` at job level) are refused, and so is a pull_request_target trigger.
"""
import re, sys, pathlib
import yaml

HOSTED = re.compile(r"(ubuntu|macos|windows)-[a-z0-9.-]+")
ROUTED = re.compile(r"\$\{\{ github\.event\.repository\.private == true && '(arc-[a-z]+)' \|\| 'ubuntu-latest' \}\}")
GUARD_IF = "${{ runner.environment != 'github-hosted' }}"
GUARD_ENV = "${{ github.token }}"
GUARD_CALL = 'gh api "repos/$GITHUB_REPOSITORY" --jq .private'
# Split so this file does not trip its own scan.
REPO_ID = "12556" "28624"
TEXT_SUFFIXES = {".yml", ".yaml", ".md", ".sh", ".py", ".json", ".toml", ".mk", ".txt"}

def norm(s): return re.sub(r"\s+", " ", str(s)).strip()

def check(path):
    wf = yaml.safe_load(path.read_text())
    on = wf.get(True, wf.get("on")) or {}
    trig = set(on) if isinstance(on, (dict, list)) else {on}
    errs = []
    if "pull_request_target" in trig:
        errs.append(f"{path}: pull_request_target is not allowed (it runs with secrets)")
    for name, job in wf["jobs"].items():
        who = f"{path}: job {name}"
        if "uses" in job:
            errs.append(f"{who}: reusable-workflow jobs are not allowed (their runners are not checked)")
            continue
        ro = norm(job.get("runs-on", ""))
        if ro == "${{ matrix.os }}":
            vals = [i.get("os") for i in (job.get("strategy", {}).get("matrix", {}).get("include") or [])]
            if not vals or not all(isinstance(v, str) and HOSTED.fullmatch(v) for v in vals):
                errs.append(f"{who}: matrix.os values are not all GitHub-hosted labels ({vals})")
        elif ROUTED.fullmatch(ro):
            steps = job.get("steps") or []
            first = steps[0] if steps else {}
            run = str(first.get("run", ""))
            if (norm(first.get("if", "")) != GUARD_IF or "exit 1" not in run or GUARD_CALL not in run
                    or norm((first.get("env") or {}).get("GH_TOKEN", "")) != GUARD_ENV):
                errs.append(f"{who}: first step must be the fail-closed refusal step (gh api visibility check, exit 1 unless true)")
        elif not HOSTED.fullmatch(ro):
            errs.append(f"{who}: runs-on {ro!r} is neither a hosted label nor the routed expression")
    if "repository_id" in path.read_text():
        errs.append(f"{path}: github.repository_id is not a routing key (the repository id survives a visibility flip)")
    return errs

def scan_ids(roots):
    errs = []
    for root in roots:
        for p in sorted(pathlib.Path(root).rglob("*")):
            if "__pycache__" in p.parts or not p.is_file() or p.suffix not in TEXT_SUFFIXES:
                continue
            try:
                if REPO_ID in p.read_text():
                    errs.append(f"{p}: contains the repository id literal")
            except (UnicodeDecodeError, OSError):
                pass
    return errs

d = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".github/workflows")
scan = sys.argv[2:] if len(sys.argv) > 1 else [".github", "scripts", "docs"]
files = sorted(set(d.glob("*.yml")) | set(d.glob("*.yaml")))
errs = [e for p in files for e in check(p)] + scan_ids(scan + [str(d)])
for e in errs: print("check-runner-routing:", e, file=sys.stderr)
if not errs: print("check-runner-routing: ok")
sys.exit(1 if errs else 0)