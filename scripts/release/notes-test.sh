#!/usr/bin/env bash
# Tests for scripts/release/notes.sh (restact#485 T10; design release.md 7.4, the 2026-10-29 cut).
#
# Contract pinned here:
#   notes.sh --tag vX.Y.Z[-pre] --runner-sums FILE [--image-slim sha256:HEX --image-full sha256:HEX]
#            [--repo OWNER/REPO]                                 (default restact/restactd)
#   Writes the GitHub Release body (Markdown) to stdout. The CHANGELOG is the one in the tree the
#   script lives in (<root>/CHANGELOG.md): the `## [X.Y.Z]` section for a final tag, the
#   `## [Unreleased]` section for a candidate. FILE is the runners' SHA256SUMS (`sha256sum` format).
#   --wasm-runner-sums FILE is also required: the WebAssembly runner pair's SHA256SUMS. Both wasm hashes and the
#   sha256 of that file itself (the single pin a JavaScript host uses) print under "Runner hashes".
#   The notes also carry a `## Compatibility baseline` section between Downloads and Verify: the specification revision from
#   <root>/release/protocol-revision (required: one line, 40 lowercase hex), the WIT package from <root>/wit/world.wit and a
#   digest of <root>/wit/*.wit, the conformance version and the WIT status (`frozen.` for a final tag, `not frozen; ...` for a prerelease).
#   Failure: exit 1, `notes: <reason>` on stderr, nothing on stdout; usage: exit 2.
# r1 review: `--dispatch` (a boolean flag, no value) marks a workflow_dispatch rehearsal: the notes then
# come from `## [X.Y.Z]` when it exists and else from `## [Unreleased]`; without it a tag stays strict.
# Out of the 0.1.0 cut, so absent here: an install.sh line (T9, 0.1.1) and the comparison with the
# previous release's runner hashes.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/release/lib-fixture.sh
. "$HERE/lib-fixture.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/notes-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

if [ ! -x "$HERE/notes.sh" ]; then
  bad "scripts/release/notes.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

# The one root cause of a wall of red below: the flag does not exist yet.
if grep -qF -- '--wasm-runner-sums' "$HERE/notes.sh"; then ok "notes.sh knows --wasm-runner-sums"; else bad "notes.sh knows --wasm-runner-sums" "every case below passes the flag, so each fails until it exists"; fi

JS=6c1e0f4a9b3d2c58e7a1f0b94d6c3e2a5b8f7d1c0e9a4b3c2d5f6e7a8b9c0d1e
PY=a90b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b
SLIM=sha256:1111111111111111111111111111111111111111111111111111111111111111
FULL=sha256:2222222222222222222222222222222222222222222222222222222222222222
printf '%s  js_runner.wasm\n%s  py_runner.wasm\n' "$JS" "$PY" > "$TMP/SHA256SUMS"
WJ=0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0
WC=b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8
WR=3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b
printf '%s  wasm-runner.json\n%s  wasm_compiler.wasm\n%s  wasm_runner.wasm\n' "$WJ" "$WC" "$WR" > "$TMP/wasm-SHA256SUMS"
sha256_of() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }
WASM_PIN="$(sha256_of "$TMP/wasm-SHA256SUMS")"

notes() { # notes REPO ARGS... -> OUT ERR RC
  local d="$1"; shift
  # Every call carries the WebAssembly sums unless the case sets NOWASM=1 or passes its own.
  local extra=(--wasm-runner-sums "$TMP/wasm-SHA256SUMS")
  if [ -n "${NOWASM:-}" ] || [[ " $* " == *" --wasm-runner-sums "* ]]; then extra=(); fi
  OUT="$( cd "$d" && ./scripts/release/notes.sh "$@" "${extra[@]}" 2>"$TMP/err" )"; RC=$?
  ERR="$(cat "$TMP/err")"
}
has()   { printf '%s' "$OUT" | grep -qF -- "$1"; }
hasre() { printf '%s' "$OUT" | grep -qiE -- "$1"; }
want()  { # want DESC TOKEN : the notes contain the literal TOKEN
  if has "$2"; then ok "$1"; else bad "$1" "missing: $2 (rc=$RC stderr=[$ERR])"; fi
}
wantnot() { # wantnot DESC TOKEN
  if [ "$RC" -eq 0 ] && ! has "$2"; then ok "$1"; else bad "$1" "rc=$RC, or the notes contain: $2"; fi
}

