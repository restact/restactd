# Schedules and subscriptions

Use a schedule to run an action at a fixed interval, or a subscription to
run it when an object publishes an event. You can create, list and delete
both over HTTP. The examples use the same counter for both triggers.

## Prerequisites

- A running restactd with the JavaScript tier (see [Install](../start/install.md)). The examples use `http://localhost:8080` with no authentication configured.
- `curl`.

## 1. Deploy the action to run

The target of a schedule or subscription must be an action. This one counts how many times it has run, on the object `heartbeat`. Save it as `tick.js`:

```js
function invoke(input) {
  const n = Number(obj.get("count") ?? "0") + 1;
  obj.set("count", String(n));
  return String(n);
}
```

```sh
curl -gs -o /dev/null -w '%{http_code}\n' -X POST \
  -H 'Content-Type: text/javascript' --data-binary @tick.js \
  'http://localhost:8080/act/modules?verb=heartbeat:tick&kind=action&lang=text/javascript'
```

```text
201
```

## 2. Register a schedule

```sh
curl -i -X POST -H 'Content-Type: application/json' \
  -d '{"target":"heartbeat:tick","intervalSeconds":10}' \
  http://localhost:8080/act/schedules
```

```http
HTTP/1.1 201 Created
location: /act/schedules/sch-0-AdKFRNknAN1IU5xghK6QBA

{"createdAt":1792341560,"id":"sch-0-AdKFRNknAN1IU5xghK6QBA","intervalSeconds":10,"kind":"schedule","nextFireAt":1792341570,"owner":"anonymous","target":"heartbeat:tick"}
```

Save the schedule ID from the response. Wait about 30 seconds, then read
the counter. The exact count depends on how many intervals have elapsed.

```sh
curl http://localhost:8080/act/heartbeat
```

```json
{"count":"3"}
```

`lastFiredAt` appears on the schedule record after its first run and advances each time it runs. List schedules with `GET /act/schedules` and remove one with `DELETE /act/schedules/<id>`, which answers `204`. Once that answers `204` (or an operator reset returns), the schedule never fires again and a restart does not bring it back; a run already under way may finish.

A body with a member the host does not know is refused `400`.

A schedule record also says how its last run went and when the next is due:

```json
{"id":"sch-0-AdKFRNknAN1IU5xghK6QBA","kind":"schedule","intervalSeconds":10,"lastFiredAt":1792341663,"nextFireAt":1792341673,"lastOutcome":"error","lastError":{"code":"trap","at":1792341663},"consecutiveFailures":3,"owner":"anonymous","target":"heartbeat:tick"}
```

`lastOutcome` is `ok`, `error` or `skipped`. `consecutiveFailures` counts failed runs in a row and an `ok` resets it. `lastError.code` is a standard error code such as `trap` or `timeout`; a script that does not catch an error gives `script-error`, if the action fails with a code of its own you see `application-error`, if the host failed you see `internal`, and the message is never kept. `lastError` stays after a later `ok`; only `lastOutcome` and `consecutiveFailures` change. `skipped` means the host did not run the action, because you were over quota (`quota`), the delegation behind the registration ended (`delegation-bound`), or the target's code, or the code of a verb it composes, was written under a delegation (`delegation-bound`; the paragraph on lent authority below says how to find that verb); it leaves the failure count alone. Subscriptions carry the same members, without `nextFireAt`. You cannot set any of them.

Registration is validated up front:

| Request | Answer |
|---|---|
| `intervalSeconds` below the floor (10 seconds by default) | `400`, `intervalSeconds=1 is below the server floor 10` |
| a `target` that is not a deployed verb | `400`, `target 'nope:x' does not resolve to a deployed verb` |
| a `target` that is a function | `400`; only actions can be scheduled |
| any create while the host is busy with reads | `503` with `Retry-After: 1`; nothing was registered, so retry it |
| any create whose store write fails | `503` with no `Retry-After`; the outcome is unknown, so list your registrations before repeating it (with PostgreSQL, wait a minute first: the list can lag by `RESTACT_PG_RESYNC_INTERVAL_SECS`) |

## 3. Register a subscription

