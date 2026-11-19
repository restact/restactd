# shellcheck shell=bash
# One private run directory per black-box suite run, so two lanes running the same suite on one machine never
# share (or truncate) each other's logs and capture files. Source it (never execute it).
#
#   run_dir_init <suite>    create RUN_DIR (mktemp -d, mode 700); exit 2 if that fails
#   run_dir_finish <status> remove RUN_DIR on 0; on failure keep it and print its path to stderr
#
# No EXIT trap here: suites already install one that stops their host by port, and a second would replace or
# reorder it. Call run_dir_finish "$rc" (rc captured as $? first) from that cleanup, after the host stops.

run_dir_init() {
  RUN_DIR=$(mktemp -d "${TMPDIR:-/tmp}/restact-$1.XXXXXX") || { echo "run_dir_init: mktemp -d failed" >&2; exit 2; }
  chmod 700 "$RUN_DIR" || { echo "run_dir_init: chmod failed on $RUN_DIR" >&2; exit 2; }
  # After a signal, bash runs the EXIT trap with $? still set to the last command's status (usually 0), so the
  # suite's cleanup would delete the evidence of an interrupted or timed-out run; exiting makes $? the real status.
  # A repeated signal (timeout sends one to the child, then the group; a second Ctrl-C) is ignored during cleanup,
  # which would otherwise end before it names the kept directory; KILL still stops a hung one.
  trap "trap '' INT TERM HUP; exit 130" INT; trap "trap '' INT TERM HUP; exit 143" TERM; trap "trap '' INT TERM HUP; exit 129" HUP
}

run_dir_finish() {
  [ -n "${RUN_DIR:-}" ] || return 0
  if [ "${1:-1}" -eq 0 ]; then rm -rf "$RUN_DIR"; else echo "run files kept in $RUN_DIR" >&2; fi
}
