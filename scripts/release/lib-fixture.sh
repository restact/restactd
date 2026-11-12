# shellcheck shell=bash
# Shared fixture builders for the scripts/release/*-test.sh suites. Sourced, never run.
# Needs: git, bash 3.2+. No cargo, no network; the lockfiles are written by hand.
#
#   fx_changelog_file PATH KIND      write a fixture CHANGELOG.md of one KIND (see below)
#   fx_repo TMP NAME WS_VERSION KIND a work repo + bare origin, on `main`, pushed and fetched;
#                                    prints the work repo's path
#
# KINDs of CHANGELOG:
#   final        empty [Unreleased], a non-empty [0.1.0] section, an older [0.0.9]
#   rc           non-empty [Unreleased] only
#   rc-empty     [Unreleased] with nothing under it
#   missing      non-empty [Unreleased] and [0.0.9], no [0.1.0]
#   empty        [0.1.0] heading with only blank lines under it
#   blank        [0.1.0] heading with whitespace-only lines under it
#   prefix       only a [0.1.0-rc.1] section (must not satisfy v0.1.0)
#   upgrading    final, with an "### Upgrading" subsection in [0.1.0]

fx_changelog_file() { # PATH KIND
  local f="$1" kind="$2"
  {
    printf '# Changelog\n\nAll notable changes are recorded here.\n\n'
    case "$kind" in
      final|upgrading)
        printf '## [Unreleased]\n\n## [0.1.0] - 2026-11-02\n\n### Added\n\n- FIXTURE-ENTRY-ADDED-IN-010 the first release.\n\n'
        [ "$kind" = upgrading ] && printf '### Upgrading\n\n- FIXTURE-UPGRADE-NOTE move the data directory.\n\n'
        printf '## [0.0.9] - 2026-10-01\n\n- FIXTURE-ENTRY-OLD-009 an older entry.\n' ;;
      rc)
        printf '## [Unreleased]\n\n### Added\n\n- FIXTURE-ENTRY-UNRELEASED a candidate entry.\n' ;;
      rc-empty)
        printf '## [Unreleased]\n\n## [0.0.9] - 2026-10-01\n\n- FIXTURE-ENTRY-OLD-009 an older entry.\n' ;;
      missing)
        printf '## [Unreleased]\n\n- FIXTURE-ENTRY-UNRELEASED not yet released.\n\n## [0.0.9] - 2026-10-01\n\n- FIXTURE-ENTRY-OLD-009 an older entry.\n' ;;
      empty)
        printf '## [Unreleased]\n\n## [0.1.0] - 2026-11-02\n\n\n\n## [0.0.9] - 2026-10-01\n\n- FIXTURE-ENTRY-OLD-009 an older entry.\n' ;;
      blank)
        printf '## [Unreleased]\n\n## [0.1.0] - 2026-11-02\n   \n\t\n  \n## [0.0.9] - 2026-10-01\n\n- FIXTURE-ENTRY-OLD-009 an older entry.\n' ;;
      prefix)
        printf '## [Unreleased]\n\n## [0.1.0-rc.1] - 2026-10-30\n\n- FIXTURE-ENTRY-RC1 a candidate.\n' ;;
      *) echo "fx_changelog_file: unknown kind $kind" >&2; return 1 ;;
    esac
  } > "$f"
}

fx_tree() { # DIR WS_VERSION KIND : a lockstep workspace the real bump-version.sh --check accepts
  local d="$1" v="$2" kind="$3" s="0.1.0" c lk
  mkdir -p "$d/host/cwasm/src" "$d/host/src" "$d/conformance/src" "$d/cli/src" "$d/sdk/rust/src" "$d/scripts/release" \
    "$d/examples/word-count-sdk" "$d/examples/summarize-sdk" "$d/examples/clock-probe-sdk" "$d/examples/obj-probe-sdk" "$d/examples/bytes-sdk" "$d/examples/http-sdk"
  for c in host/cwasm host conformance cli sdk/rust; do : > "$d/$c/src/lib.rs"; done
  cat > "$d/Cargo.toml" <<TOML
[workspace]
resolver = "2"
members = ["host", "host/cwasm", "conformance", "cli"]
exclude = ["sdk", "examples"]

[workspace.package]
version = "$v"
edition = "2021"

[workspace.dependencies]
restact-cwasm = { path = "host/cwasm", version = "=$v" }
TOML
  printf '[package]\nname = "restactd"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\nrestact-cwasm.workspace = true\n' > "$d/host/Cargo.toml"
  printf '[package]\nname = "restact-cwasm"\nversion.workspace = true\nedition.workspace = true\n' > "$d/host/cwasm/Cargo.toml"
  printf '[package]\nname = "restact-conformance"\nversion.workspace = true\nedition.workspace = true\n' > "$d/conformance/Cargo.toml"
  printf '[package]\nname = "restact"\nversion.workspace = true\nedition = "2021"\n' > "$d/cli/Cargo.toml"
  cat > "$d/Cargo.lock" <<LOCK
version = 4

[[package]]
name = "restact"
version = "$v"

[[package]]
name = "restact-conformance"
version = "$v"

[[package]]
name = "restact-cwasm"
version = "$v"

[[package]]
name = "restactd"
version = "$v"
dependencies = [
 "restact-cwasm",
]
LOCK
  fx_changelog_file "$d/CHANGELOG.md" "$kind"
  printf '[package]\nname = "restact-sdk"\nversion = "%s"\nedition = "2021"\n' "$s" > "$d/sdk/rust/Cargo.toml"
  printf '# Changelog\n\n## [Unreleased]\n\n- An SDK entry.\n' > "$d/sdk/rust/CHANGELOG.md"
  for lk in sdk/rust examples/word-count-sdk examples/summarize-sdk examples/clock-probe-sdk examples/obj-probe-sdk examples/bytes-sdk examples/http-sdk; do
    printf 'version = 4\n\n[[package]]\nname = "restact-sdk"\nversion = "%s"\n' "$s" > "$d/$lk/Cargo.lock"
  done
}

fx_repo() { # TMP NAME WS_VERSION KIND -> prints the work repo path
  local tmp="$1" name="$2" v="$3" kind="$4" d="$1/$2" here s
  here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  fx_tree "$d" "$v" "$kind"
  for s in bump-version.sh preflight.sh notes.sh; do
    [ -f "$here/$s" ] && cp "$here/$s" "$d/scripts/release/$s" && chmod +x "$d/scripts/release/$s"
  done
  [ -f "$here/../check-release-gate.sh" ] && cp "$here/../check-release-gate.sh" "$d/scripts/check-release-gate.sh" && chmod +x "$d/scripts/check-release-gate.sh"
  git init -q --bare -b main "$tmp/$name.git"
  ( cd "$d" && git init -q -b main . && git remote add origin "$tmp/$name.git" && git add -A \
    && git -c user.name=t -c user.email=t@example.invalid commit -q -m "release $v" \
    && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
  printf '%s' "$d"
}
