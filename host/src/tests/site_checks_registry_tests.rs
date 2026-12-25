//! Site-check registration (ADR-0221 D2, D3): what stops the host, which addresses a rule covers, and in what order.
//! The process-level half is `host/tests/site_checks_2373.rs`.
//!
//! One filter selects the file: cargo test -p restactd --lib site_checks_registry.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use crate::site_checks::registry::{Served, SiteRegistry};
use crate::site_checks::{Hook, Preparation, PrepareCall, Scope, SiteResult, Skip};
use crate::HostBuilder;

/// Every kind a check can leave out except errors, so a case fails only for what it is about.
const UNSERVED: [Skip; 5] = [Skip::Objects, Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events];

fn accept(_: &SiteResult<'_>) -> bool {
    true
}

fn refuse(_: &mut PrepareCall<'_>) -> Option<Preparation> {
    None
}

/// The stock host: HTTP verbs and events on, in process.
fn stock() -> Served {
    Served { http_verbs: true, events: true, process_isolation: false }
}

fn check(b: HostBuilder, scope: Scope, revision: &str) -> HostBuilder {
    b.register_site_check(scope, revision, Hook::new(accept).skip(UNSERVED))
}

fn one(scope: Scope) -> HostBuilder {
    check(HostBuilder::new(), scope, "r1")
}

fn prepare(b: HostBuilder, route: &str, revision: &str) -> HostBuilder {
    b.register_site_prepare(route, revision, refuse)
}

fn build(b: &HostBuilder, served: Served) -> Result<Option<Arc<SiteRegistry>>, String> {
    SiteRegistry::build(&b.site_checks, served)
}

fn built(b: &HostBuilder) -> Arc<SiteRegistry> {
    build(b, stock()).expect("a valid list").expect("a registry")
}

/// The refusal's text, which must stay on one line whatever the entry holds.
fn refused(b: &HostBuilder, served: Served, what: &str) -> String {
    match build(b, served) {
        Err(e) => {
            assert!(!e.is_empty() && !e.contains(['\n', '\r']), "{what}: one line: {e:?}");
            e
        }
        Ok(_) => panic!("{what}: the host must refuse to start"),
    }
}

/// The revisions of the covering rules in the order they apply, or `None` for an uncovered address.
fn covering(reg: &SiteRegistry, route: &str, bare_read: bool) -> Option<Vec<String>> {
    reg.covering(route, bare_read).map(|c| c.revisions().into_iter().map(|r| r.to_string()).collect())
}

#[test]
fn an_empty_list_builds_nothing() {
    for process_isolation in [false, true] {
        let served = Served { process_isolation, ..stock() };
        assert!(matches!(build(&HostBuilder::new(), served), Ok(None)), "isolation={process_isolation}");
    }
}

#[test]
fn a_scope_that_is_not_one_concrete_address_is_refused() {
    let long = format!("zq{}", "a".repeat(1023));
    assert_eq!(long.len(), 1025);
    let paths = [
        "zq/{id}",
        "zq/*",
        "zq/{id",
        "zq/id}",
        "zq%2Fx",
        "zq%2fx",
        "zq%20x",
        " zq",
        "zq ",
        "zq /x",
        "zq/ x",
        "//zq",
        "zq\u{a0}",
        "zq/\u{3000}x",
        "\u{feff}zq",
        "zq\u{200b}/x",
        "zq\u{202e}",
        "zq/x\u{2028}",
        // Drawn as nothing, and not format characters: a grapheme joiner, a Hangul filler, two unassigned.
        "z\u{34f}q zq",
        "zq\u{3164}",
        "zq/\u{2065}x",
        "zq\u{e0080}",
        "zq\u{7}x",
        "zq\nfatal: x",
        "zq\\x",
        "zq?x",
        "zq#x",
        "zq//x",
        "zq/./x",
        "zq/../x",
        "zq/@x",
        "@zq",
        long.as_str(),
    ];
    let mut cases: Vec<(&str, Scope, String)> = Vec::new();
    for p in paths {
        cases.push(("under", Scope::under(p), p.to_string()));
        cases.push(("route", Scope::route(format!("{p}:pick")), p.to_string()));
    }
    let verbs =
        ["zq/rules", "zq:pick:other", "zq:", "*:zq", "zq: pick", "zq:pick ", "zq:Pick", "zq:pick/", "zq:pick.json"];
    for r in verbs {
        cases.push(("route", Scope::route(r), r.to_string()));
    }
    cases.push(("under", Scope::under("zq:pick"), "zq:pick".to_string()));
    // A trailing slash is an empty segment in a path; in a route it is the alias `/a/:v`.
    cases.push(("under", Scope::under("zq/"), "zq/".to_string()));
    cases.push(("under", Scope::under(""), String::new()));
    cases.push(("route", Scope::route(""), String::new()));
    cases.push(("route", Scope::route("//:pick"), String::new()));
    for (kind, scope, text) in cases {
        let what = format!("{kind} {text:?}");
        let e = refused(&one(scope), stock(), &what);
        // Every non-empty entry carries `zq`, so this holds however the message escapes the rest.
        if !text.is_empty() {
            assert!(e.contains("zq"), "{what}: the message names the entry: {e}");
        }
    }
}

