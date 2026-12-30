//! A `readers:` matcher whose store read failed (ADR-0108 D7): a decision that depended on it is `503`
//! `unavailable` with `Retry-After`, never the `401`/`403` of a caller who may not. A listing keeps hiding the verb.
//!
//! The fault is injected below the store, so the parent and an isolation worker fail alike
//! unless a test says otherwise.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::fault_store_tests::FaultStore;
use super::grants_tests::{token, uniq, SECRET};
use crate::app_state::AppState;
use crate::store::{FsStore, Store};
use crate::wasm_exec::WasmtimeExecutor;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Be {
    InProc,
    Proc,
}

const BOTH: [Be; 2] = [Be::InProc, Be::Proc];

struct Fx {
    st: Arc<AppState>,
    fault: Arc<FaultStore>,
    dir: tempfile::TempDir,
    composer: tokio::sync::OnceCell<()>,
}

struct R {
    status: StatusCode,
    retry_after: Option<String>,
    text: String,
    json: Value,
}

/// Composes each comma-separated route and reports each outcome.
const COMPOSER: &str = r#"function invoke(i) {
    return i.split(",").map(function (r) {
        try { compose(r); return "ran"; } catch (e) { return "refused:" + String(e.message).split(String.fromCharCode(1))[2]; }
    }).join(",");
}"#;

/// An injected fault, with what to put back.
struct Broken {
    file: PathBuf,
    saved: Option<Vec<u8>>,
}

impl Fx {
    /// A host with policy inheritance on.
    fn new(be: Be) -> Fx {
        Fx::with(be, true)
    }

