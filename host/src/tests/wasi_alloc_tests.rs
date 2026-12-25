//! restact#1068: host allocations a guest triggers through WASI imports are bounded.
//!
//! `wasi:random` `get-random-bytes` / `get-insecure-random-bytes` build a host `Vec` of the requested
//! length before the bytes reach guest memory, so the per-store memory limiter never sees it. The host
//! caps one call at `RANDOM_CAP` bytes and refuses a larger request before allocating. A guest can also
//! create component handles without dropping them (`get-stdout` in a loop); the host caps live handles
//! per store at `HANDLE_CAP`.
//!
//! The fixture's guest memory (4 pages) and `realloc` are sized so lowering a `RANDOM_CAP + 1` list
//! cannot fail on its own: when that call traps, the host refusal is the only possible cause.
use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store as _};
use crate::wasi_limits::WasiLimits;
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};
use std::sync::Arc;

const RANDOM_CAP: u64 = 65_536;
const HANDLE_CAP: u32 = 10_000;
/// The most handles a guest actually holds live: wasmtime counts one handle of its own against the store
/// cap, so a loop of `HANDLE_CAP` creations already traps (measured: 9,999 served, 10,000 refused).
const HANDLES_SERVED: u32 = HANDLE_CAP - 1;

fn opts() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits { fuel: 10_000_000_000, memory_bytes: 32 << 20, wall_clock_ms: 20_000 },
        allowed_calls: Default::default(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

/// A verb whose `invoke` runs `body` and returns the 4 bytes at `$out` (`$h`, little endian) as its output.
fn component(imports: &str, lowers: &str, core_imports: &str, body: &str, inst: &str) -> Vec<u8> {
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
    (func (export "invoke") (param i32 i32) (result i32) (local $h i32) (local $n i32)
      {body}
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
fn random_wasm(len: u64, insecure: bool) -> Vec<u8> {
    let (iface, func) =
        if insecure { ("insecure", "get-insecure-random-bytes") } else { ("random", "get-random-bytes") };
    component(
        &format!(
            r#"(import "wasi:random/{iface}@0.2.0" (instance $r (export "{func}" (func (param "len" u64) (result (list u8))))))"#
        ),
        &format!(
            r#"(core func $g (canon lower (func $r "{func}") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#
        ),
        r#"(import "h" "g" (func $g (param i64 i32)))"#,
        // The list result lands at 64 (ptr) / 68 (len); report the len.
        &format!("i64.const {len} i32.const 64 call $g i32.const 68 i32.load local.set $h"),
        r#"(with "h" (instance (export "g" (func $g))))"#,
    )
}

/// Creates `n` live `output-stream` handles through `wasi:cli/stdout.get-stdout`, never dropping one.
fn handles_wasm(n: u32) -> Vec<u8> {
    component(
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

fn in_process() -> Arc<dyn Executor> {
    Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap())
}

fn invoke(exec: &Arc<dyn Executor>, wasm: &[u8]) -> Result<Vec<u8>, InvokeError> {
    exec.deploy("al:probe", wasm, opts()).expect("deploy");
    exec.invoke("al:probe", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
}

fn served_len(r: Result<Vec<u8>, InvokeError>, what: &str) -> u32 {
    let b = r.unwrap_or_else(|e| panic!("{what}: expected the call to be served, got {e:?}"));
    u32::from_le_bytes(b.as_slice().try_into().unwrap_or_else(|_| panic!("{what}: output {b:?}")))
}

fn assert_refused(r: Result<Vec<u8>, InvokeError>, what: &str) {
    match r {
        Err(InvokeError::VerbFailed(f)) if f.code() == "trap" => {}
        // Under process isolation the worker's trap reaches the parent as a `Remote` with code `trap`.
        Err(InvokeError::Remote { code, .. }) if code == "trap" => {}
        other => panic!("{what}: expected the host to refuse with a trap, got {other:?}"),
    }
}

fn random_pair(insecure: bool) {
    let exec = in_process();
    let name = if insecure { "get-insecure-random-bytes" } else { "get-random-bytes" };
    let n = served_len(invoke(&exec, &random_wasm(RANDOM_CAP, insecure)), &format!("{name}({RANDOM_CAP})"));
    assert_eq!(u64::from(n), RANDOM_CAP, "{name}: wrong length served");
    assert_refused(invoke(&exec, &random_wasm(RANDOM_CAP + 1, insecure)), &format!("{name}({})", RANDOM_CAP + 1));
}

fn random_bytes_served_at_the_cap_and_refused_above() {
    random_pair(false);
}

fn insecure_random_bytes_served_at_the_cap_and_refused_above() {
    random_pair(true);
}

fn live_handles_below_the_cap_are_served_and_above_are_refused() {
    let exec = in_process();
    // `$h` holds the last handle index; any value is fine, the call must just complete.
    let _ = served_len(invoke(&exec, &handles_wasm(HANDLES_SERVED)), &format!("{HANDLES_SERVED} live handles"));
    assert_refused(invoke(&exec, &handles_wasm(HANDLE_CAP + 1)), &format!("{} live handles", HANDLE_CAP + 1));
}

/// The isolation worker re-execs the same binary and builds its stores through the same code, but the
/// caps must hold there too: these cells run through a real worker process.
fn worker_executor() -> Option<(Arc<dyn Executor>, tempfile::TempDir)> {
    worker_executor_with(WasiLimits::default())
}

fn worker_executor_with(limits: WasiLimits) -> Option<(Arc<dyn Executor>, tempfile::TempDir)> {
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return None;
    };
    let dir = tempfile::tempdir().unwrap();
    let inner = WasmtimeExecutor::new_with_wasi_limits(
        Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap()),
        limits,
    )
    .unwrap();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
    pe.with_test_compile_child();
    pe.set_exe(bin);
    pe.set_worker_timeout_ms(30_000);
    Some((Arc::new(pe), dir))
}

fn random_cap_holds_under_process_isolation() {
    let Some((exec, _dir)) = worker_executor() else { return };
    let n = served_len(invoke(&exec, &random_wasm(RANDOM_CAP, false)), "worker get-random-bytes(cap)");
    assert_eq!(u64::from(n), RANDOM_CAP);
    assert_refused(invoke(&exec, &random_wasm(RANDOM_CAP + 1, false)), "worker get-random-bytes(cap+1)");
}

fn handle_cap_holds_under_process_isolation() {
    let Some((exec, _dir)) = worker_executor() else { return };
    let _ = served_len(invoke(&exec, &own_resources_wasm(HANDLES_SERVED)), "worker: cap-1 live handles");
    assert_refused(invoke(&exec, &own_resources_wasm(HANDLE_CAP + 1)), "worker: cap+1 live handles");
}

/// A component-defined resource: `resource.new` in a loop, no import and no host table entry, so only
/// the store's component-handle cap can stop it (the `get-stdout` cell above trips the host
/// `ResourceTable` cap first).
fn own_resources_wasm(n: u32) -> Vec<u8> {
    component(
        "(type $r (resource (rep i32)))",
        "(core func $new (canon resource.new $r))",
        r#"(import "h" "new" (func $new (param i32) (result i32)))"#,
        &format!("(loop $l local.get $n call $new local.set $h local.get $n i32.const 1 i32.add local.tee $n i32.const {n} i32.lt_u br_if $l)"),
        r#"(with "h" (instance (export "new" (func $new))))"#,
    )
}

fn component_defined_resources_are_capped_per_store() {
    let exec = in_process();
    let _ = served_len(invoke(&exec, &own_resources_wasm(HANDLES_SERVED)), "cap-1 live component-defined handles");
    assert_refused(invoke(&exec, &own_resources_wasm(HANDLE_CAP + 1)), "cap+1 live component-defined handles");
}

/// `wasi:io/poll.poll` over a list of `n` copies of one pollable (a `subscribe-duration(0)`): the host
/// lifts the whole guest-sized list.
fn poll_list_wasm(n: u32) -> Vec<u8> {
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

fn poll_list_of_own_pollables_is_refused_above_the_cap() {
    let exec = in_process();
    // A top-level guest lends its own handles, and those are charged against the store's handle cap, so
    // this cell does not prove the `poll` shadow; `lowered_poll_cap_is_served_at_the_limit_and_refused_above` does.
    let n = served_len(invoke(&exec, &poll_list_wasm(9_000)), "poll over 9000 pollables");
    assert_eq!(n, 9_000, "every pollable is ready, so the ready list has one entry per element");
    assert_refused(invoke(&exec, &poll_list_wasm(HANDLE_CAP + 1)), "poll over cap+1 pollables");
    assert_refused(invoke(&exec, &poll_list_wasm(1_000_000)), "poll over 1,000,000 pollables");
}

/// `[method]output-stream.write` of `n` zero bytes to stdout; the output is the discriminant of the
/// returned `result<_, stream-error>` (0 = ok).
fn write_wasm(n: u32) -> Vec<u8> {
    write_method_wasm("write", n)
}

/// `write_wasm` for `[method]output-stream.<method>` (`write` or `blocking-write-and-flush`: same signature).
fn write_method_wasm(method: &str, n: u32) -> Vec<u8> {
    component(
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
fn write_zeroes_wasm(method: &str, n: u64) -> Vec<u8> {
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

/// The zero-fill forms are held to the same settings as their byte-list siblings, not the stock permit.
fn lowered_zero_fill_caps_are_served_at_the_limit_and_refused_above() {
    let exec = limited(|l| {
        l.stream_write_bytes = 1000;
        l.blocking_write_bytes = 100;
    });
    assert_eq!(
        served_len(invoke(&exec, &write_zeroes_wasm("write-zeroes", 1000)), "write-zeroes of 1000 at a cap of 1000"),
        0
    );
    assert_refused(invoke(&exec, &write_zeroes_wasm("write-zeroes", 1001)), "write-zeroes of 1001 at a cap of 1000");
    let m = "blocking-write-zeroes-and-flush";
    assert_eq!(served_len(invoke(&exec, &write_zeroes_wasm(m, 100)), "blocking zero-fill of 100 at a cap of 100"), 0);
    assert_refused(invoke(&exec, &write_zeroes_wasm(m, 101)), "blocking zero-fill of 101 at a cap of 100");
    // At the defaults the same requests are served, so the setting is what refused them.
    let dflt = in_process();
    assert_eq!(served_len(invoke(&dflt, &write_zeroes_wasm("write-zeroes", 1001)), "default write-zeroes of 1001"), 0);
    assert_eq!(served_len(invoke(&dflt, &write_zeroes_wasm(m, 101)), "default blocking zero-fill of 101"), 0);
}

/// restact#1094: a write beyond the permit `check-write` advertises (64 KiB for the discarding sink) is an
/// error under WASI; the stock sink ignores the permit and copies whatever the guest lifted.
fn output_stream_write_is_served_at_the_permit_and_refused_above() {
    let exec = in_process();
    let disc = served_len(invoke(&exec, &write_wasm(65_536)), "write of exactly the permit");
    assert_eq!(disc, 0, "a write of exactly the permit is accepted");
    match invoke(&exec, &write_wasm(65_537)) {
        Err(InvokeError::VerbFailed(f)) if f.code() == "trap" => {}
        Ok(b) => assert_ne!(
            u32::from_le_bytes(b.as_slice().try_into().unwrap()),
            0,
            "a write beyond the permit must be refused, not accepted"
        ),
        other => panic!("write of permit+1: unexpected {other:?}"),
    }
}

/// `wasi:io/poll.poll` over `k` copies of ONE borrow, issued by a nested component. Each copy is a
/// lend charged against the store's handle cap as it is lifted, after the stock lift has reserved the
/// whole list; the host's `poll` shadow bounds the list before that reservation.
/// The outer component makes a pollable and lends it to the inner one, which builds the list.
fn nested_poll_wasm(k: u32) -> Vec<u8> {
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

fn poll_list_of_one_borrow_is_refused_at_the_handle_cap() {
    // Each lent copy counts against the handle cap, which the live handles share, so the lend traps
    // at that cap; the poll cap's own refusal is pinned under a lowered poll cap.
    let exec = in_process();
    let n = served_len(invoke(&exec, &nested_poll_wasm(9_000)), "nested poll over 9000 copies of one borrow");
    assert_eq!(n, 9_000, "every copy is the one ready pollable, so the ready list has one entry per element");
    assert_refused(invoke(&exec, &nested_poll_wasm(HANDLE_CAP)), "nested poll over cap copies of one borrow");
    assert_refused(invoke(&exec, &nested_poll_wasm(1_000_000)), "nested poll over 1,000,000 copies of one borrow");
}

/// The output-stream write bound equals the permit the sink advertises: `check-write` on stdout returns
/// exactly 65,536, which is what keeps `write` and its permit in step.
fn stdout_check_write_permit_is_the_write_bound() {
    let wasm = check_write_wasm();
    let exec = in_process();
    let permit = served_len(invoke(&exec, &wasm), "check-write on stdout");
    assert_eq!(permit, 65_536, "the sink's permit must equal the write bound");
}

/// `check-write` on stdout; the output is the permit it advertises.
fn check_write_wasm() -> Vec<u8> {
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

// restact#1235: each cap is a setting. Every cell below configures the executor through `WasiLimits`
// at a value well under the default, and checks the cap holds exactly there, not at the default.

fn limited(f: impl FnOnce(&mut WasiLimits)) -> Arc<dyn Executor> {
    let mut l = WasiLimits::default();
    f(&mut l);
    Arc::new(WasmtimeExecutor::new_with_wasi_limits(Arc::new(MemStore::new()), l).unwrap())
}

fn lowered_random_cap_is_served_at_the_limit_and_refused_above() {
    let exec = limited(|l| l.random_bytes = 1000);
    for insecure in [false, true] {
        let n = served_len(invoke(&exec, &random_wasm(1000, insecure)), "random(1000) at a cap of 1000");
        assert_eq!(n, 1000);
        assert_refused(invoke(&exec, &random_wasm(1001, insecure)), "random(1001) at a cap of 1000");
        // A request the default would serve is refused: the setting, not the constant, decides.
        assert_refused(invoke(&exec, &random_wasm(RANDOM_CAP, insecure)), "random(65536) at a cap of 1000");
    }
}

fn raised_random_cap_serves_above_the_old_default() {
    let exec = limited(|l| l.random_bytes = 2 * 65_536);
    let n = served_len(invoke(&exec, &random_wasm(65_537, false)), "random(65537) at a cap of 131072");
    assert_eq!(n, 65_537);
}

fn lowered_handle_cap_is_served_below_and_refused_above() {
    let exec = limited(|l| l.handles = 50);
    // As at the default, one handle is the runtime's own: a cap of 50 serves 49 and refuses 51.
    let _ = served_len(invoke(&exec, &own_resources_wasm(49)), "49 component-defined handles at a cap of 50");
    assert_refused(invoke(&exec, &own_resources_wasm(51)), "51 component-defined handles at a cap of 50");
    let _ = served_len(invoke(&exec, &handles_wasm(49)), "49 stdout handles at a cap of 50");
    assert_refused(invoke(&exec, &handles_wasm(51)), "51 stdout handles at a cap of 50");
}

fn lowered_poll_cap_is_served_at_the_limit_and_refused_above() {
    let exec = limited(|l| l.poll_list = 100);
    let n = served_len(invoke(&exec, &nested_poll_wasm(100)), "nested poll over 100 at a cap of 100");
    assert_eq!(n, 100);
    assert_refused(invoke(&exec, &nested_poll_wasm(101)), "nested poll over 101 at a cap of 100");
}

fn a_lowered_poll_cap_leaves_the_handle_cap_and_a_lowered_handle_cap_bounds_a_borrow_list() {
    // Lower the poll cap only: live handles still reach the default handle cap.
    let exec = limited(|l| l.poll_list = 100);
    let _ =
        served_len(invoke(&exec, &own_resources_wasm(HANDLES_SERVED)), "default handle cap with a lowered poll cap");
    assert_refused(invoke(&exec, &own_resources_wasm(HANDLE_CAP + 1)), "handles above the default cap");
    // Lower the handle cap only: every lent copy of the borrow counts against it, so a list under the
    // default poll cap is refused once the copies and the live handles pass the handle cap.
    let exec = limited(|l| l.handles = 50);
    let n = served_len(invoke(&exec, &nested_poll_wasm(40)), "nested poll over 40 with a handle cap of 50");
    assert_eq!(n, 40);
    assert_refused(invoke(&exec, &nested_poll_wasm(50)), "nested poll over 50 with a handle cap of 50");
    assert_refused(invoke(&exec, &nested_poll_wasm(9_000)), "nested poll over 9000 with a handle cap of 50");
}

fn lowered_stream_write_cap_is_served_at_the_limit_and_refused_above() {
    let exec = limited(|l| l.stream_write_bytes = 1000);
    assert_eq!(served_len(invoke(&exec, &write_wasm(1000)), "write of 1000 at a cap of 1000"), 0);
    match invoke(&exec, &write_wasm(1001)) {
        Err(InvokeError::VerbFailed(f)) if f.code() == "trap" => {}
        Ok(b) => assert_ne!(
            u32::from_le_bytes(b.as_slice().try_into().unwrap()),
            0,
            "a write of 1001 at a cap of 1000 must be refused"
        ),
        other => panic!("write of 1001: unexpected {other:?}"),
    }
    // The advertised permit follows the setting, so a well-behaved guest never exceeds it.
    assert_eq!(
        served_len(invoke(&exec, &check_write_wasm()), "check-write"),
        1000,
        "the permit must equal the write bound"
    );
}

fn lowered_blocking_write_cap_is_served_at_the_limit_and_refused_above() {
    let exec = limited(|l| l.blocking_write_bytes = 100);
    let method = "blocking-write-and-flush";
    assert_eq!(served_len(invoke(&exec, &write_method_wasm(method, 100)), "blocking write of 100 at a cap of 100"), 0);
    assert_refused(invoke(&exec, &write_method_wasm(method, 101)), "blocking write of 101 at a cap of 100");
    // The two write caps are separate settings: the plain write is still allowed 5000 bytes.
    assert_eq!(served_len(invoke(&exec, &write_wasm(5000)), "plain write of 5000"), 0);
}

fn lowered_table_cap_is_served_below_and_refused_above() {
    use crate::tests::invocation_memory_tests::table_verb;
    let exec = limited(|l| l.table_elements = 1000);
    // A table starts at one element; 1 + 998 stays under a cap of 1000.
    invoke(&exec, &table_verb(1, 998)).expect("a 999-element table fits a cap of 1000");
    assert!(invoke(&exec, &table_verb(1, 1100)).is_err(), "a 1101-element table must be refused at a cap of 1000");
    // The cap is per store across tables: two tables of 601 are 1202 together.
    assert!(
        invoke(&exec, &table_verb(2, 600)).is_err(),
        "1202 elements across two tables must be refused at a cap of 1000"
    );
    // The same growth is fine at the default, so the setting is what refused it.
    let dflt = in_process();
    invoke(&dflt, &table_verb(1, 1100)).expect("1101 elements fit the default cap");
}

fn lowered_caps_hold_under_process_isolation() {
    let l = WasiLimits {
        random_bytes: 1000,
        handles: 50,
        // Under the handle cap, which every lent copy of a borrow also counts against.
        poll_list: 30,
        stream_write_bytes: 1000,
        blocking_write_bytes: 100,
        table_elements: 1000,
    };
    let Some((exec, _dir)) = worker_executor_with(l) else { return };
    // The worker's environment is scrubbed, so it holds these values only if the parent handed them over.
    assert_eq!(served_len(invoke(&exec, &random_wasm(1000, false)), "worker random(1000)"), 1000);
    assert_refused(invoke(&exec, &random_wasm(1001, false)), "worker random(1001) at a cap of 1000");
    let _ = served_len(invoke(&exec, &own_resources_wasm(49)), "worker: 49 handles at a cap of 50");
    assert_refused(invoke(&exec, &own_resources_wasm(51)), "worker: 51 handles at a cap of 50");
    assert_eq!(served_len(invoke(&exec, &nested_poll_wasm(30)), "worker nested poll over 30"), 30);
    assert_refused(invoke(&exec, &nested_poll_wasm(31)), "worker nested poll over 31 at a cap of 30");
    assert_eq!(served_len(invoke(&exec, &write_wasm(1000)), "worker write of 1000"), 0);
    assert_refused(invoke(&exec, &write_wasm(1001)), "worker write of 1001 at a cap of 1000");
    let method = "blocking-write-and-flush";
    assert_eq!(served_len(invoke(&exec, &write_method_wasm(method, 100)), "worker blocking write of 100"), 0);
    assert_refused(invoke(&exec, &write_method_wasm(method, 101)), "worker blocking write of 101 at a cap of 100");
    use crate::tests::invocation_memory_tests::table_verb;
    invoke(&exec, &table_verb(1, 998)).expect("worker: a 999-element table fits a cap of 1000");
    assert!(
        invoke(&exec, &table_verb(1, 1100)).is_err(),
        "worker: a 1101-element table must be refused at a cap of 1000"
    );
}

/// A worker spawned without one of the six variables is a broken spawn: it exits non-zero naming the
/// variable and writes nothing to stdout.
fn a_worker_without_a_cap_variable_refuses_to_start() {
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    for (missing, _) in WasiLimits::default().as_env() {
        let mut cmd = std::process::Command::new(&bin);
        crate::tests::test_support::scrub_inherited_env(&mut cmd);
        cmd.env("RESTACT_WORKER", "1")
            .env("RESTACT_DATA_DIR", dir.path())
            .env("RESTACT_ANCESTRY_GUARD", "off")
            .env("RESTACT_OBJECT_BINDING", "implicit")
            .env("RESTACT_QUOTA_OBJECTS", "off")
            .env("RESTACT_QUOTA_STORAGE_BYTES", "off");
        for (k, v) in WasiLimits::default().as_env() {
            if k != missing {
                cmd.env(k, v);
            }
        }
        let out = cmd.stdin(std::process::Stdio::null()).output().unwrap();
        assert!(!out.status.success(), "{missing} missing: the worker must refuse to start");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(missing), "{missing} missing: stderr must name it: {err}");
        assert!(out.stdout.is_empty(), "{missing} missing: worker stdout must stay empty: {:?}", out.stdout);
    }
}

#[test]
fn wasi_default_random_handle_and_isolation_caps() {
    crate::tests::test_support::run_cases!(
        random_bytes_served_at_the_cap_and_refused_above,
        insecure_random_bytes_served_at_the_cap_and_refused_above,
        live_handles_below_the_cap_are_served_and_above_are_refused,
        random_cap_holds_under_process_isolation,
        handle_cap_holds_under_process_isolation,
        component_defined_resources_are_capped_per_store,
    );
}

#[test]
fn wasi_poll_and_stream_write_caps() {
    crate::tests::test_support::run_cases!(
        poll_list_of_own_pollables_is_refused_above_the_cap,
        lowered_zero_fill_caps_are_served_at_the_limit_and_refused_above,
        output_stream_write_is_served_at_the_permit_and_refused_above,
        poll_list_of_one_borrow_is_refused_at_the_handle_cap,
        stdout_check_write_permit_is_the_write_bound,
    );
}

#[test]
fn wasi_lowered_and_raised_in_process_caps() {
    crate::tests::test_support::run_cases!(
        lowered_random_cap_is_served_at_the_limit_and_refused_above,
        raised_random_cap_serves_above_the_old_default,
        lowered_handle_cap_is_served_below_and_refused_above,
        lowered_poll_cap_is_served_at_the_limit_and_refused_above,
        a_lowered_poll_cap_leaves_the_handle_cap_and_a_lowered_handle_cap_bounds_a_borrow_list,
        lowered_stream_write_cap_is_served_at_the_limit_and_refused_above,
        lowered_blocking_write_cap_is_served_at_the_limit_and_refused_above,
        lowered_table_cap_is_served_below_and_refused_above,
    );
}

#[test]
fn wasi_lowered_caps_process_isolation_and_missing_env_refusal() {
    crate::tests::test_support::run_cases!(
        lowered_caps_hold_under_process_isolation,
        a_worker_without_a_cap_variable_refuses_to_start,
    );
}
