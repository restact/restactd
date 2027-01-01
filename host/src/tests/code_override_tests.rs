//! ADR-0215: `PUT :verb/code` edits the definition at the exact route (`204`), creates one the
//! caller owns when the verb is only inherited (`201`), or answers `404`. An override takes no authority from the
//! inherited verb. Child of [`super`] (`delegation_stamp_tests`), reusing its world:
//! `cargo test -p restactd --lib code_override`.
//!
//! alice owns the wildcard `<o>/{id}:view`; bob saves at an instance of it and holds no `write` unless a cell says so.

use super::*;

use axum::http::HeaderMap;

use crate::http_verb::{HttpDecl, VerifyDecl};
use crate::policy::{ObjectBinding, Policy, Subject};
use crate::store::DeploymentRecord;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::link_at_deploy_tests::{opts, verb_component};
use crate::wasm_exec::{DeployOptions, Limits, NativeCtx, NativeHandler, NativeVerbSpec, Shadow, VerbKind};
use crate::wasm_exec::{InheritedDefinition, OverrideWrite};

const WASM: &str = "application/wasm";
const JS: &str = "text/javascript";

type Exec = Arc<WasmtimeExecutor>;

/// A world keeping the concrete executor, so a cell can set host limits and deploy below the HTTP gates.
fn world_on(
    store: Arc<dyn Store>,
    binding: ObjectBinding,
    setup: impl FnOnce(&mut WasmtimeExecutor),
) -> Option<(W, Exec)> {
    if !have_runner() {
        return None;
    }
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_object_binding(binding);
    setup(&mut exec);
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state_bound(exec.clone(), Some(SECRET.to_vec()), Default::default(), binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&["x-note"], &[], false));
    let st = finish(Arc::new(st), &store);
    crate::discovery::refresh_advertised_features(&st);
    Some((W::from(st, store, None), exec))
}

macro_rules! each_world {
    ($w:ident, $exec:ident, $body:block) => {
        each_world!($w, $exec, ObjectBinding::Implicit, |_e| {}, $body)
    };
    ($w:ident, $exec:ident, $binding:expr, $setup:expr, $body:block) => {
        for b in bk() {
            let Some(($w, $exec)) = world_on(b.store.clone(), $binding, $setup) else {
                return;
            };
            let _ = &$exec;
            $body
        }
    };
}

