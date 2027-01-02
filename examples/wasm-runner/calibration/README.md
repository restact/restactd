# Calibration of the wasm-runner pair

The measured costs behind H6 and H12 of [the reference page](../../../docs/reference/wasm-runner.md#calibration): compile time and compiler peak memory against component size, the in-runner hash cost, inner fuel per second, and the memory of a RUN. `results.json` is the record the page renders; each figure there names its key.

| Part | What it measures | How to run it |
|---|---|---|
| `../harness/tests/calibrate.rs` | The native half: Wasmtime running the pair, and a child process compiling on the same Wasmtime with restactd's engine configuration (not the compile-child binary). | `cargo test --release --manifest-path ../harness/Cargo.toml --test calibrate -- --ignored --test-threads=1 --nocapture` |
| `node/` | The pair transpiled by jco, on Node 22. | [`node/README.md`](node/README.md) |
| `workerd/` | The same transpiled pair inside bare `workerd`. | [`workerd/README.md`](workerd/README.md) |
| `assemble.mjs` | The only writer of `results.json`. Joins the runs and the anchors files: `node assemble.mjs --runs run1,run2 --rerun run3 --workerd w1,w2`. | after the three parts above |
| `calibrate_bulk` | The native bulk-operation items alone (a 512 MiB `memory.fill`, `memory.copy`, one `memory.grow` to the cap, and instantiating a 512 MiB memory): the time of one RUN frame and the fuel it settled with, written to `runs/<run>/bulk_ops.json`. The Node and workerd drivers have the same items (`--only bulk`, `node-bulk.json`, `workerd-bulk.json`). | `WASM_RUNNER_PAIR_DIR=<pair directory> CALIBRATION_RUN=<run> cargo test --release --manifest-path ../harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_bulk --nocapture` |
| `calibrate_anchors` | Re-measures a fixed set on one pair in about two and a half minutes and writes `runs/anchors-<label>.json`; `assemble.mjs` folds it into `results.json`. | `WASM_RUNNER_PAIR_DIR=<pair directory, relative to the repository root> CALIBRATION_ANCHOR_LABEL=<label> cargo test --release --manifest-path ../harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_anchors --nocapture` |

The raw runs are in `runs/`, which git ignores.

The compiler build declares a 1024 MiB maximum, so a VALIDATE point whose unbounded peak is above it traps in every leg and the anchors, and counts as refused, not accepted. Each leg records it as `refused_at_maximum`, with the peak at or below the maximum (the last growth that succeeded), which is not the point's need. The native leg reads the compiler's stderr as ADR-0162 H14 does and records the host's answer (`refusal`); only a memory answer is `refused_at_maximum`, and any other trap is recorded as `trapped` with the crash answer and listed apart as a crash. The workerd leg keeps the compiler's stderr and does the same. The Node leg records the label only: it has no stderr capture, so `refusal` is absent. `assemble.mjs` publishes a refused point as above 1024 MiB, never at a measured peak: the tables count it at just above the maximum and say `at least`. The native compile child's growth (restactd's engine in a separate process, killed at 8 GiB) is published beside it under that name, and it ranks the largest need. `node --test trapped.test.mjs assemble.test.mjs` pins this on synthetic runs (`fixtures/`, `synthetic.mjs`); `make test-wasm-runner` runs it.

## One pair for every figure

Every leg measures the pair in `WASM_RUNNER_PAIR_DIR` when it is set (a path relative to the repository root, or absolute), else the local build in `examples/wasm-runner/target/wasm-runner`. Each native item records the sha256s of the pair it loaded (`pair`); `node/transpile.mjs` records the pair it transpiled in `node/gen/PAIR.json`, which the Node and workerd drivers report as `meta.sha256`. `assemble.mjs` refuses runs that measured different pairs, naming the runs and sha256 prefixes. For the published figures, point every leg at the release pair, so that the measured pair is the published pair.

