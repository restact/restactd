//! The census sealed into the entry, the refusal reason for a charge, the open's admit and the real artifacts. The
//! cells that need no census API are in `compile_charge_ceiling_tests.rs`.
//!
//! The names, fixed here:
//! - `crate::compile_cache::load_component(Option<&CompileCache>, &Engine, &[u8]) -> anyhow::Result<(Component, Census)>`
//!   and `load_component_with(&CompileMode, Option<&CompileCache>, &Engine, &[u8]) -> Result<(Component, Census),
//!   CompileFailure>`, `Census` being `crate::wasm_exec::component_charge::Census`; and
//!   `load_component_deferred(..) -> anyhow::Result<(Component, Census, Option<PendingEntry>)>`.
//! - `crate::compile_child::Refusal::Charge` (wire byte 6).
//! - `cfg(test)` setters on `WasmtimeExecutor`: `set_charge_ceiling(&mut self, u64)` (the ceiling this executor
//!   compiles and opens under, default `CEILING`), `set_census_decode_fault(&mut self, bool)` (the census decode
//!   fails, in the child too under `Child` mode) and `compiles_started(&self) -> u64` (loads that began a compile,
//!   in this process or a child).
//! - `restact_cwasm::{seal, open}` as in `host/cwasm/tests/cwasm_suite/census_seal.rs`.
//!
//! Run with `cargo test -p restactd --lib compile_charge_census`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use restact_cwasm::Fingerprint;
use sha2::{Digest, Sha256};
use wasmtime::Engine;

use crate::auth::Principal;
use crate::compile_cache::{load_component, load_component_deferred, load_component_with, CompileCache};
use crate::compile_child::{ChildConfig, Class, CompileMode, Refusal};
use crate::store::{FsStore, MemStore};
use crate::tests::compile_charge_ceiling_tests::{
    cache_in, cwasm_files, d8_detail, deploy, deploy_opts, padded_verb, real_exe, rig_with, write_script, PAD_UNDER,
};
use crate::tests::component_charge_w1_tests::{run_cell, Outcome, Shape};
use crate::tests::require_artifact::{missing, Artifact};
use crate::wasm_exec::component_charge::{census_of, component_charge, Census, CEILING};
use crate::wasm_exec::{InvokeError, VerbKind, WasmtimeExecutor};

fn tiny() -> Vec<u8> {
    wat::parse_str(
        r#"(component
            (import "restact:test/host" (instance $h (export "ping" (func))))
            (core module $m (func (export "f")))
            (core instance $i (instantiate $m))
            (func (export "run") (canon lift (core func $i "f"))))"#,
    )
    .expect("wat")
}

fn parent_engine() -> Engine {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    exec.compile(&tiny()).expect("compiles").engine().clone()
}

fn child_mode() -> CompileMode {
    CompileMode::Child(ChildConfig::new(real_exe()).memory_mb(1024).deadline(Duration::from_secs(60)))
}

fn stats(e: &WasmtimeExecutor) -> crate::compile_cache::CompileCacheStats {
    e.compile_cache_stats()
}

// ----------------------------------------------------------------------- an undecodable census refuses the deploy

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn k1_a_census_that_cannot_be_decoded_refuses_the_deploy_like_a_charge_over_the_ceiling() {
    // In process only: the child refuses through the same census-and-charge function, and the byte-6 frame cells cover the parent's side.
    for child in [false] {
        let r = rig_with(child, |e| e.set_census_decode_fault(true));
        let reply = deploy(&r.st, "k1fault:run", &padded_verb(0)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "child={child}: {}", reply.text);
        assert!(
            reply.text.contains("invalid-component") && reply.text.contains(&d8_detail()),
            "child={child}: {}",
            reply.text
        );
        assert!(
            cwasm_files(&r.dir.path().join("cc")).is_empty(),
            "child={child}: a component the host cannot count stores nothing"
        );
    }
}

#[test]
fn k1_a_charge_frame_is_the_refused_class_with_the_charge_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = tmp.path().join("frame.sh");
    write_script(&exe, "#!/bin/sh\nprintf 'RACR1\\n\\002\\006\\001\\000x'\n");
    let engine = parent_engine();
    let f =
        load_component_with(&CompileMode::Child(ChildConfig::new(exe)), None, &engine, &tiny()).expect_err("refused");
    assert_eq!((f.class, f.reason), (Class::Refused, Some(Refusal::Charge)), "{f:?}");
}

// ----------------------------------------------------------------------- another census version recompiles

