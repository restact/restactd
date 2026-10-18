#!/usr/bin/env bash
# QuickJS advisory watch (restact#207). RustSec covers Rust crates, not the QuickJS C source that
# rquickjs-sys vendors, so this compares the vendored quickjs-ng version with the upstream security
# advisories: exit 1 naming every advisory whose patched version is newer than the vendored one.
# A newer upstream release is a non-fatal note. Missing, empty or malformed input fails closed.
#
# Inputs (each overridable so the selftest needs neither the registry nor the network):
#   QUICKJS_WATCH_VENDORED    vendored version, e.g. 0.16.2 (default: read from the pinned rquickjs-sys)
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

tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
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

python3 -I - "$vendored" "$adv" "$latest" <<'PY'
import json, re, sys
vendored, path, latest = sys.argv[1:4]

def ver(s):
    m = re.search(r'(\d+)\.(\d+)\.(\d+)', s or "")
    return tuple(int(x) for x in m.groups()) if m else None

v = ver(vendored)
if v is None:
    print(f"quickjs-watch: unparseable vendored version {vendored!r}", file=sys.stderr); sys.exit(2)
try:
    data = json.load(open(path))
except Exception as e:
    print(f"quickjs-watch: advisories are not valid JSON: {e}", file=sys.stderr); sys.exit(2)
if not isinstance(data, list):
    print("quickjs-watch: advisories JSON is not a list", file=sys.stderr); sys.exit(2)

bad = []
for a in data:
    if not isinstance(a, dict) or "ghsa_id" not in a:
        print("quickjs-watch: advisory entry without ghsa_id", file=sys.stderr); sys.exit(2)
    why = None
    for x in a.get("vulnerabilities") or []:
        if not isinstance(x, dict):
            continue
        pv = ver(x.get("patched_versions"))
        if pv:
            if pv > v:
                why = "patched in %d.%d.%d" % pv
            continue
        # No patched release: the vulnerable range decides. "< X" / "<= X" below the vendored
        # version cannot affect it; anything else (including no range) is surfaced.
        rng = (x.get("vulnerable_version_range") or "").replace(" ", "")
        m = re.fullmatch(r'(?:>=?[\d.]+,)?(<=?)([\d.]+)', rng)
        bound = ver(m.group(2)) if m else None
        if bound is None or (v < bound if m.group(1) == "<" else v <= bound):
            why = "no patched version recorded"
    if why:
        bad.append((a["ghsa_id"], a.get("summary", ""), why))

lv = ver(latest)
if lv and lv > v:
    print("quickjs-watch: note: upstream release %d.%d.%d is newer than the vendored %s" % (*lv, vendored))
if bad:
    for g, s, why in bad:
        print(f"quickjs-watch: {g} ({why}; vendored {vendored}): {s}", file=sys.stderr)
    sys.exit(1)
print(f"quickjs-watch: vendored quickjs-ng {vendored}; {len(data)} advisories, none patched later")
PY
