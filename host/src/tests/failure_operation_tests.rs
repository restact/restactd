//! An asynchronous operation keeps a failed verb's text and shows `restact_failure` only to a reader
//! who may replace the code that failed, tested at each read (ADR-0214).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{MemStore, Store};
use crate::tests::failure_authority_tests::{admit_carol, delegated, replaced, set_policy, sub_token, throwing};
use crate::tests::failure_detail_tests::{
    assert_no_runtime_text, deploy, deploy_failing, deploy_js, isolated_state, js_runner, ns, state, worlds, Failing,
    MARK,
};
use crate::tests::grants_tests::{token, Resp};
use crate::tests::http_tests::with_reown_policy;
use crate::tests::sec_principal_tests::stock;
use crate::wasm_exec::WasmtimeExecutor;

/// Mints are rate-limited per subject across the test process, so this module has its own owner.
const OWNER: &str = "fo-owner";

async fn start(st: &Arc<AppState>, who: Option<&str>, route: &str) -> String {
    let uri = format!("/act/{route}");
    let r = stock(st, "POST", &uri, who, &[("prefer", "respond-async")], Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "respond-async start of {route}: {}", r.text);
    let name = r.json["name"].as_str().expect("operation name");
    name.strip_prefix("operations/").expect("operations/ prefix").to_string()
}

async fn poll(st: &Arc<AppState>, who: Option<&str>, id: &str) -> Resp {
    stock(st, "GET", &format!("/operations/{id}"), who, &[], None).await
}

async fn list(st: &Arc<AppState>, who: Option<&str>) -> Resp {
    stock(st, "GET", "/operations", who, &[], None).await
}

/// Waits until the run has settled; `who` is the operation's owner.
async fn settle(st: &Arc<AppState>, who: Option<&str>, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let r = poll(st, who, id).await;
        assert_eq!(r.status, StatusCode::OK, "poll of {id}: {}", r.text);
        if r.json["done"] == true {
            return;
        }
        assert!(Instant::now() < deadline, "operation {id} never settled");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn run_async(st: &Arc<AppState>, who: &str, route: &str) -> String {
    let id = start(st, Some(who), route).await;
    settle(st, Some(who), &id).await;
    id
}

/// The listed entry of operation `id`.
#[track_caller]
fn entry(listing: &Resp, id: &str) -> Value {
    assert_eq!(listing.status, StatusCode::OK, "list: {}", listing.text);
    let name = format!("operations/{id}");
    let found = listing.json["operations"].as_array().and_then(|a| a.iter().find(|o| o["name"] == name.as_str()));
    found.cloned().unwrap_or_else(|| panic!("{name} is not listed: {}", listing.text))
}

fn no_store(r: &Resp) -> bool {
    r.headers.get_all(header::CACHE_CONTROL).iter().any(|v| v.to_str().is_ok_and(|v| v.contains("no-store")))
}

fn sentence(how: Failing) -> &'static str {
    match how.status_and_code().1 {
        "trap" => crate::failure::TRAP_DETAIL,
        _ => crate::failure::SCRIPT_ERROR_DETAIL,
    }
}

/// An operation whose `error` carries the member, about `route` and holding `text`.
#[track_caller]
fn assert_op_member(what: &str, op: &Value, how: Failing, route: &str, text: &str) -> Value {
    let error = &op["error"];
    assert_eq!(error["restact_code"], how.status_and_code().1, "{what}: {op}");
    assert_eq!(error["detail"], sentence(how), "{what}: the text belongs in the member alone: {op}");
    let member = error["restact_failure"].clone();
    let message = member["message"].as_str().unwrap_or_else(|| panic!("{what}: no member: {op}"));
    // A trap names no verb; a script's member does.
    if !matches!(how, Failing::Trap | Failing::OtherTrap) {
        assert!(message.contains(text), "{what}: {member}");
        assert_eq!(member["source"]["name"], route, "{what}: {member}");
    }
    member
}

/// The owner's poll and listing both carry the member, and neither answer is stored.
#[track_caller]
fn assert_read_member(what: &str, one: &Resp, all: &Resp, id: &str, how: Failing, route: &str, text: &str) {
    assert_eq!(one.status, StatusCode::OK, "{what}: {}", one.text);
    assert_op_member(&format!("{what} poll"), &one.json, how, route, text);
    assert_op_member(&format!("{what} list"), &entry(all, id), how, route, text);
    assert!(no_store(one), "{what}: a poll with the member is not stored: {:?}", one.headers);
    assert!(no_store(all), "{what}: a listing with the member is not stored: {:?}", all.headers);
}

