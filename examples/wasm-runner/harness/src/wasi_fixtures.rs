//! Components that drive one WASI import at and past its cap. Each runs `invoke`, ignores its input
//! and answers four little-endian bytes: the number the cell reports (a length, a result
//! discriminant or a permit). A refusal is a trap, so a test tells "served" from "refused" by the
//! answer. The caps are restactd's, and the tests pin the edges its own allocation-cap cells measure.
/// Where a fixture's `body` runs: in `invoke`, or in the core module's start function, which
/// executes at instantiation, before `invoke` is reachable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Invoke,
    Start,
}

/// A verb whose `invoke` runs `body` and returns the 4 bytes at `$out` (`$h`, little endian) as its output.
pub fn component(imports: &str, lowers: &str, core_imports: &str, body: &str, inst: &str) -> Vec<u8> {
    component_in(Mode::Invoke, imports, lowers, core_imports, body, inst)
}

/// [`component`] with `body` placed per `mode`. Both functions declare the locals `$h $n $a $b $c`.
pub fn component_in(mode: Mode, imports: &str, lowers: &str, core_imports: &str, body: &str, inst: &str) -> Vec<u8> {
    let (invoke_body, start) = match mode {
        Mode::Invoke => (body, String::new()),
        Mode::Start => ("", format!("(func $st (local $h i32) (local $n i32) (local $a i32) (local $b i32) (local $c i32)\n      {body})\n    (start $st)")),
    };
    let src = format!(
        r#"(component
  {imports}
  (core module $libc (memory (export "memory") 256)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096))
  (core instance $libc (instantiate $libc))
  {lowers}
  (core module $m
    {core_imports}
    (import "libc" "memory" (memory 256))
    {start}
    (func (export "invoke") (param i32 i32) (result i32) (local $h i32) (local $n i32) (local $a i32) (local $b i32) (local $c i32)
      {invoke_body}
      i32.const 0 i32.const 0 i32.store
      i32.const 4 i32.const 16 i32.store
      i32.const 8 i32.const 4 i32.store
      i32.const 16 local.get $h i32.store
      i32.const 0))
  (core instance $i (instantiate $m {inst} (with "libc" (instance $libc))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}


/// Calls `get-random-bytes(len)` (or the insecure twin) and returns the length of the list it got back.
pub fn random(len: u64, insecure: bool) -> Vec<u8> {
    random_in(Mode::Invoke, len, insecure)
}

/// [`random`] with the call made in `mode`.
pub fn random_in(mode: Mode, len: u64, insecure: bool) -> Vec<u8> {
    let (iface, func) = if insecure { ("insecure", "get-insecure-random-bytes") } else { ("random", "get-random-bytes") };
    component_in(
        mode,
        &format!(r#"(import "wasi:random/{iface}@0.2.0" (instance $r (export "{func}" (func (param "len" u64) (result (list u8))))))"#),
        &format!(r#"(core func $g (canon lower (func $r "{func}") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#),
        r#"(import "h" "g" (func $g (param i64 i32)))"#,
        // The list result lands at 64 (ptr) / 68 (len); report the len.
        &format!("i64.const {len} i32.const 64 call $g i32.const 68 i32.load local.set $h"),
        r#"(with "h" (instance (export "g" (func $g))))"#,
    )
}

/// Creates `n` live `output-stream` handles through `wasi:cli/stdout.get-stdout`, never dropping one.
pub fn handles(n: u32) -> Vec<u8> {
    handles_in(Mode::Invoke, n)
}

/// [`handles`] with the loop run in `mode`.
pub fn handles_in(mode: Mode, n: u32) -> Vec<u8> {
    component_in(
        mode,
        r#"(import "wasi:io/streams@0.2.0" (instance $s (export "output-stream" (type $os (sub resource)))))
  (alias export $s "output-stream" (type $out))
  (import "wasi:cli/stdout@0.2.0" (instance $so
    (alias outer 1 $out (type $o))
    (export "output-stream" (type $oe (eq $o)))
    (export "get-stdout" (func (result (own $oe))))))"#,
        r#"(core func $g (canon lower (func $so "get-stdout")))"#,
        r#"(import "h" "g" (func $g (result i32)))"#,
        &format!("(loop $l call $g local.set $h local.get $n i32.const 1 i32.add local.tee $n i32.const {n} i32.lt_u br_if $l)"),
        r#"(with "h" (instance (export "g" (func $g))))"#,
    )
}


/// A component-defined resource: `resource.new` in a loop, no import and no host table entry, so only
/// the store's component-handle cap can stop it (the `handles` component trips the host
/// `ResourceTable` cap first).
pub fn own_resources(n: u32) -> Vec<u8> {
    component(
        "(type $r (resource (rep i32)))",
        "(core func $new (canon resource.new $r))",
        r#"(import "h" "new" (func $new (param i32) (result i32)))"#,
        &format!("(loop $l local.get $n call $new local.set $h local.get $n i32.const 1 i32.add local.tee $n i32.const {n} i32.lt_u br_if $l)"),
        r#"(with "h" (instance (export "new" (func $new))))"#,
    )
}


/// `wasi:io/poll.poll` over a list of `n` copies of one pollable (a `subscribe-duration(0)`): the host
/// lifts the whole guest-sized list.
pub fn poll_list(n: u32) -> Vec<u8> {
    component(
        r#"(import "wasi:io/poll@0.2.0" (instance $poll
    (export "pollable" (type $p (sub resource)))
    (export "poll" (func (param "in" (list (borrow $p))) (result (list u32))))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clk
    (alias outer 1 $pollable (type $pp))
    (export "pollable" (type $pe (eq $pp)))
    (export "subscribe-duration" (func (param "when" u64) (result (own $pe))))))"#,
        r#"(core func $sub (canon lower (func $clk "subscribe-duration")))
  (core func $pollf (canon lower (func $poll "poll") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#,
        r#"(import "h" "sub" (func $sub (param i64) (result i32)))
    (import "h" "poll" (func $poll (param i32 i32 i32)))"#,
        // The list lives at 131072 (page 3); the result list lands at the 4096 `realloc` returns.
        &format!(
            "i64.const 0 call $sub local.set $h
      (loop $l
        i32.const 131072 local.get $n i32.const 4 i32.mul i32.add local.get $h i32.store
        local.get $n i32.const 1 i32.add local.tee $n i32.const {n} i32.lt_u br_if $l)
      i32.const 131072 i32.const {n} i32.const 64 call $poll
      i32.const 68 i32.load local.set $h"
        ),
        r#"(with "h" (instance (export "sub" (func $sub)) (export "poll" (func $pollf))))"#,
    )
}


/// `[method]output-stream.write` of `n` zero bytes to stdout; the output is the discriminant of the
/// returned `result<_, stream-error>` (0 = ok).
pub fn write(n: u32) -> Vec<u8> {
    write_method("write", n)
}

/// `write` for `[method]output-stream.<method>` (`write` or `blocking-write-and-flush`: same signature).
pub fn write_method(method: &str, n: u32) -> Vec<u8> {
    write_method_in(Mode::Invoke, method, n)
}

/// [`write_method`] with the call made in `mode`.
pub fn write_method_in(mode: Mode, method: &str, n: u32) -> Vec<u8> {
    component_in(
        mode,
        &r#"(import "wasi:io/error@0.2.0" (instance $e (export "error" (type $er (sub resource)))))
  (alias export $e "error" (type $error))
  (import "wasi:io/streams@0.2.0" (instance $s
    (alias outer 1 $error (type $er))
    (export "error" (type $ee (eq $er)))
    (type $se (variant (case "last-operation-failed" (own $ee)) (case "closed")))
    (export "stream-error" (type $see (eq $se)))
    (export "output-stream" (type $os (sub resource)))
    (export "[method]output-stream.{method}" (func (param "self" (borrow $os)) (param "contents" (list u8)) (result (result (error $see)))))))
  (alias export $s "output-stream" (type $out))
  (import "wasi:cli/stdout@0.2.0" (instance $so
    (alias outer 1 $out (type $o))
    (export "output-stream" (type $oe (eq $o)))
    (export "get-stdout" (func (result (own $oe))))))"#
        .replace("{method}", method),
        &r#"(core func $get (canon lower (func $so "get-stdout")))
  (core func $wr (canon lower (func $s "[method]output-stream.{method}") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#
        .replace("{method}", method),
        r#"(import "h" "get" (func $get (result i32)))
    (import "h" "wr" (func $wr (param i32 i32 i32 i32)))"#,
        // The contents (zeros) start at 131072; the result lands at 64.
        &format!("call $get i32.const 131072 i32.const {n} i32.const 64 call $wr i32.const 64 i32.load local.set $h"),
        r#"(with "h" (instance (export "get" (func $get)) (export "wr" (func $wr))))"#,
    )
}

/// `[method]output-stream.<method>` for the zero-fill forms (`write-zeroes`, `blocking-write-zeroes-and-flush`):
/// `(self, len: u64) -> result<_, stream-error>` on stdout; the output is the result discriminant (0 = ok).
pub fn write_zeroes(method: &str, n: u64) -> Vec<u8> {
    component(
        &r#"(import "wasi:io/error@0.2.0" (instance $e (export "error" (type $er (sub resource)))))
  (alias export $e "error" (type $error))
  (import "wasi:io/streams@0.2.0" (instance $s
    (alias outer 1 $error (type $er))
    (export "error" (type $ee (eq $er)))
    (type $se (variant (case "last-operation-failed" (own $ee)) (case "closed")))
    (export "stream-error" (type $see (eq $se)))
    (export "output-stream" (type $os (sub resource)))
    (export "[method]output-stream.{method}" (func (param "self" (borrow $os)) (param "len" u64) (result (result (error $see)))))))
  (alias export $s "output-stream" (type $out))
  (import "wasi:cli/stdout@0.2.0" (instance $so
    (alias outer 1 $out (type $o))
    (export "output-stream" (type $oe (eq $o)))
    (export "get-stdout" (func (result (own $oe))))))"#
        .replace("{method}", method),
        &r#"(core func $get (canon lower (func $so "get-stdout")))
  (core func $wr (canon lower (func $s "[method]output-stream.{method}") (memory (core memory $libc "memory"))))"#
        .replace("{method}", method),
        r#"(import "h" "get" (func $get (result i32)))
    (import "h" "wr" (func $wr (param i32 i64 i32)))"#,
        &format!("call $get i64.const {n} i32.const 64 call $wr i32.const 64 i32.load local.set $h"),
        r#"(with "h" (instance (export "get" (func $get)) (export "wr" (func $wr))))"#,
    )
}


/// `wasi:io/poll.poll` over `k` copies of ONE borrow, issued by a nested component. A borrow slot is
/// not charged against the store's handle cap (wasmtime `resource_lend` leaves the counter alone for a
/// borrow), so the stock lift is bounded only by hostcall fuel; the host's `poll` shadow is the guard.
/// The outer component makes a pollable and lends it to the inner one, which builds the list.
pub fn nested_poll(k: u32) -> Vec<u8> {
    component(
        &format!(
            r#"(import "wasi:io/poll@0.2.0" (instance $poll
    (export "pollable" (type $p (sub resource)))
    (export "poll" (func (param "in" (list (borrow $p))) (result (list u32))))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clk
    (alias outer 1 $pollable (type $pp))
    (export "pollable" (type $pe (eq $pp)))
    (export "subscribe-duration" (func (param "when" u64) (result (own $pe))))))
  (component $inner
    (import "wasi:io/poll@0.2.0" (instance $ip
      (export "pollable" (type $ipp (sub resource)))
      (export "poll" (func (param "in" (list (borrow $ipp))) (result (list u32))))))
    (alias export $ip "pollable" (type $ipol))
    (core module $ilibc (memory (export "memory") 256)
      (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096))
    (core instance $ilibc (instantiate $ilibc))
    (core func $ipoll (canon lower (func $ip "poll") (memory (core memory $ilibc "memory")) (realloc (core func $ilibc "realloc"))))
    (core func $idrop (canon resource.drop $ipol))
    (core module $im
      (import "h" "poll" (func $poll (param i32 i32 i32)))
      (import "h" "drop" (func $drop (param i32)))
      (import "libc" "memory" (memory 256))
      (func (export "run") (param $b i32) (result i32) (local $n i32)
        (loop $l
          i32.const 131072 local.get $n i32.const 4 i32.mul i32.add local.get $b i32.store
          local.get $n i32.const 1 i32.add local.tee $n i32.const {k} i32.lt_u br_if $l)
        i32.const 131072 i32.const {k} i32.const 64 call $poll
        local.get $b call $drop
        i32.const 68 i32.load))
    (core instance $ii (instantiate $im
      (with "h" (instance (export "poll" (func $ipoll)) (export "drop" (func $idrop))))
      (with "libc" (instance $ilibc))))
    (func $irun (param "p" (borrow $ipol)) (result u32) (canon lift (core func $ii "run")))
    (export "run" (func $irun)))
  (instance $inner (instantiate $inner (with "wasi:io/poll@0.2.0" (instance $poll))))"#
        ),
        r#"(core func $sub (canon lower (func $clk "subscribe-duration")))
  (core func $run (canon lower (func $inner "run")))"#,
        r#"(import "h" "sub" (func $sub (param i64) (result i32)))
    (import "h" "run" (func $run (param i32) (result i32)))"#,
        "i64.const 0 call $sub call $run local.set $h",
        r#"(with "h" (instance (export "sub" (func $sub)) (export "run" (func $run))))"#,
    )
}


/// `check-write` on stdout; the output is the permit it advertises.
pub fn check_write() -> Vec<u8> {
    component(
        r#"(import "wasi:io/error@0.2.0" (instance $e (export "error" (type $er (sub resource)))))
  (alias export $e "error" (type $error))
  (import "wasi:io/streams@0.2.0" (instance $s
    (alias outer 1 $error (type $er))
    (export "error" (type $ee (eq $er)))
    (type $se (variant (case "last-operation-failed" (own $ee)) (case "closed")))
    (export "stream-error" (type $see (eq $se)))
    (export "output-stream" (type $os (sub resource)))
    (export "[method]output-stream.check-write" (func (param "self" (borrow $os)) (result (result u64 (error $see)))))))
  (alias export $s "output-stream" (type $out))
  (import "wasi:cli/stdout@0.2.0" (instance $so
    (alias outer 1 $out (type $o))
    (export "output-stream" (type $oe (eq $o)))
    (export "get-stdout" (func (result (own $oe))))))"#,
        r#"(core func $get (canon lower (func $so "get-stdout")))
  (core func $cw (canon lower (func $s "[method]output-stream.check-write") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#,
        r#"(import "h" "get" (func $get (result i32)))
    (import "h" "cw" (func $cw (param i32 i32)))"#,
        // result<u64, stream-error> at 64: tag at 64, the u64 at 72.
        "call $get i32.const 64 call $cw i32.const 72 i32.load local.set $h",
        r#"(with "h" (instance (export "get" (func $get)) (export "cw" (func $cw))))"#,
    )
}



/// `exit(ok)`, called in `mode`.
pub fn exit_ok(mode: Mode) -> Vec<u8> {
    component_in(
        mode,
        r#"(import "wasi:cli/exit@0.2.0" (instance $x (export "exit" (func (param "status" (result))))))"#,
        r#"(core func $e (canon lower (func $x "exit")))"#,
        r#"(import "h" "e" (func $e (param i32)))"#,
        "i32.const 0 call $e",
        r#"(with "h" (instance (export "e" (func $e))))"#,
    )
}

/// `n` live `subscribe-duration(0)` pollables, none dropped.
pub fn clock_pollables(n: u32) -> Vec<u8> {
    component(
        r#"(import "wasi:io/poll@0.2.0" (instance $poll (export "pollable" (type $p (sub resource)))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clk
    (alias outer 1 $pollable (type $pp))
    (export "pollable" (type $pe (eq $pp)))
    (export "subscribe-duration" (func (param "when" u64) (result (own $pe))))))"#,
        r#"(core func $sub (canon lower (func $clk "subscribe-duration")))"#,
        r#"(import "h" "sub" (func $sub (param i64) (result i32)))"#,
        &format!("(loop $l i64.const 0 call $sub local.set $h local.get $n i32.const 1 i32.add local.tee $n i32.const {n} i32.lt_u br_if $l)"),
        r#"(with "h" (instance (export "sub" (func $sub))))"#,
    )
}

/// One live `subscribe-duration(0)` pollable, then `n` subscribe-and-drop cycles: a dropped clock
/// pollable must free its hidden parent, or the table fills: a leak costs one slot a cycle, so it
/// shows only past the table's 10,000 entries.
pub fn clock_churn(n: u32) -> Vec<u8> {
    component(
        r#"(import "wasi:io/poll@0.2.0" (instance $poll (export "pollable" (type $p (sub resource)))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clk
    (alias outer 1 $pollable (type $pp))
    (export "pollable" (type $pe (eq $pp)))
    (export "subscribe-duration" (func (param "when" u64) (result (own $pe))))))"#,
        r#"(core func $sub (canon lower (func $clk "subscribe-duration")))
  (core func $drop (canon resource.drop $pollable))"#,
        r#"(import "h" "sub" (func $sub (param i64) (result i32)))
    (import "h" "drop" (func $drop (param i32)))"#,
        &format!("i64.const 0 call $sub local.set $h (loop $l i64.const 0 call $sub call $drop local.get $n i32.const 1 i32.add local.tee $n i32.const {n} i32.lt_u br_if $l)"),
        r#"(with "h" (instance (export "sub" (func $sub)) (export "drop" (func $drop))))"#,
    )
}

/// The io and cli imports the stream fixtures share: both stream types with `subscribe`, `splice` and
/// `blocking-splice`, `poll`, and the three standard handles.
const STREAM_IMPORTS: &str = r#"(import "wasi:io/error@0.2.0" (instance $e (export "error" (type $er (sub resource)))))
  (alias export $e "error" (type $error))
  (import "wasi:io/poll@0.2.0" (instance $poll
    (export "pollable" (type $p (sub resource)))
    (export "poll" (func (param "in" (list (borrow $p))) (result (list u32))))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:io/streams@0.2.0" (instance $s
    (alias outer 1 $error (type $er))
    (export "error" (type $ee (eq $er)))
    (alias outer 1 $pollable (type $pp))
    (export "pollable" (type $pe (eq $pp)))
    (type $se (variant (case "last-operation-failed" (own $ee)) (case "closed")))
    (export "stream-error" (type $see (eq $se)))
    (export "input-stream" (type $is (sub resource)))
    (export "output-stream" (type $os (sub resource)))
    (export "[method]output-stream.subscribe" (func (param "self" (borrow $os)) (result (own $pe))))
    (export "[method]input-stream.subscribe" (func (param "self" (borrow $is)) (result (own $pe))))
    (export "[method]output-stream.splice" (func (param "self" (borrow $os)) (param "src" (borrow $is)) (param "len" u64) (result (result u64 (error $see)))))
    (export "[method]output-stream.blocking-splice" (func (param "self" (borrow $os)) (param "src" (borrow $is)) (param "len" u64) (result (result u64 (error $see)))))))
  (alias export $s "output-stream" (type $out))
  (alias export $s "input-stream" (type $in))
  (import "wasi:cli/stdout@0.2.0" (instance $so
    (alias outer 1 $out (type $o))
    (export "output-stream" (type $oe (eq $o)))
    (export "get-stdout" (func (result (own $oe))))))
  (import "wasi:cli/stderr@0.2.0" (instance $se2
    (alias outer 1 $out (type $o))
    (export "output-stream" (type $oe (eq $o)))
    (export "get-stderr" (func (result (own $oe))))))
  (import "wasi:cli/stdin@0.2.0" (instance $si
    (alias outer 1 $in (type $i))
    (export "input-stream" (type $ie (eq $i)))
    (export "get-stdin" (func (result (own $ie))))))"#;

/// The core funcs every stream fixture lowers; unused ones cost nothing.
const STREAM_LOWERS: &str = r#"(core func $getout (canon lower (func $so "get-stdout")))
  (core func $geterr (canon lower (func $se2 "get-stderr")))
  (core func $getin (canon lower (func $si "get-stdin")))
  (core func $subo (canon lower (func $s "[method]output-stream.subscribe")))
  (core func $subi (canon lower (func $s "[method]input-stream.subscribe")))
  (core func $poll (canon lower (func $poll "poll") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
  (core func $splice (canon lower (func $s "[method]output-stream.splice") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
  (core func $bsplice (canon lower (func $s "[method]output-stream.blocking-splice") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
  (core func $dropo (canon resource.drop $out))
  (core func $dropi (canon resource.drop $in))
  (core func $dropp (canon resource.drop $pollable))"#;

const STREAM_CORE_IMPORTS: &str = r#"(import "h" "getout" (func $getout (result i32)))
    (import "h" "geterr" (func $geterr (result i32)))
    (import "h" "getin" (func $getin (result i32)))
    (import "h" "subo" (func $subo (param i32) (result i32)))
    (import "h" "subi" (func $subi (param i32) (result i32)))
    (import "h" "poll" (func $poll (param i32 i32 i32)))
    (import "h" "splice" (func $splice (param i32 i32 i64 i32)))
    (import "h" "bsplice" (func $bsplice (param i32 i32 i64 i32)))
    (import "h" "dropo" (func $dropo (param i32)))
    (import "h" "dropi" (func $dropi (param i32)))
    (import "h" "dropp" (func $dropp (param i32)))"#;

const STREAM_INST: &str = r#"(with "h" (instance
      (export "getout" (func $getout)) (export "geterr" (func $geterr)) (export "getin" (func $getin))
      (export "subo" (func $subo)) (export "subi" (func $subi)) (export "poll" (func $poll))
      (export "splice" (func $splice)) (export "bsplice" (func $bsplice))
      (export "dropo" (func $dropo)) (export "dropi" (func $dropi)) (export "dropp" (func $dropp))))"#;

fn streams(body: &str) -> Vec<u8> {
    component(STREAM_IMPORTS, STREAM_LOWERS, STREAM_CORE_IMPORTS, body, STREAM_INST)
}

/// Opens stdout, then stderr, subscribes to stderr then stdout and `poll`s that list. The output
/// packs the answer: its length, then its first and second element, a byte each.
pub fn poll_order() -> Vec<u8> {
    streams(
        "call $getout local.set $a
      call $geterr local.set $b
      local.get $b call $subo local.set $c
      i32.const 131072 local.get $c i32.store
      local.get $a call $subo local.set $c
      i32.const 131076 local.get $c i32.store
      i32.const 131072 i32.const 2 i32.const 64 call $poll
      (i32.or
        (i32.or (i32.load (i32.const 68))
                (i32.shl (i32.load (i32.load (i32.const 64))) (i32.const 8)))
        (i32.shl (i32.load (i32.add (i32.load (i32.const 64)) (i32.const 4))) (i32.const 16)))
      local.set $h",
    )
}

/// Which standard stream a fixture drops.
#[derive(Clone, Copy, Debug)]
pub enum Std {
    Stdout,
    Stderr,
    Stdin,
}

/// Takes `which`, subscribes to it and drops the stream. With `pollable_first` the pollable is
/// dropped before the stream (the legal order); otherwise it is still alive when the stream goes.
pub fn drop_stream(which: Std, pollable_first: bool) -> Vec<u8> {
    let (get, sub, drop) = match which {
        Std::Stdout => ("$getout", "$subo", "$dropo"),
        Std::Stderr => ("$geterr", "$subo", "$dropo"),
        Std::Stdin => ("$getin", "$subi", "$dropi"),
    };
    let release = if pollable_first { "local.get $c call $dropp" } else { "" };
    streams(&format!(
        "call {get} local.set $a
      local.get $a call {sub} local.set $c
      {release}
      local.get $a call {drop}"
    ))
}

/// `splice(stdout, stdin, len)`, or `blocking-splice` with `blocking`. The output packs the result:
/// the tag in the low byte, the `u64` result's low word (or the error tag) above it.
pub fn splice(blocking: bool, len: u64) -> Vec<u8> {
    let call = if blocking { "$bsplice" } else { "$splice" };
    streams(&format!(
        "call $getout local.set $a
      call $getin local.set $b
      local.get $a local.get $b i64.const {len} i32.const 64 call {call}
      (i32.or (i32.load8_u (i32.const 64)) (i32.shl (i32.load (i32.const 72)) (i32.const 8)))
      local.set $h"
    ))
}
