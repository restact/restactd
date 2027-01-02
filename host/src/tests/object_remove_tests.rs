//! ADR-0127, the verb tier. `object.remove(name)` and `object.remove-at(path, name)`
//! (feature `object-remove`), the tombstones in both commit paths, and the `NativeCtx`
//! equivalents. Written before the implementation.
//!
//! Fixture. The verbs under test are NATIVE verbs: one test-owned interpreter handler
//! ([`interpreter`]) that runs a script of `set`/`get`/`rm`/`setat`/`getat`/`rmat`/`query`/`fail`
//! lines through [`NativeCtx`], which delegates to the very same `object` host implementation a
//! wasm guest reaches through the WIT imports. That makes the D1 order of checks, D5 and D6 runnable
//! without a runner. The WIT surface itself (the linker, the guest-visible error shape) is covered
//! by the `vrw_` tests, which deploy `examples/obj-remove-probe`, a cargo-component verb that
//! interprets the same script language through the generated bindings.
//!
//! Until the implementation lands, this file fails to COMPILE: `NativeCtx` has no `remove` or
//! `remove_at`. That is the red state for the native tests; the `vrw_` tests then fail because
//! the probe component cannot be built against a `wit/object.wit` without the two functions.
//!
//! `remove-at-if` (feature `object-remove-if`, ADR-0127 D9) is at the end of the file; its script lines are
//! `rmif path name expected compare`, `rmifj` (a JSON `expected`) and `updif path name value expected
//! compare`, with `-` for none.
//!
//! Every behaviour test loops [`backends`] (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL). Tests that count lifecycle hooks need the JS runner and print a
//! SKIP without it. Process isolation is covered black-box by `scripts/cas-test.sh`.
//!
//! A bounded credential (a path-scoped sub-token) cannot reach `remove-at`: sub-tokens may not
//! invoke verbs and delegated grants carry no path bounds. So there is no verb-tier test that a
//! bounded credential gets the same answer at a free path and an existing object; the data-plane
//! counterpart is `put_null_tests`. The relative order of the bounds check and the existence check
//! is deliberately not pinned here.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::{FsStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const PROBE_REL: &str = "../examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm";
/// An example that exists whenever `scripts/build-examples.sh` has run at all.
const SIBLING_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";

pub(super) fn have_runner() -> Option<String> {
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

/// The probe component. When the other example verbs are built but the probe is not, the build was
/// partial, and that must fail, not skip. A checkout with no example verbs at all skips, as every
/// example test does.
pub(super) fn have_probe() -> Option<Vec<u8>> {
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

/// Public read; bob (and the owner) may write.
pub(super) const OPEN: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
pub(super) const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
pub(super) const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

pub(super) fn principal(sub: &str) -> Principal {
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

pub(super) fn pdef(
    name: &str,
    scope: PropScope,
    final_: bool,
    inherit: bool,
    default: Option<&str>,
    write: Subject,
) -> PropertyDef {
    PropertyDef {
        name: name.to_string(),
        scope,
        final_,
        ty: None,
        default: default.map(serde_json::Value::from),
        max_bytes: None,
        inherit,
        acl: PropAcl { read: vec![Subject::Public], write: vec![write] },
    }
}

/// The declared properties every test verb carries.
///   locked   - a write ACL nobody satisfies
///   once     - write-once (`final`)
///   inh      - (child pattern only) inherits from the nearest ancestor, default `dflt`
///   cnt      - shared scope, writable by anyone
///   lockcnt  - shared scope with a write ACL nobody satisfies
pub(super) fn declared(child_pattern: bool) -> Vec<PropertyDef> {
    // A declared default shows up in every GET of an object the declaration covers, so only the
    // `{p}/{c}` pattern (used by the inheritance cells alone) declares `inh` at all.
    let mut v = vec![
        pdef("locked", PropScope::Instance, false, false, None, Subject::Sub("nobody".into())),
        pdef("once", PropScope::Instance, true, false, None, Subject::Public),
        pdef("cnt", PropScope::Shared, false, false, None, Subject::Public),
        pdef("lockcnt", PropScope::Shared, false, false, None, Subject::Sub("nobody".into())),
    ];
    if child_pattern {
        v.push(pdef("inh", PropScope::Instance, false, true, Some("dflt"), Subject::Public));
    }
    v
}

pub(super) fn line_of(r: Result<(), InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

/// The script interpreter every native test verb runs. One command per line, one result line per
/// command (a refused call renders as `ERR:<code>:<message>` and the script goes on):
/// `set n v`, `get n`, `rm n`, `setat p n v`, `getat p n`, `rmat p n`, `query prefix`
/// (rows as `path=name,name`, joined by `;`), `fail` (the invocation returns an error).
fn interpreter() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let mut out: Vec<String> = Vec::new();
        for line in input.lines().filter(|l| !l.trim().is_empty()) {
            let w: Vec<&str> = line.split(' ').collect();
            let a = |i: usize| w.get(i).copied().unwrap_or("");
            let opt = |i: usize| Some(a(i)).filter(|v| !v.is_empty() && *v != "-");
            let res = match w[0] {
                "rmif" => line_of(ctx.remove_at_if(a(1), a(2), opt(3), opt(4))),
                "rmifj" => {
                    let expected = opt(3).map(|v| serde_json::from_str::<Value>(v).expect("a JSON expected"));
                    line_of(ctx.remove_value_at_if(a(1), a(2), expected.as_ref(), opt(4)))
                }
                "updif" => line_of(ctx.update_at_if(a(1), a(2), a(3), opt(4), opt(5))),
                "del" => line_of(ctx.delete()),
                "delat" => line_of(ctx.delete_at(a(1))),
                "set" => line_of(ctx.set(a(1), a(2))),
                "get" => ctx.get(a(1)).unwrap().unwrap_or_else(|| "<none>".into()),
                "rm" => line_of(ctx.remove(a(1))),
                "setat" => line_of(ctx.set_at(a(1), a(2), a(3))),
                "getat" => ctx.get_at(a(1), a(2)).unwrap().unwrap_or_else(|| "<none>".into()),
                "rmat" => line_of(ctx.remove_at(a(1), a(2))),
                "query" => match ctx.query(a(1), None, false, None, 100, None) {
                    Ok((rows, _)) => rows
                        .iter()
                        .map(|r| {
                            format!(
                                "{}={}",
                                r.path,
                                r.readable
                                    .keys()
                                    .filter(|k| !k.starts_with('$'))
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .join(",")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(";"),
                    Err(e) => format!("ERR:{}:{}", e.code, e.message),
                },
                "fail" => return Err(InvocationError { code: "probe-failed".into(), message: "asked to fail".into() }),
                other => format!("ERR:invalid-input:unknown command {other}"),
            };
            out.push(res);
        }
        Ok(out.join("\n").into_bytes())
    })
}

/// The code of an `ERR:<code>:<message>` result line.
pub(super) fn code(line: &str) -> &str {
    line.strip_prefix("ERR:").and_then(|r| r.split(':').next()).unwrap_or("")
}

pub(super) struct Resp {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: String,
}

pub(super) struct Fx {
    pub(super) st: Arc<AppState>,
    pub(super) exec: Arc<WasmtimeExecutor>,
    pub(super) fault: Arc<FaultStore>,
    pub(super) root: String,
    pub(super) alice: String,
    pub(super) bob: String,
}

/// What an observer can see of one object.
#[derive(Debug, PartialEq, Clone)]
pub(super) struct Trace {
    pub(super) change_events: usize,
    pub(super) create_events: usize,
    pub(super) change_hooks: u64,
    pub(super) create_hooks: u64,
    pub(super) updated: Value,
    pub(super) etag: String,
}

impl Fx {
    pub(super) async fn new(store: Arc<dyn Store>, atomic: bool, runner: Option<&str>) -> Fx {
        Fx::build(store, atomic, runner, None, true, false, None).await
    }
    /// A second state over the same store that serves the first fixture's routes.
    async fn sharing_root(store: Arc<dyn Store>, first: &Fx) -> Fx {
        Fx::build(store, false, None, Some(first.root.clone()), true, false, None).await
    }
    /// A fixture whose native verbs declare no properties, so a deployed probe may declare its own
    /// on the same route pattern.
    pub(super) async fn for_probe(store: Arc<dyn Store>, atomic: bool) -> Fx {
        Fx::build(store, atomic, None, None, false, false, None).await
    }
    /// A fixture with the governed-creation gate on.
    async fn governed(store: Arc<dyn Store>, atomic: bool) -> Fx {
        Fx::build(store, atomic, None, None, true, true, None).await
    }
    async fn build(
        store: Arc<dyn Store>,
        atomic: bool,
        runner: Option<&str>,
        root: Option<String>,
        native_props: bool,
        governed: bool,
        coordinator: Option<Arc<dyn crate::coordinator::Coordinator>>,
    ) -> Fx {
        let fault = FaultStore::new(store);
        let dynstore: Arc<dyn Store> = fault.clone();
        let mut exec = match coordinator {
            Some(c) => {
                let quotas = Arc::new(crate::quota::Quotas::from_env());
                WasmtimeExecutor::with_backends(dynstore.clone(), c, quotas, crate::wasm_exec::StoreRole::Worker)
            }
            None => WasmtimeExecutor::new(dynstore.clone()),
        }
        .expect("executor");
        exec.set_atomic_invocation(atomic);
        exec.set_governed_creation(governed);
        let tag: String = uniq("vr").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let root = root.unwrap_or_else(|| format!("vr{tag}"));
        let granted = |kind: VerbKind, data: bool, child: bool| {
            let mut s = NativeVerbSpec::new(kind, crate::policy::Policy::default_for("alice"));
            s.granted_data = data;
            // The held cells park a verb inside its wall while other requests run, so the wall must outlast that hold on a loaded runner.
            s.limits.wall_clock_ms = 60_000;
            s.data_properties = if native_props { declared(child) } else { Vec::new() };
            s
        };
        // `{id}` objects, and `{p}/{c}` children (the inherit cells need a parent).
        for (pattern, child) in [(format!("{root}/{{id}}"), false), (format!("{root}/{{p}}/{{c}}"), true)] {
            exec.register_native_verb(&format!("{pattern}:run"), granted(VerbKind::Action, true, child), interpreter());
            exec.register_native_verb(
                &format!("{pattern}:frun"),
                granted(VerbKind::Function, true, child),
                interpreter(),
            );
            exec.register_native_verb(
                &format!("{pattern}:nogrant"),
                granted(VerbKind::Action, false, child),
                interpreter(),
            );
        }
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = dynstore;
        let st = Arc::new(st);
        if let Some(r) = runner {
            crate::bootstrap::bootstrap_js_runner(&st, r);
        }
        let fx = Fx { st, exec, fault, root, alice: token("alice"), bob: token("bob") };
        fx.must_put(&fx.alice, &fx.gate(), &format!(r#"{{"x":"1","$policy":{PUBLIC_READ}}}"#)).await;
        fx
    }

    pub(super) fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }
    pub(super) fn gate(&self) -> String {
        format!("{}g", self.root)
    }

    pub(super) async fn call(
        &self,
        method: &str,
        path: &str,
        who: Option<&str>,
        ctype: Option<&str>,
        body: &str,
    ) -> Resp {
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
    pub(super) async fn must_put(&self, who: &str, path: &str, body: &str) {
        let r = self.put(who, path, body).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.body
        );
    }
    /// An object alice owns that bob may also write, with these members.
    pub(super) async fn seed(&self, path: &str, members: Value) {
        let mut m = members;
        m["$policy"] = serde_json::from_str(OPEN).unwrap();
        self.must_put(&self.alice, path, &m.to_string()).await;
    }
    pub(super) async fn seed_with_policy(&self, path: &str, members: Value, policy: &str) {
        let mut m = members;
        m["$policy"] = serde_json::from_str(policy).unwrap();
        self.must_put(&self.alice, path, &m.to_string()).await;
    }
    /// Store an object directly (owner alice, the OPEN policy), for members the data plane would refuse
    /// to write, such as one behind a write ACL nobody satisfies.
    pub(super) fn seed_raw(&self, path: &str, members: Value) {
        self.seed_raw_policy(path, members, OPEN)
    }
    pub(super) fn seed_raw_policy(&self, path: &str, members: Value, policy: &str) {
        let mut m: crate::store::Attrs =
            members.as_object().expect("object").iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        m.insert("$owner".into(), "alice".into());
        m.insert("$policy".into(), policy.into());
        self.st.store.put_attrs(path, &m).expect("raw seed");
    }
    pub(super) async fn get(&self, who: Option<&str>, path: &str) -> Resp {
        self.call("GET", path, who, None, "").await
    }
    /// The token that reads `path`: its owner's, since an object without a rule is read by no one else.
    fn reader(&self, path: &str) -> &str {
        let owner = self.stored(path).and_then(|m| m.get("$owner").cloned());
        if owner.as_ref().and_then(Value::as_str) == Some("bob") {
            &self.bob
        } else {
            &self.alice
        }
    }
    pub(super) async fn members(&self, path: &str) -> Value {
        let r = self.get(Some(self.reader(path)), path).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.body);
        serde_json::from_str(&r.body).unwrap_or_else(|e| panic!("GET {path} is not JSON ({e}): {}", r.body))
    }
    pub(super) async fn prov(&self, path: &str) -> Value {
        let r = self.get(Some(self.reader(path)), &format!("{path}?meta=provenance")).await;
        assert_eq!(r.status, StatusCode::OK, "provenance {path}: {}", r.body);
        serde_json::from_str(&r.body).expect("provenance json")
    }
    async fn etag(&self, path: &str) -> String {
        let r = self.get(Some(self.reader(path)), path).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.body);
        r.headers.get(header::ETAG).and_then(|v| v.to_str().ok()).map(String::from).expect("an ETag")
    }
    pub(super) fn stored(&self, path: &str) -> Option<crate::store::Attrs> {
        self.st.store.get_attrs(path).ok().filter(|m| !m.is_empty())
    }

    /// Deploy bob's `onChange` and `onCreate` hooks, each counting its runs per object on `<root>/hits`.
    pub(super) async fn hooks(&self) {
        let hits = self.p("hits");
        self.must_put(
            &self.alice,
            &hits,
            r#"{"x":"1","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )
        .await;
        for (hook, prefix) in [("onChange", "h_"), ("onCreate", "c_")] {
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

    /// Change and create events, hook runs, the stamp and the ETag of `path`, whether or not it exists.
    pub(super) async fn trace(&self, path: &str) -> Trace {
        let (replay, _rx) = self.exec.event_bus().subscribe(path, 0);
        let count = |name: &str| {
            replay
                .iter()
                .filter_map(|e| serde_json::from_str::<Value>(&e.data).ok())
                .filter(|p| p["event"].as_str() == Some(name))
                .count()
        };
        let hits: Value =
            serde_json::from_str(&self.get(Some(&self.alice), &self.p("hits")).await.body).unwrap_or(Value::Null);
        let key = path.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let n = |p: &str| hits[format!("{p}{key}")].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let exists = self.get(Some(self.reader(path)), path).await.status == StatusCode::OK;
        Trace {
            change_events: count("onChange"),
            create_events: count("onCreate"),
            change_hooks: n("h_"),
            create_hooks: n("c_"),
            updated: if exists { self.prov(path).await["updated"].clone() } else { Value::Null },
            etag: if exists { self.etag(path).await } else { String::new() },
        }
    }

    /// `bob` calls `path:run` with one refused write: the call itself answers the refusal.
    pub(super) async fn refused(&self, path: &str, ops: &str, status: StatusCode, code: &str) {
        let r = self.call("POST", &format!("{path}:run"), Some(&self.bob), Some("text/plain"), ops).await;
        let problem: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
        assert_eq!((r.status, problem["restact_code"].as_str()), (status, Some(code)), "{ops}: {}", r.body);
    }

    fn kind_of(verb: &str) -> VerbKind {
        if verb == "frun" {
            VerbKind::Function
        } else {
            VerbKind::Action
        }
    }

    /// Invoke `verb` on `path` as `who` with the script `ops`; the invocation itself must succeed.
    pub(super) fn run(&self, who: &str, verb: &str, path: &str, ops: &str) -> Vec<String> {
        self.try_run(who, verb, path, ops).unwrap_or_else(|e| panic!("invoke {path}:{verb} failed: {e:?}\nops:\n{ops}"))
    }
    pub(super) fn try_run(&self, who: &str, verb: &str, path: &str, ops: &str) -> Result<Vec<String>, InvokeError> {
        let out = self.exec.invoke(
            &format!("{path}:{verb}"),
            Some(Self::kind_of(verb)),
            &principal(who),
            ops.as_bytes().to_vec(),
        )?;
        Ok(String::from_utf8_lossy(&out).lines().map(String::from).collect())
    }

    /// Invoke `ops` as `who` on `path`, parked inside the invocation at its `gate` line while `during`
    /// runs. The caller's script must contain `getat <gate> x`. Returns the invocation's result and the
    /// WARN events its commit logged.
    pub(super) async fn held<F, Fut>(
        &self,
        who: &str,
        path: &str,
        ops: &str,
        during: F,
    ) -> (Result<Vec<String>, InvokeError>, Vec<String>)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        self.held_verb(who, "run", path, ops, during).await
    }

    /// [`Self::held`] for the action `verb`.
    pub(super) async fn held_verb<F, Fut>(
        &self,
        who: &str,
        verb: &str,
        path: &str,
        ops: &str,
        during: F,
    ) -> (Result<Vec<String>, InvokeError>, Vec<String>)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let park = self.fault.park_next_get_attrs(&self.gate());
        let exec = self.exec.clone();
        let (route, pr, input) = (format!("{path}:{verb}"), principal(who), ops.as_bytes().to_vec());
        let layer = CaptureLayer::new();
        let l2 = layer.clone();
        let th = std::thread::spawn(move || {
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(l2));
            exec.invoke(&route, Some(VerbKind::Action), &pr, input)
        });
        assert!(
            park.wait_reached(std::time::Duration::from_secs(60)),
            "the verb never reached its gate read: the hold did not fire, so the case would be vacuous"
        );
        during().await;
        park.release();
        let res = th.join().expect("invocation thread");
        let warns = layer
            .events()
            .into_iter()
            .filter(|e| e.level == "WARN")
            .map(|e| e.fields.values().cloned().collect::<Vec<_>>().join(" "))
            .collect();
        (res.map(|o| String::from_utf8_lossy(&o).lines().map(String::from).collect()), warns)
    }

    pub(super) fn gate_line(&self) -> String {
        format!("getat {} x", self.gate())
    }
}

// ---------------------------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------------------------

async fn vr_discovery_advertises_object_remove() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, None).await;
        let req = Request::builder().method("GET").uri("/.well-known/restact").body(Body::empty()).unwrap();
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).expect("discovery json");
        let features: Vec<&str> =
            doc["service"]["features"].as_array().expect("features").iter().filter_map(|v| v.as_str()).collect();
        assert!(features.contains(&"object-remove"), "[{}] features: {features:?}", b.name);
        // The token sits beside its sibling object tokens, not instead of them.
        assert!(features.contains(&"verb-object-query"), "[{}] fixture sanity: {features:?}", b.name);
    }
}

#[test]
fn vr_schema_declares_object_remove() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    let tokens = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
    assert!(tokens.iter().any(|t| t == "object-remove"), "featureToken lacks object-remove");
}

// ---------------------------------------------------------------------------------------------
// D1: the order of checks
// ---------------------------------------------------------------------------------------------

async fn vr_remove_unsets_a_bound_property_and_leaves_the_rest() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("basic");
        fx.seed(&o, json!({"a":"1","b":"2"})).await;
        let out = fx.run("bob", "run", &o, "rm a\nget a\nget b");
        assert_eq!(out, ["ok", "<none>", "2"], "[{n}]");
        assert_eq!(fx.members(&o).await, json!({"b":"2"}), "[{n}] a is gone, b is untouched");
        assert!(!fx.stored(&o).expect("stored").contains_key("a"), "[{n}] no stored member a");
    }
}

/// A removal of a property that is not set succeeds and changes nothing: no stamp, no event, no new ETag.
async fn vr_removing_an_unset_property_succeeds_and_leaves_no_trace() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o, other) = (fx.p("noop"), fx.p("noop-other"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let (before, before_other) = (fx.trace(&o).await, fx.trace(&other).await);
        let out = fx.run("bob", "run", &o, &format!("rm zz\nrmat {other} zz"));
        assert_eq!(out, ["ok", "ok"], "[{n}]");
        assert_eq!(fx.trace(&o).await, before, "[{n}] a no-effect bound removal leaves no stamp, event or ETag change");
        assert_eq!(fx.trace(&other).await, before_other, "[{n}] nor does a no-effect foreign one");
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}]");
    }
}

