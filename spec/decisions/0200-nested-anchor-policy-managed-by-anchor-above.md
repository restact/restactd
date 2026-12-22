---
status: accepted
amends: [31, 34, 62, 64]
summary: >-
  With policy inheritance on, a marked anchor above an object manages that object's $policy, set, clear and
  readback, whether or not the object is itself a governing anchor; the nearest such anchor's owner alone holds it.
  The object's own marker no longer enters the decision, so a nested anchor of another owner stops being frozen.
---
# ADR-0200 — A nested governing anchor's policy is managed by the anchor above it (restactd#2184)

**Status.** Accepted 2026-12-15; rule A approved by Chris Byrd, 2026-12-15, on restactd#2184 · **Date:** 2026-12-15 ·
**Amends:** ADR-0031 and ADR-0034 (the "its own owner too" clause), ADR-0062, ADR-0064 (the "Composes with descendant manage-tightening" bullet and its Residual risk line) ·
**Feature token:** `object-policy-inheritance` (unchanged) · **Driven by:** restactd#2184 ·
**Relates to:** ADR-0111, ADR-0118, ADR-0158, ADR-0052. No `wit/`, x-restact schema, registry or draft change.

## Context

ADR-0064 made rewriting a marked anchor's own `$policy` a manage act that needs the anchor's own owner. It also said
an object that is both a governed descendant and a marked anchor "must clear both gates". With
`RESTACT_POLICY_INHERITANCE` on, `may_set_policy` therefore admitted a write of X's `$policy` only when the caller
owned the nearest marked anchor above X and, when X's stored record was itself marked, also owned X.

When X is marked and its owner differs from the owner of the anchor above it, no principal satisfies both. Nobody
can set, clear or un-mark X's `$policy`, its own owner included, and nobody can read it back, because the
`?meta=policy` readback follows the same decision. Each owner is refused with a detail that blames the other. The
only way out is an operator reown, or deleting the object and losing its subtree.

Two owners can end up nested like this:

1. The outer owner marks an object another principal created under the outer anchor. The mark succeeds, because the
   second owner is checked against the current record, which is still unmarked; every later change is refused.
2. A principal marks its own object under another principal's unmarked object, and that principal later marks its
   own ancestor. The reverse order is refused `409` `ancestor-claim` by ADR-0118.
3. A marked record was written while the flag was off.
4. An operator moved one of the two owners.

The Objects draft already names one manager: writing a descendant's own `$policy` under a governing anchor "is a
manage act that MUST require the anchor's owner, in place of the descendant's own". Nothing there exempts a
descendant that is itself marked. The core draft ties the readback to whoever may set the policy, so one manager per
object is the draft's model, and the both-gates reading of ADR-0064 was stricter than the standard.

## Decisions

### D1 — The rule

With inheritance on and a marked anchor strictly above X, manage over X's `$policy` belongs to the owner of the
nearest such anchor alone, whether or not X is itself marked. This covers a `$policy` write, `"$policy": null`, a
creating write that carries `$policy`, and the `?meta=policy` and `?meta=policy&raw=1` readback.

Otherwise (no anchor above X, or inheritance off) it belongs to X's own owner, and a creating write at an
ungoverned path to its creator. ADR-0064's own-owner rule for a top-level anchor is unchanged, so the seizure it
closed stays closed. The marker on X's own record no longer enters the decision.

The change is exact. The admitted set differs from before only where a marked anchor sits above X, X's current record
is marked and the two owners differ: it goes from the empty set to the outer anchor's owner. Equal owners give the
same principal under both rules. Nobody loses authority, the inner owner gains none, and a principal admitted only by
a `write` grant gains none, because manage still means owning an anchor record.

### D2 — The refusal

A refused `$policy` write under a governing anchor names that anchor in its fixed detail only when the anchor's own
read admits the caller (the `check_creation_gate` test); otherwise it says it "requires the owner of its governing
anchor", so a caller who cannot read the anchor does not learn its path. With no anchor it says it "requires its
owner". The text carries no stored value and no principal.

### D3 — The readback follows

`?meta=policy` is answered to exactly the principals who may set the policy, as before. The coupling is unchanged,
so the outer owner reads back what it can now rewrite.

### D4 — Scope

