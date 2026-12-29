//! A stored object with a `$policy` and no `$owner` obeys its own rule (ADR-0111); with neither it is still
//! decided as a creation. Every row is planted through the store.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::store::{Attrs, Store};
use crate::tests::grants_tests::{backends, token, uniq};
use crate::tests::member_list_tests::{deploy_remove, native, none_failed, outcome_of, Nat};
use crate::tests::secrets_rig::{record, rig_with, secret_req, send, Opts, Req, CANARY};
use crate::tests::set_subject_tests as guest;
use crate::wasm_exec::secret_records::record_key;
use crate::wasm_exec::WasmtimeExecutor;

/// The writes of an object, each as one request or one verb command. The deletes are controls: an object's own
/// `$policy` decides them whether or not it has an owner.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    Put,
    PutBinary,
    Delete,
    Set,
    SetAt,
    Remove,
    DeleteAt,
}

const OPS: [Op; 7] = [Op::Put, Op::PutBinary, Op::Delete, Op::Set, Op::SetAt, Op::Remove, Op::DeleteAt];

impl Op {
    fn deletes(self) -> bool {
        matches!(self, Op::Delete | Op::DeleteAt)
    }
}

/// `(status, code, detail)` of one write, the paths replaced so two objects' answers compare.
type Answer = (bool, String, String);

