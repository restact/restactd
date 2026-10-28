#!/usr/bin/env bash
# Guard: every external container image reference is `name:tag@sha256:<64 hex>` (tag for the
# reader, digest for immutability; Dependabot's docker ecosystem bumps both).
#
# Scans, under ROOT: Dockerfile* (FROM), docker-compose*.yml / compose*.yml (image:),
# .github/workflows/*.yml (image:), scripts/**/*.sh and the Makefile (the image argument of
# `docker run`/`docker pull`, and `*_IMAGE ?=`/`:=`/`=` assignments).
# Exempt: `scratch`, a FROM naming an earlier stage, a ref containing `$` (a variable), and a
# line carrying `# image-pin: local` (an image built earlier in the same job).
# Usage: check-image-pins.sh [ROOT]. Exit 1 with `file:line: <ref>` per violation.
set -u
root="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
exec python3 -I - "$root" <<'PY'
import os, re, sys

root = sys.argv[1]
SKIP_DIRS = {".git", "target", "node_modules", ".superpowers", ".claude", "fixtures", "graft", ".venv"}
PIN = re.compile(r"^[^@\s]+:[A-Za-z0-9_][A-Za-z0-9._-]*@sha256:[0-9a-f]{64}$")
MARK = "image-pin: local"
# docker run/create options that consume the following word.
ARG_OPTS = {"-p", "-v", "-e", "-u", "-w", "-l", "-h", "-m", "-a", "--name", "--network", "--net", "--user",
            "--entrypoint", "--workdir", "--mount", "--env", "--env-file", "--label", "--add-host", "--platform",
            "--cap-add", "--cap-drop", "--memory", "--cpus", "--restart", "--hostname", "--log-driver", "--tmpfs",
            "--pull", "--publish", "--volume", "--device", "--dns", "--group-add", "--ulimit", "--shm-size",
            "--security-opt", "--pid", "--ipc", "--cidfile", "--health-cmd", "--stop-signal"}
bad = []

def check(rel, n, ref):
    ref = ref.strip().strip("\"'")
    if not ref or "$" in ref or ref == "scratch":
        return
    if not PIN.match(ref):
        bad.append(f"{rel}:{n}: {ref}")

def logical_lines(text):
    """(first physical line number, joined text) with backslash continuations folded."""
    out, buf, start = [], "", 0
    for i, line in enumerate(text.splitlines(), 1):
        if not buf:
            start = i
        if line.rstrip().endswith("\\"):
            buf += line.rstrip()[:-1] + " "
            continue
        out.append((start, buf + line)); buf = ""
    if buf:
        out.append((start, buf))
    return out

def dockerfile(rel, text):
    stages = set()
    for n, line in logical_lines(text):
        m = re.match(r"\s*FROM\s+(.*)$", line, re.I)
        if not m or MARK in line:
            continue
        toks = [t for t in m.group(1).split() if not t.startswith("--")]
        if not toks:
            continue
        ref = toks[0]
        if ref not in stages:
            check(rel, n, ref)
        if len(toks) >= 3 and toks[1].upper() == "AS":
            stages.add(toks[2])

def compose(rel, text):
    for n, line in enumerate(text.splitlines(), 1):
        m = re.match(r"\s*(?:-\s*)?image:\s*(\S+)", line)
        if m and MARK not in line:
            check(rel, n, m.group(1))

def shellish(rel, text):
    for n, line in logical_lines(text):
        s = line.strip()
        if s.startswith("#") or MARK in line:
            continue
        m = re.match(r"\s*[A-Za-z0-9_]*_IMAGE\s*[?:]?=\s*(\S+)", line)
        if m:
            check(rel, n, m.group(1)); continue
        for m in re.finditer(r"docker\s+(run|create|pull)\b(.*)", line):
            verb, rest = m.group(1), m.group(2)
            toks = rest.replace("$(", " $(").split()
            i = 0
            while i < len(toks):
                t = toks[i]
                if verb == "pull" and t.startswith("-"):
                    i += 1; continue
                if t.startswith("-"):
                    i += 2 if (t in ARG_OPTS) else 1; continue
                check(rel, n, t.rstrip(")"))
                break

for d, dirs, files in os.walk(root):
    dirs[:] = [x for x in dirs if x not in SKIP_DIRS]
    relroot = os.path.relpath(d, root)
    for f in files:
        rel = os.path.normpath(os.path.join(relroot, f))
        path = os.path.join(d, f)
        try:
            text = open(path, encoding="utf-8").read()
        except (UnicodeDecodeError, OSError):
            continue
        if f.startswith("Dockerfile"):
            dockerfile(rel, text)
        elif re.fullmatch(r"(docker-)?compose[\w.-]*\.ya?ml", f):
            compose(rel, text)
        elif rel.startswith(".github/workflows/") and f.endswith((".yml", ".yaml")):
            compose(rel, text)
        elif f == "Makefile":
            shellish(rel, text)
        elif f.endswith(".sh") and (rel.startswith("scripts" + os.sep) or rel.startswith("plugins" + os.sep)) \
                and not os.path.basename(rel).startswith("test-"):
            shellish(rel, text)

if bad:
    print("\n".join(bad))
    print("check-image-pins: pin each external image as name:tag@sha256:<digest>.", file=sys.stderr)
    sys.exit(1)
print("check-image-pins: ok")
PY
