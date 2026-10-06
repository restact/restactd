# ADR-0109 — Delegated tokens: a user's grant, exchanged by an agent, carrying both identities

- Status: proposed (becomes accepted when the implementing PRs merge)
- Date: 2026-10-06
- Feature tokens: `delegated-tokens`, `delegated-client-actors`, `identity-actor`, `object-provenance`
- Approval: this is a change to the standard. Its text needs the consumer's owner's approval before
  any implementation starts. Nine points go beyond his rulings and are listed under
  [Open questions for Chris](#open-questions-for-chris), each with a recommendation. The decisions
  below are written assuming each recommendation is accepted.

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
    structure, not by convention.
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
  verbs, so that narrowing is not available here. Its bounds have to reach every frame and every
  guest binding the request causes (D6). This is the "policy.rs-wide refactor" ADR-0092 declined,
  and it is this record's main cost.

## Decision

### D1 — The grant

A **grant** is a durable, server-held record. With it, one principal (the **subject**) lets one
**actor** act for them, within bounds. Its fields:

| Field | Meaning |
|---|---|
| `id` | opaque, at least 128 random bits. An identifier, not a credential: exchanging needs the actor's proof (D3). |
| `subject` | the creating principal's subject. Immutable. |
| `actor` | `{"kind":"principal","sub":"<subject>"}`, or `{"kind":"client","id":"client:<random>","label":"<text>"}` (D8). Immutable. |
| `prefixes` | optional list of object-path prefixes. Absent means "wherever the subject's own permissions reach". |
| `read_only` | boolean. Defaults to `true` when the request omits it. |
| `snapshot` | the creating credential's roles, groups, scopes and scalar claims, captured at creation and re-captured at every `PATCH`. Never returned on the wire. |
| `created_at`, `expires_at` | `expires_at` ≤ `created_at` + the advertised `grantTtl.maxSeconds` (D12) |
| `label` | optional display text, at most 200 characters |
| `last_used_at` | the time of the last successful exchange (SHOULD) |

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

### D2 — The grants API

All routes live under the `/v1/tokens/` namespace, which `POST /v1/tokens/sub` already claims
(D12). The wire uses snake_case, matching the sibling sub-token endpoint.

| Request | Result |
|---|---|
| `POST /v1/tokens/grants` | `201` with the grant. Body: `actor` (a subject) or `client` (D8); then `prefixes?`, `read_only?`, `ttl_seconds?` (clamped to `grantTtl.maxSeconds`, never refused) and `label?`. |
| `GET /v1/tokens/grants` | `200`, the caller's own live grants, newest first, paginated as draft §Collections defines |
| `GET /v1/tokens/grants/{id}` | `200`, or `404` when the grant is absent, expired, revoked, or not the caller's (one answer for all, so there is no existence oracle) |
| `PATCH /v1/tokens/grants/{id}` | `200`. Any of `prefixes`, `read_only`, `ttl_seconds` (resets `expires_at` from now, clamped) and `label`. Re-captures the snapshot from the presenting credential. Narrowing and widening are both allowed: only the subject can call it. |
| `DELETE /v1/tokens/grants/{id}` | `204`; the grant is revoked. Again, or for another's grant: `404`. |

The following rules apply to every route above:
- An anonymous caller gets `401`.
- A sub-token or delegated caller gets `403` `delegation-bound` (D7).
- Excess requests, or a per-subject cap on live grants, give `429` `quota`.
- `prefixes`, when present, is a non-empty list of addressable object paths, each in canonical
  form with no empty, `.` or `..` segment. A server MAY cap the list length and MUST document
  the cap. An empty list is `400`, because "no prefixes" and "every prefix" must never be
  confused.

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

1. A request with an `Authorization` header gets `400`. The actor is proven only by
   `actor_token`.
2. `resource`, `audience` or `scope`, or a `requested_token_type` other than an access token,
   gets `400`. Narrowing lives on the grant, not on the exchange.
3. An `actor_token` that is itself a delegated token or a sub-token gets `403`
   `delegation-bound` (PX-3).
4. An `actor_token` that does not verify through the server's ordinary bearer verification gets
   `401`.
5. An unknown, expired or revoked grant, or an actor mismatch, gets `401`. The causes are
   indistinguishable on purpose.

The actor mismatch is either a principal actor's `sub` that differs from `grant.actor.sub`, or a
client secret that does not match the grant's stored hash.

**Rate limits.** The endpoint is rate-limited per grant and per actor, with `429` `quota`.

**Success** is `200` `{"access_token", "issued_token_type":
"urn:ietf:params:oauth:token-type:access_token", "token_type": "Bearer", "expires_in"}`, sent with
`Cache-Control: no-store`.

**Errors** are Problem Details, as for every other route in this protocol, with one added member
`error` that carries the RFC 6749 §5.2 code (`invalid_request`, `invalid_grant`). OAuth client
libraries can then branch on it. Status codes follow this protocol's error table, not RFC 6749's:
an `invalid_grant` here is `401`, where RFC 6749 uses `400`.

### D4 — The delegated token and the delegated principal

**The token.** It is signed with the server's ordinary bearer key (in the reference host, HS256
under `RESTACT_JWT_SECRET`, the same key and the same `mint_hs256` signer that sub-tokens use).
Its claims:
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

