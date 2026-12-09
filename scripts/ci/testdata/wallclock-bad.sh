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
