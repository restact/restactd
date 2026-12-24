//! Declared query parameters on a verb call (restactd#2206, ADR-0161): `restact deploy --request-query`
//! declares the names an HTTP verb may read, and `restact call --query` is checked against them locally,
//! as `--header` is against `requestHeaders`, so a refused name never leaves the machine.
//!
//! Drives the real binary against a request-capturing mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, CapturedRequest, MockHost};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

fn work(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("restact-2206-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn http(query: &[&str]) -> Value {
    json!({"requestHeaders": [], "produces": ["application/json"], "redirects": "none", "requestQuery": query})
}

fn entry(route: &str, kind: &str, http: Option<Value>) -> Value {
    let name = route.rsplit(':').next().unwrap();
    let mut v = json!({"name": name, "kind": kind, "binding": "none", "sourceMediaType": "application/wasm"});
    if let Some(h) = http {
        v["httpVerb"] = h;
    }
    json!({"route": route, "verb": v})
}

/// A host advertising the HTTP-verb tokens (`query_token` adds `verb-http-query`) and five verbs: an action
/// declaring `a` and `b`, an action declaring `a` and `*`, an HTTP action declaring none, an HTTP function
/// declaring `a`, and a plain action.
async fn host(query_token: bool) -> MockHost {
    let mut doc: Value = serde_json::from_str(DISCOVERY).unwrap();
    let feats = doc["service"]["features"].as_array_mut().unwrap();
    feats.push(json!("verb-http-handler"));
    if query_token {
        feats.push(json!("verb-http-query"));
    }
    doc["verbs"] = json!([
        entry("hv:q", "action", Some(http(&["a", "b"]))),
        entry("hv:star", "action", Some(http(&["a", "*"]))),
        entry("hv:none", "action", Some(http(&[]))),
        entry("hv:fn", "function", Some(http(&["a"]))),
        entry("plain:act", "action", None),
    ]);
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            json_reply(200, &json!({"ok": true}))
        }
    })
    .await
}

