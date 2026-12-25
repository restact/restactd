---
status: accepted
summary: >-
  The restact mcp bridge gates an action that is not provably the caller's. RESTACT_MCP_FOREIGN_ACTIONS (refuse,
  read-only, allow; default read-only) hides it, sends it with Restact-Write-Scope: none, or sends it as today.
  Ownership comes from a per-route discovery marker; no marker means foreign. Functions, inert actions and calls with no bearer are never gated.
---
# ADR-0190 — The `restact mcp` bridge gates another principal's actions (restactd#1844)

`call_function` and `call_action` replace the bridge's `invoke_verb`, and both keep this gate
([ADR-0211](0211-mcp-facet-six-tools.md)).

**Status.** Accepted 2026-12-01, approved by Christopher Byrd (maintainer), who ruled on all seven points in "Rulings".
**Amends:** nothing in the host. **Feature token:** none of its own; it reads the `invocation-write-scope` discovery feature and the
ownership marker of restact/restact#222 (member and token names in D3). **Driven by:** restactd#1844.
**Relates to:** ADR-0188 (delegated tokens), ADR-0118 (D9 shadowing, H5 inherited verbs),
ADR-0031 and ADR-0037 (accessor dispatch), ADR-0175 (blocking reads), the bridge's `DESIGN.md` D22 (the gate layers; this adds D34).

## Context

