#!/usr/bin/env bash
# Guard: every external container image reference is `name:tag@sha256:<64 hex>` (tag for the
# reader, digest for immutability; Dependabot's docker ecosystem bumps both).
#
# Scans, under ROOT:
#   Dockerfile*, *.Dockerfile: a `# syntax=` frontend line; FROM; the image of `COPY|ADD --from=` and
#     `RUN --mount ...from=` (also behind ONBUILD) unless it names a stage or index. ARG expansion follows
#     BuildKit: an ARG a FROM uses is the LAST global declaration's default (quotes removed; a default may use
#     earlier ARGs; a valueless re-declaration keeps the value); an undeclared ARG, or one with no default, is
#     empty (so `rust:${B}` is checked as `rust:`). BuildKit's automatic ARGs (BUILDPLATFORM, TARGETARCH, ...)
#     are set (or empty, for a VARIANT) to a value the guard cannot know, so a ref that uses one in any form is
#     unresolved, as is one that a global `ARG` of the same name overrides. `${X:-w}`,
#     `${X-w}`, `${X:+w}` and `${X+w}` resolve as the shell does: a set (and, with the colon, non-empty) X wins
#     over the default. BuildKit refuses `${X:=w}`, `${X=w}` and any variable in `--from` / `from=`; the guard
#     still checks the resolved value of those.
#     In a Dockerfile a ref that is empty or still holds `$` after expansion (`${X#p}`) is a finding.
#   docker-compose*.yml, compose*.yml, .github/workflows/*.y(a)ml, composite action.y(a)ml files (any depth): the
#     PARSED YAML (not lines), so a value on the next line, an anchor and a quoted key are read correctly:
#     `image:` and `container:` (a scalar, or each item of a list) and `uses: docker://`. A file that does not
#     parse is an error.
#   workflows, composite actions (any depth, and every local `uses: ./x` target), scripts/**/*.sh,
#     plugins/**/*.sh and any Makefile: the image argument of `docker [global options] [container|image]
#     run|create|pull` (value-taking options skipped), `*_IMAGE ?=`/`:=`/`=` assignments, and the BuildKit
#     image of a `--driver-opt image=` / `driver-opts: image=`, and any other `name[:tag]@sha256:<digest>` token.
#     An `image:`/`container:` line that no parsed key accounts for (a compose file written by a `run:` heredoc)
#     is checked by its text.
#   docs/**/*.md: `name:tag@sha256:<digest>` tokens only, outside URLs.
#   A folded (`>-`) or quoted `run:` is also scanned as YAML parses it, so its lines join as the shell sees them.
# Outside a Dockerfile a `${VAR:-default}` / `${VAR:=default}` ref (nested too) is checked by its default.
# One name:tag must carry one digest everywhere; `docker.io/library/x:t` and `library/x:t` are `x:t`.
# Tracking (restact#1077): when ROOT has .github/dependabot.yml, every ref must equal, tag AND digest, a
# ref Dependabot bumps: a literal FROM in a Dockerfile in a `docker` entry's directory, or a literal
# `image:` in a compose file in a `docker-compose` entry's directory (not an ARG default, `COPY --from=`
# or `# syntax=`, which Dependabot leaves alone). An image pinned only where Dependabot cannot look (a script, the
# Makefile, a workflow) gets a FROM line in scripts/ci/image-pins/Dockerfile, the never-built tracker, so a
# Dependabot bump of the tracker fails every copy left on the old tag or digest until it is updated.
# The tracker is not under .github/: GitHub refuses a Dependabot docker or docker-compose PR that writes there, so
# an entry whose directory (literal or glob) lies under /.github is a violation too.
# Needs PyYAML (scripts/ci/requirements.txt), found in the user site too (`python3 -E -P`, Python 3.11+).
# Exempt: `scratch`, a stage name or index, a ref still containing `$` outside a Dockerfile, a line
# carrying `# image-pin: local` (an image built earlier in the same job; a `\` continuation is one line),
# and scripts/ci/test-image-pins.sh (the self-test's own probes). Anything else it cannot resolve is a finding.
# Accepted residuals (deliberate obfuscation a line scanner cannot see): `echo "docker pull x:1" | sh`, ANSI-C
# quoting (`$'...'`), and `d=docker; $d pull x:1`, `${DOCKER:-docker} run x:1` and `"docker" run x:1`.
# Also accepted: a scalar variable before the image (`$FLAGS`, `$(FLAGS)`, `${{ matrix.f }}`) is exempt like the image
# itself; a line that starts with a `*_IMAGE` assignment is checked only as that assignment, so its `docker` words
# are not scanned (`TEST_IMAGE="$1" docker pull x:1`, `RUST_IMAGE="$(docker pull -q rust:1)"`), and only a bare
# `NAME=`/`?=`/`:=` assignment is checked (`export`, `local`, `readonly` and `declare` are not); a redirection
# between `docker` and its subcommand (`docker 2>/dev/null pull x:1`); an attached empty quote on a value option
# (`-e"` then a newline); a comment ending in `\` folds the next line (right for make, not for sh). Refused though
# pinned (fails closed): `--env-file <(env) img@digest`, and `-v ${{ github.workspace }}:/w` before the image (use
# an `env:` variable).
# Usage: check-image-pins.sh [--fix | --list] [ROOT] (any order). Exit 1 with `file:line: <ref>` per violation; exit 2 on an
# unknown option.
# --list prints every unique pinned ref the scan sees as `name:tag@sha256:<digest> file:line` (the first place it occurs,
# in path order) and runs no rule; check-image-pins-resolve.sh asks each ref's registry whether it is still served. A
# file that cannot be parsed is named on stderr with exit 1, the other files' refs still printed.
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
python3 -E -P -c pass 2>/dev/null || { echo "check-image-pins: Python 3.11 or newer is required (python3 -P)" >&2; exit 2; }
# A function, not `$(cat <<'PY')`: bash 3.2 misreads quotes in a heredoc inside `$(...)`.
scan_tree() { # mode: 0 check, 1 --fix, 2 --list
  python3 -E -P - "$root" "$1" <<'PY'
import os, re, shlex, sys
try:
    import yaml
except ImportError:
    print("check-image-pins: PyYAML is required (see the header of scripts/ci/requirements.txt for the install commands)", file=sys.stderr)
    sys.exit(2)

root = sys.argv[1]
FIX = sys.argv[2] == "1"
LIST = sys.argv[2] == "2"
refs = []  # (rel, line, name:tag@digest) of every pinned ref
sources = []  # (rel, text) of every Dockerfile and compose file, for the tracking rule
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
            "--network-alias", "--net-alias", "--dns-opt", "--oom-score-adj", "--pids-limit", "--runtime", "--stop-timeout",
            "--storage-opt", "--sysctl", "--umask", "--userns", "--uts", "--volume-driver", "--volumes-from",
            "--kernel-memory", "--cpu-count", "--cpu-percent", "--io-maxbandwidth", "--io-maxiops"}
