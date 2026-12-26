//! A deploy that makes a verb a lifecycle hook warns when an object without a `$policy` at its
//! pattern, created by somebody else, would not be readable by the hook's owner, because such a hook
//! is skipped (ADR-0035). Each row also fires the hook, so the warning and the run agree.
//!
//! `alice` deploys and owns the hooks, `bob` creates the objects, `carol` owns closed folders.
//! The hooks are JavaScript verbs: without the js-runner a test skips, and panics when
//! `RESTACT_REQUIRE_JS=1`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{Attrs, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, token_with, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const WARNING: &str = "this hook is skipped for an object its owner may not read: an object at this pattern without a $policy is readable only by its own owner; set $policy.read on the object, or \"inherit\": [\"read\"] on a folder above it";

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

#[derive(Clone, Copy)]
struct Setup {
    folder_rules: bool,
    sign_in: bool,
    hooks_on: bool,
}

const PLAIN: Setup = Setup { folder_rules: false, sign_in: true, hooks_on: true };
const RULES: Setup = Setup { folder_rules: true, sign_in: true, hooks_on: true };

struct World {
    st: Arc<AppState>,
    /// The test's own handle for planting records.
    store: Arc<dyn Store>,
    tag: String,
    sign_in: bool,
}

impl World {
    fn new(store: Arc<dyn Store>, runner: &str, s: Setup) -> World {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(s.folder_rules);
        World::over(Arc::new(exec), store, runner, s)
    }

    fn over(exec: Arc<dyn crate::executors::Executor>, store: Arc<dyn Store>, runner: &str, s: Setup) -> World {
        let secret = s.sign_in.then(|| SECRET.to_vec());
        let st = crate::tests::http_tests::mk_state(exec, secret, Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store.clone();
        st.policy_inheritance = s.folder_rules;
        st.lifecycle_hooks = s.hooks_on;
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag = uniq("w").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        World { st, store, tag, sign_in: s.sign_in }
    }

    /// The bearer of `who`, or none on a host without sign-in and for `anonymous`.
    fn bearer(&self, who: &str) -> Option<String> {
        (self.sign_in && who != "anonymous").then(|| token(who))
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        bearer: Option<String>,
        ctype: &str,
        body: &str,
    ) -> (StatusCode, String) {
        let mut b = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ctype);
        if let Some(t) = bearer {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    /// Deploys a marker hook at `route`; returns the `201` body.
    async fn deploy(&self, bearer: Option<String>, route: &str) -> Value {
        let src = format!(
            r#"function invoke(i){{
  var e = {{}}; try {{ e = JSON.parse(i); }} catch (x) {{}}
  var o = String(e.object || "direct").replace(/[^A-Za-z0-9]/g, "_");
  try {{ obj.setAt("mk{}/hits", "hit_" + o, "y"); }} catch (x) {{}}
  return "ran";
}}
"#,
            self.tag
        );
        let uri = format!("/act/modules?verb={route}&kind=action&object=allow&lang=text/javascript&wall_ms=30000");
        let (s, b) = self.send("POST", &uri, bearer, "text/javascript", &src).await;
        assert_eq!(s, StatusCode::CREATED, "deploy {route}: {b}");
        serde_json::from_str(&b).expect("deploy body is JSON")
    }

    async fn deploy_as_alice(&self, route: &str) -> Value {
        self.deploy(self.bearer("alice"), route).await
    }

    fn plant(&self, path: &str, owner: &str, policy: Option<&str>) {
        let mut m = Attrs::new();
        m.insert("$owner".to_string(), Value::from(owner));
        if let Some(p) = policy {
            m.insert("$policy".to_string(), Value::from(p));
        }
        self.store.put_attrs(path, &m).expect("plant");
    }

    async fn put(&self, who: &str, path: &str, body: &str) -> StatusCode {
        self.send("PUT", &format!("/act/{path}"), self.bearer(who), "application/json", body).await.0
    }

