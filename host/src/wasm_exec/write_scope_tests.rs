//! The invocation write scope's carrier (ADR-0187): one host-computed value per call tree, on every frame, never on a
//! hook tree, and the refusal to enter another owner's `runs_as=owner` frame.
//!
//! Frames are native verbs, which run the same `invoke_core_resolved` path a Wasm frame does; `scripts/verb-contract-test.sh`
//! drives the Wasm, JavaScript and isolation legs over HTTP.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::policy::Policy;
use crate::store::MemStore;
use crate::write_scope::{invoke_write_scope, with_invoke_write_scope, WriteScope, SWITCH_REFUSAL};
use std::sync::Mutex;

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

fn exec() -> WasmtimeExecutor {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    WasmtimeExecutor::new(store).expect("executor")
}

fn scope(text: &str) -> Arc<WriteScope> {
    Arc::new(WriteScope::parse_value(text).expect("a valid scope"))
}

/// What one frame saw: its label, the address of the tree's scope (equal addresses are one value), its echo text and
/// the subject it ran as.
type Seen = Arc<Mutex<Vec<(String, Option<(usize, String)>, Option<String>)>>>;

fn note(seen: &Seen, label: &str, ctx: &NativeCtx) {
    let sc = ctx.tree_write_scope().map(|t| (Arc::as_ptr(t) as usize, t.scope.echo.to_str().unwrap().to_string()));
    seen.lock().unwrap().push((label.to_string(), sc, ctx.frame_subject()));
}

/// A native action owned by `owner` that notes what it sees and, when `calls` is set, composes that target and notes the
/// outcome (`code` of a refusal, `ok`) under `<label>-compose`.
fn register(
    e: &WasmtimeExecutor,
    route: &str,
    label: &'static str,
    owner: &str,
    runs_as_owner: bool,
    calls: Option<&'static str>,
    seen: &Seen,
) {
    let seen = seen.clone();
    let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        note(&seen, label, ctx);
        if let Some(target) = calls {
            let outcome = match ctx.compose(target, Vec::new()) {
                Ok(_) => "ok".to_string(),
                Err(err) => format!("{}: {}", err.code, err.message),
            };
            seen.lock().unwrap().push((format!("{label}-compose"), None, Some(outcome)));
        }
        Ok(b"done".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(owner));
    spec.runs_as_owner = runs_as_owner;
    if let Some(t) = calls {
        spec.granted_compose = true;
        spec.allowed_calls.insert(format!("*:{}", t.rsplit_once(':').unwrap().1));
    }
    e.register_native_verb(route, spec, handler);
}

fn run(e: &WasmtimeExecutor, route: &str, by: &Principal, sc: Option<Arc<WriteScope>>) -> Result<Vec<u8>, InvokeError> {
    with_invoke_write_scope(sc, || e.invoke(route, Some(VerbKind::Action), by, Vec::new()))
}

fn labels(seen: &Seen) -> Vec<String> {
    seen.lock().unwrap().iter().map(|s| s.0.clone()).collect()
}

fn outcome(seen: &Seen, label: &str) -> String {
    seen.lock()
        .unwrap()
        .iter()
        .find(|s| s.0 == label)
        .and_then(|s| s.2.clone())
        .unwrap_or_else(|| panic!("no frame noted {label}"))
}

#[test]
fn every_frame_of_a_scoped_tree_sees_the_one_scope() {
    let e = exec();
    let seen: Seen = Default::default();
    register(&e, "wr/{id}:root", "root", "alice", false, Some("wc/1:leaf"), &seen);
    register(&e, "wc/{id}:leaf", "leaf", "alice", false, Some("wo/1:own"), &seen);
    register(&e, "wo/{id}:own", "own", "alice", true, None, &seen);

    run(&e, "wr/1:root", &who("alice"), Some(scope("\"a/b\", \"c\""))).expect("the scoped tree runs");
    assert_eq!(labels(&seen), ["root", "leaf", "own", "leaf-compose", "root-compose"]);
    let frames: Vec<_> =
        seen.lock().unwrap().iter().filter(|s| s.1.is_some() || !s.0.ends_with("-compose")).cloned().collect();
    assert_eq!(frames.len(), 3, "the root, the composed frame and the same-owner runs_as=owner frame");
    for (label, sc, subject) in &frames {
        let (_, echo) = sc.as_ref().unwrap_or_else(|| panic!("frame {label} saw no scope"));
        assert_eq!(echo, "\"a/b\", \"c\"", "frame {label}");
        assert_eq!(subject.as_deref(), Some("alice"), "frame {label} runs as the scoping caller");
    }
    assert!(
        frames.iter().all(|f| f.1.as_ref().unwrap().0 == frames[0].1.as_ref().unwrap().0),
        "one value per tree, not a copy per frame"
    );
    assert_eq!(outcome(&seen, "root-compose"), "ok");
}

