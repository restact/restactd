# Calibration of the wasm-runner pair

The measured costs behind H6 and H12 of [the reference page](../../../docs/reference/wasm-runner.md#calibration): compile time and compiler peak memory against component size, the in-runner hash cost, inner fuel per second, and the memory of a RUN. `results.json` is the record the page renders; each figure there names its key.

| Part | What it measures | How to run it |
|---|---|---|
| `../harness/tests/calibrate.rs` | The native half: Wasmtime running the pair, and a child process compiling on the same Wasmtime with restactd's engine configuration (not the compile-child binary). | `cargo test --release --manifest-path ../harness/Cargo.toml --test calibrate -- --ignored --test-threads=1 --nocapture` |
| `node/` | The pair transpiled by jco, on Node 22. | [`node/README.md`](node/README.md) |
| `workerd/` | The same transpiled pair inside bare `workerd`. | [`workerd/README.md`](workerd/README.md) |
| `assemble.mjs` | The only writer of `results.json`. Joins the runs and the anchors files: `node assemble.mjs --runs run1,run2 --rerun run3 --workerd w1,w2`. | after the three parts above |
| `calibrate_anchors` | Re-measures a fixed set on one pair in about two and a half minutes and writes `runs/anchors-<label>.json`; `assemble.mjs` folds it into `results.json`. | `WASM_RUNNER_PAIR_DIR=<pair directory, relative to the repository root> CALIBRATION_ANCHOR_LABEL=<label> cargo test --release --manifest-path ../harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_anchors --nocapture` |

The raw runs are in `runs/`, which git ignores.

## Memory cap

Each native compile runs in a child process under

```sh
systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0
```

A pathological component can need several GiB, and an uncapped one would take the machine with it. A child the cap kills is recorded as over the cap, and a larger size of the same shape is not run. A workerd run uses the same cap.

## Method and quiet machines

A timing is only meaningful with a 1-minute load below 4, so each item records its load at the start. Each figure is the lower of two runs that agree (within 10%, or within 10 ms when both are under 100 ms); a point that missed that is run a third time. Peaks must agree to the 64 KiB page.

Nothing here runs in CI. The measurements need a quiet machine and a long time; the release process re-runs them when the pair changes (see [Releasing](../../../docs/project/releasing.md#the-wasm-runner-calibration)).