GLOBAL_OPTS = {"--config", "-c", "--context", "-H", "--host", "-l", "--log-level", "--tlscacert", "--tlscert", "--tlskey"}
# BuildKit sets these in every Dockerfile's global scope; an ARG of the same name cannot override them.
AUTO_ARGS = ("BUILDPLATFORM", "BUILDOS", "BUILDARCH", "BUILDVARIANT", "TARGETPLATFORM", "TARGETOS", "TARGETARCH", "TARGETVARIANT")
bad = []
unparsed = []  # the findings that mean refs may be missing from `refs`
digests = {}  # name:tag -> {digest: first "file:line"}
DEFAULT = re.compile(r"\$\{[A-Za-z_][A-Za-z0-9_]*:?[-=]([^{}]*)\}")
DOCKER_HUB = re.compile(r"^(?:(?:index\.|registry-1\.)?docker\.io/)?(?:library/)?")

def unread(msg):
    """A file whose refs cannot all be read: a finding, and --list fails on it."""
    bad.append(msg)
    unparsed.append(msg)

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
        bad.append(f"{rel}:{n}: {ref + ' (unresolved variable)' if ref else '<empty image reference>'}")
        return
    if not ref or "$" in ref:
        return
    if not PIN.match(ref):
        bad.append(f"{rel}:{n}: {ref}")
        return
    nametag, dg = ref.split("@", 1)
    nametag = DOCKER_HUB.sub("", nametag)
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

