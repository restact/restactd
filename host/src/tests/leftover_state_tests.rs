//! State left at a pattern below a deleted object is cleared (ADR-0030): `@shared` rows at the object's own path
//! and at the patterns anchored at it, unless a native verb there still declares a `shared` property.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::policy::{ObjectBinding, PropAcl, PropScope, PropertyDef, Subject};
use crate::store::{Attrs, FsStore, Query, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::{
    with_request_deadline, CascadeMode, DeployOptions, InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind,
    WasmtimeExecutor,
};
use crate::InvocationError;

/// Just over two pages of the state listing.
const MANY: usize = 520;

const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;

#[derive(Clone, Copy)]
struct Cfg {
    atomic: bool,
    strict: bool,
}

const LEVELS: [(&str, bool); 2] = [("conditional", false), ("atomic", true)];

fn strict(atomic: bool) -> Cfg {
    Cfg { atomic, strict: true }
}

#[derive(Clone, Copy, PartialEq)]
enum Route {
    DataPlane,
    /// `object.delete` by a verb bound to the object.
    Bound,
    /// `object.delete-at` from another object.
    At,
}

const ROUTES: [(&str, Route); 3] =
    [("data plane", Route::DataPlane), ("delete", Route::Bound), ("delete-at", Route::At)];

fn line_of(r: Result<(), InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

/// A native verb running `del`, `delat p`, `set n v` and `getat p n` lines.
fn interpreter() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let mut out = Vec::new();
        for line in input.lines() {
            let w: Vec<&str> = line.split(' ').collect();
            out.push(match w[..] {
                ["del"] => line_of(ctx.delete()),
                ["delat", p] => line_of(ctx.delete_at(p)),
                ["set", n, v] => line_of(ctx.set(n, v)),
                ["getat", p, n] => ctx.get_at(p, n).unwrap().unwrap_or_else(|| "<none>".into()),
                _ => format!("ERR:invalid-input:unknown line {line}"),
            });
        }
        Ok(out.join("\n").into_bytes())
    })
}

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

fn enc(path: &str) -> String {
    path.replace('{', "%7B").replace('}', "%7D")
}

fn row(v: &str) -> Attrs {
    Attrs::from([("cnt".to_string(), v.into())])
}

struct Resp {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
}

/// The whole answer, with the request's own path out of it.
fn whole(r: &Resp, path: &str) -> (StatusCode, Vec<(String, String)>, String) {
    let cut = |s: &str| s.replace(path, "<path>");
    (r.status, r.headers.iter().map(|(k, v)| (k.clone(), cut(v))).collect(), cut(&r.body))
}

/// A verb call that must have failed as a store fault.
fn assert_unavailable(out: Result<Vec<String>, String>, n: &str) {
    assert!(format!("{out:?}").to_lowercase().contains("unavailable"), "[{n}] a store fault: {out:?}");
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    fault: Arc<FaultStore>,
    store: Arc<dyn Store>,
    root: String,
    alice: String,
    bob: String,
}

impl Fx {
    /// Alice's `{root}/home` to run verbs from, and natives: `{root}/{id}:run` and, declaring a shared property,
    /// `{root}/sh/{id}:run`.
    async fn new(store: Arc<dyn Store>, cfg: Cfg, runner: Option<&str>) -> Fx {
        let fault = FaultStore::new(store.clone());
        let dynstore: Arc<dyn Store> = fault.clone();
        let mut exec = WasmtimeExecutor::new(dynstore.clone()).expect("executor");
        let binding = if cfg.strict { ObjectBinding::Strict } else { ObjectBinding::Implicit };
        exec.set_atomic_invocation(cfg.atomic);
        exec.set_events_enabled(true);
        exec.set_object_binding(binding);
        exec.set_policy_inheritance(true);
        let tag: String = uniq("ls").chars().filter(char::is_ascii_alphanumeric).collect();
        let root = format!("ls{}", tag.to_lowercase());
        let spec = || {
            let mut s = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
            s.granted_data = true;
            s.limits.wall_clock_ms = 60_000;
            s
        };
        let mut shared = spec();
        shared.data_properties = vec![PropertyDef {
            name: "cnt".into(),
            scope: PropScope::Shared,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
        }];
        exec.register_native_verb(&format!("{root}/sh/{{id}}:run"), shared, interpreter());
        exec.register_native_verb(&format!("{root}/{{id}}:run"), spec(), interpreter());
        let exec = Arc::new(exec);
        let st =
            crate::tests::http_tests::mk_state_bound(exec.clone(), Some(SECRET.to_vec()), Default::default(), binding);
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = dynstore;
        st.events_enabled = true;
        st.policy_inheritance = true;
        let st = Arc::new(st);
        if let Some(r) = runner {
            crate::bootstrap::bootstrap_js_runner(&st, r);
        }
        let fx = Fx { st, exec, fault, store, root, alice: token("alice"), bob: token("bob") };
        fx.object(&fx.home()).await;
        fx
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }
    fn home(&self) -> String {
        self.p("home")
    }

