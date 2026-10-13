# ADR-0111 — Ownership is fixed; an operator-only `admin-reown` recovers it (feature `admin-reown`)

- Status: accepted
- Date: 2026-10-08
- Amends: [ADR-0034](0034-object-ownership-transfer-and-raw-policy.md) (decision 1 withdrawn:
  `$owner` is no longer client-assignable; decision 2, the raw policy view, is unchanged);
  [ADR-0044](0044-runs-as-owner.md) (the "Verb-ownership transfer transfers the authority"
  consequence is withdrawn); [ADR-0060](0060-verb-redeploy-write-acl.md) (the policy body's `owner`
  member can no longer reassign the owner; D3, policy and deletion are `manage`, is unchanged);
  [ADR-0109](0109-delegated-tokens.md) (D7's "or transfers it", honest limits 1 and 18, and
  Questions item 10 describe a transfer that no longer exists; their text is edited when the
  delegation stack rebases onto this change, see D8)
- Feature token: `admin-reown` (new, optional). It is advertised only when `RESTACT_ADMIN_REOWN`
  configures the route. The removal of transfer takes no token (D6)
- Env flag: `RESTACT_ADMIN_REOWN` (new). Off by default; accepts `sub:` matchers only
- Record shape: `DeploymentRecord` gains `paused: bool` (serde default `false`, skipped when
  `false`). An older record reads as unpaused. The filesystem `deployments` JSON and the PostgreSQL
  `deployments.record` JSONB column need no schema change and no migration
