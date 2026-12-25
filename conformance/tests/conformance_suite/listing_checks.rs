//! The listing checks against a server whose largest page holds one object, and against ones that leak, filter
//! wrongly or never end on a later page.

use crate::stub::{self, run_conformance, serve, Reply, Req};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const LIST: &str = "OPT/OBJLIST-01";
const ACL: &str = "AUTHZ/OBJLIST-FILTER";
const PREFIX_ACL: &str = "AUTHZ/OBJLIST-PREFIX";
const QUERY: &str = "OPT/OBJQUERY-01";
const MASK: &str = "OPT/OBJQUERY-MASK-01";
const TYPED: &str = "OPT/TYPED-03";
const ALL: [&str; 6] = [LIST, ACL, PREFIX_ACL, QUERY, MASK, TYPED];
/// Readable by alice alone.
const PRIVATE: [&str; 2] = ["confvault/1", "confpvault/1"];
/// A runner that follows tokens without a bound gets an error past this, so the test ends.
const RUNAWAY: u32 = 5000;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    None,
    /// Keeps the rules and returns every match at once.
    Unpaged,
    /// The alice-only objects show up in bob's listing.
    Leaks,
    /// Two objects pass any filter.
    FilterLeaks,
    /// Every page has a further token.
    Endless,
    /// The same, for bob only.
    EndlessForBob,
    /// `conf-list/1` is on no page.
    Omits,
    /// One later page is answered `429` once, then served.
    ThrottlesOnce,
    /// The same with `503`.
    UnavailableOnce,
    /// Every listing request is answered `429`.
    AlwaysThrottles,
    /// Every page is the first, under a token never used before.
    EndlessNewTokens,
    /// Two pages that name each other; `conf-list/1` is on neither.
    Cycle,
    /// Three empty pages under new tokens before the first object.
    EmptyPagesFirst,
    /// bob's listing leaks, behind a `nextPageToken` that is a number.
    LeaksBehindNumber,
    /// The last page says `nextPageToken: null`.
    NullToken,
    /// bob's tokens spell the hidden paths.
    PathInBobToken,
    /// Tokens hold bytes a URL must encode, and are bound to their prefix.
    OpaqueTokens,
    /// One later page is answered `503` with no `Retry-After`.
    UnavailableBare,
    /// Every page is empty, under a token never used before.
    EmptyForever,
    /// 600 empty pages before the first object, and 600 more before the second.
    LongEmptyRuns,
    /// One entry a page, tokens bound to their prefix, as every `Bound…` case.
    Bound,
    /// An empty page comes first.
    BoundEmptyFirst,
    BoundDescending,
    /// A prefix with a leading '/' gets its first page whole.
    BoundUneven,
    /// A prefix with a leading '/' lists one object more, on its last page.
    BoundSlashedExtra,
    /// Another client stores an object after `prefix=/` was read and before `prefix=` is.
    BoundOtherWriter,
    /// The empty prefix lists nothing, in either spelling.
    BoundEmptyRoot,
    /// `prefix=/` alone lists nothing.
    BoundEmptySlash,
    /// A `pageSize` cuts the listing after one entry and no token says so.
    BoundCut,
}

impl Fault {
    fn bound(self) -> bool {
        use Fault::*;
        matches!(
            self,
            Bound
                | BoundEmptyFirst
                | BoundDescending
                | BoundUneven
                | BoundSlashedExtra
                | BoundOtherWriter
                | BoundEmptyRoot
                | BoundEmptySlash
                | BoundCut
        )
    }
}

const OPAQUE: &str = "t+&%#/=:";
const HIDDEN_IN_TOKEN: &str = "~confvault/1~confpvault/1";

struct State {
    objects: BTreeMap<String, Map<String, Value>>,
    /// Listing requests that carried a `pageToken`.
    followed: u32,
    /// Listing requests answered with a throttle.
    throttled: u32,
    /// Listing requests whose `OPAQUE` token came back byte for byte.
    opaque_followed: u32,
    /// `(subject, path)` of every entry served.
    served: Vec<(String, String)>,
}

