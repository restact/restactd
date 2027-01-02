//! Characterisation of today's refusals and outcomes on the two write doors a seed bundle shares
//! with a tenant: POST /act/modules and the data-plane PUT (ADR-0193 D15, one set of validators).
//! Each row pins the status, the restact_code and a detail fragment (or the stored record for a clamp),
//! so moving the checks into a shared module cannot change an answer.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::ancestry_guard_tests::{state, tag, Cfg};
use crate::tests::grants_tests::{backends, backends_own_db, token};
use crate::tests::test_support::put_secret;
use crate::wasm_exec::secret_records::record_key;

async fn send(st: &Arc<AppState>, req: Request<Body>) -> (StatusCode, String) {
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn upload(st: &Arc<AppState>, query: &str, ctype: &str, body: Vec<u8>) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?{query}"))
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
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::empty())
        .expect("request");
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
        misses.push(format!(
            "[{backend}] {}: want {} {} ~{:?}; got {} {} {shown}",
            r.label, r.want_status, r.want_code, r.detail, got.0, code
        ));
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
// POST /act/modules
// =========================================================================

/// Each request is refused before any deploy side effect.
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
        (
            row("route without a verb part (root scope)", 403, "forbidden", "root scope"),
            "verb=nocolon&kind=action".into(),
        ),
        (row("route with an empty segment", 400, "invalid-input", ""), "verb=a//b:v&kind=action".into()),
        (row("route with a dot segment", 400, "invalid-input", ""), "verb=a/./b:v&kind=action".into()),
        (
            row("route over RESTACT_MAX_ROUTE_BYTES", 400, "invalid-input", "64"),
            format!("verb={long_route}&kind=action"),
        ),
        (row("object part over 1024 bytes", 400, "invalid-input", "1024"), format!("verb={long_object}&kind=action")),
        (
            row("calls over 256 entries", 400, "invalid-input", "calls exceeds 256 entries"),
            format!("verb=ok:v&kind=action&calls={}", calls_param(&many_calls)),
        ),
        (
            row("calls entry over the cap", 400, "invalid-input", "calls entry exceeds 64 bytes"),
            format!("verb=ok:v&kind=action&calls={}", long_entry),
        ),
        (
            row("produces invalid header value", 400, "invalid-input", "not a valid media type"),
            "verb=ok:v&kind=action&produces=text%2Fplain%3Bx%3D%01".into(),
        ),
        (
            row("produces a list", 400, "invalid-input", "exactly one"),
            format!("verb=ok:v&kind=action&produces={}", enc("text/html,image/svg+xml")),
        ),
        (
            row("produces non-ASCII", 400, "invalid-input", "exactly one"),
            format!("verb=ok:v&kind=action&produces={}", enc("text/é")),
        ),
        (
            row("produces over 256 bytes", 400, "invalid-input", "produces exceeds 256 bytes"),
            format!("verb=ok:v&kind=action&produces={}", enc(&long_produces)),
        ),
        (
            row("mem_mb overflow", 400, "invalid-input", "overflow"),
            "verb=ok:v&kind=action&mem_mb=20000000000000000".into(),
        ),
        (
            row("description over its bound", 400, "invalid-input", "1024"),
            format!("verb=ok:v&kind=action&description={long_desc}"),
        ),
        (
            row("compose grant not allow/deny", 400, "invalid-input", "compose must be"),
            "verb=ok:v&kind=action&compose=maybe".into(),
        ),
        (
            row("object grant not allow/deny", 400, "invalid-input", "object must be"),
            "verb=ok:v&kind=action&object=yes".into(),
        ),
        (
            row("event grant not allow/deny", 400, "invalid-input", "event must be"),
            "verb=ok:v&kind=action&event=1".into(),
        ),
        (row("llm grant not allow/deny", 400, "invalid-input", "llm must be"), "verb=ok:v&kind=action&llm=on".into()),
        (
            row("exec neither public nor owner", 400, "invalid-input", "exec must be"),
            "verb=ok:v&kind=action&exec=everyone".into(),
        ),
        (row("unknown parameter", 400, "invalid-input", "bogus"), "verb=ok:v&kind=action&bogus=1".into()),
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
        let (s, body) = upload(&st, "verb=ok:v&kind=action", WASM, component()).await;
        assert_eq!(
            s,
            StatusCode::CREATED,
            "[{}] control: the same module deploys with valid parameters: {body}",
            b.name
        );
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

/// Over a ceiling the value is clamped, not refused; the record carries the clamped value.
async fn write_rules_char_deploy_clamps_the_limits() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (s, body) = upload(
            &st,
            "verb=clamp:v&kind=action&fuel=999999999999999&mem_mb=999999&wall_ms=999999999",
            WASM,
            component(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        let info = st.exec.verb_info("clamp:v").expect("deployed");
        assert_eq!(info.limits.fuel, 100_000_000_000, "[{}] fuel clamped", b.name);
        assert_eq!(info.limits.memory_bytes, 536_870_912, "[{}] memory clamped to 512 MiB", b.name);
        assert_eq!(info.limits.wall_clock_ms, 30_000, "[{}] wall clamped to 30 s", b.name);
    }
}

