//! A limit declared while a call holds a larger value fails the call at its commit (ADR-0238 D7).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::{action_spec, answers, deploy_declarer, fixture, keep, request, row, shared_key, traces, LEVELS};
use crate::tests::grants_tests::backends;
use crate::tests::running_read_rules_tests::{assert_still_parked, Cfg, Fx, MEMBER};
use crate::wasm_exec::NativeCtx;

#[derive(Clone, Copy, Debug)]
enum Held {
    Bound,
    Shared,
    Foreign,
}

#[derive(Clone, Copy, PartialEq)]
enum Change {
    Nothing,
    /// An existing refusal at commit, which shows that the setup holds the write.
    WriteList,
    Limit,
}

async fn declare(fx: &Fx, scope: &str, change: Change) {
    let write = if change == Change::WriteList { "sub:nobody" } else { "public" };
    let mut decl = json!({ "name": MEMBER, "scope": scope, "acl": { "read": ["public"], "write": [write] } });
    if change == Change::Limit {
        decl["maxBytes"] = json!(4);
    }
    let body = json!({ "dataProperties": [decl] }).to_string();
    let (status, answer) = fx.send("PUT", &format!("{}/props", keep(fx)), "application/json", &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "the declaration is accepted: {answer}");
}

async fn held_writes(change: Change) {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            for held in [Held::Bound, Held::Shared, Held::Foreign] {
                // At the conditional level a write of another object is stored at the call, so none is held.
                if matches!(held, Held::Foreign) && !atomic {
                    continue;
                }
                let n = format!("[{}] atomic={atomic} {held:?}", b.name);
                let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                let p = format!("{}/p", fx.root);
                fx.put(&p, json!({ "x": "1" })).await;
                let scope = if matches!(held, Held::Shared) { "shared" } else { "instance" };
                deploy_declarer(&fx.exec, &keep(&fx));
                declare(&fx, scope, Change::Nothing).await;
                // The limit is accepted before the call, so a host without the member fails here.
                if change == Change::Limit {
                    declare(&fx, scope, Change::Limit).await;
                    declare(&fx, scope, Change::Nothing).await;
                }
                let hooks = Arc::new(AtomicUsize::new(0));
                let count = hooks.clone();
                fx.exec.register_native_verb(
                    &format!("{}/{{id}}:onChange", fx.root),
                    action_spec(Vec::new()),
                    Arc::new(move |_: &mut NativeCtx| {
                        count.fetch_add(1, Ordering::SeqCst);
                        Ok(Vec::new())
                    }),
                );
                let write = match held {
                    Held::Foreign => format!("setat {p} {MEMBER} abcde"),
                    _ => format!("set {MEMBER} abcde"),
                };
                let ops = format!("set note n\n{write}\n{}", fx.hold());
                let state = |fx: &Fx| (row(fx, &fx.o()), row(fx, &p), row(fx, &shared_key(fx)), traces(fx, &hooks));
                let before = state(&fx);

                let park = fx.fault.park_next_get_attrs(&fx.gate());
                let call = request(&fx.st, "POST", format!("/act/{}:w", fx.o()), ops, None);
                assert!(park.wait_reached(Duration::from_secs(60)), "{n}: the gate read never came");
                let since = Instant::now();
                declare(&fx, scope, change).await;
                assert_still_parked(since);
                park.release();
                let (status, body) = call.join().expect("call");
                assert_eq!(answers(&seen), ["ok", "ok", "ok"], "{n}: the writes were made before the change");
                let code = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| v["restact_code"].as_str().map(String::from))
                    .unwrap_or_default();
                let after = state(&fx);
                let (want_status, want_code) = match change {
                    Change::Nothing => {
                        assert!(after.3 .0 > before.3 .0 && after.3 .1 > before.3 .1, "{n}: an event and a hook");
                        assert!(after != before, "{n}: the writes are stored");
                        (200, "")
                    }
                    Change::WriteList => (403, "forbidden"),
                    Change::Limit => (413, "object-too-large"),
                };
                if (status.as_u16(), code.as_str()) != (want_status, want_code) {
                    wrong.push(format!("{n}: {status} {code}"));
                }
                if change != Change::Nothing && after != before {
                    wrong.push(format!("{n}: something of the call is stored, sent or run"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_declared_during_a_call_fails_it_at_the_commit() {
    held_writes(Change::Limit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn control_the_held_writes_commit_when_nothing_changes() {
    held_writes(Change::Nothing).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn control_a_write_list_declared_during_a_call_fails_it_at_the_commit() {
    held_writes(Change::WriteList).await;
}

// ---- the events of the call ----

const KEPT: &str = "said";
const EPHEMERAL: &str = "typing";

/// A call at the `atomic-invocation` level writes MEMBER, goes on whatever the answer is, and publishes an event of
/// each kind. `before` is declared before the call and `during` while it runs.
async fn events_of_a_call(before: Change, during: Change, want: (u16, &str), heard: bool) {
    for b in backends() {
        let n = format!("[{}]", b.name);
        let (fx, _) = fixture(b.store.clone(), Cfg { atomic: true, ..Cfg::default() }).await;
        deploy_declarer(&fx.exec, &keep(&fx));
        declare(&fx, "instance", before).await;
        let (o, gate) = (fx.o(), fx.gate());
        let mut spec = action_spec(Vec::new());
        spec.granted_event = true;
        let set = Arc::new(Mutex::new(None));
        let (said, topic) = (set.clone(), o.clone());
        fx.exec.register_native_verb(
            &format!("{}/{{id}}:say", fx.root),
            spec,
            Arc::new(move |ctx: &mut NativeCtx| {
                let wrote = ctx.set(MEMBER, "abcde").err().map_or_else(|| "ok".to_string(), |e| e.code);
                ctx.publish(&topic, KEPT, "{}")?;
                ctx.publish_ephemeral(&topic, EPHEMERAL, "{}")?;
                *said.lock().expect("answer") = Some(wrote);
                ctx.get_at(&gate, "x")?;
                Ok(Vec::new())
            }),
        );
        let bus = fx.exec.event_bus();
        let mut stream = bus.subscribe_ephemeral(&o);

        let park = fx.fault.park_next_get_attrs(&fx.gate());
        let call = request(&fx.st, "POST", format!("/act/{o}:say"), String::new(), None);
        assert!(park.wait_reached(Duration::from_secs(60)), "{n}: the gate read never came");
        let since = Instant::now();
        if during != Change::Nothing {
            declare(&fx, "instance", during).await;
        }
        assert_still_parked(since);
        park.release();
        let (status, body) = call.join().expect("call");
        let wrote = set.lock().expect("answer").clone();
        let refused_at_the_call = before == Change::Limit;
        let answer = if refused_at_the_call { "object-too-large" } else { "ok" };
        assert_eq!(wrote.as_deref(), Some(answer), "{n}: the write, and both events were accepted after it");
        let code = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["restact_code"].as_str().map(String::from));
        assert_eq!((status.as_u16(), code.as_deref().unwrap_or_default()), want, "{n}: {body}");

        // The last event shows that the stream still hears.
        bus.publish_ephemeral(&o, "after", "{}", None);
        let mut live = Vec::new();
        while let Some(e) = stream.try_recv() {
            live.push(e.name.clone());
        }
        let kept = bus.subscribe(&o, 0).0.iter().filter(|e| e.name == KEPT).count();
        let want_live: &[&str] = if heard { &[EPHEMERAL, "after"] } else { &["after"] };
        assert_eq!(live, want_live, "{n}: the ephemeral events heard");
        assert_eq!(kept, usize::from(heard), "{n}: the kept events");
        let stored = row(&fx, &o).contains_key(MEMBER);
        assert_eq!(stored, want.0 == 200 && !refused_at_the_call, "{n}: the value is stored");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_event_of_a_call_refused_at_the_commit_is_heard() {
    events_of_a_call(Change::Nothing, Change::Limit, (413, "object-too-large"), false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn control_the_events_of_a_call_that_commits_are_heard() {
    events_of_a_call(Change::Nothing, Change::Nothing, (200, ""), true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_goes_on_after_a_refused_write_sends_its_events() {
    events_of_a_call(Change::Limit, Change::Nothing, (200, ""), true).await;
}
