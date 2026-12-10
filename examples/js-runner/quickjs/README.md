# Vendored rquickjs-sys

The JS runner (ADR-0024) embeds QuickJS through `rquickjs-sys`. This directory holds that crate as a committed copy
so the C that runs untrusted scripts is reviewed in this repository, and so a reviewed patch series can sit on top of
it (ADR-0182). `examples/js-runner/Cargo.toml` wires it in with `[patch.crates-io]`, and lists it under the
workspace `exclude` so clippy and the manifest guards never treat third-party code as a member.

| Path | What |
|---|---|
| `rquickjs-sys/` | The crate named by `SOURCE`, minus `EXCLUDE`, with `patches/*.patch` and then `crate-patches/*.patch` applied. Never edited by hand. |
| `SOURCE` | `key=value`: the crate, its version and sha256, the quickjs-ng commit it vendors, the files left out, and `ALLOW_EMPTY_SERIES` while the series has no patch yet. |
| `patches/NNNN-<slug>.patch` | The series: `git format-patch` output made in a quickjs-ng clone at `QUICKJS_NG_COMMIT`, paths relative to the quickjs-ng root, applied under `rquickjs-sys/quickjs/`. Each carries `Upstream:` and `License: MIT` trailers. |
| `crate-patches/NNNN-<slug>.patch` | A second series, relative to the crate root and applied there, for `build.rs` alone (ADR-0182). It only tells cargo which files the build compiles, so it never changes what is compiled or how. Each carries `Upstream:` and `License: MIT` trailers. |
| `POLL-INVENTORY.md` | Every audited loop and bulk call: where it is at the base commit, its class, the patch that polls it or the follow-up issue, and the test cells that cover it. Hand-written; update it with every series change. |
| `tests/bug1672/` | The tests the backported upstream PRs add for the hunks the series took, byte for byte as the PRs have them, under quickjs-ng's licence (MIT, `rquickjs-sys/quickjs/LICENSE`). From #1756 @ `95c68fb9b28eaa73c173cdba5530dce32dee29c8`: `Array.prototype.{concat,copyWithin,flat,join,reverse,sort}.js`. From #1857 @ `109ec0a2ebb01c5897a506d75ddf1a567e1ee45e`: `Array.prototype.sort-default-comparison.js`, `JSON.{parse,rawJSON,rawJSON-1,rawJSON-2,rawJSON-3,stringify}.js`, `TypedArray.prototype.set.js`. They are not part of the crate, and `check-quickjs-vendor` does not cover them; `make quickjs-upstream-test` copies them into upstream's `tests/bug1672/` before it runs the suite. |
| `tests/memlimit/` | The memory-limit cells: `memlimit-asan.c` fails the engine's allocator at every point of a script, a parse or a finalizer and checks that nothing crashes, leaks or hands script the exception marker; a few cells (a regexp recompiled during `replace`, an interrupt in `find`, a finalizer order) check a memory fix that needs no allocation failure. `run.sh` builds the vendored engine with clang under ASan and UBSan and runs one process per cell (`make quickjs-memlimit-asan`; ADR-0182). `cd4a9d4c_exception_value_not_stored` (a stored marker is a wrong value, not a memory fault, and the catch-all fix costs more than the budget, so it is left out) is skipped by name. |
| `../../../host/tests/js_runner_builtin_sweep.rs` | The generated builtin sweep (`make js-builtin-sweep`): a prelude walks the global object and every prototype reachable from script, each native function is called in a loop on a table of argument shapes (and on a long receiver or argument where length matters), and the largest fuel between two clock reads is read per function. A function over 10M fuel needs an entry in `js_runner_builtin_sweep.allow` that names an open issue; an entry whose function is under 10M fails the run. Required at every series change and bump, beside the differential and the ASan cells. |
| `LICENSE-rquickjs` | The rquickjs MIT notice (the crate ships none). QuickJS's own licence stays at `rquickjs-sys/quickjs/LICENSE`. |

Left out (`EXCLUDE`): the 2.8 MB prebuilt `vendor/wasi-libc/lib/libc.a` (the runner builds against the WASI SDK, never
this), the docs site, upstream CI files, the crate's `Cargo.lock`, and the version-control metadata files, which would
change what git tracks or ignores.

## Provenance and the series

`SOURCE` pins rquickjs-sys 0.15.0, which vendors quickjs-ng at `d06a85c` (48 commits past v0.18.0; `quickjs.h` says 0.18.0).
Upstream gained, in that range, a keyed hash (atoms, Map and Set, shapes, property tables), an uncatchable out of memory
(`90aa2c4`) and uncatchable InternalError (`db0fe52`), entropy for `Math.random` through `wasi:random/random`, and several
of the fixes this series used to carry. A patch whose fix upstream now has is dropped; one that upstream covers only in
part is reduced to what is left, and says so in its header.

