#!/usr/bin/env bash
# Usage: pull-image.sh <name:tag@sha256:digest>
# Makes a digest-pinned image available to docker and prints, alone on stdout, the ref to run. A Docker Hub image is
# asked of Google's cache first, because Docker Hub answers 429 once a shared runner's anonymous limit is used up.
# The digest is required: it makes either source the same image. Exit 1 when no source serves it, 2 on a bad ref.
# RESTACT_PULL_RETRY_DELAY is the pause in whole seconds before the second round, growing with each one (default 10).
set -euo pipefail

ref="${1:-}"
if [ $# -ne 1 ] || ! [[ $ref =~ ^([^@[:space:]]+)@(sha256:[0-9a-f]{64})$ ]]; then
  echo "pull-image: want one argument, name:tag@sha256:<64 hex digits>, got '$*'" >&2
  exit 2
fi
repo="${BASH_REMATCH[1]}" digest="${BASH_REMATCH[2]}"
[[ ${repo##*/} != *:* ]] || repo="${repo%:*}"

# A first path component with a dot or a colon, or `localhost`, names a registry; anything else is on Docker Hub.
registry=docker.io
first="${repo%%/*}"
if [[ $repo == */* && ($first == *.* || $first == *:* || $first == localhost) ]]; then
  registry="$first" repo="${repo#*/}"
fi

sources=("$ref") from="$registry"
case "$registry" in
  docker.io | index.docker.io | registry-1.docker.io)
    [[ $repo == */* ]] || repo="library/$repo"
    sources=("mirror.gcr.io/$repo@$digest" "$ref")
    from="mirror.gcr.io or Docker Hub"
    ;;
esac

command -v docker >/dev/null || { echo "pull-image: docker is not installed" >&2; exit 1; }
have() { docker image inspect "$1" >/dev/null 2>&1; }
if have "$ref"; then echo "$ref"; exit 0; fi

rounds=4 delay="${RESTACT_PULL_RETRY_DELAY:-10}"
for ((round = 1; round <= rounds; round++)); do
  for src in "${sources[@]}"; do
    if { [ "$src" != "$ref" ] && have "$src"; } || docker pull "$src" >&2; then
      echo "$src"
      exit 0
    fi
  done
  if [ "$round" -lt "$rounds" ]; then
    echo "pull-image: retrying in $((delay * round))s" >&2
    sleep "$((delay * round))"
  fi
done
echo "pull-image: could not pull $ref from $from in $rounds tries" >&2
exit 1
