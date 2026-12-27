//! restact#254 Task C3 (ADR-0111 D3, D5, the reown half of D4): `POST /admin/reown`, the
//! operator-only recovery path for ownership, which is otherwise fixed.
//!
//! Chris approved the plan's defaults on 2026-10-12, and these tests pin all four:
//! 1. reown ALSO clears the invoker grant (`invokerCleared`);
//! 2. a delegated owner code act may resume a paused hook (not testable here: it needs the
//!    unmerged ADR-0109 stack; the owner-act resume is pinned by tests 20 and 21);
//! 3. there is NO feature token beyond `admin-reown` for the removal itself (D6);
//! 4. reown SKIPS secret-mount slots and counts them (`skipped.secretSlots`).
//!
//! The review notes from Task B also ride here: reown takes the same per-verb critical section
//! as a policy `PUT` (test 31 races it against one) and a `set_policy` conflict must never
//! surface as a 500 (test 32); a refused call changes nothing (tests 10 and 6).
//!
//! Every HTTP test fails on a host without the route, where `/admin/reown` answers `404`. The
//! three parser tests fail against the stub `parse_reown_matchers`, which returns an `Err` with
//! an empty reason: each asserts the error NAMES its reason. Tests 1 (off is 404) and 25's
//! control are guarded by a precondition that is false without the feature, so they cannot pass
//! vacuously. The hooks and verbs are JavaScript, so the js-runner artifact is required: a test
//! skips with a note when it is absent, and panics when `RESTACT_REQUIRE_JS=1`.

use crate::store::AttrsExt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{MemStore, Store};
use crate::tests::grants_tests::{backends, state_on, token, uniq, SECRET};
use crate::tests::http_tests::{with_reown_policy, with_secrets};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// The `have_runner()` pattern, copied locally: `None` (skip) when absent, a panic when
/// `RESTACT_REQUIRE_JS=1`.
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

/// Percent-encode the braces of a pattern route for use in a URL path.
fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

struct Resp {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn raw(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, ctype: Option<&str>, body: &str) -> Resp {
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
    Resp { status, text, json }
}

fn code_of(r: &Resp) -> &str {
    r.json["restact_code"].as_str().unwrap_or("")
}

/// A marker action/hook: records `LABEL_<object>` on `mk<tag>s<subject>/hits` (as whoever it runs
/// as, so WHO ran it is the object's name) and returns `ran:<subject>`. `version` makes the
/// source (and so its sha) differ between deploys.
fn marker(tag: &str, label: &str, version: u32) -> String {
    format!(
        r#"function invoke(i){{
  var e = {{}}; try {{ e = JSON.parse(i); }} catch (x) {{}}
  var o = String(e.object || e.target || "direct").replace(/[^A-Za-z0-9]/g, "_");
  var s = String(caller.subject()).replace(/[^A-Za-z0-9]/g, "_");
  try {{ obj.setAt("mk{tag}s" + s + "/hits", "{label}_" + o, "1"); }} catch (x) {{}}
  return "ran:" + String(caller.subject());
}}
// v{version}
"#
    )
}

/// ADR-0084's probe: reports the acting subject and the frame originator. The input `subject-only` asks for the
/// subject alone, for a call made once the grant is cleared (the read would end it `403`).
const INVOKER_JS: &str = r#"function invoke(i){ var a = String(i) !== "subject-only"; return JSON.stringify({subj: caller.subject()||null, inv: a ? caller.invoker()||null : null}); }"#;
const SUBJECT_ONLY: &str = "subject-only";

fn sanitize(s: &str) -> String {
    s.replace(|c: char| !c.is_ascii_alphanumeric(), "_")
}

fn new_tag() -> String {
    uniq("r").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

// ---- the fixture ------------------------------------------------------------------------

struct Fx {
    st: Arc<AppState>,
    runner: String,
    tag: String,
    bob: String,
    alice: String,
    carol: String,
    op: String,
    /// `ws<tag>/acme`: Bob's object. `acmex` is the sibling `ws<tag>/acmeX`.
    acme: String,
    acmex: String,
}

impl Fx {
    /// A JS-capable auth-on state over `store` with `RESTACT_ADMIN_REOWN=sub:op`.
    fn on(store: Arc<dyn Store>, runner: &str, tag: Option<&str>) -> Fx {
        let st = with_reown_policy(state_on(store), &["sub:op"]);
        Fx::with_state(st, runner, tag)
    }

    fn with_state(st: Arc<AppState>, runner: &str, tag: Option<&str>) -> Fx {
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag = tag.map(str::to_string).unwrap_or_else(new_tag);
        Fx {
            st,
            runner: runner.to_string(),
            acme: format!("ws{tag}/acme"),
            acmex: format!("ws{tag}/acmeX"),
            tag,
            bob: token("bob"),
            alice: token("alice"),
            carol: token("carol"),
            op: token("op"),
        }
    }

    /// A second state (a peer node) over the SAME store, which loads its registry from it.
    fn peer(&self) -> Fx {
        Fx::on(self.st.store.clone(), &self.runner, Some(&self.tag))
    }

    fn tok(&self, who: &str) -> &str {
        match who {
            "bob" => &self.bob,
            "alice" => &self.alice,
            "carol" => &self.carol,
            _ => &self.op,
        }
    }

    fn hook(&self) -> String {
        format!("{}/{{id}}:onCreate", self.acme)
    }
    fn v(&self) -> String {
        format!("{}:v", self.acme)
    }
    fn elev(&self) -> String {
        format!("{}:elev", self.acme)
    }

    async fn put_obj(&self, who: &str, path: &str) -> StatusCode {
        raw(&self.st, "PUT", &format!("/act/{path}"), Some(self.tok(who)), Some("application/json"), r#"{"k":"v"}"#)
            .await
            .status
    }

    async fn deploy(&self, who: &str, route: &str, src: &str, extra: &str) -> Resp {
        let q = format!("verb={route}&kind=action&object=allow&lang=text/javascript&wall_ms=30000{extra}");
        raw(&self.st, "POST", &format!("/act/modules?{q}"), Some(self.tok(who)), Some("text/javascript"), src).await
    }

    async fn deploy_ok(&self, who: &str, route: &str, src: &str, extra: &str) {
        let r = self.deploy(who, route, src, extra).await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route} as {who}: {}", r.text);
    }

    /// The usual fixture. Bob owns the object `acme`, `acme/x`, the sibling `acmeX`, and the
    /// verbs `acme:v`, `acme:elev` (`runs_as=owner&invoker=1`), the hook `acme/{id}:onCreate`
    /// and `acmeX:v`. Carol owns the object `acme/carols` and the verb `acme:cv`.
    async fn seed(&self) {
        for p in [&self.acme, &format!("{}/x", self.acme), &self.acmex] {
            assert_eq!(self.put_obj("bob", p).await, StatusCode::CREATED, "bob creates {p}");
        }
        let carols = format!("{}/carols", self.acme);
        assert_eq!(self.put_obj("carol", &carols).await, StatusCode::CREATED, "carol creates {carols}");
        self.deploy_ok("bob", &self.v(), &marker(&self.tag, "v", 1), "").await;
        self.deploy_ok("bob", &self.elev(), INVOKER_JS, "&runs_as=owner&invoker=1&exec=public").await;
        self.deploy_ok("bob", &self.hook(), &marker(&self.tag, "h", 1), "").await;
        self.deploy_ok("bob", &format!("{}:v", self.acmex), &marker(&self.tag, "x", 1), "").await;
        self.deploy_ok("carol", &format!("{}:cv", self.acme), &marker(&self.tag, "c", 1), "").await;
    }

    /// Hand the pattern hook `acme/{id}:onCreate` to carol, so an exact-path reown of `acme`
    /// selects only the verbs bound to `acme` itself (the pattern hook is anchored there too, and
    /// sorts first, which would otherwise be the verb a store fault stops on).
    fn park_hook(&self) {
        let route = self.hook();
        let mut rec = self.st.store.deployment(&route).expect("store read").expect("hook record");
        rec.owner = "carol".to_string();
        self.st.store.put_deployment(&rec).expect("store write");
        self.st.exec.reload_route(&route);
    }

    async fn reown(&self, tok: Option<&str>, body: &Value) -> Resp {
        raw(&self.st, "POST", "/admin/reown", tok, Some("application/json"), &body.to_string()).await
    }

    /// The operator's call: bob -> alice at `path`.
    async fn op_reown(&self, path: &str, subtree: bool, dry: bool) -> Resp {
        let body = json!({"from": "bob", "to": "alice", "path": path, "subtree": subtree, "dryRun": dry});
        self.reown(Some(&self.op), &body).await
    }

    async fn op_ok(&self, path: &str, subtree: bool) -> Value {
        let r = self.op_reown(path, subtree, false).await;
        assert_eq!(r.status, StatusCode::OK, "the operator's reown of {path}: {}", r.text);
        r.json
    }

    async fn meta(&self, who: &str, route: &str) -> Value {
        let r = raw(&self.st, "GET", &format!("/act/{}/meta", enc(route)), Some(self.tok(who)), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "meta {route} as {who}: {}", r.text);
        r.json
    }

    async fn policy(&self, who: &str, route: &str) -> Value {
        let r = raw(&self.st, "GET", &format!("/act/{}/policy", enc(route)), Some(self.tok(who)), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "policy {route} as {who}: {}", r.text);
        r.json
    }

    async fn verb_owner(&self, who: &str, route: &str) -> String {
        self.policy(who, route).await["owner"].as_str().unwrap_or("<none>").to_string()
    }

    /// The real recorded `$owner` (absent means `anonymous`), read from the store directly so
    /// it is independent of who may read the policy over HTTP.
    async fn obj_owner(&self, path: &str) -> String {
        let attrs = self.st.store.get_attrs(path).expect("store read");
        assert!(!attrs.is_empty(), "{path} does not exist");
        attrs.str_of("$owner").unwrap_or("anonymous").to_string()
    }

    /// Carol creates `path`, which fires the `onCreate` hook if one resolves and is not paused.
    async fn create(&self, path: &str) {
        // Public read, because a hook runs only for an object its registrant may read.
        let body = r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#;
        let r = raw(&self.st, "PUT", &format!("/act/{path}"), Some(&self.carol), Some("application/json"), body).await;
        assert_eq!(r.status, StatusCode::CREATED, "carol creates {path}: {}", r.text);
    }

    /// What a verb owned by `owner` sees for `caller` under this fixture's key.
    fn pw(&self, owner: &str, caller: &str) -> String {
        crate::tests::test_support::pw(self.st.store.as_ref(), owner, caller)
    }

    /// Did the marker `label`, owned by `owner`, run as `who` for `object`? The marker names its hits object by
    /// the subject it reads, which is `pw(owner, who)`, so the owner is part of the answer.
    async fn fired(&self, owner: &str, who: &str, label: &str, object: &str) -> bool {
        let name = sanitize(&self.pw(owner, who));
        let r = raw(&self.st, "GET", &format!("/act/mk{}s{name}/hits", self.tag), Some(self.tok(who)), None, "").await;
        r.text.contains(&format!("\"{label}_{}\"", sanitize(object)))
    }

    /// `fired` under any owner: for the "never ran as" checks, where the marker's owner is not the point.
    async fn fired_under_any_owner(&self, who: &str, label: &str, object: &str) -> bool {
        for owner in ["alice", "bob", "carol"] {
            if self.fired(owner, who, label, object).await {
                return true;
            }
        }
        false
    }

    /// The `elev` probe's `subj` is neither bob's real name nor what the elevated frame sees as bob; a substring
    /// check would not do, since a pairwise subject is a random token that can hold "bob".
    fn assert_not_run_as_bob(&self, text: &str, ctx: &str) {
        let v: Value =
            serde_json::from_str(text).unwrap_or_else(|e| panic!("{ctx}: the probe answers JSON ({e}): {text}"));
        let subj = v["subj"].as_str().unwrap_or_else(|| panic!("{ctx}: the probe names a subject: {text}"));
        assert_ne!(subj, "bob", "{ctx}: an invoke does not run as bob: {text}");
        assert_ne!(subj, self.pw("bob", "bob"), "{ctx}: an invoke does not run as bob: {text}");
    }

    async fn invoke(&self, who: &str, route: &str) -> Resp {
        raw(&self.st, "POST", &format!("/act/{}", enc(route)), Some(self.tok(who)), None, "").await
    }

    /// [`Self::invoke`] with the probe told not to read the originator.
    async fn invoke_subject(&self, who: &str, route: &str) -> Resp {
        raw(&self.st, "POST", &format!("/act/{}", enc(route)), Some(self.tok(who)), None, SUBJECT_ONLY).await
    }
}

fn routes(resp: &Value) -> Vec<String> {
    resp["verbs"]
        .as_array()
        .map(|a| a.iter().map(|e| e["route"].as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default()
}

fn entry<'a>(resp: &'a Value, route: &str) -> &'a Value {
    resp["verbs"]
        .as_array()
        .and_then(|a| a.iter().find(|e| e["route"] == json!(route)))
        .unwrap_or_else(|| panic!("no verbs entry for {route}: {resp}"))
}

macro_rules! each_backend {
    ($fx:ident, $body:block) => {{
        let Some(runner) = have_runner() else { return };
        for b in backends() {
            eprintln!("backend: {}", b.name);
            let $fx = Fx::on(b.store.clone(), &runner, None);
            $body
        }
    }};
}

// ---- the gate ---------------------------------------------------------------------------

/// A bare auth-on state (no JS) over `store`, with reown on for `sub:op` or off.
fn gate_state(store: Arc<dyn Store>, on: bool) -> Arc<AppState> {
    let st = state_on(store);
    if on {
        with_reown_policy(st, &["sub:op"])
    } else {
        st
    }
}

fn valid_body(path: &str) -> Value {
    json!({"from": "bob", "to": "alice", "path": path, "subtree": true, "dryRun": true})
}

// 1
async fn reown_off_is_404_including_options() {
    for b in backends() {
        let n = b.name;
        let tag = new_tag();
        let path = format!("ws{tag}/nothing");
        // The control: with the route on, the same call is served (a precondition false without
        // the feature, so the 404s below cannot pass vacuously).
        let on = gate_state(b.store.clone(), true);
        let r = raw(
            &on,
            "POST",
            "/admin/reown",
            Some(&token("op")),
            Some("application/json"),
            &valid_body(&path).to_string(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control: the operator's dry run when the route is on: {}", r.text);
        let o = raw(&on, "OPTIONS", "/admin/reown", None, None, "").await;
        assert_ne!(o.status, StatusCode::NOT_FOUND, "[{n}] control: OPTIONS is served when the route is on");

        let off = gate_state(b.store.clone(), false);
        for (who, tok) in [("operator", Some(token("op"))), ("anonymous", None)] {
            let r = raw(
                &off,
                "POST",
                "/admin/reown",
                tok.as_deref(),
                Some("application/json"),
                &valid_body(&path).to_string(),
            )
            .await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] off: POST as {who}: {}", r.text);
        }
        let o = raw(&off, "OPTIONS", "/admin/reown", None, None, "").await;
        assert_eq!(o.status, StatusCode::NOT_FOUND, "[{n}] off: OPTIONS is 404 too");
        let d = raw(&off, "GET", "/.well-known/restact", None, None, "").await;
        assert!(!d.text.contains("admin-reown"), "[{n}] off: discovery must not advertise it");
    }
}

// 2
async fn reown_on_advertises_the_token() {
    for b in backends() {
        let st = gate_state(b.store.clone(), true);
        let d = raw(&st, "GET", "/.well-known/restact", None, None, "").await;
        assert_eq!(d.status, StatusCode::OK);
        assert!(d.text.contains("admin-reown"), "[{}] discovery must advertise admin-reown: {}", b.name, d.text);
    }
}

// 3
async fn reown_invalid_credential_is_401() {
    for b in backends() {
        let st = gate_state(b.store.clone(), true);
        let r = raw(
            &st,
            "POST",
            "/admin/reown",
            Some("not.a.jwt"),
            Some("application/json"),
            &valid_body("ws/x").to_string(),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{}] {}", b.name, r.text);
    }
}

// 4
async fn reown_anonymous_is_401() {
    for b in backends() {
        let st = gate_state(b.store.clone(), true);
        let r = raw(&st, "POST", "/admin/reown", None, Some("application/json"), &valid_body("ws/x").to_string()).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "[{}] auth is configured, so no credential is 401: {}",
            b.name,
            r.text
        );
    }
}

#[test]
fn reown_off_including_advertises_credential_401_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_off_is_404_including_options,
        reown_on_advertises_the_token,
        reown_invalid_credential_is_401,
        reown_anonymous_is_401,
    );
}

