---
status: accepted
amends: [39, 44, 45, 52, 60, 109, 191]
summary: >-
  Below a runs_as=owner switch or a lifecycle hook's root, and in a schedule or subscription firing, a verb that
  does not switch itself runs only when its owner wrote its current code with full authority: else 503 unavailable,
  or 403 delegation-bound for a delegated write. Natives are exempt. The owner's own code write ends it.
---
# ADR-0196 — Lent authority runs only code its owner wrote (restactd#2137)

Amended by [ADR-0197](0197-lent-authority-reaches-only-owners-its-lender-chose.md): which owners a lent frame may reach at all.

**Amended** on 2026-12-15 (restactd#2193): the two fixed details in D2 now say how long the refusal lasts and where the
owner finds the verb (discovery's `ownedByCaller`, the verb's history). They still name no route or principal.

**Status.** Accepted 2026-12-14; choices 1 to 4 below approved by Chris Byrd, 2026-12-14 · **Date:** 2026-12-14 · **Amends:** ADR-0039,
ADR-0044, ADR-0045, ADR-0052, ADR-0060, ADR-0109, ADR-0191 · **Feature token:** none · **Driven by:** restactd#2137;
restact-js ADR 0038 section 6 (amended 2026-12-12 and 2026-12-13, restact/restact-js#503) takes the same rule ·
**Relates to:** ADR-0043, ADR-0111, ADR-0147, ADR-0161, ADR-0168, ADR-0181, ADR-0187, ADR-0193. No `wit/`,
x-restact schema, registry or draft change.

## Context

A verb deployed with `runs_as=owner` runs with its owner's subject-only authority, and that principal threads down
the whole subtree it composes (ADR-0044). Only the owner may replace that verb's own code (the protocol draft's
replacement rule; ADR-0060), and ADR-0109 D6 c stamps it when a delegated credential writes it. Nothing checks who
wrote the code of the verbs it composes.

Alice deploys `a/r:v` with `runs_as=owner`; it composes her caller-run `a/c:v`. Bob holds a `write` share on
`a/c:v`, which lets him replace its code (ADR-0060 D1). After he does, every call of `a/r:v`, by anyone its
`execute` admits and Bob included, runs Bob's code with Alice's authority. An agent holding Alice's delegated token
can do the same: D6 c stamps a write only when it leaves the written verb running as its owner or touches a hook, so
the agent's code in `a/c:v` keeps running as Alice through `a/r:v` after the grant ends, with no actor.

The same shape exists wherever restactd runs code with authority its trigger did not bring. A lifecycle hook runs as
its owner whenever anyone writes the object (ADR-0039); its own code is owner-only (ADR-0109 D6 c), the verbs it
composes are not. A schedule or subscription firing runs its target as the registrant (ADR-0045), on a timer or on
someone else's publish, and a caller-run target is replaceable by its write grantees.

ADR-0191 D7 records who last wrote each verb's code (`code_written_by`), but "a delegated write records its subject",
so the record cannot tell Alice from Alice's agent.

## Decisions

### D1 — Lent authority

A **switch point** is a frame whose verb runs as its owner (ADR-0044), including a verified webhook delivery to such
a verb and an accessor deployed that way, and the root frame of a lifecycle hook tree (ADR-0039). A frame runs with
**lent authority** when a switch point above it in its tree switched to a principal other than the anonymous one, or
when it belongs to a schedule or subscription firing (ADR-0045) whose registrant is not anonymous. A switch point
starts its own lending for the frames below it. A switch to the anonymous principal lends nothing, and the frames
below it are not lent. A request root, its composed children down to the first switch point, an asynchronous
continuation, `/mcp` `invoke_verb` and a verified delivery to a caller-run verb (ADR-0161 D19) are not lent.

### D2 — The rule

A frame with lent authority whose verb is neither a switch point nor native runs only when that verb's owner wrote
its current code with a full-authority credential. Otherwise nothing of it runs:

- the record does not say that the owner wrote the code with full authority, and does not say that the owner wrote it
  through a delegated credential (another principal, no writer recorded, a record from before the marks, a verb
  reowned to its writer): `503` `unavailable`, detail "a verb in this request would run with lent authority, but its
  code was not written by its owner; this lasts until its owner saves the code again; the owner can look for it in
  discovery among the verbs that show ownedByCaller false";
- the record says explicitly that the owner wrote it through a delegated credential: `403` `delegation-bound`,
  detail "a verb in this request would run with lent authority, but its code was written under a delegation; this lasts
  until its owner saves the code again with their own credential; the verb's history shows deployedVia for the save
  made through the delegation". Only this explicit mark answers `403`; every other case
  fails closed to `503`.

The check sits in `invoke_core_resolved`, after the `execute` check against the frame's incoming principal, the
fence, the required features and the verify entry gate, and before the runs-as switch, the native dispatch, the
cycle and depth checks, the snapshot load and any fuel reservation. It reads only the callee's registry entry and
the frame's bit: no store read, and the same answer whoever sent the request. The refusal is host-minted and recorded
for the tree (ADR-0147), carries no `Retry-After`, and names no route or principal. A composed child's refusal is
its caller's compose error, which the caller may catch; a firing's root refusal is the firing's outcome (a
host-minted `delegation-bound` is recorded as `skipped`, an `unavailable` as an `error`, ADR-0146). The skip
covers every host-minted `delegation-bound` at a firing root, so ADR-0109 D6 c's refusal at a stamped
`runs_as=owner` target is a skip too, in the host process as under isolation.

