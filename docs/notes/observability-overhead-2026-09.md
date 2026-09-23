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

_(pending — filled in once the final B.6 cluster lands and every `eprintln!` site this recipe
touches has converted to `tracing`)_
