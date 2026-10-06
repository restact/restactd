# ADR-0110 — Verb subscriptions are read-gated, at registration and at every delivery (feature `verb-subscriptions-read-gate`)

- Status: proposed
- Date: 2026-10-05
- Amends: [ADR-0045](0045-schedules-and-subscriptions.md) (registration validation and delivery);
  draft §Events (the "future profile" deferral of the subscription section is replaced)
- Feature token: `verb-subscriptions-read-gate` (new). It is advertised exactly when
  `verb-subscriptions` is, and the draft requires every server that advertises `verb-subscriptions`
  to advertise it too (D6)
- Env flag: none. The gate cannot be turned off. `RESTACT_DISABLE_EVENTS` withdraws both tokens
  together, as it already withdraws `verb-subscriptions`
- Record shape: unchanged. `RegistrationRecord` gains no field, so neither `registrations.json` nor
  the PostgreSQL registrations table changes and no migration is needed
- Driven by: the downstream consumer (stackumi). Its owner approved this as a REST/ACT standard
  change on 2026-10-05: "a verb subscription requires `read` on its topic object at registration AND
  at every delivery; a delivery the subscriber's principal may not read is skipped and logged (not
  delivered, not retried)"

## Context

### The defect, confirmed by execution

The consumer reproduced this on the current host, with auth on, `RESTACT_POLICY_INHERITANCE=1` and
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

- The SSE gate is normative (draft §Delivering events to clients): "read-gated by the same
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
  subtree SSE (`lib.rs` `sse_subscribe`) and the disclosure filter for `Restact-Read-Set`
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
the gate after `create_registration`'s existing credential checks. Today that is the authenticated
caller (`principal.label()`), after `deny_unscoped` has refused ADR-0092 sub-tokens. This ADR does
not decide how an on-behalf-of (delegated) token, reserved for ADR-0109, is treated there. ADR-0109
must decide whether such a token is refused before the gate, or which subject it yields as the
registrant. Whatever it decides, this gate then applies to that subject unchanged.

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
  `runs_as=owner` on or off, or change the owner (ADR-0044, ADR-0089). A target bound to a wildcard
  such as `rooms/{id}:react` can be shadowed later by a more specific literal definition with a
  different owner (draft §Verb Resolution). A gate anchored to an identity that changes after
  registration would make registration-time checks meaningless.

Cost: a registrant who can read a topic only through a `role:`/`group:`/`scope:`/`claim:` matcher
cannot subscribe to it, because the attenuated registrant carries only the subject (D2 stage 2).
ADR-0045 already accepted this trade for the target's execute policy, and it is the price of
deliveries running with no live credential. The alternative is to capture the token's roles and
groups at registration, which this ADR rejects (alternative I). **Ruled an accepted limit (Chris,
2026-10-05).** Capturing those grants at registration is recorded as a deferral row in `DEFERRED.md`.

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
keeps the draft's rule that attenuation only narrows and never widens (draft §Path-scoped
sub-tokens). It refuses some registrants that a full re-derivation of their claims would admit. That
is the fail-closed cost, and it is accepted because the registrant's claims cannot be re-derived at
delivery time without a live credential. The reference host is deny-free and never evaluates a
`deny`: its `ObjectPolicy` has only `read`/`write`/`delete` allow lists, and an unknown `deny` key
in a `$policy` write is accepted (`204`) and silently dropped. So the host is unaffected, and no
reference-host or conformance test can exercise the clause (see Testing). The silent drop itself
conflicts with the draft's simple-profile rule that a deny-free server rejects a deny-bearing policy
with `400`. That gap predates this ADR and is a `DEFERRED.md` row.

