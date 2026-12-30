//! restactd#2234: the verb tier's object delete. object.delete and object.delete-at (feature object-delete)
//! and the binary-value removal object.remove-bytes and object.remove-bytes-at (feature object-binary-write),
//! plus the NativeCtx equivalents, the binding-mode hand-over and the isolation wire.
//!
//! Fixture. The verbs under test are NATIVE verbs: one test-owned interpreter handler ([interpreter]) runs a
//! script of del / delat / rmb / rmbat / getb / set / get / ... lines through NativeCtx, which delegates to the
//! very same object host implementation a wasm guest reaches through the WIT imports. The WIT surface itself
//! (the linker, the guest-visible error shape) is covered by the odw_ tests, which deploy
//! examples/obj-remove-probe, a cargo-component verb that interprets the same script language through the
//! generated bindings (it also carries set-bytes, which NativeCtx has no method for).
//!
//! This file needs NativeCtx::{delete, delete_at, remove_bytes, remove_bytes_at}, WasmtimeExecutor::
//! set_object_binding and ObjectBinding::for_worker to compile; the odw_ tests also need the probe built against
//! a wit/object.wit that declares the four functions.
//!
//! Every behaviour test loops [backends] (Mem, Fs and, under --features postgres with RESTACT_DATABASE_URL,
//! PostgreSQL). Tests that count lifecycle hooks or run a script tier need the JS or Python runner and print a
//! SKIP without it. Process isolation is covered black-box by scripts/object-delete-test.sh, and at the wire by
//! the odi_ tests in process_exec.rs.
//!
//! Seams the implementation must provide (named here so a test never builds one):
//! - WasmtimeExecutor::set_object_binding(ObjectBinding): the binding mode the verb delete reads; the default
//!   is Strict.
//! - ObjectBinding::for_worker(Option<&str>) -> Result<ObjectBinding, String>.
//! - NativeCtx::{delete, delete_at, remove_bytes, remove_bytes_at}.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::policy::{ObjectBinding, PropAcl, PropScope, PropertyDef, Subject};
use crate::store::Store;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::BlobUnbounded;
use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

const PROBE_REL: &str = "../examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm";
/// An example that exists whenever scripts/build-examples.sh has run at all.
const SIBLING_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
const PY_RUNNER_REL: &str = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";

fn have_runner() -> Option<String> {
    crate::tests::anchored_definitions_tests::have_runner()
}

fn have_py_runner() -> Option<String> {
    let p = std::env::var("RESTACT_PY_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PY_RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_PY").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_PY=1 but py-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) py-runner unavailable");
    None
}

/// The probe component. When the other example verbs are built but the probe is not, the build was partial and
/// that must fail, not skip. A checkout with no example verbs at all skips, as every example test does.
fn have_probe() -> Option<Vec<u8>> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Ok(b) = std::fs::read(root.join(PROBE_REL)) {
        return Some(b);
    }
    if root.join(SIBLING_REL).exists() {
        panic!(
            "examples/obj-remove-probe is not built although the other example verbs are \
             (run scripts/build-examples.sh)"
        );
    }
    crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_remove_probe.wasm");
    None
}

/// Public read; bob (and the owner) may write; only the owner deletes.
const OPEN: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
/// Public read; bob may delete.
const BOB_DELETES: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner","sub:bob"]}"#;
const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
/// A governing anchor: its policy is marked inherit.
const ANCHOR: &str = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const ANCHOR_BOB_DELETES: &str =
    r#"{"inherit":true,"read":["owner","sub:bob"],"write":["owner"],"delete":["owner","sub:bob"]}"#;

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
    }
}

fn line_of(r: Result<(), InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

fn bytes_line(r: Result<Option<(String, Vec<u8>)>, InvocationError>) -> String {
    match r {
        Ok(Some((ct, b))) => format!("bytes:{}:{ct}", b.len()),
        Ok(None) => "<none>".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

/// The script interpreter every native test verb runs. One command per line, one result line per command (a
/// refused call renders as ERR:<code>:<message> and the script goes on):
/// set n v, get n, rm n, setat p n v, getat p n, rmat p n,
/// del, delat p, rmb, rmbat p, getb (the bound object's bytes: none or bytes:<len>:<type>), getbat p,
/// q prefix (the ordered query: q:<comma-separated paths>), setsub name, setsubat p name,
/// propdelat p (delat whose refusal ends the invocation with that very error), raise code message...,
/// fail (the invocation returns an error).
fn interpreter() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let mut out: Vec<String> = Vec::new();
        for line in input.lines().filter(|l| !l.trim().is_empty()) {
            let w: Vec<&str> = line.split(' ').collect();
            let a = |i: usize| w.get(i).copied().unwrap_or("");
            let res = match w[0] {
                "set" => line_of(ctx.set(a(1), a(2))),
                "get" => ctx.get(a(1)).unwrap().unwrap_or_else(|| "<none>".into()),
                "rm" => line_of(ctx.remove(a(1))),
                "setat" => line_of(ctx.set_at(a(1), a(2), a(3))),
                "getat" => ctx.get_at(a(1), a(2)).unwrap().unwrap_or_else(|| "<none>".into()),
                "rmat" => line_of(ctx.remove_at(a(1), a(2))),
                "del" => line_of(ctx.delete()),
                "delat" => line_of(ctx.delete_at(a(1))),
                "rmb" => line_of(ctx.remove_bytes()),
                "rmbat" => line_of(ctx.remove_bytes_at(a(1))),
                "getb" => bytes_line(ctx.get_bytes(ctx.object_path())),
                "getbat" => bytes_line(ctx.get_bytes(a(1))),
                "q" => match ctx.query(a(1), None, false, None, 100, None) {
                    Ok((rows, _)) => {
                        format!("q:{}", rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>().join(","))
                    }
                    Err(e) => format!("ERR:{}:{}", e.code, e.message),
                },
                "setsub" => line_of(ctx.set_subject(a(1))),
                "setsubat" => line_of(ctx.set_subject_at(a(1), a(2))),
                "propdelat" => match ctx.delete_at(a(1)) {
                    Ok(()) => "ok".to_string(),
                    Err(e) => return Err(e),
                },
                "raise" => {
                    return Err(InvocationError { code: a(1).into(), message: w[2usize.min(w.len())..].join(" ") });
                }
                "fail" => return Err(InvocationError { code: "probe-failed".into(), message: "asked to fail".into() }),
                other => format!("ERR:invalid-input:unknown command {other}"),
            };
            out.push(res);
        }
        Ok(out.join("\n").into_bytes())
    })
}

/// The code of an ERR:<code>:<message> result line.
fn code(line: &str) -> &str {
    line.strip_prefix("ERR:").and_then(|r| r.split(':').next()).unwrap_or("")
}

/// The message of an ERR:<code>:<message> result line.
fn msg(line: &str) -> &str {
    line.strip_prefix("ERR:").and_then(|r| r.split_once(':')).map(|x| x.1).unwrap_or("")
}

/// A result line with the path it names replaced, to compare an answer at one path with the answer at another.
fn norm(line: &str, path: &str) -> String {
    line.replace(path, "<P>")
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

/// What the caller is told for an invocation error: status, Retry-After, restact_code and detail.
async fn answer(route: &str, err: InvokeError) -> (u16, Option<String>, String, String) {
    let resp = crate::http_util::invoke_error_to_problem(route, err);
    let status = resp.status().as_u16();
    let retry = resp.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    let v: Value = serde_json::from_slice(&bytes).expect("a problem body");
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    (
        status,
        retry,
        if v.get("restact_code").is_some() { field("restact_code") } else { field("code") },
        field("detail"),
    )
}

/// One fixture configuration.
#[derive(Clone, Copy)]
struct Cfg {
    atomic: bool,
    strict: bool,
    inherit: bool,
    hooks: bool,
    /// Eventing on, but targeted-invalidation not advertised (the isolation posture).
    no_targeted: bool,
    /// An ADR-0087 secrets mount (ws/{ws}/secrets/{name}) with a backend that counts its purges.
    mount: bool,
    /// A host without `object-delete` (the executor's switch off).
    no_delete: bool,
}

impl Cfg {
    fn implicit() -> Cfg {
        Cfg {
            atomic: false,
            strict: false,
            inherit: false,
            hooks: true,
            no_targeted: false,
            mount: false,
            no_delete: false,
        }
    }
    fn atomic(self) -> Cfg {
        Cfg { atomic: true, ..self }
    }
    fn strict(self) -> Cfg {
        Cfg { strict: true, ..self }
    }
    fn inherit(self) -> Cfg {
        Cfg { inherit: true, ..self }
    }
    fn hooks_off(self) -> Cfg {
        Cfg { hooks: false, ..self }
    }
    fn no_targeted(self) -> Cfg {
        Cfg { no_targeted: true, ..self }
    }
    fn mount(self) -> Cfg {
        Cfg { mount: true, ..self }
    }
    fn no_delete(self) -> Cfg {
        Cfg { no_delete: true, ..self }
    }
}

const MOUNT: &str = "ws/{ws}/secrets/{name}";

/// A secrets backend that only counts the purges it is asked for.
struct CountingSecrets(Arc<std::sync::atomic::AtomicUsize>);
impl crate::secrets::SecretsBackend for CountingSecrets {
    fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        Ok(crate::secrets::SecretMeta { version: 1, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_000 })
    }
    fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _key: &str) -> std::io::Result<()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn resolve(&self, _key: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "counting (object_delete_tests)"
    }
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    fault: Arc<FaultStore>,
    /// Backend deletes a secrets-mount fixture saw.
    purges: Arc<std::sync::atomic::AtomicUsize>,
    root: String,
    alice: String,
    bob: String,
}

impl Fx {
    async fn new(store: Arc<dyn Store>, cfg: Cfg) -> Fx {
        Fx::build(store, cfg, None).await
    }

    async fn with_runner(store: Arc<dyn Store>, cfg: Cfg, runner: &str) -> Fx {
        Fx::build(store, cfg, Some(runner)).await
    }

    async fn build(store: Arc<dyn Store>, cfg: Cfg, runner: Option<&str>) -> Fx {
        let fault = FaultStore::new(store);
        let dynstore: Arc<dyn Store> = fault.clone();
        let mut exec = WasmtimeExecutor::new(dynstore.clone()).expect("executor");
        let binding = if cfg.strict { ObjectBinding::Strict } else { ObjectBinding::Implicit };
        exec.set_atomic_invocation(cfg.atomic);
        exec.set_events_enabled(true);
        exec.set_policy_inheritance(cfg.inherit);
        exec.set_object_binding(binding);
        exec.set_hooks_enabled(cfg.hooks);
        if cfg.no_delete {
            exec.set_object_delete_supported(false);
        }
        let purges = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        if cfg.mount {
            exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
            exec.set_secrets_backend(Arc::new(CountingSecrets(purges.clone())));
        }
        let tag: String = uniq("od").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let root = format!("od{tag}");
        let granted = |kind: VerbKind, data: bool| {
            let mut s = NativeVerbSpec::new(kind, crate::policy::Policy::default_for("alice"));
            s.granted_data = data;
            // The held cells park a verb inside its wall while other work runs.
            s.limits.wall_clock_ms = 60_000;
            s
        };
        // Objects under `{root}/sh/` run a verb that declares a `shared` member, which lives on the definition object.
        let shared_spec = || {
            let mut s = granted(VerbKind::Action, true);
            s.data_properties = vec![PropertyDef {
                name: "cnt".into(),
                scope: PropScope::Shared,
                final_: false,
                ty: None,
                default: None,
                inherit: false,
                acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
            }];
            s
        };
        exec.register_native_verb(&format!("{root}/sh/{{id}}:run"), shared_spec(), interpreter());
        // A verb at a literal route has no {id}: its definition object is the object it runs on.
        exec.register_native_verb(&format!("{root}/lib/x:run"), shared_spec(), interpreter());
        for pattern in [format!("{root}/{{id}}"), format!("{root}/notes/{{id}}")] {
            exec.register_native_verb(&format!("{pattern}:run"), granted(VerbKind::Action, true), interpreter());
            exec.register_native_verb(&format!("{pattern}:frun"), granted(VerbKind::Function, true), interpreter());
            exec.register_native_verb(&format!("{pattern}:nogrant"), granted(VerbKind::Action, false), interpreter());
        }
        let exec = Arc::new(exec);
        let st =
            crate::tests::http_tests::mk_state_bound(exec.clone(), Some(SECRET.to_vec()), Default::default(), binding);
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = dynstore;
        st.policy_inheritance = cfg.inherit;
        st.events_enabled = true;
        if cfg.mount {
            st.secrets_mount = Some(MOUNT.to_string());
        }
        if cfg.no_targeted {
            st.process_isolation = true;
        }
        let st = Arc::new(st);
        if let Some(r) = runner {
            crate::bootstrap::bootstrap_js_runner(&st, r);
        }
        let fx = Fx { st, exec, fault, purges, root, alice: token("alice"), bob: token("bob") };
        fx.must_put(&fx.alice, &fx.gate(), &format!(r#"{{"x":"1","$policy":{PUBLIC_READ}}}"#)).await;
        fx.seed(&fx.home(), json!({"x":"1"})).await;
        fx
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }
    fn gate(&self) -> String {
        format!("{}g", self.root)
    }
    /// An object the scripts run bound to when the object under test is not the bound one.
    fn home(&self) -> String {
        self.p("home")
    }

    async fn call(&self, method: &str, path: &str, who: Option<&str>, ctype: Option<&str>, body: &str) -> Resp {
        let mut b = Request::builder().method(method).uri(format!("/act/{path}"));
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
    }
    async fn put(&self, who: &str, path: &str, body: &str) -> Resp {
        self.call("PUT", path, Some(who), Some("application/json"), body).await
    }
    async fn must_put(&self, who: &str, path: &str, body: &str) {
        let r = self.put(who, path, body).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.body
        );
    }
    /// An object alice owns that bob may also write but not delete, with these members.
    async fn seed(&self, path: &str, members: Value) {
        self.seed_with_policy(path, members, OPEN).await
    }
    async fn seed_with_policy(&self, path: &str, members: Value, policy: &str) {
        let mut m = members;
        m["$policy"] = serde_json::from_str(policy).unwrap();
        self.must_put(&self.alice, path, &m.to_string()).await;
    }
    /// Store an object directly, owned by owner, for a state the data plane would not reach.
    fn seed_raw(&self, path: &str, owner: &str, members: Value, policy: &str) {
        let mut m: crate::store::Attrs =
            members.as_object().expect("object").iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        m.insert("$owner".into(), owner.into());
        m.insert("$policy".into(), policy.into());
        self.st.store.put_attrs(path, &m).expect("raw seed");
    }
    /// A binary object alice owns (the data plane's binary PUT), with the OPEN policy.
    async fn seed_blob(&self, path: &str, bytes: &str) {
        let r = self.call("PUT", path, Some(&self.alice), Some("image/png"), bytes).await;
        assert_eq!(r.status, StatusCode::CREATED, "binary PUT {path}: {}", r.body);
        let mut a = self.st.store.get_attrs(path).expect("read");
        a.insert("$policy".into(), OPEN.into());
        self.st.store.put_attrs(path, &a).expect("policy");
    }
    async fn get(&self, who: Option<&str>, path: &str) -> Resp {
        self.call("GET", path, who, None, "").await
    }
    async fn delete(&self, who: &str, path: &str) -> Resp {
        self.call("DELETE", path, Some(who), None, "").await
    }
    async fn members(&self, path: &str) -> Value {
        let r = self.get(Some(&self.alice), path).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.body);
        serde_json::from_str(&r.body).unwrap_or_else(|e| panic!("GET {path} is not JSON ({e}): {}", r.body))
    }
    async fn etag(&self, path: &str) -> String {
        let r = self.get(Some(&self.alice), path).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.body);
        r.headers.get(header::ETAG).and_then(|v| v.to_str().ok()).map(String::from).expect("an ETag")
    }
    fn stored(&self, path: &str) -> Option<crate::store::Attrs> {
        self.st.store.get_attrs(path).ok().filter(|m| !m.is_empty())
    }
    fn exists(&self, path: &str) -> bool {
        self.stored(path).is_some()
    }
    async fn features(&self) -> Vec<String> {
        let req = Request::builder().method("GET").uri("/.well-known/restact").body(Body::empty()).unwrap();
        let resp = crate::grants::test_router(&self.st).oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).expect("discovery json");
        doc["service"]["features"]
            .as_array()
            .expect("features")
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    }

    /// Store a verb definition (a component that does nothing) at route, deployed by owner.
    fn deploy_verb(&self, route: &str, owner: &str) {
        let mut o = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, true, true);
        o.policy = crate::policy::Policy::default_for(owner);
        o.deployed_by = Some(owner.to_string());
        self.exec
            .deploy(route, &crate::tests::link_at_deploy_tests::verb_component(""), o)
            .unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
    }
    fn deployed(&self, route: &str) -> bool {
        self.st.store.deployment(route).expect("deployment read").is_some()
    }

    fn names(&self, topic: &str) -> Vec<String> {
        self.exec.event_bus().subscribe(topic, 0).0.into_iter().map(|e| e.name).collect()
    }
    fn count(&self, topic: &str, name: &str) -> usize {
        self.names(topic).iter().filter(|n| n.as_str() == name).count()
    }

    fn kind_of(verb: &str) -> VerbKind {
        if verb == "frun" {
            VerbKind::Function
        } else {
            VerbKind::Action
        }
    }
    /// Invoke verb on path as who with the script ops; the invocation itself must succeed.
    fn run(&self, who: &str, verb: &str, path: &str, ops: &str) -> Vec<String> {
        self.try_run(who, verb, path, ops).unwrap_or_else(|e| panic!("invoke {path}:{verb} failed: {e:?}\nops:\n{ops}"))
    }
    fn try_run(&self, who: &str, verb: &str, path: &str, ops: &str) -> Result<Vec<String>, InvokeError> {
        self.try_run_as(&principal(who), verb, path, ops)
    }
    fn try_run_as(&self, pr: &Principal, verb: &str, path: &str, ops: &str) -> Result<Vec<String>, InvokeError> {
        let out =
            self.exec.invoke(&format!("{path}:{verb}"), Some(Self::kind_of(verb)), pr, ops.as_bytes().to_vec())?;
        Ok(String::from_utf8_lossy(&out).lines().map(String::from).collect())
    }

    /// Deploy bob's onChange, onCreate and onDelete hooks, each counting its runs per object on hits.
    async fn hooks(&self) {
        let hits = self.p("hits");
        self.must_put(
            &self.alice,
            &hits,
            r#"{"x":"1","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )
        .await;
        for (hook, prefix) in [("onChange", "h_"), ("onCreate", "c_"), ("onDelete", "d_")] {
            let src = format!(
                r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var k="{prefix}"+String(e.object||"direct").replace(/[^A-Za-z0-9]/g,"_"); var n=Number(obj.getAt("{hits}",k)||"0")+1; obj.setAt("{hits}",k,String(n)); return "ran"; }}"#
            );
            let q = format!(
                "verb={}/{{id}}:{hook}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
                self.root
            );
            let r = self.call("POST", &format!("modules?{q}"), Some(&self.bob), Some("text/javascript"), &src).await;
            assert_eq!(r.status, StatusCode::CREATED, "deploy {hook}: {}", r.body);
        }
    }
    /// How many times the hook with this counter prefix (h_, c_, d_) ran for path.
    async fn hook_runs(&self, prefix: &str, path: &str) -> u64 {
        let hits: Value =
            serde_json::from_str(&self.get(Some(&self.alice), &self.p("hits")).await.body).unwrap_or(Value::Null);
        let key = path.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        hits[format!("{prefix}{key}")].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0)
    }

    /// Invoke ops as who on path, parked inside the invocation at its gate line while during runs. The script must
    /// contain getat <gate> x. Asserts the park was reached, so a vacuous hold fails loudly.
    async fn held<F, Fut>(&self, who: &str, path: &str, ops: &str, during: F) -> Result<Vec<String>, InvokeError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let park = self.fault.park_next_get_attrs(&self.gate());
        let exec = self.exec.clone();
        let (route, pr, input) = (format!("{path}:run"), principal(who), ops.as_bytes().to_vec());
        let th = std::thread::spawn(move || exec.invoke(&route, Some(VerbKind::Action), &pr, input));
        assert!(
            park.wait_reached(std::time::Duration::from_secs(60)),
            "the verb never reached its gate read: the hold did not fire, so the case would be vacuous"
        );
        during().await;
        park.release();
        th.join().expect("invocation thread").map(|o| String::from_utf8_lossy(&o).lines().map(String::from).collect())
    }
    fn gate_line(&self) -> String {
        format!("getat {} x", self.gate())
    }
}

