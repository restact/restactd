//! The response rules (ADR-0161 D11, D23), each pinned against the draft's text.

use super::response::*;
use crate::http_util::{guest_raisable, is_host_code, CODES};
use crate::wasm_exec::VerbKind::{Action, Function};
use RedirectGrant::{ListedOrigins, None as NoGrant, SameOrigin};

const MARK: &str = "SECRETMARKER";

fn refused<T: std::fmt::Debug>(r: Result<T, Refusal>) -> Refusal {
    r.expect_err("expected a refusal")
}

fn f(n: &str, v: &str) -> (String, String) {
    (n.to_string(), v.to_string())
}

// ---- status ---------------------------------------------------------------------------------

#[test]
fn function_baseline_statuses_are_admitted() {
    for s in [200, 204, 400, 403, 404, 409, 410, 415, 422] {
        for g in [NoGrant, SameOrigin, ListedOrigins] {
            check_status(Function, None, g, s).unwrap_or_else(|r| panic!("{s} {g:?}: {}", r.detail));
        }
    }
}

#[test]
fn action_baseline_statuses_are_admitted() {
    for s in [200, 201, 202, 204, 400, 403, 404, 409, 410, 415, 422] {
        check_status(Action, None, NoGrant, s).unwrap_or_else(|r| panic!("{s}: {}", r.detail));
    }
}

#[test]
fn a_redirect_needs_its_grant_and_its_kind() {
    for g in [SameOrigin, ListedOrigins] {
        check_status(Function, None, g, 302).unwrap();
        check_status(Action, None, g, 303).unwrap();
    }
    let r = refused(check_status(Function, None, NoGrant, 302));
    assert!(r.detail.contains("302"), "{}", r.detail);
    let r = refused(check_status(Action, None, NoGrant, 303));
    assert!(r.detail.contains("303"), "{}", r.detail);
}

#[test]
fn the_wrong_redirect_for_the_kind_names_the_right_one() {
    for g in [NoGrant, SameOrigin, ListedOrigins] {
        let a = refused(check_status(Action, None, g, 302));
        assert!(a.detail.contains("303"), "an action's 302 names 303: {}", a.detail);
        let fnc = refused(check_status(Function, None, g, 303));
        assert!(fnc.detail.contains("302"), "a function's 303 names 302: {}", fnc.detail);
    }
}

#[test]
fn every_refused_status_is_refused_with_its_number_in_the_detail() {
    let refused_all = [
        100, 101, 102, 103, 206, 301, 304, 305, 307, 308, 401, 407, 408, 412, 413, 416, 418, 421, 425, 429, 500, 501,
        502, 503, 504, 599, 300, 205, 207,
    ];
    for s in refused_all {
        for kind in [Function, Action] {
            for g in [NoGrant, SameOrigin, ListedOrigins] {
                let r = refused(check_status(kind, None, g, s));
                assert!(r.detail.contains(&s.to_string()), "{s}: {}", r.detail);
            }
        }
    }
}

#[test]
fn a_status_outside_100_to_599_is_refused() {
    for s in [0, 1, 99, 600, 999, 1000, 65535] {
        refused(check_status(Function, None, SameOrigin, s));
        refused(check_status(Action, None, SameOrigin, s));
    }
}

#[test]
fn a_function_cannot_create_and_an_action_has_no_302() {
    for s in [201, 202, 303] {
        refused(check_status(Function, None, ListedOrigins, s));
    }
    refused(check_status(Action, None, ListedOrigins, 302));
}

#[test]
fn accessor_names_never_redirect_even_under_a_grant() {
    for (name, kind) in [
        ("get", Function),
        ("list", Function),
        ("create", Action),
        ("update", Action),
        ("set", Action),
        ("delete", Action),
    ] {
        for s in [302, 303] {
            for g in [SameOrigin, ListedOrigins] {
                refused(check_status(kind, Some(name), g, s));
            }
        }
        check_status(kind, Some(name), SameOrigin, 200).unwrap();
        check_status(kind, Some(name), SameOrigin, 404).unwrap();
    }
}

#[test]
fn accessor_201_is_for_create_only() {
    check_status(Action, Some("create"), NoGrant, 201).unwrap();
    for name in ["update", "set", "delete"] {
        refused(check_status(Action, Some(name), NoGrant, 201));
    }
    for name in ["get", "list"] {
        refused(check_status(Function, Some(name), NoGrant, 201));
    }
}

#[test]
fn accessor_204_is_for_create_update_set_delete_only() {
    for name in ["create", "update", "set", "delete"] {
        check_status(Action, Some(name), NoGrant, 204).unwrap();
    }
    for name in ["get", "list"] {
        refused(check_status(Function, Some(name), NoGrant, 204));
    }
}

#[test]
fn a_non_accessor_name_keeps_the_plain_baseline() {
    check_status(Action, Some("transfer"), NoGrant, 201).unwrap();
    check_status(Function, Some("lookup"), SameOrigin, 302).unwrap();
}

// ---- header fields --------------------------------------------------------------------------

#[test]
fn the_four_allowed_names_pass_case_insensitively() {
    for n in ["Content-Disposition", "content-disposition", "Cache-Control", "CONTENT-LANGUAGE", "Location", "lOcAtIoN"] {
        check_header_field(n, "x").unwrap_or_else(|r| panic!("{n}: {}", r.detail));
    }
}

#[test]
fn every_other_field_is_refused_and_named_without_its_value() {
    let names = [
        "Set-Cookie",
        "Clear-Site-Data",
        "Strict-Transport-Security",
        "Alt-Svc",
        "NEL",
        "Report-To",
        "Reporting-Endpoints",
        "Refresh",
        "WWW-Authenticate",
        "Proxy-Authenticate",
        "Access-Control-Allow-Origin",
        "Access-Control-Allow-Credentials",
        "X-Accel-Redirect",
        "X-Accel-Buffering",
        "X-Sendfile",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "Upgrade",
        "Keep-Alive",
        "Restact-Anything",
        "restact-trace",
        "ETag",
        "Last-Modified",
        "Content-Type",
        "X-Custom",
        "set-cookie",
    ];
    for n in names {
        let r = refused(check_header_field(n, MARK));
        assert!(r.detail.to_lowercase().contains(&n.to_lowercase()), "{n}: {}", r.detail);
        assert!(!r.detail.contains(MARK), "{n} echoed the value: {}", r.detail);
    }
}

