//! Query parameters on an object path and on `GET /act`: a name the request does not take is
//! `400 invalid-input`, and nothing is read back, written or deleted (ADR-0216).
//!
//! Every behaviour test loops `grants_tests::backends()` (Mem, Fs, and PostgreSQL under
//! `--features postgres`). Process isolation is exercised black-box in `scripts/cas-test.sh`.
//!
//! One filter selects the file: `cargo test -p restactd --lib data_plane_query`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const MOUNT: &str = "ws/{ws}/secrets/{name}";
const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const APP_ORIGIN: &str = "http://app.example";

fn runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) js-runner unavailable");
    None
}

/// Counts the calls that would change the backend.
#[derive(Default)]
struct CountingBackend {
    puts: AtomicUsize,
    deletes: AtomicUsize,
}

impl crate::secrets::SecretsBackend for CountingBackend {
    fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        Ok(crate::secrets::SecretMeta { version: 1, created_at_unix: 1, updated_at_unix: 1 })
    }
    fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _key: &str) -> std::io::Result<()> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn resolve(&self, _key: &str, _version: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "counting(data_plane_query_tests)"
    }
}

#[derive(Default, Clone, Copy)]
struct Cfg {
    inherit: bool,
    governed: bool,
    events_off: bool,
    /// `RESTACT_QUOTA_CALLS`.
    max_calls: Option<u64>,
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> Option<String> {
        self.headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
    }
    /// Status, headers and body with `path` blanked, for "the two answers are equal apart from the path".
    fn shape(&self, path: &str) -> (u16, BTreeMap<String, Vec<String>>, String) {
        let mut h: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (k, v) in &self.headers {
            if k != header::DATE && k != header::CONTENT_LENGTH {
                h.entry(k.as_str().to_string()).or_default().push(v.to_str().unwrap_or("?").replace(path, "<path>"));
            }
        }
        (self.status.as_u16(), h, self.body.replace(path, "<path>"))
    }
}

/// `400 invalid-input` whose detail and `errors[0].source.parameter` name `name`.
#[track_caller]
fn assert_names(r: &Resp, name: &str, what: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: want 400 naming {name:?}, got {} {}", r.status, r.body);
    let j = r.json();
    assert_eq!(j["restact_code"], "invalid-input", "{what}: {}", r.body);
    let detail = j["detail"].as_str().unwrap_or("");
    assert!(detail.contains(&format!("'{name}'")), "{what}: the detail must name {name:?}: {detail}");
    assert_eq!(j["errors"][0]["source"]["parameter"], name, "{what}: {}", r.body);
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    secrets: Arc<CountingBackend>,
    root: String,
    alice: String,
    bob: String,
}

