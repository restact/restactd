//! What a verb route resolves to and what the caller may do with it: `GET /act/<obj>:<verb>/access` (feature
//! `verb-access-read`).
//!
//! The body is `{"route","kind","runsAs","invoker","read","execute"}`. The central test is agreement with trying:
//! `execute` equals whether the real call is admitted and `read` equals whether `GET …/meta` is `200`. A caller
//! neither `meta` nor discovery knows gets `meta`'s own refusal. Everything is observed over HTTP. Each behaviour
//! test loops `grants_tests::backends()`; process isolation is exercised by `scripts/verb-contract-test.sh`.
//!
//! One filter selects the file: `cargo test -p restactd --lib verb_access_read`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, call, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const FEATURE: &str = "verb-access-read";
const SCOPE_FIELD: &str = "Restact-Write-Scope";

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
    /// The response headers except `date`.
    fn stable_headers(&self) -> BTreeMap<String, Vec<String>> {
        let mut m: BTreeMap<String, Vec<String>> = Default::default();
        for (k, v) in &self.headers {
            if k != header::DATE {
                m.entry(k.as_str().to_string()).or_default().push(v.to_str().unwrap_or("?").to_string());
            }
        }
        m
    }
    /// The problem body without its instance path.
    fn problem(&self) -> Value {
        let mut v = self.json();
        if let Some(o) = v.as_object_mut() {
            o.remove("instance");
        }
        v
    }
}

/// Status, every header but `date`, and the problem body apart from the instance path. `content-length` follows the
/// instance path, so it is left out.
fn same_answer(a: &Resp, b: &Resp) -> bool {
    let trim = |r: &Resp| {
        let mut h = r.stable_headers();
        h.remove("content-length");
        h
    };
    a.status == b.status && trim(a) == trim(b) && a.problem() == b.problem()
}

struct Fx {
    st: Arc<AppState>,
    /// The subject that owns every verb the fixture deploys.
    owner: String,
    owner_tok: String,
    /// With authentication off, requests carry no credential.
    auth: bool,
}

#[derive(Default)]
struct Opts {
    open: bool,
    trusted: Option<String>,
    /// A node limit of the blocking-read limiter.
    reads: Option<usize>,
}

impl Fx {
    fn new(store: Arc<dyn Store>) -> Fx {
        Fx::with(store, uniq("vaowner"), Opts::default())
    }

