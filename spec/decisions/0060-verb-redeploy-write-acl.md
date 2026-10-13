# ADR-0060 — Verb replacement honors the verb's `write` ACL; policy and deletion are `manage`

- Status: accepted
- Date: 2026-07-15
- Amended: 2026-08-04 — status flipped from `proposed` after verifying D1/D2/D3 are implemented;
  the fresh-key residual is dispositioned by [ADR-0079](0079-fresh-key-deploy-authorization.md).
  See the amendment at the end of this file.
- Amended: 2026-10-08 — [ADR-0111](0111-ownership-is-fixed-admin-reown.md): the policy body's
  `owner` member can no longer reassign the owner (equal to the current owner is a no-op, anything
  else `403`, a non-string `400`). D1's context below describes the pre-0111 host; D3 (policy and
  deletion are `manage`) is unchanged.

## Context

On an auth-configured host, `POST /v1/modules` performs **no authorization check against an
existing registration**. Reproduced end-to-end by a downstream consumer (tabularasa multi-user
work, 2026-07-15): user bob successfully redeployed user alice's verb (`notes:homeView`, policy
`read/execute/write: owner`), replacing its code — a full verb hijack. The redeploy path
(`management.rs::upload_module` → `WasmtimeExecutor::deploy`/`deploy_source`) unconditionally
overwrites the registration: `registry.insert` retains-and-replaces the entry at the same
`(path, verb)` key and `put_deployment` overwrites the stored record — **including the policy**,
which is rebuilt fresh as `Policy::default_for(<new uploader>)`. So the "policy reopening" in the
reproduction was not a separate `PUT :verb/policy` bypass (that path *is* write-gated): the
redeploy itself made bob the owner with his own default policy, after which every management
write was his by right.

This is inconsistent with the rest of the management plane, which already treats a verb's facets
as ACL-protected data (Milestone F-1, ADR-0006/0007/0017): `PUT :verb/code`, `DELETE :verb/code`,
`PUT :verb/policy`, and `PUT :verb/props` are all gated on the verb's policy. `POST /v1/modules`
on an existing route is the same operation as `PUT :verb/code` through a different interface —
and it is the only one with no gate.

Two adjacent weaknesses fall out of the same audit:

1. **`PUT :verb/policy` honors `write`, and the body may reassign `owner`**
   (`parse_policy_body` accepts an `owner` field). A `write`-grantee can therefore transfer
   ownership to themselves, or rewrite `write` to exclude the owner — a slower path to the same
   seizure. This also diverges from the project's own registry:
   [`spec/registries/verb-property-names.md`](../registries/verb-property-names.md) lists the
   `policy` property's governing actions as `read`, **`manage`** — not `write` — and the draft's
   §Authorization already defines `manage` as "changing policy/ownership". Object `$policy`
   (ADR-0031) is likewise **owner**-settable.
2. **`DELETE :verb/code` honors `write`**, so a `write`-grantee can delete the verb and
   immediately re-`POST` it as a fresh route, becoming the owner (delete-then-recreate seizure).

The ruled design direction (2026-07-15): **verb code is ACL-protected data.** Replacing an
existing verb must satisfy that verb's existing `write` ACL. No new concept, no blanket
owner-only rule; owners grant redeploy rights by opening `write` — that is the feature. For the
grant-write feature to be *safe*, a grantee must not be able to convert a code-write grant into
ownership, policy control, or the owner's execution authority.

## Decision

### D1 — Redeploy of an already-registered route requires the verb's `write` ACL

`POST /v1/modules` where the submitted route has an existing registration at the **exact**
`(object-path-pattern, verb)` key is a **replacement** and must satisfy the existing
registration's `write` policy (`Policy::allows(Action::Write, caller)`), exactly as
`PUT :verb/code` already does. Denial mirrors the property plane: `401 unauthorized` for an
anonymous caller (unreachable on an auth host, where anonymous deploy is already 401 at
`management.rs:184`), `403 forbidden` otherwise. Both codes are already in the draft's §Errors
registry — no new `restact_code` is needed.

- **Fresh routes are unchanged**: no registration at the exact key → first deployer becomes
  owner, `Policy::default_for(uploader)` applies as today.