impl Fx {
    fn new(store: Arc<dyn Store>, cfg: Cfg) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(cfg.inherit);
        exec.set_governed_creation(cfg.governed);
        if cfg.max_calls.is_some() {
            exec.set_quotas(None, cfg.max_calls);
        }
        exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        let secrets = Arc::new(CountingBackend::default());
        exec.set_secrets_backend(secrets.clone());
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = cfg.inherit;
        st.governed_creation = cfg.governed;
        st.events_enabled = !cfg.events_off;
        st.secrets_mount = Some(MOUNT.to_string());
        st.secrets_backend = Some(secrets.clone());
        // Shared so a test reads what the data plane publishes.
        st.event_bus = exec.event_bus();
        st.cors_origins = crate::origin_guard::CorsOrigins::parse(Some(APP_ORIGIN));
        let root: String = uniq("dq").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st: Arc::new(st), exec, secrets, root, alice: token("alice"), bob: token("bob") }
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        tok: Option<&str>,
        ctype: Option<&str>,
        body: &str,
        hdrs: &[(&str, &str)],
    ) -> Resp {
        self.send_bytes(method, uri, tok, ctype, body.as_bytes().to_vec(), hdrs).await
    }

    async fn send_bytes(
        &self,
        method: &str,
        uri: &str,
        tok: Option<&str>,
        ctype: Option<&str>,
        body: Vec<u8>,
        hdrs: &[(&str, &str)],
    ) -> Resp {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(t) = tok {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        for (k, v) in hdrs {
            b = b.header(*k, *v);
        }
        let resp = crate::build_router(self.st.clone(), Vec::new())
            .oneshot(b.body(Body::from(body)).expect("request"))
            .await
            .expect("response");
        let (status, headers) = (resp.status(), resp.headers().clone());
        // A stream never ends, so its body is left unread.
        let stream = status == StatusCode::OK
            && headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/event-stream"));
        let body = if stream {
            String::new()
        } else {
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            String::from_utf8_lossy(&bytes).to_string()
        };
        Resp { status, headers, body }
    }

    /// `send` with owned arguments, for the closures that build a request per cell.
    async fn send_owned(&self, method: &str, uri: String, tok: String, ctype: Option<&str>, body: &str) -> Resp {
        self.send(method, &uri, Some(&tok), ctype, body, &[]).await
    }
    /// A request with no body; `rest` is the path after `/act/`, query included.
    async fn req(&self, method: &str, rest: &str, tok: Option<&str>) -> Resp {
        self.send(method, &format!("/act/{rest}"), tok, None, "", &[]).await
    }
    async fn get(&self, rest: &str) -> Resp {
        self.req("GET", rest, Some(&self.alice)).await
    }
    async fn put_as(&self, tok: &str, rest: &str, body: &str) -> Resp {
        self.send("PUT", &format!("/act/{rest}"), Some(tok), Some("application/json"), body, &[]).await
    }
    async fn put(&self, rest: &str, body: &str) -> Resp {
        self.put_as(&self.alice, rest, body).await
    }
    async fn sse(&self, rest: &str, tok: &str) -> Resp {
        self.send("GET", &format!("/act/{rest}"), Some(tok), None, "", &[("accept", "text/event-stream")]).await
    }

    async fn make(&self, path: &str, body: &str) {
        let r = self.put(path, body).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup PUT {path}: {}", r.body);
    }
    /// `hidden`: only alice reads or writes. `readable`: everyone reads, only alice writes.
    async fn hidden(&self, name: &str) -> String {
        let path = self.p(name);
        self.make(&path, r#"{"v":"old","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#).await;
        path
    }
    async fn readable(&self, name: &str) -> String {
        let path = self.p(name);
        self.make(&path, r#"{"v":"old","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#).await;
        path
    }

    /// The names of the events published on `topic` so far.
    fn events(&self, topic: &str) -> Vec<String> {
        self.exec.event_bus().subscribe(topic, 0).0.into_iter().map(|e| e.name).collect()
    }
    /// The stored representation and its entity tag, as the owner reads them.
    async fn snapshot(&self, path: &str) -> (u16, Option<String>, String) {
        let r = self.get(path).await;
        (r.status.as_u16(), r.header("etag"), r.body)
    }
    async fn assert_absent(&self, path: &str, what: &str) {
        let r = self.get(path).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{what}: the refused write stored {path}: {}", r.body);
    }
}

// ---------------------------------------------------------------------------------------------
// Hidden equals absent, and nothing is refused before authentication.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_non_reader_gets_the_same_read_answer_for_a_hidden_and_an_absent_object() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let hidden = fx.hidden("hid1").await;
        let absent = fx.p("abs1");
        for who in [Some(fx.bob.as_str()), None] {
            for method in ["GET", "HEAD"] {
                let plain = fx.req(method, &absent, who).await;
                assert_eq!(plain.status, StatusCode::NOT_FOUND, "[{}] control: {}", be.name, plain.body);
                for q in ["zz=1", "input=x", "raw=1", "after=1"] {
                    let h = fx.req(method, &format!("{hidden}?{q}"), who).await;
                    let a = fx.req(method, &format!("{absent}?{q}"), who).await;
                    let what = format!("[{}] {method} ?{q} anonymous={}", be.name, who.is_none());
                    assert_eq!(h.shape(&hidden), a.shape(&absent), "{what}: hidden and absent differ");
                    assert_eq!(a.shape(&absent), plain.shape(&absent), "{what}: the parameter changed a 404");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_non_writer_learns_nothing_from_a_refused_put_on_a_hidden_object() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let hidden = fx.hidden("hid1").await;
        let absent = fx.p("abs1");
        let before = fx.snapshot(&hidden).await;
        let h = fx.put_as(&fx.bob, &format!("{hidden}?zz=1"), r#"{"v":"bob"}"#).await;
        let a = fx.put_as(&fx.bob, &format!("{absent}?zz=1"), r#"{"v":"bob"}"#).await;
        assert_names(&h, "zz", &format!("[{}] PUT hidden", be.name));
        assert_names(&a, "zz", &format!("[{}] PUT absent", be.name));
        assert_eq!(h.shape(&hidden), a.shape(&absent), "[{}] hidden and absent differ", be.name);
        assert_eq!(fx.snapshot(&hidden).await, before, "[{}] the hidden object changed", be.name);
        fx.assert_absent(&absent, be.name).await;
    }
}

/// Where creation is governed, a caller who could not create at the path keeps its `403`.
#[tokio::test]
async fn a_put_the_caller_could_not_create_keeps_its_403_under_governed_creation() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg { inherit: true, governed: true, ..Cfg::default() });
        let _s = be.scratch(&fx.root);
        let hidden = fx.hidden("hid1").await;
        let absent = fx.p("abs1");
        let before = fx.snapshot(&hidden).await;
        for path in [&hidden, &absent] {
            let plain = fx.put_as(&fx.bob, path, r#"{"v":"bob"}"#).await;
            assert_eq!(plain.status, StatusCode::FORBIDDEN, "[{}] control PUT {path}: {}", be.name, plain.body);
            let with = fx.put_as(&fx.bob, &format!("{path}?zz=1"), r#"{"v":"bob"}"#).await;
            assert_eq!(with.shape(path), plain.shape(path), "[{}] PUT {path}?zz=1 differs", be.name);
        }
        assert_eq!(fx.snapshot(&hidden).await, before, "[{}]", be.name);
        fx.assert_absent(&absent, be.name).await;
    }
}

#[tokio::test]
async fn a_caller_without_authority_keeps_its_answer_on_put_and_delete() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let readable = fx.readable("pub1").await;
        let hidden = fx.hidden("hid1").await;
        let absent = fx.p("abs1");
        let before = (fx.snapshot(&readable).await, fx.snapshot(&hidden).await);

        for method in ["PUT", "DELETE"] {
            let body = if method == "PUT" { r#"{"v":"bob"}"# } else { "" };
            let ct = (method == "PUT").then_some("application/json");
            let send = |uri: String| fx.send_owned(method, uri, fx.bob.clone(), ct, body);
            let plain = send(format!("/act/{readable}")).await;
            assert_eq!(plain.status, StatusCode::FORBIDDEN, "[{}] control {method}: {}", be.name, plain.body);
            let with = send(format!("/act/{readable}?zz=1")).await;
            assert_eq!(with.shape(&readable), plain.shape(&readable), "[{}] {method} readable?zz=1", be.name);
        }
        for path in [&hidden, &absent] {
            let plain = fx.req("DELETE", path, Some(&fx.bob)).await;
            let with = fx.req("DELETE", &format!("{path}?zz=1"), Some(&fx.bob)).await;
            assert_eq!(plain.status, StatusCode::NOT_FOUND, "[{}] control DELETE {path}: {}", be.name, plain.body);
            assert_eq!(with.shape(path), plain.shape(path), "[{}] DELETE {path}?zz=1", be.name);
        }
        assert_eq!((fx.snapshot(&readable).await, fx.snapshot(&hidden).await), before, "[{}]", be.name);
    }
}

#[tokio::test]
async fn an_unauthenticated_request_is_401_whatever_the_query() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let readable = fx.readable("pub1").await;
        for (cell, q) in ["zz=1", "access_token=tok", "_x=1", "meta=policy&zz=1"].into_iter().enumerate() {
            for method in ["PUT", "DELETE", "PATCH", "POST"] {
                let r = fx.req(method, &format!("{readable}?{q}"), None).await;
                assert_eq!(
                    r.status,
                    StatusCode::UNAUTHORIZED,
                    "[{}] anonymous {method}, query {cell}: {}",
                    be.name,
                    r.body
                );
            }
            for (at, uri) in [("object", format!("/act/{readable}?{q}")), ("listing", format!("/act?{q}"))] {
                let r = fx.send("GET", &uri, Some("not-a-token"), None, "", &[]).await;
                assert_eq!(
                    r.status,
                    StatusCode::UNAUTHORIZED,
                    "[{}] bad bearer GET {at}, query {cell}: {}",
                    be.name,
                    r.body
                );
            }
        }
        // The write-scope refusal is the caller's too, and comes first.
        let r = fx
            .send(
                "DELETE",
                &format!("/act/{readable}?access_token=tok"),
                Some(&fx.alice),
                None,
                "",
                &[("restact-write-scope", "none")],
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] write scope first: {}", be.name, r.body);
        assert_eq!(fx.get(&readable).await.status, StatusCode::OK, "[{}] nothing was deleted", be.name);
    }
}

// ---------------------------------------------------------------------------------------------
// A refused write stores nothing and has no effect.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_put_with_a_parameter_is_refused_and_changes_nothing() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let json_obj = fx.p("json");
        fx.make(&json_obj, r#"{"v":"old"}"#).await;
        let blob = fx.p("blob");
        let r = fx.send("PUT", &format!("/act/{blob}"), Some(&fx.alice), Some("text/plain"), "old bytes", &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup blob: {}", r.body);

        for path in [&json_obj, &blob] {
            let before = fx.snapshot(path).await;
            let events = fx.events(path);
            assert!(!events.is_empty(), "[{}] control: the creating write published nothing on {path}", be.name);
            for (q, name) in [("zz=1", "zz"), ("meta=policy", "meta"), ("input=1", "input")] {
                for (ct, body) in [("application/json", r#"{"v":"new"}"#), ("text/plain", "new bytes")] {
                    let r = fx.send("PUT", &format!("/act/{path}?{q}"), Some(&fx.alice), Some(ct), body, &[]).await;
                    assert_names(&r, name, &format!("[{}] PUT {path}?{q} {ct}", be.name));
                    assert_eq!(fx.snapshot(path).await, before, "[{}] PUT ?{q} {ct} changed {path}", be.name);
                    assert_eq!(fx.events(path), events, "[{}] PUT ?{q} {ct} published an event", be.name);
                }
            }
        }
        for (ct, body) in [("application/json", r#"{"v":"new"}"#), ("text/plain", "new bytes")] {
            let fresh = fx.p(if ct == "text/plain" { "fresh-b" } else { "fresh-j" });
            let r = fx.send("PUT", &format!("/act/{fresh}?zz=1"), Some(&fx.alice), Some(ct), body, &[]).await;
            assert_names(&r, "zz", &format!("[{}] creating PUT {ct}", be.name));
            fx.assert_absent(&fresh, be.name).await;
            assert_eq!(fx.events(&fresh), Vec::<String>::new(), "[{}] a refused create published", be.name);
        }
    }
}

#[tokio::test]
async fn a_delete_with_a_parameter_is_refused_and_keeps_the_object() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let path = fx.p("obj");
        fx.make(&path, r#"{"v":"old"}"#).await;
        let before = fx.snapshot(&path).await;
        let events = fx.events(&path);
        for (q, name) in [("zz=1", "zz"), ("meta=policy", "meta"), ("input=1", "input")] {
            let r = fx.req("DELETE", &format!("{path}?{q}"), Some(&fx.alice)).await;
            assert_names(&r, name, &format!("[{}] DELETE ?{q}", be.name));
            assert_eq!(fx.snapshot(&path).await, before, "[{}] DELETE ?{q} changed the object", be.name);
            assert_eq!(fx.events(&path), events, "[{}] DELETE ?{q} published an event", be.name);
        }
    }
}

#[tokio::test]
async fn a_refused_write_spends_no_call_quota() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg { max_calls: Some(1), ..Cfg::default() });
        let _s = be.scratch(&fx.root);
        let path = fx.p("obj");
        for (ct, body) in [("application/json", r#"{"v":"1"}"#), ("text/plain", "bytes")] {
            let r = fx.send("PUT", &format!("/act/{path}?zz=1"), Some(&fx.alice), Some(ct), body, &[]).await;
            assert_names(&r, "zz", &format!("[{}] {ct}", be.name));
        }
        let first = fx.put(&path, r#"{"v":"1"}"#).await;
        assert_eq!(first.status, StatusCode::CREATED, "[{}] the refused writes were debited: {}", be.name, first.body);
        let second = fx.put(&path, r#"{"v":"2"}"#).await;
        assert_eq!(
            second.status,
            StatusCode::TOO_MANY_REQUESTS,
            "[{}] control: the cap holds: {}",
            be.name,
            second.body
        );
    }
}

#[tokio::test]
async fn a_refused_write_fires_no_hook() {
    let Some(runner) = runner() else { return };
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let hits = fx.p("hits");
        fx.make(&hits, r#"{"n":"0"}"#).await;
        // Each hook counts its runs for the one watched object.
        let watched = fx.p("watched");
        for (hook, key) in [("onChange", "c"), ("onCreate", "n_"), ("onDelete", "d")] {
            let src = format!(
                r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} if(e.object==="{watched}"){{ obj.setAt("{hits}","{key}",String(Number(obj.getAt("{hits}","{key}")||"0")+1)); }} return "ran"; }}"#
            );
            let q = format!(
                "verb={}/{{id}}:{hook}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
                fx.root
            );
            let r = fx
                .send("POST", &format!("/act/modules?{q}"), Some(&fx.alice), Some("text/javascript"), &src, &[])
                .await;
            assert_eq!(r.status, StatusCode::CREATED, "deploy {hook}: {}", r.body);
        }
        let runs = || async {
            let v = fx.get(&hits).await.json();
            let n = |k: &str| v[k].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            (n("n_"), n("c"), n("d"))
        };
        let r = fx.put(&format!("{watched}?zz=1"), r#"{"v":"1"}"#).await;
        assert_names(&r, "zz", &format!("[{}] creating PUT", be.name));
        assert_eq!(runs().await, (0, 0, 0), "[{}] a refused create fired a hook", be.name);

        fx.make(&watched, r#"{"v":"1"}"#).await;
        let fired = runs().await;
        assert!(fired.0 == 1, "[{}] control: the onCreate hook never fired: {fired:?}", be.name);
        for method in ["PUT", "DELETE"] {
            let ct = (method == "PUT").then_some("application/json");
            let body = if method == "PUT" { r#"{"v":"2"}"# } else { "" };
            let r = fx.send(method, &format!("/act/{watched}?zz=1"), Some(&fx.alice), ct, body, &[]).await;
            assert_names(&r, "zz", &format!("[{}] {method}", be.name));
            assert_eq!(runs().await, fired, "[{}] a refused {method} fired a hook", be.name);
        }
        let r = fx.req("DELETE", &watched, Some(&fx.alice)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", be.name, r.body);
        assert_eq!(runs().await.2, 1, "[{}] control: the onDelete hook never fired", be.name);
    }
}

#[tokio::test]
async fn the_secrets_mount_refuses_a_parameter_without_calling_the_backend() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let slot = format!("ws/{}/secrets/key", fx.root);
        let _s = be.scratch_also(&fx.root, &[&slot]);
        // Keeps one row under the scratch tag, which its cleanup requires.
        fx.make(&fx.p("keep"), r#"{"v":"1"}"#).await;
        fx.make(&slot, r#"{"note":"x"}"#).await;
        let before = fx.snapshot(&slot).await;
        assert_eq!(before.0, 200, "[{}] control: {}", be.name, before.2);

        for method in ["GET", "PUT", "DELETE"] {
            let body = if method == "PUT" { r#"{"note":"y"}"# } else { "" };
            let ct = (method == "PUT").then_some("application/json");
            let r = fx.send(method, &format!("/act/{slot}?zz=1"), Some(&fx.alice), ct, body, &[]).await;
            assert_names(&r, "zz", &format!("[{}] mount {method}", be.name));
        }
        let r = fx.req("DELETE", &format!("{slot}?access_token=tok"), Some(&fx.alice)).await;
        assert_names(&r, "access_token", &format!("[{}] mount DELETE", be.name));
        assert_eq!(fx.secrets.deletes.load(Ordering::SeqCst), 0, "[{}] the backend was asked to delete", be.name);
        assert_eq!(fx.secrets.puts.load(Ordering::SeqCst), 0, "[{}]", be.name);
        assert_eq!(fx.snapshot(&slot).await, before, "[{}] the reference changed", be.name);

        let stranger = fx.req("GET", &format!("{slot}?zz=1"), Some(&fx.bob)).await;
        assert_eq!(stranger.status, StatusCode::NOT_FOUND, "[{}] {}", be.name, stranger.body);

        // Control: the plain delete does reach the backend, so the counter above is live.
        let r = fx.req("DELETE", &slot, Some(&fx.alice)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", be.name, r.body);
        assert!(fx.secrets.deletes.load(Ordering::SeqCst) > 0, "[{}] the counter never moves", be.name);
    }
}

/// A credential in the URL and a reserved name are refused on every method and path, and no value is echoed.
#[tokio::test]
async fn access_token_and_underscore_names_are_refused_on_every_method_and_path() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let present = fx.readable("pub1").await;
        let hidden = fx.hidden("hid1").await;
        let absent = fx.p("abs1");
        let before = (fx.snapshot(&present).await, fx.snapshot(&hidden).await);
        let cells = [
            ("access_token=s3cr3t-tok", "access_token"),
            ("access%5Ftoken=s3cr3t-tok", "access_token"),
            ("_x=s3cr3t-tok", "_x"),
            ("%5Fx=s3cr3t-tok", "_x"),
            ("zz=1&access_token=s3cr3t-tok", "access_token"),
        ];
        for (cell, (q, name)) in cells.into_iter().enumerate() {
            // alice owns both objects; bob is a stranger to `hidden`.
            for (who, path) in [(&fx.alice, &present), (&fx.bob, &hidden), (&fx.alice, &absent), (&fx.bob, &absent)] {
                for method in ["GET", "PUT", "PATCH", "POST", "DELETE"] {
                    let body = if matches!(method, "PUT" | "PATCH" | "POST") { r#"{"v":"new"}"# } else { "" };
                    let ct = (!body.is_empty()).then_some("application/json");
                    let r = fx.send(method, &format!("/act/{path}?{q}"), Some(who), ct, body, &[]).await;
                    let what = format!("[{}] {method} {path}, query {cell}", be.name);
                    assert!(!r.body.contains("s3cr3t-tok"), "{what}: the value is echoed");
                    assert_names(&r, name, &what);
                }
            }
        }
        assert_eq!((fx.snapshot(&present).await, fx.snapshot(&hidden).await), before, "[{}]", be.name);
        fx.assert_absent(&absent, be.name).await;
    }
}

// ---------------------------------------------------------------------------------------------
// The built-in methods.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_plain_get_and_head_take_no_parameter() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let path = fx.p("obj");
        fx.make(&path, r#"{"v":"old"}"#).await;
        let readable = fx.readable("pub1").await;
        for (q, name) in [
            ("zz=1", "zz"),
            ("zz", "zz"),
            ("=x", ""),
            ("input=x", "input"),
            ("read_mask=a", "read_mask"),
            ("readMask=a", "readMask"),
            ("prefix=a/", "prefix"),
            ("pageSize=1", "pageSize"),
            ("raw=1", "raw"),
            ("after=1", "after"),
            ("scope=subtree", "scope"),
            ("Meta=policy", "Meta"),
        ] {
            let what = format!("[{}] ?{q}", be.name);
            let g = fx.get(&format!("{path}?{q}")).await;
            assert_names(&g, name, &what);
            let h = fx.req("HEAD", &format!("{path}?{q}"), Some(&fx.alice)).await;
            assert!(h.body.is_empty(), "{what}: HEAD has a body");
            assert_eq!(h.status, g.status, "{what}: HEAD differs from GET");
            assert_eq!(h.header("content-type"), g.header("content-type"), "{what}");
        }
        let r = fx.req("GET", &format!("{readable}?zz=1"), Some(&fx.bob)).await;
        assert_names(&r, "zz", &format!("[{}] a reader who is not the owner", be.name));
        for q in ["", "&", "&&"] {
            let r = fx.get(&format!("{path}?{q}")).await;
            assert_eq!(r.status, StatusCode::OK, "[{}] ?{q}: {}", be.name, r.body);
        }
    }
}

/// The refusal comes before the header preconditions: not `412`, not `304`, not the header's own text.
#[tokio::test]
async fn a_parameter_is_refused_before_a_precondition_is_answered() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let path = fx.p("obj");
        fx.make(&path, r#"{"v":"old"}"#).await;
        let before = fx.snapshot(&path).await;
        let tag = before.1.clone().expect("an entity tag");
        let cells: [(&str, &str, &str, u16); 6] = [
            ("PUT", "if-match", "\"stale\"", 412),
            ("PUT", "if-match", "not-a-tag", 400),
            ("DELETE", "if-match", "\"stale\"", 412),
            ("DELETE", "if-match", "not-a-tag", 400),
            ("GET", "if-none-match", "<current>", 304),
            ("GET", "if-match", "not-a-tag", 400),
        ];
        for (method, name, value, plain_status) in cells {
            let value = if value == "<current>" { tag.as_str() } else { value };
            let body = if method == "PUT" { r#"{"v":"new"}"# } else { "" };
            let ct = (method == "PUT").then_some("application/json");
            let hdrs = [(name, value)];
            let what = format!("[{}] {method} {name}: {value}", be.name);
            let plain = fx.send(method, &format!("/act/{path}"), Some(&fx.alice), ct, body, &hdrs).await;
            assert_eq!(plain.status.as_u16(), plain_status, "{what}: control: {}", plain.body);
            let with = fx.send(method, &format!("/act/{path}?zz=1"), Some(&fx.alice), ct, body, &hdrs).await;
            assert_names(&with, "zz", &what);
            assert_eq!(fx.snapshot(&path).await, before, "{what}: the object changed");
        }
    }
}

#[tokio::test]
async fn patch_and_post_with_no_accessor_stay_405() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let path = fx.p("obj");
        fx.make(&path, r#"{"v":"old"}"#).await;
        for method in ["PATCH", "POST"] {
            let r = fx.req(method, &format!("{path}?zz=1"), Some(&fx.alice)).await;
            assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "[{}] {method}: {}", be.name, r.body);
            assert!(r.header("allow").is_some(), "[{}] {method}: no Allow", be.name);
        }
    }
}

#[tokio::test]
async fn a_sub_token_get_takes_no_parameter_and_keeps_its_scope_refusal() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let inside = fx.p("in/1");
        let outside = fx.p("out/1");
        fx.make(&inside, r#"{"v":"1"}"#).await;
        fx.make(&outside, r#"{"v":"1"}"#).await;
        // A sub-token is minted only for a prefix object the caller may read.
        fx.make(&fx.p("in"), r#"{"v":"1"}"#).await;
        let body = json!({"prefix": fx.p("in")}).to_string();
        let r = fx.send("POST", "/act/tokens/sub", Some(&fx.alice), Some("application/json"), &body, &[]).await;
        assert_eq!(r.status, StatusCode::OK, "mint: {}", r.body);
        let sub = r.json()["token"].as_str().expect("token").to_string();
        assert_eq!(fx.req("GET", &inside, Some(&sub)).await.status, StatusCode::OK, "[{}] control", be.name);

        let r = fx.req("GET", &format!("{inside}?zz=1"), Some(&sub)).await;
        assert_names(&r, "zz", &format!("[{}] sub-token GET", be.name));
        let plain = fx.req("GET", &outside, Some(&sub)).await;
        assert!(plain.status.is_client_error(), "[{}] control: {}", be.name, plain.body);
        let with = fx.req("GET", &format!("{outside}?zz=1"), Some(&sub)).await;
        assert_eq!(with.shape(&outside), plain.shape(&outside), "[{}] out of scope", be.name);
    }
}

/// A preflight carries the real request's query, so refusing it would hide the `400` from a script.
#[tokio::test]
async fn options_and_the_preflight_do_not_read_the_query() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let path = fx.p("obj");
        fx.make(&path, r#"{"v":"old"}"#).await;
        let pre = [("origin", APP_ORIGIN), ("access-control-request-method", "PUT")];
        for hdrs in [&[][..], &pre[..]] {
            let plain = fx.send("OPTIONS", &format!("/act/{path}"), None, None, "", hdrs).await;
            assert!(plain.status.is_success(), "[{}] control: {}", be.name, plain.body);
            let with = fx.send("OPTIONS", &format!("/act/{path}?zz=1&access_token=t"), None, None, "", hdrs).await;
            assert_eq!(with.shape(&path), plain.shape(&path), "[{}] OPTIONS {hdrs:?}", be.name);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// `?meta=` and event streams.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_meta_read_takes_only_its_own_names() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let hidden = fx.hidden("hid1").await;
        let readable = fx.readable("pub1").await;
        let absent = fx.p("abs1");
        for q in ["meta=policy", "meta=policy&raw=1", "raw=1&meta=policy"] {
            let r = fx.get(&format!("{hidden}?{q}")).await;
            assert_eq!(r.status, StatusCode::OK, "[{}] ?{q}: {}", be.name, r.body);
        }
        for (q, name) in [
            ("meta=access&raw=1", "raw"),
            ("meta=provenance&raw=1", "raw"),
            ("meta=policy&zz=1", "zz"),
            ("meta=access&input=x", "input"),
            ("meta=policy&meta=access&raw=1", "raw"),
        ] {
            assert_names(&fx.get(&format!("{hidden}?{q}")).await, name, &format!("[{}] ?{q}", be.name));
        }
        let shapes: Vec<_> = {
            let mut v = Vec::new();
            for path in [&hidden, &absent, &readable] {
                let r = fx.req("GET", &format!("{path}?meta=policy&zz=1"), Some(&fx.bob)).await;
                assert_names(&r, "zz", &format!("[{}] bob {path}", be.name));
                v.push(r.shape(path));
            }
            v
        };
        assert!(shapes.windows(2).all(|w| w[0] == w[1]), "[{}] the path changes the answer: {shapes:?}", be.name);
        let r = fx.get(&format!("{hidden}?meta=bogus")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] unknown facet: {}", be.name, r.body);
        assert!(r.body.contains("bogus"), "[{}] {}", be.name, r.body);
    }
}

#[tokio::test]
async fn an_event_stream_takes_only_scope_and_after() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let hidden = fx.hidden("hid1").await;
        let readable = fx.readable("pub1").await;
        let absent = fx.p("abs1");
        for q in ["after=1&scope=subtree", "scope=bogus", "after=1&after=2"] {
            let r = fx.sse(&format!("{readable}?{q}"), &fx.alice).await;
            assert_eq!(r.status, StatusCode::OK, "[{}] ?{q}: {}", be.name, r.body);
            let ct = r.header("content-type").unwrap_or_default();
            assert!(ct.starts_with("text/event-stream"), "[{}] ?{q}: {ct}", be.name);
        }
        for (q, name) in [("zz=1", "zz"), ("meta=policy", "meta"), ("input=x", "input"), ("after=1&raw=1", "raw")] {
            let mut shapes = Vec::new();
            for path in [&readable, &hidden, &absent] {
                let r = fx.sse(&format!("{path}?{q}"), &fx.bob).await;
                assert_names(&r, name, &format!("[{}] SSE {path}?{q}", be.name));
                shapes.push(r.shape(path));
            }
            assert!(shapes.windows(2).all(|w| w[0] == w[1]), "[{}] SSE ?{q}: {shapes:?}", be.name);
        }
    }
}

