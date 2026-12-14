#!/usr/bin/env bash
# Assertion floors for the black-box suites: scripts/ci/suite-floors.txt records, per suite, how many assertion
# sites the script holds, and this check fails when a suite holds fewer, when a suite has no floor, or when a floor
# names a suite that is gone. Folding suites together keeps every cell only if the cells are still there; a lowered
# floor is a visible line in review, never a silent drop.
#
# A site is a call of an assertion helper in command position, in any syntactic form (line start, after && || ; |,
# after then/do/else, as a case arm). The helpers are derived per suite: ok and bad, plus every function whose body
# calls a helper, transitively (body, nbody, chk, want_sub, a cell matrix, ...). Quoted text, comments and heredocs
# are ignored, and a function's own "name()" header is not a call. Calls inside a helper's body count too (a constant
# per helper). Counting is textual, so it needs no host and no build and takes about a second per suite.
#
#   check-suite-floors.sh            check the repository (the suites are scripts/*-test.sh and scripts/spike-smoke.sh)
#   check-suite-floors.sh --update   raise floors to the current counts and add floors for new suites; never lowers or
#                                    drops a line (lower one by editing the file)
#   check-suite-floors.sh --prune    with --update: also drop the floor of a suite whose script is gone
#   check-suite-floors.sh --count F  print the site count of one script
#   check-suite-floors.sh --root DIR check the tree under DIR (the self-test's fixtures)
set -u
export LC_ALL=C
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
mode=check; prune=0
while [ $# -gt 0 ]; do
  case "$1" in
    --update) mode=update ;;
    --prune) prune=1 ;;
    --count) mode=count; target="${2:?--count needs a file}"; shift ;;
    --root) ROOT="${2:?--root needs a directory}"; shift ;;
    *) echo "usage: $0 [--update [--prune] | --count FILE | --root DIR]" >&2; exit 2 ;;
  esac
  shift
done
FLOORS="$ROOT/scripts/ci/suite-floors.txt"

# Suites whose verdict is another tool's exit code, not assertion helpers, have no floor.
UNCOUNTED="conformance-test.sh sdk-http-world-test.sh js-runner-repro-test.sh quickjs-upstream-test.sh check-verb-types-test.sh postgres-test.sh"

