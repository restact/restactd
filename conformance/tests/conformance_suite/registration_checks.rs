//! Registration checks (events draft, "Registration resources" and "Schedules"): a subscription's strict
//! create body and immutable item (`REG/SUBSCRIPTION-STRICT`), and a schedule firing's input
//! (`REG/SCHEDULE-DUE-AT`), and the removal of a schedule after a failed check. Each stub breaks one rule.

use crate::stub::{self, run_conformance, serve, Reply, Req};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// Discovery advertising `features` but `without`; `javascript` leaves a server with the Python tier only.
fn discovery(features: &[&str], without: &str) -> Value {
    let features: Vec<&str> = features.iter().copied().filter(|f| *f != without).collect();
    let languages: &[&str] = match without {
        "source-languages" => &[],
        "javascript" => &["text/x-python"],
        _ => &["text/javascript"],
    };
    json!({
        "service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
                    "features": features, "acceptedSourceLanguages": languages},
        "verbs": []
    })
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": code, "restact_code": code}))
    }
}

fn run(srv: &stub::Stub, id: &str) -> stub::Report {
    run_conformance(&srv.base, &[("RESTACT_CONFORMANCE_NO_SETUP", "1"), ("RESTACT_CONFORMANCE_ONLY", id)])
}

// ---- REG/SUBSCRIPTION-STRICT ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sub {
    Conforming,
    AcceptsUnknown,
    AcceptsServerMember,
    AcceptsTargetType,
    AcceptsTopicType,
    AcceptsNull,
    AcceptsNoTarget,
    AcceptsNoTopic,
    AcceptsArray,
    CreatesWhenRefusing,
    UpdatesItem,
    PatchUpdates,
    AllowNamesPut,
    NoAllow,
    DeleteRefused,
    /// A well-formed create is answered `200` with an id.
    GoodAnswered200,
}

/// The create body's rules, less the one `fault` drops.
fn accepts(fault: Sub, body: &Value) -> bool {
    let Some(object) = body.as_object() else { return fault == Sub::AcceptsArray && body.is_array() };
    let mut object = object.clone();
    if fault == Sub::AcceptsNull {
        object.retain(|_, v| !v.is_null());
    }
    let known = object.keys().all(|k| match k.as_str() {
        "target" | "topic" | "event" => true,
        "createdAt" => fault == Sub::AcceptsServerMember,
        _ => fault == Sub::AcceptsUnknown,
    });
    let required = |name: &str, missing: Sub, wrong: Sub| match object.get(name) {
        None => fault == missing,
        Some(v) => v.is_string() || fault == wrong,
    };
    known
        && required("target", Sub::AcceptsNoTarget, Sub::AcceptsTargetType)
        && required("topic", Sub::AcceptsNoTopic, Sub::AcceptsTopicType)
        && object.get("event").is_none_or(Value::is_string)
}

type Held = Arc<Mutex<Vec<(String, Value)>>>;