/// An entry whose census carries another version byte is a rejected entry too: the host's admit decodes strictly.
#[test]
fn c3_an_entry_with_another_census_version_is_rejected_and_recompiled() {
    let wasm = padded_verb(2);
    let tmp = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path());
    let mk = || {
        WasmtimeExecutor::new_with_compile_cache(Arc::new(FsStore::open(data.path()).unwrap()), Some(cfg.clone()))
            .unwrap()
    };
    let e1 = mk();
    e1.deploy("c3:ver", &wasm, deploy_opts()).expect("deploy");
    let path = cwasm_files(cfg.root())[0].clone();
    let comp = e1.compile(&wasm).unwrap();
    let digest: [u8; 32] = Sha256::digest(&wasm).into();
    let mut census = census_of(&comp.serialize().unwrap()).unwrap().encode();
    census[0] = census[0].wrapping_add(1);
    let sealed = restact_cwasm::seal(cfg.key(), &Fingerprint::of(comp.engine()), &digest, &comp, |_| {
        Ok::<_, String>(census.clone())
    })
    .unwrap();
    std::fs::write(&path, &sealed).unwrap();

    let e2 = mk();
    let r = e2.invoke("c3:ver", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
    assert!(r.is_ok(), "the verb still runs after the recompile: {:?}", r.err());
    assert_eq!(stats(&e2).rejected, 1, "{:?}", stats(&e2));
    assert_ne!(std::fs::read(&path).unwrap(), sealed, "recompiled and rewritten with the real census");
}

// ----------------------------------------------------------------------- a stored component over a higher ceiling

fn lazy_trap(r: Result<Vec<u8>, InvokeError>) -> String {
    match r {
        Err(InvokeError::Trap(m)) => m,
        other => panic!("the stored-component 500 (InvokeError::Trap), got {other:?}"),
    }
}

#[test]
fn k2_a_component_stored_under_a_higher_ceiling_answers_the_stored_component_500_and_is_not_compiled_again() {
    let wasm = padded_verb(PAD_UNDER + 1);
    let data = tempfile::tempdir().unwrap();
    let mk = |higher: bool| {
        let mut e =
            WasmtimeExecutor::new_with_compile_cache(Arc::new(FsStore::open(data.path()).unwrap()), None).unwrap();
        if higher {
            e.set_charge_ceiling(4 * CEILING);
        }
        e
    };
    mk(true).deploy("k2:lazy", &wasm, deploy_opts()).expect("accepted under the higher ceiling");
    let e = mk(false);
    let call = || e.invoke("k2:lazy", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
    assert!(lazy_trap(call()).contains(&d8_detail()));
    let after_first = e.compiles_started();
    assert_eq!(after_first, 1, "the first call compiled once");
    assert!(lazy_trap(call()).contains(&d8_detail()), "the same answer");
    assert_eq!(e.compiles_started(), after_first, "a second call within ten minutes does not compile again");
}

#[test]
fn k2_an_entry_sealed_under_the_higher_ceiling_is_rejected_at_the_open_and_the_recompile_refuses_it() {
    let wasm = padded_verb(PAD_UNDER + 1);
    let (tmp, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = cache_in(tmp.path());
    let mk = |higher: bool| {
        let mut e =
            WasmtimeExecutor::new_with_compile_cache(Arc::new(FsStore::open(data.path()).unwrap()), Some(cfg.clone()))
                .unwrap();
        if higher {
            e.set_charge_ceiling(4 * CEILING);
        }
        e
    };
    mk(true).deploy("k2:disk", &wasm, deploy_opts()).expect("accepted under the higher ceiling");
    assert_eq!(cwasm_files(cfg.root()).len(), 1, "its entry was sealed");
    let e = mk(false);
    let m = lazy_trap(e.invoke("k2:disk", Some(VerbKind::Action), &Principal::anonymous(), Vec::new()));
    assert!(m.contains(&d8_detail()), "{m}");
    let s = stats(&e);
    assert_eq!((s.hits, s.rejected), (0, 1), "the admit closure rejected the entry at the open: {s:?}");
}

// ----------------------------------------------------------------------- the real artifacts' charge

/// Every built example verb and both runners: the census `load_component` returns charges each at most half the
/// ceiling, and the charge covers what the measured-heap test finds.
#[test]
fn k3_the_real_artifacts_are_charged_at_most_half_the_ceiling_and_within_their_charge() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let mut found: Vec<(String, Artifact, PathBuf)> = Vec::new();
    for dir in std::fs::read_dir(repo.join("examples")).unwrap().flatten() {
        for triple in ["wasm32-wasip1", "wasm32-wasip2"] {
            let rel = dir.path().join("target").join(triple).join("release");
            let Ok(rd) = std::fs::read_dir(&rel) else { continue };
            for f in rd.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|x| x == "wasm")) {
                let name = dir.file_name().to_string_lossy().into_owned();
                let class = match name.as_str() {
                    "js-runner" => Artifact::Js,
                    "py-runner" => Artifact::Py,
                    _ => Artifact::Demo,
                };
                found.push((format!("{name}/{}", f.file_name().unwrap().to_string_lossy()), class, f));
            }
        }
    }
    for (class, what) in
        [(Artifact::Js, "js_runner.wasm"), (Artifact::Py, "py_runner.wasm"), (Artifact::Demo, "an example verb")]
    {
        if !found.iter().any(|(_, c, _)| std::mem::discriminant(c) == std::mem::discriminant(&class)) {
            missing(class, what);
        }
    }
    let scratch = repo.join("target/w1-scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let dir = tempfile::tempdir_in(&scratch).unwrap();
    let engine = parent_engine();
    for (name, class, path) in found {
        let bytes = std::fs::read(&path).unwrap();
        // A core module (a plain build output) is not a component; only components are loaded.
        if bytes.get(4..8) != Some(&[0x0d, 0, 1, 0]) {
            continue;
        }
        let (component, census) = load_component(None, &engine, &bytes).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        let charge = component_charge(&component, &census);
        if matches!(class, Artifact::Js | Artifact::Py) {
            eprintln!("K3 pinned charge of the runner {name}: {charge} of {CEILING}");
        }
        assert!(charge * 2 <= CEILING, "{name}: charged {charge}, over half the ceiling {CEILING}");
        run_cell(&Shape { name: name.clone(), wasm: bytes, outcome: Outcome::Accept, twin: None }, dir.path());
    }
}

