//! restact#622: a JSON request body the host parses must not repeat a member name in any
//! object, at any depth. The host refuses it with `400 invalid-input` AFTER authentication
//! and BEFORE any authority or lookup decision: an authenticated caller, privileged or not,
//! gets the `400` (not a `403`/`404`); on a host with auth configured an anonymous mutation
//! is a `401` with the body unparsed; on an open host the check runs first. Nothing is stored.
//!
//! Each site gets a top-level repeat and (where the site ignores unknown members or stores
//! arbitrary values) a nested one. The refusal must also NAME the problem (the detail says
//! "duplicate" or "repeated"), so a body refused for some other reason cannot pass these.
//! Every site is driven through the router, on each store backend.
//!
//! Out of scope: verb input (passed to the guest unparsed, including accessor `POST`/`PATCH`
//! bodies) and the JSON the host parses from its own responses or files (`secrets` file store).
//! `POST /mcp` is checked before rmcp parses the JSON-RPC body.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_tests::{backends, state_on, token, uniq};
use crate::tests::http_tests::with_reown_policy;

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn raw(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, ctype: &str, body: &str) -> R {
    let mut b = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ctype);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

/// 400, `invalid-input`, and the detail names the repeat.
fn assert_refused_as_repeat(r: &R, what: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: expected 400, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{what}: {}", r.text);
    let d = r.json["detail"].as_str().unwrap_or("").to_ascii_lowercase();
    assert!(
        d.contains("duplicate") || d.contains("repeated"),
        "{what}: the refusal must say a member name is repeated, got detail {d:?}"
    );
}

/// One parse site: a request that is otherwise valid, with the body replaced.
struct Site {
    name: &'static str,
    method: &'static str,
    uri: String,
    ctype: &'static str,
    top: String,
    nested: Option<String>,
}

