//! HTTP-shaped Python verbs through the monty runner (ADR-0161 D16, Python): the `handle(input)`
//! contract in frame mode `0x03`, the `request` and `response` host dataclasses in both modes, and
//! the setter refusals naming the call as Python spells it (`response.set_status`).
//!
//! Each cell deploys a Python source verb through `POST /act/modules` on every store backend, with
//! the HTTP-verb switch on, then runs it through `Executor::invoke_http`; the cells at the end send
//! requests through the router to pin what a client sees. The runner is required, never skipped,
//! under `RESTACT_REQUIRE_PY=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::http_verb::frame::HttpOutcome;
use crate::http_verb::frame_tests::entry;
use crate::http_verb::HttpVerbsConfig;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq, Backend};
use crate::tests::sec_principal_tests::{build, Cfg};
use crate::wasm_exec::InvokeError;

const PY_RUNNER_REL: &str = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";

pub(crate) fn py_runner() -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PY_RUNNER_REL);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_PY").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_PY=1 but the runner is unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) runner unavailable: {}", p.display());
    None
}

pub(crate) fn open(store: Arc<dyn Store>, py: &str) -> Arc<AppState> {
    open_at(store, py, false)
}

fn open_at(store: Arc<dyn Store>, py: &str, atomic: bool) -> Arc<AppState> {
    let st = build(store, Cfg { mcp: true, atomic, ..Default::default() });
    crate::bootstrap::bootstrap_py_runner(&st, py);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-a", "x-b"], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

pub(crate) fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

/// Deploy `src` as a Python verb; `extra` is the rest of the query (kind, http, ...). A call tree runs every frame
/// under one wall, and the 2 s default 504s a composing cell on a loaded runner (restactd#2107), so a deploy that
/// names no `wall_ms` gets a generous one; none of these cells asserts timing.
pub(crate) async fn deploy(st: &Arc<AppState>, route: &str, extra: &str, src: &str) {
    let wall = if extra.contains("wall_ms=") { "" } else { "&wall_ms=30000" };
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?verb={route}&lang=text/x-python&{extra}{wall}"))
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "text/x-python")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::from(src.to_string()))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    assert_eq!(status, StatusCode::CREATED, "deploy {route}: {}", String::from_utf8_lossy(&bytes));
}

pub(crate) const HTTP_ACTION: &str = "kind=action&http=true&redirects=none";
pub(crate) const HTTP_FUNCTION: &str = "kind=function&http=true&redirects=none";

fn run(st: &Arc<AppState>, route: &str, method: &str, input: &str) -> Result<HttpOutcome, InvokeError> {
    st.exec.invoke_http(route, None, &alice(), input.as_bytes().to_vec(), entry(method))
}

fn ok(r: Result<HttpOutcome, InvokeError>, what: &str) -> HttpOutcome {
    r.unwrap_or_else(|e| panic!("{what}: expected an outcome, got {e:?}"))
}

/// The detail of a `500 invalid-verb-response`; any other result fails the cell.
fn refused(r: Result<HttpOutcome, InvokeError>, what: &str) -> String {
    match r {
        Err(InvokeError::Refused { code, detail }) => {
            assert_eq!(code, "invalid-verb-response", "{what}: {detail}");
            detail
        }
        // A runner's own refusal of a bad `handle` return arrives as the attested guest error.
        Err(InvokeError::Guest { code, message }) if code == "invalid-verb-response" => message,
        other => panic!("{what}: expected a refusal (invalid-verb-response), got {other:?}"),
    }
}

fn header_of<'a>(o: &'a HttpOutcome, name: &str) -> Option<&'a str> {
    o.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn body_of(o: &HttpOutcome) -> String {
    String::from_utf8_lossy(&o.body).into_owned()
}

/// A route that is unique per cell and backend, and the Python tier on that backend.
async fn with_verb(be: &Backend, tag: &str, extra: &str, src: &str) -> Option<(Arc<AppState>, String)> {
    let py = py_runner()?;
    let st = open(be.store.clone(), &py);
    let route = format!("{}:run", uniq(tag).replace('-', ""));
    deploy(&st, &route, extra, src).await;
    Some((st, route))
}

/// Run `cell` once per store backend, with the runner present.
macro_rules! each_backend {
    ($tag:expr, $extra:expr, $src:expr, |$st:ident, $route:ident, $be:ident| $body:block) => {{
        // The backend value owns a temp dir for the file store, so it outlives the cell body.
        for backend in backends() {
            let $be = backend.name;
            let Some(($st, $route)) = with_verb(&backend, $tag, $extra, $src).await else { return };
            $body
        }
    }};
}

// ---- handle(input): what it returns is the response ---------------------------------------------

/// `{status, headers, body}` is applied through the setters.
async fn a_handle_returning_status_headers_and_body_answers_them() {
    let src = "def handle(i):\n    return {'status': 201, 'headers': {'Location': '/x'}, 'body': 'ok'}\n";
    each_backend!("t13a", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(o.status, 201, "[{be}] the returned status");
        assert_eq!(header_of(&o, "location"), Some("/x"), "[{be}] the returned Location");
        assert_eq!(body_of(&o), "ok", "[{be}] the returned body");
    });
}

