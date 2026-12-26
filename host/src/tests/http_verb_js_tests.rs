//! The JavaScript runner's HTTP surface through the whole host (ADR-0161 D16): `handle(input)` in
//! frame mode 0x03, the returned `{status, headers, body}`, and the `request` and `response`
//! globals in both modes.
//!
//! Cells the runner alone decides are `examples/js-runner`'s `http_mode_tests`. These run a real
//! verb over HTTP on each storage backend with the handler switch on. Their process-isolation leg
//! belongs to the black-box suite. The store-site cells at the end run plain actions, isolation included.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::HttpVerbsConfig;
use crate::registrations::RegState;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq};
use crate::tests::sec_principal_tests::{build, Cfg};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

struct Out {
    status: StatusCode,
    headers: Vec<(String, String)>,
    text: String,
}

impl Out {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// The runner's path; a missing build fails under `RESTACT_REQUIRE_JS=1` and skips otherwise.
fn runner() -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_JS=1 but the runner is unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) runner unavailable: {}", p.display());
    None
}

fn open(store: Arc<dyn Store>, js: &str) -> Arc<AppState> {
    open_at(store, js, false)
}

fn open_at(store: Arc<dyn Store>, js: &str, atomic: bool) -> Arc<AppState> {
    let st = build(store, Cfg { mcp: true, atomic, ..Default::default() });
    crate::bootstrap::bootstrap_js_runner(&st, js);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-a", "x-b"], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

async fn send(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    ct: &str,
    body: Vec<u8>,
    extra: &[(&str, &str)],
) -> Out {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {tok}"));
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let headers = resp
        .headers()
        .iter()
        .map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Out { status, headers, text: String::from_utf8_lossy(&bytes).into_owned() }
}

/// Deploy `src` as `<fresh ns>:run` and return the route. `query` is the rest of the deploy query. A call tree runs
/// every frame under one wall, and the 2 s default 504s a composing cell on a loaded runner (restactd#2107), so a
/// deploy that names no `wall_ms` gets a generous one; none of these cells asserts timing.
async fn deploy(st: &Arc<AppState>, tok: &str, kind: &str, query: &str, src: &str, who: &str) -> String {
    let route = format!("{}:run", uniq(who).replace('-', ""));
    let wall = if query.contains("wall_ms=") { "" } else { "&wall_ms=30000" };
    let q = format!("verb={route}&kind={kind}&lang=text/javascript{query}{wall}");
    let r = send(st, "POST", &format!("/act/modules?{q}"), tok, "text/javascript", src.as_bytes().to_vec(), &[]).await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy {q}: {}", r.text);
    route
}

async fn http_action(st: &Arc<AppState>, tok: &str, query: &str, src: &str) -> String {
    deploy(st, tok, "action", &format!("&http=true{query}"), src, "t12a").await
}

async fn http_function(st: &Arc<AppState>, tok: &str, query: &str, src: &str) -> String {
    deploy(st, tok, "function", &format!("&http=true{query}"), src, "t12f").await
}

async fn post(st: &Arc<AppState>, tok: &str, route: &str, extra: &[(&str, &str)]) -> Out {
    send(st, "POST", &format!("/act/{route}"), tok, "application/json", b"{}".to_vec(), extra).await
}

async fn get(st: &Arc<AppState>, tok: &str, route: &str, extra: &[(&str, &str)]) -> Out {
    send(st, "GET", &format!("/act/{route}"), tok, "application/json", Vec::new(), extra).await
}

/// A call of `request` or `response` in a verb that is not an HTTP verb ends the invocation as `500 trap`.
fn assert_trap(o: &Out, label: &str) {
    assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "{label}: {}", o.text);
    assert!(o.text.contains("\"trap\"") || o.text.contains("/trap"), "{label}: the problem code is trap: {}", o.text);
    assert!(!o.text.contains("RAN_OK"), "{label}: the verb must not complete: {}", o.text);
}

fn assert_refused(o: &Out, label: &str) {
    assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "{label}: {}", o.text);
    assert!(o.text.contains("invalid-verb-response"), "{label}: {}", o.text);
}

/// Each cell runs on every storage backend, with the runner built or the cell failing/skipping.
macro_rules! cell {
    ($name:ident, |$st:ident, $tok:ident, $be:ident| $body:block) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            let Some(js) = runner() else { return };
            for $be in backends() {
                let $st = open($be.store.clone(), &js);
                let $tok = token("alice");
                let $be = $be.name;
                $body
            }
        }
    };
}

cell!(a_handle_return_sets_the_status_a_header_and_the_body, |st, tok, be| {
    let route = http_action(
        &st,
        &tok,
        "",
        r#"function handle(i){ return {status: 201, headers: {Location: "/x"}, body: "ok"}; }"#,
    )
    .await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::CREATED, "[{be}] {}", o.text);
    assert_eq!(o.header("location"), Some("/x"), "[{be}] {:?}", o.headers);
    assert!(o.text.contains("ok"), "[{be}] {}", o.text);
});

