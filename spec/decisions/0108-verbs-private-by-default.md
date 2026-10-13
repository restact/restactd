# ADR-0108 — Verbs are born private; the `readers:<path>` matcher; conditional requests on verb management

- Status: proposed (becomes accepted when the implementing PR merges)
- Date: 2026-10-03

## Context

- **A verb is born public.** `POST /v1/modules` builds a fresh verb's policy with
  `Policy::default_for(uploader)` (`host/src/management.rs:425-428`), which is `read: public`,
  `execute: public`, `write: owner` (`host/src/policy.rs:90-98`). The only narrowing is
  `exec=owner`, which sets `execute` to `owner` and leaves `read` public. Any other `exec` value,
  `exec=Owner` or `exec=private` included, is silently treated as public. `exec` is not in the
  draft's list of reference-profile parameters at all (§Verb declaration).
- **The registering consumer's ask.** The downstream consumer (stackumi, `stackumi/stackumi`) has
  agents that build verbs. A born-public verb is readable and runnable by every principal from the
  moment it lands, before anyone has chosen its audience. The consumer's owner ruled on 2026-10-03
  (ruling 7) that new verbs are private by default, and asked for the host change. The consumer
  already passes `exec=public` wherever it relies on public execution (its Phase 0).
- **An owner re-upload resets the policy.** ADR-0060 D2 kept the owner branch of a replacement
  "bit-for-bit": the policy is rebuilt as `default_for(owner)` plus `exec`. Only a non-owner
  replacement preserves the registration's policy (`management.rs:580-656`, the copy at
  `management.rs:655`). The three replacement paths therefore disagree: `PUT …/code` and
  `POST …/rollback` keep the policy, and an owner `POST /v1/modules` resets it.
- **The reset is an exposure window.** A client that re-uploads with new options (kind, limits,
  grants) must write the policy back afterwards. Between the two requests, the verb runs under the
  default. The consumer's bridge review (its Phase 2, PR A) measured this live on an owner-only
  `runs_as=owner` verb during options redeploys: non-owners executed it on **191 of 794** calls.
  Born-private alone would turn that into a lock-out window instead of an exposure window, which is
  still a window.
- **A private verb needs an audience, and the audience usually already exists.** The consumer
  shares a fresh verb with the people who can see its workspace. Without a matcher that names
  "whoever may read this object", every client copies the workspace's readers into each verb's
  policy and has to rewrite every copy on each share and unshare. A missed rewrite after an unshare
  leaves the removed principal able to run the verb. On 2026-10-03 the consumer's owner approved a
  `readers:<path>` verb-policy matcher as a standard change (ruling 9).
- **Verb management has one precondition.** Today only `PUT …/code` honours `If-Match`
  (`management.rs:999-1018`). `GET …/code` emits a strong `ETag` (the quoted sha256 of the source,
  or of the component for a wasm verb, `management.rs:935-942`), and `PUT …/code` and
  `POST …/rollback` return the new one (`management.rs:1040`, `1238`). `DELETE …/code`
  (`1091`), `PUT …/policy` (`1112`), `PUT …/props` (`1156`) and `POST …/rollback` (`1193`) ignore
  `If-Match`. `GET …/policy` and `GET …/props` carry no `ETag`. `POST /v1/modules` ignores
  `If-None-Match`.
- **A client cannot close the check-then-create race.** The bridge's "create a verb only if it
  does not exist" is `GET` then `POST`. A concurrent creator between the two becomes a replacement
  the client never meant to make. The same review (R2) found it, and the consumer's interim ruling
  is that the bridge refuses `if_match` on every management call the host ignores it on.
- **Ruling 8.** On 2026-10-03 the consumer's owner approved, as a standard change, conditional
  requests on verb management: per-facet validators for code, policy and props, `If-Match` on
  delete, rollback, policy and props writes, create-only `POST /v1/modules` via
  `If-None-Match: *`, all behind one optional, discovery-advertised feature token. Hosts that do
  not advertise it keep today's behaviour. It lands in the same restact change as born-private,
  because both edit the same handler.
- **Two gaps the consumer's design review found the same day.** Discovery advertises no token for
  the endpoint that creates a verb, so a create flow cannot tell whether to offer creation (ruling
  14). And the draft says `PUT …/policy` replaces the policy and an omitted action takes its default,
  while the reference host keeps omitted actions; under the draft's reading a narrowing partial
  update fails open (ruling 15).

## Decision

D1–D6 make verbs private by default. D7 adds an optional verb-policy matcher, `readers:<path>`, so
that a verb's audience can follow an object's. D8–D12 add conditional requests to verb management.
D13 (ruling 14) advertises the reference deployment profile itself, and D14 (ruling 15) fixes what
a partial `PUT …/policy` means.

### D1 — A verb created through the deployment profile is born owner-only