# ---- a final release: everything the design says the body carries ----------------------------------
R="$(fx_repo "$TMP" final 0.1.0 upgrading)"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
[ "$RC" -eq 0 ] && ok "a final tag with all inputs exits 0" || bad "a final tag with all inputs exits 0" "rc=$RC stderr=[$ERR]"
want    "the [0.1.0] CHANGELOG entry is carried" "FIXTURE-ENTRY-ADDED-IN-010"
want    "the Upgrading subsection is carried" "FIXTURE-UPGRADE-NOTE"
wantnot "an older release's entries are not carried" "FIXTURE-ENTRY-OLD-009"
for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin; do
  want "the downloads name restactd-v0.1.0-$t.tar.gz"          "restactd-v0.1.0-$t.tar.gz"
  want "the downloads name restactd-full-v0.1.0-$t.tar.gz"     "restactd-full-v0.1.0-$t.tar.gz"
  want "the downloads name restact-v0.1.0-$t.tar.gz"           "restact-v0.1.0-$t.tar.gz"
  want "the downloads name restact-conformance-v0.1.0-$t.tar.gz" "restact-conformance-v0.1.0-$t.tar.gz"
done
want  "the downloads name the runners tarball" "restactd-runners-v0.1.0.tar.gz"
want  "the downloads name the docs tarball" "restactd-docs-v0.1.0.tar.gz"
if printf '%s\n' "$OUT" | grep -F 'restactd-docs-v0.1.0.tar.gz' | grep -q 'restact\.org/docs'; then ok "the docs tarball row says it is the documentation site as static files for restact.org/docs"; else bad "the docs tarball row says it is for restact.org/docs"; fi
want  "the downloads name checksums.txt" "checksums.txt"
for p in restactd restactd-full restact restact-conformance js-runner py-runner wasm-runner; do want "the downloads name $p-v0.1.0.cdx.json" "| \`$p-v0.1.0.cdx.json\` |"; done
CDX="--repo restact/restactd --deny-self-hosted-runners --predicate-type https://cyclonedx.org/bom"
want  "the SBOM verify line names a file that has an SBOM" "gh attestation verify restactd-v0.1.0-x86_64-unknown-linux-gnu.tar.gz $CDX"
wantnot "no SBOM verify line covers every archive" "gh attestation verify <archive> $CDX"
want  "the page says which files have no SBOM attestation" "The runners and docs tarballs have none"
want  "the page says a runner's SBOM is checked against its .wasm file" "\`.wasm\` file"
want  "the slim image's SBOM has a verify line" "gh attestation verify oci://ghcr.io/restact/restactd:0.1.0 $CDX"
want  "the full image's SBOM has a verify line" "gh attestation verify oci://ghcr.io/restact/restactd:0.1.0-full $CDX"
if printf '%s\n' "$OUT" | grep -F 'Each archive unpacks to' | grep -qF 'THIRD-PARTY-LICENSES.txt'; then ok "the layout line names THIRD-PARTY-LICENSES.txt"; else bad "the layout line names THIRD-PARTY-LICENSES.txt" "line: $(printf '%s\n' "$OUT" | grep -F 'Each archive unpacks to')"; fi
if printf '%s\n' "$OUT" | grep -F 'restactd-runners-v0.1.0.tar.gz' | grep -qF 'THIRD-PARTY-LICENSES.txt'; then ok "the runners row names THIRD-PARTY-LICENSES.txt"; else bad "the runners row names THIRD-PARTY-LICENSES.txt" "row: $(printf '%s\n' "$OUT" | grep -F 'restactd-runners-v0.1.0.tar.gz')"; fi
hasre 'postgres' && ok "the notes say which flavour carries PostgreSQL" || bad "the notes never say which flavour carries PostgreSQL"
want  "the verification line: sha256sum -c" "sha256sum -c"
want  "the verification line: gh attestation verify" "gh attestation verify"
want  "the file verification names the repository" "restact/restactd"
want  "the slim image is pullable by version" "ghcr.io/restact/restactd:0.1.0"
want  "the full image is pullable by version" "ghcr.io/restact/restactd:0.1.0-full"
want  "the image verification uses the oci reference" "oci://ghcr.io/restact/restactd:0.1.0"
want  "the -full image gets its own verify line" "gh attestation verify oci://ghcr.io/restact/restactd:0.1.0-full"
want  "the verify lines refuse a self-hosted-runner attestation" "--deny-self-hosted-runners"
n_verify="$(printf '%s\n' "$OUT" | grep -c 'gh attestation verify')"
n_deny="$(printf '%s\n' "$OUT" | grep 'gh attestation verify' | grep -c -- '--deny-self-hosted-runners')"
if [ "$n_verify" -ge 3 ] && [ "$n_verify" = "$n_deny" ]; then ok "every gh attestation verify line (archive, slim, full) carries --deny-self-hosted-runners"
else bad "every gh attestation verify line carries --deny-self-hosted-runners" "verify lines=$n_verify, with the flag=$n_deny (want >=3 and equal)"; fi
want  "the full runner hash of the JavaScript runner is printed whole" "$JS"
want  "the full runner hash of the Python runner is printed whole" "$PY"
want  "the slim image digest is printed" "$SLIM"
want  "the full image digest is printed" "$FULL"
want  "the unsigned-macOS note clears quarantine on the unpacked directories" "xattr -dr com.apple.quarantine restact*-v0.1.0-aarch64-apple-darwin"
wantnot "the macOS note never assumes the reader is inside an unpacked directory" "bin/*"
want  "the macOS note says the step is for a browser download" "browser"
hasre 'unsigned|not signed|notariz' && ok "the notes say the macOS binaries are unsigned" || bad "the notes never say the macOS binaries are unsigned"
wantnot "no install.sh line before it ships (0.1.1)" "install.sh"
# Floating tags: a final release is also reachable as 0.1 and latest; the notes may say so, but a
# release candidate never may (next block).

