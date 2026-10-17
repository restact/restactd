#!/usr/bin/env bash
# classify-changes.sh — decide whether a change set needs the heavy CI jobs (restact#365).
#
# stdin : changed paths, one per line, repo-relative (e.g. `git diff --name-only --no-renames`).
# stdout: `heavy=true` or `heavy=false` (a single line; CI appends it to $GITHUB_OUTPUT).
#
# `heavy=false` ONLY when there is at least one path AND every path is on the skip-list below.
# Anything else — an unknown path, an empty list, a blank line — is `heavy=true`: a mistake here
# must cost minutes, never a silently skipped gate.
#
# Skip-list (each entry verified 2026-10-17 as read by NO heavy job: no `include_str!`, no
# fixture, no script and no black-box suite reads it; the always-running `static` and
# `plugins-static` jobs still cover the ones that lint it):
#   docs/**              prose + design assets; read only by plugins-check (plugins-static, always runs),
#                        check-old-name (static) and seed-docs.sh (manual; no CI step calls it)
#   spec/decisions/**    ADRs; read only by adr-check and check-old-name (static)
#   .claude/**           agent/skill/hook config; read by nothing in CI except check-old-name (static)
#   *.md at the top level (README, CLAUDE, AGENTS, DEFERRED, DEMO, TODO)   no crate includes them
#   LICENSE* at the top level
# Deliberately NOT on the list: mcp/**/*.md (mcp/src/guide.rs include_str!s its guide), plugins/**
# (plugins-e2e drives the shipped scripts and skills), openapi/**, site/**, wit/**, .github/**,
# scripts/**, Makefile, Cargo.*, and every source file.
set -eu

skippable() {
  case "$1" in
    docs/*|spec/decisions/*|.claude/*) return 0 ;;
    */*) return 1 ;;                        # any other nested path is heavy
    *.md|LICENSE|LICENSE.*|LICENSE-*) return 0 ;;   # top-level files only (no '/')
  esac
  return 1
}

seen=0
while IFS= read -r p || [ -n "$p" ]; do
  seen=1
  if ! skippable "$p"; then
    echo "heavy=true"
    exit 0
  fi
done
if [ "$seen" -eq 1 ]; then echo "heavy=false"; else echo "heavy=true"; fi