- Driven by: [restact#254](https://github.com/stackumi/restact/issues/254). Nathan proposed
  removing transfer outright (2026-10-07). Chris approved on 2026-10-08:

  > **Decision (Chris approved, 2026-10-08): option 1.** This follows Nathan's direction to remove
  > transfer, plus one narrow recovery path.
  > 1. **Ownership transfer is removed for every caller.** A verb's `PUT …:verb/policy` may no
  >    longer change `owner`. An object write may no longer change `$owner`. Re-sending the
  >    *current* owner stays a no-op (not a 400), so a GET-then-PUT keeps working.
  > 2. **An operator-only `admin-reown` is added.** It is gated like `/admin/reset`: an operator
  >    subject listed in config, never a sub-token or a delegated token. It reassigns ownership of
  >    what it names. It also turns off `runs_as=owner` and pauses hooks on what it moves, so the
  >    new owner must opt back in with their own credential.
  > 3. **This is a REST/ACT standard change.** It ships with the spec text and an ADR; conformance
  >   cases on both executor backends; host tests on both store backends; regression tests for the
  >   three sequences on this thread.

## Context

### The defect

A verb's owner can hand it to another principal with `PUT …:verb/policy {"owner":"<other>"}`. The
only check is that the caller is the *current* owner (`Action::Manage`). A lifecycle hook and a
`runs_as=owner` verb both run as whoever the policy names at the time they run
(`registrant_principal(dv.policy.owner)`). So once the write lands, the recipient's authority backs
code the giver wrote, and the giver triggers it with their own ordinary bearer. The recipient never
asked for the code, never reviewed it, and is never told. #254 reproduces both shapes on an
unmodified host:

- **Variant A (`runs_as=owner`).** Bob deploys a public action with `runs_as=owner` that writes
  Alice's owner-only object, then `PUT …/policy {"owner":"alice"}` (204), then invokes it with his
  own bearer (200). Alice's object now holds Bob's data.
- **Variant B (lifecycle hook).** Bob deploys `bobw/{id}:onCreate`, gives it to Alice the same way,
  then creates `bobw/2`. The hook runs as Alice and writes her object.

The object plane has the same mechanism (ADR-0034's `$owner` transfer) with a smaller reach,
because no code runs as an object's owner. It still lets a principal push an object onto someone
who never asked for it, or lock an object by naming a subject that never authenticates.

ADR-0044 accepted "verb-ownership transfer transfers the authority" as inherent. It considered an
owner giving away its *own* authority, not the giver's code being pushed onto a recipient. That
contradicts the draft's own rule: "the opt-in MUST be made by the owner at deploy (it is the
owner's authority being lent to the code)".

### Two more sequences on the same mechanism

- **P2, stamp laundering (ADR-0109 U2, not yet merged).** Under Alice's write grant, Bob's agent
  deploys a `runs_as=owner` action on Alice's object, and the host stamps it
  `elevatedUnderGrant`. The agent gives the verb to Bob, Bob re-saves it (the owner's re-save clears
  the stamp), Bob gives it back to Alice, and Alice revokes the grant. The action now runs as Alice
  with no stamp. ADR-0109 D6 c holds only once transfer is gone.
- **The `client:` subject.** ADR-0109 D8 refuses any ordinary credential whose subject begins
  `client:`, but `PUT …/policy {"owner":"client:abc123"}` and `{"$owner":"client:abc123"}` both
  return 204. A `runs_as=owner` invoke then runs as `client:abc123`, and provenance reads that
  subject. Assigning a real user's subject is the broader form of the same problem.

### Why remove rather than gate

Nathan's direction (2026-10-07): "I'm not sure arbitrary assignment of ownership is a good idea
regardless … share and copy is a pattern I've seen used in other systems." Sharing (`$policy`, a
verb's `policy` actions, `sub:`/`role:` matchers) lends access without moving the owner identity,
and an ordinary object or verb can be copied.

### What removal would freeze (Chris, 2026-10-07)

With no transfer, nothing owned can change hands, and the host has no other way to recover it.
On `main` (964d23e), "owner" is the only key to:

- deleting a verb and replacing its policy (`Action::Manage`, ADR-0060 D3), which no `$policy`
  entry can grant;
- replacing a lifecycle hook's code (ADR-0109 D6 c, already on `main`) and setting or keeping
  `runs_as=owner` or the invoker grant (ADR-0044, ADR-0084);
- deploying under a root on a strict-binding host (the deepest existing ancestor's `$owner`,
  ADR-0030);
- an object's own `$policy`, its `?meta=policy` read, a governed descendant's `$policy` (the
  anchor's owner, ADR-0062), and `DELETE` and undeclared members under the default policy.

The only operator override was `POST /admin/reset`, which wipes the whole host. If an owner leaves
(an account removed, an agent identity retired, an IdP subject that changes), their verbs and roots
freeze, including an elevated hook that keeps running as them and that no one can switch off.
Copying does not help a path-bound resource: a hook at `ws/acme/pages` cannot be copied onto
`ws/acme/pages`.

## Decision

### D1 — Ownership is fixed, on both planes

**Object plane.** A data-plane write carrying `$owner` is admitted only when both hold:

1. the caller is the object's current effective owner (the stored `$owner`, or `anonymous` when
   none is stored). This is the gate `main` already applies; and
2. the value, after the existing trim, **equals that current effective owner**.

Every other `$owner` member is refused `403` `forbidden` and the write changes nothing. The checks
run in that order, so a non-owner gets the same refusal as on `main` whatever value it sends, and
learns nothing new about who the owner is. The existing `400` `invalid-input` for an empty or
non-string `$owner` is unchanged and comes first, as it does today.

Consequences of the rule as stated:

- An authenticated caller's creating write that carries `$owner` stays `403`, as on `main`: the
  effective owner of an absent object is `anonymous`.
- On a host that admits anonymous writes, an anonymous creating write may still carry
  `"$owner":"anonymous"` (a no-op), but **no longer** `"$owner":"alice"`. That closes the one place
  an unauthenticated caller could assign ownership.
- On a secrets mount, a `value`-bearing `PUT` already refuses every `$`-member (`400`,
  ADR-0087). A `PUT` there without `value` takes the ordinary path and this rule.
- Verbs still cannot write `$owner`: `object.set`/`set-at` refuse every reserved name (ADR-0033).
- A bound `object.set` that **creates** an object records the frame principal as its owner, as
  `set-at` does for the same frame: the invoker, or the deployer under `runs_as=owner`.
- **No write records an owner on an existing ownerless object.** Ownerless legacy data stays
  ownerless whoever writes it, so a later writer can never claim it.
- An ownerless object's `$policy` and `$owner` writes are gated as if `anonymous` owned it: a
  named caller is refused unless the object's write policy admits the caller. Data-member writes to it keep their first-writer semantics
  (admitted, and they claim nothing).

**Verb plane.** `PUT …:verb/policy` keeps its `manage` gate (owner only, ADR-0060 D3) and its
`If-Match` handling. Once the body parses, its `owner` member is read like this:

| `owner` member | Result |
|---|---|
| absent | the owner is kept (as today) |
| a string exactly equal to the current owner | no-op; the rest of the body applies (GET-then-PUT keeps working) |
| a string that differs | `403` `forbidden`, and nothing in the body is applied |
| present but not a string (`null`, a number, an array, an object) | `400` `invalid-input` |

The last row is a **new tightening**. Today a non-string `owner` is silently ignored. A sender that
puts something unexpected in that member is told so, rather than having it dropped. Comparison is
exact: no trimming and no case folding, because `GET …/policy` returns the stored string.

Every other path already keeps the verb's owner: re-registration ("A replacement MUST NOT change the
verb's owner"), `PUT …/code`, `PUT …/props`, and rollback. Nothing else in the host writes a stored
verb's owner, except D3.

No new error code is minted, because `forbidden` already means "caller not authorized for the
action".

### D2 — Every owner-only path, and how each is recovered

The brief's requirement is that no owner-only path stays frozen or open. Each row is recovered by
`admin-reown` (D3) unless it says otherwise.

| Owner-only path | Who holds it after this change | Recovered by `admin-reown`? |
|---|---|---|
| `PUT …:verb/policy`, `DELETE …:verb/code` (`manage`, ADR-0060 D3) | the verb's owner | yes, the verb moves |
| Hook code replacement through `PUT …/code`, rollback and re-registration (ADR-0109 D6 c) | the hook's owner | yes. The hook arrives paused (D4) and the new owner resumes it by a code act |
| Setting or keeping `runs_as=owner` on a replacement (ADR-0044) | the verb's owner | yes. Reown clears it and the new owner re-opts in at re-registration |
| Setting or keeping the invoker grant (ADR-0084) | the verb's owner | yes. Reown clears it (D3) |
| Deploying under a root on a strict-binding host (ancestor `$owner`, ADR-0030) | the ancestor's owner | yes, the ancestor object moves |
| An object's `$policy` write and `?meta=policy` read (manage authority, ADR-0031/0034) | the object's owner, plus whomever its `write` policy admits | yes |
| A governed descendant's `$policy` (the anchor's owner, ADR-0062) | the anchor's owner | yes, the anchor moves |
| `DELETE` and undeclared members under the default policy; the per-property `owner` matcher | the object's owner | yes |
| A `DELETE` cascade that meets a verb owned by someone else (ADR-0030) | both owners | yes, when both are moved |
| Schedules and subscriptions (registrant-owned, ADR-0045) | the registrant | **no.** They keep firing as the registrant (D5, residual risk 2) |
| Secret-mount slots (ADR-0087) | the slot's owner | **no.** Skipped and reported (D5, residual risk 3) |
| Grants and sub-tokens (ADR-0109, ADR-0092) | the subject | **no.** They are the subject's own credentials; they expire (D5) |
| The whole host | the operator | `POST /admin/reset` remains the last resort |

Nothing becomes newly *open*. The removal only takes away a write, and reown is a new route behind
a new, off-by-default gate.

### D3 — `POST /admin/reown`, the operator recovery path

**Configuration.** `RESTACT_ADMIN_REOWN` is a comma-separated list of **`sub:<id>` matchers only**.
The route is on only when all of these hold:

- the value is non-empty;
- every token is a `sub:` matcher;
- none of them is `sub:anonymous`;
- authentication is configured (`auth_configured()`).

Anything else leaves the route off and prints a boot `warning:` line. That includes `public`,
`role:`, `group:`, `scope:`, `claim:`, `owner`, `prop:`, an unparseable token, or no authentication
on the host. An open host has one identity, so there is nothing to recover. The boot line follows
the reset and checkpoint lines: `admin reown: on for [sub:…] (POST /admin/reown, ADR-0111)` or
`admin reown: off (…)`.

**Gate order.** This mirrors `POST /admin/reset`:

1. off → `404`, `OPTIONS` included, before anything else, whatever the body size;
2. the 64 KiB body cap → `413`, checked **before authentication**, so an anonymous caller, an
   invalid credential and a non-operator all get `413` for an oversized body (the response is plain
   text, not problem+json; nothing leaks, because the `admin-reown` token is already public when the
   route is on);
3. authenticate (`authenticate_in_span`; an invalid credential is `401`);
4. a path-scoped sub-token → `403` (`sub_tokens::deny_unscoped`);
5. an anonymous `POST` → `401` (`deny_anonymous_mutation`);
6. a caller matching no configured `sub:` → `403` `forbidden`;
7. the body (below) → `400` `invalid-input` when invalid.

The route has its own body cap of 64 KiB, applied only when the route is on: off is `404` whatever
the body size, and on with a larger body is `413` (step 2). A `set_policy` that loses a race with a reown
answers `409` `conflict`, never `500`.

A delegated token cannot reach the handler on `main`, because the host does not authenticate
delegated tokens yet. When ADR-0109 U2 lands, the route joins that ADR's refused administrative
routes (`403` `delegation-bound` through its `deny_surface` check, between steps 4 and 5; see D8).

**Body.** It must be `Content-Type: application/json`; any other body is `400` `invalid-input`. The
reference host authenticates by bearer or trusted header, never by cookie, so this is not a CSRF
defense here. It keeps the route's input to one parser.

```json
{ "from": "<subject>", "to": "<subject>", "path": "<object path>",
  "subtree": false, "dryRun": false }
```

Each of these is `400` `invalid-input`, and nothing changes:

- an unknown member;
- `from` or `to` missing, not a string, empty after trimming, or containing an ASCII control
  character;
- `from` or `to` with leading or trailing whitespace (Unicode whitespace included): subjects are
  matched exactly, so such a value could only orphan what it moves;
- `from == to`;
- `to == "anonymous"`;
- `to` beginning `client:`. The reference host refuses this prefix unconditionally, because the
  draft reserves it for client actors. The draft requires the refusal on a server advertising
  `delegated-client-actors`;
- `path` missing, empty, or not a data-plane object path. Not a data-plane object path means: a
  leading `/`, a `/v1/` prefix, a `:` (a verb segment), an `@` reserved topic, `..` or an empty
  segment, or anything at or under `tokens/grants`/`tokens/exchange`;
- `subtree` or `dryRun` present but not a boolean.

`from: "anonymous"` is allowed. That is how an operator hands objects created while a host was
open to a real owner.

**Selection.** The rules are literal and owner-filtered:

- **Objects.** An object whose path equals `path`, or with `subtree: true` begins with `path + "/"`,
  **and** whose stored `$owner` equals `from`. An object with no stored `$owner` counts as
  `anonymous`.
- **Verbs.** A stored deployment whose route's object part (the text before the `:`) equals
  `path`, or with `subtree: true` begins with `path + "/"`, **and** whose policy owner equals
  `from`. A pattern route matches as written: `ws/acme/{id}:onCreate` is under `ws/acme`. Native
  (embedder-registered) verbs are not stored deployments and are never selected.
- Items owned by anyone else are not touched and not reported. Secret-mount objects are skipped and
  counted (D5).

**Per verb**, one deployment-record write inside ADR-0108 D11's per-verb critical section (the
`verb_key_locks` key that `POST /v1/modules` and every verb-management write take):

