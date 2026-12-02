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
| `LICENSE-rquickjs` | The rquickjs MIT notice (the crate ships none). QuickJS's own licence stays at `rquickjs-sys/quickjs/LICENSE`. |

Left out (`EXCLUDE`): the 2.8 MB prebuilt `vendor/wasi-libc/lib/libc.a` (the runner builds against the WASI SDK, never
this), the docs site, upstream CI files, the crate's `Cargo.lock`, and the version-control metadata files, which would
change what git tracks or ignores.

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
