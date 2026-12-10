---
status: accepted
amends: [24, 167]
summary: >-
  The JS runner builds against a committed copy of rquickjs-sys 0.15.0 whose QuickJS carries a reviewed patch
  series: native builtins charge the interrupt counter by the work they do and poll, and an uncatchable error
  runs no script. A static check proves the copy is the pinned crate plus the series. No wit/, standard,
  discovery or restactd behaviour change.
---
# ADR-0182 — A patched QuickJS whose native builtins honour the interrupt

**Status.** Accepted 2026-11-14 by Nathan Byrd, who also made the ruling it implements: option 1 of #1349, a vendored, patched QuickJS, before release; not documentation only, not operand caps. The approval covers every decision listed under "Approval" below, with one condition on D8. **Amends:** ADR-0024 sub-decision 4
(the sentence that builtins looping natively never reach the handler, so a fuel-less host keeps its own
wall-clock bound) and ADR-0167 (the residual risk "builtins that loop natively without polling still escape", and
D1's unit: a tick now also counts native work, still deterministic for a script, an input, a runner build and a hash seed (Amendment, 2026-12-09).
**Feature token:** none (D9). **Driven by:** restactd#1349 and #906. **Relates to:** #207 (the weekly QuickJS
watch), quickjs-ng PRs #1756, #1791, #1857 and #1871, and quickjs-ng issue #1856.

**No draft, `wit/`, x-restact schema or registry change.** restactd's responses, status codes and discovery do
not change. The per-builtin table, the timed sweep and the task split live in the program's design note; this
record keeps the decisions.

## Context

The runner's interrupt handler counts a tick and reads the monotonic clock, so a host without wasm fuel or epochs
(restact-js on Deno, Bun or in-process Node; jco) can end a call by trapping in `monotonic-clock.now` at its
deadline, and the tick cap (ADR-0024, ADR-0167) can end it cleanly as `cpu-budget`. QuickJS calls the handler only
every 10,000 poll points, and a poll point is interpreted work. Native builtins do their work without poll points:
a quadratic `indexOf`, BigInt arithmetic on large values, `normalize` over a long run of combining marks, a sort of
long strings, or a loop over an array-like of length 2^53 runs for minutes to years in one call; a cheap loop of
linear builtins earns one poll per call and so reaches the handler once per 10,000 calls. Measured on the shipped
runner: 224 s between handler calls for `for(;;) s.indexOf('b')` over an 8 MiB string.

restactd is not affected: fuel and epochs meter the runner's own instructions, builtins included. The consumers
are fuel-less embedders.

Facts the decision rests on:

- `rquickjs` pulls `rquickjs-sys`, which vendors quickjs-ng at a commit past a release tag (`SOURCE` has both). Its build
  script compiles the C it ships, with pre-generated bindings per target; there is no hook to swap a source file, so
  patching means replacing the crate.