impl Default for State {
    /// Objects that sort before the ones the checks store, so those are never on the first page.
    fn default() -> Self {
        let seeds = [
            ("aaa/0", json!({"k": "v"})),
            ("confm/0", json!({"group": "confm", "name": "zero"})),
            ("confpvault/0", json!({"k": "v"})),
            ("confq/0", json!({"group": "g", "name": "zero"})),
        ];
        let objects = seeds.into_iter().map(|(p, v)| (p.to_string(), v.as_object().cloned().unwrap_or_default()));
        State { objects: objects.collect(), followed: 0, throttled: 0, opaque_followed: 0, served: Vec::new() }
    }
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": code, "restact_code": code}))
    }
}

fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from)
}

impl State {
    fn list(&mut self, req: &Req, who: &str, fault: Fault) -> Reply {
        let token = req.query("pageToken");
        if token.is_some() {
            self.followed += 1;
        }
        // The long runs are followed once for every listing the check reads.
        let runaway = if fault == Fault::LongEmptyRuns { 4 * RUNAWAY } else { RUNAWAY };
        if self.followed > runaway {
            return problem(500, "internal");
        }
        if fault == Fault::UnavailableBare && self.followed == 1 && self.throttled == 0 {
            self.throttled += 1;
            return problem(503, "unavailable");
        }
        let throttle = match fault {
            Fault::AlwaysThrottles => Some((429, "0")),
            Fault::ThrottlesOnce if self.followed == 1 && self.throttled == 0 => Some((429, "1")),
            Fault::UnavailableOnce if self.followed == 1 && self.throttled == 0 => Some((503, "1")),
            _ => None,
        };
        if let Some((status, after)) = throttle {
            self.throttled += 1;
            return problem(status, "quota").with_header("retry-after", after);
        }
        let mask = match (req.query("readMask"), req.query("read_mask")) {
            (Some(a), Some(b)) if a != b => return problem(400, "invalid-input"),
            (a, b) => a.or(b),
        };
        let filter = req.query("filter");
        let filter = match filter.as_deref().map(|f| f.split_once('=')) {
            Some(None) => return problem(400, "invalid-input"),
            other => other.flatten(),
        };
        let raw = req.query("prefix").unwrap_or_default();
        let slashed = raw.starts_with('/');
        let prefix = raw.strip_prefix('/').unwrap_or(&raw);
        let bad_segment = |s: &str| s.is_empty() || s.starts_with('@');
        if !prefix.is_empty() && (!prefix.ends_with('/') || prefix.split_terminator('/').any(bad_segment)) {
            return problem(400, "invalid-input");
        }
        let leaks_to_all = matches!(fault, Fault::Leaks | Fault::LeaksBehindNumber);
        let mut entries: Vec<Value> = self
            .objects
            .iter()
            .filter(|(path, _)| path.starts_with(prefix))
            .filter(|(path, _)| who == "alice" || leaks_to_all || !PRIVATE.contains(&path.as_str()))
            .filter(|(path, _)| !matches!(fault, Fault::Omits | Fault::Cycle) || *path != "conf-list/1")
            .filter(|(path, doc)| {
                let leaks = fault == Fault::FilterLeaks && ["confq/3", "conftypedf/x"].contains(&path.as_str());
                leaks || filter.is_none_or(|(k, want)| doc.get(k).is_some_and(|v| text(v) == want))
            })
            .map(|(path, doc)| {
                let mut entry = json!({"path": path, "properties": doc.len()});
                if let Some(mask) = &mask {
                    let values: Map<String, Value> =
                        mask.split(',').filter_map(|k| doc.get(k).map(|v| (k.to_string(), v.clone()))).collect();
                    entry["values"] = Value::Object(values);
                }
                entry
            })
            .collect();
        if fault == Fault::BoundDescending {
            entries.reverse();
        }
        if fault == Fault::BoundSlashedExtra && slashed && !prefix.is_empty() {
            entries.push(json!({"path": format!("{prefix}3"), "properties": 1}));
        }
        if fault == Fault::BoundOtherWriter && prefix.is_empty() && !slashed {
            entries.push(json!({"path": "zzz/other", "properties": 1}));
        }
        let hides_root = fault == Fault::BoundEmptyRoot || (fault == Fault::BoundEmptySlash && slashed);
        if hides_root && prefix.is_empty() {
            entries.clear();
        }
        let endless = fault == Fault::Endless || (fault == Fault::EndlessForBob && who == "bob");
        let one = |at: usize| entries.iter().skip(at).take(1).cloned().collect::<Vec<_>>();
        let number = |t: &str| -> Option<usize> { t.strip_prefix('p').unwrap_or(t).split('~').next()?.parse().ok() };
        let at: usize = match &token {
            Some(t) if fault == Fault::OpaqueTokens => {
                let bound = t.strip_prefix(OPAQUE).and_then(|r| r.split_once(':')).filter(|(_, p)| *p == prefix);
                let Some(at) = bound.and_then(|(n, _)| n.parse().ok()) else { return problem(400, "invalid-input") };
                self.opaque_followed += 1;
                at
            }
            Some(t) if fault.bound() => {
                let held = t.strip_prefix('b').and_then(|r| r.split_once(':')).filter(|(_, p)| *p == prefix);
                let Some(at) = held.and_then(|(n, _)| n.parse().ok()) else { return problem(400, "invalid-input") };
                at
            }
            t => t.as_deref().and_then(number).unwrap_or(0),
        };
        let more = at + 1 < entries.len();
        let (page, next): (Vec<Value>, Option<Value>) = match fault {
            Fault::Unpaged => (entries, None),
            _ if endless => (one(0), Some(json!("again"))),
            Fault::EndlessNewTokens => (one(0), Some(json!(format!("again-{}", self.followed)))),
            Fault::EmptyForever => (Vec::new(), Some(json!(format!("void-{}", self.followed)))),
            Fault::LongEmptyRuns => {
                // `v<object>.<empty pages served before it>`
                let step = token.as_deref().and_then(|t| t.strip_prefix('v')?.split_once('.'));
                let (at, k): (usize, u32) =
                    step.and_then(|(a, k)| Some((a.parse().ok()?, k.parse().ok()?))).unwrap_or((0, 0));
                if at < 2 && k < 600 {
                    (Vec::new(), Some(json!(format!("v{at}.{}", k + 1))))
                } else {
                    (one(at), (at + 1 < entries.len()).then(|| json!(format!("v{}.0", at + 1))))
                }
            }
            Fault::BoundEmptyFirst if token.is_none() => (Vec::new(), Some(json!(format!("b0:{prefix}")))),
            Fault::BoundUneven if slashed && token.is_none() => (entries, None),
            Fault::BoundCut if req.query("pageSize").is_some() => (one(0), None),
            f if f.bound() => (one(at), more.then(|| json!(format!("b{}:{prefix}", at + 1)))),
            Fault::Cycle => {
                let at = usize::from(token.as_deref() == Some("c1"));
                let next = ["c1", "c0"][at];
                (one(at.min(entries.len().saturating_sub(1))), Some(json!(next)))
            }
            Fault::EmptyPagesFirst if matches!(token.as_deref(), None | Some("e1" | "e2")) => {
                let next = match token.as_deref() {
                    None => "e1",
                    Some("e1") => "e2",
                    _ => "p0",
                };
                (Vec::new(), Some(json!(next)))
            }
            Fault::LeaksBehindNumber if who == "bob" => (one(at), more.then(|| json!(at + 1))),
            Fault::PathInBobToken if who == "bob" && token.is_none() => {
                (Vec::new(), Some(json!(format!("p0{HIDDEN_IN_TOKEN}"))))
            }
            Fault::PathInBobToken if who == "bob" => {
                (one(at), more.then(|| json!(format!("p{}{HIDDEN_IN_TOKEN}", at + 1))))
            }
            Fault::OpaqueTokens => (one(at), more.then(|| json!(format!("{OPAQUE}{}:{prefix}", at + 1)))),
            Fault::NullToken => (one(at), Some(if more { json!(format!("p{}", at + 1)) } else { Value::Null })),
            _ => (one(at), more.then(|| json!(format!("p{}", at + 1)))),
        };
        for e in &page {
            self.served.push((who.to_string(), text(&e["path"])));
        }
        let mut body = json!({ "objects": page });
        if let Some(n) = next {
            body["nextPageToken"] = n;
        }
        Reply::json(200, body)
    }

