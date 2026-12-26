//! ADR-0173 D7: `set-subject` / `set-subject-at` write the REAL subject of the frame's runs-as principal as
//! a string, through the same host path as `set` / `set-at` of that string.
//!
//! The verb under test is `examples/obj-probe` (`setsubject`, `setsubjectat`; its `multi` command renders a
//! refused line as `ERR:<code>:<message>`); one JavaScript and one Python cell cover the basic write. The
//! lifecycle hooks are JS verbs that count their runs. Every Wasm cell runs in process on each store backend
//! and under `RESTACT_ISOLATION=process`, at both consistency levels.
//!
//! One filter selects the file: `cargo test -p restactd --lib set_subject_`.
//!
//! Not driven: the connector birth rule, the secrets mount and the governed-creation gate are executor
//! settings that a worker takes from its own environment, so those differential rows run in process only.
//! `MAX_FOREIGN_PATHS` is driven (33 distinct foreign objects under atomic invocation).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::events::EventBus;
use crate::store::{Attrs, MemStore, Store};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::test_support::pw;
use crate::wasm_exec::WasmtimeExecutor;

pub(crate) const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
pub(crate) const PY_REL: &str = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";

pub(crate) const ANON_RW: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#;
pub(crate) const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

/// The scope a caller carries to let a verb store their real subject.
pub(crate) const CONSENT_SCOPE: &str = "identity:disclose";

fn consenting(sub: &str) -> String {
    crate::tests::grants_tests::token_with(sub, json!({"scope": CONSENT_SCOPE}))
}

/// An executor whose host discloses real subjects (no identity key, no pairwise values).
fn disclosing_executor(store: &Arc<dyn Store>) -> WasmtimeExecutor {
    let coordinator: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let key = crate::page_token::server_key(store.as_ref()).expect("page-token key");
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/test-compile-cache").to_string();
    let cache = crate::compile_cache::CompileCacheConfig::resolve(move |k| {
        (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.clone())
    })
    .ok()
    .flatten();
    let ic = crate::identity::IdentityConfig { key: None, disclose_real: true, claims: Vec::new() };
    WasmtimeExecutor::with_backends_and_cache(
        store.clone(),
        coordinator,
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Worker,
        cache,
        key,
        ic,
        crate::wasi_limits::WasiLimits::default(),
        crate::wasm_exec::component_charge::default_bound(),
    )
    .expect("executor")
}

pub(crate) fn root_path(rel: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
}

pub(crate) fn have_probe() -> Option<Vec<u8>> {
    let b = std::fs::read(root_path(PROBE_REL)).ok();
    if b.is_none() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
    }
    b
}

pub(crate) fn have_runner() -> Option<String> {
    let p = root_path(RUNNER_REL);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

// ---- the fixture ---------------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
pub(crate) struct Cfg {
    pub(crate) atomic: bool,
    pub(crate) governed: bool,
    /// ADR-0094 connector prefix `ws/{ws}/connectors`.
    pub(crate) connector: bool,
    /// ADR-0087 secrets mount pattern `ws/{ws}/secrets/{name}`.
    pub(crate) mount: bool,
    /// `RESTACT_IDENTITY_DISCLOSE_REAL=1`: verbs read and write real subjects.
    pub(crate) disclose: bool,
}

impl Cfg {
    fn gated(self) -> bool {
        self.governed || self.connector || self.mount
    }
}

pub(crate) enum Where {
    Store(Arc<dyn Store>),
    /// `RESTACT_ISOLATION=process`: the real host binary as the worker, over an `FsStore`.
    /// The object-count cap of the worker's store, if any.
    Process(Option<u64>),
}

pub(crate) struct Resp {
    pub(crate) status: StatusCode,
    pub(crate) text: String,
}

pub(crate) struct Fx {
    pub(crate) st: Arc<AppState>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) bus: Arc<EventBus>,
    pub(crate) root: String,
    /// alice, bob and carol hold the consent scope; eve and fay do not.
    pub(crate) alice_s: String,
    pub(crate) bob_s: String,
    pub(crate) carol_s: String,
    pub(crate) eve_s: String,
    pub(crate) fay_s: String,
    pub(crate) alice: String,
    pub(crate) bob: String,
    pub(crate) carol: String,
    pub(crate) eve: String,
    pub(crate) fay: String,
    _dir: Option<tempfile::TempDir>,
    /// Keeps a backend's data directory alive for the fixture's life.
    pub(crate) _guard: Option<Box<dyn std::any::Any>>,
}

/// `(code, message)` of an `ERR:<code>:<message>` line; `(line, "")` for any other line.
pub(crate) fn split(line: &str) -> (String, String) {
    match line.strip_prefix("ERR:") {
        Some(r) => {
            let (c, m) = r.split_once(':').unwrap_or((r, ""));
            (c.to_string(), m.to_string())
        }
        None => (line.to_string(), String::new()),
    }
}

pub(crate) fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

