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
not change. ADR-0202 (2026-12-15) adds three embedder exports in patch 0121, `JS_DefineLazyGlobal`, `JS_ChargeInterrupt` and `JS_ConcatStringsOwned`, and a fourth in patch 0122, `JS_GetNativeErrorProto`, with no builtin change. The per-builtin table, the timed sweep and the task split live in the program's design note; this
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
  - Every cargo entry point works unchanged (the build script, the release runners stage, the dev Dockerfile, CI's clippy,
    unit-test and cargo-deny legs, `js-runner-repro`, Dependabot). The runner build gains a remap of the checkout root,
    since an excluded path crate compiles with absolute paths.
- **D2 — A static check proves the tree is the pinned crate plus the series.** `scripts/quickjs-vendor.sh`
  (`make check-quickjs-vendor`, one of the static gates) fetches the pristine `.crate` (from the cargo cache or
  crates.io, refused on any sha256 mismatch), removes the exclude list, applies the series with no fuzz, and
  compares file set and bytes with the tracked content of the vendored tree. It also fails when the lockfile's
  `rquickjs-sys` is not the path crate, the `[patch]` entry is missing, or `rquickjs` is not pinned with `=`:
  otherwise an `rquickjs` bump makes cargo warn "patch not used" and build the unpatched crate. `--write` is the
  only sanctioned way to change the tree; `--selftest` proves each failure. With an empty series the built runner
  is not byte-identical to the registry build (cargo gives a path crate its own `-C metadata` hash, which reaches
  four C `__FILE__` strings and the code order) but is reproducible and gives every output of the recorded
  differential corpus that the registry build gives: the baseline every later patch is measured against.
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
  patch with `tests/bug1672`-style tests and callgrind numbers; Chris files them. A declined part stays in the series, rebased
  at each bump, with its reason in the README. When the series is empty, the vendored tree, the `[patch]` and the exclude go, and the check fails until they do.

## Amendment, 2026-11-24: a crate-level series for `build.rs`

D1 and D2 cover patches under `quickjs/`. A second series, `examples/js-runner/quickjs/crate-patches/NNNN-*.patch`
(paths relative to the crate root, `Upstream:` and `License: MIT` trailers), changes three things in the rules. Christopher Byrd
approved it on 2026-11-24 (see Approval).

- **`build.rs` only.** The crate-level series may touch `build.rs` and no other file, by text edit only.
- **Cargo's bookkeeping only.** It may not change what is compiled or how: no source file, define, flag, compiler or
  link change. It exists because any `rerun-if-*` line in a build script, `rerun-if-env-changed` included, turns off
  cargo's scan of the whole package, so an edit to the vendored C reran nothing; the series names every input.
  Review holds this point, since `--check` enforces only the file allowlists.
- **Both allowlists are enforced, each on its own series.** `--check` holds the C series to the C allowlist and the
  crate series to `build.rs`, judging each series' own change set, never the combined result, and `--write` applies both.

## Amendment, 2026-12-01: the clock-trap contract and the read after a stack overflow

