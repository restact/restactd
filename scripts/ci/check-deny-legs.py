#!/usr/bin/env python3
"""Guard: the Makefile `deny` recipe and ci.yml's `supply-chain` job run the same cargo-deny legs.

Usage: check-deny-legs.py [MAKEFILE [CI_YML]]. Exit 1, naming each leg only one side runs.

A leg is one `cargo deny` invocation, compared as its argument set (manifest path, target, config,
feature flags, subcommand), so spacing, flag order, comments and a shared `$(VAR)` do not matter.
The Makefile side is read from `make -n deny` (variables expanded); the CI side from the `run:`
scripts of jobs.supply-chain.steps only, so a step name or comment cannot stand in for a leg.
Limits: a command must start with `cargo deny` (no `VAR=x` prefix), and a step's `if:` or
`continue-on-error:` is not read.
"""
import re
import shlex
import subprocess
import sys
from collections import Counter

import yaml

VALUE_FLAGS = {"--manifest-path", "--target", "--config", "--features", "--exclude", "--log-level",
               "--format", "--color", "-c", "-L", "-f"}


def leg(words):
    """Canonical form of the words after `cargo deny`: a sorted tuple of flags and flag=value pairs."""
    out, i = [], 0
    while i < len(words):
        w = words[i]
        if "=" in w and w.startswith("--"):
            w = w.replace("=", " ", 1)
        elif w in VALUE_FLAGS and i + 1 < len(words):
            i += 1
            w = f"{w} {words[i]}"
        out.append(w)
        i += 1
    return tuple(sorted(out))


def legs_of(script):
    """Every `cargo deny` invocation in a shell script (continuations joined, comments dropped)."""
    found = []
    text = script.replace("\\\n", " ")
    text = "\n".join(re.sub(r"(^|\s)#.*$", "", line) for line in text.split("\n"))
    for part in re.split(r"&&|\|\||[;|\n]", text):
        try:
            words = shlex.split(part)
        except ValueError:
            continue
        if words[:2] == ["cargo", "deny"]:
            found.append(leg(words[2:]))
    return found


def fmt(l):
    return "cargo deny " + " ".join(l)


def main():
    mk = sys.argv[1] if len(sys.argv) > 1 else "Makefile"
    ci = sys.argv[2] if len(sys.argv) > 2 else ".github/workflows/ci.yml"
    r = subprocess.run(["make", "-s", "-n", "--no-print-directory", "-f", mk, "deny"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print(f"check-deny-legs: `make -n deny` failed on {mk}: {r.stderr.strip()}", file=sys.stderr)
        return 2
    make_legs = Counter(legs_of(r.stdout))
    with open(ci, encoding="utf-8") as f:
        doc = yaml.safe_load(f)
    steps = (((doc or {}).get("jobs") or {}).get("supply-chain") or {}).get("steps")
    if not isinstance(steps, list):
        print(f"check-deny-legs: no jobs.supply-chain.steps in {ci}", file=sys.stderr)
        return 2
    ci_legs = Counter(l for s in steps if isinstance(s, dict) and isinstance(s.get("run"), str)
                      for l in legs_of(s["run"]))
    if not make_legs:
        print(f"check-deny-legs: the deny recipe in {mk} has no cargo deny line", file=sys.stderr)
        return 2
    bad = 0
    for l in sorted(make_legs - ci_legs):
        print(f"check-deny-legs: `{fmt(l)}` is in the Makefile deny recipe but not in the supply-chain job of {ci}",
              file=sys.stderr)
        bad = 1
    for l in sorted(ci_legs - make_legs):
        print(f"check-deny-legs: `{fmt(l)}` is in the supply-chain job of {ci} but not in the Makefile deny recipe",
              file=sys.stderr)
        bad = 1
    if not bad:
        print(f"check-deny-legs: ok ({sum(make_legs.values())} legs)")
    return bad


sys.exit(main())
