# WIT contracts

`rest-act:plugin@0.1.0` is the contract every ACT verb implements and the one source of truth
for host and guest bindings. [`world.wit`](world.wit) holds the `plugin` and `plugin-compose`
worlds; [`types.wit`](types.wit), [`host.wit`](host.wit) and [`compose.wit`](compose.wit) hold the
interfaces they import. The package is `0.1.0`; it freezes at the first release that is not a
release candidate (see [Versioning](#versioning)).

## The worlds

A verb targets exactly one world; the world it targets *is* its capability manifest.

| World | Imports | Exports | Use |
|---|---|---|---|
| `plugin` | `host` | `invoke` | the minimal, deny-by-default verb: structured logging and the API root's path |
| `plugin-compose` | `host`, `compose` | `invoke` | a verb that composes other verbs (`plugin` ⊕ gated `compose`) |
| `plugin-identity` | `host`, `identity` | `invoke` | a verb that reads its caller (`plugin` ⊕ ambient `identity`) |
| `plugin-object` | `host`, `object`, `identity` | `invoke` | a verb that reads/writes its object's data (`plugin` ⊕ gated `object`) |
| `plugin-object-compose` | `host`, `compose`, `object`, `identity` | `invoke` | data access **and** composition |
| `plugin-object-event` | `host`, `object`, `identity`, `event` | `invoke` | data access **and** event publish (`plugin-object` ⊕ gated `event`) |
| `plugin-object-compose-event` | `host`, `compose`, `object`, `identity`, `event` | `invoke` | data access, composition, **and** event publish |
| `plugin-llm` | `host`, `llm` | `invoke` | a verb that performs bounded model completions only (`plugin` ⊕ gated `llm`) |
| `plugin-object-llm` | `host`, `object`, `identity`, `llm` | `invoke` | data access **and** bounded model completions (`plugin-object` ⊕ gated `llm`) |
| `plugin-object-compose-event-llm` | `host`, `compose`, `object`, `identity`, `event`, `llm` | `invoke` | data access, composition, event publish, **and** bounded model completions |
| `plugin-http-handler` | `host`, `request`, `response` | `invoke` | an HTTP-shaped verb (`plugin` ⊕ gated `request` and `response`, feature `verb-http-handler`) |
| `plugin-object-http-handler` | `host`, `object`, `identity`, `request`, `response` | `invoke` | data access **and** an HTTP response (`plugin-object` ⊕ `request`, `response`) |
| `plugin-object-compose-event-http-handler` | `host`, `compose`, `object`, `identity`, `event`, `request`, `response` | `invoke` | data access, composition, event publish **and** an HTTP response |
| `plugin-object-compose-event-llm-http-handler` | `host`, `compose`, `object`, `identity`, `event`, `llm`, `request`, `response` | `invoke` | the full superset the reference host binds and the script runners import |

The `object` interface and the `plugin-object` and `plugin-object-compose` worlds are defined
additively in [`object.wit`](object.wit), the `identity` interface + `plugin-identity` world in
[`identity.wit`](identity.wit), and the `llm` typed-connector interface + its three worlds in
[`llm.wit`](llm.wit), **within the same `rest-act:plugin@0.1.0` package** — the
`host`/`compose`/`types` interfaces and the `plugin`/`plugin-compose` worlds keep their contract,
so already-compiled components keep linking. These are same-package
additions rather than a version bump or a sibling package.

- **`invoke(payload) -> result<payload, invocation-error>`** — the verb entry point (all worlds).
- **`host`** — structured `log`, and `api-root`, the path of the API root as a client reaches it (feature
  `host-api-root`); ambient.
- **`compose`** — `invoke` another verb, with limits for the one call (`invoke-limited`); **gated**. A host links it *only* for components built
  against a compose world, and MUST refuse to link `compose` to a verb without it. Because
  Wasmtime wires only the imports a component declares, deny-by-default falls out for free: a
  verb that never imports `compose` can never reach it.
- **`object`** — `get`/`set` the bound object's declared data properties, plus `get-at`/`get-many-at`/`set-at`/
  `set-at-if`, `update-at`/`update-at-if`, `remove`/`remove-at`/`remove-at-if`, `shape`/`shape-at`, `get-bytes`/`get-bytes-at`, `query`/
  `query-select` and `path`; **gated** the same way. ACL-,
  scope- (`instance`/`shared`), and `final`-aware, evaluated against the runs-as-caller principal. The first member of the
  "world"/object-graph capability tier.
- **`identity`** — read-only view of the runs-as-caller principal (`subject`/`is-anonymous`/
  `roles`/`scopes`/`groups`/`claim`); **ambient** like `host`, not gated. These reveal
  no new authority — the verb already executes *as* this caller — so they are linked with no
  deploy-time grant or attenuation; a verb still imports it, so it stays visible in the manifest.
  `groups` is advertised as `caller-groups`. Two methods disclose a second identity:
  `invoker` names the frame originator and is the one non-ambient method: it ends the
  verb with `forbidden` unless the reading verb was deployed with the `?invoker=1` grant
  and can rely on the call chain (`identity-invoker`);
  `actor` names the delegation actor whose grant bounds the frame, and is
  ambient — it discloses the actor id only, never the delegating subject
  (`identity-actor`). Every verb a delegated tree reaches can read it, other owners' included.
- **`event`** — `publish(topic, name, data)` to the event bus, and `publish-ephemeral` for an event that only open streams get; **gated** like `compose`/`object`,
  and subject to function purity (a `function` may not publish). Added additively in
  [`event.wit`](event.wit) as the `plugin-object-event` / `plugin-object-compose-event` worlds.
- **`llm`** — `complete(request)` one bounded, synchronous, text-only model completion through a
  governed connector object; **gated** like `compose`/`object`/`event`, EFFECTFUL BY
  CONSTRUCTION (a `function` may not import it at all — deploy refuses; a `function` frame that
  somehow reaches it is refused `forbidden-side-effect`), and refused under process isolation
  (`RESTACT_ISOLATION=process`). Added additively in
  [`llm.wit`](llm.wit) as the `plugin-llm` / `plugin-object-llm` / `plugin-object-compose-event-llm`
  worlds.

The `request` and `response` interfaces and the four `*-http-handler` worlds are defined additively
in [`http.wit`](http.wit): `request` reads the method, the declared request headers and the declared
query parameters (`query` and `query-all`, feature `verb-http-query`), `response`
sets the status, a header and the content type. Both are **gated** by feature `verb-http-handler`;
the last world is the one the reference host binds.

Targeting `plugin-compose` is therefore the composition declaration itself (it pairs with the
runtime call-graph/budget/attenuation enforcement of the core draft's §Composition).

Deny-by-default: there is no `wasi:filesystem` or `wasi:sockets` in any world. New capabilities
are added as separate interfaces behind feature tokens (gated unless they grant no
authority, like `identity`), so a verb's world
stays an exact, auditable capability manifest.

## Validate / inspect

```sh
wasm-tools component wit wit/           # pretty-print / validate the package
```

## Versioning

The package is `0.1.0` and is not frozen yet. It freezes at the first release that is not a release candidate, or earlier if a maintainer declares it; a release candidate does not freeze it. Until then any change to a file here needs a maintainer's approval, and a change to an existing declaration lands as one change set with every component built against the package. After the freeze `world.wit` is not edited, comments and whitespace included, and a breaking change needs a new package version. Before and after the freeze, an addition stays in `0.1.0` as a new function on an interface outside `world.wit`, a new interface, or a new file, behind its own discovery feature token, and lands as one change set with every component built against the package. `plugin` is the minimal world; composition is opt-in through `plugin-compose`. The
reference host binds the superset (`plugin-object-compose-event-llm-http-handler`, which transitively imports
`host`, `compose`, `object`, the ambient `identity`, `event`, `llm`, `request` and `response`) and can
instantiate verbs built against any world, since Wasmtime wires only the imports a component
actually declares.

Imports are designed so the WASI 0.3 async upgrade (`stream<T>` / `future<T>`) is a refactor, not a
rewrite.
