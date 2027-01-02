//! The page loop under small `ReadLimits`: how much is loaded, kept or read again is a memory limit only and never
//! moves a page end. `held_bytes_peak` is the most parsed bytes the loads, page, window and memo held at once on
//! this thread.

use std::sync::Arc;

use serde_json::{json, Value};

use super::*;
use crate::page_token::TokenPlane;
use crate::policy::{PropAcl, Subject};
use crate::store::{Attrs, MemStore, QueryObject, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, uniq};
use crate::tests::page_store_tests::breakable;

const KIB: usize = 1024;
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const ANCHOR: &str = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

fn bob() -> Principal {
    Principal { subject: Some("bob".into()), ..Default::default() }
}

fn root(tail: char) -> String {
    let u: String = uniq("pl").chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{}{tail}", u.to_lowercase())
}

fn executor(store: Arc<dyn Store>) -> WasmtimeExecutor {
    let mut exec = WasmtimeExecutor::new(store).expect("executor");
    exec.set_policy_inheritance(true);
    exec
}

/// A record of alice's with no `$policy` is stored as `anonymous`'s, so anyone reads it: these cells are about
/// page ends.
fn put(exec: &WasmtimeExecutor, path: &str, owner: &str, members: &[(&str, &str)]) {
    let public = owner == "alice" && !members.iter().any(|(k, _)| *k == "$policy");
    let owner = if public { "anonymous" } else { owner };
    let mut a = Attrs::new();
    a.insert("$owner".into(), json!(owner));
    for (k, v) in members {
        a.insert((*k).to_string(), json!(v));
    }
    exec.ctx.store.put_attrs(path, &a).expect("seed");
}

fn declare_column(exec: &WasmtimeExecutor, root: &str, name: &str, read: Subject) {
    declare(exec, root, "decl", name, read, false);
}

