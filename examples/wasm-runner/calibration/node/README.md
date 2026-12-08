# Node calibration of the wasm-runner pair

Runs the same frames as the harness's `calibrate_*` tests through `wasm_compiler.wasm` and `wasm_runner.wasm`
transpiled by jco, on Node 22, so the published figures cover a host that has no native Wasmtime. From this
directory: `make build-wasm-runner` at the repository root; then
`cargo test --release --manifest-path ../../harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_export_inputs`
writes the shared inputs to `inputs/`; `mise exec node@22 -- npm ci && mise exec node@22 -- npm run transpile`
writes `gen/` from `WASM_RUNNER_PAIR_DIR` (relative to the repository root) or the local build, and `gen/PAIR.json` with that pair's sha256s; `mise exec node@22 -- node --expose-gc calibrate.mjs --run run1` writes `../runs/run1/node-*.json`
(items `validate`, `hash`, `fuel`, `bulk`, `d13`; `--only` picks some, `--filter` picks `validate` inputs by name). Run it
on a quiet machine: a timing is only meaningful with a 1-minute load below 4. `../assemble.mjs --runs run1,run2`
joins two runs of the native and Node items into `../results.json`. The memory figure is the sum of the core
memories' byte length after the call, which never shrinks, so it is the instance's peak and must equal the native
harness's figure to the 64 KiB page.

`package.json` overrides jco-std's exact `minimatch` pin to a release with the GHSA-g3hv-75wg-m249 and GHSA-3924-r96c-gp9w fixes. jco-std
declares minimatch but never imports it. Drop the override once a jco-std release pins a fixed minimatch.

The `tar` override takes tar 7's advisories out of the tree (a security fix, so it skips the dependency cooldown).
`@bytecodealliance/weval` asks for `tar ^7` but only its installer uses tar, and nothing here calls the installer.
