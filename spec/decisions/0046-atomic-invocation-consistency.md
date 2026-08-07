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

## Amendment (2026-08-07) — downstream durability evidence: the ADR-0061 synchronous CAS inverts referent-before-reference under atomic buffering; a suggested (partial) Phase B write-order hardening

**Observation + suggestion only** — no normative change to this ADR's decision, to
[ADR-0061](0061-atomic-conditional-writes-and-cas.md)'s contract, or to `wit/object.wit`. Recorded
so the next implementer evaluating this level's durability — or picking up the write-intent-journal
row in DEFERRED.md — starts from field evidence rather than rediscovery.

**What was observed.** Tabularasa's M16 T16.0 evaluated `RESTACT_CONSISTENCY=atomic-invocation`
host-wide (the evaluation record is that repo's `docs/host-changes.md`, 2026-08-07 T16.0 entry) and
its crash-durability leg went reproducibly red — `scripts/smoke-m12-dr.sh` §C.6,
`M12DR_SEED=959188649`: 3 of 59 membership-list ids dangling after 3 crash/restart rounds, the same
seed clean under `conditional`. Root cause is contractual — an interaction of two documented rules,
not a bug in either taken alone:

1. **The dominant mechanism — the ADR-0061 interaction.** Under this mode a plain foreign `set-at`
   buffers to frame end, while `set-at-if` always commits synchronously (ADR-0061: "a CAS against
   *committed* state is meaningless if buffered"). The commonest downstream write shape — create a
   child object with `set-at`, then CAS-append its id to a parent's JSON-encoded membership list;
   ADR-0061's own motivating example — therefore durably commits the *reference* mid-frame while
   the *referent* is still buffered. The exposure window is the whole remainder of guest execution
   plus the persist, and it is reachable by a **trap with no crash at all**: the trap discards the
   buffered create ("a trap still discards everything", above) but the CAS is by contract not
   rolled back, so a fuel/OOM/bug trap manufactures a durable dangling reference that `conditional`
   mode cannot produce — its worst case for the same shape is a benign unreferenced orphan. No
   verb-side write ordering can avoid this: under atomic mode there is no synchronous plain write
   with which to commit the referent first. For applications built on the create-then-CAS-append
   pattern, this mode's crash/trap story on Fs/Mem is therefore strictly *worse* than
   `conditional`'s.
2. **A second, narrower mechanism — Phase B's write order.** `persist_atomic` sorts `pending`
   ascending by key for deadlock-free lock acquisition and reuses that same order for the Phase B
   `put_attrs_batch`, which on FsStore/MemStore is the documented per-key best-effort. A
   prefix-parent sorts before its children, so a frame whose buffered set contains both a
   membership-list holder and its member objects as plain writes applies the holder (the
   reference) first; a crash inside the batch leaves the reference without the referent. (This
   mechanism did *not* produce the red leg above — those writers' list appends go through the CAS
   and never enter the batch — but it bites bulk-write frames, e.g. an importer writing a
   container object plus its N members in one invocation.)

**Suggested hardening (cheap, honest about being partial; Phase B only — the lock order stays
ascending).** Decouple the disk-apply order from the lock order: apply **creates before updates**
(Phase A already computes `created` per key in `staged`), and **descending path order within each
class**. That restores referent-before-reference for exactly the two structurally-knowable
classes: *prefix-parentage* (the deeper referent lands before its prefix ancestor) and
*update-references-create* (the new object lands before the pre-existing list that names it).
Honestly labeled partial: references live in opaque app-data strings the host cannot see, so **no
static order can sequence non-prefix same-frame create pairs** (two created siblings where one
names the other) — and no ordering touches mechanism 1 at all. The complete fix for both remains
the **write-intent journal** this ADR already defers (DEFERRED.md); mechanism 1 alone would
additionally need a change to the CAS-vs-buffer commit-ordering contract, which would be a real
spec conversation and is deliberately **not** proposed here.

**Downstream disposition, for the record:** tabularasa evaluated and refused the mode on this
evidence (its posture stays `conditional`; its ADR-0024 amendment of the same date), so nothing
here blocks a downstream consumer today. The same evaluation also hit `MAX_FOREIGN_PATHS = 32`
with a legitimate ~151-object import frame — noted only as evaluation context; the bound's
memory/lock-set rationale stands.

[ADR-0013]: 0013-consistency-and-transactions.md