#[test]
fn value_characters_are_visible_ascii_space_and_tab() {
    check_header_field("Location", "a b\tc~!").unwrap();
    for bad in ["a\nb", "a\rb", "a\r\n b", "a\0b", "a\x7fb", "caf\u{e9}", "a\u{85}b", "a\x0bb", "a\x1bb"] {
        let r = refused(check_header_field("Location", bad));
        assert!(r.detail.contains("Location") || r.detail.to_lowercase().contains("location"), "{}", r.detail);
    }
}

#[test]
fn a_field_set_twice_is_refused_whatever_the_case() {
    let r = refused(check_header_set(&[f("Content-Language", "en"), f("content-language", "fr")]));
    assert!(r.detail.to_lowercase().contains("content-language"), "{}", r.detail);
    check_header_set(&[f("Content-Language", "en"), f("Location", "/a")]).unwrap();
}

#[test]
fn header_total_is_8192_inclusive_with_names_counted() {
    let name = "Content-Language";
    let at = "a".repeat(8192 - name.len());
    check_header_set(&[f(name, &at)]).expect("exactly 8192 bytes passes");
    let over = "a".repeat(8192 - name.len() + 1);
    let r = refused(check_header_set(&[f(name, &over)]));
    assert!(r.detail.to_lowercase().contains("content-language"), "{}", r.detail);
    assert!(!r.detail.contains(&over[..64]), "the detail repeats the value");
}

#[test]
fn header_total_spans_fields() {
    let a = f("Location", &"a".repeat(4000));
    let ok = f("Content-Language", &"b".repeat(8192 - 8 - 4000 - 16));
    check_header_set(&[a.clone(), ok]).unwrap();
    let over = f("Content-Language", &"b".repeat(8192 - 8 - 4000 - 16 + 1));
    refused(check_header_set(&[a, over]));
}

// ---- Content-Disposition --------------------------------------------------------------------

#[test]
fn disposition_types_inline_and_attachment_rebuild() {
    assert!(rebuild_content_disposition("inline").unwrap().starts_with("inline"));
    assert!(rebuild_content_disposition("attachment").unwrap().starts_with("attachment"));
    assert!(rebuild_content_disposition("ATTACHMENT").unwrap().starts_with("attachment"));
}

#[test]
fn disposition_is_built_by_the_host_not_echoed() {
    let out = rebuild_content_disposition("Attachment;   FILENAME = \"a.txt\"").unwrap();
    assert!(out.starts_with("attachment"), "{out}");
    assert!(out.contains("a.txt"), "{out}");
    assert!(!out.contains("FILENAME") && !out.contains("Attachment") && !out.contains("  "), "{out}");
    let token = rebuild_content_disposition("attachment; filename=a.txt").unwrap();
    assert!(token.contains("a.txt"), "{token}");
}

#[test]
fn disposition_filename_star_is_decoded_and_rebuilt() {
    let out = rebuild_content_disposition("attachment; filename*=UTF-8''na%C3%AFve.txt").unwrap();
    assert!(out.contains("na%C3%AFve.txt"), "a non-ASCII name goes out as RFC 8187: {out}");
    assert!(!out.contains('\r') && !out.contains('\n'));
}

#[test]
fn disposition_refuses_other_types_and_parameters() {
    for bad in [
        "form-data",
        "form-data; name=x",
        "",
        ";",
        "attachment; creation-date=\"x\"",
        "attachment; size=1",
        "attachment; name=\"a\"",
        "attachment; filename=\"a\"; foo=bar",
    ] {
        refused(rebuild_content_disposition(bad));
    }
}

#[test]
fn disposition_refuses_forbidden_filename_characters() {
    for bad in [
        "attachment; filename=\"a/b\"",
        "attachment; filename=\"a\\\\b\"",
        "attachment; filename=\"a\\\"b\"",
        "attachment; filename=\"a%b\"",
        "attachment; filename=\"a\x01b\"",
        "attachment; filename=\"a\r\nSet-Cookie: x=1\"",
        "attachment; filename*=UTF-8''a%2Fb",
        "attachment; filename*=UTF-8''a%5Cb",
        "attachment; filename*=UTF-8''a%22b",
        "attachment; filename*=UTF-8''a%25b",
        "attachment; filename*=UTF-8''a%00b",
        "attachment; filename*=UTF-8''a%0Ab",
        "attachment; filename*=UTF-8''a%7Fb",
        "attachment; filename*=UTF-8''a%C2%9Bb",
    ] {
        refused(rebuild_content_disposition(bad));
    }
}

#[test]
fn disposition_refuses_file_names_by_general_category() {
    // Reached through `filename*`, the only way a non-ASCII code point gets into the name.
    let mut accepted = Vec::new();
    for (cp, enc) in [
        ("U+FFFE Cn noncharacter", "%EF%BF%BE"),
        ("U+FDD0 Cn noncharacter", "%EF%B7%90"),
        ("U+0378 Cn unassigned", "%CD%B8"),
        ("U+E000 Co private use", "%EE%80%80"),
        ("U+F0000 Co plane 15", "%F3%B0%80%80"),
        ("U+00A0 Zs no-break space", "%C2%A0"),
        ("U+2000 Zs en quad", "%E2%80%80"),
        ("U+3000 Zs ideographic space", "%E3%80%80"),
        ("U+200B Cf zero width space", "%E2%80%8B"),
        ("U+FEFF Cf byte order mark", "%EF%BB%BF"),
        ("U+2028 Zl line separator", "%E2%80%A8"),
        ("U+2029 Zp paragraph separator", "%E2%80%A9"),
    ] {
        let v = format!("attachment; filename*=UTF-8''a{enc}b.txt");
        if rebuild_content_disposition(&v).is_ok() {
            accepted.push(cp);
        }
    }
    assert!(accepted.is_empty(), "accepted in a file name: {accepted:?}");
}