ARG_TOK = re.compile(r"\s*([A-Za-z_][A-Za-z0-9_]*)(?:=(\"[^\"]*\"|'[^']*'|\S*))?(?=\s|$)")
NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
BRACED = re.compile(r"([A-Za-z_][A-Za-z0-9_]*)(?:(:?[-=+])(.*))?$", re.S)

def unquote(v):
    if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'":
        return v[1:-1]
    return v

def expand(ref, args, n):
    """Expand $NAME, ${NAME} and ${NAME[:]-w} / ${NAME[:]=w} / ${NAME[:]+w} from args like BuildKit.
    args: name -> (line, value or None); None is a declaration with no default (unset). An unset name is empty.
    Any other `$` form is left in place. Returns (ref, line of the last substituted declaration)."""
    out, i = [], 0
    while i < len(ref):
        c = ref[i]
        if c != "$" or i + 1 >= len(ref):
            out.append(c); i += 1; continue
        if ref[i + 1] == "{":
            depth, j = 1, i + 2
            while j < len(ref) and depth:
                depth += (ref[j] == "{") - (ref[j] == "}")
                j += 1
            if depth:  # unbalanced: leave it, strict reports the `$`
                out.append(ref[i:]); break
            m = BRACED.match(ref[i + 2:j - 1])
            if not m:
                out.append(ref[i:j]); i = j; continue
            name, op, word = m.groups()
            decl = args.get(name)
            val = decl[1] if decl else None
            if decl and decl[0]:
                n = decl[0]
            if name in AUTO_ARGS and val == "$" + name:  # still BuildKit's own value: unknown (empty for a VARIANT on amd64)
                out.append(val); i = j; continue
            colon = bool(op) and op.startswith(":")
            have = val is not None and (val != "" or not colon)
            if op is None:
                out.append(val or "")
            elif op[-1] == "+":
                if have:
                    w, n = expand(word, args, n); out.append(w)
            elif have:
                out.append(val)
            else:
                w, n = expand(word, args, n); out.append(w)
            i = j
            continue
        m = NAME.match(ref, i + 1)
        if not m:
            out.append(c); i += 1; continue
        decl = args.get(m.group(0))
        if decl and decl[0]:
            n = decl[0]
        out.append((decl[1] if decl else None) or "")
        i = m.end()
    return "".join(out), n