fn runner() -> Option<std::path::PathBuf> {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    p.exists().then_some(p)
}

/// A module over 10 MiB is refused and nothing is registered; a script over 256 KiB likewise.
async fn write_rules_char_deploy_size_caps() {
    let r = runner();
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, r.as_ref().and_then(|p| p.to_str()));
        let (s, body) = upload(&st, "verb=big:v&kind=action", WASM, vec![0u8; 10 * 1024 * 1024 + 1]).await;
        assert_eq!(
            (s, code_of(&body).as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, "payload-too-large"),
            "[{}] {body}",
            b.name
        );
        assert!(body.contains("limit is 10485760"), "[{}] {body}", b.name);
        assert!(st.exec.verb_info("big:v").is_none(), "[{}] nothing registered", b.name);
        if r.is_none() {
            assert!(
                std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
                "RESTACT_REQUIRE_JS=1 but js-runner unavailable"
            );
            eprintln!("  (skip) js-runner unavailable: script cap not characterised");
            continue;
        }
        let script = "x".repeat(256 * 1024 + 1);
        let (s, body) =
            upload(&st, "verb=bigjs:v&kind=action&lang=text/javascript", "text/javascript", script.into_bytes()).await;
        assert_eq!(
            (s, code_of(&body).as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid-source"),
            "[{}] {body}",
            b.name
        );
        assert!(body.contains("limit for text/javascript is 262144"), "[{}] {body}", b.name);
        assert!(st.exec.verb_info("bigjs:v").is_none(), "[{}] nothing registered", b.name);
        let at = format!("function invoke(i){{ return 1; }} //{}", "x".repeat(256 * 1024 - 100));
        let (s, body) = upload(
            &st,
            "verb=okjs:v&kind=action&lang=text/javascript&wall_ms=30000",
            "text/javascript",
            at.into_bytes(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "[{}] control just under the cap: {body}", b.name);
    }
}

/// A kind that is neither `function` nor `action` is refused: nothing is stored at a new route, and a verb
/// already there keeps its record.
async fn write_rules_char_unknown_kind_is_refused() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (fresh, held, plain) = (tag(), tag(), tag());
        let stored = |route: &str| {
            let records = b.store.deployments().expect("records");
            records.into_iter().find(|r| r.route == route).map(|r| serde_json::to_value(r).expect("json"))
        };
        for kind in ["functoin", "Function", ""] {
            let (s, body) = upload(&st, &format!("verb={fresh}:v&kind={kind}"), WASM, component()).await;
            assert_eq!((s, code_of(&body).as_str()), (StatusCode::BAD_REQUEST, "invalid-input"), "[{}] {body}", b.name);
            assert!(st.exec.verb_info(&format!("{fresh}:v")).is_none(), "[{}] {kind:?} is registered", b.name);
            assert_eq!(stored(&format!("{fresh}:v")), None, "[{}] {kind:?} is stored", b.name);
        }

        let (s, body) = upload(&st, &format!("verb={held}:v&kind=function"), WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        let before = stored(&format!("{held}:v"));
        assert!(before.is_some(), "[{}] control: the function is stored", b.name);
        let (s, body) = upload(&st, &format!("verb={held}:v&kind=functoin"), WASM, component()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "[{}] a redeploy: {body}", b.name);
        assert_eq!(stored(&format!("{held}:v")), before, "[{}] the refused redeploy changed the record", b.name);

        let (s, body) = upload(&st, &format!("verb={plain}:v&kind=action"), WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        assert_eq!(st.exec.verb_info(&format!("{plain}:v")).expect("deployed").kind.as_str(), "action", "[{}]", b.name);
    }
}

/// A deploy's accepted values land in the record as written.
async fn write_rules_char_deploy_accepted_values_are_recorded() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (s, body) = upload(&st, "verb=rec:v&kind=action&produces=text/html&calls=a%2F%2Fx:p,/b/:q,demo:one,demo:two,a%2Cb:x&description=hello&compose=deny&object=deny&event=deny", WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        let info = st.exec.verb_info("rec:v").expect("deployed");
        assert_eq!(info.produces.as_deref(), Some("text/html"), "[{}]", b.name);
        assert_eq!(info.description.as_deref(), Some("hello"), "[{}]", b.name);
        assert_eq!(
            info.allowed_calls,
            ["a,b:x", "a/x:p", "b:q", "demo:one", "demo:two"].map(String::from).to_vec(),
            "[{}] entries are stored in the canonical spelling",
            b.name
        );
        assert!(
            !info.granted_compose && !info.granted_data && !info.granted_event,
            "[{}] every deny is recorded",
            b.name
        );
        // The '/:' spelling of one colon is not a second one.
        let (s, body) = upload(&st, "verb=alias/:x&kind=action", WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        assert!(st.exec.verb_info("alias:x").is_some(), "[{}] alias/:x deploys as alias:x", b.name);
    }
}