pub(super) fn declare(exec: &WasmtimeExecutor, root: &str, verb: &str, name: &str, read: Subject, inherit: bool) {
    let prop = PropertyDef {
        name: name.to_string(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        max_bytes: None,
        inherit,
        default: None,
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
        allowed_calls: Default::default(),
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
    exec.ctx.registry.insert(&format!("{root}/"), verb, dv);
}

/// Every byte limit, small; the others stay at their real values.
fn limits(page: usize, load: usize, memo: usize) -> ReadLimits {
    ReadLimits { path_batch: load, ordered_batch: load, page, window: page, shape_chunk: load, memo }
}

#[derive(Clone, Copy)]
struct Ask {
    order: Option<&'static str>,
    descending: bool,
    limit: usize,
    max_scan: usize,
    max_reads: usize,
}

const ASK: Ask = Ask { order: None, descending: false, limit: 50, max_scan: 10_000, max_reads: 20_000 };

/// The one call that names the signature.
fn page(
    exec: &WasmtimeExecutor,
    root: &str,
    a: Ask,
    l: &ReadLimits,
    token: Option<&str>,
) -> (Vec<QueryObject>, Option<String>) {
    exec.ctx
        .query_objects_bounded(
            TokenPlane::Query,
            &format!("{root}/"),
            a.order,
            a.descending,
            None,
            a.limit,
            token,
            &bob(),
            a.max_scan,
            l,
            a.max_reads,
            None,
            None,
        )
        .expect("page")
}

type Walk = Vec<(Vec<String>, Option<usize>)>;

fn walk(exec: &WasmtimeExecutor, root: &str, a: Ask, l: &ReadLimits) -> Walk {
    let mut pages = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..500 {
        let (rows, next) = page(exec, root, a, l, token.as_deref());
        pages.push((rows.iter().map(|o| o.path[root.len()..].to_string()).collect(), next.as_ref().map(String::len)));
        token = next;
        if token.is_none() {
            return pages;
        }
    }
    panic!("the walk did not end");
}

fn names(w: &Walk) -> Vec<String> {
    w.iter().flat_map(|p| p.0.iter().cloned()).collect()
}

#[test]
fn the_default_limits_are_the_constants() {
    let d = ReadLimits::default();
    assert_eq!(
        (d.path_batch, d.ordered_batch, d.page, d.window, d.shape_chunk, d.memo),
        (4 << 20, 16 << 20, 64 << 20, 64 << 20, 4 << 20, 8 << 20)
    );
}

/// 20 readable rows of 10 KiB under never-stored parents, and between the tenth and eleventh a part only alice
/// reads: `hidden` seeds it.
fn seed_around(exec: &WasmtimeExecutor, root: &str, hidden: &dyn Fn(&WasmtimeExecutor, &str)) {
    declare_column(exec, root, "k", Subject::Public);
    let v = "v".repeat(10 * KIB);
    for i in 0..20 {
        put(exec, &format!("{root}/g{i:02}/x"), "alice", &[("k", &format!("{:03}", i * 2)), ("v", &v)]);
    }
    hidden(exec, root);
}

fn ends() -> [(&'static str, Ask, ReadLimits); 4] {
    let wide = 1 << 30;
    [
        ("row count", Ask { limit: 3, ..ASK }, limits(wide, 1, wide)),
        ("bytes", ASK, limits(35 * KIB, 1, wide)),
        ("scan cap", Ask { max_scan: 4, ..ASK }, limits(wide, 1, wide)),
        ("ancestor cap", Ask { max_reads: 8, ..ASK }, limits(wide, 25 * KIB, 4 * KIB)),
    ]
}

/// The walks over both seeds are equal, page for page and token length for token length.
fn assert_same_walks(what: &str, small: &dyn Fn(&WasmtimeExecutor, &str), large: &dyn Fn(&WasmtimeExecutor, &str)) {
    for b in backends() {
        let (rs, rl) = (root('s'), root('l'));
        let exec = executor(b.store.clone());
        seed_around(&exec, &rs, small);
        seed_around(&exec, &rl, large);
        for (end, ask, l) in ends() {
            for order in [None, Some("k")] {
                for descending in [false, true] {
                    let ask = Ask { order, descending, ..ask };
                    let at = format!("{what}, {} {end} order={order:?} desc={descending}", b.name);
                    let (s, g) = (walk(&exec, &rs, ask, &l), walk(&exec, &rl, ask, &l));
                    assert!(s.len() > 2, "{at}: the end was never met: {s:?}");
                    let mut seen = names(&s);
                    seen.sort();
                    seen.dedup();
                    assert_eq!((names(&s).len(), seen.len()), (20, 20), "{at}: every readable row once");
                    assert_eq!(s, g, "{at}: pages and token lengths");
                }
            }
        }
    }
}

fn hidden_row(exec: &WasmtimeExecutor, root: &str, k: &str, pad: usize) {
    let pad = "p".repeat(pad);
    put(exec, &format!("{root}/g09x/x"), "alice", &[("k", k), ("pad", &pad), ("$policy", OWNER_ONLY)]);
}

#[test]
fn a_hidden_rows_size_moves_no_byte_or_load_end() {
    assert_same_walks("row", &|e, r| hidden_row(e, r, "019", 1), &|e, r| hidden_row(e, r, "019", 200 * KIB));
}

#[test]
fn a_hidden_sort_keys_length_moves_no_page_end() {
    let long = format!("019{}", "k".repeat(5 * KIB));
    assert_same_walks("sort key", &|e, r| hidden_row(e, r, "019", 1), &|e, r| hidden_row(e, r, &long, 1));
}

/// A large marked anchor over several hidden rows passes the memo limit; where pages end does not follow.
#[test]
fn a_hidden_ancestor_over_the_memo_limit_moves_no_page_end() {
    let seed = |pad: usize| {
        move |e: &WasmtimeExecutor, r: &str| {
            let pad = "p".repeat(pad);
            put(e, &format!("{r}/g09x"), "alice", &[("pad", &pad), ("$policy", ANCHOR)]);
            for leaf in 0..8 {
                put(e, &format!("{r}/g09x/{leaf}"), "alice", &[("k", "019")]);
            }
        }
    };
    assert_same_walks("ancestor", &seed(1), &seed(200 * KIB));
}

fn seed_rows(exec: &WasmtimeExecutor, root: &str, owner: &str, rows: usize, size: usize) {
    let v = "v".repeat(size);
    for i in 0..rows {
        put(exec, &format!("{root}/r{i:02}"), owner, &[("k", &format!("{i:02}")), ("v", &v)]);
    }
}

#[test]
fn the_bytes_held_stay_within_the_limits() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('h');
        declare_column(&exec, &r, "k", Subject::Public);
        seed_rows(&exec, &r, "alice", 20, 100 * KIB);
        // A row over the page limit comes alone.
        put(&exec, &format!("{r}/r07"), "alice", &[("k", "07"), ("v", &"v".repeat(900 * KIB))]);
        let l = limits(350 * KIB, 200 * KIB, 64 * KIB);
        for order in [None, Some("k")] {
            for descending in [false, true] {
                let at = format!("{} order={order:?} desc={descending}", b.name);
                super::reset_held_bytes_peak();
                let w = walk(&exec, &r, Ask { order, descending, ..ASK }, &l);
                let peak = super::held_bytes_peak();
                let mut want: Vec<String> = (0..20).map(|i| format!("/r{i:02}")).collect();
                if descending {
                    want.reverse();
                }
                assert_eq!(names(&w), want, "{at}: every row once, in order");
                assert!(w.iter().any(|p| p.0 == ["/r07"]), "{at}: the large row comes alone: {w:?}");
                assert!(peak >= 900 * KIB, "{at}: the gauge saw the large row: {peak}");
                // Page, load and memo, each with one record over: two of those can be the large one.
                let bound = l.page + l.ordered_batch + l.memo + 2 * 901 * KIB + 101 * KIB;
                assert!(peak <= bound, "{at}: {peak} held, over {bound}");
            }
        }
    }
}

/// A load that names its members is cut by what it asked for, so the stores cover the same rows per load and hold
/// the same, whatever of a record each left out.
#[test]
fn a_load_of_named_members_covers_the_same_rows_on_every_store() {
    let mask = std::collections::BTreeSet::from(["title".to_string()]);
    let (asked, big) = ("t".repeat(300 * KIB), "b".repeat(1024 * KIB));
    let mut first: Option<(Vec<usize>, usize)> = None;
    for b in backends() {
        let r = root('n');
        let _scratch = b.scratch(&r);
        let fault = FaultStore::new(b.store.clone());
        let exec = executor(fault.clone());
        for i in 0..30 {
            put(&exec, &format!("{r}/r{i:02}"), "alice", &[("title", &asked), ("body", &big)]);
        }
        super::reset_held_bytes_peak();
        let (rows, _) = exec.ctx.list_page(&format!("{r}/"), None, &mask, 100, None, &bob(), None).expect("a page");
        let got = (fault.load_log(), super::held_bytes_peak());
        assert_eq!(rows.len(), 30, "{}", b.name);
        assert!(got.0.len() > 1, "{}: the loads were never cut: {:?}", b.name, got.0);
        assert_eq!(&got, first.get_or_insert_with(|| got.clone()), "{}: paths per load, bytes held", b.name);
    }
}

#[test]
fn a_placed_window_stays_within_its_limit() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let (plain, placed) = (root('q'), root('p'));
        declare_column(&exec, &plain, "k", Subject::Public);
        declare_column(&exec, &placed, "k", Subject::Owner);
        seed_rows(&exec, &plain, "bob", 30, 100 * KIB);
        seed_rows(&exec, &placed, "bob", 30, 100 * KIB);
        let l = limits(350 * KIB, 200 * KIB, 64 * KIB);
        for descending in [false, true] {
            let ask = Ask { order: Some("k"), descending, ..ASK };
            let at = format!("{} desc={descending}", b.name);
            super::reset_held_bytes_peak();
            let got = walk(&exec, &placed, ask, &l);
            let peak = super::held_bytes_peak();
            assert_eq!(names(&got), names(&walk(&exec, &plain, ask, &l)), "{at}");
            let pages = |w: &Walk| w.iter().map(|p| p.0.clone()).collect::<Vec<_>>();
            assert_eq!(pages(&got), pages(&walk(&exec, &plain, ask, &l)), "{at}: ends where the plain column does");
            assert!(got.len() > 1, "{at}: the window never filled");
            let bound = l.window + l.path_batch + l.memo + 3 * 101 * KIB;
            assert!(peak > 0 && peak <= bound, "{at}: {peak} held, bound {bound}");
        }
    }
}

