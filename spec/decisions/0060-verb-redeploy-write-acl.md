---
status: accepted
amends: [52]
summary: >-
  Replacing a registered verb (POST /v1/modules at an existing exact key) requires the existing
  registration's write ACL; a non-owner replacement preserves owner and policy and may not set
  exec or runs_as=owner. PUT :verb/policy and DELETE :verb/code are manage (owner-only).
---
# ADR-0060 — Verb replacement honors the verb's `write` ACL; policy and deletion are `manage`

Amended by [ADR-0196](0196-lent-authority-runs-only-owner-written-code.md): a write grantee's replacement does not run under lent authority until the owner writes the code.

Amended by [ADR-0155](0155-verb-management-writes-serialized-across-postgres-nodes.md): across PostgreSQL nodes the replacement race grants privilege, so management writes are serialized cluster-wide (the "no new locking" consequence no longer holds there).

## Context

On an auth-configured host, `POST /v1/modules` once performed no authorization check against an
existing registration: user bob could redeploy user alice's verb (policy `read/execute/write:
owner`), replace its code, and become its owner with his own default policy, after which every
management write was his by right. That is a full verb hijack, and subsequent callers run the
attacker's code with their own authority (run-as-caller).

The rest of the management plane already treats a verb's facets as ACL-protected data (ADR-0006,
ADR-0007, ADR-0017): `PUT :verb/code`, `DELETE :verb/code`, `PUT :verb/policy` and `PUT
:verb/props` are gated on the verb's policy. `POST /v1/modules` on an existing route is the same
operation as `PUT :verb/code` through a different interface, and it was the only one with no
gate. Two adjacent weaknesses came from the same audit:

1. `PUT :verb/policy` honored `write`, so a `write`-grantee could rewrite `write` to exclude the
   owner or take over the policy. This also diverged from
   [`spec/registries/verb-property-names.md`](https://github.com/restact/restact/blob/main/registries/verb-property-names.md), which lists
   the `policy` property's governing actions as `read`, `manage`, and from the draft's
   §Authorization, which defines `manage` as "changing policy/ownership".
2. `DELETE :verb/code` honored `write`, so a `write`-grantee could delete the verb and re-`POST`
   it as a fresh route, becoming the owner (delete-then-recreate seizure).

The design principle: **verb code is ACL-protected data.** Replacing an existing verb must satisfy
that verb's existing `write` ACL. No blanket owner-only rule; owners grant redeploy rights by
opening `write`. For that grant to be safe, a grantee must not be able to convert a code-write
grant into ownership, policy control, or the owner's execution authority.

## Decision

### D1 — Redeploy of an already-registered route requires the verb's `write` ACL

`POST /v1/modules` where the submitted route has an existing registration at the **exact**
`(object-path-pattern, verb)` key is a **replacement** and must satisfy that registration's
`write` policy (`Policy::allows(Action::Write, caller)`), exactly as `PUT :verb/code` does. Denial
is `401 unauthorized` for an anonymous caller and `403 forbidden` otherwise; no new `restact_code`.

- **Fresh routes are unchanged**: no registration at the exact key means the first deployer
  becomes owner. Authorization of a fresh key is the coupled object-binding gate (ADR-0030),
  extended to wildcard-rooted routes by ADR-0079.
- **Exact-key, not ancestor-resolved.** Deploying `notes/{id}:homeView` when only
  `notes:homeView` exists creates a new, more specific registration; the ancestor's verb is
  untouched. Gating new keys on the ancestor's `write` is rejected (below); ADR-0079 reaffirms
  that.
- **Native defaults count as registrations.** If the exact key holds only a native default
  (ADR-0052), the upload (which shadows it for every caller) must satisfy the **native
  registration's** `write` policy. Stock natives are registered with
  `Policy::default_for("anonymous")`, so on an anonymous-open host shadowing stays free, while on
  an auth host stock natives are unshadowable. An embedder that wants shadowable natives registers
  them with an open `write`. This narrows ADR-0052's shadowing on auth hosts only, because a
  shadowed route would run attacker code with each victim's authority.
  Superseded for native keys 2026-12-08 (ADR-0052 sub-decision 2, amended): a write at a native's
  exact key is refused whatever its `write` policy, so this path now applies to uploaded
  registrations only; a native is overridden at a more specific route, and only when registered
  with `Shadow::Allow`.

### D2 — Authorized non-owner replacement preserves the registration's authorization facets

When the caller satisfies `write` but is **not** the owner:

- The existing policy (`read`, `execute`, `write`) and the owner are **preserved verbatim**: a
  redeploy grant is a code grant, never an ownership transfer or a policy reset. Code-contract
  fields (kind, limits, `calls`, capability grants, `produces`, `lang`) come from the new upload.
  A non-owner replacement may also set `description` (ADR-0102), and the owner-only set includes
  the `invoker` facet (ADR-0084).
- The `exec` upload parameter is **refused** with `400 invalid-input`; policy changes go through
  `PUT :verb/policy` (`manage`, D3). Refusing loudly beats silently ignoring a parameter.
- `runs_as=owner` is **refused** with `403 forbidden`, and replacement of a verb whose
  registration has `runs_as_owner` set is **owner-only** (`403` for a grantee) on both the `POST`
  redeploy path and `PUT :verb/code`. The draft is normative here (§Execution identity: the
  opt-in is the owner's, ADR-0044). Silently clearing the setuid-style bit is rejected: a silent
  behavior downgrade of a live verb is its own incident.

When the caller **is** the owner (which includes every anonymous caller replacing an
anonymous-owned verb on a no-auth host), `runs_as` is honored and the registration's policy is
**kept**: an `exec` parameter overrides only `execute` (changed by ADR-0108 D3, feature
`verb-private-default`, advertised unconditionally, so an owner re-upload never silently reopens
or resets a verb's policy). Ownership is fixed and cannot be reassigned through the policy body
(changed by ADR-0111).

### D3 — `PUT :verb/policy` and `DELETE :verb/code` are `manage`: owner-only

Both are gated by `Action::Manage`, evaluated as the implicit matcher list `[owner]` (the simple
verb profile has no stored `manage` field).

- **Policy replacement** aligns the host with its registry (`policy` → `read`, `manage`), the
  draft's action taxonomy and ADR-0031's owner-settable `$policy`. Only the owner can touch the
  matcher lists.
- **Verb deletion** is registration lifecycle, not content: leaving it under `write` leaves the
  delete-then-recreate seizure open and makes the grant-write feature unsafe. The registry's
  provisional `code` row moves `DELETE` from `write-code` to `manage`.
- `PUT :verb/props` deliberately **stays `write`**: property declarations evolve with the code a
  grantee is trusted to replace. Residual: a `write`-grantee can rewrite declared-property ACLs
  (data-plane exposure), so an owner unwilling to concede that surface should not open `write`.

| Operation | Governing action |
|---|---|
| `POST /v1/modules`, fresh exact key | none (creation; deployer becomes owner) |
| `POST /v1/modules`, existing exact key (uploaded; a native's key is refused, ADR-0052) | existing verb's `write` (+ D2 constraints for non-owner) |
| `PUT :verb/code` | resolved verb's `write` (+ runs-as-owner is owner-only) |
| `PUT :verb/props` | resolved verb's `write` |
| `DELETE :verb/code`, `PUT :verb/policy` | `manage` (owner) |
| `GET :verb/{code,policy,meta,props}` | `read` |

## Alternatives rejected

- **Blanket owner-only redeploy.** Kills the granted-redeploy feature and diverges from the
  property plane, where `write` already governs code replacement.
- **Management-plane role gate** (only `role:deployer` may `POST /v1/modules`). Protects the
  plane, not the verb: two holders of the role can still hijack each other.
- **`409 Conflict` on any existing route.** Relocates the check while breaking every idempotent
  deploy script that re-POSTs; two interfaces to one operation must share one gate.
- **Tombstoning deleted routes** so a recreate cannot change owners. Unbounded state and a
  squatting surface; making deletion `manage` closes the seizure more simply.
- **Ancestor-resolved gating for new, more-specific keys.** Would require the collection owner's
  grant for every entity-level customization, breaking override-on-your-own-object.
- **Silently clearing `runs_as_owner` on non-owner replacement.** Fail-quiet; refusal is louder.

## Consequences

- No path replaces code or policy without satisfying the existing registration's ACL, on either
  executor backend, through any HTTP interface. Grant-write becomes safe delegation: a grantee can
  ship code but never gain ownership, rewrite policy, delete-and-reseize, or borrow runs-as-owner
  authority.
- The normative text lives in the draft (§Verb declaration, "Replacement", and §Security
  Considerations, "Verb seizure") and the registry row in `verb-property-names.md`; this ADR does
  not restate it. Conformance runs single-principal, so the replacement rule has no conformance
  item until the runner gains a two-credential mode. Black-box coverage is the "Redeploy honors
  the write ACL" section of `scripts/auth-test.sh`.
- Check and insert are not under one registry lock; two racing authorized redeploys keep
  last-writer-wins. No privilege is gained by the race, so no new locking.
- No-auth hosts are bit-identical (anonymous matches `owner`). On auth hosts, bootstrapped
  anonymous-owned verbs and stock natives become user-immutable until an operator or embedder opens
  their policies (fail-closed; operators manage bootstrap content by restart or admin-reset).
- A `write`-grantee can still rewrite declared-property ACLs via `PUT :verb/props`.
- Fresh-key shadowing of an inherited verb under implicit binding is dispositioned by ADR-0079,
  not by a fresh-key branch here.

## Channel reach

HTTP management plane only (`POST /v1/modules`, `:verb/*`); the MCP bridge and plugin scripts are
ordinary HTTP callers and inherit the gates. Startup bootstrap, native registration and runner
registration are trusted, non-HTTP paths and are unchanged.

## Residual risk

Opening `write` concedes the verb's data-property surface (above). Authority is bounded by the
grantee's code limits and the verb's own capability grants, which a replacement can change within
the host's ceilings.

## References

ADR-0006, ADR-0007, ADR-0017, ADR-0030, ADR-0031, ADR-0044, ADR-0052, ADR-0079, ADR-0084,
ADR-0102, ADR-0108, ADR-0111; draft §Verb declaration, §Authorization, §Execution identity.