/// Holds one subscription an earlier run left behind on the check's target and topic.
fn subscription_server(fault: Sub, without: &'static str) -> (stub::Stub, Held, Arc<Mutex<u32>>) {
    let left_over = json!({"target": "confsubstrict:onev", "topic": "confsubstrictobj/1"});
    let held: Held = Arc::new(Mutex::new(vec![("old".to_string(), left_over)]));
    let posts: Arc<Mutex<u32>> = Arc::default();
    let (state, counted) = (held.clone(), posts.clone());
    // No `schedules`: the check must run without them.
    let features = ["source-languages", "data-plane", "verb-subscriptions", "event-subscriptions"];
    let doc = discovery(&features, without);
    let srv = serve(move |req: &Req| {
        let mut held = state.lock().unwrap();
        let item = req.path().strip_prefix("/act/subscriptions/");
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("GET", "/act/subscriptions") => {
                let list: Vec<Value> = held
                    .iter()
                    .map(|(id, b)| {
                        let (target, topic) = if b.is_array() { (&b[0], &b[1]) } else { (&b["target"], &b["topic"]) };
                        json!({"id": id, "target": target, "topic": topic})
                    })
                    .collect();
                Reply::json(200, json!({"subscriptions": list}))
            }
            ("POST", "/act/subscriptions") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let mut n = counted.lock().unwrap();
                *n += 1;
                let id = format!("s{n}");
                let ok = accepts(fault, &body);
                if ok || fault == Sub::CreatesWhenRefusing {
                    held.push((id.clone(), body));
                }
                if ok {
                    let status = if fault == Sub::GoodAnswered200 { 200 } else { 201 };
                    Reply::json(status, json!({"id": id}))
                } else {
                    problem(400, "invalid-input")
                }
            }
            ("PUT" | "PATCH", _) if item.is_some() => match fault {
                Sub::UpdatesItem => Reply::json(200, json!({})),
                Sub::PatchUpdates if req.method == "PATCH" => Reply::json(200, json!({})),
                Sub::NoAllow => problem(405, "method-not-allowed"),
                Sub::AllowNamesPut => problem(405, "method-not-allowed").with_header("allow", "GET, PUT, DELETE"),
                _ => problem(405, "method-not-allowed").with_header("allow", "GET, HEAD, DELETE, OPTIONS"),
            },
            ("DELETE", _) if item.is_some() => {
                if fault == Sub::DeleteRefused {
                    return problem(404, "not-found");
                }
                held.retain(|(id, _)| Some(id.as_str()) != item);
                Reply::empty(204)
            }
            ("PUT", _) => Reply::empty(201),
            _ => problem(404, "not-found"),
        }
    });
    (srv, held, posts)
}

#[test]
fn subscription_strictness_matrix() {
    const ID: &str = "REG/SUBSCRIPTION-STRICT";
    let cases: &[(Sub, &str, &str)] = &[
        (Sub::Conforming, "PASS", ""),
        (Sub::AcceptsUnknown, "FAIL", "an unknown member"),
        (Sub::AcceptsServerMember, "FAIL", "createdAt"),
        (Sub::AcceptsTargetType, "FAIL", "a target that is not a string"),
        (Sub::AcceptsTopicType, "FAIL", "a topic that is not a string"),
        (Sub::AcceptsNull, "FAIL", "a null member"),
        (Sub::AcceptsNoTarget, "FAIL", "no target"),
        (Sub::AcceptsNoTopic, "FAIL", "no topic"),
        (Sub::AcceptsArray, "FAIL", "not an object"),
        (Sub::CreatesWhenRefusing, "FAIL", "still created"),
        (Sub::UpdatesItem, "FAIL", "PUT on a subscription item"),
        (Sub::PatchUpdates, "FAIL", "PATCH on a subscription item"),
        (Sub::AllowNamesPut, "FAIL", "Allow naming GET and DELETE"),
        (Sub::NoAllow, "FAIL", "Allow naming GET and DELETE"),
        (Sub::DeleteRefused, "FAIL", "wanted 204"),
    ];
    for (fault, want, needle) in cases {
        let (srv, held, _) = subscription_server(*fault, "");
        let r = run(&srv, ID);
        assert_eq!(r.tag(ID), *want, "{fault:?}: {}", r.dump());
        assert!(r.detail(ID).contains(needle), "{fault:?}: detail lacks {needle:?}: {}", r.dump());
        let held: Vec<String> = held.lock().unwrap().iter().map(|(id, _)| id.clone()).collect();
        if *fault != Sub::DeleteRefused {
            assert_eq!(held, ["old"], "{fault:?}: the check must remove what it created, and only that");
        }
    }
}

#[test]
fn subscription_strictness_skips_without_what_it_needs() {
    const ID: &str = "REG/SUBSCRIPTION-STRICT";
    for without in ["verb-subscriptions", "data-plane", "source-languages", "javascript"] {
        let (srv, _, posts) = subscription_server(Sub::Conforming, without);
        let r = run(&srv, ID);
        assert_eq!(r.tag(ID), "SKIP", "without {without}: {}", r.dump());
        assert_eq!(*posts.lock().unwrap(), 0, "without {without}");
    }
}

