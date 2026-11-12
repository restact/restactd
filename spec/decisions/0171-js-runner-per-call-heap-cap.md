---
status: accepted
amends: [24]
summary: >-
  The JS runner's frame gains an options flag, bit 0x80 of the mode byte, that adds a u32 LE heap cap
  in bytes after it. The cap only lowers the runner's 24 MiB QuickJS heap for that call, a cap under 1 MiB
  is a malformed frame, and exhaustion answers script-error "out of memory" exactly as at 24 MiB. restactd
  sends no cap. No wit/, discovery or standard change.
---
# ADR-0171 — A per-call heap cap in the JS runner's frame

**Status.** Accepted 2026-11-12, a coordinator design under Chris Byrd's standing approval of the scope of #1428.
**Amends:** ADR-0024 (the runner frame). **Feature token:** none (D7). **Driven by:** an embedder that runs the
runner in a worker pool, so one instance serves many verbs, and cannot honour a deploy's memory limit below the
runner's fixed 24 MiB heap. **No `wit/`, x-restact schema, registry, draft or discovery change.**

## Context

The runner builds one QuickJS runtime per call with a fixed 24 MiB heap (`SCRIPT_HEAP_BYTES`, mirrored in
`host/src/wasm_exec/frame.rs`, ADR-0126 D5). restactd bounds guest memory with wasmtime's memory limiter, so it
needs nothing finer. An embedder without that limiter, such as a jco host in a worker pool, has one runner
instance for many verbs and so no per-verb memory bound below 24 MiB. It can refuse a smaller limit, or the
runner can take one per call.

The frame is the runner's private payload inside `invoke(payload)` (ADR-0024), not part of `wit/`. ADR-0167 chose
an environment value for the CPU cap because the environment is fixed per instance; a heap cap that varies per
verb on a shared instance has to travel with the call.

## Decisions

- **D1 — The frame gains an options flag.** Bit `0x80` of the mode byte says an options block follows. The low
  seven bits keep the mode (`0x01` run, `0x02` validate, `0x03` HTTP run). With the bit set:
  ```
  [0x52 0x41] [mode | 0x80] [u32 LE heap cap, bytes] [u32 LE script length] [script] [input]
  ```
  Without it the frame is exactly the ADR-0024 layout, so restactd's `frame()` and every pinned embedder are
  unchanged. A mode outside `0x01` to `0x03`, once the flag is masked off, is a malformed frame (`internal`,
  "unknown script frame mode"); so is a frame cut off before its cap or length field. A later option takes
  another bit, with its fixed-size field after the earlier ones in bit order. This ADR reserves the scheme, not
  further bits.
- **D2 — The cap only lowers.** The call's heap is `min(cap, 24 MiB)`. A cap above 24 MiB is not an error; it
  gives 24 MiB, as a `RESTACT_JS_MAX_TICKS` above the built-in is clamped (ADR-0167 D1). It applies to that
  call's QuickJS runtime only; the runner builds a runtime per call, so nothing carries to the next call on the
  same instance.
- **D3 — A floor of 1 MiB.** A cap below `MIN_SCRIPT_HEAP_BYTES` (1,048,576 bytes) is a malformed frame
  (`internal`, "frame heap cap below the minimum"). It is the smallest heap that runs a trivial
  `function invoke(i) { return i; }` with every binding installed, rounded up to a whole MiB; a test pins that a
  trivial script runs at the floor and that the frame fails one byte under it. A cap of 0 is also refused,
  because QuickJS reads a heap limit of 0 as unlimited. An embedder must refuse a deploy limit below 1 MiB.
- **D4 — Exhaustion gives the same outcome as at 24 MiB.** That is `script-error` (422) with the message
  `Error: out of memory`, which spike-smoke's "js heap bomb" cell pins. The cap never changes the code.
  Moving both to `memory-limit` is #1239, taken together or not at all, so the code stays one rule.
- **D5 — Validate mode (`0x02`) accepts the flag** and applies the cap to its compile, so an embedder can
  validate under the call's cap. A source too large to compile in the cap is a `syntax-error` naming "out of
  memory".
- **D6 — restactd sends no cap.** Wasmtime's memory limiter stays its bound, and the host's `frame()` and
  encoding are unchanged. The host has no production caller of the flag; its tests drive the real
  `js_runner.wasm` with a capped frame through a test-only encoder.
- **D7 — Not a WIT or standard change.** The frame is private to the runner. The Python runner is out of scope.
- **D8 — Two runner clean-ups ride with it.** The parsed frame borrows the payload, so a call holds no second
  copy of a large input (inputs up to 10 MiB fit the default 32 MiB store limit, 11 MiB do not). And `invoke`
  clears the minted-code set at its start, so a pooled instance forgets one call's host-error mints before the
  next (ADR-0147); a mint left by an earlier call no longer makes a later script's forged tag genuine.

## Alternatives considered

- **A WASI environment value, like ADR-0167.** Rejected: the environment is cached per instance, and a pooled
  instance serves verbs with different limits.
- **A new mode byte per capped mode.** Rejected: it triples the modes and gives the next option no room. A flag
  bit composes with every mode.
- **Refusing a cap above 24 MiB.** Rejected: clamping keeps one embedder setting valid across runner versions
  whose built-in heap moves, as ADR-0167 did for ticks.
- **Mapping capped exhaustion to `memory-limit`.** Rejected: it makes the code depend on whether a cap was sent
  (D4).

## Consequences

- An embedder re-pins the runner and sends `0x80`-flagged frames to enforce a per-verb memory limit from 1 MiB
  to 24 MiB. A runner older than this change reads the flag byte as an unknown mode and refuses the frame, so
  an embedder pins the runner it was built against.
- The `examples/js-runner/README.md` embedder section carries the layout, the floor and the error.
- restactd and its conformance are unchanged.

## Channel reach

None. The frame is internal to the runner and its embedders; no HTTP, CLI, bridge, discovery or cheat-sheet
surface changes.

## Residual risk

- The cap bounds the QuickJS heap only. Memory outside it, the wasm linear memory the embedder allows, the
  input copy and the response, is the embedder's to bound.
- A script can throw its own `out of memory` message and get the same `script-error` as a real exhaustion; the
  outcome is the code a script can already produce, and no host code is forged (ADR-0147).

## References

ADR-0024 (the frame), ADR-0126 D5 (the heap and the `get-bytes` cap), ADR-0147 (attested codes), ADR-0161
(mode `0x03`), ADR-0167 (the tick cap).
