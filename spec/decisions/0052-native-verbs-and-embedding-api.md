# ADR-0052 — Native (host-implemented) verbs + the host embedding API (the extension SDK)

- Status: accepted
- Date: 2026-06-20

## Context

Every verb today is an **untrusted upload** — a wasip2 component, or interpreted JavaScript/Python
source run by a shared runner (ADR-0024/0025). That is the right default for the day-one threat model
(ADR-0003). What it does not provide is a way for the **embedding platform** to expose *its own*
functionality as verbs.

The motivating shape (worked through in [`PLUGIN.md`](../../PLUGIN.md) and the ADR-0051 discussion) is
**safe extensibility**: a host application — an ActivityPub server, a Salesforce-style CRM, a social
platform letting users shape their own feed — embeds REST/ACT so its *own users and third parties*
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
2. **An embedding seam.** `restact-host` is a *binary*; an embedding application needs REST/ACT as a
   *library* it can register extensions into (native verbs now; capability providers (ADR-0051),
   custom routes, and an identity adapter later) — not a fork of `host/src/`.

This is the **inbound** half of the extensibility story (the platform exposing itself), complementary
to ADR-0051's **outbound** half (verbs reaching external services). It is the prerequisite that turns
REST/ACT from "a server you upload verbs to" into "a substrate you embed to make *your* product
programmable."

## Decision

Add a **native verb implementation kind** and a **host embedding API** ("the extension SDK").

### 1. Native verbs

A verb may be implemented by a **host-registered Rust function** instead of uploaded content. It is a
new value on the existing implementation axis (alongside `wasm` component and `source`-language), not
a new *invocation* kind — a native verb is still a `function` or an `action` and obeys purity (C2)
exactly as a wasm verb does. It is **invisible to the protocol**: a caller or a `compose` edge cannot
tell a native verb from a wasm one, and **`world.wit` (frozen `rest-act:plugin@0.1.0`) is untouched**
— native dispatch is entirely host-side.

It participates in *everything* a verb does, through the **same** machinery:

- **Resolution** — registered in `registry.rs` at a `(path-pattern, verb)` key with a `Binding`
  (Entity `{id}` / Collection / Unbound), resolved by the same ancestor walk; carries a `Policy`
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
Accept), and the quota/limits handle. It is built on the existing `ExecCtx`/`HostState` plumbing the
data plane and hooks already use, so native verbs inherit the same deadlock-safe snapshot+merge write
lifecycle (ADR-0023) and never hold a `Store` lock across a `compose`.

### 3. The embedding API

The `host` crate gains a public **`lib.rs`** surface — a `HostBuilder` with registration methods
(`register_native_verb(...)` now; `register_route`, `register_provider`, identity-adapter hooks
later) plus the re-exported core types — consumed by **both** the parent (`main`) and the
process-isolation worker (`run_worker`), since both run the same binary. The stock `restact-host`
binary becomes a thin default consumer that registers nothing (behavior unchanged). An embedding
application (e.g. the ActivityPub engine) is its **own crate** depending on `host`, registering its
native verbs through the builder — extracted out-of-tree exactly as the MOO demo was. Native
registration **generalises `bootstrap.rs`** (which already seeds verbs at startup) — the only new part
is that the implementation is a host fn rather than a built artifact.

### Sub-decisions worth recording

1. **Native verbs are TRUSTED (TCB), not a sandbox escape for uploads.** The embedding API is an
   **operator/platform** surface compiled into the embedding binary — there is no upload path to a
   native verb. The security boundary stays the wasm/source sandbox for untrusted code; native verbs
   are how the platform *deliberately* exposes scoped slices of itself. A native verb *can* bypass an
   ACL (it is trusted) — the **recommended pattern is to honor run-as-caller + ACLs** so user-facing
   native verbs (`feed:candidates`) stay per-user scoped by construction, exactly as the data plane
   does. That choice — and its consequences — is the platform's responsibility.
2. **Native verbs are *defaults* that an uploaded verb shadows.** A native verb registers as a
   lower-precedence default at its `(pattern, verb)` key; an uploaded verb deployed at the same key
   **overrides** it (resolution tries the uploaded verb first, the native as fallback). This is the
   crux of "users shape their experience": the platform ships a native `users/{id}/timeline:list`
   default, and a user's uploaded `timeline:list` transparently replaces it for their own object —
   while the platform's *protocol-compliance* surface (the actor doc/outbox other servers fetch)
   stays native and is simply *not* exposed as an overridable accessor.