#[test]
fn a_subscription_created_with_200_is_removed() {
    for id in ["REG/SUBSCRIPTION-STRICT", "REG/SUBSCRIPTION-PUBLISHER"] {
        let (srv, held, posts) = subscription_server(Sub::GoodAnswered200, "");
        let r = run(&srv, id);
        assert_eq!(r.tag(id), "FAIL", "{id}: {}", r.dump());
        assert!(r.detail(id).contains("wanted 201"), "{id}: {}", r.dump());
        assert!(*posts.lock().unwrap() >= 1, "{id}: nothing was created: {}", r.dump());
        let held: Vec<String> = held.lock().unwrap().iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(held, ["old"], "{id}: the check must remove what it created, and only that");
    }
}

// ---- REG/SCHEDULE-DUE-AT ----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Due {
    Conforming,
    FloorOfTen,
    FloorAboveTen,
    /// The second firing commits first, the first while the check still waits for it.
    FirstStoresLate,
    FirstFails,
    /// No firing serves the first due time and none failed.
    FirstDueLate,
    /// The same, on a server that records no outcomes.
    FirstMissingUnrecorded,
    LaterThanFired,
    BeforeFirst,
    AsText,
    FiredAsFraction,
    OtherEvent,
    OtherSchedule,
    OtherTarget,
}

#[derive(Default)]
struct Schedule {
    live: bool,
    created: u32,
    reads: u32,
    /// Stored inputs, each visible from the given read of the object.
    stored: Vec<(u32, String, Value)>,
    removed: Vec<String>,
}

/// The inputs the target stored, for a schedule created at 1000.
fn firings(fault: Due, target: &str, interval: u64) -> Vec<(u32, String, Value)> {
    let first = 1000 + interval;
    let input = |due: u64, fired: u64| {
        let mut v = json!({"event": "schedule", "schedule": "sched1", "target": target});
        v["firedAt"] = json!(fired);
        v["dueAt"] = json!(due);
        v
    };
    // The first firing is taken at `first + 2`, so the second is due one interval after that.
    let mut one = input(first, first + 2);
    let second = input(first + 2 + interval, first + 2 + interval);
    match fault {
        Due::LaterThanFired => one["firedAt"] = json!(first - 1),
        Due::BeforeFirst => one["dueAt"] = json!(first - 1),
        Due::AsText => one["dueAt"] = json!(first.to_string()),
        Due::FiredAsFraction => one["firedAt"] = json!((first + 2) as f64),
        Due::OtherEvent => one["event"] = json!("tick"),
        Due::OtherSchedule => one["schedule"] = json!("sched2"),
        Due::OtherTarget => one["target"] = json!("other:verb"),
        _ => {}
    }
    let entries = match fault {
        Due::FirstStoresLate => vec![(2, second), (20, one)],
        Due::FirstFails | Due::FirstDueLate | Due::FirstMissingUnrecorded => vec![(2, second)],
        _ => vec![(2, one)],
    };
    entries.into_iter().enumerate().map(|(n, (from, v))| (from, format!("firing-{n}"), v)).collect()
}