/// With events off the request is a plain `GET`, which takes neither stream name.
#[tokio::test]
async fn with_events_off_a_stream_request_is_a_plain_get() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg { events_off: true, ..Cfg::default() });
        let _s = be.scratch(&fx.root);
        let hidden = fx.hidden("hid1").await;
        for q in ["after=1", "scope=subtree"] {
            let name = q.split('=').next().unwrap_or("");
            assert_names(&fx.sse(&format!("{hidden}?{q}"), &fx.alice).await, name, &format!("[{}] ?{q}", be.name));
            let r = fx.sse(&format!("{hidden}?{q}"), &fx.bob).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{}] non-reader ?{q}: {}", be.name, r.body);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The listing.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn the_listing_takes_only_its_six_names() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let path = fx.p("a");
        fx.make(&path, r#"{"v":"1"}"#).await;
        let root = &fx.root;
        let list =
            |method: &'static str, q: String| fx.send_owned(method, format!("/act?{q}"), fx.alice.clone(), None, "");
        for q in [
            format!("prefix={root}/"),
            format!("prefix={root}/&pageSize=1"),
            format!("prefix={root}/&pageToken="),
            "filter=v%3D1".to_string(),
            "readMask=v".to_string(),
            "read_mask=v".to_string(),
            format!("prefix={root}/&prefix={root}/"),
        ] {
            let r = list("GET", q.clone()).await;
            assert_eq!(r.status, StatusCode::OK, "[{}] ?{q}: {}", be.name, r.body);
        }
        for (q, name) in [
            ("zz=1", "zz"),
            ("meta=policy", "meta"),
            ("input=x", "input"),
            ("pagesize=1", "pagesize"),
            ("after=1", "after"),
            ("access_token=s3cr3t-tok", "access_token"),
            ("_=1", "_"),
        ] {
            let r = list("GET", format!("prefix={root}/&{q}")).await;
            assert!(!r.body.contains("s3cr3t-tok"), "[{}] value echoed", be.name);
            assert_names(&r, name, &format!("[{}] GET /act refusing {name}", be.name));
            let h = list("HEAD", q.to_string()).await;
            assert_eq!(h.status, StatusCode::BAD_REQUEST, "[{}] HEAD /act refusing {name}", be.name);
        }
        // The name is judged before any value.
        for bad in [format!("prefix={root}//"), "readMask=a&read_mask=b".to_string()] {
            let r = list("GET", bad.clone()).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] control ?{bad}: {}", be.name, r.body);
            assert_names(&list("GET", format!("{bad}&zz=1")).await, "zz", &format!("[{}] ?{bad}&zz=1", be.name));
        }
    }
}

