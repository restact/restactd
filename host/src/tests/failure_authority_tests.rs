//! Who is shown `restact_failure` on a synchronous answer (ADR-0214): a caller the server would let
//! replace the code that failed, and no one else. Refused cells compare the whole answer with that of a
//! second verb that failed with other text.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{ObjectBinding, Policy};
use crate::store::{MemStore, Store};
use crate::tests::failure_detail_tests::{
    assert_fixed, assert_no_runtime_text, assert_same, deploy, deploy_failing, deploy_js, isolated_state, js_runner,
    ns, run, state, worlds, Failing, MARK,
};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{call, create, token, token_with, Resp, SECRET};
use crate::tests::sec_principal_tests::stock;
use crate::tests::webhook_verify_tests::{self as webhook, Be, Counting, Opts, Rig, KEY};
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

/// This module's owner. Grant and sub-token mints are rate-limited per subject across the whole test
/// process, so it shares none with other modules.
const OWNER: &str = "fa-owner";

fn py() -> bool {
    crate::tests::http_verb_py_tests::py_runner().is_some()
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

async fn get(st: &Arc<AppState>, who: Option<&str>, path: &str) -> Resp {
    stock(st, "GET", &format!("/act/{path}"), who, &[], None).await
}

/// Invoke `route` with an `Idempotency-Key`.
async fn run_keyed(st: &Arc<AppState>, who: &str, route: &str, key: &str) -> Resp {
    stock(st, "POST", &format!("/act/{route}"), Some(who), &[("idempotency-key", key)], Some(json!({}))).await
}

pub(super) async fn put_object(st: &Arc<AppState>, who: &str, path: &str, body: Value) {
    let body_text = body.to_string();
    let r = stock(st, "PUT", &format!("/act/{path}"), Some(who), &[], Some(body)).await;
    assert!(r.status.is_success(), "setup PUT {path} {body_text}: {} {}", r.status, r.text);
}

pub(super) async fn set_policy(st: &Arc<AppState>, who: &str, route: &str, policy: Value) {
    let r = stock(st, "PUT", &format!("/act/{}/policy", enc(route)), Some(who), &[], Some(policy)).await;
    assert!(r.status.is_success(), "setup policy of {route}: {} {}", r.status, r.text);
}

/// Lets `carol` replace the code of `route`, which alice owns.
pub(super) async fn admit_carol(st: &Arc<AppState>, owner: &str, route: &str) {
    set_policy(st, &token(owner), route, json!({"write": ["owner", "sub:carol"], "execute": ["public"]})).await;
}

/// A delegated access token by which `bob` acts for alice.
pub(super) async fn delegated(st: &Arc<AppState>, owner: &str, read_only: bool) -> String {
    let g = create(st, &token(owner), "bob", json!({ "read_only": read_only })).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let r = ok(xchg(st, &id, &token("bob"), ACCESS_TYPE).await);
    r.json["access_token"].as_str().expect("access_token").to_string()
}

pub(super) async fn sub_token(st: &Arc<AppState>, owner: &str, prefix: &str) -> String {
    // The prefix must be an object the owner can read; one that another owns already is.
    let at = format!("/act/{prefix}");
    stock(st, "PUT", &at, Some(&token(owner)), &[], Some(json!({"k": 1}))).await;
    let r = call(st, "POST", "/act/tokens/sub", Some(&token(owner)), Some(json!({ "prefix": prefix }))).await;
    r.json["token"].as_str().unwrap_or_else(|| panic!("no sub-token: {}", r.text)).to_string()
}

fn sentence(how: Failing) -> &'static str {
    match how.status_and_code().1 {
        "trap" => crate::failure::TRAP_DETAIL,
        _ => crate::failure::SCRIPT_ERROR_DETAIL,
    }
}

fn no_store(r: &Resp) -> bool {
    r.headers.get_all(header::CACHE_CONTROL).iter().any(|v| v.to_str().is_ok_and(|v| v.contains("no-store")))
}

/// A permitted caller: the fixed status, code and sentence, plus the member and `no-store`.
#[track_caller]
fn assert_member(what: &str, r: &Resp, how: Failing) -> Value {
    let (status, code) = how.status_and_code();
    assert_eq!(r.status, status, "{what}: {}", r.text);
    assert_eq!(r.json["restact_code"], code, "{what}: {}", r.text);
    assert_eq!(r.json["detail"], sentence(how), "{what}: the text belongs in the member alone: {}", r.text);
    let member = r.json["restact_failure"].clone();
    assert!(member["message"].as_str().is_some_and(|m| !m.is_empty()), "{what}: no member: {}", r.text);
    assert!(no_store(r), "{what}: an answer with the member is not stored: {:?}", r.headers);
    member
}

/// The member of a script verb names the failed verb's route and holds `text`.
#[track_caller]
fn assert_script_member(what: &str, r: &Resp, how: Failing, route: &str, text: &str) -> Value {
    let member = assert_member(what, r, how);
    assert!(member["message"].as_str().is_some_and(|m| m.contains(text)), "{what}: {member}");
    assert_eq!(member["source"]["name"], route, "{what}: {member}");
    member
}

/// A refused caller: nothing of the failure, and the bytes a verb with other text answers.
#[track_caller]
fn assert_refused(what: &str, r: &Resp, how: Failing, same_as: &Resp) {
    assert_fixed(what, r, how);
    assert_same(what, r, same_as);
}

/// The answers of two verbs that differ only in what they fail with, as one caller.
async fn pair(st: &Arc<AppState>, who: Option<&str>, a: &str, b: &str) -> (Resp, Resp) {
    (run(st, who, a).await, run(st, who, b).await)
}

// ---- the authority test against the replacement itself ----------------------------------------

/// The principal and delegation a bearer authenticates as.
async fn authenticated(
    st: &Arc<AppState>,
    bearer: Option<&str>,
) -> (crate::auth::Principal, Option<crate::delegation::Delegation>) {
    let mut h = HeaderMap::new();
    if let Some(t) = bearer {
        h.insert(header::AUTHORIZATION, format!("Bearer {t}").parse().unwrap());
    }
    let auth = crate::edge_auth::authenticate_request_inner(st, &h);
    let (p, _, d) =
        crate::server::middleware::with_delegation_recognised(true, auth).await.expect("a valid credential");
    (p, d)
}

fn code_sha(st: &Arc<AppState>, route: &str) -> String {
    let r = st.store.deployment(route).expect("read").unwrap_or_else(|| panic!("no record for {route}"));
    r.source_sha256.unwrap_or(r.sha256)
}