- **Exact-key, not ancestor-resolved.** Deploying `notes/{id}:homeView` when only
  `notes:homeView` exists creates a *new, more specific* registration; the ancestor's verb is
  untouched and keeps serving its own key. That is namespace creation (first-deployer-owns), not
  replacement, and the coupled object-binding modes (ADR-0030) already gate it by object
  ownership. The residual — implicit-mode shadowing of an inherited verb on entities — is
  recorded under Consequences, not silently accepted.
- **Native defaults count as registrations.** If the exact key holds only a native default
  (ADR-0052), the upload (which shadows it for every caller) must satisfy the **native
  registration's** `write` policy. Stock natives are registered `Policy::default_for("anonymous")`
  (`lib.rs:508/573/588/604`), so on an anonymous-open host shadowing stays free (anonymous
  matches `owner`), while on an auth host stock natives become unshadowable — an embedder that
  wants shadowable natives registers them with an open `write` (e.g. `public` or a `role:`
  matcher). This is a deliberate narrowing of ADR-0052's shadowing on auth hosts: run-as-caller
  means a shadowed route executes attacker code with each victim's authority, which is exactly
  the hijack this ADR closes.

### D2 — Authorized non-owner replacement preserves the registration's authorization facets

When the caller satisfies `write` but is **not** the owner (`Subject::Owner` does not match):

- The existing policy (`owner`, `read`, `execute`, `write`) is **preserved verbatim** into the
  replacement's `DeployOptions` — a redeploy grant is a code grant, never an ownership transfer
  or a policy reset. Code-contract fields (kind, limits, `calls`, capability grants, `produces`,
  `lang`) come from the new upload, as they do for the owner.
- The `exec` upload parameter (a policy shorthand) is **refused** with `400 invalid-input` —
  policy changes go through `PUT :verb/policy` (`manage`, D3). Refusing loudly beats silently
  ignoring a parameter the caller asked for (house style; cf. the `produces` validation note in
  `management.rs`).
- `runs_as=owner` is **refused** with `403 forbidden`, and replacement of a verb whose existing
  registration has `runs_as_owner` set is **owner-only** (`403` for a grantee) — on both the
  `POST` redeploy path and `PUT :verb/code`. The draft is already normative here
  (§Execution identity: "the opt-in MUST be made by the owner at deploy (it is the owner's
  authority being lent to the code)"; ADR-0044). Letting a `write`-grantee swap the program under
  a preserved setuid bit — which `replace_code` does today by cloning `dv.runs_as_owner` — lends
  the owner's authority to code the owner never saw. Refusal (rather than the Unix precedent of
  silently clearing the setuid bit) is chosen because a silent behavior downgrade of a live verb
  is its own incident.

When the caller **is** the owner (which includes every anonymous caller replacing an
anonymous-owned verb on a no-auth host), today's semantics are preserved bit-for-bit: policy is
rebuilt as `default_for(owner)` + `exec`, `runs_as` is honored. This keeps every existing
anonymous-open flow (CI, conformance, downstream dev loops, idempotent seed scripts that re-POST
with `exec=` params) untouched.

### D3 — `PUT :verb/policy` and `DELETE :verb/code` are `manage`: owner-only

Both move from `Action::Write` to a new `Action::Manage`, evaluated as the implicit matcher list
`[owner]` (the simple MOO-style profile has no `manage` field, so there is nothing to parse or
store; the canonical-policy `manage` rule list is future work if ever needed).

- **Policy replacement** aligns the host with its own registry (`policy` → `read`, `manage`) and
  with the draft's action taxonomy ("`manage` (changing policy/ownership)") and ADR-0031's
  owner-settable `$policy` precedent. It closes the owner-reassignment and owner-lockout holes in
  one move: only the owner can touch `owner` or the matcher lists.
- **Verb deletion** is registration-lifecycle, not content: leaving it under `write` leaves the
  delete-then-recreate seizure open, which would make the grant-write feature unsafe and D1
  pointless against a patient attacker. This amends the provisional registry row for `code`
  (its `DELETE` moves from `write-code` to `manage`); the registry is Specification Required and
  provisional, and the amendment ships with this ADR's spec change.
- `PUT :verb/props` deliberately **stays `write`**: property declarations evolve with the code a
  grantee is trusted to replace. Residual: a `write`-grantee can rewrite declared-property ACLs
  (data-plane exposure). Recorded under Consequences; an owner who is not willing to concede the
  verb's data-property surface should not open `write`.