/// The schedule fires on creation; the object shows the stored inputs from later reads on.
fn schedule_server(fault: Due, without: &'static str) -> (stub::Stub, Arc<Mutex<Schedule>>) {
    let schedule: Arc<Mutex<Schedule>> = Arc::default();
    let state = schedule.clone();
    let features = ["source-languages", "data-plane", "object-data-access", "schedules", "registration-outcomes"];
    let doc = discovery(&features, without);
    let srv = serve(move |req: &Req| {
        let mut st = state.lock().unwrap();
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("POST", "/act/schedules") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let interval = body["intervalSeconds"].as_u64().unwrap_or(0);
                let floor = match fault {
                    Due::FloorOfTen => 10,
                    Due::FloorAboveTen => 60,
                    _ => 1,
                };
                if interval < floor {
                    return problem(400, "invalid-input");
                }
                let target = body["target"].as_str().unwrap_or_default();
                st.stored = firings(fault, target, interval);
                st.live = true;
                st.created += 1;
                Reply::json(
                    201,
                    json!({"id": "sched1", "target": target, "createdAt": 1000,
                                        "intervalSeconds": interval}),
                )
            }
            ("GET", "/act/schedules/sched1") if st.live => {
                let mut item = json!({"id": "sched1"});
                if fault == Due::FirstFails {
                    item["lastError"] = json!({"code": "application-error", "at": 1003});
                }
                Reply::json(200, item)
            }
            ("DELETE", "/act/schedules/sched1") => {
                st.live = false;
                Reply::empty(204)
            }
            ("DELETE", p) if p.starts_with("/act/confdue") => {
                st.removed.push(p.to_string());
                Reply::empty(204)
            }
            ("GET", p) if p.starts_with("/act/confdue") => {
                st.reads += 1;
                let mut object = serde_json::Map::new();
                for (from, key, input) in &st.stored {
                    if st.reads >= *from {
                        object.insert(key.clone(), json!(input.to_string()));
                    }
                }
                Reply::json(200, Value::Object(object))
            }
            ("PUT", _) => Reply::empty(201),
            _ => problem(404, "not-found"),
        }
    });
    (srv, schedule)
}

#[test]
fn schedule_due_at_matrix() {
    const ID: &str = "REG/SCHEDULE-DUE-AT";
    let cases: &[(Due, &str, &str)] = &[
        (Due::Conforming, "PASS", ""),
        (Due::FloorOfTen, "PASS", ""),
        (Due::FloorAboveTen, "SKIP", "floor is above 10 s"),
        (Due::FirstStoresLate, "PASS", ""),
        (Due::FirstFails, "SKIP", "failed or was skipped"),
        (Due::FirstDueLate, "FAIL", "no firing served"),
        (Due::FirstMissingUnrecorded, "SKIP", "cannot be told"),
        (Due::LaterThanFired, "FAIL", "later than firedAt"),
        (Due::BeforeFirst, "FAIL", "is before createdAt + intervalSeconds"),
        (Due::AsText, "FAIL", "dueAt must be an integer"),
        (Due::FiredAsFraction, "FAIL", "firedAt must be an integer"),
        (Due::OtherEvent, "FAIL", "must be the string schedule"),
        (Due::OtherSchedule, "FAIL", "is not the schedule's id"),
        (Due::OtherTarget, "FAIL", "is not the schedule's target"),
    ];
    for (fault, want, needle) in cases {
        let without = if *fault == Due::FirstMissingUnrecorded { "registration-outcomes" } else { "" };
        let (srv, schedule) = schedule_server(*fault, without);
        let r = run(&srv, ID);
        assert_eq!(r.tag(ID), *want, "{fault:?}: {}", r.dump());
        assert!(r.detail(ID).contains(needle), "{fault:?}: detail lacks {needle:?}: {}", r.dump());
        let st = schedule.lock().unwrap();
        assert!(!st.live, "{fault:?}: the check left its schedule registered");
        let verbs = st.removed.iter().filter(|p| p.ends_with(":record/code")).count();
        assert_eq!((st.removed.len(), verbs), (2, 1), "{fault:?}: verb and object must go: {:?}", st.removed);
    }
}

#[test]
fn schedule_due_at_skips_without_what_it_needs() {
    const ID: &str = "REG/SCHEDULE-DUE-AT";
    for without in ["schedules", "data-plane", "object-data-access", "source-languages", "javascript"] {
        let (srv, schedule) = schedule_server(Due::Conforming, without);
        let r = run(&srv, ID);
        assert_eq!(r.tag(ID), "SKIP", "without {without}: {}", r.dump());
        assert_eq!(schedule.lock().unwrap().created, 0, "without {without}");
    }
}

