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

# Every gate tool is installed or checked by the script, and pinned in mise.toml (python tools aside).
for t in gitleaks cargo-deny shellcheck node; do
  grep -qE "^$t = " "$M" && ok "mise.toml pins $t" || bad "mise.toml does not pin $t"
  grep -q "$t" "$B" && ok "bootstrap.sh handles $t" || bad "bootstrap.sh does not mention $t"
done
grep -q 'pyyaml jsonschema' "$B" && ok "bootstrap.sh installs PyYAML + jsonschema" || bad "bootstrap.sh does not install PyYAML + jsonschema"

# The script must not need root.
if grep -qE '(^|[^[:alnum:]_-])sudo[[:space:]]' <(grep -v '^[[:space:]]*#' "$B" | grep -v 'echo'); then bad "bootstrap.sh calls sudo"; else ok "bootstrap.sh never calls sudo"; fi

# Versions: mise.toml must equal the CI pin.
mise_ver() { sed -n "s/^$1 = \"\\([0-9.]*\\)\".*/\\1/p" "$M" | head -n 1; }
ci_deny=$(sed -n 's/^ *tool: cargo-deny@\([0-9.]*\).*/\1/p' "$CI" | head -n 1)
[ -n "$ci_deny" ] && [ "$(mise_ver cargo-deny)" = "$ci_deny" ] \
  && ok "cargo-deny: mise.toml matches CI ($ci_deny)" || bad "cargo-deny: mise.toml '$(mise_ver cargo-deny)' vs CI '$ci_deny'"
ci_gl=$(sed -n 's/^ *GITLEAKS_VERSION: *\([0-9.]*\).*/\1/p' "$CI" | head -n 1)
[ -n "$ci_gl" ] && [ "$(mise_ver gitleaks)" = "$ci_gl" ] \
  && ok "gitleaks: mise.toml matches CI ($ci_gl)" || bad "gitleaks: mise.toml '$(mise_ver gitleaks)' vs CI '$ci_gl'"
# cargo-component has one source of truth, the CI step, which bootstrap.sh reads at run time.
ci_cc=$(sed -n 's/^ *tool: cargo-component@\([0-9.]*\).*/\1/p' "$CI" | head -n 1)
[ -n "$ci_cc" ] && grep -q 'tool: cargo-component@' "$B" && ok "bootstrap.sh reads the cargo-component pin from ci.yml ($ci_cc)" \
  || bad "bootstrap.sh does not read the cargo-component pin from ci.yml"

exit $fail
