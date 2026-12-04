---
slug: restact-execution-engine
name: 'Execution engine: one wasip2 component path for every verb'
sources:
  - path: host/src/wasm_exec.rs
  - path: host/src/wasm_exec/executor_impl.rs
  - path: host/src/wasm_exec/deploy.rs
  - path: host/src/wasm_exec/lifecycle.rs
  - path: host/src/wasm_exec/component_count.rs
  - path: host/src/wasm_exec/manage.rs
  - path: host/src/wasm_exec/frame.rs
  - path: host/src/wasm_exec/types.rs
  - path: host/src/wasm_exec/clocks.rs
  - path: host/src/wasm_exec/native.rs
  - path: host/src/wasm_exec/component_charge.rs
  - path: host/src/wasm_exec/pre_cache.rs
  - path: host/src/registry.rs
  - path: wit/world.wit
  - path: wit/types.wit
  - path: wit/host.wit
  - path: wit/compose.wit
  - path: wit/object.wit
  - path: wit/identity.wit
  - path: wit/event.wit
  - path: wit/llm.wit
  - path: wit/http.wit
  - path: spec/decisions/0002-rust-wasmtime-reference-impl.md
  - path: spec/decisions/0024-js-scripting-embed-interpret.md
  - path: spec/decisions/0052-native-verbs-and-embedding-api.md
  - path: host/src/identity.rs
---

# Execution engine: one wasip2 component path for every verb

Every uploaded verb is a **wasip2 component**. `host/src/wasm_exec.rs` binds ONE superset WIT world
with `wasmtime::component::bindgen!` (`plugin-object-compose-event-llm-http-handler`, `path: "wit"`, the packaged copy at `host/wit/`); Wasmtime
only links the imports a component actually declares, so deny-by-default falls out of the linker
for free. The WIT contract lives in `wit/` (`make check-host-wit` keeps `host/wit/` identical to it) and holds the `rest-act:plugin@0.1.0` package, which is not frozen until outside adoption (changes need a
maintainer's approval; ADR-0116): `wit/world.wit` the two worlds, `wit/types.wit`, `wit/host.wit` and `wit/compose.wit` their interfaces, and each
later capability additively in its own file (`wit/object.wit`, `wit/identity.wit`, `wit/event.wit`, `wit/llm.wit`, `wit/http.wit`).

The engine's entry points are `invoke_core` (the single route-resolution step, `resolve_route_def`,
which answers `verb-not-deployed` when no verb is deployed at the route, then `invoke_core_resolved`,
then a per-frame rewrite: an error from a verb that ran is never `verb-not-deployed`, it is answered
`not-found`, and a host-reserved code a verb may not raise survives only if the host minted it in this tree, else it is `invalid-input` naming the code; ADR-0147), `invoke_core_resolved` (execute-policy check against the real caller, the required-features refusal (`501 unsupported-feature` for a verb requiring a token the server does not advertise, from the set the host gives the executor), the `runs_as=owner`
switch AFTER those checks, limits, then dispatch — component or native) and `run_tree`
(one composition tree under one shared fuel budget, and the tree's record of the codes the host minted: `TreeScope` makes it the thread's current record so `ie` can note every error the host hands a guest, and the root judges its result against it). A root (a request or a lifecycle hook) enters `run_tree` with the definition it resolved and checked, and `run_tree` calls `invoke_core_resolved` with it, so a root's run never re-resolves its route; only composed sub-invocations resolve through `invoke_core`. `build_linker` wraps `compose.invoke` by hand
rather than through bindgen so the host can read the calling frame's live fuel and boundary-debit the
shared pool at each compose call (C3, ADR-0022). It also shadows the two `monotonic-clock` subscribe functions so a wait on a WASI clock is cut to the frame's wall-clock deadline: time a verb spends sleeping or waiting on a WASI clock counts against its wall-clock limit. The wall-clock deadline is one instant for the whole composition tree, created by `run_tree` from the root verb's limit (a tree started inside another, a lifecycle hook fired by a write in that tree, is also capped by that tree's deadline: `DeadlineScope` makes the deadline the thread's current one, as `TreeScope` does for the record) and started when the root frame is armed (so a wasm root's compile and snapshot load don't spend it, and under process isolation, where the root frame is armed inside the worker, neither does worker start-up; the parent kills a worker that runs past `RESTACT_WORKER_TIMEOUT_MS`, counted from when it has its request), carried in `HostState`: each frame arms the lesser of its own limit and what remains, and a frame that would start after it returns a timeout. Epoch interruption only fires inside guest code, so `instantiate_and_call` also judges a frame at return: an `Ok` that arrives past the frame's armed deadline (its own limit or the tree's remainder, whichever armed) becomes a timeout before the frame's buffered writes commit, and an error keeps its own code. Native verbs arm no wall and are not judged. `clocks.rs` also caps a `wasi:random` call, `instantiate_and_call` caps the live component handles per verb store, and the linker shadows `wasi:io/streams` `write`, `check-write`, `blocking-write-and-flush`, the zero-fill and splice forms, and `wasi:io/poll.poll` so the guest's list length is checked before it is lifted into host memory. Those caps and the table-element cap are the `RESTACT_WASI_MAX_*` and `RESTACT_WASM_MAX_TABLE_ELEMENTS` settings (`wasi_limits.rs`, defaults 64 KiB, 10,000, 10,000, 64 KiB, 4096 bytes and 100,000), parsed once at boot into `ExecCtx` and handed to each isolation worker by its parent. `HostState` is the per-store state carrying the
principal, the frame's verb kind and the per-invocation object buffer; `ExecCtx` is the shared,
cheap-to-clone context (engine, linker, `InstancePre` cache keyed by content hash, registry).

