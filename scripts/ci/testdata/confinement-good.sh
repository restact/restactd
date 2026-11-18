#!/usr/bin/env bash
# Fixture: the rule is sourced. A comment naming RESTACT_ISOLATION=process does not count. Not run, only scanned.
. "$(dirname "${BASH_SOURCE[0]}")/lib/confinement-default.sh"
confinement_apply
env RESTACT_ISOLATION=process ./restactd
