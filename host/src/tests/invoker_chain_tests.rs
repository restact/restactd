//! ADR-0084 rules 2, 3 and 7 and ADR-0241: a composed frame reads `identity.invoker()` only when, at every call on
//! the way, the calling principal and the calling verb's owner are each the tree's first principal, the called verb's
//! owner, or an account that verb's policy lists in `invokerVia`, and the owner saved the code. Otherwise the read
//! ends the verb with `403`. Filter: `cargo test -p restactd --lib invoker_chain`.
//!
//! A reader composed below another owner's `runs_as=owner` switch is itself deployed `runs_as=owner`, or lent
//! authority (ADR-0196) would refuse it first.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::webhook::account::CostAccount;
use crate::store::{MemStore, Store};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::test_support::{pw, run_async_cases};
use crate::wasm_exec::WasmtimeExecutor;

#[path = "invoker_chain_owner_code_tests.rs"]
mod owner_code;

pub(super) const NO_GRANT: &str = "this verb may not ask who started the call; deploy it with invoker=1";
pub(super) const CHAIN: &str = "this verb may not ask who started this call, because a verb of another owner made it; \
                     this verb's owner can allow that account with invokerVia in the verb's policy";

const ASK: &str = r#"function invoke(i){ return JSON.stringify({inv: caller.invoker() || null}); }"#;
const JS: &str = "text/javascript";
const PY: &str = "text/x-python";
const JSON_TYPE: &str = "application/json";
/// Deploy flags of a reader that switches to its owner.
const RAO: &str = "&runs_as=owner&invoker=1";

fn artifact(rel: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
}

pub(super) struct Resp {
    pub(super) status: StatusCode,
    pub(super) text: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

pub(super) struct W {
    st: Arc<AppState>,
    store: Arc<dyn Store>,
    exec: Arc<WasmtimeExecutor>,
    /// Route prefix, unique so a shared PostgreSQL database keeps the tests apart.
    p: String,
}

/// An executor whose quota ledger tallies calls (a ledger with no cap keeps none).
fn counting_executor(store: &Arc<dyn Store>) -> WasmtimeExecutor {
    let coordinator: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let key = crate::page_token::server_key(store.as_ref()).expect("page-token key");
    let quotas = crate::quota::Quotas::from_lookup(&|k| (k == "RESTACT_QUOTA_CALLS").then(|| "1000000".to_string()));
    WasmtimeExecutor::with_backends_and_cache(
        store.clone(),
        coordinator,
        Arc::new(quotas),
        crate::wasm_exec::StoreRole::Worker,
        None,
        key,
        crate::identity::IdentityConfig::for_store(store.as_ref()).expect("identity config"),
        crate::wasi_limits::WasiLimits::default(),
        crate::wasm_exec::component_charge::default_bound(),
    )
    .expect("executor")
}

fn state_over(store: &Arc<dyn Store>, exec: Arc<WasmtimeExecutor>, auth: bool) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state(exec, auth.then(|| SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    Arc::new(st)
}

pub(super) fn world_with(store: Arc<dyn Store>, exec: WasmtimeExecutor, p: String) -> Option<W> {
    let runner = artifact("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if !runner.exists() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner");
        return None;
    }
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::with_reown_policy(state_over(&store, exec.clone(), true), &["sub:op"]);
    crate::bootstrap::bootstrap_js_runner(&st, runner.to_str().expect("utf8"));
    Some(W { st, store, exec, p })
}

pub(super) fn prefix() -> String {
    uniq("iv").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase()
}

fn world() -> Option<W> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    world_with(store, exec, prefix())
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, who: Option<&str>, ctype: &str, body: &str) -> Resp {
    let mut b = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ctype);
    if let Some(sub) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(sub)));
    }
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Resp { status, text: String::from_utf8_lossy(&bytes).into_owned() }
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

impl W {
    pub(super) fn r(&self, name: &str) -> String {
        format!("{}:{name}", self.p)
    }

