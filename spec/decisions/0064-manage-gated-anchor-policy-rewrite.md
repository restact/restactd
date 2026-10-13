# ADR-0064 — Manage-gated anchor `$policy` rewrite: closing the anchor-seizure hole

- Status: accepted
- Date: 2026-07-21
- Amends: [ADR-0062](0062-prefix-inherited-object-policy.md)
- Feature token: `object-policy-inheritance` (unchanged — no new token; this is a semantics
  tightening of the existing flag)
- Env flag: `RESTACT_POLICY_INHERITANCE=1` (unchanged, off by default)

## Context

ADR-0062 introduced prefix-inherited object policy: a stored `$policy` record marked
`inherit:true` becomes a **governing anchor** whose policy governs an entire subtree, with the
`owner`/`prop:` matchers resolving against the *anchor's* `$owner`. Rule 3 ("Manage-tightening")
correctly gates writes to a **descendant's** own `$policy` on the anchor's owner — an editor
admitted to `write` by the anchor cannot un-private a child by writing `$policy:{}` on it
(`authorize_governed_policy_write`, `host/src/wasm_exec/data.rs:1444-1463`).

ADR-0062 §"Manage-tightening" explicitly left the anchor's **own** `$policy` write-gated exactly
as ADR-0031, by design, reasoning: "the ancestor walk from the anchor's path finds no marked
ancestor above it, so it is gated by its own `write` policy exactly as ADR-0031." That asymmetry
is a hole once the feature is exercised as designed (tabularasa M8's "share a workspace" use
case): the anchor's own `write` list is not necessarily `[owner]` — it commonly contains editors
the workspace owner wants to admit write access to the *tree*. Any principal in that `write` list
can `PUT` a new `$policy` onto the anchor object itself — rewriting the grant matrix, clearing the
`inherit` marker, or blanking it to `{}` — with **no additional authority than ordinary write
access**. Concretely: alice creates workspace root `ws` with
`$policy:{"inherit":true,"write":["owner","sub:bob"],...}`; bob (an editor, not the owner) can
immediately `PUT ws {"$policy":{"inherit":true,"write":["bob"],"read":["bob"],...}}` and now
governs the entire tree — alice still holds `$owner` (ADR-0034 kept transfer current-owner-only; ADR-0111 later superseded that, ownership is now fixed and there is no transfer)
and can still manage *descendants* she personally owns, but she has lost write/policy control of
the root she created, with no in-band path back (she cannot even write `ws`'s own `$policy` to
revert bob's change, because the *current* record — bob's — has demoted her out of `write`, and
`authorize_governed_policy_write` only ever looks at ancestors *above* `ws`, never at `ws` against
itself).

This is a governance seizure, not a mere permission overreach: it lets a `write`-admitted
principal escalate to functional ownership of the tree's rule set. It was found by tabularasa's
M8 security audit while designing the "share a workspace" flow the feature exists to serve — the
first real consumer to grant `write` on a root to someone other than its owner.

## Decision

Extend ADR-0062's own manage-tightening principle — "a governing record is management state;
write authority is not governance authority" — from governed *descendants* to the anchor record
**itself**. When an object's own CURRENTLY STORED `$policy` carries `inherit:true` (it is a
governing anchor, by ADR-0062's `object_policy_marked_inherit` predicate), any `PUT` that writes
`$policy` on that SAME object — rewrite, re-mark, un-mark, or a `{}` clear — is a **manage** act
(the same `Action::Manage`/`Subject::Owner` spirit ADR-0060/ADR-0062 already use) requiring the
caller to match the object's own `$owner`, not mere membership in the (current or incoming)
`write` list.

### Semantics

- **Gated on the feature flag.** `RESTACT_POLICY_INHERITANCE=1` off → behavior byte-identical to
  today (an inert `$policy` record — the flag being off means `inherit` was never a live
  concept — stays governed by the plain ADR-0031 write gate). The whole feature, including this
  tightening, is opt-in.