count_sites() { # count_sites FILE: the number of helper call sites, or nothing on a read error
  [ -r "$1" ] || return 1
  awk '
    # pass 1: drop quoted text, comments and heredoc bodies, across lines
    function clean(raw,   o, i, n, c) {
      o = ""; n = length(raw)
      for (i = 1; i <= n; i++) {
        c = substr(raw, i, 1)
        if (q == "d") { if (c == "\\") i++; else if (c == "\"") { q = ""; o = o "\"\"" } ; continue }
        if (q == "s") { if (c == "\047") { q = ""; o = o "\047\047" } ; continue }
        if (c == "\\") { i++; o = o " "; continue }
        if (c == "\"") { q = "d"; continue }
        if (c == "\047") { q = "s"; continue }
        if (c == "#" && (i == 1 || substr(raw, i - 1, 1) ~ /[ \t;]/)) break
        o = o c
      }
      return o
    }
    function trim(s) { sub(/^[ \t]+/, "", s); sub(/[ \t]+$/, "", s); return s }
    # the first word of each command segment in s, one per line
    function firsts(s,   t, n, k, a, w, out) {
      t = s
      gsub(/[A-Za-z_][A-Za-z0-9_]*[ \t]*\(\)/, " ", t)
      gsub(/;;|;|&&|\|\||\||\(|\)|[{}]|&|\140/, "\n", t)
      n = split(t, a, "\n"); out = ""
      for (k = 1; k <= n; k++) {
        w = trim(a[k])
        while (w ~ /^(if|then|do|else|elif|while|until|time|!)([ \t]|$)/) { sub(/^(if|then|do|else|elif|while|until|time|!)[ \t]*/, "", w) }
        if (match(w, /^[A-Za-z_][A-Za-z0-9_]*/) && (RLENGTH == length(w) || substr(w, RLENGTH + 1, 1) ~ /[ \t]/)) out = out substr(w, 1, RLENGTH) "\n"
      }
      return out
    }
    function calls(s,   n, k, a, c) {
      n = split(firsts(s), a, "\n"); c = 0
      for (k = 1; k <= n; k++) if (a[k] in S) c++
      return c
    }
    {
      raw = $0
      if (hd != "") { if (trim(raw) == hd) hd = ""; L[NR] = ""; next }
      L[NR] = clean(raw)
      if (q == "" && raw !~ /<<</ && match(raw, /<<-?[ \t]*["\047]?[A-Za-z_][A-Za-z0-9_]*/)) {
        hd = substr(raw, RSTART, RLENGTH); sub(/^<<-?[ \t]*["\047]?/, "", hd)
      }
    }
    END {
      nfn = 0
      for (i = 1; i <= NR; i++) {
        if (match(L[i], /^[ \t]*[A-Za-z_][A-Za-z0-9_]*[ \t]*\(\)[ \t]*[{]?/)) {
          hdr = substr(L[i], 1, RLENGTH); name = hdr; sub(/^[ \t]*/, "", name); sub(/[ \t]*\(\).*$/, "", name)
          indent = match(hdr, /[^ \t]/) - 1; rest = substr(L[i], RLENGTH + 1)
          body = rest
          if (rest !~ /[}][ \t]*$/ || rest ~ /^[ \t]*$/) {
            for (j = i + 1; j <= NR; j++) {
              if (L[j] ~ /^[ \t]*[}][ \t]*$/ && match(L[j], /[^ \t]/) - 1 == indent) break
              body = body "\n" L[j]
            }
          }
          fn[++nfn] = name; fb[nfn] = body
        }
      }
      S["ok"] = 1; S["bad"] = 1; changed = 1
      while (changed) {
        changed = 0
        for (k = 1; k <= nfn; k++) if (!(fn[k] in S) && calls(fb[k]) > 0) { S[fn[k]] = 1; changed = 1 }
      }
      total = 0
      for (i = 1; i <= NR; i++) total += calls(L[i])
      print total
    }
  ' "$1"
}

suites() { # the suites, one basename per line
  local f b
  for f in "$ROOT"/scripts/*-test.sh "$ROOT"/scripts/spike-smoke.sh; do
    [ -f "$f" ] || continue
    b="$(basename "$f")"
    case " $UNCOUNTED " in *" $b "*) continue ;; esac
    echo "$b"
  done
}

numeric() { case "$1" in ''|*[!0-9]*) return 1 ;; *) return 0 ;; esac; }

if [ "$mode" = count ]; then count_sites "$target"; exit $?; fi

floor_of() { awk -v s="$1" '$1 == s { print $2 }' "$FLOORS" 2>/dev/null; }

if [ "$mode" = update ]; then
  tmp="$(mktemp "${TMPDIR:-/tmp}/suite-floors.XXXXXX")" || exit 2
  rc=0
  declare -A seen=()
  {
    echo "# Assertion-site floors per black-box suite (scripts/ci/check-suite-floors.sh): a suite may not hold fewer."
    echo "# Regenerate with scripts/ci/check-suite-floors.sh --update (raises, never lowers or drops); lower a line only on purpose."
    for s in $(suites); do
      n="$(count_sites "$ROOT/scripts/$s")"; old="$(floor_of "$s")"; seen[$s]=1
      if ! numeric "$n" || [ "$n" -eq 0 ]; then echo "error: scripts/$s counted no assertion sites ('$n'); fix the guard or add it to UNCOUNTED" >&2; rc=1; n="$old"; fi
      if numeric "$old" && numeric "$n" && [ "$old" -gt "$n" ]; then n="$old"; fi
      [ -n "$n" ] && echo "$s $n"
    done
    if [ -f "$FLOORS" ]; then
      while read -r s n; do
        case "$s" in ''|'#'*) continue ;; esac
        [ -n "${seen[$s]:-}" ] && continue
        if [ "$prune" -eq 1 ] && [ ! -f "$ROOT/scripts/$s" ]; then echo "pruned the floor of $s" >&2; continue; fi
        echo "$s $n"
      done <"$FLOORS"
    fi
  } >"$tmp"
  if [ "$rc" -ne 0 ]; then rm -f "$tmp"; exit "$rc"; fi
  mv "$tmp" "$FLOORS"; echo "wrote $FLOORS"; exit 0
fi

[ -f "$FLOORS" ] || { echo "FAIL: $FLOORS is missing (run $0 --update)"; exit 1; }
rc=0
for s in $(suites); do
  got="$(count_sites "$ROOT/scripts/$s")"
  if ! numeric "$got"; then echo "FAIL: scripts/$s: the assertion count is '$got', not a number (the guard could not read it)"; rc=1; continue; fi
  want="$(floor_of "$s")"
  if [ -z "$want" ]; then
    echo "FAIL: scripts/$s has no floor in scripts/ci/suite-floors.txt. Add the line '$s $got' (or run scripts/ci/check-suite-floors.sh --update) and commit it with the suite."
    rc=1; continue
  fi
  if ! numeric "$want"; then echo "FAIL: scripts/ci/suite-floors.txt: the floor of $s is '$want', not a number"; rc=1; continue; fi
  if [ "$got" -lt "$want" ]; then echo "FAIL: scripts/$s holds $got assertion sites, its floor is $want (a consolidation dropped cells)"; rc=1; fi
done
while read -r s n; do
  case "$s" in ''|'#'*) continue ;; esac
  [ -f "$ROOT/scripts/$s" ] || { echo "FAIL: suite-floors.txt names scripts/$s, which no longer exists (remove its line on purpose, or run --update --prune)"; rc=1; }
done <"$FLOORS"
[ "$rc" -eq 0 ] && echo "check-suite-floors: ok ($(suites | wc -l | tr -d ' ') suites)"
exit "$rc"