    fn with(be: Be, inherit: bool) -> Fx {
        let dir = tempfile::tempdir().expect("tempdir");
        let fs: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("store"));
        fs.page_token_key(&[7u8; 32]).expect("page-token key");
        let fault = FaultStore::new(fs);
        let store: Arc<dyn Store> = fault.clone();
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        inner.set_policy_inheritance(inherit);
        let exec: Arc<dyn crate::executors::Executor> = match be {
            Be::InProc => Arc::new(inner),
            Be::Proc => {
                let data = dir.path().to_str().unwrap().to_string();
                let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(data)).expect("process executor");
                pe.set_confinement(None);
                // A worker reads the switch from its environment, not from the parent's executor.
                pe.set_worker_env("RESTACT_POLICY_INHERITANCE", usize::from(inherit));
                pe.with_test_compile_child();
                pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
                Arc::new(pe)
            }
        };
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        if let Some(js) = crate::tests::webhook_verify_tests::runner() {
            crate::bootstrap::bootstrap_js_runner(&st, &js);
        }
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = inherit;
        st.mcp_enabled = true;
        st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&["x-a"], &[], false));
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        Fx { st, fault, dir, composer: tokio::sync::OnceCell::new() }
    }

    async fn send(
        &self,
        who: Option<&str>,
        method: &str,
        uri: &str,
        ct: &str,
        body: Vec<u8>,
        extra: &[(&str, &str)],
    ) -> R {
        let tok = who.map(token);
        self.send_tok(tok.as_deref(), method, uri, ct, body, extra).await
    }

    async fn send_tok(
        &self,
        tok: Option<&str>,
        method: &str,
        uri: &str,
        ct: &str,
        body: Vec<u8>,
        extra: &[(&str, &str)],
    ) -> R {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, ct);
        if let Some(t) = tok {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let resp = crate::build_router(self.st.clone(), Vec::new())
            .oneshot(b.body(Body::from(body)).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let head = |n: &str| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(String::from);
        let retry_after = head("retry-after");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        R { status, retry_after, text, json }
    }

    async fn get(&self, who: Option<&str>, uri: &str) -> R {
        self.send(who, "GET", uri, "application/json", Vec::new(), &[]).await
    }

    /// Store an object with `policy` as its `$policy`, or none.
    async fn object(&self, path: &str, policy: Option<Value>) {
        let mut body = json!({"k": "v"});
        if let Some(p) = policy {
            body["$policy"] = p;
        }
        let r = self
            .send(Some("alice"), "PUT", &format!("/act/{path}"), "application/json", body.to_string().into_bytes(), &[])
            .await;
        assert!(r.status.is_success(), "setup: object: {} {}", r.status, r.text);
    }

    /// An object readable by `read`.
    async fn acl(&self, path: &str, read: &[&str]) {
        self.object(path, Some(json!({"read": read, "write": ["owner"], "delete": ["owner"]}))).await;
    }

    async fn deploy(&self, route: &str, kind: &str, policy: Value) {
        let uri = format!("/act/modules?verb={route}&kind={kind}");
        let code = crate::tests::link_at_deploy_tests::verb_component("");
        let r = self.send(Some("alice"), "POST", &uri, "application/wasm", code, &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup: deploy: {}", r.text);
        self.set_policy(route, policy).await;
    }

    async fn set_policy(&self, route: &str, policy: Value) {
        let uri = format!("/act/{route}/policy");
        let r = self.send(Some("alice"), "PUT", &uri, "application/json", policy.to_string().into_bytes(), &[]).await;
        assert!(r.status.is_success(), "setup: policy: {} {}", r.status, r.text);
    }

    /// Deploy a JavaScript action, open to everyone until a test sets its policy.
    async fn deploy_js(&self, route: &str, extra: &str, src: &str) {
        let uri = format!("/act/modules?verb={route}&kind=action&exec=public&lang=text/javascript{extra}");
        let r = self.send(Some("alice"), "POST", &uri, "text/javascript", src.as_bytes().to_vec(), &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup: deploy: {}", r.text);
    }

    /// Store `path` afresh, writable by everyone, so a run's mark on it can be told from the last one's.
    async fn run_log(&self, path: &str) {
        let policy = json!({"read": ["public"], "write": ["public"], "delete": ["owner"]});
        let body = json!({"ran": "no", "$policy": policy}).to_string().into_bytes();
        let r = self.send(Some("alice"), "PUT", &format!("/act/{path}"), "application/json", body, &[]).await;
        assert!(r.status.is_success(), "setup: run log: {} {}", r.status, r.text);
    }

    async fn ran(&self, log: &str) -> bool {
        let r = self.get(Some("alice"), &format!("/act/{log}")).await;
        assert_eq!(r.status, StatusCode::OK, "setup: the run log: {}", r.text);
        r.json["ran"] == "yes"
    }

    /// Call `route` with the method its `kind` takes.
    async fn call(&self, who: Option<&str>, route: &str, kind: &str) -> R {
        let method = if kind == "function" { "GET" } else { "POST" };
        self.send(who, method, &format!("/act/{route}"), "application/json", Vec::new(), &[]).await
    }

    /// Call each comma-separated route from a verb and report each outcome. A JavaScript verb, since a worker
    /// has no native verb a test registers.
    async fn compose(&self, who: Option<&str>, routes: &str) -> R {
        self.composer.get_or_init(|| self.deploy_js("t2352x:compose", "&calls=*:a", COMPOSER)).await;
        let body = routes.as_bytes().to_vec();
        self.send(who, "POST", "/act/t2352x:compose", "application/octet-stream", body, &[]).await
    }

    /// Inject the fault below the store: every read of `path`, stored or not, fails.
    fn break_record(&self, path: &str) -> Broken {
        let name = format!("{}.json", crate::store::sha256_hex(path.as_bytes()));
        let file = crate::store::fs_store_root(self.dir.path()).join("state").join(name);
        let saved = std::fs::read(&file).ok();
        std::fs::write(&file, b"{").expect("inject the fault");
        assert!(self.st.store.get_attrs(path).is_err(), "setup: the read must fail");
        Broken { file, saved }
    }

    fn heal(&self, b: Broken) {
        match b.saved {
            Some(bytes) => std::fs::write(b.file, bytes).expect("restore"),
            None => std::fs::remove_file(b.file).expect("remove"),
        }
    }

    /// How many `get_attrs(path)` reads the parent's store has made since recording began.
    fn reads_of(&self, path: &str) -> usize {
        self.fault.recorded_reads().iter().filter(|(op, p, _)| *op == "get_attrs" && p == path).count()
    }
}

#[track_caller]
fn assert_unavailable(r: &R, what: &str) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", r.text);
    assert_eq!(r.json["restact_code"], "unavailable", "{what}: {}", r.text);
    assert!(
        r.retry_after.as_deref().is_some_and(|v| v.parse::<u64>().is_ok()),
        "{what}: Retry-After: {:?}",
        r.retry_after
    );
    assert!(!r.text.contains("readers") && !r.text.contains("t2352acl"), "{what}: the body names the rule: {}", r.text);
}

/// The whole answer of a decision that could not be made, the same on both backends.
#[track_caller]
fn assert_undecided(r: &R, what: &str) {
    assert_unavailable(r, what);
    assert_eq!(r.retry_after.as_deref(), Some("1"), "{what}: Retry-After");
    assert_eq!(r.json["detail"], crate::wasm_exec::UNDECIDED_DETAIL, "{what}: {}", r.text);
}

/// What a caller who may not run a verb gets.
#[track_caller]
fn assert_refused(r: &R, who: Option<&str>, what: &str) {
    let want = if who.is_none() { StatusCode::UNAUTHORIZED } else { StatusCode::FORBIDDEN };
    assert_eq!(r.status, want, "{what}: {}", r.text);
}

const CALLERS: [Option<&str>; 2] = [None, Some("bob")];

/// A fresh name; `t2352acl` marks the objects a refusal body must not name.
fn acl_name() -> String {
    uniq("t2352acl")
}

fn only(matchers: &[String]) -> Value {
    json!({"execute": matchers})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_root_call_whose_readers_read_failed_is_503() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        for (name, kind) in [("f", "function"), ("a", "action")] {
            fx.deploy(&format!("{v}:{name}"), kind, only(&[format!("readers:{acl}"), "sub:carol".into()])).await;
        }
        for who in CALLERS {
            for (name, kind) in [("f", "function"), ("a", "action")] {
                let route = format!("{v}:{name}");
                let case = format!("[{be:?}] {kind} {}", who.unwrap_or("anonymous"));
                let healthy = fx.call(who, &route, kind).await;
                assert_eq!(healthy.status, StatusCode::OK, "{case}: control: {}", healthy.text);
                let broken = fx.break_record(&acl);
                let r = fx.call(who, &route, kind).await;
                fx.heal(broken);
                assert_unavailable(&r, &case);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_composed_call_whose_readers_read_failed_is_unavailable() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        let child = format!("{v}:a");
        fx.deploy(&child, "action", only(&[format!("readers:{acl}")])).await;
        for who in CALLERS {
            let case = format!("[{be:?}] {}", who.unwrap_or("anonymous"));
            let healthy = fx.compose(who, &child).await;
            assert_eq!(healthy.text, "ran", "{case}: control: {}", healthy.status);
            let broken = fx.break_record(&acl);
            let r = fx.compose(who, &child).await;
            fx.heal(broken);
            assert_eq!(r.text, "refused:unavailable", "{case}: {}", r.status);
        }
    }
}

/// A matcher that admits wins wherever it stands.
#[tokio::test(flavor = "multi_thread")]
async fn another_matcher_that_admits_still_admits_in_either_order() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (bad, good, v) = (acl_name(), acl_name(), uniq("t2352v"));
        fx.acl(&bad, &["public"]).await;
        fx.acl(&good, &["public"]).await;
        let (b, g) = (format!("readers:{bad}"), format!("readers:{good}"));
        for (order, list) in [("failing first", [b.clone(), g.clone()]), ("failing last", [g, b])] {
            let route = format!("{}:a", uniq(&v));
            fx.deploy(&route, "action", only(&list)).await;
            let broken = fx.break_record(&bad);
            for who in CALLERS {
                let r = fx.call(who, &route, "action").await;
                assert_eq!(r.status, StatusCode::OK, "[{be:?}] {order}: {}", r.text);
                let r = fx.compose(who, &route).await;
                assert_eq!(r.text, "ran", "[{be:?}] {order}, composed: {}", r.status);
            }
            fx.heal(broken);
        }
    }
}

