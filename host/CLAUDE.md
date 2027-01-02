# CLAUDE.md (host/)

Guidance for working under `host/` (the reference host crate). See the root
[`CLAUDE.md`](../CLAUDE.md) for the workspace as a whole (toolchain, build/test, conventions).

A commit makes cargo rebuild the restactd package, because `build.rs` embeds the commit. Set a fixed `RESTACT_BUILD_COMMIT` (for example `RESTACT_BUILD_COMMIT=0000000`) to avoid that during local iteration.

## Architecture (`host/src/`)

- **`lib.rs`** — the **library crate root**: the `run`/`run_default` entry points and `HostBuilder`
  (ADR-0052 §3 — the embedding boundary: a downstream crate depends on `restactd`, builds a
  `HostBuilder` with its own native verbs + custom routes via `register_native_verb`/`register_route`,
  and calls `restactd::run(builder)`), the curated `pub use` block, and the `pub(crate) use` re-exports
  that keep every item below reachable as `crate::<name>`. The server wiring lives in sibling modules:
  **`boot.rs`** (env helpers, auth-env and OIDC checks, the data-dir lock, coordinator selection,
  `open_backends`, the `fatal_*` boot refusals), **`server/`** (`serve.rs` the `serve()` boot sequence and
  shutdown, `router.rs` the `build_router*` route table and probes, `middleware.rs` the body-limit, span and
  CORS layers, `listen.rs` the owned accept loop (connection cap, header and send deadlines, head limit, open-file plan, probe listener, bounded drain; ADR-0166), `dispatch.rs` the `handle_act` dispatcher and `GET /act` listing, `access_log.rs`),
  **`edge_auth.rs`** (the per-request `authenticate_*` chain), **`sse.rs`** (`sse_subscribe` and event
  framing), **`worker.rs`** (the `RESTACT_WORKER` subprocess side: `run_worker`, `build_worker_executor`), **`frames.rs`** (the length-prefixed request/query/answer/reply/commit/forfeit/mark and site-check (checked request, judge, prepare) frames between an isolation parent and its worker; ADR-0180), **`confine.rs`** and **`confine/socket_filter.rs`** (the worker's Landlock plan, the boot probe and the seccomp filter on sockets, exec and new processes; ADR-0177),
  **`custom_routes.rs`** (`RouteContext`/`RouteResponse`/`RouteHandler` and the `custom_route_handler` adapter),
  **`server/secrets.rs`** (the HTTP edge of `/secrets`, ADR-0087: what the request alone refuses, body parse, answers and the audit line; the records at `@secrets/<name>`, their authority and the order of backend and store writes are `wasm_exec/data/secret_records.rs`),
  and **`demo.rs`** (`configure_host`, the example and demo wiring). The unit-test modules are declared in
  **`tests.rs`** and live under **`tests/`** (`host/tests/static_guards/src_layout_842.rs` fails on any `.rs` file no `mod` reaches). **`main.rs`** is a thin binary that
  just calls `restactd::cli::main()` (argument parser, then `run_default()`, the stock extension set). The HTTP handlers are split into per-concern sibling modules over
  the shared **`app_state.rs`** (`AppState` / `BoundedMap` / `Operation`): **`discovery.rs`**
  (`/.well-known/restact` + verb descriptors), **`management.rs`** (`POST /act/modules` upload + the
  `:verb/{code,policy,meta,props}` management plane), **`invoke.rs`** (function/action invocation,
  idempotency, async operations (counted by `accepted_ops.rs`, which a stop drains; ADR-0166), per-verb `produces` + the nosniff/CSP hardening), and
  **`data_plane.rs`** (the bare-object **data plane** `GET`/`PUT`/`DELETE /act/<obj>` — the noun,
  ADR-0023; `DELETE` + the coupled-mode verb cascade (`Store::deployments_anchored_under`, built on `Store::deployments_where`, refined by `registry::anchored_at`: every definition anchored at the object, read from the store, so one another node deployed counts before this node has loaded it) are ADR-0030/0118; after a successful mutation the
  engine's `publish_write_event`/`fire_write_hook`/`on_object_delete` → `fire_hook` (`wasm_exec.rs`) fire the bound object's
  `onCreate`/`onChange`/`onDelete` hook under registrant authority, ADR-0039), and
  **`object_list.rs`** (the **object collection** `GET /act` — lists the caller's readable objects,
  ACL-filtered through `Executor::list_page` so listing ⊆ readable plus the objects its `$policy.list` names, as a path alone (ADR-0228), paginated via `pageSize`/`pageToken`, optional `prefix`; features
  `object-listing`, `object-listing-prefix`, ADR-0028), and **`registrations.rs`** (ADR-0045: schedules + topic subscriptions
  as owner-scoped registered resources — `RegState` (live registry + `registrations.json`
  persistence + env bounds), the `/act/schedules` + `/act/subscriptions` handlers, and the firing
  loops: a ~1s schedule sweep (`fire_due_schedules`) and the event-bus-tap delivery loop
  (`deliver_event`), each firing through `Executor::invoke` under the registrant's
  `registrant_principal` authority so quota/limits/isolation apply as for an HTTP request).
  **`egress.rs`** is the mediated outbound call (ADR-0094, feature `mediated-egress`): the
  embedder-facing `RouteContext::mediated_call` surface, connector-record validation, the
  D4 destination affinity (two-sided binding, the `read` gate on each secret)
  and the host-side splice. Its secrets come through **`secret_lookup.rs`**, the one question every use of a secret asks (this call,
  `llm.rs`, the deploy-time verify check in `http_verb/verify_deploy.rs` and a webhook delivery): an embedder's `SecretLookup`
  (`HostBuilder::secret_lookup`), asked at every use and never cached, or the server's own secrets, whose `BuiltIn` form and the webhook
  key cache in `http_verb/webhook/keys.rs` are the two callers of `SecretsBackend::resolve()` (ADR-0087 D1). The values live in a `SecretValue` newtype that zeroizes on drop and whose
  `Debug` prints `[redacted:secret]`, never a value and never a length —
  born-governed/owner-only checks (at call time AND on the creating write —
  `connector_birth_refusal`, enforced by the ENGINE inside the object write lock, after the
  write-authorization gates, so it costs no extra store read and an unauthorized writer never learns
  whether the object existed), the rule that no verb writes under the connector prefix (`connector_verb_write_refusal`, asked by
  `HostState::target_refusal` and `bound_target_refusal` at every object write call and again by `recheck_write_targets` at the commit), the D8 boot interlock, and D5's send discipline (operator allowlist on
  the DECLARED name; resolve once, verify EVERY resolved address against the blocked ranges, pin ONE
  — so there is no DNS-rebinding window; TLS verification on with SNI and `Host` the declared name;
  redirects refused, never followed) with D6's bounds, response-header allowlist, truncation flag,
  Tier-0 metering and the `egress-audit:` line. Its principal is **not** a parameter and is **never** re-derived from
  `RouteContext.headers` — that field is `pub` and the context is owned by the handler, so a handler
  could otherwise name any principal. `custom_route_handler` resolves it once from the request's own
  headers, before the handler runs, and carries it in a `pub(crate)` field (ADR-0094 A1: a native route that could name a principal could spend any principal's credential).
  The Host allowlist, the cross-origin (CSRF) check and the non-loopback bind interlock (ADR-0117) are in
  **`origin_guard.rs`**: two router-wide middlewares inside the `http.server` span, parsed config on `AppState`.
  What a failed verb's runtime said lives in **`failure.rs`** and reaches a response only through `management::may_replace_code`; never copy it into a `detail`, a record or a stored `error` (ADR-0214).
  Which characters a log line or a terminal line must show escaped is **`invisible.rs`** (`with_unseen`); `cli/src/invisible.rs` is the same file, and a static guard compares them.
  RFC 9457 error mapping, the shared `404` for an unrouted path and the `/healthz` handler are in **`http_util.rs`** (the host serves no website, ADR-0194),
  and startup wiring (runner registration, then the `RESTACT_SEED_DIRS` apply) in **`bootstrap.rs`**; **`seed.rs`** plans and applies the seed manifests (ADR-0193).
- **`wasm_exec.rs`** + **`wasm_exec/`** — `WasmtimeExecutor`. **One execution path:** every verb is a
  wasip2 **component** (`bindgen!` on the superset `plugin-object-compose-event-llm-http-handler` WIT world). Fuel/epoch/memory
  limits, composition (shared budget, runs-as-caller — the `compose.invoke` import is wrapped manually
  in `build_linker` rather than via bindgen so the host can read the calling frame's live store fuel
  and **lend** the frame's unburned fuel to the shared pool at each compose call (`refund_fuel`) and
  reclaim what is left afterwards (`reserve_fuel`), bounding a call tree to ~one budget instead of
  ~depth× while its frames return (C3, ADR-0022; a trapped child's stale reading is refunded to the pool, so then the root wall, fan-out and depth bound the tree, and `run_tree` adds the capped forfeit of `CallStack::forfeit` to the quota charge), the gated `object` data
  capability (ADR-0023 +
  ADR-0033: `get`/`set`/`get-at`/`set-at`/`shape`/`shape-at`, plus ADR-0230's `update-at`/`update-at-if` (feature `object-update`: needs a stored object, never creates), plus ADR-0127's `remove`/`remove-at`, plus `delete`/`delete-at` (feature `object-delete`, restactd#2234: the data plane's own `ExecCtx::delete_checks_locked` and `object_delete_checked`, so a verb delete meets the same `$policy.delete`, governing-anchor, `onDelete` boundary and hook rules; a bound `delete` is buffered and runs both at commit, its checks before any buffered name is judged, `delete-at` at the call (where the frame's writes commit together both join `persist_atomic`'s write set as deletions of one `Store::put_delete_batch`), and the mode `CascadeMode::RefuseIfAnchored` refuses with `object-binding` where the data plane would cascade, so no verb removes a verb), plus `remove-bytes`/`remove-bytes-at` (feature `object-binary-write`, restactd#2234: take the whole binary reference off, authorized as a binary `PUT` by the caller would be and answering `not-found` to a caller who may neither read nor write; the bound and atomic removals are buffered tombstones whose no-op is decided from the stored row at commit), deadlock-safe snapshot+merge; the read/write
  core lives on `ExecCtx` — `read_object_checked`/`write_object_props_as`/`object_shape` — shared by the data plane
  and the capability; the write-authorization core is the factored `check_object_write`/
  `check_object_size` in `data.rs`, shared verbatim by the data plane, the buffered capability
  checks, and ADR-0046's atomic commit (`persist_atomic` in `wasm_exec.rs`: under
  `RESTACT_CONSISTENCY=atomic-invocation`, foreign `set-at` writes buffer into `ObjData.foreign`
  and the whole write set commits together under sorted per-key locks — all-or-nothing). **The capability never exceeds caller authority (C1):** the bound `get`/`set`
  resolve through `ExecCtx::bound_read_allowed` + `buffered_prop_read_checked`/`buffered_prop_write_check` and `get-at` through
  `object_get_at`, all of which apply the SAME whole-object `$policy` gate (`object_read_allowed` /
  `object_policy_from_attrs`) and resolve each property's ACL **registry-wide** against the OBJECT's
  `$owner` — identical to `read_object_checked`/`write_object_props_as` — so a verb bound to a foreign object can
  read/write only what the runs-as-caller could. Values still come from the per-invocation buffer
  (read-your-writes, merged on success). **Function purity (C2):** each frame carries its verb
  `kind`; a `function` may not mutate observable state — `object.set`/`set-at`/`update-at`/`update-at-if`/`remove`/`remove-at`/`remove-bytes`/`remove-bytes-at`/`delete`/`delete-at` and `event.publish`
  return `403 forbidden-side-effect`, and `compose::invoke` refuses a function→action edge (so a
  `GET` root yields a side-effect-free, cacheable tree). Each edge's kind is recorded at the record write
  (`DeploymentRecord.action_calls`; a deploy, code replacement or rollback records it, policy/props/reown/restore keep it), and a call
  over an edge recorded as a function whose target is now an action is refused too; an exact edge beats a `*:` pattern (ADR-0043). Deploy additionally rejects a function that
  declares a call to a currently-deployed action (`400 invalid-call-graph`, `validate_function_call_edges`)
  so a function's advertised call graph stays function-only. The declared call list may include
  **`*:<verbName>` patterns** (ADR-0043, feature `compose-patterns`: dynamic dispatch to any object's
  verb of that name; actions only — a function with a wildcard is a deploy `400`; `call_allowed` in
  `types.rs`). **Absent routes (ADR-0138, feature `verb-not-deployed`):** `resolve_route_def` is the one
  resolution step (`NotFound` for an unaddressable object part, `VerbNotDeployed` when no definition
  resolves); `invoke_core` mints the variant for its own route only and rewrites a `verb-not-deployed`
  from the verb that ran to `not-found`, at every frame, so no verb can tell its caller the route it was
  invoked on is empty; the isolation parent resolves the route and checks the method before it spawns, and
  answers any `verb-not-deployed` from a worker as `not-found`. A verb deployed `?runs_as=owner` (ADR-0044, feature `runs-as-owner`, descriptor
  `runsAs`) executes with its OWNER's subject-only authority (setuid-style; the switch is in
  `invoke_core` AFTER the execute check against the real caller, and billing stays the caller's —
  the synthesis is the shared `registrant_principal`, also used by lifecycle hooks). Below that switch, below a hook's root and in a registration firing a frame runs on lent authority: `invoke_core_resolved` refuses a non-native verb that does not switch itself unless `DeployedVerb.code_writer` (from the record's `code_full_authority` and `code_written_delegated`) says its owner wrote the code with full authority (ADR-0196: `503 unavailable`, or `403 delegation-bound` only when the record says the owner wrote it under a delegation; the three fixed details `LENT_NOT_OWNER_DETAIL`, `LENT_DELEGATED_DETAIL` and `LENT_REACH_DETAIL` in `wasm_exec.rs` say which condition applies and how long the refusal lasts, and name no route or verb; the docs say how to find the verb), before the switch, with `CallerCtx.lent`/`hook_root` carrying the origin and `WireRequest.firing` the firing across to a worker. Before that check, a lent frame also refuses (`503 unavailable`) a non-switching, non-native callee whose owner is neither the lender nor the owner pinned for the exact edge that admitted the call (`DeploymentRecord.call_owners`, written beside `action_calls` and kept the same way; a firing's root is pinned by `RegistrationRecord.target_owner`, carried to a worker as `WireRequest.firing_target_owner`), so a shadow or a `*:` pattern never runs a stranger's code on lent authority (ADR-0197). After both, on every frame but a hook's root, `policy::trusted_author_admits` applies `RESTACT_TRUSTED_AUTHORS` (ADR-0227: `403 forbidden`, `UNTRUSTED_AUTHOR_DETAIL`); the lists ask `trusted_author_lists`, so a new way to list verbs must ask it too. A `code:` entry of a `$policy.publish` list (ADR-0223) admits a publish by a definition whose named owner wrote its current code with full authority (an `anonymous`-owned verb counts until a named principal replaces its code, unlike the lent check; a native never matches). Whether a frame may read `invoker()` is `InvokerChain::below` in `wasm_exec.rs` (ADR-0084, ADR-0241): at each composed call it judges the calling principal and `CallerCtx.calling_verb` (owner and who saved the code of the definition that runs there; `None` at a root) against the originator, the called verb's owner and its `invokerVia`, before the switch; the first failed step is final. Then the
  ambient `identity` capability
  (ADR-0027, ADR-0173: `subject`/`subject-kind`/`is-anonymous`/`roles`/`scopes`/`groups`/`claim` —
  `identity::Host` answers pairwise values over the frame's `HostState.owner` via `identity.rs`, real only when the
  operator discloses, ungated like `host.log`), and data-property enforcement
  (`prop_read`/`prop_write_check`: scope/`final`/ACL). The **JavaScript tier** (ADR-0024) registers a
  shared QuickJS runner component (`register_script_runtime`/`script_languages`): a `text/javascript`
  verb's source is stored, then framed with the request input into the runner's `invoke(payload)` and
  *interpreted* under the same limits/capabilities as any component (no per-upload compilation). `wasm_exec.rs` itself retains the execution
  **engine** (the `bindgen!` world, `HostState` + its `Host` impls, `ExecCtx`, and
  `invoke_core`/`run_tree`); the inherent `impl WasmtimeExecutor` is split by concern across
  `wasm_exec/{lifecycle,deploy,manage,data,native}.rs` with the `Executor` trait impl in
  `wasm_exec/executor_impl.rs`, and the pure helpers in `wasm_exec/{types,frame,props}.rs`. The values an object inherits
  come from one pass over its ancestors, `wasm_exec/data/inherit_pass.rs`. The locks a write takes in two passes, on its governing anchor and, for a creation, on its missing parents (folded past 4 segments), are
  `wasm_exec/governor_hold.rs` (ADR-0209). The rules of a write that creates an object, in their one order, are `wasm_exec/creation.rs`. A locked write body can mark its refusal (`MetHidden`), which `with_hidden_answer` then makes once the locks are released. The compiled-unit count and
  instance cap are `wasm_exec/component_count.rs`, which also builds into the wasm-runner (`std` + `wasmparser` only).
  **Native (host-implemented) verbs (ADR-0052)** are a `DeployedVerb` kind that `invoke_core`
  dispatches to a host fn (`invoke_native`) via `wasm_exec/native.rs`'s `NativeCtx` — the trusted
  analogue of `HostState` reusing the object/compose/event/identity capability logic + an ordered
  `query`, binary `get_bytes` (ADR-0053), and `Accept` negotiation via the `request.rs` root-frame
  thread-local. Registered through `HostBuilder`/`configure_host` (the embedding seam, `main.rs`) in
  both the parent and the isolation worker, so native verbs resolve identically everywhere.
- **`site_checks.rs`** + **`site_checks/`** — the embedder's rules on function results, action answers, HTTP verb answers, raised errors, stored reads, listed values and streamed events (ADR-0221; operator
  view in `docs/building-applications.md`). Invariant: every way a function's or an action's bytes, an HTTP verb's answer or a raised error leave a frame passes the judge
  in `invoke_core_resolved` or `invoke_native`, before the commit, a plain stored read passes it in `data_plane_op`, and listed
  rows pass it in the page loop of `wasm_exec/data.rs`, and an event passes it in `sse.rs` after the read gate, live or replayed; a new
  exit, result kind or edge must be judged. Under isolation every hook runs in the parent (`parent.rs`); the worker asks for each verdict (`asking.rs`) and holds no hook, and one whose own builder has registrations answers an ordinary request `500`.
- **`registry.rs`** — verb resolution: keyed on `(object-path-pattern, verb)` with an ancestor walk;
  `Binding` = Entity (`{id}`) / Collection / Unbound. A `DeployedVerb` carries the component content
  `hash` (the lazy-compile/store key; for a `text/javascript` verb this is the shared runner and
  `source_sha256` is the stored script — ADR-0024), `imports` (the capability manifest),
  `allowed_calls`, the `PropertyDef` declarations, and `granted_compose`/`granted_data`/`granted_event`/`granted_llm` effective grants plus the `declared` grants they derive from (the stored record's `granted_*` hold the declared ones; a code-only replacement and a policy write carry them forward, and a redeploy that omits a flag keeps them for each capability in the record's `grants_held`, ADR-0205: `write_rules::Grants::resolve`). A
  `native` handle (ADR-0052) marks a host-implemented verb. An upload at its exact key is refused, and one at a more specific
  route is refused unless the native opted in (`Shadow::Allow`; `Registry::native_conflict`, checked in `handle_act` before any store read).
  `Entries::walk` resolves a verb: the deepest definition, a literal child before a wildcard at each segment (the leftmost-literal rule), and at one path `slots` = `[uploaded, native]` with the native first, so a record stored at a native's exact key is dormant until the native is not registered.
  `resolve_property` / `effective_properties` return a `PropertyRule` (`registry/property_rule.rs`): every declaration at
  the nearest level that declares the name, combined (ADR-0220). Its lists are private, so a caller asks the rule
  (`admits_read`, `admits_write`, `is_final`) and never one declaration; verb resolution does not use it. Every change of a declaration passes `mark_changed`, which feeds `registry/change_marks.rs`
  (over-reports; a reader notes `declaration_mark()` before it loads, judges, then asks) and `registry/removal_trail.rs` (exact, for writes under a removed declaration).
- **`store.rs`** — `Store` trait (a `DeploymentRecord` carries `component`, set by the host at every code write and never a deploy parameter: an isolation worker indexes such a record without reading its blob and checks the code at invoke, #1816): `MemStore` (ephemeral) and durable `FsStore` (content-addressed,
  reference-counted and pinned `blobs/` — ADR-0151 —, `deployments.json`, per-object attribute `state/`, and an `objects.log` path index
  backing `list_objects`/`GET /act` since the `state/<sha256(path)>.json` filenames don't preserve the
  path — ADR-0028; the log format and catch-up are **`object_log.rs`**, ADR-0218, and the set of paths in memory is `store/path_set.rs`, chunks that a clone shares; every write catches up under the exclusive index lock, only a server's store may fold, `FsStore::with_folding`, and an isolation worker loads the log before the verb's clock starts, in `Store::prepare_index`: a new way for a call to reach the index must be covered by `tree_may_use_index`, or the load is paid from `wall_ms` and logs a warning; `store/rule_files.rs` keeps the last access rules read, each with its state file open, so a state write must stay a rename; `@shared/<def-path>` keys hold `shared`-scoped properties). Listings
  and queries take sort keys first (`page_keys`; a `PageKey` holds a sort value's first 1,024 bytes and
  its SHA-256) and records after (`load_rows`, bounded by bytes; a `Want::Only` load names the values it needs, and `QueryRow.left_out` holds every other stored name with whether its value names the subject, so a name missing from `attrs` is not proof that it is not stored; `FsStore` skips the others with `store/record_scan.rs`, which takes only compact JSON as the host writes it and leaves every other record to `serde_json`). `GET /act` (`list_page`), `query_objects`
  (embedders and the native `query` capability) and the uploaded verb's `object.query`
  (`ExecCtx::verb_query`, page size clamped to `MAX_VERB_QUERY_LIMIT`, ADR-0071) share that page loop;
  the walk below a governing anchor loads the same way, and `query` returns whole rows for the replay floor's scan. Mem and Fs walk the path index, PostgreSQL uses
  SQL. Binary **object values** reuse the blob store: a `$blob` attribute reference points at
  the content-addressed bytes (`object_put_blob`/`object_get_blob_checked`, ADR-0053). The per-key write lock
  is a fixed striped array (`coordinator.rs`), not an unbounded map; its key-to-stripe hash is HMAC-SHA256 under a seed: `store/locks/stripe.key` under `RESTACT_ISOLATION=process` (created by the server, only loaded by workers), else a random per-process seed. A save moves its stripes' counts (`store/locks/marks` under `RESTACT_ISOLATION=process`), which `read_settled` compares, so an object or `@shared/` row is saved only inside `with_locks`.
- **`policy.rs`** — verb policy and per-property ACLs share one **canonical subject matcher** vocabulary
  (`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:`, ADR-0007/ADR-0032, plus the
  per-instance `prop:<name>` of ADR-0042 — "the subject named by THIS object's `<name>` value",
  valid only in property ACLs + object `$policy` (where instance attrs exist, threaded via the
  `matches_ctx`/`allows_*_ctx` variants), rejected `400` in verb policy; feature `prop-matchers`; and `inherited`, only in an object's `read` list: `ExecCtx::lists_above`; and `creator`, only in `write`/`delete` of an `inherit: true` policy: the object's own `$owner` for data, never for verbs, `EffectivePolicy::allows_verb_write`):
  each verb-policy action (`read`/`execute`/`write`) is an OR-list of matchers (`Policy::allows`
  grants if any match), with `public`/`owner` the defaults; the stored record accepts a single
  string or an array (backward-compatible). `auth.rs` = the identity
  chain (trusted forwarded header + HS256 JWT) → `Principal`; **`oidc.rs`** = generic OIDC/JWKS
  RS256/ES256 verification (ADR-0026 Phase 2; `jsonwebtoken` 12 on its pure-Rust `rust_crypto` backend
  — so the JWT/JWKS path is C-free — + a `ureq` HTTPS JWKS fetch behind an
  injectable seam; the fetch runs detached on the blocking pool, and a request waits for it on the async side, holding no thread).
  `quota.rs` = per-tenant quotas, including the per-owner object-count cap and the per-owner storage residency cap (`RESTACT_QUOTA_STORAGE_BYTES`, bytes held), both carried by the store (`Store::object_cap`, `storage_cap`).
  The Fs store's files live in `<data-dir>/store/` (`fs_store_root` in `store.rs`, the only data-dir path a worker opens, format `restact-fsstore/3`); parent-only files (`locks/data-dir.lock`, `webhook-replay.log`, `snapshots/`, `identity.key`, `refused-subjects.json`) stay at the data-dir root, and a data dir with the old top-level layout is refused at start.
  `refused_subjects.rs` = the operator's list of refused subjects (ADR-0225): `refused_subjects/file.rs` or the PostgreSQL table (`pg/refused.rs`), written by `cli/subject.rs` and read every 2 s by `refused_subjects/reader.rs` in the server only. A place that signs somebody in or starts work asks `current()`; code inside a call tree asks `of_tree()`, the set `hold` keeps for that tree and `WireRequest.refused_subjects` carries to a worker. A new place that builds a principal goes in `host/tests/static_guards/principal_sites.rs`.
  `datadir_lock.rs` = the one-server-per-data-directory `flock` on `<data-dir>/locks/data-dir.lock`
  (ADR-0125 D1): a server holds it for its life, offline commands hold it while they work, and the
  refusal text is read from the locked descriptor. `run` keeps the lock slot alive past the runtime.
  `executors.rs` = the `Executor` trait seam. `process_exec.rs` = the process-isolation backend
  (worker subprocess; carries the full principal; serves the worker's `artifact` queries so workers hold no compile-cache key and never compile (ADR-0180); the parent re-checks the worker's events and bounds its reply, charging an over-limit reply the fuel limit; `child_wait.rs` waits for the worker's exit by pidfd, and a worker that has replied drops its executor but for what is only memory and slow to free, `leave_to_process_exit`: keep a reference there to nothing that holds a secret). `events.rs` = the event bus: byte-bounded rings (per event, per topic, across topics), eviction by arrival with a bus-wide gap watermark. On PostgreSQL the shared `event_log` is trimmed on insert by `restact_event_append` (byte and row bounds, per-topic prune marks).
  `canonical_json.rs` = RFC 8785 (JCS) canonical JSON and `normalize_value`, the one number rule and the U+0000 string rule
  (ADR-0136 D2: integers within ±(2^53−1), integral doubles fold, `-0` → `0`, no top-level `null`, no member named `$serde_json::private::RawValue`)
  that every writer (data plane, verb tier, defaults) and the ETag, `filter=` and typed keyset order share.
  `page_token.rs` = the sealed listing `pageToken` / verb query cursor (ADR-0071 A1 to A8:
  ChaCha20-Poly1305 via `ring`, bound to plane, query and subject; `server_key` creates the key at
  boot, `worker_key` only loads it). `keyfile.rs` = the 32-byte key-file helper shared by the
  compile cache's default key, the Fs page-token key (`store/page-token.key`) and the identity key beside `store/` (`<data-dir>/identity.key`, with `store/identity.key-id` and `store/identity.mode`). `identity.rs` = the pairwise derivation, the key id, the stored mode and the `RESTACT_IDENTITY_*` settings (ADR-0173).
  `compile_cache.rs` = the verified on-disk compile cache (ADR-0119): the only place a component is
  compiled, with the sealed entry format in the `host/cwasm` crate. Under it, `compile_cache/sched.rs` is the
  deploy compile scheduler (slots are leases that outlive the request; a FIFO queue per principal key, keys in
  turn; 8 waiting per key and 64 host-wide), the deploy negative cache and the `RequestDeadline` extension the
  timeout layer sets; `compile_cache/charge.rs` is the one holder-counted charge a deploy debits once, however
  its request ends (ADR-0164); `compile_cache/artifact.rs` answers a worker's component ask with an entry re-sealed under the per-boot key K_b (ADR-0180). The server probes the compile child at boot (`serve.rs`, `install_compile_ceiling`).
