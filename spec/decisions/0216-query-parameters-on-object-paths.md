---
status: accepted
amends: [207]
summary: >-
  A request to an object path or to GET /act refuses a query name it does not take: 400 invalid-input. Built-in reads
  and writes take none, the listing six, ?meta= itself and raw, an event stream scope and after, an accessor input and
  its declared names. What the request alone decides comes first; what the object decides comes after authorization.
  A verb property takes none.
---
# ADR-0216 — Query parameters on object paths; undeclared names are refused (restactd#2255)

**Status.** Accepted 2026-12-23. Accepted by: Christopher Byrd, 2026-12-23. Nathan Byrd ruled the behaviour on 2026-12-17 (restact/restact#289). · **Date:** 2026-12-22 ·
**Amends:** ADR-0207 (D8, the object path) · **Feature token:** none; the rule is part of the core · **Driven by:** restactd#2255,
restact/restact#289 · **Relates to:** ADR-0028 and ADR-0038 (the listing), ADR-0031 and ADR-0037 (accessors, `?meta=`),
ADR-0061 (conditional writes), ADR-0083 (`?scope=`), ADR-0148 (entity tags), ADR-0201 (`?meta=access`). No `wit/` or x-restact
schema change.
Amended 2026-12-25 for restactd#2576: a verb property takes no parameter ([amendment](#amendment-2026-12-25-restactd2576-a-verb-property-takes-no-parameter)).

## Context

ADR-0207 made a verb call refuse a query name nobody declared. A request to the object itself also carries a query: a listing pages, a
`?meta=` read names a facet, a stream resumes, an accessor reads input. The standard gives one rule for all of them. The server answers
`meta`, `raw`, `scope` and `after` before it chooses an accessor; the chosen accessor admits the rest, and the built-in handling of a
method counts as an accessor with a fixed list. Any other name is refused `400`. Where the refusal depends on what is at the path, the
server checks authorization first, so the refusal tells a caller nothing the same request without the parameter would not.

## Decisions

**D1. The allowed names.** The built-in `get`, `put` and `delete` take none. The listing takes `prefix`, `pageSize`, `pageToken`, `filter`,
`readMask` and its alias `read_mask`. `?meta=policy` takes `meta` and `raw`; every other `?meta=` takes `meta`. A `GET` that opens an event
stream takes `scope` and `after`. A function accessor takes `input` and the names it declared, an action accessor only the names it
declared. `access_token` and a `_` name the host does not define are refused on all of them.

**D2. Two classes.** What the request alone decides (`access_token`, `_` names, and every name on a `?meta=` read, a stream or the listing)
is refused after authentication and the caller-level refusals, and before the object is read. The answer is the same for every path. What
depends on the path is refused after the caller's authority for that request is decided.

**D3. A dispatched accessor is checked like its verb route.** The refusal comes after execute, kind and quota, and before an
idempotency claim, a replay and the run. A verb that is not an HTTP verb, a native included, takes only `input` on a function and nothing on an action. `*` accepts and drops.

**D4. The built-in handling carries the refusal with the preconditions.** The refused name travels in `Preconditions` to the points that
refuse a malformed `If-Match`: after the read for a `GET`, and under the object's lock and after the write or delete authority for `PUT` and
`DELETE`. It is answered before a malformed header, `412` and `304`. An object the caller may not read answers as an absent one. A refused
write stores no blob, calls no secrets backend, fires no hook and costs no quota.

**D5. A name outside its context is an unknown name.** `meta` on a write, `raw` without `meta=policy`, `scope` or `after` without a stream, and both
with events off, are refused by the built-in handling and dropped only by an accessor that declares `*`.

**D6. Method and preflight.** `PATCH` and `POST` with no accessor stay `405`, except that an `access_token` or `_` name is `400` as in D2.
`HEAD` answers as `GET`. `OPTIONS` does not read the query, so a preflight never hides the refusal from a browser script.

**D7. Values and repeats.** A repeated name is accepted. The built-in handling reads its last value; `request.query` reads the first. This
decision judges names, not values.

**D8. Fixed paths are not object paths.** `/act/modules`, `/act/schedules`, `/act/subscriptions`, `/act/tokens/*` and `/operations` keep
their own rules.

**D9. A stored declaration of a pre-dispatch name.** The deploy refusal of ADR-0207 D8 stands. The host does not look for one in a stored
record: no API can create it, and the server answers the name before the accessor is chosen.

## Alternatives considered

- **Refuse at the edge, before the object is read.** One line of code. It tells a caller who may not read an object that the path has no
  accessor, and it answers `400` where the standard asks for the plain refusal.
- **A second authorization check before the write.** It repeats the creation, anchor and hidden-object rules outside the lock, where the two
  copies can disagree.
- **A new parameter on the `Executor` trait.** The same effect as D4 for five signatures, two backends and every test double.
- **A setting that keeps dropping names.** The standard leaves no room for it.
- **A `*` for the built-in `get`.** It would let links with tracking parameters through, and it would leave the names free to be misread later.
  An author who wants it declares `*` on a `:get` accessor.

## Consequences

- A misspelled parameter fails at once: `?pagesize=5` no longer returns the default page.
- A link to a stored page or image that gains a parameter is `400`. The remedy is a `:get` accessor with `*`.
- Every object-path request parses its query once more; a request without a query pays nothing.
- A refused read or write still takes a slot and a store read, like any request refused by a precondition.
- `Preconditions` gains a public field, so an embedder's exhaustive literal of it needs the new name.

## Channel reach

HTTP API: the refusal on object paths and the listing. `restact` and `restact mcp`: no code change; both send only names the server takes,
and pass a user's or a model's unknown name through to the server's `400`. Plugins: the cheat-sheets. The in-host `/mcp` facet has no query channel.
Both executors and all three stores share the code: the built-in handling runs in the server process, and an accessor's query is admitted
there before a worker is asked.

## Residual risk

- A caller who may delete an object but not read it can tell from `400` or `404` whether it exists. The delete itself, or a malformed
  `If-Match`, tells the same.
- `/act/schedules` and `/act/subscriptions` ignore a name they do not know.
- A value the server cannot parse (`pageSize=abc`, `after=x`) is read as absent.

## Amendment (2026-12-25, restactd#2576): a verb property takes no parameter

Ruled by Nathan Byrd, 2026-12-25; the core draft says it since restact/restact#396.

The property routes (`…:verb/code`, `policy`, `meta`, `props`, `history`, `rollback`) refused `_cascade` (ADR-0219) and, on
`PUT …/code`, any name; the rest ignored every other name. No property defines a parameter, so each name is now `400`
`invalid-input` there, for every method but `OPTIONS`, and nothing changes.

- **Where.** Where ADR-0219's amendment put the refusal of `_cascade`: from the request alone, after the refusals the credential
  decides, the `403` for a write to a native verb and the `501` for a nested path, and before the verb is looked up. An
  unknown property name, or a method the property lacks, is `400` with a parameter.
- **Which name.** As in D2 and D4: an `access_token` or `_` name first, else the first in request order. `PUT …/code` named the
  alphabetically first until now.
- **The problem.** That of an object path. The detail for `_cascade` says that only the `DELETE` of an object takes it. `PUT …/code` keeps
  the escaped form of the name in `errors[0].source.parameter`, which `POST /act/modules` shares.
- **A later parameter.** A property that comes to define one adds it to the allowed names in `query_params::property_refusal`.

## References

restact/restact#289, restact/restact#396, restactd#2576; the core draft, "Verb properties (the program itself)"; the core draft, "Query parameters" and "Non-readers"; the Objects draft, "Accessors"; the Events draft (`after`,
`scope=subtree`); restactd#2255, restactd#2206; ADR-0207.
