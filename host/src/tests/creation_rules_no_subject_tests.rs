//! An anonymous caller's subject write is refused the same way at a path with nothing stored and at a path
//! holding an object that caller may neither read nor write (ADR-0173 D7, ADR-0201).
//!
//! Every store: cargo test -p restactd --lib creation_rules_no_subject
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request};
use serde_json::{json, Value};

use crate::store::Attrs;
use crate::tests::hidden_size_cap_tests::{capped_with, differ, leaves, untouched, Answer};
use crate::tests::path_depth_tests::{name, report, rig_with, scratch, spec, Rig, JSON};
use crate::wasm_exec::{NativeCtx, NativeHandler};

const HIDING: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const DETAIL: &str = "the anonymous caller has no subject to write";

/// Writes the caller's subject, to the bound object or to `path`; with `catch`, reports the refusal's code.
fn subject_writer() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input: Value = serde_json::from_slice(ctx.input()).expect("input");
        let wrote = match input["path"].as_str() {
            Some(p) => ctx.set_subject_at(p, "k"),
            None => ctx.set_subject("k"),
        };
        match wrote {
            Err(e) if input["catch"] == true => Ok(e.code.into_bytes()),
            done => done.map(|()| b"ok".to_vec()),
        }
    })
}

/// Sends `input` to `uri` with no credential, writing `path` as `{p}` in the answer.
async fn anonymously(r: &Rig, uri: &str, path: &str, input: Value) -> Answer {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, JSON)
        .body(Body::from(input.to_string()))
        .expect("request");
    let resp = tower::ServiceExt::oneshot(crate::grants::test_router(&r.st), req).await.expect("response");
    let status = resp.status().as_u16();
    let mut headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(n, _)| !matches!(n.as_str(), "date" | "x-request-id" | "request-id" | "traceparent"))
        .map(|(n, v)| (n.to_string(), String::from_utf8_lossy(v.as_bytes()).replace(path, "{p}")))
        .collect();
    headers.sort();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Answer { status, headers, body: String::from_utf8_lossy(&bytes).replace(path, "{p}") }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_anonymous_subject_write_is_answered_alike() {
    let mut failures = Vec::new();
    for c in capped_with(None, None) {
        // The bound write, and the write of another object, in each mode.
        for (foreign, atomic) in [(false, false), (false, true), (true, false), (true, true)] {
            let (root, home) = (name("ns"), name("hm"));
            let _scratch = [scratch(&c.b, &root), scratch(&c.b, &home)];
            let r = rig_with(c.store.clone(), atomic, None, None, |_| {});
            r.exec.register_native_verb(&format!("{root}/{{id}}:nat"), spec(&r.owner), subject_writer());
            r.exec.register_native_verb(&format!("{home}/{{id}}:nat"), spec(&r.owner), subject_writer());
            for catch in [false, true] {
                let what = format!("[{} atomic={atomic} foreign={foreign} caught={catch}]", c.b.name);
                let [absent, owned, _] = leaves(&root);
                let row = Attrs::from([
                    ("$owner".to_string(), Value::from(r.owner.clone())),
                    ("$policy".to_string(), Value::from(HIDING)),
                ]);
                r.st.store.put_attrs(&owned, &row).expect("seed the hidden row");
                let mut answers = Vec::new();
                for path in [&absent, &owned] {
                    let (uri, input) = if foreign {
                        (format!("/act/{home}/x:nat"), json!({ "path": path, "catch": catch }))
                    } else {
                        (format!("/act/{path}:nat"), json!({ "catch": catch }))
                    };
                    answers.push(anonymously(&r, &uri, path, input).await);
                }
                let v: Value = serde_json::from_str(&answers[0].body).unwrap_or(Value::Null);
                let refused = if catch {
                    answers[0].status == 200 && answers[0].body == "forbidden"
                } else {
                    answers[0].status == 403 && v["restact_code"] == "forbidden" && v["detail"] == DETAIL
                };
                if !refused {
                    failures.push(format!("{what}, nothing stored: {}", answers[0].brief()));
                }
                differ(&what, "hidden", &answers[0], &answers[1], &mut failures);
                if !r.stored(&absent).is_empty() {
                    failures.push(format!("{what}: stored at the empty path"));
                }
                untouched(&r, &what, &owned, &row, &mut failures);
            }
        }
    }
    report(failures);
}