    async fn send(&self, method: &str, uri: &str, tok: &str, extra: &[(&str, &str)], body: &str) -> Resp {
        let mut b = Request::builder()
            .method(method)
            .uri(format!("/act/{uri}"))
            .header(header::AUTHORIZATION, format!("Bearer {tok}"));
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let mut headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).to_string()))
            .collect();
        headers.sort();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
    }
    async fn json(&self, method: &str, uri: &str, tok: &str, v: Value) -> Resp {
        self.send(method, uri, tok, &[("content-type", "application/json")], &v.to_string()).await
    }
    /// An object alice owns, public to read.
    async fn object(&self, path: &str) {
        let policy: Value = serde_json::from_str(PUBLIC_READ).unwrap();
        let r = self.json("PUT", path, &self.alice, json!({"a": "1", "$policy": policy})).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup PUT {path}: {}", r.body);
    }
    fn exists(&self, path: &str) -> bool {
        !self.store.get_attrs(path).expect("read").is_empty()
    }

    /// Store a state row at definition path `def`, with no verb there.
    fn seed_state(&self, def: &str) {
        self.store.put_attrs(&format!("@shared/{def}"), &row("5")).expect("seed state");
    }
    fn state(&self, def: &str) -> Attrs {
        self.store.get_attrs(&format!("@shared/{def}")).expect("read state")
    }
    fn states_below(&self, object: &str) -> usize {
        let pre = format!("@shared/{object}/");
        self.store.list_objects().expect("list").iter().filter(|k| k.starts_with(&pre)).count()
    }

    fn run(&self, who: &str, path: &str, ops: &str) -> Result<Vec<String>, String> {
        let out = self
            .exec
            .invoke(&format!("{path}:run"), Some(VerbKind::Action), &principal(who), ops.as_bytes().to_vec())
            .map_err(|e| format!("{e:?}"))?;
        Ok(String::from_utf8_lossy(&out).lines().map(String::from).collect())
    }

    /// Delete `object` as alice by `route`, which must succeed.
    async fn delete(&self, route: Route, object: &str, n: &str) {
        match route {
            Route::DataPlane => {
                let r = self.send("DELETE", object, &self.alice, &[], "").await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] DELETE {object}: {}", r.body);
            }
            Route::Bound => assert_eq!(self.run("alice", object, "del"), Ok(vec!["ok".to_string()]), "[{n}]"),
            Route::At => {
                let out = self.run("alice", &self.home(), &format!("delat {object}"));
                assert_eq!(out, Ok(vec!["ok".to_string()]), "[{n}]");
            }
        }
        assert!(!self.exists(object), "[{n}] control: {object} is gone");
    }

    /// Delete `object` as alice by `route`, which must fail as a store fault.
    async fn delete_fails(&self, route: Route, object: &str, n: &str) {
        match route {
            Route::DataPlane => {
                let r = self.send("DELETE", object, &self.alice, &[], "").await;
                assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] DELETE {object}: {}", r.body);
            }
            Route::Bound => assert_unavailable(self.run("alice", object, "del"), n),
            Route::At => assert_unavailable(self.run("alice", &self.home(), &format!("delat {object}")), n),
        }
    }

    /// A compiled verb `{object}/{id}:{name}` that `owner` owns. Returns its route.
    fn deploy_compiled(&self, object: &str, name: &str, owner: &str, set: fn(&mut DeployOptions)) -> String {
        let mut opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, true, true);
        opts.policy = crate::policy::Policy::default_for(owner);
        opts.deployed_by = Some(owner.to_string());
        set(&mut opts);
        let route = format!("{object}/{{id}}:{name}");
        self.exec
            .deploy(&route, &crate::tests::link_at_deploy_tests::verb_component(""), opts)
            .unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
        route
    }
    fn deployed(&self, route: &str) -> bool {
        self.store.deployment(route).expect("read the record").is_some()
    }
    /// A path that holds no object, with a verb of alice's still anchored there. Returns the verb's route.
    async fn absent_with_verb(&self, path: &str) -> String {
        self.object(path).await;
        let route = self.deploy_compiled(path, "v", "alice", |_| {});
        self.store.delete_attrs(path).expect("remove the row alone");
        route
    }

    /// Upload the JavaScript verb at `{object}/{id}:x` as `tok`, then declare `note` shared.
    async fn deploy_script(&self, tok: &str, object: &str, src: &str, n: &str) {
        let route = enc(&format!("{object}/{{id}}:x"));
        let uri = format!("modules?verb={route}&kind=action&lang=text/javascript&wall_ms=30000");
        let r = self.send("POST", &uri, tok, &[("content-type", "text/javascript")], src).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy: {}", r.body);
        let decl = json!({"dataProperties": [{"name": "note", "scope": "shared"}]});
        let r = self.json("PUT", &format!("{route}/props"), tok, decl).await;
        assert!(r.status.is_success(), "[{n}] props: {} {}", r.status, r.body);
    }
    async fn remove_script(&self, object: &str, n: &str) {
        let uri = format!("{}/code", enc(&format!("{object}/{{id}}:x")));
        let r = self.send("DELETE", &uri, &self.alice, &[], "").await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] remove the verb: {}", r.body);
    }
    async fn call_script(&self, tok: &str, object: &str, n: &str) -> String {
        let r = self.json("POST", &format!("{object}/1:x"), tok, json!({})).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] call {object}/1:x: {}", r.body);
        r.body
    }
}

