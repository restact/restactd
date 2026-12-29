//! A discovery document without `service.objectBinding` describes the `implicit` mode, so the
//! checks written for that mode must run on it, not skip (core draft, discovery document).

use crate::stub::{self, dummy_fixture, run_conformance, serve, Reply, Req};
use serde_json::{json, Value};

const IMPLICIT_ONLY: [&str; 1] = ["OPT/OBJBIND-IMPLICIT-DELETE"];

/// Checks with a second form for a coupled server, where a rollback is the code write a grantee has.
const BOTH_MODES: [&str; 3] = ["AUTHZ/REDEPLOY-GRANTEE", "OPT/VERB-OWNED-04", "AUTHZ/REDEPLOY-MANAGE-403"];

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
    run_against(doc)
}

fn run_against(doc: Value) -> stub::Report {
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
fn implicit_and_coupled_binding_mode_gating() {
    for (label, mode, expect_skip) in [
        ("absent objectBinding runs implicit checks", None, false),
        ("explicit implicit runs implicit checks", Some("implicit"), false),
        ("strict mode skips implicit checks", Some("strict"), true),
    ] {
        let rep = run_with_mode(mode);
        for id in IMPLICIT_ONLY {
            if expect_skip {
                assert_eq!(rep.tag(id), "SKIP", "{label}: {id}: {}", rep.dump());
            } else {
                assert_ne!(rep.tag(id), "SKIP", "{label}: {id}: {}", rep.dump());
                assert_ne!(rep.tag(id), "MISSING", "{label}: {id}: {}", rep.dump());
            }
        }
    }
}

#[test]
fn auto_create_binding_mode_is_rejected_with_and_without_token() {
    // `auto-create` is not a binding mode: a server that still advertises it fails the mode advert check
    // rather than being run as a coupled host; the token check covers every value, so an `auto-create`
    // server that leaves out the token fails too.
    let rep = run_with_mode(Some("auto-create"));
    assert_eq!(rep.tag("OPT/OBJBIND-01"), "FAIL", "OPT/OBJBIND-01 must reject auto-create: {}", rep.dump());

    let rep_no_tok = run_with_mode_token(Some("auto-create"), false);
    assert_eq!(
        rep_no_tok.tag("OPT/OBJBIND-TOKEN"),
        "FAIL",
        "OPT/OBJBIND-TOKEN must reject auto-create without token: {}",
        rep_no_tok.dump()
    );
}

/// A server that advertises every token the three checks use, apart from those in `without`.
fn run_with_features(mode: Option<&str>, without: &[&str]) -> stub::Report {
    let features: Vec<&str> =
        ["code-management", "object-binding", "object-policy", "verb-history", "verb-owned-by-caller"]
            .into_iter()
            .filter(|f| !without.contains(f) && (*f != "object-binding" || mode == Some("strict")))
            .collect();
    let mut doc = json!({
        "service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}, "features": features},
        "verbs": []
    });
    if let Some(m) = mode {
        doc["service"]["objectBinding"] = json!(m);
    }
    run_against(doc)
}

#[test]
fn grantee_checks_run_in_both_binding_modes() {
    for mode in [None, Some("implicit"), Some("strict")] {
        let rep = run_with_features(mode, &[]);
        for id in BOTH_MODES {
            assert!(!["SKIP", "MISSING"].contains(&rep.tag(id)), "{mode:?}: {id}: {}", rep.dump());
        }
    }
}

#[test]
fn strict_without_verb_history_skips_only_the_rollback_checks() {
    let rep = run_with_features(Some("strict"), &["verb-history"]);
    for id in ["AUTHZ/REDEPLOY-GRANTEE", "OPT/VERB-OWNED-04"] {
        assert_eq!(rep.tag(id), "SKIP", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains("verb-history"), "{id}: the skip must name the token: {}", rep.dump());
    }
    let id = "AUTHZ/REDEPLOY-MANAGE-403";
    assert!(!["SKIP", "MISSING"].contains(&rep.tag(id)), "{id}: {}", rep.dump());
}

#[test]
fn implicit_without_verb_history_runs_all_three() {
    let rep = run_with_features(Some("implicit"), &["verb-history"]);
    for id in BOTH_MODES {
        assert!(!["SKIP", "MISSING"].contains(&rep.tag(id)), "{id}: {}", rep.dump());
    }
}