fn person(prefix: &str) -> (String, String) {
    let s = uniq(prefix);
    let t = token(&s);
    (s, t)
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

fn label(l: &str) -> String {
    format!(r#"function invoke(i){{ return "{l}"; }}"#)
}

/// A distinct valid component per `n`.
fn comp(n: u32) -> Vec<u8> {
    verb_component(&format!(r#"(core module (func (export "f{n}")))"#))
}

/// A request with a chosen media type and extra header fields; `tok` `None` is anonymous.
async fn send_req(
    w: &W,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    ct: Option<&str>,
    extra: &[(&str, &str)],
    body: Vec<u8>,
) -> Resp {
    let mut rq = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        rq = rq.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(c) = ct {
        rq = rq.header(header::CONTENT_TYPE, c);
    }
    for (k, v) in extra {
        // Bytes, so a test can send a field value outside visible ASCII.
        rq = rq.header(*k, axum::http::HeaderValue::from_bytes(v.as_bytes()).expect("field value"));
    }
    let resp = crate::grants::test_router(&w.st).oneshot(rq.body(Body::from(body)).expect("request")).await;
    let resp = resp.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

/// `PUT /act/<route>/code` of JavaScript source.
async fn save(w: &W, tok: &str, route: &str, src: &str) -> Resp {
    w.src("PUT", &format!("/act/{}/code", enc(route)), tok, src).await
}

/// `PUT /act/<route>/code` of a component.
async fn save_wasm(w: &W, tok: &str, route: &str, bytes: Vec<u8>) -> Resp {
    w.raw("PUT", &format!("/act/{}/code", enc(route)), tok, WASM, bytes).await
}

async fn get_code(w: &W, tok: &str, route: &str) -> Resp {
    w.req("GET", &format!("/act/{}/code", enc(route)), Some(tok), None).await
}

fn header_of(h: &HeaderMap, name: header::HeaderName) -> String {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

fn record(w: &W, route: &str) -> Option<DeploymentRecord> {
    w.store.deployment(&crate::registry::canonical_route(route)).expect("store read")
}

fn record_json(w: &W, route: &str) -> Value {
    serde_json::to_value(record(w, route)).expect("record json")
}

#[track_caller]
fn no_record(w: &W, route: &str, what: &str) {
    assert!(record(w, route).is_none(), "{what}: nothing may be stored at {route}");
}

#[track_caller]
fn status(r: &Resp, want: StatusCode, what: &str) {
    assert_eq!(r.status, want, "{what}: {}", r.text);
}

#[track_caller]
fn created(r: &Resp, what: &str) {
    status(r, StatusCode::CREATED, what);
}

fn warnings(r: &Resp) -> String {
    r.json["warnings"].to_string()
}

/// alice's policy write on `route`: the named members replace the stored ones.
async fn set_policy(w: &W, at: &str, route: &str, policy: Value) {
    let r = w.req("PUT", &format!("/act/{}/policy", enc(route)), Some(at), Some(policy)).await;
    status(&r, StatusCode::NO_CONTENT, "setup policy");
}

/// alice deploys `<o>/{id}:view` and opens it to read and execute. Returns the route of the definition.
async fn parent(w: &W, at: &str, o: &str, extra: &str, src: &str) -> String {
    let def = format!("{o}/{{id}}:view");
    w.must_deploy(at, &def, extra, src).await;
    set_policy(w, at, &def, json!({"read": ["public"], "execute": ["public"]})).await;
    def
}

fn native_setup(route: String) -> impl FnOnce(&mut WasmtimeExecutor) {
    move |e| {
        let handler: NativeHandler = Arc::new(|_ctx: &mut NativeCtx| Ok(Vec::new()));
        let mut pol = Policy::default_for("carol");
        pol.write = vec![Subject::Public];
        e.register_native_verb(&route, NativeVerbSpec::new(VerbKind::Action, pol).shadow(Shadow::Allow), handler);
    }
}

// ---- an inherited verb with special authority is 409 for everyone -----------------------

type SetOption = Box<dyn Fn(&mut DeployOptions, &str)>;

struct Special {
    name: &'static str,
    leaf: &'static str,
    /// What follows the object name in the definition's path.
    at: &'static str,
    component: Vec<u8>,
    set: SetOption,
    reasons: &'static str,
}

fn import(iface: &str) -> Vec<u8> {
    verb_component(&format!(r#"(import "rest-act:plugin/{iface}@0.1.0" (instance))"#))
}

fn specials() -> Vec<Special> {
    fn row(
        name: &'static str,
        component: Vec<u8>,
        reasons: &'static str,
        set: impl Fn(&mut DeployOptions, &str) + 'static,
    ) -> Special {
        Special { name, leaf: "view", at: "/{id}", component, set: Box::new(set), reasons }
    }
    let mut v = vec![
        row("runs_as", verb_component(""), "runs as its owner", |o, _| o.runs_as_owner = true),
        row("invoker", verb_component(""), "is granted invoker", |o, _| o.invoker_grant = true),
        row("verify", verb_component(""), "is verify-gated", |o, alice| {
            o.http = Some(HttpDecl {
                verify: Some(VerifyDecl {
                    scheme: "github".into(),
                    secret: "ws/a/secrets/hook".into(),
                    accepted_by: alice.into(),
                }),
                ..Default::default()
            })
        }),
        row("event-imported", import("event"), "is granted event", |o, _| o.grant_event = true),
        row("event-not-imported", verb_component(""), "is granted event", |o, _| o.grant_event = true),
        row("llm", import("llm"), "is granted llm", |o, _| o.grant_llm = true),
        row("two-reasons", verb_component(""), "runs as its owner, is granted event", |o, _| {
            o.runs_as_owner = true;
            o.grant_event = true;
        }),
    ];
    // `verify` is refused on a pattern route, so its definition sits at the object itself.
    v.iter_mut().filter(|s| s.name == "verify").for_each(|s| s.at = "");
    let mut hook = row("hook", verb_component(""), "is a lifecycle hook", |_, _| {});
    hook.leaf = "onChange";
    v.push(hook);
    v
}

fn llm_offered(e: &mut WasmtimeExecutor) {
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
    e.set_egress_config(cfg);
}

fn refusal_detail(route: &str, reasons: &str) -> String {
    format!(
        "the verb inherited at '{route}' {reasons}, which saving code cannot give a new definition; create it with POST /act/modules"
    )
}

/// Every row of the inherited-verb eligibility table, for one caller. Collects every miss so one run names them all.
async fn special_rows(as_owner: bool, grant_write: bool) {
    let mut misses = Vec::new();
    for b in bk() {
        let (alice, at) = person("alice");
        let (bob, bt) = person("bob");
        let nat = uniq("conat");
        let Some((w, exec)) = world_on(b.store.clone(), ObjectBinding::Implicit, |e| {
            llm_offered(e);
            native_setup(format!("{nat}/{{id}}:go"))(e);
        }) else {
            return;
        };
        let mut cases = Vec::new();
        for s in specials() {
            let o = uniq("cosp");
            let mut opt = opts(VerbKind::Action, true, true);
            opt.policy = Policy::default_for(&alice);
            opt.deployed_by = Some(alice.clone());
            if grant_write {
                opt.policy.write.push(Subject::parse(&format!("sub:{bob}")));
            }
            (s.set)(&mut opt, &alice);
            let def = format!("{o}{}:{}", s.at, s.leaf);
            exec.deploy(&def, &s.component, opt).unwrap_or_else(|e| panic!("setup {}: {e:?}", s.name));
            cases.push((s.name, format!("{o}/42:{}", s.leaf), s.reasons));
        }
        cases.push(("native-shadow", format!("{nat}/42:go"), "is provided by the server"));
        let who = if as_owner { &at } else { &bt };
        for (name, route, reasons) in cases {
            let r = save_wasm(&w, who, &route, comp(7)).await;
            let want = refusal_detail(&route, reasons);
            if r.status != StatusCode::CONFLICT || r.json["restact_code"] != "conflict" || r.json["detail"] != want {
                misses.push(format!("[{} {name}] want 409 {want:?}, got {} {}", b.name, r.status, r.text));
            }
            if record(&w, &route).is_some() {
                misses.push(format!("[{} {name}] a record was stored at {route}", b.name));
            }
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_cannot_override_a_verb_with_special_authority() {
    special_rows(false, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_inherited_owner_gets_the_same_409() {
    special_rows(true, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_grantee_gets_the_same_409() {
    special_rows(false, true).await;
}

// ---- what the override may do -----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_overrides_code_runs_with_its_callers_authority_only() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let (_c, ct) = person("carol");
        let (o, hers) = (uniq("co"), uniq("cohers"));
        // Public read, so the override's write is refused for want of write authority.
        let public = json!({"$policy": {"read": ["public"]}});
        created(&w.req("PUT", &format!("/act/{hers}"), Some(&at), Some(public)).await, "alice's object");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let writes = format!(r#"function invoke(i){{ obj.setAt("{hers}","k","taken"); return "wrote"; }}"#);
        created(&save(&w, &bt, &route, &writes).await, "bob overrides");
        for (who, tok) in [("bob", &bt), ("carol", &ct)] {
            let r = w.hit(tok, &route).await;
            status(&r, StatusCode::FORBIDDEN, &format!("{who} runs the override"));
        }
        let g = w.req("GET", &format!("/act/{hers}"), Some(&at), None).await;
        assert!(g.json.get("k").is_none(), "alice's object was not written: {}", g.text);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_grantee_owns_their_override_and_the_inherited_owner_cannot_write_it() {
    each_world!(w, exec, {
        let (_alice, at) = person("alice");
        let (bob, bt) = person("bob");
        let o = uniq("co");
        let def = parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        set_policy(&w, &at, &def, json!({"write": ["owner", format!("sub:{bob}")]})).await;
        let route = format!("{o}/42:view");
        created(&save(&w, &bt, &route, &label("bob-v2")).await, "bob saves at the instance");
        assert_eq!(record(&w, &route).expect("stored").owner, bob, "the new definition is bob's");
        status(&save(&w, &at, &route, &label("alice-again")).await, StatusCode::FORBIDDEN, "alice on bob's verb");
    });
}

// ---- lent authority -------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_runs_as_owner_caller_does_not_run_a_strangers_override() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let (p, c) = (uniq("cop"), uniq("coc"));
        w.obj(&at, &p).await;
        let child = format!("{c}/{{id}}:child");
        w.must_deploy(&at, &child, "kind=action", &label("alice-child")).await;
        set_policy(&w, &at, &child, json!({"read": ["public"], "execute": ["public"]})).await;
        let route = format!("{c}/42:child");
        w.must_deploy(
            &at,
            &format!("{p}:run"),
            &format!("kind=action&runs_as=owner&exec=public&calls={route}"),
            &format!(r#"function invoke(i){{ return compose("{route}",""); }}"#),
        )
        .await;
        let before = w.hit(&at, &format!("{p}:run")).await;
        assert!(before.text.contains("alice-child"), "control: {} {}", before.status, before.text);
        created(&save(&w, &bt, &route, &label("bob-child")).await, "bob overrides the composed child");
        let r = w.hit(&at, &format!("{p}:run")).await;
        status(&r, StatusCode::SERVICE_UNAVAILABLE, "alice's verb reaches bob's override");
        assert_eq!(r.json["restact_code"], "unavailable", "{}", r.text);
        assert!(!r.text.contains("bob-child"), "bob's code did not run: {}", r.text);
    });
}

// ---- a withheld capability stays withheld ----------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_capability_the_inherited_verb_is_denied_stays_denied() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let t = uniq("cot");
        w.must_deploy(&at, &format!("{t}:run"), "kind=action&exec=public", &label("target")).await;
        let composes = format!(r#"function invoke(i){{ return compose("{t}:run",""); }}"#);
        let writes = r#"function invoke(i){ obj.set("k","v"); return "wrote"; }"#.to_string();
        for (cap, src) in [("compose", composes), ("object", writes)] {
            let o = uniq("co");
            let calls = format!("calls={t}:run");
            parent(&w, &at, &o, &format!("kind=action&{cap}=deny&{calls}"), &label("alice-v1")).await;
            let route = format!("{o}/42:view");
            let r = save(&w, &bt, &route, &src).await;
            created(&r, &format!("{cap}: bob overrides"));
            assert!(warnings(&r).contains(&format!("{cap} is withheld")), "{cap}: {}", r.text);
            status(&w.hit(&bt, &route).await, StatusCode::FORBIDDEN, &format!("{cap}: the call"));
            let r = w.deploy(&bt, &route, &format!("kind=action&exec=public&{calls}"), &src).await;
            created(&r, &format!("{cap}: the owner redeploys without the flag"));
            status(&w.hit(&bt, &route).await, StatusCode::FORBIDDEN, &format!("{cap}: still withheld"));
        }
    });
}

// ---- who is refused, and what they learn -------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_may_not_read_the_inherited_code_gets_the_get_answer_whatever_the_bytes() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        w.must_deploy(&at, &format!("{o}/{{id}}:view"), "kind=action&exec=public", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let get = get_code(&w, &bt, &route).await;
        status(&get, StatusCode::FORBIDDEN, "control: bob may not read the inherited code");
        // Bytes that are no component: the refusal is about the caller, never the upload.
        let put = save_wasm(&w, &bt, &route, b"not a component".to_vec()).await;
        assert_eq!(
            (put.status, &put.json["restact_code"], &put.json["detail"]),
            (get.status, &get.json["restact_code"], &get.json["detail"]),
            "{}",
            put.text
        );
        no_record(&w, &route, "refused");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn under_strict_binding_an_override_needs_the_object() {
    each_world!(w, exec, ObjectBinding::Strict, |_e| {}, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        w.obj(&at, &o).await;
        for (id, read) in [("42", "public"), ("43", "owner")] {
            let r =
                w.req("PUT", &format!("/act/{o}/{id}"), Some(&at), Some(json!({"$policy": {"read": [read]}}))).await;
            status(&r, StatusCode::CREATED, "setup instance");
        }
        status(&w.req("GET", &format!("/act/{o}/42"), Some(&bt), None).await, StatusCode::OK, "control: visible");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let mut hidden = Vec::new();
        for (id, want) in [("42", StatusCode::FORBIDDEN), ("43", StatusCode::CONFLICT), ("44", StatusCode::CONFLICT)] {
            let route = format!("{o}/{id}:view");
            let r = save(&w, &bt, &route, &label("bob")).await;
            status(&r, want, &format!("instance {id}"));
            no_record(&w, &route, "strict refusal");
            if want == StatusCode::CONFLICT {
                assert_eq!(r.json["restact_code"], "object-binding", "{}", r.text);
                hidden.push(r.text.replace(&format!("{o}/{id}"), "<path>"));
            }
        }
        assert_eq!(hidden[0], hidden[1], "a hidden object answers as an absent one");
    });
}

// ---- credentials ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn restricted_credentials_are_refused_as_on_an_edit() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let (agent, _) = person("agent");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let own = uniq("coown");
        w.obj(&bt, &own).await;
        w.must_deploy(&bt, &format!("{own}:view"), "kind=action", &label("bob-own")).await;
        let sub = w.req("POST", "/act/tokens/sub", Some(&bt), Some(json!({"prefix": own}))).await;
        let sub = sub.json["token"].as_str().unwrap_or_else(|| panic!("no sub-token: {}", sub.status)).to_string();
        let (_, ro) = w.grant(&bt, &agent, true).await;
        type Case<'a> = (&'a str, Option<&'a str>, &'a [(&'a str, &'a str)]);
        let cases: [Case; 4] = [
            ("sub-token", Some(&sub), &[]),
            ("read-only grant", Some(&ro), &[]),
            ("anonymous", None, &[]),
            ("write scope", Some(&bt), &[("restact-write-scope", "none")]),
        ];
        for (name, tok, extra) in cases {
            let mut answers = Vec::new();
            for r in [route.clone(), format!("{own}:view")] {
                let uri = format!("/act/{r}/code");
                let got = send_req(&w, "PUT", &uri, tok, Some(JS), extra, label("x").into_bytes()).await;
                assert!(got.status.is_client_error(), "{name} on {r}: {} {}", got.status, got.text);
                answers.push((got.status, got.json["restact_code"].clone()));
            }
            assert_eq!(answers[0], answers[1], "{name}: inherited and own path answer alike");
            no_record(&w, &route, name);
        }
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delegated_override_is_the_subjects_and_does_not_run_on_lent_authority() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (bob, bt) = person("bob");
        let (agent, _) = person("agent");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let (_, dt) = w.grant(&bt, &agent, false).await;
        created(&save(&w, &dt, &route, &label("agent-v2")).await, "the agent saves under bob's grant");
        let rec = record(&w, &route).expect("stored");
        assert_eq!(rec.owner, bob);
        assert!(!rec.code_full_authority && rec.code_written_delegated, "written under a delegation");
        assert!(rec.delegation.stamp.is_none(), "an override is never elevated, so never stamped");
        let prov = serde_json::to_string(&rec.delegation).expect("json");
        assert!(prov.contains(&agent), "provenance names the actor: {prov}");
        let p = uniq("cop");
        w.obj(&bt, &p).await;
        w.must_deploy(
            &bt,
            &format!("{p}:run"),
            &format!("kind=action&runs_as=owner&calls={route}"),
            &format!(r#"function invoke(i){{ return compose("{route}",""); }}"#),
        )
        .await;
        let direct = w.hit(&bt, &route).await;
        assert!(direct.text.contains("agent-v2"), "control: bob runs it: {}", direct.text);
        let r = w.hit(&bt, &format!("{p}:run")).await;
        status(&r, StatusCode::FORBIDDEN, "under bob's lent frame");
        assert_eq!(r.json["restact_code"], "delegation-bound", "{}", r.text);
    });
}

// ---- the verb cap counts against the caller -------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_override_counts_against_the_callers_verb_cap() {
    each_world!(w, exec, ObjectBinding::Implicit, |e| e.set_verb_cap(Some(2)), {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let (_c, ct) = person("carol");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        w.must_deploy(&at, &format!("{}:run", uniq("cof")), "kind=action", &label("x")).await;
        // alice is at the cap and bob is not.
        created(&save(&w, &bt, &format!("{o}/1:view"), &label("bob")).await, "charged to bob, not alice");
        w.must_deploy(&ct, &format!("{}:run", uniq("cof")), "kind=action", &label("x")).await;
        w.must_deploy(&ct, &format!("{}:run", uniq("cof")), "kind=action", &label("x")).await;
        let route = format!("{o}/2:view");
        let r = save(&w, &ct, &route, &label("carol")).await;
        status(&r, StatusCode::TOO_MANY_REQUESTS, "carol is at the cap");
        assert_eq!(r.json["restact_code"], "quota", "{}", r.text);
        assert!(!r.headers.contains_key(header::RETRY_AFTER), "waiting does not help");
        no_record(&w, &route, "at the cap");
    });
}

// ---- the stored record decides, never the registry alone -------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_exact_record_is_503_and_nothing_is_written() {
    let fault = FaultStore::new(Arc::new(crate::store::MemStore::new()));
    let store: Arc<dyn Store> = fault.clone();
    let Some((w, _exec)) = world_on(store, ObjectBinding::Implicit, |_| {}) else { return };
    let (_a, at) = person("alice");
    let o = uniq("co");
    parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
    let route = format!("{o}/42:view");
    fault.fail_deployment_read(&route);
    let r = save(&w, &at, &route, &label("v2")).await;
    status(&r, StatusCode::SERVICE_UNAVAILABLE, "the exact record cannot be read");
    assert_eq!(r.json["restact_code"], "unavailable", "{}", r.text);
    assert!(fault.injected() > 0, "the fault fired");
    fault.heal();
    no_record(&w, &route, "after a read fault");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_record_that_did_not_load_is_503_and_keeps_its_bytes() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (carol, _) = person("carol");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        // A second executor over the same store: the record is stored, and this host's registry never saw it.
        let other = WasmtimeExecutor::new(w.store.clone()).expect("executor");
        let mut opt = opts(VerbKind::Action, true, true);
        opt.policy = Policy::default_for(&carol);
        other.deploy(&route, &comp(1), opt).expect("setup");
        assert!(exec.verb_registration_at(&route).is_none(), "control: not loaded here");
        let before = record_json(&w, &route);
        for bytes in [comp(2), comp(3)] {
            let r = save_wasm(&w, &at, &route, bytes).await;
            status(&r, StatusCode::SERVICE_UNAVAILABLE, "stored but not loaded");
            assert_eq!(r.json["restact_code"], "unavailable", "{}", r.text);
        }
        assert_eq!(record_json(&w, &route), before, "carol's record is untouched");
    });
}

// ---- races ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_definition_that_appears_while_the_write_waits_is_not_overwritten() {
    each_world!(w, exec, {
        let (alice, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let (st, key) = (w.st.clone(), route.clone());
        let holder = std::thread::spawn(move || {
            let _ = crate::management::verb_section(&*st.coordinator, None, &[], &key, || {
                let _ = held_tx.send(());
                let _ = release_rx.recv_timeout(std::time::Duration::from_secs(30));
            });
        });
        held_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the verb key was taken");
        let (st, uri) = (w.st.clone(), format!("/act/{route}/code"));
        let token_b = bt.clone();
        let pending = tokio::spawn(async move {
            let rq = Request::builder()
                .method("PUT")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token_b}"))
                .header(header::CONTENT_TYPE, JS)
                .body(Body::from(label("bob")))
                .expect("request");
            crate::grants::test_router(&st).oneshot(rq).await.expect("response").status()
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!pending.is_finished(), "bob's write is waiting on the verb key (intercept fired)");
        let mut opt = opts(VerbKind::Action, true, true);
        opt.policy = Policy::owner_only(&alice);
        exec.deploy(&route, &comp(1), opt).expect("alice's definition appears");
        let before = record_json(&w, &route);
        release.send(()).expect("release");
        holder.join().expect("holder");
        assert_eq!(pending.await.expect("join"), StatusCode::FORBIDDEN, "it is an edit now, and bob has no write");
        assert_eq!(record_json(&w, &route), before);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_overrides_create_exactly_once() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let (_d, dt) = person("dave");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        for i in 0..3 {
            let route = format!("{o}/{i}:view");
            let (x, y) = (label("bob"), label("dave"));
            let (a, b) = tokio::join!(save(&w, &bt, &route, &x), save(&w, &dt, &route, &y));
            let mut got = [a.status, b.status];
            got.sort();
            assert_eq!(got, [StatusCode::CREATED, StatusCode::FORBIDDEN], "{} / {}", a.text, b.text);
            let route = format!("{o}/s{i}:view");
            let (x, y) = (label("one"), label("two"));
            let (a, b) = tokio::join!(save(&w, &bt, &route, &x), save(&w, &bt, &route, &y));
            let mut got = [a.status, b.status];
            got.sort();
            assert_eq!(got, [StatusCode::CREATED, StatusCode::NO_CONTENT], "{} / {}", a.text, b.text);
        }
    });
}

// ---- the record and the answer ----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_override_keeps_the_declarations_and_takes_no_authority() {
    each_world!(w, exec, {
        let (alice, at) = person("alice");
        let (bob, bt) = person("bob");
        let (carol, _) = person("carol");
        let (o, t) = (uniq("co"), uniq("cot"));
        w.must_deploy(&at, &format!("{t}:run"), "kind=action&exec=public", &label("target")).await;
        let def = format!("{o}/{{id}}:view");
        let mut opt = opts(VerbKind::Action, true, false);
        opt.policy = Policy::owner_only(&alice);
        opt.deployed_by = Some(alice.clone());
        opt.allowed_calls = [format!("{t}:run")].into_iter().collect();
        opt.limits = Limits { fuel: 7_000_000, memory_bytes: 8 * 1024 * 1024, wall_clock_ms: 4_000 };
        opt.produces = Some("text/plain".to_string());
        opt.description = Some("alice's view".to_string());
        opt.schemas.input = Some(Arc::new(json!({"type": "object"})));
        opt.schemas.output = Some(Arc::new(json!({"type": "string"})));
        opt.requires = vec!["object-data".to_string()];
        exec.deploy(&def, &comp(1), opt).expect("parent");
        set_policy(
            &w,
            &at,
            &def,
            json!({"read": ["owner", "public"], "execute": ["owner", format!("sub:{carol}")],
                   "write": ["owner", format!("sub:{carol}")]}),
        )
        .await;
        let props = json!({"dataProperties": [{"name": "note", "acl": {"read": ["public"], "write": ["owner"]}}]});
        let r = w.req("PUT", &format!("/act/{}/props", enc(&def)), Some(&at), Some(props)).await;
        status(&r, StatusCode::NO_CONTENT, "setup props");
        let parent_rec = record(&w, &def).expect("parent");
        let parent_json = record_json(&w, &def);
        let route = format!("{o}/42:view");
        let started = now_unix();
        created(&save_wasm(&w, &bt, &route, comp(2)).await, "bob saves");
        let rec = record(&w, &route).expect("stored");
        assert_eq!((rec.owner.as_str(), rec.write.clone()), (bob.as_str(), vec!["owner".to_string()]));
        assert_eq!((&rec.read, &rec.execute), (&parent_rec.read, &parent_rec.execute), "who may call in");
        assert!(!rec.runs_as_owner && !rec.invoker_grant && !rec.granted_event && !rec.granted_llm);
        assert!(rec.granted_compose && !rec.granted_data, "the inherited decisions");
        assert!(rec.http.is_none() && !rec.paused);
        for (name, who) in [
            ("deployed_by", &rec.deployed_by),
            ("code_written_by", &rec.code_written_by),
            ("declarations_written_by", &rec.declarations_written_by),
            ("props_written_by", &rec.props_written_by),
        ] {
            assert_eq!(who.as_deref(), Some(bob.as_str()), "{name}");
        }
        assert!(rec.code_full_authority && !rec.code_written_delegated);
        assert_eq!(rec.allowed_calls, parent_rec.allowed_calls);
        assert_eq!(rec.call_owners.get(&format!("{t}:run")), Some(&alice), "the edge is recorded again");
        assert_eq!(rec.kind, parent_rec.kind);
        assert_eq!((rec.fuel, rec.memory_bytes, rec.wall_clock_ms), (7_000_000, 8 * 1024 * 1024, 4_000), "limits");
        assert_eq!(rec.produces.as_deref(), Some("text/plain"));
        assert_eq!(rec.description.as_deref(), Some("alice's view"));
        assert_eq!(rec.requires, parent_rec.requires);
        assert_eq!((&rec.input_schema, &rec.output_schema), (&parent_rec.input_schema, &parent_rec.output_schema));
        assert_eq!(rec.source_media_type, WASM);
        assert_eq!(rec.sha256, crate::store::sha256_hex(&comp(2)));
        assert!(rec.created_at_unix >= started && rec.code_deployed_at_unix >= Some(started));
        assert!(rec.first_deployed_at_unix >= Some(started), "a new definition");
        assert!(rec.history.is_empty() && rec.data_properties.is_empty());
        assert_eq!(record_json(&w, &def), parent_json, "the inherited record is untouched");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn the_201_carries_etag_location_and_the_deployment_body() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let r = save(&w, &bt, &route, &label("bob")).await;
        created(&r, "override");
        let etag = header_of(&r.headers, header::ETAG);
        assert_eq!(etag, header_of(&get_code(&w, &bt, &route).await.headers, header::ETAG));
        assert_eq!(header_of(&r.headers, header::LOCATION), format!("/act/{route}"));
        let post = w.deploy(&bt, &format!("{}:view", uniq("cof")), "kind=action", &label("bob")).await;
        let keys =
            |r: &Resp| -> Vec<String> { r.json.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default() };
        assert_eq!(keys(&r), keys(&post), "{} / {}", r.text, post.text);
        let meta = w.req("GET", &format!("/act/{}/meta", enc(&route)), Some(&bt), None).await;
        assert!(r.json["deploymentTag"].is_string(), "{}", r.text);
        assert_eq!(r.json["deploymentTag"], meta.json["deploymentTag"], "{} / {}", r.text, meta.text);
        assert_eq!(r.json["verb"], route.as_str());
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn if_match_compares_the_inherited_code_and_refusals_come_first() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let tag = header_of(&get_code(&w, &bt, &format!("{o}/1:view")).await.headers, header::ETAG);
        for (id, value, want) in [
            ("1", tag.as_str(), StatusCode::CREATED),
            ("2", "*", StatusCode::CREATED),
            ("3", "\"stale\"", StatusCode::PRECONDITION_FAILED),
            ("4", "\"caf\u{e9}\"", StatusCode::BAD_REQUEST),
        ] {
            let route = format!("{o}/{id}:view");
            let uri = format!("/act/{route}/code");
            let r =
                send_req(&w, "PUT", &uri, Some(&bt), Some(JS), &[("if-match", value)], label("b").into_bytes()).await;
            status(&r, want, &format!("If-Match {value:?}"));
            assert_eq!(record(&w, &route).is_some(), want == StatusCode::CREATED, "{route}");
        }
        // A caller refused on authority learns that, not the precondition.
        let closed = uniq("co");
        w.must_deploy(&at, &format!("{closed}/{{id}}:view"), "kind=action&exec=public", &label("v")).await;
        let uri = format!("/act/{closed}/1:view/code");
        let stale: &[(&str, &str)] = &[("if-match", "\"stale\"")];
        let r = send_req(&w, "PUT", &uri, Some(&bt), Some(JS), stale, label("b").into_bytes()).await;
        status(&r, StatusCode::FORBIDDEN, "no read on the inherited verb");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn an_override_over_the_module_ceiling_is_refused_as_a_deploy_is() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let big = " ".repeat(crate::MAX_MODULE_BYTES + 1);
        let route = format!("{o}/42:view");
        let r = save(&w, &bt, &route, &big).await;
        status(&r, StatusCode::PAYLOAD_TOO_LARGE, "override");
        let post = w.deploy(&bt, &format!("{}:view", uniq("cobig")), "kind=action", &big).await;
        assert_eq!(
            (&r.json["restact_code"], &r.json["detail"]),
            (&post.json["restact_code"], &post.json["detail"]),
            "{}",
            r.text
        );
        no_record(&w, &route, "over the ceiling");
        // Authority answers first.
        let closed = uniq("co");
        w.must_deploy(&at, &format!("{closed}/{{id}}:view"), "kind=action&exec=public", &label("v")).await;
        status(&save(&w, &bt, &format!("{closed}/1:view"), &big).await, StatusCode::FORBIDDEN, "no read");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn if_match_takes_the_served_tag_when_the_override_changes_language() {
    each_world!(w, exec, {
        let (alice, at) = person("alice");
        let (_b, bt) = person("bob");
        let (s, c) = (uniq("cos"), uniq("coc"));
        parent(&w, &at, &s, "kind=action", &label("alice-v1")).await;
        let mut opt = opts(VerbKind::Action, true, true);
        opt.policy = Policy::default_for(&alice);
        exec.deploy(&format!("{c}/{{id}}:view"), &comp(1), opt).expect("component parent");
        set_policy(&w, &at, &format!("{c}/{{id}}:view"), json!({"read": ["public"]})).await;
        for (o, ct, body) in [(&s, WASM, comp(2)), (&c, JS, label("bob").into_bytes())] {
            let route = format!("{o}/42:view");
            let tag = header_of(&get_code(&w, &bt, &route).await.headers, header::ETAG);
            let uri = format!("/act/{route}/code");
            let r = send_req(&w, "PUT", &uri, Some(&bt), Some(ct), &[("if-match", &tag)], body).await;
            created(&r, ct);
        }
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn if_match_over_an_inherited_lost_source_admits_no_tag() {
    let fault = FaultStore::new(Arc::new(crate::store::MemStore::new()));
    let store: Arc<dyn Store> = fault.clone();
    let Some((w, _exec)) = world_on(store, ObjectBinding::Implicit, |_| {}) else { return };
    let (_a, at) = person("alice");
    let (_b, bt) = person("bob");
    let o = uniq("co");
    let def = parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
    let route = format!("{o}/42:view");
    let uri = format!("/act/{route}/code");
    let source = record(&w, &def).expect("parent").source_sha256.expect("a script");
    let source_tag = format!("\"{source}\"");
    let put = |tag: String| {
        let (w, uri, bt) = (&w, &uri, &bt);
        async move { send_req(w, "PUT", uri, Some(bt), Some(JS), &[("if-match", &tag)], label("b").into_bytes()).await }
    };
    fault.fail_get_blob(&source);
    status(&put(source_tag.clone()).await, StatusCode::SERVICE_UNAVAILABLE, "the inherited source cannot be read");
    assert!(fault.injected() > 0, "the fault fired");
    no_record(&w, &route, "after a read fault");
    fault.heal();
    fault.hide_blob(&source);
    // With the source lost there is no code tag to match, the source's own and the runner's included.
    let got = get_code(&w, &bt, &route).await;
    assert_eq!(got.status, StatusCode::NOT_FOUND, "GET code with the source lost");
    assert_eq!(got.json["detail"], "no source stored", "{}", got.status);
    assert!(!got.headers.contains_key(header::ETAG), "a lost source has no tag");
    let row = record(&w, &def).expect("parent");
    let runner_tag = format!("\"{}\"", row.sha256);
    let before = record_json(&w, &def);
    for (tag, what) in [(source_tag, "the lost source's tag"), (runner_tag, "the runner's tag")] {
        status(&put(tag).await, StatusCode::PRECONDITION_FAILED, what);
        no_record(&w, &route, what);
    }
    assert_eq!(record_json(&w, &def), before, "the definition is unchanged");
    created(&send_req(&w, "PUT", &uri, Some(&bt), Some(JS), &[], label("b").into_bytes()).await, "no If-Match");
    let ran = w.req("POST", &format!("/act/{route}"), Some(&bt), None).await;
    status(&ran, StatusCode::OK, "the new code");
    assert_eq!(ran.text.trim_matches('"'), "b");
}

#[tokio::test(flavor = "multi_thread")]
async fn if_none_match_is_400_on_an_edit_and_on_an_override() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let o = uniq("co");
        let def = parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let before = record_json(&w, &def);
        for route in [def.clone(), format!("{o}/42:view")] {
            let uri = format!("/act/{}/code", enc(&route));
            let r = send_req(&w, "PUT", &uri, Some(&at), Some(JS), &[("if-none-match", "*")], label("v2").into_bytes())
                .await;
            status(&r, StatusCode::BAD_REQUEST, &route);
            assert_eq!(r.json["restact_code"], "invalid-input", "{}", r.text);
            assert!(r.json["detail"].as_str().is_some_and(|d| d.contains("POST /act/modules")), "{}", r.text);
        }
        assert_eq!(record_json(&w, &def), before, "nothing written");
        no_record(&w, &format!("{o}/42:view"), "refused precondition");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn inherited_limits_over_the_ceiling_are_clamped() {
    each_world!(w, exec, {
        let (alice, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        let def = format!("{o}/{{id}}:view");
        let mut opt = opts(VerbKind::Action, true, true);
        opt.policy = Policy::default_for(&alice);
        opt.limits = Limits { fuel: u64::MAX / 2, memory_bytes: 1 << 40, wall_clock_ms: u64::MAX / 2 };
        exec.deploy(&def, &comp(1), opt).expect("parent above the ceiling");
        let _ = &at;
        let route = format!("{o}/42:view");
        created(&save_wasm(&w, &bt, &route, comp(2)).await, "override");
        let rec = record(&w, &route).expect("stored");
        assert_eq!(rec.fuel, crate::wasm_exec::DEFAULT_MAX_VERB_FUEL);
        assert_eq!(rec.wall_clock_ms, crate::wasm_exec::DEFAULT_MAX_VERB_WALL_MS);
        assert!(rec.memory_bytes < 1 << 40, "{}", rec.memory_bytes);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn an_override_may_change_between_script_and_component() {
    each_world!(w, exec, {
        let (alice, at) = person("alice");
        let (_b, bt) = person("bob");
        let (s, c) = (uniq("cos"), uniq("coc"));
        parent(&w, &at, &s, "kind=action", &label("alice-v1")).await;
        let mut opt = opts(VerbKind::Action, true, true);
        opt.policy = Policy::default_for(&alice);
        exec.deploy(&format!("{c}/{{id}}:view"), &comp(1), opt).expect("component parent");
        let route = format!("{s}/42:view");
        created(&save_wasm(&w, &bt, &route, comp(2)).await, "component over script");
        assert_eq!(record(&w, &route).expect("stored").source_media_type, WASM);
        let route = format!("{c}/42:view");
        created(&save(&w, &bt, &route, &label("bob-js")).await, "script over component");
        assert_eq!(record(&w, &route).expect("stored").source_media_type, JS);
        let r = w.hit(&bt, &route).await;
        assert!(r.text.contains("bob-js"), "{} {}", r.status, r.text);
    });
}

// ---- edits, accessor names, odd routes and the other writes --------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_second_save_is_an_edit_of_the_callers_definition() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let (_c, ct) = person("carol");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        created(&save(&w, &bt, &route, &label("one")).await, "first");
        status(&save(&w, &bt, &route, &label("two")).await, StatusCode::NO_CONTENT, "bob again");
        status(&save(&w, &ct, &route, &label("three")).await, StatusCode::FORBIDDEN, "carol");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn accessor_names_and_http_declarations_override_like_a_deployment() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        let def = format!("{o}/{{id}}:get");
        w.must_deploy(&at, &def, "kind=function", &label("alice-get")).await;
        set_policy(&w, &at, &def, json!({"read": ["public"], "execute": ["public"]})).await;
        let r = save(&w, &bt, &format!("{o}/42:get"), &label("bob-get")).await;
        created(&r, "accessor override");
        assert!(warnings(&r).contains("accessor name"), "{}", r.text);
        let h = uniq("coh");
        let def = parent(&w, &at, &h, "kind=action&http=true&request_headers=x-note", &label("alice-http")).await;
        let want = record(&w, &def).expect("parent").http;
        assert!(want.is_some(), "control: the parent declares http");
        let route = format!("{h}/42:view");
        let r = save(&w, &bt, &route, &label("bob-http")).await;
        created(&r, "http override");
        assert!(r.json.get("http").is_some(), "{}", r.text);
        assert_eq!(record(&w, &route).expect("stored").http, want);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn an_odd_route_is_answered_alike_by_post_and_put_code() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        w.must_deploy(&at, &format!("{o}/{{id}}:view"), "kind=action", &label("v")).await;
        set_policy(&w, &at, &format!("{o}/{{id}}:view"), json!({"read": ["public"]})).await;
        let long = "x".repeat(1100);
        let mut misses = Vec::new();
        for tail in ["@shared:view", "..:view", ".:view", "a//b:view", &format!("{long}:view")] {
            let route = format!("{o}/{tail}");
            let post = w.deploy(&bt, &route, "kind=action", &label("v")).await;
            let put = w.src("PUT", &format!("/act/{route}/code"), &bt, &label("v")).await;
            if (post.status, &post.json["restact_code"]) != (put.status, &put.json["restact_code"]) {
                misses.push(format!(
                    "{tail:.20}: POST {} {:.200} / PUT {} {:.200}",
                    post.status, post.text, put.status, put.text
                ));
            }
        }
        assert!(misses.is_empty(), "{}", misses.join("\n"));
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn the_other_writes_at_an_inherited_path_are_still_404() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let o = uniq("co");
        let def = parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let sha = record(&w, &def).expect("parent").sha256;
        let props = json!({"dataProperties": [{"name": "note"}]});
        for (m, prop, body) in [
            ("PUT", "props", Some(props)),
            ("DELETE", "code", None),
            ("POST", "rollback", Some(json!({"sha256": sha}))),
        ] {
            let r = w.req(m, &format!("/act/{route}/{prop}"), Some(&at), body).await;
            status(&r, StatusCode::NOT_FOUND, &format!("{m} {prop}"));
        }
        no_record(&w, &route, "nothing created");
    });
}

fn define_first(route: &str) -> String {
    format!("no verb is defined at '{route}'; define it there first, with PUT …/code or POST /act/modules, then set its policy")
}

/// `PUT :verb/policy` as `tok`, of a body that every definition here would take.
async fn put_policy(w: &W, tok: &str, route: &str) -> Resp {
    w.req("PUT", &format!("/act/{}/policy", enc(route)), Some(tok), Some(json!({"execute": ["public"]}))).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_policy_write_at_an_inherited_path_is_404_and_stores_nothing() {
    each_world!(w, exec, {
        let (alice, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        let def = parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let before = record_json(&w, &def);
        let uri = format!("/act/{route}/policy");
        let json_ct = Some("application/json");
        // The missing definition is the answer whatever else is wrong with the request.
        for (what, extra, body) in [
            ("a plain write", &[][..], r#"{"execute":["public"]}"#),
            ("a stale If-Match", &[("if-match", "\"stale\"")][..], r#"{"execute":["public"]}"#),
            ("an owner change", &[][..], r#"{"owner":"someone-else"}"#),
        ] {
            let r = send_req(&w, "PUT", &uri, Some(&at), json_ct, extra, body.into()).await;
            status(&r, StatusCode::NOT_FOUND, what);
            assert_eq!(r.json["restact_code"], "not-found", "{what}: {}", r.text);
            assert_eq!(r.json["detail"], define_first(&route), "{what}: {}", r.text);
            no_record(&w, &route, what);
        }
        // A caller who does not manage the inherited verb learns nothing new.
        let r = put_policy(&w, &bt, &route).await;
        status(&r, StatusCode::FORBIDDEN, "bob does not manage the inherited verb");
        no_record(&w, &route, "bob");
        // The executor's own operation copies nothing either.
        assert!(exec.set_policy(&route, Policy::default_for(&alice), None, None).is_none(), "below the HTTP plane");
        no_record(&w, &route, "below the HTTP plane");
        assert_eq!(record_json(&w, &def), before, "the inherited definition is untouched");

        // Defined there first, its policy is its owner's to set.
        created(&save(&w, &at, &route, &label("mine")).await, "define it");
        status(&put_policy(&w, &at, &route).await, StatusCode::NO_CONTENT, "then set its policy");
        status(&put_policy(&w, &at, &def).await, StatusCode::NO_CONTENT, "and the wildcard's own at its exact route");
    });
}

/// Whatever authority the inherited verb has, a policy write carries none of it to another path.
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_write_copies_no_special_authority_to_another_path() {
    for b in bk() {
        let (alice, at) = person("alice");
        let nat = uniq("conat");
        let Some((w, exec)) = world_on(b.store.clone(), ObjectBinding::Implicit, |e| {
            llm_offered(e);
            native_setup(format!("{nat}/{{id}}:go"))(e);
        }) else {
            return;
        };
        for s in specials() {
            let o = uniq("cosp");
            let mut opt = opts(VerbKind::Action, true, true);
            opt.policy = Policy::default_for(&alice);
            (s.set)(&mut opt, &alice);
            exec.deploy(&format!("{o}{}:{}", s.at, s.leaf), &s.component, opt)
                .unwrap_or_else(|e| panic!("setup {}: {e:?}", s.name));
            let route = format!("{o}/42:{}", s.leaf);
            let r = put_policy(&w, &at, &route).await;
            status(&r, StatusCode::NOT_FOUND, s.name);
            assert_eq!(r.json["detail"], define_first(&route), "{}: {}", s.name, r.text);
            no_record(&w, &route, s.name);
        }
        let route = format!("{nat}/42:go");
        let r = put_policy(&w, &at, &route).await;
        assert!(r.status.is_client_error(), "a native's: {} {}", r.status, r.text);
        no_record(&w, &route, "a native's");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_policy_write_over_a_record_that_cannot_be_read_or_did_not_load_is_503() {
    let fault = FaultStore::new(Arc::new(crate::store::MemStore::new()));
    let store: Arc<dyn Store> = fault.clone();
    let Some((w, _exec)) = world_on(store, ObjectBinding::Implicit, |_| {}) else { return };
    let (alice, at) = person("alice");
    let o = uniq("co");
    parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
    let route = format!("{o}/42:view");
    fault.fail_deployment_read(&route);
    let r = put_policy(&w, &at, &route).await;
    status(&r, StatusCode::SERVICE_UNAVAILABLE, "the exact record cannot be read");
    assert_eq!(r.json["restact_code"], "unavailable", "{}", r.text);
    assert!(fault.injected() > 0, "the fault fired");
    fault.heal();
    no_record(&w, &route, "after a read fault");

    // Stored by another executor, so this host's registry never saw it.
    let other = WasmtimeExecutor::new(w.store.clone()).expect("executor");
    let mut opt = opts(VerbKind::Action, true, true);
    opt.policy = Policy::default_for(&alice);
    other.deploy(&route, &comp(1), opt).expect("setup");
    let before = record_json(&w, &route);
    let r = put_policy(&w, &at, &route).await;
    status(&r, StatusCode::SERVICE_UNAVAILABLE, "stored but not loaded");
    assert_eq!(record_json(&w, &route), before, "the record is untouched");
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_code_where_nothing_is_defined_or_inherited_is_404() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let route = format!("{}:view", uniq("conone"));
        let r = save(&w, &at, &route, &label("v")).await;
        status(&r, StatusCode::NOT_FOUND, "neither");
        assert_eq!(
            r.json["detail"],
            format!("no verb is defined or inherited at '{route}'; create one with POST /act/modules"),
            "{}",
            r.text
        );
        no_record(&w, &route, "neither");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn discovery_marks_the_override_as_its_owners() {
    each_world!(w, exec, {
        let (_a, at) = person("alice");
        let (_b, bt) = person("bob");
        let (_c, ct) = person("carol");
        let o = uniq("co");
        parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        created(&save(&w, &bt, &route, &label("bob")).await, "override");
        for (who, tok, want) in [("bob", &bt, true), ("carol", &ct, false)] {
            let d = w.req("GET", "/.well-known/restact", Some(tok), None).await;
            let entry = d.json["verbs"]
                .as_array()
                .and_then(|v| v.iter().find(|e| e["route"] == route.as_str()))
                .unwrap_or_else(|| panic!("{who} sees the override in discovery: {}", d.status));
            assert_eq!(entry["ownedByCaller"], want, "{who}: {entry}");
        }
    });
}

// ---- the copy takes nothing with authority, whatever the definition holds ---------------

/// Every authority field set, committed below the gates that refuse such a definition. The expected record
/// names every field, so a new one fails to compile here until someone decides what an override stores.
#[tokio::test(flavor = "multi_thread")]
async fn an_override_of_a_fully_flagged_definition_stores_no_authority() {
    use crate::registry::{CodeWriter, DeclaredGrants, DeployedVerb, HeldGrants, VerbSchemas};

    each_world!(w, exec, {
        let (alice, _at) = person("alice");
        let (bob, _bt) = person("bob");
        let o = uniq("co");
        let route = format!("{o}/42:view");
        let call = format!("{o}/other:x");
        let schema = json!({"type": "string"});
        let http = HttpDecl {
            produces: vec!["text/plain".into()],
            verify: Some(VerifyDecl {
                scheme: "github".into(),
                secret: "ws/a/secrets/hook".into(),
                accepted_by: alice.clone(),
            }),
            ..Default::default()
        };
        let held = HeldGrants { compose: true, data: true, event: true, llm: true };
        let inherited = DeployedVerb {
            sha256: "a".repeat(64),
            kind: VerbKind::Action,
            limits: Limits { fuel: u64::MAX, memory_bytes: usize::MAX, wall_clock_ms: u64::MAX },
            imports: vec!["rest-act:plugin/event@0.1.0".into()],
            allowed_calls: [call.clone()].into(),
            action_calls: Default::default(),
            call_owners: [(call.clone(), alice.clone())].into(),
            policy: Policy {
                owner: alice.clone(),
                read: vec![Subject::Public, Subject::Owner],
                execute: vec![Subject::Public],
                write: vec![Subject::Public],
            },
            granted_compose: true,
            granted_data: true,
            granted_event: true,
            granted_llm: true,
            declared: DeclaredGrants { compose: true, data: true, event: true, llm: true, held, settled: true },
            http: Some(http.clone()),
            source_media_type: JS.into(),
            source_sha256: Some("b".repeat(64)),
            produces: Some("text/plain".into()),
            description: Some("the inherited one".into()),
            requires: vec!["object-delete".into()],
            schemas: VerbSchemas { input: Some(Arc::new(schema.clone())), output: Some(Arc::new(schema.clone())) },
            data_properties: Vec::new(),
            runs_as_owner: true,
            invoker_grant: true,
            invoker_via: Vec::new(),
            elevated: Some(crate::store::DelegatedWrite {
                grant: "g1".into(),
                actor: "agent".into(),
                subject: alice.clone(),
            }),
            paused: true,
            owner_authored: true,
            code_writer: CodeWriter::OwnerFull,
            anonymous_code: false,
            code_fault: None,
            native: None,
        };
        let from = InheritedDefinition::new(&route, Arc::new(inherited));
        let copy = OverrideWrite {
            owner: bob.clone(),
            media_type: None,
            ceiling: Limits { fuel: 1_000, memory_bytes: 1 << 20, wall_clock_ms: 500 },
            deployed_by: Some(bob.clone()),
            via: None,
        };
        let bytes = comp(2);
        exec.commit_override(&from, &copy, &bytes, None).map(|_| ()).expect("override");

        let got = record(&w, &route).expect("stored");
        let mut kept_http = http;
        kept_http.verify = None;
        let want = DeploymentRecord {
            route: route.clone(),
            kind: crate::wasm_exec::VerbKind::Action,
            sha256: crate::store::sha256_hex(&bytes),
            fuel: 1_000,
            memory_bytes: 1 << 20,
            wall_clock_ms: 500,
            allowed_calls: vec![call.clone()],
            action_calls: vec![call],
            call_owners: Default::default(),
            imports: Vec::new(),
            source_media_type: WASM.into(),
            created_at_unix: got.created_at_unix,
            owner: bob.clone(),
            read: vec!["public".into(), "owner".into()],
            execute: vec!["public".into()],
            write: vec!["owner".into()],
            granted_compose: true,
            granted_data: true,
            granted_event: false,
            granted_llm: false,
            grants_held: Some(vec!["compose".into(), "object".into(), "event".into(), "llm".into()]),
            requires: crate::http_verb::stamped(&["object-delete".into()], Some(&kept_http)),
            http: Some(kept_http),
            produces: Some("text/plain".into()),
            description: Some("the inherited one".into()),
            input_schema: Some(schema.clone()),
            output_schema: Some(schema),
            source_sha256: None,
            component: true,
            data_properties: Vec::new(),
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            paused: false,
            deployed_by: Some(bob.clone()),
            first_deployed_at_unix: got.first_deployed_at_unix,
            code_deployed_at_unix: got.code_deployed_at_unix,
            history: Vec::new(),
            delegation: Default::default(),
            code_written_by: Some(bob.clone()),
            code_full_authority: true,
            code_written_delegated: false,
            declarations_written_by: Some(bob.clone()),
            props_written_by: Some(bob),
        };
        assert_eq!(serde_json::to_value(&got).expect("got"), serde_json::to_value(&want).expect("want"));
    });
}

/// The definition checked is the one copied: a flag the parent gains after that does not reach the copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_that_gains_runs_as_owner_after_the_check_lends_the_override_nothing() {
    use crate::compile_cache::{GateStage, StageGate};

    let gate = StageGate::new();
    let setup =
        |g: Arc<StageGate>| move |e: &mut WasmtimeExecutor| e.set_compile_stage_gate(GateStage::OverrideCommit, g);
    each_world!(w, exec, ObjectBinding::Implicit, setup(gate.clone()), {
        let (alice, at) = person("alice");
        let (_b, bt) = person("bob");
        let o = uniq("co");
        let def = parent(&w, &at, &o, "kind=action", &label("alice-v1")).await;
        let route = format!("{o}/42:view");
        let parked = gate.entered();
        gate.hold();
        let (st, uri) = (w.st.clone(), format!("/act/{route}/code"));
        let pending = tokio::spawn(async move {
            let rq = Request::builder()
                .method("PUT")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {bt}"))
                .header(header::CONTENT_TYPE, JS)
                .body(Body::from(label("bob")))
                .expect("request");
            crate::grants::test_router(&st).oneshot(rq).await.expect("response").status()
        });
        for _ in 0..2_000 {
            if gate.entered() > parked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(gate.entered() > parked, "bob's write is parked between its checks and its commit");
        let mut opt = opts(VerbKind::Action, true, true);
        opt.policy = Policy::owner_only(&alice);
        opt.runs_as_owner = true;
        exec.deploy(&def, &comp(3), opt).expect("alice redeploys the parent");
        gate.release();
        assert_eq!(pending.await.expect("join"), StatusCode::CREATED);
        assert!(record(&w, &def).expect("parent").runs_as_owner, "the parent took the flag");
        assert!(!record(&w, &route).expect("override").runs_as_owner);
    });
}
