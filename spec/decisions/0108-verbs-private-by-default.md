---
status: accepted
amends: [17, 32, 60, 89]
summary: >-
  A verb created through `POST /v1/modules` is born owner-only, `exec` is strict and sets `execute` only, and an owner re-upload keeps the policy. `readers:<path>` is an optional verb-policy matcher. Verb management gains per-facet ETags, `If-Match` on writes and create-only `If-None-Match: *`; a partial `PUT …/policy` keeps omitted actions. Four feature tokens.
---
# ADR-0108 — Verbs are born private; the `readers:<path>` matcher; conditional requests on verb management

Amended by [ADR-0215](0215-saving-code-over-an-inherited-verb.md): a definition created by saving code over an inherited verb keeps that verb's `read` and `execute` rules, so it is not born owner-only (D1), and a policy write at an instance path with no stored record creates nothing (D11).

Amended by [ADR-0220](0220-property-rules-of-two-owners-add-up.md): the `props` lock is one per number of path segments (D11).

D11's section spans PostgreSQL nodes; the decision is recorded in [ADR-0155](0155-verb-management-writes-serialized-across-postgres-nodes.md).

## Context

- **Before this ADR a verb was born public.** `POST /v1/modules` builds a fresh verb's policy with `Policy::default_for(uploader)`, which is `read: public`, `execute: public`, `write: owner`. The only narrowing is `exec=owner`, which sets `execute` to `owner` and leaves `read` public. Any other `exec` value, `exec=Owner` or `exec=private` included, was silently treated as public. `exec` is not in the draft's list of reference-profile parameters at all (§Verb declaration). A born-public verb is readable and runnable by every principal before anyone has chosen its audience.
- **Before this ADR an owner re-upload reset the policy.** ADR-0060 D2 kept the owner branch of a replacement "bit-for-bit": the policy is rebuilt as `default_for(owner)` plus `exec`. Only a non-owner replacement preserves the registration's policy. The three replacement paths therefore disagree: `PUT …/code` and `POST …/rollback` keep the policy, and an owner `POST /v1/modules` resets it.
- **The reset was an exposure window.** A client that re-uploads with new options (kind, limits, grants) must write the policy back afterwards, and between the two requests the verb runs under the default. The window is observable in practice: non-owners executed an owner-only `runs_as=owner` verb during options redeploys. Born-private alone would turn that into a lock-out window instead of an exposure window, which is still a window.
- **A private verb needs an audience, and the audience usually already exists.** Clients share a fresh verb with the people who can see its workspace. Without a matcher that names "whoever may read this object", every client copies the workspace's readers into each verb's policy and has to rewrite every copy on each share and unshare. A missed rewrite after an unshare leaves the removed principal able to run the verb.
- **Verb management has one precondition.** Only `PUT …/code` honoured `If-Match`. `GET …/code` emits a strong `ETag` (the quoted sha256 of the source, or of the component for a wasm verb), and `PUT …/code` and `POST …/rollback` return the new one. `DELETE …/code`, `PUT …/policy`, `PUT …/props` and `POST …/rollback` ignored `If-Match`. `GET …/policy` and `GET …/props` carried no `ETag`. `POST /v1/modules` ignored `If-None-Match`.
- **A client cannot close the check-then-create race.** "Create a verb only if it does not exist" is `GET` then `POST`; a concurrent creator between the two becomes a replacement the client never meant to make. A client needs validators and preconditions behind one optional, discovery-advertised feature token.
- **Two further gaps.** Discovery advertises no token for the endpoint that creates a verb, so a create flow cannot tell whether to offer creation. And the draft says `PUT …/policy` replaces the policy and an omitted action takes its default, while the reference host keeps omitted actions; under the draft's reading a narrowing partial update fails open.

## Decision

D1–D6 make verbs private by default. D7 adds an optional verb-policy matcher, `readers:<path>`, so
that a verb's audience can follow an object's. D8–D12 add conditional requests to verb management.
D13 advertises the reference deployment profile itself, and D14 fixes what
a partial `PUT …/policy` means.

### D1 — A verb created through the deployment profile is born owner-only

