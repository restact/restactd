#!/usr/bin/env bash
# Structure checks for release.yml, docker.yml and the release-build action (restact#485 T11).
# The predicates, the good fixtures and the mutants are in workflow-structure-test.py.
set -u
cd "$(dirname "$0")/../.." || exit 2
exec python3 -I scripts/release/workflow-structure-test.py --check-tmpdir