// 5
async fn reown_sub_token_is_403() {
    for b in backends() {
        let st = gate_state(b.store.clone(), true);
        let ws = format!("ws{}", new_tag());
        // Even the operator's own path-scoped sub-token (ADR-0092 D4) is refused on admin routes.
        let mk = raw(&st, "PUT", &format!("/act/{ws}/1"), Some(&token("op")), Some("application/json"), r#"{"k":"v"}"#)
            .await;
        assert_eq!(mk.status, StatusCode::CREATED, "[{}] the operator owns ws/1: {}", b.name, mk.text);
        let mint = raw(
            &st,
            "POST",
            "/act/tokens/sub",
            Some(&token("op")),
            Some("application/json"),
            &format!(r#"{{"prefix":"{ws}/1"}}"#),
        )
        .await;
        assert_eq!(mint.status, StatusCode::OK, "[{}] mint the sub-token: {}", b.name, mint.text);
        let sub = mint.json["token"].as_str().expect("token").to_string();
        let r = raw(
            &st,
            "POST",
            "/admin/reown",
            Some(&sub),
            Some("application/json"),
            &valid_body(&format!("{ws}/1/a")).to_string(),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", b.name, r.text);
    }
}

// 6
async fn reown_non_operator_is_403() {
    for b in backends() {
        let st = gate_state(b.store.clone(), true);
        let r = raw(
            &st,
            "POST",
            "/admin/reown",
            Some(&token("alice")),
            Some("application/json"),
            &valid_body("ws/x").to_string(),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", b.name, r.text);
        assert_eq!(code_of(&r), "forbidden", "[{}] {}", b.name, r.text);
    }
}

// 7
fn parse_reown_matchers_accepts_sub_only() {
    let subs =
        crate::policy::parse_reown_matchers(Some("sub:op1, sub:op2"), true).expect("two sub: matchers are accepted");
    assert_eq!(crate::policy::render_subjects(&subs), vec!["sub:op1".to_string(), "sub:op2".to_string()]);
}

// 8
fn parse_reown_matchers_refuses_each_non_sub_token() {
    // (value, the offending token the error must name)
    for (raw_value, offender) in [
        ("public", "public"),
        ("role:x", "role:x"),
        ("group:x", "group:x"),
        ("scope:x", "scope:x"),
        ("claim:a=b", "claim:a=b"),
        ("owner", "owner"),
        ("prop:x", "prop:x"),
        ("readers:x", "readers:x"),
        ("sub:op,public", "public"),
    ] {
        match crate::policy::parse_reown_matchers(Some(raw_value), true) {
            Ok(s) => panic!("{raw_value:?} must be refused, got {:?}", crate::policy::render_subjects(&s)),
            Err(e) => assert!(e.contains(offender), "the refusal of {raw_value:?} must name {offender:?}, got {e:?}"),
        }
    }
}

// 9
fn parse_reown_matchers_refuses_anonymous_and_authless() {
    let e = crate::policy::parse_reown_matchers(Some("sub:anonymous"), true).expect_err("sub:anonymous is refused");
    assert!(e.contains("anonymous"), "must name sub:anonymous, got {e:?}");
    let e = crate::policy::parse_reown_matchers(Some("sub:op,sub:anonymous"), true)
        .expect_err("anonymous anywhere in the list");
    assert!(e.contains("anonymous"), "must name sub:anonymous, got {e:?}");
    let e = crate::policy::parse_reown_matchers(Some("sub:op"), false).expect_err("an open host has one identity");
    assert!(e.contains("authentication"), "must name the missing authentication, got {e:?}");
    // Unset: the route is off. Whether the error carries a reason is up to the implementer,
    // because "unset" prints its own boot line.
    assert!(crate::policy::parse_reown_matchers(None, true).is_err(), "unset leaves the route off");
    assert!(crate::policy::parse_reown_matchers(Some(""), true).is_err(), "empty leaves the route off");
}

#[test]
fn parse_reown_matchers_accepts_refuses_anonymous_cases() {
    crate::tests::test_support::run_cases!(
        parse_reown_matchers_accepts_sub_only,
        parse_reown_matchers_refuses_each_non_sub_token,
        parse_reown_matchers_refuses_anonymous_and_authless,
    );
}

// ---- the body ---------------------------------------------------------------------------

// 10
async fn reown_body_refusals_are_400_and_change_nothing() {
    each_backend!(fx, {
        fx.seed().await;
        let base = json!({"from": "bob", "to": "alice", "path": fx.acme, "subtree": true});
        // The control: the valid base is accepted (as a dry run), so each refusal below is
        // caused by its one mutation and not by the base.
        let mut ok = base.clone();
        ok["dryRun"] = json!(true);
        let r = fx.reown(Some(&fx.op), &ok).await;
        assert_eq!(r.status, StatusCode::OK, "control: {}", r.text);

        let with = |k: &str, v: Value| {
            let mut b = base.clone();
            b[k] = v;
            b
        };
        let without = |k: &str| {
            let mut b = base.clone();
            b.as_object_mut().unwrap().remove(k);
            b
        };
        let mut rows: Vec<(String, Value)> = vec![
            ("unknown member".into(), with("extra", json!(1))),
            ("from missing".into(), without("from")),
            ("from not a string".into(), with("from", json!(1))),
            ("from empty".into(), with("from", json!(""))),
            ("from blank".into(), with("from", json!("  "))),
            ("from has a control char".into(), with("from", json!("bo\u{1}b"))),
            ("from has a newline".into(), with("from", json!("bo\nb"))),
            ("to missing".into(), without("to")),
            ("to not a string".into(), with("to", json!(true))),
            ("to empty".into(), with("to", json!(""))),
            ("to blank".into(), with("to", json!("\t"))),
            ("to has a control char".into(), with("to", json!("al\u{7f}ice").clone())),
            ("from == to".into(), with("to", json!("bob"))),
            ("to is anonymous".into(), with("to", json!("anonymous"))),
            ("to is a client actor".into(), with("to", json!("client:abc123"))),
            ("path missing".into(), without("path")),
            ("path not a string".into(), with("path", json!(7))),
            ("path empty".into(), with("path", json!(""))),
            ("subtree not a bool".into(), with("subtree", json!("yes"))),
            ("dryRun not a bool".into(), with("dryRun", json!(1))),
            ("body is an array".into(), json!([])),
        ];
        for p in [
            "/ws",
            "/act/ws",
            "act/ws",
            "ws:v",
            "ws/acme:v",
            "@x",
            "ws/@x",
            "ws/../x",
            "ws//x",
            "ws/",
            "tokens/grants",
            "tokens/grants/g1",
            "tokens/exchange",
            "tokens/exchange/x",
        ] {
            rows.push((format!("path {p:?}"), with("path", json!(p))));
        }
        for (label, body) in &rows {
            let r = fx.reown(Some(&fx.op), body).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{label}: {}", r.text);
            assert_eq!(code_of(&r), "invalid-input", "{label}: {}", r.text);
        }
        // A non-JSON content type, with a valid JSON body, and a body that is not JSON at all.
        let r = raw(&fx.st, "POST", "/admin/reown", Some(&fx.op), Some("text/plain"), &base.to_string()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "content-type text/plain: {}", r.text);
        assert_eq!(code_of(&r), "invalid-input");
        let r = raw(&fx.st, "POST", "/admin/reown", Some(&fx.op), None, &base.to_string()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "no content-type: {}", r.text);
        let r = raw(&fx.st, "POST", "/admin/reown", Some(&fx.op), Some("application/json"), "{not json").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "malformed JSON: {}", r.text);

        // After every row the fixture is unchanged.
        assert_eq!(fx.obj_owner(&fx.acme).await, "bob");
        assert_eq!(fx.obj_owner(&format!("{}/x", fx.acme)).await, "bob");
        assert_eq!(fx.verb_owner("bob", &fx.v()).await, "bob");
        assert_eq!(fx.verb_owner("bob", &fx.hook()).await, "bob");
        let m = fx.meta("bob", &fx.elev()).await;
        assert_eq!(m["verb"]["runsAs"], json!("owner"), "still elevated: {m}");
        assert!(fx.meta("bob", &fx.hook()).await.get("paused").is_none(), "still unpaused");
    });
}

// 11
async fn reown_from_anonymous_is_allowed() {
    for b in backends() {
        let tag = new_tag();
        let path = format!("ws{tag}/anon");
        // An auth-less host: the creator is `anonymous`.
        let exec = crate::wasm_exec::WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = b.store.clone();
        let anon = Arc::new(st);
        let r = raw(&anon, "PUT", &format!("/act/{path}"), None, Some("application/json"), r#"{"k":"v"}"#).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] anonymous create: {}", b.name, r.text);

        // The same store, now behind an auth-on host.
        let st = with_reown_policy(state_on(b.store.clone()), &["sub:op"]);
        let body = json!({"from": "anonymous", "to": "alice", "path": path, "subtree": false});
        let r = raw(&st, "POST", "/admin/reown", Some(&token("op")), Some("application/json"), &body.to_string()).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", b.name, r.text);
        assert_eq!(r.json["objects"], json!(1), "[{}] {}", b.name, r.text);
        let got = raw(&st, "GET", &format!("/act/{path}?meta=policy"), Some(&token("alice")), None, "").await;
        assert_eq!(got.json["owner"], json!("alice"), "[{}] the anonymous object is now alice's: {}", b.name, got.text);
    }
}

#[test]
fn reown_sub_token_operator_refusals_anonymous_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_sub_token_is_403,
        reown_non_operator_is_403,
        reown_body_refusals_are_400_and_change_nothing,
        reown_from_anonymous_is_allowed,
    );
}

// ---- selection --------------------------------------------------------------------------

// 12
async fn reown_exact_path_moves_object_and_verbs_on_it() {
    each_backend!(fx, {
        fx.seed().await;
        let resp = fx.op_ok(&fx.acme, false).await;
        assert_eq!(resp["from"], json!("bob"));
        assert_eq!(resp["to"], json!("alice"));
        assert_eq!(resp["path"], json!(fx.acme));
        assert_eq!(resp["subtree"], json!(false));
        assert_eq!(resp["dryRun"], json!(false));
        assert_eq!(resp["objects"], json!(1), "only the object itself: {resp}");
        let mut want = vec![fx.hook(), fx.elev(), fx.v()];
        want.sort();
        assert_eq!(routes(&resp), want, "the verbs on the object and the definitions anchored at it: {resp}");
        assert_eq!(fx.obj_owner(&fx.acme).await, "alice");
        assert_eq!(fx.verb_owner("alice", &fx.v()).await, "alice");
        assert_eq!(fx.verb_owner("alice", &fx.elev()).await, "alice");
        assert_eq!(fx.verb_owner("alice", &fx.hook()).await, "alice", "the pattern hook is anchored at acme");
        // Not selected with subtree:false: the descendant object, and a sibling's definitions.
        assert_eq!(fx.obj_owner(&format!("{}/x", fx.acme)).await, "bob");
        assert_eq!(fx.verb_owner("bob", &format!("{}:v", fx.acmex)).await, "bob");
    });
}

// 13
async fn reown_subtree_moves_descendants_and_pattern_routes() {
    each_backend!(fx, {
        fx.seed().await;
        let resp = fx.op_ok(&fx.acme, true).await;
        let mut want = vec![fx.hook(), fx.elev(), fx.v()];
        want.sort();
        assert_eq!(routes(&resp), want, "the pattern route is under the path as written: {resp}");
        assert_eq!(resp["objects"], json!(2), "acme and acme/x: {resp}");
        assert_eq!(fx.obj_owner(&format!("{}/x", fx.acme)).await, "alice");
        assert_eq!(fx.verb_owner("alice", &fx.hook()).await, "alice");
        // A sibling that merely shares the prefix is not a descendant.
        assert_eq!(fx.obj_owner(&fx.acmex).await, "bob");
        assert_eq!(fx.verb_owner("bob", &format!("{}:v", fx.acmex)).await, "bob");
    });
}

// 14
async fn reown_leaves_other_owners_untouched_and_unreported() {
    each_backend!(fx, {
        fx.seed().await;
        let resp = fx.op_ok(&fx.acme, true).await;
        let carols = format!("{}/carols", fx.acme);
        assert_eq!(fx.obj_owner(&carols).await, "carol", "carol's object is untouched");
        assert_eq!(fx.verb_owner("carol", &format!("{}:cv", fx.acme)).await, "carol", "carol's verb is untouched");
        assert_eq!(resp["objects"], json!(2), "carol's object is not counted: {resp}");
        assert!(!routes(&resp).iter().any(|r| r.ends_with(":cv")), "carol's verb is not reported: {resp}");
        assert!(!resp.to_string().contains("carol"), "and nothing about carol is reported: {resp}");
    });
}

// 15
async fn reown_never_selects_native_verbs() {
    for b in backends() {
        let n = b.name;
        let tag = new_tag();
        let acme = format!("ws{tag}/acme");
        let route = format!("{acme}:nat");
        // A native (embedder-registered) verb owned by bob under the mount.
        let exec = crate::wasm_exec::WasmtimeExecutor::new(b.store.clone()).expect("executor");
        exec.register_native_verb(
            &route,
            crate::wasm_exec::NativeVerbSpec::new(
                crate::wasm_exec::VerbKind::Function,
                crate::policy::Policy {
                    owner: "bob".to_string(),
                    read: vec![crate::policy::Subject::Public],
                    execute: vec![crate::policy::Subject::Public],
                    write: vec![crate::policy::Subject::Owner],
                },
            ),
            Arc::new(|_ctx| Ok(Vec::new())),
        );
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = b.store.clone();
        let st = with_reown_policy(Arc::new(st), &["sub:op"]);
        let put =
            raw(&st, "PUT", &format!("/act/{acme}"), Some(&token("bob")), Some("application/json"), r#"{"k":"v"}"#)
                .await;
        assert_eq!(put.status, StatusCode::CREATED, "[{n}] {}", put.text);
        let before = raw(&st, "GET", &format!("/act/{route}/policy"), Some(&token("bob")), None, "").await;
        assert_eq!(before.json["owner"], json!("bob"), "[{n}] precondition: the native is bob's: {}", before.text);

        let body = json!({"from": "bob", "to": "alice", "path": acme, "subtree": true});
        let r = raw(&st, "POST", "/admin/reown", Some(&token("op")), Some("application/json"), &body.to_string()).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        assert_eq!(r.json["objects"], json!(1), "[{n}] the object moved: {}", r.text);
        assert!(
            !r.text.contains(":nat"),
            "[{n}] a native verb is not a stored deployment, so never reported: {}",
            r.text
        );
        let after = raw(&st, "GET", &format!("/act/{route}/policy"), Some(&token("bob")), None, "").await;
        assert_eq!(after.json["owner"], json!("bob"), "[{n}] and its policy is unchanged: {}", after.text);
        assert_eq!(after.json, before.json, "[{n}] byte for byte");
    }
}

#[test]
fn reown_exact_path_moves_other_selects_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_exact_path_moves_object_and_verbs_on_it,
        reown_subtree_moves_descendants_and_pattern_routes,
        reown_leaves_other_owners_untouched_and_unreported,
        reown_never_selects_native_verbs,
    );
}

// 16
async fn reown_skips_and_counts_secret_slots() {
    let tag = new_tag();
    let ws = format!("ws/s{tag}");
    let slot = format!("{ws}/secrets/key");
    let dir = crate::secrets::test_dirs::private_tempdir();
    let backend = crate::secrets::FileSecretsBackend::open(dir.path().join("secrets.json")).expect("secrets backend");
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    let st = with_secrets(Arc::new(st), "ws/{ws}/secrets/{name}", Arc::new(backend));
    let st = with_reown_policy(st, &["sub:op"]);

    let put =
        raw(&st, "PUT", &format!("/act/{ws}"), Some(&token("bob")), Some("application/json"), r#"{"k":"v"}"#).await;
    assert_eq!(put.status, StatusCode::CREATED, "{}", put.text);
    // Bob's value-less slot under the mount, written as the store holds it.
    let attrs: crate::store::Attrs =
        [("$owner".to_string(), "bob".to_string()), ("version".to_string(), "0".to_string())]
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::from(v)))
            .collect();
    store.put_attrs(&slot, &attrs).expect("seed the slot");

    let body = json!({"from": "bob", "to": "alice", "path": ws, "subtree": true});
    let r = raw(&st, "POST", "/admin/reown", Some(&token("op")), Some("application/json"), &body.to_string()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json["skipped"]["secretSlots"], json!(1), "{}", r.text);
    assert_eq!(r.json["objects"], json!(1), "the workspace object moves, the slot does not: {}", r.text);
    let after = store.get_attrs(&slot).expect("read the slot");
    assert_eq!(after.str_of("$owner"), Some("bob"), "the slot is still bob's: {after:?}");
    let ws_after = store.get_attrs(&ws).expect("read the workspace object");
    assert_eq!(ws_after.str_of("$owner"), Some("alice"));
}