// ---- A failed check leaves no schedule ---------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Leaves {
    WrongOutcome,
    WrongItem,
    PutAccepted,
    BadBodyAccepted,
    /// A registration the registrant may not make is accepted, before the grant.
    AcceptsUnreadable,
    /// The same, after the grant is withdrawn.
    AcceptsAfterRevoke,
    WrongFiringPrincipal,
    /// A create at 1 s is answered `200` with an id.
    CreateAnswered200,
    /// The 1 s probe is accepted, and its delegated `DELETE` refused.
    ProbeDeleteRefused,
    /// The 1 s probe is answered `200` with an id.
    ProbeAnswered200,
    /// A read-only delegated token may make a schedule.
    ReadOnlySchedules,
    /// The same for a subscription.
    ReadOnlySubscribes,
}

/// What a read-only delegated token gets: every write refused but the one create `fault` lets through.
fn read_only(fault: Leaves, req: &Req, registry: &Mutex<Registry>) -> Option<Reply> {
    let accepted = match fault {
        Leaves::ReadOnlySchedules => "/act/schedules",
        Leaves::ReadOnlySubscribes => "/act/subscriptions",
        _ => return None,
    };
    if req.header("authorization") != Some("Bearer dt-tok") {
        return None;
    }
    Some(match (req.method.as_str(), req.path()) {
        ("GET", _) => Reply::json(200, json!({})),
        ("POST", p) if p == accepted => registry.lock().unwrap().create("alice"),
        _ => problem(403, "delegation-bound"),
    })
}

