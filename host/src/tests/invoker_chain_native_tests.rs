//! ADR-0084 rules 2, 3 and 7 and ADR-0241 for native verbs: `NativeCtx::invoker()` and `real_invoker()` follow the
//! guest rule, `NativeVerbSpec::invoker_via` is a native's list, and a native that calls is judged by its principal.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::json;

use crate::policy::Policy;
use crate::store::{MemStore, Store};
use crate::tests::invoker_chain_tests::{prefix, refused, world_with, CHAIN, NO_GRANT, W};
use crate::tests::test_support::run_async_cases;
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};

/// Both readings, as `{"i": invoker(), "ri": real_invoker()}`.
fn both() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let v = json!({"i": ctx.invoker()?, "ri": ctx.real_invoker()?});
        Ok(serde_json::to_vec(&v).unwrap_or_default())
    })
}

/// Reads and throws the answer away.
fn ignoring(real: bool) -> NativeHandler {
    Arc::new(move |ctx: &mut NativeCtx| {
        if real {
            let _ = ctx.real_invoker();
        } else {
            let _ = ctx.invoker();
        }
        Ok(b"swallowed".to_vec())
    })
}

fn world(natives: &[(&str, bool, &[&str], NativeHandler)]) -> Option<W> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let p = prefix();
    for (name, grant, via, handler) in natives {
        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        spec.invoker_grant = *grant;
        spec.granted_data = true;
        spec.granted_event = true;
        spec.invoker_via = via.iter().map(|s| (*s).to_string()).collect();
        exec.register_native_verb(&format!("{p}:{name}"), spec, handler.clone());
    }
    world_with(store, exec, p)
}

async fn native_readings_follow_the_chain_rule() {
    let Some(w) = world(&[("who", true, &[], both()), ("listed", true, &["sub:mallory"], both())]) else { return };
    let (who, listed) = (w.r("who"), w.r("listed"));
    let sw = w.link("mallory", "sw", "&runs_as=owner", &who).await;
    let swl = w.link("mallory", "swl", "&runs_as=owner", &listed).await;
    let want = json!({"i": w.name("alice", "bob"), "ri": "bob"});
    for (route, what) in [(&who, "direct"), (&swl, "listed by invoker_via")] {
        let r = w.call(Some("bob"), route, "").await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&r.text).ok(), Some(want.clone()), "{what}");
    }
    refused(&w.call(Some("bob"), &sw, "").await, CHAIN, "below mallory's switch");
}

async fn a_native_that_ignores_the_refusal_still_fails() {
    let Some(w) = world(&[("i", true, &[], ignoring(false)), ("ri", true, &[], ignoring(true))]) else { return };
    for name in ["i", "ri"] {
        let route = w.r(name);
        let sw = w.link("mallory", &format!("sw{name}"), "&runs_as=owner", &route).await;
        let r = w.call(Some("bob"), &route, "").await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "swallowed"), "control: {name} direct");
        refused(&w.call(Some("bob"), &sw, "").await, CHAIN, name);
    }
}

/// A guest stops at its refusal; a native handler goes on, so each later effect answers the refusal.
async fn a_native_that_ignores_the_refusal_has_no_later_effect() {
    let seen: Arc<Mutex<Vec<bool>>> = Arc::default();
    let log = seen.clone();
    let writes: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        let _ = ctx.invoker();
        let path = String::from_utf8_lossy(ctx.input()).into_owned();
        let done = [ctx.set_at(&path, "n", "1").is_ok(), ctx.publish(&path, "tick", "{}").is_ok()];
        log.lock().unwrap().extend(done);
        Ok(b"swallowed".to_vec())
    });
    let Some(w) = world(&[("w", true, &[], writes)]) else { return };
    let route = w.r("w");
    let sw = w.link("mallory", "sw", "&runs_as=owner", &route).await;
    let (kept, lost) = (w.object("kept"), w.object("lost"));
    let r = w.call(Some("bob"), &route, &kept).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "swallowed"), "control: direct");
    assert_eq!(w.stored(&kept, "n"), Some(json!("1")), "control: the write is stored");
    refused(&w.call(Some("bob"), &sw, &lost).await, CHAIN, "below mallory's switch");
    assert_eq!(*seen.lock().unwrap(), [true, true, false, false], "set_at and publish, direct then refused");
    assert_eq!(w.stored(&lost, "n"), None, "nothing is stored after the refusal");
}