A verb created through `POST /v1/modules` is born with every stored action owner-only:
`read: [owner]`, `execute: [owner]`, `write: [owner]`. `manage` is owner-only as always
(ADR-0060 D3). The owner is the deployer, as today. Discovery is unchanged: the verb is listed, with
its kind, capabilities, call graph and description, to every caller (draft §Discovery). What changes
is who may invoke it and who may read its `code`, `policy`, `meta` and `props`. (`history` is
`write`-gated, and `write` was already owner-only, so it does not change.)

The reference host gains a second constructor beside `Policy::default_for` (the implementation
names it; `Policy::owner_only` is suggested) and uses it on the upload path only (D4).

### D2 — `exec` is strict, and sets `execute` only

`exec` accepts exactly `public` or `owner`. Any other value, the empty value included, is
`400 invalid-input`. It fails loud, like `runs_as` and `invoker`
(`management.rs:449-475`).

- `exec=public` sets `execute: [public]`. It is the explicit opt-in to today's public execution.
  `read` stays `[owner]`; widening `read` (or naming any other audience) is a `PUT …/policy`,
  which is `manage`.
- `exec=owner` sets `execute: [owner]`. On a fresh verb it changes nothing, and it stays valid so
  existing callers keep working.
- ADR-0060 D2's refusal is unchanged: a non-owner replacement that carries `exec` is
  `400 invalid-input`, whatever its value.

### D3 — An owner replacement through `POST /v1/modules` keeps the policy

When the deployer is the owner and the exact key already holds a registration, the replacement
keeps the registration's existing policy (`owner`, `read`, `execute`, `write`). `exec`, when given,
replaces `execute` and nothing else. Every other declaration is re-declared from the upload, as
today: kind, limits, `calls`, capability grants, `produces`, `lang`, `runs_as`, `invoker`,
`description`.

- **The spec already permits it.** The draft's Replacement paragraph (§Verb declaration) lets a
  `manage`-authorized deployer change the policy, but does not require a replacement to do so.
- **The three replacement paths now agree.** `PUT …/code`, `POST …/rollback` and an owner
  re-upload all keep the policy. A re-upload can no longer silently undo an audience the owner set.
- **It closes the exposure window.** An options redeploy is one request, with no window in which
  the verb runs under any default.
- **It amends ADR-0060 D2's owner branch.** ADR-0060 rebuilt the owner's policy as
  `default_for(owner)` plus `exec`. That paragraph is superseded. Its non-owner branch, which
  copies the policy verbatim and refuses `exec`, is unchanged.
- **A native default counts.** ADR-0060 D1 already treats a native default at the exact key as a
  registration. An owner upload that shadows one therefore keeps the native registration's policy,
  not the born policy. The route keeps its audience, whichever code serves it.
- **Cost.** An owner who relied on a re-upload to reset a policy must now use `PUT …/policy`.

### D4 — Scope: the upload path only

Only the fresh-verb branch of `POST /v1/modules` (`management.rs:425-428`) changes.
`Policy::default_for` keeps its public profile, and every other site that uses it is unchanged:

| Site | What it registers |
|---|---|
| `host/src/bootstrap.rs:67`, `:88` | the demo verbs `demo:run` / `demo:other` |
| `host/src/bootstrap.rs:199`, `:253`, `:314` | the JavaScript and Python example verbs, and the `docs:renderHTML` renderer |
| `host/src/lib.rs:733-735`, `:798-800`, `:813-815`, `:829-831` | `configure_host()`'s `RESTACT_DEMO_NATIVE` native verbs (`sys:objects`, `sys:query`, `notes/{id}:get`, `ctr/{id}:bump`) |
| `host/src/lib.rs:950` (rustdoc) and `plugins/restact-builder/skills/restact-embed-host/references/embedding-example.rs:36` | an embedder's native verb, registered through `HostBuilder::register_native_verb` with a policy the embedder passes |
| test fixtures (`host/src/registrations.rs:878`, `host/src/http_tests.rs`, `host/src/process_exec.rs`, `host/src/policy.rs` tests) | deploy options built directly, not through the upload path |

An embedder's native verbs keep whatever policy the embedder passes. Object `$policy` defaults
(`read: [public]`, `write: [owner]`, `delete: [owner]`) are a different record and are not touched.

### D5 — Feature token `verb-private-default`

The reference host advertises `verb-private-default` in `service.features`, unconditionally. Its
contract is D1–D3: a verb created through the deployment profile is born owner-only for `read`,
`execute` and `write`; `exec` is strict and sets `execute` only; and an owner replacement keeps
the policy.

- A client learns from it whether a fresh verb needs an audience write, and whether a re-upload
  with new options keeps the audience. On a server without it, a client assumes neither.
- Conformance gates its born-private checks on it.
- The name follows the verb plane's `verb-` prefix (`verb-history`, `verb-object-query`).

### D6 — The born policy is unobservable on anonymous hosts

