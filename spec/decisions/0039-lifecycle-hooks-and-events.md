---
status: accepted
supersedes: [35]
summary: >-
  The host fires onCreate/onChange/onDelete lifecycle hooks on any object write (data plane or object capability), as the hook's owner (registrant authority), synchronously and best-effort, depth-capped by MAX_HOOK_DEPTH. A gated event.publish capability and SSE on the topic path give push. Domain reactions are built at the verb layer.
---
# ADR-0039 — Lifecycle hooks and event subscriptions (implementing ADR-0014)

See also [ADR-0196](0196-lent-authority-runs-only-owner-written-code.md): a hook's composed verbs run only code their owners wrote with full authority.
See also [ADR-0197](0197-lent-authority-reaches-only-owners-its-lender-chose.md): a hook's composed verbs also reach only the lender's own verbs and the owners its hook verb pinned for its exact edges.

See also [ADR-0143](0143-sse-replay-stops-at-deletion.md): onDelete is recorded inside the delete's critical section, before the store delete.
See also [ADR-0157](0157-binary-writes-fire-hooks-and-events.md): a binary write fires the hooks and the lifecycle event like any other write.
See also [ADR-0158](0158-sse-replay-authorization-floor.md): replay and late delivery stop at the object's last authorization change.

See also [ADR-0156](0156-deletion-floor-beyond-replay.md): onCreate and onChange are recorded inside the write's critical section, and with `RESTACT_DISABLE_EVENTS` set a delete still records its onDelete when the event history persists.

Later extensions: a hook paused by an operator reown is not fired, and resolution stops at it rather than unmasking an ancestor's hook ([ADR-0111](0111-ownership-is-fixed-admin-reown.md) D4); a stamped hook is skipped once its delegation no longer allows it, and hook code is owner-only ([ADR-0109](0109-delegated-tokens.md) D6(c)); SSE frames always carry a `data:` line ([ADR-0066](0066-sse-frame-must-always-carry-a-data-line.md)); cursorless subscribe replay is clarified by [ADR-0096](0096-sse-cursorless-subscribe-replay.md); schedules and registered subscriptions are [ADR-0045](0045-schedules-and-subscriptions.md). [ADR-0120](0120-event-and-hook-integrity.md) skips a hook whose registrant cannot read the object (D8), refuses the lifecycle names to `event.publish` (D1), and adds a host-set `$publisher` member to every event's data (D3 to D5); the hook payload itself is unchanged.

## Context

[ADR-0014](0014-events-triggers-scheduling.md) fixed the *model* for server-initiated invocation (events on topics, lifecycle hooks as reserved `on…` verbs, registrant authority) and deferred the wire format. The founding example, "when others touch your object, **your** code runs", needs two primitives: a way for the host to *fire a reaction* on object activity, and a way to *push* the result to clients. This ADR specifies the minimal faithful subset: **lifecycle hooks** and **event subscriptions** (SSE).

## Decision

Two OPTIONAL, independently-advertised features, added additively (the frozen `world.wit` is byte-unchanged; the new gated capability lives in `wit/event.wit`, as ADR-0023 added `object.wit`).

### 1. Lifecycle hooks (`lifecycle-hooks`)

A **hook** is an ordinary verb at a reserved name. The host fires the affected object's hook, if one is deployed, resolved up the inheritance/`{id}` chain by the same registry walk as any verb. There is no registration table, and the `Store` trait is untouched. Nothing happens until a hook resolves.

| Hook | Fires when |
|------|-----------|
| `onCreate` | a write creates an object that had no stored data |
| `onChange` | a write modifies an existing object (every successful write, with no value diff) |
| `onDelete` | an object is deleted (after the delete and any coupled-mode cascade, so it cannot read the gone data) |

The host defines only these three. They fire on ANY object write: a data-plane `PUT`/`DELETE` **and** an in-verb `object.set`/`set-at`. Domain-specific reactions (enter, leave, look) are built at the verb layer from ordinary verbs plus the gated `event.publish` capability. The create-vs-change decision is made under the per-object write lock, so it is atomic with the write.

