# The wasm-runner

The wasm-runner is a pair of trusted WebAssembly components that let a host with no native Wasmtime run an uploaded REST:ACT component as data. One component compiles the upload when the verb is deployed. The other runs the compiled form on every invocation, under fuel and memory limits. restactd does not load them: its own Wasm verbs run natively. They are for other hosts, such as a JavaScript host on Node or Cloudflare workerd, that embed the pair through a tool like jco.

The code is in `examples/wasm-runner/`, and [the architecture note](../architecture/subsystems/wasm-runner.md) says how it is put together. This page is the contract a host works against.

## What ships

The pair is in the `restactd-runners` tarball (see [Install](../start/install.md)), under `share/restactd/runners/wasm-runner/`. The host archives do not contain it.

| File | What it is | When a host loads it |
|---|---|---|
| `wasm_compiler.wasm` | Wasmtime with Cranelift and Pulley. Handles frame mode `0x02` (VALIDATE) only. Its world is `plugin`. | When a verb is deployed. |
| `wasm_runner.wasm` | Wasmtime's runtime and Pulley, no Cranelift. Handles frame mode `0x01` (RUN) only. Its world is `plugin-object-compose-event-llm`. | On every invocation. |
| `wasm-runner.json` | Build facts: the Wasmtime version, both feature sets, the engine config, the frame versions, the limit ceilings and the runner codes. | When pinning, and when computing cache keys. |
| `SHA256SUMS` | The sha256 of the other three files. | When pinning. |

Each build answers `internal` ("unsupported frame mode") to the other's mode. The two wasm file names are fixed: jco names the core modules it generates after them, so a rename breaks every consumer.

### SHA256SUMS

`SHA256SUMS` has exactly three lines, in the form `<64 hex digits>  <name>` (two spaces). The names are bare, with no `./` and no directory part, and they come in C-locale byte order:

```text
<sha256>  wasm-runner.json
<sha256>  wasm_compiler.wasm
<sha256>  wasm_runner.wasm
```

The file never lists itself. Because the names are bare, `sha256sum -c SHA256SUMS` passes in any copy of the directory.

### Pinning

A host pins both components by sha256 from the release and checks them when it loads them. It never patches them. It can pin the two wasm files individually, or pin the sha256 of `SHA256SUMS`, which fixes all three files at once. The second choice means a change to `wasm-runner.json` alone also changes the pin.

```sh
sha256sum SHA256SUMS                     # the one value that pins the set
sha256sum -c SHA256SUMS                  # run inside the directory: checks all three files
```

## The frame

Both builds take the outer frame the script runners use:

```text
0x52 0x41 | mode u8 | script length u32 LE | script | input
```

The result of a call is a list of bytes, or an error with a code and a message. A frame that is too short, has another magic, or declares a script longer than the rest of the frame answers `internal`.

### VALIDATE (mode 0x02, compiler build)

The script is the uploaded component. The input must be empty. The answer is one buffer, the envelope:

```text
0x01                         envelope version
sha256 of the artifact       32 bytes
import count                 u32 LE
per import                   u16 LE length, then the UTF-8 name
artifact                     the rest of the buffer
```

Each import name is the full name of a top-level import exactly as the component declares it, version included (for example `wasi:random/random@0.2.12`), in declaration order, with no normalisation and no de-duplication. A host with no component parser takes its grants from this list.

### RUN (mode 0x01, runtime build)

The script is a 52-byte header followed by the artifact. The input is the verb's input, and the runner passes it to the verb's `invoke` unchanged.

```text
0x01                         header version
reserved                     3 bytes, all zero
expected sha256              32 bytes
fuel                         u64 LE, in [1, 100,000,000,000]
memory                       u64 LE bytes, in [64 KiB, 512 MiB]
artifact                     the rest of the script
```

The runner refuses a short header, an unknown version, a reserved byte that is not zero, and a fuel or memory value outside its range. Each refusal answers `internal` with fixed text.

### The two frames share nothing

