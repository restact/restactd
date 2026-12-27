//! restact#307 (ADR-0120 D8): a lifecycle hook whose REGISTRANT cannot read the
//! object it fires for is skipped.
//!
//! Today `fire_hook` has no read gate, so a hook deployed on an ancestor pattern receives an
//! event (path, payload) for every object under it, whatever that object's `$policy` says. Each
//! test here asserts the hook does NOT run (its marker write is absent) and, where a log line is
//! pinned, the single `warn` the gate emits. Every refusal test has a control in the same body
//! that proves the hook DOES fire when the registrant can read, so a harness fault (no runner,
//! hook never deployed, route renamed) cannot pass as a skip.
//!
//! The hooks are JavaScript verbs, so the js-runner artifact is required: a test skips with a
//! note when it is absent, and panics when `RESTACT_REQUIRE_JS=1`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

use crate::app_state::AppState;
use crate::store::{DeploymentRecord, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::grants_tests::{backends, token, token_with, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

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

struct Resp {
    status: StatusCode,
    text: String,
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
    Resp { status, text: String::from_utf8_lossy(&bytes).to_string() }
}

/// A marker hook: records `LABEL_<object>` on `mk<tag>/hits` as whoever it runs as.
fn marker(tag: &str, label: &str) -> String {
    format!(
        r#"function invoke(i){{
  var e = {{}}; try {{ e = JSON.parse(i); }} catch (x) {{}}
  var o = String(e.object || "direct").replace(/[^A-Za-z0-9]/g, "_");
  try {{ obj.setAt("mk{tag}/hits", "{label}_" + o, String(caller.subject())); }} catch (x) {{}}
  return "ran";
}}
"#
    )
}

fn key(label: &str, object: &str) -> String {
    format!("{label}_{}", object.replace(|c: char| !c.is_ascii_alphanumeric(), "_"))
}

struct Gx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    tag: String,
    alice: String,
    bob: String,
}

#[derive(Clone, Copy, Default)]
struct Opts {
    atomic: bool,
    /// `Some(n)`: a per-principal fuel cap of `n` (a tiny, deterministic quota).
    fuel_cap: Option<u64>,
}

impl Gx {
    fn on(store: Arc<dyn Store>, runner: &str, o: Opts) -> Gx {
        Gx::with_bob(store, runner, o, token("bob"))
    }

    fn with_bob(store: Arc<dyn Store>, runner: &str, o: Opts, bob: String) -> Gx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        if o.atomic {
            exec.set_atomic_invocation(true);
        }
        if o.fuel_cap.is_some() {
            exec.set_quotas(o.fuel_cap, None);
        }
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag = uniq("g").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Gx { st, exec, tag, alice: token("alice"), bob }
    }

    fn root(&self) -> String {
        format!("gt{}", self.tag)
    }

    async fn deploy_as(&self, who: &str, route: &str, src: &str, extra: &str) -> Resp {
        let q = format!("verb={route}&kind=action&object=allow&lang=text/javascript&wall_ms=30000{extra}");
        raw(&self.st, "POST", &format!("/act/modules?{q}"), who, Some("text/javascript"), src).await
    }

    async fn hook_as(&self, who: &str, route: &str, label: &str, marker_tag: &str) {
        let r = self.deploy_as(who, route, &marker(marker_tag, label), "").await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route}: {}", r.text);
    }

    /// Bob's hook, marker on `mk<tag>/hits`.
    async fn hook(&self, route: &str, label: &str) {
        self.hook_as(&self.bob, route, label, &self.tag).await;
    }

    async fn put(&self, who: &str, path: &str, body: &str) -> StatusCode {
        raw(&self.st, "PUT", &format!("/act/{path}"), who, Some("application/json"), body).await.status
    }

    async fn delete(&self, who: &str, path: &str) -> StatusCode {
        raw(&self.st, "DELETE", &format!("/act/{path}"), who, None, "").await.status
    }

    async fn hits_of(&self, who: &str, tag: &str) -> String {
        raw(&self.st, "GET", &format!("/act/mk{tag}/hits"), who, None, "").await.text
    }

    async fn fired(&self, label: &str, object: &str) -> bool {
        self.hits_of(&self.bob, &self.tag).await.contains(&key(label, object))
    }

    /// Alice's object body with `$policy` reading `read` (and everything else owner-only).
    fn body(read: Value) -> String {
        json!({"k": "v0", "$policy": {"read": read, "write": ["owner"], "delete": ["owner"]}}).to_string()
    }

    /// Seed `paused: true` through the store, then reload the route (as paused_hook_tests does).
    fn seed_paused(&self, route: &str) {
        let rec = self.st.store.deployment(route).expect("read record").expect("deployment record");
        let mut v = serde_json::to_value(&rec).expect("record to json");
        v["paused"] = json!(true);
        let rec: DeploymentRecord = serde_json::from_value(v).expect("record from json");
        self.st.store.put_deployment(&rec).expect("write paused record");
        self.st.exec.reload_route(route);
    }
}