async fn a_native_without_the_grant_is_refused() {
    let Some(w) = world(&[("i", false, &[], ignoring(false)), ("ri", false, &[], ignoring(true))]) else { return };
    for name in ["i", "ri"] {
        refused(&w.call(Some("bob"), &w.r(name), "").await, NO_GRANT, name);
    }
}

/// A stranger's caller-run verb is judged by its owner too, also above a native that reads.
async fn a_strangers_caller_run_verb_over_a_native_is_refused() {
    let Some(w) = world(&[("who", true, &[], both()), ("i", true, &[], ignoring(false))]) else { return };
    for name in ["who", "i"] {
        let route = w.r(name);
        let mid = w.link("mallory", &format!("mid{name}"), "", &route).await;
        let r = w.call(Some("bob"), &route, "").await;
        assert_eq!(r.status, StatusCode::OK, "control: {name} direct: {}", r.text);
        refused(&w.call(Some("bob"), &mid, "").await, CHAIN, name);
    }
}

/// A native calling verb is host code: its policy's owner is not judged, and it repairs no step above it.
async fn a_native_verb_between_is_judged_by_its_principal_alone() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let p = prefix();
    let who = format!("{p}:who");
    let mut reader = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    reader.invoker_grant = true;
    exec.register_native_verb(&who, reader, both());
    // The relay's policy names neither the caller nor the reader's owner.
    let mut relay = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("mallory"));
    relay.granted_compose = true;
    relay.allowed_calls = [who.clone()].into_iter().collect();
    let to = who.clone();
    let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| Ok(ctx.compose(&to, Vec::new())?));
    exec.register_native_verb(&format!("{p}:relay"), relay, handler);
    let Some(w) = world_with(store, exec, p) else { return };
    let relay = w.r("relay");
    let want = json!({"i": w.name("alice", "bob"), "ri": "bob"});
    let r = w.call(Some("bob"), &relay, "").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&r.text).ok(), Some(want), "{}", r.text);
    let mid = w.link("carol", "mid", "", &relay).await;
    refused(&w.call(Some("bob"), &mid, "").await, CHAIN, "a stranger above the native");
}

/// `serve()` refuses to start on the `Err`.
#[test]
fn invoker_chain_native_list_is_checked_at_boot() {
    let builder = |via: Vec<String>| {
        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        spec.invoker_via = via;
        crate::HostBuilder::new().register_native_verb("nat:who", spec, ignoring(false))
    };
    builder(vec!["sub:site".into()]).check_native_verbs().expect("a list the policy endpoint takes");
    let many = (0..65).map(|i| format!("sub:{i}")).collect();
    for bad in [vec!["public".to_string()], vec!["sub:".into()], vec!["sub:ok".into(), "role:x".into()], many] {
        let e = builder(bad.clone()).check_native_verbs().expect_err("a refused list");
        assert!(e.contains("nat:who") && e.contains("invokerVia"), "{bad:?}: {e}");
    }
}

/// A native verb no `calls` entry could name is refused at boot, so refusing such an entry never refuses a real verb.
#[test]
fn a_native_verb_name_outside_the_grammar_is_refused_at_boot() {
    let check = |route: &str| {
        let spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        crate::HostBuilder::new().register_native_verb(route, spec, ignoring(false)).check_native_verbs()
    };
    for good in ["nat:who", ":who", "nat/{id}:onEnter2"] {
        check(good).expect(good);
    }
    for bad in ["nat:my-verb", "nat:Who", "nat:", "nat/x"] {
        let e = check(bad).expect_err(bad);
        assert!(e.contains(bad) && e.contains("camelCase"), "{bad}: {e}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invoker_chain_native() {
    run_async_cases!(
        native_readings_follow_the_chain_rule,
        a_native_that_ignores_the_refusal_still_fails,
        a_native_that_ignores_the_refusal_has_no_later_effect,
        a_native_without_the_grant_is_refused,
        a_strangers_caller_run_verb_over_a_native_is_refused,
        a_native_verb_between_is_judged_by_its_principal_alone,
    );
}
