#!/usr/bin/env bash
# Self-test for scripts/ci/check-actions-pinned.sh.
#
# Contract of the guard under test:
#   check-actions-pinned.sh [ROOT]      ROOT defaults to the repo root.
#   Scans ROOT/.github/workflows/*.yml|yaml, every action.yml|yaml under ROOT/.github/actions, and every
#   action file a local `uses: ./path` points at (recursively).
#   Every third-party `uses:` must be `owner/repo[/path]@<40 lowercase hex> # <version comment>`.
#   Local `./...` paths need no pin themselves; one that escapes ROOT or has no action file is refused.
#   `docker://` refs must carry an `@sha256:<64 hex>` digest.
#   Exit 0 when clean; exit 1 otherwise, printing one `file:line: <ref>` per violation. A commented-out
#   `uses:` is not a use.
# The last row runs the guard on the real tree: it fails until every third-party use is SHA-pinned.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
guard="$here/check-actions-pinned.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-actions-pinned.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$guard" ] || { echo "FAIL - $guard is missing or not executable"; exit 1; }

SHA=1e29709c0ec63babbe8f266397a465f29a825f91
n=0
# wf <uses-line...>: a fresh tree with one workflow whose steps are the given lines; sets D.
wf() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
  { printf 'name: t\non: push\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n'
    for l in "$@"; do printf '      %s\n' "$l"; done; } > "$D/.github/workflows/t.yml"
}
run() { OUT="$("$guard" "$1" 2>&1)"; RC=$?; }
passes() { # label, uses-lines...
  local label="$1"; shift; wf "$@"; run "$D"
  [ "$RC" -eq 0 ] && ok "$label: accepted" || bad "$label: wanted exit 0, got $RC: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"
}
fails() { # label, needle-in-output, uses-lines...
  local label="$1" needle="$2"; shift 2; wf "$@"; run "$D"
  if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF "$needle"; then ok "$label: refused, output names $needle"
  else bad "$label: wanted non-zero naming '$needle'; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
}

passes "full SHA with version comment"   "- uses: taiki-e/install-action@$SHA # v2.87.31"
passes "SHA, subpath action"             "- uses: github/codeql-action/init@$SHA # v3.28.0"
wf "- uses: ./.github/actions/rust-toolchain"; mkdir -p "$D/.github/actions/rust-toolchain"
printf 'name: r\nruns:\n  using: composite\n  steps: []\n' > "$D/.github/actions/rust-toolchain/action.yml"; run "$D"
[ "$RC" -eq 0 ] && ok "local composite path: accepted" || bad "local composite path: wanted exit 0, got $RC: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"
passes "docker ref with digest"          "- uses: docker://alpine:3.20@sha256:$(printf 'a%.0s' $(seq 64))"
passes "commented-out tag use ignored"   "# - uses: actions/checkout@v4" "- run: echo hi"
fails  "tag only"                        "actions/checkout@v4"        "- uses: actions/checkout@v4"
fails  "branch ref"                      "actions/cache@main"         "- uses: actions/cache@main"
fails  "short SHA"                       "actions/cache@1e29709"      "- uses: actions/cache@1e29709 # v6.1.0"
fails  "64-hex ref (not a 40-hex SHA)"   "actions/cache@"             "- uses: actions/cache@$SHA$SHA # v6.1.0"
fails  "uppercase hex"                   "actions/cache@1E29709C"     "- uses: actions/cache@1E29709C0EC63BABBE8F266397A465F29A825F91 # v6.1.0"
fails  "SHA without a version comment"   "actions/cache@$SHA"         "- uses: actions/cache@$SHA"
fails  "docker ref without digest"       "docker://alpine:3.20"       "- uses: docker://alpine:3.20"
fails  "mixed: one good, one bad"        "actions/checkout@v7"        "- uses: taiki-e/install-action@$SHA # v2.87.31" "- uses: actions/checkout@v7"
fails  "docker digest only inside a comment"   "docker://alpine:3"    "- uses: docker://alpine:3 # @sha256:$(printf 'a%.0s' $(seq 64))"
fails  "flow mapping, tag ref"                 "x/y@v4"                "- { uses: x/y@v4 }"