On a host with no authentication configured, every caller is the one anonymous principal. That
principal owns every verb it deploys, and the `owner` matcher admits it for those verbs
(draft §Authorization policy, the anonymous principal, point 1). A born-private verb is therefore
invocable and readable by every caller, exactly as before: **the born policy (D1) is unobservable
on an anonymous-open host**, and the implementing change proves this with a test. D2 and D3 apply
there as everywhere and are observable: an `exec` value other than `public`/`owner` that used to be
accepted (and silently meant public) is now a `400`, and an owner re-upload now keeps a policy the
owner edited instead of resetting it.

### D7 — `readers:<path>`, an optional verb-policy matcher

Born-private (D1) leaves a client that wants "whoever can see this workspace may run this verb" to
copy that audience into the verb's policy, and to keep the copy in step every time the workspace is
shared or unshared. `readers:<path>` names the audience instead of copying it:

- **What it admits.** Any principal that may `read` the object at `<path>`. That is the
  object-level `read` decision a data-plane `GET /v1/<path>` by the same principal and the same
  credential would reach: the object's own `$policy`, or its governing anchor (ADR-0062), or the
  default, with a path-scoped sub-token's confinement applied (ADR-0092). This is the decision under the
  baseline object policy (`$policy`, governing anchor, default); an accessor verb's `execute`
  policy is not consulted. A principal is admitted only if that `GET` would return the object. A publicly readable object therefore admits the
  anonymous principal too.
- **Live.** It is evaluated per request against current state, never snapshotted at deploy or at
  policy write. Unsharing the object unshares the verb on the next request.
- **The path.** A concrete object path in the data-plane grammar, with no leading `/`, no wildcard
  segment, no `.` or `..` segment and no verb. Any other path is a `400` at policy write, and is
  never normalized (a server that rewrote `a/../b` to `b` would consult an object nobody wrote).
- **Fail closed.** An absent object, or one the principal may not read, is a non-match. If the
  host cannot complete the evaluation (for example, its store is unavailable), the matcher is a
  non-match and the host writes a `warn` log line naming only the subject's own path (no caller
  identity); other matchers in the list are still evaluated, so the denial is never a widening.
  This covers every store read the decision makes, including each record on the governing-anchor
  walk: an unreadable anchor never falls through to the default `read=[public]`.
- **Registration firing.** A registration (a schedule or subscription) fires with its registrant's
  subject-only attenuated authority (ADR-0110), so the matcher is evaluated for that principal: a
  read that only a role, group, scope or claim grants does not carry to the firing, and the
  registration is refused at creation and at each firing exactly as any other execute denial.
  This is ADR-0110's accepted limit, not a new one.
- **One principal, never widened.** At every site (direct invoke, each compose hop, a firing, a
  management gate) the check is for exactly the principal being checked, including any sub-token
  confinement. With no resolver in hand a `readers:` matcher matches nobody.
- **Verb policy only.** It is valid in a verb's `read`, `execute` and `write` lists. It is a
  `400 invalid-input` in object `$policy` and in per-property ACLs, the mirror of `prop:` being
  refused in verb policy (ADR-0042).
- **Never evaluated outside verb policy.** A `readers:` matcher found in object `$policy` or a
  per-property ACL, however it came to be stored, is a non-match and is never evaluated. This is
  normative, not a consequence of the write-time `400`: the reference host's `PUT …/props` validates
  no matcher today, so such tokens can already be stored, and they load as deny-all. If the shared
  parser simply learned `readers:`, they would become live on upgrade, both recursing and widening.
  So an object's `read` decision never consults a `readers:` matcher, and evaluating one is exactly
  one object-read check.
- **Feature token `readers-matchers`**, named after `prop-matchers`. The reference host advertises
  it unconditionally. A server without it rejects the token as an unknown matcher (`400`), as
  today.
- **Discovery is unchanged.** It stays unfiltered by policy (D1), so a `readers:`-gated verb is
  listed to every caller.

### D8 — Per-facet validators

Each mutable verb facet carries its own strong entity tag:

- **`code`** keeps its existing validator: the quoted sha256 of the verb's source (for a
  source-language verb) or of its component (for a wasm verb). It is what `GET …/code` returns by
  default, and what `PUT …/code` and `POST …/rollback` return.
- **`policy`**: `GET …/policy` returns an `ETag`, and a successful `PUT …/policy` returns the
  `ETag` of the new policy.
- **`props`**: `GET …/props` returns an `ETag`, and a successful `PUT …/props` returns the `ETag`
  of the new declarations.

A facet's tag MUST change whenever that facet's value changes, and MUST NOT change when only a
different facet changes. A policy edit therefore never conflicts with a code publish, and a code
publish never conflicts with a policy edit. A tag MAY repeat for an identical value, so a
content-derived tag is conforming. The reference host derives the policy and props tags as a quoted
sha256 over the exact JSON body the matching `GET` serves.