/// The three objects a rule can name under `anchor`, none of which admits the caller.
const NAMED: [&str; 3] = ["absent", "inheriting", "own"];

impl Fx {
    /// An anchor that refuses everyone but its owner, an object inheriting it, one with its own refusing policy,
    /// and nothing at `absent`.
    async fn refusing_tree(&self) -> String {
        let anchor = acl_name();
        let mut policy = json!({"read": ["owner"], "write": ["owner"], "delete": ["owner"]});
        // A host without folder rules refuses the marker.
        if self.st.policy_inheritance {
            policy["inherit"] = json!(true);
        }
        self.object(&anchor, Some(policy)).await;
        self.object(&format!("{anchor}/inheriting"), None).await;
        self.acl(&format!("{anchor}/own"), &["owner"]).await;
        anchor
    }

    /// Point `route`'s execute rule at `object` and call it.
    async fn call_naming(&self, who: Option<&str>, route: &str, object: &str) -> R {
        self.set_policy(route, only(&[format!("readers:{object}")])).await;
        self.call(who, route, "action").await
    }
}

/// With the anchor unreadable, only the object that takes its policy from it is undecided; an absent object and
/// one with its own refusing policy stay a plain no.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_ancestor_is_503_only_for_an_object_that_takes_its_policy_from_above() {
    for be in BOTH {
        let fx = Fx::new(be);
        let anchor = fx.refusing_tree().await;
        let route = format!("{}:a", uniq("t2352v"));
        fx.deploy(&route, "action", only(&["sub:carol".into()])).await;
        for who in CALLERS {
            for named in NAMED {
                let case = format!("[{be:?}] {} {named}", who.unwrap_or("anonymous"));
                let healthy = fx.call_naming(who, &route, &format!("{anchor}/{named}")).await;
                assert_refused(&healthy, who, &format!("{case}, no fault"));
                let broken = fx.break_record(&anchor);
                let r = fx.call(who, &route, "action").await;
                fx.heal(broken);
                if named == "inheriting" {
                    assert_unavailable(&r, &case);
                } else {
                    assert_refused(&r, who, &case);
                }
            }
        }
    }
}

/// A malformed ancestor policy is lasting damage, so it stays a refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_ancestor_policy_stays_a_refusal() {
    for be in BOTH {
        let fx = Fx::new(be);
        let anchor = fx.refusing_tree().await;
        let mut attrs = fx.st.store.get_attrs(&anchor).expect("attrs");
        attrs.insert("$policy".to_string(), Value::from("{not a policy"));
        fx.st.store.put_attrs(&anchor, &attrs).expect("setup: a malformed stored policy");
        let route = format!("{}:a", uniq("t2352v"));
        fx.deploy(&route, "action", only(&["sub:carol".into()])).await;
        for who in CALLERS {
            for named in NAMED {
                let r = fx.call_naming(who, &route, &format!("{anchor}/{named}")).await;
                assert_refused(&r, who, &format!("[{be:?}] {named} under a malformed ancestor"));
            }
        }
    }
}