fn capture() -> (CaptureLayer, tracing::subscriber::DefaultGuard) {
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    (layer, guard)
}

/// Every captured `hook` record: (target, level, message).
fn hook_lines(layer: &CaptureLayer) -> Vec<(String, String, String)> {
    layer
        .events()
        .iter()
        .filter_map(|e| {
            let m = e.fields.get("message")?.clone();
            m.starts_with("[hook ").then(|| (e.target.clone(), e.level.clone(), m))
        })
        .collect()
}

macro_rules! each_backend {
    ($gx:ident, $opts:expr, $body:block) => {{
        let Some(runner) = have_runner() else { return };
        for b in backends() {
            eprintln!("backend: {}", b.name);
            let $gx = Gx::on(b.store.clone(), &runner, $opts);
            $body
        }
    }};
}

const READ_ALICE: &str = r#"["sub:alice"]"#;
/// A body whose object every hook registrant here may read.
const OPEN: &str = r#"{"k":"v0","$policy":{"read":["public"]}}"#;

// 13
/// `onChange`: object `$policy` read `["sub:alice"]`, hook owner bob. The hook does not run, and
/// exactly one `warn` line names the definition route, `bob` and `reason=not-readable`, and
/// carries neither the concrete path nor the writer's subject.
async fn onchange_hook_is_skipped_when_its_registrant_cannot_read() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onChange", gx.root());
        gx.hook(&route, "chg").await;
        // Control: an open object fires the hook (the intercept is live).
        let open = format!("{}/0", gx.root());
        assert_eq!(gx.put(&gx.alice, &open, OPEN).await, StatusCode::CREATED);
        assert_eq!(gx.put(&gx.alice, &open, r#"{"k":"v1"}"#).await, StatusCode::NO_CONTENT);
        assert!(
            gx.fired("chg", &open).await,
            "control: the hook fires on a readable object: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );

        let obj = format!("{}/1", gx.root());
        assert_eq!(
            gx.put(&gx.alice, &obj, &Gx::body(serde_json::from_str(READ_ALICE).unwrap())).await,
            StatusCode::CREATED
        );
        let (layer, _g) = capture();
        assert_eq!(
            gx.put(&gx.alice, &obj, &Gx::body(serde_json::from_str(READ_ALICE).unwrap())).await,
            StatusCode::NO_CONTENT
        );
        assert!(!gx.fired("chg", &obj).await, "the hook must not run for an object its registrant cannot read");
        let lines = hook_lines(&layer);
        assert_eq!(lines.len(), 1, "exactly one hook record for the skipped hook: {lines:?}");
        let (target, level, msg) = &lines[0];
        assert_eq!(target, crate::telemetry::facade::TARGET_GUEST_WASM);
        assert_eq!(level, "WARN");
        assert_eq!(
            msg,
            &format!(
                "[hook {}/{{id}}:onChange] not fired: registrant 'bob' cannot read the object, reason=not-readable",
                gx.root()
            )
        );
        assert!(!msg.contains(&obj), "the line names the hook by its definition, never the object: {msg}");
        assert!(!msg.contains("alice"), "the line never carries the writer: {msg}");
    });
}

