//! The response rules (ADR-0161 D11, D23), each pinned against the draft's text.

use super::response::*;
use crate::http_util::{guest_raisable, is_host_code, CODES};
use crate::wasm_exec::VerbKind::{Action, Function};
use RedirectGrant::{ListedOrigins, None as NoGrant, SameOrigin};

const MARK: &str = "SECRETMARKER";
const PARTNER: &str = "https://partner.example";
const DECLARED: &[&str] = &["application/json", "text/html"];

fn refused<T: std::fmt::Debug>(r: Result<T, Refusal>) -> Refusal {
    r.expect_err("expected a refusal")
}

fn f(n: &str, v: &str) -> (String, String) {
    (n.to_string(), v.to_string())
}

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

// ---- the assembled response -----------------------------------------------------------------
fn rules<'a>(kind: crate::wasm_exec::VerbKind, grant: RedirectGrant) -> ResponseRules<'a> {
    ResponseRules { kind, accessor: None, grant, listed_origins: &[PARTNER], declared_types: DECLARED }
}

fn resp<'a>(status: u16, headers: &'a [(String, String)], body_len: usize) -> AssembledResponse<'a> {
    AssembledResponse { status, headers, content_type: None, body_len }
}

fn lang_of_len(n: usize) -> String {
    let mut s = String::from("aa");
    while s.len() + 3 <= n {
        s.push_str(",aa");
    }
    let rest = n - s.len();
    format!("{}{}", "a".repeat(rest), s)
}

// ---- the Location that is sent is the checked serialization ---------------------------------
fn sent(value: &str, grant: RedirectGrant, listed: &[&str]) -> String {
    check_location(value, grant, listed).unwrap_or_else(|r| panic!("{value:?}: {}", r.detail))
}

// ---- status ---------------------------------------------------------------------------------

#[test]
fn status_baseline_redirect_and_refusal_rules() {
    // Function baseline statuses are admitted under any redirect grant.
    for s in [200, 204, 400, 403, 404, 409, 410, 415, 422] {
        for g in [NoGrant, SameOrigin, ListedOrigins] {
            check_status(Function, None, g, s).unwrap_or_else(|r| panic!("fn {s} {g:?}: {}", r.detail));
        }
    }
    // Action baseline statuses are admitted.
    for s in [200, 201, 202, 204, 400, 403, 404, 409, 410, 415, 422] {
        check_status(Action, None, NoGrant, s).unwrap_or_else(|r| panic!("action {s}: {}", r.detail));
    }
    // A redirect needs its grant and its kind.
    for g in [SameOrigin, ListedOrigins] {
        check_status(Function, None, g, 302).unwrap();
        check_status(Action, None, g, 303).unwrap();
    }
    let r = refused(check_status(Function, None, NoGrant, 302));
    assert!(r.detail.contains("302"), "fn 302 no grant: {}", r.detail);
    let r = refused(check_status(Action, None, NoGrant, 303));
    assert!(r.detail.contains("303"), "action 303 no grant: {}", r.detail);

    // Wrong redirect for the kind names the right one.
    for g in [NoGrant, SameOrigin, ListedOrigins] {
        let a = refused(check_status(Action, None, g, 302));
        assert!(a.detail.contains("303"), "an action's 302 names 303: {}", a.detail);
        let fnc = refused(check_status(Function, None, g, 303));
        assert!(fnc.detail.contains("302"), "a function's 303 names 302: {}", fnc.detail);
    }

    // Every refused status is refused with its number in the detail.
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

    // Status outside 100..=599 is refused.
    for s in [0, 1, 99, 600, 999, 1000, 65535] {
        refused(check_status(Function, None, SameOrigin, s));
        refused(check_status(Action, None, SameOrigin, s));
    }

    // A function cannot create and an action has no 302.
    for s in [201, 202, 303] {
        refused(check_status(Function, None, ListedOrigins, s));
    }
    refused(check_status(Action, None, ListedOrigins, 302));
}

