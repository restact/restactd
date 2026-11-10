---
status: accepted
amends: [24, 25, 53]
summary: >-
  The JavaScript and Python runners bind get-bytes and get-bytes-at. In a script frame the host
  refuses a value over a quarter of the 24 MiB script heap (6 MiB) before reading it, and returns a
  tagged refusal that the runner raises as a catchable memory-limit error. Compiled verbs, the WIT
  and discovery are unchanged.
---
# ADR-0126 — Script verbs read binary values, capped at a quarter of the script heap (restact#559)

Amended by [ADR-0160](0160-verb-tier-binary-write.md): the compiled tier writes binary values with set-bytes and set-bytes-at; the script tiers read and do not write at the public release, and their write follows it with a heap-derived cap like this ADR's read cap (ADR-0160 D7).
 Accepted 2026-10-21, with D3, D7 and the content-type refusal approved. Driven by restact#559 and
the rulings of the same day: bind `get-bytes` and `get-bytes-at` in both runners, in the #558
branch; cap a read at a quarter of the script heap, checked before the copy, with an error that
names the limit and points at compiled verbs; tie the cap to the heap, not to a new setting. Amends
ADR-0053 (a script frame's `get-bytes` is capped) and ADR-0024/ADR-0025 (the host-runner contract
gains the heap constant and a refusal form). No feature token (D6). Related: restact#560 (heap
follows `mem_mb`), #483 (editor types), #227 (`set-bytes`).

## Context

- `get-bytes`/`get-bytes-at` return `option<tuple<string, list<u8>>>` with no error result
  (`wit/object.wit:151,155`); the WIT is frozen. The host methods (`host/src/wasm_exec.rs:2141-2158`)
  check the `object` grant and an addressable path, then call `ExecCtx::object_get_blob`
  (`host/src/wasm_exec/data.rs:1657`): record the read (ADR-0083), load attrs, apply the object-level
  read gate, read the whole blob. `None` covers absent, not binary and read-denied alike.
  `NativeCtx::get_bytes` (`wasm_exec/native.rs:206`) and the data plane use the same function.
- The size is known before the read: `object_put_blob` writes `$blob-size` beside `$blob` and
  `$blob-type` on every store (`data.rs:1636-1638`). `$` names are host-reserved (`get-at` refuses
  them, `data.rs:1867`) and `shape` reports no size, so a script cannot learn a size first.
- The host can tell a script frame: a source-language deployment carries `source_sha256`
  (`host/src/registry.rs:56`), the test the reload path uses to re-register a runner
  (`wasm_exec/lifecycle.rs:484`). Frames are built at `wasm_exec.rs:2958` (from the `DeployedVerb`),
  `3132` (native) and `wasm_exec/deploy.rs:429` (validate); none records it today.
- A typed host error can surface with its own code: `classify_trap_inner` (`wasm_exec.rs:2585`)
  maps one to `InvokeError::Refused { code, detail }` (the ADR-0071 A5 cursor refusal, trappable via
  the host bindgen at `wasm_exec.rs:110`), answered with `restact_status(code)` and the detail
  (`host/src/http_util.rs:98,112`). But a trap ends the guest, so no script can catch it.
- Both runners raise host errors as catchable exceptions whose message is
  `"\u{1}restact-host-error\u{1}" + code + "\u{1}" + detail` (`examples/js-runner/src/lib.rs:83,104`;
  `examples/py-runner/src/lib.rs:128,132`), as JS `obj.setAtIf` does for `precondition-failed`
  (js-runner `lib.rs:410-436`). Uncaught, the runner returns `invocation-error { code, detail }`
  (js-runner `lib.rs:581`, py-runner `lib.rs:139`); the host answers that code's status
  (`http_util.rs:72`) and a composing parent receives the same error.
- Both runners fix their heap at 24 MiB (js-runner `lib.rs:91`, py-runner `lib.rs:69`) in a 32 MiB
  default memory limit. The ABI copy lands in linear memory, then the runner copies it into the
  script heap. A stored value may reach `RESTACT_MAX_BLOB_BYTES` (8 MiB by default, raisable).

## Decisions

### D1 — Bindings and shapes

| | JavaScript | Python |
|---|---|---|
| Bound object | `obj.getBytes()` | `obj.get_bytes()` |
| Another object | `obj.getBytesAt(path)` | `obj.get_bytes_at(path)` |
| A value | `{ contentType, data }` (`Uint8Array`) | `BinaryValue(content_type, data)` (`bytes`) |
| `none` | `undefined` | `None` |

`none` covers absent, not binary, unreadable, an unaddressable path, no `object` grant and an
unbound verb, as `obj.get`/`obj.getAt` give `undefined`/`None`. `BinaryValue` is a named tuple, so
`ct, data = ...` works. The content type is the stored `$blob-type` as the host returns it
(`application/octet-stream` when unset). The read rules are the compiled verbs': run as the caller,
the same grant and read gate, and a pure read that a `function` may make.

