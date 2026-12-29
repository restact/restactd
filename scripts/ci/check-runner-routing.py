#!/usr/bin/env python3
"""Guard: every workflow job runs on a pinned GitHub-hosted label and has a timeout. Usage:
check-runner-routing.py [WORKFLOW_DIR [SCAN_DIR...]]. Exit 1 on a finding.

This is a hygiene check on the trusted branch, NOT a security control: a pull request runs its own
copy of the workflows, so it can edit this away. The guard keeps our own edits honest.

Rules, over every .github/workflows/*.y*ml:
  * runs-on is exactly one label from HOSTED_LABELS, or `${{ matrix.os }}` whose matrix lists only such
    labels (an `include` list of rows that all carry `os`, or an `os:` list). A floating label
    (`*-latest`), self-hosted, arc-*, a label list, a runner group, `vars.*` and any other expression are refused;
  * every job has timeout-minutes: an integer above zero, or an expression;
  * no repository id is a routing key: `repository_id` (any case) and `GITHUB_REPOSITORY_ID` are
    refused in a workflow, and this repository's id does not appear under the scanned directories;
  * weekly-package.yml's job runs only when the repository is not private;
  * reusable-workflow jobs (`uses:` at job level) are refused, and so is a pull_request_target trigger.
"""
import re, sys, pathlib
import yaml

# Pinned images only: a floating label changes under us without an edit. A new image is added here on purpose.
HOSTED_LABELS = {"ubuntu-26.04", "ubuntu-24.04-arm", "macos-15"}
# A job that runs only once the repository is public (informational checks that need hosted network access).
PUBLIC_ONLY = {"weekly-package.yml": {"package": "${{ github.event.repository.private != true }}"}}
# Split so this file does not trip its own scan.
REPO_ID = "12556" "28624"
TEXT_SUFFIXES = {".yml", ".yaml", ".md", ".sh", ".py", ".json", ".toml", ".mk", ".txt"}

def norm(s): return re.sub(r"\s+", " ", str(s)).strip()

def matrix_labels(job):
    """The labels `matrix.os` can take, or None when the matrix does not state them as plain strings."""
    m = (job.get("strategy") or {}).get("matrix")
    if not isinstance(m, dict):
        return None
    vals = []
    if "os" in m:
        os_ = m["os"]
        if not isinstance(os_, list):
            return None
        vals += os_
    rows = m.get("include")
    if rows is not None:
        if not isinstance(rows, list):
            return None
        for row in rows:
            if not isinstance(row, dict) or "os" not in row:
                return None
            vals.append(row["os"])
    return vals or None

def check_runner(who, job):
    ro = job.get("runs-on")
    if isinstance(ro, str) and norm(ro) == "${{ matrix.os }}":
        vals = matrix_labels(job)
        if vals is None or not all(isinstance(v, str) and v in HOSTED_LABELS for v in vals):
            return [f"{who}: matrix.os must list only pinned hosted labels {sorted(HOSTED_LABELS)} (got {vals})"]
        return []
    if not (isinstance(ro, str) and ro in HOSTED_LABELS):
        return [f"{who}: runs-on {ro!r} is not one label from the hosted allowlist {sorted(HOSTED_LABELS)}"]
    return []

def check_timeout(who, job):
    t = job.get("timeout-minutes")
    if isinstance(t, bool) or t is None:
        return [f"{who}: no timeout-minutes"]
    if isinstance(t, int) and t > 0:
        return []
    if isinstance(t, str) and "${{" in t:
        return []
    return [f"{who}: timeout-minutes {t!r} must be a positive integer or an expression"]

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
        errs += check_runner(who, job)
        errs += check_timeout(who, job)
    if re.search(r"repository_id", path.read_text(), re.I):
        errs.append(f"{path}: the repository id (github.repository_id, GITHUB_REPOSITORY_ID) is not a routing key (it survives a visibility flip)")
    for name, want in PUBLIC_ONLY.get(path.name, {}).items():
        if norm(wf["jobs"].get(name, {}).get("if", "")) != want:
            errs.append(f"{path}: job {name} must carry exactly if: {want}")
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