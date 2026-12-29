# shellcheck shell=bash
# Shared fixture builders for the scripts/release/*-test.sh suites. Sourced, never run.
# Needs: git, bash 3.2+. No cargo, no network; the lockfiles are written by hand.
#
#   fx_changelog_file PATH KIND      write a fixture CHANGELOG.md of one KIND (see below)
#   fx_repo TMP NAME WS_VERSION KIND a work repo + bare origin, on `main`, pushed and fetched;
#                                    prints the work repo's path
#   fx_pins_file PATH TAG REV X A D  write a restact-pins.env: a short header and the five assignments (values verbatim)
#   fx_pins REPO TAG REV X A D       fx_pins_file into REPO's tree, committed, pushed and fetched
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

FX_PINS_REL=plugins/restact-client/mcp/restact-pins.env
fx_pins_file() { # PATH TAG REV X86_LINUX ARM_LINUX ARM_DARWIN : the values are written as given, quoted
  mkdir -p "$(dirname "$1")"
  {
    printf '# Pinned restact release for the restact-client plugin MCP bootstrap (fixture copy).\n\n'
    printf 'RESTACT_MCP_RELEASE_TAG="%s"            # empty means no release yet\n' "$2"
    printf 'RESTACT_MCP_RELEASE_REV="%s"\n' "$3"
    printf 'SHA256_X86_64_UNKNOWN_LINUX_GNU="%s"\n' "$4"
    printf 'SHA256_AARCH64_UNKNOWN_LINUX_GNU="%s"\n' "$5"
    printf 'SHA256_AARCH64_APPLE_DARWIN="%s"\n' "$6"
  } > "$1"
}
fx_pins() { # REPO TAG REV X86_LINUX ARM_LINUX ARM_DARWIN : a pins commit on main, pushed
  fx_pins_file "$1/$FX_PINS_REL" "$2" "$3" "$4" "$5" "$6"
  ( cd "$1" && git add -A && git -c user.name=t -c user.email=t@example.invalid commit -q -m "pins" \
    && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
}

fx_tree() { # DIR WS_VERSION KIND : a lockstep workspace the real bump-version.sh --check accepts
  local d="$1" v="$2" kind="$3" s="0.1.0" c lk
  mkdir -p "$d/host/cwasm/src" "$d/host/src" "$d/conformance/src" "$d/cli/src" "$d/sdk/rust/src" "$d/scripts/release" \
    "$d/examples/word-count-sdk" "$d/examples/summarize-sdk" "$d/examples/clock-probe-sdk" "$d/examples/obj-probe-wscope-sdk" "$d/examples/obj-probe-sdk" "$d/examples/bytes-sdk" "$d/examples/http-sdk"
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
  # The crates' own docs, which bump-version.sh --check reads.
  printf '# restact\n\n```sh\nVERSION=%s\n```\n' "$v" > "$d/cli/README.md"
  printf '# restact-sdk\n\n```toml\nrestact-sdk = "%s"\n```\n' "$s" > "$d/sdk/rust/README.md"
  printf '//! ```toml\n//! restact-sdk = "%s"\n//! ```\n' "$s" > "$d/sdk/rust/src/lib.rs"
  # The release notes read the WIT package and the specification revision from the tree.
  mkdir -p "$d/wit" "$d/release"
  printf '// fixture world\n\npackage rest-act:plugin@0.1.0;\n\nworld verb {}\n' > "$d/wit/world.wit"
  printf '// fixture types\n\ninterface types {}\n' > "$d/wit/types.wit"
  printf '# wit\n\nNot part of the digest.\n' > "$d/wit/README.md"
  printf 'e4d8db703deddfa01042eb0fbcce2fdedbb1bd81\n' > "$d/release/protocol-revision"
  # preflight.sh runs `make check-notices`; the fixture's target refuses when a file named notices-fail exists.
  printf 'check-notices:\n\t@if [ -e notices-fail ]; then echo "notices: stub refusal (release/notices is stale)" >&2; exit 1; fi\n' > "$d/Makefile"
  fx_pins_file "$d/$FX_PINS_REL" "" "" "" "" ""
  printf '[package]\nname = "restact-sdk"\nversion = "%s"\nedition = "2021"\n' "$s" > "$d/sdk/rust/Cargo.toml"
  printf '# Changelog\n\n## [Unreleased]\n\n- An SDK entry.\n' > "$d/sdk/rust/CHANGELOG.md"
  for lk in sdk/rust examples/word-count-sdk examples/summarize-sdk examples/clock-probe-sdk examples/obj-probe-wscope-sdk examples/obj-probe-sdk examples/bytes-sdk examples/http-sdk; do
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
  git init -q --bare -b main "$tmp/$name.git"
  ( cd "$d" && git init -q -b main . && git remote add origin "$tmp/$name.git" && git add -A \
    && git -c user.name=t -c user.email=t@example.invalid commit -q -m "release $v" \
    && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
  printf '%s' "$d"
}