**A topic must exist to be subscribed to.** A topic that is absent at registration is refused
`404`, as an SSE subscribe to it already is. That ends two patterns the reference tests use today:
subscribing before the topic object exists in order to catch its first `onCreate`, and subscribing to
an objectless topic that only a verb publishes to. The workaround in both cases is to create the
topic object first, which the restact-builder seeding playbook already does by ordering registrations
last. **Decided (Chris, 2026-10-05):** subscribe-before-create is refused, as SSE refuses it. Every
existing fixture that subscribes before creating its topic is fixed by creating the topic first, never
by weakening an assertion. Alternative E records what keeping the pattern would have cost.

**Reserved host topics** (`@host/…`) have no backing object, so the gate is the authenticated-principal
rule from draft §Publishing events. Registration already refuses an anonymous principal once auth is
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

Keying the deletion rule on the event name with a required snapshot is deliberately the same rule the
subtree SSE gate already applies (`lib.rs` `sse_subscribe`). It fails closed. Any event named
`onDelete` that arrives without the host's snapshot is skipped: one a guest published itself, or a
host deletion that crossed the PostgreSQL transport. The implementer **should** factor this table
into **one** helper, used both by the subtree SSE branch (whose behavior must not change) and by
`deliver_event`, so the two read gates cannot drift apart. The helper's name and location belong to
the implementer. In its `onDelete` branch, a snapshot with **no attributes** counts as unreadable,
just as `object_directly_readable` requires non-empty attributes in the other branch.
`object_readable_from_snapshot` has no such check today. The rule is defensive and unreachable in
practice: a real delete's snapshot is taken from an object that existed, so it is never empty, and the
subtree SSE branch's behavior therefore does not change.

**A skip is final, and spends nothing that belongs to a later event.**

- The target is not invoked. The quota is not checked or debited.
- Nothing is written to `sub_last_fired`, so a skip never uses up the min gap that a later permitted
  delivery needs.
- The skip **takes the same per-event claim a delivery takes**, `claim_subscription_fire(rec.id,
  ev.seq)`, and drops the event whether or not it wins the claim. This records the pair
  `(subscription, event)` as decided. On PostgreSQL every node starts its event listener at
  `last_seen = 0` and drains the retained `event_log` rows through the subscription loop
  (`pg/events.rs`), so a skipped pair left unclaimed would be evaluated again after a restart. If the
  registrant had been granted read access in between, or the path re-created under a policy that
  admits it, the event would be delivered after the fact. That is a deferred retry, which the ruling
  forbids. The claim key is per event, so taking it can never suppress a *later* event. On the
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

**The log line.** The ruling requires a log. Each skip writes exactly one stderr line, emitted by
the node that wins the claim. A node that loses it, or a restart drain that meets an already-decided
pair, writes nothing, so one skipped pair is logged once across the cluster:

```text
tracing::warn!(target: TARGET_REGISTRATIONS,
  "[subscription {}] delivery skipped by the read gate: registrant '{}', reason={}, seq={}",
  rec.id, crate::egress::escape_field(&rec.owner), reason, ev.seq)
```

(Illustrative call. The format string is what the test-engineer pins in the ADR-0100 B.6 cluster-1
site table.) The level is `warn`, matching the two existing per-subscription "not fired" lines
(min-gap and over-quota). A skip is an authorization outcome an operator should be able to see: it is
either a stale subscription left behind by a revocation, or a hostile one registered before this
gate existed. The fields are:

- the subscription id, which is host-generated;
- the registrant, escaped exactly as on the over-quota line (ADR-0100 ruling 9);
- the reason, from the closed set `not-readable` | `no-pre-delete-snapshot`;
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
  registered, or lagged out of the subscription loop's buffer) can still reach a PostgreSQL node's
  start-up drain, evaluated against the authority in force then, as SSE `Last-Event-ID` replay is.
  That drain is the pre-existing `DEFERRED.md` row.