#[test]
fn status_accessor_and_non_accessor_rules() {
    // Accessor names never redirect even under a grant.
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

    // Accessor redirect refusal says accessors cannot redirect.
    for (name, kind, s) in
        [("update", Action, 303), ("update", Action, 302), ("get", Function, 302), ("get", Function, 303)]
    {
        let e = refused(check_status(kind, Some(name), SameOrigin, s));
        assert!(e.detail.contains("accessor"), "{name} {s}: {}", e.detail);
        assert!(e.detail.contains(&s.to_string()), "{}", e.detail);
    }

    // Accessor 201 is for create only.
    check_status(Action, Some("create"), NoGrant, 201).unwrap();
    for name in ["update", "set", "delete"] {
        refused(check_status(Action, Some(name), NoGrant, 201));
    }
    for name in ["get", "list"] {
        refused(check_status(Function, Some(name), NoGrant, 201));
    }

    // Accessor 204 is for create, update, set, delete only.
    for name in ["create", "update", "set", "delete"] {
        check_status(Action, Some(name), NoGrant, 204).unwrap();
    }
    for name in ["get", "list"] {
        refused(check_status(Function, Some(name), NoGrant, 204));
    }

    // Non-accessor names keep the plain baseline.
    check_status(Action, Some("transfer"), NoGrant, 201).unwrap();
    check_status(Function, Some("lookup"), SameOrigin, 302).unwrap();
}

// ---- header fields --------------------------------------------------------------------------

#[test]
fn header_field_allowlist_characters_duplicates_and_totals() {
    // The four allowed names pass case-insensitively.
    for n in ["Content-Disposition", "content-disposition", "Cache-Control", "CONTENT-LANGUAGE", "Location", "lOcAtIoN"]
    {
        check_header_field(n, "x").unwrap_or_else(|r| panic!("{n}: {}", r.detail));
    }

    // Every other field is refused and named without its value.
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

    // Value characters are visible ASCII, space, and tab.
    check_header_field("Location", "a b\tc~!").unwrap();
    for bad in ["a\nb", "a\rb", "a\r\n b", "a\0b", "a\x7fb", "caf\u{e9}", "a\u{85}b", "a\x0bb", "a\x1bb"] {
        let r = refused(check_header_field("Location", bad));
        assert!(r.detail.contains("Location") || r.detail.to_lowercase().contains("location"), "{}", r.detail);
    }

    // A field set twice is refused whatever the case.
    let r = refused(check_header_set(&[f("Content-Language", "en"), f("content-language", "fr")]));
    assert!(r.detail.to_lowercase().contains("content-language"), "{}", r.detail);
    check_header_set(&[f("Content-Language", "en"), f("Location", "/a")]).unwrap();

    // Header total is 8192 inclusive with names counted.
    let name = "Content-Language";
    let at = "a".repeat(8192 - name.len());
    check_header_set(&[f(name, &at)]).expect("exactly 8192 bytes passes");
    let over = "a".repeat(8192 - name.len() + 1);
    let r = refused(check_header_set(&[f(name, &over)]));
    assert!(r.detail.to_lowercase().contains("content-language"), "{}", r.detail);
    assert!(!r.detail.contains(&over[..64]), "the detail repeats the value");

    // Header total spans fields.
    let a = f("Location", &"a".repeat(4000));
    let ok = f("Content-Language", &"b".repeat(8192 - 8 - 4000 - 16));
    check_header_set(&[a.clone(), ok]).unwrap();
    let over = f("Content-Language", &"b".repeat(8192 - 8 - 4000 - 16 + 1));
    refused(check_header_set(&[a, over]));

    // validate_header runs every check and returns the value to store.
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

    // The raw total is counted before any field is parsed.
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

    // Duplicates are refused before any field is parsed.
    let many: Vec<(String, String)> = (0..1_000_000).map(|_| f("Location", "/a")).collect();
    let e = refused(check_response(&rules(Action, SameOrigin), &resp(303, &many, 0)));
    assert!(e.detail.contains("more than once") || e.detail.contains("8192"), "{}", e.detail);
}

// ---- Content-Disposition --------------------------------------------------------------------