    /// An object path of this world.
    pub(super) fn object(&self, name: &str) -> String {
        format!("{}{name}", self.p)
    }

    pub(super) fn stored(&self, path: &str, prop: &str) -> Option<Value> {
        self.store.get_attrs(path).expect("attrs").get(prop).cloned()
    }

    /// Deploys the action `route` as `owner`; `extra` is appended to the query.
    async fn put_verb(&self, owner: &str, route: &str, media: &str, extra: &str, src: &str) {
        let uri = format!("/act/modules?verb={}&kind=action&exec=public&lang={media}&wall_ms=30000{extra}", enc(route));
        let r = send(&self.st, "POST", &uri, Some(owner), media, src).await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route} ({extra}) as {owner}: {}", r.text);
    }

    async fn js(&self, owner: &str, name: &str, extra: &str, src: &str) -> String {
        let route = self.r(name);
        self.put_verb(owner, &route, JS, extra, src).await;
        route
    }

    /// A verb of `owner` that composes `to` and returns its answer.
    pub(super) async fn link(&self, owner: &str, name: &str, extra: &str, to: &str) -> String {
        let src = format!(r#"function invoke(i){{ return compose("{to}", i); }}"#);
        self.js(owner, name, &format!("{extra}&calls={to}"), &src).await
    }

    pub(super) async fn call(&self, who: Option<&str>, route: &str, input: &str) -> Resp {
        send(&self.st, "POST", &format!("/act/{route}"), who, "text/plain", input).await
    }

    async fn policy(&self, who: &str, route: &str) -> Value {
        let r = send(&self.st, "GET", &format!("/act/{}/policy", enc(route)), Some(who), JSON_TYPE, "").await;
        assert_eq!(r.status, StatusCode::OK, "GET policy of {route}: {}", r.text);
        r.json()
    }

    async fn set_policy(&self, who: &str, route: &str, body: &Value) -> Resp {
        let uri = format!("/act/{}/policy", enc(route));
        send(&self.st, "PUT", &uri, Some(who), JSON_TYPE, &body.to_string()).await
    }

    async fn allow_via(&self, owner: &str, route: &str, via: &[&str]) {
        let r = self.set_policy(owner, route, &json!({ "invokerVia": via })).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "set invokerVia on {route}: {}", r.text);
    }

    /// The name `reader_owner`'s verbs read for `subject`.
    pub(super) fn name(&self, reader_owner: &str, subject: &str) -> String {
        pw(self.store.as_ref(), reader_owner, subject)
    }

    #[track_caller]
    fn reads(&self, r: &Resp, reader_owner: &str, subject: &str, what: &str) {
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
        assert_eq!(r.json()["inv"], self.name(reader_owner, subject).as_str(), "{what}: {}", r.text);
    }
}

/// A `403 forbidden` carrying `sentence` and no account name.
#[track_caller]
pub(super) fn refused(r: &Resp, sentence: &str, what: &str) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{what}: {}", r.text);
    let v = r.json();
    assert_eq!(v["restact_code"], "forbidden", "{what}: {}", r.text);
    let detail = v["detail"].as_str().unwrap_or("");
    assert!(detail.contains(sentence), "{what}: wanted the fixed sentence, got {}", r.text);
    for name in ["bob", "mallory", "site", "alice", "carol"] {
        assert!(!detail.contains(name), "{what}: the refusal names an account: {}", r.text);
    }
}

// ---- the chain rule --------------------------------------------------------------------------------

async fn another_owners_switch_below_the_caller_is_refused() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let sw = w.link("mallory", "sw", "&runs_as=owner", &reader).await;
    // Controls: the reader answers when called directly, and through a verb of its own owner.
    w.reads(&w.call(Some("bob"), &reader, "").await, "site", "bob", "direct");
    let own = w.link("site", "own", "&runs_as=owner", &reader).await;
    w.reads(&w.call(Some("bob"), &own, "").await, "site", "bob", "the owner's own switch");
    refused(&w.call(Some("bob"), &sw, "").await, CHAIN, "bob through mallory's switch");

    // The composing verb sees a catchable `forbidden`.
    let catcher = format!(
        r#"function invoke(i){{ try {{ return compose("{reader}", i); }} catch(e) {{ return "caught " + String(e); }} }}"#
    );
    let c = w.js("mallory", "catcher", &format!("&runs_as=owner&calls={reader}"), &catcher).await;
    let r = w.call(Some("bob"), &c, "").await;
    assert_eq!(r.status, StatusCode::OK, "the composing verb may catch: {}", r.text);
    assert!(r.text.starts_with("caught ") && r.text.contains("forbidden"), "invocation-error code: {}", r.text);
}