The envelope holds the hash, the import list and the artifact together. The run header holds everything a RUN needs. VALIDATE and RUN share no isolate, instance, process or cache, so a host may compile in one place and run in another, or store an envelope and run it days later. Nothing in either frame assumes otherwise.

### The runtime build's imports

The runtime build imports the six host interfaces and forwards each call to them, as the caller:

```text
rest-act:plugin/host@0.1.0       rest-act:plugin/compose@0.1.0    rest-act:plugin/object@0.1.0
rest-act:plugin/event@0.1.0      rest-act:plugin/llm@0.1.0        rest-act:plugin/identity@0.1.0
```

Its other imports are `rest-act:plugin/types@0.1.0` and the `wasi:` interfaces at version `0.2.12` that the Rust standard library needs: `io/poll`, `io/error`, `io/streams`, `clocks/monotonic-clock`, `clocks/wall-clock`, `random/random`, `random/insecure`, `random/insecure-seed`, `cli/environment`, `cli/exit`, `cli/stdin`, `cli/stdout`, `cli/stderr`, the `cli/terminal-*` interfaces, `filesystem/types` and `filesystem/preopens`. A host must provide every one of them when it instantiates the runtime build: the Rust standard library links them all, though the runner calls only the clock, random and poll interfaces. `wasm_compiler.wasm` imports only `types` and `wasi:` interfaces. The authoritative list for a given build is `wasm-tools component wit <file>`.

The verb inside the runner sees an inert WASI. It has no environment, no arguments and no preopened directories. Standard input is at end-of-file, and standard output and error are discarded under write caps. Clocks are floored to 1 ms. Random bytes are forwarded to the host and capped at 64 KiB per call. Clock waits go to the host's poll. A call to `exit` traps.

## VALIDATE in order

1. A component over 10 MiB is refused `invalid-component`.
2. The runner counts what the component will cost to compile: defined functions, function types and canonical entries (trampolines), at every nesting level, and the component instances the component flattens to, the root counting one. More than 50,000 units, or more than 2048 instances, is refused `invalid-component` with both numbers. So is a component-typed import, or an alias of a component out of an instance. `RESTACT_MAX_COMPONENT_FUNCTIONS` in [Configuration](../configuration.md) gives the full unit rule: canonical entries weigh more than one, component-level work counts once per flattened instance, and imported functions do not count. The runner's unit limit is fixed at restactd's default; a restactd that raised `RESTACT_MAX_COMPONENT_FUNCTIONS` accepts larger components than the runner does. The limits are recorded in `wasm-runner.json` as `max_component_functions` and `max_component_instances`.
3. The runner reads the component's top-level sections and checks every import against restactd's allowlist, before it compiles anything. A refused import answers `disallowed-import`.
4. It compiles the component. A component Wasmtime cannot parse or validate answers `invalid-component`.
5. It applies the limits restactd's pooling allocator would apply at compile time, which the runner has no pool to enforce. A component over them answers `invalid-component`.
6. It links the component against the runtime build's world. A member or version the world lacks answers `disallowed-import` naming the instance. A component that does not implement the verb world answers `invalid-component`.
7. It serializes the artifact, hashes it and returns the envelope.

The runner serves only the `invoke` verb worlds: a component that imports `rest-act:plugin/request` or `rest-act:plugin/response` (an HTTP-shaped verb) is refused `disallowed-import`.

The refusals and their wording are restactd's. A host makes the checks that depend on its own state from the returned import list: an `llm` import with no connector, `llm` purity, and the grants.

A test vector of import names, `examples/wasm-runner/tests/import-policy.json`, is shared by the runner's tests and a restactd unit test. It fails if the runner accepts an import restactd refuses, or if a host interface has no entry.

## RUN in order

