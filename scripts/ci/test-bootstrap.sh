#!/usr/bin/env bash
# Static check (restact#480): scripts/bootstrap.sh installs the tools the first commit and `make ci`
# need, and the versions it and mise.toml pin match what CI installs. Reads files only; installs nothing.
# shellcheck disable=SC2015  # `cond && ok || bad` is the reporting idiom; ok never fails
set -u
SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }

B=${RESTACT_TEST_BOOTSTRAP:-scripts/bootstrap.sh}
CI=${RESTACT_TEST_CI_YML:-.github/workflows/ci.yml}
M=${RESTACT_TEST_MISE:-mise.toml}

bash -n "$B" && ok "bootstrap.sh parses" || bad "bootstrap.sh does not parse"

# The code of a script: no comment lines, and no line that is only `echo "one quoted hint"`. A line that
# echoes and then does something else (`echo x; sudo …`) stays.
code() { grep -vE "^[[:space:]]*(#|echo[[:space:]]+(\"[^\"]*\"|'[^']*')([[:space:]]*>&2)?[[:space:]]*\$)" "$1"; }

# The gate tools, as the script must install and check them, and as mise.toml must pin them.
want="actionlint cargo-about cargo-deny cargo-nextest gitleaks node shellcheck zizmor"
sorted() { tr ' ' '\n' | grep -v '^$' | sort | tr '\n' ' '; }

# The exact mise.toml key of a tool (a backend key like "aqua:o/r/name" stays whole), as `mise install` must be given it.
mise_key() { sed -n "s/^\(\"\{0,1\}\([a-z]*:[A-Za-z0-9_.\/-]*\/\)\{0,1\}$1\"\{0,1\}\) = .*/\1/p" "$M" | head -n 1; }
want_install=""
for t in $want; do want_install="$want_install $(mise_key "$t")"; done
# `mise install …` line: the real one, not an echo hint.
installed=$(code "$B" | sed -n 's/^[[:space:]]*mise install[[:space:]]\{1,\}\(.*\)$/\1/p' | head -n 1 | sorted)
[ "$installed" = "$(echo "$want_install" | sorted)" ] && ok "bootstrap.sh runs mise install for mise.toml's keys: $installed" \
  || bad "bootstrap.sh 'mise install' installs '$installed', want mise.toml's keys '$(echo "$want_install" | sorted)'"
# `for t in …; do` check loop.
checked=$(code "$B" | sed -n 's/^[[:space:]]*for t in \(.*\); do[[:space:]]*$/\1/p' | head -n 1 | sorted)
[ "$checked" = "$(echo "$want" | sorted)" ] && ok "bootstrap.sh checks: $checked" \
  || bad "bootstrap.sh checks '$checked' in its tool loop, want '$(echo "$want" | sorted)'"
for t in $want; do
  grep -qE "^\"?([a-z]+:[A-Za-z0-9_./-]+/)?$t\"? = " "$M" && ok "mise.toml pins $t" || bad "mise.toml does not pin $t"
done

# Python gates: PyYAML and jsonschema come from the hashed lock. Every real pip install line, here and in the
# workflows, is hashed (--require-hashes), takes wheels only (--only-binary :all:, so no build backend runs) and
# installs a lock: the full one, or for ci.yml's plugins job the PyYAML-only one.
R=scripts/ci/requirements.txt
RP=scripts/ci/requirements-plugins.txt
pip_rules() { # file [other lock] -> prints the problems
  local f="$1" other="${2:-$R}" lines
  lines=$(code "$f" | grep -E 'pip3? +install')
  [ -n "$lines" ] || { echo "no pip install line"; return; }
  printf '%s\n' "$lines" | grep -vq -e '--require-hashes' && echo "a pip install line without --require-hashes"
  printf '%s\n' "$lines" | grep -vq -e '--only-binary :all:' && echo "a pip install line without --only-binary :all:"
  printf '%s\n' "$lines" | grep -vE -e "-r ($R|$other)([[:space:]]|\$)" | grep -q . && echo "a pip install line that does not install the lock"
}
pp=$(pip_rules "$B" | head -3 | tr '\n' '|')
{ [ -z "$pp" ] && grep -q '^pyyaml==' "$R" && grep -q '^jsonschema==' "$R"; } \
  && ok "bootstrap.sh pip-installs the hashed, pinned pyyaml + jsonschema requirements" || bad "bootstrap.sh pip install lines: ${pp:-the lock lacks a pin}"
