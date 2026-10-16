#!/usr/bin/env bash
# Render the REST:ACT Internet-Draft: kramdown-rfc -> xml2rfc -> .txt + .html.
#
#   ./scripts/render-draft.sh [path/to/draft.md]
#
# Toolchain notes (this machine):
#   * kramdown-rfc is a --user-install gem; its bin lives under ~/.gem/ruby/<abi>/bin
#     and needs GEM_HOME set so Ruby can find the gem itself.
#   * xml2rfc needs a Python with a complete hashlib; the pyenv python3 here is
#     missing blake2b, so we build a venv from Homebrew's python.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DRAFT="${1:-$ROOT/spec/draft-byrd-restact-protocol-00.md}"
base="${DRAFT%.md}"

# kramdown-rfc (Ruby). ABI dir is MAJOR.MINOR.0 for the running ruby.
abi="$(ruby -e 'puts RUBY_VERSION.sub(/\.\d+$/, ".0")')"
export GEM_HOME="$HOME/.gem/ruby/$abi"
export PATH="$GEM_HOME/bin:$PATH"

# xml2rfc (Python venv from a hashlib-complete interpreter).
VENV="${RESTACT_RFC_VENV:-${TMPDIR:-/tmp}/restact-rfc-venv}"
if [ ! -x "$VENV/bin/xml2rfc" ]; then
  PY="$(command -v /opt/homebrew/bin/python3 || command -v python3)"
  "$PY" -m venv "$VENV"
  "$VENV/bin/pip" install --quiet xml2rfc
fi

# Run in the draft's directory so kramdown-rfc's .refcache/ always lands there
# (spec/.refcache/), not wherever the script happened to be invoked from.
draftdir="$(dirname "$DRAFT")"
stem="$(basename "${DRAFT%.md}")"
cd "$draftdir"
kramdown-rfc "$(basename "$DRAFT")" > "$stem.xml"
"$VENV/bin/xml2rfc" --text --html "$stem.xml"
echo "Rendered: $draftdir/$stem.txt  $draftdir/$stem.html"
