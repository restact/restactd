#!/usr/bin/env bash
# seed-demo.sh — idempotent seeder for the M7 book-API demo (DEMO.md): a small
# library of REAL books/authors/series, PUT as REST:ACT objects at
# library/book/<n>, library/author/<slug>, library/series/<slug>.
#
# STANDALONE (unlike the black-box suites): plain curl, no lib.sh sourcing — this
# is meant to be read and run by a human following DEMO.md, not a suite. Reads its
# corpus from scripts/seed-demo-data.tsv (resolved relative to this script's own
# location, not the caller's cwd): one book per row, `title<TAB>pages<TAB>author<TAB>series`
# (series empty for a standalone book); '#'-prefixed lines are comments and skipped.
#
# Authors and series are DERIVED from the book rows, not listed separately: every
# unique author across all rows becomes a library/author/<slug> object, every
# unique non-empty series becomes a library/series/<slug> object (its `author`
# is the author of that series' FIRST row in the TSV). All property values are
# JSON STRINGS, including `pages` — the REST:ACT data-plane idiom (object
# properties round-trip as strings; a consuming verb does its own `Number(...)`
# parse, the same idiom scripts/seed-docs.sh and the archived restact-mcp demo's
# seeder used).
#
# `PUT /v1/<path>` is an upsert (draft's data-plane semantics), so re-running this
# against an already-seeded host just rewrites the same values rather than
# erroring — safe to call more than once, including back to back.
#
# BASE/RESTACT_MCP_HOST_URL both work as the target-host override: BASE matches this
# repo's own scripts' convention, RESTACT_MCP_HOST_URL matches the MCP bridge's env
# var (see DEMO.md) for a human copy-pasting who already has that name in mind.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TSV="$SCRIPT_DIR/seed-demo-data.tsv"
BASE="${RESTACT_MCP_HOST_URL:-${BASE:-http://127.0.0.1:${RESTACT_TEST_PORT:-8080}}}"
MAX_TIME="${SEED_DEMO_MAX_TIME:-10}"

if [ ! -f "$TSV" ]; then
  echo "seed-demo.sh: corpus not found at $TSV" >&2
  exit 1
fi

# slugify NAME -> lowercase, every non-alphanumeric run collapsed to a single '-',
# leading/trailing '-' trimmed. e.g. "Ursula K. Le Guin" -> "ursula-k-le-guin".
slugify() {
  printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed -E 's/[^a-z0-9]+/-/g; s/^-+//; s/-+$//'
}

# put PATH JSON_BODY — PUT $BASE/v1/PATH with JSON_BODY, fail loudly (with the
# path + response body) on any non-2xx.
put() {
  local path="$1" body="$2" out status
  out="$(curl -sS --max-time "$MAX_TIME" -X PUT \
    -H 'Content-Type: application/json' \
    -d "$body" \
    -w '\n%{http_code}' \
    "$BASE/v1/$path" 2>&1)" || {
    echo "seed-demo.sh: PUT /v1/$path failed (curl error): $out" >&2
    exit 1
  }
  status="${out##*$'\n'}"
  case "$status" in
    2??) ;;
    *)
      echo "seed-demo.sh: PUT /v1/$path returned $status: ${out%$'\n'*}" >&2
      exit 1
      ;;
  esac
}

# Dedup/lookup state is kept bash-3.2 compatible (stock macOS bash has no
# `declare -A`): "seen" sets are space-delimited slug strings matched with
# `case`, and the series→author map is the parallel arrays
# series_slugs/series_authors (same index as series_names).
books_count=0
total_pages=0
author_names=()
author_seen=" "
series_names=()
series_slugs=()
series_authors=()
series_seen=" "

# Pass 1: read the TSV once, PUT each book, and accumulate the derived
# author/series sets + running totals — all in one linear pass over the file.
n=0
while IFS=$'\t' read -r title pages author series; do
  [ -z "$title" ] && continue
  case "$title" in \#*) continue ;; esac
  n=$((n + 1))

  author_slug="$(slugify "$author")"
  case "$author_seen" in
    *" $author_slug "*) ;;
    *)
      author_seen="$author_seen$author_slug "
      author_names+=("$author")
      ;;
  esac

  series_slug=""
  if [ -n "$series" ]; then
    series_slug="$(slugify "$series")"
    case "$series_seen" in
      *" $series_slug "*) ;;
      *)
        series_seen="$series_seen$series_slug "
        series_names+=("$series")
        series_slugs+=("$series_slug")
        series_authors+=("$author_slug")
        ;;
    esac
  fi

  book_json="$(jq -nc --arg title "$title" --arg pages "$pages" \
    --arg author "$author_slug" --arg series "$series_slug" \
    '{title: $title, pages: $pages, author: $author, series: $series}')"
  put "library/book/$n" "$book_json"

  books_count=$((books_count + 1))
  total_pages=$((total_pages + pages))
done <"$TSV"

# Pass 2: PUT the derived authors.
for name in "${author_names[@]}"; do
  slug="$(slugify "$name")"
  author_json="$(jq -nc --arg name "$name" '{name: $name}')"
  put "library/author/$slug" "$author_json"
done

# Pass 3: PUT the derived series (author = the author of that series' first row).
for i in "${!series_names[@]}"; do
  series_json="$(jq -nc --arg name "${series_names[$i]}" --arg author "${series_authors[$i]}" \
    '{name: $name, author: $author}')"
  put "library/series/${series_slugs[$i]}" "$series_json"
done

authors_count=${#author_names[@]}
series_count=${#series_names[@]}

# Verify one book, one author, and one series read back with the expected
# content — a 2xx PUT doesn't by itself prove the host stored what we think.
verify_book="$(curl -fsS --max-time "$MAX_TIME" "$BASE/v1/library/book/1")"
case "$verify_book" in
  *'"title":"Dune"'*) ;;
  *)
    echo "seed-demo.sh: verification (GET library/book/1) failed: $verify_book" >&2
    exit 1
    ;;
esac

verify_author_slug="$(slugify "${author_names[0]}")"
verify_author="$(curl -fsS --max-time "$MAX_TIME" "$BASE/v1/library/author/$verify_author_slug")"
case "$verify_author" in
  *"\"name\":\"${author_names[0]}\""*) ;;
  *)
    echo "seed-demo.sh: verification (GET library/author/$verify_author_slug) failed: $verify_author" >&2
    exit 1
    ;;
esac

verify_series_slug="$(slugify "${series_names[0]}")"
verify_series="$(curl -fsS --max-time "$MAX_TIME" "$BASE/v1/library/series/$verify_series_slug")"
case "$verify_series" in
  *"\"name\":\"${series_names[0]}\""*) ;;
  *)
    echo "seed-demo.sh: verification (GET library/series/$verify_series_slug) failed: $verify_series" >&2
    exit 1
    ;;
esac

echo "seeded $books_count library/book/<n> objects, $authors_count library/author/<slug>, $series_count library/series/<slug> at $BASE (total pages: $total_pages)"