/// A row left for the next page is not passed over by a later, smaller row that would still fit, whichever of
/// them is found first.
#[test]
fn a_placed_page_passes_over_no_row() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let big = "x".repeat(200 * KIB);
        for (tail, values) in [('u', ["a", "b", "c"]), ('d', ["c", "b", "a"])] {
            let (plain, placed) = (root(tail), root(tail));
            declare_column(&exec, &plain, "k", Subject::Public);
            declare_column(&exec, &placed, "k", Subject::Owner);
            for r in [&plain, &placed] {
                for (i, k) in values.iter().enumerate() {
                    let filler = if i == 1 { big.as_str() } else { "" };
                    put(&exec, &format!("{r}/r{i:02}"), "bob", &[("k", k), ("filler", filler)]);
                }
            }
            let mut want = vec![vec!["/r00".to_string()], vec!["/r01".into()], vec!["/r02".into()]];
            if values[0] > values[2] {
                want.reverse();
            }
            let ask = Ask { order: Some("k"), ..ASK };
            let l = limits(100 * KIB, 1 << 30, 64 * KIB);
            for r in [&plain, &placed] {
                let got: Vec<Vec<String>> = walk(&exec, r, ask, &l).into_iter().map(|p| p.0).collect();
                assert_eq!(got, want, "{} {values:?}", b.name);
            }
        }
    }
}

/// Several rows leave the window in turn: the page still ends before the first of them in the order.
#[test]
fn a_placed_page_ends_before_the_first_row_it_dropped() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let big = "x".repeat(40 * KIB);
        let (plain, placed) = (root('q'), root('p'));
        declare_column(&exec, &plain, "k", Subject::Public);
        declare_column(&exec, &placed, "k", Subject::Owner);
        let l = limits(30 * KIB, 1 << 30, 64 * KIB);
        for r in [&plain, &placed] {
            let rows = [("1", ""), ("5", ""), ("7", &big), ("3", &big), ("6", "")];
            for (i, (k, filler)) in rows.into_iter().enumerate() {
                put(&exec, &format!("{r}/r{i:02}"), "bob", &[("k", k), ("filler", filler)]);
            }
            let ask = Ask { order: Some("k"), ..ASK };
            let got: Vec<Vec<String>> = walk(&exec, r, ask, &l).into_iter().map(|p| p.0).collect();
            assert_eq!(got, [vec!["/r00"], vec!["/r03"], vec!["/r01", "/r04"], vec!["/r02"]], "{}", b.name);
        }
    }
}

/// Rows a page does not return, hidden ones and those of earlier pages, take no room in it.
#[test]
fn a_placed_page_end_does_not_move_with_rows_it_does_not_return() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let (alone, among) = (root('a'), root('m'));
        for r in [&alone, &among] {
            declare_column(&exec, r, "k", Subject::Owner);
            seed_rows(&exec, r, "bob", 12, 10 * KIB);
        }
        let pad = "p".repeat(200 * KIB);
        for at in ["r00x", "r05x", "r11x"] {
            put(&exec, &format!("{among}/{at}"), "alice", &[("k", at), ("pad", &pad), ("$policy", OWNER_ONLY)]);
        }
        let ask = Ask { order: Some("k"), ..ASK };
        let l = limits(35 * KIB, 1 << 30, 64 * KIB);
        let pages = |r: &str| walk(&exec, r, ask, &l).into_iter().map(|p| p.0).collect::<Vec<_>>();
        let want = pages(&alone);
        assert_eq!(want.iter().map(Vec::len).collect::<Vec<_>>(), [3; 4], "{}", b.name);
        assert_eq!(pages(&among), want, "{}", b.name);
    }
}

/// An ancestor counts once for each group of `PLACED_BATCH` rows a placed query examines.
#[test]
fn a_placed_query_counts_ancestor_reads_per_group_of_rows() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('c');
        let p = format!("{r}/p");
        declare_column(&exec, &r, "k", Subject::Owner);
        put(&exec, &r, "bob", &[]);
        put(&exec, &p, "bob", &[]);
        for i in 0..2 * PLACED_BATCH + 88 {
            put(&exec, &format!("{p}/r{i:03}"), "bob", &[("k", &format!("{i:03}"))]);
        }
        let ask = |max_reads| {
            exec.ctx.query_objects_bounded(
                TokenPlane::Query,
                &format!("{p}/"),
                Some("k"),
                false,
                None,
                5,
                None,
                &bob(),
                10_000,
                &ReadLimits::default(),
                max_reads,
                None,
                None,
            )
        };
        // Two ancestors, three groups of rows.
        assert!(matches!(ask(6), Err(PageTokenError::ScanBound)), "{}", b.name);
        assert_eq!(ask(7).expect("page").0.len(), 5, "{}", b.name);
    }
}

