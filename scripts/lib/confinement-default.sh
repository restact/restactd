# shellcheck shell=bash
# The per-OS RESTACT_WORKER_CONFINEMENT rule for a script that boots a host under RESTACT_ISOLATION=process.
# Source it; it defines functions only. The host default under isolation is `required`, which refuses to start without
# Landlock (macOS never has it), so macOS gets `off` and Linux keeps the default.
#   confinement_default OS            the value for OS (Darwin -> off), nothing elsewhere
#   confinement_value OS [EXPLICIT]   EXPLICIT when non-empty, else the default; nothing means the host default
#   confinement_apply [OS]            export the result (OS defaults to `uname -s`); a value already set wins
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
