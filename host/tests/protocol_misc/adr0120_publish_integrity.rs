//! restact#311 / ADR-0120 D1, D3, D4, D5 (tests first): a verb publishes only on topics it has authority
//! over, and every event it publishes says who published it.
//!
//! * D1: a verb may not publish `onCreate`, `onChange`, `onDelete` or `gap`.
//! * D3: the payload is empty or one JSON object, with no `$`-prefixed top-level member, and the host
//!   writes `"$publisher":{…}` as the object's first member without re-serializing the rest.
//! * D4: the stamp names the verb definition's route pattern (a verb event) or the host.
//! * D5: the stamp travels in the event data, so SSE frames, the worker round trip and the durable log
//!   carry it unchanged.
//!
//! Black-box over the real binary and the JS tier, on BOTH executor backends (in-process and
//! `RESTACT_ISOLATION=process`, whose captured events the parent republishes). Each refusal test has a
//! control in the same body that publishes successfully and is read back off the SSE stream, so a
//! broken harness cannot pass as a refusal.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --test protocol_misc -- adr0120_publish_integrity::`.

use crate::c7a_host;
use crate::private_tempdir;

use c7a_host::HostProc;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

/// One verb for every publish: the JSON body is `{t: topic, n: name, d: data}`.
const PUB: &str = r#"function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "published"; }"#;
const TOPIC: &str = "evt311/t";

#[derive(Debug, Clone)]
struct Frame {
    event: String,
    data: String,
}

/// A live SSE reader on a topic. Frames accumulate on a channel; `until` blocks (bounded) for one.
struct Sse {
    rx: Receiver<Option<Frame>>,
    seen: Vec<Frame>,
}

impl Sse {
    fn open(host: &HostProc, topic: &str) -> Sse {
        let r = http()
            .get(&format!("{}/act/{topic}", host.base))
            .header("Accept", "text/event-stream")
            .call()
            .unwrap_or_else(|e| panic!("subscribe {topic}: {e}\nhost stderr:\n{}", host.stderr_text()));
        assert_eq!(r.status().as_u16(), 200, "subscribe to {topic}");
        let (tx, rx) = channel::<Option<Frame>>();
        std::thread::spawn(move || {
            let mut event = String::new();
            let mut data: Vec<String> = Vec::new();
            for line in BufReader::new(r.into_body().into_reader()).lines() {
                let Ok(l) = line else { break };
                if l.is_empty() {
                    if !event.is_empty() || !data.is_empty() {
                        let f = Frame { event: std::mem::take(&mut event), data: data.join("\n") };
                        data.clear();
                        if tx.send(Some(f)).is_err() {
                            return;
                        }
                    }
                } else if let Some(v) = l.strip_prefix("event:") {
                    event = v.strip_prefix(' ').unwrap_or(v).to_string();
                } else if let Some(v) = l.strip_prefix("data:") {
                    data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
                }
            }
            let _ = tx.send(None);
        });
        Sse { rx, seen: Vec::new() }
    }

    /// Read until a frame named `name` has arrived (it is the last element of the result), 15 s bound.
    /// Everything seen so far, in order, is returned.
    fn until(&mut self, name: &str) -> Vec<Frame> {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            if self.seen.iter().any(|f| f.event == name) {
                return self.seen.clone();
            }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Some(f)) => self.seen.push(f),
                Ok(None) => panic!("the SSE stream ended before `{name}` arrived: {:?}", self.seen),
                Err(_) if Instant::now() > end => {
                    panic!("no `{name}` frame within 15 s (the stream is not live?): {:?}", self.seen)
                }
                Err(_) => {}
            }
        }
    }
}

fn start(isolation: bool, extra: &[(&str, &str)]) -> Option<HostProc> {
    let runner = c7a_host::require_js_runner()?;
    let runner = runner.to_string_lossy().into_owned();
    let mut env = vec![("RESTACT_JS_RUNNER_WASM", runner.as_str())];
    if isolation {
        env.push(("RESTACT_ISOLATION", "process"));
    }
    env.extend_from_slice(extra);
    Some(HostProc::start(&env))
}

