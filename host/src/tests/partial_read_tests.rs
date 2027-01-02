//! Listings, `shape` and queries over loads that name their members: the same answers as over whole records, and
//! a page that needs a value the store left out fails instead of answering without it. The store that leaves
//! members out on purpose is [`FaultStore`], which shows the callers' side on a memory store too.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::auth::Principal;
use crate::page_token::PageTokenError;
use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::request::RequestContext;
use crate::site_checks::Scope;
use crate::store::{Attrs, FsStore, MemStore, QueryObject, Store, Want};
use crate::tests::fault_store_tests::{FaultStore, Loaded};
use crate::tests::grants_tests::{backends, uniq};
use crate::tests::site_checks_support::{check_stored, host_on, spec, Log, Site};
use crate::wasm_exec::{VerbKind, WasmtimeExecutor};
use crate::HostBuilder;

type Page = Result<(Vec<QueryObject>, Option<String>), PageTokenError>;
type Listed = Result<(Vec<crate::store::ListedObject>, Option<String>), PageTokenError>;

fn who(name: &str) -> Principal {
    Principal { subject: (!name.is_empty()).then(|| name.to_string()), ..Default::default() }
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_string()).collect()
}

fn root() -> String {
    let u: String = uniq("pr").chars().filter(char::is_ascii_alphanumeric).collect();
    u.to_lowercase()
}

fn declared(name: &str, read: &[Subject], inherit: bool, default: Option<Value>) -> PropertyDef {
    PropertyDef {
        name: name.to_string(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        default,
        max_bytes: None,
        inherit,
        acl: PropAcl { read: read.to_vec(), write: vec![Subject::Owner] },
    }
}

/// `secret` and the defaulted `shade` are read by the owner and whoever `members` names; `colour` is inherited.
fn executor(store: Arc<dyn Store>, root: &str) -> WasmtimeExecutor {
    let mut exec = WasmtimeExecutor::new(store).expect("executor");
    exec.set_policy_inheritance(true);
    let named = [Subject::Owner, Subject::Prop("members".into())];
    let props = vec![
        declared("secret", &named, false, None),
        declared("shade", &named, true, Some(json!("grey"))),
        declared("colour", &[Subject::Public], true, None),
    ];
    for route in [format!("{root}:decl"), format!("{root}/{{id}}:decl"), format!("{root}/team/{{id}}:decl")] {
        let mut s = spec(VerbKind::Function);
        s.granted_data = true;
        s.data_properties = props.clone();
        exec.register_native_verb(&route, s, Arc::new(|_| Ok(Vec::new())));
    }
    exec
}

fn policy(read: &[&str]) -> Value {
    json!(json!({"read": read, "write": ["owner"], "delete": ["owner"]}).to_string())
}

/// One row per way a read rule can ask about a value, each with a `body` nobody's rule names.
fn seed(store: &Arc<dyn Store>, root: &str) {
    let by_readers = || ("$policy", policy(&["owner", "prop:readers"]));
    let mut rows: Vec<(&str, Vec<(&str, Value)>)> = vec![
        ("list", vec![by_readers(), ("readers", json!(["x", "bob"]))]),
        ("string", vec![by_readers(), ("readers", json!("bob"))]),
        ("other", vec![by_readers(), ("readers", json!(["eve"]))]),
        ("object", vec![by_readers(), ("readers", json!({"bob": 1}))]),
        ("nested", vec![by_readers(), ("readers", json!([["bob"]]))]),
        ("number", vec![by_readers(), ("readers", json!(5))]),
        ("missing", vec![by_readers()]),
        ("two", vec![("$policy", policy(&["prop:readers", "prop:writers"])), ("writers", json!(["bob"]))]),
        (
            "listed",
            vec![
                ("$policy", json!(json!({"read": ["owner"], "list": ["prop:readers"]}).to_string())),
                ("readers", json!(["bob"])),
            ],
        ),
        ("props", vec![("$policy", policy(&["public"])), ("secret", json!("s")), ("members", json!(["bob"]))]),
        ("stored", vec![("$policy", policy(&["public"])), ("shade", json!("red")), ("colour", json!("own"))]),
        ("unshared", vec![("$policy", policy(&["public"])), ("secret", json!("s"))]),
        ("number-policy", vec![("$policy", json!(7))]),
        ("broken-policy", vec![("$policy", json!("{"))]),
        ("number-owner", vec![("$owner", json!(5)), ("$policy", policy(&["public"]))]),
        (
            "team",
            vec![
                (
                    "$policy",
                    json!(json!({"inherit": true, "read": ["owner", "prop:team"], "write": ["owner"]}).to_string()),
                ),
                ("team", json!(["bob"])),
                ("colour", json!("teal")),
            ],
        ),
        ("team/own-list", vec![("team", json!(["eve"]))]),
        ("team/plain", vec![]),
    ];
    for (i, (name, members)) in rows.iter_mut().enumerate() {
        let mut attrs = Attrs::new();
        attrs.insert("$owner".into(), json!("alice"));
        // Descending in path order, so an order by title is not the path's.
        attrs.insert("title".into(), json!(format!("t{:02}", 99 - i)));
        attrs.insert("body".into(), json!([[i, 2], {"k": "v"}]));
        attrs.extend(members.drain(..).map(|(k, v)| (k.to_string(), v)));
        store.put_attrs(&format!("{root}/{name}"), &attrs).expect("seed");
    }
}

/// One verb query of the direct children and everything under them.
#[derive(Clone, Copy, Default)]
struct Q<'a> {
    order: Option<&'a str>,
    descending: bool,
    filter: Option<(&'a str, &'a str)>,
    limit: usize,
    select: Option<&'a [&'a str]>,
}

