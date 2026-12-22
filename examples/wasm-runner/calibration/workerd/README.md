# workerd calibration of the wasm-runner pair

Runs the same frames as the Node driver through the pair transpiled by jco, inside the bare `workerd` runtime
(`worker.capnp`, a hand-written config; no wrangler). Prerequisites are the Node driver's: `make build-wasm-runner`
at the repository root, the shared inputs (`calibrate_export_inputs`) and `npm ci && npm run transpile` in `../node/`.
Then, in this directory, `mise exec node@22 -- npm ci` and
`mise exec node@22 -- node calibrate.mjs --run run1` (`--only validate,hash,fuel,bulk,d13`, `--filter NAME`, `--port N`)
writes `../runs/run1/workerd-*.json`. The driver starts workerd under `systemd-run --user --scope` with
`MemoryMax=8G`, times every call from outside the isolate over HTTP (a Worker's clocks do not advance during
synchronous execution), reports the instance's linear memory from the Worker and the process's resident-set
high-water mark around each call, and kills workerd by PID when it ends. Run it on a quiet machine: a timing is
only meaningful with a 1-minute load below 4. Local workerd applies no isolate memory limit, so the figures are
the instance's linear-memory peaks and the process's resident memory, not Cloudflare's per-isolate accounting.
