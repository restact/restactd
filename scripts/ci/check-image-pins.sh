#!/usr/bin/env bash
# Guard: every external container image reference is `name:tag@sha256:<64 hex>` (tag for the
# reader, digest for immutability; Dependabot's docker ecosystem bumps both).
#
# Scans, under ROOT:
#   Dockerfile*, *.Dockerfile: a `# syntax=` frontend line; FROM; the image of `COPY|ADD --from=` and
#     `RUN --mount ...from=` (also behind ONBUILD) unless it names a stage or index. ARG expansion follows
#     BuildKit: an ARG a FROM uses is the LAST global declaration's default (quotes removed); an undeclared
#     ARG, or one with no default, is empty (so `rust:${B}` is checked as `rust:`).
#   docker-compose*.yml, compose*.yml, .github/workflows/*.y(a)ml, .github/actions/*/action.y(a)ml: the
#     PARSED YAML (not lines), so a value on the next line, an anchor and a quoted key are read correctly:
#     `image:`, a scalar `container:`, and `uses: docker://`. A file that does not parse is an error.
#   workflows, composite actions, scripts/**/*.sh, plugins/**/*.sh and the Makefile: the image argument of
#     `docker [container|image] run|create|pull` (value-taking options skipped), `*_IMAGE ?=`/`:=`/`=`
#     assignments, and the BuildKit image of a `--driver-opt image=` / `driver-opts: image=`.
# A `${VAR:-default}` / `${VAR:=default}` ref (nested too) is checked by its default. One name:tag must carry
# one digest everywhere; `docker.io/library/x:t` is `x:t`.
# Exempt: `scratch`, a stage name or index, a ref still containing `$` outside a Dockerfile, a line
# carrying `# image-pin: local` (an image built earlier in the same job; a `\` continuation is one line),
# and scripts/ci/test-image-pins.sh (the self-test's own probes). Anything else it cannot resolve is a finding.
# Usage: check-image-pins.sh [ROOT]. Exit 1 with `file:line: <ref>` per violation.
set -u
root="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
exec python3 -I - "$root" <<'PY'
import os, re, sys
try:
    import yaml
except ImportError:
    print("check-image-pins: PyYAML is required (pip install -r scripts/ci/requirements.txt)", file=sys.stderr)
    sys.exit(2)

root = sys.argv[1]
SKIP_DIRS = {".git", "target", "node_modules", ".superpowers", ".claude", "fixtures", ".venv"}
PIN = re.compile(r"^[^@\s]+:[A-Za-z0-9_][A-Za-z0-9._-]*@sha256:[0-9a-f]{64}$")
MARK = "image-pin: local"
# docker run/create options that consume the following word.
ARG_OPTS = {"-p", "-v", "-e", "-u", "-w", "-l", "-h", "-m", "-a", "-c", "--name", "--network", "--net", "--user",
            "--entrypoint", "--workdir", "--mount", "--env", "--env-file", "--label", "--add-host", "--platform",
            "--cap-add", "--cap-drop", "--memory", "--cpus", "--restart", "--hostname", "--log-driver", "--tmpfs",
            "--pull", "--publish", "--volume", "--device", "--dns", "--group-add", "--ulimit", "--shm-size",
            "--security-opt", "--pid", "--ipc", "--cidfile", "--health-cmd", "--stop-signal",
            "--annotation", "--attach", "--blkio-weight", "--blkio-weight-device", "--cgroup-parent", "--cgroupns",
            "--cpu-period", "--cpu-quota", "--cpu-rt-period", "--cpu-rt-runtime", "--cpu-shares", "--cpuset-cpus",
            "--cpuset-mems", "--detach-keys", "--device-cgroup-rule", "--device-read-bps", "--device-read-iops",
            "--device-write-bps", "--device-write-iops", "--dns-option", "--dns-search", "--domainname", "--expose",
            "--gpus", "--health-interval", "--health-retries", "--health-start-interval", "--health-start-period",
            "--health-timeout", "--ip", "--ip6", "--isolation", "--label-file", "--link", "--link-local-ip",
            "--log-opt", "--mac-address", "--memory-reservation", "--memory-swap", "--memory-swappiness",
            "--network-alias", "--net-alias", "--oom-score-adj", "--pids-limit", "--runtime", "--stop-timeout",
            "--storage-opt", "--sysctl", "--umask", "--userns", "--uts", "--volume-driver", "--volumes-from",
            "--kernel-memory", "--cpu-count", "--cpu-percent", "--io-maxbandwidth", "--io-maxiops"}
bad = []
digests = {}  # name:tag -> {digest: first "file:line"}
DEFAULT = re.compile(r"\$\{[A-Za-z_][A-Za-z0-9_]*:?[-=]([^{}]*)\}")
DOCKER_HUB = re.compile(r"^(?:(?:index\.|registry-1\.)?docker\.io/)(?:library/)?")

def check(rel, n, ref, strict=False):
    """strict (a Dockerfile ref, fully expanded): an empty ref or a leftover `$` is a finding, not an exemption."""
    ref = ref.strip().strip("\"'")
    if ref.startswith("docker://"):
        ref = ref[len("docker://"):]
    while True:  # innermost ${X:-d} / ${X:=d} first, so nested defaults resolve
        new = DEFAULT.sub(lambda m: m.group(1), ref)
        if new == ref:
            break
        ref = new
    if ref == "scratch":
        return
    if strict and (not ref or "$" in ref):
        bad.append(f"{rel}:{n}: {ref or '<empty image reference>'}")
        return
    if not ref or "$" in ref:
        return
    if not PIN.match(ref):
        bad.append(f"{rel}:{n}: {ref}")
        return
    nametag, dg = ref.split("@", 1)
    nametag = DOCKER_HUB.sub("", nametag)
    digests.setdefault(nametag, {}).setdefault(dg, f"{rel}:{n}")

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

