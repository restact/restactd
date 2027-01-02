# Managing a deployed verb — the `:verb/<property>` plane

A verb is itself an object; its facets are properties operated on with plain
HTTP. Discover what exists and which methods each accepts — never guess:

```sh
curl -is -X OPTIONS "$BASE/act/docs:summarize"        # 204 + Allow: GET, HEAD, OPTIONS (function) or POST, OPTIONS (action)
curl -is -X OPTIONS "$BASE/act/docs:summarize/code"   # the Allow set for a property
```

No property takes a query parameter: any is `400` `invalid-input`, named in `errors[0].source.parameter`, and
nothing changes.

## `…/code` — the verb's code

| Op | Request | Result |
|---|---|---|
| Read | `GET …/code` (`Accept: text/javascript` etc. negotiates source vs wasm; a script verb's answer has `Vary: Accept`) | the stored source / component; `ETag` = its sha256 |
| Replace | `PUT …/code` with `Content-Type` = the language (optional `If-Match`) | `204` + new `ETag`; `201` when it creates your own definition over an inherited verb (below); nothing stored or inherited → `404`; `If-None-Match` → `400`; wrong type → `415`, oversized → `413`, parse failure → `422`, stale `If-Match` → `412` |
| Remove | `DELETE …/code` (optional `If-Match`†) | `204` — un-deploys; on a shadowed native verb this re-exposes the native default. A native verb's own route takes no write (`403`), and a route that would override a native is `403` unless the host opted it in |

Read-back before replace is the safe iteration loop: `GET` the current source,
edit, `PUT` it back with `If-Match: <the ETag you read>` — and keep a local copy
so you can restore.

† **Conditional management (feature `verb-conditional-requests`, ADR-0108).**
`code`, `policy` and `props` each carry their own `ETag` (a policy edit never
invalidates the code tag, or the reverse). `If-Match` is honoured on
`DELETE …/code`, `PUT …/policy`, `PUT …/props` and `POST …/rollback`
(compared with the current code tag — use the `ETag` of the default, source
representation of `GET …/code`, not of an `Accept: application/wasm` read);
a stale tag → `412 precondition-failed`,
nothing changes; `*` matches every verb that exists, lost code included. Without the feature only `PUT …/code` honours `If-Match` and
the others ignore it, so never rely on it there. The tag names the stored code,
so a guarded `PUT …/code` may upload another language. Preconditions are checked after
authorization: no right → `401`/`403`, never `412`.

A store or lock fault on a `:verb` request or a deploy is `503` `unavailable` with `Retry-After: 1`, reads of
`…/code` and `…/history` included; a write refused because a store file is damaged has no `Retry-After` (an
operator restores it), except that one refused because a `readers:` rule could not be checked carries it. Missing or damaged code is not a store fault: a read is `404` ("no code stored" for a component, "no source stored" for a source verb), a rollback to it or
a component's policy write `409`, and a component's props write or a source verb's policy write a `503` with no `Retry-After`
(redeploy it, with the same code or new code; only the owner can when a PostgreSQL node cannot load the verb).

An HTTP verb's declaration (`http`, `request_headers`, `request_query`, `http_produces`, `redirects`, `verify`, `verify_secret`) survives `PUT …/code` and `POST …/rollback`; change it with a `POST /act/modules` redeploy that states it. If the operator later narrows the request-header ceiling below a stored declaration, the verb answers `501` until redeployed, naming the field unless the host now denies it.

**Prototype overrides:** `GET …/code` returns the *effective* code, resolving up
the inheritance chain. `PUT /act/docs/42:noise/code` edits `noise` if it is
stored at that route (`204`, needs `write`). If it is only inherited, the write
creates **your own** definition there (`201` with `ETag`, `Location` and a
deploy body). If neither, `404`.

- Needs what `POST /act/modules` needs at that route, plus `read` on the
  inherited code. Not `write` on the inherited verb.
- The new verb is yours, runs as its caller and counts against your verb quota.
  It keeps the kind, limits, declarations, withheld capabilities and the
  `read`/`execute` rules (`owner` now means you), so an override of a public verb
  is public at once. History is empty; data-property declarations are not copied.
- `409` `conflict` (use `POST /act/modules`) when the inherited verb runs as its
  owner, is a lifecycle hook, verifies webhooks, is provided by the server, or has
  the `invoker`, `event` or `llm` grant.

## `…/policy` — authorization

```sh
echo '{"execute":["role:editor","role:admin"]}' |
  restact put docs:summarize/policy --content-type application/json   # → 204
```

`PUT` accepts a JSON object with only `owner`, `read`, `execute`, `write` and `invokerVia`.
A policy write creates nothing: where no definition is stored at that exact route
it is `404` (save the code there first, then set the policy).
Omitted actions keep their current values. Omit `owner` or repeat its exact
value. A different owner string returns `403`. For each action, send a matcher
string or a nonempty OR-list of up to **64 matchers**, each at most **512 bytes**
(`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:k=v`, and
`readers:<path>` with feature `readers-matchers`). An unknown key, a non-string
owner, an invalid action value or matcher, or either limit exceeded returns
`400 invalid-input` without changing the policy. The write also checks the stored
code as a deploy does: calls a deploy now refuses are `400 invalid-call-graph`
and an import the host no longer offers is `403 disallowed-import`, with no
`Retry-After`. Deploy the verb again; retrying the write does not help.

`invokerVia` (feature `identity-invoker`, `sub:<id>` matchers only) names the accounts whose `runs_as=owner`
verbs may call this verb for somebody else, so that its `caller.invoker()` answers there and does not end it with `403`. It
admits nobody: put the account in `execute` as well. Omitted keeps it, `[]` clears it.

With `verb-private-default`, a new verb starts owner-only for every action
unless you request `exec=public` to open execution. Older hosts default to
public reads and execution and owner-only writes. `GET` returns an `ETag`†
and `PUT` accepts `If-Match`†. See the `restact-auth-tokens` skill for matcher
semantics.

For a `get` or `list` accessor, the `201` of `POST /act/modules` and the `204` of
`PUT …/policy` can carry `Restact-Warning: accessor-read-boundary;verb=<get|list>;target=<object|instance>`
when `execute` is narrower than the object read it fronts. An accessor's policy
does not guard the object's other read paths; set the object's `$policy`.
`restact` prints a `warning:` line and the bridge adds a `Warning:` block. Ignore
unknown members.

A `POST /act/modules` of a verb named `get`, `list`, `create`, `update`, `set` or `delete`, with accessor
dispatch on, adds a `warnings` entry (the name is an accessor, the method and path it serves, the object's
`$policy` is the boundary) and the member `accessor-name;verb=<name>`.

Without `fuel`, a `POST` also warns above 163,840 bytes of JavaScript or 65,536 bytes of Python
at the default 200 million fuel. A lower `RESTACT_MAX_VERB_FUEL` ceiling lowers both thresholds
proportionally. The warning suggests increasing `?fuel=`. When the default already equals the
ceiling, reduce the source size or ask the operator to raise the ceiling. `PUT …/code` (`204`)
carries none of these warnings.

A lifecycle hook (`onCreate`/`onChange`/`onDelete`) deployed with authentication on also warns when its owner
could not read somebody else's object at its pattern with no `$policy`: it is skipped there. Set
`$policy.read`, or `"inherit": ["read"]` on a folder above that the owner may read.

## `…/meta` — read-only entry and members

`GET …/meta` → the verb's discovery entry plus members: `route` and `verb` (kind, **effective** limits (after server clamping), declared capabilities, call graph, `httpVerb` for an HTTP verb; no data-property `default` or `acl`, read those at `…/props`), `owner`, `grants` (the gated capabilities the verb holds), `limits`, `deploymentTag` (for `If-Match` on `POST /act/modules`; none on a native verb), `sourceMediaType` (a verb deployed from source), `boundVia` (while stamped) and `paused: true` (while a hook is paused). The first place
to look when a verb behaves unexpectedly ("did my `?fuel=` request survive the
clamp?"). Every reader gets the same body. Every property that serves `GET` also serves `HEAD`.

## `…/access` — what runs here, and may I run it?

`GET …/access` (feature `verb-access-read`) → `{"route","kind","runsAs","invoker","read","execute"}`: the definition an
invocation at this path runs (`route` is its pattern) and the caller's own `read` and `execute`. A caller who may only run
the verb gets it too; one who may do neither gets what `…/meta` answers them. `execute: true` is no promise: a quota can
still refuse the call, the verb may not be able to run as its owner now, and a webhook-signed verb needs a valid
signature. No `ETag`; never cache it.

## `…/props` — declared data properties

`GET …/props` reads the verb's data-property profile, a JSON object whose only member is
`dataProperties`, the array of declarations; `PUT …/props` takes that same object (a bare array is `400`, and so is a declaration or `acl` that is not an object) and replaces
every declaration (name, `scope: instance|shared`, `final`, `maxBytes`, per-property read/write
`acl`) → `204` (feature `data-properties`); each `name` and `type` at most 256 bytes, at most 256 declarations, `scope`, if present, `instance`/`shared`, each `acl.read`/`acl.write` 1 to 64 known matchers of at most 512 bytes (an unknown matcher, an empty name such as `role:`, or `[]` is refused; leave a list out for its default), `default` at most 64 KiB (measured as a stored value), `maxBytes` (feature `property-max-bytes`) an integer from 1 to 1,048,576 that a `default` beside it does not exceed (smallest of one level applies; UTF-8 bytes of a string, canonical JSON otherwise), the whole array at most 2 MiB once parsed, else `400 invalid-input`; an unknown member, or a missing `dataProperties`, is also `400` (declaration: `name`, `scope`, `final`, `type`, `default`, `maxBytes`, `inherit`, `acl`; `acl`: `read`, `write`; body: only `dataProperties`), so a typo is never silently dropped; `ETag`/`If-Match`† as for policy. Declared ACLs govern both the data
plane and in-verb `obj.get`/`obj.set`.

A name can be declared by another verb too, on a pattern that matches the same objects (`notes/{id}` and `notes/7`).
The `PUT` is `409` `conflict`, storing nothing, when the other rule's owner owns the higher object on the path both
patterns share, when neither owner owns one there (the later save loses), when your rule is `shared`, or when both
verbs sit on the same pattern. The detail lists the names:
rename them, or ask the other owner. Otherwise it is `204` with `Restact-Warning: property-overlap`, and both rules
apply: every read or write list must admit the caller, one `final` is enough, the smallest `maxBytes` applies, one `instance` rule makes the value the
object's own, and `default`, `inherit` and `type` come from the more specific rule of that scope. A pattern with more
segments replaces them instead. `GET …/history` (needs `write`) lists the overlaps in `propertyOverlaps`
(`name`, `kind`: `same-level`, `instance-over-shared` or `deeper`, and `route` if you may read that verb; at most 256, with
`propertyOverlapsTruncated: true` when cut). `restact put` prints the warning as a `warning:` line, and the bridge's
`set_verb_props` returns it in `warnings`.

A property that is `shared`, or whose `read` list has no `public`, stays while an object its rule may cover is stored:
below the path's part before the first `{…}`, at that object too for a path with no `{…}`, and any object for a path
that begins with one. A `PUT` leaving the name out, and `DELETE …/code` of the verb, are `409` `conflict`, naming the
properties. Write each with `scope: instance`, `read: ["public"]` first, then remove it. An `instance` name that
another staying verb declares with the same `read` list for all those objects is not held. Where the opening write is
refused for another verb's rule, or would repeat a stored matcher the server does not accept, the detail says what to do.
The root operator (a root-scope verb), whoever may remove a reserved-name verb and, under `strict` binding, whoever
may delete the missing object a verb with such a property is bound to may also `GET …/props` and send the opening
`PUT` with `If-Match`.

## Idempotent redeploys

`POST /act/modules` on a route you own **replaces** the verb — safe to re-run in
seed scripts. With `verb-private-default` the re-run keeps the policy you set
(`exec` overrides `execute` only); add `If-None-Match: *` (feature
`verb-conditional-requests`) when a re-run must never overwrite an existing verb, or `If-Match` with the
`deploymentTag` of `…/meta` (feature `verb-conditional-deployment`) when it must not undo somebody else's deploy. To tear down: `DELETE …/code`. Under `strict` object binding,
deleting the *object* (`DELETE /act/<obj>`) cascades to every verb anchored at it, but is `409` `object-binding` while one runs as its owner or has the invoker grant: delete that verb's code first (or, with objects stored below, while one declares a property that is `shared` or not readable by `public`: see `…/props` above). `?_cascade=refuse` (feature `delete-refuse-cascade`) refuses it while any verb would go. Send it on the object only: a `:verb/<property>` route refuses it like any parameter.

**Lifecycle hooks.** `PUT …/code`, `POST …/rollback` and a `POST /act/modules` redeploy on a
lifecycle hook (`onCreate`, `onChange`, `onDelete`) are owner-only for every caller: a non-owner
gets `403` whatever the verb's `policy` grants (under `strict` object binding `409` `object-binding` if they may not read the object), and the hook's code is left unchanged.
