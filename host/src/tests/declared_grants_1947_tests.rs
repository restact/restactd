//! A record holds the DECLARED grant (`?compose=`, `?object=`, `?event=`, `?llm=`) and the effective grant is
//! that AND the code's imports, so code-only replacements and rollbacks end where the declaration allows.
//! The script cell needs the JS runner (`scripts/build-js-runner.sh`) and skips with a note without it.
//! Run with `cargo test -p restactd --lib declared_grants`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use crate::store::{MemStore, Store};
use crate::tests::link_at_deploy_tests::{opts, verb_component};
use crate::wasm_exec::{DeployOptions, VerbKind, WasmtimeExecutor};

/// One gated capability: the interface a component imports to declare it, and where each view reads it.
struct Cap {
    name: &'static str,
    iface: &'static str,
    effective: fn(&crate::registry::VerbInfo) -> bool,
    declared: fn(&crate::store::DeploymentRecord) -> bool,
    deny: fn(&mut DeployOptions),
}

const CAPS: [Cap; 3] = [
    Cap {
        name: "compose",
        iface: "rest-act:plugin/compose@0.1.0",
        effective: |v| v.granted_compose,
        declared: |r| r.granted_compose,
        deny: |o| o.grant_compose = false,
    },
    Cap {
        name: "object",
        iface: "rest-act:plugin/object@0.1.0",
        effective: |v| v.granted_data,
        declared: |r| r.granted_data,
        deny: |o| o.grant_data = false,
    },
    Cap {
        name: "event",
        iface: "rest-act:plugin/event@0.1.0",
        effective: |v| v.granted_event,
        declared: |r| r.granted_event,
        deny: |o| o.grant_event = false,
    },
];

