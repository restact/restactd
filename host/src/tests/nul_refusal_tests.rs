//! restactd#863: U+0000 is refused on every write surface, on every store, before any side effect
//! (ADR-0140, with the maintainer rulings of 2026-11-03).
//! PostgreSQL cannot hold U+0000; Mem and Fs could, so the host refuses it everywhere.
//!
//! Every name starts `nul_863_` (the CI postgres step filters on it). The HTTP and verb-tier tests
//! loop [`backends`] (Mem, Fs and, under `--features postgres` with `RESTACT_DATABASE_URL`,
//! PostgreSQL). The verb tier is exercised through NATIVE verbs (no runner needed): they reach the
//! very `HostState` funnels a Wasm, JS or Python guest reaches. Both consistency levels are run
//! (the atomic level reaches `buffer_foreign_set`).
//!
//! Each refusal case asserts: `400` + `restact_code: invalid-input`, a `detail` that names the rule
//! (contains `U+0000`) and carries no control character and never echoes the value, and that
//! nothing was stored. The must-not-refuse controls at the bottom pass before and after the fix and
//! pin the boundary (other controls, the six-character text `\u0000`, blob bytes, verb input,
//! event `data`, legacy stored data).
//!
//! Not testable here: `set-at-if` (`NativeCtx` has no CAS call; it shares the `set-at` funnels), the
//! `/mcp` `tools/call` arguments control (covered by the `repeat_detail` unit test below).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::store::Store;
use crate::tests::grants_tests::{backends, call, state_on, stored, token, token_with, uniq, Resp, SECRET};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

// ---- helpers -----------------------------------------------------------------------------

/// A lowercase alphanumeric tag, unique per call (a persistent database never sees a collision).
fn tag() -> String {
    uniq("n").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

struct Raw {
    status: StatusCode,
    headers: header::HeaderMap,
    bytes: Vec<u8>,
    json: Value,
}

impl Raw {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).to_string()
    }
}

async fn rq(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    ctype: Option<&str>,
    extra: &[(&str, &str)],
    body: Vec<u8>,
) -> Raw {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp =
        crate::grants::test_router(st).oneshot(b.body(Body::from(body)).expect("request")).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body").to_vec();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Raw { status, headers, bytes, json }
}

/// 400 `invalid-input` whose detail names the U+0000 rule and carries no control character.
fn assert_nul_refused(status: StatusCode, j: &Value, text: &str, what: &str) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: expected 400, got {status}: {text}");
    assert_eq!(j["restact_code"], "invalid-input", "{what}: {text}");
    let d = j["detail"].as_str().unwrap_or("");
    assert!(d.contains("U+0000"), "{what}: the detail must name the U+0000 rule, got {d:?}");
    assert!(
        !d.chars().any(char::is_control),
        "{what}: the detail must carry no control character (never echo the value): {d:?}"
    );
}

fn refused(r: &Raw, what: &str) {
    assert_nul_refused(r.status, &r.json, &r.text(), what);
}

fn refused_g(r: &Resp, what: &str) {
    assert_nul_refused(r.status, &r.json, &r.text, what);
}

/// True when any key or string anywhere in `v` holds U+0000.
fn holds_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(a) => a.iter().any(holds_nul),
        Value::Object(m) => m.iter().any(|(k, v)| k.contains('\0') || holds_nul(v)),
        _ => false,
    }
}

fn put_json(path: &str) -> String {
    format!("/act/{path}")
}

// ---- 1. unit: the value rule (C1) ----------------------------------------------------------

fn nul_863_normalize_value_refuses_u0000_in_strings_and_member_names() {
    use crate::canonical_json::normalize_value;
    let bad: Vec<(&str, Value)> = vec![
        ("top-level string", json!("sekrit\u{0}x")),
        ("string in an array", json!(["ok", ["sekrit\u{0}x"]])),
        ("string in an object", json!({"a": {"b": "sekrit\u{0}x"}})),
        ("member name at depth 1", json!({"sekrit\u{0}x": 1})),
        ("member name at depth 3", json!({"a": {"b": {"sekrit\u{0}x": 1}}})),
        ("member name inside an array", json!([{"sekrit\u{0}x": 1}])),
    ];
    for (what, v) in bad {
        let e = normalize_value(v).expect_err(&format!("{what}: U+0000 must be refused"));
        let m = e.to_string();
        assert!(m.contains("U+0000"), "{what}: the error names the rule: {m:?}");
        assert!(!m.contains("sekrit") && !m.contains('\0'), "{what}: the error never echoes the value: {m:?}");
    }
}

fn nul_863_normalize_value_still_accepts_other_controls_and_the_escape_text() {
    use crate::canonical_json::normalize_value;
    for s in ["a\u{1}b", "a\u{1f}b", "a\u{7f}b", "a\nb\tc", "\\u0000"] {
        assert_eq!(normalize_value(json!(s)).expect("accepted"), json!(s), "{s:?}");
        assert_eq!(normalize_value(json!({ s: s })).expect("accepted as a name too"), json!({ s: s }), "{s:?}");
    }
}

