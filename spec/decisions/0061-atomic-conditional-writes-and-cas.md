---
status: accepted
summary: >-
  If-Match on object PUT/DELETE is evaluated under the object's write lock (feature
  atomic-conditional), and verbs get a per-property compare-and-swap, set-at-if (feature
  object-cas), which commits synchronously and is refused at atomic-invocation consistency
  (ADR-0046).
---
# ADR-0061 — Atomic conditional writes (`If-Match`) + a verb-tier per-property compare-and-swap

## Context

Every collection in an application built on the string-only attribute model
([ADR-0033](0033-object-capability-shape-and-set-at.md): attrs are `BTreeMap<String, String>`) is
a JSON array encoded in a string: a registry's `names`, a page's block order. Mutating one is a
read-modify-write (`getAt`, `JSON.parse`, splice, `JSON.stringify`, `setAt`), and that read-to-write
span is unprotected: two concurrent writers interleave and one update is silently lost. Block-order
lists edited on every insert/move by several users make this routine, so the exit criterion is
that a lost-update demonstration fails before this change and passes after it.

What the host already had:

1. **The JSON object plane computes ETags and honors `If-Match`.** `data_plane.rs` computes a weak
   ETag over the sha256 of the object's canonical caller-readable representation (`object_etag`),
   serves it on `GET` (with `If-None-Match`/304) and honors `If-Match` (including `*`) on object
   `PUT` and `DELETE`, failing `412 precondition-failed`.
2. **The precondition was best-effort.** It ran in the HTTP handler before `object_put`/
   `object_delete` took the object's write lock; the draft's §Consistency says that at the
   `conditional` level two concurrent writers MAY both pass `If-Match`, and that a guaranteed
   atomic CAS requires the transactional level.
3. **The verb tier had no conditional write.** Each `set-at` is atomic under the target's per-key
   lock, but the span across `getAt` and `setAt` is where the update is lost, and the racing
   writers are verbs, so an HTTP-only fix would not reach them.
4. **The locking machinery already existed**: a striped in-process per-key lock array (ADR-0053)
   and `pg_advisory_lock` on PostgreSQL (ADR-0050). Making `If-Match` atomic relocates an existing
   check into an existing critical section.

## Decision

Three small, additive deltas.

### 1. Make `If-Match` atomic with the write (feature `atomic-conditional`)

The `If-Match` evaluation moves from the HTTP handler into the executor's write path, evaluated
against the freshly reloaded committed state under the object's per-key lock:

- `Executor::object_put` and `object_delete` take an `if_match: Option<&str>`.
  `write_object_props_held` evaluates the precondition under that lock, after the write-authority
  gates; `object_delete` evaluates it under its own lock, after existence and delete authority, so an
  absent object is `404`, a caller who may not delete gets `403` (`404` if they may not read it), and
  neither gets `412`.
- The precondition is a `WritePrecondition` enum: `IfMatch(String)` (ETag over the caller-readable
  representation, byte-identical to the old handler check) and `Cas { name, expected }` (below).
  Its ancestor reads (ETag inheritance) are lock-free `get_attrs` snapshots, so the no-nested-lock
  deadlock rule (ADR-0023) holds.
- `InvokeError::PreconditionFailed` maps to `412 precondition-failed`.

