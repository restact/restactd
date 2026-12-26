//! restact#984: a lifecycle hook runs the definition its authority was resolved from.
//!
//! `fire_hook` resolves the hook once and decides its owner, pause state, stamp, read gate,
//! quota and fuel from that definition. The code it then runs must be that same definition,
//! not whatever the route resolves to a moment later. A test-only seam
//! ([`after_lookup`], called by `fire_hook` between its lookup and the run) lets the test deploy
//! a MORE SPECIFIC hook, owned by someone else, in exactly that window.
//!
//! The hooks are JavaScript verbs, so the js-runner artifact is required: a test skips with a
//! note when it is absent, and panics when `RESTACT_REQUIRE_JS=1`.

use std::cell::RefCell;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::Policy;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

thread_local! {
    /// The one-shot callback `fire_hook` runs between its lookup and the run (test only).
    static SEAM: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// Called by `fire_hook` (under `#[cfg(test)]`) after it has resolved and checked the hook.
pub(crate) fn after_lookup() {
    if let Some(f) = SEAM.with(|s| s.borrow_mut().take()) {
        f();
    }
}

thread_local! {
    /// Second one-shot seam: `invoke` / `invoke_metered` call it after the kind check, before the run.
    static SEAM_INVOKE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// Called by `Executor::invoke` and `invoke_metered` (under `#[cfg(test)]`) after resolving and
/// checking the verb kind, before running the tree.
pub(crate) fn after_kind_check() {
    if let Some(f) = SEAM_INVOKE.with(|s| s.borrow_mut().take()) {
        f();
    }
}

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

async fn raw(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    ctype: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// A hook that records `<label>_<object>` = its runtime `caller.subject()` on `mk<tag><label>/hits`.
fn marker(tag: &str, label: &str) -> String {
    format!(
        r#"function invoke(i){{
  var e = {{}}; try {{ e = JSON.parse(i); }} catch (x) {{}}
  var o = String(e.object || "direct").replace(/[^A-Za-z0-9]/g, "_");
  try {{ obj.setAt("mk{tag}{label}/hits", "{label}_" + o, String(caller.subject())); }} catch (x) {{}}
  return "ran";
}}
"#
    )
}

fn key(label: &str, object: &str) -> String {
    format!("{label}_{}", object.replace(|c: char| !c.is_ascii_alphanumeric(), "_"))
}

fn opts_for(owner: &str) -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: Default::default(),
        source_media_type: "text/javascript".to_string(),
        policy: Policy::default_for(owner),
        grant_compose: false,
        grant_data: true,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

/// bob owns an ancestor `onChange` hook; carol (standing in for an object owner who may deploy there) deploys a more
/// specific hook on it in the window between `fire_hook`'s lookup and its run. The firing in
/// flight runs bob's definition under bob; carol's definition fires on the NEXT write, under carol.
#[tokio::test]
async fn a_hook_runs_the_definition_its_authority_was_resolved_from() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let store = b.store.clone();
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, &runner);
        let tag = uniq("h").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let (alice, bob) = (token("alice"), token("bob"));
        let root = format!("hd{tag}");

        // bob's ancestor hook.
        let far = format!("{root}:onChange");
        let q = format!("verb={far}&kind=action&object=allow&lang=text/javascript&wall_ms=30000");
        let (code, text) =
            raw(&st, "POST", &format!("/act/modules?{q}"), &bob, Some("text/javascript"), &marker(&tag, "orig")).await;
        assert_eq!(code, StatusCode::CREATED, "deploy {far}: {text}");

        let (o1, o2) = (format!("{root}/b/1"), format!("{root}/b/2"));
        for o in [&o1, &o2] {
            // Both hook registrants have to read the object for their hooks to run.
            let body = r#"{"k":"v","$policy":{"read":["public"]}}"#;
            let (code, text) = raw(&st, "PUT", &format!("/act/{o}"), &alice, Some("application/json"), body).await;
            assert_eq!(code, StatusCode::CREATED, "{text}");
        }
        // Each definition records on an object of its own, owned by whoever it ran as, so read each
        // as both registrants.
        let carol = token("carol");
        let hits = || async {
            let mut all = String::new();
            for label in ["orig", "swap"] {
                for who in [&bob, &carol] {
                    all.push_str(&raw(&st, "GET", &format!("/act/mk{tag}{label}/hits"), who, None, "").await.1);
                }
            }
            all
        };

        // Control: with nothing swapped in, bob's definition fires, as bob.
        crate::wasm_exec::fire_hook(exec.ctx(), &o1, "onChange", serde_json::json!({"object": o1}), None, None);
        let h = hits().await;
        let pw = |o: &str, c: &str| crate::tests::test_support::pw(b.store.as_ref(), o, c);
        assert!(
            h.contains(&format!("\"{}\":\"{}\"", key("orig", &o1), pw("bob", "bob"))),
            "control: bob's hook fires as bob: {h}"
        );

        // Arm the seam: carol deploys a more specific hook after the lookup.
        let near = format!("{root}/b/{{id}}:onChange");
        let (e2, near2, src) = (exec.clone(), near.clone(), marker(&tag, "swap"));
        SEAM.with(|s| {
            *s.borrow_mut() = Some(Box::new(move || {
                e2.deploy_source(&near2, src.as_bytes(), opts_for("carol")).expect("seam deploy");
            }));
        });
        crate::wasm_exec::fire_hook(exec.ctx(), &o2, "onChange", serde_json::json!({"object": o2}), None, None);
        assert!(
            SEAM.with(|s| s.borrow().is_none()),
            "the seam fired: fire_hook must call after_lookup between its lookup and its run"
        );

        let h = hits().await;
        assert!(
            h.contains(&key("orig", &o2)),
            "the definition that was resolved and checked must be the one that runs: {h}"
        );
        assert!(
            !h.contains(&key("swap", &o2)),
            "a definition deployed after the lookup must not run under the earlier owner's authority: {h}"
        );

        // The swapped-in definition is live: it fires on the next write, under its own owner.
        crate::wasm_exec::fire_hook(exec.ctx(), &o2, "onChange", serde_json::json!({"object": o2}), None, None);
        let h = hits().await;
        assert!(
            h.contains(&format!("\"{}\":\"{}\"", key("swap", &o2), pw("carol", "carol"))),
            "the new hook fires on the next write, as carol: {h}"
        );
    }
}