// ---- 2. unit: the body rule (C2) ------------------------------------------------------------

fn nul_863_strict_json_refuses_u0000_in_strings_and_member_names() {
    for body in
        [r#""\u0000""#, r#"{"a":"x\u0000"}"#, r#"{"a\u0000":1}"#, r#"[["\u0000"]]"#, r#"{"a":{"b":["\u0000x"]}}"#]
    {
        let e = crate::strict_json::from_slice(body.as_bytes()).expect_err(&format!("{body} must be refused"));
        let m = e.to_string();
        assert!(m.contains("U+0000"), "{body}: the error names the rule: {m:?}");
        assert!(!m.contains('\0'), "{body}: {m:?}");
    }
    // typed_from_slice on a shape that WOULD accept the string must still refuse the NUL.
    assert!(crate::strict_json::typed_from_slice::<std::collections::BTreeMap<String, String>>(br#"{"a":"x\u0000"}"#)
        .is_err());
    assert!(crate::strict_json::typed_from_slice::<std::collections::BTreeMap<String, String>>(br#"{"a\u0000":"x"}"#)
        .is_err());
}

fn nul_863_strict_json_accepts_the_escape_text_and_other_controls() {
    assert_eq!(crate::strict_json::from_slice(br#""\\u0000""#).expect("backslash-u0000 text"), json!("\\u0000"));
    assert_eq!(
        crate::strict_json::from_slice(br#"{"a":"x\u0001y\u001f"}"#).expect("other controls"),
        json!({"a": "x\u{1}y\u{1f}"})
    );
}

/// Verb input travels through the early repeat check and `/mcp` (`mcp_facet`): that pre-check must NOT
/// learn the rule, or verb input carrying U+0000 would be refused (design C2: `Strict` only).
fn nul_863_repeat_detail_does_not_refuse_u0000() {
    assert_eq!(crate::strict_json::repeat_detail(br#"{"a":"\u0000"}"#), None);
    assert_eq!(crate::strict_json::repeat_detail(br#"{"a\u0000":["\u0000"]}"#), None);
    // ...and it still finds a repeat (the intercept: the function is live).
    assert!(crate::strict_json::repeat_detail(br#"{"a":1,"a":2}"#).is_some());
}

// ---- 3. unit: paths (C4) and the WIT boundary (C1) ----------------------------------------------

fn nul_863_addressable_path_refuses_u0000() {
    use crate::wasm_exec::is_addressable_object_path;
    for p in ["a\0b", "a/b\0", "\0", "a/\0/b"] {
        assert!(!is_addressable_object_path(p), "{p:?} holds U+0000 and must be refused");
    }
    assert!(is_addressable_object_path("a/b"), "control: an ordinary path stays addressable");
}

fn nul_863_value_in_refuses_u0000_on_both_arms() {
    use crate::wasm_exec::rest_act::plugin::object::PropertyValue::{Json, Text};
    use crate::wasm_exec::{value_in, InvokeError};
    for (what, pv) in [
        ("text", Text("a\0b".into())),
        ("json string", Json("\"a\\u0000b\"".into())),
        ("json member name", Json("{\"k\\u0000\":1}".into())),
        ("json nested", Json("[{\"k\":[\"\\u0000\"]}]".into())),
    ] {
        match value_in(pv) {
            Err(InvokeError::Refused { code, detail }) => {
                assert_eq!(code, "invalid-input", "{what}");
                assert!(!detail.contains('\0'), "{what}: {detail:?}");
            }
            other => panic!("{what}: expected invalid-input, got {other:?}"),
        }
    }
    // Controls.
    assert_eq!(value_in(Text("a\u{1}b".into())).unwrap(), json!("a\u{1}b"));
    assert_eq!(value_in(Text("\\u0000".into())).unwrap(), json!("\\u0000"));
    assert_eq!(value_in(Json("\"a\\u0001b\"".into())).unwrap(), json!("a\u{1}b"));
}

// ---- 4. HTTP: the data plane (C1, C2, C6) -----------------------------------------------------

async fn nul_863_data_plane_put_refuses_u0000_and_stores_nothing() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        let cases: Vec<(&str, &str)> = vec![
            ("string value", r#"{"k":"a\u0000b"}"#),
            ("nested value", r#"{"k":{"x":["\u0000"]}}"#),
            ("top-level name", r#"{"a\u0000b":"1"}"#),
            ("nested name", r#"{"k":{"a\u0000b":"1"}}"#),
            ("null-removal name", r#"{"a\u0000":null}"#),
            ("$policy matcher", r#"{"k":"1","$policy":{"read":["sub:a\u0000"]}}"#),
            ("$owner restatement", r#"{"k":"1","$owner":"x\u0000"}"#),
        ];
        for (i, (what, body)) in cases.iter().enumerate() {
            let path = format!("{t}/d{i}");
            let r =
                rq(&st, "PUT", &put_json(&path), Some(&alice), Some("application/json"), &[], body.as_bytes().to_vec())
                    .await;
            refused(&r, &format!("[{n}] PUT {what}"));
            let g = rq(&st, "GET", &put_json(&path), Some(&alice), None, &[], vec![]).await;
            assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] {what}: a refused PUT stores nothing: {}", g.text());
            assert!(
                st.store.get_attrs(&path).map(|m| m.is_empty()).unwrap_or(true),
                "[{n}] {what}: the store holds the refused write"
            );
        }
        // The refusal must not depend on the object existing: an existing object is unchanged.
        let path = format!("{t}/exists");
        let ok =
            rq(&st, "PUT", &put_json(&path), Some(&alice), Some("application/json"), &[], br#"{"k":"keep"}"#.to_vec())
                .await;
        assert_eq!(ok.status, StatusCode::CREATED, "[{n}] control PUT: {}", ok.text());
        let r = rq(
            &st,
            "PUT",
            &put_json(&path),
            Some(&alice),
            Some("application/json"),
            &[],
            br#"{"k":"a\u0000b","other":"2"}"#.to_vec(),
        )
        .await;
        refused(&r, &format!("[{n}] PUT over an existing object"));
        let g = rq(&st, "GET", &put_json(&path), Some(&alice), None, &[], vec![]).await;
        assert_eq!(g.json["k"], "keep", "[{n}] a refused PUT changes nothing: {}", g.text());
        assert!(g.json.get("other").is_none(), "[{n}] a refused PUT applies none of its members: {}", g.text());
    }
}

async fn nul_863_anonymous_mutation_is_still_401_not_400() {
    // Ordering pin: the M3 401 precedes the body check (the body is not read for an anonymous caller).
    for b in backends() {
        let st = state_on(b.store.clone());
        let t = tag();
        let r = rq(
            &st,
            "PUT",
            &put_json(&format!("{t}/anon")),
            None,
            Some("application/json"),
            &[],
            br#"{"k":"a\u0000b"}"#.to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{}] {}", b.name, r.text());
    }
}

// ---- 5. HTTP: URL paths (C3), every method (maintainer ruling Q1) ---------------------------------

async fn nul_863_url_path_with_percent_00_is_400_on_every_method() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        let uris = [
            format!("/act/{t}/a%00b"),
            format!("/act/{t}%00/x"),
            format!("/act/{t}/x:v"),
            format!("/act/{t}%00/1:v/policy"), // #862's shadow-create route
            format!("/act/{t}%00/1:v/props"),
            format!("/act/{t}/a%00b:v/code"),
            "/act/schedules/a%00b".to_string(),
            "/act/subscriptions/a%00b".to_string(),
            "/operations/a%00b".to_string(),
            "/act/tokens/grants/a%00b".to_string(),
        ];
        for uri in uris.iter().filter(|u| u.contains("%00")) {
            for method in ["GET", "PUT", "DELETE", "OPTIONS", "POST", "PATCH"] {
                let body = if method == "PUT" || method == "POST" || method == "PATCH" {
                    br#"{"k":"v"}"#.to_vec()
                } else {
                    vec![]
                };
                let r = rq(&st, method, uri, Some(&alice), Some("application/json"), &[], body).await;
                refused(&r, &format!("[{n}] {method} {uri}"));
                assert!(
                    !r.text().contains("%00") && !r.text().contains('\0'),
                    "[{n}] {method} {uri}: the path is never echoed: {}",
                    r.text()
                );
            }
            // Before authentication, like the dot-segment rule: an anonymous caller learns the same.
            let r = rq(&st, "GET", uri, None, None, &[], vec![]).await;
            refused(&r, &format!("[{n}] anonymous GET {uri}"));
        }
        // Controls: the query is NOT checked (verb input travels in `?input=`), and a path without %00 is untouched.
        let r = rq(&st, "GET", &format!("/act/{t}/none?x=%00"), Some(&alice), None, &[], vec![]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] control: %00 in the QUERY is not refused: {}", r.text());
        let r = rq(&st, "GET", &format!("/act/{t}/none"), Some(&alice), None, &[], vec![]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] control: {}", r.text());
    }
}

// ---- 6. HTTP: deploy upload parameters (C5) ---------------------------------------------------------

async fn nul_863_deploy_refuses_u0000_in_upload_parameters() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        let base = format!("verb={t}/1:v&kind=function&exec=public&lang=text/javascript");
        let src = b"function invoke(i){return i}".to_vec();
        let cases = [
            ("description", format!("{base}&description=a%00b")),
            ("calls", format!("{base}&calls=a%00b:c")),
            ("verb object part", format!("verb={t}%00/1:v&kind=function&exec=public&lang=text/javascript")),
            ("verb verb part", format!("verb={t}/1:a%00b&kind=function&exec=public&lang=text/javascript")),
        ];
        for (what, q) in &cases {
            let r =
                rq(&st, "POST", &format!("/act/modules?{q}"), Some(&alice), Some("text/javascript"), &[], src.clone())
                    .await;
            refused(&r, &format!("[{n}] deploy {what}"));
        }
        let d = rq(&st, "GET", "/.well-known/restact", Some(&alice), None, &[], vec![]).await;
        assert_eq!(d.status, StatusCode::OK, "[{n}] discovery: {}", d.text());
        assert!(!d.text().contains(&t), "[{n}] a refused deploy left its verb in discovery");
        // Control: the same upload without U+0000 is not refused for that reason (it is 201, or 415 with no JS runner).
        let r = rq(
            &st,
            "POST",
            &format!("/act/modules?{base}&description=ok"),
            Some(&alice),
            Some("text/javascript"),
            &[],
            src.clone(),
        )
        .await;
        assert!(
            !r.text().contains("U+0000") && matches!(r.status.as_u16(), 201 | 415),
            "[{n}] control deploy: {} {}",
            r.status,
            r.text()
        );
        // Ordering: the M3 401 precedes the parameter check.
        let r = rq(
            &st,
            "POST",
            &format!("/act/modules?{base}&description=a%00b"),
            None,
            Some("text/javascript"),
            &[],
            src.clone(),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] anonymous deploy: {}", r.text());
    }
}

// ---- 7. HTTP: verb policy / props bodies (C2) ---------------------------------------------------------

async fn nul_863_verb_policy_and_props_bodies_refuse_u0000() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        let cases = [
            ("policy matcher", "policy", r#"{"execute":"sub:a\u0000"}"#),
            ("policy member name", "policy", r#"{"execute":"owner","x\u0000":1}"#),
            ("props name", "props", r#"{"dataProperties":[{"name":"p\u0000"}]}"#),
            ("props acl matcher", "props", r#"{"dataProperties":[{"name":"p","acl":{"read":["sub:a\u0000"]}}]}"#),
            ("props default", "props", r#"{"dataProperties":[{"name":"p","default":"a\u0000"}]}"#),
        ];
        for (what, leaf, body) in cases {
            let r = rq(
                &st,
                "PUT",
                &format!("/act/{t}/1:v/{leaf}"),
                Some(&alice),
                Some("application/json"),
                &[],
                body.as_bytes().to_vec(),
            )
            .await;
            refused(&r, &format!("[{n}] {what}"));
        }
        let r = rq(
            &st,
            "POST",
            &format!("/act/{t}/1:v/rollback"),
            Some(&alice),
            Some("application/json"),
            &[],
            br#"{"sha256":"a\u0000"}"#.to_vec(),
        )
        .await;
        refused(&r, &format!("[{n}] rollback body"));
    }
}

// ---- 8. HTTP: registrations (C2, C4) ---------------------------------------------------------------------

async fn nul_863_registrations_refuse_u0000() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        let target = format!("{t}/1:act");
        let subs = [
            ("subscription event filter", json!({"target": target, "topic": "t", "event": "a\u{0}"})),
            ("subscription host topic", json!({"target": target, "topic": "@host/a\u{0}"})),
            ("subscription object topic", json!({"target": target, "topic": format!("{t}/a\u{0}")})),
            ("subscription target", json!({"target": format!("{t}\u{0}/1:act"), "topic": "t"})),
        ];
        for (what, body) in subs {
            let r = call(&st, "POST", "/act/subscriptions", Some(&alice), Some(body)).await;
            refused_g(&r, &format!("[{n}] {what}"));
        }
        let r = call(
            &st,
            "POST",
            "/act/schedules",
            Some(&alice),
            Some(json!({"target": format!("{t}\u{0}/1:act"), "intervalSeconds": 10})),
        )
        .await;
        refused_g(&r, &format!("[{n}] schedule target"));
        // Nothing was recorded.
        let sl = call(&st, "GET", "/act/schedules", Some(&alice), None).await;
        assert!(
            !sl.text.contains("\\u0000") && !sl.text.contains(&t),
            "[{n}] a refused schedule is not listed: {}",
            sl.text
        );
        let l = call(&st, "GET", "/act/subscriptions", Some(&alice), None).await;
        assert!(
            !l.text.contains("\\u0000") && !l.text.contains(&t),
            "[{n}] a refused registration is not listed: {}",
            l.text
        );
    }
}

// ---- 9. HTTP: grants, label/actor and the credential snapshot (C2, C8) -------------------------------------

async fn nul_863_grant_create_refuses_u0000_in_label_actor_and_snapshot() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);

        let r =
            call(&st, "POST", "/act/tokens/grants", Some(&at), Some(json!({"actor": bob, "label": "a\u{0}b"}))).await;
        refused_g(&r, &format!("[{n}] label"));
        let r = call(&st, "POST", "/act/tokens/grants", Some(&at), Some(json!({"actor": format!("{bob}\u{0}")}))).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] actor: {}", r.text);

        // The credential snapshot (C8): the issuer controls these, a caller cannot forge them.
        let snapshots = [
            ("roles", json!({"roles": ["a\u{0}"]})),
            ("groups", json!({"groups": ["g\u{0}"]})),
            ("scope", json!({"scope": "read wr\u{0}ite"})),
            ("claim value", json!({"dept": "e\u{0}ng"})),
            ("claim name", json!({"de\u{0}pt": "eng"})),
        ];
        for (what, extra) in snapshots {
            let tok = token_with(&alice, extra);
            let r = call(&st, "POST", "/act/tokens/grants", Some(&tok), Some(json!({"actor": bob}))).await;
            refused_g(&r, &format!("[{n}] snapshot {what} on create"));
        }
        let list = call(&st, "GET", "/act/tokens/grants", Some(&at), None).await;
        assert_eq!(list.status, StatusCode::OK, "[{n}] {}", list.text);
        assert_eq!(list.json["grants"].as_array().map(Vec::len), Some(0), "[{n}] no grant was stored: {}", list.text);

        // Control: a clean credential creates; renewal (PATCH) with a NUL credential is refused and changes nothing.
        let clean = token_with(&alice, json!({"roles": ["user"]}));
        let r = call(&st, "POST", "/act/tokens/grants", Some(&clean), Some(json!({"actor": bob}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] control create: {}", r.text);
        let id = r.json["id"].as_str().expect("grant id").to_string();
        let dirty = token_with(&alice, json!({"roles": ["user", "a\u{0}"]}));
        let r =
            call(&st, "PATCH", &format!("/act/tokens/grants/{id}"), Some(&dirty), Some(json!({"label": "renewed"})))
                .await;
        refused_g(&r, &format!("[{n}] snapshot on renew"));
        let s = stored(&b.store, &id).expect("the grant is still stored");
        assert_eq!(s.snapshot.roles, vec!["user"], "[{n}] a refused renewal keeps the old snapshot");
        assert!(s.label.as_deref() != Some("renewed"), "[{n}] a refused renewal applies none of its changes");
    }
}

// ---- 10. verb tier through native verbs (C1, C4, C6) --------------------------------------------------------------

pub(super) fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

fn line_of(r: Result<(), InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

/// `setbig n count` / `setatbig p n count`: a value that is an array of `count` objects `{"a":0}`.
fn objects_value(count: &str) -> Value {
    Value::Array((0..count.parse::<usize>().unwrap_or(0)).map(|_| json!({"a": 0})).collect())
}

/// One command per line, one result line per command: `set n v`, `setat p n v`, `setnest n k` (the value `{"q":{k:"x"}}`), `setatnest p n k`, `setbig n count`, `setatbig p n count`, `rm n`, `rmat p n`,
/// `pub topic name data`, `fail message` (the invocation returns `probe-failed`).
fn interpreter() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let mut out: Vec<String> = Vec::new();
        for line in input.lines().filter(|l| !l.trim().is_empty()) {
            let w: Vec<&str> = line.split(' ').collect();
            let a = |i: usize| w.get(i).copied().unwrap_or("");
            let res = match w[0] {
                "set" => line_of(ctx.set(a(1), a(2))),
                "setat" => line_of(ctx.set_at(a(1), a(2), a(3))),
                "setnest" => line_of(ctx.set_value(a(1), &json!({"q": {a(2): "x"}}))),
                "setatnest" => line_of(ctx.set_value_at(a(1), a(2), &json!({"q": {a(3): "x"}}))),
                "setbig" => line_of(ctx.set_value(a(1), &objects_value(a(2)))),
                "setatbig" => line_of(ctx.set_value_at(a(1), a(2), &objects_value(a(3)))),
                "rm" => line_of(ctx.remove(a(1))),
                "rmat" => line_of(ctx.remove_at(a(1), a(2))),
                "pub" => line_of(ctx.publish(a(1), a(2), a(3))),
                "fail" => {
                    return Err(InvocationError {
                        code: "probe-failed".into(),
                        message: line["fail ".len().min(line.len())..].to_string(),
                    })
                }
                other => format!("ERR:invalid-input:unknown command {other}"),
            };
            out.push(res);
        }
        Ok(out.join("\n").into_bytes())
    })
}

pub(super) struct Fx {
    st: Arc<AppState>,
    pub(super) exec: Arc<WasmtimeExecutor>,
    pub(super) store: Arc<dyn Store>,
    root: String,
    alice: String,
}

impl Fx {
    pub(super) fn new(store: Arc<dyn Store>, atomic: bool) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_atomic_invocation(atomic);
        let root = format!("n{}", tag());
        for (verb, kind) in [("run", VerbKind::Action), ("frun", VerbKind::Function)] {
            let mut s = NativeVerbSpec::new(kind, crate::policy::Policy::default_for("alice"));
            s.granted_data = true;
            s.granted_event = true;
            // Some cells write values near the object ceiling; the wall is not what they test, and a loaded run must not end as a timeout.
            s.limits.wall_clock_ms = 60_000;
            exec.register_native_verb(&format!("{root}/{{id}}:{verb}"), s, interpreter());
        }
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store.clone();
        Fx { st: Arc::new(st), exec, store, root, alice: token("alice") }
    }

    pub(super) fn path(&self, leaf: &str) -> String {
        format!("{}/{leaf}", self.root)
    }

    pub(super) async fn seed(&self, leaf: &str) {
        let r = rq(
            &self.st,
            "PUT",
            &put_json(&self.path(leaf)),
            Some(&self.alice),
            Some("application/json"),
            &[],
            br#"{"x":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#.to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "seed {leaf}: {}", r.text());
    }

    /// Run `script` on `leaf`; the invocation itself must succeed (a refused call is a result line).
    pub(super) fn run(&self, leaf: &str, script: &str) -> Vec<String> {
        let out = self
            .exec
            .invoke(
                &format!("{}:run", self.path(leaf)),
                Some(VerbKind::Action),
                &principal("alice"),
                script.as_bytes().to_vec(),
            )
            .unwrap_or_else(|e| panic!("invoke failed: {e:?}\nscript: {script:?}"));
        String::from_utf8_lossy(&out).lines().map(String::from).collect()
    }

    pub(super) fn attrs(&self, path: &str) -> Value {
        let m = self.store.get_attrs(path).unwrap_or_default();
        Value::Object(m.into_iter().collect())
    }
}

fn assert_invalid_input_line(line: &str, what: &str) {
    let rest = line
        .strip_prefix("ERR:invalid-input:")
        .unwrap_or_else(|| panic!("{what}: expected an invalid-input refusal, got {line:?}"));
    assert!(!rest.contains('\0'), "{what}: the message never echoes the value: {rest:?}");
}

async fn nul_863_native_verb_writes_refuse_u0000_and_store_nothing() {
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("{}/{}", b.name, if atomic { "atomic" } else { "default" });
            let f = Fx::new(b.store.clone(), atomic);
            let (this, other) = (f.path("o1"), f.path("o2"));
            f.seed("o1").await;
            f.seed("o2").await;

            // Control (the intercept): ordinary writes through the same verb work and are stored.
            let out = f.run("o1", &format!("set okname fine\nsetat {other} okat fine"));
            assert_eq!(out, vec!["ok", "ok"], "[{n}] control writes");
            assert_eq!(f.attrs(&this)["okname"], "fine", "[{n}] control: the bound write is stored");
            assert_eq!(f.attrs(&other)["okat"], "fine", "[{n}] control: the foreign write is stored");

            // (what, script). Each runs alone so one refusal cannot mask another.
            let cases: Vec<(&str, String)> = vec![
                ("set value", "set kz a\0b".into()),
                ("set name", "set a\0b 1".into()),
                ("set-at value", format!("setat {other} kz a\0b")),
                ("set-at name", format!("setat {other} a\0b 1")),
                ("set-at path", format!("setat {other}\0 kz v")),
                ("remove name", "rm a\0b".into()),
                ("remove-at name", format!("rmat {other} a\0b")),
                ("remove-at path", format!("rmat {other}\0 x")),
            ];
            for (what, script) in &cases {
                let out = f.run("o1", script);
                assert_eq!(out.len(), 1, "[{n}] {what}: {out:?}");
                assert_invalid_input_line(&out[0], &format!("[{n}] {what}"));
            }
            for p in [&this, &other] {
                let a = f.attrs(p);
                assert!(!holds_nul(&a), "[{n}] {p}: a refused write left U+0000 in the store: {a}");
                assert!(a.get("kz").is_none(), "[{n}] {p}: a refused write stored its member: {a}");
            }
            // No object appeared at a NUL path.
            assert!(
                f.store.get_attrs(&format!("{other}\0")).map(|m| m.is_empty()).unwrap_or(true),
                "[{n}] a write to a NUL path stored an object"
            );
        }
    }
}

async fn nul_863_native_publish_refuses_a_nul_topic_but_allows_nul_in_event_data() {
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("{}/{}", b.name, if atomic { "atomic" } else { "default" });
            let f = Fx::new(b.store.clone(), atomic);
            f.seed("o1").await;
            f.seed("ev").await;
            let topic = f.path("ev");
            let bad_topic = format!("{topic}\0");

            let out = f.run("o1", &format!("pub {bad_topic} evt {{}}"));
            assert_invalid_input_line(&out[0], &format!("[{n}] publish to a NUL topic"));
            let (replay, _rx) = f.exec.event_bus().subscribe(&bad_topic, 0);
            assert!(replay.is_empty(), "[{n}] a refused publish reached the bus");

            // Controls: a clean publish lands (so the empty replay above is meaningful), and
            // maintainer ruling Q2: event DATA holding the \u0000 escape is still published.
            let out = f.run("o1", &format!("pub {topic} evt {{\"s\":\"a\\u0000b\"}}"));
            assert_eq!(out, vec!["ok"], "[{n}] event data with U+0000 is allowed");
            let (replay, _rx) = f.exec.event_bus().subscribe(&topic, 0);
            assert!(
                replay.iter().any(|e| e.data.contains("a\\u0000b")),
                "[{n}] the event with U+0000 data was not published: {replay:?}"
            );
        }
    }
}

/// The write core (`write_object_props_as`) checks property names itself: an embedder's `object_put` reaches
/// no other NUL check.
async fn nul_863_embedder_object_put_refuses_a_nul_property_name() {
    for b in backends() {
        let n = b.name;
        let f = Fx::new(b.store.clone(), false);
        let path = f.path("emb");
        let attrs = |k: &str| -> crate::store::Attrs { [(k.to_string(), json!("1"))].into_iter().collect() };
        match f.exec.object_put(&path, &principal("alice"), attrs("a\0b"), None) {
            Err(crate::wasm_exec::InvokeError::Refused { code, detail }) => {
                assert_eq!(code, "invalid-input", "[{n}]");
                assert!(!detail.contains('\0'), "[{n}] {detail:?}");
            }
            other => panic!("[{n}] expected invalid-input, got {other:?}"),
        }
        assert!(
            f.store.get_attrs(&path).map(|m| m.is_empty()).unwrap_or(true),
            "[{n}] a refused object_put stored something"
        );
        // Control (the intercept): an ordinary name is written.
        f.exec
            .object_put(&path, &principal("alice"), attrs("fine"), None)
            .unwrap_or_else(|e| panic!("[{n}] control put: {e:?}"));
        assert_eq!(f.attrs(&path)["fine"], "1", "[{n}]");
    }
}

// ---- 11. async operation error (C7, maintainer ruling Q3) ------------------------------------------------------------------

/// `mk_state` carries an in-process `SharedState`, so the PostgreSQL leg must swap in the database's own
/// (`PgSharedState::op_settle` writes `operations.error`). A no-op on Mem and Fs.
#[allow(unused_variables, unused_mut)]
fn with_pg_shared(st: &mut Arc<AppState>, backend: &str, spare: &mut crate::tests::grants_tests::Spare) {
    #[cfg(feature = "postgres")]
    if backend == "postgres" {
        let url = std::env::var("RESTACT_DATABASE_URL").expect("RESTACT_DATABASE_URL (the postgres backend is live)");
        let units = spare.take().expect("units reserved with the backends");
        let pg = crate::pg::test_support::connect_in(units, &url).expect("connect postgres");
        Arc::get_mut(st).expect("state already shared").shared = pg.shared;
    }
}

async fn nul_863_async_operation_error_settles_with_u0000_replaced() {
    let (all, mut spare) = crate::tests::grants_tests::backends_with_spare(1);
    for b in all {
        let n = b.name;
        let mut f = Fx::new(b.store.clone(), false);
        with_pg_shared(&mut f.st, n, &mut spare);
        f.seed("o1").await;
        let route = format!("/act/{}:run", f.path("o1"));
        let r = rq(
            &f.st,
            "POST",
            &route,
            Some(&f.alice),
            Some("text/plain"),
            &[("prefer", "respond-async")],
            "fail a\0b".as_bytes().to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "[{n}] start: {}", r.text());
        let id =
            r.json["name"].as_str().expect("name").strip_prefix("operations/").expect("operations/ prefix").to_string();
        assert_eq!(
            r.json,
            serde_json::json!({"name": format!("operations/{id}"), "done": false}),
            "[{n}] the 202 body is the operation resource"
        );
        assert_eq!(
            r.headers.get("location").and_then(|v| v.to_str().ok()),
            Some(format!("/operations/{id}").as_str()),
            "[{n}] Location names the same id"
        );
        let mut done = Value::Null;
        for _ in 0..200 {
            let p = rq(&f.st, "GET", &format!("/operations/{id}"), Some(&f.alice), None, &[], vec![]).await;
            if p.json["done"] == true {
                done = p.json;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            done["done"] == true,
            "[{n}] the operation never settled (on PostgreSQL a U+0000 in the error left it running forever)"
        );
        let text = done.to_string();
        assert!(!text.contains("\\u0000"), "[{n}] the recorded error still holds U+0000: {text}");
        assert!(text.contains('\u{fffd}'), "[{n}] U+0000 becomes U+FFFD in the recorded error: {text}");
        assert!(text.contains("probe-failed"), "[{n}] the verb's error code is kept: {text}");
    }
}

// ---- 12. must-not-refuse controls (pass before and after) ------------------------------------------------------------------------

async fn nul_863_control_other_controls_and_escape_text_round_trip() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let path = format!("{}/ctl", tag());
        let body = json!({"a": "x\u{1}y", "b": "p\u{1f}q", "c": "m\nn\to", "t": "\\u0000", "nested": {"k": ["\\u0000", "\u{7f}"]}});
        let r = rq(
            &st,
            "PUT",
            &put_json(&path),
            Some(&alice),
            Some("application/json"),
            &[],
            body.to_string().into_bytes(),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text());
        let g = rq(&st, "GET", &put_json(&path), Some(&alice), None, &[], vec![]).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}] {}", g.text());
        for k in ["a", "b", "c", "t", "nested"] {
            assert_eq!(g.json[k], body[k], "[{n}] member {k} reads back exactly");
        }
    }
}

async fn nul_863_control_blob_bytes_with_a_zero_byte_round_trip() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let path = format!("{}/blob", tag());
        let bytes = vec![0x61u8, 0x00, 0x62, 0x00];
        let r =
            rq(&st, "PUT", &put_json(&path), Some(&alice), Some("application/octet-stream"), &[], bytes.clone()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] a blob PUT with a 0x00 byte: {}", r.text());
        let g = rq(&st, "GET", &put_json(&path), Some(&alice), None, &[], vec![]).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}]");
        assert_eq!(g.bytes, bytes, "[{n}] the bytes read back exactly");
    }
}

