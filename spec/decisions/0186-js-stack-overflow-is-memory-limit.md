---
status: accepted
amends: [24, 179, 182]
summary: >-
  A guest stack overflow in a JS verb is uncatchable and ends the call with 507 memory-limit on restactd.
  The vendored QuickJS keeps its stack check on wasm32 with a 192 KiB limit, raises the overflow uncatchable
  before its backtrace, and sets a sticky runtime flag the runner reads, so a builtin that swallows the error
  cannot let the call return. The Python tier is unchanged.
---
# ADR-0186 — A JS stack overflow is uncatchable and ends with `memory-limit`

**Status.** Accepted 2026-11-24 by Nathan Byrd (maintainer), who made the ruling for restactd#1812: a guest stack
overflow in a JavaScript verb is uncatchable and ends the invocation with `memory-limit` on every embedder, the way
the interrupt ends a verb at its deadline. **Amends:** ADR-0024 (the runner's error mapping), ADR-0179 (the
`memory-limit` conditions and D4's precedence) and ADR-0182 (the patch series, and its uncatchable-error rule now
covering the overflow). **Feature token:** none. **Driven by:** restactd#1812.

**No draft, `wit/`, x-restact schema or registry change.** Status codes and discovery do not change; `507`
`memory-limit` already exists.

## Context

The runner set a stack size on its QuickJS runtime, but the vendored engine compiled its stack check out on WASI
(`update_stack_limit` took a "no limit" branch under `__wasi__`), so the setting did nothing. Runaway recursion
reached the embedder's native stack instead. Under Wasmtime that is a stack-exhaustion trap on the 1 MiB native
stack, which the host maps to `507`. Elsewhere the answer depends on the embedder's own native stack, which has not been measured. The runner's "best-effort stack cap" comment described a check that was not running.

Two engine behaviours shape the fix. A QuickJS overflow is an ordinary `RangeError`, so a script's `catch` runs
and the script continues on a nearly full stack. And, as ADR-0182 found for the interrupt, building the error's
backtrace runs script (`Error.prepareStackTrace`, `Error.stackTraceLimit` coercion), which would run at the worst
moment. Builtins that call into script and swallow what it throws (a Promise executor, a thenable lookup,
`Promise.try`) also ignore the engine's uncatchable flag, so an uncatchable error alone does not stop them from
resuming the script.

## Decisions

- **D1 — The stack check stays on for wasm32.** Patch 0033 removes the `__wasi__` "no limit" branch of
  `update_stack_limit`. The default stays 0 on WASI, so only the runner's explicit `JS_SetMaxStackSize` turns the
  check on. The frame address on wasm32 is an address in the shadow stack, which grows down; a stack top at or
  below the requested size means "no limit" instead of a wrapped limit above every address.
- **D2 — The overflow is uncatchable and builds no backtrace through script.** `JS_ThrowStackOverflow` makes the
  `RangeError` without a backtrace, marks it uncatchable, and only then builds the backtrace on the native path,
  the order patch 0002 gives `JS_ThrowInterrupted`. No `catch` or `finally` runs, and no `Error.prepareStackTrace`
  or `Error.stackTraceLimit` coercion runs while it is built or unwinds. All 22 call sites (interpreter calls, the
  parser, the bytecode reader, JSON, recursing builtins) raise it.
- **D3 — A sticky flag ends the call whatever the script returned.** The patch adds `JSRuntime.stack_overflowed`,
  set only in `JS_ThrowStackOverflow` and never cleared, and `JS_HasStackOverflowed(rt)`, defined in `quickjs.c`
  and in no header (a patch may not touch `quickjs.h`, so the runner declares it). The runner's interrupt handler
  stops the script at every poll once the flag is set, counting toward the backstop without setting `tripped`.
  After the call, `run_mode` answers `memory-limit` with the fixed detail `script stack limit exceeded` when the
  flag is set, even if the call returned `Ok`. The decision is the engine's flag, which a script cannot set, so
  a script's own `RangeError` with the same words stays an ordinary, catchable `script-error`. After a swallowing
  builtin catches the overflow, the engine holds its interrupt poll counter at zero (set in
  `JS_ThrowStackOverflow`, and kept there by `__js_poll_interrupts` and `js_regexp_charge`). `JS_CallInternal`
  polls before it dispatches a C function, so every call, host capability calls included, and every backward
  branch reaches the handler, which stops the script. After a swallow no call runs. Straight-line code with no
  call can still run until the next poll, but it has no way to make an effect visible: the result is replaced
  and the instance is discarded. The out-of-memory branch of the overflow throw is covered by the same counter.
  Overflow polls have their own backstop allowance (4096), separate from the trip's, because a swallowing
  builtin polls about 50 to 80 times while it unwinds; a script that keeps swallowing is stopped by it. Runner
  bridges pass the engine's pending exception through and never turn it into a catchable error (the
  `llm.complete` request read was the one that did).