/// D1 step 1: a verb without the `object` grant gets `forbidden`, as `set` does.
async fn vr_without_the_object_grant_remove_is_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o, other) = (fx.p("nogrant"), fx.p("nogrant-other"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let out = fx.run("bob", "nogrant", &o, &format!("set a 9\nrm a\nrmat {other} a"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] control: set is refused without the grant: {out:?}");
        assert_eq!(code(&out[1]), "forbidden", "[{n}] {out:?}");
        assert_eq!(code(&out[2]), "forbidden", "[{n}] {out:?}");
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}] nothing removed");
        assert_eq!(fx.members(&other).await, json!({"a":"1"}), "[{n}] nothing removed there either");
    }
}

/// D1 step 2: a `function` verb gets `forbidden-side-effect`, and nothing is buffered or written.
async fn vr_a_function_verb_gets_forbidden_side_effect() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o, other) = (fx.p("fn"), fx.p("fn-other"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let before = (fx.trace(&o).await, fx.trace(&other).await);
        let out = fx.run("bob", "frun", &o, &format!("set a 9\nrm a\nrmat {other} a\nget a"));
        assert_eq!(code(&out[0]), "forbidden-side-effect", "[{n}] control: set from a function: {out:?}");
        assert_eq!(code(&out[1]), "forbidden-side-effect", "[{n}] {out:?}");
        assert_eq!(code(&out[2]), "forbidden-side-effect", "[{n}] {out:?}");
        assert_eq!(out[3], "1", "[{n}] nothing was buffered: the function still reads the value");
        assert_eq!((fx.trace(&o).await, fx.trace(&other).await), before, "[{n}] nothing was written");
        assert_eq!(fx.members(&other).await, json!({"a":"1"}), "[{n}]");
    }
}

#[test]
fn vr_discovery_advertises_unsets_unset_object_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_discovery_advertises_object_remove,
        vr_remove_unsets_a_bound_property_and_leaves_the_rest,
        vr_removing_an_unset_property_succeeds_and_leaves_no_trace,
        vr_without_the_object_grant_remove_is_forbidden,
        vr_a_function_verb_gets_forbidden_side_effect,
    );
}

/// D1 step 3: reserved and unaddressable names are refused exactly as `set` and `set-at` refuse them,
/// and no verb removes `$policy`.
async fn vr_reserved_names_and_bad_paths_are_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o, other) = (fx.p("reserved"), fx.p("reserved-other"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let policy_before = fx.stored(&o).expect("stored")["$policy"].clone();
        for name in ["$policy", "$owner", "$anything", "@shared", "@x"] {
            let script = format!("set {name} v\nrm {name}\nsetat {other} {name} v\nrmat {other} {name}");
            let out = fx.run("alice", "run", &o, &script);
            assert_eq!(code(&out[0]), "forbidden", "[{n}] control: set {name}: {out:?}");
            assert_eq!(code(&out[2]), "forbidden", "[{n}] control: setat {name}: {out:?}");
            assert_eq!(code(&out[1]), "forbidden", "[{n}] rm {name}: {out:?}");
            assert_eq!(code(&out[3]), "forbidden", "[{n}] rmat {name}: {out:?}");
        }
        // Dot and empty segments are not addressable (restactd#750): all four are refused by
        // set-at, and rmat must refuse every one the same way.
        for bad in ["", "../x", "//", "a/../b"] {
            let out = fx.run("alice", "run", &o, &format!("setat {bad} a v\nrmat {bad} a"));
            assert!(out[0].starts_with("ERR:"), "[{n}] control: set-at refuses {bad:?}: {out:?}");
            assert_eq!(code(&out[1]), code(&out[0]), "[{n}] rmat {bad:?} is refused as setat is: {out:?}");
        }
        let after = fx.stored(&o).expect("stored");
        assert_eq!(after["$policy"], policy_before, "[{n}] the policy is untouched: verbs are policy-blind");
        assert_eq!(after["$owner"], "alice", "[{n}] owner untouched");
        assert_eq!(fx.members(&other).await, json!({"a":"1"}), "[{n}]");
    }
}

/// D1 step 4: a removal never creates an object; the answer is `not-found`.
async fn vr_remove_on_a_free_path_is_not_found_and_creates_nothing() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (here, there, seed) = (fx.p("free-bound"), fx.p("free-foreign"), fx.p("seeded"));
        fx.seed(&seed, json!({"a":"1"})).await;
        let bound = fx.run("bob", "run", &here, "rm a");
        assert_eq!(code(&bound[0]), "not-found", "[{n}] bound remove with no object: {bound:?}");
        let foreign = fx.run("bob", "run", &seed, &format!("rmat {there} a"));
        assert_eq!(code(&foreign[0]), "not-found", "[{n}] remove-at with no object: {foreign:?}");
        for p in [&here, &there] {
            assert_eq!(fx.get(Some(&fx.bob), p).await.status, StatusCode::NOT_FOUND, "[{n}] {p} was not created");
            assert!(fx.stored(p).is_none(), "[{n}] {p} has no stored record");
        }
    }
}

/// D1 step 4 reads the invocation's view: a `set` earlier in the same invocation makes the object exist
/// for the removal, yet the whole is a no-op that creates no object (D5).
async fn vr_set_then_remove_on_a_fresh_object_creates_nothing() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (fresh, control) = (fx.p("fresh"), fx.p("fresh-control"));
            let out = fx.run("bob", "run", &control, "set a 1");
            assert_eq!(out, ["ok"], "[{n}] control");
            assert_eq!(fx.members(&control).await, json!({"a":"1"}), "[{n}] control: a lone set creates the object");
            let out = fx.run("bob", "run", &fresh, "set a 1\nrm a\nget a");
            assert_eq!(
                out,
                ["ok", "ok", "<none>"],
                "[{n}] the removal sees the buffered set and the read sees it gone"
            );
            assert_eq!(fx.get(Some(&fx.bob), &fresh).await.status, StatusCode::NOT_FOUND, "[{n}] nothing was created");
            assert!(fx.stored(&fresh).is_none(), "[{n}]");
            let t = fx.trace(&fresh).await;
            assert_eq!((t.change_events, t.create_events), (0, 0), "[{n}] no event: {t:?}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// restactd#1487: a `set` then a `remove` at a free path leaves nothing there. The invocation's
// later calls see no object (as if neither call had been made) and the commit creates none, unless
// another buffered write leaves a property or a binary value set at that path.
// ---------------------------------------------------------------------------------------------

/// Bound path: `set n`, `remove n`, then a removal of another name answers `not-found`.
async fn vr1487_a_bound_set_then_remove_leaves_no_object_in_view() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (tomb, untouched) = (fx.p("t1-tomb"), fx.p("t1-untouched"));
            let out = fx.run("bob", "run", &tomb, "set n 1\nrm n\nrm m");
            assert_eq!(&out[..2], ["ok", "ok"], "[{n}] {out:?}");
            assert_eq!(
                code(&out[2]),
                "not-found",
                "[{n}] a path whose only buffered writes cancel holds no object: {out:?}"
            );
            let control = fx.run("bob", "run", &untouched, "rm m");
            assert_eq!(
                code(&control[0]),
                "not-found",
                "[{n}] control: an untouched free path answers not-found: {control:?}"
            );
            for p in [&tomb, &untouched] {
                assert_eq!(fx.get(Some(&fx.bob), p).await.status, StatusCode::NOT_FOUND, "[{n}] {p} was not created");
                assert!(fx.stored(p).is_none(), "[{n}] {p} has no stored record");
            }
        }
    }
}

#[test]
fn vr_reserved_names_free_remove_bound_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_reserved_names_and_bad_paths_are_forbidden,
        vr_remove_on_a_free_path_is_not_found_and_creates_nothing,
        vr_set_then_remove_on_a_fresh_object_creates_nothing,
        vr1487_a_bound_set_then_remove_leaves_no_object_in_view,
    );
}

/// Every buffered property cancelled, in either order of removal: still no object in view, none created.
async fn vr1487_a_bound_set_set_remove_remove_leaves_no_object_in_view_and_creates_none() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let o = fx.p("t2");
            let out = fx.run("bob", "run", &o, "set a 1\nset n 2\nrm n\nrm a\nrm m\nget a");
            assert_eq!(&out[..4], ["ok", "ok", "ok", "ok"], "[{n}] {out:?}");
            assert_eq!(code(&out[4]), "not-found", "[{n}] every buffered property was removed: {out:?}");
            assert_eq!(out[5], "<none>", "[{n}] {out:?}");
            assert_eq!(fx.get(Some(&fx.bob), &o).await.status, StatusCode::NOT_FOUND, "[{n}] nothing was created");
            assert!(fx.stored(&o).is_none(), "[{n}]");
            let t = fx.trace(&o).await;
            assert_eq!((t.change_events, t.create_events), (0, 0), "[{n}] no event: {t:?}");
        }
    }
}

/// Guard: a property that is still set keeps the object in view and the commit creates it.
async fn vr1487_a_bound_object_with_a_property_left_set_stays_in_view_and_is_created() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let o = fx.p("t3");
            let out = fx.run("bob", "run", &o, "set a 1\nset n 2\nrm n\nrm m\nget n\nget a");
            assert_eq!(
                out,
                ["ok", "ok", "ok", "ok", "<none>", "1"],
                "[{n}] a removal of an unset name succeeds while a is set: {out:?}"
            );
            assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}] the commit creates the object holding a");
        }
    }
}

/// A foreign free path under atomic-invocation: the same rule through `set-at` / `remove-at`.
async fn vr1487_atomic_a_foreign_set_at_then_remove_at_leaves_no_object_in_view() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let (home, p, untouched) = (fx.p("t4-home"), fx.p("t4-free"), fx.p("t4-untouched"));
        fx.seed(&home, json!({"k":"0"})).await;
        let out = fx.run("bob", "run", &home, &format!("setat {p} n 1\nrmat {p} n\nrmat {p} m\nrmat {untouched} m"));
        assert_eq!(&out[..2], ["ok", "ok"], "[{n}] {out:?}");
        assert_eq!(code(&out[2]), "not-found", "[{n}] the buffered set and removal cancel: {out:?}");
        assert_eq!(code(&out[3]), "not-found", "[{n}] control: an untouched free path: {out:?}");
        for q in [&p, &untouched] {
            assert_eq!(fx.get(Some(&fx.bob), q).await.status, StatusCode::NOT_FOUND, "[{n}] {q} was not created");
            assert!(fx.stored(q).is_none(), "[{n}] {q}");
        }
    }
}

/// Guard and negative at a foreign path: a property left set keeps it in view and the commit creates it;
/// with every property removed the commit creates none and the last removal is `not-found`.
async fn vr1487_atomic_a_foreign_path_follows_its_remaining_properties() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let (home, kept, gone) = (fx.p("t5-home"), fx.p("t5-kept"), fx.p("t5-gone"));
        fx.seed(&home, json!({"k":"0"})).await;
        let out =
            fx.run("bob", "run", &home, &format!("setat {kept} a 1\nsetat {kept} n 2\nrmat {kept} n\nrmat {kept} m"));
        assert_eq!(
            out,
            ["ok", "ok", "ok", "ok"],
            "[{n}] a is still set, so a removal of an unset name succeeds: {out:?}"
        );
        assert_eq!(fx.members(&kept).await, json!({"a":"1"}), "[{n}] the commit creates the object holding a");
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!("setat {gone} a 1\nsetat {gone} n 2\nrmat {gone} n\nrmat {gone} a\nrmat {gone} m"),
        );
        assert_eq!(&out[..4], ["ok", "ok", "ok", "ok"], "[{n}] {out:?}");
        assert_eq!(code(&out[4]), "not-found", "[{n}] every buffered property was removed: {out:?}");
        assert_eq!(fx.get(Some(&fx.bob), &gone).await.status, StatusCode::NOT_FOUND, "[{n}] the commit creates none");
        assert!(fx.stored(&gone).is_none(), "[{n}]");
    }
}

#[test]
fn vr1487_a_bound_object_foreign_path_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr1487_a_bound_set_set_remove_remove_leaves_no_object_in_view_and_creates_none,
        vr1487_a_bound_object_with_a_property_left_set_stays_in_view_and_is_created,
        vr1487_atomic_a_foreign_set_at_then_remove_at_leaves_no_object_in_view,
        vr1487_atomic_a_foreign_path_follows_its_remaining_properties,
    );
}

/// The per-owner object-count cap counts only paths that commit as an object. Bob's cap is one, so a
/// cancelled path must not use it up.
fn capped_one() -> Arc<dyn Store> {
    Arc::new(crate::store::MemStore::with_object_cap(Some(1)))
}

/// Control for the cap cells: two real creations against a cap of one are refused, so the cells below
/// fail for the miscount and not because the cap is not enforced.
async fn vr1487_cap_control_two_real_creations_exceed_a_cap_of_one() {
    for atomic in [false, true] {
        let n = format!("atomic={atomic}");
        let fx = Fx::new(capped_one(), atomic, None).await;
        let (bound, foreign) = (fx.p("c0-bound"), fx.p("c0-foreign"));
        let out = fx.run("bob", "run", &bound, &format!("set a 1\nsetat {foreign} a 1"));
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        assert_eq!(code(&out[1]), "quota", "[{n}] the second creation is over the cap: {out:?}");
    }
}

/// A bound `set` then `remove` is not a pending create for the foreign write that follows.
async fn vr1487_cap_a_cancelled_bound_path_is_not_a_pending_create() {
    for atomic in [false, true] {
        let n = format!("atomic={atomic}");
        let fx = Fx::new(capped_one(), atomic, None).await;
        let (bound, foreign) = (fx.p("c1-bound"), fx.p("c1-foreign"));
        let out = fx.run("bob", "run", &bound, &format!("set n 1\nrm n\nsetat {foreign} a 1"));
        assert_eq!(&out[..2], ["ok", "ok"], "[{n}] {out:?}");
        assert_eq!(
            out[2], "ok",
            "[{n}] the cancelled bound path creates nothing, so one creation fits the cap: {out:?}"
        );
        assert_eq!(fx.members(&foreign).await, json!({"a":"1"}), "[{n}]");
        assert_eq!(
            fx.get(Some(&fx.bob), &bound).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] the bound path was not created"
        );
    }
}

/// A cancelled foreign path is not a pending create for a later foreign creation.
async fn vr1487_atomic_cap_a_cancelled_foreign_path_is_not_a_pending_create() {
    let fx = Fx::new(capped_one(), true, None).await;
    let (home, p, q) = (fx.p("c2-home"), fx.p("c2-cancelled"), fx.p("c2-real"));
    let out = fx.run("bob", "run", &home, &format!("setat {p} n 1\nrmat {p} n\nsetat {q} a 1"));
    assert_eq!(&out[..2], ["ok", "ok"], "{out:?}");
    assert_eq!(out[2], "ok", "a later foreign creation fits the cap: {out:?}");
    assert_eq!(fx.members(&q).await, json!({"a":"1"}));
    assert_eq!(fx.get(Some(&fx.bob), &p).await.status, StatusCode::NOT_FOUND, "the cancelled path was not created");
}

/// The same cancelled foreign path, then the bound creation.
async fn vr1487_atomic_cap_a_cancelled_foreign_path_does_not_block_the_bound_creation() {
    let fx = Fx::new(capped_one(), true, None).await;
    let (bound, p) = (fx.p("c3-bound"), fx.p("c3-cancelled"));
    let out = fx.run("bob", "run", &bound, &format!("setat {p} n 1\nrmat {p} n\nset a 1"));
    assert_eq!(&out[..2], ["ok", "ok"], "{out:?}");
    assert_eq!(out[2], "ok", "the bound creation fits the cap: {out:?}");
    assert_eq!(fx.members(&bound).await, json!({"a":"1"}));
}

#[test]
fn vr1487_cap_control_cancelled_foreign_path_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr1487_cap_control_two_real_creations_exceed_a_cap_of_one,
        vr1487_cap_a_cancelled_bound_path_is_not_a_pending_create,
        vr1487_atomic_cap_a_cancelled_foreign_path_is_not_a_pending_create,
        vr1487_atomic_cap_a_cancelled_foreign_path_does_not_block_the_bound_creation,
    );
}

/// Guard: after a cancelled `set`/`remove`, the invocation's other reads answer as at an untouched free
/// path. The foreign half is atomic-invocation only: at `conditional` a `set-at` commits at the call, so
/// there is no buffered path to cancel.
async fn vr1487_reads_after_a_cancelled_set_and_remove_match_an_untouched_free_path() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (tomb, untouched, home) = (fx.p("t7-tomb"), fx.p("t7-untouched"), fx.p("t7-home"));
            fx.seed(&home, json!({"k":"0"})).await;
            let a = fx.run("bob", "run", &tomb, "set n 1\nrm n\nget n");
            let c = fx.run("bob", "run", &untouched, "get n");
            assert_eq!(&a[..2], ["ok", "ok"], "[{n}] {a:?}");
            assert_eq!(a[2], c[0], "[{n}] get n: {a:?} vs {c:?}");
            if atomic {
                let a = fx.run("bob", "run", &tomb, &format!("setat {home}x n 1\nrmat {home}x n\ngetat {home}x n"));
                let c = fx.run("bob", "run", &untouched, &format!("getat {home}y n"));
                assert_eq!(&a[..2], ["ok", "ok"], "[{n}] {a:?}");
                assert_eq!(a[2], c[0], "[{n}] get-at n: {a:?} vs {c:?}");
            }
        }
    }
}

/// A cancelled path's cached creation admission is forgotten: re-creating it re-runs the owner-count
/// check, so with a cap of one the second real creation is refused at the call, as if the cancelled pair
/// never ran, and the other creation still commits.
async fn vr1487_cap_a_recreated_bound_path_is_counted_again() {
    for atomic in [false, true] {
        let n = format!("atomic={atomic}");
        let fx = Fx::new(capped_one(), atomic, None).await;
        let (bound, foreign) = (fx.p("c4-bound"), fx.p("c4-foreign"));
        let out = fx.run("bob", "run", &bound, &format!("set n 1\nrm n\nsetat {foreign} a 1\nset n 1"));
        assert_eq!(&out[..3], ["ok", "ok", "ok"], "[{n}] {out:?}");
        assert_eq!(code(&out[3]), "quota", "[{n}] the re-creation is the second creation: {out:?}");
        assert_eq!(fx.members(&foreign).await, json!({"a":"1"}), "[{n}] the foreign creation commits");
        assert_eq!(
            fx.get(Some(&fx.bob), &bound).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] the bound path was not created"
        );
    }
}

async fn vr1487_atomic_cap_a_recreated_foreign_path_is_counted_again_after_a_bound_creation() {
    let fx = Fx::new(capped_one(), true, None).await;
    let (bound, p) = (fx.p("c5-bound"), fx.p("c5-cancelled"));
    let out = fx.run("bob", "run", &bound, &format!("setat {p} a 1\nrmat {p} a\nset n 1\nsetat {p} a 1"));
    assert_eq!(&out[..3], ["ok", "ok", "ok"], "{out:?}");
    assert_eq!(code(&out[3]), "quota", "{out:?}");
    assert_eq!(fx.members(&bound).await, json!({"n":"1"}));
    assert_eq!(fx.get(Some(&fx.bob), &p).await.status, StatusCode::NOT_FOUND);
}

async fn vr1487_atomic_cap_a_recreated_foreign_path_is_counted_again_after_another_foreign_creation() {
    let fx = Fx::new(capped_one(), true, None).await;
    let (home, p, q) = (fx.p("c6-home"), fx.p("c6-cancelled"), fx.p("c6-real"));
    let out = fx.run("bob", "run", &home, &format!("setat {p} a 1\nrmat {p} a\nsetat {q} a 1\nsetat {p} a 1"));
    assert_eq!(&out[..3], ["ok", "ok", "ok"], "{out:?}");
    assert_eq!(code(&out[3]), "quota", "{out:?}");
    assert_eq!(fx.members(&q).await, json!({"a":"1"}));
    assert_eq!(fx.get(Some(&fx.bob), &p).await.status, StatusCode::NOT_FOUND);
}