#[test]
fn disposition_accepts_ordinary_spaces_and_non_ascii_names() {
    let q = rebuild_content_disposition("attachment; filename=\"a b.txt\"").expect("a space in a quoted name");
    assert!(q.contains("a b.txt") || q.contains("a%20b.txt"), "{q}");
    let s = rebuild_content_disposition("attachment; filename*=UTF-8''a%20b.txt").expect("an encoded space");
    assert!(s.contains("a b.txt") || s.contains("a%20b.txt"), "{s}");
    for (what, enc) in [("e acute", "%C3%A9"), ("CJK", "%E4%B8%AD"), ("emoji U+1F600", "%F0%9F%98%80")] {
        let out = rebuild_content_disposition(&format!("attachment; filename*=UTF-8''x{enc}y.txt"))
            .unwrap_or_else(|r| panic!("{what} was refused: {}", r.detail));
        assert!(out.contains(&format!("x{enc}y.txt")), "{what} is carried as RFC 8187: {out}");
    }
}

#[test]
fn disposition_filename_length_is_255_utf8_bytes_decoded() {
    let ok = "a".repeat(255);
    rebuild_content_disposition(&format!("attachment; filename=\"{ok}\"")).expect("255 bytes");
    refused(rebuild_content_disposition(&format!("attachment; filename=\"{}\"", "a".repeat(256))));
    let enc = |n: usize| "%C3%A9".repeat(n);
    rebuild_content_disposition(&format!("attachment; filename*=UTF-8''{}", enc(127))).expect("254 bytes decoded");
    refused(rebuild_content_disposition(&format!("attachment; filename*=UTF-8''{}", enc(128))));
}

#[test]
fn disposition_refusal_never_repeats_the_verbs_text() {
    for bad in [
        format!("attachment; filename=\"a/{MARK}\""),
        format!("attachment; {MARK}=1"),
        format!("{MARK}; filename=\"a\""),
        format!("attachment; filename*=UTF-8''{MARK}%2F"),
    ] {
        let r = refused(rebuild_content_disposition(&bad));
        assert!(!r.detail.contains(MARK), "{bad}: {}", r.detail);
        assert!(!r.detail.is_empty());
    }
}

// ---- Cache-Control --------------------------------------------------------------------------

#[test]
fn a_function_may_add_the_two_directives() {
    for v in ["no-store", "must-revalidate", "no-store, must-revalidate", "must-revalidate,no-store"] {
        check_cache_control(Function, v).unwrap_or_else(|r| panic!("{v}: {}", r.detail));
    }
}

#[test]
fn any_other_directive_is_refused_listing_the_two_and_not_the_value() {
    for v in ["public", "max-age=3600", "no-cache", "private", "no-store, max-age=1", "immutable", ""] {
        let r = refused(check_cache_control(Function, v));
        assert!(r.detail.contains("no-store") && r.detail.contains("must-revalidate"), "{v}: {}", r.detail);
    }
    let r = refused(check_cache_control(Function, &format!("max-age={MARK}")));
    assert!(!r.detail.contains(MARK), "{}", r.detail);
}

#[test]
fn an_action_may_not_set_cache_control_at_all() {
    for v in ["no-store", "must-revalidate", "public"] {
        refused(check_cache_control(Action, v));
    }
}

// ---- Content-Language -----------------------------------------------------------------------

#[test]
fn language_tags_pass() {
    for v in ["en", "en-US", "en, fr-CA", "zh-Hant-TW", "de-DE-1996"] {
        check_content_language(v).unwrap_or_else(|r| panic!("{v}: {}", r.detail));
    }
}

#[test]
fn malformed_language_lists_are_refused() {
    for v in ["", "en_US", "e", "en-", "en,", "*", "en us", "en-toolongsubtag9", "en;q=0.5"] {
        refused(check_content_language(v));
    }
}

// ---- Location -------------------------------------------------------------------------------

const PARTNER: &str = "https://partner.example";

#[derive(Clone, Copy, Debug)]
enum G {
    Any,
    Same,
    Listed,
}

/// The draft's test-vector table, row for row.
fn vectors() -> Vec<(String, G, bool)> {
    let v = |s: &str, g: G, ok: bool| (s.to_string(), g, ok);
    vec![
        v("/a/b", G::Any, true),
        v("/a/b?c=d#e", G::Any, true),
        v("//evil.example/", G::Any, false),
        v("/\\evil.example/", G::Any, false),
        v("/%5Cevil.example/", G::Any, false),
        v("/%2F%2Fevil.example/", G::Any, false),
        v("/\t/evil.example/", G::Any, false),
        v("/\n/evil.example/", G::Any, false),
        v("https:evil.example", G::Any, false),
        v("javascript:alert(1)", G::Any, false),
        v("evil.example/x", G::Any, false),
        v("https://partner.example/cb", G::Same, false),
        v("https://partner.example/cb", G::Listed, true),
        v("https://user@partner.example/cb", G::Listed, false),
        v("https://partner.example\\@evil.example/cb", G::Listed, false),
    ]
}

fn grants_for(g: G) -> Vec<RedirectGrant> {
    match g {
        G::Any => vec![NoGrant, SameOrigin, ListedOrigins],
        G::Same => vec![SameOrigin],
        G::Listed => vec![ListedOrigins],
    }
}

#[test]
fn the_drafts_location_vectors() {
    for (value, g, ok) in vectors() {
        for grant in grants_for(g) {
            let r = check_location(&value, grant, &[PARTNER]);
            assert_eq!(r.is_ok(), ok, "{value:?} under {grant:?}: {r:?}");
        }
    }
}

#[test]
fn an_absolute_url_needs_the_listed_origins_grant() {
    for grant in [NoGrant, SameOrigin] {
        refused(check_location("https://partner.example/cb", grant, &[PARTNER]));
    }
}