- **Hooks are reserved actions.** A deploy of a hook name with `kind=function` is refused (`400 invalid-input`, "must be an action"), mirroring the accessor kind gate ([ADR-0031](0031-object-policy-inheritance-accessors.md)).
- **Discovery.** A hook verb's descriptor carries `role: "lifecycle-hook"`; the x-restact schema pins `kind: action` for that role.
- **Payload.** The host frames `{"event","object","subject"}` as the verb input. The payload is informational, not a trust signal: a hook is also an ordinary, directly-invokable action (`POST /act/<obj>:onChange`), so it MUST NOT treat `event` as proof a mutation occurred.
- **Registrant authority (the crux).** A hook has no request caller of its own. It runs as the hook verb's **owner**, captured at deploy time, charged to the owner's tenant quota, with the owner's identity and `object` capabilities. The triggering subject rides in the payload as information only. A visitor who triggers a hook cannot make it do anything the owner could not, and the writer's identity and data never reach hook code, which closes the confused-deputy exfiltration a caller-authority hook would have. This generalizes runs-as-caller ([ADR-0008](0008-execution-identity-runs-as-caller.md)) to runs-as-**initiator**.
- **Execute policy.** The firing goes through the normal `Executor::invoke` path: fuel/epoch/memory limits, the owner's quota and the hook's own execute policy all apply. The execute check runs against the synthesized registrant (subject-only), never the writer, so the policy cannot select which writers trigger the hook: it is not a trigger filter, and a role/group/scope matcher the registrant cannot satisfy stops the hook firing for everyone. New verbs are owner-only ([ADR-0108](0108-verbs-private-by-default.md)), which the registrant satisfies.
- **Synchronous and best-effort.** Hooks fire inside the triggering request after the primary effect persisted. A hook trap, quota exhaustion or authorization failure is logged to stderr and swallowed; the triggering caller still gets its `2xx`. A policy the registrant fails therefore yields silent non-firing.
- **Loop bound.** Per-firing composition bounds reset each firing and do not catch hook→write→hook chains, so a cross-firing depth counter caps the chain at `MAX_HOOK_DEPTH` (4). Beyond it, further hooks are not fired (logged, not errored).
- **Kill switch.** `RESTACT_LIFECYCLE_HOOKS=off` (or `0`/`false`) disables firing and drops the `lifecycle-hooks` token and `service.lifecycleHooks` from discovery. A deployed hook then stays a plain verb.
- **Accessor-served writes.** A write served by a deployed write-accessor (`:update`/`:create`/`:delete`) does not fire the data-plane hook; an accessor that writes through `object.set` fires the hook through the capability path.
- **Bind at a pattern.** Under a coupled binding mode ([ADR-0030](0030-object-binding-modes.md)) the cascade removes a hook bound to the exact deleted path before `onDelete` would resolve. Portable hooks bind at a `{id}`/ancestor pattern.

**Security posture.** A hook is attacker-controlled code the host auto-invokes on another principal's write. Autonomous execution is a denial-of-wallet vector, bounded by the registrant's quota (off unless `RESTACT_QUOTA_FUEL`/`RESTACT_QUOTA_CALLS` are set, which operators SHOULD set when hooks are enabled), per-firing limits and `MAX_HOOK_DEPTH`. Under `RESTACT_ISOLATION=process` a data-plane write delegates to the in-process executor, so its hook runs in the parent; a hook fired from an in-verb capability write runs inside the already-running worker, which records each hook's fuel and returns it in its response, and the parent debits it to the registrant's quota. The worker refuses a registrant's hook once that registrant's hooks in the invocation have used the allowance the parent sent, so the over-quota gate holds on both backends.

### 2. Event subscriptions (`event-subscriptions`)

A gated capability interface **`event`** (`publish(topic, name, data)`) lets a verb emit a named event on a topic, where a topic is an object path ([ADR-0014](0014-events-triggers-scheduling.md)). The host appends it to a bounded per-topic ring buffer and fans it out to live subscribers. Publishing is gated like `compose`/`object` (a `CapSet` bit, held only when the deploy sends `event=allow`, [ADR-0205](0205-event-llm-webhook-need-an-explicit-allow.md); attenuable) and charged to the publisher's quota. On which topics a verb may publish is up to the owner of each object ([ADR-0223](0223-who-may-publish-to-a-topic.md)). Independently of any hook, the host auto-publishes `{event, object, subject}` on every object write (data plane or capability) while events are enabled; a hook firing publishes nothing itself.

**Client push is SSE on the topic path.** A `GET /act/<topic>` with `Accept: text/event-stream` returns a `text/event-stream` instead of the JSON representation. Subscribing requires **read access to the topic object**, so you cannot tail an object you cannot see. The stream replays the ring buffer (honoring `Last-Event-ID`), then live-tails with periodic keep-alives, and is exempt from the outer request timeout. Events are in-memory by default; `RESTACT_DISABLE_EVENTS` turns eventing off. `RESTACT_DURABLE_EVENTS=1` persists a bounded global log so SSE replay survives a restart (on PostgreSQL the log is always durable, [ADR-0050](0050-postgres-active-active-backend.md)). `?scope=subtree` is [ADR-0083](0083-targeted-live-view-invalidation.md).

## Alternatives considered

- **Hooks as a registration resource**: rejected; convention over the live registry needs no new store surface.
- **Caller-authority hooks** (the ADR-0035 design): rejected; they let a hook author exfiltrate the writer's identity and act with the writer's authority.
- **Data-plane-only firing** (a structural recursion bound): rejected; capability writes are a write path too, so a depth counter is the bound.
- **Failing the mutation when the hook fails**: rejected; it hands a buggy or malicious hook a veto over writes.
- **Asynchronous firing**: not adopted; synchronous best-effort is simpler and gives subscribers the result before the response returns.

## Consequences

- Advertised in discovery (`lifecycle-hooks`, `event-subscriptions`), enumerated in `featureToken` (`openapi/x-restact-extension.schema.json`), suppressible so a host can prove the optional-feature contract, and gated in the conformance suite (`OPT/HOOK-*`, `OPT/EVENT-SSE`). The reserved `events` umbrella token is superseded by the two granular tokens and is not advertised.
- The draft's authorization section and `concepts.md` carry the hook case (registrant authority, cost to registrant).
- Interaction-style hooks beyond the three are out of scope.
