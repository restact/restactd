---
status: accepted
amends: [30, 208]
summary: >-
  Under strict binding, DELETE of an object is refused 409 object-binding, removing nothing, while its cascade would
  remove a verb that runs as its owner or holds the invoker grant. The problem lists those verbs in
  restact_blocking_verbs. The owner deletes them first. Other verbs go too, except as ADR-0222 says. The cascade
  needs a
  direct delete's authority, and object-binding is always 409.
---
# ADR-0217 — An object's DELETE does not remove an elevated verb (restactd#2190)

A `DELETE` that carries `_cascade=refuse` is refused while it would remove any verb, and `restact_blocking_verbs`
then lists them all ([ADR-0219](0219-an-object-delete-can-refuse-to-cascade.md)).

**Status.** Accepted 2026-12-22, approved by Chris Byrd. · **Date:** 2026-12-22 · **Amends:** ADR-0030 (the cascade),
ADR-0208 (the status of `object-binding`) · **Feature token:** none; the rule is part of `object-binding` ·
**Driven by:** restactd#2190, restactd#2335, restactd#2278 · **Relates to:** ADR-0044, ADR-0084, ADR-0109, ADR-0187,
ADR-0199. The Objects draft and one registry row changed with it (restact/restact commit `b9b1c47`). No `wit/` or
x-restact schema change.

## Context

Under `strict` binding, DELETE of an object removes every definition anchored at it, after checking that the caller holds
`manage` on each (ADR-0030, ADR-0060 D3). The answer is `204` and says nothing about the verbs. A verb deployed with
`runs_as=owner` (ADR-0044) or the invoker grant (ADR-0084) lends its owner's authority or shows the original caller, and only
its owner may replace its code. Its removal by cascade is invisible to anything that watches the verb plane. Listing the
verbs first does not help, since one can be deployed between the listing and the DELETE.

## Decisions

**D1. The refusal.** The DELETE is refused `409` `object-binding`, and nothing is removed, while the anchored set read under the
object's lock holds a record with `runs_as_owner` or `invoker_grant`. Ownership is not part of the condition.

**D2. What the caller is told.** `restact_blocking_verbs` lists the definition paths, sorted, at most 16; an array of 16 may be
incomplete. The detail gives the count and the first path, says that a plain retry fails, and says to delete the verbs first.
Only a caller authorized to remove every anchored verb (D7) gets this far, so the list shows nothing discovery would not.

**D3. No acknowledgement.** No parameter lets the DELETE take the verbs along. Each elevated verb is removed by its own
`DELETE :verb/code`. An acknowledgement that names the verbs can be added later without breaking a client.

**D4. Order.** After existence, `$policy.delete`, the anchor authority, the authority over the verbs (D7), the preconditions
and the secrets-mount pre-check. Before `governing-anchor` and before the `onDelete` boundary, tombstone, purge and every
removal.

**D5. Who it applies to.** Every HTTP caller, delegated and write-scoped ones included. A verb's own delete keeps the wider
refusal of ADR-0208.

**D6. A plain rule.** No token, switch or compatibility mode. `implicit` binding is unaffected.

**D7. The cascade needs the authority of a direct verb delete** (restactd#2335, part of the same change). Where the object
carries stored verbs, its DELETE needs for each what `DELETE :verb/code` needs: `manage` on the verb, ownership of the object
and write access to it. A path that holds no object needs only `manage` on each verb. Any one missing refuses the whole DELETE, as `403`, or `404` for a caller who cannot read the object.
The refusal names a verb only if the caller's discovery shows it. A refusal over verbs the caller cannot discover names none
and does not count them. An object with no stored verb is decided by its `delete` list as before.

**D8. `object-binding` answers `409` everywhere** (restactd#2278, part of the same change). The host's row for the code moves
from `422` to `409`, so a verb that passes on the refusal of its own `delete` or `delete-at` answers `409` too.

## Alternatives considered

- **Refuse for every verb.** Simplest and equal to ADR-0208, but it ends the cascade for ordinary verbs.
- **Also hooks and verify-gated verbs.** Matches the owner-only replacement list. Hooks are common on ordinary objects, so the
  extra step would be routine.
- **An acknowledgement in the first version** (`removeVerb=<path>`, repeatable). One request in place of N, but a second way on
  the wire to remove an elevated verb, which every guard must learn. The cascade is not atomic, so nothing else is gained.
- **`force=true`.** Does not say which verbs, and covers one deployed after the client looked.
- **Report the verbs in the `204`.** The verbs are already gone.
- **A new error code.** Same meaning as `object-binding`, with one more row to learn.

## Consequences

- Removing an elevated verb always takes a request that names it.
- An object with N elevated verbs takes N + 1 requests to remove. If a teardown stops part-way, the object stays with fewer
  verbs.
- A caller on the `delete` list who owns the anchored verbs but does not own the object, or may not write it, cannot
  remove them by deleting the object.
- `?meta=access` still answers `delete` from the object's effective policy and the anchor authority (ADR-0199, ADR-0201). It does not cover
  the verbs, so it can be `true` where D1 or D7 refuses the DELETE.
- restact-js is to apply the same rule to `runs_as=owner`. It has no invoker grant.

## Channel reach (consumer ADR-0052)

- **HTTP API:** the rules themselves.
- **`restact`:** `rm` prints the listed verbs.
- **`restact mcp`:** `delete_object` returns the problem with its members. Its description sends the model to `delete_verb`
  where the bridge lists that tool, so `RESTACT_MCP_ALLOW_DEPLOY` decides whether an elevated verb can be removed.
- **MCP facet:** no delete tool, so no change.
- **Plugins:** the data-plane, HTTP basics, publish-verbs and build-application sheets.

## Residual risk

- A holder of the owner's token can still delete the verbs one by one. The rule makes that visible and does not prevent it.
- A hook or verify-gated verb that carries neither option, and has no closed data property over stored objects
  ([ADR-0222](0222-a-closed-data-property-is-kept.md)), still goes with the object unannounced.
- Rewriting an elevated verb without the option and then deleting the object takes two requests; the first is a code write that
  names the verb.

## References

restactd#2190, restactd#2188, restactd#2278, restactd#2314, restactd#2335. Objects draft, "Object Binding". Code:
`host/src/wasm_exec/data.rs` (`delete_checks_locked`).