#[test]
fn a_listed_origin_is_compared_exactly() {
    let l = ListedOrigins;
    for bad in [
        "http://partner.example/cb",
        "https://partner.example:8443/cb",
        "https://sub.partner.example/cb",
        "https://partner.example.evil.example/cb",
        "https://other.example/cb",
        "https://PARTNER.example@evil.example/cb",
    ] {
        refused(check_location(bad, l, &[PARTNER]));
    }
    check_location("https://partner.example/cb?x=1#frag", l, &[PARTNER]).unwrap();
    check_location("https://partner.example/cb", l, &[PARTNER, "https://other.example"]).unwrap();
    refused(check_location("https://partner.example/cb", l, &[]));
}

#[test]
fn an_absolute_form_refuses_the_same_hazards_as_a_path() {
    let l = ListedOrigins;
    for bad in [
        "https://partner.example/a b",
        "https://partner.example/\t",
        "https://partner.example/%2Fx",
        "https://partner.example/%5cx",
        "https://partner.example/a\\b",
    ] {
        refused(check_location(bad, l, &[PARTNER]));
    }
}

#[test]
fn a_path_refuses_encoded_slashes_in_either_case_and_spaces() {
    for bad in ["/%2f%2fevil.example/", "/a%5cb", "/a b", "/a\x01b", "/a\x7fb", ""] {
        refused(check_location(bad, SameOrigin, &[]));
    }
    for ok in ["/", "/a//b", "/a/%20b", "/a?b=c/d", "/a#f"] {
        check_location(ok, NoGrant, &[]).unwrap_or_else(|r| panic!("{ok}: {}", r.detail));
    }
}

#[test]
fn location_is_at_most_2048_bytes() {
    let ok = format!("/{}", "a".repeat(2047));
    check_location(&ok, SameOrigin, &[]).expect("2048 bytes");
    let over = format!("/{}", "a".repeat(2048));
    refused(check_location(&over, SameOrigin, &[]));
    let long_abs = format!("https://partner.example/{}", "a".repeat(2048));
    refused(check_location(&long_abs, ListedOrigins, &[PARTNER]));
}

#[test]
fn a_location_refusal_does_not_repeat_the_value() {
    let r = refused(check_location(&format!("//{MARK}.example/"), SameOrigin, &[]));
    assert!(!r.detail.contains(MARK), "{}", r.detail);
}

#[test]
fn the_placeholder_origin_is_the_invalid_tld() {
    assert_eq!(PLACEHOLDER_ORIGIN, "https://origin.invalid");
}

// ---- content type ---------------------------------------------------------------------------

const DECLARED: &[&str] = &["application/json", "text/html"];

#[test]
fn a_declared_type_passes_with_case_and_parameters() {
    for v in ["application/json", "Application/JSON", "application/json; charset=utf-8", "text/html;charset=utf-8"] {
        check_content_type(v, DECLARED).unwrap_or_else(|r| panic!("{v}: {}", r.detail));
    }
}

#[test]
fn an_undeclared_or_malformed_type_is_refused() {
    for v in [
        "text/plain",
        "image/png",
        "application/problem+json",
        "text/event-stream",
        "application/json, text/html",
        "application/json\r\nX-Evil: 1",
        "application/json\x01",
        "application/json\0",
        "",
        "json",
    ] {
        refused(check_content_type(v, DECLARED));
    }
}

// ---- the assembled response -----------------------------------------------------------------

fn rules<'a>(kind: crate::wasm_exec::VerbKind, grant: RedirectGrant) -> ResponseRules<'a> {
    ResponseRules { kind, accessor: None, grant, listed_origins: &[PARTNER], declared_types: DECLARED }
}

fn resp<'a>(status: u16, headers: &'a [(String, String)], body_len: usize) -> AssembledResponse<'a> {
    AssembledResponse { status, headers, content_type: None, body_len }
}

#[test]
fn a_plain_200_with_a_body_passes() {
    check_response(&rules(Function, NoGrant), &resp(200, &[], 10)).unwrap();
    check_response(&rules(Action, NoGrant), &resp(200, &[], 0)).unwrap();
}

#[test]
fn a_204_has_an_empty_body() {
    check_response(&rules(Action, NoGrant), &resp(204, &[], 0)).unwrap();
    let r = refused(check_response(&rules(Action, NoGrant), &resp(204, &[], 1)));
    assert!(r.detail.contains("204"), "{}", r.detail);
}

#[test]
fn location_comes_only_with_201_302_303() {
    let h = [f("Location", "/a")];
    refused(check_response(&rules(Action, SameOrigin), &resp(200, &h, 0)));
    refused(check_response(&rules(Action, SameOrigin), &resp(204, &h, 0)));
    refused(check_response(&rules(Action, SameOrigin), &resp(409, &h, 0)));
    check_response(&rules(Action, NoGrant), &resp(201, &h, 0)).unwrap();
    check_response(&rules(Action, SameOrigin), &resp(303, &h, 0)).unwrap();
    check_response(&rules(Function, SameOrigin), &resp(302, &h, 0)).unwrap();
}

#[test]
fn a_redirect_needs_a_location_and_a_grant() {
    refused(check_response(&rules(Action, SameOrigin), &resp(303, &[], 0)));
    refused(check_response(&rules(Function, SameOrigin), &resp(302, &[], 0)));
    let h = [f("Location", "/a")];
    refused(check_response(&rules(Action, NoGrant), &resp(303, &h, 0)));
    refused(check_response(&rules(Function, NoGrant), &resp(302, &h, 0)));
}

#[test]
fn a_202_never_carries_a_location() {
    let h = [f("Location", "/a")];
    refused(check_response(&rules(Action, ListedOrigins), &resp(202, &h, 0)));
    check_response(&rules(Action, ListedOrigins), &resp(202, &[], 0)).unwrap();
}