**Restore fences a verb whose code cannot be read.** `index_one` in `wasm_exec/lifecycle.rs` indexes each stored record at boot, on `reload_all` and in a worker's restore. When the code blob read fails or the blob is missing, the record is still inserted, as a fenced entry (`DeployedVerb::code_fault`, `ReadError` or `Missing`). It keeps its property declarations, policy, rank and paused flag, so `resolve_property` and route resolution decide as they did before the fault; only `is_component` is unknown, so the retired-core check is skipped. A reload never replaces a live entry with a fenced one, and a fenced entry never counts as the same code, so a later reload re-reads the blob and lifts the fence. `invoke_core_resolved` refuses a fenced route right after the execute check: `ReadError` is `Busy` (503 with `Retry-After: 1`), `Missing` is `Unavailable` (503, no retry hint), through `code_fault_error`. `set_properties` reads the code before it stores the record, so a property write to a fenced verb is refused the same way and stores nothing. A failed `deployments()` list is different: a server role refuses to boot (`load_from_store`), and a worker records `restore_fault` on the executor, whose `restore_refusal` answers every invoke, data-plane operation and `restactd audit` run with `Busy`. A failed admin reset sets it too, when the wipe and the follow-up list both fail; a successful reset or a `reload_all` clears it. The router's `restore_guard` turns `restore_refusal` into one `503` for every route except the probes, discovery, `/openapi.json` and `/admin/reset`, so a listing, a subscribe, a management read or write and `/mcp` cannot answer from an empty registry; the object write and read primitives of the executor refuse as well. `ProcessExecutor` forwards the refusal from its inner executor.

**An isolation worker fences at invoke, not at restore.** Every call's worker restores the registry (`StoreRole::IsolationWorker`, built by `worker.rs` alone), and reading each deployed blob there made the call's cost follow the number of distinct deployed components. A record carries `DeploymentRecord.component`, set by the host at every write of code (`commit_wasm`, `commit_source`: deploy, `:code` replacement, rollback, script verbs, boot deploys) and carried unchanged by policy, props, reown and restore writes. In that role `index_one` indexes a record with `component` set, or with a `source_sha256`, without reading its blob, so a fault in code that is not run fences nothing. `invoke_core_resolved` checks the code a frame runs right after the `code_fault` check (`ExecCtx::unchecked_code_fault`), on every frame, hook and firing, through a per-invocation `BlobMemo` on `ExecCtx`: one read per distinct blob per invocation. Absent or damaged (integrity or size) code is `Missing`, a transient read error is `ReadError`, and readable bytes that are not a component, for a record with no source binding, are `Missing`; each is handled as a fenced entry is (`mark_store_fault`, the same 503s) and logged with the restore's warning text, once per route and blob. A record written before the field is read at restore as on every other node, and its verdict seeds the memo. The server's boot and reload paths keep fencing at restore. A `component` claim over bytes that are not a component fails closed at invoke; a store edit can make the record say so, but not make a core module run.

**The record names who wrote what.** Three principals, `code_written_by`, `declarations_written_by` and `props_written_by`, record who last wrote a verb's code, its deployed declarations and its data-property declarations. Each is refreshed by every such write (`DeploymentRecord::apply_writers`; `set_properties` sets the last), carried by policy and reown writes, and read at index time as `DeployedVerb.owner_authored` (ADR-0191 D7). A write whose read of the existing record fails is refused `503` and records nothing.

