# WIT contracts

[`world.wit`](world.wit) defines `rest-act:plugin@0.1.0` — the contract every ACT verb
implements. It is the single source of truth shared by the host (which generates host-side
bindings) and the guest SDK (which generates guest-side bindings). The package is `0.1.0` and
freezes at outside adoption (see [Versioning](#versioning)).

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
| `plugin-object-compose-event` | `host`, `compose`, `object`, `identity`, `event` | `invoke` | data access, composition, **and** event publish (superseded as the host-bound superset by the row below; ADR-0095) |
| `plugin-llm` | `host`, `llm` | `invoke` | a verb that performs bounded model completions only (`plugin` ⊕ gated `llm`; ADR-0095) |
| `plugin-object-llm` | `host`, `object`, `identity`, `llm` | `invoke` | data access **and** bounded model completions (`plugin-object` ⊕ gated `llm`; ADR-0095) |
| `plugin-object-compose-event-llm` | `host`, `compose`, `object`, `identity`, `event`, `llm` | `invoke` | the full superset the reference host binds (data access, composition, event publish, **and** bounded model completions) |

The `object` interface and the `plugin-object` and `plugin-object-compose` worlds are defined
additively in [`object.wit`](object.wit), the `identity` interface + `plugin-identity` world in
[`identity.wit`](identity.wit), and the `llm` typed-connector interface + its three worlds in
[`llm.wit`](llm.wit), **within the same `rest-act:plugin@0.1.0` package** — `world.wit`
(the `host`/`compose`/`types` interfaces and the `plugin`/`plugin-compose` worlds) keeps its contract,
so already-compiled components keep linking. See
[ADR-0023](../spec/decisions/0023-object-data-capability.md),
[ADR-0027](../spec/decisions/0027-caller-identity-capability.md), and
[ADR-0095](../spec/decisions/0095-typed-connectors-llm.md) for why these are same-package
additions rather than a version bump or a sibling package.

- **`invoke(payload) -> result<payload, invocation-error>`** — the verb entry point (all worlds).
- **`host`** — structured `log`; ambient.
- **`compose`** — `invoke` another verb; **gated**. A host links it *only* for components built
  against a compose world, and MUST refuse to link `compose` to a verb without it. Because
  Wasmtime wires only the imports a component declares, deny-by-default falls out for free: a
  verb that never imports `compose` can never reach it.
- **`object`** — `get`/`set` the bound object's declared data properties, plus `get-at`/`set-at`/
  `set-at-if`, `shape`/`shape-at`, `get-bytes`/`get-bytes-at`, `query` and `path` (ADR-0033,
  ADR-0053, ADR-0061, ADR-0071, ADR-0080); **gated** the same way (ADR-0023). ACL-,
  scope- (`instance`/`shared`), and `final`-aware, evaluated against the runs-as-caller principal. The first member of the
  "world"/object-graph capability tier.
- **`identity`** — read-only view of the runs-as-caller principal (`subject`/`is-anonymous`/
  `roles`/`scopes`/`groups`/`claim`); **ambient** like `host`, not gated (ADR-0027). These reveal
  no new authority — the verb already executes *as* this caller — so they are linked with no
  deploy-time grant or attenuation; a verb still imports it, so it stays visible in the manifest.
  `groups` is advertised as `caller-groups`. Two methods disclose a second identity:
  `invoker` (ADR-0084) names the frame originator and is the one non-ambient method — none
  unless the reading verb was deployed with the `?invoker=1` grant (`identity-invoker`);
  `actor` (ADR-0109 D11) names the delegation actor whose grant bounds the frame, and is
  ambient — it discloses the actor id only, never the delegating subject (`identity-actor`;
  ADR-0109 honest limit 16 lists who can see it).
- **`event`** — `publish(topic, name, data)` to the event bus; **gated** like `compose`/`object`
  (ADR-0039), and subject to function purity (a `function` may not publish). Added additively in
  [`event.wit`](event.wit) as the `plugin-object-event` / `plugin-object-compose-event` worlds.
- **`llm`** — `complete(request)` one bounded, synchronous, text-only model completion through a
  governed connector object; **gated** like `compose`/`object`/`event` (ADR-0095), EFFECTFUL BY
  CONSTRUCTION (a `function` may not import it at all — deploy refuses; a `function` frame that
  somehow reaches it is refused `forbidden-side-effect`), and refused under process isolation
  (`RESTACT_ISOLATION=process`) until a bidirectional worker channel lands. Added additively in
  [`llm.wit`](llm.wit) as the `plugin-llm` / `plugin-object-llm` / `plugin-object-compose-event-llm`
  worlds — the last of which is now the world the reference host binds.

Targeting `plugin-compose` is therefore the composition declaration itself (it pairs with the
runtime call-graph/budget/attenuation enforcement of the draft's §Composition and ADR-0009).

Deny-by-default: there is no `wasi:filesystem` or `wasi:sockets` in any world. New capabilities
(read-only request context, the visitor event object, scoped key-value, allow-listed egress) will
be added in later versions as separate, individually-gated worlds/interfaces so a verb's world
stays an exact, auditable capability manifest.

## Validate / inspect

```sh
wasm-tools component wit wit/           # pretty-print / validate the package
```

## Versioning

The package is `0.1.0` and is **not frozen until outside adoption** (the first public release, or earlier if the maintainer declares it; rule in [ADR-0116](../spec/decisions/0116-wit-freeze-scope.md)). Until then a change to any file here needs the maintainer's approval, and a breaking change lands as one change set with every component built against the package. After adoption additions stay in `0.1.0` behind feature tokens, a breaking change needs a new package version, and `world.wit` is not edited. Phase 3 split the earlier combined world — which
imported `compose` unconditionally, contradicting the "composition is optional and gated" design
(ADR-0009) — into the minimal `plugin` and the composition-enabled `plugin-compose` above. The
reference host binds the superset (`plugin-object-compose-event-llm`, which transitively imports
`host`, `compose`, `object`, the ambient `identity`, `event`, and `llm`; ADR-0095) and can
instantiate verbs built against any world, since Wasmtime wires only the imports a component
actually declares.

Imports are designed so the WASI 0.3 async upgrade (`stream<T>` / `future<T>`) is a refactor, not a
rewrite. Publishing the package to an OCI registry via `wkg` is tracked as a release/tooling
task (it needs registry credentials, so it is deferred to deployment).