    /// A host over `store`. A second one over the same store serves the verbs already deployed.
    fn with(store: Arc<dyn Store>, owner: String, o: Opts) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_trusted_authors(
            o.trusted.and_then(|v| {
                crate::policy::parse_author_list(Some(v.as_ref()), true).expect("a list a server accepts")
            }),
        );
        let jwt = (!o.open).then(|| SECRET.to_vec());
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), jwt, Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.delegation_enabled = !o.open;
        if let Some(n) = o.reads {
            st.read_limiter = Arc::new(crate::read_limiter::ReadLimiter::new(Some(n), None, Duration::from_millis(50)));
        }
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        let owner_tok = token(&owner);
        Fx { st, owner, owner_tok, auth: !o.open }
    }

    /// The bearer token of `who`: `owner`, `anonymous` or a subject name.
    fn tok(&self, who: &str) -> Option<String> {
        match who {
            "anonymous" => None,
            "owner" if !self.auth => None,
            "owner" => Some(self.owner_tok.clone()),
            other => Some(token(other)),
        }
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        tok: Option<&str>,
        ctype: Option<&str>,
        body: Vec<u8>,
        hdrs: &[(&str, &str)],
    ) -> Resp {
        let uri = uri.replace('{', "%7B").replace('}', "%7D");
        let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "localhost");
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
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
    }

    async fn get_tok(&self, tok: Option<&str>, uri: &str, hdrs: &[(&str, &str)]) -> Resp {
        self.send("GET", uri, tok, None, Vec::new(), hdrs).await
    }
    async fn access(&self, who: &str, path: &str) -> Resp {
        self.get_tok(self.tok(who).as_deref(), &format!("/act/{path}/access"), &[]).await
    }
    async fn meta(&self, who: &str, path: &str) -> Resp {
        self.get_tok(self.tok(who).as_deref(), &format!("/act/{path}/meta"), &[]).await
    }
    /// The real call: `GET` for a function, `POST` for an action.
    async fn run(&self, tok: Option<&str>, path: &str, kind: &str) -> Resp {
        let method = if kind == "function" { "GET" } else { "POST" };
        self.send(method, &format!("/act/{path}"), tok, None, Vec::new(), &[]).await
    }
    /// Does discovery list `route` to this credential?
    async fn listed(&self, tok: Option<&str>, route: &str) -> bool {
        let r = self.get_tok(tok, "/.well-known/restact", &[]).await;
        assert_eq!(r.status, StatusCode::OK, "setup: discovery: {}", r.body);
        r.json()["verbs"].as_array().expect("verbs").iter().any(|v| v["route"] == route)
    }

    /// The owner deploys a verb at `route`. It holds the `object` grant, so the operator's trusted authors apply to it.
    async fn deploy(&self, route: &str, kind: &str, extra: &str) {
        let uri = format!("/act/modules?verb={route}&kind={kind}{extra}");
        let code =
            crate::tests::link_at_deploy_tests::verb_component(r#"(import "rest-act:plugin/object@0.1.0" (instance))"#);
        let r = self.send("POST", &uri, self.tok("owner").as_deref(), Some("application/wasm"), code, &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup: deploy {route}: {}", r.body);
    }

    async fn set_policy(&self, route: &str, read: &[&str], execute: &[&str]) {
        let body = json!({"read": read, "execute": execute}).to_string().into_bytes();
        let tok = self.tok("owner");
        let r = self
            .send("PUT", &format!("/act/{route}/policy"), tok.as_deref(), Some("application/json"), body, &[])
            .await;
        assert!(r.status.is_success(), "setup: policy of {route}: {} {}", r.status, r.body);
    }

    async fn verb(&self, route: &str, kind: &str, read: &[&str], execute: &[&str]) {
        self.deploy(route, kind, "").await;
        self.set_policy(route, read, execute).await;
    }
}

/// A path root no other test shares.
fn fresh() -> String {
    uniq("var").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase()
}

fn body(route: &str, kind: &str, runs_as: &str, invoker: bool, read: bool, execute: bool) -> Value {
    json!({"route": route, "kind": kind, "runsAs": runs_as, "invoker": invoker, "read": read, "execute": execute})
}

#[track_caller]
fn assert_answer(r: &Resp, want: &Value, what: &str) {
    assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
    assert_eq!(&r.json(), want, "{what}");
}

const READERS: [&str; 2] = ["owner", "sub:rita"];
const RUNNERS: [&str; 2] = ["owner", "sub:bob"];

// ---- who is answered ---------------------------------------------------------------------------------

/// The owner, a reader and an execute-only caller get the body; anyone else gets what `meta` gives.
async fn var_each_caller_gets_its_body_or_meta_s_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();
        for kind in ["action", "function"] {
            let (route, path) = (format!("{ns}/{{id}}:{kind}Closed"), format!("{ns}/42:{kind}Closed"));
            fx.verb(&route, kind, &READERS, &RUNNERS).await;
            for (who, read, execute) in [("owner", true, true), ("rita", true, false), ("bob", false, true)] {
                let want = body(&route, kind, "caller", false, read, execute);
                assert_answer(&fx.access(who, &path).await, &want, &format!("[{n}] {kind} as {who}"));
            }
            assert_eq!(fx.meta("bob", &path).await.status, StatusCode::FORBIDDEN, "[{n}] control: bob reads no meta");
            for (who, status) in [("sam", StatusCode::FORBIDDEN), ("anonymous", StatusCode::UNAUTHORIZED)] {
                let (m, a) = (fx.meta(who, &path).await, fx.access(who, &path).await);
                assert_eq!(m.status, status, "[{n}] {kind} {who}: control: {}", m.body);
                assert!(
                    same_answer(&a, &m),
                    "[{n}] {kind} {who}: want {} {}, got {} {}",
                    m.status,
                    m.body,
                    a.status,
                    a.body
                );
            }

            let (open, at) = (format!("{ns}/{{id}}:{kind}Open"), format!("{ns}/42:{kind}Open"));
            fx.verb(&open, kind, &["public"], &["public"]).await;
            assert_eq!(fx.run(None, &at, kind).await.status, StatusCode::OK, "[{n}] control: anonymous runs it");
            let want = body(&open, kind, "caller", false, true, true);
            assert_answer(&fx.access("anonymous", &at).await, &want, &format!("[{n}] {kind}: anonymous, public"));
        }
    }
}