/// A `readers:` rule costs one read of the object it names, and one of the folder only when the object stores no
/// `$policy`, so the folder may decide for it. In process only: a worker's reads are not visible to the recording
/// store.
#[tokio::test(flavor = "multi_thread")]
async fn a_readers_rule_adds_no_store_read() {
    // Inheritance, the object named, whether it admits bob, reads of the anchor.
    for (inherit, named, admitted, anchor_reads) in [
        (false, "absent", false, 0),
        (false, "inheriting", false, 1),
        (false, "own", false, 0),
        (true, "open", true, 0),
        (true, "absent", false, 0),
        (true, "own", false, 0),
        (true, "inheriting", false, 1),
    ] {
        let fx = Fx::with(Be::InProc, inherit);
        let anchor = fx.refusing_tree().await;
        fx.acl(&format!("{anchor}/open"), &["public"]).await;
        let route = format!("{}:a", uniq("t2352v"));
        let object = format!("{anchor}/{named}");
        fx.deploy(&route, "action", only(&[format!("readers:{object}")])).await;
        fx.fault.record_reads();
        let before = (fx.reads_of(&anchor), fx.reads_of(&object));
        let r = fx.call(Some("bob"), &route, "action").await;
        let want = if admitted { StatusCode::OK } else { StatusCode::FORBIDDEN };
        assert_eq!(r.status, want, "inherit {inherit}, {named}: {}", r.text);
        assert_eq!(fx.reads_of(&object) - before.1, 1, "inherit {inherit}, {named}: reads of the named object");
        assert_eq!(fx.reads_of(&anchor) - before.0, anchor_reads, "inherit {inherit}, {named}: reads of the anchor");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_read_of_the_objects_own_record_is_503() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        let route = format!("{v}:a");
        fx.deploy(&route, "action", only(&[format!("readers:{acl}")])).await;
        for who in CALLERS {
            let broken = fx.break_record(&acl);
            let r = fx.call(who, &route, "action").await;
            fx.heal(broken);
            assert_unavailable(&r, &format!("[{be:?}] own record"));
        }
    }
}

/// A matcher that answered "no" stays a `401`/`403`.
#[tokio::test(flavor = "multi_thread")]
async fn a_readers_matcher_that_answered_no_stays_a_refusal() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (absent, private, malformed) = (acl_name(), acl_name(), acl_name());
        fx.acl(&private, &["owner"]).await;
        fx.acl(&malformed, &["public"]).await;
        let mut attrs = fx.st.store.get_attrs(&malformed).expect("attrs");
        attrs.insert("$policy".to_string(), Value::from("{not a policy"));
        fx.st.store.put_attrs(&malformed, &attrs).expect("setup: a malformed stored policy");
        for (what, object) in [("absent", &absent), ("not readable", &private), ("malformed policy", &malformed)] {
            let route = format!("{}:a", uniq("t2352v"));
            fx.deploy(&route, "action", only(&[format!("readers:{object}")])).await;
            for who in CALLERS {
                assert_refused(&fx.call(who, &route, "action").await, who, &format!("[{be:?}] {what}"));
            }
        }
    }
}

/// A sub-token whose scope excludes the object never reads it, failing or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_readers_object_outside_a_sub_tokens_scope_stays_forbidden() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (anchor, v) = (acl_name(), uniq("t2352v"));
        fx.object(&anchor, Some(json!({"inherit": true, "read": ["public"], "write": ["owner"], "delete": ["owner"]})))
            .await;
        let acl = format!("{anchor}/acl");
        fx.object(&acl, None).await;
        fx.object(&v, Some(json!({"read": ["public"]}))).await;
        let route = format!("{v}:f");
        fx.fault.record_reads();
        fx.deploy(&route, "function", only(&[format!("readers:{acl}")])).await;
        let body = json!({"prefix": v}).to_string().into_bytes();
        let mint = fx.send(Some("bob"), "POST", "/act/tokens/sub", "application/json", body, &[]).await;
        assert_eq!(mint.status, StatusCode::OK, "[{be:?}] setup: mint a sub-token");
        let sub = mint.json["token"].as_str().expect("a token").to_string();
        let full = fx.call(Some("bob"), &route, "function").await;
        assert_eq!(full.status, StatusCode::OK, "[{be:?}] control: the full credential: {}", full.text);
        if be == Be::InProc {
            assert!(fx.reads_of(&acl) >= 1, "the recording store saw the full credential's read");
        }
        let uri = format!("/act/{route}");
        let before = (fx.reads_of(&acl), fx.reads_of(&anchor));
        let r = fx.send_tok(Some(&sub), "GET", &uri, "application/json", Vec::new(), &[]).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{be:?}] out of scope: {}", r.text);
        assert_eq!((fx.reads_of(&acl), fx.reads_of(&anchor)), before, "[{be:?}] out of scope reads nothing");
        let broken = fx.break_record(&acl);
        let r = fx.send_tok(Some(&sub), "GET", &uri, "application/json", Vec::new(), &[]).await;
        fx.heal(broken);
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{be:?}] out of scope: {}", r.text);
    }
}

