#!/usr/bin/env python3
"""Guard: no workflow job reachable from a pull request can land on a self-hosted (ARC) runner
for a fork or public-repo PR. Usage: check-runner-routing.py [WORKFLOW_DIR]. Exit 1 on a finding.

Rules, over every .github/workflows/*.yml:
  * a workflow that triggers on pull_request_target is refused (it would run with secrets);
  * a job of a workflow with a pull_request trigger whose runs-on names an arc-* label must use
    the routed expression (the PR-origin predicate below, hosted when it is true), and must open
    with the self-hosted refusal step carrying the same predicate;
  * a workflow without a pull_request trigger may name arc-* labels freely (push, schedule,
    workflow_dispatch are not reachable from a fork).
"""
import re, sys, pathlib
import yaml

PRED = ("github.event_name == 'pull_request' && (github.event.repository.private == false "
        "|| github.event.pull_request.head.repo.full_name != github.repository)")

def norm(s): return re.sub(r"\s+", " ", str(s)).strip()

def check(path):
    wf = yaml.safe_load(path.read_text())
    on = wf.get(True, wf.get("on")) or {}
    trig = set(on) if isinstance(on, (dict, list)) else {on}
    errs = []
    if "pull_request_target" in trig:
        errs.append(f"{path}: pull_request_target is not allowed (it runs with secrets)")
    if "pull_request" not in trig:
        return errs
    for name, job in wf["jobs"].items():
        ro = norm(job.get("runs-on", ""))
        if "arc-" not in ro:
            continue
        m = re.fullmatch(r"\$\{\{ \((.*)\) && 'ubuntu-latest' \|\| '(arc-[a-z]+)' \}\}", ro)
        if not m or norm(m.group(1)) != PRED:
            errs.append(f"{path}: job {name}: runs-on is not the routed expression ({ro!r})")
        steps = job.get("steps") or []
        want = norm("${{ runner.environment == 'self-hosted' && %s }}" % PRED)
        if not steps or norm(steps[0].get("if", "")) != want or "exit 1" not in str(steps[0].get("run", "")):
            errs.append(f"{path}: job {name}: first step must be the self-hosted refusal step")
    return errs

d = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".github/workflows")
errs = [e for p in sorted(d.glob("*.yml")) for e in check(p)]
for e in errs: print("check-runner-routing:", e, file=sys.stderr)
if not errs: print("check-runner-routing: ok")
sys.exit(1 if errs else 0)
