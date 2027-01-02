//! ADR-0241: both the calling principal and the owner of the calling verb are judged, and the owner counts only for
//! code it saved. Child of [`super`], reusing its world.
//!
//! Each refusal cell runs a control first, so a red run names the missing refusal.

use super::*;

use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::create;

/// The refusal where the account is allowed and the code is not its own.
const UNSAVED: &str = "this verb may not ask who started this call, because a verb on the way here runs code that its \
                       owner did not save with their own credential; this lasts until that owner saves the code again";

const RUNNER: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// A `403 forbidden` whose whole detail is `sentence`, which holds no account and no route.
#[track_caller]
fn refused_as(w: &W, r: &Resp, sentence: &str, what: &str) {
    refused(r, sentence, what);
    assert_eq!(r.json()["detail"], sentence, "{what}: {}", r.text);
    assert!(!sentence.contains(&w.p) && !sentence.contains(':') && !sentence.contains('/'), "{what}: {sentence}");
}

fn pass(route: &str) -> String {
    format!(r#"function invoke(i){{ return compose("{route}", i); }}"#)
}

impl W {
    /// The same world on a host without authentication.
    fn open(&self) -> W {
        let open = W {
            st: state_over(&self.store, self.exec.clone(), false),
            store: self.store.clone(),
            exec: self.exec.clone(),
            p: self.p.clone(),
        };
        crate::bootstrap::bootstrap_js_runner(&open.st, artifact(RUNNER).to_str().expect("utf8"));
        open
    }

    /// Deploys on the [`W::open`] world, as a seed or a deploy made before sign-in was set up would.
    async fn put_unauthenticated(&self, route: &str, extra: &str, src: &str) {
        let uri = format!("/act/modules?verb={route}&kind=action&exec=public&lang={JS}&wall_ms=30000{extra}");
        let r = send(&self.st, "POST", &uri, None, JS, src).await;
        assert_eq!(r.status, StatusCode::CREATED, "anonymous deploy of {route}: {}", r.text);
    }

    /// `owner` lets `other` write the code of `route`.
    async fn share_write(&self, owner: &str, route: &str, other: &str) {
        let body = json!({ "write": ["owner", format!("sub:{other}")] });
        let r = self.set_policy(owner, route, &body).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "share {route} with {other}: {}", r.text);
    }

    /// A code replacement of `route` by the bearer `tok`.
    async fn put_code(&self, tok: &str, route: &str, src: &str) {
        let r = self.bearer("PUT", &format!("/act/{}/code", enc(route)), tok, JS, src, None).await;
        assert!(r.status.is_success(), "PUT code of {route}: {} {}", r.status, r.text);
    }

    async fn bearer(&self, method: &str, uri: &str, tok: &str, ctype: &str, body: &str, prefer: Option<&str>) -> Resp {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, ctype)
            .header(header::AUTHORIZATION, format!("Bearer {tok}"));
        if let Some(p) = prefer {
            b = b.header("prefer", p);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, text: String::from_utf8_lossy(&bytes).into_owned() }
    }

    /// An access token by which an agent acts for `owner`.
    async fn agent_of(&self, owner: &str) -> String {
        let g = create(&self.st, &token(owner), "helper", json!({ "read_only": false })).await;
        let id = g["id"].as_str().expect("grant id").to_string();
        let r = ok(xchg(&self.st, &id, &token("helper"), ACCESS_TYPE).await);
        r.json["access_token"].as_str().expect("access_token").to_string()
    }

    /// Runs `route` as an operation of `who` and returns the finished operation's body.
    async fn operation(&self, who: &str, route: &str) -> String {
        let uri = format!("/act/{route}");
        let r = self.bearer("POST", &uri, &token(who), "text/plain", "", Some("respond-async")).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "start {route}: {}", r.text);
        let name = r.json()["name"].as_str().expect("operation name").to_string();
        for _ in 0..500 {
            let r = self.bearer("GET", &format!("/{name}"), &token(who), JSON_TYPE, "", None).await;
            assert_eq!(r.status, StatusCode::OK, "poll {name}: {}", r.text);
            if r.json()["done"] == true {
                return r.text;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the operation of {route} did not finish");
    }
}