A verb runs as its caller, so another principal's action can change every data property the caller may write
(the write scope's own motivation). The bridge hands an agent every deployed action as a tool, including ones another principal wrote, and an
agent cannot tell whose code a tool runs. The invocation write scope gives the caller a way to bound one invocation: `Restact-Write-Scope`, where
`none` allows no writes. The bridge is the place that can apply it for the agent, because it holds the bearer, reads the
discovery document on every call (`refresh_catalog_for_tool`) and already gates other tools the way D22 describes. The host
cannot do it: a host cannot know that the caller means to treat this verb as someone else's.

## Decisions

### D1. What is gated

A call is gated when all four hold:

1. **It is an action.** A function cannot write, publish or call `llm` (ADR-0095), a scope does nothing for it, and
   a scoped call of another owner's `runs_as=owner` function is refused anyway. This gate never refuses a function and never sends it the header;
   `RESTACT_MCP_WRITE_SCOPE` ([ADR-0203](0203-bridge-applies-write-scope-to-every-call.md)) scopes every call, functions included.
2. **It carries a bearer**, the environment's or the HTTP caller's. An anonymous call borrows no authority: whatever it does
   through a stranger's verb, the stranger can do directly. Gating it would only break the unauthenticated local setup.
3. **The verb is not provably the caller's** (D3).
4. **The verb is not inert.** Inert means `capabilities.interfaces`, with `@version` stripped, is a subset of
   `rest-act:plugin/` `host`, `identity`, `request`, `response`. Stateful is `object`, `event`, `compose`, `llm`, any interface
   the bridge does not know (a future `webhook` connector, restactd#1851, or another server's extension) and a descriptor with
   no `capabilities`. `compose` counts even with only function edges; ADR-0043 would make the refinement sound and it is not
   worth the code now.

A foreign `runsAs: owner` action spends none of the caller's authority but takes the caller's input into code that writes as
its owner, so it is gated too. Under `read-only` the bridge refuses it locally, since the host refuses the scoped call.

Two paths reach foreign code without a verb tool, and both are covered (ruling 4):

- **`put_object` and `delete_object`** can dispatch an `:update` or `:delete` accessor that runs with the caller's authority
  (ADR-0031, ADR-0037). A data request names no verb, so on a host with the token the request is always scoped to its own target
  path and the paths under it, whoever owns the accessor that resolves. A plain `PUT` is unaffected, since its own write is inside the scope.
  Under `refuse` a listed foreign accessor is refused even on a host with the token, since `refuse` means refuse.
  Without the token, the bridge refuses only when a listed foreign accessor matches; an inherited one stays residual, because refusing
  every write would end the data tools.
- **`create_schedule` and `create_subscription`** (off by default) register a verb that later fires as the caller, with no
  header to carry a scope. Under `refuse` and `read-only` a foreign stateful target is refused at registration.

### D2. The setting

`RESTACT_MCP_FOREIGN_ACTIONS` is `refuse`, `read-only` or `allow`, default `read-only`. It is parsed as strictly as the other
gates (empty or unknown exits 2) and applies to every host the bridge serves.

| Value | `tools/list` | Call |
|---|---|---|
| `refuse` | hidden | refused, nothing sent |
| `read-only` | listed, with a bridge line saying it is another principal's and runs with no write access; hidden on a host without `invocation-write-scope` | sent with `Restact-Write-Scope: none`; refused on a host without the token |
| `allow` | as today | as today |

The call-time check decides, at no new cost: every tool call already re-reads the addressed host's discovery with the call's own
bearer, so the marker, the interfaces and the token are fresh and are the caller's. The listing is advisory, as in D22: a stale
client list is caught at call time, and on the HTTP transport `tools/list` fans out with each host's own token, which need not be the
caller's. `call_function` and `call_action` have only the call-time layer.

After a scoped call the bridge checks the echo. A missing echo adds a warning; it arrives after the fact and
exposes only a server that breaks the draft. A `403` under a scope gets a note naming the variable, worded as "may be the
scope", because the refusal has no code of its own.

The scope sent is `none`. With the host also refusing other owners' `runs_as` frames and connectors under a scope, the action can read
and return a value, and only the covert channels the write scope names remain. Without a scope the only safe default is refusal, which is
why a host with the token defaults to `read-only` rather than `refuse`.

### D3. Whose verb it is

The bridge matches the concrete route it will send against the caller's fresh listing in the host's order (`resolve_route_entry`:
exact entry first, then the leftmost literal). The verb is the caller's only when the matched entry's ownership marker says so.
Foreign means a false or absent marker, no matching entry (the call tools' OPTIONS fallback, which is how an ancestor's
inherited verb or a root verb is reached, ADR-0118 H5), or a kind conflict.

**The marker (ruling 2)** is a per-route boolean on the discovery verb entry with its own feature token. It is not per object, since a
document that lists routes cannot hold that, and not on `$verbs`. Its name and token come from restact/restact#222: the member
`ownedByCaller` and the token `verb-owned-by-caller` (merged in the draft), each defined once as a constant. The marker tells a caller one bit about
itself and names no one. The bridge counts it only as the JSON value `true`; a string, a number or `null` is absent.

**No marker fails closed.** Older restactd, restact-js before it adopts the marker, and any other server get every stateful
action treated as foreign. Failing open ships nothing. A probe does not hold up: `:verb/meta` and `/policy` answer `403` to an
execute-only caller but `200` to anyone granted `read`, so readable is not owned; the policy body names an owner, but the bridge
cannot reliably learn its own subject (opaque or OIDC tokens, no who-am-I route); and each probe costs a blocking-read permit
(ADR-0175) and has the same race.

**Own actions that compose are foreign.** A composed callee resolves at call time by name and can be another principal's shadow, so a
caller's own action that imports `compose` (the interface, or a non-empty `callGraph`) is not provably the caller's code end to
end. Under `read-only` it is scoped to none, or refused where the token is absent; under `refuse` it is refused; `allow` is the
escape. One predicate decides it: owned and not composing.

**Rules that fail closed on an uncertain match.** A route containing `%` selects no entry and is foreign, because the host decodes
it and the bridge cannot say which route it names. Two entries of the same host and shape that match one route (a duplicate or an
equal-rank tie) make it foreign, since the bridge cannot tell which entry the host would run. A route whose object part has an empty
segment (a leading `/`, a `//`, or a `/` just before the `:`) selects no entry and is foreign: the host drops empty segments, so
the bridge would match a template the host resolves elsewhere. The bridge does not canonicalise the route to rescue it.

**Shadowing (ADR-0118 D9).** A shadow the caller may execute is its own listed route, and the exact entry beats the template, so a
per-route marker catches it as long as the bridge matches the concrete route and never the template the tool was built from.

### D4. Delegated bearers

The bridge parses no token and needs no change. The host computes the marker for the grant's subject and the gate applies. A
write grant reaches everything its subject can, so the gate still matters, and the scope and the grant both apply (ADR-0188 D3). Under a read-only grant the host refuses every action `delegation-bound` before it runs; the gate adds nothing there and
does no harm.

## Rulings

Each as recommended:

1. The variable and its default, `read-only`, which refuses on a host without `invocation-write-scope`.
2. The marker is a per-route boolean with its own token; the race and inherited-verb cases wait for restactd#390's pin.
3. The restactd change merges after the restactd side of restact/restact#222. It is built now; the marker path is tested with mocked
   discovery, and the black-box suite exercises the marker-absent fail-closed path until the host emits the marker.
4. Accessor dispatch through `put_object` and `delete_object`, and registration targets, are included.
5. No bearer, no gate.
6. `confirm` is deferred; no rmcp feature changes here.
7. This ADR is 0190 (0189 belongs to restactd#1875).

## Alternatives considered

- **Probe the policy or meta routes for the owner.** Rejected in D3: readable is not owned, the bridge cannot learn its own
  subject, each probe costs a permit and the race remains.
- **Scope to the bound object only** (`docs/42` for `docs/42:render`). Rejected: if that object is the verb owner's and grants the
  caller write, the verb reads the caller's data (reads are unscoped) and writes it there for its owner.
- **Take the scope from a tool argument.** Rejected: the header stays with the harness, not the model.
- **An operator prefix list** (`RESTACT_MCP_FOREIGN_SCOPE`). Deferred; it can come later if `read-only` proves too tight.
- **Fail open without the marker.** Rejected: it would ship a gate that gates nothing on every server that predates the marker.
- **`confirm` (elicitation) now.** Deferred (ruling 6). It needs rmcp's `elicitation` feature on 2025-06-18 and 2025-11-25 sessions,
  and on 2026-07-28 an `InputRequiredResult` round trip with client-held state that must be bound to bearer, host, route and
  input, which needs rmcp's `request-state` codec and a per-process key. That widens dependencies (`hmac`, `zeroize`, `url`) and
  adds two code paths, so it comes back to a maintainer when taken up.
- **Default `refuse`.** Rejected where the scope exists: it would end every cross-principal action that only reads.

## Consequences

- The default narrows the bridge: another principal's stateful actions can no longer write through it unless the operator sets
  `allow`. `allow` restores today's behaviour.
- On a server that does not emit the marker, every stateful action sent with a bearer, the user's own included, runs read-only
  (or is refused where the token is absent) until the operator sets `allow`. Merging after the host side of #222 keeps restactd users from seeing this. If
  #222 slips past the public release, the default ships anyway: own actions then run read-only on an authenticated bridge, a
  cost to usability and not to security.
- Residual: a shadow deployed between the discovery read and the call runs unscoped, and a caller's own verb reached through
  the ancestor walk counts as foreign (a false positive, not a hole). restactd#390's pin (the bridge pins the defining pattern of
  every action it treats as its own; a mismatch is `412` with nothing changed) closes both and is ruled post-release.
- Residual: an inherited accessor reaching `put_object` on a host without the token is not refused (D1).
- The gate is client-side, so storage backends do not enter into it. Host parity for the scope is restactd#1853's.

## Channel reach

- **The `restact mcp` bridge:** the whole change, including `tools/list`, `call_function`, `call_action`, the data tools and registration.
- **HTTP API and host:** unchanged by this ADR. The marker is a separate standard change (restact/restact#222).
- **The `/mcp` facet:** unaffected; its harness sets the header itself.
- **`plugins/` skills and cheat-sheets:** `restact-client`'s README (bearer setup) and the `restact-data-plane` skill describe the variable and the effect of its default.

## Residual risk

- A server that advertises the marker but computes it wrongly makes the gate wrong in the same direction; the gate trusts the
  host's statement about the caller's own verbs.
- The inert list is a closed set of interfaces. A new ambient interface added to the WIT world is stateful here until the list
  is extended.
- Reads are never scoped, so a foreign action under `read-only` can still read what the caller can and return it.

## References

- restactd#1844, #1845, #1851, #390; restact/restact#222.
- ADR-0031, ADR-0037, ADR-0043, ADR-0095, ADR-0118 (D9, H5), ADR-0175, ADR-0188 (D3).
- `cli/docs/mcp/DESIGN.md` D22, new D34; `cli/src/mcp/`.
