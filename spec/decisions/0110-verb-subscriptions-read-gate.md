---
status: accepted
amends: [45]
summary: >-
  A verb subscription requires read on its topic at registration (404 if absent or unreadable, 403 if only the
  attenuated registrant cannot read) and is re-checked at every delivery against the registrant's subject-only
  authority; a refused delivery is skipped, logged and final. Advertised as `verb-subscriptions-read-gate`, required with `verb-subscriptions`.
---
# ADR-0110 — Verb subscriptions are read-gated, at registration and at every delivery

Amended by [ADR-0156](0156-deletion-floor-beyond-replay.md): D3 gains a third skip reason (`pre-delete`; ADR-0156 D7) for an event below its topic's deletion floor; on PostgreSQL the claim also decides such an event without delivery.

Amended by [ADR-0158](0158-sse-replay-authorization-floor.md), awaiting a maintainer's ruling: a delivery decided after an authorization change that followed the event's publish is skipped as `not-readable`.
Amended by [ADR-0159](0159-ondelete-carries-its-pre-delete-read-set.md): `onDelete` deliveries are gated on PostgreSQL too, and an exact-topic `onDelete` takes the same gate (residuals 1 and 3).

Feature token `verb-subscriptions-read-gate`: advertised exactly when `verb-subscriptions` is, and the draft
requires every server that advertises `verb-subscriptions` to advertise it (D6). No env flag: the gate cannot
be turned off; `RESTACT_DISABLE_EVENTS` withdraws both tokens together. `RegistrationRecord` gains no field, so
no migration. Amends ADR-0045 (registration validation and delivery) and replaces the draft §Events "future
profile" deferral of the subscription section.

## Context

### The defect, confirmed by execution

Reproduced on a host with auth on, `RESTACT_POLICY_INHERITANCE=1` and
strict object binding:

1. Alice owns `alice/secret`. Bob has no read on it: his `GET /v1/alice/secret` and his SSE subscribe
   to that topic both return `404`, the existence-hiding refusal.
2. Bob sends `POST /v1/subscriptions {"topic":"alice/secret","target":"bob/x:react"}` and gets back
   **`201`**.
3. Bob's target action now fires on Alice's writes. It receives the host-built payload `{event, topic,
   data, seq, subscription}`. For a lifecycle auto-publish, `data` is `{"event":"onChange","object":
   "alice/secret","subject":"alice"}`, which tells Bob the object exists, when it changes and who
   changed it. For an event Alice's own verb publishes on the topic, `data` is whatever Alice's verb
   wrote, which is content.

So any principal that can register a subscription can watch objects it cannot read. The SSE read
gate exists to prevent exactly this.

### Why the standard allowed it

- The SSE gate is normative (Events draft §Delivering events to clients): "read-gated by the same
  authorization as reading the object … a client that could not `GET` the object's representation
  MUST NOT receive its events". A subtree delivery is gated per delivered object, and the gate for a
  deletion uses the authorization the object had before it was removed (ADR-0083).
- Verb subscriptions had no equivalent rule. The draft's last paragraph on events said: "The wire
  representations of **subscription and schedule** resources … remain reserved for a future
  profile". Nothing normative covered who may subscribe to what.
- ADR-0045's registration validation checks two things: the **target** (that it is an action, and
  that the registrant may execute it) and that the topic is an *addressable path*. It never checks
  whether the registrant may *read* the topic. `deliver_event` (`host/src/registrations.rs`) matches
  topic and event name, applies the min-gap rate limit, claims the delivery across nodes and then
  fires. No read check runs anywhere on that path.

### What the host already has (reused here, not reinvented)

- `Executor::object_directly_readable(path, principal)` asks whether a `GET /v1/<path>` by this
  principal would return `200` rather than `404`, meaning the object exists and its effective object
  read policy admits the principal. The effective policy is the object's own `$policy`, else the
  nearest marked anchor's, else the default. This function is already the per-delivery gate for
  subtree SSE (`sse.rs` `sse_subscribe`) and the disclosure filter for `Restact-Read-Set`
  (ADR-0083).
