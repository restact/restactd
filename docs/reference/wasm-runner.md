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

A JavaScript host cannot cap an instance's memory from outside, so the declared maximum and the platform's own limit are what bound an escaped verb. The compiler build declares no maximum. For ordinary code its peak grows with the component's size; deeply nested blocks grow with the square of their depth, so a size cap holds them only on the sizes measured, and a component of a few kilobytes that declares many tables costs gigabytes, so no practical size cap bounds it (see [Calibration](#calibration)).

The default for a verb that requests no memory is 32 MiB (H13). The ceiling a host allows is its choice, up to 512 MiB.

## Calibration

H6 and H12 depend on measured figures. They are in `examples/wasm-runner/calibration/results.json`, taken on 2026-11-13, and rendered here. The key each figure comes from is in brackets.

### What was measured

The release build of the pair (`pair_sha256`), the one a host pins:

```text
4a08d35c78ab911e4758f540b20ea556d4838a938ce6f385c59acb9ed1e42b51  wasm_compiler.wasm
0d783b62fce866d69a65dc2ae34bb14f099cdf95f23e8df1d58fc7c4b832d39a  wasm_runner.wasm
```

Three builds are involved. Each embeds its checkout path, so builds of the same source differ in bytes.

- The native and Node runs (`measured_pair_sha256_ab`), compiler `aa2e7355bc49ebc30b8722f0e9b1ebf7d87706213abaf579ec10b8342bbe69c2`, runner `23c7224467e45dcc3d89d707260a8a239ad91907c41fa77eeeab86c03d79bf99`. A later source change to the compiler's count pass, overflow-safe arithmetic that does not alter these shapes, makes its compiler differ from the other two.
- The workerd runs and the local anchors (`local_build_sha256`), compiler `ec07f8865d2342a87f8f597595cf47a6c13b4cb48a50352e14e64e9c46ccfe06`, runner `23c7224467e45dcc3d89d707260a8a239ad91907c41fa77eeeab86c03d79bf99`.
- The release build above.

Seven anchor points re-measured on the local and the release pair (`anchors`) match the full run: every peak to the 64 KiB page, every time within the rule below. They bridge the three builds at those seven points, not elsewhere.

| | Version |
|---|---|
| Wasmtime (native) | 50.0.1 |
| Node | v22.23.4 (V8 12.4) |
| jco, preview2-shim | 1.41.0, 0.31.0 |
| workerd | 1.20261108.1, compatibility date 2026-11-01 |
| CPU | AMD Ryzen 7 5800X, 8 cores |

[`versions`, `workerd.meta`]

A peak is the largest linear memory the instance asked for, in MiB of 1,048,576 bytes. Linear memory never shrinks, so that is the instance's peak. On workerd it equals the native figure at all 66 points both ran (`workerd.validate_vs_native_pages`). On Node it is up to 6.8 MiB higher than native, with the largest difference at the 4 MiB point (75.5 against 68.7 MiB); the cause is not established. Times are wall-clock.

Each figure is the lower of two runs that agree: within 10%, or within 10 ms when both are under 100 ms. The exceptions are the workerd VALIDATE column, which ran once, and the workerd hash row, taken from the second run because the first started at a load of 7. A point that missed that was run a third time and the lower of the closest two kept (`reruns`). Peaks agree to the 64 KiB page across runs, bar one Node point two pages apart (`agreement`). One Node first-call (cold) time, a VALIDATE of 16,384 escaped functions, stayed 11% apart after the third run. Its warm time, the one published, agreed.

### Compiling ordinary code

VALIDATE on the compiler build, against component size. The code-heavy components are generated, at 64 KiB to 10 MiB, and the two runners are real components. [`items.validate_code_heavy`, `items.node-validate`, `ten_mib_point`, `workerd.validate`]

