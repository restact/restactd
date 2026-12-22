---
status: accepted
amends: [24]
summary: >-
  The JS runner's frame gains a flag (mode bit 0x80) that adds a u32 LE heap cap after it; it only lowers the
  24 MiB QuickJS heap, and exhaustion is memory-limit (507). restactd sends no cap. The runner declares a 160 MiB
  linear-memory maximum; restactd refuses a grow past a guest's own maximum before charging it (507). An instance
  serves one call; a second is internal. No wit/ or standard change.
---
# ADR-0171 — A per-call heap cap in the JS runner's frame

**Status.** Accepted 2026-11-12, a coordinator design under Chris Byrd's standing approval of the scope of #1428.
D9 and D10 were added on 2026-11-17, with the sentences in D6, Alternatives considered, Consequences, Channel
reach and Residual risk that depend on them, approved by Christopher Byrd on restactd#1238, 2026-11-17. D4 was amended by ADR-0179 on 2026-11-17, within the
maintainers' standing approval of restactd#1239: exhaustion is `memory-limit`, and the sentences below that
depended on it moved with it. D11 and the changes it carries (the premise, Context, D2, D8's second half, the
alternatives and the residual risk) were added on 2026-12-08 by Chris Byrd's ruling on restactd#1998. On 2026-12-09, by his
ruling of 2026-12-08 on restactd#2035, the residual-risk bullet on a caught exhaustion moved with ADR-0179 D4, D5 and D9: a call that
met a refused allocation is `memory-limit` whatever the script did next.
**Amends:** ADR-0024 (the runner frame). **Feature token:** none (D7). **Driven by:** an embedder with no memory
limiter, such as a jco host, which cannot honour a deploy's memory limit below the runner's fixed 24 MiB heap. **No `wit/`, x-restact schema, registry, draft or discovery change.**

## Context

The runner builds one QuickJS runtime per call with a fixed 24 MiB heap (`SCRIPT_HEAP_BYTES`, mirrored in
`host/src/wasm_exec/frame.rs`, ADR-0126 D5). restactd bounds guest memory with wasmtime's memory limiter, so it
needs nothing finer. An embedder without that limiter, such as a jco host, has no per-verb memory bound
below 24 MiB. It can refuse a smaller limit, or the runner can take one per call.

The frame is the runner's private payload inside `invoke(payload)` (ADR-0024), not part of `wit/`. ADR-0167 chose
an environment value for the CPU cap because the environment is fixed per instance; a heap cap that varies per
verb has to travel with the call.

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
  call's QuickJS runtime only; the runner builds a runtime per call, and an instance serves one call (D11).
- **D3 — A floor of 1 MiB.** A cap below `MIN_SCRIPT_HEAP_BYTES` (1,048,576 bytes) is a malformed frame
  (`internal`, "frame heap cap below the minimum"). It is the smallest heap that runs a trivial
  `function invoke(i) { return i; }` with every binding installed, rounded up to a whole MiB; a test pins that a
  trivial script runs at the floor and that the frame fails one byte under it. A cap of 0 is also refused,
  because it would leave the counting allocator no room for even a trivial script. An embedder must refuse a deploy limit below 1 MiB.
- **D4 — Exhaustion answers `memory-limit` (`507`), at the cap and at 24 MiB alike.** The message is
  `script heap limit exceeded` when the runner's cap refuses (`memory limit exceeded` when the store limit binds
  first), and the code never depends on whether a cap was sent. Amended by ADR-0179, which
  records the counting allocator that makes the refusal observable and the precedence with `cpu-budget`.
- **D5 — Validate mode (`0x02`) accepts the flag** and applies the cap to its compile, so an embedder can
  validate under the call's cap. A source too large to compile in the cap is a `syntax-error` naming "out of
  memory".