/// A reader who is not shown the member: the operation still reads, with nothing of the failure.
#[track_caller]
fn assert_read_refused(what: &str, one: &Resp, all: &Resp, id: &str, how: Failing) {
    assert_eq!(one.status, StatusCode::OK, "{what}: {}", one.text);
    assert_eq!(one.json["error"]["restact_code"], how.status_and_code().1, "{what}: {}", one.text);
    assert_eq!(one.json["error"]["detail"], sentence(how), "{what}: {}", one.text);
    assert_eq!(entry(all, id), one.json, "{what}: the listing and the poll disagree");
    assert_no_runtime_text(&format!("{what} poll"), one);
    assert_no_runtime_text(&format!("{what} list"), all);
    assert!(!no_store(one), "{what}: an answer without the member is as before: {:?}", one.headers);
}

/// One reader's polls of two verbs that differ only in what they failed with.
#[track_caller]
fn assert_same_poll(what: &str, a: (&Resp, &str, &str), b: (&Resp, &str, &str)) {
    let shape = |(r, id, route): (&Resp, &str, &str)| {
        let mut headers = r.headers.clone();
        headers.remove(header::CONTENT_LENGTH);
        (r.status, format!("{headers:?}"), r.text.replace(id, "OP").replace(route, "ROUTE"))
    };
    assert_eq!(shape(a), shape(b), "{what}: the answer depends on what the verb held");
}

fn throwing_py(text: &str) -> Vec<u8> {
    format!("def invoke(input):\n    raise ValueError(\"{text}\")\n").into_bytes()
}

async fn set_code(st: &Arc<AppState>, who: &str, route: &str, src: &str) {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/act/{route}/code"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .unwrap();
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    assert!(resp.status().is_success(), "setup: new code for {route}: {}", resp.status());
}

// ---- the owner, and the answers that are not about a failed verb ------------------------------

#[tokio::test]
async fn the_owner_reads_the_member_from_poll_list_and_a_finished_cancel() {
    if js_runner().is_none() {
        return;
    }
    let mut kinds = vec![Failing::Js, Failing::Trap];
    if crate::tests::http_verb_py_tests::py_runner().is_some() {
        kinds.push(Failing::Py);
    }
    for (name, st, _keep) in worlds() {
        let alice = token(OWNER);
        for how in &kinds {
            let how = *how;
            let what = format!("{name} {how:?}");
            let route = format!("{}:run", ns());
            deploy_failing(&st, &alice, &route, how, MARK).await;
            let id = run_async(&st, &alice, &route).await;
            let (one, all) = (poll(&st, Some(&alice), &id).await, list(&st, Some(&alice)).await);
            assert_read_member(&what, &one, &all, &id, how, &route, MARK);
            // Cancelling a finished operation answers its view, so it is a read of the failure too.
            let done = stock(&st, "DELETE", &format!("/operations/{id}"), Some(&alice), &[], None).await;
            assert_eq!(done.status, StatusCode::OK, "{what} cancel: {}", done.text);
            assert_op_member(&format!("{what} cancel"), &done.json, how, &route, MARK);
            assert!(no_store(&done), "{what} cancel: {:?}", done.headers);
        }
    }
}

/// The reader, not the starter, is tested: a delegated read-only token and a path sub-token of the
/// owner read less than the owner does. Mutant: drop the delegation in the poll or the listing.
#[tokio::test]
async fn a_reduced_credential_of_the_owner_reads_no_member() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let n = ns();
        let alice = token(OWNER);
        let (a, b) = (format!("{n}a:run"), format!("{n}b:run"));
        deploy_js(&st, &alice, &a, "", &throwing(&format!("{MARK}-a"))).await;
        deploy_js(&st, &alice, &b, "", &throwing(&format!("{MARK}-b-longer"))).await;
        let (ida, idb) = (run_async(&st, &alice, &a).await, run_async(&st, &alice, &b).await);

        let ro = delegated(&st, OWNER, true).await;
        let (ra, rb) = (poll(&st, Some(&ro), &ida).await, poll(&st, Some(&ro), &idb).await);
        assert_read_refused(&format!("{name} read-only delegate"), &ra, &list(&st, Some(&ro)).await, &ida, Failing::Js);
        assert_same_poll(&name, (&ra, &ida, &a), (&rb, &idb, &b));

        let sub = sub_token(&st, OWNER, &n).await;
        for (what, r) in [("poll", poll(&st, Some(&sub), &ida).await), ("list", list(&st, Some(&sub)).await)] {
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{name} sub-token {what}: {}", r.text);
            assert_no_runtime_text(&format!("{name} sub-token {what}"), &r);
        }

        // A grant that is not read-only may replace the code today, so it reads the member.
        let rw = delegated(&st, OWNER, false).await;
        let (one, all) = (poll(&st, Some(&rw), &ida).await, list(&st, Some(&rw)).await);
        assert_read_member(&format!("{name} delegate"), &one, &all, &ida, Failing::Js, &a, MARK);
        let (one, all) = (poll(&st, Some(&alice), &ida).await, list(&st, Some(&alice)).await);
        assert_read_member(&format!("{name} owner"), &one, &all, &ida, Failing::Js, &a, MARK);
    }
}

