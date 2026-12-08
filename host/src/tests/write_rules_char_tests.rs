//! Characterisation of today's refusals and outcomes on the two write doors a seed bundle shares
//! with a tenant: POST /v1/modules and the data-plane PUT (ADR-0193 D15, one set of validators).
//! Each row pins the status, the restact_code and a detail fragment (or the stored record for a clamp),
//! so moving the checks into a shared module cannot change an answer.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::ancestry_guard_tests::{state, tag, Cfg};
use crate::tests::grants_tests::{backends, token};

async fn send(st: &Arc<AppState>, req: Request<Body>) -> (StatusCode, String) {
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn upload(st: &Arc<AppState>, query: &str, ctype: &str, body: Vec<u8>) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}"))
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, ctype)
        .body(Body::from(body))
        .expect("request");
    send(st, req).await
}

async fn put(st: &Arc<AppState>, uri: &str, body: &[u8]) -> (StatusCode, String) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_vec()))
        .expect("request");
    send(st, req).await
}

async fn get_json(st: &Arc<AppState>, uri: &str) -> Value {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::empty())
        .expect("request");
    serde_json::from_str(&send(st, req).await.1).unwrap_or(Value::Null)
}

async fn absent(st: &Arc<AppState>, uri: &str) -> bool {
    let req = Request::builder().method("GET").uri(uri).header(header::AUTHORIZATION, format!("Bearer {}", token("alice"))).body(Body::empty()).expect("request");
    send(st, req).await.0 == StatusCode::NOT_FOUND
}

fn code_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("restact_code").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

/// One refusal row: the request's label, the answer it must give, and a detail fragment.
struct Row {
    label: String,
    want_status: StatusCode,
    want_code: &'static str,
    detail: &'static str,
}

fn row(label: impl Into<String>, want_status: u16, want_code: &'static str, detail: &'static str) -> Row {
    Row { label: label.into(), want_status: StatusCode::from_u16(want_status).expect("status"), want_code, detail }
}

/// Collects every mismatch so one run reports the whole table.
fn check(backend: &str, r: &Row, got: &(StatusCode, String), misses: &mut Vec<String>) {
    let code = code_of(&got.1);
    let ok = got.0 == r.want_status && code == r.want_code && got.1.contains(r.detail);
    if !ok {
        let shown: String = got.1.chars().take(300).collect();
        misses.push(format!("[{backend}] {}: want {} {} ~{:?}; got {} {} {shown}", r.label, r.want_status, r.want_code, r.detail, got.0, code));
    }
}

fn with_max_route_bytes(st: Arc<AppState>, n: usize) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.max_route_bytes = n;
    Arc::new(st)
}

fn component() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("")
}

fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

const WASM: &str = "application/wasm";

// =========================================================================
// POST /v1/modules
// =========================================================================

