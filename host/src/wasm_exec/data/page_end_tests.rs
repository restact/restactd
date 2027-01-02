//! Where a listing or query page ends. A page ends by what it returns, so its ends and tokens say nothing about
//! the size of a row or ancestor the caller cannot read, and no page holds more than 64 MiB of readable maps.
//!
//! Backends come from `grants_tests::backends()` (Mem, Fs, and PostgreSQL under `--features postgres`).

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::*;
use crate::page_token::TokenPlane;
use crate::policy::{PropAcl, Subject};
use crate::store::{Attrs, QueryObject, Store};
use crate::strict_json::parsed_size;
use crate::tests::grants_tests::{backends, uniq};

const MIB: usize = 1024 * 1024;
/// What one page may hold of readable maps (with each row's path and string order value).
const PAGE: usize = 64 * MIB;
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

fn bob() -> Principal {
    Principal { subject: Some("bob".into()), ..Default::default() }
}

/// A root no other test uses; `tail` keeps two roots of one comparison the same length.
fn root(tail: char) -> String {
    let u: String = uniq("pe").chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{}{tail}", u.to_lowercase())
}

fn executor(store: Arc<dyn Store>) -> WasmtimeExecutor {
    let mut exec = WasmtimeExecutor::new(store).expect("executor");
    exec.set_policy_inheritance(true);
    exec
}

/// A record stored as `owner`'s. These cells are about page ends, so a row without a `$policy` is `anonymous`'s,
/// which anyone reads.
fn row(owner: &str, members: &[(&str, &str)]) -> Attrs {
    let mut a = Attrs::new();
    a.insert("$owner".into(), json!(owner));
    for (k, v) in members {
        a.insert((*k).to_string(), json!(v));
    }
    a
}

fn put(exec: &WasmtimeExecutor, path: &str, attrs: &Attrs) {
    exec.ctx.store.put_attrs(path, attrs).expect("seed");
}