pub(super) async fn replaced(st: &Arc<AppState>, bearer: Option<&str>, route: &str, entry: &str) -> (bool, String) {
    let mut b = Request::builder()
        .method("PUT")
        .uri(format!("/act/{}/code", enc(route)))
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "text/javascript");
    if let Some(t) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = b.body(Body::from(format!("function {entry}(i){{ return 'replaced'; }}"))).unwrap();
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status.is_success(), format!("{status} {}", String::from_utf8_lossy(&body)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Plain,
    WriteCarol,
    WritePublic,
    RunsAsOwner,
    InvokerGrant,
    Hook,
    Native,
    /// `write` names carol and not the owner.
    WriteNarrowed,
    /// The anchor object's `$policy` no longer lets the verb's owner write it.
    AnchorShut,
    /// A root-scope verb, on a host whose named operator is the verb's owner.
    RootScope,
    /// A webhook receiver that checks its sender's signature; carol holds `write`.
    VerifyGated,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Who {
    Owner,
    Carol,
    Stranger,
    Anonymous,
    ReadOnlyDelegate,
    WriteDelegate,
    SubToken,
}

/// `may_replace_code` is true exactly when `PUT :verb/code` succeeds for the same credential. On lent
/// authority it is further bound to the owner with a full credential, and it is false for code that
/// has been replaced since.
#[tokio::test]
async fn the_authority_test_agrees_with_replacing_the_code() {
    if js_runner().is_none() {
        return;
    }
    use Shape::*;
    let mut wrong = Vec::new();
    let (mut accepted, mut refused) = (0, 0);
    for binding in [ObjectBinding::Implicit, ObjectBinding::Strict] {
        for shape in [
            Plain,
            WriteCarol,
            WritePublic,
            RunsAsOwner,
            InvokerGrant,
            Hook,
            Native,
            WriteNarrowed,
            AnchorShut,
            RootScope,
            VerifyGated,
        ] {
            for who in [
                Who::Owner,
                Who::Carol,
                Who::Stranger,
                Who::Anonymous,
                Who::ReadOnlyDelegate,
                Who::WriteDelegate,
                Who::SubToken,
            ] {
                // A coupled binding mode admits no root-scope verb.
                if shape == RootScope && binding == ObjectBinding::Strict {
                    continue;
                }
                let cell = format!("{binding:?} {shape:?} {who:?}");
                let n = ns();
                let (obj, route) = match shape {
                    Hook => (format!("{n}/1"), format!("{n}/{{id}}:onCreate")),
                    RootScope => (n.clone(), format!("{{id}}:r{n}")),
                    _ => (n.clone(), format!("{n}:run")),
                };
                let native = (shape == Native).then(|| route.clone());
                let owner = format!("own-{n}");
                let operator = (shape == RootScope).then(|| owner.clone());
                let st = bound_state(binding, operator, shape == VerifyGated, |exec| {
                    if let Some(route) = &native {
                        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(&owner));
                        spec.policy.write = vec![crate::policy::Subject::Public];
                        exec.register_native_verb(route, spec, Arc::new(|_| Ok(Vec::new())));
                    }
                });
                let alice = token(&owner);
                if shape == Hook {
                    put_object(&st, &alice, &n, json!({"k": 1})).await;
                }
                put_object(&st, &alice, &obj, json!({"k": 1})).await;
                let extra = match shape {
                    RunsAsOwner => "&runs_as=owner",
                    InvokerGrant => "&invoker=1&object=allow",
                    Hook => "&object=allow",
                    _ => "",
                };
                if shape == VerifyGated {
                    deploy_verify_gated(&st, &owner, &route).await;
                } else if shape != Native {
                    deploy_js(&st, &alice, &route, extra, "function invoke(i){ return 'first'; }").await;
                }
                match shape {
                    WriteCarol | RunsAsOwner | InvokerGrant | Hook | VerifyGated => {
                        admit_carol(&st, &owner, &route).await
                    }
                    WritePublic => {
                        set_policy(&st, &alice, &route, json!({"write": ["public"], "execute": ["public"]})).await
                    }
                    WriteNarrowed => {
                        set_policy(&st, &alice, &route, json!({"write": ["sub:carol"], "execute": ["public"]})).await
                    }
                    AnchorShut => {
                        let shut = json!({"k": 1, "$policy": {"read": ["public"], "write": ["sub:carol"]}});
                        put_object(&st, &alice, &obj, shut).await
                    }
                    Plain | Native | RootScope => {}
                }
                let bearer = match who {
                    Who::Owner => Some(alice.clone()),
                    Who::Carol => Some(token("carol")),
                    Who::Stranger => Some(token("dave")),
                    Who::Anonymous => None,
                    Who::ReadOnlyDelegate => Some(delegated(&st, &owner, true).await),
                    Who::WriteDelegate => Some(delegated(&st, &owner, false).await),
                    Who::SubToken => Some(sub_token(&st, &owner, &n).await),
                };
                let (principal, delegation) = authenticated(&st, bearer.as_deref()).await;
                let sha = if shape == Native { String::new() } else { code_sha(&st, &route) };
                let test = |sha: &str, lent: bool| {
                    crate::management::may_replace_code(&st, &principal, &delegation, &route, sha, lent)
                };
                let (now, on_lent, stale) = (test(&sha, false), test(&sha, true), test(&"0".repeat(64), false));
                let entry = if shape == VerifyGated { "handle" } else { "invoke" };
                let (put, answer) = replaced(&st, bearer.as_deref(), &route, entry).await;
                accepted += usize::from(put);
                refused += usize::from(!put);
                if now != put {
                    wrong.push(format!("{cell}: may_replace_code={now}, PUT code answered {answer}"));
                }
                if on_lent != (put && who == Who::Owner) {
                    wrong.push(format!("{cell}: on lent authority may_replace_code={on_lent}, PUT={put}"));
                }
                if stale {
                    wrong.push(format!("{cell}: true for a hash the verb does not hold"));
                }
            }
        }
    }
    assert!(accepted > 0 && refused > 0, "the matrix saw both outcomes: {accepted} accepted, {refused} refused");
    assert!(wrong.is_empty(), "{} cells disagree:\n{}", wrong.len(), wrong.join("\n"));
}

