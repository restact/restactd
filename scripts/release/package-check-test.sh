#!/usr/bin/env bash
# Fixture tests of scripts/release/package-check.sh (T4), no cargo and no network.
# Interface under test:  package-check.sh --listing-dir DIR
#   DIR holds, per publishable crate C in {restact-cwasm, restactd, restact-conformance, restact},
#   C.list (the output of `cargo package -p C --list`) and C.bytes (the compressed .crate size).
#   Exit 0 when all hold, else non-zero with a line naming the crate and the rule:
#     - every list carries Cargo.toml and README.md
#     - restactd carries wit/world.wit and src/pg/migrations/0001_init.sql, and no tests/ path
#     - no crate lists a tests/ or fixtures path of another kind except restact's tests/fixtures/
#     - no .crate exceeds 5 MiB (5242880 bytes; crates.io's limit is 10 MB, this keeps headroom)
#     - a crate whose list is missing fails
set -u
here="$(cd "$(dirname "$0")" && pwd)"; chk="$here/package-check.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/package-check-test.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0; ok() { echo "ok   - $1"; }; bad() { echo "FAIL - $1"; fail=1; }
good() { D="$tmp/$1"; mkdir -p "$D"
  printf 'Cargo.toml\nREADME.md\nsrc/lib.rs\n' | tee "$D/restact-cwasm.list" "$D/restact-conformance.list" "$D/restact.list" >/dev/null
  printf 'Cargo.toml\nREADME.md\nsrc/lib.rs\nsrc/pg/migrations/0001_init.sql\nwit/world.wit\nwit/object.wit\n' > "$D/restactd.list"
  for c in restact-cwasm restactd restact-conformance restact; do echo 300000 > "$D/$c.bytes"; done; }
run() { OUT="$(bash "$chk" --listing-dir "$D" 2>&1)"; RC=$?; }
bad_case() { # label needle
  if [ "$RC" -ne 0 ] && [ "$RC" -ne 127 ] && printf '%s' "$OUT" | grep -q "$2"; then ok "$1: refused, names $2"
  else bad "$1: wanted non-zero naming $2; rc=$RC out: $OUT"; fi; }

[ -f "$chk" ] || bad "scripts/release/package-check.sh does not exist (T4)"
good a; run; [ "$RC" -eq 0 ] && ok "a sound set of listings: accepted" || bad "sound listings refused: $OUT"
good b; echo 6000000 > "$D/restactd.bytes"; run; bad_case "restactd .crate over 5 MiB" restactd
good c; echo 5242880 > "$D/restact.bytes"; run; [ "$RC" -eq 0 ] && ok "exactly 5 MiB: accepted" || bad "5 MiB boundary refused: $OUT"
good d; echo 5242881 > "$D/restact-conformance.bytes"; run; bad_case "one byte over 5 MiB" restact-conformance
good e; printf 'Cargo.toml\nsrc/lib.rs\n' > "$D/restact-cwasm.list"; run; bad_case "no README.md in the package" restact-cwasm
good f; sed -i '/world.wit/d' "$D/restactd.list"; run; bad_case "restactd package without wit/world.wit" "wit"
good g; sed -i '/migrations/d' "$D/restactd.list"; run; bad_case "restactd package without sqlx migrations" migrations
good h; echo 'tests/big_fixture.rs' >> "$D/restactd.list"; run; bad_case "restactd package carries tests/" "tests/"
good h2; echo 'src/tests/http_tests.rs' >> "$D/restactd.list"; run; [ "$RC" -eq 0 ] && ok "restactd unit-test sources under src/tests/: accepted" || bad "src/tests/ refused: $OUT"
good h3; echo 'src/tests/fixtures/x.json' >> "$D/restactd.list"; run; bad_case "a fixtures path under src/tests/" "tests/"
good h4; echo 'src/tests/data.bin' >> "$D/restactd.list"; run; bad_case "a non-.rs file under src/tests/" "tests/"
good i; rm "$D/restact.list"; run; bad_case "missing listing" restact
good j; sed -i '/Cargo.toml/d' "$D/restact-conformance.list"; run; bad_case "no Cargo.toml in the package" restact-conformance