impl Fx {
    pub(crate) async fn build(probe: &[u8], runner: &str, w: Where, cfg: Cfg) -> Option<Fx> {
        let (store, dir, process_exe): (Arc<dyn Store>, Option<tempfile::TempDir>, Option<std::path::PathBuf>) = match w
        {
            Where::Store(s) => (s, None, None),
            Where::Process(cap) => {
                let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
                    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                        panic!("RESTACT_REQUIRE_JS=1 but the restactd binary could not be built");
                    }
                    return None;
                };
                let d = tempfile::tempdir().expect("tempdir");
                let s: Arc<dyn Store> = Arc::new(
                    crate::store::FsStore::open_with_object_cap(crate::store::fs_store_root(d.path()), cap)
                        .expect("FsStore"),
                );
                (s, Some(d), Some(host))
            }
        };
        let mut inner = if cfg.disclose {
            disclosing_executor(&store)
        } else {
            WasmtimeExecutor::new(store.clone()).expect("executor")
        };
        inner.set_atomic_invocation(cfg.atomic);
        inner.set_governed_creation(cfg.governed);
        if cfg.connector {
            inner.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
        }
        if cfg.mount {
            inner.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
        }
        let bus = inner.event_bus();
        let st = match process_exe {
            None => crate::tests::http_tests::mk_state(Arc::new(inner), Some(SECRET.to_vec()), Default::default()),
            Some(host) => {
                let mut pe = crate::process_exec::ProcessExecutor::new(
                    inner,
                    Some(dir.as_ref().expect("dir").path().to_str().expect("utf8").to_string()),
                )
                .expect("process executor");
                pe.with_test_compile_child();
                pe.set_exe(host);
                pe.set_confinement(None);
                crate::tests::http_tests::mk_state(Arc::new(pe), Some(SECRET.to_vec()), Default::default())
            }
        };
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store.clone();
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag: String = uniq("ss").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let (alice_s, bob_s, carol_s, eve_s, fay_s) =
            (uniq("alice"), uniq("bob"), uniq("carol"), uniq("eve"), uniq("fay"));
        let fx = Fx {
            st,
            store,
            bus,
            root: format!("ss{tag}"),
            alice: consenting(&alice_s),
            bob: consenting(&bob_s),
            carol: consenting(&carol_s),
            eve: token(&eve_s),
            fay: token(&fay_s),
            alice_s,
            bob_s,
            carol_s,
            eve_s,
            fay_s,
            _dir: dir,
            _guard: None,
        };
        for (verb, kind, extra) in [
            ("run", "action", "&object=allow"),
            ("frun", "function", "&object=allow"),
            ("nogrant", "action", "&object=deny"),
            ("owner", "action", "&object=allow&runs_as=owner"),
            ("ownerc", "action", "&object=allow&runs_as=owner&calls=*:run"),
        ] {
            let q = format!("verb={}/{{id}}:{verb}&kind={kind}&exec=public&wall_ms=30000{extra}", fx.root);
            let r = fx
                .call("POST", &format!("modules?{q}"), Some(&fx.alice), Some("application/wasm"), probe.to_vec())
                .await;
            assert_eq!(
                r.status,
                StatusCode::CREATED,
                "deploy obj-probe as {verb}: rebuild it with scripts/build-examples.sh ({})",
                r.text
            );
        }
        // A final property (writable once), declared on every `{root}/{id}`.
        let q = format!("verb={}/{{id}}:decl&kind=action&exec=public&lang=text/javascript&wall_ms=30000", fx.root);
        let r = fx
            .call(
                "POST",
                &format!("modules?{q}"),
                Some(&fx.alice),
                Some("text/javascript"),
                br#"function invoke(i){ return "ok"; }"#.to_vec(),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy the declaring verb: {}", r.text);
        let props = r#"{"dataProperties":[{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]}"#;
        let r = fx
            .call(
                "PUT",
                &format!("{}/{{id}}:decl/props", fx.root),
                Some(&fx.alice),
                Some("application/json"),
                props.as_bytes().to_vec(),
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "declare props: {}", r.text);
        fx.hooks().await;
        Some(fx)
    }

    pub(crate) fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    /// Outside the hooked `{root}/{id}` pattern, so a hook's own write fires no hook.
    pub(crate) fn log(&self) -> String {
        format!("{}log/runs", self.root)
    }

    pub(crate) async fn call(
        &self,
        method: &str,
        path: &str,
        who: Option<&str>,
        ctype: Option<&str>,
        body: Vec<u8>,
    ) -> Resp {
        let mut b = Request::builder().method(method).uri(format!("/act/{path}"));
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body)).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, text: String::from_utf8_lossy(&bytes).to_string() }
    }

    pub(crate) async fn put_json(&self, path: &str, body: &str) {
        let r = self.call("PUT", path, Some(&self.alice), Some("application/json"), body.as_bytes().to_vec()).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.text
        );
    }

    /// An object alice owns, with this policy and members.
    pub(crate) async fn seed(&self, path: &str, policy: &str, members: Value) {
        let mut m = members;
        m["$policy"] = serde_json::from_str(policy).expect("policy json");
        self.put_json(path, &m.to_string()).await;
    }

    pub(crate) async fn hooks(&self) {
        let log = self.log();
        self.put_json(&log, r#"{"x":"1","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#).await;
        for (hook, prefix) in [("onCreate", "c_"), ("onChange", "h_")] {
            let src = format!(
                r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var k="{prefix}"+String(e.object||"direct").replace(/[^A-Za-z0-9]/g,"_"); var n=Number(obj.getAt("{log}",k)||"0")+1; obj.setAt("{log}",k,String(n)); return "ran"; }}"#
            );
            let q = format!(
                "verb={}/{{id}}:{hook}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
                self.root
            );
            let r = self
                .call("POST", &format!("modules?{q}"), Some(&self.bob), Some("text/javascript"), src.into_bytes())
                .await;
            assert_eq!(r.status, StatusCode::CREATED, "deploy {hook}: {}", r.text);
        }
    }

    /// The raw answer of one invocation: a function is a GET with the input in the query, an action a POST.
    pub(crate) async fn run_raw(&self, who: Option<&str>, verb: &str, path: &str, ops: &str) -> Resp {
        let input = format!("multi\n{ops}");
        if verb == "frun" {
            self.call("GET", &format!("{path}:{verb}?input={}", enc(&input)), who, None, Vec::new()).await
        } else {
            self.call("POST", &format!("{path}:{verb}"), who, None, input.into_bytes()).await
        }
    }

    /// One answer line per command; the invocation itself must succeed.
    pub(crate) async fn run(&self, who: Option<&str>, verb: &str, path: &str, ops: &str) -> Vec<String> {
        let r = self.run_raw(who, verb, path, ops).await;
        assert_eq!(r.status, StatusCode::OK, "invoke {path}:{verb}: {}\nops:\n{ops}", r.text);
        r.text.lines().map(String::from).collect()
    }

    pub(crate) async fn get(&self, who: &str, path: &str) -> Resp {
        self.call("GET", path, Some(who), None, Vec::new()).await
    }

    pub(crate) fn attrs(&self, path: &str) -> Attrs {
        self.store.get_attrs(path).unwrap_or_default()
    }

    pub(crate) fn event_names(&self, path: &str) -> Vec<String> {
        self.bus.subscribe(path, 0).0.iter().map(|e| e.name.clone()).collect()
    }

    /// `(onCreate, onChange)` hook runs for `path`.
    pub(crate) async fn runs(&self, path: &str) -> (u64, u64) {
        let r = self.get(&self.alice, &self.log()).await;
        let log: Value = serde_json::from_str(&r.text).unwrap_or(Value::Null);
        let key = path.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let n = |p: &str| log[format!("{p}{key}")].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        (n("c_"), n("h_"))
    }

    /// Events on the topic and hook runs so far; compare two of these to see what happened between.
    pub(crate) async fn mark(&self, path: &str) -> (usize, (u64, u64)) {
        (self.event_names(path).len(), self.runs(path).await)
    }

    /// The value of `for` as the owner reads it over the data plane.
    pub(crate) async fn for_of(&self, path: &str) -> Option<String> {
        let r = self.get(&self.alice, path).await;
        let v: Value = serde_json::from_str(&r.text).unwrap_or(Value::Null);
        v["for"].as_str().map(String::from)
    }

    /// A policy that lets `prop:for` read and `bob` write.
    pub(crate) fn prop_for_policy(&self) -> String {
        format!(r#"{{"read":["owner","prop:for"],"write":["owner","sub:{}"],"delete":["owner"]}}"#, self.bob_s)
    }
}

