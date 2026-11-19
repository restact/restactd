#!/usr/bin/env bash
# Guard: every external container image reference is `name:tag@sha256:<64 hex>` (tag for the
# reader, digest for immutability; Dependabot's docker ecosystem bumps both).
#
# Scans, under ROOT: Dockerfile* and *.Dockerfile (a `# syntax=` frontend line, FROM, with the default of any ARG a FROM uses, and the image of
# `COPY|ADD --from=` or `--mount ...from=` unless it names a stage), docker-compose*.yml /
# compose*.yml (image:), .github/workflows/*.yml and .github/actions/*/action.yml (image:,
# container:, and the shell lines below), scripts/**/*.sh, plugins/**/*.sh and the Makefile (the
# image argument of `docker run`/`docker pull`, `*_IMAGE ?=`/`:=`/`=` assignments, the BuildKit image of a
# `--driver-opt image=` / `driver-opts: image=`, and any other `name[:tag]@sha256:<digest>` token), and docs/**/*.md
# (`name:tag@sha256:<digest>` tokens only, outside URLs). A
# `${VAR:-default}` ref is checked by its default. One name:tag must carry one digest everywhere.
# Tracking (restact#1077): when ROOT has .github/dependabot.yml, every ref must equal, tag AND digest, a
# ref Dependabot bumps: a literal FROM in a Dockerfile in a `docker` entry's directory, or a literal
# `image:` in a compose file in a `docker-compose` entry's directory (not an ARG default, `COPY --from=`
# or `# syntax=`, which Dependabot leaves alone). An image pinned only where Dependabot cannot look (a script, the
# Makefile, a workflow) gets a FROM line in scripts/ci/image-pins/Dockerfile, the never-built tracker, so a
# Dependabot bump of the tracker fails every copy left on the old tag or digest until it is updated.
# Exempt: `scratch`, a stage name or index, a ref still containing `$` after defaults are
# resolved, a line carrying `# image-pin: local` (an image built earlier in the same job), and
# scripts/ci/test-image-pins.sh (the self-test's own probes).
# The tracker is not under .github/: GitHub refuses a Dependabot docker or docker-compose PR that writes there, so
# an entry whose directory (literal or glob) lies under /.github is a violation too.
# Usage: check-image-pins.sh [--fix | --list] [ROOT] (any order). Exit 1 with `file:line: <ref>` per violation; exit 2 on an
# unknown option.
# --list prints every unique pinned ref the scan sees as `name:tag@sha256:<digest> file:line` (the first place it occurs,
# in path order) and runs no rule; check-image-pins-resolve.sh asks each ref's registry whether it is still served.
# --fix (`make sync-image-pins`) first rewrites every copy that is not a tracked pin to the tracked ref of the same
# image: the one with its tag if it has a tracked tag (a new digest), else the image's only tracked ref (a Dependabot
# bump of tag and digest). A copy with no such ref (an untracked image, or a tag matching none of several tracked
# tags) is left for a person. Then it checks as usual, so its exit status is the guard's.
set -u
fix=0 list=0 root=
for a in "$@"; do
  case "$a" in
    --fix) fix=1 ;;
    --list) list=1 ;;
    -*) echo "check-image-pins: unknown option '$a'" >&2; exit 2 ;;
    *) root="$a" ;;
  esac
done
[ "$fix$list" = 11 ] && { echo "check-image-pins: --fix and --list exclude each other" >&2; exit 2; }
root="${root:-$(cd "$(dirname "$0")/../.." && pwd)}"
py="$(cat <<'PY'
import os, re, sys