// ---------------------------------------------------------------------------------------------
// Discovery and schema
// ---------------------------------------------------------------------------------------------

async fn od_discovery_advertises_object_delete() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let features = fx.features().await;
        assert!(features.iter().any(|f| f == "object-delete"), "[{}] features: {features:?}", b.name);
        // The token sits beside the read tier it implies, not instead of it.
        assert!(features.iter().any(|f| f == "object-data-access"), "[{}] {features:?}", b.name);
        assert!(features.iter().any(|f| f == "object-remove"), "[{}] fixture sanity: {features:?}", b.name);
    }
}

/// A host whose executor lacks the feature does not advertise the token (and keeps every neighbour).
async fn od_discovery_omits_object_delete_when_unsupported() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Cfg::implicit().no_delete()).await;
        let features = fx.features().await;
        assert!(!features.iter().any(|f| f == "object-delete"), "[{}] features: {features:?}", b.name);
        assert!(features.iter().any(|f| f == "object-remove"), "[{}] fixture sanity: {features:?}", b.name);
    }
}

#[test]
fn od_schema_declares_object_delete() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    let tokens = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
    assert!(tokens.iter().any(|t| t == "object-delete"), "featureToken lacks object-delete");
}

#[test]
fn od_discovery_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        od_discovery_advertises_object_delete,
        od_discovery_omits_object_delete_when_unsupported,
    );
}

// ---------------------------------------------------------------------------------------------
// Answers and authority: the data plane's answers, by the same principal
// ---------------------------------------------------------------------------------------------

/// The owner deletes another object; the data plane agrees it is gone, and a later read in the same script sees
/// nothing.
async fn od_delete_at_owner_deletes() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (target, twin) = (fx.p("t1"), fx.p("t1-twin"));
        fx.seed(&target, json!({"a":"1"})).await;
        fx.seed(&twin, json!({"a":"1"})).await;
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {target}\ngetat {target} a"));
        assert_eq!(out, ["ok", "<none>"], "[{n}] {out:?}");
        assert_eq!(
            fx.get(Some(&fx.alice), &target).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] GET after the verb delete"
        );
        assert!(!fx.exists(&target), "[{n}] nothing stored");
        // Parity: the data plane's DELETE of the twin leaves the same absence.
        assert_eq!(fx.delete(&fx.alice, &twin).await.status, StatusCode::NO_CONTENT, "[{n}] control");
        assert_eq!(fx.get(Some(&fx.alice), &twin).await.status, StatusCode::NOT_FOUND, "[{n}] control");
        assert_eq!(fx.exists(&twin), fx.exists(&target), "[{n}] the same residue as the data plane");
    }
}

async fn od_delete_at_absent_is_not_found() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let free = fx.p("free");
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {free}"));
        assert_eq!(code(&out[0]), "not-found", "[{n}] {out:?}");
        assert_eq!(fx.delete(&fx.alice, &free).await.status, StatusCode::NOT_FOUND, "[{n}] the data plane agrees");
    }
}

/// A caller who may not read the object gets exactly the answer a free path gets, and the object stays.
async fn od_delete_at_non_reader_same_answer_as_absent() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (hidden, free) = (fx.p("hidden"), fx.p("free"));
        fx.seed_with_policy(&hidden, json!({"a":"1"}), OWNER_ONLY).await;
        let out = fx.run("bob", "run", &fx.home(), &format!("delat {hidden}\ndelat {free}"));
        assert_eq!(code(&out[0]), "not-found", "[{n}] {out:?}");
        assert_eq!(norm(&out[0], &hidden), norm(&out[1], &free), "[{n}] same code and message: {out:?}");
        let (dh, df) = (fx.delete(&fx.bob, &hidden).await, fx.delete(&fx.bob, &free).await);
        assert_eq!(dh.status, df.status, "[{n}] control: the data plane answers the two alike");
        assert!(fx.exists(&hidden), "[{n}] the hidden object stands");
    }
}

async fn od_delete_at_reader_without_delete_is_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("readable");
        fx.seed_with_policy(&o, json!({"a":"1"}), PUBLIC_READ).await;
        let out = fx.run("bob", "run", &fx.home(), &format!("delat {o}"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] {out:?}");
        assert_eq!(fx.delete(&fx.bob, &o).await.status, StatusCode::FORBIDDEN, "[{n}] the data plane agrees");
        assert!(fx.exists(&o), "[{n}] still there");
    }
}

/// Reserved, empty, dot-segment and over-long paths are refused as set-at refuses them, and nothing is removed.
async fn od_delete_at_unaddressable_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let keep = fx.p("keep");
        fx.seed(&keep, json!({"a":"1"})).await;
        for bad in ["", "@shared/x", "../x", "a/../b", "//"] {
            let out = fx.run("alice", "run", &fx.home(), &format!("setat {bad} a v\ndelat {bad}"));
            assert!(out[0].starts_with("ERR:"), "[{n}] control: set-at refuses {bad:?}: {out:?}");
            assert_eq!(code(&out[1]), "forbidden", "[{n}] delat {bad:?}: {out:?}");
        }
        let long = format!("{}/{}", fx.root, "a".repeat(1100));
        let out = fx.run("alice", "run", &fx.home(), &format!("setat {long} a v\ndelat {long}"));
        assert!(out[0].starts_with("ERR:"), "[{n}] control: set-at refuses the over-long path: {out:?}");
        assert_eq!(code(&out[1]), code(&out[0]), "[{n}] delat answers the over-long path as set-at does: {out:?}");
        assert!(fx.exists(&keep), "[{n}] nothing was removed");
    }
}

/// The reserved delegation paths are refused as set-at refuses them, whether or not an object is stored there, and
/// nothing is removed.
async fn od_delete_at_reserved_delegation_path_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let mut seen = Vec::new();
        // The grants segment is unique to this run: the PostgreSQL store is shared across tests.
        let (g_stored, g_free) = (format!("tokens/grants/{}", fx.root), format!("tokens/grants/{}f", fx.root));
        for (path, stored) in [(g_stored.as_str(), true), ("tokens/exchange", true), (g_free.as_str(), false)] {
            if stored {
                fx.seed_raw(path, "alice", json!({"a":"1"}), OPEN);
            }
            let out = fx.run("alice", "run", &fx.home(), &format!("delat {path}\nsetat {path} a v"));
            seen.push((path, stored, out, fx.exists(path)));
            if stored {
                let _ = fx.st.store.delete_attrs(path);
            }
        }
        for (path, stored, out, exists) in seen {
            assert_eq!(code(&out[0]), "forbidden", "[{n}] delat {path}: {out:?}");
            assert!(msg(&out[0]).contains("reserved path"), "[{n}] {path}: {out:?}");
            assert_eq!(out[0], out[1], "[{n}] delat answers {path} as set-at does: {out:?}");
            assert_eq!(exists, stored, "[{n}] {path}: nothing was removed and nothing created");
        }
    }
}

/// A function verb has no side effects: all four calls are refused and nothing is buffered.
async fn od_function_calls_are_forbidden_side_effect() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (o, other) = (fx.p("fn"), fx.p("fn-other"));
        fx.seed_blob(&o, "png-bytes").await;
        fx.seed(&other, json!({"a":"1"})).await;
        let out = fx.run("alice", "frun", &o, &format!("del\ndelat {other}\nrmb\nrmbat {other}\ngetb"));
        for (i, what) in ["del", "delat", "rmb", "rmbat"].iter().enumerate() {
            assert_eq!(code(&out[i]), "forbidden-side-effect", "[{n}] {what}: {out:?}");
        }
        assert!(
            out[4].starts_with("bytes:"),
            "[{n}] nothing was buffered: the function still reads the bytes: {out:?}"
        );
        assert!(fx.exists(&o) && fx.exists(&other), "[{n}] nothing was written");
    }
}

async fn od_without_object_grant_is_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (o, other) = (fx.p("nogrant"), fx.p("nogrant-other"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let out = fx.run("alice", "nogrant", &o, &format!("set a 9\ndel\ndelat {other}\nrmb\nrmbat {other}"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] control: set is refused without the grant: {out:?}");
        for (i, what) in ["del", "delat", "rmb", "rmbat"].iter().enumerate() {
            assert_eq!(code(&out[i + 1]), "forbidden", "[{n}] {what}: {out:?}");
        }
        assert!(fx.exists(&o) && fx.exists(&other), "[{n}] nothing removed");
    }
}

/// ADR-0187: a path outside Restact-Write-Scope is refused from the path alone, so an existing object and a free
/// path answer alike; a scope of none refuses the bound call too.
async fn od_write_scope_refuses_before_existence() {
    use crate::write_scope::{with_invoke_write_scope, WriteScope, REFUSAL};
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (o, free) = (fx.p("scoped"), fx.p("scoped-free"));
        fx.seed_blob(&o, "png-bytes").await;
        let scope = |t: &str| Some(Arc::new(WriteScope::parse_value(t).expect("a valid scope")));
        let inside = format!("\"{}\"", fx.home());
        let out = with_invoke_write_scope(scope(&inside), || {
            fx.run("alice", "run", &fx.home(), &format!("delat {o}\ndelat {free}\nrmbat {o}\nrmbat {free}"))
        });
        for line in &out {
            assert_eq!(code(line), "forbidden", "[{n}] {out:?}");
            assert!(line.contains(REFUSAL), "[{n}] the scope's fixed sentence: {out:?}");
        }
        assert_eq!(norm(&out[0], &o), norm(&out[1], &free), "[{n}] existing and free answer alike for delat");
        assert_eq!(norm(&out[2], &o), norm(&out[3], &free), "[{n}] and for rmbat");
        assert!(fx.exists(&o), "[{n}] nothing removed");
        let none = with_invoke_write_scope(scope("none"), || fx.run("alice", "run", &o, "del\nrmb"));
        for line in &none {
            assert_eq!(code(line), "forbidden", "[{n}] a scope of none refuses the bound calls: {none:?}");
            assert!(line.contains(REFUSAL), "[{n}] {none:?}");
        }
        assert!(fx.exists(&o), "[{n}] nothing removed under none");
    }
}

/// An anonymous runs-as caller gets the answer remove-at gives on the same object state, including an object
/// the anonymous subject owns.
async fn od_anonymous_matches_remove_at() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        for (label, owner) in [("alice-owned", "alice"), ("anonymous-owned", "anonymous")] {
            let (a, d) = (fx.p(&format!("anon-rm-{label}")), fx.p(&format!("anon-del-{label}")));
            for p in [&a, &d] {
                fx.seed_raw(p, owner, json!({"x":"1"}), PUBLIC_READ);
            }
            let anon = Principal::anonymous();
            let run = |ops: &str| {
                let out = fx.exec.invoke(
                    &format!("{}:run", fx.home()),
                    Some(VerbKind::Action),
                    &anon,
                    ops.as_bytes().to_vec(),
                );
                String::from_utf8_lossy(&out.unwrap_or_else(|e| panic!("invoke: {e:?}"))).to_string()
            };
            let rm = run(&format!("rmat {a} x"));
            let del = run(&format!("delat {d}"));
            let class = |l: &str| if l == "ok" { "ok".to_string() } else { code(l).to_string() };
            assert_eq!(class(&del), class(&rm), "[{n}/{label}] delat answers as rmat does: {del:?} vs {rm:?}");
        }
    }
}

/// The refusal texts name no principal (restactd#1495).
async fn od_policy_refusal_detail_names_no_principal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (readable, hidden, free) = (fx.p("pr-read"), fx.p("pr-hidden"), fx.p("pr-free"));
        fx.seed_with_policy(&readable, json!({"a":"1"}), PUBLIC_READ).await;
        fx.seed_with_policy(&hidden, json!({"a":"1"}), OWNER_ONLY).await;
        let out = fx.run(
            "bob",
            "run",
            &fx.home(),
            &format!("delat {readable}\ndelat {hidden}\ndelat {free}\ndelat @shared/x\nrmbat {hidden}"),
        );
        for line in &out {
            assert!(line.starts_with("ERR:"), "[{n}] {out:?}");
            for who in ["alice", "bob", "sub:"] {
                assert!(!line.contains(who), "[{n}] a refusal names {who}: {line}");
            }
        }
    }
}

#[test]
fn od_answers_and_authority_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        od_delete_at_owner_deletes,
        od_delete_at_absent_is_not_found,
        od_delete_at_non_reader_same_answer_as_absent,
        od_delete_at_reader_without_delete_is_forbidden,
        od_delete_at_unaddressable_forbidden,
        od_delete_at_reserved_delegation_path_forbidden,
        od_function_calls_are_forbidden_side_effect,
        od_without_object_grant_is_forbidden,
        od_write_scope_refuses_before_existence,
        od_anonymous_matches_remove_at,
        od_policy_refusal_detail_names_no_principal,
    );
}

// ---------------------------------------------------------------------------------------------
// Buffering and commit (conditional level)
// ---------------------------------------------------------------------------------------------

/// A bound del commits with the invocation: a later failure discards it, and a refused or discarded delete
/// publishes no onDelete.
async fn od_bound_delete_commits_only_on_success() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("bound");
        fx.seed(&o, json!({"a":"1"})).await;
        let err = fx.try_run("alice", "run", &o, "del\nfail");
        assert!(err.is_err(), "[{n}] the script ends in an error");
        assert!(fx.exists(&o), "[{n}] the buffered delete was discarded");
        assert_eq!(fx.count(&o, "onDelete"), 0, "[{n}] a discarded delete fires no onDelete");
        assert_eq!(fx.run("alice", "run", &o, "del"), ["ok"], "[{n}]");
        assert!(!fx.exists(&o), "[{n}] the delete alone commits");
        assert_eq!(fx.count(&o, "onDelete"), 1, "[{n}]");
    }
}

/// delat of the bound path is del: it is buffered, not applied at the call.
async fn od_delete_at_of_bound_path_is_buffered() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("self");
        fx.seed(&o, json!({"a":"1"})).await;
        assert!(fx.try_run("alice", "run", &o, &format!("delat {o}\nfail")).is_err(), "[{n}]");
        assert!(fx.exists(&o), "[{n}] a buffered delete of the bound path is discarded by the failure");
        assert_eq!(fx.run("alice", "run", &o, &format!("delat {o}")), ["ok"], "[{n}]");
        assert!(!fx.exists(&o), "[{n}]");
    }
}

/// At the default level a foreign delete commits at the call, as a foreign set-at does: a later trap does not
/// restore it.
async fn od_delete_at_conditional_commits_at_call() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (home, other) = (fx.p("cc-home"), fx.p("cc-other"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&other, json!({"b":"2"})).await;
        assert!(fx.try_run("alice", "run", &home, &format!("delat {other}\nfail")).is_err(), "[{n}]");
        assert!(!fx.exists(&other), "[{n}] the foreign delete stays committed");
        assert!(fx.exists(&home), "[{n}] control: the bound object is untouched");
    }
}

/// After a bound del every read in the frame sees the object absent.
async fn od_reads_after_delete_see_absent() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("reads");
        fx.seed_blob(&o, "png-bytes").await;
        let out = fx.run("alice", "run", &o, &format!("getb\ndel\nget a\ngetat {o} a\ngetb\ngetbat {o}"));
        assert!(out[0].starts_with("bytes:"), "[{n}] control: the bytes read before the delete: {out:?}");
        assert_eq!(&out[1..], ["ok", "<none>", "<none>", "<none>", "<none>"], "[{n}] {out:?}");
    }
}

/// A create and a delete in one frame leave nothing and publish nothing.
async fn od_pending_create_then_delete_writes_nothing() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let fresh = fx.p("fresh");
        let out = fx.run("alice", "run", &fresh, "set x 1\ndel");
        assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
        assert!(!fx.exists(&fresh), "[{n}] nothing stored");
        assert_eq!(fx.names(&fresh), Vec::<String>::new(), "[{n}] no onCreate and no onDelete");
    }
}

async fn od_set_then_delete_discards_writes() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("setdel");
        fx.seed(&o, json!({"a":"1"})).await;
        let before = fx.count(&o, "onChange");
        let out = fx.run("alice", "run", &o, "set a 2\ndel");
        assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
        assert!(!fx.exists(&o), "[{n}] gone");
        assert_eq!(fx.count(&o, "onChange"), before, "[{n}] the discarded write published no onChange");
        assert_eq!(fx.count(&o, "onDelete"), 1, "[{n}]");
    }
}

