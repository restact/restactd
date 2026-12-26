//! The host's MCP facet for HTTP-shaped verbs (ADR-0161 D15): `call_action` or `call_function` of an HTTP verb answers
//! with the verb's own response as the tool result, `_meta["restact/http-response"]` carries its status,
//! and a status of 400 or more is a tool error that opens with the draft's sentence.
//!
//! The verb is `examples/http-probe`, installed into the registry and the pre-instantiation cache as
//! `http_edge_tests` does (its ops ride in the tool's `input`). Every cell drives `POST /mcp` through the
//! real router, the way a client does. The process-isolation leg is not here: the facet harness is
//! in-process only, and `scripts/http-verbs-test.sh` owns the worker legs.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::http_probe::probe_bytes;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::*;
use crate::app_state::AppState;
use crate::http_verb::{HttpDecl, HttpVerbsConfig, Redirects};
use crate::tests::grants_tests::{token, uniq, SECRET};

const SHA: &str = "http-mcp-test:probe";
const LEAD_409: &str = "the verb answered 409; its content follows (the verb's own, not a refusal of the server)";
/// What the MCP request itself sends, and what an HTTP verb must never read back from it.
const MCP_ACCEPT: &str = "application/json, text/event-stream";

/// A host with the facet and the HTTP-verb switch on, and the probe deployed as `route` (an HTTP verb of
/// `kind`, owned by alice, allowed to answer these content types).
fn host_with_probe(route: &str, kind: &str) -> Arc<AppState> {
    host_with_probes(&[(route, kind)])
}

fn host_with_probes(routes: &[(&str, &str)]) -> Arc<AppState> {
    host_with_probes_as(routes, true)
}

/// `http` false deploys the probe as a plain verb (no `http` declaration) on the same host.
fn host_with_probes_as(routes: &[(&str, &str)], http: bool) -> Arc<AppState> {
    let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let (component, _census) =
        crate::compile_cache::load_component(None, &exec.ctx.engine, &probe_bytes()).expect("the probe is a component");
    let ip = exec.ctx.linker.instantiate_pre(&component).expect("the host defines every import the probe uses");
    let pre: VerbPre =
        Arc::new(PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("the probe implements the verb world"));
    exec.ctx.pre_cache.lock_safe().insert(SHA, pre, 0, &super::pre_cache::Key::Host);
    for (route, kind) in routes {
        let (object, verb) = route.split_once(':').expect("object:verb");
        exec.ctx.registry.insert(
            object,
            verb,
            DeployedVerb {
                call_owners: Default::default(),
                declared: Default::default(),
                owner_authored: false,
                code_writer: crate::registry::CodeWriter::NotOwner,
                anonymous_code: false,
                sha256: SHA.to_string(),
                kind: if *kind == "action" { VerbKind::Action } else { VerbKind::Function },
                limits: Limits::default(),
                imports: [
                    "rest-act:plugin/request@0.1.0",
                    "rest-act:plugin/response@0.1.0",
                    "rest-act:plugin/object@0.1.0",
                    "rest-act:plugin/compose@0.1.0",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect(),
                allowed_calls: Default::default(),
                action_calls: Default::default(),
                policy: Policy::default_for("alice"),
                granted_compose: true,
                granted_data: true,
                granted_event: false,
                granted_llm: false,
                source_media_type: "application/wasm".into(),
                source_sha256: None,
                produces: if http { None } else { Some("application/json".to_string()) },
                description: None,
                requires: Vec::new(),
                http: http.then(|| HttpDecl {
                    request_query: Vec::new(),
                    request_query_any: false,
                    request_headers: vec!["accept".to_string()],
                    produces: ["application/json", "text/plain", "image/png", "audio/mpeg", "application/octet-stream"]
                        .map(String::from)
                        .to_vec(),
                    redirects: Redirects::SameOrigin,
                    verify: None,
                }),
                schemas: Default::default(),
                data_properties: vec![],
                runs_as_owner: false,
                invoker_grant: false,
                invoker_via: Vec::new(),
                elevated: None,
                paused: false,
                code_fault: None,
                native: None,
            },
        );
    }
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.http_verbs = Some(HttpVerbsConfig::for_test(&["accept"], &[], false));
    st.mcp_enabled = true;
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

/// `tools/call` of `tool` as alice, over `POST /mcp` with the headers a Streamable HTTP client sends.
/// `ops` is the probe's script, sent as the tool's `input`.
async fn facet(st: &Arc<AppState>, tool: &str, route: &str, ops: &[Value]) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": {"route": route, "input": ops}}
    });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, MCP_ACCEPT)
        .header("mcp-protocol-version", "2025-11-25")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let v: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("a JSON-RPC answer: {e}: {}", String::from_utf8_lossy(&bytes)));
    assert!(v.get("error").is_none(), "a tool result, not a protocol error: {v}");
    v["result"].clone()
}