- `owner := to`;
- `runs_as_owner := false`;
- `invoker_grant := false`;
- `paused := true` when the verb's name is one the server fires as a lifecycle hook
  (`is_lifecycle_hook`: `onCreate`, `onChange`, `onDelete`).

Then the registry entry is re-indexed and `notify_registry_change(route)` runs, so PostgreSQL peers
reload it (ADR-0050). If the record write or the re-index fails after the write was attempted (a
store can commit and then error), the registry is reloaded from the store and peers are notified
before the error is returned. This is best-effort: the registry converges on the store through that
reload and the NOTIFY, and a retry then moves the verb. The
FsStore deployment writes are copy-on-write: a refused write leaves reads unchanged. The policy's actions are kept as they are. Deployment history is **not**
appended, and `deployedBy` keeps naming who deployed the code, so the new owner can see whose code
it is. Because every change to a verb is one record write, no verb is ever owned by `to` while
still running elevated or firing as a hook.

**Per object**, under the object's lock (`coordinator.with_locks`): reload, re-check
`$owner == from` (skipped silently if it changed), and write `$owner := to`. No data member changes.
No lifecycle hook fires and no event is published. `$owner` is not part of the representation, so
watchers have nothing to repaint, and firing hooks would run code on an operator act.

**Order and atomicity.** Verbs, then objects, each in sorted order, so responses and tests are
deterministic. Each item is atomic and **the call as a whole is not**. A store error part-way
returns `500` with the counts already done. A retry finishes the move, because the `from` filter
makes the call idempotent: an item already moved is no longer selected.