/// With no authentication configured the deployment is open, and the answer says so.
async fn var_without_authentication_anonymous_is_answered() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::with(b.store.clone(), "anonymous".into(), Opts { open: true, ..Default::default() });
        let ns = fresh();
        let (route, path) = (format!("{ns}/{{id}}:tidy"), format!("{ns}/42:tidy"));
        fx.deploy(&route, "action", "&exec=public").await;
        assert_eq!(fx.meta("anonymous", &path).await.status, StatusCode::OK, "[{n}] control: meta is open");
        assert_eq!(fx.run(None, &path, "action").await.status, StatusCode::OK, "[{n}] control: the call runs");
        let want = body(&route, "action", "caller", false, true, true);
        assert_answer(&fx.access("anonymous", &path).await, &want, &format!("[{n}] no auth"));
    }
}

/// A refused caller's answer is `meta`'s, also where nothing resolves.
async fn var_a_refusal_is_meta_s_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();
        let (route, path) = (format!("{ns}/{{id}}:tidy"), format!("{ns}/42:tidy"));
        fx.verb(&route, "action", &["owner"], &["owner"]).await;
        assert_eq!(fx.access("owner", &path).await.status, StatusCode::OK, "[{n}] control: the property answers");
        let nothing = [format!("{ns}/42:absent"), format!("{}:tidy", fresh())];
        let mut cells: Vec<(&str, &str)> = vec![("sam", &path), ("anonymous", &path)];
        for p in &nothing {
            cells.extend([("owner", p.as_str()), ("sam", p.as_str()), ("anonymous", p.as_str())]);
        }
        for (who, path) in cells {
            for hdrs in [&[][..], &[("If-None-Match", "*")][..]] {
                let tok = fx.tok(who);
                let m = fx.get_tok(tok.as_deref(), &format!("/act/{path}/meta"), hdrs).await;
                let a = fx.get_tok(tok.as_deref(), &format!("/act/{path}/access"), hdrs).await;
                assert!(matches!(m.status.as_u16(), 401 | 403 | 404), "[{n}] {who} {path}: control: {}", m.body);
                assert!(
                    same_answer(&a, &m),
                    "[{n}] {who} {path} {hdrs:?}: want {} {:?} {}, got {} {:?} {}",
                    m.status,
                    m.headers,
                    m.body,
                    a.status,
                    a.headers,
                    a.body
                );
            }
        }
    }
}

// ---- resolution --------------------------------------------------------------------------------------

/// `route` is the definition an invocation would run: the wildcard's pattern, a more specific definition, a
/// parent's definition, and never the parent's in place of a child's the caller may not see.
async fn var_the_route_is_the_definition_that_would_run() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();

        let wild = format!("{ns}/{{id}}:tidy");
        let exact = format!("{ns}/7:tidy");
        fx.verb(&wild, "action", &["public"], &["public"]).await;
        fx.verb(&exact, "function", &["public"], &["public"]).await;
        let want = body(&wild, "action", "caller", false, true, true);
        assert_answer(&fx.access("sam", &format!("{ns}/42:tidy")).await, &want, &format!("[{n}] wildcard"));
        assert!(fx.listed(fx.tok("sam").as_deref(), &wild).await, "[{n}] control: discovery names the same route");
        let want = body(&exact, "function", "caller", false, true, true);
        assert_answer(&fx.access("sam", &exact).await, &want, &format!("[{n}] more specific"));

        let parent = format!("{ns}:sweep");
        fx.verb(&parent, "action", &["public"], &["public"]).await;
        let want = body(&parent, "action", "caller", false, true, true);
        assert_answer(&fx.access("sam", &format!("{ns}/42:sweep")).await, &want, &format!("[{n}] inherited"));

        let child = format!("{ns}/secret:sweep");
        fx.verb(&child, "action", &["owner"], &["owner"]).await;
        let (m, a) = (fx.meta("sam", &child).await, fx.access("sam", &child).await);
        assert_eq!(m.status, StatusCode::FORBIDDEN, "[{n}] control: the override is closed: {}", m.body);
        assert!(same_answer(&a, &m), "[{n}] override: want meta's refusal, got {} {}", a.status, a.body);
        let want = body(&child, "action", "caller", false, true, true);
        assert_answer(&fx.access("owner", &child).await, &want, &format!("[{n}] override, owner"));
    }
}

