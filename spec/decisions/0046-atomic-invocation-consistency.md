# ADR-0046 — The `atomic-invocation` consistency level (opt-in)

- Status: accepted
- Date: 2026-06-11

## Context

[ADR-0013] defines the advertised consistency-level vocabulary; the host has only ever provided
(and advertised) **`conditional`** — per-key last-writer-wins under per-key locks, with ETag/
If-Match optimistic concurrency. One invocation's multi-key writes could therefore be observed —
and, on a mid-flight failure, left — half-done: a two-party trade (give gold ⇄ take sword) had no
home, and the MOO demo simply scoped trades out (HOST-REQUESTS.md (c)). DEFERRED.md carried the
gap. Concretely, two mechanics fell short of the level's "commit on return, discard on trap"
contract:

1. A **foreign `object.set-at` committed synchronously mid-invocation** (`object_set_at` →
   `write_object_props`), so a later trap could not take it back — only the *bound* object's
   `get`/`set` were buffered (merged on success).
2. Even the buffered bound writes flushed **per key** (instance, then `@shared`), each
   independently skippable on a commit-time refusal — a partial flush was possible.

## Decision

Implement `atomic-invocation` as an **opt-in host mode**: `RESTACT_CONSISTENCY=atomic-invocation`
(default `conditional`, byte-identical paths when off). The engine's commit strategy and the
discovery advert read the SAME `consistency_from_env()`, so the advert cannot drift from the
behavior; the env passes through to the isolation worker (not stripped at spawn), so both backends
commit identically.

### Buffering extends to foreign writes

In atomic mode a foreign `set-at` no longer commits mid-invocation: `ObjData` gains per-path
`ForeignBuf`s (snapshot loaded on first touch under a brief lock; capped at 32 distinct foreign
paths per invocation, bounding the commit's lock set). The write-authorization core —
**`check_object_write`**, factored out of `write_object_props` so both paths run literally the same
gates — is applied at `set-at` time against the buffered view (a refusal still surfaces to the
guest immediately), and `get-at` on a buffered path reads through the buffer: **read-your-writes
now extends to foreign paths** (an improvement; the synchronous mode's foreign write was already
readable, so observable reads only get more consistent).

### One commit point (`persist_atomic`)

At frame success the ENTIRE write set — bound instance + bound shared + every foreign target —
commits together: all touched per-key locks are acquired in **sorted order** (the deadlock-free
pattern the snapshot loader already uses), every key is reloaded fresh, and the full
`check_object_write` re-runs against the fresh state (subsuming the conditional path's narrower
MOD-A3 `final`/`$policy` re-checks). **Any commit-time refusal — or any reload failure — discards
the whole set** (logged): all-or-nothing where the conditional path drops per key. Then each
per-key write is applied; per-path semantics are preserved (a foreign commit stamps `$owner`
first-writer-owns like the data-plane PUT it replaces; the bound buffered `set` historically does
not stamp). Lifecycle reactions fire per changed object after all locks are released (a hook may
re-enter `lock_for`). A trap still discards everything — `persist_object_data` only runs on
success, which the buffering now makes complete.

### Scope and stance (recorded limits)

- **Observable guarantees only** (ADR-0013's own framing): durability is implementation-defined.
  A process crash mid-apply can still leave a subset of the per-key files written — **no journal
  in this phase** (a write-intent journal is the follow-up; see DEFERRED.md). MemStore is trivially
  atomic under the held locks. What the level guarantees — and what is tested — is that no
  *refusal, trap, or limit failure* produces a partial commit.
- **Per-invocation, not per-tree** (`transactional` stays deferred): each composed frame commits at
  its own success, exactly as ADR-0013 defines the level.
- **All-or-nothing on commit-time races is deliberately harsher** than conditional's per-key drop:
  a racing writer that makes any part of the set inadmissible (e.g. wins a `final` write) discards
  the whole invocation's writes, keeping the trade indivisible.
- **Verb-declared minimum level** (the x-restact `consistency` field + ADR-0015's refuse-if-unmet)
  is **out of scope here**: the host accepts no `?consistency=` deploy param yet. The schema
  already specifies the field for servers that implement it.

## Consequences

- A two-party trade is expressible: one action writing both sides either lands entirely or not at
  all — under every failure mode the host controls (trap, limit, refusal), on both backends.
- `conditional` deployments are untouched: the flag default keeps every existing path (including
  the synchronous foreign `set-at`) byte-identical, and the suites run green in both modes.
- The factored `check_object_write`/`check_object_size` make the data plane, the buffered
  capability checks, and the atomic commit provably the same decision core (the C1 posture).
- Coverage: `atomic_invocation_commits_all_or_nothing` (in-crate: discard-on-trap of bound +
  foreign, commit-on-success, foreign read-your-writes, `$owner` stamping),
  `scripts/atomic-test.sh` (black-box: default-advert regression, atomic advert, the
  discard/commit matrix on BOTH backends), and the conformance `CONS/ATOMIC-DISCARD` check keyed
  on the ADVERTISED level (a service property, not a feature token — it runs against any server
  claiming `atomic-invocation` or stronger, and skips on weaker ones).

[ADR-0013]: 0013-consistency-and-transactions.md
