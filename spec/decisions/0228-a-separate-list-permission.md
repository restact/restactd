---
status: accepted
amends: [28, 31, 33, 38, 71, 83, 87, 159, 201, 226]
summary: >-
  An object's $policy accepts list, who finds the object in a listing. Left out, whoever may read it finds it.
  On list and not on read: the entry holds the path alone and a GET answers 403. On read and not on list: the object
  opens by its path and is absent from listings, queries and subtree streams. A folder hands it down with inherit
  ["list"]. Token object-list-policy.
---
# ADR-0228 — A separate list permission (restactd#2712)

**Status.** Accepted. · **Amends:** ADR-0028, ADR-0031, ADR-0033, ADR-0038, ADR-0071, ADR-0083, ADR-0087, ADR-0159,
ADR-0201, ADR-0226 · **Feature token:** `object-list-policy` · **Driven by:** restactd#2712 · **Relates to:** ADR-0062,
ADR-0139, ADR-0158, ADR-0209, ADR-0224. The core draft (extension point E14, a reserved name), the Objects, Events and
Connectors drafts, the feature registry and the token list of the x-restact schema change with it. No `wit/` change.

## Context

A caller finds an object in `GET /act` exactly when it may read the object. Two ordinary wishes do not fit. A folder of
requests should show everyone which numbers are taken and let nobody read another person's request. A document should
open for everyone who has its address and not turn up in a list. With `read` alone the first needs a second public
object kept in step by a verb, and the second cannot be done.

Other systems part the two. In a Windows or Unix file system the right to list names is on the folder and the right to
open is on the file. S3 has `s3:ListBucket` on the bucket and `s3:GetObject` on the object. Google Drive marks a
shared file as findable or not. The paths of this protocol are a tree of objects in which every object has its own owner,
and a listing runs over the whole tree or any part of it. A right on the folder would therefore let the owner of a
folder publish the names of objects whose owners said otherwise, and an object at the root has no folder. The
permission is on the object, and a folder can hand it down.

## Decisions

**D1. The member.** `$policy` accepts `list`: a list of 1 to 64 matchers with the rules of `read` (ADR-0031), without
`inherited` and without `readers:`. It is exact. An owner it leaves out does not find the object.

**D2. Left out, it follows `read`.** Whoever may read the object finds it, by the rule of ADR-0028, and every answer is the
one a host without this feature gives.

**D3. What the four cases see.**

| Caller | In `GET /act` | `GET` of the object |
|---|---|---|
| on `read` and on `list` | path, count, values asked for | `200` |
| on `list` only | `{"path": …}` and nothing else | `403` `forbidden` |
| on `read` only | absent | `200` |
| on neither | absent | `404` `not-found` |

The entry of a caller on `list` only has no count, since `0` would say that the object is empty and any other number
says something about its content. No filter matches it. No entry carries a version, a time or a type. A caller
on both lists finds the object also when it may read none of the members, with `properties: 0`.

**D4. Every place that shows names asks both.** `obj.query`, the children of `obj.shape` and a stream with
`?scope=subtree` show an object to a principal who may read it and list it. They do not show objects that may only be
listed: their rows and frames carry content, and code that gets them reads that content. `/mcp` `list_objects`
is the same listing as `GET /act`.

**D5. Only a `GET` or `HEAD` of the object says `403`.** So does `?meta=access`, which answers as a `GET` does. A refused
`PUT` or `DELETE`, a precondition, `?meta=policy`, `?meta=provenance`, a subscription, an event stream on the object, a
deploy under strict binding and every call of the `object` interface answer a caller on `list` only as any caller who may
not read. The `403` carries no `ETag` and names nothing but the path the caller sent.

**D6. Read without list is ordinary read.** The object opens at its path, its own event stream works, hooks and
subscriptions of a reader fire, `get-at` returns values, a `readers:` matcher that names it admits its readers.

**D7. A folder hands it down.** `inherit` accepts `["list"]` and `["read","list"]` in either order. One search serves
both: the nearest object above that stores a `$policy` (ADR-0226 D3). `["list"]` lets those on the folder's `list`, or on
its `read` where it has none, list what is below it, and the object's own signed-in owner. `["read"]` alone leaves
listing to those who may read. A marked anchor governs with its `list` as with the rest of its policy. The `400` below an
anchor, the `409` `governing-anchor` of a delete and the lock of a creation (ADR-0226 D4, D5) count people who would
newly find an object as they count people who would newly read it.

**D8. Secrets.** The `$policy` of a secret takes no `list`: the list of secrets shows what the caller may read (ADR-0087).