#[test]
fn the_location_grammar_runs_inside_the_assembled_check() {
    let evil = [f("Location", "//evil.example/")];
    refused(check_response(&rules(Action, ListedOrigins), &resp(303, &evil, 0)));
    refused(check_response(&rules(Action, NoGrant), &resp(201, &evil, 0)));
    let abs = [f("Location", "https://partner.example/cb")];
    check_response(&rules(Action, ListedOrigins), &resp(303, &abs, 0)).unwrap();
    refused(check_response(&rules(Action, SameOrigin), &resp(303, &abs, 0)));
    check_response(&rules(Action, ListedOrigins), &resp(201, &abs, 0)).unwrap();
    refused(check_response(&rules(Action, NoGrant), &resp(201, &abs, 0)));
}

#[test]
fn the_assembled_check_runs_every_field_rule() {
    let r = rules(Function, NoGrant);
    refused(check_response(&r, &resp(200, &[f("Set-Cookie", MARK)], 0)));
    refused(check_response(&r, &resp(200, &[f("Cache-Control", "public")], 0)));
    refused(check_response(&r, &resp(200, &[f("Content-Language", "en_US")], 0)));
    refused(check_response(&r, &resp(200, &[f("Content-Disposition", "form-data")], 0)));
    refused(check_response(&r, &resp(200, &[f("Content-Language", "en"), f("content-language", "fr")], 0)));
    refused(check_response(&r, &resp(200, &[f("Content-Language", &"a".repeat(9000))], 0)));
    check_response(
        &r,
        &resp(
            200,
            &[f("Cache-Control", "no-store"), f("Content-Language", "en"), f("Content-Disposition", "inline")],
            3,
        ),
    )
    .unwrap();
}

#[test]
fn an_action_cache_control_is_refused_in_the_assembled_check() {
    refused(check_response(&rules(Action, NoGrant), &resp(200, &[f("Cache-Control", "no-store")], 0)));
}

#[test]
fn the_assembled_check_applies_the_status_table_and_the_accessor_subset() {
    refused(check_response(&rules(Function, NoGrant), &resp(500, &[], 0)));
    refused(check_response(&rules(Function, NoGrant), &resp(301, &[], 0)));
    let mut r = rules(Action, SameOrigin);
    r.accessor = Some("update");
    refused(check_response(&r, &resp(201, &[], 0)));
    check_response(&r, &resp(204, &[], 0)).unwrap();
    let h = [f("Location", "/a")];
    refused(check_response(&r, &resp(303, &h, 0)));
}

#[test]
fn the_assembled_check_applies_the_declared_content_types() {
    let r = rules(Function, NoGrant);
    let mut ok = resp(200, &[], 1);
    ok.content_type = Some("text/html; charset=utf-8");
    check_response(&r, &ok).unwrap();
    for bad in ["text/plain", "application/json, text/html", "text/html\r\nX: y"] {
        let mut a = resp(200, &[], 1);
        a.content_type = Some(bad);
        refused(check_response(&r, &a));
    }
}

#[test]
fn an_assembled_refusal_never_repeats_a_header_value() {
    let r = rules(Function, NoGrant);
    for h in [
        f("Cache-Control", &format!("max-age={MARK}")),
        f("Content-Disposition", &format!("attachment; filename=\"{MARK}/x\"")),
        f("Set-Cookie", MARK),
        f("Location", &format!("//{MARK}")),
    ] {
        let e = refused(check_response(&r, &resp(200, std::slice::from_ref(&h), 0)));
        assert!(!e.detail.contains(MARK), "{}: {}", h.0, e.detail);
    }
}

// ---- codes (D23) ----------------------------------------------------------------------------

#[test]
fn the_two_new_host_codes_have_rows_and_no_guest_can_raise_them() {
    for (code, status) in [("invalid-verb-response", 500u16), ("signature-invalid", 403)] {
        let row = CODES.iter().find(|r| r.0 == code).unwrap_or_else(|| panic!("CODES has no row for {code}"));
        assert_eq!(row.1, status, "{code}");
        assert!(!row.2, "{code} must not be guest-raisable");
        assert!(is_host_code(code), "{code}");
        assert!(!guest_raisable(code), "{code}");
    }
}

// ---- Location authority and grammar, format characters, parameters, stored values, raw totals ----

#[test]
fn an_empty_userinfo_or_authority_is_refused_in_the_absolute_form() {
    for bad in [
        "https://@partner.example/cb",
        "https://:@partner.example/cb",
        "https:///partner.example/cb",
        "https:////partner.example/cb",
        "https://?x=1",
        "https://#f",
    ] {
        refused(check_location(bad, ListedOrigins, &[PARTNER]));
    }
}

#[test]
fn brackets_and_a_second_fragment_mark_are_not_in_the_grammar() {
    for bad in ["/a[b]", "/a?x=[1]", "/a#b#c", "https://partner.example/a[b]", "https://partner.example/a#b#c"] {
        refused(check_location(bad, ListedOrigins, &[PARTNER]));
    }
}

#[test]
fn format_and_bidi_characters_in_a_file_name_are_refused() {
    for enc in ["%E2%80%AE", "%E2%80%A8", "%E2%80%A9", "%EF%BB%BF", "%E2%80%8B", "%C2%AD"] {
        let e = refused(rebuild_content_disposition(&format!("attachment; filename*=UTF-8''invoice{enc}fdp.exe")));
        assert!(!e.detail.contains("invoice"), "{}", e.detail);
    }
    refused(rebuild_content_disposition("attachment; filename=\"a\u{202e}b\""));
}

#[test]
fn content_type_parameters_follow_the_same_rules() {
    for bad in [
        "text/html; charset=\u{e9}",
        "text/html; x=\u{202e}",
        "text/html;text/plain",
        " text/html",
        "text/html;",
        "text/html; a=b;; c=d",
        "text/html; a=\"b",
        "text/html; a=b c",
        "text/html\t",
    ] {
        refused(check_content_type(bad, DECLARED));
    }
    check_content_type("text/html; charset=\"utf-8\"", DECLARED).unwrap();
    check_content_type("text/html; a=\"b;c\"; d=e", DECLARED).unwrap();
}