`meta` is read-only and is a projection of several facets, so this ADR gives it no validator.
Conditional `GET` (`If-None-Match` → `304`) on `policy` and `props` is permitted but not required.

### D9 — `If-Match` on every verb-management write

`If-Match` is honoured on:

| Request | Compared against |
|---|---|
| `DELETE …/code` | the `code` validator |
| `POST …/rollback` | the `code` validator of the current head, the version a rollback would supersede. It is independent of the body's expected echo, which names the target. |
| `PUT …/policy` | the `policy` validator |
| `PUT …/props` | the `props` validator |
| `PUT …/code` | unchanged: the representation being replaced (`management.rs:999-1018`) |

The comparison is strong (RFC 9110 §8.8.3.2): a listed tag matches only if it is byte-equal to the
current one, and a weak tag never matches. `*` matches whenever the verb exists. On a mismatch the
server responds `412` with `restact_code: precondition-failed` and changes nothing. Each comparison
is against the facet at the request's own path, which is the same effective definition a `GET` at
that path would serve.

### D10 — `If-None-Match: *` makes `POST /v1/modules` create-only

With `If-None-Match: *`, `POST /v1/modules` creates the verb or does nothing:

- **When it refuses.** If the request would otherwise be a **replacement**, the server responds
  `412 precondition-failed` and changes nothing. A request is a replacement when a definition
  already exists at the same exact path pattern and verb name (ADR-0060 D1), a native default
  included. A deployer who could not have replaced that verb gets the replacement's `401`/`403`
  first (D11).
- **How routes are matched.** The draft says only: compared as for replacement, and a server that
  accepts other spellings of a pattern MUST canonicalize them identically for both comparisons. The
  draft's own grammar has no empty segments and one wildcard spelling, `{id}`. The **reference
  host** is lenient: it drops empty path segments and treats any `{name}` segment as the wildcard
  (`host/src/registry.rs:500-502`, `:529-540`), so for it `a//b/{x}:v` and `a/b/{id}:v` name the
  same key, for create-only exactly as for replacement.
- **It is atomic.** Of two or more concurrent create-only requests for the same key, at most one
  succeeds, and the others receive `412`. The server decides existence and creates the verb in
  one step. That closes the `GET`-then-`POST` race between create-only callers. A *plain* `POST`
  racing a create-only one is the pre-existing ADR-0060 D1 window unless the server serializes every
  deploy to the key, which the reference host does (D11).
- **Nothing else is accepted.** Under the token, `If-None-Match: *` is the only precondition
  `POST /v1/modules` accepts. Any other `If-None-Match` value, or any `If-Match`, is
  `400 invalid-input`, never silently ignored. This is a deliberate fail-loud departure from the
  host's practice of ignoring unsupported preconditions (the data plane ignores `If-None-Match` on a
  `PUT`; the verb plane ignored `If-Match` beyond `PUT …/code`): a client expecting a conditional
  replacement must not silently replace. RFC 9110 §13.1.1 would have a server evaluate `If-Match`
  and answer `412` where there is no current representation; a `400` "not supported at this
  endpoint" is chosen instead, because it can later become a feature without breaking anyone. A
  conditional *replacement* goes through `PUT …/code` with `If-Match`.

### D11 — Evaluation order and atomicity

