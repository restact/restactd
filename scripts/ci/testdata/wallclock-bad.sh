#!/usr/bin/env bash
t0=$(date +%s)
echo "took $(( $(date +%s) - t0 ))"
start=$SECONDS
[ $((SECONDS - start)) -lt 5 ] || exit 1
end=$((SECONDS + 15))
t0=$(date +%s%N)
now_ms() { date +%s%3N; }
python3 - <<'PY'
import time
t0 = time.time()
while time.time() - t0 < 5:
    pass
end = time.time() + 30
PY
# wallclock-ok:
x=$(date +%s)
t0=$(date -u +%s)
t0=$(date '+%s')
t0=$(date +"%s")
t0=$EPOCHREALTIME
t0=$EPOCHSECONDS
[ $((${SECONDS} - t0)) -lt 5 ] || exit 1
t0 = time.time_ns()
echo "#"; t0=$SECONDS
echo ok  # wallclock-ok: this line is code, not a comment line
t0=$SECONDS
exp = time.time() + 30
t0=$(date +%s)000
t0=$SECONDS  # wallclock-okay