/// A verify-gated receiver, with a secret bound to the route and its owner.
async fn deploy_verify_gated(st: &Arc<AppState>, owner: &str, route: &str) {
    let path = format!("ws/1/secrets/{}", ns());
    let verifiers = format!(r#"[{{"route":"{route}","owner":"{owner}"}}]"#);
    put_object(st, &token(owner), &path, json!({"verifiers": verifiers})).await;
    let (status, text) = crate::tests::test_support::seal(st, Some(&token(owner)), &path, KEY).await;
    assert!(status.is_success(), "setup: the value is sealed: {status} {text}");
    let extra = format!("&http=true&request_headers=x-github-event&verify=github&verify_secret={path}&llm=deny");
    deploy_js(st, &token(owner), route, &extra, "function handle(i){ return {status: 200}; }").await;
    let info = st.exec.verb_info(route).expect("deployed");
    assert!(info.http.is_some_and(|h| h.verify.is_some()), "setup: {route} is verify-gated");
}

/// `verifies` also turns on webhook verification, with the secrets mount and egress it needs.
fn bound_state(
    binding: ObjectBinding,
    operator: Option<String>,
    verifies: bool,
    natives: impl FnOnce(&WasmtimeExecutor),
) -> Arc<AppState> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    natives(&exec);
    let webhooks = verifies.then(|| {
        let backend = Arc::new(Counting::default());
        let (wrapped, cache) = crate::http_verb::webhook::keys::wrap_for_boot(backend);
        let crate::egress::EgressBoot::On { config: egress, .. } = crate::egress::decide_egress_boot(
            Some("api.example.com:443"),
            Some("ws/{ws}/connectors"),
            false,
            true,
            Default::default(),
        ) else {
            panic!("egress did not configure");
        };
        exec.set_egress_config(egress.clone());
        exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
        exec.set_secrets_backend(wrapped.clone());
        (egress, wrapped, cache)
    });
    let st =
        crate::tests::http_tests::mk_state_bound(Arc::new(exec), Some(SECRET.to_vec()), Default::default(), binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    if let Some((egress, backend, cache)) = webhooks {
        st.egress = Some(egress);
        st.secrets_mount = Some("ws/{ws}/secrets/{name}".to_string());
        st.secrets_backend = Some(backend);
        st.webhook_keys = Some(cache);
        st.http_verbs = crate::http_verb::config_from_values(&crate::http_verb::EnvValues {
            handlers: Some("1"),
            webhook: Some("1"),
            secrets_mount: true,
            ..Default::default()
        })
        .expect("the switches parse");
    }
    if let Some(sub) = operator {
        st.reset_policy = Some(vec![crate::policy::Subject::Sub(sub)]);
    }
    let st = Arc::new(st);
    if let Some(js) = js_runner() {
        crate::bootstrap::bootstrap_js_runner(&st, &js);
    }
    crate::discovery::refresh_advertised_features(&st);
    st
}

/// A fault reading what the test needs withholds: it never widens to a yes.
#[tokio::test]
async fn a_store_fault_in_the_authority_test_withholds() {
    if js_runner().is_none() {
        return;
    }
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    let st = state(fault.clone());
    let route = format!("{}:run", ns());
    let alice = token(OWNER);
    deploy_js(&st, &alice, &route, "", "function invoke(i){ return 'ok'; }").await;
    let sha = code_sha(&st, &route);
    let (principal, delegation) = authenticated(&st, Some(&alice)).await;
    let test = || crate::management::may_replace_code(&st, &principal, &delegation, &route, &sha, false);
    assert!(test(), "the owner passes on a healthy store");
    fault.fail_deployment_read(&route);
    let faulted = test();
    assert!(fault.injected() > 0, "the test never read the record");
    assert!(!faulted, "a fault read as a yes");
}

/// A worker drops a route over the wire bound, so the in-process test withholds it too, however high the
/// host's own route limit is.
#[tokio::test]
async fn a_route_too_long_to_cross_from_a_worker_is_withheld() {
    if js_runner().is_none() {
        return;
    }
    let st = state(Arc::new(MemStore::new()));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.max_route_bytes = 2 * crate::failure::ROUTE_MAX_BYTES;
    let st = Arc::new(st);
    // The object path has its own cap, so the length is in the verb name.
    let route = format!("{}:{}", ns(), "a".repeat(crate::failure::ROUTE_MAX_BYTES));
    let alice = token(OWNER);
    deploy_js(&st, &alice, &route, "", "function invoke(i){ return 'ok'; }").await;
    let sha = code_sha(&st, &route);
    let (principal, delegation) = authenticated(&st, Some(&alice)).await;
    assert!(!crate::management::may_replace_code(&st, &principal, &delegation, &route, &sha, false));
    let (put, answer) = replaced(&st, Some(&alice), &route, "invoke").await;
    assert!(put, "only the length withholds: {answer}");
}

// ---- refused callers ---------------------------------------------------------------------------

/// A read-only delegated token and a path sub-token of the owner are not shown the member; the
/// owner's own token is.
#[tokio::test]
async fn a_reduced_credential_of_the_owner_is_refused() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let n = ns();
        let alice = token(OWNER);
        let (a, b) = (format!("{n}/a:run"), format!("{n}/b:run"));
        for (route, text) in [(&a, format!("{MARK}-a")), (&b, format!("{MARK}-other-text"))] {
            let src = format!("function invoke(i){{\n throw new Error(\"{text}\");\n}}");
            deploy_kind(&st, &alice, route, "function", "", &src).await;
        }
        let what = format!("{name} read-only delegate");
        let tok = delegated(&st, OWNER, true).await;
        let (ra, rb) = (get(&st, Some(&tok), &a).await, get(&st, Some(&tok), &b).await);
        assert_refused(&what, &ra, Failing::Js, &rb);
        // A path sub-token reaches no verb, so no failure is its to read.
        let r = get(&st, Some(&sub_token(&st, OWNER, &n).await), &a).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{name} sub-token: {}", r.text);
        assert_no_runtime_text(&format!("{name} sub-token"), &r);
        assert_script_member(&name, &get(&st, Some(&alice), &a).await, Failing::Js, &a, MARK);
    }
}

async fn deploy_kind(st: &Arc<AppState>, who: &str, route: &str, kind: &str, extra: &str, src: &str) {
    let uri =
        format!("/act/modules?verb={}&kind={kind}&exec=public&wall_ms=30000&lang=text/javascript{extra}", enc(route));
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let text = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    assert_eq!(status, StatusCode::CREATED, "deploy {route}: {}", String::from_utf8_lossy(&text));
}

pub(super) fn throwing(text: &str) -> String {
    format!("function invoke(i){{\n throw new Error(\"{text}\");\n}}")
}

/// A `write` grant is not enough where only the owner replaces the code.
#[tokio::test]
async fn a_write_grantee_of_an_owner_only_verb_is_refused() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        for (shape, extra) in [
            ("hook-named", "&object=allow"),
            ("runs_as=owner", "&runs_as=owner"),
            ("invoker grant", "&invoker=1&object=allow"),
        ] {
            let what = format!("{name} {shape}");
            let (alice, carol) = (token(OWNER), token("carol"));
            let mut routes = Vec::new();
            for text in [format!("{MARK}-a"), format!("{MARK}-other-text")] {
                let n = ns();
                let (route, at) = match shape {
                    "hook-named" => (format!("{n}/{{id}}:onCreate"), format!("{n}/1:onCreate")),
                    _ => (format!("{n}:run"), format!("{n}:run")),
                };
                deploy_js(&st, &alice, &route, extra, &throwing(&text)).await;
                admit_carol(&st, OWNER, &route).await;
                routes.push((route, at));
            }
            let (ra, rb) = pair(&st, Some(&carol), &routes[0].1, &routes[1].1).await;
            assert_refused(&what, &ra, Failing::Js, &rb);
            let owner = run(&st, Some(&alice), &routes[0].1).await;
            assert_script_member(&what, &owner, Failing::Js, &routes[0].0, MARK);
        }
    }
}