# ---- a candidate: its own CHANGELOG source and its own tags ----------------------------------------
R="$(fx_repo "$TMP" rc 0.1.0-rc.1 rc)"
notes "$R" --tag v0.1.0-rc.1 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
[ "$RC" -eq 0 ] && ok "a candidate tag exits 0" || bad "a candidate tag exits 0" "rc=$RC stderr=[$ERR]"
want    "a candidate's notes come from [Unreleased]" "FIXTURE-ENTRY-UNRELEASED"
want    "the candidate assets carry the candidate version" "restactd-v0.1.0-rc.1-x86_64-unknown-linux-gnu.tar.gz"
want    "the candidate slim image tag" "ghcr.io/restact/restactd:0.1.0-rc.1"
want    "the candidate full image tag" "ghcr.io/restact/restactd:0.1.0-rc.1-full"
# A candidate publishes no floating tag, so the notes must not point a reader at one.
wantnot "a candidate never advertises :latest" "restactd:latest"
wantnot "a candidate never advertises :0.1" "restactd:0.1 "
wantnot "a candidate never advertises :full" "restactd:full"
hasre 'pre-?release|candidate|release candidate' && ok "a candidate's notes say it is a prerelease" || bad "a candidate's notes never say it is a prerelease"

# ---- a changelog that does not fit on a GitHub Release page (at most 125,000 characters) ---------------
long_repo() { # NAME ADDED-LINES CHANGED-LINES -> a candidate repo with that many long entries per section
  R="$(fx_repo "$TMP" "$1" 0.1.0-rc.1 rc)"
  {
    printf '# Changelog\n\n## [Unreleased]\n\nFIXTURE-INTRO text.\n\n### Upgrading\n\n- FIXTURE-UPGRADE step.\n\n### Changed\n\n'
    awk -v n="$3" 'BEGIN { for (i = 1; i <= n; i++) printf "- FIXTURE-CHANGED-%d %0900d\n", i, 0 }'
    printf '\n### Added\n\n'
    awk -v n="$2" 'BEGIN { for (i = 1; i <= n; i++) printf "- FIXTURE-ADDED-%d %0900d\n", i, 0 }'
    printf '\n### Fixed\n\n- FIXTURE-FIXED entry.\n'
  } > "$R/CHANGELOG.md"
  notes "$R" --tag v0.1.0-rc.1 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
}
long_repo long 100 40
[ "$RC" -eq 0 ] && ok "a changelog over the page limit exits 0" || bad "a changelog over the page limit exits 0" "rc=$RC stderr=[$ERR]"
[ "${#OUT}" -lt 125000 ] && ok "the page stays under GitHub's limit" || bad "the page stays under GitHub's limit" "${#OUT} bytes"
wantnot "the longest section leaves the page" "FIXTURE-ADDED-1 "
want    "its heading stays" "### Added"
want    "and links to the changelog at the tag" "https://github.com/restact/restactd/blob/v0.1.0-rc.1/CHANGELOG.md"
for s in FIXTURE-INTRO FIXTURE-UPGRADE "FIXTURE-CHANGED-40 " FIXTURE-FIXED "## Downloads"; do want "the rest stays on the page: $s" "$s"; done
long_repo fits 20 20
want    "a changelog that fits is printed whole" "FIXTURE-ADDED-20 "
wantnot "and has no link in place of a section" "blob/v0.1.0-rc.1/CHANGELOG.md"
long_repo both 150 150
[ "$RC" -eq 1 ] && [ -z "$OUT" ] && ok "a changelog still too long without its longest section is refused" || bad "a changelog still too long without its longest section is refused" "rc=$RC, ${#OUT} bytes on stdout"

