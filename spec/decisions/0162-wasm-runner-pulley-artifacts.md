---
status: accepted
summary: >-
  The wasm-runner ships as two wasm32-wasip2 components: a compiler that checks imports and compiles
  to a pulley32 artifact, and a runner that deserializes only after the artifact's sha256 matches
  the run header, on every run. Pulley (Tier 2) is accepted: the host-bounded outer component is the
  security boundary. The standard WIT is unchanged; the runner imports one private fuel interface.
---
# ADR-0162 — The wasm-runner: Pulley artifacts compiled at deploy, and the host contract (restactd#1262)

**Status.** Accepted 2026-11-11; proposed 2026-11-10. Nathan Byrd's answers for restact-js on
restactd#1262, posted 2026-11-11, decided M1 and Q1 to Q5 (see Questions decided). **Feature
token:** none; restactd serves nothing new. **Driven by:** restactd#1262 and the spike in
restactd#1257; stackumi/restact-js#27, which runs uploaded components through the pinned runner;
Chris Byrd's ruling of 2026-11-10 that this ships before the public release and that the `unsafe`
deserialize gets a security review. **Amends:** none. It applies the order of ADR-0119 (verify, then
deserialize) and its counted-allow guard, ADR-0024's runner frame and ADR-0147's runner-code rule,
without changing them. **Amended** on 2026-11-13 by Christopher Byrd: D3, D12, D13 and the host
contract's H6, H12 and H14, for the compiler build's declared maximum, with the sentences in D1, D11,
D13, the Alternatives and Residual risk that depend on them. **Amended** on 2026-11-17: D2, VALIDATE's
envelope is version 2 and adds the function list, with the host contract's H15 (requested by Nathan
Byrd in restactd#1502). **Amended** on 2026-11-17: D1, D2, D3, D6, D7 and the host contract's H16 and H17,
for frame mode `0x03`, in which the runtime build runs an HTTP verb (ADR-0161), with the Alternatives,
Consequences and Residual risk that depend on them (requested by Nathan Byrd in restactd#1494 and
restactd#1498; approved by Christopher Byrd, 2026-11-17).

**Amended** on 2026-12-01: Consequences, and the host contract's H6 in the reference page, state what the runner reads during a run. It reads no clock, so on a host that cannot preempt it fuel is the only bound. Fuel is charged after a bulk memory or table operation, `memory.grow` is charged one fuel per page while it zeroes its new region, and instantiating a memory is charged nothing, so a frame runs zeroing the inner memory cap and then one operation between fuel checks. The Consequences give its measured time on each host. No decision changes.

**Amended** on 2026-11-17: D1, D2, D6, D7 and the host contract's H5 and H11, with H18 and H19 new,
so a host keeps one fuel budget for a composition tree. H19: a host may advertise `maxComputeUnits` only
while it runs the H18 ledger and every frame that can join the tree draws from that one pool in one unit.
The Alternatives, Consequences, Residual risk and References change with them; the header's version stays
1 and the standard WIT is untouched (requested by Nathan Byrd in restactd#1503; approved by Christopher
Byrd, 2026-11-17).

## Context

A JavaScript host cannot run an uploaded `application/wasm` component with limits, and workerd
cannot compile one from bytes at all. The spike built Wasmtime with Pulley (its portable interpreter)
and fuel as a wasm32-wasip2 component. It ran the conformance fixtures with the same results and
limit codes on native Wasmtime, Node 22 and workerd, and the artifacts were byte-identical across all
three.

Running a precompiled artifact means `Component::deserialize`, which is `unsafe` on bytes that
Wasmtime did not produce under a compatible engine. The draft already says a server may cache a
precompiled artifact only if it produced the artifact and verifies its integrity before use, and must
never run one a client supplied. Pulley is a Tier-2 Wasmtime feature: Wasmtime counts only Tier-1 bugs
as security vulnerabilities.

A JavaScript host also cannot cap a wasm instance's linear memory from outside, and an in-process
driver cannot preempt one. Only a worker pool with a deadline, or a platform CPU limit such as
workerd's, can stop a runaway instance.

## Decisions

**D1 — What ships.**

- One crate, `examples/wasm-runner`, outside the workspace with its own lock, built twice with
  `cargo rustc --locked --release --target wasm32-wasip2`, each passing its declared maximum linear
  memory to the linker (D12):
  - `wasm_compiler.wasm` (feature `compiler`: Cranelift and Pulley) handles only mode `0x02`. Its
    world is the minimal `plugin` world.
  - `wasm_runner.wasm` (no default features: runtime and Pulley) handles modes `0x01` and `0x03`. Its
    world is `restactd:wasm-runner/runner` (`examples/wasm-runner/wit-runner/`): the imports of
    `plugin-object-compose-event-llm-http-handler` without `compose` (ADR-0161 D24), plus the
    runner-private interface `restactd:wasm-runner/fuel` (D6, H18).
  - Any other mode, or a mode sent to the other build, answers `internal`.
- Both files, a `SHA256SUMS` and the committed `wasm-runner.json` (the Wasmtime version, both feature
  sets, the engine config, the frame versions, the limit ceilings and the runner codes) ship only in
  the `restactd-runners` tarball, under `share/restactd/runners/wasm-runner/`. They are built in their
  own stage of `release/build.Dockerfile` from the pinned Rust image.
- `SHA256SUMS` lists `wasm-runner.json`, `wasm_compiler.wasm` and `wasm_runner.wasm` by bare file
  name, in that (byte) order. `sha256sum -c` then passes wherever the directory is vendored, and the
  sha256 of `SHA256SUMS` pins all three files at once.
- The two wasm file names are fixed. jco names the core modules it generates after them, so a rename
  breaks every consumer.
- restactd does not load the wasm-runner. Its own Wasm verbs keep running natively.

**D2 — The frame.** The ADR-0024 outer frame is unchanged.

- VALIDATE: the script is the component. The result is one buffer: a version byte, the artifact's
  sha256, the component's top-level import names, the functions those imports declare (below), then the
  artifact.
  - Each import name is the full interface name as the component declares it, version included (for
    example `wasi:random/random@0.2.6`), in declaration order. A host with no component parser takes
    its grants from this list (H8).
  - The envelope is version 2 (amended 2026-11-17, requested by Nathan Byrd in restactd#1502). After the import list
    it carries a second list, `u32 LE count` then `u16 LE len | <import name>#<function>` per entry:
    each function an imported instance's type declares, in import order then declaration order. A host
    with no component parser applies the per-function feature tokens from it, for example refusing
    `get-bytes` without `object-binary`. Entries keep the declared import name, and Wasmtime links any
    `rest-act:plugin/object@0.1.x` to the host's `0.1.0`, so an interface can appear under another
    patch version and more than once; a host matches `<namespace>:<package>/<interface>` with the
    `@version` stripped (H15). The runner refuses `internal` if its import list and Wasmtime's type
    name the imports differently.
- RUN: the script is a versioned header (the expected sha256, fuel, and memory bytes), then the
  artifact. The input follows the frame as the verb's input. The header is version 1; its fuel is the
  frame's grant from the host's ledger (H18).
- RUN HTTP, mode `0x03`, takes the same header and artifact as RUN. The verb reaches the request and sets
  its response only through the forwarded `request` and `response` imports, so the answer is the verb's
  payload, as in the script runners' `0x03` (ADR-0161 D16). The JavaScript runner's option bit `0x80` is
  not a wasm-runner mode bit: `0x81` and `0x83` answer `internal`.
- The two frames share nothing. The envelope carries the hash, the import list, the function list and the
  artifact together, and the run header carries everything a RUN needs. A host may compile in another isolate
  or process, or at another time, and nothing in either frame may assume otherwise.
- A malformed header, or a fuel or memory value outside `[1, 100,000,000,000]` or
  `[64 KiB, 512 MiB]`, answers `internal`.

**D3 — Validation order and parity with restactd.**

- The order is: the size cap (10 MiB); the compiled-unit count and instance cap; a top-level parse; restactd's import allowlist
  (`ALLOWED_IMPORT_PREFIXES`, `HOST_INTERFACES`), applied before any compile; a compile; a typed world
  check against `plugin-object-compose-event-llm-http-handler`, the world restactd's deploy checks; the
  imported-function list read from Wasmtime's type; serialize; hash.
- The refusals are restactd's: `invalid-component` and `disallowed-import`.
- VALIDATE refuses restactd's compiled-unit count at its default (50,000) and the 2048 flattened-instance cap,
  after the size cap and before compiling, from the same source file as restactd, by the maintainers' ruling
  (Chris Byrd, 2026-11-11).
- A compile that outgrows the compiler build's declared maximum (D12) is refused `invalid-component` with
  restactd's text at its default ceiling (H14). The two ceilings agree only away from the ceiling, because
  they bound different memory: restactd its compile child's data segment, the compiler its own linear
  memory. Over the calibration's shape families, at peaks of 32 MiB and above, restactd's memory growth
  divided by the compiler's peak is:
  - about 1.0 on nested `br_table`s (0.999 to 1.02). restactd's fixed overhead is the larger, so it
    refuses a little sooner, and just under the ceiling the runner accepts components restactd refuses.
  - 1.3 to 1.7 on adapters (1.30 to 1.72) and on function-dense shapes (1.30 to 1.40). restactd refuses
    first: from a compiler peak of about 600 to 790 MiB, by family, the runner accepts components restactd
    refuses.
  - below 1 on shapes refused for a per-module limit after the compile: hostile tables 0.70 to 0.81,
    nested globals about 0.40, many memories 0.02 to 0.37. The compiler reaches its maximum first, so near
    the ceiling the runner answers the memory refusal where restactd names the limit. Both refuse with
    `invalid-component`.

  restactd's figure is resident growth, which its data-segment limit does not count the same way, so the
  width of each band near the ceiling is estimated, not measured.
- The host makes the checks that depend on its own state from the returned import list and function
  list: an `llm` import with no connector, the `http` declaration (H16), llm purity, the grants, and the
  per-function feature tokens.
- A vector of import names, shared by the runner's tests and a restactd unit test, fails when the
  runner accepts an import restactd refuses, or when a host interface has no entry.

**D4 — One engine config, and why it carries safety.**

- Both builds use one config function: `pulley32`, fuel, no signal-based traps, zero memory
  reservation and guard, no copy-on-write images, no parallel compilation, and the proposal pins
  of ADR-0082.
- The custom platform's `mprotect` is a no-op, so this config is what keeps out-of-bounds accesses
  as traps. A test pins it.

**D5 — The `unsafe` boundary.**

- The crate denies `unsafe_code` and carries exactly two allows:
  - `artifact.rs`: the single `Component::deserialize`. It is reached only after the sha256 of the
    runner's own copy of the bytes equals the header's expected hash. Imports are re-checked after
    it.
  - `platform.rs`: the custom-platform C API.
- `scripts/check-unsafe.sh` counts both allows and the deserialize call.
- The hash runs on every RUN, next to the deserialize, on the runner's own copy of the bytes. It
  runs outside inner fuel, so the host's CPU deadline is what covers it.
- There is no verified cache and no flag to skip the hash. A fresh instance per RUN (H4) cannot
  remember a result, and a skip flag would let a host reach the deserialize unverified.
- An integrity failure answers `internal` "artifact integrity check failed". A Wasmtime compatibility
  refusal answers `internal` "artifact incompatible with this runner". No new error code.

**D6 — Running.**

- Fuel and the memory cap come from the header. The other store limits mirror restactd's.
- A verb's compose lends the frame's remaining fuel to the host through `fuel.compose`, and the
  frame resumes with the fuel the host gives back, never more than it lent.
- Once a RUN has built its store, the runner reports the fuel the frame did not use through
  `fuel.settle`, once, whatever the outcome, in both `0x01` and `0x03` frames.
- The engine and store are fresh for each frame.
- `OutOfFuel` answers `cpu-budget`, a limiter denial `memory-limit`, any other trap `trap`.
- The runner mints `cpu-budget`, `memory-limit`, `trap` and `internal`. An inner verb that returns
  one of them, other than an error a forwarded import handed it in this frame, gets `invalid-input`
  with ADR-0147's sentence. Other codes pass to the host's gate.
- A `0x01` RUN refuses an artifact that imports `rest-act:plugin/request` or `rest-act:plugin/response`,
  matched without the version, with `internal` and "the artifact imports '<name>', which runs only in an
  HTTP frame (mode 0x03)", after the integrity re-check and before it links the verb. In `0x01`, the
  inner linker defines neither interface.

**D7 — Imports.**

- The runtime build forwards seven interfaces (`host`, `object`, `event`, `llm`, `identity`, `request`,
  `response`) to its own imports, and the verb's `compose` through `fuel.compose`. It links `request` and
  `response` into the verb only in `0x03`. A host provides `request` and `response` on every RUN, because
  the component model has no optional imports, and a host that serves no HTTP verbs may provide them as
  stubs that fail. No verb can import `fuel`: the import allowlist refuses every interface outside
  `rest-act:plugin` and the permitted `wasi:` ones.
- Inner WASI is inert and mirrors restactd's verb context and ADR-0154:
  - no environment, arguments or preopens; stdin at end-of-file; stdout and stderr discarded under
    the write caps
  - clocks floored to 1 ms
  - random forwarded and capped at 64 KiB per call
  - clock waits forwarded to the outer poll
  - the handle and poll-list caps
  - exit traps

**D8 — The host contract.** A host that runs the wasm-runner:

- H1 MUST keep the uploaded component as the source of truth, and MUST NOT accept an artifact from a
  client, an import, a backup or a restore. A restore drops the artifact cache.
- H2 MUST key cached artifacts on the component's sha256 and on a value that fixes both builds:
  their two sha256s, or the sha256 of the release's `SHA256SUMS`. It records the artifact's sha256
  with the verb, written only from the paired compiler's VALIDATE result.
- H3 MUST pass that recorded hash as the run header's expected hash, never a hash computed from the
  bytes being loaded. It MAY also verify the hash before sending the frame.
- H4 MUST use a fresh runner instance for each RUN and a fresh compiler instance for each VALIDATE,
  never shared across invocations or principals.
- H5 MUST bind the runner's imports by the verb's recorded grants, run every forwarded call as the
  caller, and deny a withheld capability at its own boundary, as for an interpreted verb. That
  includes the verb's compose through `fuel.compose`. `fuel.settle` carries no authority and is
  always bound.
- H6 MUST bound the compiler and runner instances with a CPU deadline where it can preempt them (its
  own deadline or the platform's CPU limit). Where it cannot, it MUST also cap both instances' memory,
  through the builds' declared maximums (1024 MiB for the compiler, 2112 MiB for the runner, D12) or a
  lower platform limit, and SHOULD refuse components above a size cap, for time (H12). A size cap alone
  does not bound VALIDATE's memory. The host SHOULD set inner fuel below its CPU deadline, using the
  published calibration. Untrusted Wasm verbs belong on a host that can preempt.
- H7 SHOULD treat `cpu-budget`, `memory-limit`, `trap` and `internal` returned by a wasm-runner frame
  as attested by the runner, and pass every other code through its own reserved-code gate.
- H8 MUST derive grants from the VALIDATE import list after its own state checks.
- H15 MUST refuse with `disallowed-import` a component whose function list names a separately tokened
  method the host does not implement, matching each entry's interface with its `@version` stripped,
  across every entry (D2).
- H16 MUST, after its `llm` connector check and before llm purity, H15 and the grants, refuse a component
  whose import list names `rest-act:plugin/request` or `rest-act:plugin/response`, matched as
  `<namespace>:<package>/<interface>` with the `@version` stripped, naming the first such entry as
  declared:
  - `403 disallowed-import`, "module imports forbidden interface '<name>'", when the host does not
    advertise `verb-http-handler`;
  - `400 invalid-input`, "the component imports <name> but is deployed without the http parameter
    (http=true)", when the deploy does not declare `http`.

  It applies the rule at every write that sets a verb's code or its `http` declaration.
- H17 MUST send mode `0x03` for a verb whose record carries `http`, and `0x01` otherwise, on every entry
  that runs it. It MUST provide `request` and `response` on every RUN, bound to that RUN's own frame
  state: the real request at the root and the synthetic view elsewhere (ADR-0161 D8), never shared with
  another instance. It applies ADR-0161's frame outcome rules to the answer as to its own HTTP verbs: the
  sticky setter refusal, the response checks, and the precedence of a trap or limit. With
  `verb-http-handler` not advertised, a stored HTTP verb answers `501` before it runs. H7 is unchanged:
  an `invalid-verb-response` in a wasm-runner answer is the verb's own and goes through the reserved-code
  gate, because the runner never mints it. A host MUST NOT take the script runners' attested-code list
  for this runner: a verb could then forge a `500` with any detail it likes.
- H9 MUST pin both components by sha256 from the release, directly or through the sha256 of
  `SHA256SUMS`, check them at load, and never patch them.
- H10 On a re-pin, misses the cache and recompiles from the component. A rewrite of the recorded hash
  that is conditional on the component hash is idempotent, because compiles are deterministic.
- H11 MUST build the header only from its configuration, the verb record and the tree's fuel ledger
  (H18). The header's fuel is never more than the verb record's.
- H12 SHOULD refuse a component above its own size cap before VALIDATE, with the cap set from the
  published compile times and its own deadline. The size cap does not bound VALIDATE's memory (D12). A
  host whose memory budget is below the compiler's declared maximum also sets the cap from the published
  peaks, so that ordinary components are refused at the cap and not stopped by the platform's limit.
- H13 SHOULD give a verb that requests no memory restactd's default of 32 MiB, so the verb behaves
  the same on both. The ceiling is the host's choice, up to the header's 512 MiB.
- H14 SHOULD capture the compiler instance's `wasi:cli/stderr` for each VALIDATE, keeping at least the
  first 4 KiB and never failing a write. When the instance traps, it answers:
  - `invalid-component` with restactd's text at its default ceiling, "compiling the component needs more
    memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)", when the capture holds one of
    the out-of-memory markers that `wasm-runner.json` lists;
  - `internal` with "the host could not compile the component" for any other trap, and for every trap
    when it captures nothing;
  - `internal` for either, when it is recompiling a stored component (H10).

  A deadline or a platform kill of the instance is the host's own outcome, not this rule's. Only the
  compiler's own code writes a marker, since VALIDATE never runs the component, and either answer
  refuses it.

- H18 MUST keep one fuel ledger per composition tree, as `docs/reference/wasm-runner.md` sets out:
  - the pool starts at the root verb's fuel;
  - each frame's grant is the smaller of the pool and the verb's fuel, and a grant of 0 sends no
    frame: the root's answers `429` `cpu-budget`, and a child's compose answers `cpu-budget` to its
    parent;
  - `fuel.compose` returns to the pool at most the smaller of `lent` and what the frame holds, and
    gives back at most that amount;
  - `fuel.settle` returns at most what the frame holds;
  - a frame that does not settle stays charged.

  A host MAY instead run in per-frame mode: each frame gets its verb's fuel, `back` equals `lent`,
  and `settle` is ignored.
- H19 MAY advertise `maxComputeUnits` only while it runs H18's ledger and every frame that can join
  the tree draws from that one pool in one unit. A host may charge frames that meter in another
  unit, such as script steps, to the pool at a fixed, deterministic rate. A tree whose frames are
  not all charged to the pool takes the draft's composition rule 3 exception and advertises no
  `maxComputeUnits`.

**D9 — Version policy.** The wasm-runner's Wasmtime moves in lockstep with the host's. A static
release test fails when they differ. A Wasmtime bump re-releases both files, which invalidates every
cached artifact; consumers recompile on re-pin.

**D10 — Determinism is a tested property.** Fresh compiler instances with different random seeds and
clocks must give identical bytes. Cross-host checks belong to consumers.

**D11 — Pulley is the inner engine.**

- Pulley is a Wasmtime Tier-2 feature, and Wasmtime issues no advisories for Tier-2 bugs. It is
  accepted anyway.
- The draft requires a server to execute the WebAssembly form of a verb, and
  `restact-conformance --profile core` deploys `demo.wasm` in its setup. Waiting for Tier 1, which
  has no date, or shipping the tier off by default would leave restact-js unable to pass it.
- The acceptance rests on H6: a host that cannot preempt caps both instances' memory. The security
  boundary is the outer component, held by H4 to
  H6, and not the inner sandbox.
- restact-js states the tier and the boundary in its runner README and SECURITY.md.
- We follow Pulley's tier and its fixes at each Wasmtime bump.

**D12 — Memory, and what bounds it.**

- During a RUN, the runner's linear memory holds:
  - the frame (header, artifact and input), copied in by the canonical ABI. It lives for the whole
    RUN, because the input is passed on from it.
  - Wasmtime's own copy of the artifact. `Component::deserialize` copies the slice into a buffer it
    owns, rounded up to the 64 KiB page, and keeps it for the component's life (Wasmtime 50.0.1:
    `src/runtime/component/component.rs:242-244`, `src/engine.rs:945-958`,
    `src/runtime/vm/mmap_vec.rs:142-149`, `src/runtime/code_memory.rs:23-24`).
  - the inner linear memory, up to the header's cap. The input is copied into it when the inner
    `invoke` is called, so that copy counts against the cap.
  - the Pulley stack, and the engine, store and instance.
  - the result, copied out of inner memory, and then out again to the host.
- Linear memory never shrinks, so an instance's peak is the sum of what was live at once. A host that
  builds the frame in place holds the artifact three times (its frame, the runner's copy, Wasmtime's
  copy) and the input twice outside the inner memory.
- The runtime build declares a maximum linear memory of 2112 MiB (amended 2026-11-11, Chris Byrd).
  Inner memory is Wasmtime's `MallocMemory`, which doubles its capacity and copies on growth, so the
  last doubling holds the old and the new capacity and every earlier one at once: under 4 x the
  header's cap (2048 MiB at 512 MiB; the worst case, growth by `memory.size + 1` from one page,
  peaks at 2,046.9 MiB), plus the runner's own 64 MiB. A host may allow the header's full
  512 MiB, and a JavaScript host cannot cap an instance from outside, so this maximum and the
  platform's own limit are what bound an escaped verb. On Node that is now 2112 MiB of the
  runner's linear memory (was 576 MiB). The 4x peak applies at every header cap: at workerd's 32 MiB
  default, a verb restactd serves can need more than 128 MiB of the runner's linear memory before the
  JS heap is counted, which is over workerd's 128 MiB isolate limit.