**The gate reflects read authority at the first delivery attempt for each (subscription, event)
pair, and that verdict is final.** Live delivery attempts each event as it is published, so the gap
between publishing and the verdict is normally milliseconds. An event published while Bob could not
read the topic is skipped then, and a later grant never brings it back. The one way a pair can be
attempted for the first time long after publication is a PostgreSQL node's start-up drain of retained
events that no node had attempted. That drain is pre-existing behavior (a `DEFERRED.md` row), and the
gate then evaluates the authority in force at that attempt.

### D6 — Discovery: a new token, required alongside `verb-subscriptions`, with no opt-out

- **Name: `verb-subscriptions-read-gate`.** It extends the base token's name, following the
  `object-policy` → `object-policy-read` / `object-policy-inheritance` precedent, and uses the
  draft's own term "read gate".
- **Why a new token.** The registry rule is that "a feature whose contract changes incompatibly takes
  a NEW token rather than redefining an existing one". Registrations that used to succeed now get
  `404`, and deliveries that used to fire are now skipped. A client such as the consumer needs to know
  whether it may *rely* on the gate, for example before telling a user that subscriptions cannot leak
  what they cannot read.
- **Why it is required.** The draft adds a MUST: a server that advertises `verb-subscriptions` MUST
  implement the gate and MUST advertise `verb-subscriptions-read-gate`. A client that sees
  `verb-subscriptions` alone is talking to a server older than this rule and MUST NOT assume the gate.
  Leaving the gate optional (alternative J) would keep the disclosure defect conformant. **Decided
  (Chris, 2026-10-05):** the gate is REQUIRED for every server that advertises `verb-subscriptions`.
- **Reference host.** `discovery.rs` pushes the token right after `verb-subscriptions`, inside the
  same `RESTACT_DISABLE_EVENTS` block. There is no env flag and no builder switch to disable it, since
  a security gate that can be switched off is a gate that will be.
- **Mirrors.** The registry row, the `featureToken` enum in `openapi/x-restact-extension.schema.json`
  and its two vendored plugin copies are all in this change. The `verb-subscriptions` registry row is
  amended to name its companion token.

### D7 — The normative text (in this change)

`spec/draft-byrd-restact-protocol-00.md`:

- **New subsection `## Verb subscriptions (OPTIONAL, feature verb-subscriptions) {#verb-subscriptions}`**
  replaces the "future profile" paragraph at the end of §Events. It carries D1–D6 as protocol text: the registrant and the
  exclusion of the target's run-as, the two refusals, delivery-time re-evaluation, deletion against
  pre-removal authorization, fail-closed when that authorization cannot be established, no retry, no
  registrant-visible trace, no rate or claim consumption, logging (SHOULD, with a MUST NOT on content),
  the path-not-identity note, coverage of subscriptions registered before the gate, host topics, and
  the token requirement. The **wire representation** of subscription and schedule resources stays
  server-documented. This ADR does not make ADR-0045's `/v1/subscriptions` shape normative
  (**decided, Chris, 2026-10-05**: it stays documented by the server).
- **§Events, Subscriptions bullet:** now points at the gate.
- **§Publishing events, reserved host topics:** the verb-subscription sentence now applies the
  authenticated-principal rule to the registrant at registration and at each delivery.
- **§Security Considerations:** a new **Disclosure through subscriptions** bullet.

The **logging requirement is a SHOULD in the draft and a MUST in this host.** A protocol draft does
not normally require an operator log, so the draft requires the skip and forbids content in any log
of it. The approved ruling's "and logged" binds the reference host through D3.

### D8 — Conformance

All new cases are `Level::Optional("verb-subscriptions-read-gate")`. Each needs alice and bob tokens
and a JS source tier to author its targets, and skips cleanly without them (the existing `AUTHZ/*` /
`REG/*` idioms).