#[tokio::test]
async fn a_sub_token_keeps_its_listing_refusal() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        fx.make(&fx.p("in/1"), r#"{"v":"1"}"#).await;
        // A sub-token is minted only for a prefix object the caller may read.
        fx.make(&fx.p("in"), r#"{"v":"1"}"#).await;
        let body = json!({"prefix": fx.p("in")}).to_string();
        let r = fx.send("POST", "/act/tokens/sub", Some(&fx.alice), Some("application/json"), &body, &[]).await;
        assert_eq!(r.status, StatusCode::OK, "mint: {}", r.body);
        let sub = r.json()["token"].as_str().expect("token").to_string();
        let plain = fx.send("GET", "/act", Some(&sub), None, "", &[]).await;
        assert!(plain.status.is_client_error(), "[{}] control: {}", be.name, plain.body);
        let with = fx.send("GET", "/act?zz=1", Some(&sub), None, "", &[]).await;
        assert_eq!((with.status, with.body), (plain.status, plain.body), "[{}]", be.name);
    }
}

// ---------------------------------------------------------------------------------------------
// `_cascade` on an object's DELETE (ADR-0219).
// ---------------------------------------------------------------------------------------------

/// Decided from the request alone, so the answer is the same whatever is at the path.
#[tokio::test]
async fn a_bad_cascade_value_is_refused_whatever_is_at_the_path() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let readable = fx.readable("pub1").await;
        let hidden = fx.hidden("hid1").await;
        let absent = fx.p("abs1");
        let before = (fx.snapshot(&readable).await, fx.snapshot(&hidden).await);
        for q in [
            "_cascade",
            "_cascade=",
            "_cascade=true",
            "_cascade=REFUSE",
            "_cascade=refuse%20",
            "_cascade=refuse&_cascade=x",
            "_cascade=x&_cascade=refuse",
        ] {
            for who in [&fx.alice, &fx.bob] {
                let mut shapes = Vec::new();
                for path in [&readable, &hidden, &absent] {
                    let r = fx.req("DELETE", &format!("{path}?{q}"), Some(who)).await;
                    assert_names(&r, "_cascade", &format!("[{}] DELETE ?{q}", be.name));
                    shapes.push(r.shape(path));
                }
                assert!(shapes.windows(2).all(|w| w[0] == w[1]), "[{}] ?{q}: {shapes:?}", be.name);
            }
        }
        assert_eq!((fx.snapshot(&readable).await, fx.snapshot(&hidden).await), before, "[{}]", be.name);
    }
}

