---
status: accepted
amends: [89, 92, 93, 100]
summary: >-
  A user's durable grant lets an agent exchange its own proof (RFC 8693) for a short-lived delegated token that
  acts as the user and records the agent as `act`. Bounds are only additional denials (read-only, expiry,
  revocation) and follow installed code via a stamp; delegated acts never mint credentials. Four optional tokens.
---
# ADR-0109 — Delegated tokens: a user's grant, exchanged by an agent, carrying both identities

Feature tokens: `delegated-tokens`, `delegated-client-actors`, `identity-actor`, `object-provenance`.
This is a change to the standard; the wire-level text lives in the Delegation draft (§Delegated tokens, which
holds the `delegation-bound` error and the delegation actor; §Client actors; §The provenance facet; §Security
Considerations) and this record carries
the decisions and their reasons. Where a section below says "the draft specifies", the draft is normative.

## Context

- **Every bearer carries its principal's complete authority.** Draft §Authentication defines one kind of
  caller: a principal with a subject and optional scopes, roles, groups and claims. Draft §Execution identity
  runs every verb as that caller. The one narrowing credential is the path-scoped sub-token
  ([ADR-0092](0092-path-scoped-sub-tokens.md)): read-only, no second identity, direct reads of stored
  representations only.
- **So an agent can act only as itself.** A deployment can run an in-app agent that drives the HTTP API under
  its own principal and a coding-agent plugin that drives it through the restact-mcp bridge under a minted
  bearer. Neither can act for the user who asked it to, and the host cannot tell "the agent, for Alice" from
  "the agent". Every trace (`$owner`, verb history `deployedBy`, event `subject`, `enduser.id`) records one
  identity. An agent must be able to act for a user, or the user's outcomes are unreachable through it.
- **Requirements.**
  - Delegated tokens carry both identities (`sub` = user, `act` = agent).
  - The bounds are of four kinds only: the user's own permissions, expiry, revocation, and a read-only flag.
    No per-request plan matching and no exact binding of policy acts.
  - Delegated permission is never passed on: no grants, sub-tokens or further exchange from a delegated
    request, and the host enforces it.
  - `identity.actor()` exists, so an approval verb can refuse a delegated caller by structure.
  - No workspace list in v1: the field is reserved and refused, never accepted unenforced.
  - Read-only blocks changes only, not outbound or model calls.
  - Expiry, revocation and read-only follow the agent's work into hooks, schedules and subscriptions.
  - Code the agent installs that runs as the user pauses when its grant ends or turns read-only, until the
    user re-saves it.
  - There is no separate sharing setting on a grant, no agent-side spend ceiling under delegation, and no
    stamp on ordinary verbs. Each is an honest limit.
- **Prior art.** RFC 8693 (OAuth 2.0 Token Exchange) defines delegation as distinct from impersonation: a
  delegated token names the subject in `sub` and the acting party in an `act` claim, and only the outermost
  `act` is the current actor (§4.1). There is no ratified agent on-behalf-of standard (Entra OBO, Entra Agent
  ID, Transaction Tokens, ID-JAG and MCP authorization were each checked), so this record uses RFC 8693's
  request and claim shapes and defines everything else itself.
- **The lesson this record must not relearn.** ADR-0092 first gated sub-tokens at the top-level handler,
  which leaked through every path the handler does not see (verb invocation and guest bindings,
  `runs_as=owner` frames, SSE, `?meta=` facets, embedder routes). It fixed the leak by narrowing sub-tokens
  to direct reads. A delegated token must invoke verbs, so that narrowing is unavailable. The same lesson
  applies one level up: a bound checked only on the delegated *request* is escaped by *code* the request
  installs, which anyone can later trigger, and by the agent's own bearer. D6 binds that code to its grant,
  and D7 binds the agent's own bearer while it holds a grant.

## Decision

### D1 — The grant

A **grant** is a durable, server-held record. With it, one principal (the **subject**) lets one **actor** act
for them, within bounds. Fields:

- `id`: opaque, at least 128 random bits. An identifier, not a credential: exchanging needs the actor's proof (D3).
- `subject`: the creating principal's subject. Immutable.
- `actor`: `{"kind":"principal","sub":"<subject>"}`, or `{"kind":"client","id":"client:<random>","label":"<text>"}` (D8). Immutable.
- `read_only`: boolean, defaulting to `true` when the request omits it.
- `snapshot`: the creating credential's roles, groups, scopes and scalar claims, captured at creation and
  re-captured at every `PATCH`. Never on the wire.
- `created_at`, `expires_at` (at most `created_at` + the advertised `grantTtl.maxSeconds`), optional `label`
  (at most 200 characters), `last_used_at` (SHOULD; display only).
- `exchanged_at`: the time of the grant's first successful exchange. Server-held: set once, never changed or
  cleared (a `PATCH` keeps it), never on the wire. D7 binds an actor only once this is set (E1).
- `secret_hash`: client actors only (D8). Never on the wire.

Rules:

- **Only the subject's own ordinary credential manages a grant**: non-anonymous, and neither a sub-token nor a
  delegated token (D7). An actor equal to the subject is refused (`400`). A server MAY restrict which
  principals may create grants.
- **The snapshot is how the ceiling is "the user's own permissions".** A subject-only attenuation (ADR-0092's
  default) would lose every grant the user holds through `role:`, `group:`, `scope:` or `claim:`, which breaks
  features gated on `role:user`. The snapshot is never wider than the credential that created or last renewed
  the grant.
