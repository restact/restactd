//! A component refused for its loaded-component charge leaves one operator-side line, from a deploy
//! (`origin=deploy`) or from the first-use load of a stored component (`origin=load`, in process and in a child),
//! with the same discipline as the lazy path's `compile refused:` line: host-computed values only, never what the
//! caller sent. A repeat of a refused load is answered from the negative cache and writes no second line.
//!
//! The line, exactly:
//! `compile refused: class=refused reason=charge origin=<deploy|load> sha256=<first 12 hex> charge=<bytes> ceiling=<bytes>`

use std::sync::Arc;
use std::time::Duration;

use crate::compile_cache::log_charge_refusal;
use crate::compile_cache::sched::Scheduler;
use crate::compile_child::{ChildConfig, Class, CompileFailure, CompileMode, Refusal};
use crate::store::MemStore;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::compile_charge_ceiling_tests::{cache_in, d8_detail, deploy_opts, padded_verb, real_exe, PAD_UNDER};
use crate::wasm_exec::component_charge::{component_charge, CensusPolicy, CEILING};
use crate::wasm_exec::{DeployError, WasmtimeExecutor};
use tracing_subscriber::layer::SubscriberExt;

/// The route a caller names; it must never reach the line.
const CALLER_ROUTE: &str = "chargelog-caller-route:run";

fn lines_of(layer: &CaptureLayer) -> Vec<String> {
    layer
        .events()
        .into_iter()
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.starts_with("compile refused:"))
        .collect()
}

fn refused_deploy_logs_one_line(child: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut exec = WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), Some(cache_in(dir.path())))
        .expect("executor");
    if child {
        let cfg = ChildConfig::new(real_exe()).memory_mb(1024).cpu_seconds(120).deadline(Duration::from_secs(120));
        exec.set_compile_mode(CompileMode::Child(cfg));
        exec.set_compile_scheduler(Scheduler::new(1, 120));
    }
    let wasm = padded_verb(PAD_UNDER + 1);
    let sha12 = crate::store::sha256_hex(&wasm)[..12].to_string();

    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let out = exec.deploy(CALLER_ROUTE, &wasm, deploy_opts());
    drop(guard);

    let Err(err) = out else { panic!("a shape charged over the ceiling is refused") };
    assert!(matches!(err, DeployError::InvalidComponent(_)), "refused for its charge: {err:?}");

    let lines = lines_of(&layer);
    assert_eq!(lines.len(), 1, "child={child}: one line for the refused deploy: {lines:?}");
    let line = &lines[0];
    let charge: u64 = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("charge="))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("child={child}: the line carries `charge=<bytes>`: {line}"));
    assert!(charge > CEILING, "child={child}: the reported charge is the one that exceeded the ceiling: {line}");
    let want = format!(
        "compile refused: class=refused reason=charge origin=deploy sha256={sha12} charge={charge} ceiling={CEILING}"
    );
    assert_eq!(line, &want, "child={child}: the whole line, in this order");
    if !child {
        // In process the number is the host's own measurement of the compiled form.
        let policy = CensusPolicy { ceiling: u64::MAX, ..CensusPolicy::default() };
        let engine = WasmtimeExecutor::new(Arc::new(MemStore::new()))
            .expect("executor")
            .compile(&wasm)
            .expect("compiles")
            .engine()
            .clone();
        let (component, census) =
            crate::compile_cache::load_component_under(&policy, &CompileMode::InProcess, None, &engine, &wasm)
                .expect("loads with no ceiling");
        assert_eq!(
            charge,
            component_charge(&component, &census),
            "the logged charge is the component's measured charge"
        );
    }
    for caller in [CALLER_ROUTE, "chargelog", "alice", "invalid-component"] {
        assert!(!line.contains(caller), "child={child}: no caller input in the line (`{caller}`): {line}");
    }
}