### Decision matrix (after)

| Operation | Governing action |
|---|---|
| `POST /v1/modules`, fresh exact key | none (creation; deployer becomes owner) |
| `POST /v1/modules`, existing exact key (uploaded or native) | existing verb's `write` (+ D2 constraints for non-owner) |
| `PUT :verb/code` | resolved verb's `write` (+ runs-as-owner ⇒ owner-only) |
| `PUT :verb/props` | resolved verb's `write` |
| `DELETE :verb/code` | `manage` (owner) |
| `PUT :verb/policy` | `manage` (owner) |
| `GET :verb/{code,policy,meta,props}` | `read` (unchanged) |

## Alternatives rejected

- **Blanket owner-only redeploy.** Kills the granted-redeploy feature the ruling names as the
  point ("owners can grant redeploy rights by opening `write`"), and diverges from the property
  plane, where `write` already governs code replacement. Costs collaboration to buy nothing D1+D3
  don't already buy.
- **Management-plane role gate** (e.g. only `role:deployer` may `POST /v1/modules` at all).
  Orthogonal, coarse, and insufficient: it protects the *plane*, not the *verb* — two holders of
  the role can still hijack each other — and adds IdP/config coupling the protocol doesn't need.
  An operator can already narrow deploy reach with a perimeter policy; per-verb ownership is the
  invariant at stake.
- **`409 Conflict` on any existing route** (force redeploys through `PUT :verb/code`). Merely
  relocates the check while breaking every idempotent deploy script that re-POSTs (the downstream
  deploy recipes re-POST and fall back on conflict today). Two interfaces to one operation must
  share one gate, not disagree about whether the operation exists.
- **Tombstoning deleted routes** so a recreate can't change owners. Unbounded state and a
  squatting surface of its own; the seizure is closed more simply by making deletion `manage`
  (D3).
- **Ancestor-resolved gating for new, more-specific keys** (deploying `notes/{id}:homeView`
  requires `write` on `notes:homeView`). Would make every entity-level customization on a
  multi-user host require the collection owner's grant — breaking the MOO-style
  override-on-your-own-object model that coupled binding modes already authorize correctly
  (object ownership). Deferred, not dismissed: see Consequences for the implicit-mode residual.
- **Silently clearing `runs_as_owner` on non-owner replacement** (the Unix chmod-setuid
  precedent). Fail-quiet: the verb keeps serving with silently different authority, and the
  owner learns from breakage. Refusal is louder and cheaper to reason about.

## Reference-host enforcement points (at `cb9aee4`)

All file:line references are to `main` at `cb9aee4`.

**Where the hole is.** `host/src/management.rs:170` (`upload_module`) builds
`Policy::default_for(principal.label())` at `management.rs:237` and hands it to
`WasmtimeExecutor::deploy` (`host/src/wasm_exec/deploy.rs:121`) or `deploy_source`
(`deploy.rs:274`) inside the `spawn_blocking` closure at `management.rs:312-345`. Neither deploy
fn consults any existing registration: `deploy.rs:195/373` (`put_deployment`) overwrite the
stored record and `deploy.rs:207/376` → `host/src/registry.rs:172` (`insert`, retain-and-replace
at `registry.rs:180`) overwrite the index.

**Where the check goes.** In the `spawn_blocking` closure in `upload_module`, immediately
alongside the existing `object_binding_gate` call (`management.rs:313`), so it composes with the
coupled-mode gate, runs off-reactor, and short-circuits before the component is compiled:

1. New exact-key accessor on the `Executor` trait (seam: `host/src/executors.rs:86`, next to
   `verb_policy`), e.g. `verb_registration_at(route) -> Option<{policy, runs_as_owner,
   is_native}>`, implemented in `host/src/wasm_exec/manage.rs` via a new
   `Registry::resolve_exact(object_path, verb)` that filters entries by exact `(path, verb)` and
   prefers the uploaded entry over the native default (same ranking as `most_specific`,
   `registry.rs:477-487`, restricted to one key). `verb_policy` (`manage.rs:14`) is the wrong
   tool here — it ancestor-walks (`registry.rs:187`), and D1 is exact-key.
   `process_exec.rs` delegates to the inner executor exactly as `verb_policy` does
   (`host/src/process_exec.rs:296`); the management plane runs in the parent, so the worker path
   is unaffected.