#[derive(Default)]
struct Registry {
    created: Vec<String>,
    /// `(id, subject)`: an item is removable by its creator only.
    owners: Vec<(String, &'static str)>,
    /// Delegated `DELETE`s refused.
    refused: u32,
    live: Vec<String>,
    /// bob is a reader now, and has been one.
    granted: (bool, bool),
}

impl Registry {
    fn create(&mut self, who: &'static str) -> Reply {
        let id = format!("s{}", self.created.len() + 1);
        self.created.push(id.clone());
        self.owners.push((id.clone(), who));
        self.live.push(id.clone());
        Reply::json(201, json!({"id": id}))
    }
}

/// The delegation routes and the probe verb `AUTHZ/DELEG-ACTOR` drives.
fn delegation(req: &Req) -> Option<Reply> {
    let auth = req.header("authorization").unwrap_or_default();
    Some(match (req.method.as_str(), req.path()) {
        ("POST", "/act/tokens/grants") => {
            Reply::json(201, json!({"id": "g1"})).with_header("cache-control", "no-store")
        }
        ("POST", "/act/tokens/exchange") => Reply::json(200, json!({"access_token": "dt-tok"})),
        ("DELETE", "/act/tokens/grants/g1") => Reply::empty(204),
        ("POST", p) if p.ends_with(":run") => {
            let (s, a) = match auth {
                "Bearer alice-tok" => (Some("alice"), None),
                "Bearer bob-tok" => (Some("bob"), None),
                "Bearer dt-tok" => (Some("alice"), Some("bob")),
                _ => (None, None),
            };
            Reply::json(200, json!({"s": s, "a": a}))
        }
        // The firing names no actor, though the schedule was made under delegation.
        ("GET", p) if p.starts_with("/act/dgac") => {
            Reply::json(200, json!({"seen": json!({"s": "alice", "a": null}).to_string()}))
        }
        _ => return None,
    })
}

fn leaving_server(fault: Leaves) -> (stub::Stub, Arc<Mutex<Registry>>) {
    let registry: Arc<Mutex<Registry>> = Arc::default();
    let state = registry.clone();
    let mut features =
        vec!["source-languages", "data-plane", "object-data-access", "schedules", "registration-outcomes"];
    let delegates = matches!(
        fault,
        Leaves::WrongFiringPrincipal
            | Leaves::ProbeDeleteRefused
            | Leaves::ProbeAnswered200
            | Leaves::ReadOnlySchedules
            | Leaves::ReadOnlySubscribes
    );
    if delegates {
        features.extend(["delegated-tokens", "identity-actor", "identity-real"]);
    }
    if fault == Leaves::ReadOnlySubscribes {
        features.push("verb-subscriptions");
    }
    let doc = discovery(&features, "");
    let srv = serve(move |req: &Req| {
        if req.path() == "/.well-known/restact" {
            return Reply::json(200, doc.clone());
        }
        if let Some(reply) = read_only(fault, req, &state) {
            return reply;
        }
        if delegates {
            if let Some(reply) = delegation(req) {
                return reply;
            }
        }
        let mut reg = state.lock().unwrap();
        let item = req.path().strip_prefix("/act/schedules/");
        let item = item.or_else(|| req.path().strip_prefix("/act/subscriptions/"));
        let auth = req.header("authorization").unwrap_or_default();
        // A delegated token acts as its subject.
        let who = match auth {
            "Bearer alice-tok" | "Bearer dt-tok" => "alice",
            "Bearer bob-tok" => "bob",
            _ => "anonymous",
        };
        match (req.method.as_str(), req.path()) {
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("PUT", "/act/conf:rdr/policy") => Reply::empty(204),
            ("POST", "/act/schedules") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let well_formed = body
                    .as_object()
                    .is_some_and(|o| o.len() == 2 && body["target"].is_string() && body["intervalSeconds"].is_u64());
                let target = body["target"].as_str().unwrap_or_default();
                if fault == Leaves::BadBodyAccepted && body.get("bogus").is_some() {
                    return reg.create(who);
                }
                if !well_formed || target == "no:such" || target.ends_with(":ro") {
                    return problem(400, "invalid-input");
                }
                if fault == Leaves::ProbeAnswered200 && body["intervalSeconds"] == 1 {
                    let mut made = reg.create(who);
                    let detail = "intervalSeconds=1 is below the server floor 2";
                    made.status = 200;
                    made.body = json!({"id": reg.created.last(), "detail": detail}).to_string();
                    return made;
                }
                if fault == Leaves::WrongFiringPrincipal && body["intervalSeconds"] == 1 {
                    let detail = "intervalSeconds=1 is below the server floor 2";
                    return Reply::json(400, json!({"restact_code": "invalid-input", "detail": detail}));
                }
                let (now, ever) = reg.granted;
                let refused = target == "conf:rdr"
                    && match fault {
                        Leaves::AcceptsUnreadable => false,
                        Leaves::AcceptsAfterRevoke => !ever,
                        _ => !now,
                    };
                if refused {
                    return problem(403, "forbidden");
                }
                let mut made = reg.create(who);
                if fault == Leaves::CreateAnswered200 && body["intervalSeconds"] == 1 {
                    made.status = 200;
                }
                made
            }
            ("GET", _) if item.is_some() => match (fault, item) {
                (Leaves::WrongItem, _) => problem(500, "internal"),
                (_, Some(id)) if reg.live.iter().any(|l| l == id) => {
                    Reply::json(200, json!({"id": id, "lastOutcome": "ok"}))
                }
                _ => problem(404, "not-found"),
            },
            ("PUT" | "PATCH", _) if item.is_some() => match fault {
                Leaves::PutAccepted => Reply::json(200, json!({})),
                _ => problem(405, "method-not-allowed").with_header("allow", "GET, HEAD, DELETE, OPTIONS"),
            },
            ("DELETE", _) if item.is_some() => {
                if fault == Leaves::ProbeDeleteRefused && auth == "Bearer dt-tok" {
                    reg.refused += 1;
                    return problem(403, "forbidden");
                }
                if !reg.owners.iter().any(|(id, owner)| Some(id.as_str()) == item && *owner == who) {
                    return problem(404, "not-found");
                }
                reg.live.retain(|id| Some(id.as_str()) != item);
                Reply::empty(204)
            }
            ("PUT", p) => {
                if p == "/act/confrdr/ws" {
                    let now = String::from_utf8_lossy(&req.body).contains("sub:bob");
                    reg.granted = (now, reg.granted.1 || now);
                }
                Reply::empty(201)
            }
            _ => problem(404, "not-found"),
        }
    });
    (srv, registry)
}