# --- r1 review rows: the gate runs on the REAL tree (release.md 6.4), and the includes are exact ---
R="$(cd "$here/../.." && pwd)"
if grep -qE '^package-check:' "$R/Makefile"; then ok "Makefile has a package-check target"; else bad "Makefile has no package-check target (the real-tree gate)"; fi
recipe="$(sed -n '/^package-check:/,/^$/p' "$R/Makefile")"
body="$recipe"
for sc in $(printf '%s' "$recipe" | grep -oE 'scripts/[A-Za-z0-9_./-]+\.sh'); do [ -f "$R/$sc" ] && body="$body
$(cat "$R/$sc")"; done
if printf '%s' "$body" | grep -qE '(sed|grep -v|awk|tomllib|toml).*publish'; then ok "package-check strips publish = false in the scratch copy"
else bad "make package-check must strip 'publish = false' in the scratch copy (sed/grep -v/awk over Cargo.toml)"; fi
for tok in 'git archive' '--workspace' '--no-verify' '--offline' '--locked'; do
  if printf '%s' "$body" | grep -qF -e "$tok"; then ok "package-check builds on a scratch copy: uses '$tok'"
  else bad "make package-check / package-check.sh must use '$tok' (git archive -> strip publish = false -> cargo package --workspace --no-verify --offline --locked)"; fi
done
if python3 -I - "$R/.github/workflows/ci.yml" <<'PY'
# A text scan, not PyYAML: this test runs in the heavy job, whose runner has no PyYAML.
import re, sys
jobs, cur, injobs = {}, None, False
for line in open(sys.argv[1]):
    if re.match(r"^jobs:\s*$", line): injobs = True; continue
    if injobs and re.match(r"^\S", line): injobs = False
    if not injobs: continue
    m = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
    if m: cur = jobs.setdefault(m.group(1), {"runs-on": None, "pc": False}); continue
    if cur is None: continue
    m = re.match(r"^    runs-on:\s*(.+?)\s*$", line)
    if m: cur["runs-on"] = m.group(1)
    if re.search(r"\bmake package-check(\s|$)", line) and not line.lstrip().startswith("#"): cur["pc"] = True
def arc(r):
    # A literal arc-* label, or the routed expression (#470) whose private-repo label is arc-*.
    r = str(r)
    return r.startswith("arc-") or re.search(r"&& '(arc-[A-Za-z0-9_-]+)' \|\| 'ubuntu-latest'", r) is not None
hit = [j["runs-on"] for j in jobs.values() if j["pc"]]
sys.exit(0 if hit and all(arc(r) for r in hit) else 1)
PY
then ok "ci.yml runs 'make package-check' in a job on an arc-* runner"
else bad "ci.yml has no step running 'make package-check' on an arc-* (self-hosted) runner"; fi