1. The runner parses the header, builds its engine and hashes the artifact bytes it was given.
2. If the hash differs from the header's expected hash, it answers `internal` "artifact integrity check failed". It deserializes the artifact only when the hashes match.
3. If Wasmtime refuses the artifact for an incompatible version, feature set or setting, it answers `internal` "artifact incompatible with this runner". Running out of memory while loading answers `internal` "out of memory while loading the artifact".
4. It re-checks the loaded component's imports against the allowlist. A refused import answers `internal` "artifact integrity check failed".
5. It builds a fresh store, sets fuel and the memory cap from the header, and instantiates the verb against the forwarding linker.
6. It calls `invoke` with the input and classifies the outcome.

Every RUN hashes the artifact, next to the deserialize, on the runner's own copy of the bytes. The hash runs outside inner fuel, so it costs wall-clock time that fuel does not count. The host's CPU deadline covers it. There is no cache of a verified result and no flag to skip the hash, so a header can never reach the deserialize unverified.

The store limits mirror restactd's: 1000 component instances and 1000 core instances, 256 memories, 256 tables, 100,000 table elements in total, and a 1 MiB wasm stack.

## Errors

| Code | Raised when |
|---|---|
| `internal` | The frame or a header is malformed, the mode belongs to the other build, VALIDATE has input, the artifact hash does not match, the artifact is incompatible or cannot be loaded, or the engine cannot be set up. |
| `invalid-component` | The component is over 10 MiB, is over the compiled-unit count or the 2048-instance cap, is not a valid component, exceeds restactd's pool limits, or does not implement the verb world. |
| `disallowed-import` | The component imports an interface restactd refuses, or one the runtime build's world does not provide. The message is `module imports forbidden interface '<name>'`. |
| `cpu-budget` | The inner verb ran out of fuel. |
| `memory-limit` | The inner verb's memory or table growth was refused, or the wasm stack overflowed. A refused growth outranks fuel, so a verb that exceeds its memory and then loops answers `memory-limit`. |
| `trap` | The inner verb trapped for any other reason. |
| `invalid-input` | The inner verb returned `cpu-budget`, `memory-limit`, `trap` or `internal` that no forwarded import handed it in this frame. The message is `the verb raised '<code>', a code only the host may raise: <message>`. |

The runner mints `cpu-budget`, `memory-limit`, `trap` and `internal`. Any other code the verb returns passes through unchanged, for the host's own reserved-code gate. [Errors](errors.md) lists what each code means over HTTP.

## The host contract

A host that runs the wasm-runner follows these rules. MUST and SHOULD carry their usual meaning.

