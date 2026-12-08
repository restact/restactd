---
status: accepted
amends: [39, 45, 110]
summary: >-
  A verb may not publish onCreate, onChange, onDelete or gap (403), nor an unframeable name. An event
  payload is empty or a JSON object, and the host adds a $publisher member, {kind: host} or
  {kind: verb, verb: <deployed pattern>}, carried on every SSE frame and delivery. A lifecycle hook is
  skipped when its registrant cannot read the object. The deny-attenuation rule becomes draft-wide.
---
# ADR-0120 — Event and hook integrity (restact#311, restact#307, restact#310)

Amended by [ADR-0159](0159-ondelete-carries-its-pre-delete-read-set.md): the `onDelete` hook gate (D8) admits the registrant against the read set carried with the delete, not a live walk of the anchors after unlock.

Driven by restact#311 and restact#307 (ADR-0110 residuals 5 and 4) and by restact#310 (residual 7).
The direction: options (b) and (c) of #311, the hook skip of #307, and #310's single draft-wide
rule. Accepted 2026-10-18, with the five rulings recorded under Rulings. Amends ADR-0039 (hooks
can be skipped; the auto-published payload gains `$publisher`), ADR-0045 (the delivered `data`
carries it) and ADR-0110 (its deny clause moves to the draft's §Authorization, and residuals 3, 4,
5 and 7 are answered here). No new feature token (D10). restact#408, found while drafting this, is
the host-side half of D2 and does not wait for this ADR.

## Context

**Publishing.** `event::Host::publish` (`host/src/wasm_exec.rs`; native verbs reach the same code
through `NativeCtx::publish`) checks four things in order: the `event` grant (`forbidden`), function
purity (`forbidden-side-effect`), an addressable topic (`invalid-input`), and the kill switch (a
silent no-op). It never looks at the name or the data. A verb holding the grant can therefore
publish any name with any payload onto any addressable topic, including `onCreate`, `onChange` and
`onDelete`, the names the host uses for its own auto-published lifecycle events. Nothing on the
wire tells the two apart. An SSE frame is `id`, `event` and `data`; a subscription delivery is the
host-built `{event, topic, data, seq, subscription}`. A subscriber that reacts to `onDelete` by
dropping its copy of an object, or a stackumi view that reads the payload's `object` member to
refresh one node, acts on a forgery exactly as on the real event. ADR-0110 D3 already skips a
forged `onDelete` for verb subscriptions (it carries no pre-delete snapshot), so the read gate is
not widened, but ADR-0110 residual 3 records that an exact-topic SSE subscriber still receives it.
Option (a), write authority over the topic, is rejected because applications where readers
publish (a chat room, a shared board) depend on publishing without owning the topic.

**Framing.** The name goes straight into axum's `Event::event`, which panics on a carriage return
or line feed. A verb can kill every SSE stream on a topic, and on each of its ancestors' subtree
streams, by publishing `"a\nb"`, and the replay ring hands the same event back on reconnect. That
is restact#408.