#[test]
fn vr1487_reads_after_recreated_foreign_path_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr1487_reads_after_a_cancelled_set_and_remove_match_an_untouched_free_path,
        vr1487_cap_a_recreated_bound_path_is_counted_again,
        vr1487_atomic_cap_a_recreated_foreign_path_is_counted_again_after_a_bound_creation,
        vr1487_atomic_cap_a_recreated_foreign_path_is_counted_again_after_another_foreign_creation,
    );
}

/// D1 step 4: a bound `remove` of a `shared` name skips the existence check, and clears the verb's
/// shared state, which is keyed on the definition and not on `this`.
async fn vr_bound_remove_of_a_shared_name_clears_the_shared_state() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o1, o2, free) = (fx.p("sh1"), fx.p("sh2"), fx.p("sh-free"));
        fx.seed(&o1, json!({"a":"1"})).await;
        fx.seed(&o2, json!({"a":"1"})).await;
        assert_eq!(fx.run("bob", "run", &o1, "set cnt 5"), ["ok"], "[{n}]");
        assert_eq!(fx.run("bob", "run", &o2, "get cnt"), ["5"], "[{n}] control: the state is shared across instances");
        let out = fx.run("bob", "run", &free, "rm cnt");
        assert_eq!(out, ["ok"], "[{n}] no object is needed for a shared name: {out:?}");
        assert_eq!(
            fx.run("bob", "run", &o1, "get cnt"),
            ["<none>"],
            "[{n}] the shared value is gone for every instance"
        );
        assert_eq!(fx.run("bob", "run", &o2, "get cnt"), ["<none>"], "[{n}]");
        assert_eq!(fx.get(Some(&fx.bob), &free).await.status, StatusCode::NOT_FOUND, "[{n}] and no object was created");
        // Removing a shared name that holds nothing is a no-op success.
        assert_eq!(fx.run("bob", "run", &free, "rm cnt"), ["ok"], "[{n}]");
    }
}

/// D1 step 3 and 5: a foreign `remove-at` refuses a `shared` name, and a shared name's own write ACL
/// decides a bound `remove`.
async fn vr_shared_names_follow_set() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o1, o2) = (fx.p("shf1"), fx.p("shf2"));
        fx.seed(&o1, json!({"a":"1"})).await;
        fx.seed(&o2, json!({"a":"1"})).await;
        assert_eq!(fx.run("bob", "run", &o1, "set cnt 5"), ["ok"], "[{n}]");
        let out = fx.run("bob", "run", &o1, &format!("setat {o2} cnt 6\nrmat {o2} cnt\nget cnt"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] control: foreign set-at of a shared name: {out:?}");
        assert_eq!(code(&out[1]), "forbidden", "[{n}] foreign remove-at of a shared name: {out:?}");
        assert_eq!(out[2], "5", "[{n}] the shared state is untouched");
        // A declared property's write ACL ends the call, so each refusal is a call of its own.
        for op in ["set lockcnt 1", "rm lockcnt"] {
            let out = fx.try_run("bob", "run", &o1, op);
            assert!(matches!(out, Err(InvokeError::Forbidden(_))), "[{n}] the shared name's write ACL, {op}: {out:?}");
        }
    }
}

/// D1 step 5: a reader without write gets `forbidden`; a non-reader gets the answer of a free path.
async fn vr_a_non_reader_gets_the_free_path_answer_and_a_reader_gets_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (home, hidden, readable, free) =
            (fx.p("auth-home"), fx.p("auth-hidden"), fx.p("auth-readable"), fx.p("auth-free"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed_with_policy(&hidden, json!({"a":"1"}), OWNER_ONLY).await;
        fx.seed_with_policy(&readable, json!({"a":"1"}), PUBLIC_READ).await;
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!("rmat {hidden} a\nrmat {free} a\nrmat {readable} a\nsetat {readable} a 9"),
        );
        let blank = |s: &str, p: &str| s.replace(p, "<P>");
        assert_eq!(code(&out[0]), "not-found", "[{n}] a non-reader: {out:?}");
        assert_eq!(
            blank(&out[0], &hidden),
            blank(&out[1], &free),
            "[{n}] the status, code and message of a free path, bar the path itself"
        );
        assert_eq!(code(&out[2]), "forbidden", "[{n}] a reader without write: {out:?}");
        assert_eq!(code(&out[3]), "forbidden", "[{n}] control: set-at refuses the same caller the same way: {out:?}");
        assert_eq!(fx.members(&hidden).await, json!({"a":"1"}), "[{n}] nothing removed");
        assert_eq!(fx.members(&readable).await, json!({"a":"1"}), "[{n}]");
        // Bound: bob has no write on `this`.
        let bound = fx.run("bob", "run", &readable, "rm a\nset a 9");
        assert_eq!(code(&bound[0]), "forbidden", "[{n}] bound, reader without write: {bound:?}");
        assert_eq!(code(&bound[1]), "forbidden", "[{n}] control: {bound:?}");
        let bound = fx.run("bob", "run", &hidden, "rm a");
        assert_eq!(code(&bound[0]), "not-found", "[{n}] bound, non-reader: {bound:?}");
    }
}

/// A non-reader refused a bound removal is not told that the object exists: the refusal of authority at an
/// existing hidden object is the free path's `not-found`, whatever the declared write ACL says.
async fn vr_a_bound_removal_by_a_non_reader_is_the_free_path_answer_for_every_authority_refusal() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (hidden, free) = (fx.p("bnr-hidden"), fx.p("bnr-free"));
            fx.seed_raw_policy(&hidden, json!({"locked":"x","a":"1"}), OWNER_ONLY);
            let at_hidden = fx.run("bob", "run", &hidden, "rm locked\nrm a\nrm cnt");
            let at_free = fx.run("bob", "run", &free, "rm locked\nrm a\nrm cnt");
            let blank = |s: &str, p: &str| s.replace(p, "<P>");
            assert_eq!(
                code(&at_hidden[0]),
                "not-found",
                "[{n}] a declared write ACL refusing a non-reader: {at_hidden:?}"
            );
            assert_eq!(code(&at_hidden[1]), "not-found", "[{n}] an undeclared name: {at_hidden:?}");
            for i in 0..3 {
                assert_eq!(
                    blank(&at_hidden[i], &hidden),
                    blank(&at_free[i], &free),
                    "[{n}] line {i}: status, code and message equal a free path's"
                );
            }
            // The verb's own shared name: the shared ACL decides, the same at both paths, and ends the call.
            let shared_at = |p: &str| match fx.try_run("bob", "run", p, "rm lockcnt") {
                Err(InvokeError::Forbidden(m)) => blank(&m, p),
                other => panic!("[{n}] rm lockcnt: {other:?}"),
            };
            assert_eq!(shared_at(&hidden), shared_at(&free), "[{n}] the shared name's refusal");
            assert_eq!(fx.members(&hidden).await, json!({"locked":"x","a":"1"}), "[{n}] nothing removed");
        }
    }
}

/// An object stored without an owner is hidden like an owned one: a non-reader's bound removal and bound
/// write get the answer they get where nothing is stored, or `not-found` where that write would succeed.
async fn vr_a_bound_write_by_a_non_reader_is_the_free_path_answer_without_an_owner() {
    const ALICE_ONLY: &str = r#"{"read":["sub:alice"],"write":["sub:alice"]}"#;
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (hidden, free) = (fx.p("bno-hidden"), fx.p("bno-free"));
            let row = crate::store::Attrs::from([
                ("locked".to_string(), "x".into()),
                ("a".to_string(), "1".into()),
                ("$policy".to_string(), ALICE_ONLY.into()),
            ]);
            fx.st.store.put_attrs(&hidden, &row).expect("ownerless seed");
            let answer = |p: &str, op: &str| format!("{:?}", fx.try_run("bob", "run", p, op)).replace(p, "<P>");
            for op in ["rm locked", "rm a", "set locked z"] {
                let at_free = answer(&free, op);
                assert!(
                    at_free.contains(if op == "set locked z" { "Forbidden" } else { "not-found" }),
                    "[{n}] {op}: {at_free}"
                );
                assert_eq!(answer(&hidden, op), at_free, "[{n}] {op}: the answer of a free path");
            }
            // A free path admits this write, so a hidden object answers `not-found`.
            assert_eq!(fx.run("bob", "run", &free, "set a 9"), ["ok"], "[{n}] an undeclared name at a free path");
            let refused = fx.run("bob", "run", &hidden, "set a 9");
            assert_eq!(code(&refused[0]), "not-found", "[{n}] an undeclared name: {refused:?}");
            assert_eq!(fx.st.store.get_attrs(&hidden).expect("attrs"), row, "[{n}] nothing changed");
            // Control: the caller the policy names is not refused.
            let alice = fx.run("alice", "run", &hidden, "set a 9\nrm a");
            assert_eq!(alice, ["ok", "ok"], "[{n}] a permitted caller");
        }
    }
}

#[test]
fn vr_bound_remove_names_reader_removal_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_bound_remove_of_a_shared_name_clears_the_shared_state,
        vr_shared_names_follow_set,
        vr_a_non_reader_gets_the_free_path_answer_and_a_reader_gets_forbidden,
        vr_a_bound_removal_by_a_non_reader_is_the_free_path_answer_for_every_authority_refusal,
        vr_a_bound_write_by_a_non_reader_is_the_free_path_answer_without_an_owner,
    );
}

/// Under atomic invocation a foreign `remove-at` runs the creation gate at the call, as `set-at`
/// does: an ownerless legacy object under no governing anchor is refused at the call with the
/// same answer, not accepted and then lost when the commit gate discards the write set.
async fn vr_atomic_remove_at_runs_the_creation_gate_at_the_call_like_set_at() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::governed(b.store.clone(), true).await;
        let (home, legacy) = (fx.p("cg-home"), fx.p("cg-legacy"));
        fx.seed(&home, json!({"k":"0"})).await;
        let mut m = std::collections::BTreeMap::new();
        m.insert("a".to_string(), "1".into());
        fx.st.store.put_attrs(&legacy, &m).expect("ownerless seed");
        let out = fx.run("bob", "run", &home, &format!("setat {legacy} a 9\nrmat {legacy} a"));
        assert_eq!(code(&out[0]), "forbidden", "[{n}] control: set-at is refused by the creation gate: {out:?}");
        assert_eq!(out[0], out[1], "[{n}] remove-at gets the same answer at the call: {out:?}");
        assert_eq!(fx.st.store.get_attrs(&legacy).expect("attrs"), m, "[{n}] nothing removed");
    }
}

/// Authority is decided before `final` and before presence: a caller without authority learns nothing
/// about what is stored.
async fn vr_authority_is_decided_before_final_and_presence() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (home, set_once, unset_once) = (fx.p("pre-home"), fx.p("pre-set"), fx.p("pre-unset"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed_with_policy(&set_once, json!({"once":"v","a":"1"}), PUBLIC_READ).await;
        fx.seed_with_policy(&unset_once, json!({"a":"1"}), PUBLIC_READ).await;
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!("rmat {set_once} once\nrmat {unset_once} once\nrmat {set_once} nosuch\nrmat {unset_once} nosuch"),
        );
        assert!(
            out.iter().all(|l| code(l) == "forbidden"),
            "[{n}] the same authority answer whatever is stored: {out:?}"
        );
        let bound = fx.run("bob", "run", &set_once, "rm once");
        assert_eq!(code(&bound[0]), "forbidden", "[{n}] bound: authority before property-final: {bound:?}");
        assert_eq!(fx.members(&set_once).await["once"], "v", "[{n}]");
    }
}

/// D1 step 5: a declared write ACL refuses a removal as it refuses a set.
async fn vr_a_declared_write_acl_refuses_removal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o, other) = (fx.p("acl"), fx.p("acl-other"));
        fx.seed_raw(&o, json!({"locked":"x","a":"1"}));
        fx.seed_raw(&other, json!({"locked":"x","a":"1"}));
        // The refusal ends the invocation, so each refused write gets its own.
        for ops in ["set locked z".to_string(), "rm locked".to_string(), format!("rmat {other} locked")] {
            fx.refused(&o, &ops, StatusCode::FORBIDDEN, "forbidden").await;
        }
        assert_eq!(fx.run("bob", "run", &o, "rm a"), ["ok"], "[{n}] control: an undeclared member is free to remove");
        assert_eq!(fx.members(&o).await, json!({"locked":"x"}), "[{n}] only the undeclared member went");
        assert_eq!(fx.members(&other).await, json!({"locked":"x","a":"1"}), "[{n}]");
    }
}

/// D1 step 6: a `final` property that is set gives `property-final`; an unset one is a no-op that
/// leaves the write-once slot open.
async fn vr_a_set_final_property_gives_property_final_and_an_unset_one_is_a_no_op() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (set_obj, unset_obj, other) = (fx.p("fin-set"), fx.p("fin-unset"), fx.p("fin-other"));
        fx.seed(&set_obj, json!({"once":"v","k":"old"})).await;
        fx.seed(&unset_obj, json!({"k":"1"})).await;
        fx.seed(&other, json!({"once":"v"})).await;
        let before = fx.trace(&set_obj).await;
        // The refusal ends the invocation, so each refused write gets its own.
        for ops in ["set once w".to_string(), "rm once".to_string(), format!("rmat {other} once")] {
            fx.refused(&set_obj, &ops, StatusCode::CONFLICT, "property-final").await;
        }
        assert_eq!(fx.members(&other).await, json!({"once":"v"}), "[{n}]");
        assert_eq!(fx.members(&set_obj).await, json!({"once":"v","k":"old"}), "[{n}]");
        assert_eq!(fx.trace(&set_obj).await, before, "[{n}] a refused removal leaves no trace");
        assert_eq!(fx.run("bob", "run", &unset_obj, "rm once"), ["ok"], "[{n}] an unset final property: a no-op");
        assert_eq!(fx.run("bob", "run", &unset_obj, "set once first"), ["ok"], "[{n}] the slot is still open");
        assert_eq!(fx.members(&unset_obj).await["once"], "first", "[{n}]");
    }
}

/// D1 steps 5 and 6: authority first, then `final`. A caller who may write the property and may not read the object
/// is told that it is set, by a removal as by a set; one who may neither write nor read gets `not-found`.
async fn vr_a_writer_who_may_not_read_gets_property_final() {
    const DROP_BOX: &str = r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (own, other, unset, closed) =
                (fx.p("wnr-own"), fx.p("wnr-other"), fx.p("wnr-unset"), fx.p("wnr-closed"));
            fx.seed_with_policy(&own, json!({"once":"v","k":"1"}), DROP_BOX).await;
            fx.seed_with_policy(&other, json!({"once":"v"}), DROP_BOX).await;
            fx.seed_with_policy(&unset, json!({"k":"1"}), DROP_BOX).await;
            fx.seed_with_policy(&closed, json!({"once":"v"}), OWNER_ONLY).await;
            for ops in [
                "set once w".to_string(),
                "rm once".to_string(),
                format!("setat {other} once w"),
                format!("rmat {other} once"),
            ] {
                fx.refused(&own, &ops, StatusCode::CONFLICT, "property-final").await;
            }
            assert_eq!(fx.members(&own).await, json!({"once":"v","k":"1"}), "[{n}] nothing written");
            assert_eq!(fx.members(&other).await, json!({"once":"v"}), "[{n}] nothing written");
            for ops in [
                "set once w".to_string(),
                "rm once".to_string(),
                format!("setat {closed} once w"),
                format!("rmat {closed} once"),
            ] {
                let out = fx.run("bob", "run", &closed, &ops);
                assert_eq!(code(&out[0]), "not-found", "[{n}] neither write nor read, {ops}: {out:?}");
            }
            assert_eq!(fx.members(&closed).await, json!({"once":"v"}), "[{n}] nothing written");
            assert_eq!(fx.run("bob", "run", &unset, "rm once\nset once first"), ["ok", "ok"], "[{n}] never written");
            assert_eq!(fx.members(&unset).await, json!({"once":"first","k":"1"}), "[{n}]");
        }
    }
}

#[test]
fn vr_atomic_remove_decided_declared_final_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_atomic_remove_at_runs_the_creation_gate_at_the_call_like_set_at,
        vr_authority_is_decided_before_final_and_presence,
        vr_a_declared_write_acl_refuses_removal,
        vr_a_set_final_property_gives_property_final_and_an_unset_one_is_a_no_op,
        vr_a_writer_who_may_not_read_gets_property_final,
    );
}

// ---------------------------------------------------------------------------------------------
// D5: consistency, default level
// ---------------------------------------------------------------------------------------------

async fn vr_default_level_a_buffered_remove_is_discarded_on_a_trap_and_a_foreign_one_survives() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (home, other, own_alias) = (fx.p("trap-home"), fx.p("trap-other"), fx.p("trap-alias"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&other, json!({"b":"2"})).await;
        fx.seed(&own_alias, json!({"c":"3"})).await;
        let err = fx.try_run("bob", "run", &home, &format!("rm a\nrmat {other} b\nfail"));
        assert!(err.is_err(), "[{n}] the script ends in a trap: {err:?}");
        assert_eq!(fx.members(&home).await, json!({"a":"1"}), "[{n}] the buffered bound remove is discarded");
        assert_eq!(fx.members(&other).await, json!({}), "[{n}] the foreign remove-at already committed and survives");
        // remove-at of the verb's own object is the bound remove: buffered, so discarded on a trap.
        let err = fx.try_run("bob", "run", &own_alias, &format!("rmat {own_alias} c\nfail"));
        assert!(err.is_err(), "[{n}]");
        assert_eq!(
            fx.members(&own_alias).await,
            json!({"c":"3"}),
            "[{n}] remove-at of its own object behaves as remove"
        );
        // Without the trap the same call commits.
        assert_eq!(fx.run("bob", "run", &own_alias, &format!("rmat {own_alias} c")), ["ok"], "[{n}]");
        assert_eq!(fx.members(&own_alias).await, json!({}), "[{n}]");
    }
}

async fn vr_last_call_wins_and_reads_see_the_removal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (home, other) = (fx.p("lw-home"), fx.p("lw-other"));
        fx.seed(&home, json!({"a":"1","b":"2","c":"3"})).await;
        fx.seed(&other, json!({"x":"1"})).await;
        let out = fx.run("bob", "run", &home, "rm a\nget a\nset a 5\nget a\nrm a\nget a\nrm b\nset b 7\nset c 9\nrm c");
        assert_eq!(&out[..6], ["ok", "<none>", "ok", "5", "ok", "<none>"], "[{n}] {out:?}");
        assert_eq!(
            fx.members(&home).await,
            json!({"b":"7"}),
            "[{n}] remove-then-set keeps the set; set-then-remove removes"
        );
        // Foreign: each call lands at once at the default level.
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!(
                "rmat {other} x\ngetat {other} x\nsetat {other} x 3\ngetat {other} x\nrmat {other} x\ngetat {other} x"
            ),
        );
        assert_eq!(out, ["ok", "<none>", "ok", "3", "ok", "<none>"], "[{n}] {out:?}");
        assert_eq!(fx.members(&other).await, json!({}), "[{n}]");
    }
}

/// After a removal an `inherit` property reads as the inherited value, then as its default.
async fn vr_a_removed_inherit_property_reads_as_the_inherited_value_then_the_default() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (parent, child) = (fx.p("inh"), fx.p("inh/kid"));
        fx.seed(&parent, json!({"inh":"pv"})).await;
        fx.seed(&child, json!({"inh":"cv"})).await;
        let out = fx.run("bob", "run", &child, "get inh\nrm inh\nget inh");
        assert_eq!(out, ["cv", "ok", "pv"], "[{n}] the removal exposes the ancestor's value: {out:?}");
        assert!(!fx.stored(&child).expect("stored").contains_key("inh"), "[{n}] and stores none");
        let out = fx.run("bob", "run", &child, &format!("rmat {parent} inh\nget inh"));
        assert_eq!(out, ["ok", "dflt"], "[{n}] with no ancestor value, the default: {out:?}");
    }
}

