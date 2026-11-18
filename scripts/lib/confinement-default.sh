# shellcheck shell=bash
# The one rule for RESTACT_WORKER_CONFINEMENT in a script that boots a host under RESTACT_ISOLATION=process.
# Source it (never execute it); it defines functions only and touches no variable until one is called.
#
# Under process isolation the host's own default is `required`, which refuses to start where Landlock is
# unavailable. macOS never has it, so a script run there must pass `off`; on Linux the default stands, so a
# kernel or container without Landlock fails loudly instead of being hidden from a test.
#
#   confinement_default OS            prints the value to pass on OS (`Darwin` -> off), nothing elsewhere
#   confinement_value OS [EXPLICIT]   EXPLICIT when non-empty, else the default; nothing means "the host's own default"
#   confinement_apply [OS]            exports RESTACT_WORKER_CONFINEMENT for every host this shell starts (OS defaults to
#                                     `uname -s`); an explicit value already in the environment wins
confinement_default() {
  case "${1:-}" in Darwin) printf 'off' ;; esac
}

confinement_value() {
  if [ -n "${2:-}" ]; then printf '%s' "$2"; else confinement_default "${1:-}"; fi
}

confinement_apply() {
  local v
  v="$(confinement_value "${1:-$(uname -s)}" "${RESTACT_WORKER_CONFINEMENT:-}")"
  [ -z "$v" ] || { RESTACT_WORKER_CONFINEMENT="$v"; export RESTACT_WORKER_CONFINEMENT; }
}