async fn nul_863_control_verb_input_with_u0000_reaches_the_verb() {
    for b in backends() {
        let n = b.name;
        let f = Fx::new(b.store.clone(), false);
        f.seed("o1").await;
        let o = f.path("o1");
        // A function with `?input=%00` (the query is verb input, never refused) and an action whose body holds the escape.
        let r = rq(&f.st, "GET", &format!("/act/{o}:frun?input=%00"), Some(&f.alice), None, &[], vec![]).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] function ?input=%00: {}", r.text());
        let r = rq(
            &f.st,
            "POST",
            &format!("/act/{o}:run"),
            Some(&f.alice),
            Some("application/json"),
            &[],
            br#"{"x":"\u0000"}"#.to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] action body with U+0000: {}", r.text());
        // The verb actually ran (the interpreter answers its unknown-command line), so 200 is not a shortcut.
        assert!(r.text().contains("unknown command"), "[{n}] the verb did not receive the input: {}", r.text());
    }
}

/// Stored data keeps loading: a legacy value holding U+0000 (seeded through the store, as a pre-fix Fs host
/// would have) reads back, and a write of ANOTHER member is not blocked by it. PostgreSQL cannot hold such
/// a row at all, so it is skipped there.
async fn nul_863_control_legacy_stored_u0000_still_loads_and_does_not_block_other_writes() {
    for b in backends().into_iter().filter(|b| b.name != "postgres") {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token("alice");
        let path = format!("{}/legacy", tag());
        let mut m = crate::store::Attrs::new();
        m.insert("$owner".into(), "alice".into());
        m.insert("$policy".into(), r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.into());
        m.insert("old".into(), "a\0b".into());
        b.store.put_attrs(&path, &m).expect("seed a legacy object");

        let g = rq(&st, "GET", &put_json(&path), Some(&alice), None, &[], vec![]).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}] a legacy object still loads: {}", g.text());
        assert_eq!(g.json["old"], "a\u{0}b", "[{n}] the legacy value reads back");
        let r =
            rq(&st, "PUT", &put_json(&path), Some(&alice), Some("application/json"), &[], br#"{"fresh":"1"}"#.to_vec())
                .await;
        assert_eq!(
            r.status,
            StatusCode::NO_CONTENT,
            "[{n}] a write of another member is not re-validated against stored data: {}",
            r.text()
        );
        let g = rq(&st, "GET", &put_json(&path), Some(&alice), None, &[], vec![]).await;
        assert_eq!(g.json["fresh"], "1", "[{n}]");
        assert_eq!(g.json["old"], "a\u{0}b", "[{n}] the legacy member survives the merge");
    }
}