#[test]
fn content_disposition_rebuild_fallbacks_and_stored_totals() {
    // inline and attachment rebuild.
    assert!(rebuild_content_disposition("inline").unwrap().starts_with("inline"));
    assert!(rebuild_content_disposition("attachment").unwrap().starts_with("attachment"));
    assert!(rebuild_content_disposition("ATTACHMENT").unwrap().starts_with("attachment"));

    // Built by the host, not echoed.
    let out = rebuild_content_disposition("Attachment;   FILENAME = \"a.txt\"").unwrap();
    assert!(out.starts_with("attachment"), "{out}");
    assert!(out.contains("a.txt"), "{out}");
    assert!(!out.contains("FILENAME") && !out.contains("Attachment") && !out.contains("  "), "{out}");
    let token = rebuild_content_disposition("attachment; filename=a.txt").unwrap();
    assert!(token.contains("a.txt"), "{token}");

    // filename* is decoded and rebuilt.
    let out = rebuild_content_disposition("attachment; filename*=UTF-8''na%C3%AFve.txt").unwrap();
    assert!(out.contains("na%C3%AFve.txt"), "a non-ASCII name goes out as RFC 8187: {out}");
    assert!(!out.contains('\r') && !out.contains('\n'));

    // Ordinary spaces and non-ASCII names are accepted.
    let q = rebuild_content_disposition("attachment; filename=\"a b.txt\"").expect("a space in a quoted name");
    assert!(q.contains("a b.txt") || q.contains("a%20b.txt"), "{q}");
    let s = rebuild_content_disposition("attachment; filename*=UTF-8''a%20b.txt").expect("an encoded space");
    assert!(s.contains("a b.txt") || s.contains("a%20b.txt"), "{s}");
    for (what, enc) in [("e acute", "%C3%A9"), ("CJK", "%E4%B8%AD"), ("emoji U+1F600", "%F0%9F%98%80")] {
        let out = rebuild_content_disposition(&format!("attachment; filename*=UTF-8''x{enc}y.txt"))
            .unwrap_or_else(|r| panic!("{what} was refused: {}", r.detail));
        assert!(out.contains(&format!("x{enc}y.txt")), "{what} is carried as RFC 8187: {out}");
    }

    // Stored Content-Disposition is the host's own build and idempotent.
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

    // The 8192 total counts the stored values.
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

    // Empty filename* falls back to a good filename; empty filename= refused.
    let out = rebuild_content_disposition("attachment; filename*=UTF-8''; filename=\"a.txt\"").unwrap();
    assert_eq!(out, "attachment; filename=\"a.txt\"");
    refused(rebuild_content_disposition("attachment; filename="));

    // Empty file name sends none.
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

    // Non-empty filename* wins over an empty filename.
    let out = rebuild_content_disposition("attachment; filename=\"\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf").unwrap();
    assert!(out.contains("filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"), "{out}");
}

