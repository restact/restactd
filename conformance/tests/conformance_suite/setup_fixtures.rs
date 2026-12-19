//! Fixture setup deploys `conf:slow` with a compute limit (`fuel`). The core makes that limit
//! optional: a server that enforces none refuses a deploy declaring one with 501
//! `unsupported-feature` (the "Unrecognized parameters" paragraph of the deployment section), so
//! setup must redeploy without it, and any other refusal stays fatal.

use crate::stub::{self, dummy_fixture, run_conformance, serve, Reply, Req};
use serde_json::json;
use std::sync::{Arc, Mutex};

/// One recorded `POST /act/modules`: the route id and the declarations it carried.
#[derive(Clone, Debug)]
struct Deploy {
    verb: String,
    fuel: Option<String>,
    wall_ms: Option<String>,
}

/// A host answering every deploy 201 except the ones `refuse` picks, which get its status.
fn setup_server(
    refuse: impl Fn(&Deploy) -> Option<u16> + Send + Sync + 'static,
) -> (stub::Stub, Arc<Mutex<Vec<Deploy>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let doc = json!({
        "service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}, "features": []},
        "verbs": []
    });
    let srv = serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/act/modules") => {
            let d = Deploy {
                verb: req.query("verb").unwrap_or_default(),
                fuel: req.query("fuel"),
                wall_ms: req.query("wall_ms"),
            };
            seen.lock().unwrap().push(d.clone());
            match refuse(&d) {
                Some(501) => Reply {
                    status: 501,
                    content_type: "application/problem+json",
                    body: json!({"title": "unsupported", "restact_code": "unsupported-feature", "detail": "fuel"})
                        .to_string(),
                    location: None,
                    headers: Vec::new(),
                },
                Some(s) => Reply::json(s, json!({"title": "refused"})),
                None => Reply::json(201, json!({})),
            }
        }
        _ => Reply::json(404, json!({"title": "not found"})),
    });
    (srv, log)
}

fn run(base: &str) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let demo = dummy_fixture(dir.path(), "demo.wasm");
    let wc = dummy_fixture(dir.path(), "wc.wasm");
    run_conformance(base, &[("RESTACT_FIX_DEMO", demo.as_str()), ("RESTACT_FIX_WC", wc.as_str())])
}

fn slow_deploys(log: &Arc<Mutex<Vec<Deploy>>>) -> Vec<Deploy> {
    log.lock().unwrap().iter().filter(|d| d.verb == "conf:slow").cloned().collect()
}

fn refuses_fuel(status: u16) -> impl Fn(&Deploy) -> Option<u16> + Send + Sync + 'static {
    move |d| d.fuel.is_some().then_some(status)
}

#[test]
fn fuel_deploy_501_redeploys_without_fuel_and_accepted_fuel_is_sent_once() {
    // 501 to fuel deploy retries once without fuel, keeping wall_ms and continuing setup.
    let (srv, log) = setup_server(refuses_fuel(501));
    let rep = run(&srv.base);
    let slow = slow_deploys(&log);
    assert!(slow.first().is_some_and(|d| d.fuel.is_some()), "the first conf:slow deploy must declare fuel: {slow:?}");
    assert_ne!(rep.code, Some(2), "a 501 to fuel must not end setup: {}", rep.dump());
    assert!(!rep.stderr.contains("fatal"), "{}", rep.dump());
    assert_eq!(slow.len(), 2, "exactly one retry expected: {slow:?}");
    assert!(slow[1].fuel.is_none(), "the retry must carry no fuel: {slow:?}");
    assert_eq!(slow[1].wall_ms.as_deref(), Some("300"), "the wall_ms deadline must survive the retry: {slow:?}");
    let verbs: Vec<String> = log.lock().unwrap().iter().map(|d| d.verb.clone()).collect();
    assert!(verbs.iter().any(|v| v == "conf:c8"), "setup must carry on past conf:slow: {verbs:?}");

    // Server accepting fuel is asked once.
    let (srv, log) = setup_server(|_| None);
    let rep = run(&srv.base);
    let slow = slow_deploys(&log);
    assert_eq!(slow.len(), 1, "{slow:?}");
    assert!(slow[0].fuel.is_some(), "{slow:?}");
    assert_ne!(rep.code, Some(2), "{}", rep.dump());
}

#[test]
fn non_501_fuel_refusal_failed_retry_and_other_fixture_501_stay_fatal() {
    for status in [400u16, 403, 422, 500] {
        let (srv, log) = setup_server(refuses_fuel(status));
        let rep = run(&srv.base);
        assert!(slow_deploys(&log).iter().any(|d| d.fuel.is_some()), "the fuel deploy must have been sent ({status})");
        assert_eq!(rep.code, Some(2), "{status} to fuel must stay fatal: {}", rep.dump());
        assert!(rep.stderr.contains("conf:slow"), "{status}: {}", rep.dump());
        assert_eq!(slow_deploys(&log).len(), 1, "no retry on {status}");
    }

    // Refused retry without fuel is fatal.
    let (srv, log) =
        setup_server(|d| if d.verb == "conf:slow" { Some(if d.fuel.is_some() { 501 } else { 400 }) } else { None });
    let rep = run(&srv.base);
    assert!(slow_deploys(&log).iter().any(|d| d.fuel.is_some()), "the fuel deploy must have been sent");
    assert_eq!(slow_deploys(&log).len(), 2, "the retry without fuel must have run: {:?}", slow_deploys(&log));
    assert_eq!(rep.code, Some(2), "{}", rep.dump());

    // 501 to any other fixture deploy stays fatal without retry.
    let (srv, log) = setup_server(|d| (d.verb == "conf:fan").then_some(501));
    let rep = run(&srv.base);
    assert!(log.lock().unwrap().iter().any(|d| d.verb == "conf:fan"), "conf:fan must have been deployed");
    assert_eq!(
        log.lock().unwrap().iter().filter(|d| d.verb == "conf:fan").count(),
        1,
        "no retry on another deploy's 501"
    );
    assert_eq!(rep.code, Some(2), "{}", rep.dump());
}
