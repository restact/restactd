---
status: accepted
summary: >-
  An object may declare data properties with a scope (instance or shared), a final write-once flag
  and an ACL of canonical matchers. Undeclared properties behave as before, and a property ACL only
  narrows the object's own policy.
---
# ADR-0020 — Declared data properties (shared / final / per-property ACL)

## Context

The reference host stores per-object attribute state that a verb reads and writes through the
`object` capability ([ADR-0023](0023-object-data-capability.md)). That state is keyed by the
**concrete** object path, so two entities under one bound-verb definition (`counters/{id}`) have
independent values. This is the right default, but it cannot express **shared/global** state
safely: a site-wide hit counter — one value every caller increments — is only *accidentally*
expressible (deploy a verb on a literal path), with no way to **declare** that the state is shared,
write-once, or access-controlled. Shared writable state then happens by accident rather than by
design, and cannot be bounded.

The draft (§Representations) defers data-property semantics to a profile.
[ADR-0007](0007-authorization-policy-with-moo-profile.md) defines a canonical authorization
vocabulary (subjects `public`/`owner`/`sub:`/`role:`/`scope:`/`claim:`, per-property actions).

## Decision

Add an OPTIONAL **Declared Data Properties** profile (feature token `data-properties`, Objects draft
§Declared Data Properties). An object declares named data properties, each with:

- **`scope`** — `instance` (default; the per-concrete-object behavior) or `shared` (one value
  stored on the object the property is *declared on* — the resolution-ancestor / definition
  pattern — so all instances share it). This is the inheritance model of
  [ADR-0005](0005-objects-verbs-inheritance.md) applied to data.
- **`final`** — write-once; a write to an already-set value fails `property-final` (409).
- **`acl`** — `{ read, write }` lists of **canonical subject matchers**
  (`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:<k>=<v>`), evaluated *in addition to*
  the verb's `execute` policy. A denied read reads as absent; a denied write fails `forbidden`
  (403). The ACL **only narrows** ([ADR-0112](0112-property-acl-only-narrows.md)): a declared
  member must satisfy the object's own read/write grant AND its ACL. `owner` in a property ACL is
  the object's `$owner`; a `shared` read through an object path needs that object's `read`; an
  inherited value needs the caller's read on the ancestor that holds it.
- **`maxBytes`**: the largest value a write may store in the property; a larger one fails `object-too-large` (413).
  [ADR-0238](0238-a-declaration-limits-the-size-of-a-value.md) has the rules.

An **undeclared** property keeps the default behavior exactly (instance, mutable, public read), so
the feature is backward-compatible — opting into shared/global/restricted state is the act of
declaring it.
When a declaration that can apply to a property changes while a read, a listing or a query of the object runs,
the host reads the object again and judges it by the rule then in force, so a value erased before its rule ended
is not shown. A read that meets such a change three times in a row answers `503 unavailable` with `Retry-After:
1`. A verb call under `RESTACT_ISOLATION=process` follows the declarations its worker loaded at its start
([ADR-0080](0080-verb-self-path.md)).

**Reference-host realization.** Declarations are submitted through a registered `props` verb
property (`GET`/`PUT …:verb/props`, JSON), persisted on the verb's `DeploymentRecord`, and resolved
with the verb (so they ride the same ancestor walk). At invocation the host loads both the concrete
(`instance`) and the `@shared/<definition-path>` (`shared`) attribute maps; reads/writes route by
the property's declared scope and enforce the ACL/`final` rules (`prop_read`/`prop_write_check`);
a write refused under a declared `acl` or `final` ends the verb's invocation with that refusal, even
when the verb catches the error, and its uncommitted writes are dropped. A verb that composed it
receives the refusal as an ordinary error. A foreign write that had already committed stays
([ADR-0033](0033-object-capability-shape-and-set-at.md),
[ADR-0061](0061-atomic-conditional-writes-and-cas.md)). A commit that writes a
`shared` name is refused `409` `conflict`, and none of the frame's buffered writes are stored, when a
value the frame read from that `shared` record has changed since. So of two overlapping increments of one counter
one is stored and the other caller is told to send it again. A write of a name the frame did not read is an
overwrite and is not compared. The process-isolation worker
([ADR-0019](0019-process-isolation-backend.md)) carries the full principal so
`role:`/`scope:`/`claim:` ACLs behave identically across backends.

## Rationale

- **Safety by declaration.** The dangerous thing — global writable state — requires an explicit,
  discoverable declaration; the safe per-instance default needs no ceremony.
- **No new core concept.** `shared` reuses the existing inheritance/resolution model (value on the
  ancestor); `acl` reuses the canonical authorization vocabulary already in the draft; the storage
  reuses the attribute store with a `@shared/` namespace. The draft, schema (strict
  `additionalProperties:false`, extended only with a new `dataProperty` `$def` + feature token), and
  host all grow by a thin, optional layer.
- **Refuse, don't wait.** The commit already holds the record's lock and reloads the record, so comparing the
  values the frame read adds no store access and no lock. Holding the lock while a verb runs would let one
  slow verb stop every other caller, and composed verbs could deadlock. A busy counter costs its callers
  retries instead.

## Consequences

- New errors `property-final` (409) and `forbidden` (403) are in the draft §Errors table; the
  `x-restact` schema carries `dataProperty`/`subjectMatcher`/`propertyAcl` and the
  `data-properties` feature token; `props` is registered in the Verb Property Names registry.
- Each frame commits by itself, so a value that a composed verb read and returned is not compared when its
  caller writes. Consistency across a call tree is out of scope here
  ([ADR-0013](0013-consistency-and-transactions.md)).