/// Each request is refused before any deploy side effect.
#[tokio::test]
async fn write_rules_char_deploy_refusals() {
    let long_route = format!("{}:v", "r".repeat(70));
    let long_object = format!("{}:v", "o".repeat(1025));
    let many_calls: Vec<String> = (0..257).map(|i| format!("c{i}:x")).collect();
// calls is one comma-separated parameter.
    let calls_param = |v: &[String]| v.join(",");
    let long_entry = format!("{}:x", "e".repeat(70));
    let long_produces = format!("text/{}", "p".repeat(260));
    let long_desc = "d".repeat(1025);

    let cases: Vec<(Row, String)> = vec![
        (row("route without a verb part (root scope)", 403, "forbidden", "root scope"), "verb=nocolon".into()),
        (row("route with an empty segment", 400, "invalid-input", ""), "verb=a//b:v".into()),
        (row("route with a dot segment", 400, "invalid-input", ""), "verb=a/./b:v".into()),
        (row("route over RESTACT_MAX_ROUTE_BYTES", 400, "invalid-input", "64"), format!("verb={long_route}")),
        (row("object part over 1024 bytes", 400, "invalid-input", "1024"), format!("verb={long_object}")),
        (row("calls over 256 entries", 400, "invalid-input", "calls exceeds 256 entries"), format!("verb=ok:v&calls={}", calls_param(&many_calls))),
        (row("calls entry over the cap", 400, "invalid-input", "calls entry exceeds 64 bytes"), format!("verb=ok:v&calls={}", long_entry)),
        (row("produces invalid header value", 400, "invalid-input", "not a valid media type"), "verb=ok:v&produces=a%0Ab".into()),
        (row("produces a list", 400, "invalid-input", "exactly one"), format!("verb=ok:v&produces={}", enc("text/html,image/svg+xml"))),
        (row("produces non-ASCII", 400, "invalid-input", "exactly one"), format!("verb=ok:v&produces={}", enc("text/é"))),
        (row("produces over 256 bytes", 400, "invalid-input", "produces exceeds 256 bytes"), format!("verb=ok:v&produces={}", enc(&long_produces))),
        (row("mem_mb overflow", 400, "invalid-input", "overflow"), "verb=ok:v&mem_mb=20000000000000000".into()),
        (row("description over its bound", 400, "invalid-input", "1024"), format!("verb=ok:v&description={long_desc}")),
        (row("compose grant not allow/deny", 400, "invalid-input", "compose must be"), "verb=ok:v&compose=maybe".into()),
        (row("object grant not allow/deny", 400, "invalid-input", "object must be"), "verb=ok:v&object=yes".into()),
        (row("event grant not allow/deny", 400, "invalid-input", "event must be"), "verb=ok:v&event=1".into()),
        (row("llm grant not allow/deny", 400, "invalid-input", "llm must be"), "verb=ok:v&llm=on".into()),
        (row("exec neither public nor owner", 400, "invalid-input", "exec must be"), "verb=ok:v&exec=everyone".into()),
        (row("unknown parameter", 400, "invalid-input", "bogus"), "verb=ok:v&bogus=1".into()),
    ];
    let mut misses = Vec::new();
    for b in backends() {
        let st = with_max_route_bytes(state(b.store.clone(), Cfg::INHERIT, None), 64);
        // The object-part row needs a route bound above the 1024-byte cap.
        let wide = with_max_route_bytes(state(b.store.clone(), Cfg::INHERIT, None), 4096);
        for (r, q) in &cases {
            let target = if r.label.starts_with("object part") { &wide } else { &st };
            let got = upload(target, q, WASM, component()).await;
            check(b.name, r, &got, &mut misses);
        }
        let (s, body) = upload(&st, "verb=ok:v", WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] control: the same module deploys with valid parameters: {body}", b.name);
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

/// Over a ceiling the value is clamped, not refused; the record carries the clamped value.
#[tokio::test]
async fn write_rules_char_deploy_clamps_the_limits() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (s, body) = upload(&st, "verb=clamp:v&fuel=999999999999999&mem_mb=999999&wall_ms=999999999", WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        let info = st.exec.verb_info("clamp:v").expect("deployed");
        assert_eq!(info.limits.fuel, 100_000_000_000, "[{}] fuel clamped", b.name);
        assert_eq!(info.limits.memory_bytes, 536_870_912, "[{}] memory clamped to 512 MiB", b.name);
        assert_eq!(info.limits.wall_clock_ms, 30_000, "[{}] wall clamped to 30 s", b.name);
    }
}

fn runner() -> Option<std::path::PathBuf> {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    p.exists().then_some(p)
}

/// A module over 10 MiB is refused and nothing is registered; a script over 256 KiB likewise.
#[tokio::test]
async fn write_rules_char_deploy_size_caps() {
    let r = runner();
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, r.as_ref().and_then(|p| p.to_str()));
        let (s, body) = upload(&st, "verb=big:v", WASM, vec![0u8; 10 * 1024 * 1024 + 1]).await;
        assert_eq!((s, code_of(&body).as_str()), (StatusCode::PAYLOAD_TOO_LARGE, "payload-too-large"), "[{}] {body}", b.name);
        assert!(body.contains("limit is 10485760"), "[{}] {body}", b.name);
        assert!(st.exec.verb_info("big:v").is_none(), "[{}] nothing registered", b.name);
        if r.is_none() {
            assert!(std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"), "RESTACT_REQUIRE_JS=1 but js-runner unavailable");
            eprintln!("  (skip) js-runner unavailable: script cap not characterised");
            continue;
        }
        let script = "x".repeat(256 * 1024 + 1);
        let (s, body) = upload(&st, "verb=bigjs:v&lang=text/javascript", "text/javascript", script.into_bytes()).await;
        assert_eq!((s, code_of(&body).as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "invalid-source"), "[{}] {body}", b.name);
        assert!(body.contains("limit for text/javascript is 262144"), "[{}] {body}", b.name);
        assert!(st.exec.verb_info("bigjs:v").is_none(), "[{}] nothing registered", b.name);
        let at = format!("function invoke(i){{ return 1; }} //{}", "x".repeat(256 * 1024 - 100));
        let (s, body) = upload(&st, "verb=okjs:v&lang=text/javascript&wall_ms=30000", "text/javascript", at.into_bytes()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] control just under the cap: {body}", b.name);
    }
}

