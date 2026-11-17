# wasm-runner

The trusted runner for compiled Wasm verbs (ADR-0162). One crate builds two components:

| Build | Cargo features | Frame mode | Does |
|---|---|---|---|
| compiler | default (`compiler`, Cranelift) | `0x02` VALIDATE | Checks the imports, compiles the component to a Pulley artifact, returns an envelope. |
| runtime | `--no-default-features` | `0x01` RUN, `0x03` RUN HTTP | Hash-checks the artifact, deserializes it, and runs the verb under fuel and memory limits, lending its fuel to the host across a compose and reporting what it left. `0x03` also links `request` and `response`, for a verb deployed with `http=true`. |

Each build answers `internal` ("unsupported frame mode") to the other's modes.

The runtime build's world is `restactd:wasm-runner/runner`, defined in `wit-runner/fuel.wit`. It imports the
standard `host`, `object`, `event`, `llm`, `identity`, `request` and `response` interfaces, and in place of `compose` a private `fuel`
interface (`compose` and `settle`) through which the host keeps one fuel budget for a whole composition tree. A
host that does not bind it cannot instantiate the runtime build. `harness/src/tree.rs` is a reference ledger, and
`harness/tests/tree_fuel.rs` runs the runner against it.

The files, the frame, the host contract and the memory figures are documented in
[`docs/reference/wasm-runner.md`](../../docs/reference/wasm-runner.md), and the code's layout in
[`docs/architecture/subsystems/wasm-runner.md`](../../docs/architecture/subsystems/wasm-runner.md).

## Build and test

```sh
make build-wasm-runner     # examples/wasm-runner/target/wasm-runner/{wasm_compiler,wasm_runner}.wasm
make test-wasm-runner      # native unit tests under both feature sets, then the harness
make clippy-wasm-runner
```

`wasm-runner.json` holds the engine settings, limits, frame constants and feature lists. Unit tests
fail when the code and the file disagree, and the harness reads the same file.

`calibration/` holds the measured compile, run and hash costs (`results.json`, rendered in
[the reference page](../../docs/reference/wasm-runner.md#calibration)) and the Node and workerd drivers that
produce half of them; its [README](calibration/README.md) says how to run each part. The native half is the harness's ignored `calibrate_*` tests:
`cargo test --release --manifest-path harness/Cargo.toml --test calibrate -- --ignored --test-threads=1`.

## Where the unsafe is

`unsafe_code` is denied crate-wide, with two allows: one statement in `src/artifact.rs` (the one
`Component::deserialize`, after the artifact's sha256 matches the frame's) and the whole of
`src/platform.rs` (the custom-platform C API and the component export glue). `make check-unsafe` holds that count.