// ---- per-verb effects -------------------------------------------------------------------

// 17
async fn reown_clears_runs_as_and_invoker_grant() {
    each_backend!(fx, {
        fx.seed().await;
        // Preconditions, false after the reown: the verb is elevated and carries the grant.
        let m = fx.meta("bob", &fx.elev()).await;
        assert_eq!(m["verb"]["runsAs"], json!("owner"), "{m}");
        assert_eq!(m["verb"]["invoker"], json!(true), "{m}");
        let r = fx.invoke("carol", &fx.elev()).await;
        let (bob_in_bobs, carol_in_bobs) = (fx.pw("bob", "bob"), fx.pw("bob", "carol"));
        assert!(
            r.text.contains(&format!("\"subj\":\"{bob_in_bobs}\"")),
            "control: the elevated frame acts as bob: {}",
            r.text
        );
        assert!(
            r.text.contains(&format!("\"inv\":\"{carol_in_bobs}\"")),
            "control: the grant exposes the originator: {}",
            r.text
        );

        let resp = fx.op_ok(&fx.acme, false).await;
        let e = entry(&resp, &fx.elev());
        assert_eq!(e["runsAsCleared"], json!(true), "{e}");
        assert_eq!(e["invokerCleared"], json!(true), "{e}");
        assert_eq!(e["paused"], json!(false), "{e}");
        let plain = entry(&resp, &fx.v());
        assert_eq!(plain["runsAsCleared"], json!(false), "a plain verb has nothing to clear: {plain}");
        assert_eq!(plain["invokerCleared"], json!(false), "{plain}");
        assert_eq!(plain["paused"], json!(false), "only a lifecycle hook pauses: {plain}");

        let m = fx.meta("alice", &fx.elev()).await;
        assert!(m["verb"].get("runsAs").is_none(), "no runsAs after the move: {m}");
        assert!(m["verb"].get("invoker").is_none(), "no invoker grant after the move: {m}");
        let asked = fx.invoke("carol", &fx.elev()).await;
        assert_eq!(asked.status, StatusCode::FORBIDDEN, "without the grant the read is refused: {}", asked.text);
        assert!(asked.text.contains(crate::tests::invoker_chain_tests::NO_GRANT), "{}", asked.text);
        let r = fx.invoke_subject("carol", &fx.elev()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(
            r.text.contains(&format!("\"subj\":\"{}\"", fx.pw("alice", "carol"))),
            "now it runs as its caller: {}",
            r.text
        );
        assert!(
            !r.text.contains(&bob_in_bobs) && !r.text.contains(&fx.pw("alice", "alice")),
            "as neither owner: {}",
            r.text
        );
    });
}

// 18
async fn reown_pauses_a_moved_hook() {
    each_backend!(fx, {
        fx.seed().await;
        // Control: the hook fires before the move (so "did not fire" below means something).
        let pre = format!("{}/pre", fx.acme);
        fx.create(&pre).await;
        assert!(fx.fired("bob", "bob", "h", &pre).await, "control: bob's hook fires before the reown");

        let resp = fx.op_ok(&fx.acme, true).await;
        let e = entry(&resp, &fx.hook());
        assert_eq!(e["paused"], json!(true), "{e}");
        assert_eq!(e["runsAsCleared"], json!(false), "{e}");
        let m = fx.meta("alice", &fx.hook()).await;
        assert_eq!(m["paused"], json!(true), "{m}");
        assert!(m["verb"].get("paused").is_none(), "paused is not in verb: {m}");
        let n1 = format!("{}/n1", fx.acme);
        fx.create(&n1).await;
        assert!(!fx.fired_under_any_owner("bob", "h", &n1).await, "the paused hook must not fire as bob");
        assert!(!fx.fired_under_any_owner("alice", "h", &n1).await, "nor as alice");
    });
}

// 19
async fn reown_keeps_actions_deployed_by_and_history() {
    each_backend!(fx, {
        fx.seed().await;
        // A second deploy, so the history ring has an entry to keep.
        let r = fx.deploy("bob", &fx.v(), &marker(&fx.tag, "v", 2), "").await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let pol_before = fx.policy("bob", &fx.v()).await;
        let hist = |who: &'static str| {
            let fx = &fx;
            async move {
                let r =
                    raw(&fx.st, "GET", &format!("/act/{}/history", enc(&fx.v())), Some(fx.tok(who)), None, "").await;
                assert_eq!(r.status, StatusCode::OK, "history as {who}: {}", r.text);
                r.json
            }
        };
        let hist_before = hist("bob").await;
        assert!(
            !hist_before["history"].as_array().expect("history").is_empty(),
            "precondition: there is history: {hist_before}"
        );
        assert_eq!(hist_before["deployedBy"], json!("bob"));

        fx.op_ok(&fx.acme, false).await;

        let mut pol_after = fx.policy("alice", &fx.v()).await;
        assert_eq!(pol_after["owner"], json!("alice"), "{pol_after}");
        let mut pol_b = pol_before.clone();
        pol_after.as_object_mut().unwrap().remove("owner");
        pol_b.as_object_mut().unwrap().remove("owner");
        assert_eq!(pol_after, pol_b, "the actions are kept exactly as they were");
        let hist_after = hist("alice").await;
        assert_eq!(hist_after["history"], hist_before["history"], "no history entry is added or lost");
        assert_eq!(
            hist_after["deployedBy"],
            json!("bob"),
            "deployedBy still names who deployed the code: {hist_after}"
        );
        assert_eq!(hist_after["owner"], json!("alice"));
        assert_eq!(hist_after["sha256"], hist_before["sha256"], "the code is untouched");
    });
}

#[test]
fn reown_skips_counts_runs_moved_actions_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_skips_and_counts_secret_slots,
        reown_clears_runs_as_and_invoker_grant,
        reown_pauses_a_moved_hook,
        reown_keeps_actions_deployed_by_and_history,
    );
}

// 20
async fn reown_new_owner_resumes_the_hook_and_it_runs_as_new_owner() {
    each_backend!(fx, {
        fx.seed().await;
        fx.op_ok(&fx.acme, true).await;
        let n1 = format!("{}/n1", fx.acme);
        fx.create(&n1).await;
        assert_eq!(fx.meta("alice", &fx.hook()).await["paused"], json!(true), "precondition: paused");
        assert!(
            !fx.fired_under_any_owner("bob", "h", &n1).await && !fx.fired_under_any_owner("alice", "h", &n1).await,
            "precondition: not fired"
        );

        // Alice PUTs the hook's code, unchanged.
        let put = raw(
            &fx.st,
            "PUT",
            &format!("/act/{}/code", enc(&fx.hook())),
            Some(&fx.alice),
            Some("text/javascript"),
            &marker(&fx.tag, "h", 1),
        )
        .await;
        assert_eq!(put.status, StatusCode::NO_CONTENT, "{}", put.text);
        assert!(fx.meta("alice", &fx.hook()).await.get("paused").is_none(), "paused is gone");
        let n2 = format!("{}/n2", fx.acme);
        fx.create(&n2).await;
        assert!(fx.fired("alice", "alice", "h", &n2).await, "it runs as alice now");
        assert!(!fx.fired_under_any_owner("bob", "h", &n2).await, "and never as bob");
    });
}

// 21
async fn reown_code_put_keeps_runs_as_off_until_reregistration() {
    each_backend!(fx, {
        fx.seed().await;
        fx.op_ok(&fx.acme, false).await;
        assert!(fx.meta("alice", &fx.elev()).await["verb"].get("runsAs").is_none(), "precondition: cleared");
        // A code PUT does not restore it.
        let put = raw(
            &fx.st,
            "PUT",
            &format!("/act/{}/code", enc(&fx.elev())),
            Some(&fx.alice),
            Some("text/javascript"),
            INVOKER_JS,
        )
        .await;
        assert_eq!(put.status, StatusCode::NO_CONTENT, "{}", put.text);
        let m = fx.meta("alice", &fx.elev()).await;
        assert!(m["verb"].get("runsAs").is_none(), "a code PUT keeps runs_as off: {m}");
        assert!(m["verb"].get("invoker").is_none(), "and the invoker grant: {m}");
        // Re-registration as the owner restores it, because she asks for it.
        let r = fx.deploy("alice", &fx.elev(), INVOKER_JS, "&runs_as=owner&exec=public").await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let m = fx.meta("alice", &fx.elev()).await;
        assert_eq!(m["verb"]["runsAs"], json!("owner"), "{m}");
        let r = fx.invoke_subject("carol", &fx.elev()).await;
        assert!(
            r.text.contains(&format!("\"subj\":\"{}\"", fx.pw("alice", "alice"))),
            "now it acts as its new owner: {}",
            r.text
        );
    });
}

// 22
async fn reown_policy_resave_does_not_resume() {
    each_backend!(fx, {
        fx.seed().await;
        fx.op_ok(&fx.acme, true).await;
        assert_eq!(fx.meta("alice", &fx.hook()).await["paused"], json!(true), "precondition: paused");
        let url = format!("/act/{}/policy", enc(&fx.hook()));
        let g = raw(&fx.st, "GET", &url, Some(&fx.alice), None, "").await;
        assert_eq!(g.status, StatusCode::OK, "{}", g.text);
        let p = raw(&fx.st, "PUT", &url, Some(&fx.alice), Some("application/json"), &g.text).await;
        assert_eq!(p.status, StatusCode::NO_CONTENT, "{}", p.text);
        assert_eq!(fx.meta("alice", &fx.hook()).await["paused"], json!(true), "still paused after a re-save");
    });
}

// 23
async fn reown_old_owner_loses_manage() {
    each_backend!(fx, {
        fx.seed().await;
        // Control: bob manages his own verb.
        let url = format!("/act/{}/policy", enc(&fx.v()));
        let g = raw(&fx.st, "GET", &url, Some(&fx.bob), None, "").await;
        assert_eq!(g.status, StatusCode::OK, "control: {}", g.text);
        fx.op_ok(&fx.acme, false).await;
        let p = raw(&fx.st, "PUT", &url, Some(&fx.bob), Some("application/json"), r#"{"execute":["public"]}"#).await;
        assert_eq!(p.status, StatusCode::FORBIDDEN, "bob's policy PUT: {}", p.text);
        let d = raw(&fx.st, "DELETE", &format!("/act/{}/code", enc(&fx.v())), Some(&fx.bob), None, "").await;
        assert_eq!(d.status, StatusCode::FORBIDDEN, "bob's code DELETE: {}", d.text);
        // Nothing happened to the verb.
        assert_eq!(fx.verb_owner("alice", &fx.v()).await, "alice");
    });
}

#[test]
fn reown_new_owner_keeps_resave_loses_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_new_owner_resumes_the_hook_and_it_runs_as_new_owner,
        reown_code_put_keeps_runs_as_off_until_reregistration,
        reown_policy_resave_does_not_resume,
        reown_old_owner_loses_manage,
    );
}