/// Both ends of every range of the undrawn characters, and the drawn neighbours and variation selectors beside them.
#[test]
fn an_undrawn_character_is_refused_and_its_neighbours_are_not() {
    let undrawn = [
        0x034F, 0x115F, 0x1160, 0x17B4, 0x17B5, 0x2065, 0x3164, 0xFFA0, 0xFFF0, 0xFFF8, 0xE0000, 0xE0002, 0xE001F,
        0xE0080, 0xE00FF, 0xE01F0, 0xE0FFF,
    ];
    let allowed = [
        0x034E, 0x0350, 0x115E, 0x1161, 0x17B3, 0x17B6, 0x3163, 0x3165, 0xFF9F, 0xFFA1, 0xFFEF, 0xDFFFF, 0xE0100,
        0xE01EF, 0xE1000, 0x180B, 0x180F, 0xFE00, 0xFE0F,
    ];
    let at = |c: u32| one(Scope::under(format!("zq{}x", char::from_u32(c).expect("a character"))));
    // White space and a format character are named the same way.
    for c in undrawn.into_iter().chain([0x00A0, 0x3000, 0x200B]) {
        let e = refused(&at(c), stock(), &format!("U+{c:04X}"));
        assert!(e.contains("invisible") && e.contains(&format!("zq\\u{{{c:x}}}x")), "U+{c:04X}: {e}");
    }
    for c in allowed {
        assert!(matches!(build(&at(c), stock()), Ok(Some(_))), "U+{c:04X}");
    }
}

#[test]
fn a_concrete_address_is_accepted() {
    let longest = "a".repeat(1024);
    let scopes = [
        Scope::route("zq:pick"),
        Scope::route("zq/a.b/c-d:pick"),
        Scope::route("/zq/:pick"),
        Scope::under("/"),
        Scope::under("zq/rules"),
        // Visible letters, and an emoji with its variation selector.
        Scope::under("zq/clüb/棋"),
        Scope::under("zq/\u{2764}\u{fe0f}"),
        Scope::under(longest),
    ];
    for scope in scopes {
        let what = format!("{scope:?}");
        assert!(matches!(build(&one(scope), stock()), Ok(Some(_))), "{what}");
    }
}

#[test]
fn a_bad_revision_is_refused() {
    let long = "r".repeat(129);
    for revision in ["", long.as_str(), "a b", "a\tb", "a\nb", "a\u{7f}", "r\u{e9}v"] {
        let what = format!("revision {revision:?}");
        let checked = check(HostBuilder::new(), Scope::under("zq"), revision);
        assert!(refused(&checked, stock(), &what).contains("zq"), "{what}: the message names the entry");
        let prepared = prepare(HostBuilder::new(), "zq:pick", revision);
        assert!(refused(&prepared, stock(), &what).contains("zq"), "{what}: the message names the entry");
    }
    let longest = "r".repeat(128);
    for revision in [longest.as_str(), "!", "~", "club/v1.2+build"] {
        let b = check(HostBuilder::new(), Scope::under("zq"), revision);
        assert!(matches!(build(&b, stock()), Ok(Some(_))), "revision {revision:?}");
    }
}

