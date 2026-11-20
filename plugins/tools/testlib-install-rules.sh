#!/usr/bin/env bash
# testlib-install-rules.sh — sourced by the plugin tests: the rule the docs' install
# commands must follow, checked by an independent reader (testlib-install-oracle.py).

TI_ORACLE="$(dirname "${BASH_SOURCE[0]}")/testlib-install-oracle.py"

# ti_problems <plugins-dir> <pins-file> — one line per violation; none when docs and pins agree.
ti_problems() { python3 -I "$TI_ORACLE" "$1" "$2"; }

# ti_count <plugins-dir> — how many canonical install commands of ours the docs carry.
ti_count() { python3 -I "$TI_ORACLE" --count "$1"; }