/// `runsAs` and `invoker` are the definition's.
async fn var_runs_as_and_invoker_are_the_definition_s() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();
        for (name, extra, runs_as, invoker) in [
            ("plain", "", "caller", false),
            ("asowner", "&runs_as=owner", "owner", false),
            ("knows", "&invoker=1", "caller", true),
            ("both", "&runs_as=owner&invoker=1", "owner", true),
        ] {
            let (route, path) = (format!("{ns}/{{id}}:{name}"), format!("{ns}/42:{name}"));
            fx.deploy(&route, "action", &format!("&exec=public{extra}")).await;
            let want = body(&route, "action", runs_as, invoker, false, true);
            assert_answer(&fx.access("sam", &path).await, &want, &format!("[{n}] {name}"));
        }
    }
}

// ---- agreement with trying ---------------------------------------------------------------------------

#[derive(Default)]
struct Tally {
    bad: Vec<String>,
    /// Was a false and a true answer both compared, for `read` and for `execute`?
    seen: [[bool; 2]; 2],
    refused: usize,
    /// Calls that ran.
    ran: usize,
}

/// One cell: the property against `meta`, discovery and the real call with one credential.
async fn check_cell(fx: &Fx, cell: &str, tok: Option<&str>, route: &str, path: &str, kind: &str, t: &mut Tally) {
    let m = fx.get_tok(tok, &format!("/act/{path}/meta"), &[]).await;
    let a = fx.get_tok(tok, &format!("/act/{path}/access"), &[]).await;
    let listed = fx.listed(tok, route).await;
    let ran = fx.run(tok, path, kind).await;
    let execute = ran.status == StatusCode::OK;
    t.ran += usize::from(execute);
    if !execute && !matches!(ran.status.as_u16(), 401 | 403) {
        t.bad.push(format!("{cell}: the call was neither admitted nor refused: {} {}", ran.status, ran.body));
    }
    let read = m.status == StatusCode::OK;
    if !read && !listed {
        t.refused += 1;
        if !same_answer(&a, &m) {
            t.bad.push(format!("{cell}: want meta's {} {}, got {} {}", m.status, m.body, a.status, a.body));
        }
        return;
    }
    t.seen[0][usize::from(read)] = true;
    t.seen[1][usize::from(execute)] = true;
    let v = a.json();
    let got = (v["read"].as_bool(), v["execute"].as_bool(), v["kind"].as_str(), v["route"].as_str());
    if a.status != StatusCode::OK || got != (Some(read), Some(execute), Some(kind), Some(route)) {
        t.bad.push(format!("{cell}: want read={read} execute={execute}, got {} {}", a.status, a.body));
    }
}

fn assert_tally(t: &Tally, what: &str) {
    assert!(t.refused > 0, "{what}: no caller was refused");
    for (i, m) in ["read", "execute"].iter().enumerate() {
        assert!(t.seen[i][0] && t.seen[i][1], "{what}: {m} was never both true and false");
    }
    assert!(t.bad.is_empty(), "{what}: {} cells disagree:\n{}", t.bad.len(), t.bad.join("\n"));
}

