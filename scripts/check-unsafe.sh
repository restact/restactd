#!/usr/bin/env bash
# Guard (ADR-0119 D7, amending ADR-0022): the workspace's TWO `unsafe` sites live in the
# `restact-cwasm` crate (host/cwasm), each behind its own `#[allow(unsafe_code)]`: the compiled-component
# loader and the inherited-descriptor step (restactd#1638).
#   - host/cwasm carries exactly two `allow(unsafe_code)` (a third needs another visible
#     allow and a review, so any other count fails);
#   - each `unsafe` is directly preceded by its own `SAFETY:` comment;
#   - the compiler finds one of each in src/lib.rs and one in src/inherited_fds.rs, and none anywhere else;
#   - host/src has none, and no `unsafe` block/fn/impl in non-comment code;
#   - host/Cargo.toml still inherits the workspace lints (so `unsafe_code = "forbid"` holds there)
#     and does not override unsafe_code;
#   - host/cwasm sets `unsafe_code = "deny"` (not allow, not forbid-less) in its own [lints].
# Run via `make check-unsafe`; CI's lint-test job and `make ci` run it. Exits non-zero on drift.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
fail=0
err() { echo "check-unsafe: $*" >&2; fail=1; }

CW="${CHECK_UNSAFE_CWASM_DIR:-host/cwasm}"
if [ ! -f "$CW/Cargo.toml" ] || [ ! -d "$CW/src" ]; then
  err "$CW is not the restact-cwasm crate (Cargo.toml and src/ missing, ADR-0119 D7)"
else
  # Every .rs file under the crate directory (not just src/, so a #[path] module is covered):
  # exactly two allow/expect(unsafe_code) attributes (multiline, combined lists included) and
  # exactly two `unsafe` tokens in code (comments, strings and char literals stripped); the
  # manifest's own [lints.rust] table, read table by table, must say unsafe_code = "deny".
  python3 - "$CW" <<'PY' || fail=1
import re, sys, pathlib
try:
    import tomllib
except ImportError:
    print("check-unsafe: python3 tomllib (3.11+) is required", file=sys.stderr); sys.exit(1)
root = pathlib.Path(sys.argv[1])
bad = []

literals = []

def strip(src):
    """Blank out comments, string/char/raw-string literals (keeping newlines)."""
    out, i, n = [], 0, len(src)
    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i); j = n if j < 0 else j
            out.append(" " * (j - i)); i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j): depth += 1; j += 2
                elif src.startswith("*/", j): depth -= 1; j += 2
                else: j += 1
            out.append(re.sub(r"[^\n]", " ", src[i:j])); i = j
        elif re.match(r'c"|cr#*"', src[i:i+8]) and (i == 0 or not (src[i-1].isalnum() or src[i-1] == "_")):
            # C string literals: the crate uses none, and a lexer that mis-sizes one can be
            # desynchronised to hide code, so any occurrence fails the guard outright.
            literals.append(i)
            out.append(c); i += 1
        elif (m := re.match(r'b?r(#*)"', src[i:])) and (i == 0 or not (src[i-1].isalnum() or src[i-1] == "_")):
            end = '"' + m.group(1)
            j = src.find(end, i + m.end()); j = n if j < 0 else j + len(end)
            out.append(re.sub(r"[^\n]", " ", src[i:j])); i = j
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            j = min(j + 1, n)
            out.append(re.sub(r"[^\n]", " ", src[i:j])); i = j
        elif c == "'" and (m := re.match(r"'(\\.[^']*|[^\\'])'", src[i:])):
            out.append(" " * m.end()); i += m.end()
        else:
            out.append(c); i += 1
    return "".join(out)

allows = unsafes = 0
lits = paths = 0

def lacks_safety(raw, code, m):
    """True when the `unsafe` at m has no SAFETY: in the contiguous // comment block right above its line."""
    lines = raw.split("\n")
    ln = code.count("\n", 0, m.start())
    i = ln - 1
    while i >= 0 and lines[i].lstrip().startswith("//"):
        if "SAFETY:" in lines[i]: return False
        i -= 1
    return True
for f in sorted(root.rglob("*.rs")):
    if f.relative_to(root).parts[0] == "target":  # the crate's own build directory, not a module named target
        continue
    raw = f.read_text()
    code = strip(raw)
    allows += len(re.findall(r"\bunsafe_code\b", code))
    paths += len(re.findall(r"#\s*!?\s*\[\s*path\b|\binclude(?:_str|_bytes)?\s*!", code))
    lits += len(literals); literals.clear()
    for m in re.finditer(r"\bunsafe\b", code):
        unsafes += 1
        if lacks_safety(raw, code, m):
            bad.append(f"{f.relative_to(root)}:{code.count(chr(10), 0, m.start()) + 1}: `unsafe` without a SAFETY: comment directly above it")