- **Order.** Authentication, the anonymous-mutation refusal, authorization (`write`, `manage`, the
  owner-only refusals of ADR-0060 D2 and ADR-0084) and the object-binding gate (ADR-0030) MUST all
  be decided before a precondition is evaluated. A caller with no authority for the write gets their
  `401`, `403` or `409` and learns nothing from a tag. Every other failure is ordered as RFC 9110
  §13.2.1 allows ("failures that can be detected before significant processing occurs take
  precedence"): a server MAY answer `412` before validating the request content. The literal RFC
  7232 §5 reading ("only when the same request without them would have succeeded") is not adopted:
  it would make today's `PUT …/code` non-conformant, since that handler answers a stale `If-Match`
  with `412` before its quota check and body validation (`host/src/management.rs:1001-1034`), and it
  would force a create-only deploy to compile a module before refusing it.
- **Atomicity.** Create-only is atomic (D10). `If-Match` is at least best-effort, as at the
  `conditional` consistency level (draft §Consistency). A server SHOULD evaluate it in the same
  serialized step as the write, so that at most one of two racing conditional writers to one facet
  succeeds. The reference host does, within one host process: one critical section keyed by the
  canonical (path pattern, verb name) of the request's own route (an instance path of a wildcard
  verb is its own key, because that is the key a write lands on), so it exists before any registration does, covers the check and the write for every
  facet, and covers **every** `POST /v1/modules` to the key: the replacement gate
  (`management.rs:580-581`), the create-only check and the deploy. Today there is no deploy lock
  (`lock_for`, `host/src/wasm_exec.rs:246`, is the data plane's per-object lock).
  The section is per process: on a multi-node PostgreSQL deployment, create-only and the section do
  not span nodes (registrations propagate eventually, ADR-0050), so the draft's atomic create-only
  requirement is not met across nodes. The token stays advertised; the gap is recorded in
  `DEFERRED.md`.

### D12 — Feature token `verb-conditional-requests`

The reference host advertises `verb-conditional-requests` in `service.features`, unconditionally.
Its contract is D8–D11.

- **Without the token, today's behaviour stands.** On the reference host before this change,
  `If-Match` is honoured on `PUT …/code` only, and is ignored everywhere else on the verb plane.
  `If-None-Match` on `POST /v1/modules` is ignored. A client MUST NOT rely on a verb-management
  precondition other than `If-Match` on `PUT …/code` unless the token is advertised. This is why
  the consumer's bridge refuses `if_match` on hosts that lack it.
- **Why this name.** It is the verb-plane counterpart of `conditional-requests`, which covers the
  data plane only. It takes the plane's `verb-` prefix (`verb-history`, `verb-private-default`).
- **Why a new token.** `conditional-requests` cannot be widened: a registered token's contract is
  permanent, and a feature whose contract changes incompatibly takes a new token (feature-token
  registry rules). Widening would be incompatible on the server side: every server that advertises
  `conditional-requests` today would become non-conforming.
  A server may also support one plane's preconditions without the other's.
- **One token, not several.** D8–D11 are one capability: a client needs the validators and the
  preconditions together to do a lost-update-free read-modify-write on verb management.
- **Its relation to `atomic-conditional`.** That token is about the data plane, and neither token
  implies the other.

### D13 — Feature token `verb-reference-deployment` (ruling 14)

The reference host advertises `verb-reference-deployment` in `service.features`, unconditionally.
A server that advertises it accepts verb creation and replacement through the reference deployment
profile: `POST /v1/modules` with the query parameters of draft §Verb declaration and the code as
the body.

- **Why.** Discovery advertised every verb-management capability except the one that creates a
  verb. `code-management` covers `PUT …/code` and the verb-property plane, and the draft lets a
  server offer a manifest form instead of the reference profile. A client building a create flow
  (the consumer's Verbs panel and its agents' tools) could not tell whether `POST /v1/modules` was
  there.
- **It states existence, not permission.** The token authorizes nobody. Authentication,
  authorization and the object-binding gate apply as before.
- **Absence is not proof.** Servers predating the token offer the profile unadvertised. A client
  that does not see the token MAY still attempt the create, and MUST surface an unsupported refusal
  (`404`/`405`/`501`) to its user plainly, never as a transient failure to retry.
- **Why this name.** It follows the verb plane's `verb-` prefix, like `verb-private-default` and
  `verb-conditional-requests`. "Reference deployment" is the draft's own term for this profile
  ("the reference deployment profile (`POST /v1/modules`)"), and it says that the token is about
  that one profile, not any deployment interface a server may offer. `verb-create` was considered
  and not chosen: the same endpoint also replaces, and a manifest form also creates.
- **Independent of the other three tokens.** A server can offer the profile without born-private,
  `readers:` or conditional management, and the reverse.

### D14 — A partial `PUT …/policy` keeps omitted actions (ruling 15)

On `PUT …:verb/policy`, an action the body omits **keeps its current value**, and an omitted
`owner` keeps the current owner. "An omitted action takes its default" applies only to a
**complete** policy document: the policy a verb is created with, or a canonical policy rendered
back to the simple profile.

- **The standard follows the host.** The reference host has always merged
  (`parse_policy_body`, `host/src/management.rs:1460-1470`; `parse_action` keeps the current list
  for an absent key, `:1411-1413`). The draft's simple profile said an omitted field takes its
  default, and its verb-properties listing said `PUT` "replaces" the policy.
- **Replace semantics fail open.** A narrowing partial update such as `{"execute": "owner"}` would
  re-open `read` to `public` on every server without `verb-private-default`. Every in-repo client
  sends partial bodies, and so do the docs' own examples.
- **Spec change.** The simple profile distinguishes complete documents from partial verb-policy
  updates, and the verb-properties listing reads "set the authorization policy (omitted actions keep
  their value)". No token: this is how the reference host already behaves, and the change removes a
  divergence rather than adding a capability.

## Spec changes (normative)

- **Draft §Verb declaration (deployment profile).** `exec` joins the reference profile's parameter
  list. A new **born policy** paragraph fixes the born policy at the simple profile's default
  (`read: public`, `execute: public`, `write: owner`) on a server that does not advertise
  `verb-private-default`, says that a server advertising it gives a verb created through its
  deployment profile an owner-only `read`/`execute`/`write` policy, and that `exec` sets only
  `execute`. The token is the only way to tell the two apart. The **Replacement** paragraph gains the D3 rule for
  owner replacements under that token, and points create-only deployment at the new section.
