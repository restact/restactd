# WIT contracts

[`world.wit`](world.wit) defines `rest-act:plugin@0.1.0` — the contract every ACT verb
implements. It is the single source of truth shared by the host (which generates host-side
bindings) and the guest SDK (which generates guest-side bindings).

## The `plugin` world

- **exports** `invoke(payload) -> result<payload, invocation-error>` — the verb entry point.
- **imports** `host` (structured `log` — the only ambient capability in v1) and `compose`
  (gated; `invoke` another verb).

Deny-by-default: there is no `wasi:filesystem` or `wasi:sockets`. New capabilities (read-only
request context, the visitor event object, scoped key-value, allow-listed egress) will be added
as separate, individually-gated interfaces so a verb's world is an exact, auditable capability
manifest.

## Validate / inspect

```sh
wasm-tools component wit wit/           # pretty-print / validate the package
```

## Versioning

The world is **not yet frozen**. It freezes at `0.1.0` in Phase 3 alongside the OpenAPI
extension, and is published to an OCI registry via `wkg`. Imports are designed so the WASI 0.3
async upgrade (`stream<T>` / `future<T>`) is a refactor, not a rewrite.