root = sys.argv[1]
FIX = sys.argv[2] == "1"
LIST = sys.argv[2] == "2"
refs = []  # (rel, line, name:tag@digest) of every pinned ref
sources = []  # (rel, text) of every Dockerfile and compose file, for the tracking rule
SKIP_DIRS = {".git", "target", "node_modules", ".superpowers", ".claude", "fixtures", ".venv"}
PIN = re.compile(r"^[^@\s]+:[A-Za-z0-9_][A-Za-z0-9._-]*@sha256:[0-9a-f]{64}$")
MARK = "image-pin: local"
# docker run/create options that consume the following word.
ARG_OPTS = {"-p", "-v", "-e", "-u", "-w", "-l", "-h", "-m", "-a", "--name", "--network", "--net", "--user",
            "--entrypoint", "--workdir", "--mount", "--env", "--env-file", "--label", "--add-host", "--platform",
            "--cap-add", "--cap-drop", "--memory", "--cpus", "--restart", "--hostname", "--log-driver", "--tmpfs",
            "--pull", "--publish", "--volume", "--device", "--dns", "--group-add", "--ulimit", "--shm-size",
            "--security-opt", "--pid", "--ipc", "--cidfile", "--health-cmd", "--stop-signal"}
bad = []
digests = {}  # name:tag -> {digest: first "file:line"}
DEFAULT = re.compile(r"\$\{[A-Za-z_][A-Za-z0-9_]*:?-([^}]*)\}")

def check(rel, n, ref):
    ref = ref.strip().strip("\"'")
    if ref.startswith("docker://"):
        ref = ref[len("docker://"):]
    ref = DEFAULT.sub(lambda m: m.group(1), ref)
    if not ref or "$" in ref or ref == "scratch":
        return
    if not PIN.match(ref):
        bad.append(f"{rel}:{n}: {ref}")
        return
    nametag, dg = ref.split("@", 1)
    digests.setdefault(nametag, {}).setdefault(dg, f"{rel}:{n}")
    refs.append((rel, n, ref))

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
    stages, args = set(), {}
    for n, line in logical_lines(text):
        if MARK in line:
            continue
        sx = re.match(r"\s*#\s*syntax\s*=\s*(\S+)", line, re.I)
        if sx:
            check(rel, n, sx.group(1))
            continue
        a = re.match(r"\s*ARG\s+(.*)$", line, re.I)
        if a:
            for pair in re.finditer(r"([A-Za-z_][A-Za-z0-9_]*)=(\S*)", a.group(1)):
                args.setdefault(pair.group(1), (n, pair.group(2)))
            continue
        for fm in re.finditer(r"(?:--from=|\bfrom=)([^\s,]+)", line):
            src = fm.group(1)
            if re.match(r"\s*(?:COPY|ADD|RUN)\b", line, re.I) and src.lower() not in stages and not src.isdigit():
                check(rel, n, src)
        m = re.match(r"\s*FROM\s+(.*)$", line, re.I)
        if not m:
            continue
        toks = [t for t in m.group(1).split() if not t.startswith("--")]
        if not toks:
            continue
        ref = toks[0]
        # substitute every known ARG default, whole or partial; the finding is reported at the ARG line
        def sub(m):
            nonlocal n
            name = m.group(1) or m.group(2)
            if name in args:
                n, val = args[name]
                return val
            return m.group(0)
        ref = re.sub(r"\$(?:\{([A-Za-z_][A-Za-z0-9_]*)\}|([A-Za-z_][A-Za-z0-9_]*))", sub, ref)
        if ref.lower() not in stages:
            check(rel, n, ref)
        if len(toks) >= 3 and toks[1].upper() == "AS":
            stages.add(toks[2].lower())

def compose(rel, text):
    for n, line in enumerate(text.splitlines(), 1):
        if MARK in line:
            continue
        m = re.match(r"\s*(?:-\s*)?(?:image|container):\s*[\"']?(\$\{[^}]*\}|[^\s{#\"'][^\s,}#\"']*)", line)
        if m:
            check(rel, n, m.group(1))
        for m in re.finditer(r"[{,]\s*image:\s*([^\s,}]+)", line):
            check(rel, n, m.group(1))

def pinned_tokens(rel, n, line, prose=False):
    """Every digest-pinned ref on the line, whatever holds it (`SKOPEO=...`, `export X=...`, `${X:-...}`, a second
    image on a line, a Markdown code span), so each pin is held to the tracking rule. The walk back takes in `$`,
    braces and parentheses, so a ref built from a variable (`${REG}/x`, `x:${TAG}`) keeps check()'s `$` exemption,
    and only a `${VAR:-` / `${VAR-` default prefix is cut. In prose (docs) a ref without a tag, or inside a URL,
    is left alone: `cosign verify name@sha256:...` names an image, not a copy of a pin."""
    for m in re.finditer(r"@sha256:[0-9a-f]{64}", line):
        j = m.start()
        while j > 0 and re.match(r"[\w./:${}()-]", line[j - 1]):
            j -= 1
        tok = re.sub(r"^.*\$\{[A-Za-z_][A-Za-z0-9_]*:?-", "", line[j:m.start()]).lstrip("-") + m.group(0)
        if prose and ("://" in tok or not PIN.match(tok)):
            continue
        check(rel, n, tok)

