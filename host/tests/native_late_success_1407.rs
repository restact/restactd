//! restactd#1407: a native verb is judged at its wall like a guest. A handler that returns past its limit answers
//! `504` `timeout` and its buffered writes are dropped; a host call it starts after the limit is refused, so no
//! write, removal, event or child reaches the store or the bus.
//!
//! Black-box over the real binary with the demo native `late/{id}:act` (`RESTACT_DEMO_NATIVE=1`, a 500 ms wall,
//! sleeps `sleep_ms` then makes one effect), on both executor backends (in-process, `RESTACT_ISOLATION=process`)
//! and both consistency levels. Late cells sleep 1200 ms and controls sleep 0, and every late cell is paired with an
//! in-time control that lands the same effect, so a renamed route or a dead fixture fails instead of passing.
//! The unit-level legs (every NativeCtx call, a wasm root over a native child) are
//! `wasm_exec::native_wall_tests` and `wasm_exec::wall_effects_tests`.
//!
//! Run: `cargo test -p restactd --test native_late_success_1407`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/c7a_host.rs"]
mod c7a_host;

use c7a_host::HostProc;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

const LATE_MS: u64 = 1200;

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn start(isolation: bool, atomic: bool) -> HostProc {
    let mut env = vec![("RESTACT_DEMO_NATIVE", "1")];
    if isolation {
        env.push(("RESTACT_ISOLATION", "process"));
    }
    if atomic {
        env.push(("RESTACT_CONSISTENCY", "atomic-invocation"));
    }
    let h = HostProc::start(&env);
    for (p, body) in [
        ("late/1", r#"{"title":"old"}"#),
        ("late/m", r#"{"title":"old"}"#),
        ("latef/1", r#"{"title":"old","gone":"here"}"#),
    ] {
        assert_eq!(h.put(&format!("/v1/{p}"), body), 201, "seed {p}");
    }
    h
}

/// Status, `restact_code` and the JSON body of one request.
fn send(host: &HostProc, method: &str, path: &str, body: &str) -> (u16, String, Value) {
    let url = format!("{}{path}", host.base);
    let r = match method {
        "GET" => http().get(&url).call(),
        _ => http().post(&url).header("Content-Type", "application/json").send(body),
    };
    let mut r = r.unwrap_or_else(|e| panic!("{method} {path}: {e}\n{}", host.stderr_text()));
    let status = r.status().as_u16();
    let v: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap_or_default()).unwrap_or_default();
    let code = v["restact_code"].as_str().unwrap_or("").to_string();
    (status, code, v)
}

fn act(host: &HostProc, input: Value) -> (u16, String) {
    let (s, c, _) = send(host, "POST", "/v1/late/1:act", &input.to_string());
    (s, c)
}

fn prop(host: &HostProc, path: &str, key: &str) -> Option<String> {
    let (s, _, v) = send(host, "GET", &format!("/v1/{path}"), "");
    assert_eq!(s, 200, "GET {path}");
    v.get(key).and_then(|x| x.as_str()).map(str::to_string)
}

/// Overwrite an existing object (204: an update answers no content).
fn reset(host: &HostProc, path: &str, body: &str, t: &str) {
    let s = host.put(path, body);
    assert!(s == 200 || s == 204, "{t}: reset {path}: HTTP {s}");
}

fn late(op: &str) -> Value {
    json!({"op": op, "sleep_ms": LATE_MS})
}

fn in_time(op: &str) -> Value {
    json!({"op": op, "sleep_ms": 0})
}

fn assert_timeout(r: (u16, String), what: &str) {
    assert_eq!((r.0, r.1.as_str()), (504, "timeout"), "{what}");
}

#[derive(Debug, Clone)]
struct Frame {
    event: String,
}

struct Sse {
    rx: Receiver<Option<Frame>>,
    seen: Vec<Frame>,
}

impl Sse {
    fn open(host: &HostProc, topic: &str) -> Sse {
        let r = http()
            .get(&format!("{}/v1/{topic}", host.base))
            .header("Accept", "text/event-stream")
            .call()
            .unwrap_or_else(|e| panic!("subscribe {topic}: {e}"));
        assert_eq!(r.status().as_u16(), 200, "subscribe to {topic}");
        let (tx, rx) = channel::<Option<Frame>>();
        std::thread::spawn(move || {
            let mut event = String::new();
            for line in BufReader::new(r.into_body().into_reader()).lines() {
                let Ok(l) = line else { break };
                if l.is_empty() {
                    if !event.is_empty() && tx.send(Some(Frame { event: std::mem::take(&mut event) })).is_err() {
                        return;
                    }
                } else if let Some(v) = l.strip_prefix("event:") {
                    event = v.trim().to_string();
                }
            }
            let _ = tx.send(None);
        });
        Sse { rx, seen: Vec::new() }
    }

    /// Read until a frame named `name` has been seen (15 s bound); the number of `count` frames seen so far.
    fn until(&mut self, name: &str, count: &str) -> usize {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            if self.seen.iter().any(|f| f.event == name) {
                return self.seen.iter().filter(|f| f.event == count).count();
            }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Some(f)) => self.seen.push(f),
                Ok(None) => panic!("the SSE stream ended before `{name}`: {:?}", self.seen),
                Err(_) if Instant::now() > end => panic!("no `{name}` frame within 15 s: {:?}", self.seen),
                Err(_) => {}
            }
        }
    }
}