/// A script verb is granted llm only where the host offers llm-connector.
async fn write_rules_char_script_llm_needs_the_connector() {
    let runner = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if !runner.exists() {
        assert!(
            std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
            "RESTACT_REQUIRE_JS=1 but js-runner unavailable"
        );
        eprintln!("  (skip) js-runner unavailable");
        return;
    }
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, runner.to_str());
        let (s, body) = upload(
            &st,
            "verb=js:act&kind=action&lang=text/javascript&wall_ms=30000",
            "text/javascript",
            b"function invoke(i){ return 1; }".to_vec(),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        assert!(!st.exec.verb_info("js:act").expect("deployed").granted_llm, "[{}] no connector, no llm grant", b.name);
    }
}

// =========================================================================
// PUT /act/<obj>
// =========================================================================

async fn write_rules_char_put_refusals() {
    let deep = format!("{}1{}", "[".repeat(65), "]".repeat(65));
    let ok_depth = format!("{}1{}", "[".repeat(63), "]".repeat(63));
    let cases: Vec<(Row, String, String)> = vec![
        (row("duplicate key", 400, "invalid-input", ""), "dup".into(), r#"{"a":1,"a":2}"#.into()),
        (row("reserved $ name", 400, "invalid-input", "$foo"), "dollar".into(), r#"{"$foo":1}"#.into()),
        (
            row("$policy unknown member", 400, "invalid-input", ""),
            "polmember".into(),
            r#"{"$policy":"{\"read\":[\"public\"],\"bogus\":1}"}"#.into(),
        ),
        (row("$policy bad shape", 400, "invalid-input", ""), "polshape".into(), r#"{"$policy":"not json"}"#.into()),
        (
            row("$policy unknown matcher", 400, "invalid-input", ""),
            "polmatch".into(),
            r#"{"$policy":"{\"read\":[\"zzz:x\"]}"}"#.into(),
        ),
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
            let uri = format!("/act/{t}/{name}");
            let got = put(&st, &uri, body.as_bytes()).await;
            check(b.name, r, &got, &mut misses);
        }
        for (what, name, body) in [
            ("depth 64", "okdepth", format!(r#"{{"a":{ok_depth}}}"#)),
            ("2^53-1", "okint", r#"{"n":9007199254740991,"m":-9007199254740991}"#.to_string()),
            ("a plain object", "okplain", r#"{"a":"x"}"#.to_string()),
        ] {
            let (s, body) = put(&st, &format!("/act/{t}/{name}"), body.as_bytes()).await;
            assert_eq!(s, StatusCode::CREATED, "[{}] control {what}: {body}", b.name);
        }
        assert_eq!(
            get_json(&st, &format!("/act/{t}/okplain")).await["a"],
            "x",
            "[{}] the accepted plain object reads back",
            b.name
        );
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

async fn write_rules_char_put_paths() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let body = br#"{"a":"x"}"#;
        let (s, over) = put(&st, &format!("/act/{t}/{}", "z".repeat(1025)), body).await;
        assert_eq!((s, code_of(&over).as_str()), (StatusCode::BAD_REQUEST, "invalid-input"), "[{}] {over}", b.name);
        assert!(
            over.contains("longer than 1024 bytes") && over.len() < 600,
            "[{}] names the cap, does not echo the path: {over}",
            b.name
        );
        let (s, at) = put(&st, &format!("/act/{t:z<1024}"), body).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] control at exactly 1024 bytes: {at}", b.name);

        let (s, at_sign) = put(&st, &format!("/act/{t}/@x"), body).await;
        assert_eq!(
            (s, code_of(&at_sign).as_str()),
            (StatusCode::BAD_REQUEST, "invalid-input"),
            "[{}] {at_sign}",
            b.name
        );
        assert!(at_sign.contains("reserved '@' namespace"), "[{}] {at_sign}", b.name);

        // A colon makes the segment a verb route, so the write is a verb-management request, not an object write.
        let (s, colon) = put(&st, &format!("/act/{t}/a:b"), body).await;
        assert_eq!((s, code_of(&colon).as_str()), (StatusCode::NOT_FOUND, "not-found"), "[{}] {colon}", b.name);
        assert!(absent(&st, &format!("/act/{t}/a")).await, "[{}] no object a was created", b.name);

        // ADR-0234: a new path holds no control character.
        let uri = format!("/act/{t}/ctl%01x");
        let (s, ctl) = put(&st, &uri, body).await;
        assert_eq!((s, code_of(&ctl).as_str()), (StatusCode::BAD_REQUEST, "invalid-input"), "[{}] {ctl}", b.name);
        assert!(absent(&st, &uri).await, "[{}] nothing was created", b.name);
    }
}

/// An ownership marker in a body is refused (even on create), and null removes a member.
async fn write_rules_char_put_owner_and_null() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let u = format!("/act/{t}/own");
        for (what, body) in [
            ("create naming the caller as owner", r#"{"a":1,"$owner":"alice"}"#),
            ("create naming another owner", r#"{"a":1,"$owner":"bob"}"#),
        ] {
            let (s, body) = put(&st, &u, body.as_bytes()).await;
            assert_eq!(
                (s, code_of(&body).as_str()),
                (StatusCode::FORBIDDEN, "forbidden"),
                "[{}] {what}: {body}",
                b.name
            );
            assert!(body.contains("ownership is fixed"), "[{}] {what}: {body}", b.name);
            assert!(absent(&st, &u).await, "[{}] {what}: nothing stored", b.name);
        }
        assert_eq!(put(&st, &u, br#"{"a":1}"#).await.0, StatusCode::CREATED, "[{}] control", b.name);
        let (s, out) = put(&st, &u, br#"{"a":2,"$owner":"alice"}"#).await;
        assert_eq!(
            (s, out.as_str()),
            (StatusCode::NO_CONTENT, ""),
            "[{}] restating the stored owner on a replace is accepted",
            b.name
        );
        let (s, out) = put(&st, &u, br#"{"a":3,"$owner":"bob"}"#).await;
        assert!(
            s == StatusCode::FORBIDDEN && out.contains("ownership is fixed"),
            "[{}] a changed owner: {s} {out}",
            b.name
        );
        assert_eq!(get_json(&st, &u).await["a"], 2, "[{}] the refused write left the value", b.name);

        let rm = format!("/act/{t}/rm");
        assert_eq!(put(&st, &rm, br#"{"a":1,"b":2}"#).await.0, StatusCode::CREATED, "[{}]", b.name);
        let (s, out) = put(&st, &rm, br#"{"a":1,"b":null}"#).await;
        assert_eq!((s, out.as_str()), (StatusCode::NO_CONTENT, ""), "[{}] null removes", b.name);
        let stored = get_json(&st, &rm).await;
        assert!(stored["a"] == 1 && stored.get("b").is_none(), "[{}] b removed: {stored}", b.name);
    }
}

/// The server sets a secret's version; a value goes to the backend and is never read back.
async fn write_rules_char_put_secret() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let name = format!("ws/{}/key", tag());
        let m = format!("/secrets/{name}");
        for body in [r#"{"version":2}"#, r#"{"value":"s","version":1}"#] {
            let (s, out) = put(&st, &m, body.as_bytes()).await;
            assert_eq!((s, code_of(&out).as_str()), (StatusCode::BAD_REQUEST, "invalid-input"), "[{}]", b.name);
            assert!(out.contains("'version' is set by the server and cannot be written"), "[{}]", b.name);
        }
        assert!(absent(&st, &m).await, "[{}] the refused writes created no secret", b.name);
        let (s, out) = put_secret(&st, Some(&token("alice")), &name, "s3cret").await;
        assert!(s.is_success(), "[{}] a value alone is stored", b.name);
        let read = get_json(&st, &m).await;
        let stored = b.store.get_attrs(&record_key(&name)).expect("record");
        assert!(!stored.is_empty(), "[{}] the record is stored", b.name);
        assert!(!out.contains("s3cret"), "[{}] the answer holds the value", b.name);
        assert!(!read.to_string().contains("s3cret"), "[{}] a read holds the value", b.name);
        assert!(!format!("{stored:?}").contains("s3cret"), "[{}] the record holds the value", b.name);
        assert!(read["version"].as_str().is_some_and(|v| !v.is_empty()), "[{}] {read}", b.name);
    }
}

// =========================================================================
// Exact answers for the moved checks, and which refusal wins
// =========================================================================

fn field(body: &str, name: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get(name).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

/// The whole detail and the restact_verb, so a reworded message or a swapped instance is red.
fn check_exact(
    backend: &str,
    label: &str,
    got: &(StatusCode, String),
    want: (u16, &str, &str, &str),
    misses: &mut Vec<String>,
) {
    let (status, code, detail, verb) = want;
    let ok = got.0.as_u16() == status
        && field(&got.1, "restact_code") == code
        && field(&got.1, "detail") == detail
        && field(&got.1, "restact_verb") == verb;
    if !ok {
        let shown: String = got.1.chars().take(300).collect();
        misses
            .push(format!("[{backend}] {label}: want {status} {code} {detail:?} verb {verb:?}; got {} {shown}", got.0));
    }
}

/// A deploy row: its label, the query, the body, and the answer (status, code, detail, restact_verb).
type DeployCase = (&'static str, String, Vec<u8>, Want);
type Want = (u16, &'static str, String, &'static str);

/// Each deploy refusal by its full detail, and, where a request breaks two rules, the one that answers.
async fn write_rules_char_deploy_exact_and_precedence() {
    let canonical =
        "the object path must be canonical: no empty, '.', '..' or '@' segment, no ':' and no leading or trailing '/'";
    let entry = |e: &str| {
        format!(
            "calls entry '{e}' names no route a verb can have: an entry is '<object path>:<verb>', the path without a \
             ':' or a '.', '..' or '@' segment and at most 1024 bytes, the verb camelCase ([a-z][a-zA-Z0-9]*); \
             entries are separated by a ',' that is not percent-encoded"
        )
    };
    let long_route = format!("{}:v", "r".repeat(70));
    let many: String = (0..257).map(|i| format!("c{i}:x")).collect::<Vec<_>>().join(",");
    let long_entry = format!("{}:x", "e".repeat(70));
    let long_produces = enc(&format!("text/{}", "p".repeat(260)));
    let big = vec![0u8; 10 * 1024 * 1024 + 1];
    let cases: Vec<DeployCase> = vec![
        (
            "empty segment",
            "verb=a//b:v&kind=action".into(),
            component(),
            (400, "invalid-input", canonical.into(), ":v"),
        ),
        ("'@' segment", "verb=a/@b:v&kind=action".into(), component(), (400, "invalid-input", canonical.into(), ":v")),
        (
            "'..' segment",
            "verb=a/../b:v&kind=action".into(),
            component(),
            (400, "invalid-input", canonical.into(), ":v"),
        ),
        ("second colon", "verb=a:b:c&kind=action".into(), component(), (400, "invalid-input", canonical.into(), ":c")),
        (
            "second colon, the '/:' spelling",
            "verb=a:b/:c&kind=action".into(),
            component(),
            (400, "invalid-input", canonical.into(), ":c"),
        ),
        (
            "second colon under an {id} route",
            "verb=x/a:b/{id}:c&kind=action".into(),
            component(),
            (400, "invalid-input", canonical.into(), ":c"),
        ),
        (
            "a calls entry with a second colon",
            "verb=ok:v&kind=action&calls=a:b:c".into(),
            component(),
            (400, "invalid-input", entry("a:b:c"), ":v"),
        ),
        (
            "a calls list encoded as a whole",
            "verb=ok:v&kind=action&calls=demo:one%2Cdemo:two".into(),
            component(),
            (400, "invalid-input", entry("demo:one,demo:two"), ":v"),
        ),
        (
            "canonical before the route bound",
            format!("verb=a//{long_route}&kind=action"),
            component(),
            (400, "invalid-input", canonical.into(), ":v"),
        ),
        (
            "route bound",
            format!("verb={long_route}&kind=action"),
            component(),
            (400, "invalid-input", "route exceeds 64 bytes (got 72)".into(), ":v"),
        ),
        (
            "route bound before calls",
            format!("verb={long_route}&kind=action&calls=https://h/x:y"),
            component(),
            (400, "invalid-input", "route exceeds 64 bytes (got 72)".into(), ":v"),
        ),
        (
            "a URI-scheme calls entry",
            "verb=ok:v&kind=action&calls=https://h/x:y".into(),
            component(),
            (
                400,
                "invalid-input",
                "calls entry 'https://h/x:y' begins with a URI scheme; a calls entry names a route on this host".into(),
                ":v",
            ),
        ),
        (
            "the URI scheme before the entry count",
            format!("verb=ok:v&kind=action&calls={many},https://h/x:y"),
            component(),
            (
                400,
                "invalid-input",
                "calls entry 'https://h/x:y' begins with a URI scheme; a calls entry names a route on this host".into(),
                ":v",
            ),
        ),
        (
            "an entry over the bound before the count",
            format!("verb=ok:v&kind=action&calls={many},{long_entry}"),
            component(),
            (400, "invalid-input", "calls entry exceeds 64 bytes (got 72)".into(), ":v"),
        ),
        (
            "the entry count",
            format!("verb=ok:v&kind=action&calls={many}"),
            component(),
            (400, "invalid-input", "calls exceeds 256 entries (got 257)".into(), ":v"),
        ),
        (
            "calls before produces",
            format!("verb=ok:v&kind=action&calls={many}&produces={long_produces}"),
            component(),
            (400, "invalid-input", "calls exceeds 256 entries (got 257)".into(), ":v"),
        ),
        (
            "produces length before the module cap",
            format!("verb=ok:v&kind=action&produces={long_produces}"),
            big.clone(),
            (400, "invalid-input", "produces exceeds 256 bytes (got 265)".into(), ":v"),
        ),
        (
            "the module cap before mem_mb",
            "verb=ok:v&kind=action&mem_mb=20000000000000000".into(),
            big.clone(),
            (413, "payload-too-large", "module is 10485761 bytes; limit is 10485760".into(), ":v"),
        ),
        (
            "mem_mb before exec",
            "verb=ok:v&kind=action&mem_mb=20000000000000000&exec=everyone".into(),
            component(),
            (400, "invalid-input", "mem_mb=20000000000000000 overflows the byte count".into(), ":v"),
        ),
        (
            "exec before the grants",
            "verb=ok:v&kind=action&exec=everyone&compose=maybe".into(),
            component(),
            (400, "invalid-input", "exec must be 'public' or 'owner' (got 'everyone')".into(), ":v"),
        ),
        (
            "compose before object",
            "verb=ok:v&kind=action&object=yes&compose=maybe".into(),
            component(),
            (400, "invalid-input", "compose must be 'allow' or 'deny' (got 'maybe')".into(), ":v"),
        ),
        (
            "event before llm",
            "verb=ok:v&kind=action&llm=on&event=1".into(),
            component(),
            (400, "invalid-input", "event must be 'allow' or 'deny' (got '1')".into(), ":v"),
        ),
        (
            "the grants before the produces media type",
            format!("verb=ok:v&kind=action&llm=on&produces={}", enc("a,b")),
            component(),
            (400, "invalid-input", "llm must be 'allow' or 'deny' (got 'on')".into(), ":v"),
        ),
        (
            "produces not a header value",
            "verb=ok:v&kind=action&produces=text%2Fplain%3Bx%3D%01".into(),
            component(),
            (400, "invalid-input", "produces is not a valid media type".into(), ":v"),
        ),
        (
            "the produces media type before the description",
            format!(
                "verb=ok:v&kind=action&produces={}&description={}",
                enc("text/html,image/svg+xml"),
                "d".repeat(1025)
            ),
            component(),
            (
                400,
                "invalid-input",
                "produces must be exactly one ASCII media type (type/subtype with optional parameters; no comma list)"
                    .into(),
                ":v",
            ),
        ),
        (
            "the description bound",
            format!("verb=ok:v&kind=action&description={}", "d".repeat(1025)),
            component(),
            (400, "invalid-input", "description exceeds 1024 bytes (got 1025)".into(), ":v"),
        ),
    ];
    let mut misses = Vec::new();
    for b in backends_own_db().await {
        let st = with_max_route_bytes(state(b.store.clone(), Cfg::INHERIT, None), 64);
        for (label, q, body, (s, c, d, v)) in &cases {
            let got = upload(&st, q, WASM, body.clone()).await;
            check_exact(b.name, label, &got, (*s, c, d, v), &mut misses);
            for route in ["ok:v", "a:b:c", "a:b/:c", "x/a:b/{id}:c"] {
                // Taken out again, so one accepted row does not fail the rows after it.
                if st.exec.verb_info(route).is_some() {
                    misses.push(format!("[{}] {label}: a refused deploy registered {route}", b.name));
                    let _ = st.exec.remove(route);
                }
            }
        }
        // The object part is capped whatever the route bound, and that refusal names no route.
        let wide = with_max_route_bytes(state(b.store.clone(), Cfg::INHERIT, None), 4096);
        let got = upload(&wide, &format!("verb={}:v&kind=action", "o".repeat(1025)), WASM, component()).await;
        check_exact(
            b.name,
            "object part over 1024 bytes",
            &got,
            (400, "invalid-input", "object path is longer than 1024 bytes", ""),
            &mut misses,
        );
        let q = |n: usize| format!("verb=long:v&kind=action&calls={}:v", "o".repeat(n));
        let (s, body) = upload(&wide, &q(1025), WASM, component()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "[{}] a calls entry whose object part is over the cap: {body}", b.name);
        assert!(body.contains("names no route a verb can have"), "[{}] {body}", b.name);
        let (s, body) = upload(&wide, &q(1024), WASM, component()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] a calls entry whose object part is at the cap: {body}", b.name);
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

fn obj_probe() -> Option<Vec<u8>> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm");
    let wasm = std::fs::read(path).ok();
    if wasm.is_none() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
    }
    wasm
}

async fn call(st: &Arc<AppState>, route: &str, input: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/{route}"))
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(input.to_string()))
        .expect("request");
    send(st, req).await
}

/// A route with a second colon that is already stored still loads, and a caller that declared it still composes it.
async fn write_rules_char_stored_second_colon_route_still_composes() {
    let Some(probe) = obj_probe() else { return };
    for b in backends_own_db().await {
        let first = state(b.store.clone(), Cfg::INHERIT, None);
        let mut opts = crate::tests::wasi_wall_tests::wait_opts();
        opts.limits.wall_clock_ms = 30_000;
        opts.policy = crate::policy::Policy::default_for("alice");
        opts.grant_data = true;
        first.exec.deploy("a:b:c", &probe, opts.clone()).expect("store a:b:c past the deploy checks");
        opts.grant_compose = true;
        opts.allowed_calls = ["a:b:c".to_string()].into_iter().collect();
        first.exec.deploy("colon/caller:run", &probe, opts).expect("store the caller");
        drop(first);

        let again = state(b.store.clone(), Cfg::INHERIT, None);
        assert!(again.exec.verb_info("a:b:c").is_some(), "[{}] the stored route did not load", b.name);
        let (s, body) = call(&again, "colon/caller:run", "call a:b:c get k").await;
        assert_eq!((s, body.as_str()), (StatusCode::OK, "<none>"), "[{}]", b.name);

        // The stored `calls` entry does not block a management write on the verb that holds it.
        let policy = br#"{"read":"owner","execute":"owner","write":"owner"}"#;
        let (s, body) = put(&again, "/act/colon/caller:run/policy", policy).await;
        assert!(s.is_success(), "[{}] {s} {body}", b.name);
        let (s, body) = call(&again, "colon/caller:run", "call a:b:c get k").await;
        assert_eq!((s, body.as_str()), (StatusCode::OK, "<none>"), "[{}] after the policy write", b.name);
    }
}

/// The rule is about routes: a verb still stores an object whose name holds ':'.
async fn write_rules_char_set_at_stores_a_name_with_a_colon() {
    let Some(probe) = obj_probe() else { return };
    for b in backends_own_db().await {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let query = "verb=colonw/{id}:run&kind=action&object=allow&wall_ms=30000";
        let (s, body) = upload(&st, query, WASM, probe.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {body}", b.name);
        let (s, body) = put(&st, "/act/colonw/home", br#"{"a":"1"}"#).await;
        assert!(s.is_success(), "[{}] {s} {body}", b.name);
        let (s, body) = call(&st, "colonw/home:run", "multi\nsetat colonw/x:y k v\ngetat colonw/x:y k").await;
        assert_eq!((s, body.as_str()), (StatusCode::OK, "ok\nv"), "[{}]", b.name);
        let (s, body) = call(&st, "colonw/home:run", "getat colonw/x:y k").await;
        assert_eq!((s, body.as_str()), (StatusCode::OK, "v"), "[{}] in a later call", b.name);
    }
}

/// Each member refusal by its full detail. The '$policy' rows send an object, so each reaches its own branch
/// (a string-valued '$policy' is a bad shape, whatever it holds).
async fn write_rules_char_put_members_exact() {
    let shape =
        "'$policy' must be an object with read/write/delete arrays of subject tokens and an optional publish list: ";
    let deep = format!("{}1{}", "[".repeat(65), "]".repeat(65));
    let cases: Vec<(&str, String, &str, bool)> = vec![
        (
            "$policy unknown member",
            r#"{"$policy":{"read":["public"],"bogus":1}}"#.into(),
            "'$policy' has an unknown member 'bogus'; the members are read, list, write, delete, create, publish and inherit",
            false,
        ),
        (
            "$policy unknown member, escaped",
            r#"{"$policy":{"read":["public"],"b\u0001x":1}}"#.into(),
            "'$policy' has an unknown member 'b\\u{1}x'; the members are read, list, write, delete, create, publish and inherit",
            false,
        ),
        ("$policy member of the wrong type", r#"{"$policy":{"read":"public"}}"#.into(), shape, true),
        ("$policy a string", r#"{"$policy":"{\"read\":[\"zzz:x\"]}"}"#.into(), shape, true),
        (
            "$policy unknown matcher",
            r#"{"$policy":{"read":["zzz:x"]}}"#.into(),
            "'$policy' list 'read' holds an unrecognized subject matcher, or one without its name (use public/owner/sub:/role:/group:/scope:/claim:/prop:)",
            false,
        ),
        ("$owner empty", r#"{"$owner":""}"#.into(), "'$owner' must be a non-empty subject string", false),
        ("$owner blank", r#"{"$owner":"  "}"#.into(), "'$owner' must be a non-empty subject string", false),
        ("$owner not a string", r#"{"$owner":5}"#.into(), "'$owner' must be a non-empty subject string", false),
        ("a reserved $ member", r#"{"$foo":1}"#.into(), "'$foo' is in a reserved namespace and cannot be set", false),
        ("a reserved @ member", r#"{"@x":1}"#.into(), "'@x' is in a reserved namespace and cannot be set", false),
        ("integer past 2^53", r#"{"n":9007199254740993}"#.into(), "property 'n': integer outside +-(2^53-1)", false),
        ("depth 65", format!(r#"{{"a":{deep}}}"#), "property 'a': a property value nests deeper than 64 levels", false),
        // Members are judged in name order, so the reserved name answers.
        (
            "two bad members",
            r#"{"n":9007199254740993,"$foo":1}"#.into(),
            "'$foo' is in a reserved namespace and cannot be set",
            false,
        ),
        (
            "$owner before a later bad value",
            r#"{"$owner":"","n":9007199254740993}"#.into(),
            "'$owner' must be a non-empty subject string",
            false,
        ),
    ];
    let mut misses = Vec::new();
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        for (i, (label, body, detail, prefix)) in cases.iter().enumerate() {
            let uri = format!("/act/{t}/m{i}");
            let got = put(&st, &uri, body.as_bytes()).await;
            let d = field(&got.1, "detail");
            let ok = got.0 == StatusCode::BAD_REQUEST
                && field(&got.1, "restact_code") == "invalid-input"
                && field(&got.1, "restact_verb").is_empty()
                && if *prefix { d.starts_with(detail) } else { d == *detail };
            if !ok {
                misses
                    .push(format!("[{}] {label}: want 400 invalid-input {detail:?}; got {} {}", b.name, got.0, got.1));
            }
            assert!(absent(&st, &uri).await, "[{}] {label}: nothing stored", b.name);
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

/// The strict-JSON refusals that run before the member checks, by their detail.
async fn write_rules_char_put_strict_json_details() {
    let cases: [(&str, &str, &str); 5] = [
        ("duplicate key", r#"{"a":1,"a":2}"#, "duplicate member name \"a\""),
        ("duplicate key, nested", r#"{"p":{"b":1,"b":2}}"#, "duplicate member name \"b\""),
        (
            "RawValue key",
            r#"{"$serde_json::private::RawValue":1}"#,
            "reserved member name \"$serde_json::private::RawValue\"",
        ),
        ("NUL in a value", r#"{"a":"x\u0000y"}"#, "U+0000 is not allowed in a string or member name"),
        ("NUL in a key", r#"{"a\u0000":1}"#, "U+0000 is not allowed in a string or member name"),
    ];
    let mut misses = Vec::new();
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        for (i, (label, body, frag)) in cases.iter().enumerate() {
            let uri = format!("/act/{t}/j{i}");
            let got = put(&st, &uri, body.as_bytes()).await;
            let d = field(&got.1, "detail");
            if !(got.0 == StatusCode::BAD_REQUEST
                && field(&got.1, "restact_code") == "invalid-input"
                && d.contains(frag))
            {
                misses.push(format!("[{}] {label}: want 400 invalid-input ~{frag:?}; got {} {}", b.name, got.0, got.1));
            }
            assert!(absent(&st, &uri).await, "[{}] {label}: nothing stored", b.name);
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

/// A valid '$policy' is stored and read back, and a null '$policy' removes it.
async fn write_rules_char_put_policy_set_and_null() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let u = format!("/act/{t}/pol");
        let (s, out) = put(&st, &u, br#"{"a":1,"$policy":{"read":["public","sub:bob"]}}"#).await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {out}", b.name);
        let meta = get_json(&st, &format!("{u}?meta=policy")).await;
        assert!(meta.to_string().contains("sub:bob"), "[{}] the stored policy reads back: {meta}", b.name);
        let (s, out) = put(&st, &u, br#"{"a":1,"$policy":null}"#).await;
        assert_eq!((s, out.as_str()), (StatusCode::NO_CONTENT, ""), "[{}] a null $policy is accepted", b.name);
        let meta = get_json(&st, &format!("{u}?meta=policy")).await;
        assert!(!meta.to_string().contains("sub:bob"), "[{}] a null $policy removes it: {meta}", b.name);
    }
}

/// Every data-plane method refuses an unaddressable path alike, and so does ?meta; the detail names no path.
async fn write_rules_char_path_refusals_on_every_method() {
    let reserved = "object path is empty or uses the reserved '@' namespace";
    let cap = "object path is longer than 1024 bytes";
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let over = format!("/act/{t}/{}", "z".repeat(1025));
        let at = format!("/act/{t}/@x");
        for (uri, detail) in [(over.as_str(), cap), (at.as_str(), reserved)] {
            for (method, suffix) in [("GET", ""), ("DELETE", ""), ("GET", "?meta=policy")] {
                let req = Request::builder()
                    .method(method)
                    .uri(format!("{uri}{suffix}"))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
                    .body(Body::empty())
                    .expect("request");
                let got = send(&st, req).await;
                let ok = got.0 == StatusCode::BAD_REQUEST
                    && field(&got.1, "restact_code") == "invalid-input"
                    && field(&got.1, "detail") == detail;
                assert!(ok, "[{}] {method} {suffix} on {}...: {} {}", b.name, &uri[..uri.len().min(40)], got.0, got.1);
            }
        }
    }
}

#[test]
fn write_rules_char_deploy_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        write_rules_char_deploy_refusals,
        write_rules_char_deploy_clamps_the_limits,
        write_rules_char_deploy_size_caps,
        write_rules_char_unknown_kind_is_refused,
        write_rules_char_deploy_accepted_values_are_recorded,
        write_rules_char_script_llm_needs_the_connector,
        write_rules_char_deploy_exact_and_precedence,
        write_rules_char_stored_second_colon_route_still_composes,
        write_rules_char_set_at_stores_a_name_with_a_colon,
    );
}

#[test]
fn write_rules_char_put_core_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        write_rules_char_put_refusals,
        write_rules_char_put_paths,
        write_rules_char_put_owner_and_null,
        write_rules_char_put_secret,
    );
}

#[tokio::test]
async fn write_rules_char_put_exact_json_policy_and_methods() {
    crate::tests::test_support::run_async_cases!(
        write_rules_char_put_members_exact,
        write_rules_char_put_strict_json_details,
        write_rules_char_put_policy_set_and_null,
        write_rules_char_path_refusals_on_every_method,
    );
}
