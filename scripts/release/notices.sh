#!/usr/bin/env bash
# Third-party licence notices: generator and gates (restact#1750). One committed file per shipped artifact under
# release/notices/ (restactd-<T>.txt, restactd-full-<T>.txt, restact-<T>.txt, restact-conformance-<T>.txt for the three
# targets, restactd-runners.txt), a licence fingerprint and notices.lock.
#
#   notices.sh --generate [--root DIR]            rewrite release/notices from the locked dependency graphs (`make notices`;
#                                                 needs cargo-about 0.9.3, cargo and network or a warm registry)
#   notices.sh --check [--root DIR]               offline, no cargo: files, lock, config, product table and version ties
#   notices.sh --verify [--root DIR]              regenerate into a temp dir and byte-compare (`make notices-verify`)
#   notices.sh --fingerprint-check --target T     cargo fetch + metadata: the licence fingerprint of T's graphs still matches
#   notices.sh --graph-check --target T           cargo tree: every crate T's graphs build is in the committed index
# Exit 0 ok, 1 refusal (`notices: <reason>` on stderr), 2 usage. The work is in notices.py (stdlib only).
set -u
HERE="$(cd "$(dirname "$0")" && pwd -P)"
command -v python3 >/dev/null 2>&1 || { echo "notices: python3 is required" >&2; exit 1; }
exec python3 -I "$HERE/notices.py" "$@"
