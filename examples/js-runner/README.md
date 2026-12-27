# js-runner

restactd runs JavaScript verbs in this trusted QuickJS component ([ADR-0024](../../spec/decisions/0024-js-scripting-embed-interpret.md)).
To build it, install cargo-component and the wasm32-wasip2 Rust target, then run
`scripts/build-js-runner.sh` from the repository root. The script prints the output path.

If you embed the runner in another host, create a fresh instance for each call. The runner reads
the frame described in `src/lib.rs`. The reference host builds it in `host/src/wasm_exec/frame.rs`.
See the per-call heap cap below if you need a smaller heap.

## Hosting the runner

Leave `wasi:cli/environment` empty unless you need to lower the tick limit described below.

### `RESTACT_JS_MAX_TICKS`

If your host lacks Wasm fuel metering, set this variable to lower the runner's CPU limit.
Each call to the QuickJS interrupt handler counts as one tick, roughly every 10,000 poll points.

| Value | Result |
|---|---|
| unset, or empty after trimming ASCII whitespace | the built-in cap (4,000,000 ticks) |
| a positive integer (`[0-9]+`, leading zeros fine) | the lower of the value and the built-in cap; a value above it is clamped, never raised |
| `0`, a sign, a decimal point, an exponent, a hex prefix, a non-ASCII digit, or anything else | every frame, run and validate, fails with `internal`; the script is never evaluated |

- Set the variable once at most. If it appears twice, libc uses the first value.
- Exceeding either the configured or built-in limit returns `cpu-budget`.
- The value is read on each frame, but the WASI libc caches the environment per instance, so present the
  same environment for an instance's whole life. A fresh instance per invocation satisfies this.
- The time between ticks depends on the workload. Under jco, a simple loop takes roughly 50 microseconds
  per tick. A loop with many function calls can take about 15 times as long. Measure on your platform
  and keep a wall-clock limit too. The table below shows where long gaps can occur.
- Never forward the host process's own environment to the instance.
- restactd gives every guest an empty environment, so the value has no effect there; tune
  `RESTACT_MAX_VERB_FUEL` instead.

### Random bytes

The runner imports `wasi:random/random`. QuickJS draws a per-runtime key for its hash tables (ADR-0182, "A seeded
engine") and a seed for `Math.random` from it, so the source must be unpredictable.

- A runtime draws 56 bytes in one `get-random-bytes` call and each context 8 more; an instance serves one call, so every
  call gets fresh values. The draws are not shared, and a `Math.random` output reveals nothing of the key.
- `crypto.getRandomValues` and `crypto.randomUUID` draw through the same import, at most 256 bytes a request: a view of up
  to 65,536 bytes is filled in chunks of 256, and `randomUUID` is one 16-byte draw.
- A host that caps the size of a `get-random-bytes` request must allow at least 256 bytes (56 for a call that never uses
  `crypto`). wasmtime traps on a request over its cap, which ends the call. restactd's `RESTACT_WASI_MAX_RANDOM_BYTES` has a
  floor of 256 for this reason.
- Fix the source only to compare fuel exactly between two builds. A fixed source makes the keyed hash predictable.
- The hash layout depends on the key, so a script's fuel can differ by a few steps between instances of the same build.

### Native builtins and the interrupt

The runner's QuickJS is a vendored, patched copy ([ADR-0182](../../spec/decisions/0182-patched-quickjs-builtins-honour-the-interrupt.md),
`quickjs/README.md`). Its native builtins charge the interrupt counter by the work they do, so the handler runs
within about 10M fuel of work between clock reads instead of whenever a builtin returns. The exceptions are
the residuals in `quickjs/POLL-INVENTORY.md`, each tracked by an issue. A fuel-less embedder still needs its own
wall-clock bound for them.

- **Load-time canary.** With a tick cap of 1, `Array.prototype.copyWithin.call({length: 2**53-1}, 0, 1)` must
  answer `cpu-budget` within a second. A runner without the patches runs it for years, so a pinned or swapped
  runner that fails the canary is not this build.
- **The runner's sha256 changes with each change to the patch series.** An embedder that pins the runner by
  hash re-pins it, and checks the canary against the new build.
