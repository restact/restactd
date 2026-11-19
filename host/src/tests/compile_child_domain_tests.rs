//! The compile child's own Landlock domain (ADR-0177, ADR-0164): after `set_limits` the child restricts itself to
//! the descriptors it already holds (its request and its memory map), so even in-process mode, where no worker
//! domain exists, an escaped compile cannot read the server's `environ`. The mode comes from the parent in the request header; the maps check fails closed.
//!
//! The names these tests drive in `crate::compile_child`:
//! - `ChildDomain { Off, BestEffort, Required }` (`Copy`, `Debug`, `PartialEq`) with `byte(self) -> u8` and
//!   `from_byte(u8) -> Option<Self>`;
//! - `ChildConfig::domain(self, ChildDomain) -> Self`; `ChildConfig::new` defaults to `BestEffort`, the in-process mode;
//! - `child_domain(process_isolation: bool, variable: Option<&str>) -> ChildDomain`, the pure mapping from
//!   `RESTACT_WORKER_CONFINEMENT` (ADR-0177 D7);
//! - `compile_request(&ChildConfig, &[u8; 32], &[u8]) -> Zeroizing<Vec<u8>>`, the bytes `compile_in_child` sends;
//! - `EXIT_CONFINEMENT: i32` (the fatal apply-failure code) and `EXIT_MAPPING` as `pub(crate)`;
//! - the debug-only (`cfg(debug_assertions)`) seam `ChildConfig::test_seam(self, &str) -> Self`, which hands the child
//!   `RESTACT_TEST_COMPILE_CHILD=<value>` (the child clears its environment otherwise). The child reads it only in a
//!   debug build, and acts on a compile request:
//!   - `apply-fail`: the domain's apply returns an error;
//!   - `maps-unreadable`: the `/proc/self/maps` read fails;
//!   - `maps-uncounted`: a shared writable line is appended to the maps text it checks;
//!   - `report-proc`: after the domain, in place of compiling, the child answers a `Refusal::Engine` frame whose message is
//!     `environ=<allowed|denied> maps=<allowed|denied> status=<allowed|denied>`, each the result of reading
//!     `/proc/<ppid>/environ`, `/proc/self/maps` and `/proc/self/status`.
//!
//! Run with `cargo test -p restactd --lib compile_child_domain`.
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

use wasmtime::component::Component;

use crate::compile_cache::{load_component_with, MAX_ENTRY_BYTES};
use crate::compile_child::{
    child_domain, compile_request, drive, ChildConfig, ChildDomain, Class, CompileFailure, CompileMode, DriveOptions, CHILD_MARKER,
    describe_domain, EXIT_CONFINEMENT, EXIT_MAPPING, EXIT_MAPS_UNREADABLE,
};
use crate::confine;
use crate::store::MemStore;
use crate::wasm_exec::WasmtimeExecutor;

fn tiny() -> Vec<u8> {
    wat::parse_str(
        r#"(component
            (core module $m (func (export "f")))
            (core instance $i (instantiate $m))
            (func (export "run") (canon lift (core func $i "f"))))"#,
    )
    .expect("wat")
}

fn child_exe() -> std::path::PathBuf {
    crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds; a child test never skips")
}

fn cfg() -> ChildConfig {
    ChildConfig::new(child_exe())
}

fn compile(cfg: ChildConfig) -> Result<Component, CompileFailure> {
    let exec = WasmtimeExecutor::new(std::sync::Arc::new(MemStore::new())).expect("executor");
    let engine = exec.compile(&tiny()).expect("the parent compiles in-process").engine().clone();
    load_component_with(&CompileMode::Child(cfg), None, &engine, &tiny()).map(|(component, _)| component)
}

fn failure(r: Result<Component, CompileFailure>) -> CompileFailure {
    match r {
        Ok(_) => panic!("the compile was expected to fail"),
        Err(f) => f,
    }
}

fn landlock() -> bool {
    if confine::kernel_abi().is_none() {
        eprintln!("SKIP: Landlock is not available on this kernel");
        return false;
    }
    true
}