/// Another principal reads nothing of an operation, and an anonymous caller owns none under auth.
#[tokio::test]
async fn another_principal_and_an_anonymous_caller_read_no_operation() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let alice = token(OWNER);
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
        admit_carol(&st, OWNER, &route).await;
        let id = run_async(&st, &alice, &route).await;
        for (who, tok) in [("carol", Some(token("carol"))), ("anonymous", None)] {
            let r = poll(&st, tok.as_deref(), &id).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{name} {who}: {}", r.text);
            assert_no_runtime_text(&format!("{name} {who} poll"), &r);
            assert_no_runtime_text(&format!("{name} {who} list"), &list(&st, tok.as_deref()).await);
        }
    }
}

#[tokio::test]
async fn on_a_host_with_no_authentication_the_anonymous_owner_reads_the_member() {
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
    let id = start(&st, None, &route).await;
    settle(&st, None, &id).await;
    let (one, all) = (poll(&st, None, &id).await, list(&st, None).await);
    assert_read_member("anonymous, no auth", &one, &all, &id, Failing::Js, &route, MARK);
}

// ---- the test is made at read time -------------------------------------------------------------

/// A `write` grant given after the failure opens the member, and one taken away closes it. Mutant: decide
/// at start or at settle, and keep the answer.
#[tokio::test]
async fn the_write_policy_is_read_when_the_operation_is_read() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let (alice, carol) = (token(OWNER), token("carol"));
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
        let id = run_async(&st, &carol, &route).await;
        let (one, all) = (poll(&st, Some(&carol), &id).await, list(&st, Some(&carol)).await);
        assert_read_refused(&format!("{name} before the grant"), &one, &all, &id, Failing::Js);

        admit_carol(&st, OWNER, &route).await;
        let (one, all) = (poll(&st, Some(&carol), &id).await, list(&st, Some(&carol)).await);
        assert_read_member(&format!("{name} after the grant"), &one, &all, &id, Failing::Js, &route, MARK);

        set_policy(&st, &alice, &route, json!({"write": ["owner"], "execute": ["public"]})).await;
        let (one, all) = (poll(&st, Some(&carol), &id).await, list(&st, Some(&carol)).await);
        assert_read_refused(&format!("{name} after the removal"), &one, &all, &id, Failing::Js);
    }
}

/// Replaced code is withheld, also inside one listing that holds a failure of the old code and one of
/// the new. Mutants: drop the hash comparison; remember the listing's answer by route alone.
#[tokio::test]
async fn a_failure_of_replaced_code_is_not_described() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let alice = token(OWNER);
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
        let old = run_async(&st, &alice, &route).await;
        let (one, all) = (poll(&st, Some(&alice), &old).await, list(&st, Some(&alice)).await);
        assert_read_member(&format!("{name} before"), &one, &all, &old, Failing::Js, &route, MARK);

        let (put, answer) = replaced(&st, Some(&alice), &route, "invoke").await;
        assert!(put, "setup: {answer}");
        let (one, all) = (poll(&st, Some(&alice), &old).await, list(&st, Some(&alice)).await);
        assert_read_refused(&format!("{name} after the replacement"), &one, &all, &old, Failing::Js);

        set_code(&st, &alice, &route, &throwing("second-version")).await;
        let new = run_async(&st, &alice, &route).await;
        let all = list(&st, Some(&alice)).await;
        assert_op_member(&format!("{name} new code"), &entry(&all, &new), Failing::Js, &route, "second-version");
        assert!(entry(&all, &old)["error"].get("restact_failure").is_none(), "{name}: {}", all.text);
    }
}

