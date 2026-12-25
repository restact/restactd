//! The listing checks against a server whose largest page holds one object, and against ones that leak, filter
//! wrongly or never end on a later page.

use crate::stub::{self, run_conformance, serve, Reply, Req};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const LIST: &str = "OPT/OBJLIST-01";
const ACL: &str = "AUTHZ/OBJLIST-FILTER";
const PREFIX_ACL: &str = "AUTHZ/OBJLIST-PREFIX";
const QUERY: &str = "OPT/OBJQUERY-01";
const MASK: &str = "OPT/OBJQUERY-MASK-01";
const TYPED: &str = "OPT/TYPED-03";
const ALL: [&str; 6] = [LIST, ACL, PREFIX_ACL, QUERY, MASK, TYPED];
/// Readable by alice alone.
const PRIVATE: [&str; 2] = ["confvault/1", "confpvault/1"];
/// A runner that follows tokens without a bound gets an error past this, so the test ends.
const RUNAWAY: u32 = 5000;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    None,
    /// Keeps the rules and returns every match at once.
    Unpaged,
    /// The alice-only objects show up in bob's listing.
    Leaks,
    /// Two objects pass any filter.
    FilterLeaks,
    /// Every page has a further token.
    Endless,
    /// The same, for bob only.
    EndlessForBob,
    /// `conf-list/1` is on no page.
    Omits,
}

struct State {
    objects: BTreeMap<String, Map<String, Value>>,
    /// Listing requests that carried a `pageToken`.
    followed: u32,
    /// `(subject, path)` of every entry served.
    served: Vec<(String, String)>,
}

impl Default for State {
    /// Objects that sort before the ones the checks store, so those are never on the first page.
    fn default() -> Self {
        let seeds = [
            ("aaa/0", json!({"k": "v"})),
            ("confm/0", json!({"group": "confm", "name": "zero"})),
            ("confpvault/0", json!({"k": "v"})),
            ("confq/0", json!({"group": "g", "name": "zero"})),
        ];
        let objects = seeds.into_iter().map(|(p, v)| (p.to_string(), v.as_object().cloned().unwrap_or_default()));
        State { objects: objects.collect(), followed: 0, served: Vec::new() }
    }
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": code, "restact_code": code}))
    }
}

fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from)
}

impl State {
    fn list(&mut self, req: &Req, who: &str, fault: Fault) -> Reply {
        let token = req.query("pageToken");
        if token.is_some() {
            self.followed += 1;
        }
        if self.followed > RUNAWAY {
            return problem(500, "internal");
        }
        let mask = match (req.query("readMask"), req.query("read_mask")) {
            (Some(a), Some(b)) if a != b => return problem(400, "invalid-input"),
            (a, b) => a.or(b),
        };
        let filter = req.query("filter");
        let filter = match filter.as_deref().map(|f| f.split_once('=')) {
            Some(None) => return problem(400, "invalid-input"),
            other => other.flatten(),
        };
        let prefix = req.query("prefix").unwrap_or_default();
        let entries: Vec<Value> = self
            .objects
            .iter()
            .filter(|(path, _)| path.starts_with(&prefix))
            .filter(|(path, _)| who == "alice" || fault == Fault::Leaks || !PRIVATE.contains(&path.as_str()))
            .filter(|(path, _)| fault != Fault::Omits || *path != "conf-list/1")
            .filter(|(path, doc)| {
                let leaks = fault == Fault::FilterLeaks && ["confq/3", "conftypedf/x"].contains(&path.as_str());
                leaks || filter.is_none_or(|(k, want)| doc.get(k).is_some_and(|v| text(v) == want))
            })
            .map(|(path, doc)| {
                let mut entry = json!({"path": path, "properties": doc.len()});
                if let Some(mask) = &mask {
                    let values: Map<String, Value> =
                        mask.split(',').filter_map(|k| doc.get(k).map(|v| (k.to_string(), v.clone()))).collect();
                    entry["values"] = Value::Object(values);
                }
                entry
            })
            .collect();
        let endless = fault == Fault::Endless || (fault == Fault::EndlessForBob && who == "bob");
        let (page, next) = if fault == Fault::Unpaged {
            (entries, None)
        } else if endless {
            (entries.into_iter().take(1).collect(), Some("again".to_string()))
        } else {
            let at: usize =
                token.as_deref().and_then(|t| t.strip_prefix('p')).and_then(|n| n.parse().ok()).unwrap_or(0);
            let next = (at + 1 < entries.len()).then(|| format!("p{}", at + 1));
            (entries.into_iter().skip(at).take(1).collect::<Vec<_>>(), next)
        };
        for e in &page {
            self.served.push((who.to_string(), text(&e["path"])));
        }
        let mut body = json!({ "objects": page });
        if let Some(n) = next {
            body["nextPageToken"] = json!(n);
        }
        Reply::json(200, body)
    }