#[test]
fn a_placed_ordering_pages_as_a_plain_one_does() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for seed in 1..=40u64 {
            println!("{} seed={seed}", b.name);
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let (plain, placed) = (root('q'), root('p'));
            declare_column(&exec, &plain, "k", Subject::Public);
            declare_column(&exec, &placed, "k", Subject::Owner);
            for i in 0..3 + rng.below(18) {
                let k = rng.below(6).to_string();
                let filler = "f".repeat([0, 1, 10, 40][rng.below(4)] * KIB);
                let hidden = rng.below(5) == 0;
                for r in [&plain, &placed] {
                    let mut members = vec![("filler", filler.as_str())];
                    // One value in six is no value.
                    if k != "5" {
                        members.push(("k", &k));
                    }
                    if hidden {
                        members.push(("$policy", OWNER_ONLY));
                    }
                    put(&exec, &format!("{r}/r{i:02}"), if hidden { "alice" } else { "bob" }, &members);
                }
            }
            let ask = Ask { order: Some("k"), descending: rng.below(2) == 1, limit: 1 + rng.below(6), ..ASK };
            let l = limits((5 + rng.below(60)) * KIB, (1 + rng.below(50)) * KIB, 64 * KIB);
            let pages = |r: &str| walk(&exec, r, ask, &l).into_iter().map(|p| p.0).collect::<Vec<_>>();
            assert_eq!(pages(&placed), pages(&plain), "{} seed={seed}", b.name);
        }
    }
}

#[test]
fn shape_is_the_same_at_any_chunk_size() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('c');
        put(&exec, &r, "alice", &[("title", "t")]);
        seed_rows(&exec, &r, "alice", 20, 100 * KIB);
        put(&exec, &format!("{r}/r05"), "alice", &[("$policy", OWNER_ONLY)]);
        let shape = |chunk: usize| {
            let l = limits(1 << 30, chunk, 64 * KIB);
            let s = exec.ctx.object_shape_bounded(&r, &bob(), None, &l).expect("shape");
            (s.properties, s.children, s.verbs)
        };
        let whole = shape(1 << 30);
        assert_eq!(whole.1.len(), 19, "{}: the hidden child is left out", b.name);
        for chunk in [1, 250 * KIB] {
            super::reset_held_bytes_peak();
            assert_eq!(shape(chunk), whole, "{}: chunk {chunk}", b.name);
            let peak = super::held_bytes_peak();
            let bound = chunk + 2 * 101 * KIB;
            assert!(peak > 0 && peak <= bound, "{}: {peak} held, bound {bound}", b.name);
        }
    }
}

/// A listing counts every member the caller reads and returns only the ones asked for. It holds no other value
/// of a row, the filter's member included.
#[test]
fn a_listing_keeps_only_what_it_returns() {
    const ROWS: usize = 24;
    const BIG: usize = 1024 * KIB;
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('m');
        declare(&exec, &r, "hidden", "k", Subject::Owner, false);
        declare(&exec, &r, "shared-down", "up", Subject::Public, true);
        let big = "x".repeat(BIG);
        put(&exec, &r, "alice", &[("up", &big)]);
        for i in 0..ROWS {
            let tag = if i % 2 == 0 { "a" } else { "b" };
            let members = [("big", big.as_str()), ("tag", tag), ("note", "n"), ("k", "not bob's")];
            put(&exec, &format!("{r}/r{i:02}"), "alice", &members);
        }
        let prefix = format!("{r}/");
        let list = |filter: Option<(&str, &str)>, mask: &[&str]| {
            let mask = mask.iter().map(|m| (*m).to_string()).collect();
            super::reset_held_bytes_peak();
            let (rows, next) =
                crate::executors::Executor::list_page(&exec, &prefix, filter, &mask, 1000, None, &bob(), None)
                    .expect("list");
            let peak = super::held_bytes_peak();
            assert_eq!(next, None, "{}", b.name);
            // One load of records and the one ancestor record.
            let bound = ReadLimits::default().path_batch + 3 * BIG;
            assert!(peak > 0 && peak <= bound, "{} mask={mask:?}: {peak} held, bound {bound}", b.name);
            rows.into_iter()
                .map(|o| (o.path, o.members.expect("a count"), Value::Object(o.values.into_iter().collect())))
                .collect::<Vec<_>>()
        };
        let want = |step: usize, values: &Value| {
            (0..ROWS).step_by(step).map(|i| (format!("{r}/r{i:02}"), 4, values.clone())).collect::<Vec<_>>()
        };
        assert_eq!(list(None, &[]), want(1, &json!({})), "{}", b.name);
        assert_eq!(list(None, &["note", "k", "absent"]), want(1, &json!({"note": "n"})), "{}", b.name);
        assert_eq!(list(Some(("tag", "a")), &["note"]), want(2, &json!({"note": "n"})), "{}", b.name);
        assert_eq!(list(Some(("tag", "a")), &["tag"]), want(2, &json!({"tag": "a"})), "{}", b.name);
        assert_eq!(list(Some(("k", "not bob's")), &[]), vec![], "{}: a hidden member never matches", b.name);
    }
}

/// An ordered page passes over the prefix once, however many loads it takes.
#[test]
fn an_ordered_page_passes_over_the_prefix_once() {
    for b in backends() {
        if !b.store.ordered_query_scans_prefix() {
            continue;
        }
        let exec = executor(b.store.clone());
        let r = root('o');
        declare_column(&exec, &r, "k", Subject::Public);
        for i in 0..200 {
            let k = format!("{i:03}");
            let mut members = vec![("k", k.as_str())];
            if i % 40 != 0 {
                members.push(("$policy", OWNER_ONLY));
            }
            put(&exec, &format!("{r}/r{i:03}"), "alice", &members);
        }
        for descending in [false, true] {
            let before = crate::store::prefix_passes();
            let ask = Ask { order: Some("k"), descending, ..ASK };
            let (rows, next) = page(&exec, &r, ask, &limits(1 << 30, 1, 1 << 30), None);
            assert_eq!((rows.len(), next), (5, None), "{} desc={descending}", b.name);
            assert_eq!(crate::store::prefix_passes() - before, 1, "{} desc={descending}", b.name);
        }
    }
}

fn faulted() -> (Arc<FaultStore>, WasmtimeExecutor) {
    let fault = FaultStore::new(Arc::new(MemStore::default()));
    let dynamic: Arc<dyn Store> = fault.clone();
    (fault, executor(dynamic))
}