**Hooks.** `fire_hook` resolves `onCreate`/`onChange`/`onDelete` up the ancestry with
`resolve_def` and runs the hook as `registrant_principal(owner)`, with the payload
`{event, object, subject, actor?}`. It never asks whether that owner may read the object. A hook
defined on an ancestor therefore learns the path, the event, the time and the writer of every
write to a descendant, including one whose own `$policy` shuts the hook's owner out. That is the
same metadata class ADR-0110 closed for subscriptions, reached through a different mechanism
(restact#307). ADR-0118 (proposed) names lifecycle hooks as one of the consumers that make ancestor
squatting worth doing.

**Deny attenuation.** ADR-0110 D2 added a rule to the draft's §Verb subscriptions: on a server that
accepts `deny` rules, a `deny` keyed on a role, group, scope or claim must match the attenuated
registrant, or stripping those attributes would widen access. The same stripping happens for
runs-as-owner verbs, lifecycle hooks, schedules and path-scoped sub-tokens, and the draft states
the rule for none of them (restact#310). The reference host is deny-free, so this is text only.

**Where an attestation can go.** A browser's `EventSource` exposes only the event type, `data` and
`lastEventId`; it drops any other field line without telling the page. An attestation a browser
can read must therefore travel inside `data`. The `id` line is the replay cursor and cannot carry
anything else.

**Downstream.** stackumi publishes `onChange` itself, on anchor topics, to tell its live views that
a collection changed: about 85 `publish(…, "onChange", …)` calls in 57 files under `verbs/` and
`scenarios/` (stackumi `main`, 2026-10-18). The presentation draft recommends exactly that idiom
(§Relationship to other REST:ACT features, the Events/SSE bullet), and the `page.subscribe` row of
the catalog registry lists the names a client re-invokes on: `onCreate`, `onChange`, `onDelete` and
`gap`. Ruling (b) turns every one of those calls into a 403. stackumi deploys no lifecycle hooks
(`scripts/smoke-h2-presence.sh` asserts that), so #307's gate does not touch it.

## Decisions

### D1 — Four names are the server's

A verb MUST NOT publish an event named `onCreate`, `onChange`, `onDelete` or `gap`. The match is
exact and case-sensitive (`OnChange` and `onEnter` stay publishable). The refusal is
`invocation-error::forbidden`, which the HTTP layer maps to `403` `forbidden`, with a fixed detail
sentence that quotes nothing the guest supplied. It applies to every verb tier, wasm, script and
native alike, because they all reach the one `publish` implementation.

The first three names are the ruling. `gap` is added because it is the other name the host puts on
the wire (the lagging-subscriber signal of Events draft §event-sse) and the presentation client treats it as an
invalidation. A forged `gap` costs a client a needless resync at most, but the point of the
reservation is that a name the server speaks is never spoken by a verb, and no known verb publishes
`gap`. This extends the ruling (Rulings, item 1).

After D1, on every topic, an event carrying one of these names came from the server.

What an attacker gains: nothing new. A verb that used to forge lifecycle events gets 403 and can
still publish any other name, which D4 marks as its own.

### D2 — An event name must be framable

A name is 1 to 128 bytes of UTF-8 and contains no control character (U+0000 to U+001F, U+007F). A
publish that breaks this fails `invalid-input`, which a verb that returns it surfaces as 422 (the
draft's Errors mapping). The draft states the control-character
rule and lets a server document its own length bound; 128 is the reference host's. Separately, the
SSE writers become total: a stored or replayed event whose name fails the same check is skipped
with a `warn` line, never handed to axum. That second half is restact#408 and ships ahead of this
ADR, because no valid name is affected.

### D3 — The payload is a JSON object, and the host adds `$publisher`

`data` must be empty or the text of one JSON object. Anything else (an array, a string, a number,
`null`, plain text, an object followed by trailing text) is refused `invalid-input`. Empty `data`
is the empty object. An object with a top-level member whose name starts with `$` is refused
`invalid-input`, mirroring the data plane's rule that `$`-prefixed names are system fields
(`data_plane.rs`, "a reserved system field and cannot be set"). The check runs on decoded member
names, so the escaped spelling `"\u0024publisher"` is caught too. A `$` name deeper in the object
is the publisher's own business and passes through. This narrowing of the payload is approved
(Rulings, item 4).

The host then inserts one member, `"$publisher": {…}`, as the object's first member. It does not
re-serialize the verb's object, because re-serializing through `serde_json` would turn an integer
above 2^53 into a float and reorder the members. Instead it skips any leading JSON whitespace
(space, tab, line feed, carriage return) to the object's opening `{` and writes the member
immediately after that brace, followed by a comma only when the parsed object has at least one
member. Everything else stays where the verb put it: `{}` becomes `{"$publisher":{…}}`, `{ }` and
`{\n}` keep their inner whitespace after the member with no comma, ` {"a":1}` becomes
` {"$publisher":{…},"a":1}`, and empty `data` becomes `{"$publisher":{…}}`. The host does not
re-serialize the data afterwards either (an SSE client can still see line endings normalized,
because SSE splits `data` on line breaks and `EventSource` rejoins the lines with line feeds).
Exactly one `$publisher` can exist, because the verb's own `$` members were refused.

The inserted member is produced by a JSON serializer (`serde_json`), never by formatting strings.
That matters because D4's `verb` value is a route pattern, and the object path of a pattern may
contain `"` and `\`: deploy validates only the verb name, and `is_addressable_object_path` rejects
only `@` and empty segments. A pattern such as `a","kind":"host","x":":notify` formatted into the
text would produce a second `kind`, and `JSON.parse` keeps the last duplicate, so the verb would
read as the host. Serialized, the whole pattern is one escaped string. (The operator log line
already escapes `route_pattern`, with `egress::escape_field` (host/src/egress.rs), which the guest log also uses.)

Order of checks in `publish`, each refusal ending it:

1. no `event` grant: `forbidden`;
2. the frame is a function: `forbidden-side-effect`;
3. the topic is not an addressable object path: `invalid-input`;
4. the name breaks D2: `invalid-input`;
5. the name is reserved (D1): `forbidden`;
6. the data breaks D3: `invalid-input`;
7. eventing is disabled: success, nothing published;
8. stamp and publish.

Steps 4 to 6 run before the kill switch, as step 3 already does, so a verb tested with eventing
off does not start failing when it is turned on.

The host's own publishers (`on_object_write`, `on_object_delete`, the checkpoint events) build JSON
objects already; they add `$publisher` when they build them.

### D4 — The shape of `$publisher`

For an event the server publishes (the lifecycle events, reserved host topics such as
`@host/checkpoint`, and the `gap` signal):

```json
{"kind": "host"}
```

For an event a verb publishes:

```json
{"kind": "verb", "verb": "widget/{id}:notify"}
```

`verb` is the route of the verb definition whose frame called `publish`, as the host renders it
from the registry (`HostState.route_pattern`, the form ADR-0100 D6 already uses in the operator
log). It is never the concrete route the frame was invoked on (`HostState.verb`), which would name
the bound object, and that object may be one the topic's readers cannot read. Under composition it
is the frame that called `publish`, not the root. It travels as a JSON string, serialized as D3
requires, so a `"` or `\` in the pattern cannot add members to `$publisher`.

The attestation names code, not people. It carries no subject, no verb owner and no delegation
actor. The reason is that attesting the code is enough: a consumer that trusts the verb at
`widget/{id}:notify` can trust whatever that verb puts in its payload, including the caller's
identity if the verb chooses to read it from the `identity` capability and include it. Adding the
caller's subject would take that choice away from the verb's author. A verb that collects
anonymous feedback from signed-in users and publishes "new feedback" to a moderators' topic would
start naming each submitter to the moderators. The owner of a definition is fixed (ADR-0111) and is
visible to anyone who may read the verb, so it adds nothing a reader entitled to it cannot look up.

A client tells server events from verb events by `$publisher.kind`. For the four reserved names,
the name alone already says so (D1).

What a reader gains: the deployed pattern of each verb that publishes to a topic it can read. That
is new information when the verb is private (ADR-0108 hides private verbs from discovery). It is
disclosed by the verb's own act of publishing there, so the verb's author controls it: code that
must stay unnamed does not publish to topics others read. Consequences repeats this for authors.

### D5 — Where `$publisher` travels

It is part of the event's data, so it goes wherever the data goes, with no new field on any
transport:

- **SSE frames.** Every frame's `data` is the stamped object. The `gap` frame changes from
  `data: <n>` to `data: {"$publisher":{"kind":"host"},"missed":<n>}`.
- **Subscription delivery.** The host-built input `{event, topic, data, seq, subscription}` keeps
  its shape; `data` is the stamped event text. No top-level `publisher` member is added, since it
  would repeat what `data` holds.
- **Transports.** The worker's captured `(topic, name, data)` triples, the PostgreSQL `event_log`
  row (its `NOTIFY` carries only the row's seq, and the LISTEN loop reads the row back), the LISTEN
  loop's `publish_local`, and the durable `@events/log` all carry `data` as text today and carry the
  stamped text unchanged. No migration, no wire change, and no
  new `Event` field. The stamping happens once, in the process that runs `publish`: the worker,
  under `RESTACT_ISOLATION=process`, which is trusted host code, and its parent republishes the
  stamped text as it receives it. Both executor backends and all three stores therefore carry
  identical bytes.

Events retained from before the upgrade (a durable log, an `event_log` row) have no `$publisher`.
The SSE writer does not invent one. A client treats a frame without `$publisher` as unattested.
There are no deployments, so no migration rewrites them.

### D6 — What `$publisher` does not attest

- **The lifecycle hook payload is unchanged.** It stays `{event, object, subject, actor?}` with no
  `$publisher`. A hook is a verb any principal with execute on it can call directly with any
  input, so a host-attested-looking member in hook input would be forgeable and misleading.
  ADR-0039's rule stands: the hook payload is information, never a trust signal. Today
  `on_object_write` and `on_object_delete` build one payload value for both the bus and the hook,
  so the implementation adds `$publisher` to the bus copy only (test 9 pins it).
- **A subscription target's input is forgeable the same way.** The `data` it receives carries a
  real `$publisher` when the host delivers it, but a caller who may execute the target can invoke
  it with a fabricated `data`. The attestation reaches the target intact only when the target's
  execute policy keeps other callers out; ADR-0108's owner-only default does that. ADR-0045's
  "informational, granting nothing" stands, and the draft says so.

### D7 — `invalidate` is the anchor idiom's name

The presentation clients need a name a verb may publish to say "re-render". This ADR adds
`invalidate` to the invalidation set of `page.subscribe` (catalog registry, `page` node; an
amendment of the v0.3 field dated 2026-10-18, following the `cell.settings` precedent) and
rewrites the presentation draft's authoring guidance to publish `invalidate` on the anchor topic.
A client re-invokes the current view on `onCreate`, `onChange`, `onDelete`, `gap` or `invalidate`,
and still interprets nothing else about the event.

Rejected: re-invoking on any event (alternative O), and reusing a lifecycle name (ruled out by D1).
Rulings, item 2 settles the name and the catalog amendment.

stackumi migrates before the host refuses `onChange` from a verb (Implementation plan, brief 0).
Its client can add `invalidate` to the names it listens for and its verbs can switch names against
the current host, which accepts both, so the migration needs no flag day.

What an attacker gains: a verb can make a page holding a subscription to a readable topic re-fetch
its view, as it can today with `onChange`. The view is re-fetched under the viewer's own authority,
so the attacker gains no data, and the client's debounce bounds the rate.

### D8 — A hook its registrant cannot read is skipped

`fire_hook` gains a read gate. After the ADR-0111 pause check and the ADR-0109 stamp check, and
before the depth and quota checks, it evaluates whether the hook's registrant may read the object:

- **The principal** is `registrant_principal(dv.policy.owner)`, the same subject-only principal
  the hook would run as. It is never the writer. It is never the identity of a writing verb that
  runs as its owner. It is never the hook verb's own `runs_as` setting, which does not change how a
  hook runs. A registrant who could read the object only through a role, group, scope or claim is
  refused, as a direct `get-at` by the hook would be.
- **`onCreate` and `onChange`:** `ctx.object_directly_readable(object_path, &registrant)`, the
  same predicate `event_read_gate` uses for SSE and subscriptions, against the store as the write
  left it. It is evaluated after the commit and outside the write lock; a concurrent write between
  the two is resolved by whichever state the gate reads (the ADR-0083 tolerance).
- **`onDelete`:** `ctx.effective_object_policy(object_path, &pre_delete_attrs).allows_read(&registrant)`
  over the snapshot `object_delete` captured under the delete's lock. That is the object's own
  policy if it had one, else its governing anchor read live, exactly as a `GET` an instant earlier
  would have been gated, and exactly as ADR-0083 gates a subtree `onDelete`. An empty snapshot
  cannot come from a committed delete (the store treats an attribute-less object as absent) and is
  refused as `not-readable` if it ever appears, as `event_read_gate` does. A policy changed earlier
  in the same request is already in the snapshot, because the snapshot is the last committed state.

A refused hook is **skipped**:

- not invoked, and resolution does not continue to a hook further up the ancestry (that would hand
  the event to a different registrant; ADR-0111 D4 rules the same way for a paused hook);
- final: no retry, no queue;
- not charged: no quota debit, and the hook depth counter is not raised;
- invisible to the registrant;
- logged once, as an operator record that names the hook, not the object:

```text
tracing::warn!(target: TARGET_GUEST_WASM,
  "[hook {def_route}] not fired: registrant '{owner}' cannot read the object, reason={reason}")
```

`def_route` is the definition pattern `resolve_def` returned joined to the hook name (for example
`widget/{id}:onChange`), escaped with `escape_field`; `owner` is escaped as on the over-quota line;
`reason` is `not-readable`, the value `event_read_gate` uses; the hook path always has a
snapshot, so `event_read_gate`'s other value, `no-pre-delete-snapshot`, cannot arise there. The
line never carries the payload, the writer's subject or the actor, and names the hook by its
definition rather than by the written object, following ADR-0110 D3's log line. (A hook defined
on one concrete path has that path as its definition; its owner chose it, so naming it discloses
nothing to anyone.) The existing paused, stamp, depth and quota lines keep their current text.

The gate sits in `fire_hook`, which every hook firing goes through, so it covers data-plane
`PUT`/`DELETE`, accessor-mediated writes (they write through `object.set`), the object capability's
`set`/`set-at`, the atomic commit's Phase C (`persist_atomic` fires `on_object_write` per changed
object after the commit, and each object is gated on its own), and secrets-mount writes. On the
process backend, data-plane hooks fire in the parent and capability-write hooks in the worker; both
evaluate the same predicate against the same store.

The draft's MUST ("invoke that object's matching hook if one resolves") becomes "if one resolves
and its registrant may read the object". The ruling includes that relaxation.

Edge cases, stated so tests can pin them:

- An owner whose own `$policy` read list leaves them out has their own hook skipped, because their
  `GET` is refused too.
- A write that narrows read so the registrant loses it skips `onChange`; a write that opens read
  fires it.
- On an open server, objects without a `$policy` default to `read: public`, so every hook still
  fires. The gate only changes outcomes where a policy excludes the registrant.

What an attacker gains: nothing. The gate only removes invocations. An attacker who deploys a hook
on an ancestor (the ADR-0118 squat) now receives events only for objects it could already read,
which is what an SSE subscription on those objects would give it.

### D9 — Attenuation never escapes a `deny` rule, everywhere

The clause ADR-0110 D2 put into Events draft §Verb subscriptions moves to §Authorization as one rule for every
authority the draft synthesizes by dropping a principal's roles, groups, scopes and claims:
server-initiated invocation under a registrant (subscriptions, schedules), lifecycle hooks,
runs-as-owner verbs and path-scoped sub-tokens. On a server that accepts `deny` rules, a `deny`
whose matcher depends on a role, group, scope or claim matches every such attenuated principal,
wherever it is evaluated, including the read gates of Events draft §Verb subscriptions and D8. §Verb
subscriptions keeps a one-sentence cross-reference. Delegated tokens are not in the list: their
bounds are added denials, not stripped attributes. The reference host is deny-free, so this changes
no code and has no test; restact#221 tracks deny support.

### D10 — No new feature token

The behaviour changes in place under the existing tokens: D1 to D5 under `event-subscriptions`,
D8 under `lifecycle-hooks`, D7 under the catalog's `page.subscribe`. There is no switch and no
environment variable. With `RESTACT_DISABLE_EVENTS` set, `publish` still refuses what D1 to D3
refuse (D3's order) and then publishes nothing, and there is no stream to stamp.
`RESTACT_LIFECYCLE_HOOKS=off` already silences every hook, so D8 has nothing to gate.

This departs from the feature-token registry's rule that a contract changing incompatibly takes a
new token. That rule protects deployed clients and other servers. The draft is at -00, the
reference host is the only implementation, and there are no deployments, so no compatibility
tokens or shims are added. The registry rows for `event-subscriptions` and `lifecycle-hooks` are
updated to describe the new contract, and this ADR records the departure (Rulings, item 3).

## Rulings

The acceptance on 2026-10-18 settled the five points the draft left open (recorded on PR #410 and
stackumi/restact-specs#13):

1. `gap` is reserved along with the three lifecycle names (D1).
2. `invalidate` is the anchor idiom's name, and the catalog registry's `page.subscribe` row is
   amended to add it (D7).
3. No new feature token, although the registry's rule asks for one (D10).
4. Event data is empty or a JSON object with no top-level `$` member (D3).
5. The comment-only `wit/event.wit` edit is approved and lands with brief 2 (Channel reach).

## Alternatives considered

- **A. Require write on the topic to publish** (#311 option (a)). Rejected: it breaks
  applications where readers publish.
- **B. An envelope, `data: {"publisher": …, "data": …}`.** It nests every payload one level down,
  breaking the payload `object` member that `targeted-invalidation` makes normative and every
  consumer that reads the payload directly, and it double-encodes non-object payloads. D3's member
  leaves existing readers working.
- **C. A separate SSE field line (`publisher: …`).** `EventSource` drops unknown fields, so no
  browser could read it.
- **D. A comment line, or folding the publisher into `id`.** Comments are invisible to the page,
  and `id` is the replay cursor.
- **E. A plain `publisher` member in the payload.** It collides with applications that already use
  a `publisher` key (a library catalogue, say). The `$` prefix is the system-field convention
  objects already follow.
- **F. Re-serialize the verb's payload with the member added.** Simpler code, but it loses integer
  precision above 2^53 and reorders members. D3 inserts text instead.
- **G. Carry the invoking subject, the verb owner or the actor.** It takes the disclosure decision
  away from the verb's author (D4's anonymous-feedback case) and adds nothing a consumer that
  trusts the code cannot get from the code.
- **H. Carry the concrete invoked route.** It names the bound object to readers of a different
  topic.
- **I. Reserve every `on*` name.** The server publishes three; applications use names like
  `onEnter` as domain events (the draft's own example), and the verb-name reservation of `on*` is
  about hooks, not events.
- **J. Stamp object payloads only and leave other payloads opaque.** Consumers could never rely on
  the member being there. Requiring an object is the smaller cost; the only non-object publishers
  found are host unit tests.
- **K. A typed `publisher` field on `Event`, a `publisher` column in `event_log` (migration 0007)
  and a four-element worker tuple.** That was the first draft of this ADR. It changes three
  transports and the durable format so that the SSE writer can merge the member at framing time,
  once per subscriber. Putting it in `data` once, at publish, needs none of that.
- **L. A new token (`event-publisher`, `lifecycle-hooks-read-gate`).** See D10.
- **M. Gate the hook on the writer, or on "readable before or after the write".** The writer's
  authority is not what reaches the registrant. Admitting a registrant who could read only the old
  state would tell it about a change it cannot see.
- **N. On a skip, fall through to the next hook up the ancestry.** It hands the event to a
  different registrant and unmasks an ancestor's hook, which ADR-0111 D4 rejects for paused hooks.
- **O. Re-invoke a presentation view on any event.** A chatty topic would re-fetch views on every
  domain event, and the catalog's invalidation set is a closed list by design.
- **P. Leave the check to the hook (a hook can `get-at` and stop).** The payload has already told
  it the path, the time and the writer by then.

## Consequences

- **Breaking for verbs.** A verb that publishes `onCreate`, `onChange`, `onDelete` or `gap` gets
  403. A verb that publishes non-JSON, non-object data or a top-level `$` member gets `invalid-input` (422). Known
  callers: stackumi's anchor publishes, about 85 (brief 0). No shipped verb
  or example in this repository does either, and the Rust SDK cheat-sheet's example already passes
  an object. Three host tests publish `onChange` from a JavaScript guest
  (`host/tests/adr0100_c9_table.rs`, and `adr0100_c9_review1.rs` twice); brief 2 renames them.
- **Breaking for SSE clients that parse `gap` data as a number.** It becomes an object with
  `missed`. stackumi's client listens for the name and does not parse the count.
- **Breaking for hook authors** whose hooks fire on objects they cannot read. Those hooks stop
  firing. The draft already told hook authors that firing is best-effort.
- **Cost.** One JSON parse of each verb-published payload (bounded by the verb's memory limit). One
  attributes read plus the anchor walk for each hook that resolves; writes with no hook pay
  nothing. About 30 to 60 more bytes on every frame and every retained event.
- **For verb authors.** A verb that publishes to a topic others read tells them its deployed route.
  The authoring docs say so next to `publish`.
- **ADR-0110.** The forged snapshot-less `onDelete` of residual 3 is no longer possible (D1). Residuals
  4, 5 and 7 are answered by D8, D1 to D5, and D9. Its D2 deny clause now lives in §Authorization.
- **ADR-0118.** The hook consumer in its table is limited to readable descendants by D8, whatever
  happens to the ancestor guard.

## Channel reach

Host-side, and identical on every channel: the HTTP API (SSE frames, the 422/403 a verb's publish
surfaces as), the restact-mcp bridge (it passes Problem Details through and does not consume SSE) and
the `plugins/` skills. Edits:

- `docs/http-api.md` §Event streams: `$publisher`, the `gap` data shape, the reserved names.
- `docs/building-applications.md`'s `publish` row, `mcp/src/guide/authoring-js.md`'s `publish` row,
  the builder `sdk-cheatsheet.md`, `restact-rust-verb-sdk/SKILL.md`, and the native `publish` row
  of `plugins/restact-builder/skills/restact-embed-host/references/hostbuilder.md`: data is empty
  or a JSON object, four names are refused, the route is disclosed.
- The client `listing-and-sse.md` and `schedules-subscriptions.md` cheat-sheets: `$publisher`, the
  `gap` shape, and that a delivered `data.$publisher` is only as trustworthy as the target's execute
  policy.
- `docs/configuration.md`'s `RESTACT_LIFECYCLE_HOOKS` row and the lifecycle-hook text in the
  `restact-schedules-events` skill: a hook is skipped when its owner cannot read the object.
- `wit/event.wit`: a comment-only change to `publish`'s doc comment (the data rule, the refused
  names, the name rule). `world.wit` is untouched. This `wit/` edit is approved (Rulings, item 5);
  it lands with brief 2.

## Residual risk

1. **A subscription target can still be fed a forged `data`** by anyone who may execute it (D6).
   ADR-0108's private default closes it for new verbs; a target made public opens it again.
2. **The hook gate reads state after the commit, outside the lock.** A policy change racing the
   write can let a hook fire on a state the registrant could read a moment later, or skip one it
   could have read. Both outcomes match what an SSE subscriber racing the same write sees.
3. **Unstamped retained events.** Events stored before the upgrade frame without `$publisher` until
   the ring, the durable log or `RESTACT_PG_EVENT_LOG_CAP` drops them.
4. **A verb can still flood a readable topic with `invalidate`** or any other name. That is the
   ruling's trade (option (a) not taken); the per-invocation limits and quota bound it, as today.
5. **D9 is text only** until the reference host accepts `deny` rules (restact#221).

## Draft and registry text

stackumi/restact-specs#13 carries the exact text. In summary:

- §Events, the lifecycle-hooks bullet: "invoke that object's matching hook if one resolves" gains
  "and its registrant may read the object", and new sentences in the same bullet state D8's gate,
  the skip and the log rule.
- §Publishing events: payload rule (empty or a JSON object, no top-level `$` member), the name rule,
  the four server names, and `$publisher` with its two shapes and what it does not attest.
- §Delivering events to clients (SSE): every frame's `data` carries `$publisher`; the gap signal is
  an event named `gap` whose data carries `$publisher` and MAY carry `missed`.
- §Authorization: the draft-wide deny-attenuation rule (D9).
- §Verb subscriptions: the deny paragraph becomes a cross-reference; the delivered input carries
  the event's data with its `$publisher`, informational only.
- §Security Considerations: a "Forged events" entry.
- The WIT appendix's `event` line: the data rule.
- `registries/feature-tokens.md`: the `lifecycle-hooks` and `event-subscriptions` rows describe the
  new contract; the `verb-subscriptions-read-gate` row points its deny sentence at §Authorization.
- The presentation draft and `registries/ui-catalog-nodes.md` `page.subscribe`: `invalidate` (D7).
- `concepts.md` §6: one sentence on the hook gate and `$publisher`.

## Tests

Every behaviour below runs on both executor backends. Rows marked "stores" also run on Mem, Fs and
PostgreSQL.

Cargo (host):

1. Each of `onCreate`, `onChange`, `onDelete`, `gap` from an action is refused `forbidden`;
   `OnChange` and `onEnter` are published.
2. Refusal order: a function publishing `onChange` gets `forbidden-side-effect`; an ungranted
   action publishing `onChange` gets `forbidden` from step 1; an unaddressable topic with a
   reserved name gets `invalid-input`.
3. Names: empty, `a\nb`, `a\rb`, NUL, DEL and 129 bytes are refused `invalid-input`; 128 bytes is
   accepted.
4. Steps 4 to 6 refuse with `RESTACT_DISABLE_EVENTS` set.
5. Data: `""` and `{}` publish `{"$publisher":…}`; ` {}`, `{ }` and `{\n}` publish exactly one
   member and no comma; ` {"a":1}` publishes `$publisher` then `"a":1`; `[]`, `"x"`, `1`, `null`,
   `hi` and `{} x` are
   refused; `{"$publisher":1}`, `{"$x":1}` and `{"\u0024publisher":1}` are refused;
   `{"a":{"$publisher":1}}` passes unchanged.
6. Byte preservation: `{"z":1,"n":12345678901234567890,"a":2}` keeps its member order and the
   integer's digits after stamping.
7. A bound verb invoked as `widget/42:notify` stamps `"verb":"widget/{id}:notify"`; a composed
   callee stamps its own pattern; a `runs_as=owner` verb stamps the same shape. A verb deployed at
   a pattern whose object path contains `"` and `\` (for example `a\","kind":"host","x":"` with
   verb `notify`) stamps data that parses with exactly one `kind`, equal to `"verb"`, and a `verb`
   member equal to the pattern.
8. A native verb's publish is refused and stamped by the same rules.
9. Auto-published `onCreate`/`onChange`/`onDelete` data and the checkpoint events carry
   `{"kind":"host"}` beside their existing members, and the lifecycle hook fired by the same write
   receives an input with no `$publisher` member (D6).
10. `event_to_sse` and `event_to_sse_no_id` through the real body encoder: stamped data unchanged;
    the `gap` frame's data; an unframeable stored name skipped without a panic (restact#408).
11. A worker-captured event republished by the parent keeps its data byte-for-byte.
12. Stores: an `event_log` row and the durable `@events/log` round-trip the stamped data across a
    restart.
13. Hook gate, `onChange`: object `$policy` read `["sub:alice"]`, hook owner bob: the hook does not
    run, and one `warn` line has the definition route, `bob` and `reason=not-readable` and contains
    neither the concrete path nor the writer's subject.
14. `onCreate` with the same policy is skipped; with no `$policy` it fires.
15. `onDelete`: a snapshot that denies the registrant skips; one that admits fires; an empty
    snapshot skips with `reason=not-readable`.
16. No fall-through: with hooks on `org/{id}` (owner bob, refused) and an ancestor definition
    owned by alice who can read, nothing runs.
17. The principal is the registrant: the writer can read and the registrant cannot (skip); the
    writer is a `runs_as=owner` verb whose owner can read (skip); the registrant reads only through
    a role carried in its token (skip).
18. Every write path is gated: bound `object.set`, foreign `set-at`, the atomic commit's Phase C
    under `RESTACT_CONSISTENCY=atomic-invocation`, and an accessor-mediated write.
19. A skip debits no quota and leaves the hook depth where it was.
20. A paused hook on an unreadable object logs the paused line, not the read-gate line.

Black-box:

21. `scripts/lifecycle-test.sh` gains an HS256 leg (alice and bob, both backends): bob's hook on
    alice's object with `$policy` read `["owner"]` leaves bob's log untouched on create, change and
    delete; on an object without `$policy` it records all three; the host's stderr has the
    `not-readable` line and not the object's path. The isolation leg repeats it through a verb's
    capability write.
22. `scripts/schedule-test.sh`: a verb publishing `onChange` onto a subscribed topic gets 403 and
    the target is never invoked; a verb publishing `ping` delivers `data` whose `$publisher` is
    `{"kind":"verb","verb":<pattern>}`; a data-plane `PUT` delivers `{"kind":"host"}`.
23. `scripts/spike-smoke.sh`, a new events section: SSE frames carry `$publisher` for a `PUT` and a
    verb publish; a forged `onDelete` and a name with a newline are refused.
24. Conformance (needs a frame-reading SSE helper in `conformance/src/client.rs` that returns the
    first N frames or stops at a deadline): OPT/EVENT-RESERVED-NAMES, OPT/EVENT-NAME-RULE and
    OPT/EVENT-PAYLOAD-OBJECT, gated on `event-subscriptions` and a script runtime;
    OPT/EVENT-PUBLISHER-SSE, gated on `event-subscriptions`; REG/SUBSCRIPTION-PUBLISHER, gated on
    `verb-subscriptions`; OPT/HOOK-READ-GATE, gated on `lifecycle-hooks` and
    `RESTACT_TOKEN_ALICE`/`BOB`.

## Implementation plan (dispatchable briefs; each starts with a failing-tests step)

Each brief is test-engineer first, then the implementer, then code-reviewer, on both backends.

0. **stackumi, before brief 2 merges.** Add `invalidate` to the client's
   `EVENT_NAMES` (`client/src/subscribe.ts`), switch every verb's anchor `publish(…, "onChange", …)`
   to `invalidate`, and update `docs/cookbook.md` and `docs/catalog-patterns.md`. It works against
   today's host, so it can land first.
1. **restact#408** (host-engineer; `wasm_exec.rs`, `lib.rs`). The D2 name rule at publish and the
   total SSE writers. Tests 3 and 10's unframeable case. Independent of the other briefs.
2. **Publish integrity** (host-engineer; `wasm_exec.rs`, `wasm_exec/native.rs`, `events.rs`,
   `lib.rs`, `checkpoint.rs`). D1, D3, D4 and D5: the checks in D3's order, the stamp, the host
   publishers' `$publisher`, the `gap` frame, and the `wit/event.wit` comment. It also renames the
   three guest `onChange` publishes in `host/tests/adr0100_c9_table.rs` and
   `adr0100_c9_review1.rs` to an unreserved name. Tests 1 to 12, 22 and 23. Waits for brief 0.
3. **Hook read gate** (host-engineer; `wasm_exec.rs`). D8. Tests 13 to 21. Independent of brief 2.
4. **Conformance** (test-engineer, then host-engineer for `conformance/`). The SSE frame helper
   and test 24's checks, after briefs 2 and 3.
5. **Docs and the standard** (docs-keeper). Channel reach edits; the restact-specs PR merges with
   or before brief 2.

## Implementation notes (2026-10-27)

The byte bounds on published events (restact#645) settled these points in D3's list of limits:

- **Per event.** The stored data, `$publisher` stamp included, is at most `RESTACT_EVENT_MAX_DATA_BYTES`
  (64 KiB); the topic is at most 1024 bytes. Over either, nothing is stored or broadcast: `413
  object-too-large` for the data, `invalid-input` for the topic.
- **Per invocation.** One verb call and every lifecycle hook its writes fire share one published total,
  capped at `RESTACT_EVENT_RING_MAX_BYTES`, on both executor backends.
- **Memory.** Each topic's ring holds at most 256 events and `RESTACT_EVENT_RING_MAX_BYTES`. A global
  budget, `RESTACT_EVENT_TOTAL_MAX_BYTES` (64 MiB), covers every ring and charges each topic a fixed
  amount besides its events, so the number of topics is bounded too. A topic's broadcast channels are
  created on first subscribe; their memory is counted but never evicted, and is bounded by
  `RESTACT_MAX_SSE_STREAMS`.
- **Eviction** runs in arrival order across topics, not by seq. A topic left empty with no subscriber is
  dropped. The bus keeps a watermark of the highest seq lost with a dropped topic, and a topic created
  later inherits it, so a resume behind it gets a `gap` on every backend. On PostgreSQL the event log is
  bounded by rows (`RESTACT_PG_EVENT_LOG_CAP`), not bytes; a subscribe replays at most the newest 256
  events within the ring budget.
- **Process isolation.** The parent does not trust the worker's checks. It holds a verb's events to the
  verb caps (name, reserved names, topic length, data cap, invocation total). The events a worker
  publishes unmarked are the host's lifecycle events; the parent forwards only `onCreate` and `onChange`
  among them, each within the data cap plus its topic, and all together within the across-topic budget.
  The worker's error detail is cut to a fixed size, and its stdout is read up to a limit derived from the
  verb memory ceiling and these caps. A reply over the limit is a failed worker, and the root verb is
  charged its whole fuel limit; a kill is charged that limit plus the forfeits the worker reported (ADR-0180, amendment 2026-12-08).

## References

restact#311, restact#307, restact#310, restact#408, restact#308, restact#292, restact#221.
ADR-0011, ADR-0039, ADR-0045, ADR-0066, ADR-0083, ADR-0100, ADR-0108, ADR-0109, ADR-0110, ADR-0111,
ADR-0116, ADR-0118. Events draft §Events, Triggers, and Scheduling, §Publishing events, §Delivering events to clients (SSE), §Verb
subscriptions; Delegation draft §Path-scoped sub-tokens; draft §Authorization, §Execution identity; Events draft §Security
Considerations; the presentation draft §Relationship to other REST:ACT features;
`registries/feature-tokens.md`; `registries/ui-catalog-nodes.md` (`page`). WHATWG HTML
§Server-sent events (the `EventSource` field rules).
