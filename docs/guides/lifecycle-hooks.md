# Lifecycle hooks

When an object changes, restactd can run a verb called a lifecycle hook.
In this example, three hooks record the latest creation, change and deletion
of a note. A failed hook leaves the original write in place.

## Prerequisites

- A running restactd with the JavaScript tier (see [Install](../start/install.md) and [Quickstart](../start/quickstart.md)). The examples use the default `http://localhost:8080` with no authentication configured.
- `curl`.

## 1. Write the hook

A hook is an ordinary action verb with one of three reserved names: `onCreate`, `onChange` or `onDelete`. Any other `on` plus uppercase name (`onFoo`) is also a hook name: it must be an action (a function is refused `400`), and discovery tags it `lifecycle-hook`, but the host never fires it and it gets none of the owner-authority treatment below. The host passes it a JSON event as the input. Save this as `audit.js`:

```js
function invoke(input) {
  const event = JSON.parse(input);
  obj.setAt("audit", event.event, JSON.stringify(event));
  return { ok: true };
}
```

The hook writes to a separate `audit` object, so the record survives deletion
of the note, including when `onDelete` runs. It uses the event name as the property key. Each new event of
the same kind replaces the previous entry.

## 2. Deploy it for every `notes/{id}`

Bind the hook to the `notes/{id}` pattern so it applies to every note. Deploy the same source under all three names.

```sh
for h in onCreate onChange onDelete; do
  curl -gs -o /dev/null -w "$h %{http_code}\n" -X POST \
    -H 'Content-Type: text/javascript' --data-binary @audit.js \
    "http://localhost:8080/act/modules?verb=notes/{id}:$h&kind=action&lang=text/javascript"
done
```

```text
onCreate 201
onChange 201
onDelete 201
```

A hook must be an action. Deploying one with `kind=function` is refused at deploy time:

```json
{"detail":"'onChange' is a lifecycle hook name and must be an action (got function)","restact_code":"invalid-input","status":400,…}
```

## 3. Trigger the hooks

Create a note and check the audit object. Then change and delete the note
before reading the audit object again.

```sh
curl -X PUT -H 'Content-Type: application/json' -d '{"title":"first"}'  http://localhost:8080/act/notes/1
curl http://localhost:8080/act/audit
```

```json
{"onCreate":"{\"event\":\"onCreate\",\"object\":\"notes/1\",\"subject\":null}"}
```

```sh
curl -X PUT -H 'Content-Type: application/json' -d '{"title":"second"}' http://localhost:8080/act/notes/1
curl -X DELETE http://localhost:8080/act/notes/1
curl http://localhost:8080/act/audit
```

```json
{"onChange":"{\"event\":\"onChange\",\"object\":\"notes/1\",\"subject\":null}","onCreate":"…","onDelete":"{\"event\":\"onDelete\",\"object\":\"notes/1\",\"subject\":null}"}
```

The first `PUT` creates the object, so it fires `onCreate`. The second `PUT` changes an existing object and fires `onChange`. The `DELETE` fires `onDelete`. `subject` is `null` here because the host has no authentication configured; with a token it carries the caller's subject.

## What just happened

After each data-plane write, the host looked up a verb with the reserved name on the object, walking up the ancestry and the `{id}` pattern, and invoked it synchronously. The event payload identifies the write and, when applicable, the delegation actor.

| Member | Value |
|---|---|
| `event` | `onCreate`, `onChange` or `onDelete` |
| `object` | the concrete path of the object that changed |
| `subject` | the real subject that made the write, or `null` for an anonymous write |
| `actor` | the actor on a delegated write, omitted otherwise |

A binary `PUT` fires the same hooks as a JSON `PUT`, with the same payload, and a refused write fires none. Hooks also fire when a verb changes object data with `obj.set`, `obj.setAt`, `obj.setAtIf`, `obj.updateAt`, `obj.updateAtIf` (the last two only `onChange`), `obj.remove`, `obj.removeAt` or `obj.removeAtIf` (when it removes something), when a compiled verb writes bytes with `set-bytes` or `set-bytes-at`, and when a verb removes bytes with `removeBytes` (`onChange`) or deletes an object with `obj.delete` or `obj.deleteAt` (`onDelete`, as a data-plane `DELETE` fires it), not only for HTTP requests. A hook that writes an object which has its own hooks can start a chain; the host stops a chain at depth 4.

A hook fired by a verb's write runs only within what is left of that request's wall-clock limit, even when the hook declares a longer one. If the request's time runs out, the hook stops with a timeout and the host logs it like any other failed hook; the write still stands. A writer who controls the triggering verb can therefore leave a hook little or no time, so do not rely on a hook running to completion. A hook fired by a data-plane write has its own full wall-clock limit, unless an accessor verb such as `:update` or `:set` handles that write, which makes it a verb's write.

The discovery document advertises the behaviour as `service.lifecycleHooks: true`, the `lifecycle-hooks` feature, and `"role": "lifecycle-hook"` on each hook verb.