2. `None` → today's fresh-deploy path. `Some(reg)`:
   `reg.policy.allows(Action::Write, &who)` or reject (`401` anonymous / `403` else, code
   `unauthorized`/`forbidden`, rendered through the existing `GateOrDeploy::Gate` arm at
   `management.rs:370`). Then the D2 branch: owner ⇒ proceed unchanged; non-owner ⇒ refuse
   `exec` (`400 invalid-input`) and `runs_as=owner` (`403 forbidden`), refuse if
   `reg.runs_as_owner` (`403`), else override `opts.policy` with `reg.policy`.
   (The `exec`-param presence must be threaded into the closure as a flag; today it is consumed
   into `policy.execute` at `management.rs:238-240`.)
3. TOCTOU note: the check and the insert are not under one registry lock; two racing authorized
   redeploys keep today's last-writer-wins (`registry.rs:180`). No privilege is gained by the
   race — both writers were individually authorized — so no new locking is introduced.

**Property-plane changes** (`host/src/management.rs::property_op`, `management.rs:412`):

- `PUT :verb/policy` — gate at `management.rs:626-628` moves from `Action::Write` to
  `Action::Manage`. (`parse_policy_body`'s `owner` reassignment at `management.rs:833` thereby
  becomes owner-only; no body change needed.)
- `DELETE :verb/code` — gate at `management.rs:610-612` moves to `Action::Manage`
  (`remove` itself, `manage.rs:164`, is unchanged).
- `PUT :verb/code` — keeps `Action::Write` (`management.rs:511-513`) and adds the runs-as-owner
  owner-only check against the **resolved** registration (`replace_code`, `manage.rs:45`, clones
  `dv.runs_as_owner` at `manage.rs:65` today; `replace_source` likewise at `manage.rs:94`).
  Note the existing inherited-route behavior is already safe and unchanged: `property_op` gates
  on the ancestor-resolved policy (`management.rs:422`) before `replace_code` materializes the
  exact-route override.
- `Action::Manage` — new variant in `host/src/policy.rs:18` (`Action`), evaluated in
  `Policy::allows` (`policy.rs:104`) as the implicit list `[Subject::Owner]`.

**Audited-path matrix.** Every path found that can define, replace, or remove verb code or
policy, and its gate before/after:

| # | Path | Where (`cb9aee4`) | Gate today | Gate after |
|---|---|---|---|---|
| 1 | `POST /v1/modules`, fresh exact key | `management.rs:170` | anon-401 when auth (`:184`), binding gate (`:313`), quota (`:298`) | unchanged |
| 2 | `POST /v1/modules`, existing uploaded key | same → `deploy.rs:195/207` overwrite | **none — the hole** | D1 + D2 |
| 3 | `POST /v1/modules`, native-only key (shadow) | `registry.rs:178-181` coexist, `:487` upload wins | none | D1 vs native's policy |
| 4 | `PUT :verb/code` (incl. inherited-route override) | `management.rs:511`, `manage.rs:45/73` | resolved `write` | + runs-as-owner ⇒ owner-only |
| 5 | `DELETE :verb/code` | `management.rs:610`, `manage.rs:164` | resolved `write` | `manage` (owner) |
| 6 | `PUT :verb/policy` | `management.rs:626`, `manage.rs:101` | resolved `write` (owner reassignable, `:833`) | `manage` (owner) |
| 7 | `PUT :verb/props` | `management.rs:670`, `manage.rs:187` | resolved `write` | unchanged (residual noted) |
| 8 | Coupled-mode binding gate on 1-7's mutations | `management.rs:106/313/451` | object-owner (ADR-0030) | unchanged; composes with D1 |
| 9 | Data-plane `DELETE /v1/<obj>` verb cascade (coupled modes) | `data_plane.rs` (ADR-0030) | object `$policy` delete + coupled ownership | unchanged |
| 10 | `POST /admin/reset` / checkpoint restore | `lib.rs:877/889` (ADR-0047/0048) | operator matcher env | unchanged |
| 11 | Startup bootstrap (`bootstrap_demo/examples/docs`) | `bootstrap.rs` | trusted, no HTTP | unchanged |
| 12 | Native registration / `register_script_runtime` (runner swap) | `lib.rs:426/474`, `deploy.rs:408` | embedder/startup only (runner integrity via `RESTACT_*_RUNNER_SHA`) | unchanged |
| 13 | PG cross-node `notify_registry_change` reload | `deploy.rs:230/398` | internal (re-reads the store) | unchanged |
| 14 | MCP verbsmith bridge / plugin scripts | `mcp/`, `plugins/` | ordinary HTTP callers | covered by 1-7 |

