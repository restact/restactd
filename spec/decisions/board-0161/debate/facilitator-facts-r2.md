# Facilitator fact-check before round 2 (2026-11-10)

Round 1 disagreed on what the code does. These facts settle that disagreement. They are not a motion. I checked them in source at main 2782b37e+.

## F-r2-1. The blob-storage meter (`host/src/quota.rs`)
- **It meters bytes written, and nothing ever subtracts from it.**
  - `debit_storage(principal, bytes)` (quota.rs:633) adds to an in-process, per-node tally, and only when `RESTACT_QUOTA_STORAGE_BYTES` is set.
  - No function subtracts from it. Deleting or overwriting a blob credits nothing.
  - The tally clears only at a restart or on `reset()`, the operator reset (quota.rs:642).
- **It does not measure stored state.** It is the bytes this principal has written on this node since boot. It is not "the bytes this principal holds now".
- **Who it charges.**
  - On the verb path (wasm_exec.rs:2603-2633), it charges the **frame principal**, which is the owner for a `runs-as=owner` verb. The quota is checked before the write, and the bytes are debited after it.
  - On the data plane (data_plane.rs:323), it charges the caller's tenant.
- **Under process isolation with the cap set,** verb blob writes are refused with `unavailable`, because the worker cannot meter them (wasm_exec.rs:2608).
- **The object-count meter is separate.** It follows `$owner` (ADR-0129) and does have a decrement path. Nobody proposes moving it.

**What this means for D-1.**
- Because nothing is ever credited, moving the blob-bytes debit to the cost account cannot make the ledger drift.
- Under either option, the debit's principal is the only thing that changes. No stored state moves.
- Whether the delivery frame's principal is `anonymous` or the cost account depends on how D20 and D22 resolve. Under Option B, the bytes count against whoever the frame principal is.

## F-r2-2. Already done (correction 2026-11-10: #1306 is approved as PR #1312, not yet on main)
These no longer need debate as plans:
- **#1306, the Idempotency-Key claim lifetime:** the claim is now owned by the blocking closure. Round 4 is in review.
- **T4a's `//` refusal:** de8ba7fa and 84b63cca on feat/975-t3.
