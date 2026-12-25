//! The facet's six tools: the listing and its annotations, the two call tools and their wrong-kind
//! refusal, the server-provided `seal` verb staying off the facet, and `get_operation`.
//! Every cell drives `POST /mcp` through the real router.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::Policy;
use crate::store::MemStore;
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::{NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

const SIX: [&str; 6] = ["call_function", "call_action", "get_operation", "list_verbs", "list_objects", "get_object"];
const MOUNT: &str = "ws/{ws}/secrets/{name}";

/// Runs of each counted native verb.
#[derive(Default)]
struct Runs {
    function: Arc<AtomicUsize>,
    action: Arc<AtomicUsize>,
    owned_function: Arc<AtomicUsize>,
    owned_action: Arc<AtomicUsize>,
    seal_action: Arc<AtomicUsize>,
    off_mount: Arc<AtomicUsize>,
}

fn total(c: &Arc<AtomicUsize>) -> usize {
    c.load(Ordering::SeqCst)
}

fn counting(c: &Arc<AtomicUsize>) -> NativeHandler {
    let c = c.clone();
    Arc::new(move |ctx| {
        c.fetch_add(1, Ordering::SeqCst);
        let input: Value = serde_json::from_slice(ctx.input()).unwrap_or(Value::Null);
        Ok(serde_json::to_vec(&json!({"ran": true, "input": input})).unwrap())
    })
}

struct Host {
    st: Arc<AppState>,
    runs: Runs,
    /// Releases `op:slow`.
    release: std::sync::mpsc::Sender<()>,
}

fn host(authed: bool, mount: bool) -> Host {
    host_with(authed, mount, false)
}

fn host_with(authed: bool, mount: bool, pinned: bool) -> Host {
    let runs = Runs::default();
    let exec = {
        let mut e = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
        if mount {
            e.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        }
        e
    };
    let reg = |route: &str, kind: VerbKind, policy: Policy, h: NativeHandler| {
        let mut spec = NativeVerbSpec::new(kind, policy);
        spec.produces = Some("application/json".into());
        exec.register_native_verb(route, spec, h);
    };
    let public = || Policy::default_for("anonymous");
    let owned = || Policy {
        owner: "alice".into(),
        read: vec![crate::policy::Subject::Public],
        execute: vec![crate::policy::Subject::Owner],
        write: vec![crate::policy::Subject::Owner],
    };
    reg("k:fun", VerbKind::Function, public(), counting(&runs.function));
    reg("k:act", VerbKind::Action, public(), counting(&runs.action));
    reg("own:fun", VerbKind::Function, owned(), counting(&runs.owned_function));
    reg("own:act", VerbKind::Action, owned(), counting(&runs.owned_action));
    reg("ws/{ws}/secrets/{name}:seal", VerbKind::Action, public(), counting(&runs.seal_action));
    reg("ws/{ws}/notes/{name}:seal", VerbKind::Action, public(), counting(&runs.off_mount));
    reg("ws/{ws}/secrets/{name}:peek", VerbKind::Function, public(), counting(&Arc::default()));

    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    reg(
        "op:slow",
        VerbKind::Action,
        public(),
        Arc::new(move |_ctx| {
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(20));
            Ok(b"{\"slow\":true}".to_vec())
        }),
    );
    reg("op:done", VerbKind::Action, public(), Arc::new(|_ctx| Ok(b"{\"finished\":true}".to_vec())));
    reg(
        "op:fail",
        VerbKind::Action,
        public(),
        Arc::new(|_ctx| Err(InvocationError { code: "invalid-input".into(), message: "OP-FAILED".into() })),
    );

    if pinned {
        exec.pin_secret_seal(MOUNT);
    }

    let jwt = authed.then(|| SECRET.to_vec());
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), jwt, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = true;
    if mount {
        st.secrets_mount = Some(MOUNT.to_string());
    }
    Host { st: Arc::new(st), runs, release }
}

async fn request(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    fields: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json");
    if uri == "/mcp" {
        b = b
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25");
    }
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (k, v) in fields {
        b = b.header(*k, *v);
    }
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(body).unwrap()).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// One `tools/call`: the whole JSON-RPC answer.
async fn tool_with(st: &Arc<AppState>, tok: Option<&str>, fields: &[(&str, &str)], name: &str, args: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}});
    let (status, _, v) = request(st, "POST", "/mcp", tok, fields, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{name}: {v}");
    v
}

async fn tool(st: &Arc<AppState>, tok: Option<&str>, name: &str, args: Value) -> Value {
    tool_with(st, tok, &[], name, args).await
}

async fn list_tools(st: &Arc<AppState>, tok: Option<&str>) -> Vec<Value> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    let (status, _, v) = request(st, "POST", "/mcp", tok, &[], Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v["result"]["tools"].as_array().unwrap_or_else(|| panic!("tools: {v}")).clone()
}

fn ok<'a>(v: &'a Value, what: &str) -> &'a Value {
    assert_eq!(v["result"]["isError"], false, "{what}: {v}");
    &v["result"]["structuredContent"]
}

