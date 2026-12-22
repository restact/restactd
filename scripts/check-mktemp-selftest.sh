#!/usr/bin/env bash
# Selftest for scripts/check-mktemp.sh (restact#946): each bare mktemp form fires, a templated call,
# a -p call, a comment and a prose mention do not.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-mktemp-selftest.XXXXXX")" || exit 2
trap 'rm -rf "$tmp"' EXIT
fail=0
expect() { # NAME WANT(fire|clean) LINE
  printf '#!/bin/sh\n%s\n' "$3" >"$tmp/$1.sh"
  local rc; "$here/check-mktemp.sh" "$tmp/$1.sh" >/dev/null 2>&1; rc=$?
  case "$2:$rc" in fire:1 | clean:0) echo "ok   $1 ($2)" ;; *) echo "FAIL $1: want $2, got rc $rc"; fail=1 ;; esac
}
expect bare-dir fire 't="$(mktemp -d)"'
expect bare-file fire 'f=$(mktemp)'
expect bare-u fire 'x=$(mktemp -u); y=1'
expect bare-end fire 'mktemp -d'
expect bare-pipe fire 'mktemp | cat'
expect bare-backtick fire 't=`mktemp -d`'
expect bare-yaml fire '          tmp="$(mktemp -d)"'
expect templated clean 't="$(mktemp -d "${TMPDIR:-/tmp}/x.XXXXXX")"'
expect templated-file clean 'f=$(mktemp "$D/out.XXXXXX")'
expect p-dir clean 'p="$(mktemp -p "$VOL" .probe.XXXXXX)"'
expect comment clean '  # default: mktemp -d, which is removed'
expect prose clean 'for t in bash mktemp mv; do :; done'
expect other-word clean 'mktemp_dir=1'
# The real tree is clean.
if "$here/check-mktemp.sh" >/dev/null; then echo "ok   the repository has no bare mktemp"; else echo "FAIL the repository has a bare mktemp"; fail=1; fi
exit $fail
