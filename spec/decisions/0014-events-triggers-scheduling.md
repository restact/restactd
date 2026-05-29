# ADR-0014 — Events, triggers, and scheduling (server-initiated invocation)

- Status: accepted
- Date: 2026-05-29

## Context

The model so far is purely client-initiated request→invoke. But a live world needs real-time push,
autonomous activity (NPCs, heartbeat, decay), and lifecycle reactions; the founding example ("code
runs when others interact with your profile") is itself an event/trigger; and most business apps
want webhooks, notifications, and scheduled jobs. None of this existed.

## Decision

Add **server-initiated invocation** as an OPTIONAL, layered capability, expressed entirely in
existing terms. The only genuinely new primitive is *publishing an event*; everything that handles
one is an ordinary verb.

- **Event** = a named payload on a **topic**, and a topic is an **object path** (events about
  `/rooms/tavern` are published on that path). A verb publishes via a host capability ([ADR-0009]).
- **Lifecycle hooks** = reserved verb names beginning with `on` (`onCreate`, `onDelete`, `onChange`,
  `onEnter`, …). The host invokes the affected object's hook verb if defined, resolved up the
  inheritance chain ([ADR-0005]) — exactly as accessor verbs ([ADR-0012]) mediate data access.
- **Subscriptions** and **schedules** = ordinary registered resources binding a topic (or a
  time/recurrence) to a target verb; a supporting host invokes the target when it fires.
- **Authority (re: #8 delegation).** A server-initiated invocation has no request caller; it runs
  with the **attenuated authority of the principal who registered** the trigger/schedule, captured
  at registration time; cost is charged to that principal. This generalizes runs-as-caller
  ([ADR-0008]) to autonomous execution.
- **Each firing** is a distinct atomic invocation ([ADR-0013]) under the usual limits and
  composition rules.
- **Client push** is a transport concern left to the host; servers SHOULD support Server-Sent
  Events on the topic path (`Accept: text/event-stream`). Eventing support is advertised in
  discovery.

## Rationale

- Reuses verbs (handlers), capabilities (publish), reserved-name conventions (hooks, like
  accessors), resources+CRUD (registrations), runs-as-caller (registrant authority), transactions,
  and limits — adding one primitive (publish) rather than a subsystem.
- Makes the world case (heartbeat, lifecycle, interaction triggers) and business cases (webhooks,
  notifications, cron) expressible without growing the mandatory core.

## Consequences

- An OPTIONAL "Events, Triggers, and Scheduling" section in the draft + a note in `concepts.md`.
- Security: autonomous execution is a denial-of-wallet / amplification vector — bounded by the
  registrant's quota, per-invocation limits, and event/schedule rate limits (noted in Security
  Considerations).
- The publish/subscribe capability interface and the registration resource shapes are specified
  later (Phase 4); this ADR fixes the model and reserves the mechanism.
