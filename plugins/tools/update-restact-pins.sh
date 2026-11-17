#!/usr/bin/env bash
# update-restact-pins.sh — refresh plugins/restact-client/mcp/restact-pins.env
# from a published restact GitHub Release (see .github/workflows/release.yml
# and the "Release ritual" section of plugins/README.md).
#
#   update-restact-pins.sh <tag> [options]        # fetch + rewrite the pins file
#   update-restact-pins.sh <tag> --check [options] # verify only, no write (exit
#                                              # 1 on drift); useful in CI/tests
#
#   Options:
#     --checksums-file <path>  use this checksums.txt instead of fetching one
#                               from the release (also how the fixture test
#                               skips the network)
#     --repo <owner/repo>      override the GitHub repo slug (default: parsed
#                               from `git remote get-url origin`)
#     --pins-file <path>       override the pins file to read/write (default:
#                               plugins/restact-client/mcp/restact-pins.env)
#     --rev <commit>           the 40-character commit the tag points at
#                               (default: asked of GitHub, via gh or git
#                               ls-remote); the bootstrap's source build pins it
#
#     --docs-dir <dir>         the docs whose install commands follow the rev
#                               (default: plugins/, but only without --pins-file,
#                               so a fixture run never touches them)
#
# Write mode also pins our install commands in the docs by commit (--rev after
# --locked, --root under cargo-install/<rev>); --check refuses any that differ.
#
# Fetch order (unless --checksums-file is given): `gh release download <tag>
# --pattern checksums.txt`, falling back to a plain curl of the release's
# public download URL.
#
# Fails loudly (nonzero exit + a stderr message) if a known target's tarball
# is missing from checksums.txt, or a checksums.txt line doesn't look like the
# `sha256sum` format (`<64-hex-char sha>  <filename>`).
#
# Exit: 0 ok (write mode: pins file rewritten; --check: pins file matches);
#       1 fetch/parse/drift failure; 2 usage.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=lib-install-lines.sh
# shellcheck source-path=SCRIPTDIR
. "$(dirname "$0")/lib-install-lines.sh"

# Deterministic function of the Rust target triple -> pin variable name (see
# the contract documented at the top of restact-pins.env): uppercase, `-` -> `_`.
KNOWN_TARGETS=(
  x86_64-unknown-linux-gnu
  aarch64-unknown-linux-gnu
  aarch64-apple-darwin
)

# Restricted to the header block (up to `set -euo pipefail`, above) — the
# render_pins() heredoc later in this file also emits "#   "-indented lines
# (the pins-file's own contract comment) and must NOT bleed into usage output.
usage() { sed -n '1,/^set -euo pipefail$/p' "$0" | grep '^#   ' | sed 's/^#   //' >&2; exit 2; }

sha_var_name() {
  printf 'SHA256_%s' "$(printf '%s' "$1" | tr 'a-z-' 'A-Z_')"
}

default_repo() {
  local url
  url="$(git -C "$REPO_ROOT" remote get-url origin 2>/dev/null)" || return 1
  url="${url%.git}"
  case "$url" in
    git@github.com:*) printf '%s' "${url#git@github.com:}" ;;
    ssh://git@github.com/*) printf '%s' "${url#ssh://git@github.com/}" ;;
    https://github.com/*) printf '%s' "${url#https://github.com/}" ;;
    *)
      echo "error: could not derive a GitHub owner/repo slug from origin url: $url (pass --repo)" >&2
      return 1
      ;;
  esac
}