// ---- who is refused ----------------------------------------------------------------------------

/// Below `runs_as=owner` only the failed verb's owner reads the member. The same callee failing on
/// carol's own authority is hers to read, in the same listing. Mutant: remember the listing's answer
/// without the lent bit.
#[tokio::test]
async fn lent_and_direct_failures_of_one_verb_are_answered_apart() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let (alice, carol) = (token(OWNER), token("carol"));
        let n = ns();
        let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
        deploy_js(&st, &alice, &callee, "", &throwing(MARK)).await;
        admit_carol(&st, OWNER, &callee).await;
        let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
        deploy_js(&st, &alice, &outer, &format!("&runs_as=owner&calls={callee}"), &src).await;

        for lent_first in [true, false] {
            let routes = if lent_first { [&outer, &callee] } else { [&callee, &outer] };
            let first = run_async(&st, &carol, routes[0]).await;
            let second = run_async(&st, &carol, routes[1]).await;
            let (lent, direct) = if lent_first { (first, second) } else { (second, first) };
            let all = list(&st, Some(&carol)).await;
            assert_op_member(&format!("{name} direct"), &entry(&all, &direct), Failing::Js, &callee, MARK);
            let refused = entry(&all, &lent);
            assert!(refused["error"].get("restact_failure").is_none(), "{name} lent: {refused}");
            assert!(!refused.to_string().contains(MARK), "{name} lent: {refused}");
            let one = poll(&st, Some(&carol), &lent).await;
            assert_eq!(one.json, refused, "{name}: the poll and the listing disagree");
            assert_no_runtime_text(&format!("{name} lent poll"), &one);
        }

        // The owner reads the lent failure; her delegate does not carry her full authority.
        let id = run_async(&st, &alice, &outer).await;
        let (one, all) = (poll(&st, Some(&alice), &id).await, list(&st, Some(&alice)).await);
        assert_read_member(&format!("{name} lent, the owner"), &one, &all, &id, Failing::Js, &callee, MARK);
        let rw = delegated(&st, OWNER, false).await;
        let (one, all) = (poll(&st, Some(&rw), &id).await, list(&st, Some(&rw)).await);
        assert_read_refused(&format!("{name} lent, the delegate"), &one, &all, &id, Failing::Js);
    }
}

#[tokio::test]
async fn a_write_grantee_of_an_owner_only_verb_reads_no_member_from_an_operation() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let (alice, carol) = (token(OWNER), token("carol"));
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, "&runs_as=owner", &throwing(MARK)).await;
        admit_carol(&st, OWNER, &route).await;
        let id = run_async(&st, &carol, &route).await;
        let (one, all) = (poll(&st, Some(&carol), &id).await, list(&st, Some(&carol)).await);
        assert_read_refused(&format!("{name} carol"), &one, &all, &id, Failing::Js);
        let id = run_async(&st, &alice, &route).await;
        let (one, all) = (poll(&st, Some(&alice), &id).await, list(&st, Some(&alice)).await);
        assert_read_member(&format!("{name} alice"), &one, &all, &id, Failing::Js, &route, MARK);
    }
}

/// The test is made on the verb that failed, not on the one the operation started.
#[tokio::test]
async fn an_operation_is_tested_on_the_failed_callee() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let (alice, carol) = (token(OWNER), token("carol"));
        let n = ns();
        let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
        deploy_js(&st, &carol, &callee, "", &throwing(MARK)).await;
        let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
        deploy_js(&st, &alice, &outer, &format!("&calls={callee}"), &src).await;
        let id = run_async(&st, &alice, &outer).await;
        let (one, all) = (poll(&st, Some(&alice), &id).await, list(&st, Some(&alice)).await);
        assert_read_refused(&format!("{name} the outer verb's owner"), &one, &all, &id, Failing::Js);
        let id = run_async(&st, &carol, &outer).await;
        let (one, all) = (poll(&st, Some(&carol), &id).await, list(&st, Some(&carol)).await);
        assert_read_member(&format!("{name} the callee's owner"), &one, &all, &id, Failing::Js, &callee, MARK);
    }
}

// ---- the owner at the time of the failure ------------------------------------------------------

/// The operator moves what is bound at `path` from this module's owner to carol.
async fn reown_to_carol(st: &Arc<AppState>, path: &str) {
    let body = json!({"from": OWNER, "to": "carol", "path": path, "subtree": false, "dryRun": false});
    let op = token("fo-op");
    let r = stock(st, "POST", "/admin/reown", Some(&op), &[], Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "setup: reown {path}: {}", r.text);
}