- **D4 — Precedence.** Checked once after the call: `cpu-budget` (the tick cap tripped) wins over everything, then
  `memory-limit` from the overflow flag, then ADR-0179 D4's heap conversion. An overflow keeps its stack detail even if the script earlier
  caught a heap refusal, because the overflow is what ended the call. The fixed detail carries no script text
  (ADR-0147).
- **D5 — The limit is 192 KiB of the runner's shadow stack.** It must fire before Wasmtime's 1 MiB native stack
  so the answer does not depend on the host's native stack; embedders with a smaller native stack have not been
  measured. Measured on the real runner,
  with the limit at 192 KiB under both 1 MiB and 8 MiB of native stack, the maximum depth that returns normally is
  identical: 681 plain frames, 612 through a getter and 207 through `Array.prototype.map`. A 512 KiB limit does
  not work: Wasmtime's native stack traps first (per-frame shadow stack is about 288 bytes, native about 3 to 3.8
  times that). The tightest shape, getter recursion, keeps about 1.4x margin (612 frames against 859 where the
  native stack would give out). Host cells pin the depths at the default 1 MiB and at 8 MiB and the
  default-ceiling case; they are re-run on a Wasmtime or compiler upgrade, bisecting the maximum depth under 1
  MiB against 8 MiB, which must match.