// ---- who made the call ------------------------------------------------------------------------------

async fn a_strangers_verb_between_answers_only_when_it_is_listed() {
    // `(the stranger's deploy flags, what runs it)`
    for (flags, what) in [("", "caller-run"), ("&runs_as=owner", "owner-run")] {
        let Some(w) = world() else { return };
        let reader = w.js("site", "reader", RAO, ASK).await;
        let mid = w.link("mallory", "mid", flags, &reader).await;
        w.reads(&w.call(Some("bob"), &reader, "").await, "site", "bob", "control: direct");
        refused_as(&w, &w.call(Some("bob"), &mid, "").await, CHAIN, what);
        w.allow_via("site", &reader, &["sub:carol"]).await;
        refused_as(&w, &w.call(Some("bob"), &mid, "").await, CHAIN, &format!("{what}: another account listed"));
        w.allow_via("site", &reader, &["sub:mallory"]).await;
        w.reads(&w.call(Some("bob"), &mid, "").await, "site", "bob", &format!("{what}: listed"));
    }
}

async fn a_later_step_does_not_repair_a_strangers_caller_run_verb() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let inner = w.link("site", "inner", "", &reader).await;
    let mid = w.link("mallory", "mid", "", &inner).await;
    w.reads(&w.call(Some("bob"), &inner, "").await, "site", "bob", "control: the site's own front");
    refused_as(&w, &w.call(Some("bob"), &mid, "").await, CHAIN, "two steps deep");
    // The list of a verb further down says nothing about the first step.
    w.allow_via("site", &reader, &["sub:mallory"]).await;
    refused_as(&w, &w.call(Some("bob"), &mid, "").await, CHAIN, "listed further down only");
    w.allow_via("site", &inner, &["sub:mallory"]).await;
    w.reads(&w.call(Some("bob"), &mid, "").await, "site", "bob", "listed at the first step");
}

async fn an_allowed_owner_does_not_stand_in_for_the_principal() {
    let Some(w) = world() else { return };
    let reader = w.js("carol", "reader", RAO, ASK).await;
    let relay = w.link("carol", "relay", "", &reader).await;
    w.allow_via("carol", &relay, &["sub:site"]).await;
    let front = w.link("site", "front", "&runs_as=owner", &relay).await;
    w.reads(&w.call(Some("bob"), &relay, "").await, "carol", "bob", "control: the relay directly");
    refused_as(&w, &w.call(Some("bob"), &front, "").await, CHAIN, "site is not listed at the reader");
    w.allow_via("carol", &reader, &["sub:site"]).await;
    w.reads(&w.call(Some("bob"), &front, "").await, "carol", "bob", "site listed at both steps");
}

async fn an_account_that_is_not_allowed_is_named_before_unsaved_code() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let mid = w.link("mallory", "mid", "", &reader).await;
    w.share_write("mallory", &mid, "carol").await;
    w.put_code(&token("carol"), &mid, &pass(&reader)).await;
    refused_as(&w, &w.call(Some("bob"), &mid, "").await, CHAIN, "neither the account nor the code counts");
    w.allow_via("site", &reader, &["sub:mallory"]).await;
    refused_as(&w, &w.call(Some("bob"), &mid, "").await, UNSAVED, "the account listed");
}

// ---- who saved the code -----------------------------------------------------------------------------

