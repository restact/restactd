//! Declared query parameters on a verb call (restactd#2206): decoding of the raw query, the two refusal
//! classes and the admission of declared names. The module under test is pure, so the cells need no host.
//!
//! `pairs` is the one place that reads a `ParsedQuery`'s shape; adapt it when the accessor differs.

use crate::http_verb::HttpDecl;
use crate::query_params::{
    admit, builtin_refusal, property_refusal, request_only_refusal, ParsedQuery, QueryRefusal, PRE_DISPATCH_NAMES,
};
use crate::wasm_exec::{InvokeError, VerbKind};
use crate::Preconditions;

fn pairs(raw: &str) -> Vec<(String, Vec<u8>)> {
    ParsedQuery::parse(raw).params().iter().map(|p| (p.name.clone(), p.value.clone())).collect()
}

fn decl(names: &[&str], any: bool) -> HttpDecl {
    HttpDecl {
        request_query: names.iter().map(|s| s.to_string()).collect(),
        request_query_any: any,
        ..Default::default()
    }
}

fn s(n: &str, v: &str) -> (String, Vec<u8>) {
    (n.to_string(), v.as_bytes().to_vec())
}

fn refusal(r: Result<Vec<(String, String)>, QueryRefusal>) -> QueryRefusal {
    r.expect_err("must be refused")
}

#[test]
fn decoding_follows_the_core_draft() {
    assert!(pairs("").is_empty());
    assert_eq!(pairs("a=1&b=2"), [s("a", "1"), s("b", "2")]);
    // An empty segment is skipped, a bare name has an empty value, the first '=' splits.
    assert_eq!(pairs("a=1&&b=2&"), [s("a", "1"), s("b", "2")]);
    assert_eq!(pairs("flag"), [s("flag", "")]);
    assert_eq!(pairs("a=b=c"), [s("a", "b=c")]);
    assert_eq!(pairs("=x"), [s("", "x")]);
    // '+' is a space, percent escapes decode, a malformed escape stands for itself.
    assert_eq!(pairs("a+b=c+d%20e"), [s("a b", "c d e")]);
    assert_eq!(pairs("%zz=%4"), [s("%zz", "%4")]);
    // A name is compared after decoding: %5F is '_'.
    assert_eq!(pairs("%5Fx=1"), [s("_x", "1")]);
    // Repeats keep request order.
    assert_eq!(pairs("t=a&u=z&t=b"), [s("t", "a"), s("u", "z"), s("t", "b")]);
    // A value is bytes; a name that is not UTF-8 decodes lossily and never equals a declared name.
    assert_eq!(pairs("n=%FF"), [("n".to_string(), vec![0xFF])]);
    assert_eq!(pairs("%FF=1")[0].0, "\u{FFFD}");
}

#[test]
fn the_request_only_refusal_names_the_first_offender_in_request_order() {
    let r = |raw: &str| request_only_refusal(&ParsedQuery::parse(raw));
    assert!(r("").is_none());
    assert!(r("a=1&input=x&tag=2").is_none(), "input is not request-only");
    let e = r("a=1&access_token=sekrit&_x=2").expect("access_token is refused");
    assert_eq!(e.parameter, "access_token");
    assert!(e.detail.contains("Authorization header"), "{}", e.detail);
    assert!(!e.detail.contains("sekrit"), "the credential is never echoed");
    let e = r("_x=2&access_token=s").expect("a '_' name is refused");
    assert_eq!(e.parameter, "_x");
    assert!(e.detail.contains("reserved for the protocol"), "{}", e.detail);
    assert!(!e.detail.contains("this server defines none"), "the server defines _cascade: {}", e.detail);
    // Decoded names: an escaped underscore is still one, and so is an escaped access_token.
    assert_eq!(r("%5Fx=1").expect("refused").parameter, "_x");
    assert_eq!(r("access%5Ftoken=1").expect("refused").parameter, "access_token");
    // Case-sensitive: neither of these is reserved.
    assert!(r("Access_Token=1&X_=1").is_none());
    // The parameter is bounded: a megabyte name does not echo back.
    let big = format!("_{}=1", "k".repeat(1_000_000));
    let e = r(&big).expect("refused");
    assert!(
        e.parameter.chars().count() <= 64 && e.detail.len() < 600,
        "bounded: {} / {}",
        e.parameter.len(),
        e.detail.len()
    );
}

#[test]
fn a_function_takes_input_and_an_action_does_not() {
    let q = ParsedQuery::parse("input=hi");
    assert!(
        admit(VerbKind::Function, None, &q).expect("a function reads input").is_empty(),
        "input is read elsewhere, never a declared pair"
    );
    let e = refusal(admit(VerbKind::Action, None, &q));
    assert_eq!(e.parameter, "input");
    assert!(e.detail.contains("'input' is refused on an action"), "{}", e.detail);
}