| Component | Bytes | Functions | Peak | Native | Node | workerd |
|---|---:|---:|---:|---:|---:|---:|
| code-heavy 64 KiB | 65,037 | 87 | 3.1 MiB | 119 ms | 180 ms | 167 ms |
| code-heavy 256 KiB | 261,512 | 345 | 6.5 MiB | 480 ms | 627 ms | 595 ms |
| code-heavy 512 KiB | 522,898 | 690 | 11.1 MiB | 932 ms | 1.20 s | 1.15 s |
| code-heavy 1 MiB | 1,048,750 | 1,378 | 20.2 MiB | 1.87 s | 2.41 s | 2.26 s |
| code-heavy 2 MiB | 2,098,637 | 2,755 | 38.4 MiB | 3.75 s | 4.75 s | 4.50 s |
| code-heavy 4 MiB | 4,203,401 | 5,510 | 68.7 MiB | 7.64 s | 9.57 s | 8.97 s |
| code-heavy 8 MiB | 8,407,321 | 11,018 | 135.3 MiB | 15.2 s | 19.8 s | 17.9 s |
| code-heavy 10 MiB | 10,412,966 | 13,638 | 159 MiB | 18.6 s | 24.6 s | 22.5 s |
| js_runner | 989,855 | 2,214 | 35.6 MiB | 2.26 s | 3.25 s | 3.11 s |
| py_runner | 5,894,917 | 7,698 | 146.9 MiB | 10.7 s | 13.3 s | 12.8 s |

The 10 MiB point (`ten_mib_point`) is close to the 10 MiB limit: its artifact is 17.2 MB, 13,638 functions.

Components made of many small functions, where the function count rather than the byte count drives the cost (`items.per_function`):

| Component | Bytes | Functions | Peak | Native | Outcome |
|---|---:|---:|---:|---:|---|
| 49,992 empty functions | 200,301 | 49,994 | 214.5 MiB | 5.19 s | accepted |
| 49,993 empty functions | 200,305 | 49,995 | | | refused before compiling, over 50,000 units |
| 32,753 empty escaped functions | 213,102 | 32,755 | 288.3 MiB | 6.71 s | accepted |
| 49,992 empty escaped functions | 333,775 | 49,994 | 428.9 MiB | 10.3 s | refused after compiling, instance state over 1 MiB |

The fitted lines, over the ordinary-code points above and the function-dense points (`fits`):

```text
peak = a + b x bytes + f x functions
a = 1.69 MiB                 (the trivial verb; 1,769,472 bytes)
b = 36.0 bytes per byte      (fits.peak_bytes.b_bound_bytes_per_byte; 23.2 over the code-heavy points alone)
f = 4.4 KiB per function     (plain), 9.0 KiB (escaped); fits.peak_bytes.f_bytes_per_function

time = c + d x size
c = 1.5 ms
d = 0.0023 ms per byte       (fits.time_ms.d_bound_ms_per_byte; 0.0019 over the code-heavy points alone), 0.10 ms per plain function, 0.20 ms per escaped function
```

For ordinary code `b` already includes the functions that come with the bytes, so use one of `b` and `f` for a component, not both. `b` and `d` are the largest of (value minus `a` or `c`) divided by bytes over the ten ordinary-code points above, so the line lies at or above each of them: `js_runner` sets both. It bounds those ten points, the code-heavy ones and the two runners, and nothing else: at 10 MiB it gives about 359 MiB against the measured 159 MiB. Every other measured shape that the compiler accepts goes past it. The worst rate of each family, as (peak minus `a`) divided by bytes (`items.adversarial_shapes`, `items.pool_parity_shapes`, `items.per_function`):