    fn answer(&mut self, req: &Req, who: &str, fault: Fault) -> Reply {
        if req.path() == "/.well-known/restact" {
            let features = [
                "data-plane",
                "object-listing",
                "object-listing-prefix",
                "object-query",
                "typed-values",
                "code-management",
            ];
            return Reply::json(
                200,
                json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
                    "features": features}, "verbs": []}),
            );
        }
        match (req.method.as_str(), req.path()) {
            ("GET", "/act") => self.list(req, who, fault),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("OPTIONS", p) if p.ends_with("/props") => Reply::empty(204).with_header("allow", "GET, PUT"),
            ("PUT", p) if p.ends_with("/props") => Reply::empty(204),
            ("PUT", p) => {
                let path = stub::percent_decode(p.strip_prefix("/act/").unwrap_or_default());
                let doc = serde_json::from_slice(&req.body).unwrap_or_default();
                self.objects.insert(path, doc);
                Reply::empty(201)
            }
            _ => problem(404, "not-found"),
        }
    }
}

type Shared = Arc<Mutex<State>>;

fn server(fault: Fault) -> (stub::Stub, Shared) {
    let state: Shared = Shared::default();
    let seen = state.clone();
    let srv = serve(move |req: &Req| {
        let who = match req.header("authorization") {
            Some("Bearer bob-tok") => "bob",
            _ => "alice",
        };
        seen.lock().unwrap().answer(req, who, fault)
    });
    (srv, state)
}

fn run(srv: &stub::Stub, only: &str) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let demo = stub::dummy_fixture(dir.path(), "demo.wasm");
    run_conformance(
        &srv.base,
        &[
            ("RESTACT_FIX_DEMO", demo.as_str()),
            ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
            ("RESTACT_CONFORMANCE_ONLY", only),
            ("RESTACT_CONFORMANCE_TOKEN", "alice-tok"),
            ("RESTACT_TOKEN_ALICE", "alice-tok"),
            ("RESTACT_TOKEN_BOB", "bob-tok"),
        ],
    )
}

fn was_served(state: &Shared, who: &str, path: &str) -> bool {
    state.lock().unwrap().served.iter().any(|(w, p)| w == who && p == path)
}

#[track_caller]
fn assert_all_pass(fault: Fault) -> Shared {
    let (srv, state) = server(fault);
    let rep = run(&srv, &ALL.join(","));
    for id in ALL {
        assert_eq!(rep.tag(id), "PASS", "{fault:?}: {id}: {}", rep.dump());
    }
    state
}

#[test]
fn a_server_with_one_object_a_page_passes() {
    let state = assert_all_pass(Fault::None);
    assert!(was_served(&state, "alice", "conf-list/1"), "the later page was never read");
}

#[test]
fn a_server_without_pagination_passes() {
    assert_all_pass(Fault::Unpaged);
}

#[test]
fn an_object_leaked_on_a_later_page_fails() {
    for (id, path) in [(ACL, "confvault/1"), (PREFIX_ACL, "confpvault/1")] {
        let (srv, state) = server(Fault::Leaks);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        let detail = rep.detail(id);
        assert!(detail.contains("bob") && detail.contains(path), "{id}: {}", rep.dump());
        assert!(was_served(&state, "bob", path), "{id}: the leaked entry was never served");
    }
}

#[test]
fn a_wrong_object_on_a_later_filtered_page_fails() {
    for (id, path) in [(QUERY, "confq/3"), (TYPED, "conftypedf/x")] {
        let (srv, state) = server(Fault::FilterLeaks);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains(path), "{id}: must name {path}: {}", rep.dump());
        assert!(was_served(&state, "alice", path), "{id}: the wrong entry was never served");
    }
}

#[track_caller]
fn assert_endless_fails(fault: Fault, id: &str) {
    let (srv, state) = server(fault);
    let rep = run(&srv, id);
    assert_eq!(rep.tag(id), "FAIL", "{fault:?}: {id}: {}", rep.dump());
    assert!(rep.detail(id).to_lowercase().contains("page"), "{fault:?}: {id}: {}", rep.dump());
    let followed = state.lock().unwrap().followed;
    assert!((2..RUNAWAY).contains(&followed), "{fault:?}: {id}: followed {followed} tokens");
}

#[test]
fn a_listing_that_never_ends_fails_and_does_not_hang() {
    for id in [LIST, ACL, PREFIX_ACL] {
        assert_endless_fails(Fault::Endless, id);
    }
}

#[test]
fn an_absence_that_cannot_be_read_to_the_end_fails() {
    for id in [ACL, PREFIX_ACL] {
        assert_endless_fails(Fault::EndlessForBob, id);
    }
}

#[test]
fn an_object_on_no_page_fails() {
    let (srv, state) = server(Fault::Omits);
    let rep = run(&srv, LIST);
    assert_eq!(rep.tag(LIST), "FAIL", "{}", rep.dump());
    assert!(rep.detail(LIST).contains("conf-list/1"), "{}", rep.dump());
    assert!(state.lock().unwrap().followed >= 1, "the listing was not read to its end");
}