async fn code_saved_by_a_write_grantee_is_not_the_owners() {
    // `(who owns the composing verb, who started the call, what the cell is)`
    for (front_owner, who, what) in [
        ("site", "bob", "the asked verb's owner's front"),
        ("bob", "bob", "the caller's own front"),
        ("alice", "bob", "a listed account's front"),
    ] {
        let Some(w) = world() else { return };
        let reader = w.js("site", "reader", RAO, ASK).await;
        w.allow_via("site", &reader, &["sub:alice"]).await;
        let front = w.link(front_owner, "front", "", &reader).await;
        w.reads(&w.call(Some(who), &front, "").await, "site", who, &format!("control: {what}"));
        w.share_write(front_owner, &front, "mallory").await;
        w.put_code(&token("mallory"), &front, &pass(&reader)).await;
        refused_as(&w, &w.call(Some(who), &front, "").await, UNSAVED, what);
        // Listing the account that wrote the code does not make it the owner's.
        w.allow_via("site", &reader, &["sub:alice", "sub:mallory"]).await;
        refused_as(&w, &w.call(Some(who), &front, "").await, UNSAVED, &format!("{what}: the writer listed"));
        w.put_code(&token(front_owner), &front, &pass(&reader)).await;
        w.reads(&w.call(Some(who), &front, "").await, "site", who, &format!("{what}: saved again"));
    }
}

async fn a_rollback_by_a_write_grantee_is_not_the_owners() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let front = w.link("site", "front", "", &reader).await;
    w.js("site", "front", &format!("&calls={reader}"), &format!("{} // v2", pass(&reader))).await;
    let history = format!("/act/{}/history", enc(&front));
    let h = w.bearer("GET", &history, &token("site"), JSON_TYPE, "", None).await;
    assert_eq!(h.status, StatusCode::OK, "history: {}", h.text);
    let entry = h.json()["history"][0].clone();
    let mut target = serde_json::Map::new();
    for k in ["sha256", "sourceSha256", "sourceMediaType"] {
        if let Some(v) = entry.get(k) {
            target.insert(k.to_string(), v.clone());
        }
    }
    w.share_write("site", &front, "mallory").await;
    w.reads(&w.call(Some("bob"), &front, "").await, "site", "bob", "control: a share alone changes nothing");
    let uri = format!("/act/{}/rollback", enc(&front));
    let body = Value::Object(target).to_string();
    let r = w.bearer("POST", &uri, &token("mallory"), JSON_TYPE, &body, None).await;
    assert!(r.status.is_success(), "the grantee's rollback: {} {}", r.status, r.text);
    refused_as(&w, &w.call(Some("bob"), &front, "").await, UNSAVED, "the grantee chose the version");
}

async fn an_agents_save_counts_on_the_callers_own_verb_only() {
    // `(who owns the composing verb, who started the call, whether the agent's save counts)`
    for (front_owner, who, counts) in [("bob", "bob", true), ("site", "site", true), ("site", "bob", false)] {
        let Some(w) = world() else { return };
        let what = format!("{who} runs {front_owner}'s front, saved by {front_owner}'s agent");
        let reader = w.js("site", "reader", RAO, ASK).await;
        let front = w.link(front_owner, "front", "", &reader).await;
        w.reads(&w.call(Some(who), &front, "").await, "site", who, &format!("control: {what}"));
        let agent = w.agent_of(front_owner).await;
        w.put_code(&agent, &front, &pass(&reader)).await;
        let r = w.call(Some(who), &front, "").await;
        if counts {
            w.reads(&r, "site", who, &what);
        } else {
            refused_as(&w, &r, UNSAVED, &what);
            w.put_code(&token(front_owner), &front, &pass(&reader)).await;
            w.reads(&w.call(Some(who), &front, "").await, "site", who, "saved again by the owner");
        }
    }
}

