---
status: accepted
amends: [46, 61]
summary: >-
  A verb can write a property only if an object is stored at the path. update-at is held or commits where set-at does,
  and is checked again at a commit. update-at-if also compares one property, and commits at the call as set-at-if does.
  Neither creates an object: absent is not-found, a differing value precondition-failed, gone at the commit conflict.
  Token object-update.
---
# ADR-0230 — A verb writes only to an object that exists (restactd#2754)

**Status.** Accepted. · **Amends:** ADR-0046 (what a commit checks), ADR-0061 (a second compare-and-swap) ·
**Feature token:** `object-update` · **Driven by:** https://github.com/restact/restactd/issues/2754 · **Relates
to:** ADR-0023, ADR-0116, ADR-0127, ADR-0161, ADR-0187, ADR-0208.

## Context

`set`, `set-at` and `set-at-if` create the object when none is stored. A verb that updates a record can therefore
bring back one that was deleted a moment before, with one property and a new owner, and `onCreate` fires.
`set-at-if` with an `expected` of none cannot prevent it: a property of an absent object is not set. The data plane
has the test, `If-Match: *` (ADR-0061).

## Decisions

- **D1. Two functions.** `update-at` and `update-at-if` on `interface object`, additive under ADR-0116, under the
  token `object-update`, which is advertised at every consistency level and needs `object-data-access`. A host
  without the token refuses the import at upload (`403` `disallowed-import`). The reference host has no switch for
  it. The bound object is reached by its own path.
- **D2. Order of checks.** That of `remove-at` (ADR-0127): grant, verb kind, name and path, existence, authority,
  `final`, size. A caller who may neither write nor read the object gets `not-found`.
- **D3. Existence** is a stored row with at least one member, in the invocation's own view for `update-at` and in
  committed state for `update-at-if`. An object the invocation created exists for `update-at`. One it deleted does
  not, for either.
- **D4. At a commit.** A held `update-at` marks its path when the object was stored at the call. The commit tests
  the mark right after it reads the row under the write lock and before every other gate. When the row is gone the
  invocation fails with `conflict`, and none of its held writes is stored. The code is that of a held delete whose
  object changed (ADR-0208): the call was accepted, and the state moved.
- **D5. The comparison.** `compare` names the property to test, by default the written one. The rules are those of
  `set-at-if`, the refusal at `atomic-invocation` and in an HTTP verb's tree included. `precondition-failed` is
  only for an object that exists.
- **D6. Shared state.** A `shared`-scoped name of the bound object is written without the existence check.
- **D7. Events.** An update publishes `onChange` and never `onCreate`. No creation gate runs. The write scope of
  ADR-0187 and the connector prefix (ADR-0094 D1) bound both functions.
- **D8. Tiers.** Both script runners, `restact-sdk` and `NativeCtx` carry both functions. In a script they are
  functions of their own, not options of `setAt`: a script runs on the runner it was deployed with, and an older
  one ignores an option it does not know.

## Alternatives considered

- **An existence argument on `set-at-if`.** A breaking edit of a declaration.
- **A precondition on the whole invocation.** Covers more than one object, and needs the write-intent journal of
  #229.
- **A short form for the bound object.** The same as `update-at` with the own path.
- **`not-found` at the commit.** The client of an HTTP verb would read it as a missing route.
- **An update form of `set-bytes`.** No need is known. An `update-at` held in the same commit guards a held binary
  write.

## Consequences

- A verb can tell "gone" from "changed" and never leaves a partial record behind.
- The check is on existence. An object deleted and created again passes; a verb that must know compares a property
  that identifies the object.
- A bound `update-at` can succeed at the call and fail at the commit, as every held write can.
- Every store and both executor backends run the same write under the same lock.

## Channel reach

HTTP API: a held write whose object is gone answers `409` `conflict`. `restact mcp`: unchanged, it passes problems
through. Plugins: the SDK and script contract sheets list the functions.

## Residual risk

A caller who may write an object and not read it learns that it exists, as with `set-at-if`. The draft accepts
that.

## References

The Objects draft, "Object Data Access"; ADR-0061; ADR-0127; ADR-0208.
