# shellcheck shell=bash
# One private run directory per black-box suite run, so two lanes running the same suite on one machine never
# share (or truncate) each other's logs and capture files. Source it (never execute it).
#
#   run_dir_init <suite>    create RUN_DIR (mktemp -d, mode 700); exit 2 if that fails
#   run_dir_finish <status> remove RUN_DIR on 0; on failure keep it and print its path to stderr
#
# No trap here: suites already install an EXIT trap that stops their host by port, and a second trap would
# replace or reorder it. Call run_dir_finish "$rc" (rc captured as $? first) from that cleanup, after the host stops.

run_dir_init() {
  RUN_DIR=$(mktemp -d "${TMPDIR:-/tmp}/restact-$1.XXXXXX") || { echo "run_dir_init: mktemp -d failed" >&2; exit 2; }
  chmod 700 "$RUN_DIR" || { echo "run_dir_init: chmod failed on $RUN_DIR" >&2; exit 2; }
  export RUN_DIR
}

run_dir_finish() {
  [ -n "${RUN_DIR:-}" ] || return 0
  if [ "${1:-1}" -eq 0 ]; then rm -rf "$RUN_DIR"; else echo "run files kept in $RUN_DIR" >&2; fi
}