/// A row is judged and placed by the record loaded for it: one that changed its key, or left, after the keys were
/// read is not returned at its old place.
#[test]
fn a_row_that_moved_or_left_after_its_key_was_read() {
    for order in [None, Some("k")] {
        let (fault, exec) = faulted();
        let r = root('m');
        declare_column(&exec, &r, "k", Subject::Public);
        for i in 0..6 {
            put(&exec, &format!("{r}/r{i}"), "alice", &[("k", &format!("{}", i + 1))]);
        }
        let (store, paths) = (exec.ctx.store.clone(), r.clone());
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        fault.after_page_keys(Box::new(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            store.delete_attrs(&format!("{paths}/r1")).expect("delete");
            for (leaf, k, other) in [("r2", "9", "x"), ("r3", "0", "x"), ("r4", "5", "new")] {
                let mut a = Attrs::new();
                a.insert("$owner".into(), json!("anonymous"));
                a.insert("k".into(), json!(k));
                a.insert("v".into(), json!(other));
                store.put_attrs(&format!("{paths}/{leaf}"), &a).expect("change");
            }
        }));
        let (rows, next) = page(&exec, &r, Ask { order, ..ASK }, &ReadLimits::default(), None);
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst), "the change ran between the two calls");
        let got: Vec<&str> = rows.iter().map(|o| &o.path[r.len()..]).collect();
        // In path order the key cannot change, so the re-keyed rows stay where they are.
        let want: &[&str] = if order.is_some() { &["/r0", "/r4", "/r5"] } else { &["/r0", "/r2", "/r3", "/r4", "/r5"] };
        assert_eq!((got.as_slice(), next), (want, None), "order={order:?}");
        let r4 = rows.iter().find(|o| o.path.ends_with("/r4")).expect("r4");
        assert_eq!(r4.readable.get("v"), Some(&Value::from("new")), "the loaded record is returned");
    }
}

/// An ancestor is read after the rows it judges, in every load, so a policy narrowed between two loads hides the
/// rows of the later one.
#[test]
fn an_ancestor_changed_between_loads_judges_the_later_rows() {
    let (fault, exec) = faulted();
    let r = root('a');
    put(&exec, &format!("{r}/p"), "alice", &[("title", "t")]);
    for i in 0..4 {
        put(&exec, &format!("{r}/p/r{i}"), "alice", &[("v", "x")]);
    }
    let (store, parent) = (exec.ctx.store.clone(), format!("{r}/p"));
    fault.before_load(
        2,
        Box::new(move || {
            let mut a = Attrs::new();
            a.insert("$owner".into(), json!("alice"));
            a.insert("$policy".into(), json!(ANCHOR));
            store.put_attrs(&parent, &a).expect("narrow");
        }),
    );
    let (rows, _) = page(&exec, &r, ASK, &limits(1 << 30, 1, 1 << 30), None);
    let got: Vec<&str> = rows.iter().map(|o| &o.path[r.len()..]).collect();
    assert_eq!(got, ["/p", "/p/r0"], "rows loaded after the change are judged by it");
}

/// A record kept only as a note judges no record read after it. Each padded ancestor is over the memo limit, so
/// only the last one read is held and the anchor is a note by the time the second row is judged.
#[test]
fn a_later_row_is_not_judged_by_a_note_taken_for_an_earlier_row() {
    const OPEN: &str = r#"{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}"#;
    let exec = executor(Arc::new(MemStore::new()));
    declare(&exec, "ws", "decl-p", "p", Subject::Public, true);
    let pad = "p".repeat(8 * KIB);
    put(&exec, "ws/g", "alice", &[("$policy", OPEN), ("pad", &pad)]);
    for path in ["ws/g/a", "ws/g/k/c"] {
        put(&exec, path, "alice", &[("note", "n")]);
    }
    put(&exec, "ws/g/k", "alice", &[("pad", &pad)]);
    let attrs_of = |path: &str| exec.ctx.store.get_attrs(path).expect("attrs");
    let (a, c) = (attrs_of("ws/g/a"), attrs_of("ws/g/k/c"));
    let read = |path: &str, attrs: &Attrs| exec.ctx.read_object_from_attrs_held(path, attrs, &bob()).expect("no fault");

    let scope = AncestorMemoScope::open();
    ancestor_memo_bound(4 * KIB);
    assert!(read("ws/g/a", &a).is_some(), "control: row one is readable while the anchor is public");
    put(&exec, "ws/g", "alice", &[("$policy", ANCHOR), ("pad", &pad)]);
    put(&exec, "ws/g/k", "alice", &[("p", "written after the change"), ("pad", &pad)]);
    let noted = read("ws/g/k/c", &c);
    drop(scope);

    assert!(read("ws/g/k/c", &c).is_none(), "control: a fresh read is denied under the narrowed anchor");
    assert!(noted.is_none(), "ws/g/k/c was judged by the note of the anchor as it was before: {noted:?}");
}

/// A read made again under a memo that stays open is judged by its ancestors as they are now, not as the attempt
/// before read them.
#[test]
fn a_read_made_again_is_not_judged_by_an_ancestor_of_the_attempt_before() {
    const OPEN: &str = r#"{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}"#;
    let exec = executor(Arc::new(MemStore::new()));
    declare(&exec, "ws", "decl-p", "p", Subject::Public, true);
    put(&exec, "ws/g", "alice", &[("$policy", OPEN)]);
    put(&exec, "ws/g/a", "alice", &[("note", "n")]);

    let scope = AncestorMemoScope::open();
    let mut attempts = 0;
    let found = settle(&exec.ctx.registry, |turn| {
        attempts += 1;
        let attrs = exec.ctx.store.get_attrs("ws/g/a").expect("attrs");
        let read = exec.ctx.read_object_from_attrs_held("ws/g/a", &attrs, &bob()).expect("no fault");
        if attempts == 1 {
            assert!(read.is_some(), "control: readable while the anchor is public");
            put(&exec, "ws/g", "alice", &[("$policy", ANCHOR)]);
            put(&exec, "ws/g/a", "alice", &[("note", "written after the change")]);
            declare(&exec, "ws", "decl-p", "p", Subject::Owner, true);
            turn.check("ws/g/a", ["p"]);
            assert!(turn.changed(), "control: the declaration changed");
        }
        read
    });
    drop(scope);

    assert_eq!(attempts, 2, "the read is made again once");
    let found = found.expect("the second attempt saw no change");
    assert!(found.is_none(), "the anchor of the first attempt judged the row of the second: {found:?}");
}

