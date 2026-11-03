#!/usr/bin/env bash
# Compile check for the Rust verb snippets people copy (restactd#925).
#
# Builds, against the in-tree restact-sdk (sdk/rust) with `cargo build --target wasm32-wasip2`:
#   1. every file under plugins/restact-builder/skills/restact-rust-verb-sdk/references/verb-templates/
#      (the crate's features come from the `restact-sdk = { ... features = [...] }` line in the
#      file's own Cargo.toml comment);
#   2. every whole-crate Rust block in docs/guides/rust.md. A block is whole-crate when the line
#      right before its opening fence is an HTML comment `<!-- verb-crate: FEATURES -->`
#      (FEATURES is a comma list such as `object` or `compose,object`, or empty for none). The
#      comment is invisible in rendered markdown. Unmarked blocks are fragments and are skipped.
# Each snippet becomes its own cdylib crate depending on the SDK by path (plus serde_json, which
# the templates use). Nothing is uploaded or run.
set -euo pipefail
cd "$(dirname "$0")/.."

root=$PWD
tmp=$(mktemp -d "${TMPDIR:-/tmp}/check-rust-snippets.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

python3 -I - "$root" "$tmp" <<'PY'
import glob, os, re, sys
root, tmp = sys.argv[1], sys.argv[2]
crates = []  # (name, features, source)

def add(name, features, src):
    crates.append((name, [f for f in features if f], src))

tdir = os.path.join(root, "plugins/restact-builder/skills/restact-rust-verb-sdk/references/verb-templates")
for p in sorted(glob.glob(os.path.join(tdir, "*.rs"))):
    src = open(p).read()
    m = re.search(r"restact-sdk\s*=\s*\{[^}]*\}", src)
    if not m:
        sys.exit("check-rust-snippets: no restact-sdk dependency line in " + p)
    fm = re.search(r"features\s*=\s*\[([^\]]*)\]", m.group(0))
    feats = re.findall(r'"([^"]+)"', fm.group(1)) if fm else []
    add("tpl_" + os.path.basename(p)[:-3].replace("-", "_"), feats, src)

guide = open(os.path.join(root, "docs/guides/rust.md")).read().split("\n")
n = 0
for i, line in enumerate(guide):
    m = re.match(r"\s*<!--\s*verb-crate:\s*([a-z, -]*?)\s*-->\s*$", line)
    if not m:
        continue
    j = i + 1
    om = re.match(r"(\s*)```rust\s*$", guide[j]) if j < len(guide) else None
    if not om:
        sys.exit(f"check-rust-snippets: docs/guides/rust.md:{i+1}: marker not followed by a ```rust fence")
    indent = om.group(1)
    body = []
    j += 1
    while not re.match(r"\s*```\s*$", guide[j]):
        l = guide[j]
        body.append(l[len(indent):] if l.startswith(indent) else l.lstrip())
        j += 1
    n += 1
    add(f"guide_{n}", [f.strip() for f in m.group(1).split(",")], "\n".join(body) + "\n")
if n == 0:
    sys.exit("check-rust-snippets: no <!-- verb-crate: --> blocks found in docs/guides/rust.md")

for name, feats, src in crates:
    d = os.path.join(tmp, "crates", name)
    os.makedirs(d + "/src")
    fl = ", features = [" + ", ".join('"%s"' % f for f in feats) + "]" if feats else ""
    open(d + "/Cargo.toml", "w").write(
        f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n'
        f'[dependencies]\nrestact-sdk = {{ path = "{root}/sdk/rust"{fl} }}\nserde_json = "1"\n\n'
        '[lib]\ncrate-type = ["cdylib"]\n\n[workspace]\n')
    open(d + "/src/lib.rs", "w").write(src)
    print(name, ",".join(feats) or "(none)")
PY

fail=0
for d in "$tmp"/crates/*/; do
  name=$(basename "$d")
  echo "==> build $name"
  if ! ( cd "$d" && CARGO_TARGET_DIR="$tmp/target" cargo build --release --target wasm32-wasip2 ); then
    echo "check-rust-snippets: FAILED: $name does not compile"
    fail=1
  fi
done
[ "$fail" = 0 ] || exit 1
echo "check-rust-snippets: ok"
