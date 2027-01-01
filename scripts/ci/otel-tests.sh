#!/usr/bin/env bash
# The `otel` job's test selection (restact#873): run only what `--features otel,openbao` adds or changes.
# openbao rides along because no other job runs its tests; it adds no dependency.
# Every other test is already run without the features by host-tests.sh, and lint-test's feature clippy
# compiles every target under otel, so a full `cargo test --features otel` re-ran ~2700
# tests for ~20 new ones.
#
#   lib tests   the set that exists with the features and not without them, computed at run time from
#               two `--lib -- --list` runs (never a committed list, so it cannot go stale), plus the
#               `telemetry::` and `spans_tests::` modules whole (dual-build tests that behave
#               differently under the feature). An empty diff FAILS: the feature then gates no test,
#               or the listing broke.
#   integration the explicit table below: whole binaries, and per-binary module filters for the
#               modules that read the feature in binaries that are otherwise feature-neutral. A
#               table entry whose binary or module file is gone FAILS, and so does an adr0100_*
#               binary the table does not name. A module that mentions otel (any case, so OTEL_*
#               env names count), is gated on `feature = "openbao"` or names a helper module that mentions
#               otel, in a binary the table does not run whole, must be in the table or it FAILS too. So must a module that names an item
#               its binary's main.rs defines over such a helper (transitively), or that names a module
#               the table runs. A new otel test
#               cannot be left out and a rename cannot empty the selection. Binaries pinned in thread-pins.sh keep their thread count.
#
# Usage: otel-tests.sh [--list-integration]   (the flag prints the selection, builds nothing)
# TESTS_DIR overrides host/tests (used by the self-test, scripts/ci/test-otel-tests.sh).
set -euo pipefail
cd "$(dirname "$0")/../.."
tests="${TESTS_DIR:-host/tests}"
# shellcheck source=scripts/ci/thread-pins.sh
. scripts/ci/thread-pins.sh

# Binaries run whole under the feature: every ADR-0100 telemetry test.
WHOLE=(adr0100_b6 adr0100_otel adr0100_serial)
# "binary module..." : only these modules (host/tests/<binary>/<module>.rs) of a feature-neutral
# binary read the feature or its OTEL_* environment.
PARTIAL=(
  "admin_durable audit_ancestry_392 checkpoint_restore_522 reown_offline_392"
  "boot_config install_layout_boot jwt_max_ttl_boot publish_list_boot unauth_bind_998"
  "cli_commands cli_478_version_help"
  "protocol_misc adr0111_reown_log_lines adr0113_object_binding_default adr0120_event_name_validation adr0120_publish_integrity adr0121_reserved_subjects cors_registry_2236 event_data_bytes instance_pool_share_2891 native_late_success_1407 oss2_discovery_fixes oss2_discovery_truthfulness public_text_425 script_produces_default_2201"
  "static_guards build_info_478"
)