The decision runs in the parent for every caller that reaches it, and the isolating executor hands the call to its in-process executor in the parent. The worker is not involved, so both
backends and every store answer alike. Verbs cannot write `$policy` at any tier and never reach `?meta=`. A
delegated read-only grant is refused every `PUT`, and a sub-token never reaches a `$policy` write. No environment
variable, wire format or store change; with `RESTACT_POLICY_INHERITANCE` off nothing changes.

## Alternatives considered

- **A\*: every marked anchor above X manages it.** Serves a depth-2 audit without a detour, but it names a set of
  managers, which is a normative draft change, and two managers of one record can race. It adds no authority rule A
  lacks: the outer owner can already reach a deeper level by un-marking the anchor between, becoming the nearest
  anchor owner of the level below. It stays open as a maintainer option, which is why conformance pins no refusal of
  the outer-outer owner.
- **B: the inner owner or the outer owner manages a marked descendant.** Contradicts "in place of the descendant's
  own", and lets an editor who owns a marked child govern a record the outer owner set (the hazard ADR-0062 closed).
- **C: a co-signed write or a propose and approve flow.** Reads "cooperation" literally, at the cost of new protocol
  state for an edge case.
- **D: the outer owner reads back but cannot write.** Does not make the record changeable, and splits the readback
  from the set decision the core draft couples.
- **E: a marked anchor is a boundary, managed by its own owner alone.** Locks the outer owner out of a subtree it
  deliberately delegated, and contradicts the draft.
- **Keep the conjunct only when X's owner marked X before the anchor above existed.** Needs a per-record history of who
  wrote the mark inside an authorization decision. Fragile.

## Consequences

- A marked anchor owned by another principal under an outer anchor stops being frozen: the outer owner sets, clears,
  un-marks and reads back its policy. Its own owner can no longer do so while the outer anchor stands.
- The host test that pinned both owners being required for a nested anchor changes meaning; it now pins the rule above.
- The Objects draft gets the editorial clarification "including a descendant that is itself a governing anchor" in
  the restact/restact change that carries restactd#2183's text. The host does not wait for it.
- Documentation: the `$policy` bullet in `docs/http-api.md` and the two plugin cheat-sheets say who manages a
  nested anchor.

## Channel reach (consumer ADR-0052)

HTTP data plane: `PUT` and `PATCH` with `$policy`, `"$policy": null`, and `?meta=policy` with or without `raw=1`. The
`restact mcp` bridge's policy and object-write tools proxy HTTP and see the new answers unchanged. The MCP facet has no
policy tool. The verb tier is unaffected. Seeding (ADR-0193) writes as anonymous through the same `object_put`, so a seed that sets only
`$policy` on a tenant's marked anchor under a seeded anchor now applies.

## Residual risk

- **Case 2.** Bob creates and marks `ws/bob` under alice's unmarked `ws`, and alice later marks `ws`. Before this
  decision bob's anchor was frozen, which kept alice out. Now alice can rewrite it and so read bob's subtree. This
  extends ADR-0062's prefix-squatting residual to marked anchors: alice already governs bob's policy-less objects
  there and manages bob's unmarked self-policies. Chris Byrd accepted it on 2026-12-15. The bounds are ADR-0062's:
  the feature is off by default, operators seed and own top-level prefixes, and `?meta=policy`'s `source` makes
  governance auditable. Added here: the ancestor guard forces the parent-first order, so bob chose to build under
  alice's object; ADR-0158's replay floor records the authorization change for subscribers; `?meta=provenance` shows
  alice as the last writer to anyone who may read the object.
- **Existence of an unreadable anchor.** A caller refused a `$policy` write under an anchor it cannot read learns
  that a governing anchor exists above the object, but not its path.
- **Depth 2.** The owner of the outermost anchor does not manage a marked anchor two levels down; the anchor between
  does. The outer owner reaches it by un-marking the middle anchor, editing, and re-marking, which briefly re-governs
  the middle subtree. A\* would remove the detour and stays a maintainer option; no conformance check pins the
  outer-outer refusal.

## References

ADR-0031, ADR-0034, ADR-0052, ADR-0062, ADR-0064, ADR-0111, ADR-0118, ADR-0158, ADR-0193; restactd#1320 (owner-only `$policy`), restactd#2184.