/// Over policies, callers, kinds and the operator's trusted authors, `execute` is what a call does and `read` is
/// what `meta` does.
async fn var_read_and_execute_agree_with_trying() {
    const LISTS: [(&[&str], &[&str]); 5] = [
        (&["owner"], &["owner"]),
        (&["public"], &["owner"]),
        (&["owner"], &["public"]),
        (&["owner", "sub:rita"], &["owner", "sub:bob"]),
        (&["public"], &["public"]),
    ];
    for b in backends() {
        let n = b.name;
        let setup = Fx::new(b.store.clone());
        let ns = fresh();
        let mut verbs = Vec::new();
        for (i, (read, execute)) in LISTS.iter().enumerate() {
            for kind in ["function", "action"] {
                let route = format!("{ns}/{{id}}:{kind}{i}");
                setup.verb(&route, kind, read, execute).await;
                verbs.push((route, format!("{ns}/42:{kind}{i}"), kind));
            }
        }
        let trusting_owner = format!("sub:{}", setup.owner);
        let mut t = Tally::default();
        let mut ran = Vec::new();
        for trusted in [None, Some("none".to_string()), Some(trusting_owner)] {
            let fx =
                Fx::with(b.store.clone(), setup.owner.clone(), Opts { trusted: trusted.clone(), ..Default::default() });
            for (route, path, kind) in &verbs {
                for who in ["owner", "rita", "bob", "sam", "anonymous"] {
                    let cell = format!("[{n}] trusted={trusted:?} {route} as {who}");
                    check_cell(&fx, &cell, fx.tok(who).as_deref(), route, path, kind, &mut t).await;
                }
            }
            ran.push(t.ran - ran.iter().sum::<usize>());
        }
        assert_tally(&t, n);
        assert!(ran[1] < ran[0], "[{n}] control: the empty list refused no call: {ran:?}");
        assert_eq!(ran[2], ran[0], "[{n}] control: a list naming the owner refuses no call");
    }
}

/// A read-only delegated grant runs a function and no action; a write grant runs both.
async fn var_a_delegated_grant_agrees_with_trying() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();
        for kind in ["function", "action"] {
            fx.verb(&format!("{ns}/{{id}}:{kind}"), kind, &["owner"], &["owner"]).await;
        }
        for read_only in [true, false] {
            let actor = uniq("varactor");
            let (_g, tok) = crate::tests::delegation_advert_tests::deleg(
                &fx.st,
                &fx.owner_tok,
                &actor,
                json!({ "read_only": read_only }),
            )
            .await;
            for kind in ["function", "action"] {
                let (route, path) = (format!("{ns}/{{id}}:{kind}"), format!("{ns}/42:{kind}"));
                let ran = fx.run(Some(&tok), &path, kind).await;
                let execute = !(read_only && kind == "action");
                let want_status = if execute { StatusCode::OK } else { StatusCode::FORBIDDEN };
                assert_eq!(ran.status, want_status, "[{n}] control: {kind} read_only={read_only}: {}", ran.body);
                let want = body(&route, kind, "caller", false, true, execute);
                let a = fx.get_tok(Some(&tok), &format!("/act/{path}/access"), &[]).await;
                assert_answer(&a, &want, &format!("[{n}] {kind} read_only={read_only}"));
            }
        }
    }
}

/// A verb the operator's trusted authors hide from a caller does not admit that caller; a reader of it is told
/// that it would not run.
async fn var_a_hidden_verb_admits_only_its_readers() {
    for b in backends() {
        let n = b.name;
        let setup = Fx::new(b.store.clone());
        let ns = fresh();
        let (route, path) = (format!("{ns}/{{id}}:tidy"), format!("{ns}/42:tidy"));
        setup.verb(&route, "action", &READERS, &["owner", "sub:bob", "sub:rita"]).await;
        let want = body(&route, "action", "caller", false, false, true);
        assert_answer(&setup.access("bob", &path).await, &want, &format!("[{n}] control: with no list"));

        let opts = Opts { trusted: Some("none".into()), ..Default::default() };
        let fx = Fx::with(b.store.clone(), setup.owner.clone(), opts);
        assert!(!fx.listed(fx.tok("bob").as_deref(), &route).await, "[{n}] control: the list hides it");
        let (m, a) = (fx.meta("bob", &path).await, fx.access("bob", &path).await);
        assert_eq!(m.status, StatusCode::FORBIDDEN, "[{n}] control: {}", m.body);
        assert!(same_answer(&a, &m), "[{n}] want meta's refusal, got {} {}", a.status, a.body);

        let want = body(&route, "action", "caller", false, true, false);
        assert_answer(&fx.access("rita", &path).await, &want, &format!("[{n}] a reader"));
        let call = fx.run(fx.tok("rita").as_deref(), &path, "action").await;
        assert_eq!(call.status, StatusCode::FORBIDDEN, "[{n}] control: and the call is refused: {}", call.body);
    }
}

