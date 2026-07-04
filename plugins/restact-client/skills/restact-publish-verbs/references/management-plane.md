# Managing a deployed verb — the `:verb/<property>` plane

A verb is itself an object; its facets are properties operated on with plain
HTTP. Discover what exists and which methods each accepts — never guess:

```sh
curl -is -X OPTIONS "$BASE/v1/docs:summarize"        # methods + accepted source languages
curl -is -X OPTIONS "$BASE/v1/docs:summarize/code"   # the Allow set for a property
```

## `…/code` — the verb's code

| Op | Request | Result |
|---|---|---|
| Read | `GET …/code` (`Accept: text/javascript` etc. negotiates source vs wasm) | the stored source / component |
| Replace | `PUT …/code` with `Content-Type` = the language | `204`; wrong type → `415`, oversized → `413`, parse failure → `422` |
| Remove | `DELETE …/code` | `204` — un-deploys; on a shadowed native verb this re-exposes the native default |

Read-back before replace is the safe iteration loop: `GET` the current source,
edit, `PUT` it back — and keep a local copy so you can restore.

**Prototype overrides:** `PUT /v1/docs/42:noise/code` defines `noise` *on that
entity* — an override; `GET` returns the *effective* code, resolving up the
inheritance chain.

## `…/policy` — authorization

```sh
curl -gsS -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"execute":["role:editor","role:admin"]}' \
  "$BASE/v1/docs:summarize/policy"        # → 204
```

`{owner?, read, execute, write}`; each action a matcher or OR-list
(`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:k=v`). Defaults:
read/execute `public`, write `owner`. Bad matcher → `400` (fail-closed). See
the `restact-auth-tokens` skill for matcher semantics.

## `…/meta` — read-only descriptor

`GET …/meta` → owner, kind, **effective** limits (after server clamping),
declared capabilities, and call graph. The first place to look when a verb
behaves unexpectedly ("did my `?fuel=` request survive the clamp?", "who owns
this?").

## `…/props` — declared data properties

`GET …/props` reads the verb's data-property profile; `PUT …/props` declares
properties (name, `scope: instance|shared`, `final`, per-property read/write
`acl`) → `204` (feature `data-properties`). Declared ACLs govern both the data
plane and in-verb `obj.get`/`obj.set`.

## Idempotent redeploys

`POST /v1/modules` on a route you own **replaces** the verb — safe to re-run in
seed scripts. To tear down: `DELETE …/code`. In coupled object-binding modes,
deleting the *object* (`DELETE /v1/<obj>`) cascades to its bound verbs.
