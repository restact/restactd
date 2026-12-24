//! Registration checks (events draft, "Registration resources" and "Schedules"): a subscription's strict
//! create body and immutable item (`REG/SUBSCRIPTION-STRICT`), and a schedule firing's input
//! (`REG/SCHEDULE-DUE-AT`). Each stub breaks one rule.

use crate::stub::{self, run_conformance, serve, Reply, Req};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// Discovery advertising `features` but `without`.
fn discovery(features: &[&str], without: &str) -> Value {
    let features: Vec<&str> = features.iter().copied().filter(|f| *f != without).collect();
    let languages: &[&str] = if without == "source-languages" { &[] } else { &["text/javascript"] };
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
    AllowNamesPut,
    DeleteRefused,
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
    let doc = discovery(&["source-languages", "data-plane", "verb-subscriptions"], without);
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
                    Reply::json(201, json!({"id": id}))
                } else {
                    problem(400, "invalid-input")
                }
            }
            ("PUT" | "PATCH", _) if item.is_some() => match fault {
                Sub::UpdatesItem => Reply::json(200, json!({})),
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
        (Sub::AllowNamesPut, "FAIL", "Allow naming GET and DELETE"),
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
    for without in ["verb-subscriptions", "data-plane", "source-languages"] {
        let (srv, _, posts) = subscription_server(Sub::Conforming, without);
        let r = run(&srv, ID);
        assert_eq!(r.tag(ID), "SKIP", "without {without}: {}", r.dump());
        assert_eq!(*posts.lock().unwrap(), 0, "without {without}");
    }
}

// ---- REG/SCHEDULE-DUE-AT ----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Due {
    Conforming,
    FloorOfTen,
    FloorAboveTen,
    DueAfterFired,
    DueNotOneInterval,
    DueAsText,
    FiredAsFraction,
    OtherSchedule,
    OtherTarget,
}

#[derive(Default)]
struct Firing {
    live: bool,
    created: u32,
    reads: u32,
    input: String,
}

fn firing_input(fault: Due, target: &str, interval: u64) -> Value {
    let due = 1000 + interval;
    let mut input = json!({"event": "schedule", "schedule": "sched1", "target": target,
                           "firedAt": due + 2, "dueAt": due});
    match fault {
        Due::DueAfterFired => input["firedAt"] = json!(due - 1),
        Due::DueNotOneInterval => input["dueAt"] = json!(due + 1),
        Due::DueAsText => input["dueAt"] = json!(due.to_string()),
        Due::FiredAsFraction => input["firedAt"] = json!((due + 2) as f64),
        Due::OtherSchedule => input["schedule"] = json!("sched2"),
        Due::OtherTarget => input["target"] = json!("other:verb"),
        _ => {}
    }
    input
}

/// The schedule "fires" on creation; the object shows the input from its second read on.
fn schedule_server(fault: Due, without: &'static str) -> (stub::Stub, Arc<Mutex<Firing>>) {
    let firing: Arc<Mutex<Firing>> = Arc::default();
    let state = firing.clone();
    let doc = discovery(&["source-languages", "data-plane", "object-data-access", "schedules"], without);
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
                st.input = firing_input(fault, target, interval).to_string();
                st.live = true;
                st.created += 1;
                Reply::json(
                    201,
                    json!({"id": "sched1", "target": target, "createdAt": 1000,
                                        "intervalSeconds": interval}),
                )
            }
            ("DELETE", "/act/schedules/sched1") => {
                st.live = false;
                Reply::empty(204)
            }
            ("GET", p) if p.starts_with("/act/confdue") => {
                st.reads += 1;
                if st.created > 0 && st.reads > 1 {
                    Reply::json(200, json!({"first": st.input}))
                } else {
                    Reply::json(200, json!({}))
                }
            }
            ("PUT", _) => Reply::empty(201),
            _ => problem(404, "not-found"),
        }
    });
    (srv, firing)
}

#[test]
fn schedule_due_at_matrix() {
    const ID: &str = "REG/SCHEDULE-DUE-AT";
    let cases: &[(Due, &str, &str)] = &[
        (Due::Conforming, "PASS", ""),
        (Due::FloorOfTen, "PASS", ""),
        (Due::FloorAboveTen, "SKIP", "floor is above 10 s"),
        (Due::DueAfterFired, "FAIL", "later than firedAt"),
        (Due::DueNotOneInterval, "FAIL", "createdAt + intervalSeconds"),
        (Due::DueAsText, "FAIL", "dueAt must be an integer"),
        (Due::FiredAsFraction, "FAIL", "firedAt must be an integer"),
        (Due::OtherSchedule, "FAIL", "is not the schedule's id"),
        (Due::OtherTarget, "FAIL", "is not the schedule's target"),
    ];
    for (fault, want, needle) in cases {
        let (srv, firing) = schedule_server(*fault, "");
        let r = run(&srv, ID);
        assert_eq!(r.tag(ID), *want, "{fault:?}: {}", r.dump());
        assert!(r.detail(ID).contains(needle), "{fault:?}: detail lacks {needle:?}: {}", r.dump());
        assert!(!firing.lock().unwrap().live, "{fault:?}: the check left its schedule registered");
    }
}

#[test]
fn schedule_due_at_skips_without_what_it_needs() {
    const ID: &str = "REG/SCHEDULE-DUE-AT";
    for without in ["schedules", "data-plane", "object-data-access", "source-languages"] {
        let (srv, firing) = schedule_server(Due::Conforming, without);
        let r = run(&srv, ID);
        assert_eq!(r.tag(ID), "SKIP", "without {without}: {}", r.dump());
        assert_eq!(firing.lock().unwrap().created, 0, "without {without}");
    }
}
