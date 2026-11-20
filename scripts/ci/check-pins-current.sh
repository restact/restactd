#!/usr/bin/env bash
# Report exact tool pins that Dependabot cannot see and that are behind the newest version past
# its cooldown (patch 3 days, minor 5, major 7, counted from publish, classified by the bump from
# the pin; yanked, draft and pre-release versions never count).
#
#   check-pins-current.sh [--root DIR] [--align DIR]
#
# Reads exact pins from DIR/mise.toml (`name = "X.Y.Z"` and `name = { version = "X.Y.Z", ... }`;
# floating ones like node = "24" are skipped) and `tool: name@X.Y.Z` lines in
# DIR/.github/workflows/*.yml. Prints `BEHIND <tool> <pin> -> <version>`; with --align it also
# prints `DIFF <tool> <root-version> <align-version>` for a tool pinned in both checkouts at
# different versions. Informational: exits 0 whether or not anything is behind (2 on a bad
# argument). A failed registry lookup prints `SKIPPED <tool> <reason>` on stdout. It opens no issues or PRs; the nightly workflow does the reporting.
#
# Offline mode for the self-test: RESTACT_PINS_FIXTURES=<dir> replaces every network call with
# recorded registry responses (crates.io/<crate>.json, npm/<pkg>.json, github/<owner>__<repo>.json);
# RESTACT_PINS_NOW=<ISO-8601 UTC> fixes the clock. GITHUB_TOKEN, when set, authenticates live
# GitHub calls.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
align=""
while [ $# -gt 0 ]; do
  case "$1" in
    --root)  [ $# -ge 2 ] || { echo "check-pins-current: --root needs a directory" >&2; exit 2; }; root="$2"; shift 2 ;;
    --align) [ $# -ge 2 ] || { echo "check-pins-current: --align needs a directory" >&2; exit 2; }; align="$2"; shift 2 ;;
    -h|--help) sed -n '2,17p' "$0"; exit 0 ;;
    *) echo "check-pins-current: unknown argument '$1'" >&2; exit 2 ;;
  esac
done
[ -d "$root" ] || { echo "check-pins-current: no such directory: $root" >&2; exit 2; }
if [ -n "$align" ] && [ ! -d "$align" ]; then
  echo "check-pins-current: --align: no such directory: $align" >&2; exit 2
fi
exec python3 -I - "$root" "$align" <<'PY'
import json, os, re, sys, urllib.parse, urllib.request
from datetime import datetime, timedelta, timezone

root, align = sys.argv[1], sys.argv[2]
FIX = os.environ.get("RESTACT_PINS_FIXTURES")
NOW = os.environ.get("RESTACT_PINS_NOW")
now = datetime.fromisoformat(NOW.replace("Z", "+00:00")) if NOW else datetime.now(timezone.utc)
if now.tzinfo is None:
    now = now.replace(tzinfo=timezone.utc)

# Where each tool's releases are published. Unknown `cargo-*` tools default to crates.io.
SOURCES = {
    "pnpm": ("npm", "pnpm"),
    "gitleaks": ("github", "gitleaks/gitleaks"),
    "shellcheck": ("github", "koalaman/shellcheck"),
    "actionlint": ("github", "rhysd/actionlint"),
    "zizmor": ("github", "zizmorcore/zizmor"),
    "rust": ("github", "rust-lang/rust"),
}
EXACT = re.compile(r"^\d+\.\d+\.\d+$")

def mise_pins(d):
    out = {}
    try:
        text = open(os.path.join(d, "mise.toml"), encoding="utf-8").read()
    except OSError:
        return out
    for line in text.splitlines():
        line = line.split("#", 1)[0].strip()
        m = re.match(r'^("?)([A-Za-z0-9_.:@/-]+)\1\s*=\s*(?:"([^"]+)"|\{[^}]*\bversion\s*=\s*"([^"]+)")', line)
        if not m:
            continue
        v = m.group(3) or m.group(4)
        if v and EXACT.match(v):
            out[re.sub(r"^.*[:/]", "", m.group(2))] = v  # a `backend:owner/repo/name` key is the tool `name`
    return out