**The registry indexes its entries.** `registry.rs` keeps the entries in write order and, beside them, a path trie per verb name (a literal child map plus a wildcard child; each node holds the uploaded and the native-default entry at that path) and a count of the uploaded entries running each sha. An insert, `uploaded_sha`, `is_fenced_at`, `resolve_exact` and a removal walk one path, and `resolve` walks the trie literal-first from the root once per ancestor level (each level costs at most one lookup per segment of the deployed paths it meets, never a pass over the entries), so none of them scans the entries and a restore of N records is O(N). `resolve_property`, `effective_properties`, `declarations_named_under` (the declarations of one property name whose pattern can cover a row under a query prefix, which decide whether an ordered query places each row), `resolvable_verbs`, `matching_routes` and `property_conflict` scan, because they select by something other than `(verb, path)`.

The loaded-component cache (`ExecCtx::pre_cache`, policy in `wasm_exec/pre_cache.rs`) is byte-bounded by `RESTACT_LOADED_COMPONENTS_MAX_BYTES`, each entry charged what `component_charge.rs` computes for its compiled image and census. An entry is charged to the key of the principal whose action loaded it: the deployer for a deploy's warm entry, the request's principal for a load during a call (composed callees and the hooks its writes fire included, through the thread's `LoadKeyScope`, outermost scope wins), a schedule's or subscription's registrant for a firing, and a host key for the bootstrap; an anonymous caller is one key. A miss is classified as a first use, a revive of a value a call still held, or a reload of a ghost; the counters (`CacheStats`, read by the tests through `loaded_stats`) record each, and eviction, reload opens and reload compiles. Boot logs `loaded components: up to N bytes per process; runners pinned: M bytes` once the runners register; evictions log at debug with the sha, charge and key class, never the subject. When the last route referencing a sha is deleted, replaced or resynced away, `registry.rs` reports the sha and the executor drops its entry, leaving a ghost; `reset` drops every unpinned entry and ghost. A script runner's registration pins its sha for its language (never evicted, not counted), and re-registration or withdrawal unpins it. Evicted and dropped values are dropped after the cache's mutex is released (ADR-0168). Under process isolation the parent's executor does not warm the cache on deploy (`warm_on_deploy`), so it retains only the hooks a data-plane write fires, under the writer's key; each worker builds its cache with the bound carried in `WireRequest::loaded_components_max_bytes` (unchecked, so it may sit below the boot floor), and `worker_command` removes the variable from its environment.

The inherent `impl WasmtimeExecutor` is split by concern across `host/src/wasm_exec/`
(`lifecycle`, `deploy` — including `validate_function_call_edges` — `manage`, `data`, `native`, and `component_count`, the pure compiled-unit count that the wasm-runner shares by `#[path]`),
with the `Executor` trait impl in `executor_impl.rs` and pure helpers in `types.rs`/`frame.rs`/
`props.rs`. The JavaScript and Python tiers are NOT per-upload compilation: a shared trusted runner
component (`examples/js-runner/`, `examples/py-runner/`, outside the workspace and outside the
graph) interprets the stored source under the same limits (ADR-0024/0025). Native verbs
(ADR-0052) are a `DeployedVerb` kind dispatched to a host fn through `wasm_exec/native.rs`'s
`NativeCtx` (`get`/`set`/`get_at`/`set_at` read a non-string as canonical text; the `*_value` siblings carry typed `serde_json::Value`s, ADR-0136), and an uploaded verb at the same key shadows them (`registry.rs` `Node::best`: a literal child before a wildcard at each segment, and at one path the uploaded slot before the native one; `most_specific` ranks property resolution only).

Each frame's `identity` answers are derived from the frame's verb owner and runs-as subject (`host/src/identity.rs`,
ADR-0173): pairwise by default, real only when the operator discloses; `invoker()` follows the same rule. `actor()` reads the fixed string `delegated` unless the operator discloses, and needs no key.
Native verbs read the same values through `NativeCtx`, over the native verb's own owner, through the same helpers on `HostState`; a keyless read fails the frame with `internal`. The real identity is available only through its `real_*` accessors. Each frame also carries an `owner_chain` bit, set by the host when every frame from the root runs as its verb's owner and passed down on composition; `set-subject` and `set-subject-at`, in every tier and in `NativeCtx`, consult it in `HostState::subject_consent` before storing a real subject.
