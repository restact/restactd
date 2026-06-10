# REST/ACT — Remediation TODO

Derived from [`QUALITY_REPORT.md`](QUALITY_REPORT.md) (2026-06-09, branch `moo-demo`).
Ordered by the report's **Suggested order of work**, then the remaining Major / Moderate /
Minor findings grouped so the full set is covered. Each item keeps its report ID and the
`file:line` cite so it stays actionable. Check items off as they land; every observable
behavior change must extend `scripts/spike-smoke.sh` + the conformance suite and stay green on
**both** executor backends.

Legend: `[ ]` todo · `[~]` in progress · `[x]` done · **[verified]** = hand-re-verified in report.

---

## Phase 1 — Object capability ↔ data-plane enforcement (C1)  **[verified]**

Unify the `object` capability with the data-plane enforcement core so a verb can never read/write
what the caller could not.

- [x] **C1.1** Route bound `object.get`/`set` through the data plane's enforcement: apply
  `object_policy_from_attrs(...).allows_read/_write(principal, owner)` in the snapshot path
  (`host/src/wasm_exec.rs` `Host::get`/`set` → `ExecCtx::buffered_prop_read`/`buffered_prop_write_check`).
- [x] **C1.2** Resolve property declarations **registry-wide** via `registry.resolve_property` (not
  from the single invoking verb's `d.props`, now removed from `ObjData`), so another verb's declared
  ACL on the object is honored (`host/src/wasm_exec/data.rs` buffered methods).
- [x] **C1.3** Use the **object's `$owner`** for the `owner` matcher, not the verb's `dv.policy.owner`
  (`object_read_allowed` + the undeclared-write gate read `$owner` from the object's attrs).
- [x] **C1.4** Apply `object_policy_from_attrs` inside `object_get_at`
  (`host/src/wasm_exec/data.rs` — instance reads now gated by `object_read_allowed`).
- [x] **C1.5** Apply `$policy` + registry-wide ACL in the **buffered undeclared-write** path
  (`buffered_prop_write_check` None branch gates undeclared writes on `$policy.write`, first-writer-owns
  preserved).
- [x] **C1.6** Coverage: 7 executor unit tests (cross-tenant `get_at`/bound `get`/`set` denial +
  registry-wide ACL + happy path) in `data.rs`; black-box C1 block in `spike-smoke.sh` (bound get +
  foreign get-at gated by `$policy.read`). Broader conformance `object-policy` enforcement check tracked
  in M18.1.

## Phase 2 — GET-function purity (C2)  **[verified]**

Make "safe, cacheable GET" sound: thread invocation kind through composition and deny writes from
functions.

- [x] **C2.1** Each frame carries its verb `kind` (`HostState.kind`); `compose::invoke` threads a
  `CallerCtx` so `invoke_core` refuses a function→action edge with `403 forbidden-side-effect`
  (`InvokeError::FunctionSideEffect`). A `GET` root is always a function, so its whole tree is
  function-only.
- [x] **C2.2** `object.set`/`set-at` and `event.publish` return `403 forbidden-side-effect` when
  `self.kind == Function` (refused before any buffering, so no persist). Deploy additionally rejects a
  function declaring a call to a currently-deployed action (`400 invalid-call-graph`,
  `validate_function_call_edges` in `deploy.rs`) so discovery's call graph stays function-only.
- [x] **C2.3** Draft §taxonomy + §Composition rule 5 now specify the mechanism + codes
  (`forbidden-side-effect` 403 runtime, `invalid-call-graph` 400 deploy).
- [x] **C2.4** Conformance `CORE/METH-05` (Must) — function-may-not-invoke-an-action, enforcement-agnostic
  (accepts deploy-400 or runtime-403), passes on both backends. GET-no-mutate covered by the
  `function_purity_blocks_writes_and_action_composition` integration test + spike-smoke C2 block
  (the conformance suite lacks an object-writing function fixture; fuller object-capability conformance
  is M18).

## Phase 3 — Resource metering (C3 + M1 + M2)

- [x] **C3.1 [verified]** Implemented **boundary-debit** (user-chosen over eager `fetch_sub`, which
  would starve children since budget = root limit): `compose.invoke` is wrapped manually in
  `build_linker` (`compose_invoke_trampoline`) so the host reads the calling frame's live store fuel
  and debits the shared `pool` by the newly-consumed delta at each compose call (`HostState.sub_fuel`/
  `pre_debited`); the final per-frame debit subtracts `pre_debited`. Children now see the TRUE
  remaining → the tree is bounded to ~budget, composition preserved. New `burn`/`burncall` demo
  commands + `composition_shares_one_fuel_budget_across_frames` test prove a 2-frame tree can't
  overspend a ~1.5K budget.
- [x] **C3.2** Satisfied by C3.1: the tree can no longer overspend, so `run_tree`'s
  `budget - pool.load()` is the true total (no `saturating_sub` loss) and the process-isolation worker
  reports it accurately (verified by `isolation-test.sh` worker-fuel-debit + conformance on both
  backends).
- [x] **M1.1 [verified]** `Limits::clamped_to(ceiling)` clamps each uploader-requested fuel/memory/wall
  down to the server ceiling (`verb_limit_ceiling()`, env-overridable
  `RESTACT_MAX_VERB_FUEL`/`_MEMORY_MB`/`_WALL_MS`, defaults 10G/512 MiB/30 s) at the management plane.
- [x] **M1.2 [verified]** `mem_mb` now uses `checked_mul`; an overflowing byte count is rejected with
  `400 invalid-input` instead of wrapping. Tests: `limits_clamped_to_ceiling` (unit) +
  `upload_limits_are_clamped_to_ceiling` (clamp via discovery + overflow→400).
- [x] **M2.1** `is_sse_subscribe(req)` scopes the timeout exemption to a bare-object GET
  (`/v1/<obj>`, no `:verb`, raw or `%3a`-encoded) with the event-stream Accept — a verb invocation
  with a spoofed Accept now stays bounded. Unit-tested (`sse_exemption_is_scoped_to_the_subscribe_path`).
- [x] **M2.2** `run_wasm_blocking` acquires a permit from a global `wasm_limiter` semaphore
  (`RESTACT_MAX_WASM_INFLIGHT`, default 256) and moves it INTO the blocking task, so it's held until the
  wasm actually finishes — bounding in-flight wasm independently of the HTTP request even when a request
  times out. Applied to all three `invoke.rs` wasm sites; unit-tested
  (`run_wasm_blocking_bounds_concurrency`). (Wasm is epoch-deadline-bounded, not truly cancellable
  mid-run; the semaphore is the robust pool bound.)
- [x] **M2.3** Satisfied by M1: the epoch deadline derives from the deployed (clamped) `wall_clock_ms`.
  Fixed an M1 over-clamp the epoch test caught — raised the fuel ceiling to 100G (the wall ceiling is
  the real CPU-time bound) so an epoch-dominant verb requesting high fuel still works.

## Phase 4 — Lifecycle-hook authority model (C4)  **[verified]**

Resolve the run-as-caller (spec/ADR-0035) vs registrant-authority (code/ADR-0039) contradiction.

- [x] **C4.1** Decided: **registrant authority** (keep the implemented ADR-0039 behavior — it avoids the
  confused-deputy exfiltration risk; no runtime change).
- [x] **C4.2** ADR-0035 status line now reads "superseded by ADR-0039" with a superseded-in-part note
  (the authority/billing model is replaced; the hook mechanism/triggers/bounds stand).
- [x] **C4.3** Reconciled to registrant authority: draft §Events, `spec/concepts.md §6`, `CLAUDE.md`
  (RESTACT_LIFECYCLE_HOOKS + the data_plane + script-list references), `scripts/lifecycle-test.sh` header.
- [x] **C4.4** No code change — `fire_hook` already runs as the registrant through `invoke_core`, so the
  C1/C2-fixed `object` capability bounds the hook to the REGISTRANT's authority (it can never read/write
  what the registrant couldn't; the writer's identity is payload-only).
- [x] **C4.5** Added `lifecycle_hook_runs_as_registrant_not_caller`: bob owns a write-gated `hooklog`
  and registers an `onCreate` hook; alice triggers it; the hook still writes bob's hooklog (proving it
  ran as bob — caller authority would be denied), with alice's subject in the payload as info only.