/// A verify-gated verb is reached by a signed delivery alone, which runs as anonymous. A credential
/// sent with it, its owner's included, shows nothing.
#[tokio::test]
async fn a_failed_signed_delivery_shows_no_member() {
    for be in [Be::InProc, Be::Proc] {
        if be == Be::Proc && crate::tests::delegation_stamp_tests::host_binary().is_none() {
            continue;
        }
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let mut routes = Vec::new();
        for text in [format!("{MARK}-a"), format!("{MARK}-other-text")] {
            let src = format!("function handle(i){{\n throw new Error(\"{text}\");\n}}");
            let g = webhook::gated(&rig.st, OWNER, "github", &src, "").await;
            admit_carol(&rig.st, OWNER, &g.route).await;
            routes.push(g.route);
        }
        for (n, (who, bearer)) in
            [("no credential", None), ("carol", Some(token("carol"))), ("the owner", Some(token(OWNER)))]
                .into_iter()
                .enumerate()
        {
            let body = json!({ "n": n });
            let signed = webhook::github(KEY, body.to_string().as_bytes());
            let headers: Vec<(&str, &str)> = signed.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let mut answers = Vec::new();
            for route in &routes {
                let path = format!("/act/{route}");
                answers.push(stock(&rig.st, "POST", &path, bearer.as_deref(), &headers, Some(body.clone())).await);
            }
            let what = format!("{be:?} delivery with {who}");
            assert_refused(&what, &answers[0], Failing::Js, &answers[1]);
        }
    }
}

#[tokio::test]
async fn an_anonymous_caller_is_refused_even_where_write_is_public() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let n = ns();
        let alice = token(OWNER);
        let (a, b) = (format!("{n}a:run"), format!("{n}b:run"));
        for (route, text) in [(&a, format!("{MARK}-a")), (&b, format!("{MARK}-other-text"))] {
            deploy_js(&st, &alice, route, "", &throwing(&text)).await;
            set_policy(&st, &alice, route, json!({"write": ["public"], "execute": ["public"]})).await;
        }
        let (ra, rb) = pair(&st, None, &a, &b).await;
        assert_refused(&name, &ra, Failing::Js, &rb);
    }
}

/// A stored answer is not a way around the test: after the grant is removed, or to a reduced
/// credential, the same `Idempotency-Key` shows nothing.
#[tokio::test]
async fn an_idempotent_replay_is_tested_for_the_caller_who_replays() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let n = ns();
        let (alice, carol) = (token(OWNER), token("carol"));
        let route = format!("{n}/a:run");
        deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
        admit_carol(&st, OWNER, &route).await;
        let first = run_keyed(&st, &carol, &route, "k-carol").await;
        assert_script_member(&format!("{name} carol"), &first, Failing::Js, &route, MARK);
        set_policy(&st, &alice, &route, json!({"write": ["owner"], "execute": ["public"]})).await;
        let again = run_keyed(&st, &carol, &route, "k-carol").await;
        assert_no_runtime_text(&format!("{name} carol after her grant was removed"), &again);

        let first = run_keyed(&st, &alice, &route, "k-alice").await;
        assert_script_member(&format!("{name} alice"), &first, Failing::Js, &route, MARK);
        let sub = sub_token(&st, OWNER, &n).await;
        let again = run_keyed(&st, &sub, &route, "k-alice").await;
        assert_no_runtime_text(&format!("{name} alice's sub-token"), &again);
    }
}

/// The test is made on the verb that failed, not the one the request named.
#[tokio::test]
async fn the_test_is_made_on_the_failed_callee() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        for how in [Failing::Js, Failing::Py, Failing::Trap] {
            if matches!(how, Failing::Py) && !py() {
                continue;
            }
            let what = format!("{name} composed {how:?}");
            let (alice, carol, bob) = (token(OWNER), token("carol"), token("bob"));
            let mut outers = Vec::new();
            let mut callees = Vec::new();
            for (by, text) in [(how, format!("{MARK}-c")), (how.other(), format!("{MARK}-other-text"))] {
                let n = ns();
                let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
                deploy_failing(&st, &carol, &callee, by, &text).await;
                let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
                deploy_js(&st, &alice, &outer, &format!("&calls={callee}"), &src).await;
                outers.push(outer);
                callees.push(callee);
            }
            for (who, tok) in [("alice, who wrote the outer verb", &alice), ("bob", &bob)] {
                let (ra, rb) = pair(&st, Some(tok), &outers[0], &outers[1]).await;
                assert_refused(&format!("{what} as {who}"), &ra, how, &rb);
            }
            let r = run(&st, Some(&carol), &outers[0]).await;
            let member = assert_member(&format!("{what} as carol"), &r, how);
            if !matches!(how, Failing::Trap) {
                assert_eq!(member["source"]["name"], callees[0].as_str(), "{what}: {member}");
            }
        }
    }
}

/// Code that ran on lent authority can hold what its own `write` grant does not let a caller read, so
/// only its owner is shown the member.
#[tokio::test]
async fn a_failure_on_lent_authority_is_shown_to_the_failed_verbs_owner_alone() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let (alice, carol) = (token(OWNER), token("carol"));
        let mut outers = Vec::new();
        let mut callees = Vec::new();
        for text in [format!("{MARK}-private"), format!("{MARK}-private-longer")] {
            let n = ns();
            let (obj, callee, outer) = (format!("{n}o"), format!("{n}o:peek"), format!("{n}r:run"));
            put_object(&st, &alice, &obj, json!({ "secret": text })).await;
            let peek = "function invoke(i){\n throw new Error(obj.get(\"secret\"));\n}";
            deploy_js(&st, &alice, &callee, "&object=allow", peek).await;
            admit_carol(&st, OWNER, &callee).await;
            let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
            deploy_js(&st, &alice, &outer, &format!("&runs_as=owner&calls={callee}"), &src).await;
            outers.push(outer);
            callees.push(callee);
        }
        let (ra, rb) = pair(&st, Some(&carol), &outers[0], &outers[1]).await;
        assert_refused(&format!("{name} a writer of the callee"), &ra, Failing::Js, &rb);
        let r = run(&st, Some(&alice), &outers[0]).await;
        assert_script_member(&format!("{name} the owner"), &r, Failing::Js, &callees[0], MARK);
        // The owner's own reduced credential does not carry the owner's full authority.
        let delegate = delegated(&st, OWNER, false).await;
        let (ra, rb) = pair(&st, Some(&delegate), &outers[0], &outers[1]).await;
        assert_refused(&format!("{name} the owner's delegate"), &ra, Failing::Js, &rb);
    }
}

/// The facet carries no member until it can make the test on its own surface.
#[tokio::test]
async fn the_mcp_facet_shows_no_member() {
    if js_runner().is_none() {
        return;
    }
    let st = state(Arc::new(MemStore::new()));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = true;
    let st = Arc::new(st);
    let route = format!("{}:run", ns());
    let alice = token(OWNER);
    deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "call_action", "arguments": {"route": route}}});
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("script-error"), "the call ran and failed: {text}");
    assert!(!text.contains(MARK) && !text.contains("restact_failure"), "{text}");
}

// ---- permitted callers -------------------------------------------------------------------------