# grep that fails only on an error (exit 2+), not on no match (exit 1).
g() { grep "$@" || [ $? -eq 1 ]; }
# A file in a dir under $tests that has no main.rs is a shared helper module, not a test binary.
is_helper() {
  local rel="${1#"$tests"/}" d
  case "$rel" in */*) d="${rel%%/*}"; [ ! -f "$tests/$d/main.rs" ] ;; *) return 1 ;; esac
}

# True when the table runs module $2 of binary $1 (a whole binary covers every module).
covered() {
  local e w
  case " ${WHOLE[*]} " in *" $1 "*) return 0 ;; esac
  for e in "${PARTIAL[@]}"; do
    read -r -a w <<< "$e"
    [ "${w[0]}" = "$1" ] || continue
    case " ${w[*]:1} " in *" $2 "*) return 0 ;; esac
  done
  return 1
}
# Prints "binary::module" for each file that mentions otel, or that names a helper module (a file in
# a dir with no main.rs) that does, and that the table does not run. Same text search the table was
# derived from: grep, not rg, because the CI runner image has no ripgrep.
unselected() {
  local f u m files users stems="" mainf d n names b e w
  files=$(g -rliI --include='*.rs' otel "$tests") || return 2
  while IFS= read -r f; do
    [ -n "$f" ] && is_helper "$f" && stems+=" $(basename "$f" .rs)"
  done <<< "$files"
  # an item main.rs defines over an otel helper is an otel helper itself, so a module naming it is a user
  for mainf in "$tests"/*/main.rs; do
    [ -f "$mainf" ] || continue
    d="$(dirname "$mainf")"; b="$(basename "$d")"
    # shellcheck disable=SC2086  # stems are plain identifiers
    names=$(main_otel_names "$mainf" $stems) || return 2
    for n in $names; do
      users=$(g -rlwIF --include='*.rs' -e "$n" "$d") || return 2
      while IFS= read -r u; do
        [ -n "$u" ] || continue
        [ "$(basename "$u")" = main.rs ] || unselected_one "$u"
      done <<< "$users"
    done
  done
  # a module that uses a tabled module of its binary reads what that module reads
  for e in "${PARTIAL[@]}"; do
    read -r -a w <<< "$e"
    for m in "${w[@]:1}"; do
      [ -f "$tests/${w[0]}/$m.rs" ] || continue
      users=$(g -rlwIF --include='*.rs' -e "$m" "$tests/${w[0]}") || return 2
      while IFS= read -r u; do
        [ -n "$u" ] || continue
        [ "$(basename "$u")" = main.rs ] || [ "$u" = "$tests/${w[0]}/$m.rs" ] || unselected_one "$u"
      done <<< "$users"
    done
  done
  unselected_otel_text
  unselected_openbao
}
# a module gated on openbao runs only here
unselected_openbao() {
  local f files
  files=$(g -rlIF --include='*.rs' 'feature = "openbao"' "$tests") || return 2
  while IFS= read -r f; do
    [ -z "$f" ] || is_helper "$f" || unselected_one "$f"
  done <<< "$files"
}
unselected_otel_text() {
  local f u m files users
  files=$(g -rliI --include='*.rs' otel "$tests") || return 2
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    if is_helper "$f"; then
      m="$(basename "$f" .rs)"
      users=$(g -rlwIF --include='*.rs' -e "$m" "$tests") || return 2
      while IFS= read -r u; do
        [ -n "$u" ] || continue
        # a binary's main.rs only declares the helper for its modules; the modules are what use it
        is_helper "$u" || [ "$(basename "$u")" = main.rs ] || unselected_one "$u"
      done <<< "$users"
    else
      unselected_one "$f"
    fi
  done <<< "$files"
}
# Prints the names of the items a binary's main.rs defines over an otel helper (or otel itself), and
# of every item that in turn uses one of those names: a module naming any of them reads the feature
# through main.rs. Args: main.rs, then the otel helper module stems.
main_otel_names() {
  python3 - "$@" <<'PY'
import re, sys
main, stems = sys.argv[1], sys.argv[2:]
chunks, cur, depth, prev_end = [], [], 0, True
for line in open(main, encoding="utf-8", errors="replace").read().split("\n"):
    code = re.sub(r"//.*", "", line).rstrip()
    if not code.strip():
        cur.append(line)
        continue
    if cur and line[0] not in " \t" and depth == 0 and prev_end and any(c.strip() for c in cur):
        chunks.append("\n".join(cur))
        cur = []
    cur.append(line)
    depth += code.count("{") - code.count("}")
    prev_end = depth == 0 and (code.endswith((";", "}")) or code.lstrip().startswith("#!["))
chunks.append("\n".join(cur))
kw = r"(?:pub(?:\([^)]*\))?\s+)?(?:(?:unsafe|async|const|extern\s+\"C\")\s+)*"
def names(chunk):
    out = []
    code = "\n".join(re.sub(r"//.*", "", l) for l in chunk.split("\n"))
    m = re.search(r"^\s*" + kw + r"(?:fn|const|static|struct|enum|type|mod|trait|union)\s+([A-Za-z_]\w*)", code, re.M)
    if m: out.append(m.group(1))
    m = re.search(r"macro_rules!\s*([A-Za-z_]\w*)", code)
    if m: out.append(m.group(1))
    m = re.search(r"^\s*" + kw + r"use\s+([^;]*);", code, re.M | re.S)
    if m:
        body = m.group(1)
        for a in re.findall(r"\bas\s+([A-Za-z_]\w*)", body): out.append(a)
        inner = re.search(r"\{([^}]*)\}", body)
        for part in (inner.group(1).split(",") if inner else [body]):
            part = re.sub(r"\bas\s+\w+", "", part).strip()
            if part: out.append(re.split(r"::", part)[-1].strip())
    return [n for n in out if re.fullmatch(r"[A-Za-z_]\w*", n) and n not in ("self", "crate", "super")]
tokens = set(stems)
found = set()
def uses(chunk):
    if re.search("otel", chunk, re.I): return True
    return any(re.search(r"\b" + re.escape(x) + r"\b", chunk) for x in tokens | found)
changed = True
while changed:
    changed = False
    for c in chunks:
        if uses(c):
            for n in names(c):
                if n not in found:
                    found.add(n); changed = True
print("\n".join(sorted(found)))
PY
}