fn sites(tag: &str) -> Vec<Site> {
    let json = "application/json";
    vec![
        Site {
            name: "data-plane PUT",
            method: "PUT",
            uri: format!("/act/ij{tag}/doc"),
            ctype: json,
            top: r#"{"v":"1","v":"2"}"#.into(),
            nested: None,
        },
        Site {
            name: "data-plane PUT ($policy member)",
            method: "PUT",
            uri: format!("/act/ij{tag}/pol"),
            ctype: json,
            top: r#"{"v":"1","$policy":{"read":["owner"]},"$policy":{"read":["public"]}}"#.into(),
            nested: Some(r#"{"v":"1","$policy":{"read":["owner"],"read":["public"]}}"#.into()),
        },
        Site {
            name: "verb policy PUT",
            method: "PUT",
            uri: format!("/act/ij{tag}/1:v/policy"),
            ctype: json,
            top: r#"{"execute":"owner","execute":"public"}"#.into(),
            nested: None,
        },
        Site {
            name: "verb props PUT",
            method: "PUT",
            uri: format!("/act/ij{tag}/1:v/props"),
            ctype: json,
            top: r#"{"dataProperties":[{"name":"p"}],"dataProperties":[{"name":"q"}]}"#.into(),
            nested: Some(r#"{"dataProperties":[{"name":"p","name":"q"}]}"#.into()),
        },
        Site {
            name: "verb rollback POST",
            method: "POST",
            uri: format!("/act/ij{tag}/1:v/rollback"),
            ctype: json,
            top: r#"{"sha256":"aa","sha256":"bb"}"#.into(),
            nested: None,
        },
        Site {
            name: "sub-token mint",
            method: "POST",
            uri: "/act/tokens/sub".into(),
            ctype: json,
            top: format!(r#"{{"prefix":"ij{tag}","prefix":"other"}}"#),
            nested: Some(format!(r#"{{"prefix":"ij{tag}","extra":{{"x":1,"x":2}}}}"#)),
        },
        Site {
            name: "grant create",
            method: "POST",
            uri: "/act/tokens/grants".into(),
            ctype: json,
            top: r#"{"actor":"bob","actor":"carol"}"#.into(),
            nested: Some(r#"{"actor":"bob","extra":{"x":1,"x":2}}"#.into()),
        },
        Site {
            name: "grant patch",
            method: "PATCH",
            uri: "/act/tokens/grants/no-such-grant".into(),
            ctype: json,
            top: r#"{"label":"a","label":"b"}"#.into(),
            nested: Some(r#"{"label":"a","extra":{"x":1,"x":2}}"#.into()),
        },
        Site {
            name: "grant redeem",
            method: "POST",
            uri: "/act/tokens/grants/redeem".into(),
            ctype: json,
            top: r#"{"code":"c","code":"d","code_verifier":"v"}"#.into(),
            nested: Some(r#"{"code":"c","code_verifier":"v","extra":{"x":1,"x":2}}"#.into()),
        },
        Site {
            name: "schedule registration",
            method: "POST",
            uri: "/act/schedules".into(),
            ctype: json,
            top: format!(r#"{{"target":"ij{tag}:a","target":"ij{tag}:b","intervalSeconds":10}}"#),
            nested: Some(format!(r#"{{"target":"ij{tag}:a","intervalSeconds":10,"extra":{{"x":1,"x":2}}}}"#)),
        },
        Site {
            name: "subscription registration",
            method: "POST",
            uri: "/act/subscriptions".into(),
            ctype: json,
            top: format!(r#"{{"target":"ij{tag}:a","target":"ij{tag}:b","topic":"t"}}"#),
            nested: Some(format!(r#"{{"target":"ij{tag}:a","topic":"t","extra":{{"x":1,"x":2}}}}"#)),
        },
        Site {
            name: "admin reown",
            method: "POST",
            uri: "/admin/reown".into(),
            ctype: json,
            top: format!(r#"{{"from":"bob","from":"carol","to":"alice","path":"ij{tag}","dryRun":true}}"#),
            nested: None,
        },
    ]
}

fn state_for(store: Arc<dyn crate::store::Store>) -> Arc<AppState> {
    with_reown_policy(state_on(store), &["sub:op"])
}

/// The ordering pin: an authenticated but unprivileged caller gets the 400, not the 403/404
/// their authority or the missing target would otherwise earn; an anonymous caller on a host
/// with auth configured gets the 401 (the body is not parsed). Redeem is unauthenticated by
/// design (the code is the credential), so it answers 400 to everyone.
#[tokio::test]
async fn ijson_repeated_member_is_400_after_authentication_and_before_authority() {
    for b in backends() {
        let tag = uniq("a").replace('-', "");
        let st = state_for(b.store.clone());
        let mallory = token("mallory");
        for site in sites(&tag) {
            for (who, tok) in [("anonymous", None), ("unprivileged", Some(mallory.as_str()))] {
                let mut bodies = vec![("top-level", site.top.clone())];
                if let Some(n) = &site.nested {
                    bodies.push(("nested", n.clone()));
                }
                for (depth, body) in bodies {
                    let r = raw(&st, site.method, &site.uri, tok, site.ctype, &body).await;
                    let what = format!("[{}] {} as {who}, {depth} repeat", b.name, site.name);
                    if tok.is_none() && site.name != "grant redeem" {
                        assert_eq!(
                            r.status,
                            StatusCode::UNAUTHORIZED,
                            "{what}: anonymous is refused before the body is read: {}",
                            r.text
                        );
                    } else {
                        assert_refused_as_repeat(&r, &what);
                    }
                }
            }
        }
    }
}

/// With no auth configured the check runs first, as the body is parsed anyway.
#[tokio::test]
async fn ijson_open_host_refuses_a_repeat_for_an_anonymous_caller() {
    for b in backends() {
        let tag = uniq("o").replace('-', "");
        let st = open_state_on(b.store.clone());
        for site in sites(&tag).into_iter().filter(|s| {
            matches!(
                s.name,
                "data-plane PUT"
                    | "verb policy PUT"
                    | "verb props PUT"
                    | "verb rollback POST"
                    | "schedule registration"
                    | "subscription registration"
            )
        }) {
            let r = raw(&st, site.method, &site.uri, None, site.ctype, &site.top).await;
            assert_refused_as_repeat(&r, &format!("[{}] open host, {}", b.name, site.name));
        }
    }
}

fn open_state_on(store: Arc<dyn crate::store::Store>) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

/// A disabled surface still answers 501: the repeat check sits below the kill switches.
#[tokio::test]
async fn ijson_disabled_registration_surface_answers_501_before_the_repeat_check() {
    for b in backends() {
        let st = state_for(b.store.clone());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.events_enabled = false;
        let st = Arc::new(st);
        let alice = token("alice");
        let r = raw(
            &st,
            "POST",
            "/act/subscriptions",
            Some(&alice),
            "application/json",
            r#"{"target":"x:a","target":"x:b","topic":"t"}"#,
        )
        .await;
        assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "[{}] {}", b.name, r.text);
    }
}

async fn mcp_post(tok: Option<&str>, body: String) -> (StatusCode, String) {
    let b = backends().into_iter().next().expect("backend");
    let st = state_for(b.store.clone());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = true;
    let st = Arc::new(st);
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(t) = tok {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let mut req = req.body(Body::from(body)).expect("request");
    req.headers_mut().insert(header::HOST, "localhost".parse().expect("host"));
    let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

const MCP_DUP: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_object","arguments":{"route":"a","route":"b"}}}"#;

/// `POST /mcp`: a JSON-RPC body repeating a member (in a tool call's `arguments`, say) is
/// refused before rmcp parses it, as a JSON-RPC parse error, for an authenticated and an
/// anonymous caller alike (rmcp parses the body for everyone).
#[tokio::test]
async fn ijson_mcp_post_with_a_repeated_member_is_refused() {
    let alice = token("alice");
    for tok in [Some(alice.as_str()), None] {
        let (status, text) = mcp_post(tok, MCP_DUP.into()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{tok:?}: {text}");
        let v: Value = serde_json::from_str(&text).expect("json-rpc error");
        assert_eq!(v["error"]["code"], -32700, "{v}");
        assert!(v["error"]["message"].as_str().unwrap_or("").contains("duplicate"), "{v}");
    }
}

/// An oversize `POST /mcp` body is rmcp's to refuse: the pre-check does not scan it (the
/// repeat at its head would otherwise answer the JSON-RPC parse error instead).
#[tokio::test]
async fn ijson_mcp_post_over_the_body_cap_is_not_scanned() {
    let body = format!("{MCP_DUP}{}", " ".repeat(5 * 1024 * 1024));
    let (status, text) = mcp_post(None, body).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
    assert!(!text.contains("-32700"), "{text}");
}