fn reown_worlds() -> Vec<(&'static str, Arc<AppState>, Option<tempfile::TempDir>)> {
    let mut all = vec![("mem", with_reown_policy(state(Arc::new(MemStore::new())), &["sub:fo-op"]), None)];
    if let Some((st, keep)) = isolated_state() {
        all.push(("isolated", with_reown_policy(st, &["sub:fo-op"]), Some(keep)));
    }
    all
}

/// A failure made on the old owner's authority stays hers: after an operator moves the verb, code
/// unchanged, to a caller who started the operation earlier, that caller still reads nothing of it.
/// Mutant: compare the lent and owner-only rules with the current owner alone.
#[tokio::test]
async fn a_reowned_verb_does_not_open_an_earlier_failure_to_the_new_owner() {
    if js_runner().is_none() {
        return;
    }
    // Each case has its own states, so carol's listing holds no failure she may read from the case before.
    for lent in [true, false] {
        for (name, st, _keep) in reown_worlds() {
            let (alice, carol) = (token(OWNER), token("carol"));
            let what = format!("{name} {}", if lent { "lent" } else { "owner-only" });
            let n = ns();
            let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
            let started = if lent {
                deploy_js(&st, &alice, &callee, "", &throwing(MARK)).await;
                let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
                deploy_js(&st, &alice, &outer, &format!("&runs_as=owner&calls={callee}"), &src).await;
                outer.clone()
            } else {
                deploy_js(&st, &alice, &callee, "&runs_as=owner", &throwing(MARK)).await;
                callee.clone()
            };
            let id = run_async(&st, &carol, &started).await;
            let (one, all) = (poll(&st, Some(&carol), &id).await, list(&st, Some(&carol)).await);
            assert_read_refused(&format!("{what} before"), &one, &all, &id, Failing::Js);

            reown_to_carol(&st, &format!("{n}c")).await;
            // Carol now passes for a failure made on her own verb, so the refusal below is about the earlier one.
            let fresh = run_async(&st, &carol, &callee).await;
            let r = poll(&st, Some(&carol), &fresh).await;
            assert_op_member(&format!("{what} fresh"), &r.json, Failing::Js, &callee, MARK);
            let one = poll(&st, Some(&carol), &id).await;
            assert!(one.json["error"].get("restact_failure").is_none(), "{what}: {}", one.text);
            assert_no_runtime_text(&format!("{what} after"), &one);
            let listed = entry(&list(&st, Some(&carol)).await, &id);
            assert_eq!(listed, one.json, "{what}: the listing and the poll disagree");
        }
    }
}

/// The facet reads operations through `invoke::read_operation` and shows no member there. The HTTP
/// poll of the same operation shows there was one to withhold.
#[tokio::test]
async fn the_mcp_facet_reads_an_operation_without_the_member() {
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
    let id = run_async(&st, &alice, &route).await;
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "get_operation", "arguments": {"name": format!("operations/{id}")}}});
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
    assert!(text.contains("script-error") && text.contains(&id), "the facet read the failed operation: {text}");
    assert!(!text.contains(MARK) && !text.contains("restact_failure"), "{text}");
    assert_op_member("the HTTP poll", &poll(&st, Some(&alice), &id).await.json, Failing::Js, &route, MARK);
}

// ---- the read permit ---------------------------------------------------------------------------

