#!/usr/bin/env bash
# Fixture: boots a host under process isolation and takes no confinement rule. Not run, only scanned.
. ./lib/run-dir.sh
env RESTACT_ISOLATION=process ./restactd