#[test]
fn a_non_http_verb_takes_only_input() {
    for kind in [VerbKind::Function, VerbKind::Action] {
        let e = refusal(admit(kind, None, &ParsedQuery::parse("input=a&tag=1")));
        if matches!(kind, VerbKind::Action) {
            assert_eq!(e.parameter, "input", "the first offender in request order");
            continue;
        }
        assert_eq!(e.parameter, "tag");
        assert!(e.detail.contains("this verb declares no query parameters"), "{}", e.detail);
    }
    // An HTTP verb declaring nothing is the same refusal, with the declaration's own sentence.
    let d = decl(&[], false);
    let e = refusal(admit(VerbKind::Function, Some(&d), &ParsedQuery::parse("tag=1")));
    assert!(e.detail.contains("is not declared in this verb's request_query"), "{}", e.detail);
}

#[test]
fn declared_names_are_kept_in_request_order_with_repeats() {
    let d = decl(&["tag", "n"], false);
    let got = admit(VerbKind::Action, Some(&d), &ParsedQuery::parse("tag=a&n=1&tag=b%20c&flag_not=")).err();
    assert_eq!(got.expect("flag_not is undeclared").parameter, "flag_not");
    let got = admit(VerbKind::Action, Some(&d), &ParsedQuery::parse("tag=a&n=1&tag=b%20c")).expect("all declared");
    assert_eq!(
        got,
        [("tag".into(), "a".into()), ("n".into(), "1".into()), ("tag".into(), "b c".into())],
        "repeats are kept, in order, decoded"
    );
    // Names are case-sensitive.
    assert_eq!(refusal(admit(VerbKind::Action, Some(&d), &ParsedQuery::parse("Tag=a"))).parameter, "Tag");
    // A declared name with no value is the empty string.
    assert_eq!(
        admit(VerbKind::Action, Some(&d), &ParsedQuery::parse("tag")).expect("ok"),
        [("tag".into(), String::new())]
    );
    // An empty name is never declared.
    assert_eq!(refusal(admit(VerbKind::Action, Some(&d), &ParsedQuery::parse("=x"))).parameter, "");
}

#[test]
fn star_drops_what_is_undeclared_and_never_what_is_reserved() {
    let d = decl(&["tag"], true);
    let got =
        admit(VerbKind::Function, Some(&d), &ParsedQuery::parse("zz=1&tag=a&input=i&yy=%FF")).expect("star accepts");
    assert_eq!(got, [("tag".into(), "a".into())], "undeclared names are dropped, even with a non-UTF-8 value");
    // The refusals of the core hold under '*'.
    for raw in ["_x=1", "access_token=a", "%5Fx=1"] {
        let e = refusal(admit(VerbKind::Function, Some(&d), &ParsedQuery::parse(raw)));
        assert!(e.parameter == "_x" || e.parameter == "access_token", "{raw}: {}", e.parameter);
    }
    assert_eq!(refusal(admit(VerbKind::Action, Some(&d), &ParsedQuery::parse("input=1"))).parameter, "input");
    // A parameter literally named '*' is not the star.
    assert!(decl(&["tag"], false).request_query.iter().all(|n| n != "*"));
    let plain = decl(&["tag"], false);
    assert_eq!(refusal(admit(VerbKind::Function, Some(&plain), &ParsedQuery::parse("*=1"))).parameter, "*");
}

#[test]
fn a_declared_value_must_be_utf_8() {
    let d = decl(&["tag"], true);
    let e = refusal(admit(VerbKind::Function, Some(&d), &ParsedQuery::parse("tag=%FF")));
    assert_eq!(e.parameter, "tag");
    assert!(e.detail.contains("not UTF-8"), "{}", e.detail);
    // A non-UTF-8 name is undeclared, not a decoding failure of a declared one.
    let plain = decl(&["tag"], false);
    assert!(refusal(admit(VerbKind::Function, Some(&plain), &ParsedQuery::parse("%FF=1")))
        .detail
        .contains("not declared"));
}

#[test]
fn the_refusal_names_the_first_offender_and_bounds_the_name() {
    let d = decl(&["tag"], false);
    assert_eq!(refusal(admit(VerbKind::Function, Some(&d), &ParsedQuery::parse("tag=1&b=2&a=3"))).parameter, "b");
    let big = format!("{}=1", "k".repeat(1_000_000));
    let e = refusal(admit(VerbKind::Function, Some(&d), &ParsedQuery::parse(&big)));
    assert!(e.parameter.chars().count() <= 64 && e.detail.len() < 600, "bounded: {}", e.detail.len());
    // A control character in a name is escaped in the detail, so it cannot forge a log line.
    let e = refusal(admit(VerbKind::Function, Some(&d), &ParsedQuery::parse("a%0Ab=1")));
    assert!(!e.detail.contains('\n'), "{:?}", e.detail);
}

#[test]
fn the_pre_dispatch_names_are_the_five_the_server_answers_first() {
    let mut got = PRE_DISPATCH_NAMES.to_vec();
    got.sort_unstable();
    assert_eq!(got, ["after", "ephemeral", "meta", "raw", "scope"]);
}