## Phase 5 — Anonymous isolation + idempotency (M3 + M4)

- [x] **M3.1** `invoke_action` ignores the Idempotency-Key for an anonymous caller (no stable identity →
  no replay), so anonymous B can't replay/skip A's action. Tests:
  `idempotency_key_ignored_for_anonymous` + conformance/spike updates.
- [x] **M3.2** Async-op ids are `op-<counter>-<128-bit random base64>` (`getrandom`, `random_op_suffix`)
  — unguessable, so a sequential id can't enumerate another caller's ops. Test:
  `async_op_id_is_unguessable_and_owner_scoped`.
- [x] **M3.3** Require auth for mutations once auth is configured (`AppState::auth_configured` +
  `deny_anonymous_mutation`): anonymous deploy / `:verb` management write / data-plane write → `401`;
  reads + public action INVOCATION stay open (execute-policy-gated). Test:
  `anonymous_mutations_blocked_when_auth_configured`; conformance default client now authenticates.
- [x] **M4.1** Idempotency single-flight: the cache holds `IdemEntry::Pending`/`Done`; a concurrent
  same-key request gets `409`, a completed one replays, and a failed action releases the `Pending`
  claim so a retry can run.

## Phase 6 — Spec catch-up + conformance (M6/M7/M12/M13/M14/M18)

- [x] **M6.1** Draft §Events now specifies the **event-publish capability** (gated, function-purity,
  auto-publish) + §event-sse (SSE on the bare-object GET, read-ACL gated, `Last-Event-ID` replay,
  bounded retention, disableable); subscriptions/schedules stay deferred.
- [x] **M6.2** §taxonomy now specifies **GET-function input** (`?input=`, body-wins, `query-input`
  token, part of the cache key) + an anonymous-idempotency note (M3).
