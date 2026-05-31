# REST/ACT

**REST/ACT** is an extension to REST that lets clients invoke sandboxed *functionality*
("verbs") on a server — not just operate on data ("nouns"). Users upload WebAssembly
components and invoke them over plain HTTP, reusing the existing HTTP methods, status codes,
and headers.

> A verb is to a noun what an *action* is to a *resource*. REST/ACT keeps the REST uniform
> interface and adds a safe, metered, capability-scoped way to run uploaded code.

```
# A pure FUNCTION (no side effects) — safe + cacheable -> GET
GET  /v1/docs/123:wordCount

# A side-effecting ACTION -> POST
POST /v1/docs/123:summarize
```

The action ("verb") is encoded after a `:` separator (Google AIP-136 style); the HTTP method
carries the safe/idempotent semantics. Every verb is a `wasm32-wasip2` **component** whose WIT
world declares exactly which host capabilities it may use — *deny-by-default, no ambient
authority*. Verbs are sandboxed, time- and memory-limited, metered against per-tenant quotas,
and may compose (one verb calling another) under a single shared per-request budget.

## Why

AI now lets non-experts author code. REST/ACT is the substrate for safely accepting and running
that code: a social network where your code runs when others view your profile; user-defined
functions uploaded to a database; custom capabilities pushed to a remote MCP service. The
protocol assumes **untrusted, possibly malicious or buggy** modules from day one.

## Deliverables

| Path | Deliverable |
|---|---|
| `spec/` | The protocol specification (Internet-Draft, `kramdown-rfc` → `xml2rfc`) + `concepts.md` |
| `wit/` | `rest-act:plugin` WIT world — the host/guest contract |
| `openapi/` | The `x-restact-*` OpenAPI 3.1 extension for describing ACT verbs |
| `host/` | Rust reference server (axum + Wasmtime): management + invocation planes |
| `sdk/` | Guest SDK(s) for writing verbs (Rust first) |
| `examples/` | Sample verbs (`:wordCount`, `:summarize`, profile-interaction demo) |
| `conformance/` | Black-box conformance suite for any compliant server |
| `site/` | Website, docs, and live playground |

## Status

Phases 1–6 are substantially complete. Phase 1 was a security-aware reference spike; Phase 2 the Internet-Draft
([`spec/draft-byrd-restact-protocol-00.md`](spec/draft-byrd-restact-protocol-00.md)); Phase 3 froze
the WIT contract at `rest-act:plugin@0.1.0` (the minimal [`plugin`](wit/) and composition-enabled
`plugin-compose` worlds), shipped the [`x-restact` OpenAPI 3.1 extension](openapi/), and seeded the
IANA-style [registries](spec/registries/). **Phase 4** hardened the [`host`](host/) into a
feature-complete reference server: addressing/resolution with the function/action method taxonomy,
RFC 9457 error fidelity, discovery + `OPTIONS`, durable content-addressed storage, OAuth2/OIDC
bearer auth with a MOO policy and runs-as-caller, per-call capability attenuation, per-tenant
quotas, cached-`InstancePre` execution under a pooling allocator, the `:verb/{code,policy,meta}`
management plane, conditional requests, idempotency, asynchronous operations, and a pluggable
`Executor` seam — with clean [`examples/`](examples/) and an [authoring guide](sdk/). **Phase 5**
(the black-box [conformance suite](conformance/), 47 checks) feature-gates on the discovery document
and passes against both the in-process and process-isolation backends. **Phase 6** (the
[website](site/) + a live playground served same-origin by the host) adds an **in-browser
AssemblyScript** path: you write a verb, it compiles to a core wasm module in the browser (no server
toolchain) against a tiny `restact` byte ABI, and deploys — so the host now runs both wasip2
components and core modules under the same limits. The optional **declared data properties** profile
([ADR-0020](spec/decisions/0020-declared-data-properties.md)) lets object state be declared `shared`
(global), `final` (write-once), or per-property access-controlled — opt-in, so undeclared state stays
per-instance and private. Cross-tenant process isolation
([ADR-0019](spec/decisions/0019-process-isolation-backend.md), `RESTACT_ISOLATION=process`) was
pulled forward; remaining deferred work is catalogued in [`DEFERRED.md`](DEFERRED.md). See
[`spec/concepts.md`](spec/concepts.md) for the conceptual model and [`spec/decisions/`](spec/decisions/)
for the design decisions (ADRs 0001–0022).

## Getting started

```sh
./scripts/bootstrap.sh          # install toolchain + WASM/RFC tooling
cargo run -p restact-host       # start the reference host on :8080
curl localhost:8080/healthz
```

> ⚠️ **Security: the default configuration is OPEN (no access control).** With no
> `RESTACT_JWT_SECRET` set, the host runs **anonymous-only**: every request is the
> `anonymous` principal, every anonymously-uploaded verb is owned by `anonymous`,
> and any caller is therefore its owner — so anyone can upload, **replace the code
> of, re-policy, or delete any verb** via the management plane (`PUT/DELETE
> :verb/code|policy|props`). This is intentional for the local spike/demo, which
> binds `127.0.0.1` only (override with `RESTACT_BIND`). **Do not expose a host beyond
> localhost without setting `RESTACT_JWT_SECRET`** (enables HS256 bearer auth + the MOO
> owner/public policy), and consider `RESTACT_ISOLATION=process`, `RESTACT_QUOTA_FUEL`/
> `_CALLS` (per-tenant caps, enforced on both backends), and the request/worker timeouts
> (`RESTACT_REQUEST_TIMEOUT_MS`, `RESTACT_MAX_INFLIGHT`, `RESTACT_WORKER_TIMEOUT_MS`).

## Key design choices

- **URL convention:** AIP-136 colon separator (`/resource/{id}:verb`).
- **Runtime:** Wasmtime (WASI 0.2 Component Model), Cranelift, epoch interruption + fuel + memory limits.
- **Trust model:** untrusted end-user uploads from day one (sandbox + quotas + signing + 3-party authority).
- **Portability:** an `Executor` seam lets the same verb run in-process or on a cloud sandbox
  (Cloudflare Workers for Platforms, AWS Lambda, Cloud Run, Azure Hyperlight-Wasm).

License: provisionally `Apache-2.0 OR MIT` (to be confirmed before public release).