- The compiler build declares a maximum linear memory of 1024 MiB (amended on 2026-11-13 by Christopher Byrd).
  That is restactd's default compile ceiling, so a compile restactd's default refuses for memory is
  refused here near the same point (D3). Its peak does not follow the component's size: nested
  `br_table`s that the count accepts reach 1,297 MiB at 75,216 bytes and 3,593 MiB at 133,834 bytes,
  and without a maximum only the 4 GiB wasm32 address space or the platform's limit stops them.
  A size cap does not bound it (H6, H12). A compile that reaches the maximum fails an allocation and the
  instance traps, so the host classifies the trap (H14).
- restact-js plans 32 MiB on workerd and 512 MiB on Node, with 32 MiB as the default (H13).

**D13 — The published calibration.** H6 and H12 depend on numbers. `docs/reference/wasm-runner.md`
publishes them, re-measured whenever the pair's sha256s change:

- compile time and peak memory against component size, at enough sizes to fit a line, so a host can
  choose a size cap and a deadline for ordinary code, and see the shapes no size cap bounds
- the in-runner hash cost in ms per MiB of artifact, on Node 22 and on workerd
- inner fuel per second on native Wasmtime, Node 22 and workerd
- a workerd RUN at 32 MiB inner memory with a 12 MiB input and a 1 MiB component

