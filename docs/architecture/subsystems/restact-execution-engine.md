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
  - path: host/src/registry/property_rule.rs
  - path: host/src/registry/change_marks.rs
  - path: host/src/registry/removal_trail.rs
  - path: host/src/wasm_exec/data/settle.rs
  - path: host/src/site_checks.rs
  - path: host/src/site_checks/registry.rs
  - path: host/src/site_checks/judge.rs
  - path: host/src/site_checks/prepare.rs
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
  - path: spec/decisions/0196-lent-authority-runs-only-owner-written-code.md
  - path: spec/decisions/0197-lent-authority-reaches-only-owners-its-lender-chose.md
  - path: host/src/identity.rs
  - path: host/src/write_scope.rs
---

# Execution engine: one wasip2 component path for every verb

Every uploaded verb runs through a **wasip2 component**. In `host/src/wasm_exec.rs` the host
binds a single superset WIT world with `wasmtime::component::bindgen!`
(`plugin-object-compose-event-llm-http-handler`, `path: "wit"`, the packaged copy at `host/wit/`).
Wasmtime links only the imports each component declares, so undeclared interfaces are unavailable
by default.

The WIT contract lives in `wit/`. The `make check-host-wit` check keeps `host/wit/` identical
to it. The `rest-act:plugin@0.1.0` package remains unfrozen until outside adoption. Changes
require a maintainer's approval (ADR-0116). The two worlds in `wit/world.wit` use the interfaces
in `wit/types.wit`, `wit/host.wit` and `wit/compose.wit`. Each additional capability has its
own file (`wit/object.wit`, `wit/identity.wit`, `wit/event.wit`, `wit/llm.wit`, `wit/http.wit`).

**Route resolution and dispatch.** The engine has three entry points.

- `invoke_core` resolves the route once through `resolve_route_def`. If the route has no
  deployed verb, it returns `verb-not-deployed`. Otherwise it calls `invoke_core_resolved`
  and checks the error on return from each frame. A verb that ran cannot return
  `verb-not-deployed` to the caller. That error becomes `not-found`. A reserved error code
  a verb may not raise survives only if the host issued it in this call tree. Otherwise
  the result is `invalid-input` naming the code (ADR-0147).
- `invoke_core_resolved` checks the real caller's execute permission, then the features the
  verb requires. If the server's advertised set passed to the executor lacks a required
  token, the host returns `501 unsupported-feature`. For lent authority, it checks the
  owner first. A non-switching, non-native verb must belong to the lender or to the owner
  pinned for the call edge in `DeploymentRecord.call_owners` or `RegistrationRecord.target_owner`
  (ADR-0197). Next it checks the writer. Below an authority switch, below a hook's root or
  in a firing, the host refuses a non-native verb whose owner did not write the current
  code with full authority (ADR-0196). Only then can `runs_as=owner` switch the principal.
  For a scoped tree (ADR-0187), the host first checks the owner in the record. If the owner
  differs from the scoping caller, it returns `forbidden` before reading the delegation
  stamp. The engine then applies limits and dispatches to a component or native verb.
- `run_tree` manages a composition tree's shared fuel budget and records the codes the host
  issued. `TreeScope` makes that record current on the thread. Each time the host gives a
  guest an error code a verb may not raise, `ie` records it. The root checks its result
  against that record.

A root request or lifecycle hook enters `run_tree` with a definition it has already resolved
and checked. `run_tree` passes that definition directly to `invoke_core_resolved`. Only
composed calls resolve through `invoke_core`.

**Fuel and deadlines.** `build_linker` wraps `compose.invoke` and `compose.invoke-limited` by hand, outside bindgen, so the host
can read the calling frame's live fuel and debit the shared pool at each call boundary (C3, ADR-0022).
It also overrides both `monotonic-clock` subscribe functions to stop a WASI clock wait at
the frame's deadline. Sleeping and waiting count toward the wall-clock limit.

The request tree records its measured fuel on the request context. Each frame compares its definition's
owner to the original invoker. A trap or a site replacing input suppresses the measurement for the whole
tree, independently of what the quota charges. For delegated calls it retains the defining routes and
code hashes for the HTTP edge to check after the run (ADR-0235).

