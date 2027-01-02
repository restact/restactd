//! Characters a new path may not hold (core draft, "Grammar"; `CORE/ADDR-07`). Each stub breaks the rule in
//! one way.

use crate::stub::{self, dummy_fixture, percent_decode, run_conformance, serve, Reply, Req};
use serde_json::json;
use std::sync::{Arc, Mutex};

const ID: &str = "CORE/ADDR-07";

/// The written form of each refused probe, and what its failure must name.
const PROBES: [(&str, &str); 9] = [
    ("a%0Ab", "U+000A"),
    ("a%E2%80%8Bb", "U+200B"),
    ("a%E2%80%AEb", "U+202E"),
    ("a%E3%85%A4b", "U+3164"),
    ("a%E2%A0%80b", "U+2800"),
    ("a%C2%A0b", "U+00A0"),
    ("a%20", "ending with U+0020"),
    ("%20a", "starting with U+0020"),
    ("a%E2%80%8D", "U+200D"),
];

const PERSIAN: &str = "%D9%85%DB%8C%E2%80%8C%D8%B1%D9%88%D9%85";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Server {
    Compliant,
    /// Stores an object at the probe with this written form.
    Stores(&'static str),
    /// Refuses with another code.
    OtherCode,
    /// Refuses with another status.
    OtherStatus,
    /// Refuses every joiner.
    RefusesJoiner,
    /// Answers a `GET` of a refused path with an object.
    ServesRefused,
    /// Deploys on a route with a hidden character.
    DeploysHidden,
    RefusesDataWrites,
    RefusesDeploys,
    /// Refuses the U+202E probe with another status and a detail that quotes the raw path.
    EchoesRaw,
}

/// Method and target of each request.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": code, "restact_code": code}))
    }
}

fn breaks_the_rule(path: &str) -> bool {
    path.split('/').any(|s| {
        let hidden = |c| matches!(c, '\n' | '\u{200b}' | '\u{202e}' | '\u{3164}' | '\u{2800}' | '\u{a0}');
        let lone_joiner = s.strip_suffix('\u{200d}').is_some_and(|before| before.ends_with(|c: char| c.is_ascii()));
        s.contains(hidden) || lone_joiner || s.starts_with(' ') || s.ends_with(' ')
    })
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
        log.lock().unwrap().push((req.method.clone(), req.target.clone()));
        let refusal = |path: &str| match kind {
            Server::OtherCode => problem(400, "forbidden"),
            Server::OtherStatus => problem(422, "invalid-input"),
            Server::EchoesRaw if path.contains('\u{202e}') => {
                Reply::json(409, json!({"detail": format!("refused {path}")}))
            }
            _ => problem(400, "invalid-input"),
        };
        if req.method == "POST" && req.path() == "/act/modules" {
            let route = req.query("verb").unwrap_or_default();
            let object = route.rsplit_once(':').map_or("", |(object, _)| object);
            return match kind {
                Server::RefusesDeploys => problem(403, "forbidden"),
                Server::DeploysHidden => Reply::empty(201),
                _ if breaks_the_rule(object) => refusal(object),
                _ => Reply::empty(201),
            };
        }
        let Some(rest) = req.path().strip_prefix("/act/") else { return problem(404, "not-found") };
        let decoded = percent_decode(rest);
        match req.method.as_str() {
            "PUT" if kind == Server::RefusesDataWrites => problem(403, "forbidden"),
            "PUT" if matches!(kind, Server::Stores(probe) if rest.ends_with(&format!("/{probe}"))) => Reply::empty(201),
            "PUT" if kind == Server::RefusesJoiner && decoded.contains('\u{200c}') => refusal(&decoded),
            "PUT" if breaks_the_rule(&decoded) => refusal(&decoded),
            "PUT" => Reply::empty(201),
            "GET" if kind == Server::ServesRefused && breaks_the_rule(&decoded) => Reply::json(200, json!({})),
            "DELETE" => Reply::empty(204),
            _ => problem(404, "not-found"),
        }
    });
    (srv, seen)
}

fn run(kind: Server, data_plane: bool, fixture: bool) -> (stub::Report, Vec<(String, String)>) {
    let (srv, seen) = server(kind, data_plane);
    let dir = tempfile::tempdir().unwrap();
    // Without the variable the runner could still find a fixture installed beside it.
    let wc = if fixture {
        dummy_fixture(dir.path(), "wc.wasm")
    } else {
        dir.path().join("absent.wasm").display().to_string()
    };
    let env =
        [("RESTACT_CONFORMANCE_NO_SETUP", "1"), ("RESTACT_CONFORMANCE_ONLY", ID), ("RESTACT_FIX_WC", wc.as_str())];
    let rep = run_conformance(&srv.base, &env);
    let seen = seen.lock().unwrap().clone();
    (rep, seen)
}