The compiler's linear-memory peaks equal native Wasmtime's on workerd at all 66 points compared, and on
Node 22 lie between 0.8 MiB below and 6.8 MiB above them, at 15 points. Peak isolate memory on
Cloudflare's own platform can only be measured there; where it comes from elsewhere, the reference
says so.

## Questions decided

- **M1, Pulley:** accepted (D11), on the condition of H6.
- **Q1, the import list:** the runner returns it, as full names with versions as declared (D2).
- **Q2, the memory ceiling:** 32 MiB by default, as on restactd (H13); the ceiling is the host's
  (D12).
- **Q3, the per-run hash:** on every RUN, outside inner fuel, with no cache and no skip flag (D5).
- **Q4, the layout:** as proposed, with bare names in `SHA256SUMS` and fixed wasm names (D1).
- **Q5, where VALIDATE runs:** neither frame assumes a shared isolate or instance (D2).

## Alternatives considered

- **Amend ADR-0119.** Lost: different owner, trust root, engine and boundary, and part of this is a
  contract for other hosts.
- **Wait for Pulley to reach Tier 1.** Lost: there is no date, and restact-js would ship with no Wasm
  tier and fail the conformance core profile.
- **Ship the tier off by default, or marked experimental.** Lost: a default deployment fails the same
  profile, and the boundary is the same either way.