#[tokio::test]
async fn a_delete_takes_cascade_refuse_in_any_encoding_and_repeated() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        // Keeps one row under the scratch tag, which its cleanup requires.
        fx.make(&fx.p("keep"), r#"{"v":"1"}"#).await;
        for (i, q) in ["_cascade=refuse", "%5Fcascade=refuse", "_cascade=%72efuse", "_cascade=refuse&_cascade=refuse"]
            .into_iter()
            .enumerate()
        {
            let path = fx.p(&format!("obj{i}"));
            fx.make(&path, r#"{"v":"old"}"#).await;
            let r = fx.req("DELETE", &format!("{path}?{q}"), Some(&fx.alice)).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] ?{q}: {}", be.name, r.body);
            fx.assert_absent(&path, be.name).await;
        }
    }
}

#[tokio::test]
async fn cascade_is_refused_on_every_other_method_and_path() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let path = fx.p("obj");
        fx.make(&path, r#"{"v":"old"}"#).await;
        let route = format!("{path}:go");
        let upload = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?verb={route}&kind=action"))
            .header(header::AUTHORIZATION, format!("Bearer {}", fx.alice))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(crate::tests::link_at_deploy_tests::verb_component("")))
            .expect("request");
        let r = crate::build_router(fx.st.clone(), Vec::new()).oneshot(upload).await.expect("response");
        assert_eq!(r.status(), StatusCode::CREATED, "setup deploy");
        let before = fx.snapshot(&path).await;
        for (method, rest) in [
            ("GET", path.clone()),
            ("PUT", path.clone()),
            ("PATCH", path.clone()),
            ("POST", path.clone()),
            ("POST", route.clone()),
        ] {
            let body = if method == "GET" { "" } else { r#"{"v":"new"}"# };
            let ct = (method != "GET").then_some("application/json");
            let uri = format!("/act/{rest}?_cascade=refuse");
            let r = fx.send(method, &uri, Some(&fx.alice), ct, body, &[]).await;
            assert_names(&r, "_cascade", &format!("[{}] {method} {rest}", be.name));
        }
        let r = fx.send("GET", "/act?_cascade=refuse", Some(&fx.alice), None, "", &[]).await;
        assert_names(&r, "_cascade", &format!("[{}] GET /act", be.name));
        assert_eq!(fx.snapshot(&path).await, before, "[{}]", be.name);
    }
}

