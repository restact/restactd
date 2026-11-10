#!/usr/bin/env bash
# Drive the deployed spike Worker; tail.jsonl holds Cloudflare's per-request cpuTime/outcome.
# usage: cf-drive.sh compile <fixture> | run <artifact-id> <input>
set -u
S=${SPIKE_DIR:?set SPIKE_DIR to the dir holding spike-key and spike/}
U=${WORKER_URL:?set WORKER_URL}
K=$(cat "$S/spike-key")
case "$1" in
  compile)
    curl -s -X POST -H "x-spike-key: $K" --data-binary @"$S/spike/$2.wasm" -D "$TMPDIR/cf-h" -o "$TMPDIR/cf-body" -w "compile $2: http %{http_code} wall %{time_total}s\n" "$U/compile?f=$2"
    grep -iE '^x-(artifact-id|ms|init-ms)' "$TMPDIR/cf-h" | tr -d '\r'
    head -c 300 "$TMPDIR/cf-body" | grep -av $'\x00' | head -3; echo ;;
  run)
    curl -s -X POST -H "x-spike-key: $K" --data-binary @"$S/spike/$4.rt.pulley" -w " | http %{http_code} wall %{time_total}s\n" "$U/run?id=$2&input=$(python3 -c 'import sys,urllib.parse;print(urllib.parse.quote(sys.argv[1]))' "$3")" ;;
esac