- **`prefixes` is reserved.** A workspace list is a later amendment under its own token `delegated-prefixes`
  (not built; restact#312). Until a server advertises that token it refuses any grants request carrying a
  `prefixes` member with `400` `invalid-input`, and treats a stored grant that carries `prefixes` (after a
  downgrade or restore) as **not live** wherever D3, D4 and D6 check liveness. A list is never accepted and
  left unenforced.

### D2 — The grants API

Routes live under `/act/tokens/` (which `POST /act/tokens/sub` already claims): `POST` and `GET
/act/tokens/grants`, `GET`/`PATCH`/`DELETE /act/tokens/grants/{id}`. The wire uses snake_case, like the sibling
sub-token endpoint. The draft specifies the request and response shapes. The decisions:

- `POST` takes `actor` (a subject) or `client` (D8), then `read_only?`, `ttl_seconds?` (clamped to
  `grantTtl.maxSeconds`, never refused) and `label?`.
- `GET` lists only the caller's own live grants; `GET {id}` answers `404` for a grant that is absent, expired,
  revoked or not the caller's (one answer, no existence oracle).
- `PATCH` changes `read_only`, `ttl_seconds` (resets `expires_at` from now) and `label`, and re-captures the
  snapshot from the presenting credential. Narrowing and widening are both allowed: only the subject can call it.
- `DELETE` revokes; again, or for another's grant, `404`.
- An anonymous caller gets `401`. A sub-token or delegated caller gets `403` `delegation-bound` (D7). `POST`
  and `PATCH` by a principal that is the actor of any live grant it has exchanged get `403` `delegation-bound`
  (D7); its `GET` and `DELETE` are unaffected, because revoking is always allowed.
- Excess requests, or a per-subject cap on live grants, give `429` `quota`.
- No response ever carries `snapshot`, `secret_hash` or a pending client's `code_challenge`. Every response
  carries `Cache-Control: no-store`.

A user interface's "active permissions" view is `GET` plus `DELETE`; an Ask-mode approval is a `PATCH` of
`read_only: false`. Both run in the user's own session.

### D3 — The exchange (RFC 8693)

`POST /act/tokens/exchange`, `application/x-www-form-urlencoded`, as RFC 8693 §2.1 defines it. The draft
specifies the parameters (`grant_type`, `subject_token` = the grant id, `subject_token_type`, `actor_token`
and its type) and the `urn:restact:` token-type URIs. `actor_token` is **the actor's proof**: for a principal
actor its own ordinary bearer; for a client actor the grant secret (D8).

**Refusals, in this order.**

1. A request with an `Authorization` header of any kind (a sub-token or delegated token included) gets `400`
   `invalid_request`: the actor is proven only by `actor_token`.
2. `resource`, `audience` or `scope`, or a `requested_token_type` other than an access token, gets `400`
   `invalid_request`. Narrowing lives on the grant, not on the exchange.
3. When `actor_token_type` is the access-token type, the server **verifies** `actor_token` through its
   ordinary bearer verification first; failure is `401`. Only a verified token is then classified: a delegated
   token or a sub-token gets `403` `delegation-bound` (no passing delegated permission on). Unverified claims
   are never read.
4. The grant named by `subject_token` is loaded. An unknown, expired, revoked or not-live grant (D1
   `prefixes`, D12 off switch) gets `401` `invalid_grant`.
5. The proof is checked against what **the grant's `actor.kind`** requires, never the type the caller
   declared: a principal actor requires step 3's verified bearer with `sub` equal to `grant.actor.sub`; a
   client actor requires the grant secret matching `secret_hash`. Anything else gets `401` `invalid_grant`. A
   client secret matching one of this grant's superseded secrets also **revokes the grant** (D8), then gets `401`.

Steps 4 and 5 answer identically in status and body; their causes are indistinguishable on purpose.

**Rate limits.** The endpoint is rate-limited per actor and per source, `429` `quota`. A failed exchange counts
against the presenting source and actor, never against the grant, so a party that learns a grant id cannot
exhaust its actor's refreshes. **A limit never refuses a proof that verifies; `429` replaces only a failure.**
The source is the TCP peer, so a party with no credentials could otherwise lock every caller behind a shared
peer (a reverse proxy, loopback, a NAT) out of the exchange and of redeem. A limited key's failing request is
still evaluated in full: the limit changes the answer, it does not shed load. A failure from a key that
has used up its budget answers `429` `quota` with `Retry-After` instead of its own status, and is not
counted again. Reusing a superseded secret revokes the grant whatever the source.

**Success** is `200` with `Cache-Control: no-store`, carrying `access_token`, `issued_token_type`,
`token_type`, `expires_in`, `subject` and, for a client actor only, a rotated `grant_secret` (D8). **The actor
MUST check `subject`** against the user it is serving: a sidecar principal can hold grants from several
users, and a mixed-up grant id would otherwise act for the wrong one.

**The exchange writes fields, never the record.** A successful exchange sets `exchanged_at` (if unset), sets
`last_used_at` and, for a client actor, swaps `secret_hash` and remembers the old one as superseded. It writes
only those fields in one conditional write, before it returns the token, and keeps every other field from the
stored row. A `PATCH` that narrows `read_only` or `expires_at` between the exchange's read and its write
therefore survives, and the token's `exp` comes from the grant as written. The write is conditional on the
grant still being stored and live, so it never revives a revoked grant; a write that finds the grant revoked,
or the presented secret already replaced, issues no token and the exchange re-reads and answers as a fresh
request would (so a concurrently replaced secret is a reuse and revokes the grant). On a multi-node backend
the write is committed to the shared store; if it cannot be committed the exchange fails `500` and issues no token.

**Errors** are Problem Details as everywhere in this protocol, with one added member `error` carrying the RFC
6749 §5.2 code (`invalid_request`, `invalid_grant`) so OAuth client libraries can branch on it. Statuses follow
this protocol's error table, not RFC 6749's: an `invalid_grant` here is `401`.

### D4 — The delegated token and the delegated principal

**The token** is signed with the server's ordinary bearer key (in the reference host HS256 under
`RESTACT_JWT_SECRET`, the same key and `mint_hs256` signer sub-tokens use). It carries **no `kid` header**: the
reference host's OIDC verifier falls through to its own signing key only when a token has no `kid`, so a `kid`
would send delegated tokens to the identity provider. Claims: `aud` containing the reserved value
`restact-delegated` (structurally distinguishable, as `restact-subtoken` is), `sub` = the grant's subject,
`act: {"sub": <actor id>}`, `grant` = the grant id, `iat`, and `exp` at most min(now + `tokenTtl.maxSeconds`,
`grant.expires_at`). A refresh is a fresh exchange.

**Recognition.**
- A server treats a credential as delegated only if it issued it through D3. An `act` claim on any other
  credential is ignored (not matchable, not recorded). IdP-issued delegation is not decided here.
- The precedence of authentication mechanisms is unchanged. A delegated token is recognized only where a
  bearer is the credential that authenticated the request.
- **A request that carries both a trusted identity header and a bearer whose `aud` contains
  `restact-delegated` is refused `401`.** Otherwise the proxy's identity would win and the request would run
  with none of the grant's bounds, silently. Reading `aud` for this refusal needs no verification, because it
  can only refuse.

**Per request.**
1. Verify the signature and `exp`.
2. Load the grant and check that it is live and has a recorded exchange, that `grant.subject == sub`, and that
   `grant.actor == act.sub`; otherwise `401` `unauthorized`. A grant with no recorded exchange is not live for
   authentication (for example after a restore, limit 6).
3. Build the **delegated principal**: subject `grant.subject`; roles, groups, scopes and claims from
   `grant.snapshot`.
4. Beside it, never on it, carry the **delegation record** `{actor, grant, read_only}`. At the edge it rides on
   the request; inside the invocation tree it rides on the frame beside [ADR-0084](0084-identity-invoker.md)'s
   `invoker` (D6). It is never a field of `Principal`: a switch or a hook synthesizes a fresh owner principal
   (`registrant_principal`), which would drop such a field silently.

**The token's own claims** (`act`, `grant`, `aud`) are never visible to a matcher or to `identity.claim()`. All
bounds come from the stored grant on every request, so a `PATCH` or `DELETE` takes effect on the next request
without a new token. **The actor adds no authority**: policy is evaluated as the subject, and a matcher naming
the actor's own principal does not admit a delegated request.

**Liveness and caching.** Liveness is checked once, when the request is authenticated; a request already in
flight completes. A server MAY cache grant state for at most the advertised `revocationLatencySeconds` (D12),
but a cached copy that shows no exchange is never trusted: it is re-read before a refusal for that reason and
before the actor rule applies. On a multi-node backend ([ADR-0050](0050-postgres-active-active-backend.md))
grants live in the shared store. A grant whose subject or actor the operator refuses
([ADR-0225](0225-an-operator-can-refuse-a-subject.md)) is not live for a request, an exchange or installed work, and it
still counts as live for the rule that keeps its actor from minting (D7).

**Why the stored grant is authoritative.** Whoever holds the signing key can already mint ordinary bearers for
any subject, so a forged delegated token gains nothing. It must still name a live grant whose subject and
actor match.

### D5 — The bounds: additional denials only

The bounds mirror ADR-0092's enforcement wording: they can turn an allow into a deny, never the reverse.

**The ceiling.** Ordinary authorization is evaluated for the delegated principal. A request the user could
not make is refused exactly as the user's would be.

**Read-only: changes only.** A `read_only` grant admits only `GET` and `HEAD` of stored representations and
facets, and `GET` invocations of functions. It refuses every other method: writes and deletes (including
`$policy` and `$owner` writes), deployments, verb-property writes and rollback, action invocations,
registrations and operation cancellation, and the token endpoints.