async fn a_hook_answers_its_site_only_when_it_lists_the_site() {
    let Some(w) = world() else { return };
    let hook = w.js("alice", "hook", RAO, ASK).await;
    let site = w.link("site", "site", "&runs_as=owner", &hook).await;
    refused(&w.call(Some("bob"), &site, "").await, CHAIN, "no list");
    w.allow_via("alice", &hook, &["sub:carol"]).await;
    refused(&w.call(Some("bob"), &site, "").await, CHAIN, "another account is listed");
    w.allow_via("alice", &hook, &["sub:site"]).await;
    w.reads(&w.call(Some("bob"), &site, "").await, "alice", "bob", "the site is listed");
}

async fn a_ban_list_and_an_allow_list_never_answer_below_a_strangers_switch() {
    let Some(w) = world() else { return };
    // Both lists live in alice's verbs and name bob as those verbs read him; the direct calls create the key first.
    let seed = w.js("alice", "seed", "&invoker=1", ASK).await;
    w.reads(&w.call(Some("bob"), &seed, "").await, "alice", "bob", "seed");
    let bob = w.name("alice", "bob");
    let ban = format!(r#"function invoke(i){{ return caller.invoker() === "{bob}" ? "banned" : "welcome"; }}"#);
    let allow = format!(r#"function invoke(i){{ return caller.invoker() === "{bob}" ? "welcome" : "stranger"; }}"#);
    for (name, src, for_bob, for_carol) in [("ban", ban, "banned", "welcome"), ("allow", allow, "welcome", "stranger")]
    {
        let list = w.js("alice", name, RAO, &src).await;
        for (who, want) in [("bob", for_bob), ("carol", for_carol)] {
            let r = w.call(Some(who), &list, "").await;
            assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, want), "{name} list, {who} direct");
        }
        let sw = w.link("mallory", &format!("sw{name}"), "&runs_as=owner", &list).await;
        for who in ["bob", "carol"] {
            refused(&w.call(Some(who), &sw, "").await, CHAIN, &format!("{name} list, {who} through mallory"));
        }
    }
}

/// A stranger's verb between is not the caller's or the owner's own, even where it runs as the caller (ADR-0241).
async fn a_chain_of_the_callers_or_the_owners_own_frames_reads_the_caller() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let inner = w.link("site", "inner", "&runs_as=owner", &reader).await;
    let outer = w.link("site", "outer", "&runs_as=owner", &inner).await;
    w.reads(&w.call(Some("bob"), &outer, "").await, "site", "bob", "site -> site -> reader");
    let bobs = w.link("bob", "bobs", "&runs_as=owner", &reader).await;
    w.reads(&w.call(Some("bob"), &bobs, "").await, "site", "bob", "bob's own switch -> reader");
    let stranger = w.link("mallory", "stranger", "", &reader).await;
    refused(&w.call(Some("bob"), &stranger, "").await, CHAIN, "a caller-run stranger between");
}

async fn a_later_step_cannot_repair_an_unlisted_edge() {
    let Some(w) = world() else { return };
    let hook = w.js("alice", "hook", RAO, ASK).await;
    w.allow_via("alice", &hook, &["sub:site"]).await;
    let site = w.link("site", "site", "&runs_as=owner", &hook).await;
    let sw = w.link("mallory", "sw", "&runs_as=owner", &site).await;
    w.reads(&w.call(Some("bob"), &site, "").await, "alice", "bob", "control: the listed site");
    refused(&w.call(Some("bob"), &sw, "").await, CHAIN, "mallory -> site is not listed by the site's verb");
    // The edge is judged against the list of the verb it calls, which need not ask anything itself.
    w.allow_via("site", &site, &["sub:mallory"]).await;
    w.reads(&w.call(Some("bob"), &sw, "").await, "alice", "bob", "every edge is allowed");
}