fn importing(cap: &Cap) -> Vec<u8> {
    verb_component(&format!(r#"(import "{}" (instance))"#, cap.iface))
}

fn bare() -> Vec<u8> {
    verb_component("")
}

fn options(owner: &str) -> DeployOptions {
    let mut o = opts(VerbKind::Action, true, true);
    o.grant_event = true;
    o.policy = crate::policy::Policy::default_for(owner);
    o.deployed_by = Some(owner.to_string());
    o
}

fn open(store: &Arc<MemStore>) -> WasmtimeExecutor {
    WasmtimeExecutor::new(store.clone()).expect("executor")
}

fn info(e: &WasmtimeExecutor, route: &str) -> crate::registry::VerbInfo {
    e.verb_info(route).unwrap_or_else(|| panic!("{route} is not registered"))
}

fn record(store: &Arc<MemStore>, route: &str) -> crate::store::DeploymentRecord {
    store.deployment(route).expect("read").unwrap_or_else(|| panic!("no record at {route}"))
}

fn replace(e: &WasmtimeExecutor, route: &str, wasm: &[u8], by: &str) {
    e.replace_code(route, wasm, Some(by.to_string()), None, None)
        .expect("verb exists")
        .unwrap_or_else(|err| panic!("replace by {by}: {err:?}"));
}

#[test]
fn a_code_only_replacement_that_drops_an_import_and_one_that_restores_it_end_granted() {
    for cap in &CAPS {
        let store = Arc::new(MemStore::new());
        let e = open(&store);
        let route = format!("dg1947c{}:act", cap.name);
        e.deploy(&route, &importing(cap), options("alice")).expect("alice deploys");
        assert!((cap.effective)(&info(&e, &route)), "{}: granted at deploy", cap.name);
        assert!(info(&e, &route).owner_authored, "{}: alice authored it", cap.name);

        // bob drops the import: nothing is granted, but the declaration is kept, and alice no longer owns the code.
        replace(&e, &route, &bare(), "bob");
        assert!(!(cap.effective)(&info(&e, &route)), "{}: no import, no effective grant", cap.name);
        assert!((cap.declared)(&record(&store, &route)), "{}: the record still holds the declared allow", cap.name);
        assert!(
            !info(&e, &route).owner_authored,
            "{}: bob wrote the code, so ownedByCaller is false for alice",
            cap.name
        );

        // alice restores the import: the declared grant is effective again.
        replace(&e, &route, &importing(cap), "alice");
        assert!(
            (cap.effective)(&info(&e, &route)),
            "{}: alice's code-only replacement re-adds the import and the grant returns",
            cap.name
        );
        assert!(info(&e, &route).owner_authored, "{}: ownedByCaller is true for alice again", cap.name);
    }
}

#[test]
fn a_declared_allow_survives_a_code_only_replacement_that_adds_the_import_later() {
    for cap in &CAPS {
        let store = Arc::new(MemStore::new());
        let e = open(&store);
        let route = format!("dg1947a{}:act", cap.name);
        e.deploy(&route, &bare(), options("alice")).expect("deploys without the import");
        assert!(!(cap.effective)(&info(&e, &route)), "{}: nothing declared by the component", cap.name);
        replace(&e, &route, &importing(cap), "alice");
        assert!(
            (cap.effective)(&info(&e, &route)),
            "{}: the deployment allowed it and the code now imports it",
            cap.name
        );
    }
}

#[test]
fn a_declared_deny_survives_code_only_replacements_in_both_directions() {
    for cap in &CAPS {
        let store = Arc::new(MemStore::new());
        let e = open(&store);
        let route = format!("dg1947d{}:act", cap.name);
        let mut o = options("alice");
        (cap.deny)(&mut o);
        e.deploy(&route, &bare(), o).expect("deploys");
        for (what, wasm) in [("adds", importing(cap)), ("drops", bare()), ("re-adds", importing(cap))] {
            replace(&e, &route, &wasm, "alice");
            assert!(
                !(cap.effective)(&info(&e, &route)),
                "{}: a replacement that {what} the import never grants what the deployment denied",
                cap.name
            );
            assert!(
                !(cap.declared)(&record(&store, &route)),
                "{}: the declared deny stays denied after a replacement that {what} the import",
                cap.name
            );
        }
    }
}

#[test]
fn the_effective_grants_are_the_same_after_a_reload_from_the_store() {
    for cap in &CAPS {
        let store = Arc::new(MemStore::new());
        let e = open(&store);
        let route = format!("dg1947r{}:act", cap.name);
        e.deploy(&route, &importing(cap), options("alice")).expect("deploys");
        replace(&e, &route, &bare(), "bob");
        assert!(!(cap.effective)(&info(&e, &route)), "{}: precondition", cap.name);

        // A fresh executor over the same store indexes the stored record.
        let reloaded = open(&store);
        assert!(!(cap.effective)(&info(&reloaded, &route)), "{}: the reload reads the same effective grant", cap.name);
        assert!(!info(&reloaded, &route).owner_authored, "{}: and the same authorship", cap.name);

        // The declared allow outlived the reload, so the restoring replacement grants again.
        replace(&reloaded, &route, &importing(cap), "alice");
        assert!((cap.effective)(&info(&reloaded, &route)), "{}: restored after a reload", cap.name);
        let again = open(&store);
        assert!((cap.effective)(&info(&again, &route)), "{}: and the restored grant survives another reload", cap.name);
    }
}

#[test]
fn a_policy_only_write_after_a_dropped_import_keeps_the_declared_grant() {
    let cap = &CAPS[0];
    let store = Arc::new(MemStore::new());
    let e = open(&store);
    let route = "dg1947p:act";
    e.deploy(route, &importing(cap), options("alice")).expect("deploys");
    replace(&e, route, &bare(), "bob");
    let policy = crate::policy::Policy::default_for("alice");
    e.set_policy(route, policy, Some("alice".to_string()), None).expect("verb exists").expect("policy write");
    assert!(
        (cap.declared)(&record(&store, route)),
        "a policy write carries the declared allow, not the effective false"
    );
    replace(&e, route, &importing(cap), "alice");
    assert!((cap.effective)(&info(&e, route)), "the grant returns after the policy write");
}

/// A host with the llm connector configured, so a component may import `llm`.
fn open_with_llm(store: &Arc<MemStore>) -> WasmtimeExecutor {
    let cfg = match crate::egress::decide_egress_boot(
        Some("api.example.com:443"),
        Some("ws/{ws}/connectors"),
        false,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected the feature to configure, got {other:?}"),
    };
    let mut e = WasmtimeExecutor::new(store.clone()).expect("executor");
    e.set_egress_config(cfg);
    e
}

fn llm_component() -> Vec<u8> {
    verb_component(r#"(import "rest-act:plugin/llm@0.1.0" (instance))"#)
}

#[test]
fn a_wasm_verbs_declared_llm_allow_follows_the_code_through_replacements() {
    let store = Arc::new(MemStore::new());
    let e = open_with_llm(&store);
    let route = "dg1947l:act";
    let mut o = options("alice");
    o.grant_llm = true;
    e.deploy(route, &llm_component(), o).expect("alice deploys");
    assert!(info(&e, route).granted_llm, "granted at deploy: it declares llm and the deployment allowed it");

    replace(&e, route, &bare(), "alice");
    assert!(!info(&e, route).granted_llm, "no import, no effective llm");
    assert!(record(&store, route).granted_llm, "the record still holds the declared allow");

    replace(&e, route, &llm_component(), "alice");
    assert!(info(&e, route).granted_llm, "the code imports llm again, so the declared grant is effective again");
    let reloaded = open_with_llm(&store);
    assert!(info(&reloaded, route).granted_llm, "and a reload reads the same");
}

#[test]
fn a_rollback_to_code_that_imports_a_capability_grants_it_again() {
    for cap in &CAPS {
        let store = Arc::new(MemStore::new());
        let e = open(&store);
        let route = format!("dg1947b{}:act", cap.name);
        e.deploy(&route, &importing(cap), options("alice")).expect("deploys code A");
        let first = record(&store, &route).sha256;

        replace(&e, &route, &bare(), "alice");
        assert!(!(cap.effective)(&info(&e, &route)), "{}: code B drops the import", cap.name);

        e.rollback(&route, &first, None, None, Some("alice".to_string()), None, None)
            .expect("verb exists")
            .unwrap_or_else(|err| panic!("rollback: {err:?}"));
        assert_eq!(record(&store, &route).sha256, first, "{}: rolled back to A", cap.name);
        assert!(
            (cap.effective)(&info(&e, &route)),
            "{}: the declared grant is effective again under A's import",
            cap.name
        );
        assert!((cap.declared)(&record(&store, &route)), "{}: the record holds the declared allow", cap.name);
    }
}

#[test]
fn a_rollback_of_a_wasm_llm_verb_grants_llm_again() {
    let store = Arc::new(MemStore::new());
    let e = open_with_llm(&store);
    let route = "dg1947bl:act";
    let mut o = options("alice");
    o.grant_llm = true;
    e.deploy(route, &llm_component(), o).expect("deploys code A");
    let first = record(&store, route).sha256;
    replace(&e, route, &bare(), "alice");
    assert!(!info(&e, route).granted_llm, "code B drops the import");
    e.rollback(route, &first, None, None, Some("alice".to_string()), None, None)
        .expect("verb exists")
        .unwrap_or_else(|err| panic!("rollback: {err:?}"));
    assert!(info(&e, route).granted_llm, "llm is granted again under A's import");
}

/// A function-kind script verb is never granted llm, as deployed or as reloaded. The JS runner imports llm.
#[test]
fn a_function_kind_script_verb_is_never_granted_llm_deployed_or_reloaded() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(runner) = std::fs::read(&path) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js_runner.wasm");
        return;
    };
    let store = Arc::new(MemStore::new());
    let e = open(&store);
    e.register_script_runtime("text/javascript", &runner).expect("runner");
    let mut o = options("alice");
    o.kind = VerbKind::Function;
    o.source_media_type = "text/javascript".to_string();
    o.grant_llm = true;
    e.deploy_source("dg1947s:fn", b"export default () => 1;", o).expect("deploys");
    assert!(!info(&e, "dg1947s:fn").granted_llm, "never granted at deploy");
    let reloaded = open(&store);
    reloaded.register_script_runtime("text/javascript", &runner).expect("runner");
    assert!(!info(&reloaded, "dg1947s:fn").granted_llm, "never granted after a reload");
}
