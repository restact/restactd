# Observability overhead — ADR-0100 B.6

Informational measurements only (ADR-0015 precedent: budgets are reported, not gated). Recipe:
`scripts/perf/stderr-overhead.sh` — release-built `restact-host`, ephemeral port,
`RESTACT_ACCESS_LOG=1` + `RESTACT_ACCESS_LOG_INVOCATIONS=1`, one deployed `text/javascript` action
verb that calls `log("host.log")` once, N=2000 sequential invocations over one kept-alive `curl`
connection, three runs, median reported. See the script's own header comment for why both
`RESTACT_ACCESS_LOG*` knobs are set and why the `[guest …]` line count is reported separately from
the `access …` line count (ADR-0100 D6's guest-log rate limiter, not a bug).

Stderr goes to a file under `${TMPDIR:-/tmp}` (a `mktemp` path) — on a typical Linux box that is
tmpfs, so "includes the write" below means a write at memory speed, not disk speed; a box where
`$TMPDIR` is disk-backed would see a different (likely slower) number for the same recipe.

Two span-volume measurements (Rust tests, `--nocapture`, sanity-only assertions — never an
exact-count regression pin at this stage):
- `wasm_exec::data::tests::b6_step0_span_volume_secret_mount_delete_by_owner`
- `spans_tests::b6_step0_span_volume_get_v1_listing_of_fifty_objects`

Reproduce both counts with: `cargo test -p restact-host --lib b6_step0_span_volume -- --nocapture`

## Before B.6 conversion (2026-09-22, restact main b882f77 + this worktree's B.6 step 0 commits)

**Box:** 8 logical CPUs (`nproc`), Intel(R) Core(TM) i7-7700T CPU @ 2.90GHz. 1-minute load average
at run time: 1.74 (measured just before the run below; the box is shared with other work, so this
is a noisy-neighbor environment, not a dedicated benchmark host — treat the numbers as
directional, not a hard floor).

**`stderr-overhead.sh --n 2000 --runs 3`:**

| run | wall time | invocations/s |
|---|---|---|
| 1 | 3.009713s | 664.5 |
| 2 | 3.281537s | 609.5 |
| 3 | 3.265389s | 612.5 |
| **median** | **3.265389s** | **612.5** |

Stderr sanity check over the three runs (6000 invocations total): 6255 lines total, 6000
`access …` lines (exactly `N * RUNS` — the one call site that goes through `tracing` today, the
write this measurement is really about) and 249 `[guest …]` lines (throttled well below `N * RUNS`
by `RESTACT_GUEST_LOG_CEILING_PER_SEC`/`RESTACT_GUEST_LOG_RATE_PER_SEC`/`RESTACT_GUEST_LOG_BURST`,
ADR-0100 D6 — expected, not a defect).

**Span-volume measurements:**
- Secrets-mount delete by the owner (one successful call): **2** `restact.policy{decision=allow}`
  spans (the mediated pre-check in `secret_mount_delete` + `object_delete`'s own gate on the
  underlying reference).
- `GET /v1` listing of 50 objects: **50** `restact.policy` spans (one per scanned row,
  `query_objects_capped`'s `read_object_from_attrs`, `host/src/wasm_exec/data.rs`).

## After B.6 conversion (last cluster)

Filled in at cluster 7b close-out (2026-09-24, restact-obs-c7b worktree, HEAD after the c7b
close-out commits) — every `eprintln!` site this recipe's write path touches has now converted to
`tracing` (the `access …` line was already converted before B.6; this cluster converts the rest of
the crate, but this recipe's own two call sites — `access …` and the guest `[guest … log …]`
line — were both already `tracing` events before 7b, so this is a same-mechanism, not a
first-conversion, re-measurement).

**Box:** same box as the "before" row, 8 logical CPUs (`nproc`), Intel(R) Core(TM) i7-7700T CPU @
2.90GHz — still shared with other work. Two attempts were made, both gated on the brief's own
"1-minute load below 2" bar via a bounded poll before starting:

- **First attempt:** load was 1.84 immediately before invoking the script, but the script's own
  `cargo build --release` step (a full rebuild, triggered by this close-out's own doc-comment
  edits to `quota.rs`/`facade.rs`) took 8m47s, during which the shared box's load climbed back into
  the 7-14 range by the time the timed curl loop actually ran — an invalid comparison against the
  "before" row's load-1.74-throughout condition, so its numbers (median 4.575396s, 437.1
  inv/s) are **discarded**, not reported as the result.
- **Second attempt (reported below):** re-ran immediately after, with the release binary already
  built (`Finished ... in 0.27s` — no rebuild), so the whole measurement window sat inside one
  low-load moment. 1-minute load 1.44 immediately before the run, 1.11 immediately after —
  comparable to the "before" row's 1.74.

**`stderr-overhead.sh --n 2000 --runs 3`:**

| run | wall time | invocations/s |
|---|---|---|
| 1 | 2.147616s | 931.3 |
| 2 | 2.271121s | 880.6 |
| 3 | 2.233214s | 895.6 |
| **median** | **2.233214s** | **895.6** |

Stderr sanity check over the three runs (6000 invocations total): 6193 lines total, 6000
`access …` lines (exactly `N * RUNS`, per-run-verified) and 187 `[guest …]` lines (throttled, same
mechanism as the "before" row — ADR-0100 D6, expected).

**Reading this against the "before" row:** the median wall time dropped (3.265389s -> 2.233214s;
612.5 -> 895.6 inv/s). This is **not** attributed to the B.6 conversion itself — this recipe's own
write path (the `access …` line) was `tracing`-based in BOTH rows; cluster 7b converted diagnostics
*outside* this recipe's hot path, which have no reason to speed up an unrelated request loop. The
more likely explanation is the same one the "before" row's own caveat names: a noisy-neighbor
shared box, not a dedicated benchmark host — the two runs differ in ambient contention (both
gated at 1-minute load a bit under 2, but 5- and 15-minute load differ: 4.98/8.54 here vs.
unrecorded for "before"). Treat both rows as directional, per the doc's own opening line, not as a
regression/improvement claim either way.

**Span-volume measurements (re-run, unchanged from "before" — expected, since neither call site is
in this recipe's write path):**
- Secrets-mount delete by the owner: **2** `restact.policy{decision=allow}` spans.
- `GET /v1` listing of 50 objects: **50** `restact.policy` spans.
