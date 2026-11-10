---
status: accepted
amends: [45]
summary: >-
  A schedule or subscription record shows its last firing: lastOutcome (ok, error, skipped), lastError {code, at},
  consecutiveFailures and, for schedules, a computed nextFireAt. Host-written and read-only; codes come from the reserved
  vocabulary, no text is stored, a read-gate refusal is never recorded, and the store is written only on change.
---
# ADR-0146 — Registration representation and firing outcomes

**Status.** Accepted 2026-11-08 by Chris Byrd. Proposed 2026-11-04. Amends [ADR-0045](0045-schedules-and-subscriptions.md). Later work on the
registration representation extends this record.

A registrant could not tell a schedule that works from one that has failed every run since it was made.
The record now says how the last firing went.

## Decisions

**D1. The members.** A registration's representation gains, all host-written and read-only:

- `lastOutcome`: `ok`, `error` or `skipped`. Absent until a firing is recorded.
- `lastError`: `{code, at}` of the last `error` or `skipped` firing. An `ok` leaves it in place.
- `consecutiveFailures`: failed firings in a row. `ok` resets it, `skipped` leaves it unchanged. Present once
  `lastOutcome` is.
- `nextFireAt` (schedules only): `lastFiredAt + intervalSeconds`, computed on read and never stored. A schedule that
  has not fired counts from its creation.

A create body that names any of them is ignored; there is no update route.

**D2. What each outcome means.** `error`: the target ran and failed, or the firing task itself failed
(`internal`). `skipped`: the server refused the firing before the target ran, for quota (`quota`) or delegation
(`delegation-bound`). A quota the target meets while running is an `error`. A firing that is dropped because
the pool is full, or whose registration was deleted while it waited, is not an outcome and records nothing.

**D3. A fixed vocabulary, no text.** `lastError.code` is decided after the error mapping, by one function. A code
the draft registers (and `trap`) is kept. A failure that arose in the verb with another code, whether a guest's own
code (as a guest error, a worker's remote error or a refusal) or a script runtime error, is `application-error`.
Every other host-side failure (a store error, an unavailable secrets backend, the egress and secret codes, a failed
firing task) is `internal`. No message or detail is stored, so nothing a guest wrote can reach a record, a list or the
store.

**D4. A read-gate refusal is never recorded.** A delivery refused by the ADR-0110 read gate leaves the record
byte-identical. Recording it would tell the registrant that an event fired on a topic they cannot read.

**D5. Write on change.** The store is written for the first firing, any `error`, a `skipped` that differs from the
stored one, and the first `ok` after a non-`ok`. A run of `ok` firings writes nothing, and a repeated identical skip
writes nothing, so `lastError.at` keeps the first skip of the run. Outcomes are recorded in the parent process, after the
firing returns, so in-process and process isolation behave alike. On PostgreSQL the outcome lives in columns beside
`last_fired_unix`, written by one atomic `UPDATE` from the node that won the claim, so the failure streak counts
once per firing cluster-wide and recording never rewrites the jsonb record.

**D6. Ordering.** An outcome carries the firing's start (claim) time, not its finish time, and is applied only if
that time is not older than the newest one applied. The firing pool can finish one owner's firings out of order, and
a stale result should not undo a newer one. The start time advances in memory even when an `ok` writes nothing.
On a store shared by several nodes the row decides: a node sends every outcome, because its own copy can be stale,
and an `ok` over a stored `ok` is the only one skipped. The residual is that a late result from an older firing can
land after an `ok` that wrote nothing; the ordering rule is a SHOULD for that reason.

**D7. The feature token.** None is advertised yet. The token `registration-outcomes`, which the events draft
defines, lands with the strict request-body change. Until then a host that records nothing is indistinguishable from one
that has not recorded a firing yet, so a client treats every member as optional.

## Consequences

- A registration record that predates this change loads unchanged and renders without the members until its next
  firing.
- Retry, pause and duration or fuel figures are not part of the outcome.