- `Executor::object_readable_from_snapshot(path, attrs, principal)` makes the same decision against
  the pre-delete snapshot that `object_delete` threads onto the published `onDelete` event
  (`Event::delete_pre_attrs`, held in memory only and never serialized).
- `registrant_principal(owner)` builds the principal a firing runs as: the owning subject only, with
  no roles, groups, scopes or claims. This is the attenuation that draft §Execution identity requires.

## Decision

### D1 — Whose principal: the registrant, attenuated; never the target's run-as

Both gates are evaluated against the **registrant**: the attenuated, subject-only principal from
`registrant_principal(rec.owner)`. The same principal is what each firing runs as and is billed to.
There is one exception, stage 1 of the registration gate (D2). It checks the **requesting
principal**, because its only job is to decide whether the response may disclose existence.

**Premise: which principal becomes the registrant.** The registrant is whichever principal reaches
the gate after `create_registration`'s existing credential checks: the authenticated caller
(`principal.label()`), after `deny_unscoped` has refused ADR-0092 sub-tokens. For a delegated token
(ADR-0109) the registrant is the user the token acts for (the subject), and the gate applies to that
subject unchanged.

The gate **never** looks at the target verb's execution identity. Here is why:

- **The registrant decides where the topic's events go.** A delivery passes the topic's events to
  code the registrant picked. The question the gate asks is whether the principal choosing that
  destination may know these events. The draft's precedent for a switched principal says the same
  thing: the read-set disclosure filter is "evaluated against the requester, not against a switched
  execution principal".
- **Gating on the run-as would open a confused deputy.** Say Bob cannot read `alice/secret`, but
  Carol can, and Carol has deployed `carol/relay:fwd` with `runs_as=owner` and `execute: [public]`.
  If the gate checked the run-as (Carol), Bob could subscribe Alice's topic to Carol's relay. Alice's
  events would then flow into code that runs as Carol and writes wherever Carol can write, including
  places Bob can read.
- **Requiring both the registrant and the run-as adds no confidentiality.** Suppose the registrant
  can read the topic and the run-as cannot. The registrant could already read the event and invoke
  the same target with it as input, because the target's execute policy was checked against the
  registrant at registration and is checked again at every firing. A subscription automates
  something the registrant was already allowed to do. Checking both would only refuse legitimate
  bindings.
- **The run-as is not fixed when the subscription is registered.** A redeploy can turn
  `runs_as=owner` on or off (ADR-0044, ADR-0089), and a non-owner replacement keeps the owner (ADR-0060 D2). A target bound to a wildcard
  such as `rooms/{id}:react` can be shadowed later by a more specific literal definition with a
  different owner (draft §Verb Resolution). A gate anchored to an identity that changes after
  registration would make registration-time checks meaningless.

Cost: a registrant who can read a topic only through a `role:`/`group:`/`scope:`/`claim:` matcher
cannot subscribe to it, because the attenuated registrant carries only the subject (D2 stage 2).
ADR-0045 already accepted this trade for the target's execute policy, and it is the price of
deliveries running with no live credential. The alternative is to capture the token's roles and
groups at registration, which this ADR rejects (alternative I). This is an accepted limit; capturing
those grants at registration is restact#218.

### D2 — Registration: the topic must exist and be readable; `404` hides existence, `403` names attenuation

In `create_registration`, the subscription branch runs the gate after the topic has parsed as an
addressable path and before the per-tenant cap. Concretely, after the existing `400` for a
non-addressable topic and before the `429` cap check. The checks run in two stages:

1. **Existence stage, against the requesting principal.** If
   `object_directly_readable(topic, requester)` is false (the object is absent, or its effective
   read policy denies the requester), refuse with **`404` `not-found`**. The detail is
   `no readable topic at '<topic>'`, the same text the SSE subscribe refusal uses. The response is
   identical for an absent topic and an unreadable one, so it creates no new existence oracle. It is
   the answer the requester's own `GET` and SSE subscribe would already give.
