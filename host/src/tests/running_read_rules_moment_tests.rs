//! A running verb answers a read by the declaration in force (ADR-0080) when the declaration changes at a chosen
//! moment of the read, after the object is deleted or created, and after the call's own removal.
//!
//! Every case holds the invocation on a gate read or a test seam, so no case depends on timing. Each table runs on
//! every store and reports all its wrong answers at once, without printing what a read returned.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::tests::grants_tests::{backends, token};
use crate::tests::running_read_rules_case_tests::{declare, deploy_declarer, route, set_props, At, OTHER};
use crate::tests::running_read_rules_change_tests::prop;
use crate::tests::running_read_rules_tests::{
    assert_still_parked, principal, register_recording, Cfg, Fx, Seen, MEMBER, NONE, VALUE,
};
use crate::wasm_exec::inherit_test_hooks::{self as hooks, Point};
use crate::wasm_exec::{InvokeError, VerbKind};

const OWNER: &[&str] = &["owner"];
const PUBLIC: &[&str] = &["public"];
const WIDER: &[&str] = &["public", "owner"];
const WRITERS: &[&str] = &["owner", "sub:bob"];

/// A one-shot hold: the thread running `hook` waits until released (30 s at most).
struct Stop {
    reached: Receiver<()>,
    go: Sender<()>,
}

type Hook = Box<dyn FnOnce() + Send>;

fn stop() -> (Stop, Hook) {
    let (reached_tx, reached) = channel();
    let (go, go_rx) = channel();
    let hook = Box::new(move || {
        let _ = reached_tx.send(());
        let _ = go_rx.recv_timeout(Duration::from_secs(30));
    });
    (Stop { reached, go }, hook)
}

impl Stop {
    /// Waits for the hold to be reached, runs `during` while the call stays there, and releases it.
    fn during(self, during: impl FnOnce()) {
        assert!(self.reached.recv_timeout(Duration::from_secs(60)).is_ok(), "the hold did not fire");
        let parked = Instant::now();
        during();
        assert_still_parked(parked);
        let _ = self.go.send(());
    }
}

pub(super) struct Call {
    thread: JoinHandle<Result<(), String>>,
    seen: Seen,
}

/// The recording script at `pattern`, run by `who` on `bound`.
pub(super) fn start(fx: &Fx, pattern: &str, bound: &str, who: &str, input: &[String]) -> Call {
    let seen = register_recording(&fx.exec, &format!("{pattern}:rec"));
    let (exec, call, pr) = (fx.exec.clone(), format!("{bound}:rec"), principal(who));
    // Lets the `subject` command store who calls.
    let mut pr = pr;
    pr.scopes = vec!["identity:disclose".to_string()];
    let input = input.join("\n").into_bytes();
    let thread = std::thread::spawn(move || match exec.invoke(&call, Some(VerbKind::Action), &pr, input) {
        Ok(_) => Ok(()),
        // A native verb's commit refusal arrives as the guest's.
        Err(InvokeError::Refused { code, .. } | InvokeError::Guest { code, .. }) => Err(code),
        Err(other) => Err(format!("{other:?}")),
    });
    Call { thread, seen }
}

impl Call {
    pub(super) fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub(super) fn end(self) -> (Result<(), String>, Vec<String>) {
        let ended = self.thread.join().expect("invocation thread");
        let out = self.seen.lock().expect("answers").clone();
        (ended, out)
    }
}

/// Runs `during` while the call `begin` starts is held on its next read of `gate`. The store holds one park at a
/// time, so the next one is armed in `during`.
pub(super) async fn at_gate<T, D, Fut>(
    fx: &Fx,
    gate: &str,
    begin: impl FnOnce() -> T,
    during: impl FnOnce() -> Fut,
) -> (T, D)
where
    Fut: std::future::Future<Output = D>,
{
    let park = fx.fault.park_next_get_attrs(gate);
    let call = begin();
    assert!(park.wait_reached(Duration::from_secs(60)), "the hold on the gate did not fire");
    let parked = Instant::now();
    let made = during().await;
    assert_still_parked(parked);
    park.release();
    (call, made)
}