- **Draft, new §Conditional verb management** (OPTIONAL, feature `verb-conditional-requests`),
  after §Deployment history and rollback: D8–D11.
- **Draft §Authorization policy.** The matcher table gains `readers:<path>`, and a new
  **Object-reader matchers** paragraph beside the per-instance (`prop:`) one states D7.
- **Draft §The simple (MOO-style) profile.** In a complete policy document, an omitted verb action
  takes the born verb policy: the fixed legacy default without `verb-private-default`, `owner` with
  it. A partial `PUT …:verb/policy` keeps omitted actions (D14). Object defaults are unchanged. The
  section gains the anchor `{#simple-profile}`.
- **Draft §Verb properties.** The `PUT /obj:verb/policy` line reads "set the authorization policy
  (omitted actions keep their value)" (D14).
- **Draft §Verb declaration**, a new **Discovering the reference profile** paragraph: D13.
- **Registry** `spec/registries/feature-tokens.md`: `verb-private-default`, `readers-matchers`,
  `verb-conditional-requests` and `verb-reference-deployment`, mirrored in the `featureToken` enum of
  `openapi/x-restact-extension.schema.json`.
- No WIT change (the world stays frozen), no new `restact_code` (`precondition-failed` and
  `invalid-input` exist), and no new verb property name.

## Alternatives rejected

- **D3: keep the owner reset, now to private.** It is the smaller diff, and it keeps ADR-0060 D2's
  owner branch as written. But every options redeploy would then silently re-privatize the verb,
  and every client would have to restore the policy in a second request. That reopens the window
  the consumer measured, now as a lock-out rather than an exposure. A failed or timed-out restore
  also leaves a verb private that the owner had shared. The consumer's bridge restores the policy
  anyway, which is a workaround and not a reason to keep the reset.
- **D3: `exec` resets the whole policy when given.** An owner sending `exec=owner` to narrow
  execution would lose every `read`/`write` grant without asking. Setting only `execute` matches
  what the parameter names.
- **D1: born private only on authenticated hosts.** Unnecessary: D6 shows the anonymous-open case
  is unchanged anyway. A condition on the auth configuration would also give one upload two
  policies depending on the host's environment.
- **D1: `read` stays public, only `execute` closes.** A readable verb exposes its source and its
  `meta` (owner, grants, call graph) to every principal before anyone chose an audience. That is
  half the consumer's complaint.
- **D2: keep tolerating unknown `exec` values.** `exec=private` meaning *public* is the silent
  failure this protocol refuses everywhere else (`runs_as`, `invoker`, `produces`).
- **D5: no token, born-private as a silent default change.** A client could not tell whether a
  fresh verb needs an audience write, and conformance could not tell which behaviour to check.
- **D7: a snapshot of the audience** (copy the object's readers into the verb's policy at write
  time). It is what a client has to do without the matcher, and it goes stale on the next share or
  unshare, silently and in the permissive direction for an unshare.
- **D7: valid everywhere, including object `$policy` and ACLs.** One object's read could then
  depend on another's, which depends on a third: recursion, cycles, and an unbounded number of store
  reads per decision. Verb policy alone is what the consumer needs.
- **D7: an absent object admits everyone, or the owner only.** Admitting everyone fails open. The
  owner is admitted by `owner` already, so a policy that wants the owner says `["owner",
  "readers:<path>"]`.
- **D10: `409 Conflict` for an existing route** (no header). It breaks every idempotent deploy that
  re-POSTs, which is what ADR-0060's alternatives already rejected. A create-only request has to be
  something the client asks for.
- **D12: widen `conditional-requests` to the verb plane.** Rejected in D12: it redefines a
  permanent token.
- **D13: no token; clients just try `POST /v1/modules`.** It is what a client must still do on an
  older server, but a create flow then cannot decide whether to offer creation at all until a user
  has already tried and failed.
- **D14: the standard keeps "omitted takes the default" and the host changes.** It fails open on
  every narrowing partial update (D14), and breaks every existing client. The data-plane precedent
  (a server MAY do either and MUST document which) was the fallback; one rule is better for a
  client.
- **D9: one shared validator across all facets.** A policy edit would then fail every concurrent
  code publish, and the reverse. The consumer's owner ruled for per-facet validators so they never
  conflict.

## Consequences

- **Seeds and tools must choose.** Anything that relied on the public default now passes
  `exec=public`, or deliberately accepts private. The consumer did this in its Phase 0. Restact's
  own suites, examples and plugin helper scripts are updated in the same change, and each site
  says which it chose.
- **Some patterns now need `exec=public` or a policy write:**
  - an accessor verb (`:get`/`:update`/…) a non-owner reaches through the data plane;
  - a verb another principal's verb composes (composition runs as the caller);
  - a verb another principal schedules or subscribes to;
  - a verb a non-owner reads `meta` or `code` of before calling it.
  Lifecycle hooks run under the registrant's authority and are unaffected when the registrant is
  the owner.