A verb created through `POST /v1/modules` is born with every stored action owner-only:
`read: [owner]`, `execute: [owner]`, `write: [owner]`. `manage` is owner-only as always
(ADR-0060 D3). The owner is the deployer, as today. Discovery is unchanged: the verb is listed, with
its kind, capabilities, call graph and description, to every caller (draft §Discovery). What changes
is who may invoke it and who may read its `code`, `policy`, `meta` and `props`. (`history` is
`write`-gated, and `write` was already owner-only, so it does not change.)

The reference host gains a second constructor beside `Policy::default_for` (`Policy::owner_only`) and uses it on the upload path only (D4).

### D2 — `exec` is strict, and sets `execute` only

`exec` accepts exactly `public` or `owner`. Any other value, the empty value included, is
`400 invalid-input`. It fails loud, like `runs_as` and `invoker`.

- `exec=public` sets `execute: [public]`. It is the explicit opt-in to today's public execution.
  `read` stays `[owner]`; widening `read` (or naming any other audience) is a `PUT …/policy`,
  which is `manage`.
- `exec=owner` sets `execute: [owner]`. On a fresh verb it changes nothing, and it stays valid so
  existing callers keep working.
- ADR-0060 D2's refusal is unchanged: a non-owner replacement that carries `exec` is
  `400 invalid-input`, whatever its value.

### D3 — An owner replacement through `POST /v1/modules` keeps the policy

When the deployer is the owner and the exact key already holds a registration, the replacement
keeps the registration's existing policy (`read`, `execute`, `write`, and the owner; the `owner` member can no longer reassign — ADR-0111). `exec`, when given,
replaces `execute` and nothing else. Every other declaration is re-declared from the upload, as
today: kind, limits, `calls`, capability grants, `produces`, `lang`, `runs_as`, `invoker`,
`description`.

- **The spec already permits it.** The draft's Replacement paragraph (§Verb declaration) lets a
  `manage`-authorized deployer change the policy, but does not require a replacement to do so.
- **The three replacement paths now agree.** `PUT …/code`, `POST …/rollback` and an owner
  re-upload all keep the policy. A re-upload can no longer silently undo an audience the owner set.
- **It closes the exposure window.** An options redeploy is one request, with no window in which
  the verb runs under any default.
- **It changes ADR-0060 D2's owner branch.** ADR-0060 rebuilt the owner's policy as
  `default_for(owner)` plus `exec`; that is replaced by this rule. Its non-owner branch, which
  copies the policy verbatim and refuses `exec`, is unchanged.
- **A native default counts.** ADR-0060 D1 already treated a native default at the exact key as a
  registration. An owner upload that shadows one therefore keeps the native registration's policy,
  not the born policy. The route keeps its audience, whichever code serves it. Since 2026-12-08
  (ADR-0052 sub-decision 2, amended) no upload is admitted at a native's exact key, so this rule now
  concerns uploaded registrations only.
- **Cost.** An owner who relied on a re-upload to reset a policy must now use `PUT …/policy`.

### D4 — Scope: the upload path only

Only the fresh-verb branch of `POST /v1/modules` changes. `Policy::default_for` keeps its public profile, and every other site that uses it is unchanged:
- the bootstrap verbs (`demo:run`/`demo:other`, the JavaScript and Python examples, the `docs:renderHTML` renderer);
- `configure_host()`'s `RESTACT_DEMO_NATIVE` native verbs;
- an embedder's native verbs, registered through `HostBuilder::register_native_verb` with a policy the embedder passes;
- test fixtures that build deploy options directly, not through the upload path.

An embedder's native verbs keep whatever policy the embedder passes. Object `$policy` defaults (`read: [public]`, `write: [owner]`, `delete: [owner]`) are a different record and are not touched.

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
on an anonymous-open host** (a test pins this). D2 and D3 apply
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
- **Fail closed.** *Amended 2026-12-23:* an absent object, or one the principal may not read, is a
  non-match. So is a stored `$policy` that is present but malformed: the damage is lasting and a
  retry does not help. If a store read the decision needs fails, the matcher could not tell. It never
  admits, and the host writes a `warn` log line naming only the subject's own path (no caller
  identity). The other matchers in the list are still evaluated, and one that admits still admits.
  When none admits and one could not tell, the answer is `503` with `Retry-After` in place of `401`
  or `403`; listings keep hiding the verb. This covers every store read the decision makes,
  including each record on the governing-anchor walk: an unreadable anchor never falls through to
  the default `read=[public]`.
  Each time it is evaluated, a `readers:` rule costs the store reads of one read check on the named
  object, and a refusal adds none. While an ancestor cannot be read, a named object that takes its
  policy from above gives `503` and an absent one is a non-match, the limit ADR-0062 records for `GET`.
