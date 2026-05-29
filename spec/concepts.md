# REST/ACT — Conceptual Model

This document is the canonical, implementation-facing description of the REST/ACT protocol's
ideas. The normative wire format lives in the Internet-Draft (`spec/draft-*.md`); this file
explains *why* the protocol is shaped the way it is. Decisions marked **[locked]** have an ADR
in [`spec/decisions/`](decisions/).

---

## 1. The core idea: verbs for nouns

REST models a system as **resources** (nouns) manipulated through a uniform interface.
REST/ACT adds **verbs** — units of *functionality* that run on the server — without abandoning
that uniform interface. A verb is uploaded as a sandboxed WebAssembly component and invoked
over ordinary HTTP.

REST/ACT is deliberately honest about where it sits: it operates at **Richardson Maturity
Level 2** (resources + correct HTTP verbs + status codes) and *extends* the uniform interface
with action semantics. This is an intentional, principled departure from "pure" REST, modeled
on prior art that solved the same problem (OData Actions/Functions, Google AIP-136 custom
methods).

## 2. Two planes over one HTTP surface

1. **Invocation plane** — *call a verb.*
2. **Management plane** — *register / upload / version / inspect / delete* the verb components
   and their declared capabilities and limits.

Both planes are ordinary HTTP against the same origin.

## 3. The verb taxonomy (from OData)

| | Pure (no side effects) | Side-effecting |
|---|---|---|
| **Name** | **Function** | **Action** |
| **HTTP method** | `GET` | `POST` |
| **Cacheable** | Yes (and CDN/edge-cacheable) | No |
| **Params** | path / query | request body |
| **Composable** | freely | only when explicitly declared + authorized |

- **Bound** verbs attach to a resource or collection: `POST /v1/docs/123:summarize`,
  `GET /v1/docs:search?q=…`.
- **Unbound** verbs are service-level: `POST /v1:bulkImport`.

## 4. URL convention — AIP-136 colon separator **[locked]**

The verb is encoded after a `:` separator on the final path segment:

```
POST /v1/orders/42:cancel          # bound action
GET  /v1/docs/123:wordCount        # bound function (safe, cacheable)
POST /v1:bulkImport                # unbound action
```

The `:` cleanly separates the REST *noun* (resource path) from the ACT *verb*, avoids the
"is `archive` a sub-resource or an action?" ambiguity of `/actions/archive`, and lets the HTTP
method carry safe/idempotent semantics. See [ADR-0001](decisions/0001-url-verb-convention.md).

Verb names are `camelCase`, must not be standard CRUD words, and must not contain prepositions
(AIP-136 conventions).

## 5. Cross-cutting protocol semantics

- **Errors:** RFC 9457 *Problem Details* (`application/problem+json`) with `restact`-namespaced
  extension members (`restact_code`, `restact_verb`).
- **Idempotency:** the `Idempotency-Key` header (per the IETF HTTPAPI draft) makes `POST`
  actions safe to retry; the server caches the result for a bounded window.
- **Async:** long-running invocations return `202 Accepted` + `Location: /v1/operations/{id}`;
  clients poll the operation resource; `DELETE` cancels.
- **Discovery:** an OpenAPI 3.1 document using the `x-restact-*` extension, plus a
  `/.well-known/restact` manifest listing each verb's kind, limits, declared capabilities,
  **and the other verbs it may call**.
- **Status codes (reuse standard HTTP):** `200/202` success · `400` bad input · `402/429`
  quota / rate · `403` capability denied · `408` (or a defined code) timeout (fuel/epoch
  exhaustion) · `409` idempotency conflict · `413` oversized module/input · `508` (or a defined
  code) composition cycle / depth-limit.

## 6. Execution & capability model **[locked: Rust + Wasmtime]**

Every verb is a **WASI 0.2 Component Model** component (`wasm32-wasip2`). Its **WIT world**
([`wit/world.wit`](../wit/world.wit)) declares precisely which host functions and WASI
interfaces it may import. *Anything not imported is unreachable* — deny-by-default, no ambient
authority. There is no `wasi:filesystem` and no `wasi:sockets` by default.

Reference runtime: **Wasmtime** (Cranelift, not Winch). Resource control:

- **Time:** epoch interruption (`Config::epoch_interruption`) as the primary wall-clock budget,
  driven by a background ticker; optional fuel (`consume_fuel`) as a *second*, deterministic
  CPU budget — never the sole limiter (metering-evasion risk).
- **Memory:** `ResourceLimiter` / `StoreLimitsBuilder` per-`Store` cap; bounded stack;
  `async_stack_zeroing`; **default** `memory_guard_size` / `memory_reservation` (non-default
  values caused the pooling-allocator data-leak CVEs).
- **Cold start:** AOT `precompile_module()` at upload → content-addressed `.cwasm`; on invoke,
  `Module::deserialize()` + cached `InstancePre::instantiate()` + pooling allocator + COW.
- **Safety:** `Module::deserialize` is `unsafe`; only the server ever produces `.cwasm`, keyed
  and verified by SHA-256. Client bytes are never deserialized as precompiled code.