if allows != 2: bad.append(f"{allows} `unsafe_code` tokens under {root}; exactly two (the allows) are permitted")
if paths: bad.append("#[path] or include! in the crate: code outside the guarded tree could be compiled in")
if lits: bad.append("a C string literal in the crate; the guard lexer cannot size them safely")
if unsafes != 2: bad.append(f"{unsafes} `unsafe` tokens in code under {root}; exactly two are permitted")
man = tomllib.loads((root / "Cargo.toml").read_text())
if man.get("lints", {}).get("rust", {}).get("unsafe_code") != "deny":
    bad.append('Cargo.toml must set [lints.rust] unsafe_code = "deny"')
# Keys that move compiled code out of the crate's src/ tree.
if "path" in man.get("lib", {}): bad.append("[lib] path is not allowed")
if "build" in man.get("package", {}): bad.append("package.build is not allowed")
if (root / "build.rs").exists(): bad.append("build.rs is not allowed (cargo runs it without a package.build key)")
def has_build_deps(t):
    return any(k in t for k in ("build-dependencies", "build_dependencies"))
if has_build_deps(man) or any(has_build_deps(t) for t in man.get("target", {}).values()):
    bad.append("build-dependencies are not allowed")
for kind in ("bin", "test", "example", "bench"):
    for t in man.get(kind, []):
        if "path" in t: bad.append(f"[[{kind}]] path is not allowed")
for b in bad: print("check-unsafe: " + b, file=sys.stderr)
sys.exit(1 if bad else 0)
PY
  # The compiler counts what the lexer only approximates: compile the lib with unsafe_code FORBIDDEN and
  # require, in each of the two reviewed files (src/lib.rs, src/inherited_fds.rs), exactly one E0453 (the
  # allow) and one unsafe_code diagnostic (the block) and none anywhere else. `--profile check` shares the
  # dependency metadata `make clippy` builds, so wasmtime is not compiled again; CHECK_UNSAFE_TARGET_DIR
  # overrides the target dir.
  if [ "$fail" = 0 ]; then
    export CARGO_TARGET_DIR="${CHECK_UNSAFE_TARGET_DIR:-${CARGO_TARGET_DIR:-$ROOT/target}}"
    manifest="$(cd "$CW" && pwd)/Cargo.toml"
    wsdir="$(dirname "$(cd "$CW" && cargo locate-project --workspace --message-format plain 2>/dev/null)")"
    jsonlog="$(mktemp "${TMPDIR:-/tmp}/check-unsafe.XXXXXX")"; errlog="$(mktemp "${TMPDIR:-/tmp}/check-unsafe.XXXXXX")"
    # Offline mode is not used: a cold registry (CI's first run after a Cargo.toml change) must fetch. The
    # compile is expected to exit non-zero (each allow becomes E0453), so the exit code is
    # ignored and the JSON is what proves cargo reached the crate (restact#403).
    (cd "$wsdir" && cargo rustc --profile check --manifest-path "$manifest" --lib \
       --message-format=json -- -F unsafe_code >"$jsonlog" 2>"$errlog") || true
    python3 -I - "$jsonlog" "$wsdir" "$(cd "$CW" && pwd)/src" "$errlog" "$manifest" "$CW" <<'PY' || fail=1
import json, sys, pathlib
log, ws, srcdir = sys.argv[1], pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3]).resolve()
WANT = ("lib.rs", "inherited_fds.rs")
counts = {f: {"E0453": 0, "unsafe_code": 0} for f in WANT}
other = []  # (code, file) of a diagnostic in a file that is not one of the two reviewed sites
elsewhere = []
compiled = False  # cargo reached the checked crate (a message or artifact for its manifest)
errors = []       # rustc errors, which cargo prints as JSON on stdout, not stderr
manifest = pathlib.Path(sys.argv[5]).resolve()
for line in open(log):
    try: m = json.loads(line)
    except ValueError: continue
    mp = m.get("manifest_path")
    if mp and pathlib.Path(mp).resolve() == manifest: compiled = True
    if m.get("reason") != "compiler-message": continue
    msg = m["message"]
    if msg.get("level") == "error" and msg.get("rendered"): errors.append(msg["rendered"])
    code = (msg.get("code") or {}).get("code")
    prim = [sp for sp in msg["spans"] if sp.get("is_primary")]
    if code not in ("E0453", "unsafe_code"): continue
    if not prim or any(srcdir not in (ws / sp["file_name"]).resolve().parents for sp in prim):
        elsewhere.append(code); continue
    rel = str((ws / prim[0]["file_name"]).resolve().relative_to(srcdir))
    if rel in counts: counts[rel][code] += 1
    else: other.append(f"{code} in src/{rel}")
