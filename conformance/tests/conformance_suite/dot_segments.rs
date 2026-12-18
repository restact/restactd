//! Dot segments in the request path (core draft, request-path grammar). A server that sees the
//! request-target as the client sent it refuses a `.` or `..` segment, literal or percent-encoded,
//! with `400 invalid-input`. A server whose platform normalizes first serves the normalized path
//! and still refuses a dot name that remains (`..:noise`). `RESTACT_CONFORMANCE_NORMALIZED_PATHS=1`
//! switches the runner to the second rule.
//!
//! Each stub below breaks the rule in one way, so a check fails for the rule and not for plumbing.
//! Every stub records the targets it saw: a test that never reached the wire as dotted would
//! otherwise pass for a server that normalizes in the client.

use crate::stub::{self, dummy_fixture, percent_decode, run_conformance_args, serve, Reply, Req};
use serde_json::json;
use std::sync::{Arc, Mutex};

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
    /// Keeps whole `.`/`..` segments as ordinary names (no removal) and refuses only a dot name
    /// before a colon.
    KeepsNames,
    /// Removes literal dot segments only and refuses a remaining encoded dot with 400.
    PartialNormalizer,
    /// Normalizes, then checks the remainder undecoded, so `%2E%2E:noise` reaches a name.
    UndecodedRemainder,
    /// Normalizing, but no fixture verb is ever stored: the clean probe is 404.
    NothingDeployed,
    /// Normalizes, but a path that held a dot segment answers 2xx with a different body.
    WrongBody,
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        status,
        content_type: "application/problem+json",
        body: json!({"title": code, "restact_code": code}).to_string(),
        location: None,
        headers: Vec::new(),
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

/// Routes the runner deployed through `POST /act/modules?verb=...`, as a stored fixture would be.
type Deployed = Arc<Mutex<Vec<String>>>;

fn answer(path: &str, deployed: &Deployed) -> Reply {
    if deployed.lock().unwrap().iter().any(|r| format!("/act/{r}") == path) {
        Reply::json(200, json!({"ok": true}))
    } else {
        problem(404, "not-found")
    }
}

/// A literal dot segment removed, an encoded one kept.
fn removed_literal(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/').skip(1) {
        match seg {
            "." => {}
            ".." => {
                out.pop();
            }
            _ => out.push(seg),
        }
    }
    format!("/{}", out.join("/"))
}

fn server(kind: Server) -> (stub::Stub, Arc<Mutex<Vec<String>>>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    let deployed: Deployed = Arc::default();
    let srv = serve(move |req: &Req| {
        if req.path() == "/.well-known/restact" {
            return Reply::json(
                200,
                json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}, "features": []}, "verbs": []}),
            );
        }
        log.lock().unwrap().push(req.path().to_string());
        if req.method == "POST" && req.path() == "/act/modules" {
            if kind != Server::NothingDeployed {
                let route = req.query("verb").unwrap_or_default();
                deployed.lock().unwrap().push(route.split('&').next().unwrap_or("").to_string());
            }
            return Reply::empty(201);
        }
        let segs: Vec<&str> = req.path().split('/').skip(1).collect();
        match kind {
            Server::Strict => {
                if segs.iter().any(|s| name_is_dot(s, true)) {
                    return problem(400, "invalid-input");
                }
                answer(req.path(), &deployed)
            }
            Server::LiteralOnly => {
                if segs.iter().any(|s| name_is_dot(s, false)) {
                    return problem(400, "invalid-input");
                }
                answer(req.path(), &deployed)
            }
            Server::KeepsNames => {
                if segs.iter().any(|s| name_is_dot(s, true) && s.contains(':')) {
                    return problem(400, "invalid-input");
                }
                answer(req.path(), &deployed)
            }
            Server::WrongBody => {
                let path = removed(req.path());
                let reply = answer(&path, &deployed);
                if path != req.path() && reply.status == 200 {
                    return Reply::json(200, json!({"ok": false}));
                }
                reply
            }
            Server::PartialNormalizer => {
                let path = removed_literal(req.path());
                if path.split('/').skip(1).any(|s| name_is_dot(s, true)) {
                    return problem(400, "invalid-input");
                }
                answer(&path, &deployed)
            }
            Server::UndecodedRemainder => {
                let path = removed(req.path());
                if path.split('/').skip(1).any(|s| name_is_dot(s, false)) {
                    return problem(400, "invalid-input");
                }
                answer(&path, &deployed)
            }
            Server::Lax => answer(req.path(), &deployed),
            Server::Normalizing | Server::NormalizesAndServesRemainder | Server::NothingDeployed => {
                let path = removed(req.path());
                let rest: Vec<&str> = path.split('/').skip(1).collect();
                if kind != Server::NormalizesAndServesRemainder && rest.iter().any(|s| name_is_dot(s, true)) {
                    return problem(400, "invalid-input");
                }
                answer(&path, &deployed)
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
    ];
    // Flag mode probes a verb the runner deployed, so setup runs; default mode needs none.
    if normalized {
        env.push((FLAG, "1".to_string()));
    } else {
        env.push(("RESTACT_CONFORMANCE_NO_SETUP", "1".to_string()));
    }
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let rep = run_conformance_args(&srv.base, &env, args);
    let seen = seen.lock().unwrap().clone();
    (rep, seen)
}