The tree has one deadline. `run_tree` sets it from the root verb's limit when the
root frame is armed. A tree started inside another, such as a lifecycle hook fired by a write,
also inherits the outer deadline as a cap. `DeadlineScope` makes the deadline current on the
thread, just as `TreeScope` does for the error record.

A limited call (`compose.invoke-limited`, `NativeCtx::compose_limited`) runs under a budget of its own inside the tree's.
`compose_within` is the single entry for every composed call. For a compute limit, `CallBudget` carves a pool of at most
that size out of the pool the calling frame draws on, the callee and everything below it draw on that pool, and dropping the `CallBudget` returns what is left.
For a time limit it sets an earlier `TreeDeadline`, never later than the one around it, which `DeadlineScope` makes current for
the call. When the callee fails, `CallBudget::met` decides whether a limit of the call ended it, and only then is the answer
`call-limit`. The calling frame records which limit it was in `ChildFailures`. If that frame returns `call-limit` itself,
`frame_outcome` answers `cpu-budget` or `timeout` in its place, so the code never travels further than the verb that set the limit.

Compilation and snapshot loading for a Wasm root happen before the deadline starts. Under
process isolation, the root frame is armed inside the worker, so worker startup is excluded
too. The parent separately kills a worker that exceeds `RESTACT_WORKER_TIMEOUT_MS`, measured
from when the worker has its request. The tree deadline travels in `HostState`. Each frame
uses the shorter of its own limit and the remaining time. A frame that would start past the
deadline returns a timeout.

Epoch interruption works only inside guest code, so `instantiate_and_call` also checks the
frame on return. A late `Ok` or guest error becomes a timeout before buffered writes commit.
A trap or limit keeps its own code, including a script runner's trap or limit.

Native frames use the same deadline helper (`frame_deadline_ticks`). The return check in
`invoke_native` also runs before commit. A call to the store, bus, another verb or outside work
(`set_at`/`set_value_at`/`set_subject_at`, `update_at`/`update_value_at`/`update_at_if`/`update_value_at_if`, `remove_at`, `remove_at_if`/`remove_value_at_if`, `remove_bytes`, `remove_bytes_at`, `delete`, `delete_at`,
`publish`, `publish_ephemeral`, `compose`, `compose_limited`, `block_on`) that starts past the deadline gets `timeout`. Bound writes only fill the buffer.
Any return past the deadline or after a refusal becomes a timeout, even if the handler
returned an error. The host cannot stop native code, so the reply waits for the handler
to return.

**Other resource limits.** `clocks.rs` caps a `wasi:random` call. `instantiate_and_call` limits
live component handles per verb store. The linker overrides `wasi:io/streams` `write`,
`check-write`, `blocking-write-and-flush`, the zero-fill and splice forms, and `wasi:io/poll.poll`
to check the guest's list length before lifting it into host memory. The settings for these
limits and the table-element cap are `RESTACT_WASI_MAX_*` and `RESTACT_WASM_MAX_TABLE_ELEMENTS`
(`wasi_limits.rs`, defaults 64 KiB, 10,000, 10,000, 64 KiB, 4096 bytes and 100,000). At startup
the parent parses them once into `ExecCtx` and passes them to each isolation worker.

`HostState` holds the principal, verb kind and per-invocation object buffer for one store.
`ExecCtx` is the shared context. It is cheap to clone and contains the engine, linker,
`InstancePre` cache keyed by content hash and registry.

**What the runtime says about a failure is kept apart from the answer** (ADR-0214, `host/src/failure.rs`). A trap or an uncaught script exception becomes a `Failure`: the kind, the message and position, the failed verb's route and code hash, its owner and whether it ran on lent authority. Every caller's `detail`, a calling verb's included, is a fixed sentence; the runtime's text goes to `restact_failure`, which the HTTP surface adds only for a credential that may replace that code, and to the host's log when a hook or a firing failed.

