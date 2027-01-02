# Object data semantics (`/act/<obj>` — the noun)

## JSON writes are merges

```sh
curl -gsS -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"title":"Hello","body":"…"}' "$BASE/act/docs/page"     # → 201 created, 204 replaced
curl -gsS "$BASE/act/docs/page"        # → {"title":"Hello","body":"…"}
```

- `PUT` **merges** the members you send into the object (it does
  not replace the whole object), and a `null` member **removes** that property
  (feature `put-null-removes`; same authority as setting it). Values are **typed** (feature `typed-values`): a string, number, boolean, array or object is stored and returned as sent; a top-level `null` removes. Numbers are I-JSON (finite, whole numbers within ±(2^53−1), else `400`), nesting is capped at 64 levels, and `filter=k=5` matches both `"5"` and `5`.
- `GET` returns the properties the caller may read; an object with no stored
  data is `404`.
- A plain `GET`, `PUT` or `DELETE` takes no query parameter (`DELETE` takes `_cascade`, see below): `?zz=1` is `400` once the caller is authorized, so a
  link with a cache-busting or tracking parameter fails. A `:get` HTTP accessor with `*` in `request_query` accepts it.
- Per-property write ACLs and `final` (write-once) are honored per field, and so is a declared `maxBytes` (feature `property-max-bytes`; UTF-8 bytes of a string, canonical JSON otherwise): a larger value is `413` `object-too-large`. A stored value over a new limit stays readable and may be removed.
- Inherited values and used defaults a caller may read are bounded at 32 MiB parsed per read: past that, `GET`/`HEAD` and a write with `If-Match` answer `507` `memory-limit`. A bound verb is not refused: each `get` resolves its value when asked, and repeated gets may then see a concurrent write. A `runs_as=owner` verb, a verb it composes, a hook or a firing reads an inherited value each time it asks.
- Caps: ~1024 properties / ~1 MiB / 24 MiB once parsed (the host's estimate of memory) per object (`413` beyond); a JSON document over ~1M values or ~65k objects is `400`; writes are metered
  against the per-tenant quota.

## Ownership: first-writer-owns

The first writer of an object becomes its `$owner`. By default only the
owner can read, write or delete it (an object `anonymous` owns is public-read; under auth, a public verb changes a seeded one for an anonymous caller only if its `write` says `public`).
Undeclared properties follow the effective object policy. A declared ACL can narrow access
further. To share, name readers in `$policy.read`; to share everything below an object too,
add `"inherit": ["read"]`: `{"$policy":{"read":["public"],"inherit":["read"]}}`.

An operator may limit who creates (`RESTACT_CREATION_ALLOW`): where no governing anchor reaches the path, an
unlisted caller's create gets `403` `forbidden` (from a verb, an object error `forbidden`),
`creating '<path>' is limited to the accounts the operator allows (RESTACT_CREATION_ALLOW)`.
A path holding an object the caller may neither read nor write answers the same.

## `$policy` and `$owner` (the only client-writable `$` fields)

By default, only the object's owner can set `$policy`. Under policy inheritance,
the owner of the nearest governing ancestor sets it, even when the object is
itself a policy anchor. Other callers get `403` if they can read the object
and `404` if they cannot. On an object somebody else owns, that anchor owner
names `read`, `write` and `delete` (a list left out is `400`): `owner` there is
the object's owner, so add your own `sub:` to the lists you want to stay in.

A `$policy` with `"inherit": true` (needs `RESTACT_POLICY_INHERITANCE`) may also say who creates below it with
`create` (feature `object-create-policy`; without it `write` decides, and with it `create` alone does) and may
name `creator` (feature `creator-matcher`) in `write`/`delete`, the owner of the object changed. A refused
creation is `404` to a non-reader, else `403`. The rules are in `restact-auth-tokens`.

`prop:<name>` (feature `prop-matchers`) admits whom the object's `<name>` property names: one name, or each text element
of a list. Whoever may write the property decides who gets in. No verb changes a list that the object's own `$policy`
names (`403` `forbidden`); change it with a `PUT`.

`$policy.publish` (feature `event-publish-policy`) decides who publishes to the object's topic. Without it only the
owner and verbs the owner wrote may, unless the operator sets another default. Create the object before a verb
publishes to it. `{"$policy":{"read":["public"],"publish":["code:owner"]}}` admits the owner's verbs, whoever runs
them; the entry forms are in `restact-auth-tokens`.

```sh
# widen writes to a group. A $policy write REPLACES the whole rule, so name read too and keep owner:
curl -gsS -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"$policy":{"read":["public"],"write":["owner","group:builders"]}}' "$BASE/act/rooms/lobby"
# Only the caller who can set the policy can read it back.
curl -gsS "$BASE/act/rooms/lobby?meta=policy"        # add &raw=1 for only-explicit
# who created / last wrote it (read-gated like a GET; needs `object-provenance`):
curl -gsS "$BASE/act/rooms/lobby?meta=provenance"    # {created,updated}:{subject,actor?,at}; never a grant id
# what the caller itself may do (needs `object-access-read`; advisory, never cache it):
curl -gsS "$BASE/act/rooms/lobby?meta=access"        # {read:true,write,delete,manage}; false for write/delete/manage if anonymous under auth, read-only grant, or outside Restact-Write-Scope; a non-reader gets the GET's 404
# ownership is FIXED: restating the current owner is a no-op (204), anything else is 403.
# Share with $policy instead of handing the object over:
curl -gsS -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"$policy":{"read":["owner","sub:bob"],"write":["owner","sub:bob"]}}' "$BASE/act/rooms/lobby"
```

Any other `$`/`@` field in a `PUT` → `400` (reserved). An object path with a `.` or `..` segment
(literal or `%2e`) is `400 invalid-input` on every data-plane method and on `:verb` calls, and so is a path longer than 1024 bytes after decoding (the detail names the cap, never the path). Creating an object with more than 32 path segments is `400 invalid-input`; one already stored deeper stays usable. So is creating one whose path holds a control, format or blank character (U+200B, a no-break space) or a segment that starts or ends with a space; U+200C, U+200D and variation selectors pass directly after a visible non-ASCII character. A path containing `%00`, or a string or member name holding U+0000 in a stored value or JSON body, is `400 invalid-input` too. `shared`-scoped
properties are not writable through the data plane (`403`) — they change via a
verb's `object.set`.

## Conditional requests

`GET` responses carry an `ETag`, opaque and covering the object's own `$owner` and `$policy`, so a policy or owner change changes it. `?meta=policy` has no `ETag`; to edit a policy: `GET` the object and keep its `ETag`, `GET ?meta=policy&raw=1`, `PUT` `$policy` with `If-Match: <ETag>`, and on `412` start again.
 Use `If-None-Match` for caching (`304`) and
`If-Match` for optimistic concurrency (`412` on a lost race → re-GET, re-apply).
`PUT` with `If-None-Match: *` creates the object only if it does not exist yet (`412` if it
does), atomically, so concurrent first-creates have one winner; on `412`, re-GET and merge.
Both headers work the same on JSON values, binary values (the `ETag` is opaque, not the content hash),
`GET` and `DELETE`; a malformed value (unquoted tag, `*` mixed with tags, non-ASCII) is `400`.
A caller who may read an object but not write or delete it gets `403`, never `412` or `400`. A caller
who may not read an existing object is answered as if it were absent: `GET` and `DELETE` are the plain
`404`, and a `PUT` to it gets the answer the same `PUT` gets at an absent path (the creation rules' `403`
or `404` where they refuse it, then the outcome of any `If-Match` / `If-None-Match` against nothing, then
`413` `object-too-large` where the write alone is over a per-object cap, `429` `quota` where you are at the object limit, `409` `ancestor-claim`, else `404` with nothing written). A `PUT` to a path with nothing stored creates
the object, subject to the creation rules; on a readable object the caller cannot delete, `DELETE` is `403`. `If-Match` (a list or `*`) is always `412` for a caller who may write the object but not read it, since they hold no `ETag`.

Where a verb makes the write, there is no stored tag to compare, so a precondition is refused: a
`PUT`/`PATCH`/`POST`/`DELETE` that an accessor verb serves (`:update`, `:set`, `:create`, `:delete`)
carrying `If-Match` or `If-None-Match` is `400 invalid-input` and the verb does not run. Guard it with
a version field in the body instead. An accessor-served `GET` (`:get`, `:list`) has a weak
`ETag` over the verb's output: `If-None-Match` with it is `304`, `If-Match` with any tag is `412` (only `*`
passes), and a malformed value is `400`.