async fn od_second_delete_and_removals_after_delete_not_found() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("twice");
        fx.seed_blob(&o, "png-bytes").await;
        let out = fx.run("alice", "run", &o, "del\ndel\nrm a\nrmb");
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        for i in 1..4 {
            assert_eq!(code(&out[i]), "not-found", "[{n}] line {i}: {out:?}");
        }
    }
}

/// A write after a delete in the same frame is a conflict (the path is closed for the frame).
async fn od_write_after_delete_conflict() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (o, other) = (fx.p("conflict"), fx.p("conflict-other"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let out = fx.run("alice", "run", &o, "del\nset x 1");
        assert_eq!((out[0].as_str(), code(&out[1])), ("ok", "conflict"), "[{n}] {out:?}");
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {other}\nsetat {other} x 1\ngetat {other} a"));
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        assert_eq!(code(&out[1]), "conflict", "[{n}] setat after delat: {out:?}");
        assert_eq!(out[2], "<none>", "[{n}] {out:?}");
        assert!(!fx.exists(&other), "[{n}] the refused write recreated nothing");
    }
}

/// A bound delete closes only the deleted path: the verb's `shared` members live on its definition object, so they
/// stay readable and writable, commit with the frame, and the object's own members are closed.
async fn od_bound_delete_leaves_shared_members_writable() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("sh/bound");
        fx.seed(&o, json!({"a":"1"})).await;
        let out = fx.run(
            "alice",
            "run",
            &o,
            "set cnt 1\ndel\nget cnt\nset cnt 2\nget cnt\nrm cnt\nset cnt 3\nset a 9\nrm a\nget a",
        );
        assert_eq!(
            &out[..7],
            ["ok", "ok", "1", "ok", "2", "ok", "ok"],
            "[{n}] shared member after the delete: {out:?}"
        );
        assert_eq!(code(&out[7]), "conflict", "[{n}] the object's own member is closed: {out:?}");
        assert_eq!(code(&out[8]), "not-found", "[{n}] {out:?}");
        assert_eq!(out[9], "<none>", "[{n}] {out:?}");
        assert!(!fx.exists(&o), "[{n}] the object is gone");
        let shared = fx.st.store.get_attrs(&format!("@shared/{}/sh/{{id}}", fx.root)).expect("shared state");
        assert_eq!(shared.get("cnt"), Some(&json!("3")), "[{n}] the shared write committed with the frame: {shared:?}");
    }
}

/// A verb at a literal route has no {id}: its definition object is the object it runs on. A bound delete closes the
/// object's own members and leaves the shared member readable and writable, and the shared write commits.
async fn od_bound_delete_at_literal_route_leaves_shared_member_writable() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("lib/x");
        fx.seed(&o, json!({"a":"1"})).await;
        let out = fx.run(
            "alice",
            "run",
            &o,
            "set cnt 1\ndel\nget cnt\nset cnt 2\nget cnt\nrm cnt\nset cnt 3\nset a 9\nrm a\nget a",
        );
        assert_eq!(
            &out[..7],
            ["ok", "ok", "1", "ok", "2", "ok", "ok"],
            "[{n}] shared member after the delete: {out:?}"
        );
        assert_eq!(code(&out[7]), "conflict", "[{n}] the object's own member is closed: {out:?}");
        assert_eq!(code(&out[8]), "not-found", "[{n}] {out:?}");
        assert_eq!(out[9], "<none>", "[{n}] {out:?}");
        assert!(!fx.exists(&o), "[{n}] the object is gone");
        let shared = fx.st.store.get_attrs(&format!("@shared/{o}")).expect("shared state");
        assert_eq!(shared.get("cnt"), Some(&json!("3")), "[{n}] the shared write committed with the frame: {shared:?}");
    }
}

#[test]
fn od_buffering_and_commit_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        od_bound_delete_commits_only_on_success,
        od_delete_at_of_bound_path_is_buffered,
        od_delete_at_conditional_commits_at_call,
        od_reads_after_delete_see_absent,
        od_pending_create_then_delete_writes_nothing,
        od_set_then_delete_discards_writes,
        od_second_delete_and_removals_after_delete_not_found,
        od_write_after_delete_conflict,
        od_bound_delete_leaves_shared_members_writable,
        od_bound_delete_at_literal_route_leaves_shared_member_writable,
    );
}

// ---------------------------------------------------------------------------------------------
// atomic-invocation: a delete joins the write set, so a later failure leaves the object.
// ---------------------------------------------------------------------------------------------

mod atomic {
    use super::*;

    /// A delete is buffered with the frame at this level: a later failure leaves the object.
    pub(super) async fn od_atomic_frame_delete_joins_write_set() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic()).await;
            let (home, p, q) = (fx.p("at-home"), fx.p("at-p"), fx.p("at-q"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed(&p, json!({"a":"1"})).await;
            fx.seed(&q, json!({"b":"1"})).await;
            assert!(fx.try_run("alice", "run", &home, &format!("delat {p}\nfail")).is_err(), "[{n}]");
            assert!(fx.exists(&p), "[{n}] the failure left the deleted path in place");
            assert_eq!(fx.count(&p, "onDelete"), 0, "[{n}] and published nothing");
            let out = fx.run("alice", "run", &home, &format!("delat {p}\nsetat {q} b 2\ngetat {p} a"));
            assert_eq!(&out[..2], ["ok", "ok"], "[{n}] {out:?}");
            assert_eq!(out[2], "<none>", "[{n}] the frame sees its own delete: {out:?}");
            assert!(!fx.exists(&p), "[{n}] the delete committed");
            assert_eq!(fx.members(&q).await, json!({"b":"2"}), "[{n}] and so did the write beside it");
            assert_eq!(fx.count(&p, "onDelete"), 1, "[{n}]");
        }
    }

    /// The bound object and a foreign one leave together, or neither does.
    pub(super) async fn od_atomic_bound_and_foreign_deletes_commit_together() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic()).await;
            let (o, f, o2, f2) = (fx.p("bf-o"), fx.p("bf-f"), fx.p("bf-o2"), fx.p("bf-f2"));
            for p in [&o, &f, &o2, &f2] {
                fx.seed(p, json!({"a":"1"})).await;
            }
            assert!(fx.try_run("alice", "run", &o2, &format!("del\ndelat {f2}\nfail")).is_err(), "[{n}]");
            assert!(fx.exists(&o2) && fx.exists(&f2), "[{n}] a failing frame deleted neither");
            assert_eq!(fx.count(&o2, "onDelete") + fx.count(&f2, "onDelete"), 0, "[{n}] and published nothing");
            let out = fx.run("alice", "run", &o, &format!("del\ndelat {f}"));
            assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
            assert!(!fx.exists(&o) && !fx.exists(&f), "[{n}] both left");
            assert_eq!((fx.count(&o, "onDelete"), fx.count(&f, "onDelete")), (1, 1), "[{n}] one boundary each");
        }
    }

    /// An object the frame creates and deletes was never there: nothing is stored, published or fired.
    pub(super) async fn od_atomic_create_then_delete_stores_nothing() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic()).await;
            let (home, free) = (fx.p("cd-home"), fx.p("cd-free"));
            fx.seed(&home, json!({"a":"1"})).await;
            let out = fx.run("alice", "run", &home, &format!("setat {free} a 1\ndelat {free}"));
            assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
            assert!(!fx.exists(&free), "[{n}] nothing was stored");
            assert_eq!(fx.count(&free, "onCreate") + fx.count(&free, "onDelete"), 0, "[{n}] nothing was published");
        }
    }

    /// A path with nothing in the frame's view, or already deleted by it, finds nothing at the call.
    pub(super) async fn od_atomic_delete_of_an_absent_or_closed_path_is_not_found() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic()).await;
            let (home, p, free) = (fx.p("nf-home"), fx.p("nf-p"), fx.p("nf-free"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed(&p, json!({"a":"1"})).await;
            let out = fx.run("alice", "run", &home, &format!("delat {free}\ndelat {p}\ndelat {p}\nsetat {p} a 2"));
            assert_eq!(code(&out[0]), "not-found", "[{n}] absent: {out:?}");
            assert_eq!(out[1], "ok", "[{n}] {out:?}");
            assert_eq!(code(&out[2]), "not-found", "[{n}] already deleted by this frame: {out:?}");
            assert_eq!(code(&out[3]), "conflict", "[{n}] a write after the delete: {out:?}");
            assert!(!fx.exists(&p) && !fx.exists(&free), "[{n}] the one delete committed and nothing was recreated");
        }
    }

    /// The `onDelete` hook runs for a delete that committed, and for no other.
    pub(super) async fn od_atomic_hook_fires_only_for_a_committed_delete() {
        let Some(runner) = have_runner() else { return };
        for b in backends() {
            let n = b.name;
            let fx = Fx::with_runner(b.store.clone(), Cfg::implicit().atomic(), &runner).await;
            fx.hooks().await;
            let (home, lost, kept) = (fx.p("hk-home"), fx.p("hk-lost"), fx.p("hk-kept"));
            for p in [&home, &lost, &kept] {
                fx.seed(p, json!({"a":"1"})).await;
            }
            assert!(fx.try_run("alice", "run", &home, &format!("delat {lost}\nfail")).is_err(), "[{n}]");
            assert_eq!(fx.hook_runs("d_", &lost).await, 0, "[{n}] a discarded delete fires no hook");
            let out = fx.run("alice", "run", &home, &format!("delat {kept}"));
            assert_eq!(out, ["ok"], "[{n}] {out:?}");
            assert_eq!(fx.hook_runs("d_", &kept).await, 1, "[{n}] a committed one fires it once");
        }
    }

    /// Under strict binding a verb anchored at the object refuses the delete at the call, as at the conditional level.
    pub(super) async fn od_atomic_strict_anchored_object_refuses_at_the_call() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().strict()).await;
            let (home, o) = (fx.p("sa-home"), fx.p("sa-o"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed(&o, json!({"a":"1"})).await;
            let route = format!("{o}:v");
            fx.deploy_verb(&route, "alice");
            let out = fx.run("alice", "run", &home, &format!("delat {o}"));
            assert_eq!(code(&out[0]), "object-binding", "[{n}] {out:?}");
            assert!(fx.exists(&o) && fx.deployed(&route), "[{n}] the object and the verb remain");
            assert_eq!(fx.count(&o, "onDelete"), 0, "[{n}] nothing published");
        }
    }

    /// A delete is a foreign path in the frame's buffer: the 33rd distinct one is refused like a 33rd write.
    pub(super) async fn od_atomic_deletes_count_toward_the_foreign_path_cap() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic()).await;
            let home = fx.p("cap-home");
            fx.seed(&home, json!({"a":"1"})).await;
            let mut paths = Vec::new();
            for i in 0..33 {
                let p = fx.p(&format!("cap-{i}"));
                fx.seed(&p, json!({"a":"1"})).await;
                paths.push(p);
            }
            let ops: Vec<String> = paths.iter().map(|p| format!("delat {p}")).collect();
            let out = fx.run("alice", "run", &home, &ops.join("\n"));
            assert!(out[..32].iter().all(|l| l == "ok"), "[{n}] the first 32 buffer: {out:?}");
            assert_eq!(code(&out[32]), "object-too-large", "[{n}] the 33rd is refused: {out:?}");
            assert_eq!(paths.iter().filter(|p| fx.exists(p)).count(), 1, "[{n}] the 32 left, the refused one stays");
        }
    }

    /// A refusal at commit time (a verb deployed at the path between the call and the commit, strict binding)
    /// fails the whole invocation: the delete, the write beside it and the event are all dropped.
    pub(super) async fn od_atomic_commit_time_refusal_commits_nothing() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().strict()).await;
            let (home, p, q) = (fx.p("ar-home"), fx.p("ar-p"), fx.p("ar-q"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed(&p, json!({"a":"1"})).await;
            fx.seed(&q, json!({"b":"1"})).await;
            let route = format!("{p}:late");
            let ops = format!("delat {p}\nsetat {q} b 2\n{}", fx.gate_line());
            let res = fx
                .held("alice", &home, &ops, || async {
                    fx.deploy_verb(&route, "alice");
                })
                .await;
            assert!(fx.deployed(&route), "[{n}] the intercept fired: the verb was deployed during the hold");
            let err = res.expect_err("the commit refuses");
            let (status, _, restact_code, _) = answer(&home, err).await;
            assert_eq!((status, restact_code.as_str()), (409, "object-binding"), "[{n}]");
            assert!(fx.exists(&p), "[{n}] the delete was not applied");
            assert_eq!(fx.members(&q).await, json!({"b":"1"}), "[{n}] the write beside it was not applied");
            assert_eq!(fx.count(&p, "onDelete"), 0, "[{n}] no onDelete");
        }
    }

    /// ADR-0199 D2 in an atomic frame: a create the frame buffers under a marked anchor counts as a descendant, so
    /// deleting the anchor is refused and the whole frame commits nothing (the anchor's policy would otherwise
    /// stop governing the new child).
    pub(super) async fn od_atomic_pending_create_under_anchor_refuses_anchor_delete() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().inherit()).await;
            let (a, ctl) = (fx.p("c1-a"), fx.p("c1-ctl"));
            fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
            let err = fx
                .try_run("alice", "run", &fx.home(), &format!("setat {a}/kid k v\npropdelat {a}"))
                .expect_err("the anchor delete ends the invocation");
            let (status, _, restact_code, _) = answer(&a, err).await;
            assert_eq!((status, restact_code.as_str()), (409, "governing-anchor"), "[{n}]");
            assert!(fx.exists(&a), "[{n}] the anchor stands");
            assert!(!fx.exists(&format!("{a}/kid")), "[{n}] and the buffered child was not committed");
            assert_eq!(fx.count(&a, "onDelete"), 0, "[{n}] nothing published");
            // Control: a stored child is refused the same way.
            fx.seed_with_policy(&ctl, json!({"k":"v"}), ANCHOR).await;
            fx.must_put(&fx.alice, &format!("{ctl}/kid"), r#"{"k":"v"}"#).await;
            let err = fx.try_run("alice", "run", &fx.home(), &format!("propdelat {ctl}")).expect_err("refused");
            assert_eq!(answer(&ctl, err).await.2, "governing-anchor", "[{n}] control");
        }
    }

    /// The bound-object variant: the frame creates a child under the bound anchor, then deletes the anchor.
    pub(super) async fn od_atomic_bound_delete_with_pending_create_under_anchor_refused() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().inherit()).await;
            let a = fx.p("c1b-a");
            fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
            let out = fx.run("alice", "run", &a, &format!("setat {a}/kid k v\ndel"));
            assert_eq!(code(&out[1]), "governing-anchor", "[{n}] {out:?}");
            assert!(fx.exists(&a), "[{n}] the anchor stands");
            assert_eq!(fx.count(&a, "onDelete"), 0, "[{n}] nothing published");
        }
    }

    /// Deleting a marked anchor and only some of its stored children is refused; nothing is deleted.
    pub(super) async fn od_atomic_anchor_with_a_surviving_child_is_refused() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().inherit()).await;
            let a = fx.p("i2-a");
            fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
            for k in ["k1", "k2"] {
                fx.must_put(&fx.alice, &format!("{a}/{k}"), r#"{"k":"v"}"#).await;
            }
            let err = fx
                .try_run("alice", "run", &fx.home(), &format!("delat {a}/k1\npropdelat {a}"))
                .expect_err("the anchor delete ends the invocation");
            assert_eq!(answer(&a, err).await.2, "governing-anchor", "[{n}]");
            for p in [a.clone(), format!("{a}/k1"), format!("{a}/k2")] {
                assert!(fx.exists(&p), "[{n}] {p} stands");
            }
            assert_eq!(fx.count(&a, "onDelete") + fx.count(&format!("{a}/k1"), "onDelete"), 0, "[{n}]");
        }
    }

    /// Deleting every stored child and then the anchor in one frame succeeds, one onDelete each.
    pub(super) async fn od_atomic_children_then_anchor_succeeds() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().inherit()).await;
            let a = fx.p("i2s-a");
            let (k1, k2) = (format!("{a}/k1"), format!("{a}/k2"));
            fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
            for k in [&k1, &k2] {
                fx.must_put(&fx.alice, k, r#"{"k":"v"}"#).await;
            }
            let out = fx.run("alice", "run", &fx.home(), &format!("delat {k1}\ndelat {k2}\ndelat {a}"));
            assert_eq!(out, ["ok", "ok", "ok"], "[{n}] {out:?}");
            for p in [&a, &k1, &k2] {
                assert!(!fx.exists(p), "[{n}] {p} left");
                assert_eq!(fx.count(p, "onDelete"), 1, "[{n}] one onDelete for {p}");
            }
        }
    }

    /// A delete whose co-written put is refused at commit does not vanish: the invocation answers 409, and the
    /// object, the put and the event all stay unapplied.
    pub(super) async fn od_atomic_delete_with_a_put_refused_at_commit_conflicts() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic()).await;
            let (home, p, q) = (fx.p("i1-home"), fx.p("i1-p"), fx.p("i1-q"));
            for o in [&home, &p, &q] {
                fx.seed(o, json!({"a":"1"})).await;
            }
            let ops = format!("delat {p}\nsetat {q} a 2\n{}", fx.gate_line());
            let res = fx
                .held("alice", &home, &ops, || async {
                    // Withdraw alice's write on q between the call and the commit.
                    let mut at = fx.st.store.get_attrs(&q).expect("read");
                    at.insert("$policy".into(), r#"{"read":["public"],"write":["sub:bob"],"delete":["owner"]}"#.into());
                    fx.st.store.put_attrs(&q, &at).expect("narrow");
                })
                .await;
            let err = res.expect_err(&format!("[{n}] the commit refused a put, so the invocation fails"));
            assert_eq!(answer(&home, err).await.0, 409, "[{n}]");
            assert!(fx.exists(&p), "[{n}] the delete was not applied");
            assert_eq!(fx.members(&q).await["a"], "1", "[{n}] nor was the refused put");
            assert_eq!(fx.count(&p, "onDelete"), 0, "[{n}] no onDelete");
        }
    }

    /// Shared body: the invocation ends 409 governing-anchor and nothing of the frame is applied.
    async fn refused_over_new_child(n: &str, fx: &Fx, ops: &str, anchor: &str, kid: &str) {
        let err = fx.try_run("alice", "run", &fx.home(), ops).expect_err("the anchor delete ends the invocation");
        let (status, _, restact_code, _) = answer(anchor, err).await;
        assert_eq!((status, restact_code.as_str()), (409, "governing-anchor"), "[{n}]");
        assert!(fx.exists(anchor), "[{n}] the anchor stands");
        assert!(!fx.exists(kid), "[{n}] the child was not committed");
        assert_eq!(fx.count(anchor, "onDelete"), 0, "[{n}] nothing published");
    }

    /// The commit-time anchor check also sees a child the frame writes after the delete.
    pub(super) async fn od_atomic_delete_then_create_under_anchor_refused() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().inherit()).await;
            let a = fx.p("c2-a");
            fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
            let kid = format!("{a}/kid");
            refused_over_new_child(n, &fx, &format!("delat {a}\nsetat {kid} k v"), &a, &kid).await;
        }
    }

    /// A marked anchor that also goes in the set does not hide a create below it: the nested anchor's own child
    /// still refuses the outer delete.
    pub(super) async fn od_atomic_nested_anchor_delete_then_create_refused() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().inherit()).await;
            let (a, b2) = (fx.p("c4-a"), fx.p("c4-a/b"));
            fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
            fx.seed_with_policy(&b2, json!({"k":"v"}), ANCHOR).await;
            let kid = format!("{b2}/kid");
            refused_over_new_child(n, &fx, &format!("delat {a}\ndelat {b2}\nsetat {kid} k v"), &a, &kid).await;
            assert!(fx.exists(&b2), "[{n}] the nested anchor stands");
        }
    }

    /// An anchor that stays keeps governing its child: deleting the unmarked object above it is allowed.
    pub(super) async fn od_atomic_create_under_staying_anchor_then_delete_parent_succeeds() {
        for b in backends() {
            let n = b.name;
            let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().inherit()).await;
            let (a, b2) = (fx.p("c5-a"), fx.p("c5-a/b"));
            fx.seed(&a, json!({"k":"v"})).await;
            fx.seed_with_policy(&b2, json!({"k":"v"}), ANCHOR).await;
            let kid = format!("{b2}/kid");
            let out = fx.run("alice", "run", &fx.home(), &format!("setat {kid} k v\ndelat {a}"));
            assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
            assert!(!fx.exists(&a), "[{n}] the parent is gone");
            assert!(fx.exists(&b2) && fx.exists(&kid), "[{n}] the staying anchor and its new child stand");
        }
    }
}