| Shape | Bytes per byte | At |
|---|---:|---|
| `tables_hostile` | 782,450 | 2,337 bytes, 1,746 MiB |
| `nested_br_table_one` | 28,136 | depth 25,000, 133,834 bytes, 3,593 MiB |
| `nested_br_table` | 15,736 | 64 KiB, 985 MiB |
| data segments | 3,904 | 30,000 segments, 180,331 bytes, 673 MiB |
| `memories_one_module` | 2,913 | 64 KiB, 182 MiB |
| `table_filled` | 1,628 | 2 MiB, 3,257 MiB |
| escaped functions | 1,568 | 98,519 bytes, 149 MiB |
| empty functions | 1,159 | 65,869 bytes, 74.5 MiB |
| `instance_tree` | 807 | depth 10, 975 bytes, 2.4 MiB |
| `adapters_opaque_alias` | 718 | 64 KiB, 46 MiB |
| `live_values` | 480 | 8 KiB, 5.4 MiB |
| `adapters_latin1_wide` | 314 | 64 KiB, 21 MiB |
| `memories_many_modules` | 149 | 256 KiB, 39 MiB |
| `adapters_utf16_to_utf8` | 132 | 64 KiB, 9.9 MiB |
| `many_locals` | 111 | 64 KiB, 8.6 MiB |
| `import_list`, `nested_globals`, `nested`, `globals` | 43 to 52 | |

A host that sets a size cap for untrusted uploads takes it from the pairs below, not from this line.

### Shapes where size bounds the compile peak poorly

Some components cost far more than their size. The peak of a function with deeply nested blocks grows with the square of the nesting depth, about 6 bytes times depth squared, read from the points below, so a size cap holds it only on the sizes measured, and none is established beyond them. `nested_br_table_one` is one function whose blocks nest to a given depth around a `br_table` (`items.adversarial_shapes`):

| Depth | Bytes | Peak | Native time |
|---:|---:|---:|---:|
| 2,000 | 10,213 | 25.4 MiB | 27 ms |
| 5,000 | 25,216 | 148.1 MiB | 114 ms |
| 10,000 | 50,216 | 580.9 MiB | 372 ms |
| 15,000 | 75,216 | 1,296.8 MiB | 748 ms |
| 20,000 | 103,834 | 2,304.6 MiB | 1.37 s |
| 25,000 | 133,834 | 3,592.8 MiB | 1.96 s |

Across a few functions the same shape peaks near 2.3 GiB and stays there as the component grows: `nested_br_table` at 256 KiB (5 functions) to 2 MiB (23 functions) peaks between 2,339 and 2,343 MiB. A 64 KiB one peaks at 985 MiB.

The compiler accepts all of these: it produces an artifact, and the compiled-unit count (50,000) does not refuse them. Other shapes that the count accepts cost more than their size too, and VALIDATE refuses them only after compiling. A 2,337-byte component declaring 100 tables peaks at 1,746 MiB, because each table costs about 17 MiB for a few bytes of declaration: no practical size cap bounds it. One declaring 100 memories in one module grows linearly, at about 2,900 bytes per byte (182, 715 and 1,420 MiB at 64, 256 and 512 KiB), so a cap computed from that rate does bound it (`vs_1024_mib`). The largest need measured is a 2 MiB `table_filled`: it reached 3,256.8 MiB and was refused its next growth at the 4 GiB limit of a wasm32 memory. That 4 GiB limit is the one bound a host that can neither preempt nor cap memory has. On workerd the 25,000-deep point completed with no limit applied: local workerd has no isolate limit, so only a platform-side limit bounds it there (`workerd.isolate_memory`).

A native compile on the same Wasmtime with restactd's engine configuration (a harness child process, not the compile-child binary) spends the same memory on these shapes: its resident-set growth is within 2% of the figures above at every nesting point that has one, 1.96% at most (`items.adversarial_shapes`, each point's `native.rss_growth_bytes`). restactd's compile memory ceiling, `RESTACT_COMPILE_MAX_MEMORY_MB` (1024 by default, see [Configuration](../configuration.md)), refuses a compile that needs more. Ten measured points peak above 1024 MiB, seven of which the compiler accepts (`vs_1024_mib.compiled_peaks_above_limit`): `nested_br_table` at 256 KiB to 2 MiB, and `nested_br_table_one` at depths 15,000, 20,000 and 25,000.

### The cost of a RUN