if not compiled:
    print("check-unsafe: cargo did not compile " + sys.argv[6] + " (a fetch or dependency failure?); cargo said:", file=sys.stderr)
    for r in errors[:3]:
        for l in r.splitlines()[:20]: print("    " + l, file=sys.stderr)
    lines = open(sys.argv[4], errors="replace").read().splitlines()
    for l in lines[-20:]: print("    " + l, file=sys.stderr)
    sys.exit(1)
bad = []
for rel, c in counts.items():
    for code, n in c.items():
        if n != 1: bad.append(f"the compiler reports {n} {code} diagnostics in src/{rel}; exactly one is permitted")
if other: bad.append("diagnostics in a file that is not a reviewed site: " + ", ".join(other))
if elsewhere: bad.append(f"{len(elsewhere)} unsafe_code diagnostics outside src/ ({', '.join(elsewhere)})")
for b in bad: print("check-unsafe: " + b, file=sys.stderr)
sys.exit(1 if bad else 0)
PY
    rm -f "$jsonlog" "$errlog"
  fi
fi

# The wasm-runner's two allows and its one `deserialize` (ADR-0162); lexical, src/ only.
WR="${CHECK_UNSAFE_WASM_RUNNER_DIR:-examples/wasm-runner}"
if [ ! -f "$WR/Cargo.toml" ] || [ ! -d "$WR/src" ]; then
  err "$WR is not the wasm-runner crate (Cargo.toml and src/ missing, ADR-0162)"
else
  python3 -I - "$WR" <<'PY' || fail=1
import re, sys, pathlib
try:
    import tomllib
except ImportError:
    print("check-unsafe: python3 tomllib (3.11+) is required", file=sys.stderr); sys.exit(1)
root = pathlib.Path(sys.argv[1])
bad = []
literals = []

def strip(src):
    """Blank out comments, string/char/raw-string literals (keeping newlines)."""
    out, i, n = [], 0, len(src)
    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i); j = n if j < 0 else j
            out.append(" " * (j - i)); i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j): depth += 1; j += 2
                elif src.startswith("*/", j): depth -= 1; j += 2
                else: j += 1
            out.append(re.sub(r"[^\n]", " ", src[i:j])); i = j
        elif re.match(r'c"|cr#*"', src[i:i+8]) and (i == 0 or not (src[i-1].isalnum() or src[i-1] == "_")):
            literals.append(i)
            out.append(c); i += 1
        elif (m := re.match(r'b?r(#*)"', src[i:])) and (i == 0 or not (src[i-1].isalnum() or src[i-1] == "_")):
            end = '"' + m.group(1)
            j = src.find(end, i + m.end()); j = n if j < 0 else j + len(end)
            out.append(re.sub(r"[^\n]", " ", src[i:j])); i = j
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            j = min(j + 1, n)
            out.append(re.sub(r"[^\n]", " ", src[i:j])); i = j
        elif c == "'" and (m := re.match(r"'(\\.[^']*|[^\\'])'", src[i:])):
            out.append(" " * m.end()); i += m.end()
        else:
            out.append(c); i += 1
    return "".join(out)

