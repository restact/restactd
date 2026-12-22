//! ADR-0188: the MCP facet admits a delegated token (`mcp-delegated-tokens`) and runs it
//! exactly as the HTTP verb route does. A write grant's action runs with the same provenance
//! actor and the same `caller.actor()`; a read-only grant's action invocation (plain or HTTP
//! verb) is the HTTP POST's refusal; a revoked grant is a `401` tool error at the facet. The
//! native-verb cases (reads, ordering, the tool classification) are in `delegation_edge_tests.rs`.
//!
//! Compiled as a child of [`super`] (`delegation_stamp_tests`), reusing its world. Every test
//! name starts with `mcpd_`. Both executor backends: in-process over mem/fs/PostgreSQL via
//! `bk()`, and `RESTACT_ISOLATION=process` with the real host binary as the worker.

use super::*;

use crate::http_verb::HttpVerbsConfig;

/// A world with the MCP facet mounted and HTTP verbs configured, over `store`.
fn mcp_world(store: Arc<dyn Store>, exec: Arc<dyn crate::executors::Executor>, dir: Option<tempfile::TempDir>) -> W {
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = true;
    st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-a", "x-b"], &[], false));
    let st = finish(Arc::new(st), &store);
    crate::discovery::refresh_advertised_features(&st);
    W::from(st, store, dir)
}

fn in_process(store: Arc<dyn Store>) -> Option<W> {
    if !have_runner() {
        return None;
    }
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    Some(mcp_world(store, Arc::new(exec), None))
}

fn process_world() -> Option<W> {
    if !have_runner() {
        return None;
    }
    let Some(host) = host_binary() else {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but the restactd binary could not be built");
        }
        return None;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().expect("utf8").to_string()))
        .expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(host);
    Some(mcp_world(store, Arc::new(pe), Some(dir)))
}

/// One `tools/call` through the delegation-recognising router.
async fn mcp(w: &W, tok: &str, tool: &str, args: Value) -> Resp {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}});
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = crate::grants::test_router(&w.st).oneshot(req).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

/// The first text block of a tool result, parsed as JSON.
fn text_json(r: &Resp) -> Value {
    let t = r.json["result"]["content"]
        .as_array()
        .and_then(|c| c.iter().find_map(|b| b["text"].as_str()))
        .unwrap_or_else(|| panic!("no text block: {}", r.text));
    serde_json::from_str(t).unwrap_or_else(|_| panic!("the text block is not JSON: {t:?}"))
}

fn seen(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| panic!("probe body is not JSON: {text:?}"))
}

/// A verb that writes `tgt` from its frame and reports what it sees of its caller.
fn probe_writer(tgt: &str) -> String {
    format!(
        r#"function invoke(i){{ obj.setAt("{tgt}","k","1"); return JSON.stringify({{s: caller.subject() || null, a: caller.actor() || null}}); }}"#
    )
}