/// Every lane the Wasm cells run in: each store backend in process, or the process-isolated worker.
pub(crate) async fn lanes(probe: &[u8], runner: &str, process: bool, cfg: Cfg) -> Vec<(String, Fx)> {
    let mut out = Vec::new();
    if process {
        if let Some(fx) = Fx::build(probe, runner, Where::Process(None), cfg).await {
            out.push((format!("process atomic={}", cfg.atomic), fx));
        }
    } else {
        for b in backends() {
            let mut fx =
                Fx::build(probe, runner, Where::Store(b.store.clone()), cfg).await.expect("in-process fixture");
            let name = format!("{} atomic={}", b.name, cfg.atomic);
            fx._guard = Some(Box::new(b));
            out.push((name, fx));
        }
    }
    out
}

pub(crate) fn refused(r: &Resp) -> bool {
    !r.status.is_success()
}

// ---- behaviour -----------------------------------------------------------------------------------

/// The REAL subject is written as a string (never the pairwise value), and `prop:for` then admits exactly
/// that caller over the data plane.
async fn core_real_subject(fx: &Fx, n: &str) {
    let (home, other) = (fx.p("rs"), fx.p("rs-other"));
    let pol = fx.prop_for_policy();
    fx.seed(&home, &pol, json!({"a":"1"})).await;
    fx.seed(&other, &pol, json!({"a":"1"})).await;
    assert!(
        refused(&fx.get(&fx.bob, &home).await),
        "[{n}] control: bob does not read the object before `for` names him"
    );

    let out = fx.run(Some(&fx.bob), "run", &home, "setsubject for\ngett for").await;
    assert_eq!(
        out,
        ["ok".to_string(), format!("text:{}", fx.bob_s)],
        "[{n}] set-subject writes bob's real subject as text: {out:?}"
    );
    let written = fx.for_of(&home).await.unwrap_or_default();
    assert_eq!(written, fx.bob_s, "[{n}] the stored value is the real subject, exactly");
    for owner in [&fx.alice_s, &fx.bob_s, &fx.carol_s] {
        assert_ne!(
            written,
            pw(fx.store.as_ref(), owner, &fx.bob_s),
            "[{n}] the stored value is not the pairwise subject under owner {owner}"
        );
    }
    assert_eq!(fx.get(&fx.bob, &home).await.status, StatusCode::OK, "[{n}] prop:for now admits bob");
    assert!(
        refused(&fx.get(&fx.carol, &home).await),
        "[{n}] control: carol, whom `for` does not name, is still refused"
    );

    let out = fx.run(Some(&fx.bob), "run", &home, &format!("setsubjectat {other} for")).await;
    assert_eq!(out, ["ok"], "[{n}] set-subject-at: {out:?}");
    assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.bob_s, "[{n}] set-subject-at stores the real subject");
    assert_eq!(fx.get(&fx.bob, &other).await.status, StatusCode::OK, "[{n}] prop:for admits bob at the foreign object");
    assert!(refused(&fx.get(&fx.carol, &other).await), "[{n}] control: carol refused at the foreign object");

    // A different caller of the same verb writes their own name.
    let third = fx.p("rs-carol");
    let cpol = format!(r#"{{"read":["owner","prop:for"],"write":["owner","sub:{}"],"delete":["owner"]}}"#, fx.carol_s);
    fx.seed(&third, &cpol, json!({"a":"1"})).await;
    assert_eq!(fx.run(Some(&fx.carol), "run", &third, "setsubject for").await, ["ok"], "[{n}] carol");
    assert_eq!(
        fx.for_of(&third).await.unwrap_or_default(),
        fx.carol_s,
        "[{n}] carol's call writes carol's subject, not bob's"
    );
}

