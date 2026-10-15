---
status: accepted
amends: [20, 23, 31, 33]
summary: >-
  A declared data property's ACL only narrows the object's own policy: a write needs the object grant AND the
  property ACL (then `final`), a read needs both, and `owner` in a property ACL is the object's owner. Inherited
  values need read on the ancestor holding them. One helper, data_member_object_grant, enforces it.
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
  verb's owner. No owner exception to a denied read.
- **D6 — Inherited values.** A value inherited from an ancestor needs the caller's read on the
  ancestor that holds it (that ancestor's own or governing `$policy.read`); an unreadable ancestor
  reads as absent and the next one, then the declared `default`, applies. This holds on the data
  plane, `get-at`, and a verb's bound `get`.
- **D7 — One helper.** `data_member_object_grant` (with the `restact.policy` span cached once per call,
  ADR-0100 D4) is called by the declared and the undeclared arm of both write cores
  (`check_object_write`, `buffered_prop_write_check`), so the two cannot drift.
- **D8 — Enforcement inventory.** Data-plane `PUT`, verb `set-at`/`set-at-if`, the atomic foreign
  buffer and commit, and the bound `set` all go through those two cores; `get-at`, bound `get` and
  `GET` share the read helpers. The `query` ordering path is not changed here (the scan-cap cursor residual is restact#291); the guest-visible cursor still names the last examined row (residual risk below).
- **D9 — Declaration authority.** ADR-0031's root-scope `:props` gate stays: a root declaration can still
  narrow, hide, wedge (`final`) and inject on every object, so who may declare is an authority. On an
  authenticated host ADR-0113 limits a non-root declaration to the owner of the route's deepest
  concrete ancestor (under `strict`, when that ancestor exists).
- **D10 — Normative text and conformance.** `spec/draft-byrd-restact-protocol-00.md` §Object data, the
  `$policy` row, §Object Data Access, §Declared Data Properties and a new Security Considerations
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
- A verb `query` ordered by a read-denied property (restact#291): the raw order value no longer
  reaches the guest, but the scan-cap cursor can still name an unreadable row's path and order value
  until the WIT `query-cursor` record is changed (a standard change).
- A declaration on a wildcard route reaches every instance's subtree.

## References

restact#284; ADR-0020, ADR-0023, ADR-0031, ADR-0033, ADR-0111, ADR-0113.