**`dryRun: true`** runs the same validation and selection, writes nothing, and returns the same
shape.

**Response `200`:**

```json
{ "from": "bob", "to": "carol", "path": "ws/acme", "subtree": true, "dryRun": false,
  "verbs": [ { "route": "ws/acme/{id}:onCreate", "runsAsCleared": false,
               "invokerCleared": false, "paused": true } ],
  "objects": 12,
  "skipped": { "secretSlots": 1 } }
```

**Audit.** Each non-dry-run call writes one operator-log line on `restact.mgmt`:
`warning: admin reown by '<operator>': '<from>' -> '<to>' at '<path>' (subtree=<b>): <v> verbs, <o>
objects, <s> secret slots skipped[ (stopped part-way)]`. The suffix is present when the call failed
part-way or the blocking work panicked (the panic is caught, audited, then resumed), and absent on a
completed call. The line is written from the blocking work itself, inside the request span, so it
is recorded (with its `http.server` ancestry, route `/admin/reown`) even if the client drops the
connection mid-call. Every caller-supplied field goes through
`egress::escape_field`. When ADR-0109 U3 lands, an object reown is a committed `$owner` mutation, so
its provenance `updated.subject` is the operator and it carries no `actor` (D8).

### D4 — `paused`: a hook that does not fire until its owner resumes it

`paused` is server state on a deployment. Only `admin-reown` sets it, and only on a lifecycle hook.

- **Firing.** When a paused hook resolves for a data-plane mutation, the server does not invoke it
  and logs `[hook <path>:<name>] not fired: paused by an operator reown; its owner resumes it by
  redeploying its code` on `restact.guest.wasm`, escaping the path. The skip is final, not
  redelivered. Resolution is **not** continued past a paused hook. If it were, pausing a hook would
  unmask an ancestor's hook and change whose code runs.
- **Everything else is unaffected.** A direct invocation of the hook verb runs as its caller; a
  schedule or subscription that targets it runs as its registrant; a composition call runs in the
  calling frame. Only the run under the owner's authority is withheld.
- **Visibility.** While paused, `GET …:verb/meta` carries `"paused": true` inside `verb`, beside
  ADR-0109's `boundVia`. It is a meta-only member, absent when false and not in discovery.
- **Resuming.** `paused` is cleared, in the same record write, by an **owner code act**:
  `PUT …:verb/code`, `POST …:verb/rollback`, or a re-registration through `POST /v1/modules`. For a
  hook, all three are already owner-only for every caller (ADR-0109 D6 c, on `main`). Redeploying
  the unchanged source is enough.
- **What does not resume it.** A `policy` write (even an unchanged re-save), a `props` write, and
  every other record rewrite carry `paused` forward unchanged. A GET-then-PUT of a policy, which a
  client may do for an unrelated sharing change, therefore never resumes a hook by accident. A
  newly created verb is never paused. A policy write at an instance path of a paused hook creates
  a shadow registration for that one instance; it is not a new verb, it inherits its definition's
  `paused`, and only an owner code act clears it.
- **`runs_as=owner` and the invoker grant** are re-enabled only as they were first enabled: by the
  owner re-registering with `runs_as=owner` or `invoker=1`. A code `PUT` keeps both as they are
  (false after a reown).

### D5 — What reown does not move