#[test]
fn a_second_preparation_on_one_route_is_refused() {
    for second in ["a:v", "/a/:v", "a/:v", "/a:v"] {
        let b = prepare(prepare(HostBuilder::new(), "a:v", "r1"), second, "r2");
        let e = refused(&b, stock(), second);
        assert!(e.contains("a:v") || e.contains(second), "the message names the entry: {e}");
    }
    // One per route, not per verb name or per subtree; checks on the same route do not count.
    let mut b = prepare(HostBuilder::new(), "a:v", "r1");
    b = prepare(b, "a/b:v", "r2");
    b = prepare(b, "a:w", "r3");
    b = check(check(b, Scope::route("a:v"), "r4"), Scope::route("a:v"), "r5");
    assert!(matches!(build(&b, stock()), Ok(Some(_))));
}

#[test]
fn a_preparation_on_get_is_refused() {
    for route in ["zq:get", "zq/a/:get", ":get"] {
        refused(&prepare(HostBuilder::new(), route, "r1"), stock(), route);
    }
    assert!(matches!(build(&prepare(HostBuilder::new(), "zq:getter", "r1"), stock()), Ok(Some(_))));
}

#[test]
fn too_many_registrations_are_refused() {
    let mut b = HostBuilder::new();
    for i in 0..255 {
        b = check(b, Scope::under("zq"), &format!("r{i}"));
    }
    // Preparations count toward the same limit.
    b = prepare(b, "zq:pick", "p1");
    assert!(matches!(build(&b, stock()), Ok(Some(_))), "256 registrations are allowed");
    let e = refused(&check(b, Scope::under("zq"), "r256"), stock(), "257 registrations");
    assert!(e.contains("256"), "the message gives the limit: {e}");
}

#[test]
fn each_reachable_kind_must_be_skipped() {
    let scopes = [
        ("under /", Scope::under("/"), true, false),
        ("under a path", Scope::under("club"), true, false),
        ("route", Scope::route("club:pick"), false, false),
        ("get route", Scope::route("club:get"), false, true),
    ];
    for (what, scope, subtree, get) in scopes {
        for http_verbs in [false, true] {
            for events in [false, true] {
                let served = Served { http_verbs, events, process_isolation: false };
                let mut required = vec![(Skip::Actions, "actions")];
                if http_verbs {
                    required.push((Skip::Responses, "responses"));
                }
                if subtree || get {
                    required.push((Skip::Objects, "objects"));
                    required.push((Skip::Listings, "listings"));
                }
                if subtree && events {
                    required.push((Skip::Events, "events"));
                }
                let naming = |skips: Vec<Skip>| {
                    HostBuilder::new().register_site_check(scope.clone(), "r1", Hook::new(accept).skip(skips))
                };
                let what = format!("{what}, http_verbs={http_verbs}, events={events}");
                let all = naming(required.iter().map(|(k, _)| *k).collect());
                assert!(matches!(build(&all, served), Ok(Some(_))), "{what}: {required:?} is enough");
                for (missing, name) in &required {
                    let b = naming(required.iter().map(|(k, _)| *k).filter(|k| k != missing).collect());
                    let e = refused(&b, served, &format!("{what}, without {name}"));
                    assert!(e.to_lowercase().contains(name), "{what}: the message names {name}: {e}");
                }
            }
        }
    }
}

#[test]
fn each_check_names_its_own_skips() {
    let b =
        check(HostBuilder::new(), Scope::under("club"), "r1").register_site_check(Scope::under("club"), "r2", accept);
    refused(&b, stock(), "the second check names no kind");
}

#[test]
fn a_preparation_needs_no_skip() {
    assert!(matches!(build(&prepare(HostBuilder::new(), "club:pick", "r1"), stock()), Ok(Some(_))));
}

#[test]
fn naming_an_unserved_kind_is_allowed() {
    let served = Served { http_verbs: false, events: false, process_isolation: false };
    for scope in [Scope::under("/"), Scope::route("club:pick")] {
        let all = [Skip::Errors, Skip::Objects, Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events];
        let b = HostBuilder::new().register_site_check(scope, "r1", Hook::new(accept).skip(all));
        assert!(matches!(build(&b, served), Ok(Some(_))));
    }
}

#[test]
fn any_registration_is_refused_under_process_isolation() {
    let served = Served { process_isolation: true, ..stock() };
    for (what, b) in
        [("a check", one(Scope::route("club:pick"))), ("a preparation", prepare(HostBuilder::new(), "club:pick", "r1"))]
    {
        let e = refused(&b, served, what);
        assert!(e.to_lowercase().contains("isolation"), "{what}: the message says why: {e}");
    }
}

