# Capabilities and budgets

Capabilities determine which operations an uploaded verb can request. Budgets limit the work it can do. For example, a verb might have permission to read books from a library but run out of time before it finishes searching them.

## Capabilities

Each uploaded component, including the runners for JavaScript and Python, targets a WIT world. The world lists the host interfaces the component imports, and the host links nothing else. No world offers sockets, and the WASI filesystem interface is linked with no directories, so a verb has no way to read a file or open a connection. At upload the host inspects the component's imports and refuses any it does not offer: a component importing `wasi:sockets` is rejected with `403 disallowed-import`.

The interfaces live in [`wit/`](../../wit/). Some are ambient, granted to every verb that imports them. Others are gated, meaning the host links them only for verbs that import them and then checks each call.

| Interface | Kind | What it lets a verb do |
|---|---|---|
| `host` (`log`, `api-root`) | ambient | Write a structured log record, rate limited per tenant. Read the path of the API root, to build links. |
| `identity` | ambient | Read the caller: `subject`, `is-anonymous`, `roles`, `scopes`, `groups`, `claim`, `actor` and `subject-kind`; `subject` is pairwise by default and `claim` is none unless the operator lists the name. `invoker` is also in the interface but is not ambient: it needs `?invoker=1` at deploy, and ends a verb that may not ask with `403`. It grants no authority the verb does not already have. |
| `object` | gated | Read and write the data of the object the verb is bound to, read and write other objects by path, read several properties of one object in one call (`get-many-at`), list an object's shape, read binary values (and write them, from a compiled verb), run a paged `query` (or `query-select` for named properties only), use `set-at-if` for compare-and-swap writes, `update-at` or `update-at-if` for writes that never create an object, and `remove-at-if` to remove a property only while a value is unchanged. |
| `compose` | gated | Call another verb by route. |
| `event` | gated | Publish an event to a topic. |
| `llm` | gated | Request one bounded text completion through a connector object, a stored record that names the endpoint and a secret. The model credential never reaches the verb. |

Outbound HTTP follows the same rule. A verb has no network access of its own. The only outbound paths are host-mediated calls, such as the `llm` interface, where the host holds the credential, checks the destination against an operator allowlist and sends the request itself. See [Outbound calls and secrets](../guides/egress.md).

A JavaScript or Python verb lists only the interfaces it holds, in discovery and in the deploy response. `object` and `compose` are granted unless the deploy says `deny`. `event`, `llm` and `webhook` are granted only when the deploy says `allow`, for a compiled verb as for a script, because they spend money, send data out or reach subscribers; the deploy response names each one withheld because its flag was left out. A verb holds `llm`, and so reports `networkAccess: "outbound"`, only when it is deployed with `llm=allow` on a server that offers `llm-connector` (elsewhere `llm=allow` is refused `400`). A redeploy that omits a flag keeps the stored grant, and code and policy writes change none.

Which worlds exist, and which Cargo feature or language global exposes each interface, is in [Authoring reference](../authoring-verbs.md#the-worlds). Whether a given server offers an interface is advertised in discovery; see [Discovery and optional features](discovery.md).

### Gated does not mean broader than the caller

Gating decides whether a verb can call an interface at all. It does not widen what a call can do. The `object` capability applies the same read and write rules as `GET` and `PUT /act/<obj>`, evaluated for the caller. A verb bound to someone else's object reads and writes only what the caller could through the HTTP API. The write check for other objects is the same code the data plane uses. Function purity works the same way: a function that calls `object.set`, `event.publish` or an action is refused at runtime, and a function that declares a call to a deployed action is rejected at deploy with `400 invalid-call-graph`.

Script verbs are in the same position, with one difference. The JavaScript and Python runners are single shared components, so their capability set is not a per-verb import list. The host enforces the same call graph, object rules and policy at runtime. See [Language tiers](language-tiers.md).

## Metering

Wasmtime enforces three limits on uploaded code.

| Resource | Mechanism | When it runs out |
|---|---|---|
| CPU | Fuel, a deterministic instruction count | `429` |
| Wall clock | Epoch interruption, a deadline in milliseconds; a sleep or WASI clock wait is cut at the same deadline | `504` |
| Memory | A cap on guest linear memory | `507` |

By default, an invocation gets 200,000,000 fuel units, 2 seconds and 32 MiB
of memory. All calls in a chain share fuel and the first verb's deadline.
A nested call gets only the time left, or its own shorter limit. Each verb has
a separate memory limit covering all its linear memories together.

At deployment, request limits with `?fuel=`, `?wall_ms=` and `?mem_mb=`.
Each is at least 1: a 0 is refused with `400`. Leave one out for the default.
The server caps them at the operator's ceilings (`RESTACT_MAX_VERB_FUEL`,
`RESTACT_MAX_VERB_WALL_MS`, `RESTACT_MAX_VERB_MEMORY_MB`, respectively
100000000000, 30000 and 512 by default). The deadline bounds CPU time even
with a high fuel allowance. Both executor backends enforce the same limits.