- **D6 — restactd sends no cap.** Wasmtime's memory limiter stays its bound, and the host's `frame()` and
  encoding are unchanged. The host has no production caller of the flag; its tests drive the real
  `js_runner.wasm` with a capped frame through a test-only encoder. A `mem_mb` above the runner's declared
  maximum (D9) has no further effect for a JavaScript verb, and discovery still advertises `mem_mb` as the
  verb's `maxMemoryBytes`.
- **D7 — Not a WIT or standard change.** The frame is private to the runner. The Python runner is out of scope.
- **D8 — The parsed frame borrows the payload,** so a call holds no second copy of a large input (inputs up to
  10 MiB fit the default 32 MiB store limit, 11 MiB do not). The minted-code clear that D8 once added to
  `invoke` is withdrawn: an instance serves one call (D11), so the set it would clear is never carried to a
  second one (ADR-0147).
- **D9 — The runner declares a linear-memory maximum of 2560 pages (160 MiB).** `examples/js-runner/build.rs`
  passes `--max-memory` to the linker for wasm32 builds, and it survives the component linker: the built
  core module prints `(memory 19 2560)`. An embedder with no store limiter, such as a jco host, then gets an
  out-of-memory error inside the call instead of memory growing until its process dies. The heap cap does
  not bound linear memory: the frame, the owned copy of the input, the result and allocator fragmentation
  live beside the heap in the same memory.
  - *Sizing rule:* the largest peak of any successful call on any delivery path, plus at least 25%, rounded
    up. The heap bounds the largest input that can succeed to about 47 MiB of Latin-1 text (one heap byte
    per two UTF-8 bytes), which only a composed call can deliver, and its peak is 1909 pages (119.31 MiB).
    The rule gives 2387 pages; 2560 pages is that rounded up to a figure that reads as 5x the 32 MiB
    default. The worst HTTP-path peak, 1565 pages, leaves 63.6% headroom.
  - *At the maximum* a call ends in `memory-limit` (the allocator under QuickJS could not grow the memory;
    ADR-0179) or in a wasm trap (`unreachable`, the Rust allocator aborting). The embedder lives.
  - *Tests* read the declared maximum from the built artifact, run the worst measured inputs under a 128 MiB
    store limit (2560 pages / 1.25), and pin the outcome at the maximum. Re-measure when the heap, the frame
    handling or QuickJS changes.
