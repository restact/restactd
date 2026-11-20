#!/usr/bin/env bash
# QuickJS advisory watch (restact#207). RustSec covers Rust crates, not the QuickJS C source that
# rquickjs-sys vendors, so this compares the vendored quickjs-ng version with the upstream security
# advisories: exit 1 naming every advisory whose patched version is newer than the vendored one.
# A newer upstream release is a non-fatal note. Missing, empty or malformed input fails closed.
#
# Inputs (each overridable so the selftest needs neither the registry nor the network):
#   QUICKJS_WATCH_VENDORED    vendored version, e.g. 0.16.2 (default: read from the pinned rquickjs-sys)
#   QUICKJS_WATCH_RQUICKJS    pinned rquickjs crate version (default: examples/js-runner/Cargo.lock)
#   QUICKJS_WATCH_ADVISORIES  file with the advisories JSON (default: gh api .../security-advisories)
#   QUICKJS_WATCH_LATEST      version of the latest upstream release (default: gh api .../releases/latest)
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
die() { echo "quickjs-watch: $*" >&2; exit 2; }

vendored="${QUICKJS_WATCH_VENDORED:-}"
if [ -z "$vendored" ]; then
  lock="$root/examples/js-runner/Cargo.lock"
  [ -f "$lock" ] || die "cannot read $lock"
  sys="$(awk '/^name = "rquickjs-sys"$/ {getline; gsub(/version = |"/, ""); print; exit}' "$lock")"
  [ -n "$sys" ] || die "rquickjs-sys is not in $lock"
  find_hdr() { ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/rquickjs-sys-"$sys"/quickjs/quickjs.h 2>/dev/null | head -n1; }
  hdr="$(find_hdr)"
  if [ -z "$hdr" ]; then
    cargo fetch --locked --manifest-path "$root/examples/js-runner/Cargo.toml" >/dev/null 2>&1
    hdr="$(find_hdr)"
  fi
  [ -n "$hdr" ] || die "rquickjs-sys-$sys is not in the cargo registry"
  maj="$(awk '$2=="QJS_VERSION_MAJOR"{print $3}' "$hdr")"
  min="$(awk '$2=="QJS_VERSION_MINOR"{print $3}' "$hdr")"
  pat="$(awk '$2=="QJS_VERSION_PATCH"{print $3}' "$hdr")"
  [ -n "$maj" ] && [ -n "$min" ] && [ -n "$pat" ] || die "no QJS_VERSION_* in $hdr"
  vendored="$maj.$min.$pat"
fi

rq="${QUICKJS_WATCH_RQUICKJS:-}"
if [ -z "$rq" ]; then
  lock="$root/examples/js-runner/Cargo.lock"
  [ -f "$lock" ] || die "cannot read $lock"
  rq="$(awk '/^name = "rquickjs"$/ {getline; gsub(/version = |"/, ""); print; exit}' "$lock")"
  [ -n "$rq" ] || die "rquickjs is not in $lock"
fi

tmp="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-watch.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
adv="$tmp/advisories.json"
if [ -n "${QUICKJS_WATCH_ADVISORIES:-}" ]; then
  [ -f "$QUICKJS_WATCH_ADVISORIES" ] || die "advisories file $QUICKJS_WATCH_ADVISORIES not found"
  cp "$QUICKJS_WATCH_ADVISORIES" "$adv"
else
  gh api --paginate repos/quickjs-ng/quickjs/security-advisories > "$adv" || die "gh api security-advisories failed"
fi

latest="${QUICKJS_WATCH_LATEST:-}"
if [ -z "$latest" ]; then
  latest="$(gh api repos/quickjs-ng/quickjs/releases/latest --jq .tag_name 2>/dev/null)" || latest=""
fi

python3 -I - "$vendored" "$adv" "$latest" "$rq" <<'PY'
import json, re, sys
vendored, path, latest, rq = sys.argv[1:5]

def die(msg):
    print(f"quickjs-watch: {msg}", file=sys.stderr); sys.exit(2)

def ver(s):
    m = re.search(r'\d+(?:\.\d+)*', s or "")
    if not m:
        return None
    t = tuple(int(x) for x in m.group(0).split("."))
    return (t + (0, 0, 0))[:3] if len(t) < 3 else t