const WRITE: &str = r#"function invoke(i){ obj.set("note", "earlier-value"); return "ok"; }"#;
const READ: &str = r#"function invoke(i){ return "read=" + String(obj.get("note")); }"#;

fn runner() -> Option<String> {
    crate::tests::anchored_definitions_tests::have_runner()
}

async fn state_of_a_removed_pattern_verb_is_cleared() {
    let Some(runner) = runner() else { return };
    let mut wrong = Vec::new();
    for b in backends() {
        for (level, atomic) in LEVELS {
            for (by, route) in ROUTES {
                let n = format!("{} {level} {by}", b.name);
                let fx = Fx::new(b.store.clone(), strict(atomic), Some(&runner)).await;
                let o = fx.p("rooms");
                let def = format!("{o}/{{id}}");
                fx.object(&o).await;
                fx.deploy_script(&fx.alice, &o, WRITE, &n).await;
                fx.call_script(&fx.alice, &o, &n).await;
                assert!(!fx.state(&def).is_empty(), "[{n}] premise: the value is stored");
                fx.remove_script(&o, &n).await;
                fx.delete(route, &o, &n).await;
                let left = fx.state(&def);
                if !left.is_empty() {
                    wrong.push(format!("[{n}] the state at the pattern is still stored"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "state left at a pattern below the object is cleared:\n{}", wrong.join("\n"));
}

async fn state_anchored_elsewhere_stays() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            for (by, route) in ROUTES {
                let n = format!("{} {level} {by}", b.name);
                let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
                let o = fx.p("rooms");
                fx.object(&o).await;
                let elsewhere = [
                    format!("{o}/a/{{id}}"),
                    format!("{o}/a"),
                    format!("{o}x/{{id}}"),
                    format!("{o}x"),
                    format!("{o}-old/{{id}}"),
                    format!("{}/{{id}}", fx.root),
                    // Literal segments, though they start with a brace.
                    format!("{o}/{{x}}y"),
                    format!("{o}/{{x}}y/{{id}}"),
                ];
                elsewhere.iter().for_each(|d| fx.seed_state(d));
                fx.delete(route, &o, &n).await;
                for d in &elsewhere {
                    assert_eq!(fx.state(d), row("5"), "[{n}] the state at {d} stays");
                }
            }
        }
    }
}

async fn state_of_a_native_that_shares_stays() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            for (by, route) in ROUTES {
                let n = format!("{} {level} {by}", b.name);
                let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
                let o = fx.p("sh");
                let def = format!("{o}/{{id}}");
                fx.object(&o).await;
                fx.seed_state(&def);
                fx.delete(route, &o, &n).await;
                assert_eq!(fx.state(&def), row("5"), "[{n}] the native's state stays");
            }
        }
    }
}