# render_pins <tag> <rev>  — assumes TARGET_SHA[...] is populated for every entry of
# KNOWN_TARGETS; prints the pins file content to stdout.
render_pins() {
  local tag="$1" rev="$2" target var
  cat <<HEADER
# Pinned restact release for the restact-client plugin's MCP bootstrap.
#
# Contract (consumed by restact-bootstrap.sh, this file's sibling, and by
# plugins/tools/update-restact-pins.sh which writes this file — do not hand-edit
# the values below):
#
#   - RESTACT_MCP_RELEASE_TAG empty ⇒ no release published yet ⇒ the bootstrap
#     MUST fall back to \`cargo install --locked --git
#     https://github.com/<owner>/<repo> restact\` (HEAD of the default branch —
#     there is no tag to pin to yet). A non-empty tag but a failed download at
#     runtime falls back the same way, pinned via \`--rev
#     <RESTACT_MCP_RELEASE_REV>\` (the commit the tag points at), else \`--tag\`.
#     A sha256 mismatch never falls back: the bootstrap exits nonzero.
#   - Each SHA256_<TARGET> variable name is a deterministic function of the
#     Rust target triple: uppercase the triple and replace every \`-\` with \`_\`
#     (e.g. \`x86_64-unknown-linux-gnu\` -> \`SHA256_X86_64_UNKNOWN_LINUX_GNU\`).
#   - A non-empty tag pairs with a non-empty sha256 for the caller's target;
#     the release asset for that (tag, target) pair is downloaded from:
#       https://github.com/<owner>/<repo>/releases/download/<tag>/restact-<tag>-<target>.tar.gz
#     (built + uploaded by .github/workflows/release.yml) and verified against
#     the pinned hex digest before use.
#
# Update by running: plugins/tools/update-restact-pins.sh <tag>
# (then review the diff and commit — see "Release ritual" in plugins/README.md)

HEADER
  printf 'RESTACT_MCP_RELEASE_TAG="%s"\n' "$tag"
  printf 'RESTACT_MCP_RELEASE_REV="%s"\n' "$rev"
  for target in "${KNOWN_TARGETS[@]}"; do
    var="$(sha_var_name "$target")"
    printf '%s="%s"\n' "$var" "${TARGET_SHA[$target]}"
  done
}

# parse_checksums <checksums-file> <tag>  — populates the global TARGET_SHA
# assoc array; fails loudly on a missing target or a malformed line.
parse_checksums() {
  local file="$1" tag="$2" target want_name sha name line lineno=0
  declare -gA TARGET_SHA=()

  while IFS= read -r line || [ -n "$line" ]; do
    lineno=$((lineno + 1))
    [ -n "$line" ] || continue
    sha="${line%% *}"
    name="${line##* }"
    if ! [[ "$sha" =~ ^[0-9a-f]{64}$ ]] || [ -z "$name" ] || [ "$name" = "$line" ]; then
      echo "error: $file:$lineno: not a sha256sum line (expected '<64-hex-char sha>  <filename>'): $line" >&2
      exit 1
    fi
  done <"$file"

  for target in "${KNOWN_TARGETS[@]}"; do
    want_name="restact-${tag}-${target}.tar.gz"
    sha=""
    lineno=0
    while IFS= read -r line || [ -n "$line" ]; do
      lineno=$((lineno + 1))
      [ -n "$line" ] || continue
      name="${line##* }"
      if [ "$name" = "$want_name" ]; then
        sha="${line%% *}"
        break
      fi
    done <"$file"
    if [ -z "$sha" ]; then
      echo "error: $file: no entry for $want_name (target $target) — release asset missing?" >&2
      exit 1
    fi
    TARGET_SHA["$target"]="$sha"
  done
}

fetch_checksums() {
  local tag="$1" repo="$2" dest="$3" dest_dir downloaded
  dest_dir="$(dirname "$dest")"
  if command -v gh >/dev/null 2>&1 \
    && gh release download "$tag" --repo "$repo" --pattern 'checksums.txt' --dir "$dest_dir" --clobber 2>/dev/null; then
    # `gh release download --pattern checksums.txt --dir "$dest_dir"` already
    # writes exactly `$dest_dir/checksums.txt`. Every caller today passes
    # `dest="$dest_dir/checksums.txt"`, making this a same-file no-op — but a
    # same-file `mv` errors out (exit 1, which `set -e` turns into a hard
    # failure of an otherwise-successful download), so only move when the
    # download actually landed somewhere other than `dest`.
    downloaded="$dest_dir/checksums.txt"
    if [ "$downloaded" != "$dest" ]; then
      mv "$downloaded" "$dest"
    fi
    return 0
  fi
  echo "info: gh unavailable/failed — falling back to curl" >&2
  curl -fsSL "https://github.com/${repo}/releases/download/${tag}/checksums.txt" -o "$dest"
}

# resolve_rev <tag> <repo>  — the commit <tag> points at on GitHub (never a
# local tag, which can be stale or unpushed): the API via gh, else `git
# ls-remote` (the peeled `^{}` line of an annotated tag wins). Prints nothing
# when neither knows it.
resolve_rev() {
  local tag="$1" repo="$2" sha refs
  [ -n "$repo" ] || repo="$(default_repo 2>/dev/null)" || return 0
  if command -v gh >/dev/null 2>&1 && sha="$(gh api "repos/$repo/commits/$tag" --jq .sha 2>/dev/null)"; then
    printf '%s' "$sha"
    return 0
  fi
  refs="$(git ls-remote "https://github.com/$repo" "refs/tags/$tag" "refs/tags/$tag^{}" 2>/dev/null)" || return 0
  sha="$(printf '%s\n' "$refs" | awk '$2 ~ /\^\{\}$/ {print $1; exit}')"
  [ -n "$sha" ] || sha="$(printf '%s\n' "$refs" | awk 'NR == 1 {print $1}')"
  printf '%s' "$sha"
}