- [x] **M7.1** New §deployment normatively specifies the deployment profile (kind, call-graph edges +
  kinds, limits, per-capability grants, `produces`) reflected in discovery + `meta`; the reference
  query-param upload is named as the reference profile, and a server MUST document a profile expressing
  every declaration.
- [~] **M7.2** Deferred to M18 (conformance `fixture()` probe-and-skip + skippable setup).
- [x] **M12.1** §Discovery now says a conformant server **MUST** publish the document (aligned with
  §Conformance).
- [x] **M12.2** §Discovery specifies the **minimal normative shape** (`service.features`/`consistency`/
  `limits` + `verbs[].route`/`kind`/`binding`/`capabilities`/`callGraph`/`limits`), full schema in the
  OpenAPI extension.
- [x] **M12.3** §IANA adds a **"REST/ACT Feature Tokens"** registry (seeded with all 17 tokens) + a
  **"REST/ACT Error Codes"** registry; the §Errors table gained `forbidden-side-effect`,
  `invalid-call-graph`, `unauthorized`, `object-too-large`, `not-found`.
- [x] **M13.1–M13.4** §Authorization now gives the matcher→claim binding (`roles`/`groups`/`scope`/
  scalar claim), the exact simple→canonical expansion (one allow-rule per action, OR-list), and the
  deny-free-subset advertisement rule (reject `deny` with `400` + advertise).
- [x] **M14.1** New normative §appendix-wit publishes the `rest-act:plugin` package (interfaces +
  worlds) bound to feature tokens.
- [x] **M14.2** §wit-contract defines the additive-evolution policy + pre-upload incompatibility
  detection (a server advertises granted interfaces; an unsupported import is rejected `403` at upload,
  never a silent link failure).
- [~] **M18.1** Added `AUTHZ/OBJPOL-ENFORCE` (object-policy *enforcement*: non-owner 404 on a
  `$policy.read:[owner]` object). `caller-identity` is covered by host tests
  (`caller_identity_wasm_tier`/`js`/`py`); the accessor-dispatch + `object-binding` gate/cascade
  behavioral conformance checks remain a gap (covered by `accessor-test.sh`/`object-binding-test.sh`,
  now both in CI).
- [x] **M18.2** The authz checks (`AUTHZ/OWNER-01`/`ANON-401`/`OTHER-403`/`OBJPOL-ENFORCE` + runs-as-
  caller) run in the default conformance run — `conformance-test.sh` always provides the tokens; the
  default client authenticates.
- [x] **M18.3** `persistence-test.sh`, `quota-test.sh`, `isolation-test.sh` added to CI (`ci.yml`
  suites job) and `make suites`.
- [x] **M18.4** Added `sse_delivers_replay_and_honors_last_event_id`: reads the (non-closing) SSE data stream with a per-frame timeout, asserting full replay delivers both retained events AND a `Last-Event-ID` of the first event's seq replays only the later one (gap replay). Host 251.

---

## Remaining Major findings (not in the suggested order)

- [x] **M5** *(moo-demo)*: SSE subscriptions now capped (`sse_limiter`, `RESTACT_MAX_SSE_STREAMS`, 503
  past the cap) with a max stream lifetime (`take_until` + `RESTACT_SSE_MAX_SECS`); the kill-switch is
  complete — the SSE branch (`events_enabled()`) **and** the guest `event.publish` (`ctx.events_enabled`
  no-op) are gated on the same flag that omits the discovery token + auto-publish. Test:
  `sse_endpoint_inert_when_events_disabled`; CLAUDE.md documents the 3 env vars.
- [x] **M8** Resolved via M7's normative deployment profile + a §verb-properties clarification:
  `PUT :verb/code` **replaces** an existing verb's code; **creating** a verb needs the full declaration
  (kind/calls/limits/grants/produces, §deployment), so a server MAY reject a bare create-PUT (`404`) or
  default the rest — and MUST document which (the reference rejects).
- [x] **M9** §Object-data now documents `PUT` as **create-or-update** (a server MAY full-replace OR
  member-wise merge/upsert — the reference merges; MUST document which), and `PATCH`/`POST` member
  semantics on a bare object as OPTIONAL (`405` if unsupported, use an accessor or `PUT`) — aligning
  the draft with the reference + the suite's 405 mandate.
