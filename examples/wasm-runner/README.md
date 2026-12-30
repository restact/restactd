# wasm-runner

This crate builds two trusted components for compiled Wasm verbs (ADR-0162).
Use the compiler to validate a verb and produce an artifact. Pass that artifact to the runtime
when you invoke the verb.

| Build | Cargo features | Frame mode | Does |
|---|---|---|---|
| compiler | default (`compiler`, Cranelift) | `0x02` VALIDATE | Checks the imports, compiles the component to a Pulley artifact, returns an envelope. |
| runtime | `--no-default-features` | `0x01` RUN, `0x03` RUN HTTP | Hash-checks the artifact, deserializes it, and runs the verb under fuel and memory limits, lending its fuel to the host across a compose and reporting what it left. `0x03` also links `request` and `response`, for a verb deployed with `http=true`. |

If you send a frame to the wrong component, it returns `internal` ("unsupported frame mode").

The runtime implements `restactd:wasm-runner/runner`, defined in `wit-runner/fuel.wit`. It imports the
standard `host`, `object`, `event`, `llm`, `identity`, `request` and `response` interfaces. In place of `compose`, the host
must bind the private `fuel` interface (`compose`, `compose-limited` and `settle`) before it can instantiate the runtime.
This lets the host track one fuel budget across the entire call tree. See `harness/src/tree.rs` for a
reference ledger and `harness/tests/tree_fuel.rs` for tests that run the component against it.

For the files, frame format, host contract and memory measurements, see
[`docs/reference/wasm-runner.md`](../../docs/reference/wasm-runner.md). For a guide to the code, see
[`docs/architecture/subsystems/wasm-runner.md`](../../docs/architecture/subsystems/wasm-runner.md).

## Build and test

Run these commands from the repository root with the wasm32-wasip2 Rust target installed.

```sh
make build-wasm-runner     # examples/wasm-runner/target/wasm-runner/{wasm_compiler,wasm_runner}.wasm
make test-wasm-runner      # native unit tests under both feature sets, then the harness
make clippy-wasm-runner
```

`wasm-runner.json` holds the engine settings, limits, frame constants and feature lists. Unit tests
fail when the code and the file disagree, and the harness reads the same file.

`calibration/` holds the measured compile, run and hash costs (`results.json`, rendered in
[the reference page](../../docs/reference/wasm-runner.md#calibration)) and the Node and workerd drivers that
collect the JavaScript measurements. The [README](calibration/README.md) explains how to repeat each measurement.
For the native results, run the harness's ignored `calibrate_*` tests from this example directory with
`cargo test --release --manifest-path harness/Cargo.toml --test calibrate -- --ignored --test-threads=1`.

## Where the unsafe is

The crate denies `unsafe_code` with two exceptions. In `src/artifact.rs`, one statement calls
`Component::deserialize` after verifying that the artifact's SHA-256 matches the frame's. The second
exception covers all of `src/platform.rs`, which implements the custom platform C API and exports
the component. `make check-unsafe` checks that the number of exceptions stays at two.