- **Discovery still discloses existence.** A private verb's route, kind, capabilities, call graph
  and description stay visible to every caller, as `description` already is (ADR-0102). Born-private
  closes invocation and reading, not listing. Filtering discovery by policy is not decided here.
- **The simple profile's omitted-field defaults become a projection of the born policy.** This is
  stated in the draft for verbs only.
- **Verb management becomes safe to automate.** A client can create a verb without overwriting a
  concurrent creator's, and can edit a policy, props, delete or roll back without losing a
  concurrent change. On a host without the token, nothing changes, and a client that needs these
  guarantees refuses rather than pretends.
- **D7: every verb-policy enforcement site needs a store-backed resolver.** Today a verb policy is decided
  from the policy and the principal alone (`Policy::allows`, `host/src/policy.rs:115-120`, through
  `Subject::matches_ctx`, `:235`). A `readers:` matcher needs one object-read check, so each site
  below must be handed a store-backed resolver. The primitive is
  `object_directly_readable` (`host/src/wasm_exec/data.rs:2068`: the object exists and
  `object_read_allowed` admits the principal), which must additionally apply the principal's
  path-scoped sub-token confinement (`Principal.sub_scope`, `host/src/auth.rs:47`), since a
  data-plane `GET` would. The sites, as of this ADR:

  | Site | Decision |
  |---|---|
  | `host/src/wasm_exec.rs:2398` (`invoke_core`) | `execute`, at every hop. Every invocation reaches it: `run_tree` (`:3014`) for a root call, which covers HTTP, accessor dispatch, lifecycle hooks, schedule and subscription fires, and the MCP facet's `invoke_verb`, and `compose_invoke_inner` (`:1298`) for a composition hop. |
  | `host/src/wasm_exec.rs:2911` (`invoke`) | the root `execute` pre-check for the `restact.policy` span; it must reach the same answer as `:2398` |
  | `host/src/process_exec.rs:850-856` (`invoke`) | the same pre-check under `RESTACT_ISOLATION=process`. The real check then runs at `wasm_exec.rs:2398` inside the worker. The worker already opens the same durable store (`host/src/process_exec.rs:3-9`) and its executor already has `object_directly_readable`, so the cost is wiring the resolver into the worker's `invoke_core`, not new store access. Its view of the object's policy is current as of the worker's spawn, which is per invocation. |
  | `host/src/registrations.rs:183-185` (`validate_target`) | the registrant's `execute` on a schedule or subscription target, at registration |
  | `host/src/management.rs:581` | a replacement's `write` gate (ADR-0060 D1), inside the deploy `spawn_blocking` |
  | `host/src/management.rs:1337-1338` (`deny`) | every verb-property read and write: `code`, `policy`, `meta`, `props`, `history`, `rollback` (`manage` stays owner-only and never consults a matcher) |
  | `host/src/wasm_exec/data.rs:435` (`object_delete`) | the fail-closed `write` pre-check on every verb bound to an object being deleted |

  Parsing and refusal sites:

  | Site | Change |
  |---|---|
  | `host/src/policy.rs:162-206` (`Subject::parse` / `try_parse`), `:208` (`as_token`) | the new matcher (or a separate verb-policy-only parser, below), with path validation; it renders back as written |
  | `host/src/management.rs:1441-1453` (`parse_action`) | accept `readers:` in verb policy, where `prop:` is refused |
  | `host/src/data_plane.rs:359`, through `host/src/store.rs:432` (`all_tokens_valid`) | refuse it in object `$policy` with `400` |
  | `host/src/policy.rs:295-315` (`parse_admin_matchers`, used at `host/src/lib.rs:1293`, `:1305`) | its unsupported set is `Never \| Owner \| Prop(_)` (`:301`); `readers:` must join it, or `RESTACT_ADMIN_RESET=readers:x` would turn the feature on with a context-free matcher instead of staying off with the warning |
  | `host/src/management.rs:1474-1496` (`parse_props_body`) | refuse it in property ACLs with `400`; this path validates no matcher today |
  | `host/src/store.rs:347-351` (property ACLs), `:423-425` (object `$policy`) | lenient loads, through the shared `parse_subjects` (`host/src/policy.rs:279`): a `readers:` token that reaches one of these records out of band must load as the deny-all matcher, never as an evaluable one, so recursion stays impossible |
  | `host/src/wasm_exec/lifecycle.rs:385-390` (`index_record`) | the lenient load of a persisted verb policy: here `readers:` must load as the evaluable matcher, so a durable host keeps the audience across a restart |

  Suggested shape (makes deny-all the default rather than a remembered branch): leave
  `Subject::parse` and `parse_subjects` ignorant of `readers:`, so it stays `Never` everywhere, and
  add a verb-policy-only parser used by exactly `parse_action` and `index_record`. Then
  `all_tokens_valid`, the ACL and `$policy` loads and `parse_admin_matchers` need no change, and only
  `parse_props_body` needs an explicit refusal.

