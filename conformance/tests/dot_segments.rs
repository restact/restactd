//! Dot segments in the request path (core draft, request-path grammar). A server that sees the
//! request-target as the client sent it refuses a `.` or `..` segment, literal or percent-encoded,
//! with `400 invalid-input`. A server whose platform normalizes first serves the normalized path
//! and still refuses a dot name that remains (`..:noise`). `RESTACT_CONFORMANCE_NORMALIZED_PATHS=1`
//! switches the runner to the second rule.
//!
//! Each stub below breaks the rule in one way, so a check fails for the rule and not for plumbing.
//! Every stub records the targets it saw: a test that never reached the wire as dotted would
//! otherwise pass for a server that normalizes in the client.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/stub.rs"]
mod stub;

use serde_json::json;
use std::sync::{Arc, Mutex};
use stub::{dummy_fixture, percent_decode, run_conformance_args, serve, Reply, Req};

const CLEAN: &str = "/v1/dotseg/ok:probe";
const FLAG: &str = "RESTACT_CONFORMANCE_NORMALIZED_PATHS";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Server {
    /// Sees the raw target: refuses every dot segment and every remaining dot name.
    Strict,
    /// Platform-normalized: removes dot segments (encoded ones too), serves the result, and still
    /// refuses a dot name that remains.
    Normalizing,
    /// Normalizes like `Normalizing` but serves a remaining dot name.
    NormalizesAndServesRemainder,
    /// Refuses only dot segments written literally.
    LiteralOnly,
    /// Refuses nothing and serves the path as sent.
    Lax,
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        status,
        content_type: "application/problem+json",
        body: json!({"title": code, "restact_code": code}).to_string(),
        location: None,
    }
}

/// The segment's name: what precedes the verb colon.
fn name_is_dot(seg: &str, decode: bool) -> bool {
    let s = if decode { percent_decode(seg) } else { seg.to_string() };
    matches!(s.split(':').next(), Some(".") | Some(".."))
}

fn removed(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/').skip(1) {
        match percent_decode(seg).as_str() {
            "." => {}
            ".." => {
                out.pop();
            }
            _ => out.push(seg),
        }
    }
    format!("/{}", out.join("/"))
}

fn answer(path: &str) -> Reply {
    if path == CLEAN {
        Reply::json(200, json!({"ok": true}))
    } else {
        problem(404, "not-found")
    }
}

fn server(kind: Server) -> (stub::Stub, Arc<Mutex<Vec<String>>>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    let srv = serve(move |req: &Req| {
        if req.path() == "/.well-known/restact" {
            return Reply::json(
                200,
                json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}, "features": []}, "verbs": []}),
            );
        }
        log.lock().unwrap().push(req.path().to_string());
        let segs: Vec<&str> = req.path().split('/').skip(1).collect();
        match kind {
            Server::Strict => {
                if segs.iter().any(|s| name_is_dot(s, true)) {
                    return problem(400, "invalid-input");
                }
                answer(req.path())
            }
            Server::LiteralOnly => {
                if segs.iter().any(|s| name_is_dot(s, false)) {
                    return problem(400, "invalid-input");
                }
                answer(req.path())
            }
            Server::Lax => answer(req.path()),
            Server::Normalizing | Server::NormalizesAndServesRemainder => {
                let path = removed(req.path());
                let rest: Vec<&str> = path.split('/').skip(1).collect();
                if kind == Server::Normalizing && rest.iter().any(|s| name_is_dot(s, true)) {
                    return problem(400, "invalid-input");
                }
                answer(&path)
            }
        }
    });
    (srv, seen)
}

fn run(kind: Server, normalized: bool, args: &[&str]) -> (stub::Report, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let (srv, seen) = server(kind);
    let mut env = vec![
        ("RESTACT_FIX_DEMO", dummy_fixture(dir.path(), "demo.wasm")),
        ("RESTACT_FIX_WC", dummy_fixture(dir.path(), "wc.wasm")),
        ("RESTACT_FIX_NET", dummy_fixture(dir.path(), "net.wasm")),
        ("RESTACT_CONFORMANCE_NO_SETUP", "1".to_string()),
    ];
    if normalized {
        env.push((FLAG, "1".to_string()));
    }
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let rep = run_conformance_args(&srv.base, &env, args);
    let seen = seen.lock().unwrap().clone();
    (rep, seen)
}

fn tags(rep: &stub::Report) -> [String; 3] {
    ["CORE/ADDR-03", "CORE/ADDR-04", "CORE/ADDR-05"].map(|id| rep.tag(id).to_string())
}