If the schedule is still running, delete it using the ID from step 2 so
only the subscription increments the counter. Read the counter once more
for a starting value.

A subscription connects a topic (an object path) to an action. Create the
widget first, then subscribe to changes on its path.

```sh
curl -X PUT -H 'Content-Type: application/json' -d '{"color":"red"}' http://localhost:8080/act/widget/7

curl -X POST -H 'Content-Type: application/json' \
  -d '{"topic":"widget/7","target":"heartbeat:tick"}' \
  http://localhost:8080/act/subscriptions
```

```json
{"createdAt":1792341641,"id":"sub-1-W-KbLeSraeTVuCvFrcuXLQ","kind":"subscription","owner":"anonymous","target":"heartbeat:tick","topic":"widget/7"}
```

Change the widget and read the counter again:

```sh
curl -X PUT -H 'Content-Type: application/json' -d '{"color":"teal"}' http://localhost:8080/act/widget/7
curl http://localhost:8080/act/heartbeat
```

Once the action runs, the count goes up by one. If you still see the old
value, read the counter again. The topic must exist and be readable by the
person registering. A missing or unreadable topic returns `404` in either case.

If the host is busy with reads, registration can return `503` with
`Retry-After: 1`. Nothing was registered, so retry after the delay. A `503`
without `Retry-After` leaves the outcome unknown. List your subscriptions
before retrying, after the same wait with PostgreSQL.

## What the action receives

The action's input is a JSON document describing why it ran. A schedule sends:

```json
{"dueAt":1792341663,"event":"schedule","firedAt":1792341663,"schedule":"sch-0-AdKFRNknAN1IU5xghK6QBA","target":"heartbeat:tick"}
```

`firedAt` is when the host took the firing and `dueAt` is when it was due, never later than `firedAt`; a late firing shows both. A subscription sends the event that fired it. `data` is the event body as a JSON string. The host adds a `$publisher` member to events it publishes itself, such as this lifecycle event:

```json
{"data":"{\"$publisher\":{\"kind\":\"host\"},\"event\":\"onChange\",\"object\":\"widget/7\",\"subject\":null}","event":"onChange","seq":17,"subscription":"sub-1-W-KbLeSraeTVuCvFrcuXLQ","topic":"widget/7"}
```

## What just happened

The host keeps a timer for each schedule and runs its target through the normal invoke path, including limits and quotas. A subscription is delivered from the same stream that feeds server-sent events: every data-plane write, binary ones included, publishes an event on the object's path, and the host runs the subscriptions registered for that topic, except one that fired less than a minimum gap ago (one second by default).

An event that arrives inside a subscription's minimum gap is dropped. It is not queued and not delivered later, and no outcome records it. With several nodes on one PostgreSQL database each node keeps its own gap, so another node can still deliver it. So have the target read the current state of the object, and never count events. Two quick writes can run the target once, for the first of them. If nothing is published on the topic after the gap, the target may never see the second write. Where a copy or a total must end up right, add a schedule that compares it with the source.

Up to four owners' firings run at once (fewer when `RESTACT_MAX_WASM_INFLIGHT` is below 8: half its permits, at least one), and one at a time per owner, in order (so one subscription sees its events in order). All of one owner's schedules and subscriptions share that one lane, so a slow target delays that owner's later firings; other owners wait only while four slow targets hold every slot. On a host with no authentication every registration belongs to `anonymous`, so they all share one lane and run one at a time. A schedule whose target is still running is not fired again; it fires once when the target finishes, never in a burst. Each owner can have 64 firings waiting, and the host 1024; past that a firing is skipped and logged, a skipped schedule stays due, and a skipped event is not delivered on this host.

Both kinds of firing run as the person who registered them. They carry that person's subject and nothing else, so a target must be executable by the registrant's subject alone. Registering a target the registrant cannot execute is refused with `403`, because the registration would never fire.