- **Implementation cost.** The reference host needs a per-key critical section over every deploy
  (D11), two new validators, `ETag` on four more responses, one more advertised token (D13), and
  conformance checks on both executor backends gated on each token, plus the D7 resolver plumbing
  above. D14 needs no host change. `scripts/spike-smoke.sh` gains one
  born-private, one `exec=public`, one `readers:` and one create-only assertion.
- **Not decided here.**
  - `If-Match` on `POST /v1/modules` as a conditional replacement (refused under D10; use
    `PUT …/code`).
  - A validator for `meta`.
- **Relation to other records.**
  - Amends ADR-0060 D2: its owner branch's "policy is rebuilt as `default_for(owner)` + `exec`" is
    superseded by D3. D1, D3 and the non-owner branch of D2 stand.
  - ADR-0089: rollback gains `If-Match` against the current head (D9). Its expected-echo rule is
    unchanged.
  - ADR-0007 / ADR-0032: the matcher vocabulary gains one optional, verb-policy-only member (D7).
  - ADR-0042: `readers:` is `prop:`'s mirror image, valid where `prop:` is refused and refused
    where `prop:` is valid.

## Test plan (failing tests first)

- Unit: the new constructor yields owner-only for every action, and `default_for` is unchanged.
- HTTP, on both backends where the house pattern allows:
  - a fresh upload without `exec` reads back owner-only; another principal's invoke, `meta` and
    `code` are `403`; discovery still lists it;
  - `exec=public` gives public execute with owner read, and `exec=bogus` and `exec=` are `400`;
  - an owner widens through `PUT …/policy`, re-uploads without `exec`, and the widening survives;
    a re-upload with `exec=owner` narrows `execute` only; a non-owner never executes or reads
    `meta` at any point of an owner's replacement of an owner-only verb;
  - ADR-0060 D2 regressions: a non-owner replacement with `exec` is `400`, and without it the
    policy is kept verbatim;
  - an anonymous-open host: upload then invoke both succeed (D6);
  - each D4 site kind is still born with `default_for`;
  - D7: a verb whose `execute` is `["readers:ws/1"]` admits a principal who can read `ws/1` and
    refuses one who cannot; sharing then unsharing `ws/1` flips the next invoke with no policy
    write; an absent `ws/1` refuses; a governing anchor's grant admits; a sub-token confined
    elsewhere is refused; `readers:` in `$policy` and in a property ACL is `400`; a composition
    hop and a schedule fire evaluate it for their own principal; and the same results hold under
    process isolation;
  - D8–D10: the validators are returned and change only with their facet; each `If-Match` row
    returns `412` on a stale tag and succeeds on a fresh one; create-only returns `412` on an
    existing key (canonicalized), `201` on a fresh one, and exactly one `201` among concurrent
    creators; other preconditions on `POST /v1/modules` are `400`;
  - D11: an unauthorized caller with a stale tag gets `403`, not `412`.
- D13: discovery advertises `verb-reference-deployment`, and `POST /v1/modules` works on that host.
- D14: a `PUT …/policy` of `{"execute":"owner"}` keeps `read` and `write` (and `owner`) as they
  were, on hosts with and without `verb-private-default`.
- Discovery advertises all four tokens. Conformance gates each check on its token.

## Provenance

Filed 2026-10-03 at the request of the downstream consumer (stackumi, `stackumi/stackumi`), as
the first task of its channel-parity program's restact change ("PR B"). The consumer's owner ruled
on 2026-10-03 that new verbs are private by default (ruling 7). On the same date he approved, as a
standard change, conditional requests on verb-management routes (ruling 8). D3's direction (keep
the policy, `exec` overrides `execute` only) is the consumer's ruling for this ADR, made on the
measured exposure window. He approved the `readers:<path>` matcher (D7), also as a standard
change, on the same date (ruling 9), and, later that day, the `verb-reference-deployment` token
(D13, ruling 14) and the partial-`PUT …/policy` semantics (D14, ruling 15), both as standard
changes. The consumer records the standard changes in its `docs/spec-changes.md` and the host change
in its `docs/host-changes.md`.

## Amendment (restact#279): aliased spellings are refused at the edge

D10 matched existence on the canonical key because the registry drops empty segments, so `cs//{x}:go`
and `cs/{id}:go` named one key. Those aliased spellings are now refused (`400 invalid-input`, ruling
110) on `POST /v1/modules` and every `:verb/<prop>` route for every caller: one canonical spelling per
key. D10 and the D11 lock-key canonicalisation stand for the spellings that can still arrive (a
differently named wildcard); see ADR-0031's restact#279 amendment for why.

