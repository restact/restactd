//! `@`-prefixed path segments (core draft, "Grammar"): reserved storage, so a request naming one is
//! refused `400 invalid-input` or `404` (`CORE/ADDR-06`). Each stub breaks the rule in one way.

use crate::stub::{self, percent_decode, run_conformance, serve, Reply, Req};
use serde_json::json;
use std::sync::{Arc, Mutex};

const ID: &str = "CORE/ADDR-06";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Server {
    Refuses400,
    Refuses404,
    /// Misses `%40`.
    LiteralOnly,
    /// Looks at the first segment only.
    FirstOnly,
    /// Looks at the last segment only.
    LastOnly,
    /// Accepts a `PUT` to exactly this path.
    StoresOnly(&'static str),
    ServesVerb,
    StoresData,
    Bare400,
    RefusesEverything,
    RefusesDataWrites,
}

/// Method and path of each request.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": code, "restact_code": code}))
    }
}

fn server(kind: Server, data_plane: bool) -> (stub::Stub, Seen) {
    let seen = Seen::default();
    let log = seen.clone();
    let features: &[&str] = if data_plane { &["data-plane"] } else { &[] };
    let doc = json!({
        "service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
                    "features": features},
        "verbs": []
    });
    let srv = serve(move |req: &Req| {
        if req.path() == "/.well-known/restact" {
            return Reply::json(200, doc.clone());
        }
        log.lock().unwrap().push((req.method.clone(), req.path().to_string()));
        let Some(rest) = req.path().strip_prefix("/act/") else { return problem(404, "not-found") };
        if kind == Server::RefusesEverything {
            return problem(403, "forbidden");
        }
        let mut segments = rest.split('/');
        let reserved = match kind {
            Server::LiteralOnly => segments.any(|s| s.starts_with('@')),
            Server::FirstOnly => segments.next().is_some_and(|s| percent_decode(s).starts_with('@')),
            Server::LastOnly => segments.next_back().is_some_and(|s| percent_decode(s).starts_with('@')),
            _ => segments.any(|s| percent_decode(s).starts_with('@')),
        };
        let careless = match kind {
            Server::ServesVerb => req.method == "GET",
            Server::StoresData => matches!(req.method.as_str(), "PUT" | "DELETE"),
            Server::StoresOnly(path) => req.method != "GET" && req.path() == path,
            _ => false,
        };
        if reserved && !careless {
            return match kind {
                Server::Refuses404 => problem(404, "not-found"),
                Server::Bare400 => Reply::json(400, json!({"title": "bad request"})),
                _ => problem(400, "invalid-input"),
            };
        }
        match req.method.as_str() {
            "GET" if req.path().ends_with(":wc") => Reply::json(200, json!(3)),
            "PUT" if kind == Server::RefusesDataWrites => problem(403, "forbidden"),
            "PUT" => Reply::empty(201),
            "DELETE" => Reply::empty(204),
            _ => problem(404, "not-found"),
        }
    });
    (srv, seen)
}

fn run(kind: Server, data_plane: bool) -> (stub::Report, Vec<(String, String)>) {
    let (srv, seen) = server(kind, data_plane);
    let env = [("RESTACT_CONFORMANCE_NO_SETUP", "1"), ("RESTACT_CONFORMANCE_ONLY", ID)];
    let rep = run_conformance(&srv.base, &env);
    let seen = seen.lock().unwrap().clone();
    (rep, seen)
}