    fn answer(&mut self, req: &Req, who: &str, fault: Fault) -> Reply {
        if req.path() == "/.well-known/restact" {
            let features = [
                "data-plane",
                "object-listing",
                "object-listing-prefix",
                "object-query",
                "typed-values",
                "code-management",
            ];
            return Reply::json(
                200,
                json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
                    "features": features}, "verbs": []}),
            );
        }
        match (req.method.as_str(), req.path()) {
            ("GET", "/act") => self.list(req, who, fault),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("OPTIONS", p) if p.ends_with("/props") => Reply::empty(204).with_header("allow", "GET, PUT"),
            ("PUT", p) if p.ends_with("/props") => Reply::empty(204),
            ("PUT", p) => {
                let path = stub::percent_decode(p.strip_prefix("/act/").unwrap_or_default());
                let doc = serde_json::from_slice(&req.body).unwrap_or_default();
                self.objects.insert(path, doc);
                Reply::empty(201)
            }
            _ => problem(404, "not-found"),
        }
    }
}

type Shared = Arc<Mutex<State>>;

fn server(fault: Fault) -> (stub::Stub, Shared) {
    let state: Shared = Shared::default();
    let seen = state.clone();
    let srv = serve(move |req: &Req| {
        let who = match req.header("authorization") {
            Some("Bearer bob-tok") => "bob",
            _ => "alice",
        };
        seen.lock().unwrap().answer(req, who, fault)
    });
    (srv, state)
}

