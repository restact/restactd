#!/usr/bin/env bash
# Fixture: a suite with fixed temp paths. Not run, only scanned.
LOG="${TMPDIR:-/tmp}/restact-fixture.log"
HDR=/tmp/fixture.$$.hdr
OUT="$TMPDIR/fixture-out"
R=$(mktemp -d "${TMPDIR:-/tmp}/fixture-ok.XXXXXX"); SIDE=/tmp/fixture-side.log
