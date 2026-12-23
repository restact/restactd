---
status: accepted
amends: [46, 50, 161]
summary: >-
  The filesystem store's multi-key batch is all or none on any error it returns: hard-linked shadows, stop at the
  first error, undo by rename and unlink, one appended index record as the commit point. A rolled-back batch is a known
  failure (503, outcome not unknown); a failed undo is torn and keeps the unknown mark. A crash mid-batch can still tear it.
---
# ADR-0184 — The filesystem store's atomic batch rolls back on a write error

Amended by [ADR-0218](0218-object-index-append-only-log.md) (2026-12-22): D3's commit point is one record appended to `objects.log`; D5 also covers an append in doubt, which makes the batch torn even when every row was put back.

**Status.** Accepted 2026-11-24. A maintainer approved the scope (Chris, 2026-11-24: this ADR, with ADR-0185 for the
commit grant) · **Date:** 2026-11-24 ·
**Amends:** ADR-0046 (the Scope bullet on the Fs write order and the 2026-11-05 amendment's Fs clause), ADR-0050 (the
`put_attrs_batch` contract), ADR-0161 (D9 and D21) · **Feature token:** none · **Driven by:** restactd#1793 ·
**Relates to:** ADR-0013, ADR-0151, ADR-0173, #229. No `wit/`, x-restact schema or registry change.

## Context
ADR-0046 promises that at `atomic-invocation` no refusal, trap or limit failure produces a partial commit, and
ADR-0161 D9 makes every HTTP verb frame atomic at every level. On PostgreSQL the write set is one transaction. On the
filesystem store `persist_atomic` called `put_attrs_batch`, which wrote one key at a time, so a write error on the
third key left the first two in place while the call answered `503`. ADR-0046's 2026-11-05 amendment recorded that
("can leave earlier keys written"), and ADR-0161 D21 therefore marked every store fault at a commit as an unknown
outcome. A disk-full or permission fault is not a crash, though: the host is alive and can put the rows back.

## Decisions
- **D1. All or none on any error the store returns.** `FsStore::put_attrs_batch` (both its fast and slow paths)
  either lands every row of the batch or leaves every row, the listing, the owner counts and the blob references as
  they were. This holds at every consistency level that reaches it.
- **D2. How.** Each existing target gets a hard-linked shadow in `state/` (the same name shape as a temp file), so the
  old row survives the write's rename. Rows are written in order and the batch stops at the first error. Undo uses
  rename and unlink only (restore each shadow over its row, unlink each row the batch created), so it needs no new
  space. Owner counts are restored from the values read before the batch, with a recount as the fallback. A key named
  twice in one batch is written once, with its final row; count and reference deltas still come from the whole sequence.
- **D3. The commit point is the index write.** `objects.json` is written once per batch, after every row is in place.
  A fault before it (a counts read or write, a blob check, a reference add) is raised before any row is written and is
  rolled back like a write error. A fault after it (a count or reference write that cannot complete) is logged and the
  call succeeds: the rows landed, and a `503` over landed rows would invite a retry that re-applies them. The shadows
  are unlinked best-effort once the batch has committed.
- **D4. A rolled-back batch is a known failure.** `persist_atomic` answers `503` `unavailable` without marking the
  outcome unknown, gives the batch's blob references back, and so lets ADR-0161 D21 release an idempotency or webhook
  claim as it does for any known failure. Typed refusals raised before a write (a vanished blob, an index fault, a quota
  refusal) keep their own answers.
- **D5. A failed undo is torn.** If a shadow cannot be put back, the batch is torn: the outcome stays unknown, the blob
  references are kept (a row that did land may name the blob), and the host logs at error level one line naming each
  surviving shadow file, with escaped paths. The line says to recover the old row from the shadow before the host is
  restarted, because the boot sweep removes temp files in `state/`. A shadow whose row was never written is only
  unlinked, and a failed unlink of that shadow is logged as a leaked temp file and is not torn.
- **D6. Hard links are required.** The data directory must support them. The host already hard-links the page-token key
  there at boot, so a store without them does not start. A shadow that cannot be linked is a fault before any write,
  hence rolled back. There is no copy fallback: it would hide a store that cannot link and cost a copy per key.
- **D7. Worker confinement already allows it.** A worker's write grant on the store directory covers a same-directory
  link, rename and unlink (`confine.rs`), so isolation needs no new rule.
- **D8. The `put_attrs_batch` contract.** All or nothing on any error it returns; atomic across a crash only where the
  backend says so. MemStore is atomic under the held locks, PostgreSQL by its transaction, the filesystem store by D1
  to D5.

## Alternatives considered
- **A journal** (write-ahead intent, replay at boot). It would also cover a crash, but it is the largest change, adds
  fsyncs to every multi-key commit and a boot replay path. It stays #229's scope; this decision does not preclude it.
- **Copy the old rows instead of hard-linking.** Costs a read and write per key and needs free space, which is the
  fault being handled.
- **Keep the unknown outcome for every store fault.** It is safe but wrong: it turns a clean refusal into a lost
  idempotency retry and tells the caller a write may have landed when none did.
- **Fail the call when a count or reference write fails after the index write.** The rows are in place; refusing would
  report a failure for work that is done.

## Consequences
- At `atomic-invocation`, and for every HTTP verb frame, a `503` from the filesystem store now means nothing was
  written, unless the undo itself failed.
- A multi-key commit costs a hard link per existing key and one index write for the whole batch.
- A rolled-back write releases the claim of a webhook delivery or `Idempotency-Key`, so the sender's retry runs the verb.
- A filesystem that refuses hard links fails the first multi-key atomic commit on a host that somehow booted; boot's
  page-token key link makes that not occur in practice.

## Channel reach
- HTTP: `503` `unavailable` on a failed commit keeps its status and code. Its meaning narrows to "nothing was written"
  except for the torn case, which the operator log distinguishes. Discovery does not change.
- `restact` and the `restact mcp` bridge pass the status through. Plugin cheat-sheets need no change.
- Docs: `docs/http-api.md` (Store failures at commit), `docs/configuration.md` (`RESTACT_CONSISTENCY`),
  `docs/operate/storage.md`, `docs/architecture/subsystems/http-verbs.md`.

## Residual risk
- A host crash or power loss in the middle of a batch can leave a subset of the rows written (#229, the journal).
- A failed undo (a second fault while recovering) leaves a torn batch; the operator log carries the recovery data.
- A reader can see part of a batch while it is applied: the store holds no lock across a read of two keys.
- A worker killed mid-batch leaves its shadows in `state/` until the next boot sweeps them.
- A live checkpoint copies `state/` without the index lock and can capture part of a batch.

## References
`host/src/store.rs` (`FsStore::put_attrs_batch`, `write_batch_rows`, the `BatchRolledBack` and `BatchTorn` faults),
`host/src/wasm_exec.rs` (`persist_atomic`), `host/src/tests/fs_batch_rollback_tests.rs`,
`host/src/tests/fs_batch_commit_tests.rs`, `scripts/cas-test.sh`, ADR-0046, ADR-0050, ADR-0161 D9 and D21, restactd#1793.