/// For a webhook-signed verb `execute` is the policy's decision for the caller; a signature is still needed.
async fn var_a_signed_verb_reports_the_policy_decision() {
    use crate::tests::webhook_verify_tests as hooked;
    let Some(rig) = hooked::Rig::open(hooked::Opts::new(hooked::Be::InProc)) else { return };
    let owner = uniq("vahook");
    let src = r#"function invoke(i){ return "ran"; }"#;
    let g = hooked::gated(&rig.st, &owner, "github", src, "").await;
    let owner_tok = token(&owner);
    let fx = Fx { st: rig.st.clone(), owner, owner_tok, auth: true };
    // `gated` deploys with `exec=public`, which a signed verb must keep, and leaves `read` to the owner.
    for (public_read, cells) in [(false, [("owner", true), ("bob", false)]), (true, [("owner", true), ("bob", true)])] {
        if public_read {
            fx.set_policy(&g.route, &["public"], &["public"]).await;
        }
        for (who, read) in cells {
            let want = body(&g.route, "action", "caller", false, read, true);
            assert_answer(&fx.access(who, &g.route).await, &want, who);
            let unsigned = fx.run(fx.tok(who).as_deref(), &g.route, "action").await;
            assert_eq!(unsigned.status, StatusCode::FORBIDDEN, "{who}: an unsigned call: {}", unsigned.body);
        }
    }
}

/// The operator's trusted authors do not decide for a signed verb, since a delivery never meets them.
async fn var_a_signed_verb_is_not_judged_by_the_trusted_authors() {
    use crate::tests::webhook_verify_tests as hooked;
    let Some(rig) = hooked::Rig::open(hooked::Opts::trusting(hooked::Be::InProc, "none")) else { return };
    let owner = uniq("vahook");
    let src = r#"function invoke(i){ return "ran"; }"#;
    let g = hooked::gated(&rig.st, &owner, "github", src, "").await;
    let owner_tok = token(&owner);
    let fx = Fx { st: rig.st.clone(), owner, owner_tok, auth: true };
    let plain = format!("{}:tidy", fresh());
    hooked::plain(&fx.st, &fx.owner, &plain, "action", src, "").await;
    fx.set_policy(&plain, &["public"], &["public"]).await;
    fx.set_policy(&g.route, &["public"], &["public"]).await;
    let want = body(&plain, "action", "caller", false, true, false);
    assert_answer(&fx.access("bob", &plain).await, &want, "control: the list refuses an ordinary verb");
    let want = body(&g.route, "action", "caller", false, true, true);
    assert_answer(&fx.access("bob", &g.route).await, &want, "the signed verb");
}