// 24
async fn reown_unblocks_a_strict_binding_root() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let exec = crate::wasm_exec::WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let st = crate::tests::http_tests::mk_state_bound(
            Arc::new(exec),
            Some(SECRET.to_vec()),
            Default::default(),
            crate::policy::ObjectBinding::Strict,
        );
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = b.store.clone();
        let fx = Fx::with_state(with_reown_policy(Arc::new(st), &["sub:op"]), &runner, None);
        // Public read, so alice's refusal is the binding's and not a hidden object.
        let body = r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#;
        let url = format!("/act/{}", fx.acme);
        let made = raw(&fx.st, "PUT", &url, Some(&fx.bob), Some("application/json"), body).await;
        assert_eq!(made.status, StatusCode::CREATED, "[{n}] bob creates the root: {}", made.text);
        let route = format!("{}:av", fx.acme);
        let before = fx.deploy("alice", &route, &marker(&fx.tag, "a", 1), "").await;
        assert_eq!(
            before.status,
            StatusCode::FORBIDDEN,
            "[{n}] strict: alice cannot deploy under bob's root: {}",
            before.text
        );
        fx.op_ok(&fx.acme, false).await;
        let after = fx.deploy("alice", &route, &marker(&fx.tag, "a", 1), "").await;
        assert_eq!(after.status, StatusCode::CREATED, "[{n}] the root is hers now: {}", after.text);
    }
}

// ---- per-object effects -----------------------------------------------------------------

// 25
async fn reown_object_move_fires_no_hook() {
    each_backend!(fx, {
        fx.seed().await;
        // Carol's own onChange hook on the pattern. Carol's hook is NOT moved (it is hers), so
        // if reown wrote through the data plane it would run for `acme/x` and `acme`.
        let change = format!("{}/{{id}}:onChange", fx.acme);
        fx.deploy_ok("carol", &change, &marker(&fx.tag, "c", 1), "").await;
        // Control: a data-plane change of one of carol's objects fires the hook and publishes.
        let carols = format!("{}/carols", fx.acme);
        assert_eq!(fx.put_obj("carol", &carols).await, StatusCode::NO_CONTENT);
        assert!(
            fx.fired("carol", "carol", "c", &carols).await,
            "control: the onChange hook fires for a data-plane change"
        );

        let x = format!("{}/x", fx.acme);
        let resp = fx.op_ok(&fx.acme, true).await;
        assert_eq!(resp["objects"], json!(2), "{resp}");
        assert_eq!(fx.obj_owner(&x).await, "alice");
        assert!(!fx.fired_under_any_owner("carol", "c", &x).await, "no hook ran for the moved object");
        // NOTE: "publishes no event" (ADR-0111 D3) is NOT pinned here. A data-plane PUT publishes
        // no event on this base (events come from verbs' `publish` and from deletes, through the
        // executor's own bus), so there is no control that proves an observer would see one.
    });
}

// 25b
/// ADR-0111 D3: an object reown publishes no event (`$owner` is not part of the representation).
async fn reown_publishes_no_event() {
    each_backend!(fx, {
        fx.seed().await;
        let mut rx = fx.st.event_bus.tap_subscribe();
        // Control: the tap observes a publish on the shared bus (the one a reown would use).
        let x = format!("{}/x", fx.acme);
        fx.st.event_bus.publish(&x, "onChange", "{}");
        assert!(rx.try_recv().is_ok(), "control: the tap observes a published event");
        while rx.try_recv().is_ok() {}
        let resp = fx.op_ok(&fx.acme, true).await;
        assert_eq!(resp["objects"], json!(2), "precondition: objects moved: {resp}");
        assert_eq!(fx.obj_owner(&x).await, "alice");
        assert!(rx.try_recv().is_err(), "a reown must publish no event");
    });
}

// ---- the whole call ---------------------------------------------------------------------

// 26
async fn reown_is_idempotent_on_retry() {
    each_backend!(fx, {
        fx.seed().await;
        let first = fx.op_ok(&fx.acme, true).await;
        assert_eq!(first["objects"], json!(2), "precondition: the first call moved things: {first}");
        let second = fx.op_ok(&fx.acme, true).await;
        assert_eq!(second["verbs"], json!([]), "{second}");
        assert_eq!(second["objects"], json!(0), "{second}");
    });
}

#[test]
fn reown_unblocks_strict_move_event_idempotent_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_unblocks_a_strict_binding_root,
        reown_object_move_fires_no_hook,
        reown_publishes_no_event,
        reown_is_idempotent_on_retry,
    );
}

// 27
async fn reown_response_is_sorted() {
    each_backend!(fx, {
        fx.seed().await;
        let resp = fx.op_ok(&fx.acme, true).await;
        let got = routes(&resp);
        assert!(got.len() >= 3, "precondition: several verbs: {resp}");
        let mut sorted = got.clone();
        sorted.sort();
        assert_eq!(got, sorted, "verbs are sorted by route");
    });
}

// 28
async fn reown_dry_run_changes_nothing_and_matches_the_real_shape() {
    each_backend!(fx, {
        fx.seed().await;
        let dry = fx.op_reown(&fx.acme, true, true).await;
        assert_eq!(dry.status, StatusCode::OK, "{}", dry.text);
        assert_eq!(dry.json["dryRun"], json!(true), "{}", dry.text);
        // Nothing changed.
        assert_eq!(fx.obj_owner(&fx.acme).await, "bob");
        assert_eq!(fx.obj_owner(&format!("{}/x", fx.acme)).await, "bob");
        assert_eq!(fx.verb_owner("bob", &fx.elev()).await, "bob");
        assert_eq!(fx.meta("bob", &fx.elev()).await["verb"]["runsAs"], json!("owner"), "still elevated");
        assert!(fx.meta("bob", &fx.hook()).await.get("paused").is_none(), "no hook paused");
        let pre = format!("{}/pre", fx.acme);
        fx.create(&pre).await;
        assert!(fx.fired("bob", "bob", "h", &pre).await, "bob's hook still fires");
        // The real call has the same shape and values, except `dryRun`.
        let real = fx.op_ok(&fx.acme, true).await;
        let mut d = dry.json.clone();
        let mut r = real.clone();
        d.as_object_mut().unwrap().remove("dryRun");
        r.as_object_mut().unwrap().remove("dryRun");
        // `pre` is carol's object, so it is in neither response; the two must be equal.
        assert_eq!(d, r, "the dry run reports exactly what the real call then does");
        assert_eq!(real["dryRun"], json!(false));
    });
}

/// A store that fails exactly one `put_attrs`: the `n`-th since [`FailStore::arm`].
pub(crate) struct FailStore {
    inner: Arc<dyn Store>,
    countdown: AtomicI64,
    /// While set, every read of the deployment table fails.
    fail_deployments: std::sync::atomic::AtomicBool,
}

impl FailStore {
    pub(crate) fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self { inner, countdown: AtomicI64::new(0), fail_deployments: Default::default() })
    }
    pub(crate) fn fail_deployments(&self, on: bool) {
        self.fail_deployments.store(on, Ordering::SeqCst);
    }
    fn arm(&self, n: i64) {
        self.countdown.store(n, Ordering::SeqCst);
    }
}

impl Store for FailStore {
    fn put_blob(&self, a: &str, b: &[u8]) -> std::io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> std::io::Result<()> {
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> std::io::Result<crate::store::Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn discard_writer_temp(&self, pid: u32) -> std::io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn recount_blob_refs(&self) -> std::io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> std::io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> std::io::Result<crate::store::BlobRead> {
        self.inner.get_blob_bounded(a, max)
    }
    fn put_deployment(&self, r: &crate::store::DeploymentRecord) -> std::io::Result<()> {
        self.inner.put_deployment(r)
    }
    fn deployments(&self) -> std::io::Result<Vec<crate::store::DeploymentRecord>> {
        if self.fail_deployments.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected deployments read failure"));
        }
        self.inner.deployments()
    }
    fn delete_deployment(&self, r: &str) -> std::io::Result<()> {
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn get_attrs(&self, p: &str) -> std::io::Result<crate::store::Attrs> {
        self.inner.get_attrs(p)
    }
    fn put_attrs(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        if self.countdown.load(Ordering::SeqCst) > 0 && self.countdown.fetch_sub(1, Ordering::SeqCst) == 1 {
            return Err(std::io::Error::other("injected store failure"));
        }
        self.inner.put_attrs(p, a)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        // Reown writes through the owner move; the injected fault applies to it as to a plain put.
        if self.countdown.load(Ordering::SeqCst) > 0 && self.countdown.fetch_sub(1, Ordering::SeqCst) == 1 {
            return Err(std::io::Error::other("injected store failure"));
        }
        self.inner.put_attrs_owner_move(p, a)
    }
    fn delete_attrs(&self, p: &str) -> std::io::Result<()> {
        self.inner.delete_attrs(p)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_batch(&self, w: &[(String, crate::store::Attrs)]) -> std::io::Result<()> {
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, crate::store::Attrs)], d: &[String]) -> std::io::Result<()> {
        self.inner.put_delete_batch(w, d)
    }
    fn recount_owner_objects(&self) -> std::io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> std::io::Result<Vec<String>> {
        self.inner.list_objects()
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> std::io::Result<(Vec<String>, Option<String>)> {
        self.inner.object_children(parent, after, limit)
    }
    fn probe_foreign_descendant(
        &self,
        prefix: &str,
        owner: Option<&str>,
        bound: usize,
    ) -> std::io::Result<crate::store::Probe> {
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn put_registration(&self, r: &crate::store::RegistrationRecord) -> std::io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &crate::store::RegistrationRecord, cap: usize) -> std::io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> std::io::Result<Vec<crate::store::RegistrationRecord>> {
        self.inner.registrations()
    }
    fn registration_present_shared(&self, id: &str) -> std::io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn put_grant(&self, r: &crate::store::GrantRecord) -> std::io::Result<()> {
        self.inner.put_grant(r)
    }
    fn create_grant_record(
        &self,
        r: &crate::store::GrantRecord,
        now: u64,
        prune: usize,
        cap: usize,
    ) -> std::io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(
        &self,
        id: &str,
        now: u64,
        r: Option<&crate::store::SecretRotation>,
    ) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.consume_client_code(h)
    }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> std::io::Result<bool> {
        self.inner.set_initial_secret(id, now, h)
    }
    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        p: &crate::store::GrantPatch,
    ) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> std::io::Result<Vec<crate::store::GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn grants_of_subject(&self, s: &str) -> std::io::Result<Vec<crate::store::GrantRecord>> {
        self.inner.grants_of_subject(s)
    }
    fn exchanged_grants_for_actor(&self, a: &str) -> std::io::Result<Vec<crate::store::GrantRecord>> {
        self.inner.exchanged_grants_for_actor(a)
    }
    fn grants_for_actor(&self, a: &str) -> std::io::Result<Vec<crate::store::GrantRecord>> {
        self.inner.grants_for_actor(a)
    }
    fn wipe_all(&self) -> std::io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_page_token_key()
    }
    fn load_identity_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_identity_key()
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.put_identity_key(key, replace)
    }
    fn identity_key_id(&self) -> std::io::Result<Option<[u8; 32]>> {
        self.inner.identity_key_id()
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> std::io::Result<()> {
        self.inner.put_identity_key_id(id)
    }
    fn identity_mode(&self) -> std::io::Result<Option<crate::identity::IdentityMode>> {
        self.inner.identity_mode()
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> std::io::Result<()> {
        self.inner.put_identity_mode(mode)
    }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

// 29
async fn reown_partial_failure_is_500_with_counts() {
    let Some(runner) = have_runner() else { return };
    let fs = FailStore::new(Arc::new(MemStore::new()));
    let fx = Fx::on(fs.clone(), &runner, None);
    fx.seed().await;
    let x = format!("{}/x", fx.acme);
    // Verbs go first (deployment records), then objects in sorted order: `acme`, then `acme/x`.
    // Fail the second object write.
    fs.arm(2);
    let r = fx.op_reown(&fx.acme, true, false).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);
    // The counts already done ride in the body: the three verbs, and one object.
    assert_eq!(r.json["objects"], json!(1), "counts done so far: {}", r.text);
    assert_eq!(r.json["verbs"].as_array().map(Vec::len), Some(3), "counts done so far: {}", r.text);
    fs.arm(0);
    assert_eq!(fx.obj_owner(&fx.acme).await, "alice", "the first object moved");
    assert_eq!(fx.obj_owner(&x).await, "bob", "the failed one did not");
    // A retry completes the move: the `from` filter skips what already moved.
    let retry = fx.op_ok(&fx.acme, true).await;
    assert_eq!(retry["objects"], json!(1), "{retry}");
    assert_eq!(retry["verbs"], json!([]), "{retry}");
    assert_eq!(fx.obj_owner(&x).await, "alice");
}

// 30
async fn reown_is_visible_to_a_peer_after_reload_route() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let a = Fx::on(b.store.clone(), &runner, None);
        a.seed().await;
        // Node B loads its registry from the shared store, after the seed.
        let peer = a.peer();
        a.op_ok(&a.acme, true).await;
        for route in [a.hook(), a.elev()] {
            peer.st.exec.reload_route(&route);
        }
        assert_eq!(peer.verb_owner("alice", &a.hook()).await, "alice", "[{}] node B sees the new owner", b.name);
        assert_eq!(peer.meta("alice", &a.hook()).await["paused"], json!(true), "[{}] and paused", b.name);
        let m = peer.meta("alice", &a.elev()).await;
        assert!(m["verb"].get("runsAs").is_none(), "[{}] and no runsAs: {m}", b.name);
        // The peer does not fire the paused hook either.
        let n1 = format!("{}/n1", a.acme);
        peer.create(&n1).await;
        assert!(
            !peer.fired_under_any_owner("bob", "h", &n1).await,
            "[{}] node B must not fire the paused hook",
            b.name
        );
    }
}

#[test]
fn reown_response_sorted_changes_failure_visible_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_response_is_sorted,
        reown_dry_run_changes_nothing_and_matches_the_real_shape,
        reown_partial_failure_is_500_with_counts,
        reown_is_visible_to_a_peer_after_reload_route,
    );
}

// ---- the review notes (Task B review, F3) -----------------------------------------------