fn problem<'a>(v: &'a Value, status: u16, code: &str, what: &str) -> &'a Value {
    assert_eq!(v["result"]["isError"], true, "{what}: want a tool error: {v}");
    let p = &v["result"]["structuredContent"];
    assert_eq!((p["status"].as_u64(), p["restact_code"].as_str()), (Some(status.into()), Some(code)), "{what}: {v}");
    p
}

// ---- tools/list -----------------------------------------------------------------------------

#[tokio::test]
async fn the_tool_list_is_exactly_the_six_tools_in_order() {
    let h = host(false, false);
    let names: Vec<String> =
        list_tools(&h.st, None).await.iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, SIX);
}

/// `invoke_verb` has no alias: it is answered as any unknown tool and runs nothing.
#[tokio::test]
async fn invoke_verb_is_an_unknown_tool_and_runs_nothing() {
    let h = host(false, false);
    for route in ["k:act", "k:fun"] {
        let v = tool(&h.st, None, "invoke_verb", json!({"route": route})).await;
        assert_eq!(v["error"]["code"], -32602, "{v}");
        assert!(v["error"]["message"].as_str().is_some_and(|m| m.contains("unknown tool")), "{v}");
        assert!(v.get("result").is_none(), "{v}");
    }
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (0, 0));
}

#[tokio::test]
async fn only_call_action_is_not_annotated_read_only_and_it_makes_no_destructive_claim() {
    let h = host(false, false);
    let tools = list_tools(&h.st, None).await;
    for name in SIX {
        let t = tools.iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("no tool {name}: {tools:?}"));
        let a = &t["annotations"];
        if name == "call_action" {
            assert_ne!(a["readOnlyHint"], true, "{t}");
            assert!(a.get("destructiveHint").is_none(), "no destructiveHint at all: {t}");
        } else {
            assert_eq!(a["readOnlyHint"], true, "{name}: {t}");
        }
    }
}

#[tokio::test]
async fn the_call_tools_take_route_and_input_and_get_operation_takes_one_name() {
    let h = host(false, false);
    let tools = list_tools(&h.st, None).await;
    let schema = |name: &str| {
        tools.iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("no tool {name}"))["inputSchema"].clone()
    };
    let keys = |s: &Value| -> Vec<String> {
        let mut k: Vec<String> = s["properties"].as_object().expect("properties").keys().cloned().collect();
        k.sort();
        k
    };
    for name in ["call_function", "call_action"] {
        let s = schema(name);
        assert_eq!(s["required"], json!(["route"]), "{name}: {s}");
        assert_eq!(keys(&s), ["input", "route"], "{name}: {s}");
    }
    let s = schema("get_operation");
    assert_eq!(s["required"], json!(["name"]), "{s}");
    assert_eq!(keys(&s), ["name"], "{s}");
}

// ---- call_function / call_action -------------------------------------------------------------

#[tokio::test]
async fn each_call_tool_runs_a_verb_of_its_own_kind_with_its_input() {
    let h = host(false, false);
    let v = tool(&h.st, None, "call_function", json!({"route": "k:fun", "input": {"n": 1}})).await;
    assert_eq!(ok(&v, "function"), &json!({"ran": true, "input": {"n": 1}}));
    let v = tool(&h.st, None, "call_action", json!({"route": "/k:act", "input": {"n": 2}})).await;
    assert_eq!(ok(&v, "action"), &json!({"ran": true, "input": {"n": 2}}));
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (1, 1));
}

fn assert_wrong_kind(v: &Value, other: &str, what: &str) {
    let p = problem(v, 405, "method-not-allowed", what);
    assert!(p["detail"].as_str().is_some_and(|d| d.contains(other)), "{what}: the detail names {other}: {v}");
}

#[tokio::test]
async fn a_call_tool_of_the_wrong_kind_is_405_naming_the_other_tool_and_runs_nothing() {
    let h = host(false, false);
    let v = tool(&h.st, None, "call_function", json!({"route": "k:act"})).await;
    assert_wrong_kind(&v, "call_action", "call_function of an action");
    let v = tool(&h.st, None, "call_action", json!({"route": "k:fun"})).await;
    assert_wrong_kind(&v, "call_function", "call_action of a function");
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (0, 0), "neither handler ran");
    // Control: the same routes run through the right tool.
    ok(&tool(&h.st, None, "call_action", json!({"route": "k:act"})).await, "control action");
    ok(&tool(&h.st, None, "call_function", json!({"route": "k:fun"})).await, "control function");
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (1, 1));
}