The interrupt handler's stack-overflow branch returned before the clock read, so a script that had overflowed the
stack and then swallowed the abort ran on without a read, and a clock trap meant to end it was never reached
(restactd#1843). The handler now reads `wasi:clocks/monotonic-clock.now` on every call, before the overflow check.
The overflow behaviour is unchanged: no tick is counted, the call ends `memory-limit`, and the overflow backstop
is the same. On the costliest simple loop measured the handler runs about every 7.8M fuel (under a millisecond), and
the read costs well under 1%.

The runner's README states the contract a fuel-less embedder relies on:

- every handler call reads the clock;
- a trap in the import ends the instance wherever the read happens (script callbacks, `Error.prepareStackTrace`,
  after a tick-cap trip, after a heap-cap refusal, after a stack overflow), and script cannot catch it;
- an embedder whose import suspends (JSPI) and then throws should get the same end, since the runner has no
  exception-handling instructions to catch it (no test runs a JSPI host);
- the instance is not reused after a trap;
- the largest fuel between reads, per class, is a table regenerated per build by `make js-gap-figures`.

`host/tests/js_runner_clock_trap.rs` pins the contract and `js_runner_gap_figures.rs` measures the table. The change
alters the runner's sha256.

## Amendment, 2026-12-09: a seeded engine (restactd#2035, #1674)

The runner builds on rquickjs 0.15.0, which vendors quickjs-ng d06a85c (48 commits past v0.18.0). Chris Byrd approved on
2026-12-08 that fuel varies by a few steps with the hash seed, and ruled on #2035 that upstream's uncatchable out of memory
error and `InternalError` stay with the engine's stop after the first refused allocation (O1 (a), ADR-0179 D9), and that a script may build one (O2 (a)).

- **A keyed hash.** The engine draws its keys from `wasi:random/random`: a runtime takes 56 bytes, 16 for `shape_hash_mul`, 8
  for `prop_hash_seed` and 32 for `hash_key`. Atoms and Map and Set keys use wyhash with `hash_key` (a 32-bit variant over 96
  bits on wasm32); shapes use `shape_hash_mul`; property tables and `JSON.parse` records use `hash_atom` mixed with the 31-bit
  `prop_hash_seed`. Keys that share a chain cannot be computed ahead of time; finding them adaptively inside one call through
  the 1 ms clock is impractical, not proven impossible.
- **The import.** The runner imports `wasi:random/random`; each context takes 8 more bytes for `Math.random`, apart from the
  keys, and every call has its own seed. A host that caps `get-random-bytes` must allow 56 bytes (restactd: floor 256).
- **Fuel with a seed.** Fuel can differ by a few steps between runs; it is deterministic for a script, an input, a runner
  build and a seed. The cost gate and every fuel-exact test pin the seed through the WASI random source, for both runners.
- **The drop list.** Upstream carries 0022 and 0026 (its keyed hash mixes every bit of a numeric key), 0040, 0044, 0048, 0049,
  0054, 0094, restactd#2036's 0096 to 0098 and 0100 (quickjs-ng#1929), so the series omits them. 0041, 0042, 0045, 0046 and 0047 keep only what upstream
  lacks; 0002 is re-derived, 0007, 0008 and 0024 rebased onto upstream's `memchr` scan and string hash cache, 0033 hand-ported.
  0099 and 0101 to 0104 are ours (0102 to 0104: ADR-0179 D9). `quickjs/README.md` has the table.

The D7 follow-up "hash flooding of the atom table and Map/Set" is addressed for Map and Set keys, with cells over crafted
string and number keys; the other tables are keyed by construction and have no flood cell. A verb keeps the runner its record
names (ADR-0172 D5), so one deployed earlier keeps the unkeyed hash until it is redeployed, and the release notes say so.

## Amendment, 2026-12-09: where the CPU bound sits

- **On restactd the host's Wasmtime fuel and epoch are the CPU bound.** The runner's tick cap cannot fire first there:
  `MAX_INTERRUPT_TICKS` times `MIN_FUEL_PER_TICK` is pinned at or above `DEFAULT_MAX_VERB_FUEL`, and the guest environment never
  carries `RESTACT_JS_MAX_TICKS`. A CPU stop is a Wasmtime trap: `429` `cpu-budget` on fuel, `504` on the epoch (at most one 10 ms tick late).
- **The runner's 10M-fuel clock-gap ceiling (D3) serves embeddings with no fuel meter.** restact-js refuses an in-process runner
  for untrusted verbs unless the host sets `trustedVerbs: true`; a Worker on workerd sets it until restact-js's hosted contract job
  passes, so there the runner's interrupt is the only CPU bound.
- **The uncatchable-stop guarantees matter on every host.** Allocation refusals and stack overflows are runner-level stops on
  restactd too, so patch 0104 and the runner's backstop (ADR-0179 D9) keep a stopped call from running on or acting through a host import.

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
`regexp_replace_delete` alone. Approved by Chris Byrd, 2026-11-18: five cost rows over their limit as named exceptions,
each at its measured figure: `bigint_parse_hex/16` +2.67% and `proxy_own_keys_non_extensible/16` +2.63% (fixed per-call
charges a 16-element input cannot spread), `map_has_short_keys/16` and `/100000` +2.66% (the length check every hashed
key pays), and `map_has_rope/16` +5.35% (a rope key is charged leaf by leaf). Against the baseline built the way the
runner is (the vendored layout with an empty series, so build paths do not move the fuel), `bigint_parse_hex/16` needs
no exception, and after the cheaper key check `map_has_short_keys/16` and `/100000` are within budget;
`proxy_own_keys_non_extensible/16` (+2.63%) and `map_has_rope/16` (now +3.74%) stay exceptions under this approval.
Approved by Chris Byrd, 2026-11-21: six further rows over budget, each at its measured figure: `map_has_short_keys/2047`
and `/2049` +3.32% and `map_has_string/16` +2.89% (0024's check, 3 fuel a call, and a step that arrives with 0018 and
that its code does not explain, a data-layout step), `string_trim_both_run/16` +3.05% (0018's per-character count in the
trim scan), and `ab_resize/2047` and `/2049` +2.17% (0027's test for a moved block, 14 fuel on each resize call).
Approved by Chris Byrd, 2026-11-21: three amendments that bring this text in line with the series. D4 names the
interpreter's next poll point beside the enclosing loop, D7's list gains the argument lists and `exec`'s named groups,
and the unaudited GC entry carries its measured figure.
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

2026-12-09 (the rquickjs 0.15 re-vendor, #2035): `map_has_rope/16` leaves the named rows above: at +0.08% on the
re-vendored base it takes the default 2.5% (a tighter budget, no new exception). The other named rows hold at the median
over eight heap offsets, each under its limit: `proxy_own_keys_non_extensible/16` +2.95% (3.0), `proxy_own_keys/16`
+2.54% (2.6), `json_parse/2047` and `/2049` +2.39% (2.4), `json_parse/100000` +2.68% (2.7).
Approved by Christopher Byrd, 2026-12-09: two named exceptions, `string_trim_few/2047`, `/2049` and `/100000` at 2.1%
(measured +2.01%) and `string_is_well_formed/16` at 2.6% (measured +2.54%): the cost of the strong stop on a native
call's return (the 2026-12-08 ruling on #2035 that security must not decrease), 4 to 6 fuel a call.

Nathan Byrd approved on 2026-11-19: patch 0020, which makes each size class of QuickJS's small-block allocator keep one
empty arena, and, with it, a 0.001% tolerance on the cost run's interpreter-only controls (they were exact). A retained
empty arena counts as live, so the collection trigger and the out-of-memory boundary move by at most the retained arenas
(up to 31 x 4 KiB).

Approved by Christopher Byrd, 2026-12-24: the controls and the `json_parse` rows are measured over 32 counts of added
names, a control matches by the majority of its figures, and the limit of `json_parse/2047` and `/2049` is 2.5% (was 2.4%).

Approved by Christopher Byrd, 2026-12-24: a control also fails when its highest patched figure at an offset is more than 2.5%
above the highest pristine one, because the majority rule alone passes a cost that shows at fewer than half of the name counts.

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
- **A per-native-call charge** (proposed on #1856). One line at the two call sites, and it reaches natives an
  embedder registers. Rejected as the mechanism: it bounds neither one long call nor an operator such as `a * b`,
  and a fixed charge mis-prices cheap and expensive natives alike. It composes with this design if upstream takes
  it.
- **An interrupt inside the generic indexed-property primitives** (`JS_GetPropertyInt64` and kin, about 120 call
  sites). It would cover every class V loop at once, including ones no audit found. Rejected for now: 120 call
  sites newly see an interrupt at once, including fills of engine-internal objects whose error paths were never
  exercised; it misses fast paths and leaves; and it departs from upstream's per-site direction. It is the fallback
  if the inventory keeps growing.
- **Algorithmic fixes** (a linear string search, a stable counting sort for `sort_cc`, subquadratic BigInt).
  Rejected as the primary fix: larger diffs with more differential risk, and a loop of linear calls still needs a
  poll. The counting sort is offered upstream as an alternative to the libunicode hook.
- **Operand caps or wrapping builtins before the script runs** (#906 option 2). Ruled out by the maintainer; caps
  break legitimate scripts, and wrappers cannot reach operators or internal callers.
- **Rewriting the runner's wasm to count every loop back-edge** (gas-metering style). It covers every native loop
  by construction, with no inventory to rot. Rejected: not the ruled option; a binary-rewriting tool in the trusted
  build; a slowdown on every loop, the interpreter's included; a trap instead of a clean `cpu-budget`; nothing to
  offer upstream. It is the strongest fallback if D7's inventory does not hold.
- **Amending ADR-0024 in place.** Rejected: the vendoring and the patch rules are a new record; ADR-0024 and
  ADR-0167 get pointers.

## Consequences

- A fuel-less embedder gets a clock read at least every tick of work, about a millisecond, inside every polled
  builtin, so its deadline trap and its tick cap end them. ADR-0024's "keeps its own wall-clock bound" narrows to
  the residual risks below.
- The runner's sha256 changes from the first patch on. The next release's runners tarball and the baked
  `RESTACT_BUILD_JS_RUNNER_SHA` change through `make release-runners`; embedders that pin by hash re-pin, and the
  runner's release note is revised. A restactd host keeps running deployed JS verbs on their deploy-time runner until they
  are redeployed: no action for the fuel patches, which restactd does not need; the keyed hash needs a redeploy (Amendment, 2026-12-09).
- Results do not change on ordinary inputs; goldens recorded from the unpatched runner prove it. Interpreter-only code
  costs the same fuel to within 0.001%, except a `for-of` over a builtin iterator (its step is inlined without the poll,
  since its loop polls: at most 0%, budget 1%); a patched builtin costs at most 2% more (3% for string comparison and
  short-needle search, and for a global regexp replace with an empty replacement, whose matches unpatched QuickJS never
  charged; 2.5% on a 16-element input, where fixed per-call work dominates; approved by Nathan Byrd 2026-11-15 and
  2026-11-16), except the named rows in `scripts/quickjs-differential-gate.sh`, up to 3.0%:
  `proxy_own_keys_non_extensible/16` 3.0, `proxy_own_keys/16` 2.6, `json_parse/2047` and `/2049` 2.5, `json_parse/100000`
  2.7, `string_trim_few/2047`, `/2049` and `/100000` 2.1, `string_is_well_formed/16` 2.6 (Approval). A row is gated on the
  overhead of the per-side medians over eight heap offsets, not on one layout: QuickJS hashes heap addresses, so one layout
  moves a row's overhead by 1 to 1.5 points with no change to the code. The number of names in the runner moves the controls
  and the `json_parse` rows too, so those are measured with 32 counts of added names, 0 to 992 in steps of 32, at each
  offset, and a `json_parse` row's medians are taken over all of them. The script builds both runners at each offset (0 to 112
  bytes in steps of 16, a zero-initialised array appended to `quickjs.c` in both, which moves the heap start), takes each
  side's median fuel and gates (patched minus pristine) over pristine. The sides are not paired (uncorrelated at one offset),
  and the offsets stay contiguous because pristine costs more at odd multiples of 16. `QUICKJS_DIFF_OFFSETS` sets the list; a
  control must match at every offset: more than half of each side's figures over the name counts equal one of the other
  side's to within 0.001%, and the highest patched figure is at most 2.5% above the highest pristine one; the T5a correctness
  corpus runs once per runner. The rows the Approval section names but the list does not (`bigint_parse_hex/16`, `map_has_short_keys` at every size, `map_has_string/16`, `string_trim_both_run/16`,
  `ab_resize/2047` and `/2049`, `ta_copywithin/2047` and `/2049`, `ab_transfer/2047` and `/2049`) sit within the default
  budget.
- The hash tables use a per-runtime key (Amendment, 2026-12-09), so fuel varies by a few steps between runs and results do
  not. A verb keeps the unkeyed hash until it is redeployed.
- About 6 MB of vendored source in git, and more at each bump. Every `rquickjs` bump becomes a rebase of the series
  until upstream absorbs it. cargo-deny no longer matches RustSec advisories against `rquickjs-sys` (a path crate);
  `rquickjs` is still matched, and the weekly watch already judges GitHub advisories against both.
- The weekly watch reads the vendored `quickjs.h` and reports when a series PR has merged upstream.
- New opt-in gates: a differential and cost run of the pristine against the patched runner, and an
  AddressSanitizer run of quickjs-ng with the series, both required at every series change and bump.

## Channel reach

None of the channels sees the polling: the HTTP API, discovery, the error codes, the OpenAPI document, the `restact mcp`
bridge and the `plugins/` skills are unchanged, since restactd meters fuel and a verb cannot observe where the handler runs.
The consumers are third-party hosts that run the runner without fuel, through the runner artifact and its README. The
out-of-memory behaviour of the 0.15 base is ADR-0179's channel reach.

## Residual risk

- **Follow-up paths still escape on a fuel-less host until their own fixes land:** compiling a large or crafted
  source (`eval`, `new Function`, `new RegExp`), a compare or hash over a shared rope (up to about a second per
  operation), property access through a long prototype chain.
- **Unaudited areas.** `Date.parse`, the bytecode emitter and optimizer, modules, WeakRef and
  FinalizationRegistry, GC internals and libunicode case conversion were not swept. One collection pass measured
  about 7M fuel over 1,000 live results of 254 captures, 11.0M between clock reads (#1473). The inventory and the
  bump audit bound the list; they do not prove it complete.
- **Linear leaves.** A single linear pass in leaf code that only charges after it returns (libunicode's
  decomposition, or the copy of a moved ArrayBuffer realloc, for example) can run one
  heap-bounded pass, under about half a second, without a clock read.
- **One moved ArrayBuffer copy (accepted, Chris, 2026-11-18).** 0027 charges the copy of a moved `resize` or
  `transfer` realloc at the exit, so a loop of moves is charged, but the one copy in flight runs inside the
  allocator first: a gap of about 13.6M fuel for a ping-pong of 12 MiB blocks, 15.7M when the grow is zeroed in 1 MiB
  pieces, against `MAX_GAP_FUEL` of 10M. It is one copy and does not grow with the loop.
- **The keyed hash is unproven against an adaptive attacker,** and an unredeployed verb has none (Amendment, 2026-12-09).
- **A new abort path is attacker-timed.** A bug on an exit path is memory corruption inside the runner's wasm
  instance. It grants no authority (every capability is checked host-side against the caller), and each
  invocation gets a fresh instance under both real hosts. An embedder that pools one instance across principals
  inherits a cross-call exposure from any runner memory bug; the review checklist and the AddressSanitizer run
  target these paths.
- **Calibration is per build.** A different compiler or optimisation level changes fuel per unit. The floor sits
  twice above `MIN_FUEL_PER_TICK` and twenty times above the hard limit the pinned product implies; the target
  range sits 2.5 to 10 times under the ceiling. JIT hosts run at their own speed per wasm instruction, so the
  bound is in work, not time.
- **Third-party code before upstream review.** The backports may change before upstream merges them; the bump takes upstream's final form.

## References

ADR-0024 (the runner, sub-decision 4), ADR-0147 (attested codes), ADR-0167 (the tick cap from the embedder),
ADR-0171 (the per-call heap cap), ADR-0172 D5 (a script verb runs on its record's runner). restactd#1349, #906,
#207, #818, #1308, #1674, #2035, #2036. quickjs-ng #1674, #1756, #1791, #1856, #1857, #1871.