// 31
/// `/admin/reown` takes the same per-verb critical section (ADR-0108 D11) as the policy `PUT`:
/// a reown racing owner policy writes on the same verb leaves a coherent record. The old owner's
/// writes either land before the move (and the new owner then holds that policy) or are refused
/// `403` after it. A lost update would leave the OLD owner on the record after a 200 reown, or a
/// policy PUT answering 204 for a verb the old owner no longer holds.
async fn reown_and_policy_put_serialize_on_the_verb() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Arc::new(Fx::on(b.store.clone(), &runner, None));
        fx.seed().await;
        let url = format!("/act/{}/policy", enc(&fx.v()));
        let mut writers = Vec::new();
        for i in 0..8 {
            let fx = fx.clone();
            let url = url.clone();
            writers.push(tokio::spawn(async move {
                let body = if i % 2 == 0 { r#"{"execute":["public"]}"# } else { r#"{"execute":["owner"]}"# };
                raw(&fx.st, "PUT", &url, Some(&fx.bob), Some("application/json"), body).await.status
            }));
        }
        let reown = fx.op_reown(&fx.acme, false, false).await;
        assert_eq!(
            reown.status,
            StatusCode::OK,
            "[{n}] a Conflict inside set_policy must never surface as a 500: {}",
            reown.text
        );
        for w in writers {
            let s = w.await.expect("join");
            assert!(
                s == StatusCode::NO_CONTENT || s == StatusCode::FORBIDDEN,
                "[{n}] a policy PUT racing the reown is 204 (before it) or 403 (after it), never {s}"
            );
        }
        // The move stuck: bob's writes cannot have restored the old owner.
        assert_eq!(
            fx.verb_owner("alice", &fx.v()).await,
            "alice",
            "[{n}] the reown is not lost to a racing policy PUT"
        );
        let p = raw(&fx.st, "PUT", &url, Some(&fx.bob), Some("application/json"), r#"{"execute":["public"]}"#).await;
        assert_eq!(p.status, StatusCode::FORBIDDEN, "[{n}] after the reown bob is refused: {}", p.text);
    }
}

// 32
/// A `set_policy` conflict (the executor refuses a write whose record changed underneath it)
/// must never surface from the reown as a 500: the reown re-reads the record under the verb
/// lock, so a concurrent redeploy by `from` is moved (it won) or skipped (the reown won). Drives
/// redeploys and the reown at once and asserts the call stays 200.
async fn reown_racing_a_redeploy_never_500s() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Arc::new(Fx::on(b.store.clone(), &runner, None));
        fx.seed().await;
        let mut writers = Vec::new();
        for i in 0..6u32 {
            let fx = fx.clone();
            writers.push(tokio::spawn(async move {
                fx.deploy("bob", &fx.v(), &marker(&fx.tag, "v", 10 + i), "").await.status
            }));
        }
        let reown = fx.op_reown(&fx.acme, false, false).await;
        assert_eq!(reown.status, StatusCode::OK, "[{n}] {}", reown.text);
        for w in writers {
            let s = w.await.expect("join");
            assert!(
                s == StatusCode::CREATED || s == StatusCode::FORBIDDEN,
                "[{n}] a redeploy racing the reown is 201 (it won) or 403 (it lost), never {s}"
            );
        }
        assert_eq!(fx.verb_owner("alice", &fx.v()).await, "alice", "[{n}] whoever won, the move stuck");
        // A retry is idempotent and also 200.
        let again = fx.op_reown(&fx.acme, false, false).await;
        assert_eq!(again.status, StatusCode::OK, "[{n}] {}", again.text);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reown_and_policy_redeploy_cases() {
    crate::tests::test_support::run_async_cases!(
        reown_and_policy_put_serialize_on_the_verb,
        reown_racing_a_redeploy_never_500s,
    );
}

// ---- C4 fix round 1: I1, I2, m1, m3, m4, m5, m7 ---------------------------
//
// Test 25's vacuous "nor for the root" clause was removed in this round (m8):
// `acme/{id}:onChange` can never resolve for the object `acme` itself.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use tracing_subscriber::layer::SubscriberExt;

use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::executors::{ExactRegistration, Executor, ObjectRepr, ReownVerbOutcome};
use crate::telemetry::test_capture::CaptureLayer;
use crate::wasm_exec::{DeployError, DeployInfo, DeployOptions, InvokeError, VerbKind, WasmtimeExecutor};

/// A store that injects the faults the verb path needs and `FailStore` cannot:
/// - `fail_blob`: every `get_blob` is an `Err`;
/// - `dep_reads_ok`: `-1` is off; `n >= 0` lets `n` deployment reads (`deployments` or
///   `deployment`) succeed and fails every one after that;
/// - the gate: once armed, the first `put_attrs` signals `started` and blocks until opened.
struct ProbeStore {
    inner: Arc<dyn Store>,
    fail_blob: std::sync::atomic::AtomicBool,
    dep_reads_ok: AtomicI64,
    gate_armed: std::sync::atomic::AtomicBool,
    gate_started: std::sync::atomic::AtomicBool,
    gate_open: std::sync::atomic::AtomicBool,
    /// One-shot `put_deployment` fault: 0 off, 1 commit then return an error (a lost COMMIT ack),
    /// 2 return an error without committing.
    put_dep_fault: AtomicI64,
    /// Every `put_attrs` panics (a store bug on the blocking pool).
    panic_attrs: std::sync::atomic::AtomicBool,
    /// One-shot: the next point read returns the record as a LEGACY one (no source binding) and
    /// the next blob read returns bytes that are not a component, so indexing it fails once.
    legacy_next: std::sync::atomic::AtomicBool,
    junk_blob_next: std::sync::atomic::AtomicBool,
}

impl ProbeStore {
    fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_blob: Default::default(),
            dep_reads_ok: AtomicI64::new(-1),
            gate_armed: Default::default(),
            gate_started: Default::default(),
            gate_open: Default::default(),
            put_dep_fault: AtomicI64::new(0),
            panic_attrs: Default::default(),
            legacy_next: Default::default(),
            junk_blob_next: Default::default(),
        })
    }
    fn dep_read(&self) -> std::io::Result<()> {
        let n = self.dep_reads_ok.load(Ordering::SeqCst);
        if n < 0 {
            return Ok(());
        }
        if n == 0 {
            return Err(std::io::Error::other("injected deployment read failure"));
        }
        self.dep_reads_ok.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
}

