#!/usr/bin/env bash
# Offline self-test for scripts/ci/pull-image.sh and the Makefile recipe that runs what it prints.
# A fake docker on PATH records every call and answers from two files per case.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
pull="$here/pull-image.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-pull-image.XXXXXX")" || exit 2
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$pull" ] || { echo "FAIL - $pull is missing or not executable"; exit 1; }

# `image inspect REF` succeeds for a line of $FAKE/present. `pull REF` takes the n-th word after REF in $FAKE/plan on
# the n-th try (ok or fail, the last repeats; an unlisted ref fails), and prints progress to stdout as docker does.
mkdir -p "$tmp/bin"
cat > "$tmp/bin/docker" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "$FAKE/calls"
arg="${!#}"
case "$1" in
  image) grep -qxF -- "$arg" "$FAKE/present" ;;
  pull)
    echo "Pulling $arg ..."
    n=$(grep -cxF -- "pull $arg" "$FAKE/calls")
    read -ra plan < <(awk -v r="$arg" '$1 == r { $1 = ""; print }' "$FAKE/plan")
    [ "${#plan[@]}" -gt 0 ] || exit 1
    i=$((n <= ${#plan[@]} ? n - 1 : ${#plan[@]} - 1))
    [ "${plan[$i]}" = ok ] || { echo "toomanyrequests" >&2; exit 1; }
    echo "$arg" >> "$FAKE/present" ;;
  run) exit 0 ;;
  *) exit 64 ;;
esac
EOF
chmod +x "$tmp/bin/docker"

DG="sha256:$(printf 'a%.0s' $(seq 64))"
HUB="structurizr/structurizr:1.0@$DG"
MIRROR="mirror.gcr.io/structurizr/structurizr@$DG"
n=0
mk() { n=$((n+1)); FAKE="$tmp/t$n"; mkdir -p "$FAKE"; : > "$FAKE/present"; : > "$FAKE/plan"; : > "$FAKE/calls"; export FAKE; }
plan() { printf '%s\n' "$*" >> "$FAKE/plan"; }
run() { PATH="$tmp/bin:$PATH" RESTACT_PULL_RETRY_DELAY=0 bash "$pull" "$@" > "$FAKE/out" 2> "$FAKE/err"; RC=$?; }
pulls() { sed -n 's/^pull //p' "$FAKE/calls" | tr '\n' ' '; }
# Exit 0 and stdout is exactly the one expected line.
printed() { [ "$RC" -eq 0 ] && printf '%s\n' "$1" | cmp -s - "$FAKE/out"; }
show() { echo "rc=$RC out=$(cat "$FAKE/out") pulls=$(pulls) err=$(cat "$FAKE/err")"; }

mk; echo "$HUB" > "$FAKE/present"; run "$HUB"
printed "$HUB" && [ -z "$(pulls)" ] && ok "local hit: the given ref, no pull" || bad "local hit: $(show)"

mk; echo "$MIRROR" > "$FAKE/present"; run "$HUB"
printed "$MIRROR" && [ -z "$(pulls)" ] && ok "mirror ref held locally: printed, no pull" || bad "local mirror ref: $(show)"

mk; plan "$MIRROR" ok; plan "$HUB" ok; run "$HUB"
printed "$MIRROR" && [ "$(pulls)" = "$MIRROR " ] && ok "mirror first: only the mirror is pulled" || bad "mirror first: $(show)"

mk; plan "$MIRROR" fail; plan "$HUB" ok; run "$HUB"
printed "$HUB" && [ "$(pulls)" = "$MIRROR $HUB " ] && ok "mirror fails: Docker Hub serves" || bad "hub fallback: $(show)"

mk; plan "$MIRROR" fail ok; plan "$HUB" fail; run "$HUB"
printed "$MIRROR" && [ "$(pulls)" = "$MIRROR $HUB $MIRROR " ] && ok "both fail one round: the mirror serves the next" || bad "second round: $(show)"

mk; run "$HUB"
[ "$RC" -eq 1 ] && [ ! -s "$FAKE/out" ] && ok "both always fail: exit 1, nothing on stdout" || bad "all fail: $(show)"
last="$(tail -n 1 "$FAKE/err")"
case "$last" in
  "pull-image: "*"$HUB"*mirror.gcr.io*"Docker Hub"*) ok "all fail: the last line names the image and both sources" ;;
  *) bad "all fail: last stderr line: $last" ;;