/// Declare `name` under `{root}/` through a verb owned by alice.
fn declare(exec: &WasmtimeExecutor, root: &str, name: &str, read: Subject, default: Option<Value>) {
    let prop = PropertyDef {
        name: name.to_string(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        max_bytes: None,
        inherit: default.is_some(),
        default,
        acl: PropAcl { read: vec![read], write: vec![Subject::Owner] },
    };
    let dv = DeployedVerb {
        call_owners: Default::default(),
        declared: Default::default(),
        owner_authored: false,
        code_writer: crate::registry::CodeWriter::NotOwner,
        anonymous_code: false,
        http: None,
        sha256: "deadbeef".into(),
        kind: VerbKind::Function,
        limits: Limits::default(),
        imports: vec![],
        allowed_calls: HashSet::new(),
        action_calls: Default::default(),
        policy: Policy::default_for("alice"),
        granted_compose: false,
        granted_data: true,
        granted_event: false,
        granted_llm: false,
        source_media_type: "application/wasm".into(),
        source_sha256: None,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        data_properties: vec![prop.into()],
        runs_as_owner: false,
        invoker_grant: false,
        invoker_via: Vec::new(),
        elevated: None,
        paused: false,
        code_fault: None,
        native: None,
    };
    exec.ctx.registry.insert(&format!("{root}/"), name, dv);
}

/// One query as bob, with the caps the caller names.
#[derive(Clone, Copy)]
struct Ask {
    order: Option<&'static str>,
    descending: bool,
    limit: usize,
    max_scan: usize,
    max_reads: usize,
}

const ASK: Ask = Ask { order: None, descending: false, limit: 50, max_scan: 10_000, max_reads: 20_000 };

fn page(exec: &WasmtimeExecutor, root: &str, a: Ask, token: Option<&str>) -> (Vec<QueryObject>, Option<String>) {
    exec.ctx
        .query_objects_until(
            TokenPlane::Query,
            &format!("{root}/"),
            a.order,
            a.descending,
            None,
            a.limit,
            token,
            &bob(),
            a.max_scan,
            a.max_reads,
            None,
        )
        .expect("page")
}

/// Every page of the walk, each as (paths below the root, token length).
fn walk(exec: &WasmtimeExecutor, root: &str, a: Ask) -> Vec<(Vec<String>, Option<usize>)> {
    let mut pages = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..500 {
        let (rows, next) = page(exec, root, a, token.as_deref());
        pages.push((rows.iter().map(|o| o.path[root.len()..].to_string()).collect(), next.as_ref().map(String::len)));
        token = next;
        if token.is_none() {
            return pages;
        }
    }
    panic!("the walk did not end");
}

// ---- a row or ancestor the caller cannot read moves nothing ----

/// 20 rows bob reads (`/g00/x` ..) each under its own never-stored parent, and `/g09x/..` between the tenth and
/// eleventh in path and in `k` order, which only alice reads. `hidden` seeds that part.
fn seed_around(exec: &WasmtimeExecutor, root: &str, hidden: &dyn Fn(&WasmtimeExecutor, &str)) {
    declare(exec, root, "k", Subject::Public, None);
    for i in 0..20 {
        put(exec, &format!("{root}/g{i:02}/x"), &row("anonymous", &[("k", &format!("{:03}", i * 2))]));
    }
    hidden(exec, root);
}

fn hidden_row(exec: &WasmtimeExecutor, root: &str, pad: usize) {
    let pad = "p".repeat(pad);
    put(exec, &format!("{root}/g09x/x"), &row("alice", &[("k", "019"), ("pad", &pad), ("$policy", OWNER_ONLY)]));
}

/// A marked anchor only alice reads, over several rows, so a page meets the anchor again and again.
fn hidden_ancestor(exec: &WasmtimeExecutor, root: &str, pad: usize) {
    let anchor = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
    let pad = "p".repeat(pad);
    put(exec, &format!("{root}/g09x"), &row("alice", &[("pad", &pad), ("$policy", anchor)]));
    for leaf in 0..8 {
        put(exec, &format!("{root}/g09x/{leaf}"), &row("anonymous", &[("k", "019")]));
    }
}

/// The page ends a walk can meet, and how each is provoked.
const ENDS: [(&str, Ask); 3] = [
    ("row count", Ask { limit: 3, ..ASK }),
    ("scan cap", Ask { max_scan: 4, ..ASK }),
    ("ancestor cap", Ask { max_reads: 3, ..ASK }),
];

fn assert_same_walks(what: &str, small: &dyn Fn(&WasmtimeExecutor, &str), large: &dyn Fn(&WasmtimeExecutor, &str)) {
    for b in backends() {
        let (rs, rl) = (root('s'), root('l'));
        assert_eq!(rs.len(), rl.len(), "the two roots are one length");
        let exec = executor(b.store.clone());
        seed_around(&exec, &rs, small);
        seed_around(&exec, &rl, large);
        for (end, ask) in ENDS {
            for order in [None, Some("k")] {
                for descending in [false, true] {
                    let ask = Ask { order, descending, ..ask };
                    let at = format!("{what}, {} {end} order={order:?} desc={descending}", b.name);
                    let (s, l) = (walk(&exec, &rs, ask), walk(&exec, &rl, ask));
                    assert!(s.len() > 2, "{at}: the end was never met: {s:?}");
                    let seen: Vec<&String> = s.iter().flat_map(|p| &p.0).collect();
                    assert_eq!(seen.len(), 20, "{at}: every readable row once: {seen:?}");
                    assert_eq!(seen.iter().collect::<HashSet<_>>().len(), 20, "{at}: a row repeated: {seen:?}");
                    assert_eq!(s, l, "{at}: pages and token lengths");
                }
            }
        }
    }
}

#[test]
fn a_hidden_rows_size_moves_no_page_end() {
    assert_same_walks("row", &|e, r| hidden_row(e, r, 1), &|e, r| hidden_row(e, r, 6 * MIB));
}

#[test]
fn a_hidden_ancestors_size_moves_no_page_end() {
    assert_same_walks("ancestor", &|e, r| hidden_ancestor(e, r, 1), &|e, r| hidden_ancestor(e, r, 9 * MIB));
}

/// A page ended by the scan cap carries a token of one length for its kind of order, whatever the row it stopped
/// at holds, is named or lets the caller read.
#[test]
fn capped_tokens_have_one_length() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('c');
        declare(&exec, &r, "k", Subject::Public, None);
        let long_name = "n".repeat(200);
        put(&exec, &format!("{r}/a"), &row("anonymous", &[("k", "1")]));
        put(&exec, &format!("{r}/b-{long_name}"), &row("anonymous", &[("k", "2")]));
        put(&exec, &format!("{r}/c"), &row("alice", &[("k", "3"), ("$policy", OWNER_ONLY)]));
        put(&exec, &format!("{r}/d"), &row("alice", &[("k", &"4".repeat(700)), ("$policy", OWNER_ONLY)]));
        put(&exec, &format!("{r}/e"), &row("anonymous", &[("k", "5")]));
        for order in [None, Some("k")] {
            for descending in [false, true] {
                let lengths: Vec<usize> = (1..5)
                    .map(|max_scan| {
                        let ask = Ask { order, descending, max_scan, ..ASK };
                        let next = page(&exec, &r, ask, None).1;
                        next.unwrap_or_else(|| panic!("{}: the cap of {max_scan} was not met", b.name)).len()
                    })
                    .collect();
                assert!(
                    lengths.iter().all(|n| *n == lengths[0]),
                    "{} order={order:?} desc={descending}: token lengths differ by the row the cap stopped at: {lengths:?}",
                    b.name
                );
            }
        }
    }
}