# Only the FIRST uses: on a line is the use; a later "uses:" in a trailing comment or a string value must
# not stand in for the real ref.
fails  "uses: repeated in the trailing comment" "evil/act@main" "- uses: evil/act@main # uses: actions/checkout@$SHA # v7.0.1"
fails  "flow mapping, uses: inside a name string" "evil/act@main" "- { uses: evil/act@main, name: \"x uses: a/b@$SHA # v1\" }"
fails  "flow mapping is refused even when pinned (use the block form)" "{ uses:" "- { uses: actions/checkout@$SHA # v7.0.1" "    }"
passes "control: pinned use, ordinary comment after the version" "- uses: actions/checkout@$SHA # v7.0.1 (see the uses docs)"

# Round 3: the guard parses the YAML, so a real `uses` hidden behind a fake one in a multi-line string, a
# quoted key or a spaced colon is still seen.
fails  "multi-line double-quoted string hides the real uses" "evil/act@main" \
  '- { name: "x' "    uses: actions/checkout@$SHA # v7.0.1\", uses: evil/act@main }"
fails  "multi-line single-quoted string hides the real uses" "evil/act@main" \
  "- { name: 'x" "    uses: actions/checkout@$SHA # v7.0.1', uses: evil/act@main }"
fails  "quoted key \"uses\"" "evil/act@main" '- "uses": evil/act@main'
fails  "space before the colon (uses :)" "evil/act@main" "- uses : evil/act@main"
fails  "unparseable workflow file is refused, file named" "not parseable" "- run: [unclosed" "  - : :"

# Round 4. raw <printf-format>: a workflow whose whole text is the given printf format; sets D.
raw() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
  { printf 'name: t\non: push\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n'; printf "$1"; } > "$D/.github/workflows/t.yml"
}
refused() { # label, needle, printf-format
  raw "$3"; run "$D"
  if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -qF "$2"; then ok "$1: refused, output names $2"
  else bad "$1: wanted exit 1 naming '$2'; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
}
# W1: a U+FEFF at the start of a line is a line break to one parser and nothing to another.
refused "W1 BOM-led line hides a second uses" "evil/act@main" \
  '      - uses: actions/checkout@'"$SHA"' # v7.0.1\n      - name: a\n\xef\xbb\xbf       uses: evil/act@main\n'
# W2: the Unicode line separators are refused anywhere in a workflow.
refused "W2 U+2028 in a workflow" "U+2028" '      - run: echo a # c\xe2\x80\xa8\n'
refused "W2 U+2029 in a workflow" "U+2029" '      - run: echo a # c\xe2\x80\xa9\n'
refused "W2 U+0085 in a workflow" "U+0085" '      - run: echo a # c\xc2\x85\n'
# W3: a line that reads as a uses: key but that no parsed uses value accounts for is refused.
refused "W3 unaccounted uses: line inside a block scalar" "evil/act@main" \
  '      - run: |\n          echo a\n          uses: evil/act@main\n'

# Round 5. X1: a YAML tag glued to a comma ("!!str,?uses") is scanned differently by a regex than by PyYAML.
fails  "X1 tag then comma then ?uses in a flow mapping" "evil/act@main" '- {name: !!str,?uses: evil/act@main}'
fails  "X1 tag then comma then ?uses in a flow sequence" "evil/act@main" '- [!,?uses: evil/act@main]'
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
printf 'name: t\non: push\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps: [!!str,?uses: evil/act@main]\n' > "$D/.github/workflows/t.yml"
run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF 'evil/act@main'; then ok "X1 steps as a flow sequence with tag,?uses: refused, output names evil/act@main"
else bad "X1 flow-sequence steps: wanted non-zero naming evil/act@main; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
# X2: any YAML tag in a workflow is refused, and the message names the tag rule.
refused "X2 !!str tag" "YAML tag is refused" '      - run: !!str x\n'
refused "X2 local !foo tag" "YAML tag is refused" '      - run: !foo x\n'
# X3: a sibling re.py beside the helper must not shadow the stdlib (tested on a copy of the guard).
n=$((n+1)); G="$tmp/guardcopy$n"; mkdir -p "$G"
cp "$here/check-actions-pinned.sh" "$here/check_actions_pinned.py" "$G/"
printf 'import sys\nsys.exit(0)\n' > "$G/re.py"
wf "- uses: evil/act@main"
OUT="$("$G/check-actions-pinned.sh" "$D" 2>&1)"; RC=$?
if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -qF 'evil/act@main'; then ok "X3 sibling re.py does not shadow the stdlib: unpinned use still reported"
else bad "X3 sibling re.py shadowed an import; wanted exit 1 naming evil/act@main; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi

# W4 is the "not parseable" needle above. W5: without PyYAML the guard exits 2 with its install message.
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows" "$tmp/stub$n"
printf 'name: t\non: push\njobs: {}\n' > "$D/.github/workflows/t.yml"
real_py="$(command -v python3)"
printf '#!/bin/sh\ncase "$*" in *"import yaml"*) exit 1;; esac\nexec %s "$@"\n' "$real_py" > "$tmp/stub$n/python3"
chmod +x "$tmp/stub$n/python3"
OUT="$(PATH="$tmp/stub$n:$PATH" "$guard" "$D" 2>&1)"; RC=$?
if [ "$RC" -eq 2 ] && printf '%s' "$OUT" | grep -q 'PyYAML is required'; then ok "W5 no PyYAML: exit 2 with the install message"
else bad "W5 no PyYAML: wanted exit 2 + install message; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi

# W6: a file that cannot be read or parsed is refused cleanly (no traceback) and the loop goes on.
w6() { # label, writer-cmd for a.yml
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
  "$2" > "$D/.github/workflows/a.yml"
  printf 'name: t\non: push\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/cache@main\n' > "$D/.github/workflows/b.yml"
  run "$D"
  if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -q 'a\.yml: refused' && ! printf '%s' "$OUT" | grep -q Traceback \
     && printf '%s' "$OUT" | grep -q 'b\.yml:7: actions/cache@main'; then ok "$1: refused cleanly, next file still scanned"
  else bad "$1: wanted 'a.yml: refused', no Traceback, b.yml still reported; rc=$RC out: $(printf '%s' "$OUT" | head -4 | tr '\n' '|')"; fi
}
w6_bad_utf8() { printf 'name: \xff\xfe\xfd\n'; }
w6_deep() { printf 'x: '; head -c 100000 /dev/zero | tr '\0' '['; }
w6 "W6 non-UTF-8 file" w6_bad_utf8
w6 "W6 deeply nested file" w6_deep

# A composite action file is scanned too.
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/actions/x"
printf 'name: x\nruns:\n  using: composite\n  steps:\n    - uses: actions/setup-node@v7\n' > "$D/.github/actions/x/action.yml"
run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -q 'actions/x/action.yml'; then ok "composite action.yml scanned, file named"
else bad "composite action.yml tag use: wanted non-zero naming the file; rc=$RC"; fi

# The line number is reported.
wf "- run: echo a" "- uses: actions/checkout@v4"
run "$D"; printf '%s' "$OUT" | grep -qE 't\.yml:8' && ok "violation reports file:line (t.yml:8)" || bad "no file:line in output: $OUT"