- **A host memory cap on both instances** (the proposed H6). Lost: a JavaScript host cannot cap a
  wasm instance's linear memory from outside. The two builds' declared maximums
  (D12) and the platform's limit take its place, and H6 requires them where a host cannot preempt.
- **An HMAC-sealed artifact with a host key in the frame.** Self-authenticating in a cache, and it
  needs no record rewrite at re-pin. Lost: it brings a secret into a guest, Workers would need key
  management, and determinism already makes re-pin rewrites cheap and idempotent.
- **A hash check by the host only.** Lost: restact-js cannot hash synchronously in its in-process
  child (WebCrypto is async), and a host that skips the check would reach the `unsafe` directly. A
  host may still check as well.
- **A per-isolate verified cache, or a header flag that skips the hash.** Lost: a fresh instance per
  RUN cannot hold a cache, and a skip flag lets a host reach the deserialize unverified.
- **Deserialize in place (`Component::deserialize_raw`).** It saves one copy of the artifact. Lost:
  it adds a second `unsafe` precondition that the hash does not cover (the bytes must outlive the
  component and never change), and the guard refuses it.
- **Import names with versions stripped.** Lost: a host without a parser could not recover the
  declared names, and H8 needs them.
- **`SHA256SUMS` with directory paths.** Lost: `sha256sum -c` fails in a vendored copy.
- **Artifacts from restactd's native engine (`host/cwasm`).** Impossible: its Cargo features (`gc`,
  `async`) and target make artifacts that Pulley32 runners refuse, and native code cannot run in a
  JavaScript host.