pp=$(pip_rules "$CI" "$RP" | head -3 | tr '\n' '|')
[ -z "$pp" ] && ok "every pip install in ci.yml is hashed, wheels only, and installs a lock" || bad "ci.yml pip install lines: $pp"
for wf in .github/workflows/*.yml .github/actions/*/action.yml; do
  [ "$wf" != .github/workflows/ci.yml ] && grep -qE 'pip3? +install' "$wf" || continue
  pp=$(pip_rules "$wf" | head -3 | tr '\n' '|')
  [ -z "$pp" ] && ok "every pip install in $wf is hashed, wheels only, and installs requirements.txt" || bad "$wf pip install lines: $pp"
done
# The PyYAML-only lock belongs to the plugins job alone, and pins the same PyYAML files as the full lock.
plugin_jobs=$(awk '/^  [A-Za-z0-9_-]+:/{job=$1} index($0, "requirements-plugins.txt") && /pip install/{print job}' "$CI" | tr '\n' ' ')
[ "$plugin_jobs" = "plugins-static: " ] && ok "only ci.yml's plugins-static job installs $RP" \
  || bad "$RP is installed by '$plugin_jobs', want 'plugins-static: '"
[ "$(grep -c '^[A-Za-z0-9].*==' "$RP" 2>/dev/null)" = 1 ] && ok "$RP holds one requirement" || bad "$RP must hold PyYAML and nothing else"
yaml_pin() { awk '/^[A-Za-z0-9]/{on=($1 ~ /^pyyaml==/)} on && !/^ *#/' "$1" 2>/dev/null; }
[ -n "$(yaml_pin "$RP")" ] && [ "$(yaml_pin "$RP")" = "$(yaml_pin "$R")" ] \
  && ok "$RP pins the same PyYAML files as $R" || bad "$RP does not pin the same PyYAML files as $R (regenerate both)"

# The script must not need root. Only lines that start with echo are ignored.
if code "$B" | grep -qE '(^|[^[:alnum:]_-])sudo[[:space:]]'; then bad "bootstrap.sh calls sudo"; else ok "bootstrap.sh never calls sudo"; fi

# Versions: mise.toml must equal the CI pin.
mise_ver() { sed -n "s/^\"\{0,1\}\([a-z]*:[A-Za-z0-9_.\/-]*\/\)\{0,1\}$1\"\{0,1\} = \"\([0-9.]*\)\".*/\2/p" "$M" | head -n 1; }
ci_pin() { sed -n "s/^ *tool: $1@\\([0-9.]*\\).*/\\1/p" "$CI" | head -n 1; }
ci_nx=$(ci_pin cargo-nextest)
[ -n "$ci_nx" ] && [ "$(mise_ver cargo-nextest)" = "$ci_nx" ] \
  && ok "cargo-nextest: mise.toml matches CI ($ci_nx)" || bad "cargo-nextest: mise.toml '$(mise_ver cargo-nextest)' vs CI '$ci_nx'"
ci_deny=$(ci_pin cargo-deny)
[ -n "$ci_deny" ] && [ "$(mise_ver cargo-deny)" = "$ci_deny" ] \
  && ok "cargo-deny: mise.toml matches CI ($ci_deny)" || bad "cargo-deny: mise.toml '$(mise_ver cargo-deny)' vs CI '$ci_deny'"