#[test]
fn a_tree_with_no_scope_carries_none_and_a_second_tree_does_not_share_the_first() {
    let e = exec();
    let seen: Seen = Default::default();
    register(&e, "wr/{id}:root", "root", "alice", false, Some("wc/1:leaf"), &seen);
    register(&e, "wc/{id}:leaf", "leaf", "alice", false, None, &seen);
    run(&e, "wr/1:root", &who("alice"), None).expect("runs");
    run(&e, "wr/1:root", &who("alice"), Some(scope("\"x\""))).expect("runs");
    run(&e, "wr/1:root", &who("alice"), Some(scope("none"))).expect("runs");
    let got: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|s| !s.0.ends_with("-compose"))
        .map(|s| (s.0.clone(), s.1.as_ref().map(|x| x.1.clone())))
        .collect();
    let none = |l: &str| (l.to_string(), None);
    let some = |l: &str, e: &str| (l.to_string(), Some(e.to_string()));
    assert_eq!(
        got,
        [
            none("root"),
            none("leaf"),
            some("root", "\"x\""),
            some("leaf", "\"x\""),
            some("root", "none"),
            some("leaf", "none")
        ]
    );
}

#[test]
fn the_hand_off_is_clear_after_the_invoke_and_restored_around_it() {
    let e = exec();
    let seen: Seen = Default::default();
    register(&e, "wr/{id}:root", "root", "alice", false, None, &seen);
    assert!(invoke_write_scope().is_none(), "nothing is pending on a fresh thread");
    run(&e, "wr/1:root", &who("alice"), Some(scope("\"x\""))).expect("runs");
    assert!(invoke_write_scope().is_none(), "the scope does not outlive the invoke");
    // An invoke the hand-off does not wrap runs with none, whatever ran on this thread before.
    e.invoke("wr/1:root", Some(VerbKind::Action), &who("alice"), Vec::new()).expect("runs");
    assert!(seen.lock().unwrap().last().unwrap().1.is_none(), "the next invoke on the thread is unscoped");
    // Restored on a panic too, and nested hand-offs restore the outer value.
    let outer = scope("\"outer\"");
    with_invoke_write_scope(Some(outer.clone()), || {
        let r = std::panic::catch_unwind(|| with_invoke_write_scope(Some(scope("\"inner\"")), || panic!("boom")));
        assert!(r.is_err());
        assert!(Arc::ptr_eq(&invoke_write_scope().expect("the outer scope is back"), &outer));
    });
    assert!(invoke_write_scope().is_none());
}