ARG_TOK = re.compile(r"\s*([A-Za-z_][A-Za-z0-9_]*)(?:=(\"[^\"]*\"|'[^']*'|\S*))?(?=\s|$)")

def unquote(v):
    if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'":
        return v[1:-1]
    return v

def expand(ref, args, n):
    """Substitute plain $NAME / ${NAME} from args (undeclared or no default: empty); returns (ref, line)."""
    def sub(m):
        nonlocal n
        name = m.group(1) or m.group(2)
        if name in args:
            an, val = args[name]
            if an:
                n = an
            return val
        return ""
    return re.sub(r"\$(?:\{([A-Za-z_][A-Za-z0-9_]*)\}|([A-Za-z_][A-Za-z0-9_]*))", sub, ref), n

def dockerfile(rel, text):
    stages, gargs, sargs, seen_from = set(), {}, {}, False
    for n, line in logical_lines(text):
        if MARK in line:
            continue
        sx = re.match(r"\s*#\s*syntax\s*=\s*(\S+)", line, re.I)
        if sx:
            check(rel, n, sx.group(1), True)
            continue
        a = re.match(r"\s*ARG\s+(.*)$", line, re.I)
        if a:
            rest, pos = a.group(1), 0
            while True:
                t = ARG_TOK.match(rest, pos)
                if not t:
                    break
                val = (n, unquote(t.group(2))) if t.group(2) is not None else (0, "")
                sargs[t.group(1)] = val
                if not seen_from:
                    gargs[t.group(1)] = val
                pos = t.end()
            continue
        om = re.match(r"\s*(?:ONBUILD\s+)?(?:COPY|ADD|RUN)\b", line, re.I)
        if om:
            for fm in re.finditer(r"(?:--from=|\bfrom=)([^\s,]+)", line):
                src, sn = expand(fm.group(1), sargs, n)
                if src.lower() not in stages and not src.isdigit():
                    check(rel, sn, src, True)
            continue
        m = re.match(r"\s*FROM\s+(.*)$", line, re.I)
        if not m:
            continue
        seen_from = True
        toks = [t for t in m.group(1).split() if not t.startswith("--")]
        if not toks:
            continue
        ref, rn = expand(toks[0], gargs, n)
        if ref.lower() not in stages:
            check(rel, rn, ref, True)
        if len(toks) >= 3 and toks[1].upper() == "AS":
            stages.add(toks[2].lower())

def compose(rel, text):
    lines = text.splitlines()
    try:
        docs = list(yaml.compose_all(text))
    except yaml.YAMLError as e:
        mk = getattr(e, "problem_mark", None)
        bad.append(f"{rel}:{mk.line + 1 if mk else 0}: unparseable YAML, cannot verify image refs")
        return
    def marked(*nodes):
        return any(MARK in lines[x.start_mark.line] for x in nodes if x.start_mark.line < len(lines))
    def walk(node):
        if isinstance(node, yaml.MappingNode):
            for k, v in node.value:
                if isinstance(k, yaml.ScalarNode) and isinstance(v, yaml.ScalarNode) and not marked(k, v):
                    if k.value in ("image", "container") or (k.value == "uses" and v.value.startswith("docker://")):
                        check(rel, v.start_mark.line + 1, v.value)
                walk(v)
        elif isinstance(node, yaml.SequenceNode):
            for v in node.value:
                walk(v)
    for d in docs:
        walk(d)

def shellish(rel, text):
    for n, line in logical_lines(text):
        s = line.strip()
        if s.startswith("#") or MARK in line:
            continue
        m = re.match(r"\s*[A-Za-z0-9_]*_IMAGE\s*[?:]?=\s*(\S+)", line)
        if m:
            check(rel, n, m.group(1)); continue
        # BuildKit's own image: `buildx create --driver-opt image=REF`, `driver-opts: image=REF` (setup-buildx-action), or a
        # block-scalar line `image=REF` under driver-opts.
        for m in re.finditer(r"(?:--driver-opt[= ]\s*|driver-opts:\s*[|>-]?\s*|^\s*)[\"']?image=([^\s\"']+)", line):
            check(rel, n, m.group(1))
        for m in re.finditer(r"docker\s+(?:(?:container|image)\s+)?(run|create|pull)\b(.*)", line):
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

SELFTEST = os.path.join("scripts", "ci", "test-image-pins.sh")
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
        if rel == SELFTEST:
            continue
        if f.startswith("Dockerfile") or f.endswith(".Dockerfile"):
            dockerfile(rel, text)
        elif re.fullmatch(r"(docker-)?compose[\w.-]*\.ya?ml", f):
            compose(rel, text)
        elif (rel.startswith(os.path.join(".github", "workflows") + os.sep)
              or re.match(r"\.github/actions/[^/]+/action\.ya?ml$", rel)) and f.endswith((".yml", ".yaml")):
            compose(rel, text)
            shellish(rel, text)
        elif f == "Makefile":
            shellish(rel, text)
        elif f.endswith(".sh") and (rel.startswith("scripts" + os.sep) or rel.startswith("plugins" + os.sep)):
            shellish(rel, text)

for nametag, ds in sorted(digests.items()):
    if len(ds) > 1:
        bad.append(f"{nametag}: {len(ds)} different digests (" + ", ".join(f"{w} {d[:19]}" for d, w in ds.items()) + ")")

if bad:
    print("\n".join(bad))
    print("check-image-pins: pin each external image as name:tag@sha256:<digest>.", file=sys.stderr)
    sys.exit(1)
print("check-image-pins: ok")
PY
