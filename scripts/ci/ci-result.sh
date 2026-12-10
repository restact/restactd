#!/usr/bin/env bash
# The verdict of the final suites job (the required check) over the needs context of ci.yml.
# Usage: ci-result.sh [NEEDS_JSON]   (the JSON of toJSON(needs); read from stdin without an argument)
#   0  pass: classify said heavy == 'false' (the heavy parts were skipped on purpose), or every part succeeded
#   1  fail: a line per part that did not succeed, as an error annotation
#   2  unusable input (empty, not one JSON object, no classify entry, no part besides classify); never a pass
# A part is every entry but classify. A classify that failed has no heavy output, which counts as heavy,
# like the != 'false' test the heavy jobs use. A skipped part passes only under an explicit heavy == 'false', except
# js-builtin-sweep, which also passes skipped under an explicit js_sweep == 'false' (its own path gate).
set -u
command -v jq >/dev/null || { echo "ci-result: jq is required" >&2; exit 2; }
if [ "$#" -ge 1 ]; then needs=$1; else needs=$(cat); fi

# Slurped, so a bad first document cannot hide behind a good last one (jq's status follows the last input).
if ! printf '%s' "$needs" | jq -se 'length == 1 and (.[0] | type == "object" and has("classify"))' >/dev/null 2>&1; then
  echo "ci-result: expected the needs context as one JSON object with a classify entry" >&2
  exit 2
fi
if ! printf '%s' "$needs" | jq -se '.[0] | keys | any(. != "classify")' >/dev/null 2>&1; then
  echo "ci-result: the needs context has no part besides classify" >&2
  exit 2
fi

bad=$(printf '%s' "$needs" | jq -sr '.[0]
  | (.classify.result == "success" and .classify.outputs.heavy == "false") as $light
  | (.classify.result == "success" and .classify.outputs.js_sweep == "false") as $noqjs
  | to_entries[] | select(.key != "classify")
  | select(.value.result != "success"
           and ((($light or (.key == "js-builtin-sweep" and $noqjs)) and .value.result == "skipped") | not))
  | "::error::\(.key): \(.value.result)"') || exit 2

if [ -n "$bad" ]; then
  printf '%s\n' "$bad"
  exit 1
fi
exit 0