| Case | Asserts |
|---|---|
| `REG/SUBSCRIPTION-FIRES` (existing, fixture updated) | creates the topic object before subscribing, then fires on an `onChange` write |
| `AUTHZ/SUBREG-HIDDEN` | bob's registration on alice's `read:[owner]` topic and on an absent sibling: both `404 not-found`, same status and `restact_code`; alice's own registration: `201` |
| `AUTHZ/SUBREG-ATTENUATED` | a topic readable only through `group:<g>`: the group-token holder's `GET` → `200`, registration → `403 forbidden` (skips without `RESTACT_TOKEN_GROUPS`) |
| `AUTHZ/SUBDELIVER-REVOKE` | granted → fires; revoked → a probe write does not fire; re-granted → fires again (the positive control that makes the negative mean something) |
| `AUTHZ/SUBDELIVER-DELETE` | a reader at delete time receives the topic's `onDelete`; a principal revoked before the delete does not |
| `DISC/VERB-SUB-READ-GATE` | `Optional("verb-subscriptions")`: when `verb-subscriptions` is advertised, `verb-subscriptions-read-gate` is too |

The full setup for each case is in the consumer's test plan
(`stackumi/.superpowers/sdd/plan-pr-d/test-plan.md`), which the test-engineer works from.

## Alternatives considered

- **A. Gate on the target's run-as.** Rejected (D1). It opens a confused deputy through any
  `runs_as=owner` relay that can read what the registrant cannot, and the run-as changes after
  registration.
- **B. Gate on the registrant AND the run-as.** Rejected (D1). It adds no confidentiality, since the
  registrant could pass the event to that target by hand. It refuses legitimate bindings, and it
  depends on an identity that is not fixed.
- **C. Refuse an unreadable topic `403`.** Rejected. It would reveal that the topic exists, which the
  requester's `GET` and SSE subscribe both hide behind `404`. The approved ruling and the SSE
  precedent rule out a new oracle.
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
  ruling refuses**: an existing topic with its own `$policy` denying the registrant, under an anchor
  or default that admits it, is registered with `201` and then never delivers. That is the defect's
  own reproduction shape minus the deliveries. It also adds a second read predicate to the trusted
  computing base. It was put to the maintainer because it preserves a pattern tests use today, and
  it was ruled out (Chris, 2026-10-05).
- **F. Gate only at delivery.** Rejected. A registration that can never deliver would be accepted
  silently (ADR-0045 chose fail-fast for the same reason), and the registration count would still
  tell anyone who can enumerate it which topics are watched. The ruling requires both points.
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
- **L. Log a skip at `debug`, or not at all.** Rejected. The ruling says "and logged", and an operator
  has no other way to find stale or hostile subscriptions.
- **M. Evaluate the gate after the min gap, or leave a skipped event unclaimed.** Rejected. A skip
  that recorded the min gap would suppress the next permitted delivery, so the gate runs first. A skip
  that left the per-event claim untaken would be evaluated again by a PostgreSQL node's restart drain,
  and could deliver the event later, which is a deferred retry (D3). Taking the claim costs nothing:
  the key is per event, and every node reaches the same verdict from the same shared state (no
  PostgreSQL node has a delete snapshot, residual 1), apart from a race at a policy change, which
  fails closed.
- **N. Skip events at or below a node's start-up high-water mark instead of claiming skips.** Not
  chosen. It would also fix the pre-existing restart-drain re-deliveries (the `DEFERRED.md` row), but
  it changes when *admitted* events are delivered, which is outside the ruling. It would also remove a
  recovery path. Today a node's drain from `last_seen = 0` is how an event gets attempted when it was
  inserted into `event_log` but never fanned out, because the node died between the insert and its own
  LISTEN drain (`pg/events.rs`). A high-water mark would silently drop that recovery for admitted
  events. The per-event claim fixes the ruling's case with no change to admitted deliveries.

## Consequences

- **The defect is closed at both points.** Bob's registration on `alice/secret` returns `404`. A
  subscription he created through the defect stops delivering from the first event after upgrade.
