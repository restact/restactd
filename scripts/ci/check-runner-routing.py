#!/usr/bin/env python3
"""Guard: every workflow job runs on a GitHub-hosted label or the routed expression. Usage:
check-runner-routing.py [WORKFLOW_DIR]. Exit 1 on a finding.

This is a hygiene check on the trusted branch, NOT a security control: a pull request runs its own
copy of the workflows, so it can edit this away. The control is outside the repo (the ARC runners
are not registered to the public repository). The guard keeps our own edits honest.

Allowlist, over every .github/workflows/*.y*ml:
  * runs-on is a literal GitHub-hosted label (ubuntu-*, macos-*, windows-*), `${{ matrix.os }}` whose
    every value is such a label, or exactly the routed expression for an arc-* label;
  * a routed job's first step is the fail-closed refusal step;
  * self-hosted, `vars.*` labels, labels from any other expression and reusable-workflow jobs
    (`uses:` at job level) are refused, and so is a pull_request_target trigger.
"""
import re, sys, pathlib
import yaml

HOSTED = re.compile(r"(ubuntu|macos|windows)-[a-z0-9.-]+")
ROUTED = re.compile(r"\$\{\{ github\.event\.repository\.private == true && '(arc-[a-z]+)' \|\| 'ubuntu-latest' \}\}")
GUARD_IF = "${{ runner.environment != 'github-hosted' && github.event.repository.private != true }}"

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
            if not steps or norm(steps[0].get("if", "")) != GUARD_IF or "exit 1" not in str(steps[0].get("run", "")):
                errs.append(f"{who}: first step must be the fail-closed refusal step")
        elif not HOSTED.fullmatch(ro):
            errs.append(f"{who}: runs-on {ro!r} is neither a hosted label nor the routed expression")
    return errs

d = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".github/workflows")
files = sorted(set(d.glob("*.yml")) | set(d.glob("*.yaml")))
errs = [e for p in files for e in check(p)]
for e in errs: print("check-runner-routing:", e, file=sys.stderr)
if not errs: print("check-runner-routing: ok")
sys.exit(1 if errs else 0)
