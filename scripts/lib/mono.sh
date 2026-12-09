# shellcheck shell=bash
# Monotonic clock (mono_ms, mono_s) for elapsed-time checks, so a wall-clock step cannot change a measured interval.
# Source it; a single curl call is better timed with curl's -w '%{time_total}'.

mono_ms() { python3 -c 'import time; print(time.monotonic_ns() // 1000000)'; }
mono_s() { python3 -c 'import time; print(int(time.monotonic()))'; }