No other write path to a `DeploymentRecord` or `Registry` entry was found (`put_deployment`
callers: `deploy.rs:195/373`, `manage.rs:205`; `registry.insert` callers: `deploy.rs:207/376`,
`index_record`, native registration).

## Compatibility

- **No-auth (anonymous-open) hosts: bit-identical.** Every registration is anonymous-owned, the
  anonymous principal matches `Subject::Owner` (`policy.rs:229-232`), so D1 passes trivially and
  D2's owner branch preserves today's redeploy semantics including `exec` and policy reset.
  `spike-smoke.sh`, both conformance runs, `mcp` suites, and downstream (tabularasa) CI and dev
  loops are all anonymous-open and unaffected.
- **Auth hosts, same-owner redeploys: unchanged** (owner branch).
- **Auth hosts, bootstrapped/anonymous-owned verbs become immutable to users**: authenticated
  callers don't match owner `anonymous`, anonymous callers are 401 (`lib.rs:1791`). Today any
  authenticated user could seize them — `deny_anonymous_mutation`'s own doc comment names
  `docs:renderHTML` seizure as the threat, but only closed the anonymous half. Operators manage
  bootstrap content by restart/admin-reset. Intended fail-closed behavior.
- **Auth hosts, stock native verbs become unshadowable** (owner `anonymous`); embedders opt
  natives into shadowability via their registration policy (D1). Narrowing of ADR-0052 on auth
  hosts only.
- **`PUT :verb/policy` / `DELETE :verb/code` by write-grantees now 403.** Survey of the tree
  found no test or script relying on non-owner policy writes or deletes (`auth-test.sh` asserts
  the opposite for code writes at line 166; conformance's policy checks `OPT/POL-01/02` run as
  the deploying principal, i.e. the owner). The conformance suite runs single-principal, so no existing conformance item can
  regress; a two-principal conformance mode is future work (below).
- **Downstream note (tabularasa `docs/host-changes.md`)**: behavior visible only on
  auth-configured hosts; its CI is anonymous-open and unaffected.

## Test plan (failing tests first — the implementer starts here)

In-crate HTTP tests (`host/src/http_tests.rs`, `#[tokio::test]`, HS256 pattern per
`anonymous_mutations_blocked_when_auth_configured`, `http_tests.rs:1130`; mint alice/bob tokens):

1. `redeploy_existing_route_requires_write_acl` — alice deploys `acl:hij`; bob
   `POST /v1/modules?verb=acl:hij` → **403**, `restact_code: "forbidden"`; `GET /v1/acl:hij/meta`
   still reports owner alice; `GET /v1/acl:hij/code` ETag is alice's sha (code not replaced).
2. `redeploy_by_owner_allowed` — alice re-POSTs her own verb → **201**, new sha in the body;
   `exec=owner` on the re-POST is honored (today's owner semantics pinned).
3. `redeploy_by_write_grantee_allowed_and_preserves_policy` — alice
   `PUT :policy {"write": ["owner","sub:bob"]}`; bob re-POSTs → **201**; `GET :policy` (as
   alice) shows `owner: alice` and the same matcher lists; invocation serves bob's new code.
4. `redeploy_grantee_may_not_shape_policy_or_authority` — bob (write-grantee) re-POST with
   `exec=owner` → **400** `invalid-input`; with `runs_as=owner` → **403** `forbidden`.
5. `runs_as_owner_verb_replaceable_only_by_owner` — alice deploys `?runs_as=owner` and opens
   `write` to bob; bob re-POST → **403**; bob `PUT :code` → **403**; alice both → success.
6. `policy_put_is_manage_owner_only` — write-grantee bob `PUT :policy` → **403** (pins D3, incl.
   that bob cannot reassign `owner`); alice → **204**.
7. `code_delete_is_manage_owner_only` — write-grantee bob `DELETE :code` → **403**; alice →
   **204**.
8. `anonymous_open_redeploy_unchanged` — no-auth host: anonymous deploy, anonymous re-POST with
   `exec=owner` → **201** and policy reset to defaults+exec (guards CI/dev flows bit-for-bit).
9. `native_shadow_requires_native_write_acl` — auth host, `RESTACT_DEMO_NATIVE=1`: alice
   `POST ?verb=sys:objects` → **403**; a builder-registered native with `write: ["public"]`
   accepts alice's shadow → **201**, and `DELETE :code` as alice (now the upload's owner)
   re-exposes the native.

