//! The checks a base URL with a path prefix turns on (`CORE/BASE-01`..`04`), run through the real
//! `restact-conformance` binary against a stub server mounted under `/restact`.
//!
//! * `CORE/BASE-01`: the discovery document answers at `<base>/.well-known/restact`.
//! * `CORE/BASE-02`: every `Location`, `service.openapi`, `$links` and `$verbs` value the runner
//!   sees resolves (RFC 3986, against the URL of the request that returned it) to a URL under the base.
//! * `CORE/BASE-03`: no discovery `route` carries the prefix.
//! * `CORE/BASE-04`: verb output carries a strict Content-Security-Policy (a MUST under a prefix).
//!
//! At the empty prefix none of the four is recorded, so the report is the one a root server gets.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/stub.rs"]
mod stub;

use serde_json::json;
use std::sync::{Arc, Mutex};
use stub::{dummy_fixture, run_conformance, serve, Reply, Req};

const BASE_IDS: [&str; 4] = ["CORE/BASE-01", "CORE/BASE-02", "CORE/BASE-03", "CORE/BASE-04"];
const STRICT_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

/// What a stub gets wrong; `Fault::None` is a server that follows every rule.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    None,
    /// `<base>/.well-known/restact` answers 200 with something that is not a discovery document.
    NotDiscovery,
    /// The `Location` of an async 202 is `/operations/1`: it leaves the base.
    LocationOutsideBase,
    /// `../../operations/1` from `<base>/v1/conf:run` climbs out of the base once resolved.
    LocationClimbsOut,
    OpenapiOutsideBase,
    LinksOutsideBase,
    VerbsOutsideBase,
    /// A discovery `route` that names the prefix.
    RouteCarriesPrefix,
    NoCsp,
    /// A policy that allows script.
    WeakCsp,
    /// `operations/1`, resolved against `<base>/v1/conf:run`, is under the base: not a fault.
    RelativeLocation,
}