def dockerfile(rel, text):
    stages, gargs, sargs, seen_from = set(), {a: (0, "$" + a) for a in AUTO_ARGS}, {}, False  # automatic ARGs: set, value unknown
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
            scope = sargs if seen_from else gargs
            while True:
                t = ARG_TOK.match(rest, pos)
                if not t:
                    break
                name = t.group(1)
                pos = t.end()
                if name in AUTO_ARGS and not seen_from:
                    continue  # the guard does not model an override of an automatic ARG (BuildKit honours it); it stays unresolved
                if t.group(2) is not None:
                    val = (n, expand(unquote(t.group(2)), scope, n)[0])
                elif name in scope:
                    val = scope[name]  # a valueless re-declaration keeps the value
                elif seen_from and name in gargs:
                    val = gargs[name]  # a stage re-declaration inherits the global default
                else:
                    val = (0, None)
                scope[name] = val
            continue
        om = re.match(r"\s*(?:ONBUILD\s+)?(?:COPY|ADD|RUN)\b", line, re.I)
        if om:
            for fm in re.finditer(r"(?:--from=|\bfrom=)([^\s,]+)", line):
                src, sn = expand(fm.group(1), {**gargs, **sargs}, n)
                if src.lower() not in stages and not src.isdigit():
                    check(rel, sn, src, True)
            continue
        m = re.match(r"\s*FROM\s+(.*)$", line, re.I)
        if not m:
            continue
        seen_from = True
        sargs = {}  # stage ARGs are per stage
        toks = [t for t in m.group(1).split() if not t.startswith("--")]
        if not toks:
            continue
        ref, rn = expand(toks[0], gargs, n)
        if ref.lower() not in stages:
            check(rel, rn, ref, True)
        if len(toks) >= 3 and toks[1].upper() == "AS":
            stages.add(toks[2].lower())

IMG_LINE = re.compile(r"\s*(?:-\s*)?(?:image|container):\s*[\"']?(\$\{[^}]*\}|[^\s{#\"'][^\s,}#\"']*)")
IMG_FLOW = re.compile(r"[{,]\s*image:\s*([^\s,}]+)")
local_uses = []  # `uses: ./path` values seen in the YAML files, followed after the walk

def compose(rel, text):
    lines = text.splitlines()
    try:
        docs = list(yaml.compose_all(text))
    except yaml.YAMLError as e:
        mk = getattr(e, "problem_mark", None)
        unread(f"{rel}:{mk.line + 1 if mk else 0}: unparseable YAML, cannot verify image refs")
        return
    accounted, unverified, seen = set(), set(), set()
    folded = compose_folded[rel] = []
    def marked(*nodes):
        return any(MARK in lines[x.start_mark.line] for x in nodes if x.start_mark.line < len(lines))
    def walk(node):
        if id(node) in seen:
            return
        seen.add(id(node))
        if isinstance(node, yaml.MappingNode):
            for k, v in node.value:
                if isinstance(k, yaml.ScalarNode):
                    if k.value in ("image", "container"):
                        items = v.value if isinstance(v, yaml.SequenceNode) else []  # a list: a matrix axis
                        for x in items:
                            if isinstance(x, yaml.ScalarNode) and not marked(x):
                                check(rel, x.start_mark.line + 1, x.value)
                        at = (k.start_mark.line + 1, v.start_mark.line + 1)
                        accounted.update(at)
                        # A flow mapping, or a flow list holding anything but scalars, is not all checked here: the
                        # line scan below reads its lines, whatever else is on them.
                        if isinstance(v, yaml.CollectionNode) and v.flow_style and (isinstance(v, yaml.MappingNode)
                                or not all(isinstance(x, yaml.ScalarNode) for x in items)):
                            unverified.update(at)
                    if k.value == "uses" and isinstance(v, yaml.ScalarNode) and v.value.startswith("./"):
                        local_uses.append(v.value)
                    if isinstance(v, yaml.ScalarNode) and not marked(k, v):
                        if k.value in ("image", "container") or (k.value == "uses" and v.value.startswith("docker://")):
                            check(rel, v.start_mark.line + 1, v.value)
                    if k.value == "run" and isinstance(v, yaml.ScalarNode) and v.style != "|" \
                            and (v.end_mark.line > v.start_mark.line or v.style in ("'", '"')) \
                            and not any(MARK in lines[j] for j in range(v.start_mark.line, min(v.end_mark.line + 1, len(lines)))):
                        folded.append((v.value, v.start_mark.line))  # YAML folds or unquotes it before the shell sees it
                walk(v)
        elif isinstance(node, yaml.SequenceNode):
            for v in node.value:
                walk(v)
    for d in docs:
        walk(d)
    # Reverse pass: an `image:` / `container:` line no parsed key accounts for (a compose file a `run:` block
    # writes) is checked by its text.
    for n, line in enumerate(lines, 1):
        if n in accounted - unverified or MARK in line or line.lstrip().startswith("#"):
            continue
        m = IMG_LINE.match(line)
        if m:
            check(rel, n, m.group(1))
        for m in IMG_FLOW.finditer(line):
            check(rel, n, m.group(1))

