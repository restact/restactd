//! `If-Match` on `POST /act/modules` replaces a verb only while its `deploymentTag` still matches: a
//! strong tag over the code and the descriptor without the data properties (feature
//! `verb-conditional-deployment`).
//! Run with `cargo test -p restactd --lib verb_conditional_deployment`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderValue, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::executors::Executor;
use crate::http_verb::HttpVerbsConfig;
use crate::management::deploy_params;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::secrets::SecretsBackend;
use crate::store::{FsStore, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::tests::link_at_deploy_tests::verb_component;
use crate::tests::secrets_rig::Vault;
use crate::wasm_exec::{Limits, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const WASM: &str = "application/wasm";
const JS: &str = "text/javascript";
const TOKEN: &str = "verb-conditional-deployment";

#[derive(Clone, Copy, PartialEq)]
enum Backend {
    InProcess,
    Isolation,
}

impl Backend {
    const ALL: [Backend; 2] = [Backend::InProcess, Backend::Isolation];

    fn name(self) -> &'static str {
        match self {
            Backend::InProcess => "in-process",
            Backend::Isolation => "isolation",
        }
    }
}

struct Reply {
    status: StatusCode,
    text: String,
    json: Value,
}

impl Reply {
    fn show(&self) -> String {
        format!("{} {}", self.status, self.text)
    }

    /// The `deploymentTag` member, which a `201` and `meta` both carry.
    fn tag(&self) -> String {
        let tag = self.json["deploymentTag"].as_str();
        tag.unwrap_or_else(|| panic!("no deploymentTag: {}", self.show())).to_string()
    }

    fn assert_problem(&self, status: StatusCode, code: &str, what: &str) {
        assert_eq!((self.status, self.json["restact_code"].as_str()), (status, Some(code)), "{what}: {}", self.text);
    }

    fn assert_412(&self, what: &str) {
        self.assert_problem(StatusCode::PRECONDITION_FAILED, "precondition-failed", what);
    }

    fn assert_400(&self, what: &str) {
        self.assert_problem(StatusCode::BAD_REQUEST, "invalid-input", what);
    }

    fn assert_201(&self, what: &str) {
        assert_eq!(self.status, StatusCode::CREATED, "{what}: {}", self.text);
    }
}

/// A host with every deploy parameter switched on, over the filesystem store in `dir`.
struct Host {
    st: Arc<AppState>,
    inner: Option<Arc<WasmtimeExecutor>>,
}

impl Host {
    fn on(backend: Backend, dir: &Path) -> Host {
        let open = || Arc::new(FsStore::open(crate::store::fs_store_root(dir)).expect("open FsStore"));
        let store: Arc<dyn Store> = open();
        let cfg = match crate::egress::decide_egress_boot(
            Some("api.example.com:443"),
            Some("ws/{ws}/connectors"),
            false,
            true,
            Default::default(),
        ) {
            crate::egress::EgressBoot::On { config, .. } => config,
            other => panic!("expected the feature to configure, got {other:?}"),
        };
        let backend_secrets: Arc<dyn SecretsBackend> = Arc::new(Vault::default());
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        inner.set_egress_config(cfg.clone());
        inner.set_secrets_backend(backend_secrets.clone());
        let (exec, inner): (Arc<dyn Executor>, _) = match backend {
            Backend::InProcess => {
                let inner = Arc::new(inner);
                (inner.clone(), Some(inner))
            }
            Backend::Isolation => {
                open().page_token_key(&[7u8; 32]).expect("page-token key");
                let data = dir.to_str().unwrap().to_string();
                let mut pe = ProcessExecutor::new(inner, Some(data)).expect("process executor");
                pe.set_confinement(None);
                pe.with_test_compile_child();
                pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
                pe.set_worker_timeout_ms(60_000);
                (Arc::new(pe), None)
            }
        };
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.egress = Some(cfg);
        st.secrets_backend = Some(backend_secrets);
        st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-a"], &[], true));
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        Host { st, inner }
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        who: &str,
        ctype: &str,
        headers: &[(&str, &[u8])],
        body: &[u8],
    ) -> Reply {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
            .header(header::CONTENT_TYPE, ctype);
        for (name, value) in headers {
            b = b.header(*name, HeaderValue::from_bytes(value).expect("header value"));
        }
        let router = crate::build_router(self.st.clone(), Vec::new());
        let resp = router.oneshot(b.body(Body::from(body.to_vec())).expect("request")).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        Reply { status, text, json }
    }

    async fn post(&self, who: &str, verb: &str, query: &str, headers: &[(&str, &[u8])], up: &Upload) -> Reply {
        let uri = format!("/act/modules?verb={}&{query}", enc(verb));
        self.call("POST", &uri, who, up.media, headers, &up.bytes).await
    }

    /// An unconditional deploy by alice that must succeed.
    async fn deploy(&self, verb: &str, query: &str, up: &Upload) -> Reply {
        let r = self.post("alice", verb, query, &[], up).await;
        r.assert_201(&format!("deploy {verb}?{query}"));
        r
    }

    /// A deploy by alice under `If-Match: tag`.
    async fn replace(&self, verb: &str, query: &str, tag: &str, up: &Upload) -> Reply {
        self.post("alice", verb, query, &[("if-match", tag.as_bytes())], up).await
    }

    async fn prop(&self, method: &str, verb: &str, prop: &str, ctype: &str, body: &[u8]) -> Reply {
        self.call(method, &format!("/act/{}/{prop}", enc(verb)), "alice", ctype, &[], body).await
    }

    async fn meta(&self, verb: &str) -> Reply {
        let r = self.prop("GET", verb, "meta", WASM, b"").await;
        assert_eq!(r.status, StatusCode::OK, "meta {verb}: {}", r.text);
        r
    }

    async fn run(&self, verb: &str) -> StatusCode {
        // The component fixture answers out of address 0, where a non-empty input would be written.
        self.call("POST", &format!("/act/{}", enc(verb)), "alice", "text/plain", &[], b"").await.status
    }

    fn record(&self, verb: &str) -> Value {
        let rec = self.st.store.deployment(&crate::registry::canonical_route(verb)).expect("store read");
        serde_json::to_value(rec).expect("record as JSON")
    }

    /// Whether anything is stored at `verb`.
    fn stored(&self, verb: &str) -> bool {
        !self.record(verb).is_null()
    }

    async fn allow_writer(&self, verb: &str, who: &str) {
        let policy = json!({"read": "owner", "execute": "owner", "write": ["owner", format!("sub:{who}")]});
        let r = self.prop("PUT", verb, "policy", "application/json", policy.to_string().as_bytes()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "setup policy: {}", r.text);
    }

    async fn put_secret(&self, name: &str, verb: &str) {
        let listed = json!([{"route": verb, "owner": "alice"}]);
        let body = json!({ "value": "k".repeat(32), "verifiers": listed }).to_string();
        let r = self.call("PUT", &format!("/secrets/{name}"), "alice", "application/json", &[], body.as_bytes()).await;
        assert!(r.status.is_success(), "setup secret {name}: {}", r.show());
    }
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

struct Upload {
    media: &'static str,
    bytes: Vec<u8>,
}

fn component(extra: &str) -> Upload {
    Upload { media: WASM, bytes: verb_component(extra) }
}

fn plain() -> Upload {
    component("")
}

/// A component with different bytes that does the same.
fn other() -> Upload {
    component("(core module)")
}

fn importing(names: &[&str]) -> Upload {
    let imports: Vec<String> =
        names.iter().map(|n| format!(r#"(import "rest-act:plugin/{n}@0.1.0" (instance))"#)).collect();
    component(&imports.join(" "))
}

const SCHEMA: &str = "%7B%22type%22%3A%22object%22%7D";

/// Enough calls that an order taken from a hash set would differ between two deploys.
const CALLS: &str = "calls=a:x,b:x,c:x,d:x,e:x,f:x,g:x,h:x,i:x,j:x,k:x,l:x";

fn data_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn is_strong_tag(tag: &str) -> bool {
    tag.len() > 2 && tag.starts_with('"') && tag.ends_with('"') && !tag[1..tag.len() - 1].contains(['"', ',', ' '])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_token_is_advertised_with_or_without_the_optional_features() {
    let dir = data_dir();
    let full = Host::on(Backend::InProcess, dir.path()).st;
    let bare = crate::tests::grants_tests::state_on(Arc::new(crate::store::MemStore::new()));
    crate::discovery::refresh_advertised_features(&bare);
    for (name, st) in [("full", full), ("bare", bare)] {
        let host = Host { st, inner: None };
        let r = host.call("GET", "/.well-known/restact", "alice", WASM, &[], b"").await;
        let features = r.json["service"]["features"].as_array().unwrap_or_else(|| panic!("no features: {}", r.text));
        assert!(features.iter().any(|f| f == TOKEN), "{name}: {TOKEN} not advertised: {features:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_deploy_and_meta_carry_one_strong_tag() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let made = host.deploy("cd1/a:v", &format!("kind=action&{CALLS}"), &plain()).await;
        let tag = made.tag();
        assert!(is_strong_tag(&tag), "[{n}] not a quoted strong entity tag: {tag}");
        assert_eq!(host.meta("cd1/a:v").await.tag(), tag, "[{n}] meta and the 201 differ");
        assert_eq!(host.meta("cd1/a:v").await.tag(), tag, "[{n}] two reads differ");
        let meta = host.meta("cd1/a:v").await;
        assert!(meta.json["verb"].get("deploymentTag").is_none(), "[{n}] the tag is not part of the descriptor");
        // The tag is a function of the stored record: either executor, after a restart, gives the same one.
        for again in Backend::ALL {
            let restarted = Host::on(again, dir.path());
            let got = restarted.meta("cd1/a:v").await.tag();
            assert_eq!(got, tag, "[{n}] a restart as {} changed the tag", again.name());
        }
    }
}

struct Row {
    name: &'static str,
    /// The query and body deployed first, then those deployed over it.
    before: (&'static str, fn() -> Upload),
    after: (&'static str, fn() -> Upload),
}

fn row(name: &'static str, before: &'static str, after: &'static str, up: fn() -> Upload) -> Row {
    Row { name, before: (before, up), after: (after, up) }
}

fn with_object() -> Upload {
    importing(&["object"])
}
fn with_compose() -> Upload {
    importing(&["compose"])
}
fn with_event() -> Upload {
    importing(&["event"])
}
fn with_llm() -> Upload {
    importing(&["llm"])
}

/// One change per deploy parameter that a deployment tag must notice.
fn changing_rows() -> Vec<Row> {
    const HTTP: &str = "kind=action&http=true";
    let mut rows = vec![
        row("kind", "kind=action", "kind=function", plain),
        row("calls", "kind=action", "kind=action&calls=a:x", plain),
        row("produces", "kind=action", "kind=action&produces=text/plain", plain),
        row("description", "kind=action", "kind=action&description=d", plain),
        row("object", "kind=action", "kind=action&object=deny", with_object),
        row("compose", "kind=action", "kind=action&compose=deny", with_compose),
        row("event", "kind=action", "kind=action&event=allow", with_event),
        row("llm", "kind=action", "kind=action&llm=allow", with_llm),
        row("fuel", "kind=action", "kind=action&fuel=2000000", plain),
        row("mem_mb", "kind=action", "kind=action&mem_mb=16", plain),
        row("wall_ms", "kind=action", "kind=action&wall_ms=3000", plain),
        row("runs_as", "kind=action", "kind=action&runs_as=owner", plain),
        row("invoker", "kind=action", "kind=action&invoker=1", plain),
        row("requires", "kind=action", "kind=action&requires=data-plane", plain),
        row("http", "kind=action", HTTP, plain),
        row("request_headers", HTTP, "kind=action&http=true&request_headers=x-a", plain),
        row("request_query", HTTP, "kind=action&http=true&request_query=a", plain),
        row("http_produces", HTTP, "kind=action&http=true&http_produces=text/plain", plain),
        row("redirects", HTTP, "kind=action&http=true&redirects=same-origin", plain),
        row(
            "verify",
            "kind=action&exec=public&http=true",
            "kind=action&http=true&verify=github&verify_secret=ws/1/secrets/one",
            plain,
        ),
    ];
    for (name, param) in [("input_schema", "input_schema"), ("output_schema", "output_schema")] {
        let after: &'static str = format!("kind=action&{param}={SCHEMA}").leak();
        rows.push(row(name, "kind=action", after, plain));
    }
    rows.push(Row { name: "the code", before: ("kind=action", plain), after: ("kind=action", other) });
    rows
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_deploy_parameter_and_the_code_change_the_tag() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let rows = changing_rows();
        // `lang` has its own test; these never enter the tag, and `webhook=allow` is refused.
        let elsewhere = ["verb", "lang", "exec", "verify_secret", "webhook"];
        let missing: Vec<_> = deploy_params(&host.st)
            .into_iter()
            .filter(|p| !elsewhere.contains(p) && !rows.iter().any(|r| r.name == *p))
            .collect();
        assert!(missing.is_empty(), "[{n}] no row for {missing:?}");

        let mut failed = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let verb = format!("cd2/r{i}:v");
            if r.name == "verify" {
                host.put_secret("ws/1/secrets/one", &verb).await;
            }
            let first = host.deploy(&verb, r.before.0, &r.before.1()).await;
            let second = host.deploy(&verb, r.after.0, &r.after.1()).await;
            match (first.json["deploymentTag"].as_str(), second.json["deploymentTag"].as_str()) {
                (Some(a), Some(b)) if a != b => {
                    if host.meta(&verb).await.json["deploymentTag"] != b {
                        failed.push(format!("{}: meta differs from the 201", r.name));
                    }
                }
                (Some(a), Some(_)) => failed.push(format!("{}: the tag stayed {a}", r.name)),
                _ => failed.push(format!("{}: no deploymentTag", r.name)),
            }
        }
        assert!(failed.is_empty(), "[{n}]\n{}", failed.join("\n"));
    }
}

fn have_runner(env: &str, require: &str, rel: &str) -> Option<String> {
    let p = std::env::var(env)
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(rel));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(std::env::var(require).as_deref() != Ok("1"), "{require}=1 but no runner at {}", p.display());
    eprintln!("  (skip) runner unavailable: {}", p.display());
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_source_in_another_language_changes_the_tag() {
    let js = have_runner(
        "RESTACT_JS_RUNNER_WASM",
        "RESTACT_REQUIRE_JS",
        "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm",
    );
    let py = have_runner(
        "RESTACT_PY_RUNNER_WASM",
        "RESTACT_REQUIRE_PY",
        "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm",
    );
    let (Some(js), Some(py)) = (js, py) else { return };
    let dir = data_dir();
    let host = Host::on(Backend::InProcess, dir.path());
    crate::bootstrap::bootstrap_js_runner(&host.st, &js);
    crate::bootstrap::bootstrap_py_runner(&host.st, &py);
    // One statement that both languages parse.
    let source = |media| Upload { media, bytes: b"x = 1".to_vec() };
    let q = "kind=action&wall_ms=30000";
    let as_js = host.deploy("cd3/a:v", &format!("{q}&lang=text/javascript"), &source(JS)).await;
    let as_py = host.deploy("cd3/a:v", &format!("{q}&lang=text/x-python"), &source("text/x-python")).await;
    assert_eq!(as_js.json["sha256"], as_py.json["sha256"], "control: the stored code is the same");
    assert_ne!(as_js.tag(), as_py.tag(), "the language is not in the tag");
    assert_eq!(host.meta("cd3/a:v").await.tag(), as_py.tag());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_tag_leaves_out_does_not_change_it() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let verb = "cd4/{id}:v";
        let q = format!("kind=action&{CALLS}&description=d&input_schema={SCHEMA}");
        let tag = host.deploy(verb, &q, &with_object()).await.tag();

        assert_eq!(host.deploy(verb, &q, &with_object()).await.tag(), tag, "[{n}] the same deploy again");
        // `exec` sets part of the policy only.
        let opened = host.deploy(verb, &format!("{q}&exec=public"), &with_object()).await;
        assert_eq!(opened.tag(), tag, "[{n}] exec changed the tag");

        host.allow_writer(verb, "bob").await;
        assert_eq!(host.meta(verb).await.tag(), tag, "[{n}] a policy write changed the tag");

        let props = json!({"dataProperties": [{"name": "colour", "default": "red"}]}).to_string();
        let r = host.prop("PUT", verb, "props", "application/json", props.as_bytes()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] setup props: {}", r.text);
        let meta = host.meta(verb).await;
        assert!(meta.json["verb"]["dataProperties"].is_array(), "[{n}] control: meta shows them: {}", meta.text);
        assert_eq!(meta.tag(), tag, "[{n}] a props write changed the tag");

        // The secret's name is not shown, so a change of it alone is not noticed.
        let hook = "cd4/hook:v";
        let gated = |s: &str| format!("kind=action&exec=public&http=true&verify=github&verify_secret={s}");
        host.put_secret("ws/1/secrets/one", hook).await;
        host.put_secret("ws/1/secrets/two", hook).await;
        let one = host.deploy(hook, &gated("ws/1/secrets/one"), &plain()).await.tag();
        let two = host.deploy(hook, &gated("ws/1/secrets/two"), &plain()).await.tag();
        assert_eq!(one, two, "[{n}] the secret's name is in the tag");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_code_write_through_the_code_property_changes_the_tag() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let tag = host.deploy("cd5/a:v", "kind=action", &plain()).await.tag();
        let r = host.prop("PUT", "cd5/a:v", "code", WASM, &other().bytes).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert_ne!(host.meta("cd5/a:v").await.tag(), tag, "[{n}] PUT :verb/code left the tag");
        host.replace("cd5/a:v", "kind=action", &tag, &plain()).await.assert_412("the tag from before a PUT");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_current_tag_replaces_and_a_stale_one_changes_nothing() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let verb = "cd6/a:v";
        let first = host.deploy(verb, "kind=action&fuel=2000000", &plain()).await.tag();
        let replaced = host.replace(verb, "kind=action&fuel=3000000", &first, &other()).await;
        replaced.assert_201("the current tag");
        let current = replaced.tag();
        assert_ne!(current, first, "[{n}] the replacement has its own tag");

        let record = host.record(verb);
        let weak = format!("W/{current}");
        let stale = host.replace(verb, "kind=action&description=late&object=deny", &first, &plain()).await;
        stale.assert_412("a stale tag");
        for (what, sent) in [("weak", weak.as_str()), ("unquoted", current.trim_matches('"')), ("empty", "")] {
            host.replace(verb, "kind=action", sent, &plain()).await.assert_412(what);
        }
        assert_eq!(host.record(verb), record, "[{n}] a refusal wrote the record");
        assert_eq!(host.meta(verb).await.tag(), current, "[{n}]");
        assert_eq!(host.run(verb).await, StatusCode::OK, "[{n}] the stored verb still answers");

        // A list holding the tag matches, as does `*`.
        let list = format!("\"nope\", {current}");
        let listed = host.replace(verb, "kind=action&fuel=4000000", &list, &plain()).await;
        listed.assert_201("a list with one match");
        host.replace(verb, "kind=action&fuel=5000000", "*", &other()).await.assert_201("*");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_editor_does_not_undo_an_options_change() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let verb = "cd7/a:v";
        host.deploy(verb, "kind=action", &plain()).await;
        let read_by_both = host.meta(verb).await.tag();
        let limited = host.replace(verb, "kind=action&fuel=2000000", &read_by_both, &plain()).await;
        limited.assert_201("the first editor");
        let record = host.record(verb);
        let r = host.replace(verb, "kind=action", &read_by_both, &other()).await;
        r.assert_412("the second editor");
        assert!(r.text.contains("meta"), "[{n}] the refusal says where to read the tag: {}", r.text);
        assert_eq!(host.record(verb), record, "[{n}] the first editor's change was undone");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_code_tag_is_refused_and_the_refusal_names_the_deployment_tag() {
    let dir = data_dir();
    let host = Host::on(Backend::InProcess, dir.path());
    let made = host.deploy("cd8/a:v", "kind=action", &plain()).await;
    let code_tag = format!("\"{}\"", made.json["sha256"].as_str().expect("sha256"));
    let r = host.replace("cd8/a:v", "kind=action", &code_tag, &other()).await;
    r.assert_412("the code tag");
    let detail = r.json["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("deploymentTag"), "the detail does not name deploymentTag: {detail}");
    assert!(!r.text.contains(made.tag().trim_matches('"')), "the refusal holds the current tag: {}", r.text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_definition_at_the_exact_route_if_match_creates_nothing() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let parent = host.deploy("cd9:v", "kind=action", &plain()).await;
        let inherited = host.meta("cd9/child:v").await;
        assert_eq!(inherited.json["verb"]["name"], "v", "[{n}] control: the child inherits the verb");
        let tags = [parent.json["deploymentTag"].as_str().unwrap_or("\"none\"").to_string(), "*".to_string()];
        for verb in ["cd9/child:v", "cd9/absent:w"] {
            for tag in &tags {
                let r = host.replace(verb, "kind=action", tag, &other()).await;
                r.assert_412(&format!("[{n}] If-Match {tag} at {verb}"));
                assert!(!host.stored(verb), "[{n}] {verb} was created");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_preconditions_are_400_and_come_before_the_comparison() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let verb = "cd10/a:v";
        let tag = host.deploy(verb, "kind=action", &plain()).await.tag();
        let record = host.record(verb);
        let malformed: &[u8] = b"\"\xff\"";
        for route in [verb, "cd10/absent:v"] {
            for (what, query, headers) in [
                ("malformed", "kind=action", vec![("if-match", malformed)]),
                ("both preconditions", "kind=action", vec![("if-match", tag.as_bytes()), ("if-none-match", &b"*"[..])]),
                ("both, stale", "kind=action", vec![("if-match", &b"\"old\""[..]), ("if-none-match", &b"*"[..])]),
                ("exec", "kind=action&exec=public", vec![("if-match", tag.as_bytes())]),
                ("exec, stale tag", "kind=action&exec=owner", vec![("if-match", &b"\"old\""[..])]),
                ("exec and *", "kind=action&exec=public", vec![("if-match", &b"*"[..])]),
            ] {
                let r = host.post("alice", route, query, &headers, &other()).await;
                r.assert_400(&format!("[{n}] {what} at {route}"));
            }
        }
        assert_eq!(host.record(verb), record, "[{n}] a refusal wrote the record");
        assert!(!host.stored("cd10/absent:v"), "[{n}] a refusal created the verb");
        // Control: the field itself is accepted, so each refusal above was for its own reason.
        host.replace(verb, "kind=action", &tag, &other()).await.assert_201(&format!("[{n}] the field alone"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_without_write_learns_nothing_from_if_match() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let verb = "cd11/a:v";
        let tag = host.deploy(verb, "kind=action", &plain()).await.tag();
        let record = host.record(verb);
        let bare = host.post("carol", verb, "kind=action", &[], &other()).await;
        bare.assert_problem(StatusCode::FORBIDDEN, "forbidden", "control: carol may not write");
        for (what, query, headers) in [
            ("right tag", "kind=action", vec![("if-match", tag.as_bytes())]),
            ("wrong tag", "kind=action", vec![("if-match", &b"\"wrong\""[..])]),
            ("star", "kind=action", vec![("if-match", &b"*"[..])]),
            ("malformed", "kind=action", vec![("if-match", &b"\"\xff\""[..])]),
            ("both", "kind=action", vec![("if-match", &b"*"[..]), ("if-none-match", &b"*"[..])]),
            ("exec", "kind=action&exec=public", vec![("if-match", tag.as_bytes())]),
        ] {
            let r = host.post("carol", verb, query, &headers, &other()).await;
            assert_eq!((r.status, &r.text), (bare.status, &bare.text), "[{n}] {what}");
        }
        assert_eq!(host.record(verb), record, "[{n}]");
        // Control: the same tag replaces for a caller who may write.
        host.replace(verb, "kind=action", &tag, &other()).await.assert_201(&format!("[{n}] the owner"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writer_who_may_not_read_gets_the_tag_from_its_own_deploy_only() {
    let dir = data_dir();
    let host = Host::on(Backend::InProcess, dir.path());
    let verb = "cd12/a:v";
    let tag = host.deploy(verb, "kind=action", &plain()).await.tag();
    host.allow_writer(verb, "bob").await;
    let stale: &[(&str, &[u8])] = &[("if-match", b"\"old\"")];
    let r = host.post("bob", verb, "kind=action", stale, &other()).await;
    r.assert_412("bob, a stale tag");
    assert!(!r.text.contains(tag.trim_matches('"')), "the 412 holds the current tag: {}", r.text);
    let made = host.post("bob", verb, "kind=action", &[("if-match", tag.as_bytes())], &other()).await;
    made.assert_201("bob, the right tag");
    assert_eq!(made.tag(), host.meta(verb).await.tag());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_racing_deploys_with_one_tag_exactly_one_wins() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        for i in 0..8 {
            let verb = format!("cd13/r{i}:v");
            let tag = host.deploy(&verb, "kind=action", &plain()).await.tag();
            let (u1, u2) = (plain(), other());
            let (a, b) = tokio::join!(
                host.replace(&verb, "kind=action&fuel=2000000", &tag, &u1),
                host.replace(&verb, "kind=action&fuel=3000000", &tag, &u2)
            );
            let mut got = [a.status, b.status];
            got.sort();
            let want = [StatusCode::CREATED, StatusCode::PRECONDITION_FAILED];
            assert_eq!(got, want, "[{n}] {verb}: {} / {}", a.text, b.text);
            let winner = if a.status == StatusCode::CREATED { a.tag() } else { b.tag() };
            assert_eq!(host.meta(&verb).await.tag(), winner, "[{n}] {verb}: the stored verb is the winner's");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_verb_has_no_deployment_tag() {
    let dir = data_dir();
    let host = Host::on(Backend::InProcess, dir.path());
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    spec.limits = Limits::default();
    let exec = host.inner.as_ref().expect("in-process executor");
    exec.register_native_verb("cd14/n:nat", spec, Arc::new(|_| Ok(b"{}".to_vec())));
    host.deploy("cd14/u:v", "kind=action", &plain()).await;
    host.meta("cd14/u:v").await.tag();
    let meta = host.meta("cd14/n:nat").await;
    assert!(meta.json.get("deploymentTag").is_none(), "a native cannot be deployed over: {}", meta.text);
}

/// Removes the stored bytes of the component `sha`.
fn lose_code(dir: &Path, sha: &str) {
    let blobs = crate::store::fs_store_root(dir).join("blobs");
    let lost: Vec<_> = std::fs::read_dir(&blobs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().is_some_and(|f| f.to_string_lossy().starts_with(sha)))
        .collect();
    assert!(!lost.is_empty(), "control: the code is where the test removes it");
    for p in lost {
        std::fs::remove_file(p).unwrap();
    }
}

/// The tag names the lost code by its hash, so it still proves what the deploy replaces, and the deploy repairs the verb.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn over_lost_code_the_tag_of_meta_admits_the_repair() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = data_dir();
        let host = Host::on(backend, dir.path());
        let verb = "cd15/a:v";
        let made = host.deploy(verb, "kind=action", &plain()).await;
        let tag = made.tag();
        lose_code(dir.path(), made.json["sha256"].as_str().expect("sha256"));
        assert_eq!(host.meta(verb).await.tag(), tag, "[{n}] meta shows the tag without reading the code");
        let record = host.record(verb);
        for (what, sent) in [("another tag", "\"old\""), ("a stale list", "\"old\","), ("empty", "")] {
            host.replace(verb, "kind=action", sent, &other()).await.assert_412(&format!("[{n}] {what}"));
        }
        assert_eq!(host.record(verb), record, "[{n}] a refusal wrote the record");
        let repaired = host.replace(verb, "kind=action", &tag, &other()).await;
        repaired.assert_201(&format!("[{n}] the tag of meta"));
        assert_eq!(host.run(verb).await, StatusCode::OK, "[{n}]");

        lose_code(dir.path(), repaired.json["sha256"].as_str().expect("sha256"));
        host.replace(verb, "kind=action", "*", &plain()).await.assert_201(&format!("[{n}] *"));
        assert_eq!(host.run(verb).await, StatusCode::OK, "[{n}]");
    }
}