#[test]
fn the_servers_own_media_types_are_refused_even_when_declared() {
    let d = ["application/problem+json", "application/problem+xml", "text/event-stream", "text/html"];
    for t in ["application/problem+json", "Application/Problem+XML", "text/event-stream; charset=utf-8"] {
        refused(check_content_type(t, &d));
    }
    check_content_type("text/html", &d).unwrap();
}

#[test]
fn cache_control_trims_only_space_and_tab() {
    refused(check_cache_control(Function, "no-store\u{2028}"));
    refused(check_cache_control(Function, "no-store,\u{a0}must-revalidate"));
    check_cache_control(Function, " No-Store ,\tMust-Revalidate").unwrap();
}

#[test]
fn validate_header_runs_every_check_and_returns_the_value_to_store() {
    let r = rules(Function, SameOrigin);
    assert_eq!(validate_header(&r, "Cache-Control", "no-store").unwrap(), "no-store");
    assert_eq!(validate_header(&r, "content-language", "en-US").unwrap(), "en-US");
    assert_eq!(validate_header(&r, "Location", "/a").unwrap(), "/a");
    refused(validate_header(&r, "Set-Cookie", "x"));
    refused(validate_header(&r, "Location", "//evil.example/"));
    refused(validate_header(&r, "Location", "/a\nb"));
    refused(validate_header(&r, "Cache-Control", "public"));
    refused(validate_header(&rules(Action, NoGrant), "Cache-Control", "no-store"));
    refused(validate_header(&r, "Content-Disposition", "form-data"));
}

#[test]
fn the_stored_content_disposition_is_the_hosts_own_build() {
    let r = rules(Function, NoGrant);
    let raw = "attachment; filename=\"invoice.pdf\"; filename*=UTF-8''payload.exe";
    let stored = validate_header(&r, "Content-Disposition", raw).unwrap();
    assert!(stored.contains("payload.exe") && !stored.contains("invoice.pdf"), "{stored}");
    assert_eq!(stored.matches("filename").count(), 1, "{stored}");
    assert_eq!(validate_header(&r, "Content-Disposition", &stored).unwrap(), stored, "the rebuild is idempotent");
    let ascii = rebuild_content_disposition("attachment; filename*=UTF-8''na%C3%AFve.txt").unwrap();
    assert_eq!(rebuild_content_disposition(&ascii).unwrap(), ascii);

    let h = [f("Content-Disposition", raw), f("Content-Language", "en")];
    let out = check_response(&r, &resp(200, &h, 0)).unwrap();
    assert_eq!(out.iter().find(|(n, _)| n.eq_ignore_ascii_case("content-disposition")).unwrap().1, stored);
    assert_eq!(out.len(), 2);
}

fn lang_of_len(n: usize) -> String {
    let mut s = String::from("aa");
    while s.len() + 3 <= n {
        s.push_str(",aa");
    }
    let rest = n - s.len();
    format!("{}{}", "a".repeat(rest), s)
}

#[test]
fn the_8192_total_counts_the_stored_values() {
    let r = rules(Function, NoGrant);
    let cd = format!("attachment; filename*=UTF-8''{}", "%C3%A9".repeat(127));
    let stored = rebuild_content_disposition(&cd).unwrap();
    assert!(stored.len() > cd.len());
    let names = "Content-Disposition".len() + "Content-Language".len();
    // The verb's raw text totals exactly 8192; the host's rebuild is longer, so the response is over.
    let lang = lang_of_len(8192 - names - cd.len());
    let h = [f("Content-Disposition", &cd), f("Content-Language", &lang)];
    check_header_set(&h).expect("the raw values fit");
    refused(check_response(&r, &resp(200, &h, 0)));
    let lang_ok = lang_of_len(8192 - names - stored.len());
    let h = [f("Content-Disposition", &cd), f("Content-Language", &lang_ok)];
    check_response(&r, &resp(200, &h, 0)).expect("the stored values total exactly 8192");
}

#[test]
fn private_use_and_grandfathered_language_tags_pass() {
    for v in ["x-klingon", "i-klingon", "en, x-private-use", "X-Foo"] {
        check_content_language(v).unwrap_or_else(|r| panic!("{v}: {}", r.detail));
    }
    for v in ["x", "i", "i-", "x--a", "e", "x-toolongsubtag9"] {
        refused(check_content_language(v));
    }
}

#[test]
fn an_empty_filename_star_falls_back_to_a_good_filename() {
    let out = rebuild_content_disposition("attachment; filename*=UTF-8''; filename=\"a.txt\"").unwrap();
    assert_eq!(out, "attachment; filename=\"a.txt\"");
    refused(rebuild_content_disposition("attachment; filename="));
}

#[test]
fn an_empty_file_name_sends_none() {
    for (raw, kind) in [
        ("attachment; filename=\"\"", "attachment"),
        ("attachment; filename*=UTF-8''", "attachment"),
        ("attachment; filename*=UTF-8'en'", "attachment"),
        ("attachment; filename=\"\"; filename*=UTF-8''", "attachment"),
        ("inline; filename=\"\"", "inline"),
    ] {
        let out = rebuild_content_disposition(raw).unwrap_or_else(|e| panic!("{raw}: refused {e:?}"));
        assert_eq!(out, kind, "{raw}");
    }
}

#[test]
fn a_non_empty_filename_star_wins_over_an_empty_filename() {
    let out = rebuild_content_disposition("attachment; filename=\"\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf").unwrap();
    assert!(out.contains("filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"), "{out}");
}

#[test]
fn a_name_the_server_does_not_send_is_still_checked() {
    for bad in [
        // A bad name beside an empty one.
        "attachment; filename*=UTF-8''; filename=\"a/b\"",
        // A bad name beside an empty one.
        "attachment; filename=\"\"; filename*=UTF-8''a%2Fb",
        // The only unsent name: filename* wins, so the bad filename is never sent.
        "attachment; filename=\"a/b\"; filename*=UTF-8''ok.txt",
    ] {
        refused(rebuild_content_disposition(bad));
    }
}