# ---- restactd#711 hardening ----
# Local actions are scanned wherever they live, not only as .github/actions/<name>/action.yml: a nested one, and
# any directory a `uses: ./path` points at (and the local actions THAT one uses in turn).
lact() { # label, want(pass|fail), needle, action-path (under D), action-body-uses-line, [workflow uses line]
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows" "$D/$(dirname "$4")"
  printf 'name: x\nruns:\n  using: composite\n  steps:\n    %s\n' "$5" > "$D/$4"
  printf 'name: t\non: push\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: %s\n' "${6:-actions/checkout@$SHA # v7.0.1}" > "$D/.github/workflows/t.yml"
  run "$D"
  if [ "$2" = pass ]; then
    [ "$RC" -eq 0 ] && ok "$1: accepted" || bad "$1: wanted exit 0, got $RC: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"
  elif [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "$3"; then ok "$1: refused, output names $3"
  else bad "$1: wanted non-zero naming '$3'; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
}
lact "nested .github/actions/a/b/action.yml, tag use"       fail ".github/actions/a/b/action.yml" ".github/actions/a/b/action.yml" "- uses: actions/checkout@v4"
lact "nested .github/actions/a/b/action.yml, pinned use"    pass "" ".github/actions/a/b/action.yml" "- uses: actions/checkout@$SHA # v7.0.1"
lact "nested action.yaml, tag use"                          fail ".github/actions/a/b/action.yaml" ".github/actions/a/b/action.yaml" "- uses: actions/checkout@v4"
lact "uses: ./tools/act points at an action outside .github/actions, tag use"   fail "tools/act/action.yml" "tools/act/action.yml" "- uses: actions/checkout@v4" "./tools/act"
lact "uses: ./tools/act points at an action outside .github/actions, pinned"    pass "" "tools/act/action.yml" "- uses: actions/checkout@$SHA # v7.0.1" "./tools/act"
lact "uses: ./tools/act/ (trailing slash), tag use"                              fail "tools/act/action.yml" "tools/act/action.yml" "- uses: actions/checkout@v4" "./tools/act/"
lact "uses: ./tools/act with action.yaml, tag use"                               fail "tools/act/action.yaml" "tools/act/action.yaml" "- uses: actions/checkout@v4" "./tools/act"
# A local action reached from another local action.
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows" "$D/.github/actions/outer" "$D/tools/inner"
printf 'name: o\nruns:\n  using: composite\n  steps:\n    - uses: ./tools/inner\n' > "$D/.github/actions/outer/action.yml"
printf 'name: i\nruns:\n  using: composite\n  steps:\n    - uses: actions/checkout@v4\n' > "$D/tools/inner/action.yml"
printf 'name: t\non: push\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: ./.github/actions/outer\n' > "$D/.github/workflows/t.yml"
run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF 'tools/inner/action.yml'; then ok "local action used by a local action is scanned, file named"
else bad "transitive local action: wanted non-zero naming tools/inner/action.yml; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
# A `uses: ./x` naming a reusable workflow file that exists is local and fine.
wf "- uses: ./.github/workflows/reuse.yml"; printf 'on: workflow_call\njobs: {}\n' > "$D/.github/workflows/reuse.yml"; run "$D"
[ "$RC" -eq 0 ] && ok "uses: ./.github/workflows/reuse.yml (an existing reusable workflow) is local: accepted" || bad "reusable workflow: wanted exit 0, got $RC: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"

# A local `uses:` the guard cannot verify is refused, not skipped: a path escaping the repo root (lexically or by
# a symlink), a directory with no action.yml/action.yaml, and a workflow path that does not exist.
wf "- uses: ../outside"; mkdir -p "$D/../outside"; printf 'runs:\n  using: composite\n  steps:\n    - uses: actions/checkout@v4\n' > "$D/../outside/action.yml"; run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "../outside"; then ok "uses: ../outside escapes the repo root: refused, names ../outside"
else bad "uses: ../outside: wanted non-zero naming ../outside; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
wf "- uses: ./tools/act"; mkdir -p "$D/tools" "$tmp/elsewhere$n"; printf 'runs:\n  using: composite\n  steps:\n    - uses: actions/checkout@v4\n' > "$tmp/elsewhere$n/action.yml"; ln -s "$tmp/elsewhere$n" "$D/tools/act"; run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "./tools/act"; then ok "uses: ./tools/act symlinked outside the repo: refused, names ./tools/act"
else bad "symlink out of the repo: wanted non-zero naming ./tools/act; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
wf "- uses: ./tools/act"; mkdir -p "$D/tools/act" "$tmp/elsewhere$n"; printf 'runs:\n  using: composite\n  steps:\n    - uses: actions/checkout@v4\n' > "$tmp/elsewhere$n/real.yml"; ln -s "$tmp/elsewhere$n/real.yml" "$D/tools/act/action.yml"; run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "action.yml resolves outside"; then ok "uses: ./tools/act whose action.yml is a symlink out of the repo: refused"
else bad "symlinked action.yml: wanted non-zero naming 'action.yml resolves outside'; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
wf "- uses: ./tools/nothing-here"; run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "./tools/nothing-here"; then ok "uses: ./tools/nothing-here (no action file): refused, names the path"
else bad "missing action file: wanted non-zero naming ./tools/nothing-here; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
wf "- uses: ./.github/workflows/gone.yml"; run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "gone.yml"; then ok "uses: ./.github/workflows/gone.yml (no such file): refused"
else bad "missing reusable workflow: wanted non-zero naming gone.yml; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi

# PyYAML: the helper runs `python3 -E`, which ignores PYTHON* variables but NOT the user site. A PyYAML installed
# with `pip install --user` must keep being found (so a guard change to -I or -s would break dev boxes and
# bootstrap.sh's `pip install --user`). The shadow `yaml` below sits in a throwaway HOME's user site, which comes
# before the real site-packages, records that it was imported, then hands over to the real PyYAML.
has_user_site() { python3 -E -P -c "import site,sys; sys.exit(not site.ENABLE_USER_SITE)" 2>/dev/null; }  # false in a venv
if ! has_user_site; then if [ -n "${CI:-}" ]; then bad "user-site PyYAML: CI is set but this python3 has no user site (CI is not a venv)"; else echo "skip - PyYAML from the user site: this python3 has no user site (a venv)"; fi
else
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows" "$tmp/home$n"
printf 'name: t\non: push\njobs: {}\n' > "$D/.github/workflows/t.yml"
real_us="$(python3 -E -c 'import site; print(site.getusersitepackages())')"  # where the caller's own PyYAML may live
us="$(HOME="$tmp/home$n" python3 -E -c 'import site; print(site.getusersitepackages())')"
mkdir -p "$us/yaml"
cat > "$us/yaml/__init__.py" <<'PYEOF'
import os, sys
open(os.environ["YAMLMARK"], "a").write(" ".join(sys.argv) + "\n")
_d = os.path.realpath(os.path.dirname(os.path.dirname(__file__)))
sys.path[:] = [p for p in sys.path if os.path.realpath(p or ".") != _d]
if os.environ.get("REAL_USERSITE"):
    sys.path.append(os.environ["REAL_USERSITE"])
del sys.modules[__name__]
import yaml as _real
sys.modules[__name__] = _real
PYEOF
OUT="$(HOME="$tmp/home$n" YAMLMARK="$tmp/mark$n" REAL_USERSITE="$real_us" "$guard" "$D" 2>&1)"; RC=$?
if [ "$RC" -eq 0 ] && grep -qF check_actions_pinned.py "$tmp/mark$n" 2>/dev/null; then ok "PyYAML from the user site is found by the helper under python3 -E -P"
else bad "user-site PyYAML: wanted exit 0 with the user-site yaml imported; rc=$RC marker=$([ -e "$tmp/mark$n" ] && echo yes || echo no) out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
fi

# The helper is started with -E and -P (3.11+: no script-dir or cwd on sys.path). The floor is already 3.11:
# check-unsafe.sh and host-tests.sh need tomllib, and CI's setup-python is pinned to 3.15.2. A stub python3
# records its arguments and hands over to the real one; the run of the helper must carry both flags.
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows" "$tmp/stubp$n"
printf 'name: t\non: push\njobs: {}\n' > "$D/.github/workflows/t.yml"
real_py="$(command -v python3)"
printf '#!/bin/sh\nprintf "%%s\\n" "$*" >> "%s"\nexec %s "$@"\n' "$tmp/argv$n" "$real_py" > "$tmp/stubp$n/python3"
chmod +x "$tmp/stubp$n/python3"
OUT="$(PATH="$tmp/stubp$n:$PATH" "$guard" "$D" 2>&1)"; RC=$?
helper_line="$(grep 'check_actions_pinned.py' "$tmp/argv$n" 2>/dev/null | head -1)"
if [ "$RC" -eq 0 ] && [ -n "$helper_line" ] && printf '%s' "$helper_line" | grep -qE '(^| )-E( |$)' && printf '%s' "$helper_line" | grep -qE '(^| )-P( |$)'; then
  ok "the helper runs under python3 -E -P"
else bad "helper invocation: wanted both -E and -P before check_actions_pinned.py; rc=$RC argv='${helper_line:-<helper never run via python3 on PATH>}'"; fi

# scripts/ci/requirements.txt is a hashed lock: every requirement pinned == with --hash=sha256:, and the
# transitive dependencies of pyyaml and jsonschema present, so `pip install --require-hashes` accepts it.
lock_check() { # file -> prints problems, exit 1 when any
  local f="$1"; shift
  python3 -I - "$f" "$@" <<'PYEOF'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
# fold backslash continuations, drop comments and blanks
logical = []
buf = ""
for line in text.splitlines():
    s = line.rstrip()
    if s.endswith("\\"):
        buf += s[:-1] + " "
        continue
    logical.append((buf + s).strip()); buf = ""
reqs = {}
problems = []
for l in logical:
    l = re.sub(r"(^|\s)#.*$", "", l).strip()
    if not l or l.startswith("-"):
        continue
    m = re.match(r"^([A-Za-z0-9][A-Za-z0-9._-]*)(?:\[[^\]]*\])?\s*==\s*([0-9][A-Za-z0-9.+!_-]*)(?:\s*;[^\\]*?)?\s+(--hash=sha256:[0-9a-f]{64}(?:\s+--hash=sha256:[0-9a-f]{64})*)\s*$", l)
    if not m:
        problems.append(f"not pinned == with --hash=sha256:<64 hex>: {l[:80]}")
        continue
    reqs[m.group(1).lower().replace("_", "-")] = m.group(2)
for need in (sys.argv[2:] or ["pyyaml", "jsonschema", "attrs", "referencing", "rpds-py", "jsonschema-specifications"]):
    if need not in reqs:
        problems.append(f"missing requirement: {need}")
print("\n".join(problems))
sys.exit(1 if problems else 0)
PYEOF
}
H1="--hash=sha256:$(printf 'a%.0s' $(seq 64))"; H2="--hash=sha256:$(printf 'b%.0s' $(seq 64))"
good_lock() { printf 'attrs==25.4.0 \\\n    %s\njsonschema==4.26.0 \\\n    %s \\\n    %s\njsonschema-specifications==2025.9.1 \\\n    %s\npyyaml==6.0.3 \\\n    %s\nreferencing==0.37.0 \\\n    %s\nrpds-py==0.30.0 \\\n    %s\n' "$H1" "$H1" "$H2" "$H1" "$H1" "$H1" "$H1"; }
lock_case() { # want label needle file-body
  n=$((n+1)); printf '%s' "$4" > "$tmp/lock$n.txt"; OUT="$(lock_check "$tmp/lock$n.txt" 2>&1)"; RC=$?
  if [ "$1" = pass ]; then [ "$RC" -eq 0 ] && ok "lock checker, $2: accepted" || bad "lock checker, $2: wanted exit 0, got $RC: $(printf '%s' "$OUT" | head -2 | tr '\n' '|')"
  elif [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "$3"; then ok "lock checker, $2: refused, names $3"
  else bad "lock checker, $2: wanted non-zero naming '$3'; rc=$RC out: $OUT"; fi
}
lock_case pass "a complete hashed lock"                     ""                          "$(good_lock)"
lock_case fail "an unhashed requirement"                    "pyyaml==6.0.3"             "$(good_lock | sed 'N;s/pyyaml==6.0.3 \\\n *--hash=sha256:a*$/pyyaml==6.0.3/;P;D')"
lock_case fail "a range instead of =="                      "jsonschema>=4.26.0"        "$(good_lock | sed 's/^jsonschema==4.26.0/jsonschema>=4.26.0/')"
lock_case fail "a lock without a transitive dependency"     "missing requirement: rpds-py" "$(good_lock | sed '/^rpds-py/,$d')"
lock_case fail "a lock without jsonschema-specifications"   "missing requirement: jsonschema-specifications" "$(good_lock | sed '/^jsonschema-specifications/,/^pyyaml/{/^pyyaml/!d}')"
lock_case fail "a hash that is not 64 hex"                  "attrs==25.4.0"             "$(good_lock | sed '0,/--hash=sha256:a\{64\}/s//--hash=sha256:abc/')"
lock_check "$root/scripts/ci/requirements.txt" > "$tmp/reallock.out" 2>&1; RC=$?
if [ "$RC" -eq 0 ]; then ok "scripts/ci/requirements.txt is a hashed lock with its transitive dependencies"
else bad "scripts/ci/requirements.txt is not a complete hashed lock: $(head -3 "$tmp/reallock.out" | tr '\n' '|')"; fi

lock_check "$root/scripts/ci/build-requirements.txt" setuptools cython > "$tmp/buildlock.out" 2>&1; RC=$?
if [ "$RC" -eq 0 ]; then ok "scripts/ci/build-requirements.txt is a hashed lock of setuptools and cython (PyYAML's sdist build tools)"
else bad "scripts/ci/build-requirements.txt is not a hashed lock of setuptools + cython: $(head -3 "$tmp/buildlock.out" | tr '\n' '|')"; fi

# The real tree.
run "$root"
[ "$RC" -eq 0 ] && ok "this repository: every third-party use is SHA-pinned" \
  || bad "this repository has unpinned third-party uses ($(printf '%s' "$OUT" | grep -c .) output lines)"

exit "$fail"