impl Store for ProbeStore {
    fn put_blob(&self, a: &str, b: &[u8]) -> std::io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> std::io::Result<()> {
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> std::io::Result<crate::store::Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn discard_writer_temp(&self, pid: u32) -> std::io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn recount_blob_refs(&self) -> std::io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> std::io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> std::io::Result<crate::store::BlobRead> {
        if self.fail_blob.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected blob read failure"));
        }
        if self.junk_blob_next.swap(false, Ordering::SeqCst) {
            return Ok(crate::store::BlobRead::Found(b"not a wasm component".to_vec()));
        }
        self.inner.get_blob_bounded(a, max)
    }
    fn put_deployment(&self, r: &crate::store::DeploymentRecord) -> std::io::Result<()> {
        match self.put_dep_fault.swap(0, Ordering::SeqCst) {
            1 => {
                self.inner.put_deployment(r)?;
                Err(std::io::Error::other("injected: committed, acknowledgement lost"))
            }
            2 => Err(std::io::Error::other("injected: write refused")),
            _ => self.inner.put_deployment(r),
        }
    }
    fn deployments(&self) -> std::io::Result<Vec<crate::store::DeploymentRecord>> {
        self.dep_read()?;
        self.inner.deployments()
    }
    fn deployment(&self, route: &str) -> std::io::Result<Option<crate::store::DeploymentRecord>> {
        self.dep_read()?;
        let mut rec = self.inner.deployment(route)?;
        if let Some(r) = rec.as_mut() {
            if self.legacy_next.swap(false, Ordering::SeqCst) {
                r.source_sha256 = None;
                r.imports.clear();
                self.junk_blob_next.store(true, Ordering::SeqCst);
            }
        }
        Ok(rec)
    }
    fn delete_deployment(&self, r: &str) -> std::io::Result<()> {
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn get_attrs(&self, p: &str) -> std::io::Result<crate::store::Attrs> {
        self.inner.get_attrs(p)
    }
    fn put_attrs(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        if self.panic_attrs.load(Ordering::SeqCst) {
            panic!("injected: the store panicked in put_attrs");
        }
        if self.gate_armed.swap(false, Ordering::SeqCst) {
            self.gate_started.store(true, Ordering::SeqCst);
            let t0 = std::time::Instant::now();
            while !self.gate_open.load(Ordering::SeqCst) && t0.elapsed() < std::time::Duration::from_secs(30) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        self.inner.put_attrs(p, a)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        // Reown writes through the owner move; the injected panic and gate apply to it as to a plain put.
        if self.panic_attrs.load(Ordering::SeqCst) {
            panic!("injected: the store panicked in put_attrs");
        }
        if self.gate_armed.swap(false, Ordering::SeqCst) {
            self.gate_started.store(true, Ordering::SeqCst);
            let t0 = std::time::Instant::now();
            while !self.gate_open.load(Ordering::SeqCst) && t0.elapsed() < std::time::Duration::from_secs(30) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        self.inner.put_attrs_owner_move(p, a)
    }
    fn delete_attrs(&self, p: &str) -> std::io::Result<()> {
        self.inner.delete_attrs(p)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_batch(&self, w: &[(String, crate::store::Attrs)]) -> std::io::Result<()> {
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, crate::store::Attrs)], d: &[String]) -> std::io::Result<()> {
        self.inner.put_delete_batch(w, d)
    }
    fn recount_owner_objects(&self) -> std::io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> std::io::Result<Vec<String>> {
        self.inner.list_objects()
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> std::io::Result<(Vec<String>, Option<String>)> {
        self.inner.object_children(parent, after, limit)
    }
    fn probe_foreign_descendant(
        &self,
        prefix: &str,
        owner: Option<&str>,
        bound: usize,
    ) -> std::io::Result<crate::store::Probe> {
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn put_registration(&self, r: &crate::store::RegistrationRecord) -> std::io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &crate::store::RegistrationRecord, cap: usize) -> std::io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> std::io::Result<Vec<crate::store::RegistrationRecord>> {
        self.inner.registrations()
    }
    fn registration_present_shared(&self, id: &str) -> std::io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn put_grant(&self, r: &crate::store::GrantRecord) -> std::io::Result<()> {
        self.inner.put_grant(r)
    }
    fn create_grant_record(
        &self,
        r: &crate::store::GrantRecord,
        now: u64,
        prune: usize,
        cap: usize,
    ) -> std::io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(
        &self,
        id: &str,
        now: u64,
        r: Option<&crate::store::SecretRotation>,
    ) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.consume_client_code(h)
    }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> std::io::Result<bool> {
        self.inner.set_initial_secret(id, now, h)
    }
    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        p: &crate::store::GrantPatch,
    ) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> std::io::Result<Vec<crate::store::GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn grants_of_subject(&self, s: &str) -> std::io::Result<Vec<crate::store::GrantRecord>> {
        self.inner.grants_of_subject(s)
    }
    fn exchanged_grants_for_actor(&self, a: &str) -> std::io::Result<Vec<crate::store::GrantRecord>> {
        self.inner.exchanged_grants_for_actor(a)
    }
    fn grants_for_actor(&self, a: &str) -> std::io::Result<Vec<crate::store::GrantRecord>> {
        self.inner.grants_for_actor(a)
    }
    fn wipe_all(&self) -> std::io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_page_token_key()
    }
    fn load_identity_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_identity_key()
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.put_identity_key(key, replace)
    }
    fn identity_key_id(&self) -> std::io::Result<Option<[u8; 32]>> {
        self.inner.identity_key_id()
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> std::io::Result<()> {
        self.inner.put_identity_key_id(id)
    }
    fn identity_mode(&self) -> std::io::Result<Option<crate::identity::IdentityMode>> {
        self.inner.identity_mode()
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> std::io::Result<()> {
        self.inner.put_identity_mode(mode)
    }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

/// A coordinator that records `notify_registry_change` (the in-process one is a no-op), and
/// delegates everything else to a real in-process coordinator.
struct RecCoord {
    inner: InProcessCoordinator,
    notes: std::sync::Mutex<Vec<String>>,
}

impl RecCoord {
    fn new(store: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self { inner: InProcessCoordinator::new(store).expect("coordinator"), notes: Default::default() })
    }
    fn notes(&self) -> Vec<String> {
        self.notes.lock().unwrap().clone()
    }
    fn clear(&self) {
        self.notes.lock().unwrap().clear();
    }
}

impl Coordinator for RecCoord {
    fn lock_for(&self, key: &str) -> Arc<std::sync::Mutex<()>> {
        self.inner.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.inner.stripe_of(key)
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        self.inner.with_locks(keys, body)
    }
    fn claim_schedule(&self, rec: &crate::store::RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        self.inner.claim_schedule(rec, prev)
    }
    fn claim_subscription_fire(&self, id: &str, seq: u64) -> bool {
        self.inner.claim_subscription_fire(id, seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.notes.lock().unwrap().push(route.to_string());
        self.inner.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.inner.notify_registration_change()
    }
}

/// An auth-on, reown-on state over `exec`/`store`, with `coord` as BOTH the executor's and the
/// state's coordinator when given (the harness otherwise builds two separate instances).
fn state_with(exec: Arc<dyn Executor>, store: Arc<dyn Store>, coord: Option<Arc<dyn Coordinator>>) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    if let Some(c) = coord {
        st.coordinator = c;
    }
    with_reown_policy(Arc::new(st), &["sub:op"])
}

/// An [`Executor`] that delegates to a real one, except that `set_policy` answers
/// `Some(Err(Conflict))` while `conflict` is set (the answer the real executor gives when a
/// reown lands between a policy PUT's owner read and its write).
struct ConflictExec {
    inner: WasmtimeExecutor,
    conflict: std::sync::atomic::AtomicBool,
}

impl Executor for ConflictExec {
    fn identity_disclosed(&self) -> bool {
        self.inner.identity_disclosed()
    }
    fn lookup_note(&self) -> u64 {
        self.inner.lookup_note()
    }
    fn miss_refusal(&self, note: u64) -> Option<InvokeError> {
        self.inner.miss_refusal(note)
    }
    fn verb_creation_gate(&self, route: &str, owner: &str) -> Result<(), crate::quota::VerbCapRefusal> {
        self.inner.verb_creation_gate(route, owner)
    }
    fn deploy(&self, route: &str, wasm: &[u8], opts: DeployOptions) -> Result<DeployInfo, DeployError> {
        self.inner.deploy(route, wasm, opts)
    }
    fn deploy_source(&self, route: &str, source: &[u8], opts: DeployOptions) -> Result<DeployInfo, DeployError> {
        self.inner.deploy_source(route, source, opts)
    }
    fn withdraw_script_runtime(&self, mt: &str) {
        self.inner.withdraw_script_runtime(mt)
    }
    fn register_script_runtime(&self, mt: &str, wasm: &[u8]) -> Result<String, crate::wasm_exec::RunnerRegisterError> {
        self.inner.register_script_runtime(mt, wasm)
    }
    fn prepare_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: &DeployOptions,
    ) -> Result<crate::wasm_exec::PreparedDeploy, DeployError> {
        self.inner.prepare_deploy(route, bytes, want_wasm, opts)
    }
    fn commit_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        prepared: crate::wasm_exec::PreparedDeploy,
        opts: DeployOptions,
    ) -> Result<DeployInfo, DeployError> {
        self.inner.commit_deploy(route, bytes, prepared, opts)
    }
    fn replay_floor(&self, topic: &str) -> Result<u64, InvokeError> {
        self.inner.replay_floor(topic)
    }
    fn judged_topic_read(
        &self,
        topic: &str,
        reader: Option<&crate::auth::Principal>,
        dated: bool,
        first: &mut dyn FnMut(),
    ) -> Result<crate::executors::TopicRead, crate::InvokeError> {
        self.inner.judged_topic_read(topic, reader, dated, first)
    }
    fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &crate::auth::Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvokeError> {
        self.inner.invoke(route, required, principal, input)
    }
    fn invoke_http(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &crate::auth::Principal,
        input: Vec<u8>,
        entry: crate::http_verb::frame::HttpEntry,
    ) -> Result<crate::http_verb::frame::HttpOutcome, InvokeError> {
        self.inner.invoke_http(route, required, principal, input, entry)
    }
    fn descriptors(&self) -> Vec<crate::registry::VerbInfo> {
        self.inner.descriptors()
    }
    fn script_languages(&self) -> Vec<String> {
        self.inner.script_languages()
    }
    fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        self.inner.resolve_kind(route)
    }
    fn resolve_defining_route(&self, route: &str) -> Option<String> {
        self.inner.resolve_defining_route(route)
    }
    fn query_refusal(
        &self,
        route: &str,
        required: crate::wasm_exec::VerbKind,
        principal: &crate::auth::Principal,
        account: &crate::http_verb::webhook::account::CostAccount,
        q: &crate::query_params::ParsedQuery,
    ) -> Option<crate::wasm_exec::InvokeError> {
        self.inner.query_refusal(route, required, principal, account, q)
    }
    fn verb_policy(&self, route: &str) -> Option<crate::policy::Policy> {
        self.inner.verb_policy(route)
    }
    fn verb_registration_at(&self, route: &str) -> Option<ExactRegistration> {
        self.inner.verb_registration_at(route)
    }
    fn native_write_conflict(
        &self,
        route: &str,
        write: crate::registry::NativeWrite,
    ) -> Option<crate::registry::NativeConflict> {
        self.inner.native_write_conflict(route, write)
    }
    fn try_verb_code(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String)>> {
        self.inner.try_verb_code(route)
    }
    fn try_verb_source(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String, String)>> {
        self.inner.try_verb_source(route)
    }
    fn try_verb_history(&self, route: &str) -> std::io::Result<Option<crate::store::DeploymentRecord>> {
        self.inner.try_verb_history(route)
    }
    fn verb_info(&self, route: &str) -> Option<crate::registry::VerbInfo> {
        self.inner.verb_info(route)
    }
    fn set_advertised_features(&self, features: std::sync::Arc<std::collections::BTreeSet<String>>) {
        self.inner.set_advertised_features(features)
    }
    fn advertised_features(&self) -> Option<std::sync::Arc<std::collections::BTreeSet<String>>> {
        self.inner.advertised_features()
    }
    fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
        by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.replace_code(route, wasm, by, via, hint)
    }
    fn replace_source(
        &self,
        route: &str,
        source: &[u8],
        mt: &str,
        by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.replace_source(route, source, mt, by, via, hint)
    }
    fn code_target(&self, route: &str) -> std::io::Result<Option<crate::wasm_exec::CodeTarget>> {
        self.inner.code_target(route)
    }
    fn prepare_override(
        &self,
        from: &crate::wasm_exec::InheritedDefinition,
        copy: &crate::wasm_exec::OverrideWrite,
        bytes: &[u8],
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_override(from, copy, bytes)
    }
    fn commit_override(
        &self,
        from: &crate::wasm_exec::InheritedDefinition,
        copy: &crate::wasm_exec::OverrideWrite,
        bytes: &[u8],
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Result<crate::wasm_exec::Overridden, DeployError> {
        self.inner.commit_override(from, copy, bytes, hint)
    }
    fn prepare_replace(
        &self,
        route: &str,
        bytes: &[u8],
        mt: Option<&str>,
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_replace(route, bytes, mt)
    }
    fn prepare_rollback(
        &self,
        route: &str,
        sha: &str,
        src: Option<&str>,
        mt: Option<&str>,
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_rollback(route, sha, src, mt)
    }
    fn set_policy(
        &self,
        route: &str,
        policy: crate::policy::Policy,
        by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<Result<(), DeployError>> {
        if self.conflict.load(Ordering::SeqCst) {
            return Some(Err(DeployError::Conflict("a verb's owner cannot be changed (ownership is fixed)".into())));
        }
        self.inner.set_policy(route, policy, by, via)
    }
    fn verb_props(&self, route: &str) -> Option<Vec<crate::store::PropertyDefRecord>> {
        self.inner.verb_props(route)
    }
    fn set_properties(
        &self,
        route: &str,
        props: Vec<crate::store::PropertyDefRecord>,
        writer: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<Result<crate::executors::PropsWrite, DeployError>> {
        self.inner.set_properties(route, props, writer, via)
    }
    fn visit_property_overlaps(
        &self,
        rec: &crate::store::DeploymentRecord,
        visit: &mut dyn FnMut(crate::executors::DeclarationOverlap),
    ) -> std::io::Result<()> {
        self.inner.visit_property_overlaps(rec, visit)
    }
    fn reown(&self, route: &str, from: &str, to: &str) -> Option<Result<ReownVerbOutcome, DeployError>> {
        self.inner.reown(route, from, to)
    }
    fn rollback(
        &self,
        route: &str,
        sha: &str,
        src: Option<&str>,
        mt: Option<&str>,
        by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.rollback(route, sha, src, mt, by, via, hint)
    }
    fn remove(&self, route: &str) -> Option<Result<(), DeployError>> {
        self.inner.remove(route)
    }
    fn reload_route(&self, route: &str) {
        self.inner.reload_route(route)
    }
    fn refresh_held(&self, route: &str) -> std::io::Result<()> {
        self.inner.refresh_held(route)
    }
    fn refresh_definitions(&self, route: &str) -> std::io::Result<()> {
        self.inner.refresh_definitions(route)
    }
    fn reload_all(&self) {
        self.inner.reload_all()
    }
    fn reset(&self) -> Result<(), InvokeError> {
        self.inner.reset()
    }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        self.inner.checkpoint(dest)
    }
    fn object_get(&self, p: &str, who: &crate::auth::Principal) -> Option<crate::store::Attrs> {
        self.inner.object_get(p, who)
    }
    fn object_get_checked(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> std::result::Result<Option<crate::store::Attrs>, crate::wasm_exec::InvokeError> {
        self.inner.object_get_checked(p, who)
    }
    fn object_get_withheld(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> std::result::Result<
        Option<(crate::store::Attrs, Vec<crate::wasm_exec::Withheld>)>,
        crate::wasm_exec::InvokeError,
    > {
        self.inner.object_get_withheld(p, who)
    }
    fn object_put(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        incoming: crate::store::Attrs,
        pre: Option<crate::Preconditions>,
    ) -> Result<bool, InvokeError> {
        self.inner.object_put(p, who, incoming, pre)
    }
    fn object_put_origin(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        incoming: crate::store::Attrs,
        removals: std::collections::BTreeSet<String>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<bool, InvokeError> {
        self.inner.object_put_origin(p, who, incoming, removals, pre, origin)
    }
    fn query_objects(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        who: &crate::auth::Principal,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), crate::PageTokenError> {
        self.inner.query_objects(prefix, order_by, descending, predicate, limit, token, who)
    }
    fn object_put_blob_origin(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        ct: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<bool, InvokeError> {
        self.inner.object_put_blob_origin(p, who, ct, bytes, pre, origin)
    }
    fn object_access(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> Result<Option<crate::executors::ObjectAccess>, InvokeError> {
        self.inner.object_access(p, who)
    }
    fn object_provenance(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> Result<Option<serde_json::Value>, InvokeError> {
        self.inner.object_provenance(p, who)
    }
    fn object_get_blob_checked(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> Result<Option<(String, Vec<u8>)>, InvokeError> {
        self.inner.object_get_blob_checked(p, who)
    }
    fn object_directly_readable_checked(&self, p: &str, who: &crate::auth::Principal) -> Result<bool, InvokeError> {
        self.inner.object_directly_readable_checked(p, who)
    }
    fn hook_reader_gap(&self, route: &str, owner: &str) -> bool {
        self.inner.hook_reader_gap(route, owner)
    }
    fn object_write_allowed_checked(&self, p: &str, who: &crate::auth::Principal) -> Result<bool, InvokeError> {
        self.inner.object_write_allowed_checked(p, who)
    }
    fn readers_can_read(&self, p: &str, who: &crate::auth::Principal) -> crate::policy::Decision {
        self.inner.readers_can_read(p, who)
    }
    fn object_get_repr(&self, p: &str, who: &crate::auth::Principal) -> ObjectRepr {
        self.inner.object_get_repr(p, who)
    }
    fn object_owner(&self, p: &str) -> Result<Option<String>, InvokeError> {
        self.inner.object_owner(p)
    }
    fn object_policy(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        raw: bool,
    ) -> Result<Option<crate::executors::PolicyReadback>, InvokeError> {
        self.inner.object_policy(p, who, raw)
    }
    fn object_get_for_use(
        &self,
        object_path: &str,
        principal: &crate::Principal,
    ) -> std::result::Result<
        Option<(crate::store::Attrs, Vec<crate::wasm_exec::Withheld>)>,
        crate::wasm_exec::InvokeError,
    > {
        self.inner.object_get_for_use(object_path, principal)
    }
    fn object_own_policy_raw(&self, p: &str) -> std::result::Result<Option<String>, crate::wasm_exec::InvokeError> {
        self.inner.object_own_policy_raw(p)
    }
    fn accessor_read_advisory(
        &self,
        r: &str,
        who: &crate::auth::Principal,
        anon: bool,
    ) -> Option<crate::executors::AccessorAdvisory> {
        self.inner.accessor_read_advisory(r, who, anon)
    }
    fn object_delete(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        cascade: bool,
        pre: Option<&crate::Preconditions>,
    ) -> Result<(), InvokeError> {
        self.inner.object_delete(p, who, crate::wasm_exec::CascadeMode::of_coupled(cascade), pre)
    }
    fn quota_exceeded(&self, tenant: &str) -> Option<crate::quota::QuotaHit> {
        self.inner.quota_exceeded(tenant)
    }
    fn quota_debit(&self, tenant: &str, fuel: u64) {
        self.inner.quota_debit(tenant, fuel)
    }
    fn secret_seal(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        value: zeroize::Zeroizing<Vec<u8>>,
        if_version: Option<&str>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<crate::wasm_exec::Sealed, InvokeError> {
        self.inner.secret_seal(p, who, value, if_version, origin)
    }
    fn secret_mount_delete(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        pre: &crate::Preconditions,
        cascade: bool,
    ) -> Result<(), InvokeError> {
        self.inner.secret_mount_delete(p, who, pre, cascade)
    }
}

/// Every `admin reown by` audit line captured so far.
fn audit_lines(layer: &CaptureLayer) -> Vec<String> {
    layer
        .events()
        .iter()
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.contains("admin reown by"))
        .collect()
}

fn capture() -> (CaptureLayer, tracing::subscriber::DefaultGuard) {
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    (layer, guard)
}

// 33 (I1a)
/// A store fault on the blob read inside the per-verb move must leave the store and this node's
/// registry in agreement: a half-moved verb (store says alice, registry says bob) would leave bob
/// with manage and elevation here, and his next policy PUT would write him back as owner.
async fn reown_blob_read_fault_leaves_store_and_registry_in_agreement() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let ps = ProbeStore::new(b.store.clone());
        let fx = Fx::on(ps.clone(), &runner, None);
        fx.seed().await;
        fx.park_hook();
        let elev = fx.elev();

        ps.fail_blob.store(true, Ordering::SeqCst);
        // Exact path: the verbs on `acme` itself, sorted: `acme:elev` first.
        let r = fx.op_reown(&fx.acme, false, false).await;
        ps.fail_blob.store(false, Ordering::SeqCst);
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{n}] a store fault is a 500: {}", r.text);
        assert!(r.text.contains(":elev"), "[{n}] the 500 names the verb it stopped on: {}", r.text);

        let rec = ps.deployment(&elev).expect("store read").expect("record");
        let reg = fx.st.exec.verb_registration_at(&elev).expect("registered");
        assert_eq!(reg.policy.owner, rec.owner, "[{n}] registry and store agree on the owner (store: {})", rec.owner);
        assert_eq!(reg.runs_as_owner, rec.runs_as_owner, "[{n}] ... on runs_as");
        assert_eq!(reg.invoker_grant, rec.invoker_grant, "[{n}] ... on the invoker grant");
        if rec.owner == "alice" {
            let inv = fx.invoke_subject("carol", &elev).await;
            assert_eq!(inv.status, StatusCode::OK, "[{n}] {}", inv.text);
            fx.assert_not_run_as_bob(&inv.text, &format!("[{n}] after the reown"));
            let put = raw(
                &fx.st,
                "PUT",
                &format!("/act/{}/policy", enc(&elev)),
                Some(&fx.bob),
                Some("application/json"),
                r#"{"execute":["public"]}"#,
            )
            .await;
            assert_eq!(put.status, StatusCode::FORBIDDEN, "[{n}] the old owner is refused manage: {}", put.text);
        }

        // A retry completes the move.
        let retry = fx.op_ok(&fx.acme, false).await;
        assert!(
            routes(&retry).contains(&elev) || rec.owner == "alice",
            "[{n}] the retry moves what the fault stopped: {retry}"
        );
        assert_eq!(fx.verb_owner("alice", &elev).await, "alice", "[{n}] after the retry alice owns it");
        let m = fx.meta("alice", &elev).await;
        assert!(m["verb"].get("runsAs").is_none(), "[{n}] and it is no longer elevated: {m}");
        let put = raw(
            &fx.st,
            "PUT",
            &format!("/act/{}/policy", enc(&elev)),
            Some(&fx.bob),
            Some("application/json"),
            r#"{"execute":["public"]}"#,
        )
        .await;
        assert_eq!(put.status, StatusCode::FORBIDDEN, "[{n}] bob is refused after the retry: {}", put.text);
        let inv = fx.invoke_subject("carol", &elev).await;
        fx.assert_not_run_as_bob(&inv.text, &format!("[{n}]"));
    }
}

// 34 (I1b)
/// A store fault while reading the deployment records inside the per-verb move is a 500, never a
/// 200 that silently skips the verb (leaving it bob's and elevated).
async fn reown_deployment_read_fault_is_500_not_a_silent_skip() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let ps = ProbeStore::new(b.store.clone());
        let fx = Fx::on(ps.clone(), &runner, None);
        fx.seed().await;
        let elev = fx.elev();

        // The handler's own listing succeeds (one read); every read after it fails.
        ps.dep_reads_ok.store(1, Ordering::SeqCst);
        let r = fx.op_reown(&fx.acme, false, false).await;
        ps.dep_reads_ok.store(-1, Ordering::SeqCst);
        assert_eq!(
            r.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "[{n}] a store fault is a 500, never a 200 that skips the verb: {}",
            r.text
        );

        // Nothing is left half-done: store and registry agree, and the retry finishes it.
        let rec = ps.deployment(&elev).expect("store read").expect("record");
        let reg = fx.st.exec.verb_registration_at(&elev).expect("registered");
        assert_eq!(reg.policy.owner, rec.owner, "[{n}] registry and store agree on the owner");
        let retry = fx.op_ok(&fx.acme, false).await;
        assert!(routes(&retry).contains(&elev), "[{n}] the retry moves the verb the fault stopped on: {retry}");
        assert_eq!(fx.verb_owner("alice", &elev).await, "alice", "[{n}]");
    }
}

// 35 (I2)
/// The operator audit line is written even when the response future is dropped mid-call (a
/// client or proxy timeout): the move still completes on the blocking pool, so its record must
/// too. (The line must be emitted where the dispatch is carried across `spawn_blocking`, as
/// `invoke.rs` does, or from a drop guard on the handler side.)
async fn reown_audit_line_is_written_when_the_response_is_dropped() {
    let Some(runner) = have_runner() else { return };
    let (layer, _guard) = capture();
    let ps = ProbeStore::new(Arc::new(MemStore::new()));
    let fx = Fx::on(ps.clone(), &runner, None);
    fx.seed().await;
    let x = format!("{}/x", fx.acme);

    ps.gate_armed.store(true, Ordering::SeqCst);
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, format!("Bearer {}", fx.op).parse().unwrap());
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let body = Bytes::from(json!({"from": "bob", "to": "alice", "path": fx.acme, "subtree": true}).to_string());
    let mut fut =
        Box::pin(crate::admin_reown::admin_reown(State(fx.st.clone()), headers, crate::http_util::RequestBody(body)));
    let started = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::select! {
            _ = &mut fut => panic!("the handler finished while its store write was gated"),
            _ = async { while !ps.gate_started.load(Ordering::SeqCst) { tokio::time::sleep(std::time::Duration::from_millis(5)).await } } => {}
        }
    })
    .await;
    assert!(started.is_ok(), "the blocking work never reached the gated write");
    drop(fut); // the client went away mid-call
    ps.gate_open.store(true, Ordering::SeqCst);

    // The move still completes.
    let t0 = std::time::Instant::now();
    while t0.elapsed() < std::time::Duration::from_secs(20) {
        if fx.obj_owner(&x).await == "alice" && fx.obj_owner(&fx.acme).await == "alice" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(fx.obj_owner(&x).await, "alice", "precondition: the dropped call's move completed");
    // ... and so must its audit record, exactly once.
    let t0 = std::time::Instant::now();
    while audit_lines(&layer).is_empty() && t0.elapsed() < std::time::Duration::from_secs(3) {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let lines = audit_lines(&layer);
    assert_eq!(lines.len(), 1, "exactly one `admin reown by` line for the dropped call, got {lines:?}");
}

/// restact#674: an operator-supplied path carrying a bidi override or other format character is
/// escaped in the audit line, as a control character is, so the line cannot be made to read
/// differently in an operator's viewer.
async fn reown_audit_line_escapes_bidi_and_format_characters_in_the_path() {
    let Some(runner) = have_runner() else { return };
    let (layer, _guard) = capture();
    let fx = Fx::on(ProbeStore::new(Arc::new(MemStore::new())), &runner, None);
    fx.seed().await;
    let crafted = format!("{}/x\u{202e}gpj.\u{200b}\u{2066}evil\u{feff}", fx.acme);
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, format!("Bearer {}", fx.op).parse().unwrap());
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let body = Bytes::from(json!({"from": "bob", "to": "alice", "path": crafted, "subtree": true}).to_string());
    let _ = crate::admin_reown::admin_reown(State(fx.st.clone()), headers, crate::http_util::RequestBody(body)).await;
    let lines = audit_lines(&layer);
    assert_eq!(
        lines.len(),
        1,
        "the crafted-path call must reach the audit line (else this test is vacuous): {lines:?}"
    );
    for c in ['\u{202e}', '\u{200b}', '\u{2066}', '\u{feff}'] {
        assert!(!lines[0].contains(c), "U+{:04X} reached the audit line raw: {:?}", c as u32, lines[0]);
    }
    assert!(lines[0].contains("\\u{202e}"), "escaped form present: {:?}", lines[0]);
}

#[test]
fn reown_blob_read_fault_line_escapes_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_blob_read_fault_leaves_store_and_registry_in_agreement,
        reown_deployment_read_fault_is_500_not_a_silent_skip,
        reown_audit_line_is_written_when_the_response_is_dropped,
        reown_audit_line_escapes_bidi_and_format_characters_in_the_path,
    );
}

