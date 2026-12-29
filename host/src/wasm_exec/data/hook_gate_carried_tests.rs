//! ADR-0159 Q4: the `onDelete` hook's registrant check decides on the read set the delete carried,
//! so it matches the event gate's decision for the same principal even when the governing anchor
//! changes between the delete's lock and the hook's run.
//!
//! The window is driven deterministically: `object_delete_locked` returns what the hook gate takes,
//! the anchor is rewritten, and `on_object_delete` is handed that value unchanged. Each refusal test
//! also fires the hook once for a registrant the set admits, so a missing hook or runner cannot pass
//! as a skip.
//!
//! The hooks are JavaScript verbs, so the js-runner artifact is required: a test skips with a note
//! when it is absent, and panics when `RESTACT_REQUIRE_JS=1`.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::{on_object_delete, registrant_principal, WasmtimeExecutor};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn have_runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

/// A marker hook: records `onDelete_<object>` on `mk<tag>/hits` as whoever it runs as.
fn marker(tag: &str) -> String {
    format!(
        r#"function invoke(i){{
  var e = {{}}; try {{ e = JSON.parse(i); }} catch (x) {{}}
  var o = String(e.object || "direct").replace(/[^A-Za-z0-9]/g, "_");
  try {{ obj.setAt("mk{tag}/hits", "del_" + o, String(caller.subject())); }} catch (x) {{}}
  return "ran";
}}
"#
    )
}

fn key(object: &str) -> String {
    format!("del_{}", object.replace(|c: char| !c.is_ascii_alphanumeric(), "_"))
}

fn policy(inherit: bool, read: &[&str]) -> String {
    let mut rec = serde_json::Map::new();
    if inherit {
        rec.insert("inherit".into(), Value::Bool(true));
    }
    rec.insert("read".into(), json!(read));
    rec.insert("write".into(), json!(["owner"]));
    rec.insert("delete".into(), json!(["owner"]));
    Value::Object(rec).to_string()
}

struct Rig {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    tag: String,
    bob: String,
}

impl Rig {
    async fn on(store: Arc<dyn crate::store::Store>, runner: &str) -> Rig {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(true);
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag = uniq("c").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let rig = Rig { st, exec, tag, bob: token("bob") };
        // bob's `onDelete` hook over every child of the root.
        let q =
            format!("verb={}/{{id}}:onDelete&kind=action&object=allow&lang=text/javascript&wall_ms=30000", rig.root());
        let (status, text) = rig.http("POST", &format!("/act/modules?{q}"), &rig.bob, &marker(&rig.tag)).await;
        assert_eq!(status, StatusCode::CREATED, "deploy the hook: {text}");
        rig
    }

    fn root(&self) -> String {
        format!("cs{}", self.tag)
    }

    async fn http(&self, method: &str, uri: &str, tok: &str, body: &str) -> (StatusCode, String) {
        let resp = crate::grants::test_router(&self.st)
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "text/javascript")
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    /// The governing anchor, written straight to the store (bypasses the write gate), owned by alice.
    fn set_anchor(&self, read: &[&str]) {
        let mut a = BTreeMap::new();
        a.insert("$owner".to_string(), Value::from("alice"));
        a.insert("$policy".to_string(), Value::from(policy(true, read)));
        self.exec.ctx().store.put_attrs(&self.root(), &a).expect("anchor");
    }

    /// A policy-less child, so its read policy is the anchor's.
    fn seed_child(&self, n: &str) -> String {
        let path = format!("{}/{n}", self.root());
        let mut a = BTreeMap::new();
        a.insert("$owner".to_string(), Value::from("alice"));
        a.insert("k".to_string(), Value::from("secret-body"));
        self.exec.ctx().store.put_attrs(&path, &a).expect("child");
        path
    }

    async fn fired(&self, object: &str) -> bool {
        self.http("GET", &format!("/act/mk{}/hits", self.tag), &self.bob, "").await.1.contains(&key(object))
    }