async fn implicit_binding_clears_nothing() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            for (by, route) in ROUTES {
                let n = format!("{} {level} {by}", b.name);
                let fx = Fx::new(b.store.clone(), Cfg { atomic, strict: false }, None).await;
                let o = fx.p("rooms");
                fx.object(&o).await;
                let defs = [o.clone(), format!("{o}/{{id}}")];
                defs.iter().for_each(|d| fx.seed_state(d));
                fx.fault.fail_page_keys();
                let before = fx.fault.injected();
                fx.delete(route, &o, &n).await;
                assert_eq!(fx.fault.injected(), before, "[{n}] nothing is listed");
                for d in &defs {
                    assert_eq!(fx.state(d), row("5"), "[{n}] the state at {d} stays");
                }
            }
        }
    }
}

async fn removing_only_the_verb_keeps_its_state() {
    let Some(runner) = runner() else { return };
    for b in backends() {
        for (level, atomic) in LEVELS {
            let n = format!("{} {level}", b.name);
            let fx = Fx::new(b.store.clone(), strict(atomic), Some(&runner)).await;
            let o = fx.p("rooms");
            let def = format!("{o}/{{id}}");
            fx.object(&o).await;
            fx.deploy_script(&fx.alice, &o, WRITE, &n).await;
            fx.call_script(&fx.alice, &o, &n).await;
            fx.remove_script(&o, &n).await;
            assert!(!fx.state(&def).is_empty(), "[{n}] the state stays with the verb removed");
            fx.deploy_script(&fx.alice, &o, READ, &n).await;
            let read = fx.call_script(&fx.alice, &o, &n).await;
            assert!(read.contains("earlier-value"), "[{n}] the uploaded verb finds its state: {read}");
        }
    }
}

async fn a_delete_that_does_not_happen_clears_nothing() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            let n = format!("{} {level}", b.name);
            let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
            let o = fx.p("rooms");
            fx.object(&o).await;
            let defs = [o.clone(), format!("{o}/{{id}}")];
            defs.iter().for_each(|d| fx.seed_state(d));
            let untouched = |step: &str| {
                assert!(fx.exists(&o), "[{n}] {step}: the object is still there");
                for d in &defs {
                    assert_eq!(fx.state(d), row("5"), "[{n}] {step}: the state at {d} stays");
                }
            };

            let r = fx.send("DELETE", &o, &fx.bob, &[], "").await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {}", r.body);
            untouched("not the owner");
            let out = fx.run("bob", &fx.home(), &format!("delat {o}"));
            assert_ne!(out, Ok(vec!["ok".to_string()]), "[{n}] bob's delete-at is refused");
            untouched("not the owner, delete-at");
            let r = fx.send("DELETE", &o, &fx.alice, &[("if-match", "\"stale\"")], "").await;
            assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] {}", r.body);
            untouched("stale If-Match");
            let mut opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, true, true);
            opts.policy = crate::policy::Policy::default_for("alice");
            opts.deployed_by = Some("alice".to_string());
            let route = format!("{o}/{{id}}:v");
            fx.exec
                .deploy(&route, &crate::tests::link_at_deploy_tests::verb_component(""), opts)
                .unwrap_or_else(|e| panic!("[{n}] deploy {route}: {e:?}"));
            let r = fx.send("DELETE", &format!("{o}?_cascade=refuse"), &fx.alice, &[], "").await;
            assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.body);
            untouched("cascade refused");
            fx.exec.registry().remove_exact(&format!("{o}/{{id}}"), "v");
            fx.store.delete_deployment(&route).expect("remove the verb's record");

            fx.fault.fail_delete_attrs(&o);
            let before = fx.fault.injected();
            let r = fx.send("DELETE", &o, &fx.alice, &[], "").await;
            assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.body);
            assert!(fx.fault.injected() > before, "[{n}] the row-delete fault did not fire");
            untouched("row delete failed");
            let before = fx.fault.injected();
            let out = fx.run("alice", &fx.home(), &format!("delat {o}"));
            assert_ne!(out, Ok(vec!["ok".to_string()]), "[{n}] delete-at reports the fault");
            assert!(fx.fault.injected() > before, "[{n}] the row-delete fault did not fire for delete-at");
            untouched("row delete failed, delete-at");
        }
    }
}