/// The message, the failed verb's route, the position and the frames, as the runner reports them.
/// A refused query parameter answers before the verb runs, so the owner reads which parameter it was and
/// nothing of a failure.
#[tokio::test]
async fn a_refused_query_parameter_of_a_failing_verb_carries_no_member() {
    for (name, st, _dir) in worlds() {
        let owner = token(OWNER);
        let route = format!("{}q:run", ns());
        deploy_failing(&st, &owner, &route, Failing::Trap, &format!("{MARK}-q")).await;
        assert_member(&format!("{name} control"), &run(&st, Some(&owner), &route).await, Failing::Trap);

        let r = run(&st, Some(&owner), &format!("{route}?zz=1")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}: {}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-input", "{name}: {}", r.text);
        assert_eq!(r.json["errors"][0]["source"]["parameter"], "zz", "{name}: {}", r.text);
        assert_no_runtime_text(&name, &r);
    }
}

#[tokio::test]
async fn the_owner_reads_the_message_and_the_source_position() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let n = ns();
        let alice = token(OWNER);
        let route = format!("{n}/{{id}}:recount");
        deploy_js(&st, &alice, &route, "", "function invoke(i){\n    throw new Error('boom');\n}").await;
        let r = run(&st, Some(&alice), &format!("{n}/7:recount")).await;
        let member = assert_member(&name, &r, Failing::Js);
        let at = json!({"name": route});
        assert_eq!(
            member,
            json!({"message": "Error: boom", "source": at, "line": 2, "column": 15,
                "stackFrames": [{"name": "invoke", "source": at, "line": 2, "column": 15}]}),
            "{name}"
        );
    }
}

/// Python reports a line and no column; frames are innermost first, and no source line is served.
#[tokio::test]
async fn the_owner_reads_a_python_traceback_without_source_lines() {
    if !py() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let route = format!("{}:run", ns());
        let alice = token(OWNER);
        let src = "def inner():\n    raise ValueError('nested')\n\ndef invoke(input):\n    return inner()\n";
        deploy(&st, &alice, &route, "text/x-python", "", src.as_bytes().to_vec()).await;
        let r = run(&st, Some(&alice), &route).await;
        let member = assert_member(&name, &r, Failing::Py);
        let at = json!({"name": route});
        assert_eq!(
            member,
            json!({"message": "ValueError: nested", "source": at, "line": 2,
                "stackFrames": [{"name": "inner", "source": at, "line": 2},
                    {"name": "invoke", "source": at, "line": 5}]}),
            "{name}"
        );
    }
}

/// A trap has a message and no position. A call of `request` in a verb that is not an HTTP verb names the
/// call and the declaration it needs (ADR-0161 D6).
#[tokio::test]
async fn the_owner_reads_a_traps_message_alone() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let alice = token(OWNER);
        let route = format!("{}a:run", ns());
        deploy_failing(&st, &alice, &route, Failing::Trap, MARK).await;
        let member = assert_member(&name, &run(&st, Some(&alice), &route).await, Failing::Trap);
        let keys: Vec<&String> = member.as_object().expect("object").keys().collect();
        assert_eq!(keys, ["message"], "{name}: {member}");

        let route = format!("{}b:run", ns());
        deploy_js(&st, &alice, &route, "", "function invoke(i){ return request.method(); }").await;
        let member = assert_member(&name, &run(&st, Some(&alice), &route).await, Failing::Trap);
        let message = member["message"].as_str().unwrap_or_default();
        assert!(message.contains("request.method") && message.contains("http=true"), "{name}: {member}");
    }
}

#[tokio::test]
async fn every_way_a_script_ends_in_error_has_a_message() {
    if js_runner().is_none() {
        return;
    }
    let st = state(Arc::new(MemStore::new()));
    let alice = token(OWNER);
    for (what, src, text) in [
        ("a thrown string", "function invoke(i){ throw 'plain-thrown'; }", "plain-thrown"),
        (
            "a rejected promise",
            "function invoke(i){ return Promise.reject(new Error('rejected-one')); }",
            "rejected-one",
        ),
        ("a promise that never settles", "function invoke(i){ return new Promise(function(){}); }", "never settled"),
    ] {
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, "", src).await;
        let member = assert_member(what, &run(&st, Some(&alice), &route).await, Failing::Js);
        assert!(member["message"].as_str().is_some_and(|m| m.contains(text)), "{what}: {member}");
    }
}

/// Anyone the server would let replace the code reads the member, not the owner alone.
#[tokio::test]
async fn a_write_grantee_and_a_write_delegate_read_the_member() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let route = format!("{}a:run", ns());
        let alice = token(OWNER);
        deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
        admit_carol(&st, OWNER, &route).await;
        for (who, tok) in [("carol", token("carol")), ("write delegate", delegated(&st, OWNER, false).await)] {
            let what = format!("{name} {who}");
            assert_script_member(&what, &run(&st, Some(&tok), &route).await, Failing::Js, &route, MARK);
        }
    }
}

#[tokio::test]
async fn on_a_host_with_no_authentication_the_anonymous_caller_reads_the_member() {
    let Some(js) = js_runner() else { return };
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, &js);
    let route = format!("{}a:run", ns());
    let uri = format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000&lang=text/javascript");
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(throwing(MARK)))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_script_member("anonymous, no auth", &run(&st, None, &route).await, Failing::Js, &route, MARK);
}

/// A function read, an action, an HTTP verb and an accessor answer the same member.
#[tokio::test]
async fn every_invocation_surface_answers_the_member_to_the_owner_alone() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], false));
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        let (alice, bob) = (token(OWNER), token("bob"));
        for (surface, verb, kind, extra, entry) in [
            ("function GET", "run", "function", "", "invoke"),
            ("action POST", "run", "action", "", "invoke"),
            ("HTTP verb", "run", "action", "&http=true", "handle"),
            ("accessor", "get", "function", "&object=allow", "invoke"),
        ] {
            let what = format!("{name} {surface}");
            let mut answers = Vec::new();
            for text in [format!("{MARK}-a"), format!("{MARK}-other-text")] {
                let n = ns();
                put_object(&st, &alice, &format!("{n}/1"), json!({"k": 1})).await;
                let route = format!("{n}/{{id}}:{verb}");
                let src = format!("function {entry}(i){{\n throw new Error(\"{text}\");\n}}");
                deploy_kind(&st, &alice, &route, kind, extra, &src).await;
                let call = |tok: String| {
                    let st = st.clone();
                    let n = n.clone();
                    async move {
                        match surface {
                            "accessor" => get(&st, Some(&tok), &format!("{n}/1")).await,
                            "function GET" => get(&st, Some(&tok), &format!("{n}/1:{verb}")).await,
                            _ => run(&st, Some(&tok), &format!("{n}/1:{verb}")).await,
                        }
                    }
                };
                answers.push((route, call(alice.clone()).await, call(bob.clone()).await));
            }
            assert_refused(&what, &answers[0].2, Failing::Js, &answers[1].2);
            assert_script_member(&what, &answers[0].1, Failing::Js, &answers[0].0, MARK);
        }
    }
}