cell!(an_http_verb_with_no_handle_runs_invoke_and_its_return_is_a_body, |st, tok, be| {
    let route = http_action(&st, &tok, "", r#"function invoke(i){ return {status: 201, note: "body"}; }"#).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] invoke's return is never read as a response: {}", o.text);
    assert!(o.text.contains(r#""status":201"#) && o.text.contains("note"), "[{be}] {}", o.text);
    // The setters still work from `invoke`.
    let route = http_action(&st, &tok, "", r#"function invoke(i){ response.setStatus(202); return "kept"; }"#).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::ACCEPTED, "[{be}] {}", o.text);
    assert!(o.text.contains("kept"), "[{be}] {}", o.text);
});

cell!(a_non_http_verb_with_a_function_named_handle_still_runs_invoke, |st, tok, be| {
    // `handle` would be refused in frame mode 0x03; a verb deployed without `http=true` never reaches it.
    let src = "function handle(i){ return {statusCode: 201}; } function invoke(i){ return 'from-invoke'; }";
    let route = deploy(&st, &tok, "action", "", src, "t12n").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert!(o.text.contains("from-invoke"), "[{be}] {}", o.text);
    // A non-HTTP verb that only defines `handle` has no entry point.
    let route = deploy(&st, &tok, "action", "", "function handle(i){ return {body: 'x'}; }", "t12n").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert!(!o.status.is_success(), "[{be}] handle is not an entry point without http=true: {}", o.text);
    assert!(!o.text.contains("\"x\"") && !o.text.contains(">x<"), "[{be}] {}", o.text);
});

cell!(a_refused_set_status_answers_500_and_names_the_call, |st, tok, be| {
    let route =
        http_action(&st, &tok, "", "function handle(i){ response.setStatus(401); return {body: 'unreached'}; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] uncaught"));
    assert!(o.text.contains("response.setStatus"), "[{be}] the detail names the JavaScript setter: {}", o.text);
    assert!(!o.text.contains("unreached"), "[{be}] {}", o.text);
    // A script that catches the refusal and carries on is still refused: the refusal is sticky.
    let src =
        "function handle(i){ try { response.setStatus(401); } catch (e) {} return {status: 200, body: 'carried-on'}; }";
    let route = http_action(&st, &tok, "", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] caught"));
    // An integer outside the status range still reaches the host, so its refusal is sticky too.
    let src = "function handle(i){ try { response.setStatus(600); } catch (e) {} return {body: 'carried-on'}; }";
    let route = http_action(&st, &tok, "", src).await;
    assert_refused(&post(&st, &tok, &route, &[]).await, &format!("[{be}] caught 600"));
    // The same call from `invoke`, the fallback entry.
    let route = http_action(&st, &tok, "", "function invoke(i){ response.setStatus(401); return 'x'; }").await;
    assert_refused(&post(&st, &tok, &route, &[]).await, &format!("[{be}] invoke"));
    // The control: a status the kind admits is applied.
    let route =
        http_action(&st, &tok, "", "function handle(i){ response.setStatus(404); return {body: 'gone'}; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::NOT_FOUND, "[{be}] control: {}", o.text);
});

cell!(a_refused_header_setter_names_its_call, |st, tok, be| {
    let route = http_action(&st, &tok, "", "function handle(i){ response.setHeader('X-Evil', '1'); }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] setHeader"));
    assert!(o.text.contains("response.setHeader"), "[{be}] {}", o.text);
    let route = http_action(&st, &tok, "", "function handle(i){ response.setContentType('text/html'); }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] setContentType (undeclared type)"));
    assert!(o.text.contains("response.setContentType"), "[{be}] {}", o.text);
    // A refused call that the script catches is still the answer, with the call named.
    let src = "function handle(i){ try { response.setHeader('Set-Cookie', 'a=b'); } catch (e) {} return {body: 'x'}; }";
    let route = http_action(&st, &tok, "", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] caught setHeader"));
    assert!(o.header("set-cookie").is_none(), "[{be}] the refused cookie is never sent: {:?}", o.headers);
});

cell!(a_global_call_in_a_non_http_verb_traps, |st, tok, be| {
    let calls = [
        "request.method()",
        "request.header('x-a')",
        "response.setStatus(200)",
        "response.setHeader('Location', '/x')",
        "response.setContentType('text/plain')",
    ];
    for call in calls {
        // A call, and a call the script catches: either way the invocation ends.
        let plain = format!("function invoke(i){{ {call}; return 'RAN_OK'; }}");
        let caught =
            format!("function invoke(i){{ try {{ {call}; }} catch (e) {{ return 'RAN_OK'; }} return 'RAN_OK'; }}");
        for (label, src) in [("plain", plain), ("caught", caught)] {
            let route = deploy(&st, &tok, "action", "", &src, "t12s").await;
            let o = post(&st, &tok, &route, &[("x-a", "alpha")]).await;
            assert_trap(&o, &format!("[{be}] {call} ({label}, action)"));
            let name = call.split('(').next().unwrap_or(call);
            let body: serde_json::Value = serde_json::from_str(&o.text).expect("problem body");
            let message = body["restact_failure"]["message"].as_str().unwrap_or_default();
            assert!(
                message.contains(name) && message.contains("http=true") && !message.contains("backtrace"),
                "[{be}] {call}: the message names the call and http=true: {}",
                o.text
            );
            let route = deploy(&st, &tok, "function", "", &src, "t12s").await;
            let o = get(&st, &tok, &route, &[("x-a", "alpha")]).await;
            assert_trap(&o, &format!("[{be}] {call} ({label}, function)"));
            assert!(!o.text.contains("alpha"), "[{be}] {call}: no request header value leaks: {}", o.text);
        }
    }
});

// The control: a plain verb that never touches either global is unaffected.
cell!(a_non_http_verb_that_touches_neither_global_still_answers_200, |st, tok, be| {
    let route = deploy(&st, &tok, "action", "", "function invoke(i){ return 'RAN_OK'; }", "t12u").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert!(o.text.contains("RAN_OK"), "[{be}] {}", o.text);
});

cell!(a_returned_key_outside_the_three_is_refused_naming_it, |st, tok, be| {
    let route = http_action(&st, &tok, "", "function handle(i){ return {statusCode: 201}; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] statusCode"));
    assert!(o.text.contains("handle returned 'statusCode'; its keys are status, headers, body"), "[{be}] {}", o.text);
});

cell!(an_oversized_returned_key_gets_a_bounded_detail, |st, tok, be| {
    let route = http_action(&st, &tok, "", "function handle(i){ return { ['k'.repeat(1000000)]: 1 }; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] 1 MB key"));
    assert!(o.text.len() < 1000, "[{be}] {} bytes", o.text.len());
    assert!(o.text.contains("(unprintable key)"), "[{be}] {}", o.text);
});

cell!(a_returned_undefined_status_leaves_the_setters_status, |st, tok, be| {
    let route = http_action(
        &st,
        &tok,
        "",
        "function handle(i){ response.setStatus(202); return {status: undefined, body: 'x'}; }",
    )
    .await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::ACCEPTED, "[{be}] {}", o.text);
});

cell!(the_key_check_runs_before_any_member_is_applied, |st, tok, be| {
    let route = http_action(&st, &tok, "", "function handle(i){ return {status: 401, statusCode: 1}; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] stray key"));
    assert!(o.text.contains("handle returned 'statusCode'"), "[{be}] {}", o.text);
    assert!(!o.text.contains("response.setStatus(401)"), "[{be}] no setter ran before the key check: {}", o.text);
});