### D2 — The host enforces the cap, in script frames only, before it reads the blob

- `HostState` gains `script_heap: Option<usize>`: `Some(SCRIPT_HEAP_BYTES)` when the frame's verb
  has a `source_sha256` (and on validate frames), else `None`. The cap is `script_heap / 4`.
- In a script frame, `get_bytes`/`get_bytes_at` call a capped `object_get_blob` that keeps its order
  and adds two checks: addressable path, record the read, load attrs, absent → none, read gate →
  none, no `$blob` → none, `$blob-size` over the cap → refusal with no store read, then read the blob
  and refuse if its real length is over the cap (a missing or wrong `$blob-size`). Bytes over the
  cap are never lowered into guest memory.
- Absent, unreadable and non-binary are decided before the size, so the refusal is no existence or
  size oracle. Compiled frames, `NativeCtx::get_bytes`, the data plane and embedders are unchanged.

### D3 — The refusal travels in the result, in the runners' host-error form

In a script frame the host returns `some((tag, []))` with `tag =
"\u{1}restact-host-error\u{1}memory-limit\u{1}" + detail`. A runner that sees a content type starting
with `"\u{1}restact-host-error\u{1}"` treats it as a host error, not a value, and raises it with that
code and detail through `throw`/`host_exc`, like every other host error. A script can catch it;
uncaught, it answers `507 memory-limit`, and a composing parent gets that `invocation-error`.

- Only a script frame can receive the form, so every compiled component sees `get-bytes` exactly as
  the WIT documents it. The runners are host TCB (ADR-0024) and already share a private wire
  contract with the host, the `RA` input frame (`host/src/wasm_exec/frame.rs:35`).
- Stored data cannot carry the tag. It starts with U+0001. A header value cannot hold most control
  characters, but HTAB is legal, so a `Content-Type` is not guaranteed clean on its own;
  `ExecCtx::object_put_blob`, the one funnel for blob writes (data plane, embedding
  API, #227's future `set-bytes`), refuses a content type with a control character
(`invalid-input`). A data-plane `PUT` whose
  `Content-Type` holds a tab therefore gets 422.

### D4 — Code and wording

Code `memory-limit` (draft §Errors, `507`): the read would exceed the script's memory budget, the
condition that code names. The detail uses host constants only: `binary value is over the
6291456-byte read limit for script verbs (a quarter of the 24 MiB script heap); read it from a
compiled verb`. It leaves out the value's size and path, so it says nothing about stored data
beyond "over the limit". Tests match the code, `6291456` and `compiled verb`.

### D5 — One constant, decided by the host, pinned to both runners

`host/src/wasm_exec/frame.rs`, the host half of the runner contract, defines `SCRIPT_HEAP_BYTES`
(24 MiB), the cap `SCRIPT_HEAP_BYTES / 4` (6,291,456 bytes) and the host-error tag. The JS runner
names its heap `SCRIPT_HEAP_BYTES` (replacing the literal at `lib.rs:91`); the Python runner
renames `MAX_HEAP_BYTES` to match. A host unit test reads both runner sources (`include_str!`, test
code only) and fails if either heap or tag differs from the host's, beside the frame pin
(`frame.rs:53`). The pin covers the heap call sites as well as the constants: it also requires the
JS runner to size QuickJS with `SCRIPT_HEAP_BYTES` and the Python runner to size monty with it. The
runners never compute the cap. When #560 sizes the heap per verb, the host
sends the heap in the frame and sets `script_heap` from the same value, so the cap follows.

### D6 — Backends, stores and discovery

The check runs in the `object` host functions, the same code in-process and in the isolation worker,
whose registry is rebuilt from the same records (`lifecycle.rs:480-492`). Its inputs, `$blob-size`
and `get_blob`, behave alike on Mem, Fs and PostgreSQL. Discovery is unchanged: `object-binary`
(`host/src/discovery.rs:98`) still means a component may import `get-bytes`, and whether a runner
binds it follows the runner build, as with `llm`. The cap is a documented limit of the reference
host's script tiers; advertising it would need an x-restact schema member, a standard change.

### D7 — A JavaScript verb can return the bytes it read

`value_to_bytes` (js-runner `lib.rs:548`) JSON-encodes every non-string, so `return b.data` gives
`{"0":137,...}`. A returned `Uint8Array` or `ArrayBuffer` passes through as raw bytes, as Python's
`bytes` already does (py-runner `lib.rs:497`), completing ADR-0053's read-time transform.
Separable; it can ship under its own issue. The runner reads the bytes with `unsafe`
(`as_bytes`), which is sound here: no JS runs between taking the slice and copying it, and
rquickjs 0.14 returns `None` for a detached buffer or an out-of-bounds view, which the
runner reports as a `script-error` rather than an empty or `{}` body; runner unit tests pin both
cases.

## Alternatives considered

- Trap from a trappable `get-bytes` (the ADR-0071 A5 pattern): pre-read and simple, but a script
  can neither catch it nor learn a size first, so a verb walking a gallery fails on the first large
  image. This is the fallback if D3 is refused.
- Check in the runner after the copy: catchable, but the host reads and lowers the whole value
  first, a large value under a raised `RESTACT_MAX_BLOB_BYTES` traps as a plain out-of-memory, and
  each refused read costs a full store read. Doing both gives one condition two error shapes, and a
  runner-side length check behind D3 is unreachable while the D5 pin holds.
- A new WIT function (`get-bytes-size`, or a capped read returning `result`): the typed answer, but
  a standard change for a problem solvable without one.
- A quarter of `min(heap, verb memory limit)`: ties the cap to `mem_mb` ahead of #560's design.
- `none` over the cap (indistinguishable from absent); `object-too-large` (its `413` tells the HTTP
  caller its own request was too large); a new code (a registry change).

## Consequences

- Script verbs read values up to 6 MiB; larger ones need a compiled verb, which keeps the full
  `RESTACT_MAX_BLOB_BYTES`. A script catches the refusal like any host error:
  `e.message.includes("memory-limit")` in JS, `"memory-limit" in str(e)` in Python.
- `object_put_blob` refuses a control character in a content type. A data-plane `PUT` can reach it
  with a tab in the `Content-Type` (422 `invalid-input`); `scripts/binary-test.sh` covers it. A tab in
  a content type is never meaningful, so the refusal stays.
- #483's `sdk/bindings.json` (branch `feat/483-verb-types`) drops the `by_design` exemptions on both
  `get-bytes` rows and its `.d.ts`/`.pyi` gain the four signatures, in whichever branch lands second.
  `docs/guides/object-data.md:97` and `docs/concepts/language-tiers.md:44` change.

## Channel reach

HTTP API: an uncaught refusal is a `507` problem; no new routes. restact-mcp relays it like any verb
error; no bridge change. Plugins: `restact-publish-verbs/references/script-verb-contract.md` gains
the bindings and the cap. Docs: the JavaScript, Python and object-data guides and language tiers.

## Threat model and residual risk

An attacker controls the script, the request and possibly the stored value. The bindings give a
script what `get-bytes` gives a compiled verb running as the same principal, and the cap only
narrows that; the refusal comes after the read gate and carries host constants only. The cap is a
usability guard, not a confinement boundary: a script run outside a script frame (the runner
deployed as a compiled verb) escapes it but gains nothing a compiled verb lacks.

- A read under the cap can still run out of memory when the script already holds most of its heap.
  In JS the lowered copy sits outside QuickJS's 24 MiB accounting but inside the 32 MiB limit (a
  `507` trap); in Python both copies count against the 24 MiB soft limit (`MemoryError`). A small
  `mem_mb` meets this sooner. #560 is the fix.