/// Every management action names one `readers:` object; execute stays with the owner.
fn managed_by(acl: &str) -> Value {
    let m = format!("readers:{acl}");
    json!({"read": [&m], "write": [&m], "execute": ["owner"]})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_management_read_whose_readers_read_failed_is_503() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        let route = format!("{v}:a");
        fx.deploy(&route, "action", managed_by(&acl)).await;
        for prop in ["code", "policy", "meta", "props", "history"] {
            let uri = format!("/act/{route}/{prop}");
            let healthy = fx.get(Some("bob"), &uri).await;
            assert_eq!(healthy.status, StatusCode::OK, "[{be:?}] control: GET {prop}: {}", healthy.text);
            for who in CALLERS {
                let broken = fx.break_record(&acl);
                let r = fx.get(who, &uri).await;
                fx.heal(broken);
                assert_unavailable(&r, &format!("[{be:?}] GET {prop} {}", who.unwrap_or("anonymous")));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_management_write_whose_readers_read_failed_is_503() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        let route = format!("{v}:a");
        fx.deploy(&route, "action", managed_by(&acl)).await;
        let code = crate::tests::link_at_deploy_tests::verb_component("");
        let code_uri = format!("/act/{route}/code");
        let healthy = fx.send(Some("bob"), "PUT", &code_uri, "application/wasm", code.clone(), &[]).await;
        assert!(healthy.status.is_success(), "[{be:?}] control: PUT code: {} {}", healthy.status, healthy.text);
        let deploy_uri = format!("/act/modules?verb={route}&kind=action");
        let healthy = fx.send(Some("bob"), "POST", &deploy_uri, "application/wasm", code.clone(), &[]).await;
        assert!(healthy.status.is_success(), "[{be:?}] control: replacing deploy: {} {}", healthy.status, healthy.text);

        let rollback = json!({"sha256": "0".repeat(64)}).to_string().into_bytes();
        let writes: [(&str, String, &str, Vec<u8>); 4] = [
            ("PUT", code_uri.clone(), "application/wasm", code.clone()),
            ("POST", deploy_uri, "application/wasm", code),
            ("PUT", format!("/act/{route}/props"), "application/json", b"[]".to_vec()),
            ("POST", format!("/act/{route}/rollback"), "application/json", rollback),
        ];
        for (method, uri, ct, body) in writes {
            let broken = fx.break_record(&acl);
            let r = fx.send(Some("bob"), method, &uri, ct, body, &[]).await;
            fx.heal(broken);
            let tail = uri.rsplit('/').next().unwrap_or("");
            assert_unavailable(&r, &format!("[{be:?}] {method} {tail}"));
        }
        // Replacing the policy and removing the verb are the owner's alone, which no `readers:` read decides.
        let broken = fx.break_record(&acl);
        let policy = managed_by(&acl).to_string().into_bytes();
        let owner_only: [(&str, String, Vec<u8>); 2] =
            [("PUT", format!("/act/{route}/policy"), policy), ("DELETE", code_uri, Vec::new())];
        for (method, uri, body) in owner_only {
            let r = fx.send(Some("bob"), method, &uri, "application/json", body, &[]).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{be:?}] {method} by a non-owner: {}", r.text);
        }
        fx.heal(broken);
    }
}