#[test]
fn an_accessors_redirect_refusal_says_accessors_cannot_redirect() {
    for (name, kind, s) in [("update", Action, 303), ("update", Action, 302), ("get", Function, 302), ("get", Function, 303)] {
        let e = refused(check_status(kind, Some(name), SameOrigin, s));
        assert!(e.detail.contains("accessor"), "{name} {s}: {}", e.detail);
        assert!(e.detail.contains(&s.to_string()), "{}", e.detail);
    }
}

#[test]
fn the_raw_total_is_counted_before_any_field_is_parsed() {
    let r = rules(Function, NoGrant);
    let padded = format!("attachment{}; filename=x", " ".repeat(9000));
    refused(check_response(&r, &resp(200, &[f("Content-Disposition", &padded)], 0)));
    refused(validate_header(&r, "Content-Disposition", &padded));

    // The rebuild is shorter than the raw text: raw 8258, stored far less.
    let cd = format!("attachment; filename=\"{}\"; filename*=UTF-8''x", "a".repeat(255));
    let names = "Content-Disposition".len() + "Content-Language".len();
    let lang = lang_of_len(8258 - names - cd.len());
    let h = [f("Content-Disposition", &cd), f("Content-Language", &lang)];
    refused(check_response(&r, &resp(200, &h, 0)));
}

#[test]
fn duplicates_are_refused_before_any_field_is_parsed() {
    let many: Vec<(String, String)> = (0..1_000_000).map(|_| f("Location", "/a")).collect();
    let e = refused(check_response(&rules(Action, SameOrigin), &resp(303, &many, 0)));
    assert!(e.detail.contains("more than once") || e.detail.contains("8192"), "{}", e.detail);
}

#[test]
fn whitespace_before_a_parameter_separator_is_admitted() {
    check_content_type("text/html; a=b ; c=d", DECLARED).unwrap();
    check_content_type("text/html ; a=\"b\" ; c=d", DECLARED).unwrap();
}

#[test]
fn cache_control_is_stored_trimmed_and_u0890_is_a_format_character() {
    let r = rules(Function, NoGrant);
    assert_eq!(validate_header(&r, "Cache-Control", " No-Store ").unwrap(), "No-Store");
    refused(rebuild_content_disposition("attachment; filename*=UTF-8''a%E0%A2%90b"));
    refused(rebuild_content_disposition("attachment; filename*=UTF-8''a%E0%A2%91b"));
}

// ---- the Location that is sent is the checked serialization ---------------------------------

fn sent(value: &str, grant: RedirectGrant, listed: &[&str]) -> String {
    check_location(value, grant, listed).unwrap_or_else(|r| panic!("{value:?}: {}", r.detail))
}

#[test]
fn dot_segments_are_resolved_in_the_value_that_is_sent() {
    for (raw, want) in [
        ("/a/./b/../c", "/a/c"),
        ("/a/%2e%2e/b", "/b"),
        ("/a/%2E%2E/b", "/b"),
        ("/a/%2e/b", "/a/b"),
        ("/a/b/..", "/a/"),
        ("/../x", "/x"),
        ("/a/../../b?q=1#f", "/b?q=1#f"),
    ] {
        assert_eq!(sent(raw, SameOrigin, &[]), want, "{raw}");
    }
}

#[test]
fn a_path_is_sent_without_the_placeholder_origin() {
    assert_eq!(sent("/a/b?c=d#e", NoGrant, &[]), "/a/b?c=d#e");
    assert_eq!(sent("/", NoGrant, &[]), "/");
    assert_eq!(sent("/a//b", NoGrant, &[]), "/a//b");
}

#[test]
fn a_listed_origin_is_sent_in_its_one_written_form() {
    let l = ListedOrigins;
    assert_eq!(sent("https://Example.COM:443/x", l, &["https://example.com"]), "https://example.com/x");
    assert_eq!(sent("https://EXAMPLE.com/a/%2e%2e/b", l, &["https://example.com"]), "https://example.com/b");
    assert_eq!(sent("https://Example.COM:8443/x#f", l, &["https://example.com:8443"]), "https://example.com:8443/x#f");
    assert_eq!(sent("https://partner.example", l, &[PARTNER]), "https://partner.example/");
    assert_eq!(sent("https://partner.example/cb?x=1#frag", l, &[PARTNER]), "https://partner.example/cb?x=1#frag");
}

#[test]
fn normalising_never_lets_a_refused_origin_through() {
    let l = ListedOrigins;
    refused(check_location("https://Example.COM:8443/x", l, &["https://example.com"]));
    refused(check_location("https://Example.COM/x", l, &[PARTNER]));
}

#[test]
fn an_apostrophe_in_a_query_is_sent_as_percent_27() {
    assert_eq!(sent("/a?q='x'", SameOrigin, &[]), "/a?q=%27x%27");
    assert_eq!(sent("https://partner.example/a?q='x'", ListedOrigins, &[PARTNER]), "https://partner.example/a?q=%27x%27");
    assert_eq!(sent("/a?x=%27", SameOrigin, &[]), "/a?x=%27");
}

#[test]
fn the_serialization_is_what_validate_header_returns_to_store() {
    let r = rules(Function, SameOrigin);
    assert_eq!(validate_header(&r, "Location", "/a/./b/../c?q='").unwrap(), "/a/c?q=%27");
    let r = rules(Action, ListedOrigins);
    assert_eq!(validate_header(&r, "location", "https://PARTNER.example:443/x").unwrap(), "https://partner.example/x");
}

#[test]
fn a_response_carries_the_serialized_location() {
    let h = [f("Location", "/a/%2e%2e/b?q='")];
    let stored = check_response(&rules(Function, SameOrigin), &resp(302, &h, 0)).unwrap();
    assert_eq!(stored, vec![f("Location", "/b?q=%27")]);
}