#[test]
fn od_atomic_anchor_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        atomic::od_atomic_pending_create_under_anchor_refuses_anchor_delete,
        atomic::od_atomic_bound_delete_with_pending_create_under_anchor_refused,
        atomic::od_atomic_anchor_with_a_surviving_child_is_refused,
        atomic::od_atomic_children_then_anchor_succeeds,
        atomic::od_atomic_delete_with_a_put_refused_at_commit_conflicts,
        atomic::od_atomic_delete_then_create_under_anchor_refused,
        atomic::od_atomic_nested_anchor_delete_then_create_refused,
        atomic::od_atomic_create_under_staying_anchor_then_delete_parent_succeeds,
    );
}

/// At the conditional level creates commit at the call, so the stored-children check already sees them.
async fn od_conditional_create_then_anchor_delete_refused() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().inherit()).await;
        let a = fx.p("c1c-a");
        fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
        let out = fx.run("alice", "run", &fx.home(), &format!("setat {a}/kid k v\ndelat {a}"));
        assert_eq!(code(&out[1]), "governing-anchor", "[{n}] {out:?}");
        assert!(fx.exists(&a), "[{n}] the anchor stands");
    }
}

#[test]
fn od_conditional_anchor_cases() {
    crate::tests::test_support::run_isolated_async_cases!(unpaused; od_conditional_create_then_anchor_delete_refused);
}

#[test]
fn od_atomic_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        atomic::od_atomic_frame_delete_joins_write_set,
        atomic::od_atomic_commit_time_refusal_commits_nothing,
    );
}

#[test]
fn od_atomic_join_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        atomic::od_atomic_bound_and_foreign_deletes_commit_together,
        atomic::od_atomic_create_then_delete_stores_nothing,
        atomic::od_atomic_delete_of_an_absent_or_closed_path_is_not_found,
        atomic::od_atomic_hook_fires_only_for_a_committed_delete,
        atomic::od_atomic_strict_anchored_object_refuses_at_the_call,
        atomic::od_atomic_deletes_count_toward_the_foreign_path_cap,
    );
}

// ---------------------------------------------------------------------------------------------
// Strict binding: no verb removes a verb
// ---------------------------------------------------------------------------------------------

/// A stored verb bound exactly to the object refuses the delete, whoever wrote the verb, and removes nothing.
async fn od_strict_exact_verb_refuses_object_binding() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        for (label, writer) in [("owner", "alice"), ("other", "bob")] {
            let o = fx.p(&format!("sx-{label}"));
            fx.seed(&o, json!({"a":"1"})).await;
            let route = format!("{o}:v");
            fx.deploy_verb(&route, writer);
            let out = fx.run("alice", "run", &fx.home(), &format!("delat {o}"));
            assert_eq!(code(&out[0]), "object-binding", "[{n}/{label}] {out:?}");
            assert!(fx.exists(&o) && fx.deployed(&route), "[{n}/{label}] the object and the verb remain");
            assert_eq!(fx.count(&o, "onDelete"), 0, "[{n}/{label}] nothing published");
        }
    }
}

/// A pattern definition whose deepest concrete ancestor is the object refuses too.
async fn od_strict_pattern_anchor_refuses() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        let o = fx.p("sp");
        fx.seed(&o, json!({"a":"1"})).await;
        let route = format!("{o}/{{id}}:v");
        fx.deploy_verb(&route, "alice");
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {o}"));
        assert_eq!(code(&out[0]), "object-binding", "[{n}] {out:?}");
        assert!(fx.exists(&o) && fx.deployed(&route), "[{n}]");
    }
}

/// A record under a pattern anchors at the pattern's concrete ancestor, not at the record: deleting it works and
/// the verb stays.
async fn od_strict_record_under_pattern_deletes() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        let route = fx.p("notes/{id}:archive");
        fx.deploy_verb(&route, "alice");
        let rec = fx.p("notes/42");
        fx.seed(&rec, json!({"a":"1"})).await;
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {rec}"));
        assert_eq!(out, ["ok"], "[{n}] {out:?}");
        assert!(!fx.exists(&rec), "[{n}] the record is gone");
        assert!(fx.deployed(&route), "[{n}] the pattern verb remains");
    }
}

/// A stored verb bound exactly to an object may not delete that object, by del or by delat of its own path; the
/// same probe under a pattern, invoked on a record, may.
async fn od_strict_bound_delete_by_own_exact_verb_refused() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        let o = fx.p("sb");
        fx.seed(&o, json!({"a":"1"})).await;
        fx.deploy_probe_at(&format!("{o}:wrun"), &wasm);
        let out = fx.run("alice", "wrun", &o, &format!("del\ndelat {o}"));
        assert_eq!(code(&out[0]), "object-binding", "[{n}] {out:?}");
        assert_eq!(code(&out[1]), "object-binding", "[{n}] {out:?}");
        assert!(fx.exists(&o) && fx.deployed(&format!("{o}:wrun")), "[{n}] the object and its verb stand");
        fx.deploy_probe_at(&fx.p("notes/{id}:wrun"), &wasm);
        let rec = fx.p("notes/42");
        fx.seed(&rec, json!({"a":"1"})).await;
        assert_eq!(fx.run("alice", "wrun", &rec, "del"), ["ok"], "[{n}] a record under a pattern deletes");
        assert!(!fx.exists(&rec), "[{n}]");
    }
}

/// Authority comes first: a caller without delete authority never learns that a verb is bound there.
async fn od_strict_refusal_after_authority() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        let (readable, hidden, free) = (fx.p("sa-read"), fx.p("sa-hidden"), fx.p("sa-free"));
        fx.seed_with_policy(&readable, json!({"a":"1"}), PUBLIC_READ).await;
        fx.seed_with_policy(&hidden, json!({"a":"1"}), OWNER_ONLY).await;
        fx.deploy_verb(&format!("{readable}:v"), "alice");
        fx.deploy_verb(&format!("{hidden}:v"), "alice");
        let out = fx.run("bob", "run", &fx.home(), &format!("delat {readable}\ndelat {hidden}\ndelat {free}"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] a reader without delete: {out:?}");
        assert_eq!(code(&out[1]), "not-found", "[{n}] a non-reader: {out:?}");
        assert_eq!(norm(&out[1], &hidden), norm(&out[2], &free), "[{n}] the free-path answer: {out:?}");
        assert!(out.iter().all(|l| code(l) != "object-binding"), "[{n}] never object-binding: {out:?}");
    }
}

/// With inheritance on, an anchored verb is refused before the governing-anchor rule is evaluated.
async fn od_strict_refusal_before_governing_anchor() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict().inherit()).await;
        let a = fx.p("sg-anchor");
        fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
        fx.must_put(&fx.alice, &format!("{a}/kid"), r#"{"k":"v"}"#).await;
        fx.deploy_verb(&format!("{a}:v"), "alice");
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {a}"));
        assert_eq!(code(&out[0]), "object-binding", "[{n}] {out:?}");
        assert!(fx.exists(&a) && fx.exists(&format!("{a}/kid")), "[{n}] nothing removed");
    }
}

/// The detail is fixed: it names neither the verb nor the route.
async fn od_strict_detail_names_no_verb() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        let o = fx.p("sd");
        fx.seed(&o, json!({"a":"1"})).await;
        fx.deploy_verb(&format!("{o}:zzsecretverbname"), "bob");
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {o}"));
        assert_eq!(code(&out[0]), "object-binding", "[{n}] {out:?}");
        let detail = msg(&out[0]);
        assert!(!detail.is_empty(), "[{n}] a refusal carries a detail");
        for leak in ["zzsecretverbname", o.as_str(), fx.root.as_str(), "bob"] {
            assert!(!detail.contains(leak), "[{n}] the detail names {leak}: {detail}");
        }
    }
}

/// Under implicit binding the data plane leaves verbs alone and so does the verb delete.
async fn od_implicit_delete_leaves_verbs() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (o, twin) = (fx.p("im"), fx.p("im-twin"));
        for p in [&o, &twin] {
            fx.seed(p, json!({"a":"1"})).await;
            fx.deploy_verb(&format!("{p}:v"), "alice");
        }
        assert_eq!(fx.run("alice", "run", &fx.home(), &format!("delat {o}")), ["ok"], "[{n}]");
        assert_eq!(fx.delete(&fx.alice, &twin).await.status, StatusCode::NO_CONTENT, "[{n}] control");
        assert!(!fx.exists(&o), "[{n}] deleted");
        assert_eq!(
            (fx.deployed(&format!("{o}:v")), fx.exists(&twin)),
            (fx.deployed(&format!("{twin}:v")), false),
            "[{n}] the verb's fate matches the data plane's"
        );
        assert!(fx.deployed(&format!("{o}:v")), "[{n}] the verb stays under implicit binding");
        assert!(fx.exec.verb_info(&format!("{o}:v")).is_some(), "[{n}] and still resolves");
    }
}

/// The `@shared/<path>` state goes only in a binding mode that removes the verbs with the object: a verb that stays
/// deployed keeps its shared state. Both delete routes, at both consistency levels.
async fn od_shared_state_follows_the_binding_mode() {
    for b in backends() {
        for (level, cfg) in [("conditional", Cfg::implicit()), ("atomic", Cfg::implicit().atomic())] {
            for (binding, cfg) in [("implicit", cfg), ("strict", cfg.strict())] {
                for route in ["data plane", "verb"] {
                    let n = format!("{} {level} {binding} {route}", b.name);
                    let fx = Fx::new(b.store.clone(), cfg).await;
                    let o = fx.p("sh");
                    fx.seed(&o, json!({"a":"1"})).await;
                    // Under strict binding a verb may not delete an object that has one bound, so that cell has only
                    // the state an earlier definition left.
                    let bound = binding == "implicit" || route == "data plane";
                    if bound {
                        fx.deploy_verb(&format!("{o}:v"), "alice");
                    }
                    let shared = format!("@shared/{o}");
                    let row = crate::store::Attrs::from([("cnt".to_string(), "5".into())]);
                    b.store.put_attrs(&shared, &row).expect("seed the shared state");
                    if route == "verb" {
                        // The write beside the delete is no reason to keep the state.
                        let out = fx.run("alice", "run", &fx.home(), &format!("set x 2\ndelat {o}"));
                        assert_eq!(out, ["ok", "ok"], "[{n}]");
                    } else {
                        assert_eq!(fx.delete(&fx.alice, &o).await.status, StatusCode::NO_CONTENT, "[{n}]");
                    }
                    assert!(!fx.exists(&o), "[{n}] control: the object is gone");
                    let kept = b.store.get_attrs(&shared).expect("read the shared state");
                    if binding == "implicit" {
                        assert!(fx.deployed(&format!("{o}:v")), "[{n}] control: the verb stays");
                        assert_eq!(kept, row, "[{n}] and so does its shared state");
                    } else {
                        assert!(!fx.deployed(&format!("{o}:v")), "[{n}] control: no verb is left");
                        assert!(kept.is_empty(), "[{n}] the shared state goes too: {kept:?}");
                    }
                }
            }
        }
    }
}

/// A delete leaves the shared state of every definition it does not remove, in both binding modes: a definition whose
/// path reads like the object's own, a native at the object's path, and a native beside a removed definition.
async fn od_delete_keeps_the_shared_state_of_definitions_it_leaves() {
    for b in backends() {
        for (level, cfg) in [("conditional", Cfg::implicit()), ("atomic", Cfg::implicit().atomic())] {
            for (binding, cfg) in [("implicit", cfg), ("strict", cfg.strict())] {
                for route in ["data plane", "verb"] {
                    let n = format!("{} {level} {binding} {route}", b.name);
                    let fx = Fx::new(b.store.clone(), cfg).await;
                    let row = crate::store::Attrs::from([("cnt".to_string(), "5".into())]);
                    let uploaded = fx.p("defs/{id}:v");
                    fx.deploy_verb(&uploaded, "alice");
                    for (label, owner, object, def_path) in [
                        ("same text", "bob", fx.p("defs/{id}"), fx.p("defs/{id}")),
                        ("native at the path", "alice", fx.p("lib/x"), fx.p("lib/x")),
                    ] {
                        fx.seed_raw(&object, owner, json!({"a":"1"}), PUBLIC_READ);
                        let shared = format!("@shared/{def_path}");
                        b.store.put_attrs(&shared, &row).expect("seed the shared state");
                        if route == "verb" {
                            let out = fx.run(owner, "run", &fx.home(), &format!("delat {object}"));
                            assert_eq!(out, ["ok"], "[{n}/{label}]");
                        } else {
                            let who = if owner == "bob" { &fx.bob } else { &fx.alice };
                            let at = object.replace('{', "%7B").replace('}', "%7D");
                            assert_eq!(fx.delete(who, &at).await.status, StatusCode::NO_CONTENT, "[{n}/{label}]");
                        }
                        assert!(!fx.exists(&object), "[{n}/{label}] control: the object is gone");
                        assert_eq!(b.store.get_attrs(&shared).expect("read"), row, "[{n}/{label}] the state stays");
                    }
                    assert!(fx.deployed(&uploaded), "[{n}] control: the definition stays");
                }
            }
        }
        // The cascade removes the uploaded definition; the native at the same path keeps their shared state.
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        let (o, uploaded) = (fx.p("sh"), fx.p("sh/{id}:v"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.deploy_verb(&uploaded, "alice");
        let shared = format!("@shared/{o}/{{id}}");
        let row = crate::store::Attrs::from([("cnt".to_string(), "5".into())]);
        b.store.put_attrs(&shared, &row).expect("seed the shared state");
        assert_eq!(fx.delete(&fx.alice, &o).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert!(!fx.deployed(&uploaded), "[{n}] control: the cascade removed the uploaded definition");
        assert_eq!(b.store.get_attrs(&shared).expect("read"), row, "[{n}] the native's state stays");
        // The native beside this one declares nothing shared, so the state was the removed definition's alone.
        let (o, uploaded) = (fx.p("notes"), fx.p("notes/{id}:v"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.deploy_verb(&uploaded, "alice");
        let shared = format!("@shared/{o}/{{id}}");
        b.store.put_attrs(&shared, &row).expect("seed the shared state");
        assert_eq!(fx.delete(&fx.alice, &o).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert!(!fx.deployed(&uploaded), "[{n}] control: the cascade removed the uploaded definition");
        assert!(b.store.get_attrs(&shared).expect("read").is_empty(), "[{n}] the removed definition's state goes");
        // A delete that refuses to cascade clears what an earlier definition left at the path, as a plain one does.
        let o = fx.p("left");
        fx.seed(&o, json!({"a":"1"})).await;
        b.store.put_attrs(&format!("@shared/{o}"), &row).expect("seed the shared state");
        let at = format!("{o}?_cascade=refuse");
        assert_eq!(fx.delete(&fx.alice, &at).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert!(b.store.get_attrs(&format!("@shared/{o}")).expect("read").is_empty(), "[{n}] the leftover goes");
    }
}

/// A shared write after the frame's own delete commits with it, at a route whose definition object is the deleted one.
async fn od_shared_write_after_a_delete_in_one_frame_is_kept() {
    for b in backends() {
        for (level, cfg) in [("conditional", Cfg::implicit()), ("atomic", Cfg::implicit().atomic())] {
            for (binding, cfg) in [("implicit", cfg), ("strict", cfg.strict())] {
                let n = format!("{} {level} {binding}", b.name);
                let fx = Fx::new(b.store.clone(), cfg).await;
                let o = fx.p("lib/x");
                fx.seed(&o, json!({"a":"1"})).await;
                assert_eq!(fx.run("alice", "run", &o, "set cnt 1\ndel\nset cnt 3"), ["ok", "ok", "ok"], "[{n}]");
                assert!(!fx.exists(&o), "[{n}] the object is gone");
                let shared = b.store.get_attrs(&format!("@shared/{o}")).expect("read the shared state");
                assert_eq!(shared.get("cnt"), Some(&json!("3")), "[{n}] the write is kept: {shared:?}");
            }
        }
    }
}

/// The definition goes while the frame runs: its shared write has none left, so the call is refused whole.
async fn od_shared_write_after_a_delete_is_refused_without_its_definition() {
    for b in backends() {
        for (level, cfg) in [("conditional", Cfg::implicit()), ("atomic", Cfg::implicit().atomic())] {
            let n = format!("{} {level}", b.name);
            let fx = Fx::new(b.store.clone(), cfg.strict()).await;
            let o = fx.p("lib/x");
            fx.seed(&o, json!({"a":"1"})).await;
            let ops = format!("del\nset cnt 3\n{}", fx.gate_line());
            let out = fx
                .held("alice", &o, &ops, || async {
                    assert!(fx.exec.registry().remove_native(&o, "run"), "[{n}] control: the native was there");
                })
                .await;
            assert!(matches!(out, Err(InvokeError::Busy { retry_after_secs: 1, .. })), "[{n}] {out:?}");
            assert!(fx.exists(&o), "[{n}] the delete is not made either");
            let shared = b.store.get_attrs(&format!("@shared/{o}")).expect("read the shared state");
            assert!(shared.is_empty(), "[{n}] nothing is stored: {shared:?}");
        }
    }
}

/// A verb that returns the refusal as its own error keeps the code (the host minted it in the tree, so it is
/// attested).
async fn od_verb_propagated_object_binding_keeps_code() {
    let fx = Fx::new(Arc::new(crate::store::MemStore::new()), Cfg::implicit().strict()).await;
    let o = fx.p("pb");
    fx.seed(&o, json!({"a":"1"})).await;
    fx.deploy_verb(&format!("{o}:v"), "alice");
    let err =
        fx.try_run("alice", "run", &fx.home(), &format!("propdelat {o}")).expect_err("the verb ends with the refusal");
    let (status, retry, restact_code, detail) = answer(&fx.home(), err).await;
    assert_eq!((status, restact_code.as_str()), (409, "object-binding"), "{detail}");
    assert_eq!(retry, None, "not retryable");
    assert!(fx.exists(&o), "nothing removed");
}

/// A verb that raises the code with nothing minted gets invalid-input (ADR-0147): the host's refusal is not
/// forgeable.
async fn od_forged_object_binding_is_invalid_input() {
    let fx = Fx::new(Arc::new(crate::store::MemStore::new()), Cfg::implicit().strict()).await;
    let err = fx
        .try_run("alice", "run", &fx.home(), "raise object-binding pretend a verb is bound")
        .expect_err("the verb ends with the forged code");
    let (status, _, restact_code, detail) = answer(&fx.home(), err).await;
    assert_eq!((status, restact_code.as_str()), (422, "invalid-input"), "{detail}");
    assert!(detail.contains("object-binding"), "the refusal names the code it refused: {detail}");
}

/// A verb deployed at the object between the del and the commit refuses the
/// commit, so the invocation fails and none of its writes (nor the delete) is applied.
async fn od_conditional_commit_time_refusal_fails_the_invocation() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        let o = fx.p("cr");
        fx.seed(&o, json!({"a":"1"})).await;
        let route = format!("{o}:late");
        let ops = format!("set x 1\ndel\n{}", fx.gate_line());
        let res = fx
            .held("alice", &o, &ops, || async {
                fx.deploy_verb(&route, "alice");
            })
            .await;
        assert!(fx.deployed(&route), "[{n}] the intercept fired: the verb was deployed during the hold");
        let err = res.expect_err("the commit refuses");
        let (status, _, restact_code, _) = answer(&o, err).await;
        assert_eq!((status, restact_code.as_str()), (409, "object-binding"), "[{n}]");
        assert!(fx.exists(&o), "[{n}] the delete was not applied");
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}] and the buffered write was dropped");
        assert_eq!(fx.count(&o, "onDelete"), 0, "[{n}] no onDelete");
    }
}

/// A path inside an ADR-0087 secrets mount is refused from its shape alone, so an existing mount path and a
/// free one answer alike and no backend value is purged.
async fn od_secrets_mount_path_is_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().mount()).await;
        let (held, free) = ("ws/w1/secrets/held", "ws/w1/secrets/free");
        fx.seed_raw(held, "alice", json!({"k":"v"}), OPEN);
        let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
        spec.granted_data = true;
        fx.exec.register_native_verb("ws/{ws}/secrets/{name}:run", spec, interpreter());
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {held}\ndelat {free}"));
        for line in &out {
            assert_eq!(code(line), "forbidden", "[{n}] delat: {out:?}");
        }
        assert_eq!(
            norm(&out[0], held),
            norm(&out[1], free),
            "[{n}] existing and free mount paths answer alike: {out:?}"
        );
        let (bound_held, bound_free) = (fx.run("alice", "run", held, "del"), fx.run("alice", "run", free, "del"));
        assert_eq!(code(&bound_held[0]), "forbidden", "[{n}] bound del: {bound_held:?}");
        assert_eq!(
            norm(&bound_held[0], held),
            norm(&bound_free[0], free),
            "[{n}] bound del answers alike: {bound_free:?}"
        );
        assert!(fx.exists(held), "[{n}] the mount object stands");
        assert_eq!(fx.purges.load(std::sync::atomic::Ordering::SeqCst), 0, "[{n}] no backend value was purged");
        assert_eq!(fx.count(held, "onDelete"), 0, "[{n}] nothing published");
    }
}

