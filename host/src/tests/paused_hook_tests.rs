//! restact#254 Task C1 (ADR-0111 D4): a PAUSED lifecycle hook.
//!
//! `paused` is server state on a deployment that only `admin-reown` sets (Task C3/C4). A paused
//! hook is not fired for a data-plane mutation, resolution does not continue to an ancestor hook,
//! and it stays invocable by every other route (direct, scheduled, composed). `GET …/meta` shows
//! `verb.paused: true`; discovery never does. Only an owner CODE act (`PUT …/code`, rollback,
//! re-registration) clears it; a policy or props rewrite carries it; a store reload keeps it.
//!
//! Nothing sets `paused` on this branch, so every test SEEDS it through the store (read the
//! record, add `"paused": true` as JSON, write it back, reload the route). `DeploymentRecord`
//! has no `deny_unknown_fields`, so this compiles with no production change, and the member is
//! silently dropped on a branch without Task C2. Each test therefore asserts a precondition that
//! is FALSE without the feature (`meta` shows `paused`, and a create does not fire the hook)
//! before it checks the behaviour under test: that is the vacuity guard. Test 14 is the one
//! intentional regression pin.
//!
//! The hooks are JavaScript verbs, so the js-runner artifact is required: a test skips with a
//! note when it is absent, and panics when `RESTACT_REQUIRE_JS=1`. The runner is found at
//! `RESTACT_JS_RUNNER_WASM`, else at the repo-relative build path.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{DeploymentRecord, Store};
use crate::tests::grants_tests::{backends, state_on, token, uniq};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// The `have_runner()` pattern, copied locally: `None` (skip) when absent, a panic when
/// `RESTACT_REQUIRE_JS=1`.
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

/// Percent-encode the braces of a pattern route for use in a URL path.
fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

struct Resp {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn raw(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, ctype: Option<&str>, body: &str) -> Resp {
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
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, text, json }
}

/// A marker hook: records `LABEL_<object>` on `mk<tag>/hits` (as whoever it runs as) and returns
/// `ran:<subject>`. Tolerates direct invocation (empty input) and a refused write, so the same
/// body serves the direct, scheduled and composed tests. `version` makes the source (and so its
/// sha) differ between deploys.
fn marker(tag: &str, label: &str, version: u32) -> String {
    format!(
        r#"function invoke(i){{
  var e = {{}}; try {{ e = JSON.parse(i); }} catch (x) {{}}
  var o = String(e.object || e.target || "direct").replace(/[^A-Za-z0-9]/g, "_");
  try {{ obj.setAt("mk{tag}/hits", "{label}_" + o, String(caller.subject())); }} catch (x) {{}}
  return "ran:" + String(caller.subject());
}}
// v{version}
"#
    )
}

struct Fx {
    st: Arc<AppState>,
    runner: String,
    tag: String,
    bob: String,
    alice: String,
}

impl Fx {
    fn on(store: Arc<dyn Store>, runner: &str, tag: Option<&str>) -> Fx {
        let st = state_on(store);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag = tag.map(str::to_string).unwrap_or_else(|| {
            uniq("p").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
        });
        Fx { st, runner: runner.to_string(), tag, bob: token("bob"), alice: token("alice") }
    }

    /// A second state over the SAME store: a fresh executor that loads its registry from it.
    fn reloaded(&self) -> Fx {
        let mut fx = Fx::on(self.st.store.clone(), &self.runner, Some(&self.tag));
        fx.bob = self.bob.clone();
        fx.alice = self.alice.clone();
        fx
    }

    /// What a verb owned by `owner` sees for `caller` under this fixture's key.
    fn pw(&self, owner: &str, caller: &str) -> String {
        crate::tests::test_support::pw(self.st.store.as_ref(), owner, caller)
    }

    /// The hook object root, e.g. `pw<tag>`.
    fn root(&self, base: &str) -> String {
        format!("{base}{}", self.tag)
    }

    /// Bob registers a JS action under `route` (a pattern route like `pw<tag>/{id}:onCreate`).
    async fn deploy(&self, route: &str, src: &str, extra: &str) -> Resp {
        let q = format!("verb={route}&kind=action&object=allow&lang=text/javascript&wall_ms=30000{extra}");
        raw(&self.st, "POST", &format!("/act/modules?{q}"), &self.bob, Some("text/javascript"), src).await
    }

