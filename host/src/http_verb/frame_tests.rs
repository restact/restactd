//! The HTTP frame carrier's pure state (ADR-0161 D8, D9): the request a frame sees, the sticky
//! first refusal and its precedence against a trap or limit, and the one content-type channel.
//!
//! These run against a stub frame; `wasm_exec::invoke_http_tests` drives the same rules through
//! real guests and the executor.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::frame::*;
use crate::request::{with_request, RequestContext};
use crate::wasm_exec::{InvokeError, VerbKind};
use std::sync::Arc;

/// The one place a test builds an entry: the method, no header fields, the caller's own cost account.
pub(crate) fn entry(method: &str) -> HttpEntry {
    HttpEntry::new(method)
}

// ---- who sees which request ----

#[test]
fn a_root_frame_sees_the_entrys_method_and_no_header_fields() {
    for m in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
        let f = HttpFrame::root(&entry(m));
        assert_eq!(f.method(), m);
        assert_eq!(f.header("content-type"), None, "{m}: header fields reach a verb only through T15's declared list");
    }
}

#[test]
fn a_synthetic_frame_sees_the_kinds_method_and_no_header_fields() {
    assert_eq!(HttpFrame::synthetic(VerbKind::Function, None).method(), "GET");
    assert_eq!(HttpFrame::synthetic(VerbKind::Action, None).method(), "POST");
    assert_eq!(HttpFrame::synthetic(VerbKind::Action, None).header("authorization"), None);
}

#[test]
fn a_dispatched_accessors_data_plane_method_replaces_the_kinds() {
    for m in ["PUT", "PATCH", "DELETE"] {
        assert_eq!(HttpFrame::synthetic(VerbKind::Action, Some(m)).method(), m);
    }
}

/// Negative: the thread-local request belongs to the tree-wide collectors only. A synthetic frame
/// built while one is current never reads its method.
#[test]
fn a_synthetic_frame_never_reads_the_thread_local_request() {
    let ctx = Arc::new(RequestContext::new("DELETE", vec![("x-secret".into(), "v".into())]));
    let f = with_request(ctx, || HttpFrame::synthetic(VerbKind::Action, None));
    assert_eq!(f.method(), "POST");
    assert_eq!(f.header("x-secret"), None);
}

// ---- the sticky first refusal ----

#[test]
fn the_first_refusal_is_kept_and_a_later_one_does_not_replace_it() {
    let mut f = HttpFrame::root(&entry("POST"));
    assert_eq!(f.refusal(), None, "control: a fresh frame holds none");
    f.refuse("response.setHeader('x-foo'): a verb may set only content-disposition");
    f.refuse("response.setStatus(302): a redirect needs a grant");
    assert_eq!(f.refusal(), Some("response.setHeader('x-foo'): a verb may set only content-disposition"));
}

fn code_and_detail(r: Result<Vec<u8>, InvokeError>) -> (String, String) {
    match r.expect_err("an error outcome") {
        InvokeError::Refused { code, detail } => (code, detail),
        InvokeError::Guest { code, message } => (code, message),
        other => (format!("{other:?}"), String::new()),
    }
}

/// A refusal turns a success or the guest's own error into `invalid-verb-response` naming the
/// first refused call; with none the result passes through untouched (the controls).
#[test]
fn a_refusal_replaces_a_success_and_a_guest_error() {
    let mut f = HttpFrame::root(&entry("POST"));
    assert_eq!(f.settle(Ok(b"body".to_vec())).unwrap(), b"body", "control: no refusal, no change");
    let (c, _) = code_and_detail(f.settle(Err(InvokeError::Guest { code: "invalid-input".into(), message: "m".into() })));
    assert_eq!(c, "invalid-input", "control: no refusal leaves a guest error alone");

    f.refuse("first");
    f.refuse("second");
    for r in [Ok(b"body".to_vec()), Err(InvokeError::Guest { code: "invalid-input".into(), message: "m".into() })] {
        let (c, d) = code_and_detail(f.settle(r));
        assert_eq!(c, "invalid-verb-response");
        assert!(d.contains("first") && !d.contains("second"), "{d}");
    }
}

/// A trap or a limit outcome takes precedence over a refusal.
#[test]
fn a_trap_or_a_limit_wins_over_the_refusal() {
    let mut f = HttpFrame::root(&entry("POST"));
    f.refuse("first");
    for (what, r) in [
        ("trap", InvokeError::Trap("boom".into())),
        ("wall clock", InvokeError::Timeout),
        ("fuel", InvokeError::OutOfFuel),
        ("memory", InvokeError::OutOfMemory),
        ("shared budget", InvokeError::BudgetExhausted),
    ] {
        let e = f.settle(Err(r)).expect_err(what);
        assert!(!matches!(e, InvokeError::Refused { ref code, .. } if code == "invalid-verb-response"), "{what} must win over the refusal: {e:?}");
    }
}

// ---- the one content-type channel ----

/// A root frame writes the content type it holds through `RequestContext` when it returns, the
/// place native verbs already write, so the edge reads one place.
#[test]
fn a_root_frame_writes_its_content_type_through_the_request_context() {
    let ctx = RequestContext::new("POST", vec![]);
    let mut f = HttpFrame::root(&entry("POST"));
    f.set_content_type("text/csv");
    f.finish_root(&ctx);
    assert_eq!(ctx.response_content_type().as_deref(), Some("text/csv"));

    let ctx = RequestContext::new("POST", vec![]);
    HttpFrame::root(&entry("POST")).finish_root(&ctx);
    assert_eq!(ctx.response_content_type(), None, "control: a frame that chose none writes none");
}

/// Negative: a frame that is not the root never writes the channel.
#[test]
fn a_synthetic_frame_never_writes_the_content_type_channel() {
    let ctx = RequestContext::new("POST", vec![]);
    let mut f = HttpFrame::synthetic(VerbKind::Action, None);
    f.set_content_type("text/csv");
    f.finish_root(&ctx);
    assert_eq!(ctx.response_content_type(), None);
}

#[test]
fn an_outcome_carries_status_headers_content_type_and_body() {
    let o = HttpOutcome { status: 201, headers: vec![("location".into(), "/v1/x".into())], content_type: Some("text/plain".into()), body: b"b".to_vec() };
    assert_eq!((o.status, o.content_type.as_deref(), o.body.as_slice()), (201, Some("text/plain"), &b"b"[..]));
    assert_eq!(o.headers.len(), 1);
}
