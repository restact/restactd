---
status: accepted
amends: [19, 46, 50, 161, 180]
summary: >-
  Under process isolation a worker asks the parent for a commit grant before its batched write. The parent grants it only
  before the kill deadline and with a full grace left, and moves the deadline to now plus 5 s, capped at the original plus
  10 s. No grant, or any channel fault, discards the batch as a known failure.
---
# ADR-0185 — A commit grant before an isolated worker's batched write

**Status.** Accepted 2026-11-24: Chris Byrd chose options O3 and O4 of restactd#1793 as two PRs and approved a new ADR amending ADR-0046, ADR-0161 (D9, D21), ADR-0050, ADR-0019 and ADR-0180 for exactly this scope. **Date:** 2026-11-24 · **Amends:** ADR-0019 (the worker's hard wall-clock deadline), ADR-0046 (the crash residual on the filesystem store), ADR-0050 (the batch commit), ADR-0161 (D9, D21), ADR-0180 (D4, "any other frame type exits the worker", and its forged-frame consequences) · **Feature token:** none · **Driven by:** restactd#1793 · **Relates to:** restactd#229, ADR-0178. ADR-0184 puts a filesystem batch back when a write in it fails.

**No draft, `wit/`, x-restact schema, registry or discovery change, and no new variable.** No request or response changes shape or status.

## Context

At `atomic-invocation` a verb's whole write set commits in one `put_attrs_batch` after the verb returns (ADR-0046). On the filesystem store that call writes one file per key, so a process killed between its first and last write leaves a subset on disk. Under `RESTACT_ISOLATION=process` the parent kills a worker at spawn time plus `RESTACT_WORKER_TIMEOUT_MS`, and a worker stops running wasm a little earlier so its run is still metered. That leaves the commit as the only thing running in the margin. A slow disk, or a caller that returns just before the wasm deadline, puts the batch across the kill and tears it, which is the case ADR-0161 D21 says cannot happen.

The caller controls when the verb returns and which paths it names, so the tear can be steered. It never grants authority: every key passed its write check under its lock before the batch, so the subset that lands was allowed. What breaks is a cross-object invariant a verb author built on the advertised level.

## Decisions

- **D1 — The worker asks before it writes.** In `persist_atomic`, just before `put_attrs_batch` and only for a non-empty batch, the worker sends a `commit` frame (type byte 4, worker to parent, empty payload; a payload is refused from the header) and waits for one `answer` frame of exactly one byte: 1 is a grant, 0 a refusal as late. Only host code sends it; guest code cannot write frames.
- **D2 — The parent grants only when a full grace is left.** On the exchange thread that decides the kill, a request at or past the kill deadline is refused. Otherwise the deadline moves to `min(now + COMMIT_GRACE, original + COMMIT_GRACE_CAP)` and the request is granted only if at least the grace remains after the move, so a request near the cap is refused, never given a sliver. `COMMIT_GRACE` is 5 s and `COMMIT_GRACE_CAP` is 10 s past the original deadline (the kill timeout plus twice the grace). Both are constants in `frames.rs`, with no variable. Repeated requests are allowed, since each composed frame or hook commits on its own, but none passes the cap. A refusal is answered best effort and ends the exchange as a deadline.
- **D3 — No grant means no write.** A refusal, a closed channel, no answer within the grace, an answer that is not one byte, or a failed write of the request all discard the batch before anything is written. That is a known failure, so `persist_atomic` does not mark the outcome unknown.
- **D4 — A failed request breaks the exchange.** After the `commit` frame is written, any error (a wait that expires, a poll or read error, a malformed answer) marks the worker's channel broken: later requests and queries fail without reading, so a late grant byte cannot be taken for the answer to another question. The final `reply` still writes. A clean refusal leaves the channel usable.
- **D5 — A bounded request count.** A worker may send 1024 `commit` requests per exchange. The 1025th is a protocol violation that kills the worker at once.
- **D6 — The overrun is logged.** When a worker is killed at its deadline while a grant is in force (the grant moved the deadline, or the kill falls within the grace and a second of it), the parent logs `worker-commit-overrun:` at error level on the worker target. A refusal clears the grant, so a later kill is not logged as an overrun. The unknown-outcome classification of a kill is unchanged: the caller still gets a `504` and cannot tell whether the writes landed, but a commit that began inside a grant finishes unless the disk stalls past the cap.
- **D7 — Every kill site reads the moved deadline.** The post-reply wait for exit and the wait after a worker closes stdout use the moved deadline. The request write and the artifact answers keep the original, since neither can follow a commit. Protocol faults still kill at once.

## Alternatives considered

- **A commit notice with no answer.** The worker writes after sending it, so a parent that has already decided to kill still kills mid-write. Rejected: the grant must be a decision the parent can refuse.
- **Refuse to start the batch when less than a reserve remains.** It bounds the start, not the duration, so a slow disk still tears. Rejected as the only fix.
- **An environment variable for the grace.** One more tunable on a security margin; the cap is what bounds a compromised worker. Rejected.
- **A journal that makes the batch crash-atomic** (restactd#229). The complete fix and still open; this decision covers only the kills the running host chooses to make.

## Consequences

- A worker is killed at most 10 s past its configured timeout, and only while a granted commit is writing. `RESTACT_WORKER_TIMEOUT_MS` is no longer the exact kill time.
- Each isolated atomic commit costs one pipe round trip.
- A compromised worker gains at most 10 s of life per exchange, and only by sending a frame the host itself sends. It can forge a `commit` frame, which ends its own exchange if refused.
- The worker's channel is always open, so the notice and the reply share one locked writer.
- ADR-0180 D4: a `commit` frame is now an accepted worker-to-parent type beyond the query and the reply; any other type still exits the worker.

## Channel reach

Host-internal and neutral to every channel, per ADR-0052. The HTTP API, discovery, error codes, the `restact` client, the `restact mcp` bridge, the SDK and the plugins see no change. The one operator-visible effect is the kill timing noted in the `RESTACT_WORKER_TIMEOUT_MS` row of the configuration reference.

## Residual risk

- **A host crash or power loss mid-batch** still leaves a subset of the per-key files on the filesystem store. Tracked by restactd#229 (ADR-0046).
- **A disk stalled past the cap.** A grant bounds the wait at 10 s past the original deadline; a write that outlasts it is killed and can tear. ADR-0184's rollback runs only on an error the worker sees, so a killed batch keeps the rows it wrote, and the shadow files that held the old rows stay in `state/` until the next boot sweep removes them.
- **The outer request deadline** can still answer `504` for a commit that completes, which is all or nothing but unknown to the caller (ADR-0161 D21).

## References

restactd#1793, #229. ADR-0019, ADR-0046, ADR-0050, ADR-0052, ADR-0161 (D9, D21), ADR-0178, ADR-0180, ADR-0184.