2. **Attenuation stage, against the registrant.** If the requester can read the topic but
   `object_directly_readable(topic, registrant_principal(owner))` is false, refuse with **`403`
   `forbidden`**. The detail says that the registrant's subject-only authority cannot read
   `'<topic>'`, that every delivery is checked against that authority, and so the subscription would
   never deliver. This refusal discloses nothing, because the requester can already `GET` the topic.
   It follows the house rule for oracle avoidance (ADR-0062/0085's creation gate: `404` when the
   caller also cannot read, otherwise an honest `403`) and ADR-0045's own `403` for a target the
   attenuated registrant cannot execute.

Stage 1 can be checked first because it evaluates the full requester, whom any matching `deny` rule
already blocks. Stage 2 runs only for a requester who passed stage 1, so the split never discloses
existence, with or without `deny` rules.

**Attenuation never escapes a `deny` rule (fail closed).** The draft's canonical policy model is
deny-overrides with default-deny. The deny-free OR-list is the simple profile, and a server that
implements only that profile must say so (draft §Authorization and Identity). On a server that
accepts `deny` rules, removing the registrant's roles, groups, scopes and claims could *widen* what it
may read: a `deny` keyed on `group:contractors` would no longer match a registrant stripped of its
groups. Revoking through a `deny` rule would then never stop a subscription. So the draft requires
such a server to treat **every `deny` rule whose matcher depends on a role, group, scope or claim as
matching the attenuated registrant**, at registration (stage 2) and at every delivery (D3). This
keeps the draft's rule that attenuation only narrows and never widens (Delegation draft §Path-scoped
sub-tokens). It refuses some registrants that a full re-derivation of their claims would admit. That
is the fail-closed cost, and it is accepted because the registrant's claims cannot be re-derived at
delivery time without a live credential. The reference host is deny-free and never evaluates a
`deny`: its `ObjectPolicy` has only `read`/`write`/`delete` allow lists, and an unknown `deny` key
in a `$policy` write is accepted (`204`) and silently dropped. So the host is unaffected, and no
reference-host or conformance test can exercise the clause (see Consequences). The silent drop itself
conflicts with the draft's simple-profile rule that a deny-free server rejects a deny-bearing policy
with `400`. That gap is restact#221.

**A topic must exist to be subscribed to.** A topic that is absent at registration is refused
`404`, as an SSE subscribe to it already is. That ends two patterns the reference tests use today:
subscribing before the topic object exists in order to catch its first `onCreate`, and subscribing to
an objectless topic that only a verb publishes to. The workaround in both cases is to create the
topic object first, which the restact-builder seeding playbook already does by ordering registrations
last. Subscribe-before-create is refused, as SSE refuses it. Alternative E records what keeping the pattern would have cost.

**Reserved host topics** (`@host/…`) have no backing object, so the gate is the authenticated-principal
rule from Events draft §Publishing events. Registration already refuses an anonymous principal once auth is
configured (the M3 mutation gate), so the registration side changes nothing for them.

**What is unchanged:** the order of the target checks (`400`, `400`, `403`); the sub-token refusal
(ADR-0092 D4); the anonymous refusal; the cap. A sub-token never reaches the gate.

### D3 — Delivery: re-checked at every delivery, before anything else is spent

In `deliver_event`, for each subscription that matches on topic and event-name filter, the gate is
evaluated **first**: before the min-gap check, before the quota pre-check inside `fire`, and before
the payload is built. It is evaluated against the registrant and against current store state. If it
admits, the existing order follows unchanged: min gap, then `claim_subscription_fire`, then `fire`.
If it refuses, the delivery is a skip (below), and the skip itself takes the per-event claim.

| Event | Admit when | Skip reason |
|---|---|---|
| host topic (`@host/…`) | auth is not configured, or the registrant is not anonymous | `not-readable` |
| `name == "onDelete"` carrying `delete_pre_attrs` | `object_readable_from_snapshot(topic, snapshot, registrant)` | `not-readable` |
| `name == "onDelete"` with **no** snapshot | never (fail closed) | `no-pre-delete-snapshot` |
| any other event | `object_directly_readable(topic, registrant)` | `not-readable` |
| any event below its topic's deletion floor (checked first) | never ([ADR-0156](0156-deletion-floor-beyond-replay.md) D7) | `pre-delete` |