/// The kind is checked before policy: a caller the verb refuses still gets `405`, not `401`/`403`.
#[tokio::test]
async fn a_wrong_kind_call_is_refused_before_the_verbs_policy() {
    let h = host(true, false);
    let bob = token("bob");
    for (who, tok, refused_status, refused_code) in
        [("bob", Some(bob.as_str()), 403, "forbidden"), ("anonymous", None, 401, "unauthorized")]
    {
        let v = tool(&h.st, tok, "call_function", json!({"route": "own:act"})).await;
        assert_wrong_kind(&v, "call_action", who);
        let v = tool(&h.st, tok, "call_action", json!({"route": "own:fun"})).await;
        assert_wrong_kind(&v, "call_function", who);
        // Control: the right tool meets the policy.
        let v = tool(&h.st, tok, "call_action", json!({"route": "own:act"})).await;
        problem(&v, refused_status, refused_code, who);
        let v = tool(&h.st, tok, "call_function", json!({"route": "own:fun"})).await;
        problem(&v, refused_status, refused_code, who);
    }
    assert_eq!((total(&h.runs.owned_function), total(&h.runs.owned_action)), (0, 0));
}

#[tokio::test]
async fn a_route_that_does_not_resolve_is_404_from_either_call_tool() {
    let h = host(false, false);
    for name in ["call_function", "call_action"] {
        let v = tool(&h.st, None, name, json!({"route": "nope:nope"})).await;
        problem(&v, 404, "verb-not-deployed", name);
    }
}

/// A route whose path the HTTP edge refuses before it looks a verb up gets the same problem from either call tool,
/// and the refusal of a path segment does not repeat the route.
#[tokio::test]
async fn a_route_the_http_edge_refuses_by_its_path_gets_the_same_problem_from_either_call_tool() {
    let h = host(false, false);
    let long = format!("{}:fun", "p".repeat(crate::wasm_exec::MAX_OBJECT_PATH_BYTES + 1));
    let (bad, nested) = ((400, "invalid-input"), (501, "unsupported-feature"));
    for (route, (status, code)) in [
        ("zq7mark/@x:fun", bad),
        ("@zq7mark/x:fun", bad),
        ("@zq7mark/:fun", bad),
        ("zq7mark/./x:fun", bad),
        ("zq7mark/../x:fun", bad),
        ("zq7mark/..:fun", bad),
        ("zq7mark/../x", bad),
        (long.as_str(), bad),
        ("zq7mark:fun:fun", nested),
        ("zq7mark:fun/x:fun", nested),
        // `k:fun` and `k:act` are deployed: the ancestor walk would reach them from here.
        ("k/zq7mark:b:fun", nested),
        ("k/zq7mark:b:act", nested),
        // The segment rule comes before the second verb's.
        ("zq7mark/@x:fun:fun", bad),
        ("zq7mark/..:fun:fun", bad),
        ("zq7mark/.:fun:fun", bad),
        ("zq7mark/b:fun:fun", nested),
    ] {
        for (name, method) in [("call_function", "GET"), ("call_action", "POST")] {
            let (s, _, http) = request(&h.st, method, &format!("/act/{route}"), None, &[], None).await;
            assert_eq!((s.as_u16(), http["restact_code"].as_str()), (status, Some(code)), "{method} {route}: {http}");
            let v = tool(&h.st, None, name, json!({"route": route})).await;
            let p = problem(&v, status, code, &format!("{name} {route}"));
            for member in ["title", "detail", "restact_verb"] {
                assert_eq!(p[member], http[member], "{name} {route}: {member}");
            }
            assert!(!v.to_string().contains("zq7mark"), "{name} {route}: the refusal repeats the route: {v}");
        }
    }
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (0, 0), "a refused route ran a verb");
    // Control: one verb below the object is served by both.
    for (route, name, method) in [("k/b:fun", "call_function", "GET"), ("k/b:act", "call_action", "POST")] {
        let (s, _, http) = request(&h.st, method, &format!("/act/{route}"), None, &[], None).await;
        assert_eq!((s, http["ran"].as_bool()), (StatusCode::OK, Some(true)), "{method} {route}: {http}");
        let v = tool(&h.st, None, name, json!({"route": route})).await;
        assert_eq!(ok(&v, route)["ran"], true, "{name} {route}");
    }
    // Control: dots inside a name are an ordinary route.
    let v = tool(&h.st, None, "call_function", json!({"route": "a/..b/c.d:fun"})).await;
    problem(&v, 404, "verb-not-deployed", "dotted name");
}

#[tokio::test]
async fn call_function_takes_a_write_scope() {
    let h = host(false, false);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "call_function", "arguments": {"route": "k:fun"}}});
    let (_, fields, v) = request(&h.st, "POST", "/mcp", None, &[(crate::write_scope::FIELD, "none")], Some(body)).await;
    ok(&v, "call_function with a scope");
    assert_eq!(fields.get(crate::write_scope::FIELD).and_then(|f| f.to_str().ok()), Some("none"), "echoed");
}