fn deploy(host: &HostProc, route: &str, kind: &str, src: &str, extra: &[(&str, &str)]) -> u16 {
    let mut req = http()
        .post(&format!("{}/act/modules", host.base))
        .header("Content-Type", "text/javascript")
        .query("verb", route)
        .query("kind", kind)
        .query("lang", "text/javascript")
        .query("wall_ms", "30000");
    // A publisher holds `event` only when the deployment names it.
    if !extra.iter().any(|(k, _)| *k == "event") {
        req = req.query("event", "allow");
    }
    for (k, v) in extra {
        req = req.query(*k, *v);
    }
    c7a_host::status_of(req.send(src))
}

/// Create the topic object and deploy the shared publisher at `evt311:pub`.
fn setup(host: &HostProc) {
    assert_eq!(host.put(&format!("/act/{TOPIC}"), r#"{"k":"v"}"#), 201);
    assert_eq!(deploy(host, "evt311:pub", "action", PUB, &[]), 201);
}

/// Status and `restact_code` of a POST to `path` (a route under /act) with a raw body.
fn post_body(host: &HostProc, path: &str, body: &str) -> (u16, String) {
    match http().post(&format!("{}/act/{path}", host.base)).send(body) {
        Ok(mut r) => {
            let code = r.status().as_u16();
            let v: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap_or_default()).unwrap_or_default();
            (code, v["restact_code"].as_str().unwrap_or("").to_string())
        }
        Err(e) => panic!("request failed: {e}"),
    }
}

/// The Problem `detail` of a POST to `path` with a raw body (empty when the response has none).
fn detail_of(host: &HostProc, path: &str, body: &str) -> String {
    match http().post(&format!("{}/act/{path}", host.base)).send(body) {
        Ok(mut r) => {
            let v: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap_or_default()).unwrap_or_default();
            v["detail"].as_str().unwrap_or("").to_string()
        }
        Err(e) => panic!("request failed: {e}"),
    }
}

fn publish_via(host: &HostProc, route: &str, topic: &str, name: &str, data: &str) -> (u16, String) {
    let body = serde_json::json!({ "t": topic, "n": name, "d": data }).to_string();
    post_body(host, route, &body)
}

fn publish(host: &HostProc, name: &str, data: &str) -> (u16, String) {
    publish_via(host, "evt311:pub", TOPIC, name, data)
}