Every RUN hashes the artifact outside inner fuel (see [RUN in order](#run-in-order)). The cost, in ms per MiB of artifact (`items.hash_cost`, `items.node-hash`, `workerd.hash_cost.second`; the two-arm method is a wrong expected hash minus a bad header version):

| Artifact | Native | Node | workerd |
|---:|---:|---:|---:|
| 1 MiB | 6.2 | 6.9 | 7.2 |
| 4 MiB | 6.2 | 5.9 | 6.6 |
| 8 MiB | 6.2 | 5.7 | 6.3 |
| 16 MiB | 6.3 | 5.6 | 6.3 |

Inner fuel per second (`inner_fuel_per_second`, `workerd.inner_fuel_per_second`): of the two verbs measured, one that only branches to itself burns the least fuel per second of wall-clock time and a mix of arithmetic, loads and stores the most; loops heavy in calls or host-import calls were not measured.

| Verb | Native | Node | workerd |
|---|---:|---:|---:|
| branch to itself | 2.25e8 | 2.13e8 | 1.92e8 |
| arithmetic, load, store | 6.20e8 | 4.55e8 | 5.51e8 |

The RUN case at a 32 MiB inner memory cap, a 12 MiB input and a 1 MiB component (an echo verb; the artifact is 1.32 MiB) (`d13_case`, `workerd.d13_case`):

| | Native | Node | workerd |
|---|---:|---:|---:|
| Linear-memory peak | 41.1 MiB | 41.1 MiB | 41.1 MiB |
| Time | 29 ms | 37 ms | 61 ms |
| Completes, echoes 12 MiB | yes | yes | yes |

The workerd time includes the HTTP transfer of the 13.3 MiB frame and the 12 MiB answer. Growing the inner memory to its cap in the same case (the worst-case growth pattern) peaks at 101.6 MiB; with no input the echo peaks at 5 MiB.

The workerd isolate figure for this case is an estimate, not a measurement: 41.1 MiB of linear memory, plus the 13.3 MiB frame buffer, plus a 13 MiB baseline for the host's own code in the isolate, is 67.4 MiB (79.4 MiB if the 12 MiB output copy is held too) (`workerd.isolate_memory.d13_estimate_mib`). Local workerd applies no isolate limit, and the process's resident growth around the call (21 to 91 MiB across runs) is garbage-collection noise, not a usable figure. The authoritative figure can only be measured on Cloudflare's platform.

### Size caps and function caps

A `(size cap, function cap)` pair for a memory budget is the largest component size, measured on the grid of sizes above, at which every measured shape the compiler accepts peaks below the budget, with the function count never the binding limit (`budget_pairs`, `workerd.budget_pairs_128_mb_isolate`).

| Budget | Size cap | Worst peak at that size | Function cap |
|---|---:|---:|---|
| workerd 128 MB isolate (122.1 MiB), less a 13 MiB baseline for the restact-js runner: 109 MiB | 16 KiB | 63 MiB | none binds (4,096 to 49,992) |
| Node 512 MiB | 32 KiB | 247 MiB | none binds |
| Node 1024 MiB | 64 KiB | 985 MiB | none binds |
| Node 2048 MiB | 64 KiB | 985 MiB | none binds |

The worst peak behind each pair is the nesting shape, at the size cap. The 13 MiB baseline is the restact-js runner's and leaves out the compiler's own compiled code in the isolate. The pairs are computed over the points VALIDATE accepts, so they leave out the shapes it refuses after compiling, the tables and memories above: over every shape the compiled-unit count accepts, including those refused after compiling, no size cap fits 109, 512 or 1024 MiB (`budget_pairs.count_accepted_points`), and at 2048 MiB the cap is 64 KiB with a worst peak of 1,746 MiB. A host that can neither preempt nor cap memory is therefore not protected by a size cap alone.

## Determinism

Compiling the same component with the same compiler gives the same artifact bytes, whatever the random seed or clock. That is why a re-pin can safely recompile (H10) and why the artifact's sha256 identifies it.

## Version policy

The runner's Wasmtime moves in lockstep with the host's, and a release test fails when they differ. A Wasmtime bump changes both wasm files and so invalidates every cached artifact. A consumer that re-pins recompiles from the uploaded component. The same holds when `wasm-runner.json` changes and the pin is the sha256 of `SHA256SUMS`.