## Whose authority a hook runs with

A hook runs with its owner’s subject and quota. It receives none of the owner’s roles, scopes, groups or token claims. The writer’s `subject` in the event is information only. This lets a hook write to a place the triggering user cannot.

To see it, start a host with authentication ([Add authentication](authentication.md)); it uses strict binding by default, so create the parents first. As Alice, create `notes` so that she may read what others add below it, and create `audit` so that only its owner may write it:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"$policy":{"read":["owner"],"inherit":["read"]}}' http://localhost:8080/act/notes
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"$policy":{"read":["public"],"write":["owner"]}}' http://localhost:8080/act/audit
```

Deploy the three hooks as Alice (add `-H "Authorization: Bearer $ALICE"` to the deploy command from step 2), then let Bob create `notes/b2`. The hook runs as Alice and writes the audit entry; the entry names Bob as the subject:

```sh
curl -X PUT -H "Authorization: Bearer $BOB" -H 'Content-Type: application/json' -d '{"title":"b"}' http://localhost:8080/act/notes/b2
```

```sh
curl http://localhost:8080/act/audit
```

```json
{"onCreate":"{\"event\":\"onCreate\",\"object\":\"notes/b2\",\"subject\":\"bob\"}"}
```

A direct write by Bob to `audit` is refused with `403`, because only Alice may write there. If Alice’s hook calls an uploaded helper that inherits her permissions, the host checks who wrote the helper’s code and whether Alice approved its owner. See [Lent authority](../concepts/identity-and-authority.md#lent-authority) for the checks and how to resolve a refusal. A failed hook leaves Bob’s write in place.

A verb the hook composes runs on the hook owner's lent authority, so it starts only when its own owner wrote its current code with their own credential and it belongs to an owner the hook's owner chose. A refusal for that reason (`503` `unavailable` or `403` `delegation-bound`) goes to the hook's compose call, never to the write. A hook that does not handle it fails, and the host log's hook-failure line records that, as [Failure behaviour](#failure-behaviour) describes. The detail says how long it lasts but not which verb it was; [Lent authority](../http-api.md#lent-authority) says how to find the verb and what to do, including the case where the verb belongs to another principal.

A hook runs the definition its authority was checked against. The host looks the hook up once and uses that one definition for its owner, pause state, delegation, read check, quota and fuel, and for the run itself. A more specific hook deployed while a firing is in flight does not run in that firing; it runs on the next write, under its own owner.

## Objects the hook's owner cannot read

A hook fires only if its owner could read the object it fired for. If the object is private to somebody else, or its `$policy` leaves the hook's owner out, the hook is skipped: it does not run, no ancestor's hook runs in its place, and nothing is charged to the owner's quota. The check uses the owner's own identity, not the writer's, and not any role, group or scope the owner's token happens to carry. For `onDelete` it uses the object's policy as it stood just before the delete. The server logs one line naming the hook's route, not the object, with `reason=not-readable`. A subscription skips an event published before its topic's last deletion with `reason=pre-delete`, whatever the owner can read.

The deploy tells you. On a server with authentication, a hook whose owner could not read somebody else's object at its pattern with no `$policy` answers `201` with an entry in [`warnings`](../http-api.md#deploy-a-verb). Name the owner in the object's `$policy.read`, or store `"inherit": ["read"]` on a folder above that the owner may read.

## Failure behaviour

Hooks are best-effort. If a hook throws, restactd logs the failure and keeps the write that triggered it. Deploy a hook that always fails and write an object it covers:

```sh
echo 'function invoke(i){ throw new Error("boom"); }' > boom.js
curl -gs -X POST -H 'Content-Type: text/javascript' --data-binary @boom.js \
  'http://localhost:8080/act/modules?verb=flaky/{id}:onCreate&kind=action&lang=text/javascript' -o /dev/null
curl -i -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' http://localhost:8080/act/flaky/1
```

The `PUT` still answers `201 Created` and `GET /act/flaky/1` returns `{"k":"v"}`. The host log has the reason:

```text
[hook flaky/1:onCreate] not fired: script-error: Error: boom …
```

Do not use a hook to enforce a rule that must reject a write. A hook cannot veto the write that triggered it.

## Turn hooks off

Set `RESTACT_LIFECYCLE_HOOKS=off` (also `0` or `false`) when you start restactd:

```sh
RESTACT_LIFECYCLE_HOOKS=off cargo run -p restactd
```

Deployed hooks stay deployed but no write fires them. Discovery reports `service.lifecycleHooks: false` and omits the `lifecycle-hooks` feature. You can still call a hook directly, as with any action: `POST /act/notes/1:onCreate`.

## Next steps

- [Schedules and subscriptions](schedules.md) run a verb on a timer or when an object publishes an event.
- [Store and query object data](object-data.md) covers the `object` capability a hook uses.
- [Configuration](../configuration.md#eventing-lifecycle--object-features) lists the eventing variables.