### D3 — The record

`DeploymentRecord` gains two members, written in the same record write as `code_written_by`.
`code_full_authority` is `true` only when the writer is the verb record's owner at that write and the credential
carried no delegation. `code_written_delegated` is `true` only when the writer is the owner at that write and the
credential carried a delegation. Both are `false` otherwise (a grantee's write, the anonymous principal, a seed
apply). Every code write sets both (a deployment, `PUT :verb/code`, a rollback, which is the requester's write whoever
wrote the version it restores); a policy write, a props write, a reown and a restore carry them; a write that finds no
record sets them `false`. An absent member reads `false`, so a record from before the marks refuses `503`. The
registry derives one classification per definition when it indexes a record, beside `owner_authored`, in the server and
in every isolation worker: owner with full authority (the writer is the owner and `code_full_authority`), owner
delegated (the writer is the owner and `code_written_delegated`), and not the owner in every other case.

### D4 — What ends a refusal

The verb owner's own full-authority code write: a re-deployment, `PUT :verb/code` with the same bytes
(`GET :verb/code` returns them), or a rollback. A policy or props write does not, a delegated write never does, and
an operator reown does not: `code_written_by` stays the previous writer, so a moved verb is refused `503` under lent
authority until its new owner writes its code, including a verb reowned to the grantee who wrote it, whose marks were
never set. Re-saving is the owner vouching for that code; the owner reviews it
first.

### D5 — Exemptions and non-exemptions

- A verb that runs as its owner, and a hook's root: switch points, governed by the owner-only replacement rule and
  D6 c's stamp.
- A native verb: host code registered once, which no write replaces (ADR-0052). An upload that shadows a native at a
  more specific route is a stored record and is checked. A native that runs as its owner is a switch point.
- Not exempt: a verb another principal owns (a shared library) runs when its owner wrote it. A verb owned by the
  anonymous principal (a seeded verb, ADR-0193) has no recorded writer and is refused under a real owner's lent
  authority.

### D6 — Both backends and every store

The check and the per-frame bit live in the one function both executors run. A hook tree carries its origin from
`fire_hook`, which runs in the process that made the write. A registration firing crosses to an isolation worker as
one more `WireRequest` member. Every store keeps the record as serde JSON (MemStore, the FsStore manifest, the
PostgreSQL `deployments.record` jsonb), so the member needs no migration. Code and its writer marks change in one
record write, so no registry view pairs new code with an old mark.

### D7 — No feature token, no switch

The rule narrows an existing relaxation of C1 and adds no surface. A host that advertises none of `runs-as-owner`,
`lifecycle-hooks`, `schedules` and `verb-subscriptions` has no lent frame, and the rule never fires. An off switch
would reopen the escalation.

## Choices made

Approved by Chris Byrd, 2026-12-14.

1. Which frames are lent: switches, hook trees and firings (D1). Rejected: switches and hooks only; switches only.
2. A delegated owner's write: refused until a full-authority re-save (D2). Rejected: follow the grant as D6 c does.
3. Another principal's write: `503 unavailable`, as restact-js. Rejected: `403 forbidden`.
4. Anonymous-owned code: refused under lent authority (D5). Rejected: treated as owner-written.

