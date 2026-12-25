---
status: accepted
amends: [20, 23, 31, 33, 42]
summary: >-
  A declared data property's ACL only narrows the object's own policy: a write needs the object grant AND the
  property ACL (then `final`), a read needs both, and `owner` in a property ACL is the object's owner. Inherited
  values read only as a direct read of the ancestor holding them would (amended 2026-10-19). One helper,
  data_member_object_grant, enforces the write side.
---
# ADR-0112 — A declared data property's ACL only narrows the object's policy

Driven by restact#284. No feature token (a tightening of an existing rule, as in ADR-0111 D6); no env flag.
Amends ADR-0031 (a declared property's ACL is no longer "authoritative" or "independent of object ownership"),
ADR-0023 (first-writer-owns: a declared property follows its own write ACL AND needs the object grant),
ADR-0033 (`set-at`'s per-property write ACL also needs the object grant) and ADR-0020 (the `acl` bullet).

## Context

A declared property's ACL REPLACED the object's `$policy.write` for that member. So any principal who
could declare a property on a verb whose route reached another principal's objects could open them:
carol deploys a verb and declares `{name, acl:{write:[public]}}`, and bob's `PUT` of that member on
alice's owner-only object answered `204`. The same declaration could hide a member from its owner (a
read ACL), wedge it `final`, or inject a default into objects it never stored. The draft was
internally inconsistent: §Object data said a declared member "additionally" follows its ACL, while the
`$policy` row said it "follows its own".

## Decisions

- **D1 — Write.** For an instance-scope member `n` on object `O`, principal `P` may write `n` iff, in
  this order: (1) the object grant holds (below); (2) the property's `acl.write` admits `P`; (3) the
  member is not already set when `final`. The object grant is the exact predicate an undeclared member
  passes today: if `O` has a recorded `$owner`, `O`'s EFFECTIVE `$policy.write` (own, else the
  governing anchor's, else default) must admit `P`; an existing object with no `$owner` and a write
  that creates `O` pass here (first-writer-owns and the creation gate decide).
- **D2 — Read.** `P` may read `n` iff `O`'s effective `$policy.read` and `acl.read` both admit `P`; a
  denial reads as absent. `get-at`'s `shared` arm gains the addressed object's read gate.
- **D3 — Order and errors.** Object grant, then ACL, then `final`. Each denial is `403 forbidden`, and
  the object-grant denial uses the undeclared arm's message, so a caller cannot tell which gate
  refused it and only a principal holding both grants can learn that a `final` member is set.
- **D4 — `shared` scope.** A `shared` member belongs to its declaration, not to an object: writes are
  gated by the ACL and `final` only; a read through an object path additionally needs that object's
  `read`.
- **D5 — `owner`.** `owner` in a property ACL is the OBJECT's `$owner` (an ownerless existing
  object is owned by `anonymous`, ADR-0111; on a creating write, the writer), never the declaring
  verb's owner. No owner exception to a denied read. *Note 2026-10-19 (restact#407): for an
  inherited value, "the object" is the ancestor holding the value (Amendment A1); the declared
  default stays gated against the inheriting object (A2). For a `shared` member (D4), the code
  resolves `owner` to the declaring verb's owner (`object_get_at_in`, `buffered_prop_read`). That
  records current behaviour only; whether D5 states it as the rule is open (#295 M2).*
- **D6 — Inherited values.** A value inherited from an ancestor needs the caller's read on the
  ancestor that holds it (that ancestor's own or governing `$policy.read`); an unreadable ancestor
  reads as absent and the next one, then the declared `default`, applies. This holds on the data
  plane, `get-at`, and a verb's bound `get`. *Amended 2026-10-19 (restact#407): the member ACL is
  also evaluated at the holder, not at the inheriting object; see the Amendment below.*
- **D7 — One helper.** `data_member_object_grant` (with the `restact.policy` span cached once per call,
  ADR-0100 D4) is called by the declared and the undeclared arm of both write cores
  (`check_object_write`, `buffered_prop_write_check`), so the two cannot drift.
- **D8 — Enforcement inventory.** Data-plane `PUT`, verb `set-at`/`set-at-if`, the atomic foreign
  buffer and commit, and the bound `set` all go through those two cores; `get-at`, bound `get` and
  `GET` share the read helpers. The `query` ordering path is not changed here; the cursor is sealed (ADR-0071 A4, restact#291), so it no longer names a row.
- **D9 — Declaration authority.** ADR-0031's root-scope `:props` gate stays: a root declaration can still
  narrow, hide, wedge (`final`) and inject on every object, so who may declare is an authority. On an
  authenticated host ADR-0113 limits a non-root declaration to the owner of the route's deepest
  concrete ancestor (under `strict`, when that ancestor exists).
- **D10 — Normative text and conformance.** `spec/draft-byrd-restact-protocol-00.md` §Object data, the
  `$policy` row, Objects draft §Object Data Access, §Declared Data Properties and a new Security Considerations
  bullet ("Declaration is not a grant") say the same thing as the code. Conformance cases
  `OPT/DATAPROP-NARROW-01..03` assert that a declared `write:[public]` ACL does not admit a principal
  the object's policy refuses.

## Alternatives considered

- Keep "replace" and make declaring harder: leaves every declaration an unbounded grant.
- An owner floor (the object's owner always passes a read ACL): rejected; a denied read has no owner exception.
- Gate a `shared` member's write on the bound object's `write`: breaks the canonical shared counter
  (`dp-shared/{id}:bump`).

## Consequences

- A declared-public member on someone else's object is no longer writable by the public. The
  "public counter as a declared instance member on another principal's object" pattern needs an
  owner-run verb or `shared` scope; `secret`'s admins need the object grant.
- A `write:[owner]` ACL now means the object's owner, so a verb declared by one principal on objects
  owned by another admits the object's owner, not the declarer.

## Channel reach

Host-side authorization, identical on the data plane, in verbs, and for agent tooling. No channel
gains or loses a path to a feature's outcome except where the above makes a widening impossible.

## Residual risk

- Hosts that explicitly choose `implicit` binding (ADR-0113, warned).
- `strict` protects only ancestors that already exist (ADR-0113 D7).
- A declaration on a wildcard route reaches every instance's subtree.

## Amendment (2026-10-19, restact#407)

Driven by restact#407 (#295 M10). D6 checked only the holder's `$policy.read`. It then evaluated
the member ACL against the inheriting object `O`: `O`'s `$owner`, the pending creator of `O` in
a verb snapshot, and `O`'s attributes for `prop:`. So bob could create, own or merely name a child
of alice's object, then read her `read:[owner]` value through it. He could do the same with a
`read:[public]` `inherit` declaration of his own on that child.

- **A1: an inherited value is read at its holder.** When `O` stores no value for an `inherit`
  member `n`, the walk visits `O`'s ancestors, nearest first. An ancestor `H` that stores `n`
  supplies it to principal `P` only if all three of these hold:
  1. `H`'s effective `$policy.read` admits `P` (D6 as before).
  2. The declaration of `n` in effect at `O` admits `P`, with `owner` taken as `H`'s `$owner` and
     `prop:x` resolved against `H`'s stored `x`. A `prop:x` matches only if `P` may read `x` on a
     direct read of `H` (the test of condition 3, applied to `x`). A `prop:x` naming a member
     that `P` cannot read on `H` does not match. Whoever may declare at `O` (D9) chooses this
     ACL. Without the filter, each read would answer whether a member of `H` hidden from `P`
     equals `P`'s subject.
  3. A direct read of `H` would return `n`: `H`'s own resolved declaration of `n`, if any, is
     instance-scoped and its ACL admits `P` against `H`. An undeclared `n` counts as public.

  `O`'s owner, its pending creator and its attributes play no part. An attacker who controls the
  verb, `O` and the declaration at `O` gains nothing beyond `P`'s direct read of `H`. Condition 2
  only removes values, and its only inputs from `H` are `H`'s `$owner` and members `P` can
  already read there. `H`'s `$owner` tells `P` only whether `P` owns `H`.
- **A2: a refused holder reads as absent.** The walk continues to the next holder, then to the
  declared `default`. The default belongs to the declaration, not to an ancestor, so its ACL is
  still evaluated against `O`: `O`'s `$owner` (the creator on a creating write) and `O`'s attributes.
  One reader differs: when the host itself reads a connector or a budget for a call, a refused holder
  refuses the call ([ADR-0094] D1, [ADR-0095]). The answer names neither the holder nor the member.
  Two members have neither an inherited value nor a default in any read: `connectors` and
  `verifiers` on a secret reference ([ADR-0094] D4.1, [ADR-0161] D22). (Sentence added 2026-12-24,
  accepted by Christopher Byrd.)
- **A3: an inherited value is never `O`'s stored state.** It is not a `prop:` source. It does not
  make a `final` member set, does not count toward `O`'s size caps, and is never persisted.
  - A verb's snapshot keeps inherited values apart from `O`'s stored values and its own writes. A
    member the verb writes becomes `O`'s own and reads back under `O`'s rules.
  - A1 applies on every read path, on both executor backends:
    - the data-plane `GET` and its ETag;
    - `GET /v1` and `query` rows and predicates;
    - `shape`/`shape-at` names;
    - `get-at` and `set-at-if`'s compare;
    - a verb's bound `get`, including accessor and lifecycle-hook invocations.
- **A4: the conditional commit decides before it merges.** `persist_object_data` evaluates every
  written member's `final`, object-policy and ACL recheck against the unmodified reload, then
  folds in the admitted members, as the data plane and the atomic commit already do. It
  rechecks the size caps after the fold, and the call-time cap counts the `$owner` a creating
  write stamps (#295 M7, M1).

**Consequences.**
- The holder's owner can now read her value through a child she does not own, provided she can
  read that child. This is never more than her direct read of `H`.
- The walk reads the same ancestors, at most one `get_attrs` each. Before, it stopped at the
  first holder whose `$policy.read` admitted `P`. Now it also walks past a holder that condition 2
  or 3 refuses (A2), so a refused read can load every ancestor up to the root. Each holder it
  tests costs one registry resolution for condition 3, plus one per `prop:` name in condition 2.
- Seeding follows the declaration in effect at `O`. A verb's snapshot holds an inherited value only
  when the declaration that resolves at `O` is `inherit` and instance-scoped. A more specific
  declaration at `O` without `inherit` stops the verb's own `inherit` declaration from seeding.
- Inherited values no longer satisfy `prop:` matchers in `O`'s own `$policy.read` or `write` on
  the verb path, where a seeded value could before. The data plane already read `O`'s `$policy`
  against stored values only.
- The condition 2 filter narrows one legitimate pattern. Suppose the declaration at `O` admits
  `prop:approver`, and `approver` is hidden from the approver on `H`. Then the approver reads
  `n` on `H` directly but not through `O`. This fails closed.
- Under A4, one invocation that sets `editor` and then a member whose ACL is `prop:editor`
  commits only the first. Two sequential `PUT`s would commit both, because the second is decided
  after the first lands. A single `PUT` carrying both members already behaves like A4. The
  call-time check decides against the same stored state, so the second `set` is refused at the
  call (restact#448); only `final` also sees the invocation's own earlier writes.
- A `final` `inherit` member is now writable once by a verb on a child, as on the data plane.
- The change is host-side and channel-neutral. The HTTP API, the restact-mcp bridge and the plugins
  see only the narrower result. No feature token or env flag is added (as D6).

**Alternatives considered.**
- Evaluate the ACL at `O` (the code before this amendment): `O` is attacker-controlled. That is
  the leak.
- Drop condition 2 and use only `H`'s own declaration: a stricter declaration at `O` would no
  longer narrow, contrary to D1-D2.
- Resolve condition 2's `prop:` against `H` unfiltered: the oracle described in A1.
- Skip the filter when `O` and `H` resolve the same declaration (then condition 2 equals
  condition 3, so no oracle): it saves the pattern above at the cost of comparing declaration
  identity. Rejected for now as extra code for a narrow case. Revisit if a user needs it.
- Seed defaults into the snapshot as before: they would count as `O`'s state for `prop:`,
  `final` and size.

**Draft.** Objects draft §Declared Data Properties says inheritance is "gated by the property's read `acl`
exactly as a local read is, so it never reveals more than a direct read". A1 reads "local read"
as the read of the member where it is stored, and reads `prop:`'s "concrete object the access
targets" as `H`. That is the only reading under which the final clause holds. No draft change
is needed. restact-specs#14 proposes a clarifying sentence.

**Residual.** None open. restact#448, #449, #450 and #451 are fixed.

## Amendment (2026-12-23, restactd#2360)

A read resolves all of an object's inherited members in one pass over its ancestors, nearest first.
The three conditions of A1 and the rules A2 and A3 are unchanged.

- Each ancestor's record is read and its policy parsed once per read, and one record is held at a
  time. Only the admitted values are kept.
- The values admitted, with the declared defaults the read uses, may take at most 32 MiB once parsed
  (the host's estimate, a fixed limit with no setting). Past that the read is refused `507`
  `memory-limit`: a `GET` or `HEAD`, a write whose `If-Match`, or `If-None-Match` other than
  `*`, needs the object's entity tag.
- Only a value the caller may read counts toward a refusal. A holder with no `$policy` of its own
  is decided by the anchor above it, so until the pass reaches that anchor it counts what the two
  verdicts would return separately, and only the one that comes true can refuse. A refused caller
  gets the answer a small object gives.
- `?meta=access` and `If-None-Match: *` read no values and never answer it. Listings and queries
  are not held to the bound.
- A verb bound to the object is not refused for what the object inherits. When the inherited values
  it declares are over the bound together, none is loaded before it runs and each `get` resolves its
  own value when asked, also one that alone is over the bound. A running verb keeps at most the bound
  of them for repeated gets: a value that does not fit is returned and resolved again by the next
  `get`, so repeated gets may then see a concurrent write. A frame that runs with lent authority keeps no
  inherited value: each get resolves it again, so what it returns does not depend on the size of a value its
  caller may not read. (Sentence amended 2026-12-23, restactd#2360, accepted by Christopher Byrd.)
- The bound is per read, not per call tree. With the largest stored objects, one call tree 8 frames
  deep can hold about 696 MiB (calculated, not measured), against 472 MiB with one allowance shared by
  the tree. It is not shared, because a child's answer would then depend on what its caller inherited.

**Consequences.** A read that returned more than the bound now fails. Smaller values on the
ancestors, or a value set on the object itself, bring the object back; a write without a tag
precondition is unaffected.

Accepted by Christopher Byrd, 2026-12-23.

## References

restact#284; restact#407, #295; ADR-0020, ADR-0023, ADR-0031, ADR-0033, ADR-0042, ADR-0083, ADR-0111,
ADR-0113.

[ADR-0094]: 0094-mediated-outbound-call.md
[ADR-0095]: 0095-typed-connectors-llm.md
[ADR-0161]: 0161-http-shaped-verbs-in-the-reference-host.md