// 14
/// `onCreate` with the same policy is skipped, as with no `$policy` (the owner alone reads); it
/// fires on a public object.
async fn oncreate_hook_is_skipped_when_its_registrant_cannot_read() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onCreate", gx.root());
        gx.hook(&route, "cre").await;
        let open = format!("{}/0", gx.root());
        assert_eq!(gx.put(&gx.alice, &open, OPEN).await, StatusCode::CREATED);
        assert!(
            gx.fired("cre", &open).await,
            "a public object: the hook fires: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
        let bare = format!("{}/2", gx.root());
        assert_eq!(gx.put(&gx.alice, &bare, r#"{"k":"v"}"#).await, StatusCode::CREATED);
        assert!(!gx.fired("cre", &bare).await, "no $policy: skipped: {}", gx.hits_of(&gx.bob, &gx.tag).await);
        let obj = format!("{}/1", gx.root());
        assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(json!(["sub:alice"]))).await, StatusCode::CREATED);
        assert!(!gx.fired("cre", &obj).await, "the create hook must not run: {}", gx.hits_of(&gx.bob, &gx.tag).await);
    });
}

// 15
/// `onDelete` is gated on the pre-delete snapshot: a policy that denies the registrant skips; one
/// that admits fires. (An empty snapshot cannot be produced over HTTP; see the report.)
async fn ondelete_hook_is_gated_on_the_pre_delete_policy() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onDelete", gx.root());
        gx.hook(&route, "del").await;
        let admit = format!("{}/1", gx.root());
        assert_eq!(gx.put(&gx.alice, &admit, &Gx::body(json!(["sub:alice", "sub:bob"]))).await, StatusCode::CREATED);
        assert_eq!(gx.delete(&gx.alice, &admit).await, StatusCode::NO_CONTENT);
        assert!(
            gx.fired("del", &admit).await,
            "a snapshot that admits bob fires: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
        let deny = format!("{}/2", gx.root());
        assert_eq!(gx.put(&gx.alice, &deny, &Gx::body(json!(["sub:alice"]))).await, StatusCode::CREATED);
        let (layer, _g) = capture();
        assert_eq!(gx.delete(&gx.alice, &deny).await, StatusCode::NO_CONTENT);
        assert!(
            !gx.fired("del", &deny).await,
            "a snapshot that denies bob skips: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
        let lines = hook_lines(&layer);
        assert!(
            lines.iter().any(|(_, _, m)| m.ends_with("cannot read the object, reason=not-readable")),
            "the skip is logged once with reason=not-readable: {lines:?}"
        );
    });
}

// 15 (empty read set)
/// An `onDelete` whose carried read set admits nobody is refused as `not-readable`, and the hook does
/// not run.
async fn an_empty_pre_delete_read_set_skips_the_hook() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onDelete", gx.root());
        gx.hook(&route, "del").await;
        let obj = format!("{}/9", gx.root());
        let payload = json!({"event": "onDelete", "object": obj});
        let empty = crate::policy::PreDeleteRead::deny_all();
        // Control: a set that admits everyone fires.
        let open = crate::policy::PreDeleteRead::from_atoms(vec![crate::policy::ReadAtom::Everyone]);
        crate::wasm_exec::fire_hook(gx.exec.ctx(), &obj, "onDelete", payload.clone(), None, Some(&open));
        assert!(
            gx.fired("del", &obj).await,
            "control: the hook fires for a readable set: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
        let other = format!("{}/8", gx.root());
        let (layer, _g) = capture();
        crate::wasm_exec::fire_hook(gx.exec.ctx(), &other, "onDelete", json!({"object": other}), None, Some(&empty));
        assert!(!gx.fired("del", &other).await, "an empty set skips");
        let lines = hook_lines(&layer);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].2.ends_with("cannot read the object, reason=not-readable"), "{lines:?}");
    });
}