fn exit_code(f: &CompileFailure) -> i32 {
    f.status.as_deref().and_then(|s| s.strip_prefix("exit:")).and_then(|c| c.parse().ok()).unwrap_or_else(|| panic!("expected an exit status, got {:?}", f.status))
}

/// What the child could read after its domain, via the debug-only `report-proc` seam.
#[cfg(debug_assertions)]
fn report(cfg: ChildConfig) -> String {
    let f = failure(compile(cfg.test_seam("report-proc")));
    assert_eq!(f.class, Class::Refused, "the report seam answers a refusal frame: {f:?}");
    f.detail
}

// ----------------------------------------------------------- D: mode handling

/// ADR-0177 D7. Under isolation the child follows the variable (unset is `required`, as at boot); in-process it is
/// best-effort unless the variable is explicitly `off`, and `required` in-process never makes boot or the child fatal.
#[test]
fn child_domain_maps_isolation_and_the_variable_to_the_childs_mode() {
    use ChildDomain::{BestEffort, Off, Required};
    let cells: [(bool, Option<&str>, ChildDomain); 8] = [
        (true, None, Required),
        (true, Some("required"), Required),
        (true, Some("best-effort"), BestEffort),
        (true, Some("off"), Off),
        (false, None, BestEffort),
        (false, Some("required"), BestEffort),
        (false, Some("best-effort"), BestEffort),
        (false, Some("off"), Off),
    ];
    for (isolation, var, want) in cells {
        assert_eq!(child_domain(isolation, var), want, "isolation={isolation} {}={var:?}", confine::VARIABLE);
    }
}

/// The mode travels in the request header, never in an environment variable, and an unknown byte is a bad request.
#[test]
fn the_header_carries_the_mode_and_an_unknown_byte_is_a_bad_request() {
    for d in [ChildDomain::Off, ChildDomain::BestEffort, ChildDomain::Required] {
        assert_eq!(ChildDomain::from_byte(d.byte()), Some(d), "{d:?} round-trips");
    }
    assert_eq!(ChildDomain::from_byte(0xEE), None, "an unknown byte is not a mode");

    let key = [7u8; 32];
    let module = tiny();
    let req = |d| compile_request(&cfg().domain(d), &key, &module);
    let (off, best, required) = (req(ChildDomain::Off), req(ChildDomain::BestEffort), req(ChildDomain::Required));
    assert!(off.len() == best.len() && best.len() == required.len(), "the mode is a fixed-width field");
    // The mode byte is the one position where the three requests differ, whatever the layout is.
    let at: Vec<usize> = (0..off.len()).filter(|&i| off[i] != best[i] || best[i] != required[i]).collect();
    assert_eq!(at.len(), 1, "exactly one header byte carries the mode, found {at:?}");
    let i = at[0];
    assert!(off[i] != best[i] && best[i] != required[i] && off[i] != required[i], "the three modes encode differently");

    let run = |bytes: &[u8]| {
        let mut c = Command::new(child_exe());
        c.env_clear().env(CHILD_MARKER, "1");
        drive(c, bytes, DriveOptions::new(Duration::from_secs(60), 30, MAX_ENTRY_BYTES))
    };
    let ok = run(&off);
    assert_eq!(ok.class(), Class::Ok, "the unmodified request is well-formed: {:?}", ok.frame);
    let mut bad = off.to_vec();
    bad[i] = 0xEE;
    let d = run(&bad);
    assert_eq!(d.status.and_then(|s| s.code()), Some(1), "an unknown mode byte is EXIT_BAD_REQUEST: {:?}", d.status);
}

/// `required` makes a failed apply fatal, with its own exit code and never a success.
#[cfg(debug_assertions)]
#[test]
fn a_required_domain_that_cannot_apply_is_fatal_with_its_own_code() {
    let f = failure(compile(cfg().domain(ChildDomain::Required).test_seam("apply-fail")));
    assert_eq!(f.class, Class::Crash, "a fatal confinement failure is a failed compile: {f:?}");
    assert_eq!(exit_code(&f), EXIT_CONFINEMENT, "{f:?}");
    assert!(![0, 1, 3, 4, 5, 6, EXIT_MAPPING, EXIT_MAPS_UNREADABLE].contains(&EXIT_CONFINEMENT), "the code is distinct from every other child exit");
}

