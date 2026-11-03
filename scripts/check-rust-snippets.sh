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
# A rust fence that contains `export_verb!` without a valid marker, a line that mentions `verb-crate`
# but is not a valid marker, and an unterminated fence all fail the check with file:line.
# Each snippet becomes its own cdylib crate depending on the SDK by path (serde_json is added only to templates that use it),
# with sdk/rust/Cargo.lock copied in. Built from the repo root so
# rust-toolchain.toml applies, with RUSTFLAGS=-D warnings, into target/check-rust-snippets.
# Nothing is uploaded or run.
set -euo pipefail
cd "$(dirname "$0")/.."

root=$PWD
gen="$root/target/check-rust-snippets/crates"
export CARGO_TARGET_DIR="$root/target/check-rust-snippets/build"
export RUSTFLAGS="-D warnings"

sysroot=$(rustc --print sysroot)
[ -d "$sysroot/lib/rustlib/wasm32-wasip2" ] || {
  echo "check-rust-snippets: the wasm32-wasip2 target is not installed; run: rustup target add wasm32-wasip2" >&2
  exit 1
}
rm -rf "$gen"
mkdir -p "$gen"

python3 -I - "$root" "$gen" <<'PY'
import glob, os, re, sys
root, gen = sys.argv[1], sys.argv[2]
GUIDE = "docs/guides/rust.md"
crates = []  # (name, label, features, source)

def add(name, label, features, src):
    crates.append((name, label, [f for f in features if f], src))

def die(msg):
    sys.exit("check-rust-snippets: " + msg)

tdir = os.path.join(root, "plugins/restact-builder/skills/restact-rust-verb-sdk/references/verb-templates")
for p in sorted(glob.glob(os.path.join(tdir, "*.rs"))):
    src = open(p).read()
    rel = os.path.relpath(p, root)
    m = re.search(r"restact-sdk\s*=\s*\{[^}]*\}", src)
    if not m:
        die("no restact-sdk dependency line in " + rel)
    fm = re.search(r"features\s*=\s*\[([^\]]*)\]", m.group(0))
    feats = re.findall(r'"([^"]+)"', fm.group(1)) if fm else []
    add("tpl_" + os.path.basename(p)[:-3].replace("-", "_"), rel, feats, src)

guide = open(os.path.join(root, GUIDE)).read().split("\n")
MARK = re.compile(r"\s*<!--\s*verb-crate:\s*([a-z][a-z-]*(?:\s*,\s*[a-z][a-z-]*)*)?\s*-->\s*$")
FENCE = re.compile(r"(\s*)```(?:rust|rs)\s*$")
marked = set()  # fence line indexes that carry a valid marker
for i, line in enumerate(guide):
    if "verb-crate" in line:
        m = MARK.match(line)
        if not m:
            die(f"{GUIDE}:{i+1}: malformed verb-crate marker (want <!-- verb-crate: FEATURES -->): {line.strip()}")
        om = FENCE.match(guide[i + 1]) if i + 1 < len(guide) else None
        if not om:
            die(f"{GUIDE}:{i+1}: verb-crate marker is not followed by a ```rust fence")
        marked.add(i + 1)
        feats = [f.strip() for f in (m.group(1) or "").split(",")]
        indent, body, j = om.group(1), [], i + 2
        while True:
            if j >= len(guide):
                die(f"{GUIDE}:{i+2}: unterminated code fence")
            if re.match(r"\s*```\s*$", guide[j]):
                break
            l = guide[j]
            body.append(l[len(indent):] if l.startswith(indent) else l.lstrip())
            j += 1
        add(f"guide_l{i+2}", f"{GUIDE}:{i+2}", feats, "\n".join(body) + "\n")

# Any rust fence that exports a verb must be a marked whole-crate block.
for i, line in enumerate(guide):
    if FENCE.match(line) and i not in marked:
        j = i + 1
        while j < len(guide) and not re.match(r"\s*```\s*$", guide[j]):
            if "export_verb!" in guide[j]:
                die(f"{GUIDE}:{i+1}: rust block with export_verb! has no <!-- verb-crate: FEATURES --> marker")
            j += 1
        if j >= len(guide):
            die(f"{GUIDE}:{i+1}: unterminated code fence")
if not marked:
    die("no <!-- verb-crate: --> blocks found in " + GUIDE)

lock = os.path.join(root, "sdk/rust/Cargo.lock")
with open(os.path.join(gen, "index.tsv"), "w") as idx:
    for name, label, feats, src in crates:
        d = os.path.join(gen, name)
        os.makedirs(d + "/src")
        fl = ", features = [" + ", ".join('"%s"' % f for f in feats) + "]" if feats else ""
        sj = 'serde_json = "1"\n' if label.startswith("plugins/") and "serde_json" in src else ""
        open(d + "/Cargo.toml", "w").write(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n'
            f'[dependencies]\nrestact-sdk = {{ path = "{root}/sdk/rust"{fl} }}\n{sj}\n'
            '[lib]\ncrate-type = ["cdylib"]\n\n[workspace]\n')
        open(d + "/src/lib.rs", "w").write(src)
        open(d + "/Cargo.lock", "w").write(open(lock).read())
        idx.write(f"{name}\t{label}\n")
PY

fail=0
while IFS=$'\t' read -r name label; do
  echo "==> build $label"
  if ! cargo build --release --target wasm32-wasip2 --manifest-path "$gen/$name/Cargo.toml"; then
    echo "check-rust-snippets: FAILED: $label does not compile"
    fail=1
  fi
done < "$gen/index.tsv"
[ "$fail" = 0 ] || exit 1
echo "check-rust-snippets: ok"