/// `id` fails on `fault`, saying `needle`, and every schedule the server made for it is gone.
#[track_caller]
fn assert_nothing_left(fault: Leaves, id: &str, needle: &str) -> Arc<Mutex<Registry>> {
    let (srv, registry) = leaving_server(fault);
    let dir = tempfile::tempdir().unwrap();
    let demo = stub::dummy_fixture(dir.path(), "demo.wasm");
    let r = run_conformance(
        &srv.base,
        &[
            ("RESTACT_FIX_DEMO", demo.as_str()),
            ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
            ("RESTACT_CONFORMANCE_ONLY", id),
            ("RESTACT_CONFORMANCE_TOKEN", "alice-tok"),
            ("RESTACT_TOKEN_ALICE", "alice-tok"),
            ("RESTACT_TOKEN_BOB", "bob-tok"),
        ],
    );
    assert_eq!(r.tag(id), "FAIL", "{fault:?}: {}", r.dump());
    assert!(r.detail(id).contains(needle), "{fault:?}: detail lacks {needle:?}: {}", r.dump());
    let reg = registry.lock().unwrap();
    assert!(!reg.created.is_empty(), "{fault:?}: the server made no schedule: {}", r.dump());
    assert!(reg.live.is_empty(), "{fault:?}: left registered {:?} of {:?}", reg.live, reg.created);
    drop(reg);
    registry
}

#[test]
fn a_wrong_outcome_leaves_no_schedule() {
    assert_nothing_left(Leaves::WrongOutcome, "REG/OUTCOMES", "lastOutcome error");
}

#[test]
fn a_wrong_item_leaves_no_schedule() {
    assert_nothing_left(Leaves::WrongItem, "REG/SCHEDULE-CRUD", "status 500");
}

#[test]
fn an_accepted_item_put_leaves_no_schedule() {
    assert_nothing_left(Leaves::PutAccepted, "REG/SCHEDULE-STRICT", "wanted 405");
}

#[test]
fn a_bad_body_that_is_accepted_leaves_no_schedule() {
    assert_nothing_left(Leaves::BadBodyAccepted, "REG/SCHEDULE-STRICT", "wanted 400");
}

#[test]
fn an_unreadable_registration_that_is_accepted_leaves_no_schedule() {
    assert_nothing_left(Leaves::AcceptsUnreadable, "AUTHZ/READERS-REGISTRATION", "wanted 403");
}

#[test]
fn a_registration_accepted_after_the_revoke_leaves_no_schedule() {
    assert_nothing_left(Leaves::AcceptsAfterRevoke, "AUTHZ/READERS-REGISTRATION", "wanted 403");
}

#[test]
fn a_firing_with_the_wrong_principal_leaves_no_schedule() {
    assert_nothing_left(Leaves::WrongFiringPrincipal, "AUTHZ/DELEG-ACTOR", "under delegation");
}

#[test]
fn a_shortest_create_answered_200_leaves_no_schedule() {
    assert_nothing_left(Leaves::CreateAnswered200, "REG/OUTCOMES", "wanted 400");
}

#[test]
fn a_probe_whose_delegated_delete_is_refused_leaves_no_schedule() {
    let registry = assert_nothing_left(Leaves::ProbeDeleteRefused, "AUTHZ/DELEG-ACTOR", "wanted 204");
    assert!(registry.lock().unwrap().refused >= 1, "the delegated DELETE was never refused");
}

#[test]
fn a_probe_answered_200_leaves_no_schedule() {
    assert_nothing_left(Leaves::ProbeAnswered200, "AUTHZ/DELEG-ACTOR", "under delegation");
}

#[test]
fn a_schedule_a_read_only_token_made_is_removed() {
    assert_nothing_left(Leaves::ReadOnlySchedules, "AUTHZ/DELEG-READONLY", "wanted 403");
}

#[test]
fn a_subscription_a_read_only_token_made_is_removed() {
    assert_nothing_left(Leaves::ReadOnlySubscribes, "AUTHZ/DELEG-READONLY", "wanted 403");
}