/// Under strict binding the absent-object answer takes the place of a refusal only, never of a `503`.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_under_strict_binding_is_not_answered_as_an_absent_object() {
    for be in BOTH {
        let mut fx = Fx::new(be);
        Arc::get_mut(&mut fx.st).expect("unshared state").object_binding = crate::policy::ObjectBinding::Strict;
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        fx.acl(&v, &["owner"]).await;
        let route = format!("{v}:a");
        fx.deploy(&route, "action", managed_by(&acl)).await;
        let target = json!({"sha256": "0".repeat(64)}).to_string().into_bytes();
        let rollback = format!("/act/{route}/rollback");

        let broken = fx.break_record(&acl);
        let r = fx.send(Some("bob"), "POST", &rollback, "application/json", target.clone(), &[]).await;
        fx.heal(broken);
        assert_undecided(&r, &format!("[{be:?}] rollback, the verb's rule unread"));

        fx.acl(&acl, &["owner"]).await;
        let deploy = format!("/act/modules?verb={route}&kind=action");
        let code = crate::tests::link_at_deploy_tests::verb_component("");
        let writes = [(rollback, "application/json", target), (deploy, "application/wasm", code)];
        for (uri, ct, body) in &writes {
            let r = fx.send(Some("bob"), "POST", uri, ct, body.clone(), &[]).await;
            assert_eq!(r.status, StatusCode::CONFLICT, "[{be:?}] control: {uri}: {}", r.text);
            let broken = fx.break_record(&v);
            let r = fx.send(Some("bob"), "POST", uri, ct, body.clone(), &[]).await;
            fx.heal(broken);
            assert_unavailable(&r, &format!("[{be:?}] {uri}, the object unread"));
        }

        // The verb refuses bob, and whether bob may read the object cannot be decided.
        let child = format!("{v}/c");
        fx.object(&child, None).await;
        fx.deploy(&format!("{child}:a"), "action", managed_by(&acl)).await;
        for (uri, ct, body) in writes {
            let uri = uri.replace(&v, &child);
            let r = fx.send(Some("bob"), "POST", &uri, ct, body.clone(), &[]).await;
            assert_eq!(r.status, StatusCode::CONFLICT, "[{be:?}] control: {uri}: {}", r.text);
            let broken = fx.break_record(&v);
            let r = fx.send(Some("bob"), "POST", &uri, ct, body, &[]).await;
            fx.heal(broken);
            assert_unavailable(&r, &format!("[{be:?}] {uri}, the policy above the object unread"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registration_create_whose_readers_read_failed_is_503() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        let topic = format!("{v}/topic");
        fx.acl(&topic, &["public"]).await;
        let route = format!("{v}:a");
        fx.deploy(&route, "action", only(&[format!("readers:{acl}")])).await;
        for (uri, body) in [
            ("/act/schedules", json!({"target": route, "intervalSeconds": 3600})),
            ("/act/subscriptions", json!({"target": route, "topic": topic})),
        ] {
            let body = body.to_string().into_bytes();
            let healthy = fx.send(Some("bob"), "POST", uri, "application/json", body.clone(), &[]).await;
            assert_eq!(healthy.status, StatusCode::CREATED, "[{be:?}] control: {uri}: {}", healthy.text);
            let broken = fx.break_record(&acl);
            let r = fx.send(Some("bob"), "POST", uri, "application/json", body, &[]).await;
            fx.heal(broken);
            assert_unavailable(&r, &format!("[{be:?}] {uri}"));
        }
    }
}

/// A listing hides a verb whose matcher could not be read.
#[tokio::test(flavor = "multi_thread")]
async fn listings_keep_hiding_the_verb() {
    for be in BOTH {
        if crate::tests::webhook_verify_tests::runner().is_none() {
            return;
        }
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        fx.object(&v, None).await;
        let m = format!("readers:{acl}");
        fx.deploy(&format!("{v}:hidden"), "action", json!({"read": [&m], "execute": [&m]})).await;
        let lister = format!("/act/modules?verb={v}:lister&kind=action&exec=public&lang=text/javascript");
        let src = br#"function invoke(i){ return JSON.stringify(obj.shape().verbs); }"#.to_vec();
        let r = fx.send(Some("alice"), "POST", &lister, "text/javascript", src, &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup: the lister: {}", r.text);

        let listed = |fx: &Fx| {
            let (st, v) = (fx.st.clone(), v.clone());
            async move {
                let mcp = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "list_verbs", "arguments": {}}});
                let fx_send = |method: &'static str, uri: String, body: Vec<u8>| {
                    let st = st.clone();
                    async move {
                        let req = Request::builder()
                            .method(method)
                            .uri(uri)
                            .header(header::HOST, "localhost")
                            .header(header::AUTHORIZATION, format!("Bearer {}", token("bob")))
                            .header(header::CONTENT_TYPE, "application/json")
                            .header(header::ACCEPT, "application/json, text/event-stream")
                            .header("mcp-protocol-version", "2025-06-18")
                            .body(Body::from(body))
                            .unwrap();
                        let resp = crate::build_router(st, Vec::new()).oneshot(req).await.unwrap();
                        assert!(resp.status().is_success(), "a listing answers: {}", resp.status());
                        let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                        String::from_utf8_lossy(&b).to_string()
                    }
                };
                let route = format!("{v}:hidden");
                [
                    ("discovery", fx_send("GET", "/.well-known/restact".into(), Vec::new()).await.contains(&route)),
                    ("openapi", fx_send("GET", "/openapi.json".into(), Vec::new()).await.contains(&route)),
                    ("MCP list", fx_send("POST", "/mcp".into(), mcp.to_string().into_bytes()).await.contains(&route)),
                    ("shape", fx_send("POST", format!("/act/{v}:lister"), Vec::new()).await.contains("hidden")),
                ]
            }
        };
        for (what, seen) in listed(&fx).await {
            assert!(seen, "[{be:?}] control: {what} lists the verb while the store answers");
        }
        let broken = fx.break_record(&acl);
        let after = listed(&fx).await;
        fx.heal(broken);
        for (what, seen) in after {
            assert!(!seen, "[{be:?}] {what} listed a verb whose matcher could not be read");
        }
    }
}

/// One failing read is remembered for the request: every later entry gets "could not tell", not a second read.
/// In process only: a worker's reads are not visible to the recording store.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_reads_a_failing_matcher_once_and_keeps_that_answer() {
    let fx = Fx::new(Be::InProc);
    let (acl, v) = (acl_name(), uniq("t2352v"));
    fx.acl(&acl, &["public"]).await;
    let route = format!("{v}:a");
    let m = format!("readers:{acl}");
    fx.deploy(&route, "action", only(&[m.clone(), m.clone(), m.clone(), m])).await;
    fx.fault.record_reads();

    // Only the first read fails, so a second read would admit.
    fx.fault.fail_get_attrs_nth(&acl, 1);
    let before = (fx.fault.injected(), fx.reads_of(&acl));
    let r = fx.call(Some("bob"), &route, "action").await;
    assert_eq!(fx.fault.injected(), before.0 + 1, "the fault fired");
    assert_eq!(fx.reads_of(&acl) - before.1, 1, "one read for four entries");
    assert_unavailable(&r, "four entries, one failed read");

    fx.fault.fail_get_attrs_nth(&acl, 1);
    let before = (fx.fault.injected(), fx.reads_of(&acl));
    let r = fx.compose(Some("bob"), &format!("{route},{route}")).await;
    assert_eq!(fx.fault.injected(), before.0 + 1, "the fault fired");
    assert_eq!(fx.reads_of(&acl) - before.1, 1, "one read for two composed calls");
    assert_eq!(r.text, "refused:unavailable,refused:unavailable", "{}", r.status);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_keyed_action_refused_for_a_failed_read_runs_on_retry_with_the_same_key() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, log, route) = guarded_marker(&fx).await;
        let uri = format!("/act/{route}");
        let key = uniq("key");
        let keyed = [("idempotency-key", key.as_str())];
        let broken = fx.break_record(&acl);
        let r = fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), &keyed).await;
        fx.heal(broken);
        assert_unavailable(&r, &format!("[{be:?}] keyed action"));
        assert!(!fx.ran(&log).await, "[{be:?}] the refused call ran");
        let again = fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), &keyed).await;
        assert_eq!(again.status, StatusCode::OK, "[{be:?}] the retry: {}", again.text);
        assert!(fx.ran(&log).await, "[{be:?}] the retry did not run");
    }
}