- **A counter inside the runner.** Lost: each RUN is a fresh instance (H4), so a parent and its
  child never share one.
- **A child-only cap, with nothing charged back.** Lost: the parent resumes with all it lent, so
  every level of a tree about doubles the spend, the overspend restactd's own pool closes.
- **No settle, each frame charged its whole grant.** Lost: a child whose verb fuel is at least what
  its parent lent takes all of it and returns none, so the parent resumes on 0 after any compose.
- **A fuel-used trailer on the RUN result.** Lost: the result is
  `result<payload, invocation-error>`, so a trailer fits only the success arm, where `settle` works
  on every outcome.
- **A change to the standard `compose` interface.** Lost: it exposes a metering channel to every
  guest and needs a `wit/` change (ADR-0116) and every host to follow.
- **Keeping the standard `compose` import beside `fuel`.** Lost: a host could wire the plain import
  and silently lose metering.
- **A version 2 run header.** Lost: the runtime build's changed import list already makes a host
  without `fuel` fail to instantiate it.
- **Compile on every invocation.** Lost: about 1.5 ms per KB of Cranelift work each call, and 5 MB
  more for every instance.
- **A different interpreter (wasmi or similar).** Lost: no component model, different fuel semantics
  from restactd, and a second engine in the trusted base.
- **Inner WASI as traps (the spike).** Lost: a std guest that reads a clock or random bytes traps.
- **`wasmtime-wasi` inside the runner.** Lost unless it builds for wasm32-wasip2. It is a larger
  trusted base, and its dependencies target native systems.