- [x] **M10** §Representations reconciled: system fields are **OPTIONAL** (a minimal server may return
  only user-data members; the impl's bare `application/json` map is conformant), the media type may be
  `application/restact+json` or `application/json`, and the self-contradiction is fixed (user data is
  `$`-free; system fields, when surfaced, are `$`-prefixed; `$policy`/`$owner` are never in the body).
- [x] **M11** The safety-critical direction is enforced (C2: a function may declare only function
  edges, at deploy + runtime), and discovery now renders a **function caller's edges as `function`**
  (even to an undeployed callee — the old default-`action` made the descriptor schema-invalid). Test:
  `function_call_graph_edges_are_function_kind`. (Full per-edge-kind *persistence* so an ACTION
  distinguishes action-vs-function edges to undeployed callees is a residual; action edges synthesize
  from the callee's current kind.)
- [x] **M15** §Async Operations now specifies election (`Prefer: respond-async` {{RFC7240}} +
  server-elected `asyncOperation`), the resource fields/states (`done`/`result`/`error`/`metadata`),
  DELETE-cancel→200, **owner-scoping** (non-owner/expired → 404, opaque+unguessable id), and bounded
  retention.
- [x] **M16** The unauthenticated discovery document now **redacts owner-sensitive fields**
  (`verb_descriptor_redacted`): each property's `default` value (may hold a secret) and read/write
  `acl` tokens (recon) are stripped; the read-gated `:meta` channel keeps full detail. Test:
  `discovery_redacts_property_defaults_and_acls`. (Per-caller verb filtering left as a further
  hardening.)
- [x] **M17** Spec: §Addressing reserved-name list now includes `set` + reserves `on*` for hooks (and
  clarifies the names are reserved FOR accessors/hooks, not banned for them), adds a `pattern-name`
  ABNF + the `{id}`-vs-`%7Bid%7D` parse-before-decode rule (no shadowing). Code: `validate_verb_name`
  rejects an out-of-grammar verb name (`[a-z][a-zA-Z0-9]*`) at deploy (`400`), in both deploy paths.
  Test: `deploy_rejects_invalid_verb_name`.

---

## Moderate findings (~30)

### Auth / authz edges
- [x] **MOD-A1** OIDC now fails CLOSED: a real OIDC-token verification failure (bad sig / expired /
  wrong aud / unknown kid / JWKS down — any non-benign `OidcError`) returns `401`, not a silent
  fall-through to anonymous; only "wasn't an OIDC token" falls through so HS256 can try it. Verified by
  oidc-test ("invalid tokens all fail closed").
- [x] **MOD-A2** Startup WARNS when the trusted forwarded-identity header is configured ALONGSIDE OIDC
  (the unsigned header is consulted first and silently overrides the verified OIDC token — only safe
  behind a sole-ingress proxy). The pre-existing single-header warning stays. (Source-IP/secret binding
  of the trusted header is a larger feature, noted.)
- [x] **MOD-A3** `persist_object_data` now re-checks `final` UNDER THE LOCK on the fresh reload: a
  racing `object.set` to a `final` property already set by the winner is dropped (the snapshot check
  was stale), matching the data plane. (Instance-scope; the rarer shared-scope race is noted.)
- [x] **MOD-A4** §data-properties now states the per-property `acl` defines exactly `read`/`write` in this version; finer actions (manage/code-vs-value) are reserved and an unknown action is rejected (400), matching the impl. (Implementing more actions is future work.)

### Concurrency / consistency
- [x] **MOD-C1** Documented as a SOFT cumulative cap with bounded overshoot (committed): admission is
  check-then-debit, so concurrent in-flight requests for a tenant can each pass before debits land,
  overshooting by ≤`RESTACT_MAX_INFLIGHT` before the breaker fail-closes — acceptable for a lifetime-
  cumulative quota (a tenant can't run away, only briefly exceed). The `quota.rs` module doc states
  this; pair with the in-flight cap to bound the window. An exact cap would need a hot-path reservation.
- [x] **MOD-C2** Verified METERED on both backends (the report's "isolated charges no one" does not hold for the current code): a hook fires from the data-write path (`on_object_write`/`on_object_delete`), which runs IN THE HOST PROCESS even under isolation — `ProcessExecutor::object_put`/`_delete` delegate to the inner `WasmtimeExecutor`, so `fire_hook` runs in-process and debits THIS `ctx.quotas`, the same ledger `ProcessExecutor` enforces (its quota methods delegate to `self.inner`). Made explicit with a code comment at the debit site.
- [x] **MOD-C3** A data-plane DELETE now honors `If-Match` (`412` on a stale tag, computed over the caller-readable representation like GET), instead of silently ignoring it. Test: `conditional_delete_honors_if_match`. (Conditional ACTION invocation applies to the bound object only — specified in MOD-S2.)
- [x] **MOD-C4** Resolved by the consistency model: §consistency-txn now states the `conditional` level's If-Match is BEST-EFFORT (the check + write are not one atomic CAS, so concurrent writers can both pass → last-writer-wins); a guaranteed atomic CAS requires the `transactional` level. The impl honestly advertises `conditional` (matching the in-code comment).

### DoS / resource hardening
- [x] **MOD-D1** Every deploy (wasm OR source) is now metered against the per-tenant quota —
  pre-checked (over-quota → 429 before the validate/compile work) and debited `DEPLOY_FUEL` on success
  (was source-only). So a tenant with a quota can't deploy unlimited verbs (denial-of-wallet / disk
  exhaustion); inert without a configured quota. quota-test asserts wasm-deploy-over-quota → 429 (7/7).
  **Follow-up (review-2):** the `PUT :verb/code` **wasm**-replace path was still `!is_wasm`-guarded
  (recompiles + writes a new blob unmetered); now metered/debited like the source path and `POST
  /v1/modules` (`management.rs`).
- [x] **MOD-D2** `table_growing` is bounded at `MAX_TABLE_ELEMENTS` (100k); `memory_growing` was
  already bounded. The `ResourceLimiter` is consulted on every grow, so the on-demand allocator
  fallback is covered too — a malicious `table.grow` can no longer exhaust host memory.
- [x] **MOD-D3** `object_shape` now caps direct-child enumeration at `MAX_SHAPE_CHILDREN` (10k), with
  the `take` BEFORE the per-child `read_object`, so the store I/O is bounded to ≤10k reads per call
  regardless of match rate. A host call isn't interrupted by the epoch mid-call, so this closes the
  unmetered I/O amplification (cheap guest call → O(children) host reads). `wall_ms` is also now
  ceiling-clamped (M1).

### Error / header / status correctness
- [x] **MOD-E1** The `:code` If-Match failure now returns `412` paired with `precondition-failed`
  (registered in `restact_status` + the draft §Errors table), not the 409-mapped `conflict`. Test:
  `put_code_preconditions_and_validation`.
- [x] **MOD-E2** `problem()` adds `WWW-Authenticate: Bearer` to every `401` (RFC 9110/6750). Test:
  `auth_invalid_token_is_401`.
- [x] **MOD-E3** §Representations now states a user-data member value is a UTF-8 STRING in this version (matching the set/set-at encoding); richer JSON types are reserved and a server MAY reject a non-string write with 422, aligning the draft with the impl.
- [x] **MOD-E4** OPTIONS on `:verb/props` now reports `GET, PUT, OPTIONS` instead of 404 (props is a GET/PUT property like code/policy/meta). Test: `put_code_preconditions_and_validation` (props OPTIONS).
- [x] **MOD-E5** Resolved in the draft: the §object-listing "always at least one" over-constraint is
  removed — `properties: 0` is allowed ONLY when the caller could read the object directly anyway
  (e.g. an empty object the caller OWNS); a non-owned, fully-unreadable object MUST still be omitted.
  Matches the reference (`object_list.rs`).
- [x] **MOD-E6** Reconciled by M8: `PUT :verb/code` is **replace-only** — it `404`s on a not-yet-
  deployed verb (verified: the `replace_code` `None` arm → `404 not-found`), so no property write ever
  CREATES a verb and there is no path that bypasses the object-binding gate. Creation (and the
  auto-create/strict gate) is solely the deployment profile (`/v1/modules`); the binding invariant
  (verb-owner ⊆ object-owner) is established there and `PUT :code` is gated by the verb's write policy.

### Spec underspecification / logic
- [x] **MOD-S1** A function (GET) response now carries `Cache-Control: private, no-cache` +
  `Vary: Authorization` (so a shared cache can't replay one caller's ACL-/identity-dependent output to
  another), and §taxonomy specifies it (with the ETag-revalidation guidance). Test:
  `function_response_is_privately_cacheable`.
- [x] **MOD-S2** §object-data now states a foreign `set-at` commits at the call and is NOT rolled back on a later trap (only the bound object's buffered writes are atomic with the invocation); an action `If-Match` applies to the bound object only.
- [x] **MOD-S3** Done in M12: the draft §IANA section registers a "REST/ACT Error Codes" registry for the `restact_code` tokens (and the capability/source-language/property registries).
- [x] **MOD-S4** §collections standardized to camelCase pagination (`pageSize`/`pageToken`/`nextPageToken`/`orderBy`/`readMask`/`updateMask`, matching §object-listing + the impl), with `pageToken` opacity/expiry (`400` on a stale token) specified.
- [x] **MOD-S5** §taxonomy idempotency paragraph now specifies (principal, route) key scope, bounded retention + eviction-re-executes, single-flight on a concurrent retry, and the payload-mismatch rule (MAY 422).
- [x] **MOD-S6** Done in the MOD-S batch: §Addressing mandates parse-before-decode (split segments + `:verb` on the RAW path, then percent-decode `%3A`/`%2F` as literals) + case-sensitive name comparison.
- [x] **MOD-S8** §composition now states a cross-server hop starts a fresh budget/stack (so intra-server cycle/depth bounds don't see A→B→A), and a server SHOULD propagate a bounded hop count; full distributed loop/budget propagation deferred.
- [x] **MOD-S9** Covered by C4: under registrant-authority hooks the §events text states a hook can't act with the writer's identity (the exfiltration risk the report raised), so the cross-principal concern is documented.
- [x] **MOD-S10** §Addressing makes the `@` namespace normatively reserved: a server MUST reject (404) a client path with an `@`-prefixed segment (the demonstrated ACL-bypass), removing the "permitted in names" tri-state.
- [x] **MOD-S11** §languages now states that for an interpreted (source-only) verb the capability manifest is the SERVER's record (not statically inspectable from the shared runner), and the server MUST enforce the grant at the host boundary.

### Registries / ADR hygiene
- [x] **MOD-R1** Registry fixes: `rest-act:plugin/event` is now `provisional` (shipped, ADR-0039), and `text/x-rust` is marked `reserved` with a note that server-side compilation is deferred (the SDK compiles client-side to `application/wasm`).
- [x] **MOD-R2** ADR-0035 superseded note done in C4; ADR-0012 now carries an amendment note that ADR-0031 reversed its dispatch-default (opt-in → on-by-default, justified by the accessor-kind gate).

### Docs / tests drift
- [x] **MOD-T1** Events/lifecycle/object env vars are documented: a new "Eventing, lifecycle & object
  features" section in docs/configuration.md (RESTACT_DISABLE_EVENTS/DURABLE_EVENTS/MAX_SSE_STREAMS/
  SSE_MAX_SECS/LIFECYCLE_HOOKS/OBJECT_BINDING/ACCESSOR_DISPATCH/ACCESS_LOG, links fixed) +
  RESTACT_DURABLE_EVENTS added to CLAUDE.md (the other 3 landed in M5). **Follow-up (review-2):** the
  remaining undocumented vars are now in configuration.md too — `RESTACT_JS_RUNNER_SHA`,
  `RESTACT_MAX_VERB_FUEL`/`_MEMORY_MB`/`_WALL_MS`, `RESTACT_RENDER_PDF_WASM` — and `docs/http-api.md`
  gained an "Event streams (SSE)" subsection.
- [x] **MOD-T2** development.md §"Against an arbitrary server" now points at the runner BINARY (which honors RESTACT_BASE_URL) instead of the wrapper script (which starts its own localhost host and pins 127.0.0.1), and lists the relevant token/fixture env vars.
- [x] **MOD-T3** Added `durable_log_persists_and_repopulates_on_reopen` (the durable global log round-trips through FsStore, resumes the seq cursor, and repopulates per-topic replay rings) — the clear events.rs gap. (event=deny grant is covered by lifecycle-test's object=deny case + deploy gating; disable suppression by `sse_endpoint_inert_when_events_disabled`.)
- [x] **MOD-T4** The restact-sdk now has an `event` feature (implies `object`) selecting the `plugin-object-event` / `plugin-object-compose-event` worlds, with an ergonomic `publish(topic,name,data)` wrapper + doc-table rows. Builds for host + wasm32-wasip2 across default/event/compose,event; clippy clean.
- [x] **MOD-T5** Event-related code/WIT comments now cite ADR-0039 (the eventing ADR) instead of ADR-0030 (which is object-binding); the SDK-vendored event.wit re-synced. Object-binding ADR-0030 refs preserved.
- [~] **MOD-T6** ADR counts fixed (README + development.md → 0001–0041). Residual: the README/wit-README/
  examples-README feature lists still omit some features (Python tier/events/CORS/accessors/SDK).
  ORIGINAL: README/wit-README/CLAUDE/examples-README stale: README "ADRs 0001–0024" (41 exist),
  omits Python tier/events/CORS/accessors/SDK; wit/README + CLAUDE call `plugin-object-compose` the
  bound superset (now `plugin-object-compose-event`); examples/README documents 5 of 13; conformance
  README stale.
- [x] **MOD-T7** The CORS allow-headers list now includes `last-event-id`, so a browser EventSource can resume a cross-origin SSE stream (the preflight previously blocked the resume header).
- [x] **MOD-T8** `spike-smoke.sh` now sets `JA` unconditionally near the top (was assigned only inside
  the JS/Python runner-gated blocks), so a fresh checkout without either runner no longer aborts under
  `set -u`.
- [x] **MOD-T9** The conformance runner now filters EMPTY `RESTACT_TOKEN_ALICE`/`_BOB` (the harness exports them empty when openssl is absent), so the AUTHZ checks SKIP cleanly instead of running with a `Bearer ` empty token and FAILing.
- [x] **MOD-T10** The `if has_js` block wrapping OPT/HOOK-ONCREATE, OPT/HOOK-NO-FAIL-TRIGGER, OPT/EVENT-PUBLISH now has an `else` that records a SKIP for each on a host without a source runtime, so they appear in the report instead of silently vanishing (consistent with every other gated check).

---

## Minor findings (~25)

- [x] **MIN-1** `FsStore::get_blob` now re-verifies the content address on read (the bytes MUST hash to the key) and refuses a mismatch (InvalidData) — disk corruption/tampering of the untrusted-code TCB (verb component or JS/Python runner) is caught, not executed. Read is off the hot path (compiled component is cached). Tests: `fsstore_get_blob_rejects_corrupt_content_address` + round-trip uses real addresses.
- [~] **MIN-2** Documented at the deadline-computation site: the wall (epoch) deadline is per-frame, so a depth-D tree can take ≤D× the per-frame wall — BOUNDED by MAX_DEPTH (8) × the M1 ceiling-clamped wall (≤30 s), with the outer request timeout (60 s) the real HTTP wall bound. A shared tree deadline (the epoch analog of C3's fuel pool, needing a host-side epoch counter in lockstep with increment_epoch) is the proper fix, tracked as a refinement.
- [x] **MIN-4** `write_atomic` now `sync_all`s the temp file (data durable) BEFORE the rename and best-effort fsyncs the parent directory after, so a crash can't leave a renamed FsStore file pointing at unflushed (zero-length/partial) content.
- [x] **MIN-5** The HS256 bearer scheme is now matched case-insensitively (`eq_ignore_ascii_case`,
  RFC 9110 §11.1), so `BEARER`/`bEaReR` authenticate (OIDC's `extract_bearer` was already correct).
- [x] **MIN-6** A lagging SSE subscriber now gets a `gap` event (with the dropped count) instead of silently losing events, so it knows to reconnect with `Last-Event-ID`; fixed the stale "request-timeout recycles the stream" doc comment too.
- [x] **MIN-7** The data-plane If-Match (PUT + DELETE) now accepts `*` OR a COMMA-LIST of validators
  (RFC 9110 §13.1.1) via a shared `if_match_satisfied` (committed), consistent with the management
  `:code` path which already handled both (was single-exact-tag only).
- [~] **MIN-8** `201` module-upload now carries `Location` (the verb's path); `problem()` adds an
  advisory `Retry-After` to every `429`/`408`. Test: `deploy_location_and_budget_retry_after_headers`.
  (The `405` `Allow` header is context-dependent — OPTIONS already reports methods; a residual on the
  method-mismatch 405.)
- [x] **MIN-9** `colon_verb` returns empty for a path with no verb (a bare-object data-plane/listing error), so `restact_verb` no longer echoes a non-verb object path (draft §Errors: "the path from the colon onward").
- [x] **MIN-10** `GET :verb/code` on an INHERITED verb now adds `Content-Location: /v1/<defining-route>/code` (new `Executor::resolve_defining_route` via `registry.resolve_def`), per draft §verb-properties. Test: `inherited_code_read_names_defining_object`.
- [x] **MIN-11** Discovery world taxonomy now reports the `event` worlds (`plugin-object-event` / `plugin-object-compose-event`) when a verb is granted the event capability, instead of dropping the `-event` suffix.
- [x] **MIN-12** Added `object_query_filter_and_read_mask` unit test (`filter=` keeps the matching object, `read_mask=` projects the named property into `values`, malformed `filter` → 400) — the object-query (ADR-0038) was conformance-only.
- [x] **MIN-13** conformance `truncate()` backs off to the nearest char boundary ≤160 before slicing, so a multi-byte UTF-8 char in an error body can't panic the runner.
- [x] **MIN-14** Added a `check_json` helper (python3 bool-expr over the parsed JSON, skips where python3 is absent) and scoped the weak whole-document `who:me world is plugin-identity` check to the who:me ENTRY specifically (was a doc-wide substring that any identity-world verb would satisfy). spike-smoke 290 green.
- [x] **MIN-15** `quota-test.sh` now fails loudly (exit 2 + log dump) if the host never came up after the readiness loop, instead of running every assertion against a dead host (matching conformance-test.sh).
- [x] **MIN-16** The hardcoded `stable-aarch64-apple-darwin` rustup path in all 10 scripts → a portable `stable-*/bin` glob (any host triple), so the toolchain-bin convenience works on Linux/other arches too.
- [x] **MIN-17** auth-test.sh now exercises the `scope:`/`claim:<k>=<v>`/`sub:` matchers (match + non-match → 403) alongside the existing `role:`/`group:`, covering the full canonical vocabulary. auth-test 45/45.
- [x] **MIN-18** The stale "~77 assertions" spike-smoke count → "~290" in CLAUDE.md/Makefile/
  development.md. (DEFERRED.md `~84` seed is a separate stale note.)
- [~] **MIN-19** Fixed the headline cross-ref bug — the broken `({#consistency})` inline anchor →
  `({{consistency-txn}})` (+ swept for other misused `({#...})` refs: none) — and the README/development
  ADR counts (MOD-T6). Residual editorial nits (MOO-lineage target, concepts.md empty-segment rule,
  appendix §Limits defaults, OPTIONS-reports-properties wording, a §Security CORS paragraph) remain.

---

## Review-2 — deficiencies found re-verifying the remediation (2026-06-10)

A second adversarial pass over the commits above (six parallel reviewers + hand-checks) found a few
fixes that were marked done/`[verified]` but were only partial, plus newly-introduced regressions.
All fixed:

- [x] **C3 (was `[verified]`, actually PARTIAL)** The boundary-debit only reconciled fuel a frame
  burned BEFORE it composed; a `compose(child); burn(B)` chain debited ~0 at the boundary, so a
  depth-8 tree could still burn ~8× the budget and under-count the quota (`saturating_sub`). Replaced
  with **reserve-on-entry + refund-on-exit + lend/reclaim at the compose boundary** (`reserve_fuel`/
  `refund_fuel`/`compose_invoke_trampoline`): every frame draws its slice from the one pool and the
  trampoline lends the suspended parent's unburned fuel to the pool (zeroing the parent so it can't be
  double-spent) then reclaims it. The tree is now bounded for EVERY burn/compose ordering and
  `run_tree`'s `budget - pool` is exact. New `callburn` demo command + a second assertion in
  `composition_shares_one_fuel_budget_across_frames` (compose-before-burn must fail, not overspend).
- [x] **M18.4 (was DEFICIENT — flaky)** `events_enabled()` was read from process env per request, so
  `sse_endpoint_inert_when_events_disabled` (which `set_var`'d `RESTACT_DISABLE_EVENTS`) raced the
  replay test under cargo's parallel runner. Captured the flag in `AppState.events_enabled` at
  construction; the kill-switch test uses a new `fresh_state_no_events()` helper with NO env mutation.
- [x] **M4 (was PARTIAL)** The `Pending` idempotency claim leaked if the request future was dropped
  (timeout/disconnect) → retries wedged at 409. Added an RAII `IdemClaim` guard that releases the
  claim on Drop unless committed.
- [x] **MOD-C5 (was PARTIAL — regression)** `start_async` registered `done=false` before acquiring a
  wasm permit, so a flood of slow async actions grew the non-evictable operations table without bound.
  Added `BoundedMap::count_non_evictable`; `start_async` refuses (`503`) when the table is saturated
  with in-flight ops (check+insert under one lock). Fixed the wrong "wasm limiter bounds in-flight
  ops" invariant comment. Unit test `count_non_evictable_tracks_in_flight_entries`.
- [x] **MOD-C2 (was DEFICIENT — comment lied)** The metering comment claimed hooks are charged under
  isolation "too"; true only for data-plane-triggered hooks (delegated in-host). A capability-write-
  triggered hook under `RESTACT_ISOLATION=process` runs in the worker (ephemeral quota), so it is NOT
  charged to the registrant — corrected the comment + CLAUDE.md to state this known residual honestly
  (bounded by the worker wall-clock; a denial-of-wallet under-count, not a DoS).
- [x] **M2 (was PARTIAL)** `is_sse_subscribe` exemption now also requires `events_enabled()` (a
  disabled-events `text/event-stream` GET falls through to accessor/data-plane and must stay bounded);
  the data-plane op (which can fire hook wasm) now runs through `run_wasm_blocking` so the hook wasm is
  bounded by `RESTACT_MAX_WASM_INFLIGHT`.
- [x] **MOD-D1 (was PARTIAL)** Metered the `PUT :verb/code` **wasm**-replace path (was `!is_wasm`-only).
- [x] **C1 residual** `persist_object_data` now re-checks the object's CURRENT `$policy.write` for an
  UNDECLARED write under the lock (narrowing the buffered-path TOCTOU to match the atomic data plane).
- [x] **M3 residual** `auth_configured()` now also counts a configured trusted forwarded-identity
  header, so a trusted-header-only deployment denies anonymous owner-gated mutation.
- [x] **MOD-S10 (was DEFICIENT)** `is_addressable_object_path` rejects ANY `@`-prefixed segment (was
  leading-only); the draft's status language aligned to the impl's `400` (a server MAY use `404`).
- [x] **MOD-S6 (was DEFICIENT)** The draft mandated parse-before-decode but the reference decodes-then-
  splits; softened §Addressing to allow both orders (authz applies to the resolved target either way),
  describing the reference's actual behavior — rather than a deep, risky routing rewrite.
- [x] **M7 / M12 / M14 (were PARTIAL)** Corrected the reference deployment-profile param names
  (`verb`/`mem_mb`/`wall_ms`/named grant flags); added the 4 advertised-but-unregistered feature
  tokens (`data-properties`/`object-data-access`/`object-query`/`object-policy-read`) + the missing
  error-code rows (`method-not-allowed`/`object-binding`/`invalid-filter`/`invalid-component`/
  `invalid-source`) to the IANA registries; fixed the appendix WIT world list to match the frozen
  `wit/` (`plugin` is host-only; identity rides the object/identity worlds; `-event` extends only the
  two object worlds).
- [x] **MOD-T5 / MOD-T6 (overclaimed)** Swept the 11 lingering event/hook `ADR-0030`→`ADR-0039` refs
  (incl. all of `conformance/`); fixed the stale `plugin-object-compose` "superset the host binds"
  claim in `wit/README.md` + `CLAUDE.md` (it's `plugin-object-compose-event`) and added the event
  worlds to the wit/README table; CI now compiles the SDK `event`/`compose,event` combos.

---

## Cross-cutting themes (keep in mind throughout)

1. The `object` capability is the heart of REST/ACT and the weakest link — make it literally call the
   same enforcement core as the data plane (C1/C2 fix; also closes the C4 hook confused-deputy path).
2. Function purity is asserted but not enforced (C2) — GET caching cannot be safely enabled until the
   kind is threaded through composition + write capabilities.
3. The spec has fallen ~a year behind the implementation — biggest *adoption* risk, distinct from the
   security bugs (Phase 6).
4. Default-open + "anonymous is one principal" is a recurring footgun (M3) across idempotency, async
   ops, ownership, listing.
5. Resource metering has systematic "after the fact" gaps (C3 + quota check-then-act + uncapped
   uploader limits + unmetered deploys + untracked host I/O) — together they weaken the
   denial-of-wallet story.