/// The walk of one row holds no more of its ancestors than the memo limit, or one record over it, whatever the
/// depth of the stored chain above the row.
#[test]
fn a_chain_of_stored_ancestors_is_held_within_the_memo_limit() {
    const DEPTH: usize = 8;
    const PAD: usize = 100 * KIB;
    // It governs nothing below; the property it names is read with it.
    const NAMES_PAD: &str = r#"{"read":["public","prop:pad"],"write":["owner"],"delete":["owner"]}"#;
    let (page_bytes, load, memo) = (64 * KIB, 16 * KIB, 4 * KIB);
    for b in backends() {
        let exec = executor(b.store.clone());
        let pad = "p".repeat(PAD);
        let chain = |tail: char, read: Subject| {
            let mut at = root(tail);
            for _ in 1..DEPTH {
                put(&exec, &at, "alice", &[("$policy", NAMES_PAD), ("pad", &pad)]);
                at.push_str("/c");
            }
            put(&exec, &at, "alice", &[("$policy", NAMES_PAD), ("pad", &pad)]);
            declare_column(&exec, &at, "k", read);
            // Each row under a stored parent of its own, so every row adds to the counted reads.
            for i in 0..12 {
                put(&exec, &format!("{at}/g{i:02}"), "bob", &[("k", &format!("{i:02}a"))]);
                put(&exec, &format!("{at}/g{i:02}/x"), "bob", &[("k", &format!("{i:02}b"))]);
            }
            at
        };
        let (plain, placed) = (chain('n', Subject::Public), chain('o', Subject::Owner));
        let held = |at: &str, bound: usize| {
            let peak = super::held_bytes_peak();
            assert!(peak >= PAD, "{at}: the gauge saw an ancestor: {peak}");
            assert!(peak <= bound, "{at}: {peak} held, over {bound}");
        };
        let tight = limits(page_bytes, load, memo);
        let wide = limits(page_bytes, load, 1 << 30);
        // Page or window, load, the memo's records and notes, and one record over.
        let bound = page_bytes + load + 2 * memo + PAD + 4 * KIB;
        for (what, r, order) in [("query", &plain, None), ("placed", &placed, Some("k"))] {
            for descending in [false, true] {
                // In path order the ancestor-read bound ends pages too.
                let max_reads = if order.is_none() { DEPTH + 4 } else { ASK.max_reads };
                let ask = Ask { order, descending, max_reads, ..ASK };
                let at = format!("{} {what} desc={descending}", b.name);
                super::reset_held_bytes_peak();
                let got = walk(&exec, r, ask, &tight);
                held(&at, bound);
                assert_eq!(names(&got).len(), 24, "{at}: every row once");
                assert_eq!(got, walk(&exec, r, ask, &wide), "{at}: pages and token lengths");
                assert!(order.is_some() || got.len() > 2, "{at}: the read bound was never met: {got:?}");
            }
        }
        let shape = |l: &ReadLimits| {
            let s = exec.ctx.object_shape_bounded(&plain, &bob(), None, l).expect("shape");
            (s.properties, s.children, s.verbs)
        };
        let at = format!("{} shape", b.name);
        super::reset_held_bytes_peak();
        let got = shape(&tight);
        held(&at, bound);
        assert_eq!(got.1.len(), 12, "{at}");
        assert_eq!(got, shape(&wide), "{at}");
    }
}

/// A load ends before a row it cannot read: only a page that needs the row fails, and no row is passed over.
#[test]
fn a_load_ends_before_a_row_it_cannot_read() {
    let tag = root('u');
    for b in breakable(&tag) {
        let exec = executor(b.store.clone());
        for (case, size) in [('s', 1), ('l', 40 * KIB)] {
            let r = format!("{tag}{case}");
            let v = "v".repeat(size);
            for i in 0..5 {
                put(&exec, &format!("{r}/r{i}"), "bob", &[("v", &v)]);
            }
            let repair = b.spoil(&format!("{r}/r2"));
            let l = limits(1 << 30, 16 * KIB, 1 << 30);
            let at = format!("{} case {case}", b.name);
            let ask = Ask { limit: 1, ..ASK };
            let (rows, token) = page(&exec, &r, ask, &l, None);
            assert_eq!(rows.iter().map(|o| &o.path[r.len()..]).collect::<Vec<_>>(), ["/r0"], "{at}");
            for limit in [1, 10] {
                let got = exec.ctx.query_objects_until(
                    TokenPlane::Query,
                    &format!("{r}/"),
                    None,
                    false,
                    None,
                    limit,
                    token.as_deref().filter(|_| limit == 1),
                    &bob(),
                    10_000,
                    20_000,
                    None,
                );
                assert!(
                    matches!(got, Err(PageTokenError::StoreUnavailable)),
                    "{at} limit={limit}: the page needs the row"
                );
            }
            assert!(exec.ctx.object_shape_checked(&r, &bob()).is_err(), "{at}: no shape without the child");
            repair();
            let (mut token, mut got) = (token, Vec::new());
            while let Some(t) = token {
                let (rows, next) = page(&exec, &r, ask, &l, Some(&t));
                got.extend(rows.iter().map(|o| o.path[r.len()..].to_string()));
                token = next;
            }
            assert_eq!(got, ["/r1", "/r2", "/r3", "/r4"], "{at}: the token passes over no row");
        }
    }
}

