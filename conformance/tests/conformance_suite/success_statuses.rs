//! The drafts name no status for a write or removal of an object or a verb property, nor for `OPTIONS`, so a server may
//! answer `200` or `204`. A server need not expose a verb's `props`. Each check here passes or skips on such a server and
//! still fails on one with a fault.

use crate::stub::{self, percent_decode, run_conformance, serve, Reply, Req};
use serde_json::{json, Map, Value};
use std::sync::Mutex;

const NULLS: &str = "OPT/PUTNULL-05";
const DISC: &str = "CORE/DISC-02";
const CODE: &str = "OPT/OPTS-01";
const META: &str = "OPT/OPTS-02";
const ABORT_JS: &str = "OPT/DATAPROP-ABORT-JS";
const ABORT_PY: &str = "OPT/DATAPROP-ABORT-PY";
const REMOVE: &str = "OPT/CODE-04";
const ALL: [&str; 7] = [NULLS, DISC, CODE, META, ABORT_JS, ABORT_PY, REMOVE];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    None,
    /// Answers a write `202`, which promises nothing about it.
    Accepted,
    /// A `PUT` of an object removes the member it names.
    DropsMember,
    /// Answers a verb's `DELETE` with success and keeps the verb.
    KeepsVerb,
    /// `OPTIONS` fails.
    OptionsFails,
    NoAllow,
    /// Exposes `props` and refuses the declaration.
    PropsRefused,
    /// Stores the other write of an invocation whose `final` write was refused and caught.
    KeepsOther,
    /// Does not refuse the `final` write.
    IgnoresFinal,
}

/// `ok` is the status of every success the drafts leave open.
fn server(ok: u16, props: bool, fault: Fault) -> stub::Stub {
    let object = Mutex::new(Map::new());
    let done = move || if ok == 200 { Reply::json(200, json!({})) } else { Reply::empty(ok) };
    serve(move |req: &Req| {
        let path = percent_decode(req.path());
        let text = |s: &str| Reply { content_type: "text/plain", body: s.into(), ..Reply::empty(200) };
        if path == "/.well-known/restact" {
            let features = ["code-management", "put-null-removes", "data-properties", "object-data-access"];
            return Reply::json(
                200,
                json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
                    "features": features, "acceptedSourceLanguages": ["text/javascript", "text/x-python"]},
                    "verbs": []}),
            );
        }
        let is_props = path.ends_with(":go/props");
        if is_props && !props {
            return problem(404, "not-found");
        }
        match (req.method.as_str(), path.as_str()) {
            ("OPTIONS", _) if fault == Fault::OptionsFails => problem(500, "internal"),
            ("OPTIONS", _) if fault == Fault::NoAllow => done(),
            ("OPTIONS", p) => done().with_header(
                "allow",
                match p {
                    "/act/conf:run" => "POST, OPTIONS",
                    "/act/conf:wc/code" => "GET, HEAD, PUT, DELETE, OPTIONS",
                    _ if is_props => "GET, HEAD, PUT, OPTIONS",
                    _ => "GET, HEAD, OPTIONS",
                },
            ),
            ("PUT", _) if is_props => match fault {
                Fault::PropsRefused => problem(403, "forbidden"),
                _ => done(),
            },
            ("PUT", "/act/confnull/5") => {
                let mut held = object.lock().unwrap();
                let new = held.is_empty();
                *held = serde_json::from_slice::<Map<String, Value>>(&req.body).unwrap();
                match fault {
                    _ if new => Reply::json(201, json!({})),
                    Fault::Accepted => Reply::empty(202),
                    Fault::DropsMember => {
                        held.remove("a");
                        done()
                    }
                    _ => done(),
                }
            }
            ("GET", "/act/confnull/5") => Reply::json(200, Value::Object(object.lock().unwrap().clone())),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("POST", p) if p.ends_with(":go") => match req.body.as_slice() {
                b"seed" => text("seeded"),
                b"catch" if fault == Fault::IgnoresFinal => text("caught"),
                b"catch" => problem(409, "property-final"),
                _ => text(if fault == Fault::KeepsOther { "stored" } else { "absent" }),
            },
            ("DELETE", "/act/conf:tmp/code") => done(),
            ("GET", "/act/conf:tmp/code") if fault == Fault::KeepsVerb => text("kept"),
            ("PUT", _) => Reply::json(201, json!({})),
            _ => problem(404, "not-found"),
        }
    })
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": "refused", "status": status, "restact_code": code}))
    }
}

fn run(srv: &stub::Stub) -> stub::Report {
    let only = ALL.join(",");
    run_conformance(&srv.base, &[("RESTACT_CONFORMANCE_NO_SETUP", "1"), ("RESTACT_CONFORMANCE_ONLY", &only)])
}

#[test]
fn either_success_status_passes() {
    for ok in [200, 204] {
        let rep = run(&server(ok, true, Fault::None));
        for id in ALL {
            assert_eq!(rep.tag(id), "PASS", "{id} with {ok}: {}", rep.dump());
        }
    }
}

#[test]
fn a_server_without_props_skips_the_caught_final_write() {
    let rep = run(&server(204, false, Fault::None));
    for id in [ABORT_JS, ABORT_PY] {
        assert_eq!(rep.tag(id), "SKIP", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains("does not expose props"), "{id}: {}", rep.dump());
    }
}

#[test]
fn a_wrong_server_still_fails() {
    for (fault, ids, words) in [
        (Fault::Accepted, &[NULLS][..], "got 202"),
        (Fault::DropsMember, &[NULLS], "must never remove a"),
        (Fault::KeepsVerb, &[REMOVE], "status 200 (wanted 404)"),
        (Fault::OptionsFails, &[DISC, CODE, META, ABORT_JS, ABORT_PY], "500"),
        (Fault::NoAllow, &[DISC, CODE, META], "expected to contain"),
        (Fault::PropsRefused, &[ABORT_JS, ABORT_PY], "403"),
        (Fault::KeepsOther, &[ABORT_JS, ABORT_PY], "the refused invocation's other write"),
        (Fault::IgnoresFinal, &[ABORT_JS, ABORT_PY], "a caught refusal of a final write"),
    ] {
        for ok in [200, 204] {
            let rep = run(&server(ok, true, fault));
            for &id in ids {
                assert_eq!(rep.tag(id), "FAIL", "{fault:?}, {ok}, {id}: {}", rep.dump());
                assert!(rep.detail(id).contains(words), "{fault:?}, {id}: want '{words}': {}", rep.dump());
            }
        }
    }
}