## Alternatives considered

- **Follow the grant (D6 c) for a delegated child.** Runs the agent's helper while the grant lives and carries its
  actor. Costs a grant read per lent hop, a grant id per code write and actor threading; restact-js cannot match it.
  Lost to the strict rule, which can be relaxed later.
- **Stamp at write time.** The host cannot know at a child's write which lent frames will compose it: any parent can
  add the edge later, and `*:` patterns reach any object. Lost to the entry check.
- **Make every verb's code owner-only to replace.** Removes ADR-0060's write share on caller-run verbs and changes
  the draft's replacement rule. Lost: a standard change, and it would also stop the collaboration a share exists for.
- **Require the lending owner to own the child.** Closes `*:` patterns too, but breaks shared libraries. Lost; see
  Residual risk.
- **Reuse `owner_authored` (code, declarations and props).** A write grantee cannot widen authority through
  declarations or props (property ACLs only narrow, ADR-0112; a call-graph change is a code write), so it would refuse
  more for no gain.
- **Reuse `delegation.prov.version`.** It is per version and survives a no-op re-save, so the owner's re-save would
  not end the refusal, and its absence reads as full authority.
- **Check every object write in a lent frame instead of entry.** The entry check leaves no frame half-run and costs
  nothing per write. Lost.
- **A feature token or an environment switch.** No new behaviour to discover; a switch reopens the hole.

## Consequences

- A write grantee can still replace a caller-run verb's code (ADR-0060); the new code runs for direct callers under
  their own authority, and never under lent authority until the owner re-saves.
- A delegated credential's code never runs under lent authority. A consumer that offers "keep what the agent built"
  re-saves composed helpers as well as elevated verbs; for those, a no-op policy write is not enough.
- Alice calling her own `runs_as=owner` verb gets the same refusal as a stranger: the answer does not depend on the
  caller.
- An operator reown leaves moved helpers refused under lent authority until the new owner writes their code.
- A seeded verb cannot be composed under a real owner's lent authority.
- Registration outcomes gain `unavailable` errors and `delegation-bound` skips for these targets.
- Amendment lines: ADR-0039 (a hook's subtree), ADR-0044 (the subtree rule), ADR-0045 (firings), ADR-0052 (natives
  exempt, shadowing uploads not), ADR-0060 (a grantee's replacement does not run under lent authority), ADR-0109 D6
  (code installed under delegation never runs below a lent frame unless it switches itself), ADR-0191 D7 (the writer
  record gains the two code-writer marks).

## Channel reach (consumer ADR-0052)

- **HTTP API.** New refusals on invocation, accessor-served data-plane requests, async operation errors and firing
  outcomes; no new request or response member.
- **The MCP facet.** `invoke_verb` reaches the same path and answers the same codes.
- **`restact mcp` bridge.** No change: it passes the problem through; its `delegation-bound` line ("a delegation
  refused this call; the host's detail says which one") reads correctly with the host's detail.
- **plugins/.** The error-code, publish-options, app-architecture and schedules cheat-sheets name the rule and what
  ends it.

## Residual risk

- A lending owner trusts the owners it chose: its own, and the owners its verbs' exact edges reached when it saved them.
  A `*:<verb>` pattern (ADR-0043) or a shadowing definition of any other owner is refused (ADR-0197).
- The refusal tells any caller of a lent verb that is public, and the calling verb, which of three classes a callee's
  code is in: written by its owner with full authority, written by its owner under a delegation (so the owner used an
  agent), or not written by its owner. The detail names no route.
- An owner who re-saves code without reading it vouches for it.
- Another server without the rule has the hole; the draft does not require the check.
- A write grantee can still make an owner's lent verb fail, as it could by breaking the code.

## References

restactd#2137; restact-js ADR 0038 sections 3 and 6; ADR-0039, ADR-0043, ADR-0044, ADR-0045, ADR-0052, ADR-0060,
ADR-0109 D6, ADR-0146, ADR-0147, ADR-0161 D19, ADR-0168 D7, ADR-0191 D7, ADR-0193; protocol draft "Composition" rule
2, "Execution identity", "Errors"; delegation draft "The bounds follow the work".
