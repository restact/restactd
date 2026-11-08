---
status: accepted
summary: >-
  Guest-driven WASI calls are bounded before the host allocates for them. wasi:random returns at
  most 64 KiB per call; a verb store holds at most 10,000 live component handles; a stream write
  above 64 KiB, a blocking write above 4096 bytes and a poll list above 10,000 pollables are
  refused before the list is lifted. Every breach traps. Defaults; #1235 makes them settings.
---
# ADR-0154 - Bound guest-driven WASI allocations (restactd#1068, restactd#1094)

Accepted 2026-11-08 by Chris Byrd, who confirmed these values as defaults and ruled that each cap becomes a
setting (restactd#1235). Implemented in PR #1182.
Extends the per-verb limits of [ADR-0003](0003-untrusted-upload-trust-model.md) and
[ADR-0022](0022-review-hardening-decisions.md); the memory cap itself is unchanged. No `wit/` change.

## Context

A verb's linear memory, tables and fuel are metered, but several WASI calls make the host allocate
before any of that sees the request. `get-random-bytes` builds the whole list in host memory, a
guest can create resource handles without dropping them, and a stream write or a `poll` list is
lifted into a host `Vec` before the stock code checks its length. The per-store memory limiter never
sees these, so a hostile upload could make the host allocate far more than its configured memory cap.

## Decision

Each cap is checked before the allocation and a breach is a trap, not a WASI error value, so the
verb fails as any other trapping guest rather than learning a limit to
probe. The values below are the defaults. In this PR they are constants beside `MAX_TABLE_ELEMENTS`;
restactd#1235 makes each one, and the table-element cap, a `RESTACT_*` setting with that default.

| Surface | Cap | Where |
|---|---|---|
| `wasi:random` `get-random-bytes`, `get-insecure-random-bytes` | 64 KiB per call | `max_random_size` on the verb `WasiCtx` (`clocks.rs`, `MAX_RANDOM_BYTES_PER_CALL`) |
| Live component handles per verb store | 10,000, the runtime's own included | `Store::set_max_component_handles` and `ResourceTable` capacity in `instantiate_and_call` (`MAX_LIVE_HANDLES_PER_STORE`) |
| `output-stream.write` | 64 KiB, the permit `check-write` advertises | shadowed in `clamp_output_stream_writes` (`MAX_OUTPUT_STREAM_WRITE_BYTES`) |
| `blocking-write-and-flush` | 4096 bytes, the WASI-specified limit | same shadow (`MAX_BLOCKING_WRITE_BYTES`) |
| `wasi:io/poll.poll` list | 10,000 pollables | shadowed in `clamp_poll` |

Why these values: 64 KiB matches wasmtime-wasi's own read and permit size, and no verb needs more
entropy or a larger single write per call (a larger payload is written in chunks). 4096 is the
specification's number. 10,000 handles is far above what a verb uses and bounds the table to a few
hundred KiB. The poll list reuses the handle cap: borrowed pollables are not charged against the
store's handle count, and a list longer than the handles a store can hold could only repeat entries.

The stream and poll shadows replace the stock functions on the `wasmtime-wasi` interface version
the linker pins, so a wasmtime upgrade that moves the WASI version must move the literal; the tests
fail if it does not.

## Alternatives considered

- Return a WASI error for an over-size request. Rejected: a trap gives the verb nothing to adapt to,
  and the stock sink does not use the permit anyway.
- Fixed constants. Rejected: the operator should be able to tune every limit, so each cap becomes a
  setting whose default is the value here (restactd#1235).
- Rely on the per-store memory limiter. It does not see host-side lists, which is the defect.
- Clamp the random size silently. Rejected: a short read from an entropy call is a correctness hazard.

## Consequences

- A verb that asks `wasi:random` for more than 64 KiB, or writes or polls past the caps, now traps.
  Standard toolchains stay under every cap.
- Both executor backends enforce the caps; under process isolation the worker runs the same linker.
- The tests are in `host/src/wasi_alloc_tests.rs`: the random cap at and above the limit (secure and
  insecure), the handle cap below and above it and for component-defined resources, the poll cap
  (including a list of one borrow and nested lists), the output-stream write permit, and both caps
  under process isolation. The poll cell fails with the `poll` shadow removed.

## Channel reach

Host-internal. Discovery, the HTTP surface and the plugin cheat-sheets are unchanged.

## Residual risk

- Other `wasi` calls that allocate from guest-chosen sizes would need their own cap; none is known.
- 10,000 handles times a large per-handle host structure could still be sizeable; the caps bound
  counts, not bytes per handle, and fuel and memory limits bound the rest.

## References

- Issues restactd#1068, restactd#1094; PR #1182
- [ADR-0003](0003-untrusted-upload-trust-model.md), [ADR-0022](0022-review-hardening-decisions.md),
  [ADR-0082](0082-pinned-wasm-proposal-surface.md)
- `docs/concepts/capabilities-and-budgets.md`; `docs/architecture/subsystems/restact-execution-engine.md`
