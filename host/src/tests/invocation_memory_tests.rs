//! restact#986: a verb's `memory_bytes` bounds the TOTAL linear memory its invocation holds, not each
//! memory on its own. A component may contain many core instances, each with a memory of its own, so a
//! per-memory comparison lets one invocation hold N times the verb's cap.
//!
//! The fixture is a real verb (the world's `invoke` export) built from WAT: `n` core instances of one
//! memory module, plus a driver whose `invoke` grows every one of them by `grow_pages` and traps if any
//! growth is refused. Each memory is individually under the cap; together they are not.
//!
//! Every cell runs on both executor backends (in-process, and the process-isolation executor).
//!
//! Run with `cargo test -p restactd invocation_memory -- --test-threads=2`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store};
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};

const MIB: usize = 1024 * 1024;

/// A verb component with `n` memory-owning core instances (each starting at `init_pages`) and a driver
/// (one more memory, one page) whose `invoke` grows each of the `n` by `grow_pages`, trapping on refusal.
fn verb(n: usize, init_pages: usize, grow_pages: usize) -> Vec<u8> {
    wat::parse_str(verb_wat(n, init_pages, grow_pages)).expect("fixture is valid WAT")
}

pub(crate) fn verb_wat(n: usize, init_pages: usize, grow_pages: usize) -> String {
    let mut wat = format!(
        r#"(component
  (core module $mem
    (memory (export "memory") {init_pages})
    (func (export "grow") (param i32) (result i32) local.get 0 memory.grow))
"#
    );
    for i in 0..n {
        wat += &format!("  (core instance $m{i} (instantiate $mem))\n");
    }
    wat += "  (core module $drv\n";
    for i in 0..n {
        wat += &format!("    (import \"m{i}\" \"grow\" (func $g{i} (param i32) (result i32)))\n");
    }
    wat += r#"    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "invoke") (param i32 i32) (result i32)
"#;
    for i in 0..n {
        wat +=
            &format!("      (if (i32.eq (call $g{i} (i32.const {grow_pages})) (i32.const -1)) (then unreachable))\n");
    }
    wat += "      i32.const 0))\n  (core instance $d (instantiate $drv\n";
    for i in 0..n {
        wat += &format!("    (with \"m{i}\" (instance $m{i}))\n");
    }
    wat += r#"  ))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $d "invoke") (memory (core memory $d "memory")) (realloc (core func $d "realloc")))))"#;
    wat
}

fn opts(memory_bytes: usize) -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits { memory_bytes, ..Limits::default() },
        allowed_calls: HashSet::new(),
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

fn executors() -> Vec<(&'static str, Arc<dyn Executor>, Option<tempfile::TempDir>)> {
    let inproc: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    // The worker opens the data directory as its own store, so the parent must deploy into that same one.
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("worker store"));
    fs.page_token_key(&[7u8; 32]).expect("page-token key");
    let store: Arc<dyn Store> = fs;
    let inner = WasmtimeExecutor::new(store).expect("executor");
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
    let process: Arc<dyn Executor> = Arc::new(pe);
    vec![("in-process", inproc, None), ("process-isolation", process, Some(dir))]
}

/// Deploy `wasm` under `memory_bytes` and invoke it on every backend, bounded to 60 s per backend
/// (a hang is a failed cell, not a stuck suite).
fn run(wasm: &[u8], memory_bytes: usize) -> Vec<(&'static str, Result<Vec<u8>, InvokeError>)> {
    let mut out = Vec::new();
    for (backend, exec, _keep) in executors() {
        let route = "mem:probe";
        exec.deploy(route, wasm, opts(memory_bytes)).unwrap_or_else(|e| panic!("{backend}: deploy: {e:?}"));
        let (tx, rx) = std::sync::mpsc::channel();
        let e2 = exec.clone();
        std::thread::spawn(move || {
            let _ = tx.send(e2.invoke(route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new()));
        });
        let r =
            rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap_or_else(|_| panic!("{backend}: invoke hung"));
        out.push((backend, r));
    }
    out
}

fn assert_oom(cell: &str, wasm: &[u8], limit: usize) {
    for (backend, r) in run(wasm, limit) {
        match r {
            Err(InvokeError::OutOfMemory) => {}
            // Process isolation reports the worker's answer: 507 `memory-limit`.
            Err(InvokeError::Remote { status: 507, ref code, .. }) if code == "memory-limit" => {}
            other => {
                panic!("{cell}/{backend}: total memory over the {limit}-byte cap must be OutOfMemory, got {other:?}")
            }
        }
    }
}

fn assert_ok(cell: &str, wasm: &[u8], limit: usize) {
    for (backend, r) in run(wasm, limit) {
        if let Err(e) = r {
            panic!("{cell}/{backend}: within the {limit}-byte cap must succeed, got {e:?}");
        }
    }
}

