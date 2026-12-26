---
status: accepted
amends: [62, 158, 201]
summary: >-
  With policy inheritance on, DELETE of an object whose stored $policy is marked inherit needs the authority a
  $policy write needs there, beside the delete list, and is refused 409 governing-anchor, removing nothing, while a
  stored descendant takes its effective policy, or an inherited entry of it, from it or the bounded check cannot tell.
---
# ADR-0199 — Deleting a governing anchor (restactd#2241)

**Status.** Accepted 2026-12-19 by Nathan Byrd · **Date:** 2026-12-15 · **Feature token:** none; the rule is part of
`object-policy-inheritance` · **Driven by:** restact/restact#314, restactd#2241 · **Amends:** ADR-0062, ADR-0158, ADR-0201 ·
**Relates to:** ADR-0030, ADR-0085, ADR-0118, ADR-0143, ADR-0159. Adds the error code `governing-anchor` (`409`) to
the Objects draft; no `wit/` change.

A write that makes an object newly governed holds the anchor, so it and the anchor's delete run one after the other
([ADR-0209](0209-a-write-below-a-governing-anchor-holds-the-anchor.md)).

## Context

A marked anchor (`$policy` with `inherit: true`, ADR-0062) supplies the whole effective policy of every descendant
that stores no `$policy` and has no nearer anchor. `object_delete` checked the effective `delete` list and never
looked below the object. After the delete, each such descendant resolved to the next anchor above or to none, so that
its own owner decided about it.

- A principal on the anchor's `delete` list who is not its owner could take a subtree out of the control of the
  anchor's owner with one `DELETE`. Writing the anchor's `$policy`, which has the same effect, is reserved to its owner (ADR-0062 Q3,
  ADR-0064).
- An owner could do it by accident and got an ordinary `204`.
- The delete left objects at paths that governed creation (ADR-0085) would not let anyone create: no anchor above
  them and no policy of their own.

ADR-0158 D4 took the first effect as given and bounded one of its consequences: the deleted anchor leaves a
tombstone so the descendants' earlier events do not replay to their new readers.

## Decision

On a host with `RESTACT_POLICY_INHERITANCE` on, for an object whose stored `$policy` parses and is marked `inherit`:

- **D1. Authority.** The delete needs `may_set_policy` for that object beside the effective `delete` list: the
  owner of the nearest marked anchor above it when there is one, else the object's own owner (ADR-0200). A caller without it
  gets `403`, or `404` when they may not read the object, as for a caller the `delete` list refuses. The answer is
  the same whether or not anything lies below, so it says nothing about descendants.
- **D2. Refusal.** The delete is refused `409` (`governing-anchor`), removing nothing, while a stored object below
  the anchor has no `$policy` attribute, or one whose `read` list holds `inherited` (ADR-0062), and no marked anchor
  between it and the anchor. A descendant that stores any other `$policy`, marked or not, parseable or not, does not
  block; one below an unmarked policy does, because an
  unmarked policy governs only its own object.
- **D3. Order.** D1 is decided with the delete authority. D2 is the last refusal: after the strict-binding verb
  authority (ADR-0030), the preconditions and the secrets mount's own checks, and before the `onDelete` boundary
  (ADR-0143), the tombstone and any removal. A refused delete publishes nothing. Only a caller every other check
  admits can learn from the `409` that a governed descendant exists.
- **D4. Bound.** The walk reads the stored objects below the anchor in path order, through the paged prefix query
  the listing uses, and stops after 10,000 rows, the bound of the object query scan and of the ancestor-creation
  probe (ADR-0118). At the bound the delete is refused with the same status, code and detail. The detail names no
  descendant; the operator log names the first governed object, or says the bound was reached. The walk ends by the
  request's deadline, as `timeout`.
- **D5. Exits.** The owner deletes the governed descendants, gives each a `$policy` without `inherited`, or rewrites the anchor's
  `$policy` without the marker (or removes it with `"$policy": null`). An unmarked object is deleted under the
  `delete` list alone. Un-marking moves the same descendants to the default; it is a `$policy` write, already the
  owner's act, and this ADR does not change it.
- **D6. Where it is enforced.** In `object_delete_locked`, the one body behind `DELETE /act/<obj>` and the secrets
  mount delete, in-process and through the isolation parent. A verb's
  `delete`/`delete-at` (ADR-0208) call the same body. In an atomic frame the governing-anchor check counts creates
  pending in the same frame, so a verb that creates a descendant and then deletes its marked anchor is refused as if the
  descendant were stored. An atomic write set that would be discarded silently answers `409 conflict` when it held a
  delete (ADR-0208 D5). Operator clean-reset
  and offline restore replace the whole store and are not deletes of an object.
- **D7. With inheritance off** nothing is an anchor, and D1 and D2 do not apply. The tombstone of ADR-0158 D4 is
  still written for a marked policy.
- **D8. A folder that hands reading down, or shields what is below it.** Where the delete would give an object below new
  readers, it is refused with the same status, code, order and bound, with inheritance on or off
  ([ADR-0226](0226-new-objects-are-private.md) D5). The `delete` list alone is the authority there.

## Effect on ADR-0158 D4

A deleted marked anchor does not hand a stored descendant to the default policy, since the delete is refused while
one exists. The tombstone stays. It covers what D2 cannot see: events published on a path below the anchor that held
no stored object at the deletion, and an object created or re-created there afterwards, which then resolves to the
default while the log still holds what was published under the anchor. Moving a floor takes owner authority over its
`$policy` (ADR-0158); D1 makes delete authority over a marked anchor the same.

## Effect on ADR-0201 D1

The `delete` list alone is not the decision `DELETE` makes: for a governing anchor with inheritance on, the caller
also needs the authority to write its `$policy`. So the `delete` member of `?meta=access` (ADR-0201 D1) is
`allows_delete` and that anchor authority (`may_set_policy`, the same check as
`host/src/wasm_exec/anchor_delete.rs`), which is ADR-0201's own rule that each member is the decision the real gate
makes. The `409` `governing-anchor` refusal for stored descendants is not an authority decision and stays out of the
facet: `delete: true` can still meet it.

## Consequences

- A client that deletes a workspace root by deleting the anchor first gets `409`. It deletes bottom-up, or un-marks the
  anchor first.
- An anchor with more than 10,000 stored descendants, none governed, cannot be deleted while marked. Its owner
  un-marks it and deletes it.
- A creation below the anchor and the delete of the anchor run one after the other, and the walk sees every object
  stored before it (ADR-0209).
- On the delete of a marked anchor only, the descendant walk costs one paged listing of keys per 500 rows, plus the
  reads that load their records about 4 MiB at a time.

## Compatibility

The change tightens existing behavior without a token (restact/restact CONTRIBUTING, "A wire change"). In this
repository the only deletes of an anchor that still governed a stored descendant were the ADR-0158 D4 tests
(`host/src/tests/replay_floor_tests.rs`, `scripts/replay-floor-test.sh`). The Rust tests give the delete an empty
descendant query, through a `FaultStore` hook, to exercise the tombstone alone. The shell suite publishes below
the anchor on a path that holds no stored object, deletes the anchor, then stores the object. No example, script,
CLI command, bridge tool or conformance check deleted one, and none deleted an anchor as a non-owner on its `delete`
list.
