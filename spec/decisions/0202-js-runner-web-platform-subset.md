---
status: accepted
amends: [24]
summary: >-
  The JavaScript runner provides TextEncoder, TextDecoder, URL, URLSearchParams, structuredClone,
  crypto.getRandomValues and randomUUID, self, navigator.userAgent and reportError as lazy native globals, charged
  to the script heap and the interrupt counter, with no feature token or off switch. Every other web name stays out.
---
# ADR-0202 — The JavaScript runner provides a pure-computation subset of the web platform (restactd#2198)

**Status.** Accepted 2026-12-15; the rulings below by Chris Byrd, 2026-12-15 · **Date:** 2026-12-15 ·
**Amends:** ADR-0024 (the runner's globals), with a note on ADR-0182 (the engine exports) · **Feature token:** none (D8) ·
**Driven by:** restactd#2198, and restactd#2221 for the heap charge of `obj.getBytes()` ·
**Relates to:** ADR-0171, ADR-0172, ADR-0179, ADR-0182, ADR-0186, ADR-0094. No `wit/`, x-restact schema, registry or
draft change.

## Context

A JavaScript verb had no `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `structuredClone` or `crypto`. Bytes from
`obj.getBytes()` could not be read as text, `new URL(path, base)` and `structuredClone(state)` failed, and libraries such
as `uuid`, `nanoid` and `@noble/hashes` threw on load. Every call builds a fresh runtime, so what the runner installs
is paid by every call, and JavaScript source parses at about 1,080 fuel a byte, so a polyfill compiled per call costs
about a million fuel a kilobyte at first use.

Three limits shape the design. The 24 MiB script heap is the counting allocator under QuickJS only (ADR-0171, ADR-0179),
so Rust memory a script can multiply is invisible to it. Native work that runs between clock reads must stay under
about 10M fuel (ADR-0182 D3). Verb-visible globals are pinned exactly in `PINNED_GLOBALS`.

## Decisions

Rulings (Chris Byrd, 2026-12-15):

1. No feature token and no off switch (D8).
2. URL host names are IDNA ASCII-only: a non-ASCII host throws `TypeError`, an `xn--` host works (D11).
3. `EventTarget`/`Event`/`CustomEvent`, `AbortController`/`AbortSignal`, `Blob`/`File`, `Headers`, `performance.mark`/`measure`
   and the extra `console` methods stay out, with the reason in the guide (D1).
4. `structuredClone` refuses `SharedArrayBuffer` and a non-empty `transfer`.
5. A `URL` input (a constructor argument, a base, a setter value) is at most 16 KiB of UTF-8 (16,384 bytes, a lone surrogate
   counting three), one limit that is refused with `TypeError` past it (Chris Byrd, 2026-12-16; 16 KiB is the floor). The
   dearest parse a search of 1,746 inputs at the limit found costs 7.1M fuel between two clock reads, a user name of C0
   controls, tab-and-newlines and dots (2.9M under the 10M ceiling); a user name with a password costs 6.8M and no other place more than 5.1M. The search puts
   18 character classes in 13 places of a URL (the path, query and fragment of a special and of a non-special URL, the user
   name, the user name with a password, below the host, the base, the base with the input, a hierarchical path) in a grid of
   shares, 800 seeded random mixes and every ordering of the ten dearest; `make js-url-search` runs it.
6. A special-scheme `URL` host over 255 characters (percent-escapes decoded), or any `xn--` label in it over 63, is refused with
   the same `TypeError` before the `url` crate parses it (Chris Byrd, 2026-12-16; D11).

**D1 — The subset and the leave-out rule.** Added: `TextEncoder`, `TextDecoder` (UTF-8 only), `URL`, `URLSearchParams`,
`structuredClone` (no transfer), `crypto.getRandomValues` and `crypto.randomUUID` (no `subtle`), `self`,
`navigator.userAgent` (`"restactd"`) and `reportError`. The rule: a name is added when it is pure computation, small,
and has a producer or consumer inside one synchronous call. A name is left out when it needs an event loop or an I/O
source, reaches the host, the network, storage or a second execution engine, or has no use in one call. The reasons
(`fetch`, `Request`/`Response`, `XMLHttpRequest`, `WebSocket`, `Worker`: I/O and concurrency are capabilities;
timers and streams: no event loop; `MessageChannel`: no other realm; `FormData`, `Blob`, `File`: no consumer;
`CompressionStream`: decompression-bomb surface; `URLPattern`: routing is the host's job; `WebAssembly`: a second
engine; `Intl`, `Temporal`: megabytes of data; `Buffer`, `process`, `global`: Node APIs that would expose the
environment or flip libraries into Node mode; `localStorage`, `indexedDB`: storage is `obj`) are in
`docs/guides/javascript.md`. `crypto.subtle` is out by ruling; `crypto` is a plain object.

**D2 — Lazy install.** QuickJS patch 0121 exports `JS_DefineLazyGlobal`, an autoinit property on the global object,
the mechanism the engine uses for its own globals. A call that never touches a name pays an atom and a property slot.
`self` is a plain property; the other eight names are lazy and not enumerable.

**D3 — Heap.** Output strings and buffers are engine allocations. Rust memory a script can multiply (class payloads,
the parsed URL, the clone memo and frames, sort scratch, the strings converted from arguments) holds a phantom
`heap::Charge` that counts toward the 24 MiB cap and allocates nothing; a charge past the cap goes through the engine's
refused-allocation path, so the call ends `memory-limit` as for any engine allocation. A growing buffer is held by its
capacity, and the new block is held before it is allocated, because the old and new blocks of a reallocation are live
together; a converted string keeps its hold as long as it lives. A parsed URL's serialization is a `String` that the `url`
crate grows by doubling from its input's length. A parse (the constructor, `canParse`, `parse` and the `href` setter) holds,
before it starts, three times the most it can make (the input and twice its percent-encodable bytes, plus the base, which
bounds the final block at twice that and the old block beside it) and ends by copying the serialization to its exact length,
which is what the URL then holds. Any other setter, and the rewrite of a linked query, edits the URL in place in a `String`
whose capacity is its length, so it holds what the edit allocates: the block a growth moves the URL to, the copy of the tail
and of the input, and then the copy that shrinks it. A URL longer than `MAX_HREF` (three bytes of percent-encoding for each
of the 16 KiB of input bytes, plus 4 KiB: 53,248) is refused with `TypeError` "The URL is too long": a setter or a linked
rewrite that could pass it before it holds anything, a parse whose result passes it after the parse. The list a Map's or Set's `forEach` reports into is held by its capacity, the
new block first. The clone's other tables (the objects met, the index, the frames) are charged at twice their element size in
blocks, a bound on what a doubling vector holds once grown, not on the moment of the move; each of their elements goes with
an engine allocation the cap counts, so the 8 MiB between the cap and the host's 32 MiB limit absorbs the move. A real second
allocation would double the memory and let the host's 32 MiB limiter trap first.

**D4 — CPU and stops.** Patch 0121 also exports `JS_ChargeInterrupt` (the engine's `js_poll_interrupts_n`) and
`JS_ConcatStringsOwned` (the rope-aware concatenation). Native loops charge the interrupt counter in slices, so a stop is
the engine's own uncatchable one, and a native converts every argument before it reads a buffer, re-checks for a stop
after anything that ran script, and returns no value after a stop. `decode` works in 32 KiB windows joined as a rope;
`encode` and `encodeInto` read a long string in pieces; `URLSearchParams` parses, serializes and sorts in windows, and its name and value compares are windowed and paid by pair and by byte.

**D5 — Re-entrancy and pollution.** A pointer into buffer memory never survives a step that can run script. No `RefCell`
borrow is held across script. New objects get their properties by definition, never assignment, so a `__proto__` key or a
setter on `Object.prototype` cannot redirect them, and `URLSearchParams` keeps names as list entries, not property keys.
`unsafe` is confined to `web/buffer.rs` and the FFI declarations.

**D6 — Classification.** `structuredClone` decides types by the engine's class tests and class ids, never by
`instanceof`, `constructor`, the prototype or `Symbol.toStringTag`, which a script can forge. A Proxy is refused before
any trap runs. It reads Map and Set entries, Date values, RegExp source and flags and wrapper primitives through the
realm's intrinsic methods as they are when the clone runs, a deviation that affects only the script's own realm. The
collector it hands a Map's or Set's `forEach` is closed when that call ends, whatever its outcome, so a `forEach` a script
replaced can neither leave the collector holding values nor fill it later. A cloned error takes its prototype from the engine's own
field for its type (patch 0122, `JS_GetNativeErrorProto`: `EvalError`, `RangeError`, `ReferenceError`, `SyntaxError`,
`TypeError`, `URIError`; no script runs, where raising an error to read its prototype would run `Error.prepareStackTrace`
on it) or from the class slot (`Error`), and `URLSearchParams` iterators from the class slot of `Iterator`, not from
replaceable globals. A `DataView`'s buffer, offset and length are read through its
prototype's accessors, which the engine offers no other way to reach: a script that replaced them changes only what its own
view reports, and every value is bounds-checked against the buffer the engine hands back.

**D7 — Errors.** `TypeError` and `RangeError` come from the engine's throw helpers and `DOMException` from
`JS_ThrowDOMException`, never from a lookup of `globalThis.DOMException`. Messages are fixed text and echo no input.

**D8 — No feature token, no off switch, absent behaviour.** These are library globals inside one interpreter, not host
capabilities, so there is nothing for a `501` to refuse, and an off switch would make the shared runner's surface depend
on host configuration without saving any reach. Scripts detect a name with `typeof`. `atob`, `performance`,
`queueMicrotask` and `DOMException` arrived without a token as well. On an older runner a missing name is a
`ReferenceError`, answered `422` `script-error`. A verb runs on its record's runner (ADR-0172 D5), so a verb deployed
before an upgrade sees the new names only after it is deployed again.

**D9 — Stubs and the gate.** `sdk/js/restact-web.d.ts` declares the subset by hand, `sdk/bindings.json` lists it under
`web`, and `check-verb-types.py` checks that the file declares exactly that list and that every name is in
`PINNED_GLOBALS`. The host pin test lists the nine names.

**D10 — Entropy.** `crypto` reads `getentropy` (wasi-libc, `wasi:random/random get-random-bytes`) in draws of at most
256 bytes, the import the runner already uses for its hash key and `Math.random` seed, so the import set is unchanged.
256 is the floor of `RESTACT_WASI_MAX_RANDOM_BYTES`, so a draw is valid at every legal setting. `getRandomValues`
accepts views up to 65,536 bytes; `randomUUID` is one 16-byte draw. `Math.random` is not touched, and the `getrandom`
crate is not used because its wasip2 back end can import a different `wasi:random` version.

**D11 — URL engine and IDNA.** `URL` wraps the `url` crate 2.5.9 through its `quirks` module and `form_urlencoded` 1.2.3,
the versions the host already locks, with `idna_adapter` pinned to 1.0.0, the back end without Unicode tables. A
non-ASCII host throws `TypeError`, and an `xn--` host passes to the `idna` crate, which decodes each such label in time
that grows with the square of its length and in one native stretch the interrupt cannot split (a 2,012-character label cost
32.2M fuel, 32 labels of 1,000 digits 261.7M, against the 10M ceiling). One charged scan beside the input limit therefore
runs before every parse of a special-scheme URL (`http`, `https`, `ws`, `wss`, `ftp`, `file`) and of its base, and in the
`href`, `host` and `hostname` setters, and before the parse the `origin` getter of a `blob:` URL makes of the URL's path (the `url` crate
parses that path again, and a punycode host in it reached the decoder: 31.2M fuel for a 2 KB label, 262M for 32 labels of 1,000
digits). That getter charges by the path's length and holds it to the same input limits and the same scan, and answers the opaque
origin, `"null"`, for a path that is refused, over a limit or does not parse, as the standard does for a path that fails to
parse; it never throws. A nested `blob:` is opaque and is not parsed again. The origin of any other scheme is built from the
scheme, host and port the URL already holds, with no parse. It finds the host as the `url` crate will (trimmed and tab-and-newline-stripped input,
the scheme of the input or of the base, the authority up to the first `/`, `?`, `#` or `\`, the host after the last `@` and up to
the first `:` outside brackets, an IPv6 host exempt), decodes percent-escapes and ignores case, and refuses a host over 255
characters or an `xn--` label over 63 with the limit `TypeError`. A relative reference that carries its own authority is
scanned too, with its base's scheme. The most expensive host that passes (four valid 63-character labels in 255 characters)
costs 2.0M fuel between clock reads; the refused 16,300-character host, 2,000-digit label and 15 labels of 1,000 digits
cost 2.3M, 1.6M and 2.6M; the `origin` reads of a blob URL cost at most 4.9M (the blob inside a blob), 3.3M
for a path of 16,360 characters that each encode to three, 1.7M for four valid 63-character labels, and 1.6M, 2.6M and 1.6M for the
refused label, the 15 labels and a path of 17,100 characters. Full UTS 46 would add ICU4X and about fifteen crates for a case a verb can avoid by writing
the `xn--` form.