- **An uncatchable error is never turned into a value.** A tick-cap trip, a stack overflow and a script-built `InternalError` pass through
  every builtin that catches an error (ADR-0179 D9), so a script never runs after one; the call ends with the matching code.
- **A stopped call ends with its own code.** After a trip, a stack overflow or a refused allocation no host import acts on a script value:
  every host import that takes an argument checks the stop after converting it, and the answer is read only when none was raised.
- restactd keeps running a deployed JS verb on the runner it was deployed with (ADR-0172 D5), so the polling patches need
  no action; redeploying a verb moves it to the new runner, which the keyed hash needs.

### The clock-trap contract

A host with no fuel or epochs ends a call by making `wasi:clocks/monotonic-clock.now` trap at its deadline, so what
the runner does around that import is part of its interface.

- Every interrupt-handler call reads `monotonic-clock.now`, the one that follows a stack overflow included. The
  reads a script makes itself through `performance.now()` only add read points.
- A trap in that import ends the instance wherever the read happens: in script callbacks a builtin makes, in
  `Error.prepareStackTrace` and `Error.stackTraceLimit` hooks, at the poll that trips the tick cap, after the heap cap
  refused an allocation, and after a stack overflow.
- Script cannot catch it, run on after it, or call back into the instance.
- An embedder whose import suspends (JSPI) and then throws should get the same end: the runner has no
  exception-handling instructions (`wasm-tools print` shows no `try_table`, `catch` or `throw`), so nothing in it
  can catch an exception thrown at the import. No test here runs a JSPI host.
- An instance serves one call, so none is reused after a trap. QuickJS has been interrupted mid-operation, so its
  state is not one a later call can rely on.
- The largest fuel between two reads, per class of work, is in the table below, regenerated for each build with
  `make js-gap-figures`.

`host/tests/js_runner_clock_trap.rs` pins each of those places under a Wasmtime trap in the import, and
`host/tests/js_runner_clock_poll.rs` pins the reads.

### Largest gaps between clock reads

If you check the deadline every K interrupt ticks, use this table to estimate how much work can happen
between checks. Each row shows the largest measured fuel use between two reads of `monotonic-clock.now`
for one workload. Run `make js-gap-figures` to regenerate the table for your build. The stamp identifies
the measured runner. The workload classes come from `quickjs/POLL-INVENTORY.md`.

<!-- js-gap-figures:begin -->
Runner sha256 `cba55b869674eec1f4531b193b85cd56f3a53c4c329b13bfbe2cdd8ceff2227e`, measured 2026-12-17. Fuel is Wasmtime's, counted at each `monotonic-clock.now` import call from the first `log` after the operands are built to a loop that follows the stretch. A row above the 10M ceiling of ADR-0182 D3 is a residual, named by the open issue that owns it; a row no issue owns is one this runner's code must close.