# ---- the WebAssembly runner pair ------------------------------------------------------------------
R="$(fx_repo "$TMP" wasm 0.1.0 final)"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
[ "$RC" -eq 0 ] && ok "a tag with --wasm-runner-sums exits 0" || bad "a tag with --wasm-runner-sums exits 0" "rc=$RC stderr=[$ERR]"
want  "the compiler component's hash is printed whole" "$WC  wasm_compiler.wasm"
want  "the runtime component's hash is printed whole" "$WR  wasm_runner.wasm"
want  "the sha256 of the wasm SHA256SUMS file itself is printed (the pin)" "$WASM_PIN"
if printf '%s\n' "$OUT" | awk '/^## Runner hashes/{on=1;next} /^## /{on=0} on' | grep -qF "$WASM_PIN"; then ok "the pin is under Runner hashes"; else bad "the pin is under Runner hashes" "not found in that section"; fi
if printf '%s\n' "$OUT" | grep -F 'restactd-runners-v0.1.0.tar.gz' | grep -qi 'WebAssembly'; then ok "the runners row names the WebAssembly runner"; else bad "the runners row names the WebAssembly runner" "row: $(printf '%s\n' "$OUT" | grep -F 'restactd-runners-v0.1.0.tar.gz')"; fi

# ---- repo override --------------------------------------------------------------------------------
R="$(fx_repo "$TMP" repo 0.1.0 final)"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL" --repo example/fork
want    "--repo changes the repository in the verification lines" "example/fork"