The host also limits the resources a single verb can allocate or request.
These are the defaults.

- All tables together can hold 100,000 elements (`RESTACT_WASM_MAX_TABLE_ELEMENTS`).
  The store can hold 10,000 live component handles, including the runtime's
  own handles (`RESTACT_WASI_MAX_HANDLES`).
- Each `wasi:random` request can return up to 64 KiB (`RESTACT_WASI_MAX_RANDOM_BYTES`).
- A `wasi:io` stream write can carry 64 KiB (`RESTACT_WASI_MAX_STREAM_WRITE_BYTES`).
  A blocking write can carry 4096 bytes (`RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES`).
- A `poll` can take up to 10,000 pollables (`RESTACT_WASI_MAX_POLL_LIST`).

An oversized `wasi:random` request, stream write or poll list traps.

A JavaScript or Python verb is parsed again on every call, and the parse uses part of the run fuel before the verb's own code starts. A large source can use up the default 200,000,000 units on loading alone and answer `429`. Roughly, depending on the source, Python hits this at about 73 KB and JavaScript at about 185 KB; both are accepted at upload up to 256 KiB. Deploy a large source with a higher `?fuel=`, up to the operator's ceiling. A deploy of a JavaScript source over 163,840 bytes or a Python source over 65,536 bytes with no `fuel=` warns in the response.

Beyond the per-invocation limits, operators can set per-tenant quotas on cumulative fuel and call count, optionally over a rolling window, and a cap on the bytes each owner holds in binary values, which is never windowed. A tenant over quota gets `429` and, for a windowed quota, an accurate `Retry-After`. See [Configuration](../configuration.md).

## One budget under composition

A verb in a composing world can call other verbs with `compose.invoke`. Each call must be listed in the calling verb's declared call graph (`?calls=a,b` at deploy), and the host refuses an undeclared edge before anything runs. An action may also declare a pattern like `*:audit`, which names a verb of that name on any object. A function that declares a pattern is rejected at deploy with `400 invalid-call-graph`.

The whole call tree draws on a single pool. The host debits the pool at each call boundary, so a tree of depth eight does not get eight budgets. A frame that traps is the one exception: its tenant quota is also charged for the fuel it could have burned, up to 120 fuel per nanosecond of its own run time and never more than its grant. The host also bounds depth (8) and fan-out (16 calls per frame) and detects cycles. A callee gets at most the caller's authority, unless it is deployed to run as its owner. Functions chain freely, and a function may call only functions. A verb can also [limit one call](../guides/composition.md#limit-one-call), so that a callee that loops or waits does not use up the whole tree's budget or time.

## What a caller sees

Budget failures are ordinary HTTP errors with an RFC 9457 problem body.

| Situation | Status | `restact_code` |
|---|---|---|
| Wrong method for the verb kind | `405` | `method-not-allowed` |
| Out of fuel, or shared budget exhausted | `429` | `cpu-budget` |
| Tenant quota exceeded | `429` | `quota` |
| Wall-clock deadline reached | `504` | `timeout` |
| Memory limit reached | `507` | `memory-limit` |
| Composition cycle, depth or fan-out limit | `508` | `composition-cycle` |
| Call to a verb outside the declared call graph | `403` | `not-declared` |
| A function attempting a side effect, or a call over an edge recorded as a function call to a verb that is now an action | `403` | `forbidden-side-effect` |

```json
{
  "detail": "CPU budget exhausted",
  "restact_code": "cpu-budget",
  "restact_verb": ":spin",
  "status": 429,
  "title": "Too Many Requests",
  "type": "about:blank"
}
```

The full list of codes is in [Errors and status codes](../reference/errors.md). Writes to the verb's own object are merged only if the invocation succeeds, so a verb that runs out of budget leaves them unwritten. A write to another object with `set-at` or `update-at` commits at the call, except in an HTTP verb, which holds it until it returns. With `RESTACT_CONSISTENCY=atomic-invocation`, the whole write set of an invocation, including those, commits together or not at all.