/// An undecided policy is `503`, never a guess.
async fn var_an_undecided_policy_is_503() {
    let fault = FaultStore::new(Arc::new(crate::store::MemStore::new()));
    let store: Arc<dyn Store> = fault.clone();
    let fx = Fx::new(store);
    let ns = fresh();
    let acl = format!("{ns}/acl");
    let policy = json!({"k": "v", "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}});
    let r = fx
        .send(
            "PUT",
            &format!("/act/{acl}"),
            Some(&fx.owner_tok),
            Some("application/json"),
            policy.to_string().into_bytes(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: {}", r.body);
    let readers = format!("readers:{acl}");
    for (name, read, execute) in [
        ("readOnly", readers.as_str(), "owner"),
        ("readWithRun", readers.as_str(), "public"),
        ("executeOnly", "public", readers.as_str()),
    ] {
        let (route, path) = (format!("{ns}/{{id}}:{name}"), format!("{ns}/42:{name}"));
        fx.verb(&route, "action", &[read], &[execute]).await;
        let healthy = fx.access("bob", &path).await;
        assert_ne!(healthy.status, StatusCode::SERVICE_UNAVAILABLE, "{name}: control: {}", healthy.body);
        fault.fail_get_attrs(&acl);
        let before = fault.injected();
        let a = fx.access("bob", &path).await;
        assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE, "{name}: {}", a.body);
        assert!(!a.body.contains("injected"), "{name}: the store's error reached the client: {}", a.body);
        assert!(fault.injected() > before, "{name}: the fault was never hit");
        fault.heal();
    }
}

// ---- headers, methods, body --------------------------------------------------------------------------

/// `no-store`, no `ETag`, preconditions ignored, and `HEAD` is `GET` without the body.
async fn var_headers_preconditions_and_head() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();
        let (route, path) = (format!("{ns}/{{id}}:tidy"), format!("{ns}/42:tidy"));
        fx.verb(&route, "action", &["public"], &["public"]).await;
        let uri = format!("/act/{path}/access");
        let want = body(&route, "action", "caller", false, true, true);
        let tok = fx.tok("owner");
        let g = fx.get_tok(tok.as_deref(), &uri, &[]).await;
        assert_answer(&g, &want, n);
        assert_eq!(g.header("cache-control").as_deref(), Some("no-store"), "[{n}]");
        assert_eq!(g.header("etag"), None, "[{n}]");
        assert!(g.header("content-type").is_some_and(|c| c.starts_with("application/json")), "[{n}]");
        for hdr in [("If-None-Match", "*"), ("If-None-Match", "garbage"), ("If-Match", "\"nope\""), ("If-Match", "*")] {
            let r = fx.get_tok(tok.as_deref(), &uri, &[hdr]).await;
            assert_answer(&r, &want, &format!("[{n}] {hdr:?}"));
            assert_eq!(r.header("etag"), None, "[{n}] {hdr:?}");
        }
        let h = fx.send("HEAD", &uri, tok.as_deref(), None, Vec::new(), &[]).await;
        assert_eq!(h.status, StatusCode::OK, "[{n}] HEAD");
        assert!(h.body.is_empty(), "[{n}] HEAD has a body: {}", h.body);
        assert_eq!(h.stable_headers(), g.stable_headers(), "[{n}] HEAD's headers");
    }
}

/// `OPTIONS` and the `405` name `GET, HEAD, OPTIONS`.
async fn var_methods() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();
        let (route, path) = (format!("{ns}/{{id}}:tidy"), format!("{ns}/42:tidy"));
        fx.deploy(&route, "action", "").await;
        let uri = format!("/act/{path}/access");
        let tok = fx.tok("owner");
        for method in ["OPTIONS", "PUT", "POST", "DELETE", "PATCH"] {
            let r = fx.send(method, &uri, tok.as_deref(), Some("application/json"), b"{}".to_vec(), &[]).await;
            let want = if method == "OPTIONS" { StatusCode::NO_CONTENT } else { StatusCode::METHOD_NOT_ALLOWED };
            assert_eq!(r.status, want, "[{n}] {method}: {}", r.body);
            assert_eq!(r.header("allow").as_deref(), Some("GET, HEAD, OPTIONS"), "[{n}] {method}");
        }
    }
}

/// A path-scoped sub-token, a `Restact-Write-Scope` field and a query are refused as on the other verb properties.
async fn var_refused_as_the_other_verb_properties_are() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();
        let (route, path) = (format!("{ns}/{{id}}:tidy"), format!("{ns}/42:tidy"));
        fx.deploy(&route, "action", "").await;
        let owner = fx.tok("owner");
        assert_eq!(fx.access("owner", &path).await.status, StatusCode::OK, "[{n}] control: the property answers");

        // A sub-token is minted only for a path the caller may read.
        let o = call(&fx.st, "PUT", &format!("/act/{ns}"), owner.as_deref(), Some(json!({"k": "v"}))).await;
        assert_eq!(o.status, StatusCode::CREATED, "[{n}] setup: the object: {}", o.text);
        let m = call(&fx.st, "POST", "/act/tokens/sub", owner.as_deref(), Some(json!({"prefix": ns}))).await;
        assert_eq!(m.status, StatusCode::OK, "[{n}] setup: mint a sub-token: {}", m.text);
        let sub = m.json["token"].as_str().expect("sub-token").to_string();

        let scope = [(SCOPE_FIELD, "\"elsewhere/x\"")];
        type Cell<'a> = (&'a str, Option<&'a str>, &'a str, &'a [(&'a str, &'a str)], StatusCode);
        let cells: [Cell; 4] = [
            ("sub-token", Some(&sub), "", &[], StatusCode::FORBIDDEN),
            ("write scope", owner.as_deref(), "", &scope, StatusCode::BAD_REQUEST),
            ("unknown query", owner.as_deref(), "?nope=1", &[], StatusCode::BAD_REQUEST),
            ("meta query", owner.as_deref(), "?meta=access", &[], StatusCode::BAD_REQUEST),
        ];
        for (what, tok, query, hdrs, status) in cells {
            let m = fx.get_tok(tok, &format!("/act/{path}/meta{query}"), hdrs).await;
            let a = fx.get_tok(tok, &format!("/act/{path}/access{query}"), hdrs).await;
            assert_eq!(m.status, status, "[{n}] {what}: control, meta: {}", m.body);
            assert_eq!(a.status, status, "[{n}] {what}: {}", a.body);
            assert_eq!(a.json()["restact_code"], m.json()["restact_code"], "[{n}] {what}");
        }
    }
}

