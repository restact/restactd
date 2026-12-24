---
status: accepted
amends: [29, 147]
summary: >-
  A verb may be implemented by a trusted host-registered Rust function (a native verb) that participates in resolution, run-as-caller, quota, composition and dispatch like any verb, and that an upload at a more specific route shadows only when the embedder opts that native in. restactd is also a library: HostBuilder registers native verbs and custom routes.
---
# ADR-0052 — Native (host-implemented) verbs + the host embedding API (the extension SDK)

Amended by [ADR-0221](0221-site-checks.md): `HostBuilder` also registers site checks and preparations, and while any is registered a native verb
cannot raise `result-refused` on its own word.

Amended by [ADR-0196](0196-lent-authority-runs-only-owner-written-code.md): a native verb is exempt from the lent-authority writer check; an upload that shadows one is not.


## Context

Every verb today is an **untrusted upload** — a wasip2 component, or interpreted JavaScript/Python
source run by a shared runner (ADR-0024/0025). That is the right default for the day-one threat model
(ADR-0003). What it does not provide is a way for the **embedding platform** to expose *its own*
functionality as verbs.

The motivating shape is
**safe extensibility**: a host application — an ActivityPub server, a Salesforce-style CRM, a social
platform letting users shape their own feed — embeds REST:ACT so its *own users and third parties*
can extend it with untrusted code that runs against the platform's data, scoped per user. For that to
work the platform's primitives must be **addressable as verbs** so untrusted verbs can `compose` them
under run-as-caller + attenuation:

- a `feed:candidates` that returns the caller's raw timeline items (a cross-object query),
- an `index:query` over a real search index,
- federation/signing primitives,
- accessor verbs (`users/{id}:get`, `:list`) that render protocol representations.

None of these can be a sandboxed wasm verb: they need host-level power (efficient queries, crypto, an
HTTP client, native state) that the `object` capability deliberately does not expose. They are the
platform's **trusted** code. Two things are missing in the core:

1. **A verb whose implementation is a host function** — resolved and invoked like any verb
   (`compose`, the data plane, accessor dispatch, hooks, schedules), under the same run-as-caller /
   ACL / quota / attenuation machinery, but backed by Rust rather than uploaded content.
2. **An embedding seam.** the host was only a *binary*; an embedding application needs REST:ACT as a
   *library* it can register extensions into (native verbs, custom routes) — not a fork of `host/src/`.

This is the **inbound** half of the extensibility story (the platform exposing itself); the outbound
half is [ADR-0094](0094-mediated-outbound-call.md)'s `RouteContext::mediated_call`. It is the prerequisite that turns
REST:ACT from "a server you upload verbs to" into "a substrate you embed to make *your* product
programmable."

## Decision

Add a **native verb implementation kind** and a **host embedding API** ("the extension SDK").

### 1. Native verbs

A verb may be implemented by a **host-registered Rust function** instead of uploaded content. It is a
new value on the existing implementation axis (alongside `wasm` component and `source`-language), not
a new *invocation* kind — a native verb is still a `function` or an `action` and obeys purity (C2)
exactly as a wasm verb does. It is **invisible to the protocol**: a caller or a `compose` edge cannot
tell a native verb from a wasm one (its descriptor carries `sourceMediaType: application/x-native`),
and **`world.wit` (frozen `rest-act:plugin@0.1.0`) is untouched** — native dispatch is entirely
host-side. `DeployedVerb.native` marks it; `invoke_core` branches to `invoke_native` inside the same
execute-check / run-as-caller / quota / budget envelope, burning no fuel.

It participates in *everything* a verb does, through the **same** machinery:

- **Resolution** — registered in `registry.rs` at a `(path-pattern, verb)` key with a `Binding`
  (Entity `{id}` / Collection / Unbound), resolved by the same ancestor walk, with precedence key
  `(leftmost-literal order, is_uploaded)`; carries a `Policy`
  (execute/read/write), an `$owner` (the platform), `produces`/consumes, and declared properties.
