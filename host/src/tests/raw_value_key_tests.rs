//! A member name serde_json reserves for its raw-value machinery must not be storable.
//!
//! With serde_json's `raw_value` feature on (feature unification), deserializing into `Value` re-parses
//! the string under an object member named `$serde_json::private::RawValue`. A stored property holding that
//! name reads back garbled on Fs, fails the whole store scan (`GET /act` answers 503) or comes back as a
//! value that never passed the strict body rules (ADR-0136), so every write surface refuses the name.
//!
//! The HTTP tests loop [`backends`] (Mem, Fs and, with the `postgres` feature and `RESTACT_DATABASE_URL`,
//! PostgreSQL). Names start `raw_value_key_`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_tests::{backends, state_on, token, uniq};

const KEY: &str = "$serde_json::private::RawValue";

/// Bodies that carry the key: an invalid-JSON payload (breaks an Fs read) and a valid-JSON payload with a
/// repeated name (a read would hand back a value the strict parse refuses), at several positions.
fn bodies() -> Vec<(&'static str, String)> {
    let dup = r#"{\"a\":1,\"a\":2}"#;
    vec![
        ("property value, invalid payload", format!(r#"{{"p":{{"{KEY}":"x"}}}}"#)),
        ("property value, valid payload", format!(r#"{{"p":{{"{KEY}":"{dup}"}}}}"#)),
        ("nested object", format!(r#"{{"p":{{"q":{{"{KEY}":"x"}}}}}}"#)),
        ("inside an array", format!(r#"{{"p":[1,{{"{KEY}":"x"}}]}}"#)),
        ("beside other members", format!(r#"{{"p":{{"ok":1,"{KEY}":"x"}}}}"#)),
        // "!" sorts before "$": the name is not first in a store's key order (jsonb orders by length, then bytes).
        ("after a member that sorts first", format!(r#"{{"p":{{"!":1,"{KEY}":"x"}}}}"#)),
        ("as the property name", format!(r#"{{"{KEY}":"x"}}"#)),
        ("with a non-string payload", format!(r#"{{"p":{{"{KEY}":1}}}}"#)),
    ]
}

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn rq(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, body: &str) -> R {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    R { status, text, json }
}

fn assert_key_refused(r: &R, what: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: expected 400, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{what}: {}", r.text);
    let d = r.json["detail"].as_str().unwrap_or("");
    assert!(d.contains(KEY), "{what}: the detail must name the reserved member name, got {d:?}");
}

fn tag() -> String {
    uniq("r").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

// ---- unit: the body rule -------------------------------------------------------------------

#[test]
fn raw_value_key_strict_json_refuses_the_name_at_any_depth_and_position() {
    for (what, body) in bodies() {
        let e = crate::strict_json::from_slice(body.as_bytes()).expect_err(&format!("{what}: must be refused"));
        assert!(e.to_string().contains(KEY), "{what}: the error names the member name: {e}");
    }
    assert!(crate::strict_json::typed_from_slice::<std::collections::BTreeMap<String, Value>>(
        format!(r#"{{"p":{{"{KEY}":"x"}}}}"#).as_bytes()
    )
    .is_err());
}

#[test]
fn raw_value_key_strict_json_refuses_an_escaped_spelling_of_the_name() {
    // The parser decodes escapes before it sees the name, so an escaped spelling is the same name.
    let body = format!(r#"{{"p":{{"{}u0024serde_json::private::RawValue":"x"}}}}"#, '\\');
    let e = crate::strict_json::from_slice(body.as_bytes()).expect_err("an escaped spelling must be refused");
    assert!(e.to_string().contains(KEY), "the refusal names the member name: {e}");
}

#[test]
fn raw_value_key_strict_json_still_accepts_lookalikes() {
    for name in [
        "$serde_json::private::RawValue2",
        "$serde_json::private",
        "serde_json::private::RawValue",
        "$serde_json::private::rawvalue",
        " $serde_json::private::RawValue",
    ] {
        let body = json!({"p": {name: "x"}}).to_string();
        let v = crate::strict_json::from_slice(body.as_bytes())
            .unwrap_or_else(|e| panic!("{name:?} is an ordinary name: {e}"));
        assert_eq!(v["p"][name], "x", "{name:?}");
    }
    // The text as a VALUE, or as a lone string, is data.
    let v = crate::strict_json::from_slice(json!({"p": KEY, "q": [KEY]}).to_string().as_bytes())
        .expect("a value is not a name");
    assert_eq!(v["p"], KEY);
}

// ---- unit: the verb tier ---------------------------------------------------------------------

#[test]
fn raw_value_key_value_in_refuses_a_json_value_carrying_the_name() {
    use crate::wasm_exec::rest_act::plugin::object::PropertyValue::{Json, Text};
    use crate::wasm_exec::{value_in, InvokeError};
    for (what, body) in bodies().into_iter().filter(|(w, _)| !w.starts_with("as the property")) {
        // value_in takes the property VALUE, so strip the "p" member the HTTP bodies carry.
        let json_text = {
            let start = body.find("\"p\":").expect("p member") + 4;
            body[start..body.len() - 1].to_string()
        };
        match value_in(Json(json_text.clone())) {
            Err(InvokeError::Refused { code, detail }) => {
                assert_eq!(code, "invalid-input", "{what}");
                assert!(detail.contains(KEY), "{what}: the refusal names the member name: {detail:?}");
            }
            other => panic!("{what}: expected invalid-input, got {other:?} for {json_text}"),
        }
    }
    // Controls: the name as plain text, or as a JSON string value, is data.
    assert_eq!(value_in(Text(KEY.into())).unwrap(), json!(KEY));
    assert_eq!(value_in(Json(json!(KEY).to_string())).unwrap(), json!(KEY));
    assert_eq!(value_in(Json(r#"{"ok":1}"#.into())).unwrap(), json!({"ok": 1}));
}

// ---- HTTP: the data plane --------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn raw_value_key_data_plane_put_is_refused_and_stores_nothing() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        for (i, (what, body)) in bodies().iter().enumerate() {
            let path = format!("{t}/d{i}");
            let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, body).await;
            assert_key_refused(&r, &format!("[{n}] PUT {what}"));
            let g = rq(&st, "GET", &format!("/act/{path}"), &alice, "").await;
            assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] {what}: a refused PUT stores nothing: {}", g.text);
        }
        // Over an existing object: unchanged.
        let path = format!("{t}/exists");
        let ok = rq(&st, "PUT", &format!("/act/{path}"), &alice, r#"{"k":"keep"}"#).await;
        assert_eq!(ok.status, StatusCode::CREATED, "[{n}] control PUT: {}", ok.text);
        for (what, body) in bodies() {
            let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, &body).await;
            assert_key_refused(&r, &format!("[{n}] PUT over an existing object, {what}"));
        }
        let g = rq(&st, "GET", &format!("/act/{path}"), &alice, "").await;
        assert_eq!(g.json, json!({"k": "keep"}), "[{n}] a refused PUT changes nothing: {}", g.text);
    }
}

/// The reported damage: one stored write made every read of the collection answer 503.
#[tokio::test(flavor = "multi_thread")]
async fn raw_value_key_a_refused_write_leaves_reads_and_listings_healthy() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        let ok = rq(&st, "PUT", &format!("/act/{t}/good"), &alice, r#"{"k":"v"}"#).await;
        assert_eq!(ok.status, StatusCode::CREATED, "[{n}] control PUT: {}", ok.text);
        for (i, (_, body)) in bodies().iter().enumerate() {
            let _ = rq(&st, "PUT", &format!("/act/{t}/bad{i}"), &alice, body).await;
        }
        let l = rq(&st, "GET", &format!("/act?prefix={t}/"), &alice, "").await;
        assert_eq!(l.status, StatusCode::OK, "[{n}] the listing must stay readable: {}", l.text);
        let paths: Vec<&str> = l.json["objects"]
            .as_array()
            .map(|a| a.iter().filter_map(|o| o["path"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(paths, vec![format!("{t}/good").as_str()], "[{n}] only the clean object is listed: {}", l.text);
        let g = rq(&st, "GET", &format!("/act/{t}/good"), &alice, "").await;
        assert_eq!(g.json, json!({"k": "v"}), "[{n}] {}", g.text);
        assert!(
            st.store.get_attrs(&format!("{t}/bad0")).map(|m| m.is_empty()).unwrap_or(true),
            "[{n}] the store holds the refused write"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_value_key_lookalikes_and_values_are_stored_and_read_back_unchanged() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let path = format!("{}/ctl", tag());
        let body = json!({"p": {"$serde_json::private::RawValue2": "x", "v": KEY}, "q": KEY});
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, &body.to_string()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] control PUT: {}", r.text);
        let g = rq(&st, "GET", &format!("/act/{path}"), &alice, "").await;
        assert_eq!(g.json, body, "[{n}] {}", g.text);
    }
}

// ---- the shared write cores ------------------------------------------------------------------

#[test]
fn raw_value_key_normalize_value_refuses_the_name_in_a_member_at_any_depth() {
    for v in [json!({KEY: "x"}), json!({"p": {KEY: "x"}}), json!({"p": [1, {"q": {KEY: "x"}}]})] {
        let e = crate::canonical_json::normalize_value(v.clone()).expect_err(&format!("{v}: must be refused"));
        assert!(e.to_string().contains(KEY), "the refusal names the member name: {e}");
    }
    let ok = json!({"p": {"$serde_json::private::RawValue2": KEY}, "q": [KEY]});
    assert_eq!(crate::canonical_json::normalize_value(ok.clone()).expect("a lookalike and a value are data"), ok);
}

/// An embedder's `object_put` reaches no other check: the write core refuses the name as a value member and
/// as a property name, and stores nothing.
#[tokio::test(flavor = "multi_thread")]
async fn raw_value_key_the_write_core_refuses_the_name_and_stores_nothing() {
    use crate::tests::nul_refusal_tests::{principal, Fx};
    for b in backends() {
        let n = b.name;
        let f = Fx::new(b.store.clone(), false);
        let path = f.path("core");
        let alice = principal("alice");
        let cases: Vec<(&str, crate::store::Attrs)> = vec![
            ("a nested member", [("p".to_string(), json!({"q": {KEY: "x"}}))].into_iter().collect()),
            ("a property name", [(KEY.to_string(), json!("x"))].into_iter().collect()),
        ];
        for (what, attrs) in cases {
            match f.exec.object_put(&path, &alice, attrs, None) {
                Err(crate::wasm_exec::InvokeError::Refused { code, detail }) => {
                    assert_eq!(code, "invalid-input", "[{n}] {what}");
                    assert!(detail.contains(KEY), "[{n}] {what}: {detail:?}");
                }
                other => panic!("[{n}] {what}: expected invalid-input, got {other:?}"),
            }
        }
        assert!(
            f.store.get_attrs(&path).map(|m| m.is_empty()).unwrap_or(true),
            "[{n}] a refused object_put stored something"
        );
    }
}

/// The verb tier through native verbs, which reach the funnels a Wasm, JS or Python guest reaches, at both
/// consistency levels (the atomic one buffers a foreign write).
#[tokio::test(flavor = "multi_thread")]
async fn raw_value_key_native_verb_writes_refuse_the_name_and_store_nothing() {
    use crate::tests::nul_refusal_tests::Fx;
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("{}/{}", b.name, if atomic { "atomic" } else { "default" });
            let f = Fx::new(b.store.clone(), atomic);
            let (this, other) = (f.path("o1"), f.path("o2"));
            f.seed("o1").await;
            f.seed("o2").await;
            let cases: Vec<(&str, String)> = vec![
                ("set value", format!("setnest kz {KEY}")),
                ("set name", format!("set {KEY} 1")),
                ("set-at value", format!("setatnest {other} kz {KEY}")),
                ("set-at name", format!("setat {other} {KEY} 1")),
            ];
            for (what, script) in &cases {
                let out = f.run("o1", script);
                assert_eq!(out.len(), 1, "[{n}] {what}: {out:?}");
                let rest = out[0]
                    .strip_prefix("ERR:invalid-input:")
                    .unwrap_or_else(|| panic!("[{n}] {what}: expected invalid-input, got {:?}", out[0]));
                assert!(rest.contains(KEY), "[{n}] {what}: the refusal names the member name: {rest:?}");
            }
            for p in [&this, &other] {
                let a = f.attrs(p).to_string();
                assert!(!a.contains("kz") && !a.contains(KEY), "[{n}] {p}: a refused write stored something: {a}");
            }
            // Control: a lookalike is data.
            let out = f.run("o1", "setnest ok $serde_json::private::RawValue2");
            assert_eq!(out, vec!["ok"], "[{n}] control write");
        }
    }
}