fn run(srv: &stub::Stub, only: &str) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let demo = stub::dummy_fixture(dir.path(), "demo.wasm");
    run_conformance(
        &srv.base,
        &[
            ("RESTACT_FIX_DEMO", demo.as_str()),
            ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
            ("RESTACT_CONFORMANCE_ONLY", only),
            ("RESTACT_CONFORMANCE_TOKEN", "alice-tok"),
            ("RESTACT_TOKEN_ALICE", "alice-tok"),
            ("RESTACT_TOKEN_BOB", "bob-tok"),
        ],
    )
}

fn was_served(state: &Shared, who: &str, path: &str) -> bool {
    state.lock().unwrap().served.iter().any(|(w, p)| w == who && p == path)
}

#[track_caller]
fn assert_all_pass(fault: Fault) -> Shared {
    let (srv, state) = server(fault);
    let rep = run(&srv, &ALL.join(","));
    for id in ALL {
        assert_eq!(rep.tag(id), "PASS", "{fault:?}: {id}: {}", rep.dump());
    }
    state
}

#[test]
fn a_server_with_one_object_a_page_passes() {
    let state = assert_all_pass(Fault::None);
    assert!(was_served(&state, "alice", "conf-list/1"), "the later page was never read");
}

#[test]
fn a_server_without_pagination_passes() {
    assert_all_pass(Fault::Unpaged);
}

#[test]
fn an_object_leaked_on_a_later_page_fails() {
    for (id, path) in [(ACL, "confvault/1"), (PREFIX_ACL, "confpvault/1")] {
        let (srv, state) = server(Fault::Leaks);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        let detail = rep.detail(id);
        assert!(detail.contains("bob") && detail.contains(path), "{id}: {}", rep.dump());
        assert!(was_served(&state, "bob", path), "{id}: the leaked entry was never served");
    }
}

#[test]
fn a_wrong_object_on_a_later_filtered_page_fails() {
    for (id, path) in [(QUERY, "confq/3"), (TYPED, "conftypedf/x")] {
        let (srv, state) = server(Fault::FilterLeaks);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains(path), "{id}: must name {path}: {}", rep.dump());
        assert!(was_served(&state, "alice", path), "{id}: the wrong entry was never served");
    }
}

