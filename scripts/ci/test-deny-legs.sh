#!/usr/bin/env bash
# Self-test of check-deny-legs.py: a matching pair passes, and each way the Makefile and the
# supply-chain job can disagree fails with rc 1 and names the leg.
set -u
cd "$(dirname "$0")/../.." || exit 2
G=scripts/ci/check-deny-legs.py
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
t=$(mktemp -d "${TMPDIR:-/tmp}/test-deny-legs.XXXXXX"); trap 'rm -rf "$t"' EXIT

# expect NAME WANT-RC STDERR-PATTERN MAKEFILE CI
expect() {
  out=$(python3 -I "$G" "$4" "$5" 2>&1); rc=$?
  if [ "$rc" != "$2" ]; then bad "$1: rc $rc, want $2"; return; fi
  if [ -n "$3" ] && ! grep -qF -- "$3" <<<"$out"; then bad "$1: output lacks '$3'"; return; fi
  ok "$1 (rc $rc)"
}

cat > "$t/Makefile" <<'MK'
WR := examples/wasm-runner/Cargo.toml
.PHONY: deny
deny:
	cargo deny --locked check
	cargo deny --manifest-path $(WR) --target wasm32-wasip2 --config deny.toml check  # trailing note
	cargo deny --manifest-path other/Cargo.toml --config deny.toml check
MK
ci() { # file, then the run: lines of the supply-chain job
  f=$1; shift
  { printf 'jobs:\n  other:\n    steps:\n      - run: cargo deny --manifest-path only/here/Cargo.toml check\n  supply-chain:\n    steps:\n'
    for r in "$@"; do printf '      - name: leg\n        run: |\n          %s\n' "$r"; done; } > "$f"
}
W='cargo deny --manifest-path examples/wasm-runner/Cargo.toml --target wasm32-wasip2 --config deny.toml check'
O='cargo deny --manifest-path other/Cargo.toml --config deny.toml check'
L='cargo deny --locked check'

ci "$t/ok.yml" "$L" "$W" "$O"
expect "matching pair" 0 "ok" "$t/Makefile" "$t/ok.yml"

ci "$t/reordered.yml" "$O" "cargo deny   --config deny.toml --target wasm32-wasip2 --manifest-path examples/wasm-runner/Cargo.toml   check" "cargo deny check --locked"
expect "flag order and spacing do not matter" 0 "ok" "$t/Makefile" "$t/reordered.yml"

ci "$t/missing.yml" "$L" "$O"
expect "a Makefile leg missing from CI" 1 "wasm32-wasip2" "$t/Makefile" "$t/missing.yml"

ci "$t/notarget.yml" "$L" "cargo deny --manifest-path examples/wasm-runner/Cargo.toml --config deny.toml check" "$O"
expect "a leg with its target dropped" 1 "not in the Makefile" "$t/Makefile" "$t/notarget.yml"

ci "$t/extra.yml" "$L" "$W" "$O" "cargo deny --manifest-path extra/Cargo.toml check"
expect "a CI leg the Makefile lacks" 1 "extra/Cargo.toml" "$t/Makefile" "$t/extra.yml"

# A leg named only in a comment or a step name is not a leg.
{ printf 'jobs:\n  supply-chain:\n    steps:\n      - name: %s\n        run: |\n          # %s\n          %s\n          %s\n          %s\n' "$W" "$W" "$L" "$O" "echo skipped"; } > "$t/comment.yml"
expect "a leg only in a name or comment" 1 "wasm32-wasip2" "$t/Makefile" "$t/comment.yml"

# A leg in another job does not count.
{ printf 'jobs:\n  elsewhere:\n    steps:\n      - run: %s\n' "$W"; tail -n +2 "$t/missing.yml"; } > "$t/other-job.yml"
expect "a leg in another job" 1 "wasm32-wasip2" "$t/Makefile" "$t/other-job.yml"

# A line-continued invocation counts.
ci "$t/cont.yml" "$L" "cargo deny --manifest-path examples/wasm-runner/Cargo.toml \\
            --target wasm32-wasip2 --config deny.toml check" "$O"
expect "a backslash-continued leg" 0 "ok" "$t/Makefile" "$t/cont.yml"

# The guard fails closed (rc 2) instead of passing on nothing to compare.
sed 's/^  supply-chain:/  renamed:/' "$t/ok.yml" > "$t/renamed.yml"
expect "a renamed supply-chain job" 2 "no jobs.supply-chain.steps" "$t/Makefile" "$t/renamed.yml"

printf 'jobs:\n  other:\n    steps:\n      - run: echo hi\n' > "$t/nojob.yml"
expect "no supply-chain job at all" 2 "no jobs.supply-chain.steps" "$t/Makefile" "$t/nojob.yml"

printf '.PHONY: deny\ndeny:\n\techo nothing to audit\n' > "$t/Makefile.nodeny"
expect "a deny recipe with no cargo deny line" 2 "has no cargo deny line" "$t/Makefile.nodeny" "$t/ok.yml"

# Neither side runs anything: still refused, not "ok (0 legs)".
printf 'jobs:\n  supply-chain:\n    steps: []\n' > "$t/empty.yml"
expect "no legs on either side" 2 "has no cargo deny line" "$t/Makefile.nodeny" "$t/empty.yml"

# An empty steps list reports every Makefile leg as missing.
expect "an empty supply-chain steps list" 1 "wasm32-wasip2" "$t/Makefile" "$t/empty.yml"

exit "$fail"