3. **Async + process isolation.** Native verbs may be `async` (host I/O — federation). They are
   awaited directly on the async request path, and driven via the **existing blocking-thread bridge**
   when composed from a *suspended* wasm frame (the `compose` import is already a manual host function
   in `build_linker`), so there is no runtime-within-runtime. Because the worker runs the **same
   binary**, native verbs are registered in **both** processes and run wherever the frame lives;
   **parent-only resources** (the live SSE bus, an HTTP connection pool, the ADR-0051 broker) are
   reached through the **existing capture/callback seams** (events already capture-in-worker /
   republish-in-parent, ADR-0039). Native verbs run **no wasm**, so they consume no *fuel*; they are
   bounded by **wall-time + the per-tenant call/data quota** (like the capability-call metering of
   ADR-0051), not the fuel ceiling.

## Rationale

Reusing the *entire* verb machinery — one resolution path, run-as-caller, ACLs, quota, the shared
attenuated budget — means native and uploaded verbs are uniform to every caller and to `compose`, so
the platform's surface and a user's extension interoperate seamlessly and safely. Keeping native
dispatch host-side leaves the frozen WIT untouched (additive, like every capability before it). And
the library/`HostBuilder` boundary is what makes REST/ACT the *reusable substrate* for safe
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
  `main`/`run_worker` both consume it; `restact-host` stays the default no-extensions consumer.
- **Discovery**: a native verb appears as an ordinary verb descriptor; an optional
  `"implementation": "native"` field may be surfaced for **operator transparency** but grants no
  protocol semantics and is not required for conformance.
- **Process-isolation parity** is automatic for store-only native verbs (the worker has the code +
  store); parent-only effects ride the existing capture seams.
- **Trust**: native verbs are TCB and operator-only; this ADR adds **no new authority to untrusted
  uploads** — it adds a deliberate, trusted extension point.
- **Conformance** is unaffected (native verbs are protocol-invisible); new host tests cover the
  mechanism on both backends.

### Relationship to ADR-0051

Native verbs are the **inbound** mechanism (the platform exposes its own functionality as composable,
run-as-caller verbs); ADR-0051's capability providers are the **outbound** mechanism (untrusted verbs
reach *external* services through the gated `capability` bridge, scoped/granted). They are
complementary and live in different namespaces (the verb graph vs the capability bridge); a native
verb may itself call a provider internally. Both are trusted host code, but a native verb is *named
and composed like a verb*, whereas a provider is *invoked through the broker*. For the ActivityPub
example, the federation engine is native verbs (this ADR) and needs **no** broker — only a user's
*uploaded* verb reaching an external index/LLM needs ADR-0051.

## Configuration

Extensions are **compiled into the embedding binary**, not configured at runtime; the stock
`restact-host` registers no native verbs, so its behavior is unchanged. One env toggle exists for
testing/demo: `RESTACT_DEMO_NATIVE=1` registers a demo native verb `sys:objects` (lists the caller's
readable object paths via the native `query` capability), so the native-verb path is exercisable
end-to-end without a downstream binary. (A future capability-provider registration surface gets its
config via ADR-0051.)

## Implementation (shipped 2026-06-20)

- **Native verb kind**: `DeployedVerb.native: Option<NativeHandler>` (`registry.rs`); the
  `invoke_native` dispatch branch in `invoke_core` (`wasm_exec.rs`) — shared envelope (function-purity,
  effective-caps, execute-policy, runs-as-owner, cycle/depth, the object-data snapshot via the factored
  `load_object_snapshot`, success-persist), no fuel burned. **Default-vs-override precedence** in the
  registry (`most_specific` composite key `(specificity, is_uploaded)`; `insert`/`remove_exact`
  native-aware) — an uploaded verb shadows a native default, un-deploying re-exposes it.
- **`NativeCtx`** (`wasm_exec/native.rs`) wraps `HostState` to reuse the exact `object` / `compose` /
  `event` / `identity` capability logic (one implementation), and adds `query` (the ordered
  ACL-filtered query, [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)), `get_bytes`
  (binary read, ADR-0053), and `accept`/`method`/`set_content_type` (representation negotiation,
  ADR-0053). `register_native_verb` + `NativeVerbSpec` generalise `bootstrap`.
- **Embedding**: a `HostBuilder` + a shared `configure_host()` consumed by BOTH `main` (parent) and
  `run_worker` (the isolation worker re-runs the same binary), so native verbs resolve identically in
  every process. **Isolation parity is verified** (`scripts/native-test.sh` on both backends).