**Per request.**
1. Verify the signature and `exp`.
2. Load the grant and check that it is live, that `grant.subject == sub`, and that
   `grant.actor == act.sub`. Otherwise the request gets `401` `unauthorized`.
3. Build the **delegated principal**:
   - the subject is `grant.subject`;
   - roles, groups, scopes and claims come from `grant.snapshot`;
   - a delegation record carries `{actor, grant, prefixes, read_only}`.

**What the token itself never contributes.** Its own claims (`act`, `grant`, `aud`) are never
visible to a matcher or to `identity.claim()`. All bounds come from the stored grant on every
request, so a `PATCH` or a `DELETE` takes effect on the next request without a new token.

**The actor adds no authority.** Policy is evaluated as the subject. A matcher naming the actor's
own principal does not admit a delegated request.

**Liveness and caching.**
- Liveness is checked once, when the request is authenticated, and a request already in flight
  completes.
- A server MAY cache grant state, for at most the advertised `revocationLatencySeconds` (D12).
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

**Prefixes** (OQ1). When `prefixes` is present, segment-boundary containment applies: `ws/1`
contains `ws/1` and `ws/1/x`, but not `ws/10`. This is the existing `sub_tokens::in_scope` rule.
Containment applies to:

| Kind of access | What must lie inside a granted prefix |
|---|---|
| A data-plane object path, including `?meta=` facets | the path itself |
| A verb route | the object it is bound to |
| A definition route containing a wildcard | its literal part up to the first `{`. So deploying `ws/{id}:x` under a `ws/1` grant is outside, because it changes every workspace. |
| An unbound root verb | always outside |
| A listing | the container. A server MUST NOT disclose an entry outside the prefixes, and MAY meet this by refusing any listing whose container is not inside a prefix. |
| An event topic or a registration target | the topic or target path |
| A connector record or a secret reference resolved during a frame | the record's path |

**Read-only** (OQ2). A `read_only` grant admits only these:
- `GET` and `HEAD` of stored representations and facets;
- `GET` invocations of functions.

It refuses every other method:
- writes and deletes, including `$policy` and `$owner` writes;
- deployments and verb-property writes, and rollback;
- action invocations;
- registrations and operation cancellation;
- the token endpoints.

