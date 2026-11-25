"""Print every `run:` script of the `static` job in a workflow, one NUL-separated record each.

Usage: static_job_runs.py WORKFLOW.yml [JOB]   (JOB defaults to "static")
Only steps under jobs.<JOB>.steps count, so a step name, a comment or another job cannot stand in.
"""
import sys

import yaml

path = sys.argv[1]
job = sys.argv[2] if len(sys.argv) > 2 else "static"
with open(path, encoding="utf-8") as f:
    doc = yaml.safe_load(f)
steps = (((doc or {}).get("jobs") or {}).get(job) or {}).get("steps")
if not isinstance(steps, list):
    sys.exit(f"static_job_runs: no jobs.{job}.steps in {path}")
for step in steps:
    run = step.get("run") if isinstance(step, dict) else None
    if isinstance(run, str):
        sys.stdout.write(run + "\0")