| Patches | What | At `d06a85c` |
|---|---|---|
| 0001, 0006, 0009-0021, 0023, 0025, 0027-0032, 0034-0036, 0085 | The weighted interrupt poll and the polls and charges of the builtins ([POLL-INVENTORY.md](POLL-INVENTORY.md)). | Ours, rebased. 0013 passes the context to the interrupt handler, as upstream's callback now does. 0012 sits on upstream's `JS_IteratorNext1`. |
| 0080-0084 | Stack checks and an interrupt poll on paths the Telegram fork found. | Backports of John Preston's fork commits `57f61a1`, `a4727f8`, `5dfe7c8`, `cfb7229` and `5fd1959`. 0080 sits on upstream's `JS_IteratorNext1`. |
| 0002 | An uncatchable error runs no script while it is built or propagates. | Re-derived: a native-frame InternalError is marked before its backtrace is built. |
| 0003-0005 | Backports of the unmerged upstream PRs #1791, #1756 and #1857. | Rebased; still unmerged upstream. |
| 0007, 0008, 0024 | String search and comparison, and the hash of long strings and ropes. | Rebased onto upstream's `memchr` scan and cached string hash, with their units measured on this base (each patch body has the fuel per unit). The comparison, startsWith's and endsWith's one position included, keeps `string_common_len` where upstream calls `memcmp`, which costs 21 fuel a character against 2.26 on 8-bit strings and reports no mismatch position. |
| 0033 | The stack limit's overflow is uncatchable and polls at once. | Hand-ported onto upstream's `update_stack_limit`; 0102 generalises its forced poll. |
| 0102 | After the first refused allocation the engine ends the call at the next poll, on return from a native call and at entry to a catch or finally handler, a finally entered on a normal completion included (`OP_gosub`). An opcode that ignores a refusal lets straight-line bytecode run up to the next of those, with no call, loop or handler, and the answer is `507`; the opcode-level sites that ignore a refusal (`js_function_set_properties`, `js_closure`, `js_op_define_class`, `build_for_in_iterator`, `js_dynamic_import`, `reset_weak_ref`) are named in the patch body and ADR-0179 D9. A stack overflow keeps 0033's poll. | Ours; upstream's uncatchable out of memory error is not enough, since a few builtins take any exception (ADR-0179 D9). `JS_HasHeapRefused` and `JS_ResetStopping` are declared by the embedder. |
| 0103 | Throw an error made at context creation, marked uncatchable, where an error object cannot be allocated. | Ours; upstream throws a catchable `null` there. |
| 0022, 0026 | Mix the high bits of a number key's hash. | Dropped: `c8b37fa` keys every Map and Set key. |
| 0100 | Do not append in place to a string that is an atom. | Dropped: `5da8258` (quickjs-ng#1929) is in `d06a85c`; its cell stays. |
| 0040, 0044, 0048, 0049, 0054, 0094 | Fork and upstream use-after-free and slice fixes. | Dropped: `16ae782`, `4589fdb`, `b15a5f1`, `b3f3934`, `9520aeb`, `25a005b`. |
| 0096, 0097, 0098 | Three memory fixes of restactd#2036: a regexp recompiled by its own `lastIndex`, `find` releasing an element twice, `unicode_script()` failing. | Dropped: `3d5cb14`, `e22ce4d`, `081d50c`; their cells stay. |
| 0041 | Verify the return address of a finally block. | Reduced: `01df546` refuses `new super()`; the return-address check stays as defence in depth. |
| 0042 | Async generator return state and async module continuations. | Reduced: `a13b615` hides the continuations from `CallSite.getFunction()`; the state checks stay. |
| 0045 | A suspending opcode in a normal function's frame throws. | Reduced: `010d0fb` refuses `await using` in the parser; the runtime guard stays. |
| 0046 | Stop the compile at a closure variable that cannot be added. | Reduced: `c835951` and `691775b` carry the limits and the error flag; the index checks stay, since the read of `closure_var[-1]` happens before the flag is read. |
| 0047 | Take back a variable whose hash table cannot grow. | Reduced: `1a15283` sets the error flag; the undo of `var_count` stays. |
| 0037, 0038, 0043, 0050-0053, 0060-0074, 0086-0093 | Fork fixes for memory-limit and parser failures. | Carried (0038 and 0060 rebased by hand). |
| 0039 | Throw out of memory when a bytecode atom cannot be allocated. | Ours; in neither quickjs-ng nor the fork. |
| 0101 | Free the value `drop()` skips from a built-in iterator. | Ours; upstream leaks it. |
| 0104 | An uncatchable error passes through every builtin that catches an error and goes on: the Promise constructor, `Promise.try` and the combinators, the thenable job, the async-from-sync iterator, a typed-array define, an iterator close, `using` and disposable-stack disposal, `import()` and `Error.prepareStackTrace`. | Ours; upstream's handlers turn the error into a rejection, a `false` or a value (ADR-0179 D9). |
| 0105 | Fixed work charged where it is done, part 1: the compiler's entry and each function it builds, the pattern compiler and the backtrace. | Ours (ADR-0182, "Charging fixed work" below). |
| 0106 | Fixed work, part 2: a double's text, text to number, the own-property name list, property descriptors, the promise capability, `bind`, dates, typed-array and buffer construction, the Map and Set constructors, the Set methods and the error constructor. | Ours. |
| 0107 | Fixed work, part 3: array spread, object copy, string concatenation (a rope node, an append in place, a flat build and its widening copy) and the key strings `JSON.stringify` releases. | Ours. |
| 0108 | A comparison of two strings over 32 characters runs in chunks of 65,536 characters, looks at the tick between them and, when the handler asks to stop, stops the script the way a refused allocation does. | Ours (ADR-0179 D9). |

0065 fails a compile that leaves any exception pending, not only an uncatchable one, so a compile that left a plain value pending cannot succeed. An exception an embedder left pending on entry fails the compile too, which is the safe side; upstream's `api-test.c` leaves one once, and `tests/upstream-overrides/0003-raw-context-takes-its-pending-exception.patch` takes it first.
Numbers are final at merge, and gaps stay. 0095 (restactd#1578) is not in the series.

## Memory-safety fixes ported from the Telegram fork

Patches 0037, 0038, 0041 to 0043, 0045 to 0047, 0050 to 0053, 0060 to 0074, 0080 to 0084 and 0086 to 0093 carry the fixes of TelegramMessenger/quickjs, each credited as its own header has it (John Preston, except 0045 by Arseny271 and 0063 by Artem Kolnogorov; 0037 is ours, the same change as John Preston's `fe1216f`, found independently), published in
quickjs-ng/quickjs#1917 under "under a memory limit", for a script that fills the heap cap and so picks which allocation fails.
One patch is one fork commit (or two that touch the same lines) and its header names the commit and the author. Out of memory
is uncatchable, as in the fork: quickjs-ng `90aa2c4` came with the base, so the call ends `memory-limit` (ADR-0179). The one guard that
differs is the backstop for a native that returns an exception with nothing thrown: it throws an error marked uncatchable, as
patch 0002 does for an interrupt, so a returned marker never reaches script as an error (a native that stores the marker as a property value is the case the cd4a9d4c skip leaves open). It runs where an exception is read (`JS_GetException`, the
catch decision in `JS_CallInternal`), and the promise paths that would run a handler stop on it instead. Async generators and
async-from-sync iterators still reject with that error as an ordinary object. Two fork changes are left out because they cost more
than the 2% budget of `make quickjs-differential`: the catch-all refusal of the marker in the property stores (3 to 7% of
the fuel of `fill`, typed-array `set`, `concat`, splice and `JSON.parse`; its cell is skipped by name in `run.sh`) and the
bytecode hold in `js_regexp_exec` (1% of a global match, unreachable once the constructor refuses a RegExp without its own
`lastIndex`). `make quickjs-memlimit-asan` runs the cells; CI runs it on a change under this directory and nightly.

## Teardown, leak and parser fixes

Patches 0086 to 0093 are more Telegram-fork fixes: the teardown of a `WeakMap` entry keyed by a symbol, three leaks on
out-of-memory paths (`setPrototypeOf`, `Promise.allSettled` and `any`, a lazy prototype property assigned), and four
parser fixes (the 16-bit scope count, `f?.()` through `with`, the colon after a destructuring key, `yield` in the
first `using` declaration). quickjs-ng's own fix for freeing a `WeakMap` whose values are symbols (`25a005b`) is in the base, so
its patch, 0094, is gone. So are 0096 to 0098, quickjs-ng's fixes for a global regexp recompiled by its own `lastIndex`
while `replace` deletes its matches (`3d5cb14`), `find` and its three siblings releasing an element twice when an interrupt
stops the loop (`e22ce4d`), and `unicode_script()` jumping to itself when an allocation fails (`081d50c`); their cells stay.
None of the fixes in 0086 to 0093 is in the base.

Patch 0099 charges what `JSON.stringify` spends: the call itself (7,200 fuel), and the quoting of every string and key it writes,
which it now writes straight into the output buffer in chunks of 256 characters; the buffer's growth for a long output is a realloc
whose copy is charged after it, and a growth that widens it converts it in place in charged pieces.

## Charging fixed work

Some work is done whatever the size of the input: compiling, building a backtrace, formatting a number, making a name list. A loop of one
such call on a tiny input is charged only the interpreter's two or three units an iteration, so the fixed work is charged where it is done
(ADR-0182, Amendment of 2026-12-09). Two helpers do it, and both only debit the counter and poll nothing, so no function gains an exit
path and an error being built is never replaced by an interrupt:

- `js_debit_fixed_work(ctx, fuel)` takes fuel, charges nothing under `JS_POLL_FUEL_MIN` (450) and rounds the rest up to a whole unit.
- `js_debit_fixed_units(ctx, units)` takes units, for work of 400 to 800 fuel that the first would skip or round up.

A unit of fixed work is 400 fuel (`JS_POLL_FUEL_PER_FIXED_UNIT`), half the bulk rate: the call around the work (its arguments, the free of
its result, the loop) is charged only by the interpreter's polls, and at 400 a loop stays under the 10M ceiling when the charged work is
40% of an iteration or more. A charge is at most one tick and follows the function's early exits, so it never exceeds the work done. It
is made at the end of its site, after the work and after the error the site builds, never at entry: a debit at entry makes the next poll
land inside the site's own error path. No charge sits in the body of `JS_CallInternal`.

Each constant is at or under the least fuel its work costs on the runner build, measured as the marginal fuel of a call (the fuel of 60
calls less 20 in a loop, less the same for a control that does not do the work). Because the helper rounds up, a fixed constant is the
largest multiple of 400 that leaves a unit below the measure. Every constant has a cell that holds the loop over the floor of 3.5M fuel
between reads (`work_floor_cases` in `host/tests/js_runner_builtin_deadline.rs`), so a charge above its work shows as a gap under the
floor. The sites and their cells are rows of [POLL-INVENTORY.md](POLL-INVENTORY.md).

## The cost differential

`make quickjs-differential` (`scripts/quickjs-differential.sh`, `scripts/quickjs-differential-gate.sh`) runs the pristine and the patched
runner on the cost corpus and gates each row. Interpreter-only code must cost the same fuel to within 0.001% (the controls), a `for-of`
over a builtin iterator at most 0% (budget 1%), and a patched builtin at most 2% more: 2.5% on a 16-element input, where fixed per-call
work dominates, and 3% for string comparison, short-needle search and a global regexp replace with an empty replacement. The rows the
gate script names carry their own limit (each approved in ADR-0182's Approval). A row is gated on the overhead of the per-side medians over
eight heap offsets, not on one layout: QuickJS hashes heap addresses (the shape hash mixes in the prototype pointer, a Map or Set key
hashes its object pointer), so one layout moves a row's fuel, and the overhead, by 1 to 1.5 points with no change to the code. The script
builds both runners at each offset (0 to 112 bytes in steps of 16, a zero-initialised array appended to the same `quickjs.c` in both, so
the pad moves the `.bss` after it and the heap start), takes each side's median fuel over the offsets and gates patched minus pristine over
pristine. The two sides at one offset are uncorrelated, so they are not paired, and the offsets stay contiguous because pristine costs more
at odd multiples of 16 than at even ones. `QUICKJS_DIFF_OFFSETS` sets the list, a control must match at every offset, and the correctness
corpus runs once per runner.

## The check

`make check-quickjs-vendor` (in CI's static job) runs `scripts/quickjs-vendor.sh --check`: it fetches the pristine
`.crate` (cargo cache, else crates.io, whose URL is derived from the crate and version, never read from SOURCE; verified against `SHA256`, any mismatch fails closed), removes `EXCLUDE`,
applies the series with `git apply`, then the crate-level series (`crate-patches/`, at the crate root; it may change `build.rs` only, judged on its own change set), and requires the result to equal the tracked, untracked and ignored files under
`rquickjs-sys/`, byte for byte. It also checks the wiring: the `[patch]` entry, the workspace `exclude`, an `=`-pinned
`rquickjs`, and a lock entry for `rquickjs-sys` that is the path crate at `VERSION`. The last two catch the silent
fallback: after an `rquickjs` bump, a mismatched version makes cargo warn "patch was not used" and build the
unpatched registry crate.

`scripts/quickjs-vendor.sh --write` is the only way to change `rquickjs-sys/`.

## Changing a patch

Make the change in a quickjs-ng clone at `QUICKJS_NG_COMMIT`, regenerate the file with `git format-patch`, then
`scripts/quickjs-vendor.sh --write` and `--check`. Every prefix of the series must apply to the pristine commit and compile with
upstream's own warning flags, `-Wall -Wextra -Wno-sign-compare -Wno-unused-parameter` (the two classes its CMake build
disables and its own source warns on), with no warning the pristine source lacks. A patch touches only files the crate compiles (`quickjs.c`,
`libunicode.c`/`.h`, `libregexp.c`/`.h`, `cutils.h`); `--check` refuses a patch that touches anything else. The first patch
also deletes `ALLOW_EMPTY_SERIES` from `SOURCE`; `--check` fails while both exist. `--check` also refuses a crate patch that
touches anything but `build.rs` (a text edit to the existing file only: no binary hunk, mode change, or added or removed file),
and each series is held to its own allowlist: a C patch cannot reach `build.rs`, a crate patch cannot reach `quickjs/`.
The build script names every vendored C and header file in `cargo:rerun-if-changed` (`crate-patches/0001`), so cargo
reruns it, and rebuilds `libquickjs.a`, whenever one of them changes, for every target and cargo entry point; no manual
`touch` is needed.

## Bumping rquickjs

1. Bump `rquickjs = "=0.X.Y"` in `examples/js-runner/Cargo.toml`, and `VERSION`, `SHA256` (from the crates.io index)
   and `QUICKJS_NG_COMMIT` (the `sys/quickjs` submodule at the rquickjs release tag) in `SOURCE`.
2. In a quickjs-ng clone, `git am` the series onto the new commit, drop patches upstream has merged, resolve the rest,
   and regenerate with `git format-patch`.
   Re-read upstream's `build.rs` for compile inputs outside `source_files` and `header_files` (a new file, a new
   variable that picks the compiler or its flags) and name them in the crate patch.
   A crate patch is not `git format-patch` output from a quickjs-ng clone. Make it in a scratch directory holding
   `a/build.rs` (the new pristine file) and `b/build.rs` (your edit) with `git diff --no-index --no-prefix a b`, which
   `git apply` takes at the crate root, and put the commit-message header with the `Upstream:` and `License: MIT`
   trailers above the diff, as in `crate-patches/0001`.
3. `scripts/quickjs-vendor.sh --write`, then `--check`. Refresh `Cargo.lock` so `rquickjs-sys` is the path crate at the
   new version.
   Regenerate the T5a goldens from the pristine build (`UPDATE=1 make quickjs-differential`, which records them
   from the unpatched runner) and review the diff: a changed golden is an upstream behaviour change, never a patch
   effect.
4. Re-audit the loops added or changed in `quickjs.c`, `libunicode.c` and `libregexp.c` between the two upstream
   commits, and run the runner's tests, `make quickjs-differential`, `make quickjs-memlimit-asan` and
   `make js-builtin-sweep`. The sweep calls every native builtin the new engine exposes (a bump can add some) in a loop
   and fails on one that reads over 10M fuel between clock reads without a named, open issue in
   `host/tests/js_runner_builtin_sweep.allow`.
5. When the series is empty, delete the vendored tree, `SOURCE`, the `[patch]` and the workspace `exclude`.
   (`--check` fails on a tree with an empty series unless `SOURCE` says `ALLOW_EMPTY_SERIES=1`.)

## Stack and interrupt paths

A script runs inside the runner's stack cap and tick cap, and both rest on the engine's own checks, so a path the engine
leaves unchecked is a path out of the sandbox. Patches 0080 to 0084 close the ones the Telegram fork found: the stack check
in `JS_IteratorNext2`'s fast path and in the bound-function branch of `instanceof` (each level also takes a 256-byte slot of the
shadow stack, since these recursions barely move it and the wasm call stack would end first), `JS_GetFunctionRealm` and the weak-reference
reset walking a chain in a loop instead of recursing, and the interrupt poll on a taken `OP_with_*` branch. Patch 0085 is ours:
an interrupt or stack overflow that reaches an async generator's resume or a thenable job stays pending and ends the call,
where the engine used to reject a promise with it and let the script start the spin again. The other builtins that take a
pending error (the `Promise` constructor and combinators, the async-from-sync iterator) still swallow it, and the runner's
backstop ends the call there; the fork's runtime-wide pending flag is not taken. The runner never runs the promise job
queue itself, so a spinning job is reached only from the call that starts it.