**D9. Reading it back.** `?meta=policy` shows `list` when the policy that applies has one, and `listFrom` when a folder
handed it down. `&raw=1` shows it when it is stored.

**D10. Verbs have no `list`.** A verb is shown in discovery to whoever may read or execute it (ADR-0139). That is already
apart from reading its code. A verb policy with `list` is `400`.

**D11. The token.** `object-list-policy` is always advertised and has no setting: a host where nobody writes `list` behaves
as one without it. A host that does not have the feature refuses the member and the two arrays with `400`, as it refuses
any member it does not know (ADR-0031), so nobody believes in a rule that is not applied.

**Where it is enforced.** The effective policy carries the list, and the resolver of ADR-0226 fills it from the same
records. Both executor modes ask it, over all three stores, which keep `$policy` as text. A
change of a `list` does not move a replay floor (ADR-0158): a stream with replay is on the object's own path and asks for `read`. The set an
`onDelete` carries for subtree streams (ADR-0159) gains the list.

## What an attacker gains

- **Who controls a verb:** nothing. No capability writes `$policy`. A verb sees by `query` and `shape` what its caller may
  both read and list, which is never more than the caller may read.
- **Who controls a request:** they learn that an object exists only where its owner, or the owner of the folder it was put
  in, listed them. The `403` tells them what the listing already did.
- **Who owns a folder:** they can show the names of what others put there without a `$policy`, as ADR-0226 lets them show
  its content. A creator who states a `$policy` is out of their reach.

## Alternatives considered

- **The right on the folder, as in a file system.** See Context. It also needs a rule for what a listing of the whole tree
  shows across folders.
- **Only the listing changes, and a `GET` stays `404`.** A little less code. The caller sees an entry, opens it
  and is told that it does not exist, and a client drops it as deleted. Turning a `404` into a `403` later is not an addition.
- **`403` for every refusal to a caller on `list`.** One sentence shorter to explain. It touches each of the places that
  hide an object from a non-reader, and preconditions must go on treating the caller as one, so every place
  needs two questions. The gain is a truer answer to a `DELETE` that was going to be refused anyway.
- **List implies nothing without read.** `list` could then only narrow. It would give unlisted objects and not the folder
  of requests.
- **Owners always find their objects.** An owner who leaves themselves out of `read` cannot read either (ADR-0031). Two
  rules for one kind of list are harder to remember than one.
- **Entries with a count, a time or a type.** Each says something about content the caller may not read.
- **An `unlisted` flag.** It covers one of the two wishes and is a second way to write part of a list.

## Consequences

- The paths below a folder contain its name. A folder with a narrow `list` that hands down only `read` is still named by
  every entry below it; `["read","list"]` keeps both out of listings.
- A person can write a rule where `list` is wider or narrower than `read`, and must know that an unlisted object is not
  secret and that a path can say too much. The guide says both.
- A client of the listing must accept an entry without `properties`. The `restact` command and the bridge do.
- A caller on `list` only gets `403` from a `GET` and `404` from a refused `DELETE`, which can look like "already deleted".
- A listing decides one more list of at most 64 entries for a row whose policy has one, and reads nothing more. A
  prefix full of unlisted objects costs a scan as a prefix of unreadable ones does, under the same caps (ADR-0071).

## Channel reach (consumer ADR-0052)

The HTTP API has the member, the entry and the `403`. `/mcp` and `restact mcp` pass listings and problem documents through,
and the text of their `list_objects` tools says that an entry may be a path alone. The data-plane, auth-tokens and
http-basics sheets of the plugins describe the member and the token.

## Not decided here

- A site check (ADR-0221) judges values that are read. An entry with a path alone holds none, so no check runs for it.
- A capability that shows a verb what its caller may only list would need a token and a function of its own.

## Residual risk

- The path of an unlisted object can reach a reader through a value in another object, a verb's route in discovery, the
  read set of an invocation, a hook's event or a log.
- The time a listing takes, and the number of empty pages, show roughly how much it left out (ADR-0071).
- A name that only existed for a moment stays in the logs of whoever listed it.

## References

- Objects draft, "A separate list permission"; core draft, extension point E14; Events draft, subtree delivery.
- `host/src/object_list.rs`, `host/src/wasm_exec/data.rs`, `host/src/sse.rs`.
- Microsoft, "File Access Rights Constants" (`FILE_LIST_DIRECTORY`) and "Access-Based Enumeration"; AWS, "Actions, resources,
  and condition keys for Amazon S3"; Google Drive API, `permissions.allowFileDiscovery`.