# file name -> (unsafe_code tokens, `unsafe` tokens, `deserialize` tokens)
want = {"artifact.rs": (1, 1, 1), "platform.rs": (1, None, 0)}
# The one #[path] allowed: restactd's compiled-unit count, shared so the runner refuses what restactd refuses.
# It is matched at its offset in the stripped code, so a copy in a comment cannot vouch for another #[path].
SHARED_ATTR = '#[path = "../../../host/src/wasm_exec/component_count.rs"]'
PATH_RE = r"#\s*!?\s*\[\s*path\b|\binclude\s*!"
shared_used = False
seen = {}
lits = 0
for f in sorted((root / "src").rglob("*.rs")):
    raw = f.read_text()
    code = strip(raw)
    lits += len(literals); literals.clear()
    rel = str(f.relative_to(root / "src"))
    n_allow = len(re.findall(r"\bunsafe_code\b", code))
    n_unsafe = len(re.findall(r"\bunsafe\b", code))
    n_deser = len(re.findall(r"\bdeserialize\b", code))
    seen[rel] = (n_allow, n_unsafe, n_deser, "SAFETY:" in raw)
    if re.search(r"\bdeserialize_\w+", code):
        bad.append(f"{rel}: deserialize_file, deserialize_raw and the other deserialize_* loaders are not allowed")
    for m in re.finditer(PATH_RE, code):
        if rel == "lib.rs" and not shared_used and raw.startswith(SHARED_ATTR, m.start()):
            shared_used = True
        else:
            bad.append(f"{rel}: #[path] or include! could compile in code outside the guarded tree")
    if rel not in want:
        if n_allow or n_unsafe or n_deser:
            bad.append(f"{rel}: unsafe_code, `unsafe` or `deserialize` outside artifact.rs and platform.rs "
                       f"({n_allow} allows, {n_unsafe} unsafe, {n_deser} deserialize)")
# The shared file compiles into this crate, so it is held to the rules of a file with no allow.
if shared_used:
    sf = root / "src" / SHARED_ATTR.split('"')[1]
    if not sf.is_file():
        bad.append(f"the shared #[path] file {sf} is missing")
    else:
        code = strip(sf.read_text()); lits += len(literals); literals.clear()
        if re.search(r"\bunsafe_code\b|\bunsafe\b|\bdeserialize\w*", code) or re.search(PATH_RE, code):
            bad.append(f"{sf}: the shared file may hold no unsafe_code, `unsafe`, deserialize, #[path] or include!")
if lits: bad.append("a C string literal in the crate; the guard lexer cannot size them safely")
for rel, (a, u, d) in want.items():
    if rel not in seen:
        bad.append(f"src/{rel} is missing"); continue
    n_allow, n_unsafe, n_deser, safety = seen[rel]
    if n_allow != a: bad.append(f"{rel}: {n_allow} `unsafe_code` tokens; exactly {a} (the allow) is permitted")
    if u is not None and n_unsafe != u: bad.append(f"{rel}: {n_unsafe} `unsafe` tokens in code; exactly {u} is permitted")
    if n_deser != d: bad.append(f"{rel}: {n_deser} `deserialize` calls; exactly {d} is permitted")
    if not safety: bad.append(f"{rel}: no SAFETY: comment")
total = sum(v[0] for v in seen.values())
if total != 2: bad.append(f"{total} `unsafe_code` tokens under {root}/src; exactly two are permitted")
man = tomllib.loads((root / "Cargo.toml").read_text())
if man.get("lints", {}).get("rust", {}).get("unsafe_code") != "deny":
    bad.append('Cargo.toml must set [lints.rust] unsafe_code = "deny"')
if "path" in man.get("lib", {}): bad.append("[lib] path is not allowed")
if "build" in man.get("package", {}): bad.append("package.build is not allowed")
if (root / "build.rs").exists(): bad.append("build.rs is not allowed (cargo runs it without a package.build key)")
for b in bad: print("check-unsafe: wasm-runner: " + b, file=sys.stderr)
sys.exit(1 if bad else 0)
PY
fi

if grep -rEn 'allow\(\s*unsafe_code\s*\)' host/src >/dev/null 2>&1; then
  err "host/src contains allow(unsafe_code): $(grep -rEln 'allow\(\s*unsafe_code\s*\)' host/src | tr '\n' ' ')"
fi
if grep -rEn --exclude='*_tests.rs' '(^|[^a-z_"])unsafe[[:space:]]*(\{|fn |impl )' host/src | grep -Ev ':[0-9]+:[[:space:]]*//' >/dev/null 2>&1; then
  err "host/src contains an unsafe block/fn/impl"
fi

awk '/^\[lints\]/{f=1;next} /^\[/{f=0} f && /workspace[[:space:]]*=[[:space:]]*true/{ok=1} END{exit !ok}' host/Cargo.toml \
  || err "host/Cargo.toml must keep [lints] workspace = true"
grep -v '^[[:space:]]*#' host/Cargo.toml | grep -q 'unsafe_code' && err "host/Cargo.toml must not mention unsafe_code (it inherits forbid)"

[ "$fail" = 0 ] && echo "check-unsafe: ok"
exit "$fail"
