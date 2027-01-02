# Policy matchers — one vocabulary everywhere

Verb policies, per-property ACLs, and object `$policy` all use the same
**canonical subject matchers**. Each policy action is an OR-list (any match
grants). In a verb policy a single matcher may be a bare string; an object
`$policy` and a property ACL take arrays only (`"read": ["owner"]`), else `400`.

| Matcher | Grants when… | Token claim it reads |
|---|---|---|
| `public` | always (including anonymous) | — |
| `owner` | caller is the resource's owner | `sub` vs the stored `$owner`/verb owner |
| `sub:<id>` | exact subject match | `sub` |
| `role:<r>` | caller holds the role | `roles` (array), or the claim the operator names for OIDC tokens |
| `group:<g>` | caller is in the group (feature `caller-groups`) | `groups` (array), or the claim the operator names for OIDC tokens |
| `scope:<s>` | caller's token carries the scope | `scope` (space-separated) |
| `claim:<k>=<v>` | scalar claim equality | any other string/number/bool claim |
| `prop:<name>` | caller's subject equals THIS object's `<name>` property value, or one text element of it when it is a list (feature `prop-matchers`; valid ONLY in property ACLs and object `$policy` — `400` in verb policy) | `sub` vs instance data. Use `obj.setSubject(name)` to store the real subject. On a pairwise host, outside the verb owner's own chain this requires `identity:disclose` on a non-delegated credential. The default `caller.subject()` is pairwise. |
| `inherited` | a folder above lets the caller read it: the anchor's `read` list, else what a folder hands down, else nobody (feature `inherited-matcher`; valid ONLY in the `read` list of an object `$policy`, `400` elsewhere). Does not let anyone use a connector or a secret | as the list it stands for |
| `creator` | caller is the recorded owner of the object written or deleted, never anonymous; `owner` stays the folder's owner (feature `creator-matcher`; valid ONLY in `write`/`delete` of a `$policy` with `"inherit": true`, `400` elsewhere). Data only: no verb binding, no `$policy` | `sub` vs that object's `$owner` |
| `readers:<path>` | caller may currently `read` the object at `<path>` — the same decision a `GET /act/<path>` by that caller would reach (feature `readers-matchers`, ADR-0108; valid ONLY in verb policy — `400` in object `$policy` and property ACLs) | the object's `$policy`/anchor at request time |

## Verb policy (`GET`/`PUT /act/<obj>:<verb>/policy`)

```json
{ "read": "public", "execute": ["role:editor", "role:admin"], "write": "owner" }
```

- Dimensions: `read` (see code/meta), `execute` (invoke), `write` (replace
  code/policy/props). `owner` is set at deploy and readable in `…/policy`.
  `invokerVia` (`sub:` only) is not an action and admits nobody: it names the accounts whose
  verbs may call this verb for somebody else and let it read `caller.invoker()`; the account's code counts once it saved
  it with its own credential.
- Defaults: on a host advertising `verb-private-default` (ADR-0108) a verb
  deployed through `POST /act/modules` is born `owner` for `read`, `execute` and
  `write`; `exec=public` at deploy opens `execute`. Older hosts: `read`/`execute`
  = `public`, `write` = `owner`.
- `readers:<path>` shares a verb with whoever can see an object, live: sharing
  or unsharing the object changes the verb's audience on the next request with
  no policy write. `<path>` is a concrete object path (no leading `/`, no
  `{…}`, no `.`/`..`, no verb); one leading `/` is removed before the
  policy is stored, two are `400`. The matcher does not admit a caller who
  may not read the object, and an absent object or a malformed `$policy`
  admits no one, so keep `owner` in the list:
  `{"execute": ["owner", "readers:ws/1"]}`. If the host cannot read what the rule
  needs and no other matcher admits, the answer is `503` `unavailable` with
  `Retry-After`.
  **Careful:** `readers:` admits EVERY caller, anonymous included, when it points
  at an object everyone may read (owned by `anonymous`, or shared with `public` by its
  own `$policy` or its folder). Point it at an object whose own `$policy` names its readers.
- A `get`/`list` accessor's `execute` is not a read boundary: it governs only that
  method, and the object's other read paths stay under its `$policy`. A narrower
  `execute` makes the host answer with a `Restact-Warning` header.
- `PUT` sets the actions you send; omitted ones keep their value (ADR-0108
  D14), so `{"execute":"owner"}` leaves `read`/`write` alone → `204`;
  an unrecognized matcher or empty list →
  `400` (fail-closed validation).

## Object `$policy` (data plane, feature `object-policy`)

```sh
curl -gsS -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"$policy":{"read":["public"],"write":["owner","group:builders"]}}' "$BASE/act/rooms/lobby"
```