/// `best-effort` skips a domain it cannot apply and compiles normally; so does the in-process default.
#[cfg(debug_assertions)]
#[test]
fn a_best_effort_domain_that_cannot_apply_compiles_normally() {
    compile(cfg().domain(ChildDomain::BestEffort).test_seam("apply-fail")).expect("best-effort skips the domain and compiles");
    compile(cfg().test_seam("apply-fail")).expect("the in-process default is best-effort");
}

// ------------------------------------------------------ C: the parent's environ

/// In-process: the child is spawned the way the server spawns it, with the default mode. It loses the parent's
/// `/proc/<ppid>/environ` and every path under its own `/proc`, and keeps the memory map it opened before the domain
/// (the maps check re-reads that descriptor; `VmData` is read before the domain).
#[cfg(debug_assertions)]
#[test]
fn the_in_process_child_reaches_only_the_map_it_already_holds() {
    if !landlock() {
        return;
    }
    let r = report(cfg());
    assert!(r.contains("environ=denied"), "the child's domain must close the parent's environ: {r}");
    assert!(r.contains("maps=allowed"), "the child re-reads the map it opened before the domain: {r}");
    assert!(r.contains("status=denied"), "the domain grants no path under /proc: {r}");
}

/// Under isolation: a `ChildConfig` built the way `install_worker_compile` builds it, with `required`.
#[cfg(debug_assertions)]
#[test]
fn the_isolation_child_reaches_only_the_map_it_already_holds() {
    if !landlock() {
        return;
    }
    let r = report(cfg().memory_mb(1024).cpu_seconds(30).artifact_cap(MAX_ENTRY_BYTES).domain(ChildDomain::Required));
    assert!(r.contains("environ=denied"), "{r}");
    assert!(r.contains("maps=allowed") && r.contains("status=denied"), "{r}");
}

/// The baseline that makes the denials above mean something: with the domain off the same read succeeds.
#[cfg(debug_assertions)]
#[test]
fn with_the_domain_off_the_parents_environ_is_readable() {
    let r = report(cfg().domain(ChildDomain::Off));
    assert!(r.contains("environ=allowed"), "the probe's read must be open before any domain: {r}");
    assert!(r.contains("status=allowed"), "the probe's path read under /proc must be open before any domain: {r}");
}

/// Already true today; it guards the implementation against confining the child out of its own compile.
#[test]
fn a_compile_under_the_required_domain_still_succeeds() {
    if !landlock() {
        return;
    }
    compile(cfg().domain(ChildDomain::Required)).expect("the domain leaves what a compile needs");
}

// ------------------------------------------------------- A, B: the maps check

/// Under the domain an uncounted mapping is still refused with the mapping exit, in both modes that apply one.
#[cfg(debug_assertions)]
#[test]
fn an_uncounted_mapping_is_still_refused_under_the_domain() {
    if !landlock() {
        return;
    }
    for d in [ChildDomain::BestEffort, ChildDomain::Required] {
        let f = failure(compile(cfg().domain(d).test_seam("maps-uncounted")));
        assert_eq!(f.class, Class::Crash, "{d:?}: {f:?}");
        assert_eq!(exit_code(&f), EXIT_MAPPING, "{d:?}: the maps check still ends the child with the mapping exit");
    }
}

/// A read error on the memory map is a refusal, never a silent pass: a confined child that cannot read it must not
/// ship an artifact whose memory it could not check. The seam injects the error into the read result, so the
/// production error arm decides, and its exit code is its own: not the mapping's, not the confinement's.
#[cfg(debug_assertions)]
#[test]
fn a_maps_read_failure_is_a_refusal() {
    let f = failure(compile(cfg().domain(ChildDomain::Off).test_seam("maps-unreadable")));
    assert_eq!(f.class, Class::Crash, "an unreadable maps file refuses the compile: {f:?}");
    assert_eq!(exit_code(&f), EXIT_MAPS_UNREADABLE, "{f:?}");
    assert!(![EXIT_MAPPING, EXIT_CONFINEMENT].contains(&EXIT_MAPS_UNREADABLE), "the three codes are distinct");
}