- **Schedules and subscriptions** stay with their registrant and keep firing as the registrant
  (ADR-0045). Moving them would make `to`'s authority back standing work that `from` set up, which
  is the #254 hazard again. A departed registrant's firings can be stopped by reowning the *target*
  verb and narrowing its `execute` policy, or deleting it. Removing the registration itself has no
  operator path short of `/admin/reset` (residual risk 2; restact#271).
- **Grants and sub-tokens** (ADR-0109, ADR-0092) are the subject's own credentials. They are
  evaluated live against current ownership, so a grant from `from` covers nothing that has moved,
  and they expire.
- **Secret-mount slots** are skipped and counted in `skipped.secretSlots`. Moving one would let
  `to`'s connectors splice `from`'s credential, using it without `from`'s consent. A connector
  object does move, but its `secretRefs` still name `from`'s slots, which `to` cannot read, so
  splicing is refused until the new owner rewires it.
- **Explicit `sub:<from>` entries** inside policies and ACLs stay as written. Reown changes who the
  owner is, not who else is admitted.
- **Quota tallies.** Stored bytes stay debited to whoever wrote them (the tally is per writer, not
  per owner). Asynchronous operations stay with their requester.

### D6 — Discovery and wire

- `admin-reown` is a new provisional feature token, advertised exactly when the route is on (D3).
  It goes into the registry and the `featureToken` enum in this change.
- The removal takes **no** token. Transfer was a `MAY` on the object plane and a base-profile rule
  on the verb plane. It never had a token whose contract this change could alter. Every conformant
  server must now refuse a reassignment, so a token would announce the absence of a hole that no
  conformant server may have. The registry rule that "a feature whose contract changes incompatibly
  takes a new token" does not apply. The cost: a client cannot learn from a pre-change server that
  transfer still works there. That is recorded as Alternative 5 and open question 3.
- `paused` is meta-only, like `boundVia`, and gets no `$defs.verb` schema entry, because the schema
  describes the discovery descriptor.
- No new `restact_code`.

### D7 — Normative text (in this change)

The draft (`spec/draft-byrd-restact-protocol-00.md`) changes in these sections:

- §Object data (the `$owner` row, and the inheritance and governed-creation paragraphs);
- §Verb properties (`meta` may carry `paused`);
- §Deployment (Replacement: the paused hook is resumed by a code act);
- §Authorization policy (`manage` no longer covers ownership);
- §The simple profile (the `owner` field is not a write);
- new §Ownership is fixed;
- new §Operator ownership recovery;
- §Events (a paused hook is not fired);
- §Security (a "Pushed authority" bullet; the Delegation bullet loses "ownership transfers");
- §IANA needs no edit: it names the registry file rather than listing tokens, and the `admin-reown`
  row is added to `spec/registries/feature-tokens.md`.

### D8 — Composition with the delegation stack (ADR-0109 U2–U4, PRs #260, #265, #267)

The stack merges after this change and rebases onto it. Nothing here relies on U2's stamp
machinery. `paused` is its own field and its own check. On the rebase:

1. **The two ignored tests un-ignore as written.**
   `deleg_an_owner_swap_does_not_launder_the_stamp` and
   `deleg_an_owner_swap_without_a_resave_does_not_launder_the_stamp` (`delegation_stamp_tests.rs`)
   treat a `403`/`409` at any transfer step as closed. Step 2, a delegated `PUT …/policy` naming
   `owner: bob` on Alice's verb, is now `403` `forbidden` (D1), so the end-state assertion holds on
   every backend.
2. **M-5 is rewritten.** `deleg_the_owner_clears_even_when_the_write_gives_the_verb_away` sets
   `pol["owner"] = carol` and expects `204`. That write is now `403`. Rewrite it to assert the
   give-away is refused with the stamp left in place. If the existing re-save test does not already
   cover it, keep a separate assertion that Alice's *unchanged* re-save clears the stamp.
3. **The `fire_hook` checks sit side by side.** The `paused` check comes first, right after
   `resolve_def`, and is unconditional; U2's stamp check follows it. Each logs its own line.
4. **Resuming under delegation.** A delegated owner code act on a paused hook clears `paused`, and
   is itself a D6 c stamping write. The hook therefore resumes bound by the grant that resumed it,
   and pauses again when that grant ends. This follows ADR-0052's rule that an agent-side limit
   needs a path back to parity: a user-approved grant is that path. The stricter reading (only a
   non-delegated credential may resume) is Alternative 10 and open question 2.
5. **Reown clears `elevatedUnderGrant` on a verb it moves.** A stamp binds authority the verb no
   longer lends: `runs_as` is off and the hook is paused. Keeping it would leave a `boundVia`
   naming `from`'s actor on `to`'s verb. U2 adds the field reset to the D3 record write, plus one
   test. Restoring an old history entry by rollback still re-applies that entry's recorded grant,
   per D6 c. That only *restricts* the hook (bounds are denials only), and the test plan pins it.
6. **`/admin/reown` joins U2's refused administrative routes.** `deny_surface` returns `403`
   `delegation-bound`. U2 adds the call and one test.
7. **U3 provenance.** An object reown is a committed `$owner` mutation: `updated.subject` is the
   operator, with no `actor`. U3 adds one test.
8. **U4 / D8 `client:`.** The reference host already refuses `to: "client:…"` (D3), and D1
   refuses both `client:` sequences in #254 with no prefix-specific code. U4 drops its "consumers
   identify a client only by `actor.kind`" honest limit's reliance on transfer, and its
   "pre-write-owner" limit (the owner at write time is now the owner at any time).
9. **ADR-0109 text.** These passages are edited in the rebase, not here, to avoid a conflict with
   U2–U4's own edits to that file:
   - D7's "shares the user's object to its own principal, or transfers it";
   - the "apart from an ownership transfer" sentence that closes D7;
   - Alternatives' "an ownership transfer" bullet and `may_share` bullet;
   - honest limit 1's "shares and ownership transfers it made" survival item;
   - honest limit 18 ("give items away");
   - Questions item 10.

   Each changes to say an agent can share but never give away. The draft's §Security "Delegation"
   bullet is fixed **here** (D7), since the draft's delegation text is already on `main`.

### D9 — Conformance

New checks in `conformance/src/main.rs`, run by `scripts/conformance-test.sh` against both executor
backends (in-process and `RESTACT_ISOLATION=process`):

- `AUTHZ/OWNER-FIXED-OBJ`: Bob's write naming `$owner: alice` on his own object is `403`; the owner
  is still Bob (`?meta=policy`).
- `AUTHZ/OWNER-FIXED-VERB`: Bob's policy write naming `owner: alice` is `403`; his own unchanged
  re-save is `204`; a non-string `owner` is `400`.
- `AUTHZ/OWNER-GIVER-CODE`: the #254 variant A end to end. The give-away is `403`, and Bob's invoke
  still reports `bob` (the `RUNS-AS-OWNER` probe).
- `AUTHZ/OWNER-CLIENT-SUBJECT`: `owner: "client:abc123"` and `$owner: "client:abc123"` are both
  `403`.
- `OPT/ADMIN-REOWN-01` (Level `Optional("admin-reown")`): advertised implies the route exists; an
  ordinary bearer (Alice) is `403`; the configured operator's `dryRun` is `200` and changes nothing.
- `OPT/ADMIN-REOWN-02` (Optional): the operator moves Bob's `runs_as=owner` verb and his hook to
  Alice. `meta` shows no `runsAs` and `paused: true`. A write under the hook's pattern does not run
  it. Alice redeploying the hook's code clears `paused`.

The runner gains `RESTACT_TOKEN_OPERATOR`. The script mints it and starts both backends with
`RESTACT_ADMIN_REOWN=sub:<operator>`.

## Alternatives considered

1. **Consent-gated transfer (offer, then accept).** It still moves ownership, and the accept step is
   another owner-authority surface to secure. Nathan's point stands: arbitrary assignment is the
   hazard. Rejected.
2. **Keep transfer, but clear `runs_as` and pause hooks on every transfer** (#254's option 2). This
   neutralizes the code, but still lets anyone push objects and verbs onto anyone. That includes a
   subject that never authenticates (a denial of control, ADR-0034's own limit) and a reserved
   `client:` subject (provenance pollution). Rejected per the decision.
3. **Remove transfer and accept orphaning** (the 2026-10-07 thread's option 2). Recovery would be
   `/admin/reset` or store surgery only. Rejected per the decision.
4. **Refuse only reserved prefixes (`client:`).** The broader case, assigning a real user, is the
   one #254 reports. Rejected.
5. **A token for the removal** (`owner-fixed`), required alongside the base like ADR-0110's
   `verb-subscriptions-read-gate`. ADR-0110 needed one because it changed the contract of an
   existing optional token. Here, the base protocol changes in a `-00` draft and no token's
   contract moves (D6). Not adopted; open question 3.
6. **Reown accepting the full admin matcher vocabulary**, like `/admin/reset`. `role:`/`group:`
   would admit anyone an IdP puts in a group, and `public` would reopen transfer to every caller.
   `sub:` names exactly the operator, which matches the decision's "an operator subject listed in
   config". Rejected.
7. **Reown also moves registrations.** That would make `to`'s authority back `from`'s standing work
   (the #254 hazard, done by an operator). Rejected (D5).
8. **Reown as a pure owner swap** (keep `runs_as`, leave hooks firing). That is #254 performed by
   an operator. Rejected.
9. **Refuse invocation of a reowned `runs_as=owner` verb instead of downgrading it.** The decision
   says to turn the flag off. Runs-as-caller is the standard's default and grants the code nothing
   the caller lacks. Rejected.
10. **Let any owner management write resume a paused hook**, or require a non-delegated credential
    to resume it. The first lets an unrelated GET-then-PUT of a policy resume `from`'s code
    silently. The second leaves the agents no way back to parity (ADR-0052 decision 5), when a
    stamped resume is already bounded by the user's grant. Both rejected (D4, D8 item 4).
11. **A host-wide sweep** (`path` optional). A typo in `from` could move a whole host. Naming a
    root, plus `dryRun`, keeps the blast radius visible. Rejected.
12. **An all-or-nothing reown.** The in-memory and filesystem stores have no multi-object
    transaction. A per-item atomic, idempotent, retryable call is honest about that. Rejected.
13. **An operator override on the ordinary data-plane write** (an `$owner` write admitted for the
    operator). It puts an override into the hottest write path and still needs a separate verb
    path. Rejected.
14. **Reown moves secret slots.** `to` would gain the use of `from`'s credential. Rejected (D5).
15. **Keep the invoker grant on reown.** The grant is descriptor-visible "precisely so a caller can
    trust who chose it" (`management.rs`'s ADR-0084 note). After a reown the current owner chose
    nothing. Clearing it costs nothing, because it matters only under `runs_as=owner`, which reown
    also clears. Rejected. This applies the decision's "opt back in" principle to the third owner
    opt-in; open question 1.

## Consequences

- **Behavior change for public instance verbs.** A public verb that is not `runs_as=owner`, on a
  path with no `$policy`, now admits only the first creator's later writes: the first invoker's
  bound `set` creates the object and owns it, and a second invoker is refused `403`. Before, the
  object stayed ownerless and every caller could write it.
- **Host.**
  - `wasm_exec/data.rs` `check_object_write`'s `$owner` block gains the value-equality condition.
  - `management.rs`'s policy `PUT` gains the `owner` table in D1.
  - New `admin_reown.rs` (handler), `AppState.reown_policy`, the env parse and boot lines in
    `lib.rs`, the route, and the discovery token.
  - A `reown` method on the `Executor` trait, implemented by `WasmtimeExecutor` and delegated by
    `ProcessExecutor`, as `set_properties` is. It rewrites the stored record in place and re-indexes
    it, the way `set_properties` does, so nothing is recompiled and no history entry is pushed.
  - `DeploymentRecord.paused`, carried into `DeployedVerb` (never into `VerbInfo`, so it cannot
    reach discovery); the `meta` handler inserts it, as ADR-0109 U4 inserts `boundVia`.
  - The `fire_hook` skip, the `meta` member, and the clearing and carry-forward rules on every
    record-writing path (`deploy.rs`, `manage.rs`).
- **Existing tests and scripts that assert transfer change:**
  - `http_tests.rs`'s `object_ownership_transfer_owner_only`;
  - the policy-`PUT` setup near `http_tests.rs:11517` that hands a verb to Bob;
  - `scripts/accessor-test.sh`'s ADR-0034 block;
  - `scripts/spike-smoke.sh`'s transfer lines.
- **verbsmith (`mcp/`)** never sent `owner`. Its `set_verb_policy` hint text changes wording only.
  `put_object` passes a body through, so the host's refusal reaches the model unchanged.
- **Docs and plugins:**
  - `docs/http-api.md` (`$owner`, the policy `owner` member, the new admin route);
  - `docs/configuration.md` (`RESTACT_ADMIN_REOWN`);
  - the `restact-data-plane` skill and its `objects.md`;
  - `http-cheatsheet.md`;
  - re-blessed with `sync-vendored.sh --update-lock`.
- **Downstream (stackumi).** It never sends a differing owner on purpose:
  - `client/src/verbFacets.ts` omits `owner`;
  - `client/src/objectIO.ts` strips `owner` before a policy `PUT`;
  - its seeds send a plain `owner` *member*, not `$owner`.

  Its channel-parity known-gap row for object ownership transfer closes by removal. The stackumi
  pin bump that carries this change records it in that repo's `docs/spec-changes.md` and
  `docs/host-changes.md`.

## Channel reach (ADR-0052, stackumi)

- **The removal** is enforced by the server, so it is identical in the web UI, the sidecar agent
  and the plugin agent: no channel can give anything away. Stackumi's parity register row for
  "transfer an object's ownership" (web UI gap, issue stackumi/stackumi#566) closes as superseded:
  the outcome no longer exists in any channel.
- **`admin-reown`** is an operator surface configured outside the product, like `/admin/reset`. No
  product channel reaches it. Stackumi's deployment guide leaves the admin variables unset, and its
  reference proxy configurations answer `/admin/*` with `404` (stackumi `docs/deploy.md`). The gap
  is symmetric across all three channels, so parity holds without an exception row.
- **Resuming a paused hook** is redeploying its code, which all three channels can do:
  - the web UI's verb editor;
  - the sidecar and plugin agents through verbsmith's deploy tools;
  - under delegation, a stamped resume (D8 item 4).

  **Seeing** `paused` needs a reader of `meta`. Stackumi's Verbs panel does not show it today, a
  stackumi-side follow-up for the orchestrator to file if stackumi enables reown.

## Residual risk, stated

1. **Delete-and-recreate is not prevented.** An owner may delete its own object or verb, and anyone
   may then create one at that path and own it (first-writer-owns). Neither the giver's code nor
   its authority passes to the recreator, so this is not a transfer. Sharing also remains: a share
   lends access, never the owner identity.
2. **A departed registrant's schedules and subscriptions keep firing as it.** Reown does not stop
   them. The partial recovery is reowning the target and narrowing its `execute` policy, or deleting
   it. Removing the registration itself needs `/admin/reset`. Follow-up: restact#271.
3. **A departed owner's secret slots stay frozen**, except through `/admin/reset`. A moved connector
   cannot splice them until rewired. Same follow-up, restact#271.
4. **Reown is not atomic across items.** A failure part-way leaves a partial move; the response's
   counts say how far it got, and a retry completes it. No item is ever half-moved.
5. **No size bound.** A large subtree is one long request. `dryRun` first is the guidance.
6. **The operator is trusted.** A configured operator can move anything of any principal's to any
   other, with no consent from either. The new owner receives `from`'s data and verbs unasked, but
   nothing runs with the new owner's authority until the new owner acts (D3, D4). An operator who
   holds the host can already do worse with `/admin/reset` or the store itself.
7. **Concurrent deploys.** A redeploy by `from` that races the reown is serialized by the per-verb
   critical section, which is per process like every other management write (ADR-0108 D11). If
   `from` wins, the reown sees the new record and moves it. If the reown wins, `from` is no longer
   the owner, and its redeploy of a hook or of an elevated verb is refused.
8. **A pre-change client that relied on transfer now gets `403`.** No discovery signal tells it in
   advance (D6).
9. **Propagation windows.** A reown is one deployment-record write per verb, read from the
   store (never the node-local registry) inside the per-verb critical section. A worker process
   and a PostgreSQL peer see it when they next reload the route (on the registry NOTIFY, or the
   worker's next read of the store), and an invocation already in flight finishes under the
   authority it started with. Writers outside that section can still race a reown: an instance-path *management* write
   (for example a policy or property write reached through an instance path) reads the verb
   definition without the verb lock, and that window spans the whole verb loop of the call, so it
   admits any number of shadow records, not one. A retry of the reown (idempotent) catches them.
   On PostgreSQL a `set_policy` on a peer whose registry is stale re-persists the pre-reown
   `runs_as`/`paused` AND the pre-reown owner, which undoes the move for that verb. A retry of the
   reown or the new owner's re-registration closes these windows.

## Testing (acceptance criteria for the implementing change)

The task plan is
[`docs/notes/2026-10-08-ownership-is-fixed-plan.md`](../../docs/notes/2026-10-08-ownership-is-fixed-plan.md).
It names every test. In summary:

- **Removal and the three #254 sequences** run as host tests on every store backend that
  `grants_tests::backends()` yields (in-memory, filesystem, and PostgreSQL when
  `RESTACT_DATABASE_URL` is set), and as conformance checks on both executor backends:
  - variant A and variant B end to end, refused at the give-away;
  - P2 is pinned on `main` by its stamp-free core (a non-owner-originated give-away refused). The
    full sequence is pinned by the stack's two un-ignored tests (D8);
  - `client:abc123` on both planes.
- **Reown:**
  - the gate (`404` off, `401`, sub-token `403`, non-operator `403`, and the boot parse refusing
    every non-`sub:` token, `sub:anonymous`, and an auth-less host);
  - every body refusal;
  - selection: the literal prefix, `subtree`, the owner filter, native verbs and secret slots;
  - each per-verb effect, and the per-object re-check;
  - `dryRun`, idempotent retry, and the audit line;
  - the PostgreSQL peer notification (one `notify_registry_change` per moved route).
- **`paused`:**
  - not fired, and resolution not continued past it;
  - direct, scheduled and composed invocation unaffected;
  - meta;
  - cleared by each of the three code acts, and carried forward by policy and props writes;
  - read back after a store reload (the fs/PostgreSQL round trip and the process-isolation worker).

## Follow-up

- An operator path to remove a departed principal's registrations and secret slots:
  [restact#271](https://github.com/stackumi/restact/issues/271), a sub-issue of #254. It is not
  designed here.

## Open questions (for Chris; each has a stated default that this ADR implements)

1. **Clearing the invoker grant on reown** (Alternative 15) extends the decision's "turns off
   `runs_as=owner`" to the third owner opt-in. Default: clear it. Dropping this is a one-line
   change.
2. **A delegated owner code act may resume a paused hook**, stamped (D8 item 4). Default: yes. The
   stricter reading of "with their own credential" is Alternative 10.
3. **No token for the removal** (D6, Alternative 5). Default: none. The alternative is an
   `ownership-fixed` token required beside the base.
4. **Secret slots are skipped** rather than moved (D5). Default: skip.

## Amendments this ADR proposes to earlier records

- **ADR-0034:** a header line saying decision 1 is withdrawn by this ADR; decision 2 stands.
- **ADR-0044:** a header line; the "Verb-ownership transfer transfers the authority" consequence is
  withdrawn.
- **ADR-0060:** a header line; D1's context sentence about the body reassigning `owner` describes
  the pre-0111 host.
- **ADR-0109:** the passages in D8 item 9, edited in the delegation stack's rebase.

## References

- [restact#254](https://github.com/stackumi/restact/issues/254): the report, the 2026-10-07
  analysis, the P2 and `client:` comments, and the 2026-10-08 decision.
- ADR-0030 (object binding), ADR-0031/0062 (object policy and inheritance), ADR-0033 (`set-at`),
  ADR-0034, ADR-0044, ADR-0045, ADR-0047 (`/admin/reset`, the gate template), ADR-0050 (PostgreSQL
  peers), ADR-0052 (stackumi channel parity), ADR-0060, ADR-0084, ADR-0087 (secrets mount),
  ADR-0089 (history), ADR-0092 (sub-tokens), ADR-0109, ADR-0110 (the required-companion token
  precedent).