#[test]
fn content_disposition_refusals_categories_and_length_limits() {
    // Refuses other types and parameters.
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

    // Refuses forbidden filename characters.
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

    // Refuses file names by general category.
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

    // Format and bidi characters (including U+0890/U+0891) are refused.
    for enc in ["%E2%80%AE", "%E2%80%A8", "%E2%80%A9", "%EF%BB%BF", "%E2%80%8B", "%C2%AD"] {
        let e = refused(rebuild_content_disposition(&format!("attachment; filename*=UTF-8''invoice{enc}fdp.exe")));
        assert!(!e.detail.contains("invoice"), "{}", e.detail);
    }
    refused(rebuild_content_disposition("attachment; filename=\"a\u{202e}b\""));
    refused(rebuild_content_disposition("attachment; filename*=UTF-8''a%E0%A2%90b"));
    refused(rebuild_content_disposition("attachment; filename*=UTF-8''a%E0%A2%91b"));

    // Filename length is 255 UTF-8 bytes decoded.
    let ok = "a".repeat(255);
    rebuild_content_disposition(&format!("attachment; filename=\"{ok}\"")).expect("255 bytes");
    refused(rebuild_content_disposition(&format!("attachment; filename=\"{}\"", "a".repeat(256))));
    let enc = |n: usize| "%C3%A9".repeat(n);
    rebuild_content_disposition(&format!("attachment; filename*=UTF-8''{}", enc(127))).expect("254 bytes decoded");
    refused(rebuild_content_disposition(&format!("attachment; filename*=UTF-8''{}", enc(128))));

    // Refusal never repeats the verb's text.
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

    // A name the server does not send is still checked.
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

// ---- Cache-Control & Content-Language -------------------------------------------------------

// ---- Cache-Control --------------------------------------------------------------------------
#[test]
fn cache_control_and_content_language_rules() {
    // Function may add the two directives.
    for v in ["no-store", "must-revalidate", "no-store, must-revalidate", "must-revalidate,no-store"] {
        check_cache_control(Function, v).unwrap_or_else(|r| panic!("{v}: {}", r.detail));
    }
    // Any other directive is refused listing the two and not the value.
    for v in ["public", "max-age=3600", "no-cache", "private", "no-store, max-age=1", "immutable", ""] {
        let r = refused(check_cache_control(Function, v));
        assert!(r.detail.contains("no-store") && r.detail.contains("must-revalidate"), "{v}: {}", r.detail);
    }
    let r = refused(check_cache_control(Function, &format!("max-age={MARK}")));
    assert!(!r.detail.contains(MARK), "{}", r.detail);
    // An action may not set Cache-Control at all.
    for v in ["no-store", "must-revalidate", "public"] {
        refused(check_cache_control(Action, v));
    }
    // Trims only space and tab, and stored trimmed.
    refused(check_cache_control(Function, "no-store\u{2028}"));
    refused(check_cache_control(Function, "no-store,\u{a0}must-revalidate"));
    check_cache_control(Function, " No-Store ,\tMust-Revalidate").unwrap();
    assert_eq!(validate_header(&rules(Function, NoGrant), "Cache-Control", " No-Store ").unwrap(), "No-Store");

    // Language tags pass, including private-use and grandfathered.
    for v in
        ["en", "en-US", "en, fr-CA", "zh-Hant-TW", "de-DE-1996", "x-klingon", "i-klingon", "en, x-private-use", "X-Foo"]
    {
        check_content_language(v).unwrap_or_else(|r| panic!("{v}: {}", r.detail));
    }
    // Malformed language lists are refused.
    for v in [
        "",
        "en_US",
        "e",
        "en-",
        "en,",
        "*",
        "en us",
        "en-toolongsubtag9",
        "en;q=0.5",
        "x",
        "i",
        "i-",
        "x--a",
        "x-toolongsubtag9",
    ] {
        refused(check_content_language(v));
    }
}

// ---- Location -------------------------------------------------------------------------------

#[test]
fn location_grammar_hazards_and_vectors() {
    // Draft vectors: accept/refuse and accepted rows serialize stably.
    for (value, g, ok) in vectors() {
        for grant in grants_for(g) {
            match check_location(&value, grant, &[PARTNER]) {
                Ok(out) => {
                    assert!(ok, "{value:?} under {grant:?} was accepted");
                    assert!(!out.is_empty() && out.len() <= 2048, "{value:?}: {out:?}");
                    assert!(!out.contains('\\') && !out.bytes().any(|b| b < 0x20 || b == 0x7f), "{out:?}");
                    assert_eq!(
                        sent(&out, grant, &[PARTNER]),
                        out,
                        "{value:?} under {grant:?}: the sent value re-checks to itself"
                    );
                }
                Err(r) => assert!(!ok, "{value:?} under {grant:?}: {}", r.detail),
            }
        }
    }

    // An absolute URL needs the ListedOrigins grant.
    for grant in [NoGrant, SameOrigin] {
        refused(check_location("https://partner.example/cb", grant, &[PARTNER]));
    }

    // Listed origin is compared exactly.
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

    // Absolute form refuses the same hazards as a path.
    for bad in [
        "https://partner.example/a b",
        "https://partner.example/\t",
        "https://partner.example/%2Fx",
        "https://partner.example/%5cx",
        "https://partner.example/a\\b",
    ] {
        refused(check_location(bad, l, &[PARTNER]));
    }

    // Empty userinfo/authority and brackets/second fragment are refused.
    for bad in [
        "https://@partner.example/cb",
        "https://:@partner.example/cb",
        "https:///partner.example/cb",
        "https:////partner.example/cb",
        "https://?x=1",
        "https://#f",
        "/a[b]",
        "/a?x=[1]",
        "/a#b#c",
        "https://partner.example/a[b]",
        "https://partner.example/a#b#c",
    ] {
        refused(check_location(bad, l, &[PARTNER]));
    }

    // Path refuses encoded slashes in either case and spaces; accepts plain paths.
    for bad in ["/%2f%2fevil.example/", "/a%5cb", "/a b", "/a\x01b", "/a\x7fb", ""] {
        refused(check_location(bad, SameOrigin, &[]));
    }
    for ok in ["/", "/a//b", "/a/%20b", "/a?b=c/d", "/a#f"] {
        check_location(ok, NoGrant, &[]).unwrap_or_else(|r| panic!("{ok}: {}", r.detail));
    }

    // Location is at most 2048 bytes.
    let ok = format!("/{}", "a".repeat(2047));
    check_location(&ok, SameOrigin, &[]).expect("2048 bytes");
    let over = format!("/{}", "a".repeat(2048));
    refused(check_location(&over, SameOrigin, &[]));
    let long_abs = format!("https://partner.example/{}", "a".repeat(2048));
    refused(check_location(&long_abs, ListedOrigins, &[PARTNER]));

    // Refusal does not repeat the value, and placeholder origin is invalid TLD.
    let r = refused(check_location(&format!("//{MARK}.example/"), SameOrigin, &[]));
    assert!(!r.detail.contains(MARK), "{}", r.detail);
    assert_eq!(PLACEHOLDER_ORIGIN, "https://origin.invalid");
}

#[test]
fn location_serialization_normalization_and_size_caps() {
    // Dot segments are resolved in the value that is sent.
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

    // A path is sent without the placeholder origin.
    for p in ["/a/b?c=d#e", "/", "/a//b"] {
        assert_eq!(sent(p, NoGrant, &[]), p);
    }

    // A listed origin is sent in its one written form, and normalising never admits a refused origin.
    let l = ListedOrigins;
    assert_eq!(sent("https://Example.COM:443/x", l, &["https://example.com"]), "https://example.com/x");
    assert_eq!(sent("https://EXAMPLE.com/a/%2e%2e/b", l, &["https://example.com"]), "https://example.com/b");
    assert_eq!(sent("https://Example.COM:8443/x#f", l, &["https://example.com:8443"]), "https://example.com:8443/x#f");
    assert_eq!(sent("https://partner.example", l, &[PARTNER]), "https://partner.example/");
    assert_eq!(sent("https://partner.example/cb?x=1#frag", l, &[PARTNER]), "https://partner.example/cb?x=1#frag");
    refused(check_location("https://Example.COM:8443/x", l, &["https://example.com"]));
    refused(check_location("https://Example.COM/x", l, &[PARTNER]));

    // Apostrophe in query is sent as %27.
    assert_eq!(sent("/a?q='x'", SameOrigin, &[]), "/a?q=%27x%27");
    assert_eq!(sent("https://partner.example/a?q='x'", l, &[PARTNER]), "https://partner.example/a?q=%27x%27");
    assert_eq!(sent("/a?x=%27", SameOrigin, &[]), "/a?x=%27");

    // validate_header and check_response return the serialized Location.
    assert_eq!(validate_header(&rules(Function, SameOrigin), "Location", "/a/./b/../c?q='").unwrap(), "/a/c?q=%27");
    assert_eq!(
        validate_header(&rules(Action, ListedOrigins), "location", "https://PARTNER.example:443/x").unwrap(),
        "https://partner.example/x"
    );
    let h = [f("Location", "/a/%2e%2e/b?q='")];
    let stored = check_response(&rules(Function, SameOrigin), &resp(302, &h, 0)).unwrap();
    assert_eq!(stored, vec![f("Location", "/b?q=%27")]);

    // Serialization past 2048 bytes is refused.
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

    // Location that pushes stored total past 8192 is refused.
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

    // Serializing a serialized location is idempotent.
    let mut rows: Vec<(String, RedirectGrant)> = Vec::new();
    for (value, g, ok) in vectors() {
        if ok {
            for grant in grants_for(g) {
                rows.push((value.clone(), grant));
            }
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
fn location_network_path_refusal_and_generated_dot_segment_sweep() {
    // Paths resolving to a network-path reference are refused under every grant.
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

    // Dot-segment rows and accepted neighbours serialize to themselves.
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

    // Exhaustive sweep over generated dot-segment paths.
    let segs = [".", "..", "%2e", "%2E%2e", "", "a", "evil.example"];
    let mut accepted = 0usize;
    let mut stack: Vec<Vec<&str>> = segs.iter().map(|s| vec![*s]).collect();
    while let Some(parts) = stack.pop() {
        let value = format!("/{}", parts.join("/"));
        for grant in [NoGrant, SameOrigin, ListedOrigins] {
            if let Ok(out) = check_location(&value, grant, &[PARTNER]) {
                accepted += 1;
                assert!(out.starts_with('/') && !out.starts_with("//"), "{value:?} -> {out:?}");
                assert_eq!(
                    check_location(&out, grant, &[PARTNER]).as_deref(),
                    Ok(out.as_str()),
                    "{value:?} -> {out:?}"
                );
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

// ---- content type ---------------------------------------------------------------------------

#[test]
fn content_type_declared_parameters_and_reserved_media_types() {
    // Declared types pass with case and parameters, including whitespace before `;`.
    for v in [
        "application/json",
        "Application/JSON",
        "application/json; charset=utf-8",
        "text/html;charset=utf-8",
        "text/html; charset=\"utf-8\"",
        "text/html; a=\"b;c\"; d=e",
        "text/html; a=b ; c=d",
        "text/html ; a=\"b\" ; c=d",
    ] {
        check_content_type(v, DECLARED).unwrap_or_else(|r| panic!("{v}: {}", r.detail));
    }

    // Undeclared or malformed types and parameters are refused.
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
        refused(check_content_type(v, DECLARED));
    }

    // The server's own media types are refused even when declared.
    let d = ["application/problem+json", "application/problem+xml", "text/event-stream", "text/html"];
    for t in ["application/problem+json", "Application/Problem+XML", "text/event-stream; charset=utf-8"] {
        refused(check_content_type(t, &d));
    }
    check_content_type("text/html", &d).unwrap();
}

// ---- assembled response and codes (D23) -----------------------------------------------------

#[test]
fn assembled_response_rules_and_host_codes() {
    // Plain 200 and 204 body rules.
    check_response(&rules(Function, NoGrant), &resp(200, &[], 10)).unwrap();
    check_response(&rules(Action, NoGrant), &resp(200, &[], 0)).unwrap();
    check_response(&rules(Action, NoGrant), &resp(204, &[], 0)).unwrap();
    let r = refused(check_response(&rules(Action, NoGrant), &resp(204, &[], 1)));
    assert!(r.detail.contains("204"), "{}", r.detail);

    // Location comes only with 201, 302, 303; redirects need Location and grant; 202 never carries Location.
    let h = [f("Location", "/a")];
    refused(check_response(&rules(Action, SameOrigin), &resp(200, &h, 0)));
    refused(check_response(&rules(Action, SameOrigin), &resp(204, &h, 0)));
    refused(check_response(&rules(Action, SameOrigin), &resp(409, &h, 0)));
    check_response(&rules(Action, NoGrant), &resp(201, &h, 0)).unwrap();
    check_response(&rules(Action, SameOrigin), &resp(303, &h, 0)).unwrap();
    check_response(&rules(Function, SameOrigin), &resp(302, &h, 0)).unwrap();
    refused(check_response(&rules(Action, SameOrigin), &resp(303, &[], 0)));
    refused(check_response(&rules(Function, SameOrigin), &resp(302, &[], 0)));
    refused(check_response(&rules(Action, NoGrant), &resp(303, &h, 0)));
    refused(check_response(&rules(Function, NoGrant), &resp(302, &h, 0)));
    refused(check_response(&rules(Action, ListedOrigins), &resp(202, &h, 0)));
    check_response(&rules(Action, ListedOrigins), &resp(202, &[], 0)).unwrap();

    // Location grammar runs inside the assembled check.
    let evil = [f("Location", "//evil.example/")];
    refused(check_response(&rules(Action, ListedOrigins), &resp(303, &evil, 0)));
    refused(check_response(&rules(Action, NoGrant), &resp(201, &evil, 0)));
    let abs = [f("Location", "https://partner.example/cb")];
    check_response(&rules(Action, ListedOrigins), &resp(303, &abs, 0)).unwrap();
    refused(check_response(&rules(Action, SameOrigin), &resp(303, &abs, 0)));
    check_response(&rules(Action, ListedOrigins), &resp(201, &abs, 0)).unwrap();
    refused(check_response(&rules(Action, NoGrant), &resp(201, &abs, 0)));

    // Assembled check runs every field rule and refuses action Cache-Control.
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
    refused(check_response(&rules(Action, NoGrant), &resp(200, &[f("Cache-Control", "no-store")], 0)));

    // Status table and accessor subset.
    refused(check_response(&rules(Function, NoGrant), &resp(500, &[], 0)));
    refused(check_response(&rules(Function, NoGrant), &resp(301, &[], 0)));
    let mut acc = rules(Action, SameOrigin);
    acc.accessor = Some("update");
    refused(check_response(&acc, &resp(201, &[], 0)));
    check_response(&acc, &resp(204, &[], 0)).unwrap();
    refused(check_response(&acc, &resp(303, &h, 0)));

    // Declared content types.
    let mut ok = resp(200, &[], 1);
    ok.content_type = Some("text/html; charset=utf-8");
    check_response(&r, &ok).unwrap();
    for bad in ["text/plain", "application/json, text/html", "text/html\r\nX: y"] {
        let mut a = resp(200, &[], 1);
        a.content_type = Some(bad);
        refused(check_response(&r, &a));
    }

    // Assembled refusal never repeats a header value.
    for hdr in [
        f("Cache-Control", &format!("max-age={MARK}")),
        f("Content-Disposition", &format!("attachment; filename=\"{MARK}/x\"")),
        f("Set-Cookie", MARK),
        f("Location", &format!("//{MARK}")),
    ] {
        let e = refused(check_response(&r, &resp(200, std::slice::from_ref(&hdr), 0)));
        assert!(!e.detail.contains(MARK), "{}: {}", hdr.0, e.detail);
    }

    // The two host codes have rows and no guest can raise them.
    for (code, status) in [("invalid-verb-response", 500u16), ("signature-invalid", 403)] {
        let row = CODES.iter().find(|r| r.0 == code).unwrap_or_else(|| panic!("CODES has no row for {code}"));
        assert_eq!(row.1, status, "{code}");
        assert!(!row.2, "{code} must not be guest-raisable");
        assert!(is_host_code(code), "{code}");
        assert!(!guest_raisable(code), "{code}");
    }
}

// ---- relative-reference Location (feature `verb-relative-location`) -----------------------------
//
// A value that is neither a path nor an absolute URL is an RFC 3986 relative reference. The host resolves
// it against the URL a request to the frame's route would have (path and query, as sent) and checks and
// sends the RESOLVED value, so a client that resolves it differently cannot read another target.

const ORDERS_PLACE: &str = "/act/orders:place";

fn resolved(value: &str, grant: RedirectGrant, request_target: &str) -> String {
    check_location_at(value, grant, &[PARTNER], request_target)
        .unwrap_or_else(|r| panic!("{value:?} against {request_target}: {}", r.detail))
}

#[test]
fn a_relative_location_is_resolved_against_the_request_target_and_the_resolved_value_is_sent() {
    for (value, want) in [
        ("orders/17", "/act/orders/17"),
        ("17?x=1#y", "/act/17?x=1#y"),
        ("./orders:view", "/act/orders:view"),
        ("evil.example/x", "/act/evil.example/x"),
        ("../../x", "/x"),
        ("../x", "/x"),
        (".", "/act/"),
        ("..", "/"),
    ] {
        for grant in [NoGrant, SameOrigin, ListedOrigins] {
            let got = resolved(value, grant, ORDERS_PLACE);
            assert_eq!(got, want, "{value:?} under {grant:?}");
            assert_eq!(
                check_location(&got, grant, &[PARTNER]).expect("the sent value is a path"),
                got,
                "{value:?}: the value that is sent re-checks to itself as a path"
            );
        }
    }
    // The query of the request is the base's: a bare fragment keeps it, a bare query replaces it.
    assert_eq!(resolved("#f", SameOrigin, "/act/orders:place?a=1"), "/act/orders:place?a=1#f");
    assert_eq!(resolved("?z=2", SameOrigin, "/act/orders:place?a=1"), "/act/orders:place?z=2");
    // Dot segments are resolved in the sent value, never left for the client.
    let got = resolved("a/./b/../c", SameOrigin, ORDERS_PLACE);
    assert_eq!(got, "/act/a/c");
}

#[test]
fn a_relative_location_whose_first_segment_holds_a_colon_is_refused_and_the_detail_names_the_dot_slash_form() {
    for grant in [NoGrant, SameOrigin, ListedOrigins] {
        let r = refused(check_location_at("orders:view", grant, &[PARTNER], ORDERS_PLACE));
        assert!(r.detail.contains("./"), "the detail must say such a reference begins with ./: {}", r.detail);
        assert!(!r.detail.contains("orders:view"), "the detail does not repeat the value: {}", r.detail);
    }
    // The same text after a segment is no scheme, and ./ makes the first segment a dot.
    assert_eq!(resolved("./orders:view", SameOrigin, ORDERS_PLACE), "/act/orders:view");
    assert_eq!(resolved("a/b:c", SameOrigin, ORDERS_PLACE), "/act/a/b:c");
}

#[test]
fn a_relative_location_that_could_leave_the_origin_or_read_as_another_host_is_refused() {
    for (what, value) in [
        ("dot segments that leave a leading //", "..//evil.example/"),
        ("more dot segments that leave a leading //", "../..//evil.example/"),
        ("a backslash after a dot", ".\\evil.example/"),
        ("a backslash", "a\\b"),
        ("encoded slashes", "%2F%2Fevil.example/"),
        ("an encoded slash in lower case", "a%2fb"),
        ("an encoded backslash", "a%5Cb"),
        ("an encoded backslash in lower case", "a%5cb"),
        ("an empty value", ""),
        ("a space", "a b"),
        ("a tab", "a\tb"),
        ("a line feed", "a\nb"),
        ("a NUL", "a\0b"),
        ("a DEL", "a\x7fb"),
        ("a scheme", "javascript:alert(1)"),
        ("a scheme and no authority", "https:evil.example"),
    ] {
        for grant in [NoGrant, SameOrigin, ListedOrigins] {
            let r = check_location_at(value, grant, &[PARTNER], ORDERS_PLACE);
            assert!(r.is_err(), "{what}: {value:?} under {grant:?} was accepted as {r:?}");
            assert!(!r.expect_err("refused").detail.contains("evil.example"), "{what}: the detail repeats the value");
        }
    }
}

/// The 2048 bytes bound the verb's value, as for form 1, not the resolved result.
#[test]
fn a_relative_location_is_at_most_2048_bytes_and_the_resolved_value_is_not_bounded_by_it() {
    let at_cap = format!("../{}", "a".repeat(2045));
    assert_eq!(at_cap.len(), 2048);
    let got = resolved(&at_cap, SameOrigin, ORDERS_PLACE);
    assert_eq!(got, format!("/{}", "a".repeat(2045)));
    refused(check_location_at(&format!("{at_cap}a"), SameOrigin, &[PARTNER], ORDERS_PLACE));
    // A value within the bound whose resolution is longer than the bound is accepted.
    let long_when_resolved = "a".repeat(2048);
    let got = resolved(&long_when_resolved, SameOrigin, ORDERS_PLACE);
    assert_eq!(got, format!("/act/{long_when_resolved}"));
    assert!(got.len() > 2048);
    refused(check_location_at(&"a".repeat(2049), SameOrigin, &[PARTNER], ORDERS_PLACE));
}

/// Forms 1 and 2 are unchanged by the base: an absolute path replaces the base's path, an absolute
/// URL still needs the listed-origins grant.
#[test]
fn the_other_location_forms_are_unchanged_by_the_request_target() {
    assert_eq!(resolved("/a/b?c=d#e", NoGrant, ORDERS_PLACE), "/a/b?c=d#e");
    refused(check_location_at("//evil.example/", SameOrigin, &[PARTNER], ORDERS_PLACE));
    refused(check_location_at("https://partner.example/cb", SameOrigin, &[PARTNER], ORDERS_PLACE));
    assert_eq!(resolved("https://partner.example/cb", ListedOrigins, ORDERS_PLACE), "https://partner.example/cb");
    // The entry point without a request target still refuses a relative value as before.
    refused(check_location("orders/17", SameOrigin, &[PARTNER]));
    refused(check_location("evil.example/x", SameOrigin, &[PARTNER]));
}