#[tokio::test]
async fn a_three_deep_chain_answers_about_the_innermost_verb() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let n = ns();
        let alice = token(OWNER);
        let (a, b, c) = (format!("{n}a:run"), format!("{n}b:run"), format!("{n}c:run"));
        deploy_js(&st, &alice, &c, "", &throwing(MARK)).await;
        for (route, callee) in [(&b, &c), (&a, &b)] {
            let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
            deploy_js(&st, &alice, route, &format!("&calls={callee}"), &src).await;
        }
        assert_script_member(&name, &run(&st, Some(&alice), &a).await, Failing::Js, &c, MARK);
    }
}

/// Which failure an uncaught error is: the child's when the verb passes its error on, the last one
/// when it caught more than one, and the verb's own when it raises something else.
#[tokio::test]
async fn the_member_is_about_the_failure_that_was_passed_on() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let n = ns();
        let alice = token(OWNER);
        let (c1, c2) = (format!("{n}one:run"), format!("{n}two:run"));
        deploy_js(&st, &alice, &c1, "", &throwing("first-child")).await;
        deploy_js(&st, &alice, &c2, "", &throwing("second-child")).await;
        let calls = format!("&calls={c1},{c2}");
        let catch = |route: &str| format!("try {{ compose(\"{route}\"); }} catch (e) {{}}");

        let second = format!("{n}s:run");
        let src = format!("function invoke(i){{ {} compose(\"{c2}\"); }}", catch(&c1));
        deploy_js(&st, &alice, &second, &calls, &src).await;
        let r = run(&st, Some(&alice), &second).await;
        assert_script_member(&format!("{name} one caught, one passed on"), &r, Failing::Js, &c2, "second-child");

        let last = format!("{n}l:run");
        let src =
            format!("function invoke(i){{ {} try {{ compose(\"{c2}\"); }} catch (e) {{ throw e; }} }}", catch(&c1));
        deploy_js(&st, &alice, &last, &calls, &src).await;
        let r = run(&st, Some(&alice), &last).await;
        assert_script_member(&format!("{name} two caught, the last raised"), &r, Failing::Js, &c2, "second-child");

        let own = format!("{n}o:run");
        let src = format!("function invoke(i){{ {} throw new Error('its-own'); }}", catch(&c1));
        deploy_js(&st, &alice, &own, &calls, &src).await;
        let r = run(&st, Some(&alice), &own).await;
        assert_script_member(&format!("{name} its own error"), &r, Failing::Js, &own, "its-own");
    }
}

#[tokio::test]
async fn only_an_answer_with_the_member_is_marked_no_store() {
    if js_runner().is_none() {
        return;
    }
    let st = state(Arc::new(MemStore::new()));
    let route = format!("{}a:run", ns());
    let alice = token(OWNER);
    deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
    let refused = run(&st, Some(&token("bob")), &route).await;
    assert!(!no_store(&refused), "an answer without the member is as before: {:?}", refused.headers);
    assert!(no_store(&run(&st, Some(&alice), &route).await), "an answer with the member");
}

/// The two executors answer the same bytes to the same caller.
#[tokio::test]
async fn an_isolating_host_answers_what_the_in_process_host_answers() {
    if js_runner().is_none() {
        return;
    }
    let Some((isolated, _dir)) = isolated_state() else { return };
    let inproc = state(Arc::new(MemStore::new()));
    let alice = token(OWNER);
    let bob = token("bob");
    let n = ns();
    let mut cells = vec![Failing::Js, Failing::Trap];
    if py() {
        cells.push(Failing::Py);
    }
    for (i, how) in cells.into_iter().enumerate() {
        let (callee, outer) = (format!("{n}{i}c:run"), format!("{n}{i}r:run"));
        for st in [&inproc, &isolated] {
            deploy_failing(st, &alice, &callee, how, MARK).await;
            let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
            deploy_js(st, &alice, &outer, &format!("&calls={callee}"), &src).await;
        }
        for route in [&callee, &outer] {
            for (who, tok) in [("alice", &alice), ("bob", &bob)] {
                let (a, b) = (run(&inproc, Some(tok), route).await, run(&isolated, Some(tok), route).await);
                assert_same(&format!("{how:?} {route} as {who}"), &a, &b);
                assert_eq!(a.json.get("restact_failure").is_some(), who == "alice", "{how:?}: {}", a.text);
            }
        }
    }
}

// ---- code replaced since the failure -----------------------------------------------------------

/// Waits for the running verb to raise its flag, so the code it runs is already loaded.
async fn until_up(st: &Arc<AppState>, who: &str, flag: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while get(st, Some(who), flag).await.json["up"] != "1" {
        assert!(std::time::Instant::now() < deadline, "the verb never started");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// The owner's call of a verb that waits to be released and then fails, with its code replaced or not
/// while it waits.
async fn fail_after_release(st: &Arc<AppState>, replace: bool) -> (String, Resp) {
    let alice = token(OWNER);
    let n = ns();
    let (route, latch, flag) = (format!("{n}:run"), format!("{n}l"), format!("{n}f"));
    put_object(st, &alice, &n, json!({"k": 1})).await;
    put_object(st, &alice, &latch, json!({"release": "0"})).await;
    put_object(st, &alice, &flag, json!({"up": "0"})).await;
    let src = format!(
        "function invoke(i){{ obj.setAt(\"{flag}\", \"up\", \"1\"); \
         for (;;) {{ if (String(obj.getAt(\"{latch}\", \"release\")) === \"1\") break; }} \
         throw new Error(\"{MARK}\"); }}"
    );
    deploy_js(st, &alice, &route, "&object=allow&fuel=100000000000", &src).await;
    let call = {
        let (st, alice, route) = (st.clone(), alice.clone(), route.clone());
        tokio::spawn(async move { run(&st, Some(&alice), &route).await })
    };
    until_up(st, &alice, &flag).await;
    if replace {
        let (put, answer) = replaced(st, Some(&alice), &route, "invoke").await;
        assert!(put, "the code was not replaced: {answer}");
    }
    put_object(st, &alice, &latch, json!({"release": "1"})).await;
    (route, call.await.expect("the call"))
}

/// The text is about code the server no longer holds, and whoever wrote that code may not be the one
/// who may replace the code held now.
#[tokio::test(flavor = "multi_thread")]
async fn code_replaced_while_it_ran_is_not_described() {
    if js_runner().is_none() {
        return;
    }
    let worlds = worlds();
    for (name, st, _keep) in &worlds {
        let (_, r) = fail_after_release(st, true).await;
        assert_fixed(&format!("{name} replaced during the call"), &r, Failing::Js);
        assert!(!no_store(&r), "{name}: {:?}", r.headers);
    }
    // Control: the same call left alone is described.
    for (name, st, _keep) in &worlds {
        let (route, r) = fail_after_release(st, false).await;
        assert_script_member(&format!("{name} not replaced"), &r, Failing::Js, &route, MARK);
    }
}

// ---- what a worker's reply claims --------------------------------------------------------------

/// An isolating host whose worker is the real one until `reply` exists, and then answers that file.
#[cfg(unix)]
fn forging_state() -> Option<(Arc<AppState>, tempfile::TempDir)> {
    use std::os::unix::fs::PermissionsExt;
    let host = crate::tests::delegation_stamp_tests::host_binary()?;
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("worker.sh");
    let body = format!(
        "#!/bin/sh\nif [ -f '{reply}' ]; then echo x >> '{hits}'; exec cat '{reply}'; fi\nexec '{host}' \"$@\"\n",
        reply = dir.path().join("reply.bin").display(),
        hits = dir.path().join("hits").display(),
        host = host.display(),
    );
    std::fs::write(&script, body).expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let data = dir.path().join("data");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(&data)).expect("FsStore"));
    let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(data.to_str().expect("utf8").to_string()))
        .expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(script);
    let st = crate::tests::http_tests::mk_state(Arc::new(pe), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, &js_runner()?);
    Some((st, dir))
}