async fn a_failed_clean_up_refuses_the_delete() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            for (by, route) in ROUTES {
                for own_key in [false, true] {
                    let n = format!("{} {level} {by}, own path {own_key}", b.name);
                    let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
                    let o = fx.p("rooms");
                    let defs = [o.clone(), format!("{o}/{{id}}"), format!("{o}/{{id}}/b")];
                    fx.object(&o).await;
                    defs.iter().for_each(|d| fx.seed_state(d));
                    // A verb's delete is refused while a verb is anchored at the object.
                    let verb = (route == Route::DataPlane).then(|| fx.deploy_compiled(&o, "v", "alice", |_| {}));
                    fx.fault.fail_delete_attrs(&format!("@shared/{}", defs[usize::from(!own_key)]));
                    let before = fx.fault.injected();
                    fx.delete_fails(route, &o, &n).await;
                    assert!(fx.fault.injected() > before, "[{n}] the fault did not fire");
                    assert!(fx.exists(&o), "[{n}] the object is still there");
                    assert!(verb.iter().all(|v| fx.deployed(v)), "[{n}] the verb is still there");
                    for d in &defs {
                        assert_eq!(fx.state(d), row("5"), "[{n}] the state at {d} stays");
                    }
                    fx.fault.heal();
                    fx.delete(route, &o, &n).await;
                    assert!(!verb.iter().any(|v| fx.deployed(v)), "[{n}] the verb is gone");
                    for d in &defs {
                        assert!(fx.state(d).is_empty(), "[{n}] {d} is cleared");
                    }
                }
            }
        }
    }
}

async fn a_failed_listing_refuses_the_delete() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            for (by, route) in ROUTES {
                let n = format!("{} {level} {by}", b.name);
                let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
                let o = fx.p("rooms");
                let defs = [o.clone(), format!("{o}/{{id}}")];
                fx.object(&o).await;
                // Marked, so a delete that goes ahead leaves a tombstone.
                let marked = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"], "inherit": true});
                let r = fx.json("PUT", &o, &fx.alice, json!({"$policy": marked})).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] mark: {}", r.body);
                let tombstone = || fx.store.get_attrs(&format!("@replay-floor/{o}")).expect("read the tombstone");
                let events =
                    || fx.exec.event_bus().subscribe(&o, 0).0.into_iter().filter(|e| e.name == "onDelete").count();
                defs.iter().for_each(|d| fx.seed_state(d));
                fx.fault.fail_page_keys();
                let before = fx.fault.injected();
                fx.delete_fails(route, &o, &n).await;
                assert_eq!(fx.fault.injected(), before + 1, "[{n}] one failed listing");
                assert!(fx.exists(&o), "[{n}] the object is still there");
                assert_eq!(events(), 0, "[{n}] no onDelete event");
                assert!(tombstone().is_empty(), "[{n}] no tombstone");
                for d in &defs {
                    assert_eq!(fx.state(d), row("5"), "[{n}] the state at {d} stays");
                }
                fx.fault.heal();
                fx.delete(route, &o, &n).await;
                assert_eq!(events(), 1, "[{n}] control: one onDelete event");
                assert!(!tombstone().is_empty(), "[{n}] control: a tombstone");
                for d in &defs {
                    assert!(fx.state(d).is_empty(), "[{n}] {d} is cleared");
                }
            }
        }
    }
}

/// Two objects deleted in one commit: a failure for one refuses both.
async fn a_failed_clean_up_refuses_the_whole_commit() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), strict(true), None).await;
        let objects = [fx.p("rooms"), fx.p("halls")];
        for o in &objects {
            fx.object(o).await;
            fx.seed_state(&format!("{o}/{{id}}"));
        }
        fx.fault.fail_delete_attrs(&format!("@shared/{}/{{id}}", objects[1]));
        let ops = format!("delat {}\ndelat {}", objects[0], objects[1]);
        assert_unavailable(fx.run("alice", &fx.home(), &ops), b.name);
        for o in &objects {
            assert!(fx.exists(o), "[{}] {o} is still there", b.name);
            assert_eq!(fx.state(&format!("{o}/{{id}}")), row("5"), "[{}] the state below {o} stays", b.name);
        }
        fx.fault.heal();
        assert_eq!(fx.run("alice", &fx.home(), &ops), Ok(vec!["ok".to_string(); 2]), "[{}]", b.name);
        for o in &objects {
            assert!(!fx.exists(o), "[{}] {o} is gone", b.name);
            assert!(fx.state(&format!("{o}/{{id}}")).is_empty(), "[{}] the state below {o} is cleared", b.name);
        }
    }
}