#[test]
fn the_fast_path_never_waves_through_input_on_an_action() {
    let only_input = ParsedQuery::parse("input=x");
    assert!(only_input.is_trivial_for(VerbKind::Function));
    assert!(!only_input.is_trivial_for(VerbKind::Action), "an action refuses ?input=");
    assert!(ParsedQuery::parse("").is_trivial_for(VerbKind::Action));
    assert!(ParsedQuery::parse("").is_trivial_for(VerbKind::Function));
    assert!(!ParsedQuery::parse("input=x&a=1").is_trivial_for(VerbKind::Function));
}

fn builtin(allowed: &[&str], raw: &str) -> Option<QueryRefusal> {
    builtin_refusal(allowed, "a fixed sentence", &ParsedQuery::parse(raw))
}

#[test]
fn a_built_in_request_that_takes_nothing_refuses_every_name() {
    for raw in ["", "&", "&&"] {
        assert_eq!(builtin(&[], raw), None, "{raw:?}");
    }
    for (raw, name) in [("zz=1", "zz"), ("zz", "zz"), ("=x", ""), ("input=1", "input")] {
        let e = builtin(&[], raw).expect("refused");
        assert_eq!(e.parameter, name, "{raw}");
        assert_eq!(e.detail, format!("query parameter '{name}' is not accepted: a fixed sentence"), "{raw}");
    }
    for (raw, name) in [("zz=1&access_token=s3cr3t", "access_token"), ("zz=1&_x=1", "_x")] {
        let e = builtin(&[], raw).expect("refused");
        assert_eq!(e.parameter, name, "a request-only name is reported first: {raw}");
        assert!(!e.detail.contains("s3cr3t"), "the value is echoed");
    }
}

#[test]
fn a_built_in_request_takes_only_its_allowed_names() {
    assert_eq!(builtin(&["meta", "raw"], "raw=1&meta=policy"), None);
    assert_eq!(builtin(&["meta"], "meta=access&raw=1").expect("refused").parameter, "raw");
    assert_eq!(builtin(&["scope", "after"], "after=1&after=2"), None, "a repeat is accepted");
    assert_eq!(builtin(&["meta"], "Meta=1").expect("case-sensitive").parameter, "Meta");
}

#[test]
fn a_built_in_refusal_bounds_and_escapes_the_name() {
    let e = builtin(&[], &format!("{}=1", "k".repeat(1_000_000))).expect("refused");
    assert_eq!(e.parameter.chars().count(), 64);
    assert!(e.detail.len() < 200, "{}", e.detail.len());
    let e = builtin(&[], "a%0Ab=1").expect("refused");
    assert!(e.detail.contains("a\\nb") && !e.detail.contains('\n'), "{:?}", e.detail);
}

#[test]
fn a_verb_property_refuses_every_name_and_reports_one() {
    let named = |raw: &str| property_refusal(&ParsedQuery::parse(raw)).map(|r| r.parameter);
    for none in ["", "&&"] {
        assert_eq!(named(none), None, "{none:?}");
    }
    for (raw, want) in [
        ("zz=1", "zz"),
        ("input=1", "input"),
        ("=1", ""),
        ("zz=1&aa=1", "zz"),
        ("zz=1&_x=1&access_token=t", "_x"),
        ("access_token=t&_cascade=refuse", "access_token"),
        ("zz=1&%5Fcascade=refuse", "_cascade"),
    ] {
        assert_eq!(named(raw).as_deref(), Some(want), "{raw}");
    }
    let detail = |raw: &str| property_refusal(&ParsedQuery::parse(raw)).expect("refused").detail;
    assert!(detail("zz=1").contains("a verb property takes no parameters"), "{}", detail("zz=1"));
    assert!(detail("_cascade=x").contains("only the DELETE of an object takes it"), "{}", detail("_cascade=x"));
}

#[test]
fn an_escaped_refusal_escapes_the_name_alone() {
    let r = property_refusal(&ParsedQuery::parse("bad%01=1")).expect("refused");
    assert_eq!(r.parameter, "bad\u{1}");
    let detail = r.detail.clone();
    let e = r.escaped();
    assert_eq!((e.parameter.as_str(), e.detail), ("bad\\u{1}", detail));
}

#[test]
fn a_query_refusal_replaces_a_malformed_header_and_is_a_bad_parameter() {
    let header_only = Preconditions { invalid: Some("bad header".into()), ..Preconditions::default() };
    assert!(matches!(header_only.refusal(), Some(InvokeError::Refused { detail, .. }) if detail == "bad header"));

    let query_only = Preconditions {
        invalid: Some("bad query".into()),
        refused_parameter: Some("zz".into()),
        ..Preconditions::default()
    };
    assert!(matches!(
        query_only.refusal(),
        Some(InvokeError::BadParameter { parameter, detail }) if parameter == "zz" && detail == "bad query"
    ));

    let mut h = axum::http::HeaderMap::new();
    h.insert("if-match", axum::http::HeaderValue::from_static("not-a-tag"));
    let mut both = Preconditions::from_headers_deferred(&h);
    assert!(both.invalid.is_some(), "control: the header is malformed");
    both.invalid = Some("bad query".into());
    both.refused_parameter = Some("zz".into());
    assert!(matches!(both.refusal(), Some(InvokeError::BadParameter { detail, .. }) if detail == "bad query"));

    assert!(Preconditions::default().refusal().is_none());
}