`results.json` also records `pair_inputs`: a fingerprint of the committed files and Dockerfile stages that decide the release pair's bytes, so a change to any of them shows up without a build. They are `examples/wasm-runner/` (except `calibration/`, `harness/`, `tests/`, `README.md` and `clippy.toml`), the `*.wit` files under `wit/`, `host/src/wasm_exec/component_count.rs`, `scripts/release/wasm-runner-inner.sh`, and the `rust-toolchain` and `wasm-runner` stages of `release/build.Dockerfile` (comments, blank lines and trailing spaces do not count). `make check-calibration-inputs` compares the recorded value with `HEAD` and fails when they differ, or while `pair_inputs` has never been recorded. There are two ways out: a full re-run (below), or, when `make release-runners` still builds the sha256s in `pair_sha256`, the anchors fold (`assemble.mjs --fold-anchors` of the release anchors, see "The wasm-runner calibration" in `docs/project/releasing.md`). The fold's anchors must come from a fresh `make release-runners` of this head; the release workflow's calibrated-pair check is the backstop if they do not. A full assemble and the release fold record the new fingerprint through `assemble.mjs`, which reads it from committed files only and refuses to write while an input has uncommitted changes; a fold of the local anchors leaves it as it was. Never edit `pair_inputs` by hand.

## A full re-run

Commit every input to the pair first: `assemble.mjs` records the fingerprint of `HEAD` and refuses a dirty input. From the repository root, with a quiet machine (1-minute load below 4) and each step on its own:

```sh
make release-runners
make build-wasm-runner
make build-wasm-runner-variant
scripts/build-js-runner.sh
scripts/build-py-runner.sh
export WASM_RUNNER_PAIR_DIR=dist/runners/wasm-runner
export CALIBRATION_VARIANT_DIR="$PWD/examples/wasm-runner/target/wasm-runner-no-pool-parity"
cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_export_inputs
cd examples/wasm-runner/calibration/node
mise exec node@22 -- npm ci
mise exec node@22 -- npm run transpile
cd ../../../..
for run in run1 run2 run3; do
  CALIBRATION_RUN=$run cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml --test calibrate -- --ignored --test-threads=1 --nocapture
  (cd examples/wasm-runner/calibration/node && mise exec node@22 -- node --expose-gc calibrate.mjs --run $run)
done
(cd examples/wasm-runner/calibration/workerd && mise exec node@22 -- npm ci && for run in w1 w2; do mise exec node@22 -- node calibrate.mjs --run $run; done)
CALIBRATION_ANCHOR_LABEL=release cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_anchors --nocapture
(unset WASM_RUNNER_PAIR_DIR; CALIBRATION_ANCHOR_LABEL=local cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_anchors --nocapture)
node examples/wasm-runner/calibration/assemble.mjs --runs run1,run2 --rerun run3 --workerd w1,w2
```

`make build-wasm-runner-variant` builds the compiler without its pool-parity check, from the tracked files in the working tree. `calibrate_translation_cost` times the scripting runners' VALIDATE on it as well when `CALIBRATION_VARIANT_DIR` (an absolute path) names its directory, so `translation_cost` in `results.json` shows what the check costs. Without the variable `without_pool_parity` is `null`, and `assemble.mjs` says so. The variant is a local build, like the one from `make build-wasm-runner`.