Keying the deletion rule on the event name with a required snapshot is deliberately the same rule the
subtree SSE gate already applies (`sse.rs` `sse_subscribe`). It fails closed. Any event named
`onDelete` that arrives without the host's snapshot is skipped: one a guest published itself, or a
host deletion that crossed the PostgreSQL transport. One helper (`event_read_gate`) serves both the subtree SSE branch and
`deliver_event`, so the two read gates cannot drift apart. In its `onDelete` branch, a snapshot with **no attributes** counts as unreadable,
just as `object_directly_readable` requires non-empty attributes in the other branch.
The rule is defensive and unreachable in practice: a real delete's snapshot is taken from an object that existed.

**A skip is final, and spends nothing that belongs to a later event.**

- The target is not invoked. The quota is not checked or debited.
- Nothing is written to `sub_last_fired`, so a skip never uses up the min gap that a later permitted
  delivery needs.
- The skip **takes the same per-event claim a delivery takes**, `claim_subscription_fire(rec.id,
  ev.seq)`, and drops the event whether or not it wins the claim. This records the pair
  `(subscription, event)` as decided. On PostgreSQL the claim advances the
  subscription's cursor (ADR-0050, restact#683): taking it never suppresses a *later* event, and it
  closes any earlier event no node has decided. A skipped pair left unclaimed could be delivered
  after the fact by a peer that evaluates it later, once the registrant had been granted read access
  or the path re-created under a policy that admits it. That is a deferred retry, which is forbidden. On the
  in-process coordinator the claim is a no-op that always succeeds, and nothing replays events into
  the subscription loop there.
- No retry, no queue, no deferral. No span is created and nothing on the subscription resource
  changes.
- A skip must also stay invisible to the registrant: a `lastSkippedAt` field or a skip counter would
  tell the registrant that an object it cannot read has changed, which is the metadata leak this ADR
  closes.

A cross-node race fails closed. If node A evaluates before a re-grant and node B after it, whichever
node claims first decides. If A wins, the event is skipped. If B wins, the event is delivered, which
B's evaluation admitted.

**The log line.** Each skip writes exactly one stderr line, emitted by
the node that wins the claim. A node that loses it writes nothing, so one skipped pair is logged once across the cluster:

```text
tracing::warn!(target: TARGET_REGISTRATIONS,
  "[subscription {}] delivery skipped by the read gate: registrant '{}', reason={}, seq={}",
  rec.id, crate::egress::escape_field(&rec.owner), reason, ev.seq)
```

The level is `warn`, matching the two existing per-subscription "not fired" lines
(min-gap and over-quota). A skip is an authorization outcome an operator should be able to see: it is
either a stale subscription left behind by a revocation, or a hostile one registered before this
gate existed. The fields are:

- the subscription id, which is host-generated;
- the registrant, escaped exactly as on the over-quota line;
- the reason, from the closed set `not-readable` | `no-pre-delete-snapshot` | `pre-delete`;
- the event's sequence number.