- **Behavior break, deliberately announced by the token.** Subscribing to an absent topic is refused,
  and objectless topics can no longer be subscribed to. Existing fixtures that do either must create
  the topic object first: `http_tests::schedules_and_subscriptions_register_and_fire` (`rooms/bar`),
  the two `adr0100_b6_c1` gap tests (`b6c1/gaptopic`, `b6c1/gaptopicj`), `scripts/schedule-test.sh`
  (`widget/7`, `widget/9`), `scripts/postgres-test.sh` (`bell/1`, which today subscribes to its
  `onCreate`), and conformance `REG/SUBSCRIPTION-FIRES` (`confsubobj/1`). A fixture that subscribed
  in order to catch `onCreate` now creates the object, subscribes, and asserts on `onChange`. This is
  adapting a fixture to a contract that changed, not weakening it. The assertion that a delivery
  happens stays intact.
- **Per-delivery cost.** Each delivery adds one attribute read of the topic plus the anchor walk,
  multiplied by the number of matching subscriptions. On PostgreSQL that is a database read. The
  implementer may read the topic's attributes once per event and evaluate each matching registrant
  against them. That is an optimization, not a requirement. On PostgreSQL a skip also costs one claim
  `INSERT` per node per event (D3), the same cost a delivery already pays, bounded by the matching
  subscriptions.
- **No record-shape, store, WIT, or js-runner change.** The host changes are `registrations.rs`, a
  shared read-gate helper used by `lib.rs`'s subtree branch, and `discovery.rs`, plus tests.
- **Documentation in the implementing change** (the restact convention: change the HTTP surface,
  update its cheat-sheets in the same PR): `docs/http-api.md` (then re-bless `plugins/tools/sources.lock`
  after review), `plugins/restact-client/skills/restact-schedules-events/SKILL.md` and
  `references/schedules-subscriptions.md`, `plugins/restact-client/skills/restact-http-basics/references/error-codes.md`
  and `references/discovery.md`, and the restact-builder seeding playbook. The playbook needs one
  sentence: the topic object must exist and be readable by the registering principal.