/// The other unknown name is still refused, and `_cascade=refuse` is not the one reported.
#[tokio::test]
async fn an_unknown_name_beside_cascade_refuse_is_the_one_named() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let path = fx.p("obj");
        fx.make(&path, r#"{"v":"old"}"#).await;
        let before = fx.snapshot(&path).await;
        for q in ["_cascade=refuse&zz=1", "zz=1&_cascade=refuse"] {
            let r = fx.req("DELETE", &format!("{path}?{q}"), Some(&fx.alice)).await;
            assert_names(&r, "zz", &format!("[{}] DELETE ?{q}", be.name));
            assert_eq!(fx.snapshot(&path).await, before, "[{}] ?{q} changed the object", be.name);
        }
        // A bad value is the request-alone refusal, ahead of the name that depends on the path.
        let r = fx.req("DELETE", &format!("{path}?zz=1&_cascade=true"), Some(&fx.alice)).await;
        assert_names(&r, "_cascade", &format!("[{}] bad value beside zz", be.name));
    }
}

#[tokio::test]
async fn cascade_refuse_changes_no_answer_of_a_caller_without_authority() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let readable = fx.readable("pub1").await;
        let hidden = fx.hidden("hid1").await;
        let absent = fx.p("abs1");
        for path in [&readable, &hidden, &absent] {
            for who in [Some(fx.bob.as_str()), None] {
                let plain = fx.req("DELETE", path, who).await;
                assert!(plain.status.is_client_error(), "[{}] control: {}", be.name, plain.body);
                let with = fx.req("DELETE", &format!("{path}?_cascade=refuse"), who).await;
                assert_eq!(with.shape(path), plain.shape(path), "[{}] DELETE {path}", be.name);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// `_cascade` on a verb property: refused, since a DELETE of the code that ignored it would remove a verb.
// ---------------------------------------------------------------------------------------------

/// Every way to send the parameter: any value, any encoding of the name, repeated, beside another name.
const CASCADE_QUERIES: [&str; 10] = [
    "_cascade=refuse",
    "_cascade",
    "_cascade=",
    "_cascade=true",
    "_cascade=%FF",
    "%5Fcascade=refuse",
    "%5f%63ascad%65=refuse",
    "_cascade=refuse&_cascade=refuse",
    "_cascade=refuse&_cascade=x",
    "zz=1&_cascade=refuse",
];

const HOST_IMPORT: &str = r#"(import "rest-act:plugin/host@0.1.0" (instance))"#;
const IDENTITY_IMPORT: &str = r#"(import "rest-act:plugin/identity@0.1.0" (instance))"#;

/// One request to a verb property, and its status without the parameter.
struct PropertyRequest {
    method: &'static str,
    property: &'static str,
    ctype: Option<&'static str>,
    body: Vec<u8>,
    plain: StatusCode,
}

impl Fx {
    async fn property(&self, r: &PropertyRequest, route: &str, query: &str, tok: Option<&str>) -> Resp {
        let uri = format!("/act/{route}/{}{query}", r.property);
        self.send_bytes(r.method, &uri, tok, r.ctype, r.body.clone(), &[]).await
    }

    /// Deploy `route` as alice in two versions, so its code can be rolled back. Returns a request for each
    /// property and method; those that succeed do so in this order, the DELETE last.
    async fn verb_with_history(&self, route: &str) -> Vec<PropertyRequest> {
        let component = crate::tests::link_at_deploy_tests::verb_component;
        let object = route.rsplit_once(':').map_or("", |(o, _)| o);
        self.make(object, r#"{"v":"old"}"#).await;
        let wasm = Some("application/wasm");
        let uri = format!("/act/modules?verb={route}&kind=action");
        let r = self.send_bytes("POST", &uri, Some(&self.alice), wasm, component(""), &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy: {}", r.body);
        let first = self.get(&format!("{route}/code")).await.header("etag").expect("etag").replace('"', "");
        let uri = format!("/act/{route}/code");
        let r = self.send_bytes("PUT", &uri, Some(&self.alice), wasm, component(HOST_IMPORT), &[]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "setup second version: {}", r.body);

        let json = Some("application/json");
        let (ok, done) = (StatusCode::OK, StatusCode::NO_CONTENT);
        let (not_allowed, unknown) = (StatusCode::METHOD_NOT_ALLOWED, StatusCode::NOT_FOUND);
        let rollback = json!({ "sha256": first }).to_string().into_bytes();
        let props = br#"{"dataProperties":[{"name":"t"}]}"#.to_vec();
        [
            ("GET", "code", None, Vec::new(), ok),
            ("HEAD", "code", None, Vec::new(), ok),
            ("GET", "policy", None, Vec::new(), ok),
            ("HEAD", "policy", None, Vec::new(), ok),
            ("GET", "meta", None, Vec::new(), ok),
            ("HEAD", "meta", None, Vec::new(), ok),
            ("GET", "props", None, Vec::new(), ok),
            ("HEAD", "props", None, Vec::new(), ok),
            ("GET", "history", None, Vec::new(), ok),
            ("HEAD", "history", None, Vec::new(), ok),
            ("POST", "code", wasm, component(IDENTITY_IMPORT), not_allowed),
            ("PATCH", "code", wasm, component(IDENTITY_IMPORT), not_allowed),
            ("DELETE", "policy", None, Vec::new(), not_allowed),
            ("PUT", "meta", json, b"{}".to_vec(), not_allowed),
            ("DELETE", "props", None, Vec::new(), not_allowed),
            ("DELETE", "history", None, Vec::new(), not_allowed),
            ("GET", "rollback", None, Vec::new(), not_allowed),
            ("DELETE", "rollback", None, Vec::new(), not_allowed),
            ("GET", "nosuch", None, Vec::new(), unknown),
            ("DELETE", "nosuch", None, Vec::new(), unknown),
            ("PUT", "policy", json, br#"{"execute":["public"]}"#.to_vec(), done),
            ("PUT", "props", json, props, done),
            ("PUT", "code", wasm, component(IDENTITY_IMPORT), done),
            ("POST", "rollback", json, rollback, done),
            ("DELETE", "code", None, Vec::new(), done),
        ]
        .map(|(method, property, ctype, body, plain)| PropertyRequest { method, property, ctype, body, plain })
        .into()
    }

    /// Everything the property routes say about the verb, as its owner reads it.
    async fn verb_snapshot(&self, route: &str) -> Vec<(u16, Option<String>, String)> {
        let mut all = Vec::new();
        for property in ["code", "policy", "meta", "props", "history"] {
            let one = self.snapshot(&format!("{route}/{property}")).await;
            assert_eq!(one.0, 200, "{route}/{property}: {}", one.2);
            all.push(one);
        }
        all
    }
}

#[tokio::test]
async fn a_delete_of_a_verbs_code_that_carries_cascade_leaves_the_verb() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let route = fx.p("obj:go");
        fx.verb_with_history(&route).await;
        let before = fx.verb_snapshot(&route).await;
        for q in CASCADE_QUERIES {
            let r = fx.req("DELETE", &format!("{route}/code?{q}"), Some(&fx.alice)).await;
            assert_names(&r, "_cascade", &format!("[{}] DELETE code ?{q}", be.name));
            assert_eq!(fx.verb_snapshot(&route).await, before, "[{}] ?{q} changed the verb", be.name);
        }
        // `a/:v` is another spelling of the route `a:v`.
        let alias = route.replace(":go", "/:go");
        let r = fx.req("DELETE", &format!("{alias}/code?_cascade=refuse"), Some(&fx.alice)).await;
        assert_names(&r, "_cascade", &format!("[{}] DELETE {alias}/code", be.name));
        assert_eq!(fx.verb_snapshot(&route).await, before, "[{}] the alias changed the verb", be.name);
    }
}

/// Without the parameter each request answers as its row says, so the refusal is the parameter's.
#[tokio::test]
async fn cascade_is_refused_on_every_verb_property_and_method() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let route = fx.p("obj:go");
        let requests = fx.verb_with_history(&route).await;
        let before = fx.verb_snapshot(&route).await;
        for p in &requests {
            for q in CASCADE_QUERIES {
                let what = format!("[{}] {} {}?{q}", be.name, p.method, p.property);
                let r = fx.property(p, &route, &format!("?{q}"), Some(&fx.alice)).await;
                if p.method == "HEAD" {
                    assert_eq!((r.status, r.body.as_str()), (StatusCode::BAD_REQUEST, ""), "{what}");
                } else {
                    assert_names(&r, "_cascade", &what);
                }
            }
            assert_eq!(fx.verb_snapshot(&route).await, before, "[{}] {} {}", be.name, p.method, p.property);
        }
        for p in &requests {
            let r = fx.property(p, &route, "", Some(&fx.alice)).await;
            assert_eq!(r.status, p.plain, "[{}] {} {}: {}", be.name, p.method, p.property, r.body);
        }
    }
}

/// The request alone decides, so a caller with no authority over the verb learns nothing from the answer.
#[tokio::test]
async fn a_parameter_on_a_verb_property_is_refused_alike_whatever_is_at_the_route() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let (route, absent) = (fx.p("obj:go"), fx.p("none:go"));
        for p in fx.verb_with_history(&route).await {
            for q in ["?_cascade=refuse", "?zz=1", "?access_token=x"] {
                let here = fx.property(&p, &route, q, Some(&fx.bob)).await;
                let there = fx.property(&p, &absent, q, Some(&fx.bob)).await;
                let what = format!("[{}] {} {}{q}", be.name, p.method, p.property);
                assert_eq!(here.status, StatusCode::BAD_REQUEST, "{what}: {}", here.body);
                assert_eq!(here.shape(&route), there.shape(&absent), "{what}");
            }
        }
    }
}