    async fn deploy_ok(&self, route: &str, src: &str) {
        let r = self.deploy(route, src, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route}: {}", r.text);
    }

    async fn put_code(&self, route: &str, src: &str) -> Resp {
        raw(&self.st, "PUT", &format!("/act/{}/code", enc(route)), &self.bob, Some("text/javascript"), src).await
    }

    /// Alice creates the object at `path`, readable by the hooks' registrant.
    async fn create(&self, path: &str) -> StatusCode {
        raw(
            &self.st,
            "PUT",
            &format!("/act/{path}"),
            &self.alice,
            Some("application/json"),
            r#"{"k":"v","$policy":{"read":["public"]}}"#,
        )
        .await
        .status
    }

    /// The marker object's text as bob (empty when nothing has fired yet).
    async fn hits(&self) -> String {
        raw(&self.st, "GET", &format!("/act/mk{}/hits", self.tag), &self.bob, None, "").await.text
    }

    async fn fired(&self, label: &str, object: &str) -> bool {
        let key = format!("{label}_{}", object.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        self.hits().await.contains(&key)
    }

    async fn meta(&self, route: &str) -> Value {
        let r = raw(&self.st, "GET", &format!("/act/{}/meta", enc(route)), &self.bob, None, "").await;
        assert_eq!(r.status, StatusCode::OK, "meta {route}: {}", r.text);
        r.json
    }

    /// Seed `paused: true` through the store, then reload the route in the live executor.
    fn seed_paused(&self, route: &str) {
        let rec = self.st.store.deployment(route).expect("read record").expect("deployment record");
        let mut v = serde_json::to_value(&rec).expect("record to json");
        v["paused"] = json!(true);
        let rec: DeploymentRecord = serde_json::from_value(v).expect("record from json");
        self.st.store.put_deployment(&rec).expect("write paused record");
        self.st.exec.reload_route(route);
    }

    /// The paused precondition, false without the feature: `meta` shows it AND a create does not
    /// fire the hook (`object` must be a path not yet created).
    async fn assert_paused(&self, route: &str, label: &str, object: &str) {
        let meta = self.meta(route).await;
        assert_eq!(meta["paused"], json!(true), "precondition: meta shows paused: {meta}");
        assert!(meta["verb"].get("paused").is_none(), "paused is a meta member, never inside verb: {meta}");
        assert_eq!(self.create(object).await, StatusCode::CREATED);
        assert!(!self.fired(label, object).await, "precondition: the paused hook must not fire: {}", self.hits().await);
    }

    async fn assert_resumed(&self, route: &str, label: &str, object: &str) {
        let meta = self.meta(route).await;
        assert!(meta.get("paused").is_none(), "meta must carry no `paused` member: {meta}");
        assert_eq!(self.create(object).await, StatusCode::CREATED);
        assert!(self.fired(label, object).await, "the resumed hook must fire for {object}: {}", self.hits().await);
    }
}

macro_rules! each_backend {
    ($fx:ident, $body:block) => {{
        let Some(runner) = have_runner() else { return };
        for b in backends() {
            eprintln!("backend: {}", b.name);
            let $fx = Fx::on(b.store.clone(), &runner, None);
            $body
        }
    }};
}

// 1
async fn paused_hook_is_not_fired() {
    each_backend!(fx, {
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        // Control: unpaused, a create fires it.
        let p0 = format!("{}/0", fx.root("pw"));
        assert_eq!(fx.create(&p0).await, StatusCode::CREATED);
        assert!(fx.fired("h", &p0).await, "control: the unpaused hook fires: {}", fx.hits().await);
        fx.seed_paused(&route);
        let p1 = format!("{}/1", fx.root("pw"));
        fx.assert_paused(&route, "h", &p1).await;
    });
}

// 2
async fn paused_hook_does_not_fall_through_to_an_ancestor_hook() {
    each_backend!(fx, {
        let far = format!("{}:onCreate", fx.root("pa"));
        let near = format!("{}/b/{{id}}:onCreate", fx.root("pa"));
        fx.deploy_ok(&far, &marker(&fx.tag, "far", 1)).await;
        fx.deploy_ok(&near, &marker(&fx.tag, "near", 1)).await;
        let p1 = format!("{}/b/1", fx.root("pa"));
        assert_eq!(fx.create(&p1).await, StatusCode::CREATED);
        assert!(fx.fired("near", &p1).await, "control: the nearer hook runs: {}", fx.hits().await);
        assert!(!fx.fired("far", &p1).await, "control: only the nearer hook runs: {}", fx.hits().await);
        fx.seed_paused(&near);
        let p2 = format!("{}/b/2", fx.root("pa"));
        fx.assert_paused(&near, "near", &p2).await;
        assert!(
            !fx.fired("far", &p2).await,
            "a paused hook must not fall through to the ancestor hook: {}",
            fx.hits().await
        );
    });
}

// 3
async fn paused_hook_direct_invocation_runs_as_caller() {
    each_backend!(fx, {
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        let pol = raw(
            &fx.st,
            "PUT",
            &format!("/act/{}/policy", enc(&route)),
            &fx.bob,
            Some("application/json"),
            r#"{"execute":["owner","sub:carol"]}"#,
        )
        .await;
        assert_eq!(pol.status, StatusCode::NO_CONTENT, "{}", pol.text);
        fx.seed_paused(&route);
        let p1 = format!("{}/1", fx.root("pw"));
        fx.assert_paused(&route, "h", &p1).await;
        let r = raw(&fx.st, "POST", &format!("/act/{}/9:onCreate", fx.root("pw")), &token("carol"), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "a direct invocation still works: {}", r.text);
        assert!(
            r.text.contains(&fx.pw("bob", "carol")),
            "and runs as the caller (as bob's hook names carol): {}",
            r.text
        );
    });
}

// 4
async fn paused_hook_scheduled_invocation_unaffected() {
    each_backend!(fx, {
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        fx.seed_paused(&route);
        fx.assert_paused(&route, "h", &format!("{}/1", fx.root("pw"))).await;
        let target = format!("{}/5:onCreate", fx.root("pw"));
        let r = raw(
            &fx.st,
            "POST",
            "/act/schedules",
            &fx.bob,
            Some("application/json"),
            &json!({"target": target, "intervalSeconds": 10}).to_string(),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "register the schedule: {}", r.text);
        let t0 = crate::store::now_unix();
        assert_eq!(crate::registrations::fire_due_schedules(&fx.st, t0 + 10).await, 1);
        fx.st.regs.firings_idle().await;
        assert!(
            fx.fired("h", &target).await,
            "the schedule ran the paused hook as its registrant: {}",
            fx.hits().await
        );
        assert!(fx.hits().await.contains(&fx.pw("bob", "bob")), "as bob: {}", fx.hits().await);
    });
}

// 5
async fn paused_hook_composed_invocation_unaffected() {
    each_backend!(fx, {
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        let wrap = format!("cp{}:wrap", fx.tag);
        let src = format!(r#"function invoke(i){{ return compose("{}/7:onCreate", ""); }}"#, fx.root("pw"));
        let r = fx.deploy(&wrap, &src, "&calls=*:onCreate").await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        fx.seed_paused(&route);
        fx.assert_paused(&route, "h", &format!("{}/1", fx.root("pw"))).await;
        let r = raw(&fx.st, "POST", &format!("/act/cp{}:wrap", fx.tag), &fx.bob, None, "").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(
            r.text.contains(&format!("ran:{}", fx.pw("bob", "bob"))),
            "composition gets the paused hook's result: {}",
            r.text
        );
    });
}

// 6
async fn paused_hook_meta_shows_paused_and_discovery_does_not() {
    each_backend!(fx, {
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        let plain = format!("{}/{{id}}:onChange", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        fx.deploy_ok(&plain, &marker(&fx.tag, "c", 1)).await;
        fx.seed_paused(&route);
        let meta = fx.meta(&route).await;
        assert_eq!(meta["paused"], json!(true), "meta of the paused hook: {meta}");
        assert!(meta["verb"].get("paused").is_none(), "paused stays out of the discovery descriptor: {meta}");
        let other = fx.meta(&plain).await;
        assert!(other.get("paused").is_none(), "an unpaused verb's meta has no `paused`: {other}");
        let d = raw(&fx.st, "GET", "/.well-known/restact", &fx.bob, None, "").await;
        assert_eq!(d.status, StatusCode::OK, "{}", d.text);
        assert!(d.text.contains(&fx.root("pw")), "the paused route is in discovery: {}", d.text);
        assert!(!d.text.contains("\"paused\""), "discovery must not carry `paused` anywhere");
    });
}

/// Shared body of tests 7-9: pause, assert the precondition, run the owner `act`, assert resumed.
async fn resume_by(act: &str) {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let fx = Fx::on(b.store.clone(), &runner, None);
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        let v1 = marker(&fx.tag, "h", 1);
        let v2 = marker(&fx.tag, "h", 2);
        fx.deploy_ok(&route, &v1).await;
        if act == "rollback" {
            assert_eq!(fx.put_code(&route, &v2).await.status, StatusCode::NO_CONTENT);
        }
        fx.seed_paused(&route);
        fx.assert_paused(&route, "h", &format!("{}/1", fx.root("pw"))).await;
        match act {
            "code" => {
                let r = fx.put_code(&route, &v2).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
            }
            "rollback" => {
                let h = raw(&fx.st, "GET", &format!("/act/{}/history", enc(&route)), &fx.bob, None, "").await;
                let v1_sha = crate::store::sha256_hex(v1.as_bytes());
                let entry = h.json["history"]
                    .as_array()
                    .and_then(|a| a.iter().find(|e| e["sourceSha256"] == json!(v1_sha)).cloned())
                    .unwrap_or_else(|| panic!("v1 in the history ring: {}", h.text));
                let body =
                    json!({"sha256": entry["sha256"], "sourceSha256": v1_sha, "sourceMediaType": "text/javascript"});
                let r = raw(
                    &fx.st,
                    "POST",
                    &format!("/act/{}/rollback", enc(&route)),
                    &fx.bob,
                    Some("application/json"),
                    &body.to_string(),
                )
                .await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
            }
            _ => {
                let r = fx.deploy(&route, &v1, "").await;
                assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
            }
        }
        fx.assert_resumed(&route, "h", &format!("{}/2", fx.root("pw"))).await;
    }
}

// 7
async fn paused_cleared_by_code_put() {
    resume_by("code").await;
}

// 8
async fn paused_cleared_by_rollback() {
    resume_by("rollback").await;
}

// 9
async fn paused_cleared_by_reregistration() {
    resume_by("reregister").await;
}

/// Shared body of tests 10-12: pause, run a non-code owner write, assert still paused.
async fn carried_by(act: &str) {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let fx = Fx::on(b.store.clone(), &runner, None);
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        fx.seed_paused(&route);
        fx.assert_paused(&route, "h", &format!("{}/1", fx.root("pw"))).await;
        let url = |what: &str| format!("/act/{}/{what}", enc(&route));
        let r = match act {
            "policy" => {
                raw(&fx.st, "PUT", &url("policy"), &fx.bob, Some("application/json"), r#"{"execute":"public"}"#).await
            }
            "resave" => {
                let g = raw(&fx.st, "GET", &url("policy"), &fx.bob, None, "").await;
                assert_eq!(g.status, StatusCode::OK, "{}", g.text);
                raw(&fx.st, "PUT", &url("policy"), &fx.bob, Some("application/json"), &g.text).await
            }
            _ => {
                raw(
                    &fx.st,
                    "PUT",
                    &url("props"),
                    &fx.bob,
                    Some("application/json"),
                    r#"{"dataProperties":[{"name":"count","scope":"shared"}]}"#,
                )
                .await
            }
        };
        assert_eq!(r.status, StatusCode::NO_CONTENT, "the {act} write: {}", r.text);
        let meta = fx.meta(&route).await;
        assert_eq!(meta["paused"], json!(true), "still paused after a {act} write: {meta}");
        // The DURABLE record carries it too (the process-isolation worker, PostgreSQL peers and
        // the next restart read this, not the in-memory registry).
        let rec = fx.st.store.deployment(&route).expect("read record").expect("deployment record");
        assert!(rec.paused, "durable record still paused after a {act} write");
        assert!(fx.reloaded().meta(&route).await["paused"] == json!(true), "reload after a {act} write");
        let p2 = format!("{}/2", fx.root("pw"));
        assert_eq!(fx.create(&p2).await, StatusCode::CREATED);
        assert!(!fx.fired("h", &p2).await, "and still not fired: {}", fx.hits().await);
    }
}

// 10
async fn paused_carried_by_policy_write() {
    carried_by("policy").await;
}

// 11
async fn paused_carried_by_unchanged_policy_resave() {
    carried_by("resave").await;
}

// 12
async fn paused_carried_by_props_write() {
    carried_by("props").await;
}

// 10b: a policy PUT at an INSTANCE path of a paused hook creates nothing there, so no unpaused copy can fire.
async fn paused_hook_gets_no_copy_from_an_instance_path_policy_write() {
    each_backend!(fx, {
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        fx.seed_paused(&route);
        let inst = format!("{}/7:onCreate", fx.root("pw"));
        let r = raw(
            &fx.st,
            "PUT",
            &format!("/act/{}/policy", enc(&inst)),
            &fx.bob,
            Some("application/json"),
            r#"{"execute":"public"}"#,
        )
        .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "instance policy write: {}", r.text);
        assert!(fx.st.store.deployment(&inst).expect("read record").is_none(), "nothing is stored at the instance");
        let meta = fx.meta(&inst).await;
        assert_eq!(meta["paused"], json!(true), "the inherited hook is still paused: {meta}");
        let obj = format!("{}/7", fx.root("pw"));
        assert_eq!(fx.create(&obj).await, StatusCode::CREATED);
        assert!(!fx.fired("h", &obj).await, "the paused hook must not fire: {}", fx.hits().await);
    });
}

// 13
async fn paused_survives_a_store_reload() {
    each_backend!(fx, {
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        fx.seed_paused(&route);
        fx.assert_paused(&route, "h", &format!("{}/1", fx.root("pw"))).await;
        // A NEW state over the same store: a fresh executor that loads the registry from it.
        let fx2 = fx.reloaded();
        fx2.assert_paused(&route, "h", &format!("{}/2", fx.root("pw"))).await;
    });
}

// 14
/// REGRESSION PIN: intentionally green without the feature. A fresh deploy is never paused.
async fn paused_new_verb_is_never_paused() {
    each_backend!(fx, {
        let route = format!("{}/{{id}}:onCreate", fx.root("pw"));
        fx.deploy_ok(&route, &marker(&fx.tag, "h", 1)).await;
        let meta = fx.meta(&route).await;
        assert!(meta.get("paused").is_none(), "a fresh deploy's meta has no `paused`: {meta}");
        let p1 = format!("{}/1", fx.root("pw"));
        assert_eq!(fx.create(&p1).await, StatusCode::CREATED);
        assert!(fx.fired("h", &p1).await, "and it fires: {}", fx.hits().await);
    });
}

#[test]
fn paused_hook_firing_invocation_and_visibility_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        paused_hook_is_not_fired,
        paused_hook_does_not_fall_through_to_an_ancestor_hook,
        paused_hook_direct_invocation_runs_as_caller,
        paused_hook_scheduled_invocation_unaffected,
        paused_hook_composed_invocation_unaffected,
        paused_hook_meta_shows_paused_and_discovery_does_not,
    );
}

#[test]
fn paused_hook_clear_and_carry_write_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        paused_cleared_by_code_put,
        paused_cleared_by_rollback,
        paused_cleared_by_reregistration,
        paused_carried_by_policy_write,
        paused_carried_by_unchanged_policy_resave,
        paused_carried_by_props_write,
    );
}

#[test]
fn paused_hook_inheritance_reload_and_new_verb_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        paused_hook_gets_no_copy_from_an_instance_path_policy_write,
        paused_survives_a_store_reload,
        paused_new_verb_is_never_paused,
    );
}