/// The `$publisher` member text a verb event must carry for the verb deployed at `route`.
fn verb_member(route: &str) -> String {
    format!(r#""$publisher":{{"kind":"verb","verb":{}}}"#, serde_json::to_string(route).unwrap())
}

macro_rules! both_backends {
    ($name:ident, $body:ident) => {
        #[test]
        fn $name() {
            crate::batch::each(&[false, true], |isolation| $body(isolation));
        }
    };
}

// ---- D1 + D3 order (tests 1, 2) -------------------------------------------------------------------

fn reserved_names(isolation: bool) {
    let Some(host) = start(isolation, &[]) else { return };
    setup(&host);
    // Positive controls: the plumbing reaches `event.publish`, and near-miss names are not reserved.
    assert_eq!(publish(&host, "OnChange", "{}"), (200, String::new()), "OnChange is not reserved");
    assert_eq!(publish(&host, "onEnter", "{}"), (200, String::new()), "onEnter is not reserved");
    for name in ["onCreate", "onChange", "onDelete", "gap"] {
        let (status, code) = publish(&host, name, "{}");
        assert_eq!(
            (status, code.as_str()),
            (403, "forbidden"),
            "{name} must be refused forbidden (isolation={isolation})"
        );
        // Step 5 (the reserved name) runs before step 6 (the data): a bad payload does not change the code.
        let (status, code) = publish(&host, name, "[]");
        assert_eq!((status, code.as_str()), (403, "forbidden"), "{name} with bad data: forbidden, not invalid-input");
    }
    assert_eq!(publish(&host, "done", "{}").0, 200);
    let frames = Sse::open(&host, TOPIC).until("done");
    for reserved in ["onCreate", "onChange", "onDelete", "gap"] {
        let n = frames.iter().filter(|f| f.event == reserved).count();
        // The only reserved-name frame on the topic is the host's own onCreate for the PUT that made it.
        assert_eq!(n, usize::from(reserved == "onCreate"), "no verb-published {reserved} frame may exist: {frames:?}");
    }
    for f in frames.iter().filter(|f| f.event == "OnChange" || f.event == "onEnter") {
        assert!(f.data.contains("\"$publisher\""), "the controls are stamped: {f:?}");
    }
}
both_backends!(reserved_names_refused, reserved_names);

fn refusal_order(isolation: bool) {
    let Some(host) = start(isolation, &[]) else { return };
    setup(&host);
    // A function publishing a reserved name gets `forbidden-side-effect` (step 2 precedes step 5).
    let fsrc = r#"function invoke(i){ publish("evt311/t", "onChange", "{}"); return "x"; }"#;
    assert_eq!(deploy(&host, "evt311:fpub", "function", fsrc, &[]), 201);
    match http().get(&format!("{}/act/evt311:fpub", host.base)).call() {
        Ok(mut r) => {
            let v: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap_or_default()).unwrap_or_default();
            assert_eq!((r.status().as_u16(), v["restact_code"].as_str().unwrap_or("")), (403, "forbidden-side-effect"));
        }
        Err(e) => panic!("request failed: {e}"),
    }
    // An action WITHOUT the event grant publishing a reserved name is refused at step 1.
    assert_eq!(deploy(&host, "evt311:nogrant", "action", PUB, &[("event", "deny")]), 201);
    let (status, code) = publish_via(&host, "evt311:nogrant", TOPIC, "onChange", "{}");
    assert_eq!((status, code.as_str()), (403, "forbidden"), "ungranted: forbidden from step 1");
    let body = serde_json::json!({ "t": TOPIC, "n": "onChange", "d": "{}" }).to_string();
    let detail = detail_of(&host, "evt311:nogrant", &body);
    assert!(detail.contains("not granted"), "step 1 (grant) precedes step 5 (reserved name): {detail:?}");
    let detail = detail_of(&host, "evt311:pub", &body);
    assert!(detail.contains("reserved for the server"), "a granted verb gets the reserved-name refusal: {detail:?}");
    // An unaddressable topic with a reserved name is `invalid-input` (step 3 precedes step 5).
    let (status, code) = publish_via(&host, "evt311:pub", "a//b", "onChange", "{}");
    assert_eq!((status, code.as_str()), (422, "invalid-input"), "unaddressable topic + reserved name");
    // A bad name with bad data is the name's refusal (step 4 precedes step 6).
    let (status, code) = publish(&host, "", "[]");
    assert_eq!((status, code.as_str()), (422, "invalid-input"));
    // Control: the granted action does publish.
    assert_eq!(publish(&host, "ctl", "{}").0, 200);
    Sse::open(&host, TOPIC).until("ctl");
}
both_backends!(refusal_order_pins, refusal_order);

// ---- kill switch (test 4) -------------------------------------------------------------------------