**Restore fences a verb whose code cannot be read.** `index_one` in `wasm_exec/lifecycle.rs` indexes each stored record at boot, on `reload_all` and in a worker's restore. When the code blob read fails or the blob is missing, the record is still inserted, as a fenced entry (`DeployedVerb::code_fault`, `ReadError` or `Missing`). It keeps its property declarations, policy, rank and paused flag, so `resolve_property` and route resolution decide as they did before the fault; only `is_component` is unknown, so the retired-core check is skipped. A reload never replaces a live entry with a fenced one, and a fenced entry never counts as the same code, so a later reload re-reads the blob and lifts the fence. `invoke_core_resolved` refuses a fenced route right after the execute check: `ReadError` is `Busy` (503 with `Retry-After: 1`), `Missing` is `Unavailable` (503, no retry hint), through `code_fault_error`. `set_properties` reads the code before it stores the record, so a property write to a fenced verb is refused the same way and stores nothing. A failed `deployments()` list is different: a server role refuses to boot (`load_from_store`), and a worker marks the list unread on its `Registry`, so its `restore_refusal` answers every invoke, data-plane operation and `restactd audit` run with `Busy`. A record whose `kind` (its history entries included) is neither `function` nor `action` fails the list like any other malformed field: `VerbKind::parse` is the one reading, shared with the upload and the seed, the error holds no stored text, and a `restact.guest.wasm` line names the route, field and value (ADR-0100 D10). The same state word on the `Registry` holds an epoch that is odd from an admin reset's registry clear until its wipe ends (`Registry::rebuild`), and `restore_refusal` answers then too. A failed admin reset leaves the list unread when the wipe and the follow-up list both fail, as does a clear or a wipe that panics; a successful reset or a `reload_all` clears it. A failed wipe whose error says the objects are removed (`store::objects_are_gone`, filesystem store) also resets the event bus before the refusal lifts, ending open streams; one that removed no object keeps the history. The router's `restore_guard` turns `restore_refusal` into one `503` for every route except the probes, discovery, `/openapi.json` and `/admin/reset`, so a listing, a subscribe, a management read or write and `/mcp` cannot answer from an empty registry; the object write and read primitives of the executor refuse as well. A read that judges stored objects runs inside `Registry::judged`, which compares the state before and after it, so a read that overlaps the clear or the wipe answers `503` with `Retry-After` (`host/tests/static_guards/reset_read_sites.rs` lists those reads); `reload_all` advances the epoch when it drops an entry. `ProcessExecutor` forwards the refusal from its inner executor.

**An isolation worker fences at invoke, not at restore.** Every call's worker restores the registry (`StoreRole::IsolationWorker`, built by `worker.rs` alone), and reading each deployed blob there made the call's cost follow the number of distinct deployed components. A record carries `DeploymentRecord.component`, set by the host at every write of code (`commit_wasm`, `commit_source`: deploy, `:code` replacement, rollback, script verbs, boot deploys) and carried unchanged by policy, props, reown and restore writes. In that role `index_one` indexes a record with `component` set, or with a `source_sha256`, without reading its blob, so a fault in code that is not run fences nothing. `invoke_core_resolved` checks the code a frame runs right after the `code_fault` check (`ExecCtx::unchecked_code_fault`), on every frame, hook and firing, through a per-invocation `BlobMemo` on `ExecCtx`: one read per distinct blob per invocation. Absent or damaged (integrity or size) code is `Missing`, a transient read error is `ReadError`, and readable bytes that are not a component, for a record with no source binding, are `Missing`; each is handled as a fenced entry is (`mark_store_fault`, the same 503s) and logged with the restore's warning text, once per route and blob. A record written before the field is read at restore as on every other node, and its verdict seeds the memo. The server's boot and reload paths keep fencing at restore. A `component` claim over bytes that are not a component fails closed at invoke; a store edit can make the record say so, but not make a core module run.

**The record names who wrote what.** Three principals, `code_written_by`, `declarations_written_by` and `props_written_by`, record who last wrote a verb's code, its deployed declarations and its data-property declarations. Each is refreshed by every such write (`DeploymentRecord::apply_writers`; `set_properties` sets the last), carried by policy and reown writes, and read at index time as `DeployedVerb.owner_authored` (ADR-0191 D7). A write whose read of the existing record fails is refused `503` and records nothing.

**Declarations of one property add up** (ADR-0220). `resolve_property` and `effective_properties` read, under one read lock, the entries that declare something on a pattern covering the object or an ancestor, and return a `PropertyRule` (`registry/property_rule.rs`): all declarations at the nearest level that declares the name. The rule answers whether a principal is admitted, whether the value is write-once, how large it may be (the smallest `maxBytes`, ADR-0238) and where it lives. One call, `check_write`, decides the lists, `final` and the size in that order, so no write path can judge only one of them. A frame loads its pattern's shared state at its start, or when it first meets a rule that stores its value there, whichever verb of the pattern declares it. No rule crosses to an isolation worker, which resolves from its own registry.