    async fn delete(&self, who: &str, path: &str) -> StatusCode {
        self.send("DELETE", &format!("/act/{path}"), self.bearer(who), "application/json", "").await.0
    }

    /// Whether a hook recorded `object`, read as the hook's owner.
    async fn ran(&self, object: &str) -> bool {
        let owner = if self.sign_in { "alice" } else { "anonymous" };
        let uri = format!("/act/mk{}/hits", self.tag);
        let (_, b) = self.send("GET", &uri, self.bearer(owner), "application/json", "").await;
        b.contains(&format!("hit_{}", object.replace(|c: char| !c.is_ascii_alphanumeric(), "_")))
    }
}

/// How many times the deploy body carries the warning.
fn warned(body: &Value) -> usize {
    body["warnings"].as_array().expect("warnings is an array").iter().filter(|w| *w == WARNING).count()
}

/// An object stored before the deploy, at `path` relative to the row's root.
struct Plant {
    path: &'static str,
    owner: &'static str,
    policy: Option<&'static str>,
}

fn at(path: &'static str, owner: &'static str, policy: &'static str) -> Plant {
    Plant { path, owner, policy: Some(policy) }
}

struct Row {
    name: &'static str,
    folder_rules: bool,
    plants: Vec<Plant>,
    /// The route below the row's root, hook name included.
    route: &'static str,
    /// The object, below the root, that `bob` creates to fire `onCreate`.
    object: &'static str,
}

const HANDS_PUBLIC: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"],"inherit":["read"]}"#;
const HANDS_ALICE: &str = r#"{"read":["sub:alice"],"write":["public"],"delete":["owner"],"inherit":["read"]}"#;
const HANDS_CAROL: &str = r#"{"read":["sub:carol"],"write":["public"],"delete":["owner"],"inherit":["read"]}"#;
const HANDS_OWNER: &str = r#"{"read":["owner"],"write":["public"],"delete":["owner"],"inherit":["read"]}"#;
const HANDS_EDITORS: &str = r#"{"read":["role:editor"],"write":["public"],"delete":["owner"],"inherit":["read"]}"#;
const CLOSES: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#;
const MARKED_ALICE: &str = r#"{"read":["sub:alice"],"write":["public"],"delete":["owner"],"inherit":true}"#;
const MARKED_CAROL: &str = r#"{"read":["sub:carol"],"write":["public"],"delete":["owner"],"inherit":true}"#;
const MARKED_OWNER: &str = r#"{"read":["owner"],"write":["public"],"delete":["owner"],"inherit":true}"#;
const PUBLIC_OBJECT: &str = r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#;

fn row(name: &'static str, plants: Vec<Plant>) -> Row {
    Row { name, folder_rules: false, plants, route: "/{id}:onCreate", object: "/1" }
}

impl Row {
    fn rules(mut self) -> Row {
        self.folder_rules = true;
        self
    }
    fn route(mut self, route: &'static str, object: &'static str) -> Row {
        (self.route, self.object) = (route, object);
        self
    }
}

