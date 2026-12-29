---
status: accepted
amends: [8]
summary: >-
  A verb deployed with ?runs_as=owner executes with its owner's subject-only authority (setuid-style), threaded down the whole subtree; execute policy is checked against the real caller first and billing stays the caller's. The owner is fixed, so an operator reown clears the flag. Feature runs-as-owner.
---
# ADR-0044 — Runs-as-owner verbs (`?runs_as=owner`)

See also [ADR-0196](0196-lent-authority-runs-only-owner-written-code.md): below a switch, a verb that does not run as its owner runs only code its owner wrote with full authority.
See also [ADR-0197](0197-lent-authority-reaches-only-owners-its-lender-chose.md): below a switch, a verb that does not run as its owner also runs only when its owner is the lender or the owner pinned for the edge that reached it.

See also [ADR-0152](0152-residency-storage-quota.md): stored bytes follow `$owner`, as the object count does; fuel and calls stay the caller's.

See also [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): a verified delivery bills the owner's webhook account, and clearing `verify` from a verb that runs as its owner needs an explicit `runs_as`.


## Context

Every invocation runs as the **caller** (ADR-0008): a verb's effective authority is the caller's,
attenuated — the C1 invariant "a verb can never do what the caller couldn't do directly". That is
the right default, but it makes one classic shape inexpressible: code that must act with **its
owner's** authority when *someone else* triggers it. A destination's `:accept` veto
must record and enforce its decision against owner-gated state regardless of who is moving an
object in; lifecycle hooks (ADR-0039) already needed exactly this as a special case
(**registrant authority**). This ADR is the general mechanism, a deploy-time flag.

## Decision

A deploy-time, **callee-side opt-in**: `POST /act/modules?…&runs_as=owner` (default `caller`;
anything else `400`). A verb deployed with it executes with its **owner's authority** — setuid
style: the owner, by deploying the flag, accepts that their code acts as them whenever policy
admits an invocation.

Mechanics (the switch lives in `invoke_core`, so every path gets it uniformly — direct HTTP,
compose, accessor dispatch, and both executor backends, since the worker runs the same code):

1. **Execute policy is checked against the REAL caller first** — who may *trigger* the verb is
   unchanged; the flag never widens reachability.
2. Then the frame's principal becomes the synthesized owner principal — the same conservative
   attenuation as lifecycle hooks (`registrant_principal`, shared): the owning **subject
   only**, no roles/scopes/groups/claims; an `anonymous` owner synthesizes the anonymous
   principal (a harmless no-op switch). When the operator refuses the owner
   ([ADR-0225](0225-an-operator-can-refuse-a-subject.md)), the frame does not switch and the call is `503` `unavailable`.
3. The switched principal **threads down the whole subtree**: the identity capability reports the
   owner, object-capability ACLs and the persist-time gates evaluate the owner, and descendants'
   execute policies are checked against the owner (the owner's verb acts as the owner
   end-to-end). C2 function purity is untouched.
4. **Billing does NOT switch.** The C3 fuel pool and the tenant quota stay the real caller's.
   Asymmetry with hooks (which charge the registrant) is deliberate: a hook has *no* requesting
   caller to bill, while a runs-as-owner invocation is still the caller's request — billing the
   owner would let any caller drain the owner's quota by hammering a public runs-as-owner verb
   (denial-of-wallet). Authority switches; cost does not.
   The object count is the exception
   ([ADR-0129](0129-object-count-quota.md) D1). An object created in a runs-as-owner frame counts
   against its `$owner`, the verb's
   owner, because the owner holds and can delete it. Fuel and calls stay the caller's.

Discovery: the verb descriptor carries `runsAs: "owner"` (absent = caller); feature token
**`runs-as-owner`**. The flag is deploy-time only (re-deploy to change); it persists on the
deployment record (`#[serde(default)]` → older manifests load as runs-as-caller) and is preserved
by `replace_code`/`replace_source`/`set_policy`.

## Threat model

- **Deliberate C1 relaxation, scoped to the opted-in verb.** Only the owner can mint the
  authority (the uploader IS the owner at deploy), and only their own authority — there is no way
  to name a third party. The trust statement is exactly setuid's: *the owner vouches that this
  code is safe to run with their authority on anyone's trigger.*
- **Confused deputy is the owner's burden — and the input is untrusted.** The verb must treat its
  input as attacker-controlled (it is the invoker's). The real caller's identity is **not**
  exposed in-band: hooks can carry the triggering subject in their payload because the host
  constructs it, but a compose/HTTP input is caller-controlled, so an input field would be
  trivially forgeable. A verb that needs the trigger uses the deploy-time `?invoker=1` grant of
  [ADR-0084](0084-identity-invoker.md) (host-asserted, unforgeable).
- **Attenuated synthesis bounds the blast radius.** Subject-only: the frame can satisfy
  `owner`/`sub:<owner>`/`prop:` matchers on the owner's resources, never the owner's role/group/
  scope-gated authority (a role-gated resource stays out of reach even to the owner's own
  runs-as-owner verb).
- **The owner is fixed.** A verb's owner never changes ([ADR-0111](0111-ownership-is-fixed-admin-reown.md)),
  so the owner who opted in is the owner the verb runs as. An operator reown clears `runs_as=owner`,
  and the new owner re-opts in at re-registration.
- **No quota transfer** (see 4 above) closes the denial-of-wallet vector a hook-style billing
  switch would open.

**Alternative considered — caller-requested delegation** (the *caller* opts to lend authority to
a callee, OAuth-style). Rejected for now: it inverts the trust direction needed here (the
destination owner wants their veto enforced regardless of the caller's cooperation) and needs a
grant/consent surface; ADR-0014's registrant-authority model already established owner-side
authority as the protocol's server-initiated norm.

## Consequences

- Composes with ADR-0043: a dispatcher (`calls=*:accept`) → `<dest>:accept` (`runs_as=owner`),
  enforced inside the tree.
- Lifecycle hooks' registrant synthesis is the shared `registrant_principal` helper, also the
  basis for registered schedules/subscriptions (ADR-0014's remainder).
- Coverage: conformance `AUTHZ/RUNS-AS-OWNER` gated on `runs-as-owner` (both backends), plus the
  host's in-crate HTTP tests.
