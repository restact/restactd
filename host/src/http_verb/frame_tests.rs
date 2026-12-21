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
        assert_eq!(
            f.header("content-type"),
            None,
            "{m}: a verb sees header fields only through its declared list (ADR-0161 D12)"
        );
    }
}

#[test]
fn a_synthetic_frame_sees_the_kinds_method_and_no_header_fields() {
    assert_eq!(HttpFrame::synthetic(VerbKind::Function).method(), "GET");
    assert_eq!(HttpFrame::synthetic(VerbKind::Action).method(), "POST");
    assert_eq!(HttpFrame::synthetic(VerbKind::Action).header("authorization"), None);
}

/// An accessor a data-plane request dispatched to is an entry of its own kind: the data-plane method, the
/// root for the response, and no route request (ADR-0161 D8, D15).
#[test]
fn an_accessor_entry_carries_the_data_plane_method_and_its_own_kind() {
    for m in ["PUT", "PATCH", "DELETE", "POST", "GET"] {
        let e = HttpEntry::accessor(m);
        assert!(e.is_accessor(), "{m}");
        assert_eq!(e.wire_kind(), "accessor");
        assert_eq!(HttpFrame::root(&e).method(), m);
    }
    assert!(!HttpEntry::new("POST").is_accessor());
    assert_eq!(HttpEntry::new("POST").wire_kind(), "http");
}

/// The worker rebuilds the entry from the wire's kind, so an accessor stays one under isolation.
#[test]
fn the_wire_kind_round_trips_to_the_entry_kind() {
    assert!(HttpEntry::from_wire("PUT", "accessor", &[]).unwrap().is_accessor());
    assert!(!HttpEntry::from_wire("PUT", "http", &[]).unwrap().is_accessor());
    assert_eq!(HttpEntry::from_wire("PUT", "accessor", &[]).unwrap().method(), "PUT");
    assert_eq!(HttpEntry::from_wire("GET", "facet", &[]).unwrap().kind(), EntryKind::Facet);
}

/// A kind the worker does not know is refused, never read as a route: a route entry is the only one that
/// carries header fields, so the default must not be the permissive kind.
#[test]
fn an_unknown_wire_kind_is_refused() {
    assert!(HttpEntry::from_wire("GET", "htp", &[]).is_err());
}

#[test]
fn an_empty_wire_kind_is_refused() {
    assert!(HttpEntry::from_wire("GET", "", &[]).is_err());
}

/// Only a route entry hands its fields to the frame: an accessor or facet entry reads none whatever the wire held.
#[test]
fn only_a_route_entry_keeps_the_pairs_it_was_sent() {
    let pairs = vec![("x-a".to_string(), "v".to_string())];
    for (kind, kept) in [("http", true), ("accessor", false), ("facet", false)] {
        let e = HttpEntry::from_wire("POST", kind, &pairs).unwrap();
        assert_eq!(e.fields().len(), usize::from(kept), "{kind}");
    }
}

/// An accessor entry's request context holds none of the data-plane request's header fields.
#[test]
fn an_accessor_entrys_request_context_holds_no_header_fields() {
    let sent = vec![("x-github-event".to_string(), "push".to_string())];
    let route = HttpEntry::new("POST").request_context(sent.clone());
    assert_eq!(route.header("x-github-event"), Some("push"), "control: a route entry keeps them");
    let acc = HttpEntry::accessor("PUT").request_context(sent);
    assert_eq!(acc.header("x-github-event"), None);
}