- **Invocation** — `invoke_core` branches on the implementation: native → call the host fn; else the
  wasm/source path. The **execute-policy check, run-as-caller principal, quota debit, and shared
  compose budget/attenuation are applied identically** before/around the call.
- **Composition** — reachable from another verb's `compose.invoke` (subject to `allowed_calls` and the
  attenuated, boundary-debited shared budget of ADR-0022), and may itself `compose` others.
- **Dispatch surfaces** — usable as an **accessor** (`:get`/`:list`/`:set`/…, ADR-0031/0037), a
  **lifecycle hook** (`onCreate`/`onChange`/`onDelete`, ADR-0039), and a **schedule/subscription**
  target (ADR-0045), with no special-casing.

### 2. The trusted host context (`NativeCtx`)

The host fn receives a `NativeCtx` — the *trusted* analogue of the capabilities a wasm verb gets,
richer because native code is part of the TCB: the **runs-as-caller `Principal`**, the input payload,
the bound object path + `{id}`, **scoped Store/registry data access** (read/write/list/**query** —
broader than the per-object `object` capability, which is how `feed:candidates` materialises a
timeline), `compose(verb, input)`, `publish(topic, name, data)`, request context (headers/method/
Accept), and the quota/limits handle. It is built on the existing `ExecCtx`/`HostState` plumbing (it reuses the exact `object`/`compose`/`event`/`identity` capability logic, one implementation) and adds the ordered ACL-filtered `query`, binary `get_bytes` and `Accept` negotiation ([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)), so native verbs inherit the same deadlock-safe snapshot+merge write
lifecycle (ADR-0023) and never hold a `Store` lock across a `compose`.

### 3. The embedding API (Phase 2/3)

The library boundary and `HostBuilder` are "Phase 3" and the custom-route hook "Phase 2" in the code's citations.

The `host` crate is both a library (`restactd`) and the thin `restactd` binary
(`main.rs` calls `restactd::run_default()`). An external crate depends on `restactd`, builds a `HostBuilder` and calls `restactd::run(builder)`. A shared `configure_host()` is consumed by BOTH the parent and the process-isolation worker (`run_worker`, the same binary), so native verbs resolve identically in every process. The curated public surface re-exports `HostBuilder`, `RouteContext`/`RouteResponse`/`RouteHandler`, `NativeCtx`, `NativeVerbSpec`, `VerbKind`, `Policy` and `Principal`, and is a churnable `0.x`. (Amended 2026-11-05, #845: `Executor` and `ExecutorReaders` are crate-private; `Executor` is outside the embedding surface. The fallible `RouteExecutor` methods (`object_put`, `object_put_blob`, `object_get_blob`, `invoke`) return the public `InvocationError`, carrying the code and detail the HTTP plane answers with; `object_put` and `object_put_blob` refuse a non-addressable path `invalid-input`, as the data plane does. `cli::*` and `telemetry::{enter_worker_root, WorkerRootGuard}` are `#[doc(hidden)]`: they are `pub` only for the binary and the worker. Amended 2026-11-10, #1287: `RouteExecutor` writes and `invoke` bill the call and fuel quotas to the principal the embedder passes, under the data plane's rules and with no new exemption (amended by ADR-0152: stored blob bytes are charged by the store to the row's `$owner`, not to that principal), while the in-flight slot stays with the requester (ADR-0144 D1); `RouteContext::caller()` returns the host-verified caller to pass.) `HostBuilder` has four registration methods, all additive and chainable:

- `register_native_verb(spec)` generalizes `bootstrap.rs`; the only new part is that the implementation is a host fn rather than a built artifact.
- `register_route(method, path, handler)` (Phase 2) mounts non-`/v1` surfaces (WebFinger, ActivityPub actor/inbox) beside the API. The handler is a synchronous `Fn(RouteContext) -> RouteResponse` run on the blocking pool, with a `RouteExecutor` handle plus the request method/path/query/headers/body. Routes are mounted only in the parent's router, a `RouteContext::caller()` accessor returns the host-verified caller (anonymous with no credential), and a `(path, method)` collision panics at build time. Auth resolution is the handler's own concern once the host has authenticated the request (amended 2026-10-21, restact#419 and restact#199: a request that presents a credential which fails verification is answered `401` before the handler runs, a request with none runs as anonymous, and a route at or under `/v1` makes the host refuse to start), with one further exception: `custom_route_handler` resolves the principal once for `RouteContext::mediated_call` and never from `RouteContext.headers` ([ADR-0094](0094-mediated-outbound-call.md) A1).
- The reference host serves no website, so an embedder's `/` and every other non-`/v1` path are free custom-route territory ([ADR-0194](0194-no-builtin-site.md)).
- `reserve_subject_prefix(prefix)` reserves a subject namespace for the embedder's own HS256 principals: an OIDC or trusted-header subject starting with it, or containing `:`, is refused `401` ([ADR-0121](0121-reserved-external-subjects.md); amended 2026-10-22).

The stock `restactd` binary is the default no-extensions consumer (plus `RESTACT_DEMO_NATIVE`). An embedding application is its **own crate**, extracted out-of-tree.

### Sub-decisions worth recording

1. **Native verbs are TRUSTED (TCB), not a sandbox escape for uploads.** The embedding API is an
   **operator/platform** surface compiled into the embedding binary — there is no upload path to a
   native verb. The security boundary stays the wasm/source sandbox for untrusted code; native verbs
   are how the platform *deliberately* exposes scoped slices of itself. A native verb *can* bypass an
   ACL (it is trusted) — the **recommended pattern is to honor run-as-caller + ACLs** so user-facing
   native verbs (`feed:candidates`) stay per-user scoped by construction, exactly as the data plane
   does. That choice — and its consequences — is the platform's responsibility.
2. **Native verbs are *defaults* that an upload may shadow only where the embedder allows it.** A native
   verb registers as a lower-precedence default at its `(pattern, verb)` key; resolution tries an
   uploaded verb at the same pattern first and the native as fallback. This is the crux of "users shape
   their experience": the platform ships a native `users/{id}/timeline:list` default, and a user's
   uploaded `timeline:list` at a more specific route replaces it for their own object — while the
   platform's *protocol-compliance* surface (the actor doc/outbox other servers fetch) stays native and
   is simply *not* exposed as an overridable accessor.

   **Amended 2026-12-08 (Chris's ruling on #1972; parity with restact-js ADR 0040 sections 9 and 10).**
   Shadowing is refused by default, in two forms, with a per-verb opt-in:
   - *A write at the native's own key* (same pattern and name) is refused `403` `forbidden` with the
     fixed detail "the verb at this route is provided by the server and cannot be written", whatever the
     native's `write` policy or opt-in. It covers `POST /v1/modules`, `PUT :verb/code`,
     `DELETE :verb/code`, `PUT :verb/policy`, `PUT :verb/props` and `POST :verb/rollback`, and reads only
     the route and the registry. This removes ADR-0060 D1's path where a replacement at a native key
     passed the native's `write` policy. At its exact key the native is the definition (parity with
     restact-js ADR 0040 section 3): a stored record there that predates the registration is dormant. It
     is never resolved, listed in discovery or `/openapi.json`, or served (`:verb/history`, `code`,
     `meta`, `policy` and `props` answer as the native), and no verb-management write reaches it, the
     owner's `DELETE` included. Other paths do touch it, because they act on the stored record, not the
     definition: an admin reown, the coupled `DELETE` cascade and `POST /admin/reset`, which wipes it
     with the rest of the stored state. It becomes live again when the host stops registering the native.
     It still counts toward `RESTACT_QUOTA_VERBS`, which counts stored records, and its property
     declarations stay in property resolution (`resolve_property`, `effective_properties`,
     `declarations_named_under`, `property_conflict`), so registering a native never loosens the ACL of
     a property the record declared; the native still wins a same-name tie. This matches the multi-node
     check over stored siblings.
   - *A reset keeps the natives.* `POST /admin/reset` clears the uploaded entries of the registry and
     leaves the natives, which are registrations of the host and not stored state, so a native's key and
     its shadowing refusals hold after a reset.
   - *A more specific definition* (same verb name, agreeing with the native segment by segment, each pair
     equal or either `{id}`, and either deeper than the native or of the same depth with the literal
     where the native has `{id}` at the first differing segment) is refused `403` `forbidden`, "a
     server-provided verb covers this route", through `POST /v1/modules`, `PUT :verb/code`,
     `POST :verb/rollback` and a `PUT :verb/policy` at a route with no definition of its own (it creates one,
     ADR-0108 D11; a registry-only check, so a multi-node host whose registry lags a peer's upload refuses
     it, failing closed), unless the
     native was registered with `NativeVerbSpec::shadow(Shadow::Allow)`. `Shadow::Deny` is the default
     and `Shadow` is exported from the crate root. With `Allow` the definition is admitted under every
     other rule and wins where resolution says. A removal, or a policy or props write on a definition that
     already exists, is never refused as a shadow. A stored definition at a more specific route that
     already wins over a `Deny` native when the host starts keeps winning; its owner can remove it but
     not replace it.
   - *Order.* Both refusals follow the existing management order: the anonymous refusal (`401` on an
     authenticated host), the route checks (spelling, length, and the root-scope gate for a root-scope code
     write), then this refusal, before the media type, the body (so a malformed or duplicate-member body at
     a native route is `403`), the quota and every store read. The verb-property refusals run in
     `handle_v1` right after authentication, before the per-principal slot, the plan hop and the wasm
     permit, so they spend no quota and read no store, and ahead of the multi-node refresh. A sub-token and a
     read-only delegated token keep their own refusals, which are decided first. `POST /v1/modules` keeps
     its unknown-parameter `400` ahead of the native `403`; only the `PUT :verb/code` path lost that
     precedence.
   - Neither detail names a native route. The demo's `ctr/{id}:bump` is registered with `Allow`, since
     the demo relies on overriding it; every other native registered by the host itself keeps `Deny`.
   - No discovery token is added: restact-js advertises none for this rule, and a host that registers no
     native verb is unchanged.
3. **Async + process isolation.** Native verbs may be `async` (host I/O — federation). They are
   awaited directly on the async request path, and driven via the **existing blocking-thread bridge**
   when composed from a *suspended* wasm frame (the `compose` import is already a manual host function
   in `build_linker`), so there is no runtime-within-runtime. Because the worker runs the **same
   binary**, native verbs are registered in **both** processes and run wherever the frame lives;
   **parent-only resources** (the live SSE bus, an HTTP connection pool) are
   reached through the **existing capture/callback seams** (events already capture-in-worker /
   republish-in-parent, ADR-0039). Native verbs run **no wasm**, so they consume no *fuel*; they are
   bounded by **wall-time + the per-tenant call/data quota**, not the fuel ceiling.

## Rationale

Reusing the *entire* verb machinery — one resolution path, run-as-caller, ACLs, quota, the shared
attenuated budget — means native and uploaded verbs are uniform to every caller and to `compose`, so
the platform's surface and a user's extension interoperate seamlessly and safely. Keeping native
dispatch host-side leaves the frozen WIT untouched (additive, like every capability before it). And
the library/`HostBuilder` boundary is what makes REST:ACT the *reusable substrate* for safe
extensibility — the embedding platform wraps its extension points instead of forking the host, which
is the whole Salesforce/Facebook-style value proposition. It generalises a pattern that already
exists (`bootstrap.rs` seeds verbs at startup) rather than inventing a new one.

## Consequences

- **`registry.rs`**: the implementation axis gains a `Native` variant carrying a host-fn handle (vs a
  content `hash`); resolution gains the default-vs-override precedence (sub-decision 2).
- **`wasm_exec.rs`/`invoke_core`**: a dispatch branch (native → host fn) inside the same
  execute-check / run-as-caller / quota / budget envelope; a `NativeCtx` built on `ExecCtx`.
- **`executors.rs`**: native verbs run in-process (parent or worker, as the frame dictates); the
  `Executor` seam is unchanged for callers.
- **`host` crate**: a public `lib.rs` (`HostBuilder` + registration traits + re-exported types);
  `run()` and `run_worker` both consume it; `restactd` stays the default no-extensions consumer.
- **Discovery**: a native verb appears as an ordinary verb descriptor with `sourceMediaType: application/x-native`; that grants no protocol semantics and is not required for conformance.
- **Process-isolation parity** is automatic for store-only native verbs (the worker has the code +
  store); parent-only effects ride the existing capture seams.
- **Trust**: native verbs are TCB and operator-only; this ADR adds **no new authority to untrusted
  uploads** — it adds a deliberate, trusted extension point.
- **Conformance** is unaffected (native verbs are protocol-invisible); `scripts/native-test.sh` covers the mechanism on both backends.
- **Out of scope:** an identity-adapter registration hook, and a request-context WIT capability for *uploaded* verbs (native verbs get request context via `NativeCtx`; #231).

## Configuration

Extensions are **compiled into the embedding binary**, not configured at runtime. `RESTACT_DEMO_NATIVE=1` registers demo surfaces on the stock binary: the native verbs `sys:objects`, `sys:query`, `notes/{id}:get`, `ctr/{id}:bump` and the `late/{id}` pair (`:act`, `:mark`) the wall tests drive, the custom route `GET /.well-known/demo-webfinger`, and the credentialed custom route `POST /demo/egress` ([ADR-0094](0094-mediated-outbound-call.md)).

## Amendment (2026-12-08, restactd#1407): a native frame is judged at its wall

Native verbs are bounded by the call's wall like guests, and the wall is computed the same way: a frame arms the lesser of its own `limits.wall_clock_ms` and what the call tree has left, cut to the isolation worker's deadline, through one helper both paths call. A frame that would start after the tree's or worker's deadline never runs.

- The calls that reach the store, the bus, another verb or outside work (`set_at`, `set_value_at`, `set_subject_at`, `remove_at`, `publish`, `compose`, and `block_on`) are refused with the code `timeout` after the wall and take no effect; a future `block_on` is already running at the wall is cut there. The handler sees a value, never a trap, so a handler that swallows the refusal still ends as a timeout. The bound `set`, `set_value`, `set_subject` and `remove` still return `Ok` after the wall: they only write the frame's buffer, which the verdict drops.
- The verdict is taken after the handler returns and before the commit: a success past the wall, or an error after a refusal, is `Timeout` (`504`), and the frame's buffered writes are dropped. (Amended 2026-12-09, restactd#1973: an error past the wall with no refusal is a timeout too; see the amendment of 2026-12-09 on limits a native verb is exempt from.) A composed native child is judged by the same rule, so a late child's buffer is dropped too.
- Native code cannot be stopped, so the `504` goes out when the handler returns, not at the limit (the draft makes the send time a SHOULD and asks the server to document the bound). A handler that never returns is cut by `RESTACT_REQUEST_TIMEOUT_MS`, and under process isolation by the worker kill at `RESTACT_WORKER_TIMEOUT_MS`. Until then the handler holds its blocking thread and in-flight permits.
- Effects that completed inside the wall (a conditional foreign `set-at`, a child's commit, a published event) survive the `504`, on both tiers. I/O a handler does outside `NativeCtx` (not through `block_on`) is not covered.
- An embedder native slower than its `NativeVerbSpec.limits.wall_clock_ms` (2 s by default) now answers `504`; raise the limit if it needs longer.

This brings natives under the rule the original decision already stated ("bounded by wall-time"); no feature token and no change to `wit/`.

## Amendment (2026-12-09, restactd#1973): a native verb does not attest quota or timeout

Accepted by Christopher Byrd, 2026-12-09.

A native verb's refusals are the host's word (ADR-0147), so a native that returned `quota` or `timeout` was answered `429` with `Retry-After` or `504`, though the quota ledger and the request deadline are not machinery it runs.

- **Rule.** A native verb that returns `quota` or `timeout` gets `422` `invalid-input` naming the code, with no `Retry-After` and no other host header, unless the host's own quota or deadline machinery raised that code in the same request tree. A refusal that reached the native through its own composed call, or through the commit of its writes, was raised by the host and keeps its status. A native's wall-clock expiry is the host's, as before. *(Amended 2026-12-21, restactd#2230: `request-in-flight` is treated the same way. Only the claim store knows that another run holds a key. So is `object-binding`, which only a delete's shared body raises ([ADR-0208](0208-verb-side-object-delete.md) D11).)*
- **Every other code stays the host's word.** A native may return any other code, reserved or its own, and it keeps its status and detail.
- **Isolation.** The worker runs the same gate at its root, so an isolated native's forged `quota` is refused in the worker, and the parent reads the status from the code table as for any reply.
- **Spec.** restact/restact#261 proposes the same rule as a SHOULD NOT in the draft; this amendment follows it and does not wait for it. (The limits and discovery followed once the proposal merged; see the next amendment.)

## Amendment (2026-12-09, restactd#1973): limits a native verb is exempt from, and a late native error

Accepted by Christopher Byrd, 2026-12-09: the protocol text (restact/restact#280), and on restactd#1973 the choice to align the host with its rule on late results rather than record the difference.

Follows the "Server-provided verbs" paragraph of [Resource Limits](https://github.com/restact/restact/blob/main/draft-byrd-restact-protocol-00.md#resource-limits-limits) in the protocol draft (restact/restact#280) and the matching sentence on `defaultCapabilities` in its Discovery section.

- **Exempt limits.** A native verb is server code, not code deployed to the server, so the memory and compute limits do not govern it. Its descriptor omits `maxComputeUnits` and `maxMemoryBytes` and keeps `maxDurationSeconds`, the wall it is held to, on every surface that renders a descriptor: the discovery document, `:verb/meta` and `/openapi.json`. `defaultCapabilities` describes deployed verbs and keeps all three. The descriptor still says `sourceMediaType: application/x-native`; the draft defines no member that marks a verb as server-provided.
- **A late error is a timeout.** The verdict of the 2026-12-08 amendment covers any result: a native handler that returns past its wall, with or without a refusal, answers `504` `timeout` and its buffered writes are dropped, since the draft has the server discard any later result. This supersedes the late-error clause of the verdict bullet in the 2026-12-08 amendment ("a native frame is judged at its wall"). The same error inside the wall keeps its code. *(Amended 2026-12-22, restactd#2117: a guest frame follows the same rule; see the amendment of that date.)* The attested-code gate still runs after this verdict, so a late forged `quota` is a `504` too.
- No feature token and no change to `wit/`. A client that reads `maxComputeUnits` or `maxMemoryBytes` from a descriptor already treats them as optional members.

## Amendment (2026-12-22, restactd#2117): a guest's late error is a timeout

Accepted by Christopher Byrd, 2026-12-22.

- **Rule.** An error a guest frame returns past its wall answers `504` `timeout` and its buffered writes are dropped, on both backends, as a late success already did. That covers a compiled verb's error, an uncaught script exception and a host refusal the guest passes on. The draft has the server discard any later result, and the rule is the same for compiled and script verbs.
- **Limits and traps keep their codes.** Running out of fuel or memory, and a trap, are the host's findings about the frame, not a result it returned late. A `memory-limit` or `cpu-budget` that a script runner reports is such a limit too, unless a call of that frame was already refused for the wall. So a script that passes on a composed child's `memory-limit` late keeps the `507`, where a compiled verb that does the same answers `504`.
- **Inside the wall nothing changes.** A caller that catches a composed child's `timeout` before its own wall handles it as any other child error.
- This replaces the sentence of the 2026-12-09 amendment that kept a guest frame's late error code. No feature token and no change to `wit/`.