- **Parity through restactd by deploying the runner as a verb.** Lost: the `llm` import needs a
  connector, ADR-0147 rewrites the runner's codes, and restactd has no use for it.
- **Shipping the pair in the server tarballs and images.** Lost: 6 MB that restactd never loads.
- **A new error code for integrity failures.** Lost: a registry change, and no client acts
  differently from `internal`.
- **The superset world for the compiler.** Lost: it gives hosts eight interfaces to deny for a
  component that never calls them.
- **A third build for HTTP verbs.** Lost: about 3 MB, a third pinned file name and calibration, and a
  per-verb choice of build, to spare a host two imports it already gives the script runners.
- **Buffering the response in the runner.** Lost: it copies ADR-0161 D11's record-dependent checks into
  the runner, `request.header` still needs the host, and the answer would differ from the script
  runners'.
- **VALIDATE that knows the `http` declaration.** Lost: the verdict would depend on host state, breaking
  D10 and the H2 cache key, and changing `http` would force a recompile. H16 applies the rule from the
  import list.
- **Linking `request` and `response` in every mode.** Lost: a non-HTTP RUN of an HTTP component would
  rely on the host refusing the calls, and a host could not tell the frames apart.
- **The request carried in the frame.** Lost: the runner would copy ADR-0161 D8's declared-header and
  synthetic-view rules, where forwarding keeps them in the host, as for the script runners.