fn assert_tags(kind: Server, normalized: bool, want: [&str; 3]) {
    let (rep, _) = run(kind, normalized, &[]);
    assert_eq!(tags(&rep), want.map(String::from), "{kind:?} normalized={normalized}: {}", rep.dump());
}

#[test]
fn a_strict_server_passes_all_three() {
    assert_tags(Server::Strict, false, ["PASS", "PASS", "PASS"]);
}

#[test]
fn the_checks_put_dot_segments_on_the_wire_unnormalized() {
    let (_, seen) = run(Server::Strict, false, &[]);
    for want in ["/v1/dotseg/x/../ok:probe", "/v1/dotseg/./ok:probe", "/v1/dotseg/x/%2E%2E/ok:probe", "/v1/dotseg/x/%2e%2E/ok:probe", "/v1/dotseg/%2E/ok:probe"] {
        assert!(seen.iter().any(|t| t == want), "the runner never sent {want}; saw {seen:?}");
    }
}

#[test]
fn a_server_that_serves_dot_segments_fails_each_check() {
    assert_tags(Server::Lax, false, ["FAIL", "FAIL", "FAIL"]);
}

#[test]
fn a_server_that_normalizes_fails_the_default_rule() {
    // Default mode is the raw-target rule: serving the normalized path is not refusing.
    let (rep, _) = run(Server::Normalizing, false, &[]);
    assert_eq!(rep.tag("CORE/ADDR-03"), "FAIL", "{}", rep.dump());
    assert_eq!(rep.tag("CORE/ADDR-04"), "FAIL", "{}", rep.dump());
}

#[test]
fn a_server_that_refuses_only_literal_segments_fails_the_encoded_check() {
    assert_tags(Server::LiteralOnly, false, ["PASS", "FAIL", "PASS"]);
}

#[test]
fn a_refusal_must_be_invalid_input_not_any_400() {
    // A bare 400 without the problem code is not the draft's refusal.
    let srv = serve(|req: &Req| {
        if req.path() == "/.well-known/restact" {
            return Reply::json(
                200,
                json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}, "features": []}, "verbs": []}),
            );
        }
        if req.path().contains("..") || req.path().contains("/./") || req.path().to_ascii_lowercase().contains("%2e") {
            return Reply::json(400, json!({"title": "bad request"}));
        }
        answer(req.path())
    });
    let dir = tempfile::tempdir().unwrap();
    let env = [("RESTACT_FIX_DEMO", dummy_fixture(dir.path(), "demo.wasm")), ("RESTACT_FIX_WC", dummy_fixture(dir.path(), "wc.wasm")), ("RESTACT_FIX_NET", dummy_fixture(dir.path(), "net.wasm"))];
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).chain([("RESTACT_CONFORMANCE_NO_SETUP", "1")]).collect();
    let rep = run_conformance_args(&srv.base, &env, &[]);
    assert_eq!(tags(&rep), ["FAIL", "FAIL", "FAIL"].map(String::from), "{}", rep.dump());
}

#[test]
fn the_flag_switches_to_the_normalized_rule() {
    assert_tags(Server::Normalizing, true, ["PASS", "PASS", "PASS"]);
}

#[test]
fn a_normalized_server_that_serves_a_remaining_dot_name_fails() {
    // `..:noise` survives URL parsing; serving it is the one thing the exemption never allows.
    assert_tags(Server::NormalizesAndServesRemainder, true, ["PASS", "PASS", "FAIL"]);
}

#[test]
fn the_flag_does_not_excuse_a_remaining_dot_name_on_a_raw_server() {
    let (rep, _) = run(Server::Lax, true, &[]);
    assert_eq!(rep.tag("CORE/ADDR-05"), "FAIL", "{}", rep.dump());
}

#[test]
fn a_remaining_dot_name_is_refused_in_both_modes() {
    for normalized in [false, true] {
        let (rep, seen) = run(Server::Strict, normalized, &[]);
        assert_eq!(rep.tag("CORE/ADDR-05"), "PASS", "normalized={normalized}: {}", rep.dump());
        assert!(seen.iter().any(|t| t == "/v1/dotseg/..:noise"), "the runner never sent ..:noise; saw {seen:?}");
    }
}

#[test]
fn the_checks_are_core_profile_checks() {
    let (rep, _) = run(Server::Strict, false, &["--profile", "core"]);
    assert_eq!(tags(&rep), ["PASS", "PASS", "PASS"].map(String::from), "{}", rep.dump());
}