fn query(exec: &WasmtimeExecutor, root: &str, q: Q<'_>, token: Option<&str>, caller: &str) -> Page {
    let select = q.select.map(set);
    let limit = if q.limit == 0 { 100 } else { q.limit };
    let prefix = format!("{root}/");
    exec.ctx().query_selected(&prefix, q.order, q.descending, q.filter, limit, token, &who(caller), select.as_ref())
}

fn list(
    exec: &WasmtimeExecutor,
    root: &str,
    filter: Option<(&str, &str)>,
    mask: &[&str],
    limit: usize,
    token: Option<&str>,
    caller: &str,
) -> Listed {
    exec.ctx().list_page(&format!("{root}/"), filter, &set(mask), limit, token, &who(caller), None)
}

/// Every page of `call`, following the tokens to the end.
fn pages<T: std::fmt::Debug>(mut call: impl FnMut(Option<&str>) -> (Vec<T>, Option<String>)) -> Vec<Vec<T>> {
    let mut out = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let (rows, next) = call(token.as_deref());
        out.push(rows);
        assert!(out.len() < 40, "the tokens do not end");
        token = next;
        if token.is_none() {
            return out;
        }
    }
}

/// Every answer the three page readers give, by case, with the root taken out.
fn view(exec: &WasmtimeExecutor, root: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut add = |case: String, got: String| out.push((case, got.replace(root, "")));
    let selects: [Option<&[&str]>; 3] = [None, Some(&["title", "secret", "readers"]), Some(&[])];
    for caller in ["alice", "bob", "eve", ""] {
        for mask in [&[][..], &["title"], &["secret", "shade"], &["colour"], &["readers", "team", "members"]] {
            for filter in [None, Some(("colour", "teal")), Some(("title", "t83"))] {
                for limit in [100, 3] {
                    let got = pages(|token| {
                        let (rows, next) = list(exec, root, filter, mask, limit, token, caller).expect("a page");
                        (rows.into_iter().map(|r| (r.path, r.members, r.values)).collect(), next)
                    });
                    add(format!("list {caller:?} {mask:?} {filter:?} {limit}"), format!("{got:?}"));
                }
            }
        }
        for order in [None, Some("title"), Some("colour"), Some("secret")] {
            for descending in [false, true] {
                for select in selects {
                    let q = Q { order, descending, limit: 4, select, ..Q::default() };
                    let got = pages(|token| {
                        let (rows, next) = query(exec, root, q, token, caller).expect("a page");
                        let row = |r: QueryObject| (r.path, r.readable, r.order_value, r.order_rank);
                        (rows.into_iter().map(row).collect(), next)
                    });
                    add(format!("query {caller:?} {order:?} {descending} {select:?}"), format!("{got:?}"));
                }
            }
        }
        for at in [root.to_string(), format!("{root}/team")] {
            let shape = exec.ctx().object_shape_checked(&at, &who(caller)).expect("shape");
            let case = format!("shape {caller:?} {}", &at[root.len()..]);
            add(case, format!("{:?} {:?}", shape.properties, shape.children));
        }
    }
    out
}