/// The answer to `who` calling `called` when the worker says `route` failed, running code `sha`.
#[cfg(unix)]
async fn forged(st: &Arc<AppState>, dir: &std::path::Path, who: &str, called: &str, route: &str, sha: &str) -> Resp {
    let failure = crate::process_exec::WireFailure {
        kind: "script-error".into(),
        message: format!("Error: {MARK}"),
        position: Some((1, Some(1))),
        frames: vec![(Some("invoke".into()), 1, Some(1))],
        route: route.into(),
        code_sha: sha.into(),
        lent: false,
        owner: String::new(),
        log_text: format!("Error: {MARK}"),
    };
    let reply = json!({"ok": false, "status": 422, "code": "script-error", "detail": MARK,
        "consumed_fuel": 1, "failure": failure});
    let frame = crate::frames::reply_frame(&serde_json::to_vec(&reply).expect("json"));
    std::fs::write(dir.join("reply.bin"), frame).expect("reply");
    let before = std::fs::read(dir.join("hits")).map(|h| h.len()).unwrap_or(0);
    let r = run(st, Some(who), called).await;
    let after = std::fs::read(dir.join("hits")).map(|h| h.len()).unwrap_or(0);
    assert!(after > before, "the forged reply was not the answer's source: {}", r.text);
    r
}

/// The worker names the failed verb and its code; the parent believes neither until its own registry
/// agrees.
#[cfg(unix)]
#[tokio::test]
async fn a_workers_claim_of_what_failed_is_checked_by_the_parent() {
    if js_runner().is_none() {
        return;
    }
    let Some((st, dir)) = forging_state() else { return };
    let (alice, carol) = (token(OWNER), token("carol"));
    let n = ns();
    let (called, other) = (format!("{n}a:run"), format!("{n}z:run"));
    deploy_js(&st, &alice, &called, "", "function invoke(i){ return 'called'; }").await;
    deploy_js(&st, &alice, &other, "", "function invoke(i){ return 'other'; }").await;
    admit_carol(&st, OWNER, &other).await;
    let (sha, other_sha) = (code_sha(&st, &called), code_sha(&st, &other));
    assert_ne!(sha, other_sha, "setup: the two verbs hold different code");

    let mut cases = vec![("another verb the caller may replace", &carol, other.clone(), sha.clone())];
    for (what, route, claimed) in [
        ("an unknown route", format!("{n}nowhere:run"), sha.clone()),
        ("no route", String::new(), sha.clone()),
        ("an upper-case hash", called.clone(), sha.to_uppercase()),
        ("a short hash", called.clone(), sha[..63].to_string()),
        ("a long hash", called.clone(), format!("{sha}0")),
        ("a hash that is not hex", called.clone(), "g".repeat(64)),
        ("no hash", called.clone(), String::new()),
        ("another verb's hash", called.clone(), other_sha.clone()),
    ] {
        cases.push((what, &alice, route, claimed));
    }
    for (what, who, route, claimed) in cases {
        let r = forged(&st, dir.path(), who, &called, &route, &claimed).await;
        assert_fixed(what, &r, Failing::Js);
        assert!(!no_store(&r), "{what}: {:?}", r.headers);
    }
    // Control: the same reply with a claim the registry agrees with is shown.
    let r = forged(&st, dir.path(), &alice, &called, &called, &sha).await;
    assert_script_member("a true claim", &r, Failing::Js, &called, MARK);
}

// ---- credentials and shapes the matrix does not hold ------------------------------------------

/// `PUT :verb/code` with whatever credential the header fields carry.
async fn put_code(st: &Arc<AppState>, headers: &HeaderMap, route: &str) -> (bool, String) {
    let mut b = Request::builder()
        .method("PUT")
        .uri(format!("/act/{}/code", enc(route)))
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "text/javascript");
    for (k, v) in headers {
        b = b.header(k, v);
    }
    let req = b.body(Body::from("function invoke(i){ return 'replaced'; }")).unwrap();
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status.is_success(), format!("{status} {}", String::from_utf8_lossy(&body)))
}

/// Records a disagreement between `may_replace_code` and the replacement, and returns the replacement's answer.
async fn agree(st: &Arc<AppState>, headers: HeaderMap, route: &str, cell: &str, wrong: &mut Vec<String>) -> bool {
    let auth = crate::edge_auth::authenticate_request_inner(st, &headers);
    let (p, _, d) = crate::server::middleware::with_delegation_recognised(true, auth).await.expect("a credential");
    let sha = st.store.deployment(route).expect("read").map(|r| r.source_sha256.unwrap_or(r.sha256));
    let now = crate::management::may_replace_code(st, &p, &d, route, &sha.unwrap_or_else(|| "0".repeat(64)), false);
    let (put, answer) = put_code(st, &headers, route).await;
    if now != put {
        wrong.push(format!("{cell}: may_replace_code={now}, PUT code answered {answer}"));
    }
    put
}

fn bearer(t: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::AUTHORIZATION, format!("Bearer {t}").parse().unwrap());
    h
}