async fn a_write_made_before_a_refused_read_is_not_stored() {
    let Some(w) = world() else { return };
    let src = r#"function invoke(i){ obj.set(i, "1"); return String(caller.invoker()); }"#;
    let writer = w.js("site", "writer", RAO, src).await;
    let sw = w.link("mallory", "sw", "&runs_as=owner", &writer).await;
    let r = w.call(Some("bob"), &writer, "kept").await;
    assert_eq!(r.status, StatusCode::OK, "control: direct: {}", r.text);
    assert_eq!(w.stored(&w.p, "kept"), Some(json!("1")), "control: the write is stored");
    refused(&w.call(Some("bob"), &sw, "lost").await, CHAIN, "below mallory's switch");
    assert_eq!(w.stored(&w.p, "lost"), None, "the held write is dropped");
}

/// Unchanged by the rule.
async fn a_verb_that_does_not_ask_works_below_any_switch() {
    let Some(w) = world() else { return };
    let src = r#"function invoke(i){ if (i === "ask") return String(caller.invoker()); return "quiet"; }"#;
    let quiet = w.js("site", "quiet", RAO, src).await;
    let sw = w.link("mallory", "sw", "&runs_as=owner", &quiet).await;
    let r = w.call(Some("bob"), &sw, "no").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "quiet"), "a path that does not ask");
}

async fn an_anonymous_originator_still_reads_none() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let own = w.link("site", "own", "&runs_as=owner", &reader).await;
    for route in [&reader, &own] {
        let r = w.call(None, route, "").await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"{"inv":null}"#), "anonymous at {route}");
    }
}

async fn an_anonymous_originator_below_an_unlisted_switch_is_refused() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let sw = w.link("mallory", "sw", "&runs_as=owner", &reader).await;
    refused(&w.call(None, &sw, "").await, CHAIN, "'none' means only that nobody is signed in");
}

async fn the_anonymous_owner_does_not_count() {
    let Some(w) = world() else { return };
    // Deployed on an open host over the same executor, so both verbs belong to `anonymous`.
    let open = W {
        st: state_over(&w.store, w.exec.clone(), false),
        store: w.store.clone(),
        exec: w.exec.clone(),
        p: w.p.clone(),
    };
    crate::bootstrap::bootstrap_js_runner(
        &open.st,
        artifact("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm").to_str().expect("utf8"),
    );
    let reader = open.r("reader");
    let sw = open.r("sw");
    for (route, extra, src) in [
        (&reader, RAO.to_string(), ASK.to_string()),
        (
            &sw,
            format!("&runs_as=owner&calls={reader}"),
            format!(r#"function invoke(i){{ return compose("{reader}", i); }}"#),
        ),
    ] {
        let uri = format!("/act/modules?verb={route}&kind=action&exec=public&lang={JS}&wall_ms=30000{extra}");
        let r = send(&open.st, "POST", &uri, None, JS, &src).await;
        assert_eq!(r.status, StatusCode::CREATED, "anonymous deploy of {route}: {}", r.text);
    }
    w.reads(&w.call(Some("bob"), &reader, "").await, "anonymous", "bob", "direct");
    refused(&w.call(Some("bob"), &sw, "").await, CHAIN, "anonymous switch -> anonymous reader");
}

// ---- the grant ------------------------------------------------------------------------------------

async fn a_javascript_verb_without_the_grant_is_refused() {
    let Some(w) = world() else { return };
    let plain = w.js("alice", "plain", "", ASK).await;
    let rao = w.js("alice", "rao", "&runs_as=owner", ASK).await;
    for route in [&plain, &rao] {
        for who in [Some("bob"), Some("alice"), None] {
            refused(&w.call(who, route, "").await, NO_GRANT, &format!("{who:?} at {route}"));
        }
    }
}

async fn a_python_verb_without_the_grant_is_refused() {
    let Some(w) = world() else { return };
    let runner = artifact("../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm");
    if !runner.exists() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Py, "py_runner.wasm");
        return;
    }
    crate::bootstrap::bootstrap_py_runner(&w.st, runner.to_str().expect("utf8"));
    let route = w.r("pyplain");
    w.put_verb("alice", &route, PY, "", "def invoke(i):\n    return str(caller.invoker())\n").await;
    refused(&w.call(Some("bob"), &route, "").await, NO_GRANT, "python");

    // `except` around the read does not survive it.
    let route = w.r("pycatch");
    let src = "def invoke(i):\n    try:\n        caller.invoker()\n    except BaseException:\n        return 'caught'\n    return 'read'\n";
    w.put_verb("alice", &route, PY, "", src).await;
    refused(&w.call(Some("bob"), &route, "").await, NO_GRANT, "python except, no grant");
    let reader = w.r("pyreader");
    w.put_verb("site", &reader, PY, RAO, src).await;
    let sw = w.link("mallory", "pysw", "&runs_as=owner", &reader).await;
    let r = w.call(Some("bob"), &reader, "").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "read"), "control: a direct call reads");
    refused(&w.call(Some("bob"), &sw, "").await, CHAIN, "python except below mallory");
}