compose_folded = {}  # rel -> [(parsed run: value, start line)] of YAML-folded or quoted run: scalars
CONTROL = {";", "&&", "||", "|", "&", ";;", "|&", ")"}

def is_redir(t):
    return t is not None and set(t) <= set("<>&|") and ("<" in t or ">" in t)
# A `docker` word inside a string that echo or printf opened and has not closed (no $( or backtick yet) is prose.
ECHOED = re.compile(r"(?:^|[\s;&|{(])(?:echo|printf)(?:\s+-[A-Za-z]+)*\s+(?:\"[^\"$`]*|'[^']*)$")

def shell_tokens(tail):
    """Words of the rest of a command line: a quoted argument with spaces is one word; control operators and
    redirections are words. A quote the tail leaves open is closed by appending `"` or `'` (it is the enclosing
    quote of `sh -c "..."`, or an apostrophe in a comment) and a None word marks the end; None for the whole
    result means nothing tokenizes."""
    tail = tail.replace("$(", " $(")
    for close in ("", '"', "'"):
        try:
            lex = shlex.shlex(tail + close, posix=True, punctuation_chars=";&|<>")
            lex.whitespace_split = True
            lex.commenters = ""
            return list(lex) + ([None] if close else [])
        except ValueError:
            continue
    return None

# A word that expands to a list of words (options), never to the one image: "$@", "${a[@]}", ${X:+--flag v}.
LISTISH = re.compile(r"\$(?:[@*]|\{[@*]|\{[A-Za-z_]\w*\[[@*]\]|\{[A-Za-z_]\w*:?\+-)")
SHORT_VAL = {"-a", "-c", "-e", "-h", "-l", "-m", "-p", "-u", "-v", "-w"}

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

def shellish(rel, text, offset=0):
    for n, line in logical_lines(text):
        n += offset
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
        for m in re.finditer(r"(?<!\w)(?<!\w-)docker\s+", line):  # every invocation on the line, not only the first
            # Prose inside a string that echo or printf opened is not a command.
            if ECHOED.search(line[:m.start()]):
                continue
            toks = shell_tokens(line[m.end():])
            if toks is None:
                bad.append(f"{rel}:{n}: <docker arguments that do not tokenize>"); continue
            i = 0
            while i < len(toks) and toks[i] is not None and toks[i].startswith("-"):  # docker's global options
                i += 2 if toks[i] in GLOBAL_OPTS else 1
            if i < len(toks) and toks[i] in ("container", "image"):
                i += 1
            if i >= len(toks) or toks[i] not in ("run", "create", "pull"):
                continue
            verb, opts = toks[i], ARG_OPTS - {"-a"} if toks[i] == "pull" else ARG_OPTS
            i += 1
            while i < len(toks):
                t = toks[i]
                if t is None:  # a quote stays open past the end of the line and no image came before it
                    bad.append(f"{rel}:{n}: <docker arguments continue past the end of the line>"); break
                if t in CONTROL:
                    break
                if is_redir(t):  # a redirection and its target can sit anywhere in a simple command
                    i += 2; continue
                if t.isdigit() and i + 1 < len(toks) and is_redir(toks[i + 1]):  # 2>/dev/null
                    i += 3; continue
                if LISTISH.match(t):  # skip it (and the rest of a ${...} the lexer split at a space)
                    depth = t.count("{") - t.count("}")
                    i += 1
                    while depth > 0 and i < len(toks) and toks[i] is not None:
                        depth += toks[i].count("{") - toks[i].count("}"); i += 1
                    continue
                if re.fullmatch(r"-[A-Za-z]{2,}", t):  # a pflag cluster: the first value-taking letter takes the rest or the next word
                    k = next((k for k, ch in enumerate(t[1:]) if "-" + ch in SHORT_VAL and "-" + ch in opts), None)
                    i += 2 if k == len(t) - 2 else 1; continue
                if t.startswith("-"):
                    i += 2 if (t in opts) else 1; continue
                check(rel, n, t.rstrip(")`;\"'"))
                break

