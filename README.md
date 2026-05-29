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

Phase 1 (a security-aware reference spike), Phase 2 (the Internet-Draft,
[`spec/draft-byrd-restact-protocol-00.md`](spec/draft-byrd-restact-protocol-00.md)), and Phase 3
are complete. Phase 3 froze the WIT contract at `rest-act:plugin@0.1.0` (splitting the minimal
[`plugin`](wit/) and composition-enabled `plugin-compose` worlds), shipped the
[`x-restact` OpenAPI 3.1 extension](openapi/) (JSON Schema + validated examples), and seeded the
IANA-style [registries](spec/registries/). The hardened implementation (Phase 4), conformance suite
(Phase 5), and website (Phase 6) are upcoming. See [`spec/concepts.md`](spec/concepts.md) for the
conceptual model and [`spec/decisions/`](spec/decisions/) for the design decisions (ADRs 0001–0018).

## Getting started

```sh
./scripts/bootstrap.sh          # install toolchain + WASM/RFC tooling
rustup run stable cargo run -p restact-host    # start the (scaffold) host on :8080
curl localhost:8080/healthz
```

> Note: this machine has a broken `~/.cargo/bin/rustup` shim; use `rustup run stable cargo …`
> or add the real toolchain bin dir to `PATH` (see `scripts/bootstrap.sh`).

## Key design choices

- **URL convention:** AIP-136 colon separator (`/resource/{id}:verb`).
- **Runtime:** Wasmtime (WASI 0.2 Component Model), Cranelift, epoch interruption + fuel + memory limits.
- **Trust model:** untrusted end-user uploads from day one (sandbox + quotas + signing + 3-party authority).
- **Portability:** an `Executor` seam lets the same verb run in-process or on a cloud sandbox
  (Cloudflare Workers for Platforms, AWS Lambda, Cloud Run, Azure Hyperlight-Wasm).

License: provisionally `Apache-2.0 OR MIT` (to be confirmed before public release).