/// Negative: the thread-local request belongs to the tree-wide collectors only. A synthetic frame
/// built while one is current never reads its method.
#[test]
fn a_synthetic_frame_never_reads_the_thread_local_request() {
    let ctx = Arc::new(RequestContext::new("DELETE", vec![("x-secret".into(), "v".into())]));
    let f = with_request(ctx, || HttpFrame::synthetic(VerbKind::Action));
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

// ---- the spelling a setter's refusal uses ----

/// A refusal names the call as the caller spelled it: kebab-case in a component's WIT, camelCase in
/// JavaScript, snake_case in Python. `request.header` reads the same in all three.
fn spellings() -> [(Spelling, [&'static str; 5]); 3] {
    [
        (
            Spelling::Component,
            [
                "request.method",
                "response.set-status",
                "response.set-header",
                "response.set-content-type",
                "request.header",
            ],
        ),
        (
            Spelling::JavaScript,
            ["request.method", "response.setStatus", "response.setHeader", "response.setContentType", "request.header"],
        ),
        (
            Spelling::Python,
            [
                "request.method",
                "response.set_status",
                "response.set_header",
                "response.set_content_type",
                "request.header",
            ],
        ),
    ]
}

#[test]
fn each_callers_query_spelling_is_the_one_it_wrote() {
    for (sp, one, all) in [
        (Spelling::Component, "request.query", "request.query-all"),
        (Spelling::JavaScript, "request.query", "request.queryAll"),
        (Spelling::Python, "request.query", "request.query_all"),
    ] {
        assert_eq!((sp.call(HttpCall::RequestQuery), sp.call(HttpCall::RequestQueryAll)), (one, all), "{sp:?}");
    }
}

#[test]
fn each_callers_spelling_of_every_call_is_the_one_it_wrote() {
    for (sp, [method, status, header, ctype, req]) in spellings() {
        assert_eq!(sp.call(HttpCall::Method), method, "{sp:?}");
        assert_eq!(sp.call(HttpCall::SetStatus), status, "{sp:?}");
        assert_eq!(sp.call(HttpCall::SetHeader), header, "{sp:?}");
        assert_eq!(sp.call(HttpCall::SetContentType), ctype, "{sp:?}");
        assert_eq!(sp.call(HttpCall::RequestHeader), req, "{sp:?}");
    }
}

/// The frame's own refusal detail carries the spelling, for a verb with no `http=true` and for one
/// whose call is refused by the rules. Each detail names its own spelling and not another's.
#[test]
fn a_setter_refusal_detail_names_the_callers_spelling() {
    use crate::http_verb::response::RedirectGrant;
    let rules = || FrameRules {
        kind: VerbKind::Action,
        verb_name: None,
        grant: RedirectGrant::None,
        listed_origins: Vec::new(),
        declared_types: Vec::new(),
        request_headers: Vec::new(),
        request_query: Vec::new(),
    };
    for (sp, [_, status, header, ctype, _]) in spellings() {
        let others: Vec<&str> =
            spellings().iter().filter(|(o, _)| *o != sp).flat_map(|(_, n)| n[1..4].to_vec()).collect();

        // No declaration: every setter is refused naming the declaration it needs.
        let mut f = HttpFrame::synthetic(VerbKind::Action).with_spelling(sp);
        for (call, want) in [
            (f.call_set_status(201), status),
            (f.call_set_header("content-language", "en"), header),
            (f.call_set_content_type("text/csv"), ctype),
        ] {
            let d = call.expect_err("a plain verb's setter is refused");
            assert!(d.contains(want) && d.contains("http=true"), "{sp:?}: {d}");
            for o in &others {
                assert!(!d.contains(o), "{sp:?}: {d} must not use {o}");
            }
        }

        // Declared, but the value is outside the rules.
        let mut f = HttpFrame::synthetic(VerbKind::Action).with_rules(Some(rules())).with_spelling(sp);
        let d = f.call_set_status(99).expect_err("99 is outside the table");
        assert!(d.contains(status) && d.contains("99"), "{sp:?}: {d}");
        let d = f.call_set_header("x-foo", "1").expect_err("x-foo is not settable");
        assert!(d.contains(header) && d.contains("x-foo"), "{sp:?}: {d}");
        assert!(
            f.refusal().is_some_and(|r| r.contains(status)),
            "{sp:?}: the sticky detail is the first call's, spelled the same"
        );
        let d = HttpFrame::synthetic(VerbKind::Action)
            .with_rules(Some(rules()))
            .with_spelling(sp)
            .call_set_content_type("text/x-undeclared")
            .expect_err("undeclared type");
        assert!(d.contains(ctype), "{sp:?}: {d}");
    }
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
    let (c, _) =
        code_and_detail(f.settle(Err(InvokeError::Guest { code: "invalid-input".into(), message: "m".into() })));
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
        let want = format!("{r:?}");
        let e = f.settle(Err(r)).expect_err(what);
        assert_eq!(format!("{e:?}"), want, "{what} must come back unchanged, not the refusal");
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
    let mut f = HttpFrame::synthetic(VerbKind::Action);
    f.set_content_type("text/csv");
    f.finish_root(&ctx);
    assert_eq!(ctx.response_content_type(), None);
}

#[test]
fn an_outcome_carries_status_headers_content_type_and_body() {
    let o = HttpOutcome {
        status: 201,
        headers: vec![("location".into(), "/act/x".into())],
        content_type: Some("text/plain".into()),
        body: b"b".to_vec(),
    };
    assert_eq!((o.status, o.content_type.as_deref(), o.body.as_slice()), (201, Some("text/plain"), &b"b"[..]));
    assert_eq!(o.headers.len(), 1);
}

// ---- request.query / request.query-all ----

fn query_frame(declared: &[&str], pairs: &[(&str, &str)], sp: Spelling) -> HttpFrame {
    use crate::http_verb::response::RedirectGrant;
    let pairs: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let e = entry("GET").with_declared_query(&pairs);
    HttpFrame::root(&e).with_spelling(sp).with_rules(Some(FrameRules {
        kind: VerbKind::Function,
        verb_name: None,
        grant: RedirectGrant::None,
        listed_origins: Vec::new(),
        declared_types: Vec::new(),
        request_headers: Vec::new(),
        request_query: declared.iter().map(|s| s.to_string()).collect(),
    }))
}

#[test]
fn query_is_the_first_value_and_query_all_every_value_in_order() {
    let f = query_frame(&["tag", "n"], &[("tag", "a"), ("n", "1"), ("tag", "b")], Spelling::Component);
    assert_eq!(f.call_query("tag"), Ok(Some("a".to_string())));
    assert_eq!(f.call_query_all("tag"), Ok(vec!["a".to_string(), "b".to_string()]));
    assert_eq!(f.call_query_all("n"), Ok(vec!["1".to_string()]));
}

#[test]
fn a_declared_name_the_request_lacks_is_none_and_an_empty_list() {
    let f = query_frame(&["tag"], &[], Spelling::Component);
    assert_eq!(f.call_query("tag"), Ok(None));
    assert_eq!(f.call_query_all("tag"), Ok(Vec::new()));
}

#[test]
fn an_undeclared_name_is_an_error_naming_request_query_and_never_a_value() {
    let f = query_frame(&["tag"], &[("tag", "a"), ("zz", "secret")], Spelling::Python);
    for (call, e) in [
        ("request.query", f.call_query("zz").unwrap_err()),
        ("request.query_all", f.call_query_all("zz").map(|_| ()).unwrap_err()),
    ] {
        assert!(e.starts_with(&format!("{call}('zz')")) && e.contains("request_query") && !e.contains("secret"), "{e}");
    }
    // The match is exact and case-sensitive.
    assert!(f.call_query("Tag").is_err());
    assert!(query_frame(&["tag"], &[], Spelling::JavaScript)
        .call_query_all("x")
        .unwrap_err()
        .starts_with("request.queryAll('x')"));
}

#[test]
fn a_frame_without_rules_reads_no_query() {
    let f = HttpFrame::synthetic(VerbKind::Action);
    let e = f.call_query("tag").unwrap_err();
    assert!(e.contains("http=true") && e.contains("request_query"), "{e}");
    assert!(f.call_query_all("tag").is_err());
}

#[test]
fn a_frame_no_request_started_sees_no_value() {
    use crate::http_verb::response::RedirectGrant;
    let f = HttpFrame::synthetic(VerbKind::Function).with_rules(Some(FrameRules {
        kind: VerbKind::Function,
        verb_name: None,
        grant: RedirectGrant::None,
        listed_origins: Vec::new(),
        declared_types: Vec::new(),
        request_headers: Vec::new(),
        request_query: vec!["tag".to_string()],
    }));
    assert_eq!((f.call_query("tag"), f.call_query_all("tag")), (Ok(None), Ok(Vec::new())));
}

#[test]
fn a_long_undeclared_name_is_cut_in_the_detail() {
    let name = "é".repeat(100);
    let e = query_frame(&[], &[], Spelling::Component).call_query(&name).unwrap_err();
    assert!(e.contains(&"é".repeat(32)) && !e.contains(&"é".repeat(33)), "{e}");
}