/// The fault is injected in the parent alone. Under process isolation the call gets the in-process answer and nothing
/// runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_parent_read_alone_failed_is_503_and_runs_nothing() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        let (log, http, plain) = (format!("{v}/log"), format!("{v}:h"), format!("{v}:p"));
        fx.run_log(&log).await;
        let mark = format!(r#"obj.setAt("{log}", "ran", "yes");"#);
        let src = format!(
            r#"function handle(i){{ {mark} return {{body: "q=" + request.query("tag") + ";h=" + request.header("x-a")}}; }}"#
        );
        fx.deploy_js(&http, "&http=true&request_query=tag&request_headers=x-a", &src).await;
        fx.deploy_js(&plain, "", &format!(r#"function invoke(i){{ {mark} return "ran"; }}"#)).await;
        for route in [&http, &plain] {
            fx.set_policy(route, only(&[format!("readers:{acl}")])).await;
        }
        let header: &[(&str, &str)] = &[("x-a", "alpha")];
        // (case, uri, header fields, the healthy answer: its status and a part of its body)
        let cases = [
            ("a query and a header field", format!("/act/{http}?tag=blue"), header, StatusCode::OK, "q=blue;h=alpha"),
            ("a header field alone", format!("/act/{http}"), header, StatusCode::OK, ";h=alpha"),
            (
                "a query to a verb without http=true",
                format!("/act/{plain}?tag=blue"),
                &[],
                StatusCode::BAD_REQUEST,
                "tag",
            ),
        ];
        for (what, uri, fields, status, body) in cases {
            let case = format!("[{be:?}] {what}");
            fx.run_log(&log).await;
            let healthy = fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), fields).await;
            assert_eq!(healthy.status, status, "{case}: control: {}", healthy.text);
            assert!(healthy.text.contains(body), "{case}: control: {}", healthy.text);
            assert_eq!(fx.ran(&log).await, status == StatusCode::OK, "{case}: control: the run");

            fx.run_log(&log).await;
            let before = fx.fault.injected();
            fx.fault.fail_get_attrs(&acl);
            let r = fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), fields).await;
            fx.fault.heal();
            assert!(fx.fault.injected() > before, "{case}: the fault fired");
            assert_undecided(&r, &case);
            assert!(!fx.ran(&log).await, "{case}: the verb ran");
        }
    }
}

/// The query is admitted before the key is looked up, so a re-send with a query waits for the store. The key stays
/// claimed and replays once the store answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_keyed_resend_with_a_query_is_503_while_the_read_fails_and_replays_after() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["public"]).await;
        let (log, route) = (format!("{v}/log"), format!("{v}:h"));
        fx.run_log(&log).await;
        let src = format!(
            r#"function handle(i){{ obj.setAt("{log}", "ran", "yes"); return {{body: "q=" + request.query("tag")}}; }}"#
        );
        fx.deploy_js(&route, "&http=true&request_query=tag", &src).await;
        fx.set_policy(&route, only(&[format!("readers:{acl}")])).await;
        let (uri, key) = (format!("/act/{route}?tag=blue"), uniq("key"));
        let keyed = [("idempotency-key", key.as_str())];
        let first = fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), &keyed).await;
        assert_eq!(first.status, StatusCode::OK, "[{be:?}] {}", first.text);
        assert!(fx.ran(&log).await, "[{be:?}] control: the first call runs");

        fx.run_log(&log).await;
        let broken = fx.break_record(&acl);
        let r = fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), &keyed).await;
        fx.heal(broken);
        assert_undecided(&r, &format!("[{be:?}] a keyed re-send with a query"));
        let again = fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), &keyed).await;
        assert_eq!(again.status, StatusCode::OK, "[{be:?}] {}", again.text);
        assert_eq!(again.text, first.text, "[{be:?}] the stored answer");
        assert!(!fx.ran(&log).await, "[{be:?}] the verb ran again");
    }
}