// 36 (m1)
/// A `set_policy` conflict on the policy PUT is a 409 `conflict`, never a 503 `unavailable`: a
/// reown that lands between the PUT's owner read and its write makes the executor answer
/// `Conflict`. Driven through the handler's error arm with an executor that answers it.
async fn policy_put_set_policy_conflict_is_409() {
    let Some(runner) = have_runner() else { return };
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = Arc::new(ConflictExec {
        inner: WasmtimeExecutor::new(store.clone()).expect("executor"),
        conflict: Default::default(),
    });
    let st = state_with(exec.clone(), store, None);
    let fx = Fx::with_state(st, &runner, None);
    fx.seed().await;
    let url = format!("/act/{}/policy", enc(&fx.v()));
    let body = r#"{"execute":["public"]}"#;
    let ok = raw(&fx.st, "PUT", &url, Some(&fx.bob), Some("application/json"), body).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "control: the PUT works while no conflict is injected: {}", ok.text);

    exec.conflict.store(true, Ordering::SeqCst);
    let r = raw(&fx.st, "PUT", &url, Some(&fx.bob), Some("application/json"), body).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "a set_policy Conflict is a 409, not a 500: {}", r.text);
    assert_eq!(code_of(&r), "conflict", "{}", r.text);
}

// 37 (m3)
/// The audit line of a call that stopped part-way carries a marker a success line does not.
async fn reown_audit_line_marks_a_partway_stop() {
    let Some(runner) = have_runner() else { return };
    let (layer, _guard) = capture();
    let fs = FailStore::new(Arc::new(MemStore::new()));
    let fx = Fx::on(fs.clone(), &runner, None);
    fx.seed().await;
    fs.arm(2); // fail the second object write, as test 29 does
    let r = fx.op_reown(&fx.acme, true, false).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);
    fs.arm(0);
    let lines = audit_lines(&layer);
    assert_eq!(lines.len(), 1, "one audit line for the failed call: {lines:?}");
    assert!(
        lines[0].to_lowercase().contains("part-way"),
        "the failed call's line says it stopped part-way: {}",
        lines[0]
    );

    let retry = fx.op_ok(&fx.acme, true).await;
    assert_eq!(retry["objects"], json!(1), "{retry}");
    let lines = audit_lines(&layer);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        !lines[1].to_lowercase().contains("part-way"),
        "a completed call's line carries no such marker: {}",
        lines[1]
    );
}

// 38 (m4)
/// `from`/`to` are matched exactly against the stored owner, so a value with leading or trailing
/// whitespace can only orphan what it moves (or move nothing): it is refused, and nothing moves.
async fn reown_subject_with_surrounding_whitespace_is_400_and_moves_nothing() {
    each_backend!(fx, {
        fx.seed().await;
        let base = json!({"from": "bob", "to": "alice", "path": fx.acme, "subtree": true});
        let mut ok = base.clone();
        ok["dryRun"] = json!(true);
        let r = fx.reown(Some(&fx.op), &ok).await;
        assert_eq!(r.status, StatusCode::OK, "control: {}", r.text);
        for (k, v) in [
            ("from", " bob"),
            ("from", "bob "),
            ("from", "\u{a0}bob"),
            ("to", " alice"),
            ("to", "alice "),
            ("to", "al ice\u{a0}"),
        ] {
            let mut b = base.clone();
            b[k] = json!(v);
            let r = fx.reown(Some(&fx.op), &b).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{k}={v:?}: {}", r.text);
            assert_eq!(code_of(&r), "invalid-input", "{k}={v:?}: {}", r.text);
        }
        assert_eq!(fx.obj_owner(&fx.acme).await, "bob");
        assert_eq!(fx.obj_owner(&format!("{}/x", fx.acme)).await, "bob");
        assert_eq!(fx.verb_owner("bob", &fx.v()).await, "bob");
    });
}

#[test]
fn policy_put_conflict_line_surrounding_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        policy_put_set_policy_conflict_is_409,
        reown_audit_line_marks_a_partway_stop,
        reown_subject_with_surrounding_whitespace_is_400_and_moves_nothing,
    );
}

// 39 (m5)
/// With the route off an oversized body is a 404 (the gate comes before the body), and with it on
/// a body over the route's own small cap (~64 KiB) is a 413 while a small valid body is served.
async fn reown_body_limit_is_after_the_off_gate_and_small_when_on() {
    for b in backends() {
        let n = b.name;
        let tag = new_tag();
        let path = format!("ws{tag}/nothing");
        let huge = format!(r#"{{"from":"bob","to":"alice","path":"{path}","pad":"{}"}}"#, "x".repeat(13 * 1024 * 1024));
        let off = gate_state(b.store.clone(), false);
        let r = raw(&off, "POST", "/admin/reown", Some(&token("op")), Some("application/json"), &huge).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] off: an oversized body is still a 404, not a 413");
        let r = raw(&off, "POST", "/admin/reown", None, Some("application/json"), &huge).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] off: anonymous too");

        let on = gate_state(b.store.clone(), true);
        let small = raw(
            &on,
            "POST",
            "/admin/reown",
            Some(&token("op")),
            Some("application/json"),
            &valid_body(&path).to_string(),
        )
        .await;
        assert_eq!(small.status, StatusCode::OK, "[{n}] control: a small valid body is served: {}", small.text);
        let big = format!(r#"{{"from":"bob","to":"alice","path":"{path}","pad":"{}"}}"#, "x".repeat(100 * 1024));
        let r = raw(&on, "POST", "/admin/reown", Some(&token("op")), Some("application/json"), &big).await;
        assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "[{n}] on: a ~100 KiB body is refused 413");
    }
}

// 40 (m7)
/// A reown notifies the registry-change coordinator for every verb it moves (peers reload the
/// route from the shared store), and a dry run or a refused call notifies nothing.
async fn reown_notifies_the_registry_change_coordinator() {
    let Some(runner) = have_runner() else { return };
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord = RecCoord::new(store.clone());
    let exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    let st = state_with(Arc::new(exec), store, Some(coord.clone()));
    let fx = Fx::with_state(st, &runner, None);
    fx.seed().await;

    coord.clear();
    let dry = fx.op_reown(&fx.acme, true, true).await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.text);
    assert!(coord.notes().is_empty(), "a dry run notifies nothing: {:?}", coord.notes());

    let resp = fx.op_ok(&fx.acme, true).await;
    let moved = routes(&resp);
    assert!(moved.len() >= 3, "precondition: bob's verbs moved: {resp}");
    let notes = coord.notes();
    for route in &moved {
        assert!(notes.contains(route), "a registry-change notification for {route}: {notes:?}");
    }
    assert!(!notes.contains(&format!("{}:cv", fx.acme)), "carol's verb was not moved, so not notified: {notes:?}");
}

// ---- C4 fix round 2 (restact#254): the failed-write paths, the panic and the span ---------

/// A state over `ps` whose coordinator records `notify_registry_change`.
fn rec_state(ps: &Arc<ProbeStore>) -> (Arc<AppState>, Arc<RecCoord>) {
    let store: Arc<dyn Store> = ps.clone();
    let coord = RecCoord::new(store.clone());
    let exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    (state_with(Arc::new(exec), store, Some(coord.clone())), coord)
}

/// After a failed reown write of `elev`, store and registry agree, peers were told to reload, and
/// a retry leaves the verb moved and de-elevated (never a 200 that skips it while bob keeps it).
async fn assert_failed_write_recovers(fx: &Fx, store: &Arc<dyn Store>, coord: &RecCoord, label: &str) {
    let elev = fx.elev();
    let rec = store.deployment(&elev).expect("store read").expect("record");
    let reg = fx.st.exec.verb_registration_at(&elev).expect("registered");
    assert_eq!(reg.policy.owner, rec.owner, "[{label}] registry and store agree on the owner (store: {})", rec.owner);
    assert_eq!(reg.runs_as_owner, rec.runs_as_owner, "[{label}] ... on runs_as");
    assert_eq!(reg.invoker_grant, rec.invoker_grant, "[{label}] ... on the invoker grant");
    assert!(
        coord.notes().contains(&elev),
        "[{label}] peers are told to reload the route after a write was attempted: {:?}",
        coord.notes()
    );

    let retry = fx.op_reown(&fx.acme, false, false).await;
    assert_eq!(retry.status, StatusCode::OK, "[{label}] the retry succeeds: {}", retry.text);
    assert_eq!(fx.verb_owner("alice", &elev).await, "alice", "[{label}] after the retry alice owns it");
    let m = fx.meta("alice", &elev).await;
    assert!(m["verb"].get("runsAs").is_none(), "[{label}] and it is no longer elevated: {m}");
    let reg = fx.st.exec.verb_registration_at(&elev).expect("registered");
    assert_eq!(reg.policy.owner, "alice", "[{label}] the registry says alice");
    assert!(!reg.runs_as_owner && !reg.invoker_grant, "[{label}] and not elevated");
    let put = raw(
        &fx.st,
        "PUT",
        &format!("/act/{}/policy", enc(&elev)),
        Some(&fx.bob),
        Some("application/json"),
        r#"{"execute":["public"]}"#,
    )
    .await;
    assert_eq!(put.status, StatusCode::FORBIDDEN, "[{label}] bob is refused manage: {}", put.text);
    let inv = fx.invoke_subject("carol", &elev).await;
    fx.assert_not_run_as_bob(&inv.text, &format!("[{label}]"));
}

// 41 (I1-residual b, store commits then errors)
/// `put_deployment` that COMMITS and then reports an error (PostgreSQL's lost COMMIT ack) is a
/// 500 that must still reload the route and notify peers: the store says alice, so the registry
/// may not keep bob.
async fn reown_put_deployment_committed_then_error_reloads_and_notifies() {
    let Some(runner) = have_runner() else { return };
    let ps = ProbeStore::new(Arc::new(MemStore::new()));
    let (st, coord) = rec_state(&ps);
    let fx = Fx::with_state(st, &runner, None);
    fx.seed().await;
    fx.park_hook();
    coord.clear();
    ps.put_dep_fault.store(1, Ordering::SeqCst);
    let r = fx.op_reown(&fx.acme, false, false).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);
    let store: Arc<dyn Store> = ps.clone();
    assert_failed_write_recovers(&fx, &store, &coord, "committed-then-error").await;
}