cell!(a_returned_value_that_is_not_an_object_is_refused_naming_its_type, |st, tok, be| {
    let route = http_action(&st, &tok, "", "function handle(i){ return 'just text'; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_refused(&o, &format!("[{be}] string"));
    assert!(o.text.contains("handle returned a string; return {status, headers, body}"), "[{be}] {}", o.text);
    assert!(!o.text.contains("just text"), "[{be}] the verb's value is not echoed: {}", o.text);
});

cell!(a_handle_that_returns_undefined_keeps_what_the_setters_set, |st, tok, be| {
    let src = "function handle(i){ response.setStatus(201); response.setHeader('Content-Language', 'en'); }";
    let route = http_action(&st, &tok, "", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::CREATED, "[{be}] {}", o.text);
    assert_eq!(o.header("content-language"), Some("en"), "[{be}] {:?}", o.headers);
});

cell!(a_returned_member_replaces_the_setter_value_and_an_absent_one_leaves_it, |st, tok, be| {
    let src = "function handle(i){ response.setStatus(202); response.setHeader('Content-Language', 'en'); \
               return {status: 201, headers: {'content-language': 'fr'}, body: 'b'}; }";
    let route = http_action(&st, &tok, "", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::CREATED, "[{be}] a returned status replaces setStatus: {}", o.text);
    assert_eq!(
        o.header("content-language"),
        Some("fr"),
        "[{be}] a returned header replaces setHeader: {:?}",
        o.headers
    );

    let src = "function handle(i){ response.setStatus(202); response.setHeader('Content-Language', 'en'); return {body: 'only-body'}; }";
    let route = http_action(&st, &tok, "", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::ACCEPTED, "[{be}] an absent status leaves setStatus: {}", o.text);
    assert_eq!(
        o.header("content-language"),
        Some("en"),
        "[{be}] an absent headers member leaves setHeader: {:?}",
        o.headers
    );
    assert!(o.text.contains("only-body"), "[{be}] {}", o.text);

    // A returned headers object that omits a field the script set leaves that field.
    let src = "function handle(i){ response.setHeader('Content-Language', 'en'); return {headers: {Location: '/z'}, status: 201}; }";
    let route = http_action(&st, &tok, "", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.header("content-language"), Some("en"), "[{be}] {:?}", o.headers);
    assert_eq!(o.header("location"), Some("/z"), "[{be}] {:?}", o.headers);
});

cell!(returned_header_names_match_case_insensitively, |st, tok, be| {
    let src = "function handle(i){ return {status: 201, headers: {'LOCATION': '/up', 'content-LANGUAGE': 'de'}}; }";
    let route = http_action(&st, &tok, "", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::CREATED, "[{be}] {}", o.text);
    assert_eq!(o.header("location"), Some("/up"), "[{be}] {:?}", o.headers);
    assert_eq!(o.header("content-language"), Some("de"), "[{be}] {:?}", o.headers);

    // `content-type` in any case goes to the content-type setter: it must be a declared type.
    let src = "function handle(i){ return {headers: {'Content-Type': 'text/plain'}, body: 'hello'}; }";
    let route = http_action(&st, &tok, "&http_produces=text/plain", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert!(o.header("content-type").is_some_and(|c| c.starts_with("text/plain")), "[{be}] {:?}", o.headers);
    let route = http_action(&st, &tok, "", src).await;
    assert_refused(&post(&st, &tok, &route, &[]).await, &format!("[{be}] an undeclared returned content type"));
});

cell!(a_returned_header_a_setter_would_refuse_is_refused_the_same_way, |st, tok, be| {
    for (label, status, name, value) in [
        ("a field outside the allowlist", 200, "X-Evil", "1"),
        ("a cookie", 200, "Set-Cookie", "a=b"),
        ("a Location with a status that takes none", 200, "Location", "/x"),
        ("a network-path Location", 201, "Location", "//evil.example/x"),
        ("a control character in a value", 200, "Content-Language", "en\\r\\nX: y"),
    ] {
        let src = format!(
            "function handle(i){{ return {{status: {status}, headers: {{'{name}': '{value}'}}, body: 'x'}}; }}"
        );
        let route = http_action(&st, &tok, "", &src).await;
        let o = post(&st, &tok, &route, &[]).await;
        assert_refused(&o, &format!("[{be}] {label}"));
        assert!(o.header("set-cookie").is_none() && o.header("x-evil").is_none(), "[{be}] {label}: {:?}", o.headers);
    }
    // The refused call's own field name is echoed (a short token), the value never is.
    let route = http_action(&st, &tok, "", "function handle(i){ return {headers: {'X-Evil': 'secret-value'}}; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert!(o.text.contains("X-Evil") && !o.text.contains("secret-value"), "[{be}] {}", o.text);
});

cell!(body_follows_the_return_rules_of_invoke, |st, tok, be| {
    for (expr, want) in [("'plain text'", "plain text"), ("{a: 1}", r#"{"a":1}"#)] {
        let route = http_action(&st, &tok, "", &format!("function handle(i){{ return {{body: {expr}}}; }}")).await;
        let o = post(&st, &tok, &route, &[]).await;
        assert_eq!(o.status, StatusCode::OK, "[{be}] {expr}: {}", o.text);
        assert!(o.text.contains(want), "[{be}] {expr}: {}", o.text);
    }
    let route = http_action(&st, &tok, "", "function handle(i){ return {status: 204}; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::NO_CONTENT, "[{be}] no body member is an empty body: {}", o.text);
    // The assembled response is checked as a whole: a 204 with a body is refused.
    let route = http_action(&st, &tok, "", "function handle(i){ return {status: 204, body: 'x'}; }").await;
    assert_refused(&post(&st, &tok, &route, &[]).await, &format!("[{be}] 204 with a body"));
});

cell!(a_top_level_binding_shadows_the_global_in_both_modes, |st, tok, be| {
    // The control proves the globals exist, so a shadow that "works" is not just an absent global.
    let probe = "function handle(i){ return {body: [typeof request.method, typeof response.setStatus].join(',')}; }";
    let route = http_action(&st, &tok, "", probe).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert!(o.text.contains("function,function"), "[{be}] control: {}", o.text);

    let src = "const response = {setStatus: 'mine'}; let request = 5; \
               function handle(i){ return {body: typeof response.setStatus + ':' + request}; }";
    let route = http_action(&st, &tok, "", src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] mode 0x03: {}", o.text);
    assert!(o.text.contains("string:5"), "[{be}] mode 0x03: {}", o.text);

    let src = "const response = {setStatus: 'mine'}; let request = 5; function invoke(i){ return typeof response.setStatus + ':' + request; }";
    let route = deploy(&st, &tok, "action", "", src, "t12n").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] mode 0x01: {}", o.text);
    assert!(o.text.contains("string:5"), "[{be}] mode 0x01: {}", o.text);
});

cell!(request_method_is_the_root_frames_method_in_an_http_verb, |st, tok, be| {
    let handle = "function handle(i){ return {body: 'm=' + request.method()}; }";
    let invoke = "function invoke(i){ return 'm=' + request.method(); }";
    for (label, src) in [("handle", handle), ("invoke", invoke)] {
        let route = http_action(&st, &tok, "", src).await;
        let o = post(&st, &tok, &route, &[]).await;
        assert_eq!(o.status, StatusCode::OK, "[{be}] {label}: {}", o.text);
        assert!(o.text.contains("m=POST"), "[{be}] {label}: {}", o.text);
    }
    let route = http_function(&st, &tok, "", "function handle(i){ return {body: 'm=' + request.method()}; }").await;
    let o = get(&st, &tok, &route, &[]).await;
    assert!(o.text.contains("m=GET"), "[{be}] function: {}", o.text);
});

cell!(request_method_and_header_work_in_an_http_verb, |st, tok, be| {
    let q = "&request_headers=x-a";
    let handle = "function handle(i){ return {body: request.method() + '|' + request.header('X-A')}; }";
    let invoke = "function invoke(i){ return request.method() + '|' + request.header('x-a'); }";
    for (label, src) in [("handle", handle), ("invoke", invoke)] {
        let route = http_action(&st, &tok, q, src).await;
        let o = post(&st, &tok, &route, &[("x-a", "alpha")]).await;
        assert_eq!(o.status, StatusCode::OK, "[{be}] {label}: {}", o.text);
        assert!(o.text.contains("POST|alpha"), "[{be}] {label}: {}", o.text);
    }
    let route = http_function(
        &st,
        &tok,
        q,
        "function handle(i){ return {body: request.method() + '|' + request.header('x-a')}; }",
    )
    .await;
    let o = get(&st, &tok, &route, &[("x-a", "beta")]).await;
    assert!(o.text.contains("GET|beta"), "[{be}] function: {}", o.text);

    // A declared header the request does not carry is none, not an error.
    let src = "function handle(i){ return {body: 'v=' + String(request.header('x-a') == null)}; }";
    let route = http_action(&st, &tok, q, src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert!(o.text.contains("v=true"), "[{be}] {}", o.text);

    // An undeclared name is an error that names the declaration.
    let src = "function handle(i){ try { request.header('x-b'); return {body: 'leaked'}; } catch (e) { return {body: String(e.message)}; } }";
    let route = http_action(&st, &tok, q, src).await;
    let o = post(&st, &tok, &route, &[("x-b", "nope")]).await;
    assert!(
        o.text.contains("request_headers") && !o.text.contains("leaked") && !o.text.contains("nope"),
        "[{be}] {}",
        o.text
    );
});

// An error the script lets escape is a guest-raised `invalid-input`, which the host answers 422.
cell!(an_escaped_request_header_error_answers_422_naming_the_declaration, |st, tok, be| {
    let route = http_action(
        &st,
        &tok,
        "&request_headers=x-a",
        "function handle(i){ request.header('x-b'); return {body: 'unreached'}; }",
    )
    .await;
    let o = post(&st, &tok, &route, &[("x-b", "nope")]).await;
    assert_eq!(o.status, StatusCode::UNPROCESSABLE_ENTITY, "[{be}] {}", o.text);
    assert!(
        o.text.contains("request_headers") && !o.text.contains("unreached") && !o.text.contains("nope"),
        "[{be}] {}",
        o.text
    );
});

// The callee frame's own declaration decides: a plain function composed from an HTTP verb traps on its own
// `request.method()`, and a plain verb composing an HTTP function traps on its own call while the callee's work.
cell!(the_callee_frames_own_declaration_decides_the_trap, |st, tok, be| {
    let plain_kid = deploy(&st, &tok, "function", "", "function invoke(i){ return request.method(); }", "t12k").await;
    let root_src = format!("function handle(i){{ return {{body: 'c=' + compose('{plain_kid}', '')}}; }}");
    let root = http_action(&st, &tok, &format!("&calls={plain_kid}"), &root_src).await;
    let o = post(&st, &tok, &root, &[]).await;
    assert_trap(&o, &format!("[{be}] a plain callee's method()"));
    assert!(
        !o.text.contains("c=GET") && !o.text.contains("c=POST"),
        "[{be}] the callee did not answer a method: {}",
        o.text
    );

    let http_kid = http_function(&st, &tok, "", "function handle(i){ return {body: request.method()}; }").await;
    let ok_root = deploy(
        &st,
        &tok,
        "action",
        &format!("&calls={http_kid}"),
        &format!("function invoke(i){{ return 'c=' + compose('{http_kid}', ''); }}"),
        "t12r",
    )
    .await;
    let o = post(&st, &tok, &ok_root, &[]).await;
    assert_eq!(
        o.status,
        StatusCode::OK,
        "[{be}] control: a plain root composing an HTTP function that reads its own method: {}",
        o.text
    );
    assert!(o.text.contains("c=GET"), "[{be}] control: {}", o.text);
    let bad_root = deploy(
        &st,
        &tok,
        "action",
        &format!("&calls={http_kid}"),
        &format!("function invoke(i){{ var c = compose('{http_kid}', ''); return 'RAN_OK ' + request.method(); }}"),
        "t12q",
    )
    .await;
    let o = post(&st, &tok, &bad_root, &[]).await;
    assert_trap(&o, &format!("[{be}] the plain root's own call"));
});

// The control for the composition and hook cells: the root frame of the route entry reads the value.
cell!(a_composed_child_declaring_the_same_name_reads_none_in_javascript, |st, tok, be| {
    let q = "&request_headers=x-a";
    let child_src = "function handle(i){ return {body: String(request.header('x-a'))}; } function invoke(i){ return String(request.header('x-a')); }";
    let child = http_function(&st, &tok, q, child_src).await;
    let parent_src = format!(
        "function handle(i){{ return {{body: 'p=' + request.header('x-a') + ';c=' + compose('{child}', '')}}; }}"
    );
    let parent = http_action(&st, &tok, &format!("{q}&calls={child}"), &parent_src).await;
    let o = post(&st, &tok, &parent, &[("x-a", "alpha")]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert!(o.text.contains("p=alpha"), "[{be}] control: the root frame reads the value: {}", o.text);
    let tail = o.text.split(";c=").nth(1).unwrap_or_else(|| panic!("[{be}] the child answered: {}", o.text));
    assert!(tail.contains("null") && !tail.contains("alpha"), "[{be}] the composed child reads none: {}", o.text);
});

// A hook that a write in an HTTP verb fires sees the synthetic request, never the triggering one.
cell!(a_lifecycle_hook_fired_by_an_http_verb_reads_none, |st, tok, be| {
    let root = uniq("t15h").replace('-', "");
    let log = format!("{root}log");
    let q = "&request_headers=x-a&object=allow&exec=public";
    let hook = format!(
        "function invoke(i){{ var v; try {{ v = String(request.header('x-a')); }} catch (e) {{ v = 'ERR'; }} obj.setAt('{log}', 'seen', v); return 'ok'; }}"
    );
    // A hook fired by a write inside a verb runs within what is left of that root verb's wall, so the root gets the long limit too.
    let wq = format!("{q}&wall_ms=30000");
    let hq = format!("verb={root}/%7Bid%7D:onCreate&kind=action&lang=text/javascript&http=true{wq}");
    let r = send(&st, "POST", &format!("/act/modules?{hq}"), &tok, "text/javascript", hook.into_bytes(), &[]).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{be}] deploy the hook: {}", r.text);
    let src = format!(
        "function handle(i){{ obj.setAt('{root}/w1', 'k', 'v'); return {{body: 'self=' + request.header('x-a')}}; }}"
    );
    let route = http_action(&st, &tok, &wq, &src).await;
    let o = post(&st, &tok, &route, &[("x-a", "alpha")]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert!(o.text.contains("self=alpha"), "[{be}] control: the verb itself reads the value: {}", o.text);
    let l = send(&st, "GET", &format!("/act/{log}"), &tok, "application/json", Vec::new(), &[]).await;
    assert_eq!(l.status, StatusCode::OK, "[{be}] the hook ran and logged (the intercept fired): {}", l.text);
    assert!(
        l.text.contains("null") && !l.text.contains("alpha") && !l.text.contains("ERR"),
        "[{be}] the hook read none: {}",
        l.text
    );
});

// ---- a trap ends only the trapping verb's invocation -----------------------------------------------------

// The callee's own `request.method()` traps it, and the trap reaches the caller as a `trap` it can catch.
cell!(a_calling_verb_catches_a_callees_trap, |st, tok, be| {
    let kid = deploy(&st, &tok, "function", "", "function invoke(i){ return request.method(); }", "t17k").await;
    let src = format!(
        "function invoke(i){{ var c; try {{ compose('{kid}', ''); c = 'returned'; }} catch (e) {{ c = String(e.message); }} return 'CAUGHT:' + c; }}"
    );
    let caller = deploy(&st, &tok, "action", &format!("&calls={kid}"), &src, "t17a").await;
    let o = post(&st, &tok, &caller, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] a caller that catches the callee's trap answers: {}", o.text);
    assert!(
        o.text.contains("CAUGHT:") && o.text.contains("trap") && !o.text.contains("returned"),
        "[{be}] the caught code is trap: {}",
        o.text
    );
    // The intercept: the same callee, run as the root, is the trap the caller caught.
    let kid_route = deploy(&st, &tok, "action", "", "function invoke(i){ return request.method(); }", "t17r").await;
    assert_trap(&post(&st, &tok, &kid_route, &[]).await, &format!("[{be}] the callee alone traps"));
    // A caller that does not catch is the trap, so the catch above is what saved the invocation.
    let src = format!("function invoke(i){{ return 'RAN_OK ' + compose('{kid}', ''); }}");
    let bare = deploy(&st, &tok, "action", &format!("&calls={kid}"), &src, "t17b").await;
    assert_trap(&post(&st, &tok, &bare, &[]).await, &format!("[{be}] an uncaught callee trap"));
});

// A `script-error` the callee really ended with is not mistaken for one the caller typed.
cell!(an_uncaught_callee_script_error_stays_script_error, |st, tok, be| {
    let kid = deploy(&st, &tok, "function", "", "function invoke(i){ throw new Error('callee-boom'); }", "sek").await;
    let src = format!("function invoke(i){{ return compose('{kid}', ''); }}");
    let caller = deploy(&st, &tok, "action", &format!("&calls={kid}"), &src, "sea").await;
    let o = post(&st, &tok, &caller, &[]).await;
    assert_eq!(o.status, StatusCode::UNPROCESSABLE_ENTITY, "[{be}] {}", o.text);
    assert!(o.text.contains("script-error") && o.text.contains("callee-boom"), "[{be}] {}", o.text);
    assert!(!o.text.contains("only the host may raise"), "[{be}] {}", o.text);
});

cell!(an_http_verb_catches_a_callees_trap, |st, tok, be| {
    let kid = deploy(&st, &tok, "function", "", "function invoke(i){ return request.method(); }", "t17k").await;
    let src = format!("function handle(i){{ try {{ compose('{kid}', ''); }} catch (e) {{ return {{body: 'caught:' + String(e.message)}}; }} return {{body: 'returned'}}; }}");
    let route = http_action(&st, &tok, &format!("&calls={kid}"), &src).await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert!(
        o.text.contains("caught:") && o.text.contains("trap") && !o.text.contains("returned"),
        "[{be}] the caught code is trap: {}",
        o.text
    );
});

// The trap discards the callee's frame, never the caller's. The control callee makes the same write without the
// call, so the missing `k` is the trap's discard and not a callee that never ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_caught_callee_trap_keeps_the_callers_writes() {
    let Some(js) = runner() else { return };
    for b in backends() {
        for atomic in [false, true] {
            let st = open_at(b.store.clone(), &js, atomic);
            let tok = token("alice");
            for (label, kid_src, want_k) in [
                ("trapping callee", "function invoke(i){ obj.set('k', 'v'); return request.method(); }", false),
                ("control callee", "function invoke(i){ obj.set('k', 'v'); return 'ok'; }", true),
            ] {
                let be = format!("{}/{}/{label}", b.name, if atomic { "atomic" } else { "default" });
                let ns = uniq("t17w").replace('-', "");
                let q = format!("verb={ns}/%7Bid%7D:kid&kind=action&lang=text/javascript&object=allow&wall_ms=30000");
                let r = send(
                    &st,
                    "POST",
                    &format!("/act/modules?{q}"),
                    &tok,
                    "text/javascript",
                    kid_src.as_bytes().to_vec(),
                    &[],
                )
                .await;
                assert_eq!(r.status, StatusCode::CREATED, "[{be}] deploy the child: {}", r.text);
                // The edge is the concrete object: `{id}` in a declared edge names a literal object.
                let caller_src = format!(
                    "function invoke(i){{ obj.set('mark', '1'); try {{ compose('{ns}/o1:kid', ''); }} catch (e) {{ return 'caught:' + String(e.message); }} return 'returned'; }}"
                );
                let q = format!("verb={ns}/%7Bid%7D:run&kind=action&lang=text/javascript&object=allow&wall_ms=30000&calls={ns}/o1:kid");
                let r = send(
                    &st,
                    "POST",
                    &format!("/act/modules?{q}"),
                    &tok,
                    "text/javascript",
                    caller_src.into_bytes(),
                    &[],
                )
                .await;
                assert_eq!(r.status, StatusCode::CREATED, "[{be}] deploy the caller: {}", r.text);

                let o = post(&st, &tok, &format!("{ns}/o1:run"), &[]).await;
                assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
                if want_k {
                    assert!(o.text.contains("returned"), "[{be}] control: the callee ran to completion: {}", o.text);
                } else {
                    assert!(
                        o.text.contains("caught:") && o.text.contains("trap"),
                        "[{be}] the callee trapped and the caller caught trap: {}",
                        o.text
                    );
                }
                let d = get(&st, &tok, &format!("{ns}/o1"), &[]).await;
                assert_eq!(d.status, StatusCode::OK, "[{be}] the object exists: {}", d.text);
                assert!(d.text.contains("mark"), "[{be}] the caller's write survived: {}", d.text);
                assert_eq!(d.text.contains("\"k\""), want_k, "[{be}] the callee's write: {}", d.text);
            }
        }
    }
}

// ---- a stack overflow a builtin swallows still ends the call and runs no guest code ---------------------

// The Promise constructor swallows the overflow; the script then writes through a call. The call ends 507
// `memory-limit` and the write never happened, read back from the store.
cell!(a_swallowed_stack_overflow_runs_no_write, |st, tok, be| {
    let root = uniq("so").replace('-', "");
    let src = format!(
        "function invoke(i){{ function r(){{ new Promise(r); }} r(); obj.setAt('{root}/fin', 'fin', '1'); return 'resumed'; }}"
    );
    let route = deploy(&st, &tok, "action", "&object=allow&exec=public&wall_ms=30000", &src, "so").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::INSUFFICIENT_STORAGE, "[{be}] {}", o.text);
    assert!(o.text.contains("memory-limit"), "[{be}] {}", o.text);
    let l = send(&st, "GET", &format!("/act/{root}/fin"), &tok, "application/json", Vec::new(), &[]).await;
    assert_eq!(
        l.status,
        StatusCode::NOT_FOUND,
        "[{be}] the write after the swallowed overflow never happened: {}",
        l.text
    );
});

// A source nested deeper than the parser can follow is refused at deploy as `422` `invalid-source`.
cell!(a_source_nested_deeper_than_the_parser_can_follow_is_422_invalid_source, |st, tok, be| {
    let src = format!("function invoke(i){{ return {}1{}; }}", "(".repeat(100_000), ")".repeat(100_000));
    let route = format!("{}:run", uniq("deep").replace('-', ""));
    let r = send(
        &st,
        "POST",
        &format!("/act/modules?verb={route}&kind=function&lang=text/javascript"),
        &tok,
        "text/javascript",
        src.into_bytes(),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "[{be}] {}", r.text);
    assert!(r.text.contains("invalid-source"), "[{be}] {}", r.text);
});

// ---- relative Location (`verb-relative-location`) and the global apiRoot() (`host-api-root`) ----

cell!(a_relative_location_is_resolved_against_the_route_and_the_resolved_value_is_sent, |st, tok, be| {
    for (value, want) in [("orders/17", "/act/orders/17"), ("./orders:view", "/act/orders:view"), ("../../x", "/x")] {
        let src =
            format!("function handle(i){{ return {{status: 201, headers: {{Location: '{value}'}}, body: 'ok'}}; }}");
        let route = http_action(&st, &tok, "", &src).await;
        let o = post(&st, &tok, &route, &[]).await;
        assert_eq!(o.status, StatusCode::CREATED, "[{be}] {value}: {}", o.text);
        assert_eq!(o.header("location"), Some(want), "[{be}] {value}: {:?}", o.headers);
    }
    // The query of the request is part of the base: a bare fragment keeps it.
    let src = "function handle(i){ return {status: 201, headers: {Location: '#f'}}; }";
    let route = http_action(&st, &tok, "&request_query=q", src).await;
    let o = send(&st, "POST", &format!("/act/{route}?q=1"), &tok, "application/json", b"{}".to_vec(), &[]).await;
    assert_eq!(o.header("location"), Some(format!("/act/{route}?q=1#f").as_str()), "[{be}] {:?}", o.headers);
});

cell!(a_relative_location_the_rules_refuse_is_a_500_and_sends_no_location, |st, tok, be| {
    for (what, value) in [
        ("a colon in the first segment", "orders:view"),
        ("dot segments that leave //", "..//evil.example/"),
        ("an encoded slash", "%2F%2Fevil.example/"),
        ("a space", "a b"),
    ] {
        let src = format!("function handle(i){{ return {{status: 201, headers: {{Location: '{value}'}}}}; }}");
        let route = http_action(&st, &tok, "", &src).await;
        let o = post(&st, &tok, &route, &[]).await;
        assert_refused(&o, &format!("[{be}] {what}"));
        assert!(o.header("location").is_none(), "[{be}] {what}: a refused value was sent: {:?}", o.headers);
        if value == "orders:view" {
            assert!(o.text.contains("./"), "[{be}] the detail names the ./ form: {}", o.text);
        }
    }
    // A redirect still needs its grant, relative or not.
    let route =
        http_action(&st, &tok, "", "function handle(i){ return {status: 303, headers: {Location: 'x'}}; }").await;
    assert_refused(&post(&st, &tok, &route, &[]).await, &format!("[{be}] 303 with no grant"));
    let route = http_action(
        &st,
        &tok,
        "&redirects=same-origin",
        "function handle(i){ return {status: 303, headers: {Location: 'x'}}; }",
    )
    .await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::SEE_OTHER, "[{be}] {}", o.text);
    assert_eq!(o.header("location"), Some("/act/x"), "[{be}] {:?}", o.headers);
});

// The base of a frame that sees the synthetic request is the URL a request to its route would have, so an object
// path holding `?` is encoded rather than read as the start of a query.
cell!(a_composed_frame_resolves_a_relative_location_against_its_percent_encoded_route, |st, tok, be| {
    let ns = uniq("t12e").replace('-', "");
    let (kid, enc) = (format!("{ns}?q/c:kid"), format!("{ns}%3Fq/c:kid"));
    let q = format!("verb={enc}&kind=function&lang=text/javascript&http=true&wall_ms=30000");
    let src = "function invoke(i){ response.setHeader('Location', '..//x'); return 'ok'; }";
    let r =
        send(&st, "POST", &format!("/act/modules?{q}"), &tok, "text/javascript", src.as_bytes().to_vec(), &[]).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{be}] deploy {q}: {}", r.text);
    let parent_src = format!("function handle(i){{ return {{body: 'c=' + compose('{kid}', '')}}; }}");
    let parent = http_action(&st, &tok, &format!("&calls={enc}"), &parent_src).await;
    let o = post(&st, &tok, &parent, &[]).await;
    // One dot segment up from /act/<ns>%3Fq/ leaves /act//x, which stays under /act; read as a query it would be //x.
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert_eq!(o.text, "c=ok", "[{be}]");
});

cell!(api_root_is_act_in_a_function_an_action_and_a_composed_child_of_plain_verbs, |st, tok, be| {
    let read = "function invoke(i){ return apiRoot(); }";
    let function = deploy(&st, &tok, "function", "", read, "t12r").await;
    let o = get(&st, &tok, &function, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] function: {}", o.text);
    assert!(o.text.contains("/act"), "[{be}] function: {}", o.text);
    let action = deploy(&st, &tok, "action", "", read, "t12r").await;
    let o = post(&st, &tok, &action, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] action: {}", o.text);
    assert!(o.text.contains("/act"), "[{be}] action: {}", o.text);
    let src = format!("function invoke(i){{ return 'p=' + apiRoot() + ';c=' + compose('{function}', ''); }}");
    let parent = deploy(&st, &tok, "action", &format!("&calls={function}"), &src, "t12r").await;
    let o = post(&st, &tok, &parent, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] composed: {}", o.text);
    assert!(o.text.contains("p=/act;c="), "[{be}] composed: {}", o.text);
    assert_eq!(o.text.matches("/act").count(), 2, "[{be}] the child answered /act: {}", o.text);
});

cell!(api_root_is_act_in_an_http_verbs_root_frame_and_in_its_composed_child, |st, tok, be| {
    let route = http_action(&st, &tok, "", "function handle(i){ return {body: 'root=' + apiRoot()}; }").await;
    let o = post(&st, &tok, &route, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert_eq!(o.text, "root=/act", "[{be}]");
    let kid = http_function(&st, &tok, "", "function invoke(i){ return apiRoot(); }").await;
    let src = format!("function handle(i){{ return {{body: 'p=' + apiRoot() + ';c=' + compose('{kid}', '')}}; }}");
    let parent = http_action(&st, &tok, &format!("&calls={kid}"), &src).await;
    let o = post(&st, &tok, &parent, &[]).await;
    assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
    assert_eq!(o.text, "p=/act;c=/act", "[{be}] the composed frame answered /act");
});

// The data-plane PUT that creates the object is what fires the hook; the log object shows that it ran.
cell!(api_root_is_act_in_a_verb_run_by_a_lifecycle_hook, |st, tok, be| {
    let ns = uniq("t12h").replace('-', "");
    let log = format!("{ns}log");
    let put = |uri: String, body: &'static str| {
        let (st, tok) = (st.clone(), tok.clone());
        async move { send(&st, "PUT", &uri, &tok, "application/json", body.as_bytes().to_vec(), &[]).await }
    };
    let o = put(format!("/act/{log}"), r#"{"seen":"none"}"#).await;
    assert!(o.status.is_success(), "[{be}] setup: {}", o.text);
    let src = format!("function invoke(i){{ obj.setAt('{log}', 'seen', apiRoot()); return 'ok'; }}");
    let q = format!("verb={ns}/%7Bid%7D:onCreate&kind=action&lang=text/javascript&object=allow&wall_ms=30000");
    let r = send(&st, "POST", &format!("/act/modules?{q}"), &tok, "text/javascript", src.into_bytes(), &[]).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{be}] deploy the hook: {}", r.text);
    let o = put(format!("/act/{ns}/w1"), r#"{"k":"v"}"#).await;
    assert!(o.status.is_success(), "[{be}] {}", o.text);
    let o = send(&st, "GET", &format!("/act/{log}"), &tok, "application/json", Vec::new(), &[]).await;
    assert!(o.text.contains(r#""seen":"/act""#), "[{be}] the hook ran and read /act: {}", o.text);
});

/// `open` with a registry on the same store, so that a schedule can be registered and fired by hand.
fn open_with_schedules(store: Arc<dyn Store>, js: &str) -> Arc<AppState> {
    let st = open(store.clone(), js);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.regs = Arc::new(RegState::new(store, true, 10, 32, 32, 1000));
    // A shared database may hold other tests' rows: fire only this one's.
    st.regs.test_clear();
    Arc::new(st)
}

#[tokio::test(flavor = "multi_thread")]
async fn api_root_is_act_in_a_verb_run_by_a_schedule() {
    let Some(js) = runner() else { return };
    for b in backends() {
        let be = b.name;
        let st = open_with_schedules(b.store.clone(), &js);
        let tok = token("alice");
        let root = uniq("t12s").replace('-', "");
        let src = "function invoke(i){ obj.set('seen', apiRoot()); return 'ok'; }";
        let q = format!("verb={root}:tick&kind=action&lang=text/javascript&object=allow&wall_ms=30000");
        let uri = format!("/act/modules?{q}");
        let r = send(&st, "POST", &uri, &tok, "text/javascript", src.as_bytes().to_vec(), &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{be}] deploy: {}", r.text);
        let body = format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#);
        let r = send(&st, "POST", "/act/schedules", &tok, "application/json", body.into_bytes(), &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{be}] schedule: {}", r.text);
        let fired = crate::registrations::fire_due_schedules(&st, crate::store::now_unix() + 11).await;
        assert_eq!(fired, 1, "[{be}] the schedule fired");
        st.regs.firings_idle().await;
        let o = send(&st, "GET", &format!("/act/{root}"), &tok, "application/json", Vec::new(), &[]).await;
        assert!(o.text.contains(r#""seen":"/act""#), "[{be}] the firing read /act: {}", o.text);
    }
}

// `request` has no apiRoot: calling it is an ordinary script error, not a trap, in either kind of verb.
cell!(a_script_that_calls_request_api_root_is_a_script_error, |st, tok, be| {
    let plain =
        deploy(&st, &tok, "action", "", "function invoke(i){ request.apiRoot(); return 'RAN_OK'; }", "t12r").await;
    let http = http_action(&st, &tok, "", "function handle(i){ request.apiRoot(); return {body: 'RAN_OK'}; }").await;
    for route in [plain, http] {
        let o = post(&st, &tok, &route, &[]).await;
        assert_eq!(o.status, StatusCode::UNPROCESSABLE_ENTITY, "[{be}] {route}: {}", o.text);
        assert!(o.text.contains("script-error"), "[{be}] {route}: {}", o.text);
        assert!(!o.text.contains("RAN_OK"), "[{be}] {route}: {}", o.text);
    }
});

/// An HTTP verb's repeat under the key of a running call is refused like any other action's.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_of_a_running_keyed_http_verb_is_request_in_flight() {
    const HELD: &str = r#"function handle(i){ for (;;) { if (String(obj.getAt(obj.path(), "release")) === "1") break; } return {status: 200, body: "ran"}; }"#;
    let Some(js) = runner() else { return };
    for b in backends() {
        let st = open(b.store.clone(), &js);
        let tok = token("alice");
        let route = http_action(&st, &tok, "&fuel=100000000000", HELD).await;
        let object = route.split(':').next().unwrap().to_string();
        let release = |v: &str| format!(r#"{{"release":"{v}"}}"#).into_bytes();
        let uri = format!("/act/{object}");
        let put = send(&st, "PUT", &uri, &tok, "application/json", release("0"), &[]).await;
        assert!(put.status.is_success(), "[{}] setup: {}", b.name, put.text);

        let idle = st.wasm_limiter.available_permits();
        let first = {
            let (st, tok, route) = (st.clone(), tok.clone(), route.clone());
            tokio::spawn(async move { post(&st, &tok, &route, &[("idempotency-key", "k-http")]).await })
        };
        let t = std::time::Instant::now();
        while st.wasm_limiter.available_permits() >= idle {
            assert!(t.elapsed() < std::time::Duration::from_secs(20), "[{}] the verb never started", b.name);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Bounded, so a repeat that ran the verb instead fails here rather than spinning on the latch.
        let repeat = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            post(&st, &tok, &route, &[("idempotency-key", "k-http")]),
        )
        .await;
        let put = send(&st, "PUT", &uri, &tok, "application/json", release("1"), &[]).await;
        assert!(put.status.is_success(), "[{}] release: {}", b.name, put.text);
        let first = first.await.expect("first");
        assert_eq!(first.status, StatusCode::OK, "[{}] {}", b.name, first.text);

        let repeat = repeat.expect("the repeat must be answered while the first runs");
        assert_eq!(repeat.status, StatusCode::CONFLICT, "[{}] {}", b.name, repeat.text);
        assert!(repeat.text.contains(r#""restact_code":"request-in-flight""#), "[{}] {}", b.name, repeat.text);
        assert_eq!(repeat.header("retry-after"), Some("1"), "[{}] {}", b.name, repeat.text);
    }
}

/// (name, setup, site). N is the size: small in the control, past the script heap in the refused run.
const STORE_SITES: [(&str, &str, &str); 4] = [
    ("fill", "", "Array.prototype.fill.call({ length: N }, 'v')"),
    ("concat", "var a = new Array(N).fill(1);", "a.concat(a, a)"),
    ("splice", "var a = new Array(N).fill(1);", "a.splice(0, N)"),
    ("JSON.parse", "var t = '[' + '0,0,0,'.repeat(N) + '0]'; t.charCodeAt(0);", "JSON.parse(t)"),
];

/// Reads kept one after another, with no call and no loop between them.
const READS: usize = 4000;

/// A verb that writes and logs just before `site`, then makes the host call `next`. Its writes go to a second object, `LEDGER`:
/// without atomic invocation `obj.setAt` commits at the call, so such a write shows even when the verb fails later.
fn store_site_src((_, setup, site, next): &Site, n: usize) -> String {
    format!(
        "const N = {n}; function invoke(i) {{ {setup} obj.setAt('LEDGER', 'before', '1'); log('at-the-site'); \
         try {{ {site}; {next}; }} catch (e) {{ obj.setAt('LEDGER', 'caught', '1'); }} \
         finally {{ obj.setAt('LEDGER', 'closed', '1'); }} return 'ok'; }}"
    )
}

/// (name, setup, site, the host call after it).
type Site = (&'static str, String, String, String);

struct SiteHost {
    name: String,
    st: Arc<AppState>,
    atomic: bool,
    /// Whether the test sees the verb's log lines; an isolation worker writes its own.
    logs_seen: bool,
    /// Keeps the store's directory alive.
    _keep: Box<dyn std::any::Any>,
}

/// The hosts the store-site cells run on: every storage backend in-process, and process isolation over the filesystem store.
fn store_site_hosts(js: &str, atomic: bool) -> Vec<SiteHost> {
    let mut hosts = Vec::new();
    for b in backends() {
        hosts.push(SiteHost {
            name: format!("{} atomic={atomic}", b.name),
            st: open_at(b.store.clone(), js, atomic),
            atomic,
            logs_seen: true,
            _keep: Box::new(b),
        });
    }
    let host = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let mut inner = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    inner.set_atomic_invocation(atomic);
    let data = Some(dir.path().to_str().expect("utf8").to_string());
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, data).expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(host);
    let secret = Some(crate::tests::grants_tests::SECRET.to_vec());
    let st = crate::tests::http_tests::mk_state(Arc::new(pe), secret, Default::default());
    crate::bootstrap::bootstrap_js_runner(&st, js);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    hosts.push(SiteHost {
        name: format!("isolation atomic={atomic}"),
        st: Arc::new(st),
        atomic,
        logs_seen: false,
        _keep: Box::new(dir),
    });
    hosts
}

#[derive(Debug, PartialEq)]
enum Fate {
    Completed,
    RefusedBefore,
    /// Refused after the last statement before the site.
    RefusedAtSite,
}

/// Runs the verb once and checks what every run must show: a completed one did all its host calls and saw no marker, and a
/// refused one answers 507 `memory-limit` with no effect of `next`, no catch clause, no finally clause and, when atomic, no write.
async fn run_site(h: &SiteHost, layer: &crate::telemetry::test_capture::CaptureLayer, site: &Site, n: usize) -> Fate {
    let (at, tok) = (format!("[{}] {}, N = {n}", h.name, site.0), token("alice"));
    let ledger = uniq("t1884l").replace('-', "");
    let src = store_site_src(site, n).replace("LEDGER", &ledger);
    let route = deploy(&h.st, &tok, "action", "&fuel=100000000000", &src, "t1884").await;
    let logged = |what: &str| layer.events().iter().filter(|e| e.fields.values().any(|v| v.contains(what))).count();
    let (at_site, reached) = (logged("at-the-site"), logged("reached-the-log"));
    let o = post(&h.st, &tok, &route, &[]).await;
    let (at_site, reached) = (logged("at-the-site") > at_site, logged("reached-the-log") > reached);
    let mut stored = String::new();
    for path in [ledger.as_str(), route.split(':').next().unwrap()] {
        let r = get(&h.st, &tok, path, &[]).await;
        match r.status {
            StatusCode::OK => stored.push_str(&r.text),
            s => assert_eq!(s, StatusCode::NOT_FOUND, "{at}: {path}: {}", r.text),
        }
    }
    if o.status == StatusCode::OK {
        assert!(stored.contains("before") && stored.contains("closed"), "{at}: {stored}");
        assert!(!stored.contains("caught") && !stored.contains("unknown"), "{at}: {stored}");
        let logs = site.3.starts_with("log(");
        assert!(if logs { reached || !h.logs_seen } else { stored.contains("after") }, "{at}: no host call: {stored}");
        return Fate::Completed;
    }
    assert_eq!(o.status, StatusCode::INSUFFICIENT_STORAGE, "{at}: {}", o.text);
    assert!(o.text.contains("memory-limit"), "{at}: {}", o.text);
    for k in ["after", "caught", "closed", "unknown"] {
        assert!(!stored.contains(k), "{at}: {k} was stored after the refusal: {stored}");
    }
    assert!(!reached, "{at}: the log call was reached after the refusal");
    assert!(!h.atomic || stored.is_empty(), "{at}: an atomic invocation committed: {stored}");
    assert!(h.atomic || !at_site || stored.contains("before"), "{at}: the write before the site was lost: {stored}");
    // Only an atomic run under isolation shows neither the write nor the log line; its caller reuses a size known from the others.
    let blind = h.atomic && !h.logs_seen;
    if at_site || stored.contains("before") || blind {
        Fate::RefusedAtSite
    } else {
        Fate::RefusedBefore
    }
}

fn capture_guest_log() -> (crate::telemetry::test_capture::CaptureLayer, tracing::subscriber::DefaultGuard) {
    use tracing_subscriber::layer::SubscriberExt;
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    (layer, guard)
}

/// A refused allocation in a builtin that stores many values ends the call: 507, and nothing after it has an effect.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_allocation_in_a_store_site_is_507_and_commits_nothing() {
    let Some(js) = runner() else { return };
    let (layer, _g) = capture_guest_log();
    for h in [false, true].into_iter().flat_map(|atomic| store_site_hosts(&js, atomic)) {
        for (name, setup, site) in STORE_SITES {
            let next = "obj.setAt('LEDGER', 'after', typeof r)".to_string();
            let site = (name, setup.to_string(), format!("var r = {site}"), next);
            assert_eq!(run_site(&h, &layer, &site, 8).await, Fate::Completed, "[{}] {name}", h.name);
            assert_eq!(run_site(&h, &layer, &site, 1_000_000).await, Fate::RefusedAtSite, "[{}] {name}", h.name);
        }
    }
}

/// Bisects the filler to a size refused at the site with 32 KiB more room as well: the site's own values are what did not
/// fit, not the host call after them.
async fn filler_refused_at_site(
    h: &SiteHost,
    layer: &crate::telemetry::test_capture::CaptureLayer,
    site: &Site,
) -> usize {
    let (mut lo, mut hi) = (8usize, 1usize << 26);
    while hi - lo > 1024 {
        let n = lo + (hi - lo) / 2;
        match run_site(h, layer, site, n).await {
            Fate::Completed => lo = n,
            Fate::RefusedBefore => hi = n,
            Fate::RefusedAtSite => match run_site(h, layer, site, n - ROOM).await {
                Fate::RefusedAtSite => return n,
                _ => lo = n,
            },
        }
    }
    panic!("[{}] {}: no filler was refused at the site ({lo}..{hi})", h.name, site.0);
}

const ROOM: usize = 32 * 1024;

/// Sites whose own values are small meet the refusal only in a nearly full heap. A read of a BigInt typed array does not check
/// for it (ADR-0179 D9), so its `next` tries to hand the value to the host: no write, log line or handler has an effect.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_small_allocation_is_507_and_no_later_host_call_has_an_effect() {
    let Some(js) = runner() else { return };
    let (layer, _g) = capture_guest_log();
    let reads: String = (0..READS).map(|i| format!("k[{i}]=b[0];")).collect();
    let kind = format!("typeof k[{}]", READS - 1);
    let big = format!("var b = new BigUint64Array([2n ** 63n]), k = new Array({READS}).fill(0), f = 'x'.repeat(N);");
    let set =
        "var s = ['0x' + 'f'.repeat(240000)], a = new BigInt64Array(1); s[0].charCodeAt(0); var f = 'x'.repeat(N);";
    let sites: [Site; 4] = [
        ("typed-array set", set.into(), "a.set(s)".into(), "obj.setAt('LEDGER', 'after', '1')".into()),
        ("BigInt read, obj.setAt", big.clone(), reads.clone(), format!("obj.setAt('LEDGER', 'after', {kind})")),
        ("BigInt read, obj.set", big.clone(), reads.clone(), format!("obj.set('after', {kind})")),
        ("BigInt read, log", big, reads, format!("log('reached-the-log ' + {kind})")),
    ];
    let mut fillers = Vec::new();
    for h in [false, true].into_iter().flat_map(|atomic| store_site_hosts(&js, atomic)) {
        for (i, site) in sites.iter().enumerate() {
            let at = format!("[{}] {}", h.name, site.0);
            assert_eq!(run_site(&h, &layer, site, 8).await, Fate::Completed, "{at}");
            if fillers.len() == i {
                fillers.push(filler_refused_at_site(&h, &layer, site).await);
            }
            for n in [fillers[i], fillers[i] - ROOM] {
                assert_eq!(run_site(&h, &layer, site, n).await, Fate::RefusedAtSite, "{at}, filler {n}");
            }
            eprintln!("{at}: refused at the site with filler {}", fillers[i]);
        }
    }
}