#[test]
fn reserved_segment_matrix() {
    let cases: &[(Server, bool, &str, &str)] = &[
        (Server::Refuses400, true, "PASS", ""),
        (Server::Refuses404, true, "PASS", ""),
        (Server::Refuses400, false, "PASS", ""),
        (Server::LiteralOnly, true, "FAIL", "GET /act/conf/%40x:wc"),
        (Server::FirstOnly, true, "FAIL", "GET /act/conf/@x:wc"),
        (Server::LastOnly, false, "FAIL", "GET /act/conf/@deep/x:wc"),
        (Server::ServesVerb, true, "FAIL", "GET /act/conf/@x:wc"),
        (Server::ServesVerb, false, "FAIL", "GET /act/conf/@x:wc"),
        (Server::StoresData, true, "FAIL", "PUT /act/"),
        (Server::StoresData, false, "PASS", ""),
        (Server::Bare400, true, "FAIL", "invalid-input"),
        (Server::RefusesEverything, true, "SKIP", "control"),
        (Server::RefusesEverything, false, "SKIP", "control"),
        (Server::RefusesDataWrites, true, "PASS", "control PUT"),
    ];
    for (kind, data_plane, want, needle) in cases {
        let (rep, _) = run(*kind, *data_plane);
        let cell = format!("{kind:?}, data plane {data_plane}");
        assert_eq!(rep.tag(ID), *want, "{cell}: {}", rep.dump());
        assert!(rep.detail(ID).contains(needle), "{cell}: detail lacks {needle:?}: {}", rep.dump());
    }
}

#[test]
fn every_later_put_probe_counts() {
    for path in ["/act/confaddr/@x", "/act/confaddr/%40x", "/act/confaddr/@x/child"] {
        let (rep, seen) = run(Server::StoresOnly(path), true);
        assert_eq!(rep.tag(ID), "FAIL", "{path}: {}", rep.dump());
        let needle = format!("PUT {path} names");
        assert!(rep.detail(ID).contains(&needle), "{path}: detail lacks {needle:?}: {}", rep.dump());
        assert!(seen.iter().any(|(m, p)| m == "DELETE" && p == path), "{path} stays stored: {seen:?}");
    }
}

/// Without the wasm fixtures the verb leg cannot run; the data-plane leg needs no verb.
#[test]
fn a_run_without_fixtures_still_probes_the_data_plane() {
    let cases: &[(Server, bool, &str, &str)] = &[
        (Server::StoresData, true, "FAIL", "PUT /act/@confaddr"),
        (Server::Refuses400, true, "PASS", "verb leg not run"),
        (Server::Refuses400, false, "SKIP", "control"),
    ];
    for (kind, data_plane, want, needle) in cases {
        let (srv, _) = server(*kind, *data_plane);
        // Without `NO_SETUP` the runner itself finds the fixtures missing.
        let rep = run_conformance(&srv.base, &[("RESTACT_CONFORMANCE_ONLY", ID)]);
        let cell = format!("{kind:?}, data plane {data_plane}");
        assert_eq!(rep.tag(ID), *want, "{cell}: {}", rep.dump());
        assert!(rep.detail(ID).contains(needle), "{cell}: detail lacks {needle:?}: {}", rep.dump());
    }
}

#[test]
fn reserved_segments_are_sent_as_written_and_what_was_stored_is_removed() {
    let sent = |seen: &[(String, String)], method: &str, path: &str| seen.iter().any(|(m, p)| m == method && p == path);

    let (rep, seen) = run(Server::Refuses400, true);
    for path in ["/act/conf/@x:wc", "/act/conf/%40x:wc", "/act/conf/@deep/x:wc"] {
        assert!(sent(&seen, "GET", path), "never sent GET {path}: {seen:?}\n{}", rep.dump());
    }
    for path in ["/act/@confaddr", "/act/confaddr/@x", "/act/confaddr/%40x", "/act/confaddr/@x/child"] {
        assert!(sent(&seen, "PUT", path), "never sent PUT {path}: {seen:?}\n{}", rep.dump());
    }
    assert!(sent(&seen, "DELETE", "/act/confaddr/plain"), "the control object stays: {seen:?}");

    let (_, seen) = run(Server::StoresData, true);
    assert!(sent(&seen, "DELETE", "/act/@confaddr"), "a stored reserved object stays: {seen:?}");
    assert!(sent(&seen, "DELETE", "/act/confaddr/plain"), "the control object stays: {seen:?}");

    let (_, seen) = run(Server::Refuses400, false);
    assert!(!seen.iter().any(|(m, _)| m == "PUT"), "no data plane, yet a PUT was sent: {seen:?}");
}