// 16
/// No fall-through: bob's `org/{id}` hook is refused, and alice's ancestor hook (alice can read)
/// does not run in its place.
async fn a_refused_hook_does_not_fall_through_to_an_ancestor_hook() {
    each_backend!(gx, Opts::default(), {
        let near = format!("{}/b/{{id}}:onChange", gx.root());
        let far = format!("{}:onChange", gx.root());
        gx.hook(&near, "near").await;
        let atag = format!("{}a", gx.tag);
        gx.hook_as(&gx.alice, &far, "far", &atag).await;
        // Control: under a subtree only the ancestor covers, alice's hook runs.
        let only_far = format!("{}/c/1", gx.root());
        assert_eq!(gx.put(&gx.alice, &only_far, r#"{"k":"v"}"#).await, StatusCode::CREATED);
        assert_eq!(gx.put(&gx.alice, &only_far, r#"{"k":"w"}"#).await, StatusCode::NO_CONTENT);
        assert!(
            gx.hits_of(&gx.alice, &atag).await.contains(&key("far", &only_far)),
            "control: the ancestor hook fires where it is the nearest: {}",
            gx.hits_of(&gx.alice, &atag).await
        );
        let obj = format!("{}/b/1", gx.root());
        assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(json!(["sub:alice"]))).await, StatusCode::CREATED);
        assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(json!(["sub:alice"]))).await, StatusCode::NO_CONTENT);
        assert!(!gx.fired("near", &obj).await, "bob's nearer hook is refused");
        assert!(
            !gx.hits_of(&gx.alice, &atag).await.contains(&key("far", &obj)),
            "and the event is not handed to the ancestor's registrant: {}",
            gx.hits_of(&gx.alice, &atag).await
        );
    });
}

// 17a
/// The principal is the registrant, never the writer: the writer (alice) cannot read but bob can,
/// so the hook FIRES; the mirror case (writer reads, registrant cannot) is skipped in test 13.
async fn the_gate_principal_is_the_registrant_not_the_writer() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onChange", gx.root());
        gx.hook(&route, "chg").await;
        let obj = format!("{}/1", gx.root());
        // Alice owns the object but the read list names only bob.
        assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(json!(["sub:bob"]))).await, StatusCode::CREATED);
        assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(json!(["sub:bob"]))).await, StatusCode::NO_CONTENT);
        assert!(
            gx.fired("chg", &obj).await,
            "the registrant can read, so the hook fires: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
    });
}

// 17b
/// The gate principal is not the identity of a writing verb that runs as its owner: carol invokes
/// alice's `runs_as=owner` verb, which writes alice's object. Alice (the verb's identity) can
/// read, bob (the registrant) cannot: the hook is skipped.
async fn a_runs_as_owner_writer_does_not_stand_in_for_the_registrant() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onChange", gx.root());
        gx.hook(&route, "chg").await;
        let obj = format!("{}/1", gx.root());
        let src = format!(r#"function invoke(i){{ obj.setAt("{obj}", "k", "viaverb"); return "ok"; }}"#);
        let r = gx.deploy_as(&gx.alice, &format!("wr{}:poke", gx.tag), &src, "&exec=public&runs_as=owner").await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy the writer verb: {}", r.text);
        // Control: on an open object the verb's write fires the hook.
        let open = format!("{}/0", gx.root());
        assert_eq!(gx.put(&gx.alice, &open, OPEN).await, StatusCode::CREATED);
        let r0 = deploy_poke(&gx, "wo", &open).await;
        assert_eq!(r0.status, StatusCode::OK, "{}", r0.text);
        assert!(
            gx.fired("chg", &open).await,
            "control: the verb write fires the hook: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
        assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(json!(["sub:alice"]))).await, StatusCode::CREATED);
        let r = raw(&gx.st, "POST", &format!("/act/wr{}:poke", gx.tag), &token("carol"), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(!gx.fired("chg", &obj).await, "the hook is skipped: {}", gx.hits_of(&gx.bob, &gx.tag).await);
    });
}