fn refusals_run_with_events_disabled(isolation: bool) {
    let Some(host) = start(isolation, &[("RESTACT_DISABLE_EVENTS", "1")]) else { return };
    setup(&host);
    // Control: a valid publish is a successful no-op while eventing is off.
    assert_eq!(publish(&host, "ctl", "{}").0, 200, "valid publish succeeds as a no-op");
    for (label, name, data, want) in [
        ("reserved name", "onChange", "{}", (403, "forbidden")),
        ("reserved gap", "gap", "{}", (403, "forbidden")),
        ("bad name", "a\nb", "{}", (422, "invalid-input")),
        ("array payload", "ok", "[]", (422, "invalid-input")),
        ("$-member payload", "ok", r#"{"$x":1}"#, (422, "invalid-input")),
    ] {
        let (status, code) = publish(&host, name, data);
        assert_eq!(
            (status, code.as_str()),
            want,
            "{label}: steps 4 to 6 run before the kill switch (isolation={isolation})"
        );
    }
}
both_backends!(refusals_survive_the_kill_switch, refusals_run_with_events_disabled);

// ---- payload and stamp (tests 5, 6, 11) -----------------------------------------------------------

fn payload_stamp(isolation: bool) {
    let Some(host) = start(isolation, &[]) else { return };
    setup(&host);
    let m = verb_member("evt311:pub");
    let accepted: Vec<(&str, String)> = vec![
        ("", format!("{{{m}}}")),
        ("{}", format!("{{{m}}}")),
        (" {}", format!(" {{{m}}}")),
        ("{ }", format!("{{{m} }}")),
        ("{\n}", format!("{{{m}\n}}")),
        (r#" {"a":1}"#, format!(r#" {{{m},"a":1}}"#)),
        // Byte preservation: member order and an integer above 2^53 survive (no serde round trip).
        (r#"{"z":1,"n":12345678901234567890,"a":2}"#, format!(r#"{{{m},"z":1,"n":12345678901234567890,"a":2}}"#)),
        // A `$` name below the top level is the publisher's own business.
        (r#"{"a":{"$publisher":1}}"#, format!(r#"{{{m},"a":{{"$publisher":1}}}}"#)),
    ];
    for (i, (data, _)) in accepted.iter().enumerate() {
        let (status, code) = publish(&host, &format!("ok{i}"), data);
        assert_eq!((status, code.as_str()), (200, ""), "payload {data:?} must publish (isolation={isolation})");
    }
    let refused =
        ["[]", "\"x\"", "1", "null", "hi", "{} x", r#"{"$publisher":1}"#, r#"{"$x":1}"#, r#"{"\u0024publisher":1}"#];
    for (i, data) in refused.iter().enumerate() {
        let (status, code) = publish(&host, &format!("bad{i}"), data);
        assert_eq!(
            (status, code.as_str()),
            (422, "invalid-input"),
            "payload {data:?} must be refused (isolation={isolation})"
        );
    }
    assert_eq!(publish(&host, "done", "{}").0, 200);
    let frames = Sse::open(&host, TOPIC).until("done");
    for (i, (data, want)) in accepted.iter().enumerate() {
        let f = frames
            .iter()
            .find(|f| f.event == format!("ok{i}"))
            .unwrap_or_else(|| panic!("ok{i} ({data:?}) missing: {frames:?}"));
        assert_eq!(&f.data, want, "stamped bytes for payload {data:?} (isolation={isolation})");
    }
    for i in 0..refused.len() {
        assert!(!frames.iter().any(|f| f.event == format!("bad{i}")), "a refused payload publishes nothing: bad{i}");
    }
}
both_backends!(payload_is_an_object_and_stamped_in_place, payload_stamp);

// ---- the stamp names the definition (test 7) ------------------------------------------------------

/// The `$publisher` of the frame named `name`, parsed, plus the raw data text.
fn stamp_of(frames: &[Frame], name: &str) -> (Value, String) {
    let f = frames.iter().find(|f| f.event == name).unwrap_or_else(|| panic!("no `{name}` frame: {frames:?}"));
    let v: Value =
        serde_json::from_str(&f.data).unwrap_or_else(|e| panic!("`{name}` data is not JSON ({e}): {:?}", f.data));
    (v["$publisher"].clone(), f.data.clone())
}

fn stamp_names_the_definition(isolation: bool) {
    let Some(host) = start(isolation, &[]) else { return };
    setup(&host);
    // A bound verb invoked on a concrete object stamps the route PATTERN, never the concrete route.
    assert_eq!(deploy(&host, "evt311b/{id}:notify", "action", PUB, &[]), 201);
    assert_eq!(publish_via(&host, "evt311b/42:notify", TOPIC, "bound", "{}").0, 200);
    // Composition: the callee stamps its own pattern, the caller its own.
    let inner = r#"function invoke(i){ publish("evt311/t", "inner", "{}"); return "ok"; }"#;
    let outer = r#"function invoke(i){ publish("evt311/t", "outer", "{}"); return compose("evt311c:inner", ""); }"#;
    assert_eq!(deploy(&host, "evt311c:inner", "action", inner, &[]), 201);
    assert_eq!(deploy(&host, "evt311c:outer", "action", outer, &[("calls", "evt311c:inner")]), 201);
    assert_eq!(post_body(&host, "evt311c:outer", "").0, 200);
    // runs_as=owner stamps the same shape.
    assert_eq!(deploy(&host, "evt311o:pub", "action", PUB, &[("runs_as", "owner"), ("exec", "public")]), 201);
    assert_eq!(publish_via(&host, "evt311o:pub", TOPIC, "owner", "{}").0, 200);
    // A pattern whose object path carries `"` and `\` stamps one escaped string, never a second `kind`.
    // The ADR's own example has colons in the object path; such a pattern deploys but is not routable
    // (the invoke path splits at the first colon), so the test uses a colon-free path carrying both characters.
    let q_obj = r#"q"u\o"#;
    let q_route = format!("{q_obj}:notify");
    assert_eq!(deploy(&host, &q_route, "action", PUB, &[]), 201);
    let enc: String = q_obj.bytes().map(|b| format!("%{b:02X}")).collect();
    assert_eq!(publish_via(&host, &format!("{enc}:notify"), TOPIC, "quoted", "{}").0, 200);
    assert_eq!(publish(&host, "done", "{}").0, 200);

    let frames = Sse::open(&host, TOPIC).until("done");
    let (s, _) = stamp_of(&frames, "bound");
    assert_eq!(s, serde_json::json!({"kind":"verb","verb":"evt311b/{id}:notify"}), "bound verb: the pattern");
    let (s, _) = stamp_of(&frames, "inner");
    assert_eq!(s, serde_json::json!({"kind":"verb","verb":"evt311c:inner"}), "composed callee: its own pattern");
    let (s, _) = stamp_of(&frames, "outer");
    assert_eq!(s, serde_json::json!({"kind":"verb","verb":"evt311c:outer"}), "composing caller: its own pattern");
    let (s, _) = stamp_of(&frames, "owner");
    assert_eq!(s, serde_json::json!({"kind":"verb","verb":"evt311o:pub"}), "runs_as=owner: same shape");
    {
        let (name, route) = ("quoted", q_route.as_str());
        let (s, raw) = stamp_of(&frames, name);
        assert_eq!(s["kind"], "verb", "{name}: must not read as the host: {raw}");
        assert_eq!(s["verb"], route, "{name}: the verb member is exactly the pattern: {raw}");
        assert_eq!(s.as_object().map(|o| o.len()), Some(2), "{name}: $publisher has exactly kind and verb: {raw}");
        assert_eq!(raw.matches("\"kind\"").count(), 1, "{name}: exactly one kind member in the text: {raw}");
    }
}
both_backends!(stamp_is_the_definitions_pattern, stamp_names_the_definition);

// ---- the host's own publishers (test 9) -----------------------------------------------------------

fn host_publishers(isolation: bool) {
    let Some(host) = start(isolation, &[]) else { return };
    // A lifecycle hook records its input, so the bus copy and the hook copy can be compared (D6).
    let rec = r#"function invoke(i){ obj.setAt("evt311rec/last", "in", i); return "ran"; }"#;
    assert_eq!(deploy(&host, "evt311h/{id}:onChange", "action", rec, &[("object", "allow")]), 201);
    assert_eq!(host.put("/act/evt311h/1", r#"{"k":"1"}"#), 201);
    let mut sse = Sse::open(&host, "evt311h/1");
    assert_eq!(host.put("/act/evt311h/1", r#"{"k":"2"}"#), 204);
    let frames = sse.until("onChange");
    let created = frames.iter().find(|f| f.event == "onCreate").expect("replayed onCreate");
    let changed = frames.iter().find(|f| f.event == "onChange").expect("live onChange");
    for (f, label) in [(created, "onCreate"), (changed, "onChange")] {
        let v: Value =
            serde_json::from_str(&f.data).unwrap_or_else(|e| panic!("{label} data is not JSON ({e}): {:?}", f.data));
        assert_eq!(v["$publisher"], serde_json::json!({"kind":"host"}), "{label} carries the host stamp: {}", f.data);
        assert_eq!(v["event"], label, "{label} keeps its existing members: {}", f.data);
        assert_eq!(v["object"], "evt311h/1", "{label} keeps its existing members: {}", f.data);
    }
    assert_eq!(c7a_host::status_of(http().delete(&format!("{}/act/evt311h/1", host.base)).call()), 204);
    let frames = sse.until("onDelete");
    let deleted = frames.iter().find(|f| f.event == "onDelete").unwrap();
    let v: Value = serde_json::from_str(&deleted.data)
        .unwrap_or_else(|e| panic!("onDelete data is not JSON ({e}): {:?}", deleted.data));
    assert_eq!(
        v["$publisher"],
        serde_json::json!({"kind":"host"}),
        "onDelete carries the host stamp: {}",
        deleted.data
    );

    // D6: the lifecycle hook fired by the same write receives NO `$publisher`: a hook is a verb anyone with
    // execute can call with any input, so the stamp there would be forgeable. Wait for the hook to have run.
    let end = Instant::now() + Duration::from_secs(15);
    let recorded = loop {
        let r = http().get(&format!("{}/act/evt311rec/last", host.base)).call();
        if let Ok(mut r) = r {
            if r.status().as_u16() == 200 {
                break r.body_mut().read_to_string().unwrap_or_default();
            }
        }
        assert!(Instant::now() < end, "the onChange hook never recorded its input; stderr:\n{}", host.stderr_text());
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(recorded.contains("onChange"), "the hook received the lifecycle payload: {recorded}");
    assert!(!recorded.contains("$publisher"), "the hook payload carries no stamp: {recorded}");
}
both_backends!(host_publishers_stamp_host_and_hooks_do_not, host_publishers);

// ---- durable log across a restart (test 12, filesystem store) -------------------------------------

fn durable_log_keeps_the_stamp(isolation: bool) {
    let Some(runner) = c7a_host::require_js_runner() else { return };
    let runner = runner.to_string_lossy().into_owned();
    let data = private_tempdir::private_tempdir();
    let mut env = vec![("RESTACT_JS_RUNNER_WASM", runner.as_str()), ("RESTACT_DURABLE_EVENTS", "1")];
    if isolation {
        env.push(("RESTACT_ISOLATION", "process"));
    }
    let payload = r#"{"z":1,"n":12345678901234567890}"#;
    let before = {
        let host = HostProc::start_in(data.path(), &env);
        setup(&host);
        assert_eq!(publish(&host, "kept", payload).0, 200);
        Sse::open(&host, TOPIC).until("kept")
    };
    let want = before.iter().find(|f| f.event == "kept").unwrap().data.clone();
    assert!(want.starts_with(&format!("{{{}", verb_member("evt311:pub"))), "stamped before the restart: {want}");
    let host = HostProc::start_in(data.path(), &env);
    let after = Sse::open(&host, TOPIC).until("kept");
    let got = after.iter().find(|f| f.event == "kept").unwrap().data.clone();
    assert_eq!(got, want, "the durable log round-trips the stamped bytes (isolation={isolation})");
}
both_backends!(durable_events_round_trip_the_stamp, durable_log_keeps_the_stamp);
