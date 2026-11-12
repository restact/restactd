//! Definitions never outlive their anchor (restact#373).
//!
//! A definition's anchor is `registry::concrete_ancestor(route)`: the object a pattern
//! definition such as `x/{id}:verb` or `x/{id}/sub/{id}:verb` hangs from. Two rules:
//!
//! * a coupled `DELETE /v1/x` removes every definition anchored at `x`, not only the verbs
//!   bound exactly to it, under the same fail-closed precheck as before (if any one of them is
//!   not the caller's to remove, nothing is deleted);
//! * a plain reown of `x` (no `subtree`) moves the stored definitions anchored at `x`.
//!
//! Definitions anchored at a different object (a sibling that shares the name prefix, a
//! parent, a child object) are never touched by either.
//!
//! Every test loops the store backends of `grants_tests::backends` (Mem, Fs and, under
//! `--features postgres` with `RESTACT_DATABASE_URL`, PostgreSQL) and re-checks the result on a
//! second node built over the same store. The verbs are JavaScript, so the js-runner artifact is
//! required: a test skips with a note when it is absent and panics under
//! `RESTACT_REQUIRE_JS=1`. The process-isolation run of the same sequence lives in
//! `scripts/object-binding-test.sh`.

use std::sync::Arc;
use crate::store::AttrsExt;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_tests::{backends, token, uniq};
use crate::tests::http_tests::with_reown_policy;
use crate::policy::ObjectBinding;
use crate::store::Store;

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// The js-runner path, or `None` (skip) when absent; a panic under `RESTACT_REQUIRE_JS=1`.
pub(crate) fn have_runner() -> Option<String> {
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
pub(crate) fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

pub(crate) struct R {
    pub(crate) status: StatusCode,
    pub(crate) text: String,
    pub(crate) json: Value,
}

pub(crate) async fn raw(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, ctype: Option<&str>, body: &str) -> R {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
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
    R { status, text, json }
}

/// An auth-on state over `store` whose executor and `AppState` share ONE coordinator, as the
/// running host wires them (so a deploy and a data-plane DELETE contend on the same object lock),
/// with an optional native default `(route, owner)` registered first.
fn shared_coordinator_state(store: Arc<dyn Store>, native: Option<(&str, &str)>) -> Arc<AppState> {
    let coord: Arc<dyn crate::coordinator::Coordinator> = Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    shared_coordinator_state_on(store, coord, native, ObjectBinding::Implicit)
}

/// [`shared_coordinator_state`] over a caller-chosen coordinator (and object-binding mode), e.g.
/// one PostgreSQL node's (restact#204).
pub(crate) fn shared_coordinator_state_on(
    store: Arc<dyn Store>,
    coord: Arc<dyn crate::coordinator::Coordinator>,
    native: Option<(&str, &str)>,
    binding: ObjectBinding,
) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    if let Some((route, owner)) = native {
        exec.register_native_verb(
            route,
            crate::wasm_exec::NativeVerbSpec::new(
                crate::wasm_exec::VerbKind::Function,
                crate::policy::Policy {
                    owner: owner.to_string(),
                    read: vec![crate::policy::Subject::Public],
                    execute: vec![crate::policy::Subject::Public],
                    write: vec![crate::policy::Subject::Owner],
                },
            ),
            Arc::new(|_ctx| Ok(Vec::new())),
        );
    }
    let st = crate::tests::http_tests::mk_state_bound(Arc::new(exec), Some(crate::tests::grants_tests::SECRET.to_vec()), Default::default(), binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord;
    Arc::new(st)
}

/// One node: an auth-on host in `binding` over `store`, with the JS tier and `RESTACT_ADMIN_REOWN=sub:op`.
pub(crate) struct Node {
    pub(crate) st: Arc<AppState>,
    pub(crate) runner: String,
    pub(crate) binding: ObjectBinding,
    /// Unique per test run, so a shared PostgreSQL database needs no truncation.
    pub(crate) tag: String,
    alice: String,
    bob: String,
    carol: String,
    op: String,
}

impl Node {
    pub(crate) fn on(store: Arc<dyn Store>, runner: &str, binding: ObjectBinding, tag: Option<&str>) -> Node {
        let st = shared_coordinator_state(store, None);
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.object_binding = binding;
        let st = with_reown_policy(Arc::new(st), &["sub:op"]);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag = tag
            .map(str::to_string)
            .unwrap_or_else(|| uniq("a").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase());
        Node {
            st,
            runner: runner.to_string(),
            binding,
            tag,
            alice: token("alice"),
            bob: token("bob"),
            carol: token("carol"),
            op: token("op"),
        }
    }

    /// As [`Node::on`], with a native default registered at `route`, owned by `owner` (only the
    /// owner may write it), before the executor is shared.
    pub(crate) fn on_native(store: Arc<dyn Store>, runner: &str, binding: ObjectBinding, route: &str, owner: &str) -> Node {
        let st = shared_coordinator_state(store, Some((route, owner)));
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.object_binding = binding;
        let st = with_reown_policy(Arc::new(st), &["sub:op"]);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        Node {
            st,
            runner: runner.to_string(),
            binding,
            tag: uniq("a").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase(),
            alice: token("alice"),
            bob: token("bob"),
            carol: token("carol"),
            op: token("op"),
        }
    }

    /// A second node (a restart, or a peer) over the SAME store: it loads its registry from it.
    pub(crate) fn rebuilt(&self) -> Node {
        Node::on(self.st.store.clone(), &self.runner, self.binding, Some(&self.tag))
    }

    pub(crate) fn tok(&self, who: &str) -> &str {
        match who {
            "alice" => &self.alice,
            "bob" => &self.bob,
            "carol" => &self.carol,
            _ => &self.op,
        }
    }

    /// A path unique to this run: `p("zz/{id}")` is `zz<tag>/{id}`.
    pub(crate) fn p(&self, tail: &str) -> String {
        // The tag goes after the first path segment (the object, or the object part of a route).
        match tail.find(['/', ':']) {
            Some(i) => format!("{}{}{}", &tail[..i], self.tag, &tail[i..]),
            None => format!("{tail}{}", self.tag),
        }
    }

    pub(crate) async fn put_obj(&self, who: &str, path: &str) -> StatusCode {
        raw(&self.st, "PUT", &format!("/v1/{path}"), Some(self.tok(who)), Some("application/json"), r#"{"k":"v"}"#)
            .await
            .status
    }

    pub(crate) async fn mk(&self, who: &str, path: &str) {
        assert_eq!(self.put_obj(who, path).await, StatusCode::CREATED, "{who} creates {path}");
    }

    pub(crate) async fn deploy(&self, who: &str, route: &str, label: &str, extra: &str) -> R {
        self.deploy_kind(who, route, label, "action", extra).await
    }

    pub(crate) async fn deploy_kind(&self, who: &str, route: &str, label: &str, kind: &str, extra: &str) -> R {
        let src = format!(r#"function invoke(i){{ return "ran:{label}"; }}"#);
        let q = format!("verb={route}&kind={kind}&lang=text/javascript&wall_ms=30000&exec=public{extra}");
        raw(&self.st, "POST", &format!("/v1/modules?{q}"), Some(self.tok(who)), Some("text/javascript"), &src).await
    }

    pub(crate) async fn deploy_ok(&self, who: &str, route: &str, label: &str) {
        let r = self.deploy(who, route, label, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route} as {who}: {}", r.text);
    }

    pub(crate) async fn delete_obj(&self, who: &str, path: &str) -> R {
        raw(&self.st, "DELETE", &format!("/v1/{path}"), Some(self.tok(who)), None, "").await
    }

    /// POST the verb at a CONCRETE route.
    pub(crate) async fn invoke(&self, who: &str, route: &str) -> R {
        raw(&self.st, "POST", &format!("/v1/{route}"), Some(self.tok(who)), None, "").await
    }

    /// Is a definition registered at exactly this canonical route, on THIS node?
    pub(crate) async fn defined(&self, route: &str) -> bool {
        // `/code` is readable by the definition's owner; the status distinguishes absent (404).
        let owner = self.st.store.deployment(route).ok().flatten().map(|r| r.owner);
        let who = owner.as_deref().unwrap_or("bob");
        let r = raw(&self.st, "GET", &format!("/v1/{}/code", enc(route)), Some(self.tok(who)), None, "").await;
        r.status != StatusCode::NOT_FOUND
    }

    /// The canonical routes of this run's stored deployments (those carrying its tag, so tests
    /// sharing one PostgreSQL database do not see each other's), sorted.
    pub(crate) fn stored(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .st
            .store
            .deployments()
            .expect("deployments")
            .into_iter()
            .map(|r| r.route)
            .filter(|r| r.contains(&self.tag))
            .collect();
        v.sort();
        v
    }

    pub(crate) async fn op_reown(&self, path: &str, subtree: bool, dry: bool) -> R {
        let body = json!({"from": "bob", "to": "alice", "path": path, "subtree": subtree, "dryRun": dry});
        raw(&self.st, "POST", "/admin/reown", Some(self.tok("op")), Some("application/json"), &body.to_string()).await
    }
}

fn reown_routes(r: &R) -> Vec<String> {
    let mut v: Vec<String> = r.json["verbs"]
        .as_array()
        .map(|a| a.iter().map(|e| e["route"].as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// The fixture the cascade tests share. Bob owns the objects `zz`, `zz/1`, `zz/1/sub/2`, the
/// sibling `zzy`, the parent `pp` with children `pp/q` and `pp/qq`, and every definition below.
///
/// Anchored at `zz`: `zz:own`, `zz/{id}:x`, `zz/{id}/sub/{id}:y`, `zz/{id}:onCreate`.
/// Anchored elsewhere: `zzy/{id}:x` (a sibling sharing the name prefix), `pp/{id}:x` (the
/// parent of `pp/q`), `pp/q/{id}:y` and `pp/qq/{id}:y` (a child and its look-alike).
const ANCHORED_AT_ZZ: [&str; 4] = ["zz:own", "zz/{id}/sub/{id}:y", "zz/{id}:onCreate", "zz/{id}:x"];
const ELSEWHERE: [&str; 5] = ["pp/q:own", "pp/q/{id}:y", "pp/qq/{id}:y", "pp/{id}:x", "zzy/{id}:x"];

async fn seed(n: &Node) {
    for o in ["zz", "zz/1", "zz/1/sub/2", "zzy", "pp", "pp/q", "pp/qq"] {
        n.mk("bob", &n.p(o)).await;
    }
    for r in ANCHORED_AT_ZZ.iter().chain(ELSEWHERE.iter()) {
        n.deploy_ok("bob", &n.p(r), "bob").await;
    }
}

fn routes_of(n: &Node, base: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = base.iter().map(|r| n.p(r)).collect();
    v.sort();
    v
}

macro_rules! each_backend {
    ($binding:expr, $n:ident, $body:block) => {{
        let Some(runner) = have_runner() else { return };
        for b in backends() {
            eprintln!("backend: {}", b.name);
            let $n = Node::on(b.store.clone(), &runner, $binding, None);
            $body
        }
    }};
}

// ---- the coupled DELETE cascade ----------------------------------------------------------

#[tokio::test]
async fn coupled_delete_removes_every_definition_anchored_at_the_object() {
    each_backend!(ObjectBinding::Strict, n, {
        seed(&n).await;
        let zz = n.p("zz");
        // Controls: the definitions exist and dispatch before the delete, so an absence
        // afterwards means the delete removed them.
        for r in ANCHORED_AT_ZZ {
            assert!(n.defined(&n.p(r)).await, "control: {} is defined", n.p(r));
        }
        let inv = n.invoke("carol", &format!("{}/1:x", zz)).await;
        assert!(inv.text.contains("ran:bob"), "control: the pattern verb dispatches on zz/1: {} {}", inv.status, inv.text);

        let d = n.delete_obj("bob", &zz).await;
        assert_eq!(d.status, StatusCode::NO_CONTENT, "bob deletes his object: {}", d.text);

        let stored = n.stored();
        for r in ANCHORED_AT_ZZ {
            assert!(!stored.contains(&n.p(r)), "{} must not outlive zz in the store: {stored:?}", n.p(r));
            assert!(!n.defined(&n.p(r)).await, "{} must be gone from the registry", n.p(r));
        }
        let inv = n.invoke("carol", &format!("{}/1:x", zz)).await;
        assert_eq!(inv.status, StatusCode::NOT_FOUND, "no dispatch of a removed definition: {}", inv.text);
        let inv = n.invoke("carol", &format!("{}/1/sub/2:y", zz)).await;
        assert_eq!(inv.status, StatusCode::NOT_FOUND, "nor of the deeper one: {}", inv.text);

        // Definitions anchored at a different object are untouched.
        for r in ELSEWHERE {
            assert!(stored.contains(&n.p(r)), "{} is anchored elsewhere and must survive: {stored:?}", n.p(r));
            assert!(n.defined(&n.p(r)).await, "{} must still be registered", n.p(r));
        }
        let inv = n.invoke("carol", &format!("{}/1:x", n.p("zzy"))).await;
        assert!(inv.text.contains("ran:bob"), "the sibling's pattern verb still dispatches: {} {}", inv.status, inv.text);

        // A node built over the same store (a restart, or a peer) agrees.
        let peer = n.rebuilt();
        for r in ANCHORED_AT_ZZ {
            assert!(!peer.defined(&peer.p(r)).await, "after a restart {} is still gone", peer.p(r));
        }
        for r in ELSEWHERE {
            assert!(peer.defined(&peer.p(r)).await, "after a restart {} is still there", peer.p(r));
        }
    });
}

#[tokio::test]
async fn deleting_a_child_object_leaves_the_parents_pattern_definitions() {
    each_backend!(ObjectBinding::Strict, n, {
        seed(&n).await;
        let d = n.delete_obj("bob", &n.p("pp/q")).await;
        assert_eq!(d.status, StatusCode::NO_CONTENT, "{}", d.text);
        let stored = n.stored();
        // Anchored at pp/q: removed. Anchored at the parent pp, or at the look-alike pp/qq: kept.
        for gone in ["pp/q:own", "pp/q/{id}:y"] {
            assert!(!stored.contains(&n.p(gone)), "{} is anchored at the deleted object: {stored:?}", n.p(gone));
        }
        for kept in ["pp/qq/{id}:y", "pp/{id}:x", "zz/{id}:x"] {
            assert!(stored.contains(&n.p(kept)), "{} is anchored elsewhere: {stored:?}", n.p(kept));
        }
        // The parent's pattern verb still resolves for another child.
        let inv = n.invoke("carol", &format!("{}/qq:x", n.p("pp"))).await;
        assert!(inv.text.contains("ran:bob"), "{} {}", inv.status, inv.text);
    });
}

#[tokio::test]
async fn coupled_delete_refuses_everything_when_one_anchored_definition_is_not_the_callers() {
    each_backend!(ObjectBinding::Strict, n, {
        seed(&n).await;
        // A definition anchored at zz that bob may not remove: its record is carol's (as an
        // operator-side reown or an old record would leave it).
        let theirs = n.p("zz/{id}/sub/{id}:y");
        let mut rec = n.st.store.deployment(&theirs).unwrap().expect("record");
        rec.owner = "carol".to_string();
        n.st.store.put_deployment(&rec).unwrap();
        n.st.exec.reload_route(&theirs);

        let before = n.stored();
        let d = n.delete_obj("bob", &n.p("zz")).await;
        assert_eq!(d.status, StatusCode::FORBIDDEN, "fail-closed: {}", d.text);
        assert_eq!(n.stored(), before, "nothing was removed, not even bob's own definitions");
        let get = raw(&n.st, "GET", &format!("/v1/{}", n.p("zz")), Some(n.tok("bob")), None, "").await;
        assert_eq!(get.status, StatusCode::OK, "the object survived the refusal: {}", get.text);
        for r in ["zz:own", "zz/{id}:x", "zz/{id}:onCreate"] {
            assert!(n.defined(&n.p(r)).await, "{} survived the refusal", n.p(r));
        }

        // Once the operator hands the definition back, the delete goes through and takes the rest.
        let back = json!({"from": "carol", "to": "bob", "path": n.p("zz/{id}"), "subtree": true, "dryRun": false});
        let r = raw(&n.st, "POST", "/admin/reown", Some(n.tok("op")), Some("application/json"), &back.to_string()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let d = n.delete_obj("bob", &n.p("zz")).await;
        assert_eq!(d.status, StatusCode::NO_CONTENT, "{}", d.text);
        let stored = n.stored();
        for r in ANCHORED_AT_ZZ {
            assert!(!stored.contains(&n.p(r)), "{} is gone: {stored:?}", n.p(r));
        }
    });
}

#[tokio::test]
async fn uncoupled_delete_keeps_anchored_definitions() {
    // The control for the cascade: only a coupled mode cascades. In `implicit` the planes are
    // independent and a DELETE removes data only.
    each_backend!(ObjectBinding::Implicit, n, {
        seed(&n).await;
        let d = n.delete_obj("bob", &n.p("zz")).await;
        assert_eq!(d.status, StatusCode::NO_CONTENT, "{}", d.text);
        let stored = n.stored();
        for r in ANCHORED_AT_ZZ.iter().chain(ELSEWHERE.iter()) {
            assert!(stored.contains(&n.p(r)), "implicit DELETE must keep {}: {stored:?}", n.p(r));
        }
    });
}

/// The full sequence: a stranger's definitions do not survive the anchor they hung from, so
/// whoever creates the name again inherits nothing.
#[tokio::test]
async fn recreating_a_deleted_anchor_inherits_no_definitions() {
    each_backend!(ObjectBinding::Strict, n, {
        let zz = n.p("zz");
        // 1-2. bob creates the anchor and defines a pattern verb and a hook on it.
        n.mk("bob", &zz).await;
        n.deploy_ok("bob", &n.p("zz/{id}:x"), "bob").await;
        n.deploy_ok("bob", &n.p("zz/{id}/sub/{id}:y"), "bob").await;
        n.deploy_ok("bob", &n.p("zz/{id}:onCreate"), "bob").await;
        // Control: with the anchor in place a child's invocation reaches bob's code.
        n.mk("bob", &format!("{zz}/0")).await;
        let pre = n.invoke("alice", &format!("{zz}/0:x")).await;
        assert!(pre.text.contains("ran:bob"), "control: bob's verb dispatches under zz: {} {}", pre.status, pre.text);
        // 3. bob deletes his child, then the anchor (another principal may not take the name while
        // his object sits below it).
        assert_eq!(n.delete_obj("bob", &format!("{zz}/0")).await.status, StatusCode::NO_CONTENT);
        assert_eq!(n.delete_obj("bob", &zz).await.status, StatusCode::NO_CONTENT);
        // 4. it is gone.
        let g = raw(&n.st, "GET", &format!("/v1/{zz}"), Some(n.tok("bob")), None, "").await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "{}", g.text);
        // 5. carol creates the name again (the new owner).
        n.mk("carol", &zz).await;
        // 6. alice creates a child under it.
        assert_eq!(n.put_obj("alice", &format!("{zz}/1")).await, StatusCode::CREATED);
        // 7. nothing of bob's reaches alice's object.
        let inv = n.invoke("alice", &format!("{zz}/1:x")).await;
        assert_eq!(inv.status, StatusCode::NOT_FOUND, "no inherited dispatch: {}", inv.text);
        assert!(!inv.text.contains("ran:bob"), "{}", inv.text);
        let deep = n.invoke("alice", &format!("{zz}/1/sub/2:y")).await;
        assert_eq!(deep.status, StatusCode::NOT_FOUND, "{}", deep.text);
        // 8. carol, the new owner, has nothing of bob's to clean up: it is not there to delete.
        let rm = raw(&n.st, "DELETE", &format!("/v1/{}/code", enc(&n.p("zz/{id}:x"))), Some(n.tok("carol")), None, "").await;
        assert_eq!(rm.status, StatusCode::NOT_FOUND, "{}", rm.text);
        // 9. the same holds on a node rebuilt from the store, and the store holds no trace.
        let peer = n.rebuilt();
        let inv = peer.invoke("alice", &format!("{zz}/1:x")).await;
        assert_eq!(inv.status, StatusCode::NOT_FOUND, "after a restart: {}", inv.text);
        let prefix = format!("{zz}/");
        assert!(
            !peer.stored().iter().any(|r| r.starts_with(&prefix) || r.starts_with(&format!("{zz}:"))),
            "no stored definition is left under the deleted anchor: {:?}",
            peer.stored()
        );
    });
}

// ---- the plain reown ----------------------------------------------------------------------

#[tokio::test]
async fn plain_reown_moves_the_definitions_anchored_at_the_path() {
    each_backend!(ObjectBinding::Strict, n, {
        seed(&n).await;
        // A definition anchored at zz that is carol's, not bob's: a reown from bob never touches it.
        n.deploy_ok("bob", &n.p("zz/{id}:cv"), "carol").await;
        let cv = n.p("zz/{id}:cv");
        let mut rec = n.st.store.deployment(&cv).unwrap().expect("record");
        rec.owner = "carol".to_string();
        n.st.store.put_deployment(&rec).unwrap();
        n.st.exec.reload_route(&cv);

        let want = routes_of(&n, &ANCHORED_AT_ZZ);
        let dry = n.op_reown(&n.p("zz"), false, true).await;
        assert_eq!(dry.status, StatusCode::OK, "{}", dry.text);
        assert_eq!(reown_routes(&dry), want, "the dry run lists the definitions anchored at the path: {}", dry.text);
        for r in ANCHORED_AT_ZZ {
            assert_eq!(n.st.store.deployment(&n.p(r)).unwrap().unwrap().owner, "bob", "a dry run changes nothing");
        }

        let real = n.op_reown(&n.p("zz"), false, false).await;
        assert_eq!(real.status, StatusCode::OK, "{}", real.text);
        assert_eq!(reown_routes(&real), want, "{}", real.text);
        for r in ANCHORED_AT_ZZ {
            assert_eq!(n.st.store.deployment(&n.p(r)).unwrap().unwrap().owner, "alice", "{} moved to alice", n.p(r));
        }
        // Not anchored at zz, or not bob's: left alone.
        for r in ELSEWHERE {
            assert_eq!(n.st.store.deployment(&n.p(r)).unwrap().unwrap().owner, "bob", "{} is anchored elsewhere", n.p(r));
        }
        assert_eq!(n.st.store.deployment(&cv).unwrap().unwrap().owner, "carol", "carol's definition is not bob's to move");
        // The child objects are not part of a plain reown.
        let child = n.st.store.get_attrs(&n.p("zz/1")).unwrap();
        assert_eq!(child.str_of("$owner"), Some("bob"), "plain reown moves the object itself only");

        // A node built over the same store sees the same owners.
        let peer = n.rebuilt();
        for r in ANCHORED_AT_ZZ {
            assert_eq!(peer.st.store.deployment(&peer.p(r)).unwrap().unwrap().owner, "alice");
        }
        // Bob can no longer manage a moved definition.
        let put = raw(
            &peer.st,
            "PUT",
            &format!("/v1/{}/policy", enc(&peer.p("zz/{id}:x"))),
            Some(peer.tok("bob")),
            Some("application/json"),
            r#"{"execute":["public"]}"#,
        )
        .await;
        assert_eq!(put.status, StatusCode::FORBIDDEN, "the previous owner is refused: {}", put.text);
    });
}

// ---- natives, shared state, and a deploy racing the delete -------------------------------

/// A native default is the host's, not the object owner's: it is never part of the cascade, so
/// it neither blocks the object's delete nor goes away with it.
#[tokio::test]
async fn a_native_default_does_not_block_its_objects_coupled_delete() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let tag: String = uniq("a").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let obj = format!("nat{tag}");
        let route = format!("{obj}/{{id}}:get");
        let n = Node::on_native(b.store.clone(), &runner, ObjectBinding::Strict, &route, "host-owner");
        n.mk("alice", &obj).await;
        assert!(n.st.exec.verb_registration_at(&route).is_some(), "control: the native is registered");
        let d = n.delete_obj("alice", &obj).await;
        assert_eq!(d.status, StatusCode::NO_CONTENT, "the native does not block the owner's delete: {}", d.text);
        let get = raw(&n.st, "GET", &format!("/v1/{obj}"), Some(n.tok("alice")), None, "").await;
        assert_eq!(get.status, StatusCode::NOT_FOUND, "the object is gone: {}", get.text);
        assert!(n.st.exec.verb_registration_at(&route).is_some(), "the native default survives the delete");
    }
}

/// The shared state a removed definition declared goes with it: the name created again finds none.
#[tokio::test]
async fn recreating_the_anchor_finds_no_shared_state_of_the_removed_definitions() {
    each_backend!(ObjectBinding::Strict, n, {
        seed(&n).await;
        let zz = n.p("zz");
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("k".to_string(), serde_json::Value::from("old".to_string()));
        for key in [format!("@shared/{zz}"), format!("@shared/{zz}/{{id}}"), format!("@shared/{zz}/{{id}}/sub/{{id}}")] {
            n.st.store.put_attrs(&key, &attrs).unwrap();
            assert!(!n.st.store.get_attrs(&key).unwrap().is_empty(), "control: {key} is seeded");
        }
        // bob's surviving children go first: another principal may not take the name while they
        // sit below it.
        for child in [format!("{zz}/1/sub/2"), format!("{zz}/1")] {
            assert_eq!(n.delete_obj("bob", &child).await.status, StatusCode::NO_CONTENT, "{child}");
        }
        let d = n.delete_obj("bob", &zz).await;
        assert_eq!(d.status, StatusCode::NO_CONTENT, "{}", d.text);
        assert_eq!(n.put_obj("carol", &zz).await, StatusCode::CREATED, "carol takes the name");
        for key in [format!("@shared/{zz}"), format!("@shared/{zz}/{{id}}"), format!("@shared/{zz}/{{id}}/sub/{{id}}")] {
            assert!(n.st.store.get_attrs(&key).unwrap().is_empty(), "{key} must not outlive the anchor");
        }
    });
}

/// A deploy of a definition anchored at X and a DELETE of X serialize: afterwards X and the
/// definition either both exist or both do not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deploy_racing_the_coupled_delete_never_leaves_an_orphan_definition() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let n = Arc::new(Node::on(b.store.clone(), &runner, ObjectBinding::Strict, None));
        for round in 0..30u64 {
            let obj = n.p(&format!("race{round}"));
            n.mk("alice", &obj).await;
            let route = format!("{obj}/{{id}}:x");
            let dep = {
                let n = n.clone();
                let route = route.clone();
                tokio::spawn(async move { n.deploy("alice", &route, "alice", "").await.status })
            };
            tokio::time::sleep(std::time::Duration::from_micros(150 * (round % 12))).await;
            let del = n.delete_obj("alice", &obj).await.status;
            let dep = dep.await.expect("deploy task");
            let object = raw(&n.st, "GET", &format!("/v1/{obj}"), Some(n.tok("alice")), None, "").await.status == StatusCode::OK;
            let stored = n.stored().contains(&n.p(&format!("race{round}/{{id}}:x")));
            let registered = n.defined(&n.p(&format!("race{round}/{{id}}:x"))).await;
            assert_eq!(
                object, stored,
                "round {round} (deploy {dep}, delete {del}): object present={object} but definition stored={stored}"
            );
            assert_eq!(stored, registered, "round {round}: the store and the registry agree");
        }
    }
}

/// Under auto-create, a deploy onto an absent anchor and another principal's PUT of that anchor
/// resolve to one winner: either the deployer owns the anchor and the definition is present, or
/// the other principal owns it and the deploy was refused. Never the definition under an anchor
/// someone else owns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_auto_create_deploy_racing_a_put_of_its_anchor_has_one_winner() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let n = Arc::new(Node::on(b.store.clone(), &runner, ObjectBinding::AutoCreate, None));
        let (mut deployer_won, mut other_won) = (0, 0);
        for round in 0..40u64 {
            let obj = n.p(&format!("ac{round}"));
            let route = format!("{obj}/{{id}}:x");
            let dep = {
                let n = n.clone();
                let route = route.clone();
                tokio::spawn(async move { n.deploy("alice", &route, "alice", "").await.status })
            };
            tokio::time::sleep(std::time::Duration::from_micros(700 * round)).await;
            let put = n.put_obj("bob", &obj).await;
            let dep = dep.await.expect("deploy task");
            let owner = n.st.store.get_attrs(&obj).expect("attrs").str_of("$owner").map(String::from);
            let canonical = n.p(&format!("ac{round}/{{id}}:x"));
            let stored = n.stored().contains(&canonical);
            let registered = n.defined(&canonical).await;
            assert_eq!(stored, registered, "round {round}: the store and the registry agree");
            if stored {
                deployer_won += 1;
                assert_eq!(dep, StatusCode::CREATED, "round {round}: a stored definition was accepted");
                assert_eq!(owner.as_deref(), Some("alice"), "round {round} (put {put}): the definition's anchor belongs to its deployer");
            } else {
                other_won += 1;
                assert_ne!(dep, StatusCode::CREATED, "round {round}: an accepted deploy left no definition");
                assert_eq!(owner.as_deref(), Some("bob"), "round {round} (deploy {dep}): the other principal owns the anchor");
            }
        }
        eprintln!("  {}: deployer won {deployer_won}, other principal won {other_won}", b.name);
    }
}

/// A failed deployment write under auto-create leaves no object the deploy created.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_auto_create_deploy_leaves_no_created_object() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        eprintln!("backend: {}", b.name);
        let fs = crate::tests::fault_store_tests::FaultStore::new(b.store.clone());
        let n = Node::on(fs.clone(), &runner, ObjectBinding::AutoCreate, None);
        let obj = n.p("acfail");
        let route = format!("{obj}/{{id}}:x");
        fs.fail_put_deployment();
        let r = n.deploy("alice", &route, "alice", "").await;
        assert_ne!(r.status, StatusCode::CREATED, "the deployment write failed: {}", r.text);
        assert!(fs.injected() > 0, "the fault fired");
        assert!(n.st.store.get_attrs(&obj).expect("attrs").is_empty(), "no object is left behind");
        assert!(!n.stored().contains(&n.p("acfail/{id}:x")));
        fs.heal();
        n.deploy_ok("alice", &route, "alice").await;
        assert_eq!(n.st.store.get_attrs(&obj).expect("attrs").str_of("$owner"), Some("alice"));
    }
}
