# shellcheck shell=bash
# Monotonic clock for elapsed bounds (mono_ms, mono_s): the wall clock can be stepped. Source it; only
# differences mean anything. Linux reads /proc/uptime with no exec, elsewhere python3's time.monotonic().
if [ -r /proc/uptime ]; then
  mono_ms() { local up _; read -r up _ </proc/uptime || return 1; up=${up/./}; echo $((10#$up * 10)); }
else
  mono_ms() { python3 -c 'import time; print(int(time.monotonic() * 1000))'; }
fi
mono_s() { local ms; ms=$(mono_ms) || return 1; echo $((ms / 1000)); }