#[test]
fn reown_body_limit_registry_deployment_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_body_limit_is_after_the_off_gate_and_small_when_on,
        reown_notifies_the_registry_change_coordinator,
        reown_put_deployment_committed_then_error_reloads_and_notifies,
    );
}

// 42 (I1-residual b, store does not commit)
/// `put_deployment` that errors WITHOUT committing is a 500 that leaves bob owning in both the
/// store and the registry, still notifies peers (they hold no stale state, but the call is
/// uniform on any failure after a write was attempted), and a retry moves the verb.
async fn reown_put_deployment_error_leaves_agreement_notifies_and_retry_moves() {
    let Some(runner) = have_runner() else { return };
    let ps = ProbeStore::new(Arc::new(MemStore::new()));
    let (st, coord) = rec_state(&ps);
    let fx = Fx::with_state(st, &runner, None);
    fx.seed().await;
    fx.park_hook();
    coord.clear();
    ps.put_dep_fault.store(2, Ordering::SeqCst);
    let r = fx.op_reown(&fx.acme, false, false).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);
    let store: Arc<dyn Store> = ps.clone();
    assert_failed_write_recovers(&fx, &store, &coord, "write-refused").await;
}

// 43 (I1-residual b, the real FsStore)
/// The same on the default FsStore with the data dir refusing the manifest write: the store's
/// reads must not run ahead of the disk, so store, disk and registry all still say bob, and a
/// retry (once the dir is writable) moves the verb instead of answering 200 with it skipped.
async fn reown_fs_manifest_write_failure_leaves_agreement_and_retry_moves() {
    use std::os::unix::fs::PermissionsExt;
    let Some(runner) = have_runner() else { return };
    let dir = tempfile::tempdir().unwrap();
    let fs: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).unwrap());
    let ps = ProbeStore::new(fs);
    let (st, coord) = rec_state(&ps);
    let fx = Fx::with_state(st, &runner, None);
    fx.seed().await;
    fx.park_hook();
    let elev = fx.elev();
    coord.clear();

    /// Restores 0755 on drop, so a failing run never leaves a 0555 tempdir behind.
    struct Restore<'a>(&'a std::path::Path);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let _restore = Restore(dir.path());
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let refused = std::fs::File::create(dir.path().join("zz-probe")).is_err();
    let r = if refused { Some(fx.op_reown(&fx.acme, false, false).await) } else { None };
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = std::fs::remove_file(dir.path().join("zz-probe"));
    let Some(r) = r else {
        eprintln!("  (skip) the data dir is writable despite 0555 (running as root)");
        return;
    };
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);

    let store: Arc<dyn Store> = ps.clone();
    let rec = store.deployment(&elev).unwrap().unwrap();
    assert_eq!(rec.owner, "bob", "a failed manifest write leaves the store's reads unchanged");
    let disk = crate::store::FsStore::open(dir.path()).unwrap();
    assert_eq!(disk.deployment(&elev).unwrap().unwrap().owner, "bob", "and so does the disk");
    drop(disk);
    assert_failed_write_recovers(&fx, &store, &coord, "fs-eacces").await;
}

// 44 (m-a, the `index_record` failure branch)
/// A transient indexing failure AFTER the store write (a legacy record whose code fails to compile
/// once) is a 500, but the store already says alice: the registry must follow it, peers must be
/// told, and a retry leaves the verb moved. (Removing the reload from this branch survived.)
async fn reown_index_failure_after_the_write_reloads_and_notifies() {
    let Some(runner) = have_runner() else { return };
    let ps = ProbeStore::new(Arc::new(MemStore::new()));
    let (st, coord) = rec_state(&ps);
    let fx = Fx::with_state(st, &runner, None);
    fx.seed().await;
    fx.park_hook();
    let elev = fx.elev();
    coord.clear();
    ps.legacy_next.store(true, Ordering::SeqCst);
    let r = fx.op_reown(&fx.acme, false, false).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "an indexing failure after the write is a 500: {}", r.text);
    let store: Arc<dyn Store> = ps.clone();
    assert_eq!(store.deployment(&elev).unwrap().unwrap().owner, "alice", "precondition: the write landed");
    let reg = fx.st.exec.verb_registration_at(&elev).expect("registered");
    assert_eq!(reg.policy.owner, "alice", "the registry follows the store after the failed indexing");
    assert!(!reg.runs_as_owner && !reg.invoker_grant, "and is no longer elevated");
    assert!(coord.notes().contains(&elev), "peers are told to reload: {:?}", coord.notes());
    let put = raw(
        &fx.st,
        "PUT",
        &format!("/act/{}/policy", enc(&elev)),
        Some(&fx.bob),
        Some("application/json"),
        r#"{"execute":["public"]}"#,
    )
    .await;
    assert_eq!(put.status, StatusCode::FORBIDDEN, "bob is refused manage: {}", put.text);
    let retry = fx.op_reown(&fx.acme, false, false).await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text);
    // The reown wrote back the record it read as legacy, which has no script binding, so the verb is refused and
    // runs as nobody.
    assert!(
        store.deployment(&elev).unwrap().unwrap().source_sha256.is_none(),
        "precondition: the stored record is the legacy one"
    );
    let inv = fx.invoke("carol", &elev).await;
    assert_eq!(
        inv.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "after the retry the scriptless verb is refused: {}",
        inv.text
    );
    assert!(inv.text.contains("script frame"), "after the retry: refused for its missing script: {}", inv.text);
}

#[test]
fn reown_put_deployment_manifest_failure_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_put_deployment_error_leaves_agreement_notifies_and_retry_moves,
        reown_fs_manifest_write_failure_leaves_agreement_and_retry_moves,
        reown_index_failure_after_the_write_reloads_and_notifies,
    );
}

// 45 (m-b)
/// A panic inside the blocking closure still writes exactly one audit line, marked part-way: verbs
/// may already have moved, so the operator's record must exist.
async fn reown_panic_in_the_blocking_closure_still_writes_one_partway_audit_line() {
    let Some(runner) = have_runner() else { return };
    let (layer, _guard) = capture();
    let ps = ProbeStore::new(Arc::new(MemStore::new()));
    let fx = Fx::on(ps.clone(), &runner, None);
    fx.seed().await;
    ps.panic_attrs.store(true, Ordering::SeqCst);
    let r = fx.op_reown(&fx.acme, true, false).await;
    ps.panic_attrs.store(false, Ordering::SeqCst);
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);
    assert_eq!(
        fx.verb_owner("alice", &fx.v()).await,
        "alice",
        "precondition: verbs had already moved when the closure panicked"
    );
    let lines = audit_lines(&layer);
    assert_eq!(lines.len(), 1, "exactly one audit line for the panicked call: {lines:?}");
    assert!(lines[0].to_lowercase().contains("part-way"), "marked as stopped part-way: {}", lines[0]);
}

// 46 (m-c)
/// The audit event is emitted inside the request's span (the `http.server` span of
/// `/admin/reown`), so the exported log record keeps its trace and span ids: the span must cross
/// `spawn_blocking` along with the dispatch.
async fn reown_audit_event_carries_the_request_span() {
    let Some(runner) = have_runner() else { return };
    let (layer, _guard) = capture();
    let fx = Fx::on(Arc::new(MemStore::new()), &runner, None);
    fx.seed().await;
    let _ = fx.op_ok(&fx.acme, true).await;
    let spans = layer.spans();
    let events: Vec<_> = layer
        .events()
        .into_iter()
        .filter(|e| e.fields.get("message").is_some_and(|m| m.contains("admin reown by")))
        .collect();
    assert_eq!(events.len(), 1, "one audit event");
    let by_id = |id: u64| spans.iter().find(|s| s.id == id);
    let mut cur = events[0].parent_span;
    assert!(cur.is_some(), "the audit event is inside some span");
    let mut found = false;
    while let Some(id) = cur {
        let Some(sp) = by_id(id) else { break };
        if sp.name == "http.server" && sp.fields.get("http.route").is_some_and(|v| v.contains("/admin/reown")) {
            found = true;
            break;
        }
        cur = sp.parent;
    }
    assert!(found, "the audit event descends from the `http.server` span of /admin/reown");
}

// ---- #1169: the HTTP door locks the coupled anchor only under a coupled binding ----

/// `POST /admin/reown` (bob -> alice at `ws/a`, verb only) while another holder has the anchor's lock.
/// Returns (the verb's owner 300 ms in, the call's status, whether the call had returned by then).
async fn reown_with_anchor_held(binding: crate::policy::ObjectBinding) -> (String, StatusCode, bool, String) {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord = Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let st = crate::tests::anchored_definitions_tests::shared_coordinator_state_on(store.clone(), coord, None, binding);
    let st = with_reown_policy(st, &["sub:op"]);
    let mut rec: crate::store::DeploymentRecord = serde_json::from_value(json!({
        "route": "ws/a:z", "kind": "action", "sha256": "", "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1,
    }))
    .expect("record");
    rec.owner = "bob".into();
    let code = crate::tests::link_at_deploy_tests::verb_component("");
    rec.sha256 = crate::store::sha256_hex(&code);
    store.put_blob(&rec.sha256, &code).expect("blob");
    store.put_deployment(&rec).expect("deployment");

    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let co = st.coordinator.clone();
    let holder = std::thread::spawn(move || {
        co.with_locks(&["ws/a"], &mut || {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(std::time::Duration::from_secs(30));
            Ok(())
        })
        .expect("hold the anchor");
    });
    held_rx.recv().expect("the anchor is held");
    let body = json!({"from": "bob", "to": "alice", "path": "ws/a", "subtree": true, "dryRun": false}).to_string();
    let st2 = st.clone();
    let call = tokio::spawn(async move {
        raw(&st2, "POST", "/admin/reown", Some(&token("op")), Some("application/json"), &body).await
    });
    if binding.is_coupled() {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    } else {
        // Uncoupled: wait (bounded) for the call to finish while the lock is still held, so a loaded runner can't flake it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !call.is_finished() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    let during = store.deployment("ws/a:z").expect("read").expect("verb").owner;
    let returned = call.is_finished();
    release_tx.send(()).unwrap();
    holder.join().expect("holder");
    let r = tokio::time::timeout(std::time::Duration::from_secs(30), call)
        .await
        .expect("the call finishes after the release")
        .expect("join");
    (during, r.status, returned, r.text)
}

async fn reown_under_a_coupled_binding_waits_for_the_anchor_lock() {
    let (during, status, returned, text) = reown_with_anchor_held(crate::policy::ObjectBinding::Strict).await;
    assert_eq!(during, "bob", "reown moved the verb while the anchor lock was held (coupled binding)");
    assert!(!returned, "the call returned while the anchor lock was held");
    assert_eq!(status, StatusCode::OK, "{text}");
}

async fn reown_under_an_implicit_binding_takes_no_anchor_lock() {
    let (during, status, returned, text) = reown_with_anchor_held(crate::policy::ObjectBinding::Implicit).await;
    assert_eq!(during, "alice", "implicit binding: no anchor lock, so the move is not held up");
    assert!(returned);
    assert_eq!(status, StatusCode::OK, "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reown_under_coupled_implicit_cases() {
    crate::tests::test_support::run_async_cases!(
        reown_under_a_coupled_binding_waits_for_the_anchor_lock,
        reown_under_an_implicit_binding_takes_no_anchor_lock,
    );
}

// ---- ADR-0148, `etag_policy_tests` cell 5 (restactd#252): the object ETag covers `$owner` ------

/// Reassigning a public-read object's `$owner` from alice to carol moves bob's tag, and the new
/// owner's `PUT` with the pre-move tag is `412`, then succeeds with a fresh tag. Fails today: the
/// tag is over the readable map, which never holds `$owner`, so the move leaves it unchanged.
async fn adr0148_c5_an_owner_reassignment_moves_the_tag() {
    for b in backends() {
        let n = b.name;
        let st = with_reown_policy(state_on(b.store.clone()), &["sub:op"]);
        let (alice, bob, carol, op) = (token("alice"), token("bob"), token("carol"), token("op"));
        let path = format!("ws{}/c5", new_tag());
        // Bob and carol read it before they own it.
        let made = r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#;
        let r = raw(&st, "PUT", &format!("/act/{path}"), Some(&alice), Some("application/json"), made).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        let tag_of = |who: String| {
            let (st, path) = (st.clone(), path.clone());
            async move {
                let resp = crate::tests::grants_tests::send(
                    crate::grants::test_router(&st),
                    "GET",
                    &format!("/act/{path}"),
                    Some(&who),
                    None,
                )
                .await;
                assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
                resp.headers.get(header::ETAG).and_then(|v| v.to_str().ok()).expect("ETag").to_string()
            }
        };
        let (bob_before, carol_before) = (tag_of(bob.clone()).await, tag_of(carol.clone()).await);
        let body = json!({"from": "alice", "to": "carol", "path": path, "subtree": false}).to_string();
        let r = raw(&st, "POST", "/admin/reown", Some(&op), Some("application/json"), &body).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] the operator's reown: {}", r.text);
        assert_eq!(st.store.get_attrs(&path).unwrap().get("$owner"), Some(&json!("carol")), "[{n}] control: moved");
        assert_ne!(tag_of(bob.clone()).await, bob_before, "[{n}] ADR-0148 D1: bob's tag changes with `$owner`");
        let put = |tag: String, v: &'static str| {
            let (st, path, carol) = (st.clone(), path.clone(), carol.clone());
            async move {
                let rb = Request::builder()
                    .method("PUT")
                    .uri(format!("/act/{path}"))
                    .header(header::AUTHORIZATION, format!("Bearer {carol}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::IF_MATCH, tag);
                crate::grants::test_router(&st).oneshot(rb.body(Body::from(v)).unwrap()).await.unwrap().status()
            }
        };
        // The new owner's PUT with the pre-move tag: refused (members are unchanged since).
        assert_eq!(
            put(carol_before, r#"{"k":"x"}"#).await,
            StatusCode::PRECONDITION_FAILED,
            "[{n}] ADR-0148: the pre-move tag is refused"
        );
        assert_eq!(st.store.get_attrs(&path).unwrap().get("k"), Some(&json!("v")), "[{n}] nothing written");
        let fresh = tag_of(carol.clone()).await;
        assert_eq!(put(fresh, r#"{"k":"x"}"#).await, StatusCode::NO_CONTENT, "[{n}] a fresh tag succeeds");
    }
}

#[test]
fn reown_panic_blocking_event_owner_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reown_panic_in_the_blocking_closure_still_writes_one_partway_audit_line,
        reown_audit_event_carries_the_request_span,
        adr0148_c5_an_owner_reassignment_moves_the_tag,
    );
}