/// What the credential alone decides is answered first, as on an object path.
#[tokio::test]
async fn a_parameter_on_a_verb_property_keeps_the_refusals_of_the_credential() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let route = fx.p("obj:go");
        let requests = fx.verb_with_history(&route).await;
        let before = fx.verb_snapshot(&route).await;
        let sub = crate::tests::failure_authority_tests::sub_token(&fx.st, "alice", &fx.p("obj")).await;
        let reader = crate::tests::failure_authority_tests::delegated(&fx.st, "alice", true).await;
        for (who, tok, status) in [
            ("anonymous", None, StatusCode::UNAUTHORIZED),
            ("sub-token", Some(sub.as_str()), StatusCode::FORBIDDEN),
            ("read-only grant", Some(reader.as_str()), StatusCode::FORBIDDEN),
        ] {
            for p in &requests {
                for q in ["?_cascade=refuse", "?zz=1", "?access_token=x"] {
                    let what = format!("[{}] {who} {} {}{q}", be.name, p.method, p.property);
                    let reads = matches!(p.method, "GET" | "HEAD");
                    let with = fx.property(p, &route, q, tok).await;
                    if reads && who != "sub-token" {
                        assert_eq!(with.status, StatusCode::BAD_REQUEST, "{what}: {}", with.body);
                        continue;
                    }
                    let plain = fx.property(p, &route, "", tok).await;
                    assert_eq!(plain.status, status, "{what}: control: {}", plain.body);
                    assert_eq!(with.shape(&route), plain.shape(&route), "{what}");
                }
            }
        }
        assert_eq!(fx.verb_snapshot(&route).await, before, "[{}]", be.name);
    }
}