/// An unknown kind value deploys as an action today.
#[tokio::test]
async fn write_rules_char_unknown_kind_is_an_action() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (s, body) = upload(&st, "verb=kindy:v&kind=bogus", WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        assert_eq!(serde_json::from_str::<Value>(&body).expect("json")["kind"], "action", "[{}] {body}", b.name);
        assert_eq!(st.exec.verb_info("kindy:v").expect("deployed").kind.as_str(), "action", "[{}]", b.name);
    }
}

/// A deploy's accepted values land in the record as written.
#[tokio::test]
async fn write_rules_char_deploy_accepted_values_are_recorded() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (s, body) = upload(&st, "verb=rec:v&produces=text/html&calls=a%2F%2Fx:p,/b/:q&description=hello&compose=deny&object=deny&event=deny", WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        let info = st.exec.verb_info("rec:v").expect("deployed");
        assert_eq!(info.produces.as_deref(), Some("text/html"), "[{}]", b.name);
        assert_eq!(info.description.as_deref(), Some("hello"), "[{}]", b.name);
        assert_eq!(info.allowed_calls, vec!["a/x:p".to_string(), "b:q".to_string()], "[{}] entries are stored in the canonical spelling", b.name);
        assert!(!info.granted_compose && !info.granted_data && !info.granted_event, "[{}] every deny is recorded", b.name);
    }
}

/// A script verb is granted llm only where the host offers llm-connector.
#[tokio::test]
async fn write_rules_char_script_llm_needs_the_connector() {
    let runner = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if !runner.exists() {
        assert!(std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"), "RESTACT_REQUIRE_JS=1 but js-runner unavailable");
        eprintln!("  (skip) js-runner unavailable");
        return;
    }
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, runner.to_str());
        let (s, body) = upload(&st, "verb=js:act&kind=action&lang=text/javascript&wall_ms=30000", "text/javascript", b"function invoke(i){ return 1; }".to_vec()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        assert!(!st.exec.verb_info("js:act").expect("deployed").granted_llm, "[{}] no connector, no llm grant", b.name);
    }
}

// =========================================================================
// PUT /v1/<obj>
// =========================================================================

