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
| 0102 | After the first refused allocation the engine ends the call at the next poll, on return from a native call and at entry to a catch or finally handler, a finally entered on a normal completion included (`OP_gosub`). An opcode that ignores a refusal lets straight-line bytecode run up to the next of those, with no call, loop or handler, and the answer is `507`; the opcode-level sites that ignore a refusal (`js_function_set_properties`, `js_closure`, `js_op_define_class`, `build_for_in_iterator`, `js_dynamic_import`, `reset_weak_ref`) are named in the patch body and ADR-0179 D9, which also names `OP_get_array_el` and `OP_get_array_el2`. A stack overflow keeps 0033's poll. | Ours; upstream's uncatchable out of memory error is not enough, since a few builtins take any exception (ADR-0179 D9). `JS_HasHeapRefused` and `JS_ResetStopping` are declared by the embedder. |
| 0103 | Throw an error made at context creation, marked uncatchable, where an error object cannot be allocated. | Ours; upstream throws a catchable `null` there. |
| 0104 | An uncatchable error passes through every builtin that catches an error and goes on: the Promise constructor, `Promise.try` and the combinators, the thenable job, the async-from-sync iterator, the async generator's resolve path, a typed-array define, an iterator close, `using` and disposable-stack disposal, `import()` and `Error.prepareStackTrace`. | Ours; upstream's handlers turn the error into a rejection, a `false` or a value (ADR-0179 D9). |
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
| 0105 | Compare a rope with a flat string under `==`, and a rope with a BigInt under `<`, `<=`, `>`, `>=`. | bellard/quickjs has both pieces (`156d981`); quickjs-ng's port of ropes (quickjs-ng#1324) left them out. |
| 0121 | Three embedder exports: `JS_DefineLazyGlobal` (a global whose value `init` builds on first access), `JS_ChargeInterrupt` (charge native work to the call's interrupt budget) and `JS_ConcatStringsOwned` (the `+` operator's rope-aware concatenation, both references taken). | Ours, written to stand alone for an upstream offer; no builtin changes, so the cost differential's rows do not move. None is declared in `quickjs.h`: the embedder declares them, as it does `JS_HasHeapRefused`. `JS_ChargeInterrupt` is the one part that rests on 0006's `js_poll_interrupts_n`. |
| 0122 | One embedder export: `JS_GetNativeErrorProto` (the realm's own prototype for a native error type, read from the engine's field). | Ours; no builtin changes, so the cost differential's rows do not move. Not declared in `quickjs.h`: the embedder declares it. |
| 0123 | Provide `Atomics` under `__wasi__`: the waiter list of `wait` and `notify` is compiled only with threads, so `wait` always throws the `TypeError` of an agent that cannot suspend and `notify` answers 0. | Ours. Each operation is constant work, so no poll or charge. |
| 0124 | Refuse an `Atomics` write to an immutable `ArrayBuffer` with the `TypeError` the other writers throw. | Ours; the base lacks the check. |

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
   commits, and run the runner's tests.
5. When the series is empty, delete the vendored tree, `SOURCE`, the `[patch]` and the workspace `exclude`.
   (`--check` fails on a tree with an empty series unless `SOURCE` says `ALLOW_EMPTY_SERIES=1`.)

## Embedder exports

Patches 0121 and 0122 add four functions to `quickjs.c`, none declared in `quickjs.h`; the runner declares them in `extern "C"` blocks.

- `int JS_DefineLazyGlobal(ctx, name, init, opaque, flags)` defines an autoinit property on the global object. `flags` is the `JS_PROP_CONFIGURABLE`, `JS_PROP_WRITABLE` and `JS_PROP_ENUMERABLE` of the property. The first read, assignment or descriptor query calls `init(ctx, opaque)` once and stores its value, or propagates its exception; a name nobody touches builds nothing, a global deleted unread never runs `init`, and redefining one, like assigning to it, runs `init` first. The existing autoinit ids keep two tag bits in the realm pointer and all four were taken, so the new id widens the field to three (a context pointer is 8-byte aligned by the arena or malloc, and the define asserts it). A failed `init` leaves the property reading `undefined` and `init` is not run again, as after any failed autoinit. A name that is already an own property of the global object, or a non-extensible global, returns `-1` with a `TypeError` pending (the engine's own `JS_DefineAutoInitProperty` would abort). `init` may touch the global object, unlike the engine's own autoinit functions: the property is a writable, configurable `undefined` placeholder while it runs and is found again after, and `init`'s value (with the requested attributes) replaces it only if it is still that placeholder, so a global `init` deleted or redefined stays as `init` left it.
- `int JS_ChargeInterrupt(ctx, units)` is `js_poll_interrupts_n`: it returns `0`, or `-1` with the pending uncatchable error when the handler stopped the script or an allocation was refused. This is the only part of 0121 that needs the weighted polls of 0006; an upstream tree without them would call the interrupt handler directly.
- `JSValue JS_ConcatStringsOwned(ctx, a, b)` is `JS_ConcatString`: a long operand makes a rope, so a run of appends is linear. It takes both references, on failure too.
- `JSValue JS_GetNativeErrorProto(ctx, n)` (0122) is the realm's own prototype for a native error type, the engine's `native_error_proto[n]` as a new reference. `n` is a `JSErrorEnum` number, which the engine keeps private, from 0 to `JS_NATIVE_ERROR_COUNT - 1` (0 EvalError, 1 RangeError, 2 ReferenceError, 3 SyntaxError, 4 TypeError, 5 URIError, then the other native types). It runs no script, so a cloned error's prototype is never one `Error.prepareStackTrace` or a replaced global chose.

The cells are `examples/js-runner/src/qjs_lazy_global_tests.rs` and, under a refused allocation, the `lazy_global_*`, `charge_interrupt_*` and `concat_strings_owned_*` cells of `tests/memlimit`. `scripts/quickjs-differential.sh` links the pristine runner against stubs of the four (the lazy global defined at once, a free charge, the engine's own concatenation, the engine's own field).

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