# cargo-about (third-party notices, release/notices): the mise.toml key is `"github:EmbarkStudios/cargo-about"`. The release
# workflow's runners job is the one that runs it (`make notices-verify`), so that is where the install pin is tied.
REL=${CI%/*}/release.yml
rel_pin() { sed -n "s/^ *tool: $1@\\([0-9.]*\\).*/\\1/p" "$REL" | head -n 1; }
ci_ab=$(rel_pin cargo-about)
[ -n "$ci_ab" ] && [ "$(mise_ver cargo-about)" = "$ci_ab" ] \
  && ok "cargo-about: mise.toml matches release.yml ($ci_ab)" || bad "cargo-about: mise.toml '$(mise_ver cargo-about)' vs release.yml '$ci_ab'"
ab_all=$(grep -cE '^ *tool: cargo-about' "$REL")
ab_d=$(sed -n 's/^ *tool: cargo-about@\([0-9.]*\) *$/\1/p' "$REL" | sort -u | wc -l | tr -d ' ')
[ "$ab_all" -ge 1 ] && [ "$ab_d" -eq 1 ] && ok "every release.yml cargo-about install carries one exact pin" \
  || bad "release.yml: want every 'tool: cargo-about' line pinned to one X.Y.Z ($ab_all installs, $ab_d distinct pins)"
grep -qE '^"github:EmbarkStudios/cargo-about" = "[0-9]+\.[0-9]+\.[0-9]+"' "$M" \
  && ok "mise.toml pins cargo-about under its github backend key" || bad "mise.toml has no \"github:EmbarkStudios/cargo-about\" = \"X.Y.Z\" line"
# The shellcheck pin is installed in more than one job (static for actionlint, plugins-static for the skill lint):
# every install must carry mise.toml's version.
sc_all=$(grep -cE '^ *tool: shellcheck' "$CI")
sc_pinned=$(grep -cE '^ *tool: shellcheck@[0-9.]+ *$' "$CI")
sc_mise=$(mise_ver shellcheck)
sc_wrong=$(sed -n 's/^ *tool: shellcheck@\([0-9.]*\) *$/\1/p' "$CI" | grep -vxF "$sc_mise" | sort -u | tr '\n' ' ' || true)
if [ "$sc_all" -ge 1 ] && [ "$sc_all" -eq "$sc_pinned" ] && [ -n "$sc_mise" ] && [ -z "$sc_wrong" ]; then
  ok "shellcheck: all $sc_all ci.yml installs match mise.toml ($sc_mise)"
else
  bad "shellcheck: mise.toml '$sc_mise' vs ci.yml installs ($sc_pinned pinned of $sc_all; differing: ${sc_wrong:-none})"
fi
ci_zz=$(ci_pin zizmor)
[ -n "$ci_zz" ] && [ "$(mise_ver zizmor)" = "$ci_zz" ] \
  && ok "zizmor: mise.toml matches CI ($ci_zz)" || bad "zizmor: mise.toml '$(mise_ver zizmor)' vs CI '$ci_zz'"
ci_al=$(sed -n 's/^ *ACTIONLINT_VERSION: *\([0-9.]*\).*/\1/p' "$CI" | head -n 1)
[ -n "$ci_al" ] && [ "$(mise_ver actionlint)" = "$ci_al" ] \
  && ok "actionlint: mise.toml matches CI ($ci_al)" || bad "actionlint: mise.toml '$(mise_ver actionlint)' vs CI '$ci_al'"
ci_gl=$(sed -n 's/^ *GITLEAKS_VERSION: *\([0-9.]*\).*/\1/p' "$CI" | head -n 1)
[ -n "$ci_gl" ] && [ "$(mise_ver gitleaks)" = "$ci_gl" ] \
  && ok "gitleaks: mise.toml matches CI ($ci_gl)" || bad "gitleaks: mise.toml '$(mise_ver gitleaks)' vs CI '$ci_gl'"

# Every install in bootstrap.sh is --locked at an exact version: the cargo install/binstall lines are the ones
# inside install_pinned, and each install_pinned call passes one of the two pins (or a literal X.Y.Z).
# shellcheck disable=SC2016 # the literal text is what we look for
unpinned=$(code "$B" | grep -E 'cargo[[:space:]]+b?install([[:space:]]|$)|(^[[:space:]]*|[;&|][[:space:]]*)cargo-binstall([[:space:]]|$)' \
  | grep -vxE '[[:space:]]*cargo (binstall -y --locked "\$bin@\$ver"|install --locked --version "\$ver" "\$bin")' || true)
[ -z "$unpinned" ] && ok "every cargo install in bootstrap.sh is --locked at a pinned version" \
  || bad "bootstrap.sh installs without --locked at a pinned version: $unpinned"
# shellcheck disable=SC2016
loose=$(code "$B" | grep -E '^[[:space:]]*install_pinned[[:space:]]' \
  | grep -vxE '[[:space:]]*install_pinned [a-z-]+ ("\$WASM_TOOLS_VERSION"|"\$CARGO_COMPONENT_VERSION"|[0-9]+\.[0-9]+\.[0-9]+)' || true)
[ -z "$loose" ] && ok "every install_pinned call passes an exact version" \
  || bad "an install_pinned call passes something other than an exact version: $loose"
# shellcheck disable=SC2016
for call in 'install_pinned wasm-tools "$WASM_TOOLS_VERSION"' 'install_pinned cargo-component "$CARGO_COMPONENT_VERSION"' \
            'WASM_TOOLS_VERSION="$(mise_wasm_tools_pin)"'; do
  code "$B" | grep -qxF "$call" && ok "bootstrap.sh runs: $call" || bad "bootstrap.sh does not run: $call"
done
wt=$(mise_ver wasm-tools)
# No override: bootstrap.sh reads mise.toml at its own default path, beside its scripts/ directory.
boot_wt=$(bash "$B" --print-ci-pins 2>/dev/null | sed -n 's/^wasm-tools=//p')
[ -n "$wt" ] && [ "$boot_wt" = "$wt" ] && ok "bootstrap.sh reads the wasm-tools pin from mise.toml ($wt)" \
  || bad "bootstrap.sh reads wasm-tools '$boot_wt' from mise.toml, the test reads '$wt'"
# Every documented cargo-component install, in any tracked Markdown file (or a fixture tree), carries CI's pin
# and --locked.
docs_cc=$(ci_pin cargo-component); docs_re=${docs_cc//./\\.}
install_re='cargo[[:space:]]+b?install[[:space:]].*cargo-component|cargo-binstall[[:space:]].*cargo-component'
if [ -n "${RESTACT_TEST_DOCS_ROOT:-}" ]; then
  doc_hits=$(grep -rnE --include='*.md' "$install_re" "$RESTACT_TEST_DOCS_ROOT" || true)
else
  git rev-parse --is-inside-work-tree >/dev/null 2>&1 || bad "the docs scan needs a git checkout (or RESTACT_TEST_DOCS_ROOT)"
  doc_hits=$(git ls-files -z -- '*.md' | xargs -0 grep -nE "$install_re" || true)
fi
doc_bad=$(printf '%s\n' "$doc_hits" | grep -v '^$' \
  | grep -vE -- "--locked.*(--version[[:space:]]+$docs_re|cargo-component@$docs_re)([[:space:]]|\$)|(--version[[:space:]]+$docs_re|cargo-component@$docs_re)([[:space:]].*)?--locked" || true)
[ -n "$docs_cc" ] && [ -z "$doc_bad" ] && ok "every documented cargo-component install is --locked at $docs_cc" \
  || bad "a documented cargo-component install is not --locked at '$docs_cc': $doc_bad"

# Mutations: each copy must turn this test red through its own check. The copies sit in a mirror of the repository
# layout (scripts/bootstrap.sh beside mise.toml and .github/workflows/ci.yml), as bootstrap.sh reads its pins
# relative to its own directory; an unmodified copy is the control.
if [ -z "${RESTACT_TEST_BOOTSTRAP_MUTANT:-}" ]; then
  mut=$(mktemp -d "${TMPDIR:-/tmp}/test-bootstrap.XXXXXX")
  mkdir -p "$mut/scripts" "$mut/.github/workflows" "$mut/nodocs"
  cp "$CI" "$mut/.github/workflows/ci.yml"; cp "$M" "$mut/mise.toml"
  # run_mut LABEL EXPECTED-FAIL-TEXT [DOCS-ROOT]: red, and red through the expected check.
  run_mut() {
    if RESTACT_TEST_BOOTSTRAP_MUTANT=1 RESTACT_TEST_BOOTSTRAP="$mut/scripts/bootstrap.sh" RESTACT_TEST_DOCS_ROOT="${3:-$mut/nodocs}" \
         bash "$SELF" >"$mut/out" 2>&1; then
      bad "mutant passed: $1"
    elif grep -qF "FAIL $2" "$mut/out"; then
      ok "mutant fails: $1"
    else
      bad "mutant $1 failed, but not with 'FAIL $2': $(grep FAIL "$mut/out" | head -n 3)"
    fi
  }
  cp "$B" "$mut/scripts/bootstrap.sh"
  RESTACT_TEST_BOOTSTRAP_MUTANT=1 RESTACT_TEST_BOOTSTRAP="$mut/scripts/bootstrap.sh" RESTACT_TEST_DOCS_ROOT="$mut/nodocs" \
    bash "$SELF" >"$mut/out" 2>&1 && ok "control: the unmodified copy passes" \
    || bad "control: the unmodified copy fails: $(grep FAIL "$mut/out" | head -n 3)"
  while IFS='|' read -r what expect expr; do
    sed -E "$expr" "$B" > "$mut/scripts/bootstrap.sh"
    run_mut "$what" "$expect"
  done <<'MUTANTS'
wasm-tools install commented out|bootstrap.sh does not run: install_pinned wasm-tools|s/^install_pinned wasm-tools/# &/
cargo-component install deleted|bootstrap.sh does not run: install_pinned cargo-component|/^install_pinned cargo-component/d
wasm-tools read from another file|bootstrap.sh reads wasm-tools ''|s/RESTACT_BOOTSTRAP_MISE:-mise.toml/RESTACT_BOOTSTRAP_MISE:-Cargo.toml/
a range passed to install_pinned|an install_pinned call passes something other|s/^install_pinned cargo-component .*/&\ninstall_pinned wkg "^0.10"/
an unlocked cargo-binstall|bootstrap.sh installs without --locked|s/^install_pinned cargo-component .*/&\ncargo-binstall -y wkg/
an unpinned cargo install|bootstrap.sh installs without --locked|s/^install_pinned cargo-component .*/&\ncargo  install wkg/
binstall without --locked|bootstrap.sh installs without --locked|s/cargo binstall -y --locked/cargo binstall -y/
a pip install that may build from source|bootstrap.sh pip install lines: a pip install line without --only-binary|s/ --only-binary :all://
a pip install without hashes|bootstrap.sh pip install lines: a pip install line without --require-hashes|s/ --require-hashes//
MUTANTS
  cp "$B" "$mut/scripts/bootstrap.sh"
  for line in 'cargo install --locked cargo-component' 'cargo binstall cargo-component' \
              "cargo install cargo-component --version $docs_cc" "cargo install cargo-component --locked --version ${docs_cc%.*}.99"; do
    rm -rf "$mut/docs"; mkdir -p "$mut/docs"
    # shellcheck disable=SC2016 # literal Markdown fences
    printf '```sh\n%s\n```\n' "$line" > "$mut/docs/README.md"
    run_mut "documented '$line'" "a documented cargo-component install is not --locked" "$mut/docs"
  done
  for line in "cargo install cargo-component --locked --version $docs_cc" "cargo install --locked cargo-component@$docs_cc" \
              "cargo binstall --version $docs_cc --locked cargo-component"; do
    printf '%s\n' "$line" > "$mut/docs/README.md"
    RESTACT_TEST_BOOTSTRAP_MUTANT=1 RESTACT_TEST_DOCS_ROOT="$mut/docs" bash "$SELF" >"$mut/out" 2>&1 \
      && ok "documented '$line' passes" || bad "documented '$line' fails: $(grep FAIL "$mut/out")"
  done
  rm -rf "$mut"
fi

# cargo-component has one version, pinned at every ci.yml install; bootstrap reads the first. A format change in ci.yml is reported apart from
# a bootstrap failure; then bootstrap.sh's own extraction (--print-ci-pins) must return that same value.
ci_cc_n=$(grep -cE '^ *tool: cargo-component@' "$CI")
ci_cc_all=$(grep -cE '^ *tool: cargo-component' "$CI")
ci_cc_d=$(sed -n 's/^ *tool: cargo-component@\([0-9.]*\).*/\1/p' "$CI" | sort -u | wc -l)
ci_cc=$(ci_pin cargo-component)
if [ "$ci_cc_n" -lt 1 ] || [ "$ci_cc_n" -ne "$ci_cc_all" ] || [ "$ci_cc_d" -ne 1 ] || [ -z "$ci_cc" ]; then
  bad "ci.yml format: want every 'tool: cargo-component' line pinned to one X.Y.Z (found $ci_cc_n pinned of $ci_cc_all, $ci_cc_d distinct)"
else
  ok "every ci.yml cargo-component install carries one pin ($ci_cc)"
  boot_cc=$(RESTACT_BOOTSTRAP_CI_YML=$(realpath "$CI") bash "$B" --print-ci-pins 2>/dev/null | sed -n 's/^cargo-component=//p')
  [ "$boot_cc" = "$ci_cc" ] && ok "bootstrap.sh reads the cargo-component pin from ci.yml ($boot_cc)" \
    || bad "bootstrap.sh reads cargo-component '$boot_cc' from ci.yml, the test reads '$ci_cc'"
  # shellcheck disable=SC2016 # the literal assignment text is what we look for
  grep -qF 'CARGO_COMPONENT_VERSION="$(ci_cargo_component_pin)"' "$B" \
    && ok "bootstrap.sh installs the cargo-component version it reads from ci.yml" \
    || bad "bootstrap.sh does not set CARGO_COMPONENT_VERSION from ci_cargo_component_pin"
fi

# Mutation: the bare `cargo-nextest` install word (not in mise's registry) must fail the install-keys check.
if [ -z "${RESTACT_TEST_BOOTSTRAP_MUTANT:-}" ]; then
  mut=$(mktemp -d "${TMPDIR:-/tmp}/test-bootstrap.XXXXXX")
  sed 's#"aqua:nextest-rs/nextest/cargo-nextest"#cargo-nextest#' "$B" > "$mut/bootstrap.sh"
  if RESTACT_TEST_BOOTSTRAP_MUTANT=1 RESTACT_TEST_BOOTSTRAP="$mut/bootstrap.sh" bash scripts/ci/test-bootstrap.sh >"$mut/out" 2>&1; then
    bad "a bootstrap.sh installing the bare cargo-nextest name passed this test"
  else ok "a bootstrap.sh installing the bare cargo-nextest name fails this test"; fi
  rm -rf "$mut"
fi

exit $fail