- quickjs-ng has merged polls for Array's iterating methods (#1674) and has open PRs for more Array loops
  (#1756, approved), fast-array search (#1791) and TypedArray, String.raw, JSON and change-by-copy loops (#1857).
  None of them charges by work: a fast-path poll every 2048 elements counts as one poll point. String search,
  BigInt, `repeat` and `normalize` are in no PR (issue #1856 asks the maintainers about them).
- Creating the interrupt error runs script: `build_backtrace` calls `Error.prepareStackTrace` and coerces
  `Error.stackTraceLimit`, in `JS_ThrowInterrupted` and again in each frame that adds a backtrace on the way out.
  At a tripping poll inside a builtin, user code can therefore mutate the object the builtin is iterating.
- `MAX_INTERRUPT_TICKS x MIN_FUEL_PER_TICK >= DEFAULT_MAX_VERB_FUEL` is pinned by a host test, so the tick cap
  never preempts restactd's fuel. Interpreted poll points cost 50 to 780 fuel each.
- A stored script verb runs on the runner recorded at its deploy (ADR-0172 D5), so a new runner reaches an
  existing restactd JS verb only when it is redeployed.

## Decisions

- **D1 — A committed, vendored `rquickjs-sys`, wired with `[patch.crates-io]`.**
  - `examples/js-runner/quickjs/rquickjs-sys/` is the `.crate` contents minus a short exclude list (`vendor/`, a
    prebuilt `libc.a` for `wasm32-unknown-unknown`; `quickjs/docs/` and `quickjs/.github/`; the crate's
    `Cargo.lock`), with the patch series applied. It is never edited by hand.
  - Beside it: `SOURCE` (crate, version, sha256, URL, the quickjs-ng commit, the exclude list),
    `patches/NNNN-*.patch` (`git format-patch` output against the quickjs-ng commit, quickjs-ng-relative paths,
    each with `Upstream:` and `License: MIT` trailers), `README.md` (provenance, the series table, the bump
    procedure), `LICENSE-rquickjs` (the crate ships no licence file; `quickjs/LICENSE` stays in the tree) and
    `POLL-INVENTORY.md` (D7).
  - `examples/js-runner/Cargo.toml` gains `[patch.crates-io] rquickjs-sys = { path = "quickjs/rquickjs-sys" }`
    and `[workspace] exclude = ["quickjs/rquickjs-sys"]`. `rquickjs` stays pinned with `=`, currently 0.15.0, from crates.io.
  - Every cargo entry point works unchanged: the build script, the release runners stage (which already copies
    `examples/js-runner`), the dev Dockerfile, CI's clippy, unit-test and cargo-deny legs, `js-runner-repro` and
    Dependabot. The Rust side of the runner build gains a remap of the checkout root, since an excluded path crate
    compiles with absolute paths.
- **D2 — A static check proves the tree is the pinned crate plus the series.** `scripts/quickjs-vendor.sh`
  (`make check-quickjs-vendor`, one of the static gates) fetches the pristine `.crate` (from the cargo cache or
  crates.io, refused on any sha256 mismatch), removes the exclude list, applies the series with no fuzz, and
  compares file set and bytes with the tracked content of the vendored tree. It also fails when the lockfile's
  `rquickjs-sys` is not the path crate, the `[patch]` entry is missing, or `rquickjs` is not pinned with `=`:
  otherwise an `rquickjs` bump makes cargo warn "patch not used" and build the unpatched crate. `--write` is the
  only sanctioned way to change the tree; `--selftest` proves each failure. The empty-series build, not the registry build, is the baseline
  every later patch is measured against (a path crate has its own `-C metadata` hash, so the two differ in four `__FILE__` strings).
- **D3 — One unit, the poll point, charged by work.** The series adds one helper beside `js_poll_interrupts`:
  `js_poll_interrupts_n(ctx, units)` debits the counter and calls the handler when it runs out;
  `js_interrupt_debit(ctx, units)` debits only, for leaves with no error return. A tick stays 10,000 units and one
  handler call. Each site converts its work to units through named constants in one table (characters, limb
  steps, value copies, sort moves, generic property operations, JSON tokens), calibrated so that one unit costs
  between **50 and 1,000 fuel** on the runner build:
  - the ceiling (10M fuel per tick) keeps a clock read within about a millisecond of work, the bound the
    acceptance test already asserts for interpreted loops;
  - the floor (500k fuel per tick, above `MIN_FUEL_PER_TICK`) keeps the pinned product true, so the tick cap
    still cannot preempt restactd's fuel. Over-charging is an availability bug, not a safe default.
  - Bulk copies are charged by bytes: this build's libc copies and fills cost about one fuel a byte (loops, not
    `memory.copy` or `memory.fill`, which would cost one unit whatever their length and take the fuel cells below
    the floor, the alarm for a toolchain that turns bulk memory on), so those sites are charged and tested by
    fuel like the rest, and a call over 1 MiB is split into pieces with a poll between. The copy of a moved ArrayBuffer
    `resize` or `transfer` realloc is charged after the move; its single stretch remains, as does the uncharged
    copy of a moved string-buffer or fast-array realloc (#1578).
- **D4 — Charging rules.** Charge work actually done, never an upper bound (a search that mismatches at the first
  character is charged one character). Tight inner loops stay free of per-element checks: they process chunks of
  at most 2048 elements (upstream's `JS_INTERRUPT_POLL_INTERVAL`) and charge per chunk. One charge is at most a
  tick, computed in 64 bits and clamped. A debit is always followed, within bounded work, by a poll that can
  return an error: in an enclosing loop, or the interpreter's next poll point after the builtin returns. A leaf in another translation unit polls through a hook modelled on
  libregexp's `lre_check_timeout` (libunicode's `sort_cc`).
- **D5 — How a builtin unwinds.** A poll sits only at a loop head where the function's invariants hold as at the
  loop's natural exit. A tripped poll jumps to the function's existing exception exit, or to one the patch adds,
  which frees exactly what the function owns (a string buffer, a fresh BigInt, a fresh array); partial results
  never escape. In-place mutation stops at an element boundary, which ECMAScript already allows for a generic
  object whose Get or Set throws. After a trip nothing snapshotted before the poll is used (fast-array pointers,
  typed-array data pointers and lengths). Between the poll and the return nothing replaces, clears or wraps the
  pending exception. A collection triggered by allocating the error frees only unreachable objects and runs no
  script.
- **D6 — An uncatchable error runs no script.** `build_backtrace` neither calls `Error.prepareStackTrace` nor
  coerces a non-number `Error.stackTraceLimit` for an uncatchable error, and `JS_ThrowInterrupted` marks the error
  uncatchable before its backtrace is built. No script can catch such an error, so nothing observable is lost,
  and the reentrancy that would let a script shrink an array or detach a buffer mid-builtin is gone for every
  poll site at once, present and future.
- **D7 — Scope: the seventeen builtins the acceptance test names, and the sweep's findings by one rule.**
  - Named: `String.prototype` `indexOf`, `lastIndexOf`, `includes`, `split` and `replace` with a string pattern
    (one search helper), `repeat` (with `padStart`/`padEnd`); `Array.prototype` `join`, `copyWithin`, `reverse`,
    `splice` (with the rest of #1756's loops); `JSON.parse` (with #1857's loops); BigInt `*`, `/`, `%`,
    `toString`, `BigInt(string)` (and `**` through `*`); `%TypedArray%.prototype.set`; `normalize`; the default
    sort comparison and string comparison and equality (a debit by bytes compared).
  - The sweep's rule: a class V finding (work scales with a size the script chooses and the heap does not back) or
    class Q finding (super-linear in heap-bounded input) goes in now, unless its only safe fix changes an error
    model or a data structure; a class L finding (one linear pass over heap-bounded data) goes in now when the fix
    is a weighted poll at an existing loop head or a charge at an existing exit, and not on the interpreter's own
    property-access path.
  - Now, by that rule: the builtin-iterator step in `JS_IteratorNext2` (one poll covers every native consumer,
    `Iterator.prototype` helpers, `Math.sumPrecise` and the Set methods); libregexp charging the context counter
    instead of a private budget reset per `lre_exec` (`replace` with an empty string, the match/split/replace
    collect loops, back-references); `GetSubstitution` (`$<` and `$n`); the `JSON.stringify` replacer loops; the
    Proxy `ownKeys` checks; typed-array and ArrayBuffer bulk operations (charged by bytes: this build's libc copies cost
    about a fuel a byte); the remaining linear string builtins; the argument list of `apply`,
    `Reflect.apply`/`construct` and a spread call; and `exec`'s named groups.
  - The fixed work of compiling, of a backtrace, of number formatting and parsing, of the own-property name list, of the builtins whose
    fixed work on a tiny input passes 2,000 fuel, and of the spread and string-concatenation helpers (Amendment, 2026-12-09).
  - Follow-up issues, each its own decision: compile-time interrupts (the tokenizer, the compiler's variable
    lookups, regexp compile, and the parser lookahead that swallows errors), shared-rope DAGs whose virtual length
    reaches 2^30, hash flooding of the atom table and Map/Set, and long prototype chains.
  - `POLL-INVENTORY.md` lists every audited loop with its class and status, and the areas not yet audited; every
    polled row has a test cell; a bump re-audits the loops upstream added or changed between the two commits.
- **D8 — The series order keeps upstream code droppable.** The weighted helper and D6 come first, then
  backports of #1791, #1756 and #1857 kept verbatim where they apply to `0fdea21f`, then one patch that weights
  those backported polls by work, then our own patches (string search, string comparison, `repeat`/`pad`, BigInt,
  libunicode, sweep items). A merged upstream PR is dropped at the next bump without touching the rest. Patches
  touch only files the crate compiles and never `quickjs.h`, so the pre-generated bindings stay valid.
- **D9 — No feature token, no off switch.** The patch removes no capability and changes no result of a script
  that completes; what changes is that the handler runs inside builtins, and that an aborted script's
  `Error.prepareStackTrace` no longer runs (D6). restactd is unaffected, so no client can observe it.
  An embedder detects a runner without it by hash, or with a load-time canary documented in the runner's README:
  under a tick cap of 1, `Array.prototype.copyWithin.call({length: 2**53-1}, 0, 1)` must answer `cpu-budget`
  within a second.
- **D10 — Both backends and every store are unaffected alike.** The in-process and process-isolation backends run
  the same runner component; no store is touched.
- **D11 — The runner passes a pending exception through `js_to_pv`.** A failed `JSON.stringify` in the `object`
  bindings propagates its exception; only a value with no JSON form is `invalid-input`. Today any failure,
  including an uncatchable interrupt, becomes a catchable `invalid-input`.
- **D12 — Upstream is the exit.** The series is offered to quickjs-ng, coordinated on #1856 first, one PR per
  patch with `tests/bug1672/`-style tests and callgrind numbers; Chris files them. A declined part stays in the
  series, rebased at each bump, with its reason in the README. When the series is empty, the vendored tree, the
  `[patch]` and the exclude go, and the check fails until they do.

## Amendment, 2026-11-24: a crate-level series for `build.rs`

D1 and D2 cover patches under `quickjs/`. A second series, `examples/js-runner/quickjs/crate-patches/NNNN-*.patch` (paths relative to
the crate root), may touch `build.rs` and no other file, by text edit only, and only for cargo's bookkeeping: any `rerun-if-*` line in a
build script turns off cargo's scan of the whole package, so the series names every compile input. It changes no source file, define, flag,
compiler or link. Review holds that point; `--check` holds each series to its own allowlist, judging its own change set. Christopher
Byrd approved it on 2026-11-24 (see Approval).

## Amendment, 2026-12-01: the clock-trap contract and the read after a stack overflow

The handler's stack-overflow branch returned before the clock read, so a script that had overflowed the stack and then swallowed the
abort ran on without a read, and a clock trap meant to end it was never reached. The handler now reads
`wasi:clocks/monotonic-clock.now` on every call, before the overflow check; the call still ends `memory-limit`. The runner's README
states the contract a fuel-less embedder relies on (a trap in the import ends the instance wherever the read happens, script cannot
catch it, the instance is not reused) and the table of the largest fuel between reads per class, regenerated by `make js-gap-figures`.
`host/tests/js_runner_clock_trap.rs` pins the contract and `js_runner_gap_figures.rs` measures the table.

## Amendment, 2026-12-09: a seeded engine (restactd#2035, #1674)

The runner builds on rquickjs 0.15.0, which vendors quickjs-ng d06a85c (48 commits past v0.18.0). Chris Byrd approved on
2026-12-08 that fuel varies by a few steps with the hash seed, and ruled on #2035 that upstream's uncatchable out of memory
error and `InternalError` stay with the engine's stop after the first refused allocation (O1 (a), ADR-0179 D9), and that a script may build one (O2 (a)).

- **A keyed hash.** The engine draws its keys from `wasi:random/random` (56 bytes a runtime; the runner's README, "Random bytes", has the
  layout). Keys that share a chain cannot be computed ahead of time; finding them adaptively inside one call through the 1 ms clock is
  impractical, not proven impossible.
- **Fuel with a seed.** Fuel is deterministic for a script, an input, a runner build and a seed, and differs by a few steps between
  seeds. The cost gate and every fuel-exact test pin the seed. The runner's README ("Random bytes") has the host's side: 56 bytes a
  runtime, 8 a context.
- **The drop list.** Upstream carries the fixes of the dropped patches, and the reduced and rebased ones keep what upstream lacks;
  0099 and 0101 to 0103 are ours (0102, 0103: ADR-0179 D9). `quickjs/README.md` has the table.

The D7 follow-up "hash flooding of the atom table and Map/Set" is addressed for Map and Set keys, with cells over crafted
string and number keys; the other tables are keyed by construction and have no flood cell. A verb keeps the runner its record
names (ADR-0172 D5), so one deployed earlier keeps the unkeyed hash until it is redeployed, and the release notes say so.

## Amendment, 2026-12-09: fixed work is charged where it is done

D3's unit also counts the work an operation does whatever the size of its input. A loop that calls a builtin on a tiny input charges two
units an iteration (its back edge and the call's entry poll), so the gap between two reads is 5,000 times the iteration's fuel; on the
0.14 runner 27 of 75 builtin families read 12M to 177M (restactd#2046).

- **Where.** Fixed work is charged in the function that does it: the compiler (`__JS_EvalInternal` for the top level and the bytes the
  tokenizer read, `js_create_function` for each function it builds), the pattern compiler (`js_compile_regexp`), the backtrace
  (`build_backtrace`, by the frames it formats), number formatting (`js_dtoa2`), the own-property name list
  (`JS_GetOwnPropertyNamesInternal`), and where no shared function holds the cost, the builtin's entry or the out-of-line helper of the
  opcode (`js_append_enumerate`, `JS_CopyDataProperties`, the string branch of `js_add_slow`). No charge sits in the body of
  `JS_CallInternal`, so interpreted code costs the same fuel. `quickjs/POLL-INVENTORY.md` lists each site, its charge and its cells.
- **How much.** Each charge is a named fuel constant, at or under the least fuel that work costs on the runner build, plus a per-item
  term where the work has items (frames, source bytes, pattern characters, digits), converted at 400 fuel a unit
  (`JS_POLL_FUEL_PER_FIXED_UNIT`), half the bulk rate: the call around the work is charged only by the interpreter's poll points, and at
  400 a loop stays under the ceiling when the charged work is 40% of its iteration or more. Number formatting keeps the rule the sort's
  pre-conversion measured, moved into `js_dtoa2`. A charge follows the function's early exits, so it never exceeds work done (D4), and
  is made after the work and after any error the site builds. `quickjs/README.md` ("Charging fixed work") has the helpers and the rounding.
- **Debit only.** A fixed charge debits the counter and polls nothing. The next poll is the interpreter's (the compiled code's entry, the
  loop's back edge, the next call), so no function gains an exit path, D5 is unchanged, and an error being built is never replaced by an interrupt.
- **Coverage.** The ceiling and the floor hold for a loop of the cheapest call of every family on a tiny input:
  `host/tests/js_runner_builtin_deadline.rs` has a cell for each family the sweep of 2026-12-08 found over the ceiling and a floor cell
  for each charge. A generated sweep of every native function reachable from the global object, failing on a gap over 10M that no open
  issue names, gates every series change and bump beside the cost differential and the ASan run (Approval).
- **A per-native-call charge stays rejected as the mechanism.** On tiny inputs one native call and its loop cost from about 850 fuel
  (`Date.now()`) to about 35,000 (`new Function('return 1')`): a constant that keeps the dearest under the ceiling takes the cheapest
  under the floor. Five of the 27 families reach their cost through no native call (a direct `eval`, a `throw`, array and object spread,
  a template literal).
- **Handlers that catch an error pass an uncatchable one on.** A builtin that turns a callee's failure into a rejection, a `false`, a
  `SuppressedError` or a value hands an uncatchable error (a tick-cap trip, a stack overflow, a script-built `InternalError`) on, so no
  script runs after one (D6; ADR-0179 D9).
- **A long string comparison stops the script.** A comparison returns no exception, so `js_string_memcmp_long` and the rope leaves
  compare in chunks of 65,536 characters, charge each chunk by the characters compared and look at the tick between chunks. When the
  handler asks to stop, `js_poll_leaf` sets the flag a refused allocation sets (ADR-0179 D9), zeroes the poll counters and answers
  "different". Two stop sites keep that answer from being used: the compare opcodes' slow paths throw the uncatchable error instead of
  pushing their result, and the runner's host-import and answer backstop checks the handler's trip and the engine's flags after a
  call has converted its arguments and before it acts. A check at `JS_CallInternal`'s return would close both with one site, and was
  not used: it is the interpreter's hot path, and the cost differential's controls have a budget of 0.001%.

## Approval

Approved 2026-11-14 by Nathan Byrd, before task B:

1. D1/D2: about 6 MB of MIT third-party source committed under `examples/js-runner/quickjs/`, and the check in the
   static gates.
2. D8: backports of open, third-party upstream PRs (#1756, #1791, #1857) in the trusted base before upstream
   merges them, on one condition: only the hunks the acceptance, abort and reentrancy cells need, each reviewed as
   our own code.
3. D6: changing QuickJS so an uncatchable error never calls `Error.prepareStackTrace`.
4. D3: native work now counts toward ticks, so an embedder's `RESTACT_JS_MAX_TICKS` (ADR-0167) trips sooner on
   builtin-heavy scripts than before, at the same work per tick as interpreted code.
5. D7: the "now" versus "follow-up" line for the sweep, which leaves compile-time interrupts (one `eval` measured
   at 7 s without a handler call), shared ropes, hash flooding and long prototype chains open.
6. D11: the runner change in `js_to_pv`.
7. D12: filing upstream under Chris's name, as for #1871.

Approved later by Nathan Byrd: 2026-11-15, the 2.5% cost budget for a 16-element input; 2026-11-16, a 3% budget for
`regexp_replace_delete` alone. Approved by Chris Byrd, 2026-11-18: five cost rows over their limit as named exceptions, each at its measured figure:
`bigint_parse_hex/16` +2.67% and `proxy_own_keys_non_extensible/16` +2.63% (fixed per-call charges a 16-element input cannot
spread), `map_has_short_keys/16` and `/100000` +2.66% (the length check every hashed key pays), and `map_has_rope/16` +5.35% (a rope
key is charged leaf by leaf). Against the baseline built the way the runner is (an empty series in the vendored layout),
`bigint_parse_hex/16` and `map_has_short_keys` need no exception; `proxy_own_keys_non_extensible/16` (+2.63%) and
`map_has_rope/16` (+3.74%) stay exceptions under this approval.
Approved by Chris Byrd, 2026-11-21: six further rows over budget, each at its measured figure: `map_has_short_keys/2047`
and `/2049` +3.32% and `map_has_string/16` +2.89% (0024's check, 3 fuel a call, and a step that arrives with 0018 and
that its code does not explain, a data-layout step), `string_trim_both_run/16` +3.05% (0018's per-character count in the
trim scan), and `ab_resize/2047` and `/2049` +2.17% (0027's test for a moved block, 14 fuel on each resize call).
Approved by Chris Byrd, 2026-11-21: three amendments that bring this text in line with the series (D4's next poll point, D7's argument
lists and `exec`'s named groups, the unaudited GC entry's measured figure).
Approved by Christopher Byrd, 2026-12-01: three further rows over budget, each at its measured figure, with the limits
held in `scripts/quickjs-differential-gate.sh`: `json_parse/2047` and `/2049` +2.40% and `json_parse/100000` +2.69% (the
number lexer's test for a token that needs its conversion charged, about 9 fuel on every plain number); and
`proxy_own_keys_non_extensible/16` raised to +2.92% (0035's per-call item-weight choice and the returned list's charge).
Approved by Christopher Byrd, 2026-12-02: `proxy_own_keys/16` at 2.6% (measured +2.55%): patch 0038's out-of-memory check on
each key's atom allocation, 50 fuel a key, which a 16-key list cannot spread; the /2047 rows stay within budget.
Approved by Christopher Byrd, 2026-11-24: three cost-row limits that the runner build carrying patch 0033 moves, each at its
measured figure (ADR-0186 D8): `map_has_short_keys/2047` and `/2049` from 3.4% to 4.1%, `ab_resize/2047` and `/2049`
from 2.2% to 2.4%, and `ta_copywithin/2047` and `/2049`, new, at 2.3%.
Approved by Christopher Byrd, 2026-11-24: the crate-level series (Amendment, 2026-11-24), as scoped there: a second
series that may touch the vendored crate's `build.rs` and nothing else, with its own check; the C series' allowlist
stays as strict as it is; no change to what is compiled or how.
Approved by Christopher Byrd, 2026-12-03: `ab_transfer/2047` and `/2049` at 2.1% (measured +2.01%, 131 fuel on 129,702).
Patch 0092's parser fix moves the row by +970 fuel and 0090's by -839: a data-layout step, not work on the call.
Approved by Christopher Byrd, 2026-12-09: patch 0099's buffer grows by `realloc`, charged and polled per copy over 1 MiB
(#2042 (a)). The few-MiB copy left is #1578: `json_stringify_array_of_four_1mi_strings_in_a_loop` holds under 20M.

Approved by Christopher Byrd, 2026-12-03: the cost differential gates each row on the median over heap offsets, because
heap-address hashing makes one layout noisy by about 1 to 1.5 points (Consequences). No budget and no limit goes up.

2026-12-09 (the rquickjs 0.15 re-vendor, #2035): `map_has_rope/16` leaves the named rows (+0.08% on the re-vendored base, so the default
2.5%); the other named rows hold at the median over eight heap offsets, each under its limit.
Approved by Christopher Byrd, 2026-12-09: two named exceptions, `string_trim_few/2047`, `/2049` and `/100000` at 2.1%
(measured +2.01%) and `string_is_well_formed/16` at 2.6% (measured +2.54%): the cost of the strong stop on a native
call's return (the 2026-12-08 ruling on #2035 that security must not decrease), 4 to 6 fuel a call.

Nathan Byrd approved on 2026-11-19: patch 0020, which makes each size class of QuickJS's small-block allocator keep one
empty arena, and, with it, a 0.001% tolerance on the cost run's interpreter-only controls (they were exact). A retained
empty arena counts as live, so the collection trigger and the out-of-memory boundary move by at most the retained arenas
(up to 31 x 4 KiB).

Approved by Chris Byrd, 2026-12-09: the Amendment of 2026-12-09 (fixed work charged where it is done, at 400 fuel a unit, by debit only)
and the generated sweep as a required gate. The cost rows it moves, each at its measured figure: none.
Approved by Chris Byrd, 2026-12-09: a floor under that amendment, not a switch to a per-native-call charge: one unit (400 fuel) in
`js_call_c_function`, beneath the cost centres, outside `JS_CallInternal`, debit only. The sweep's cost centres 1 to 4 are charged by
D4; centres 5 and 6 are tracked by issues and sweep allow-list entries.
Approved by Christopher Byrd, 2026-12-09: a charge for the copy when realloc moves a block (option (b) for the `JSON.stringify`
integer-key residual), debit only.
Approved by Chris Byrd, 2026-12-09: `dtoa.c` and `dtoa.h` join the QuickJS patch allowlist as a maintainer exception, to poll
`js_atod`'s digit read (`Number()` over a 1M-digit run read about 56M fuel in one stretch).
Approved 2026-12-09 by the coordinator, on fixes 1 to 4 of the second review of patch 0108: no production handler turns an uncatchable
error into a value, and the runner's import, answer and response-setter checks stay as a second line (ADR-0179 D9).

## Alternatives considered

- **The series only, with the tree generated into `target/` at build time.** Smallest footprint and integrity by
  construction. Rejected: cargo needs the `[patch]` path at resolution, so nine entry points (build script, two
  Dockerfiles, three CI legs, the watch's `cargo fetch`, the repro test, Dependabot) would each need a pre-step,
  and a forgotten one either fails or builds the unpatched crate.
- **Git forks of quickjs-ng and rquickjs.** Rejected: the trusted-base diff would live outside this repository's
  review, two forks need upkeep and access control, cargo would fetch submodules at build time, and no gate would
  compare the fork with upstream.
- **Vendoring the crate unmodified.** Rejected: it commits a 2.8 MB prebuilt binary we never link, and the crate's
  lockfile and the docs site's `package-lock.json` would raise dependency alerts against restactd.
- **A per-native-call charge** (proposed on #1856). One line at the two call sites, and it reaches natives an embedder registers.
  Rejected as the mechanism: it bounds neither one long call nor an operator such as `a * b`; one constant cannot meet D3 for fixed
  work either, since a native call and its loop cost from about 850 to 35,000 fuel on tiny inputs, against a window of 50 to 1,000
  fuel a unit; and it reaches no work done without a native call (a direct `eval`, a `throw`, spread syntax, templates). It composes
  with this design if upstream takes it. A floor of one unit under the cost centres is ruled (Approval).
- **An interrupt inside the generic indexed-property primitives** (`JS_GetPropertyInt64` and kin, about 120 call sites). It would
  cover every class V loop at once. Rejected for now: 120 call sites newly see an interrupt, including fills of engine-internal objects
  whose error paths were never exercised, and it misses fast paths and leaves. It is the fallback if the inventory keeps growing.
- **Algorithmic fixes** (a linear string search, a stable counting sort for `sort_cc`, subquadratic BigInt).
  Rejected as the primary fix: larger diffs with more differential risk, and a loop of linear calls still needs a
  poll. The counting sort is offered upstream as an alternative to the libunicode hook.
- **Operand caps or wrapping builtins before the script runs** (#906 option 2). Ruled out by the maintainer; caps
  break legitimate scripts, and wrappers cannot reach operators or internal callers.
- **Rewriting the runner's wasm to count every loop back-edge** (gas-metering style). It covers every native loop by construction.
  Rejected: not the ruled option; a binary-rewriting tool in the trusted build; a slowdown on every loop; a trap instead of a clean
  `cpu-budget`. It is the strongest fallback if D7's inventory does not hold.
- **Amending ADR-0024 in place.** Rejected: the vendoring and the patch rules are a new record; ADR-0024 and
  ADR-0167 get pointers.

## Consequences

- A fuel-less embedder gets a clock read at least every tick of work, about a millisecond, inside every polled builtin, so its deadline
  trap and its tick cap end them. ADR-0024's "keeps its own wall-clock bound" narrows to the residual risks below.
- The runner's sha256 changes from the first patch on. The next release's runners tarball and the baked `RESTACT_BUILD_JS_RUNNER_SHA`
  change through `make release-runners`; embedders that pin by hash re-pin. A restactd host keeps running already-deployed JS verbs on
  their deploy-time runner until they are redeployed, which the fuel patches do not need and the keyed hash does (Amendment, 2026-12-09).
- Results do not change on ordinary inputs; goldens recorded from the unpatched runner prove it. Interpreter-only code
  costs the same fuel to within 0.001%, and a patched builtin at most 2% more (2.5% on a 16-element input, 3% for string
  comparison, short-needle search and a global regexp replace with an empty replacement), except the named rows in
  `scripts/quickjs-differential-gate.sh`, up to 3.0%: `proxy_own_keys_non_extensible/16` 3.0, `proxy_own_keys/16` 2.6,
  `json_parse/2047` and `/2049` 2.4, `json_parse/100000` 2.7, `string_trim_few/2047`, `/2049` and `/100000` 2.1,
  `string_is_well_formed/16` 2.6 (Approval). A row is gated on the median over eight heap offsets, not on one layout, since QuickJS hashes
  heap addresses; `quickjs/README.md` ("The cost differential") has the method.
- A loop of a builtin on a tiny input reads at most 10M fuel between two reads, the fixed work of a call included; loops of compiles,
  errors, number formatting, JSON and Date work spend ticks faster, at about 200 fuel or more a unit over the loop.
- The hash tables use a per-runtime key (Amendment, 2026-12-09), so fuel varies by a few steps between runs and results do
  not. A verb keeps the unkeyed hash until it is redeployed.
- About 6 MB of vendored source in git, and more at each bump. Every `rquickjs` bump becomes a rebase of the series
  until upstream absorbs it. cargo-deny no longer matches RustSec advisories against `rquickjs-sys` (a path crate);
  `rquickjs` is still matched, and the weekly watch already judges GitHub advisories against both.
- The weekly watch reads the vendored `quickjs.h` and reports when a series PR has merged upstream.
- New gates: a differential and cost run of the pristine against the patched runner, an AddressSanitizer run of
  quickjs-ng with the series, and the generated builtin sweep (`make js-builtin-sweep`, the `js-builtin-sweep` job of `ci.yml`, a part of the
  required `suites` verdict), all required at every series change and bump.

## Channel reach

None of the channels sees the polling: the HTTP API, discovery, the error codes, the OpenAPI document, the `restact mcp`
bridge and the `plugins/` skills are unchanged, since restactd meters fuel and a verb cannot observe where the handler runs.
The consumers are third-party hosts that run the runner without fuel, through the runner artifact and its README. The
out-of-memory behaviour of the 0.15 base is ADR-0179's channel reach.

## Residual risk

- **Follow-up paths still escape on a fuel-less host until their own fixes land:** compiling a large or crafted
  source (`eval`, `new Function`, `new RegExp`), a compare or hash over a shared rope (up to about a second per
  operation), property access through a long prototype chain.
- **Unaudited areas.** The bytecode emitter and optimizer, modules, WeakRef and FinalizationRegistry, GC internals and libunicode case
  conversion were not swept. One collection pass measured about 7M fuel over 1,000 live results of 254 captures (#1473). The inventory
  and the bump audit bound the list; they do not prove it complete.
- **Fixed work outside every site** stays uncharged until the sweep finds it: a builtin whose dear form needs an argument shape it does not try.
- **Linear leaves.** A single linear pass in leaf code that only charges after it returns (libunicode's decomposition, for example) can
  run one heap-bounded pass, under about half a second, without a clock read.
- **One moved ArrayBuffer copy (accepted, Chris, 2026-11-18).** 0027 charges the copy of a moved `resize` or
  `transfer` realloc at the exit, so a loop of moves is charged, but the one copy in flight runs inside the
  allocator first. Measured in the wasm cells, that leaves a gap of about 13.6M fuel for a ping-pong of 12 MiB
  blocks, and about 15.7M when the grow is zeroed in 1 MiB pieces, against `MAX_GAP_FUEL` of 10M. The gap is one
  copy and does not grow with the loop.
- **The keyed hash is unproven against an adaptive attacker,** and an unredeployed verb has none (Amendment, 2026-12-09).
- **A new abort path is attacker-timed.** A bug on an exit path is memory corruption inside the runner's wasm instance. It grants no
  authority (every capability is checked host-side), and each invocation gets a fresh instance under both real hosts. An embedder that
  pools one instance across principals inherits a cross-call exposure from any runner memory bug; the AddressSanitizer run targets these paths.
- **Calibration is per build.** A different compiler or optimisation level changes fuel per unit. The floor sits
  twice above `MIN_FUEL_PER_TICK` and twenty times above the hard limit the pinned product implies; the target
  range sits 2.5 to 10 times under the ceiling. JIT hosts run at their own speed per wasm instruction, so the
  bound is in work, not time.
- **Third-party code before upstream review.** The backports may change before upstream merges them; a bump takes the final form.

## References

ADR-0024 (the runner, sub-decision 4), ADR-0147 (attested codes), ADR-0167 (the tick cap from the embedder),
ADR-0171 (the per-call heap cap), ADR-0172 D5 (a script verb runs on its record's runner). restactd#1349, #906,
#207, #818, #1308, #1674, #2035, #2036. quickjs-ng #1674, #1756, #1791, #1856, #1857, #1871.