async fn updated(w: &W, tok: &str, obj: &str) -> Value {
    let r = w.req("GET", &format!("/act/{obj}?meta=provenance"), Some(tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "provenance of {obj}: {}", r.text);
    r.json["updated"].clone()
}

/// A write grant's action through the facet runs as the HTTP call does: same provenance
/// (subject = the grantor, actor = the grantee), same `caller.actor()`, same frame subject.
async fn write_core(w: &W, n: &str) {
    let (alice, at, bob, _bt) = pair();
    let (act_h, act_m, tgt_h, tgt_m) = (uniq("mh"), uniq("mm"), uniq("th"), uniq("tm"));
    for o in [&act_h, &act_m, &tgt_h, &tgt_m] {
        w.obj(&at, o).await;
    }
    w.must_deploy(&at, &format!("{act_h}:run"), "kind=action&exec=public", &probe_writer(&tgt_h)).await;
    w.must_deploy(&at, &format!("{act_m}:run"), "kind=action&exec=public", &probe_writer(&tgt_m)).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;

    let http = w.hit(&dt, &format!("{act_h}:run")).await;
    is_ok(&http, "the delegated HTTP call");
    let via = mcp(w, &dt, "call_action", json!({"route": format!("{act_m}:run")})).await;
    assert_eq!(
        via.json["result"]["isError"],
        json!(false),
        "[{n}] a write grant's action runs through the facet: {}",
        via.text
    );

    let (h, m) = (seen(&http.text), text_json(&via));
    assert_eq!(m["a"], h["a"], "[{n}] caller.actor() through the facet is the HTTP call's: facet {m}, http {h}");
    assert_eq!(m["s"], h["s"], "[{n}] the frame's subject is the HTTP call's: facet {m}, http {h}");
    assert!(m["a"].is_string(), "[{n}] the delegated frame has an actor: {m}");
    let (uh, um) = (updated(w, &at, &tgt_h).await, updated(w, &at, &tgt_m).await);
    assert_eq!(um["subject"], json!(alice), "[{n}] the facet's write is the grantor's: {um}");
    assert_eq!(um["actor"], json!(bob), "[{n}] the facet's write records the actor: {um}");
    assert_eq!(um["subject"], uh["subject"], "[{n}]");
    assert_eq!(um["actor"], uh["actor"], "[{n}] provenance actor equals the HTTP call's");
}

#[tokio::test(flavor = "multi_thread")]
async fn mcpd_write_grant_action_matches_the_http_call() {
    for b in bk() {
        let Some(w) = in_process(b.store.clone()) else { return };
        write_core(&w, b.name).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcpd_write_grant_action_matches_the_http_call_under_process_isolation() {
    let Some(w) = process_world() else { return };
    write_core(&w, "process").await;
}

/// A read-only grant: the plain action and the HTTP action are the HTTP POST's refusal as the
/// same JSON problem, the action did not run, and the same token's function read is admitted.
/// A write grant runs the HTTP action. Kills: a facet whose HTTP-verb branch skips the check.
async fn read_only_core(w: &W, n: &str) {
    let (_alice, at, bob, _bt) = pair();
    let (act, tgt, hv) = (uniq("ra"), uniq("rt"), uniq("rh"));
    w.obj(&at, &act).await;
    w.obj(&at, &tgt).await;
    w.must_deploy(&at, &format!("{act}:run"), "kind=action&exec=public", &probe_writer(&tgt)).await;
    w.must_deploy(&at, &format!("{act}:peek"), "kind=function&exec=public", r#"function invoke(i){ return "seen"; }"#)
        .await;
    w.must_deploy(
        &at,
        &format!("{hv}:run"),
        "kind=action&exec=public&http=true",
        r#"function handle(i){ return {status: 201, body: "made"}; }"#,
    )
    .await;
    let (_g, rt) = w.grant(&at, &bob, true).await;
    let (_gw, wt) = w.grant(&at, &bob, false).await;

    for route in [format!("{act}:run"), format!("{hv}:run")] {
        let http = w.hit(&rt, &route).await;
        bound(&http, &format!("[{n}] control: the HTTP POST of {route}"));
        let r = mcp(w, &rt, "call_action", json!({"route": route})).await;
        assert_eq!(r.json["result"]["isError"], json!(true), "[{n}] {route}: {}", r.text);
        assert_eq!(
            r.json["result"]["structuredContent"], http.json,
            "[{n}] {route}: the facet's problem is the HTTP POST's"
        );
    }
    assert!(updated(w, &at, &tgt).await.get("actor").is_none(), "[{n}] the refused action did not run");

    let r = mcp(w, &rt, "call_function", json!({"route": format!("{act}:peek")})).await;
    assert_eq!(r.json["result"]["isError"], json!(false), "[{n}] a function runs under a read-only grant: {}", r.text);

    let r = mcp(w, &wt, "call_action", json!({"route": format!("{hv}:run")})).await;
    assert_eq!(r.json["result"]["isError"], json!(false), "[{n}] a write grant runs the HTTP action: {}", r.text);
    assert_eq!(r.json["result"]["structuredContent"]["status"], json!(201), "[{n}] {}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn mcpd_read_only_grant_cannot_invoke_an_action_through_the_facet() {
    for b in bk() {
        let Some(w) = in_process(b.store.clone()) else { return };
        read_only_core(&w, b.name).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcpd_read_only_grant_cannot_invoke_an_action_through_the_facet_under_process_isolation() {
    let Some(w) = process_world() else { return };
    read_only_core(&w, "process").await;
}

/// A revoked grant is refused `401` at the facet on the next call, like every other surface
/// (ADR-0188 D1); before the revoke the same token is admitted. The facet authenticates inside
/// the tool call, so the refusal is a tool error, as for any bearer it refuses.
#[tokio::test(flavor = "multi_thread")]
async fn mcpd_revoked_grant_is_401_at_the_facet() {
    for b in bk() {
        let n = b.name;
        // No verb is deployed, so the world needs no JS runner and never skips.
        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let w = mcp_world(b.store.clone(), Arc::new(exec), None);
        let (_alice, at, bob, _bt) = pair();
        let (gid, dt) = w.grant(&at, &bob, true).await;
        let r = mcp(&w, &dt, "list_verbs", json!({})).await;
        assert_eq!(r.json["result"]["isError"], json!(false), "[{n}] control: a live grant is admitted: {}", r.text);
        w.kill(&at, &gid).await;
        let http = w.req("GET", "/act", Some(&dt), None).await;
        assert_eq!(
            http.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] control: the HTTP plane refuses the revoked grant: {}",
            http.text
        );
        let r = mcp(&w, &dt, "list_verbs", json!({})).await;
        // The facet authenticates inside the tool call, so the `401` is a tool error, as for any
        // refused bearer at the facet; the HTTP status stays `200`.
        assert_eq!(r.status, StatusCode::OK, "[{n}] a revoked grant: {}", r.text);
        assert_eq!(r.json["result"]["isError"], json!(true), "[{n}] a revoked grant: {}", r.text);
        assert_eq!(
            r.json["result"]["structuredContent"]["restact_code"],
            json!("unauthorized"),
            "[{n}] a revoked grant: {}",
            r.text
        );
        assert_eq!(r.json["result"]["structuredContent"]["status"], json!(401), "[{n}] a revoked grant: {}", r.text);
        for k in ["type", "title", "status", "detail"] {
            assert_eq!(
                r.json["result"]["structuredContent"][k], http.json[k],
                "[{n}] the facet's refusal of a revoked grant is the HTTP problem ({k}): facet {}, http {}",
                r.json["result"]["structuredContent"], http.json
            );
        }
    }
}