/// Role, group and claim matchers, and a `prop:` matcher on the anchor object's `$policy`.
#[tokio::test]
async fn the_authority_test_agrees_for_attribute_matchers() {
    if js_runner().is_none() {
        return;
    }
    let mut wrong = Vec::new();
    for (matcher, claims) in [
        ("role:editor", json!({"roles": ["editor"]})),
        ("group:eds", json!({"groups": ["eds"]})),
        ("claim:team=red", json!({"team": "red"})),
    ] {
        let st = bound_state(ObjectBinding::Implicit, None, false, |_| {});
        let alice = token(OWNER);
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, "", "function invoke(i){ return 'first'; }").await;
        set_policy(&st, &alice, &route, json!({"write": [matcher], "execute": ["public"]})).await;
        let plain = agree(&st, bearer(&token("carol")), &route, &format!("{matcher} without"), &mut wrong).await;
        let with =
            agree(&st, bearer(&token_with("carol", claims)), &route, &format!("{matcher} with"), &mut wrong).await;
        assert!(with && !plain, "setup: {matcher} admits only the holder");
    }

    let st = bound_state(ObjectBinding::Strict, None, false, |_| {});
    let alice = token(OWNER);
    let n = ns();
    let route = format!("{n}:run");
    put_object(&st, &alice, &n, json!({"k": 1})).await;
    deploy_js(&st, &alice, &route, "", "function invoke(i){ return 'first'; }").await;
    set_policy(&st, &alice, &route, json!({"write": ["public"], "execute": ["public"]})).await;
    // Strict binding also needs the verb's owner to write the object, here as far as `prop:editor` names her.
    let gated = |editor: &str| json!({"editor": editor, "$policy": {"read": ["public"], "write": ["prop:editor"]}});
    put_object(&st, &alice, &n, gated(OWNER)).await;
    let named = agree(&st, bearer(&alice), &route, "prop: names the owner", &mut wrong).await;
    put_object(&st, &alice, &n, gated("carol")).await;
    let other = agree(&st, bearer(&alice), &route, "prop: names another", &mut wrong).await;
    assert!(named && !other, "setup: prop: decides the object write");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An identity from trusted headers is judged as a bearer is.
#[tokio::test]
async fn the_authority_test_agrees_for_a_trusted_header_identity() {
    let Some(js) = js_runner() else { return };
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let trusted = crate::auth::TrustedHeaders { subject_header: Some("x-test-user".into()), ..Default::default() };
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), trusted);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, &js);
    let route = format!("{}:run", ns());
    deploy_js(&st, &token(OWNER), &route, "", "function invoke(i){ return 'first'; }").await;
    let user = |name: &str| {
        let mut h = HeaderMap::new();
        h.insert("x-test-user", name.parse().unwrap());
        h
    };
    let mut wrong = Vec::new();
    let owner = agree(&st, user(OWNER), &route, "header owner", &mut wrong).await;
    let carol = agree(&st, user("carol"), &route, "header stranger", &mut wrong).await;
    assert!(owner && !carol, "setup: the header names the owner");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A verb under the secrets mount and a seeded verb answer as their replacement does.
#[tokio::test]
async fn the_authority_test_agrees_under_the_secrets_mount_and_for_seeded_verbs() {
    if js_runner().is_none() || !py() {
        return;
    }
    let mut wrong = Vec::new();
    let st = bound_state(ObjectBinding::Implicit, None, true, |_| {});
    let alice = token(OWNER);
    let route = format!("ws/1/secrets/{}:run", ns());
    let uri = format!("/act/modules?verb={route}&kind=action&lang=text/javascript&exec=public");
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from("function invoke(i){ return 'first'; }"))
        .unwrap();
    let deployed = crate::grants::test_router(&st).oneshot(req).await.expect("response").status();
    for who in [OWNER, "carol"] {
        let cell = format!("secrets mount (deploy {deployed}) {who}");
        agree(&st, bearer(&token(who)), &route, &cell, &mut wrong).await;
    }

    let st = bound_state(ObjectBinding::Implicit, None, false, |_| {});
    crate::tests::test_support::seed_playground_scripts(&st);
    let records = st.store.deployments().expect("records");
    let seeded = records.iter().find(|r| r.source_sha256.is_some()).expect("a seeded script");
    let route = seeded.route.clone();
    for who in ["carol", seeded.owner.as_str()] {
        if who != "anonymous" {
            agree(&st, bearer(&token(who)), &route, &format!("seeded {route} {who}"), &mut wrong).await;
        }
    }
    agree(&st, HeaderMap::new(), &route, &format!("seeded {route} no credential"), &mut wrong).await;
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `HEAD` carries the same cache rule as the `GET` it stands for, and no body.
#[tokio::test]
async fn a_head_of_a_failed_function_is_not_stored_for_the_permitted_caller_alone() {
    if js_runner().is_none() {
        return;
    }
    let st = state(Arc::new(MemStore::new()));
    let alice = token(OWNER);
    let route = format!("{}:run", ns());
    deploy_kind(&st, &alice, &route, "function", "", &throwing(MARK)).await;
    let head = |who: String| {
        let (st, uri) = (st.clone(), format!("/act/{route}"));
        async move { stock(&st, "HEAD", &uri, Some(&who), &[], None).await }
    };
    let (own, other) = (head(alice.clone()).await, head(token("carol")).await);
    assert_eq!(own.status, other.status, "{}", own.text);
    assert!(own.status.is_client_error() || own.status.is_server_error(), "{}", own.status);
    assert!(own.text.is_empty() && other.text.is_empty(), "HEAD has no body");
    assert!(no_store(&own), "{:?}", own.headers);
    assert!(!no_store(&other), "{:?}", other.headers);
}

// ---- the upload path holds its own copy of the owner-only rules -------------------------------

/// A redeploy by upload admits a caller exactly when `may_replace_code` does. Mutant: drop one owner-only
/// refusal from either side.
#[tokio::test]
async fn the_authority_test_agrees_with_redeploying_by_upload() {
    if js_runner().is_none() {
        return;
    }
    let mut wrong = Vec::new();
    for shape in ["plain", "write-carol", "runs-as-owner", "invoker", "hook", "verify-gated"] {
        let st = bound_state(ObjectBinding::Implicit, None, shape == "verify-gated", |_| {});
        let n = ns();
        let owner = format!("own-{n}");
        let alice = token(&owner);
        let route = if shape == "hook" { format!("{n}/{{id}}:onCreate") } else { format!("{n}:run") };
        let extra = match shape {
            "runs-as-owner" => "&runs_as=owner",
            "invoker" => "&invoker=1&object=allow",
            "hook" => "&object=allow",
            _ => "",
        };
        if shape == "verify-gated" {
            deploy_verify_gated(&st, &owner, &route).await;
        } else {
            if shape == "hook" {
                put_object(&st, &alice, &n, json!({"k": 1})).await;
            }
            deploy_js(&st, &alice, &route, extra, "function invoke(i){ return 'first'; }").await;
        }
        if shape != "plain" {
            admit_carol(&st, &owner, &route).await;
        }
        let carol = token("carol");
        let (principal, delegation) = authenticated(&st, Some(&carol)).await;
        let sha = code_sha(&st, &route);
        let allowed = crate::management::may_replace_code(&st, &principal, &delegation, &route, &sha, false);
        let entry = if shape == "verify-gated" { "handle" } else { "invoke" };
        let uri = format!("/act/modules?verb={}&kind=action&lang=text/javascript", enc(&route));
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {carol}"))
            .header(header::CONTENT_TYPE, "text/javascript")
            .body(Body::from(format!("function {entry}(i){{ return 'uploaded'; }}")))
            .unwrap();
        let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
        let status = resp.status();
        if status.is_success() != allowed {
            wrong.push(format!("{shape}: may_replace_code={allowed}, the upload answered {status}"));
        }
        assert_eq!(allowed, shape == "write-carol", "setup: {shape}");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