#[test]
fn a_serialization_past_2048_bytes_is_refused_like_a_longer_value() {
    // Each apostrophe is one byte raw and three serialized: "/a?" + 10 of them + filler.
    let pad = |n: usize| format!("/a?{}{}", "'".repeat(10), "x".repeat(n));
    let ok = pad(2015);
    assert_eq!(ok.len(), 2028, "raw length is under the cap");
    assert_eq!(sent(&ok, SameOrigin, &[]).len(), 2048);
    let over = pad(2016);
    assert!(over.len() <= 2048, "raw length is under the cap");
    refused(check_location(&over, SameOrigin, &[]));
    let abs = |n: usize| format!("https://partner.example/a?{}{}", "'".repeat(10), "x".repeat(n));
    let ok_abs = abs(2048 - "https://partner.example/a?".len() - 30);
    assert_eq!(sent(&ok_abs, ListedOrigins, &[PARTNER]).len(), 2048);
    refused(check_location(&abs(2048 - "https://partner.example/a?".len() - 29), ListedOrigins, &[PARTNER]));
}

#[test]
fn a_location_that_pushes_the_stored_total_past_8192_is_refused() {
    // The raw fields total 8189 bytes either way; only the apostrophes grow when stored.
    let tags = format!("en{}", ", en".repeat(1890));
    let loc = |c: &str| format!("/a?{}", c.repeat(600));
    let headers = |c: &str| [f("Location", &loc(c)), f("Content-Language", &tags)];
    let raw: usize = headers("x").iter().map(|(n, v)| n.len() + v.len()).sum();
    assert_eq!(raw, 8189);
    let r = rules(Function, SameOrigin);
    let h = headers("x");
    check_response(&r, &resp(302, &h, 0)).expect("the same set without apostrophes fits");
    let h = headers("'");
    let e = refused(check_response(&r, &resp(302, &h, 0)));
    assert!(e.detail.contains("8192"), "{}", e.detail);
}

#[test]
fn serializing_a_serialized_location_gives_it_back() {
    let mut rows: Vec<(String, RedirectGrant)> = Vec::new();
    for (value, g, ok) in vectors() {
        if !ok {
            continue;
        }
        for grant in grants_for(g) {
            rows.push((value.clone(), grant));
        }
    }
    assert!(!rows.is_empty());
    rows.extend(
        ["/a/./b/../c", "/a/%2e%2e/b?q='", "https://PARTNER.example:443/a/../b#f"]
            .map(|v| (v.to_string(), ListedOrigins)),
    );
    for (value, grant) in rows {
        let once = sent(&value, grant, &[PARTNER]);
        assert_eq!(sent(&once, grant, &[PARTNER]), once, "{value:?} under {grant:?}");
    }
}

#[test]
fn every_vector_keeps_its_accept_or_refuse_result_and_accepted_rows_are_sent_as_a_checked_value() {
    for (value, g, ok) in vectors() {
        for grant in grants_for(g) {
            match check_location(&value, grant, &[PARTNER]) {
                Ok(out) => {
                    assert!(ok, "{value:?} under {grant:?} was accepted");
                    assert!(!out.is_empty() && out.len() <= 2048, "{value:?}: {out:?}");
                    assert!(!out.contains('\\') && !out.bytes().any(|b| b < 0x20 || b == 0x7f), "{out:?}");
                    assert_eq!(sent(&out, grant, &[PARTNER]), out, "{value:?} under {grant:?}: the sent value re-checks to itself");
                }
                Err(r) => assert!(!ok, "{value:?} under {grant:?}: {}", r.detail),
            }
        }
    }
}

#[test]
fn a_path_that_resolves_to_a_network_path_reference_is_refused_under_every_grant() {
    // Dot segments leave an empty first segment, so the serialization would read `//evil.example/x`.
    for bad in [
        "/.//evil.example/x",
        "/..//evil.example/x",
        "/a/..//evil.example/x",
        "/%2e//evil.example/x",
        "/a/%2e%2e//evil.example/x",
        "/.//",
    ] {
        for grant in [NoGrant, SameOrigin, ListedOrigins] {
            let r = check_location(bad, grant, &[PARTNER]);
            assert!(r.is_err(), "{bad:?} under {grant:?} was sent as {r:?}");
        }
    }
}

#[test]
fn dot_segment_rows_and_their_accepted_neighbours_serialize_to_themselves() {
    for raw in [
        "/a/./b/../c",
        "/a/%2e%2e/b",
        "/a/%2E%2E/b",
        "/a/%2e/b",
        "/a/b/..",
        "/../x",
        "/a/../../b?q=1#f",
        "/./a//b",
        "/a//b",
        "/a/.//b",
    ] {
        let once = sent(raw, SameOrigin, &[]);
        assert!(!once.starts_with("//"), "{raw:?} -> {once:?}");
        assert_eq!(sent(&once, SameOrigin, &[]), once, "{raw:?}");
    }
    assert_eq!(sent("/./a//b", SameOrigin, &[]), "/a//b");
}

#[test]
fn every_generated_path_is_refused_or_sent_as_a_stable_single_origin_path() {
    let segs = [".", "..", "%2e", "%2E%2e", "", "a", "evil.example"];
    let mut accepted = 0usize;
    let mut stack: Vec<Vec<&str>> = segs.iter().map(|s| vec![*s]).collect();
    while let Some(parts) = stack.pop() {
        let value = format!("/{}", parts.join("/"));
        for grant in [NoGrant, SameOrigin, ListedOrigins] {
            if let Ok(out) = check_location(&value, grant, &[PARTNER]) {
                accepted += 1;
                assert!(out.starts_with('/') && !out.starts_with("//"), "{value:?} -> {out:?}");
                assert_eq!(check_location(&out, grant, &[PARTNER]).as_deref(), Ok(out.as_str()), "{value:?} -> {out:?}");
            }
        }
        if parts.len() < 4 {
            for s in segs {
                let mut next = parts.clone();
                next.push(s);
                stack.push(next);
            }
        }
    }
    assert!(accepted > 1000, "the sweep reached the accepting rows: {accepted}");
}
