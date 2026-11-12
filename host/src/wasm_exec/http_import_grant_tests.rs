//! Deploy grants a component the `request` and `response` imports exactly while the host
//! advertises `verb-http-handler`, and refuses them by name otherwise (ADR-0161 D2, D6).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use crate::http_verb::{HttpDecl, TOKEN_HANDLERS};
use crate::policy::Policy;
use crate::store::MemStore;
use crate::wasm_exec::{DeployError, DeployOptions, Limits, VerbKind, WasmtimeExecutor};

const PROBE_REL: &str = "../examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm";

fn probe_bytes() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE_REL);
    std::fs::read(&p).unwrap_or_else(|e| panic!("examples/http-probe is not built ({}: {e}): run `scripts/build-examples.sh`", p.display()))
}

fn opts(http: Option<HttpDecl>) -> DeployOptions {
    DeployOptions {
        http,
        kind: VerbKind::Action,
        limits: Limits::default(),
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

fn exec(advertised: &[&str]) -> WasmtimeExecutor {
    let e = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    e.set_advertised_features(Arc::new(advertised.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>()));
    e
}

#[test]
fn the_http_imports_are_refused_by_name_while_the_token_is_not_advertised() {
    let bytes = probe_bytes();
    for advertised in [&[][..], &["composition"][..]] {
        let e = exec(advertised);
        match e.prepare_deploy("o:v", &bytes, true, &opts(None)) {
            Err(DeployError::DisallowedImport(i)) => {
                assert!(i.starts_with("rest-act:plugin/request") || i.starts_with("rest-act:plugin/response"), "{i}")
            }
            Err(other) => panic!("wanted disallowed-import, got {other:?}"),
            Ok(_) => panic!("the HTTP imports were granted without the token"),
        }
    }
}

#[test]
fn the_http_imports_are_granted_while_the_token_is_advertised() {
    let e = exec(&[TOKEN_HANDLERS, "composition"]);
    let r = e.prepare_deploy("o:v", &probe_bytes(), true, &opts(Some(HttpDecl::default())));
    assert!(r.is_ok(), "the probe deploys with the token advertised: {:?}", r.err());
}

#[test]
fn a_component_importing_the_http_interfaces_needs_the_declaration() {
    let e = exec(&[TOKEN_HANDLERS, "composition"]);
    match e.prepare_deploy("o:v", &probe_bytes(), true, &opts(None)) {
        Err(DeployError::InvalidInput(d)) => assert!(d.contains("http"), "{d}"),
        Err(other) => panic!("wanted invalid-input, got {other:?}"),
        Ok(_) => panic!("an undeclared HTTP verb deployed"),
    }
}