## Binary values (features `binary-values` / `object-binary` / `object-binary-write`)

A `PUT` with a **non-JSON** `Content-Type` stores the raw bytes (on a path no `:update` accessor serves, a non-empty body with no, a blank, or a malformed `Content-Type` (a comma anywhere in it, or not `type/subtype`) is `415` `invalid-input`, like a missing one, nothing written, and more than one `Content-Type` line is refused whatever the body; an accessor receives the body unparsed); the object's
representation *is* those bytes:

```sh
curl -gsS -X PUT -H 'Content-Type: image/png' --data-binary @avatar.png \
  "$BASE/act/users/alice/avatar"
curl -gsS "$BASE/act/users/alice/avatar" -o got.png    # bytes + stored type + ETag
```

- Over the server's blob cap → `413`.
- A binary value and JSON properties sit side by side on one object: a binary `PUT` leaves the properties, a JSON `PUT` leaves the binary value, and `GET` serves the binary value when one is stored. The per-object caps count the properties and the small reference to the bytes together, so a binary write can be `413` `object-too-large` too. A compiled verb can write one too (`set-bytes` / `set-bytes-at`, feature `object-binary-write`), authorized as a binary `PUT` by the principal the verb runs as; a JSON media type is `invalid-input`, over the size cap `object-too-large`, over the storage quota `quota`. Script verbs can read and remove (`remove-bytes`) but not write. A verb can also delete an object (`delete` / `delete-at`, feature `object-delete`) with a data-plane `DELETE`'s authority.
- A binary write (`PUT` or a verb's `set-bytes`) fires the same lifecycle hooks and events as a JSON write (`onCreate` new, `onChange` existing), payload unchanged and without the bytes; a refused write fires nothing.
- A store error reading a binary value → `503` (never `404`); a `$blob` reference whose bytes are missing or corrupt → `500` (a matching `If-None-Match` is still `304`: it reads no bytes); writing the same bytes again repairs it. A verb's `get-bytes`, `get`, `get-at`, `get-many-at`, `shape` and `shape-at` fail with the same status on a store fault. A read that keeps losing a race with an overwrite of the same object, or a binary write whose bytes were reclaimed before it committed, is `503` (retry). Bytes are deleted once no object references them.
- A body-inspecting proxy in front of the host must read bodies the same way; see "Running behind a filtering proxy" in the host's `docs/operate/production.md`.
- **Through the MCP bridge, `put_object` and `delete_object`** can dispatch an `:update` or `:delete` accessor that runs as you by default.
  `RESTACT_MCP_FOREIGN_ACTIONS` (default `read-only`) limits such a write to its own path and the paths under it on a host with
  `invocation-write-scope`, and refuses it on a host without that feature when a listed accessor is another principal's; `allow` turns
  this off. `RESTACT_MCP_WRITE_SCOPE` (unset by default; `none` or one to 16 path prefixes) sends the scope on every data and verb
  call, whoever owns the verb (where both settings apply, the narrower wins), and refuses the deploy, verb-management and registration tools; a host without
  `invocation-write-scope` is refused. Their `idempotency_key` counts only when such an accessor serves the write; a plain
  write ignores it. `put_object` takes `if_none_match: "*"` to create only (`412` if the object exists; needs
  `conditional-requests`).
- **Through the MCP bridge** (when the operator set `RESTACT_MCP_FILE_ROOT`; needs
  `binary-values`): `put_blob {path, file, content_type}` uploads a file and
  `get_blob {path, file, overwrite?, inline?}` saves one, returning
  `{bytes, contentType, etag}`. `file` is relative to the root — an absolute
  path, a `..` segment or a symlink out of it is refused; `get_blob` never
  overwrites unless `overwrite: true` (which also needs `RESTACT_MCP_ALLOW_DATA_WRITES`; the replaced file is written 0600) and never creates directories;
  `inline: true` returns base64 (at most 64 KiB) instead of writing a file;
  `put_blob` needs `RESTACT_MCP_ALLOW_DATA_WRITES` and refuses a file over
  `RESTACT_MCP_MAX_BLOB_BYTES` (default 25 MiB) before sending. The same cap bounds a body
  `get_object`, `resources/read` and a verb tool return inline; a larger one is refused naming
  that variable (an object read also points at `get_blob`). `put_blob` also refuses a
  JSON-family `content_type` (`application/json`, `text/json`, any `+json`): the
  host would merge that body into the object's properties, not store a blob, so
  use `put_object` for properties. The object `path`
  must be plain ASCII with no `?`, `#`, `:`, `%`, whitespace or dot segment.
- Responses are **privately cacheable**: `Cache-Control: private, max-age=3600` +
  `Vary` over the identity headers the host reads (per-caller browser caching; the ETag
  revalidates via `304`, which refreshes both headers). A JSON object read
  carries `Cache-Control: no-cache` (`private, no-cache` for a signed-in caller).
- Script-capable types (`text/html`, `image/svg+xml`, `application/xml`, `text/xml`, `text/xsl`, `multipart/x-mixed-replace`, `*+xml`) are served
  `Content-Disposition: attachment` (they download, not render) — a stored HTML
  value can't run same-origin script.
- `application/json` / `*+json` bodies are never blobs — they're the normal
  property merge.

## DELETE

`DELETE /act/<obj>` removes the object (`$policy.delete` gated, default
owner-only). Under `strict` binding (`service.objectBinding`) the delete **cascades to every verb anchored at the object**
(bound to it, or an `{id}` pattern beneath it); it is `403` (`404` if you cannot read the object) unless you could remove every one directly: `manage` on the verb, plus owning and writing the object. The object goes first: after a `503` either no object or verb was removed, or the object is gone and any verb not yet removed remains. Repeat the `DELETE` to remove them: with no object there it needs only `manage` on each remaining verb (else `404`).
Objects below it stay.
While one of them runs as its owner or has the invoker grant, the delete is `409` `object-binding` and removes nothing. `restact_blocking_verbs` lists those (at most 16). `DELETE /act/<verb>/code` each, then delete the object. With no object at the path, create it again first; a closed data property (below) can be opened without it.
The same `409`, while objects are stored below the path, covers a verb with a data property that is `shared` or not readable by `public`: `PUT /act/<verb>/props` with `scope: instance` and `read: ["public"]` for each, then delete the object. If another verb's rule blocks that write, the detail says what to do.

To delete data and no code, check that discovery lists `delete-refuse-cascade`, then send `DELETE /act/<obj>?_cascade=refuse`: it is `409` `object-binding`, removing nothing, while any verb would go (all listed, at most 16). Without the token do not send it: the server may ignore it and delete the verbs. On a verb property (`DELETE /act/<obj>:<verb>/code`) it is `400`, whatever its value.

Under policy inheritance, deleting a marked anchor (`$policy.inherit: true`) needs the authority that sets its `$policy` (`403`, or `404` if you cannot read it), and is `409` `governing-anchor` while a stored object below it takes its policy, or the readers `inherited` stands for, from it (not retryable as is). Exits: delete those descendants, give each its own `$policy` without `inherited`, or un-mark the anchor and then delete it. The delete of any object with a `$policy` answers the same while it would give an object below it new readers, or would list it to new callers. A write that creates an object with no `$policy` below an anchor, removes a `$policy` there, starts to use `inherited` in a `read` list or un-marks a nested anchor is `409` `conflict`, storing nothing, if the anchor changed during the write (with governed creation on and no anchor left, a creation or a `$policy` removal gets that rule's `403` instead): before sending the write again, confirm that the anchor is still there and marked (`?meta=policy&raw=1`, answered to whoever may set its `$policy`; a plain `GET` does not show the mark), since with no marked anchor above, the object is stored with no inherited policy. With authentication configured, a creation can also be `409` `conflict` when a parent path changed while it was in progress; send it again.

## Accessor dispatch (check `service.accessorDispatch`)

When enabled and an accessor verb is deployed on the object (`:get`, `:list`,
`:update`, `:set`, `:create`, `:delete`), a bare-object CRUD request dispatches
to it instead of serving stored data — so `GET /act/feed` may run `feed:get`.

An accessor is not a read boundary: its `execute` policy governs only the method it serves, so `get-at`, `get-many-at`, `query`, the `GET /act` listing, subscriptions, `?meta=` and `readers:` still read under the object's `$policy`. Set `$policy` (or sit under a governing anchor) to keep data private. Deploying a `get`/`list` accessor, or a `PUT …/policy` on one, whose `execute` is narrower than the read it fronts answers with `Restact-Warning: accessor-read-boundary;verb=<get|list>;target=<object|instance>`; it is advisory, and silence does not prove the data is private.
If a data read returns something computed rather than what you `PUT`, an
accessor is in play: read the raw stored data via the verb-free channels
(`?meta=policy` for policy; check discovery for the object's deployed verbs).

An operator (a `RESTACT_ADMIN_REOWN` subject, own credential) whose write would run an accessor somebody else owns or wrote gets `403 forbidden` naming it, unless it is native or a trusted author's. Repeat with `X-Restact-Operator-Exempt: run-accessor`, or `skip-accessor` on `PUT`/`DELETE` to act on the stored object (`restact put`/`rm` `--run-accessor`, `--skip-accessor`). Both, or `skip-accessor` on another method: `400`; `skip-accessor` from anyone else: `403`.

## Secrets (feature `secrets-management`)

A credential for an outbound call or a webhook is not an object. It lives at `/secrets/<name>`, beside `/act`, and its value is never readable. Without the feature `/secrets` is `404`; never store a credential in an object instead.

```sh
# the value comes from a file on stdin: never an argument, never through a model
jq -Rs '{value: rtrimstr("\n"), connectors: ["ws/1/connectors/pay"]}' < secret.txt |
  curl -gsS -X PUT "$BASE/secrets/ws/1/key" -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' --data-binary @-
curl -gsS -H "Authorization: Bearer $TOKEN" "$BASE/secrets/ws/1/key"            # version, connectors, verifiers; no value
curl -gsS -H "Authorization: Bearer $TOKEN" "$BASE/secrets?prefix=ws/1/"        # {"secrets":[…],"nextPageToken":…}
```

- `PUT` merges: `value` (a string of at most 32,768 bytes, else `413`), `connectors` (array of paths), `verifiers` (array of `{route, owner}`), `$policy`. Any other member, `null` and a list sent as a string are `400`. `201` when it creates, else `200`.
- A new secret is its creator's alone; a creating `$policy` broader than owner-only is `400`. Share it with a later `PUT`. `read` lets a principal see it **and use it** where it is bound. Only its own owner may change its `$policy`, which takes `read`, `write`, `delete` and `"inherit": false`.
- Every new value gets a new random `version`. Compare it for equality only.
- `If-Match` and `If-None-Match` work on `PUT` and `DELETE` as on an object. Any query parameter on them is `400`, and so is `Restact-Write-Scope`.
- After a `503` to a `PUT` with a `value`, send it again: reading the `version` shows only that moment. After a `503` to a `DELETE`, repeat the `DELETE`.
- A sub-token is `403` everywhere here, and a delegated token may not send a `value` (`403` `delegation-bound`). No verb, hook, event, `/mcp` tool or `restact mcp` tool reaches a secret.
