//! restact#622: a JSON request body the host parses must not repeat a member name in any
//! object, at any depth. The host refuses it with `400 invalid-input` BEFORE any lookup or
//! authority check, so an anonymous or unprivileged caller gets the `400` too (not a
//! `401`/`403`/`404`), and nothing is stored.
//!
//! Each site gets a top-level repeat and (where the site ignores unknown members or stores
//! arbitrary values) a nested one. The refusal must also NAME the problem (the detail says
//! "duplicate" or "repeated"), so a body refused for some other reason cannot pass these.
//! Every site is driven through the router, on each store backend.
//!
//! Out of scope: verb input (passed to the guest unparsed) and the JSON the host parses from
//! its own responses (`mcp_facet`) or files (`secrets` file store).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::grants_tests::{backends, state_on, token, uniq};
use crate::http_tests::with_reown_policy;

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
            uri: format!("/v1/ij{tag}/doc"),
            ctype: json,
            top: r#"{"v":"1","v":"2"}"#.into(),
            nested: None,
        },
        Site {
            name: "data-plane PUT ($policy member)",
            method: "PUT",
            uri: format!("/v1/ij{tag}/pol"),
            ctype: json,
            top: r#"{"v":"1","$policy":{"read":["owner"]},"$policy":{"read":["public"]}}"#.into(),
            nested: Some(r#"{"v":"1","$policy":{"read":["owner"],"read":["public"]}}"#.into()),
        },
        Site {
            name: "verb policy PUT",
            method: "PUT",
            uri: format!("/v1/ij{tag}/1:v/policy"),
            ctype: json,
            top: r#"{"execute":"owner","execute":"public"}"#.into(),
            nested: None,
        },
        Site {
            name: "verb props PUT",
            method: "PUT",
            uri: format!("/v1/ij{tag}/1:v/props"),
            ctype: json,
            top: r#"{"dataProperties":[{"name":"p"}],"dataProperties":[{"name":"q"}]}"#.into(),
            nested: Some(r#"{"dataProperties":[{"name":"p","name":"q"}]}"#.into()),
        },
        Site {
            name: "verb rollback POST",
            method: "POST",
            uri: format!("/v1/ij{tag}/1:v/rollback"),
            ctype: json,
            top: r#"{"sha256":"aa","sha256":"bb"}"#.into(),
            nested: None,
        },
        Site {
            name: "sub-token mint",
            method: "POST",
            uri: "/v1/tokens/sub".into(),
            ctype: json,
            top: format!(r#"{{"prefix":"ij{tag}","prefix":"other"}}"#),
            nested: Some(format!(r#"{{"prefix":"ij{tag}","extra":{{"x":1,"x":2}}}}"#)),
        },
        Site {
            name: "grant create",
            method: "POST",
            uri: "/v1/tokens/grants".into(),
            ctype: json,
            top: r#"{"actor":"bob","actor":"carol"}"#.into(),
            nested: Some(r#"{"actor":"bob","extra":{"x":1,"x":2}}"#.into()),
        },
        Site {
            name: "grant patch",
            method: "PATCH",
            uri: "/v1/tokens/grants/no-such-grant".into(),
            ctype: json,
            top: r#"{"label":"a","label":"b"}"#.into(),
            nested: Some(r#"{"label":"a","extra":{"x":1,"x":2}}"#.into()),
        },
        Site {
            name: "grant redeem",
            method: "POST",
            uri: "/v1/tokens/grants/redeem".into(),
            ctype: json,
            top: r#"{"code":"c","code":"d","code_verifier":"v"}"#.into(),
            nested: Some(r#"{"code":"c","code_verifier":"v","extra":{"x":1,"x":2}}"#.into()),
        },
        Site {
            name: "schedule registration",
            method: "POST",
            uri: "/v1/schedules".into(),
            ctype: json,
            top: format!(r#"{{"target":"ij{tag}:a","target":"ij{tag}:b","intervalSeconds":10}}"#),
            nested: Some(format!(r#"{{"target":"ij{tag}:a","intervalSeconds":10,"extra":{{"x":1,"x":2}}}}"#)),
        },
        Site {
            name: "subscription registration",
            method: "POST",
            uri: "/v1/subscriptions".into(),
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

/// The ordering pin: an anonymous caller and a valid but unprivileged one both get the 400,
/// not the 401/403/404 their authority or the missing target would otherwise earn.
#[tokio::test]
async fn ijson_repeated_member_is_400_before_any_authority_or_lookup() {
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
                    assert_refused_as_repeat(&r, &format!("[{}] {} as {who}, {depth} repeat", b.name, site.name));
                }
            }
        }
    }
}

/// Controls: the same requests without a repeat are NOT refused as one, so the refusals above
/// cannot be a blanket 400. (Sites that need a deployed target are covered by the refusal
/// ordering test only.)
#[tokio::test]
async fn ijson_unique_members_are_accepted_at_the_data_plane_and_mint() {
    for b in backends() {
        let tag = uniq("c").replace('-', "");
        let st = state_for(b.store.clone());
        let alice = token("alice");
        let r = raw(&st, "PUT", &format!("/v1/ij{tag}/doc"), Some(&alice), "application/json", r#"{"read":"x","v":"1","$policy":{"read":["owner"]}}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] control PUT: {}", b.name, r.text);
        let r = raw(&st, "POST", "/v1/tokens/sub", Some(&alice), "application/json", &format!(r#"{{"prefix":"ij{tag}/doc"}}"#)).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] control mint: {}", b.name, r.text);
        let r = raw(&st, "POST", "/v1/tokens/grants", Some(&alice), "application/json", r#"{"actor":"bob"}"#).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] control grant: {}", b.name, r.text);
    }
}

/// Nothing changes: a refused overwrite leaves the stored object byte-identical, a refused
/// create leaves no object, and a refused grant or mint stores nothing.
#[tokio::test]
async fn ijson_refused_data_plane_write_changes_nothing() {
    for b in backends() {
        let tag = uniq("n").replace('-', "");
        let st = state_for(b.store.clone());
        let alice = token("alice");
        let uri = format!("/v1/ij{tag}/keep");
        let r = raw(&st, "PUT", &uri, Some(&alice), "application/json", r#"{"v":"1"}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] seed: {}", b.name, r.text);
        let before = raw(&st, "GET", &uri, Some(&alice), "application/json", "").await;
        assert_eq!(before.status, StatusCode::OK, "[{}] {}", b.name, before.text);

        for body in [r#"{"v":"2","v":"3"}"#, r#"{"v":"2","$policy":{"read":["owner"],"read":["public"]}}"#] {
            let r = raw(&st, "PUT", &uri, Some(&alice), "application/json", body).await;
            assert_refused_as_repeat(&r, &format!("[{}] owner overwrite {body}", b.name));
        }
        let after = raw(&st, "GET", &uri, Some(&alice), "application/json", "").await;
        assert_eq!(after.text, before.text, "[{}] a refused write must leave the object unchanged", b.name);

        let fresh = format!("/v1/ij{tag}/fresh");
        let r = raw(&st, "PUT", &fresh, Some(&alice), "application/json", r#"{"v":"1","v":"2"}"#).await;
        assert_refused_as_repeat(&r, &format!("[{}] create", b.name));
        let g = raw(&st, "GET", &fresh, Some(&alice), "application/json", "").await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{}] a refused create stores nothing: {}", b.name, g.text);

        let r = raw(&st, "POST", "/v1/tokens/grants", Some(&alice), "application/json", r#"{"actor":"bob","actor":"carol"}"#).await;
        assert_refused_as_repeat(&r, &format!("[{}] grant create", b.name));
        assert!(
            b.store.grants().expect("grants").is_empty(),
            "[{}] a refused grant create must store no grant",
            b.name
        );
    }
}

fn js_runner_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

/// A deployed verb's policy: a refused repeat leaves the stored policy as it was, even for
/// the owner (the body would otherwise open the verb to the public).
#[tokio::test]
async fn ijson_refused_policy_write_leaves_the_verb_policy_unchanged() {
    if !js_runner_path().exists() {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable");
        }
        eprintln!("  (skip) js-runner unavailable");
        return;
    }
    for b in backends() {
        let st = state_for(b.store.clone());
        crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
        let alice = token("alice");
        let tag = uniq("p").replace('-', "");
        let verb = format!("ij{tag}/1:v");
        let r = raw(
            &st,
            "POST",
            &format!("/v1/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000"),
            Some(&alice),
            "text/javascript",
            r#"function invoke(i){ return "ok"; }"#,
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] deploy: {}", b.name, r.text);
        let before = raw(&st, "GET", &format!("/v1/{verb}/policy"), Some(&alice), "application/json", "").await;
        assert_eq!(before.status, StatusCode::OK, "[{}] {}", b.name, before.text);

        let r = raw(&st, "PUT", &format!("/v1/{verb}/policy"), Some(&alice), "application/json", r#"{"execute":"owner","execute":"public"}"#).await;
        assert_refused_as_repeat(&r, &format!("[{}] owner policy PUT", b.name));
        let after = raw(&st, "GET", &format!("/v1/{verb}/policy"), Some(&alice), "application/json", "").await;
        assert_eq!(after.text, before.text, "[{}] a refused policy write must change nothing", b.name);

        // Props: the repeated member would otherwise declare a property.
        let r = raw(&st, "PUT", &format!("/v1/{verb}/props"), Some(&alice), "application/json", r#"{"dataProperties":[{"name":"p"}],"dataProperties":[{"name":"q"}]}"#).await;
        assert_refused_as_repeat(&r, &format!("[{}] owner props PUT", b.name));
        let props = raw(&st, "GET", &format!("/v1/{verb}/props"), Some(&alice), "application/json", "").await;
        assert!(!props.text.contains("\"q\"") && !props.text.contains("\"p\""), "[{}] no property declared: {}", b.name, props.text);
    }
}

/// The rule is about member NAMES in one object: a string value that merely contains a
/// repeated-looking key is not a repeat, and the same name in `$policy` and the data is fine.
#[tokio::test]
async fn ijson_same_name_in_different_objects_is_accepted() {
    for b in backends() {
        let tag = uniq("s").replace('-', "");
        let st = state_for(b.store.clone());
        let alice = token("alice");
        let body = r#"{"a":"1","s":"{\"v\":1,\"v\":2}","$policy":{"read":["owner"],"write":["owner"]}}"#;
        let r = raw(&st, "PUT", &format!("/v1/ij{tag}/ok"), Some(&alice), "application/json", body).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] distinct objects may reuse a name: {}", b.name, r.text);
    }
}