**What read-only does not block.** Whatever a read or a function reaches without changing anything. In the
standard as it stands that excludes the two ways to spend or send: a `function` frame calling `llm.complete`
receives `forbidden-side-effect` ([ADR-0095](0095-typed-connectors-llm.md) D4), and mediated egress is
embedder-facing ([ADR-0094](0094-mediated-outbound-call.md)), not a verb capability. What remains is embedder
code a read can reach, chiefly native verbs (D7), and any later feature that gives a function an outbound path
(honest limit 13). **Read-only needs no threading into frames**: a function tree cannot `set`, `publish` or
compose an action, so no frame a read-only request reaches can make a change, except embedder code the host
cannot vouch for.

**The refusal is `403` with a new `restact_code`, `delegation-bound`.** It is decided from the request and the
grant alone, before policy or existence is consulted, so it is no existence oracle. Inside a frame the guest
sees the same error a policy denial gives it, with no new WIT error case. The code lets an agent tell "the
grant forbids this; ask the user" from "the user may not do this".

At the `/mcp` facet a tool call names no method, so the refusal of an action under a read-only grant is decided once
the route resolves, and still before policy. A route that resolves to no verb answers `404` first, as it does for
every facet caller ([ADR-0188](0188-mcp-facet-admits-delegated-tokens.md) D3).

**A guest-returned `delegation-bound` is honoured only on host-recorded propagation.** The host honours a
reserved code a guest returns on the premise that the guest faithfully propagates a sub-invocation's host
failure. For this code the premise is checkable: a verb could throw the code itself and a client keying on it
would ask the user about a refusal that never happened. The host therefore records, per invocation tree, the
detail of the `delegation-bound` refusal it itself delivered (the stamp check at the authority switch, D6 c). A
guest-returned `delegation-bound` keeps `403` and its code only if the tree holds that record, and its detail is
then the recorded host detail: one fixed sentence naming no route and no guest-influenced value. Otherwise it
is an ordinary application error, `422` `invalid-input`, with the guest's message and without the code. The
record lives in host state; under `RESTACT_ISOLATION=process` the worker applies the same rule before the
answer crosses the wire. Every other reserved code keeps its behaviour. Limit: a verb whose tree really was
refused, and that caught the refusal and then threw the code for another reason, still gets `403` with the
host's detail; the first refusal of a tree is the one recorded.

### D6 — The bounds follow the work

ADR-0092's lesson, applied: **code installed under a delegation stays bound by it, whoever triggers it.** In
v1 three things follow the work: the grant's **liveness** (expiry, revocation, the off switch), its
**read-only** flag, and the **actor**.

**(a) Frames the request causes** (composition hops, authority-switched frames
([ADR-0044](0044-runs-as-owner.md)), lifecycle hooks fired by a delegated write, asynchronous operations).
- Read-only holds there by function purity (D5); liveness was checked when the request was authenticated (D4).
- What the host threads is the actor. The delegation record rides on the frame beside `invoker` and is never
  re-derived. It is unchanged across a `runs_as=owner` switch: the switched frame keeps its owner authority and
  carries the actor.
- A hook fired by a delegated write still runs under its registrant's authority, never the writer's (Events
  draft §Events, Triggers, and Scheduling), carries the actor, and so do hook-to-write-to-hook chains.
- Composition is the same through both executor backends: the process-isolation worker's wire format carries
  the record.
- An asynchronous operation started under delegation completes under the bounds captured when it started and
  carries the actor.

**(b) Registrations made under delegation.**
- A schedule or subscription created by a delegated request stores the grant id.
- Each firing runs as the registrant's attenuated authority captured at registration (here, the subject) and
  carries the actor.
- A firing is **skipped** when its grant is not live, or when the grant is read-only and the target is an
  action. As in [ADR-0110](0110-verb-subscriptions-read-gate.md), the skip is final, not redelivered, and
  recorded in the operator log. The registration remains and the subject may delete it.

**(c) Code installed under delegation: the stamp.** Without this rule a write grant lets the agent leave behind
code that runs as the user after revocation, with no actor, triggerable through the agent's own bearer, its own
schedule, an anonymous `GET` of a public function, or a hook.
- **Stamping.** The host stamps a verb `elevatedUnderGrant: <grant id>` when a write made under delegation
  leaves it running as its owner or touches a lifecycle hook (a reserved `on…` name). The writes that count are
  a deployment or code replacement, a rollback, a `policy` write, and any other verb-property write. The stamp
  is host state and replaces any earlier stamp.
- **Checking.** The host checks the stamp's grant at every authority switch into a stamped verb, whoever the
  caller and whatever the path (a direct request, a composition hop, a registration firing, an anonymous `GET`
  of a public function), and at every firing of a stamped hook.
  - **The grant is not live.** Every stamped verb pauses, functions included: the switch is refused `403`
    `delegation-bound`, and inside a frame the guest sees a policy denial. A hook firing is skipped and logged.
  - **The grant is read-only.** The same refusal applies to a switch into a stamped action and to every stamped
    hook firing (hooks are actions). A switch into a stamped function proceeds: a function cannot change
    anything (D5). Switching the grant back to write lets stamped actions and hooks run again.
  - **The grant is live.** The switch or firing proceeds and the frame carries the stamp's actor (D9, D11),
    even when someone other than the agent triggered it. Code the agent installed cannot launder the agent's
    acts into acts with no actor.
- **The actor's own registrations.** A schedule or subscription whose registrant is the stamp grant's actor,
  created with that actor's own credential while its target is stamped, records the grant. Its firings are
  skipped once that grant is dead, even after the target is re-saved: a standing registration the agent set up
  for itself does not come back to life because the user later confirmed the verb.
- **Clearing.** The stamp is cleared when a non-delegated credential of the grant's subject, or of the verb's
  owner, makes any stamping write on that verb. A `PUT …:verb/policy` that changes nothing is enough: that
  write is the user's "keep this" confirmation. An operator `admin-reown` also clears the stamp on a verb it
  moves ([ADR-0111](0111-ownership-is-fixed-admin-reown.md)).
- **Rollback re-stamps.** The host keeps the grant id with a version deployed under delegation, and with each
  history entry that version later becomes (server-side state, never on the wire). A rollback to such an entry,
  when it leaves the verb running as its owner or the verb is a hook, re-applies that entry's grant as the
  stamp. The exception is a rollback made with a non-delegated credential of that grant's subject: choosing
  that version is the user's "keep this". Without this rule any other non-delegated rollback would re-install
  the agent's code unstamped. With the hook rule below, only a verb's owner may roll back an elevated verb or a
  hook, so the rule reaches the case where the owner is not the grant's subject.
- **Hook code is the owner's to replace (a change to the base standard).** The draft already says replacing
  the code of a `runs_as=owner` verb MUST be performed by the owner (§Verb declaration). This record extends
  that to lifecycle hooks, which run under their owner's authority. A rollback is authorized identically to a
  code replacement (Objects draft §Deployment history and rollback), so a hook's rollback becomes owner-only too. Without it, a
  write share on a user's hook, including one the agent gave its own principal (limit 18), would let the
  agent's own bearer install new code that runs as the user with no stamp, no pause and no actor, and the
  user's "keep this" re-save would keep the share. The rule applies to every caller on every server
  advertising `lifecycle-hooks`, not only to delegated ones.
- **Lent authority.** Code written under a delegation never runs below a lent frame unless it runs as its owner
  itself ([ADR-0196](0196-lent-authority-runs-only-owner-written-code.md)).
