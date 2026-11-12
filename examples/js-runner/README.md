# js-runner

The trusted QuickJS component behind the JavaScript tier ([ADR-0024](../../spec/decisions/0024-js-scripting-embed-interpret.md)).
Build it with `scripts/build-js-runner.sh`. The frame it takes is described in `src/lib.rs` and
`host/src/wasm_exec/frame.rs`.

## Hosting the runner

The runner expects an empty `wasi:cli/environment` apart from the value below.

### `RESTACT_JS_MAX_TICKS`

A host with no wasm fuel can lower the runner's CPU bound by presenting this one environment value.
A tick is one call of the QuickJS interrupt handler, about every 10,000 poll points.

| Value | Result |
|---|---|
| unset, or empty after trimming ASCII whitespace | the built-in cap (4,000,000 ticks) |
| a positive integer (`[0-9]+`, leading zeros fine) | the lower of the value and the built-in cap; a value above it is clamped, never raised |
| `0`, a sign, a decimal point, an exponent, a hex prefix, a non-ASCII digit, or anything else | every frame, run and validate, fails with `internal`; the script is never evaluated |

- Set the value at most once; with duplicates the libc takes the first.
- A trip is reported as `cpu-budget`, as for the built-in cap.
- The value is read on each frame, but the WASI libc caches the environment per instance, so present the
  same environment for an instance's whole life. A fresh instance per invocation satisfies this.
- Ticks are not time. One tick costs roughly 50 microseconds on a simple loop under jco, and up to about
  15 times more per tick on a call-heavy loop. Measure on your platform. Builtins that loop natively
  without polling still escape, so keep a wall-clock bound too.
- Never forward the host process's own environment to the instance.
- restactd gives every guest an empty environment, so the value has no effect there; tune
  `RESTACT_MAX_VERB_FUEL` instead.