SELFTEST = os.path.join("scripts", "ci", "test-image-pins.sh")
scanned = set()
ACTION_RE = re.compile(r"\.github/actions/(?:[^/]+/)+action\.ya?ml$")

def scan(rel, text):
    f = os.path.basename(rel)
    if f.startswith("Dockerfile") or f.endswith(".Dockerfile"):
        dockerfile(rel, text); sources.append((rel, text))
    elif re.fullmatch(r"(docker-)?compose[\w.-]*\.ya?ml", f):
        compose(rel, text); sources.append((rel, text))
    elif (rel.startswith(os.path.join(".github", "workflows") + os.sep) or ACTION_RE.match(rel)) \
            and f.endswith((".yml", ".yaml")):
        scanned.add(os.path.realpath(os.path.join(root, rel)))
        compose(rel, text)
        shellish(rel, text)
        for val, off in compose_folded.get(rel, []):
            shellish(rel, val, off)
    elif f == "Makefile":
        shellish(rel, text)
    elif f.endswith(".sh") and (rel.startswith("scripts" + os.sep) or rel.startswith("plugins" + os.sep)):
        shellish(rel, text)
    elif f.endswith(".md") and rel.startswith("docs" + os.sep):
        # Docs: only digest-pinned refs (an operator copies them); unpinned example commands are prose.
        for n, line in enumerate(text.splitlines(), 1):
            if MARK not in line:
                pinned_tokens(rel, n, line, prose=True)

def guarded(rel, text):
    try:
        scan(rel, text)
    except (RecursionError, MemoryError):
        unread(f"{rel}: refused (nesting or size beyond what the guard will parse)")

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
        guarded(rel, text)

# A local `uses: ./path` names an action outside the walked folders: scan its action file too (the actions
# pin guard refuses a target it cannot read; this one only needs the files that exist).
realroot = os.path.realpath(root)
queue = list(local_uses)
while queue:
    v = queue.pop(0)
    base = os.path.realpath(os.path.join(root, v))
    if base != realroot and not base.startswith(realroot + os.sep):
        continue
    for name in ("action.yml", "action.yaml"):
        cand = os.path.join(base, name)
        real = os.path.realpath(cand)
        if os.path.isfile(cand) and real not in scanned and real.startswith(realroot + os.sep):
            scanned.add(real)
            rel = os.path.relpath(cand, root)
            try:
                text = open(cand, encoding="utf-8").read()
            except (UnicodeDecodeError, OSError):
                continue
            before = len(local_uses)
            try:
                compose(rel, text); shellish(rel, text)
                for val, off in compose_folded.get(rel, []):
                    shellish(rel, val, off)
            except (RecursionError, MemoryError):
                unread(f"{rel}: refused (nesting or size beyond what the guard will parse)")
            queue.extend(local_uses[before:])

if LIST:
    first = {}
    for rel, n, ref in refs:
        if ref not in first or (rel, n) < first[ref]:
            first[ref] = (rel, n)
    for ref, (rel, n) in sorted(first.items()):
        print(f"{ref} {rel}:{n}")
    for msg in unparsed:
        print(msg, file=sys.stderr)
    sys.exit(1 if unparsed else 0)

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
}
if [ "$list" = 1 ]; then scan_tree 2; exit; fi
if [ "$fix" = 1 ]; then scan_tree 1 || exit; fi
scan_tree 0
