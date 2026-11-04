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
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};
use std::sync::Arc;

const RANDOM_CAP: u64 = 65_536;
const HANDLE_CAP: u32 = 10_000;

fn opts() -> DeployOptions {
    DeployOptions {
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
  (core module $libc (memory (export "memory") 4)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096))
  (core instance $libc (instantiate $libc))
  {lowers}
  (core module $m
    {core_imports}
    (import "libc" "memory" (memory 4))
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
    let (iface, func) = if insecure { ("insecure", "get-insecure-random-bytes") } else { ("random", "get-random-bytes") };
    component(
        &format!(r#"(import "wasi:random/{iface}@0.2.0" (instance $r (export "{func}" (func (param "len" u64) (result (list u8))))))"#),
        &format!(r#"(core func $g (canon lower (func $r "{func}") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#),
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
        Err(InvokeError::Trap(_)) => {}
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

#[test]
fn random_bytes_served_at_the_cap_and_refused_above() {
    random_pair(false);
}

#[test]
fn insecure_random_bytes_served_at_the_cap_and_refused_above() {
    random_pair(true);
}

#[test]
fn live_handles_below_the_cap_are_served_and_above_are_refused() {
    let exec = in_process();
    let below = HANDLE_CAP - 1_000;
    // `$h` holds the last handle index; any value is fine, the call must just complete.
    let _ = served_len(invoke(&exec, &handles_wasm(below)), &format!("{below} live handles"));
    assert_refused(invoke(&exec, &handles_wasm(HANDLE_CAP + 1)), &format!("{} live handles", HANDLE_CAP + 1));
}

/// The isolation worker re-execs the same binary and builds its stores through the same code, but the
/// cap must hold there too: run the random pair through a real worker process.
#[test]
fn random_cap_holds_under_process_isolation() {
    let Some(bin) = crate::delegation_stamp_tests::host_binary() else {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "restactd binary");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let inner = WasmtimeExecutor::new(Arc::new(FsStore::open(dir.path()).unwrap())).unwrap();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    FsStore::open(dir.path()).unwrap().page_token_key(&[7u8; 32]).unwrap();
    pe.set_exe(bin);
    pe.set_worker_timeout_ms(30_000);
    let exec: Arc<dyn Executor> = Arc::new(pe);
    let n = served_len(invoke(&exec, &random_wasm(RANDOM_CAP, false)), "worker get-random-bytes(cap)");
    assert_eq!(u64::from(n), RANDOM_CAP);
    assert_refused(invoke(&exec, &random_wasm(RANDOM_CAP + 1, false)), "worker get-random-bytes(cap+1)");
}