async fn a_repeated_delete_clears_the_state_while_verbs_remain() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (level, atomic) in LEVELS {
            let n = format!("{} {level}", b.name);
            let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
            let o = fx.p("rooms");
            let verb = fx.absent_with_verb(&o).await;
            // No verb is left at either pattern.
            let defs = [o.clone(), format!("{o}/{{id}}"), format!("{o}/{{id}}/b")];
            let elsewhere = format!("{o}/a/{{id}}");
            defs.iter().for_each(|d| fx.seed_state(d));
            fx.seed_state(&elsewhere);
            fx.fault.fail_page_keys();
            let r = fx.send("DELETE", &o, &fx.alice, &[], "").await;
            if r.status != StatusCode::SERVICE_UNAVAILABLE {
                wrong.push(format!("[{n}] a failed listing answers {}: {}", r.status, r.body));
                continue;
            }
            assert!(fx.deployed(&verb), "[{n}] the verb is still there");
            for d in &defs {
                assert_eq!(fx.state(d), row("5"), "[{n}] the state at {d} stays");
            }
            fx.fault.heal();
            let r = fx.send("DELETE", &o, &fx.alice, &[], "").await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
            assert!(!fx.deployed(&verb), "[{n}] the verb is gone");
            for d in &defs {
                assert!(fx.state(d).is_empty(), "[{n}] {d} is cleared");
            }
            assert_eq!(fx.state(&elsewhere), row("5"), "[{n}] the state at {elsewhere} stays");
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

async fn a_refused_repeated_delete_clears_nothing_and_says_nothing_of_the_state() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            let n = format!("{} {level}", b.name);
            let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
            let none = fx.p("none");
            let mixed = fx.p("mixed");
            fx.absent_with_verb(&mixed).await;
            fx.deploy_compiled(&mixed, "w", "bob", |_| {});
            let owner = fx.p("owner");
            fx.object(&owner).await;
            fx.deploy_compiled(&owner, "v", "alice", |o| o.runs_as_owner = true);
            fx.store.delete_attrs(&owner).expect("remove the row alone");
            let invoker = fx.p("invoker");
            fx.object(&invoker).await;
            fx.deploy_compiled(&invoker, "v", "alice", |o| o.invoker_grant = true);
            fx.store.delete_attrs(&invoker).expect("remove the row alone");
            let refused = fx.p("refused");
            fx.absent_with_verb(&refused).await;

            let cases = [
                (&none, "", StatusCode::NOT_FOUND),
                (&mixed, "", StatusCode::NOT_FOUND),
                (&owner, "", StatusCode::CONFLICT),
                (&invoker, "", StatusCode::CONFLICT),
                (&refused, "?_cascade=refuse", StatusCode::CONFLICT),
            ];
            // A refused delete lists nothing.
            fx.fault.fail_page_keys();
            let listed = fx.fault.injected();
            for (path, query, status) in cases {
                let uri = format!("{path}{query}");
                let without = fx.send("DELETE", &uri, &fx.alice, &[], "").await;
                assert_eq!(without.status, status, "[{n}] {uri}: {}", without.body);
                let defs = [path.clone(), format!("{path}/{{id}}")];
                defs.iter().for_each(|d| fx.seed_state(d));
                let with = fx.send("DELETE", &uri, &fx.alice, &[], "").await;
                assert_eq!(whole(&with, path), whole(&without, path), "[{n}] {uri}");
                for d in &defs {
                    assert_eq!(fx.state(d), row("5"), "[{n}] {uri}: the state at {d} stays");
                }
            }

            // As long as `mixed`, so the two bodies have one length.
            let never = fx.p("never");
            let some = fx.send("DELETE", &mixed, &fx.alice, &[], "").await;
            let no = fx.send("DELETE", &never, &fx.alice, &[], "").await;
            assert_eq!(whole(&some, &mixed), whole(&no, &never), "[{n}] as for a path that never existed");
            assert_eq!(fx.fault.injected(), listed, "[{n}] no listing");
            fx.fault.heal();
        }
    }
}

async fn a_repeated_delete_keeps_the_state_a_native_shares() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            let n = format!("{} {level}", b.name);
            let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
            let o = fx.p("sh");
            fx.absent_with_verb(&o).await;
            let def = format!("{o}/{{id}}");
            fx.seed_state(&def);
            fx.seed_state(&o);
            let r = fx.send("DELETE", &o, &fx.alice, &[], "").await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
            assert_eq!(fx.state(&def), row("5"), "[{n}] the native's state stays");
            assert!(fx.state(&o).is_empty(), "[{n}] the state at the object's own path is cleared");
        }
    }
}

