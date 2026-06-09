# ADR-0039 — Lifecycle hooks and event subscriptions (implementing ADR-0014)

- Status: accepted
- Date: 2026-06-05
- Note: renumbered from ADR-0030 (which on `main` is "object-binding modes") when
  this branch merged. **Reconciled with `main`'s ADR-0035** (lifecycle hooks on
  CRUD): this ADR's superior *mechanics* win and become canonical — hooks run under
  **registrant authority** (the hook verb's owner, not the triggering caller),
  recursion is **depth-capped** (`MAX_HOOK_DEPTH`), and every write **auto-publishes**
  to the event bus — superseding ADR-0035's caller-authority, data-plane-only firing.
  **Scope correction:** only the GENERAL data-plane lifecycle hooks
  `onCreate`/`onChange`/`onDelete` live in the host (they fire on ANY object write —
  data plane or the `object` capability). The MOO-specific `onEnter`/`onLeave`/`onLook`
  described in the original draft below are **NOT host concepts** — the host stays
  general for REST/ACT; domain-specific reactions are built at the verb layer with
  ordinary verbs + the gated `event.publish` capability (see the separate MOO demo,
  where movement publishes room presence itself).

## Context

[ADR-0014](0014-events-triggers-scheduling.md) fixed the *model* for server-initiated invocation —
events on topics, lifecycle hooks as reserved `on…` verbs, registrant authority — but explicitly
deferred the wire format and implementation to "Phase 4". It remained reserved, with zero code; the
`events` feature token was a placeholder.

The gap became load-bearing while building a world-building application on REST/ACT (a multiplayer
MOO, now maintained as a separate demo repo). The single most
characteristic MOO behavior — *"when you enter my room / look at my object, **my** code runs"* — is
exactly an event/trigger, and is the founding motivating example of the whole project ("code runs when
others interact with your profile"). With no host support, the demo had to **fake** it: every action
verb hand-rolls a `compose('events:post', …)` to a fixed `events` object that accumulates per-room
`log:<room>` ring buffers, and the browser **short-polls** `GET /v1/events:feed`. That is a workaround
for two missing primitives — a way for the host to *fire a reaction* on object activity, and a way to
*push* the result to clients — not an idiomatic use of the protocol.

This ADR specifies and implements the minimal faithful subset of ADR-0014 that the MOO (and the
deferred flagship `profile-interaction` example) needs: **lifecycle hooks** and **event
subscriptions** (SSE). Subscriptions-as-registered-resources and schedules remain deferred — the
`on…`-verb convention and SSE-on-the-topic-path together cover the live-world case without a
registration subsystem.

## Decision

Two OPTIONAL, independently-advertised features, added additively (the frozen WIT world `world.wit`
is byte-unchanged; a new gated capability lives in a new `wit/event.wit`, exactly as ADR-0023 added
`object.wit`):

### 1. Lifecycle hooks (`lifecycle-hooks`)

A **hook** is an ordinary verb whose name is a reserved `on…` token. The host fires the affected
object's hook verb, if one is defined, **resolved up the inheritance/path chain** ([ADR-0005]) by the
*same* registry resolution used for any verb — so a `class`-level default (`moo:onEnter`) serves every
`moo/{id}` just as `moo/{id}:look` does. There is **no registration table**: resolution is convention
over the live registry (a notable minimality result — the `Store` trait is untouched).

The reserved hook set and their triggers:

| Hook | Fires when | Topic / target object |
|------|-----------|------------------------|
| `onCreate` | a bare-object `PUT /v1/<obj>` creates an object that had no prior data | the new object |
| `onChange` | a `PUT /v1/<obj>` modifies an existing object | the changed object |
| `onDelete` | an object is deleted | the deleted object |
| `onEnter` | a `PUT` sets a `location` property — fired on the **new** location value | the entered container |
| `onLeave` | a `PUT` changes a `location` property — fired on the **old** location value | the departed container |
| `onLook` | a `GET /v1/<obj>:look` (or other read **function**) completes on the object | the looked-at object |

**Authority and cost — registrant authority (the crux).** A request runs *as the caller*
([ADR-0008]). A hook has no request caller of its own; per [ADR-0014] it runs with the **attenuated
authority of the principal who registered it** — for a convention hook, the hook verb's **owner**,
captured at deploy time — and its cost is charged to that owner's tenant. This is what makes the
feature safe *and* useful: the visitor who triggers your `onLook` cannot make it do anything **you**
couldn't, and the hook acts strictly as **you**, so it may write your own object's data (its
`object.set` passes the `owner` write-ACL) and `identity.subject()` returns you, not the visitor. The
visitor's authority never leaks in; the hook never escalates beyond the owner's. This *generalizes*
runs-as-caller to runs-as-**initiator**, where the initiator is the caller for a client request and
the registrant for a hook.

**Firing semantics — synchronous, fire-and-observe.** Hooks fire **synchronously inside the
triggering request, after the primary effect has persisted**, before the HTTP response returns. This
is required for presence to work push-style: by the time the mover's `PUT` returns, the room's
`onEnter` has already published the arrival, so subscribers have it with no polling race. But a hook
is **isolated from the trigger**: the primary write already succeeded, so a hook trap / quota
exhaustion / authorization failure is logged and swallowed — the triggering caller still gets their
`2xx`. Each firing is a distinct atomic invocation ([ADR-0013]) under the usual fuel/epoch/memory
limits and composition bounds ([reuses `run_tree`]).

**Loop bound.** A hook may trigger further activity (an `onEnter` that writes data → `onChange` → …).
Per-firing composition bounds (`MAX_DEPTH`/`MAX_FANOUT`/cycle detection) reset each firing and do not
catch hook→PUT→hook chains, so a **cross-firing depth counter** caps the chain at `MAX_HOOK_DEPTH`
(4); beyond it, further hooks are not fired (logged, not errored). This bounds `onChange` storms
without a full causal-graph tracker.

### 2. Event subscriptions (`event-subscriptions`)

A new gated capability interface **`event`** (one function, `publish(topic, name, data)`) lets a verb
emit a named event on a topic, where a topic is an object path ([ADR-0014]). The host appends it to a
bounded in-memory per-topic ring buffer and fans it out to live subscribers. Publishing is gated like
`compose`/`object` (a new `CapSet` bit, granted by default to source-language verbs, attenuable), and
subject to the publisher's quota.

**Client push is SSE on the topic path.** A `GET /v1/<topic>` carrying `Accept: text/event-stream`
returns a `text/event-stream` of that topic's events instead of the JSON representation — content
negotiation on the existing data-plane path, exactly as [ADR-0014] describes. Subscribing requires
**read access to the topic object** (reusing the data-plane read-ACL), so you cannot tail a room you
cannot see. The stream replays the recent ring buffer (honoring `Last-Event-ID`) then live-tails, with
periodic keep-alives; it is exempt from the outer request timeout. Events are ephemeral (in-memory,
lost on restart) — acceptable for push notifications, and no `Store` change.

The pre-existing `events:feed` poll path keeps working: SSE is purely additive, so non-SSE clients are
unaffected.

## Rationale

- **Reuse over new subsystem.** Hooks are verbs; resolution is the existing ancestry walk; firing is
  `run_tree` with a swapped root principal; the only genuinely new primitive is `event.publish` — the
  exact minimum ADR-0014 reserved. No `Store` trait change, no registration resource, `world.wit`
  byte-unchanged.
- **Faithful to the threat model.** Autonomous execution is a denial-of-wallet vector; it is bounded
  by the registrant's quota, per-firing limits, `MAX_HOOK_DEPTH`, and (for publish) per-topic ring
  bounds — the mitigations ADR-0014's Security Considerations called for.
- **Removes the demo's hand-roll.** Presence becomes a room `onEnter`/`onLeave` hook + an SSE
  subscription instead of per-verb manual compose + client polling, and the founding
  "your code runs when I visit" example (`onLook` on a player's own object) becomes real.

## Consequences

- **Deferred (still):** subscriptions/schedules as *registered resources*, durable event logs, and a
  richer hook set. The `on…`-verb convention + SSE cover the live-world case; the registration subsystem
  is a later ADR (tracked in `DEFERRED.md`).
- **Generalized authority rule.** [ADR-0008]'s runs-as-caller is now runs-as-**initiator**; the draft's
  authorization section and `concepts.md` note the hook case (registrant authority, cost to
  registrant).
- **Advertised in discovery** (`lifecycle-hooks`, `event-subscriptions`), enumerated in `featureToken`
  (`openapi/x-restact-extension.schema.json`), suppressible via `RESTACT_DISABLE_HOOKS` /
  `RESTACT_DISABLE_EVENTS` so a host can prove the optional-feature contract (tokens absent →
  conformance skips the gated checks), gated in the conformance suite (`OPT/HOOK-*`, `OPT/EVENT-SSE`),
  and exercised by the demo smoke/e2e suites.
- The reserved `events` umbrella token is superseded by the two granular tokens; it is left in the enum
  for compatibility but no longer advertised.