- **Frozen WIT untouched**; native verbs are protocol-invisible (a native verb's descriptor carries
  `sourceMediaType: application/x-native`).

## Verification

Met by the unit tests (`http_tests.rs`: native dispatch + run-as-caller `query`; `registry.rs`:
default-vs-override precedence in both insertion orders) and `scripts/native-test.sh` (discovery,
GET dispatch, query-as-caller, Accept negotiation, on **both** backends). The existing suites
(`spike-smoke.sh`, `conformance-test.sh`) stay green — native dispatch is additive and
protocol-invisible.

## Delivered (Phase 2)

- The **`lib.rs` crate extraction** (the public library boundary) **shipped**. `host` is now both a
  library (`restact_host`) and the thin `restact-host` binary (`main.rs` → `restact_host::run_default`).
  An external crate depends on `restact-host` and calls `restact_host::run(builder)` with its own
  extensions; the curated public surface re-exports `HostBuilder`, `RouteContext`/`RouteResponse`/
  `RouteHandler`, `NativeCtx`, `NativeVerbSpec`, `VerbKind`, `Policy`, `Principal`, `Executor`, … A
  compiled `no_run` doctest on `run` exercises the boundary exactly as a downstream crate would. The
  surface is a churnable `0.x`.
- The **custom-route registration hook** `HostBuilder::register_route(method, path, handler)` shipped:
  an embedder mounts non-`/v1` surfaces (WebFinger, ActivityPub actor/inbox) beside the API. The
  handler is a synchronous `Fn(RouteContext) -> RouteResponse` run on the blocking pool, with a
  handle to the `Executor` (so it reaches the data plane) plus the request method/path/query/headers/
  body; auth resolution (HTTP signatures) is the handler's own concern. Mounted only in the parent's
  router. Covered by `scripts/native-test.sh` on both backends.

## Deferred

- The **identity-adapter** registration hook and the **public capability-provider registration** API
  (folds into ADR-0051).
- **Worker→parent callback for parent-only native verbs** (store+compose+event native verbs run in
  the worker; parent-only resources use the capture seams meanwhile).
- The **request-context WIT capability** for *uploaded* verbs (read-only headers/method/Accept) — a
  separate additive interface reserved in `world.wit`; NATIVE verbs already get request context via
  `NativeCtx` ([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)), so this is only
  needed when an *uploaded* accessor must vary on `Accept`.
- Tracked in [`DEFERRED.md`](../../DEFERRED.md).

## Phasing

1. **Native kind + dispatch + `NativeCtx`** with run-as-caller / ACL / quota / policy integration and
   accessor/hook/schedule compatibility; in-tree registration; in-process backend. Validated by the
   Milestone-0 ActivityPub slice (a native `feed:candidates` composed by an uploaded
   `timeline:list`).
2. **The public embedding API** — *done*: the `lib.rs` boundary, `HostBuilder` with
   `register_native_verb` **and** `register_route`, and process-isolation parity (the worker re-runs
   the builder). Still open: the identity-adapter hook; extracting the example engine to its own crate.
3. **Provider registration** (ADR-0051) + the request-context capability.

## Amendment (2026-09-28) — a third `HostBuilder` method, and the default router shrinks

[ADR-0106](0106-builtin-site-off-by-default.md) adds a third registration method,
`HostBuilder::with_builtin_site()` — additive, like `register_native_verb`/`register_route`, and
still chainable/idempotent — that opts a host into the reference host's own demo static site
(the former Phase-6 block) and its `repo_doc` in-repo-docs fallback. It amends this ADR in three
ways:

- **The Phase-2 hook list gains a method.** §"The embedding API" and its `HostBuilder` snippet
  should be read as three methods, not two, wherever this ADR shows the builder's surface.
- **The default builder's router no longer includes the Phase-6 site.** Every embedder's `/`, the
  9 other site pages, `/uses/{name}`, the 3 assets and the 6 example sources are free custom-route
  territory by default — a plain `HostBuilder::new()` mounts none of them, so `register_route("GET",
  "/", …)` no longer collides at build time as this ADR's own "additive only" framing once implied
  it would.
- **`configure_host()` gains a second stock-only variable** beside `RESTACT_DEMO_NATIVE`:
  `RESTACT_BUILTIN_SITE`, read the same way (only in `configure_host()`, never in `run()`/`serve()`),
  so an embedding binary is unaffected by it.

No other decision here changes: native verbs, `NativeCtx`, `register_route`'s shape and its
`(path, method)` collision panic, and process-isolation determinism are all as this ADR describes.
