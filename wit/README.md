# WIT contracts

[`world.wit`](world.wit) defines `rest-act:plugin@0.1.0` — the contract every ACT verb
implements. It is the single source of truth shared by the host (which generates host-side
bindings) and the guest SDK (which generates guest-side bindings). As of Phase 3 the package is
**frozen at `0.1.0`** (see [Versioning](#versioning)).

## The two worlds

A verb targets exactly one world; the world it targets *is* its capability manifest.

| World | Imports | Exports | Use |
|---|---|---|---|
| `plugin` | `host` | `invoke` | the minimal, deny-by-default verb: structured logging only |
| `plugin-compose` | `host`, `compose` | `invoke` | a verb that composes other verbs (`plugin` ⊕ gated `compose`) |

- **`invoke(payload) -> result<payload, invocation-error>`** — the verb entry point (both worlds).
- **`host`** — structured `log`; the only ambient capability in v1.
- **`compose`** — `invoke` another verb; **gated**. A host links it *only* for components built
  against `plugin-compose`, and MUST refuse to link `compose` to a bare-`plugin` verb. Because
  Wasmtime wires only the imports a component declares, deny-by-default falls out for free: a
  `plugin` verb that never imports `compose` can never reach it.

Targeting `plugin-compose` is therefore the composition declaration itself (it pairs with the
runtime call-graph/budget/attenuation enforcement of the draft's §Composition and ADR-0009).

Deny-by-default: there is no `wasi:filesystem` or `wasi:sockets` in either world. New capabilities
(read-only request context, the visitor event object, scoped key-value, allow-listed egress) will
be added in later versions as separate, individually-gated worlds/interfaces so a verb's world
stays an exact, auditable capability manifest.

## Validate / inspect

```sh
wasm-tools component wit wit/           # pretty-print / validate the package
```

## Versioning

The package is **frozen at `0.1.0`** (Phase 3). The freeze split the earlier combined world — which
imported `compose` unconditionally, contradicting the "composition is optional and gated" design
(ADR-0009) — into the minimal `plugin` and the composition-enabled `plugin-compose` above. The
reference host binds the superset (`plugin-compose`) and can instantiate verbs built against either
world.

Imports are designed so the WASI 0.3 async upgrade (`stream<T>` / `future<T>`) is a refactor, not a
rewrite. Publishing the frozen package to an OCI registry via `wkg` is tracked as a release/tooling
task (it needs registry credentials, so it is deferred to deployment rather than the freeze itself).