// ---- the page's byte limit ----

/// What a returned row weighs: the estimate of its readable map, its path and a string order value.
fn weight(o: &QueryObject) -> usize {
    let map: serde_json::Map<String, Value> = o.readable.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let order = if o.order_rank == 1 { o.order_value.len() } else { 0 };
    parsed_size(&Value::Object(map)) + o.path.len() + order
}

/// Walks and checks every page: within the limit, and ended only when the next row did not fit. Returns the
/// paths below the root, page by page.
fn walk_by_bytes(at: &str, exec: &WasmtimeExecutor, root: &str, ask: Ask) -> Vec<Vec<String>> {
    let mut token: Option<String> = None;
    let mut pages: Vec<(Vec<String>, usize, usize)> = Vec::new();
    for _ in 0..500 {
        let (rows, next) = page(exec, root, ask, token.as_deref());
        assert!(!rows.is_empty() || next.is_none(), "{at}: an empty page with a token");
        let total: usize = rows.iter().map(weight).sum();
        let first = rows.first().map_or(0, weight);
        let names = rows.iter().map(|o| o.path[root.len()..].to_string()).collect();
        pages.push((names, total, first));
        token = next;
        if token.is_none() {
            break;
        }
    }
    assert!(token.is_none(), "{at}: the walk did not end");
    for (i, (names, total, _)) in pages.iter().enumerate() {
        assert!(*total <= PAGE, "{at}: page {i} holds {total} bytes in {} rows", names.len());
        if let Some(next) = pages.get(i + 1) {
            assert!(total + next.2 > PAGE, "{at}: page {i} ended at {total} bytes though the next row fits");
        }
    }
    pages.into_iter().map(|p| p.0).collect()
}

fn assert_each_once(at: &str, pages: &[Vec<String>], rows: usize, descending: bool) {
    let seen: Vec<&String> = pages.iter().flatten().collect();
    let mut want = seen.clone();
    want.sort();
    want.dedup();
    if descending {
        want.reverse();
    }
    assert_eq!(seen.len(), rows, "{at}: every row once");
    assert_eq!(seen, want, "{at}: in order, none repeated");
}

#[test]
fn a_page_ends_at_its_byte_limit() {
    let body = "b".repeat(3 * MIB);
    let mut across: Vec<Vec<Vec<Vec<String>>>> = Vec::new();
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('b');
        for i in 0..24 {
            put(&exec, &format!("{r}/r{i:02}"), &row("anonymous", &[("body", &body), ("k", &format!("{}", i % 3))]));
        }
        let mut walks = Vec::new();
        for order in [None, Some("k")] {
            for descending in [false, true] {
                let at = format!("{} order={order:?} desc={descending}", b.name);
                let pages = walk_by_bytes(&at, &exec, &r, Ask { order, descending, ..ASK });
                let seen: HashSet<&String> = pages.iter().flatten().collect();
                assert_eq!((pages.iter().flatten().count(), seen.len()), (24, 24), "{at}: every row once");
                assert!(pages.len() > 1, "{at}: 72 MiB of rows came as one page");
                walks.push(pages);
            }
        }
        across.push(walks);
    }
    assert!(across.windows(2).all(|w| w[0] == w[1]), "the stores end their pages at different rows");
}

/// 80 tiny rows under one declared default of 1 MiB.
fn seed_defaults(exec: &WasmtimeExecutor, root: &str, read: Subject, column: Subject) {
    declare(exec, root, "d", read, Some(json!("d".repeat(MIB))));
    declare(exec, root, "k", column, None);
    for i in 0..80 {
        let public = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
        put(exec, &format!("{root}/r{i:02}"), &row("bob", &[("k", &format!("{i:02}")), ("$policy", public)]));
    }
}

#[test]
fn used_defaults_weigh_in_the_page() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let used = root('u');
        seed_defaults(&exec, &used, Subject::Public, Subject::Public);
        for order in [None, Some("k")] {
            let at = format!("{} order={order:?}", b.name);
            let pages = walk_by_bytes(&at, &exec, &used, Ask { order, limit: 100, ..ASK });
            assert_each_once(&at, &pages, 80, false);
            assert!(pages.len() > 1, "{at}: 80 MiB of used defaults came as one page");
        }
    }
}