#[test]
fn a_hook_fired_inside_a_scoped_tree_sees_no_scope() {
    let e = exec();
    let seen: Seen = Default::default();
    let writer_seen = seen.clone();
    let writer: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        note(&writer_seen, "writer", ctx);
        ctx.set("k", "v")?;
        Ok(b"done".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    spec.granted_data = true;
    spec.imports = vec!["rest-act:plugin/object@0.1.0".to_string()];
    e.register_native_verb("hk/{id}:go", spec, writer);
    register(&e, "hk/{id}:onChange", "hook", "alice", false, None, &seen);
    let mut attrs = crate::store::Attrs::new();
    attrs.insert("$owner".into(), serde_json::json!("alice"));
    e.ctx.store.put_attrs("hk/1", &attrs).expect("seed");

    run(&e, "hk/1:go", &who("alice"), Some(scope("\"hk/1\""))).expect("the scoped write succeeds");
    assert_eq!(labels(&seen), ["writer", "hook"], "the write fired the hook");
    let s = seen.lock().unwrap();
    assert!(s[0].1.is_some(), "the writer's frame is scoped");
    assert!(
        s[1].1.is_none(),
        "the hook runs under its registrant's authority, bound by no request's scope (ADR-0187 D11)"
    );
}

#[test]
fn a_scoped_root_does_not_enter_another_owners_runs_as_owner_verb() {
    let e = exec();
    let seen: Seen = Default::default();
    register(&e, "wb/{id}:act", "theirs", "bob", true, None, &seen);
    let r = run(&e, "wb/1:act", &who("alice"), Some(scope("\"wb/1\"")));
    match r {
        Err(InvokeError::Forbidden(m)) => assert_eq!(m, SWITCH_REFUSAL, "one fixed sentence"),
        other => panic!("a scoped tree must not switch to bob: {other:?}"),
    }
    assert!(seen.lock().unwrap().is_empty(), "the verb did not run");
    // `none` is a scope too.
    assert!(matches!(run(&e, "wb/1:act", &who("alice"), Some(scope("none"))), Err(InvokeError::Forbidden(_))));
    // Controls: with no scope the owner's verb runs, as its owner.
    run(&e, "wb/1:act", &who("alice"), None).expect("an unscoped call is unchanged");
    assert_eq!(seen.lock().unwrap()[0].2.as_deref(), Some("bob"), "and runs with its owner's authority");
}

#[test]
fn a_function_is_refused_the_switch_too() {
    let e = exec();
    let handler: NativeHandler = Arc::new(|_| Ok(b"ran".to_vec()));
    let mut spec = NativeVerbSpec::new(VerbKind::Function, Policy::default_for("bob"));
    spec.runs_as_owner = true;
    e.register_native_verb("wf/{id}:fn", spec, handler);
    let call = |sc: Option<Arc<WriteScope>>| {
        with_invoke_write_scope(sc, || e.invoke("wf/1:fn", Some(VerbKind::Function), &who("alice"), Vec::new()))
    };
    assert!(matches!(call(Some(scope("\"wf/1\""))), Err(InvokeError::Forbidden(m)) if m == SWITCH_REFUSAL));
    assert_eq!(call(None).expect("unscoped"), b"ran");
}

#[test]
fn a_scoped_anonymous_root_does_not_enter_a_runs_as_owner_verb() {
    let e = exec();
    let seen: Seen = Default::default();
    register(&e, "wb/{id}:act", "theirs", "bob", true, None, &seen);
    let r = run(&e, "wb/1:act", &Principal::anonymous(), Some(scope("\"wb/1\"")));
    assert!(matches!(r, Err(InvokeError::Forbidden(_))), "{r:?}");
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn the_same_owner_switch_is_admitted_and_bound() {
    let e = exec();
    let seen: Seen = Default::default();
    register(&e, "wo/{id}:own", "own", "alice", true, None, &seen);
    run(&e, "wo/1:own", &who("alice"), Some(scope("\"wo/1\"")))
        .expect("alice's own runs_as=owner verb runs under her scope");
    let s = seen.lock().unwrap();
    assert_eq!(s[0].1.as_ref().map(|x| x.1.as_str()), Some("\"wo/1\""), "and is bound by it");
    assert_eq!(s[0].2.as_deref(), Some("alice"));
}

#[test]
fn a_composed_runs_as_owner_frame_of_another_owner_is_refused() {
    let e = exec();
    let seen: Seen = Default::default();
    register(&e, "wr/{id}:root", "root", "alice", false, Some("wb/1:act"), &seen);
    register(&e, "wb/{id}:act", "theirs", "bob", true, None, &seen);
    run(&e, "wr/1:root", &who("alice"), Some(scope("\"wb/1\"")))
        .expect("the root runs; the composed call is what is refused");
    assert_eq!(labels(&seen), ["root", "root-compose"], "the callee never ran");
    let o = outcome(&seen, "root-compose");
    assert!(o.starts_with("forbidden: ") && o.ends_with(SWITCH_REFUSAL), "the guest sees the existing forbidden: {o}");
    // Control: unscoped, the composed switch is unchanged.
    seen.lock().unwrap().clear();
    run(&e, "wr/1:root", &who("alice"), None).expect("runs");
    assert_eq!(labels(&seen), ["root", "theirs", "root-compose"]);
    assert_eq!(outcome(&seen, "root-compose"), "ok");
}

#[test]
fn the_switch_is_refused_before_the_stamp_is_read() {
    let e = exec();
    // A stamped runs_as=owner verb whose grant is gone: unscoped, the stamp check refuses it `delegation-bound`.
    let dv = DeployedVerb {
        call_owners: Default::default(),
        declared: Default::default(),
        http: None,
        sha256: "native:ws".into(),
        kind: VerbKind::Action,
        limits: Limits::default(),
        imports: vec![],
        allowed_calls: Default::default(),
        action_calls: Default::default(),
        policy: Policy::default_for("bob"),
        granted_compose: false,
        granted_data: false,
        granted_event: false,
        granted_llm: false,
        source_media_type: "application/x-native".into(),
        owner_authored: false,
        code_writer: crate::registry::CodeWriter::NotOwner,
        anonymous_code: false,
        source_sha256: None,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        data_properties: Vec::new(),
        runs_as_owner: true,
        invoker_grant: false,
        invoker_via: Vec::new(),
        elevated: Some(crate::store::DelegatedWrite {
            grant: "no-such-grant".into(),
            actor: "agent".into(),
            subject: "bob".into(),
        }),
        paused: false,
        code_fault: None,
        native: Some(Arc::new(|_| Ok(b"ran".to_vec()))),
    };
    e.ctx.registry.insert("ws/{id}", "act", dv);
    let unscoped = run(&e, "ws/1:act", &who("alice"), None);
    assert!(
        matches!(&unscoped, Err(InvokeError::Refused { code, .. }) if code == "delegation-bound"),
        "control: {unscoped:?}"
    );
    let scoped = run(&e, "ws/1:act", &who("alice"), Some(scope("\"ws/1\"")));
    assert!(
        matches!(&scoped, Err(InvokeError::Forbidden(m)) if m == SWITCH_REFUSAL),
        "decided before the stamp is read: {scoped:?}"
    );
}

#[test]
fn the_switch_refusal_comes_after_the_execute_check() {
    let e = exec();
    let handler: NativeHandler = Arc::new(|_| Ok(b"ran".to_vec()));
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::owner_only("bob"));
    spec.runs_as_owner = true;
    e.register_native_verb("wx/{id}:act", spec, handler);
    // A caller who may not run the verb learns only that, never that it would switch owners.
    let alice = run(&e, "wx/1:act", &who("alice"), Some(scope("\"wx/1\"")));
    match alice {
        Err(InvokeError::Forbidden(m)) => assert_ne!(m, SWITCH_REFUSAL, "the execute refusal answers first"),
        other => panic!("expected the execute refusal: {other:?}"),
    }
    let anon = run(&e, "wx/1:act", &Principal::anonymous(), Some(scope("\"wx/1\"")));
    assert!(matches!(anon, Err(InvokeError::Unauthorized)), "{anon:?}");
    // The owner may run it, and a scope naming her own object admits the switch.
    run(&e, "wx/1:act", &who("bob"), Some(scope("\"wx/1\""))).expect("the owner's own verb runs under her scope");
}

#[test]
fn a_delegated_root_is_scoped_as_the_grants_subject() {
    let e = exec();
    let seen: Seen = Default::default();
    register(&e, "wo/{id}:own", "own", "alice", true, None, &seen);
    register(&e, "wb/{id}:act", "theirs", "bob", true, None, &seen);
    let delegated = |route: &str| {
        crate::delegation::with_invoke_actor(Some("agent".to_string()), || {
            run(&e, route, &who("alice"), Some(scope("\"x\"")))
        })
    };
    // The delegated principal's subject is the grant's (alice), so alice's own switch is admitted and bound.
    delegated("wo/1:own").expect("the grant's own runs_as=owner verb runs under the scope");
    assert_eq!(seen.lock().unwrap()[0].2.as_deref(), Some("alice"));
    // Another owner's is refused, however the root was reached.
    assert!(matches!(delegated("wb/1:act"), Err(InvokeError::Forbidden(m)) if m == SWITCH_REFUSAL));
    assert_eq!(seen.lock().unwrap().len(), 1, "the refused verb never ran");
}
