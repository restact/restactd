//! `publish-ephemeral` under process isolation (ADR-0233 D9): a worker hands the event to the server with the
//! run's other events, and the server repeats the checks before it sends. Absence is shown by a later event of the
//! same receiver, which the run that publishes it also proves to be open.
//!
//! On the wire the mark is a sixth member of the captured event's array, `true` for an ephemeral one; `handed` is
//! the one place that says so.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::events::{EphemeralReceiver, MAX_TOPIC_BYTES, RESERVED_EVENT_NAMES};

const CAP: usize = 4096;

/// `publish-ephemeral` of `{"m": mark}` under the name `typing`.
fn signal(topic: &str, mark: &str) -> Value {
    json!({"op": "publish-ephemeral", "topic": topic, "name": "typing", "data": json!({"m": mark}).to_string()})
}

/// One event as a worker hands it over, marked ephemeral.
fn handed(topic: &str, name: &str, data: &str, by_verb: bool) -> Value {
    json!([topic, name, data, by_verb, null, true])
}

fn kept_event(topic: &str, name: &str) -> Value {
    json!([topic, name, "{}", true])
}

fn marked(m: &str) -> String {
    json!({"$publisher": {"kind": "verb"}, "m": m}).to_string()
}

/// JSON data of exactly `bytes` bytes that carries `mark`.
fn sized(mark: &str, bytes: usize) -> String {
    let empty = json!({"m": mark, "p": ""}).to_string().len();
    let data = json!({"m": mark, "p": "x".repeat(bytes - empty)}).to_string();
    assert_eq!(data.len(), bytes);
    data
}