| Class | Issue | Workload | Largest fuel between reads | At Cloudflare scale (estimate) |
|---|---|---|---:|---:|
| control | - | arithmetic loop, 5M iterations | 5.3M | 950 us |
| allocating interpreted loop | #1490 | {a:1} per iteration | 11.7M | 2.1 ms |
| allocating interpreted loop | #1490 | [1,2] per iteration | 9.9M | 1.8 ms |
| allocating interpreted loop | #1490 | 'a'.split('ab') per iteration | 11.2M | 2.0 ms |
| flat concatenation | #1490 | 4,000 chars + 1 narrow char, 20k times | 29.5M | 5.3 ms |
| flat concatenation | #1490 | 4,000 chars + 1 wide char, 20k times | 349.1M | 62.8 ms |
| typed array from array-like | #1871 | new Uint8Array({length: 4 << 20}) | 7.1M | 1.3 ms |
| typed array from typed array | #1871 | new Float64Array(u8), u8 of 2 Mi | 8.4M | 1.5 ms |
| typed array from array-like | #1871 | new Float64Array(a), a an Array of 128 Ki with no iterator | 9.1M | 1.6 ms |
| typed array from typed array | #1871 | new BigUint64Array(b), b a BigInt64Array of 512 Ki | 8.0M | 1.4 ms |
| TypedArray.from | #1871 | Uint8Array.from({length: 4 << 20}) | 7.3M | 1.3 ms |
| TypedArray.from | #1871 | Uint8Array.from(u8), u8 of 128 Ki | 9.2M | 1.7 ms |
| GC over a large live source | #1473 | new Float64Array(a), a an Array of 512 Ki with no iterator | 25.8M | 4.6 ms |
| GC over a large live source | #1473 | Uint8Array.from(u8), u8 of 2 Mi | 88.8M | 16.0 ms |
| Array with | #1872 | with on an array-like of 64 Ki indices | 7.1M | 1.3 ms |
| GC over a large live source | #1473 | with on a dense array of 512 Ki | 30.1M | 5.4 ms |
| Array toSpliced | #1872 | toSpliced on an array-like of 64 Ki indices | 7.1M | 1.3 ms |
| GC over a large live source | #1473 | toSpliced on a dense array of 512 Ki | 30.1M | 5.4 ms |
| Array toSorted | #1872 | toSorted on an array-like of 64 Ki indices | 4.8M | 865 us |
| string_buffer_realloc | #1578 | String.raw of an array-like of 1 Mi indices, a 9 Mi char result | 13.7M | 2.5 ms |
| String.raw | #1872 | String.raw of 60,000 indices and as many substitutions | 7.7M | 1.4 ms |
| TypedArray join | #1872 | join of a Uint8Array of 2 Mi | 9.2M | 1.7 ms |
| TypedArray join | #1872 | join of a Float64Array of 512 Ki | 2.9M | 526 us |
| TypedArray slice | #1872 | slice of 1 Mi into a Float64Array through a species | 6.3M | 1.1 ms |
| GC over a large live source | #1473 | Object.keys of one object of 200k properties, the call JSON.stringify opens with | 22.9M | 4.1 ms |
| GC over a large live source | #1473 | one for-in over an object of 200k properties, up to its iterator's free at the loop's end | 23.1M | 4.2 ms |
| GC over a large live source | #1473 | JSON.stringify of one object of 200k properties | 22.9M | 4.1 ms |
| huge free | #1489 | drop the array Object.keys returned for 200k properties | 10.8M | 1.9 ms |
| huge free | #1489 | drop the array Object.keys returned for 200k integer keys | 44.6M | 8.0 ms |
| GC over a large live source | #1473 | JSON.stringify of one object of 200k integer keys | 19.4M | 3.5 ms |
| rope flatten | #1489 | mixed-width rope of 512 Ki chars, one flatten | 18.9M | 3.4 ms |
| string_buffer_widen | #1489 | unescape('a' x 4 Mi + '%u0100') | 138.4M | 24.9 ms |
| long flat compare | #1489 | two equal 8 Mi narrow strings | 18.9M | 3.4 ms |
| huge free | #1489 | drop an array of 256k split pieces | 59.2M | 10.7 ms |
| huge free at teardown | #1489 | return with an array of 256k split pieces live, from the last read to the return | 59.4M | 10.7 ms |
| script compile | #1648 | new Function of 200k statements (1.6 MB) | 1992.8M | 358.7 ms |
| regexp compile | #1648 | 16,000 forward named back-references | 18.9M | 3.4 ms |
| hash chain | #1674 | 2,988 crafted 4-char keys of one hash: add them, then look up an absent one | 7.6M | 1.4 ms |
| TextDecoder | #2198 | decode of a Uint8Array of 8 Mi ASCII bytes | 1.6M | 289 us |
| TextDecoder | #2198 | decode of 6 Mi bytes of three-byte sequences, a wide result of 2 Mi chars | 3.8M | 687 us |
| TextEncoder | #2198 | encode of a narrow string of 4 Mi chars | 3.1M | 550 us |
| TextEncoder | #2198 | encode of a wide string of 2 Mi chars | 4.5M | 804 us |
| TextEncoder | #2198 | encodeInto of a narrow string of 4 Mi chars into 4 MiB | 2.8M | 503 us |
| TextDecoder | #2198 | decode of 4 Mi bytes of 0xff, a wide result of 4 Mi replacement characters | 3.4M | 612 us |
| TextDecoder | #2198 | first read of the 4 Mi char string a decode returned (a rope of its pieces) | 4.5M | 815 us |
| TextEncoder | #2198 | encode of a string of 2 Mi lone surrogates | 3.7M | 659 us |
| TextEncoder | #2198 | encode of 1 Mi astral characters (2 Mi chars of surrogate pairs) | 4.2M | 762 us |
| crypto.getRandomValues | #2198 | getRandomValues of a Uint8Array of 64 KiB | 1.6M | 289 us |
| URL | #2198 | parse of a 16 KiB path (the input limit) | 2.5M | 446 us |
| URL | #2198 | parse of a 16 KiB path of spaces, each encoded to three bytes | 3.3M | 603 us |
| URL | #2198 | parse of 4,096 astral characters against a base (16 KiB of UTF-8, each pair encoded to twelve bytes) | 3.3M | 585 us |
| URL | #2198 | parse of a 16 KiB query | 2.4M | 435 us |
| URL | #2198 | parse of a 16 KiB fragment | 2.4M | 438 us |
| URL | #2198 | parse of 8,192 two-byte characters against a base (16 KiB of UTF-8, 48 KiB encoded) | 3.4M | 610 us |
| URL | #2198 | parse of 5,461 three-byte characters against a base (16 KiB of UTF-8, 48 KiB encoded) | 3.3M | 596 us |
| URL | #2198 | parse of 8,192 two-byte characters against a 16 KiB ASCII base (the base and the input are two parses) | 3.5M | 627 us |
| URL | #2198 | canParse of a host of one 2,000-digit punycode label (refused by the host scan before it is parsed) | 1.6M | 289 us |
| URL | #2198 | parse of a 255-character host of four 63-character xn-- labels, each decoding to 57 characters (accepted) | 2.0M | 351 us |
| URL | #2198 | parse of a 255-character host of four 63-character xn-- labels of 59 digits each, each decoding to 59 characters (accepted) | 2.0M | 353 us |
| URL | #2198 | parse of a 251-character host of four xn-- labels of 41 characters each inserted at the front of the last (accepted) | 1.9M | 343 us |
| URL | #2198 | parse of a 255-character upper-case host of four 63-character labels (accepted) | 1.8M | 321 us |
| URL | #2198 | parse of a host of 255 percent-escaped upper-case letters (765 characters, accepted) | 1.8M | 317 us |
| URL | #2198 | parse of a host of 128 one-character labels (255 characters, accepted) | 1.6M | 293 us |
| URL | #2198 | parse of a host of 31 xn-- labels of 7 characters (247 characters, accepted) | 1.8M | 320 us |
| URL | #2198 | read of origin of a blob URL whose inner host is one 2,000-digit punycode label (refused by the host scan, "null") | 1.6M | 289 us |
| URL | #2198 | read of origin of a blob URL whose inner host is four 63-character xn-- labels (accepted) | 1.7M | 308 us |
| URL | #2198 | parse of a 16 KiB host of 15 punycode labels of 1,000 digits each (refused by the host scan before it is parsed) | 2.6M | 469 us |
| URL | #2198 | parse of a 16,300-character upper-case host (refused by the host scan before it is parsed) | 2.3M | 419 us |
| URL | #2198 | read of origin of a blob URL whose inner host is 15 punycode labels of 1,000 digits each (refused by the host scan, "null") | 2.6M | 466 us |
| URL | #2198 | read of origin of a blob URL whose path is 17,100 characters once percent-encoded (over the input limit, "null") | 1.6M | 289 us |
| URL | #2198 | read of origin of a blob URL whose inner URL has a 16,000-character path (accepted) | 2.6M | 462 us |
| URL | #2198 | read of origin of a blob URL whose inner path is 1,700 three-byte characters, 15,300 characters once percent-encoded (accepted) | 2.7M | 495 us |
| URL | #2198 | read of origin of a blob URL whose inner path is 16,360 characters that each encode to three (accepted) | 3.3M | 600 us |
| URL | #2198 | read of origin of a blob URL whose inner URL is a blob URL of 16,375 characters (opaque, not parsed again) | 4.9M | 888 us |
| URL | #2198 | parse of a non-special opaque path of 8,190 two-byte characters (16 KiB of UTF-8) | 3.7M | 663 us |
| URL | #2198 | parse of a non-special opaque path of 16,379 spaces | 4.9M | 888 us |
| URL | #2198 | parse of a non-special opaque path of 16,378 C0 controls, each encoded to three | 5.1M | 921 us |
| URL | #2198 | parse of a non-special opaque path of 4,095 astral characters (16 KiB of UTF-8) | 3.1M | 566 us |
| URL | #2198 | parse of a non-special query of 16,378 characters that each encode to three | 3.2M | 585 us |
| URL | #2198 | parse of a non-special fragment of 16,376 C0 controls, each encoded to three | 3.4M | 605 us |
| URL | #2198 | parse of a non-special hierarchical path of 16,376 characters that each encode to three | 3.3M | 597 us |
| URL | #2198 | parse of a special path of 16,375 characters that each encode to three | 3.3M | 597 us |
| URL | #2198 | parse of a non-special opaque path of 5,460 three-byte characters (16 KiB of UTF-8) | 3.3M | 602 us |
| URL | #2198 | parse of a non-special opaque path of 16,378 tabs around one character (all removed) | 2.1M | 375 us |
| URL | #2198 | parse of a fragment against a base that is a non-special opaque path of 8,190 two-byte characters (the base is parsed first) | 3.3M | 601 us |
| URL | #2198 | parse of an 8,191 two-byte character fragment against a short non-special opaque base | 3.4M | 606 us |
| URL | #2198 | parse of a fragment against a base that is a non-special opaque path of 16,378 C0 controls (the base is parsed first) | 4.8M | 859 us |
| URL | #2198 | parse of a non-special opaque path of 4,096 two-byte characters among 8,188 ASCII ones | 4.3M | 777 us |
| URL | #2198 | parse of a non-special opaque path of 4,096 two-byte characters among 8,186 spaces | 4.3M | 777 us |
| URL | #2198 | parse of a non-special opaque path of 4,096 two-byte characters among 8,186 C0 controls | 4.4M | 792 us |
| URL | #2198 | parse of a non-special opaque path of 2,048 three-byte characters among 10,234 C0 controls | 4.5M | 804 us |
| URL | #2198 | parse of a non-special opaque path of 2,048 astral characters among 8,186 C0 controls | 4.1M | 740 us |
| URL | #2198 | parse of a non-special opaque path of 2,048 three-byte characters among 10,236 ASCII ones | 4.3M | 780 us |
| URL | #2198 | parse of a non-special opaque path of 2,048 astral characters among 8,188 ASCII ones | 4.0M | 725 us |
| URL | #2198 | parse of a special path of 4,096 two-byte characters among 8,183 ASCII ones | 2.7M | 490 us |
| URL | #2198 | parse of a 16 KiB user name of C0 controls (the search's dearest place) | 6.7M | 1.2 ms |
| URL | #2198 | parse of a 16 KiB user name of 12,918 C0 controls, 556 tab-newline pairs, 2,881 dots and 19 letters (the search's dearest input) | 7.1M | 1.3 ms |
| URL | #2198 | parse of a user name and a password of 8,186 C0 controls each | 6.7M | 1.2 ms |
| URL | #2198 | canParse of a 16 KiB path | 2.5M | 446 us |
| URL | #2198 | read of href, a 16 KiB URL | 1.9M | 342 us |
| URL | #2198 | set of search to a 16 KiB query | 2.3M | 416 us |
| URL | #2198 | first read of searchParams of a URL with a query of 4,000 pairs | 2.2M | 401 us |
| URLSearchParams | #2198 | parse of a string of 128 Ki pairs (512 KiB) | 3.6M | 644 us |
| URLSearchParams | #2198 | parse of one 4 MiB value | 5.1M | 917 us |
| URLSearchParams | #2198 | parse of one value of 1 Mi percent-escapes (3 MiB) | 4.0M | 728 us |
| URLSearchParams | #2198 | parse of 4 Mi plus signs | 5.1M | 917 us |
| URLSearchParams | #2198 | parse of 4 Mi ampersands | 3.2M | 580 us |
| URLSearchParams | #2198 | parse of 1 Mi invalid percent-encoded bytes | 4.0M | 728 us |
| URLSearchParams | #1489 | conversion of a wide string of 2 Mi characters | 33.9M | 6.1 ms |
| URLSearchParams | #2198 | toString of 128 Ki pairs | 1.8M | 330 us |
| URLSearchParams | #2198 | toString of one 4 MiB value | 1.6M | 289 us |
| URLSearchParams | #2198 | toString of one 1 Mi value of characters that each encode to nine bytes | 1.7M | 313 us |
| URLSearchParams | #2198 | sort of 128 Ki pairs | 6.0M | 1.1 ms |
| URLSearchParams | #2198 | sort of two 1 Mi names that differ at their last character | 2.1M | 372 us |
| URLSearchParams | #2198 | append to the list of a URL whose query has 4,000 pairs | 2.7M | 494 us |
| URLSearchParams | #2198 | append to the list of a URL whose query is 16,000 characters (the rewrite sets the query again) | 1.6M | 292 us |
| URLSearchParams | #2198 | append of 64 KiB to the list of a URL, refused past the 16 KiB query limit | 3.2M | 579 us |
| URLSearchParams | #2198 | has of a needle against six 1 MiB names that differ from it only at the last character | 3.2M | 580 us |
| URLSearchParams | #2198 | get of one 4 MiB value | 1.6M | 289 us |
| URLSearchParams | #1489 | construction from 64 Ki pairs of a sequence | 10.8M | 2.0 ms |
| URLSearchParams | #1489 | forEach over 128 Ki pairs with an empty callback | 10.6M | 1.9 ms |
| prototype chain | #1676 | read a missing property through a chain of 100k objects | 6.2M | 1.1 ms |
| prototype chain | #1676 | setPrototypeOf cycle check over a chain of 100k objects | 2.5M | 452 us |
| TypedArray sort tail | #1675 | Float64Array of 512 Ki, already sorted | 421.6M | 75.9 ms |
| JSON.parse text | #1874 | text of 300 strings of 4,096 chars (1.2 Mi chars), the source converted to UTF-8 | 8.0M | 1.4 ms |
| JSON.parse text | #1874 | text of 300 strings of 4,096 Latin-1 chars (1.2 Mi chars), two bytes each in UTF-8 | 8.0M | 1.4 ms |
| JSON.parse text | #1874 | text of 300 strings of 4,096 wide chars (1.2 Mi chars) | 7.7M | 1.4 ms |
| JSON.parse text | #1874 | one object of 200k integer-named properties (2.7 Mi chars), the result kept | 9.2M | 1.7 ms |
| huge free | #1489 | drop the object JSON.parse returned for 200k integer-named properties | 15.7M | 2.8 ms |
| JSON.parse string literal | #1874 | one ASCII string literal of 1 Mi characters | 8.0M | 1.4 ms |
| JSON.parse string literal | #1874 | one Latin-1 string literal of 1 Mi characters, two bytes each in UTF-8 | 8.0M | 1.4 ms |
| JSON.parse string literal | #1874 | one wide string literal of 1 Mi characters | 8.7M | 1.6 ms |
| Property and atom table growth | #2088 | one object of 100k string-named properties (1.1 Mi chars), the result kept | 10.1M | 1.8 ms |
| huge free | #1489 | drop the object JSON.parse returned for 100k string-named properties | 33.6M | 6.1 ms |
| JSON.parse reviver | #1874 | reviver over an array of 5,000 elements | 5.9M | 1.1 ms |
| JSON.parse reviver | #1874 | reviver over an array of 50,000 elements | 6.0M | 1.1 ms |
| JSON.parse reviver | #1874 | reviver over an object of 5,000 properties | 5.2M | 935 us |
| JSON.parse reviver | #1874 | reviver over an object of 5,000 integer-named properties | 7.0M | 1.3 ms |
| Proxy own keys | #1874 | Object.keys of a Proxy of 5,000 keys with a getOwnPropertyDescriptor trap | 8.1M | 1.5 ms |
| Proxy own keys | #1874 | JSON.stringify of a Proxy of 5,000 keys with a getOwnPropertyDescriptor trap | 8.1M | 1.5 ms |
| Proxy own keys | #1874 | Reflect.ownKeys of a Proxy of 5,000 keys (no descriptor reads) | 4.8M | 872 us |
| JSON.parse text | #1874 | 4 Mi spaces inside an array | 8.0M | 1.4 ms |
| JSON.parse text | #1874 | a number of 1 Mi digits | 8.0M | 1.4 ms |
| JSON.parse text | #1874 | a number of 1 Mi fraction digits | 8.0M | 1.4 ms |
| JSON.parse numbers | #1874 | 10,000 numbers of 17 digits and an exponent of 300 | 6.5M | 1.2 ms |
| JSON.parse numbers | #1874 | 30,000 numbers 1e-300 | 4.1M | 745 us |
| JSON.parse numbers | #1874 | 5,000 numbers 1e500 | 8.0M | 1.4 ms |
| JSON.parse numbers | #1874 | 2,000 integers of 600 digits and an exponent of -100 | 8.0M | 1.4 ms |
| JSON.parse numbers | #1874 | 2,000 integers of 800 digits and an exponent of -300 | 8.0M | 1.4 ms |
| JSON.parse text | #1874 | a name of 1 Mi characters, a syntax error | 8.0M | 1.4 ms |
| JSON.parse text | #1874 | 4 Mi newlines before a syntax error, whose message names its line | 8.0M | 1.4 ms |
| huge free | #1489 | reviver replacing each of 20,000 objects, the parse records released and the replaced result freed as the call returns | 13.4M | 2.4 ms |
| huge free | #1489 | JSON.parse of 100,000 arrays with a reviver, the result dropped as the call returns | 69.8M | 12.6 ms |
| GC over a large live source | #1473 | JSON.parse of 50,000 arrays with a reviver that replaces each | 69.6M | 12.5 ms |
| GC over a large live source | #1473 | Object.entries of a Proxy of 5,000 keys with a getOwnPropertyDescriptor trap, the pair arrays it builds | 10.4M | 1.9 ms |
| Proxy own keys | #1874 | spread of a Proxy of 5,000 keys with a getOwnPropertyDescriptor trap | 7.6M | 1.4 ms |
| Proxy own keys | #1874 | Object.getOwnPropertyDescriptors of a Proxy of 2,000 keys with a getOwnPropertyDescriptor trap | 9.1M | 1.6 ms |
| Object copy | #1874 | spread of an object of 12,000 properties | 7.3M | 1.3 ms |
| Object copy | #1874 | Object.assign from an object of 12,000 properties | 7.4M | 1.3 ms |
| Object copy | #1874 | Object.getOwnPropertyDescriptors of an object of 2,000 properties | 7.5M | 1.4 ms |
| Object copy | #1874 | Object.freeze of an object of 30,000 properties | 9.1M | 1.6 ms |
| structuredClone | #2198 | clone of an array of 200k integers | 8.8M | 1.6 ms |
| structuredClone | #1473 | clone of an object of 100k string-named properties | 15.8M | 2.9 ms |
| structuredClone | #1473 | clone of a chain of objects nested 40,000 deep | 31.5M | 5.7 ms |
| structuredClone | #2198 | clone of an ArrayBuffer of 8 MiB | 2.0M | 358 us |
| huge free | #1489 | drop the copy structuredClone made of a chain nested 40,000 deep | 20.6M | 3.7 ms |
| structuredClone | #1473, #2198 | clone of a Map of 100k entries | 18.0M | 3.2 ms |
| structuredClone | #1473 | clone of an array of 30k Uint8Array views over one buffer | 33.5M | 6.0 ms |
| GC over a large live source | #1473 | Object.keys of one object of 100k properties (the call structuredClone makes for its key list) | 15.1M | 2.7 ms |
| GC over a large live source | #1473 | script builds a second chain nested 40,000 deep while the first is live (the allocation structuredClone makes for its copy) | 29.6M | 5.3 ms |
| huge free | #1489 | drop a chain of objects nested 40,000 deep that the script built | 20.6M | 3.7 ms |
| GC over a large live source | #1473 | script copies a Map of 100k entries through forEach and set (the work structuredClone does for its copy) | 13.9M | 2.5 ms |
| GC over a large live source | #1473 | script builds a second array of 30k Uint8Array views while the first is live (the allocation structuredClone makes for its copy) | 30.6M | 5.5 ms |
| rope flatten | #1489 | wide rope of 2 Mi chars, one flatten (what a URLSearchParams string argument is built from) | 33.9M | 6.1 ms |
| huge free | #1489 | drop an array of 128k small strings the script built (what a URLSearchParams list holds) | 30.2M | 5.4 ms |