async fn try_catch_does_not_survive_a_refused_read() {
    let Some(w) = world() else { return };
    let src = r#"function invoke(i){ try { caller.invoker(); } catch(e) { return "caught"; } return "read"; }"#;
    let plain = w.js("alice", "plain", "", src).await;
    refused(&w.call(Some("bob"), &plain, "").await, NO_GRANT, "try/catch without the grant");
    let reader = w.js("site", "reader", RAO, src).await;
    let sw = w.link("mallory", "sw", "&runs_as=owner", &reader).await;
    let r = w.call(Some("bob"), &reader, "").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "read"), "control: a direct call reads");
    refused(&w.call(Some("bob"), &sw, "").await, CHAIN, "try/catch below mallory");
}

// ---- schedules and hooks --------------------------------------------------------------------------

/// Alice's `reader`, mallory's switch over it, and alice's log object. Returns `(reader, switch, log path)`.
async fn lent_world(w: &W) -> (String, String, String) {
    let reader = w.js("alice", "reader", RAO, ASK).await;
    let sw = w.link("mallory", "sw", "&runs_as=owner", &reader).await;
    let log = format!("{}log/1", w.p);
    let body = r#"{"x":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#;
    let r = send(&w.st, "PUT", &format!("/act/{log}"), Some("alice"), JSON_TYPE, body).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup log: {}", r.text);
    (reader, sw, log)
}

/// A root that records what composing `sw` answered under `key` of `log`.
fn recorder(sw: &str, log: &str, key: &str) -> String {
    format!(
        r#"function invoke(i){{ var r; try {{ r = compose("{sw}", ""); }} catch(e) {{ r = "ERR " + String(e); }} obj.setAt("{log}", "{key}", r); return "ran"; }}"#
    )
}

async fn logged(w: &W, log: &str, key: &str) -> String {
    let r = send(&w.st, "GET", &format!("/act/{log}"), Some("alice"), JSON_TYPE, "").await;
    assert_eq!(r.status, StatusCode::OK, "read the log: {}", r.text);
    r.json()[key].as_str().unwrap_or_else(|| panic!("the {key} verb did not run: {}", r.text)).to_string()
}

