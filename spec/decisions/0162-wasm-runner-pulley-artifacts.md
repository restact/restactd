---
status: proposed
summary: >-
  The wasm-runner ships as two wasm32-wasip2 components in the runners tarball: a compiler that checks
  imports and compiles to a pulley32 artifact, and a runner that deserializes only after the artifact's
  sha256 matches the run header. The outer component boundary is the security boundary. No WIT,
  schema, registry or feature-token change.
---
# ADR-0162 — The wasm-runner: Pulley artifacts compiled at deploy, and the host contract (restactd#1262)

**Status.** Proposed 2026-11-10. **Feature token:** none; restactd serves nothing new. **Driven by:**
restactd#1262 and the spike in restactd#1257; stackumi/restact-js#27, which runs uploaded components
through the pinned runner; Chris Byrd's ruling of 2026-11-10 that this ships before the public
release and that the `unsafe` deserialize gets a security review. **Amends:** none. It applies the
order of ADR-0119 (verify, then deserialize) and its counted-allow guard, ADR-0024's runner frame and
ADR-0147's runner-code rule, without changing them.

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

## Decisions

**D1 — What ships.**

- One crate, `examples/wasm-runner`, outside the workspace with its own lock, built twice with plain
  `cargo build --locked --release --target wasm32-wasip2`:
  - `wasm_compiler.wasm` (feature `compiler`: Cranelift and Pulley) handles only mode `0x02`. Its
    world is the minimal `plugin` world.
  - `wasm_runner.wasm` (no default features: runtime and Pulley) handles only mode `0x01`. Its world
    is `plugin-object-compose-event-llm`.
  - Any other mode, or a mode sent to the other build, answers `internal`.
- Both files, a `SHA256SUMS` and the committed `wasm-runner.json` (the Wasmtime version, both feature
  sets, the engine config, the frame versions, the limit ceilings and the runner codes) ship only in
  the `restactd-runners` tarball, under `share/restactd/runners/wasm-runner/`. They are built in their
  own stage of `release/build.Dockerfile` from the pinned Rust image.
- restactd does not load the wasm-runner. Its own Wasm verbs keep running natively.

**D2 — The frame.** The ADR-0024 outer frame is unchanged.

- VALIDATE: the script is the component. The result is an envelope: a version byte, the artifact's
  sha256, the component's top-level import names, then the artifact.
- RUN: the script is a versioned header (the expected sha256, fuel, and memory bytes), then the
  artifact. The input follows the frame as the verb's input.
- A malformed header, or a fuel or memory value outside `[1, 100,000,000,000]` or
  `[64 KiB, 512 MiB]`, answers `internal`.

**D3 — Validation order and parity with restactd.**

- The order is: the size cap (10 MiB); a top-level parse; restactd's import allowlist
  (`ALLOWED_IMPORT_PREFIXES`, `HOST_INTERFACES`), applied before any compile; a compile; a typed world
  check against the superset world; serialize; hash.
- The refusals are restactd's: `invalid-component` and `disallowed-import`.
- The host makes the checks that depend on its own state from the returned import list: an `llm`
  import with no connector, llm purity, and the grants.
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
- An integrity failure answers `internal` "artifact integrity check failed". A Wasmtime compatibility
  refusal answers `internal` "artifact incompatible with this runner". No new error code.

**D6 — Running.**

- Fuel and the memory cap come from the header. The other store limits mirror restactd's.
- The engine and store are fresh for each frame.
- `OutOfFuel` answers `cpu-budget`, a limiter denial `memory-limit`, any other trap `trap`.
- The runner mints `cpu-budget`, `memory-limit`, `trap` and `internal`. An inner verb that returns
  one of them, other than an error a forwarded import handed it in this frame, gets `invalid-input`
  with ADR-0147's sentence. Other codes pass to the host's gate.

**D7 — Imports.**

- The runtime build forwards all six interfaces (`host`, `compose`, `object`, `event`, `llm`,
  `identity`) to its own imports.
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
- H2 MUST key cached artifacts on (component sha256, compiler sha256, runner sha256), and record the
  artifact's sha256 with the verb, written only from the paired compiler's VALIDATE result.
- H3 MUST pass that recorded hash as the run header's expected hash, never a hash computed from the
  bytes being loaded. It MAY also verify the hash before sending the frame.