unselected_one() {
  local rel="${1#"$tests"/}" b m
  case "$rel" in
    */*) b="${rel%%/*}"; m="${rel#*/}"; m="${m%%/*}"; m="${m%.rs}" ;;
    *) b="${rel%.rs}"; m=main ;;
  esac
  [ "$m" = main ] && { case " ${WHOLE[*]} " in *" $b "*) return 0 ;; esac; echo "$b::(binary)"; return 0; }
  covered "$b" "$m" || echo "$b::$m"
}

# The selection, one line per `cargo test --test`: "binary" (whole) or "binary module..." (filtered).
select_integration() {
  [ -d "$tests" ] || { echo "otel-tests: $tests is not a directory" >&2; return 2; }
  local b e m w known=" ${WHOLE[*]} " rc=0
  for b in "${WHOLE[@]}"; do
    [ -f "$tests/$b/main.rs" ] || { echo "otel-tests: $b is in WHOLE but $tests/$b/main.rs is gone" >&2; rc=2; continue; }
    echo "$b"
  done
  for e in "${PARTIAL[@]}"; do
    read -r -a w <<< "$e"
    b="${w[0]}"
    known+="$b "
    [ -f "$tests/$b/main.rs" ] || { echo "otel-tests: $b is in PARTIAL but $tests/$b/main.rs is gone" >&2; rc=2; continue; }
    for m in "${w[@]:1}"; do
      [ -f "$tests/$b/$m.rs" ] || { echo "otel-tests: module $b::$m is in PARTIAL but $tests/$b/$m.rs is gone" >&2; rc=2; }
    done
    echo "$e"
  done
  # a new ADR-0100 binary is a telemetry test: it must be named in WHOLE
  for f in "$tests"/adr0100_*.rs "$tests"/adr0100_*/main.rs; do
    [ -e "$f" ] || continue
    b="$(basename "$f" .rs)"; [ "$b" = main ] && b="$(basename "$(dirname "$f")")"
    case " ${WHOLE[*]} " in *" $b "*) ;; *) echo "otel-tests: $b is an adr0100_* binary the WHOLE table does not name" >&2; rc=2 ;; esac
  done
  # a module that mentions otel or gates on openbao must be run, so the table may not drop it
  local miss
  miss=$(unselected | sort -u) || rc=2
  if [ -n "$miss" ]; then
    # shellcheck disable=SC2086  # one binary::module per line, none with spaces
    printf 'otel-tests: %s mentions otel or gates on openbao but the table does not run it\n' $miss >&2
    rc=2
  fi
  return "$rc"
}

if [ "${1:-}" = --list-integration ]; then select_integration || exit 2; exit 0; fi

export RESTACT_REQUIRE_JS=1
sel=$(select_integration) || { echo "otel-tests: the integration selection is stale" >&2; exit 2; }
[ -n "$sel" ] || { echo "otel-tests: the integration selection is empty" >&2; exit 2; }
targets=$(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
for p in json.load(sys.stdin)["packages"]:
    if p["name"] == "restactd":
        for t in p["targets"]:
            if "test" in t["kind"]:
                print(t["name"])
')
rest=(); ser=(); four=(); filtered=()
while IFS= read -r line; do
  b="${line%% *}"
  case $'\n'"$targets"$'\n' in
    *$'\n'"$b"$'\n'*) ;;
    *) echo "otel-tests: $b is selected but is not a cargo test target" >&2; exit 2 ;;
  esac
  case "$line" in *" "*) filtered+=("$line"); continue ;; esac
  case " ${SERIAL[*]} " in *" $b "*) ser+=(--test "$b"); continue ;; esac
  case " ${FOUR[*]} " in *" $b "*) four+=(--test "$b"); continue ;; esac
  rest+=(--test "$b")
done <<< "$sel"

list() { cargo test -p restactd "$@" --lib -- --list | sed -n 's/: test$//p' | sort; }
off=$(list)
on=$(list --features otel,openbao)
only=$(comm -13 <(printf '%s\n' "$off") <(printf '%s\n' "$on"))
[ -n "$only" ] || { echo "otel-tests: no lib test is feature-only; the features gate nothing or the listing broke" >&2; exit 2; }
echo "feature-only lib tests: $(echo "$only" | wc -l | tr -d ' ')"
echo "otel integration binaries: $(echo "$sel" | wc -l | tr -d ' ')"

rc=0
run() { echo "==> $*"; "$@" || rc=$?; }
# shellcheck disable=SC2086  # $only is one test path per line, none with spaces
run cargo test -p restactd --features otel,openbao --no-fail-fast --lib -- telemetry:: spans_tests:: $only
[ "${#rest[@]}" -eq 0 ] || run cargo test -p restactd --features otel,openbao --no-fail-fast "${rest[@]}"
[ "${#ser[@]}" -eq 0 ] || run cargo test -p restactd --features otel,openbao --no-fail-fast "${ser[@]}" -- --test-threads=1
[ "${#four[@]}" -eq 0 ] || run cargo test -p restactd --features otel,openbao --no-fail-fast "${four[@]}" -- --test-threads=4
# a filter applies to every selected target, so each filtered binary is its own run; `module::` is a
# path prefix, so a module name that prefixes another's does not select it
for line in "${filtered[@]}"; do
  read -r -a w <<< "$line"
  f=(); for m in "${w[@]:1}"; do f+=("$m::"); done
  run cargo test -p restactd --features otel,openbao --no-fail-fast --test "${w[0]}" -- "${f[@]}"
done
exit "$rc"