#[test]
fn a_verb_page_is_its_share_of_the_memory_and_at_most_64_mib() {
    use crate::wasm_exec::frame::{page_divisor, SCRIPT_HEAP_BYTES};
    let page = |memory, media: &str| verb_page_bytes(memory, page_divisor(media));
    assert_eq!(page(SCRIPT_HEAP_BYTES, "text/javascript"), 6 << 20);
    assert_eq!(page(SCRIPT_HEAP_BYTES, "text/x-python"), 2 << 20);
    assert_eq!(page(Limits::default().memory_bytes, "application/wasm"), 8 << 20, "at the default limit");
    assert_eq!(page(256 << 20, "application/wasm"), 64 << 20);
    assert_eq!(page(1 << 30, "application/wasm"), 64 << 20, "never above the listing's page");
    assert_eq!(page(0, "text/x-python"), 0);
}

/// An array and an object of empty arrays: little text, many parsed bytes.
fn nested_values() -> [Value; 2] {
    let object = (0..200).map(|i| (format!("m{i:03}"), json!([]))).collect::<serde_json::Map<_, _>>();
    [Value::Array(vec![json!([]); 1024]), Value::Object(object)]
}

fn put_value(exec: &WasmtimeExecutor, path: &str, owner: &str, k: &Value) {
    let mut a = Attrs::new();
    a.insert("$owner".into(), json!(owner));
    a.insert("k".into(), k.clone());
    a.insert("v".into(), json!("x"));
    exec.ctx.store.put_attrs(path, &a).expect("seed");
}

/// What a row weighs when its order value is an array or an object: the value counts again, parsed.
fn weight_with_order(o: &QueryObject) -> usize {
    let map: serde_json::Map<String, Value> = o.readable.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let order: Value = serde_json::from_str(&o.order_value).expect("a JSON order value");
    crate::strict_json::parsed_size(&Value::Object(map)) + o.path.len() + crate::strict_json::parsed_size(&order)
}

/// Eight rows that all hold `value` in column `k`, read by `read`, owned by bob.
fn seed_ordered(exec: &WasmtimeExecutor, tail: char, read: Subject, value: &Value) -> String {
    let r = root(tail);
    declare_column(exec, &r, "k", read);
    for i in 0..8 {
        put_value(exec, &format!("{r}/r{i:02}"), "bob", value);
    }
    r
}

fn sizes(w: &Walk) -> Vec<usize> {
    w.iter().map(|p| p.0.len()).collect()
}

#[test]
fn an_array_or_object_order_value_counts_toward_the_page_end() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for value in nested_values() {
            for (kind, read) in [("plain", Subject::Public), ("placed", Subject::Owner)] {
                let r = seed_ordered(&exec, 'w', read, &value);
                let ask = Ask { order: Some("k"), ..ASK };
                let (first, _) = page(&exec, &r, Ask { limit: 1, ..ask }, &ReadLimits::default(), None);
                // Exactly two rows fit; without the order value's weight three or more would.
                let l = limits(2 * weight_with_order(&first[0]), 1 << 20, 1 << 20);
                for descending in [false, true] {
                    let at = format!("{} {kind} desc={descending} object={}", b.name, value.is_object());
                    let got = walk(&exec, &r, Ask { descending, ..ask }, &l);
                    assert_eq!(sizes(&got), [2, 2, 2, 2], "{at}: two rows a page");
                    assert_eq!(names(&got).len(), 8, "{at}: every row once");
                }
            }
        }
    }
}

#[test]
fn a_placed_ordering_by_an_array_ends_at_the_same_row_as_a_plain_one() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let value = &nested_values()[0];
        let plain = seed_ordered(&exec, 'q', Subject::Public, value);
        let placed = seed_ordered(&exec, 'p', Subject::Owner, value);
        let ask = Ask { order: Some("k"), ..ASK };
        let (first, _) = page(&exec, &plain, Ask { limit: 1, ..ask }, &ReadLimits::default(), None);
        let l = limits(2 * weight_with_order(&first[0]), 1 << 20, 1 << 20);
        let paths = |r: &str| walk(&exec, r, ask, &l).into_iter().map(|p| p.0).collect::<Vec<_>>();
        let got = paths(&plain);
        assert_eq!(got.len(), 4, "{}: two rows a page", b.name);
        assert_eq!(paths(&placed), got, "{}", b.name);
    }
}

#[test]
fn a_first_row_over_the_page_limit_comes_alone_with_a_cursor() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for read in [Subject::Public, Subject::Owner] {
            let r = seed_ordered(&exec, 'f', read.clone(), &nested_values()[0]);
            let ask = Ask { order: Some("k"), ..ASK };
            let l = limits(1, 1 << 20, 1 << 20);
            let (rows, next) = page(&exec, &r, ask, &l, None);
            assert_eq!((rows.len(), next.is_some()), (1, true), "{} {read:?}", b.name);
            assert_eq!(sizes(&walk(&exec, &r, ask, &l)), [1; 8], "{} {read:?}", b.name);
        }
    }
}

/// An order value the caller may not read is returned empty, so its size moves no page end.
#[test]
fn a_hidden_order_value_weighs_as_empty() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let seen = json!([[]]);
        let seed = |tail: char, hidden: &Value| {
            let r = root(tail);
            declare_column(&exec, &r, "k", Subject::Owner);
            for i in 0..8 {
                let (owner, k) = if i % 2 == 0 { ("bob", &seen) } else { ("alice", hidden) };
                put_value(&exec, &format!("{r}/r{i:02}"), owner, k);
            }
            r
        };
        let small = seed('s', &json!([]));
        let large = seed('l', &Value::Array(vec![json!([]); 64 * KIB]));
        let ask = Ask { order: Some("k"), ..ASK };
        let l = limits(4 * KIB, 1 << 20, 1 << 20);
        let paths = |r: &str| walk(&exec, r, ask, &l).into_iter().map(|p| p.0).collect::<Vec<_>>();
        assert_eq!(paths(&large), paths(&small), "{}", b.name);
    }
}

/// A small seeded generator, so a failing tree can be run again.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

const NAMES: [&str; 3] = ["a", "b", "c"];