## Consequences

- restact-js can run uploaded Wasm with fuel and memory limits on Node and workerd, with the same
  refusals and limit codes as restactd.
- The runners tarball grows by about 6 MB. The release build gains a Docker stage, two
  link-time-optimized Wasmtime builds.
- Every Wasmtime bump re-releases the pair, and consumers re-pin and recompile.
- A consumer that pins the sha256 of `SHA256SUMS` re-pins when `wasm-runner.json` alone changes.
- A change to the pair's sha256s means re-measuring the calibration (D13).
- A host that runs the ledger can advertise `maxComputeUnits` for Wasm verbs while every frame that
  can join the tree draws from the one pool (H19), and a tree whose frames together spend more than
  the root's fuel ends with `cpu-budget`, which the edge answers `429`. A host that cannot bind
  `fuel` cannot instantiate the runtime build, so every consumer re-pins and binds it.
- CI gains the wasm-runner's clippy, unit and harness tests, gated on changed paths and run nightly.
- A new host interface in `HOST_INTERFACES` cannot land until the vector says whether the
  wasm-runner forwards it.
- A host provides `request` and `response` to the runtime build on every RUN, and maps both runners'
  `0x03` frames with one code path, keeping H7's attested codes for the wasm-runner.
- The import vector marks `request` and `response` `host_rule: http`. A restactd unit test ties the
  marker to restactd's own HTTP import rule.