- H4 MUST use a fresh runner instance for each RUN and a fresh compiler instance for each VALIDATE,
  never shared across invocations or principals.
- H5 MUST bind the runner's imports by the verb's recorded grants, run every forwarded call as the
  caller, and deny a withheld capability at its own boundary, as for an interpreted verb.
- H6 MUST bound the compiler and runner instances with its own CPU deadline and memory cap, and
  SHOULD set inner fuel below its CPU deadline, using the published calibration.
- H7 SHOULD treat `cpu-budget`, `memory-limit`, `trap` and `internal` returned by a wasm-runner frame
  as attested by the runner, and pass every other code through its own reserved-code gate.
- H8 MUST derive grants from the VALIDATE import list after its own state checks.
- H9 MUST pin both components by sha256 from the release, check them at load, and never patch them.
- H10 On a re-pin, misses the cache and recompiles from the component. A rewrite of the recorded hash
  that is conditional on the component hash is idempotent, because compiles are deterministic.
- H11 MUST build the header only from its configuration and the verb record.
- H12 SHOULD refuse a component above its own size cap before VALIDATE.

**D9 — Version policy.** The wasm-runner's Wasmtime moves in lockstep with the host's. A static
release test fails when they differ. A Wasmtime bump re-releases both files, which invalidates every
cached artifact; consumers recompile on re-pin.

**D10 — Determinism is a tested property.** Fresh compiler instances with different random seeds and
clocks must give identical bytes. Cross-host checks belong to consumers.

## Open questions

Open for maintainer decision; the Decisions above are the recommendations.

- **M1:** accept Pulley (Wasmtime Tier 2) as the inner engine, or wait for Tier 1, or ship it marked experimental.
- **Q1 (restact-js):** does it need the import list from VALIDATE, or does it already parse imports?
- **Q2:** what inner memory ceiling does it plan under the 128 MB isolate?
- **Q3:** is an in-runner hash of each artifact on every invocation acceptable, or does it want a per-isolate verified cache?
- **Q4:** are the file names and the subdirectory under `share/restactd/runners/` fine for its `vendor/` pin layout?
- **Q5:** will it compile in a separate isolate?

## Alternatives considered

- **Amend ADR-0119.** Lost: different owner, trust root, engine and boundary, and part of this is a
  contract for other hosts.
- **An HMAC-sealed artifact with a host key in the frame.** Self-authenticating in a cache, and it
  needs no record rewrite at re-pin. Lost: it brings a secret into a guest, Workers would need key
  management, and determinism already makes re-pin rewrites cheap and idempotent.
- **A hash check by the host only.** Lost: restact-js cannot hash synchronously in its in-process
  child (WebCrypto is async), and a host that skips the check would reach the `unsafe` directly. A
  host may still check as well.
- **Artifacts from restactd's native engine (`host/cwasm`).** Impossible: its Cargo features (`gc`,
  `async`) and target make artifacts that Pulley32 runners refuse, and native code cannot run in a
  JavaScript host.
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
- **The superset world for the compiler.** Lost: it gives hosts six interfaces to deny for a
  component that never calls them.

## Consequences

- restact-js can run uploaded Wasm with fuel and memory limits on Node and workerd, with the same
  refusals and limit codes as restactd.
- The runners tarball grows by about 6 MB. The release build gains a Docker stage, two
  link-time-optimized Wasmtime builds.
- Every Wasmtime bump re-releases the pair, and consumers re-pin and recompile.
- CI gains the wasm-runner's clippy, unit and harness tests, gated on changed paths and run nightly.
- A new host interface in `HOST_INTERFACES` cannot land until the vector says whether the
  wasm-runner forwards it.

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
- **The custom platform's memory functions.** They must use matching layouts. They are reviewed and
  exercised by the tests.
- **An escaped inner verb can forge runner codes**, and use CPU up to the host's outer limit.
- **Hashing an artifact costs time on every invocation**, measured and published.
- **The import vector catches only listed names.** A new host interface is forced into it.

## References

- restactd#1262, restactd#1257, stackumi/restact-js#27, stackumi/restact-js#2 (its ADR 0002)
- ADR-0024, ADR-0082, ADR-0119, ADR-0147, ADR-0154, ADR-0161
- The draft's §languages and Security Considerations
- Wasmtime stability tiers and security policy (docs.wasmtime.dev)
- `docs/reference/wasm-runner.md`
```