def shellish(rel, text):
    for n, line in logical_lines(text):
        s = line.strip()
        if s.startswith("#") or MARK in line:
            continue
        pinned_tokens(rel, n, line)
        m = re.match(r"\s*[A-Za-z0-9_]*_IMAGE\s*[?:]?=\s*(\S+)", line)
        if m:
            check(rel, n, m.group(1)); continue
        # BuildKit's own image: `buildx create --driver-opt image=REF`, `driver-opts: image=REF` (setup-buildx-action), or a
        # block-scalar line `image=REF` under driver-opts.
        for m in re.finditer(r"(?:--driver-opt[= ]\s*|driver-opts:\s*[|>-]?\s*|^\s*)[\"']?image=([^\s\"']+)", line):
            check(rel, n, m.group(1))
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
            dockerfile(rel, text); sources.append((rel, text))
        elif re.fullmatch(r"(docker-)?compose[\w.-]*\.ya?ml", f):
            compose(rel, text); sources.append((rel, text))
        elif (rel.startswith(os.path.join(".github", "workflows") + os.sep)
              or re.match(r"\.github/actions/[^/]+/action\.ya?ml$", rel)) and f.endswith((".yml", ".yaml")):
            compose(rel, text)
            shellish(rel, text)
        elif f == "Makefile":
            shellish(rel, text)
        elif f.endswith(".sh") and (rel.startswith("scripts" + os.sep) or rel.startswith("plugins" + os.sep)):
            shellish(rel, text)
        elif f.endswith(".md") and rel.startswith("docs" + os.sep):
            # Docs: only digest-pinned refs (an operator copies them); unpinned example commands are prose.
            for n, line in enumerate(text.splitlines(), 1):
                if MARK not in line:
                    pinned_tokens(rel, n, line, prose=True)

if LIST:
    first = {}
    for rel, n, ref in refs:
        if ref not in first or (rel, n) < first[ref]:
            first[ref] = (rel, n)
    for ref, (rel, n) in sorted(first.items()):
        print(f"{ref} {rel}:{n}")
    sys.exit(0)

for nametag, ds in sorted(digests.items()):
    if len(ds) > 1:
        bad.append(f"{nametag}: {len(ds)} different digests (" + ", ".join(f"{w} {d[:19]}" for d, w in ds.items()) + ")")

def watched():
    """The files Dependabot's docker and docker-compose entries read: each entry's directories, not
    recursive, with a glob's `*` matching within one path segment."""
    path = os.path.join(root, ".github", "dependabot.yml")
    if not os.path.isfile(path):
        return None
    dirs = {"docker": [], "docker-compose": []}
    try:
        import yaml
        conf = yaml.safe_load(open(path, encoding="utf-8")) or {}
        for u in conf.get("updates") or []:
            eco = u.get("package-ecosystem")
            if eco in dirs:
                for d in u.get("directories") or [u.get("directory", "/")]:
                    segs = os.path.normpath(d.strip("/") or ".").split(os.sep)
                    if segs[0] == ".github":
                        bad.append(f".github/dependabot.yml: {eco} directory {d} is under .github/ (GitHub refuses a Dependabot {eco} PR that writes under .github/)")
                    dirs[eco].append(segs)
    except Exception as e:  # fail closed, but say why instead of a traceback
        bad.append(f".github/dependabot.yml: cannot read it for the tracking rule ({type(e).__name__}: {e})")
        return None
    import fnmatch
    def hit(rel, eco):
        d, f = os.path.split(rel)
        d = (d or ".").split(os.sep)
        if not any(len(g) == len(d) and all(map(fnmatch.fnmatchcase, d, g)) for g in dirs[eco]):
            return False
        if eco == "docker":
            return f.startswith("Dockerfile") or f.endswith(".Dockerfile")
        return re.fullmatch(r"(docker-)?compose[\w.-]*\.ya?ml", f) is not None
    return lambda rel: hit(rel, "docker") or hit(rel, "docker-compose")