/// Deploys and fires every row; returns the rows where warning or run is not as expected.
async fn check(rows: &[Row], expect_warning: bool) -> Vec<String> {
    let mut wrong = Vec::new();
    let Some(runner) = have_runner() else { return wrong };
    for b in backends() {
        for rules in [false, true] {
            let w = World::new(b.store.clone(), &runner, if rules { RULES } else { PLAIN });
            for (i, r) in rows.iter().enumerate().filter(|(_, r)| r.folder_rules == rules) {
                let name = format!("[{}] {}", b.name, r.name);
                let root = format!("{}r{i}", w.tag);
                for p in &r.plants {
                    w.plant(&format!("{root}{}", p.path), p.owner, p.policy);
                }
                let body = w.deploy_as_alice(&format!("{root}{}", r.route)).await;
                let count = warned(&body);
                if count != usize::from(expect_warning) {
                    wrong.push(format!("{name}: the warning appears {count} times: {}", body["warnings"]));
                }
                let object = format!("{root}{}", r.object);
                let status = w.put("bob", &object, r#"{"k":"v"}"#).await;
                assert!(status.is_success(), "{name}: bob creates {object}: {status}");
                if w.ran(&object).await == expect_warning {
                    wrong.push(format!("{name}: the hook ran={} for bob's object", expect_warning));
                }
            }
        }
    }
    wrong
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hook_that_would_be_skipped_is_warned_about() {
    let rows = vec![
        row("nothing above", vec![]),
        row("nothing above, folder rules on", vec![]).rules(),
        row("the nearest policy above closes", vec![at("", "carol", HANDS_PUBLIC), at("/g", "carol", CLOSES)])
            .route("/g/{id}:onCreate", "/g/1"),
        row("handed down to somebody else", vec![at("", "carol", HANDS_CAROL)]),
        row("handed down to the folder's owner, who is another", vec![at("", "carol", HANDS_OWNER)]),
        row("a marked anchor closed to the hook's owner", vec![at("", "carol", MARKED_CAROL)]).rules(),
        row("a concrete pattern with nothing stored", vec![]).route("/doc:onCreate", "/doc"),
    ];
    let wrong = check(&rows, true).await;
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hook_whose_owner_reads_what_is_created_is_not_warned_about() {
    let rows = vec![
        row("handed down by name", vec![at("", "carol", HANDS_ALICE)]),
        row("handed down to everyone", vec![at("", "carol", HANDS_PUBLIC)]),
        row("handed down to the folder's owner", vec![at("", "alice", HANDS_OWNER)]),
        row("handed down from further up", vec![at("", "carol", HANDS_PUBLIC)]).route("/g/h/{id}:onCreate", "/g/h/1"),
        row("a wildcard in the middle of the pattern", vec![at("", "carol", HANDS_PUBLIC)])
            .route("/{a}/sub/{id}:onCreate", "/x/sub/1"),
        row("a marked anchor that admits by name", vec![at("", "carol", MARKED_ALICE)]).rules(),
        row("a marked anchor of the hook's owner", vec![at("", "alice", MARKED_OWNER)]).rules(),
    ];
    let mut wrong = check(&rows, false).await;
    // Control: the same hosts do warn for a closed pattern.
    wrong.extend(check(&[row("control", vec![])], true).await);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The hook runs as its owner's name alone, so a role in the deployer's token admits nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_role_the_hook_runs_without_does_not_count() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let w = World::new(b.store.clone(), &runner, PLAIN);
        let root = format!("{}role", w.tag);
        w.plant(&root, "carol", Some(HANDS_EDITORS));
        let bearer = token_with("alice", json!({"roles": ["editor"]}));
        let body = w.deploy(Some(bearer), &format!("{root}/{{id}}:onCreate")).await;
        assert_eq!(warned(&body), 1, "[{}] {}", b.name, body["warnings"]);
        let object = format!("{root}/1");
        assert_eq!(w.put("bob", &object, r#"{"k":"v"}"#).await, StatusCode::CREATED);
        assert!(!w.ran(&object).await, "[{}] the hook holds no role", b.name);
        // Control: the hook does run for an object it may read.
        let open = format!("{root}/2");
        assert_eq!(w.put("bob", &open, PUBLIC_OBJECT).await, StatusCode::CREATED);
        assert!(w.ran(&open).await, "[{}] control: the hook is deployed and fires", b.name);
    }
}

/// A concrete pattern is judged on the stored object itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pattern_without_a_wildcard_is_judged_on_its_stored_object() {
    let Some(runner) = have_runner() else { return };
    const ADMITS_ALICE: &str = r#"{"read":["sub:alice"],"write":["owner"],"delete":["owner"]}"#;
    let mut wrong = Vec::new();
    for b in backends() {
        let w = World::new(b.store.clone(), &runner, PLAIN);
        // (case, stored owner, stored policy, who changes it, warned)
        let cases = [
            ("owned by the hook's owner", "alice", None, "alice", 0),
            ("its policy admits the hook's owner", "bob", Some(ADMITS_ALICE), "bob", 0),
            ("hidden from the hook's owner", "bob", None, "bob", 1),
        ];
        for (i, (case, owner, policy, writer, want)) in cases.into_iter().enumerate() {
            let object = format!("{}c{i}/doc", w.tag);
            w.plant(&object, owner, policy);
            let body = w.deploy_as_alice(&format!("{object}:onChange")).await;
            if warned(&body) != want {
                wrong.push(format!("[{}] {case}: {}", b.name, body["warnings"]));
            }
            let status = w.put(writer, &object, r#"{"k":"v2"}"#).await;
            assert!(status.is_success(), "[{}] {case}: change: {status}", b.name);
            if w.ran(&object).await != (want == 0) {
                wrong.push(format!("[{}] {case}: the hook ran={}", b.name, want != 0));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_lifecycle_hook_name_is_warned_about() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let w = World::new(b.store.clone(), &runner, PLAIN);
        let root = format!("{}names", w.tag);
        for hook in ["onChange", "onDelete"] {
            let body = w.deploy_as_alice(&format!("{root}/{{id}}:{hook}")).await;
            assert_eq!(warned(&body), 1, "[{}] {hook}: {}", b.name, body["warnings"]);
        }
        // bob creates, changes and deletes his own object: neither hook runs for it.
        let object = format!("{root}/1");
        assert_eq!(w.put("bob", &object, r#"{"k":"v"}"#).await, StatusCode::CREATED);
        assert_eq!(w.put("bob", &object, r#"{"k":"v2"}"#).await, StatusCode::NO_CONTENT);
        assert!(!w.ran(&object).await, "[{}] onChange is skipped", b.name);
        assert_eq!(w.delete("bob", &object).await, StatusCode::NO_CONTENT);
        assert!(!w.ran(&object).await, "[{}] onDelete is skipped", b.name);
        let open = format!("{root}/2");
        assert_eq!(w.put("bob", &open, PUBLIC_OBJECT).await, StatusCode::CREATED);
        assert_eq!(w.delete("bob", &open).await, StatusCode::NO_CONTENT);
        assert!(w.ran(&open).await, "[{}] control: a readable object fires onDelete", b.name);

        for other in ["notify", "onchange", "onCreated"] {
            let body = w.deploy_as_alice(&format!("{root}/{{id}}:{other}")).await;
            assert_eq!(warned(&body), 0, "[{}] {other}: {}", b.name, body["warnings"]);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redeploy_after_the_folder_is_opened_drops_the_warning() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let w = World::new(b.store.clone(), &runner, PLAIN);
        let root = format!("{}again", w.tag);
        let route = format!("{root}/{{id}}:onCreate");
        w.plant(&root, "carol", Some(CLOSES));
        let body = w.deploy_as_alice(&route).await;
        assert_eq!(warned(&body), 1, "[{}] closed: {}", b.name, body["warnings"]);
        w.plant(&root, "carol", Some(HANDS_PUBLIC));
        let body = w.deploy_as_alice(&route).await;
        assert_eq!(warned(&body), 0, "[{}] opened: {}", b.name, body["warnings"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn there_is_no_warning_without_sign_in_or_with_hooks_off() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let open = World::new(b.store.clone(), &runner, Setup { sign_in: false, ..PLAIN });
        let root = format!("{}nosign", open.tag);
        let body = open.deploy(None, &format!("{root}/{{id}}:onCreate")).await;
        assert_eq!(warned(&body), 0, "[{}] no sign-in: {}", b.name, body["warnings"]);
        let object = format!("{root}/1");
        assert_eq!(open.put("anonymous", &object, r#"{"k":"v"}"#).await, StatusCode::CREATED);
        assert!(open.ran(&object).await, "[{}] no sign-in: the hook runs", b.name);

        let off = World::new(b.store.clone(), &runner, Setup { hooks_on: false, ..PLAIN });
        let body = off.deploy_as_alice(&format!("{}off/{{id}}:onCreate", off.tag)).await;
        assert_eq!(warned(&body), 0, "[{}] hooks off: {}", b.name, body["warnings"]);

        let on = World::new(b.store.clone(), &runner, PLAIN);
        let body = on.deploy_as_alice(&format!("{}on/{{id}}:onCreate", on.tag)).await;
        assert_eq!(warned(&body), 1, "[{}] control: {}", b.name, body["warnings"]);
    }
}

impl World {
    /// The whole `201` body of a warned `onCreate` deploy under `root`, with the root's name replaced.
    async fn warned_answer(&self, root: &str) -> String {
        let body = self.deploy_as_alice(&format!("{root}/{{id}}:onCreate")).await;
        assert_eq!(warned(&body), 1, "{root}: {}", body["warnings"]);
        body.to_string().replace(root, "ROOT")
    }
}

/// The deployer learns nothing about a folder from the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_absent_folder_and_a_hidden_one_answer_alike() {
    let Some(runner) = have_runner() else { return };
    const HIDDEN: &str = r#"{"read":["sub:carol"],"write":["sub:carol"],"delete":["owner"]}"#;
    for b in backends() {
        let w = World::new(b.store.clone(), &runner, PLAIN);
        let (absent, hidden) = (format!("{}absent", w.tag), format!("{}hidden", w.tag));
        w.plant(&hidden, "carol", Some(HIDDEN));
        assert_eq!(w.warned_answer(&absent).await, w.warned_answer(&hidden).await, "[{}]", b.name);
    }
}

/// A store that cannot answer for a folder gives the warning, and the deploy stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_the_store_cannot_read_is_warned_about() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let store = FaultStore::new(b.store.clone());
        let w = World::new(store.clone(), &runner, PLAIN);
        let (sound, broken) = (format!("{}sound", w.tag), format!("{}broken", w.tag));
        w.plant(&sound, "carol", Some(HANDS_PUBLIC));
        w.plant(&broken, "carol", Some(HANDS_PUBLIC));
        let body = w.deploy_as_alice(&format!("{sound}/{{id}}:onCreate")).await;
        assert_eq!(warned(&body), 0, "[{}] control: {}", b.name, body["warnings"]);

        let injected = store.injected();
        store.fail_get_attrs(&broken);
        let body = w.deploy_as_alice(&format!("{broken}/{{id}}:onCreate")).await;
        assert_eq!(warned(&body), 1, "[{}] {}", b.name, body["warnings"]);
        assert!(store.injected() > injected, "[{}] the folder was never read", b.name);
    }
}

/// The hook fires inside a worker, and agrees with the warning the parent gave.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn under_process_isolation_the_warning_agrees_with_the_run() {
    let Some(runner) = have_runner() else { return };
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
    let inner = WasmtimeExecutor::new(store.clone()).unwrap();
    let mut pe =
        crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(bin);
    pe.set_worker_timeout_ms(30_000);
    let w = World::over(Arc::new(pe), store, &runner, PLAIN);

    for (name, policy, want) in [("shut", CLOSES, 1), ("open", HANDS_PUBLIC, 0)] {
        let root = format!("{}{name}", w.tag);
        w.plant(&root, "carol", Some(policy));
        let body = w.deploy_as_alice(&format!("{root}/{{id}}:onCreate")).await;
        assert_eq!(warned(&body), want, "{name}: {}", body["warnings"]);
        let object = format!("{root}/1");
        assert_eq!(w.put("bob", &object, r#"{"k":"v"}"#).await, StatusCode::CREATED);
        assert_eq!(w.ran(&object).await, want == 0, "{name}: the hook's run");
        // Control: the hook is deployed and fires in the worker.
        let public = format!("{root}/2");
        assert_eq!(w.put("bob", &public, PUBLIC_OBJECT).await, StatusCode::CREATED);
        assert!(w.ran(&public).await, "{name}: control");
    }
}