async fn write(n: &Nat, op: Op, caller: &str, target: &str, spare: &str) -> Answer {
    let who = token(caller);
    let fx = &n.fx;
    let uri = format!("/act/{target}");
    let http = match op {
        Op::Put => Some(("PUT", Some("application/json"), r#"{"note":"x"}"#)),
        Op::PutBinary => Some(("PUT", Some("image/png"), "png")),
        Op::Delete => Some(("DELETE", None, "")),
        _ => None,
    };
    let (ok, code, detail) = match http {
        Some((method, ctype, body)) => {
            let r = fx.call(method, &uri, &who, ctype, body.as_bytes()).await;
            let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
            let code = format!("{} {}", r.status.as_u16(), s("restact_code"));
            (r.status.is_success(), code, s("detail"))
        }
        None => {
            let (bound, line) = match op {
                Op::Set => (target, "set note x".to_string()),
                Op::Remove => (target, "rm note".to_string()),
                Op::SetAt => (spare, format!("setat {target} note x")),
                _ => (spare, format!("delat {target}")),
            };
            let (code, message) = n.run(&who, bound, &line).await;
            (code == "ok", code, message)
        }
    };
    (ok, code, detail.replace(target, "{p}").replace(spare, "{h}"))
}

fn plant(store: &dyn Store, path: &str, row: &Value) -> Attrs {
    let attrs: Attrs = serde_json::from_value(row.clone()).expect("row");
    store.put_attrs(path, &attrs).expect("plant the row");
    attrs
}

/// What a write left behind: the row is gone, changed or as it was, and never gains an owner.
fn effect(at: &str, op: Op, admitted: bool, before: &Attrs, after: &Attrs, failed: &mut Vec<String>) {
    let held = match (admitted, op.deletes()) {
        (true, true) => after.is_empty(),
        (true, false) => {
            after != before && !after.contains_key("$owner") && after.get("$policy") == before.get("$policy")
        }
        (false, _) => after == before,
    };
    if !held {
        failed.push(format!("{at}: admitted={admitted}, the row is now {after:?}"));
    }
}

/// An anchor that says the opposite of `rules()`: it admits dave and neither bob nor carol.
fn anchor() -> Value {
    json!({ "inherit": true, "read": ["public"], "write": ["owner", "sub:dave"], "delete": ["owner", "sub:dave"] })
}

/// bob may write, carol may delete; `owner` names no signed-in caller of a row with no owner.
fn rules() -> [(&'static str, Value); 2] {
    let lists = |read: Value| json!({ "read": read, "write": ["owner", "sub:bob"], "delete": ["owner", "sub:carol"] });
    [("public read", lists(json!(["public"]))), ("hidden", lists(json!(["owner", "sub:bob", "sub:carol"])))]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_with_a_rule_and_no_owner_follows_the_rule_on_every_write() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for anchored in [false, true] {
                let n = native(b.store.clone(), atomic);
                let _scratch = b.scratch(&n.fx.root);
                if anchored {
                    let body = json!({ "$policy": anchor() }).to_string();
                    n.fx.must_put(&n.alice, &n.fx.root, &body).await;
                }
                let mut i = 0;
                for (rule_name, rule) in rules() {
                    for op in OPS {
                        for caller in ["bob", "carol", "dave", "alice"] {
                            i += 1;
                            let at = format!(
                                "[{} atomic={atomic} anchored={anchored}] {rule_name}, {caller} {op:?}",
                                b.name
                            );
                            let admitted = caller == if op.deletes() { "carol" } else { "bob" };
                            // The same rule on an object alice owns; `owner` is her there, so dave stands in.
                            let twin_caller = if caller == "alice" { "dave" } else { caller };
                            let twin = n.fx.p(&format!("w{i}"));
                            n.seed(&twin, &rule, json!({ "note": "0" })).await;
                            let want = write(&n, op, twin_caller, &twin, &n.fx.p(&format!("g{i}"))).await;

                            let target = n.fx.p(&format!("t{i}"));
                            let row = json!({ "$policy": rule.to_string(), "note": "0" });
                            let before = plant(n.fx.st.store.as_ref(), &target, &row);
                            let got = write(&n, op, caller, &target, &n.fx.p(&format!("h{i}"))).await;
                            if got.0 != admitted {
                                failed.push(format!("{at}: {got:?}"));
                            }
                            if got != want {
                                failed.push(format!("{at}: {got:?}, an owned object answers {want:?}"));
                            }
                            effect(&at, op, admitted, &before, &n.fx.stored(&target), &mut failed);
                        }
                    }
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_with_no_rule_and_no_owner_is_still_decided_as_a_creation() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for anchored in [false, true] {
                let n = native(b.store.clone(), atomic);
                let _scratch = b.scratch(&n.fx.root);
                if anchored {
                    let body = json!({ "$policy": anchor() }).to_string();
                    n.fx.must_put(&n.alice, &n.fx.root, &body).await;
                }
                let mut i = 0;
                for op in OPS {
                    for caller in ["bob", "dave"] {
                        i += 1;
                        let at = format!("[{} atomic={atomic} anchored={anchored}] {caller} {op:?}", b.name);
                        // With no anchor any writer writes and nobody deletes; below one the anchor decides.
                        let admitted = if anchored { caller == "dave" } else { !op.deletes() };
                        let target = n.fx.p(&format!("t{i}"));
                        let before = plant(n.fx.st.store.as_ref(), &target, &json!({ "note": "0" }));
                        let got = write(&n, op, caller, &target, &n.fx.p(&format!("h{i}"))).await;
                        if got.0 != admitted {
                            failed.push(format!("{at}: {got:?}"));
                        }
                        effect(&at, op, admitted, &before, &n.fx.stored(&target), &mut failed);
                    }
                }
            }
        }
    }
    none_failed(failed);
}

/// Control: the rule is not too strict for a host with no sign-in, where `owner` is the anonymous caller.
#[tokio::test(flavor = "multi_thread")]
async fn without_sign_in_owner_admits_the_anonymous_caller_and_no_owner_is_recorded() {
    let rule = json!({ "read": ["owner"], "write": ["owner"], "delete": ["owner"] }).to_string();
    for b in backends() {
        let root = uniq("ownerless-open");
        let _scratch = b.scratch(&root);
        let mut exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        exec.set_policy_inheritance(true);
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = b.store.clone();
        let st = Arc::new(st);
        let target = format!("{root}/t");
        plant(b.store.as_ref(), &target, &json!({ "$policy": rule, "note": "0" }));
        // Keeps one row under the scratch tag, which its cleanup requires.
        plant(b.store.as_ref(), &format!("{root}/kept"), &json!({ "note": "0" }));
        for (method, body) in [("PUT", r#"{"note":"x"}"#), ("DELETE", "")] {
            let req = Request::builder()
                .method(method)
                .uri(format!("/act/{target}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let status = crate::grants::test_router(&st).oneshot(req).await.unwrap().status();
            assert_eq!(status, StatusCode::NO_CONTENT, "[{}] {method}", b.name);
            let now = b.store.get_attrs(&target).expect("attrs");
            assert!(!now.contains_key("$owner"), "[{}] {method} records no owner: {now:?}", b.name);
        }
        assert!(b.store.get_attrs(&target).expect("attrs").is_empty(), "[{}] deleted", b.name);
    }
}

/// The guest interface, over a worker: the rule reaches it as it reaches the in-process backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_under_process_isolation_follows_the_rule_of_an_object_with_no_owner() {
    let (Some(probe), Some(runner)) = (guest::have_probe(), guest::have_runner()) else { return };
    // A worker inherits the database URL and would open the database in place of the fixture's store.
    if std::env::var_os("RESTACT_DATABASE_URL").is_some() {
        eprintln!("  (skip) process isolation with RESTACT_DATABASE_URL set");
        return;
    }
    let mut failed = Vec::new();
    for atomic in [false, true] {
        let cfg = guest::Cfg { atomic, ..Default::default() };
        for (name, fx) in guest::lanes(&probe, &runner, true, cfg).await {
            let writers = json!(["owner", format!("sub:{}", fx.bob_s)]);
            let rule = json!({ "read": ["public"], "write": writers, "delete": ["owner"] }).to_string();
            let removes = deploy_remove(&fx, &name).await;
            let mut i = 0;
            for op in ["set note x", "setat @ note x", "rm note", "delat @"] {
                if op.starts_with("rm") && !removes {
                    continue;
                }
                for (caller, who, writes) in [("writer", &fx.bob, true), ("other", &fx.carol, false)] {
                    i += 1;
                    let at = format!("[{name}] {caller}: {op}");
                    let target = fx.p(&format!("t{i}"));
                    let before = plant(fx.store.as_ref(), &target, &json!({ "$policy": rule, "note": "0" }));
                    let bound = if op.contains('@') { fx.p(&format!("h{i}")) } else { target.clone() };
                    let r = if op.starts_with("rm") {
                        let path = format!("{bound}:rmv");
                        fx.call("POST", &path, Some(who), Some("text/plain"), op.as_bytes().to_vec()).await
                    } else {
                        fx.run_raw(Some(who), "run", &bound, &op.replace('@', &target)).await
                    };
                    let o = outcome_of(r.status, &r.text);
                    // `delete` names only `owner`, so neither deletes.
                    let admitted = writes && !op.starts_with("del");
                    if o.0 != if admitted { "ok" } else { "forbidden" } {
                        failed.push(format!("{at}: {o:?}"));
                    }
                    let now = fx.attrs(&target);
                    if (now != before) != admitted || now.contains_key("$owner") {
                        failed.push(format!("{at}: the row is now {now:?}"));
                    }
                }
            }
        }
    }
    none_failed(failed);
}

/// A secret's record follows the same rule, except that one with neither is judged owner-only and has no owner to admit.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_with_a_rule_follows_it_and_one_with_neither_admits_no_write() {
    let opened = json!({ "read": ["public"], "write": ["public"], "delete": ["public"] });
    let mut failed = Vec::new();
    let request = |op: &str, name: &str| match op {
        "PUT value" => secret_req(name, json!({ "value": CANARY })),
        "PUT member" => secret_req(name, json!({ "connectors": ["ws/1/connectors/b"] })),
        "PUT policy" => secret_req(name, json!({ "$policy": opened })),
        _ => Req::new("DELETE", &format!("/secrets/{name}")),
    };
    for b in backends() {
        let r = rig_with(Opts { store: Some(b.store.clone()), ..Opts::default() }, |_| {});
        let tag = uniq("ownerless-secret");
        let _scratch = b.scratch(&record_key(&tag));
        let rule = rules()[1].1.to_string();
        let member = json!(["ws/1/connectors/a"]);
        let ruled = json!({ "$policy": rule, "version": "1", "connectors": member });
        let bare = json!({ "version": "1", "connectors": member });
        let mut i = 0;
        for (kind, row) in [("a rule", &ruled), ("neither", &bare)] {
            for op in ["PUT value", "PUT member", "PUT policy", "DELETE"] {
                for caller in ["bob", "carol", "dave", "alice"] {
                    i += 1;
                    let at = format!("[{}] secret with {kind}, {caller} {op}", b.name);
                    // Only an owner changes the policy, and nobody is the owner here.
                    let admitted = kind == "a rule"
                        && op != "PUT policy"
                        && caller == if op == "DELETE" { "carol" } else { "bob" };
                    let name = format!("{tag}/s{i}");
                    let before = plant(r.store.as_ref(), &record_key(&name), row);
                    r.vault.hold(&name, "1", b"kept");
                    let puts = r.vault.calls("put");
                    let res = send(&r, request(op, &name).by(caller)).await;
                    if res.status.is_success() != admitted {
                        failed.push(format!("{at}: {} {}", res.status, res.text));
                    }
                    if kind == "a rule" && caller == "bob" && op == "PUT policy" && res.status != 403 {
                        failed.push(format!(
                            "{at}: a reader is told of not being the owner: {} {}",
                            res.status, res.text
                        ));
                    }
                    let kept = if op == "DELETE" { Op::Delete } else { Op::Put };
                    effect(&at, kept, admitted, &before, &record(&r, &name), &mut failed);
                    let written = r.vault.calls("put") - puts;
                    if written != usize::from(admitted && op == "PUT value") {
                        failed.push(format!("{at}: {written} value(s) written"));
                    }
                    if !admitted && r.vault.value(&name, "1").as_deref() != Some(b"kept".as_slice()) {
                        failed.push(format!("{at}: the backend lost the value"));
                    }
                }
            }
        }
    }
    none_failed(failed);
}

/// The member decides, whatever it holds: a `$policy` that is no rule answers `unavailable` to every write, below
/// an anchor that refuses the caller too, so the anchor is not asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_with_no_owner_and_an_unusable_policy_admits_no_write() {
    let mut failed = Vec::new();
    for b in backends() {
        for (atomic, anchored) in [(false, false), (false, true), (true, false), (true, true)] {
            let n = native(b.store.clone(), atomic);
            let _scratch = b.scratch(&n.fx.root);
            if anchored {
                let body = json!({ "$policy": anchor() }).to_string();
                n.fx.must_put(&n.alice, &n.fx.root, &body).await;
            }
            let mut i = 0;
            for policy in [Value::Null, json!(5), json!("{")] {
                for op in OPS {
                    i += 1;
                    let at = format!("[{} atomic={atomic} anchored={anchored}] $policy {policy}, {op:?}", b.name);
                    let target = n.fx.p(&format!("t{i}"));
                    let before = plant(n.fx.st.store.as_ref(), &target, &json!({ "$policy": policy, "note": "0" }));
                    let got = write(&n, op, "bob", &target, &n.fx.p(&format!("h{i}"))).await;
                    if got.0 || !got.1.contains("unavailable") {
                        failed.push(format!("{at}: {got:?}"));
                    }
                    effect(&at, op, false, &before, &n.fx.stored(&target), &mut failed);
                }
            }
        }
    }
    none_failed(failed);
}

/// Control: an administrative reown records an owner and keeps the rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_administrative_reown_gives_an_object_with_a_rule_an_owner() {
    for b in backends() {
        let n = native(b.store.clone(), false);
        let _scratch = b.scratch(&n.fx.root);
        let target = n.fx.p("t");
        let rule = rules()[1].1.to_string();
        plant(n.fx.st.store.as_ref(), &target, &json!({ "$policy": rule, "note": "0" }));
        n.fx.reown("anonymous", "erin", &target).await;
        let row = n.fx.stored(&target);
        assert_eq!(row.get("$owner"), Some(&json!("erin")), "[{}]", b.name);
        assert_eq!(row.get("$policy"), Some(&json!(rule)), "[{}] the rule is kept", b.name);
        n.fx.must_put(&token("erin"), &target, r#"{"note":"x"}"#).await;
    }
}