/// A refusal that is not for the charge leaves no charge line, so the line is not every refusal's.
fn other_refusal_logs_no_charge_line(child: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut exec = WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), Some(cache_in(dir.path())))
        .expect("executor");
    if child {
        let cfg = ChildConfig::new(real_exe()).memory_mb(1024).cpu_seconds(120).deadline(Duration::from_secs(120));
        exec.set_compile_mode(CompileMode::Child(cfg));
        exec.set_compile_scheduler(Scheduler::new(1, 120));
    }
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let out = exec.deploy("chargelog-garbage:run", b"not a component", deploy_opts());
    drop(guard);
    assert!(matches!(out, Err(DeployError::InvalidComponent(_))), "child={child}: refused as a bad component");
    assert!(lines_of(&layer).iter().all(|l| !l.contains("reason=charge")), "child={child}: {:?}", lines_of(&layer));
}

#[test]
fn a_deploy_refused_for_another_reason_in_process_logs_no_charge_line() {
    other_refusal_logs_no_charge_line(false);
}

#[test]
fn a_deploy_refused_for_another_reason_in_a_child_logs_no_charge_line() {
    other_refusal_logs_no_charge_line(true);
}

/// A child killed after it reported a charge ended some other way, so the deploy log names no charge refusal.
#[test]
fn a_charge_report_on_a_failure_that_is_not_a_refusal_logs_nothing() {
    let layer = CaptureLayer::new();
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let mut f = CompileFailure {
        class: Class::Deadline,
        reason: Some(Refusal::Charge),
        detail: String::new(),
        status: None,
        charge: Some(CEILING + 1),
        limit: None,
    };
    log_charge_refusal("deploy", CEILING, || "0".repeat(64), &f);
    f.class = Class::Refused;
    log_charge_refusal("deploy", CEILING, || "0".repeat(64), &f);
    log_charge_refusal("load", CEILING, || "0".repeat(64), &f);
    drop(guard);
    let lines = lines_of(&layer);
    assert_eq!(lines.len(), 2, "only the refusals log: {lines:?}");
    assert!(lines[0].contains(" origin=deploy sha256=") && lines[1].contains(" origin=load sha256="), "{lines:?}");
}

#[test]
fn a_deploy_refused_for_its_charge_in_process_logs_one_line_naming_reason_sha_charge_and_ceiling() {
    refused_deploy_logs_one_line(false);
}

#[test]
fn a_deploy_refused_for_its_charge_in_a_child_logs_one_line_naming_reason_sha_charge_and_ceiling() {
    refused_deploy_logs_one_line(true);
}

/// A deploy under the ceiling logs no refusal, so the line is the charge's and not every deploy's.
#[test]
fn a_deploy_under_the_ceiling_logs_no_refusal_line() {
    let dir = tempfile::tempdir().unwrap();
    let exec = WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), Some(cache_in(dir.path())))
        .expect("executor");
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let out = exec.deploy("chargelog-under:run", &padded_verb(PAD_UNDER), deploy_opts());
    drop(guard);
    out.expect("a shape at or under the ceiling deploys");
    assert!(lines_of(&layer).is_empty(), "{:?}", lines_of(&layer));
}

