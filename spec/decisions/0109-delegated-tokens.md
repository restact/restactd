# ADR-0109 — Delegated tokens: a user's grant, exchanged by an agent, carrying both identities

- Status: proposed (becomes accepted when the implementing PRs merge)
- Date: 2026-10-06. Revised four times the same day: after the consumer's owner ruled on the
  first draft's nine open questions and an adversarial security review of that draft, after he
  ruled on the revision's three, and after each of two re-reviews of that revision.
- Feature tokens: `delegated-tokens`, `delegated-client-actors`, `identity-actor`, `object-provenance`
- Approval: this is a change to the standard. Its text needs the consumer's owner's approval before
  any implementation starts. His rulings of 2026-10-06 settled every question this record raised:
  items 13 to 16 answered the first draft's nine, and items 17 to 20 answered the revision's three
  and accepted the cost of D6's stamp. The decisions below follow them. He approved the full text,
  including D6 c's owner-only rule for hook code, which changes the base standard for every
  caller ([question 13](#questions-for-chris)), on 2026-10-06 (item 22).

## Context

- **Every bearer carries its principal's complete authority.** Draft §Authentication defines one
  kind of caller: a principal with a subject and optional scopes, roles, groups and claims. Draft
  §Execution identity runs every verb as that caller ("a verb can do nothing the caller could not
  do directly"). The one narrowing credential is the path-scoped sub-token
  ([ADR-0092](0092-path-scoped-sub-tokens.md)). It is read-only, carries no second identity, and,
  after ADR-0092's amendment, reaches only direct reads of stored representations, never a verb.
- **So an agent can act only as itself.** The consumer (stackumi) runs two agents: an in-app
  sidecar that drives the HTTP API under its own principal (`agent:<wsid>:<slug>`), and a Claude
  Code plugin that drives it through the verbsmith bridge under a minted bearer. Neither can act
  for the user who asked it to. The host cannot tell "the agent, for Alice" from "the agent".
  Every trace (`$owner`, verb history `deployedBy`, event `subject`, `enduser.id`) records one
  identity. The consumer's channel-parity rule (its ADR-0052) requires the user, the sidecar and
  the plugin to reach every feature's outcome. That cannot hold while the agents act as
  principals the user had to share things with.
- **The consumer's rulings.** Its owner ruled on 2026-10-03 (ruling 1) for:
  - delegated tokens carrying both identities (`sub` = user, `act` = agent);
  - bounds of only four kinds: the user's own permissions, expiry, revocation, and an optional
    workspace list;
  - no per-request plan matching and no exact binding of policy acts;
  - an Ask/Auto switch in the consumer's UI.

  He approved in principle "token exchange + actor recorded in provenance and events" as a
  standard change. On 2026-10-06 he ruled further:
  - (item 2) no passing delegated permission on, whether as grants, sub-tokens or further
    exchange, and the host must enforce it (the consumer calls this PX-3);
  - (item 3) the in-app agent never calls approval verbs and never starts a task or standing
    grant without the user's click (PX-4, PX-5);
  - (item 9) include a read-only flag, so the consumer's Ask mode is enforced by the host;
  - (item 10) include `identity.actor()`, so approval verbs refuse a delegated caller by
    structure, not by convention;
  - (item 13) no workspace list in v1. The field is reserved and refused, never accepted
    unenforced;
  - (item 14) read-only blocks changes only, not outbound or model calls;
  - (item 15) expiry, revocation and read-only follow the agent's work into hooks, schedules and
    subscriptions;
  - (item 16) the draft's other recommendations stand;
  - (item 17) code the agent installs that runs as the user pauses when its grant ends or turns
    read-only (under read-only, stamped actions and hooks only: D6 c, item 14), until the user
    re-saves it;
  - (items 18 to 20) no separate sharing setting on a grant, no agent-side spend ceiling under
    delegation, and no stamp on ordinary verbs. Each is an honest limit.
- **Prior art.** RFC 8693 (OAuth 2.0 Token Exchange) defines delegation as distinct from
  impersonation:
  - a delegated token names the subject in `sub` and the acting party in an `act` claim;
  - only the outermost `act` is the current actor, and any nested `act` is history (§4.1).

  The consumer's research in its v1 proposal found no ratified agent on-behalf-of standard.
  Entra OBO, Entra Agent ID, Transaction Tokens, ID-JAG and MCP authorization were each checked.
  This record therefore uses RFC 8693's request and claim shapes, and defines everything else
  itself.
- **The lesson this record must not relearn.** ADR-0092 first gated sub-tokens at the top-level
  handler. That leaked through every path the handler does not see:
  - verb invocation and guest bindings;
  - `runs_as=owner` frames;
  - SSE, `?meta=` facets and embedder routes.

  ADR-0092 fixed the leak by narrowing sub-tokens to direct reads. A delegated token must invoke
  verbs, so that narrowing is not available here. The review of this record's first draft found
  the same lesson one level up: a bound checked only on the delegated *request* is escaped by
  *code* the request installs, which anyone can later trigger, and by the agent's own bearer. D6
  binds that code to its grant, and D7 binds the agent's own bearer while it holds a grant.

## Decision

### D1 — The grant

A **grant** is a durable, server-held record. With it, one principal (the **subject**) lets one
**actor** act for them, within bounds. Its fields:

| Field | Meaning |
|---|---|
| `id` | opaque, at least 128 random bits. An identifier, not a credential: exchanging needs the actor's proof (D3). |
| `subject` | the creating principal's subject. Immutable. |
| `actor` | `{"kind":"principal","sub":"<subject>"}`, or `{"kind":"client","id":"client:<random>","label":"<text>"}` (D8). Immutable. |
| `read_only` | boolean. Defaults to `true` when the request omits it. |
| `snapshot` | the creating credential's roles, groups, scopes and scalar claims, captured at creation and re-captured at every `PATCH`. Never returned on the wire. |
| `created_at`, `expires_at` | `expires_at` ≤ `created_at` + the advertised `grantTtl.maxSeconds` (D12) |
| `label` | optional display text, at most 200 characters |
| `last_used_at` | the time of the last successful exchange (SHOULD) |
| `exchanged_at` | the time of the grant's first successful exchange. Server-held: set once, never changed or cleared (a `PATCH` keeps it), never on the wire. D7 binds an actor only once this is set (amendment of 2026-10-07, E1). |
| `secret_hash` | client actors only (D8): the hash of the current grant secret. Never returned on the wire. |

- **Only the subject's own ordinary credential manages a grant.** It must be non-anonymous, and
  neither a sub-token nor a delegated token (D7).
- **An actor equal to the subject is refused** (`400`).
- **A server MAY restrict which principals may create grants** (an operator setting).
- **The snapshot is how the ceiling is "the user's own permissions".** A subject-only
  attenuation, which is ADR-0092's default, would lose every grant the user holds through
  `role:`, `group:`, `scope:` or `claim:`. The consumer gates real features on `role:user`: app
  registration, member enrollment and the agent Reach view all use it
  (`scripts/seed-workspace.sh` in the consumer). The snapshot is never wider than the credential
  that created or last renewed the grant.
- **`prefixes` is reserved (ruling 13).** A workspace list is a later amendment, under its own
  token `delegated-prefixes` (see [For the workspace amendment](#for-the-workspace-amendment)).
  Until a server advertises that token:
  - it refuses any grants request that carries a `prefixes` member, whatever its value, with
    `400` `invalid-input` ("workspace prefixes are not supported by this server");
  - it treats a stored grant that carries `prefixes` (after a downgrade or a restore) as **not
    live** everywhere D3, D4 and D6 check liveness.

  A list is never accepted and left unenforced.

### D2 — The grants API

All routes live under the `/v1/tokens/` namespace, which `POST /v1/tokens/sub` already claims
(D12). The wire uses snake_case, matching the sibling sub-token endpoint.

| Request | Result |
|---|---|
| `POST /v1/tokens/grants` | `201` with the grant. Body: `actor` (a subject) or `client` (D8); then `read_only?`, `ttl_seconds?` (clamped to `grantTtl.maxSeconds`, never refused) and `label?`. |
| `GET /v1/tokens/grants` | `200`, the caller's own live grants, newest first, paginated as draft §Collections defines |
| `GET /v1/tokens/grants/{id}` | `200`, or `404` when the grant is absent, expired, revoked, or not the caller's (one answer for all, so there is no existence oracle) |
| `PATCH /v1/tokens/grants/{id}` | `200`. Any of `read_only`, `ttl_seconds` (resets `expires_at` from now, clamped) and `label`. Re-captures the snapshot from the presenting credential. Narrowing and widening are both allowed: only the subject can call it. |
| `DELETE /v1/tokens/grants/{id}` | `204`; the grant is revoked. Again, or for another's grant: `404`. |

The following rules apply to every route above:
- An anonymous caller gets `401`.
- A sub-token or delegated caller gets `403` `delegation-bound` (D7).
- `POST` and `PATCH` by a principal that is the actor of any live grant it has exchanged get `403`
  `delegation-bound` (D7). Its `GET` and `DELETE` are unaffected: revoking is always allowed.
- Excess requests, or a per-subject cap on live grants, give `429` `quota`.
- A `prefixes` member gives `400` `invalid-input` (D1).
- No response ever carries `snapshot`, `secret_hash` or a pending client's `code_challenge`.
  Every response carries `Cache-Control: no-store`.

The consumer's "Active permissions" dialog is `GET` plus `DELETE`. Its Ask-mode approval is a
`PATCH` of `read_only: false`. Both run in the user's own browser session.

### D3 — The exchange (RFC 8693)

`POST /v1/tokens/exchange`, `application/x-www-form-urlencoded`, as RFC 8693 §2.1 defines it.

**Parameters**

| Parameter | Value |
|---|---|
| `grant_type` | `urn:ietf:params:oauth:grant-type:token-exchange` |
| `subject_token` | the grant id |
| `subject_token_type` | `urn:restact:params:oauth:token-type:grant` |
| `actor_token` | **the actor's proof.** For a principal actor, its own ordinary bearer (`actor_token_type` `urn:ietf:params:oauth:token-type:access_token`). For a client actor, the grant secret (`urn:restact:params:oauth:token-type:grant-secret`, D8). |

The two `urn:restact:` spellings are provisional and are fixed in the spec PR.

**Refusals, in this order**

1. A request with an `Authorization` header gets `400` `invalid_request`. The actor is proven only
   by `actor_token`.
2. `resource`, `audience` or `scope`, or a `requested_token_type` other than an access token,
   gets `400` `invalid_request`. Narrowing lives on the grant, not on the exchange.
3. When `actor_token_type` is the access-token type, the server **verifies** `actor_token`
   through its ordinary bearer verification first. A token that fails gets `401`. Only a token
   that verifies is then classified: a delegated token or a sub-token gets `403`
   `delegation-bound` (PX-3). Unverified claims are never read, so a forged token learns nothing
   beyond `401`.
4. The grant named by `subject_token` is loaded. An unknown, expired or revoked grant, or one that
   is not live (D1 `prefixes`, D12 off switch), gets `401` `invalid_grant`.
5. The proof is checked against what **the grant's `actor.kind`** requires, never against the
   type the caller declared:
   - a principal actor requires step 3's verified bearer, with `sub` equal to `grant.actor.sub`;
   - a client actor requires the grant-secret type, matching `secret_hash`.

   Anything else gets `401` `invalid_grant`. A client secret that matches one of this grant's
   superseded secrets also **revokes the grant** (D8), then gets `401`.

Steps 4 and 5 answer identically, in status and body. Their causes are indistinguishable on
purpose.

**Rate limits.** The endpoint is rate-limited per actor and per source, with `429` `quota`. A
failed exchange counts against the presenting source and actor, never against the grant, so a
party that learns a grant id cannot exhaust its actor's refreshes. A limit never refuses a proof
that verifies; `429` replaces only a failure (stackumi ruling 34). A host MAY still evaluate a
limited key's failing request in full: the limit changes the answer, it does not shed load.

**Success** is `200`, sent with `Cache-Control: no-store`:

```json
{ "access_token": "…", "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
  "token_type": "Bearer", "expires_in": 900, "subject": "alice",
  "grant_secret": "…" }
```

- `subject` is the grant's subject. **The actor MUST check it** against the user it is serving
  before it uses the token. A sidecar principal can hold grants from several users, and a mixed-up
  grant id would otherwise act for the wrong one.
- `grant_secret` is present for a client actor only. It is the client's new secret, and it
  supersedes the one just presented (D8).

A successful exchange records `exchanged_at`, if it is unset, before it returns the token. The write
is conditional on the grant still being stored and live, so it never revives a revoked grant. On a
multi-node backend it is committed to the shared store. If it cannot be committed, the exchange
fails `500` and issues no token (amendment of 2026-10-07, E1).

**Errors** are Problem Details, as for every other route in this protocol, with one added member
`error` that carries the RFC 6749 §5.2 code (`invalid_request`, `invalid_grant`). OAuth client
libraries can then branch on it. Status codes follow this protocol's error table, not RFC 6749's:
an `invalid_grant` here is `401`, where RFC 6749 uses `400`.

### D4 — The delegated token and the delegated principal

**The token.** It is signed with the server's ordinary bearer key (in the reference host, HS256
under `RESTACT_JWT_SECRET`, the same key and the same `mint_hs256` signer that sub-tokens use).
It carries no `kid` header. The reference host's OIDC verifier falls through to its own signing
key only when a token has no `kid` (`host/src/oidc.rs:124`), so a `kid` would send delegated
tokens to the identity provider and break the feature. Its claims:
- `aud` containing the reserved value `restact-delegated`. This makes the token structurally
  distinguishable, exactly as `restact-subtoken` does for sub-tokens.
- `sub` = the grant's subject;
- `act: {"sub": <actor id>}`;
- `grant` = the grant id;
- `iat`;
- `exp` ≤ min(now + `tokenTtl.maxSeconds`, `grant.expires_at`).

A refresh is a fresh exchange.

**Recognition.**
- A server treats a credential as delegated only if it issued it through D3. An `act` claim on
  any other credential is ignored: it is not matchable and not recorded. IdP-issued delegation
  is not decided here.
- The precedence of authentication mechanisms is unchanged. A delegated token is recognized only
  where a bearer is the credential that authenticated the request.
- **A request that carries both a trusted identity header and a bearer whose `aud` contains
  `restact-delegated` is refused `401`.** Otherwise the proxy's identity would win and the
  request would run with none of the grant's bounds, silently. The reference host already refuses
  that kind of silent identity swap for OIDC (`host/src/lib.rs:2538-2546`). Reading `aud` for this
  refusal needs no verification, because it can only refuse.

**Per request.**
1. Verify the signature and `exp`.
2. Load the grant and check that it is live and has a recorded exchange, that
   `grant.subject == sub`, and that `grant.actor == act.sub`. Otherwise the request gets `401` `unauthorized`.
3. Build the **delegated principal**. Its subject is `grant.subject`, and its roles, groups,
   scopes and claims come from `grant.snapshot`.
4. Beside it, never on it, carry the **delegation record** `{actor, grant, read_only}`. At the
   edge it rides on the request; inside the invocation tree it rides on the frame, beside
   [ADR-0084](0084-identity-invoker.md)'s `invoker` (D6). It is never a field of `Principal`. A
   switch or a hook synthesizes a fresh owner principal with `..Default::default()`
   (`registrant_principal`, `host/src/wasm_exec.rs:531`), which would drop such a field silently.

**What the token itself never contributes.** Its own claims (`act`, `grant`, `aud`) are never
visible to a matcher or to `identity.claim()`. All bounds come from the stored grant on every
request, so a `PATCH` or a `DELETE` takes effect on the next request without a new token.

**The actor adds no authority.** Policy is evaluated as the subject. A matcher naming the actor's
own principal does not admit a delegated request.

**Liveness and caching.**
- Liveness is checked once, when the request is authenticated, and a request already in flight
  completes.
- A server MAY cache grant state, for at most the advertised `revocationLatencySeconds` (D12).
  A cached copy that shows no exchange is never trusted: it is re-read before a refusal for that
  reason and before the actor rule applies (amendment of 2026-10-07).
- On a multi-node backend ([ADR-0050](0050-postgres-active-active-backend.md)), grants live in
  the shared store.

**Why the stored grant is authoritative.** Whoever holds the signing key can already mint
ordinary bearers for any subject, so a forged delegated token gains nothing. It must still name a
live grant whose subject and actor match.

### D5 — The bounds: additional denials only

The bounds mirror ADR-0092's enforcement wording: they can turn an allow into a deny, never the
reverse.

**The ceiling.** Ordinary authorization is evaluated for the delegated principal. A request the
user could not make is refused exactly as the user's would be.

**Read-only: changes only (ruling 14).** A `read_only` grant admits only these:
- `GET` and `HEAD` of stored representations and facets;
- `GET` invocations of functions.

It refuses every other method:
- writes and deletes, including `$policy` and `$owner` writes;
- deployments, verb-property writes, and rollback;
- action invocations;
- registrations and operation cancellation;
- the token endpoints.

**What read-only does not block.** Whatever a read or a function reaches without changing
anything. In the standard as it stands, that excludes the two ways to spend or send:
- a `function` frame that calls `llm.complete` receives `forbidden-side-effect` (`wit/llm.wit`,
  ADR-0095 D4);
- mediated egress has no verb capability: it is embedder-facing ([ADR-0094](0094-mediated-outbound-call.md)).

What remains is embedder code a read can reach, chiefly native verbs (D7), and any later feature
that gives a function an outbound path. Read-only blocks neither (honest limit 13).

**Read-only needs no threading into frames.** A function cannot write: draft §HTTP Method
Semantics says "a `GET` is therefore side-effect-free end to end". A function tree cannot `set`,
`publish` or compose an action (`host/src/wasm_exec.rs:642-646`). So no frame that a read-only
request reaches can make a change. The exception is embedder code, which the host cannot vouch for.

**The refusal is `403` with a new `restact_code`, `delegation-bound`.** It is decided from the
request and the grant alone, before policy or existence is consulted, so it is no existence
oracle. Inside a frame, the guest sees the same error a policy denial gives it, with no new WIT
error case. The code lets the consumer's agent tell "the grant forbids this; ask the user" from
"the user may not do this".

### D6 — The bounds follow the work

ADR-0092's lesson, applied, and widened by this record's review: **code installed under a
delegation stays bound by it, whoever triggers it.** In v1 three things follow the work:
- the grant's **liveness** (expiry, revocation, the off switch);
- its **read-only** flag;
- the **actor**.

**(a) Frames the request causes.** These are composition hops, authority-switched frames
([ADR-0044](0044-runs-as-owner.md)), lifecycle hooks fired by a delegated write, and
asynchronous operations.
- Read-only holds there by function purity (D5). Liveness was checked when the request was
  authenticated (D4).
- What the host threads is the actor. The delegation record rides on the frame beside `invoker`
  and is never re-derived. It is unchanged across a `runs_as=owner` switch: the switched frame
  keeps its owner authority, as today, and carries the actor.
- A hook fired by a delegated write still runs under its registrant's authority, never the
  writer's (draft §Events). It carries the actor, and so do hook-to-write-to-hook chains.
- Composition is the same through both executor backends. The process-isolation worker's wire
  format gains the record. Today it carries no `sub_scope`, because sub-tokens never reach a
  worker (`host/src/lib.rs:2350-2361`).
- An asynchronous operation started under delegation completes under the bounds captured when it
  started, and carries the actor.

**(b) Registrations made under delegation (ruling 15).**
- A schedule or subscription created by a delegated request stores the grant id.
- Each firing runs as today, as the registrant's attenuated authority captured at registration
  (here, the subject), and carries the actor.
- A firing is **skipped** when its grant is not live, or when the grant is read-only and the
  target is an action.
- As in [ADR-0110](0110-verb-subscriptions-read-gate.md), the skip is final, is not redelivered,
  and is recorded in the operator log. The registration itself remains, and the subject may delete
  it.

**(c) Code installed under delegation: the stamp.** This rule closes the doors that the review
called C1. Without it, a write grant lets the agent leave behind code that runs as the user after
revocation, with no actor. It could trigger that code through its own bearer, its own schedule, an
anonymous `GET` of a public function, or a hook.
- **Stamping.** The host stamps a verb `elevatedUnderGrant: <grant id>` when a write made under
  delegation leaves it running as its owner or touches a lifecycle hook (a reserved `on…` name).
  The writes that count are:
  - a deployment or code replacement;
  - a rollback;
  - a `policy` write;
  - any other verb-property write.

  The stamp is host state, and it replaces any earlier stamp.
- **Checking.** The host checks the stamp's grant at every authority switch into a stamped verb,
  whoever the caller and whatever the path: a direct request, a composition hop, a registration
  firing, or an anonymous `GET` of a public function. It also checks at every firing of a stamped
  hook. The outcome:
  - **The grant is not live** (expired, revoked, or switched off). Every stamped verb pauses,
    functions included: the switch is refused `403` `delegation-bound`, and inside a frame the
    guest sees a policy denial. A hook firing is skipped and logged.
  - **The grant is read-only (ruling 15).** The same refusal applies to a switch into a stamped
    action and to every stamped hook firing, since hooks are actions. A switch into a stamped
    function proceeds. This is ruling 14's reading, that read-only blocks changes only: a function
    cannot change anything (D5), and in the standard today it can neither spend nor send (honest
    limit 13). Switching the grant back to write lets the stamped actions and hooks run again.
  - **The grant is live.** The switch or firing proceeds, and the frame carries the stamp's actor
    (D9, D11), even when someone other than the agent triggered it. Code the agent installed
    cannot launder the agent's acts into acts with no actor.
- **The actor's own registrations.** A schedule or subscription whose registrant is the stamp
  grant's actor, created with that actor's own credential while its target is stamped, records the
  grant. Its firings are skipped once that grant is dead, even after the target is re-saved. A
  standing registration that the agent set up for itself does not come back to life because the
  user later confirmed the verb.
- **Clearing.** The stamp is cleared when a non-delegated credential of the grant's subject, or of
  the verb's owner, makes any stamping write on that verb. A `PUT …:verb/policy` that changes
  nothing is enough. That write is the user's "keep this" confirmation.
- **Rollback re-stamps.** The host keeps the grant id with a version deployed under delegation, and
  with each history entry that version later becomes. This is server-side state and is never on the
  wire (D9). A rollback to such an entry, when it leaves the verb running as its owner or the verb
  is a hook, re-applies that entry's grant as the stamp. The exception is a rollback made with a
  non-delegated credential of that grant's subject: the user choosing that version is her "keep
  this". Without this rule, any other non-delegated rollback would re-install the agent's code
  unstamped, to run as its owner with no actor. With the hook rule below, only a verb's owner may
  roll back an elevated verb or a hook, so the rule reaches the case where the owner is not the
  grant's subject: for example, an ordinary verb a write grantee's agent deployed, which its owner
  later made elevated and then rolled back to. It also keeps the stamp from resting on who may roll
  back.
- **Hook code is the owner's to replace (a change to the base standard).** The draft already says
  that replacing the code of a `runs_as=owner` verb "MUST be performed by the owner" (§Verb
  declaration). This record extends that rule: replacing the code of a lifecycle hook, which runs
  under its owner's authority, MUST be performed by the owner. A rollback is authorized
  identically to a code replacement (draft §Deployment history), so a hook's rollback becomes
  owner-only too. Without it, a write share on a user's hook, including one the agent gave its own
  principal (limit 18), would let the agent's own bearer install new code that runs as the user,
  with no stamp, no pause and no actor. The user's "keep this" re-save would keep the share, so the
  agent could do it again at any time. The rule applies to every caller, not only to delegated
  ones (Consequences).
- **Visible trace.** While a verb is stamped, its `meta` property carries `boundVia: <actor id>`.
  It shows the actor only, never the grant id (D10's rule). A `policy` write is not a history
  entry, so this is how a user finds what an agent has elevated.
- **Cost, accepted (item 17).** When the agent's grant ends, every elevated verb and hook it
  installed pauses, functions included. When the grant turns read-only, the stamped actions and
  hooks pause and stamped functions keep running (ruling 14). A re-save by the user ends the pause
  for good (honest limit 15). A consumer needs a "keep what the AI built" step
  ([Consequences for consumers](#consequences-for-consumers)).

### D7 — Never-delegable acts, and surfaces refused under delegation

**PX-3, ruled and host-enforced.** A delegated principal is refused `403` `delegation-bound`
for:
- every method of the grants API (D2);
- the exchange, whether as the caller or as the `actor_token` (D3);
- client-actor redemption (D8);
- sub-token minting (`POST /v1/tokens/sub`).

Draft §Path-scoped sub-tokens' rule 2 gains the converse: a sub-token is refused `403` on the
grants API, and as the exchange's `actor_token`. A sub-token or delegated token in the exchange's
`Authorization` header is the D3 step 1 `400`, which comes first (amendment of 2026-10-07).

**The actor of a live grant it has exchanged may not mint, with any credential.** A principal that is the actor of
any live grant it has exchanged is refused `403` `delegation-bound` when it creates or renews a grant (`POST` or
`PATCH` on the grants API) or mints a sub-token, **even with its own ordinary bearer**. Without
this, delegated permission passes on in two steps:
1. under the grant, the agent shares the user's object to its own principal (it cannot give the object away: ownership is fixed, ADR-0111);
2. with its own bearer, it mints sub-tokens or grants over that object.

The consumer's agent principals need neither. Reading, listing and revoking its own grants stay
allowed. The rule binds any principal that has exchanged a live grant naming it (amendment of
2026-10-07, E1; being named binds no one), so a person acting for another person also cannot
create grants or mint sub-tokens of their own while that grant lives and they have exchanged it.

**The claim, stated exactly.** Neither a delegated request nor the actor of a live grant it has exchanged can mint
or extend a credential. What can survive is **access**:
- a share the agent made to its own principal stays usable by that principal with its own bearer;
- once that principal is no live exchanged grant's actor, it may again mint over that access.

Each such credential is bounded by the share and ends when the share is removed. An agent can
share but never give away: ownership is fixed (ADR-0111), so nothing outlives the share itself.

**PX-5, what the host enforces.** Only a subject's own credential creates a grant, so an agent
cannot create a grant. That is all the host enforces. Under a write grant the agent can register
schedules, which are standing work. They stop with the grant (D6 b), but starting one is not
refused. The consumer's "never starts a task without the user's click" is the consumer's to keep.

**Refused surfaces in v1** (ruling 16). These are refused outright under delegation, because the
bounds cannot be shown to hold there:
- **SSE subscriptions.** A stream outlives revocation, and its read gate runs once at subscribe.
- **The remote MCP facet** ([ADR-0093](0093-remote-mcp-facet.md)). It is refused for sub-tokens
  already, and the consumer's agents use the verbsmith bridge over HTTP instead.
- **Embedder custom routes.** The host cannot know what they touch.
- **The administrative routes** (`/admin/reset`, `/admin/checkpoint`). They are host
  administration, not an application outcome.

**Native verbs are not refused.** They are embedder code, invoked through the ordinary verb path,
so the edge's read-only rule refuses their actions. They gain `actor()` like any verb (D11). Under
delegation, `NativeCtx::header` withholds `Authorization`, so a native verb is never handed the
raw delegated bearer to replay.

### D8 — Client actors (`delegated-client-actors`)

This is for an actor that is a program on the user's machine and has no principal of its own: the
consumer's Claude Code plugin. The flow follows RFC 8252 loopback sign-in with RFC 7636 PKCE.

1. The program starts a loopback listener and opens the consumer's sign-in page with a
   `code_challenge`.
2. That page, in the user's own session, calls `POST /v1/tokens/grants` with
   `{"client": {"label", "code_challenge", "code_challenge_method": "S256"}, …}`.
3. The host assigns the actor id `client:<random>` and returns the grant plus a one-time `code`.
   The code lives at most 120 s.
4. The page relays the code to the listener. **The host never redirects.** The relay target MUST
   be a loopback IP literal (`127.0.0.1` or `[::1]`) with a port, as RFC 8252 §7.3 requires, and
   the page MUST refuse any other target. A sign-in link that names another target is a phishing
   link.
5. The program calls `POST /v1/tokens/grants/redeem` with `{code, code_verifier}`. This route is
   unauthenticated, and is refused if it carries a sub-token or a delegated token.
6. The host checks the S256 verifier and returns `{grant_id, grant_secret, actor}`, exactly once.

**Single use.** The code is consumed by its first redeem attempt, successful or not, so a
verifier cannot be guessed online.

**The label is untrusted text.** The program chooses it, so it can lie ("Claude Code
(official)"). The sign-in page and every grants list MUST render it as plain text beside the
host-assigned id. It is never the only thing that names the client.

**The grant secret.**
- It is at least 256 random bits and is stored only as a hash.
- It is the client's `actor_token` (D3), and it is not a bearer for any other route.
- **It rotates on every exchange.** Each successful exchange returns a new `grant_secret` and
  supersedes the one presented. Presenting a superseded secret revokes the grant. This is the
  refresh-token rotation of RFC 9700 (OAuth 2.0 Security Best Current Practice): a stolen secret
  works until either party next exchanges, and then the theft revokes the grant rather than going
  unnoticed. The cost is that a client must serialize its exchanges and store the new secret
  before using the token. A lost response strands it, and the user signs in again.
- **Storage.** Where the platform offers an operating-system credential store whose access is
  bound to the client program, for example a keychain entry with a per-application access list,
  the client MUST keep the secret there. Where it offers none, the client MUST tell the user at
  sign-in that the agent's own tools may be able to read the secret. It MAY then keep the secret in
  a file readable only by its operating-system user. The Linux Secret Service, for one, has no
  per-program access list, so this fallback is the common case on Linux. It MUST NOT put the
  secret in an environment variable that tools the agent runs inherit.

**The actor id is random, so it does not reveal the user.** For principal actors, the actor id is
the principal's subject. An actor id SHOULD NOT encode the delegating subject, because D9 to D11
show it wherever the subject is not shown. On a server advertising this token, no ordinary
credential whose subject begins with `client:` authenticates (`401`). That keeps a principal from
posing as a client actor in `actor()` and provenance. The reservation covers credentials only
(honest limit 23, 2026-10-08 amendment).

### D9 — Traces (part of `delegated-tokens`)

- **`$owner`.** An object created under delegation is owned by the subject. This is the existing
  rule, since the subject is the principal. The consumer's agent therefore stops owning what it
  builds for a user.
- **Verb history** ([ADR-0089](0089-verb-deployment-history.md)). A deployment or rollback made
  under delegation records `deployedVia` (the actor id) beside the existing `deployedBy` (the
  subject), on the current version and on each history entry it later becomes. The grant id is
  never in a history representation: a verb's writers need not be the grant's subject. The host
  keeps it beside the entry as server-side state, for D6 c's rollback rule.
- **Verb `meta`.** `boundVia` while the verb is stamped (D6 c).
- **Lifecycle and auto-published events.**
  - The payload gains an optional `actor` member when the mutation ran under delegation. On a
    server advertising `delegated-tokens`, that covers writes made by the delegated request
    itself. On one also advertising `identity-actor`, it covers writes in every frame D6 binds,
    stamped frames included.
  - Event names are unchanged: `onCreate`, `onChange` and `onDelete` stay the only names, so
    subscribers keyed on the fixed names keep working.
  - `subject` keeps its meaning: the principal the write ran as.
- **Telemetry** ([ADR-0100](0100-observability-tracing-otlp.md); reference host, not normative).
  - `restact.caller.kind` gains `delegated`, which amends ADR-0100 D4's closed list.
  - The auth span and the access log gain `restact.auth.actor` and `restact.auth.grant_id`.
  - Neither of the two new attributes is ever a metric attribute, because of the cardinality
    budget.
  - Telemetry is the operator's. Apart from the subject's own grants API, it is the only place a
    grant id appears.

### D10 — The provenance facet (`object-provenance`)

`GET /v1/<obj>?meta=provenance` returns the following (illustrative):

```json
{ "created": { "subject": "alice", "actor": "agent:ws1:marvin", "at": "2026-10-06T14:02:11Z" },
  "updated": { "subject": "alice", "at": "2026-10-06T15:40:00Z" } }
```

**What is recorded.**
- It covers every committed mutation of the object (ruling 16), not only delegated ones:
  - data-plane and capability writes;
  - blob writes;
  - `$policy` and `$owner` writes.
- It is committed atomically with the write it describes.
- `subject` is the principal the write ran as, the same meaning as the event payload's
  `subject`. In an authority-switched frame or a hook, that is the owner.
- `actor` appears only for a write made under delegation. **No grant id appears**: provenance is
  readable by the object's readers, and a grant id would link every object the agent touched back
  to the user whose grant it is.
- An object last written before the feature existed returns no `created` or `updated` member.

**What it discloses.** The facet never names the frame originator. It does name the **actor** of a
delegated write in an authority-switched frame or a hook. When the agent, acting for alice,
invokes bob's `runs_as=owner` verb, bob's object records `subject: bob` and the agent's actor id.
ADR-0084 put frame-originator disclosure behind a deploy grant. The actor is disclosed without one
(ruling 16), and the consumer's actor ids name a workspace. Honest limit 16 lists every audience.

**Who may read it.** It is read-gated by the object's own `read`. It answers `404` or `403`
exactly as a `GET` of the object would. It is a facet only, never surfaced in the object's
representation.

**Why a separate token.** The facet is optional storage for a host. A server can implement
delegation without it.

### D11 — `identity.actor()` (`identity-actor`)

The `identity` interface gains one method, in the frozen `rest-act:plugin@0.1.0` package. It is
added the same way `groups()` (`caller-groups`) and `invoker()` (`identity-invoker`) were: a new
method on an existing interface, behind its own token, with no world or package version change.
The sketch is illustrative; the WIT doc comment is the contract.

```wit
/// The delegation actor (ADR-0109): the identifier of the actor whose grant
/// bounds this frame, or none when no delegation bounds it. Host-asserted,
/// never derived from request input. Threaded through composition,
/// authority-switched frames, hooks fired by a delegated write, firings of
/// registrations made under delegation, and asynchronous operations started
/// under one; and present in any frame of code installed under a delegation,
/// whoever triggered it (D6). Discloses the actor id only: never the
/// delegating subject. Ambient.
actor: func() -> option<string>;
```

**What it returns.**
- For a principal actor, its subject. For a client actor, `client:<random>`.
- `none` for any frame that no delegation bounds, **including frames under the actor's own
  bearer**. The exception is a switch into stamped code, which carries the stamp's actor (D6 c).

**Ambient (ruling 16).** It is not behind a deploy-time grant. Its primary consumer is a refusal:
an approval verb that checks `actor() != none`. A refusal that depends on a deploy flag fails
open when the flag is forgotten, because a frame without the grant would read `none`, which is
the same answer as "not delegated". The cost is the ambient disclosure ADR-0084 declined for
`invoker()` (D10, honest limit 16).

**Where the refusal is structural.** A refusal by `actor()` is structural only for verbs, and
records, that the delegating subject can neither deploy, roll back, re-policy nor write directly.
Under a write grant the agent is the subject, so it could otherwise:
- redeploy the approval verb without the check;
- roll it back to a version that predates the check (strict binding exempts rollback,
  [ADR-0030](0030-object-binding-modes.md));
- write the approval record through the data plane.

A consumer therefore places approval verbs, and the records they guard, under a different owner
(honest limit 10).

**Runners and native verbs.**
- The js-runner gains `caller.actor()`. That means a real `js_runner.wasm` rebuild and a
  downstream vendored resync.
- The py-runner may lag, per the `invoker` precedent.
- `NativeCtx` gains `actor()`, so native verbs see what guest verbs see.

### D12 — Discovery, configuration, reserved paths

**Four independent tokens.**
- `delegated-tokens`: D1 to D7, D9 and D13.
- `delegated-client-actors`: D8. It requires `delegated-tokens`.
- `identity-actor`: D11, and the actor in frames (D6 a, D9). A server advertises it only
  alongside `delegated-tokens`.
- `object-provenance`: D10. It is usable without delegation.

A fifth, `delegated-prefixes`, is named for the later amendment. Its absence tells a client that
`prefixes` is refused (D1).

**`serviceConfig.delegation`**, present only when `delegated-tokens` is advertised:

| Field | Meaning | Reference value |
|---|---|---|
| `tokenTtl {defaultSeconds, maxSeconds}` | delegated token lifetime | 900 / 900 |
| `grantTtl {defaultSeconds, maxSeconds}` | grant lifetime | 3600 / 2,592,000 (30 days) |
| `revocationLatencySeconds` | the longest a revoked grant may still authenticate (cache bound) | 0 |

The ceiling for grants serves the consumer's 30-day standing grants for unattended tasks. Its own
defaults, 8 hours for Auto and 7 days for standing grants, are its choices, made under this
ceiling.

**When it is advertised.** The reference host advertises `delegated-tokens` only when it can sign
(`RESTACT_JWT_SECRET` is set, the same live-state rule as `path-scoped-tokens`) and the operator
has not switched delegation off.

**Until it is advertised, nothing is served.** Every route this record adds answers `404`:
- the grants API, including `/v1/tokens/grants/redeem`;
- `/v1/tokens/exchange`.

Authentication refuses every delegated token with `401`. This holds while delegation is switched
off, and between the first implementing PR and the one that advertises. So no grant or client
secret can be minted before its enforcement exists.

**The off switch fails closed.** It is a new environment variable, provisionally named
`RESTACT_DELEGATION`.
- **Parsing.** The value is trimmed and compared without case:
  - unset or `on` means enabled, when signing is possible;
  - `off` means disabled;
  - any other value refuses boot, naming the variable. That includes an empty value, `0`, `false`
    and `no`.

  This is an exact recognized set, like the host's other switches (`env_bool`,
  `host/src/lib.rs:1988`), except that an unrecognized value is refused rather than read as one of
  the two states.
- **What off means.** Every grant is not live, for:
  - authentication;
  - the exchange;
  - redeem;
  - registration firings (skipped and logged, as D6 b skips);
  - stamped switches and hook firings (D6 c).

  The token is withdrawn, and the routes answer `404` as above.
- **Off revokes.** A server that boots with delegation off marks every stored grant revoked before
  it serves a request. On a multi-node backend that happens in the shared store. If the revocation
  cannot be committed, the server refuses to boot. A pending asynchronous operation started under
  delegation is not resumed. Switching delegation back on therefore revives nothing: every user
  re-grants, and every client actor signs in again.
- **Multi-node.** A node booted off revokes grants for every node. A node running off treats every
  grant as not live, even one another node created after that node booted. Mixed settings fail
  closed.

**Reserved paths.** The object paths `tokens/grants` (and everything beneath it) and
`tokens/exchange` beneath `/v1/` are reserved on every server, whether or not it advertises
delegation, as `/v1/tokens/sub` is. An object created there while the feature was off would
otherwise be shadowed when it turned on. The routes are static, beside the `/v1/{*path}` wildcard,
like the existing `/v1/tokens/sub`, `/v1/modules` and `/v1/schedules`.

### D13 — Secret values stay the user's to type (ruling 16)

This applies on a server that also advertises `secrets-management`
([ADR-0087](0087-secrets-backend-and-mediated-mount.md)).
- A delegated `PUT` carrying a `value` member on a mount path is refused `403`
  `delegation-bound`.
- Creating the reference, which carries metadata and no value, is allowed, and so is wiring a
  connector to it.

This makes the consumer's X1 ruling host-enforced: "keys always typed by the user on the Secrets
screen; the AI may create the empty slot and wire it" (ruling 4, 2026-10-03).

## Channel reach (consumer ADR-0052)

| Channel | After this record |
|---|---|
| Web UI (the user) | The only party that creates, lists, renews, upgrades and revokes grants (D2). That covers the Ask/Auto switch, the Ask-mode approval upgrade and the "Active permissions" dialog. Also the only party that confirms an elevated verb or hook an agent installed, by re-saving it (D6 c). |
| Sidecar agent | Acts as the user, within the grant's bounds (D4 to D6). Cannot re-exchange a delegated token. Cannot create or renew grants or mint sub-tokens, whether under delegation or with its own bearer while it is a live grant's actor (PX-3, D7). Approval verbs can refuse it via `actor()`, structurally only where it cannot rewrite them (PX-4, D11). Cannot create a grant; can register schedules under a write grant, which stop with it (PX-5, D7). Cannot write secret values (X1, D13). |
| Plugin agent | The same as the sidecar, through a client actor (D8). Ruling 5 (the plugin does what the user does, braked by Claude Code's classifier) holds within PX-3 and X1. |

PX-3 to PX-5 are approved exceptions (2026-10-06, items 2 and 3). Their rows in the consumer's
`docs/channel-parity.md` are still to be written, and must state the host-enforced parts exactly as
D7 and D11 do. X1 is that register's existing row.

## Interactions

- **[ADR-0108](0108-verbs-private-by-default.md).** A deployment under delegation is a deployment
  by the subject. The verb is born owner-only, owned by the subject, and `exec` behaves as it does
  for the subject. Conditional verb management, `verb-reference-deployment` and the partial-policy
  rule (D14) are unaffected.
- **The elevated-`llm` rule and spend** ([ADR-0095](0095-typed-connectors-llm.md) D6.5; the
  consumer's ADR-0038 D12).
  - An elevated verb importing `llm` makes its `execute` policy the spend policy of its
    connectors. A delegated owner satisfies `execute: ["owner"]`, so the user's agent can spend
    through the user's own elevated `llm` verbs.
  - **The budget plane bills the subject.** Reserve and reconcile key on the real caller's label
    (`host/src/llm.rs:587-592`, `host/src/budget.rs:426-455`), which under delegation is the
    subject. `bySubject` and `subCeilings` key only on that label. So a consumer's per-agent
    `subCeilings` entry never sees the agent's delegated spend: that spend is bounded by the
    user's own ceiling and the root's (honest limit 14). No actor ceiling is added (item 19).
  - `actor()` lets such a verb refuse an actor, but only where the agent cannot rewrite the verb
    (D11). Under a write grant it can deploy its own elevated `llm` verb as the user. That verb is
    stamped (D6 c), so it stops with the grant, but while the grant lives it spends.
  - The consumer's lint (`d12ElevatedLlmFindings`) reasons about execute lists that admit an
    agent subject. Under delegation, every owner-executable elevated `llm` verb is agent-reachable,
    so the lint's model needs revisiting.
- **Strict object binding** ([ADR-0030](0030-object-binding-modes.md)). The ancestor-ownership
  check is evaluated for the subject. The rollback exemption is unchanged, which is one reason
  `actor()` is structural only for verbs the subject cannot roll back (D11).
- **Verb subscriptions** (ADR-0110). The registrant of a subscription made under delegation is the
  subject, attenuated as today. Both read gates are evaluated as today. A dead grant, or a read-only one
  whose target is an action, skips the delivery (D6 b).
- **`identity.invoker()`** (ADR-0084) is unchanged. Under delegation, the frame originator is the
  delegated principal, so a granted verb reads the subject.
- **Runs-as-owner cost** (draft §Execution identity: cost goes to "the real caller"). The real
  caller of a delegated request is the subject, so the agent's delegated work is charged to the
  user's quota.
- **ADR-0092.** Sub-tokens and delegated tokens are disjoint. Neither can create or use the other
  (D7).

## Spec changes (normative)

These land with the implementing PRs, not with this record. While this record is `proposed` and
unimplemented, the draft correctly describes a server without the features.

- **Draft, new §Delegated tokens** (OPTIONAL, feature `delegated-tokens`), after §Path-scoped
  sub-tokens: D1 to D7, D9, D12 and D13. **New §Client actors** (OPTIONAL,
  `delegated-client-actors`): D8.
- **Draft §Execution identity.** One paragraph: a request authenticated by a delegated token runs
  as its subject, bounded by the grant. Those bounds follow every frame the request causes, and
  code installed under a delegation stays bound by it, whoever triggers it (D6).
- **Draft §Path-scoped sub-tokens**, enforcement rule 2: a sub-token is refused `403` on the
  grants API and the exchange, and the actor of a live grant it has exchanged may not mint one (D7).
- **Draft §Caller Identity.** The paragraph ending in ADR-0084's sentence is amended to this text
  (verbatim proposal):

  > A server MAY additionally expose, through this interface, the **delegation actor** of the
  > invocation ({{delegated-tokens}}), as an OPTIONAL feature (token `identity-actor`). This value
  > is ambient. It is returned in every frame whose work runs under a delegation's bounds,
  > authority-switched frames and hooks included, and in every frame of code installed under a
  > delegation, whoever triggered it, and none otherwise. It discloses the actor's identifier
  > only — never the delegating subject, nor any role, scope, group, or claim — and it reaches
  > another owner's authority-switched frames and hooks when delegated work reaches them. Apart
  > from this value and the explicitly granted frame originator, a server MUST NOT expose through
  > this interface any identity other than the request's runs-as-caller principal.

  **The exposure, stated per audience.** The audiences differ, and the record does not claim
  otherwise:
  - provenance (D10) shows the actor to the object's readers;
  - verb history and `meta` (D9) show it to the verb's writers and to its `meta` readers;
  - the event payload shows it to the topic's subscribers;
  - `actor()` shows it to every verb in a tree the delegated work reaches, including another
    owner's switched frames and hooks.

  No audience learns the grant id. The actor id is never the subject (D8), but a consumer's ids may
  name a workspace (the consumer's do). Unlike ADR-0084's case, the decisive consumer is a refusal,
  and a refusal behind a grant fails open.
- **Draft §Deployment history**: a history entry made under delegation SHOULD record the actor
  beside the deployer (D9).
- **Draft §Verb properties**: `meta` MAY carry `boundVia` (D6 c).
- **Draft §Verb declaration (deployment profile).** The owner-only rule for code replacement gains
  a sentence, for every server advertising `lifecycle-hooks` and not gated on any delegation
  token: "Replacing the code of a lifecycle hook, which runs under its owner's authority, MUST be
  performed by the owner." §Deployment history's existing rule, that a rollback is authorized
  identically to `PUT …:verb/code`, then makes a hook's rollback owner-only without further text.
  This sentence was approved on 2026-10-06 (question 13, item 22).
- **Draft §Events**: the auto-published payload MAY carry an `actor` member. It MUST carry one
  for a mutation made under delegation on a server advertising `delegated-tokens` and
  `targeted-invalidation`, within D9's scope.
- **Draft, new facet** `?meta=provenance` (OPTIONAL, `object-provenance`), beside
  `?meta=policy`: D10.
- **Draft §Errors** and §IANA: `delegation-bound` (`403`) joins the error table and the error-code
  registry. §IANA notes the two `urn:restact:` token-type URIs as provisional, and the reserved
  `tokens/grants` and `tokens/exchange` paths.
- **Draft §Security considerations**: a **Delegation** bullet. It states the honest limits under
  Consequences, chiefly what survives revocation (limit 1). It adds that a server accepting
  cookie-borne sessions on the grants API MUST apply its cross-site request forgery defense there,
  because a forged grant creation hands the forger a credential.
- **Registry** `spec/registries/feature-tokens.md`: four rows, all `provisional`, mirrored in the
  `featureToken` enum of `openapi/x-restact-extension.schema.json`. That file also gains
  `serviceConfig.delegation` (D12). `serviceConfig` is `additionalProperties: false`, so the field
  must be declared. The mirrored schema copies under `plugins/**/references/` are updated in the
  same change, and the plugin cheat-sheets gain the new routes.
- **WIT** `wit/identity.wit`: `actor()` (D11). `wit/README.md` lists it.

## Alternatives rejected

- **Impersonation (a token that is simply the user's).** Loses the second identity, which ruling 1
  requires.
- **Plan matching or exact binding of policy acts** (the consumer's v1 design). Dropped by
  ruling 1.
- **Rich authorization requests (RFC 9396)** to carry a plan. There is nothing left to carry once
  plans are not enforced.
- **Bounds carried in the token (stateless).** It saves the per-request grant lookup. Revocation
  would then take up to the token's lifetime, and so would a `PATCH`. Ruling 1 requires
  revocation; the lookup is its price.
- **A write bit on sub-tokens** (evolving ADR-0092 in place). Sub-tokens carry no actor, are minted
  by their own holder, and are confined to direct reads. Changing that contract incompatibly takes
  a new token anyway (§IANA: "a feature whose contract changes incompatibly takes a new token").
- **Refusing elevated code under delegation outright** (the review's option C1(b)). Under it, a
  delegated deploy, rollback or property write that leaves a verb running as its owner, an
  execute-policy write on such a verb, and every hook deploy would all be refused. It is cheaper
  and purely a denial. But the agent could then build no elevated verb and no hook at all. Every
  such act would need a channel-parity exception whose path back is the user's own click, at build
  time. The stamp (D6 c) lets the agent build them and asks the user only when the grant ends.
- **Leaving hook code replaceable by any writer, stated as an honest limit.** It would have kept
  the base standard unchanged. But a write share on a hook, which the agent can give its own
  principal under a write grant, would let the agent's own bearer install code that runs as the
  hook's owner, with no stamp. Removing the share would be the only remedy, and the user's "keep
  this" re-save would not remove it. The owner-only rule (D6 c) closes this for every caller.
- **Accepting a workspace list in v1 and enforcing it only at the request's target.** One
  deployment escapes it: a verb inside the list that writes outside it, run as the user. Ruling 13
  defers the list; until then it is refused, never accepted unenforced (D1).
- **Subject-only attenuation.** This is ADR-0092's default and is simpler. It drops `role:`,
  `group:`, `scope:` and `claim:` grants, so it breaks the consumer's `role:user` features (D1)
  and the ruling's "the user's own permissions".
- **Re-reading roles from the identity provider on each request.** The host has no directory and
  no call path to the IdP. The snapshot, re-captured on renewal, is the honest substitute.
- **A grant secret for principal actors too.** It is redundant with the actor's own bearer, and is
  one more secret to leak.
- **The grant id as the whole credential.** Grant ids are not secrets, and a reader who learned
  one could exchange.
- **The grant id in reader-visible traces** (the first draft's provenance `grant` member and
  history `deployedGrant`). It would link every object the agent touched to the user whose grant
  it is, for every reader of those objects (D10).
- **`actor()` behind ADR-0084's deploy grant.** It fails open for its main consumer (D11).
- **`/v1/grants` at the top level.** It would shadow an application's top-level `grants` object.
  `/v1/tokens/` is already claimed.
- **Errors in RFC 6749's shape and statuses.** This protocol has one error contract. The `error`
  member keeps OAuth libraries working.
- **A host "no self-grant" rule**, which would refuse a delegated policy write naming the actor's
  own principal. It is incomplete. Any of these achieves the same thing:
  - a share by role, by group, to the public, or to another principal the actor controls.

  So the rule would suggest a containment the host does not provide. D7's actor rule stops the
  minting step instead. Refusing the share itself was declined too (item 18).
- **A durable "was ever an actor" mark that forbids minting forever.** It would also close the
  after-revocation window in D7. But it permanently strips the minting ability from any human
  principal ever named as another's actor. What it would close is already bounded by a share the
  user can see and remove.
- **An off switch that only withdraws the token.** Every unexpired grant, client secrets included,
  would come back when the switch was turned on again (D12).
- **A plain client secret with no rotation.** It would be a 30-day, renewable, unbound
  bearer-equivalent, and its theft would be invisible (D8).
- **A `may_share` setting on write grants** (declined, item 18). Delegated `$policy` and verb
  `policy` writes would have been refused unless the user set it on the grant. A write grant
  covers them instead (honest limit 18). Ownership is not among them: it is fixed (ADR-0111).
- **Counting delegated spend against the agent's own sub-ceiling too** (declined, item 19). It
  would have added an actor-keyed comparison to ADR-0095's reserve (honest limit 14).
- **Stamping ordinary verbs the agent changed** (declined, item 20). D6 c would have covered
  non-elevated verbs wherever the user's own automation ran them, pausing that automation when the
  grant ended (honest limit 19).

## Consequences

**A change beyond delegation.** D6 c's hook rule narrows who may replace or roll back a lifecycle
hook's code, from anyone with write on it to its owner. It applies to every caller, not only to
delegated ones, on every server advertising `lifecycle-hooks`.

### Honest limits

1. **Revocation stops delegated requests and the elevated code installed under the grant. It does
   not undo the rest.** After a grant ends:
   - **Stopped:**
     - delegated tokens, at their next request (within `revocationLatencySeconds`);
     - schedules and subscriptions made under the grant (D6 b);
     - elevated verbs and hooks installed or changed under it, however they are triggered (D6 c);
     - registrations the actor made with its own credential that target those verbs (D6 c).
   - **Survives:**
     - **the data the agent wrote**;
     - **shares it made** (`$policy`). These include shares to the agent's own principal, which
       then uses them with its own bearer. Once it is no live grant's actor, it may also mint
       over them (D7). The user can remove a share herself. The agent can share but never give
       away: ownership is fixed (ADR-0111), so no ownership change survives (limit 18);
     - **ordinary, non-elevated verbs it deployed or changed.** They run as whoever calls them.
       That is harmless to another caller. But when the user, or automation she made herself
       (her schedules, hooks or elevated verbs), runs one, the agent's code runs as the user, with
       no actor (limit 19);
     - **connector wiring it made.** D13 keeps secret values the user's.
   - Requests and operations already in flight complete (limit 7).

   The mitigations sit with the consumer:
   - Ask mode, which is read-only and host-enforced;
   - its tripwire on sharing, permission changes and connections. The harness enforces it, and the
     plugin has none (limit 18);
   - `deployedVia`, `boundVia` and provenance's `actor`, which make the agent's work findable.

   The "Active permissions" dialog shows grants, not these.
2. **Role snapshots go stale.** A role removed after a grant was created or last renewed keeps
   working until the grant expires or is renewed. This is worst with an external OIDC provider,
   but HS256 and brokered sign-in tokens are snapshots too. Grants lengthen the window to the
   grant's lifetime: up to 30 days.
3. **No user directory.** Removing a user does not revoke their grants. Their agent keeps acting
   for them until expiry. The operator's remedy is the off switch (D12), which now fails closed
   and revokes every grant, client secrets included. Rotating the signing key stops principal
   actors' tokens, but it does **not** stop client actors, whose secrets do not depend on the key.
   Per-subject operator revocation is deferred (ruling 16), and the deferral is acceptable only
   because the off switch works.
4. **Signing key required.** An external-OIDC-only deployment must now also set
   `RESTACT_JWT_SECRET` to offer delegation. For the consumer, that changes its posture matrix,
   and its `smoke-m12-net` cells must be re-verified.
5. **Trusted-header deployments.** A request carrying both the proxy's identity headers and a
   delegated token is refused (D4), so a grant's bounds are never silently dropped. It follows that
   delegation works only for requests that reach the host without the proxy's identity headers. A
   proxy that injects identity on every request makes delegation unusable behind it.
6. **Restoring a backup** taken before a revocation brings that grant back. That includes a backup
   taken before an off-switch boot. There is no grant epoch (Not decided here).
7. **Requests and operations already in flight complete** after revocation. Registrations stop at
   their next firing, and stamped code at its next switch or firing.
8. **A client actor's identity is possession of a secret** on the user's machine.
   - Rotation turns a theft into a revocation at the next exchange. It does not prevent the
     theft.
   - Where no credential store binds access to one program, the common case on Linux, the secret
     sits where the agent's own tools, running as the same operating-system user, may read it. D8
     makes the client say so at sign-in; nothing prevents the read.
   - **The short-lived delegated token is exposed too.** If the client hands it to a bridge through
     a file, the agent's own tools can read that file for up to 15 minutes.
9. **The actor's own grants do not apply under delegation.** A verb whose `execute` names only the
   agent's principal refuses the agent acting for a user. This is by design, and is the
   consumer's ADR-0054 to map.
10. **PX-1, PX-2 and PX-4 are not host-enforced by `actor()` alone.** A verb can refuse an actor.
    But under a write grant the agent can redeploy, roll back or re-policy any verb the user may,
    and can write directly to any record the user may (D11). A refusal is structural only where
    the verb and its records sit under a different owner. Where they do not, the agent can get past
    it.
11. **No workspace list in v1 (ruling 13).** A grant reaches everything the user can reach. The
    bounds are the ceiling, expiry, revocation and read-only.
12. **The ceiling is the user, and the user is the subject.** The agent's delegated work is
    charged to the user's quota, and runs with every grant the user holds through a role or a
    group (D1 snapshot).
13. **Read-only blocks changes only (ruling 14).** In Ask mode, opening a view can still spend or
    send, wherever a view can. In the standard today, a function can do neither (D5), so the
    exposure is embedder code a read reaches, chiefly native verbs. Any later feature that gives a
    function an outbound path is not blocked by read-only.
14. **A runaway delegated agent is stopped only by the user's and the workspace's budgets (item
    19).** The budget plane bills the subject (Interactions). What an agent spends for a user counts
    against that user's sub-ceiling and the budget's root ceiling, which in the consumer is the
    workspace's. The agent's own sub-ceiling never sees it. An agent acting for several users can
    spend up to each one's limit, within the workspace's total.
15. **Elevated code the agent builds pauses with its grant.** For a `runs_as=owner` verb or a hook
    installed or changed under a grant:
    - **the grant ending** (expiry, revocation, the off switch) pauses everything stamped,
      functions included;
    - **the switch to read-only** (the consumer's Ask) pauses the stamped actions and hooks.
      Stamped functions keep running, since read-only blocks changes only (ruling 14).

    A re-save by the user ends the pause for good (D6 c), and so does her own rollback to a version
    the agent deployed. The owner accepted this (item 17). A consumer that lets an agent build such
    verbs needs a "keep what the AI built" step (Consequences for consumers).
16. **The actor is disclosed widely.** It reaches the object's readers, the verb's writers and
    `meta` readers, the topic's subscribers, and every verb a delegated tree reaches, other owners'
    included (D10, Spec changes). The consumer's actor ids name a workspace.
    The provenance facet is gated only by the object-level read test a `GET` applies, so a reader
    whose per-property ACL hides every value still gets the record (who wrote last, when, and the
    actor). This is a reference-host note, not a normative change.
17. **PX-5 is host-enforced for grants only.** Under a write grant the agent can register standing
    work. It stops with the grant, but starting it is not refused (D7).
18. **Shares outlive the grant, and the plugin has no host brake on sharing (item 18).** A write
    grant also writes `$policy` and verb `policy`. So the agent can share the user's items and
    open the user's verbs to others, including to its own principal. Revocation undoes none of it;
    the user can remove a share herself. The agent can share but never give away: ownership is
    fixed (ADR-0111), so a delegated write naming a different `$owner` or verb `owner` is `403`. The consumer's sidecar is braked by its own tripwire, and the
    plugin by nothing but Claude Code's classifier. What the host still enforces is D7's rule: while
    the agent is a live grant's actor, it cannot mint a grant or a sub-token over what it was given.
19. **An ordinary verb the agent rewrote keeps running as the user through the user's own
    automation after revocation (item 20).** Ordinary verbs run as their caller and are not
    stamped. When the user's own schedules, hooks or elevated verbs run one the agent changed, the
    agent's code runs as the user, with no actor, for as long as that automation runs it. History's
    `deployedVia` shows which verbs the agent last deployed. Only a re-deploy or rollback by the
    user removes the agent's code.
20. **D6 c relies on ownership being fixed.** The stamp is cleared only by the owner's own write,
    and since ADR-0111 no write changes an owner, so the owner at the time of a write is the owner
    at any time. A previous gap (restact#254: an owner swap could carry agent-installed code to the
    user unstamped) is closed; `deleg_an_owner_swap_does_not_launder_the_stamp` and its
    four-request variant now run as its regression tests. An operator `admin-reown` is the one
    ownership change; it clears the stamp it moves (ADR-0111 D8 item 5).

### Consequences for consumers

What a consumer must build or decide to use this record safely. In the consumer, its ADR-0054
(agent behavior) and ADR-0055 (plugin sign-in) carry these.
- **A "keep what the AI built" step (item 17).** When an agent's grant ends, every elevated verb
  and hook it installed pauses, functions included. A switch from Auto to Ask pauses the stamped
  actions and hooks, while stamped functions keep running (ruling 14; D6 c).
  - The consumer finds them through `meta`'s `boundVia`.
  - It offers to keep them before the grant ends, after it ends, and at a switch from Auto to Ask.
  - Keeping one is a re-save with the user's own credential. An unchanged `PUT …:verb/policy` is
    enough.
- **Approval verbs under a different owner.** `actor()` refuses an agent structurally only where
  the subject cannot rewrite the verb or its records (D11, limit 10).
- **Its own brake on sharing (item 18).** The host refuses no share under a write grant. The
  consumer's tripwire is the only brake, and the plugin has none (limit 18).
- **Spend (item 19).** A per-agent `subCeilings` entry does not see delegated spend, and no host
  setting bounds a delegated agent below the user's own sub-ceiling (limit 14). The consumer's
  budget screens must not suggest otherwise.
- **The user's own automation (item 20).** A verb an agent rewrote keeps running as the user from
  the user's own schedules, hooks and elevated verbs. History's `deployedVia` is how a consumer
  shows which verbs those are (limit 19).
- **The exchange's `subject`.** A sidecar serving several users checks it before using a token
  (D3).
- **Client sign-in** (D8):
  - relay to a loopback IP literal only;
  - show the label as plain text beside the host-assigned id;
  - serialize exchanges, storing each rotated secret before using the token;
  - keep the secret in a per-program credential store where the platform has one, and otherwise
    tell the user at sign-in that the agent's own tools may read it.

  The consumer's ADR-0055 uses `client:<random>` as the actor id. A label is display text only.
- **Channel-parity rows.** The consumer's PX-3 to PX-5 rows state the host-enforced parts exactly
  as D7 and D11 do.

### Sites (reference host, as of `5668bf9`)

| Site | Change |
|---|---|
| `host/src/auth.rs` (`Principal`, `SubScope`, `authenticate`, `mint_hs256`) | `aud` `restact-delegated` routed to a grant-backed constructor, beside the `restact-subtoken` branch. The delegation record is returned beside the principal, never on it. No `kid`. |
| `host/src/lib.rs` `authenticate_request_inner` (`:2522`) | refuses a trusted identity header together with a delegated bearer (D4). Otherwise the precedence is unchanged. |
| `host/src/lib.rs` switch parsing (beside `env_bool`, `:1988`), boot | `RESTACT_DELEGATION`'s exact value set; refusal of any other value; revocation of every grant at an off boot (D12) |
| `sub_tokens::deny_unscoped` call sites: `management.rs:480`, `checkpoint.rs:201`, `admin.rs:65`, `lib.rs:1902` (custom routes), `lib.rs:2657` (`/v1` listing), `lib.rs:3391`, `invoke.rs:406/442/482` (operations), `registrations.rs:287/492/528` | each site gets its delegation decision: read-only or the D7 refusal |
| `lib.rs:3177` (`enforce_object_scope`, the data plane) | read-only on every data-plane request; the D13 secret-value refusal |
| `sub_tokens.rs:240` (the mint refusal); the new grants handlers | the D7 refusals, including the actor-of-a-live-grant rule |
| `mcp_facet.rs:416` | the D7 refusal |
| `management.rs` verb writes (`runs_as` at `:576`, the owner-only rule at `:764-773`, `deployed_by` at `:659` and `:1121`), rollback, `policy` and property writes | stamping and clearing (D6 c), including the re-stamp on a rollback to an entry deployed under a grant; `deployedVia` and `boundVia` (D9) |
| `management.rs` owner-only replacement rule (`:764-784`), `PUT …:verb/code` and rollback | extended to lifecycle hooks: a non-owner code replacement or rollback of an `on…` verb is refused, for every caller (D6 c) |
| `wasm_exec.rs` authority switch (`:2410-2420`) | the stamp check (D6 c); the stamp's actor onto the frame (PR 3) |
| `wasm_exec.rs` hook firing (`:440-460`) | the stamp check; the actor carried onward (PR 3) |
| `wasm_exec.rs` `invoke_core` / `run_tree` | the delegation record on the frame beside `invoker`, unchanged across a switch (PR 3) |
| `process_exec.rs` worker request; `lib.rs:2350-2361` | the worker wire format carries the delegation record (PR 3) |
| `wasm_exec/native.rs` `NativeCtx` (`principal()` `:97`, `header()` `:138`) | `actor()`; `header()` withholds `Authorization` under delegation (D7) |
| `registrations.rs` (`validate_target` `:162-200`, firing `:645-660`) | the grant id on registrations made under delegation; the actor's own registrations of stamped targets; liveness and read-only at each firing; the skip, as ADR-0110 skips |
| `budget.rs` reserve and reconcile (`:426-455`), `llm.rs:587-592` | unchanged: the subject is billed, and no actor sub-ceiling is added (Interactions, item 19) |
| `telemetry/facade.rs:140` (`caller_kind`) and the auth span | `delegated`; the two attributes (D9) |
| `discovery.rs` (around `:280-365`) | four tokens and `delegation`, computed from live state |
| the store (both backends, PostgreSQL included) | grant records with secret hashes; the stamp on verb records; the grant id beside each version and history entry deployed under delegation, never served (D6 c); the provenance record committed with each write (D10) |

### Implementation cost and the PR split

There are three upstream PRs, sequenced, each with its failing tests written first. With no
workspace list, PR 2 needs no confinement inside frames. What frames need, the actor, moves to
PR 3.

1. **PR 1, the grant and the exchange (M).**
   - The spec text for the whole record. The registry rows, OpenAPI enum and `serviceConfig`
     change, with their plugin mirrors.
   - The grant store on both backends, the grants API (D2), the exchange (D3) and client actors
     with secret rotation (D8).
   - The D7 refusals at the token endpoints, the actor-of-a-live-grant rule included.
   - The off switch's parsing and its revocation at boot (D12).
   - **Every new route answers `404`, and authentication refuses every delegated token with `401`,
     until PR 2 advertises.** Tests reach the routes through a test-only constructor. The
     intermediate state mints nothing.
2. **PR 2, the edge, registrations and the stamp (L). This is the risky one.**
   - The delegated principal and liveness (D4), the trusted-header refusal, and read-only at every
     edge site (D5).
   - The refused surfaces and the native-verb header rule (D7). The secret-value rule (D13).
   - Registrations under delegation (D6 b).
   - The stamp: setting it, clearing it, and checking it at switches, hook firings and firings
     (D6 c).
   - The owner-only rule for hook code (D6 c). It applies to every caller and is not gated on
     delegation's tokens, so it may land ahead of the rest.
   - The edge traces: `$owner`, history `deployedVia`, `meta` `boundVia`, the event `actor` for
     the request's own writes, and telemetry (D9).
   - It advertises `delegated-tokens` and `delegated-client-actors`.
3. **PR 3, the actor in frames, provenance and `actor()` (M).**
   - The delegation record on the frame through both executors and the process-worker wire
     (D6 a), including the stamp's actor in stamped frames.
   - The event `actor` for writes in frames (D9).
   - The facet (D10), with its atomic write.
   - `identity.actor()` (D11), with `NativeCtx`, the js-runner binding and the `js_runner.wasm`
     rebuild.
   - It advertises `object-provenance` and `identity-actor`.

Then comes the consumer's pin bump, the ninth: the `rev-bump-restact` skill, a
`docs/host-changes.md` row and a `docs/spec-changes.md` row. `scripts/spike-smoke.sh` gains one
exchange, one revocation, one read-only and one stamp assertion.

### For the workspace amendment

Ruling 13 defers the workspace list to a later amendment under the token `delegated-prefixes`.
The review checked the first draft's design. These are its notes; none blocks v1.
- **It inherits D6 c.** Code installed inside the list and triggered by anyone else is the escape
  that made the first draft's list unsound. The stamp already closes it, but the amendment must
  bind confinement to stamped code as well as liveness.
- **Containment** is segment-boundary (`ws/1` contains `ws/1/x`, not `ws/10`), the existing
  `sub_tokens::in_scope` rule. It applies to:
  - a data-plane path and its `?meta=` facets;
  - a verb route's bound object;
  - a definition route's literal part up to the first `{` (pattern wildcards are whole segments,
    `host/src/registry.rs:518-541`);
  - an unbound root verb, which is always outside;
  - a listing's container;
  - an event topic or registration target;
  - a connector or secret path resolved in a frame;
  - **an operation**, which the first draft omitted.
- **In-frame confinement** needs PR 3's frame record, plus a check at every guest binding in
  `wasm_exec/data.rs` (`object_read_allowed` `:2104`, `readers_can_read` `:2162`,
  `authorize_governed_policy_write` `:2280`) and in the `readers:` resolver (`:2166`).
- **Bind only the subject's own hooks and switched frames.** A third party's hook fired by a
  delegated write runs under its own registrant. Confining it would silently suppress, for
  example, another owner's index hook.
- **`PATCH` must be able to clear the list.** An empty list is `400` and absence means
  "unchanged", so it needs an explicit `null`.
- **Discovery still lists verbs outside the list.** This is ADR-0108's existing consequence.
- **The consumer's layout.** Its `apps` index and `members` roster are root-level objects
  (`scripts/seed-workspace.sh`), so a list of `ws/<id>` cannot register an app or enroll a member.

### Not decided here

- A workspace list (ruling 13; see the amendment notes above).
- Honoring delegation issued by an identity provider (an external `act`).
- Grants created by anyone other than their subject, such as an administrator.
- Actor-side listing or relinquishing of grants.
- Narrowing per exchange.
- A grant-bound SSE stream, and delegated use of the MCP facet or embedder routes.
- Per-subject operator revocation (deferred, ruling 16).
- A grant epoch across a restore.
- A host refusal of direct delegated writes to chosen objects (ruling 16: no standard marker).
- Recording verb `policy` and property writes in history. They are not history entries; `boundVia`
  and telemetry carry them.
- Delegation depth beyond one. It is never allowed: PX-3.
- The consumer's own designs, beyond what [Consequences for consumers](#consequences-for-consumers)
  requires:
  - the Ask/Auto mapping, the tripwire, run records and the elevated-`llm` choice (its ADR-0054);
  - plugin sign-in, the secret's storage and the bridge's token handling (its ADR-0055).

### Relation to other records

- Additive sibling of ADR-0092; it amends its rule 2 (D7).
- Amends draft §Caller Identity a second time, after ADR-0084. `invoker()` is unchanged.
- Extends ADR-0044, ADR-0039/[ADR-0045](0045-schedules-and-subscriptions.md) and ADR-0110 with D6.
- Adds one field to ADR-0089's history entries and one to verb `meta`.
- Amends ADR-0100 D4's closed `caller.kind` list.
- Interacts with ADR-0108, ADR-0030, ADR-0087, ADR-0093, ADR-0094, ADR-0095 D6.5 and ADR-0050,
  as stated above.
- [ADR-0027](0027-caller-identity-capability.md)'s interface gains a method.

## Questions for Chris

**Questions 1 to 12 were ruled on 2026-10-06.** Items 13 to 16 answered the first draft's nine
questions, and items 17 to 20 answered the revision's three. Each is recorded so the reasoning is
not lost. Question 13 was approved on 2026-10-06 (item 22), with the rest of the text.

1. **The workspace list.** Not in v1. It is reserved and refused (D1), and a later amendment adds
   it (see the amendment notes). The first draft called it "the main bound", but the review showed
   it bound nothing until code installed under a grant was bound too (D6 c).
2. **What read-only forbids.** Changes only (D5). Honest limit 13 states what Ask mode can still
   do.
3. **Surfaces refused under delegation.** SSE, the MCP facet, embedder routes and admin routes are
   refused (D7). Native verbs run, with `actor()` and without the raw bearer.
4. **`actor()` visible everywhere.** Yes (D11), with the disclosure stated per audience (Spec
   changes, honest limit 16).
5. **Limits follow the work.** Expiry, revocation and read-only follow into hooks, schedules and
   subscriptions (D6 b), and into code installed under the grant (D6 c).
6. **Provenance on every write, readable by the object's readers.** Yes (D10), without the grant id.
7. **Secret values.** Refused under delegation (D13).
8. **No standard marker for PX-1 and PX-2.** Accepted. The same bypass applies to PX-4 (honest
   limit 10).
9. **Operator revocation of all of one user's grants.** Deferred. This is acceptable only because
   the off switch now fails closed: it stops registration firings and stamped code, refuses client
   secrets, and revokes every grant so that turning it back on revives none (D12, D8). Before
   those fixes, deferring would have left the operator no working tool.

10. **A separate `may_share` setting on write grants: no (item 18).** It would have refused
    delegated `$policy` and verb `policy` writes unless the user set it on the grant. A
    write grant therefore also shares and opens verbs to others, but never gives anything away:
    ownership is fixed (ADR-0111). Honest limit 18 states what that leaves: shares outlive the
    grant, and the plugin has no host brake on sharing. D7's rule still stops the agent minting while it is a live grant's actor.
11. **Delegated spend against the agent's own sub-ceiling: no (item 19).** It would have added an
    actor-keyed comparison to ADR-0095's reserve. Delegated spend counts only against the user's
    sub-ceiling and the budget's root ceiling (honest limit 14).
12. **Stamping ordinary verbs the agent changed: no (item 20).** It would have extended D6 c to
    non-elevated verbs run by the user's own automation. They are not stamped, and keep running as
    the user after revocation (honest limit 19).

Item 17 also accepted D6 c's cost. When the agent's grant ends, every elevated verb and hook it
installed pauses until the user re-saves it. A switch to read-only pauses the stamped actions and
hooks only: stamped functions keep running, which matches item 14 (honest limit 15). So a consumer
needs a "keep what the AI built" step ([Consequences for consumers](#consequences-for-consumers)).

13. **Approved 2026-10-06 (item 22): only a hook's owner may replace its code.** The consumer's coordinator
    adopted this after the second re-review (D6 c, Spec changes). It is a change beyond
    delegation: today anyone with write on a lifecycle hook may replace or roll back its code, and
    afterwards only its owner may, whoever the caller. The reason is that otherwise the agent's own
    principal, through a write share it gave itself, could install code that runs as the user with
    no stamp and no pause. The alternative, stating it as an honest limit instead, is under
    Alternatives rejected.

## Conformance cases

These are proposed for `conformance/src/main.rs`. Every case is gated by
`Level::Optional("<token>")` on its token, and runs on both executor backends.

**Principals.**
- `RESTACT_TOKEN_ALICE`: the subject.
- `RESTACT_TOKEN_BOB`: a principal actor.
- `RESTACT_TOKEN_CLIENT`: an ordinary bearer whose subject begins `client:`, used only by `AUTHZ/DELEG-CLIENT-SUBJECT`, which skips without it unless `delegated-client-actors` is in `RESTACT_CONFORMANCE_REQUIRE_FEATURES`, when it fails.
- `RESTACT_TOKEN_GROUPS`: a principal holding groups, used as a role-bearing subject or actor, and
  otherwise as a stranger.

**Waiting.** Every assertion that follows a revocation, an expiry or a `PATCH` waits the
advertised `revocationLatencySeconds` first.

| Id | Asserts | Token |
|---|---|---|
| `AUTHZ/DELEG-GRANT-CRUD` | create `201`, list contains it, get, `PATCH`, `DELETE` `204`, then get `404`; no response carries `snapshot`, `secret_hash` or `code_challenge` | `delegated-tokens` |
| `AUTHZ/DELEG-GRANT-NOT-YOURS` | the stranger's get, `PATCH` and `DELETE` of alice's grant are `404` | same |
| `AUTHZ/DELEG-GRANT-ANON` / `-SELF-ACTOR` | `401` / `400` | same |
| `AUTHZ/DELEG-PREFIXES-REFUSED` | `POST` and `PATCH` carrying `prefixes` (a list, an empty list, `null`) get `400` `invalid-input`, and create or change nothing | same, while `delegated-prefixes` is not advertised |
| `AUTHZ/DELEG-EXCHANGE` | bob's bearer as `actor_token` gets a token whose response `subject` is alice; a request with it acts as alice | same |
| `AUTHZ/DELEG-EXCHANGE-MISMATCH` | an `Authorization` header gets `400`. The stranger's bearer for bob's grant, an unknown id, a revoked grant and an expired grant all get `401` with identical bodies. A forged `actor_token` gets `401`, never `403`. | same |
| `AUTHZ/DELEG-TTL-CLAMP` | `expires_in` ≤ the advertised max, and ≤ the grant's remaining life | same |
| `AUTHZ/DELEG-NO-REDELEGATION` | a delegated token as `actor_token`, on the grants API, on `POST /v1/tokens/sub` or on redeem gets `403` `delegation-bound` | same |
| `AUTHZ/DELEG-ACTOR-NO-MINT` | bob has exchanged alice's grant; while it is live, bob's **own** bearer gets `403` `delegation-bound` on `POST /v1/tokens/grants`, on `PATCH` of a grant bob made earlier, and on `POST /v1/tokens/sub`; its `GET` and `DELETE` of its own grants succeed; the stranger mints normally | same, plus `path-scoped-tokens` for the sub-token leg |
| `AUTHZ/DELEG-ACTOR-NAMED-NOT-BOUND` | while alice's grant naming bob is live and unexchanged, bob's own bearer creates a grant (`201`), renews it (`200`) and mints a sub-token (`200`); after bob exchanges alice's grant all three get `403` `delegation-bound`; after alice revokes, all three succeed again | same, plus `path-scoped-tokens` for the sub-token leg |
| `AUTHZ/DELEG-SUBTOKEN-NOT-A-PATH-IN` | a sub-token on the grants API, or as the exchange's `actor_token`, gets `403` | same, plus `path-scoped-tokens` |
| `AUTHZ/DELEG-REVOKE` / `-EXPIRE` | an unexpired token is `401` on its next request after `DELETE`, or after grant expiry | `delegated-tokens` |
| `AUTHZ/DELEG-CEILING` | an object only bob may read is `403` through alice's grant to bob (the actor adds nothing); alice's own object is `200`; through a grant whose subject is the groups principal, an object gated on its group is `200`; through alice's grant to the groups principal, the same object is `403` (the actor's groups never join the snapshot) | same |
| `AUTHZ/DELEG-READONLY` | `PUT`, `DELETE`, a `$policy` write, a verb deploy, a rollback, an action `POST`, and a schedule or subscription creation each get `403` `delegation-bound`; a function `GET` is `200`; after `PATCH read_only:false`, the same token's next `PUT` succeeds | `delegated-tokens` (each leg also gated on its own feature) |
| `AUTHZ/DELEG-REGISTRATION` | a subscription and a schedule registered under the grant both fire while it is live; both are skipped after `PATCH read_only:true` when the target is an action, and after `DELETE` | same, plus `verb-subscriptions` and schedules |
| `AUTHZ/DELEG-ELEVATED-DOOR` | under a write grant, the delegated token deploys a `runs_as=owner` action whose execute admits bob, and an `onChange` hook that writes a marker. Bob's own bearer registers a schedule targeting the action. While the grant is live, bob's own bearer invokes the action (`200`). After `PATCH read_only:true`, and again after `DELETE`: bob's own invocation gets `403` `delegation-bound`; alice's own write does not fire the hook (no marker); bob's schedule is skipped. After alice re-saves the action's policy unchanged with her own bearer, bob's own invocation is `200` again, and bob's schedule stays skipped. `meta` shows `boundVia` = bob until the re-save. | same, plus `runs-as-owner`, `lifecycle-hooks` and schedules |
| `AUTHZ/DELEG-ELEVATED-DOOR-POLICY` | alice deploys a `runs_as=owner` action with her own bearer, whose execute does not admit bob. Under a write grant, the delegated token writes only the verb's `policy`, to admit bob (no deploy). `meta` shows `boundVia` = bob. While the grant is live, bob's own invocation is `200`. After `DELETE`, bob's own invocation gets `403` `delegation-bound`. After alice re-saves that policy unchanged with her own bearer, bob's own invocation is `200` and `boundVia` is gone. | same, plus `runs-as-owner` |
| `AUTHZ/DELEG-ROLLBACK-RESTAMP` | alice deploys version 1 of an ordinary action whose execute admits bob, and gives the groups principal write on it. Under the groups principal's write grant to bob, the delegated token deploys version 2, an ordinary verb, so no stamp is set. Alice, with her own bearer, deploys version 3 with `runs_as=owner`. After the grant is deleted, alice rolls back to version 2 with her own bearer: the rollback succeeds and keeps `runs_as=owner`, `meta` shows `boundVia` = bob, and bob's own invocation gets `403` `delegation-bound`, since alice is not that grant's subject. After alice re-saves the policy unchanged, `boundVia` is gone and bob's own invocation is `200`. No history or `meta` representation carries a grant id. Skipped under a coupled object-binding mode ([ADR-0030](0030-object-binding-modes.md)), where the groups principal could not deploy version 2. | same, plus `runs-as-owner` and `verb-history` |
| `AUTHZ/HOOK-CODE-OWNER-ONLY` | alice deploys an `onChange` hook and gives bob's principal write on it. Bob's own bearer gets `403` on `PUT …:verb/code` and on `POST …:verb/rollback`, and the hook's code is unchanged. Alice's own replacement and rollback succeed. | `lifecycle-hooks`, plus `verb-history` for the rollback leg |
| `AUTHZ/DELEG-REFUSED-SURFACES` | SSE subscribe, the MCP facet, and (on the reference host) an embedder custom route and `/admin/checkpoint` each get `403` | same, plus `event-subscriptions` and the MCP facet's token |
| `AUTHZ/DELEG-TRACES` | `$owner` of a delegated create is alice; the history entry has `deployedVia` = bob and no grant id; the event payload of a delegated data-plane write carries `actor` = bob | same, plus `verb-history` and `targeted-invalidation` |
| `AUTHZ/DELEG-CLIENT` | code plus verifier gives a secret once; a second redeem fails; a wrong verifier consumes the code; a never-valid secret for the live grant gets `401` with a body identical to the `401` causes in `DELEG-EXCHANGE-MISMATCH` (D3 steps 4 and 5); the secret exchanges and returns a new secret; the old secret afterwards gets `401` and revokes the grant (the new secret then fails too) | `delegated-client-actors` |
| `AUTHZ/DELEG-CLIENT-SUBJECT` | an ordinary bearer whose subject begins `client:` gets `401` on `GET /v1/tokens/grants` and on a `PUT`, the refused `PUT` creates nothing, and the refusal body does not say the prefix is reserved; alice's own bearer is `200` on the same requests | `delegated-client-actors` |
| `AUTHZ/DELEG-BOUND-NOT-FORGEABLE` | a verb that throws `delegation-bound` with no refusal in its tree gets `422` and the response does not carry the code; a verb that propagates a real refusal through a composition hop gets `403 delegation-bound`, and the response carries the server's detail even when the verb rewrote the message | `delegated-tokens` |
| `AUTHZ/DELEG-PROVENANCE` | `created` and `updated` carry subject and actor for a delegated write, and subject only otherwise; no member ever carries a grant id; a stranger gets the object's own refusal | `object-provenance` |
| `AUTHZ/DELEG-ACTOR` | `actor()` returns bob in a direct call, a composition hop, a switched frame, a hook fired by a delegated write, a firing of a registration made under delegation, an asynchronous operation (where supported), and a stamped verb invoked by bob's own bearer; it returns `none` under bob's own bearer elsewhere and under alice's own | `identity-actor` |
| `AUTHZ/DELEG-EVENT-ACTOR-FRAMES` | a write inside a verb invoked with the delegated token publishes `actor` = bob | `identity-actor`, plus `targeted-invalidation` |
| `AUTHZ/DELEG-SECRET-VALUE` | a delegated `value` write gets `403`; a delegated metadata create is allowed | `delegated-tokens`, plus `secrets-management` |

## Test plan (failing tests first)

- **Unit.**
  - Grant validation: actor equal to subject, any `prefixes` member, TTL clamping.
  - The delegated token's claims, the absence of `kid`, and recognition by `aud`.
  - That the snapshot is never wider than the creating credential.
  - That envelope claims are not matchable.
  - The exchange's order: verification before classification, and dispatch on `actor.kind`.
  - Secret rotation and reuse detection.
  - `RESTACT_DELEGATION` parsing: `on`, `off`, unset, and each refused value (empty, `0`,
    `false`, `no`, `yes`).
- **HTTP, on both backends.**
  - Every conformance row above, as a host test.
  - **Trusted header:** a request carrying a trusted identity header and a delegated bearer gets
    `401`, and the same header with an ordinary bearer behaves as today.
  - **Client-subject reservation (D8):** on a server advertising `delegated-client-actors`, an
    ordinary credential whose subject begins `client:` gets `401` on every ordinary authentication
    path (the HS256 bearer, a path-scoped sub-token, the trusted identity header, an OIDC-verified
    token, the MCP facet, and a principal `actor_token`), with the ordinary `unauthorized` problem
    and no mention of the prefix (the `detail` is byte-identical to the invalid-credential `401` of the same path, so it is no oracle; the check fails closed when no router scope is present). Off, or with no signing secret, the token is not advertised and
    the prefix is an ordinary subject. Only the exact, case-sensitive prefix is reserved.
  - **Guest-returned `delegation-bound` (restact#266):** a verb that throws the code with no
    refusal in its invocation tree gets `422` and the response does not carry the code; a verb that
    propagates a real refusal through a composition hop gets `403` with the host's detail even when
    it rewrote the message; both under `RESTACT_ISOLATION=process`. The existing pins that a guest
    cannot forge `forbidden` and the other reserved codes stay as they are.
  - **Off switch:**
    - booting off revokes every stored grant, and the routes answer `404`;
    - registration firings and stamped switches are refused;
    - booting on again revives no grant;
    - an unrecognized value refuses boot.
  - **PR 1 state:** the routes answer `404` and delegated tokens get `401` before advertisement.
  - **Native verbs:** `actor()` matches a guest verb's answer, and `header("authorization")` is
    absent under delegation.
  - **The worker wire:** a round trip of the delegation record under `RESTACT_ISOLATION=process`,
    asserted through `actor()` in the worker.
  - **Multi-node,** on the PostgreSQL backend:
    - a `DELETE` on one node refuses on the other within the advertised latency;
    - an off boot on one node revokes grants for both.
  - **Stored `prefixes`:** a grant record carrying `prefixes`, written directly to the store, is not
    live at exchange, at authentication or at a firing.
- **Attack each enforcement site.** For every row in the Sites table, a test must fail when that
  site's check is removed. Review confirms this by mutation, never by reading. This is the
  ADR-0092 lesson made into a rule. It applies above all to the stamp check at the switch, at the
  hook firing and at the registration firing, which are three separate sites. Setting the stamp is
  a separate site per write kind: a deploy, a rollback, a `policy` write, another property write,
  and the rollback re-stamp each have their own failing test.
- **Discovery.**
  - The four tokens and `delegation` are advertised only when signing is possible and delegation
    is not switched off.
  - `delegated-prefixes` is never advertised by this record's implementation.

## Provenance

Filed 2026-10-06 at the request of the downstream consumer (stackumi, `stackumi/stackumi`), as
Phase 3 of its channel-parity program. Its owner approved the slim delegation change in principle
on 2026-10-03 (ruling 1). On 2026-10-06 he ruled that:
- passing delegated permission on is host-refused (item 2);
- the in-app agent neither approves nor starts standing work (item 3);
- the read-only flag is included (item 9);
- `identity.actor()` is included (item 10).

The consumer's architect drafted this record against the draft's own text.

The same day, its owner ruled on the first draft's nine open questions (items 13 to 16), and an
adversarial security review found two critical, seven important and fourteen minor defects in that
draft. The two critical ones were:
- code installed under a grant outlived it (D6 c);
- the agent's own bearer could pass delegated permission on (D7).

This revision answers both, applies the other findings, and follows the rulings. The consumer's
coordinator chose the stamp (D6 c) over refusing elevated code outright.

Its owner ruled on the revision's three questions, and on the stamp's cost, the same day (items
17 to 20). A re-review of that revision found three items partly addressed and one residual. The
consumer's coordinator ruled the fixes the same day:
- read-only pauses stamped actions and hooks only, as item 14 reads;
- D8's storage rule has a disclosed fallback;
- two conformance cases were added;
- a rollback re-applies the stamp.

A second re-review found that a write share still let its grantee replace a hook's code. The
coordinator adopted the owner-only rule for hook code (D6 c), which the owner approved on
2026-10-06 with the rest of the text (question 13, item 22).

The consumer records this standard change in its `docs/spec-changes.md` (proposed until approved),
and the host change in its `docs/host-changes.md` at the pin bump.

## Amendment (2026-10-07) — D7 binds an actor only once it has exchanged the grant (E1)

**The defect.** D1 accepted any subject as `actor`, and D2 and D7 refused grant creation, renewal
and sub-token minting to the actor of any live grant. Any authenticated principal could therefore
name another as the actor of a grant and keep it alive by renewal. The principal it named lost
those acts with no notice and no remedy, since only a grant's subject can revoke it. The review of
the first implementing PR found this (E1). The consumer's owner ruled this amendment on
2026-10-07 (stackumi program ruling 32).

**The rule.** A principal is bound by D7's actor rule only while it is the actor of a live grant
**that it has exchanged**. Being named binds no one.
- **D1** gains a server-held field, `exchanged_at`: the time of the grant's first successful
  exchange. It is set once and never changed or cleared (a `PATCH` keeps it), and it is never on
  the wire. `last_used_at` stays a SHOULD for display. No rule reads it.
- **D3.** A successful exchange records `exchanged_at`, if it is unset, before it returns the
  token. The write is conditional on the grant still being stored and live, so it never revives a
  revoked grant. On a multi-node backend it is committed to the shared store. If it cannot be
  committed, the exchange fails `500` and issues no token.
- **D4, per request, step 2.** A grant with no recorded exchange is not live for authentication
  (`401`). No delegated request is served under a grant whose exchange the store does not show,
  for example after a restore (limit 6).
- **D2 and D7.** "The actor of a live grant" reads "the actor of a live grant it has exchanged",
  for grant `POST` and `PATCH` and for `POST /v1/tokens/sub`. The grants API and the sub-token
  mint apply one predicate. A cached copy of a grant that shows no exchange is never trusted: both
  D7's check and D4's refusal re-read it.

**Why the exchange is the line.** D7 stops a two-step chain. Under the grant, the actor shares or
gives the user's object to its own principal. Then, with its own bearer, it mints over that
access. The first step needs a delegated token for that grant. Only the exchange issues one, and
only against the actor's own proof (D3 step 5). A principal that has never exchanged a grant has
done nothing under it, so binding that principal protects nothing. And since only the actor can
exchange, the exchange is its consent: no one else can bind a principal.

**Alternatives rejected.**
- *A separate acceptance step.* It binds at the same point as the exchange and adds a route, a
  pending state and actor-side discovery. For an agent actor, acceptance would be automatic.
- *Letting the actor decline or relinquish any grant naming it.* If relinquishing lifted D7, the
  actor could exchange, share the user's object to itself, relinquish and mint at once: the chain
  D7 exists to stop, at a time of the actor's choosing. If it did not lift D7, it would not cure
  the lockout. Actor-side relinquishing stays not decided. Whenever it is decided, it MUST NOT lift
  D7 for a grant its actor has exchanged.
- *Restricting who may be named* (one's own agents, or an operator list). The standard has no
  notion of whose agent a principal is (limit 3). The consumer's sidecar principal is shared by a
  workspace's members. A list that admits humans keeps the lockout for them, and one that excludes
  them removes a supported use.

**Conformance and tests.**
- `AUTHZ/DELEG-ACTOR-NO-MINT` has bob exchange alice's grant before it asserts the refusals.
- New `AUTHZ/DELEG-ACTOR-NAMED-NOT-BOUND`:
  - while alice's grant naming bob is live and unexchanged, bob's own bearer creates a grant
    (`201`), renews it (`200`) and mints a sub-token (`200`);
  - after bob exchanges alice's grant, all three get `403` `delegation-bound`;
  - after alice revokes, all three succeed again.
- Unit: the field is set once, kept by `PATCH`, and not set by a failed exchange.
- Mutation:
  - a check that ignores `exchanged_at`, or reads `last_used_at` instead, fails the new case;
  - an exchange that skips the record fails `-NO-MINT`;
  - removing D4's refusal fails a restore test.

**Honest limit 20. D7 binds an actor from its first exchange, not from being named.**
- *Credentials minted before then survive.* Until a principal first exchanges a grant, its own
  bearer may mint sub-tokens (up to 900 s) and grants (up to 30 days). They keep working
  afterwards, and each reaches what that principal can reach when it is used, including shares the
  actor later gives itself under the grant.
  - This was already true of credentials minted before the principal was named. The line has moved
    from naming, which the subject controls, to the first exchange, which the actor controls.
  - The actor gains no capability, since it could always mint before being named.
  - The bound is unchanged: shares the user can see and remove (limit 18).
- *Exchanging is accepting.* An actor that exchanges a grant id it did not expect is bound until
  that grant ends, and its subject can renew it without limit. D3's `subject` check comes after the
  exchange, so an actor exchanges only grant ids that the user it serves gave it.

## Amendment (2026-10-07) — the exchange's write, and the order of its first refusals

Two rulings from implementing U1's token endpoints (stackumi program rulings 32 and 33, and the
review's X1). Neither changes a behaviour the ADR approved; each states one the text left open.

- **The exchange writes fields, never the record (X1).** A successful exchange sets `exchanged_at`
  (if unset), `last_used_at` and, for a client actor, swaps `secret_hash` and remembers the old
  one as superseded. It writes only those, in one conditional write, and keeps every other field
  from the stored row. A `PATCH` that narrows `read_only` or `expires_at` between the exchange's
  read and its write therefore survives, and the token's `exp` comes from the grant as written.
  A write that finds the grant revoked, or the presented secret already replaced, issues no token;
  the exchange then re-reads the grant and answers as a fresh request would, so a secret replaced
  by a concurrent exchange is a reuse and revokes the grant (D8).
- **Step 1 is first (ruling 33).** An `Authorization` header of any kind, a sub-token or a delegated
  token included, is the D3 step 1 `400` `invalid_request`. A sub-token or delegated token as the
  `actor_token` is the D3 step 3 `403` `delegation-bound`. A sub-token as the bearer of a grants API
  call is `403`. The conformance case `AUTHZ/DELEG-SUBTOKEN-NOT-A-PATH-IN` reads accordingly.
- **A limit never refuses a proof that verifies; `429` replaces only a failure (ruling 34).** The
  source is the TCP peer, so a party with no credentials could otherwise lock every caller behind
  a shared peer (a reverse proxy, loopback, a NAT) out of the exchange and of redeem. A verified
  bearer, a matching secret and a valid single-use code proceed whatever the state of their source
  or actor key. A failure from a key that has used up its budget answers `429` `quota`
  (with `Retry-After`) instead of its own status and is not counted again. Reusing a superseded
  secret revokes the grant whatever the source. A limited source's guesses are still evaluated,
  and they gain nothing: secrets are 256 bits, codes are single-use and random, and a bearer is
  an HMAC-verified credential.
- **Codes and secrets in the store.** A client grant's one-time code is stored as a hash with its
  PKCE challenge and deadline, and the first redeem attempt clears it. Superseded secrets are kept
  as hashes, the most recent 256. An older one is an ordinary `401`, not a revocation.

**Honest limit 21. The reference host's exchange and redeem rate limits are coarse.**
- *The source is the TCP peer.* Every caller behind a proxy shares one source, and
  `X-Forwarded-For` is never read (it is the caller's own claim). An IPv6 peer is keyed by its
  /64, and an IPv4-mapped IPv6 peer by its IPv4 address. A shared source reaches its budget
  sooner, which costs those callers only a `429` in place of a failure, never a valid proof
  (ruling 34).
- *State is per process.* The counters are in memory, so N nodes give N times the budget, and a
  restart clears them.
- *The key map is bounded.* At most 10,000 keys are tracked per window. While the map is full of
  live windows, a failure from a key it does not track answers `429` (fail closed), so flooding
  distinct keys cannot buy an unlimited one.
- *The limiter does not shed load.* A limited key's failing request is still fully evaluated (an
  HMAC verify, a grant read, a SHA-256, and for redeem a `consume_client_code` transaction); only
  the answer changes to `429`. It tells well-behaved callers to back off but does not protect the
  host's CPU or store from a flood, which is the operator's proxy to handle.

**Honest limit 22. A router served without connect info rate-limits every caller as one
source.**
- The exchange and redeem limiters key on the TCP peer (limit 21). A router built in-crate and
  served without `into_make_service_with_connect_info` supplies none, so every caller shares
  the one `unknown` bucket. No public API builds such a router today (`build_router*` are
  `pub(crate)`; `run`/`run_default` always supply connect info), so this bites only in-crate
  construction (the host's own tests) and any future public router API. The routes are still served, not refused at mount: a shared
  budget costs callers a `429` in place of a failure, never a valid proof (ruling 34).
- `serve()` always supplies connect info, so the stock host is not affected.

## Amendment (2026-10-08) — a guest-returned `delegation-bound` is honoured only on host-recorded propagation (restact#266)

D7 and D6 c answer `403 delegation-bound`, and the host honours a reserved code a guest returns,
on the premise that the guest is faithfully propagating a sub-invocation's host failure. For this
code that premise is checkable, and it was not checked: a verb could throw the code itself (the
host-error tag is public) and the bridge, and any client keying on it, would tell an agent to ask
the user about a refusal that never happened.

**The rule.** The host records, per invocation tree, the detail of the `delegation-bound` refusal
it itself delivered (the stamp check at the authority switch, D6 c). A guest-returned
`delegation-bound` keeps `403` and its code only if the tree holds that record, and then its detail
is the recorded host detail: one fixed sentence that names no route and carries no value a guest
influenced (the concrete route of a composition hop is the guest's own string, and resolution walks
up the path, so any route text would be a guest-authored channel). Otherwise it is an ordinary application error:
`422` `invalid-input`, with the guest's message and without the code. The record lives in host
state and holds no guest-influenced text, so nothing a guest can write reaches it; under `RESTACT_ISOLATION=process` the whole tree runs
in the worker, which applies the same rule before the answer crosses the wire. Every other reserved
code keeps today's behaviour. No protocol change: draft-00 §Errors is silent on which codes a guest
may return.

**Honest limit.** A verb whose tree really was refused, and that caught the refusal and then threw
the code for another reason, still gets `403` with the host's detail. The words are true: the
tree's authority was refused. The first refusal of a tree is the one recorded.

## Amendment (2026-10-08) — D8's reservation covers credentials only (review of c69947a, Ruling 79)

D8 refuses an ordinary credential whose subject begins `client:`. It does not rewrite subjects that
the host stores. The reservation's purpose is that `actor()` and the provenance `actor` member can
be trusted to name a client, and that holds: the actor slot cannot be spoofed by a principal.

**Honest limit 23. A `client:` string can still appear in a stored subject slot.**
- Ownership is fixed (ADR-0111), so no write sets a verb's policy `owner` or an object's `$owner`
  to `client:abc123`: D1 refuses any change of owner, and the operator's `admin-reown` refuses
  `to: "client:…"` (D3). A `client:` string in an owner slot can therefore only be data written
  before ADR-0111, which keeps its subjects. Where one exists, `runs_as=owner` frames and the
  provenance `subject` read it, and `caller.actor()` is null unless a delegation bounds the frame,
  and then it is that delegation's real actor; the slot is not spoofed.
- **Consumers MUST identify a client only by the `actor` value, never by a subject's prefix.** The
  provenance `actor` member, event-payload `actor` and `actor()` are bare id strings (no `kind`): a
  value there names a client exactly when it begins with the bytes `client:`, on a server that
  advertises `delegated-client-actors`; elsewhere no actor is a client. That is safe because
  D8 refuses every credential carrying that prefix at exchange, so a principal actor can never take
  such an id. In the grants API (not provenance) use the grant's `actor.kind == "client"`. Never
  read a `subject` member's prefix.
- Lookalike prefixes (a Cyrillic `с` in `сlient:`, `Client:`, full-width forms) are not reserved.
  They are ordinary subjects, and a consumer MUST NOT read them as clients either, nor rely on how
  a raw id looks.
- The reservation applies per node and over time. Data written while delegation was off (or the
  signing secret absent: trusted header, OIDC) keeps its subjects after delegation is turned on, and
  a mixed-posture cluster on a shared store can hold and serve them.
- On an embedder's custom routes, an authentication error (including this refusal) degrades to the
  anonymous principal rather than `401`. An embedder that re-verifies bearers itself, from the raw
  header, MUST apply the same rule.

**Refusal detail.** Each refusal's `detail` is byte-identical to the invalid-credential `401` on the
same path (the forged-signature `401` for an HS256 bearer, the verification failure for OIDC), so it
is no oracle. The trusted-header path has no such `401`, because the proxy's value is taken at face
value and no bearer was sent, so it answers a plain detail that mentions no bearer. The reservation
fails closed where no router scope is present (an authenticating call on a task spawned outside the
router layer), where recognising a delegated token keeps its refusing default.