/// A JavaScript action that marks `{v}/log`, runnable by whoever may read a fresh public object.
async fn guarded_marker(fx: &Fx) -> (String, String, String) {
    let (acl, v) = (acl_name(), uniq("t2352v"));
    fx.acl(&acl, &["public"]).await;
    let (log, route) = (format!("{v}/log"), format!("{v}:a"));
    fx.run_log(&log).await;
    let src = format!(r#"function invoke(i){{ obj.setAt("{log}", "ran", "yes"); return "ran"; }}"#);
    fx.deploy_js(&route, "", &src).await;
    fx.set_policy(&route, only(&[format!("readers:{acl}")])).await;
    (acl, log, route)
}

/// A start with a query is refused before anything is claimed or created; one without is accepted, and its operation
/// records the refusal of the run.
#[tokio::test(flavor = "multi_thread")]
async fn an_async_start_whose_readers_read_failed() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, log, route) = guarded_marker(&fx).await;
        let (uri, key) = (format!("/act/{route}"), uniq("key"));
        let keyed = [("prefer", "respond-async"), ("idempotency-key", key.as_str())];

        let broken = fx.break_record(&acl);
        let r = fx.send(Some("bob"), "POST", &format!("{uri}?tag=1"), "application/json", Vec::new(), &keyed).await;
        fx.heal(broken);
        assert_undecided(&r, &format!("[{be:?}] a start with a query"));
        let ops = fx.get(Some("bob"), "/operations").await;
        assert_eq!(ops.status, StatusCode::OK, "[{be:?}] {}", ops.text);
        assert!(!ops.text.contains("operations/"), "[{be:?}] an operation exists: {}", ops.text);
        let again = fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), &keyed).await;
        assert_eq!(again.status, StatusCode::ACCEPTED, "[{be:?}] the key was left claimed: {}", again.text);
        let op = settled(&fx, &again).await;
        assert!(op.get("error").is_none() && fx.ran(&log).await, "[{be:?}] control: {op}");

        fx.run_log(&log).await;
        let broken = fx.break_record(&acl);
        let r =
            fx.send(Some("bob"), "POST", &uri, "application/json", Vec::new(), &[("prefer", "respond-async")]).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "[{be:?}] a start with no query: {}", r.text);
        let op = settled(&fx, &r).await;
        fx.heal(broken);
        assert_eq!(op["error"]["status"], 503, "[{be:?}] {op}");
        assert_eq!(op["error"]["restact_code"], "unavailable", "[{be:?}] {op}");
        assert_eq!(op["error"]["detail"], crate::wasm_exec::UNDECIDED_DETAIL, "[{be:?}] {op}");
        assert!(!fx.ran(&log).await, "[{be:?}] the verb ran");
    }
}

/// The operation a `202` named, once it is done.
async fn settled(fx: &Fx, accepted: &R) -> Value {
    let uri = format!("/{}", accepted.json["name"].as_str().expect("an operation name"));
    for _ in 0..1000 {
        let op = fx.get(Some("bob"), &uri).await;
        assert_eq!(op.status, StatusCode::OK, "{}", op.text);
        if op.json["done"] == true {
            return op.json;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the operation never settled");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_firing_whose_readers_read_failed_records_unavailable() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, log, route) = guarded_marker(&fx).await;
        let body = json!({"target": route, "intervalSeconds": 3600}).to_string().into_bytes();
        let made = fx.send(Some("bob"), "POST", "/act/schedules", "application/json", body, &[]).await;
        assert_eq!(made.status, StatusCode::CREATED, "[{be:?}] setup: {}", made.text);
        let item = format!("/act/schedules/{}", made.json["id"].as_str().expect("an id"));
        let now = std::time::UNIX_EPOCH.elapsed().expect("clock").as_secs();

        let broken = fx.break_record(&acl);
        crate::registrations::fire_due_schedules(&fx.st, now + 3601).await;
        fx.st.regs.firings_idle().await;
        fx.heal(broken);
        let rec = fx.get(Some("bob"), &item).await.json;
        assert_eq!(rec["lastOutcome"], "error", "[{be:?}] {rec}");
        assert_eq!(rec["lastError"]["code"], "unavailable", "[{be:?}] {rec}");
        assert!(!fx.ran(&log).await, "[{be:?}] the target ran");

        crate::registrations::fire_due_schedules(&fx.st, now + 7300).await;
        fx.st.regs.firings_idle().await;
        let rec = fx.get(Some("bob"), &item).await.json;
        assert_eq!(rec["lastOutcome"], "ok", "[{be:?}] control: {rec}");
        assert!(fx.ran(&log).await, "[{be:?}] control: the target ran");
    }
}

/// Under `runs_as=owner` the hop is decided for the owner, and a decision that could not be made is `unavailable` there
/// too.
#[tokio::test(flavor = "multi_thread")]
async fn a_hop_under_runs_as_owner_whose_readers_read_failed_is_unavailable() {
    for be in BOTH {
        let fx = Fx::new(be);
        let (acl, v) = (acl_name(), uniq("t2352v"));
        fx.acl(&acl, &["owner"]).await;
        let (child, root) = (format!("{v}:a"), format!("{v}:root"));
        fx.deploy(&child, "action", only(&[format!("readers:{acl}")])).await;
        fx.deploy_js(&root, &format!("&runs_as=owner&calls={child}"), COMPOSER).await;
        let call = |route: String| {
            let body = child.clone().into_bytes();
            let fx = &fx;
            async move {
                fx.send(Some("bob"), "POST", &format!("/act/{route}"), "application/octet-stream", body, &[]).await
            }
        };
        let direct = fx.call(Some("bob"), &child, "action").await;
        assert_eq!(direct.status, StatusCode::FORBIDDEN, "[{be:?}] control: bob alone: {}", direct.text);
        let healthy = call(root.clone()).await;
        assert_eq!(healthy.text, "ran", "[{be:?}] control: {}", healthy.status);
        let broken = fx.break_record(&acl);
        let r = call(root.clone()).await;
        fx.heal(broken);
        assert_eq!(r.text, "refused:unavailable", "[{be:?}] {}", r.status);
    }
}