esac
[ "$(grep -c '^pull ' "$FAKE/calls")" -gt 2 ] && ok "all fail: more than one round is tried" || bad "all fail: one round only: $(show)"

for name in postgres docker.io/postgres docker.io/library/postgres registry-1.docker.io/library/postgres index.docker.io/library/postgres; do
  mk; m="mirror.gcr.io/library/postgres@$DG"; plan "$m" ok; run "$name:17@$DG"
  printed "$m" && ok "official image $name maps to library/postgres" || bad "official image $name: $(show)"
done

mk; plan "mirror.gcr.io/moby/buildkit@$DG" ok; run "moby/buildkit@$DG"
printed "mirror.gcr.io/moby/buildkit@$DG" && ok "a ref with no tag maps too" || bad "no tag: $(show)"

for other in "quay.io/skopeo/stable:v1@$DG" "localhost:5000/x:1@$DG" "localhost/x:1@$DG"; do
  mk; plan "$other" ok; run "$other"
  printed "$other" && [ "$(pulls)" = "$other " ] && ok "${other%%/*} is not Docker Hub: no mirror" || bad "non-Hub $other: $(show)"
done
mk; run "quay.io/skopeo/stable:v1@$DG"
[ "$RC" -eq 1 ] && tail -n 1 "$FAKE/err" | grep -q 'from quay\.io' && ! grep -q mirror "$FAKE/calls" && ok "non-Hub failure names its registry" || bad "non-Hub failure: $(show)"

for ref in "structurizr/structurizr:1.0" "structurizr/structurizr@sha256:abc" "${HUB}0" "$HUB extra" ""; do
  mk; run "$ref"
  [ "$RC" -eq 2 ] && [ ! -s "$FAKE/out" ] && [ ! -s "$FAKE/calls" ] && ok "refused with exit 2, docker not called: '$ref'" || bad "bad ref '$ref': $(show)"
done
mk; run "$HUB" "$HUB"
[ "$RC" -eq 2 ] && [ ! -s "$FAKE/calls" ] && ok "two arguments are refused" || bad "two arguments: $(show)"

# The recipe runs the printed ref, and a failed pull fails it before docker runs.
recipe() { env -u MAKEFLAGS -u MFLAGS -u MAKELEVEL PATH="$tmp/bin:$PATH" RESTACT_PULL_RETRY_DELAY=0 make -C "$here/../.." -s c4-validate STRUCTURIZR_IMAGE="$HUB" > "$FAKE/out" 2> "$FAKE/err"; RC=$?; }
mk; plan "$MIRROR" ok; recipe
[ "$RC" -eq 0 ] && grep -q "^run .* $MIRROR validate " "$FAKE/calls" && ok "c4-validate runs the printed ref" || bad "recipe: $(show) calls=$(cat "$FAKE/calls")"
mk; recipe
[ "$RC" -ne 0 ] && ! grep -q '^run ' "$FAKE/calls" && ok "c4-validate fails when no source serves" || bad "recipe on failure: $(show) calls=$(cat "$FAKE/calls")"

# c4-export deletes files and c4-local serves, so the test reads their lines instead of running them.
# shellcheck disable=SC2016 # make's own text, not a shell expansion
var='$(STRUCTURIZR_IMAGE)' guarded='img="$$(bash scripts/ci/pull-image.sh $(STRUCTURIZR_IMAGE))" && docker run '
uses="$(grep -cF -- "$var" "$here/../../Makefile")" stops="$(grep -cF -- "$guarded" "$here/../../Makefile")"
[ "$uses" -eq 3 ] && [ "$stops" -eq 3 ] && ok "all three c4 recipes stop when the pull fails" || bad "recipes: $stops of $uses stop on a failed pull"

# With no docker at all it says so at once.
mk; mkdir -p "$tmp/nodocker"; ln -sf "$(command -v bash)" "$tmp/nodocker/bash"
PATH="$tmp/nodocker" bash "$pull" "$HUB" > "$FAKE/out" 2> "$FAKE/err"; RC=$?
[ "$RC" -eq 1 ] && [ ! -s "$FAKE/out" ] && grep -q 'docker is not installed' "$FAKE/err" && ! grep -q retrying "$FAKE/err" && ok "no docker: fails without retrying" || bad "no docker: $(show)"

exit "$fail"
