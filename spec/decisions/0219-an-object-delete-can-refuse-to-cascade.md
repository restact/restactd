---
status: accepted
amends: [217]
summary: >-
  DELETE of an object takes ?_cascade=refuse (feature delete-refuse-cascade): while the delete would remove any verb it
  is refused 409 object-binding, lists the verbs and removes nothing, decided under the object's lock. With deploys
  off, the MCP bridge sends it, and refuses the delete on a strict host that lacks the feature.
---
# ADR-0219 — An object's DELETE can refuse to remove verbs (restactd#2336)

**Status.** Accepted. Accepted by: Christopher Byrd, 2026-12-23. · **Date:** 2026-12-23 ·
**Amends:** ADR-0217 (which verbs block a delete that asks) · **Feature token:** `delete-refuse-cascade` (new) ·
**Driven by:** restactd#2336 · **Relates to:** ADR-0030, ADR-0199, ADR-0207, ADR-0208, ADR-0216. The core draft, the
Objects draft and the feature-token registry change with it (restact/restact commit `d16f1169b`), and so does the
x-restact `featureToken` enum. No `wit/` change.
Amended 2026-12-25 for restactd#2562: a verb property refuses the parameter ([amendment](#amendment-2026-12-25-restactd2562-a-verb-property-refuses-the-parameter)).

## Context

Under `strict` binding, DELETE of an object removes the verbs anchored at it. ADR-0217 refuses that for verbs that run as
their owner or hold the invoker grant; ordinary verbs still go with the object. An operator who sets
`RESTACT_MCP_ALLOW_DEPLOY=false` on the `restact mcp` bridge expects its agents to leave verbs alone, and
`delete_object` removes them. The bridge cannot check first: discovery hides verbs from a caller, and one can be
deployed between the check and the delete.

## Decisions

**D1. The request.** DELETE of an object takes the query parameter `_cascade` with the value `refuse`. While the delete
would remove any verb, it is refused `409` `object-binding` and removes nothing. `restact_blocking_verbs` lists the
verbs, sorted, at most 16, elevated or not.

**D2. Where it is decided.** At the point of ADR-0217 D4, under the object's lock and against the stored definitions, so a
verb deployed at the same time is either listed or refused for want of its object. Every caller without authority over
the object and each verb has been answered by then. The parameter changes no answer decided before this refusal. The
`governing-anchor` refusal comes after it.

**D3. Values.** Any other value, or two different ones, is `400` `invalid-input`, decided from the request alone. With
any other method on an object path (`PATCH` and `POST` without an accessor included), on the listing and on a verb call,
the name is unknown and refused the same way (ADR-0207, ADR-0216 D6). *Amended 2026-12-25:* so is any value on a
verb property ([below](#amendment-2026-12-25-restactd2562-a-verb-property-refuses-the-parameter)).

**D4. Where a delete removes no verb.** Under `implicit`, and where a deployed accessor serves the DELETE (ADR-0208), the
condition always holds. The accessor never receives the parameter. A secrets mount follows the rule of D1, before the
backend is called.

**D5. The token.** `delete-refuse-cascade` is advertised in both binding modes and has no switch, since the parameter can
only refuse.

**D6. The bridge.** With deploys off, `delete_object` reads discovery first, for every call. With the token it sends
`_cascade=refuse`. Without the token it sends a plain DELETE on a host whose binding is `implicit`, and also on one
whose document has no `objectBinding`, which the core draft reads as `implicit`. It refuses on a `strict` host and on
any mode it does not know. A discovery document that cannot be read refuses the delete. With deploys on, nothing
changes. The tool has no argument for the parameter.

## Alternatives considered

- **A request header field.** A server ignores a field it does not know, so an older server would delete the verbs. It
  also needs rows in the CORS registry. The core requires an unknown query parameter to be refused.
- **`Prefer`.** A preference may be ignored (RFC 7240), and this one must not be.
- **A precondition answered `412`.** Clients answer `412` by reading the entity tag again. The remedy here is to remove
  the verbs, which `object-binding` already says.
- **A member of `Restact-Write-Scope`.** The scope bounds paths, a server that has it today refuses other members, and
  the two limits would share one token.
- **A parameter without `_`.** It could be the name an accessor verb declares.
- **No token of its own, as part of `object-binding`.** Servers that ignore the parameter advertise that token already.
- **Refuse the cascade for everyone.** The simplest rule, rejected in ADR-0217: an ordinary verb is part of its object,
  and each client would have to remove verbs one request at a time.
- **The bridge refuses every object delete on a strict host.** It blocks deletes that remove no verb. It remains the
  answer only for a host without the token.

## Consequences

- An operator who turns deploys off keeps every verb, and agents can still delete objects that have none.
- The bridge makes one more discovery request per `delete_object` when deploys are off.
- With deploys off, the bridge refuses `delete_object` on a strict host that lacks the token.
- `_cascade` is the first `_` name the protocol defines.
- `Preconditions` gains a public field, so an embedder's exhaustive literal of it needs the new name.

## Channel reach (consumer ADR-0052)

- **HTTP API:** the parameter, the wider list and the token.
- **`restact`:** `rm` is unchanged; its user chose the delete.
- **`restact mcp`:** D6 and the tool's description.
- **MCP facet:** no delete tool, so no change.
- **Plugins:** the HTTP basics, data-plane, publish-verbs, build-application and conformance sheets.

Both executors share the code, since an object delete runs in the server process, and no store changes.

## Residual risk

- The bridge trusts discovery. A server that advertises the token and ignores the parameter, or a cluster that mixes
  versions behind one address, can still remove verbs.
- A strict host without the token that was `implicit` when the bridge read discovery can cascade.
- A client other than the bridge has the protection only if it sends the parameter.

## Amendment (2026-12-25, restactd#2562): a verb property refuses the parameter

Ruled by Nathan Byrd, 2026-12-25; the Objects draft says it since restact/restact#392.

A property route (`…:verb/code`, `policy`, `meta`, `props`, `history`, `rollback`) ignored its query, so
`DELETE …:verb/code?_cascade=refuse` removed a verb for a client that asked for the opposite. The name, with any value and in
any encoding, is now `400` `invalid-input` there, for every method but `OPTIONS`, and nothing changes.

- **Where.** In the dispatcher, from the request alone, so an absent verb and one the caller may not read answer alike. The
  refusals that come first are those of an invocation: authentication, a sub-token, a read-only delegation and an anonymous
  mutation. So do a body that repeats a member name or holds U+0000, and the `403` for a write to a native verb. A read of
  a native verb's property is refused like any other.
- **Paths that name no property.** A nested verb path keeps its `501`, which is decided before the query. An unknown property
  name is `400` with the parameter, since its `404` comes only after the verb is looked up.
- **Other names.** These routes still ignore every other query name, except `PUT …/code`, which takes none.

## References

restactd#2336, restactd#2562, restactd#2255; the core draft, "Object data (the noun)"; the Objects draft, "Object Binding"; RFC 7240.