/// The facet does not pass `Prefer` on, so no facet call starts an operation.
#[tokio::test]
async fn call_action_with_prefer_respond_async_answers_the_result_and_starts_no_operation() {
    let h = host(false, false);
    let v = tool_with(&h.st, None, &[("prefer", "respond-async")], "call_action", json!({"route": "k:act"})).await;
    assert_eq!(ok(&v, "call_action")["ran"], true);
    assert_eq!(total(&h.runs.action), 1);
    let (s, _, list) = request(&h.st, "GET", "/operations", None, &[], None).await;
    assert_eq!((s, list["operations"].as_array().map(Vec::len)), (StatusCode::OK, Some(0)), "{list}");
    // Control: the same field on the HTTP plane does start one, and the list shows it.
    let (s, _, _) = request(&h.st, "POST", "/act/k:act", None, &[("prefer", "respond-async")], Some(json!({}))).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let (_, _, list) = request(&h.st, "GET", "/operations", None, &[], None).await;
    assert_eq!(list["operations"].as_array().map(Vec::len), Some(1), "{list}");
}

// ---- seal ------------------------------------------------------------------------------------

async fn listed_routes(st: &Arc<AppState>) -> Vec<String> {
    let v = tool(st, None, "list_verbs", json!({})).await;
    ok(&v, "list_verbs")["verbs"]
        .as_array()
        .expect("verbs")
        .iter()
        .map(|e| e["route"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn seal_on_the_secrets_mount_is_not_listed() {
    let h = host(false, true);
    let routes = listed_routes(&h.st).await;
    assert!(!routes.iter().any(|r| r == "ws/{id}/secrets/{id}:seal"), "seal is hidden: {routes:?}");
    // Control: another verb on the mount.
    assert!(routes.iter().any(|r| r == "ws/{id}/secrets/{id}:peek"), "{routes:?}");
}

/// Refused `403` through either tool, before the wrong-kind check, and the verb never runs.
#[tokio::test]
async fn seal_on_the_secrets_mount_is_forbidden_through_either_call_tool() {
    let h = host(false, true);
    for route in ["ws/a/secrets/k:seal", "/ws/a/secrets/k:seal"] {
        for name in ["call_action", "call_function"] {
            let v = tool(&h.st, None, name, json!({"route": route, "input": {"value": "s3cr3t"}})).await;
            problem(&v, 403, "forbidden", &format!("{name} {route}"));
            assert!(!v.to_string().contains("s3cr3t"), "the input is not echoed: {v}");
        }
    }
    assert_eq!(total(&h.runs.seal_action), 0, "the seal handler never ran");
    // Control: the handler is reachable through the executor, so the zero above means the facet ran nothing.
    let anyone = crate::auth::Principal::default();
    h.st.exec.invoke("ws/a/secrets/k:seal", Some(VerbKind::Action), &anyone, b"{}".to_vec()).expect("stand-in runs");
    assert_eq!(total(&h.runs.seal_action), 1);
    // The HTTP plane answers `seal` itself, so `{}` is a bad seal body and no stored verb runs.
    let (s, _, v) = request(&h.st, "POST", "/act/ws/a/secrets/k:seal", None, &[], Some(json!({}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(total(&h.runs.seal_action), 1);
}

/// The same refusals with the server's own `seal` pinned over the mount.
#[tokio::test]
async fn the_pinned_seal_is_neither_listed_nor_callable_at_the_facet() {
    let h = host_with(false, true, true);
    let routes = listed_routes(&h.st).await;
    assert!(!routes.iter().any(|r| r == "ws/{id}/secrets/{id}:seal"), "seal is hidden: {routes:?}");
    for name in ["call_action", "call_function"] {
        let v = tool(&h.st, None, name, json!({"route": "ws/a/secrets/k:seal", "input": {"value": "s3cr3t"}})).await;
        problem(&v, 403, "forbidden", name);
    }
    // Control: the pin is in place, so the executor refuses where the stand-in would have run.
    let anyone = crate::auth::Principal::default();
    let got = h.st.exec.invoke("ws/a/secrets/k:seal", Some(VerbKind::Action), &anyone, b"{}".to_vec());
    assert!(got.is_err(), "{got:?}");
    assert_eq!(total(&h.runs.seal_action), 0);
}

/// Off the mount the name is reserved: `404` by either call tool, before the wrong-kind answer, and nothing runs.
#[tokio::test]
async fn seal_off_the_mount_is_not_found_through_either_call_tool() {
    let h = host_with(false, true, true);
    for route in ["ws/a/notes/k:seal", "ws/a/secrets/k/deeper:seal", "ws/a:seal"] {
        for name in ["call_action", "call_function"] {
            let v = tool(&h.st, None, name, json!({"route": route, "input": {"value": "s3cr3t"}})).await;
            problem(&v, 404, "not-found", &format!("{name} {route}"));
            assert!(!v.to_string().contains("s3cr3t"), "{name} {route}: the input is echoed");
        }
    }
    assert_eq!((total(&h.runs.off_mount), total(&h.runs.seal_action)), (0, 0), "nothing ran");
    ok(&tool(&h.st, None, "call_function", json!({"route": "ws/a/secrets/k:peek"})).await, "peek on mount");
}

#[tokio::test]
async fn without_a_secrets_mount_seal_is_an_ordinary_verb() {
    let h = host(false, false);
    let routes = listed_routes(&h.st).await;
    assert!(routes.iter().any(|r| r == "ws/{id}/secrets/{id}:seal"), "{routes:?}");
    ok(&tool(&h.st, None, "call_action", json!({"route": "ws/a/secrets/k:seal"})).await, "seal runs");
    assert_eq!(total(&h.runs.seal_action), 1);
}

// ---- get_operation ---------------------------------------------------------------------------

/// Start `route` over HTTP with `respond-async`; the operation's `operations/<id>` name.
async fn start(st: &Arc<AppState>, tok: Option<&str>, route: &str) -> String {
    let uri = format!("/act/{route}");
    let (s, _, v) = request(st, "POST", &uri, tok, &[("prefer", "respond-async")], Some(json!({}))).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    v["name"].as_str().unwrap_or_else(|| panic!("no name: {v}")).to_string()
}

/// `GET /operations/<id>` of `name` by the same caller.
async fn poll(st: &Arc<AppState>, tok: Option<&str>, name: &str) -> (StatusCode, Value) {
    let (s, _, v) = request(st, "GET", &format!("/{name}"), tok, &[], None).await;
    (s, v)
}

async fn settled(st: &Arc<AppState>, tok: Option<&str>, name: &str) -> Value {
    for _ in 0..500 {
        let (s, v) = poll(st, tok, name).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        if v["done"] == true {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{name} never settled");
}

#[tokio::test(flavor = "multi_thread")]
async fn get_operation_of_a_running_operation_answers_what_the_get_answers() {
    let h = host(false, false);
    let name = start(&h.st, None, "op:slow").await;
    let (_, http) = poll(&h.st, None, &name).await;
    assert_eq!(http["done"], false, "control: still running: {http}");
    let v = tool(&h.st, None, "get_operation", json!({"name": name})).await;
    assert_eq!(ok(&v, "running"), &http);
    h.release.send(()).unwrap();
    let http = settled(&h.st, None, &name).await;
    let v = tool(&h.st, None, "get_operation", json!({"name": name})).await;
    assert_eq!(ok(&v, "after release"), &http);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_operation_of_a_finished_or_failed_operation_is_a_successful_read() {
    let h = host(false, false);
    for (route, member) in [("op:done", "result"), ("op:fail", "error")] {
        let name = start(&h.st, None, route).await;
        let http = settled(&h.st, None, &name).await;
        assert!(http.get(member).is_some(), "control: {route} carries {member}: {http}");
        let v = tool(&h.st, None, "get_operation", json!({"name": name})).await;
        assert_eq!(ok(&v, &name), &http);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_operation_of_another_principals_or_an_unknown_operation_is_the_gets_404() {
    let h = host(true, false);
    let (alice, bob) = (token("alice"), token("bob"));
    let name = start(&h.st, Some(&alice), "op:done").await;
    let mine = settled(&h.st, Some(&alice), &name).await;
    let v = tool(&h.st, Some(&alice), "get_operation", json!({"name": name})).await;
    assert_eq!(ok(&v, "control: the owner"), &mine);

    for (who, tok, asked) in [
        ("another principal", Some(bob.as_str()), name.as_str()),
        ("anonymous", None, name.as_str()),
        ("unknown id", Some(alice.as_str()), "operations/op-absent"),
    ] {
        let (s, http) = poll(&h.st, tok, asked).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{who}: {http}");
        let v = tool(&h.st, tok, "get_operation", json!({"name": asked})).await;
        assert_eq!(problem(&v, 404, "not-found", who), &http, "{who}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_operation_refuses_every_other_name_shape_as_invalid_input() {
    let h = host(false, false);
    let name = start(&h.st, None, "op:done").await;
    settled(&h.st, None, &name).await;
    let id = name.strip_prefix("operations/").expect("operations/<id>");
    let bad = [
        String::new(),
        id.to_string(),
        format!("/{id}"),
        // The route form with a leading slash is not the operation's name.
        format!("/{name}"),
        "operations".into(),
        "operations/".into(),
        format!("{name}/"),
        format!("operations/x/{id}"),
        format!("//{name}"),
        format!("Operations/{id}"),
        format!("/act/{name}"),
    ];
    for asked in bad {
        let v = tool(&h.st, None, "get_operation", json!({"name": asked})).await;
        problem(&v, 400, "invalid-input", &format!("{asked:?}"));
    }
    // A missing or non-string name is a tool error or JSON-RPC invalid params, never a read.
    for args in [json!({}), json!({"name": 7})] {
        let v = tool(&h.st, None, "get_operation", args.clone()).await;
        let tool_error = v["result"]["structuredContent"]["restact_code"] == "invalid-input";
        assert!(tool_error || v["error"]["code"] == -32602, "{args}: {v}");
        assert!(tool_error || !v["error"]["message"].as_str().unwrap().contains("unknown tool"), "{args}: {v}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_operation_takes_no_write_scope() {
    let h = host(false, false);
    let name = start(&h.st, None, "op:done").await;
    settled(&h.st, None, &name).await;
    ok(&tool(&h.st, None, "get_operation", json!({"name": name})).await, "control: no field");
    let v =
        tool_with(&h.st, None, &[(crate::write_scope::FIELD, "none")], "get_operation", json!({"name": name})).await;
    problem(&v, 400, "invalid-input", "scope on get_operation");
}

// ---- the text item beside structured content ------------------------------------------------

/// The bytes the HTTP route answers with.
async fn http_bytes(st: &Arc<AppState>, method: &str, uri: &str) -> String {
    let body = if method == "GET" { Body::empty() } else { Body::from("{}") };
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The one text item of a result that carries `structuredContent`.
fn only_text<'a>(v: &'a Value, what: &str) -> &'a str {
    assert!(v["result"].get("structuredContent").is_some(), "{what}: no structuredContent: {v}");
    let texts: Vec<&str> = v["result"]["content"]
        .as_array()
        .unwrap_or_else(|| panic!("{what}: {v}"))
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| b["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts.len(), 1, "{what}: exactly one text item: {v}");
    texts[0]
}

#[tokio::test(flavor = "multi_thread")]
async fn every_structured_result_has_one_text_item_saying_the_same() {
    let h = host(false, false);
    let (s, _, v) = request(&h.st, "PUT", "/act/texts/one", None, &[], Some(json!({"b": 1, "a": "x"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let operation = start(&h.st, None, "op:done").await;
    settled(&h.st, None, &operation).await;

    // Success: the bytes the HTTP route answers with.
    for (name, args, method, uri) in [
        ("call_function", json!({"route": "k:fun"}), "GET", "/act/k:fun".to_string()),
        ("call_action", json!({"route": "op:done"}), "POST", "/act/op:done".to_string()),
        ("get_operation", json!({"name": operation}), "GET", format!("/{operation}")),
        ("get_object", json!({"path": "texts/one"}), "GET", "/act/texts/one".to_string()),
        ("list_objects", json!({}), "GET", "/act".to_string()),
    ] {
        let v = tool(&h.st, None, name, args).await;
        assert_eq!(v["result"]["isError"], false, "{name}: {v}");
        assert_eq!(only_text(&v, name), http_bytes(&h.st, method, &uri).await, "{name}");
    }

    // No HTTP response holds these bytes, and a refusal's text is compared as a value.
    let v = tool(&h.st, None, "list_verbs", json!({})).await;
    let same = |v: &Value, what: &str| {
        let text: Value = serde_json::from_str(only_text(v, what)).unwrap_or_else(|_| panic!("{what}: {v}"));
        assert_eq!(text, v["result"]["structuredContent"], "{what}: {v}");
    };
    same(&v, "list_verbs");
    let scope: &[(&str, &str)] = &[(crate::write_scope::FIELD, "none")];
    for (name, args, fields) in [
        ("call_function", json!({"route": "no:such"}), &[][..]),
        ("call_action", json!({"route": "k:fun"}), &[][..]),
        ("get_operation", json!({"name": "operations/op-absent"}), &[][..]),
        ("get_object", json!({"path": "texts/absent"}), &[][..]),
        ("list_objects", json!({}), scope),
        ("list_verbs", json!({}), scope),
    ] {
        let v = tool_with(&h.st, None, fields, name, args).await;
        assert_eq!(v["result"]["isError"], true, "{name}: {v}");
        same(&v, name);
    }
}

// ---- an argument a tool does not list ---------------------------------------------------------

const MARKER: &str = "MARKER-value-5c1f";

/// The names a tool's published schema lists.
fn listed_arguments(tool: &Value) -> Vec<String> {
    tool["inputSchema"]["properties"].as_object().expect("properties").keys().cloned().collect()
}

/// Placeholders for what the tool requires, so the unlisted argument is the only thing wrong.
fn required_arguments(tool: &Value) -> serde_json::Map<String, Value> {
    let required = tool["inputSchema"]["required"].as_array().cloned().unwrap_or_default();
    required.iter().map(|k| (k.as_str().unwrap().to_string(), json!("x"))).collect()
}

/// The `400 invalid-input` tool error that names `tool` and `argument`; returns its `detail`.
fn refused_argument(v: &Value, tool: &str, argument: &str) -> String {
    let what = format!("{tool} with unlisted {argument:?}");
    let p = problem(v, 400, "invalid-input", &what);
    let detail = p["detail"].as_str().unwrap_or_default().to_string();
    assert!(detail.contains(tool) && detail.contains(argument), "{what}: the detail names both: {v}");
    assert!(!v.to_string().contains(MARKER), "{what}: the value is never echoed: {v}");
    detail
}

/// One `tools/call` under the `2026-07-28` revision.
async fn tool_2026(st: &Arc<AppState>, name: &str, args: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": name,
        "arguments": args,
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    }});
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", name)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{name}");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[tokio::test]
async fn a_query_argument_on_a_call_tool_is_refused_and_the_verb_does_not_run() {
    let h = host(false, false);
    for (name, route) in [("call_function", "k:fun"), ("call_action", "k:act")] {
        for query in [json!({"q": MARKER}), json!(MARKER), Value::Null] {
            let args = json!({"route": route, "input": {"n": 1}, "query": query});
            refused_argument(&tool(&h.st, None, name, args.clone()).await, name, "query");
            refused_argument(&tool_2026(&h.st, name, args).await, name, "query");
        }
    }
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (0, 0), "no verb ran");
    // Control: without the argument the same calls run under both revisions.
    ok(&tool(&h.st, None, "call_function", json!({"route": "k:fun"})).await, "2025-11-25");
    ok(&tool_2026(&h.st, "call_action", json!({"route": "k:act"})).await, "2026-07-28");
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (1, 1));
}

/// Driven from `tools/list`, so a tool added later is covered. Each tool is also sent the names
/// the other tools list, so one shared set of names would not pass.
#[tokio::test]
async fn every_listed_tool_refuses_an_argument_its_own_schema_does_not_list() {
    let h = host(false, false);
    let tools = list_tools(&h.st, None).await;
    assert!(!tools.is_empty());
    let every: std::collections::BTreeSet<String> = tools.iter().flat_map(listed_arguments).collect();
    for t in &tools {
        let name = t["name"].as_str().unwrap();
        assert_eq!(t["inputSchema"]["additionalProperties"], false, "{name}");
        let listed = listed_arguments(t);
        let unlisted = every
            .iter()
            .cloned()
            .chain(["query", "arguments", "Route", "notAnArgument"].map(String::from))
            .filter(|a| !listed.contains(a));
        for argument in unlisted {
            let mut args = required_arguments(t);
            args.insert(argument.clone(), json!(MARKER));
            refused_argument(&tool(&h.st, None, name, Value::Object(args)).await, name, &argument);
        }
    }
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (0, 0));
}

/// Such an annotation makes a `2026-07-28` client send an `Mcp-Param-*` field, which no CORS preflight allows.
#[tokio::test]
async fn no_listed_tool_asks_for_an_argument_as_a_request_field() {
    let h = host(false, false);
    let tools = list_tools(&h.st, None).await;
    assert!(!tools.is_empty());
    for t in &tools {
        assert!(!t["inputSchema"].to_string().contains("x-mcp-header"), "{t}");
    }
}

/// `list_verbs` is the one tool whose schema lists no property.
#[tokio::test]
async fn a_tool_with_no_property_ignores_random_string() {
    let h = host(false, false);
    let plain = tool(&h.st, None, "list_verbs", json!({})).await;
    ok(&plain, "list_verbs");
    let filled = tool(&h.st, None, "list_verbs", json!({"random_string": MARKER})).await;
    ok(&filled, "list_verbs with random_string");
    assert_eq!(filled, plain);
    ok(&tool_2026(&h.st, "list_verbs", json!({"random_string": MARKER})).await, "2026-07-28");
}

#[tokio::test]
async fn a_tool_with_no_property_refuses_every_other_name() {
    let h = host(false, false);
    for other in ["notAnArgument", "Random_String", "random_string2", "route"] {
        let alone = json!({other: MARKER});
        refused_argument(&tool(&h.st, None, "list_verbs", alone).await, "list_verbs", other);
        let beside = json!({other: MARKER, "random_string": MARKER});
        refused_argument(&tool(&h.st, None, "list_verbs", beside).await, "list_verbs", other);
    }
}

#[tokio::test]
async fn a_tool_that_takes_arguments_refuses_random_string() {
    let h = host(false, false);
    let mut checked = 0;
    for t in &list_tools(&h.st, None).await {
        if listed_arguments(t).is_empty() {
            continue;
        }
        let name = t["name"].as_str().unwrap();
        let mut args = required_arguments(t);
        args.insert("random_string".into(), json!(MARKER));
        refused_argument(&tool(&h.st, None, name, Value::Object(args)).await, name, "random_string");
        checked += 1;
    }
    assert_eq!(checked, 5);
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (0, 0));
}

/// The check comes before the route is resolved, so no other answer about the route replaces it.
#[tokio::test]
async fn an_unlisted_argument_is_refused_whatever_the_route_would_answer() {
    let h = host(true, true);
    for (name, route) in [
        ("call_action", "nope:nope"),
        ("call_action", "own:act"),
        ("call_action", "ws/a/secrets/k:seal"),
        ("call_function", "k:act"),
    ] {
        let v = tool(&h.st, None, name, json!({"route": route, "query": MARKER})).await;
        refused_argument(&v, name, "query");
    }
}

#[tokio::test]
async fn an_unlisted_argument_beside_a_valid_write_scope_writes_nothing() {
    let h = host(false, false);
    let v = tool_with(
        &h.st,
        None,
        &[(crate::write_scope::FIELD, "none")],
        "call_action",
        json!({"route": "k:act", "query": MARKER}),
    )
    .await;
    refused_argument(&v, "call_action", "query");
    assert_eq!(total(&h.runs.action), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_argument_a_tool_lists_is_accepted() {
    let h = host(false, false);
    for path in ["/act/texts/one", "/act/texts/two"] {
        let (s, _, v) = request(&h.st, "PUT", path, None, &[], Some(json!({"k": 1}))).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
    }
    let operation = start(&h.st, None, "op:done").await;
    settled(&h.st, None, &operation).await;
    let first = tool(&h.st, None, "list_objects", json!({"prefix": "texts/", "pageSize": 1})).await;
    let page_token = ok(&first, "first page")["nextPageToken"].clone();
    assert!(page_token.is_string(), "{first}");

    for t in list_tools(&h.st, None).await {
        let name = t["name"].as_str().unwrap();
        let args: serde_json::Map<String, Value> = listed_arguments(&t)
            .into_iter()
            .map(|argument| {
                let value = match argument.as_str() {
                    "route" if name == "call_action" => json!("k:act"),
                    "route" => json!("k:fun"),
                    "input" => json!({"query": 1, "notAnArgument": 2}),
                    "name" => json!(operation),
                    "path" => json!("texts/one"),
                    "prefix" => json!("texts/"),
                    "pageSize" => json!(1),
                    "pageToken" => page_token.clone(),
                    other => panic!("{name}: add a sample value for the new argument {other}"),
                };
                (argument, value)
            })
            .collect();
        ok(&tool(&h.st, None, name, Value::Object(args)).await, name);
    }
    assert_eq!((total(&h.runs.function), total(&h.runs.action)), (1, 1));
}

#[tokio::test]
async fn empty_or_omitted_arguments_are_accepted_where_nothing_is_required() {
    let h = host(false, false);
    for t in list_tools(&h.st, None).await {
        if !required_arguments(&t).is_empty() {
            continue;
        }
        let name = t["name"].as_str().unwrap();
        ok(&tool(&h.st, None, name, json!({})).await, name);
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name}});
        let (_, _, v) = request(&h.st, "POST", "/mcp", None, &[], Some(body)).await;
        ok(&v, name);
    }
    // A missing required `route` stays the JSON-RPC invalid-params error.
    for name in ["call_function", "call_action"] {
        let v = tool(&h.st, None, name, json!({})).await;
        assert_eq!(v["error"]["code"], -32602, "{v}");
    }
}

/// The argument's name is client text too.
#[tokio::test]
async fn a_hostile_argument_name_is_answered_bounded_and_clean() {
    let h = host(false, false);
    let long = "a".repeat(100_000);
    let control = "bad\u{1}\n\r\u{1b}[31m\u{7f}\u{85}\u{2028}end".to_string();
    let many: serde_json::Map<String, Value> = (0..2_000).map(|i| (format!("extra{i:05}"), json!(MARKER))).collect();
    let one = |name: &str| serde_json::Map::from_iter([(name.to_string(), json!(MARKER))]);
    for (what, args, named) in
        [("long", one(&long), "aaaaaaaa"), ("control", one(&control), "bad"), ("many", many, "extra0")]
    {
        let v = tool(&h.st, None, "list_verbs", Value::Object(args)).await;
        let detail = refused_argument(&v, "list_verbs", named);
        let size = v.to_string().len();
        assert!(size < 2_048, "{what}: the answer is {size} bytes");
        assert!(
            !detail.chars().any(|c| c.is_control() || c == '\u{2028}'),
            "{what}: no raw control character: {detail:?}"
        );
    }
}

/// Refusals that come earlier keep their place and answer.
#[tokio::test]
async fn earlier_refusals_win_over_an_unlisted_argument() {
    let h = host(true, false);
    let now = crate::store::now_unix();
    let claims = json!({
        "sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "", "read_only": true, "iat": now, "exp": now + 300,
    });
    let sub_token = crate::auth::mint_hs256(&claims, SECRET);
    let scope = crate::write_scope::FIELD;
    for t in list_tools(&h.st, None).await {
        let name = t["name"].as_str().unwrap();
        let mut args = required_arguments(&t);
        args.insert("notAnArgument".into(), json!(MARKER));
        let args = Value::Object(args);

        let v = tool(&h.st, Some(&sub_token), name, args.clone()).await;
        problem(&v, 403, "forbidden", name);

        let bad = if name.starts_with("call_") { "bare words" } else { "none" };
        let v = tool_with(&h.st, None, &[(scope, bad)], name, args).await;
        let p = problem(&v, 400, "invalid-input", name);
        assert!(!p["detail"].as_str().unwrap().contains("notAnArgument"), "{name}: the scope refusal: {v}");
    }
    let v = tool(&h.st, None, "no_such_tool", json!({"notAnArgument": MARKER})).await;
    assert_eq!(v["error"]["code"], -32602, "{v}");
    assert!(v["error"]["message"].as_str().is_some_and(|m| m.contains("unknown tool")), "{v}");
}
