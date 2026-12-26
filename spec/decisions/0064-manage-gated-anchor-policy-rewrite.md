---
status: accepted
amends: [62]
summary: >-
  With policy inheritance on, any write of $policy on an object whose currently stored $policy
  carries inherit:true (a governing anchor) is a manage act requiring its owner, or, when a
  marked anchor sits above it, the nearest such anchor's owner alone (ADR-0200), not mere membership in its write
  list. The gate keys on the current record, not the incoming one.
---
# ADR-0064 — Manage-gated anchor `$policy` rewrite: closing the anchor-seizure hole

- Feature token: `object-policy-inheritance` (unchanged; a semantics tightening of the existing flag)
- Env flag: `RESTACT_POLICY_INHERITANCE=1` (unchanged, off by default)

## Context

ADR-0062 introduced prefix-inherited object policy: a stored `$policy` marked `inherit:true`
becomes a **governing anchor** whose policy governs a subtree, with `owner`/`prop:` matchers
resolving against the *anchor's* `$owner`. Its manage-tightening gates writes to a **descendant's**
own `$policy` on the anchor's owner (`authorize_policy_write` in `data.rs`), so an editor
admitted by the anchor's `write` cannot un-private a child.

ADR-0062 left the anchor's **own** `$policy` write-gated exactly as ADR-0031, reasoning that the
ancestor walk from the anchor finds no marked ancestor above it. That asymmetry is a hole once the
feature is used as designed ("share a workspace"): the anchor's `write` list commonly contains
editors the owner wants to admit to the *tree*. Any principal in that list can `PUT` a new
`$policy` onto the anchor itself with no authority beyond ordinary write access. Concretely: alice
creates workspace root `ws` with `$policy:{"inherit":true,"write":["owner","sub:bob"],...}`. Bob, an
editor, immediately `PUT`s `ws {"$policy":{"inherit":true,"write":["bob"],"read":["bob"],...}}` and
governs the entire tree. Alice still holds `$owner`, but she has lost write and policy control of
the root she created, with no in-band way back: the current record, bob's, has demoted her out of
`write`, and `authorize_governed_policy_write` only looks at ancestors *above* `ws`, never at `ws`
against itself.

This is a governance seizure, not a mere permission overreach: a `write`-admitted principal
escalates to functional ownership of the tree's rule set.

## Decision

Extend ADR-0062's principle ("a governing record is management state; write authority is not
governance authority") from governed *descendants* to the anchor record **itself**. When an
object's own CURRENTLY STORED `$policy` carries `inherit:true` (`object_policy_marked_inherit`),
any `PUT` that writes `$policy` on that SAME object (rewrite, re-mark, un-mark, or `{}` clear) is a
**manage** act (the `Action::Manage`/`Subject::Owner` spirit of ADR-0060/ADR-0062) requiring the
caller to match the object's own `$owner`. When a marked anchor sits above it, the caller must match that
anchor's owner instead, and the object's own owner is not asked
([ADR-0200](0200-nested-anchor-policy-managed-by-anchor-above.md)).

- **The anchor rules are gated on the feature flag.** With the flag off `inherit` is not a live
  concept, and the object's own owner sets `$policy` (ADR-0111).
- **Gate condition.** The object's current (freshly reloaded, under the write lock) stored
  `$policy`. The check is on the *current* record, not the incoming payload, so an editor cannot
  dodge it by submitting an unmarked replacement (the un-marking case this closes).
- **Manage authority.** The owner of the nearest marked anchor above the object, when there is one
  (ADR-0200). Otherwise the object's own `$owner` (`Subject::Owner` semantics; the anonymous-owner
  case matches the rest of the codebase).
- **Data-property writes unaffected.** Only the `$policy` key is manage-gated; a `write`-admitted
  editor still writes ordinary data properties on the anchor.
- **First write of a marked record** on a new, unowned object is unaffected (first-writer-owns):
  there is no current record to gate against.
- **Nested anchors.** A marked anchor below another marked anchor is managed by the one above it.
  Its own owner is not asked (ADR-0200).
- **Unmarked stored records unchanged.** The plain ADR-0031 rule applies.
- This ADR never grants or removes ownership (ownership is fixed, ADR-0111); it only tightens who
  may rewrite a marked record.

### Implementation

`ExecCtx::may_set_policy` in `wasm_exec/data.rs` (wrapped by `authorize_policy_write` on the write paths): the
nearest marked anchor's owner; with no marked anchor above, the object's own owner.
`write_object_props_held` calls `authorize_policy_write` whenever a write carries or removes
`$policy`; its `Ok(true)` sets `policy_write_authorized`, and `check_object_write` refuses a
`$policy` member without that flag, so the object's own write-policy never decides `$policy` (the
owner may not be in the very list being rewritten). A non-reader's ordinary member write asks the
same helper with empty attrs, the absent-path question, so write authority never depends on read. No WIT, js-runner, store or wire change; no new token.

## Alternatives considered

- **Leave it write-gated.** This is the seizure hole; the feature's headline use case (grant a
  non-owner `write` on a shared root) makes it load-bearing.
- **Owner-override (β):** a write-admitted non-owner may rewrite `$policy` but the original owner
  keeps an unrevokable override. Rejected for the reason ADR-0062 rejected β: it is not what
  "manage" means elsewhere (ADR-0060, ADR-0062), it adds a special-case override path, and a
  non-owner could still rewrite the whole grant matrix. The tree-wide blast radius of a rewritten
  anchor policy is the harm, not just the owner's lockout.
- **Gate on `write` membership but require the incoming record to preserve the caller's access.**
  Needless complexity that still permits revoking other editors and demoting fellow admins.

## Consequences

- Flag off, or on with no marked anchor ever created: byte-identical. With a marked anchor, the
  only change is who may rewrite, re-mark, un-mark or clear THAT anchor's `$policy`; the owner is
  unaffected, and no other write changes behavior.
- Invariants pinned by tests (`wasm_exec::data::tests`, `http_tests::policy_inheritance_*`): flag
  off allows an editor's rewrite; the owner may rewrite or clear; a non-owner is denied 403 on
  rewrite and on un-marking; a non-owner may still write data properties; an unmarked stored
  `$policy` stays the object owner's.

## Channel reach

Object data plane (`PUT`/`PATCH` of `$policy`). Verbs cannot write `$policy` at any tier
(ADR-0062 R2).

## Residual risk

A nested anchor's owner cannot change the inner record alone; only the owner of the anchor above
can.

## References

ADR-0031, ADR-0060, ADR-0062, ADR-0111.
