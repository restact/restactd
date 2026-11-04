---
status: accepted
amends: [129]
summary: >-
  RESTACT_QUOTA_VERBS caps the deployment records one owner holds (unset or off: no cap; a number
  sets it; anything else refuses boot). An HTTP management write that would create a record for an
  owner at the cap, including the wildcard instance-path shadow-writes, is refused 429 quota with no
  Retry-After; existing records are never refused. Soft cap, boot deploys and native verbs exempt.
---
# ADR-0145 - Per-owner deployed-verb quota (restactd#988)

Accepted 2026-11-04 by Chris Byrd (approved for the first release). Follows ADR-0129, which this
extends from objects to verbs. No feature token. **No `wit/` change**, no draft, registry or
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
3. **What creates.** `POST /v1/modules` with no registration at the exact route (including
   `If-None-Match: *`), wasm and script source alike; and the `PUT :verb/code`, `PUT :verb/policy`
   and `PUT :verb/props` writes at a concrete instance path of a `{id}` definition, which shadow-write
   a new registration (ADR-0108 D11) owned by the definition's owner. Refusing only deploys would
   let policy and props writes at instance paths create unbounded records past the cap.
4. **Never refused.** A replace, a rollback, a policy, props or meta write on an existing record,
   and a delete.
5. **Exempt.** Boot deploys (`bootstrap.rs`: example content, runners) and native verbs, which is
   why the check sits on the HTTP plane and not in `commit_deploy`. The process-isolation backend
   needs nothing: deploys run in the parent.
6. **Soft cap.** The count is `Store::deployments_where` filtered by owner, read at the write and
   not reserved, so it costs O(deployments) per creating write and one owner's concurrent creates
   can overshoot by about their own number. This matches the fuel and storage caps. A store error
   while counting fails closed.
7. **Errors.** The problem `detail` names the verbs dimension. `restact mcp` already renders the
   problem as a tool error; no bridge change.