See [ADR-0002](decisions/0002-rust-wasmtime-reference-impl.md).

## 7. Trust & authority **[locked: untrusted uploads from day one]**

Uploaded code is assumed hostile. See [ADR-0003](decisions/0003-untrusted-upload-trust-model.md).
The **three-party authority model** governs the flagship "your code runs when others interact
with you" case:

- **Platform authority** — the server's own credentials. *Never* handed to a verb.
- **Owner authority (A)** — attenuated, revocable handles to *A's own* data, fixed as a ceiling
  when A uploads/configures the verb. You cannot delegate authority you do not have.
- **Visitor context (B)** — an *immutable, stripped, read-only* event object
  (`{ opaque_visitor_token, interaction_type, timestamp }`). Never B's session, credentials, or
  private data; never the ability to act as B.

The per-invocation capability set = intersection(A's authorized set, minimum-for-this-event,
B's privacy settings), computed by the host. **Cost is always charged to A's quota.**

Defense in depth (full version in Phase 4): upload validation + import allow-listing + static
scan + Sigstore signing + content addressing; per-tenant OS-process isolation; per-tenant
quotas with fail-closed circuit breakers and billing caps; egress proxy (SSRF defense). The
spec's Security Considerations names the honestly-unsolved problems (in-process Spectre, JIT/AOT
compiler bugs in the TCB, metering calibration, undetectable malicious AI-generated code,
memory-unsafe guest languages, cross-user authority confusion).

## 8. Composition — one verb calling another

Verbs become a programmable substrate when they can call each other. REST/ACT v1 uses
**dynamic, host-mediated composition** (each verb keeps its own isolated `Store`); static
build-time linking via `wac` is reserved for *trusted, same-author* verbs because it erases the
isolation boundary.

Rules (host-enforced):

1. **Declared, deny-by-default call graph.** A verb must declare every other verb it may call
   (via the gated `rest-act:compose/invoke` import). Calling an undeclared verb is refused
   *before execution*. The edge set is statically auditable.
2. **Authority attenuates, never escalates.** Callee B is instantiated with the *intersection*
   of A's granted capabilities and B's declared imports. B never gets more than A holds.
3. **One shared budget for the whole call tree.** A request carries a single fuel + wall-clock
   + egress budget; every sub-invocation debits the *same pool* (it does **not** get a fresh
   budget per hop). A child receives `min(parent_remaining × fraction, verb_declared_max)`.
   This is the primary denial-of-wallet defense for chains.
4. **Limits:** max depth (~8), max fan-out per invocation (~16), host-side cycle detection.
5. **Side-effect rule (OData):** functions compose/chain freely (results may be memoized);
   actions cannot be chained from within another verb without an explicit grant.
6. **Data passing:** by value via the Canonical ABI; large payloads (> ~64 KB) via a
   host-provided blob handle (no shared memory). WASI 0.3 `stream<T>`/`future<T>` later.
7. **Cross-server composition = REST/ACT calling REST/ACT over HTTP** (the protocol is
   recursive) — the "verb calls a verb on a remote MCP service" / federation case. The same
   authority + budget rules apply at each server boundary.

## 9. Executor abstraction & cloud portability

The host does not hard-wire in-process Wasmtime. An **`Executor`** seam
([`host/src/executors.rs`](../host/src/executors.rs)) lets the *same* component run in-process
or be delegated to a cloud sandbox. **The spec stays executor-agnostic**; a verb's declared
limits are normative regardless of backend, and the runtime maps them onto each backend's
native knobs *at deploy time*, not per request.

| Tier | Executor | Isolation |
|---|---|---|
| v1 | In-process Wasmtime (reference) | software sandbox (+ microVM-wrap the host for OS isolation) |
| v1 | Cloudflare Workers for Platforms / Dynamic Workers | V8 isolate + MPK/Spectre hardening (transpile via `jco` until native components) |
| v1.x | AWS Lambda (custom Wasmtime runtime + tenant-isolation mode) | Firecracker microVM + per-tenant envs |
| v1.x | GCP Cloud Run (containerized Wasmtime) | gVisor / microVM, scale-to-zero |
| future | Azure Hyperlight-Wasm | hypervisor microVM, native WASI 0.2, ~1–2 ms start |

Denial-of-wallet is *sharper* on autoscaling serverless, so quotas + circuit breakers are
enforced **before** dispatch to any metered backend, and the backend's hard concurrency cap is
always set. Because pure functions are `GET` and cacheable, they can be edge-deployed +
CDN-cached.

**The portability pitch:** write a verb once as a `wasm32-wasip2` component + WIT world; run it
on any compliant REST/ACT server, on any cloud.

## 10. Sequencing **[locked: spike → spec → implementation]**

The reference order is a security-aware tracer-bullet **spike** first (to de-risk the spec
against hostile input), then the Internet-Draft written against what the spike proved, then the
OpenAPI extension, then the hardened implementation, conformance suite, and site. See
[ADR-0004](decisions/0004-spike-first-sequencing.md).