macro_rules! matrix {
    ($name:ident, $body:ident) => {
        mod $name {
            #[test]
            fn in_process_conditional() {
                super::$body(false, false);
            }
            #[test]
            fn in_process_atomic() {
                super::$body(false, true);
            }
            #[test]
            fn isolation_conditional() {
                super::$body(true, false);
            }
            #[test]
            fn isolation_atomic() {
                super::$body(true, true);
            }
        }
    };
}

fn tag(isolation: bool, atomic: bool) -> String {
    format!("isolation={isolation} atomic={atomic}")
}

fn late_bound_set(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    assert_eq!(act(&h, in_time("set")).0, 200, "{t}: control");
    assert_eq!(prop(&h, "late/1", "title").as_deref(), Some("v"), "{t}: the in-time write must land");
    reset(&h, "/v1/late/1", r#"{"title":"old"}"#, &t);
    assert_timeout(act(&h, late("set")), &t);
    assert_eq!(prop(&h, "late/1", "title").as_deref(), Some("old"), "{t}: a late success committed its buffered write");
}
matrix!(late_bound_set_is_504_and_unchanged, late_bound_set);

fn late_set_at(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    assert_eq!(act(&h, in_time("set_at")).0, 200, "{t}: control");
    assert_eq!(prop(&h, "latef/1", "title").as_deref(), Some("v"), "{t}: the in-time write must land");
    reset(&h, "/v1/latef/1", r#"{"title":"old","gone":"here"}"#, &t);
    assert_timeout(act(&h, late("set_at")), &t);
    assert_eq!(prop(&h, "latef/1", "title").as_deref(), Some("old"), "{t}: a write started after the wall landed");
}
matrix!(late_foreign_set_at_is_504_and_lands_nothing, late_set_at);

fn late_remove_at(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    // The late call goes first: the control removes the member for good.
    assert_timeout(act(&h, late("remove_at")), &t);
    assert_eq!(prop(&h, "latef/1", "gone").as_deref(), Some("here"), "{t}: a removal started after the wall took effect");
    assert_eq!(act(&h, in_time("remove_at")).0, 200, "{t}: control");
    assert_eq!(prop(&h, "latef/1", "gone"), None, "{t}: the in-time removal must land");
}
matrix!(late_remove_at_is_504_and_removes_nothing, late_remove_at);

fn late_publish(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    let mut sse = Sse::open(&h, "latef/1");
    assert_eq!(act(&h, in_time("publish")).0, 200, "{t}: control");
    assert_eq!(sse.until("ping", "ping"), 1, "{t}: the in-time publish must reach the stream");
    assert_timeout(act(&h, late("publish")), &t);
    // A later write is the barrier: any event the late call published precedes its onChange.
    reset(&h, "/v1/latef/1", r#"{"title":"barrier","gone":"here"}"#, &t);
    assert_eq!(sse.until("onChange", "ping"), 1, "{t}: a publish started after the wall reached the bus");
}
matrix!(late_publish_is_504_and_emits_no_event, late_publish);

fn late_compose_swallowed(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    assert_eq!(act(&h, in_time("compose")).0, 200, "{t}: control");
    assert_eq!(prop(&h, "late/m", "marker").as_deref(), Some("child"), "{t}: the in-time child must run");
    // A PUT merges, so a null member is what clears the control's marker.
    reset(&h, "/v1/late/m", r#"{"title":"old","marker":null}"#, &t);
    let mut input = late("compose");
    input["swallow"] = json!(true);
    assert_timeout(act(&h, input), &t);
    assert_eq!(prop(&h, "late/m", "marker"), None, "{t}: a child started after the wall ran");
}
matrix!(late_compose_with_swallowed_timeout_is_504, late_compose_swallowed);

fn swallowed_refusal(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    let mut input = late("set_at");
    input["swallow"] = json!(true);
    assert_timeout(act(&h, input), &t);
    assert_eq!(prop(&h, "latef/1", "title").as_deref(), Some("old"), "{t}: a write started after the wall landed");
}
matrix!(swallowed_refusal_is_still_504, swallowed_refusal);

fn late_error_is_a_timeout(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    // The same error inside the wall keeps its code, so the late cell cannot pass on a handler that always fails.
    let mut ctl = in_time("none");
    ctl["err"] = json!(true);
    let (s, code) = act(&h, ctl);
    assert_eq!(code, "invalid-input", "{t}: control: an in-time error keeps its code (HTTP {s})");
    let mut input = late("none");
    input["err"] = json!(true);
    assert_timeout(act(&h, input), &t);
}
matrix!(late_error_without_refusal_is_504, late_error_is_a_timeout);

fn in_time_foreign_write_then_late_return(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    assert_timeout(act(&h, json!({"op": "set_at", "when": "before", "sleep_ms": LATE_MS})), &t);
    let want = if atomic { "old" } else { "v" };
    assert_eq!(prop(&h, "latef/1", "title").as_deref(), Some(want), "{t}: the foreign write's fate is the consistency level's");
}
matrix!(in_time_foreign_write_before_a_late_return, in_time_foreign_write_then_late_return);

fn error_after_swallowed_refusal(isolation: bool, atomic: bool) {
    let t = tag(isolation, atomic);
    let h = start(isolation, atomic);
    let mut input = late("set_at");
    input["swallow"] = json!(true);
    input["err"] = json!(true);
    assert_timeout(act(&h, input), &t);
    assert_eq!(prop(&h, "latef/1", "title").as_deref(), Some("old"), "{t}: a write started after the wall landed");
}
matrix!(own_error_after_a_swallowed_refusal_is_504, error_after_swallowed_refusal);