fn expect(kind: Server, data_plane: bool, fixture: bool, want: &str, needle: &str) {
    let (rep, _) = run(kind, data_plane, fixture);
    let cell = format!("{kind:?}, data plane {data_plane}, fixture {fixture}");
    assert_eq!(rep.tag(ID), want, "{cell}: {}", rep.dump());
    assert!(rep.detail(ID).contains(needle), "{cell}: detail lacks {needle:?}: {}", rep.dump());
}

#[test]
fn hidden_character_matrix() {
    let cases: &[(Server, bool, bool, &str, &str)] = &[
        (Server::Compliant, true, true, "PASS", ""),
        (Server::Compliant, true, false, "PASS", "deploy leg not run"),
        (Server::Compliant, false, true, "PASS", ""),
        (Server::Compliant, false, false, "SKIP", "control"),
        (Server::OtherCode, true, true, "FAIL", "invalid-input"),
        (Server::OtherCode, false, true, "FAIL", "invalid-input"),
        (Server::OtherStatus, true, true, "FAIL", "422"),
        (Server::OtherStatus, false, true, "FAIL", "422"),
        (Server::RefusesJoiner, true, true, "FAIL", "Persian word with U+200C"),
        (Server::ServesRefused, true, true, "FAIL", "GET of a path holding U+200B"),
        (Server::DeploysHidden, true, true, "FAIL", "a deploy with U+200B"),
        (Server::DeploysHidden, false, true, "FAIL", "a deploy with U+200B"),
        (Server::RefusesDataWrites, true, true, "PASS", "control PUT"),
        (Server::RefusesDeploys, true, true, "PASS", "control deploy"),
        (Server::RefusesDeploys, false, true, "SKIP", "control deploy"),
    ];
    for (kind, data_plane, fixture, want, needle) in cases {
        expect(*kind, *data_plane, *fixture, want, needle);
    }
}

#[test]
fn each_accepted_character_fails_and_is_named() {
    for (probe, named) in PROBES {
        let (rep, seen) = run(Server::Stores(probe), true, true);
        assert_eq!(rep.tag(ID), "FAIL", "{probe}: {}", rep.dump());
        assert!(rep.detail(ID).contains(named), "{probe}: detail lacks {named:?}: {}", rep.dump());
        let stored = |m: &str| seen.iter().any(|(method, p)| method == m && p.ends_with(&format!("/{probe}")));
        assert!(stored("PUT"), "{probe} was never sent: {seen:?}");
        assert!(stored("DELETE"), "{probe} stays stored: {seen:?}");
    }
}

#[test]
fn a_failure_message_holds_no_raw_character() {
    let (rep, _) = run(Server::EchoesRaw, true, true);
    assert_eq!(rep.tag(ID), "FAIL", "{}", rep.dump());
    assert!(rep.detail(ID).contains("/aU+202Eb"), "the server's answer is not quoted: {}", rep.dump());
    assert!(!rep.stdout.contains('\u{202e}'), "a raw character reached the report");
}

#[test]
fn probes_are_sent_as_written_and_what_was_made_is_removed() {
    let (rep, seen) = run(Server::Compliant, true, true);
    let sent = |method: &str, end: &str| seen.iter().any(|(m, p)| m == method && p.ends_with(end));
    for (probe, _) in PROBES {
        assert!(sent("PUT", &format!("/{probe}")), "never sent PUT {probe}: {seen:?}\n{}", rep.dump());
    }
    for name in [PERSIAN, "plain"] {
        assert!(sent("PUT", &format!("/{name}")), "never sent PUT {name}: {seen:?}");
        assert!(sent("DELETE", &format!("/{name}")), "{name} stays stored: {seen:?}");
    }
    assert!(sent("GET", "/a%E2%80%8Bb"), "no GET of a refused path: {seen:?}");
    let deploy = |route: &str| seen.iter().any(|(m, p)| m == "POST" && p.contains(route));
    assert!(deploy("/%7Bid%7D/plain:wc&"), "no control deploy: {seen:?}");
    assert!(deploy("/%7Bid%7D/a%E2%80%8Bb:wc&"), "no probe deploy: {seen:?}");
    assert!(sent("DELETE", "/%7Bid%7D/plain:wc/code"), "the control verb stays: {seen:?}");

    let (_, seen) = run(Server::DeploysHidden, false, true);
    assert!(
        seen.iter().any(|(m, p)| m == "DELETE" && p.ends_with("/a%E2%80%8Bb:wc/code")),
        "the accepted verb stays: {seen:?}"
    );
    assert!(!seen.iter().any(|(m, _)| m == "PUT"), "no data plane, yet a PUT was sent: {seen:?}");
}