is_watched = watched()
fixes = {}  # rel -> {stale ref: tracked ref}, for --fix
if is_watched is not None:
    # What Dependabot actually bumps: a literal FROM (after any --flags) or a literal compose `image:`.
    BUMPED = re.compile(r"^\s*(?:FROM\s+(?:--\S+\s+)*|image:\s*[\"']?)([^\s\"'$]+@sha256:[0-9a-f]{64})(?=[\s\"']|$)", re.I)
    tracked = {m.group(1) for rel, text in sources if is_watched(rel)
               for line in text.splitlines() for m in [BUMPED.match(line)] if m}
    for rel, n, ref in dict.fromkeys(refs):  # a workflow line is read as compose and as shell: once each
        if ref in tracked:
            continue
        name = ref.split("@", 1)[0].rsplit(":", 1)[0]
        others = sorted({t.split("@", 1)[0] for t in tracked if t.split("@", 1)[0].rsplit(":", 1)[0] == name})
        why = (f"Dependabot tracks {', '.join(others)}; `make sync-image-pins` updates the copies" if others
               else "no file Dependabot watches carries it; add a FROM line to scripts/ci/image-pins/Dockerfile")
        bad.append(f"{rel}:{n}: {ref.split('@', 1)[0]} is not a tracked pin ({why})")
        same = sorted({t for t in tracked if t.split("@", 1)[0] == ref.split("@", 1)[0]})
        cands = sorted({t for t in tracked if t.split("@", 1)[0].rsplit(":", 1)[0] == name})
        # One tracked digest for the copy's tag, else one tracked ref for the image; two (mid-bump) is ambiguous.
        new = same[0] if len(same) == 1 else (cands[0] if not same and len(cands) == 1 else None)
        if new:
            fixes.setdefault(rel, {})[ref] = new

if FIX:
    for rel, subs in sorted(fixes.items()):
        path = os.path.join(root, rel)
        with open(path, encoding="utf-8", newline="") as f:  # newline="": keep CRLF endings as they are
            old = f.read()
        lines = old.splitlines(keepends=True)
        for ref, new in subs.items():
            # A whole ref only: not the tail of a longer name, though `docker://`, `${VAR:-` or `${VAR-` may
            # precede it. A line marked `image-pin: local` is never touched.
            def whole(m):
                before = m.string[:m.start()]
                c = before[-1:] or " "
                ok = (not re.match(r"[\w./-]", c) or before.endswith("docker://")
                      or (c == "-" and re.search(r"\$\{[A-Za-z_][A-Za-z0-9_]*:?-$", before)))
                return new if ok else m.group(0)
            hits = 0
            for k, line in enumerate(lines):
                if MARK not in line:
                    lines[k], c = re.subn(re.escape(ref) + r"(?![0-9a-f])", whole, line)
                    hits += c if lines[k] != line else 0
            name_tag = ref.split("@", 1)[0]
            if hits:
                print(f"sync-image-pins: {rel}: {name_tag} -> {new.split('@', 1)[0]}@{new.split('@', 1)[1][:19]}")
            else:
                print(f"sync-image-pins: {rel}: {name_tag} has no literal copy to rewrite; left for a person")
        if "".join(lines) != old:
            with open(path, "w", encoding="utf-8", newline="") as f:
                f.write("".join(lines))
    sys.exit(0)

bad = list(dict.fromkeys(bad))  # several scanners can read one ref on one line
if bad:
    print("\n".join(bad))
    print("check-image-pins: pin each external image as name:tag@sha256:<digest>.", file=sys.stderr)
    sys.exit(1)
print("check-image-pins: ok")
PY
)"
if [ "$list" = 1 ]; then exec python3 -I -c "$py" "$root" 2; fi
if [ "$fix" = 1 ]; then python3 -I -c "$py" "$root" 1 || exit; fi
exec python3 -I -c "$py" "$root" 0