/// A path outside Restact-Write-Scope, a scope of none and an over-long path are refused, and publish nothing.
async fn od_refused_scope_and_cap_publish_nothing() {
    use crate::write_scope::{with_invoke_write_scope, WriteScope};
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (scoped, bound) = (fx.p("rs-scoped"), fx.p("rs-bound"));
        fx.seed(&scoped, json!({"a":"1"})).await;
        fx.seed(&bound, json!({"a":"1"})).await;
        let scope = |t: &str| Some(Arc::new(WriteScope::parse_value(t).expect("a valid scope")));
        let inside = format!("\"{}\"", fx.home());
        let out =
            with_invoke_write_scope(scope(&inside), || fx.run("alice", "run", &fx.home(), &format!("delat {scoped}")));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] a path outside the scope: {out:?}");
        let out = with_invoke_write_scope(scope("none"), || fx.run("alice", "run", &bound, "del"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] a scope of none refuses the bound del: {out:?}");
        let long = format!("{}/{}", fx.root, "a".repeat(1100));
        let out = fx.run("alice", "run", &fx.home(), &format!("setat {long} a v\ndelat {long}"));
        assert_eq!(code(&out[1]), code(&out[0]), "[{n}] the over-cap path is refused as set-at refuses it: {out:?}");
        assert!(fx.exists(&scoped) && fx.exists(&bound), "[{n}] nothing was removed");
        for p in [&scoped, &bound, &long] {
            assert_eq!(fx.count(p, "onDelete"), 0, "[{n}] a refused delete published an onDelete at {p}");
        }
    }
}

/// An ordered query reads committed state: a row deleted in this invocation is still listed in it.
async fn od_query_reads_committed_state_after_delete() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("qd");
        fx.seed(&o, json!({"a":"1"})).await;
        let prefix = format!("{}/", fx.root);
        let out = fx.run("alice", "run", &o, &format!("q {prefix}\ndel\nget a\nq {prefix}"));
        assert!(out[0].contains(&o), "[{n}] control: the query lists the object: {out:?}");
        assert_eq!(out[2], "<none>", "[{n}] the read after del sees it absent: {out:?}");
        assert!(out[3].contains(&o), "[{n}] the query still lists the committed row: {out:?}");
    }
}

/// set-subject and set-subject-at after a delete in the frame are conflicts, like every other write.
async fn od_set_subject_after_delete_conflict() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (o, other, live) = (fx.p("ss"), fx.p("ss-other"), fx.p("ss-live"));
        for p in [&o, &other, &live] {
            fx.seed(p, json!({"a":"1"})).await;
        }
        let mut pr = principal("alice");
        pr.scopes = vec!["identity:disclose".to_string()];
        let out = fx.try_run_as(&pr, "run", &live, "setsub bob").expect("invoke");
        assert_eq!(out, ["ok"], "[{n}] control: the consenting caller may set a subject: {out:?}");
        let out = fx.try_run_as(&pr, "run", &o, "del\nsetsub bob").expect("invoke");
        assert_eq!((out[0].as_str(), code(&out[1])), ("ok", "conflict"), "[{n}] {out:?}");
        let out =
            fx.try_run_as(&pr, "run", &fx.home(), &format!("delat {other}\nsetsubat {other} bob")).expect("invoke");
        assert_eq!((out[0].as_str(), code(&out[1])), ("ok", "conflict"), "[{n}] {out:?}");
        assert!(!fx.exists(&other), "[{n}] the refused write recreated nothing");
    }
}

#[test]
fn od_strict_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        od_strict_exact_verb_refuses_object_binding,
        od_strict_pattern_anchor_refuses,
        od_strict_record_under_pattern_deletes,
        od_strict_bound_delete_by_own_exact_verb_refused,
        od_conditional_commit_time_refusal_fails_the_invocation,
        od_secrets_mount_path_is_forbidden,
        od_refused_scope_and_cap_publish_nothing,
        od_query_reads_committed_state_after_delete,
        od_set_subject_after_delete_conflict,
        od_strict_refusal_after_authority,
        od_strict_refusal_before_governing_anchor,
        od_strict_detail_names_no_verb,
        od_implicit_delete_leaves_verbs,
        od_shared_state_follows_the_binding_mode,
        od_delete_keeps_the_shared_state_of_definitions_it_leaves,
        od_shared_write_after_a_delete_in_one_frame_is_kept,
        od_shared_write_after_a_delete_is_refused_without_its_definition,
        od_verb_propagated_object_binding_keeps_code,
        od_forged_object_binding_is_invalid_input,
    );
}

// ---------------------------------------------------------------------------------------------
// Governing anchor (ADR-0199)
// ---------------------------------------------------------------------------------------------

async fn od_governing_anchor_refused() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().inherit()).await;
        let (a, twin) = (fx.p("ga"), fx.p("ga-twin"));
        for p in [&a, &twin] {
            fx.seed_with_policy(p, json!({"k":"v"}), ANCHOR).await;
            fx.must_put(&fx.alice, &format!("{p}/kid"), r#"{"k":"v"}"#).await;
        }
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {a}"));
        assert_eq!(code(&out[0]), "governing-anchor", "[{n}] {out:?}");
        assert!(!msg(&out[0]).contains("kid"), "[{n}] the refusal names no descendant: {out:?}");
        assert!(fx.exists(&a) && fx.exists(&format!("{a}/kid")), "[{n}] nothing removed");
        assert_eq!(
            fx.delete(&fx.alice, &twin).await.status,
            StatusCode::CONFLICT,
            "[{n}] the data plane refuses alike"
        );
        assert_eq!(fx.count(&a, "onDelete"), 0, "[{n}] a refused delete publishes nothing");
    }
}

/// ADR-0199 D1 through delat: a non-owner on the delete list may not delete an anchor, with or without a
/// descendant, and the answers are the same.
async fn od_anchor_authority_non_owner_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().inherit()).await;
        let (full, bare) = (fx.p("aa-full"), fx.p("aa-bare"));
        fx.seed_with_policy(&full, json!({"k":"v"}), ANCHOR_BOB_DELETES).await;
        fx.must_put(&fx.alice, &format!("{full}/kid"), r#"{"k":"v"}"#).await;
        fx.seed_with_policy(&bare, json!({"k":"v"}), ANCHOR_BOB_DELETES).await;
        let out = fx.run("bob", "run", &fx.home(), &format!("delat {full}\ndelat {bare}"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] {out:?}");
        assert_eq!(norm(&out[0], &full), norm(&out[1], &bare), "[{n}] the answer says nothing about what lies below");
        assert!(fx.exists(&full) && fx.exists(&bare), "[{n}] both stand");
        // Control: the same list on an unmarked object admits bob.
        let plain = fx.p("aa-plain");
        fx.seed_with_policy(&plain, json!({"k":"v"}), BOB_DELETES).await;
        assert_eq!(fx.run("bob", "run", &fx.home(), &format!("delat {plain}")), ["ok"], "[{n}] control");
    }
}

/// Deleting a marked anchor leaves the ADR-0158 tombstone, as the data plane does; an unmarked object leaves at most
/// the mark it had.
async fn od_marked_anchor_delete_writes_tombstone() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().inherit()).await;
        let (a, plain) = (fx.p("mt-anchor"), fx.p("mt-plain"));
        fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
        fx.seed_with_policy(&plain, json!({"k":"v"}), PUBLIC_READ).await;
        let mark = |key: &str| fx.st.store.get_attrs(key).expect("read").get(crate::replay_floor::ATTR).cloned();
        let tomb = |p: &str| mark(&crate::replay_floor::tombstone_key(p));
        let own = mark(&plain);
        assert_eq!(fx.run("alice", "run", &fx.home(), &format!("delat {a}\ndelat {plain}")), ["ok", "ok"], "[{n}]");
        assert!(!fx.exists(&a), "[{n}] deleted");
        assert!(tomb(&a).is_some(), "[{n}] ADR-0158 D4: deleting a marked anchor stores @replay-floor/<path>");
        assert_eq!(tomb(&plain), own, "[{n}] control: an unmarked object leaves only its own mark");
    }
}

#[test]
fn od_governing_anchor_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        od_governing_anchor_refused,
        od_anchor_authority_non_owner_forbidden,
        od_marked_anchor_delete_writes_tombstone,
    );
}

// ---------------------------------------------------------------------------------------------
// Hooks and events
// ---------------------------------------------------------------------------------------------

/// One onDelete hook run per delete, for the bound del and for delat.
async fn od_delete_fires_ondelete_hook_once() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::with_runner(b.store.clone(), Cfg::implicit(), &runner).await;
        fx.hooks().await;
        let (o1, o2) = (fx.p("hk1"), fx.p("hk2"));
        fx.seed(&o1, json!({"a":"1"})).await;
        fx.seed(&o2, json!({"a":"1"})).await;
        assert_eq!(fx.run("alice", "run", &o1, "del"), ["ok"], "[{n}]");
        assert_eq!(fx.run("alice", "run", &fx.home(), &format!("delat {o2}")), ["ok"], "[{n}]");
        assert_eq!(fx.hook_runs("d_", &o1).await, 1, "[{n}] the bound del fired the hook once");
        assert_eq!(fx.hook_runs("d_", &o2).await, 1, "[{n}] delat fired the hook once");
        // A refused or discarded delete fires none.
        let o3 = fx.p("hk3");
        fx.seed(&o3, json!({"a":"1"})).await;
        assert!(fx.try_run("alice", "run", &o3, "del\nfail").is_err(), "[{n}]");
        assert_eq!(fx.hook_runs("d_", &o3).await, 0, "[{n}] a discarded delete fires no hook");
    }
}

/// Exactly one onDelete reaches a subscriber, and it carries the pre-delete read set: a reader of the object
/// receives it, a non-reader does not.
async fn od_delete_publishes_one_ondelete_event() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (bound, foreign) = (fx.p("ev-bound"), fx.p("ev-foreign"));
        for p in [&bound, &foreign] {
            fx.seed_with_policy(p, json!({"a":"1"}), OWNER_ONLY).await;
        }
        let (_r1, mut rx1) = fx.exec.event_bus().subscribe(&bound, 0);
        let (_r2, mut rx2) = fx.exec.event_bus().subscribe(&foreign, 0);
        assert_eq!(fx.run("alice", "run", &bound, "del"), ["ok"], "[{n}]");
        assert_eq!(fx.run("alice", "run", &fx.home(), &format!("delat {foreign}")), ["ok"], "[{n}]");
        for (label, rx) in [("bound", &mut rx1), ("foreign", &mut rx2)] {
            let mut seen = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                seen.push(ev);
            }
            let deletes: Vec<_> = seen.iter().filter(|e| e.name == "onDelete").collect();
            assert_eq!(
                deletes.len(),
                1,
                "[{n}/{label}] exactly one onDelete: {:?}",
                seen.iter().map(|e| &e.name).collect::<Vec<_>>()
            );
            let ev = deletes[0];
            assert!(
                crate::registrations::event_read_gate(&*fx.exec, ev, &principal("alice")).is_ok(),
                "[{n}/{label}] a reader of the object receives the event"
            );
            assert!(
                crate::registrations::event_read_gate(&*fx.exec, ev, &principal("bob")).is_err(),
                "[{n}/{label}] a non-reader does not"
            );
        }
    }
}

/// Every refusal row of the error table publishes nothing.
async fn od_refused_delete_publishes_nothing() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict().inherit()).await;
        let (readable, hidden, free) = (fx.p("rp-read"), fx.p("rp-hidden"), fx.p("rp-free"));
        let (anchor, bound, fnobj) = (fx.p("rp-anchor"), fx.p("rp-bound"), fx.p("rp-fn"));
        fx.seed_with_policy(&readable, json!({"a":"1"}), PUBLIC_READ).await;
        fx.seed_with_policy(&hidden, json!({"a":"1"}), OWNER_ONLY).await;
        fx.seed_with_policy(&anchor, json!({"k":"v"}), ANCHOR).await;
        fx.must_put(&fx.alice, &format!("{anchor}/kid"), r#"{"k":"v"}"#).await;
        fx.seed(&bound, json!({"a":"1"})).await;
        fx.seed(&fnobj, json!({"a":"1"})).await;
        fx.deploy_verb(&format!("{bound}:v"), "alice");
        let out = fx.run(
            "bob",
            "run",
            &fx.home(),
            &format!("delat {readable}\ndelat {hidden}\ndelat {free}\ndelat @shared/x"),
        );
        assert!(out.iter().all(|l| l.starts_with("ERR:")), "[{n}] control: all four are refused: {out:?}");
        let out = fx.run("alice", "run", &fx.home(), &format!("delat {anchor}\ndelat {bound}"));
        assert_eq!(code(&out[0]), "governing-anchor", "[{n}] {out:?}");
        assert_eq!(code(&out[1]), "object-binding", "[{n}] {out:?}");
        let out = fx.run("alice", "frun", &fnobj, "del");
        assert_eq!(code(&out[0]), "forbidden-side-effect", "[{n}] {out:?}");
        let out = fx.run("alice", "nogrant", &fnobj, "del");
        assert_eq!(code(&out[0]), "forbidden", "[{n}] {out:?}");
        for p in [&readable, &hidden, &free, &anchor, &bound, &fnobj] {
            assert_eq!(fx.count(p, "onDelete"), 0, "[{n}] a refused delete published an onDelete at {p}");
        }
    }
}