fn run(w: &PathBuf, url: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", w)
        .env("RESTACT_CONFIG", w.join("none.toml"))
        .env("RESTACT_URL", url)
        .output()
        .unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn data_requests(h: &MockHost) -> Vec<CapturedRequest> {
    h.requests().into_iter().filter(|r| !r.path.starts_with("/.well-known/restact")).collect()
}

/// The decoded query pairs of a request path, in order.
fn pairs(path: &str) -> Vec<(String, String)> {
    let Some((_, q)) = path.split_once('?') else { return Vec::new() };
    reqwest::Url::parse(&format!("http://h/?{q}"))
        .unwrap()
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn kv(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// A refused call is a usage error that says so and sends nothing but the discovery read.
fn assert_refused_locally(h: &MockHost, out: &Output, names: &str) {
    let err = stderr(out);
    assert_eq!(out.status.code(), Some(2), "stderr: {err}");
    assert!(err.contains(names), "the refusal names {names}: {err}");
    assert!(err.contains("nothing was sent"), "{err}");
    assert!(data_requests(h).is_empty(), "no verb call may leave the machine: {:?}", data_requests(h));
}

// ---- call --query ----

#[tokio::test(flavor = "multi_thread")]
async fn a_declared_name_is_sent_and_a_repeated_one_is_sent_repeated() {
    let h = host(true).await;
    let w = work("declared");
    let out = run(&w, &h.url, &["call", "hv:q", "--query", "a=1", "--query", "b=2", "--query", "b=3"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let sent = data_requests(&h);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, "POST");
    assert_eq!(pairs(&sent[0].path), kv(&[("a", "1"), ("b", "2"), ("b", "3")]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undeclared_name_is_refused_locally_naming_the_declared_ones() {
    let h = host(true).await;
    let w = work("undeclared");
    let out = run(&w, &h.url, &["call", "hv:q", "--query", "a=1", "--query", "zz=1"]);
    assert_refused_locally(&h, &out, "zz");
    assert!(stderr(&out).contains('a') && stderr(&out).contains("declared"), "{}", stderr(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verb_that_declares_no_names_and_a_plain_verb_refuse_every_name() {
    for route in ["hv:none", "plain:act"] {
        let h = host(true).await;
        let w = work("none");
        let out = run(&w, &h.url, &["call", route, "--query", "a=1"]);
        assert_refused_locally(&h, &out, "a");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_star_verb_takes_any_name_except_the_reserved_ones() {
    let h = host(true).await;
    let w = work("star");
    let out = run(&w, &h.url, &["call", "hv:star", "--query", "anything=1"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let sent = data_requests(&h);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(pairs(&sent[0].path), kv(&[("anything", "1")]));
    for (arg, name) in [("access_token=t", "access_token"), ("_x=1", "_x")] {
        let h = host(true).await;
        let out = run(&w, &h.url, &["call", "hv:star", "--query", arg]);
        assert_refused_locally(&h, &out, name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn access_token_and_underscore_names_are_refused_even_when_the_verb_declares_them() {
    // The host refuses to declare them; a discovery that lists one anyway (or a forced method that reads
    // no discovery) still must not carry a credential or a reserved name out in a URL.
    for args in [
        vec!["call", "hv:q", "--query", "access_token=t"],
        vec!["call", "plain:act", "--query", "access_token=t"],
        vec!["call", "hv:q", "--post", "--query", "access_token=t"],
        vec!["call", "hv:fn", "--get", "--query", "_x=1"],
    ] {
        let h = host(true).await;
        let w = work("reserved");
        let out = run(&w, &h.url, &args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("access_token") || err.contains("_x"), "{args:?}: {err}");
        assert!(data_requests(&h).is_empty(), "{args:?}: {:?}", data_requests(&h));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn input_is_refused_on_an_action_and_with_post_and_allowed_on_a_function() {
    for args in [
        vec!["call", "hv:q", "--query", "input=x"],
        vec!["call", "hv:q", "--post", "--query", "input=x"],
        vec!["call", "hv:star", "--query", "input=x"],
    ] {
        let h = host(true).await;
        let w = work("input");
        let out = run(&w, &h.url, &args);
        assert_refused_locally(&h, &out, "input");
    }
    let h = host(true).await;
    let w = work("input-fn");
    let out = run(&w, &h.url, &["call", "hv:fn", "--query", "input=x"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let sent = data_requests(&h);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, "GET");
    assert_eq!(pairs(&sent[0].path), kv(&[("input", "x")]));
}

// ---- deploy --request-query ----

fn deploy_query(h: &MockHost) -> Vec<(String, String)> {
    let posts: Vec<_> =
        h.requests().into_iter().filter(|r| r.method == "POST" && r.path.starts_with("/act/modules")).collect();
    assert_eq!(posts.len(), 1, "one deploy POST expected: {posts:?}");
    pairs(&posts[0].path)
}

fn deploy(h: &MockHost, tag: &str, flags: &[&str]) -> Output {
    let w = work(tag);
    let src = w.join("v.js");
    std::fs::write(&src, b"function handle(i) { return {status: 200}; }").unwrap();
    let mut args = vec!["deploy", "--verb", "e2e:v", "--kind", "action"];
    args.extend_from_slice(flags);
    args.push(src.to_str().unwrap());
    run(&w, &h.url, &args)
}

fn value_of(q: &[(String, String)], key: &str) -> Option<String> {
    q.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn request_query_repeats_into_one_comma_list_and_takes_a_star() {
    let h = host(true).await;
    let out = deploy(&h, "dq", &["--http", "--request-query", "a", "--request-query", "b"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let q = deploy_query(&h);
    assert_eq!(value_of(&q, "request_query").as_deref(), Some("a,b"), "{q:?}");
    assert_eq!(value_of(&q, "http").as_deref(), Some("true"), "{q:?}");

    let h = host(true).await;
    let out = deploy(&h, "dq-star", &["--http", "--request-query", "a", "--request-query", "*"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert_eq!(value_of(&deploy_query(&h), "request_query").as_deref(), Some("a,*"));

    let h = host(true).await;
    let out = deploy(&h, "dq-none", &["--http"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert_eq!(value_of(&deploy_query(&h), "request_query"), None, "no flag, no declaration");
}

#[tokio::test(flavor = "multi_thread")]
async fn request_query_without_http_is_refused_locally() {
    let h = host(true).await;
    let out = deploy(&h, "dq-nohttp", &["--request-query", "a"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "stderr: {err}");
    assert!(err.contains("--request-query") && err.contains("add --http"), "{err}");
    assert!(
        !h.requests().iter().any(|r| r.method == "POST" && r.path.starts_with("/act/modules")),
        "nothing was deployed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn request_query_on_a_host_without_the_token_is_exit_3_naming_it() {
    let h = host(false).await;
    let out = deploy(&h, "dq-notoken", &["--http", "--request-query", "a"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(3), "stderr: {err}");
    assert!(err.contains("verb-http-query"), "the refusal names the feature: {err}");
    assert!(
        !h.requests().iter().any(|r| r.method == "POST" && r.path.starts_with("/act/modules")),
        "nothing was deployed"
    );
    // --http alone still works there: the new token gates only the new flag.
    let h = host(false).await;
    let out = deploy(&h, "dq-http-only", &["--http"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
}