A firing lends the registrant's authority to the target and to everything it composes, so each of those verbs that does not run as its owner runs only when its own owner wrote its current code with their own credential. The registration records the owner of the target's definition when you create it, and a firing runs only a target that belongs to you or to that owner. If another principal defines a more specific verb at the target's route afterwards, the firing records `error` with `lastError.code` `unavailable` and runs nothing; delete the registration and create it again once you have checked what the route now reaches. If a write-share holder replaced the target's code, a firing records `error` with `lastError.code` `unavailable` and does not run it, until the target's owner saves the code again. Code written by the owner's delegated token is `skipped` with `delegation-bound`, and so is a target that runs as its owner whose delegation has ended, whether or not the registration recorded the grant.

To find the verb, look at the target and what it composes. `ownedByCaller` `false` in discovery on a verb you own is one sign that you did not write all of it (discovery has no owner filter, and it shows `false` on other principals' verbs too), and `GET <route>/history` shows `deployedBy` and `deployedVia` for each save. Neither is complete: a verb reowned to its writer and an agent that saves unchanged bytes again show neither. So when in doubt, save again, with your own credential, each verb you own that the firing reaches, and the next firing runs them. Saving a verb records the owner of the verb each of its exact routes reaches now, so check who owns each one first: a verb another principal put at a more specific route is a shadow, and saving would lend it your authority. A refusal for a verb that belongs to another principal is different: first find who owns the verb the route reaches. If another principal deployed it at a more specific route (a shadow), creating the registration again would record that principal as the target's owner and lend them your authority, so the fix is the route (a different target, or the shadow removed), not a new registration; delete the registration and create it again only once you have checked that the route reaches a verb you chose. See [Lent authority](../http-api.md#lent-authority).

## Who can publish to a topic

A topic is an object path, and the object's owner decides who publishes to it through the `publish` list of its
`$policy` ([the rules](../http-api.md#who-may-publish-to-a-topic)). This chat room lets members speak only through the
application's own verb. It needs authentication ([Add authentication](authentication.md)), with a token in `$OPS` for
the subject `ops`, which owns the application, and one in `$BOB` for a member. Delete the registrations made earlier in this
guide before you turn authentication on.

1. `ops` creates the room. `code:owner` admits verbs that `ops` wrote, whoever runs them.

   ```sh
   curl -X PUT -H "Authorization: Bearer $OPS" -H 'Content-Type: application/json' -d '{}' \
     http://localhost:8080/act/rooms
   curl -X PUT -H "Authorization: Bearer $OPS" -H 'Content-Type: application/json' \
     -d '{"title":"Lobby","$policy":{"read":["public"],"publish":["code:owner"]}}' \
     http://localhost:8080/act/rooms/lobby
   ```

2. `ops` deploys the verb members speak through. Save it as `say.js`. It publishes to its own room only, under an
   event name it chooses, and checks the text first.

   ```js
   function invoke(input) {
     const text = input.trim();
     if (text.length === 0 || text.length > 500) throw new Error("a message has 1 to 500 characters");
     publish(obj.path(), "said", JSON.stringify({ from: caller.subject(), text }));
     return "sent";
   }
   ```

   ```sh
   curl -gX POST -H "Authorization: Bearer $OPS" -H 'Content-Type: text/javascript' --data-binary @say.js \
     'http://localhost:8080/act/modules?verb=rooms/{id}:say&kind=action&lang=text/javascript&event=allow&exec=public'
   ```

3. Bob speaks. The call answers `200`, and subscribers of `rooms/lobby` receive a `said` event.

   ```sh
   curl -X POST -H "Authorization: Bearer $BOB" -d 'hello' http://localhost:8080/act/rooms/lobby:say
   ```

4. Bob tries a verb of his own that skips the check. Save it as `shout.js`:

   ```js
   function invoke(input) {
     publish("rooms/lobby", "said", JSON.stringify({ text: input }));
     return "sent";
   }
   ```

   ```sh
   curl -X PUT -H "Authorization: Bearer $BOB" -H 'Content-Type: application/json' -d '{}' \
     http://localhost:8080/act/bob/tools
   curl -gX POST -H "Authorization: Bearer $BOB" -H 'Content-Type: text/javascript' --data-binary @shout.js \
     'http://localhost:8080/act/modules?verb=bob/tools:shout&kind=action&lang=text/javascript&event=allow'
   curl -X POST -H "Authorization: Bearer $BOB" -d 'HELLO' http://localhost:8080/act/bob/tools:shout
   ```

   The last call answers `403` with `restact_code` `forbidden` and the detail "may not publish to this topic". Bob may
   read the room and subscribe to it, but the code is his, not the owner's.

> [!WARNING]
> `code:owner` admits every verb that the owner wrote. A verb that forwards a topic and a payload from its input is an
> open door for whoever may run it. Fix the topic in the code, check the payload, or name the one route in the list:
> `[{"code": "owner", "verb": "rooms/{id}:say"}]`.

## Restarts

To keep registrations across restarts, use a persistent store. The default
in-memory store loses registrations when you stop the server. With persistent
data, the host resumes each schedule from its last recorded run. If it missed
several intervals while offline, it runs the action once to catch up and then
resumes the normal interval.

A run that was due but still waited for its turn when the host exited is lost, and so is such a subscription delivery. The log says how many: see [Stop a host](../operate/docker.md#stop-a-host).

To check it, register the 10-second schedule above, stop the host for about 35 seconds, and start it again over the same data directory. The counter goes up by one after the restart, not by three.

## Who can see a registration

Once you configure authentication ([Add authentication](authentication.md)), an anonymous caller cannot register or delete anything (`401`). Schedules and subscriptions are owned by the caller who made them, and an anonymous caller owns none: its lists are empty and a `GET` of an id is `404`:

```sh
curl -H "Authorization: Bearer $BOB" http://localhost:8080/act/schedules
```

```json
{"schedules":[]}
```

Bob's listing leaves out Alice's schedules. A `GET` or `DELETE` by id on one of them answers `404` for Bob.

Delete any anonymous registrations, such as the ones made earlier in this guide, before you turn authentication on. They keep firing, and once auth is on no caller can list or delete them.

## Limits and the kill switches

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_SCHEDULE_MIN_INTERVAL_SECS` | `10` | Smallest accepted `intervalSeconds`. |
| `RESTACT_MAX_SCHEDULES` | `32` | Live schedules per tenant. A registration past it answers `429` `quota`; nodes sharing one PostgreSQL database share it. |
| `RESTACT_MAX_SUBSCRIPTIONS` | `32` | Live subscriptions per tenant. A registration past it answers `429` `quota`; nodes sharing one PostgreSQL database share it. |
| `RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL` | `4` | Creates and deletes of schedules and subscriptions one authenticated caller may have running at once. Past it, `429` `quota` with `Retry-After: 1`; retry. `0` or `off` disables. |
| `RESTACT_REGISTRATION_ALLOW` | unset | Who may create a schedule or a subscription; unset, every authenticated caller may. Any other caller gets `403` `forbidden`, `registering schedules and subscriptions is limited to the accounts the operator allows (RESTACT_REGISTRATION_ALLOW)`. Asked at the create only: an existing registration keeps firing, and its owner can list, read and delete it. Set the same value on every node. See [Configuration](../configuration.md). |
| `RESTACT_SUB_MIN_GAP_MS` | `1000` | Minimum gap between two firings of one subscription; an event inside it is dropped. This bounds a loop where a subscribed action writes the object it subscribes to. |
| `RESTACT_DISABLE_SCHEDULES` | off | `1` turns the schedule timer off. Registration answers `501` and discovery omits the `schedules` feature. |
| `RESTACT_DISABLE_EVENTS` | off | `1`/`true`/`on`/`yes` turns eventing off. Subscription registration answers `501`, existing subscriptions stop firing, and discovery omits `verb-subscriptions`. It also stops the events the host publishes on each data-plane write and the server-sent event stream. Lifecycle hooks still fire. A delete still records its `onDelete` boundary when history persists (`RESTACT_DURABLE_EVENTS` or PostgreSQL), and is refused `503` if it cannot, so the object's earlier events never replay after you turn eventing back on. |

`RESTACT_DISABLE_SCHEDULES` does not affect subscriptions, and `RESTACT_DISABLE_EVENTS` does not affect schedules. The full list is in [Configuration](../configuration.md#eventing-lifecycle--object-features).

## Next steps

- [Lifecycle hooks](lifecycle-hooks.md) run a verb on every create, change and delete without registering anything per object.
- [Add authentication](authentication.md) explains the identities that own registrations.
