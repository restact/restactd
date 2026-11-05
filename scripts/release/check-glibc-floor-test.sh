#!/usr/bin/env bash
# T6 tests for scripts/release/check-glibc-floor.sh (red until it exists).
# Contract: check-glibc-floor.sh [--max X.Y] ELF... ; default max 2.28; exit 0 when no GLIBC_x.y symbol
# `--target <triple>`: a *-apple-darwin triple exits 0 at once (the check is Linux-ELF only), even for a non-ELF file.
# version needed by any ELF exceeds the max; otherwise non-zero with a message naming the file and the
# offending GLIBC_ version. A missing/non-ELF argument or no argument is non-zero too.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
CHK="$here/check-glibc-floor.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-glibc-floor-test.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

if [ ! -f "$CHK" ]; then bad "scripts/release/check-glibc-floor.sh exists"; echo "check-glibc-floor-test: FAIL"; exit 1; fi
printf 'macho\n' >"$tmp/m"
if bash "$CHK" --target aarch64-apple-darwin "$tmp/m" >/dev/null 2>&1; then ok "a darwin target skips the check"; else bad "--target aarch64-apple-darwin must exit 0 without inspecting"; fi
if ! command -v cc >/dev/null 2>&1 || ! command -v readelf >/dev/null 2>&1; then echo "SKIP - cc/readelf not available; cannot build ELF fixtures"; exit 0; fi

case "$(uname -m)" in x86_64) old=2.2.5 ;; aarch64) old=2.17 ;; *) echo "SKIP - unsupported arch for the old-symbol fixture"; exit 0 ;; esac
# low: no libc startup (modern glibc's __libc_start_main is GLIBC_2.34), one symbol pinned to the oldest version
cat >"$tmp/low.c" <<C
#include <stdio.h>
__asm__(".symver puts,puts@GLIBC_$old");
void _start(void) { puts("x"); for (;;) {} }
C
cc -nostartfiles -o "$tmp/low" "$tmp/low.c" 2>"$tmp/cc1.log" || { echo "SKIP - cannot build low fixture: $(tail -1 "$tmp/cc1.log")"; exit 0; }
# high: pthread_create resolves to GLIBC_2.34 on glibc >= 2.34
printf '#include <pthread.h>\nstatic void *f(void *a){return a;}\nint main(void){pthread_t t; pthread_create(&t,0,f,0); return 0;}\n' >"$tmp/high.c"
cc -o "$tmp/high" "$tmp/high.c" -lpthread 2>"$tmp/cc2.log" || { echo "SKIP - cannot build high fixture"; exit 0; }
need="$(readelf -V "$tmp/high" | grep -o 'GLIBC_2\.[0-9]*' | sort -uV | tail -1)"
case "$need" in GLIBC_2.2[89]|GLIBC_2.[3-9]*) ;; *) echo "SKIP - build host glibc too old to make a >2.28 fixture ($need)"; exit 0 ;; esac
readelf -V "$tmp/low" | grep -o 'GLIBC_2\.[0-9.]*' | sort -uV | tail -1 | grep -qE 'GLIBC_2\.(2\.5|1[0-7]|[0-9])$|GLIBC_2\.2[0-8]$' || { echo "SKIP - low fixture needs a newer symbol than intended"; exit 0; }

if bash "$CHK" "$tmp/low" >"$tmp/o1" 2>&1; then ok "an ELF needing at most GLIBC_2.28 passes"; else bad "low ELF refused: $(cat "$tmp/o1")"; fi
if bash "$CHK" "$tmp/high" >"$tmp/o2" 2>&1; then bad "an ELF needing $need must be refused"; else ok "an ELF needing $need is refused"; fi
grep -q "GLIBC_2\.[3-9][0-9]" "$tmp/o2" && ok "the refusal names the offending GLIBC_ version" || bad "refusal does not name the version: $(cat "$tmp/o2")"
grep -q "high" "$tmp/o2" && ok "the refusal names the file" || bad "refusal does not name the file"
if bash "$CHK" "$tmp/low" "$tmp/high" >/dev/null 2>&1; then bad "one bad ELF among several must fail the run"; else ok "any bad ELF among several fails the run"; fi
if bash "$CHK" --max 2.99 "$tmp/high" >/dev/null 2>&1; then ok "--max 2.99 lets the high fixture pass"; else bad "--max is not honoured"; fi
printf 'not an elf\n' >"$tmp/txt"
if bash "$CHK" "$tmp/txt" >/dev/null 2>&1; then bad "a non-ELF file must be refused"; else ok "a non-ELF file is refused"; fi
if bash "$CHK" "$tmp/nope" >/dev/null 2>&1; then bad "a missing file must be refused"; else ok "a missing file is refused"; fi
if bash "$CHK" >/dev/null 2>&1; then bad "no arguments must be refused"; else ok "no arguments is refused"; fi
[ "$fail" = 0 ] && echo "check-glibc-floor-test: PASS" || { echo "check-glibc-floor-test: FAIL"; exit 1; }