# pin_install_lines <rev> <file> — pins each canonical install command of ours to
# `--rev <rev>` (dropping any --tag or old --rev) and its --root to cargo-install/<rev>.
# It rewrites only what it fully reads; anything odd is left for --check to refuse.
pin_install_lines() {
  local rev="$1" file="$2" out
  out="$(mktemp "${TMPDIR:-/tmp}/update-restact-pins-doc.XXXXXX")"
  awk -v rev="$rev" '
    BEGIN { URL = "https://github.com/stackumi/restactd" }
    # sp is one span from cargo to the next backtick, cargo or blank line; wraps and `>`
    # prefixes between tokens are kept.
    function rewrite(sp,   rest, sep, n, k, tk, sa, tail, st, gi, locked, drop, out, ok) {
      rest = sp; n = 0
      while (1) {
        sep = ""
        if (match(rest, /^([ \t]*\n[> \t]*|[ \t]+)/)) { sep = substr(rest, 1, RLENGTH); rest = substr(rest, RLENGTH + 1) }
        if (!match(rest, /^[^ \t\n]+/)) { tail = sep rest; break }
        n++; sa[n] = sep; tk[n] = substr(rest, 1, RLENGTH); rest = substr(rest, RLENGTH + 1)
      }
      if (n < 4 || tk[1] != "cargo" || tk[2] != "install") return sp
      gi = 0; locked = 0
      for (k = 3; k <= n; k++) {
        if (tk[k] == "--locked") { if (locked) return sp; locked = 1; drop[k] = 0 }
        else if (tk[k] == "--tag" || tk[k] == "--rev") { if (k == n) return sp; drop[k] = 1; drop[k + 1] = 1; k++ }
        else if (tk[k] == "--git") { gi = k; break }
        else return sp
      }
      if (!gi || !locked || gi == n) return sp
      st = tk[gi + 1]; sub(/["\047;.,)]+$/, "", st)
      if (st != URL) return sp
      for (k = 2; k <= gi + 1; k++) if (sa[k] != " " && sa[k] !~ /^[ \t]*\n[> \t]*$/) return sp
      # cargo lets a later --branch or --tag override --rev: pin only what the reader allows after the URL.
      for (k = gi + 2; k <= n; k++) {
        st = tk[k]; sub(/[;.,)]+$/, "", st)
        if (st == "--root") k++
        else if (st != "--force" && st != "restact" && st != "restactd") return sp
      }
      out = ""
      for (k = 1; k <= n; k++) {
        if (drop[k]) continue
        gsub(/cargo-install\/([0-9a-f]+|head)/, "cargo-install/" rev, tk[k])
        out = out sa[k] tk[k]
        if (tk[k] == "--locked") out = out " --rev " rev
      }
      return out tail
    }
    function flush(   ns, pos, i, j, e, t, starts, res, prev, gl) {
      if (g == "") return
      ns = 0; pos = 1; gl = tolower(g)
      while (pos <= length(gl) && match(substr(gl, pos), /\$?\{?cargo[a-z0-9_.]*\}?[ \t\n]/)) {
        j = pos + RSTART - 1
        prev = (j > 1) ? substr(g, j - 1, 1) : ""
        if (prev !~ /[A-Za-z0-9_-]/) { starts[++ns] = j; pos = j + RLENGTH } else pos = j + 1
      }
      res = ""; pos = 1
      for (i = 1; i <= ns; i++) {
        e = length(g) + 1
        t = index(substr(g, starts[i]), "`"); if (t) e = starts[i] + t - 1
        if (i < ns && starts[i + 1] < e) e = starts[i + 1]
        res = res substr(g, pos, starts[i] - pos) rewrite(substr(g, starts[i], e - starts[i])); pos = e
      }
      printf "%s\n", res substr(g, pos)
      g = ""
    }
    { b = $0; sub(/^[> \t]+/, "", b); sub(/[ \t]+$/, "", b)
      if (b == "") { flush(); print } else g = (g == "") ? $0 : g "\n" $0 }
    END { flush() }' "$file" >"$out"
  if ! cmp -s "$out" "$file"; then cat "$out" >"$file"; fi
  rm -f "$out"
}

main() {
  [ $# -ge 1 ] || usage
  local tag="$1"; shift
  case "$tag" in --check|-h|--help) usage ;; esac

  local check_mode="" checksums_file="" repo="" rev="" docs_dir="" pins_file="$REPO_ROOT/plugins/restact-client/mcp/restact-pins.env" pins_given=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --check) check_mode=1 ;;
      --checksums-file) checksums_file="${2:?--checksums-file needs a path}"; shift ;;
      --repo) repo="${2:?--repo needs an owner/repo}"; shift ;;
      --pins-file) pins_file="${2:?--pins-file needs a path}"; pins_given=1; shift ;;
      --docs-dir) docs_dir="${2:?--docs-dir needs a directory}"; shift ;;
      --rev) rev="${2:?--rev needs a commit}"; shift ;;
      *) echo "error: unknown option: $1" >&2; usage ;;
    esac
    shift
  done

  [ -n "$docs_dir" ] || [ -n "$pins_given" ] || docs_dir="$REPO_ROOT/plugins"
  local tmp=""
  if [ -z "$checksums_file" ]; then
    [ -n "$repo" ] || repo="$(default_repo)" || exit 1
    tmp="$(mktemp -d "${TMPDIR:-/tmp}/update-restact-pins.XXXXXX")"
    # Double-quoted (not '...') so "$tmp" expands NOW, at trap-registration
    # time, baking the literal path into the trap command. `tmp` is `local` to
    # this function, and an EXIT trap set here still fires after `main`
    # returns (once the whole script is exiting) — by then `tmp`'s local
    # binding is out of scope, so a single-quoted `trap '... "$tmp" ...'`
    # would defer expansion to that point and hit `nounset` ("tmp: unbound
    # variable"), turning even a fully successful run into a nonzero exit.
    # shellcheck disable=SC2064 # deliberate: see comment above.
    trap "rm -rf '$tmp'" EXIT
    checksums_file="$tmp/checksums.txt"
    fetch_checksums "$tag" "$repo" "$checksums_file"
  fi
  [ -f "$checksums_file" ] || { echo "error: checksums file not found: $checksums_file" >&2; exit 1; }

  parse_checksums "$checksums_file" "$tag"
  [ -n "$rev" ] || rev="$(resolve_rev "$tag" "$repo")"
  if ! [[ "$rev" =~ ^[0-9a-f]{40}$ ]]; then
    echo "error: cannot resolve tag $tag to a 40-character commit (got '${rev}'); pass --rev <commit>" >&2
    exit 1
  fi
  local rendered
  rendered="$(render_pins "$tag" "$rev")"

  if [ -n "$check_mode" ]; then
    if [ ! -f "$pins_file" ]; then
      echo "error: --check: pins file not found: $pins_file" >&2
      exit 1
    fi
    local drift=0 problems=""
    if diff -u "$pins_file" <(printf '%s\n' "$rendered") >&2; then
      echo "ok: $pins_file matches $checksums_file (tag $tag)"
    else
      echo "error: $pins_file is stale vs $checksums_file (tag $tag) — see diff above" >&2
      drift=1
    fi
    if [ -n "$docs_dir" ]; then
      # The docs are judged against the rev being checked, whatever the pins file says.
      problems="$(install_line_problems "$docs_dir" <(printf 'RESTACT_MCP_RELEASE_REV="%s"\n' "$rev"))"
      if [ -n "$problems" ]; then
        printf '%s\n' "$problems" >&2
        echo "error: install lines under $docs_dir do not follow --rev $rev" >&2
        drift=1
      else
        echo "ok: install lines under $docs_dir carry --rev $rev"
      fi
    fi
    exit "$drift"
  fi

  mkdir -p "$(dirname "$pins_file")"
  printf '%s\n' "$rendered" >"$pins_file"
  echo "wrote $pins_file (tag $tag, rev $rev, ${#KNOWN_TARGETS[@]} targets)"
  if [ -n "$docs_dir" ]; then
    local f
    while IFS= read -r f; do pin_install_lines "$rev" "$f"; done < <(find "$docs_dir" -name '*.md' -type f | sort)
    echo "pinned the cargo install lines under $docs_dir to --rev $rev"
  fi
}

main "$@"