#[track_caller]
fn assert_endless_fails(fault: Fault, id: &str) {
    let (srv, state) = server(fault);
    let rep = run(&srv, id);
    assert_eq!(rep.tag(id), "FAIL", "{fault:?}: {id}: {}", rep.dump());
    assert!(rep.detail(id).to_lowercase().contains("page"), "{fault:?}: {id}: {}", rep.dump());
    let followed = state.lock().unwrap().followed;
    assert!((2..RUNAWAY).contains(&followed), "{fault:?}: {id}: followed {followed} tokens");
}

#[test]
fn a_listing_that_never_ends_fails_and_does_not_hang() {
    for id in [LIST, ACL, PREFIX_ACL] {
        assert_endless_fails(Fault::Endless, id);
    }
}

#[test]
fn an_absence_that_cannot_be_read_to_the_end_fails() {
    for id in [ACL, PREFIX_ACL] {
        assert_endless_fails(Fault::EndlessForBob, id);
    }
}

#[test]
fn an_object_on_no_page_fails() {
    let (srv, state) = server(Fault::Omits);
    let rep = run(&srv, LIST);
    assert_eq!(rep.tag(LIST), "FAIL", "{}", rep.dump());
    assert!(rep.detail(LIST).contains("conf-list/1"), "{}", rep.dump());
    assert!(state.lock().unwrap().followed >= 1, "the listing was not read to its end");
}

#[test]
fn a_throttled_later_page_is_asked_for_again() {
    for fault in [Fault::ThrottlesOnce, Fault::UnavailableOnce] {
        let (srv, state) = server(fault);
        let rep = run(&srv, LIST);
        assert_eq!(rep.tag(LIST), "PASS", "{fault:?}: {}", rep.dump());
        assert_eq!(state.lock().unwrap().throttled, 1, "{fault:?}: no page was throttled");
    }
}

#[test]
fn a_listing_that_stays_throttled_skips() {
    for id in [LIST, ACL] {
        let (srv, state) = server(Fault::AlwaysThrottles);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "SKIP", "{id}: {}", rep.dump());
        assert!(rep.detail(id).to_lowercase().contains("throttl"), "{id}: {}", rep.dump());
        let throttled = state.lock().unwrap().throttled;
        assert!((2..=11).contains(&throttled), "{id}: asked {throttled} times");
    }
}

#[test]
fn a_listing_that_brings_nothing_new_fails_after_a_few_pages() {
    for fault in [Fault::EndlessNewTokens, Fault::Cycle] {
        for id in [LIST, ACL, PREFIX_ACL] {
            let (srv, state) = server(fault);
            let rep = run(&srv, id);
            assert_eq!(rep.tag(id), "FAIL", "{fault:?}: {id}: {}", rep.dump());
            assert!(rep.detail(id).to_lowercase().contains("page"), "{fault:?}: {id}: {}", rep.dump());
            let followed = state.lock().unwrap().followed;
            assert!((2..20).contains(&followed), "{fault:?}: {id}: followed {followed} tokens");
        }
    }
}

#[test]
fn empty_pages_before_the_objects_pass() {
    let state = assert_all_pass(Fault::EmptyPagesFirst);
    assert!(was_served(&state, "alice", "conf-list/1"), "the object behind the empty pages was never read");
}

#[test]
fn a_listing_of_empty_pages_is_given_up_early() {
    for id in [LIST, ACL] {
        let (srv, state) = server(Fault::EmptyForever);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "SKIP", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains("page"), "{id}: {}", rep.dump());
        let followed = state.lock().unwrap().followed;
        assert!((900..=1001).contains(&followed), "{id}: followed {followed} tokens");
    }
}

#[test]
fn a_page_with_an_entry_starts_the_empty_run_again() {
    let (srv, state) = server(Fault::LongEmptyRuns);
    let rep = run(&srv, LIST);
    assert_eq!(rep.tag(LIST), "PASS", "{}", rep.dump());
    assert!(state.lock().unwrap().followed > 1000, "fewer empty pages than the cap were followed");
}

#[test]
fn an_unavailable_page_without_retry_after_fails() {
    let (srv, state) = server(Fault::UnavailableBare);
    let rep = run(&srv, LIST);
    assert_eq!(rep.tag(LIST), "FAIL", "{}", rep.dump());
    assert!(rep.detail(LIST).contains("503"), "{}", rep.dump());
    assert_eq!(state.lock().unwrap().throttled, 1, "no page was refused");
}