/// A poll or listing that needs the authority test and gets no read permit is refused; one that does not
/// need it answers as before. Mutants: omit the member instead; take the permit for every read.
#[tokio::test]
async fn a_read_that_needs_the_test_and_gets_no_permit_is_unavailable() {
    if js_runner().is_none() {
        return;
    }
    let st = state(Arc::new(MemStore::new()));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.read_limiter = Arc::new(crate::read_limiter::ReadLimiter::new(Some(1), None, Duration::from_millis(50)));
    let st = Arc::new(st);
    let (alice, bob) = (token(OWNER), token("bob"));
    let n = ns();
    let (failing, fine, returned) = (format!("{n}f:run"), format!("{n}g:run"), format!("{n}h:run"));
    deploy_js(&st, &alice, &failing, "", &throwing(MARK)).await;
    deploy_js(&st, &alice, &fine, "", "function invoke(i){ return 'ok'; }").await;
    deploy_js(&st, &bob, &returned, "", &throwing(MARK)).await;
    let ok_id = run_async(&st, &alice, &fine).await;
    let id = run_async(&st, &alice, &failing).await;
    let ro = delegated(&st, OWNER, true).await;

    let held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    // No failure stored, and a reader the cheap rules refuse: neither needs the test.
    let r = poll(&st, Some(&alice), &ok_id).await;
    assert_eq!(r.status, StatusCode::OK, "a successful operation: {}", r.text);
    for (what, r) in
        [("read-only poll", poll(&st, Some(&ro), &id).await), ("read-only list", list(&st, Some(&ro)).await)]
    {
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
        assert_no_runtime_text(what, &r);
    }
    let r = list(&st, Some(&token("fo-nobody"))).await;
    assert_eq!(r.status, StatusCode::OK, "a listing with nothing to test: {}", r.text);
    for (what, r) in [("poll", poll(&st, Some(&alice), &id).await), ("list", list(&st, Some(&alice)).await)] {
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", r.text);
        assert_eq!(r.json["restact_code"], "unavailable", "{what}: {}", r.text);
        assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}");
        assert_no_runtime_text(what, &r);
    }
    // A cancel reads a failure that is already there under the same rule, and none where the run has not ended.
    let cancel = |id: String| {
        let (st, alice) = (st.clone(), alice.clone());
        async move { stock(&st, "DELETE", &format!("/operations/{id}"), Some(&alice), &[], None).await }
    };
    let r = cancel(id.clone()).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "cancel of a failed operation: {}", r.text);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "cancel");
    assert_no_runtime_text("cancel", &r);
    let crate::shared_state::OpCreate::Created(running) = st.shared.op_create(OWNER) else { panic!("setup: no room") };
    let r = cancel(running).await;
    assert_eq!(r.status, StatusCode::OK, "cancel of a running operation: {}", r.text);
    assert_eq!(r.json["error"]["restact_code"], "cancelled", "{}", r.text);
    drop(held);
    let (one, all) = (poll(&st, Some(&alice), &id).await, list(&st, Some(&alice)).await);
    assert_read_member("after the permit is free", &one, &all, &id, Failing::Js, &failing, MARK);
}

// ---- what is stored ----------------------------------------------------------------------------

/// A long message with U+0000 and a deep stack are kept within the member's bounds.
#[tokio::test]
async fn a_stored_failure_is_bounded() {
    if js_runner().is_none() {
        return;
    }
    let deep = r#"function r(n){ if(n===0) throw new Error("leak-7f3a" + String.fromCharCode(0) + "x".repeat(100000));
return r(n-1)+0; } function invoke(i){ return r(200); }"#;
    for (name, st, _keep) in worlds() {
        let alice = token(OWNER);
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, "", deep).await;
        let id = run_async(&st, &alice, &route).await;
        let r = poll(&st, Some(&alice), &id).await;
        let member = assert_op_member(&name, &r.json, Failing::Js, &route, MARK);
        let message = member["message"].as_str().unwrap_or_default();
        assert!(message.len() <= crate::failure::TEXT_MAX_BYTES, "{name}: {} bytes", message.len());
        assert!(!message.contains(char::from(0)), "{name}");
        let frames = member["stackFrames"].as_array().map_or(0, Vec::len);
        assert!(frames > 1 && frames <= crate::failure::FRAMES_MAX, "{name}: {frames} frames");
        assert!(r.text.len() < 4 * crate::failure::WIRE_FAILURE_MAX_BYTES, "{name}: {} bytes", r.text.len());
    }
}

/// A Python failure inside an operation keeps its line and no source preview.
#[tokio::test]
async fn a_python_operation_keeps_the_position() {
    if crate::tests::http_verb_py_tests::py_runner().is_none() {
        return;
    }
    for (name, st, _keep) in worlds() {
        let alice = token(OWNER);
        let route = format!("{}:run", ns());
        deploy(&st, &alice, &route, "text/x-python", "", throwing_py(MARK)).await;
        let id = run_async(&st, &alice, &route).await;
        let r = poll(&st, Some(&alice), &id).await;
        let member = assert_op_member(&name, &r.json, Failing::Py, &route, MARK);
        assert_eq!(member["line"], 2, "{name}: {member}");
        assert!(!r.text.contains("raise ValueError"), "{name}: {}", r.text);
    }
}