**D12 — `obj.getBytes()` (restactd#2221).** The host's byte vector was adopted by the engine without the script heap
counting it, so a script that kept repeated results hit an outer trap instead of `memory-limit`. It now copies the
bytes into an engine allocation, the same helper the web globals use.

## Alternatives considered

| Alternative | Why it lost |
|---|---|
| JavaScript polyfills compiled per call (`whatwg-url`, `fast-text-encoding`) | The parse alone costs tens of millions of fuel per call that uses one, and unreviewed code sits in the runner's realm. |
| Precompiled polyfill bytecode through `JS_ReadObject` | Puts the bytecode reader on every call's path, and bytecode is tied to the engine build. |
| Eager install of every class | About 60 function objects and 6 prototypes on every call, used or not. |
| Accessor-based lazy install in safe Rust | Two function objects per name per call, and a visible accessor descriptor until first use. |
| A Rust-side tick meter | A second unit scale duplicating the handler's calibration. |
| `JS_WriteObject`/`JS_ReadObject` for `structuredClone` | The reader is on the path, and type coverage and getter and Proxy behaviour differ from HTML's. |
| `encoding_rs` for `TextDecoder` | `std` already has the WHATWG UTF-8 replacement behaviour, and the ruling is UTF-8 only. |
| A feature token with a `501` | See D8. |
| Charging Rust memory by real allocations | Doubles the memory; the host's limiter traps before the cap's clean refusal. |
| Full IDNA | See D11. |
| A `URL` input cap of 2 MiB of UTF-8 | One `url` crate parse is a single native stretch: at 2 MiB it ran 150M to 250M fuel between clock reads, far over the 10M ceiling. |

## Consequences

- Cost. A trivial verb that touches none of the nine names spends about 1.3% more fuel than before, the nine lazy
  definitions (about 2.75M against 2.715M on main, whose runner is unchanged since that measurement). `new URL(x, base)`
  spends about 10,000 fuel more than its two parses alone, for the clock read between the base's parse and the input's. The first use of a name builds its classes; `host/tests/js_runner_web_cost.rs` (opt-in, `--ignored`)
  prints each first use and the marginal fuel of each operation (the full figures are what it prints; the
  gap table in `examples/js-runner/README.md` carries the largest stretch between clock reads of each). `js_runner.wasm`
  grows from 1,187,342 to about 1,446,000 bytes. The trivial verb spends about 2.75M fuel. The first use of a name costs,
  in fuel, as `js_runner_web_cost` measures it: the probe statement (`typeof Name`, or a call) is part of the script, and
  the statement and the call it makes cost fuel of their own, so each figure includes about 7,700 for the probe itself (the
  harness's `typeof Object` control row measures 7,742, so `self`, a plain property, costs nothing of its own).

  | Name | First use, probe parse included |
  |---|---:|
  | `self` | 7,700 |
  | `structuredClone`, `navigator`, `reportError` | 14,500 to 31,500 |
  | `crypto` (`randomUUID` included) | 29,000 to 38,500 |
  | `TextEncoder`, `TextDecoder` | 55,000 to 65,500 |
  | `URLSearchParams` | 130,000 to 145,000 |
  | `URL` (`searchParams` included) | 185,000 to 328,000 |

  Operations after that cost, for example: decoding 1 MiB of ASCII 21.6M, encoding 1 Mi characters 51M, cloning an array of
  100,000 integers 155M, sorting 40,000 pairs 210M, and parsing a URL of 16 Ki ASCII characters 2.4M, of 8,192 two-byte characters 3.7M, of 5,461 three-byte characters 3.6M and of 4,096 astral characters 3.5M (the `url` crate's single stretch below).
  A `get` over 40,000 pairs costs 6.3M.
- Stretches. The ADR-0182 gap table has rows for the new natives. Every other stretch is under 10M fuel; the ones over it are
  inventoried in `examples/js-runner/quickjs/POLL-INVENTORY.md`. The input limit bounds the `url` crate's single parse stretch:
  2.4M for a path of 16 Ki ASCII characters (about 150 fuel a byte); the wider characters stay within the same 16 KiB of UTF-8
  (48 KiB percent-encoded), so 8,192 two-byte characters reach 3.7M, 5,461 three-byte 3.6M and 4,096 astral 3.5M. The opaque
  path of a non-special scheme and the percent-encoded user name cost more a byte than a special path: the search's worst is
  7.1M (a user name of C0 controls, tab-and-newlines and dots), the figure nearest the ceiling, and a 16 KiB opaque path of C0
  controls costs 5.1M. The host scan keeps the punycode decode, the one stretch that was
  over the ceiling, under it (D11), as does the `origin` getter of a blob URL: no URL stretch is over the ceiling. The whole operation
  costs more than a stretch, as the figures above say. A
  linked `URLSearchParams` is held to a 16 KiB query, so its rewrite is at most about 3M (a mutation past it is a `TypeError`),
  and no URL, setter or rewrite result is longer than `MAX_HREF`; the flatten of a wide rope and the free of many small
  strings are the existing #1489 residuals. Fuel and the epoch still bound all of them; only an embedder without wasm
  fuel sees the figure.
- The runner's trusted code grows by rust-url, new Rust under `examples/js-runner/src/web/` and a small C patch. `cargo deny` covers the
  new crates, and `make notices` regenerates the notices.
- `obj.getBytes()` results count toward the 24 MiB heap, so a script that retains many large results now ends
  `memory-limit`, as the heap rule intends.
- A function that uses `crypto` is not deterministic between calls, as with `Date.now` and `Math.random`.

## Channel reach

No endpoint, field, status or discovery token changes. The bridge's served guide (`cli/src/mcp/guide/authoring-js.md`),
`docs/guides/javascript.md`, `docs/authoring-verbs.md` and one cheat-sheet change text only. Both executors run the same
runner and no store is touched; the isolation worker gets the same runner and the resolved random-bytes cap, and no new
environment read joins the worker path.

## Residual risk

- Single engine calls over a whole input (`URL` parse up to the cap; `JS_ToCStringLen` for `encode`) may exceed 10M
  fuel, as listed above.
- Fidelity gaps, all documented: UTF-8 only, ASCII-only IDNA, the URL cap, `structuredClone` internals read through
  intrinsics, `SharedArrayBuffer` refused.
- A rope from `decode` flattens later under the existing #1489 residual.
- Libraries that need `Intl`, timers, `fetch` or `crypto.subtle` still fail, now with a documented reason.

## References

restactd#2198, #2199, #2221; ADR-0024, ADR-0094, ADR-0171, ADR-0172, ADR-0179, ADR-0182, ADR-0186; the WinterTC Minimum
Common Web API; the WHATWG Encoding, URL and HTML standards.
