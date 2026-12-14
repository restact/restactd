#!/usr/bin/env bash
# Assertion floors for the black-box suites: scripts/ci/suite-floors.txt records, per suite, how many assertion
# sites the script holds, and this check fails when a suite holds fewer, when a suite has no floor, or when a floor
# names a suite that is gone. Folding suites together keeps every cell only if the cells are still there; a lowered
# floor is a visible line in review, never a silent drop.
#
# A site is a call (at command position, or after && || ;) of the file's ok/bad helper or of any function that
# calls them, counted textually, so it needs no host and no build and runs in well under a second.
#
#   check-suite-floors.sh            check the repository (the suites are scripts/*-test.sh and scripts/spike-smoke.sh)
#   check-suite-floors.sh --update   rewrite scripts/ci/suite-floors.txt from the current counts (raises and adds floors;
#                                    it never lowers one: lower a floor by editing the file)
#   check-suite-floors.sh --count F  print the site count of one script
#   check-suite-floors.sh --root DIR check the tree under DIR (the self-test's fixtures)
set -u
export LC_ALL=C
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
mode=check
while [ $# -gt 0 ]; do
  case "$1" in
    --update) mode=update ;;
    --count) mode=count; target="${2:?--count needs a file}"; shift ;;
    --root) ROOT="${2:?--root needs a directory}"; shift ;;
    *) echo "usage: $0 [--update | --count FILE | --root DIR]" >&2; exit 2 ;;
  esac
  shift
done
FLOORS="$ROOT/scripts/ci/suite-floors.txt"

# Suites whose verdict is another tool's exit code, not ok/bad calls, have no floor.
UNCOUNTED="conformance-test.sh sdk-http-world-test.sh js-runner-repro-test.sh quickjs-upstream-test.sh check-verb-types-test.sh postgres-test.sh"

count_sites() { # count_sites FILE
  awk '
    function trim(s) { sub(/^[ \t]+/, "", s); return s }
    # sites(l): calls of S members in command position on one line
    function sites(l,   t, w, c, rest, p) {
      c = 0
      t = trim(l)
      while (t ~ /^(if|elif|while|until|then|do|else|!)[ \t]+/) sub(/^(if|elif|while|until|then|do|else|!)[ \t]+/, "", t)
      if (match(t, /^[A-Za-z_][A-Za-z0-9_]*/)) {
        w = substr(t, 1, RLENGTH)
        if ((w in S) && substr(t, RLENGTH + 1, 1) ~ /[ \t]/) c++
      }
      rest = t
      while (match(rest, /(&&|\|\||;)[ \t]*[A-Za-z_][A-Za-z0-9_]*[ \t]/)) {
        p = substr(rest, RSTART, RLENGTH); sub(/^(&&|\|\||;)[ \t]*/, "", p); sub(/[ \t]$/, "", p)
        if (p in S) c++
        rest = substr(rest, RSTART + RLENGTH)
      }
      return c
    }
    { line[NR] = $0 }
    END {
      nfn = 0; infn = 0; S["ok"] = 1; S["bad"] = 1
      for (i = 1; i <= NR; i++) {
        l = line[i]
        if (!infn) {
          if (match(l, /^[A-Za-z_][A-Za-z0-9_]*[ \t]*\(\)/)) {
            name = substr(l, 1, RLENGTH); sub(/[ \t]*\(\)$/, "", name)
            rest = substr(l, RLENGTH + 1)
            fn[++nfn] = name; body[nfn] = ""; defline[i] = 1
            if (rest ~ /\{.*\}[ \t]*(#.*)?$/) body[nfn] = rest; else infn = nfn
          }
        } else {
          if (l ~ /^\}/) { infn = 0; continue }
          body[infn] = body[infn] "\n" l
        }
      }
      changed = 1
      while (changed) {
        changed = 0
        for (k = 1; k <= nfn; k++) {
          if (fn[k] in S) continue
          n = split(body[k], bl, "\n")
          for (j = 1; j <= n; j++) if (sites(bl[j]) > 0) { S[fn[k]] = 1; changed = 1; break }
        }
      }
      total = 0
      for (i = 1; i <= NR; i++) {
        if (trim(line[i]) ~ /^#/) continue
        if (defline[i] && line[i] !~ /\{.*\}[ \t]*(#.*)?$/) continue
        total += sites(line[i])
      }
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

if [ "$mode" = count ]; then count_sites "$target"; exit 0; fi

floor_of() { awk -v s="$1" '$1 == s { print $2 }' "$FLOORS" 2>/dev/null; }

if [ "$mode" = update ]; then
  tmp="$(mktemp "${TMPDIR:-/tmp}/suite-floors.XXXXXX")" || exit 2
  {
    echo "# Assertion-site floors per black-box suite (scripts/ci/check-suite-floors.sh): a suite may not hold fewer."
    echo "# Regenerate with scripts/ci/check-suite-floors.sh --update (raises, never lowers); lower a line only on purpose."
    for s in $(suites); do
      n="$(count_sites "$ROOT/scripts/$s")"; old="$(floor_of "$s")"
      if [ -n "$old" ] && [ "$old" -gt "$n" ]; then n="$old"; fi
      echo "$s $n"
    done
  } >"$tmp"
  mv "$tmp" "$FLOORS"; echo "wrote $FLOORS"; exit 0
fi

[ -f "$FLOORS" ] || { echo "FAIL: $FLOORS is missing (run $0 --update)"; exit 1; }
rc=0
for s in $(suites); do
  want="$(floor_of "$s")"
  if [ -z "$want" ]; then echo "FAIL: scripts/$s has no floor in suite-floors.txt (run $0 --update)"; rc=1; continue; fi
  got="$(count_sites "$ROOT/scripts/$s")"
  if [ "$got" -lt "$want" ]; then echo "FAIL: scripts/$s holds $got assertion sites, its floor is $want (a consolidation dropped cells)"; rc=1; fi
done
while read -r s n; do
  case "$s" in ''|'#'*) continue ;; esac
  [ -f "$ROOT/scripts/$s" ] || { echo "FAIL: suite-floors.txt names scripts/$s, which no longer exists (remove its line on purpose)"; rc=1; }
done <"$FLOORS"
[ "$rc" -eq 0 ] && echo "check-suite-floors: ok ($(suites | wc -l | tr -d ' ') suites)"
exit "$rc"