fn tags(rep: &stub::Report) -> [String; 3] {
    ["CORE/ADDR-03", "CORE/ADDR-04", "CORE/ADDR-05"].map(|id| rep.tag(id).to_string())
}

#[test]
fn default_raw_target_mode_matrix_wire_targets_and_bare_400() {
    // Strict server passes all three and puts dot segments on the wire unnormalized.
    let (rep, seen) = run(Server::Strict, false, &[]);
    assert_eq!(tags(&rep), ["PASS", "PASS", "PASS"].map(String::from), "Strict: {}", rep.dump());
    for want in [
        "/act/dotseg/x/../ok:probe",
        "/act/dotseg/./ok:probe",
        "/act/dotseg/x/%2E%2E/ok:probe",
        "/act/dotseg/x/%2e%2E/ok:probe",
        "/act/dotseg/%2E/ok:probe",
        "/act/dotseg/%2E%2E:noise",
        "/act/dotseg/%2e:noise",
    ] {
        assert!(seen.iter().any(|t| t == want), "the runner never sent {want}; saw {seen:?}");
    }

    // Core profile runs all three; default mode needs no fixture.
    let (rep_core, _) = run(Server::Strict, false, &["--profile", "core"]);
    assert_eq!(tags(&rep_core), ["PASS", "PASS", "PASS"].map(String::from), "--profile core: {}", rep_core.dump());
    let srv_no_fix = server(Server::Strict).0;
    let rep_no_fix = run_conformance_args(&srv_no_fix.base, &[], &[]);
    assert_eq!(tags(&rep_no_fix), ["PASS", "PASS", "PASS"].map(String::from), "no fixture: {}", rep_no_fix.dump());

    // Faulty raw-target servers.
    let cases: &[(&str, Server, [&str; 3])] = &[
        ("Lax serves dot segments", Server::Lax, ["FAIL", "FAIL", "FAIL"]),
        ("LiteralOnly fails encoded checks", Server::LiteralOnly, ["PASS", "FAIL", "FAIL"]),
    ];
    for (label, kind, want) in cases {
        let (rep, _) = run(*kind, false, &[]);
        assert_eq!(tags(&rep), want.map(String::from), "{label}: {}", rep.dump());
    }
    // Default mode is the raw-target rule: serving the normalized path is not refusing.
    let (rep_norm, _) = run(Server::Normalizing, false, &[]);
    assert_eq!(rep_norm.tag("CORE/ADDR-03"), "FAIL", "Normalizing default: {}", rep_norm.dump());
    assert_eq!(rep_norm.tag("CORE/ADDR-04"), "FAIL", "Normalizing default: {}", rep_norm.dump());

    // A bare 400 without `invalid-input` fails all three.
    let bare_400 = serve(|req: &Req| {
        if req.path() == "/.well-known/restact" {
            return Reply::json(
                200,
                json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}, "features": []}, "verbs": []}),
            );
        }
        if req.path().contains("..") || req.path().contains("/./") || req.path().to_ascii_lowercase().contains("%2e") {
            // A bare 400 without the problem code is not the draft's refusal.
            return Reply::json(400, json!({"title": "bad request"}));
        }
        answer(req.path(), &Deployed::default())
    });
    let dir = tempfile::tempdir().unwrap();
    let env = [
        ("RESTACT_FIX_DEMO", dummy_fixture(dir.path(), "demo.wasm")),
        ("RESTACT_FIX_WC", dummy_fixture(dir.path(), "wc.wasm")),
        ("RESTACT_FIX_NET", dummy_fixture(dir.path(), "net.wasm")),
    ];
    let env: Vec<(&str, &str)> =
        env.iter().map(|(k, v)| (*k, v.as_str())).chain([("RESTACT_CONFORMANCE_NO_SETUP", "1")]).collect();
    let rep = run_conformance_args(&bare_400.base, &env, &[]);
    assert_eq!(tags(&rep), ["FAIL", "FAIL", "FAIL"].map(String::from), "bare 400: {}", rep.dump());
}