The Cloudflare column assumes the issue's scale: one tick costs about 90 us there and the empty loop makes a tick every 0.5M fuel. It is an estimate, not a measurement on Cloudflare.
<!-- js-gap-figures:end -->

### A per-call heap cap

The runner's QuickJS heap is 24 MiB. A host with no memory limiter
of its own can lower the heap for one call by adding an options block to the frame
([ADR-0171](../../spec/decisions/0171-js-runner-per-call-heap-cap.md)). Bit `0x80` of the mode byte says a heap cap follows it:

```
[0x52 0x41] [mode | 0x80] [u32 LE heap cap, bytes] [u32 LE script length] [script] [input]
```

The low seven bits are the mode (`0x01` run, `0x02` validate, `0x03` HTTP run). Without the bit the frame is the
unchanged `[0x52 0x41] [mode] [u32 LE script length] [script] [input]`.

- Values above 24 MiB leave the default limit in place without an error.
- The floor is 1 MiB (1,048,576 bytes). A smaller cap, including 0, makes the frame malformed and the runner
  answers `internal`. Refuse a deploy limit below 1 MiB.
- The cap lasts for one call. In validate mode it also applies during compilation.
- A script that exhausts the heap fails with `memory-limit` and the message `script heap limit exceeded`, the
  same as at the default heap.