Black-box (`scripts/auth-test.sh`, new "Redeploy honors the write ACL" section, same
`code`-assertion helper): bob re-POST alice's verb → 403; alice opens `write` to `sub:bob`; bob
re-POST → 201; `GET :policy` still owner alice; bob `PUT :policy` → 403; bob `DELETE :code` →
403. Run under both executor backends as the script already does.

`scripts/spike-smoke.sh`: one added assertion pinning anonymous redeploy → 201 (regression guard
for case 8); everything else must stay green unmodified.

Conformance: no existing item regresses (single-principal). New items for the normative clause
below require a two-credential auth mode the runner doesn't have; recorded as a suite gap, not
skipped silently.

## Spec changes (normative)

This is protocol authorization behavior, not a host implementation detail: two compliant servers
must agree on who may replace a verb, and the reference host itself shipped the hijack precisely
because §Verb declaration is silent on re-registration. Proposed draft text
(`spec/draft-byrd-restact-protocol-00.md`):

**§Verb declaration (deployment profile) {#deployment}** — append:

> **Replacement.** A route on which a verb is already defined (on the same path pattern)
> identifies an existing resource: registering a verb at it through any deployment interface
> **replaces** that verb, and a server MUST authorize the replacement against the existing
> verb's `write` action exactly as for `PUT …:verb/code` ({{verb-properties}}) — they are one
> operation through two interfaces. A replacement MUST NOT change the verb's owner, and MUST NOT
> change its policy unless the deployer is separately authorized for the `manage` action; a
> deployment interface that cannot express that distinction MUST leave the existing policy
> intact when the deployer is not so authorized. Replacing the code of a verb deployed
> runs-as-owner — or setting `runs_as=owner` on a replacement — is making the owner's opt-in
> ({{exec-identity}}) and MUST be performed by the owner. Registering at a route with no
> existing definition on that exact path pattern creates the verb; the deployer becomes its
> owner ({{authz}}).

**§Security Considerations {#security}** — add a bullet:

> * **Verb seizure (route hijack).** A verb's program, policy, and registration are
>   ACL-protected data. A deployment or management interface that registers over an existing
>   route without evaluating the existing verb's policy lets any principal replace another's
>   code — which subsequent callers then execute with *their own* authority
>   ({{exec-identity}}) — or reopen its policy. Servers MUST apply the replacement rule of
>   {{deployment}} on every such interface, including bulk or out-of-band deployment tooling.

**Registry** (`spec/registries/verb-property-names.md`): amend the provisional `code` row —
`DELETE` is governed by `manage` (with a one-line note that `write-code` grants content
replacement, not registration lifecycle). The `policy` row already reads `read`, `manage` and
needs no change (the reference host aligns to it).

Conformance text: add the replacement rule to the deployment section's MUST list; items are
testable only with two authenticated principals, so the conformance suite gains them under a
future authenticated mode (gap recorded above).

## Consequences

- The reported hijack closes at its root: no path replaces code or policy without satisfying the
  existing registration's ACL, on either executor backend, through any HTTP interface.
- The grant-write feature becomes *safe delegation*: a grantee can ship code but can never gain
  ownership, rewrite policy, delete-and-reseize, or borrow runs-as-owner authority.
- The host stops disagreeing with its own registry about `policy`'s governing action.
- Costs and residuals, stated plainly:
  - Owner redeploy still resets policy to `default_for(owner)` + `exec` (pre-existing footgun,
    preserved for compatibility; an owner with custom grants must re-grant after a re-POST —
    revisit if it bites).
  - A `write`-grantee can still rewrite declared-property ACLs via `PUT :verb/props` (D3);
    opening `write` concedes the verb's data-property surface.
  - Implicit-binding multi-user hosts: a more-specific fresh key (`notes/{id}:homeView` under an
    existing `notes:homeView`) can still shadow an inherited verb for entity paths —
    first-deployer-owns namespace behavior, gated by object ownership only in coupled modes.
    Deferred; candidates if it bites: gate new *wildcard* keys under a literal ancestor's
    `write`, or advertise a server-wide "no wildcard overrides" mode.
  - Stock natives and bootstrapped verbs are user-immutable on auth hosts until an embedder or
    operator opens their policies (fail-closed by design).
  - Anonymous-open hosts gain nothing (unchanged by construction) — the fix is inert exactly
    where the threat model is inert.

## Amendment (2026-08-04) — status accepted; the fresh-key residual is dispositioned

This ADR sat at `proposed (design accepted in direction; implementation is a follow-up task)` long
after the follow-up landed. The status line was **stale, and nothing else was**: every enforcement
point this ADR specified was read against `main` at `83bd9f6` and verified present, not assumed.

| Decision | Enforcement point (`83bd9f6`) | Verified |
|---|---|---|
| D1 exact-key `write` gate on `POST /v1/modules` | `management.rs:327` (`exec.verb_registration_at` — an exact-key lookup, not the ancestor walk) → `:328` `reg.policy.allows(Action::Write, &who)`; the `401`-anonymous / `403`-else split at `:330-335`, rendered through the `GateOrDeploy::Gate` arm as this ADR specified. Backed by `registry.rs:290` `Registry::resolve_exact` with its own unit tests (`registry.rs:631` no-ancestor-walk, `:645` uploaded-beats-native) | ✅ |
| D2 non-owner branch preserves owner + policy | `management.rs:347` (`Subject::Owner.matches`) → `:378` `opts.policy = reg.policy.clone()` | ✅ |
| D2 non-owner `exec` refused `400 invalid-input` | `management.rs:348-357` (threaded in as `exec_param_present`, `:314`) | ✅ |
| D2 non-owner `runs_as=owner` refused `403`; replacing a runs-as-owner verb is owner-only | `management.rs:358-375` (both arms) | ✅ |
| D2 `PUT :verb/code` runs-as-owner owner-only | `management.rs:582-598`, against the **resolved** registration via `verb_info` | ✅ |
| D3 `DELETE :verb/code` is `manage` | `management.rs:700` | ✅ |
| D3 `PUT :verb/policy` is `manage` | `management.rs:721` (so `parse_policy_body`'s `owner` reassignment is owner-only, as predicted) | ✅ |
| D3 `Action::Manage` = the implicit `[owner]` list | `policy.rs:28` (variant), `:105`/`:117` (`allows`), unit-tested at `policy.rs:531-546` | ✅ |
| `PUT :verb/props` deliberately unchanged (`write`) | `management.rs` props arm | ✅ (residual as recorded) |

The test plan above also shipped: the in-crate cases (`redeploy_existing_route_requires_write_acl`,
`redeploy_by_owner_allowed`, `redeploy_by_write_grantee_allowed_and_preserves_policy`,
`runs_as_owner_verb_replaceable_only_by_owner`, `policy_put_is_manage_owner_only`,
`code_delete_is_manage_owner_only`, `native_shadow_requires_native_write_acl`) and the black-box
"Redeploy honors the write ACL (ADR-0060)" section of `scripts/auth-test.sh`. Status → **accepted**.

**The fresh-key residual** recorded under Consequences ("a more-specific fresh key … can still
shadow an inherited verb … gated by object ownership only in coupled modes") was reported by the
downstream consumer as a live gap and is dispositioned by
[ADR-0079](0079-fresh-key-deploy-authorization.md): the authorization for a *fresh* exact key is the
coupled object-binding gate ([ADR-0030](0030-object-binding-modes.md)), which covers wildcard-rooted
routes by resolving them to their deepest **concrete ancestor** — so `ws/{id}:pageView` is gated on
`ws`. D1 gains no fresh-key branch, and this ADR's rejection of ancestor-resolved gating for new,
more-specific keys is re-examined and **reaffirmed** there (the ancestor registration's `write` is a
code-replacement grant on one program, not authority over a subtree's namespace). No host code
changed.