async fn deploy_poke(gx: &Gx, name: &str, target: &str) -> Resp {
    let src = format!(r#"function invoke(i){{ obj.setAt("{target}", "k", "viaverb"); return "ok"; }}"#);
    let route = format!("{name}{}:poke", gx.tag);
    let r = gx.deploy_as(&gx.alice, &route, &src, "&exec=public").await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy {route}: {}", r.text);
    raw(&gx.st, "POST", &format!("/act/{route}"), &gx.alice, None, "").await
}

// 17c
/// A registrant who could read the object only through a role, group, scope or claim in its token
/// is refused: the hook runs as the subject-only principal, as a direct `get-at` by it would.
async fn a_role_group_scope_or_claim_only_registrant_is_refused() {
    let Some(runner) = have_runner() else { return };
    let cases: [(&str, Value, &str); 4] = [
        ("role", json!({"roles": ["editor"]}), "role:editor"),
        ("group", json!({"groups": ["platform"]}), "group:platform"),
        ("scope", json!({"scope": "docs"}), "scope:docs"),
        ("claim", json!({"dept": "eng"}), "claim:dept=eng"),
    ];
    for b in backends() {
        for (what, claims, matcher) in &cases {
            eprintln!("backend: {} / {what}", b.name);
            let bob = token_with("bob", claims.clone());
            let gx = Gx::with_bob(b.store.clone(), &runner, Opts::default(), bob);
            let route = format!("{}/{{id}}:onChange", gx.root());
            gx.hook(&route, "chg").await;
            let body = Gx::body(json!(["sub:alice", matcher]));
            // Control (the token really carries the credential): bob reads it directly.
            let obj = format!("{}/1", gx.root());
            assert_eq!(gx.put(&gx.alice, &obj, &body).await, StatusCode::CREATED);
            let direct = raw(&gx.st, "GET", &format!("/act/{obj}"), &gx.bob, None, "").await;
            assert_eq!(
                direct.status,
                StatusCode::OK,
                "[{what}] control: bob reads it directly through his token: {}",
                direct.text
            );
            assert_eq!(gx.put(&gx.alice, &obj, &body).await, StatusCode::NO_CONTENT);
            assert!(
                !gx.fired("chg", &obj).await,
                "[{what}] the hook runs as bob's subject alone and must be skipped: {}",
                gx.hits_of(&gx.bob, &gx.tag).await
            );
        }
    }
}

// 18
/// Every write path is gated. For each path an open object fires the hook (control) and an object
/// bob cannot read does not: a bound `object.set`, a foreign `set-at`, and the atomic commit's
/// last phase (`RESTACT_CONSISTENCY=atomic-invocation`), plus the data-plane DELETE-then-recreate
/// is covered by tests 13 to 15.
async fn write_path_is_gated(atomic: bool, bound: bool) {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {} atomic={atomic} bound={bound}", b.name);
        let gx = Gx::on(b.store.clone(), &runner, Opts { atomic, ..Default::default() });
        let route = format!("{}/{{id}}:onChange", gx.root());
        gx.hook(&route, "chg").await;
        let open = format!("{}/0", gx.root());
        let closed = format!("{}/1", gx.root());
        assert_eq!(gx.put(&gx.alice, &open, OPEN).await, StatusCode::CREATED);
        assert_eq!(gx.put(&gx.alice, &closed, &Gx::body(json!(["sub:alice"]))).await, StatusCode::CREATED);
        let poke = |target: &str| {
            if bound {
                // A verb bound to the object itself: `obj.set` writes `this`.
                (format!("{target}:poke"), r#"function invoke(i){ obj.set("k", "viaverb"); return "ok"; }"#.to_string())
            } else {
                (
                    format!("wr{}:poke", gx.tag),
                    format!(r#"function invoke(i){{ obj.setAt("{target}", "k", "viaverb"); return "ok"; }}"#),
                )
            }
        };
        let (open_route, open_src) = poke(&open);
        let r = gx.deploy_as(&gx.alice, &open_route, &open_src, "&exec=public").await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {open_route}: {}", r.text);
        let r = raw(&gx.st, "POST", &format!("/act/{open_route}"), &gx.alice, None, "").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(
            gx.fired("chg", &open).await,
            "control: this write path fires the hook: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
        let (closed_route, closed_src) = poke(&closed);
        let r = gx.deploy_as(&gx.alice, &closed_route, &closed_src, "&exec=public").await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {closed_route}: {}", r.text);
        let r = raw(&gx.st, "POST", &format!("/act/{closed_route}"), &gx.alice, None, "").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(
            !gx.fired("chg", &closed).await,
            "the hook is skipped on this path: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
    }
}

async fn gate_covers_a_bound_object_set() {
    write_path_is_gated(false, true).await;
}

async fn gate_covers_a_foreign_set_at() {
    write_path_is_gated(false, false).await;
}

async fn gate_covers_the_atomic_commit() {
    write_path_is_gated(true, false).await;
}

async fn gate_covers_the_atomic_commit_of_a_bound_set() {
    write_path_is_gated(true, true).await;
}

// 18 (accessor-mediated)
/// An accessor-mediated write is gated too: a `PATCH` dispatched to a `{id}:update` accessor verb
/// writes through `object.set`, so the hook fires for an object bob can read and is skipped for
/// one he cannot.
async fn gate_covers_an_accessor_mediated_write() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onChange", gx.root());
        gx.hook(&route, "chg").await;
        let open = format!("{}/0", gx.root());
        let closed = format!("{}/1", gx.root());
        assert_eq!(gx.put(&gx.alice, &open, OPEN).await, StatusCode::CREATED);
        assert_eq!(gx.put(&gx.alice, &closed, &Gx::body(json!(["sub:alice"]))).await, StatusCode::CREATED);
        // Deployed after seeding: from here a write to the object dispatches to the accessor.
        let acc = format!("{}/{{id}}:update", gx.root());
        let r = gx
            .deploy_as(&gx.alice, &acc, r#"function invoke(i){ obj.set("k", "viaacc"); return "ok"; }"#, "&exec=public")
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {acc}: {}", r.text);
        let r = raw(&gx.st, "PATCH", &format!("/act/{open}"), &gx.alice, None, "x").await;
        assert!(r.status.is_success(), "accessor dispatch on the open object: {} {}", r.status, r.text);
        assert!(
            gx.fired("chg", &open).await,
            "control: the accessor write fires the hook: {}",
            gx.hits_of(&gx.bob, &gx.tag).await
        );
        let r = raw(&gx.st, "PATCH", &format!("/act/{closed}"), &gx.alice, None, "x").await;
        assert!(r.status.is_success(), "accessor dispatch on the closed object: {} {}", r.status, r.text);
        assert!(!gx.fired("chg", &closed).await, "the hook is skipped: {}", gx.hits_of(&gx.bob, &gx.tag).await);
    });
}

// 19
/// A skip debits no quota. With a per-principal fuel cap of 1, one FIRED hook run exhausts
/// bob's quota (control); a skipped one must leave it untouched.
async fn a_skipped_hook_debits_no_quota() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let gx = Gx::on(b.store.clone(), &runner, Opts { fuel_cap: Some(1), ..Default::default() });
        let route = format!("{}/{{id}}:onChange", gx.root());
        gx.hook(&route, "chg").await;
        // Deploying the JS hook runs its compile-time validation, which debits bob's fuel
        // and already trips a cap of one; start the measurement from a clean ledger.
        gx.exec.ctx().quotas().reset();
        assert!(!gx.exec.ctx().quotas().is_exceeded("bob"), "fixture: the ledger starts clean");
        let closed = format!("{}/1", gx.root());
        assert_eq!(gx.put(&gx.alice, &closed, &Gx::body(json!(["sub:alice"]))).await, StatusCode::CREATED);
        assert_eq!(gx.put(&gx.alice, &closed, &Gx::body(json!(["sub:alice"]))).await, StatusCode::NO_CONTENT);
        assert!(!gx.fired("chg", &closed).await, "the hook is skipped");
        assert_eq!(crate::wasm_exec::hook_depth(), 0, "a skip leaves the hook depth where it was");
        assert!(!gx.exec.ctx().quotas().is_exceeded("bob"), "a skipped hook must not debit the registrant");
        // Control: a firing hook DOES debit (its fuel reaches the cap of one).
        let open = format!("{}/0", gx.root());
        assert_eq!(gx.put(&gx.alice, &open, OPEN).await, StatusCode::CREATED);
        assert_eq!(gx.put(&gx.alice, &open, r#"{"k":"v1"}"#).await, StatusCode::NO_CONTENT);
        assert!(gx.exec.ctx().quotas().is_exceeded("bob"), "control: a fired hook debits bob's quota");
    }
}

// 20
/// A paused hook on an unreadable object logs the paused line, not the read-gate line.
async fn a_paused_hook_on_an_unreadable_object_logs_the_paused_line() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onChange", gx.root());
        gx.hook(&route, "chg").await;
        gx.seed_paused(&route);
        let obj = format!("{}/1", gx.root());
        assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(json!(["sub:alice"]))).await, StatusCode::CREATED);
        let (layer, _g) = capture();
        assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(json!(["sub:alice"]))).await, StatusCode::NO_CONTENT);
        let lines = hook_lines(&layer);
        assert_eq!(lines.len(), 1, "one hook record: {lines:?}");
        assert!(lines[0].2.contains("not fired: paused by an operator reown"), "the paused line: {lines:?}");
        assert!(!lines[0].2.contains("reason=not-readable"), "not the read-gate line: {lines:?}");
    });
}