/// Three memories grown to ~10 MiB each (30 MiB together) under a 16 MiB cap.
#[test]
fn many_memories_each_under_the_cap_but_together_over_it_are_refused() {
    assert_oom("grow", &verb(3, 1, 160), 16 * MIB);
}

/// Two memories already past the cap together at instantiation (initial sizes count).
#[test]
fn initial_memory_sizes_count_toward_the_total() {
    // 2 x 150 pages (~9.4 MiB each) = ~18.8 MiB against a 16 MiB cap; no growth at all.
    assert_oom("initial", &verb(2, 150, 0), 16 * MIB);
}

/// A hostile fan-out: far more memories than any cap could hold, each tiny on its own.
#[test]
fn a_wide_fan_out_of_small_memories_is_refused() {
    // 40 memories x ~1 MiB = ~40 MiB against an 8 MiB cap.
    assert_oom("fan-out", &verb(40, 1, 15), 8 * MIB);
}

/// Guard against over-counting: the same component under a cap that holds every memory succeeds.
#[test]
fn the_same_component_under_a_cap_that_holds_all_of_it_succeeds() {
    // 3 x ~10 MiB + the driver is ~31 MiB.
    assert_ok("roomy", &verb(3, 1, 160), 64 * MIB);
    assert_ok("roomy-initial", &verb(2, 150, 0), 64 * MIB);
}

/// Regression guard (passes today): one memory growing past the cap is refused.
#[test]
fn a_single_memory_past_the_cap_is_still_refused() {
    assert_oom("single", &verb(1, 1, 400), 16 * MIB); // ~25 MiB
    assert_ok("single-within", &verb(1, 1, 160), 16 * MIB); // ~10 MiB
                                                            // A single memory whose INITIAL size is past the cap (shows the limiter sees initial allocations).
    assert_oom("single-initial", &verb(1, 300, 0), 16 * MIB); // ~18.75 MiB
}

/// A verb with `n` table-owning core instances whose `invoke` grows each table by `grow` elements,
/// trapping on refusal (`table.grow` yields -1).
pub(crate) fn table_verb(n: usize, grow: usize) -> Vec<u8> {
    let mut wat = String::from(
        r#"(component
  (core module $tab
    (table (export "t") 1 funcref)
    (func (export "grow") (param i32) (result i32) ref.null func local.get 0 table.grow))
"#,
    );
    for i in 0..n {
        wat += &format!("  (core instance $m{i} (instantiate $tab))\n");
    }
    wat += "  (core module $drv\n";
    for i in 0..n {
        wat += &format!("    (import \"m{i}\" \"grow\" (func $g{i} (param i32) (result i32)))\n");
    }
    wat += r#"    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "invoke") (param i32 i32) (result i32)
"#;
    for i in 0..n {
        wat += &format!("      (if (i32.eq (call $g{i} (i32.const {grow})) (i32.const -1)) (then unreachable))\n");
    }
    wat += "      i32.const 0))\n  (core instance $d (instantiate $drv\n";
    for i in 0..n {
        wat += &format!("    (with \"m{i}\" (instance $m{i}))\n");
    }
    wat += r#"  ))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $d "invoke") (memory (core memory $d "memory")) (realloc (core func $d "realloc")))))"#;
    wat::parse_str(&wat).expect("fixture is valid WAT")
}

/// Tables are bounded in total too: three tables of ~60k elements (each under the per-table cap, 180k
/// together) are refused, while one of them alone fits.
#[test]
fn many_tables_each_under_the_cap_but_together_over_it_are_refused() {
    assert_oom("tables", &table_verb(3, 59_999), 64 * MIB);
    assert_ok("tables-within", &table_verb(1, 59_999), 64 * MIB);
}

/// Attacker cell: a table64 table grown by ~60k, then drained with a growth of -1 (an i64 delta that
/// overflows, so the grow FAILS). wasmtime reports such a failure to the limiter with no preceding
/// approval, so a limiter that backs out "the last approved grow" would forget the 60k and let the
/// next table grow too. The tally must only ever grow.
fn table64_drain_verb(n: usize, grow: u64) -> Vec<u8> {
    let mut wat = String::from(
        r#"(component
  (core module $tab
    (table (export "t") i64 1 funcref)
    (func (export "grow") (param i64) (result i64) ref.null func local.get 0 table.grow))
"#,
    );
    for i in 0..n {
        wat += &format!("  (core instance $m{i} (instantiate $tab))\n");
    }
    wat += "  (core module $drv\n";
    for i in 0..n {
        wat += &format!("    (import \"m{i}\" \"grow\" (func $g{i} (param i64) (result i64)))\n");
    }
    wat += r#"    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "invoke") (param i32 i32) (result i32)
"#;
    for i in 0..n {
        wat += &format!(
            "      (if (i64.eq (call $g{i} (i64.const {grow})) (i64.const -1)) (then unreachable))\n      (drop (call $g{i} (i64.const -1)))\n"
        );
    }
    wat += "      i32.const 0))\n  (core instance $d (instantiate $drv\n";
    for i in 0..n {
        wat += &format!("    (with \"m{i}\" (instance $m{i}))\n");
    }
    wat += r#"  ))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $d "invoke") (memory (core memory $d "memory")) (realloc (core func $d "realloc")))))"#;
    wat::parse_str(&wat).expect("fixture is valid WAT")
}