fn assert_coverage(reg: &SiteRegistry, covered: &[&str], outside: &[&str]) {
    for route in covered {
        assert_eq!(covering(reg, route, false), Some(vec!["r1".to_string()]), "{route} must be covered");
    }
    for route in outside {
        assert_eq!(covering(reg, route, false), None, "{route} must stay outside");
    }
}

#[test]
fn coverage_matches_whole_segments() {
    assert_coverage(
        &built(&one(Scope::route("club/rules:pick"))),
        &[
            "club/rules:pick",
            "club/rules/x:pick",
            "club/rules/a/b:pick",
            "club//rules:pick",
            "/club/rules:pick",
            "club/rules//x:pick",
            "club/rules/:pick",
            // Objects named `:x` and `:`: a hook or a custom route names them without the alias join.
            "club/rules/:x:pick",
            "club/rules/::pick",
        ],
        &[
            ":pick",
            "club:pick",
            "club/rules:other",
            "club/rules:picks",
            "club/rules:Pick",
            "clubhouse:pick",
            "club/rulesets:pick",
            "club/rule:pick",
            "Club/rules:pick",
            "x/club/rules:pick",
            "club/x/rules:pick",
        ],
    );
    assert_coverage(
        &built(&one(Scope::under("club/rules"))),
        &[
            "club/rules:pick",
            "club/rules:other",
            "club/rules/x:y",
            "club/rules/:y:onCreate",
            "club/rules/a/b:pick",
            "/club//rules:pick",
        ],
        &["club:pick", ":pick", "clubhouse:pick", "club/rulesets:pick", "x/club/rules:pick"],
    );
    // A registration written as the alias, or with a leading slash, names the same address.
    assert_coverage(&built(&one(Scope::route("/club/:pick"))), &["club:pick", "club/x:pick"], &["clubx:pick"]);
    assert_coverage(&built(&one(Scope::under("/club"))), &["club:pick", "club/x:pick"], &["clubx:pick", ":pick"]);
}

#[test]
fn root_covers_everything() {
    assert_coverage(&built(&one(Scope::under("/"))), &[":v", "a:v", "a/b/c:w", "/a:v", "club/rules:list"], &[]);
}

#[test]
fn a_get_route_covers_a_list_answer_to_a_bare_read_only() {
    let get = built(&one(Scope::route("club:get")));
    let r1 = Some(vec!["r1".to_string()]);
    assert_eq!(covering(&get, "club:get", false), r1);
    assert_eq!(covering(&get, "club:list", true), r1, "a bare GET that :list answers is a read of the object");
    assert_eq!(covering(&get, "club/x:list", true), r1);
    assert_eq!(covering(&get, "club:list", false), None, "an explicit :list is not the object's read");
    assert_eq!(covering(&get, "clubhouse:list", true), None);

    let list = built(&one(Scope::route("club:list")));
    for bare in [false, true] {
        assert_eq!(covering(&list, "club:list", bare), r1, "bare={bare}");
    }

    // A rule that both lookups find applies once.
    assert_eq!(covering(&built(&one(Scope::under("club"))), "club:list", true), r1);
}

#[test]
fn hooks_run_deepest_first_then_route_then_registration() {
    let mut b = HostBuilder::new();
    b = check(b, Scope::under("/"), "root-a");
    b = check(b, Scope::route("club/rules:pick"), "deep-route-a");
    b = check(b, Scope::under("club/rules"), "deep-under-a");
    b = check(b, Scope::route("club:pick"), "mid-route");
    b = prepare(b, "club/rules:pick", "deep-prepare");
    b = check(b, Scope::under("club/rules"), "deep-under-b");
    b = check(b, Scope::under("club"), "mid-under");
    b = check(b, Scope::route("club/rules:pick"), "deep-route-b");
    b = check(b, Scope::under("/"), "root-b");
    b = check(b, Scope::route("club/rules:other"), "other-verb");
    let want = [
        "deep-route-a",
        "deep-prepare",
        "deep-route-b",
        "deep-under-a",
        "deep-under-b",
        "mid-route",
        "mid-under",
        "root-a",
        "root-b",
    ];
    let got = covering(&built(&b), "club/rules/x:pick", false).expect("covered");
    assert_eq!(got, want);
}