/// A `runs_as=owner` frame writes the owner's real subject; the frame's originator is not written.
async fn core_runs_as_owner(fx: &Fx, n: &str) {
    let (home, other) = (fx.p("ro"), fx.p("ro-other"));
    let pol = fx.prop_for_policy();
    fx.seed(&home, &pol, json!({"a":"1"})).await;
    fx.seed(&other, &pol, json!({"a":"1"})).await;
    let out = fx.run(Some(&fx.bob), "owner", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
    assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
    for path in [&home, &other] {
        let v = fx.for_of(path).await.unwrap_or_default();
        assert_eq!(v, fx.alice_s, "[{n}] {path}: the owner's real subject is written");
        assert_ne!(v, fx.bob_s, "[{n}] {path}: not the originator's");
    }
    assert!(
        refused(&fx.get(&fx.bob, &home).await),
        "[{n}] control: `for` names alice, so bob (the invoker) is not admitted"
    );
    // Control: the unswitched verb writes the caller's own name.
    let own = fx.p("ro-own");
    fx.seed(&own, &pol, json!({"a":"1"})).await;
    assert_eq!(fx.run(Some(&fx.bob), "run", &own, "setsubject for").await, ["ok"], "[{n}]");
    assert_eq!(fx.for_of(&own).await.unwrap_or_default(), fx.bob_s, "[{n}] control: a plain action writes bob");
}

/// A `function` frame is refused with `forbidden-side-effect` and writes nothing.
async fn core_function(fx: &Fx, n: &str) {
    let (home, other) = (fx.p("fn"), fx.p("fn-other"));
    let pol = fx.prop_for_policy();
    fx.seed(&home, &pol, json!({"a":"1"})).await;
    fx.seed(&other, &pol, json!({"a":"1"})).await;
    let (before, before_o) = (fx.attrs(&home), fx.attrs(&other));
    let out = fx.run(Some(&fx.bob), "frun", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
    assert_eq!(out.len(), 2, "[{n}] {out:?}");
    for l in &out {
        assert_eq!(split(l).0, "forbidden-side-effect", "[{n}] {l}");
    }
    assert_eq!((fx.attrs(&home), fx.attrs(&other)), (before, before_o), "[{n}] a function writes nothing");
}

/// The write fires `onCreate` on a creation and `onChange` on a change: the hook and the auto-published event.
async fn core_hooks_and_events(fx: &Fx, n: &str) {
    let (home, fresh) = (fx.p("hk-home"), fx.p("hk-new"));
    // No `prop:` read matcher: writing `for` under one is an authorization change, whose events replay withholds (ADR-0158).
    // The hooks' registrant (bob) must read the object or the hook is skipped (ADR-0120 D8).
    let pol = format!(r#"{{"read":["owner","sub:{0}"],"write":["owner","sub:{0}"],"delete":["owner"]}}"#, fx.bob_s);
    fx.seed(&home, &pol, json!({"for":"someone-else"})).await;
    let m = fx.mark(&home).await;
    assert_eq!(fx.run(Some(&fx.bob), "run", &home, "setsubject for").await, ["ok"], "[{n}]");
    let now = fx.mark(&home).await;
    assert_eq!(fx.event_names(&home).split_at(m.0).1, ["onChange"], "[{n}] the bound write publishes one onChange");
    assert_eq!((now.1 .0 - m.1 .0, now.1 .1 - m.1 .1), (0, 1), "[{n}] and fires the onChange hook once");

    // A creation at a foreign path.
    let m = fx.mark(&fresh).await;
    assert_eq!(fx.run(Some(&fx.bob), "run", &home, &format!("setsubjectat {fresh} for")).await, ["ok"], "[{n}]");
    let now = fx.mark(&fresh).await;
    assert_eq!(fx.event_names(&fresh).split_at(m.0).1, ["onCreate"], "[{n}] a creation publishes onCreate");
    assert_eq!((now.1 .0 - m.1 .0, now.1 .1 - m.1 .1), (1, 0), "[{n}] and fires the onCreate hook once");
    // bob created it, so bob owns it and is the one who reads it.
    let made: Value = serde_json::from_str(&fx.get(&fx.bob, &fresh).await.text).unwrap_or(Value::Null);
    assert_eq!(made["for"].as_str(), Some(fx.bob_s.as_str()), "[{n}] the created object holds the real subject");

    // A foreign change.
    assert_eq!(fx.run(Some(&fx.bob), "run", &home, &format!("setat {fresh} for zzz")).await, ["ok"], "[{n}] setup");
    let m = fx.mark(&fresh).await;
    assert_eq!(fx.run(Some(&fx.bob), "run", &home, &format!("setsubjectat {fresh} for")).await, ["ok"], "[{n}]");
    let now = fx.mark(&fresh).await;
    assert_eq!(fx.event_names(&fresh).split_at(m.0).1, ["onChange"], "[{n}] a foreign change publishes onChange");
    assert_eq!((now.1 .0 - m.1 .0, now.1 .1 - m.1 .1), (0, 1), "[{n}] and fires the onChange hook once");
}

/// The write commits on return; under atomic invocation a trap discards it, the bound write and the foreign one.
async fn core_commit_and_trap(fx: &Fx, atomic: bool, n: &str) {
    let pol = fx.prop_for_policy();
    let (home, other) = (fx.p("tr-home"), fx.p("tr-other"));
    fx.seed(&home, &pol, json!({"a":"1"})).await;
    fx.seed(&other, &pol, json!({"a":"1"})).await;
    let out = fx.run(Some(&fx.bob), "run", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
    assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
    assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.bob_s, "[{n}] the bound write committed on return");
    assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.bob_s, "[{n}] the foreign write committed on return");
    if !atomic {
        return;
    }
    let (home2, other2) = (fx.p("tr-home2"), fx.p("tr-other2"));
    fx.seed(&home2, &pol, json!({"a":"1"})).await;
    fx.seed(&other2, &pol, json!({"a":"1"})).await;
    let (b1, b2) = (fx.attrs(&home2), fx.attrs(&other2));
    let r = fx.run_raw(Some(&fx.bob), "run", &home2, &format!("setsubject for\nsetsubjectat {other2} for\ntrap")).await;
    assert!(
        refused(&r) && r.text.contains("probe-trap"),
        "[{n}] the invocation trapped (else the cell is vacuous): {} {}",
        r.status,
        r.text
    );
    assert_eq!(
        (fx.attrs(&home2), fx.attrs(&other2)),
        (b1, b2),
        "[{n}] atomic invocation discards the whole write set on a trap"
    );
    assert!(
        fx.for_of(&home2).await.is_none() && fx.for_of(&other2).await.is_none(),
        "[{n}] nothing of the trapped invocation persists"
    );
}

/// A hook frame runs as its registrant (bob deploys the hook, alice fires it): `set-subject` there writes bob's
/// real subject. The hook is the probe on its own pattern, running the object's `hook-ops`.
async fn core_hook_frame(fx: &Fx, n: &str) {
    let child = format!("{}/hf/child", fx.root);
    let probe = std::fs::read(root_path(PROBE_REL)).expect("probe");
    let q = format!("verb={}/hf/{{id}}:onCreate&kind=action&exec=public&object=allow&wall_ms=30000", fx.root);
    let r = fx.call("POST", &format!("modules?{q}"), Some(&fx.bob), Some("application/wasm"), probe).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy the probe as a hook: {}", r.text);
    // The hook (bob) reads its `hook-ops`, so bob is a reader.
    let pol = format!(r#"{{"read":["owner","sub:{0}"],"write":["owner","sub:{0}"],"delete":["owner"]}}"#, fx.bob_s);
    fx.put_json(&child, &format!(r#"{{"hook-ops":"setsubject for","$policy":{pol}}}"#)).await;
    let v = fx.for_of(&child).await.unwrap_or_default();
    assert_eq!(v, fx.bob_s, "[{n}] the hook frame writes its registrant's real subject");
    assert_ne!(v, fx.alice_s, "[{n}] not the writer who fired it");
}

async fn behaviour(process: bool) {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for (n, fx) in lanes(&probe, &runner, process, Cfg { atomic, ..Cfg::default() }).await {
            core_real_subject(&fx, &n).await;
            core_runs_as_owner(&fx, &n).await;
            core_function(&fx, &n).await;
            core_hooks_and_events(&fx, &n).await;
            core_commit_and_trap(&fx, atomic, &n).await;
            core_hook_frame(&fx, &n).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_behaviour_in_process() {
    behaviour(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_behaviour_under_process_isolation() {
    behaviour(true).await;
}

// ---- JavaScript and Python -----------------------------------------------------------------------

pub(crate) const JS_SRC: &str =
    "function invoke(i){ try { obj.setSubject('for'); return 'ok'; } catch(e){ return 'ERR:'+String(e); } }";
pub(crate) const PY_SRC: &str = "def invoke(i):\n    try:\n        obj.set_subject('for')\n        return 'ok'\n    except Exception as e:\n        return 'ERR:' + str(e)\n";

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_javascript_and_python_write_the_real_subject() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    let py = root_path(PY_REL);
    let have_py = py.exists();
    if !have_py {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Py, "py_runner.wasm");
    }
    for atomic in [false, true] {
        for (n, fx) in lanes(&probe, &runner, false, Cfg { atomic, ..Cfg::default() }).await {
            if have_py {
                crate::bootstrap::bootstrap_py_runner(&fx.st, py.to_str().expect("utf8"));
            }
            for (lang, ct, src) in [("js", "text/javascript", JS_SRC), ("py", "text/x-python", PY_SRC)] {
                if lang == "py" && !have_py {
                    continue;
                }
                let q = format!(
                    "verb={}/{{id}}:{lang}v&kind=action&exec=public&object=allow&wall_ms=30000&lang={ct}",
                    fx.root
                );
                let r =
                    fx.call("POST", &format!("modules?{q}"), Some(&fx.alice), Some(ct), src.as_bytes().to_vec()).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {lang}: {}", r.text);
                let home = fx.p(&format!("{lang}-home"));
                fx.seed(&home, &fx.prop_for_policy(), json!({"a":"1"})).await;
                let r = fx.call("POST", &format!("{home}:{lang}v"), Some(&fx.bob), None, b"go".to_vec()).await;
                assert_eq!((r.status, r.text.trim_matches('"')), (StatusCode::OK, "ok"), "[{n}] {lang}: {}", r.text);
                assert_eq!(
                    fx.for_of(&home).await.unwrap_or_default(),
                    fx.bob_s,
                    "[{n}] {lang}: the real subject is stored"
                );
                assert_eq!(fx.get(&fx.bob, &home).await.status, StatusCode::OK, "[{n}] {lang}: prop:for admits bob");
                assert!(refused(&fx.get(&fx.carol, &home).await), "[{n}] {lang}: control: carol refused");
            }
        }
    }
}

// ---- the anonymous differential ------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Need {
    Default,
    Governed,
    Connector,
    Mount,
    /// Only meaningful under atomic invocation.
    Atomic,
}

/// What a `set`/`set-at` of the string `""` by the anonymous caller does on the fixture.
#[derive(Clone, Copy, Debug)]
enum Expect {
    Ok,
    Err(&'static str),
}

#[derive(Clone, Copy, Debug)]
enum Case {
    BoundOk,
    AtOk,
    AtCreate,
    NoGrantBound,
    NoGrantAt,
    FunctionBound,
    FunctionAt,
    Final,
    NonReader,
    Size,
    ReservedName,
    ReservedPath,
    NulPath,
    LongPath,
    Mount,
    Governed,
    Connector,
    Foreign33,
}

const CASES: [(Case, Need, Expect); 18] = [
    (Case::BoundOk, Need::Default, Expect::Ok),
    (Case::AtOk, Need::Default, Expect::Ok),
    (Case::AtCreate, Need::Default, Expect::Ok),
    (Case::NoGrantBound, Need::Default, Expect::Err("forbidden")),
    (Case::NoGrantAt, Need::Default, Expect::Err("forbidden")),
    (Case::FunctionBound, Need::Default, Expect::Err("forbidden-side-effect")),
    (Case::FunctionAt, Need::Default, Expect::Err("forbidden-side-effect")),
    (Case::Final, Need::Default, Expect::Err("property-final")),
    (Case::NonReader, Need::Default, Expect::Err("not-found")),
    (Case::Size, Need::Default, Expect::Err("object-too-large")),
    (Case::ReservedName, Need::Default, Expect::Err("forbidden")),
    (Case::ReservedPath, Need::Default, Expect::Err("forbidden")),
    (Case::NulPath, Need::Default, Expect::Err("invalid-input")),
    (Case::LongPath, Need::Default, Expect::Err("invalid-input")),
    (Case::Mount, Need::Mount, Expect::Err("forbidden")),
    (Case::Governed, Need::Governed, Expect::Err("forbidden")),
    (Case::Connector, Need::Connector, Expect::Err("connector-birth-ungoverned")),
    (Case::Foreign33, Need::Atomic, Expect::Err("object-too-large")),
];

struct Plan {
    verb: &'static str,
    seeds: Vec<(String, String)>,
    /// Commands run first, identically for both variants; each must answer `ok`.
    prefix: Vec<String>,
    /// `None`: the verb's bound object (`{p}home`).
    target: Option<String>,
    name: String,
    /// Paths whose attributes, events and hook runs must not move for the `set-subject` variant.
    watch: Vec<String>,
}

fn seed(path: &str, pol: &str) -> (String, String) {
    (path.to_string(), format!(r#"{{"a":"1","$policy":{pol}}}"#))
}

/// `p` is this variant's path prefix; `ws` its workspace segment for the mount and connector patterns.
fn plan(c: Case, p: &str, ws: &str) -> Plan {
    let home = format!("{p}home");
    let other = format!("{p}other");
    let base = |verb: &'static str, target: Option<String>, seed_target: bool| {
        let mut seeds = vec![seed(&home, ANON_RW)];
        if let (Some(t), true) = (&target, seed_target) {
            seeds.push(seed(t, ANON_RW));
        }
        let mut watch = vec![home.clone()];
        watch.extend(target.clone());
        Plan { verb, seeds, prefix: vec![], target, name: "who".into(), watch }
    };
    match c {
        Case::BoundOk => base("run", None, false),
        Case::AtOk => base("run", Some(other), true),
        Case::AtCreate => base("run", Some(format!("{p}created")), false),
        Case::NoGrantBound => base("nogrant", None, false),
        Case::NoGrantAt => base("nogrant", Some(other), true),
        Case::FunctionBound => base("frun", None, false),
        Case::FunctionAt => base("frun", Some(other), true),
        Case::Final => {
            let mut pl = base("run", None, false);
            pl.seeds = vec![(home.clone(), format!(r#"{{"once":"set","$policy":{ANON_RW}}}"#))];
            pl.name = "once".into();
            pl
        }
        Case::NonReader => {
            let hidden = format!("{p}hidden");
            let mut pl = base("run", Some(hidden.clone()), false);
            pl.seeds = vec![seed(&home, ANON_RW), seed(&hidden, OWNER_ONLY)];
            pl
        }
        Case::Size => {
            // 1020 members and the policy, then two fillers in one invocation: the next name is over the key cap.
            let mut members = serde_json::Map::new();
            for i in 0..1020 {
                members.insert(format!("m{i}"), json!("v"));
            }
            members.insert("$policy".into(), serde_json::from_str(ANON_RW).unwrap());
            let mut pl = base("run", None, false);
            pl.seeds = vec![(home.clone(), Value::Object(members).to_string())];
            pl.prefix = (0..2).map(|i| format!("set fill{i} x")).collect();
            pl.name = "overflow".into();
            pl.watch = vec![];
            pl
        }
        Case::ReservedName => {
            let mut pl = base("run", None, false);
            pl.name = "$owner".into();
            pl
        }
        Case::ReservedPath => base("run", Some("@shared/x".into()), false),
        Case::NulPath => base("run", Some("a\u{0}b".into()), false),
        Case::LongPath => base("run", Some("a".repeat(1025)), false),
        Case::Mount => {
            let mut pl = base("run", Some(format!("ws/{ws}/secrets/k")), false);
            pl.name = "value".into();
            pl
        }
        Case::Governed => base("run", Some(format!("{p}gnew")), false),
        Case::Connector => base("run", Some(format!("ws/{ws}/connectors/c")), false),
        Case::Foreign33 => {
            let mut pl = base("run", Some(format!("{p}f32")), true);
            for i in 0..32 {
                pl.seeds.push(seed(&format!("{p}f{i}"), ANON_RW));
            }
            pl.prefix = (0..32).map(|i| format!("setat {p}f{i} who ")).collect();
            pl
        }
    }
}

fn ops(pl: &Plan, subject: bool) -> String {
    let last = match (&pl.target, subject) {
        (None, false) => format!("set {} ", pl.name),
        (None, true) => format!("setsubject {}", pl.name),
        (Some(t), false) => format!("setat {t} {} ", pl.name),
        (Some(t), true) => format!("setsubjectat {t} {}", pl.name),
    };
    let mut lines = pl.prefix.clone();
    lines.push(last);
    lines.join("\n")
}

/// The same answer with this variant's path prefix and workspace segment named, so two variants compare.
fn norm(s: &str, p: &str, ws: &str) -> String {
    s.replace(p, "<p>").replace(ws, "<ws>")
}

async fn core_differential(fx: &Fx, cfg: Cfg, n: &str, baseline_only: bool) {
    eprintln!("differential lane {n} governed={} connector={} mount={}", cfg.governed, cfg.connector, cfg.mount);
    let mut ran = 0;
    for (case, need, expect) in CASES {
        let wanted = match need {
            Need::Default => !cfg.gated(),
            Need::Atomic => !cfg.gated() && cfg.atomic,
            Need::Governed => cfg.governed,
            Need::Connector => cfg.connector,
            Need::Mount => cfg.mount,
        };
        if !wanted {
            continue;
        }
        ran += 1;
        let label = format!("[{n}] {case:?}");
        let mut baseline = None;
        // The baseline (`set`/`set-at` of "") runs first on its own objects, then `set-subject` on identical ones.
        for (variant, subject) in [("a", false), ("b", true)] {
            if subject && baseline_only {
                break;
            }
            let tag = format!("{}{variant}", format!("{case:?}").to_lowercase());
            let p = format!("{}/{tag}-", fx.root);
            let ws = format!("{}{tag}", fx.root);
            let pl = plan(case, &p, &ws);
            for (path, body) in &pl.seeds {
                fx.put_json(path, body).await;
            }
            let before: Vec<Attrs> = pl.watch.iter().map(|w| fx.attrs(w)).collect();
            let mut marks = Vec::new();
            for w in &pl.watch {
                marks.push(fx.mark(w).await);
            }
            let r = fx.run_raw(None, pl.verb, &format!("{p}home"), &ops(&pl, subject)).await;
            let lines: Vec<&str> = r.text.lines().collect();
            let (code, msg) = if matches!(case, Case::Final) {
                // A refused `final` write ends the invocation, so the refusal is the response itself.
                assert_eq!(r.status, StatusCode::CONFLICT, "{label} {variant}: {}", r.text);
                let problem: Value = serde_json::from_str(&r.text).expect("a problem body");
                let text = |k: &str| problem[k].as_str().unwrap_or_default().to_string();
                (text("restact_code"), text("detail"))
            } else {
                assert_eq!(r.status, StatusCode::OK, "{label} {variant}: the invocation answers 200: {}", r.text);
                assert_eq!(lines.len(), pl.prefix.len() + 1, "{label} {variant}: one answer per command: {lines:?}");
                for l in &lines[..pl.prefix.len()] {
                    assert_eq!(*l, "ok", "{label} {variant}: a prefix command answers ok: {lines:?}");
                }
                split(lines[lines.len() - 1])
            };
            let after: Vec<Attrs> = pl.watch.iter().map(|w| fx.attrs(w)).collect();
            if !subject {
                match expect {
                    Expect::Ok => {
                        assert_eq!(code, "ok", "{label} baseline: {lines:?}");
                        assert_ne!(
                            before, after,
                            "{label} baseline: the write changes the store (else the unchanged check below is vacuous)"
                        );
                    }
                    Expect::Err(c) => assert_eq!(code, c, "{label} baseline: {lines:?}"),
                }
                baseline = Some((code, norm(&msg, &p, &ws)));
            } else {
                let (bcode, bmsg) = baseline.take().expect("the baseline ran first");
                match expect {
                    // An object the caller may not read answers as an empty path, where the write is allowed.
                    _ if matches!(expect, Expect::Ok) || matches!(case, Case::NonReader) => {
                        assert_eq!(
                            code, "forbidden",
                            "{label}: where a creation is allowed the anonymous caller gets forbidden: {lines:?}"
                        );
                        assert!(
                            msg.contains("no subject"),
                            "{label}: the message says there is no subject to write: {msg:?}"
                        );
                        for who in [&fx.alice_s, &fx.bob_s, &fx.carol_s] {
                            assert!(!msg.contains(who.as_str()), "{label}: the message names a principal: {msg:?}");
                        }
                    }
                    _ => {
                        assert_eq!(code, bcode, "{label}: the same refusal code as `set`: {lines:?}");
                        assert_eq!(norm(&msg, &p, &ws), bmsg, "{label}: the same message as `set`");
                    }
                }
                assert_eq!(before, after, "{label}: the store is unchanged (no property written)");
                for (w, m) in pl.watch.iter().zip(marks) {
                    assert_eq!(fx.mark(w).await, m, "{label}: no event and no hook for {w}");
                }
            }
        }
    }
    assert!(ran >= 1, "[{n}] no row ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_anonymous_differential_in_process() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for gated in [
            Cfg::default(),
            Cfg { governed: true, ..Cfg::default() },
            Cfg { connector: true, mount: true, ..Cfg::default() },
        ] {
            let cfg = Cfg { atomic, ..gated };
            for (n, fx) in lanes(&probe, &runner, false, cfg).await {
                core_differential(&fx, cfg, &n, false).await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_anonymous_differential_under_process_isolation() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        let cfg = Cfg { atomic, ..Cfg::default() };
        for (n, fx) in lanes(&probe, &runner, true, cfg).await {
            core_differential(&fx, cfg, &n, false).await;
        }
    }
}

/// The object-count cap: an anonymous creating `set-at` past the cap is `quota`, and `set-subject-at` answers
/// the same code and message with nothing created; the anonymous principal's count is shared, so each variant
/// gets its own store. Mem and Fs in process, and under process isolation (the parent hands the cap over).
#[tokio::test(flavor = "multi_thread")]
async fn set_subject_anonymous_object_count_cap() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for lane in ["mem", "fs", "process"] {
            let mut answers = Vec::new();
            for subject in [false, true] {
                let dir = tempfile::tempdir().expect("tempdir");
                let w = match lane {
                    "mem" => Where::Store(Arc::new(MemStore::with_object_cap(Some(2)))),
                    "fs" => Where::Store(Arc::new(
                        crate::store::FsStore::open_with_object_cap(dir.path(), Some(2)).expect("FsStore"),
                    )),
                    _ => Where::Process(Some(2)),
                };
                let Some(fx) = Fx::build(&probe, &runner, w, Cfg { atomic, ..Cfg::default() }).await else { continue };
                let n = format!("{lane} atomic={atomic}");
                let home = fx.p("oc-home");
                fx.put_json(&home, &format!(r#"{{"a":"1","$policy":{ANON_RW}}}"#)).await;
                let fill: Vec<String> = (0..2).map(|i| format!("setat {} k ", fx.p(&format!("oc-fill{i}")))).collect();
                let filled = fx.run(None, "run", &home, &fill.join("\n")).await;
                assert!(
                    filled.iter().all(|l| l == "ok"),
                    "[{n}] setup: the anonymous principal fills the cap: {filled:?}"
                );
                let over = fx.p("oc-over");
                let op = if subject { format!("setsubjectat {over} k") } else { format!("setat {over} k ") };
                let out = fx.run(None, "run", &home, &op).await;
                let (code, msg) = split(&out[0]);
                let m = fx.mark(&over).await;
                answers.push((n, code, msg.replace(&fx.root, "<root>"), fx.attrs(&over), m));
            }
            if answers.len() < 2 {
                continue;
            }
            let (set, ss) = (&answers[0], &answers[1]);
            assert_eq!(set.1, "quota", "[{}] baseline: a creating set-at past the cap is quota: {:?}", set.0, set.1);
            assert_eq!(
                (&ss.1, &ss.2),
                (&set.1, &set.2),
                "[{}] set-subject-at answers as set-at does (code and message)",
                set.0
            );
            assert!(ss.3.is_empty(), "[{}] nothing was created", set.0);
            assert_eq!(ss.4, set.4, "[{}] the same events and hook runs as the refused set-at: none", set.0);
        }
    }
}

/// Pins the table itself: every row's `set`/`set-at` of `""` answers what the row says, in every lane, so the
/// comparison above is never against a mistaken baseline.
#[tokio::test(flavor = "multi_thread")]
async fn set_subject_differential_baseline_rows_hold() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for gated in [
            Cfg::default(),
            Cfg { governed: true, ..Cfg::default() },
            Cfg { connector: true, mount: true, ..Cfg::default() },
        ] {
            let cfg = Cfg { atomic, ..gated };
            for (n, fx) in lanes(&probe, &runner, false, cfg).await {
                core_differential(&fx, cfg, &n, true).await;
            }
            if !cfg.gated() {
                for (n, fx) in lanes(&probe, &runner, true, cfg).await {
                    core_differential(&fx, cfg, &n, true).await;
                }
            }
        }
    }
}