/// A racing protection change refuses the removal at commit, and nothing of the frame is stored.
async fn vr_default_level_a_racing_final_refuses_the_commit() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let ops = format!("rm once\nset k v\n{}", fx.gate_line());
        // Control: nothing races, so nothing is dropped.
        let ok = fx.p("race-ok");
        fx.seed(&ok, json!({"k":"v0"})).await;
        let (res, warns) = fx.held("bob", &ok, &ops, || async {}).await;
        res.expect("control invocation");
        assert_eq!(fx.members(&ok).await["k"], "v", "[{n}] control: the set committed");
        assert!(warns.iter().all(|w| !w.contains("dropped")), "[{n}] control: no drop warning: {warns:?}");
        // Race: someone else sets the write-once property while the verb is parked.
        let raced = fx.p("race-final");
        fx.seed(&raced, json!({"k":"v0"})).await;
        let alice = fx.alice.clone();
        let (res, warns) = fx
            .held("bob", &raced, &ops, || async {
                fx.must_put(&alice, &raced, &format!(r#"{{"k":"v0","once":"theirs","$policy":{OPEN}}}"#)).await;
            })
            .await;
        assert!(matches!(res, Err(InvokeError::PropertyFinal(_))), "[{n}] the refusal is the answer: {res:?}");
        let m = fx.members(&raced).await;
        assert_eq!(m["once"], "theirs", "[{n}] the refused removal left the other writer's value: {m}");
        assert_eq!(m["k"], "v0", "[{n}] the other name in the same commit did not commit: {m}");
        assert!(warns.iter().all(|w| !w.contains("dropped")), "[{n}] a refusal is not a drop: {warns:?}");
    }
}

#[test]
fn vr_default_level_call_removed_racing_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_default_level_a_buffered_remove_is_discarded_on_a_trap_and_a_foreign_one_survives,
        vr_last_call_wins_and_reads_see_the_removal,
        vr_a_removed_inherit_property_reads_as_the_inherited_value_then_the_default,
        vr_default_level_a_racing_final_refuses_the_commit,
    );
}

/// When every name in a commit is refused, the call fails and nothing is stored, stamped, published or hooked.
async fn vr_a_commit_whose_every_removal_was_refused_leaves_no_trace() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        fx.hooks().await;
        let ops = format!("rm a\n{}", fx.gate_line());
        // Control: the same held run with nothing changed is an effective removal: stamped, published, hooked.
        let ok = fx.p("drop-ok");
        fx.seed(&ok, json!({"a":"1","k":"v0"})).await;
        let before = fx.trace(&ok).await;
        let (res, _) = fx.held("bob", &ok, &ops, || async {}).await;
        res.expect("control");
        let after = fx.trace(&ok).await;
        assert_eq!(after.change_events, before.change_events + 1, "[{n}] control: one change event");
        assert_eq!(after.change_hooks, before.change_hooks + 1, "[{n}] control: one onChange hook");
        assert_eq!(after.updated["subject"], "bob", "[{n}] control: stamped by the remover: {:?}", after.updated);
        // Rule: bob's write grant is withdrawn while the verb runs.
        let gone = fx.p("drop-gone");
        fx.seed(&gone, json!({"a":"1","k":"v0"})).await;
        let alice = fx.alice.clone();
        let before = std::sync::Mutex::new(None);
        let (res, _) = fx
            .held("bob", &gone, &ops, || async {
                fx.must_put(&alice, &gone, &format!(r#"{{"a":"1","k":"v0","$policy":{PUBLIC_READ}}}"#)).await;
                *before.lock().unwrap() = Some(fx.trace(&gone).await);
            })
            .await;
        let refused = crate::http_util::invoke_error_parts(res.expect_err("the refused removal ends the call"));
        assert_eq!((refused.0, refused.1.as_str()), (StatusCode::FORBIDDEN, "forbidden"), "[{n}] {}", refused.2);
        assert_eq!(fx.members(&gone).await, json!({"a":"1","k":"v0"}), "[{n}] nothing was removed");
        assert_eq!(
            Some(fx.trace(&gone).await),
            before.into_inner().unwrap(),
            "[{n}] a refused removal records no stamp, event, hook or ETag change"
        );
    }
}

/// A removal of a property that another writer removed first has no effect at commit: no stamp by the
/// verb, no extra event, no extra hook.
async fn vr_a_removal_that_finds_the_property_already_gone_has_no_effect() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        fx.hooks().await;
        let o = fx.p("gone-first");
        fx.seed(&o, json!({"a":"1","k":"v0"})).await;
        let alice = fx.alice.clone();
        let before = std::sync::Mutex::new(None);
        let (res, _) = fx
            .held("bob", &o, &format!("rm a\n{}", fx.gate_line()), || async {
                let r = fx.put(&alice, &o, r#"{"a":null}"#).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "the competing removal: {}", r.body);
                *before.lock().unwrap() = Some(fx.trace(&o).await);
            })
            .await;
        res.expect("the invocation succeeds");
        let before = before.into_inner().unwrap().expect("the hold ran");
        let after = fx.trace(&o).await;
        assert_eq!(before.updated["subject"], "alice", "[{n}] fixture: alice's removal is the last stamp");
        assert_eq!(after, before, "[{n}] the verb's no-effect removal adds no stamp, event, hook or ETag change");
    }
}

// ---------------------------------------------------------------------------------------------
// D5: atomic-invocation
// ---------------------------------------------------------------------------------------------

async fn vr_atomic_bound_and_foreign_removals_commit_together_or_not_at_all() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let (home, other) = (fx.p("at-home"), fx.p("at-other"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&other, json!({"b":"2"})).await;
        let err = fx.try_run("bob", "run", &home, &format!("rm a\nrmat {other} b\nfail"));
        assert!(err.is_err(), "[{n}] the script ends in a trap");
        assert_eq!(fx.members(&home).await, json!({"a":"1"}), "[{n}] the bound removal is discarded");
        assert_eq!(fx.members(&other).await, json!({"b":"2"}), "[{n}] and so is the foreign one: it was buffered");
        let out = fx.run("bob", "run", &home, &format!("rm a\nrmat {other} b"));
        assert_eq!(out, ["ok", "ok"], "[{n}]");
        assert_eq!(fx.members(&home).await, json!({}), "[{n}] both commit on return");
        assert_eq!(fx.members(&other).await, json!({}), "[{n}]");
    }
}

async fn vr_atomic_get_at_sees_a_buffered_foreign_removal_before_it_commits() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let (home, other) = (fx.p("atr-home"), fx.p("atr-other"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&other, json!({"b":"2","c":"3"})).await;
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!(
                "rmat {other} b\ngetat {other} b\ngetat {other} c\nrmat {other} c\nsetat {other} c 4\ngetat {other} c"
            ),
        );
        assert_eq!(out, ["ok", "<none>", "3", "ok", "ok", "4"], "[{n}] {out:?}");
        assert_eq!(fx.members(&other).await, json!({"c":"4"}), "[{n}] remove-then-set keeps the set");
    }
}

#[test]
fn vr_a_commit_removal_bound_sees_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_a_commit_whose_every_removal_was_refused_leaves_no_trace,
        vr_a_removal_that_finds_the_property_already_gone_has_no_effect,
        vr_atomic_bound_and_foreign_removals_commit_together_or_not_at_all,
        vr_atomic_get_at_sees_a_buffered_foreign_removal_before_it_commits,
    );
}

/// A foreign removal counts toward the 32-path cap with a foreign set, once per path.
async fn vr_atomic_removals_count_toward_the_32_path_cap() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let home = fx.p("cap-home");
        fx.seed(&home, json!({"a":"1"})).await;
        for i in 0..34 {
            fx.seed(&fx.p(&format!("cap{i}")), json!({"a":"1"})).await;
        }
        let mut ops = Vec::new();
        for i in 0..16 {
            ops.push(format!("setat {} a 2", fx.p(&format!("cap{i}"))));
        }
        for i in 16..32 {
            ops.push(format!("rmat {} a", fx.p(&format!("cap{i}"))));
        }
        ops.push(format!("rmat {} a", fx.p("cap0"))); // a path already in the buffer: not a new one
        ops.push(format!("rmat {} a", fx.p("cap32"))); // the 33rd distinct path
        ops.push(format!("setat {} a 2", fx.p("cap33"))); // and a set is just as capped
        let out = fx.run("bob", "run", &home, &ops.join("\n"));
        assert!(out[..32].iter().all(|l| l == "ok"), "[{n}] the first 32 distinct paths are accepted: {out:?}");
        assert_eq!(out[32], "ok", "[{n}] a path already buffered does not count again");
        assert_eq!(code(&out[33]), "object-too-large", "[{n}] the 33rd distinct path is refused: {}", out[33]);
        assert_eq!(
            code(&out[34]),
            "object-too-large",
            "[{n}] control: a set-at is refused by the same cap: {}",
            out[34]
        );
    }
}

/// The 33-path cap is the same kind of limit as the per-object cap, so it carries the same
/// code, `object-too-large`, and the 413 that goes with it.
async fn vr_atomic_path_cap_refusal_is_object_too_large() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let home = fx.p("cap2-home");
        fx.seed(&home, json!({"a":"1"})).await;
        for i in 0..33 {
            fx.seed(&fx.p(&format!("cp{i}")), json!({"a":"1"})).await;
        }
        let ops: Vec<String> = (0..33).map(|i| format!("setat {} a 2", fx.p(&format!("cp{i}")))).collect();
        let out = fx.run("bob", "run", &home, &ops.join("\n"));
        assert!(out[..32].iter().all(|l| l == "ok"), "[{n}] the first 32 distinct paths are accepted: {out:?}");
        assert_eq!(code(&out[32]), "object-too-large", "[{n}] the 33rd distinct path is refused: {}", out[32]);
    }
}

/// A removal the commit refuses discards the whole write set, as a refused `set-at` does.
async fn vr_atomic_a_removal_refused_at_commit_discards_everything() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let ops = |other: &str| format!("set k v\nrmat {other} a\n{}", fx.gate_line());
        // Control: nothing races, so both commit.
        let (ok_home, ok_other) = (fx.p("ac-ok"), fx.p("ac-ok-other"));
        fx.seed(&ok_home, json!({"k":"v0"})).await;
        fx.seed(&ok_other, json!({"a":"1"})).await;
        let (res, _) = fx.held("bob", &ok_home, &ops(&ok_other), || async {}).await;
        res.expect("control");
        assert_eq!(fx.members(&ok_home).await["k"], "v", "[{n}] control: the bound set committed");
        assert_eq!(fx.members(&ok_other).await, json!({}), "[{n}] control: the foreign removal committed");
        // Rule: bob's write grant on the foreign object is withdrawn while the verb runs.
        let (home, other) = (fx.p("ac-home"), fx.p("ac-other"));
        fx.seed(&home, json!({"k":"v0"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let alice = fx.alice.clone();
        let (res, _) = fx
            .held("bob", &home, &ops(&other), || async {
                fx.must_put(&alice, &other, &format!(r#"{{"a":"1","$policy":{PUBLIC_READ}}}"#)).await;
            })
            .await;
        let _ = res;
        assert_eq!(fx.members(&other).await, json!({"a":"1"}), "[{n}] the refused removal did not apply");
        assert_eq!(fx.members(&home).await["k"], "v0", "[{n}] and the bound set committed nothing either");
    }
}

/// An object deleted while the verb ran is not a refusal: its removals simply have no effect.
async fn vr_atomic_an_object_deleted_meanwhile_is_not_a_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let (home, other) = (fx.p("del-home"), fx.p("del-other"));
        fx.seed(&home, json!({"a":"1","k":"v0"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let alice = fx.alice.clone();
        let (res, _) = fx
            .held("bob", &home, &format!("rm a\nrmat {other} a\n{}", fx.gate_line()), || async {
                let r = fx.call("DELETE", &other, Some(&alice), None, "").await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "the competing delete: {}", r.body);
            })
            .await;
        res.expect("the invocation succeeds: a deleted target is not a refusal");
        assert_eq!(fx.members(&home).await, json!({"k":"v0"}), "[{n}] the rest of the write set committed");
        assert_eq!(
            fx.get(Some(&fx.bob), &other).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] and the removal did not resurrect the object"
        );
    }
}

#[test]
fn vr_atomic_removals_path_removal_object_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_atomic_removals_count_toward_the_32_path_cap,
        vr_atomic_path_cap_refusal_is_object_too_large,
        vr_atomic_a_removal_refused_at_commit_discards_everything,
        vr_atomic_an_object_deleted_meanwhile_is_not_a_refusal,
    );
}

// ---------------------------------------------------------------------------------------------
// D5: shape and query
// ---------------------------------------------------------------------------------------------

async fn vr_query_reads_committed_state_so_a_buffered_removal_and_a_buffered_set_are_both_invisible() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let o = fx.p("q-obj");
            let dir = fx.p("");
            fx.seed(&o, json!({"a":"1","b":"2"})).await;
            let out = fx.run("bob", "run", &o, &format!("query {dir}\nset c 3\nrm a\nquery {dir}"));
            assert_eq!(out[0], format!("{o}=a,b"), "[{n}] control: the row before the writes: {out:?}");
            assert_eq!(
                out[3],
                format!("{o}=a,b"),
                "[{n}] a buffered set and a buffered removal are both invisible to query: {out:?}"
            );
            assert_eq!(fx.members(&o).await, json!({"b":"2","c":"3"}), "[{n}] and both commit with the invocation");
            let out = fx.run("bob", "run", &o, &format!("query {dir}"));
            assert_eq!(
                out[0],
                format!("{o}=b,c"),
                "[{n}] a later invocation's query sees the committed state: {out:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// D6: hooks, events and provenance
// ---------------------------------------------------------------------------------------------

async fn vr_an_effective_removal_fires_on_change_only_stamps_and_moves_the_etag() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        fx.hooks().await;
        let (o, other) = (fx.p("d6"), fx.p("d6-other"));
        fx.seed(&o, json!({"a":"1","b":"2"})).await;
        fx.seed(&other, json!({"a":"1"})).await;
        let (before, before_other) = (fx.trace(&o).await, fx.trace(&other).await);
        assert_eq!(fx.run("bob", "run", &o, &format!("rm a\nrmat {other} a")), ["ok", "ok"], "[{n}]");
        let (after, after_other) = (fx.trace(&o).await, fx.trace(&other).await);
        for (label, b4, af) in [("bound", &before, &after), ("foreign", &before_other, &after_other)] {
            assert_eq!(af.change_events, b4.change_events + 1, "[{n}] {label}: one change event");
            assert_eq!(af.change_hooks, b4.change_hooks + 1, "[{n}] {label}: one onChange hook");
            assert_eq!(af.create_events, b4.create_events, "[{n}] {label}: never onCreate");
            assert_eq!(af.create_hooks, b4.create_hooks, "[{n}] {label}: never an onCreate hook");
            assert_eq!(af.updated["subject"], "bob", "[{n}] {label}: stamped with the remover: {:?}", af.updated);
            assert_ne!(af.etag, b4.etag, "[{n}] {label}: the ETag moves");
        }
        // The event carries no property name.
        let (replay, _rx) = fx.exec.event_bus().subscribe(&o, 0);
        let last = replay
            .iter()
            .filter_map(|e| serde_json::from_str::<Value>(&e.data).ok())
            .rfind(|p| p["event"] == "onChange")
            .expect("a change event");
        assert!(!last.to_string().contains("\"a\""), "[{n}] a change event names no property: {last}");
    }
}

async fn vr_a_set_plus_a_removal_is_one_stamp_one_event_one_hook() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        fx.hooks().await;
        let o = fx.p("d6-mixed");
        fx.seed(&o, json!({"a":"1","b":"2"})).await;
        let before = fx.trace(&o).await;
        assert_eq!(fx.run("bob", "run", &o, "set b 9\nrm a"), ["ok", "ok"], "[{n}]");
        let after = fx.trace(&o).await;
        assert_eq!(after.change_events, before.change_events + 1, "[{n}] one event");
        assert_eq!(after.change_hooks, before.change_hooks + 1, "[{n}] one hook");
        assert_eq!(fx.members(&o).await, json!({"b":"9"}), "[{n}]");
    }
}

/// A verb-tier removal that changes nothing records nothing at all (unlike the data plane, where a PUT is recorded).
async fn vr_a_removal_with_no_effect_fires_no_hook_and_publishes_nothing() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        fx.hooks().await;
        let o = fx.p("d6-noop");
        fx.seed(&o, json!({"a":"1"})).await;
        let before = fx.trace(&o).await;
        assert_eq!(fx.run("bob", "run", &o, "rm nope"), ["ok"], "[{n}]");
        assert_eq!(fx.trace(&o).await, before, "[{n}]");
    }
}

#[test]
fn vr_query_reads_effective_plus_removal_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_query_reads_committed_state_so_a_buffered_removal_and_a_buffered_set_are_both_invisible,
        vr_an_effective_removal_fires_on_change_only_stamps_and_moves_the_etag,
        vr_a_set_plus_a_removal_is_one_stamp_one_event_one_hook,
        vr_a_removal_with_no_effect_fires_no_hook_and_publishes_nothing,
    );
}

/// Removing the last data member leaves the object, and it is listed only to its owner.
async fn vr_removing_the_last_member_keeps_the_object_and_lists_it_only_to_its_owner() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o, probe, dir) = (fx.p("last"), fx.p("zprobe"), fx.p(""));
        fx.seed(&o, json!({"only":"1"})).await;
        fx.seed(&probe, json!({"p":"1"})).await;
        let row = format!("{o}=only");
        let listed = fx.run("bob", "run", &probe, &format!("query {dir}"));
        assert!(listed[0].contains(&row), "[{n}] control: bob lists it while it has a member: {listed:?}");
        assert_eq!(fx.run("bob", "run", &o, "rm only"), ["ok"], "[{n}]");
        let g = fx.get(Some(&fx.alice), &o).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}] the object still exists: {}", g.body);
        assert_eq!(fx.stored(&o).expect("stored")["$owner"], "alice", "[{n}] with its owner");
        assert_eq!(fx.prov(&o).await["updated"]["subject"], "bob", "[{n}] and its provenance");
        let as_bob = fx.run("bob", "run", &probe, &format!("query {dir}"));
        assert_eq!(
            as_bob,
            [format!("{probe}=p")],
            "[{n}] with no readable member, another caller does not list it (only the probe row): {as_bob:?}"
        );
        let as_alice = fx.run("alice", "run", &probe, &format!("query {dir}"));
        assert_eq!(as_alice, [format!("{o}=;{probe}=p")], "[{n}] its owner still does: {as_alice:?}");
        fx.must_put(&fx.alice, &o, r#"{"only":"2"}"#).await;
        assert_eq!(fx.members(&o).await["only"], "2", "[{n}] and it can be set again");
    }
}

// ---------------------------------------------------------------------------------------------
// Persistence and cross-state visibility
// ---------------------------------------------------------------------------------------------

async fn vr_a_removal_is_seen_by_a_second_state_on_the_same_store() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("two-states");
        fx.seed(&o, json!({"a":"1","b":"2"})).await;
        let second = Fx::sharing_root(b.store.clone(), &fx).await;
        assert_eq!(fx.run("bob", "run", &o, "rm a"), ["ok"], "[{n}]");
        assert_eq!(
            second.members(&o).await,
            json!({"b":"2"}),
            "[{n}] another state (another node, on PostgreSQL) reads the removal"
        );
        let out = second.run("bob", "run", &o, "get a\nget b");
        assert_eq!(out, ["<none>", "2"], "[{n}] and a verb there reads it too");
    }
}

async fn vr_a_removal_survives_a_restart_on_the_filesystem_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let o;
    {
        let fx = Fx::new(Arc::new(FsStore::open(dir.path()).expect("open")), false, None).await;
        o = fx.p("restart");
        fx.seed(&o, json!({"a":"1","b":"2"})).await;
        assert_eq!(fx.run("bob", "run", &o, "rm a"), ["ok"]);
        assert_eq!(fx.members(&o).await, json!({"b":"2"}), "control: removed before the restart");
    }
    let fx = Fx::new(Arc::new(FsStore::open(dir.path()).expect("reopen")), false, None).await;
    assert_eq!(fx.members(&o).await, json!({"b":"2"}), "the removal is on disk");
    assert!(!fx.stored(&o).expect("stored").contains_key("a"), "no stored member a after the restart");
}

// ---------------------------------------------------------------------------------------------
// The WIT surface: a wasm component importing `remove` and `remove-at`
// ---------------------------------------------------------------------------------------------