fn op_status(v: u16) -> Value {
    json!({"op": "set-status", "value": v})
}
fn op_header(n: &str, v: &str) -> Value {
    json!({"op": "set-header", "name": n, "value": v})
}
fn op_ctype(v: &str) -> Value {
    json!({"op": "set-content-type", "value": v})
}
fn op_body(v: &str) -> Value {
    json!({"op": "body", "value": v})
}

fn text_of(result: &Value, i: usize) -> &str {
    result["content"][i]["text"].as_str().unwrap_or_else(|| panic!("content[{i}] is text: {result}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_verb_called_by_the_wrong_tool_is_405_and_does_not_run() {
    let base = uniq("t2232");
    let (act, func) = (format!("{base}/m:act"), format!("{base}/m:fun"));
    let st = host_with_probes(&[(&act, "action"), (&func, "function")]);
    // Had the probe run, it would answer 418.
    let ops = [op_status(418)];
    for (tool, route, other) in [("call_function", &act, "call_action"), ("call_action", &func, "call_function")] {
        let r = facet(&st, tool, route, &ops).await;
        assert_eq!(r["isError"], true, "{r}");
        assert_eq!(r["structuredContent"]["status"], 405, "{tool}: {r}");
        assert_eq!(r["structuredContent"]["restact_code"], "method-not-allowed", "{tool}: {r}");
        assert!(r["structuredContent"]["detail"].as_str().is_some_and(|d| d.contains(other)), "{tool}: {r}");
        assert!(r["_meta"].get("restact/http-response").is_none(), "the verb answered nothing: {r}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_201_json_answer_is_the_envelope_with_its_location_and_http_response_meta() {
    let route = format!("{}/m:make", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r = facet(
        &st,
        "call_action",
        &route,
        &[op_status(201), op_header("Location", "/things/7"), op_ctype("application/json"), op_body(r#"{"id":7}"#)],
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 201, "location": "/things/7", "body": {"id": 7}}), "{r}");
    assert_eq!(text_of(&r, 0), "the verb answered 201; Location: /things/7", "{r}");
    assert_eq!(text_of(&r, 1), r#"{"id":7}"#, "the body follows as text: {r}");
    assert_eq!(
        r["_meta"]["restact/http-response"],
        json!({"status": 201, "location": "/things/7", "contentType": "application/json"}),
        "the verb's own status, Location and content type ride in _meta: {r}"
    );
}

/// A plain 200 gets the envelope too, never the bare body, and no `location` member without a Location.
#[tokio::test(flavor = "multi_thread")]
async fn a_200_json_answer_is_the_envelope_not_the_bare_body() {
    let route = format!("{}/m:ok", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_ctype("application/json"), op_body(r#"{"id":7}"#)]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 200, "body": {"id": 7}}), "{r}");
    assert!(text_of(&r, 0).starts_with("the verb answered 200"), "{r}");
    assert!(!text_of(&r, 0).contains("Location"), "no Location, none named: {r}");
    assert_eq!(r["_meta"]["restact/http-response"]["status"], 200, "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_text_answer_carries_its_body_as_a_string_in_the_envelope() {
    let route = format!("{}/m:txt", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_ctype("text/plain"), op_body("hello")]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 200, "body": "hello"}), "{r}");
    assert_eq!(text_of(&r, 1), "hello", "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_409_answer_is_a_tool_error_with_the_envelope_and_the_lead_sentence() {
    let route = format!("{}/m:clash", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r = facet(
        &st,
        "call_action",
        &route,
        &[op_status(409), op_ctype("application/json"), op_body(r#"{"restact_code":"conflict"}"#)],
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(text_of(&r, 0), LEAD_409, "{r}");
    assert_eq!(text_of(&r, 1), r#"{"restact_code":"conflict"}"#, "the verb's body follows as text: {r}");
    assert_eq!(
        r["structuredContent"],
        json!({"status": 409, "body": {"restact_code": "conflict"}}),
        "the server's envelope, the verb's body never in its place: {r}"
    );
    assert_eq!(r["_meta"]["restact/http-response"]["status"], 409, "{r}");
    assert_eq!(r["_meta"]["restact/http-response"]["contentType"], "application/json", "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plain_text_409_leads_with_the_same_sentence() {
    let route = format!("{}/m:clash", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r =
        facet(&st, "call_action", &route, &[op_status(409), op_ctype("text/plain"), op_body("already there")]).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(text_of(&r, 0), LEAD_409, "{r}");
    assert_eq!(text_of(&r, 1), "already there", "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 409, "body": "already there"}), "{r}");
}

/// The MCP request carried `Accept`; the verb is handed none of the request's own header fields. The
/// verb declares `accept`, so a facet that forwarded the request's headers would show it here; the leading text proves the verb ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_reading_accept_through_the_facet_sees_none_of_the_mcp_requests() {
    let route = format!("{}/m:peek", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r = facet(
        &st,
        "call_action",
        &route,
        &[op_ctype("text/plain"), op_body("accept=["), json!({"op": "header", "name": "accept"}), op_body("]")],
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    let t = r["structuredContent"]["body"].as_str().unwrap_or_else(|| panic!("a text body in the envelope: {r}"));
    assert!(t.starts_with("accept=["), "the verb ran and answered: {r}");
    assert!(
        !t.contains("event-stream") && !t.contains("application/json"),
        "the MCP request's Accept reached the verb: {t}"
    );
}

/// The control for the cell above: the same verb called over plain HTTP, sent an `Accept`, reads it, so
/// the facet's absence is the facet's doing and not a blanket refusal of `request.header`.
#[tokio::test(flavor = "multi_thread")]
async fn the_same_verb_over_http_reads_the_accept_it_was_sent() {
    let route = format!("{}/m:peek", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let ops = json!([
        {"op": "set-content-type", "value": "text/plain"},
        {"op": "body", "value": "accept=["},
        {"op": "header", "name": "accept"},
        {"op": "body", "value": "]"}
    ]);
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/{route}"))
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "text/plain, text/x-t15")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::from(serde_json::to_vec(&ops).unwrap()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let t = String::from_utf8_lossy(&bytes).into_owned();
    assert_eq!(t, "accept=[text/plain, text/x-t15]", "the verb read the request's Accept: {t}");
}

#[tokio::test(flavor = "multi_thread")]
async fn method_is_post_for_an_action_and_get_for_a_function_through_the_facet() {
    let (act, func) = (format!("{}/m:act", uniq("t10")), format!("{}/m:fun", uniq("t10")));
    let st = host_with_probes(&[(&act, "action"), (&func, "function")]);
    let ops = [op_ctype("text/plain"), json!({"op": "method"})];
    let r = facet(&st, "call_action", &act, &ops).await;
    assert_eq!(r["structuredContent"]["body"], "POST", "{r}");
    let r = facet(&st, "call_function", &func, &ops).await;
    assert_eq!(r["structuredContent"]["body"], "GET", "{r}");
}

/// A repeated member name is the facet's refusal to pick a reader for the body: `body` is the exact text,
/// never one parser's choice of the two values.
#[tokio::test(flavor = "multi_thread")]
async fn a_json_body_with_a_repeated_member_is_the_exact_text_in_the_envelope() {
    let route = format!("{}/m:dup", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let raw = r#"{"approved":false,"approved":true}"#;
    let r = facet(&st, "call_action", &route, &[op_ctype("application/json"), op_body(raw)]).await;
    assert_eq!(r["structuredContent"], json!({"status": 200, "body": raw}), "{r}");
    assert_eq!(text_of(&r, 1), raw, "{r}");
}

/// A plain verb on a host that serves HTTP verbs keeps the plain shape: no envelope, no lead, no `_meta`.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_verb_on_an_http_verb_host_keeps_the_plain_result() {
    let route = format!("{}/m:plain", uniq("t10"));
    let st = host_with_probes_as(&[(&route, "action")], false);
    let r = facet(&st, "call_action", &route, &[op_body(r#"{"id":7}"#)]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"id": 7}), "the bare object: {r}");
    assert_eq!(r["content"].as_array().map(Vec::len), Some(1), "{r}");
    assert_eq!(text_of(&r, 0), r#"{"id":7}"#, "{r}");
    assert!(r["_meta"].get("restact/http-response").is_none(), "{r}");
}

/// The server refuses a status the verb may not set: that is the server's problem, not the verb's content.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_status_stays_a_server_refusal_without_the_verb_lead_or_meta() {
    let route = format!("{}/m:teapot", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_status(418), op_ctype("text/plain"), op_body("x")]).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["restact_code"], "invalid-verb-response", "{r}");
    let blocks = r["content"].as_array().cloned().unwrap_or_default();
    assert!(blocks.iter().all(|b| !b["text"].as_str().unwrap_or("").starts_with("the verb answered")), "{r}");
    assert!(r["_meta"].get("restact/http-response").is_none(), "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_303_with_location_is_a_success_and_a_204_is_a_bare_status() {
    let (see, none) = (format!("{}/m:see", uniq("t10")), format!("{}/m:none", uniq("t10")));
    let st = host_with_probes(&[(&see, "action"), (&none, "action")]);
    let r = facet(&st, "call_action", &see, &[op_status(303), op_header("Location", "/things/7")]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(text_of(&r, 0), "the verb answered 303; Location: /things/7", "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 303, "location": "/things/7"}), "{r}");
    let r = facet(&st, "call_action", &none, &[op_status(204)]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 204}), "{r}");
    assert_eq!(r["content"].as_array().map(Vec::len), Some(1), "{r}");
    assert!(r["_meta"]["restact/http-response"].get("contentType").is_none(), "{r}");
}

/// No media type declared: the host's octet-stream fallback is not the verb's word, so `_meta` has no
/// `contentType` and a JSON-looking body is text in the envelope.
#[tokio::test(flavor = "multi_thread")]
async fn an_undeclared_media_type_carries_no_content_type_and_a_text_body() {
    let route = format!("{}/m:untyped", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_body(r#"{"id":7}"#)]).await;
    assert_eq!(r["structuredContent"], json!({"status": 200, "body": r#"{"id":7}"#}), "{r}");
    assert!(r["_meta"]["restact/http-response"].get("contentType").is_none(), "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_303_with_a_body_carries_location_and_body_in_the_envelope() {
    let route = format!("{}/m:seebody", uniq("t10"));
    let st = host_with_probe(&route, "action");
    let r = facet(
        &st,
        "call_action",
        &route,
        &[
            op_status(303),
            op_header("Location", "/things/7"),
            op_ctype("application/json"),
            op_body(r#"{"moved":true}"#),
        ],
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 303, "location": "/things/7", "body": {"moved": true}}), "{r}");
    assert_eq!(text_of(&r, 0), "the verb answered 303; Location: /things/7", "{r}");
}

// ---- A body that is not valid UTF-8 (ADR-0161 D15, the draft's facet section) ---------------------------
//
// `structuredContent.body` is absent, the bytes ride base64-encoded in a content item of their own after
// the lead sentence: image for `image/*`, audio for `audio/*`, else an embedded resource at the invoked
// route's URI. The text a lossy decode would have produced must appear nowhere.

fn op_hex(v: &str) -> Value {
    json!({"op": "body-hex", "value": v})
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The envelope of a binary answer: the status only, no `body`, and no content item made from a lossy decode.
fn assert_binary_envelope(r: &Value, status: u16, items: usize) {
    assert_eq!(r["structuredContent"], json!({"status": status}), "no `body` member for a body that is not UTF-8: {r}");
    assert_eq!(r["content"].as_array().map(Vec::len), Some(items), "the lead and one item for the bytes: {r}");
    assert!(
        r["content"].as_array().unwrap().iter().all(|b| !b.to_string().contains('\u{fffd}')),
        "a lossy decode of the bytes reached the result: {r}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_image_answer_is_an_image_item_with_the_exact_bytes() {
    let route = format!("{}/m:img", uniq("t16"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_ctype("image/png"), op_hex("89504e470d0a1a0aff00fe")]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_binary_envelope(&r, 200, 2);
    assert!(text_of(&r, 0).starts_with("the verb answered 200"), "{r}");
    assert_eq!(r["content"][1]["type"], "image", "{r}");
    assert_eq!(r["content"][1]["mimeType"], "image/png", "{r}");
    assert_eq!(
        r["content"][1]["data"],
        b64(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0x00, 0xfe]),
        "{r}"
    );
    assert_eq!(r["_meta"]["restact/http-response"]["contentType"], "image/png", "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_audio_answer_is_an_audio_item_with_the_exact_bytes() {
    let route = format!("{}/m:aud", uniq("t16"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_ctype("audio/mpeg"), op_hex("fffb9044c0")]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_binary_envelope(&r, 200, 2);
    assert_eq!(r["content"][1]["type"], "audio", "{r}");
    assert_eq!(r["content"][1]["mimeType"], "audio/mpeg", "{r}");
    assert_eq!(r["content"][1]["data"], b64(&[0xff, 0xfb, 0x90, 0x44, 0xc0]), "{r}");
}

/// Any other media type, and a non-UTF-8 body under a text type, is an embedded resource at the route's URI.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_answer_of_another_type_is_an_embedded_resource_at_the_route_uri() {
    let route = format!("{}/m:blob", uniq("t16"));
    let st = host_with_probe(&route, "action");
    for ct in ["application/octet-stream", "text/plain"] {
        let r = facet(&st, "call_action", &route, &[op_ctype(ct), op_hex("25504446ff00c3")]).await;
        assert_eq!(r["isError"], false, "[{ct}] {r}");
        assert_binary_envelope(&r, 200, 2);
        assert_eq!(r["content"][1]["type"], "resource", "[{ct}] {r}");
        let res = &r["content"][1]["resource"];
        assert_eq!(res["uri"], format!("http://localhost/act/{route}"), "[{ct}] the invoked route's URI: {r}");
        assert_eq!(res["mimeType"], ct, "[{ct}] {r}");
        assert_eq!(res["blob"], b64(&[0x25, 0x50, 0x44, 0x46, 0xff, 0x00, 0xc3]), "[{ct}] {r}");
        assert!(res.get("text").is_none(), "[{ct}] a blob, not text: {r}");
    }
}

/// No media type: the resource's `mimeType` is `application/octet-stream`, and `_meta` still names no type.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_answer_with_no_media_type_is_an_octet_stream_resource() {
    let route = format!("{}/m:untyped", uniq("t16"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_hex("ff00fe")]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_binary_envelope(&r, 200, 2);
    assert_eq!(r["content"][1]["type"], "resource", "{r}");
    assert_eq!(r["content"][1]["resource"]["mimeType"], "application/octet-stream", "{r}");
    assert_eq!(r["content"][1]["resource"]["blob"], b64(&[0xff, 0x00, 0xfe]), "{r}");
    assert!(r["_meta"]["restact/http-response"].get("contentType").is_none(), "{r}");
}

/// The binary item follows the lead at every status: a 409 is still a tool error with the lead sentence.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_409_is_a_tool_error_with_the_lead_and_the_binary_item() {
    let route = format!("{}/m:clashbin", uniq("t16"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_status(409), op_ctype("image/png"), op_hex("89ff00")]).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(text_of(&r, 0), LEAD_409, "{r}");
    assert_binary_envelope(&r, 409, 2);
    assert_eq!(r["content"][1]["type"], "image", "{r}");
    assert_eq!(r["content"][1]["data"], b64(&[0x89, 0xff, 0x00]), "{r}");
}

/// The control: valid UTF-8 is never base64-encoded, whatever the media type says, and keeps `body`.
#[tokio::test(flavor = "multi_thread")]
async fn a_valid_utf8_body_keeps_structured_body_and_a_text_item() {
    let route = format!("{}/m:utf8", uniq("t16"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_ctype("text/plain"), op_hex("68c3a96c6c6f")]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 200, "body": "h\u{e9}llo"}), "{r}");
    assert_eq!(r["content"].as_array().map(Vec::len), Some(2), "{r}");
    assert_eq!(text_of(&r, 1), "h\u{e9}llo", "{r}");
}

/// The draft keeps `body` and a text item for any UTF-8 answer, so a type that is not textual (an image type
/// over UTF-8 bytes) is not turned into a base64 item.
#[tokio::test(flavor = "multi_thread")]
async fn a_utf8_body_of_a_non_text_type_keeps_structured_body_and_a_text_item() {
    let route = format!("{}/m:utf8img", uniq("t16"));
    let st = host_with_probe(&route, "action");
    let r = facet(&st, "call_action", &route, &[op_ctype("image/png"), op_hex("68656c6c6f")]).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"], json!({"status": 200, "body": "hello"}), "{r}");
    assert_eq!(r["content"].as_array().map(Vec::len), Some(2), "{r}");
    assert_eq!(r["content"][1]["type"], "text", "{r}");
    assert_eq!(text_of(&r, 1), "hello", "{r}");
}