// ----------------------------------------------------------------------- the census on every load path

/// One component, the same census on every path that loads it.
#[test]
fn k4_load_component_returns_the_same_census_on_every_path() {
    let engine = parent_engine();
    let wasm = tiny();
    let (_, want) = load_component(None, &engine, &wasm).expect("the cache off, in this process");
    assert_eq!(
        want,
        census_of(&engine_serialized(&engine, &wasm)).unwrap(),
        "and it is the census of the component's own artifact"
    );
    let in_child = |cache: Option<&CompileCache>| {
        load_component_with(&child_mode(), cache, &engine, &wasm).unwrap_or_else(|f| panic!("{f:?}")).1
    };
    assert_eq!(in_child(None), want, "the child's frame, the cache off");

    for (label, mode) in [("in process", CompileMode::InProcess), ("in a child", child_mode())] {
        let tmp = tempfile::tempdir().unwrap();
        let cache = CompileCache::for_engine(cache_in(tmp.path()), &engine);
        let cold = load_component_with(&mode, Some(&cache), &engine, &wasm).unwrap_or_else(|f| panic!("{f:?}")).1;
        assert_eq!(cold, want, "a compile {label} with the cache on");
        let warm = load_component_with(&mode, Some(&cache), &engine, &wasm).unwrap_or_else(|f| panic!("{f:?}")).1;
        assert_eq!(warm, want, "a disk open of the entry that compile wrote ({label})");
        assert_eq!(cache.stats().hits, 1, "the second load was an open");
    }

    // A worker loads through the call path's deferred load.
    let tmp = tempfile::tempdir().unwrap();
    let cache = CompileCache::for_engine(cache_in(tmp.path()), &engine);
    let (_, cold, pending) = load_component_deferred(Some(&cache), &engine, &wasm).expect("deferred, cold");
    assert_eq!(cold, want);
    pending.expect("a cold load carries its entry").store(&cache);
    let (_, warm, none) = load_component_deferred(Some(&cache), &engine, &wasm).expect("deferred, warm");
    assert_eq!((warm, none.is_none()), (want.clone(), true));
    let (_, off, _) = load_component_deferred(None, &engine, &wasm).expect("deferred, cache off");
    assert_eq!(off, want);
    let _: Census = want;
}

fn engine_serialized(engine: &Engine, wasm: &[u8]) -> Vec<u8> {
    crate::compile_cache::compile(engine, wasm).unwrap().serialize().unwrap()
}
