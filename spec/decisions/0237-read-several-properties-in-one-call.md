---
status: accepted
amends: [33]
summary: >-
  object.get-many-at reads several named properties of one object in one call. Each name answers as get-at would, and
  one that is absent, hidden or reserved is left out. The values that the object itself stores are of one version. At
  most 2048 names. What one object stores always fits. A refusal ends the invocation and names no property. Token
  object-get-many.
---
# ADR-0237: A verb reads several properties of one object in one call (restactd#2908)

**Status.** Accepted. · **Amends:** ADR-0033 (the `object` interface gains a function) · **Feature token:**
`object-get-many` · **Driven by:** https://github.com/restact/restactd/issues/2908 · **Relates to:** ADR-0020, ADR-0023,
ADR-0046, ADR-0053, ADR-0071, ADR-0080, ADR-0083, ADR-0112, ADR-0116, ADR-0136, ADR-0240.

The function is in `wit/object.wit` (additive under ADR-0116). The token is in the x-restact schema and in the feature
registry.

## Context

A verb that needs fifty properties of another object calls `get-at` fifty times. Each call reads the whole record
again, so the cost grows with the number of names times the size of the record. A write by somebody else between two
calls also gives the verb some values from before that write and some from after it. `query-select` returns chosen
properties in one call, but it takes a folder and not an object, and it does not see the writes of its own call.

## Decisions

- **D1. One function.** `get-many-at(path, names)` returns pairs of name and value. It reads the verb's own object too,
  by its path. There is no form without a path, because a loop of `get` does not read the object again each time.
- **D2. Each name answers as `get-at` would** in the same place: the same read rule of the object and of the property,
  the same inherited values, defaults and `shared` values, the same view of this invocation's own writes (ADR-0046,
  ADR-0080). A name without an answer is left out. That is one that is not set, one that the caller may not read or one
  that is reserved, and the list does not tell them apart. Binary values stay with `get-bytes-at`.
- **D3. One version.** The values that the object itself stores come from one version of it. If it changes while the
  call reads, the call reads again. Inherited and `shared` values are read in the same call and may be of another moment.
- **D4. Order.** By name, in byte order. A repeated name appears once. An empty list of names gives an empty answer and
  reads nothing.
- **D5. At most 2048 names,** counted as given. More fail with `invalid-input` before anything is read. It is twice what
  an object can hold, because `shape-at` lists inherited names beside stored ones. With a limit of 1024, anyone who may
  write the object could fill it up and so end every call that asks for all the names `shape-at` gave.
- **D6. What one object stores always fits.** The server applies no limit to it beyond those on storing an object, so
  it does not refuse the read because of one large value. A script sets a limit of its own for what its runner parses
  (ADR-0240). Inherited and `shared` values together have the bound that a read of an object has for
  inherited values, 32 MiB of parsed size, and past it the call fails with `memory-limit`. Only values that the caller
  may read count.
- **D7. An error ends the invocation,** as in `get-at` and `query-select`. It names no property, and the list marks none
  as left out: either could tell a caller about a property it may not read. The list is never cut short without an
  error.
- **D8. Work.** The names are read together: the number of reads depends on the ancestors and on the definitions whose
  `shared` values are asked for, not on the number of names. What changes meanwhile is read again a bounded number of
  times. The invocation's wall clock limit is checked between the reads. The object
  and each object that a value came from join the call's read set (ADR-0083). A `shared` value of the verb's own
  definition is compared at the commit, as one from `get-at` is (ADR-0020).
- **D9. Backends and stores.** It runs where `get-at` runs, in the worker under process isolation. It adds no store
  operation and no message between worker and server.
- **D10. Tiers.** `obj.getManyAt` in JavaScript returns an object without a prototype, so a property called
  `constructor` or `__proto__` is like any other. `obj.get_many_at` in Python returns a `dict`. With the limit of
  ADR-0240 both return the properties together with the names that were too large. `restact-sdk` and `NativeCtx` have
  `get_many_at`.
- **D11. Switch.** None of its own. The token is advertised wherever `object-data-read` is, and the function is in the
  read tier. A host without it refuses a component that imports it at upload.

## Alternatives considered

- **Keep the record between two `get-at` calls while its version is unchanged.** It needs no new function and also helps
  a loop. But two calls can still answer from two versions, each value still costs a call out of the sandbox, and on
  PostgreSQL each version check is a round trip. It changes no contract, so it can be added at any time.
- **Both.** No measurement shows a need for the second once the first exists.
- **A `result` as the return value.** What can fail is a store, a list that is too long, or inherited values that are too
  large. The other reads end the invocation for these, and one read that differs is one more rule to learn.
- **All properties when no names are given.** A property added later would appear unasked. `shape-at` gives the names.
- **A limit in bytes as an argument of the function.** An object's own size is already limited, and the function hands
  each value over as text, so a compiled verb compares the length itself. A script's runner does it for the script
  (ADR-0240).
- **An error that names the large property.** One writer could then make the read fail for everyone.
- **A cursor for the rest.** The values of two calls are of two versions, and a verb that ignores the cursor works with
  half the data.
- **1024 names, as in `query-select`.** See D5.

## Consequences

- Reads of the object and decisions on its policy do not grow with the number of names.
- An answer can be as large as an object can be. A script that turns all of it into values of its own can end
  with `cpu-budget` or `memory-limit`, and a writer who fills an object can cause that. A script that has to survive it
  sets `maxBytes` (ADR-0240), and a compiled verb checks the length of each value.
- Every script and SDK surface has one more function.

## Channel reach

Verbs only. A client already gets all readable properties of an object with one `GET`, so the HTTP API, `restact mcp` and
the server's `/mcp` do not change. The bridge's authoring guide and the plugin sheets for the script contract, the SDK and
discovery name the function.

## Residual risk

None beyond `get-at`: the caller can read each of these values one by one. A call costs the host less than the `get-at`
calls it replaces, and a large object costs as much to read as in one of them.

## References

The Objects draft, "Object Data Access" and "The read tier"; `wit/object.wit`.
