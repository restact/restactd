//! A representation chosen by `Accept` varies on it: `Vary` names `Accept` and the media type is part of the
//! validator. Run with `cargo test -p restactd --lib vary_accept`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use tower::ServiceExt;

use crate::policy::Policy;
use crate::store::MemStore;
use crate::tests::http_tests::mk_state;
use crate::wasm_exec::{NativeCtx, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::AppState;

const ACTIVITY: &str = "application/activity+json";
const BODY: &[u8] = br#"{"a":1}"#;

async fn send(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    fields: &[(header::HeaderName, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "localhost");
    for (name, value) in fields {
        b = b.header(name, *value);
    }
    let resp = crate::build_router(state.clone(), Vec::new()).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
    (status, headers, body)
}

/// The field names every `Vary` line of a response lists, lowercased.
fn vary(headers: &HeaderMap) -> Vec<String> {
    let mut names: Vec<String> = headers
        .get_all(header::VARY)
        .iter()
        .flat_map(|v| v.to_str().unwrap().split(','))
        .map(|n| n.trim().to_ascii_lowercase())
        .collect();
    names.sort();
    names.dedup();
    names
}

fn etag(headers: &HeaderMap) -> String {
    headers.get(header::ETAG).expect("ETag").to_str().unwrap().to_string()
}

fn pick(ctx: &NativeCtx, accept: Option<&str>) {
    if accept.is_some_and(|a| a.contains(ACTIVITY)) {
        ctx.set_content_type(ACTIVITY);
    }
}

fn natives() -> Arc<AppState> {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    let spec = || {
        let mut s = NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous"));
        s.produces = Some("application/json".to_string());
        s
    };
    exec.register_native_verb(
        "va/a:get",
        spec(),
        Arc::new(|ctx| {
            pick(ctx, ctx.accept());
            Ok(BODY.to_vec())
        }),
    );
    exec.register_native_verb(
        "va/h:get",
        spec(),
        Arc::new(|ctx| {
            pick(ctx, ctx.header("AcCePt"));
            Ok(BODY.to_vec())
        }),
    );
    exec.register_native_verb("va/p:get", spec(), Arc::new(|_| Ok(BODY.to_vec())));
    mk_state(exec, None, Default::default())
}

#[tokio::test]
async fn a_native_function_that_read_accept_varies_on_it_and_tags_the_media_type() {
    let state = natives();
    for uri in ["/act/va/a:get", "/act/va/h:get"] {
        // Read and found none: it still varies.
        let (s, plain, _) = send(&state, "GET", uri, &[]).await;
        assert_eq!(s, StatusCode::OK, "{uri}");
        assert_eq!(vary(&plain), ["accept", "authorization"], "{uri}: 200 with no Accept");

        let (s, activity, _) = send(&state, "GET", uri, &[(header::ACCEPT, ACTIVITY)]).await;
        assert_eq!(s, StatusCode::OK, "{uri}");
        assert_eq!(activity[header::CONTENT_TYPE], ACTIVITY, "{uri}: control: negotiated");
        assert_eq!(vary(&activity), ["accept", "authorization"], "{uri}: 200");
        assert_ne!(etag(&plain), etag(&activity), "{uri}: same bytes, another media type");
        assert!(etag(&activity).starts_with("W/\""), "{uri}: {}", etag(&activity));

        // The other type's validator does not match.
        let tag = etag(&plain);
        let (s, _, body) = send(&state, "GET", uri, &[(header::ACCEPT, ACTIVITY), (header::IF_NONE_MATCH, &tag)]).await;
        assert_eq!((s, body.as_slice()), (StatusCode::OK, BODY), "{uri}: cross-type If-None-Match");

        let tag = etag(&activity);
        let (s, again, _) =
            send(&state, "GET", uri, &[(header::ACCEPT, ACTIVITY), (header::IF_NONE_MATCH, &tag)]).await;
        assert_eq!(s, StatusCode::NOT_MODIFIED, "{uri}");
        assert_eq!(etag(&again), tag, "{uri}");
        assert_eq!(vary(&again), ["accept", "authorization"], "{uri}: 304");
    }
}

#[tokio::test]
async fn a_native_function_that_never_read_accept_is_tagged_by_its_bytes_alone() {
    let state = natives();
    let tag = format!("W/\"{}\"", crate::store::sha256_hex(BODY));
    for (fields, status) in [
        (vec![(header::ACCEPT, ACTIVITY)], StatusCode::OK),
        (vec![(header::IF_NONE_MATCH, tag.as_str())], StatusCode::NOT_MODIFIED),
        (vec![(header::IF_MATCH, "*")], StatusCode::OK),
    ] {
        let (s, h, _) = send(&state, "GET", "/act/va/p:get", &fields).await;
        assert_eq!(s, status);
        assert_eq!(etag(&h), tag);
        assert_eq!(vary(&h), ["authorization"]);
    }
    let (s, _, _) = send(&state, "GET", "/act/va/p:get", &[(header::IF_MATCH, &tag)]).await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "a weak tag never passes If-Match");
}

#[tokio::test]
async fn a_scripts_code_read_varies_on_accept() {
    let Some(runner) = crate::tests::verb_meta_2229_tests::have_runner() else { return };
    let state = crate::tests::http_tests::fresh_state();
    crate::bootstrap::bootstrap_js_runner(&state, &runner);
    let req = Request::builder()
        .method("POST")
        .uri("/act/modules?verb=va/s:js&kind=action&lang=text/javascript&wall_ms=30000")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from("function invoke(i){ return 1; }"))
        .unwrap();
    let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let uri = "/act/va/s:js/code";
    let mut tags = Vec::new();
    let mut wrong = Vec::new();
    for accept in ["text/javascript", "application/wasm"] {
        let fields = [(header::ACCEPT, accept)];
        let (s, h, _) = send(&state, "GET", uri, &fields).await;
        assert_eq!((s, h[header::CONTENT_TYPE].to_str().unwrap()), (StatusCode::OK, accept));
        let tag = etag(&h);
        let (head_s, head, _) = send(&state, "HEAD", uri, &fields).await;
        assert_eq!(head_s, StatusCode::OK, "HEAD {accept}");
        let conditional = [(header::ACCEPT, accept), (header::IF_NONE_MATCH, tag.as_str())];
        let (nm_s, not_modified, _) = send(&state, "GET", uri, &conditional).await;
        assert_eq!(nm_s, StatusCode::NOT_MODIFIED, "{accept}");
        for (what, h) in [("200", &h), ("HEAD", &head), ("304", &not_modified)] {
            let names = vary(h);
            if !names.iter().any(|n| n == "accept") {
                wrong.push(format!("{what} {accept}: Vary {names:?}"));
            }
        }
        tags.push(tag);
    }
    assert_ne!(tags[0], tags[1], "control: each representation already has its own tag");
    assert!(wrong.is_empty(), "no Vary: Accept on {}", wrong.join("; "));
}