/// `OPTIONS` reads no query, a nested path is not addressable, and an empty query carries no parameter.
#[tokio::test]
async fn what_carries_no_judged_parameter_answers_as_before_on_a_verb_property() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let route = fx.p("obj:go");
        fx.verb_with_history(&route).await;
        for (method, rest, status) in [
            ("GET", format!("{route}/meta?"), StatusCode::OK),
            ("GET", format!("{route}/meta?&&"), StatusCode::OK),
            ("OPTIONS", format!("{route}/code?_cascade=refuse"), StatusCode::NO_CONTENT),
            ("OPTIONS", format!("{route}/code?zz=1"), StatusCode::NO_CONTENT),
            ("OPTIONS", format!("{route}/meta?access_token=x"), StatusCode::NO_CONTENT),
            ("DELETE", format!("{route}:in/code?_cascade=refuse"), StatusCode::NOT_IMPLEMENTED),
            ("DELETE", format!("{route}:in/code?zz=1"), StatusCode::NOT_IMPLEMENTED),
        ] {
            let r = fx.req(method, &rest, Some(&fx.alice)).await;
            assert_eq!(r.status, status, "[{}] {method} {rest}: {}", be.name, r.body);
        }
        fx.verb_snapshot(&route).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Any other name on a verb property: refused too, since no property defines a parameter (restactd#2576).
// ---------------------------------------------------------------------------------------------

/// A query, and the one name the refusal reports: an `access_token` or `_` name first, else the first sent.
const UNKNOWN_QUERIES: [(&str, &str); 17] = [
    ("zz=1", "zz"),
    ("zz", "zz"),
    ("%7A%7a=1", "zz"),
    ("input=x", "input"),
    ("raw=1", "raw"),
    ("access_token=s3cr3t", "access_token"),
    ("access%5Ftoken=s3cr3t", "access_token"),
    ("_x=1", "_x"),
    ("%5Fx=1", "_x"),
    ("cascade=refuse", "cascade"),
    ("_Cascade=refuse", "_Cascade"),
    ("%255Fcascade=refuse", "%5Fcascade"),
    ("zz=_cascade", "zz"),
    ("zz=1&yy=2", "zz"),
    ("zz=1&access_token=s3cr3t", "access_token"),
    ("_x=1&access_token=s3cr3t", "_x"),
    ("access_token=s3cr3t&_cascade=refuse", "access_token"),
];

/// Without the parameter each request answers as its row says, so the refusal is the parameter's.
#[tokio::test]
async fn an_unknown_name_is_refused_on_every_verb_property_and_method() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Cfg::default());
        let _s = be.scratch(&fx.root);
        let route = fx.p("obj:go");
        let requests = fx.verb_with_history(&route).await;
        let before = fx.verb_snapshot(&route).await;
        for p in &requests {
            for (q, name) in UNKNOWN_QUERIES {
                let what = format!("[{}] {} {}?{q}", be.name, p.method, p.property);
                let r = fx.property(p, &route, &format!("?{q}"), Some(&fx.alice)).await;
                if p.method == "HEAD" {
                    assert_eq!((r.status, r.body.as_str()), (StatusCode::BAD_REQUEST, ""), "{what}");
                } else {
                    assert_names(&r, name, &what);
                    assert!(!r.body.contains("s3cr3t"), "{what} echoes the value: {}", r.body);
                }
            }
            assert_eq!(fx.verb_snapshot(&route).await, before, "[{}] {} {}", be.name, p.method, p.property);
        }
        for p in &requests {
            let r = fx.property(p, &route, "", Some(&fx.alice)).await;
            assert_eq!(r.status, p.plain, "[{}] {} {}: {}", be.name, p.method, p.property, r.body);
        }
    }
}

/// A client that sends `_cascade` here meant the object, so the detail says where the parameter belongs.
#[tokio::test]
async fn the_refusal_of_cascade_on_a_verb_property_points_to_the_object() {
    let be = backends().remove(0);
    let fx = Fx::new(be.store.clone(), Cfg::default());
    let _s = be.scratch(&fx.root);
    let route = fx.p("obj:go");
    for p in fx.verb_with_history(&route).await.iter().filter(|p| p.method != "HEAD") {
        let r = fx.property(p, &route, "?_cascade=refuse", Some(&fx.alice)).await;
        let detail = r.json()["detail"].as_str().unwrap_or("").to_string();
        assert!(detail.contains("only the DELETE of an object takes it"), "{} {}: {detail}", p.method, p.property);
    }
}

/// An empty name, bytes that are not UTF-8, a stray `%` and a control character are names like any other.
#[tokio::test]
async fn an_odd_name_on_a_verb_property_is_refused_and_named() {
    let be = backends().remove(0);
    let fx = Fx::new(be.store.clone(), Cfg::default());
    let _s = be.scratch(&fx.root);
    let route = fx.p("obj:go");
    fx.verb_with_history(&route).await;
    for (q, name, shown) in [
        ("=x", "", ""),
        ("=", "", ""),
        ("%FF=1", "\u{FFFD}", "\\u{fffd}"),
        ("%zz=1", "%zz", "%zz"),
        ("a%01b=1", "a\u{1}b", "a\\u{1}b"),
        ("%C3%A9=1", "\u{e9}", "\\u{e9}"),
    ] {
        for (method, property) in [("GET", "meta"), ("GET", "code"), ("DELETE", "code"), ("PUT", "code")] {
            let what = format!("{method} {property}?{q}");
            let r = fx.req(method, &format!("{route}/{property}?{q}"), Some(&fx.alice)).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: {}", r.body);
            let j = r.json();
            let detail = j["detail"].as_str().unwrap_or("");
            assert!(detail.contains(&format!("'{shown}'")), "{what}: {detail}");
            // `PUT …/code` escapes the name here too, as `POST /act/modules` does.
            let source = if method == "PUT" { shown } else { name };
            assert_eq!(j["errors"][0]["source"]["parameter"], source, "{what}: {}", r.body);
        }
    }
    fx.verb_snapshot(&route).await;
}