- **Downstream reach (the consumer's three channels).** The gate is enforced by the server, so it
  applies identically to the consumer's web UI, its sidecar agent and its plugin agent. None of them
  can register or receive anything the registrant cannot read, and none needs a channel-parity
  exception. Each channel only has to surface the `404`/`403` refusal. When the consumer adopts this
  (its pin bump), the subscribe-before-create `404` needs user-facing copy: the sidecar's
  registration path today surfaces it only as a raw `host-refused-registration` detail.

## Residual risk, stated

1. **On PostgreSQL every `onDelete` delivery is skipped.** The pre-delete snapshot is
   `#[serde(skip)]`, and the LISTEN loop rebuilds every event from its row
   (`pg/events.rs`: `Event { seq, topic, name, data, ..Default::default() }`). This includes the
   origin node, which also receives its own event through LISTEN. Every subscription's topic
   `onDelete` therefore fails closed with `no-pre-delete-snapshot`, logged once by the node that
   claims the pair (D3). This is
   **pre-existing for ADR-0083's subtree SSE** on PostgreSQL, which suppresses every descendant
   `onDelete` for the same reason. This ADR does not introduce that gap, but it widens its reach.
   Fixing both needs the snapshot carried across the transport. It fails closed, so it was ruled a
   deferral (Chris, 2026-10-05): see the `DEFERRED.md` row "PostgreSQL: carry the pre-delete snapshot
   across the event transport".
2. **Log volume.** Each event writes one `warn` line per matching subscription that fails the gate,
   bounded by the per-owner cap times the number of owners matching that topic. A hostile pre-gate
   subscription on a busy topic is loud, which is the point. A stale one is loud until its owner
   deletes it. Rate-limiting the lines is not part of this change. On PostgreSQL a node's start-up
   drain re-evaluates up to `RESTACT_PG_EVENT_LOG_CAP` retained events at once. Pairs already decided
   are silent (D3), so the burst is bounded by the retained events no node had attempted, times the
   failing subscriptions on each event's topic. The real burst is smaller: the subscription loop's
   tap buffer holds 256 events, so a large drain lags and only its tail is evaluated.
3. **SSE exact-topic streams are gated only when they open** (no per-event check), bounded by
   `RESTACT_SSE_MAX_SECS` (default 1 h). On SSE, a revoked reader therefore keeps receiving a topic's
   events until the stream next reconnects. Verb subscriptions have no lifetime bound, which is why
   their gate must run per delivery. Bringing SSE up to the same standard is out of scope; it is a
   follow-up ADR candidate (see Follow-up ADR candidates).
4. **Adjacent gap: lifecycle hooks resolved from an ancestor.** A hook verb defined on an ancestor
   fires, as its owner, on a descendant's mutation with the payload `{event, object, subject}`
   (`wasm_exec.rs` `fire_hook` resolves up the chain). If the descendant has its own `$policy` that
   denies the hook's owner, that owner still learns the path, the event and the actor. That is the
   same metadata class as this defect, reached by a different mechanism. It is not covered by the
   ruling and is not changed here; it is a follow-up ADR candidate (see Follow-up ADR candidates).
5. **Adjacent gap: `event.publish` needs no authority over its topic.** Any verb granted the `event`
   capability can publish any name and payload, including the lifecycle names, onto any addressable
   topic. That is an integrity gap (forged events), not a confidentiality one. Under D3 a forged
   `onDelete` carries no snapshot and is skipped, so a forgery cannot widen what the gate admits. Not
   changed here.
6. **A skip whose claim errors is not final.** `claim_subscription_fire` fails closed on a PostgreSQL
   error: it returns `false` and writes no row (`pg/coordinator.rs`). A skip whose claim errors
   drops the event now, but leaves the pair unclaimed, so a later start-up drain can evaluate it
   again and deliver it if the registrant has since become authorized. No node logs that skip,
   because only the claim winner logs. A delivery whose claim errors behaves the same way today, so
   this is not new. It is bounded by event retention and needs a database error at the exact
   moment of the skip.

## Testing (acceptance criteria for the implementing change)

The test-engineer writes these as failing tests before any host code changes. They are listed in full
in the consumer's test plan:

- **`host/src/http_tests.rs`:**
  - registration: the `404` parity with absent topics and with `GET`/SSE, absent topic `404`,
    readable `201`, attenuated `403`, inheritance and descendant opt-out, host topic;
  - delivery, through the `deliver_event` seam: a pre-gate subscription skipped with no invocation
    and no quota charge, revoke/re-grant, anchor-policy change, `onDelete` with a snapshot (admit and
    deny), `onDelete` without a snapshot, absent and re-created topics, run-as independence
    (including a wildcard target shadowed later), a skip that leaves no min-gap trace, an anonymous
    registrant on a host topic;
  - the skip log line: level, target, fields, and that no content appears;
  - discovery: the token is advertised.
- **`host/tests/adr0100_b6_c1_registrations_events.rs`:** a `SITE_TABLE` pin for the new `warn`
  site, plus the two gap-test fixtures.
- **`scripts/schedule-test.sh`:** a black-box `404` refusal, delivery stopping after a revocation,
  and the token present when events are on and absent under `RESTACT_DISABLE_EVENTS=1`.
- **`scripts/postgres-test.sh`:**
  - the cross-node dedupe fixture moves to `onChange`;
  - a two-node assertion that a skipped event is delivered by no node, while the next event after a
    re-grant is delivered exactly once;
  - a **restart leg** for D3's finality: skip an event, re-grant read, restart the node so its
    listener drains the retained log from `last_seen = 0`, and assert that the skipped event is never
    delivered.
- **The deny clause (D2) is not testable here.** The reference host never evaluates a `deny` (an
  unknown `deny` key in `$policy` is dropped on write), and no registered feature token says a server
  accepts `deny` rules, so a conformance case would have nothing to gate on. A deny-capable
  implementation must test the clause itself.
- **Conformance:** the D8 cases.
- **Both executor backends:** this repo's rule. `schedule-test.sh` already runs the subscription leg
  under `RESTACT_ISOLATION=process`.

## Follow-up ADR candidates

Items 1 and 2 are ruled follow-ups (Chris, 2026-10-05). Each is the same metadata-disclosure class as
this ADR, reached by a different mechanism. Item 3 came from the ADR's review and is the same widening
that D2's deny clause closes. None is changed here.

1. **Lifecycle hooks resolved from an ancestor** (residual 4). An ancestor's hook fires, as the
   hook's owner, on a descendant's mutation and receives `{event, object, subject}`, even when the
   descendant's own `$policy` denies that owner read. A candidate fix is to read-gate the hook's
   firing against the hook owner, using the same shared gate (current state, or the pre-delete
   snapshot for `onDelete`).
2. **Open SSE exact-topic streams are not re-checked on revocation** (residual 3). A stream is gated
   only when it opens, so a revoked reader keeps receiving the topic's events until the stream
   reconnects, at most `RESTACT_SSE_MAX_SECS` later. A candidate fix is a per-event gate on the exact
   topic, which the subtree branch already has.
3. **Attenuation under `deny` rules elsewhere in the draft** (review B1 follow-up, outside Ruling 16).
   The same latent widening that D2's fail-closed clause closes for subscriptions exists in the
   pre-existing attenuation rules for `runs_as=owner` execution and for path-scoped sub-tokens. On a
   deny-capable server, stripping roles, groups, scopes or claims there could also escape a `deny`
   rule. A candidate fix is a draft-wide clause: a `deny` rule keyed on a stripped matcher matches the
   attenuated principal. The reference host is deny-free, so this is a text-only risk today.

## Open questions: resolved, Chris 2026-10-05

1. **Subscribe-before-create.** Refused with `404`, as SSE refuses it (D2 as written). The fixtures
   that subscribe before creating are fixed to create their topic first, never by weakening an
   assertion.
2. **Sibling read gates outside the ruling.** Both are recorded as follow-up ADR candidates (see
   Follow-up ADR candidates).
3. **PostgreSQL snapshot transport.** Deferred, failing closed in the meantime. See the `DEFERRED.md`
   row.
4. **Normative wire shape.** The `/v1/subscriptions` shape stays documented by the server. It is not
   made normative in this change.
5. **Required token.** The gate is REQUIRED, a MUST for every server that advertises
   `verb-subscriptions` (D6 as written).
6. **Role-, group-, scope- or claim-only readers get `403`.** An accepted limit. Capturing those
   grants at registration (alternative I) is a `DEFERRED.md` row.

## Amendments this ADR proposes to earlier records

- [ADR-0045](0045-schedules-and-subscriptions.md): an `Amended by` header line. Registration
  validation gains the topic read gate (D2), and delivery gains a per-delivery read gate evaluated
  before the min gap and the claim (D3).

## References

- Draft §Events, §Publishing events (reserved host topics), §Delivering events to clients (SSE),
  §Verb subscriptions (new), §Execution identity, §Verb Resolution, §Security Considerations.
- [ADR-0014](0014-events-triggers-scheduling.md), [ADR-0039](0039-lifecycle-hooks-and-events.md),
  [ADR-0044](0044-runs-as-owner.md), [ADR-0045](0045-schedules-and-subscriptions.md),
  [ADR-0050](0050-postgres-active-active-backend.md), [ADR-0062](0062-prefix-inherited-object-policy.md),
  [ADR-0083](0083-targeted-live-view-invalidation.md), [ADR-0092](0092-path-scoped-sub-tokens.md),
  [ADR-0100](0100-observability-tracing-otlp.md).
- `spec/registries/feature-tokens.md` (the rule that a changed contract takes a new token).