**A changed declaration reaches a call that already runs.** The registry counts declaration changes by property name and first path segment (`registry/change_marks.rs`). The table may report a change that did not happen, never miss one. A frame notes the count when it loads an object, judges its copy first and asks the table afterwards, and it reads the property again only where a change is reported, so a call during which nothing changes makes no extra store read. A read that goes to the store, in a frame or outside one, repeats through `wasm_exec/data/settle.rs`, three attempts at most, then answers `Busy`. An isolation worker keeps the registry it loaded at its start, so it sees no change. A removal is also recorded exactly (`registry/removal_trail.rs`), because a write must be refused only when the declaration it was made under is gone and none applies.

**A frame's copy of an object is compared with the stored row.** A policy above the object is asked at every `get`, while the values come from the copy the frame loaded. So `LoadedCopy::answers` (`wasm_exec.rs`) is asked after the copy was judged, whatever the copy said. After the first `get` that policy allows it reads the row again and keeps the names that differ (`Compared`). On PostgreSQL that row comes in the request for the rules above the object (`RowBeside` in `data.rs`): each later request for a rule brings it again, and any other read the answer depends on drops it, so the row is then read on its own and is never older than what it is judged with. Those, and every name whose rule reads one of them by `prop:`, are read from the store for the rest of the call. The whole copy is out where the object is gone, was stored only since the frame loaded it as absent, or has another `$policy` or `$owner`. While nothing is stored there, a frame that found the object absent answers as its creator, and it asks again after it read a `shared` value. The verb's `shared` row and each held `ForeignBuf` pass the same question. A held ancestor passes it in `inherit_pass.rs` even when it gives no value, and the pass starts again when that finds a first difference. `ExecCtx::read_from_above` says where nothing above has a say, and there no row is read until the frame writes to the object. Once it has written, a `get` compares even where the loaded policy refuses it, unless an earlier one has, any difference found then in the object's row takes every name the frame did not write from the copy, and the row is read again at each `get` of a property whose rule names a written one by `prop:`. A swap that takes over an object stored since the call began ends the copy at once. A `shared` value the frame did not load is read together with the object's row (`ExecCtx::read_beside`): one statement on PostgreSQL, and elsewhere through `Coordinator::read_settled`, which compares a counter of the object's stripe and takes the lock only where that cannot tell, waiting at most until the call's deadline. A value read from the store is judged by `HostState::judged_view`, the stored row with the frame's own writes on it, which count only while `commit_accepts` says the commit's own checks would take them on that row; the size, property-count and storage caps are the commit's alone. `$policy` and `$owner` come from the row alone.

**The registry indexes its entries.** `registry.rs` keeps the entries in write order and, beside them, a path trie per verb name (a literal child map plus a wildcard child; each node holds the uploaded and the native entry at that path), a count of the uploaded entries running each sha, the stamps of the uploads dormant at a native's key (skipped by listings, kept by property resolution), a per-verb-name count of the natives that deny shadowing (so a write of another name skips the shadow walk) and one more path trie, over every verb name, of the entries that declare a property. `Entries::put`, `Entries::take` and `Entries::clear` alone change the indexes, together with the entries and under the write lock: an entry missing from the last one would be an access rule not applied. An insert, `uploaded_sha`, `is_fenced_at`, `resolve_exact` and a removal walk one path, and `resolve` walks the trie once, literal child first, and takes the deepest definition it meets (it meets only the nodes that match the object's path or an ancestor's, at most that verb name's trie, and stops at a definition on the object's own path), so none of them scans the entries and a restore of N records is O(N). `rules_if_shared_at` and `native_shares_at`, which ask whether a definition at one path declares a `shared` property, walk that path once per verb name. `resolve_property` and `effective_properties` walk the trie of declaring entries along the object's path, and answer at once when nothing declares. `matching_routes` walks one verb name's trie, `hook_owners` reads the three hook names', and `resolvable_verbs` walks each verb name's trie once. `declarations_named_under` (the declarations of one property name whose pattern can cover a row under a query prefix, which decide whether an ordered query places each row) and `overlapping_declarations` scan, because they also need the patterns below or beside a given one. `set_properties` compares a verb's declarations with every other declaration whose pattern can match the same paths (ADR-0220); on PostgreSQL it reads the uploaded ones from the store, since the registry may lag a peer.