#[test]
fn a_failed_grow_never_gives_back_committed_table_elements() {
    assert_oom("table64-drain", &table64_drain_verb(3, 59_999), 64 * MIB);
}

/// One memory-owning core instance of `memories_verb`: its initial pages, optional declared maximum, the
/// pages `invoke` grows it by, and whether a refused grow (-1) traps the verb or is ignored.
struct Mem {
    init: usize,
    max: Option<usize>,
    grow: usize,
    trap_on_refusal: bool,
}

/// A verb whose memories each declare their own limits, grown in order by `invoke` (the driver adds a
/// one-page memory of its own). `verb_wat` has no way to give a memory a maximum.
fn memories_verb(mems: &[Mem]) -> Vec<u8> {
    let mut wat = String::from("(component\n");
    for (i, m) in mems.iter().enumerate() {
        let max = m.max.map(|x| format!(" {x}")).unwrap_or_default();
        wat += &format!(
            r#"  (core module $mod{i}
    (memory (export "memory") {init}{max})
    (func (export "grow") (param i32) (result i32) local.get 0 memory.grow))
  (core instance $m{i} (instantiate $mod{i}))
"#,
            init = m.init
        );
    }
    wat += "  (core module $drv\n";
    for i in 0..mems.len() {
        wat += &format!("    (import \"m{i}\" \"grow\" (func $g{i} (param i32) (result i32)))\n");
    }
    wat += r#"    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "invoke") (param i32 i32) (result i32)
"#;
    for (i, m) in mems.iter().enumerate() {
        if m.trap_on_refusal {
            wat +=
                &format!("      (if (i32.eq (call $g{i} (i32.const {})) (i32.const -1)) (then unreachable))\n", m.grow);
        } else {
            wat += &format!("      (drop (call $g{i} (i32.const {})))\n", m.grow);
        }
    }
    wat += "      i32.const 0))\n  (core instance $d (instantiate $drv\n";
    for i in 0..mems.len() {
        wat += &format!("    (with \"m{i}\" (instance $m{i}))\n");
    }
    wat += r#"  ))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $d "invoke") (memory (core memory $d "memory")) (realloc (core func $d "realloc")))))"#;
    wat::parse_str(&wat).expect("fixture is valid WAT")
}

/// A grow past the guest's own declared maximum is a memory-limit refusal (507), not a trap (500): the
/// draft's resource-limits rule is about the verb's memory, whichever bound it hit.
#[test]
fn growth_past_a_declared_maximum_is_out_of_memory_on_both_backends() {
    // 1 -> 3 pages against a declared maximum of 2, far under the 32 MiB cap.
    let wasm = memories_verb(&[Mem { init: 1, max: Some(2), grow: 2, trap_on_refusal: true }]);
    assert_oom("declared-max", &wasm, 32 * MIB);
}

/// Control: growing exactly to the declared maximum is allowed.
#[test]
fn growth_to_a_declared_maximum_succeeds() {
    let wasm = memories_verb(&[Mem { init: 1, max: Some(2), grow: 1, trap_on_refusal: true }]);
    assert_ok("declared-max-exact", &wasm, 32 * MIB);
}

/// A grow the guest's own maximum refuses must not be charged to the invocation's total, or a hostile
/// or merely unlucky verb exhausts its own budget on memory it never got.
#[test]
fn a_refused_growth_past_a_declared_maximum_is_not_charged() {
    // Budget 64 pages. A (max 2) asks for 40 and is refused; B then really grows by 40.
    // Held: driver 1 + A 1 + B 1 = 3, plus B's 40 = 43 <= 64. A charged 40 would make it 83.
    let wasm = memories_verb(&[
        Mem { init: 1, max: Some(2), grow: 40, trap_on_refusal: false },
        Mem { init: 1, max: None, grow: 40, trap_on_refusal: true },
    ]);
    assert_ok("refusal-uncharged", &wasm, 4 * MIB);
}

/// Declaring a maximum does not lift the verb's own limit: a grow far under the declared maximum but
/// past `mem_mb` is still refused.
#[test]
fn a_declared_maximum_above_the_limit_does_not_lift_it() {
    let wasm = memories_verb(&[Mem { init: 1, max: Some(1000), grow: 600, trap_on_refusal: true }]);
    assert_oom("declared-max-above-limit", &wasm, 32 * MIB);
}
