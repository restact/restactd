# shellcheck shell=bash
# A monotonic clock for suite timing bounds. $SECONDS, `date +%s` and python time.time() follow the wall
# clock, which a runner can step (NTP, a manual set), so an elapsed bound reads this instead (restact#2050).
# Source it (never execute it):  . "$(dirname "${BASH_SOURCE[0]}")/lib/mono.sh"
#   mono_ms   integer milliseconds since an arbitrary fixed point
#   mono_s    whole seconds on the same clock (the $SECONDS replacement)
# Only differences mean anything. Linux reads /proc/uptime with no exec; elsewhere (macOS) python3's
# time.monotonic(), picked once here so every call in one run reads the same source.
# A single curl call is better timed with curl's -w '%{time_total}'.
if [ -r /proc/uptime ]; then
  mono_ms() { local up _; read -r up _ </proc/uptime || return 1; up=${up/./}; echo $((10#$up * 10)); }
else
  mono_ms() { python3 -c 'import time; print(int(time.monotonic() * 1000))'; }
fi
mono_s() { local ms; ms=$(mono_ms) || return 1; echo $((ms / 1000)); }