#[test]
fn normalized_flag_mode_server_matrix() {
    let exact_cases: &[(&str, Server, [&str; 3])] = &[
        ("Normalizing passes all three", Server::Normalizing, ["PASS", "PASS", "PASS"]),
        // `..:noise` survives URL parsing; serving it is the one thing the exemption never allows.
        ("NormalizesAndServesRemainder fails ADDR-05", Server::NormalizesAndServesRemainder, ["PASS", "PASS", "FAIL"]),
        ("PartialNormalizer passes all three", Server::PartialNormalizer, ["PASS", "PASS", "PASS"]),
    ];
    for (label, kind, want) in exact_cases {
        let (rep, _) = run(*kind, true, &[]);
        assert_eq!(tags(&rep), want.map(String::from), "{label}: {}", rep.dump());
    }

    #[allow(clippy::type_complexity, reason = "a table row; a named struct would only repeat the column list")]
    let partial_cases: &[(&str, Server, &[(&str, &str)])] = &[
        ("Lax still fails ADDR-05", Server::Lax, &[("CORE/ADDR-05", "FAIL")]),
        // The clean fixture answers 200 and the dotted path 404: the server never removed the segment.
        (
            "KeepsNames fails ADDR-03 and ADDR-04",
            Server::KeepsNames,
            &[("CORE/ADDR-03", "FAIL"), ("CORE/ADDR-04", "FAIL")],
        ),
        (
            "NothingDeployed skips ADDR-03 and ADDR-04",
            Server::NothingDeployed,
            &[("CORE/ADDR-03", "SKIP"), ("CORE/ADDR-04", "SKIP")],
        ),
        (
            "WrongBody fails ADDR-03 and ADDR-04",
            Server::WrongBody,
            &[("CORE/ADDR-03", "FAIL"), ("CORE/ADDR-04", "FAIL")],
        ),
        ("UndecodedRemainder fails ADDR-05", Server::UndecodedRemainder, &[("CORE/ADDR-05", "FAIL")]),
    ];
    for (label, kind, checks) in partial_cases {
        let (rep, _) = run(*kind, true, &[]);
        for (id, want) in *checks {
            assert_eq!(rep.tag(id), *want, "{label} ({id}): {}", rep.dump());
        }
    }
}

#[test]
fn remaining_dot_names_literal_and_encoded_are_sent_and_refused_in_both_modes() {
    for normalized in [false, true] {
        let (rep, seen) = run(Server::Strict, normalized, &[]);
        assert_eq!(rep.tag("CORE/ADDR-05"), "PASS", "normalized={normalized}: {}", rep.dump());
        for want in ["/act/dotseg/..:noise", "/act/dotseg/%2E%2E:noise", "/act/dotseg/%2e:noise"] {
            assert!(seen.iter().any(|t| t == want), "normalized={normalized}: runner never sent {want}; saw {seen:?}");
        }
    }
}