#[tokio::test]
async fn write_rules_char_put_refusals() {
    let deep = format!("{}1{}", "[".repeat(65), "]".repeat(65));
    let ok_depth = format!("{}1{}", "[".repeat(63), "]".repeat(63));
    let cases: Vec<(Row, String, String)> = vec![
        (row("duplicate key", 400, "invalid-input", ""), "dup".into(), r#"{"a":1,"a":2}"#.into()),
        (row("reserved $ name", 400, "invalid-input", "$foo"), "dollar".into(), r#"{"$foo":1}"#.into()),
        (row("$policy unknown member", 400, "invalid-input", ""), "polmember".into(), r#"{"$policy":"{\"read\":[\"public\"],\"bogus\":1}"}"#.into()),
        (row("$policy bad shape", 400, "invalid-input", ""), "polshape".into(), r#"{"$policy":"not json"}"#.into()),
        (row("$policy unknown matcher", 400, "invalid-input", ""), "polmatch".into(), r#"{"$policy":"{\"read\":[\"zzz:x\"]}"}"#.into()),
        (row("NUL in a value", 400, "invalid-input", ""), "nul".into(), r#"{"a":"x\u0000y"}"#.into()),
        (row("NUL in a key", 400, "invalid-input", ""), "nulkey".into(), r#"{"a\u0000":1}"#.into()),
        (row("RawValue key", 400, "invalid-input", ""), "raw".into(), r#"{"$serde_json::private::RawValue":1}"#.into()),
        (row("integer past 2^53", 400, "invalid-input", ""), "big".into(), r#"{"n":9007199254740993}"#.into()),
        (row("integer below -2^53", 400, "invalid-input", ""), "small".into(), r#"{"n":-9007199254740993}"#.into()),
        (row("depth 65", 400, "invalid-input", ""), "deep".into(), format!(r#"{{"a":{deep}}}"#)),
        (row("body not an object", 400, "invalid-input", ""), "scalar".into(), r#""text""#.into()),
        (row("body a top-level null", 400, "invalid-input", ""), "nullbody".into(), "null".into()),
    ];
    let mut misses = Vec::new();
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        for (r, name, body) in &cases {
            let uri = format!("/v1/{t}/{name}");
            let got = put(&st, &uri, body.as_bytes()).await;
            check(b.name, r, &got, &mut misses);
        }
        for (what, name, body) in [
            ("depth 64", "okdepth", format!(r#"{{"a":{ok_depth}}}"#)),
            ("2^53-1", "okint", r#"{"n":9007199254740991,"m":-9007199254740991}"#.to_string()),
            ("a plain object", "okplain", r#"{"a":"x"}"#.to_string()),
        ] {
            let (s, body) = put(&st, &format!("/v1/{t}/{name}"), body.as_bytes()).await;
            assert_eq!(s, StatusCode::CREATED, "[{}] control {what}: {body}", b.name);
        }
        let _ = get_json(&st, &format!("/v1/{t}/okplain")).await;
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[tokio::test]
async fn write_rules_char_put_paths() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let body = br#"{"a":"x"}"#;
        let (s, over) = put(&st, &format!("/v1/{t}/{}", "z".repeat(1025)), body).await;
        assert_eq!((s, code_of(&over).as_str()), (StatusCode::BAD_REQUEST, "invalid-input"), "[{}] {over}", b.name);
        assert!(over.contains("longer than 1024 bytes") && over.len() < 600, "[{}] names the cap, does not echo the path: {over}", b.name);
        let (s, at) = put(&st, &format!("/v1/{}", "z".repeat(1024)), body).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] control at exactly 1024 bytes: {at}", b.name);

        let (s, at_sign) = put(&st, &format!("/v1/{t}/@x"), body).await;
        assert_eq!((s, code_of(&at_sign).as_str()), (StatusCode::BAD_REQUEST, "invalid-input"), "[{}] {at_sign}", b.name);
        assert!(at_sign.contains("reserved '@' namespace"), "[{}] {at_sign}", b.name);

        // A colon makes the segment a verb route, so the write is a verb-management request, not an object write.
        let (s, colon) = put(&st, &format!("/v1/{t}/a:b"), body).await;
        assert_eq!((s, code_of(&colon).as_str()), (StatusCode::NOT_FOUND, "not-found"), "[{}] {colon}", b.name);
        assert!(absent(&st, &format!("/v1/{t}/a")).await, "[{}] no object a was created", b.name);

        // A control character in a path is accepted today and the object reads back.
        let uri = format!("/v1/{t}/ctl%01x");
        assert_eq!(put(&st, &uri, body).await.0, StatusCode::CREATED, "[{}] control character in a path", b.name);
        assert_eq!(get_json(&st, &uri).await["a"], "x", "[{}]", b.name);
    }
}

/// An ownership marker in a body is refused (even on create), and null removes a member.
#[tokio::test]
async fn write_rules_char_put_owner_and_null() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let u = format!("/v1/{t}/own");
        for (what, body) in [
            ("create naming the caller as owner", r#"{"a":1,"$owner":"alice"}"#),
            ("create naming another owner", r#"{"a":1,"$owner":"bob"}"#),
        ] {
            let (s, body) = put(&st, &u, body.as_bytes()).await;
            assert_eq!((s, code_of(&body).as_str()), (StatusCode::FORBIDDEN, "forbidden"), "[{}] {what}: {body}", b.name);
            assert!(body.contains("ownership is fixed"), "[{}] {what}: {body}", b.name);
            assert!(absent(&st, &u).await, "[{}] {what}: nothing stored", b.name);
        }
        assert_eq!(put(&st, &u, br#"{"a":1}"#).await.0, StatusCode::CREATED, "[{}] control", b.name);
        let (s, out) = put(&st, &u, br#"{"a":2,"$owner":"alice"}"#).await;
        assert_eq!((s, out.as_str()), (StatusCode::NO_CONTENT, ""), "[{}] restating the stored owner on a replace is accepted", b.name);
        let (s, out) = put(&st, &u, br#"{"a":3,"$owner":"bob"}"#).await;
        assert!(s == StatusCode::FORBIDDEN && out.contains("ownership is fixed"), "[{}] a changed owner: {s} {out}", b.name);
        assert_eq!(get_json(&st, &u).await["a"], 2, "[{}] the refused write left the value", b.name);

        let rm = format!("/v1/{t}/rm");
        assert_eq!(put(&st, &rm, br#"{"a":1,"b":2}"#).await.0, StatusCode::CREATED, "[{}]", b.name);
        let (s, out) = put(&st, &rm, br#"{"a":1,"b":null}"#).await;
        assert_eq!((s, out.as_str()), (StatusCode::NO_CONTENT, ""), "[{}] null removes", b.name);
        let stored = get_json(&st, &rm).await;
        assert!(stored["a"] == 1 && stored.get("b").is_none(), "[{}] b removed: {stored}", b.name);
    }
}

/// On a secrets mount the host owns version; a value is mediated and never read back.
#[tokio::test]
async fn write_rules_char_put_secrets_mount() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let m = format!("/v1/ws/{}/secrets/key", tag());
        for body in [r#"{"version":2}"#, r#"{"value":"s","version":1}"#] {
            let (s, out) = put(&st, &m, body.as_bytes()).await;
            assert_eq!((s, code_of(&out).as_str()), (StatusCode::BAD_REQUEST, "invalid-input"), "[{}] {out}", b.name);
            assert!(out.contains("'version' is mediation-owned"), "[{}] {out}", b.name);
        }
        assert!(absent(&st, &m).await, "[{}] the refused writes created no slot", b.name);
        let (s, out) = put(&st, &m, br#"{"value":"s3cret"}"#).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {out}", b.name);
        let stored = get_json(&st, &m).await;
        assert!(!stored.to_string().contains("s3cret"), "[{}] the value is mediated, never stored in the object: {stored}", b.name);
        assert_eq!(stored["version"], "2", "[{}] version comes from the backend: {stored}", b.name);
    }
}
