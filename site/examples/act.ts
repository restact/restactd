// act.ts — the REST/ACT AssemblyScript prelude.
//
// A "verb" is just an exported `act_invoke()` plus these helpers. The host
// provides the underlying functions in the `restact` import module (the core
// ABI); this file wraps them in friendly, UTF-8-aware helpers so a verb reads
// like ordinary code. The playground prepends this file when it compiles your
// snippet — you only write the `act_invoke` below.
//
// Compile flags: -O3 --runtime stub --use abort=

@external("restact", "input_len")    declare function _input_len(): i32;
@external("restact", "read_input")   declare function _read_input(ptr: usize): void;
@external("restact", "write_output") declare function _write_output(ptr: usize, len: i32): void;
@external("restact", "set_error")    declare function _set_error(cp: usize, cl: i32, mp: usize, ml: i32): void;
@external("restact", "log")          declare function _log(level: i32, ptr: usize, len: i32): void;
@external("restact", "attr_len")     declare function _attr_len(np: usize, nl: i32): i32;
@external("restact", "attr_read")    declare function _attr_read(np: usize, nl: i32, ptr: usize): void;
@external("restact", "attr_set")     declare function _attr_set(np: usize, nl: i32, vp: usize, vl: i32): void;

/** The request body, as a UTF-8 string. */
export function input(): string {
  const n = _input_len();
  if (n <= 0) return "";
  const p = heap.alloc(n);
  _read_input(p);
  const s = String.UTF8.decodeUnsafe(p, n);
  heap.free(p);
  return s;
}

/** Set the verb's response body. */
export function reply(s: string): void {
  const buf = String.UTF8.encode(s);
  _write_output(changetype<usize>(buf), buf.byteLength);
}

/** Fail with a machine `code` + human `message` (returned as a Problem error). */
export function fail(code: string, message: string): void {
  const c = String.UTF8.encode(code);
  const m = String.UTF8.encode(message);
  _set_error(changetype<usize>(c), c.byteLength, changetype<usize>(m), m.byteLength);
}

/** Read an attribute on the target object — or `null` if it is unset. */
export function attr(name: string): string | null {
  const nb = String.UTF8.encode(name);
  const np = changetype<usize>(nb);
  const nl = nb.byteLength;
  const len = _attr_len(np, nl);
  if (len < 0) return null;
  if (len == 0) return "";
  const p = heap.alloc(len);
  _attr_read(np, nl, p);
  const v = String.UTF8.decodeUnsafe(p, len);
  heap.free(p);
  return v;
}

/** Set an attribute on the target object. Persists across calls. */
export function setAttr(name: string, value: string): void {
  const nb = String.UTF8.encode(name);
  const vb = String.UTF8.encode(value);
  _attr_set(changetype<usize>(nb), nb.byteLength, changetype<usize>(vb), vb.byteLength);
}

/** Write a line to the host log (info level). */
export function log(message: string): void {
  const b = String.UTF8.encode(message);
  _log(2, changetype<usize>(b), b.byteLength);
}