/// Paths up to five segments deep, most with a record: plain members, a marked anchor or a broken policy.
fn random_tree(rng: &mut Rng, exec: &WasmtimeExecutor) -> Vec<String> {
    let mut paths = vec!["t".to_string()];
    for _ in 0..30 {
        let parent = &paths[rng.below(paths.len())];
        if parent.matches('/').count() < 4 {
            let child = format!("{parent}/{}", rng.below(3));
            if !paths.contains(&child) {
                paths.push(child);
            }
        }
    }
    for path in &paths {
        let mut members: Vec<(&str, String)> = Vec::new();
        for name in NAMES {
            if rng.below(3) == 0 {
                members.push((name, "v".repeat(rng.below(600))));
            }
        }
        match rng.below(5) {
            0 => members.push(("$policy", ANCHOR.to_string())),
            1 => members.push(("$policy", "{".to_string())),
            2 => continue,
            _ => {}
        }
        let members: Vec<(&str, &str)> = members.iter().map(|(k, v)| (*k, v.as_str())).collect();
        put(exec, path, "alice", &members);
    }
    paths
}

/// The counted reads of a memo that never drops a record for its size.
#[derive(Default)]
struct KeepsAll {
    entries: std::collections::HashMap<String, (u64, bool)>,
    next: u64,
    misses: usize,
}

impl KeepsAll {
    fn read(&mut self, path: &str, floor: &mut u64, governance_need: bool, full: bool) {
        match self.entries.get(path) {
            Some(&(stamp, full)) if stamp > *floor && (full || governance_need) => *floor = stamp,
            _ => {
                self.misses += 1;
                self.next += 1;
                self.entries.insert(path.to_string(), (self.next, full));
                *floor = self.next;
            }
        }
    }
}

/// What the ancestor-read bound counts does not depend on what the memo dropped for its size, and a note
/// answers only for names its record does not hold. Random trees and walks, against the memo that drops nothing.
#[test]
fn the_counted_reads_are_those_of_a_memo_that_drops_nothing() {
    for seed in 1..=60u64 {
        let mut rng = Rng(seed);
        let exec = executor(Arc::new(MemStore::default()));
        let paths = random_tree(&mut rng, &exec);
        for (governance_only, memo) in [false, true].into_iter().flat_map(|g| [0, 700, 8 << 20].map(|m| (g, m))) {
            let at = format!("seed={seed} governance_only={governance_only} memo={memo}");
            let _memo = if governance_only { AncestorMemoScope::open_governance() } else { AncestorMemoScope::open() };
            ancestor_memo_bound(memo);
            let mut model = KeepsAll::default();
            for _ in 0..200 {
                if rng.below(11) == 0 {
                    ancestor_memo_new_window();
                    model.entries.clear();
                }
                if rng.below(7) == 0 {
                    ancestor_memo_drop_held();
                }
                let row = &paths[rng.below(paths.len())];
                let mut floor = ancestor_memo_floor(row);
                let mut kept_floor = model.entries.get(row).map_or(0, |e| e.0);
                for (end, _) in row.rmatch_indices('/') {
                    let path = &row[..end];
                    let wanted: Vec<&str> = NAMES.iter().copied().filter(|_| rng.below(2) == 0).collect();
                    let need = match rng.below(3) {
                        0 => Need::Governance,
                        1 => Need::Holder(&wanted),
                        _ => Need::Record,
                    };
                    let found = exec.ctx.ancestor(path, &mut floor, need).expect("read");
                    let stored = std::rc::Rc::new(exec.ctx.store.get_attrs(path).expect("stored"));
                    let rule = crate::store::rule_of(&stored);
                    let (governs, _) = Governance::of(&stored, true);
                    assert_eq!(std::mem::discriminant(&found.governance), std::mem::discriminant(&governs), "{at}");
                    match (&found.record, need) {
                        (Some(record), _) if !matches!(governs, Governance::Anchor(_)) => {
                            let cut = !need.of_whole() && **record == rule;
                            assert!(cut || *record == stored, "{at}: {path} came with {:?}", record.keys());
                        }
                        (None, Need::Holder(names)) if !governance_only => {
                            assert!(names.iter().all(|n| !stored.contains_key(*n)), "{at}: {path} holds a name");
                        }
                        (None, Need::Record) => panic!("{at}: {path} came with no record"),
                        _ => {}
                    }
                    let full = !governance_only || matches!(governs, Governance::Anchor(_));
                    model.read(path, &mut kept_floor, matches!(need, Need::Governance), full);
                    assert_eq!(ancestor_memo_misses(), model.misses, "{at}: {path} for {row}");
                }
            }
        }
    }
}

#[test]
fn a_load_that_stopped_early_is_followed_by_a_shorter_one_that_grows_again() {
    let (fault, exec) = faulted();
    let r = root('g');
    let big = "b".repeat(40 * KIB);
    for i in 0..200 {
        let v = if i < 5 { big.as_str() } else { "x" };
        put(&exec, &format!("{r}/r{i:03}"), "bob", &[("v", v)]);
    }
    let ask = Ask { limit: 200, ..ASK };
    let (rows, next) = page(&exec, &r, ask, &limits(1 << 30, 100 * KIB, 1 << 30), None);
    assert_eq!((rows.len(), next), (200, None));
    assert_eq!(fault.load_log(), [200, 6, 12, 24, 48, 96, 11], "three rows fill the first load");
}

#[test]
fn a_failed_key_read_or_load_is_no_page() {
    for load in [false, true] {
        let (fault, exec) = faulted();
        let r = root('f');
        put(&exec, &format!("{r}/a"), "alice", &[("v", "x")]);
        if load {
            fault.fail_load();
        } else {
            fault.fail_page_keys();
        }
        let got = exec.ctx.query_objects_until(
            TokenPlane::Query,
            &format!("{r}/"),
            None,
            false,
            None,
            50,
            None,
            &bob(),
            10_000,
            20_000,
            None,
        );
        assert!(matches!(got, Err(PageTokenError::StoreUnavailable)), "load={load}");
        assert_eq!(fault.injected(), 1, "load={load}: the fault was met");
    }
}