- Each read under the cap costs a store read and two copies, bounded by the wall-clock deadline, as
  a compiled verb's does up to `RESTACT_MAX_BLOB_BYTES`. A refusal costs one attrs read.
- An operator-supplied runner that binds `get-bytes` but not the tag shows its scripts the tag as
  a content type. No authority is gained.

## Tests (test-engineer, before any implementer)

- Host unit: the value at exactly the cap; one byte over refused with no `get_blob` call (a counting
  store wrapper); a missing or understated `$blob-size` refused by length; absent, non-binary and
  unreadable stay `none` over the cap; a compiled frame reads past it; the exact refusal form; the
  control-character refusal; the D5 pin; `script_heap` set for script frames only.
- Runner unit (`make test-runners`): refusal to tagged `memory-limit` error, value to
  `{contentType, data}` or `BinaryValue`, D7's pass-through, and `get_bytes`/`get_bytes_at` in the
  Python exposed-names pin.
- `scripts/binary-test.sh`, both backends, each runner: bound and `-at` reads of 6,291,456 bytes
  succeed; 6,291,457 uncaught is `507 memory-limit` with the D4 detail, caught is the script's own
  `200`; absent, a JSON object and an unaddressable path give `undefined`/`None`; under HS256 a blob
  bob may not read gives `undefined`/`None` at any size; a `function` may read; with
  `RESTACT_MAX_BLOB_BYTES=16777216` a 12 MiB value is refused while obj-probe reads it whole; a JS
  verb returns the stored bytes unchanged (D7). Skip cleanly when a runner is not built.
- `scripts/postgres-test.sh`: the at-cap and over-cap pair for one runner. No conformance change.

## Implementation plan

1. test-engineer: the tests above, failing. 2. host-engineer: D2 to D5 host side and the put-blob
refusal. 3. host-engineer: the runner side of D1, D3, D5 and D7, after #558's Python runner change
(same `dispatch`). 4. docs-keeper: the items in Consequences and Channel reach.

## References

restact#559, #558, #560, #483, #227; ADR-0024, ADR-0025, ADR-0053, ADR-0071 (A5), ADR-0083.