fn stub_for(prefix: &'static str, fault: Fault, log: Arc<Mutex<Vec<String>>>) -> stub::Stub {
    serve(move |req: &Req| {
        log.lock().unwrap().push(format!("{} {}", req.method, req.target));
        let Some(path) = req.path().strip_prefix(prefix) else {
            return Reply::json(404, json!({"title": "not found"}));
        };
        let at = |p: &str| format!("{prefix}{p}");
        match (req.method.as_str(), path) {
            ("GET", "/.well-known/restact") if fault == Fault::NotDiscovery => Reply::json(200, json!({"hello": "the application"})),
            ("GET", "/.well-known/restact") => {
                let route = if fault == Fault::RouteCarriesPrefix { format!("{}/widgets/w1:greet", prefix.trim_start_matches('/')) } else { "widgets/w1:greet".to_string() };
                let openapi = if fault == Fault::OpenapiOutsideBase { "/openapi.json".to_string() } else { at("/openapi.json") };
                Reply::json(
                    200,
                    json!({
                        "service": {
                            "version": "0.1",
                            "consistency": "conditional",
                            "defaultCapabilities": {},
                            "features": ["async-operations", "openapi-document", "data-plane"],
                            "openapi": openapi
                        },
                        "verbs": [{"route": route, "verb": {"name": "greet", "kind": "function"}}]
                    }),
                )
            }
            ("GET", "/openapi.json") => Reply::json(200, json!({"openapi": "3.1.0", "info": {"x-restact": {}}, "paths": {"/v1/widgets/w1:greet": {}}})),
            ("POST", "/v1/conf:run") => {
                let loc = match fault {
                    Fault::LocationOutsideBase => "/operations/1".to_string(),
                    Fault::LocationClimbsOut => "../../operations/1".to_string(),
                    Fault::RelativeLocation => "operations/1".to_string(),
                    _ => at("/operations/1"),
                };
                Reply::located(202, &loc, json!({"name": "operations/1", "done": false}))
            }
            ("GET" | "DELETE", "/operations/1" | "/v1/operations/1") => Reply::json(200, json!({"name": "operations/1", "done": true, "output": "polled"})),
            ("GET", "/v1/conf:wc") => {
                let r = Reply::json(200, json!(3)).with_header("x-content-type-options", "nosniff");
                match fault {
                    Fault::NoCsp => r,
                    Fault::WeakCsp => r.with_header("content-security-policy", "default-src *"),
                    _ => r.with_header("content-security-policy", STRICT_CSP),
                }
            }
            // An object read: `$links` and `$verbs` are URI references.
            ("GET", p) if p.starts_with("/v1/") && !p.contains(':') => {
                let links = if fault == Fault::LinksOutsideBase { "/v1/widgets/w1".to_string() } else { at("/v1/widgets/w1") };
                let verbs = if fault == Fault::VerbsOutsideBase { "/v1/widgets/w1:greet/meta".to_string() } else { at("/v1/widgets/w1:greet/meta") };
                Reply::json(200, json!({"$name": "widgets/w1", "$links": {"self": links}, "$verbs": {"greet": verbs}}))
            }
            ("PUT", p) if p.starts_with("/v1/") && !p.contains(':') => Reply::empty(204),
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

fn run(prefix: &'static str, fault: Fault) -> (stub::Report, Vec<String>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let srv = stub_for(prefix, fault, log.clone());
    let dir = tempfile::tempdir().unwrap();
    let fixtures = [
        ("RESTACT_FIX_DEMO", dummy_fixture(dir.path(), "demo.wasm")),
        ("RESTACT_FIX_WC", dummy_fixture(dir.path(), "wc.wasm")),
        ("RESTACT_FIX_NET", dummy_fixture(dir.path(), "net.wasm")),
        ("RESTACT_CONFORMANCE_NO_SETUP", "1".to_string()),
    ];
    let env: Vec<(&str, &str)> = fixtures.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // A trailing slash on the base is how a root URL is often written; a prefixed one gets it too.
    let rep = run_conformance(&format!("{}{prefix}/", srv.base), &env);
    let seen = log.lock().unwrap().clone();
    (rep, seen)
}

/// The stub saw requests under the prefix, so a pass is not a vacuous one.
fn assert_reached(rep: &stub::Report, seen: &[String]) {
    assert!(seen.iter().any(|t| t == "GET /restact/.well-known/restact"), "the runner never asked the base for discovery: {seen:?}\n{}", rep.dump());
    assert!(seen.iter().any(|t| t == "GET /restact/v1/conf:wc"), "no verb call reached the stub, so the CSP check cannot have run: {seen:?}");
}

fn assert_only_fails(rep: &stub::Report, failing: &str, seen: &[String]) {
    assert_reached(rep, seen);
    for id in BASE_IDS {
        let want = if id == failing { "FAIL" } else { "PASS" };
        assert_eq!(rep.tag(id), want, "{id} against a stub that breaks only {failing}: {}", rep.dump());
    }
}

#[test]
fn a_server_that_follows_every_rule_passes_all_four_checks() {
    let (rep, seen) = run("/restact", Fault::None);
    assert_reached(&rep, &seen);
    // The stub itself is sound: the runner's own prefixed checks pass on it, so a FAIL in a faulted
    // run below comes from the rule that run breaks and not from the plumbing.
    for id in ["CORE/DISC-01", "OPT/ASYNC-02", "OPT/ASYNC-03", "OPT/OPENAPI-01"] {
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
    }
    for id in BASE_IDS {
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
    }
}

#[test]
fn discovery_that_is_not_a_discovery_document_at_the_base_fails_base_01() {
    let (rep, seen) = run("/restact", Fault::NotDiscovery);
    assert!(seen.iter().any(|t| t == "GET /restact/.well-known/restact"), "{seen:?}");
    assert_eq!(rep.tag("CORE/BASE-01"), "FAIL", "{}", rep.dump());
}

#[test]
fn a_location_that_leaves_the_base_fails_base_02_naming_it() {
    let (rep, seen) = run("/restact", Fault::LocationOutsideBase);
    assert_only_fails(&rep, "CORE/BASE-02", &seen);
    assert!(rep.detail("CORE/BASE-02").contains("/operations/1"), "the failure names the reference: {}", rep.dump());
}

#[test]
fn a_location_that_climbs_out_of_the_base_when_resolved_fails_base_02() {
    let (rep, seen) = run("/restact", Fault::LocationClimbsOut);
    assert_reached(&rep, &seen);
    assert_eq!(rep.tag("CORE/BASE-02"), "FAIL", "{}", rep.dump());
}

#[test]
fn a_relative_location_that_resolves_under_the_base_passes_base_02() {
    let (rep, seen) = run("/restact", Fault::RelativeLocation);
    assert_reached(&rep, &seen);
    assert_eq!(rep.tag("CORE/BASE-02"), "PASS", "the check resolves the reference, it does not match its text: {}", rep.dump());
}

#[test]
fn a_service_openapi_outside_the_base_fails_base_02() {
    let (rep, seen) = run("/restact", Fault::OpenapiOutsideBase);
    assert_only_fails(&rep, "CORE/BASE-02", &seen);
    assert!(rep.detail("CORE/BASE-02").contains("openapi"), "{}", rep.dump());
}

#[test]
fn a_links_value_outside_the_base_fails_base_02() {
    let (rep, seen) = run("/restact", Fault::LinksOutsideBase);
    assert_only_fails(&rep, "CORE/BASE-02", &seen);
    assert!(rep.detail("CORE/BASE-02").contains("$links"), "{}", rep.dump());
}

#[test]
fn a_verbs_value_outside_the_base_fails_base_02() {
    let (rep, seen) = run("/restact", Fault::VerbsOutsideBase);
    assert_only_fails(&rep, "CORE/BASE-02", &seen);
    assert!(rep.detail("CORE/BASE-02").contains("$verbs"), "{}", rep.dump());
}

#[test]
fn a_discovery_route_that_carries_the_prefix_fails_base_03() {
    let (rep, seen) = run("/restact", Fault::RouteCarriesPrefix);
    assert_only_fails(&rep, "CORE/BASE-03", &seen);
}

#[test]
fn verb_output_without_a_content_security_policy_fails_base_04() {
    let (rep, seen) = run("/restact", Fault::NoCsp);
    assert_only_fails(&rep, "CORE/BASE-04", &seen);
}

#[test]
fn a_policy_that_allows_script_is_not_strict_and_fails_base_04() {
    let (rep, seen) = run("/restact", Fault::WeakCsp);
    assert_only_fails(&rep, "CORE/BASE-04", &seen);
}

/// At the empty prefix the four checks are not recorded, whatever the server does, and every other
/// verdict is the one the same server gets mounted under a prefix.
#[test]
fn at_the_empty_prefix_none_of_the_four_checks_runs_and_the_rest_of_the_report_is_unchanged() {
    for fault in [Fault::None, Fault::NoCsp, Fault::LocationOutsideBase, Fault::RouteCarriesPrefix] {
        let (root, root_seen) = run("", fault);
        assert!(root_seen.iter().any(|t| t == "GET /.well-known/restact"), "{root_seen:?}");
        for id in BASE_IDS {
            assert_eq!(root.tag(id), "MISSING", "{id} must not run at the root ({fault:?}): {}", root.dump());
        }
    }
    let (root, _) = run("", Fault::None);
    let (prefixed, _) = run("/restact", Fault::None);
    let strip = |r: &stub::Report| {
        let mut v: Vec<(String, String)> = r.verdicts.iter().filter(|(id, _)| !BASE_IDS.contains(&id.as_str())).map(|(id, (t, _))| (id.clone(), t.clone())).collect();
        v.sort();
        v
    };
    assert_eq!(strip(&root), strip(&prefixed), "the prefix changes only the four checks\nroot:\n{}\nprefixed:\n{}", root.dump(), prefixed.dump());
    assert_eq!(prefixed.verdicts.len(), root.verdicts.len() + 4, "root has {} verdicts", root.verdicts.len());
}
