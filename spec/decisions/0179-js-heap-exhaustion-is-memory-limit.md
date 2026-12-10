---
status: accepted
amends: [24, 171]
summary: >-
  A JS verb that exhausts the runner's heap answers 507 memory-limit, not 422. A counting allocator records the first
  refusal; any refusal makes the call memory-limit whatever it returned, and the engine stops at the next poll, native
  return and handler entry. An opcode that ignores a refusal runs straight-line bytecode only: no call, loop or handler.
  Python stays 422.
---
# ADR-0179 — JS heap exhaustion is `memory-limit`

**Status.** Accepted 2026-11-17, a coordinator design for restactd#1239, within the maintainers' standing approval
of the scope of that issue. Reversing ADR-0171 D4 is the move D4 itself names. **Amends:** ADR-0024 (the runner's error mapping) and ADR-0171 (D4, the
"Mapping capped exhaustion" alternative, D9's "at the maximum" bullet, and the last Residual-risk bullet).
**Feature token:** none. **Amended 2026-12-09** (D3, D4, D5, D6, D8 and D9) by Chris Byrd's ruling of 2026-12-08 on restactd#2035,
the re-vendor onto rquickjs 0.15, which takes upstream's uncatchable out of memory error and adds a stop after the first
refusal; D5 and D9 again the same day by his ruling that a script-built `InternalError` ends the call as `script-error` wherever it
is raised, and by the stop sites of the long string comparison. **Driven by:** the draft's Resource Limits section giving a verb that exceeds its memory
limit `507`, while a JavaScript verb that exhausted its heap got `422` `script-error`. **No `wit/`, x-restact schema,
registry, draft or discovery change.**

## Context

The runner builds one QuickJS runtime per call with a 24 MiB heap, or a lower cap from the frame (ADR-0171).
Exhausting it threw an `InternalError: out of memory` inside the script, which ended as `script-error` (`422`). A
caller reading the draft expects `507` `memory-limit` for a verb that ran out of memory. ADR-0171 D4 kept `422`
so the code would not depend on whether a cap was sent, and named this issue as the way to move both bands
together.

QuickJS cannot say afterwards that a refusal happened. It checks its `malloc_limit` in front of any allocator,
and `JS_ThrowOutOfMemory` clears its own out-of-memory flag as it throws. The `memory-limit` of a script and the
`out of memory` of a script that throws the same words look identical from outside, so matching the message is
not an option: the script writes it.

## Decisions

- **D1 — Exhaustion answers `507` `memory-limit`, with a fixed message.** The runner returns the code
  `memory-limit` and the message `script heap limit exceeded` when its own heap count reached the cap, or the
  host's `memory limit exceeded` when the linear memory under it could not grow. The script's own message is
  dropped, so no script-written text rides on an attested code (ADR-0147). The host already trusts
  `memory-limit` from a script frame and maps it to `507`, so no host code changes. The same tail serves HTTP
  mode (`0x03`).
- **D2 — A counting allocator replaces QuickJS's `set_memory_limit`.** `examples/js-runner/src/heap.rs` wraps
  rquickjs's `RustAllocator`. It charges each block's size rounded up to 8 bytes plus an 8-byte header, as
  QuickJS's own accounting does, so native and wasm builds agree, and it refuses (returns null) when the count
  would pass the heap. A refused `realloc` keeps the old block; a shrink always passes; `calloc` refuses a size
  product that overflows instead of reaching the panic in `RustAllocator`; a free refunds, saturating at zero.
  `malloc_limit` stays at QuickJS's unset 0, which a native test pins. The call's first refusal goes into a
  record shared with `run_mode`: `Cap` when the count reached the heap, `Backing` when the allocator under it
  returned null. The record lasts the runtime's life and JavaScript cannot reach it.
- **D3 — The cap is armed after the runtime exists.** rquickjs (0.14.0 and 0.15.0 alike) dereferences the new runtime's pointer
  before it checks it for null, so a refusal of the runtime's own first block at a tiny cap is a segfault, not an
  error. The allocator starts unarmed and `new_runtime` arms the cap once `Runtime::new_with_alloc` returns.
  The ADR-0171 floor of 1 MiB keeps the case from arising in a well-formed frame; the deferral keeps a
  hand-built tiny cap an `internal` answer instead of a crash.
- **D4 — Precedence.** `cpu-budget` (the tick cap tripped) wins, then a stack overflow (ADR-0186), then
  `memory-limit` when the heap refused any allocation during the call, whatever the call returned or threw: a value,
  a `script-error`, a host error, or a tag the script forged. The order is fixed (a trip, then an overflow, then a refusal), whichever happened first.
  A script's own typed `memory-limit` tag is unminted and stays `invalid-input` when no refusal happened, and ADR-0147's
  gate is unchanged. A result too large to convert (a 12 MiB string of wide characters) fails after a refusal, so it
  converts too. Validate mode ignores the record: a source too large to compile in the cap is still a
  `syntax-error` (ADR-0171 D5).
- **D5 — The false `507` is accepted, and a recovered refusal is `507` too.** A script that catches a refusal and
  returns normally gets `memory-limit`, where it once got its result:
  the engine stops the script at the refusal (D9), so what it returns after is not read. An allocation the engine itself
  ignores (an optional table resize near the cap) ends the call the same way, so a call that never failed in script can
  answer `507` once its heap sits within a few allocations of the cap. A call that met no refused allocation never gets
  it. The answer is true of the call, not of the line that threw.
- **D6 — `s += s` is not a refusal.** Ropes let a doubling string pass QuickJS's maximum string length before
  anything is allocated, so it throws `InternalError: string too long`, which a script cannot catch (D9), and stays `422`. A string bomb that
  exhausts the heap keeps distinct strings.
- **D7 — Python stays `422`.** monty's soft cap raises `MemoryError`, uncatchable by the script, but the public
  error gives it the same type as a raised `MemoryError(...)`, and the tracker keeps no record. Mapping the type
  would attest a code the script chose. The Python runner keeps `422` `script-error` `MemoryError` at its 24 MiB
  soft cap and gives `507` when a lower `mem_mb` binds first. This changes when monty exposes a resource-limit
  outcome on its error (pydantic/monty#585, tracked in restactd#1633).
- **D8 — Trusted computing base.** One `unsafe impl Allocator` of about 70 lines forwards to `RustAllocator`,
  and about 15 lines of `lib.rs` change. No crate or feature is added. D9 adds a C patch to the vendored engine
  (ADR-0182) and one read-only FFI declaration, `JS_HasHeapRefused`. A review checks two rules: every refusal returns
  null, and a refused `realloc` leaves the old block valid.
- **D9 — The engine stops the script at a refusal.** QuickJS 0.15 makes its out of memory error and every
  `InternalError` uncatchable, but the Promise constructor, a thenable lookup and a few other builtins take any
  exception and let the script run on in the state the failed allocation left. The vendored engine (ADR-0182, patches
  0102 and 0103) keeps a flag, set where an allocation is refused and by no script. Once it is set, the
  engine ends the call at the next poll (whether or not the embedder's interrupt handler asks), when a native call
  returns (what a builtin took is dropped for the uncatchable error), and at the entry of any catch or finally handler.
  The flag only adds stops, so no deadline becomes catchable. The engine ends every call after a refusal itself, so
  the runner's backstop counts the handler calls after a stack overflow but not after a refusal. When the error object itself cannot be allocated, the
  engine throws an out of memory error made at context creation, never `null`. The runner reads the flag beside the
  allocator's record, which names the cause. A script can build an uncatchable error with `throw new InternalError()`;
  its own catch, finally and disposal are skipped, and the call ends `script-error` wherever the error is raised: in a `catch` or
  `finally`, and inside every builtin that catches an error and goes on (the Promise constructor, `Promise.try` and the combinators, the
  thenable job, the async-from-sync iterator, a typed-array define, an iterator close, `using` and disposable-stack disposal,
  `import()` and an `Error.prepareStackTrace` hook; ADR-0182 patch 0104). No builtin turns an
  uncatchable error into a value, a rejection or a `false`, so no engine path hands the script a value after one. Approved by Chris
  Byrd, 2026-12-09, that a script-built `InternalError` ends the call as `script-error` wherever it is raised; only a heap refusal
  turns a returned value into `507`. The runner's own codes come from its trip, overflow and refusal flags, so a value shaped like an
  `InternalError` (a plain object, an `Error` with its prototype, `Reflect.construct(Error, [], InternalError)`, a Proxy around one, a
  subclass of `Error`, a primitive) stays an ordinary catchable error at every one of those sites.

  Two catching sites stay as they are, each for its own reason. `js_new_callsite_data` and `js_new_callsite_data2` clear only a refused
  allocation, after which the flag ends the script at the next poll. The module loader paths (`js_load_module_*`,
  `js_dynamic_import_job`, `js_evaluate_module`, `js_inner_module_evaluation`) are unreachable: `import()` only queues a job, the runner
  registers no loader and never runs the job queue, so a host that drains jobs or adds a loader has to review them. Approved by the
  coordinator, 2026-12-09 (no leftover swallow site). The runner keeps its own checks as a second line: every host import that takes
  an argument checks the handler's trip and the engine's flags after converting it and before acting, `run_mode` checks them before it
  reads the answer, and the engine's stop (`js_stop_script`, a backstop of 8 handler calls) remains for a handler added later.
  `__absorb` is a test-only native for the cells, and `host/tests/js_runner_absorber_guard.rs` proves the shipped runner lacks it.

  **The long string compare is one more flag-stop site** (the coordinator, 2026-12-09, on the strong-R2 ruling). A comparison returns
  no exception, so when the handler asks to stop, `js_poll_leaf` sets the flag a refusal sets, zeroes the poll counters and the
  comparison answers "different"; once the script is stopping, a comparison over 32 characters answers "different" at once. A branch
  on the answer stops before its target, but a callback that returns the comparison without branching (a `toJSON`, a getter, a handle)
  would carry it out of its frame to a native or to the runner, and from there into a host import or an HTTP handle's status. Two
  stop sites close that window (ADR-0182, Amendment of 2026-12-09, says why a check at `JS_CallInternal`'s return was not used): the
  compare opcodes' slow paths throw the uncatchable error instead of pushing their result, and the runner's import and answer backstop
  ends a stopped call with its own code (`cpu-budget` or `memory-limit`) before any host call, response setter or answer read. A
  handle's return is read into plain values first, then checked, then acted on, so no script runs after the check. The backstop also
  covers a refusal an opcode ignores, which has no compare to throw from. Imports with no argument carry no check: after a stop every
  call ends at its entry. `JS_HasHeapRefused` is true after such a stop too, and the runner reads its trip first, so the answer is
  `cpu-budget`.

  What remains. After a refusal the engine stops at the next poll, on return from the native call, and at the entry of
  any handler, a finally entered on a normal completion included (`OP_gosub`). When an opcode itself ignores a refused
  allocation, the straight-line bytecode up to the next of those points can still run, but it can make no call, run no
  loop and enter no handler, and the answer is `507`. The opcode-level sites are `js_function_set_properties` (the
  length and name of a new function), `js_closure` (its prototype), `js_op_define_class` (the length of a class
  constructor), `build_for_in_iterator` (the keys of a for-in enumerator), `js_dynamic_import` (the job enqueue of
  `import()`) and `reset_weak_ref`, which drops the `FinalizationRegistry` cleanup job when `js_enqueue_job` fails,
  on purpose, since freeing a registered target (`tg[i] = null`) must not throw. The atom hash and the shape hash grow
  before the atom or shape exists, and `delete_property` fails when its compaction is refused (reached by `delete` and
  by `set_array_length` truncating a non-fast array), and so does `JS_ToObject` when the define of a String wrapper's
  length is refused (a `delete` on a string primitive), so each of those fails the opcode that asked for it (cells in
  `refusal_backstop_tests.rs` and `memlimit-asan.c`). Every site inside a native call ends at the native's return,
  by one mechanism: `js_stopped_result` drops any native's result at `JS_CallInternal` and
  `JS_CallConstructorInternal` once the flag is set. Examples are the job enqueues of `fulfill_or_reject_promise` and
  `perform_promise_then`, `map_hash_resize` in `map_add_record`, the shrink in `string_buffer_end`,
  `js_function_bind`, `js_create_desc`, the `Number`, `Boolean`, `String` and `Date` constructors,
  `JS_JSONStringify` and `js_proxy_revocable`; the list is not closed.

## Alternatives considered

- **A host-side conversion**, where the host turns a runner `script-error` into `507` when `oom` is set.
  Rejected: wherever the limiter's `oom` fires under a JavaScript verb the runner already answers
  `memory-limit`, and under Python it never fires at the soft cap. Its only own case is a runner built before
  this change under a `mem_mb` below about 24 MiB, which has no deployment. It would also hide a runner that
  stopped recording behind restactd's limiter while an embedder without a limiter regressed, and it would
  rewrite a compiled verb's own `script-error`.
- **A sticky out-of-memory flag patched into QuickJS, in place of the counting allocator.** Rejected for the count: it
  keeps QuickJS's accounting but adds an accessor over the raw runtime pointer, more `unsafe` in two languages. D9 adds
  the flag for the stop, which the allocator's record alone cannot give.
- **Reading `JS_ComputeMemoryUsage` when the error is caught.** Rejected: the frames that held the memory are
  freed by then.
- **Matching `out of memory` in the message.** Rejected: a script can throw it.
- **Mapping `ExcType::MemoryError` for Python.** Rejected: the runner would attest a code the script chose, and
  a catch-and-marker wrapper fails because the real error is uncatchable and the script can call the marker.

## Consequences

- A JavaScript verb that exhausts the heap, default or capped, gets `507` `memory-limit`. Both bands move together,
  so ADR-0171's one rule holds. A script that catches the failure and recovers gets `507` as well (D5).
- The heap cap is slightly stricter than before, since the count includes block headers and the arena's slabs. A
  test pins the heap at 24 MiB and 8 MiB within the same ranges, and the 1 MiB floor and ADR-0171 D9's measured
  inputs still pass.
- An embedder re-pins the runner to get the code; the runner's hash changes. restactd gets it for verbs deployed
  after the new runner.
- Conformance gains `CORE/LIM-05` (Should; skipped without a JavaScript tier): a script that retains distinct
  1 MiB strings under `mem_mb=16` answers `507` `memory-limit`. It is a Should because the draft names the memory
  limit but not a script engine's heap; a Must needs a draft sentence.

## Channel reach

HTTP API: `422` becomes `507` for JS heap exhaustion. The `restact mcp` bridge relays the code unchanged.
Discovery and the OpenAPI document are unchanged. The JavaScript guide, the language-tier page, the
troubleshooting `507` row, the runner README and two plugin cheat-sheets carry the new rule.

## Residual risk

- A runner-minted `memory-limit`, like a runner-minted `cpu-budget`, shares two gaps outside this change: a
  refused setter can beat it where ADR-0161 says the limit wins, and telemetry counts it as a verb error
  (restactd#1634).
- The Python runner still answers `422` at its soft cap (D7).
- The false `507` and the recovered `507` of D5.
- A refusal the engine ignores still ends the call (D9), so the heap a verb may use is a little below the cap in
  practice, by the few allocations an opcode ignores (D9).

## References

ADR-0024 (the runner), ADR-0147 (attested codes), ADR-0161 (HTTP mode), ADR-0171 (the heap cap and D4).