- **Cost.** *Amended 2026-12-08:* a request's invocation gates (the root pre-check and the execute check at
  each hop) and a webhook delivery's execute check ask for each distinct `readers:` path once per
  principal, however many entries or policies name it. A walk that could not tell is remembered as that, so a
  faulty store writes one `warn` per (principal, path) per request in each process that evaluates it (the
  worker is a second process): under `RESTACT_ISOLATION=process` the parent and the worker each ask once,
  and the parent's answers do not travel to the worker. The answers
  live only for the request and are never used for another principal (a `runs_as=owner` hop is another
  principal). A grant that changes after the request's first evaluation, by a write in the call tree or a
  concurrent request, applies from the next request, as "Live" above reads per request. Schedule and
  subscription firings, lifecycle hooks fired by a data-plane write and the management write gates run with no request and ask on every
  evaluation. The 64-entry cap per action is unchanged, and the walk is not charged to a quota.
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
  normative, not a consequence of the write-time `400`: data stored by an older or foreign writer can
  carry such a token, and it loads as deny-all. If the shared parser simply learned `readers:`, such
  tokens would become live on upgrade, both recursing and widening.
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
| `PUT …/code` | unchanged: the representation being replaced |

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
  host** refuses non-canonical spellings at the edge: an empty path segment (`a//b/{x}:v`) is
  `400 invalid-input` on `POST /v1/modules` and every `:verb/<prop>` route, for every caller, so
  there is one canonical spelling per key. Only a differently named wildcard still arrives
  (`a/b/{x}:v` and `a/b/{id}:v`): the host treats any `{name}` segment as the one wildcard, and
  canonicalizes it identically for create-only and for replacement.
  *Amended 2026-11-17 (restactd#1482):* the `/a/:x` spelling of `a:x` also arrives: it is rewritten to `a:x` first, ahead
  of both comparisons, so it is not a second key. A trailing `/` or empty segment elsewhere (`a//:x`) stays refused.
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
  with `412` before its quota check and body validation, and it
  would force a create-only deploy to compile a module before refusing it.
- **Atomicity.** Create-only is atomic (D10). `If-Match` is at least best-effort, as at the
  `conditional` consistency level (draft §Consistency). A server SHOULD evaluate it in the same
  serialized step as the write, so that at most one of two racing conditional writers to one facet
  succeeds. The reference host does, within one host process: one critical section keyed by the
  canonical (path pattern, verb name) of the request's own route (an instance path of a wildcard
  verb is its own key, because that is the key a write lands on), so it exists before any registration does, covers the check and the write for every
  facet, and covers **every** `POST /v1/modules` to the key: the replacement gate, the
  create-only check and the deploy (`verb_section` in `management.rs`). *Amended 2026-11-04
  (restact#204, approved by Nathan):* on a coordinator that spans nodes (the PostgreSQL one) the
  section is cluster-wide. It takes a `verb:`-namespaced advisory lock on the same canonical key,
  in the same `with_locks` call as any anchor object lock, and re-reads the route from the store
  before the gate, the precondition and the write, so every node decides on committed state and a
  failed re-read, or a stored verb this node cannot load, refuses the write (`503`). Create-only is therefore atomic across nodes, as the
  draft requires. The in-process and filesystem backends are unchanged (one process, no extra lock
  or read). The token stays advertised.

  *Amended 2026-11-07 (restact#1177, #1167, #1168, #1169, follow-ups of #204; approved by Nathan,
  with the `props:` lock on every backend):*
  - **The held key is re-read without the reconcile mutex.** Inside the section, a PostgreSQL write
    re-reads its own `verb:` key with `refresh_held`: one indexed read, applied unconditionally (a
    present row is indexed with no floor, an absent one removes the entry), taking no reconcile
    mutex. A floored read would be unsafe: a reconcile that read before this write could insert the
    stale record after the floor was taken. The section holds `verb:<key>`, so no writer can change
    that row, and the value read is the newest any reconcile can read. The LISTEN reload and
    `reload_all` keep the mutex. No management write waits on a resync while it holds a cluster lock.
  - **The definition refresh runs before the section.** `refresh_definitions` (the wildcard
    definitions a write could resolve against) runs outside every cluster lock, under the mutex, so a
    wait behind a resync costs only that request's latency. A definition row is not held by the
    section, so reading it before or after the locks gives the same guarantee.
    Amended 2026-11-08 (Nathan): the store route scans run outside the registry reconcile mutex, so a
    write that waits cannot stall resyncs (#1197). The per-record re-reads and applies, and the local
    candidate list, run under it. A route a peer adds between the scan and the mutex is missed, like a
    definition created during the lock wait (#1196).
  - **An instance-path write resolves its definition from the store.** On PostgreSQL such a write
    first reads its exact key. If the key is absent it refreshes every stored definition that could
    resolve the path (`Store::deployment_routes`: an index-only range scan by first segment, `{id}`
    and `:`), so a definition a peer deployed or removed decides the authorization. If the exact key
    vanished while the write waited for the section, the answer is `503` and nothing is written. A
    stored definition this node cannot load fails the write only if it could be the one that resolves
    (at least as specific as the definition resolved after the refresh); then the `503` says an operator
    must repair it, without "retry", since a retry cannot clear it. A blob read error keeps "retry". The
    scan runs before the caller is authorized, so an authenticated caller can trigger it; its cost
    grows with the routes under the first segment.
  - **`PUT …:verb/props` takes a `props:<object pattern>` lock on every backend**, in the same
    `with_locks` call as the verb key, so the declaration check and the insert are one step. On
    PostgreSQL the declarations are checked against the stored sibling routes of that pattern
    (`409` on a clash; `503` "declarations could not be read" when the store errors) plus the native
    verbs of the registry; on the in-process and filesystem backends the registry check runs inside
    the lock. The PostgreSQL check reads uploaded siblings from the store but native siblings from the
    local registry, so it assumes every node registers the same native verbs. A peer's declaration or its removal is therefore seen, and two nodes declaring one name
    on one object at once yield one `204` and one `409`.
  - **Reown** takes the coupled anchor's lock; see ADR-0111 D3 and consequence 7.

*Amended by ADR-0215:* at an instance path with no stored record, only a code write creates one. A policy write there answers `404`.

### D12 — Feature token `verb-conditional-requests`

The reference host advertises `verb-conditional-requests` in `service.features`, unconditionally.
Its contract is D8–D11.

- **Without the token, today's behaviour stands.** On the reference host before this change,
  `If-Match` is honoured on `PUT …/code` only, and is ignored everywhere else on the verb plane.
  `If-None-Match` on `POST /v1/modules` is ignored. A client MUST NOT rely on a verb-management
  precondition other than `If-Match` on `PUT …/code` unless the token is advertised. 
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

### D13 — Feature token `verb-reference-deployment`

The reference host advertises `verb-reference-deployment` in `service.features`, unconditionally.
A server that advertises it accepts verb creation and replacement through the reference deployment
profile: `POST /v1/modules` with the query parameters of draft §Verb declaration and the code as
the body.

- **Why.** Discovery advertised every verb-management capability except the one that creates a
  verb. `code-management` covers `PUT …/code` and the verb-property plane, and the draft lets a
  server offer a manifest form instead of the reference profile. A client building a create flow
   could not tell whether `POST /v1/modules` was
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

### D14 — A partial `PUT …/policy` keeps omitted actions

On `PUT …:verb/policy`, an action the body omits **keeps its current value**, and an omitted
`owner` keeps the current owner (the `owner` member can no longer reassign — ADR-0111). "An omitted action takes its default" applies only to a
**complete** policy document: the policy a verb is created with, or a canonical policy rendered
back to the simple profile.

- **The standard follows the host.** The reference host has always merged
  (`parse_policy_body`; `parse_action` keeps the current list for an absent key). The draft's simple profile said an omitted field takes its
  default, and its verb-properties listing said `PUT` "replaces" the policy.
- **Replace semantics fail open.** A narrowing partial update such as `{"execute": "owner"}` would
  re-open `read` to `public` on every server without `verb-private-default`. Every in-repo client
  sends partial bodies, and so do the docs' own examples.
- **Spec change.** The simple profile distinguishes complete documents from partial verb-policy
  updates, and the verb-properties listing reads "set the authorization policy (omitted actions keep
  their value)". No token: this is how the reference host already behaves, and the change removes a
  divergence rather than adding a capability.

## Spec changes (carried by the draft)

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
  and every client would have to restore the policy in a second request. That reopens the window,
  now as a lock-out rather than an exposure. A failed or timed-out restore also leaves a verb
  private that the owner had shared.
- **D3: `exec` resets the whole policy when given.** An owner sending `exec=owner` to narrow
  execution would lose every `read`/`write` grant without asking. Setting only `execute` matches
  what the parameter names.
- **D1: born private only on authenticated hosts.** Unnecessary: D6 shows the anonymous-open case
  is unchanged anyway. A condition on the auth configuration would also give one upload two
  policies depending on the host's environment.
- **D1: `read` stays public, only `execute` closes.** A readable verb exposes its source and its
  `meta` (owner, grants, call graph) to every principal before anyone chose an audience. 
- **D2: keep tolerating unknown `exec` values.** `exec=private` meaning *public* is the silent
  failure this protocol refuses everywhere else (`runs_as`, `invoker`, `produces`).
- **D5: no token, born-private as a silent default change.** A client could not tell whether a
  fresh verb needs an audience write, and conformance could not tell which behaviour to check.
- **D7: a snapshot of the audience** (copy the object's readers into the verb's policy at write
  time). It is what a client has to do without the matcher, and it goes stale on the next share or
  unshare, silently and in the permissive direction for an unshare.
- **D7: valid everywhere, including object `$policy` and ACLs.** One object's read could then
  depend on another's, which depends on a third: recursion, cycles, and an unbounded number of store
  reads per decision. Verb policy alone is what is needed.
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
  code publish, and the reverse. Per-facet validators never conflict.

## Consequences

- **Seeds and tools must choose.** Anything that relied on the public default passes
  `exec=public`, or deliberately accepts private. Restact's own suites, examples and plugin helper
  scripts each say which they chose.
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
- **D7: every verb-policy enforcement site is handed a store-backed resolver.** A verb policy used to be decided from the policy and the principal alone; a `readers:` matcher needs one object-read check, through `ReadersResolver` (the primitive is `object_directly_readable`, plus the principal's path-scoped sub-token confinement, as a data-plane `GET` would apply). Two invariants:
  - every verb-policy enforcement site evaluates `readers:` for exactly one principal, through a store-backed resolver: direct invoke and each compose hop (`invoke_core`), the `restact.policy` root pre-check (also under `RESTACT_ISOLATION=process`, where the worker's own executor evaluates it), schedule and subscription targets, a replacement's `write` gate, every verb-property read and write (`manage` stays owner-only and never consults a matcher), and the fail-closed `manage` pre-check on object delete (owner-only; no matcher, see ADR-0030's 2026-11-11 amendment);
  - `readers:` in object `$policy` and in per-property ACLs loads as deny-all: the shared matcher parser stays ignorant of `readers:`, and a verb-policy-only parser (used by the verb-policy write path and the persisted-policy load, so a durable host keeps the audience across a restart) is the only one that produces the evaluable matcher. `parse_admin_matchers` treats it as unsupported, so `RESTACT_ADMIN_RESET=readers:x` stays off with its warning.
- **Cost.** The reference host needs a per-key critical section over every deploy (D11), two new validators, `ETag` on four more responses, four more advertised tokens, and conformance checks on both executor backends gated on each token.
- **Not decided here.**
  - `If-Match` on `POST /v1/modules` as a conditional replacement (refused under D10; use
    `PUT …/code`).
  - A validator for `meta`.
- **Relation to other records.**
  - Amends ADR-0060 D2 (frontmatter): its owner branch's "policy is rebuilt as `default_for(owner)` + `exec`" is replaced by D3. D1 and the non-owner branch of D2 stand.
  - ADR-0089: rollback gains `If-Match` against the current head (D9). Its expected-echo rule is
    unchanged.
  - ADR-0007 / ADR-0032: the matcher vocabulary gains one optional, verb-policy-only member (D7).
  - ADR-0042: `readers:` is `prop:`'s mirror image, valid where `prop:` is refused and refused
    where `prop:` is valid.

## Tests

Pinned by the born-private, `exec`, owner-replacement, `readers:`, validator, `If-Match`, create-only, `verb-reference-deployment` and partial-policy cases in `host/src/tests/http_tests.rs`, the born-private and conditional cells in `conformance/` (gated on each token, run on both backends), and `scripts/spike-smoke.sh`.