The loaded-component cache (`ExecCtx::pre_cache`, policy in `wasm_exec/pre_cache.rs`) is byte-bounded by `RESTACT_LOADED_COMPONENTS_MAX_BYTES`, each entry charged what `component_charge.rs` computes for its compiled image and census. An entry is charged to the key of the principal whose action loaded it: the deployer for a deploy's warm entry, the request's principal for a load during a call (composed callees and the hooks its writes fire included, through the thread's `LoadKeyScope`, outermost scope wins), a schedule's or subscription's registrant for a firing, and a host key for the bootstrap; an anonymous caller is one key. A miss is classified as a first use, a revive of a value a call still held, or a reload of a ghost; the counters (`CacheStats`, read by the tests through `loaded_stats`) record each, and eviction, reload opens and reload compiles. Boot logs `loaded components: up to N bytes per process; runners pinned: M bytes` once the runners register; evictions log at debug with the sha, charge and key class, never the subject. When the last route referencing a sha is deleted, replaced or resynced away, `registry.rs` reports the sha and the executor drops its entry, leaving a ghost; `reset` drops every unpinned entry and ghost. A script runner's registration pins its sha for its language (never evicted, not counted), and re-registration or withdrawal unpins it. Evicted and dropped values are dropped after the cache's mutex is released (ADR-0168). Under process isolation the parent's executor does not warm the cache on deploy (`warm_on_deploy`), so it retains only the hooks a data-plane write fires, under the writer's key; each worker builds its cache with the bound carried in `WireRequest::loaded_components_max_bytes` (unchecked, so it may sit below the boot floor), and `worker_command` removes the variable from its environment.

The inherent `impl WasmtimeExecutor` is split by concern across `host/src/wasm_exec/`
(`lifecycle`, `deploy` — including `validate_function_call_edges` — `manage`, `data`, `native`, and `component_count`, the pure compiled-unit count that the wasm-runner shares by `#[path]`),
with the `Executor` trait impl in `executor_impl.rs` and pure helpers in `types.rs`/`frame.rs`/
`props.rs`. The JavaScript and Python tiers are NOT per-upload compilation: a shared trusted runner
component (`examples/js-runner/`, `examples/py-runner/`, outside the workspace and outside the
graph) interprets the stored source under the same limits (ADR-0024/0025). Native verbs
(ADR-0052) are a `DeployedVerb` kind dispatched to a host fn through `wasm_exec/native.rs`'s
`NativeCtx` (`get`/`set`/`get_at`/`set_at` read a non-string as canonical text; the `*_value` siblings carry typed `serde_json::Value`s, ADR-0136), and an upload at a more specific route shadows one only if its `NativeVerbSpec` opted in with `Shadow::Allow` (`registry.rs` `Entries::walk`: the deepest definition, a literal child before a wildcard at each segment, and at one path the native slot before the uploaded one, so a record stored at a native's exact key is dormant). Management refuses a write at a native's own route and, under `Shadow::Deny`, a definition that would win over it (`Registry::native_conflict`), before any store read.

Each frame's `identity` answers are derived from the frame's verb owner and runs-as subject (`host/src/identity.rs`,
ADR-0173): pairwise by default, real only when the operator discloses; `invoker()` follows the same rule. Whether a frame may read `invoker()` at all is one more host-set bit, passed down on composition like `owner_chain` below; without it, or without the grant, the read traps the frame with `forbidden` (ADR-0084). `actor()` reads the fixed string `delegated` unless the operator discloses, and needs no key.
Native verbs read the same values through `NativeCtx`, over the native verb's own owner, through the same helpers on `HostState`; a keyless read fails the frame with `internal`. The real identity is available only through its `real_*` accessors. Each frame also carries an `owner_chain` bit, set by the host when every frame from the root runs as its verb's owner and passed down on composition; `set-subject` and `set-subject-at`, in every tier and in `NativeCtx`, consult it in `HostState::subject_consent` before storing a real subject.

**A refused write of a declared property ends its frame** (ADR-0020, ADR-0024). `HostState.property_refusal` latches the
first refusal by a declared property's `acl` or `final`, and `open_after_refusal` then refuses the frame's later writes,
`compose` and `publish` (`llm.complete` writes nothing and still runs). When the guest returns, the frame drops the writes, events and hooks it still holds and answers
with the latched refusal; a trap, timeout or limit wins over it. Native verbs follow the same rule in `invoke_native`. A value over `maxBytes` is not latched (ADR-0238): the verb gets the error and may go on.
Site checks judge that refusal like any error the verb raised (ADR-0221).
A held write that the object itself refuses at the commit ends the call too: `refused_at_commit` in `host/src/wasm_exec.rs` gives its code and a fixed text, and nothing the frame still held is stored (ADR-0046).

**The invocation write scope** (ADR-0187, `host/src/write_scope.rs`) is one host-computed value per call tree: `run_tree` builds a `TreeWriteScope` (the request's parsed field and the root principal's real subject) from the thread-local hand-off the request path sets around `Executor::invoke`, and it rides every frame beside `invoker` and `actor`, passed unchanged down composition and never a field of `Principal`, so no verb can widen, replace or drop it. A lifecycle hook, a schedule or subscription firing and a worker's own hooks enter `run_tree` with `None`: the registrant's authority is not bounded by someone else's request. Every write a frame makes asks `HostState::target_refusal` or, for the bound object, `bound_target_refusal` (the `set`, `set-at`, `set-at-if`, `update-at`, `update-at-if`, `remove`, `remove-at`, `delete`, `delete-at`, `set-bytes*`, `remove-bytes*` and `set-subject*` imports, and `NativeCtx`'s wrappers of them), and `event.publish` asks `scope_refusal`; all three reach `data::write_scope_refusal`, beside `write_stateless_refusal`: it is pure, decides from the target's path alone (a `shared`-scoped member's target is the definition object it is declared on, resolved from the registry), and runs before anything stored at the target is read, so an existing, an absent and an unreadable object answer alike. `publish` asks it before the event is charged, buffered or retained. The commit re-asks it for every written key (`recheck_write_targets` in `persist_object_data_checked`, before any lock) as a backstop for a missed site. The request's own data-plane write is decided in the dispatcher by the same predicate, `WriteScope::contains`. The scope crosses to an isolation worker in `WireRequest.write_scope` (see `executor-backends`) and an asynchronous operation captures it at start, so both enforce it as the request did. 

