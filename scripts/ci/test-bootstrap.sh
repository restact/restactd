#!/usr/bin/env bash
# Static check (restact#480): scripts/bootstrap.sh installs the tools the first commit and `make ci`
# need, and the versions it and mise.toml pin match what CI installs. Reads files only; installs nothing.
# shellcheck disable=SC2015  # `cond && ok || bad` is the reporting idiom; ok never fails
set -u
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
want="actionlint cargo-deny gitleaks node shellcheck zizmor"
sorted() { tr ' ' '\n' | grep -v '^$' | sort | tr '\n' ' '; }

# `mise install …` line: the real one, not an echo hint.
installed=$(code "$B" | sed -n 's/^[[:space:]]*mise install[[:space:]]\{1,\}\(.*\)$/\1/p' | head -n 1 | sorted)
[ "$installed" = "$(echo "$want" | sorted)" ] && ok "bootstrap.sh runs mise install for: $installed" \
  || bad "bootstrap.sh 'mise install' installs '$installed', want '$(echo "$want" | sorted)'"
# `for t in …; do` check loop.
checked=$(code "$B" | sed -n 's/^[[:space:]]*for t in \(.*\); do[[:space:]]*$/\1/p' | head -n 1 | sorted)
[ "$checked" = "$(echo "$want" | sorted)" ] && ok "bootstrap.sh checks: $checked" \
  || bad "bootstrap.sh checks '$checked' in its tool loop, want '$(echo "$want" | sorted)'"
for t in $want; do
  grep -qE "^$t = " "$M" && ok "mise.toml pins $t" || bad "mise.toml does not pin $t"
done

# Python gates: every real pip install line installs the pinned requirements file, which names both packages.
R=scripts/ci/requirements.txt
pipn=$(code "$B" | grep -c 'pip install')
pipbad=$(code "$B" | grep 'pip install' | grep -vc -e '-r scripts/ci/requirements.txt')
{ [ "$pipn" -ge 1 ] && [ "$pipbad" -eq 0 ] && grep -q '^pyyaml==' "$R" && grep -q '^jsonschema==' "$R"; } \
  && ok "bootstrap.sh pip-installs the pinned pyyaml + jsonschema requirements" || bad "bootstrap.sh has no real 'pip install -r $R' (or the file lacks a pin)"

# The script must not need root. Only lines that start with echo are ignored.
if code "$B" | grep -qE '(^|[^[:alnum:]_-])sudo[[:space:]]'; then bad "bootstrap.sh calls sudo"; else ok "bootstrap.sh never calls sudo"; fi

# Versions: mise.toml must equal the CI pin.
mise_ver() { sed -n "s/^$1 = \"\\([0-9.]*\\)\".*/\\1/p" "$M" | head -n 1; }
ci_pin() { sed -n "s/^ *tool: $1@\\([0-9.]*\\).*/\\1/p" "$CI" | head -n 1; }
ci_deny=$(ci_pin cargo-deny)
[ -n "$ci_deny" ] && [ "$(mise_ver cargo-deny)" = "$ci_deny" ] \
  && ok "cargo-deny: mise.toml matches CI ($ci_deny)" || bad "cargo-deny: mise.toml '$(mise_ver cargo-deny)' vs CI '$ci_deny'"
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

# Every cargo install in bootstrap.sh names a version and --locked. wasm-tools comes from mise.toml's pin.
# shellcheck disable=SC2016 # the literal text is what we look for
unpinned=$(code "$B" | grep -E 'cargo (b)?install ' | grep -vE -- '--locked.*(--version "\$ver"|"\$bin@\$ver")' || true)
[ -z "$unpinned" ] && ok "every cargo install in bootstrap.sh is --locked at a pinned version" \
  || bad "bootstrap.sh has an install without --locked and a pinned version: $unpinned"
wt=$(mise_ver wasm-tools)
# shellcheck disable=SC2016
[ -n "$wt" ] && grep -qF 'install_pinned wasm-tools "$WASM_TOOLS_VERSION"' "$B" \
  && grep -qF "sed -n 's/^wasm-tools = " "$B" \
  && ok "bootstrap.sh installs wasm-tools at mise.toml's pin ($wt)" \
  || bad "bootstrap.sh does not install wasm-tools at mise.toml's pin ('$wt')"
# The install commands the README and the docs show carry CI's cargo-component pin.
D=${RESTACT_TEST_DOCS_ROOT:-.}
docs_cc=$(ci_pin cargo-component)
doc_bad=$(grep -rnE 'cargo install cargo-component' "$D/README.md" "$D/docs" --include='*.md' \
  | grep -vE -- "--locked --version $docs_cc( |\$)" || true)
[ -n "$docs_cc" ] && [ -z "$doc_bad" ] && ok "README.md and docs/ install cargo-component --locked --version $docs_cc" \
  || bad "a documented cargo-component install is not --locked --version '$docs_cc': $doc_bad"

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

exit $fail