// ---- restact#612: a write with no properties needs write authority ----

/// How many `onChange` events the bus retains for `topic`.
fn r4_change_events(gx: &Gx, topic: &str) -> usize {
    let (replay, _rx) = gx.exec.event_bus().subscribe(topic, 0);
    replay.iter().filter(|e| e.name == "onChange").count()
}

/// An empty-body write by a caller with no write authority fires no `onChange` hook and publishes
/// no change event, whether the caller can read the object or not; the same object's next write by
/// its owner does both (the intercept is live).
async fn r4_empty_put_without_write_authority_fires_no_hook_and_publishes_no_event() {
    each_backend!(gx, Opts::default(), {
        let route = format!("{}/{{id}}:onChange", gx.root());
        gx.hook_as(&gx.alice, &route, "chg", &gx.tag).await;
        let fired = |obj: String| {
            let gx = &gx;
            async move { gx.hits_of(&gx.alice, &gx.tag).await.contains(&key("chg", &obj)) }
        };
        for (what, readers, want) in [
            ("reader without write", json!(["public"]), StatusCode::FORBIDDEN),
            ("non-reader", json!(["sub:alice"]), StatusCode::NOT_FOUND),
        ] {
            let obj = format!("{}/{}", gx.root(), what.replace(' ', "_"));
            assert_eq!(gx.put(&gx.alice, &obj, &Gx::body(readers)).await, StatusCode::CREATED, "{what}: create");
            let events = r4_change_events(&gx, &obj);
            assert!(!fired(obj.clone()).await, "{what}: the create does not fire onChange");
            let s = gx.put(&gx.bob, &obj, "{}").await;
            assert_eq!(s, want, "{what}: the empty write is refused");
            assert!(!fired(obj.clone()).await, "{what}: no onChange hook fired for the refused write");
            assert_eq!(r4_change_events(&gx, &obj), events, "{what}: no change event was published");
            // Control: the owner's write to the same object fires the hook and publishes.
            assert_eq!(gx.put(&gx.alice, &obj, r#"{"k":"v1"}"#).await, StatusCode::NO_CONTENT, "{what}: owner write");
            assert!(
                fired(obj.clone()).await,
                "{what}: control: the owner's write fires the hook: {}",
                gx.hits_of(&gx.alice, &gx.tag).await
            );
            assert_eq!(
                r4_change_events(&gx, &obj),
                events + 1,
                "{what}: control: the owner's write publishes an event"
            );
        }
    });
}

#[test]
fn hook_read_gate_lifecycle_pre_delete_and_principal_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        onchange_hook_is_skipped_when_its_registrant_cannot_read,
        oncreate_hook_is_skipped_when_its_registrant_cannot_read,
        ondelete_hook_is_gated_on_the_pre_delete_policy,
        an_empty_pre_delete_read_set_skips_the_hook,
        a_refused_hook_does_not_fall_through_to_an_ancestor_hook,
        the_gate_principal_is_the_registrant_not_the_writer,
        a_runs_as_owner_writer_does_not_stand_in_for_the_registrant,
        a_role_group_scope_or_claim_only_registrant_is_refused,
    );
}

#[test]
fn hook_read_gate_verb_sets_atomic_and_accessor_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        gate_covers_a_bound_object_set,
        gate_covers_a_foreign_set_at,
        gate_covers_the_atomic_commit,
        gate_covers_the_atomic_commit_of_a_bound_set,
        gate_covers_an_accessor_mediated_write,
    );
}

#[test]
fn hook_read_gate_quota_paused_and_empty_put_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_skipped_hook_debits_no_quota,
        a_paused_hook_on_an_unreadable_object_logs_the_paused_line,
        r4_empty_put_without_write_authority_fires_no_hook_and_publishes_no_event,
    );
}