/// alice owns a FUNCTION at an ancestor; a GET-shaped call (required kind `Function`) passes the
/// kind check against it. In the window before the run, carol deploys a more specific ACTION on
/// the same object. The call must answer from the function that was checked; the action (which
/// writes a marker) must not run as the root under the caller's principal.
#[tokio::test]
async fn an_invocation_runs_the_definition_its_kind_was_checked_against() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        for metered in [false, true] {
            eprintln!("backend: {} metered={metered}", b.name);
            let store = b.store.clone();
            let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
            let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
            let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
            st.store = store;
            let st = Arc::new(st);
            crate::bootstrap::bootstrap_js_runner(&st, &runner);
            let tag = uniq("i").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
            let root = format!("ix{tag}");
            let alice = crate::wasm_exec::registrant_principal("alice");

            let mut fopts = opts_for("alice");
            fopts.kind = VerbKind::Function;
            fopts.grant_data = false;
            exec.deploy_source(&format!("{root}:probe"), b"function invoke(i){ return 'orig-ran'; }", fopts)
                .expect("deploy function");

            let run = |required: Option<VerbKind>, route: &str| -> Result<Vec<u8>, crate::wasm_exec::InvokeError> {
                if metered {
                    exec.invoke_metered(route, required, &alice, Vec::new()).0
                } else {
                    exec.invoke(route, required, &alice, Vec::new())
                }
            };
            let hits = || async {
                let mut all = String::new();
                for label in ["orig", "swap"] {
                    all.push_str(
                        &raw(&st, "GET", &format!("/act/mk{tag}{label}/hits"), &token("alice"), None, "").await.1,
                    );
                }
                all
            };
            let route = format!("{root}/b/1:probe");

            // Control: nothing swapped in, the function answers.
            let out = run(Some(VerbKind::Function), &route).expect("control invoke");
            assert_eq!(String::from_utf8_lossy(&out), "orig-ran", "control: the function answers");

            let (e2, near, src) = (exec.clone(), format!("{root}/b/{{id}}:probe"), marker(&tag, "swap"));
            SEAM_INVOKE.with(|s| {
                *s.borrow_mut() = Some(Box::new(move || {
                    e2.deploy_source(&near, src.as_bytes(), opts_for("carol")).expect("seam deploy");
                }));
            });
            let out = run(Some(VerbKind::Function), &route);
            assert!(SEAM_INVOKE.with(|s| s.borrow().is_none()), "the seam fired: the call must reach after_kind_check");
            let h = hits().await;
            assert!(!h.contains("swap_"), "an action deployed after the kind check must not run as the root: {h}");
            let out = out.expect("the checked function's call succeeds");
            assert_eq!(
                String::from_utf8_lossy(&out),
                "orig-ran",
                "the answer comes from the definition that was checked"
            );

            // The action is live: invoked as an action it runs and writes its marker.
            let out = run(Some(VerbKind::Action), &route).expect("action invoke");
            assert_eq!(String::from_utf8_lossy(&out), "ran", "control: the swapped-in action is deployed");
            let h = hits().await;
            let swap_as_alice = crate::tests::test_support::pw(b.store.as_ref(), "carol", "alice");
            assert!(
                h.contains(&format!("\"{}\":\"{swap_as_alice}\"", key("swap", "direct"))),
                "the action writes its marker when invoked as an action: {h}"
            );
        }
    }
}