fn assert_same(what: &str, got: &[(String, String)], want: &[(String, String)]) {
    assert_eq!(got.len(), want.len(), "{what}");
    let differing: Vec<_> = got.iter().zip(want).filter(|(g, w)| g != w).collect();
    if let Some((g, w)) = differing.first() {
        panic!("{what}: {} of {} differ, first {}\n got {}\nwant {}", differing.len(), want.len(), g.0, g.1, w.1);
    }
}

fn world(store: Arc<dyn Store>) -> (WasmtimeExecutor, String) {
    let r = root();
    seed(&store, &r);
    (executor(store, &r), r)
}

fn reference() -> Vec<(String, String)> {
    let (exec, r) = world(Arc::new(MemStore::new()));
    view(&exec, &r)
}

/// Guards the fixture: the answers the other tests compare are the ones its rows are there for.
#[test]
fn the_rows_admit_whom_they_are_there_for() {
    let (exec, r) = world(Arc::new(MemStore::new()));
    let listed = |caller: &str, mask: &[&str]| {
        let (rows, _) = list(&exec, &r, None, mask, 100, None, caller).expect("a page");
        rows.into_iter().map(|o| (o.path[r.len() + 1..].to_string(), o.members, o.values)).collect::<Vec<_>>()
    };
    let paths = |caller: &str| listed(caller, &[]).into_iter().map(|p| p.0).collect::<Vec<_>>();
    assert_eq!(
        paths("bob"),
        ["list", "listed", "props", "stored", "string", "team", "team/own-list", "team/plain", "two", "unshared"]
    );
    assert_eq!(paths("eve"), ["other", "props", "stored", "unshared"]);
    assert!(listed("bob", &[]).iter().any(|o| o.0 == "listed" && o.1.is_none()), "a path alone");
    let values = |caller: &str, path: &str| -> Attrs {
        let rows = listed(caller, &["secret", "shade", "colour"]);
        rows.into_iter().find(|o| o.0 == path).expect("listed").2
    };
    assert_eq!(values("bob", "props").get("secret"), Some(&json!("s")));
    assert_eq!(values("eve", "props").get("secret"), None);
    assert_eq!(values("bob", "team/plain").get("colour"), Some(&json!("teal")), "inherited");
    assert_eq!(values("bob", "stored").get("colour"), Some(&json!("own")), "a stored name is not inherited");
}

#[test]
fn every_store_gives_the_same_pages() {
    let want = reference();
    for b in backends() {
        let r = root();
        let _scratch = b.scratch(&r);
        seed(&b.store, &r);
        let exec = executor(b.store.clone(), &r);
        assert_same(b.name, &view(&exec, &r), &want);
    }
}

#[test]
fn leaving_out_every_member_not_asked_for_changes_no_page() {
    let want = reference();
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    fault.leave_out_unasked();
    let (exec, r) = world(fault.clone());
    assert_same("left out", &view(&exec, &r), &want);
    assert!(fault.left_out_count() > 0, "no load named its members, so nothing was left out");
}

/// What a row names, who it takes values from, what it withholds and how many members it counts are the same from a
/// record that holds no member's value.
#[test]
fn a_reduced_record_names_what_the_whole_one_names() {
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    fault.leave_out_unasked();
    let (exec, r) = world(fault.clone());
    // Stores a name its ancestor holds too, so it takes nothing from above.
    let own = Attrs::from([("$owner".to_string(), json!("alice")), ("colour".to_string(), json!("red"))]);
    fault.put_attrs(&format!("{r}/team/coloured"), &own).expect("seed");
    let mut paths = fault.list_objects().expect("paths");
    paths.retain(|p| p.starts_with(&r));
    paths.sort();
    let none = BTreeSet::new();
    let mut answers = Vec::new();
    for caller in ["alice", "bob", "eve", ""] {
        let principal = who(caller);
        let want = Want::Only { names: &none, subject: principal.subject.as_deref() };
        let whole = fault.load_rows(&paths, Want::All, usize::MAX, None).expect("whole").0;
        let reduced = fault.load_rows(&paths, want, usize::MAX, None).expect("reduced").0;
        assert_eq!((whole.len(), reduced.len()), (paths.len(), paths.len()));
        for (w, part) in whole.iter().zip(&reduced) {
            let from_whole = exec.ctx().names_of_row(w, Want::All, &principal);
            let from_part = exec.ctx().names_of_row(part, want, &principal);
            assert_eq!(from_part, from_whole, "{caller:?} {}", w.path);
            answers.extend(from_whole);
        }
    }
    assert!(fault.left_out_count() > 0, "no record was reduced");
    let team = format!("{r}/team\"");
    assert!(answers.iter().any(|a| a.contains(&team)), "no row took a value from a holder: {answers:#?}");
    assert!(answers.iter().any(|a| !a.contains("withheld []")), "no row withheld a name: {answers:#?}");
}