/// A default the caller may not read is not returned, so it weighs nothing.
#[test]
fn a_denied_default_weighs_nothing() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('n');
        declare(&exec, &r, "d", Subject::Sub("nobody".into()), Some(json!("d".repeat(MIB))));
        for i in 0..80 {
            put(&exec, &format!("{r}/r{i:02}"), &row("anonymous", &[("v", "x")]));
        }
        let (rows, next) = page(&exec, &r, Ask { limit: 100, ..ASK }, None);
        assert_eq!((rows.len(), next.is_some()), (80, false), "{}: the count alone ends the page", b.name);
        assert!(rows.iter().all(|o| !o.readable.contains_key("d")), "{}: the default is denied", b.name);
    }
}

/// A column read by the row's owner places each row by what the caller may read. Its window holds at most 64 MiB
/// of readable maps, and a fuller one is a shorter page with a token, ended where the plain column ends it.
#[test]
fn a_placed_page_ends_where_a_plain_one_does() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let (plain, placed) = (root('q'), root('p'));
        seed_defaults(&exec, &plain, Subject::Public, Subject::Public);
        seed_defaults(&exec, &placed, Subject::Public, Subject::Owner);
        for descending in [false, true] {
            let ask = Ask { order: Some("k"), descending, limit: 100, ..ASK };
            let at = format!("{} placed desc={descending}", b.name);
            let got = walk_by_bytes(&at, &exec, &placed, ask);
            assert_each_once(&at, &got, 80, descending);
            assert!(got.len() > 1, "{at}: 80 MiB of rows came as one page");
            assert_eq!(got, walk_by_bytes(b.name, &exec, &plain, ask), "{at}: not where the plain column ends");
        }
    }
}

/// The query a native verb reaches is bounded by the listing's limit, not by a verb's memory.
#[test]
fn a_native_verbs_query_page_holds_more_than_a_guests() {
    let body = "b".repeat(3 * MIB);
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('v');
        let public = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
        for i in 0..8 {
            put(&exec, &format!("{r}/r{i:02}"), &row("alice", &[("body", &body), ("$policy", public)]));
        }
        let (rows, next) = exec
            .ctx
            .query_objects(TokenPlane::Query, &format!("{r}/"), None, false, None, 100, None, &bob())
            .expect("page");
        assert_eq!((rows.len(), next), (8, None), "{}: 24 MiB fit one page", b.name);
    }
}

// ---- GET /act ----

async fn list(st: &Arc<crate::app_state::AppState>, query: &str) -> Value {
    let request = Request::builder().uri(format!("/act?{query}")).body(Body::empty()).expect("request");
    let resp = crate::grants::test_router(st).oneshot(request).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    assert_eq!(status, StatusCode::OK, "GET /act?{query}");
    serde_json::from_slice(&bytes).expect("a JSON listing")
}

/// A listing page weighs what it returns: the `readMask` values, and otherwise only the paths.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_weighs_what_it_returns() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('g');
        seed_defaults(&exec, &r, Subject::Public, Subject::Public);
        let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
        Arc::get_mut(&mut st).expect("state not shared").store = b.store.clone();

        let whole = list(&st, &format!("prefix={r}/&pageSize=100")).await;
        let objects = whole["objects"].as_array().expect("objects");
        assert_eq!((objects.len(), whole.get("nextPageToken")), (80, None), "{}: no readMask", b.name);
        assert!(objects.iter().all(|o| o["properties"] == 2), "{}: the member count includes the default", b.name);

        let mut query = format!("prefix={r}/&pageSize=100&readMask=d");
        let mut seen = 0;
        let mut pages = 0;
        loop {
            let got = list(&st, &query).await;
            let objects = got["objects"].as_array().expect("objects");
            assert!(objects.iter().all(|o| o["values"]["d"].as_str().map(str::len) == Some(MIB)), "{}", b.name);
            assert!(objects.len() * MIB <= PAGE, "{}: {} MiB of values in one page", b.name, objects.len());
            // The listing is bounded by its own limit, not by a verb's memory.
            assert!(pages > 0 || objects.len() > 8, "{}: {} rows in the first page", b.name, objects.len());
            seen += objects.len();
            pages += 1;
            assert!(pages <= 80, "{}: the walk did not end", b.name);
            let Some(token) = got["nextPageToken"].as_str() else { break };
            query = format!("prefix={r}/&pageSize=100&readMask=d&pageToken={token}");
        }
        assert_eq!((seen, pages > 1), (80, true), "{}: every row once, over several pages", b.name);
    }
}
