//! A discovery document without `service.objectBinding` describes the `implicit` mode, so the
//! checks written for that mode must run on it, not skip (core draft, discovery document).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/stub.rs"]
mod stub;

use serde_json::{json, Value};
use stub::{dummy_fixture, run_conformance, serve, Reply, Req};

const IMPLICIT_ONLY: [&str; 3] = ["AUTHZ/REDEPLOY-GRANTEE", "AUTHZ/REDEPLOY-MANAGE-403", "OPT/OBJBIND-IMPLICIT-DELETE"];

/// `mode` None leaves the member out. The stub answers little else; the checks may fail, but a
/// check that RUNS never reports SKIP.
fn run_with_mode(mode: Option<&str>) -> stub::Report {
    let mut doc: Value = json!({
        "service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}, "features": ["code-management"]},
        "verbs": []
    });
    if let Some(m) = mode {
        doc["service"]["objectBinding"] = json!(m);
        if m != "implicit" {
            doc["service"]["features"] = json!(["code-management", "object-binding"]);
        }
    }
    let srv = serve(move |req: &Req| match req.path() {
        "/.well-known/restact" => Reply::json(200, doc.clone()),
        _ => Reply::json(404, json!({"title": "not found"})),
    });
    let dir = tempfile::tempdir().unwrap();
    let demo = dummy_fixture(dir.path(), "demo.wasm");
    let wc = dummy_fixture(dir.path(), "wc.wasm");
    run_conformance(
        &srv.base,
        &[
            ("RESTACT_FIX_DEMO", demo.as_str()),
            ("RESTACT_FIX_WC", wc.as_str()),
            ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
            ("RESTACT_TOKEN_ALICE", "a"),
            ("RESTACT_TOKEN_BOB", "b"),
        ],
    )
}

#[test]
fn an_absent_object_binding_runs_the_implicit_mode_checks() {
    let rep = run_with_mode(None);
    for id in IMPLICIT_ONLY {
        assert_ne!(rep.tag(id), "SKIP", "{id} must run when objectBinding is absent: {}", rep.dump());
        assert_ne!(rep.tag(id), "MISSING", "{id} must be reported: {}", rep.dump());
    }
}

#[test]
fn an_explicit_implicit_runs_the_implicit_mode_checks() {
    let rep = run_with_mode(Some("implicit"));
    for id in IMPLICIT_ONLY {
        assert_ne!(rep.tag(id), "SKIP", "{id}: {}", rep.dump());
        assert_ne!(rep.tag(id), "MISSING", "{id}: {}", rep.dump());
    }
}

#[test]
fn a_coupled_mode_still_skips_the_implicit_mode_checks() {
    for mode in ["strict", "auto-create"] {
        let rep = run_with_mode(Some(mode));
        for id in IMPLICIT_ONLY {
            assert_eq!(rep.tag(id), "SKIP", "{id} under {mode}: {}", rep.dump());
        }
    }
}