impl Fx {
    /// Deploy the probe component as `<root>/{id}:<verb>` (kind `action` or `function`) and declare
    /// `props` on it. Bob deploys, so the verb runs as its caller.
    pub(super) async fn deploy_probe(&self, wasm: &[u8], verb: &str, kind: &str, props: Option<&str>) {
        self.deploy_probe_on("{id}", wasm, verb, kind, props).await;
    }
    /// The same, on the route pattern `<root>/<pattern>` (`{id}` or `{p}/{c}`).
    async fn deploy_probe_on(&self, pattern: &str, wasm: &[u8], verb: &str, kind: &str, props: Option<&str>) {
        let q = format!("verb={}/{pattern}:{verb}&kind={kind}&exec=public&object=allow&wall_ms=30000", self.root);
        let req = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?{q}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.alice))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(wasm.to_vec()))
            .unwrap();
        let resp = crate::grants::test_router(&self.st).oneshot(req).await.expect("response");
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "the probe imports object.remove and object.remove-at: the host must link it: {}",
            String::from_utf8_lossy(&body)
        );
        if let Some(p) = props {
            let r = self.put(&self.alice, &format!("{}/{pattern}:{verb}/props", self.root), p).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "declare props: {}", r.body);
        }
    }
    /// Invoke a deployed probe through the executor as `who`.
    pub(super) fn probe(
        &self,
        who: &str,
        verb: &str,
        kind: VerbKind,
        path: &str,
        ops: &str,
    ) -> Result<Vec<String>, InvokeError> {
        let out = self.exec.invoke(&format!("{path}:{verb}"), Some(kind), &principal(who), ops.as_bytes().to_vec())?;
        Ok(String::from_utf8_lossy(&out).lines().map(String::from).collect())
    }
}

const PROBE_PROPS: &str = r#"{"dataProperties":[{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}},{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}}]}"#;
const PROBE_CHILD_PROPS: &str = r#"{"dataProperties":[{"name":"inh","inherit":true,"default":"dflt","acl":{"read":["public"],"write":["public"]}}]}"#;

/// A guest component links against the new imports and removes a property of its bound object
/// and of another object, seeing the refusals the WIT contract names.
async fn vrw_a_wasm_verb_removes_through_the_wit_imports() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::for_probe(b.store.clone(), false).await;
        fx.deploy_probe(&wasm, "wrun", "action", Some(PROBE_PROPS)).await;
        let (o, other, free) = (fx.p("w1"), fx.p("w1-other"), fx.p("w1-free"));
        fx.seed_raw(&o, json!({"a":"1","b":"2","once":"v","locked":"x"}));
        fx.seed(&other, json!({"a":"1"})).await;
        let out = fx
            .probe(
                "bob",
                "wrun",
                VerbKind::Action,
                &o,
                &format!("rm a\nget a\nrmat {other} a\nrmat {free} a\nrm $policy\nrm nosuch"),
            )
            .expect("invoke");
        assert_eq!(&out[..2], ["ok", "<none>"], "[{n}] {out:?}");
        assert_eq!(out[2], "ok", "[{n}] {out:?}");
        assert_eq!(code(&out[3]), "not-found", "[{n}] {out:?}");
        assert_eq!(code(&out[4]), "forbidden", "[{n}] {out:?}");
        assert_eq!(out[5], "ok", "[{n}] {out:?}");
        // A declared `final` or `acl` refusal ends the invocation.
        for (ops, want) in [("rm once", "property-final"), ("rm locked", "forbidden")] {
            let got = fx.probe("bob", "wrun", VerbKind::Action, &o, ops);
            let ended = match &got {
                Err(InvokeError::PropertyFinal(_)) => want == "property-final",
                Err(InvokeError::Forbidden(_)) => want == "forbidden",
                _ => false,
            };
            assert!(ended, "[{n}] {ops} ends the call: {got:?}");
        }
        assert_eq!(fx.members(&o).await, json!({"b":"2","once":"v","locked":"x"}), "[{n}]");
        assert_eq!(fx.members(&other).await, json!({}), "[{n}]");
    }
}

#[test]
fn vr_removing_last_removal_survives_wasm_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr_removing_the_last_member_keeps_the_object_and_lists_it_only_to_its_owner,
        vr_a_removal_is_seen_by_a_second_state_on_the_same_store,
        vr_a_removal_survives_a_restart_on_the_filesystem_store,
        vrw_a_wasm_verb_removes_through_the_wit_imports,
    );
}

async fn vrw_a_wasm_function_verb_is_refused_and_a_non_reader_gets_the_free_path_answer() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::for_probe(b.store.clone(), false).await;
        fx.deploy_probe(&wasm, "wfn", "function", None).await;
        fx.deploy_probe(&wasm, "wrun", "action", None).await;
        let (o, hidden, free) = (fx.p("w2"), fx.p("w2-hidden"), fx.p("w2-free"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed_with_policy(&hidden, json!({"a":"1"}), OWNER_ONLY).await;
        let out = fx
            .probe("bob", "wfn", VerbKind::Function, &o, &format!("set a 2\nrm a\nrmat {o} a\nget a"))
            .expect("invoke");
        assert_eq!(code(&out[0]), "forbidden-side-effect", "[{n}] control: {out:?}");
        assert_eq!(code(&out[1]), "forbidden-side-effect", "[{n}] {out:?}");
        assert_eq!(code(&out[2]), "forbidden-side-effect", "[{n}] {out:?}");
        assert_eq!(out[3], "1", "[{n}] nothing was buffered");
        let out =
            fx.probe("bob", "wrun", VerbKind::Action, &o, &format!("rmat {hidden} a\nrmat {free} a")).expect("invoke");
        assert_eq!(code(&out[0]), "not-found", "[{n}] {out:?}");
        assert_eq!(out[0].replace(&hidden, "<P>"), out[1].replace(&free, "<P>"), "[{n}] the free-path answer");
        assert_eq!(fx.members(&hidden).await, json!({"a":"1"}), "[{n}]");
    }
}

async fn vrw_a_wasm_verb_commits_and_discards_removals_per_level() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::for_probe(b.store.clone(), atomic).await;
            fx.deploy_probe(&wasm, "wrun", "action", None).await;
            let (home, other) = (fx.p("w3"), fx.p("w3-other"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed(&other, json!({"b":"2"})).await;
            let err = fx.probe("bob", "wrun", VerbKind::Action, &home, &format!("rm a\nrmat {other} b\nfail"));
            assert!(err.is_err(), "[{n}] the component ends in an error");
            assert_eq!(fx.members(&home).await, json!({"a":"1"}), "[{n}] the bound removal is discarded");
            let expect_other = if atomic { json!({"b":"2"}) } else { json!({}) };
            assert_eq!(
                fx.members(&other).await,
                expect_other,
                "[{n}] the foreign removal survives at the default level and is discarded under atomic-invocation"
            );
        }
    }
}

/// `set-at-if` compares `expected` with what `get-at` returns when the call holds no writes, so after a committed
/// removal `expected = none` succeeds and an `expected` holding the removed value is a precondition failure.
async fn vrw_set_at_if_compares_against_the_state_after_a_removal() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::for_probe(b.store.clone(), false).await;
        fx.deploy_probe(&wasm, "wrun", "action", Some(PROBE_PROPS)).await;
        let (home, o, parent, child) = (fx.p("w4"), fx.p("w4-target"), fx.p("w4p"), fx.p("w4p/kid"));
        fx.seed(&home, json!({"x":"1"})).await;
        fx.seed(&o, json!({"a":"old"})).await;
        let out = fx
            .probe(
                "bob",
                "wrun",
                VerbKind::Action,
                &home,
                &format!("rmat {o} a\nsetatif {o} a stale old\nsetatif {o} a fresh -\nsetatif {o} a again -"),
            )
            .expect("invoke");
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        assert_eq!(code(&out[1]), "precondition-failed", "[{n}] the removed value no longer matches: {out:?}");
        assert_eq!(out[2], "ok", "[{n}] expected = none succeeds after a removal: {out:?}");
        assert_eq!(code(&out[3]), "precondition-failed", "[{n}] and only once: {out:?}");
        assert_eq!(fx.members(&o).await, json!({"a":"fresh"}), "[{n}]");
        // An inherit property reads as the inherited value, so `expected = none` no longer matches.
        fx.seed(&parent, json!({"inh":"pv"})).await;
        fx.seed(&child, json!({"inh":"cv"})).await;
        fx.deploy_probe_on("{p}/{c}", &wasm, "wkid", "action", Some(PROBE_CHILD_PROPS)).await;
        let out = fx.probe("bob", "wkid", VerbKind::Action, &child, "rm inh").expect("invoke");
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        // A later invocation sees the committed removal.
        let out = fx
            .probe(
                "bob",
                "wkid",
                VerbKind::Action,
                &child,
                &format!("getat {child} inh\nsetatif {child} inh n -\nsetatif {child} inh n pv"),
            )
            .expect("invoke");
        assert_eq!(out[0], "pv", "[{n}] control: get-at reads the inherited value after the removal: {out:?}");
        assert_eq!(code(&out[1]), "precondition-failed", "[{n}] none does not match an inherited value: {out:?}");
        assert_eq!(out[2], "ok", "[{n}] the inherited value does: {out:?}");
    }
}

async fn vrw_shape_reads_committed_state_so_a_buffered_removal_and_a_buffered_set_are_both_invisible() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::for_probe(b.store.clone(), false).await;
        fx.deploy_probe(&wasm, "wrun", "action", None).await;
        let o = fx.p("w5");
        fx.seed(&o, json!({"a":"1","b":"2"})).await;
        let out = fx.probe("bob", "wrun", VerbKind::Action, &o, "shape\nset c 3\nrm a\nshape").expect("invoke");
        assert!(out[0].contains('a') && out[0].contains('b'), "[{n}] control: {out:?}");
        assert_eq!(out[0], out[3], "[{n}] shape is unchanged by a buffered set and a buffered removal: {out:?}");
        assert!(!out[3].contains('c'), "[{n}] the buffered set is invisible: {out:?}");
    }
}

#[test]
fn vrw_a_wasm_verb_compares_reads_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vrw_a_wasm_function_verb_is_refused_and_a_non_reader_gets_the_free_path_answer,
        vrw_a_wasm_verb_commits_and_discards_removals_per_level,
        vrw_set_at_if_compares_against_the_state_after_a_removal,
        vrw_shape_reads_committed_state_so_a_buffered_removal_and_a_buffered_set_are_both_invisible,
    );
}

// ---- restact#784: the shared write core refuses a verb's removal of a reserved name ----
//
// The capability layer (`remove`, `remove-at`, `buffer_foreign_remove`, `object_remove_at`) refuses a
// reserved name first. The write core must refuse it too, so that losing the capability check cannot let a
// verb remove a `$policy` the invoking caller could already rewrite (ADR-0127 D4 is the DATA plane's
// `"$policy": null`). The write core is shared by both executor backends and a black-box suite cannot reach
// it past the capability check, so these are unit tests that call it directly, over every store backend.

fn removing(name: &str) -> std::collections::BTreeSet<String> {
    std::iter::once(name.to_string()).collect()
}

/// The write core, called as the verb tier calls it (`never_creates = true`).
fn core_verb_remove(fx: &Fx, who: &str, path: &str, name: &str) -> Result<bool, InvokeError> {
    fx.exec.ctx().write_object_props_as(
        path,
        &principal(who),
        std::collections::BTreeMap::new(),
        &removing(name),
        true,
        None,
        crate::ancestry_guard::CreateOrigin::VerbFrame,
        0,
    )
}

fn assert_reserved_namespace_refusal(r: Result<bool, InvokeError>, name: &str, ctx: &str) {
    match r {
        Err(InvokeError::Forbidden(m)) => {
            assert_eq!(m, format!("'{name}' is in a reserved namespace"), "{ctx}: the capability check's message")
        }
        other => panic!("{ctx}: expected Forbidden(\"'{name}' is in a reserved namespace\"), got {other:?}"),
    }
}

/// A verb removal of `$policy` / `$owner` is refused by the core, the object is untouched, and an absent
/// object answers the same (the refusal precedes any store read).
async fn vr784_core_refuses_a_verb_removal_of_policy_and_owner() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (o, absent) = (fx.p("c784"), fx.p("c784-absent"));
        fx.seed(&o, json!({"a":"1"})).await;
        let before = fx.stored(&o).expect("stored");
        assert!(before.contains_key("$policy"), "[{n}] control: a policy is stored");
        for name in ["$policy", "$owner"] {
            // alice owns the object, so she could remove its `$policy` through the data plane; `$owner` is refused the same.
            assert_reserved_namespace_refusal(
                core_verb_remove(&fx, "alice", &o, name),
                name,
                &format!("[{n}] existing, {name}"),
            );
            assert_reserved_namespace_refusal(
                core_verb_remove(&fx, "alice", &absent, name),
                name,
                &format!("[{n}] absent, {name}"),
            );
        }
        assert_eq!(fx.stored(&o).expect("stored"), before, "[{n}] the object is untouched");
        assert!(fx.stored(&absent).is_none(), "[{n}] nothing was created");
    }
}

/// Every other `$`- or `@`-prefixed name is refused the same way.
async fn vr784_core_refuses_a_verb_removal_of_any_reserved_prefix() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("c784p");
        fx.seed(&o, json!({"a":"1"})).await;
        let before = fx.stored(&o).expect("stored");
        for name in ["$anything", "@x", "@shared", "$blob"] {
            assert_reserved_namespace_refusal(core_verb_remove(&fx, "alice", &o, name), name, &format!("[{n}] {name}"));
        }
        assert_eq!(fx.stored(&o).expect("stored"), before, "[{n}] the object is untouched");
    }
}

/// Control: an ordinary name is removed by the same entry, so the refusal is by name, not by entry.
async fn vr784_core_still_removes_an_ordinary_name_for_a_verb() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("c784o");
        fx.seed(&o, json!({"a":"1","b":"2"})).await;
        core_verb_remove(&fx, "alice", &o, "a").unwrap_or_else(|e| panic!("[{n}] {e:?}"));
        assert_eq!(fx.members(&o).await, json!({"b":"2"}), "[{n}]");
    }
}

/// The data plane's `"$policy": null` (`never_creates = false`) still removes the policy.
async fn vr784_data_plane_policy_null_still_removes_the_policy() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("c784d");
        fx.seed(&o, json!({"a":"1"})).await;
        assert!(fx.stored(&o).expect("stored").contains_key("$policy"), "[{n}] control: a policy is stored");
        fx.exec
            .ctx()
            .write_object_props_as(
                &o,
                &principal("alice"),
                std::collections::BTreeMap::new(),
                &removing("$policy"),
                false,
                None,
                crate::ancestry_guard::CreateOrigin::REQUEST,
                0,
            )
            .unwrap_or_else(|e| panic!("[{n}] {e:?}"));
        assert!(!fx.stored(&o).expect("stored").contains_key("$policy"), "[{n}] the policy is removed");
        // And over HTTP, the same removal.
        let o2 = fx.p("c784d2");
        fx.seed(&o2, json!({"a":"1"})).await;
        let r = fx.put(&fx.alice, &o2, r#"{"$policy":null}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        assert!(!fx.stored(&o2).expect("stored").contains_key("$policy"), "[{n}] PUT null removes the policy");
    }
}

#[test]
fn vr784_core_refuses_verb_still_plane_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vr784_core_refuses_a_verb_removal_of_policy_and_owner,
        vr784_core_refuses_a_verb_removal_of_any_reserved_prefix,
        vr784_core_still_removes_an_ordinary_name_for_a_verb,
        vr784_data_plane_policy_null_still_removes_the_policy,
    );
}

// ---------------------------------------------------------------------------------------------
// #955: the object-data snapshot takes the bound instance key and the `@shared` lock of its definition.
// The coordinator maps keys onto a fixed array of non-reentrant stripe locks, so two keys on one
// stripe must be taken once, and two stripes must be taken in the order `with_locks` uses.
// ---------------------------------------------------------------------------------------------

mod snapshot_stripes_955 {
    use super::*;
    use crate::coordinator::{Coordinator, FileLockCoordinator, InProcessCoordinator};
    use crate::quota::Quotas;
    use crate::store::{MemStore, RegistrationRecord, Store as VerbStore};
    use crate::wasm_exec::StoreRole;
    use std::sync::Mutex;
    use std::time::Duration;

    /// A root whose object `{root}/obj` and `@shared/{root}`, the shared lock of `{root}/{id}`, satisfy `want`
    /// on their stripe indexes (`(instance_stripe, shared_stripe)`).
    /// Stripes are keyed per coordinator, so the relation is read off the coordinator under test.
    fn root_where(c: &dyn Coordinator, want: impl Fn(usize, usize) -> bool) -> String {
        (0..200_000u32)
            .map(|n| format!("sn955x{n}"))
            .find(|r| want(c.stripe_of(&format!("{r}/obj")), c.stripe_of(&format!("@shared/{r}"))))
            .expect("a root with the wanted stripe relation exists")
    }

    /// Records every key passed to `lock_for`, in call order.
    struct Tap {
        inner: Arc<dyn Coordinator>,
        lock_for_keys: Mutex<Vec<String>>,
    }
    impl Tap {
        fn over(inner: Arc<dyn Coordinator>) -> Arc<Tap> {
            Arc::new(Tap { inner, lock_for_keys: Mutex::new(vec![]) })
        }
        fn keys(&self) -> Vec<String> {
            self.lock_for_keys.lock().unwrap().clone()
        }
    }
    // `lock_set_for` is not forwarded, so these tests exercise the trait default; a coordinator
    // that overrides it needs its own cell.
    impl Coordinator for Tap {
        fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
            self.lock_for_keys.lock().unwrap().push(key.to_string());
            self.inner.lock_for(key)
        }
        fn stripe_of(&self, key: &str) -> usize {
            self.inner.stripe_of(key)
        }
        fn with_locks(
            &self,
            keys: &[&str],
            body: &mut dyn FnMut() -> Result<(), InvokeError>,
        ) -> Result<(), InvokeError> {
            self.inner.with_locks(keys, body)
        }
        fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
            self.inner.claim_schedule(rec, prev)
        }
        fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool {
            self.inner.claim_subscription_fire(sub_id, ev_seq)
        }
        fn notify_registry_change(&self, route: &str) {
            self.inner.notify_registry_change(route)
        }
        fn notify_registration_change(&self) {
            self.inner.notify_registration_change()
        }
    }

    /// An executor over `coordinator` with one native action verb that is granted `object` and
    /// declares a `shared` property, so its invocation loads the two-key snapshot.
    fn exec_over(coordinator: Arc<dyn Coordinator>, root: &str) -> Arc<WasmtimeExecutor> {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::with_backends(store, coordinator, Arc::new(Quotas::from_env()), StoreRole::Worker)
            .expect("executor");
        let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
        spec.granted_data = true;
        spec.data_properties = declared(false);
        exec.register_native_verb(&format!("{root}/{{id}}:run"), spec, interpreter());
        Arc::new(exec)
    }

    /// Invoke on a spawned thread; a wedged invocation is leaked and reported, never joined.
    fn invoke_bounded(exec: &Arc<WasmtimeExecutor>, object: &str) -> Result<Vec<u8>, InvokeError> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (exec, route) = (exec.clone(), format!("{object}:run"));
        std::thread::spawn(move || {
            let _ = tx.send(exec.invoke(&route, Some(VerbKind::Action), &principal("bob"), b"get a".to_vec()));
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(r) => r,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("invoking {object} panicked on its thread"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("invoking {object} did not return within 10s: the snapshot is blocked on a stripe lock it already holds"),
        }
    }

    /// Two keys on one stripe: the snapshot must take that stripe once. Both invocations return.
    fn colliding_keys_do_not_wedge(coordinator: Arc<dyn Coordinator>, root: String) {
        let tap = Tap::over(coordinator);
        let stripe = |k: &str| tap.stripe_of(k);
        let coordinator: Arc<dyn Coordinator> = tap.clone();
        let object = format!("{root}/obj");
        assert_eq!(
            stripe(&object),
            stripe(&format!("@shared/{root}")),
            "fixture: the two snapshot keys share a stripe"
        );
        let exec = exec_over(coordinator, &root);
        invoke_bounded(&exec, &object).expect("first invoke");
        invoke_bounded(&exec, &object).expect("second invoke: no stripe was left held");
        let keys = tap.keys();
        for want in [object.clone(), format!("@shared/{root}")] {
            assert!(keys.contains(&want), "the snapshot never locked {want}; saw {keys:?}");
        }
    }

    fn snapshot_with_two_keys_on_one_stripe_returns_in_process() {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let c = Arc::new(InProcessCoordinator::new(store).expect("coordinator"));
        let root = root_where(&*c, |a, b| a == b);
        colliding_keys_do_not_wedge(c, root);
    }

    /// The coordinator an isolation worker runs under delegates `lock_for` to the same in-process
    /// stripes, so the same collision applies. Covered at the executor seam, not by spawning a
    /// worker subprocess (the worker runs this same function over this same coordinator type).
    fn snapshot_with_two_keys_on_one_stripe_returns_under_file_lock_coordinator() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let c = FileLockCoordinator::open_server(dir.path(), store).expect("file lock coordinator");
        let root = root_where(&c, |a, b| a == b);
        colliding_keys_do_not_wedge(Arc::new(c), root);
    }

    /// `with_locks` takes stripes in ascending index order. Two stripes taken by the snapshot must
    /// follow the same order, whatever the keys' string order is, or two requests can each hold the
    /// stripe the other wants. Here the shared key sorts first as a string (`@` precedes letters) but
    /// has the higher stripe index.
    fn snapshot_takes_stripes_in_the_order_with_locks_does() {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let tap = Tap::over(Arc::new(InProcessCoordinator::new(store).expect("coordinator")));
        let root = root_where(&*tap, |inst, shared| shared > inst);
        let object = format!("{root}/obj");
        let stripe = |k: &str| tap.stripe_of(k);
        let exec = exec_over(tap.clone(), &root);
        invoke_bounded(&exec, &object).expect("invoke");
        let taken: Vec<usize> = tap.keys().iter().map(|k| stripe(k)).collect();
        assert_eq!(
            taken,
            vec![stripe(&object), stripe(&format!("@shared/{root}"))],
            "the snapshot must take the instance stripe then the (higher) shared stripe, ascending as with_locks does"
        );
    }

    #[test]
    fn snapshot_with_keys_stripe_stripes_cases() {
        crate::tests::test_support::run_cases!(
            snapshot_with_two_keys_on_one_stripe_returns_in_process,
            snapshot_with_two_keys_on_one_stripe_returns_under_file_lock_coordinator,
            snapshot_takes_stripes_in_the_order_with_locks_does,
        );
    }
}