async fn a_hook_reaching_a_strangers_switch_is_refused_or_reads_the_registrant() {
    let Some(w) = world() else { return };
    let (reader, sw, log) = lent_world(&w).await;
    let hook = format!("{}obj/{{id}}:onCreate", w.p);
    w.put_verb("alice", &hook, JS, &format!("&object=allow&calls={sw}"), &recorder(&sw, &log, "hook")).await;
    let fire = |n: u32| {
        let uri = format!("/act/{}obj/{n}", w.p);
        let st = w.st.clone();
        async move {
            let r = send(&st, "PUT", &uri, Some("alice"), JSON_TYPE, r#"{"x":"1"}"#).await;
            assert_eq!(r.status, StatusCode::CREATED, "create {uri}: {}", r.text);
        }
    };
    fire(1).await;
    let got = logged(&w, &log, "hook").await;
    assert!(got.starts_with("ERR ") && got.contains("forbidden"), "unlisted: {got}");
    w.allow_via("alice", &reader, &["sub:mallory"]).await;
    fire(2).await;
    let got = logged(&w, &log, "hook").await;
    assert_eq!(got, json!({ "inv": w.name("alice", "alice") }).to_string(), "listed: the registrant");
}

async fn a_schedule_reaching_a_strangers_switch_is_refused_or_reads_the_registrant() {
    let Some(w) = world() else { return };
    let (reader, sw, log) = lent_world(&w).await;
    let root = w.js("alice", "root", &format!("&object=allow&calls={sw}"), &recorder(&sw, &log, "sched")).await;
    let body = json!({ "target": root, "intervalSeconds": 60 }).to_string();
    let r = send(&w.st, "POST", "/act/schedules", Some("alice"), JSON_TYPE, &body).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup schedule: {}", r.text);
    let now = crate::store::now_unix();
    assert_eq!(crate::registrations::fire_due_schedules(&w.st, now + 3600).await, 1, "setup: it fired");
    w.st.regs.firings_idle().await;
    let got = logged(&w, &log, "sched").await;
    assert!(got.starts_with("ERR ") && got.contains("forbidden"), "unlisted: {got}");
    w.allow_via("alice", &reader, &["sub:mallory"]).await;
    assert_eq!(crate::registrations::fire_due_schedules(&w.st, now + 7200).await, 1, "setup: it fired again");
    w.st.regs.firings_idle().await;
    let got = logged(&w, &log, "sched").await;
    assert_eq!(got, json!({ "inv": w.name("alice", "alice") }).to_string(), "listed: the registrant");
}

// ---- unchanged below a switch ----------------------------------------------------------------------

/// Unchanged by the rule.
async fn billing_and_actor_below_a_switch_are_the_callers() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = counting_executor(&store);
    let Some(w) = world_with(store, exec, prefix()) else { return };
    let src =
        r#"function invoke(i){ return JSON.stringify({actor: caller.actor() || null, subj: caller.subject()}); }"#;
    let route = w.js("alice", "bill", "&runs_as=owner", src).await;
    let calls = |who: &str| w.exec.ctx().quotas().account_usage(&CostAccount::principal(who)).1;
    let before = (calls("bob"), calls("alice"));
    let r = w.call(Some("bob"), &route, "").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json(), json!({ "actor": null, "subj": w.name("alice", "alice") }), "{}", r.text);
    assert_eq!((calls("bob"), calls("alice")), (before.0 + 1, before.1), "the caller is billed, not the owner");
}

// ---- a definition saved over an inherited verb (ADR-0215) ------------------------------------------