#[test]
fn nul_863_value_and_path_validators() {
    crate::tests::test_support::run_cases!(
        nul_863_normalize_value_refuses_u0000_in_strings_and_member_names,
        nul_863_normalize_value_still_accepts_other_controls_and_the_escape_text,
        nul_863_strict_json_refuses_u0000_in_strings_and_member_names,
        nul_863_strict_json_accepts_the_escape_text_and_other_controls,
        nul_863_repeat_detail_does_not_refuse_u0000,
        nul_863_addressable_path_refuses_u0000,
        nul_863_value_in_refuses_u0000_on_both_arms,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nul_863_http_data_plane_deploy_and_management() {
    crate::tests::test_support::run_async_cases!(
        nul_863_data_plane_put_refuses_u0000_and_stores_nothing,
        nul_863_anonymous_mutation_is_still_401_not_400,
        nul_863_url_path_with_percent_00_is_400_on_every_method,
        nul_863_deploy_refuses_u0000_in_upload_parameters,
        nul_863_verb_policy_and_props_bodies_refuse_u0000,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nul_863_registrations_grants_and_native_verbs() {
    crate::tests::test_support::run_async_cases!(
        nul_863_registrations_refuse_u0000,
        nul_863_grant_create_refuses_u0000_in_label_actor_and_snapshot,
        nul_863_native_verb_writes_refuse_u0000_and_store_nothing,
        nul_863_native_publish_refuses_a_nul_topic_but_allows_nul_in_event_data,
        nul_863_embedder_object_put_refuses_a_nul_property_name,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nul_863_async_error_and_controls() {
    crate::tests::test_support::run_async_cases!(
        nul_863_async_operation_error_settles_with_u0000_replaced,
        nul_863_control_other_controls_and_escape_text_round_trip,
        nul_863_control_blob_bytes_with_a_zero_byte_round_trip,
        nul_863_control_verb_input_with_u0000_reaches_the_verb,
        nul_863_control_legacy_stored_u0000_still_loads_and_does_not_block_other_writes,
    );
}