/// RESTACT_LIFECYCLE_HOOKS=off stops the hook, not the event.
async fn od_hooks_off_still_publishes() {
    for b in backends() {
        let n = b.name;
        let runner = have_runner();
        let fx = match &runner {
            Some(r) => Fx::with_runner(b.store.clone(), Cfg::implicit().hooks_off(), r).await,
            None => Fx::new(b.store.clone(), Cfg::implicit().hooks_off()).await,
        };
        if runner.is_some() {
            fx.hooks().await;
        }
        let o = fx.p("hoff");
        fx.seed(&o, json!({"a":"1"})).await;
        assert_eq!(fx.run("alice", "run", &o, "del"), ["ok"], "[{n}]");
        assert_eq!(fx.count(&o, "onDelete"), 1, "[{n}] the event is published with hooks off");
        if runner.is_some() {
            assert_eq!(fx.hook_runs("d_", &o).await, 0, "[{n}] and no hook ran");
        }
    }
}

/// Eventing on without targeted-invalidation advertised (the isolation posture) still publishes onDelete.
async fn od_events_without_targeted_invalidation() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().no_targeted()).await;
        crate::discovery::refresh_advertised_features(&fx.st);
        let features = fx.features().await;
        assert!(!features.iter().any(|f| f == "targeted-invalidation"), "[{n}] control: not advertised: {features:?}");
        let o = fx.p("nt");
        fx.seed(&o, json!({"a":"1"})).await;
        assert_eq!(fx.run("alice", "run", &o, "del"), ["ok"], "[{n}]");
        assert_eq!(fx.count(&o, "onDelete"), 1, "[{n}] the onDelete is published");
    }
}

#[test]
fn od_hooks_and_events_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        od_delete_fires_ondelete_hook_once,
        od_delete_publishes_one_ondelete_event,
        od_refused_delete_publishes_nothing,
        od_hooks_off_still_publishes,
        od_events_without_targeted_invalidation,
    );
}

// ---------------------------------------------------------------------------------------------
// remove-bytes and remove-bytes-at (orb_)
// ---------------------------------------------------------------------------------------------

impl Fx {
    /// Replace the stored policy of path, keeping everything else.
    fn repolicy(&self, path: &str, policy: &str) {
        let mut a = self.st.store.get_attrs(path).expect("read");
        a.insert("$policy".into(), policy.into());
        self.st.store.put_attrs(path, &a).expect("policy");
    }
    fn blob_sha(&self, path: &str) -> Option<String> {
        self.stored(path)?.get("$blob")?.as_str().map(String::from)
    }
    fn blob_present(&self, sha: &str) -> bool {
        self.st.store.blob_unbounded(sha).expect("get_blob").is_some()
    }
    fn held_bytes(&self, who: &str) -> u64 {
        self.st.store.owner_stored_bytes(who).expect("owner_stored_bytes")
    }
    fn has_blob_keys(&self, path: &str) -> bool {
        self.stored(path).is_some_and(|a| a.keys().any(|k| k.starts_with("$blob")))
    }
}

/// The blob goes; the JSON properties and the owner stay, and the object is served as JSON again.
async fn orb_remove_bytes_clears_blob_keeps_props_and_owner() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("rb1");
        fx.seed_blob(&o, "png-bytes").await;
        assert_eq!(fx.run("alice", "run", &o, "set keep 1"), ["ok"], "[{n}] setup: a property beside the bytes");
        assert!(fx.has_blob_keys(&o), "[{n}] control: the object holds a blob");
        assert_eq!(fx.run("alice", "run", &o, "rmb\ngetb"), ["ok", "<none>"], "[{n}]");
        let r = fx.get(Some(&fx.alice), &o).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.body);
        let ct = r.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        assert!(ct.starts_with("application/json"), "[{n}] served as JSON again: {ct}");
        assert_eq!(fx.members(&o).await, json!({"keep":"1"}), "[{n}] the property stays");
        assert!(!fx.has_blob_keys(&o), "[{n}] no blob reference remains");
        assert_eq!(fx.stored(&o).expect("stored")["$owner"], "alice", "[{n}] the owner stays");
        assert_eq!(fx.run("alice", "run", &o, "getb"), ["<none>"], "[{n}] a later invocation reads no bytes");
    }
}

/// An object with no blob is a no-op: no new ETag and no onChange.
async fn orb_remove_bytes_without_blob_is_noop() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (o, other) = (fx.p("rb2"), fx.p("rb2-other"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let (etag, etag_other) = (fx.etag(&o).await, fx.etag(&other).await);
        let changes = (fx.count(&o, "onChange"), fx.count(&other, "onChange"));
        assert_eq!(fx.run("alice", "run", &o, &format!("rmb\nrmbat {other}")), ["ok", "ok"], "[{n}]");
        assert_eq!((fx.etag(&o).await, fx.etag(&other).await), (etag, etag_other), "[{n}] the ETags did not move");
        assert_eq!((fx.count(&o, "onChange"), fx.count(&other, "onChange")), changes, "[{n}] no onChange");
    }
}

/// An absent object and an object the caller may not read answer alike, and the bytes stay.
async fn orb_remove_bytes_absent_and_non_reader_not_found() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (hidden, free) = (fx.p("rb3-hidden"), fx.p("rb3-free"));
        fx.seed_blob(&hidden, "png-bytes").await;
        fx.repolicy(&hidden, OWNER_ONLY);
        let out = fx.run("bob", "run", &fx.home(), &format!("rmbat {hidden}\nrmbat {free}"));
        assert_eq!(code(&out[0]), "not-found", "[{n}] {out:?}");
        assert_eq!(norm(&out[0], &hidden), norm(&out[1], &free), "[{n}] same code and message: {out:?}");
        assert!(fx.has_blob_keys(&hidden), "[{n}] the bytes stay");
    }
}

/// A reader without write authority is refused as a write is.
async fn orb_remove_bytes_reader_without_write_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("rb4");
        fx.seed_blob(&o, "png-bytes").await;
        fx.repolicy(&o, PUBLIC_READ);
        let out = fx.run("bob", "run", &fx.home(), &format!("setat {o} a 1\nrmbat {o}"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] control: a write by bob is refused: {out:?}");
        assert_eq!(code(&out[1]), code(&out[0]), "[{n}] the write refusal's code: {out:?}");
        assert!(!msg(&out[1]).is_empty(), "[{n}] a refusal carries a detail: {out:?}");
        assert!(fx.has_blob_keys(&o), "[{n}] the bytes stay");
    }
}

/// The reference is released: the owner's stored-bytes charge returns to its baseline, and the blob is reclaimed
/// unless another object still holds it.
async fn orb_remove_bytes_releases_blob() {
    for b in backends() {
        let n = b.name;
        let mut fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        // The charge counts what an owner holds in the whole store, so another test's "alice" would move it.
        let who = unique_owner("rb5o");
        fx.alice = token(&who);
        let (a, twin) = (fx.p("rb5-a"), fx.p("rb5-twin"));
        let bytes = format!("unique-{}", uniq("rb5"));
        let baseline = fx.held_bytes(&who);
        fx.seed_blob(&a, &bytes).await;
        let sha = fx.blob_sha(&a).expect("a blob");
        let one = fx.held_bytes(&who);
        assert!(one > baseline && fx.blob_present(&sha), "[{n}] control: the PUT charged and stored the bytes");
        fx.seed_blob(&twin, &bytes).await;
        assert_eq!(fx.run(&who, "run", &a, "rmb"), ["ok"], "[{n}]");
        let _ = fx.st.store.reclaim_unreferenced_blobs();
        assert!(fx.blob_present(&sha), "[{n}] another object still holds the blob: it must not be reclaimed");
        assert_eq!(fx.run(&who, "run", &twin, "rmb"), ["ok"], "[{n}]");
        let _ = fx.st.store.reclaim_unreferenced_blobs();
        assert!(!fx.blob_present(&sha), "[{n}] the last reference is gone: the blob is reclaimed");
        assert_eq!(fx.held_bytes(&who), baseline, "[{n}] the storage charge is back to its baseline");
    }
}

/// rmbat of the bound path is rmb, buffered with the frame.
async fn orb_rmbat_bound_equals_rmb() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (o1, o2, o3) = (fx.p("rb6-a"), fx.p("rb6-b"), fx.p("rb6-c"));
        for p in [&o1, &o2, &o3] {
            fx.seed_blob(p, "png-bytes").await;
            assert_eq!(fx.run("alice", "run", p, "set keep 1"), ["ok"], "[{n}] setup");
        }
        assert_eq!(fx.run("alice", "run", &o1, "rmb"), ["ok"], "[{n}]");
        assert_eq!(fx.run("alice", "run", &o2, &format!("rmbat {o2}")), ["ok"], "[{n}]");
        assert_eq!(fx.members(&o1).await, fx.members(&o2).await, "[{n}] the same JSON result");
        assert_eq!((fx.has_blob_keys(&o1), fx.has_blob_keys(&o2)), (false, false), "[{n}]");
        assert!(fx.try_run("alice", "run", &o3, &format!("rmbat {o3}\nfail")).is_err(), "[{n}]");
        assert!(fx.has_blob_keys(&o3), "[{n}] a buffered removal of the bound path is discarded by the failure");
    }
}

/// The blob key properties stay unwritable and unremovable one by one; only the whole-value call removes them.
async fn orb_partial_blob_key_tombstone_still_refused() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("rb7");
        fx.seed_blob(&o, "png-bytes").await;
        let out = fx.run("alice", "run", &o, &format!("rm $blob\nrm $blob-type\nrmat {o} $blob-size"));
        for line in &out {
            assert_eq!(code(line), "forbidden", "[{n}] {out:?}");
        }
        assert!(fx.has_blob_keys(&o), "[{n}] the reference is intact");
    }
}

/// An effective removal publishes one onChange (and fires the hook once, with the JS runner); a no-op does neither.
async fn orb_remove_bytes_fires_onchange_when_effective() {
    let runner = have_runner();
    for b in backends() {
        let n = b.name;
        let fx = match &runner {
            Some(r) => Fx::with_runner(b.store.clone(), Cfg::implicit(), r).await,
            None => Fx::new(b.store.clone(), Cfg::implicit()).await,
        };
        if runner.is_some() {
            fx.hooks().await;
        }
        let o = fx.p("rb8");
        fx.seed_blob(&o, "png-bytes").await;
        let (events, hooks) = (fx.count(&o, "onChange"), fx.hook_runs("h_", &o).await);
        assert_eq!(fx.run("alice", "run", &o, "rmb"), ["ok"], "[{n}]");
        assert_eq!(fx.count(&o, "onChange"), events + 1, "[{n}] one onChange");
        assert_eq!(fx.run("alice", "run", &o, "rmb"), ["ok"], "[{n}] the second removal is a no-op");
        assert_eq!(fx.count(&o, "onChange"), events + 1, "[{n}] no further onChange");
        if runner.is_some() {
            assert_eq!(fx.hook_runs("h_", &o).await, hooks + 1, "[{n}] one hook run, and none for the no-op");
        }
    }
}

/// At the default level a foreign removal commits at the call; a later failure does not restore the blob.
async fn orb_rmbat_conditional_commits_at_call() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let o = fx.p("rb9");
        fx.seed_blob(&o, "png-bytes").await;
        assert!(fx.try_run("alice", "run", &fx.home(), &format!("rmbat {o}\nfail")).is_err(), "[{n}]");
        assert!(!fx.has_blob_keys(&o), "[{n}] the removal stays committed");
    }
}

/// At atomic-invocation the removal joins the write set: a failure restores the blob, a success commits it.
async fn orb_rmbat_atomic_joins_write_set() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic()).await;
        let o = fx.p("rb10");
        fx.seed_blob(&o, "png-bytes").await;
        assert!(fx.try_run("alice", "run", &fx.home(), &format!("rmbat {o}\nfail")).is_err(), "[{n}]");
        assert!(fx.has_blob_keys(&o), "[{n}] the failure restored the blob");
        assert_eq!(fx.run("alice", "run", &fx.home(), &format!("rmbat {o}\ngetbat {o}")), ["ok", "<none>"], "[{n}]");
        assert!(!fx.has_blob_keys(&o), "[{n}] a success commits the removal");
    }
}

#[test]
fn orb_remove_bytes_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        orb_remove_bytes_clears_blob_keeps_props_and_owner,
        orb_remove_bytes_without_blob_is_noop,
        orb_remove_bytes_absent_and_non_reader_not_found,
        orb_remove_bytes_reader_without_write_forbidden,
        orb_remove_bytes_releases_blob,
        orb_rmbat_bound_equals_rmb,
        orb_partial_blob_key_tombstone_still_refused,
        orb_remove_bytes_fires_onchange_when_effective,
        orb_rmbat_conditional_commits_at_call,
        orb_rmbat_atomic_joins_write_set,
    );
}

// ---------------------------------------------------------------------------------------------
// The WIT surface: the probe component imports delete, delete-at, remove-bytes and remove-bytes-at (odw_)
// ---------------------------------------------------------------------------------------------

impl Fx {
    /// Deploy the probe as the action {root}/{id}:wrun, through the executor (the management gate is not under
    /// test here), granted the object capability and running as its caller.
    fn deploy_probe(&self, wasm: &[u8]) {
        self.deploy_probe_at(&format!("{}/{{id}}:wrun", self.root), wasm);
    }
    fn deploy_probe_at(&self, route: &str, wasm: &[u8]) {
        let mut o = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, true, true);
        // No case tests the wall, and the default 2 s has run out in a full run on PostgreSQL.
        o.limits.wall_clock_ms = 30_000;
        o.policy = crate::policy::Policy::default_for("alice");
        o.deployed_by = Some("alice".to_string());
        self.exec
            .deploy(route, wasm, o)
            .unwrap_or_else(|e| panic!("the probe imports the new object functions: the host must link it: {e:?}"));
    }
}

/// The wasm surface answers what the native surface answers, line for line.
async fn odw_probe_links_and_answers_match_native() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().strict()).await;
        fx.deploy_probe(&wasm);
        let (readable, hidden, free, bound) = (fx.p("w1-read"), fx.p("w1-hidden"), fx.p("w1-free"), fx.p("w1-bound"));
        fx.seed_with_policy(&readable, json!({"a":"1"}), PUBLIC_READ).await;
        fx.seed_blob(&hidden, "png-bytes").await;
        fx.repolicy(&hidden, OWNER_ONLY);
        fx.seed(&bound, json!({"a":"1"})).await;
        fx.deploy_verb(&format!("{bound}:v"), "alice");
        let as_bob =
            format!("delat {readable}\ndelat {hidden}\ndelat {free}\nrmbat {hidden}\nrmbat {free}\nrmbat {readable}");
        let as_alice = format!("delat {bound}\ndel");
        for (who, ops, on) in [("bob", as_bob, fx.home()), ("alice", as_alice, bound.clone())] {
            let native = fx.run(who, "run", &on, &ops);
            let wasm_out = fx.run(who, "wrun", &on, &ops);
            assert_eq!(wasm_out, native, "[{n}/{who}] the wasm surface answers as the native one does");
            assert!(native.iter().all(|l| l.starts_with("ERR:") || l == "ok"), "[{n}/{who}] {native:?}");
        }
        let out = fx.run("bob", "wrun", &fx.home(), &format!("delat {readable}\ndelat {free}"));
        assert_eq!((code(&out[0]), code(&out[1])), ("forbidden", "not-found"), "[{n}] {out:?}");
        let out = fx.run("alice", "wrun", &bound, &format!("delat {bound}"));
        assert_eq!(code(&out[0]), "object-binding", "[{n}] {out:?}");
        assert!(fx.exists(&bound) && fx.deployed(&format!("{bound}:v")), "[{n}] the object and the verb remain");
    }
}

/// A frame that deleted a path sees it absent and refuses every write to it with conflict, whichever call writes.
async fn odw_writes_and_reads_after_delete() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        fx.deploy_probe(&wasm);
        let (o, other) = (fx.p("w2"), fx.p("w2-other"));
        fx.seed(&o, json!({"a":"1","b":"2"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let out = fx.run("alice", "wrun", &o, "del\ngetb\nshape\nset x 1\nsetb text/plain hi");
        assert_eq!(&out[..2], ["ok", "<none>"], "[{n}] {out:?}");
        assert!(
            out[2].starts_with("props=[") && out[2].contains('a') && out[2].contains('b'),
            "[{n}] shape reads committed state: {out:?}"
        );
        assert_eq!(code(&out[3]), "conflict", "[{n}] {out:?}");
        assert_eq!(code(&out[4]), "conflict", "[{n}] {out:?}");
        let out = fx.run(
            "alice",
            "wrun",
            &fx.home(),
            &format!("delat {other}\nsetat {other} a 2\nsetbat {other} text/plain hi\nsetatif {other} a 3 -"),
        );
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        for line in &out[1..] {
            assert_eq!(code(line), "conflict", "[{n}] {out:?}");
        }
        assert!(!fx.exists(&other), "[{n}] the refused writes recreated nothing");
    }
}

/// set-bytes then remove-bytes in one frame commits no blob and leaves the owner's charge as it was.
async fn orb_setb_then_rmb_same_frame() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let cfg = if atomic { Cfg::implicit().atomic() } else { Cfg::implicit() };
            let mut fx = Fx::new(b.store.clone(), cfg).await;
            // The charge counts what an owner holds in the whole store, so another test's "alice" would move it.
            let who = unique_owner("rb11o");
            fx.alice = token(&who);
            fx.deploy_probe(&wasm);
            let o = fx.p("rb11");
            fx.seed(&o, json!({"a":"1"})).await;
            let text = format!("same-frame-{}", uniq("rb11"));
            let baseline = fx.held_bytes(&who);
            let out = fx.run(&who, "wrun", &o, &format!("setb text/plain {text}\nrmb\ngetb"));
            assert_eq!(out, ["ok", "ok", "<none>"], "[{n}] {out:?}");
            assert!(!fx.has_blob_keys(&o), "[{n}] no blob reference committed");
            assert!(!fx.blob_present(&crate::store::sha256_hex(text.as_bytes())), "[{n}] and no blob stored");
            assert_eq!(fx.held_bytes(&who), baseline, "[{n}] the charge is as it was");
        }
    }
}

/// remove-bytes does not free the bytes a frame staged: they stay in the tree's through until it ends (ADR-0152
/// D3), so against a 100-byte cap a second 70-byte write after the removal is refused.
async fn orb_rmb_keeps_staged_bytes_pinned_until_the_tree_ends() {
    let Some(wasm) = have_probe() else { return };
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        fx.deploy_probe(&wasm);
        let o = fx.p("rb12");
        let owner = unique_owner("rb12");
        fx.seed_raw(&o, &owner, json!({"a":"1"}), OPEN);
        let (first, second) = (blob70('a'), blob70('b'));
        let out = fx.run(&owner, "wrun", &o, &format!("setb text/plain {first}\nrmb\nsetb text/plain {second}"));
        assert_eq!((out[0].as_str(), out[1].as_str()), ("ok", "ok"), "[{n}] {out:?}");
        assert_eq!(code(&out[2]), "quota", "[{n}] the removed bytes stay pinned: 70 + 70 > 100: {out:?}");
        assert!(!fx.blob_present(&crate::store::sha256_hex(second.as_bytes())), "[{n}] the second blob never landed");
    }
}