- The runtime build's own import list is written out by hand in the `runner` world of
  `wit-runner/fuel.wit` and linked one interface at a time in `run.rs`. A new interface in the verb
  world (for example a webhook interface) is not picked up on its own: it needs a line in that world,
  a forwarder in `forward.rs`, a link in `run.rs`, and a vector verdict, or a verb using it passes
  VALIDATE and traps at RUN.
- The wasm-runner reads no clock during a run, and fuel exhaustion is a trap. A host that cannot preempt
  it stops a run only by the fuel cap. Wasmtime charges a bulk memory or table operation after it runs,
  and `memory.grow` one fuel per 64 KiB page while it zeroes its new region, and it charges instantiating a
  memory nothing, so a frame runs beyond its fuel by zeroing the inner memory cap (512 MiB) once and then one
  bulk operation. That host sizes its platform CPU limit for it (H6). On the release pair zeroing 512 MiB takes
  66 ms natively, 76 ms on Node and 69 ms on workerd, and zeroing it then copying it takes 104, 119 and 111 ms;
  a fill or copy of the cap is charged about 5.4e8 fuel (`calibration/results.json` `bulk_ops`).

## Channel reach

Host-side and channel-neutral for restactd:

- **HTTP API:** no change.
- **`restact mcp` bridge:** no change.
- **`plugins/` skills:** no change.
- **Other hosts:** the consumer is restact-js, a separate implementation, through the release asset
  and `docs/reference/wasm-runner.md`.
- **restactd's executor backends and stores:** not touched.

## Residual risk

- **Pulley is Tier 2.** Wasmtime will not issue advisories for Pulley bugs. A Cranelift or Pulley bug
  that escapes the inner sandbox controls one runner instance, bounded by H4 to H6. We follow
  Pulley's tier and its fixes at each Wasmtime bump.
- **A host that cannot preempt.** An escaped verb runs until the platform stops it: workerd's CPU
  limit, or nothing on an in-process driver (Deno, Bun, or Node without a worker pool). The declared
  maximums bound the memory of a compile and a run (D12), but nothing bounds an escaped run's time. That
  is why untrusted Wasm verbs belong on a host that can preempt.
- **No outside memory cap on a JavaScript host.** The runner's declared maximum bounds an escaped
  verb, and on workerd the isolate's own limit is lower and stops it first.
- **The custom platform's memory functions.** They must use matching layouts. They are reviewed and
  exercised by the tests. Wasmtime's read-only freeze of its artifact copy is also a no-op there;
  Wasmtime treats that freeze as defense in depth (`src/runtime/code_memory.rs:443-448`).
- **An escaped inner verb can forge runner codes**, and use CPU up to the host's outer limit.
- **An escaped frame is unmetered.** It can report any `lent` or `left`, skip `settle` or call
  `fuel.compose`. The host clamps both numbers to what the frame holds, so it cannot mint fuel, only
  return it early, and the rest of the tree can spend the budget while it keeps computing.
  `maxComputeUnits` binds honest frames only, and H6's deadline bounds the rest.
- **A host that implements H18 wrongly overspends silently.** The harness's ledger and its scenario
  tests are the executable reference.
- **Hashing costs time on every RUN**, outside inner fuel. The published cost per MiB lets a host size
  its deadline.
- **The import vector catches only listed names.** A new host interface is forced into it.
- **A component broken twice.** A component that imports `request` or `response` without `http` and also
  fails the link check is refused by the runner and host for the link failure, where restactd answers
  its HTTP check first. Both refuse.
- **restactd's HTTP import check matches a prefix**, so it answers an import named
  `rest-act:plugin/requests` with the `http` refusal, where the runner refuses it as an undefined
  interface.
- **A host that shares frame state across instances.** It would show a callee the root's request or let
  it set the root's status. The runner cannot detect this. H17 forbids it.

## References

- restactd#1262, restactd#1257, restactd#1238, restactd#1494, restactd#1498, restactd#1484, restactd#1503,
  stackumi/restact-js#27, stackumi/restact-js#2 (its ADR 0002), restact-js ADR 0003 and ADR 0011 section 4,
  stackumi/restact#142 and #145
- ADR-0024, ADR-0082, ADR-0119, ADR-0147, ADR-0154, ADR-0161 (D3, D6, D8, D9, D11, D16, D23, D24)
- The draft's §languages and Security Considerations
- Wasmtime stability tiers and security policy (docs.wasmtime.dev)
- Wasmtime 50.0.1 source: `Component::deserialize` and `Engine::load_code_bytes`
- [`docs/reference/wasm-runner.md`](../../docs/reference/wasm-runner.md)
- `examples/wasm-runner/wit-runner/fuel.wit`