/// The parent loses the value after the pass took it from the copy the call holds.
#[tokio::test]
async fn a_held_ancestor_that_changes_during_the_pass_is_read_as_stored() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (erase, want) in [(true, NONE), (false, VALUE)] {
            let fx = Fx::new(b.store.clone(), Cfg { atomic: true, ..Cfg::default() }).await;
            let (ws, home) = (format!("{}/ws", fx.root), format!("{}/home", fx.root));
            declare(&fx, &format!("{ws}/{{id}}:keep"), "instance", true, PUBLIC, OWNER);
            fx.put(&ws, json!({ "x": "1", MEMBER: VALUE })).await;
            fx.put(&format!("{ws}/o"), json!({ "x": "1" })).await;
            fx.put(&home, json!({ "x": "1" })).await;
            let input = [format!("setat {ws} note n"), format!("getat {ws}/o {MEMBER}")];
            let (judging, hook) = stop();
            hooks::once_at(Point::HolderVerdict, &ws, MEMBER, hook);
            let call = start(&fx, &format!("{}/{{id}}", fx.root), &home, "bob", &input);
            judging.during(|| {
                let mut row = fx.st.store.get_attrs(&ws).expect("read");
                if erase {
                    row.remove(MEMBER);
                }
                fx.st.store.put_attrs(&ws, &row).expect("write");
            });
            let (_ended, out) = call.end();
            if out != ["ok", want] {
                wrong.push(format!("[{}] erase={erase}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[derive(Clone, Copy, Debug)]
enum Child {
    /// The call holds no write to it.
    Unheld,
    /// The call holds the write that creates it.
    Creating,
}

/// The parent's own rule of the name changes while the pass is about to judge the copy the call holds of the parent.
#[tokio::test]
async fn a_held_ancestor_is_judged_as_stored_when_its_rule_changes_during_the_pass() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (erase, child) in
            [(true, Child::Unheld), (false, Child::Unheld), (true, Child::Creating), (false, Child::Creating)]
        {
            let fx = Fx::new(b.store.clone(), Cfg { atomic: true, ..Cfg::default() }).await;
            let (ws, home) = (format!("{}/ws", fx.root), format!("{}/home", fx.root));
            let above = route(&fx, At::Pattern);
            declare(&fx, &above, "instance", false, OWNER, OWNER);
            declare(&fx, &format!("{ws}/{{id}}:keep"), "instance", true, PUBLIC, OWNER);
            fx.put(&ws, json!({ "x": "1", MEMBER: VALUE })).await;
            fx.put(&format!("{ws}/o"), json!({ "x": "1" })).await;
            fx.put(&home, json!({ "x": "1" })).await;
            let mut input = vec![format!("setat {ws} note n")];
            let below = match child {
                Child::Unheld => format!("{ws}/o"),
                Child::Creating => {
                    input.push(format!("setat {ws}/new note n"));
                    format!("{ws}/new")
                }
            };
            input.extend([fx.hold(), format!("getat {below} {MEMBER}")]);

            let (judging, hook) = stop();
            hooks::once_at(Point::HolderVerdict, &ws, MEMBER, hook);
            let (call, ()) = at_gate(
                &fx,
                &fx.gate(),
                || start(&fx, &format!("{}/{{id}}", fx.root), &home, "bob", &input),
                || async {
                    if erase {
                        fx.put(&ws, json!({ "x": "1", MEMBER: null })).await;
                    }
                },
            )
            .await;
            judging.during(|| declare(&fx, &above, "instance", false, PUBLIC, OWNER));
            let (_ended, out) = call.end();
            let held = input.len() - 2;
            assert!(out.len() == input.len() && out[..held].iter().all(|l| l == "ok"), "[{}] {child:?}", b.name);
            let want = if erase { NONE } else { VALUE };
            if out.last().map(String::as_str) != Some(want) {
                wrong.push(format!("[{}] erase={erase} {child:?}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn an_http_verb_judges_a_held_ancestor_as_stored_when_its_rule_changes_during_the_pass() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    let mut wrong = Vec::new();
    for b in backends() {
        for erase in [true, false] {
            let fx = Fx::new(b.store.clone(), Cfg { http: true, ..Cfg::default() }).await;
            crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
            crate::discovery::refresh_advertised_features(&fx.st);
            let (ws, home, gate) = (format!("{}/ws", fx.root), format!("{}/home", fx.root), fx.gate());
            let above = route(&fx, At::Pattern);
            declare(&fx, &above, "instance", false, OWNER, OWNER);
            declare(&fx, &format!("{ws}/{{id}}:keep"), "instance", true, PUBLIC, OWNER);
            fx.put(&ws, json!({ "x": "1", MEMBER: VALUE })).await;
            fx.put(&format!("{ws}/o"), json!({ "x": "1" })).await;
            fx.put(&home, json!({ "x": "1" })).await;
            let source = format!(
                r#"function handle(i){{ obj.setAt("{ws}","note","n"); obj.getAt("{gate}","x");
                    var v=obj.getAt("{ws}/o","{MEMBER}");
                    return {{status:200, body:(v===null||v===undefined)?"{NONE}":String(v)}}; }}"#
            );
            let query = format!(
                "modules?verb={}/{{id}}:peek&kind=action&exec=public&object=allow&http=true&lang=text/javascript&wall_ms=30000",
                fx.root
            );
            let (status, body) = fx.send("POST", &query, "text/javascript", &source).await;
            assert_eq!(status, StatusCode::CREATED, "deploy the HTTP verb: {body}");

            let (judging, hook) = stop();
            hooks::once_at(Point::HolderVerdict, &ws, MEMBER, hook);
            let (st, uri) = (fx.st.clone(), format!("/act/{home}:peek"));
            let begin = || {
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Runtime::new().expect("runtime");
                    rt.block_on(async move {
                        let req = Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header(header::AUTHORIZATION, format!("Bearer {}", token("bob")))
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from("{}"))
                            .expect("request");
                        let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
                        let status = resp.status();
                        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                        (status, String::from_utf8_lossy(&bytes).to_string())
                    })
                })
            };
            let (thread, ()) = at_gate(&fx, &gate, begin, || async {
                if erase {
                    fx.put(&ws, json!({ "x": "1", MEMBER: null })).await;
                }
            })
            .await;
            judging.during(|| declare(&fx, &above, "instance", false, PUBLIC, OWNER));
            let (status, body) = thread.join().expect("request thread");
            assert_eq!(status, StatusCode::OK, "[{}] the HTTP verb answers", b.name);
            if body != if erase { NONE } else { VALUE } {
                wrong.push(format!("[{}] erase={erase}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Alice replaces the object with these members, under a policy that lets bob write and delete it but not read it.
async fn put_unread_by_bob(fx: &Fx, path: &str, mut members: Value) {
    members["$policy"] = json!({"read":["owner"],"write":["owner","sub:bob"],"delete":["owner","sub:bob"]});
    let (status, body) = fx.send("PUT", path, "application/json", &members.to_string()).await;
    assert!(matches!(status, StatusCode::CREATED | StatusCode::NO_CONTENT), "setup PUT: {status} {body}");
}

/// After the call deletes its bound object a `shared` name is still read, whoever could read the object, and the
/// commit compares what was read.
#[tokio::test]
async fn a_shared_name_read_after_a_bound_delete_is_compared_at_commit() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (who, changed, other_writer) in [
                ("alice", true, true),
                ("alice", false, true),
                ("alice", true, false),
                ("alice", false, false),
                ("bob", true, true),
                ("bob", false, true),
                ("bob", true, false),
                ("bob", false, false),
            ] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                let (shared, own) = ("cnt", "own");
                let props = |read| vec![prop(shared, "shared", read, WRITERS), prop(own, "instance", read, OWNER)];
                let keep = route(&fx, At::Pattern);
                deploy_declarer(&fx, &keep);
                set_props(&fx, &keep, props(PUBLIC));
                put_unread_by_bob(&fx, &fx.o(), json!({ "x": "1", own: VALUE })).await;
                assert!(fx.run("alice", "run", &format!("set {shared} 41")) == ["ok"], "setup: shared value");

                let input = [
                    "delete".to_string(),
                    fx.hold(),
                    format!("get {own}"),
                    format!("get {shared}"),
                    format!("hold {}", fx.gate2()),
                    format!("set {shared} 7"),
                ];
                let (call, second) = at_gate(
                    &fx,
                    &fx.gate(),
                    || start(&fx, &format!("{}/{{id}}", fx.root), &fx.o(), who, &input),
                    || async {
                        if changed {
                            set_props(&fx, &keep, props(WIDER));
                        }
                        fx.fault.park_next_get_attrs(&fx.gate2())
                    },
                )
                .await;
                assert!(second.wait_reached(Duration::from_secs(60)), "the second hold did not fire");
                let parked = Instant::now();
                if other_writer {
                    assert!(fx.run("alice", "run", &format!("set {shared} 42")) == ["ok"], "setup: other writer");
                }
                assert_still_parked(parked);
                second.release();
                let (ended, out) = call.end();
                assert!(out.len() == 6 && out[0] == "ok" && out[5] == "ok", "[{}] the call ran", b.name);
                let case = format!("[{}] {who} atomic={atomic} changed={changed} other={other_writer}", b.name);
                if out[2] != NONE {
                    wrong.push(format!("{case}: the object's own name"));
                }
                if out[3] != "41" {
                    wrong.push(format!("{case}: the shared read"));
                }
                let stored = fx.st.store.get_attrs(&format!("@shared/{}/{{id}}", fx.root)).expect("read");
                let gone = fx.st.store.get_attrs(&fx.o()).expect("read").is_empty();
                let (want_end, want_value) = match other_writer {
                    true => (Err("conflict".to_string()), "42"),
                    false => (Ok(()), "7"),
                };
                if ended != want_end || stored.get(shared) != Some(&Value::from(want_value)) || gone == other_writer {
                    wrong.push(format!("{case}: the commit"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The call's own load is held just after it read the row; the stored value and the declaration then change.
#[tokio::test]
async fn a_change_during_the_load_of_a_row_is_answered_from_the_store() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (held, erase) in [(false, true), (false, false), (true, true), (true, false)] {
            let fx = Fx::new(b.store.clone(), Cfg { atomic: held, ..Cfg::default() }).await;
            let keep = fx.seeded(OWNER).await;
            let (o, home) = (fx.o(), format!("{}/home", fx.root));
            fx.put(&home, json!({ "x": "1" })).await;
            let (bound, input) = match held {
                true => (home.clone(), vec![format!("setat {o} note n"), format!("getat {o} {MEMBER}")]),
                false => (o.clone(), vec![format!("get {MEMBER}")]),
            };
            let reads = || fx.fault.get_attrs_log().iter().filter(|p| **p == o).count();

            let before = reads();
            let (loading, hook) = stop();
            fx.fault.after_next_get_attrs(&o, hook);
            let call = start(&fx, &format!("{}/{{id}}", fx.root), &bound, "bob", &input);
            loading.during(|| {
                assert!(reads() == before + 1, "[{}] the hold is on the call's first read of the row", b.name);
                // Past the host's locks, which the load may hold here.
                let mut row = b.store.get_attrs(&o).expect("read");
                match erase {
                    true => row.remove(MEMBER),
                    false => row.insert(MEMBER.to_string(), Value::from(OTHER)),
                };
                b.store.put_attrs(&o, &row).expect("write");
                declare(&fx, &keep, "instance", false, PUBLIC, OWNER);
            });
            let (_ended, out) = call.end();
            let want = if erase { NONE } else { OTHER };
            if out.last().map(String::as_str) != Some(want) {
                wrong.push(format!("[{}] held={held} erase={erase}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A parent `ws` holding the name, inherited under a rule of its children; `ws/o` is for the caller to seed.
async fn parent_and_child_rule(fx: &Fx) -> (String, String, String) {
    let ws = format!("{}/ws", fx.root);
    let keep = format!("{ws}/{{id}}:keep");
    deploy_declarer(fx, &keep);
    let o = format!("{ws}/o");
    fx.put(&ws, json!({ "x": "1", MEMBER: VALUE })).await;
    (ws, o, keep)
}

fn inherited(read: &[&str]) -> Vec<crate::store::PropertyDefRecord> {
    let mut member = prop(MEMBER, "instance", read, WRITERS);
    member.inherit = true;
    vec![member]
}

/// The call removes its own value, reads the parent's, and the declaration and the parent's value then change.
#[tokio::test]
async fn a_value_shown_in_place_of_a_removed_one_is_resolved_again_after_the_rule_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (atomic, erase) in [(false, false), (false, true), (true, false), (true, true)] {
            let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let (ws, o, keep) = parent_and_child_rule(&fx).await;
            set_props(&fx, &keep, inherited(PUBLIC));
            fx.put(&o, json!({ "x": "1", MEMBER: "fixture-own-9" })).await;
            let input = [format!("remove {MEMBER}"), format!("get {MEMBER}"), fx.hold(), format!("get {MEMBER}")];
            let (call, ()) = at_gate(
                &fx,
                &fx.gate(),
                || start(&fx, &format!("{ws}/{{id}}"), &o, "bob", &input),
                || async {
                    let parent = if erase { Value::Null } else { Value::from(OTHER) };
                    fx.put(&ws, json!({ "x": "1", MEMBER: parent })).await;
                    set_props(&fx, &keep, inherited(WIDER));
                },
            )
            .await;
            let (_ended, out) = call.end();
            assert!(out.len() == 4 && out[0] == "ok" && out[1] == VALUE, "[{}] the parent supplies", b.name);
            let want = if erase { NONE } else { OTHER };
            if out[3] != want {
                wrong.push(format!("[{}] atomic={atomic} erase={erase}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The call creates its bound object; the declaration and the parent's value then change. Another request may have
/// stored the object meanwhile.
#[tokio::test]
async fn a_creating_call_resolves_an_inherited_name_again_after_the_rule_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (atomic, meanwhile) in [(false, false), (false, true), (true, false), (true, true)] {
            let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let (ws, o, keep) = parent_and_child_rule(&fx).await;
            set_props(&fx, &keep, inherited(PUBLIC));
            let input = [
                "set note n".to_string(),
                format!("get {MEMBER}"),
                fx.hold(),
                format!("get {MEMBER}"),
                "get note".to_string(),
            ];
            let (call, ()) = at_gate(
                &fx,
                &fx.gate(),
                || start(&fx, &format!("{ws}/{{id}}"), &o, "bob", &input),
                || async {
                    fx.put(&ws, json!({ "x": "1", MEMBER: OTHER })).await;
                    if meanwhile {
                        fx.put(&o, json!({ "x": "2" })).await;
                    }
                    set_props(&fx, &keep, inherited(WIDER));
                },
            )
            .await;
            let (_ended, out) = call.end();
            assert!(out.len() == 5 && out[0] == "ok" && out[1] == VALUE, "[{}] the parent supplies", b.name);
            if out[3] != OTHER || out[4] != "n" {
                wrong.push(format!("[{}] atomic={atomic} meanwhile={meanwhile}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[derive(Clone, Copy, Debug)]
enum Turns {
    /// Before the call reads the name.
    BeforeTheRead,
    /// Inside the read, after it looked at what the call wrote.
    DuringTheRead,
}

/// The call removes its own value and the name then turns `shared`: the commit compares the shared value the read
/// gave.
async fn check_removed_then_shared(turns: Turns) {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for other_writer in [true, false] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                let keep = route(&fx, At::Pattern);
                let props = |scope: &str, read: &[&str]| {
                    vec![prop(MEMBER, scope, read, WRITERS), prop("other", "shared", PUBLIC, WRITERS)]
                };
                deploy_declarer(&fx, &keep);
                set_props(&fx, &keep, props("shared", PUBLIC));
                fx.put(&fx.o(), json!({ "x": "1" })).await;
                assert!(fx.run("alice", "run", &format!("set {MEMBER} 41")) == ["ok"], "setup: shared value");
                set_props(&fx, &keep, props("instance", PUBLIC));
                fx.put(&fx.o(), json!({ "x": "1", MEMBER: VALUE })).await;

                let input = [
                    format!("remove {MEMBER}"),
                    fx.hold(),
                    format!("get {MEMBER}"),
                    format!("hold {}", fx.gate2()),
                    "set other mine".to_string(),
                ];
                let inside = match turns {
                    Turns::BeforeTheRead => None,
                    Turns::DuringTheRead => {
                        let (inside, hook) = stop();
                        hooks::once_at(Point::RemovedName, &fx.o(), MEMBER, hook);
                        Some(inside)
                    }
                };
                let (call, second) = at_gate(
                    &fx,
                    &fx.gate(),
                    || start(&fx, &format!("{}/{{id}}", fx.root), &fx.o(), "bob", &input),
                    || async {
                        match turns {
                            Turns::BeforeTheRead => set_props(&fx, &keep, props("shared", PUBLIC)),
                            Turns::DuringTheRead => set_props(&fx, &keep, props("instance", WIDER)),
                        }
                        fx.fault.park_next_get_attrs(&fx.gate2())
                    },
                )
                .await;
                if let Some(inside) = inside {
                    // The frame's own copy of the shared record holds 41.
                    inside.during(|| {
                        set_props(&fx, &keep, props("shared", PUBLIC));
                        assert!(fx.run("alice", "run", &format!("set {MEMBER} 43")) == ["ok"], "setup: newer value");
                    });
                }
                assert!(second.wait_reached(Duration::from_secs(60)), "the second hold did not fire");
                let parked = Instant::now();
                if other_writer {
                    assert!(fx.run("alice", "run", &format!("set {MEMBER} 42")) == ["ok"], "setup: other writer");
                }
                // The removal is committed as the instance name it was made as.
                set_props(&fx, &keep, props("instance", PUBLIC));
                assert_still_parked(parked);
                second.release();
                let (ended, out) = call.end();
                assert!(out.len() == 5 && out[0] == "ok" && out[4] == "ok", "[{}] the call ran", b.name);
                let case = format!("[{}] atomic={atomic} other={other_writer}", b.name);
                let given = match turns {
                    Turns::BeforeTheRead => "41",
                    Turns::DuringTheRead => "43",
                };
                if out[2] != given {
                    wrong.push(format!("{case}: the read"));
                }
                let stored = fx.st.store.get_attrs(&format!("@shared/{}/{{id}}", fx.root)).expect("read");
                let kept = stored.get("other") == Some(&Value::from("mine"));
                let want_end = match other_writer {
                    true => Err("conflict".to_string()),
                    false => Ok(()),
                };
                if ended != want_end || kept == other_writer {
                    wrong.push(format!("{case}: the commit"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{turns:?}, wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_shared_value_that_replaces_a_removed_one_is_compared_at_commit() {
    check_removed_then_shared(Turns::BeforeTheRead).await;
}

#[tokio::test]
async fn a_shared_value_given_when_the_name_turns_shared_during_the_read_is_compared_at_commit() {
    check_removed_then_shared(Turns::DuringTheRead).await;
}

/// A verb bound to the service root reads its `shared` name again after a declaration change, and the commit
/// compares what was read.
#[tokio::test]
async fn a_root_verbs_shared_name_read_after_a_change_is_compared_at_commit() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (changed, other_writer) in [(true, true), (false, true), (true, false), (false, false)] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                // Root declarations and the root's shared record are common to every test on a store.
                let (keep, shared) = (format!(":{}keep", fx.root), format!("{}cnt", fx.root));
                deploy_declarer(&fx, &keep);
                set_props(&fx, &keep, vec![prop(&shared, "shared", PUBLIC, WRITERS)]);
                let write = |value: &str| {
                    let (ended, out) = start(&fx, "", "", "alice", &[format!("set {shared} {value}")]).end();
                    assert!(ended.is_ok() && out == ["ok"], "[{}] setup: shared value", b.name);
                };
                write("41");

                let input = [
                    fx.hold(),
                    format!("get {shared}"),
                    format!("getat  {shared}"),
                    format!("hold {}", fx.gate2()),
                    format!("set {shared} 7"),
                ];
                let (call, second) = at_gate(
                    &fx,
                    &fx.gate(),
                    || start(&fx, "", "", "alice", &input),
                    || async {
                        if changed {
                            set_props(&fx, &keep, vec![prop(&shared, "shared", WIDER, WRITERS)]);
                        }
                        fx.fault.park_next_get_attrs(&fx.gate2())
                    },
                )
                .await;
                assert!(second.wait_reached(Duration::from_secs(60)), "the second hold did not fire");
                let parked = Instant::now();
                if other_writer {
                    write("42");
                }
                assert_still_parked(parked);
                second.release();
                let (ended, out) = call.end();
                assert!(out.len() == 5 && out[4] == "ok", "[{}] the call ran", b.name);
                let case = format!("[{}] atomic={atomic} changed={changed} other={other_writer}", b.name);
                if out[1] != "41" {
                    wrong.push(format!("{case}: the shared read"));
                }
                if out[2] != NONE {
                    wrong.push(format!("{case}: get-at of the empty path"));
                }
                let stored = fx.st.store.get_attrs("@shared/").expect("read");
                let (want_end, want_value) = match other_writer {
                    true => (Err("conflict".to_string()), "42"),
                    false => (Ok(()), "7"),
                };
                if ended != want_end || stored.get(&shared) != Some(&Value::from(want_value)) {
                    wrong.push(format!("{case}: the commit"));
                }
                // The host keeps a closed declaration while a value is stored under it.
                fx.st.store.delete_deployment(&crate::registry::canonical_route(&keep)).expect("cleanup");
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The name is read from the store again after a declaration change, and the declaration changes once more while the
/// shared record is being read: the caller it now leaves out gets nothing.
#[tokio::test]
async fn a_rule_that_changes_while_the_store_is_read_again_decides_the_answer() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for narrowed in [true, false] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                let keep = route(&fx, At::Pattern);
                let props = |read: &[&str]| vec![prop("cnt", "shared", read, WRITERS)];
                deploy_declarer(&fx, &keep);
                set_props(&fx, &keep, props(PUBLIC));
                fx.put(&fx.o(), json!({ "x": "1" })).await;
                assert!(fx.run("alice", "run", "set cnt 41") == ["ok"], "setup: shared value");

                let input = [fx.hold(), "get cnt".to_string()];
                let (call, reading) = at_gate(
                    &fx,
                    &fx.gate(),
                    || start(&fx, &format!("{}/{{id}}", fx.root), &fx.o(), "bob", &input),
                    || async {
                        set_props(&fx, &keep, props(WIDER));
                        fx.fault.park_next_get_attrs(&format!("@shared/{}/{{id}}", fx.root))
                    },
                )
                .await;
                assert!(reading.wait_reached(Duration::from_secs(60)), "the hold on the shared record did not fire");
                let parked = Instant::now();
                if narrowed {
                    set_props(&fx, &keep, props(&["sub:carol"]));
                }
                assert_still_parked(parked);
                reading.release();
                let (ended, out) = call.end();
                assert!(ended.is_ok() && out.len() == 2, "[{}] the call ran", b.name);
                if out[1] != if narrowed { NONE } else { "41" } {
                    wrong.push(format!("[{}] atomic={atomic} narrowed={narrowed}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// After a bound delete a `shared` name is judged by the stored object's attributes that the call holds, and one of
/// an object that only the call created still answers.
#[tokio::test]
async fn a_shared_name_is_judged_by_the_deleted_object_the_call_holds() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (created, by_member) in [(false, true), (true, false)] {
            for changed in [true, false] {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let keep = route(&fx, At::Pattern);
                let named: &[&str] = &["prop:reader"];
                let read = if by_member { named } else { PUBLIC };
                let props = |also: &[&str]| {
                    vec![
                        prop("cnt", "shared", &[read, also].concat(), WRITERS),
                        prop("reader", "instance", PUBLIC, WRITERS),
                    ]
                };
                deploy_declarer(&fx, &keep);
                set_props(&fx, &keep, props(&[]));
                let o = if created { format!("{}/fresh", fx.root) } else { fx.o() };
                fx.put(&fx.o(), json!({ "x": "1", "reader": "alice" })).await;
                assert!(fx.run("alice", "run", "set cnt 41") == ["ok"], "setup: shared value");
                let input = ["set reader alice".to_string(), "delete".to_string(), fx.hold(), "get cnt".to_string()];
                let (call, ()) = at_gate(
                    &fx,
                    &fx.gate(),
                    || start(&fx, &format!("{}/{{id}}", fx.root), &o, "alice", &input),
                    || async {
                        if changed {
                            // Another reader is named, who is not the caller.
                            set_props(&fx, &keep, props(&["sub:carol"]));
                        }
                    },
                )
                .await;
                let (_ended, out) = call.end();
                assert!(out.len() == 4 && out[0] == "ok" && out[1] == "ok", "[{}] the call ran", b.name);
                let want = if by_member { NONE } else { "41" };
                if out[3] != want {
                    wrong.push(format!("[{}] created={created} by_member={by_member} changed={changed}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