def workflow_pins(d):
    out = {}
    wf = os.path.join(d, ".github", "workflows")
    try:
        names = sorted(os.listdir(wf))
    except OSError:
        return out
    for f in names:
        if not f.endswith((".yml", ".yaml")):
            continue
        for line in open(os.path.join(wf, f), encoding="utf-8"):
            m = re.match(r"^\s*tool:\s*(.+?)\s*(?:#.*)?$", line)
            if not m:
                continue
            for item in m.group(1).split(","):
                t = re.match(r"^\s*([A-Za-z0-9_.-]+)@(\d+\.\d+\.\d+)\s*$", item)
                if t:
                    out.setdefault(t.group(1), t.group(2))
    return out

def pins(d):
    p = workflow_pins(d)
    p.update(mise_pins(d))
    return p

def ts(s):
    s = s.replace("Z", "+00:00")
    t = datetime.fromisoformat(s)
    return t if t.tzinfo else t.replace(tzinfo=timezone.utc)

def fetch(kind, name):
    safe = name.replace("/", "__")
    if FIX:
        path = os.path.join(FIX, {"crates": "crates.io", "npm": "npm", "github": "github"}[kind], safe + ".json")
        with open(path, encoding="utf-8") as fh:
            return json.load(fh)
    url = {"crates": "https://crates.io/api/v1/crates/" + name,
           "npm": "https://registry.npmjs.org/" + urllib.parse.quote(name, safe="@"),
           "github": "https://api.github.com/repos/" + name + "/releases?per_page=60"}[kind]
    hdr = {"User-Agent": "restact-pins-check (https://github.com/stackumi/restactd)"}
    if kind == "github":
        hdr["Accept"] = "application/vnd.github+json"
        if os.environ.get("GITHUB_TOKEN"):
            hdr["Authorization"] = "Bearer " + os.environ["GITHUB_TOKEN"]
    with urllib.request.urlopen(urllib.request.Request(url, headers=hdr), timeout=30) as r:
        return json.load(r)

def releases(tool):
    """[(version, published datetime)] of installable (not yanked/draft/pre-release) versions."""
    kind, name = SOURCES.get(tool, ("crates", tool))
    data = fetch(kind, name)
    out = []
    if kind == "crates":
        for v in data.get("versions", []):
            if not v.get("yanked"):
                out.append((v["num"], ts(v["created_at"])))
    elif kind == "npm":
        for v, t in data.get("time", {}).items():
            if v in ("created", "modified") or v not in data.get("versions", {}):
                continue
            if not data["versions"][v].get("deprecated"):
                out.append((v, ts(t)))
    else:
        for r in data:
            if r.get("draft") or r.get("prerelease") or not r.get("published_at"):
                continue
            out.append((r["tag_name"].lstrip("v"), ts(r["published_at"])))
    return [(v, t) for v, t in out if EXACT.match(v)]

def key(v):
    return tuple(int(x) for x in v.split("."))

def cooldown(pin, cand):
    a, b = key(pin), key(cand)
    return timedelta(days=7 if a[0] != b[0] else 5 if a[1] != b[1] else 3)

mine = pins(root)
behind = []
for tool in sorted(mine):
    pin = mine[tool]
    try:
        rel = releases(tool)
    except Exception as e:  # a registry outage or an unknown tool must not fail the report
        reason = " ".join(str(e).split()) or type(e).__name__
        print(f"SKIPPED {tool} {reason}")
        continue
    ok = [v for v, t in rel if key(v) > key(pin) and now - t >= cooldown(pin, v)]
    if ok:
        behind.append(f"BEHIND {tool} {pin} -> {max(ok, key=key)}")
if behind:
    print("\n".join(behind))
if align:
    other = pins(align)
    for tool in sorted(set(mine) & set(other)):
        if mine[tool] != other[tool]:
            print(f"DIFF {tool} {mine[tool]} {other[tool]}")
PY