/// A fresh owner name: the per-owner stored-byte tally is shared across tests on PostgreSQL.
fn unique_owner(tag: &str) -> String {
    format!("alice{}", uniq(tag).chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase())
}

/// 70 bytes no other test or run stores: a blob is content-addressed across the whole store.
fn blob70(c: char) -> String {
    format!("{:z<70}", uniq(&c.to_string()))
}

/// Deploy the probe at route with a declared call list.
fn deploy_probe_calling(fx: &Fx, route: &str, wasm: &[u8], calls: &[&str]) {
    let mut o = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, true, true);
    o.limits.wall_clock_ms = 30_000;
    o.policy = crate::policy::Policy::default_for("alice");
    o.deployed_by = Some("alice".to_string());
    o.allowed_calls = calls.iter().map(|c| c.to_string()).collect();
    fx.exec.deploy(route, wasm, o).unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
}

/// Staged bytes stay in the tree's through until it ends (ADR-0152 D3), so a bound delete that discards a staged
/// blob does not make room for another 70 bytes under a 100-byte cap.
async fn orb_delete_keeps_staged_bytes_pinned() {
    let Some(wasm) = have_probe() else { return };
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        fx.deploy_probe(&wasm);
        let owner = unique_owner("c1");
        let (o, other) = (fx.p("c1-bound"), fx.p("c1-other"));
        fx.seed_raw(&o, &owner, json!({"a":"1"}), OPEN);
        fx.seed_raw(&other, &owner, json!({"a":"1"}), OPEN);
        let (first, second) = (blob70('a'), blob70('b'));
        let out =
            fx.run(&owner, "wrun", &o, &format!("setb text/plain {first}\ndel\nsetbat {other} text/plain {second}"));
        assert_eq!(out[1], "ok", "[{n}] {out:?}");
        assert_eq!(code(&out[2]), "quota", "[{n}] the discarded 70 bytes stay pinned: 70 + 70 > 100: {out:?}");
        assert!(!fx.blob_present(&crate::store::sha256_hex(second.as_bytes())), "[{n}] the second blob never landed");
    }
}

/// A blob a child bound to P staged stays in the tree's pin after `delete-at` of P: the pin holds only what a
/// frame staged (ADR-0152 D3), so the freed length is not available to a later write of the tree.
async fn orb_delete_at_of_staged_blob_stays_pinned() {
    let Some(wasm) = have_probe() else { return };
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let parent = format!("{}/{{id}}:wrun", fx.root);
        let child_pat = format!("{}/{{id}}:wrun2", fx.root);
        deploy_probe_calling(&fx, &parent, &wasm, &["*:wrun2"]);
        deploy_probe_calling(&fx, &child_pat, &wasm, &[]);
        let owner = unique_owner("c2");
        let (home, p, third) = (fx.p("c2-home"), fx.p("c2-p"), fx.p("c2-third"));
        for path in [&home, &p, &third] {
            fx.seed_raw(path, &owner, json!({"a":"1"}), OPEN);
        }
        let (first, second) = (blob70('a'), blob70('b'));
        let out = fx.run(
            &owner,
            "wrun",
            &home,
            &format!("call {p}:wrun2 setb text/plain {first}\ndelat {p}\nsetbat {third} text/plain {second}"),
        );
        assert_eq!(out[0], "ok", "[{n}] control: the bound child staged the bytes: {out:?}");
        assert_eq!(out[1], "ok", "[{n}] {out:?}");
        assert!(!fx.exists(&p), "[{n}] control: the delete took effect");
        assert_eq!(code(&out[2]), "quota", "[{n}] the staged bytes stay pinned for the tree: {out:?}");
    }
}

/// A conditional (foreign, commits-at-call) `set-bytes-at` takes a per-call pin released at return, so its bytes
/// are not the tree's: deleting the object reclaims them and a later 70-byte write fits (ADR-0152 D3).
async fn orb_delete_at_of_conditional_blob_reclaims() {
    let Some(wasm) = have_probe() else { return };
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        fx.deploy_probe(&wasm);
        let owner = unique_owner("c2n");
        let (home, p, q) = (fx.p("c2n-home"), fx.p("c2n-p"), fx.p("c2n-q"));
        for path in [&home, &p, &q] {
            fx.seed_raw(path, &owner, json!({"a":"1"}), OPEN);
        }
        let (first, second) = (blob70('a'), blob70('b'));
        let out = fx.run(
            &owner,
            "wrun",
            &home,
            &format!("setbat {p} text/plain {first}\ndelat {p}\nsetbat {q} text/plain {second}"),
        );
        assert_eq!((out[0].as_str(), out[1].as_str()), ("ok", "ok"), "[{n}] control: {out:?}");
        assert!(!fx.exists(&p), "[{n}] control: the delete took effect");
        assert_eq!(out[2], "ok", "[{n}] the deleted conditional bytes were reclaimed: {out:?}");
        assert!(
            !fx.blob_present(&crate::store::sha256_hex(first.as_bytes())),
            "[{n}] the first blob is gone once the tree ends"
        );
    }
}

/// The same with a bound delete: a child bound to P writes the bytes, a second child bound to P deletes it.
async fn orb_bound_delete_of_committed_blob_stays_pinned() {
    let Some(wasm) = have_probe() else { return };
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let parent = format!("{}/{{id}}:wrun", fx.root);
        let child_pat = format!("{}/{{id}}:wrun2", fx.root);
        deploy_probe_calling(&fx, &parent, &wasm, &["*:wrun2"]);
        deploy_probe_calling(&fx, &child_pat, &wasm, &[]);
        let owner = unique_owner("c2b");
        let (home, p, third) = (fx.p("c2b-home"), fx.p("c2b-p"), fx.p("c2b-third"));
        for path in [&home, &p, &third] {
            fx.seed_raw(path, &owner, json!({"a":"1"}), OPEN);
        }
        let (first, second) = (blob70('a'), blob70('b'));
        let out = fx.run(
            &owner,
            "wrun",
            &home,
            &format!("call {p}:wrun2 setb text/plain {first}\ncall {p}:wrun2 del\nsetbat {third} text/plain {second}"),
        );
        assert_eq!((out[0].as_str(), out[1].as_str()), ("ok", "ok"), "[{n}] control: {out:?}");
        assert!(!fx.exists(&p), "[{n}] control: the bound delete took effect");
        assert_eq!(code(&out[2]), "quota", "[{n}] the committed blob stays pinned for the tree: {out:?}");
    }
}

/// A blob child written after the anchor's delete refuses it too: the commit-time check counts set-bytes-at.
async fn odw_atomic_delete_then_bytes_under_anchor_refused() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic().inherit()).await;
        fx.deploy_probe(&wasm);
        let (a, o) = (fx.p("c3-a"), fx.p("c3-o"));
        fx.seed_with_policy(&a, json!({"k":"v"}), ANCHOR).await;
        fx.seed(&o, json!({"k":"v"})).await;
        let kid = format!("{a}/kid");
        let err = fx
            .try_run("alice", "wrun", &o, &format!("delat {a}\nsetbat {kid} text/plain hi"))
            .expect_err("the anchor delete ends the invocation");
        let (status, _, restact_code, _) = answer(&a, err).await;
        assert_eq!((status, restact_code.as_str()), (409, "governing-anchor"), "[{n}]");
        assert!(fx.exists(&a) && !fx.exists(&kid), "[{n}] the anchor stands and no child was committed");
        assert_eq!(fx.count(&a, "onDelete"), 0, "[{n}] nothing published");
    }
}

#[test]
fn odw_probe_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        odw_probe_links_and_answers_match_native,
        odw_writes_and_reads_after_delete,
        odw_atomic_delete_then_bytes_under_anchor_refused,
        orb_setb_then_rmb_same_frame,
        orb_rmb_keeps_staged_bytes_pinned_until_the_tree_ends,
        orb_delete_keeps_staged_bytes_pinned,
        orb_delete_at_of_staged_blob_stays_pinned,
        orb_delete_at_of_conditional_blob_reclaims,
        orb_bound_delete_of_committed_blob_stays_pinned,
    );
}

// ---------------------------------------------------------------------------------------------
// The script tiers (odjs_, odpy_)
// ---------------------------------------------------------------------------------------------

const DELETE_JS: &str = r#"function invoke(i){
  function R(f){ try { f(); return "ok"; } catch(e){ return "ERR:" + String(e && e.message).split("\x01").join("|"); } }
  var out = [];
  i.split("\n").forEach(function(l){
    if(!l.trim()) return;
    var w = l.split(" ");
    out.push(R(function(){
      switch(w[0]){
        case "del": obj.delete(); return;
        case "delat": obj.deleteAt(w[1]); return;
        case "rmb": obj.removeBytes(); return;
        case "rmbat": obj.removeBytesAt(w[1]); return;
        case "delarg": obj.delete(w[1]); return;
        case "rmbarg": obj.removeBytes(w[1]); return;
      }
      throw new Error("unknown " + w[0]);
    }));
  });
  return out.join("\n");
}"#;

const DELETE_PY: &str = r#"def invoke(i):
    out = []
    for l in i.split("\n"):
        if l.strip() == "":
            continue
        w = l.split(" ")
        try:
            if w[0] == "del":
                obj.delete()
            elif w[0] == "delat":
                obj.delete_at(w[1])
            elif w[0] == "rmb":
                obj.remove_bytes()
            elif w[0] == "rmbat":
                obj.remove_bytes_at(w[1])
            elif w[0] == "delarg":
                obj.delete(w[1])
            elif w[0] == "rmbarg":
                obj.remove_bytes(w[1])
            out.append("ok")
        except Exception as e:
            out.append("ERR:" + str(e))
    return "\n".join(out)"#;

impl Fx {
    async fn deploy_script(&self, verb: &str, lang: &str, src: &str) {
        let q =
            format!("verb={}/{{id}}:{verb}&kind=action&exec=public&object=allow&lang={lang}&wall_ms=30000", self.root);
        let r = self.call("POST", &format!("modules?{q}"), Some(&self.bob), Some(lang), src).await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {verb} ({lang}): {}", r.body);
    }
}

/// The four methods exist on the script tiers' obj and forward to the host: free paths are not-found, the rest succeed.
async fn script_tier_delete_methods(
    verb: &str,
    lang: &str,
    src: &str,
    runner_js: Option<&str>,
    runner_py: Option<&str>,
) {
    for b in backends() {
        let n = b.name;
        let fx = Fx::build(b.store.clone(), Cfg::implicit(), runner_js).await;
        if let Some(p) = runner_py {
            crate::bootstrap::bootstrap_py_runner(&fx.st, p);
        }
        fx.deploy_script(verb, lang, src).await;
        let (j1, j2, free) = (fx.p("sj1"), fx.p("sj2"), fx.p("sj-free"));
        fx.seed(&j1, json!({"a":"1"})).await;
        fx.seed(&j2, json!({"a":"1"})).await;
        // The no-argument forms refuse an argument, so a path meant for deleteAt never deletes the bound object.
        let (other, other_b) = (fx.p("sj-other"), fx.p("sj-other-b"));
        fx.seed(&other, json!({"a":"1"})).await;
        fx.seed(&other_b, json!({"a":"1"})).await;
        let out = fx.run("alice", verb, &j1, &format!("delarg {other}\nrmbarg {other_b}"));
        for (i, o) in out.iter().enumerate() {
            assert!(
                o.starts_with("ERR:") && o.contains("invalid-input"),
                "[{n}] an argument is refused, row {i}: {out:?}"
            );
        }
        assert!(fx.exists(&j1) && fx.exists(&other) && fx.exists(&other_b), "[{n}] a refused call deletes nothing");
        let ops = format!("rmbat {free}\ndelat {free}\nrmb\ndelat {j2}\ndel");
        let out = fx.run("alice", verb, &j1, &ops);
        assert!(out[0].starts_with("ERR:") && out[0].contains("not-found"), "[{n}] rmbat of a free path: {out:?}");
        assert!(out[1].starts_with("ERR:") && out[1].contains("not-found"), "[{n}] delat of a free path: {out:?}");
        assert_eq!(&out[2..], ["ok", "ok", "ok"], "[{n}] a no-blob removal is a no-op, the deletes succeed: {out:?}");
        assert!(!fx.exists(&j1) && !fx.exists(&j2), "[{n}] both objects are gone");
    }
}

async fn odjs_delete_methods_exist_and_forward() {
    let Some(runner) = have_runner() else { return };
    script_tier_delete_methods("js", "text/javascript", DELETE_JS, Some(&runner), None).await;
}

async fn odpy_delete_methods_exist_and_forward() {
    let Some(py) = have_py_runner() else { return };
    script_tier_delete_methods("py", "text/x-python", DELETE_PY, None, Some(&py)).await;
}

#[test]
fn odjs_script_tier_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        odjs_delete_methods_exist_and_forward,
        odpy_delete_methods_exist_and_forward,
    );
}

// ---------------------------------------------------------------------------------------------
// The binding mode reaches the engine and the worker
// ---------------------------------------------------------------------------------------------

#[test]
fn od_binding_for_worker_parses_only_resolved_modes() {
    assert!(matches!(ObjectBinding::for_worker(Some("implicit")), Ok(ObjectBinding::Implicit)));
    assert!(matches!(ObjectBinding::for_worker(Some("strict")), Ok(ObjectBinding::Strict)));
    for bad in [None, Some(""), Some("auto-create"), Some("STRICT"), Some("Implicit"), Some(" strict")] {
        assert!(
            ObjectBinding::for_worker(bad).is_err(),
            "{bad:?} must be refused: a worker never re-resolves the mode"
        );
    }
}

/// An executor nobody told the mode refuses the delete of an anchored object: the default errs toward keeping
/// verbs on their objects.
#[test]
fn od_executor_default_binding_is_strict() {
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    exec.register_native_verb("dsb/{id}:run", spec, interpreter());
    let mut m: crate::store::Attrs = crate::store::Attrs::new();
    m.insert("k".into(), "v".into());
    m.insert("$owner".into(), "alice".into());
    m.insert("$policy".into(), OPEN.into());
    store.put_attrs("dsb/p", &m).expect("seed");
    let mut o = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, true, true);
    o.policy = crate::policy::Policy::default_for("alice");
    o.deployed_by = Some("alice".to_string());
    exec.deploy("dsb/p:v", &crate::tests::link_at_deploy_tests::verb_component(""), o).expect("deploy");
    let out =
        exec.invoke("dsb/p:run", Some(VerbKind::Action), &principal("alice"), b"delat dsb/p".to_vec()).expect("invoke");
    let line = String::from_utf8_lossy(&out).to_string();
    assert_eq!(code(&line), "object-binding", "{line}");
    assert!(store.get_attrs("dsb/p").is_ok_and(|a| !a.is_empty()), "the object stands");
}

// ---------------------------------------------------------------------------------------------
// A coordinator that cannot take a lock
// ---------------------------------------------------------------------------------------------

/// A coordinator whose every lock acquisition fails, as a PostgreSQL outage does.
/// The second field is the refusal: 0 none, 1 a `Trap`, 2 a `Timeout`.
struct RefusingCoordinator(crate::coordinator::InProcessCoordinator, Arc<std::sync::atomic::AtomicU8>);

impl crate::coordinator::Coordinator for RefusingCoordinator {
    fn lock_for(&self, key: &str) -> Arc<std::sync::Mutex<()>> {
        self.0.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.0.stripe_of(key)
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        match self.1.load(std::sync::atomic::Ordering::SeqCst) {
            0 => self.0.with_locks(keys, body),
            2 => Err(InvokeError::Timeout),
            _ => Err(InvokeError::Trap("advisory lock acquire failed: connection refused".into())),
        }
    }
    fn claim_schedule(&self, rec: &crate::store::RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        self.0.claim_schedule(rec, prev)
    }
    fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool {
        self.0.claim_subscription_fire(sub_id, ev_seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.0.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.0.notify_registration_change()
    }
}

/// A bound delete whose commit cannot take its lock answers 503 unavailable (not a trap), leaves the object, and
/// commits no shared write of the frame.
fn bound_delete_commit_refusal_answers_unavailable(mode: u8) {
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let armed = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let coord = Arc::new(RefusingCoordinator(
        crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"),
        armed.clone(),
    ));
    let mut exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord,
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Worker,
    )
    .expect("executor");
    exec.set_object_binding(ObjectBinding::Implicit);
    let root =
        format!("od9{}", uniq("m9").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase());
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    spec.data_properties = vec![PropertyDef {
        name: "cnt".into(),
        scope: PropScope::Shared,
        final_: false,
        ty: None,
        default: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
    }];
    exec.register_native_verb(&format!("{root}/{{id}}:run"), spec, interpreter());
    let o = format!("{root}/obj");
    let mut attrs: crate::store::Attrs = Default::default();
    attrs.insert("a".into(), "1".into());
    attrs.insert("$owner".into(), "alice".into());
    attrs.insert("$policy".into(), OPEN.into());
    store.put_attrs(&o, &attrs).expect("seed");
    armed.store(mode, std::sync::atomic::Ordering::SeqCst);
    let r = exec.invoke(&format!("{o}:run"), Some(VerbKind::Action), &principal("alice"), b"set cnt 7\ndel".to_vec());
    armed.store(0, std::sync::atomic::Ordering::SeqCst);
    match r {
        Err(InvokeError::Unavailable(_)) => {}
        other => {
            panic!("a lock refused (mode {mode}) at the delete's commit must answer unavailable (503): {other:?}")
        }
    }
    assert!(store.get_attrs(&o).map(|a| !a.is_empty()).unwrap_or(false), "the object stays");
    let shared = store.get_attrs(&format!("@shared/{root}/{{id}}")).unwrap_or_default();
    assert!(!shared.contains_key("cnt"), "the shared write did not commit: {shared:?}");
}

#[test]
fn od_bound_delete_commit_lock_refusal_answers_unavailable() {
    bound_delete_commit_refusal_answers_unavailable(1);
}

/// A coordinator refusal that is not a trap (a lock wait that times out) still answers 503 unavailable.
#[test]
fn od_bound_delete_commit_lock_timeout_answers_unavailable() {
    bound_delete_commit_refusal_answers_unavailable(2);
}

