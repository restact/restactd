#!/usr/bin/env bash
# Tests for scripts/release/check-calibrated-pair.sh.
#
# Contract pinned here:
#   check-calibrated-pair.sh --sums FILE --results FILE [--warn]
#   Match: one line naming the pair on stdout, exit 0.
#   A differing compiler or runner: exit 1, `::error::` naming the file and both hashes; with --warn
#   `::warning::` and exit 0. Malformed input (a missing file, a missing wasm line, a hash that is not
#   64 lowercase hex, results without pair_sha256) and a usage error exit 2, --warn included.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/check-calibrated-pair-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

S="$HERE/check-calibrated-pair.sh"
if [ ! -x "$S" ]; then
  bad "scripts/release/check-calibrated-pair.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

C="$(printf 'a%.0s' $(seq 1 64))"; R="$(printf 'b%.0s' $(seq 1 64))"
C2="$(printf 'c%.0s' $(seq 1 64))"; R2="$(printf 'd%.0s' $(seq 1 64))"

sums() { # sums FILE COMPILER RUNNER : a release SHA256SUMS (three lines, as the build writes it)
  printf '%s  wasm-runner.json\n%s  wasm_compiler.wasm\n%s  wasm_runner.wasm\n' "$(printf 'e%.0s' $(seq 1 64))" "$2" "$3" > "$1"
}
results() { # results FILE COMPILER RUNNER : the parts of results.json the check reads, plus a decoy block
  printf '{"pair_sha256": {"compiler": "%s", "runner": "%s"}, "local_build_sha256": {"compiler": "%s", "runner": "%s"}}\n' "$2" "$3" "$C2" "$R2" > "$1"
}
run() { # run ARGS... -> OUT ERR RC
  OUT="$("$S" "$@" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
}
has() { printf '%s\n%s' "$OUT" "$ERR" | grep -qF -- "$1"; }
cell() { # cell DESC WANT_RC [WORD...] : after run, check the exit code and that every WORD appears
  local desc="$1" want="$2"; shift 2
  local w miss=""
  for w in "$@"; do has "$w" || miss="$miss [$w]"; done
  if [ "$RC" -eq "$want" ] && [ -z "$miss" ]; then ok "$desc"
  else bad "$desc" "rc=$RC (want $want) missing:$miss stdout=[$OUT] stderr=[$ERR]"; fi
}

sums "$TMP/s" "$C" "$R"; results "$TMP/r" "$C" "$R"

run --sums "$TMP/s" --results "$TMP/r"
cell "a matching pair exits 0 and names the pair" 0 "wasm_compiler.wasm" "wasm_runner.wasm"
if [ -z "$ERR" ]; then ok "a match writes nothing to stderr"; else bad "a match writes nothing to stderr" "[$ERR]"; fi

sums "$TMP/s-c" "$C2" "$R"
run --sums "$TMP/s-c" --results "$TMP/r"
cell "a differing compiler exits 1 with ::error:: naming the compiler and both hashes" 1 "::error::" "wasm_compiler.wasm" "$C2" "$C" "releasing.md#the-wasm-runner-calibration"
if has "wasm_runner.wasm differs"; then bad "a differing compiler does not blame the runner"; else ok "a differing compiler does not blame the runner"; fi

sums "$TMP/s-r" "$C" "$R2"
run --sums "$TMP/s-r" --results "$TMP/r"
cell "a differing runner exits 1 with ::error:: naming the runner and both hashes" 1 "::error::" "wasm_runner.wasm" "$R2" "$R"

sums "$TMP/s-both" "$C2" "$R2"
run --sums "$TMP/s-both" --results "$TMP/r"
cell "both differing names both" 1 "wasm_compiler.wasm" "wasm_runner.wasm"

run --sums "$TMP/s-c" --results "$TMP/r" --warn
cell "--warn with a mismatch exits 0 with ::warning::" 0 "::warning::" "wasm_compiler.wasm" "$C2"
if has "::error::"; then bad "--warn emits no ::error::"; else ok "--warn emits no ::error::"; fi
run --warn --sums "$TMP/s" --results "$TMP/r"
cell "--warn with a match still exits 0 and names the pair" 0 "wasm_compiler.wasm"

