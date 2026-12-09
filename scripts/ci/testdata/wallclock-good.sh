#!/usr/bin/env bash
exp=$(( $(date +%s) + 3600 ))
p=$(printf '{"sub":"a","exp":%s}' "$(( $(date +%s) + 86400 ))")
TAG="r$$x$(date +%s)"
# a comment may name $SECONDS and date +%s and time.time() freely
POLL_SECONDS=5  # mentions $SECONDS only in a trailing comment
out=$(curl -gs -w '%{time_total}' "$URL")
python3 - <<'PY'
import time
t0 = time.monotonic()
while time.monotonic() - t0 < 5:
    pass
tok = {"exp": int(time.time()) + 3600}
PY
now=$(date +%s)  # wallclock-ok: a signed request timestamp the host checks against its own clock
# wallclock-ok: the volume EPOCH stamp is compared across runs
echo "$(date +%s)" > "$VOL/EPOCH"
h=$(printf '{"exp":%s}' "$(date -u +%s)")
local exp=$(( $(date '+%s') + 5 ))