The line **never** carries the event's `data`, its `name`, the publishing `subject`, or the topic
path. The first three are content or come from the publisher. The topic is a path whose existence is
what is being hidden, and the operator can look it up from the subscription id. No metric is added.
The stderr line is the record (ADR-0100's binding principle), and a new instrument would need a slot
in D5's metrics budget, which this change does not need.

### D4 — Subscriptions registered before this ADR stay, and the delivery gate covers them

A subscription registered before this change, including one created through the defect, is **not**
deleted, migrated, disabled or swept at boot. The delivery gate applies to every subscription the
host holds, so a pre-existing subscription on a topic its registrant cannot read stops delivering as
soon as this host version runs. Its first skip logs a `warn` line naming it. Its owner still sees it
in `GET /v1/subscriptions` and can delete it, and listing it discloses nothing beyond the topic string
the owner typed. A boot-time sweep was considered and rejected (alternative H).

### D5 — Policy changes, inheritance, deletion and re-creation

The delivery gate reads current state, so every authorization change takes effect at the **next
event**, in both directions:

- **Revocation and re-grant.** Alice removes Bob's read from `$policy` and Bob's deliveries stop.
  She adds it back and they resume. The subscription is never deleted, so Bob does not have to
  register again. A revocation that would otherwise leave a registered subscription live forever is
  the reason the gate runs at delivery and not only at registration.
- **Inheritance** (ADR-0062). The effective policy is resolved fresh at each delivery. That covers
  the topic's own `$policy`, else the nearest marked anchor's, else the default. A change to the
  anchor's policy, a new marked anchor above the topic, or a descendant opt-out written by the
  anchor owner all affect the next delivery.
- **Deletion.** The topic's own `onDelete` is gated against the authorization the object had
  immediately before removal, which is the ADR-0083 rule. A registrant who could read it yesterday
  receives the delete. One who was revoked before the delete does not.
- **After deletion, and re-creation.** Later events on the now-absent path are skipped
  (`not-readable`). A subscription binds a **path**, not an object identity. If someone re-creates
  the path, the new object's policy decides each delivery from then on. A re-creation under a policy
  that denies the registrant delivers nothing, and one that admits the registrant resumes delivery.
  No event this subscription skipped while the registrant could not read can reach it later, because
  a skipped pair is decided and never re-evaluated (D3). This covers pairs the subscription
  attempted. An old-object event the subscription never attempted (one published before it was
  registered, or lagged out of the subscription loop's buffer) is never delivered later: no
  start-up drain reaches the subscription loop (amendment below).

**The gate reflects read authority at the first delivery attempt for each (subscription, event)
pair, and that verdict is final.** Live delivery attempts each event as it is published, so the gap
between publishing and the verdict is normally milliseconds. An event published while Bob could not
read the topic is skipped then, and a later grant never brings it back. Every pair is
attempted live or never, so the verdict is always given at publication time.

### D6 — Discovery: a new token, required alongside `verb-subscriptions`, with no opt-out

- **Name: `verb-subscriptions-read-gate`.** It extends the base token's name, following the
  `object-policy` → `object-policy-read` / `object-policy-inheritance` precedent, and uses the
  draft's own term "read gate".
- **Why a new token.** The registry rule is that "a feature whose contract changes incompatibly takes
  a NEW token rather than redefining an existing one". Registrations that used to succeed now get
  `404`, and deliveries that used to fire are now skipped. A client needs to know
  whether it may *rely* on the gate, for example before telling a user that subscriptions cannot leak
  what they cannot read.
- **Why it is required.** The draft adds a MUST: a server that advertises `verb-subscriptions` MUST
  implement the gate and MUST advertise `verb-subscriptions-read-gate`. A client that sees
  `verb-subscriptions` alone is talking to a server older than this rule and MUST NOT assume the gate.
  Leaving the gate optional (alternative J) would keep the disclosure defect conformant.
- **Reference host.** `discovery.rs` pushes the token right after `verb-subscriptions`, inside the
  same `RESTACT_DISABLE_EVENTS` block. There is no env flag and no builder switch to disable it, since
  a security gate that can be switched off is a gate that will be.

### D7 — Normative text

The draft carries D1–D6 as protocol text: a new `## Verb subscriptions` subsection (replacing the "future
profile" paragraph in §Events), the §Events Subscriptions bullet, the §Publishing events reserved-host-topic
sentence, and a §Security Considerations "Disclosure through subscriptions" bullet. The wire representation of
subscription and schedule resources stays server-documented, not normative. The **logging requirement is a SHOULD
in the draft and a MUST in this host**: the draft requires the skip and forbids content in any log of it.

### D8 — Conformance

All cases are `Level::Optional("verb-subscriptions-read-gate")`: `AUTHZ/SUBREG-HIDDEN`, `AUTHZ/SUBREG-ATTENUATED`,
`AUTHZ/SUBREG-RUNAS`, `AUTHZ/SUBDELIVER-REVOKE`, `AUTHZ/SUBDELIVER-DELETE`, plus `DISC/VERB-SUB-READ-GATE`
(`verb-subscriptions` implies the read-gate token). `REG/SUBSCRIPTION-FIRES` creates the topic object first.
Each case needs alice and bob tokens and a JS source tier and skips cleanly without them.

## Alternatives considered

- **A. Gate on the target's run-as.** Rejected (D1). It opens a confused deputy through any
  `runs_as=owner` relay that can read what the registrant cannot, and the run-as changes after
  registration.
- **B. Gate on the registrant AND the run-as.** Rejected (D1). It adds no confidentiality, since the
  registrant could pass the event to that target by hand. It refuses legitimate bindings, and it
  depends on an identity that is not fixed.
- **C. Refuse an unreadable topic `403`.** Rejected. It would reveal that the topic exists, which the
  requester's `GET` and SSE subscribe both hide behind `404`. The SSE precedent rules out a new oracle.
- **D. Refuse `400` `invalid-input` (the unresolvable-target precedent).** Rejected. It hides
  existence just as well, but a `400` says the request is malformed. For a well-formed request on a
  topic the caller cannot read, that is false, and it invites retries. A verb route's existence is
  public (discovery, `OPTIONS`); a topic's is ACL-protected. `404 not-found` is byte-for-byte the
  refusal the same requester gets from `GET` and SSE. A client only posts to `/v1/subscriptions` when
  `verb-subscriptions` is advertised, so a `404` from it means a refused topic, not a missing endpoint.
- **E. Keep subscribe-before-create.** Admit a registration when the topic is directly readable OR
  its governing context (anchor or default, ignoring the object's own state) admits the registrant,
  and gate deliveries on current state. There is no existence oracle, because the answer for an
  unreadable topic depends only on ancestors. Not chosen, because it **admits registrations the
  gate refuses**: an existing topic with its own `$policy` denying the registrant, under an anchor
  or default that admits it, is registered with `201` and then never delivers. That is the defect's
  own reproduction shape minus the deliveries. It also adds a second read predicate to the trusted
  computing base. It would preserve a pattern tests used.
- **F. Gate only at delivery.** Rejected. A registration that can never deliver would be accepted
  silently (ADR-0045 chose fail-fast for the same reason), and the registration count would still
  tell anyone who can enumerate it which topics are watched. Both points are required.
- **G. Gate only at registration.** Rejected. A revocation would leave a live subscription forever.
  Subscriptions have no lifetime bound, unlike an SSE stream's `RESTACT_SSE_MAX_SECS`. Pre-existing
  defect subscriptions would also keep delivering.
- **H. Delete, disable, or boot-sweep subscriptions that fail the gate.** Rejected. A revocation is
  often temporary, and deleting on the first skip turns a policy edit into silent data loss for the
  registrant. A disabled flag the registrant can see would itself disclose that the topic changed. A
  boot sweep is a snapshot that goes stale with the next policy edit. The per-delivery gate is
  current, and its `warn` line already names each affected subscription.
- **I. Capture the requester's roles and groups at registration.** Rejected. It changes the record
  shape and needs a store migration. A role the IdP has since revoked would keep authorizing
  deliveries. It also contradicts the draft's subject-only attenuation for server-initiated
  registrants, and ADR-0092 D4's "no scope memory" reasoning.
- **J. Make the new token optional, so a server may advertise `verb-subscriptions` without the
  gate.** Rejected (D6). That keeps the disclosure defect conformant.
- **K. Tighten `verb-subscriptions` with no new token.** Rejected (D6). It breaks the registry's
  rule against redefining a token, and a client could not tell a gated server from an ungated one.
- **L. Log a skip at `debug`, or not at all.** Rejected. An operator has no other way to find stale or hostile subscriptions.
- **M. Evaluate the gate after the min gap, or leave a skipped event unclaimed.** Rejected. A skip
  that recorded the min gap would suppress the next permitted delivery, so the gate runs first. A skip
  that left the claim untaken could be delivered later by a peer, which is a deferred retry (D3). Taking the claim costs no stored state:
  it advances one cursor per subscription, and every node reaches the same verdict from the same shared state (no
  PostgreSQL node has a delete snapshot, residual 1), apart from a race at a policy change, which
  fails closed.
- **N. Skip events at or below a node's start-up high-water mark instead of claiming skips.** Not
  chosen at first; **reversed 2026-10-27 (restact#683, restact#220)**: a node's listener now starts at
  the log head it read when it connected (see the amendment below). The original reasoning follows. It would also fix the pre-existing restart-drain re-deliveries (restact#220), but
  it changes when *admitted* events are delivered, which is out of scope. It would also remove a
  recovery path. Today a node's drain from `last_seen = 0` is how an event gets attempted when it was
  inserted into `event_log` but never fanned out, because the node died between the insert and its own
  LISTEN drain (`pg/events.rs`). A high-water mark would silently drop that recovery for admitted
  events. The per-event claim fixes the case with no change to admitted deliveries.

## Consequences

- **The defect is closed at both points.** Bob's registration on `alice/secret` returns `404`. A
  subscription he created through the defect stops delivering from the first event after upgrade.
- **Behavior break, deliberately announced by the token.** Subscribing to an absent topic is refused, and
  objectless topics can no longer be subscribed to. A fixture that subscribed to catch `onCreate` now creates
  the object first and asserts on `onChange`; the assertion that a delivery happens stays intact.
- **Per-delivery cost.** Each delivery adds one attribute read of the topic plus the anchor walk,
  multiplied by the number of matching subscriptions. On PostgreSQL that is a database read. The
  topic's attributes may be read once per event and evaluated against each matching registrant. On PostgreSQL a skip also costs one claim
  `INSERT` per node per event (D3), the same cost a delivery already pays, bounded by the matching
  subscriptions.
- **No record-shape, store, WIT, or js-runner change.** The host changes are `registrations.rs`, a
  shared read-gate helper used by `sse.rs`'s subtree branch, and `discovery.rs`, plus tests.
- **The deny clause (D2) is not testable on the reference host.** It never evaluates a `deny` and no feature
  token says a server accepts `deny` rules, so a conformance case would have nothing to gate on; a
  deny-capable implementation must test the clause itself.

## Channel reach

The gate is enforced by the server, so it applies identically to every channel (web UI, sidecar agent,
plugin agent): none can register or receive anything the registrant cannot read, and none needs a parity
exception. Each channel only has to surface the `404`/`403` refusal.

## Residual risk, stated

1. **On PostgreSQL every `onDelete` delivery is skipped.** The pre-delete snapshot is
   `#[serde(skip)]`, and the LISTEN loop rebuilds every event from its row
   (`pg/events.rs`: `Event { seq, topic, name, data, ..Default::default() }`). This includes the
   origin node, which also receives its own event through LISTEN. Every subscription's topic
   `onDelete` therefore fails closed with `no-pre-delete-snapshot`, logged once by the node that
   claims the pair (D3). This is
   **pre-existing for ADR-0083's subtree SSE** on PostgreSQL, which suppresses every descendant
   `onDelete` for the same reason. This ADR does not introduce that gap, but it widens its reach.
   Fixing both needs the snapshot carried across the transport (restact#219). It fails closed.
2. **Log volume.** Each event writes one `warn` line per matching subscription that fails the gate,
   bounded by the per-owner cap times the number of owners matching that topic. A hostile pre-gate
   subscription on a busy topic is loud, which is the point. A stale one is loud until its owner
   deletes it. Rate-limiting the lines is not part of this change. A PostgreSQL node no longer
   re-evaluates retained events at start-up, so there is no drain burst.
3. **SSE exact-topic streams are gated at open and per delivery** (restact#308), through the same
   `event_read_gate` as the subtree branch, so a reader revoked after open stops receiving the
   topic's events. One carve-out, by decision: a topic-self `onDelete` carrying no pre-delete
   snapshot (every `onDelete` on PostgreSQL, residual 1) is ADMITTED to the exact-topic subscriber,
   who was read-gated at open. That keeps the subscriber's own object's deletion visible; a
   snapshot that denies the subscriber still suppresses the frame. A snapshot-less `onDelete` can be
   forged by a guest (residual 5, restact#311) and reaches a subscriber who could read the topic at
   open and may since have lost read; the frame carries only what the forging verb chose to publish.
   [ADR-0120](0120-event-and-hook-integrity.md) D1 reserves the lifecycle names for the
   server, which ends that forgery. On PostgreSQL a subscriber who has since lost read still receives that real
   `onDelete {event, object, subject}`. The replay of retained events at open re-gates only `onDelete`;
   the open check already decided read for every other event on the topic, and gating each retained
   event would multiply store reads by the ring size.
4. **Adjacent gap: lifecycle hooks resolved from an ancestor.** A hook verb defined on an ancestor
   fires, as its owner, on a descendant's mutation with the payload `{event, object, subject}`
   (`wasm_exec.rs` `fire_hook` resolves up the chain). If the descendant has its own `$policy` that
   denies the hook's owner, that owner still learns the path, the event and the actor. That is the
   same metadata class as this defect, reached by a different mechanism. It is restact#307.
   [ADR-0120](0120-event-and-hook-integrity.md) D8 skips a hook whose registrant cannot
   read the object, with the same subject-only principal and the same pre-delete rule as D3 here.
5. **Adjacent gap: `event.publish` needs no authority over its topic.** Any verb granted the `event`
   capability can publish any name and payload, including the lifecycle names, onto any addressable
   topic. That is an integrity gap (forged events), not a confidentiality one. Under D3 a forged
   `onDelete` carries no snapshot and is skipped, so a forgery cannot widen what the gate admits. Tracked as restact#311.
   [ADR-0120](0120-event-and-hook-integrity.md) refuses the lifecycle names to verbs (D1)
   and has the host add a `$publisher` member to every event's data (D3 to D5).
6. **A skip whose claim errors is not final.** `claim_subscription_fire` fails closed on a PostgreSQL
   error: it returns `false` and writes no row (`pg/coordinator.rs`). A skip whose claim errors
   drops the event now and records nothing. The next decided event of that subscription closes the
   pair, and it is never re-attempted. No node logs that skip, because only the claim winner logs. A
   delivery whose claim errors behaves the same way. It needs a database error at the exact moment
   of the skip.
7. **Deny attenuation elsewhere in the draft.** The same latent widening exists for `runs_as=owner` execution and path-scoped sub-tokens on a deny-capable server (restact#310); the reference host is deny-free, so it is a text-only risk today. [ADR-0120](0120-event-and-hook-integrity.md) D9 moves D2's clause to the draft's §Authorization as one rule for every attenuated principal, and §Verb subscriptions keeps a cross-reference.

## Amendment (2026-10-27, restact#683, restact#220): claims advance a cursor; no start-up drain

On PostgreSQL the per-event claim is an advance of the subscription's cursor in `subscription_cursors`
(ADR-0050, migration `0011_subscription_cursors.sql`), created at the log head with the registration.
A subscription is delivered or skipped at most once per event, in seq order across the cluster. Once
any node decides an event, no node delivers an earlier event of that subscription. An event published
before the registration is never delivered. A skip still takes the claim, still never suppresses a
later event, and the cursor is never part of the subscription resource, so a skip stays invisible to
the registrant.

A node's event listener starts at the log head it read when it connected, so a node attempts only
events published after it connected and a restart delivers nothing published before it. This reverses
alternative N. The recovery path N kept (a restart draining an event committed to `event_log` whose
node died before fanning it out) is gone: a live peer receives the commit's NOTIFY and still delivers
the event, and only a single-node PostgreSQL deployment or a whole-cluster outage loses such an event.
Mem and Fs already behave this way. Delivery is live-only on every backend. Residual 2's drain burst
no longer exists, and residual 6's unclaimed skip is closed by the next decided event.

## References

- Events draft §Events, Triggers, and Scheduling, §Publishing events (reserved host topics), §Delivering events to clients (SSE),
  §Verb subscriptions (new); draft §Execution identity, §Verb Resolution; Events draft §Security Considerations.
- [ADR-0014](0014-events-triggers-scheduling.md), [ADR-0039](0039-lifecycle-hooks-and-events.md),
  [ADR-0044](0044-runs-as-owner.md), [ADR-0045](0045-schedules-and-subscriptions.md),
  [ADR-0050](0050-postgres-active-active-backend.md), [ADR-0062](0062-prefix-inherited-object-policy.md),
  [ADR-0083](0083-targeted-live-view-invalidation.md), [ADR-0092](0092-path-scoped-sub-tokens.md),
  [ADR-0100](0100-observability-tracing-otlp.md).
- `spec/registries/feature-tokens.md` (the rule that a changed contract takes a new token).
