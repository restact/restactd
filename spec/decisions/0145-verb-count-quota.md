---
status: accepted
summary: >-
  RESTACT_QUOTA_VERBS caps the deployment records one owner holds (unset or off: no cap; a number
  sets it; anything else refuses boot). An HTTP write that would create a record for an owner at
  the cap, including wildcard instance-path shadow-writes, is refused 429 quota, no Retry-After.
  Soft cap. Boot deploys and native verbs are never refused but are counted.
---
# ADR-0145 - Per-owner deployed-verb quota (restactd#988)

Amended by [ADR-0193](0193-startup-seeding.md) (D4): seeded verbs are the boot verbs; they are never refused and count toward `anonymous`.

Amended by [ADR-0215](0215-saving-code-over-an-inherited-verb.md): `PUT :verb/policy` never creates, and a creating `PUT :verb/code` is counted against the caller (D3).

Accepted 2026-11-04 by Chris Byrd (approved for the first release). Follows ADR-0129 (the object
count cap) and applies the same shape to deployed verbs; it changes nothing in that ADR. No feature token. **No `wit/` change**, no draft, registry or
x-restact change.

## Context

Nothing bounds how many verbs one owner deploys. An agent that forges a verb per question can deploy
thousands, and each is a stored record, a registry entry and a blob reference. The fuel, call and
object caps do not see it.

## Decision

1. **Name and parse.** `RESTACT_QUOTA_VERBS`, named after `RESTACT_QUOTA_OBJECTS` rather than the
   issue's `RESTACT_MAX_VERBS_PER_OWNER`. The rules are `parse_object_cap`'s: unset, empty or `off`
   is no cap, `0` is a cap of zero, anything else refuses boot naming the variable. Read once at
   boot beside the object cap. Default: unset, so a host that never sets it behaves as before.
2. **The rule.** A write on the HTTP management plane that would create a new `DeploymentRecord`
   for an owner who already owns at least the cap many records is refused `429`, code `quota`, no
   `Retry-After` (waiting does not help; the count frees only on delete, as in ADR-0129), and
   stores nothing. The owner is the new record's `owner`.
3. **What creates.** Whether a write creates is decided from the STORED deployment record at the
   canonical route, never from the registry (which holds native verbs and can lag on PostgreSQL).
   The creating writes are `POST /v1/modules` with no stored record at the route (including
   `If-None-Match: *`, wasm and script source alike, and an upload over a native route, which keeps that route's policy and so counts against the native route's owner, often `anonymous`, drawing on the shared anonymous count), and the
   `PUT :verb/code` and `PUT :verb/policy` writes at a concrete instance path of a `{id}` definition,
   which shadow-write a new record (ADR-0108 D11) owned by the definition's owner, so that owner's
   count decides, not the writer's. `PUT :verb/props` never creates: it needs a stored record and
   answers 404 without one. Refusing only uploads would let `:code` and `:policy` writes at instance
   paths create unbounded records past the cap. The check runs after every authorization answer, so a
   403 is never replaced by a 429.

   *Amended by ADR-0215:* `PUT :verb/policy` never creates. `PUT :verb/code` at an instance path creates a record owned by the caller, whose count decides.
4. **Never refused.** A replace, a rollback, a policy or props write on an existing record, and a
   delete.
5. **Exempt, but counted.** Boot deploys (`bootstrap.rs`: the example content) and native verbs are
   never refused, which is why the check sits on the HTTP plane and not in `commit_deploy`. Boot
   verbs are owned by `anonymous` and do count toward that owner's total (so do the example verbs with
   `RESTACT_EXAMPLES=1`). The JS and Python runners are not deployment records and do not count. The
   process-isolation backend needs nothing: deploys run in the parent.
6. **Soft cap.** The count is `Store::deployments_where` filtered by owner, read at the write and
   not reserved, so it costs O(deployments) per creating write and one owner's concurrent creates
   can overshoot by about their own number. This matches the fuel and storage caps. A count that
   cannot be read refuses the creation with the store-fault response (503 `unavailable`, [ADR-0150](0150-host-error-codes-registered-or-mapped.md)), not `quota`.
7. **Errors.** The problem `detail` names the verbs dimension. `restact mcp` already renders the
   problem as a tool error; no bridge change.