async fn a_reowned_verb_is_nobodys_until_the_new_owner_saves_it() {
    let Some(w) = world() else { return };
    let reader = w.js("carol", "reader", RAO, ASK).await;
    let front = format!("{}r/{{id}}:front", w.p);
    let called = format!("{}r/1:front", w.p);
    w.put_verb("alice", &front, JS, &format!("&calls={reader}"), &pass(&reader)).await;
    refused_as(&w, &w.call(Some("bob"), &called, "").await, CHAIN, "control: alice is not listed");
    let body = json!({"from": "alice", "to": "carol", "path": format!("{}r", w.p), "subtree": true, "dryRun": false});
    let r = send(&w.st, "POST", "/admin/reown", Some("op"), JSON_TYPE, &body.to_string()).await;
    assert_eq!(r.status, StatusCode::OK, "reown: {}", r.text);
    refused_as(&w, &w.call(Some("bob"), &called, "").await, UNSAVED, "moved, not saved yet");
    w.put_code(&token("carol"), &front, &pass(&reader)).await;
    w.reads(&w.call(Some("bob"), &called, "").await, "carol", "bob", "saved by the new owner");
}

// ---- anonymous code ---------------------------------------------------------------------------------

async fn anonymous_code_passes_the_name_on_only_where_it_is_listed() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let front = w.r("front");
    w.open().put_unauthenticated(&front, &format!("&calls={reader}"), &pass(&reader)).await;
    let mallorys = w.link("mallory", "mallorys", "", &reader).await;
    let r = w.call(None, &front, "").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"{"inv":null}"#), "its own caller is anonymous");
    refused_as(&w, &w.call(None, &mallorys, "").await, CHAIN, "a named account's verb, nobody signed in");
    refused_as(&w, &w.call(Some("bob"), &front, "").await, CHAIN, "anonymous code, unlisted");
    w.allow_via("site", &reader, &["sub:anonymous"]).await;
    w.reads(&w.call(Some("bob"), &front, "").await, "site", "bob", "listed as sub:anonymous");
}

async fn anonymous_code_that_runs_as_its_owner_follows_the_same_list() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let front = w.r("front");
    w.open().put_unauthenticated(&front, &format!("&runs_as=owner&calls={reader}"), &pass(&reader)).await;
    refused_as(&w, &w.call(Some("bob"), &front, "").await, CHAIN, "owner-run anonymous code, unlisted");
    w.allow_via("site", &reader, &["sub:anonymous"]).await;
    w.reads(&w.call(Some("bob"), &front, "").await, "site", "bob", "owner-run, listed as sub:anonymous");
}

async fn anonymous_owned_code_saved_by_a_named_account_is_not_anonymous_code() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let front = w.r("front");
    let open = w.open();
    open.put_unauthenticated(&front, &format!("&calls={reader}"), &pass(&reader)).await;
    let share = json!({ "write": ["owner", "sub:mallory"] }).to_string();
    let r = send(&open.st, "PUT", &format!("/act/{}/policy", enc(&front)), None, JSON_TYPE, &share).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "share {front} with mallory: {}", r.text);
    w.allow_via("site", &reader, &["sub:anonymous"]).await;
    w.reads(&w.call(Some("bob"), &front, "").await, "site", "bob", "control: before the save");
    w.put_code(&token("mallory"), &front, &pass(&reader)).await;
    refused_as(&w, &w.call(Some("bob"), &front, "").await, UNSAVED, "saved by a named account");
    w.allow_via("site", &reader, &["sub:anonymous", "sub:mallory"]).await;
    refused_as(&w, &w.call(Some("bob"), &front, "").await, UNSAVED, "the writer listed too");
}

async fn a_host_without_authentication_refuses_nothing() {
    let Some(w) = world() else { return };
    let reader = w.r("reader");
    let front = w.r("front");
    let open = w.open();
    open.put_unauthenticated(&reader, RAO, ASK).await;
    open.put_unauthenticated(&front, &format!("&calls={reader}"), &pass(&reader)).await;
    let r = open.call(None, &front, "").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"{"inv":null}"#), "{}", r.text);
}

// ---- other roots ------------------------------------------------------------------------------------