- **D10 — restactd refuses a grow past a guest's own declared maximum at its limiter, before charging the
  per-store tally.** Without it the limiter approved the grow, the engine refused it, the guest's allocator
  aborted and the call answered `500` `trap`. Now the refusal is `OutOfMemory` (`507` `memory-limit`), as for a
  grow past `mem_mb` (the draft's Resource Limits section), and the refused pages no longer count against
  the tally. It applies to every guest that declares a maximum, not only the JS runner. A JavaScript verb whose
  `mem_mb` exceeds 160 MiB reaches the runner's maximum before its own limit.

- **D11 — A runner instance serves one call, and refuses a second.** `invoke` sets a per-instance flag on its
  first call; a later call returns `internal` with "a runner instance serves one call" before it reads its
  frame, in every mode (run, validate, HTTP run), whatever the first call answered. wasm32 does not trap on a
  null dereference, so an unchecked out-of-memory path left in the vendored QuickJS writes low linear memory
  instead of crashing, and nothing in the runner can tell that it happened. That corruption stays inside the
  call only when the instance dies with the call. Every consumer already makes a fresh instance per call
  (restactd, and restact-js in process, on its pool and in its workerd children); the guard turns that
  convention into a check that fails closed. The premise of this ADR becomes an embedder with no memory
  limiter: the per-call heap cap stays useful to a jco host that makes a fresh instance per call but has
  nothing below 24 MiB.

## Alternatives considered

- **A WASI environment value, like ADR-0167.** Rejected: the environment is cached per instance and fixed for
  its life, so a limit that differs per verb has to travel with the call.
- **A new mode byte per capped mode.** Rejected: it triples the modes and gives the next option no room. A flag
  bit composes with every mode.
- **Refusing a cap above 24 MiB.** Rejected: clamping keeps one embedder setting valid across runner versions
  whose built-in heap moves, as ADR-0167 did for ticks.
- **Mapping only capped exhaustion to `memory-limit`.** Rejected: it makes the code depend on whether a cap was
  sent. Both bands move together (D4, ADR-0179).
- **Declaring the maximum elsewhere.** Rejected: `scripts/build-js-runner.sh` alone misses the release
  Dockerfile and plain builds; a `.cargo/config.toml` rustflag is replaced by the `RUSTFLAGS` both real builds
  set; a post-link rewrite of the memory section ships bytes the compiler did not produce.
- **Other values.** Rejected: 128 MiB leaves 7.3% over the worst composed input, 256 MiB or more doubles a
  limiter-less embedder's worst case for no measured need, and the exact 2387 pages is an odd figure for
  docs.
- **Advertising or clamping `mem_mb` for a script verb.** Rejected: it ties discovery and deploy to a property
  of the runner artifact for a region (above 160 MiB) that holds no measured successful call.
- **Clearing the minted-code set per call and serving many calls from one instance.** Rejected by D11: the clear
  hid one carry-over between calls while the corrupted memory a refused allocation can leave carried the rest.
- **Keeping the `500` for a trap at a declared maximum.** Rejected: it misreports memory exhaustion that the
  draft assigns `507`.

## Consequences

- An embedder re-pins the runner and sends `0x80`-flagged frames to enforce a per-verb memory limit from 1 MiB
  to 24 MiB. A runner older than this change reads the flag byte as an unknown mode and refuses the frame, so
  an embedder pins the runner it was built against.
- The `examples/js-runner/README.md` embedder section carries the layout, the floor and the error.
- An embedder re-pins the runner for the maximum. A `mem_mb` above 160 MiB is inert for a JavaScript verb.
  A guest that traps at its own declared maximum gets `507`, not `500`, and so does a composed input of about
  79 MiB or more to a JavaScript child with a `mem_mb` above 160 MiB, which answered `422` before.
- Conformance is unchanged: there is no feature token, and the suite does not probe a runner's maximum.

## Channel reach

The frame is internal to the runner and its embedders. D10 changes two HTTP statuses, both to `507`
`memory-limit`: a trap after a grow past a guest's declared maximum (was `500` `trap`), and a composed input of
about 79 MiB or more to a JavaScript child with a `mem_mb` above 160 MiB (was `422` `script-error`). The bridge relays the host's code, and
discovery and the OpenAPI document are unchanged. The `mem_mb` note is in the JavaScript guide, the
troubleshooting `507` row and the publish-options cheat-sheet.

## Residual risk

- The cap bounds the QuickJS heap only. The runner bounds its own linear memory at 160 MiB (D9) and an
  embedder may bound it lower with its own limiter.
- The one-call flag lives in the instance's linear memory. A corruption that reaches it could clear it, so the
  guard catches an embedder's reuse, and a fresh instance per call remains the defence.
- A result that fails to convert leaks the input's size of linear memory (restactd#1563). The leak ends with the
  call, because the instance serves no other (D11).
- The Python runner declares no maximum yet (restactd#1564). The input is copied once more than needed
  (restactd#1565); removing that copy would let D9's value come down.
- A script that catches or absorbs a real exhaustion gets `memory-limit` whatever it does next, including returning
  normally, and the engine ends the call at the next poll, native return or handler entry (ADR-0179 D5 and D9). An
  allocation the engine ignores near the cap ends the call the same way: the straight-line bytecode of an opcode that
  ignored it can run, but it makes no call, runs no loop and enters no handler, and the answer is `507` (the sites are
  named in ADR-0179 D9). A script's own `out of memory` message stays `script-error`, and no host code is
  forged (ADR-0147).

## References

ADR-0024 (the frame), ADR-0126 D5 (the heap and the `get-bytes` cap), ADR-0147 (attested codes), ADR-0161
(mode `0x03`), ADR-0167 (the tick cap), ADR-0179 (exhaustion as `memory-limit`).
