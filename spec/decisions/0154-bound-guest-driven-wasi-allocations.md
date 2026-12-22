---
status: accepted
summary: >-
  Guest-driven WASI calls are bounded before the host allocates for them: wasi:random per call,
  live component handles per verb store, stream and blocking writes, and poll lists. Every breach
  traps. Each cap, and the table-element cap, is a RESTACT_* setting; the defaults are 64 KiB,
  10,000, 64 KiB, 4096 bytes and 10,000.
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
probe. Each cap, and the table-element cap, is a `RESTACT_*` setting parsed once at boot (restactd#1235); the
values below are the defaults. A set but unusable value refuses boot, and an isolation worker is handed the
resolved values by its parent.

| Surface | Cap | Where |
|---|---|---|
| `wasi:random` `get-random-bytes`, `get-insecure-random-bytes` | 64 KiB per call | `max_random_size` on the verb `WasiCtx` (`clocks.rs`; `RESTACT_WASI_MAX_RANDOM_BYTES`) |
| Live component handles per verb store | 10,000, the runtime's own included | `Store::set_max_component_handles` and `ResourceTable` capacity in `instantiate_and_call` (`RESTACT_WASI_MAX_HANDLES`) |
| `output-stream.write` | 64 KiB, the permit `check-write` advertises | shadowed in `clamp_output_stream_writes` (`RESTACT_WASI_MAX_STREAM_WRITE_BYTES`, at most 65536) |
| `blocking-write-and-flush` | 4096 bytes, the WASI-specified limit | same shadow (`RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES`, at most 4096) |
| `wasi:io/poll.poll` list | 10,000 pollables | shadowed in `clamp_poll` (`RESTACT_WASI_MAX_POLL_LIST`) |

Why these values: 64 KiB matches wasmtime-wasi's own read and permit size, and no verb needs more
entropy or a larger single write per call (a larger payload is written in chunks). 4096 is the
specification's number. 10,000 handles is far above what a verb uses and bounds the table to a few
hundred KiB. The poll list has its own setting, defaulting to the handle default: each borrowed pollable
counts against the store's handle count only as it is lifted, after the stock lift has reserved the whole
list, so the length check is what bounds that reservation. The
table-element cap defaults to 100,000 and also sizes the pooling allocator's table slots; a component
whose tables together exceed it fails to instantiate, so a value below what the
JavaScript and Python runners declare (about 770 and 1,020 elements in all, measured) fails every call in that tier.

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
- Both executor backends enforce the caps; under process isolation the parent hands the worker all six
  resolved values and a worker missing one refuses to start.
- `check-write` is shadowed so the advertised permit equals the stream-write setting; `write-zeroes`,
  `splice` and their blocking forms are held to the same settings as their byte-list siblings.
- The tests are in `host/src/tests/wasi_alloc_tests.rs`: the random cap at and above the limit (secure and
  insecure), the handle cap below and above it and for component-defined resources, the poll cap
  (including a list of one borrow and nested lists), the output-stream write permit, and both caps
  under process isolation (all six values, and a worker missing one refusing to start). The poll cell fails with the `poll` shadow removed.

## Channel reach

Host-internal apart from the six settings, which are documented in the configuration reference and the
config cheat-sheet. Discovery and the HTTP surface are unchanged.

## Residual risk

- Other `wasi` calls that allocate from guest-chosen sizes would need their own cap; none is known.
- 10,000 handles times a large per-handle host structure could still be sizeable; the caps bound
  counts, not bytes per handle, and fuel and memory limits bound the rest.

## References

- Issues restactd#1068, restactd#1094; PR #1182
- [ADR-0003](0003-untrusted-upload-trust-model.md), [ADR-0022](0022-review-hardening-decisions.md),
  [ADR-0082](0082-pinned-wasm-proposal-surface.md)
- `docs/concepts/capabilities-and-budgets.md`; `docs/architecture/subsystems/restact-execution-engine.md`