/// The marks of the events `rx` has not read yet.
fn marks(rx: &mut EphemeralReceiver) -> Vec<String> {
    std::iter::from_fn(|| rx.try_recv())
        .map(|ev| serde_json::from_str::<Value>(&ev.data).unwrap()["m"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// Every name held for replay on `topic`.
fn kept(r: &Rig, topic: &str) -> Vec<String> {
    r.bus.subscribe(topic, 0).0.into_iter().map(|e| e.name).collect()
}

/// Run `route` as a plain call and give its text.
fn call(r: &Rig, route: &str, caller: &str, ops: &[Value]) -> String {
    let out = r.exec.invoke(route, None, &who(caller), serde_json::to_vec(ops).unwrap());
    String::from_utf8(out.unwrap_or_else(|e| panic!("[{:?}] {route} itself runs: {e:?}", r.be))).unwrap()
}

fn policy(r: &Rig, topic: &str, policy: Value) {
    let mut a = Attrs::new();
    a.insert("$policy".into(), json!(policy.to_string()));
    r.exec.object_put(topic, &who("alice"), a, None).expect("a policy by the owner");
}

// ---- a real worker ------------------------------------------------------------------------------------------

/// What a worker publishes reaches the streams that are open on the topic, once each and in the order of the calls,
/// with the publisher the host added. No ring keeps it, no kept-event stream, registration tap or later stream gets it.
#[test]
fn a_workers_ephemeral_events_reach_the_open_streams_and_are_not_kept() {
    for http in [None, Some(decl())] {
        let what = if http.is_some() { "an HTTP verb" } else { "a plain action" };
        let r = Rig::new(Be::Proc, "conditional");
        let w = world(&r, http, &[]);
        let (mut one, mut two) = (r.bus.subscribe_ephemeral(&w.topic), r.bus.subscribe_ephemeral(&w.topic));
        let (_, mut live) = r.bus.subscribe(&w.topic, 0);
        let mut tap = r.bus.tap_subscribe();
        let out = say(&r, &w, &[signal(&w.topic, "E1"), publish(&w.topic, "note"), signal(&w.topic, "E2")]);
        assert_eq!(out, "", "{what}: every op was accepted");
        assert_eq!(r.events(&w.topic), ["note"], "{what}: control: the run's kept event arrives");

        let first = one.try_recv().unwrap_or_else(|| panic!("{what}: the worker's ephemeral event was not delivered"));
        let data: Value = serde_json::from_str(&first.data).unwrap();
        assert_eq!((first.name.as_str(), &data["m"]), ("typing", &json!("E1")), "{what}");
        assert_eq!(data["$publisher"], json!({"kind": "verb", "verb": w.route}), "{what}");
        assert_eq!(marks(&mut one), ["E2"], "{what}: once each, in the order of the calls");
        assert_eq!(marks(&mut two), ["E1", "E2"], "{what}: each stream gets its own");

        assert!(!kept(&r, &w.topic).contains(&"typing".to_string()), "{what}: it is held for replay");
        let live: Vec<String> = std::iter::from_fn(|| live.try_recv().ok()).map(|e| e.name).collect();
        assert_eq!(live, ["note"], "{what}: a stream that did not ask");
        let tapped: Vec<String> = std::iter::from_fn(|| tap.try_recv().ok()).map(|e| e.name).collect();
        assert_eq!(tapped, ["note"], "{what}: what the verb subscriptions are fed from");
        let mut late = r.bus.subscribe_ephemeral(&w.topic);
        say(&r, &w, &[signal(&w.topic, "E3")]);
        assert_eq!(marks(&mut late), ["E3"], "{what}: a stream opened later");
    }
}

/// Run the world's verb whichever kind it is, and give its text.
fn say(r: &Rig, w: &W, ops: &[Value]) -> String {
    text(&r.http(&w.route, ops, "POST").expect("the verb runs"))
}

/// The worker refuses what the in-process executor refuses, with the same answer, and the event goes nowhere.
#[test]
fn a_worker_refuses_what_the_in_process_executor_refuses() {
    let answers = backends().map(|be| {
        let r = Rig::new(be, "conditional");
        let t = "ephref/x";
        let (open, closed, route, peek) =
            (format!("{t}/open"), format!("{t}/closed"), format!("{t}/main:run"), format!("{t}/main:peek"));
        r.seed(&format!("{t}/main"), Some("v0"));
        r.seed(&open, None);
        policy(&r, &closed, json!({"read": ["public"], "write": ["owner"], "publish": ["sub:carol"]}));
        r.put(&route, "action", None, &[]);
        r.put(&peek, "function", None, &[]);
        let mut streams = [r.bus.subscribe_ephemeral(&open), r.bus.subscribe_ephemeral(&closed)];
        let op = |topic: &str, name: &str, data: &str| {
            json!({"op": "publish-ephemeral", "topic": topic, "name": name, "data": data})
        };
        let big = json!({"m": "x".repeat(CAP)}).to_string();
        let rows = [
            ("a function", &peek, op(&open, "typing", "{}"), "forbidden-side-effect"),
            ("the publish list", &route, op(&closed, "typing", "{}"), "forbidden"),
            ("a reserved name", &route, op(&open, "onChange", "{}"), "forbidden"),
            ("no name", &route, op(&open, "", "{}"), "invalid-input"),
            ("a reserved topic", &route, op("@host/x", "typing", "{}"), "invalid-input"),
            ("data over the cap", &route, op(&open, "typing", &big), "payload-too-large"),
        ];
        let answers: Vec<String> = rows
            .iter()
            .map(|(what, route, op, code)| {
                let said = call(&r, route, "alice", std::slice::from_ref(op));
                assert!(said.starts_with(&format!("ERR:{code}:")), "[{be:?}] {what}: {said}");
                said
            })
            .collect();
        policy(&r, &closed, json!({"read": ["public"], "write": ["owner"], "publish": ["owner"]}));
        for (s, topic) in streams.iter_mut().zip([&open, &closed]) {
            assert_eq!(call(&r, &route, "alice", &[signal(topic, "AFTER")]), "", "[{be:?}]");
            assert_eq!(marks(s), ["AFTER"], "[{be:?}] {topic}: only the accepted event arrives");
        }
        answers
    });
    assert_eq!(answers[0], answers[1], "the two executors answer alike");
}

/// A list admits a publish by more than the caller's own name: by the owner a verb runs as, and by the code's
/// writer. The server's second check of the list does not drop what the worker rightly let through.
#[test]
fn an_event_the_list_admits_by_owner_or_code_survives_the_second_check() {
    let r = Rig::new(Be::Proc, "conditional");
    let t = format!("iso{}", NEXT.fetch_add(1, Ordering::SeqCst));
    let (bobs, code) = (format!("{t}/bobs"), format!("{t}/code"));
    policy(&r, &bobs, json!({"read": ["public"], "write": ["owner"], "publish": ["sub:bob"]}));
    policy(&r, &code, json!({"read": ["public"], "write": ["owner"], "publish": ["code:owner"]}));
    let put = |verb: &str, extra: Value| {
        let route = format!("{t}/main:{verb}");
        r.put_record(&route, "action", &r.sha, &ALL_IMPORTS, None, &[], extra);
        route
    };
    r.seed(&format!("{t}/main"), Some("v0"));
    let anyone = json!(["public"]);
    let as_bob = put("asbob", json!({"owner": "bob", "runs_as_owner": true, "execute": anyone}));
    let by_code = put(
        "bycode",
        json!({"owner": "alice", "code_written_by": "alice", "code_full_authority": true, "execute": anyone}),
    );
    let plain = put("plain", json!({"owner": "carol", "execute": anyone}));
    for (what, topic, route) in [("runs as the owner", &bobs, &as_bob), ("the code's writer", &code, &by_code)] {
        let mut rx = r.bus.subscribe_ephemeral(topic);
        let refused = call(&r, &plain, "dave", &[signal(topic, "NO")]);
        assert!(refused.starts_with("ERR:forbidden:"), "{what}: control: the list refuses the caller: {refused}");
        assert_eq!(call(&r, route, "dave", &[signal(topic, "YES")]), "", "{what}: the worker lets it through");
        assert_eq!(marks(&mut rx), ["YES"], "{what}");
    }
}

/// An HTTP verb's event is dropped with its writes, by a status, a trap or an error return, and sent when they commit.
#[test]
fn a_workers_ephemeral_event_goes_with_the_http_verbs_commit() {
    let r = Rig::new(Be::Proc, "conditional");
    for (what, tail) in [
        ("400", status(400)),
        ("409", status(409)),
        ("trap", json!({"op": "trap"})),
        ("error", json!({"op": "fail", "code": "invalid-input", "message": "no"})),
    ] {
        let w = world(&r, Some(decl()), &[]);
        let mut rx = r.bus.subscribe_ephemeral(&w.topic);
        if let Ok(o) = r.http(&w.route, &[set_at(&w.foreign, "v2"), signal(&w.topic, "DROPPED"), tail], "POST") {
            assert_eq!(text(&o), "", "{what}: every op was accepted");
        }
        assert_eq!(r.value(&w.foreign).as_deref(), Some("v0"), "{what}: the write is dropped");
        let sent = [set_at(&w.foreign, "v3"), signal(&w.topic, "SENT"), status(201)];
        assert_eq!(r.http(&w.route, &sent, "POST").expect("runs").status, 201, "{what}");
        assert_eq!(r.value(&w.foreign).as_deref(), Some("v3"), "{what}: control: the next write commits");
        assert_eq!(marks(&mut rx), ["SENT"], "{what}: only the event of the run that committed");
    }
}

fn recreate(r: &Rig, topic: &str) {
    r.exec.object_delete(topic, &who("alice"), false, None).expect("delete by the owner");
    r.seed(topic, None);
}

/// A change of who may read the topic, or its deletion, that lands after the server reserved the run's number and
/// before the worker starts: the event is dropped and no gap says so. A topic that did not change keeps its event, and
/// a run that starts after the change delivers.
#[test]
fn a_workers_ephemeral_event_is_dropped_across_a_policy_change_or_a_deletion() {
    for http in [false, true] {
        let changes: [(&str, fn(&Rig, &str)); 2] = [("$policy", policy_change), ("deletion", recreate)];
        for (change, apply) in changes {
            let what = format!("{change}, http {http}");
            let r = Rig::held(Be::Proc, "conditional");
            let w = world(&r, http.then(decl), &[]);
            let other = format!("{}-o", w.topic);
            r.seed(&other, None);
            let (mut changed, mut same) = (r.bus.subscribe_ephemeral(&w.topic), r.bus.subscribe_ephemeral(&other));
            let (_, mut live) = r.bus.subscribe(&w.topic, 0);
            let hold = r.hold.clone().unwrap();
            let (exec, route) = (r.exec.clone(), w.route.clone());
            let ops = serde_json::to_vec(&[signal(&w.topic, "ACROSS"), signal(&other, "SAME")]).unwrap();
            let run = std::thread::spawn(move || exec.invoke_http(&route, None, &who("alice"), ops, entry("POST")));
            hold.wait_started();
            apply(&r, &w.topic);
            hold.release();
            assert_eq!(text(&run.join().unwrap().expect("runs")), "", "{what}: the worker accepted both");
            assert_eq!(marks(&mut same), ["SAME"], "{what}: control: a topic that did not change");
            assert_eq!(say(&r, &w, &[signal(&w.topic, "AFTER")]), "", "{what}");
            assert_eq!(marks(&mut changed), ["AFTER"], "{what}: the event of the run that the change cut across");
            let live: Vec<String> = std::iter::from_fn(|| live.try_recv().ok()).map(|e| e.name).collect();
            assert!(!live.iter().any(|n| n == "gap" || n == "typing"), "{what}: no gap says so: {live:?}");
        }
    }
}

// ---- a worker that lies ---------------------------------------------------------------------------------------

/// A stub worker's world: the reply is written once the topic is known.
fn lying(http: Value, events: impl FnOnce(&Rig, &W) -> Vec<Value>) -> (Rig, W) {
    let r = Rig::stubbed(&json!({}));
    let w = world(&r, Some(decl()), &[]);
    let reply = forged(http, json!({"events": events(&r, &w)}));
    let framed = crate::frames::reply_frame(reply.to_string().as_bytes());
    std::fs::write(r.dir.path().join("reply.json"), framed).unwrap();
    (r, w)
}

fn answer(status: u16) -> Value {
    json!({"status": status, "headers": [], "content_type": null})
}

/// One hand-over that the server has to refuse: the topic it names, built on the world's own.
struct Lie {
    what: &'static str,
    topic: fn(&W) -> String,
    name: String,
    data: String,
    by_verb: bool,
}

/// What the worker's own checks would have refused is dropped by the server, and so is an event of the host's that
/// carries the mark. The good event behind it in the same reply is sent, and nothing of the lie is kept.
#[test]
fn the_server_drops_an_ephemeral_event_that_the_worker_had_to_refuse() {
    let own: fn(&W) -> String = |w| w.topic.clone();
    let row = |what| Lie { what, topic: own, name: "typing".into(), data: marked("LIE"), by_verb: true };
    let mut rows = vec![
        Lie { data: sized("LIE", CAP + 1), ..row("one byte over the cap") },
        Lie { name: String::new(), ..row("no name") },
        Lie { name: "n".repeat(129), ..row("a long name") },
        Lie { name: "a\nb".into(), ..row("a name with a control character") },
        Lie { topic: |w| format!("{}/{}", w.topic, "t".repeat(MAX_TOPIC_BYTES)), ..row("a long topic") },
        Lie { topic: |_| "@host/x".into(), ..row("a reserved topic") },
        Lie { topic: |_| String::new(), ..row("no topic") },
        Lie { topic: |w| format!("{}-closed", w.topic), ..row("a topic whose list admits nobody here") },
        Lie { by_verb: false, ..row("an event of the host's") },
        Lie { by_verb: false, name: "onCreate".into(), ..row("the host's onCreate") },
        Lie { by_verb: false, name: "onChange".into(), ..row("the host's onChange") },
    ];
    rows.extend(RESERVED_EVENT_NAMES.map(|n| Lie { name: n.into(), ..row("a reserved name") }));
    for l in &rows {
        let what = format!("{} ({:?})", l.what, l.name);
        let (r, w) = lying(answer(200), |_, w| {
            vec![handed(&(l.topic)(w), &l.name, &l.data, l.by_verb), handed(&w.topic, "typing", &marked("GOOD"), true)]
        });
        let topic = (l.topic)(&w);
        policy(
            &r,
            &format!("{}-closed", w.topic),
            json!({"read": ["public"], "write": ["owner"], "publish": ["sub:nobody"]}),
        );
        let before = (kept(&r, &topic), kept(&r, &w.topic));
        let (mut lie, mut good) = (r.bus.subscribe_ephemeral(&topic), r.bus.subscribe_ephemeral(&w.topic));
        r.http(&w.route, &[body("x")], "POST").unwrap_or_else(|e| panic!("{what}: the reply is read: {e:?}"));
        assert_eq!(marks(&mut good), ["GOOD"], "{what}: only the good event is sent");
        assert!(!marks(&mut lie).contains(&"LIE".to_string()), "{what}: sent on the topic it names");
        assert_eq!((kept(&r, &topic), kept(&r, &w.topic)), before, "{what}: nothing of it is kept");
    }
}

/// The largest data is sent, so the server's own limit is the worker's.
#[test]
fn the_server_sends_an_ephemeral_event_of_exactly_the_cap() {
    let (r, w) = lying(answer(200), |_, w| vec![handed(&w.topic, "typing", &sized("EDGE", CAP), true)]);
    let mut rx = r.bus.subscribe_ephemeral(&w.topic);
    r.http(&w.route, &[body("x")], "POST").expect("runs");
    assert_eq!(marks(&mut rx), ["EDGE"]);
}

/// An `onDelete` with the mark still sets the deletion boundary, and it is not sent as an ephemeral event.
#[test]
fn a_mark_on_the_hosts_on_delete_neither_hides_the_deletion_nor_sends_it() {
    let (r, w) = lying(answer(200), |_, w| {
        vec![handed(&w.topic, "onDelete", &marked("LIE"), false), handed(&w.foreign, "typing", &marked("GOOD"), true)]
    });
    let (mut lie, mut good) = (r.bus.subscribe_ephemeral(&w.topic), r.bus.subscribe_ephemeral(&w.foreign));
    r.http(&w.route, &[body("x")], "POST").expect("runs");
    assert_eq!(marks(&mut good), ["GOOD"], "control: the rest of the reply is read");
    assert!(marks(&mut lie).is_empty(), "the host's onDelete was sent as an ephemeral event");
    assert!(kept(&r, &w.topic).contains(&"onDelete".to_string()), "the boundary is recorded");
}

/// Ephemeral bytes count toward what one reply may publish: behind too many of them a kept event is dropped too.
#[test]
fn ephemeral_bytes_count_toward_what_one_reply_may_publish() {
    for (over, sent) in [(false, true), (true, false)] {
        let (r, w) = lying(answer(200), |_, w| {
            let each = w.topic.len() + "typing".len() + CAP;
            let fits = crate::events::ring_max_bytes() / each;
            let n = if over { fits } else { fits - 2 };
            let fill = handed(&w.topic, "typing", &sized("FILL", CAP), true);
            let mut events = vec![fill; n];
            // After `fits` fillers less than one filler is left, and this event is larger than one.
            events.push(json!([w.foreign, "note", sized("LAST", CAP + 64), true]));
            events
        });
        r.http(&w.route, &[body("x")], "POST").expect("runs");
        assert_eq!(r.events(&w.foreign) == ["note"], sent, "over the total: {over}");
    }
}

/// An answer of 400 or more, or one the server refuses, sends none of the worker's ephemeral events.
#[test]
fn a_refused_or_failed_answer_sends_no_ephemeral_event() {
    let cookie = json!({"status": 200, "headers": [["set-cookie", "a=b"]], "content_type": null});
    for (what, http, sent) in
        [("201", answer(201), true), ("409", answer(409), false), ("a refused answer", cookie, false)]
    {
        let (r, w) =
            lying(http, |_, w| vec![handed(&w.topic, "typing", &marked("E1"), true), kept_event(&w.topic, "note")]);
        let mut rx = r.bus.subscribe_ephemeral(&w.topic);
        let _ = r.http(&w.route, &[body("x")], "POST");
        assert_eq!(!r.events(&w.topic).is_empty(), sent, "{what}: control: the kept event");
        r.bus.publish_ephemeral(&w.topic, "typing", &marked("AFTER"), None);
        let want: &[&str] = if sent { &["E1", "AFTER"] } else { &["AFTER"] };
        assert_eq!(marks(&mut rx), want, "{what}");
    }
}