- **H1.** The host MUST keep the uploaded component as the source of truth, and MUST NOT accept an artifact from a client, an import, a backup or a restore. A restore drops the artifact cache.
- **H2.** The host MUST key cached artifacts on the component's sha256 and on a value that fixes both builds: their two sha256s, or the sha256 of the release's `SHA256SUMS`. It records the artifact's sha256 with the verb, written only from the paired compiler's VALIDATE result.
- **H3.** The host MUST pass that recorded hash as the run header's expected hash, never a hash computed from the bytes being loaded. It MAY also verify the hash before sending the frame.
- **H4.** The host MUST use a fresh runner instance for each RUN and a fresh compiler instance for each VALIDATE, never shared across invocations or principals.
- **H5.** The host MUST bind the runner's imports by the verb's recorded grants, run every forwarded call as the caller, and deny a withheld capability at its own boundary, as for an interpreted verb.
- **H6.** The host MUST bound the compiler and runner instances with a CPU deadline where it can preempt them (its own deadline or the platform's CPU limit), and with a component size cap taken from the published calibration where it cannot. It SHOULD set inner fuel below its CPU deadline, using the published calibration. Untrusted Wasm verbs belong on a host that can preempt.
- **H7.** The host SHOULD treat `cpu-budget`, `memory-limit`, `trap` and `internal` returned by a wasm-runner frame as attested by the runner, and pass every other code through its own reserved-code gate.
- **H8.** The host MUST derive grants from the VALIDATE import list after its own state checks.
- **H9.** The host MUST pin both components by sha256 from the release, directly or through the sha256 of `SHA256SUMS`, check them at load, and never patch them.
- **H10.** On a re-pin, the host misses the cache and recompiles from the component. A rewrite of the recorded hash that is conditional on the component hash is idempotent, because compiles are deterministic.
- **H11.** The host MUST build the header only from its configuration and the verb record.
- **H12.** The host SHOULD refuse a component above its own size cap before VALIDATE, with the cap set from the published compile peaks and its own memory budget.
- **H13.** The host SHOULD give a verb that requests no memory restactd's default of 32 MiB, so the verb behaves the same on both. The ceiling is the host's choice, up to the header's 512 MiB.

## What Tier 2 means

The inner engine is Pulley, Wasmtime's portable interpreter. Wasmtime classes Pulley as a Tier-2 feature and issues security advisories only for Tier-1 bugs, so a bug in Cranelift's Pulley backend or in the interpreter gets no advisory. The runner accepts that, because the draft requires a server to execute the WebAssembly form of a verb, and waiting for Pulley to reach Tier 1 has no date. Each Wasmtime bump brings Pulley's fixes with it.

The security boundary is therefore the outer component, held by H4 to H6: a fresh instance, a CPU deadline, and a bound on memory. It is not the inner sandbox. A Pulley or Cranelift bug that escapes the inner sandbox controls one runner instance, and an escaped verb can use CPU up to the host's outer limit and can forge runner codes. A host that cannot preempt an instance (an in-process driver such as Deno, Bun, or Node without a worker pool) cannot stop an escaped verb, which is why untrusted Wasm verbs belong on a host that can preempt.

## Memory

During a RUN, the runner's linear memory holds, at once:

- the frame (header, artifact and input), copied in by the canonical ABI. It lives for the whole RUN, because the input is passed on from it;
- Wasmtime's own copy of the artifact. Deserializing copies the slice into a buffer Wasmtime owns, rounded up to the 64 KiB page, and keeps it for the component's life;
- the inner linear memory, up to the header's cap. The input is copied into it when `invoke` is called, so that copy counts against the cap;
- the Pulley stack, and the engine, store and instance;
- the result, copied out of inner memory, and then out again to the host.

Linear memory never shrinks, so an instance's peak is the sum of what was live at once. A host that builds the frame in place holds the artifact three times (its frame, the runner's copy and Wasmtime's copy) and the input twice outside the inner memory.

The runtime build declares a maximum linear memory of 2112 MiB. Inner memory doubles its capacity and copies on growth, so the last doubling holds the old and the new capacity, and every earlier one, at once. That is under four times the header's cap: 2048 MiB at the 512 MiB maximum, and in the worst case, growth by `memory.size + 1` from one page, 2,046.9 MiB, plus the runner's own 64 MiB. The factor of four applies at every cap. At a 32 MiB cap, a verb that restactd serves can need more than 128 MiB of the runner's linear memory before a JavaScript heap is counted.

A JavaScript host cannot cap an instance's memory from outside, so the declared maximum and the platform's own limit are what bound an escaped verb. The compiler build declares no maximum, and its peak grows with the component's size, so a host bounds it with a size cap (H6, H12).

The default for a verb that requests no memory is 32 MiB (H13). The ceiling a host allows is its choice, up to 512 MiB.

## Calibration

H6 and H12 depend on measured figures: compile time and compiler peak memory against component size, the in-runner hash cost per MiB, inner fuel per second, and the memory of a RUN at 32 MiB with a 12 MiB input and a 1 MiB component. The measured figures are published with the release.

The linear-memory peaks do not depend on the engine that runs the components. Peak isolate memory on Cloudflare's own platform can only be measured there, so any figure for it taken elsewhere is an estimate.

## Determinism

Compiling the same component with the same compiler gives the same artifact bytes, whatever the random seed or clock. That is why a re-pin can safely recompile (H10) and why the artifact's sha256 identifies it.

## Version policy

The runner's Wasmtime moves in lockstep with the host's, and a release test fails when they differ. A Wasmtime bump changes both wasm files and so invalidates every cached artifact. A consumer that re-pins recompiles from the uploaded component. The same holds when `wasm-runner.json` changes and the pin is the sha256 of `SHA256SUMS`.