**No verb writes under the connector prefix** (ADR-0094). `target_refusal` and `bound_target_refusal` ask a second path rule right after the write scope: `ExecCtx::connector_write_check`, on every host with a connector prefix, scope or no scope. It refuses a create, a change and a delete with one fixed answer, before anything stored at the target is read, and `recheck_write_targets` asks it again at the commit. Events and `shared` members meet only the write scope. Without atomic invocation a write by path commits at the call and never reaches that second look, so a new write call must ask `target_refusal` itself.

**Site checks judge a frame's result (ADR-0221).** An embedder's rules are frozen at boot into `site_checks::registry::SiteRegistry`
(`None` with no registration, and nothing else runs). `invoke_core_resolved` looks up the covering rules by the called route,
never the definition, runs preparations after the component load and before fuel is reserved, and judges the function's answer, the action's answer, the HTTP verb's answer or the
raised error once, after the frame ends and before its writes commit; `invoke_native` does the same for a native. A stored
object read plainly runs no frame, so the data plane (`data_plane_op`) judges the bytes it sends, and the page loop of
`wasm_exec/data.rs` judges the members of each covered row of a listing that filters on or returns values, under one time
bound per page (`PageChecks`). An event runs no frame either: the streams in `sse.rs` judge each one per subscriber
(`Judge::of_event`), after the read gate. Nothing else is judged at the
HTTP, MCP or operation edge, so every way out of a frame must pass the judge. A covered frame also cuts the tree's
record of host-minted codes back when it ends (`CoveredRecord`), so nothing its code chose stays attested. `TreeDeadline` tracks
the earliest wall of the running frames, which bounds preparation and hook time; the hooks on a frame's result may also
run the site's extra time past that frame's own wall, never past a wall around it or the request's deadline.
The commit of an accepted action or HTTP answer runs to the same end (`extend_commit`), while the trees it starts are capped by the deadline without it (`handed_down`).
