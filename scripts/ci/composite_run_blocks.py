"""Write each bash `run:` block of the composite actions to DIR as a numbered .sh file.

Usage: composite_run_blocks.py DIR ACTION.yml...
actionlint lints workflow files only, so this feeds the composite actions' scripts to shellcheck.
A `${{ ... }}` expression becomes a plain word, as actionlint does. A step whose shell is not bash
is an error, since the blocks are checked as bash. Prints the written paths, one per line.
"""
import os
import re
import sys

import yaml

out, files = sys.argv[1], sys.argv[2:]
n = 0
for path in files:
    with open(path, encoding="utf-8") as f:
        doc = yaml.safe_load(f)
    for i, step in enumerate(((doc or {}).get("runs") or {}).get("steps") or []):
        run = step.get("run")
        if not isinstance(run, str):
            continue
        if step.get("shell") != "bash":
            sys.exit(f"{path}: step {i + 1} has shell {step.get('shell')!r}, want bash")
        n += 1
        dest = os.path.join(out, f"{n:02d}-{os.path.basename(os.path.dirname(path))}-step{i + 1}.sh")
        with open(dest, "w", encoding="utf-8") as f:
            f.write("#!/usr/bin/env bash\n" + re.sub(r"\$\{\{.*?\}\}", "EXPR", run) + "\n")
        print(dest)