/// The paths a listing, a query and a `shape` report as read, for each caller, with the root taken out.
fn read_sets(exec: &WasmtimeExecutor, root: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for caller in ["alice", "bob", "eve", ""] {
        for Asking { what, call, .. } in askings(caller) {
            let request = Arc::new(RequestContext::new("GET", Vec::new()));
            crate::request::with_request(request.clone(), || call(exec, root));
            let read = request.read_paths().0.iter().map(|p| p.replace(root, "")).collect();
            out.push((format!("{what} {caller:?}"), read));
        }
    }
    out
}

#[test]
fn leaving_members_out_changes_no_read_set() {
    let (exec, r) = world(Arc::new(MemStore::new()));
    let want = read_sets(&exec, &r);
    assert!(want.iter().any(|(_, read)| read.iter().any(|p| p == "/team")), "no holder was read: {want:#?}");
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    fault.leave_out_unasked();
    let (exec, r) = world(fault.clone());
    assert_eq!(read_sets(&exec, &r), want);
    assert!(fault.left_out_count() > 0, "no record was reduced");
}

#[test]
fn a_selection_returns_the_selected_members_the_caller_may_read() {
    let dir = tempfile::tempdir().expect("dir");
    let stores: [Arc<dyn Store>; 2] =
        [Arc::new(MemStore::new()), Arc::new(FsStore::open(dir.path()).expect("open FsStore"))];
    let selects: [&[&str]; 3] = [&[], &["title"], &["body", "secret", "colour", "absent"]];
    for store in stores {
        let (exec, r) = world(store);
        // `title` is free to order by; `secret` is read per row, which places each row by itself.
        for (caller, order) in [("bob", None), ("bob", Some("title")), ("bob", Some("secret")), ("eve", Some("secret"))]
        {
            let q = Q { order, ..Q::default() };
            let all = query(&exec, &r, q, None, caller).expect("a page").0;
            assert!(!all.is_empty());
            for select in selects {
                let at = format!("{caller} {order:?} {select:?}");
                let got = query(&exec, &r, Q { select: Some(select), ..q }, None, caller).expect("a page").0;
                assert_eq!(got.len(), all.len(), "{at}: rows");
                for (g, w) in got.iter().zip(&all) {
                    let mut want = w.readable.clone();
                    want.retain(|k, _| select.contains(&k.as_str()));
                    assert_eq!((&g.path, &g.readable), (&w.path, &want), "{at}");
                    assert_eq!((&g.order_value, g.order_rank), (&w.order_value, w.order_rank), "{at}: {}", g.path);
                }
            }
        }
        // The filter still judges a member that is not selected.
        let q = Q { filter: Some(("colour", "own")), select: Some(&["title"]), ..Q::default() };
        let got = query(&exec, &r, q, None, "bob").expect("a page").0;
        let rows: Vec<(&str, Vec<&String>)> =
            got.iter().map(|o| (&o.path[r.len() + 1..], o.readable.keys().collect())).collect();
        assert_eq!(rows, [("stored", vec![&"title".to_string()])]);
    }
}

type Call = Box<dyn Fn(&WasmtimeExecutor, &str)>;

/// A call by `caller`, and the names its loads ask for; `None` is every member.
struct Asking {
    what: &'static str,
    call: Call,
    want: Option<&'static [&'static str]>,
}

