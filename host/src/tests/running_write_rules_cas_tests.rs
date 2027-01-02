//! What a swap, and a commit that another writer got ahead of, answer when declarations change during the call
//! (ADR-0080, ADR-0061).

use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use super::{action_spec, answers, deploy_declarer, line, record, row, set_props, writer, Seen, LEVELS, NEW};
use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::PropertyDefRecord;
use crate::tests::grants_tests::{backends, token};
use crate::tests::running_read_rules_tests::{assert_still_parked, principal, Cfg, Fx, MEMBER, VALUE};
use crate::wasm_exec::{InvokeError, NativeCtx, VerbKind};

/// Held by another writer, a property the commit finds already set and final is reported, and nothing is stored.
#[tokio::test]
async fn a_final_property_set_by_another_writer_is_reported_and_nothing_is_stored() {
    let def = |name: &str, scope, final_| PropertyDef {
        name: name.to_string(),
        scope,
        final_,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
    };
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let o = fx.o();
            let policy = json!({ "read": ["public", "prop:once"], "write": ["owner"], "delete": ["owner"] });
            let body = json!({ "note": "0", "$policy": policy }).to_string();
            let (status, answer) = fx.send("PUT", &o, "application/json", &body).await;
            assert!(status.is_success(), "{n}: setup: {answer}");
            let seen = Seen::default();
            let declared = vec![def("once", PropScope::Instance, true), def("tally", PropScope::Shared, false)];
            let route = format!("{}/{{id}}:w", fx.root);
            fx.exec.register_native_verb(&route, action_spec(declared), writer(seen.clone()));
            let ops = format!("set note {NEW}\nset once {NEW}\nset tally {NEW}\n{}", fx.hold());
            let at = format!("{o}:w");
            let out = super::parked(&fx.fault, &fx.exec, &fx.gate(), "alice", &at, &ops, || async {
                let mut attrs = row(&fx, &o);
                attrs.insert("once".to_string(), json!(["z"]));
                fx.st.store.put_attrs(&o, &attrs).expect("another writer");
            })
            .await;
            assert_eq!(answers(&seen), ["ok"; 4], "{n}: every write was made");
            let stored = row(&fx, &o);
            assert_eq!(stored.get("once"), Some(&json!(["z"])), "{n}: the other writer's value stands");
            let shared = row(&fx, &format!("@shared/{}/{{id}}", fx.root));
            let untouched = stored.get("note") == Some(&json!("0")) && !shared.contains_key("tally");
            if !matches!(out, Err(InvokeError::PropertyFinal(_))) || !untouched {
                wrong.push(format!("{n}: {out:?}, untouched: {untouched}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// An inherited member's rule at the child of `{root}/ws`.
fn inherited(read: &[&str], write: &[&str]) -> PropertyDefRecord {
    PropertyDefRecord { inherit: true, ..record("instance", read, write) }
}

/// Where the member is stored.
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    Object,
    Nowhere,
    Parent,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(clippy::enum_variant_names)] // each is the host function's name
enum Swap {
    SetAtIf,
    UpdateAtIf,
    RemoveAtIf,
}

/// `{root}/ws/o` under `{root}/ws`, with MEMBER inherited and readable by `read`.
async fn family(fx: &Fx, at: At, read: &[&str]) -> (String, String, String) {
    let parent = format!("{}/ws", fx.root);
    let child = format!("{parent}/o");
    let holds = |here: bool| if here { json!({ "x": "1", MEMBER: VALUE }) } else { json!({ "x": "1" }) };
    fx.put(&fx.o(), json!({ "x": "1" })).await;
    fx.put(&parent, holds(at == At::Parent)).await;
    fx.put(&child, holds(at == At::Object)).await;
    let keep = format!("{child}:keep");
    deploy_declarer(&fx.exec, &keep);
    set_props(&fx.exec, &keep, vec![inherited(read, &["public"])]);
    (parent, child, keep)
}

/// Runs `call` on its own thread with the next read of `path` held, and `during` while it is.
fn held_read<T: Send + 'static>(
    fx: &Fx,
    path: &str,
    n: &str,
    call: impl FnOnce() -> T + Send + 'static,
    during: impl FnOnce(),
) -> T {
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    fx.fault.after_next_get_attrs(
        path,
        Box::new(move || {
            let _ = reached_tx.send(());
            let _ = held.recv_timeout(Duration::from_secs(30));
        }),
    );
    let th = std::thread::spawn(call);
    assert!(reached.recv_timeout(Duration::from_secs(60)).is_ok(), "{n}: {path} was never read");
    let since = Instant::now();
    during();
    assert_still_parked(since);
    release.send(()).expect("the read is still held");
    th.join().expect("swap thread")
}

/// A verb at `{root}/{id}:w` that removes `name` from `target`, comparing MEMBER, and keeps its answer.
fn register_remover(fx: &Fx, target: String, name: &'static str, expected: Option<&'static str>) -> Seen {
    let seen = Seen::default();
    let kept = seen.clone();
    fx.exec.register_native_verb(
        &format!("{}/{{id}}:w", fx.root),
        action_spec(Vec::new()),
        std::sync::Arc::new(move |ctx: &mut NativeCtx| {
            let answer = line(ctx.remove_at_if(&target, name, expected, Some(MEMBER)));
            kept.lock().expect("answers").push(answer);
            Ok(Vec::new())
        }),
    );
    seen
}

/// A verb at `{root}/{id}:w` that swaps `name` on `target`, comparing MEMBER, and keeps its answer.
fn register_updater(fx: &Fx, target: String, name: &'static str, expected: Option<&'static str>) -> Seen {
    let seen = Seen::default();
    let kept = seen.clone();
    fx.exec.register_native_verb(
        &format!("{}/{{id}}:w", fx.root),
        action_spec(Vec::new()),
        std::sync::Arc::new(move |ctx: &mut NativeCtx| {
            let answer = line(ctx.update_at_if(&target, name, NEW, expected, Some(MEMBER)));
            kept.lock().expect("answers").push(answer);
            Ok(Vec::new())
        }),
    );
    seen
}

#[tokio::test]
async fn a_swap_by_a_caller_who_cannot_read_the_member_answers_the_same_while_its_declaration_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for at in [At::Object, At::Nowhere, At::Parent] {
            for swap in [Swap::SetAtIf, Swap::UpdateAtIf, Swap::RemoveAtIf] {
                for (case, expected) in [("equal", Some(VALUE)), ("other", Some("fixture-other-8")), ("none", None)] {
                    for change in [false, true] {
                        let n = format!("[{}] {at:?} {swap:?} expected {case} change={change}", b.name);
                        let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                        let (parent, child, keep) = family(&fx, at, &["owner"]).await;
                        let held = if at == At::Object { child.clone() } else { parent };
                        let during = || {
                            if change {
                                set_props(&fx.exec, &keep, vec![inherited(&["owner"], &["public", "owner"])]);
                            }
                        };
                        let answered = match swap {
                            Swap::SetAtIf => {
                                let (exec, path) = (fx.exec.clone(), child.clone());
                                let call = move || {
                                    let expected = expected.map(|e| json!(e));
                                    exec.object_set_at_if(&path, MEMBER, json!(NEW), expected, &principal("bob"))
                                };
                                let out = held_read(&fx, &held, &n, call, during);
                                (matches!(out, Err(InvokeError::PreconditionFailed(_))), format!("{out:?}"))
                            }
                            Swap::UpdateAtIf | Swap::RemoveAtIf => {
                                let register =
                                    if swap == Swap::RemoveAtIf { register_remover } else { register_updater };
                                let seen = register(&fx, child.clone(), MEMBER, expected);
                                let (exec, route) = (fx.exec.clone(), format!("{}:w", fx.o()));
                                let call = move || {
                                    let who = principal("bob");
                                    exec.invoke(&route, Some(VerbKind::Action), &who, Vec::new()).map(|_| ())
                                };
                                let out = held_read(&fx, &held, &n, call, during);
                                let lines = answers(&seen);
                                let failed = lines.len() == 1 && lines[0].starts_with("ERR:precondition-failed:");
                                // The line may name the property, not a value.
                                (out.is_ok() && failed, format!("{out:?}, {} lines", lines.len()))
                            }
                        };
                        let stored = row(&fx, &child).get(MEMBER).cloned();
                        let kept = stored == (at == At::Object).then(|| json!(VALUE));
                        if !answered.0 || !kept {
                            wrong.push(format!("{n}: {}, unchanged: {kept}", answered.1));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The verb is told `unavailable` at once, and never that the comparison failed: with the value the member has, with
/// another and with none.
#[tokio::test]
async fn a_verb_whose_swap_compares_an_inherited_member_is_told_unavailable_when_its_declaration_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for name in [MEMBER, "beside"] {
            for (case, expected) in [("equal", Some(VALUE)), ("other", Some("fixture-other-8")), ("none", None)] {
                for change in [false, true] {
                    let n = format!("[{}] {name} expected {case} change={change}", b.name);
                    let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                    let (parent, child, keep) = family(&fx, At::Parent, &["public"]).await;
                    let seen = register_updater(&fx, child.clone(), name, expected);
                    let (exec, route) = (fx.exec.clone(), format!("{}:w", fx.o()));
                    let call = move || {
                        exec.invoke(&route, Some(VerbKind::Action), &principal("alice"), Vec::new()).map(|_| ())
                    };
                    let out = held_read(&fx, &parent, &n, call, || {
                        if change {
                            set_props(&fx.exec, &keep, vec![inherited(&["public"], &["public", "owner"])]);
                        }
                    });
                    let lines = answers(&seen);
                    let stored = row(&fx, &child).contains_key(name);
                    let want = match (change, case) {
                        (true, _) => "ERR:unavailable:",
                        (false, "equal") => "ok",
                        (false, _) => "ERR:precondition-failed:",
                    };
                    // The verb handles the refusal, so its call succeeds.
                    let ok = out.is_ok() && lines.len() == 1 && lines[0].starts_with(want) && stored == (want == "ok");
                    if !ok {
                        wrong.push(format!("{n}: {out:?}, {lines:?}, stored: {stored}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The removal is told the same, and changes nothing when the comparison holds: the value is inherited.
#[tokio::test]
async fn a_verb_whose_removal_compares_an_inherited_member_is_told_unavailable_when_its_declaration_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (case, expected) in [("equal", Some(VALUE)), ("other", Some("fixture-other-8")), ("none", None)] {
            for change in [false, true] {
                let n = format!("[{}] expected {case} change={change}", b.name);
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let (parent, child, keep) = family(&fx, At::Parent, &["public"]).await;
                let seen = register_remover(&fx, child.clone(), MEMBER, expected);
                let (exec, route) = (fx.exec.clone(), format!("{}:w", fx.o()));
                let call =
                    move || exec.invoke(&route, Some(VerbKind::Action), &principal("alice"), Vec::new()).map(|_| ());
                let out = held_read(&fx, &parent, &n, call, || {
                    if change {
                        set_props(&fx.exec, &keep, vec![inherited(&["public"], &["public", "owner"])]);
                    }
                });
                let lines = answers(&seen);
                let want = match (change, case) {
                    (true, _) => "ERR:unavailable:",
                    (false, "equal") => "ok",
                    (false, _) => "ERR:precondition-failed:",
                };
                let stored = row(&fx, &child).contains_key(MEMBER);
                if !(out.is_ok() && lines.len() == 1 && lines[0].starts_with(want) && !stored) {
                    wrong.push(format!("{n}: {out:?}, {lines:?}, stored: {stored}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// `set-at-if` takes the same path.
#[tokio::test]
async fn a_set_at_if_on_an_inherited_member_whose_declaration_changes_is_unavailable() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (case, expected) in [("equal", Some(VALUE)), ("other", Some("fixture-other-8")), ("none", None)] {
            let n = format!("[{}] expected {case}", b.name);
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let (parent, child, keep) = family(&fx, At::Parent, &["public"]).await;
            let (exec, path) = (fx.exec.clone(), child.clone());
            let call = move || {
                exec.object_set_at_if(&path, MEMBER, json!(NEW), expected.map(|e| json!(e)), &principal("alice"))
            };
            let out = held_read(&fx, &parent, &n, call, || {
                set_props(&fx.exec, &keep, vec![inherited(&["public"], &["public", "owner"])]);
            });
            let stored = row(&fx, &child).contains_key(MEMBER);
            if !matches!(out, Err(InvokeError::Busy { retry_after_secs: 1, .. })) || stored {
                wrong.push(format!("{n}: {out:?}, stored: {stored}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A verb that passes the refusal on ends its request `503` `unavailable`: an error the verb returned, so without
/// `Retry-After`.
#[tokio::test]
async fn a_request_whose_verb_passes_the_unavailable_comparison_on_is_unavailable_without_retry_after() {
    let mut wrong = Vec::new();
    for b in backends() {
        let n = format!("[{}]", b.name);
        let fx = Fx::new(b.store.clone(), Cfg::default()).await;
        let (parent, child, keep) = family(&fx, At::Parent, &["public"]).await;
        let target = child.clone();
        fx.exec.register_native_verb(
            &format!("{}/{{id}}:w", fx.root),
            action_spec(Vec::new()),
            std::sync::Arc::new(move |ctx: &mut NativeCtx| {
                ctx.update_at_if(&target, MEMBER, NEW, Some(VALUE), Some(MEMBER)).map(|()| Vec::new())
            }),
        );
        let (st, uri) = (fx.st.clone(), format!("/act/{}:w", fx.o()));
        let call = move || {
            tokio::runtime::Runtime::new().expect("runtime").block_on(async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request");
                let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
                let (status, hint) = (resp.status(), resp.headers().contains_key(header::RETRY_AFTER));
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                let problem: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                (status, hint, problem["restact_code"].as_str().map(str::to_string))
            })
        };
        let out = held_read(&fx, &parent, &n, call, || {
            set_props(&fx.exec, &keep, vec![inherited(&["public"], &["public", "owner"])]);
        });
        let stored = row(&fx, &child).contains_key(MEMBER);
        if out != (StatusCode::SERVICE_UNAVAILABLE, false, Some("unavailable".to_string())) || stored {
            wrong.push(format!("{n}: {out:?}, stored: {stored}"));
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