- **Gate condition.** Read the object's CURRENT (pre-write, freshly reloaded under the write lock)
  stored `$policy`. If it parses and `object_policy_marked_inherit` is true, the write is manage-
  gated. The check is on the *current* record, not the incoming payload — an editor cannot dodge
  the gate by submitting an unmarked replacement (that is precisely the un-marking case this
  closes) or bypass it by submitting a differently-shaped marked one.
- **Manage authority.** The caller must match the object's own `$owner` (current stored value,
  `Subject::Owner` semantics — the anonymous-owner special case matches the rest of the codebase).
  Not the anchor of some *other* governing record — this is the anchor's OWN owner, which is what
  makes this a straightforward extension: an anchor is, from its own perspective, a bare object,
  and "manage-gate `$policy` writes against the object's own owner" is exactly
  `authorize_governed_policy_write`'s rule with the roles of "governed descendant" and "governing
  anchor" collapsed onto the same path.
- **Data-property writes unaffected.** Only the `$policy` key on the anchor is manage-gated; a
  `write`-admitted editor still writes ordinary data properties on the anchor object exactly as
  before (gated by the anchor's own effective write policy, unchanged).
- **First write of a marked record.** Creating a *new, unowned* object with an incoming
  `$policy:{"inherit":true,...}` is unaffected — first-writer-owns proceeds exactly as today
  (`host/src/wasm_exec/data.rs:1610`'s unowned-object skip in `check_object_write` is unchanged);
  there is no CURRENT record to be manage-gated against yet.
- **Composes with descendant manage-tightening.** The existing `authorize_governed_policy_write`
  rule (a descendant governed by a marked ANCESTOR requires that ancestor's owner) is untouched.
  If an object is BOTH a governed descendant of some ancestor anchor AND itself a marked anchor
  for its own subtree (nested anchors), a `$policy` write on it must clear BOTH gates — in
  practice both resolve to an owner check (the ancestor's owner, and this object's own owner,
  which may differ), and either denial fails the write.
- **Unmarked stored records unchanged.** An object whose current `$policy` is stored but NOT
  marked `inherit:true` is untouched — the plain ADR-0031 write-gated `$policy` rule applies
  exactly as before this ADR and exactly as ADR-0062 left it for ungoverned objects.
- **`$owner` transfer semantics untouched.** (Superseded by ADR-0111: ownership is now fixed and no owner-to-owner transfer exists; the text below is the historical description.) ADR-0034's current-owner-only transfer rule is
  orthogonal and unaffected; this ADR never grants or removes ownership, only tightens who may
  rewrite a marked record's contents.

### Rejected alternatives

- **Leave it write-gated (status quo).** Rejected — this is precisely the seizure hole described
  above; the feature's own headline use case (grant a non-owner `write` on a shared root) makes
  the hole load-bearing, not theoretical.
- **Owner-override (β) semantics instead — an anchor's write-admitted-but-non-owner principal may
  rewrite `$policy` but the *original* owner retains an unrevokable override.** Rejected for the
  same reason ADR-0062 rejected β for descendant governance: it is not what "manage" means
  elsewhere in the codebase (ADR-0060's redeploy ACL, ADR-0062's own descendant rule), it
  reintroduces a special-case override path with no clear precedent for how it composes with `$owner`
  transfer, and it still lets a non-owner rewrite the *grant matrix* (who else can write/read/
  delete) even if a phantom override protects the original owner's own access — the tree-wide
  blast radius of a rewritten anchor policy is the actual harm, not just the original owner's
  personal lockout.
- **Gate on `write` membership plus require the incoming record to preserve the caller's own
  access.** Rejected as needless complexity that still permits rewriting the *rest* of the grant
  matrix (revoking other editors, demoting fellow admins) — the harm this ADR closes is
  unauthorized governance-matrix mutation, not merely self-lockout.

## Compatibility

- **Flag off:** byte-identical to pre-ADR-0064 (and pre-ADR-0062) — no marked records are ever
  live, so this gate never fires.
- **Flag on, no marked anchor record ever created:** byte-identical — the gate only inspects the
  object's own CURRENT stored `$policy`; an object that never held a marked record never trips it.
  Unmarked `$policy` rewrites (the overwhelming majority of `$policy` writes even on an
  inheritance-enabled host) are untouched.
- **Flag on, a marked anchor exists:** the ONLY behavior that changes is who may rewrite, re-mark,
  un-mark, or clear THAT anchor's `$policy` — exactly the records whose integrity ADR-0062's
  feature exists to protect. A write-admitted-but-non-owner principal who could rewrite the
  anchor's `$policy` before this ADR can no longer do so; the anchor's owner is unaffected (they
  could already do this, and still can). No other write (data properties, on this object or any
  descendant; `$policy` writes on unmarked objects; `$policy` writes on governed descendants,
  already gated by the pre-existing rule) changes behavior.

## Implementation

- `host/src/wasm_exec/data.rs`: a new gate, `authorize_marked_self_policy_rewrite`, parallel in
  shape to `authorize_governed_policy_write` but evaluated against the object's OWN current attrs
  (no ancestor walk) — `Ok(false)` when the feature is off or the current record is absent/
  unmarked (today's ADR-0031 rule stands, unchanged); `Ok(true)` when marked and the caller
  matches the object's own `$owner`; `Err(Forbidden)` when marked and the caller does not.
  `write_object_props_pre` (the shared write core, ADR-0034/0046/0061/0062) calls it alongside
  the existing `authorize_governed_policy_write` whenever the incoming write touches `$policy`;
  either clearing its gate sets `policy_write_authorized`, which `check_object_write` already uses
  to skip the object's own write-policy `$policy` self-gate (the anchor/self owner may not be a
  member of the very list being rewritten). A denial from either check is a hard `Err` — the `?`
  short-circuit means "both apply → both must pass" falls out for free from sequencing, with no
  extra branching.
- No WIT/js-runner change — verbs remain forbidden to write `$policy` at any tier (ADR-0062 R2,
  unchanged); this is host-side gate-evaluation only, same as ADR-0062 itself.
- No store migration, no wire-format change, no new discovery token — this is a semantics
  tightening under the existing `object-policy-inheritance` feature token and env flag.

## Acceptance criteria

1. Flag off → an editor's rewrite of a marked record's `$policy` (a query that would be denied
   under this ADR when the flag is on) behaves exactly as at the pre-ADR-0064 rev: allowed.
2. Flag on, owner of a marked anchor may rewrite its `$policy` (including changing the grant
   matrix) and may clear it (`{}`).
3. Flag on, a `write`-admitted non-owner may NOT rewrite the marked anchor's `$policy` — denied
   `Forbidden` (403), the same denial mapping `authorize_governed_policy_write` uses.
4. Flag on, that same non-owner may NOT un-mark it either (write `$policy` without `inherit`) —
   the gate keys on the CURRENT record, not the incoming one.
5. Flag on, that same non-owner MAY still write ordinary data properties on the anchor (only
   `$policy` is manage-gated).
6. First write creating a new object with an incoming marked `$policy` on a previously-unowned
   path is unaffected (first-writer-owns).
7. Flag on, an UNMARKED stored `$policy` is unaffected — a `write`-admitted principal may still
   rewrite it (today's ADR-0031 behavior, unchanged).

Coverage: `wasm_exec::data::tests::*` (new unit tests alongside the existing ADR-0062 manage-
tightening/override suite) and `http_tests::policy_inheritance_*` (end-to-end, real router, HS256
auth) — see the accompanying PR for the full list.

[ADR-0031]: 0031-object-policy-inheritance-accessors.md
[ADR-0034]: 0034-object-ownership-transfer-and-raw-policy.md
[ADR-0060]: 0060-verb-redeploy-write-acl.md
[ADR-0062]: 0062-prefix-inherited-object-policy.md
