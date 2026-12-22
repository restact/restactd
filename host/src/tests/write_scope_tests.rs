//! ADR-0187: the invocation write scope's edge. The parser (RFC 9651 subset) and the member rules, the segment-boundary
//! match, the gate that refuses a malformed or misplaced field before anything runs, the echo and its Vary, and the
//! request's own data-plane write: refused from the path alone, with no store read at the target.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::server::dispatch::{act_shape, ActShape};
use crate::store::Store;
use crate::tests::ancestry_guard_tests::{state, tag, Cfg};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token};
use crate::write_scope::{parse_headers, Parsed, WriteScope, FIELD, MAX_MEMBERS};

// ---- the parser ---------------------------------------------------------------------------------

fn echo_of(v: &str) -> String {
    WriteScope::parse_value(v)
        .unwrap_or_else(|e| panic!("{v:?} should parse: {e}"))
        .echo
        .to_str()
        .expect("ascii")
        .to_string()
}

fn bad(v: &str) {
    assert!(WriteScope::parse_value(v).is_err(), "{v:?} must be refused");
}

fn a_list_of_strings_parses_and_echoes_as_received() {
    assert_eq!(echo_of(r#""a""#), r#""a""#);
    assert_eq!(echo_of(r#""ws/1", "ws/2""#), r#""ws/1", "ws/2""#);
    // OWS around the members and the separator is accepted; the echo is canonical.
    assert_eq!(echo_of("  \"a\" ,\t\"b/c\"\t"), r#""a", "b/c""#);
    assert_eq!(echo_of(r#""a","b""#), r#""a", "b""#);
    // Order is kept and nothing is de-duplicated.
    assert_eq!(echo_of(r#""b", "a", "b""#), r#""b", "a", "b""#);
    // A member is echoed as written, not as decoded.
    assert_eq!(echo_of(r#""ws%2F1""#), r#""ws%2F1""#);
    let sixteen = (0..16).map(|i| format!("\"m{i}\"")).collect::<Vec<_>>().join(", ");
    assert_eq!(echo_of(&sixteen), sixteen);
}

fn the_token_none_is_the_only_bare_item() {
    for v in ["none", " none", "none ", "none\t", "  none \t"] {
        let ws = WriteScope::parse_value(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
        assert_eq!(ws.echo, "none");
        assert!(!ws.contains("a"));
        assert!(!ws.contains("a/b"));
    }
}

fn everything_else_is_refused() {
    for v in [
        "",
        " ",
        "\t",
        "\tnone",
        "\t\"a\"",
        r#""a" "b""#,
        "ws400",
        "None",
        "NONE",
        r#"none, "a""#,
        r#""a", none"#,
        r#""a";x=1"#,
        "none;x=1",
        r#"("a" "b")"#,
        r#""a","#,
        r#","a""#,
        r#""a",,"b""#,
        r#""a", ,"b""#,
        r#""unterminated"#,
        "none none",
        "1",
        "?1",
        "?0",
        "1.5",
        ":YQ==:",
        "@1",
        "%\"x\"",
        r#""a"x"#,
        r#""a";"#,
        r#""a";x"#,
        r#""a";x=?1"#,
        r#""a" ; x=1"#,
        r#"("a")"#,
        r#""a", ("b")"#,
        "tok",
        "*",
        r#"a""#,
        // An escape other than the two RFC 9651 defines, a control byte, a byte past printable ASCII.
        r#""a\q""#,
        "\"a\u{1}b\"",
        "\"a\u{7f}b\"",
        "\"\u{e9}\"",
    ] {
        bad(v);
    }
}

fn seventeen_members_are_refused_sixteen_are_not() {
    let n = |k: usize| (0..k).map(|i| format!("\"m{i}\"")).collect::<Vec<_>>().join(", ");
    assert!(WriteScope::parse_value(&n(MAX_MEMBERS)).is_ok());
    assert!(WriteScope::parse_value(&n(MAX_MEMBERS + 1)).is_err());
    assert!(WriteScope::parse_value(&n(200)).is_err());
}

fn a_member_is_a_concrete_object_path_as_written_after_act() {
    for ok in ["ws", "ws/1", "a.b/c", "x@y", "a~b", "a,b", "a;b", "ws%2F1", "ws/%7E", "...", "a/.../b"] {
        assert!(WriteScope::parse_value(&format!("\"{ok}\"")).is_ok(), "{ok:?} names an object");
    }
    let long_ok = "a".repeat(1024);
    assert!(WriteScope::parse_value(&format!("\"{long_ok}\"")).is_ok());
    for no in [
        "",
        "//ws",
        "%2Fws",
        "/",
        "ws/",
        "ws//x",
        "ws/../x",
        "ws/./x",
        "ws/..",
        "ws/%2e%2e/x",
        "ws/%2E/x",
        "ws/%00",
        "ws/{id}",
        "ws/%7Bid%7D",
        "ws/*",
        "ws%2A",
        "ws/t:act",
        "ws%3Aact",
        ":act",
        "ws t",
        "ws\\\"",
        "@h/x",
        "ws/@x",
        "ws/%40x",
        "%ff",
        "ws/%c3",
        "{",
        "}",
        "a?b",
        "a#b",
        "a|b",
        "a[b]",
        "a<b>",
        "a^b",
        "a`b",
    ] {
        let value = format!("\"{no}\"");
        match WriteScope::parse_value(&value) {
            Err(_) => {}
            Ok(_) => panic!("{no:?} must not be a member"),
        }
    }
    let too_long = "a".repeat(1025);
    assert!(WriteScope::parse_value(&format!("\"{too_long}\"")).is_err());
}

fn contains_matches_on_a_segment_boundary() {
    let ws = WriteScope::parse_value(r#""ws/1", "other""#).unwrap();
    for yes in ["ws/1", "ws/1/a", "ws/1/a/b", "other", "other/x"] {
        assert!(ws.contains(yes), "{yes}");
    }
    for no in ["ws/10", "ws/1-private", "ws", "ws/", "ws/2", "others", "oth", "x/ws/1", ""] {
        assert!(!ws.contains(no), "{no}");
    }
    // A member is compared decoded, as the path extractor decodes the request path.
    let enc = WriteScope::parse_value(r#""ws%2F1""#).unwrap();
    assert!(enc.contains("ws/1") && enc.contains("ws/1/a") && !enc.contains("ws/10"));
    assert!(!WriteScope::parse_value("none").unwrap().contains("ws/1"));
}

fn headers(lines: &[&str]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for l in lines {
        h.append(FIELD, HeaderValue::from_str(l).expect("header value"));
    }
    h
}

fn field_lines_are_combined_before_parsing() {
    assert!(matches!(parse_headers(&HeaderMap::new()), Parsed::Absent));
    let Parsed::Valid(ws) = parse_headers(&headers(&[r#""a""#, r#""b/c""#])) else { panic!("two lines are one list") };
    assert_eq!(ws.echo, r#""a", "b/c""#);
    assert!(ws.contains("b/c/d") && ws.contains("a"));
    for lines in [
        vec![""],
        vec![r#""a""#, ""],
        vec!["none", r#""a""#],
        vec![r#""a""#, "none"],
        vec!["none", "none"],
        vec![r#""a";x=1"#],
    ] {
        assert!(matches!(parse_headers(&headers(&lines)), Parsed::Malformed(_)), "{lines:?}");
    }
    // Seventeen members spread over lines are still seventeen.
    let lines: Vec<String> = (0..17).map(|i| format!("\"m{i}\"")).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    assert!(matches!(parse_headers(&headers(&refs)), Parsed::Malformed(_)));
    let mut h = HeaderMap::new();
    h.append(FIELD, HeaderValue::from_bytes(b"\"\xe9\"").expect("opaque bytes are a legal header value"));
    assert!(matches!(parse_headers(&h), Parsed::Malformed(_)), "a value that is not visible ASCII");
}

fn the_dispatcher_and_the_scope_check_classify_a_tail_alike() {
    for (tail, want) in [
        ("o/1", ActShape::Data),
        ("o", ActShape::Data),
        ("o/1:act", ActShape::Invoke),
        ("o/{id}:act", ActShape::Invoke),
        ("o/1/:act", ActShape::Invoke),
        ("o/1:act/props", ActShape::Property),
        ("o/1:act/policy", ActShape::Property),
        ("o/1:act/code/x", ActShape::Property),
        ("o/1/:act/props", ActShape::Property),
        ("o:a:b", ActShape::Property),
        ("o:a:b/props", ActShape::Property),
    ] {
        assert_eq!(act_shape(tail), want, "{tail}");
    }
}

// ---- the layers ---------------------------------------------------------------------------------

struct Out {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Out {
    fn echo(&self) -> Vec<String> {
        self.headers.get_all(FIELD).iter().map(|v| v.to_str().unwrap_or("").to_string()).collect()
    }
    fn vary(&self) -> String {
        self.headers
            .get_all(header::VARY)
            .iter()
            .map(|v| v.to_str().unwrap_or(""))
            .collect::<Vec<_>>()
            .join(", ")
            .to_ascii_lowercase()
    }
    fn code(&self) -> String {
        serde_json::from_str::<Value>(&self.text)
            .ok()
            .and_then(|v| v["restact_code"].as_str().map(String::from))
            .unwrap_or_default()
    }
}

async fn send(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    scope: Option<&str>,
    body: Option<&str>,
) -> Out {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(s) = scope {
        b = b.header(FIELD, s);
    }
    let body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = crate::grants::test_router(st).oneshot(b.body(body).expect("request")).await.expect("response");
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.expect("body");
    Out { status: parts.status, headers: parts.headers, text: String::from_utf8_lossy(&bytes).to_string() }
}

fn refused_400(o: &Out, what: &str) {
    assert_eq!(o.status, StatusCode::BAD_REQUEST, "{what}: {}", o.text);
    assert_eq!(o.code(), "invalid-input", "{what}: {}", o.text);
    assert!(o.echo().is_empty(), "{what}: the 400 carries the field");
}

fn forbidden(o: &Out, what: &str) {
    assert_eq!(o.status, StatusCode::FORBIDDEN, "{what}: {}", o.text);
    assert_eq!(o.code(), "forbidden", "{what}: {}", o.text);
}

async fn a_route_that_does_not_read_the_field_refuses_it() {
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::INHERIT, None);
    let tok = token("alice");
    let scope = r#""ws""#;
    for (method, uri) in [
        ("GET", "/act"),
        ("POST", "/act/modules"),
        ("GET", "/operations"),
        ("GET", "/operations/abc"),
        ("GET", "/act/schedules"),
        ("POST", "/act/subscriptions"),
        ("POST", "/act/tokens/sub"),
        ("GET", "/act/tokens/grants"),
        ("GET", "/.well-known/restact"),
        ("GET", "/openapi.json"),
        ("GET", "/healthz"),
        ("GET", "/no-such-route"),
        ("POST", "/admin/reset"),
    ] {
        // A valid and a malformed value are both refused: the route has no rule for the field at all.
        for v in [scope, "garbage"] {
            let o = send(&st, method, uri, Some(&tok), Some(v), None).await;
            refused_400(&o, &format!("{method} {uri} with {v}"));
        }
        // Control: with no field the route answers as it did, whatever that is (never this 400).
        let c = send(&st, method, uri, Some(&tok), None, None).await;
        assert!(!c.text.contains("does not take Restact-Write-Scope"), "{method} {uri} control: {}", c.text);
    }
}

async fn a_verb_property_route_refuses_the_field_for_every_method() {
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::INHERIT, None);
    let tok = token("alice");
    let t = tag();
    for (method, suffix) in [
        ("GET", "props"),
        ("GET", "policy"),
        ("GET", "code"),
        ("PUT", "policy"),
        ("DELETE", "props"),
        ("OPTIONS", "props"),
        ("POST", "rollback"),
    ] {
        let o =
            send(&st, method, &format!("/act/{t}/{{id}}:act/{suffix}"), Some(&tok), Some(r#""x""#), Some("{}")).await;
        refused_400(&o, &format!("{method} :act/{suffix}"));
        // The alias spelling is the same route.
        let o =
            send(&st, method, &format!("/act/{t}/{{id}}/:act/{suffix}"), Some(&tok), Some(r#""x""#), Some("{}")).await;
        refused_400(&o, &format!("{method} /:act/{suffix}"));
    }
    // Control: with no field the same request is not this refusal.
    let c = send(&st, "GET", &format!("/act/{t}/{{id}}:act/props"), Some(&tok), None, None).await;
    assert_ne!(c.status, StatusCode::BAD_REQUEST, "{}", c.text);
}

async fn a_malformed_field_on_a_reading_route_is_a_400_that_runs_nothing() {
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::INHERIT, None);
    let tok = token("alice");
    let t = tag();
    let many = (0..17).map(|i| format!("\"{t}/m{i}\"")).collect::<Vec<_>>().join(", ");
    for v in [
        "",
        "bare",
        r#""a" "b""#,
        r#"none, "a""#,
        r#""a";x=1"#,
        r#""//lead""#,
        r#""x:act""#,
        r#""x/{id}""#,
        r#""x/../y""#,
        r#""""#,
        many.as_str(),
    ] {
        for (method, uri, body) in [
            ("PUT", format!("/act/{t}/o"), Some(r#"{"k":"v"}"#)),
            ("DELETE", format!("/act/{t}/o"), None),
            ("GET", format!("/act/{t}/o"), None),
            ("POST", format!("/act/{t}:act"), Some("{}")),
            ("GET", format!("/act/{t}:fn"), None),
        ] {
            let o = send(&st, method, &uri, Some(&tok), Some(v), body).await;
            refused_400(&o, &format!("{method} {uri} with {v:?}"));
            // The refusal comes before authentication.
            let o = send(&st, method, &uri, None, Some(v), body).await;
            refused_400(&o, &format!("anonymous {method} {uri} with {v:?}"));
        }
    }
    let g = send(&st, "GET", &format!("/act/{t}/o"), Some(&tok), None, None).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND, "nothing was created: {}", g.text);
}

async fn an_applied_scope_is_echoed_on_every_answer_but_the_400() {
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::INHERIT, None);
    let tok = token("alice");
    let t = tag();
    let scope = format!("\"{t}/own\", \"{t}/other\"");
    let json = Some(r#"{"k":"1"}"#);
    let put = send(&st, "PUT", &format!("/act/{t}/own"), Some(&tok), Some(&scope), json).await;
    assert!(put.status.is_success(), "{}", put.text);
    assert_eq!(put.echo(), vec![scope.clone()], "a PUT");
    // A 200, a 404, a 403 refusal, a 401, an unknown verb and an OPTIONS all echo.
    let get = send(&st, "GET", &format!("/act/{t}/own"), Some(&tok), Some(&scope), None).await;
    assert_eq!((get.status, get.echo()), (StatusCode::OK, vec![scope.clone()]));
    let miss = send(&st, "GET", &format!("/act/{t}/never"), Some(&tok), Some(&scope), None).await;
    assert_eq!((miss.status, miss.echo()), (StatusCode::NOT_FOUND, vec![scope.clone()]));
    let out = send(&st, "PUT", &format!("/act/{t}/elsewhere"), Some(&tok), Some(&scope), json).await;
    forbidden(&out, "a PUT outside");
    assert_eq!(out.echo(), vec![scope.clone()], "the 403");
    let anon = send(&st, "PUT", &format!("/act/{t}/own"), None, Some(&scope), json).await;
    assert_eq!(
        (anon.status, anon.echo()),
        (StatusCode::UNAUTHORIZED, vec![scope.clone()]),
        "an anonymous write under auth"
    );
    let verb = send(&st, "POST", &format!("/act/{t}/own:nov"), Some(&tok), Some(&scope), Some("x")).await;
    assert_eq!(verb.echo(), vec![scope.clone()], "an invocation of a verb that is not deployed: {}", verb.text);
    let opts = send(&st, "OPTIONS", &format!("/act/{t}/own"), Some(&tok), Some(&scope), None).await;
    assert_eq!(opts.echo(), vec![scope.clone()], "an OPTIONS");
    // None is echoed as the token.
    let none = send(&st, "GET", &format!("/act/{t}/own"), Some(&tok), Some("none"), None).await;
    assert_eq!(none.echo(), vec!["none".to_string()]);
    // No field, no echo, and no Vary for it.
    let plain = send(&st, "GET", &format!("/act/{t}/own"), Some(&tok), None, None).await;
    assert!(plain.echo().is_empty());
    assert!(!plain.vary().contains(FIELD), "{}", plain.vary());
}

async fn a_cacheable_read_that_carries_the_field_varies_on_it() {
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::INHERIT, None);
    let tok = token("alice");
    let t = tag();
    let scope = format!("\"{t}/o\"");
    send(&st, "PUT", &format!("/act/{t}/o"), Some(&tok), None, Some(r#"{"k":"1"}"#)).await;
    for method in ["GET", "HEAD"] {
        let o = send(&st, method, &format!("/act/{t}/o"), Some(&tok), Some(&scope), None).await;
        assert!(o.vary().contains(FIELD), "{method}: {}", o.vary());
        assert_eq!(o.echo(), vec![scope.clone()], "{method}");
        // The field is listed once, and the members the response already listed stay.
        assert_eq!(o.vary().matches(FIELD).count(), 1, "{method}: {}", o.vary());
    }
    // A conditional read that answers 304 still varies.
    let first = send(&st, "GET", &format!("/act/{t}/o"), Some(&tok), None, None).await;
    let etag = first
        .headers
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .expect("a stored object has an ETag");
    {
        let req = Request::builder()
            .method("GET")
            .uri(format!("/act/{t}/o"))
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(FIELD, scope.as_str())
            .header(header::IF_NONE_MATCH, etag)
            .body(Body::empty())
            .expect("request");
        let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        let vary: Vec<_> = resp.headers().get_all(header::VARY).iter().filter_map(|v| v.to_str().ok()).collect();
        assert!(vary.iter().any(|v| v.to_ascii_lowercase().contains(FIELD)), "{vary:?}");
        assert!(resp.headers().contains_key(FIELD));
    }
    // A write does not take a Vary; a response that said no-store takes none.
    let put = send(&st, "PUT", &format!("/act/{t}/o"), Some(&tok), Some(&scope), Some(r#"{"k":"2"}"#)).await;
    assert!(!put.vary().contains(FIELD), "{}", put.vary());
}

fn vary_keeps_what_is_listed_and_defers_to_a_star_or_no_store() {
    use crate::write_scope::{echo_layer, gate_layer, RequestWriteScope};
    async fn answer(vary: Vec<&'static str>, cache: Option<&'static str>) -> HeaderMap {
        // A stand-in reading route on the real route pattern, behind the real gate and echo layers.
        let app = axum::Router::new()
            .route(
                "/act/{*path}",
                axum::routing::get(move |axum::Extension(ws): axum::Extension<RequestWriteScope>| async move {
                    ws.applied();
                    let mut r = axum::response::Response::new(Body::empty());
                    for v in vary {
                        r.headers_mut().append(header::VARY, HeaderValue::from_static(v));
                    }
                    if let Some(c) = cache {
                        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(c));
                    }
                    r
                }),
            )
            .layer(axum::middleware::from_fn(gate_layer))
            .layer(axum::middleware::from_fn(echo_layer));
        let req = Request::builder().uri("/act/x").header(FIELD, "none").body(Body::empty()).expect("request");
        app.oneshot(req).await.expect("response").headers().clone()
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let vary = |h: &HeaderMap| {
        h.get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(", ")
            .to_ascii_lowercase()
    };
    let h = rt.block_on(answer(vec!["Authorization"], None));
    assert_eq!(vary(&h), "authorization, restact-write-scope");
    let h = rt.block_on(answer(vec!["Authorization, Restact-Write-Scope"], None));
    assert_eq!(vary(&h), "authorization, restact-write-scope");
    let h = rt.block_on(answer(vec!["*"], None));
    assert_eq!(vary(&h), "*");
    let h = rt.block_on(answer(vec!["Origin"], Some("private, no-store")));
    assert_eq!(vary(&h), "origin");
    assert!(h.contains_key(FIELD), "no-store still echoes");
}

fn the_cors_layer_lists_the_field_both_ways() {
    let layer = crate::cors_layer(
        &crate::origin_guard::CorsOrigins::parse(Some("http://localhost:8090")),
        None,
        crate::auth::TrustedHeaders::default(),
        None,
        &crate::tests::cors_registry_tests::every_token(),
        &Default::default(),
    )
    .expect("CORS on");
    let app = axum::Router::new().route("/act", axum::routing::get(|| async { "ok" })).layer(layer);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let (simple, preflight) = rt.block_on(async {
        let simple = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/act")
                    .header(header::ORIGIN, "http://localhost:8090")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        let preflight = app
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/act")
                    .header(header::ORIGIN, "http://localhost:8090")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, FIELD)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        (simple, preflight)
    });
    let list = |r: &axum::response::Response, h| {
        r.headers().get(h).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase()
    };
    assert!(list(&simple, header::ACCESS_CONTROL_EXPOSE_HEADERS).contains(FIELD), "{:?}", simple.headers());
    assert!(list(&preflight, header::ACCESS_CONTROL_ALLOW_HEADERS).contains(FIELD), "{:?}", preflight.headers());
}

// ---- the request's own write --------------------------------------------------------------------

fn seed(st: &Arc<AppState>, path: &str, owner: &str, policy: Option<&str>) {
    let mut m = std::collections::BTreeMap::new();
    m.insert("k".to_string(), Value::from("orig".to_string()));
    m.insert("$owner".to_string(), Value::from(owner.to_string()));
    if let Some(p) = policy {
        m.insert("$policy".to_string(), Value::from(p.to_string()));
    }
    st.store.put_attrs(path, &m).expect("seed");
}

fn stored_k(st: &Arc<AppState>, path: &str) -> Option<String> {
    use crate::store::AttrsExt;
    st.store.get_attrs(path).expect("attrs").str_of("k").map(String::from)
}

const PRIVATE: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

async fn an_own_write_outside_the_scope_is_refused_whatever_is_at_the_target() {
    for b in backends() {
        let n = b.name;
        let faulty = FaultStore::new(b.store.clone());
        let st = state(faulty.clone() as Arc<dyn Store>, Cfg::INHERIT, None);
        let t = tag();
        let tok = token("alice");
        let scope = format!("\"{t}-elsewhere/x\"");
        seed(&st, &format!("{t}/mine"), "alice", None);
        seed(&st, &format!("{t}/theirs"), "bob", Some(PRIVATE));
        // A third target that exists but whose read faults: a store read there would surface as an error, not a 403.
        seed(&st, &format!("{t}/faulty"), "alice", None);
        faulty.fail_get_attrs(&format!("{t}/faulty"));
        let before = faulty.get_attrs_log().len();
        let mut bodies: Vec<(String, String)> = Vec::new();
        for target in ["mine", "theirs", "never", "faulty"] {
            let path = format!("{t}/{target}");
            for (method, body) in [("PUT", Some(r#"{"k":"new"}"#)), ("DELETE", None), ("PATCH", Some(r#"{"k":"new"}"#))]
            {
                let o = send(&st, method, &format!("/act/{path}"), Some(&tok), Some(&scope), body).await;
                forbidden(&o, &format!("[{n}] {method} {target}"));
                assert_eq!(o.echo(), vec![scope.clone()], "[{n}] {method} {target}");
                bodies.push((method.to_string(), o.text.replace(&path, "<t>")));
            }
        }
        for method in ["PUT", "DELETE", "PATCH"] {
            let same: Vec<_> = bodies.iter().filter(|(m, _)| m == method).map(|(_, b)| b).collect();
            assert!(same.windows(2).all(|w| w[0] == w[1]), "[{n}] {method}: the refusal differs by target: {same:?}");
        }
        let reads: Vec<_> =
            faulty.get_attrs_log().into_iter().skip(before).filter(|p| p.starts_with(&format!("{t}/"))).collect();
        assert!(reads.is_empty(), "[{n}] a refused own write read stored state at the target: {reads:?}");
        // Control: the log does record a read at a target when a request is let through.
        let mark = faulty.get_attrs_log().len();
        let ok = send(&st, "GET", &format!("/act/{t}/mine"), Some(&tok), None, None).await;
        assert_eq!(ok.status, StatusCode::OK, "[{n}] {}", ok.text);
        assert!(
            faulty.get_attrs_log().into_iter().skip(mark).any(|p| p == format!("{t}/mine")),
            "[{n}] the read log is blind"
        );
        assert_eq!(stored_k(&st, &format!("{t}/mine")).as_deref(), Some("orig"), "[{n}]");
        assert_eq!(stored_k(&st, &format!("{t}/theirs")).as_deref(), Some("orig"), "[{n}]");
        assert!(
            st.store.get_attrs(&format!("{t}/never")).expect("attrs").is_empty(),
            "[{n}] a refused PUT created an object"
        );
    }
}

async fn an_own_write_inside_the_scope_behaves_as_it_does_with_none() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let tok = token("alice");
        let scope = format!("\"{t}/1\"");
        let put = send(&st, "PUT", &format!("/act/{t}/1"), Some(&tok), Some(&scope), Some(r#"{"k":"in"}"#)).await;
        assert!(put.status.is_success(), "[{n}] {}", put.text);
        assert_eq!(stored_k(&st, &format!("{t}/1")).as_deref(), Some("in"));
        let child = send(&st, "PUT", &format!("/act/{t}/1/c"), Some(&tok), Some(&scope), Some(r#"{"k":"in"}"#)).await;
        assert!(child.status.is_success(), "[{n}] a descendant: {}", child.text);
        // The boundary is a segment: 10 is not under 1.
        let sibling = send(&st, "PUT", &format!("/act/{t}/10"), Some(&tok), Some(&scope), Some(r#"{"k":"x"}"#)).await;
        forbidden(&sibling, &format!("[{n}] a sibling that shares the member's characters"));
        // PATCH with no accessor is the same 405 inside the scope as with no scope.
        let plain = send(&st, "PATCH", &format!("/act/{t}/1"), Some(&tok), None, Some("{}")).await;
        let scoped = send(&st, "PATCH", &format!("/act/{t}/1"), Some(&tok), Some(&scope), Some("{}")).await;
        assert_eq!(scoped.status, plain.status, "[{n}] PATCH inside the scope: {}", scoped.text);
        let del = send(&st, "DELETE", &format!("/act/{t}/1"), Some(&tok), Some(&scope), None).await;
        assert!(del.status.is_success(), "[{n}] {}", del.text);
        assert!(st.store.get_attrs(&format!("{t}/1")).expect("attrs").is_empty(), "[{n}] the permitted DELETE");
    }
}

async fn none_refuses_every_own_write_and_admits_a_read() {
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::INHERIT, None);
    let t = tag();
    let tok = token("alice");
    seed(&st, &format!("{t}/own"), "alice", None);
    for (method, body) in [("PUT", Some(r#"{"k":"new"}"#)), ("DELETE", None), ("PATCH", Some("{}"))] {
        let o = send(&st, method, &format!("/act/{t}/own"), Some(&tok), Some("none"), body).await;
        forbidden(&o, method);
        assert_eq!(o.echo(), vec!["none".to_string()]);
    }
    assert_eq!(stored_k(&st, &format!("{t}/own")).as_deref(), Some("orig"));
    let get = send(&st, "GET", &format!("/act/{t}/own"), Some(&tok), Some("none"), None).await;
    assert_eq!(get.status, StatusCode::OK, "{}", get.text);
}

async fn the_scope_does_not_replace_authentication_or_the_policy_gate() {
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::INHERIT, None);
    let t = tag();
    let alice = token("alice");
    let bob = token("bob");
    seed(&st, &format!("{t}/theirs"), "bob", Some(PRIVATE));
    // Inside the scope the existing gates still answer: another principal's private object stays refused or hidden.
    let scope = format!("\"{t}/theirs\"");
    let o = send(&st, "PUT", &format!("/act/{t}/theirs"), Some(&alice), Some(&scope), Some(r#"{"k":"x"}"#)).await;
    assert!(o.status == StatusCode::FORBIDDEN || o.status == StatusCode::NOT_FOUND, "{}: {}", o.status, o.text);
    assert_eq!(stored_k(&st, &format!("{t}/theirs")).as_deref(), Some("orig"));
    // The owner inside the scope still writes.
    let ok = send(&st, "PUT", &format!("/act/{t}/theirs"), Some(&bob), Some(&scope), Some(r#"{"k":"x"}"#)).await;
    assert!(ok.status.is_success(), "{}", ok.text);
    // An anonymous write is the M3 401, not the scope's 403, even outside the scope.
    let anon = send(&st, "PUT", &format!("/act/{t}/theirs"), None, Some(r#""elsewhere""#), Some(r#"{"k":"x"}"#)).await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "{}", anon.text);
}

async fn the_facet_route_passes_the_field_through_the_gate() {
    // /mcp decides per message (ADR-0187), so the gate neither refuses nor applies the field there; a malformed value is the
    // facet's to judge. Stand-in routes on the facet's real paths, behind the real gate.
    use crate::write_scope::{gate_layer, RequestWriteScope};
    let app = axum::Router::new()
        .route(
            "/mcp",
            axum::routing::post(|ext: Option<axum::Extension<RequestWriteScope>>| async move {
                format!("reached applied={}", ext.is_some())
            }),
        )
        .route("/mcp/sub", axum::routing::post(|| async { "reached" }))
        .layer(axum::middleware::from_fn(gate_layer));
    for uri in ["/mcp", "/mcp/sub"] {
        for v in ["none", r#""a""#, "bare"] {
            let req = Request::builder().method("POST").uri(uri).header(FIELD, v).body(Body::empty()).expect("request");
            let resp = app.clone().oneshot(req).await.expect("response");
            assert_eq!(resp.status(), StatusCode::OK, "{uri} with {v:?} reaches the facet");
            if uri == "/mcp" {
                let body = axum::body::to_bytes(resp.into_body(), 1024).await.expect("body");
                assert_eq!(&body[..], b"reached applied=false", "the gate applies nothing on the facet route");
            }
        }
    }
}

/// The probe listener has no `/act` route, so the field is refused there as on any other route, and an ordinary probe
/// is unchanged.
async fn the_probe_router_refuses_the_field_and_answers_a_plain_probe() {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let app = crate::server::router::build_probe_router(st, std::time::Duration::from_secs(5));
    for v in ["none", r#""a""#] {
        let req = Request::builder().uri("/healthz").header(FIELD, v).body(Body::empty()).expect("request");
        let resp = app.clone().oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "/healthz with {v:?}");
    }
    let req = Request::builder().uri("/healthz").body(Body::empty()).expect("request");
    assert_eq!(app.oneshot(req).await.expect("response").status(), StatusCode::OK);
}

#[test]
fn write_scope_parsing_matching_vary_and_cors_cases() {
    crate::tests::test_support::run_cases!(
        a_list_of_strings_parses_and_echoes_as_received,
        the_token_none_is_the_only_bare_item,
        everything_else_is_refused,
        seventeen_members_are_refused_sixteen_are_not,
        a_member_is_a_concrete_object_path_as_written_after_act,
        contains_matches_on_a_segment_boundary,
        field_lines_are_combined_before_parsing,
        the_dispatcher_and_the_scope_check_classify_a_tail_alike,
        vary_keeps_what_is_listed_and_defers_to_a_star_or_no_store,
        the_cors_layer_lists_the_field_both_ways,
    );
}

#[test]
fn write_scope_route_gating_echo_and_vary_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_route_that_does_not_read_the_field_refuses_it,
        a_verb_property_route_refuses_the_field_for_every_method,
        a_malformed_field_on_a_reading_route_is_a_400_that_runs_nothing,
        an_applied_scope_is_echoed_on_every_answer_but_the_400,
        a_cacheable_read_that_carries_the_field_varies_on_it,
    );
}

#[test]
fn write_scope_enforcement_auth_facet_and_probe_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        an_own_write_outside_the_scope_is_refused_whatever_is_at_the_target,
        an_own_write_inside_the_scope_behaves_as_it_does_with_none,
        none_refuses_every_own_write_and_admits_a_read,
        the_scope_does_not_replace_authentication_or_the_policy_gate,
        the_facet_route_passes_the_field_through_the_gate,
        the_probe_router_refuses_the_field_and_answers_a_plain_probe,
    );
}