def fmt(t):
    return ".".join(map(str, t))

def in_range(rng, x):
    """True/False when the range parses, None when it is missing or not understood."""
    clauses = [c for c in re.split(r'[,\s]*,[,\s]*', (rng or "").strip()) if c]
    if not clauses:
        return None
    ok = True
    for c in clauses:
        m = re.fullmatch(r'(>=|<=|>|<|=)?\s*(\d+(?:\.\d+)*)', c.strip())
        if not m:
            return None
        b = ver(m.group(2))
        op = m.group(1) or "="
        ok &= {">=": x >= b, "<=": x <= b, ">": x > b, "<": x < b, "=": x == b}[op]
    return ok

def affected(row, x):
    """Is version x hit by this vulnerability row? Fails towards 'yes' when unsure."""
    patched = [ver(p) for p in re.split(r'[,;]', row.get("patched_versions") or "") if ver(p)]
    rng = in_range(row.get("vulnerable_version_range"), x)
    if rng is False:
        return False
    if not patched:
        return True  # nothing fixes it, and the range (if any) covers x
    # Pre-1.0 releases break on the minor, so a fix on x's own line decides; a backport on an
    # older line says nothing about x. With no fix on x's line, any newer fix means x is exposed.
    line = [p for p in patched if p[:2] == x[:2]]
    if line:
        return all(p > x for p in line)
    return max(patched) > x

v = ver(vendored)
if v is None:
    die(f"unparseable vendored version {vendored!r}")
pinned = {"quickjs-ng": [("quickjs-ng", v)]}
rqv = ver(rq)
if rqv is None:
    die(f"unparseable rquickjs version {rq!r}")
pinned.update({"rquickjs": [("rquickjs", rqv)], "rquickjs-sys": [("rquickjs-sys", rqv)]})
# An unnamed package is how GitHub names the quickjs-ng repo itself, but the row cannot say which of
# our two pins it is about, so it is judged against both.
pinned[""] = [("quickjs-ng", v), ("rquickjs", rqv)]

def canon(name):
    n = (name or "").strip().lower().replace("_", "-")
    return "quickjs-ng" if n in ("quickjs-ng/quickjs", "quickjs-ng/quickjs-ng") else n

try:
    data = json.load(open(path))
except Exception as e:
    die(f"advisories are not valid JSON: {e}")
if not isinstance(data, list):
    die("advisories JSON is not a list")

bad = []
unknown = []
for a in data:
    if not isinstance(a, dict) or "ghsa_id" not in a:
        die("advisory entry without ghsa_id")
    rows = a.get("vulnerabilities")
    if not isinstance(rows, list) or not rows:
        die(f"{a['ghsa_id']}: empty or missing vulnerabilities list")
    for x in rows:
        if not isinstance(x, dict):
            die(f"{a['ghsa_id']}: vulnerability row is not an object")
        pkg = x.get("package")
        name = canon(pkg.get("name") if isinstance(pkg, dict) else "")
        if name not in pinned:
            # Not a package we can judge (bellard/quickjs, bare quickjs, anything new). It may
            # still affect quickjs-ng, so a human decides rather than the watch skipping it.
            unknown.append(f"{a['ghsa_id']}: unrecognised package {name!r}; decide by hand whether it affects quickjs-ng or rquickjs")
            continue
        hit = next(((lbl, h) for lbl, h in pinned[name] if affected(x, h)), None)
        if hit is not None:
            bad.append((a["ghsa_id"], a.get("summary", ""), hit[0], hit[1], x))
            break

lv = ver(latest)
if lv and lv > v:
    print(f"quickjs-watch: note: upstream release {fmt(lv)} is newer than the vendored {vendored}")
if unknown:
    for u in unknown:
        print(f"quickjs-watch: {u}", file=sys.stderr)
if bad:
    for g, s, name, have, x in bad:
        fix = x.get("patched_versions") or "no patched version"
        print(f"quickjs-watch: {g}: {name} {fmt(have)} is affected ({fix}; range {x.get('vulnerable_version_range') or 'none'}): {s}", file=sys.stderr)
    sys.exit(2 if unknown else 1)
if unknown:
    sys.exit(2)
print(f"quickjs-watch: quickjs-ng {vendored}, rquickjs {rq}; {len(data)} advisories, none affect them")
PY