Two concurrent conditional `PUT`s with the same ETag resolve to exactly one `204` and one `412`,
on every backend and under `RESTACT_ISOLATION=process` (the data plane runs in the parent, so the
parent's per-key lock or the Pg advisory lock serializes compare and write).

### 2. Advertise the guarantee as a feature token, not a level change

The `conditional` level's best-effort wording stays, so other implementations remain conformant. A
server providing the guarantee advertises `atomic-conditional` (the reference host always locks, so it advertises it unconditionally), and the draft's consistency section
carries the clause "unless the server advertises `atomic-conditional`" (advertise, don't mandate,
ADR-0013; paired-token precedent `binary-values`/`object-binary`).

### 3. A per-property compare-and-swap for verbs (feature `object-cas`)

One additive WIT function on the `object` interface (additive-method precedent: ADR-0033, ADR-0053):

```wit
set-at-if: func(path: string, name: string, value: string,
                expected: option<string>) -> result<_, invocation-error>;
```

It writes property `name` on the object at `path` to `value` iff its current committed value
(exactly what `get-at` returns for this runs-as-caller) equals `expected`; `none` means "iff the
property is absent". Compare and write are one atomic step under the target's write lock
(`ExecCtx::object_set_at_if` into `write_object_props_held` with a `Cas` precondition), so two
racing writers never both succeed; the loser gets `precondition-failed`.

- **Value-compare, not version tokens.** No version concept crosses the WIT boundary, and the
  comparison is property-granular: writers touching different properties never conflict. ABA is
  benign (identical bytes make the mutation equally valid).
- **Synchronous commit.** `set-at-if` never buffers, because a CAS against committed state is
  meaningless if buffered, so it is an external effect outside the invocation's atomic write set
  and is not rolled back if the invocation later traps. Under `RESTACT_CONSISTENCY=atomic-invocation`
  the host instead REFUSES it (`unsupported-consistency`) and withdraws the `object-cas` token,
  rather than commit a CAS reference ahead of its buffered referent ([ADR-0046](0046-atomic-invocation-consistency.md)). At every
  other level, including the default `conditional`, the synchronous contract holds, except in, or beneath, an
  HTTP verb's frame, where `set-at-if` is refused `unsupported-consistency`
  ([ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md)).
- **Bound-object `set` is unchanged** (no `set-if`).
- **Same authorization core as `set-at`**: the cross-object write-policy intersection, the target
  property's write ACL and `final`, the object `$policy.write`, first-writer-owns, per-object size
  caps. Reserved `@`/`$` names and `shared`-scoped properties are rejected as for `set-at`.
- **A separate token** `object-cas` (not folded into `atomic-conditional`), because a component
  importing `set-at-if` cannot link on a host without it.
- Under process isolation the verb-tier CAS runs in the worker; its cross-process locking is
  ADR-0072.

### Scripting / SDK surface

- **js-runner** `obj.setAtIf(path, name, value, expected)`. `expected` binds as `Option<String>`
  (not rquickjs `Opt`), so a passed `null`/`undefined` (what `getAt` of an absent property yields)
  maps to `none`.
- **Rust guest SDK** `object::set_at_if`.
- **Python (monty) runner** `obj.set_at_if(path, name, value, expected=None)`.

### Distinguishing host errors (normative usage constraint)

Neither scripting tier exposes a `.code` on a thrown host error. Both runners encode the structured
code inside the message, SOH-delimited (`HOST_ERR_TAG` in `examples/js-runner/src/lib.rs`, mirrored
by `examples/py-runner/src/lib.rs`), so a check like `e.code !== "precondition-failed"` is always
true and rethrows on the first contention. The contract is in
[`docs/authoring-verbs.md`](../../docs/authoring-verbs.md) §"Distinguishing host errors". The retry
pattern:

```js
// "\u0001restact-host-error\u0001<code>\u0001<message>"   (\u0001 = SOH, 0x01)
function hostCode(e) {
  const m = String((e && e.message) || "");
  return m.startsWith("\u0001restact-host-error\u0001") ? m.split("\u0001")[2] : null;
}

for (let i = 0; i < 5; i++) {
  const prev = obj.getAt(path, key);                       // committed snapshot
  const list = JSON.parse(prev ?? "[]");
  list.push(newId);
  try { obj.setAtIf(path, key, JSON.stringify(list), prev); return; }
  catch (e) {
    if (hostCode(e) !== "precondition-failed") throw e;    // rethrow the ORIGINAL
    /* another writer won the race: re-read and retry */
  }
}
throw new Error("setAtIf: contention did not clear in 5 attempts");
```

**Rethrow the original `e`**, never a replacement: both runners inspect only the final propagating
exception, so wrapping it downgrades a structured code (`forbidden` → 403) to a generic
`script-error`. That downgrade is deliberate: a swallowed host error must not leak its detail. **Bound the loop**: exhausting
the attempts must throw, or the verb returns as if it had committed.

## Alternatives considered

- **A native list value type with per-element ops.** The cleaner end state, but a multi-week change
  across three store backends, the isolation wire format, the data-plane representation, additive
  WIT methods and both scripting tiers, and it does not cover non-list read-modify-write (map-shaped
  documents, counters). Not rejected as an end state; left to a measurement-driven decision.
- **An `expected-etag` CAS variant** (compare a per-property ETag): more machinery for less
  granularity than value-compare. Rejected.
- **A level bump instead of a feature token**: would make existing `conditional`-only servers
  non-conformant. Rejected.

## Consequences

- Additive everywhere: unconditional `PUT`s behave as before, existing components link unchanged,
  `world.wit` is byte-unchanged (the addition is on the separately gated `object` interface).
- Honest costs: verbs still parse and serialize JSON strings (this fixes correctness, not the
  O(size) rewrite cost), retry loops add tail latency under contention, and every
  collection-mutating verb must use the pattern: a verb that still calls plain `setAt` still races.
  The discipline is convention, not enforcement.
- Coverage: `scripts/cas-test.sh` (both backends) and conformance `OPT/ATOMICCOND-01/02/03` (gated on
  `atomic-conditional`).

## Data-plane preconditions: one rule for every object write

The HTTP data plane evaluates `If-Match` and `If-None-Match` for every object `PUT` (JSON values, binary
values and the secrets mount), for `DELETE`, and for `GET`. The rules:

- **Inside the coordinator section.** Both headers are checked under the same per-object lock that
  serializes the write (`with_locks`: a process mutex, or a PostgreSQL advisory lock across nodes), so
  `If-None-Match: *` is an atomic create-only write and racing first-creates resolve to one `204` and the
  rest `412`.
- **After the authority check (RFC 9110 section 13.2.1).** The write-authority gates, including the
  governed-tree creation gate (and, for `DELETE`, the existence, delete-authority and, in a coupled
  object-binding mode, bound-verb authority gates), run first. A
  caller who may not write or delete gets `403` for either header, never a `412` that would reveal whether
  the object exists, and never a `400` for a malformed header: the parse result is carried to the gate and
  the `400` is answered after it. `If-Match` is then evaluated before `If-None-Match` (section 13.2.2).
- **`If-Match: *` is an existence test.** It holds when a current representation exists, the test
  `If-None-Match: *` uses, so a write-only caller can pass it and learns nothing `If-None-Match: *` did
  not already tell them. A tag list compares against the ETag of a representation the caller can read.
- **The ETag is the current representation's.** For a JSON object it is the hash of the caller-readable
  property map; for a binary value it is the content hash `GET` serves. `If-Match` compares strongly,
  `If-None-Match` weakly. The secrets mount has no readable value and so no ETag: it accepts only
  `If-None-Match: *` (refused `412` when the slot exists, before the backend is touched); a malformed
  header or anything else is `400`. This holds for the mount's `PUT` and `DELETE` alike, after the authority
  gates and, for `DELETE`, before the backend purge and under the same lock.
- **One parser.** `GET`, `PUT` and `DELETE` share a parser (`preconditions.rs`). Repeated lines combine as one comma
  list; a value that is not `*` or a list of quoted entity-tags, `*` mixed with tags, and non-visible-ASCII
  bytes are `400 invalid-input`. On these plain data-plane routes a precondition header is never ignored:
  it is honoured or refused.
- **`GET`.** Preconditions apply only where the response without them would be 2xx or `412` (section
  13.2.1). A well-formed non-matching `If-Match` on a readable object is `412`; a matching `If-None-Match`
  is `304`; an absent or unreadable object is the plain `404`.
- **`DELETE`.** The pair is evaluated with the same function inside the delete's critical section, after
  the existence (`404`) and delete-authority (`403`) gates. A binary value compares against the blob ETag
  `GET` serves, and `If-None-Match: *` on an existing object is `412`.

The executor takes the parsed preconditions on three write methods: `object_put` for JSON values,
`object_put_blob` for binary values, and `object_delete`. The secrets mount's `PUT` and `DELETE` take
them too. No new feature token: `atomic-conditional` already covers the data plane.

## Channel reach

`If-Match` applies on the HTTP data plane; `set-at-if` on the verb `object` capability (both script tiers
and the Rust SDK). Both are discovery-gated by their tokens.

## Routes where a verb makes the write

The rule "a precondition is honoured or refused, never ignored" covers every route that can carry
one. Where the host evaluates a stored tag it honours the header (the plain data plane above).
Where a verb makes the write it refuses it, because no stored tag decides the outcome and a
`412` there could not mean "nothing changed".

- **Writes.** A `PUT`, `PATCH`, `POST` or `DELETE` that an accessor verb serves (ADR-0031,
  ADR-0037), and a verb-route action `POST /act/<obj>:<action>`, that carries any `If-Match` or
  `If-None-Match` is `400 invalid-input`, well-formed or not. The check reads only the headers
  and the resolved route, so no store is touched and both executors agree. It sits after the
  authentication, sub-token, delegation and M3 gates and before the verb is invoked, so the verb
  does not run and no idempotency record is written. `RESTACT_ACCESSOR_DISPATCH=off` leaves the
  plain path, which honours both headers.
- **Reads.** An accessor-served `GET` (`:get`, `:list`) and a verb-route function evaluate both
  headers with the data plane's parser against the sha256 tag of the verb's output: `412` for a
  failed `If-Match`, `304` for a matching `If-None-Match`, `400` for a malformed value. A function
  has no side effects (C2), so evaluating after the run is sound, and the verb's own policy has
  already decided. `?meta=<facet>` evaluates them after its manage gate against no tag, and a
  subscribe to the event stream refuses either header with `400` after its read gate.

Considered and rejected: comparing the stored tag before the accessor runs (two racing writers
both pass, and a held lock deadlocks against the verb's own commit), and checking at the write-set
commit (the preconditions would cross the invoke API and the worker wire, and the `412` would
follow committed side effects). A guard on such a write is a version field in the body, or
`set-at-if`.

## Residual risk

The synchronous commit is outside the invocation's atomic write set (except where refused at
`atomic-invocation`); a verb must treat it as an external effect.

## A caller who may not read the property

A principal who may write a property but not read it (`get-at` would withhold it) gets
`precondition-failed` from `set-at-if`, and `expected` is never compared, so the call is neither an
oracle for the stored value nor a way to overwrite it by guessing. This holds for `none` too and
for a `final` property (`property-final` would reveal the member is set). Write authority is still
decided first. An unstored `inherit` member counts as readable when a holder gives a readable value
or its ACL admits the default. The same rule applies to the data plane: a caller who may not read
the object holds no `ETag`, so `If-Match` (a tag list or `*`) is `412` and an `If-None-Match` tag
list never matches.

## References

ADR-0013, ADR-0023, ADR-0033, ADR-0046, ADR-0050, ADR-0053, ADR-0072; draft §Consistency.