# Malformed input: 2, with and without --warn.
malformed() { # malformed DESC ARGS...
  local desc="$1"; shift
  run "$@"; cell "$desc: exit 2" 2
  run "$@" --warn; cell "$desc: exit 2 with --warn" 2
}
malformed "missing sums file" --sums "$TMP/nope" --results "$TMP/r"
malformed "missing results file" --sums "$TMP/s" --results "$TMP/nope"
printf '%s  wasm_runner.wasm\n' "$R" > "$TMP/s-nocomp"
malformed "no wasm_compiler.wasm line" --sums "$TMP/s-nocomp" --results "$TMP/r"
printf '%s  wasm_compiler.wasm\n' "$C" > "$TMP/s-norun"
malformed "no wasm_runner.wasm line" --sums "$TMP/s-norun" --results "$TMP/r"
sums "$TMP/s-short" "${C:0:63}" "$R"
malformed "a sums hash of 63 hex" --sums "$TMP/s-short" --results "$TMP/r"
sums "$TMP/s-upper" "$(printf 'A%.0s' $(seq 1 64))" "$R"
malformed "an uppercase sums hash" --sums "$TMP/s-upper" --results "$TMP/r"
sums "$TMP/s-nonhex" "$(printf 'g%.0s' $(seq 1 64))" "$R"
malformed "a non-hex sums hash" --sums "$TMP/s-nonhex" --results "$TMP/r"
# Accepted input shapes: the `*` binary marker and CRLF line endings (a Windows-edited file).
printf '%s *wasm_compiler.wasm\n%s *wasm_runner.wasm\n' "$C" "$R" > "$TMP/s-star"
run --sums "$TMP/s-star" --results "$TMP/r"; cell "the * binary marker is accepted" 0 "wasm_compiler.wasm"
printf '%s  wasm_compiler.wasm\r\n%s  wasm_runner.wasm\r\n' "$C" "$R" > "$TMP/s-crlf"
run --sums "$TMP/s-crlf" --results "$TMP/r"; cell "CRLF line endings are accepted" 0 "wasm_compiler.wasm"
printf '%s  wasm_compiler.wasm\r\n%s  wasm_runner.wasm\r\n' "$C2" "$R" > "$TMP/s-crlf-bad"
run --sums "$TMP/s-crlf-bad" --results "$TMP/r"; cell "a CRLF mismatch still names the hashes without a stray CR" 1 "$C2"
if printf '%s' "$ERR$OUT" | grep -q "$(printf '\r')"; then bad "no CR reaches the message"; else ok "no CR reaches the message"; fi

# Ambiguous or unreadable input is malformed, not a last-one-wins.
printf '%s  wasm_compiler.wasm\n%s  wasm_compiler.wasm\n%s  wasm_runner.wasm\n' "$C2" "$C" "$R" > "$TMP/s-dupc"
malformed "a duplicate wasm_compiler.wasm line" --sums "$TMP/s-dupc" --results "$TMP/r"
printf '%s  wasm_compiler.wasm\n%s  wasm_runner.wasm\n%s  wasm_runner.wasm\n' "$C" "$R" "$R" > "$TMP/s-dupr"
malformed "a duplicate wasm_runner.wasm line, even with equal hashes" --sums "$TMP/s-dupr" --results "$TMP/r"
printf '\377\376 not utf-8\n%s  wasm_compiler.wasm\n%s  wasm_runner.wasm\n' "$C" "$R" > "$TMP/s-bin"
malformed "a sums file that is not UTF-8" --sums "$TMP/s-bin" --results "$TMP/r"
run --sums "$TMP/s-bin" --results "$TMP/r"
if printf '%s' "$ERR" | grep -q Traceback; then bad "a non-UTF-8 sums file gives no traceback" "[$ERR]"; elif [ "$(printf '%s\n' "$ERR" | wc -l)" -eq 1 ] && printf '%s' "$ERR" | grep -q '^check-calibrated-pair: '; then ok "a non-UTF-8 sums file gives one prefixed line"; else bad "a non-UTF-8 sums file gives one prefixed line" "[$ERR]"; fi
printf '\377\376' > "$TMP/r-bin"
malformed "a results file that is not UTF-8" --sums "$TMP/s" --results "$TMP/r-bin"

results "$TMP/r-short" "${C:0:63}" "$R"
malformed "a results hash of 63 hex" --sums "$TMP/s" --results "$TMP/r-short"
results "$TMP/r-upper" "$(printf 'A%.0s' $(seq 1 64))" "$R"
malformed "an uppercase results hash" --sums "$TMP/s" --results "$TMP/r-upper"
printf '{"local_build_sha256": {"compiler": "%s", "runner": "%s"}}\n' "$C" "$R" > "$TMP/r-nopair"
malformed "results without pair_sha256" --sums "$TMP/s" --results "$TMP/r-nopair"
printf '{"pair_sha256": {"compiler": "%s"}}\n' "$C" > "$TMP/r-norunner"
malformed "results pair_sha256 without a runner" --sums "$TMP/s" --results "$TMP/r-norunner"
printf 'not json' > "$TMP/r-junk"
malformed "results that is not JSON" --sums "$TMP/s" --results "$TMP/r-junk"

# Usage errors.
run --results "$TMP/r"; cell "no --sums: exit 2" 2
run --sums "$TMP/s"; cell "no --results: exit 2" 2
run --sums "$TMP/s" --results "$TMP/r" --bogus; cell "an unknown flag: exit 2" 2
run --sums; cell "--sums without a value: exit 2" 2

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
