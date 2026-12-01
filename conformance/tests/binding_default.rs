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
    run_with_mode_token(mode, mode.is_some_and(|m| m != "implicit"))
}

/// [`run_with_mode`] with the `object-binding` token set apart from the mode.
fn run_with_mode_token(mode: Option<&str>, token: bool) -> stub::Report {
    let mut doc: Value = json!({
        "service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}, "features": ["code-management"]},
        "verbs": []
    });
    if let Some(m) = mode {
        doc["service"]["objectBinding"] = json!(m);
    }
    if token {
        doc["service"]["features"] = json!(["code-management", "object-binding"]);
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
    let rep = run_with_mode(Some("strict"));
    for id in IMPLICIT_ONLY {
        assert_eq!(rep.tag(id), "SKIP", "{id} under strict: {}", rep.dump());
    }
}

/// `auto-create` is not a binding mode: a server that still advertises it fails the mode advert
/// check rather than being run as a coupled host.
#[test]
fn an_advertised_auto_create_mode_is_not_a_valid_binding_mode() {
    let rep = run_with_mode(Some("auto-create"));
    assert_eq!(rep.tag("OPT/OBJBIND-01"), "FAIL", "OPT/OBJBIND-01 must reject auto-create: {}", rep.dump());
}

/// The token check covers every value, so an `auto-create` server that leaves out the token fails
/// too, and is not run as an `implicit` one.
#[test]
fn an_auto_create_mode_without_the_token_fails_the_token_check() {
    let rep = run_with_mode_token(Some("auto-create"), false);
    assert_eq!(rep.tag("OPT/OBJBIND-TOKEN"), "FAIL", "OPT/OBJBIND-TOKEN must reject auto-create: {}", rep.dump());
}