// ---------------------------------------------------------------------------------------------
// restactd#1273: get-at on the verb's own bound path reads the invocation's buffered writes
// ---------------------------------------------------------------------------------------------

const PY_RUNNER_REL: &str = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";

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

/// The script language of `interpreter` in JavaScript. `getself` reads through `obj.path()`.
const GA_JS: &str = r#"function invoke(i){
  function R(f){ try { var v=f(); return (v===undefined||v===null)?"<none>":String(v); }
    catch(e){ var p=String(e&&e.message).split("\x01"); return "ERR:"+(p[2]||"untagged"); } }
  var out=[];
  i.split("\n").forEach(function(l){
    if(!l.trim()) return;
    var w=l.split(" ");
    out.push(R(function(){
      switch(w[0]){
        case "set": obj.set(w[1],w[2]); return "ok";
        case "get": return obj.get(w[1]);
        case "rm": obj.remove(w[1]); return "ok";
        case "setat": obj.setAt(w[1],w[2],w[3]); return "ok";
        case "getat": return obj.getAt(w[1],w[2]);
        case "getself": return obj.getAt(obj.path(),w[1]);
        case "rmat": obj.removeAt(w[1],w[2]); return "ok";
      }
      return "ERR:unknown";
    }));
  });
  return out.join("\n");
}"#;

/// The same script language in Python.
const GA_PY: &str = r#"def invoke(i):
    out = []
    for l in i.split("\n"):
        if l.strip() == "":
            continue
        w = l.split(" ")
        r = ""
        try:
            if w[0] == "set":
                obj.set(w[1], w[2])
                r = "ok"
            elif w[0] == "rm":
                obj.remove(w[1])
                r = "ok"
            elif w[0] == "setat":
                obj.set_at(w[1], w[2], w[3])
                r = "ok"
            elif w[0] == "rmat":
                obj.remove_at(w[1], w[2])
                r = "ok"
            else:
                if w[0] == "get":
                    v = obj.get(w[1])
                elif w[0] == "getself":
                    v = obj.get_at(obj.path(), w[1])
                else:
                    v = obj.get_at(w[1], w[2])
                if v is None:
                    r = "<none>"
                else:
                    r = str(v)
        except Exception as e:
            r = "ERR:" + str(e)
        out.append(r)
    return "\n".join(out)"#;

impl Fx {
    /// Deploy a script verb as `<root>/<pattern>:<verb>` (an action; bob deploys, so it runs as its caller).
    async fn deploy_script(&self, pattern: &str, verb: &str, lang: &str, src: &str) {
        let q = format!(
            "verb={}/{pattern}:{verb}&kind=action&exec=public&object=allow&lang={lang}&wall_ms=30000",
            self.root
        );
        let r = self.call("POST", &format!("modules?{q}"), Some(&self.bob), Some(lang), src).await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {verb} ({lang}): {}", r.body);
    }
}

type GaRun<'a> = dyn Fn(&str, &str) -> Vec<String> + 'a;

/// One get-at-self case: label, members the bound object holds before the call (None: absent), script, expected lines.
type GaCase = (&'static str, Option<Value>, String, Vec<&'static str>);

fn ga_cases(o: &str, other: &str) -> Vec<GaCase> {
    vec![
        (
            "set then get-at(self) sees the buffered value",
            None,
            format!("set note x\nget note\ngetat {o} note"),
            vec!["ok", "x", "x"],
        ),
        (
            "set over a stored value: get-at(self) sees the new value, not the stored one",
            Some(json!({"note":"old"})),
            format!("getat {o} note\nset note new\ngetat {o} note"),
            vec!["old", "ok", "new"],
        ),
        (
            "set-at(self) then get-at(self) sees the buffered value",
            None,
            format!("setat {o} note x\ngetat {o} note\nget note"),
            vec!["ok", "x", "x"],
        ),
        (
            "remove-at(self) then get-at(self) is absent, a sibling is untouched",
            Some(json!({"note":"old","keep":"1"})),
            format!("rmat {o} note\ngetat {o} note\nget note\ngetat {o} keep"),
            vec!["ok", "<none>", "<none>", "1"],
        ),
        (
            "remove then get-at(self) is absent",
            Some(json!({"note":"old","keep":"1"})),
            format!("rm note\ngetat {o} note\nget note"),
            vec!["ok", "<none>", "<none>"],
        ),
        (
            "a name never written reads like the bound get: absent object",
            None,
            format!("get note\ngetat {o} note"),
            vec!["<none>", "<none>"],
        ),
        (
            "a name never written reads like the bound get: stored value",
            Some(json!({"note":"stored"})),
            format!("get note\ngetat {o} note"),
            vec!["stored", "stored"],
        ),
        (
            "a different path reads the store, whatever the bound buffer holds",
            Some(json!({"note":"mine"})),
            format!("set note bound\ngetat {other} note\ngetat {o}/kid note\nget note"),
            vec!["ok", "theirs", "<none>", "bound"],
        ),
        (
            "a foreign write is read back from the foreign path, the bound value is untouched",
            Some(json!({"note":"mine"})),
            format!("setat {other} note y\nget note\ngetat {other} note\ngetat {o} note"),
            vec!["ok", "mine", "y", "mine"],
        ),
    ]
}

/// Runs every `ga_cases` case through `run` and returns the mismatches, so one failing case does not hide the rest.
async fn ga_check(fx: &Fx, n: &str, run: &GaRun<'_>) -> Vec<String> {
    let mut bad = Vec::new();
    let other = fx.p("ga-other");
    fx.seed(&other, json!({"note":"theirs"})).await;
    for i in 0..ga_cases("", "").len() {
        let o = fx.p(&format!("ga{i}"));
        let (label, seed, ops, want) = ga_cases(&o, &other).swap_remove(i);
        if let Some(m) = seed {
            fx.seed(&o, m).await;
        }
        let got = run(&o, &ops);
        if got != want {
            bad.push(format!("[{n}] {label}: wanted {want:?}, got {got:?}"));
        }
    }
    bad
}

/// An absent child under a parent holding an `inherit` value: the bound get and get-at(self) agree before the
/// verb's own write makes the object exist (restact#539: no inherited value, no default) and after it.
async fn ga_check_inherit(fx: &Fx, n: &str, run: &GaRun<'_>) -> Vec<String> {
    let (parent, child) = (fx.p("gi"), fx.p("gi/kid"));
    fx.seed(&parent, json!({"inh":"pv"})).await;
    let got = run(&child, &format!("get inh\ngetat {child} inh\nset a 1\nget inh\ngetat {child} inh"));
    let want = ["<none>", "<none>", "ok", "pv", "pv"];
    if got == want {
        Vec::new()
    } else {
        vec![format!("[{n}] inherit on an absent child, then after the verb's own set: wanted {want:?}, got {got:?}")]
    }
}

fn ga_fail(mut bad: Vec<String>, tier: &str) {
    bad.sort();
    assert!(bad.is_empty(), "{tier}: get-at on the bound path disagrees with the bound view:\n{}", bad.join("\n"));
}

/// The host-implemented interpreter, both consistency levels: the same call path a guest reaches.
async fn ga_native_get_at_on_the_bound_path_reads_the_buffer() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("native {} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            bad.extend(ga_check(&fx, &n, &|p, ops| fx.run("bob", "run", p, ops)).await);
            bad.extend(ga_check_inherit(&fx, &n, &|p, ops| fx.run("bob", "run", p, ops)).await);
        }
    }
    ga_fail(bad, "native");
}

/// ACL parity (C1): get-at(self) never exceeds what the bound get shows the caller. A caller who may write but not
/// read gets the same answer from both, whatever it buffered; the owner reads its own buffered write through either.
async fn ga_native_get_at_on_the_bound_path_keeps_the_callers_read_gate() {
    const HIDDEN: &str = r#"{"read":["owner"],"write":["public"],"delete":["owner"]}"#;
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let hidden = fx.p("ga-acl");
            fx.seed_with_policy(&hidden, json!({"note":"secret"}), HIDDEN).await;
            // Without the read grant both reads refuse the same way before anything is buffered.
            let blind = fx.run("bob", "run", &hidden, &format!("get note\ngetat {hidden} note"));
            if blind != ["<none>", "<none>"] {
                bad.push(format!("[{n}] unbuffered, a non-reader: wanted [<none>, <none>], got {blind:?}"));
            }
            let ops = format!("set note x\nget note\ngetat {hidden} note");
            let out = fx.run("bob", "run", &hidden, &ops);
            if out[1] != out[2] {
                bad.push(format!("[{n}] a non-reader sees get={:?} but get-at(self)={:?}", out[1], out[2]));
            }
            for leak in ["x", "secret"] {
                if out[2] == leak {
                    bad.push(format!("[{n}] a non-reader's get-at(self) returned {leak:?}: {out:?}"));
                }
            }
            // Control: the owner reads its own buffered write through either (on a copy bob has not written to).
            let mine = fx.p("ga-acl-owner");
            fx.seed_with_policy(&mine, json!({"note":"secret"}), HIDDEN).await;
            let out = fx.run("alice", "run", &mine, &format!("set note x\nget note\ngetat {mine} note"));
            if out != ["ok", "x", "x"] {
                bad.push(format!(
                    "[{n}] the owner's buffered write through get-at(self): wanted [ok, x, x], got {out:?}"
                ));
            }
        }
    }
    ga_fail(bad, "acl");
}

/// The JavaScript tier: `obj.getAt` by literal path and through `obj.path()`.
async fn ga_js_get_at_on_the_bound_path_reads_the_buffer() {
    let Some(runner) = have_runner() else { return };
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("js {} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, Some(&runner)).await;
            fx.deploy_script("{id}", "js", "text/javascript", GA_JS).await;
            fx.deploy_script("{p}/{c}", "js", "text/javascript", GA_JS).await;
            bad.extend(ga_check(&fx, &n, &|p, ops| fx.run("bob", "js", p, ops)).await);
            bad.extend(ga_check_inherit(&fx, &n, &|p, ops| fx.run("bob", "js", p, ops)).await);
            let o = fx.p("ga-self");
            let got = fx.run(
                "bob",
                "js",
                &o,
                &format!("set note x\ngetself note\nsetat {o} k v\ngetself k\nrm note\ngetself note"),
            );
            if got != ["ok", "x", "ok", "v", "ok", "<none>"] {
                bad.push(format!("[{n}] obj.getAt(obj.path(), ..) after buffered writes: got {got:?}"));
            }
        }
    }
    ga_fail(bad, "js");
}

/// The Python tier: `obj.get_at` by literal path and through `obj.path()`.
async fn ga_py_get_at_on_the_bound_path_reads_the_buffer() {
    let Some(py) = have_py_runner() else { return };
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("py {} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            crate::bootstrap::bootstrap_py_runner(&fx.st, &py);
            fx.deploy_script("{id}", "py", "text/x-python", GA_PY).await;
            fx.deploy_script("{p}/{c}", "py", "text/x-python", GA_PY).await;
            bad.extend(ga_check(&fx, &n, &|p, ops| fx.run("bob", "py", p, ops)).await);
            bad.extend(ga_check_inherit(&fx, &n, &|p, ops| fx.run("bob", "py", p, ops)).await);
            let o = fx.p("ga-self");
            let got = fx.run(
                "bob",
                "py",
                &o,
                &format!("set note x\ngetself note\nsetat {o} k v\ngetself k\nrm note\ngetself note"),
            );
            if got != ["ok", "x", "ok", "v", "ok", "<none>"] {
                bad.push(format!("[{n}] obj.get_at(obj.path(), ..) after buffered writes: got {got:?}"));
            }
        }
    }
    ga_fail(bad, "py");
}

/// A compiled Wasm component reaching get-at through the WIT import.
async fn ga_wasm_get_at_on_the_bound_path_reads_the_buffer() {
    let Some(wasm) = have_probe() else { return };
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("wasm {} atomic={atomic}", b.name);
            let fx = Fx::for_probe(b.store.clone(), atomic).await;
            fx.deploy_probe(&wasm, "wrun", "action", None).await;
            fx.deploy_probe_on("{p}/{c}", &wasm, "wrun", "action", Some(PROBE_CHILD_PROPS)).await;
            let run = |p: &str, ops: &str| fx.probe("bob", "wrun", VerbKind::Action, p, ops).expect("invoke");
            bad.extend(ga_check(&fx, &n, &run).await);
            bad.extend(ga_check_inherit(&fx, &n, &run).await);
        }
    }
    ga_fail(bad, "wasm");
}

#[test]
fn ga_get_at_on_the_bound_path_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        ga_native_get_at_on_the_bound_path_reads_the_buffer,
        ga_native_get_at_on_the_bound_path_keeps_the_callers_read_gate,
        ga_js_get_at_on_the_bound_path_reads_the_buffer,
        ga_py_get_at_on_the_bound_path_reads_the_buffer,
        ga_wasm_get_at_on_the_bound_path_reads_the_buffer,
    );
}

// ---------------------------------------------------------------------------------------------
// restactd#1273 and ADR-0061: get-at(self) is a fresh read for the names this call did not write, so a
// compare-and-swap loop on obj.path() sees committed values
// ---------------------------------------------------------------------------------------------

/// A JavaScript verb for the compare-and-swap cells. `casinc n` is one read-modify-write of the bound object's
/// `n` through `obj.path()`; `comp route|ops` composes `route` with `ops` (`;` is a newline).
const CAS_JS: &str = r#"function invoke(i){
  function R(f){ try { var v=f(); return (v===undefined||v===null)?"<none>":String(v); }
    catch(e){ var p=String(e&&e.message).split("\x01"); return "ERR:"+(p[2]||"untagged"); } }
  var out=[];
  i.split("\n").forEach(function(l){
    if(!l.trim()) return;
    var w=l.split(" ");
    out.push(R(function(){
      switch(w[0]){
        case "set": obj.set(w[1],w[2]); return "ok";
        case "get": return obj.get(w[1]);
        case "setat": obj.setAt(w[1],w[2],w[3]); return "ok";
        case "getat": return obj.getAt(w[1],w[2]);
        case "getself": return obj.getAt(obj.path(),w[1]);
        case "casinc": {
          var p=obj.path(), v=obj.getAt(p,w[1]);
          var n=String(Number(v===null||v===undefined?0:v)+1);
          obj.setAtIf(p,w[1],n,v===null||v===undefined?undefined:v);
          return n;
        }
        case "comp": return compose(w[1],w.slice(2).join(" ").split(";").join("\n")).split("\n").join(",");
      }
      return "ERR:unknown";
    }));
  });
  return out.join("\n");
}"#;

impl Fx {
    /// Deploy [`CAS_JS`] as `<root>/{id}:cas`, composing any `:cas` (bob deploys, so it runs as its caller).
    async fn deploy_cas_js(&self) {
        let q = format!(
            "verb={}/{{id}}:cas&kind=action&exec=public&object=allow&compose=allow&calls=*:cas&lang=text/javascript&wall_ms=30000",
            self.root
        );
        let r = self.call("POST", &format!("modules?{q}"), Some(&self.bob), Some("text/javascript"), CAS_JS).await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy cas: {}", r.body);
    }
}

/// Two compare-and-swap increments of the bound object in one call both land, and a foreign commit between the
/// snapshot and the read is the value the swap compares against. Default level only: `set-at-if` is refused under
/// atomic-invocation.
async fn ga_js_cas_on_the_bound_path_reads_committed_values() {
    let Some(runner) = have_runner() else { return };
    let mut bad = Vec::new();
    for b in backends() {
        let n = format!("js {}", b.name);
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        fx.deploy_cas_js().await;
        let get = |p: &str| fx.stored(p).and_then(|m| m.get("n").cloned()).unwrap_or(Value::Null);

        let o = fx.p("cas-two");
        fx.seed(&o, json!({"n":"5"})).await;
        let got = fx.run("bob", "cas", &o, "casinc n\ncasinc n\ngetself n");
        if got != ["6", "7", "7"] || get(&o) != json!("7") {
            bad.push(format!("[{n}] two increments on self: got {got:?}, stored {}", get(&o)));
        }

        // A name this call wrote answers from its buffer; the swap then compares against the store.
        let o = fx.p("cas-after-set");
        fx.seed(&o, json!({"n":"5"})).await;
        let got = fx.run("bob", "cas", &o, "set w mine\ngetself w\ncasinc n\ngetself n");
        if got != ["ok", "mine", "6", "6"] {
            bad.push(format!("[{n}] a CAS beside a buffered write: got {got:?}"));
        }

        // A foreign commit after the snapshot: the read sees it, so the swap succeeds on its first try.
        let o = fx.p("cas-raced");
        fx.seed(&o, json!({"n":"5"})).await;
        let ops = format!("{}\ncasinc n\ngetself n", fx.gate_line());
        let (res, _) = fx.held_verb("bob", "cas", &o, &ops, || async { fx.seed(&o, json!({"n":"6"})).await }).await;
        let got = res.unwrap_or_else(|e| panic!("held cas: {e:?}"));
        if got != ["1", "7", "7"] || get(&o) != json!("7") {
            bad.push(format!("[{n}] a CAS after a foreign commit: got {got:?}, stored {}", get(&o)));
        }
    }
    ga_fail(bad, "js cas");
}

/// A foreign commit between the snapshot and get-at(self) is visible for a name this call did not write, at both
/// consistency levels; a name it did write keeps the buffered value.
async fn ga_js_get_at_on_the_bound_path_reads_foreign_commits() {
    let Some(runner) = have_runner() else { return };
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("js {} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, Some(&runner)).await;
            fx.deploy_cas_js().await;
            let o = fx.p("raced");
            fx.seed(&o, json!({"n":"5","w":"old"})).await;
            let ops = format!("set w mine\n{}\ngetself n\ngetself w\nget n", fx.gate_line());
            let (res, _) = fx
                .held_verb("bob", "cas", &o, &ops, || async { fx.seed(&o, json!({"n":"6","w":"foreign"})).await })
                .await;
            let got = res.unwrap_or_else(|e| panic!("held read: {e:?}"));
            // The call wrote to the object and somebody else changed it, so `get` reads the stored value too.
            if got != ["ok", "1", "6", "mine", "6"] {
                bad.push(format!("[{n}] get-at(self) after a foreign commit: got {got:?}"));
            }
        }
    }
    ga_fail(bad, "js foreign commit");
}