fn askings(caller: &'static str) -> Vec<Asking> {
    let listing = |what, filter: Option<(&'static str, &'static str)>, mask: &'static [&'static str], want| Asking {
        what,
        call: Box::new(move |exec: &WasmtimeExecutor, r: &str| {
            list(exec, r, filter, mask, 100, None, caller).expect("a page");
        }),
        want: Some(want),
    };
    let selecting = |what, q: Q<'static>, want| Asking {
        what,
        call: Box::new(move |exec: &WasmtimeExecutor, r: &str| {
            query(exec, r, q, None, caller).expect("a page");
        }),
        want,
    };
    let shape = Asking {
        what: "shape",
        call: Box::new(move |exec, r| {
            exec.ctx().object_shape_checked(r, &who(caller)).expect("shape");
        }),
        want: Some(&[]),
    };
    let select = |order, select| Q { order, select, ..Q::default() };
    vec![
        listing("names alone", None, &[], &[]),
        listing("a mask", None, &["title"], &["title"]),
        listing("a mask and a filter", Some(("colour", "teal")), &["title"], &["colour", "title"]),
        shape,
        selecting("a query", select(None, None), None),
        selecting("a selection", select(None, Some(&["body"])), Some(&["body"])),
        selecting("a selection in order", select(Some("title"), Some(&["body"])), Some(&["body", "title"])),
        selecting("an empty selection", select(None, Some(&[])), Some(&[])),
    ]
}