- **D6 — Native parsers are the exception.** `JSON.parse` uses 16 bytes of shadow stack per nesting level but
  about 200 bytes of native stack, so under Wasmtime's 1 MiB the host's trap fires first at about 5,000 levels. The
  answer is still `507` `memory-limit` (the host's out-of-memory mapping), through the runner on larger native
  stacks. Flipping it needs a limit under 80 KiB, which would break ordinary recursion.
  The source parser behaves the same way at deploy: a 100,000-level nesting reaches the host's trap during
  validation, which the host answers `422` `invalid-source`, the same as the engine's own `syntax-error`.
  *(Amended 2026-12-22, restactd#2250, approved by Chris Byrd, 2026-12-22.)* When the runner's own limit fires while parsing, its code is `memory-limit`
  with D3's fixed detail, as in a run; the host's answer stays `422` `invalid-source`.
- **D7 — Two upstream tests are restated, not skipped.** quickjs-ng's `api-test` (`async_call_stack_overflow`)
  and `tests/bug904.js` assert a catchable overflow. `examples/js-runner/quickjs/tests/upstream-overrides/` holds
  a patch, applied by `scripts/quickjs-upstream-test.sh` after the series, that asserts the new rule instead (the
  job ends with the uncatchable error, the catch never ran, the flag is set; bug904 becomes a negative
  `RangeError` test). A regression shows as a failure, which the reverted-override run confirms. The override is
  outside the tree `quickjs-vendor.sh --check` compares.
- **D8 — The differential's cost exceptions are layout noise.** `make quickjs-differential` compares the patched
  and pristine runners' fuel per corpus row against a 2% budget. The result corpus agrees on both. A few cost rows
  moved: against the base commit's runner 81 of 507 rows changed by small amounts in both directions (for example
  `map_has_int` -4.5% and `string_repeat/16` -1.5%, none in a path the patch touches), and the rows that exceed the
  budget changed again between runs as the runner source changed (`ta_set_same_type` +2.17% then -0.47%; `ta_copywithin`
  +2.28%, `ab_resize` +2.36%, `map_has_short_keys` +4.06%). The controls stay within 0.001%. Separating the two (the series without patch 0033 against the full series, same runner source), every excepted
  row has identical fuel with and without 0033: the patch alone moves none of them, and the moved figures come from
  the runner source's layout. They are named
  exceptions with the measured figures, the precedent of `ab_resize`. For the unpatched engine the script appends a
  stub for `JS_HasStackOverflowed` that returns false. Christopher Byrd approved three limit changes on 2026-11-24, recorded in ADR-0182's Approval section:
  `map_has_short_keys/2047` and `/2049` from 3.4 to 4.1, `ab_resize/2047` and `/2049` from 2.2 to 2.4, and
  `ta_copywithin/2047` and `/2049`, new at 2.3. The differential gates each row on the median over eight heap offsets
  (ADR-0182): `ab_resize`, `ta_copywithin` and `map_has_short_keys` are within the default budget under it and carry no limit.

## Alternatives considered

- **A catchable overflow.** Rejected: the script resumes on a nearly full stack, `prepareStackTrace` runs script at
  the overflow, and the interrupt already set the rule that an engine error that ends the call runs no script.
- **Raising the native stack** (a larger Wasmtime stack, a bigger stack in another embedder). Rejected: it varies by embedder, so
  the answer would too, and it makes a runaway script cost more memory per call.
- **A per-runtime switch** between catchable and uncatchable. Rejected: an exported function and bindings for a
  behaviour only the upstream test suite wants, and two answers for the same script.
- **Fixing the swallowing builtins in the engine.** Rejected: it would change the interrupt's behaviour, which
  `swallowing_builtins_hit_the_backstop` pins, and the flag in D3 covers both.

## Consequences

- A runaway recursion in a JavaScript verb answers `507` `memory-limit` with `script stack limit exceeded` on
  restactd, where the limit fires below the host's 1 MiB native stack. Embedders with a smaller native stack have
  not been measured. The runner's hash changes, and a stored
  verb runs on the runner recorded at its deploy (ADR-0172 D5), so existing verbs get it when redeployed.
- The depth a verb can count on went down: plain recursion from about 1,200 frames (which ended in the host's trap)
  to about 680, `[1].map` recursion from about 340 to about 200. A verb that recursed 1,000 deep before now ends
  with `507`. Ordinary scripts are unaffected.
- A Wasmtime or compiler change that makes frames larger can erode the margin in D5; the pinned cells catch it.
- Upstream quickjs-ng tests that assert a catchable overflow stay overridden for as long as the patch lives.

## Channel reach

HTTP API: the `507` `memory-limit` answer gains a second cause for a JavaScript verb, with a fixed detail. The
`restact mcp` bridge relays it unchanged. Discovery and the OpenAPI document are unchanged. The JavaScript guide,
the language-tier page, the troubleshooting `507` row, the changelog and two plugin cheat-sheets carry the rule.
The Python tier is unchanged: monty bounds its own recursion and ADR-0179 D7 still governs its limits.

## Residual risk

- The margin in D5 is about 1.4x for getter recursion and depends on the compiler's frame sizes.
- `JSON.parse` nesting between about 5,000 and 12,000 levels is answered by the host's trap rather than the
  runner on a 1 MiB native stack (D6); the code is the same.
- Past 4096 overflow polls the call ends in a wasm trap (`500` `trap`), not `memory-limit`; 4096 is an empirical
  allowance.
- The cost exceptions in D8 are layout noise measured on one machine and one compiler.
- On wasm, a long proxy chain walked by `has`, `deleteProperty`, `construct`, `getPrototypeOf`, `ownKeys`,
  `defineProperty`, `isExtensible`, `preventExtensions` or `setPrototypeOf`, and `new` through a bound chain, still
  reaches the host's stack trap before the engine's catchable limit. The host contains them (`507` `memory-limit`,
  instance discarded); charging the stack there is tracked in restactd#1889.

## References

ADR-0024 (the runner), ADR-0147 (attested codes), ADR-0172 (the recorded runner), ADR-0179 (heap exhaustion and
D4), ADR-0182 (the patch series, the uncatchable error). restactd#1812.