/// The prefix check assumes neither a page size nor an order.
#[test]
fn the_prefix_check_passes_on_short_empty_first_descending_and_uneven_pages() {
    const ID: &str = "OPT/OBJLIST-PREFIX-01";
    for fault in [Fault::Bound, Fault::BoundEmptyFirst, Fault::BoundDescending, Fault::BoundUneven] {
        let (srv, state) = server(fault);
        let rep = run(&srv, ID);
        assert_eq!(rep.tag(ID), "PASS", "{fault:?}: {}", rep.dump());
        assert!(was_served(&state, "alice", "confpfx/a/2"), "{fault:?}: the second object was never read");
    }
}

#[test]
fn an_object_more_under_the_slashed_prefix_on_a_later_page_fails() {
    const ID: &str = "OPT/OBJLIST-PREFIX-01";
    let (srv, state) = server(Fault::BoundSlashedExtra);
    let rep = run(&srv, ID);
    assert_eq!(rep.tag(ID), "FAIL", "{}", rep.dump());
    assert!(rep.detail(ID).contains("/confpfx/a/"), "{}", rep.dump());
    assert!(was_served(&state, "alice", "confpfx/a/3"), "the extra object was never served");
}

#[test]
fn an_object_another_client_stores_between_two_listings_passes() {
    const ID: &str = "OPT/OBJLIST-PREFIX-01";
    let (srv, state) = server(Fault::BoundOtherWriter);
    let rep = run(&srv, ID);
    assert_eq!(rep.tag(ID), "PASS", "{}", rep.dump());
    assert!(was_served(&state, "alice", "zzz/other"), "the other client's object was never served");
}

#[test]
fn an_empty_prefix_that_lists_nothing_fails() {
    const ID: &str = "OPT/OBJLIST-PREFIX-01";
    for fault in [Fault::BoundEmptyRoot, Fault::BoundEmptySlash] {
        let (srv, _) = server(fault);
        let rep = run(&srv, ID);
        assert_eq!(rep.tag(ID), "FAIL", "{fault:?}: {}", rep.dump());
        assert!(rep.detail(ID).contains("empty prefix"), "{fault:?}: {}", rep.dump());
    }
}

#[test]
fn a_page_cut_short_without_a_token_fails() {
    const ID: &str = "OPT/OBJLIST-PREFIX-01";
    let (srv, _) = server(Fault::BoundCut);
    let rep = run(&srv, ID);
    assert_eq!(rep.tag(ID), "FAIL", "{}", rep.dump());
    assert!(rep.detail(ID).contains("nextPageToken"), "{}", rep.dump());
}

#[test]
fn a_null_next_page_token_ends_the_listing() {
    assert_all_pass(Fault::NullToken);
}

#[test]
fn a_next_page_token_that_is_not_a_string_fails() {
    for id in [ACL, PREFIX_ACL] {
        let (srv, _) = server(Fault::LeaksBehindNumber);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains("nextPageToken"), "{id}: {}", rep.dump());
    }
}

#[test]
fn a_hidden_path_spelled_in_a_page_token_fails() {
    for (id, path) in [(ACL, "confvault/1"), (PREFIX_ACL, "confpvault/1")] {
        let (srv, state) = server(Fault::PathInBobToken);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        let detail = rep.detail(id);
        assert!(detail.contains("bob") && detail.contains(path), "{id}: {}", rep.dump());
        assert!(!detail.contains(HIDDEN_IN_TOKEN), "{id}: the token is printed: {}", rep.dump());
        assert!(!was_served(&state, "bob", path), "{id}: the path must be in the token only");
    }
}

#[test]
fn tokens_that_need_url_encoding_pass() {
    for id in ["OPT/OBJLIST-TOKEN-01", "OPT/OBJLIST-PREFIX-01"] {
        let (srv, state) = server(Fault::OpaqueTokens);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
        assert!(state.lock().unwrap().opaque_followed >= 1, "{id}: no opaque token came back");
    }
}