async fn more_state_rows_than_a_listing_page_are_cleared() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (level, atomic, by, route) in
            [("conditional", false, "data plane", Route::DataPlane), ("atomic", true, "delete-at", Route::At)]
        {
            let n = format!("{} {level} {by}", b.name);
            let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
            let o = fx.p("rooms");
            fx.object(&o).await;
            (0..MANY).for_each(|i| fx.seed_state(&format!("{o}/{{id}}/k{i:04}")));
            let other = format!("{o}x/{{id}}");
            fx.seed_state(&other);
            assert_eq!(fx.states_below(&o), MANY, "[{n}] premise: the rows are listed");
            fx.delete(route, &o, &n).await;
            let left = fx.states_below(&o);
            if left != 0 {
                wrong.push(format!("[{n}] {left} of {MANY} rows are still stored"));
            }
            assert_eq!(fx.state(&other), row("5"), "[{n}] the state at {other} stays");
        }
    }
    assert!(wrong.is_empty(), "state left at a pattern below the object is cleared:\n{}", wrong.join("\n"));
}

/// The frame's verb is gone by the time it commits, so the shared value it wrote is refused. Its delete of the
/// parent stays only at the conditional level, where it was made during the call.
async fn a_shared_write_with_no_definition_left_is_refused() {
    for b in backends() {
        for (level, atomic) in LEVELS {
            let n = format!("{} {level}", b.name);
            let fx = Fx::new(b.store.clone(), strict(atomic), None).await;
            let o = fx.p("sh");
            let (child, def) = (format!("{o}/k"), format!("{o}/{{id}}"));
            let gate = fx.p("gate");
            fx.object(&o).await;
            fx.object(&child).await;
            fx.object(&gate).await;
            let park = fx.fault.park_next_get_attrs(&gate);
            let (exec, route) = (fx.exec.clone(), format!("{child}:run"));
            let ops = format!("set cnt 3\ngetat {gate} a\ndelat {o}").into_bytes();
            let th = std::thread::spawn(move || exec.invoke(&route, Some(VerbKind::Action), &principal("alice"), ops));
            assert!(park.wait_reached(std::time::Duration::from_secs(60)), "[{n}] the hold did not fire");
            assert!(fx.exec.registry().remove_native(&def, "run"), "[{n}] control: the native was there");
            park.release();
            let out = th.join().expect("invocation thread");
            assert!(matches!(out, Err(InvokeError::Busy { retry_after_secs: 1, .. })), "[{n}] {out:?}");
            assert_eq!(fx.exists(&o), atomic, "[{n}] the parent");
            assert_eq!(fx.state(&def).get("cnt"), None, "[{n}] nothing is stored: {:?}", fx.state(&def));
        }
    }
}

/// The listing reads an index; the state of a definition the delete knows goes by its path.
async fn state_a_listing_misses_is_cleared_for_a_known_definition() {
    for (level, atomic) in LEVELS {
        for (at, present) in [("object there", true), ("no object", false)] {
            let n = format!("fs {level}, {at}");
            let dir = tempfile::tempdir().expect("tempdir");
            let fs = Arc::new(FsStore::open(dir.path()).expect("open FsStore"));
            let fx = Fx::new(fs.clone(), strict(atomic), None).await;
            let o = fx.p("rooms");
            fx.object(&o).await;
            let verb = fx.deploy_compiled(&o, "v", "alice", |_| {});
            if !present {
                fx.store.delete_attrs(&o).expect("remove the row alone");
            }
            let def = format!("{o}/{{id}}");
            fs.set_fail_index_write(true);
            assert!(fs.put_attrs(&format!("@shared/{def}"), &row("5")).is_err(), "[{n}] premise: the append failed");
            fs.set_fail_index_write(false);
            assert_eq!(fx.state(&def), row("5"), "[{n}] premise: the state is stored");
            assert_eq!(fx.states_below(&o), 0, "[{n}] premise: it is not listed");
            fx.delete(Route::DataPlane, &o, &n).await;
            assert!(!fx.deployed(&verb), "[{n}] the verb is gone");
            assert!(fx.state(&def).is_empty(), "[{n}] {def} is cleared");
        }
    }
}