- Out of memory and every `InternalError` (`string too long`, for one) cannot be caught: no `catch` or `finally` runs. After
  the first refused allocation the engine ends the call at the next poll, when a native call returns and at the entry of a
  catch or finally handler, and the answer is `507` whatever the script returned. A script that catches or absorbs the
  failure and returns normally gets `507`, not its result (ADR-0179 D5 and D9).
- A refusal the engine ignores, such as an optional table resize near the cap, ends the call the same way, so a call whose
  script never failed can answer `507` once its heap is within a few allocations of the cap.
- A script's own `throw new InternalError()` is uncatchable too: its `catch`, `finally` and disposal are skipped, and the call
  ends `422` wherever it is raised, inside a `Promise` executor or a disposal included. Only a heap refusal turns a returned
  value into `507`.
- Any other option bit, or an unknown mode, is a malformed frame. Pin the runner build you encode against.
- restactd sends no cap. Its memory limiter binds a verb below 160 MiB, and the runner's declared maximum (next
  section) binds above it.

### Linear-memory maximum

The runner's core module declares a maximum of 2560 pages (160 MiB) on its linear memory, set by `build.rs`
(ADR-0171 D9). The heap cap bounds only the QuickJS heap; the frame, the copy of the input, the result and
allocator fragmentation live beside it. The figure is the largest peak of any successful call measured, a
roughly 47 MiB Latin-1 input that only `compose` can deliver (119 MiB), plus at least 25%.

- A call that reaches the maximum ends in `memory-limit` with `memory limit exceeded`, or in a wasm trap
  (`unreachable`). The embedder's process is unaffected.
- An embedder may bound a call lower with its own limiter. restactd does, at the verb's `mem_mb`.
- An instance serves one call. A second `invoke` on it returns `internal` ("a runner instance serves one call")
  before its frame is read, in every mode, so make a fresh instance for each call. QuickJS can write low linear
  memory when it cannot allocate, and only an instance that dies with the call keeps that from a later one.
- Check a build with `wasm-tools print js_runner.wasm | rg '^\s*\(memory'`; it prints `19 2560`.