- **Visible trace.** While a verb is stamped its `meta` carries a top-level `boundVia: <actor id>`
  ([ADR-0206](0206-verb-meta-body-and-head.md); never the grant id, D10's rule). A `policy` write is not a history entry, so this is how a user finds what an agent elevated.
- **Cost.** When the agent's grant ends, every elevated verb and hook it installed pauses, functions included.
  When the grant turns read-only, stamped actions and hooks pause and stamped functions keep running. A re-save
  by the user ends the pause for good (limit 15). A consumer needs a "keep what the AI built" step.

### D7 — Never-delegable acts, and surfaces refused under delegation

A delegated principal is refused `403` `delegation-bound` for every method of the grants API (D2), the exchange
(as the caller or as the `actor_token`, D3), client-actor redemption (D8), and sub-token minting
(`POST /act/tokens/sub`). Delegation draft §Path-scoped sub-tokens' rule 2 gains the converse: a sub-token is refused `403`
on the grants API and as the exchange's `actor_token`. A sub-token or delegated token in the exchange's
`Authorization` header is the D3 step 1 `400`, which comes first.

**The actor of a live grant it has exchanged may not mint, with any credential.** A principal that is the actor
of any live grant it has exchanged is refused `403` `delegation-bound` when it creates or renews a grant
(`POST` or `PATCH` on the grants API) or mints a sub-token, **even with its own ordinary bearer**. Without this,
delegated permission passes on in two steps: (1) under the grant, the agent shares the user's object to its
own principal (it cannot give the object away: ownership is fixed, [ADR-0111](0111-ownership-is-fixed-admin-reown.md));
(2) with its own bearer it mints sub-tokens or grants over that object. Reading, listing and revoking its own
grants stay allowed. The rule binds any principal that has exchanged a live grant naming it, so a person acting
for another person also cannot create grants or mint sub-tokens of their own while that grant lives and they
have exchanged it.

This refusal names the grants that bind the caller, in the problem member
`restact_bound_by`, because the grants API shows a caller only the grants it made. An entry is a grant's `id` and
`expires_at` and no other field, and the caller presented each `id` when it exchanged. This host lists at most 16,
latest `expires_at` first and then by `id`, from the same read that decides the refusal. No other
`delegation-bound` refusal has the member. The sub-token mint's refusal is `no-store`. Wire text: the Delegation
draft, §Delegated tokens.

**Why the exchange is the line (E1).** A principal is bound only while it is the actor of a live grant **it
has exchanged**; being named binds no one. Otherwise any authenticated principal could name another as the
actor of a grant and keep it alive by renewal, and the principal it named would lose those acts with no notice
and no remedy, since only a grant's subject can revoke. The first step of the two-step chain needs a delegated
token for that grant; only the exchange issues one, and only against the actor's own proof (D3 step 5). A
principal that has never exchanged a grant has done nothing under it, so binding it protects nothing; and since
only the actor can exchange, the exchange is its consent. The grants API, the sub-token mint, and D7's check
all apply one predicate, and a cached copy of a grant showing no exchange is never trusted. Alternatives:
- *A separate acceptance step* binds at the same point as the exchange and adds a route, a pending state and
  actor-side discovery; for an agent actor it would be automatic.
- *Letting the actor decline or relinquish any grant naming it.* If relinquishing lifted D7, the actor could
  exchange, share the user's object to itself, relinquish and mint at once: the chain D7 exists to stop. If it
  did not, it would not cure the lockout. Actor-side relinquishing stays undecided, and whenever it is decided
  it MUST NOT lift D7 for a grant its actor has exchanged.
- *Restricting who may be named* (one's own agents, or an operator list). The standard has no notion of whose
  agent a principal is, a workspace's members may share one sidecar principal, and a list that admits humans
  keeps the lockout for them.

**The claim, stated exactly.** Neither a delegated request nor the actor of a live grant it has exchanged can
mint or extend a credential. What can survive is **access**: a share the agent made to its own principal stays
usable by that principal with its own bearer, and once that principal is no live exchanged grant's actor it may
again mint over that access. Each such credential is bounded by the share and ends when the share is removed.
An agent can share but never give away.

**What the host enforces about standing work.** Only a subject's own credential creates a grant, so an agent
cannot create one. Under a write grant the agent can register schedules, which stop with the grant (D6 b), but
starting one is not refused (limit 17); whether an agent should start a task without the user's click is the
agent harness's to keep.

**Refused surfaces in v1** (the bounds cannot be shown to hold there):
- **SSE subscriptions**: a stream outlives revocation and its read gate runs once at subscribe.
- **The remote MCP facet** ([ADR-0093](0093-remote-mcp-facet.md)): refused for sub-tokens already; the
  restact-mcp bridge over HTTP is the alternative. This entry applies only where
  `mcp-delegated-tokens` is not advertised. Where it is, the facet admits a delegated token and every tool has the
  outcome of the equivalent HTTP request made with it ([ADR-0188](0188-mcp-facet-admits-delegated-tokens.md)).
- **Embedder custom routes**: the host cannot know what they touch.
- **Every administrative route** (`/admin/reset`, `/admin/checkpoint`, `/admin/reown`): host administration is
  not an application outcome. The root-scope operator gate (restact#285) never treats a delegated request as the operator, even when the grant's subject is a root-scope operator (a `sub:` entry of `RESTACT_ADMIN_RESET`; [ADR-0031](0031-object-policy-inheritance-accessors.md)), at deploy, `PUT :code`/rollback, root `:props` and the operator root `DELETE`; it is an ordinary caller there.

**Native verbs are not refused.** They are embedder code invoked through the ordinary verb path, so the edge's
read-only rule refuses their actions. They gain `actor()` like any verb (D11). Under delegation
`NativeCtx::header` withholds `Authorization`, so a native verb is never handed the raw delegated bearer to replay.

### D8 — Client actors (`delegated-client-actors`)

For an actor that is a program on the user's machine with no principal of its own (a coding-agent plugin). The
flow follows RFC 8252 loopback sign-in with RFC 7636 PKCE (the Delegation draft, §Client actors, specifies it):

1. The program starts a loopback listener and opens a sign-in page with a `code_challenge`.
2. That page, in the user's own session, calls `POST /act/tokens/grants` with a `client` member
   (`label`, `code_challenge`, `code_challenge_method: "S256"`).
3. The host assigns the actor id `client:<random>` and returns the grant plus a one-time `code` (at most 120 s).
4. The page relays the code to the listener.
5. The program calls the unauthenticated `POST /act/tokens/grants/redeem` with `{code, code_verifier}`.
6. The host checks the S256 verifier and returns `{grant_id, grant_secret, actor}`, exactly once.

Decisions:

- **The host never redirects.** The relay target MUST be a loopback IP literal (`127.0.0.1` or `[::1]`) with a
  port (RFC 8252 §7.3) and the page MUST refuse any other target; a sign-in link naming another target is a
  phishing link. Redeem refuses a sub-token or delegated token.
- **The code is single use**: consumed by its first redeem attempt, successful or not, so a verifier cannot be
  guessed online. It is stored as a hash with its PKCE challenge and deadline; the first attempt clears it.
- **The label is untrusted text.** The program chooses it, so it can lie. The sign-in page and every grants
  list MUST render it as plain text beside the host-assigned id; it is never the only thing that names the client.
- **The grant secret** is at least 256 random bits, stored only as a hash. It is the client's `actor_token` (D3)
  and not a bearer for any other route. **It rotates on every exchange**: each successful exchange returns a
  new secret and supersedes the one presented, and presenting a superseded secret revokes the grant (RFC 9700
  refresh-token rotation). A stolen secret works until either party next exchanges, then the theft revokes the
  grant rather than going unnoticed. The cost: a client must serialize its exchanges and store the new secret
  before using the token; a lost response strands it and the user signs in again. Superseded secrets are kept as
  hashes, the most recent 256; an older one is an ordinary `401`, not a revocation.
- **Storage.** Where the platform offers an operating-system credential store bound to the client program (a
  keychain entry with a per-application access list), the client MUST keep the secret there. Where it offers
  none, the client MUST tell the user at sign-in that the agent's own tools may be able to read the secret, and
  MAY then keep it in a file readable only by its OS user (the common case on Linux). It MUST NOT put the
  secret in an environment variable that tools the agent runs inherit.
- **The actor id is random, so it does not reveal the user.** An actor id SHOULD NOT encode the delegating
  subject, because D9 to D11 show it wherever the subject is not shown. On a server advertising this token, no
  ordinary credential whose subject begins with `client:` authenticates (`401`), so a principal cannot pose as a
  client actor in `actor()` and provenance. The reservation covers credentials only (limit 23). Each refusal's
  `detail` is byte-identical to the invalid-credential `401` on the same path (no oracle); the trusted-header
  path has no such `401`, so it answers a plain detail naming no bearer. The reservation fails closed where no
  router scope is present.

**Reserved subject `anonymous` (restact#276).** The reservation list beside `client:` also holds the exact subject `anonymous`, unconditionally (not only while this ADR's feature is advertised): an absent `$owner` resolves to `anonymous` ([ADR-0111](0111-ownership-is-fixed-admin-reown.md) D1), so a credential naming it would own every ownerless object. It is refused `401` on every ordinary path, no oracle. A stored grant whose subject is `anonymous` never yields a delegated principal.

### D9 — Traces (part of `delegated-tokens`)

- **`$owner`.** An object created under delegation is owned by the subject (the existing rule, since the
  subject is the principal), so the agent stops owning what it builds for a user.
- **Verb history** ([ADR-0089](0089-verb-deployment-history.md)). A deployment or rollback made under
  delegation records `deployedVia` (the actor id) beside the existing `deployedBy` (the subject), on the
  current version and on each history entry it later becomes. The grant id is never in a history
  representation (a verb's writers need not be the grant's subject); the host keeps it beside the entry as
  server-side state for D6 c's rollback rule.
- **Verb `meta`.** `boundVia` while the verb is stamped (D6 c).
- **Lifecycle and auto-published events.** The payload gains an optional `actor` member when the mutation ran
  under delegation: on a server advertising `delegated-tokens`, writes made by the delegated request itself;
  on one also advertising `identity-actor`, writes in every frame D6 binds, stamped frames included. Event
  names are unchanged (`onCreate`, `onChange`, `onDelete`), and `subject` keeps its meaning: the principal the
  write ran as.
- **Telemetry** ([ADR-0100](0100-observability-tracing-otlp.md); reference host, not normative).
  `restact.caller.kind` gains `delegated` (amending ADR-0100 D4's closed list); the auth span and the access
  log gain `restact.auth.actor` and `restact.auth.grant_id`, neither ever a metric attribute (cardinality).
  Telemetry is the operator's; apart from the subject's own grants API it is the only place a grant id appears.

### D10 — The provenance facet (`object-provenance`)

`GET /act/<obj>?meta=provenance` returns `created` and `updated` members, each `{subject, actor?, at}`; the Delegation
draft (§The provenance facet) specifies the shape.

- It covers every committed mutation of the object, not only delegated ones: data-plane and capability writes,
  blob writes, `$policy` and `$owner` writes. It is committed atomically with the write it describes.
- `subject` is the principal the write ran as, the same meaning as the event payload's `subject` (in an
  authority-switched frame or a hook, the owner). `actor` appears only for a write made under delegation.
  **No grant id appears**: provenance is readable by the object's readers, and a grant id would link every
  object the agent touched back to the user whose grant it is.
- An object last written before the feature existed returns no `created` or `updated` member.
- **What it discloses.** The facet never names the frame originator, but it does name the **actor** of a
  delegated write in an authority-switched frame or a hook: when the agent, acting for alice, invokes bob's
  `runs_as=owner` verb, bob's object records `subject: bob` and the agent's actor id. ADR-0084 put
  frame-originator disclosure behind a deploy grant; the actor is disclosed without one. Honest limit 16 lists
  every audience.
- It is read-gated by the object's own `read`, answering `404` or `403` exactly as a `GET` of the object would,
  and is a facet only, never surfaced in the representation.
- **Why a separate token.** The facet is optional storage for a host; a server can implement delegation without it.

### D11 — `identity.actor()` (`identity-actor`)

The `identity` interface gains one method, `actor: func() -> option<string>`, in the
`rest-act:plugin@0.1.0` package, added the way `groups()` (`caller-groups`) and `invoker()`
(`identity-invoker`) were: a new method on an existing interface behind its own token, with no world or
package version change. The WIT doc comment in `wit/identity.wit` is the contract.

- It returns the fixed string `delegated` for a frame a delegation bounds, unless the operator discloses real
  identities ([ADR-0173](0173-pairwise-caller-identity.md)): then, for a principal actor its subject and for a client
  actor `client:<random>`. It returns `none` for any frame no delegation bounds, **including frames under the actor's own bearer**. The exception is a switch into
  stamped code, which carries the stamp's actor (D6 c).
- It is threaded through composition, authority-switched frames, hooks fired by a delegated write, firings of
  registrations made under delegation, and asynchronous operations started under one. It never discloses the
  delegating subject.
- **It is ambient**, not behind a deploy-time grant. Its primary consumer is a refusal (an approval verb that
  checks `actor() != none`), and a refusal that depends on a deploy flag fails open when the flag is forgotten:
  a frame without the grant would read `none`, the same answer as "not delegated". The cost is the ambient
  disclosure ADR-0084 declined for `invoker()` (limit 16).
- **Where the refusal is structural.** A refusal by `actor()` is structural only for verbs and records the
  delegating subject can neither deploy, roll back, re-policy nor write directly. Under a write grant the agent
  is the subject, so it could otherwise redeploy the approval verb without the check, roll it back to a
  version that predates the check (strict binding exempts rollback,
  [ADR-0030](0030-object-binding-modes.md)), or write the approval record through the data plane. Approval
  verbs, and the records they guard, therefore belong under a different owner (limit 10).
- **Runners and native verbs.** The js-runner and the py-runner expose `caller.actor()`.
  `NativeCtx` has `actor()`, so native verbs see what guest verbs see; the real actor is
  `NativeCtx::real_actor()` ([ADR-0173](0173-pairwise-caller-identity.md)).

### D12 — Discovery, configuration, reserved paths

**Four independent tokens.** `delegated-tokens` (D1 to D7, D9, D13); `delegated-client-actors` (D8; requires
`delegated-tokens`); `identity-actor` (D11 and the actor in frames, D6 a and D9; advertised only alongside
`delegated-tokens`); `object-provenance` (D10; usable without delegation). A fifth, `delegated-prefixes`, is
named for the later amendment; its absence tells a client that `prefixes` is refused (D1).

**`serviceConfig.delegation`**, present only when `delegated-tokens` is advertised: `tokenTtl`
(`{defaultSeconds, maxSeconds}`, reference 900/900), `grantTtl` (reference 3600/2,592,000, i.e. 30 days) and
`revocationLatencySeconds` (the longest a revoked grant may still authenticate, a cache bound; reference 0).
The openapi schema declares the field. The grant ceiling serves long-lived standing grants for unattended
tasks; a consumer's own defaults are its choices under that ceiling.

**When it is advertised.** The reference host advertises `delegated-tokens` only when it can sign
(`RESTACT_JWT_SECRET` set, the same live-state rule as `path-scoped-tokens`) and the operator has not switched
delegation off. **Until then nothing is served**: the grants API (including `/act/tokens/grants/redeem`) and
`/act/tokens/exchange` answer `404`, and authentication refuses every delegated token with `401`, so no grant
or client secret can be minted before its enforcement exists.

**The off switch fails closed.** `RESTACT_DELEGATION` is trimmed and compared without case: unset or `on` means
enabled (when signing is possible), `off` means disabled, and any other value (an empty value, `0`, `false`,
`no` included) refuses boot, naming the variable. That is an exact recognized set like the host's other
switches (`env_bool`), except that an unrecognized value is refused rather than read as one of two states.
- **What off means.** Every grant is not live for authentication, the exchange, redeem, registration firings
  (skipped and logged) and stamped switches and hook firings. The token is withdrawn and the routes answer `404`.
- **Off revokes.** A server that boots with delegation off marks every stored grant revoked before it serves a
  request (in the shared store on a multi-node backend); if the revocation cannot be committed it refuses to
  boot. A pending asynchronous operation started under delegation is not resumed. Switching delegation back on
  therefore revives nothing: every user re-grants and every client actor signs in again.
- **Multi-node.** A node booted off revokes grants for every node, and a node running off treats every grant as
  not live, even one another node created after it booted. Mixed settings fail closed.

**Reserved paths.** The object paths `tokens/grants` (and everything beneath it) and `tokens/exchange` under
`/act/` are reserved on every server, whether or not it advertises delegation, as `/act/tokens/sub` is: an object
created there while the feature was off would otherwise be shadowed when it turned on. The routes are static,
beside the `/act/{*path}` wildcard.

### D13 — Secret values stay the user's to type

On a server that also advertises `secrets-management`
([ADR-0087](0087-secrets-backend-and-mediated-mount.md)): a delegated `PUT` carrying a `value` member on a
mount path is refused `403` `delegation-bound`. Creating the reference (metadata, no value) is allowed, and so
is wiring a connector to it. Keys are always typed by the user; the agent may create the empty slot and wire it.

## Channel reach

- **The user (web UI)** is the only party that creates, lists, renews, upgrades and revokes grants (D2), and
  the only one that confirms an elevated verb or hook an agent installed, by re-saving it (D6 c).
- **An in-app agent** acts as the user within the grant's bounds (D4 to D6). It cannot re-exchange a delegated
  token and cannot create or renew grants or mint sub-tokens, under delegation or with its own bearer while it
  is a live grant's actor (D7). Approval verbs can refuse it via `actor()`, structurally only where it cannot
  rewrite them (D11). It can register schedules under a write grant, which stop with it (D7). It cannot write
  secret values (D13).
- **A plugin agent** is the same, through a client actor (D8).

## Interactions

- **[ADR-0108](0108-verbs-private-by-default.md).** A deployment under delegation is a deployment by the
  subject: the verb is born owner-only, owned by the subject, and `exec` behaves as it does for the subject. Conditional verb management, `verb-reference-deployment` and the
  partial-policy rule (ADR-0108 D14) are unaffected.
- **The elevated-`llm` rule and spend** ([ADR-0095](0095-typed-connectors-llm.md) D6.5). An elevated verb
  importing `llm` makes its `execute` policy the spend policy of its connectors, and a delegated owner satisfies
  `execute: ["owner"]`, so the user's agent can spend through the user's own elevated `llm` verbs. **The budget
  plane bills the subject**: under delegation reserve and reconcile key on the subject, so a per-agent `subCeilings` entry never sees the agent's delegated spend (bounded by the user's
  ceiling and the root's, limit 14). No actor ceiling is added. `actor()` lets such a verb refuse an actor only
  where the agent cannot rewrite the verb (D11); under a write grant the agent can deploy its own elevated `llm`
  verb as the user, which is stamped (D6 c), so it stops with the grant but spends while the grant lives.
  Reserve and reconcile key on the subject the budget's owner reads (pairwise by default), not the real label
  ([ADR-0174](0174-llm-budget-keys-follow-the-owners-subject.md)).
- **Strict object binding** ([ADR-0030](0030-object-binding-modes.md)). The ancestor-ownership check is
  evaluated for the subject. The rollback exemption is unchanged, one reason `actor()` is structural only for
  verbs the subject cannot roll back (D11).
- **Verb subscriptions** (ADR-0110). The registrant of a subscription made under delegation is the subject,
  attenuated; both read gates apply; a dead grant, or a read-only one whose target is an
  action, skips the delivery (D6 b).
- **`identity.invoker()`** (ADR-0084) is unchanged. Under delegation the frame originator is the delegated
  principal, so a granted verb reads the subject.
- **Runs-as-owner cost** (draft §Execution identity: cost goes to "the real caller"). The real caller of a
  delegated request is the subject, so the agent's delegated work is charged to the user's quota.
- **ADR-0092.** Sub-tokens and delegated tokens are disjoint; neither can create or use the other (D7).

## Normative text

The rules above live in the Delegation draft: §Delegated tokens (D1 to D7, D9, D12, D13, with the delegated-request
rule that a delegated request runs as its subject and the bounds follow every frame it causes, `delegation-bound`,
`boundVia`, `deployedVia` and the delegation actor of the `identity` interface, the reserved paths and the two
`urn:restact:` token-type URIs), §Client actors (D8), §The provenance facet (D10), §Path-scoped sub-tokens rule 2
(D7's converse) and §Security Considerations (a Delegation bullet stating the honest limits, chiefly what survives
revocation, and that a server accepting cookie-borne sessions on the grants API MUST apply its cross-site request
forgery defense there). The rest sit in three other drafts. The core draft keeps §Caller Identity (the `identity`
interface, which now names the delegation actor only as extension point E9) and §Verb declaration. The Events draft carries the hook
code-replacement rule in §Events, Triggers, and Scheduling (owner-only, including rollback) and the `actor` member of
the auto-published payload in §Publishing events (MAY carry `actor`, and MUST for a mutation made under delegation on a
server advertising `delegated-tokens` and `targeted-invalidation`). The Objects draft's §Deployment history and
rollback holds the history entry. The registry rows are
`provisional`; `wit/identity.wit` carries `actor()`.

**The exposure of the actor, stated per audience.** Provenance (D10) shows it to the object's readers; verb
history and `meta` (D9) to the verb's writers and `meta` readers; the event payload to the topic's subscribers;
`actor()` to every verb in a tree the delegated work reaches, including another owner's switched frames and
hooks (as the string `delegated` unless the operator discloses real identities, ADR-0173). No audience learns the grant id. The actor id is never the subject (D8), but a deployment's ids may name
a workspace. Unlike ADR-0084's case, the decisive consumer is a refusal, and a refusal behind a grant fails open.

## Alternatives rejected

- **Impersonation** (a token that is simply the user's): loses the second identity.
- **Plan matching or exact binding of policy acts**, and **rich authorization requests (RFC 9396)** to carry a
  plan: dropped; nothing is left to carry once plans are not enforced.
- **Bounds carried in the token (stateless).** It saves the per-request grant lookup, but revocation and a
  `PATCH` would then take up to the token's lifetime. The lookup is the price of revocation.
- **A write bit on sub-tokens.** Sub-tokens carry no actor, are minted by their own holder, and are confined to
  direct reads; changing that contract incompatibly takes a new token anyway (§IANA).
- **Refusing elevated code under delegation outright.** It is cheaper and purely a denial, but the agent could
  then build no elevated verb and no hook at all, and every such act would need a parity exception whose path
  back is the user's own click at build time. The stamp (D6 c) lets the agent build them and asks the user
  only when the grant ends.
- **Leaving hook code replaceable by any writer, stated as an honest limit.** A write share on a hook, which
  the agent can give its own principal under a write grant, would let its own bearer install code that runs as
  the hook's owner with no stamp, and the user's re-save would not remove the share. The owner-only rule closes
  this for every caller.
- **Accepting a workspace list in v1 and enforcing it only at the request's target.** A verb inside the list
  that writes outside it, run as the user, escapes it. The list is refused, never accepted unenforced (D1).
- **Subject-only attenuation.** Simpler (ADR-0092's default) but it drops `role:`, `group:`, `scope:` and
  `claim:` grants and breaks "the user's own permissions" (D1).
- **Re-reading roles from the identity provider on each request.** The host has no directory and no call path
  to the IdP; the snapshot, re-captured on renewal, is the honest substitute.
- **A grant secret for principal actors too**: redundant with the actor's bearer and one more secret to leak.
  **The grant id as the whole credential**: ids are not secrets.
- **The grant id in reader-visible traces** (a provenance `grant` member, history `deployedGrant`): it would
  link every object the agent touched to the user whose grant it is (D10).
- **`actor()` behind ADR-0084's deploy grant**: it fails open for its main consumer (D11).
- **`/act/grants` at the top level**: it would shadow an application's `grants` object; `/act/tokens/` is claimed.
- **Errors in RFC 6749's shape and statuses**: this protocol has one error contract; the `error` member keeps
  OAuth libraries working.
- **A host "no self-grant" rule** (refusing a delegated policy write naming the actor's own principal). It is
  incomplete (a share by role, group, to the public, or to another principal the actor controls achieves the
  same), so it would suggest a containment the host does not provide. D7's actor rule stops the minting step
  instead; refusing the share itself was declined too.
- **A durable "was ever an actor" mark that forbids minting forever**: it would permanently strip the minting
  ability from any human ever named as another's actor, to close a window already bounded by a share the user
  can see and remove.
- **An off switch that only withdraws the token**: every unexpired grant, client secrets included, would come
  back when the switch was turned on again (D12).
- **A plain client secret with no rotation**: a 30-day, renewable, unbound bearer-equivalent whose theft would
  be invisible (D8).
- **A `may_share` setting on write grants**: declined; a write grant covers `$policy` and verb `policy` writes
  (limit 18). Ownership is not among them: it is fixed (ADR-0111).
- **Counting delegated spend against the agent's own sub-ceiling too**: declined; it would add an actor-keyed
  comparison to ADR-0095's reserve (limit 14).
- **Stamping ordinary verbs the agent changed**: declined; it would pause the user's own automation that ran
  them when the grant ended (limit 19).

## Consequences

**A change beyond delegation.** D6 c's hook rule narrows who may replace or roll back a lifecycle hook's code,
from anyone with write on it to its owner, for every caller on every server advertising `lifecycle-hooks`.

Conformance: `AUTHZ/DELEG-*` and `AUTHZ/HOOK-CODE-OWNER-ONLY`, gated per token, on both executor backends. Each
enforcement site is attacked by mutation (a check that is deleted must fail a case).

### Honest limits

1. **Revocation stops delegated requests and the elevated code installed under the grant. It does not undo the
   rest.** After a grant ends:
   - **Stopped:** delegated tokens at their next request (within `revocationLatencySeconds`); schedules and
     subscriptions made under the grant (D6 b); elevated verbs and hooks installed or changed under it, however
     triggered (D6 c); registrations the actor made with its own credential that target those verbs.
   - **Survives:** the data the agent wrote; **shares it made** (`$policy`), including shares to the agent's own
     principal, which then uses them with its own bearer and, once it is no live grant's actor, may mint over
     them (D7). The user can remove a share herself. The agent can share but never give away: ownership is
     fixed (ADR-0111), so no ownership change survives (limit 18). Also **ordinary, non-elevated verbs it
     deployed or changed**, which run as whoever calls them: harmless to another caller, but when the user, or
     automation she made herself (her schedules, hooks or elevated verbs), runs one, the agent's code runs as
     the user with no actor (limit 19). Also **connector wiring it made** (D13 keeps secret values the user's).
   - Requests and operations already in flight complete (limit 7).

   Mitigations sit with the consumer: Ask mode (read-only, host-enforced); a tripwire on sharing, permission
   changes and connections (the harness enforces it, a plugin has none, limit 18); and `deployedVia`,
   `boundVia` and provenance's `actor`, which make the agent's work findable.
2. **Role snapshots go stale.** A role removed after a grant was created or last renewed keeps working until
   the grant expires or is renewed. This is worst with an external OIDC provider, but HS256 and brokered tokens
   are snapshots too, and grants lengthen the window to the grant's lifetime (up to 30 days).
3. **No user directory.** Removing a user at the identity provider does not revoke their grants; their agent keeps
   acting for them until expiry, or until the operator refuses the user or the agent with `restactd subject refuse`
   ([ADR-0225](0225-an-operator-can-refuse-a-subject.md)). The off switch (D12) fails closed and revokes every grant,
   client secrets included. Rotating the signing key stops principal actors' tokens but does **not** stop client
   actors, whose secrets do not depend on the key.
4. **Signing key required.** An external-OIDC-only deployment must also set `RESTACT_JWT_SECRET` to offer
   delegation.
5. **Trusted-header deployments.** A request carrying both the proxy's identity headers and a delegated token is
   refused (D4), so delegation works only for requests that reach the host without the proxy's identity
   headers; a proxy that injects identity on every request makes delegation unusable behind it.
6. **Restoring a backup** taken before a revocation (or before an off-switch boot) brings that grant back. There
   is no grant epoch.
7. **Requests and operations already in flight complete** after revocation. Registrations stop at their next
   firing, and stamped code at its next switch or firing.
8. **A client actor's identity is possession of a secret** on the user's machine. Rotation turns a theft into a
   revocation at the next exchange; it does not prevent the theft. Where no credential store binds access to one
   program, the secret sits where the agent's own tools, running as the same OS user, may read it (D8 makes the
   client say so; nothing prevents the read). **The short-lived delegated token is exposed too**: if the client
   hands it to a bridge through a file, the agent's own tools can read that file for up to 15 minutes.
9. **The actor's own grants do not apply under delegation.** A verb whose `execute` names only the agent's
   principal refuses the agent acting for a user. This is by design.
10. **`actor()` alone does not make a refusal structural.** Under a write grant the agent can redeploy, roll
    back or re-policy any verb the user may, and write directly to any record the user may (D11). A refusal is
    structural only where the verb and its records sit under a different owner.
11. **No workspace list in v1.** A grant reaches everything the user can reach. The bounds are the ceiling,
    expiry, revocation and read-only.
12. **The ceiling is the user, and the user is the subject.** The agent's delegated work is charged to the
    user's quota and runs with every grant the user holds through a role or a group (D1 snapshot).
13. **Read-only blocks changes only.** In Ask mode, opening a view can still spend or send wherever a view can.
    In the standard a function can do neither (D5), so the exposure is embedder code a read reaches,
    chiefly native verbs; a later feature giving a function an outbound path is not blocked by read-only.
14. **A runaway delegated agent is stopped only by the user's and the workspace's budgets.** The budget plane
    bills the subject (Interactions): what an agent spends for a user counts against that user's sub-ceiling and
    the budget's root ceiling. The agent's own sub-ceiling never sees it, and an agent acting for several users
    can spend up to each one's limit within the root total.
15. **Elevated code the agent builds pauses with its grant.** For a `runs_as=owner` verb or a hook installed or
    changed under a grant: the grant ending (expiry, revocation, the off switch) pauses everything stamped,
    functions included; the switch to read-only pauses stamped actions and hooks, while stamped functions keep
    running. A re-save by the user ends the pause for good (D6 c), and so does her own rollback to a version the
    agent deployed.
16. **The actor is disclosed widely.** It reaches the object's readers, the verb's writers and `meta` readers,
    the topic's subscribers, and every verb a delegated tree reaches, other owners' included (D10, Normative
    text). Deployments' actor ids may name a workspace. The provenance facet is gated only by the object-level
    read test a `GET` applies, so a reader whose per-property ACL hides every value still gets the record (who
    wrote last, when, and the actor): a reference-host note, not a normative change.
17. **Standing work is not refused.** Under a write grant the agent can register schedules and subscriptions;
    they stop with the grant, but starting one is not refused (D7).
18. **Shares outlive the grant, and a plugin has no host brake on sharing.** A write grant also writes `$policy`
    and verb `policy`, so the agent can share the user's items and open the user's verbs to others, including
    its own principal. Revocation undoes none of it; the user can remove a share herself. The agent can share
    but never give away: ownership is fixed (ADR-0111), so a delegated write naming a different `$owner` or
    verb `owner` is `403`. A harness may brake sharing with its own tripwire; a plugin has nothing but the
    coding agent's classifier. What the host still enforces is D7's rule: while the agent is a live grant's
    actor it cannot mint a grant or a sub-token over what it was given.
19. **An ordinary verb the agent rewrote keeps running as the user through the user's own automation after
    revocation.** Ordinary verbs run as their caller and are not stamped. When the user's own schedules, hooks
    or elevated verbs run one the agent changed, the agent's code runs as the user, with no actor, for as long
    as that automation runs it. History's `deployedVia` shows which verbs the agent last deployed; only a
    re-deploy or rollback by the user removes the agent's code.
20. **D6 c relies on ownership being fixed.** The stamp is cleared only by a non-delegated write of the owner or of
    the grant's subject, and since
    ADR-0111 no write changes an owner, so the owner at the time of a write is the owner at any time. An
    operator `admin-reown` is the one ownership change; it clears the stamp it moves.
21. **The reference host's exchange and redeem rate limits are coarse.** The source is the TCP peer, so every
    caller behind a proxy shares one source and `X-Forwarded-For` is never read (it is the caller's own claim);
    an IPv6 peer is keyed by its /64 and an IPv4-mapped one by its IPv4 address. A shared source reaches its
    budget sooner, which costs those callers only a `429` in place of a failure, never a valid proof. State is
    per process (N nodes give N times the budget; a restart clears it). At most 10,000 keys are tracked per
    window, and while the map is full of live windows a failure from an untracked key answers `429` (fail
    closed). The limiter does not shed load: a limited key's failing request is still fully evaluated, so
    protecting the host's CPU or store from a flood is the operator's proxy's job.
22. **A router served without connect info rate-limits every caller as one source.** The limiters key on the
    TCP peer; a router built in-crate without connect info supplies none, so every caller shares one `unknown`
    bucket. No public API builds such a router (`run`/`run_default` always supply it), so this bites only
    in-crate construction such as the host's own tests. A shared budget costs callers a `429` in place of a
    failure, never a valid proof.
23. **A `client:` string can still appear in a stored subject slot.** Ownership is fixed (ADR-0111), so no write
    sets an owner to `client:abc123` (D1 refuses any change of owner; `admin-reown` refuses `to: "client:…"`).
    A `client:` string in an owner slot can therefore only be data written where the reservation did not apply
    (before ADR-0111, or while delegation was off, below), where it keeps its subjects; `runs_as=owner` frames and the provenance `subject` read it, and `caller.actor()` is null unless a
    delegation bounds the frame, and then it is what D11 returns. **Consumers MUST identify a client
    only by the `actor` value, never by a subject's prefix.** The provenance, event-payload and `actor()` values
    are bare id strings: a value names a client exactly when it begins with the bytes `client:` on a server
    advertising `delegated-client-actors`, which is safe because D8 refuses every credential carrying that
    prefix. In the grants API use `actor.kind == "client"`. Lookalike prefixes (Cyrillic `с`, `Client:`,
    full-width forms) are ordinary subjects and not clients. The reservation applies per node and over time:
    data written while delegation was off (or the signing secret absent) keeps its subjects, and a mixed-posture
    cluster on a shared store can hold and serve them. On an embedder's custom routes an authentication error
    (including this refusal) degrades to the anonymous principal rather than `401`; an embedder that
    re-verifies bearers itself MUST apply the same rule.
24. **D7 binds an actor from its first exchange, not from being named.** Until a principal first exchanges a
    grant, its own bearer may mint sub-tokens (up to 900 s) and grants (up to 30 days); they keep working
    afterwards and reach what that principal can reach when used, including shares the actor later gives itself
    under the grant. The line moved from naming, which the subject controls, to the first exchange, which the
    actor controls; the actor gains no capability, since it could always mint before being named. The bound is
    unchanged: shares the user can see and remove (limit 18). **Exchanging is accepting**: an actor that
    exchanges a grant id it did not expect is bound until that grant ends, and its subject can renew it without
    limit. D3's `subject` check comes after the exchange, so an actor should exchange only grant ids that the
    user it serves gave it.

### Obligations on consumers

- **A "keep what the AI built" step.** When an agent's grant ends, every elevated verb and hook it installed
  pauses, functions included; a switch from Auto to Ask pauses stamped actions and hooks. A consumer finds them
  through `meta`'s `boundVia`, offers to keep them before the grant ends, after it ends and at a switch to Ask,
  and keeps one by a re-save with the user's own credential (an unchanged `PUT …:verb/policy` suffices).
- **Approval verbs under a different owner** from the subject, with their records (D11, limit 10).
- **Its own brake on sharing.** The host refuses no share under a write grant (limit 18).
- **Spend.** A per-agent `subCeilings` entry does not see delegated spend, and no host setting bounds a
  delegated agent below the user's own sub-ceiling (limit 14).
- **The user's own automation.** History's `deployedVia` is how a consumer shows which verbs an agent rewrote
  (limit 19).
- **The exchange's `subject`** is checked by a sidecar serving several users before it uses a token (D3).
- **Client sign-in** (D8): relay to a loopback IP literal only; show the label as plain text beside the
  host-assigned id; serialize exchanges, storing each rotated secret before using the token; keep the secret in
  a per-program credential store where one exists, otherwise tell the user the agent's own tools may read it.

### Not decided here

- A workspace list (`delegated-prefixes`, restact#312).
- Honoring delegation issued by an identity provider (an external `act`).
- Grants created by anyone other than their subject, such as an administrator.
- Actor-side listing or relinquishing of grants (see D7's constraint on relinquishing).
- Narrowing per exchange.
- A grant-bound SSE stream, and delegated use of embedder routes. (Delegated use of the MCP facet is decided by [ADR-0188](0188-mcp-facet-admits-delegated-tokens.md).)
- Per-subject operator revocation, and a grant epoch across a restore.
- A host refusal of direct delegated writes to chosen objects (no standard marker exists).
- Recording verb `policy` and property writes in history (`boundVia` and telemetry carry them).
- Delegation depth beyond one: never allowed.

## References

- Extends ADR-0044, ADR-0039/[ADR-0045](0045-schedules-and-subscriptions.md) and ADR-0110 with D6; additive
  sibling of ADR-0092, whose rule 2 it amends (D7); amends draft §Caller Identity a second time after
  ADR-0084 (`invoker()` is unchanged) and [ADR-0027](0027-caller-identity-capability.md)'s interface gains a
  method; adds one field to ADR-0089's history entries and one to verb `meta`; amends ADR-0100 D4's closed
  `caller.kind` list. Interacts with ADR-0108, ADR-0030, ADR-0087, ADR-0093, ADR-0094, ADR-0095 D6.5 and
  ADR-0050 as stated above. Ownership is fixed by ADR-0111.
- RFC 8693 (token exchange), RFC 8252 and RFC 7636 (loopback sign-in with PKCE), RFC 9700 (secret rotation).