async fn an_async_operation_follows_the_same_rule() {
    let Some(w) = world() else { return };
    let reader = w.js("site", "reader", RAO, ASK).await;
    let mid = w.link("mallory", "mid", "", &reader).await;
    let done = w.operation("bob", &reader).await;
    assert!(done.contains(&w.name("site", "bob")), "control: a direct operation reads: {done}");
    let done = w.operation("bob", &mid).await;
    assert!(done.contains(CHAIN) && !done.contains(&w.name("site", "bob")), "below a stranger: {done}");
}

async fn a_hook_root_follows_the_same_rule() {
    let Some(w) = world() else { return };
    let (reader, _, log) = lent_world(&w).await;
    let mid = w.link("mallory", "mid", "", &reader).await;
    let hook = format!("{}obj/{{id}}:onCreate", w.p);
    w.put_verb("alice", &hook, JS, &format!("&object=allow&calls={mid}"), &recorder(&mid, &log, "hook")).await;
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
    assert!(got.starts_with("ERR ") && got.contains("forbidden") && got.contains(CHAIN), "unlisted: {got}");
    w.allow_via("alice", &reader, &["sub:mallory"]).await;
    fire(2).await;
    let got = logged(&w, &log, "hook").await;
    assert_eq!(got, json!({ "inv": w.name("alice", "alice") }).to_string(), "listed: the registrant");
}

// ---- answering less instead of failing --------------------------------------------------------------

async fn a_composing_verb_may_catch_the_refused_read_of_a_small_verb() {
    // `(the outer verb's deploy flags, what runs it)`
    for (flags, what) in [("", "caller-run"), ("&runs_as=owner", "owner-run")] {
        let Some(w) = world() else { return };
        let ask = w.js("site", "ask", "&invoker=1", ASK).await;
        let src = format!(
            r#"function invoke(i){{ try {{ return compose("{ask}", i); }} catch(e) {{ return String(e).indexOf("forbidden") >= 0 ? "without a name" : "other " + String(e); }} }}"#
        );
        let outer = w.js("site", "outer", &format!("{flags}&calls={ask}"), &src).await;
        let mid = w.link("mallory", "mid", "", &outer).await;
        w.reads(&w.call(Some("bob"), &outer, "").await, "site", "bob", &format!("control: {what}"));
        let r = w.call(Some("bob"), &mid, "").await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "without a name"), "{what} outer verb");
    }
}

async fn a_verb_that_reads_the_name_itself_cannot_catch_the_refusal() {
    let Some(w) = world() else { return };
    let src = r#"function invoke(i){ try { caller.invoker(); } catch(e) { return "caught"; } return "read"; }"#;
    let reader = w.js("site", "reader", RAO, src).await;
    let mid = w.link("mallory", "mid", "", &reader).await;
    let r = w.call(Some("bob"), &reader, "").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "read"), "control: a direct call reads");
    refused_as(&w, &w.call(Some("bob"), &mid, "").await, CHAIN, "try/catch around its own read");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invoker_chain_owner_code() {
    run_async_cases!(
        a_strangers_verb_between_answers_only_when_it_is_listed,
        a_later_step_does_not_repair_a_strangers_caller_run_verb,
        an_allowed_owner_does_not_stand_in_for_the_principal,
        an_account_that_is_not_allowed_is_named_before_unsaved_code,
        code_saved_by_a_write_grantee_is_not_the_owners,
        a_rollback_by_a_write_grantee_is_not_the_owners,
        an_agents_save_counts_on_the_callers_own_verb_only,
        a_reowned_verb_is_nobodys_until_the_new_owner_saves_it,
        anonymous_code_passes_the_name_on_only_where_it_is_listed,
        anonymous_code_that_runs_as_its_owner_follows_the_same_list,
        anonymous_owned_code_saved_by_a_named_account_is_not_anonymous_code,
        a_host_without_authentication_refuses_nothing,
        an_async_operation_follows_the_same_rule,
        a_hook_root_follows_the_same_rule,
        a_composing_verb_may_catch_the_refused_read_of_a_small_verb,
        a_verb_that_reads_the_name_itself_cannot_catch_the_refusal,
    );
}
