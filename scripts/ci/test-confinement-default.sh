#!/usr/bin/env bash
# Selftest of lib/confinement-default.sh (OS passed in, so Darwin runs on Linux) and of check-confinement-default.sh against
# fixtures written here. The literal variable name is built from $V so this file is not itself a hit for the guard.
set -u
cd "$(dirname "$0")/../.." || exit 2
. scripts/lib/confinement-default.sh
tmp="$(mktemp -d "${TMPDIR:-/tmp}/confinement-selftest.XXXXXX")" || exit 2
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
eq()  { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: want '$2', got '$3'"; fi; }

eq "Darwin defaults to off" off "$(confinement_default Darwin)"
eq "Linux has no default" "" "$(confinement_default Linux)"
eq "an empty OS has no default" "" "$(confinement_default '')"
eq "an explicit value beats the Darwin default" best-effort "$(confinement_value Darwin best-effort)"
eq "an explicit value on Linux is kept" required "$(confinement_value Linux required)"
eq "an empty explicit value falls back to the Darwin default" off "$(confinement_value Darwin '')"
eq "an empty explicit value on Linux stays unset" "" "$(confinement_value Linux '')"
eq "apply on Darwin exports off" off "$(unset RESTACT_WORKER_CONFINEMENT; confinement_apply Darwin; printf '%s' "${RESTACT_WORKER_CONFINEMENT-}")"
eq "apply on Darwin keeps an explicit value" required "$(export RESTACT_WORKER_CONFINEMENT=required; confinement_apply Darwin; printf '%s' "$RESTACT_WORKER_CONFINEMENT")"
eq "apply on Linux leaves it unset" "" "$(unset RESTACT_WORKER_CONFINEMENT; confinement_apply Linux; printf '%s' "${RESTACT_WORKER_CONFINEMENT-}")"
eq "apply on Darwin reaches a child process" off "$(unset RESTACT_WORKER_CONFINEMENT; confinement_apply Darwin; sh -c 'printf %s "$RESTACT_WORKER_CONFINEMENT"')"

chk=scripts/ci/check-confinement-default.sh
V=RESTACT_ISOLATION
SRC_HOST='. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"'
SRC_RULE='. "$(dirname "${BASH_SOURCE[0]}")/lib/confinement-default.sh"'
# fx NAME BODY: write $tmp/NAME.sh
fx() { printf '#!/usr/bin/env bash\n%s\n' "$2" >"$tmp/$1.sh"; }
# want NAME fire|pass [LINE]: the guard's verdict on $tmp/NAME.sh
want() {
  local out rc
  out="$("$chk" "$tmp/$1.sh" 2>&1)"; rc=$?
  case "$2:$rc" in
    fire:1) if [ -n "${3:-}" ] && ! printf '%s\n' "$out" | grep -q "^$tmp/$1.sh:$3:"; then bad "$1: fires but not at line $3: $out"; else ok "$1 fires"; fi ;;
    pass:0) ok "$1 passes" ;;
    *) bad "$1: want $2, exit $rc: $out" ;;
  esac
}

# The shapes a boot takes: env prefix, a start-helper argument, a conditional word, export, docker -e, quoted, variable.
fx env_prefix "env $V=process ./restactd";                         want env_prefix fire 2
fx helper_arg "run_conf process-isolation $V=process FOO=1";       want helper_arg fire     # a start-helper argument
fx cond_word  "env \${2:+$V=process} ./restactd";                  want cond_word fire      # a ${2:+...} word
fx export_it  "export $V=process";                                 want export_it fire
fx docker_e   "docker run -e $V=process \"\$IMAGE\"";                      want docker_e fire
fx quoted     "env $V=\"process\" ./restactd";                     want quoted fire
fx squoted    "env $V='process' ./restactd";                       want squoted fire
fx var_value  "env $V=\$iso ./restactd";                           want var_value fire
fx brace_val  "env $V=\${ISO} ./restactd";                         want brace_val fire
fx comment    "# $V=process is only a comment
./restactd";                                                       want comment pass
fx other_val  "env $V=thread ./restactd";                          want other_val pass

# The rule: sourcing test-host.sh is enough; the confinement lib needs a call too, and the path must be the real one.
fx host_src   "$SRC_HOST
env $V=process ./restactd";                                        want host_src pass
fx rule_call  "$SRC_RULE
confinement_apply
env $V=process ./restactd";                                        want rule_call pass
fx rule_value "$SRC_RULE
c=\"\$(confinement_value Linux)\"
env $V=process ./restactd";                                        want rule_value pass
fx bare_src   "$SRC_RULE
env $V=process ./restactd";                                        want bare_src fire       # source with the call deleted
fx call_only  "confinement_apply
env $V=process ./restactd";                                        want call_only fire      # a call with no source
fx decoy_host ". ./lib/not-test-host.sh
env $V=process ./restactd";                                        want decoy_host fire
fx decoy_rule ". ./lib/not-confinement-default.sh
confinement_apply
env $V=process ./restactd";                                        want decoy_rule fire
fx src_comment "# . ./lib/test-host.sh
env $V=process ./restactd";                                        want src_comment fire

# The allowlist: an entry passes a file, a reasonless entry fails, a stale entry fails.
printf '# fixture\n%s  # reviewed exception\n' "$tmp/env_prefix.sh" >"$tmp/allow.txt"
"$chk" --allow "$tmp/allow.txt" "$tmp/env_prefix.sh" >/dev/null 2>&1; eq "an allowlisted file passes" 0 "$?"
printf '%s\n' "$tmp/env_prefix.sh" >"$tmp/allow-noreason.txt"
"$chk" --allow "$tmp/allow-noreason.txt" "$tmp/env_prefix.sh" >/dev/null 2>&1; eq "an entry without a reason fails" 1 "$?"
printf '%s  # reason\n' "$tmp/comment.sh" >"$tmp/allow-stale.txt"
out="$("$chk" --allow "$tmp/allow-stale.txt" "$tmp/comment.sh" 2>&1)"; rc=$?
eq "an entry for a file that no longer boots under isolation fails" 1 "$rc"
printf '%s\n' "$out" | grep -q 'stale allowlist entry' && ok "the stale entry is named" || bad "no stale-entry line: $out"

# A Makefile or workflow cannot source anything, so a hit there needs an entry.
printf 'run:\n\tenv %s=process ./restactd\n' "$V" >"$tmp/Makefile"
"$chk" "$tmp/Makefile" >/dev/null 2>&1; eq "a Makefile recipe booting under isolation fails" 1 "$?"
# The default scan must keep the Makefile and the workflows, which cannot be passed as fixtures.
dl="$("$chk" --list)"
for want_f in Makefile .github/workflows/ci.yml scripts/release/smoke.sh; do
  printf '%s\n' "$dl" | grep -qx "$want_f" && ok "the default scan includes $want_f" || bad "the default scan lacks $want_f"
done
printf '%s\n' "$dl" | grep -q '^\.github/actions/.*\.yml$' && ok "the default scan includes the composite actions" || bad "the default scan lacks .github/actions"
[ "$fail" -eq 0 ] && echo "check-confinement-default selftest: ok"
exit "$fail"