# ---- inputs it must refuse ------------------------------------------------------------------------
refused() { # refused DESC REPO WORD ARGS...
  local desc="$1" d="$2" word="$3"; shift 3
  notes "$d" "$@"
  if [ "$RC" -eq 1 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -qiE -- "$word"; then ok "$desc"
  else bad "$desc" "rc=$RC (want 1) stdout=[$(printf '%s' "$OUT" | head -c 80)] (want empty) stderr=[$ERR] (want /$word/)"; fi
}
A=(--runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL")
refused "a missing CHANGELOG section is refused" "$(fx_repo "$TMP" r-missing 0.1.0 missing)" 'changelog' --tag v0.1.0 "${A[@]}"
refused "an empty CHANGELOG section is refused" "$(fx_repo "$TMP" r-empty 0.1.0 empty)" 'changelog' --tag v0.1.0 "${A[@]}"
refused "a [0.1.0-rc.1] section does not satisfy v0.1.0" "$(fx_repo "$TMP" r-prefix 0.1.0 prefix)" 'changelog' --tag v0.1.0 "${A[@]}"
R="$(fx_repo "$TMP" r-args 0.1.0 final)"
refused "a missing runner sums file is refused" "$R" 'runner|sums|SHA256SUMS' --tag v0.1.0 --runner-sums "$TMP/nope" --image-slim "$SLIM" --image-full "$FULL"
printf '%s  js_runner.wasm\n' "$JS" > "$TMP/only-js"
refused "a sums file without the Python runner is refused" "$R" 'py_runner|runner' --tag v0.1.0 --runner-sums "$TMP/only-js" --image-slim "$SLIM" --image-full "$FULL"
printf 'not-a-hash  js_runner.wasm\n%s  py_runner.wasm\n' "$PY" > "$TMP/bad-sums"
refused "a malformed runner hash is refused, not printed" "$R" 'runner|sha256|hash' --tag v0.1.0 --runner-sums "$TMP/bad-sums" --image-slim "$SLIM" --image-full "$FULL"
NOWASM=1 notes "$R" --tag v0.1.0 "${A[@]}"
if [ "$RC" -ne 0 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -qF -- 'wasm-runner-sums'; then ok "--wasm-runner-sums is required: omitting it fails, names the flag, prints nothing"; else bad "--wasm-runner-sums is required" "rc=$RC stdout=[$(printf '%s' "$OUT" | head -c 80)] stderr=[$ERR]"; fi
refused "a missing wasm runner sums file is refused" "$R" 'wasm' --tag v0.1.0 "${A[@]}" --wasm-runner-sums "$TMP/nope"
printf '%s  wasm-runner.json\n%s  wasm_compiler.wasm\n' "$WJ" "$WC" > "$TMP/wasm-no-runner"
refused "a wasm sums file without wasm_runner.wasm is refused" "$R" 'wasm_runner|wasm' --tag v0.1.0 "${A[@]}" --wasm-runner-sums "$TMP/wasm-no-runner"
printf '%s  wasm-runner.json\nnot-a-hash  wasm_compiler.wasm\n%s  wasm_runner.wasm\n' "$WJ" "$WR" > "$TMP/wasm-bad"
refused "a malformed wasm hash is refused, not printed" "$R" 'wasm|sha256|hash' --tag v0.1.0 "${A[@]}" --wasm-runner-sums "$TMP/wasm-bad"
refused "a malformed image digest is refused" "$R" 'digest' --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "latest" --image-full "$FULL"
# Security: the digest is spliced into Markdown and a shell-looking command line; text after the hex
# (a newline and a forged link, or a backtick) must be refused, never rendered.
refused "a digest with trailing text is refused" "$R" 'digest' --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "${SLIM}"$'\n[click](http://evil.example)' --image-full "$FULL"
refused "one image digest without the other is refused" "$R" 'digest|image' --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM"
refused "a repo with a space or quote is refused" "$R" 'repo' --tag v0.1.0 "${A[@]}" --repo 'a/b" && touch pwned'
refused "a bad tag is refused" "$R" 'tag|version' --tag 0.1.0 "${A[@]}"
refused "a tag with a newline is refused" "$R" 'tag|version' --tag "$(printf 'v0.1.0\n## forged')" "${A[@]}"
notes "$R"
if [ "$RC" -eq 2 ] && [ -z "$OUT" ]; then ok "no arguments is a usage error (exit 2)"; else bad "no arguments" "rc=$RC stdout=[$OUT]"; fi
if [ ! -e "$R/pwned" ]; then ok "no refused input executed anything"; else bad "a refused input created a file"; fi


# ---- dispatch rehearsal (r1): [Unreleased] stands in for a missing [X.Y.Z] -------------------------
R="$(fx_repo "$TMP" d-missing 0.0.0 missing)"
notes "$R" --dispatch --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS"
[ "$RC" -eq 0 ] && ok "a dispatch with no [0.1.0] section renders from [Unreleased]" || bad "a dispatch with no [0.1.0] section renders from [Unreleased]" "rc=$RC stderr=[$ERR]"
want "the dispatch notes carry the [Unreleased] entry" "FIXTURE-ENTRY-UNRELEASED"
R="$(fx_repo "$TMP" d-final 0.1.0 final)"
notes "$R" --dispatch --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS"
want    "a dispatch prefers the [X.Y.Z] section when it exists" "FIXTURE-ENTRY-ADDED-IN-010"
wantnot "a dispatch with a [X.Y.Z] section does not mix in [Unreleased]" "FIXTURE-ENTRY-UNRELEASED"
refused "a dispatch with an empty [Unreleased] and no [X.Y.Z] is refused" "$(fx_repo "$TMP" d-rcempty 0.0.0 rc-empty)" 'changelog|unreleased' --dispatch --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS"
# Without --dispatch a tag stays strict (the row above: "a missing CHANGELOG section is refused").
refused "a tag run (no --dispatch) with only [Unreleased] is refused" "$(fx_repo "$TMP" t-strict 0.0.0 missing)" 'changelog' --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS"

# ---- without images (a dispatch rehearsal, or a tag before PUBLISH_APPROVED) -----------------------
R="$(fx_repo "$TMP" noimg 0.1.0 final)"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS"
[ "$RC" -eq 0 ] && ok "notes without image digests still render" || bad "notes without image digests still render" "rc=$RC stderr=[$ERR]"
if [ "$RC" -eq 0 ] && ! printf '%s\n' "$OUT" | grep 'sha256:' | grep -qv '^- WIT digest: '; then ok "notes without image digests print no image digest"; else bad "notes without image digests print no image digest"; fi
want    "notes without image digests still print the runner hashes" "$JS"

# ---- --no-images: PUBLISH_APPROVED off, nothing was pushed, so no image is named -------------------
R="$(fx_repo "$TMP" noimgflag 0.1.0 final)"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL" --no-images
[ "$RC" -eq 0 ] && ok "--no-images with digests given still renders" || bad "--no-images with digests given still renders" "rc=$RC stderr=[$ERR]"
wantnot "--no-images prints no image digest" "sha256:1111"
wantnot "--no-images names no ghcr.io image" "ghcr.io"
wantnot "--no-images does not mention the -full image" '-full` image'
wantnot "--no-images has no oci verify line" "oci://"
wantnot "--no-images has no Images section" "## Images"
want    "--no-images keeps the archive verify line" "gh attestation verify <archive>"
want    "--no-images keeps the runner hashes" "$JS"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
want    "without --no-images the image section is unchanged" "ghcr.io/restact/restactd:0.1.0-full"

# ---- the compatibility baseline ---------------------------------------------------------------------
REV=e4d8db703deddfa01042eb0fbcce2fdedbb1bd81
digest_of() { # the documented recipe, computed independently of notes.sh
  local sum=(sha256sum)
  command -v sha256sum >/dev/null 2>&1 || sum=(shasum -a 256)
  (cd "$1/wit" && export LC_ALL=C && "${sum[@]}" -- *.wit) | "${sum[@]}" | cut -d' ' -f1
}
R="$(fx_repo "$TMP" base 0.1.0 final)"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
want "the baseline names the protocol revision" "- Protocol revision: restact/restact@$REV"
want "the baseline names the WIT package" "- WIT package: rest-act:plugin@0.1.0"
want "the baseline carries the WIT digest, computed independently from the fixture's wit/" "- WIT digest: sha256:$(digest_of "$R")"
want "the baseline names the conformance version" "- Conformance: restact-conformance 0.1.0"
want "a final tag's WIT status is frozen" "- WIT status: frozen."
wantnot "a final tag never says not frozen" "not frozen"
if printf '%s\n' "$OUT" | awk '/^## /{h=$0; if (h == "## Compatibility baseline") n=NR} /^## Downloads/{d=NR} /^## Verify/{v=NR} END{exit !(d && n > d && v > n)}'; then ok "the baseline sits between Downloads and Verify"; else bad "the baseline sits between Downloads and Verify"; fi
if printf '%s\n' "$OUT" | grep -A1 -x '## Compatibility baseline' | tail -1 | grep -qx ''; then ok "a blank line follows the baseline heading"; else bad "a blank line follows the baseline heading"; fi
D1="$(digest_of "$R")"
printf '// fixture types, edited\n\ninterface types {}\n' > "$R/wit/types.wit"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
if [ "$(digest_of "$R")" != "$D1" ] && has "- WIT digest: sha256:$(digest_of "$R")" && ! has "$D1"; then ok "a one-comment change to a .wit file changes the digest"; else bad "a one-comment change to a .wit file changes the digest"; fi
printf 'changed\n' > "$R/wit/README.md"; printf 'x\n' > "$R/wit/notes.txt"
notes "$R" --tag v0.1.0 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
if has "- WIT digest: sha256:$(digest_of "$R")"; then ok "files that are not .wit are outside the digest"; else bad "files that are not .wit are outside the digest"; fi
R="$(fx_repo "$TMP" base-rc 0.1.0-rc.1 rc)"
notes "$R" --tag v0.1.0-rc.1 --runner-sums "$TMP/SHA256SUMS" --image-slim "$SLIM" --image-full "$FULL"
want    "a candidate's WIT is not frozen" "- WIT status: not frozen; it may still change before the final release."
wantnot "a candidate never says frozen" "WIT status: frozen"
want    "a candidate's conformance version is the tag version" "- Conformance: restact-conformance 0.1.0-rc.1"
R="$(fx_repo "$TMP" base-nopin 0.1.0 final)"
rm "$R/release/protocol-revision"
refused "a missing protocol-revision file is refused" "$R" 'protocol' --tag v0.1.0 "${A[@]}"
for bad_rev in 'E4D8DB703DEDFA01042EB0FBCE2FDEDBB1BD81AA' 'e4d8db7' 'main' 'e4d8db703deddfa01042eb0fbcce2fdedbb1bd81 extra' ''; do
  printf '%s\n' "$bad_rev" > "$R/release/protocol-revision"
  refused "a malformed protocol-revision [$bad_rev] is refused" "$R" 'protocol' --tag v0.1.0 "${A[@]}"
done
printf 'e4d8db703deddfa01042eb0fbcce2fdedbb1bd81\ne4d8db703deddfa01042eb0fbcce2fdedbb1bd81\n' > "$R/release/protocol-revision"
refused "a protocol-revision of two lines is refused" "$R" 'protocol' --tag v0.1.0 "${A[@]}"

# The digest follows C byte order whatever the caller's locale: object.wit < object_query.wit < Zeta.wit only under C.
if locale -a 2>/dev/null | grep -qix 'en_US\.utf-\?8'; then
  R="$(fx_repo "$TMP" base-locale 0.1.0 final)"
  printf '// a\n' > "$R/wit/object.wit"; printf '// b\n' > "$R/wit/object_query.wit"; printf '// c\n' > "$R/wit/Zeta.wit"
  LOC="$(locale -a | grep -ix 'en_US\.utf-\?8' | head -n 1)"
  OUT="$( cd "$R" && LC_ALL="$LOC" ./scripts/release/notes.sh --tag v0.1.0 "${A[@]}" --wasm-runner-sums "$TMP/wasm-SHA256SUMS" 2>"$TMP/err" )"; RC=$?
  if [ "$RC" -eq 0 ] && has "- WIT digest: sha256:$(digest_of "$R")"; then ok "the digest is the C-locale recipe's under an en_US.UTF-8 caller"; else bad "the digest is the C-locale recipe's under an en_US.UTF-8 caller" "rc=$RC"; fi
else
  printf 'skip the en_US.UTF-8 digest case: the locale is not installed\n'
fi
R="$(fx_repo "$TMP" base-nested 0.1.0 final)"
mkdir "$R/wit/sub"; printf '// n\n' > "$R/wit/sub/nested.wit"
refused "a nested .wit file is refused" "$R" 'below the top level' --tag v0.1.0 "${A[@]}"
R="$(fx_repo "$TMP" base-nopkg 0.1.0 final)"
printf '// no package here\n\nworld verb {}\n' > "$R/wit/world.wit"
refused "a world.wit without a package line is refused" "$R" 'package' --tag v0.1.0 "${A[@]}"
printf 'package not a package;\n' > "$R/wit/world.wit"
refused "a malformed package line is refused" "$R" 'package' --tag v0.1.0 "${A[@]}"
rm "$R/wit/world.wit"
refused "a missing world.wit is refused" "$R" 'package' --tag v0.1.0 "${A[@]}"
if [ "$(id -u)" != 0 ]; then
  R="$(fx_repo "$TMP" base-unreadable 0.1.0 final)"
  chmod 000 "$R/wit/types.wit"
  refused "an unreadable .wit file is refused, not digested" "$R" 'over wit/\*\.wit' --tag v0.1.0 "${A[@]}"
  chmod 644 "$R/wit/types.wit"
else
  printf 'skip the unreadable .wit case: running as root\n'
fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
