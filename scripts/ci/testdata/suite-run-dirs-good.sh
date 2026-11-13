#!/usr/bin/env bash
# Fixture: a suite whose per-run files live in one mktemp -d directory. Not run, only scanned.
# A comment may name ${TMPDIR:-/tmp}/restact-fixture.log without failing.
RUN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/restact-fixture.XXXXXX")"
LOG="$RUN_DIR/host.log"
sf="$(mktemp "${TMPDIR:-/tmp}/fixture-sse.XXXXXX")"
echo "/usr/tmp/x and a/tmp/y are not temp roots"
"~/tmp/x is a home path, not a temp root"