- Dimensions: `read`, `write`, `delete`, `publish` (below), and optionally `list` and `create`. Default = owner only for `read`, `write` and
  `delete`; an object `anonymous` owns is public-read. On a seeded object under auth, `owner` in `write`/`delete` matches no anonymous caller. A write **replaces the whole rule**, unlike `PUT :verb/policy`,
  which keeps the actions you leave out. Name every list you still want, with
  `owner` in it if the owner should keep the right.
- `list` (feature `object-list-policy`) = who finds the object in listings; left out, whoever
  may read it. It is exact, so name `owner`. On `list` only: path in `GET /act`, `403` from
  `GET`. On `read` only: opens by path, absent from listings, `query` and subtree streams.
  A folder hands it down with `"inherit": ["list"]` or `["read","list"]`.
- `"inherit": ["read"]` (feature `object-read-inheritance`): readers of this object also
  read objects below it that have no `$policy`. The nearest object above with a
  `$policy` decides. `"inherit": true` needs `RESTACT_POLICY_INHERITANCE`, else `400`.
- `create` (feature `object-create-policy`) = who creates below, only beside `"inherit": true`
  (`400` otherwise). Without it `write` decides; with it `create` decides creation alone and is exact,
  the folder's owner included. No `inherited`, `readers:` or `creator`. It gives no right over an
  existing object. Members post and edit their own:
  `{"inherit":true,"read":["role:member"],"create":["role:member"],"write":["owner","role:moderator","creator"],"delete":["owner","role:moderator","creator"]}`.
- Set only by the object's owner (the anchor's owner when governed; a nested anchor's policy is managed by the anchor above it), who needs no `write` grant; read back, by the same principal only, with
  `GET /act/<obj>?meta=policy` (add `&raw=1` for only what's explicitly set).
- On an object somebody else owns (below an anchor), name all three lists: one left
  out is `400`. `owner` there is the object's owner, not the anchor's.
- `$owner` is separate and **fixed**: it can only restate the current owner
  (a no-op); any other value or caller is `403`. Lend access with `$policy`. An operator can recover ownership via `POST /admin/reown` (`RESTACT_ADMIN_REOWN`).
- `publish` (feature `event-publish-policy`): who publishes to the object's topic, 1 to 64 entries, any one
  admits. Entries are `public`, `owner`, `sub:`, `role:`, `group:`, `scope:`, `claim:`, `prop:` (the principal the
  frame runs as); `code:owner`, `code:sub:<id>` (that subject owns the running verb and wrote its code with a full
  credential, whoever runs it); or `{"code":"owner"|"sub:<id>"}` with `verb` (one route), `principal` or both.
  Without a list: `["owner","code:owner"]`, or the operator's `RESTACT_EVENT_PUBLISH_DEFAULT`. A path with nothing
  stored and no anchor has no owner. `code:` is `400` in every other list.
  Example: `{"$policy":{"read":["public"],"publish":["code:owner"]}}`.

## A member list (`prop:<name>` over a list)

```sh
curl -gsS -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"$policy":{"inherit":true,"read":["owner","prop:members"],"write":["owner"]},"members":["ana","ben"]}' "$BASE/act/teams/red"
```

- An entry is a real subject, compared exactly. `group:team` in the list is a
  person spelled that way, not a group, and `anonymous` admits no one.
- With `"inherit": true` the list covers everything below that has no `$policy`
  of its own. Removing a name counts at the next request.
- **Whoever may write the list decides who gets in.** If `write` admits more
  people than should manage members, declare the property in a verb's `props`
  with a narrower rule: `"acl": {"write": ["owner", "prop:keeper"]}`.
- A verb cannot change the list (`403` `forbidden`), the owner's own verbs
  included. Use `PUT` with `If-Match`; after a `412`, read again and retry.
- Changing a list that `read` names ends the replay of earlier events.

## Per-property ACLs (feature `data-properties`)

Declared through a verb's `props` profile; each property may carry `acl`
(read/write matcher lists), `scope` (`instance` default vs `shared`), and
`final` (write-once). Undeclared properties follow the object's effective policy. A declared ACL can narrow access further.

## runs-as — whose authority does a verb use?

- By default a verb acts as its caller. A composed verb inherits the current
  principal unless it switches to its owner. `caller.subject()` is pairwise by
  default, and `caller.claim()` returns only operator-listed claims in this mode.
- `?runs_as=owner` at deploy (feature `runs-as-owner`): setuid-style — the verb
  executes with its OWNER's subject-only authority (no roles/scopes), while
  billing stays with the caller. The execute policy is still checked against
  the real caller first.