// ---------------------------------------------------------------------------------------------
// Review findings on remove-bytes: stale snapshots, one announce switch, hidden objects at a cap, put-back, reserved paths
// ---------------------------------------------------------------------------------------------

/// Deploy the probe as {root}/{id}:wrun (calling *:wrun2) and {root}/{id}:wrun2.
fn deploy_probe_pair(fx: &Fx, wasm: &[u8]) {
    deploy_probe_calling(fx, &format!("{}/{{id}}:wrun", fx.root), wasm, &["*:wrun2"]);
    deploy_probe_calling(fx, &format!("{}/{{id}}:wrun2", fx.root), wasm, &[]);
}

/// A bound frame whose snapshot saw no blob still removes one a child of the tree committed meanwhile, and so does
/// a foreign remove-bytes-at: the no-op is decided from the stored row, never from the frame's snapshot.
async fn orb_remove_bytes_sees_a_blob_committed_after_the_snapshot() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let cfg = if atomic { Cfg::implicit().atomic() } else { Cfg::implicit() };
            let fx = Fx::new(b.store.clone(), cfg).await;
            deploy_probe_pair(&fx, &wasm);
            let (p, q) = (fx.p("i1-p"), fx.p("i1-q"));
            fx.seed(&p, json!({"a":"1"})).await;
            fx.seed(&q, json!({"a":"1"})).await;
            let (t1, t2) = (format!("late-{}", uniq("i1a")), format!("late-{}", uniq("i1b")));
            let out = fx.run("alice", "wrun", &p, &format!("call {p}:wrun2 setb text/plain {t1}\nrmb\ngetb"));
            assert_eq!(out, ["ok", "ok", "<none>"], "[{n}] bound: the removal reaches the child's blob: {out:?}");
            assert!(!fx.has_blob_keys(&p), "[{n}] bound: no blob reference remains");
            assert!(!fx.blob_present(&crate::store::sha256_hex(t1.as_bytes())), "[{n}] bound: the blob is released");
            let out = fx.run(
                "alice",
                "wrun",
                &fx.home(),
                &format!("getbat {q}\ncall {q}:wrun2 setb text/plain {t2}\nrmbat {q}\ngetbat {q}"),
            );
            assert_eq!(out[0], "<none>", "[{n}] control: the snapshot saw no blob: {out:?}");
            assert_eq!((out[2].as_str(), out[3].as_str()), ("ok", "<none>"), "[{n}] foreign: {out:?}");
            assert!(!fx.has_blob_keys(&q), "[{n}] foreign: no blob reference remains");
            assert!(!fx.blob_present(&crate::store::sha256_hex(t2.as_bytes())), "[{n}] foreign: the blob is released");
        }
    }
}

/// An effective remove-bytes announces one onChange whichever path commits it (bound, conditional foreign, atomic
/// foreign); a no-op on an object with no blob announces nothing on any of them.
async fn orb_remove_bytes_announce_is_one_switch() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        let (bound, cond, plain) = (fx.p("i2-bound"), fx.p("i2-cond"), fx.p("i2-plain"));
        fx.seed_blob(&bound, "png-bytes").await;
        fx.seed_blob(&cond, "png-bytes").await;
        fx.seed(&plain, json!({"a":"1"})).await;
        let before = (fx.count(&bound, "onChange"), fx.count(&cond, "onChange"), fx.count(&plain, "onChange"));
        assert_eq!(fx.run("alice", "run", &bound, "rmb"), ["ok"], "[{n}]");
        assert_eq!(fx.run("alice", "run", &fx.home(), &format!("rmbat {cond}")), ["ok"], "[{n}]");
        assert_eq!(fx.count(&bound, "onChange"), before.0 + 1, "[{n}] bound: one onChange");
        assert_eq!(fx.count(&cond, "onChange"), before.1 + 1, "[{n}] conditional: one onChange");
        assert_eq!(fx.run("alice", "run", &plain, "rmb"), ["ok"], "[{n}]");
        assert_eq!(fx.run("alice", "run", &fx.home(), &format!("rmbat {plain}")), ["ok"], "[{n}]");
        assert_eq!(fx.count(&plain, "onChange"), before.2, "[{n}] a no-op announces nothing, bound or conditional");
    }
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().atomic()).await;
        let (blob, plain) = (fx.p("i2-ablob"), fx.p("i2-aplain"));
        fx.seed_blob(&blob, "png-bytes").await;
        fx.seed(&plain, json!({"a":"1"})).await;
        let before = (fx.count(&blob, "onChange"), fx.count(&plain, "onChange"));
        assert_eq!(fx.run("alice", "run", &fx.home(), &format!("rmbat {blob}\nrmbat {plain}")), ["ok", "ok"], "[{n}]");
        assert_eq!(fx.count(&blob, "onChange"), before.0 + 1, "[{n}] atomic: one onChange");
        assert_eq!(fx.count(&plain, "onChange"), before.1, "[{n}] atomic: a no-op announces nothing");
    }
}

/// Run rmbat of a hidden object and of an absent path as who (at a cap, a caller that may neither read nor write
/// the hidden one) under each commit level: both answer not-found, alike.
async fn hidden_vs_absent_rmbat(fx: &Fx, n: &str, who: &str, hidden: &str, free: &str) {
    let out = fx.run(who, "run", &fx.home(), &format!("rmbat {hidden}\nrmbat {free}"));
    assert_eq!(code(&out[0]), "not-found", "[{n}] {out:?}");
    assert_eq!(norm(&out[0], hidden), norm(&out[1], free), "[{n}] a hidden object answers as an absent path: {out:?}");
    assert!(fx.has_blob_keys(hidden), "[{n}] the bytes stay");
}

/// At the per-owner object-count cap the answer for a hidden object is still the absent-path answer.
async fn orb_rmbat_hidden_object_at_object_cap_is_not_found() {
    for atomic in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let stores: Vec<(&str, Arc<dyn Store>)> = vec![
            ("mem", Arc::new(crate::store::MemStore::with_caps(Some(3), None))),
            ("fs", Arc::new(crate::store::FsStore::open_with_caps(dir.path(), Some(3), None).expect("FsStore"))),
        ];
        for (name, store) in stores {
            let n = format!("{name} atomic={atomic}");
            let cfg = if atomic { Cfg::implicit().atomic() } else { Cfg::implicit() };
            let fx = Fx::new(store, cfg).await;
            let who = unique_owner("i3c");
            let tok = token(&who);
            let (hidden, free) = (fx.p("i3c-hidden"), fx.p("i3c-free"));
            fx.seed_blob(&hidden, "png-bytes").await;
            fx.repolicy(&hidden, OWNER_ONLY);
            for i in 0..3 {
                fx.must_put(&tok, &fx.p(&format!("i3c-own{i}")), r#"{"a":"1"}"#).await;
            }
            let over = fx.put(&tok, &fx.p("i3c-over"), r#"{"a":"1"}"#).await;
            assert_eq!(
                over.status,
                StatusCode::TOO_MANY_REQUESTS,
                "[{n}] control: the caller is at its count cap: {}",
                over.body
            );
            hidden_vs_absent_rmbat(&fx, &n, &who, &hidden, &free).await;
        }
    }
}

/// The same at the per-owner storage cap.
async fn orb_rmbat_hidden_object_at_storage_cap_is_not_found() {
    for atomic in [false, true] {
        for b in crate::tests::storage_quota_tests::backends(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let cfg = if atomic { Cfg::implicit().atomic() } else { Cfg::implicit() };
            let mut fx = Fx::new(b.store.clone(), cfg).await;
            // The cap counts what an owner holds in the whole store, so a shared "alice" fills up.
            fx.alice = token(&unique_owner("i3h"));
            let who = unique_owner("i3s");
            let tok = token(&who);
            let (hidden, free, own) = (fx.p("i3s-hidden"), fx.p("i3s-free"), fx.p("i3s-own"));
            fx.seed_blob(&hidden, "png-bytes").await;
            fx.repolicy(&hidden, OWNER_ONLY);
            let r = fx.call("PUT", &own, Some(&tok), Some("image/png"), &"x".repeat(100)).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] setup: the caller holds 100 bytes: {}", r.body);
            let over = fx.call("PUT", &fx.p("i3s-over"), Some(&tok), Some("image/png"), "y").await;
            assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS, "[{n}] control: at the storage cap: {}", over.body);
            hidden_vs_absent_rmbat(&fx, &n, &who, &hidden, &free).await;
        }
    }
}

/// Bytes a tree committed stay pinned for it after a remove-bytes (ADR-0152 D3), as after a delete, so a later write
/// of the tree does not fit under a 100-byte cap: bound removal by a child, and a foreign one by the parent.
async fn orb_remove_bytes_of_committed_blob_stays_pinned() {
    let Some(wasm) = have_probe() else { return };
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        deploy_probe_pair(&fx, &wasm);
        let owner = unique_owner("i4p");
        let (home, p, third, q) = (fx.p("i4p-home"), fx.p("i4p-p"), fx.p("i4p-third"), fx.p("i4p-q"));
        for path in [&home, &p, &third, &q] {
            fx.seed_raw(path, &owner, json!({"a":"1"}), OPEN);
        }
        let (first, second, third_text) = (blob70('a'), blob70('b'), blob70('c'));
        let out = fx.run(
            &owner,
            "wrun",
            &home,
            &format!("call {p}:wrun2 setb text/plain {first}\ncall {p}:wrun2 rmb\nsetbat {third} text/plain {second}"),
        );
        assert_eq!((out[0].as_str(), out[1].as_str()), ("ok", "ok"), "[{n}] control: {out:?}");
        assert!(!fx.has_blob_keys(&p), "[{n}] control: the removal took effect");
        assert_eq!(code(&out[2]), "quota", "[{n}] bound: the committed bytes stay pinned: 70 + 70 > 100: {out:?}");
        let out = fx.run(
            &owner,
            "wrun",
            &home,
            &format!("call {q}:wrun2 setb text/plain {second}\nrmbat {q}\nsetbat {third} text/plain {third_text}"),
        );
        assert_eq!((out[0].as_str(), out[1].as_str()), ("ok", "ok"), "[{n}] control: {out:?}");
        assert!(!fx.has_blob_keys(&q), "[{n}] control: the foreign removal took effect");
        assert_eq!(code(&out[2]), "quota", "[{n}] foreign: the committed bytes stay pinned: {out:?}");
    }
}

/// The two kinds of child that must settle the tree's in-flight blob ledger alike: (label, verb).
const LEDGER_CHILDREN: [(&str, &str); 2] = [("wasm", "wrun2"), ("native", "run")];

/// The ledger does not depend on which kind of verb removes the blob: bytes the tree committed stay charged to it
/// after a child's delete or remove-bytes (ADR-0152 D3), so the tree's next 70 bytes do not fit under a 100-byte cap,
/// and they fit again once the tree has ended.
async fn orb_native_removal_of_committed_blob_stays_pinned() {
    let Some(wasm) = have_probe() else { return };
    let mut admitted: Vec<String> = Vec::new();
    for atomic in [false, true] {
        for b in crate::tests::storage_quota_tests::backends(100) {
            let cfg = if atomic { Cfg::implicit().atomic() } else { Cfg::implicit() };
            let fx = Fx::new(b.store.clone(), cfg).await;
            deploy_probe_calling(&fx, &format!("{}/{{id}}:wrun", fx.root), &wasm, &["*:wrun2", "*:run"]);
            deploy_probe_calling(&fx, &format!("{}/{{id}}:wrun2", fx.root), &wasm, &[]);
            for (kind, child) in LEDGER_CHILDREN {
                for (i, op) in ["del", "rmb", "delat", "rmbat"].into_iter().enumerate() {
                    let n = format!("{} atomic={atomic} {kind} {op}", b.name);
                    let owner = unique_owner("nl");
                    let at = |what: &str| fx.p(&format!("nl-{kind}{i}-{what}"));
                    let (home, p, q, third) = (at("home"), at("p"), at("q"), at("third"));
                    for path in [&home, &p, &q, &third] {
                        fx.seed_raw(path, &owner, json!({"a":"1"}), OPEN);
                    }
                    // The bound forms run on P itself, the foreign ones on Q.
                    let removal =
                        if op.ends_with("at") { format!("{q}:{child} {op} {p}") } else { format!("{p}:{child} {op}") };
                    let (first, second) = (blob70('a'), blob70('b'));
                    let write = format!("setbat {third} text/plain {second}");
                    let ops = format!("call {p}:wrun2 setb text/plain {first}\ncall {removal}\n{write}");
                    let out = fx.run(&owner, "wrun", &home, &ops);
                    assert_eq!((out[0].as_str(), out[1].as_str()), ("ok", "ok"), "[{n}] control: {out:?}");
                    assert!(!fx.has_blob_keys(&p), "[{n}] control: the removal took effect");
                    assert_eq!(fx.exists(&p), op.starts_with("rmb"), "[{n}] control: only a delete removes the object");
                    if kind == "wasm" {
                        assert_eq!(code(&out[2]), "quota", "[{n}] control: 70 pinned + 70 > 100: {out:?}");
                    } else if code(&out[2]) != "quota" {
                        admitted.push(format!("[{n}] {}", out[2]));
                    }
                    let out = fx.run(&owner, "wrun", &home, &write);
                    assert_eq!(out, ["ok"], "[{n}] the bytes are free once the tree has ended: {out:?}");
                }
            }
        }
    }
    assert!(
        admitted.is_empty(),
        "after a native child's removal the tree's next 70 bytes must be refused quota, as after a wasm child's:\n{}",
        admitted.join("\n")
    );
}

/// A bound delete or remove-bytes that committed keeps the blob charged to the tree even when the same frame's
/// shared merge then fails (conditional commits are not one write set), whichever kind of verb the child is.
async fn orb_bound_removal_then_failed_shared_merge_stays_pinned(kind: &str, child: &str, op: &str) {
    let Some(wasm) = have_probe() else { return };
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = format!("{} {kind} {op}", b.name);
        let fx = Fx::new(b.store.clone(), Cfg::implicit()).await;
        deploy_probe_calling(&fx, &format!("{}/{{id}}:wrun", fx.root), &wasm, &["*:wrun2", "*:run"]);
        // The native `sh/{id}:run` declares the shared `cnt`, which every verb on the pattern reaches.
        deploy_probe_calling(&fx, &format!("{}/sh/{{id}}:wrun2", fx.root), &wasm, &[]);
        let owner = unique_owner("sm");
        let (home, p, third) = (fx.p("sm-home"), fx.p("sh/p"), fx.p("sm-third"));
        for path in [&home, &p, &third] {
            fx.seed_raw(path, &owner, json!({"a":"1"}), OPEN);
        }
        let shared = format!("@shared/{}/sh/{{id}}", fx.root);
        fx.fault.fail_put_attrs(&shared);
        let before = fx.fault.injected();
        let (first, second) = (blob70('a'), blob70('b'));
        let out = fx.run(
            &owner,
            "wrun",
            &home,
            &format!(
                "call {p}:wrun2 setb text/plain {first}\ncall {p}:{child} set cnt 7;;{op}\n\
                 setbat {third} text/plain {second}"
            ),
        );
        assert_eq!(fx.fault.injected(), before + 1, "[{n}] the shared put failed exactly once: {out:?}");
        assert_eq!(out[0], "ok", "[{n}] control: {out:?}");
        assert_eq!(code(&out[1]), "unavailable", "[{n}] the child fails on its shared merge: {out:?}");
        assert!(!fx.has_blob_keys(&p), "[{n}] control: the removal had committed");
        assert_eq!(fx.exists(&p), op == "rmb", "[{n}] control: only a delete removes the object");
        assert_eq!(code(&out[2]), "quota", "[{n}] the committed bytes stay pinned: 70 + 70 > 100: {out:?}");
        fx.fault.heal();
    }
}

async fn orb_wasm_removal_then_failed_shared_merge_stays_pinned() {
    for op in ["del", "rmb"] {
        orb_bound_removal_then_failed_shared_merge_stays_pinned("wasm", "wrun2", op).await
    }
}

async fn orb_native_removal_then_failed_shared_merge_stays_pinned() {
    for op in ["del", "rmb"] {
        orb_bound_removal_then_failed_shared_merge_stays_pinned("native", "run", op).await
    }
}

/// remove-bytes and remove-bytes-at answer on a reserved delegation path and on a secrets-mount path as set-bytes
/// and set-bytes-at do there, whether or not an object is stored, and change nothing.
async fn orb_remove_bytes_on_reserved_paths_answers_as_set_bytes() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::implicit().mount()).await;
        fx.deploy_probe(&wasm);
        let (g_held, g_free) = (format!("tokens/grants/{}", fx.root), format!("tokens/grants/{}f", fx.root));
        fx.seed_raw(&g_held, "alice", json!({"a":"1"}), OPEN);
        let (m_held, m_free) = ("ws/w1/secrets/held".to_string(), "ws/w1/secrets/free".to_string());
        fx.seed_raw(&m_held, "alice", json!({"k":"v"}), OPEN);
        for path in [&g_held, &g_free, &m_held, &m_free] {
            let out = fx.run("alice", "wrun", &fx.home(), &format!("setbat {path} text/plain x\nrmbat {path}"));
            assert!(out[0].starts_with("ERR:"), "[{n}] control: set-bytes-at is refused at {path}: {out:?}");
            assert_eq!(out[1], out[0], "[{n}] rmbat answers {path} as setbat does: {out:?}");
        }
        assert!(!fx.has_blob_keys(&g_held) && !fx.has_blob_keys(&m_held), "[{n}] nothing changed");
        assert!(!fx.exists(&g_free) && !fx.exists(&m_free), "[{n}] nothing was created");
        assert_eq!(fx.purges.load(std::sync::atomic::Ordering::SeqCst), 0, "[{n}] no backend value was purged");
    }
}

#[test]
fn orb_review_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        orb_remove_bytes_sees_a_blob_committed_after_the_snapshot,
        orb_remove_bytes_announce_is_one_switch,
        orb_rmbat_hidden_object_at_object_cap_is_not_found,
        orb_rmbat_hidden_object_at_storage_cap_is_not_found,
        orb_remove_bytes_of_committed_blob_stays_pinned,
        orb_native_removal_of_committed_blob_stays_pinned,
        orb_wasm_removal_then_failed_shared_merge_stays_pinned,
        orb_native_removal_then_failed_shared_merge_stays_pinned,
        orb_remove_bytes_on_reserved_paths_answers_as_set_bytes,
    );
}
