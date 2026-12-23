#!/usr/bin/env bash
# Pack one release product into a deterministic .tar.gz (release.md 4.1, 4.2, 16.9).
#   package.sh --product P --version vX.Y.Z [--target T] --out DIR [--bin FILE] [--runners DIR]
#              [--fixtures DIR] --docs DIR --notices DIR [--mtime EPOCH]
# P: restactd | restactd-full | restact | restact-conformance | restactd-runners
# Asset: DIR/<P>-<version>-<T>.tar.gz (restactd-runners: DIR/restactd-runners-<version>.tar.gz, no target).
# Layout under one top dir named like the asset: bin/<binary> (0755), share/... and the docs (0644).
# --notices DIR is release/notices: the product's generated file (restactd-<T>.txt, restactd-full-<T>.txt,
# restact-<T>.txt, restact-conformance-<T>.txt, restactd-runners.txt) is packed as THIRD-PARTY-LICENSES.txt
# beside LICENSE. A missing flag, file or an empty file fails the run, and so does a --docs without LICENSE.
# The binary products also take README.md and CHANGELOG.md from --docs; the runners tarball only LICENSE.
# --docs DIR also holds sdk/js/restact.d.ts, sdk/js/restact-web.d.ts, sdk/python/restact.pyi and sdk/python/__builtins__.pyi (the repository root in a
# release): the editor type stubs for the script tiers. restactd and restactd-full carry them at share/restactd/types/{js,python}/,
# restact at share/restact/types/{js,python}/ (0644); restact-conformance and restactd-runners carry none. A missing or empty
# stub fails a product that ships them.
# The archive is byte-identical for identical inputs: sorted entries, owner 0/0, one mtime, fixed
# modes, a gzip header with no name or time. It is packed with Python's tarfile (run as `python3 -I`),
# so it needs neither GNU tar nor sha256sum and runs on macOS. A missing input fails the run and
# leaves nothing in --out. --mtime defaults to SOURCE_DATE_EPOCH, else the HEAD commit time.
set -euo pipefail
usage() { echo "usage: package.sh --product P --version vX.Y.Z [--target T] --out DIR [--bin FILE] [--runners DIR] [--fixtures DIR] --docs DIR --notices DIR [--mtime EPOCH]" >&2; exit 2; }
product=""; version=""; target=""; out=""; bin=""; runners=""; fixtures=""; docs=""; notices=""; mtime=""
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case "$1" in
    --product) product="$2" ;; --version) version="$2" ;; --target) target="$2" ;; --out) out="$2" ;;
    --bin) bin="$2" ;; --runners) runners="$2" ;; --fixtures) fixtures="$2" ;; --docs) docs="$2" ;; --notices) notices="$2" ;; --mtime) mtime="$2" ;;
    *) usage ;;
  esac
  shift 2
done
[ -n "$product" ] && [ -n "$version" ] && [ -n "$out" ] || usage
if [ -z "$mtime" ]; then
  mtime="${SOURCE_DATE_EPOCH:-$(git -C "$(dirname "$0")" log -1 --format=%ct 2>/dev/null || true)}"
fi
case "$mtime" in ''|*[!0-9]*) echo "package.sh: no usable --mtime (set --mtime or SOURCE_DATE_EPOCH)" >&2; exit 2 ;; esac
mkdir -p "$out"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/restact-package.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
python3 -I - "$product" "$version" "$target" "$out" "$tmp" "$bin" "$runners" "$fixtures" "$docs" "$notices" "$mtime" <<'PY'
import gzip, hashlib, io, os, re, shutil, sys, tarfile
product, version, target, out, tmp, binf, runners, fixtures, docs, notices, mtime = sys.argv[1:12]
mtime = int(mtime)
def die(msg):
    sys.stderr.write("package.sh: " + msg + "\n")
    sys.exit(1)
BIN = {"restactd": "restactd", "restactd-full": "restactd", "restact": "restact",
       "restact-conformance": "restact-conformance"}
if product != "restactd-runners" and product not in BIN:
    die("unknown product " + product)
if product != "restactd-runners" and not target:
    die("--target is required for " + product)
name = f"{product}-{version}" if product == "restactd-runners" else f"{product}-{version}-{target}"
files = {}  # archive path (below the top dir) -> (source path, mode)
def need(path, what):
    if not path or not os.path.isfile(path) or os.path.getsize(path) == 0:
        die(f"missing or empty {what}: {path or '(not given)'}")
    return path
if product in ("restactd", "restactd-full", "restactd-runners") and not runners:
    die("--runners DIR is required for " + product)
if product == "restact-conformance" and not fixtures:
    die("--fixtures DIR is required for " + product)
if not docs:
    die("--docs DIR is required for " + product)
