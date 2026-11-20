---
status: accepted
amends: [39, 50, 96]
summary: >-
  SSE replay keeps only the object's current incarnation: it never crosses the last onCreate/onDelete
  boundary. onDelete is recorded inside the delete's critical section, before the store delete and
  after every client-caused refusal. On PostgreSQL a delete whose boundary cannot be recorded is
  refused 503 and nothing is deleted. No feature token, WIT, schema or draft change.
---
# ADR-0143 — SSE replay stops at a deletion (restactd#983)

Amended by [ADR-0156](0156-deletion-floor-beyond-replay.md): a durable filesystem bus can fail, so its deletion boundary fails closed too (D3); replay and the `gap` count stop at a per-topic deletion floor (D1 to D5), and live delivery, subscriptions and the isolation republish stop at it too (D6 to D8), closing the Residual risk below except what ADR-0156 keeps.

Amended by [ADR-0158](0158-sse-replay-authorization-floor.md): replay also stops at an authorization change, and a cursor resume that loses events to it gets a gap without `missed`.

Amended by [ADR-0169](0169-response-byte-budget.md): no gap carries a count, so the gap-count remarks below are historical (accepted 2026-11-18 by Chris Byrd).

Proposed 2026-11-04; accepted 2026-11-04 by Chris Byrd. Amends ADR-0050 (the best-effort publish
rule, for the deletion boundary only), ADR-0096 (what a replay contains) and ADR-0039 (when onDelete
is recorded). No feature token. **No `wit/` change.**

## Context

An object's events live on a topic named by its path. Delete the object, create another at the same
path, and a cursorless or cursored subscribe replayed the first object's retained events to whoever
could read the new one. The delete also published onDelete only after the lock was released, so a
re-creation could commit before the topic held any deletion boundary, and under PostgreSQL a failed
`event_log` insert dropped the event silently (ADR-0050: no caller blocks on a publish).

## Decisions

- **D1 — Replay keeps one incarnation.** Find the last host lifecycle boundary in the replay set
  (onCreate or onDelete; the names are reserved in `RESERVED_EVENT_NAMES`, so a verb cannot forge
  one). If it is an onCreate, keep it and everything after. If it is an onDelete, drop it and
  everything before. With no boundary, keep all. The rule is `events::current_incarnation_start`,
  applied in the SSE replay in `host/src/sse.rs`. When the replay holds a boundary, no `gap` frame
  is sent: everything evicted predates it.
- **D2 — onDelete is recorded before the store delete.** `publish_delete_boundary`
  (`host/src/wasm_exec.rs`), called from `object_delete_locked` (`host/src/wasm_exec/data.rs`),
  records the event inside the delete's critical section, after every refusal a client can cause
  (authority, HTTP preconditions, the secrets mount's `pre_check`). The onDelete hook still fires
  after the lock is released, so a hook can re-enter. Each delete records exactly one onDelete.
- **D3 — The deletion boundary fails closed.** If the transport cannot record it (the PostgreSQL
  transport returns seq 0), the DELETE is refused `503 unavailable` and nothing is deleted
  (`EventBus::publish_delete_checked`). The in-process bus cannot fail, and worker capture mode
  defers to the parent. This is the one place ADR-0050's rule changes: every other publish stays
  best-effort.

## Alternatives considered

Purging the topic on delete: not atomic across nodes, and the PostgreSQL trim races a concurrent
append. A topic id per incarnation: a protocol change. Gating replay by current readability alone:
the new owner can read the path, so the prior owner's events still leak to them.

## Consequences

A delete that fails after the boundary (a store fault, the cascade's deployment removal, the secrets
purge) still leaves a recorded onDelete. Replay then hides the earlier history, which is the safe
direction, and the event goes out live and to subscriptions. Even on success a subscription can run
before the data is gone. Docs: `docs/http-api.md` and the SSE cheat-sheet carry the replay rule and
the 503.

## Channel reach

HTTP API direct. The `restact mcp` bridge forwards the 503 as a tool error with no code change. The
`/mcp` facet is invoke-only and unaffected.

## Residual risk

Live delivery and the gap-count still have no floor at the boundary. A delete made while events are
disabled records nothing. A late onChange can follow an onDelete. The filesystem durable log drops
persist failures silently (restactd#1020). A reader revoked and then re-granted can see the
earlier incarnation (stackumi/restact#78).

## References

restactd#983, #1020; stackumi/restact#78; ADR-0039, ADR-0050, ADR-0096, ADR-0120.