    /// Delete `child` as alice, run `between` while no lock is held, then fire the hook with what the
    /// delete handed back. Returns whether the delete's own event set admits bob.
    fn delete_then(&self, child: &str, between: impl FnOnce()) -> bool {
        let mut rx = self.exec.event_bus().subscribe_subtree(&self.root());
        let handed = self
            .exec
            .ctx
            .object_delete_locked(
                child,
                &alice(),
                crate::wasm_exec::CascadeMode::None,
                None,
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .expect("alice may delete")
            .expect("an object was deleted");
        between();
        on_object_delete(self.exec.ctx(), child, Some("alice"), handed);
        let ev = rx.try_recv().expect("the onDelete event was published");
        assert_eq!((ev.name.as_str(), ev.topic.as_str()), ("onDelete", child));
        ev.pre_delete_read.as_deref().expect("the event carries its read set").admits(&registrant_principal("bob"))
    }
}

macro_rules! each_backend {
    ($rig:ident, $body:block) => {{
        let Some(runner) = have_runner() else { return };
        for b in backends() {
            eprintln!("backend: {}", b.name);
            let $rig = Rig::on(b.store.clone(), &runner).await;
            $body
        }
    }};
}

/// The registrant could read the object when it was deleted, and the anchor is then tightened before
/// the hook runs: the carried set admits bob, so the hook fires.
#[tokio::test]
async fn hook_fires_on_the_carried_set_when_the_anchor_tightens_after_the_delete() {
    each_backend!(rig, {
        rig.set_anchor(&["sub:alice", "sub:bob"]);
        let control = rig.seed_child("control");
        assert!(rig.delete_then(&control, || {}), "control: the event set admits bob");
        assert!(rig.fired(&control).await, "control: an unchanged anchor fires the hook");

        let child = rig.seed_child("tightened");
        let admitted = rig.delete_then(&child, || rig.set_anchor(&["sub:alice"]));
        assert!(admitted, "the event's carried set admits bob: he could read it at the delete");
        assert!(
            rig.fired(&child).await,
            "the hook must decide on the carried set, not on the anchor as it is after the delete"
        );
    });
}

/// The registrant could NOT read the object when it was deleted, and the anchor is then opened (or
/// removed) before the hook runs: the carried set refuses bob, so the hook must not run.
#[tokio::test]
async fn hook_is_refused_on_the_carried_set_when_the_anchor_opens_after_the_delete() {
    each_backend!(rig, {
        rig.set_anchor(&["sub:alice"]);
        let control = rig.seed_child("control");
        assert!(!rig.delete_then(&control, || {}), "control: the event set refuses bob");
        assert!(!rig.fired(&control).await, "control: an unchanged anchor skips the hook");

        rig.set_anchor(&["sub:alice", "sub:bob"]);
        let admitted_child = rig.seed_child("admitted");
        assert!(rig.delete_then(&admitted_child, || {}), "positive control: the set admits bob");
        assert!(rig.fired(&admitted_child).await, "positive control: the hook fires when the set admits bob");

        for (name, open) in [("widened", true), ("removed", false)] {
            rig.set_anchor(&["sub:alice"]);
            let child = rig.seed_child(name);
            let admitted = rig.delete_then(&child, || {
                if open {
                    rig.set_anchor(&["public"]);
                } else {
                    rig.exec.ctx().store.delete_attrs(&rig.root()).expect("remove the anchor");
                }
            });
            assert!(!admitted, "[{name}] the event's carried set refuses bob");
            assert!(!rig.fired(&child).await, "[{name}] a later change to the anchor must not widen the hook's read");
        }
    });
}

/// What the delete hands the hook gate is the read set, not the object: the object's body is never in it.
#[test]
fn object_delete_locked_hands_back_the_read_set_and_not_the_object() {
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let mut exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        exec.set_policy_inheritance(true);
        let mut a = BTreeMap::new();
        a.insert("$owner".to_string(), Value::from("alice"));
        a.insert("$policy".to_string(), Value::from(policy(true, &["sub:alice", "sub:bob"])));
        exec.ctx().store.put_attrs("anch", &a).expect("anchor");
        let mut c = BTreeMap::new();
        c.insert("$owner".to_string(), Value::from("alice"));
        c.insert("k".to_string(), Value::from("secret-body"));
        exec.ctx().store.put_attrs("anch/c", &c).expect("child");
        let handed = exec
            .ctx
            .object_delete_locked(
                "anch/c",
                &alice(),
                crate::wasm_exec::CascadeMode::None,
                None,
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .expect("alice may delete")
            .expect("an object was deleted");
        let want = crate::policy::PreDeleteRead::from_atoms(vec![
            crate::policy::ReadAtom::Sub("alice".into()),
            crate::policy::ReadAtom::Sub("bob".into()),
        ]);
        assert_eq!(*handed, want, "the anchor's read list is what comes back");
    }
}

/// A read set over the event cap withholds the event (an empty set rides it) but the hook still
/// decides on the full set: a registrant it admits is run.
#[tokio::test]
async fn an_over_cap_set_withholds_the_event_but_the_hook_still_fires_for_an_admitted_registrant() {
    each_backend!(rig, {
        let mut read: Vec<String> = (0..)
            .map(|i| format!("sub:filler-reader-{i:06}"))
            .take(crate::events::max_event_data_bytes() / 16)
            .collect();
        read.push("sub:alice".into());
        read.push("sub:bob".into());
        let refs: Vec<&str> = read.iter().map(String::as_str).collect();
        rig.set_anchor(&refs);
        let child = rig.seed_child("huge");
        let mut rx = rig.exec.event_bus().subscribe_subtree(&rig.root());
        rig.exec
            .object_delete(&child, &alice(), crate::wasm_exec::CascadeMode::None, None)
            .expect("the delete succeeds");
        let ev = rx.try_recv().expect("the onDelete is still published");
        let carried = ev.pre_delete_read.as_deref().expect("a set rides the event");
        assert!(
            !carried.admits(&registrant_principal("bob")),
            "the event carries the empty set, so no subscriber sees it"
        );
        assert!(rig.fired(&child).await, "the hook decides on the full set, which admits bob");
    });
}
