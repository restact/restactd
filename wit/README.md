# WIT contracts

[`world.wit`](world.wit) defines `rest-act:plugin@0.1.0` — the contract every ACT verb
implements. It is the single source of truth shared by the host (which generates host-side
bindings) and the guest SDK (which generates guest-side bindings). As of Phase 3 the package is
**frozen at `0.1.0`** (see [Versioning](#versioning)).

## The worlds

A verb targets exactly one world; the world it targets *is* its capability manifest.

| World | Imports | Exports | Use |
|---|---|---|---|
| `plugin` | `host` | `invoke` | the minimal, deny-by-default verb: structured logging only |
| `plugin-compose` | `host`, `compose` | `invoke` | a verb that composes other verbs (`plugin` ⊕ gated `compose`) |
| `plugin-identity` | `host`, `identity` | `invoke` | a verb that reads its caller (`plugin` ⊕ ambient `identity`; ADR-0027) |
| `plugin-object` | `host`, `object`, `identity` | `invoke` | a verb that reads/writes its object's data (`plugin` ⊕ gated `object`; ADR-0023) |
| `plugin-object-compose` | `host`, `compose`, `object`, `identity` | `invoke` | data access **and** composition |
| `plugin-object-event` | `host`, `object`, `identity`, `event` | `invoke` | data access **and** event publish (`plugin-object` ⊕ gated `event`; ADR-0039) |
| `plugin-object-compose-event` | `host`, `compose`, `object`, `identity`, `event` | `invoke` | the full superset the reference host binds (data access, composition, **and** event publish) |

The `object` interface and the two `*-object*` worlds are defined additively in
[`object.wit`](object.wit), and the `identity` interface + `plugin-identity` world in
[`identity.wit`](identity.wit), **within the same `rest-act:plugin@0.1.0` package** — `world.wit`
(the `host`/`compose`/`types` interfaces and the `plugin`/`plugin-compose` worlds) is byte-unchanged,
so already-compiled components keep linking. See
[ADR-0023](../spec/decisions/0023-object-data-capability.md) and
[ADR-0027](../spec/decisions/0027-caller-identity-capability.md) for why these are same-package
additions rather than a version bump or a sibling package.

- **`invoke(payload) -> result<payload, invocation-error>`** — the verb entry point (all worlds).
- **`host`** — structured `log`; ambient.
- **`compose`** — `invoke` another verb; **gated**. A host links it *only* for components built
  against a compose world, and MUST refuse to link `compose` to a verb without it. Because
  Wasmtime wires only the imports a component declares, deny-by-default falls out for free: a
  verb that never imports `compose` can never reach it.
- **`object`** — `get`/`set` the bound object's declared data properties; **gated** the same way
  (ADR-0023). ACL-, scope- (`instance`/`shared`), and `final`-aware, evaluated against the
  runs-as-caller principal. The first member of the "world"/object-graph capability tier.
- **`identity`** — read-only view of the runs-as-caller principal (`subject`/`is-anonymous`/
  `roles`/`scopes`/`claim`); **ambient** like `host`, not gated (ADR-0027). It reveals no new
  authority — the verb already executes *as* this caller — so it is linked with no deploy-time
  grant or attenuation; a verb still imports it, so it stays visible in the manifest.
- **`event`** — `publish(topic, name, data)` to the event bus; **gated** like `compose`/`object`
  (ADR-0039), and subject to function purity (a `function` may not publish). Added additively in
  [`event.wit`](event.wit) as the `plugin-object-event` / `plugin-object-compose-event` worlds.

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
reference host binds the superset (`plugin-object-compose-event`, which transitively imports `host`,
`compose`, `object`, the ambient `identity`, and `event`) and can instantiate verbs built against any
world, since Wasmtime wires only the imports a component actually declares.

Imports are designed so the WASI 0.3 async upgrade (`stream<T>` / `future<T>`) is a refactor, not a
rewrite. Publishing the frozen package to an OCI registry via `wkg` is tracked as a release/tooling
task (it needs registry credentials, so it is deferred to deployment rather than the freeze itself).