# The real flow against a scratch git repo of this tree. Control: untouched tree passes. Mutant: dropping
# "wit/**" from host/Cargo.toml's include must fail it, naming wit.
scratch="$tmp/scratch"; mkdir -p "$scratch"
# Committed content, as package-check.sh packages it: earlier CI job steps can modify tracked files or leave unignored ones.
git -C "$R" archive HEAD | tar -x -C "$scratch"
# -f: the root Cargo.lock is tracked despite .gitignore's Cargo.lock pattern; without it --locked resolves offline
# against whatever the CARGO_HOME holds.
( cd "$scratch" && git init -q && git add -A -f && git -c core.hooksPath=/dev/null -c user.name=t -c user.email=t@t commit -q -m base ) >/dev/null 2>&1
pc() { ( cd "$scratch" && timeout 600 make package-check 2>&1 ); }
# Enough of a failing run to diagnose it: cargo's error lines, else the last lines.
why() { { printf '%s\n' "$1" | grep -E 'error|failed|lock file|package-check:' | tail -15; printf '%s\n' "$1" | tail -5; } | tr '\n' '|'; }
OUT="$(pc)"; RC=$?
if [ "$RC" -eq 0 ]; then ok "make package-check passes on the real tree (control)"; else bad "make package-check must pass on the real tree; rc=$RC out: $(why "$OUT")"; fi
sed -i 's|"wit/\*\*", ||' "$scratch/host/Cargo.toml"
if grep -q '"wit/\*\*"' "$scratch/host/Cargo.toml"; then bad "mutation did not apply (host/Cargo.toml include)"; fi
( cd "$scratch" && git add -A && git -c core.hooksPath=/dev/null -c user.name=t -c user.email=t@t commit -q -m mut ) >/dev/null 2>&1
OUT="$(pc)"; RC=$?
if [ "$RC" -ne 0 ] && [ "$RC" -ne 127 ] && printf '%s' "$OUT" | grep -q 'package-check: restactd: .*wit'; then ok "include without wit/**: make package-check refuses, names restactd and wit"
else bad "dropping wit/** from host/Cargo.toml include must fail make package-check naming restactd and wit; rc=$RC out: $(why "$OUT")"; fi

# No subdirectory README rides along: an unanchored "README.md" include matches cli/docs/mcp/README.md.
cd "$R" || exit 2
for c in restact-cwasm restactd restact-conformance restact; do
  L="$(cargo package -p "$c" --list --allow-dirty --offline 2>/dev/null)"
  extra="$(printf '%s\n' "$L" | grep -E '^docs/|^(src|cli|build|tests)/.*README\.md$' | tr '\n' ' ')"
  if [ -n "$L" ] && [ -z "$extra" ]; then ok "$c package lists no docs/ or nested README.md"
  else bad "$c package lists doc files beyond its own README.md: ${extra:-<no listing>} (anchor the include as \"/README.md\")"; fi
done

# --verify drops --no-verify and --offline, and only those; the default keeps both. Shims stand in for git and cargo,
# so no package is built: cargo records its arguments and fails.
sh="$tmp/shims"; mkdir -p "$sh" "$tmp/fsrc"; printf '[workspace]\n' > "$tmp/fsrc/Cargo.toml"
# shellcheck disable=SC2016  # the shim expands $1 itself
printf '#!/bin/sh\ncase "$1" in archive) tar -C "%s" -cf - . ;; *) exit 0 ;; esac\n' "$tmp/fsrc" > "$sh/git"
printf '#!/bin/sh\necho "$*" > "%s"\nexit 1\n' "$tmp/cargo.args" > "$sh/cargo"; chmod +x "$sh/git" "$sh/cargo"
args_of() { rm -f "$tmp/cargo.args"; PATH="$sh:$PATH" bash "$chk" "$@" >/dev/null 2>&1; cat "$tmp/cargo.args" 2>/dev/null; }
has() { case " $1 " in *" $2 "*) return 0 ;; *) return 1 ;; esac; }
a="$(args_of)"
if has "$a" --no-verify && has "$a" --offline && has "$a" --locked; then ok "default packaging: --no-verify --offline --locked"
else bad "default packaging args: '$a'"; fi
a="$(args_of --verify)"
if [ -n "$a" ] && ! has "$a" --no-verify && ! has "$a" --offline && has "$a" --locked && has "$a" --allow-dirty; then
  ok "--verify: no --no-verify, no --offline, still --locked --allow-dirty"
else bad "--verify must drop --no-verify and --offline only: '$a'"; fi
OUT="$(bash "$chk" --bogus 2>&1)"; RC=$?
if [ "$RC" -eq 2 ] && printf '%s' "$OUT" | grep -q -- '--verify'; then ok "an unknown flag: exit 2, usage names --verify"; else bad "unknown flag: rc=$RC out: $OUT"; fi
exit "$fail"