/// Exactly the six members, and never the owner's name.
async fn var_the_body_never_names_the_owner() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let ns = fresh();
        let (route, path) = (format!("{ns}/{{id}}:tidy"), format!("{ns}/42:tidy"));
        fx.deploy(&route, "action", "&exec=public&runs_as=owner").await;
        for who in ["owner", "sam", "anonymous"] {
            let a = fx.access(who, &path).await;
            assert_eq!(a.status, StatusCode::OK, "[{n}] {who}: {}", a.body);
            let v = a.json();
            let mut keys: Vec<&str> = v.as_object().expect("an object").keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["execute", "invoker", "kind", "read", "route", "runsAs"], "[{n}] {who}");
            assert!(!a.body.contains(&fx.owner), "[{n}] {who}: the owner is named: {}", a.body);
        }
    }
}

/// The read takes a blocking-read permit.
async fn var_the_read_takes_a_blocking_read_permit() {
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let fx = Fx::with(store, uniq("vaowner"), Opts { reads: Some(1), ..Default::default() });
    let ns = fresh();
    let (route, path) = (format!("{ns}/{{id}}:tidy"), format!("{ns}/42:tidy"));
    fx.deploy(&route, "action", "").await;
    assert_eq!(fx.access("owner", &path).await.status, StatusCode::OK, "control: with a free permit");
    let held = fx.st.read_limiter.acquire(false, "").await.expect("the node's one permit");
    let busy = fx.access("owner", &path).await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE, "{}", busy.body);
    assert_eq!(busy.header("retry-after").as_deref(), Some("1"), "{}", busy.body);
    drop(held);
    assert_eq!(fx.access("owner", &path).await.status, StatusCode::OK, "control: released");
}

// ---- discovery ---------------------------------------------------------------------------------------

/// The token is advertised unconditionally: with authentication, without it, with delegation off.
async fn var_discovery_advertises_the_token_without_any_switch() {
    for b in backends() {
        let n = b.name;
        for open in [false, true] {
            let fx = Fx::with(b.store.clone(), "anonymous".into(), Opts { open, ..Default::default() });
            let doc = crate::discovery::service_config_json(&fx.st);
            let f: Vec<&str> = doc["features"].as_array().expect("features").iter().filter_map(Value::as_str).collect();
            assert!(f.contains(&"object-access-read"), "[{n}] control: its sibling is advertised: {f:?}");
            assert!(f.contains(&FEATURE), "[{n}] open={open}: {FEATURE}: {f:?}");
        }
    }
}

#[test]
fn verb_access_read_callers_and_refusals() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        var_each_caller_gets_its_body_or_meta_s_refusal,
        var_without_authentication_anonymous_is_answered,
        var_a_refusal_is_meta_s_refusal,
        var_a_hidden_verb_admits_only_its_readers,
        var_an_undecided_policy_is_503,
    );
}

#[test]
fn verb_access_read_resolution() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        var_the_route_is_the_definition_that_would_run,
        var_runs_as_and_invoker_are_the_definition_s,
    );
}

#[test]
fn verb_access_read_agreement_with_trying() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        var_read_and_execute_agree_with_trying,
        var_a_delegated_grant_agrees_with_trying,
        var_a_signed_verb_reports_the_policy_decision,
        var_a_signed_verb_is_not_judged_by_the_trusted_authors,
    );
}

#[test]
fn verb_access_read_wire_shape_and_discovery() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        var_headers_preconditions_and_head,
        var_methods,
        var_refused_as_the_other_verb_properties_are,
        var_the_body_never_names_the_owner,
        var_the_read_takes_a_blocking_read_permit,
        var_discovery_advertises_the_token_without_any_switch,
    );
}