#[cfg(feature = "postgres")]
mod pg {
    // The guard serialises the tests that share one database.
    #![allow(clippy::await_holding_lock)]

    use std::sync::RwLockReadGuard;

    use super::*;
    use crate::pg::test_support as ts;
    use crate::tests::grants_tests::PG_SHARED;

    struct Node {
        st: Arc<AppState>,
        backend: Arc<crate::pg::PgBackend>,
    }

    /// Two nodes with the database's own shared state, or `None` without a URL or the JS runner.
    fn two_nodes() -> Option<(RwLockReadGuard<'static, ()>, Node, Node)> {
        let js = js_runner()?;
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP the failed-operation PostgreSQL tests: RESTACT_DATABASE_URL unset");
            return None;
        };
        let guard = PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
        let mut budget = ts::reserve(2 * ts::POOLS_WEIGHT);
        let mut node = || {
            let pg = ts::connect_in(budget.split(ts::POOLS_WEIGHT), &url).expect("connect postgres");
            let backend = ts::node_of(&pg);
            let mut st = crate::tests::anchored_definitions_tests::shared_coordinator_state_on(
                pg.store.clone(),
                pg.coordinator.clone(),
                None,
                crate::policy::ObjectBinding::Implicit,
            );
            Arc::get_mut(&mut st).expect("state already shared").shared = pg.shared;
            crate::bootstrap::bootstrap_js_runner(&st, &js);
            Node { st, backend }
        };
        let (a, b) = (node(), node());
        Some((guard, a, b))
    }

    fn sql<T: Send + 'static>(
        n: &Node,
        f: impl FnOnce(sqlx::PgPool) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>> + Send + 'static,
    ) -> T {
        let pool = n.backend.pool();
        n.backend.block(async move { Ok(f(pool).await) }).expect("the backend runtime")
    }

    fn one_text(n: &Node, query: &'static str, id: &str) -> Option<String> {
        let id = id.to_string();
        sql(n, move |pool| {
            Box::pin(async move { sqlx::query_scalar(query).bind(id).fetch_one(&pool).await.expect(query) })
        })
    }

    /// An operation started on one node reads on another that never ran the verb, with a bounded
    /// record that goes when the operation's row goes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stored_failure_is_read_on_another_node() {
        let Some((_g, a, b)) = two_nodes() else { return };
        let (alice, carol) = (token(OWNER), token("carol"));
        let route = format!("{}:run", ns());
        let long = format!("function invoke(i){{\n throw new Error(\"{MARK}\" + \"x\".repeat(100000));\n}}");
        deploy_js(&a.st, &alice, &route, "", &long).await;
        let id = run_async(&a.st, &alice, &route).await;
        let (one, all) = (poll(&b.st, Some(&alice), &id).await, list(&b.st, Some(&alice)).await);
        assert_read_member("node B", &one, &all, &id, Failing::Js, &route, MARK);
        let r = poll(&b.st, Some(&carol), &id).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "another principal: {}", r.text);

        let stored = one_text(&a, "SELECT failure::text FROM operations WHERE id = $1", &id).expect("a stored failure");
        assert!(stored.contains(MARK), "the failure column holds the message: {stored:.200}");
        let max = 2 * crate::failure::WIRE_FAILURE_MAX_BYTES;
        assert!(stored.len() <= max, "{} bytes stored", stored.len());
        let error = one_text(&a, "SELECT error::text FROM operations WHERE id = $1", &id).expect("a stored error");
        assert!(!error.contains(MARK), "the stored problem holds no runtime text: {error:.200}");

        let gone = id.clone();
        sql(&a, move |pool| {
            Box::pin(async move {
                sqlx::query("DELETE FROM operations WHERE id = $1").bind(gone).execute(&pool).await.expect("delete");
            })
        });
        let r = poll(&b.st, Some(&alice), &id).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "a pruned operation keeps nothing: {}", r.text);
    }

    /// A row written without the column reads as before, and one whose column holds something else
    /// reads with no member. Mutants: decode the column as required; fail the read on a bad value.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_without_a_readable_failure_still_reads() {
        let Some((_g, a, _b)) = two_nodes() else { return };
        let alice = token(OWNER);
        let route = format!("{}:run", ns());
        deploy_js(&a.st, &alice, &route, "", &throwing(MARK)).await;
        let real = run_async(&a.st, &alice, &route).await;
        let owner = one_text(&a, "SELECT owner FROM operations WHERE id = $1", &real).expect("owner");
        let old = format!("op-old-{}", ns());
        let (id, who) = (old.clone(), owner);
        sql(&a, move |pool| {
            Box::pin(async move {
                sqlx::query(
                    "INSERT INTO operations (id, owner, done, error, created_at) \
                     VALUES ($1, $2, true, '{\"restact_code\":\"script-error\"}'::jsonb, 1)",
                )
                .bind(id)
                .bind(who)
                .execute(&pool)
                .await
                .expect("insert the old row");
            })
        });
        let r = poll(&a.st, Some(&alice), &old).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.json["error"]["restact_code"], "script-error", "{}", r.text);
        assert!(r.json["error"].get("restact_failure").is_none(), "{}", r.text);
        entry(&list(&a.st, Some(&alice)).await, &old);

        let id = old.clone();
        sql(&a, move |pool| {
            Box::pin(async move {
                sqlx::query("UPDATE operations SET failure = '{\"message\":7}'::jsonb WHERE id = $1")
                    .bind(id)
                    .execute(&pool)
                    .await
                    .expect("the failure column");
            })
        });
        let r = poll(&a.st, Some(&alice), &old).await;
        assert_eq!(r.status, StatusCode::OK, "an unreadable record: {}", r.text);
        assert!(r.json["error"].get("restact_failure").is_none(), "{}", r.text);
        entry(&list(&a.st, Some(&alice)).await, &old);
    }

    async fn may_replace(n: &Node, who: &str, route: &str, sha: &str) -> bool {
        let mut h = axum::http::HeaderMap::new();
        h.insert(header::AUTHORIZATION, format!("Bearer {who}").parse().unwrap());
        let auth = crate::edge_auth::authenticate_request_inner(&n.st, &h);
        let (p, _, d) = auth.await.expect("a valid credential");
        let (st, route, sha) = (n.st.clone(), route.to_string(), sha.to_string());
        tokio::task::spawn_blocking(move || crate::management::may_replace_code(&st, &p, &d, &route, &sha, false))
            .await
            .expect("join")
    }

    fn code_sha(n: &Node, route: &str) -> String {
        let r = n.st.store.deployment(route).expect("read").expect("a record");
        r.source_sha256.unwrap_or(r.sha256)
    }

    /// A node that has not loaded the verb still answers for it, from the store.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_never_loaded_the_verb_admits_its_owner() {
        let Some((_g, a, b)) = two_nodes() else { return };
        let alice = token(OWNER);
        let route = format!("{}:run", ns());
        deploy_js(&a.st, &alice, &route, "", &throwing(MARK)).await;
        assert!(b.st.exec.verb_policy(&route).is_none(), "setup: node B has not loaded the verb");
        assert!(may_replace(&b, &alice, &route, &code_sha(&a, &route)).await, "the owner may replace the code");
    }

    /// Node B holds a definition in which carol may replace the code; node A then takes that away, by
    /// policy or by redeploying the same code as `runs_as=owner`. Mutant: drop the refresh in
    /// `may_replace_code`.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_nodes_policy_change_and_redeploy_are_honoured() {
        let Some((_g, a, b)) = two_nodes() else { return };
        let (alice, carol) = (token(OWNER), token("carol"));
        for change in ["policy", "redeploy"] {
            let route = format!("{}:run", ns());
            deploy_js(&a.st, &alice, &route, "", &throwing(MARK)).await;
            admit_carol(&a.st, OWNER, &route).await;
            b.st.exec.refresh_definitions(&route).expect("load on node B");
            let hash = code_sha(&a, &route);
            assert!(may_replace(&b, &carol, &route, &hash).await, "{change}: setup, carol may replace the code");
            if change == "policy" {
                set_policy(&a.st, &alice, &route, json!({"write": ["owner"], "execute": ["public"]})).await;
            } else {
                deploy_js(&a.st, &alice, &route, "&runs_as=owner", &throwing(MARK)).await;
            }
            assert_eq!(code_sha(&a, &route), hash, "{change}: the code is the same, only the definition differs");
            let stale = b.st.exec.verb_info(&route).expect("loaded on node B");
            assert!(!stale.runs_as_owner, "{change}: setup, node B still holds the old definition");
            let writes = b.st.exec.verb_policy(&route).expect("policy").write;
            assert_eq!(writes.len(), 2, "{change}: setup, node B still admits carol: {writes:?}");
            assert!(!may_replace(&b, &carol, &route, &hash).await, "{change}: node A's change was not seen");
        }
    }
}