#[test]
fn a_load_asks_for_and_builds_only_what_the_answer_uses() {
    let dir = tempfile::tempdir().expect("dir");
    let fault = FaultStore::new(Arc::new(FsStore::open(dir.path()).expect("open FsStore")));
    let (exec, r) = world(fault.clone());
    let mut wrong = Vec::new();
    for caller in ["bob", ""] {
        for Asking { what, call, want } in askings(caller) {
            fault.take_loads();
            call(&exec, &r);
            let loads = fault.take_loads();
            assert!(!loads.is_empty(), "{what}: no load was seen");
            let want = want.map(set);
            let subject = want.as_ref().and(who(caller).subject);
            for Loaded { names, subject: got_subject, built } in loads {
                if names != want {
                    wrong.push(format!("{what} {caller:?}: asked {names:?}, want {want:?}"));
                    break;
                }
                assert_eq!(got_subject, subject, "{what} {caller:?}: whose name is looked for");
                let Some(want) = &want else { continue };
                for (path, built) in built {
                    let extra: Vec<&String> = built.iter().filter(|b| !want.contains(*b)).collect();
                    assert!(extra.is_empty(), "{what}: built {extra:?} of {path}");
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn large_values_nobody_asked_for_take_no_further_load() {
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    let r = root();
    for i in 0..20 {
        let attrs = Attrs::from([
            ("$owner".to_string(), json!("alice")),
            ("$policy".to_string(), policy(&["public"])),
            ("title".to_string(), json!(format!("t{i}"))),
            ("body".to_string(), json!("b".repeat(1 << 20))),
        ]);
        fault.put_attrs(&format!("{r}/r{i:02}"), &attrs).expect("seed");
    }
    let exec = executor(fault.clone(), &r);
    for Asking { what, call, want } in askings("bob") {
        if want.is_none_or(|w| w.contains(&"body")) {
            continue;
        }
        let before = fault.load_log().len();
        call(&exec, &r);
        assert_eq!(fault.load_log()[before..], [20], "{what}: the paths of each load");
    }
}

#[test]
fn a_page_that_needs_a_left_out_value_fails() {
    type Read = fn(&WasmtimeExecutor, &str) -> Result<usize, PageTokenError>;
    fn listed(
        exec: &WasmtimeExecutor,
        r: &str,
        filter: Option<(&str, &str)>,
        mask: &[&str],
    ) -> Result<usize, PageTokenError> {
        list(exec, r, filter, mask, 100, None, "bob").map(|p| p.0.len())
    }
    fn selected(
        exec: &WasmtimeExecutor,
        r: &str,
        order: Option<&str>,
        select: &[&str],
    ) -> Result<usize, PageTokenError> {
        query(exec, r, Q { order, select: Some(select), ..Q::default() }, None, "bob").map(|p| p.0.len())
    }
    let cases: [(&str, &str, Read); 9] = [
        ("a masked value", "title", |e, r| listed(e, r, None, &["title"])),
        ("a filtered value", "title", |e, r| listed(e, r, Some(("title", "t83")), &[])),
        ("a list a rule also names", "readers", |e, r| listed(e, r, None, &["readers"])),
        ("a selected value", "title", |e, r| selected(e, r, None, &["title"])),
        ("the order value", "title", |e, r| selected(e, r, Some("title"), &["body"])),
        ("the order value of a row-judged order", "secret", |e, r| selected(e, r, Some("secret"), &[])),
        ("the owner of a listed row", "$owner", |e, r| listed(e, r, None, &[])),
        ("the policy of a listed row", "$policy", |e, r| listed(e, r, None, &[])),
        ("the policy of a selected row", "$policy", |e, r| selected(e, r, None, &["title"])),
    ];
    let mut wrong = Vec::new();
    for (what, name, read) in cases {
        let fault = FaultStore::new(Arc::new(MemStore::new()));
        let (exec, r) = world(fault.clone());
        assert!(read(&exec, &r).expect("the control") > 0, "{what}");
        fault.leave_out_asked(name);
        let before = fault.left_out_count();
        let got = read(&exec, &r);
        if fault.left_out_count() == before {
            wrong.push(format!("{what}: no load named {name}, so it was not left out"));
        } else if !matches!(got, Err(PageTokenError::StoreUnavailable)) {
            wrong.push(format!("{what}: answered {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_shape_that_needs_a_left_out_value_fails() {
    for name in ["$owner", "$policy"] {
        let fault = FaultStore::new(Arc::new(MemStore::new()));
        let (exec, r) = world(fault.clone());
        let shape = || exec.ctx().object_shape_checked(&r, &who("bob")).map(|s| s.children.len());
        assert!(shape().expect("the control") > 0);
        fault.leave_out_asked(name);
        let got = shape();
        assert!(fault.left_out_count() > 0, "{name} was not left out");
        assert!(matches!(got, Err(crate::wasm_exec::InvokeError::Unavailable(_))), "{name}: answered {got:?}");
    }
}

/// Three pets and a toy, on a store that leaves out every member not asked for; pets are judged.
fn judged_site(log: &Log) -> (Site, Arc<FaultStore>) {
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    fault.leave_out_unasked();
    let b = check_stored(HostBuilder::new(), Scope::under("pets"), log, |_| true);
    let site = host_on(b, fault.clone());
    for path in ["pets/ada", "pets/bel", "pets/cal", "toys/ball"] {
        let attrs = Attrs::from([
            ("$owner".to_string(), json!("alice")),
            ("$policy".to_string(), policy(&["public"])),
            ("name".to_string(), json!("n")),
            ("colour".to_string(), json!("red")),
        ]);
        fault.put_attrs(path, &attrs).expect("seed");
    }
    (site, fault)
}

#[test]
fn a_row_that_a_site_check_judges_is_loaded_whole() {
    let log = Log::default();
    let (site, fault) = judged_site(&log);
    let listing = |prefix: &str, filter: Option<(&str, &str)>, mask: &[&str]| {
        fault.take_loads();
        let page = site.exec.ctx().list_page(prefix, filter, &set(mask), 10, None, &who("bob"), None);
        (page.expect("a page").0, fault.take_loads())
    };
    type Judged<'a> = (Option<(&'a str, &'a str)>, &'a [&'a str]);
    let judged: [Judged; 2] = [(None, &["name"]), (Some(("name", "n")), &[])];
    for (filter, mask) in judged {
        let before = log.count();
        let (rows, loads) = listing("pets/", filter, mask);
        assert_eq!((rows.len(), log.count() - before), (3, 3), "{filter:?} {mask:?}: one call a row");
        assert!(log.all()[before..].iter().all(|s| s.holds("colour")), "the check saw a partial record");
        assert!(loads.iter().all(|l| l.names.is_none()), "{filter:?} {mask:?}: a judged batch named members");
    }
    // Unjudged rows are not loaded whole: neither another prefix, nor a listing that returns no value.
    let unjudged: [(&str, &[&str]); 2] = [("toys/", &["name"]), ("pets/", &[])];
    for (prefix, mask) in unjudged {
        let before = log.count();
        let (rows, loads) = listing(prefix, None, mask);
        assert!(!rows.is_empty() && log.count() == before, "{prefix} {mask:?}");
        assert!(loads.iter().all(|l| l.names.is_some()), "{prefix} {mask:?}: loaded whole");
    }
}