if not notices:
    die("--notices DIR is required for " + product + " (the generated THIRD-PARTY-LICENSES source, release/notices)")
if product in BIN:
    files["bin/" + BIN[product]] = (need(binf, "--bin binary"), 0o755)
if product in ("restactd", "restactd-full", "restactd-runners"):
    for f in ("js_runner.wasm", "py_runner.wasm", "SHA256SUMS"):
        files["share/restactd/runners/" + f] = (need(os.path.join(runners, f), "runner " + f), 0o644)
if product == "restactd-runners":
    wr = os.path.join(runners, "wasm-runner")
    names = ["wasm-runner.json", "wasm_compiler.wasm", "wasm_runner.wasm"]
    if not os.path.isdir(wr):
        die("missing wasm-runner directory: " + wr)
    for f in names + ["SHA256SUMS"]:
        need(os.path.join(wr, f), "wasm-runner " + f)
    # The sums are written from inside the directory: three bare names in byte order, matching the files.
    with open(os.path.join(wr, "SHA256SUMS"), "rb") as fh:
        lines = fh.read().decode("ascii", "replace").split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    if len(lines) != 3:
        die("wasm-runner SHA256SUMS must have exactly three lines, has %d" % len(lines))
    for line, f in zip(lines, names):
        m = re.fullmatch(r"([0-9a-f]{64})  (\S+)", line)
        if not m or m.group(2) != f:
            die("wasm-runner SHA256SUMS line does not name " + f + " (bare names in byte order): " + line)
        h = hashlib.sha256()
        with open(os.path.join(wr, f), "rb") as fh:
            h.update(fh.read())
        if h.hexdigest() != m.group(1):
            die("wasm-runner SHA256SUMS does not match " + f)
    for f in names + ["SHA256SUMS"]:
        files["share/restactd/runners/wasm-runner/" + f] = (os.path.join(wr, f), 0o644)
if product == "restact-conformance":
    for f in ("demo.wasm", "word_count.wasm", "netizen.wasm", "http_probe.wasm", "http_probe_query.wasm", "obj_probe_wscope_sdk.wasm", "obj_probe_sdk.wasm", "bytes_sdk.wasm", "counter.js"):
        files["share/restact-conformance/fixtures/" + f] = (need(os.path.join(fixtures, f), "fixture " + f), 0o644)
if product != "restactd-runners":
    for f in ("README.md", "CHANGELOG.md"):
        files[f] = (need(os.path.join(docs, f), "doc " + f), 0o644)
    for f in sorted(os.listdir(docs)):
        if f.startswith("LICENSE") and os.path.isfile(os.path.join(docs, f)):
            files[f] = (os.path.join(docs, f), 0o644)
files["LICENSE"] = (need(os.path.join(docs, "LICENSE"), "doc LICENSE"), 0o644)
nname = "restactd-runners.txt" if product == "restactd-runners" else f"{product}-{target}.txt"
files["THIRD-PARTY-LICENSES.txt"] = (need(os.path.join(notices, nname), "THIRD-PARTY-LICENSES source (--notices) " + nname), 0o644)
TYPES = {"restactd": "share/restactd/types", "restactd-full": "share/restactd/types", "restact": "share/restact/types"}
if product in TYPES:
    for src, dst in (("sdk/js/restact.d.ts", "js/restact.d.ts"), ("sdk/js/restact-web.d.ts", "js/restact-web.d.ts"),
                     ("sdk/python/restact.pyi", "python/restact.pyi"),
                     ("sdk/python/__builtins__.pyi", "python/__builtins__.pyi")):
        files[TYPES[product] + "/" + dst] = (need(os.path.join(docs, src), "editor type stub " + src), 0o644)
dirs = {name}
for rel in files:
    parts = rel.split("/")[:-1]
    for i in range(1, len(parts) + 1):
        dirs.add(name + "/" + "/".join(parts[:i]))
entries = [(d, None, 0o755) for d in dirs] + [(name + "/" + r, s, m) for r, (s, m) in files.items()]
entries.sort(key=lambda e: e[0])
asset = name + ".tar.gz"
part = os.path.join(tmp, asset)
with open(part, "wb") as raw:
    with gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=9, mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as tf:
            for arc, src, mode in entries:
                ti = tarfile.TarInfo(arc)
                ti.uid = ti.gid = 0
                ti.uname = ti.gname = "root"
                ti.mtime = mtime
                ti.mode = mode
                if src is None:
                    ti.type = tarfile.DIRTYPE
                    tf.addfile(ti)
                else:
                    ti.size = os.path.getsize(src)
                    with open(src, "rb") as fh:
                        tf.addfile(ti, fh)
os.makedirs(out, exist_ok=True)
shutil.move(part, os.path.join(out, asset))
print(os.path.join(out, asset))
PY