/// The first-use load of a stored component that is over this host's ceiling (it was accepted under a higher
/// one) logs one `origin=load` line; the repeat call is answered from the negative cache and logs nothing.
#[test]
fn a_lazy_load_refused_for_its_charge_logs_one_origin_load_line_and_a_repeat_logs_none() {
    let wasm = padded_verb(PAD_UNDER + 1);
    let sha12 = crate::store::sha256_hex(&wasm)[..12].to_string();
    let data = tempfile::tempdir().unwrap();
    let mk = |higher: bool| {
        let mut e =
            WasmtimeExecutor::new_with_compile_cache(Arc::new(crate::store::FsStore::open(data.path()).unwrap()), None)
                .unwrap();
        if higher {
            e.set_charge_ceiling(4 * CEILING);
        }
        e
    };
    mk(true).deploy(CALLER_ROUTE, &wasm, deploy_opts()).expect("accepted under the higher ceiling");
    let e = mk(false);

    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let call = || {
        e.invoke(
            CALLER_ROUTE,
            Some(crate::wasm_exec::VerbKind::Action),
            &crate::auth::Principal::anonymous(),
            Vec::new(),
        )
    };
    let first = call().expect_err("the first-use load is refused");
    let after_first = lines_of(&layer);
    let again = call().expect_err("the repeat is refused too");
    let after_second = lines_of(&layer);
    drop(guard);

    assert_eq!(after_first.len(), 1, "one line for the refused first-use load: {after_first:?}");
    let line = &after_first[0];
    let charge: u64 = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("charge="))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("the line carries `charge=<bytes>`: {line}"));
    assert!(charge > CEILING, "the reported charge is the one that exceeded the ceiling: {line}");
    let want = format!(
        "compile refused: class=refused reason=charge origin=load sha256={sha12} charge={charge} ceiling={CEILING}"
    );
    assert_eq!(line, &want, "the whole line, in this order");
    for caller in [CALLER_ROUTE, "chargelog", "alice", "invalid-component"] {
        assert!(!line.contains(caller), "no caller input in the line (`{caller}`): {line}");
    }
    assert!(format!("{first:?}").contains(&d8_detail()), "the first answer carries the ceiling detail: {first:?}");
    assert_eq!(format!("{again:?}"), format!("{first:?}"), "the repeat gets the same answer, from the negative cache");
    assert_eq!(after_second, after_first, "the repeat of the same sha writes no second line");
}

/// The server's own first use compiles in a child: a refusal for its charge there logs one `origin=load` line
/// with the child's reported charge, and the repeat is answered from the negative cache without one.
#[test]
fn a_child_lazy_load_refused_for_its_charge_logs_one_origin_load_line_and_a_repeat_logs_none() {
    let wasm = padded_verb(PAD_UNDER + 1);
    let sha12 = crate::store::sha256_hex(&wasm)[..12].to_string();
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let mut seeder = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).expect("executor");
    seeder.set_charge_ceiling(4 * CEILING);
    seeder.deploy(CALLER_ROUTE, &wasm, deploy_opts()).expect("accepted under the higher ceiling");

    let mut e = WasmtimeExecutor::new_with_compile_cache(store, None).expect("executor");
    let cfg = ChildConfig::new(real_exe()).memory_mb(1024).cpu_seconds(120).deadline(Duration::from_secs(120));
    e.set_compile_mode(CompileMode::Child(cfg));
    e.set_compile_scheduler(Scheduler::new(1, 120));

    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let call = || {
        e.invoke(
            CALLER_ROUTE,
            Some(crate::wasm_exec::VerbKind::Action),
            &crate::auth::Principal::anonymous(),
            Vec::new(),
        )
    };
    let first = call().expect_err("the first-use load is refused");
    let after_first = lines_of(&layer);
    let again = call().expect_err("the repeat is refused too");
    let after_second = lines_of(&layer);
    drop(guard);

    let charged: Vec<&String> = after_first.iter().filter(|l| l.contains("reason=charge")).collect();
    assert_eq!(charged.len(), 1, "one charge line for the refused child load: {after_first:?}");
    let line = charged[0];
    let charge: u64 = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("charge="))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("the line carries the child's `charge=<bytes>`: {line}"));
    assert!(charge > CEILING, "the reported charge is the one that exceeded the ceiling: {line}");
    let want = format!(
        "compile refused: class=refused reason=charge origin=load sha256={sha12} charge={charge} ceiling={CEILING}"
    );
    assert_eq!(line, &want, "the whole line, in this order");
    assert!(!line.contains(CALLER_ROUTE) && !line.contains("chargelog"), "no caller input in the line: {line}");
    assert!(format!("{first:?}").contains(&d8_detail()), "the first answer carries the ceiling detail: {first:?}");
    assert_eq!(format!("{again:?}"), format!("{first:?}"), "the repeat gets the same answer, from the negative cache");
    assert_eq!(after_second, after_first, "the repeat writes no second line");
}
