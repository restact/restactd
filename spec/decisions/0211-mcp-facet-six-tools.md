---
status: accepted
amends: [93, 187, 188, 190]
summary: >-
  The MCP facet's fixed list is six tools: call_function and call_action replace invoke_verb with no alias,
  get_operation reads an operation by name, and every tool but call_action is read-only. A wrong-kind call is 405
  once the route resolves, seal on the secrets mount is 403, and no facet call starts an asynchronous operation.
---
# ADR-0211 — The MCP facet's six tools (restactd#2232, restactd#2233)

**Status.** Accepted 2026-12-21. The tool set is the text of the MCP facet draft (`draft-byrd-restact-mcp-00`,
"Model Context Protocol Facet"). Christopher Byrd (maintainer) ruled on 2026-12-21 that `get_operation` takes
`name` = `operations/<id>`, merged into the draft as restact/restact#347. · **Date:** 2026-12-21 ·
**Amends:** ADR-0093 (D4: the fixed list is six tools, not four), ADR-0188 (D3: the read-only refusal is made by
`call_action`, after the wrong-kind answer), ADR-0187 (the facet reads the write scope on `call_function` and
`call_action`), ADR-0190 (D8: the bridge's `invoke_verb` is `call_function` and `call_action`) · **Feature token:** none; `mcp-facet` and `mcp-delegated-tokens` are unchanged · **Driven by:**
restactd#2232, restactd#2233 · No `wit/`, x-restact schema or registry change.

## Context

The facet had one tool, `invoke_verb`, for functions and actions alike. A client could not tell from the tool
whether a call would change data, so it could not mark reads as safe or ask before a write. The draft now fixes six
tools, their annotations and the outcome of each.

## Decisions

**D1. The list.** `tools/list` returns `call_function`, `call_action`, `get_operation`, `list_verbs`,
`list_objects` and `get_object`, in that order, the same for every caller. `call_function` and `call_action`
replace `invoke_verb` and take the same `route` and optional `input`. There is no alias: `invoke_verb` gets the
unknown-tool answer. Sub-tokens stay refused for all six.

**D2. Annotations.** Every tool but `call_action` carries `readOnlyHint: true`. `call_action` carries neither
`readOnlyHint: true` nor `destructiveHint`, so a client reads `destructiveHint` at the default MCP gives it.

**D3. The wrong kind.** `call_function` of an action, and `call_action` of a function, is a tool error with a
`405` `method-not-allowed` problem whose detail names the other tool. It is decided once the route resolves,
before policy, delegation and the verb. A route that resolves to no verb is still `404`. This reveals nothing:
`OPTIONS` answers without a credential and gives the kind of a route to anyone (ADR-0139 D8). The executor still
enforces the kind it is asked to run, so a verb redeployed as the other kind between resolution and execution fails
instead of running.

**D4. `get_operation`.** It takes one required member, `name`, exactly `operations/<id>`; a leading `/` or any
other shape is a `400` `invalid-input` tool error. It answers through the same code as `GET /operations/<id>` by
the same principal, delegated tokens included: another principal's operation and an unknown one get the same `404`.
An operation that finished with an error is a successful read, as the `GET` is a `200`.

**D5. No wait loop.** No facet call can start an asynchronous operation. This host starts one only for
`Prefer: respond-async` on the HTTP `POST`, the facet passes no `Prefer` field on, and the host advertises no verb
as always asynchronous. The draft's duty to wait for an operation is therefore met by running the call to its end
within the request deadline, and there is no wait loop: it could not be reached. A test sends `call_action` with
`Prefer: respond-async` and requires the verb's result and no operation. This changes if the host comes to elect
asynchronous execution on its own, or if the facet starts to pass the field on. Either needs the wait and the
"still running" result that the draft describes. `get_operation` reads an operation the caller started over HTTP.

**D6. The seal guard.** The facet neither lists nor calls `seal` at the mediated secrets mount, so a secret never
travels as a tool argument. The guard is keyed on the configured mount and the verb name, and it is decided before the
route is resolved: `list_verbs` omits such entries, and either call tool refuses `<path>:seal` on the mount
(`ws/{ws}/secrets/{name}:seal`) with a `403` `forbidden` tool error, before the wrong-kind answer. While a mount is
configured, `seal` on any other path is a `404` `not-found` tool error, as over HTTP (ADR-0087 D4). Without a mount
the call is an ordinary invocation. HTTP discovery is unchanged.

**D7. Write scope and read-only grants.** `Restact-Write-Scope` is read on `call_function` and `call_action`; on any
other tool, `get_operation` included, it is a `400` `invalid-input` tool error. Under a read-only grant,
`call_action` of an action is `403` `delegation-bound`, decided once the route resolves and before policy.
`call_action` of a function gets the `405` of D3 first, and `call_function` runs a function as `GET` would.

**D8. The bridge.** `restact mcp` makes the same split, with the same annotations and no alias. Both tools keep what
`invoke_verb` did there: kind resolution from the caller's discovery, the `OPTIONS` probe, the refusal of
verify-gated verbs, the foreign-action policy (ADR-0190), the write scope and the multi-host `host` argument. The
options that only an action takes are in `call_action`'s schema only. A wrong-kind call is a tool error that names
the other tool, and the verb is not invoked. The bridge's `get_operation` takes `name` in place of `id` and keeps
its feature gate.

## Alternatives considered

- **Keep `invoke_verb` as an alias.** Rejected: the draft fixes the list, an alias could carry no true annotation,
  and there are no deployments to keep working.
- **Decide the wrong kind after policy.** Rejected: it would hide nothing that `OPTIONS` does not give, and a
  client with no grant would get a refusal that does not tell it which tool to use.
- **Add a wait loop for operations.** Rejected: no facet call can start one (D5).

## Consequences

- An MCP client that calls `invoke_verb`, or passes `id` to the bridge's `get_operation`, must change.
- A client can allow the five read-only tools without asking and ask before `call_action`.

## Channel reach

The host facet and the `restact mcp` bridge. HTTP routes, discovery, `/openapi.json` and the `restact` command
line are unchanged.

## Residual risk

- The annotations are hints. A client can ignore them, and the host's policy, grants and write scope are what bound
  a call.
- A client that puts a secret in a tool argument has already shown it to a model. The `403` and the `404` keep it from the
  host's verbs and stores, not from the model.

## References

- `draft-byrd-restact-mcp-00`, "Model Context Protocol Facet" and "Delegated tokens" (restact/restact#347)
- ADR-0093, ADR-0139, ADR-0187, ADR-0188, ADR-0190