/// `handle` receives the request input the way `invoke` does.
async fn handle_receives_the_input() {
    let src = "def handle(i):\n    return {'body': 'got:' + i}\n";
    each_backend!("t13b", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", "payload"), be);
        assert_eq!(body_of(&o), "got:payload", "[{be}]");
    });
}

/// In frame mode `0x03` a `handle` wins over an `invoke` beside it.
async fn an_http_verb_with_both_runs_handle() {
    let src = "def handle(i):\n    return {'body': 'handle'}\n\ndef invoke(i):\n    return 'invoke'\n";
    each_backend!("t13c", HTTP_ACTION, src, |st, route, be| {
        assert_eq!(body_of(&ok(run(&st, &route, "POST", ""), be)), "handle", "[{be}]");
    });
}

/// Mode `0x01` never looks for `handle`: a non-HTTP verb with a function of that name runs `invoke`.
async fn a_non_http_verb_with_a_function_named_handle_still_runs_invoke() {
    let src = "def handle(i):\n    return 'handle'\n\ndef invoke(i):\n    return 'invoke'\n";
    each_backend!("t13d", "kind=action", src, |st, route, be| {
        let out = st.exec.invoke(&route, None, &alice(), Vec::new()).unwrap_or_else(|e| panic!("[{be}] {e:?}"));
        assert_eq!(String::from_utf8_lossy(&out), "invoke", "[{be}]");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handle_returning_input_verb_http_cases() {
    crate::tests::test_support::run_async_cases!(
        a_handle_returning_status_headers_and_body_answers_them,
        handle_receives_the_input,
        an_http_verb_with_both_runs_handle,
        a_non_http_verb_with_a_function_named_handle_still_runs_invoke,
    );
}

/// `None` counts as `{}`: a `handle` that only calls the setters works.
async fn a_handle_returning_none_after_set_status_answers_that_status() {
    let src = "def handle(i):\n    response.set_status(201)\n";
    each_backend!("t13e", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(o.status, 201, "[{be}]");
        assert!(o.body.is_empty(), "[{be}] None is an empty body: {:?}", body_of(&o));
    });
}

/// An unknown key is a loud refusal, so a misspelt member never passes silently.
async fn a_returned_key_outside_status_headers_body_is_refused_naming_it() {
    let src = "def handle(i):\n    return {'status_code': 201}\n";
    each_backend!("t13f", HTTP_ACTION, src, |st, route, be| {
        let d = refused(run(&st, &route, "POST", ""), be);
        assert!(d.contains("handle returned 'status_code'; its keys are status, headers, body"), "[{be}] {d}");
    });
}

/// A known key beside an unknown one is refused too: the keys must be a subset.
async fn a_valid_key_beside_an_unknown_one_is_refused() {
    let src = "def handle(i):\n    return {'status': 200, 'extra': 1}\n";
    each_backend!("t13g", HTTP_ACTION, src, |st, route, be| {
        let d = refused(run(&st, &route, "POST", ""), be);
        assert!(d.contains("handle returned 'extra'"), "[{be}] {d}");
    });
}

/// A return that is not a dict (and not `None`) is the same refusal, naming its type.
async fn a_handle_returning_a_non_dict_is_refused() {
    for (ret, ty) in [("'text'", "str"), ("[1, 2]", "list"), ("7", "int"), ("True", "bool")] {
        let src = format!("def handle(i):\n    return {ret}\n");
        each_backend!("t13h", HTTP_ACTION, &src, |st, route, be| {
            let d = refused(run(&st, &route, "POST", ""), be);
            assert!(
                d.contains("handle returned a") && d.contains(ty) && d.contains("return {status, headers, body}"),
                "[{be}] {ret}: {d}"
            );
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handle_returning_outside_beside_dict_cases() {
    crate::tests::test_support::run_async_cases!(
        a_handle_returning_none_after_set_status_answers_that_status,
        a_returned_key_outside_status_headers_body_is_refused_naming_it,
        a_valid_key_beside_an_unknown_one_is_refused,
        a_handle_returning_a_non_dict_is_refused,
    );
}

// ---- how a return meets the setters -------------------------------------------------------------

/// A returned `status` replaces an earlier `set_status`, as a later setter call does.
async fn a_returned_status_replaces_an_earlier_set_status() {
    let src = "def handle(i):\n    response.set_status(202)\n    return {'status': 201}\n";
    each_backend!("t13i", HTTP_ACTION, src, |st, route, be| {
        assert_eq!(ok(run(&st, &route, "POST", ""), be).status, 201, "[{be}]");
    });
}

/// An absent member leaves the earlier setter calls in force.
async fn an_absent_member_leaves_the_earlier_setter_calls_in_force() {
    let src = "def handle(i):\n    response.set_status(202)\n    response.set_header('Content-Language', 'en')\n    return {'body': 'x'}\n";
    each_backend!("t13j", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(o.status, 202, "[{be}] the status stays");
        assert_eq!(header_of(&o, "content-language"), Some("en"), "[{be}] the header stays");
        assert_eq!(body_of(&o), "x", "[{be}]");
    });
}

/// A returned header replaces an earlier setter's value for the same name, matched case-insensitively.
async fn a_returned_header_replaces_an_earlier_one_case_insensitively() {
    let src = "def handle(i):\n    response.set_header('Content-Language', 'en')\n    return {'headers': {'CONTENT-LANGUAGE': 'fr'}}\n";
    each_backend!("t13k", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(header_of(&o, "content-language"), Some("fr"), "[{be}]");
        assert_eq!(
            o.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("content-language")).count(),
            1,
            "[{be}] one field"
        );
    });
}

/// `content-type` in the returned headers goes to the content-type channel, not to a header field.
async fn a_returned_content_type_goes_to_the_content_type_channel() {
    let src = "def handle(i):\n    return {'headers': {'Content-Type': 'text/csv'}, 'body': 'a,b'}\n";
    each_backend!("t13l", &format!("{HTTP_ACTION}&http_produces=text/csv"), src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(o.content_type.as_deref(), Some("text/csv"), "[{be}]");
        assert!(header_of(&o, "content-type").is_none(), "[{be}] not a plain header field: {:?}", o.headers);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_returned_status_member_header_content_cases() {
    crate::tests::test_support::run_async_cases!(
        a_returned_status_replaces_an_earlier_set_status,
        an_absent_member_leaves_the_earlier_setter_calls_in_force,
        a_returned_header_replaces_an_earlier_one_case_insensitively,
        a_returned_content_type_goes_to_the_content_type_channel,
    );
}

/// `body` follows `invoke`'s return rules: a dict is JSON, `None` is empty.
async fn a_returned_body_follows_invokes_return_rules() {
    let src = "def handle(i):\n    return {'body': {'a': 1}}\n";
    each_backend!("t13m", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        let v: serde_json::Value =
            serde_json::from_slice(&o.body).unwrap_or_else(|e| panic!("[{be}] not JSON: {e}: {:?}", body_of(&o)));
        assert_eq!(v, serde_json::json!({"a": 1}), "[{be}]");
    });
    let src = "def handle(i):\n    return {'body': None}\n";
    each_backend!("t13m2", HTTP_ACTION, src, |st, route, be| {
        assert!(ok(run(&st, &route, "POST", ""), be).body.is_empty(), "[{be}]");
    });
}

// ---- refusals: a returned member passes the rules of the setter, and a refusal is sticky --------

/// Negative: a script cannot reach a status or header a setter would refuse by returning it.
async fn returned_members_a_setter_would_refuse_are_refused() {
    let cases = [
        ("status_401", "{'status': 401}"),
        ("status_500", "{'status': 500}"),
        ("set_cookie", "{'headers': {'Set-Cookie': 'a=b'}}"),
        ("external_location", "{'status': 201, 'headers': {'Location': 'https://evil.example/x'}}"),
        ("undeclared_type", "{'headers': {'Content-Type': 'text/html'}}"),
    ];
    for (label, ret) in cases {
        let src = format!("def handle(i):\n    return {ret}\n");
        each_backend!("t13n", HTTP_ACTION, &src, |st, route, be| {
            refused(run(&st, &route, "POST", ""), &format!("[{be}] {label}"));
        });
    }
}

/// A function may not answer 201, from a setter or from a return; an action may (control).
async fn a_function_returning_201_is_refused_and_an_action_is_not() {
    let src = "def handle(i):\n    return {'status': 201}\n";
    each_backend!("t13o", HTTP_FUNCTION, src, |st, route, be| {
        refused(run(&st, &route, "GET", ""), &format!("[{be}] function"));
    });
    each_backend!("t13o2", HTTP_ACTION, src, |st, route, be| {
        assert_eq!(ok(run(&st, &route, "POST", ""), be).status, 201, "[{be}] action");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_returned_body_setter_returning_cases() {
    crate::tests::test_support::run_async_cases!(
        a_returned_body_follows_invokes_return_rules,
        returned_members_a_setter_would_refuse_are_refused,
        a_function_returning_201_is_refused_and_an_action_is_not,
    );
}

/// M-8: a refused setter's detail names the call as Python spells it, never the JS or WIT spelling.
async fn a_refused_setter_names_the_python_spelling() {
    let cases = [
        (
            "set_status",
            "response.set_status(401)",
            "response.set_status",
            ["response.setStatus", "response.set-status"],
        ),
        (
            "set_header",
            "response.set_header('x-nope', 'v')",
            "response.set_header",
            ["response.setHeader", "response.set-header"],
        ),
        (
            "set_content_type",
            "response.set_content_type('text/html')",
            "response.set_content_type",
            ["response.setContentType", "response.set-content-type"],
        ),
    ];
    for (label, call, want, not) in cases {
        let src = format!("def handle(i):\n    {call}\n    return {{'body': 'unreached'}}\n");
        each_backend!("t13p", HTTP_ACTION, &src, |st, route, be| {
            let d = refused(run(&st, &route, "POST", ""), &format!("[{be}] {label}"));
            assert!(d.contains(want), "[{be}] {label}: the detail names {want}: {d}");
            for n in not {
                assert!(!d.contains(n), "[{be}] {label}: the detail must not use {n}: {d}");
            }
        });
    }
}

/// Controls for the cell above: the same setters with admitted values answer normally.
async fn admitted_setter_calls_answer_normally() {
    let src = "def handle(i):\n    response.set_status(201)\n    response.set_header('Content-Language', 'en')\n    response.set_content_type('text/csv')\n    return {'body': 'a,b'}\n";
    each_backend!("t13q", &format!("{HTTP_ACTION}&http_produces=text/csv"), src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(o.status, 201, "[{be}]");
        assert_eq!(header_of(&o, "content-language"), Some("en"), "[{be}]");
        assert_eq!(o.content_type.as_deref(), Some("text/csv"), "[{be}]");
    });
}

/// A refusal is sticky: a script that catches the exception still answers 500.
async fn a_caught_refusal_is_still_a_500() {
    let src = "def handle(i):\n    try:\n        response.set_status(401)\n    except Exception:\n        pass\n    return {'body': 'carried on'}\n";
    each_backend!("t13r", HTTP_ACTION, src, |st, route, be| {
        refused(run(&st, &route, "POST", ""), be);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_setter_calls_refusal_cases() {
    crate::tests::test_support::run_async_cases!(
        a_refused_setter_names_the_python_spelling,
        admitted_setter_calls_answer_normally,
        a_caught_refusal_is_still_a_500,
    );
}

/// Any call of `request` or `response` from a verb deployed without `http=true` ends the invocation as a trap,
/// caught or not. Control: the same verb without the call runs.
async fn a_global_call_in_a_non_http_verb_traps() {
    let calls = [
        "request.method()",
        "request.header('x-a')",
        "response.set_status(201)",
        "response.set_header('Content-Language', 'en')",
        "response.set_content_type('text/plain')",
    ];
    for (n, call) in calls.iter().enumerate() {
        let plain = format!("def invoke(i):\n    {call}\n    return 'RAN_OK'\n");
        let caught = format!("def invoke(i):\n    try:\n        {call}\n    except Exception:\n        return 'RAN_OK'\n    return 'RAN_OK'\n");
        for (label, src) in [("plain", plain), ("caught", caught)] {
            each_backend!(&format!("t13s{n}{}", &label[..1]), "kind=action", &src, |st, route, be| {
                match st.exec.invoke(&route, None, &alice(), Vec::new()) {
                    // The text is the operator's and the writer's; the answer's own detail is fixed (ADR-0214).
                    Err(InvokeError::VerbFailed(f)) if f.code() == "trap" => {
                        let m = f.log_text();
                        let name = call.split('(').next().unwrap_or(call);
                        assert!(!m.contains("RAN_OK"), "[{be}] {call} ({label}): {m}");
                        assert!(
                            m.contains(name) && m.contains("http=true") && !m.contains("backtrace"),
                            "[{be}] {call} ({label}): {m}"
                        );
                    }
                    other => panic!("[{be}] {call} ({label}): expected a trap, got {other:?}"),
                }
            });
        }
    }
}

/// Control: a verb that never touches either global runs.
async fn a_non_http_verb_that_touches_neither_global_still_runs() {
    each_backend!("t13s9", "kind=action", "def invoke(i):\n    return 'RAN_OK'\n", |st, route, be| {
        let out = st.exec.invoke(&route, None, &alice(), Vec::new()).unwrap_or_else(|e| panic!("[{be}] {e:?}"));
        assert_eq!(String::from_utf8_lossy(&out), "RAN_OK", "[{be}]");
    });
}

// ---- the request global ---------------------------------------------------------------------------

/// `request.method()` is the root frame's method.
async fn request_method_is_the_root_frames_method_in_a_python_http_verb() {
    let src = "def handle(i):\n    return {'body': request.method()}\n";
    each_backend!("t13t", HTTP_ACTION, src, |st, route, be| {
        assert_eq!(body_of(&ok(run(&st, &route, "POST", ""), be)), "POST", "[{be}]");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_global_call_http_root_cases() {
    crate::tests::test_support::run_async_cases!(
        a_global_call_in_a_non_http_verb_traps,
        a_non_http_verb_that_touches_neither_global_still_runs,
        request_method_is_the_root_frames_method_in_a_python_http_verb,
    );
}

/// An undeclared header name is `invalid-input` naming `request_headers`, and never a value.
async fn request_header_refuses_an_undeclared_name() {
    let src = "def handle(i):\n    return {'body': str(request.header('x-b'))}\n";
    each_backend!("t13u", &format!("{HTTP_ACTION}&request_headers=x-a"), src, |st, route, be| {
        let e = run(&st, &route, "POST", "").expect_err("an undeclared header name is refused");
        let s = format!("{e:?}");
        assert!(s.contains("invalid-input") && s.contains("request_headers"), "[{be}] {s}");
    });
}

// ---- shadowing ------------------------------------------------------------------------------------

/// A module-level assignment shadows the global, in both modes: the script's own value is what it
/// sees and no host call is made.
async fn a_module_level_assignment_shadows_the_global_in_both_modes() {
    let src =
        "response = 'mine'\nrequest = 'also mine'\n\ndef handle(i):\n    return {'body': response + '/' + request}\n";
    each_backend!("t13w", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(body_of(&o), "mine/also mine", "[{be}] mode 0x03");
        assert_eq!(o.status, 200, "[{be}] no setter ran");
    });
    let src = "response = 'mine'\nrequest = 'also mine'\n\ndef invoke(i):\n    return response + '/' + request\n";
    each_backend!("t13w2", "kind=action", src, |st, route, be| {
        let out = st.exec.invoke(&route, None, &alice(), Vec::new()).unwrap_or_else(|e| panic!("[{be}] {e:?}"));
        assert_eq!(String::from_utf8_lossy(&out), "mine/also mine", "[{be}] mode 0x01");
    });
}

// ---- an HTTP verb with no handle: invoke's return is a body -----------------------------------------

/// With no `handle`, `invoke` runs in mode `0x03` and its return keeps its plain meaning: a
/// response-shaped dict is a JSON body, never read as a response. The setters still work from it.
async fn an_http_verb_with_only_invoke_returns_a_body() {
    let src = "def invoke(i):\n    return {'status': 201, 'note': 1}\n";
    each_backend!("t13x", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(o.status, 200, "[{be}] invoke's return is never read as a response");
        let v: serde_json::Value = serde_json::from_slice(&o.body).expect("json body");
        assert_eq!(v, serde_json::json!({"status": 201, "note": 1}), "[{be}]");
    });
    let src = "def invoke(i):\n    response.set_status(201)\n    return 'x'\n";
    each_backend!("t13x2", HTTP_ACTION, src, |st, route, be| {
        let o = ok(run(&st, &route, "POST", ""), be);
        assert_eq!(o.status, 201, "[{be}]");
        assert_eq!(body_of(&o), "x", "[{be}]");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn request_header_refuses_level_verb_cases() {
    crate::tests::test_support::run_async_cases!(
        request_header_refuses_an_undeclared_name,
        a_module_level_assignment_shadows_the_global_in_both_modes,
        an_http_verb_with_only_invoke_returns_a_body,
    );
}

// ---- what a client sees ---------------------------------------------------------------------------

struct Out {
    status: StatusCode,
    headers: Vec<(String, String)>,
    text: String,
}

async fn post_route(st: &Arc<AppState>, route: &str) -> Out {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/{route}"))
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::from("{}"))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let headers = resp
        .headers()
        .iter()
        .map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Out { status, headers, text: String::from_utf8_lossy(&bytes).into_owned() }
}

/// Through the router: a `handle` return's status, header and body reach the client, and a bad
/// return is a 500 problem+json naming `invalid-verb-response`.
async fn a_client_sees_the_handle_return_and_a_bad_one_as_a_500() {
    let good = "def handle(i):\n    return {'status': 201, 'headers': {'Location': '/x'}, 'body': 'ok'}\n";
    each_backend!("t13y1", HTTP_ACTION, good, |st, route, be| {
        let o = post_route(&st, &route).await;
        assert_eq!(o.status, StatusCode::CREATED, "[{be}] {}", o.text);
        let loc = o.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case("location")).map(|(_, v)| v.as_str());
        assert_eq!(loc, Some("/x"), "[{be}] {:?}", o.headers);
        assert_eq!(o.text, "ok", "[{be}]");
    });
    let bad = "def handle(i):\n    return {'status_code': 201}\n";
    each_backend!("t13y2", HTTP_ACTION, bad, |st, route, be| {
        let o = post_route(&st, &route).await;
        assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "[{be}] {}", o.text);
        assert!(o.text.contains("invalid-verb-response") && o.text.contains("status_code"), "[{be}] {}", o.text);
        let ct = o.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.as_str());
        assert!(ct.is_some_and(|c| c.contains("problem+json")), "[{be}] {ct:?}");
    });
}

/// A key the script chose is echoed only when it is short and plain; a megabyte key is bounded.
async fn a_huge_returned_key_is_not_echoed() {
    let src = "def handle(i):\n    return {'k' * 1000000: 1}\n";
    each_backend!("t13z", HTTP_ACTION, src, |st, route, be| {
        let detail = refused(run(&st, &route, "POST", ""), be);
        assert!(detail.len() < 200, "[{be}] the detail is {} bytes", detail.len());
        assert!(detail.contains("(unprintable key)"), "[{be}] {detail}");
    });
}

// ---- request.header ----------------------------------------------------------------------------------

/// A declared header the request lacks reads `None`.
async fn a_declared_request_header_the_request_lacks_reads_none() {
    let src = "def handle(i):\n    return {'body': request.method() + ':' + str(request.header('x-a'))}\n";
    each_backend!("t15a", &format!("{HTTP_ACTION}&request_headers=x-a"), src, |st, route, be| {
        assert_eq!(body_of(&ok(run(&st, &route, "POST", ""), be)), "POST:None", "[{be}]");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_sees_returned_request_cases() {
    crate::tests::test_support::run_async_cases!(
        a_client_sees_the_handle_return_and_a_bad_one_as_a_500,
        a_huge_returned_key_is_not_echoed,
        a_declared_request_header_the_request_lacks_reads_none,
    );
}

async fn post_headers(st: &Arc<AppState>, route: &str, headers: &[(&str, &str)]) -> Out {
    let mut b = Request::builder()
        .method("POST")
        .uri(format!("/act/{route}"))
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")));
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from("{}")).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Out { status, headers: Vec::new(), text: String::from_utf8_lossy(&bytes).into_owned() }
}

/// Through the router a declared header is read, and an undeclared name escaping the verb answers 422.
async fn a_client_sent_header_is_read_when_declared_and_an_escaped_refusal_is_422() {
    let src = "def handle(i):\n    return {'body': 'v=' + str(request.header('X-A'))}\n";
    each_backend!("t15c", &format!("{HTTP_ACTION}&request_headers=x-a"), src, |st, route, be| {
        let o = post_headers(&st, &route, &[("x-a", "alpha")]).await;
        assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
        assert_eq!(o.text, "v=alpha", "[{be}]");
    });
    let src = "def handle(i):\n    return {'body': str(request.header('x-b'))}\n";
    each_backend!("t15d", &format!("{HTTP_ACTION}&request_headers=x-a"), src, |st, route, be| {
        let o = post_headers(&st, &route, &[("x-b", "nope")]).await;
        assert_eq!(o.status, StatusCode::UNPROCESSABLE_ENTITY, "[{be}] {}", o.text);
        assert!(o.text.contains("request_headers") && !o.text.contains("nope"), "[{be}] {}", o.text);
    });
}

/// A composed child declaring the same name reads none, and the root reads the value (the control).
async fn a_composed_child_declaring_the_same_name_reads_none_in_python() {
    for backend in backends() {
        let be = backend.name;
        let Some(py) = py_runner() else { return };
        let st = open(backend.store.clone(), &py);
        let u = uniq("t15e").replace('-', "");
        let (child, parent) = (format!("{u}c:run"), format!("{u}p:run"));
        let q = format!("{HTTP_ACTION}&request_headers=x-a");
        let fq = format!("{HTTP_FUNCTION}&request_headers=x-a");
        deploy(&st, &child, &fq, "def handle(i):\n    return {'body': str(request.header('x-a'))}\n\ndef invoke(i):\n    return str(request.header('x-a'))\n").await;
        let src = format!("def handle(i):\n    return {{'body': 'p=' + str(request.header('x-a')) + ';c=' + compose('{child}', '')}}\n");
        deploy(&st, &parent, &format!("{q}&calls={child}"), &src).await;
        let o = post_headers(&st, &parent, &[("x-a", "alpha")]).await;
        assert_eq!(o.status, StatusCode::OK, "[{be}] {}", o.text);
        assert!(o.text.contains("p=alpha"), "[{be}] control: {}", o.text);
        let tail = o.text.split(";c=").nth(1).unwrap_or_else(|| panic!("[{be}] {}", o.text));
        assert!(tail.contains("None") && !tail.contains("alpha"), "[{be}] the child reads none: {}", o.text);
    }
}

/// The callee frame's own declaration decides: a plain function composed from an HTTP root traps on its own
/// `request.method()`, while an HTTP function composed from a plain root reads its own method.
async fn the_callee_frames_own_declaration_decides_the_trap_in_python() {
    for backend in backends() {
        let be = backend.name;
        let Some(py) = py_runner() else { return };
        let st = open(backend.store.clone(), &py);
        let u = uniq("t15g").replace('-', "");
        let (plain, root) = (format!("{u}c:run"), format!("{u}p:run"));
        deploy(&st, &plain, "kind=function", "def invoke(i):\n    return request.method()\n").await;
        let src = format!("def handle(i):\n    return {{'body': 'c=' + compose('{plain}', '')}}\n");
        deploy(&st, &root, &format!("{HTTP_ACTION}&calls={plain}"), &src).await;
        match run(&st, &root, "POST", "") {
            // The root passes the callee's failure on, so the tree ends with that failure and its text.
            Err(InvokeError::VerbFailed(f)) if f.code() == "trap" => {
                let m = f.log_text();
                assert!(m.contains("request.method") && m.contains("http=true"), "[{be}] {m}")
            }
            other => panic!("[{be}] a plain callee's method() must trap the tree, got {other:?}"),
        }

        let (http_kid, plain_root) = (format!("{u}k:run"), format!("{u}r:run"));
        deploy(&st, &http_kid, HTTP_FUNCTION, "def handle(i):\n    return {'body': request.method()}\n").await;
        let src = format!("def invoke(i):\n    return 'c=' + compose('{http_kid}', '')\n");
        deploy(&st, &plain_root, &format!("kind=action&calls={http_kid}"), &src).await;
        let out =
            st.exec.invoke(&plain_root, None, &alice(), Vec::new()).unwrap_or_else(|e| panic!("[{be}] control: {e:?}"));
        assert!(String::from_utf8_lossy(&out).contains("c=GET"), "[{be}] control: {}", String::from_utf8_lossy(&out));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_sent_child_frames_cases() {
    crate::tests::test_support::run_async_cases!(
        a_client_sent_header_is_read_when_declared_and_an_escaped_refusal_is_422,
        a_composed_child_declaring_the_same_name_reads_none_in_python,
        the_callee_frames_own_declaration_decides_the_trap_in_python,
    );
}

/// A hook that a write in a Python HTTP verb fires reads none.
async fn a_lifecycle_hook_fired_by_a_python_http_verb_reads_none() {
    for backend in backends() {
        let be = backend.name;
        let Some(py) = py_runner() else { return };
        let st = open(backend.store.clone(), &py);
        let root = uniq("t15f").replace('-', "");
        let log = format!("{root}log");
        let q = format!("{HTTP_ACTION}&request_headers=x-a&object=allow&exec=public");
        let hook = format!("def invoke(i):\n    try:\n        v = str(request.header('x-a'))\n    except Exception:\n        v = 'ERR'\n    obj.set_at('{log}', 'seen', v)\n    return 'ok'\n");
        deploy(&st, &format!("{root}/%7Bid%7D:onCreate"), &q, &hook).await;
        let src = format!("def handle(i):\n    obj.set_at('{root}/w1', 'k', 'v')\n    return {{'body': 'self=' + str(request.header('x-a'))}}\n");
        let route = format!("{root}x:run");
        deploy(&st, &route, &q, &src).await;
        let o = post_headers(&st, &route, &[("x-a", "alpha")]).await;
        assert_eq!(o.text, "self=alpha", "[{be}] control: {}", o.text);
        let req = Request::builder()
            .method("GET")
            .uri(format!("/act/{log}"))
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
            .body(Body::empty())
            .expect("request");
        let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        assert_eq!(status, StatusCode::OK, "[{be}] the hook ran and logged (the intercept fired; a hook that did not fire logs `[hook ...] not fired: <reason>` on the host's stderr): {}", String::from_utf8_lossy(&bytes));
        let t = String::from_utf8_lossy(&bytes).into_owned();
        assert!(t.contains("None") && !t.contains("alpha") && !t.contains("ERR"), "[{be}] the hook read none: {t}");
    }
}

// ---- a trap ends only the trapping verb's invocation -----------------------------------------------------

/// The callee's own `request.method()` traps it; the calling verb catches the `trap` and answers.
async fn a_calling_verb_catches_a_callees_trap_in_python() {
    for backend in backends() {
        let be = backend.name;
        let Some(py) = py_runner() else { return };
        let st = open(backend.store.clone(), &py);
        let u = uniq("t17p").replace('-', "");
        let (kid, caller, bare) = (format!("{u}k:run"), format!("{u}c:run"), format!("{u}b:run"));
        deploy(&st, &kid, "kind=function", "def invoke(i):\n    return request.method()\n").await;
        let src = format!("def invoke(i):\n    try:\n        compose('{kid}', '')\n        c = 'returned'\n    except Exception as e:\n        c = str(e)\n    return 'CAUGHT:' + c\n");
        deploy(&st, &caller, &format!("kind=action&calls={kid}"), &src).await;
        let o = post_headers(&st, &caller, &[]).await;
        assert_eq!(o.status, StatusCode::OK, "[{be}] a caller that catches the callee's trap answers: {}", o.text);
        assert!(
            o.text.contains("CAUGHT:") && o.text.contains("trap") && !o.text.contains("returned"),
            "[{be}] the caught code is trap: {}",
            o.text
        );
        // An uncaught callee trap is the caller's trap, so the catch above is what saved the invocation.
        let src = format!("def invoke(i):\n    return 'RAN_OK ' + compose('{kid}', '')\n");
        deploy(&st, &bare, &format!("kind=action&calls={kid}"), &src).await;
        let o = post_headers(&st, &bare, &[]).await;
        assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "[{be}] {}", o.text);
        assert!(o.text.contains("trap") && !o.text.contains("RAN_OK"), "[{be}] {}", o.text);
    }
}

/// The trap discards the callee's frame, never the caller's, at both consistency levels. The control callee makes
/// the same write without the call, so the missing `k` is the trap's discard.
async fn a_caught_callee_trap_keeps_the_callers_writes_in_python() {
    for backend in backends() {
        for atomic in [false, true] {
            let Some(py) = py_runner() else { return };
            let st = open_at(backend.store.clone(), &py, atomic);
            for (label, kid_src, want_k) in [
                ("trapping callee", "def invoke(i):\n    obj.set('k', 'v')\n    return request.method()\n", false),
                ("control callee", "def invoke(i):\n    obj.set('k', 'v')\n    return 'ok'\n", true),
            ] {
                let be = format!("{}/{}/{label}", backend.name, if atomic { "atomic" } else { "default" });
                let ns = uniq("t17q").replace('-', "");
                deploy(&st, &format!("{ns}/%7Bid%7D:kid"), "kind=action&object=allow", kid_src).await;
                // The edge is the concrete object: `{id}` in a declared edge names a literal object.
                let src = format!("def invoke(i):\n    obj.set('mark', '1')\n    try:\n        compose('{ns}/o1:kid', '')\n    except Exception as e:\n        return 'caught:' + str(e)\n    return 'returned'\n");
                deploy(
                    &st,
                    &format!("{ns}/%7Bid%7D:run"),
                    &format!("kind=action&object=allow&calls={ns}/o1:kid"),
                    &src,
                )
                .await;
                let o = post_headers(&st, &format!("{ns}/o1:run"), &[]).await;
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
                let req = Request::builder()
                    .method("GET")
                    .uri(format!("/act/{ns}/o1"))
                    .header(header::HOST, "localhost")
                    .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
                    .body(Body::empty())
                    .expect("request");
                let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
                assert_eq!(resp.status(), StatusCode::OK, "[{be}] the object exists");
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                let t = String::from_utf8_lossy(&bytes).into_owned();
                assert!(t.contains("mark"), "[{be}] the caller's write survived: {t}");
                assert_eq!(t.contains("\"k\""), want_k, "[{be}] the callee's write: {t}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lifecycle_hook_verb_callee_cases() {
    crate::tests::test_support::run_async_cases!(
        a_lifecycle_hook_fired_by_a_python_http_verb_reads_none,
        a_calling_verb_catches_a_callees_trap_in_python,
        a_caught_callee_trap_keeps_the_callers_writes_in_python,
    );
}

// ---- relative Location (`verb-relative-location`) and the function api_root() (`host-api-root`) ----

/// A relative Location is resolved against the route's URL and the resolved value is what the client gets.
async fn a_python_relative_location_is_resolved_and_the_resolved_value_is_sent() {
    for (value, want) in [("orders/17", "/act/orders/17"), ("./orders:view", "/act/orders:view"), ("../../x", "/x")] {
        let src = format!(
            "def handle(i):\n    return {{'status': 201, 'headers': {{'Location': '{value}'}}, 'body': 'ok'}}\n"
        );
        each_backend!("t13r1", HTTP_ACTION, &src, |st, route, be| {
            let o = post_route(&st, &route).await;
            assert_eq!(o.status, StatusCode::CREATED, "[{be}] {value}: {}", o.text);
            let loc = o.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case("location")).map(|(_, v)| v.as_str());
            assert_eq!(loc, Some(want), "[{be}] {value}: {:?}", o.headers);
        });
    }
}

async fn a_python_relative_location_the_rules_refuse_is_a_500_naming_the_dot_slash_form() {
    let src = "def handle(i):\n    return {'status': 201, 'headers': {'Location': 'orders:view'}}\n";
    each_backend!("t13r2", HTTP_ACTION, src, |st, route, be| {
        let o = post_route(&st, &route).await;
        assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "[{be}] {}", o.text);
        assert!(o.text.contains("invalid-verb-response") && o.text.contains("./"), "[{be}] {}", o.text);
        assert!(!o.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("location")), "[{be}] {:?}", o.headers);
    });
    let src = "def handle(i):\n    return {'status': 201, 'headers': {'Location': '..//evil.example/'}}\n";
    each_backend!("t13r3", HTTP_ACTION, src, |st, route, be| {
        let o = post_route(&st, &route).await;
        assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "[{be}] {}", o.text);
        assert!(!o.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("location")), "[{be}] {:?}", o.headers);
    });
}

/// `api_root()` is `/act` in a function, an action and a composed child of verbs deployed without `http=true`.
async fn api_root_is_act_in_plain_python_verbs() {
    let read = "def invoke(i):\n    return api_root()\n";
    each_backend!("t13r4", "kind=function", read, |st, function, be| {
        let call = |route: &str| {
            let out = st.exec.invoke(route, None, &alice(), Vec::new()).unwrap_or_else(|e| panic!("[{be}] {e:?}"));
            String::from_utf8_lossy(&out).into_owned()
        };
        assert!(call(&function).contains("/act"), "[{be}] function");
        let action = format!("{}:run", uniq("t13r5").replace('-', ""));
        deploy(&st, &action, "kind=action", read).await;
        assert!(call(&action).contains("/act"), "[{be}] action");
        let parent = format!("{}:run", uniq("t13r6").replace('-', ""));
        let src = format!("def invoke(i):\n    return 'p=' + api_root() + ';c=' + compose('{function}', '')\n");
        deploy(&st, &parent, &format!("kind=action&calls={function}"), &src).await;
        let out = call(&parent);
        assert!(out.contains("p=/act;c=") && out.matches("/act").count() == 2, "[{be}] composed: {out}");
    });
}

/// The same in an HTTP verb's root frame and in its composed child.
async fn api_root_is_act_in_an_http_python_verb_and_its_composed_child() {
    let src = "def handle(i):\n    return {'body': api_root()}\n";
    each_backend!("t13r7", HTTP_ACTION, src, |st, route, be| {
        assert_eq!(body_of(&ok(run(&st, &route, "POST", ""), be)), "/act", "[{be}]");
    });
    let kid = "def invoke(i):\n    return api_root()\n";
    each_backend!("t13r8", HTTP_FUNCTION, kid, |st, kid_route, be| {
        let parent = format!("{}:run", uniq("t13r9").replace('-', ""));
        let src = format!("def handle(i):\n    return {{'body': api_root() + ';' + compose('{kid_route}', '')}}\n");
        deploy(&st, &parent, &format!("{HTTP_ACTION}&calls={kid_route}"), &src).await;
        let body = body_of(&ok(run(&st, &parent, "POST", ""), be));
        assert!(body.starts_with("/act;") && body.matches("/act").count() == 2, "[{be}] {body}");
    });
}

/// `request` has no api_root: calling it is an ordinary script error, not a trap.
async fn request_api_root_is_a_python_script_error() {
    let src = "def invoke(i):\n    request.api_root()\n    return 'RAN_OK'\n";
    each_backend!("t13r10", "kind=action", src, |st, route, be| {
        let err = st.exec.invoke(&route, None, &alice(), Vec::new()).expect_err("the old name is unknown");
        let (status, code, detail) = crate::http_util::invoke_error_parts(err);
        assert_eq!((status.as_u16(), code.as_str()), (422, "script-error"), "[{be}] {detail}");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn relative_location_and_api_root_cases() {
    crate::tests::test_support::run_async_cases!(
        a_python_relative_location_is_resolved_and_the_resolved_value_is_sent,
        a_python_relative_location_the_rules_refuse_is_a_500_naming_the_dot_slash_form,
        api_root_is_act_in_plain_python_verbs,
        api_root_is_act_in_an_http_python_verb_and_its_composed_child,
        request_api_root_is_a_python_script_error,
    );
}