`run3` is the third run of the points the first two disagree on. The loop above measures every point, which is always enough. To measure only the points needed, stop the loop after `run2`, make an empty `runs/run3`, assemble with `--rerun run3`, and read the points from `reruns.points`: each is marked `not re-run`. Then set `CALIBRATION_POINTS='name|name'` for the native tests, and run the Node items whole with `--only validate,hash` (the names without `node-`; `--filter` takes one substring and each call replaces the item's file). A point with no name needs its whole item. Do this before the anchors: with `WASM_RUNNER_PAIR_DIR` set, a run of every native test also writes `runs/anchors-local.json`. A workerd run that starts above a load of 4 does not count. The input export reads the local JavaScript and Python runner builds as real-world components. `assemble.mjs` takes `pair_sha256` from the release anchors and `local_build_sha256` from the local ones, so skipping either leaves the old pair's sha256s in `results.json`. `measured_pair_sha256_ab` is the pair the first two runs recorded, and is absent when they recorded more than one.

## Bulk operations

Wasmtime charges fuel for `memory.copy`, `memory.fill`, `memory.init` and the table bulk operations after they run, and `memory.grow` is charged one fuel per 64 KiB page while it zeroes its new region, so one operation runs to completion with no fuel check (H6). `bulk_ops` in `results.json` is what one costs at the inner memory cap (`limits.max_inner_memory`, 512 MiB): `fill_512mib`, `copy_512mib` (512 MiB less 64 KiB, overlapping), `grow_to_512mib` (one `memory.grow` from one page to the cap) and `instantiate_512mib` (a module whose initial memory is the cap), for each of `native`, `node` and `workerd`. Each fixture is a tiny hand-written core module in a verb component (`calibration_shapes::bulk`) that does that one operation and returns, run with a fuel grant that covers the charge. An item records `ms` (the median of the runs joined; the lower of the two middle values for two runs), `fuel_charged` (the fuel the frame settled with, read by the native and Node legs; null on workerd, which does not report it), the pair's `pair_sha256`, and the runs it joined (`run_ids`, and `runs_ms` in the same order, so a slow run stays visible). `fuel_charged` is the whole frame's, including the fixture's own 13 fuel; instantiating is charged nothing. The time is the whole frame too, so the fill, the copy and the instantiation each include instantiating their 512 MiB memory, which `instantiate_512mib` shows alone.

A bulk measurement does not need the multi-hour run. With `WASM_RUNNER_PAIR_DIR` set to the release pair, run two of each leg on a quiet machine and fold them in:

```sh
export WASM_RUNNER_PAIR_DIR=dist/runners/wasm-runner
cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_export_bulk_inputs
(cd examples/wasm-runner/calibration/node && mise exec node@22 -- npm ci && mise exec node@22 -- npm run transpile)
(cd examples/wasm-runner/calibration/workerd && mise exec node@22 -- npm ci)
for run in b1 b2; do
  CALIBRATION_RUN=$run cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_bulk
  (cd examples/wasm-runner/calibration/node && mise exec node@22 -- node --expose-gc calibrate.mjs --run $run --only bulk)
done
(cd examples/wasm-runner/calibration/workerd && for run in wb1 wb2; do mise exec node@22 -- node calibrate.mjs --run $run --only bulk; done)
node examples/wasm-runner/calibration/assemble.mjs --fold-bulk b1,b2,wb1,wb2
node examples/wasm-runner/calibration/render.mjs
```

`--fold-bulk` replaces `bulk_ops` and `bulk_ops_missing` in `results.json` and touches nothing else; it refuses a run whose pair is not `pair_sha256`, naming the run and the sha256 prefixes. A full assemble joins the same items from the runs it is given, and a full re-run measures them with the rest.

## Memory cap

Each native compile runs in a child process under

```sh
systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0
```

A pathological component can need several GiB, and an uncapped one would take the machine with it. A child the cap kills is recorded as over the cap, and a larger size of the same shape is not run. A workerd run uses the same cap.

## Method and quiet machines

A timing is only meaningful with a 1-minute load below 4, so each item records its load at the start. Each figure is the lower of two runs that agree (within 10%, or within 10 ms when both are under 100 ms); a point that missed that is run a third time. Peaks must agree to the 64 KiB page.

Nothing here runs in CI. The measurements need a quiet machine and a long time; the release process re-runs them when the pair changes (see [Releasing](../../../docs/project/releasing.md#the-wasm-runner-calibration)).