/// A composed child's committed write to the bound object is visible to the parent's get-at(self) for a name the
/// parent did not write.
async fn ga_js_get_at_on_the_bound_path_reads_a_composed_childs_commit() {
    let Some(runner) = have_runner() else { return };
    let mut bad = Vec::new();
    for b in backends() {
        let n = format!("js {}", b.name);
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        fx.deploy_cas_js().await;
        let (o, kid) = (fx.p("parent"), fx.p("kid"));
        fx.seed(&o, json!({"n":"5","w":"old"})).await;
        fx.seed(&kid, json!({"x":"1"})).await;
        let ops =
            format!("set w mine\ncomp {kid}:cas setat {o} n 9;setat {o} w theirs\ngetself n\ngetself w\ncasinc n");
        let got = fx.run("bob", "cas", &o, &ops);
        if got != ["ok", "ok,ok", "9", "mine", "10"] {
            bad.push(format!("[{n}] a composed child's commit to the bound object: got {got:?}"));
        }
    }
    ga_fail(bad, "js composed child");
}

/// An inheriting child reads its holder fresh through get-at(self): the holder's value changed by this call's own
/// foreign write is the value read. Default level, where a foreign write commits at the call.
async fn ga_native_get_at_on_the_bound_path_reads_a_changed_holder() {
    let mut bad = Vec::new();
    for b in backends() {
        let n = format!("native {}", b.name);
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (parent, child) = (fx.p("hold"), fx.p("hold/kid"));
        fx.seed(&parent, json!({"inh":"pv"})).await;
        fx.seed(&child, json!({"a":"1"})).await;
        let got =
            fx.run("bob", "run", &child, &format!("getat {child} inh\nsetat {parent} inh pv2\ngetat {child} inh"));
        if got != ["pv", "ok", "pv2"] {
            bad.push(format!("[{n}] get-at(self) of an inherited member after the holder changed: got {got:?}"));
        }
    }
    ga_fail(bad, "native holder");
}

/// A `shared` name is the definition's state, not the bound object's, so get-at(self) reads it fresh even while
/// this call is creating the object: another writer's commit after the snapshot is visible, at both levels.
async fn ga_native_get_at_on_the_bound_path_reads_a_shared_name_fresh_on_a_new_object() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("native {} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (o, other) = (fx.p("sh-new"), fx.p("sh-other"));
            fx.seed(&other, json!({"a":"1"})).await;
            let ops = format!("{}\ngetat {o} cnt\nget cnt", fx.gate_line());
            let (res, _) = fx
                .held("bob", &o, &ops, || async { assert_eq!(fx.run("bob", "run", &other, "set cnt 7"), ["ok"]) })
                .await;
            let got = res.unwrap_or_else(|e| panic!("held read: {e:?}"));
            // The shared record was loaded before it held the value, so `get` reads the store as well.
            if got != ["1", "7", "7"] {
                bad.push(format!(
                    "[{n}] get-at(self) of a shared name on an absent object, after a commit: got {got:?}"
                ));
            }
        }
    }
    ga_fail(bad, "native shared");
}

#[test]
fn ga_get_at_on_the_bound_path_is_fresh_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        ga_js_cas_on_the_bound_path_reads_committed_values,
        ga_js_get_at_on_the_bound_path_reads_foreign_commits,
        ga_js_get_at_on_the_bound_path_reads_a_composed_childs_commit,
        ga_native_get_at_on_the_bound_path_reads_a_changed_holder,
        ga_native_get_at_on_the_bound_path_reads_a_shared_name_fresh_on_a_new_object,
    );
}

const HELD_NAMES: usize = 1024;
const HELD_BYTES: usize = 1024 * 1024;

/// `<op> r0` to `<op> r<n-1>`, one per line.
fn removals(op: &str, n: usize) -> String {
    (0..n).map(|i| format!("{op} r{i}")).collect::<Vec<_>>().join("\n")
}

/// The names one invocation removes are held until it commits, so they are bounded per object by the
/// object's own property limit. A name already held costs nothing, `set` is not affected, and the
/// removals taken before the refusal still commit.
#[tokio::test(flavor = "multi_thread")]
async fn removed_names_held_for_one_object_are_bounded_by_the_property_limit() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("held-count");
        fx.seed_raw(&o, json!({"keep":"1","r0":"1","r1023":"1","last":"1","once":"1","locked":"1"}));
        let out =
            fx.run("bob", "run", &o, &format!("{}\nrm last\nrm r0\nset late 1\nrm late", removals("rm", HELD_NAMES)));
        assert!(out[..HELD_NAMES].iter().all(|l| l == "ok"), "[{n}] the object's own number of names fits");
        assert_eq!(code(&out[HELD_NAMES]), "object-too-large", "[{n}] {}", out[HELD_NAMES]);
        assert_eq!(out[HELD_NAMES + 1], "ok", "[{n}] a name already held");
        assert_eq!(out[HELD_NAMES + 2], "ok", "[{n}] a set is not a removal");
        assert_eq!(code(&out[HELD_NAMES + 3]), "object-too-large", "[{n}] a set name counts once removed");
        // A declared refusal ends the invocation, so each is its own call, with the bound already full.
        for (last, status, want) in
            [("rm locked", StatusCode::FORBIDDEN, "forbidden"), ("rm once", StatusCode::CONFLICT, "property-final")]
        {
            let full = fx.p(&format!("held-{want}"));
            fx.seed_raw(&full, json!({"r0":"1","once":"1","locked":"1"}));
            fx.refused(&full, &format!("{}\n{last}", removals("rm", HELD_NAMES)), status, want).await;
        }
        let m = fx.stored(&o).expect("stored");
        assert!(!m.contains_key("r0") && !m.contains_key("r1023"), "[{n}] the admitted removals committed");
        assert!(["keep", "last", "late"].iter().all(|k| m.contains_key(*k)), "[{n}] a refused removal removes nothing");
    }
}

/// Names a call sets and leaves set are not removals, so they use none of the bound.
#[tokio::test(flavor = "multi_thread")]
async fn names_left_set_do_not_use_the_removal_bound() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("held-mixed");
        fx.seed(&o, json!({"a":"1"})).await;
        let sets = (0..600).map(|i| format!("set s{i} 1")).collect::<Vec<_>>().join("\n");
        let out = fx.run("bob", "run", &o, &format!("{sets}\n{}", removals("rm", 600)));
        assert!(out.iter().all(|l| l == "ok"), "[{n}] {:?}", out.iter().find(|l| *l != "ok"));
        assert!(fx.stored(&o).expect("stored").contains_key("s599"), "[{n}]");
    }
}

/// A removal that is not held leaves a pending create as it was: in view while a property is set, and
/// not created once none is.
#[tokio::test(flavor = "multi_thread")]
async fn an_unstorable_removal_leaves_a_pending_create_as_it_was() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("held-free");
        let long = "x".repeat(HELD_BYTES + 1);
        let out = fx.run("bob", "run", &o, &format!("rm {long}\nset n 1\nrm {long}\nrm n\nrm {long}"));
        assert_eq!(code(&out[0]), "not-found", "[{n}]");
        assert_eq!(&out[1..4], ["ok", "ok", "ok"], "[{n}]");
        assert_eq!(code(&out[4]), "not-found", "[{n}]");
        assert!(fx.stored(&o).is_none(), "[{n}] no object was created");
    }
}

/// A shared name is declared, so its removals are finite already and do not use the object's bound.
#[tokio::test(flavor = "multi_thread")]
async fn removed_names_of_shared_state_are_counted_apart_from_the_object() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, None).await;
        let o = fx.p("held-shared");
        fx.seed(&o, json!({"a":"1"})).await;
        fx.run("bob", "run", &o, "set cnt 5");
        let out = fx.run("bob", "run", &o, &format!("{}\nrm over\nrm cnt", removals("rm", HELD_NAMES)));
        assert_eq!(code(&out[HELD_NAMES]), "object-too-large", "[{n}]");
        assert_eq!(out[HELD_NAMES + 1], "ok", "[{n}]");
        assert_eq!(fx.run("bob", "run", &o, "get cnt"), ["<none>"], "[{n}]");
    }
}

/// A buffered foreign removal has the bound per foreign object.
#[tokio::test(flavor = "multi_thread")]
async fn atomic_removed_names_held_for_a_foreign_object_are_bounded() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, None).await;
        let (home, p, q) = (fx.p("held-home"), fx.p("held-far"), fx.p("held-far2"));
        for o in [&home, &p, &q] {
            fx.seed(o, json!({"r0":"1","last":"1"})).await;
        }
        let ops = format!("{}\nrmat {p} last\nrmat {q} last", removals(&format!("rmat {p}"), HELD_NAMES));
        let out = fx.run("bob", "run", &home, &ops);
        assert!(out[..HELD_NAMES].iter().all(|l| l == "ok"), "[{n}]");
        assert_eq!(code(&out[HELD_NAMES]), "object-too-large", "[{n}]");
        assert_eq!(out[HELD_NAMES + 1], "ok", "[{n}] another object has its own bound");
        let m = fx.stored(&p).expect("stored");
        assert!(!m.contains_key("r0") && m.contains_key("last"), "[{n}]");
        assert!(!fx.stored(&q).expect("stored").contains_key("last"), "[{n}]");
    }
}

/// The names' text is bounded too. A name too long for any object to hold is not kept: its removal
/// succeeds, has no effect and leaves the whole bound to the others.
#[tokio::test(flavor = "multi_thread")]
async fn removed_name_text_is_bounded_and_an_unstorable_name_is_not_held() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (o, far) = (fx.p("held-text"), fx.p("held-text-far"));
            fx.seed(&o, json!({"a":"1"})).await;
            fx.seed(&far, json!({"a":"1"})).await;
            for op in if atomic { vec!["rm".to_string(), format!("rmat {far}")] } else { vec!["rm".to_string()] } {
                let long = |c: &str, len: usize| format!("{op} {}", c.repeat(len));
                let ops = [
                    long("x", HELD_BYTES + 1),
                    long("y", HELD_BYTES + 1),
                    long("z", HELD_BYTES - 1),
                    format!("{op} a"),
                    format!("{op} b"),
                ]
                .join("\n");
                let out = fx.run("bob", "run", &o, &ops);
                assert_eq!(&out[..4], ["ok", "ok", "ok", "ok"], "[{n}] {op}");
                assert_eq!(code(&out[4]), "object-too-large", "[{n}] {op}");
                assert!(out[4].len() < 300, "[{n}] the refusal does not quote the name");
            }
            assert!(!fx.stored(&o).expect("stored").contains_key("a"), "[{n}]");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// remove-at-if (ADR-0127 D9)
// ---------------------------------------------------------------------------------------------

/// `secret` and `sealed` are writable by anyone and readable by alice alone; `sealed` is `final`.
fn lease_props(child: bool) -> Vec<PropertyDef> {
    let mut v = declared(child);
    for (name, final_) in [("secret", false), ("sealed", true)] {
        let mut p = pdef(name, PropScope::Instance, final_, false, None, Subject::Public);
        p.acl.read = vec![Subject::Sub("alice".into())];
        v.push(p);
    }
    v
}

/// [`Fx::new`] with the verbs declaring [`lease_props`].
async fn lease_fx(store: Arc<dyn Store>, atomic: bool, runner: Option<&str>) -> Fx {
    let fx = Fx::new(store, atomic, runner).await;
    install_lease_verbs(&fx);
    fx
}

fn install_lease_verbs(fx: &Fx) {
    for (pattern, child) in [(format!("{}/{{id}}", fx.root), false), (format!("{}/{{p}}/{{c}}", fx.root), true)] {
        for (verb, kind, data) in
            [("run", VerbKind::Action, true), ("frun", VerbKind::Function, true), ("nogrant", VerbKind::Action, false)]
        {
            let mut s = NativeVerbSpec::new(kind, crate::policy::Policy::default_for("alice"));
            s.granted_data = data;
            s.limits.wall_clock_ms = 60_000;
            s.data_properties = lease_props(child);
            fx.exec.register_native_verb(&format!("{pattern}:{verb}"), s, interpreter());
        }
    }
}

fn codes(out: &[String]) -> Vec<&str> {
    out.iter().map(|l| if l.starts_with("ERR:") { code(l) } else { l.as_str() }).collect()
}

async fn assert_absent(fx: &Fx, path: &str, n: &str) {
    assert!(fx.stored(path).is_none(), "[{n}] {path} has no stored record");
    let r = fx.get(Some(&fx.alice), path).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {path} was not created: {}", r.body);
}

/// Advertised exactly where `object-cas` is; the atomic half is black-box, where the level is the host's.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_is_advertised_where_object_cas_is() {
    for b in backends() {
        let fx = lease_fx(b.store.clone(), false, None).await;
        let req = Request::builder().method("GET").uri("/.well-known/restact").body(Body::empty()).unwrap();
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).expect("discovery json");
        let features: Vec<&str> =
            doc["service"]["features"].as_array().expect("features").iter().filter_map(|v| v.as_str()).collect();
        assert!(features.contains(&"object-cas"), "[{}] control: {features:?}", b.name);
        assert!(features.contains(&"object-remove-if"), "[{}] {features:?}", b.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_removes_on_a_match_and_keeps_the_value_on_a_difference() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (home, o, own) = (fx.p("rf-home"), fx.p("rf-obj"), fx.p("rf-own"));
        fx.seed(&home, json!({"a":"1"})).await;
        for (at, target) in [(&home, &o), (&own, &own)] {
            fx.seed(target, json!({"lease":"me","note":"n","holder":"me"})).await;
            let out = fx.run(
                "bob",
                "run",
                at,
                &format!(
                    "rmif {target} lease other -\nrmif {target} lease - -\nrmif {target} note other holder\n\
                     rmif {target} note - holder\nrmif {target} lease me -\nrmif {target} lease me -\n\
                     rmif {target} note me holder\nrmif {target} note me holder"
                ),
            );
            assert_eq!(
                codes(&out),
                [
                    "precondition-failed",
                    "precondition-failed",
                    "precondition-failed",
                    "precondition-failed",
                    "ok",
                    // The removed value no longer compares; a compared property that still holds does.
                    "precondition-failed",
                    "ok",
                    "ok",
                ],
                "[{n}] {target}: {out:?}"
            );
            assert_eq!(fx.members(target).await, json!({"holder":"me"}), "[{n}] {target}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_compares_typed_values_and_expected_none() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (home, o) = (fx.p("ty-home"), fx.p("ty-obj"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&o, json!({"n":1,"flag":true,"keep":"k"})).await;
        let out = fx.run("bob", "run", &home, &format!("rmif {o} n 1 -\nrmif {o} n - -\nrmifj {o} flag 1 -"));
        assert_eq!(codes(&out), ["precondition-failed"; 3], "[{n}] {out:?}");
        assert_eq!(fx.members(&o).await, json!({"n":1,"flag":true,"keep":"k"}), "[{n}]");
        let out = fx.run("bob", "run", &home, &format!("rmifj {o} n 1 -\nrmif {o} gone - -\nrmif {o} keep - gone"));
        assert_eq!(out, ["ok", "ok", "ok"], "[{n}]");
        assert_eq!(fx.members(&o).await, json!({"flag":true}), "[{n}]");
    }
}

/// An absent object, and one the caller may not read, give one answer whatever `expected` is.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_answers_a_non_reader_as_an_absent_path() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (home, readable, hidden, free) = (fx.p("nr-home"), fx.p("nr-seen"), fx.p("nr-hidn"), fx.p("nr-free"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed_with_policy(&readable, json!({"a":"1","b":"1"}), PUBLIC_READ).await;
        fx.seed_with_policy(&hidden, json!({"a":"1","b":"1"}), OWNER_ONLY).await;
        let norm = |l: &str, p: &str| l.replace(p, "<P>");
        for op in ["rmif {p} a 1 -", "rmif {p} a 2 -", "rmif {p} a - -", "rmif {p} a 1 b", "rmif {p} once x -"] {
            for own in [false, true] {
                let ask = |p: &str| {
                    let at = if own { p } else { home.as_str() };
                    fx.run("bob", "run", at, &op.replace("{p}", p)).remove(0)
                };
                let absent = ask(&free);
                assert_eq!(code(&absent), "not-found", "[{n}] own={own} {op}: absent: {absent}");
                assert_eq!(code(&ask(&readable)), "forbidden", "[{n}] own={own} {op}: a reader who may not remove");
                assert_eq!(norm(&ask(&hidden), &hidden), norm(&absent, &free), "[{n}] own={own} {op}");
            }
        }
        assert_eq!(fx.members(&hidden).await, json!({"a":"1","b":"1"}), "[{n}]");
        assert_eq!(fx.members(&readable).await, json!({"a":"1","b":"1"}), "[{n}]");
        assert_absent(&fx, &free, n).await;
    }
}

/// Without the read of the compared property nothing is compared, the true value included, and a `final` on
/// the removed one is not named.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_never_compares_a_property_the_caller_may_not_read() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (home, o) = (fx.p("cp-home"), fx.p("cp-obj"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&o, json!({"secret":"s","sealed":"v","name":"n"})).await;
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!(
                "rmif {o} name s secret\nrmif {o} name wrong secret\nrmif {o} name - secret\n\
                 rmif {o} secret s -\nrmif {o} sealed v -\nrmif {o} sealed wrong -\nrmif {o} sealed s secret"
            ),
        );
        assert_eq!(codes(&out), ["precondition-failed"; 7], "[{n}] {out:?}");
        assert_eq!(fx.members(&o).await, json!({"secret":"s","sealed":"v","name":"n"}), "[{n}]");
        // Comparing a readable property, the caller may remove one it cannot read.
        assert_eq!(fx.run("bob", "run", &home, &format!("rmif {o} secret n name")), ["ok"], "[{n}]");
        assert_eq!(fx.members(&o).await, json!({"sealed":"v","name":"n"}), "[{n}]");
    }
}

/// A set `final` property is named before the values are compared.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_checks_authority_and_final_before_the_value() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (home, o) = (fx.p("fi-home"), fx.p("fi-obj"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed_raw_policy(&o, json!({"once":"v","locked":"x","a":"1"}), OPEN);
        for op in ["rmif {p} once v -", "rmif {p} once other -", "rmif {p} once 1 a", "rmif {p} once other a"] {
            for at in [&home, &o] {
                fx.refused(at, &op.replace("{p}", &o), StatusCode::CONFLICT, "property-final").await;
            }
        }
        for op in ["rmif {p} locked x -", "rmif {p} locked other -"] {
            for at in [&home, &o] {
                fx.refused(at, &op.replace("{p}", &o), StatusCode::FORBIDDEN, "forbidden").await;
            }
        }
        assert_eq!(fx.members(&o).await, json!({"once":"v","locked":"x","a":"1"}), "[{n}]");
        // Not set: nothing is final yet, so the call succeeds and changes nothing.
        let free = fx.p("fi-unset");
        fx.seed(&free, json!({"a":"1"})).await;
        assert_eq!(fx.run("bob", "run", &home, &format!("rmif {free} once 1 a")), ["ok"], "[{n}]");
        assert_eq!(fx.members(&free).await, json!({"a":"1"}), "[{n}]");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_refuses_what_remove_at_refuses() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (o, far, free) = (fx.p("rv-own"), fx.p("rv-far"), fx.p("rv-nil"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&far, json!({"a":"1"})).await;
        let ops = format!("rmif {o} a 1 -\nrmif {far} a 1 -\nrmif {free} a 1 -\nrmif {o} $owner x -");
        let out = fx.run("bob", "frun", &o, &ops);
        assert_eq!(codes(&out), ["forbidden-side-effect"; 4], "[{n}] {out:?}");
        let out = fx.run("bob", "nogrant", &o, &ops);
        assert_eq!(codes(&out), ["forbidden"; 4], "[{n}] {out:?}");
        for target in [&o, &far, &free] {
            for name in ["$policy", "$owner", "@x"] {
                let out = fx.run("alice", "run", &o, &format!("rmif {target} {name} v -\nrmif {target} a v {name}"));
                assert_eq!(codes(&out), ["forbidden"; 2], "[{n}] {target} {name}: {out:?}");
            }
        }
        let out = fx.run("alice", "run", &o, &format!("rmif {far} cnt 1 -\nrmif {far} a 1 cnt"));
        assert_eq!(codes(&out), ["forbidden"; 2], "[{n}] a shared name is neither removed nor compared: {out:?}");
        let scope =
            Some(Arc::new(crate::write_scope::WriteScope::parse_value(&format!("\"{o}\"")).expect("a valid scope")));
        let out = crate::write_scope::with_invoke_write_scope(scope, || {
            fx.run("bob", "run", &o, &format!("rmif {far} a 1 -\nrmif {free} a 1 -\nrmif {far} a 9 -"))
        });
        for line in &out {
            assert_eq!(code(line), "forbidden", "[{n}] {out:?}");
            assert!(line.contains(crate::write_scope::REFUSAL), "[{n}] the scope's sentence: {out:?}");
        }
        assert_eq!(fx.members(&far).await, json!({"a":"1"}), "[{n}]");
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}]");
        assert_absent(&fx, &free, n).await;
    }
}

