# The wasm-runner

If your host can’t run Wasmtime natively, use the wasm-runner to execute
uploaded REST:ACT components. A JavaScript host on Node or Cloudflare
workerd, for example, can embed the runner with jco. The reference server
restactd runs Wasm natively and doesn’t load this runner.

The runner consists of two trusted WebAssembly components. The compiler
processes the upload at deployment. The runtime takes the compiled artifact
as data and runs it on each invocation under fuel and memory limits.

The implementation lives in `examples/wasm-runner/`. See
[the architecture note](../architecture/subsystems/wasm-runner.md) for its
design. The frame format and host requirements below describe how to
integrate it into a host.

## What ships

Download the separate `restactd-runners` tarball (see [Install](../start/install.md)).
Both components are in `share/restactd/runners/wasm-runner/`. The server
archives omit this pair.

| File | What it is | When a host loads it |
|---|---|---|
| `wasm_compiler.wasm` | Wasmtime with Cranelift and Pulley. Handles frame mode `0x02` (VALIDATE) only. Its world is `plugin`. | When a verb is deployed. |
| `wasm_runner.wasm` | Wasmtime's runtime and Pulley, no Cranelift. Handles frame modes `0x01` (RUN) and `0x03` (RUN HTTP). Its world is `restactd:wasm-runner/runner`. | On every invocation. |
| `wasm-runner.json` | Build facts: the Wasmtime version, both feature sets, the engine config, the frame versions, the worlds, the limit ceilings (including each build's declared maximum linear memory), the runner codes, and the `validate_trap` mapping of H14: the stderr markers, the capture size, and the code, status and text of each answer. | When pinning, and when computing cache keys. |
| `SHA256SUMS` | The sha256 of the other three files. | When pinning. |

Each build answers `internal` ("unsupported frame mode") to the other's modes. The two wasm file names are fixed: jco names the core modules it generates after them, so a rename breaks every consumer.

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

Send the uploaded component in the script field and leave the input empty.
On success, the compiler returns one buffer called the envelope.

```text
0x02                         envelope version
sha256 of the artifact       32 bytes
import count                 u32 LE
per import                   u16 LE length, then the UTF-8 name
function count               u32 LE
per function                 u16 LE length, then the UTF-8 entry <import name>#<function>
artifact                     the rest of the buffer
```

Each import name is the full name of a top-level import exactly as the component declares it, version included (for example `wasi:random/random@0.2.12`), in declaration order, with no normalisation and no de-duplication. A host with no component parser takes its grants from this list.

The function list has one entry for each function that an imported instance's type declares, in import order and then declaration order. The import name in an entry is the same string as in the import list, as declared. It lets a host with no component parser apply the per-function feature tokens. For example, `get-bytes` and `get-bytes-at` on the object interface need `object-binary`, and `set-bytes` and `set-bytes-at` need `object-binary-write`. The object interface has other separately tokened methods: `path` needs `object-self-path`, `set-at-if` needs `object-cas`, `update-at` and `update-at-if` need `object-update`, `remove` and `remove-at` need `object-remove`, `delete` and `delete-at` need `object-delete`, `remove-bytes` and `remove-bytes-at` need `object-binary-write`, `query` needs `verb-object-query`, and `query-select` needs `verb-object-query-select`. On the compose interface, `invoke-limited` needs `composition-limits`. A bare type import and a type inside an instance carry no function and are left out.

A host finds the interface by matching `<namespace>:<package>/<interface>` with the `@version` stripped, across every entry, and then the function name. It must not match the literal `rest-act:plugin/object@0.1.0`: Wasmtime links any `rest-act:plugin/object@0.1.x` to the host's `0.1.0`, so a component can import the interface under another patch version or build metadata (`@0.1.1`, `@0.1.0+x`), and can import it twice, one name declaring `get` and another declaring `get-bytes`. Both appear in the list as declared.

A component can declare a function it never calls, and it is listed all the same. `wit-component` declares only the functions the core module calls, but a hand-built component may declare more, which only makes a host refuse more.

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

The fuel field is the frame's grant from the host's fuel ledger (see [Sharing fuel across a composition tree](#sharing-fuel-across-a-composition-tree)). It is never more than the verb's own fuel, and for a frame deep in a tree it is often less.

The runner refuses a short header, an unknown version, a reserved byte that is not zero, and a fuel or memory value outside its range. Each refusal answers `internal` with fixed text.

### RUN HTTP (mode 0x03, runtime build)

The frame of an HTTP verb (a verb deployed with `http=true`). The header, the artifact, the limits, the codes and the `invoke` export are exactly those of RUN. The one difference is that the verb is linked to `rest-act:plugin/request` and `rest-act:plugin/response`, which the runtime build forwards to its own imports, so the verb reaches the request and sets its response through the host. The answer is the verb's payload, the response body, and its shape is the same as RUN's. The status, headers and content type reach the host through the forwarded `response` calls, as in the script runners' mode `0x03`.

A pair that knows this mode records it as `frame.mode_http` in `wasm-runner.json`; a pair without it answers `0x03` with `internal` "unsupported frame mode".

The JavaScript runner's option bit `0x80` is not a wasm-runner mode bit: `0x81` and `0x83` answer `internal` "unsupported frame mode", and so does `0x03` sent to the compiler build.

### The two frames share nothing

You can compile on one worker and run on another, or store the result for
days before invoking the verb. The envelope keeps the hash, import list,
function list and artifact together. The run header supplies the settings for
each invocation. VALIDATE and RUN share no isolate, instance, process or cache.

### The runtime build's imports

The runtime build's world, `restactd:wasm-runner/runner`, is defined in `examples/wasm-runner/wit-runner/`. It imports seven of the host interfaces and forwards each call to them, as the caller:

```text
rest-act:plugin/host@0.1.0       rest-act:plugin/object@0.1.0     rest-act:plugin/event@0.1.0
rest-act:plugin/llm@0.1.0        rest-act:plugin/identity@0.1.0   rest-act:plugin/request@0.1.0
rest-act:plugin/response@0.1.0
```

The component model has no optional imports, so a host provides `request` and `response` on every RUN. They are linked into the verb only in mode `0x03`, and a `0x01` RUN never reaches them. A host that serves no HTTP verbs may provide them as stubs that fail.

The runner calls no function of `rest-act:plugin/compose@0.1.0`. In its place it calls one interface of its own, `restactd:wasm-runner/fuel@0.1.0`. The verb still imports and calls the standard `compose`, and the runner answers that call through `fuel`:

```wit
interface fuel {
    record metered {
        reply: result<payload, invocation-error>,
        back: u64,       // the fuel the calling frame resumes with, never more than `lent`
    }
    compose: func(verb: string, input: payload, lent: u64) -> metered;
    compose-limited: func(verb: string, input: payload, limits: call-limits, lent: u64) -> metered;
    settle: func(left: u64);
}
```

`compose` is the verb's `compose.invoke` with the calling frame's remaining fuel, `lent`, handed to the tree. The runner has already set the frame's own store to zero fuel, so the verb is suspended and the fuel is counted once. `reply` is what `compose.invoke` answers, and `back` is the fuel the frame continues with. `compose-limited` is the verb's `compose.invoke-limited`, with the same loan and the same answer. `limits` is the `call-limits` record of `rest-act:plugin/compose` (`fuel` and `wall-ms`), which the runner passes on as the verb gave it and the host applies. `settle` is the last import function call of a RUN: the fuel the frame did not use. Drops of handles the verb left open can follow it. The `reply` sits in a record with `back` so that `back` survives an error reply. A verb cannot import `fuel`, because the import allowlist refuses every interface outside `rest-act:plugin` and the permitted `wasi:` ones, both when it is deployed and again on every RUN.

A host must bind `fuel` to instantiate the runtime build at all, and Wasmtime or jco refuses an instance that lacks it. What the host does with the three functions is [the ledger](#sharing-fuel-across-a-composition-tree).

Its other imports are `rest-act:plugin/types@0.1.0`, `rest-act:plugin/compose@0.1.0` for the `call-limits` type alone (it imports no function from it), and the `wasi:` interfaces at version `0.2.12` that the Rust standard library needs: `io/poll`, `io/error`, `io/streams`, `clocks/monotonic-clock`, `clocks/wall-clock`, `random/random`, `random/insecure`, `random/insecure-seed`, `cli/environment`, `cli/exit` (both `exit` and `exit-with-code`), `cli/stdin`, `cli/stdout`, `cli/stderr`, the `cli/terminal-*` interfaces, `filesystem/types` and `filesystem/preopens`. A host must provide every one of them, and `fuel`, when it instantiates the runtime build: the Rust standard library links them all, though the runner calls only the clock, random and poll interfaces. `wasm_compiler.wasm` imports only `types` and `wasi:` interfaces. The authoritative list for a given build is `wasm-tools component wit <file>`.

The verb inside the runner sees an inert WASI. It has no environment, no arguments and no preopened directories. Standard input is at end-of-file, and standard output and error are discarded under write caps. Clocks are floored to 1 ms. Random bytes are forwarded to the host and capped at 64 KiB per call. Clock waits go to the host's poll. A call to `exit` or `exit-with-code` traps.

## VALIDATE in order

1. A component over 10 MiB is refused `invalid-component`.
2. The runner counts what the component will cost to compile: defined functions, function types and canonical entries (trampolines), at every nesting level, and the component instances the component flattens to, the root counting one. More than 50,000 units, or more than 2048 instances, is refused `invalid-component` with both numbers. So is a component-typed import, or an alias of a component out of an instance. `RESTACT_MAX_COMPONENT_FUNCTIONS` in [Configuration](../configuration.md) gives the full unit rule: canonical entries weigh more than one, component-level work counts once per flattened instance, and imported functions do not count. The runner's unit limit is fixed at restactd's default; a restactd that raised `RESTACT_MAX_COMPONENT_FUNCTIONS` accepts larger components than the runner does. The limits are recorded in `wasm-runner.json` as `max_component_functions` and `max_component_instances`.
3. The runner reads the component's top-level sections and checks every import against restactd's allowlist, before it compiles anything. A refused import answers `disallowed-import`.
4. It compiles the component. A component Wasmtime cannot parse or validate answers `invalid-component`. An out-of-memory error Wasmtime returns from the compile answers `invalid-component` with restactd's memory text, the same text a trapped VALIDATE gets (see [VALIDATE that traps](#validate-that-traps)).
5. It applies the limits restactd's pooling allocator would apply at compile time, which the runner has no pool to enforce. A component over them answers `invalid-component`.
6. It links the component against the verb world the runtime build serves, `plugin-object-compose-event-llm-http-handler`, the world restactd's deploy checks (the runtime build's own world is that one without `compose`, plus `fuel`), so a verb that imports `rest-act:plugin/compose` links. The runtime build's own world, `restactd:wasm-runner/runner`, is the runner's import contract with the host and is not what a verb links against. A member or version the verb world lacks answers `disallowed-import` naming the instance, and the function too when the instance exists but a function is missing or has another type (the text of the codes table). A component that does not implement the verb world answers `invalid-component`. An out-of-memory error from linking answers the memory text.
7. It reads the functions each imported instance's type declares from Wasmtime's component type, and refuses `internal` if that type and the import list name the imports differently. It serializes the artifact, hashes it and returns the envelope. An out-of-memory error from serializing answers the memory text.

VALIDATE does not look at the `http` declaration. A component that imports `rest-act:plugin/request` or `rest-act:plugin/response` is accepted, and its import and function lists carry them. The host applies the declaration rule (H16).

The refusals and their wording are restactd's. A host makes the checks that depend on its own state from the returned import list and function list: an `llm` import with no connector, the `http` declaration (H16), `llm` purity, the grants, and the per-function feature tokens.

A test vector of import names, `examples/wasm-runner/tests/import-policy.json`, is shared by the runner's tests and a restactd unit test. It fails if the runner accepts an import restactd refuses, or if a host interface has no entry.

## RUN in order

1. The runner parses the header, builds its engine and hashes the artifact bytes it was given.
2. If the hash differs from the header's expected hash, it answers `internal` "artifact integrity check failed". It deserializes the artifact only when the hashes match.
3. If Wasmtime refuses the artifact for an incompatible version, feature set or setting, it answers `internal` "artifact incompatible with this runner". Running out of memory while loading answers `internal` "out of memory while loading the artifact".
4. It re-checks the loaded component's imports against the allowlist. A refused import answers `internal` "artifact integrity check failed".
5. In mode `0x01`, if the artifact imports `rest-act:plugin/request` or `rest-act:plugin/response` (matched without the version), it answers `internal` "the artifact imports '<name>', which runs only in an HTTP frame (mode 0x03)". The cause is the host's choice of mode, not a damaged artifact, so the text differs from step 4's. No store exists yet, so there is no settle.
6. It builds a fresh store, sets fuel and the memory cap from the header, and instantiates the verb against the forwarding linker. Mode `0x01` leaves `request` and `response` out of the linker; mode `0x03` links them.
7. It calls `invoke` with the input and classifies the outcome. Each time the verb calls `compose`, the runner lends the store's fuel through `fuel.compose`, or `fuel.compose-limited` for `invoke-limited`, and resumes with the fuel the host gives back, at most what it lent.
8. It reports what is left of the store's fuel with `fuel.settle`, once.

The settle in step 8 happens on every path once the store exists, in mode `0x01` and `0x03` alike: a verb that returned, one that returned an error, one that ran out of fuel (the store then holds 0), one that trapped or hit a limit, and an instantiation that failed after the store was built. Before the store exists (a malformed header, a hash mismatch, an incompatible artifact, or the mode refusal of step 5) nothing ran and there is no settle; the host charges the whole grant.

Every RUN hashes the artifact, next to the deserialize, on the runner's own copy of the bytes. The hash runs outside inner fuel, so it costs wall-clock time that fuel does not count. The host's CPU deadline covers it. There is no cache of a verified result and no flag to skip the hash, so a header can never reach the deserialize unverified.

The store limits mirror restactd's: 1000 component instances and 1000 core instances, 256 memories, 256 tables, 100,000 table elements in total, and a 1 MiB wasm stack.

## Errors

| Code | Raised when |
|---|---|
| `internal` | The frame or a header is malformed, the mode belongs to the other build or is unknown, VALIDATE has input, a `0x01` RUN of an artifact that imports `request` or `response`, the artifact hash does not match, the artifact is incompatible or cannot be loaded, or the engine cannot be set up. VALIDATE also answers it when an import name is so long that its function entry (`<import name>#<function>`) or the name itself exceeds 65,535 bytes, which the envelope's 16-bit length cannot carry, and when the import list and Wasmtime's component type disagree. |
| `invalid-component` | The component is over 10 MiB, is over the compiled-unit count or the 2048-instance cap, is not a valid component, exceeds restactd's pool limits, does not implement the verb world, or needs more memory to compile than the compiler build's 1024 MiB maximum (the message is `compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)`, restactd's own). |
| `disallowed-import` | The component imports an interface restactd refuses, or one the verb world the runtime build serves does not provide. The message is `module imports forbidden interface '<name>'`, where `<name>` is the import as declared, with its `@version`, or `<import> (function '<function>')` when the interface exists but one of its functions is missing or has another type; an import that is not an instance at all (a function or a core module under an interface's name) puts the linker's own error text there. |
| `cpu-budget` | The inner verb ran out of fuel. After a compose, a verb holds only the fuel the host gave back, so its children's use counts against it. |
| `memory-limit` | The inner verb's memory or table growth was refused, or the wasm stack overflowed. A refused growth outranks fuel, so a verb that exceeds its memory and then loops answers `memory-limit`. |
| `trap` | The inner verb trapped for any other reason. |
| `invalid-input` | The inner verb returned `cpu-budget`, `memory-limit`, `trap` or `internal` that no forwarded import handed it in this frame. The message is `the verb raised '<code>', a code only the host may raise: <message>`. |

The runner mints `cpu-budget`, `memory-limit`, `trap` and `internal`. Any other code the verb returns passes through unchanged, for the host's own reserved-code gate. [Errors](errors.md) lists what each code means over HTTP.

### VALIDATE that traps

A compile that outgrows the compiler build's declared maximum cannot return a frame. The build is wasm32 with `panic=abort`, so a failed allocation prints a line on stderr and the instance traps. The runner cannot return a refusal, so the host maps the trap (H14), reading the instance's `wasi:cli/stderr`. Only the compiler's own code writes the markers, because VALIDATE never runs the uploaded component. A compiler panic can interpolate text from the component into its message, so a marker there reads as memory; that is fail-safe, since the component is refused either way, and it matches restactd's own panic hook.

| Outcome of the VALIDATE call | Deploy answer | Recompile of a stored component (H10) |
|---|---|---|
| A frame (envelope or refusal) | as returned | as returned |
| A trap, and the capture holds a marker | `400 invalid-component`, the memory text | `500 internal`, the crash text |
| A trap with no marker, or nothing captured | `500 internal`, the crash text | `500 internal`, the crash text |
| The host's own deadline or a platform kill | the host's own answer | the host's own answer |

The markers are `memory allocation of ` (std's allocation-failure line), `out of memory` (Wasmtime's report of a failed allocation) and `capacity overflow` (one request above 2 GiB). The memory text is `compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)`, restactd's own at its default ceiling, which the compiler's maximum equals; the crash text is `the host could not compile the component`. A host whose lower limit refused the growth first sends the same text; a platform kill is that host's own answer. `wasm-runner.json` carries the markers, the capture size and each answer as `validate_trap`.

## The host contract

A host that runs the wasm-runner follows these rules. MUST and SHOULD carry their usual meaning.

- **H1.** The host MUST keep the uploaded component as the source of truth, and MUST NOT accept an artifact from a client, an import, a backup or a restore. A restore drops the artifact cache.
- **H2.** The host MUST key cached artifacts on the component's sha256 and on a value that fixes both builds: their two sha256s, or the sha256 of the release's `SHA256SUMS`. It records the artifact's sha256 with the verb, written only from the paired compiler's VALIDATE result.
- **H3.** The host MUST pass that recorded hash as the run header's expected hash, never a hash computed from the bytes being loaded. It MAY also verify the hash before sending the frame.
- **H4.** The host MUST use a fresh runner instance for each RUN and a fresh compiler instance for each VALIDATE, never shared across invocations or principals.
- **H5.** The host MUST bind the runner's imports by the verb's recorded grants, run every forwarded call as the caller, and deny a withheld capability at its own boundary, as for an interpreted verb. That includes the verb's compose through `fuel.compose` and `fuel.compose-limited`: both get the same grant and call-graph checks. A host that links `compose-limited` without them lets a verb deployed with `compose=deny` call other verbs. `fuel.settle` carries no authority and is always bound.
- **H6.** The host MUST bound the compiler and runner instances with a CPU deadline where it can preempt them (its own deadline or the platform's CPU limit). Where it cannot, it MUST also cap both instances' memory, through the builds' declared maximums (1024 MiB for the compiler, 2112 MiB for the runner) or a lower platform limit, and SHOULD refuse components above a size cap, for time (H12). A size cap alone does not bound VALIDATE's memory. The host SHOULD set inner fuel below its CPU deadline, using the published calibration. The runner reads no clock during a run, and fuel exhaustion is a trap (`cpu-budget`), so on a host that cannot preempt the fuel cap is the only bound on a run's time. Fuel is charged after a bulk memory or table operation (`memory.copy`, `memory.fill`, `memory.init`, the table bulk operations), and `memory.grow` is charged one fuel per 64 KiB page while it zeroes its new region, so a single such operation runs to completion before a fuel check can stop it. Instantiating a memory is charged no fuel and runs before the first check, and a store's memories together are capped at 512 MiB (`limits.max_inner_memory` in `wasm-runner.json`), so the most a RUN frame runs beyond what its fuel buys is zeroing that cap once, at instantiation or by `memory.grow`, and then one bulk operation. On the release pair (`bulk_ops`, [The cost of a RUN](#the-cost-of-a-run)), zeroing 512 MiB takes 245 ms natively, 283 ms on Node and 238 ms on workerd, and zeroing it then copying it takes 297, 302 and 293 ms. A fill or copy is charged one fuel per byte after it runs, about 5.4e8 for the cap. Those are the quicker of two runs that started at a 1-minute load below 4 (`runs_ms` has each), and a loaded machine runs them slower, so a host that cannot preempt should set its platform CPU limit well above them, and above the time its fuel grant buys at the calibrated rate. Untrusted Wasm verbs belong on a host that can preempt.
- **H7.** The host SHOULD treat `cpu-budget`, `memory-limit`, `trap` and `internal` returned by a wasm-runner frame as attested by the runner, and pass every other code through its own reserved-code gate. `call-limit` is not one the runner attests. It is one of the host's reserved codes, which the host answers from `fuel.compose-limited` to the frame that set the limit. When that frame's verb returns it, the host puts `cpu-budget` or `timeout` in its place, by the limit it last answered to that frame. A `call-limit` from a frame that was never answered one is refused like any other reserved code.
- **H8.** The host MUST derive grants from the VALIDATE import list after its own state checks.
- **H15.** The host MUST refuse with `disallowed-import` a component whose function list names a separately tokened method the host does not implement, matching each entry's interface with its `@version` stripped, across every entry. restactd's own answer is `403 disallowed-import` "module imports forbidden interface '<import> (function '<function>')'", where `<import>` is the entry's import name as declared, with its `@version` (`rest-act:plugin/object@0.1.0`), and `<function>` is the function's name alone, not the full `<import>#<function>` entry. When several entries are refused it names one: the first in function-list order, which is import order and then the order the instance type declares its functions. restactd implements every separately tokened method, so it reaches this text only through its link check, for a component built against a different interface than the one it serves; a function the host defines with another signature is refused the same way.
- **H16.** After its `llm` connector check and before llm purity, H15 and the grants, the host MUST refuse a component whose import list names `rest-act:plugin/request` or `rest-act:plugin/response`, matched as `<namespace>:<package>/<interface>` with the `@version` stripped, naming the first such entry as declared: `403 disallowed-import` "module imports forbidden interface '<name>'" when the host does not advertise `verb-http-handler`, and `400 invalid-input` "the component imports <name> but is deployed without the http parameter (http=true)" when the deploy neither declares `http` nor keeps a stored declaration. It applies the rule at every write that sets a verb's code or its `http` declaration.
- **H17.** The host MUST send mode `0x03` for a verb whose record carries `http`, and `0x01` otherwise, on every entry that runs it (a route, a composition, a hook, a subscription or scheduled delivery, accessor dispatch, the MCP facet). It MUST provide `request` and `response` on every RUN, bound to that RUN's own frame state: the real request at the root and the synthetic view elsewhere, never shared with another instance. It applies the frame outcome rules to the answer as it does to its own HTTP verbs: the sticky setter refusal, the response checks, and the precedence of a trap or limit. With `verb-http-handler` not advertised, a stored HTTP verb answers `501` before it runs. H7 is unchanged: an `invalid-verb-response` in a wasm-runner answer is the verb's own and goes through the reserved-code gate, because the runner never mints it. A host MUST NOT take the script runners' attested-code list for this runner: a verb could then forge a `500` with any detail it likes.
- **H9.** The host MUST pin both components by sha256 from the release, directly or through the sha256 of `SHA256SUMS`, check them at load, and never patch them.
- **H10.** On a re-pin, the host misses the cache and recompiles from the component. A rewrite of the recorded hash that is conditional on the component hash is idempotent, because compiles are deterministic.
- **H11.** The host MUST build the header only from its configuration, the verb record and the tree's fuel ledger (H18). The header's fuel is never more than the verb record's.
- **H12.** The host SHOULD refuse a component above its own size cap before VALIDATE, with the cap set from the published compile times and its own deadline. The size cap does not bound VALIDATE's memory. A host whose memory budget is below the compiler's declared maximum also sets the cap from the published peaks, so that ordinary components are refused at the cap and not stopped by the platform's limit.
- **H13.** The host SHOULD give a verb that requests no memory restactd's default of 32 MiB, so the verb behaves the same on both. The ceiling is the host's choice, up to the header's 512 MiB.
- **H14.** The host SHOULD capture the compiler instance's `wasi:cli/stderr` for each VALIDATE, keeping at least the first 4 KiB and never failing a write. When the instance traps, it answers `invalid-component` with restactd's text at its default ceiling when the capture holds one of the out-of-memory markers that `wasm-runner.json` lists; `internal` with "the host could not compile the component" for any other trap, and for every trap when it captures nothing; and `internal` for either, when it is recompiling a stored component (H10). A deadline or a platform kill of the instance is the host's own outcome, not this rule's. Only the compiler's own code writes a marker, since VALIDATE never runs the component, and either answer refuses it.
- **H18.** The host MUST keep one fuel ledger per composition tree, as described in [the next section](#sharing-fuel-across-a-composition-tree): the pool starts at the root verb's fuel; each frame's grant is the smaller of the pool and the verb's fuel, and a grant of 0 sends no frame (the root's answers `429` `cpu-budget`, and a child's compose answers `cpu-budget` to its parent); `fuel.compose` and `fuel.compose-limited` return to the pool at most the smaller of `lent` and what the frame holds, and give back at most that amount; `fuel.settle` returns at most what the frame holds; and a frame that does not settle stays charged. A host MAY instead run in per-frame mode.
- **H19.** The host MAY advertise `maxComputeUnits` for a verb deployed to it only while it runs H18's ledger and every frame of deployed code that can join the tree draws from that one pool in one unit. A host may charge frames that meter in another unit, such as script steps, to the pool at a fixed, deterministic rate. A tree whose deployed-code frames are not all charged to the pool takes the draft's composition rule 3 exception and advertises no `maxComputeUnits`. A frame whose implementation is part of the host is not deployed code and is governed by H20.
- **H20.** A frame whose implementation is part of the host, such as a native verb of an embedding application, is not deployed code, so the draft's compute and memory limits do not govern it. The host MAY run it outside the pool, taking no grant and lending or settling nothing, and MAY bound it by its wall-clock limit alone. A deployed-code child that such a frame composes still takes H18's grant, `min(pool, the child's fuel)`, so the tree never spends more fuel than its pool. The host SHOULD NOT advertise `maxComputeUnits` or `maxMemoryBytes` for such a verb, since it enforces neither on it.

## Sharing fuel across a composition tree

The host tracks the shared fuel budget alongside the call stack and deadline.
Each RUN uses a fresh instance, so a parent and child have separate memories
and may even run in different workers. Each runner meters only its own frame
and reports usage through `fuel`.

The ledger holds a pool, `pool`, and for each frame F the fuel it holds, `held(F)`. A frame holds fuel from its grant until it lends it or settles. The tree runs one frame at a time, because a caller makes no progress while its callee runs. A host follows these steps:

1. **Tree start.** `pool` is the root verb's fuel, B.
2. **Frame start**, for the root or a child. The grant is `min(pool, the verb's fuel)`. If it is 0, the host sends no frame: the root's call answers `429` `cpu-budget`, and a child's compose answers `cpu-budget` to its parent. Otherwise `pool` drops by the grant, `held(F)` is the grant, and the header's fuel is the grant.
3. **`fuel.compose(verb, input, lent)` or `fuel.compose-limited(verb, input, limits, lent)` from frame F.** Each is the verb's compose, so each gets compose's checks (the grant, the call graph, depth, fan-out, the function-to-action rule and the deadline).
   1. Let `l = min(lent, held(F))`. Add `l` to `pool` and set `held(F)` to 0.
   2. Run the checks. If one refuses, skip the child and reply with the refusal.
   3. Run the child as a frame, from step 2 through its own settle.
   4. Let `back = min(pool, l)`. Subtract it from `pool`, set `held(F)` to it, and return `{reply, back}`.

   A limited call has steps of its own, for a host that advertises `composition-limits`. `limits` must give `fuel`, `wall-ms` or both, and neither as 0. That is one of step 3.2's checks: it comes after the grant, the deadline and the call graph, and before fan-out. A call that fails it answers `invalid-input` and runs nothing, and step 3.4 still returns the loan. The limits only tighten: the child and everything it calls also stay within their own limits and what is left of the tree's.

   - **Fuel.** With `limits.fuel`, after step 3.2 move at most that much from `pool` into a pool for this call. Until the call ends, read `pool` in steps 2 to 4 as the call's pool, for the child and every frame below it. Grants, loans, `back` and settles all use it. When the call ends, return what is left to the pool it came from, then do step 3.4 there. A limited call below takes its fuel from the call's pool in the same way.
   - **Time.** With `limits.wall-ms`, the call gets a deadline of its own, never later than the caller's. Its clock starts when the child is ready to run, so loading and compiling are not counted. Every wait, store call and provider call below is bounded by it. A host call that has begun may finish. A child that returns a result or an error of its own after the deadline has met it; a `trap`, `memory-limit` or `cpu-budget` keeps its code. A lifecycle hook that a write below fires runs within the deadline, on its registrant's fuel.
   - **A stopped child.** A child that the host stops at the deadline does not settle, so its whole grant stays charged (step 5). With `wall-ms` alone that grant can be all the fuel the caller lent, and the caller then ends in `cpu-budget` instead of going on. With `fuel` as well, the caller loses at most that amount.
   - **A host that cannot preempt** (H6) sees the deadline only at its own imports and when the child returns. Between those only fuel bounds the child, so a call with `wall-ms` alone can run for as long as its grant lasts.
   - **Reply.** Answer `call-limit`, with a message naming the limit, when the call's own fuel pool or deadline ended it and none around it did.
     - For fuel, all of these hold: the child ended in `cpu-budget`, the call's pool is empty, and the call got all of `limits.fuel`.
     - For time, all of these hold: the child ended in `timeout`, the call's deadline has passed, and it is earlier than every deadline around it.

     Otherwise the answer stays `cpu-budget` or `timeout`, as when the child used up its own verb's fuel, or `pool` held less than `limits.fuel`.

4. **`fuel.settle(left)` from frame F.** Add `min(left, held(F))` to `pool` and set `held(F)` to 0.
5. **A frame that ends without settling** (the runner trapped outside the verb, the worker was killed, the deadline passed) keeps its fuel charged.
6. **Tree end.** The tree consumed `B - pool`. A root that ends in `cpu-budget` answers `429`.

Here `consumed` is the fuel Wasmtime charged to frames; a frame that never settles keeps what it held, which step 6 counts as spent. `pool`, the pools of the limited calls that are running, the sum of `held` and `consumed` add up to B at every step, so the tree never consumes more than B, and no frame runs on more than its grant. The child's cap is `min(pool, its verb's fuel)`, and `pool` includes what its parent just lent, so a subtree draws on whatever is left of the tree's budget, or, below a limited call, of that call's pool. This is the same accounting restactd applies to its own Wasm verbs.

For example, with B = 1000 and 1000 as both verbs' fuel:

| Step | pool | held(root) | held(child) |
|---|---|---|---|
| Root grant of 1000 | 0 | 1000 | |
| Root burns 300, composes, lends 700 | 700 | 0 | |
| Child grant is `min(700, 1000)` = 700 | 0 | 0 | 700 |
| Child burns 200 and settles 500 | 500 | 0 | 0 |
| `back` is `min(500, 700)` = 500 | 0 | 500 | |
| Root burns 100 and settles 400 | 400 | 0 | |

The root spent 300 before calling the child. Of the 700 it lent, the child
spent 200 and returned 500. The root spent another 100, leaving 400. The
whole tree consumed 600.

Now suppose the root starts with 1.5K and needs K before and after calling
a child that also needs K. The child can receive only 0.5K. Whichever frame
exhausts the pool returns `cpu-budget`, and the call returns `429`.

If a verb passes a child's `cpu-budget` up as its own reply, the runner notes it as handed by a forwarded import, so it is not rewritten to `invalid-input` (see [Errors](#errors)).

### Per-frame mode

A host may answer `fuel.compose` by giving the child its verb's own fuel, returning `back` equal to `lent`, and ignoring `settle`. It answers `fuel.compose-limited` the same way, with the call held to its deadline. `limits.fuel` covers the child and every frame below it, so the host runs those frames on a ledger of their own, by steps 2 to 5 with `limits.fuel` as the pool. The calling frame still gets `back` equal to `lent`. Every other frame runs on a fresh budget and a tree can spend more than its root's fuel. Such a host relies on the draft's per-invocation exception to composition rule 3, which still needs the frames to run one at a time and a running frame to stop when the tree's deadline passes (H6). It MUST NOT advertise `maxComputeUnits` (H19).

### Trees with frames in another unit

A host whose trees also contain frames metered in something other than Wasmtime fuel, such as interrupt ticks for a script verb, has no single unit for the pool. H19 lets it advertise `maxComputeUnits` only if it charges those frames to the pool at a fixed, deterministic rate. Otherwise it advertises none for a tree such a frame can join. How it meters those frames is its own decision. A frame the host itself implements is not in another unit: it is outside the pool, as the next section says.

### Frames the host implements

A host may run verbs whose implementation is part of the host (H20). restactd does, as native verbs, and a native frame meets the ledger this way:

- It takes no grant. It holds no fuel, so the pool is whole while it runs. When it is the root, the pool starts at the verb's own fuel setting, and a guest child it composes may draw all of it.
- It lends and settles nothing. Its compose goes to the same child entry a Wasm frame's does, but skips the lend and reclaim that exist to move fuel the frame holds.
- It starts no frame when the pool is 0: a native that finds a drained pool is refused with `cpu-budget`, and a child it composes at that point answers `cpu-budget` to it.
- A guest child it composes is granted `min(pool, the child's fuel)` and returns what it did not burn, as under any other parent. With a native frame at any depth, `pool` is still the root's fuel minus what the Wasm frames burned, so the tree never consumes more than the root's fuel.
- No memory limit applies to it. The limit is the linear-memory limiter of a Wasm instance, and a native frame has no instance. Its wall-clock limit is its bound.

So the `maxComputeUnits` a deployed verb advertises stays true when a native frame joins its tree: the figure bounds the fuel the sandbox charges to the tree, and a native frame is charged none. It says nothing about the CPU the host's own code uses, which only the wall-clock limit bounds, and for that reason a native verb's own descriptor carries `maxDurationSeconds` and neither `maxComputeUnits` nor `maxMemoryBytes`.

## What Tier 2 means

The inner engine is Pulley, Wasmtime's portable interpreter. Wasmtime classes Pulley as a Tier-2 feature and issues security advisories only for Tier-1 bugs, so a bug in Cranelift's Pulley backend or in the interpreter gets no advisory. The runner accepts that, because the draft requires a server to execute the WebAssembly form of a verb, and waiting for Pulley to reach Tier 1 has no date. Each Wasmtime bump brings Pulley's fixes with it.

Treat the outer component as the security boundary. H4 to H6 require a fresh
instance, a CPU deadline and a memory bound. If a bug in Pulley or Cranelift
lets a verb escape the inner sandbox, it can control one runner instance,
consume CPU up to the outer limit and forge runner codes.

Run untrusted Wasm only on a host that can preempt an instance. An in-process
driver such as Deno, Bun or Node without a worker pool can’t stop a verb that
has escaped the inner sandbox.

## Memory

During a RUN, the runner's linear memory holds, at once:

- the frame (header, artifact and input), copied in by the canonical ABI. It lives for the whole RUN, because the input is passed on from it;
- Wasmtime's own copy of the artifact. Deserializing copies the slice into a buffer Wasmtime owns, rounded up to the 64 KiB page, and keeps it for the component's life;
- the inner linear memory, up to the header's cap. The input is copied into it when `invoke` is called, so that copy counts against the cap;
- the Pulley stack, and the engine, store and instance;
- the result, copied out of inner memory, and then out again to the host.

Linear memory never shrinks, so an instance's peak is the sum of what was live at once. A host that builds the frame in place holds the artifact three times (its frame, the runner's copy and Wasmtime's copy) and the input twice outside the inner memory.

The runtime build declares a maximum linear memory of 2112 MiB. Inner memory doubles its capacity and copies on growth, so the last doubling holds the old and the new capacity, and every earlier one, at once. That is under four times the header's cap: 2048 MiB at the 512 MiB maximum, and in the worst case, growth by `memory.size + 1` from one page, 2,046.9 MiB, plus the runner's own 64 MiB. The factor of four applies at every cap. At a 32 MiB cap, a verb that restactd serves can need more than 128 MiB of the runner's linear memory before a JavaScript heap is counted.

A JavaScript host cannot cap an instance's memory from outside, so the declared maximum and the platform's own limit are what bound an escaped verb. The compiler build declares a maximum linear memory of 1024 MiB, restactd's default compile ceiling. For ordinary code its peak grows with the component's size; deeply nested blocks grow with the square of their depth, and a component of a few kilobytes that declares many tables would need gigabytes, so no size cap bounds the compile's memory and the maximum does. A compile that reaches it fails an allocation and the instance traps, which the host maps as H14 says (see [Calibration](#calibration)).

The default for a verb that requests no memory is 32 MiB (H13). The ceiling a host allows is its choice, up to 512 MiB.

## Calibration

Every figure below was measured on the pair named under [What was measured](#what-was-measured). Mode `0x03` adds no cost dimension: VALIDATE's compile cost does not depend on the `request` and `response` interfaces, and a `0x03` RUN adds only those two interfaces to link and a host crossing per setter call.

H6 and H12 depend on measured figures. They are in `examples/wasm-runner/calibration/results.json`, rendered here by `examples/wasm-runner/calibration/render.mjs`: every table, figure and list between the marker comments below is generated, and a hand edit there is overwritten. The key each figure comes from is in brackets.

### What was measured

<!-- calibration:begin builds -->
The release build of the pair (`pair_sha256`), the one a host pins:

```text
ed69f26116c06acf04ce287002c1d635568f0ad7dd12b42ffa9837fbe0c4ee22  wasm_compiler.wasm
54a1bd4b8da23c85c2d16a98360d240bd9500c6e0954f90334c1d59e7956fd68  wasm_runner.wasm
```

Every figure was measured on that pair.
<!-- calibration:end builds -->

Seven anchor points were re-measured on the local and the release pair (`anchors`) and compared with the full run. On the release pair all seven peaks agree to the 64 KiB page, and on the local pair six do: code-heavy 10 MiB's is one page lower. Every time on both pairs is within the rule below. They bridge builds at those seven points, not elsewhere.

<!-- calibration:begin versions -->
|  | Version |
|---|---|
| Wasmtime (native) | 52.0.1 |
| Node | v22.23.4 (V8 12.4) |
| jco, preview2-shim | 1.41.0, 0.31.0 |
| workerd | 1.20261108.1, compatibility date 2026-11-01 |
| CPU | AMD Ryzen 7 5800X, 8 cores |
<!-- calibration:end versions -->

[`versions`, `workerd.meta`]

A peak is the largest linear memory the instance asked for, in MiB of 1,048,576 bytes. Linear memory never shrinks, so that is the instance's peak. Times are wall-clock.

Each figure is the lower of two runs that agree: within 10%, or within 10 ms when both are under 100 ms. A point that missed that was run a third time and the lower of the closest two kept (`reruns`). A workerd run counts only if it started below a 1-minute load of 4, and `published` records which runs fed each figure. Where only one run counts, the figure is a single run.

<!-- calibration:begin agreement -->
- Peaks agree to the 64 KiB page across runs.
- On workerd the peak equals the native figure at 66 of 66 points both ran (`workerd.validate_vs_native_pages`).
- On Node it runs from 6.8 MiB lower (code-heavy 4 MiB) to 1 MiB higher (py_runner: 150.1 MiB against 149.1 MiB) than native; the cause is not established.
- Unresolved after the third run: `nested_br_table 32 KiB`, `adversarial_shapes/47/native/time_ms` (153 ms, 179 ms, 136 ms).
- Unresolved after the third run: `nested_br_table 256 KiB`, `adversarial_shapes/49/native/time_ms` (1.46 s, 1.91 s, 1.68 s).
<!-- calibration:end agreement -->

### Compiling ordinary code

VALIDATE on the compiler build, against component size. The code-heavy components are generated, and the two runners are real components. [`published.validate_code_heavy`, `items.node-validate`, `workerd.validate`]

<!-- calibration:begin validate -->
| Component | Bytes | Functions | Peak | Native | Node | workerd |
|---|---:|---:|---:|---:|---:|---:|
| code-heavy 64 KiB | 65,037 | 87 | 2.9 MiB | 125 ms | 188 ms | 178 ms |
| code-heavy 256 KiB | 261,512 | 345 | 6.6 MiB | 499 ms | 662 ms | 621 ms |
| code-heavy 512 KiB | 522,898 | 690 | 11.3 MiB | 996 ms | 1.26 s | 1.21 s |
| code-heavy 1 MiB | 1,048,750 | 1,378 | 20.7 MiB | 1.99 s | 2.49 s | 2.37 s |
| code-heavy 2 MiB | 2,098,637 | 2,755 | 39.1 MiB | 4.03 s | 5.18 s | 4.73 s |
| code-heavy 4 MiB | 4,203,401 | 5,510 | 76.8 MiB | 8.07 s | 9.92 s | 9.50 s |
| code-heavy 8 MiB | 8,407,321 | 11,018 | 137.6 MiB | 16.1 s | 20.7 s | 19.3 s |
| code-heavy 10 MiB | 10,412,966 | 13,638 | 161.9 MiB | 19.9 s | 26.3 s | 24.3 s |
| js_runner | 1,466,867 | 3,338 | 48.5 MiB | 3.67 s | 5.11 s | 4.84 s |
| py_runner | 5,918,262 | 7,768 | 149.1 MiB | 11.2 s | 14.1 s | 13.6 s |
<!-- calibration:end validate -->

<!-- calibration:begin tenmib -->
The 10 MiB point (`ten_mib_point`) is close to the 10 MiB limit: its artifact is 17.7 MB, 13,638 functions.
<!-- calibration:end tenmib -->

Components made of many small functions, where the function count rather than the byte count drives the cost (`items.per_function`):

<!-- calibration:begin perfunction -->
| Component | Bytes | Functions | Peak | Native | Outcome |
|---|---:|---:|---:|---:|---|
| 49,992 empty functions | 200,301 | 49,994 | 215.9 MiB | 5.50 s | accepted |
| 49,993 empty functions | 200,305 | 49,995 |  |  | refused before compiling, over 50,000 units |
| 32,753 empty escaped functions | 213,102 | 32,755 | 290.3 MiB | 7.29 s | accepted |
| 49,992 empty escaped functions | 333,775 | 49,994 | 432 MiB | 10.9 s | refused after compiling, instance state over 1 MiB |
<!-- calibration:end perfunction -->

The fitted lines, over the ordinary-code points above and the function-dense points (`fits`):

<!-- calibration:begin fit -->
```text
peak = a + b x bytes + f x functions
a = 1.69 MiB                 (the trivial verb; 1,769,472 bytes)
b = 33.5 bytes per byte      (fits.peak_bytes.b_bound_bytes_per_byte; 20.2 over the code-heavy points alone)
f = 4.4 KiB per function     (plain), 9.0 KiB (escaped); fits.peak_bytes.f_bytes_per_function

time = c + d x size
c = 1.8 ms
d = 0.0025 ms per byte       (fits.time_ms.d_bound_ms_per_byte; 0.0019 over the code-heavy points alone), 0.11 ms per plain function, 0.22 ms per escaped function
```
<!-- calibration:end fit -->

For ordinary code `b` already includes the functions that come with the bytes, so use one of `b` and `f` for a component, not both. `b` and `d` are the largest of (value minus `a` or `c`) divided by bytes over the ordinary-code points above, so the line lies at or above each of them. It bounds those points, the code-heavy ones and the two runners, and nothing else.

<!-- calibration:begin pastbound -->
These shape families go past the line. The worst rate of each, as (peak minus `a`) divided by bytes (`past_bound`):

| Shape | Bytes per byte | At |
|---|---:|---|
| `tables_hostile` | at least 458,696 | tables_hostile x100, 2,337 bytes, at least 1,024 MiB (restactd's compile child: 1,407.2 MiB) |
| `nested_br_table` | 15,741 | nested_br_table 64 KiB, 65,511 bytes, 985.1 MiB |
| `nested_br_table_one` | at least 14,252 | nested_br_table_one depth 15000, 75,216 bytes, at least 1,024 MiB (restactd's compile child: 1,299.3 MiB) |
| `data_segments` | 3,902 | 30k data segments x1, 180,331 bytes, 672.8 MiB |
| `memories_one_module` | 2,911 | memories_one_module 64 KiB, 64,938 bytes, 181.9 MiB |
| `empty_funcs_escaped` | 1,579 | empty_funcs_escaped x16384, 98,519 bytes, 150 MiB |
| `escaped_funcs` | 1,420 | escaped functions x1, largest accepted, 213,094 bytes, 290.3 MiB |
| `empty_funcs` | 1,169 | empty_funcs x36000, 144,333 bytes, 162.6 MiB |
| `instance_tree` | 941 | instance_tree depth 10, 975 bytes, 2.6 MiB |
| `adapters_opaque_alias` | 726 | adapters_opaque_alias 64 KiB, 65,127 bytes, 46.8 MiB |
| `table_filled` | at least 511 | table_filled 2 MiB, 2,097,160 bytes, at least 1,024 MiB (restactd's compile child: >8 GiB (capped)) |
| `live_values` | 480 | live_values 8 KiB, 8,189 bytes, 5.4 MiB |
| `adapters_latin1_wide` | 310 | adapters_latin1_wide 64 KiB, 65,304 bytes, 21 MiB |
| `memories_many_modules` | 160 | memories_many_modules 64 KiB, 65,420 bytes, 11.7 MiB |
| `adapters_utf16_to_utf8` | 133 | adapters_utf16_to_utf8 64 KiB, 65,133 bytes, 9.9 MiB |
| `many_locals` | 111 | many_locals 64 KiB, 65,535 bytes, 8.6 MiB |
| `import_list` | 53 | import_list 64 KiB, 65,090 bytes, 5 MiB |
| `nested_globals` | 52 | nested_globals 512 KiB, 524,287 bytes, 27.7 MiB |
| `nested` | 50 | nested 6000 globals x11, one over, 30,406 bytes, 3.1 MiB |
| `globals` | 43 | globals x0, largest accepted, 327,945 bytes, 15 MiB |
<!-- calibration:end pastbound -->

A host that sets a size cap for untrusted uploads takes it from the pairs below, not from this line.

### Shapes where size bounds the compile peak poorly

Some components cost far more than their size. `nested_br_table_one` is one function whose blocks nest to a given depth around a `br_table` (`items.adversarial_shapes`):

<!-- calibration:begin nesting -->
| Depth | Bytes | Peak | Native time |
|---:|---:|---:|---:|
| 2,000 | 10,213 | 25.4 MiB | 38 ms |
| 5,000 | 25,216 | 148.3 MiB | 132 ms |
| 10,000 | 50,216 | 581.2 MiB | 407 ms |
| 15,000 | 75,216 | refused at the maximum, above 1,024 MiB (restactd's compile child: 1,299.3 MiB) | 609 ms |
| 20,000 | 103,834 | refused at the maximum, above 1,024 MiB (restactd's compile child: 2,303.4 MiB) | 524 ms |
| 25,000 | 133,834 | refused at the maximum, above 1,024 MiB (restactd's compile child: 3,593.1 MiB) | 515 ms |
<!-- calibration:end nesting -->

<!-- calibration:begin nestingfacts -->
- The peak grows with the square of the nesting depth, about 6.03 bytes times depth squared at the deepest point, as restactd's compile child measured it (the compiler was stopped at its maximum there); a size cap holds it only on the sizes measured.
- `nested_br_table` (a few functions): 4 KiB 5.4 MiB, 8 KiB 16.9 MiB, 16 KiB 63.1 MiB, 32 KiB 247.6 MiB, 64 KiB 985.1 MiB, 256 KiB refused at the maximum, 512 KiB refused at the maximum, 1 MiB refused at the maximum, 2 MiB refused at the maximum.
- A native compile child on the same Wasmtime with restactd's engine configuration (not the compile-child binary) stays within 1.79% of those peaks at the 4 nesting points the compiler completed that have a native figure; `nested_br_table 4 KiB`, `nested_br_table 8 KiB`, `nested_br_table 16 KiB`, `nested_br_table_one depth 2000` have none. The 7 points the compiler refused at its maximum have a native figure but no compiler peak to compare it with: `nested_br_table 256 KiB`, `nested_br_table 512 KiB`, `nested_br_table 1 MiB`, `nested_br_table 2 MiB`, `nested_br_table_one depth 15000`, `nested_br_table_one depth 20000`, `nested_br_table_one depth 25000`.
- Peaks above 1024 MiB, the default of restactd's compile memory ceiling: 10, of which the compiler accepts none and refuses after compiling none and refuses at its declared maximum 10 (`nested_br_table 256 KiB` (restactd's compile child: 2,348.6 MiB), `nested_br_table 512 KiB` (restactd's compile child: 2,349.6 MiB), `nested_br_table 1 MiB` (restactd's compile child: 2,349.3 MiB), `nested_br_table 2 MiB` (restactd's compile child: 2,351.4 MiB), `memories_one_module 512 KiB` (restactd's compile child: 29.8 MiB), `table_filled 2 MiB` (restactd's compile child: >8 GiB (capped)), `tables_hostile x100` (restactd's compile child: 1,407.2 MiB), `nested_br_table_one depth 15000` (restactd's compile child: 1,299.3 MiB), `nested_br_table_one depth 20000` (restactd's compile child: 2,303.4 MiB), `nested_br_table_one depth 25000` (restactd's compile child: 3,593.1 MiB)).
- The largest need measured is `table_filled 2 MiB`: it needed more than 8 GiB on restactd's compile child (killed at its cap), and the compiler refused it at its declared maximum.
<!-- calibration:end nestingfacts -->

The compiled-unit count does not refuse the nesting shapes, and the compiler produces an artifact for each whose peak is under its 1024 MiB maximum; one above it is refused (H14). Other shapes that the count accepts cost more than their size too, and VALIDATE refuses them only after compiling. A component declaring many tables costs a large fixed amount per table for a few bytes of declaration, so no practical size cap bounds it. One declaring many memories in one module grows linearly with its size, so a cap computed from that rate does bound it (`past_bound`). The compiler build's declared 1024 MiB maximum bounds the memory of a host that can neither preempt nor cap memory; a compile that reaches it is refused (H14), so a point whose peak is above 1024 MiB in the tables above is refused at the maximum on the shipped pair. On workerd the declared maximum bounds it as on native Wasmtime, and the isolate's own limit (`workerd.isolate_memory`) can stop it first. restactd's compile memory ceiling, `RESTACT_COMPILE_MAX_MEMORY_MB` (see [Configuration](../configuration.md)), refuses a compile that needs more, in the same words.

### The cost of a RUN

Every RUN hashes the artifact outside inner fuel (see [RUN in order](#run-in-order)). The cost, in ms per MiB of artifact (`published.hash_ms_per_mib`; the two-arm method is a wrong expected hash minus a bad header version):

<!-- calibration:begin hash -->
| Artifact | Native | Node | workerd |
|---:|---:|---:|---:|
| 1 MiB | 3.0 | 3.8 | 3.3 |
| 4 MiB | 3.0 | 3.6 | 3.3 |
| 8 MiB | 2.9 | 3.4 | 3.4 |
| 16 MiB | 3.0 | 3.3 | 3.3 |
<!-- calibration:end hash -->

Inner fuel per second (`published.fuel_per_second`): of the two verbs measured, one that only branches to itself burns the least fuel per second of wall-clock time and a mix of arithmetic, loads and stores the most; loops heavy in calls or host-import calls were not measured.

<!-- calibration:begin fuel -->
| Verb | Native | Node | workerd |
|---|---:|---:|---:|
| branch to itself | 2.18e8 | 2.34e8 | 1.89e8 |
| arithmetic, load, store | 6.80e8 | 4.83e8 | 5.42e8 |
<!-- calibration:end fuel -->

Wasmtime charges fuel for a bulk memory operation after it runs, so no fuel check interrupts one operation (H6). A host that cannot preempt has to allow for that stretch, and `bulk_ops` times it at the inner memory cap. Each row is one RUN frame: the quickest of five samples in a run, then the median of the runs (the lower of the two for two runs). `bulk_ops.<leg>.<item>.run_ids` and `runs_ms` name the runs and their times. The fill, the copy and the instantiation frames each instantiate the 512 MiB memory they start with, which the instantiation row shows alone. The grow frame starts at one page and zeroes the cap in the grow. The most a frame runs beyond its fuel is therefore the copy row: zeroing the cap, then one operation.

<!-- calibration:begin bulk -->
| Operation | Native | Node | workerd |
|---|---:|---:|---:|
| memory.fill, 512 MiB | 295 ms | 321 ms | 290 ms |
| memory.copy, 512 MiB less 64 KiB, overlapping | 308 ms | 317 ms | 293 ms |
| memory.grow, 1 page to 512 MiB in one operation | 258 ms | 265 ms | 251 ms |
| instantiating a 512 MiB memory | 270 ms | 261 ms | 257 ms |
<!-- calibration:end bulk -->

<!-- calibration:begin bulkfuel -->
Fuel charged to each whole frame, after it ran (`bulk_ops.<leg>.<item>.fuel_charged`, the same on native and Node; workerd reports none): memory.fill 536,869,905, memory.copy 536,805,393, memory.grow 8,209. Every frame includes the fixture's own 13 fuel, which the instantiation frame shows alone: instantiating a memory is charged nothing.
<!-- calibration:end bulkfuel -->

The RUN case at a 32 MiB inner memory cap, a 12 MiB input and a 1 MiB component, an echo verb (`d13_case`, `workerd.d13_case`):

<!-- calibration:begin d13 -->
|  | Native | Node | workerd |
|---|---:|---:|---:|
| Linear-memory peak | 41.1 MiB | 41.1 MiB | 41.1 MiB |
| Time | 33 ms | 46 ms | 76 ms |
| Completes, echoes 12 MiB | yes | yes | yes |
<!-- calibration:end d13 -->

<!-- calibration:begin d13facts -->
The workerd time includes the HTTP transfer of the 13.3 MiB frame and the 12 MiB answer. Growing the inner memory to its cap in the same case (the worst-case growth pattern) peaks at 101.6 MiB; with no input the echo peaks at 5 MiB.

The workerd isolate figure for this case is an estimate, not a measurement: 41.1 MiB of linear memory, plus the 13.3 MiB frame buffer, plus a 13 MiB baseline for the host's own code in the isolate, is 67.4 MiB (79.4 MiB if the 12 MiB output copy is held too) (`workerd.isolate_memory.d13_estimate_mib`). Local workerd applies no isolate limit, and the process's resident growth around the call (0 to 79 MiB across runs) is garbage-collection noise, not a usable figure. The authoritative figure can only be measured on Cloudflare's platform.
<!-- calibration:end d13facts -->

### Size caps and function caps

A `(size cap, function cap)` pair for a memory budget is the largest component size, measured on the grid of sizes in the tables above, at which every measured shape the compiler accepts peaks below the budget, with the function count never the binding limit (`budget_pairs`, `workerd.budget_pairs_128_mb_isolate`). The workerd budget is the 128 MB isolate less the restact-js runner's baseline, which leaves out the compiler's own compiled code in the isolate.

<!-- calibration:begin budget -->
| Budget | Size cap | Worst peak at that size | Function cap |
|---|---:|---:|---|
| workerd 128 MB isolate (122.1 MiB) less the restact-js runner's 13 MiB baseline; the compiler's own code is not counted (109.1 MiB) | 16 KiB | 63.1 MiB | none binds (4,096 to 49,992) |
| Node 512 MiB | 32 KiB | 247.6 MiB | none binds (4,096 to 49,992) |
| Node 1024 MiB, the default compile memory ceiling | 10 MiB | 985.1 MiB | none binds (4,096 to 49,992) |
| Node 2048 MiB | 10 MiB | 985.1 MiB | none binds (4,096 to 49,992) |
<!-- calibration:end budget -->

The worst peak behind each pair is the nesting shape, at the size cap. The pairs are computed over the points VALIDATE accepts, so they leave out the shapes it refuses after compiling. A budget of 1024 MiB or more is a memory the compiler's declared maximum already bounds, so a pair there is a size cap for time only.

<!-- calibration:begin budgetfacts -->
Over every shape the compiled-unit count accepts, including those VALIDATE refuses after compiling, the largest size cap by budget is (`budget_pairs.count_accepted_points`): 109.1 MiB: no size cap fits; 512 MiB: no size cap fits; 1,024 MiB: no size cap fits; 2,048 MiB: 10 MiB, worst peak at least 1,024 MiB. A host that can neither preempt nor cap memory is therefore not protected by a size cap alone.
<!-- calibration:end budgetfacts -->

## Determinism

Compiling the same component with the same compiler gives the same artifact bytes, whatever the random seed or clock. That is why a re-pin can safely recompile (H10) and why the artifact's sha256 identifies it.

## Version policy

A release test checks that the runner and the host use the same Wasmtime
version. A Wasmtime upgrade changes both wasm files, invalidating every
cached artifact. After updating the pin, recompile from the original uploaded
components. Changes to `wasm-runner.json` also invalidate the cache when you
pin the SHA-256 of `SHA256SUMS`.

If the runtime imports change, the pair’s hashes change too. Bind the new
imports before updating the pin.