async fn a_definition_saved_over_an_inherited_verb_starts_without_the_list() {
    let Some(w) = world() else { return };
    let def = format!("{}obj/{{id}}:view", w.p);
    w.put_verb("alice", &def, JS, "", r#"function invoke(i){ return "v1"; }"#).await;
    let r = w
        .set_policy("alice", &def, &json!({ "read": ["public"], "execute": ["public"], "invokerVia": ["sub:site"] }))
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "setup policy: {}", r.text);
    let inst = format!("{}obj/7:view", w.p);
    let uri = format!("/act/{inst}/code");
    let r = send(&w.st, "PUT", &uri, Some("bob"), JS, r#"function invoke(i){ return "v2"; }"#).await;
    assert_eq!(r.status, StatusCode::CREATED, "bob saves over the inherited verb: {}", r.text);
    assert_eq!(w.policy("bob", &inst).await.get("invokerVia"), None, "bob's definition starts without the list");
    assert_eq!(w.policy("alice", &def).await["invokerVia"], json!(["sub:site"]), "the parent keeps it");
}

// ---- the policy member -----------------------------------------------------------------------------

async fn the_policy_member_on_every_store() {
    for b in backends() {
        let n = b.name;
        let open =
            || world_with(b.store.clone(), WasmtimeExecutor::new(b.store.clone()).expect("executor"), String::new());
        let Some(mut w) = open() else { return };
        w.p = prefix();
        let route = format!("{}r/{{id}}:view", w.p);
        let called = format!("{}r/1:view", w.p);
        w.put_verb("alice", &route, JS, RAO, ASK).await;
        assert_eq!(w.policy("alice", &route).await.get("invokerVia"), None, "[{n}] not shown while empty");

        w.allow_via("alice", &route, &["sub:site", "sub:carol"]).await;
        assert_eq!(w.policy("alice", &route).await["invokerVia"], json!(["sub:site", "sub:carol"]), "[{n}]");
        let r = w.set_policy("alice", &route, &json!({ "invokerVia": "sub:site" })).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] a single string: {}", r.text);
        let stored = json!(["sub:site"]);
        let shown =
            |p: Value| if p["invokerVia"].is_string() { json!([p["invokerVia"]]) } else { p["invokerVia"].clone() };
        assert_eq!(shown(w.policy("alice", &route).await), stored, "[{n}]");

        let many = |k: usize| (0..k).map(|i| format!("sub:u{i}")).collect::<Vec<_>>();
        let long = |len: usize| format!("sub:{}", "a".repeat(len - 4));
        for good in [json!(many(64)), json!([long(512)]), stored.clone()] {
            let r = w.set_policy("alice", &route, &json!({ "invokerVia": good })).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] at the bound: {}", r.text);
        }
        for bad in [
            json!("public"),
            json!(["owner"]),
            json!(["role:admin"]),
            json!(["group:g"]),
            json!(["scope:s"]),
            json!(["claim:a=b"]),
            json!(["prop:for"]),
            json!(["sub:ok", "public"]),
            json!(many(65)),
            json!([long(513)]),
            json!(5),
            json!([5]),
            json!({}),
        ] {
            let r = w.set_policy("alice", &route, &json!({ "invokerVia": bad })).await;
            let shortened: String = bad.to_string().chars().take(40).collect();
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {shortened}: {}", r.text);
            assert_eq!(r.json()["restact_code"], "invalid-input", "[{n}] {shortened}: {}", r.text);
            assert!(!r.text.contains("unknown policy member"), "[{n}] {shortened}: the member is unknown: {}", r.text);
        }
        assert_eq!(shown(w.policy("alice", &route).await), stored, "[{n}] a refused write changes nothing");

        // Owner only: a write grant does not reach the list.
        let r = w.set_policy("alice", &route, &json!({ "write": ["owner", "sub:bob"] })).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] an omitted member: {}", r.text);
        assert_eq!(shown(w.policy("alice", &route).await), stored, "[{n}] omitted keeps");
        let r = w.set_policy("bob", &route, &json!({ "invokerVia": ["sub:bob"] })).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] a non-owner writer: {}", r.text);
        assert_eq!(shown(w.policy("alice", &route).await), stored, "[{n}]");

        let d = send(&w.st, "GET", "/.well-known/restact", Some("alice"), JSON_TYPE, "").await;
        assert_eq!(d.status, StatusCode::OK, "[{n}] {}", d.text);
        assert!(d.text.contains(&route), "[{n}] discovery lists the verb");
        assert!(!d.text.contains("invokerVia"), "[{n}] the list is not in the descriptor");

        // Redeploy, code replacement, rollback.
        w.put_verb("alice", &route, JS, RAO, ASK).await;
        assert_eq!(shown(w.policy("alice", &route).await), stored, "[{n}] redeploy keeps");
        let code = format!("/act/{}/code", enc(&route));
        let r = send(&w.st, "PUT", &code, Some("alice"), JS, &format!("{ASK} // v2")).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] code replacement: {}", r.text);
        assert_eq!(shown(w.policy("alice", &route).await), stored, "[{n}] code replacement keeps");
        let history = format!("/act/{}/history", enc(&route));
        let h = send(&w.st, "GET", &history, Some("alice"), JSON_TYPE, "").await;
        assert_eq!(h.status, StatusCode::OK, "[{n}] history: {}", h.text);
        let h = h.json();
        let entries = h.as_array().or_else(|| h["history"].as_array()).or_else(|| h["entries"].as_array());
        let entry = entries.and_then(|e| e.iter().find(|e| e["sourceSha256"].is_string()).cloned());
        let entry = entry.unwrap_or_else(|| panic!("[{n}] no script entry in the history: {h}"));
        let mut target = serde_json::Map::new();
        for k in ["sha256", "sourceSha256", "sourceMediaType"] {
            if let Some(v) = entry.get(k) {
                target.insert(k.to_string(), v.clone());
            }
        }
        let uri = format!("/act/{}/rollback", enc(&route));
        let r = send(&w.st, "POST", &uri, Some("alice"), JSON_TYPE, &Value::Object(target).to_string()).await;
        assert!(r.status.is_success(), "[{n}] rollback: {} {}", r.status, r.text);
        assert_eq!(shown(w.policy("alice", &route).await), stored, "[{n}] rollback keeps");

        // Restart: a new executor over the same store shows the list and applies it.
        let p = w.p.clone();
        drop(w);
        let Some(mut w) = open() else { return };
        w.p = p;
        assert_eq!(shown(w.policy("alice", &route).await), stored, "[{n}] restart keeps");
        let site = w.link("site", "site", "&runs_as=owner", &called).await;
        w.reads(&w.call(Some("bob"), &site, "").await, "alice", "bob", &format!("[{n}] in force after restart"));
        w.allow_via("alice", &route, &[]).await;
        assert_eq!(w.policy("alice", &route).await.get("invokerVia"), None, "[{n}] [] clears");
        refused(&w.call(Some("bob"), &site, "").await, CHAIN, &format!("[{n}] cleared"));

        // admin-reown clears it.
        w.allow_via("alice", &route, &["sub:site"]).await;
        let body =
            json!({"from": "alice", "to": "carol", "path": format!("{}r", w.p), "subtree": true, "dryRun": false});
        let r = send(&w.st, "POST", "/admin/reown", Some("op"), JSON_TYPE, &body.to_string()).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] reown: {}", r.text);
        assert_eq!(w.policy("carol", &route).await.get("invokerVia"), None, "[{n}] reown clears");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invoker_chain() {
    run_async_cases!(
        another_owners_switch_below_the_caller_is_refused,
        a_hook_answers_its_site_only_when_it_lists_the_site,
        a_ban_list_and_an_allow_list_never_answer_below_a_strangers_switch,
        a_chain_of_the_callers_or_the_owners_own_frames_reads_the_caller,
        a_later_step_cannot_repair_an_unlisted_edge,
        a_write_made_before_a_refused_read_is_not_stored,
        a_verb_that_does_not_ask_works_below_any_switch,
        an_anonymous_originator_still_reads_none,
        an_anonymous_originator_below_an_unlisted_switch_is_refused,
        the_anonymous_owner_does_not_count,
        a_javascript_verb_without_the_grant_is_refused,
        a_python_verb_without_the_grant_is_refused,
        try_catch_does_not_survive_a_refused_read,
        a_hook_reaching_a_strangers_switch_is_refused_or_reads_the_registrant,
        a_schedule_reaching_a_strangers_switch_is_refused_or_reads_the_registrant,
        billing_and_actor_below_a_switch_are_the_callers,
        a_definition_saved_over_an_inherited_verb_starts_without_the_list,
        the_policy_member_on_every_store,
    );
}