In any frame of the tree, it also refuses outbound calls (`mediated-egress`) and model calls
(`llm-connector`). A function cannot write (draft §HTTP Method Semantics, "a `GET` is therefore
side-effect-free end to end"). It can still spend and send, which is why those two calls are
refused separately.

**The refusal is `403` with a new `restact_code`, `delegation-bound`.** It is decided from the
request and the grant alone, before policy or existence is consulted, so it is no existence
oracle. Inside a frame, the guest sees the same error a policy denial gives it, with no new WIT
error case. The code lets the consumer's agent tell "the grant forbids this; ask the user" from
"the user may not do this".

### D6 — The bounds follow the work

ADR-0092's lesson, applied. The delegation record is threaded by the host beside the frame
originator ([ADR-0084](0084-identity-invoker.md) `invoker`), and like it, it is never re-derived:

- **Composition hops and authority-switched frames.** It passes through `runs_as=owner`
  ([ADR-0044](0044-runs-as-owner.md)) unchanged. The switched frame keeps its owner authority (the
  attenuated owner, as today) and is additionally bound by the delegation. The actor is stamped on
  its writes (D9). Composition is the same, through both executor backends. The
  process-isolation worker's wire format gains the delegation record. Today that wire format
  carries no `sub_scope`, because sub-tokens never reach a worker
  (`host/src/lib.rs:2350-2361`).
- **Lifecycle hooks fired by a delegated write** (OQ5). The hook still runs under its registrant's
  authority, never the writer's (draft §Events). It is additionally bound by the triggering
  delegation, and its writes carry the actor. Without this rule, a confined agent could deploy an
  `onChange` hook inside its prefix whose body writes outside it, then write once to fire it. A
  hook fired by a write that was not delegated is unaffected. Hook-to-write-to-hook chains carry
  the record.
- **Registrations made under delegation** (OQ5). Schedules and subscriptions store the grant id.
  Each firing runs as today, as the registrant's attenuated authority captured at registration,
  and is additionally bound by the grant. A firing whose grant is no longer live is skipped. As
  in [ADR-0110](0110-verb-subscriptions-read-gate.md), the skip is final, is not redelivered, and
  is recorded in the operator log. The registration itself remains, and the subject may delete
  it.
- **Asynchronous operations** started under delegation complete under the bounds captured when
  they started.

### D7 — Never-delegable acts, and surfaces refused under delegation

**PX-3, ruled and host-enforced.** A delegated principal is refused `403` `delegation-bound`
for:
- every method of the grants API (D2);
- the exchange, whether as the caller or as the `actor_token` (D3);
- client-actor redemption (D8);
- sub-token minting (`POST /v1/tokens/sub`).

Draft §Path-scoped sub-tokens' rule 2 gains the converse: a sub-token is refused `403` on the
grants API and the exchange. A delegated request therefore can never create, extend or pass on a
credential. Because only a subject's own credential creates grants, PX-5 is host-enforced too:
an agent cannot start a standing grant.

**Refused surfaces in v1** (OQ3). These are refused outright under delegation, because the
bounds cannot be shown to hold there:
- **SSE subscriptions.** A stream outlives revocation, and its read gate runs once at subscribe.
- **The remote MCP facet** ([ADR-0093](0093-remote-mcp-facet.md)). It is refused for sub-tokens
  already, and the consumer's agents use the verbsmith bridge over HTTP instead.
- **Embedder custom routes.** The host cannot know what they touch.
- **The administrative routes** (`/admin/reset`, `/admin/checkpoint`). They are host
  administration, not an application outcome.

### D8 — Client actors (`delegated-client-actors`)

This is for an actor that is a program on the user's machine and has no principal of its own: the
consumer's Claude Code plugin. The flow follows RFC 8252 loopback sign-in with RFC 7636 PKCE.

1. The program starts a loopback listener and opens the consumer's sign-in page with a
   `code_challenge`.
2. That page, in the user's own session, calls `POST /v1/tokens/grants` with
   `{"client": {"label", "code_challenge", "code_challenge_method": "S256"}, …}`.
3. The host assigns the actor id `client:<random>` and returns the grant plus a one-time `code`.
   The code lives at most 120 s.
4. The page relays the code to the listener. **The host never redirects.**
5. The program calls `POST /v1/tokens/grants/redeem` with `{code, code_verifier}`. This route is
   unauthenticated, and is refused if it carries a sub-token or a delegated token.
6. The host checks the S256 verifier and returns `{grant_id, grant_secret, actor}`, exactly once.

**Single use.** The code is consumed by its first redeem attempt, successful or not, so a
verifier cannot be guessed online.

**The grant secret.**
- It is at least 256 random bits and is stored only as a hash.
- It is the client's `actor_token` (D3), and it is not a bearer for any other route.
- Its exchanges are rate-limited like any other.

**The actor id is random, so it does not reveal the user.** For principal actors, the actor id is
the principal's subject. An actor id SHOULD NOT encode the delegating subject, because D9 to D11
show it wherever the subject is not shown.

### D9 — Traces (part of `delegated-tokens`)

- **`$owner`.** An object created under delegation is owned by the subject. This is the existing
  rule, since the subject is the principal. The consumer's agent therefore stops owning what it
  builds for a user.
- **Verb history** ([ADR-0089](0089-verb-deployment-history.md)). A deployment or rollback made
  under delegation records `deployedVia` (the actor id) and `deployedGrant` beside the existing
  `deployedBy` (the subject), on the current version and on each history entry it later becomes.
- **Lifecycle and auto-published events.**
  - The payload gains an optional `actor` member when the mutation ran under delegation,
    including writes in frames D6 binds.
  - Event names are unchanged: `onCreate`, `onChange` and `onDelete` stay the only names, so
    subscribers keyed on the fixed names keep working.
  - `subject` keeps its meaning: the principal the write ran as.
- **Telemetry** ([ADR-0100](0100-observability-tracing-otlp.md); reference host, not normative).
  - `restact.caller.kind` gains `delegated`, which amends ADR-0100 D4's closed list.
  - The auth span and the access log gain `restact.auth.actor` and `restact.auth.grant_id`.
  - Neither of the two new attributes is ever a metric attribute, because of the cardinality
    budget.

### D10 — The provenance facet (`object-provenance`)

`GET /v1/<obj>?meta=provenance` returns the following (illustrative):

```json
{ "created": { "subject": "alice", "actor": "agent:ws1:marvin", "grant": "g_7f…", "at": "2026-10-06T14:02:11Z" },
  "updated": { "subject": "alice", "at": "2026-10-06T15:40:00Z" } }
```

**What is recorded.**
- It covers every committed mutation of the object (OQ6), not only delegated ones:
  - data-plane and capability writes;
  - blob writes;
  - `$policy` and `$owner` writes.
- It is committed atomically with the write it describes.
- `subject` is the principal the write ran as, the same meaning as the event payload's
  `subject`. In an authority-switched frame or a hook, that is the owner, so the facet never
  discloses the frame originator, which stays behind ADR-0084's grant.
- `actor` and `grant` appear only for a write made under delegation.
- An object last written before the feature existed returns no `created` or `updated` member.

**Who may read it.** It is read-gated by the object's own `read` (OQ6). It answers `404` or
`403` exactly as a `GET` of the object would, and is confined under delegation like any other
path. It is a facet only, never surfaced in the object's representation.

**Why a separate token.** The facet is optional storage for a host. A server can implement
delegation without it.

### D11 — `identity.actor()` (`identity-actor`)

The `identity` interface gains one method, in the frozen `rest-act:plugin@0.1.0` package. It is
added the same way `groups()` (`caller-groups`) and `invoker()` (`identity-invoker`) were: a new
method on an existing interface, behind its own token, with no world or package version change.
The sketch is illustrative; the WIT doc comment is the contract.

```wit
/// The delegation actor (ADR-0109): the identifier of the actor whose grant
/// bounds this frame, or none when this frame runs under no delegation.
/// Host-asserted, never derived from request input. Threaded with the
/// delegation through composition, authority-switched frames, hooks fired by
/// a delegated write and firings of registrations made under delegation (D6).
/// Discloses the actor id only: never the delegating subject. Ambient.
actor: func() -> option<string>;
```

**What it returns.**
- For a principal actor, its subject. For a client actor, `client:<random>`.
- `none` for any request not authenticated by a delegated token, **including the actor's own
  bearer**.

**Ambient (OQ4).** It is not behind a deploy-time grant. Its primary consumer is a refusal: an
approval verb that checks `actor() != none`. A refusal that depends on a deploy flag fails open
when the flag is forgotten, because a frame without the grant would read `none`, which is the same
answer as "not delegated". The exposure is argued under the Spec changes entry for draft §Caller
Identity, which needs one amended sentence.

**Runners.** The js-runner gains `caller.actor()`. That means a real `js_runner.wasm` rebuild and
a downstream vendored resync. The py-runner may lag, per the `invoker` precedent.

### D12 — Discovery, configuration, reserved paths

**Four independent tokens.**
- `delegated-tokens`: D1 to D7 and D9.
- `delegated-client-actors`: D8. It requires `delegated-tokens`.
- `identity-actor`: D11. A server advertises it only alongside `delegated-tokens`.
- `object-provenance`: D10. It is usable without delegation.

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
has not switched delegation off. The off switch is a new environment variable, provisionally
named `RESTACT_DELEGATION=off`. Switched off, the token is withdrawn, every delegated token gets
`401`, and the grants routes return `404`.

**Reserved paths.** A server advertising `delegated-tokens` reserves the object paths
`tokens/grants` and `tokens/exchange` beneath `/v1/`. They are static routes beside the `/v1/{*path}`
wildcard, like the existing `/v1/tokens/sub`, `/v1/modules` and `/v1/schedules`.

### D13 — Secret values stay the user's to type (OQ7)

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
| Web UI (the user) | The only party that creates, lists, renews, upgrades and revokes grants (D2). That covers the Ask/Auto switch, the Ask-mode approval upgrade and the "Active permissions" dialog. |
| Sidecar agent | Acts as the user, within the grant's bounds (D4–D6). Cannot manage grants, mint sub-tokens or re-exchange (PX-3, D7). Approval verbs can refuse it via `actor()` (PX-4, D11). Cannot start a standing grant (PX-5, D7). Cannot write secret values (X1, D13). |
| Plugin agent | The same as the sidecar, through a client actor (D8). Ruling 5 (the plugin does what the user does, braked by Claude Code's classifier) holds within PX-3 and X1. |

PX-3 to PX-5 are approved exceptions (2026-10-06, items 2 and 3). Their rows in the consumer's
`docs/channel-parity.md` are still to be written. X1 is that register's existing row.

## Interactions

- **[ADR-0108](0108-verbs-private-by-default.md).**
  - A deployment under delegation is a deployment by the subject. The verb is born owner-only,
    owned by the subject, and `exec` behaves as it does for the subject.
  - A `readers:<path>` matcher evaluated for a delegated principal applies the grant's prefixes,
    exactly as the resolver already applies sub-token confinement (`host/src/wasm_exec/data.rs:2166`).
  - Conditional verb management, `verb-reference-deployment` and the partial-policy rule (D14)
    are unaffected.
- **The elevated-`llm` rule** ([ADR-0095](0095-typed-connectors-llm.md) D6.5; the consumer's
  ADR-0038 D12).
  - An elevated verb importing `llm` makes its `execute` policy the spend policy of its
    connectors. A delegated owner satisfies `execute: ["owner"]`, so the user's agent can spend
    through the user's own elevated `llm` verbs, and the agent's own budget never sees it. This
    record does not settle that. It supplies the means to: `actor()` (D11), with which such a
    verb can refuse an actor, and the read-only refusal of `llm` calls (D5).
  - The consumer's ADR-0054 chooses between refusing an actor there and charging the agent's
    budget.
  - Its lint (`d12ElevatedLlmFindings`) reasons about execute lists that admit an agent subject.
    Under delegation, every owner-executable elevated `llm` verb is agent-reachable, so the
    lint's model needs revisiting.
- **Strict object binding** ([ADR-0030](0030-object-binding-modes.md)).
  - The ancestor-ownership check is evaluated for the subject. The rollback exemption is
    unchanged.
  - Confinement applies to the deploy target (D5), so a confined grant cannot deploy onto an
    ancestor outside its prefixes, even one the subject owns.
- **Verb subscriptions** (ADR-0110). The registrant of a subscription made under delegation is the
  subject, attenuated as today, and bound by the grant (D6). Both read gates are evaluated with
  the grant's confinement applied, and a dead grant skips the delivery.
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
  sub-tokens: D1–D7 and D9. **New §Client actors** (OPTIONAL, `delegated-client-actors`): D8.
- **Draft §Execution identity.** One paragraph: a request authenticated by a delegated token runs
  as its subject, bounded by the grant, and those bounds follow every frame the request causes
  (D6).
- **Draft §Path-scoped sub-tokens**, enforcement rule 2: a sub-token is refused `403` on the
  grants API and the exchange (D7).
- **Draft §Caller Identity.** The paragraph ending in ADR-0084's sentence is amended to this text
  (verbatim proposal):

  > A server MAY additionally expose, through this interface, the **delegation actor** of the
  > invocation ({{delegated-tokens}}), as an OPTIONAL feature (token `identity-actor`). This value
  > is ambient: it is returned in every frame whose work runs under a delegation's bounds,
  > authority-switched frames included, and none otherwise. It discloses the actor's identifier
  > only — never the delegating subject, nor any role, scope, group, or claim. Apart from this
  > value and the explicitly granted frame originator, a server MUST NOT expose through this
  > interface any identity other than the request's runs-as-caller principal.

  The exposure, argued on its own terms:
  - Every trace this record adds already shows the actor to the same audiences:
    - provenance, to the object's readers;
    - the event payload, to its subscribers;
    - verb history, to the verb's writers.
  - The actor id is by construction not the subject (D8).
  - Unlike ADR-0084's case, the decisive consumer is a refusal, and a refusal behind a grant fails
    open.
- **Draft §Deployment history**: a history entry made under delegation SHOULD record the actor
  beside the deployer (D9).
- **Draft §Events**: the auto-published payload MAY carry an `actor` member, and MUST carry one
  for a mutation made under delegation on a server advertising `delegated-tokens` and
  `targeted-invalidation` (D9).
- **Draft, new facet** `?meta=provenance` (OPTIONAL, `object-provenance`), beside
  `?meta=policy`: D10.
- **Draft §Errors** and §IANA: `delegation-bound` (`403`) joins the error table and the error-code
  registry. §IANA notes the two `urn:restact:` token-type URIs as provisional.
- **Draft §Security considerations**: a **Delegation** bullet. It states the honest limits under
  Consequences, chiefly that code and permission changes made under delegation outlive the grant.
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
- **Confinement at the request's target only.** It is cheap, but one deployment escapes it: a verb
  inside the prefix that writes outside it, run as the user. D6 exists because of that.
- **Subject-only attenuation.** This is ADR-0092's default and is simpler. It drops `role:`,
  `group:`, `scope:` and `claim:` grants, so it breaks the consumer's `role:user` features (D1)
  and the ruling's "the user's own permissions".
- **Re-reading roles from the identity provider on each request.** The host has no directory and
  no call path to the IdP. The snapshot, re-captured on renewal, is the honest substitute.
- **A grant secret for principal actors too.** It is redundant with the actor's own bearer, and is
  one more secret to leak.
- **The grant id as the whole credential.** Grant ids appear in provenance (D10), so anyone able to
  read a provenance record could exchange.
- **`actor()` behind ADR-0084's deploy grant.** It fails open for its main consumer (D11, OQ4).
- **`/v1/grants` at the top level.** It would shadow an application's top-level `grants` object.
  `/v1/tokens/` is already claimed.
- **Errors in RFC 6749's shape and statuses.** This protocol has one error contract. The `error`
  member keeps OAuth libraries working.
- **A host "no self-grant" rule**, which would refuse a delegated policy write naming the actor's
  own principal. It is incomplete:
  - a share by role, by group, to the public, or to another principal the actor controls;
  - an ownership transfer.

  Any of these achieves the same thing, so the rule would suggest a containment the host does not
  provide.

## Consequences

### Honest limits

1. **What the agent leaves behind outlives the grant.** Revocation stops the agent; it does not
   undo what the agent did. These all keep working after revocation, including when the user or
   anyone else triggers them:
   - verbs it deploys, replaces or makes `runs_as=owner`;
   - hooks it deploys;
   - `$policy` shares and ownership transfers it makes;
   - connections it wires.

   A share to the agent's own principal gives it access with no grant at all. Prefix confinement
   bounds the agent's **direct** reach during the grant. It does not bound the reach of code the
   agent writes, once someone else runs that code.

   The mitigations sit with the consumer:
   - Ask mode, which is read-only and host-enforced;
   - its tripwire on sharing, permission changes and connections, which the harness enforces;
   - `deployedVia` in verb history and the actor in provenance, which make the agent's work
     findable.

   The "Active permissions" dialog shows grants, not these.
2. **Role snapshots go stale.** A role removed after a grant was created or last renewed keeps
   working until the grant expires or is renewed. This is worst with an external OIDC provider,
   but HS256 and brokered sign-in tokens are snapshots too. Grants lengthen the window to the
   grant's lifetime: up to 30 days.
3. **No user directory.** Removing a user does not revoke their grants. Their agent keeps acting
   for them until expiry. The reference host's remedies are the off switch (D12) and, for
   principal actors only, rotating the signing key. Rotation does **not** stop client actors,
   whose grant secrets do not depend on the key. Per-subject operator revocation is OQ9.
4. **Signing key required.** An external-OIDC-only deployment must now also set
   `RESTACT_JWT_SECRET` to offer delegation. For the consumer, that changes its posture matrix,
   and its `smoke-m12-net` cells must be re-verified.
5. **Trusted-header deployments.** The proxy's identity wins over any bearer, so delegation works
   only for requests that reach the host without the proxy's identity headers.
6. **Restoring a backup** taken before a revocation brings that grant back. There is no grant
   epoch (Not decided here).
7. **Requests and operations already in flight complete** after revocation. Registrations stop at
   their next firing.
8. **A client actor's identity is possession of a secret** on the user's machine. The consumer's
   sign-in page must say so.
9. **The actor's own grants do not apply under delegation.** A verb whose `execute` names only the
   agent's principal refuses the agent acting for a user. This is by design, and is the
   consumer's ADR-0054 to map.
10. **PX-1 and PX-2 are not host-enforced by `actor()` alone.** A verb can refuse an actor, but a
    direct data-plane write to a record the user may write bypasses verbs (OQ8).
11. **Confinement and the consumer's layout.** A confined grant cannot reach shared registries
    outside its prefixes. The consumer's `apps` index and `members` roster are root-level objects
    (`scripts/seed-workspace.sh`), so a grant confined to `ws/<id>` cannot register an app or
    enroll a member. The consumer's ADR-0054 either grants those prefixes too, leaves the list
    unset, or keeps those acts for the user.
12. **Discovery still lists verbs outside the prefixes.** This is the existing ADR-0108
    consequence: discovery is served to every caller.

### Sites (reference host, as of `5668bf9`)

| Site | Change |
|---|---|
| `host/src/auth.rs` (`Principal`, `SubScope`, `authenticate`) | a delegation record on `Principal`; `aud` `restact-delegated` routed to a grant-backed constructor, beside the `restact-subtoken` branch |
| `host/src/lib.rs` (`authenticate_request_inner`) | the precedence chain is unchanged; recognition is on the bearer path only |
| `sub_tokens::deny_unscoped` call sites: `management.rs:480`, `checkpoint.rs:201`, `admin.rs:65`, `lib.rs:1902` (custom routes), `lib.rs:2657` (`/v1` listing), `lib.rs:3391`, `invoke.rs:406/442/482` (operations), `registrations.rs:287/492/528` | each site gets its delegation decision: confinement of the named path, read-only, or the D7 refusal |
| `lib.rs:3177` (`enforce_object_scope`, the data plane) | confinement and read-only on every data-plane request |
| `wasm_exec.rs` `invoke_core` / `run_tree` | the delegation threaded beside `invoker`, unchanged across a `runs_as_owner` switch |
| `wasm_exec.rs` `on_object_write` / hook firing; `registrant_principal` (`:531`) | hooks fired by a delegated write carry the record (D6); the payload gains `actor` (D9) |
| `wasm_exec/data.rs`, the guest object bindings (`object_read_allowed` `:2104`, `readers_can_read` `:2162`, `authorize_governed_policy_write` `:2280`, and the other decision points in that file) | confinement of every path a frame touches. Today no in-frame confinement exists at all: sub-tokens never reach a verb. |
| `process_exec.rs` worker request; `lib.rs:2350-2361` | the worker wire format carries the delegation record |
| `registrations.rs` | grant id on a registration; liveness and bounds at each firing; skip as ADR-0110 does |
| `egress.rs:2205`, `llm.rs:445` (the existing sub-token refusals) | read-only refusal (D5); confinement of connector and secret paths |
| `mcp_facet.rs:416`, `sub_tokens.rs:240` (the mint refusal) | the D7 refusals |
| `management.rs:659`, `:1121` (`deployed_by`) and the history JSON | `deployedVia`, `deployedGrant` (D9) |
| `telemetry/facade.rs:140` (`caller_kind`) and the auth span | `delegated`; the two attributes (D9) |
| `discovery.rs` (around `:280-365`) | four tokens and `delegation`, computed from live state |
| the store (both backends, PostgreSQL included) | grant records, with secret hashes, and the provenance record committed with each write (D10) |

**Suggested shape** (illustrative). This makes confinement hard to forget: enforce it where a
principal meets a path in the store-access layer the guest bindings already share, not at each
caller. A new binding then inherits it, as ADR-0108 suggested for its resolver.

### Implementation cost and the PR split

There are three upstream PRs, sequenced, each with its failing tests written first.

1. **PR 1, the grant and the exchange (M).**
   - The spec text for the whole record. The registry rows, OpenAPI enum and `serviceConfig`
     change, with their plugin mirrors.
   - The grant store on both backends, the grants API (D2), the exchange (D3) and client actors
     (D8).
   - The D7 refusals at the token endpoints.
   - **Authentication refuses every delegated token with `401` until PR 2**, and no token is
     advertised. The intermediate state is therefore safe.
2. **PR 2, enforcement and the traces that belong to `delegated-tokens` (L). This is the risky
   one.**
   - The delegated principal, liveness, the bounds (D5) through every frame (D6), the refusals
     (D7), the secret-value rule (D13), and the event, history and telemetry traces (D9).
   - It advertises `delegated-tokens` and `delegated-client-actors`.
   - If it must split, the edge half (data plane, read-only, refusals) cannot advertise the token
     without the in-frame half while prefixes are in v1 (OQ1).
3. **PR 3, provenance and `actor()` (M).**
   - The facet (D10), with its atomic write.
   - `identity.actor()` (D11), with the js-runner binding and the `js_runner.wasm` rebuild.
   - It advertises `object-provenance` and `identity-actor`.

Then comes the consumer's pin bump, the ninth: the `rev-bump-restact` skill, a
`docs/host-changes.md` row and a `docs/spec-changes.md` row. `scripts/spike-smoke.sh` gains one
exchange, one revocation, one confinement and one read-only assertion.

### Not decided here

- Honoring delegation issued by an identity provider (an external `act`).
- Grants created by anyone other than their subject, such as an administrator.
- Actor-side listing or relinquishing of grants.
- Narrowing per exchange.
- A grant-bound SSE stream, and delegated use of the MCP facet or embedder routes.
- Per-subject operator revocation (OQ9).
- A grant epoch across a restore.
- A host refusal of direct delegated writes to chosen objects (OQ8).
- Recording verb policy and props writes anywhere but telemetry. They are not history entries.
- Delegation depth beyond one. It is never allowed: PX-3.
- The consumer's own designs:
  - the Ask/Auto mapping, the tripwire, run records and the elevated-`llm` choice (its
    ADR-0054);
  - plugin sign-in and verbsmith's bearer-file refresh (its ADR-0055).

### Relation to other records

- Additive sibling of ADR-0092; it amends its rule 2 (D7).
- Amends draft §Caller Identity a second time, after ADR-0084. `invoker()` is unchanged.
- Extends ADR-0044, ADR-0039/[ADR-0045](0045-schedules-and-subscriptions.md) and ADR-0110 with D6.
- Adds two fields to ADR-0089's history entries.
- Amends ADR-0100 D4's closed `caller.kind` list.
- Interacts with ADR-0108, ADR-0030, ADR-0087, ADR-0093, ADR-0095 D6.5 and ADR-0050, as stated
  above.
- [ADR-0027](0027-caller-identity-capability.md)'s interface gains a method.

## Open questions for Chris

Everything below goes beyond the rulings. Each question has a recommendation, and the decisions
above assume it.

1. **The workspace list in v1 (D5, D6).** Enforcing it through every frame is most of PR 2's cost
   and risk. A list enforced only at the request's target is escaped by one deployment, so it is
   not offered. **Recommendation: include it.** It is the main bound on an injected agent in Auto
   mode. The alternative is to ship grants without it and add confinement later under its own
   token.
2. **What "read-only" forbids (D5).** It always forbids writes and actions. Should it also forbid
   outbound calls and model calls made by read-only views? **Recommendation: yes.** Ask mode then
   cannot spend or send anything before approval. The cost is that a view that fetches live
   outside data does not render for an Ask-mode agent.
3. **Surfaces refused outright under delegation (D7):** live event streams, the remote MCP facet,
   embedder routes and the admin routes. **Recommendation: refuse in v1.** The consumer's agents
   use none of them.
4. **`actor()` visible everywhere (D11)**, rather than only to verbs whose owner opted in.
   **Recommendation: everywhere.** A refusal check must not silently pass because a deploy flag
   was forgotten.
5. **The agent's limits follow its work into hooks its writes fire, and into schedules or
   subscriptions it registers (D6).** A schedule the agent set up stops when its grant ends.
   **Recommendation: yes.** Without this, a confined agent escapes its workspace with one hook.
6. **The provenance record (D10).** Should it be readable by anyone who can read the object, and
   kept for every write rather than only the agent's? That means "last edited by" becomes visible
   to readers of every object. **Recommendation: yes to both.** The alternative is owner-only,
   agent-writes-only.
7. **Secret values (D13).** Make "keys are typed by the user" a host rule: the agent may create
   the empty slot and wire it, but never write a value. **Recommendation: yes.**
8. **PX-1 and PX-2 (the agent editing its own run, spend or consent records, or its budget).**
   `actor()` lets the verbs refuse, but a direct write to a record the user may write is not a
   verb. **Recommendation: no new standard marker.** The consumer's ADR-0054 stores those records
   where the user cannot write them directly, so only the refusing verbs can.
9. **Operator revocation of all of one user's grants.** **Recommendation: defer**, with a
   DEFERRED row. Until then, the off switch is the operator's tool.

## Conformance cases

These are proposed for `conformance/src/main.rs`. Every case is gated by
`Level::Optional("<token>")` on its token and runs on both executor backends.

**Principals.**
- `RESTACT_TOKEN_ALICE`: the subject.
- `RESTACT_TOKEN_BOB`: a principal actor.
- A third principal (the suite's groups token): a stranger.

| Id | Asserts | Token |
|---|---|---|
| `AUTHZ/DELEG-GRANT-CRUD` | create `201`, list contains, get, `PATCH`, `DELETE` `204`, then get `404` | `delegated-tokens` |
| `AUTHZ/DELEG-GRANT-NOT-YOURS` | the stranger's get, `PATCH` and `DELETE` of alice's grant are `404` | same |
| `AUTHZ/DELEG-GRANT-ANON` / `-SELF-ACTOR` / `-EMPTY-PREFIXES` | `401` / `400` / `400` | same |
| `AUTHZ/DELEG-EXCHANGE` | bob's bearer as `actor_token` gets a token; a request with it acts as alice | same |
| `AUTHZ/DELEG-EXCHANGE-MISMATCH` | the stranger's bearer for bob's grant gets `401`; an `Authorization` header gets `400` | same |
| `AUTHZ/DELEG-TTL-CLAMP` | `expires_in` ≤ the advertised max, and ≤ the grant's remaining life | same |
| `AUTHZ/DELEG-NO-REDELEGATION` | a delegated token as `actor_token`, on the grants API, or on `POST /v1/tokens/sub`, gets `403` `delegation-bound` | same |
| `AUTHZ/DELEG-SUBTOKEN-NOT-A-PATH-IN` | a sub-token on the grants API or the exchange gets `403` | same, plus `path-scoped-tokens` |
| `AUTHZ/DELEG-REVOKE` / `-EXPIRE` | an unexpired token is `401` on its next request after `DELETE`, or after grant expiry | `delegated-tokens` |
| `AUTHZ/DELEG-CEILING` | an object only bob may read is `403` through alice's grant to bob (the actor adds nothing); alice's own object is `200` | same |
| `AUTHZ/DELEG-PREFIX` | outside the prefix gets `403` `delegation-bound`; `ws/10` is outside `ws/1` | same |
| `AUTHZ/DELEG-PREFIX-FRAMES` | an in-prefix verb's `get-at` outside the prefix, the same through a composition hop and through a `runs_as=owner` frame, and a wildcard deploy: each refused | same, plus `runs-as-owner` where needed |
| `AUTHZ/DELEG-PREFIX-HOOK` | an in-prefix `onChange` that writes outside the prefix, fired by a delegated write: the outside write does not happen | same, plus `lifecycle-hooks` |
| `AUTHZ/DELEG-READONLY` | `PUT` and an action `POST` get `403` `delegation-bound`; a function `GET` is `200`; after `PATCH read_only:false`, the same token's next `PUT` succeeds | `delegated-tokens` |
| `AUTHZ/DELEG-REGISTRATION` | a subscription registered under the grant fires while the grant is live, and is skipped after `DELETE` | same, plus `verb-subscriptions` |
| `AUTHZ/DELEG-REFUSED-SURFACES` | SSE subscribe gets `403` | same, plus `event-subscriptions` |
| `AUTHZ/DELEG-TRACES` | `$owner` of a delegated create is alice; the history entry has `deployedVia` = bob | same, plus `verb-history` |
| `AUTHZ/DELEG-CLIENT` | code plus verifier gives a secret once; a second redeem fails; a wrong verifier consumes the code; the secret exchanges | `delegated-client-actors` |
| `AUTHZ/DELEG-PROVENANCE` | `created` and `updated` carry subject, actor and grant for a delegated write, and subject only otherwise; a stranger gets the object's own refusal | `object-provenance` |
| `AUTHZ/DELEG-ACTOR` | `actor()` returns bob in a direct call, a composition hop and a switched frame; `none` under bob's own bearer and under alice's own | `identity-actor` |
| `AUTHZ/DELEG-SECRET-VALUE` | a delegated `value` write gets `403`; a delegated metadata create is allowed | `delegated-tokens`, plus `secrets-management` |

## Test plan (failing tests first)

- **Unit.**
  - Grant validation: actor equal to subject, empty prefixes, non-canonical prefixes, TTL
    clamping.
  - Segment-boundary containment, reusing `in_scope`, including the wildcard-literal rule.
  - The delegated token's claims, and recognition by `aud`.
  - That the snapshot is never wider than the creating credential.
  - That envelope claims are not matchable.
- **HTTP, on both backends.**
  - Every conformance row above, as a host test.
  - The worker wire round trip of the delegation record under `RESTACT_ISOLATION=process`.
  - The multi-node case on the PostgreSQL backend: a `DELETE` on one node refuses on the other
    within the advertised latency.
- **Attack each enforcement site.** For every row in the Sites table, a test must fail when that
  site's check is removed. Review confirms this by mutation, never by reading. This is the
  ADR-0092 lesson made into a rule.
- **Discovery.** The four tokens and `delegation` are advertised only when signing is possible
  and delegation is not switched off. Switched off, delegated tokens get `401` and the grants
  routes `404`.

## Provenance

Filed 2026-10-06 at the request of the downstream consumer (stackumi, `stackumi/stackumi`), as
Phase 3 of its channel-parity program. Its owner approved the slim delegation change in principle
on 2026-10-03 (ruling 1). On 2026-10-06 he ruled that:
- passing delegated permission on is host-refused (item 2);
- the in-app agent neither approves nor starts standing work (item 3);
- the read-only flag is included (item 9);
- `identity.actor()` is included (item 10).

The consumer's architect drafted this record against the draft's own text. The open questions
above are his to rule on before implementation. The consumer records this standard change in its
`docs/spec-changes.md` (proposed until approved), and the host change in its
`docs/host-changes.md` at the pin bump.