/// A second handle on the store's directory stands for an isolation worker.
async fn state_another_handle_stored_is_cleared() {
    for (level, atomic) in LEVELS {
        for (by, route) in ROUTES {
            let n = format!("fs {level} {by}");
            let dir = tempfile::tempdir().expect("tempdir");
            let fs = Arc::new(FsStore::open(dir.path()).expect("open FsStore"));
            let fx = Fx::new(fs.clone(), strict(atomic), None).await;
            let o = fx.p("rooms");
            fx.object(&o).await;
            let def = format!("{o}/{{id}}");
            let q = Query { prefix: format!("@shared/{o}/"), limit: 10, ..Default::default() };
            let listed = || fs.page_keys(&q).expect("list").0.len();
            assert_eq!(listed(), 0, "[{n}] premise: the index view is current");
            let worker = FsStore::open_for_worker(dir.path(), None, None).expect("open the second handle");
            worker.put_attrs(&format!("@shared/{def}"), &row("5")).expect("write");
            assert_eq!(listed(), 0, "[{n}] premise: the view lacks the key");
            fx.delete(route, &o, &n).await;
            assert!(fx.state(&def).is_empty(), "[{n}] {def} is cleared");
        }
    }
}

/// A listing past the request deadline ends the delete with nothing removed.
async fn a_listing_past_the_deadline_refuses_the_delete() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), strict(false), None).await;
        let (here, gone) = (fx.p("here"), fx.p("gone"));
        fx.object(&here).await;
        let verb = fx.absent_with_verb(&gone).await;
        for o in [&here, &gone] {
            let defs = [o.clone(), format!("{o}/{{id}}")];
            defs.iter().for_each(|d| fx.seed_state(d));
            let delete = || fx.exec.object_delete(o, &principal("alice"), CascadeMode::Cascade, None);
            let out = with_request_deadline(Some(std::time::Instant::now()), delete);
            assert!(matches!(out, Err(InvokeError::Timeout)), "[{n}] {o}: {out:?}");
            assert!(fx.exists(&here) || o == &gone, "[{n}] the object is still there");
            assert!(fx.deployed(&verb), "[{n}] the verb is still there");
            for d in &defs {
                assert_eq!(fx.state(d), row("5"), "[{n}] the state at {d} stays");
            }
            delete().unwrap_or_else(|e| panic!("[{n}] {o}: {e:?}"));
            for d in &defs {
                assert!(fx.state(d).is_empty(), "[{n}] {d} is cleared");
            }
        }
    }
}

macro_rules! cell {
    ($name:ident, $case:ident) => {
        #[test]
        fn $name() {
            crate::tests::test_support::run_isolated_async_cases!(unpaused; $case,);
        }
    };
}

cell!(leftover_state_removed_pattern_verb, state_of_a_removed_pattern_verb_is_cleared);
cell!(leftover_state_anchored_elsewhere, state_anchored_elsewhere_stays);
cell!(leftover_state_native_that_shares, state_of_a_native_that_shares_stays);
cell!(leftover_state_implicit_binding, implicit_binding_clears_nothing);
cell!(leftover_state_verb_removed_parent_kept, removing_only_the_verb_keeps_its_state);
cell!(leftover_state_delete_not_done, a_delete_that_does_not_happen_clears_nothing);
cell!(leftover_state_failed_clean_up, a_failed_clean_up_refuses_the_delete);
cell!(leftover_state_failed_listing, a_failed_listing_refuses_the_delete);
cell!(leftover_state_failed_clean_up_in_a_commit, a_failed_clean_up_refuses_the_whole_commit);
cell!(leftover_state_repeated_delete, a_repeated_delete_clears_the_state_while_verbs_remain);
cell!(leftover_state_repeated_delete_refused, a_refused_repeated_delete_clears_nothing_and_says_nothing_of_the_state);
cell!(leftover_state_repeated_delete_native, a_repeated_delete_keeps_the_state_a_native_shares);
cell!(leftover_state_many_rows, more_state_rows_than_a_listing_page_are_cleared);
cell!(leftover_state_write_with_the_delete, a_shared_write_with_no_definition_left_is_refused);
cell!(leftover_state_unlisted, state_a_listing_misses_is_cleared_for_a_known_definition);
cell!(leftover_state_another_handle, state_another_handle_stored_is_cleared);
cell!(leftover_state_listing_deadline, a_listing_past_the_deadline_refuses_the_delete);