// ------------------------------------------------------------- TCP and the wiring

/// The child can neither bind nor connect over TCP (ABI 4+); with the domain off the same connect succeeds, so the
/// refusal is the domain's. The listener is on an ephemeral loopback port.
#[cfg(debug_assertions)]
#[test]
fn the_child_cannot_connect_over_tcp_under_the_domain() {
    if confine::kernel_abi().is_none_or(|a| a < 4) {
        eprintln!("SKIP: Landlock TCP rules need ABI 4");
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
    let port = listener.local_addr().expect("addr").port();
    let report = |d| {
        let f = failure(compile(cfg().domain(d).test_seam(&format!("report-proc:{port}"))));
        assert_eq!(f.class, Class::Refused, "{f:?}");
        f.detail
    };
    assert!(report(ChildDomain::Off).contains("tcp=allowed"), "the connect works before any domain");
    for d in [ChildDomain::BestEffort, ChildDomain::Required] {
        let r = report(d);
        assert!(r.contains("tcp=denied"), "{d:?}: the domain must refuse a TCP connect: {r}");
        assert!(r.contains("maps=allowed"), "{d:?}: {r}");
    }
}

/// The `ChildConfig` the host builds takes its mode from the same two variables boot parses, in-process too: an
/// explicit `off` is honoured, and `required` never becomes fatal without isolation. The test builds the config
/// through the function `install_compile_ceiling` uses, so dropping its `.domain(..)` fails it.
#[test]
fn the_hosts_compile_child_config_carries_its_mode_from_the_environment() {
    use crate::server::serve::host_child_config;
    use ChildDomain::{BestEffort, Off, Required};
    let with = |iso: Option<&'static str>, var: Option<&'static str>| {
        host_child_config(std::path::PathBuf::from("restactd"), 1024, 30, move |k| match k {
            "RESTACT_ISOLATION" => iso.map(String::from),
            k if k == confine::VARIABLE => var.map(String::from),
            _ => None,
        })
        .domain_mode()
    };
    assert_eq!(with(None, None), BestEffort);
    assert_eq!(with(None, Some("off")), Off);
    assert_eq!(with(None, Some("required")), BestEffort);
    assert_eq!(with(Some("process"), None), Required);
    assert_eq!(with(Some("process"), Some("best-effort")), BestEffort);
    assert_eq!(with(Some("process"), Some("off")), Off);
}

/// The boot line names the child's mode and whether this kernel can apply it.
#[test]
fn the_boot_line_names_the_childs_domain_and_whether_the_kernel_can_apply_it() {
    assert_eq!(describe_domain(ChildDomain::Off, Some(6)), "off");
    assert_eq!(describe_domain(ChildDomain::Off, None), "off");
    assert_eq!(describe_domain(ChildDomain::Required, Some(6)), "required (landlock abi 6)");
    assert_eq!(describe_domain(ChildDomain::BestEffort, None), "best-effort (unavailable on this kernel)");
}

/// A worker's compile child follows the worker's own decision: a confined worker's child must confine, and a worker
/// told to skip spawns a child that skips.
#[test]
fn a_workers_compile_child_follows_the_workers_confinement() {
    use crate::compile_child::ChildDomain;
    use crate::confine::{ConfinePlan, PlanInputs, StoreInputs, WireConfinement};
    use crate::worker::worker_child_domain;
    let dir = tempfile::tempdir().unwrap();
    let plan = ConfinePlan::for_worker(&PlanInputs {
        abi: 6,
        store: StoreInputs::Fs { root: dir.path().to_path_buf() },
        compile_cache_root: None,
        exe: std::env::current_exe().unwrap(),
        withheld: Vec::new(),
    })
    .unwrap();
    assert_eq!(worker_child_domain(&WireConfinement::Apply(plan)), ChildDomain::Required);
    assert_eq!(worker_child_domain(&WireConfinement::Skip), ChildDomain::Off);
    assert_eq!(worker_child_domain(&WireConfinement::Undecided), ChildDomain::Required);
}