/// The consistency level is refused after the grant and the kind, and before anything about the target.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_is_unsupported_where_writes_commit_together() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), true, None).await;
        let (o, far, free, hidden) = (fx.p("un-own"), fx.p("un-far"), fx.p("un-nil"), fx.p("un-hid"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&far, json!({"a":"1"})).await;
        fx.seed_with_policy(&hidden, json!({"a":"1"}), OWNER_ONLY).await;
        let ops = format!(
            "rmif {o} a 1 -\nrmif {far} a 1 -\nrmif {far} a 9 -\nrmif {free} a 1 -\nrmif {hidden} a 1 -\nrmif {far} $owner x -"
        );
        let out = fx.run("bob", "run", &o, &ops);
        assert_eq!(codes(&out), ["unsupported-consistency"; 6], "[{n}] {out:?}");
        assert_eq!(codes(&fx.run("bob", "frun", &o, &ops)), ["forbidden-side-effect"; 6], "[{n}] function first");
        assert_eq!(codes(&fx.run("bob", "nogrant", &o, &ops)), ["forbidden"; 6], "[{n}] grant first");
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}]");
        assert_eq!(fx.members(&far).await, json!({"a":"1"}), "[{n}]");
    }
}

/// An object created earlier in the call is not committed, and one deleted earlier is absent.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_judges_existence_on_committed_state_less_this_calls_deletions() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let fresh = fx.p("ex-new");
        let out = fx.run("bob", "run", &fresh, &format!("set a 1\nrmif {fresh} a 1 -\nget a"));
        assert_eq!(codes(&out), ["ok", "not-found", "1"], "[{n}] {out:?}");
        assert_eq!(fx.members(&fresh).await, json!({"a":"1"}), "[{n}]");

        let (home, own, far) = (fx.p("ex-home"), fx.p("ex-own"), fx.p("ex-far"));
        for p in [&home, &own, &far] {
            fx.seed(p, json!({"a":"1"})).await;
        }
        let out = fx.run("alice", "run", &own, &format!("del\nrmif {own} a 1 -"));
        assert_eq!(codes(&out), ["ok", "not-found"], "[{n}] own: {out:?}");
        let out = fx.run("alice", "run", &home, &format!("delat {far}\nrmif {far} a 1 -"));
        assert_eq!(codes(&out), ["ok", "not-found"], "[{n}] another: {out:?}");
        assert_absent(&fx, &own, n).await;
        assert_absent(&fx, &far, n).await;
    }
}

/// An inherited value or a default compares as `get-at` returns it; nothing is stored to remove.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_compares_inherited_and_default_values_without_changing_anything() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (home, parent) = (fx.p("in-home"), fx.p("in-p"));
        let (defaulted, inherited) = (fx.p("in-lone/c"), fx.p("in-p/c"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&fx.p("in-lone"), json!({"a":"1"})).await;
        fx.seed(&parent, json!({"inh":"up"})).await;
        fx.seed(&defaulted, json!({"a":"1"})).await;
        fx.seed(&inherited, json!({"a":"1"})).await;
        for (target, value) in [(&defaulted, "dflt"), (&inherited, "up")] {
            let before = fx.trace(target).await;
            let out = fx.run(
                "bob",
                "run",
                &home,
                &format!("rmif {target} inh other -\nrmif {target} inh - -\nrmif {target} inh {value} -\nrmif {target} inh {value} -"),
            );
            assert_eq!(codes(&out), ["precondition-failed", "precondition-failed", "ok", "ok"], "[{n}] {out:?}");
            assert_eq!(fx.stored(target).expect("stored").get("inh"), None, "[{n}]");
            let after = fx.trace(target).await;
            assert_eq!(after.change_events, before.change_events, "[{n}] {target}: no event");
            assert_eq!(after.etag, before.etag, "[{n}] {target}");
        }
        assert_eq!(fx.members(&parent).await, json!({"inh":"up"}), "[{n}] the ancestor keeps its value");
    }
}

/// The removal is stored at the call, the verb's own object included, and the loaded copy loses the property.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_commits_at_the_call_for_the_bound_object_too() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let o = fx.p("cm-own");
        fx.seed(&o, json!({"lease":"me","k":"1"})).await;
        let out = fx.run("bob", "run", &o, &format!("get lease\nrmif {o} lease me -\nget lease\ngetat {o} lease"));
        assert_eq!(out, ["me", "ok", "<none>", "<none>"], "[{n}]");
        assert_eq!(fx.members(&o).await, json!({"k":"1"}), "[{n}]");

        // A held write of the same name goes with it and is not stored on return.
        fx.seed(&o, json!({"lease":"me"})).await;
        let out = fx.run("bob", "run", &o, &format!("set lease mine\nrmif {o} lease me -\nget lease"));
        assert_eq!(out, ["ok", "ok", "<none>"], "[{n}]");
        assert_eq!(fx.members(&o).await, json!({"k":"1"}), "[{n}]");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_survives_a_trap_and_fires_once_per_effective_removal() {
    let runner = have_runner();
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, runner.as_deref()).await;
        if runner.is_some() {
            fx.hooks().await;
        }
        let (home, o) = (fx.p("tr-home"), fx.p("tr-obj"));
        fx.seed(&home, json!({"a":"1"})).await;
        for (at, target) in [(&home, &o), (&o, &o)] {
            fx.seed(target, json!({"lease":"me","k":"1"})).await;
            let before = fx.trace(target).await;
            let err = fx.try_run("bob", "run", at, &format!("rmif {target} lease me -\nfail"));
            assert!(err.is_err(), "[{n}] {err:?}");
            assert_eq!(fx.members(target).await, json!({"k":"1"}), "[{n}] the removal stays");
            let after = fx.trace(target).await;
            assert_eq!(after.change_events, before.change_events + 1, "[{n}] one onChange");
            assert_eq!(after.create_events, before.create_events, "[{n}]");
            if runner.is_some() {
                assert_eq!(after.change_hooks, before.change_hooks + 1, "[{n}] one hook");
            }
            assert_eq!(after.updated["subject"], "bob", "[{n}] {:?}", after.updated);
            // Nothing is stored under the name, so a matching comparison elsewhere changes nothing.
            let out = fx.run("bob", "run", at, &format!("rmif {target} lease 1 k"));
            assert_eq!(out, ["ok"], "[{n}]");
            let last = fx.trace(target).await;
            assert_eq!((last.change_events, last.change_hooks), (after.change_events, after.change_hooks), "[{n}]");
            assert_eq!(last.etag, after.etag, "[{n}]");
        }
    }
}

/// A removal that finds the property unset stores nothing, so what the frame holds for that name is still
/// committed when it returns: a held write, and a held removal that then meets another request's value.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_that_removes_nothing_keeps_the_held_write_of_the_name() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let o = fx.p("hw-set");
        fx.seed(&o, json!({"k":"1"})).await;
        let before = fx.trace(&o).await;
        // The comparison holds on the unset name itself, then on another property.
        let ops = format!("set x v\nrmif {o} x - -\nget x\nset y w\nrmif {o} y 1 k\nget y");
        assert_eq!(fx.run("bob", "run", &o, &ops), ["ok", "ok", "v", "ok", "ok", "w"], "[{n}]");
        let row = fx.stored(&o).expect("stored");
        assert_eq!((row.get("x"), row.get("y")), (Some(&json!("v")), Some(&json!("w"))), "[{n}] both are stored");
        assert_eq!(row.get("k"), Some(&json!("1")), "[{n}]");
        assert_eq!(fx.trace(&o).await.change_events, before.change_events + 1, "[{n}] the commit alone is a change");

        let o = fx.p("hw-rm");
        fx.seed(&o, json!({"k":"1"})).await;
        let ops = format!("rm x\nrmif {o} x - -\n{}", fx.gate_line());
        let (res, _) = fx
            .held("bob", &o, &ops, || async {
                fx.must_put(&fx.alice, &o, r#"{"x":"late"}"#).await;
                assert_eq!(fx.stored(&o).expect("stored").get("x"), Some(&json!("late")), "[{n}] control");
            })
            .await;
        assert_eq!(res.unwrap_or_else(|e| panic!("[{n}] {e:?}")), ["ok", "ok", "1"], "[{n}]");
        let row = fx.stored(&o).expect("stored");
        assert_eq!((row.get("x"), row.get("k")), (None, Some(&json!("1"))), "[{n}] the held removal is committed");
    }
}

/// A shared name is refused from the path and the name alone: on the verb's own object, whose shared state it
/// is, and on a free path, where it is not answered as an absent object.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_refuses_a_shared_name_on_the_bound_object_and_on_a_free_path() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (o, free) = (fx.p("sn-own"), fx.p("sn-nil"));
        fx.seed(&o, json!({"a":"1"})).await;
        assert_eq!(fx.run("alice", "run", &o, "set cnt 7"), ["ok"], "[{n}] control: the verb's own shared state");
        let before = fx.trace(&o).await;
        for target in [&o, &free] {
            for args in ["cnt 7 -", "cnt - -", "cnt 1 a", "a 7 cnt", "a - cnt"] {
                let out = fx.run("alice", "run", &o, &format!("rmif {target} {args}"));
                assert_eq!(codes(&out), ["forbidden"], "[{n}] {target} {args}: {out:?}");
            }
        }
        assert_eq!(fx.run("alice", "run", &o, "get cnt"), ["7"], "[{n}] the shared value stays");
        assert_eq!(fx.stored(&o).expect("stored").get("a"), Some(&json!("1")), "[{n}]");
        assert_eq!(fx.trace(&o).await, before, "[{n}] no stamp, event or ETag change");
        assert_absent(&fx, &free, n).await;
    }
}

/// The bound object is absent when the frame loads it, and another request creates it during the call. The removal
/// finds it, the frame then sees the stored object under its own held write, and it is no longer its creator.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_takes_over_a_bound_object_created_during_the_call() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let o = fx.p("ac-own");
        let ops = format!("get k\nset note mine\n{}\nrmif {o} lease me -\nget k\nget lease\nget note", fx.gate_line());
        let (res, _) = fx
            .held("bob", &o, &ops, || async {
                assert!(fx.stored(&o).is_none(), "[{n}] control: absent until the other request");
                fx.seed(&o, json!({"lease":"me","k":"1","note":"theirs"})).await;
            })
            .await;
        let out = res.unwrap_or_else(|e| panic!("[{n}] {e:?}"));
        assert_eq!(out, ["<none>", "ok", "1", "ok", "1", "<none>", "mine"], "[{n}]");
        let row = fx.stored(&o).expect("stored");
        assert_eq!(row.get("$owner"), Some(&json!("alice")), "[{n}] the creator owns it");
        assert_eq!(
            (row.get("lease"), row.get("k"), row.get("note")),
            (None, Some(&json!("1")), Some(&json!("mine"))),
            "[{n}]"
        );
        let t = fx.trace(&o).await;
        assert_eq!((t.create_events, t.change_events), (1, 2), "[{n}] the other's creation, the removal, the commit");
    }
}

/// An inherited value the frame has read is not answered again once the frame removed the property where it was
/// held, nor once it removed the object's own value over it.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_drops_the_inherited_value_the_frame_has_read() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (holder, child) = (fx.p("iv-p"), fx.p("iv-p/c"));
        fx.seed(&holder, json!({"inh":"up","a":"1"})).await;
        fx.seed(&child, json!({"a":"1"})).await;
        let ops = format!("get inh\nrmif {holder} inh up -\nget inh\ngetat {child} inh");
        assert_eq!(fx.run("bob", "run", &child, &ops), ["up", "ok", "dflt", "dflt"], "[{n}] removed at the holder");
        assert_eq!(fx.stored(&holder).expect("stored").get("inh"), None, "[{n}]");

        // The holder's value changes while the child's own one lies over the value read before.
        fx.seed(&holder, json!({"inh":"up"})).await;
        let ops = format!(
            "get inh\n{}\nupdif {child} inh mine 1 a\nget inh\nrmif {child} inh mine -\nget inh",
            fx.gate_line()
        );
        let (res, _) =
            fx.held("bob", &child, &ops, || async { fx.must_put(&fx.alice, &holder, r#"{"inh":"new"}"#).await }).await;
        let out = res.unwrap_or_else(|e| panic!("[{n}] {e:?}"));
        assert_eq!(out, ["up", "1", "ok", "mine", "ok", "new"], "[{n}] removed on the child");
        assert_eq!(fx.stored(&child).expect("stored").get("inh"), None, "[{n}]");
        assert_eq!(fx.stored(&holder).expect("stored").get("inh"), Some(&json!("new")), "[{n}]");
    }
}

/// The comparison reads the value inherited now, not the one the frame read before another request removed it at
/// the holder.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_compares_the_inherited_value_after_another_request_removed_it() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (holder, child) = (fx.p("ir-p"), fx.p("ir-p/c"));
        fx.seed(&holder, json!({"inh":"up","a":"1"})).await;
        fx.seed(&child, json!({"a":"1"})).await;
        let before = fx.trace(&child).await;
        let ops = format!("get inh\n{}\nrmif {child} inh up -\nrmif {child} inh dflt -", fx.gate_line());
        let (res, _) =
            fx.held("bob", &child, &ops, || async { fx.must_put(&fx.alice, &holder, r#"{"inh":null}"#).await }).await;
        let out = res.unwrap_or_else(|e| panic!("[{n}] {e:?}"));
        assert_eq!(codes(&out), ["up", "1", "precondition-failed", "ok"], "[{n}] {out:?}");
        assert_eq!(fx.stored(&holder).expect("stored").get("inh"), None, "[{n}] control: removed at the holder");
        assert_eq!(fx.stored(&child).expect("stored").get("a"), Some(&json!("1")), "[{n}]");
        let after = fx.trace(&child).await;
        assert_eq!((after.change_events, after.updated), (before.change_events, before.updated), "[{n}] no change");
    }
}

// ---------------------------------------------------------------------------------------------
// The lease race
// ---------------------------------------------------------------------------------------------

/// A slow holder does not clear the lease another one has taken since.
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_leaves_a_lease_another_holder_took() {
    for b in backends() {
        let n = b.name;
        let fx = lease_fx(b.store.clone(), false, None).await;
        let (home, o) = (fx.p("ls-home"), fx.p("ls-obj"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&o, json!({"lease":"a"})).await;
        assert_eq!(fx.run("bob", "run", &home, &format!("updif {o} lease b a -")), ["ok"], "[{n}] b takes it");
        let out = fx.run("bob", "run", &home, &format!("rmif {o} lease a -"));
        assert_eq!(codes(&out), ["precondition-failed"], "[{n}] {out:?}");
        assert_eq!(fx.members(&o).await, json!({"lease":"b"}), "[{n}]");
        assert_eq!(fx.run("bob", "run", &home, &format!("rmif {o} lease b -")), ["ok"], "[{n}]");
        assert_eq!(fx.members(&o).await, json!({}), "[{n}]");
    }
}

/// Two calls started together: the take and the release of holder `a`, each on `fx` of its own side.
fn take_and_release(taker: &Fx, releaser: &Fx, home: &str, o: &str) -> (String, String) {
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let run = |fx: &Fx, op: String| {
        let (exec, route, barrier) = (fx.exec.clone(), format!("{home}:run"), barrier.clone());
        std::thread::spawn(move || {
            barrier.wait();
            let out = exec.invoke(&route, Some(VerbKind::Action), &principal("bob"), op.into_bytes());
            String::from_utf8_lossy(&out.expect("invoke")).into_owned()
        })
    };
    let take = run(taker, format!("updif {o} lease b a -"));
    let release = run(releaser, format!("rmif {o} lease a -"));
    (take.join().expect("take"), release.join().expect("release"))
}

/// Exactly one of the two succeeds, and the lease is what that one left.
async fn lease_race(taker: &Fx, releaser: &Fx, n: &str) {
    let home = taker.p("rc-home");
    taker.seed(&home, json!({"a":"1"})).await;
    for i in 0..200 {
        let o = taker.p(&format!("rc-{i}"));
        taker.seed(&o, json!({"lease":"a","k":"1"})).await;
        let (take, release) = take_and_release(taker, releaser, &home, &o);
        match (take.as_str(), release.as_str()) {
            ("ok", lost) if code(lost) == "precondition-failed" => {
                assert_eq!(taker.members(&o).await, json!({"lease":"b","k":"1"}), "[{n}] round {i}");
            }
            (lost, "ok") if code(lost) == "precondition-failed" => {
                assert_eq!(taker.members(&o).await, json!({"k":"1"}), "[{n}] round {i}");
            }
            other => panic!("[{n}] round {i}: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_compares_and_removes_in_one_step() {
    for b in backends() {
        let fx = lease_fx(b.store.clone(), false, None).await;
        lease_race(&fx, &fx, b.name).await;
    }
}

/// The two calls on two hosts over one PostgreSQL database, each with its own node's coordinator, so the
/// lock that holds them apart is the cross-node one.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn remove_at_if_compares_and_removes_in_one_step_across_two_hosts() {
    use crate::pg::test_support as ts;
    let (backends, mut spare) = crate::tests::grants_tests::backends_with_spare(2);
    for _guard in backends.into_iter().filter(|b| b.name == "postgres") {
        let url = std::env::var("RESTACT_DATABASE_URL").expect("the PostgreSQL URL");
        let mut budget = spare.take().expect("two spare node budgets");
        let first = ts::connect_in(budget.split(ts::POOLS_WEIGHT), &url).expect("node one");
        let second = ts::connect_in(budget, &url).expect("node two");
        let one = Fx::build(first.store.clone(), false, None, None, true, false, Some(first.coordinator.clone())).await;
        let root = Some(one.root.clone());
        let two =
            Fx::build(second.store.clone(), false, None, root, true, false, Some(second.coordinator.clone())).await;
        install_lease_verbs(&one);
        install_lease_verbs(&two);
        lease_race(&one, &two, "two hosts").await;
    }
}

// ---------------------------------------------------------------------------------------------
// The WIT import `remove-at-if`
// ---------------------------------------------------------------------------------------------

/// The probe importing the function deploys at both levels; the call answers per level, and a removal stays
/// after a trap.
#[tokio::test(flavor = "multi_thread")]
async fn vrw_a_wasm_verb_removes_conditionally_through_the_wit_import() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::for_probe(b.store.clone(), atomic).await;
            fx.deploy_probe(&wasm, "wrun", "action", None).await;
            let (home, far) = (fx.p("wc-home"), fx.p("wc-far"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed(&far, json!({"lease":"me","note":"x","k":"1"})).await;
            let ops = format!(
                "rmatif {far} lease you -\nrmatif {far} lease - -\nrmatif {far} note me lease\nrmatif {far} lease me -"
            );
            let out = fx.probe("bob", "wrun", VerbKind::Action, &home, &ops).expect("invoke");
            if atomic {
                assert_eq!(codes(&out), ["unsupported-consistency"; 4], "[{n}] {out:?}");
                assert_eq!(fx.members(&far).await, json!({"lease":"me","note":"x","k":"1"}), "[{n}]");
                continue;
            }
            assert_eq!(codes(&out), ["precondition-failed", "precondition-failed", "ok", "ok"], "[{n}] {out:?}");
            assert_eq!(fx.members(&far).await, json!({"k":"1"}), "[{n}]");
            let err = fx.probe("bob", "wrun", VerbKind::Action, &home, &format!("rmatif {home} a 1 -\ntrap"));
            assert!(err.is_err(), "[{n}] the component traps");
            assert_eq!(fx.members(&home).await, json!({}), "[{n}] the removal stays");
        }
    }
}
