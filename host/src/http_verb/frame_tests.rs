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
        assert!(e.kind() == EntryKind::Accessor, "{m}");
        assert_eq!(e.wire_kind(), "accessor");
        assert_eq!(HttpFrame::root(&e).method(), m);
    }
    assert!(HttpEntry::new("POST").kind() != EntryKind::Accessor);
    assert_eq!(HttpEntry::new("POST").wire_kind(), "http");
}

/// The worker rebuilds the entry from the wire's kind, so an accessor stays one under isolation.
#[test]
fn the_wire_kind_round_trips_to_the_entry_kind() {
    assert!(HttpEntry::from_wire("PUT", "accessor", &[]).unwrap().kind() == EntryKind::Accessor);
    assert!(HttpEntry::from_wire("PUT", "http", &[]).unwrap().kind() != EntryKind::Accessor);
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

// ---- relative Location and the API root (features `verb-relative-location`, `request-api-root`) ----

use crate::http_verb::response::RedirectGrant;

fn loc_rules(kind: VerbKind, grant: RedirectGrant) -> FrameRules {
    FrameRules {
        kind,
        verb_name: None,
        grant,
        listed_origins: Vec::new(),
        declared_types: Vec::new(),
        request_headers: Vec::new(),
        request_query: Vec::new(),
    }
}

/// Sets 'status' and a Location on a root frame carrying 'target', returns what the edge would send.
fn sent_location(target: &str, grant: RedirectGrant, status: u16, value: &str) -> Result<Option<String>, String> {
    // A 302 is a function's redirect and a 303 an action's (`check_status`).
    let kind = if status == 302 { VerbKind::Function } else { VerbKind::Action };
    let mut f = HttpFrame::root(&entry("POST").with_target(target)).with_rules(Some(loc_rules(kind, grant)));
    f.call_set_status(status)?;
    f.call_set_header("Location", value)?;
    f.assemble(0);
    if let Some(d) = f.refusal() {
        return Err(d.to_string());
    }
    let ctx = RequestContext::new("POST", vec![]);
    f.finish_root(&ctx);
    let (_, headers) = ctx.http_response().expect("the root frame wrote its response");
    Ok(headers.into_iter().find(|(n, _)| n.eq_ignore_ascii_case("location")).map(|(_, v)| v))
}

#[test]
fn a_root_frame_sends_the_relative_location_resolved_against_its_own_request_target() {
    for (target, value, want) in [
        ("/act/orders:place", "orders/17", "/act/orders/17"),
        ("/act/orders:place", "17?x=1#y", "/act/17?x=1#y"),
        ("/act/orders:place", "./orders:view", "/act/orders:view"),
        // The request's query is the base's: a bare fragment keeps it.
        ("/act/orders:place?a=1", "#f", "/act/orders:place?a=1#f"),
    ] {
        let got = sent_location(target, RedirectGrant::None, 201, value).unwrap_or_else(|e| panic!("{value:?}: {e}"));
        assert_eq!(got.as_deref(), Some(want), "{value:?} against {target}");
    }
}

/// Form 3 is admitted wherever form 1 is: 201 under every grant, 302 and 303 under same-origin or listed-origins.
#[test]
fn a_relative_location_is_admitted_for_201_under_every_grant_and_for_a_redirect_only_under_a_redirect_grant() {
    for grant in [RedirectGrant::None, RedirectGrant::SameOrigin, RedirectGrant::ListedOrigins] {
        assert_eq!(
            sent_location("/act/orders:place", grant, 201, "orders/17").unwrap().as_deref(),
            Some("/act/orders/17"),
            "201 under {grant:?}"
        );
    }
    for status in [302, 303] {
        for grant in [RedirectGrant::SameOrigin, RedirectGrant::ListedOrigins] {
            assert_eq!(
                sent_location("/act/orders:place", grant, status, "orders/17").unwrap().as_deref(),
                Some("/act/orders/17"),
                "{status} under {grant:?}"
            );
        }
        // Negative: with no redirect grant a redirect is refused, relative value or not.
        assert!(
            sent_location("/act/orders:place", RedirectGrant::None, status, "orders/17").is_err(),
            "{status} with no grant"
        );
    }
}

#[test]
fn a_refused_relative_location_is_sticky_and_names_the_dot_slash_form() {
    let mut f = HttpFrame::root(&entry("POST").with_target("/act/orders:place"))
        .with_rules(Some(loc_rules(VerbKind::Action, RedirectGrant::SameOrigin)));
    f.call_set_status(201).unwrap();
    let d = f.call_set_header("Location", "orders:view").expect_err("a first segment with a colon is refused");
    assert!(d.contains("./"), "{d}");
    assert!(f.refusal().is_some_and(|r| r.contains("./")), "the refusal is sticky");
    for bad in ["..//evil.example/", "../..//evil.example/", ".\\evil.example/", "%2F%2Fevil.example/", ""] {
        let mut f = HttpFrame::root(&entry("POST").with_target("/act/orders:place"))
            .with_rules(Some(loc_rules(VerbKind::Action, RedirectGrant::SameOrigin)));
        assert!(f.call_set_header("Location", bad).is_err(), "{bad:?} was accepted");
    }
}

/// A frame that sees the synthetic request resolves against the URL a request to its own route would have, with no
/// query. The route here has one more segment than the root's, so the same value reads differently.
#[test]
fn a_synthetic_frame_resolves_against_its_own_route_with_no_query() {
    let rules = || Some(loc_rules(VerbKind::Action, RedirectGrant::None));
    let mut deep = HttpFrame::synthetic(VerbKind::Action).with_route("/act/deep/orders:place").with_rules(rules());
    deep.call_set_header("Location", "..//evil.example/")
        .expect("one dot segment up from /act/deep/ leaves /act//evil.example/, which starts with /act");
    deep.call_set_header("Location", "../..//evil.example/").expect_err("two up leaves a leading //");
    // The same value against a root frame at /act/orders:place is a leading //.
    let mut root = HttpFrame::root(&entry("POST").with_target("/act/orders:place")).with_rules(rules());
    root.call_set_header("Location", "..//evil.example/").expect_err("a leading // is refused");
    // The route decides, whatever the frame's kind.
    let mut other = HttpFrame::synthetic(VerbKind::Action).with_route("/act/orders:place").with_rules(rules());
    other.call_set_header("Location", "..//evil.example/").expect_err("the route decides, not the kind");
    // The accessor and facet kinds are synthetic too.
    let mut f = HttpFrame::synthetic(VerbKind::Function)
        .with_route("/act/orders:view")
        .with_rules(Some(loc_rules(VerbKind::Function, RedirectGrant::SameOrigin)));
    f.call_set_header("Location", "./orders:view").expect("the dot-slash form is accepted");
}

#[test]
fn the_route_a_frame_resolves_against_is_percent_encoded() {
    use crate::http_verb::frame::route_target;
    for (route, want) in [
        ("orders/17:place", "/act/orders/17:place"),
        ("a?b/c:get", "/act/a%3Fb/c:get"),
        ("a#b/c:get", "/act/a%23b/c:get"),
        ("t\\1/orders:place", "/act/t%5C1/orders:place"),
        ("a%2Fb/c:get", "/act/a%252Fb/c:get"),
        ("a|b/[c]/{d}/e^f:get", "/act/a%7Cb/%5Bc%5D/%7Bd%7D/e%5Ef:get"),
        ("caf\u{e9}/x:get", "/act/caf%C3%A9/x:get"),
    ] {
        assert_eq!(route_target(route), want, "{route:?}");
    }
}

/// An object path holding `?`, `%` or `\` must not change the structure of the base, in an accessor, a facet or a
/// synthetic frame alike.
#[test]
fn a_frame_whose_route_holds_url_syntax_resolves_against_the_encoded_route() {
    use crate::http_verb::frame::route_target;
    let rules = || Some(loc_rules(VerbKind::Action, RedirectGrant::None));
    let route = route_target("a?b/c%2Fd/e\\f:get");
    let sent = |entry: HttpEntry, value: &str| -> String {
        let mut f = HttpFrame::root(&entry).with_route(&route).with_rules(rules());
        f.call_set_status(201).expect("a 201 takes a Location");
        f.call_set_header("Location", value).expect("accepted");
        f.assemble(0);
        assert_eq!(f.refusal(), None);
        let ctx = RequestContext::new("POST", vec![]);
        f.finish_root(&ctx);
        let (_, headers) = ctx.http_response().expect("response");
        headers.into_iter().find(|(n, _)| n == "location").map(|(_, v)| v).expect("sent")
    };
    for entry in [HttpEntry::accessor("GET"), HttpEntry::facet("POST")] {
        assert_eq!(sent(entry.clone(), "x"), "/act/a%3Fb/c%252Fd/x");
        assert_eq!(sent(entry.clone(), "#f"), "/act/a%3Fb/c%252Fd/e%5Cf:get#f");
        assert_eq!(sent(entry, "..//x"), "/act/a%3Fb//x");
    }
    // A synthetic frame resolves the same way: one level up leaves /act/a%3Fb/, three leave a leading //.
    let mut f = HttpFrame::synthetic(VerbKind::Action).with_route(&route).with_rules(rules());
    f.call_set_header("Location", "..//x").expect("two segments below the object part stay under /act");
    f.call_set_header("Location", "../../..//x").expect_err("three levels up leave //x");
}

#[test]
fn an_entrys_frame_target_is_the_requests_for_a_route_entry_and_the_encoded_route_otherwise() {
    assert_eq!(
        entry("POST").with_target("/act/a%2Fb/c:place?q=[1]").frame_target("a/b/c:place"),
        "/act/a%2Fb/c:place?q=[1]"
    );
    assert_eq!(HttpEntry::accessor("GET").frame_target("a?b/c:get"), "/act/a%3Fb/c:get");
    assert_eq!(HttpEntry::facet("POST").frame_target("a b/c:run"), "/act/a%20b/c:run");
}

#[test]
fn api_root_is_act_in_the_root_frame_and_in_a_synthetic_frame() {
    assert_eq!(HttpFrame::root(&entry("POST")).api_root(), "/act");
    assert_eq!(HttpFrame::root(&entry("GET").with_target("/act/orders:place?a=1")).api_root(), "/act");
    assert_eq!(HttpFrame::root(&HttpEntry::accessor("PUT")).api_root(), "/act");
    assert_eq!(HttpFrame::synthetic(VerbKind::Function).api_root(), "/act");
    assert_eq!(HttpFrame::synthetic(VerbKind::Action).with_route("/act/deep/x:y").api_root(), "/act");
}
