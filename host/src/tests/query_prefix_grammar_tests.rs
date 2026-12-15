//! A verb's `query` prefix is empty or ends in `/`, as the object-listing prefix; any other prefix
//! answers a page with no rows and no cursor and reads no store, on the engine entry an uploaded verb
//! reaches (`ExecCtx::verb_query`) and on the native entry. Each cell loops [`backends`] and first
//! runs a control on the same store (the grammatical prefix finds the seeded rows and does read it),
//! so a rename or a seeding change breaks it loudly instead of passing on an empty store.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use serde_json::json;

use crate::auth::Principal;
use crate::store::{Attrs, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, uniq};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

fn tag() -> String {
    uniq("pg").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

/// `<root>/a`, `<root>/ab`, `<root>/b/c` and a sibling tree `<root>x/1` whose names a raw string
/// prefix of `<root>` would also match. All public-read, so a refusal is the prefix's, not an ACL's.
fn seed(store: &Arc<dyn Store>, root: &str) {
    let rows: Vec<(String, Attrs)> =
        [format!("{root}/a"), format!("{root}/ab"), format!("{root}/b/c"), format!("{root}x/1")]
            .into_iter()
            .map(|p| {
                let mut a = Attrs::new();
                a.insert("$owner".into(), json!("alice"));
                a.insert("$policy".into(), json!(r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#));
                a.insert("v".into(), json!("x"));
                (p, a)
            })
            .collect();
    store.put_attrs_batch(&rows).expect("seed");
}

/// Prefixes outside the grammar. The first two are well-formed paths without the trailing `/`; they
/// match seeded rows as a raw string prefix, so a host that does not apply the grammar returns rows.
/// The rest end in `/` but cannot begin any object path.
fn outside(root: &str) -> Vec<(&'static str, String)> {
    vec![
        ("no trailing slash", root.to_string()),
        ("object path without a trailing slash", format!("{root}/a")),
        ("leading slash", format!("/{root}/")),
        ("empty segment", format!("{root}//")),
        ("dot segment", format!("{root}/./")),
        ("dot-dot segment", format!("{root}/../")),
        ("reserved @ segment", format!("{root}/@x/")),
        ("U+0000", format!("{root}\0/")),
    ]
}

/// The engine entry an uploaded verb's `object.query` reaches: no rows, no cursor, for every
/// ungrammatical prefix, on every store.
#[test]
fn query_prefix_grammar_verb_entry_returns_an_empty_page() {
    for b in backends() {
        let root = format!("qp{}", tag());
        seed(&b.store, &root);
        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");

        let (rows, cur) =
            exec.ctx().verb_query(&format!("{root}/"), None, false, None, 50, None, &alice(), None).expect("control");
        assert_eq!(rows.len(), 3, "[{}] control: {root}/ lists a, ab and b/c, not the sibling tree", b.name);
        assert!(cur.is_none(), "[{}] control: one page", b.name);
        // A page smaller than the tree still pages with a cursor, so the empty answers below are not
        // simply "this query never paginates".
        let (rows, cur) =
            exec.ctx().verb_query(&format!("{root}/"), None, false, None, 1, None, &alice(), None).expect("control");
        assert_eq!((rows.len(), cur.is_some()), (1, true), "[{}] control: a one-row page has a cursor", b.name);

        for (what, prefix) in outside(&root) {
            for limit in [0u32, 1, 50] {
                let (rows, cur) = exec
                    .ctx()
                    .verb_query(&prefix, None, false, None, limit, None, &alice(), None)
                    .unwrap_or_else(|e| panic!("[{}] {what}: the page must be empty, not an error: {e:?}", b.name));
                let got: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
                assert!(
                    got.is_empty(),
                    "[{}] {what} (limit {limit}): no rows for a prefix outside the grammar, got {got:?}",
                    b.name
                );
                assert!(
                    cur.is_none(),
                    "[{}] {what} (limit {limit}): no cursor for a prefix outside the grammar",
                    b.name
                );
            }
        }
    }
}

/// The same refusal with an order and a predicate named: they do not rescue the prefix.
#[test]
fn query_prefix_grammar_holds_with_order_and_predicate() {
    for b in backends() {
        let root = format!("qp{}", tag());
        seed(&b.store, &root);
        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let ctrl = exec
            .ctx()
            .verb_query(&format!("{root}/"), Some("v"), true, Some(("v", "x")), 50, None, &alice(), None)
            .expect("control");
        assert_eq!(ctrl.0.len(), 3, "[{}] control", b.name);
        let (rows, cur) =
            exec.ctx().verb_query(&root, Some("v"), true, Some(("v", "x")), 50, None, &alice(), None).expect("page");
        assert!(
            rows.is_empty() && cur.is_none(),
            "[{}] order + predicate over '{root}': {} rows, cursor {}",
            b.name,
            rows.len(),
            cur.is_some()
        );
    }
}

/// The empty prefix and a prefix ending in `/` keep working (pins).
#[test]
fn query_prefix_grammar_keeps_the_empty_prefix_and_the_slash_prefix() {
    for b in backends() {
        let root = format!("qp{}", tag());
        seed(&b.store, &root);
        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let (all, _) = exec.ctx().verb_query("", None, false, None, 1000, None, &alice(), None).expect("empty prefix");
        assert!(!all.is_empty(), "[{}] the empty prefix lists the whole tree", b.name);
        let (sub, _) = exec
            .ctx()
            .verb_query(&format!("{root}/b/"), None, false, None, 50, None, &alice(), None)
            .expect("nested prefix");
        let got: Vec<&str> = sub.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(got, vec![format!("{root}/b/c")], "[{}] a nested prefix ending in /", b.name);
    }
}

/// A prefix outside the grammar reads nothing: no store query and no record read, where the control
/// on the same executor does both.
#[test]
fn query_prefix_grammar_reads_no_store() {
    for b in backends() {
        let root = format!("qp{}", tag());
        seed(&b.store, &root);
        let fault = FaultStore::new(b.store.clone());
        let exec = WasmtimeExecutor::new(fault.clone()).expect("executor");

        let q0 = fault.query_calls();
        let ctrl =
            exec.ctx().verb_query(&format!("{root}/"), None, false, None, 50, None, &alice(), None).expect("control");
        assert_eq!(ctrl.0.len(), 3, "[{}] control", b.name);
        assert!(
            fault.query_calls() > q0,
            "[{}] control: the grammatical prefix queries the store (the spy sees reads)",
            b.name
        );

        let (q1, g1) = (fault.query_calls(), fault.get_attrs_log().len());
        for (what, prefix) in outside(&root) {
            let _ = exec.ctx().verb_query(&prefix, None, false, None, 50, None, &alice(), None);
            assert_eq!(
                fault.query_calls(),
                q1,
                "[{}] {what}: a store query ran for a prefix outside the grammar",
                b.name
            );
            assert_eq!(
                fault.get_attrs_log().len(),
                g1,
                "[{}] {what}: a record was read for a prefix outside the grammar",
                b.name
            );
        }
    }
}

/// One command per line: `q <prefix>`; the answer is `OK:<paths>:<cursor?>` or `ERR:<code>:<message>`.
fn query_handler() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let prefix = input.strip_prefix("q ").unwrap_or("");
        let line = match ctx.query(prefix, None, false, None, 50, None) {
            Ok((objs, next)) => {
                format!("OK:{}:{}", objs.iter().map(|o| o.path.clone()).collect::<Vec<_>>().join(","), next.is_some())
            }
            Err(InvocationError { code, message }) => format!("ERR:{code}:{message}"),
        };
        Ok(line.into_bytes())
    })
}

/// The native entry (`NativeCtx::query`) applies the same grammar and reads nothing for a prefix
/// outside it.
#[test]
fn query_prefix_grammar_native_entry_returns_an_empty_page_and_reads_nothing() {
    for b in backends() {
        let root = format!("qp{}", tag());
        seed(&b.store, &root);
        let fault = FaultStore::new(b.store.clone());
        let exec = WasmtimeExecutor::new(fault.clone()).expect("executor");
        let mut s = NativeVerbSpec::new(VerbKind::Function, crate::policy::Policy::default_for("alice"));
        s.granted_data = true;
        exec.register_native_verb(&format!("{root}/{{id}}:find"), s, query_handler());
        let run = |prefix: &str| -> String {
            let out = exec
                .invoke(
                    &format!("{root}/a:find"),
                    Some(VerbKind::Function),
                    &alice(),
                    format!("q {prefix}").into_bytes(),
                )
                .unwrap_or_else(|e| panic!("[{}] invoke failed: {e:?}", b.name));
            String::from_utf8_lossy(&out).to_string()
        };

        let q0 = fault.query_calls();
        let ctrl = run(&format!("{root}/"));
        assert!(
            ctrl.starts_with("OK:") && ctrl.contains(&format!("{root}/ab")) && ctrl.contains(&format!("{root}/b/c")),
            "[{}] control: {ctrl}",
            b.name
        );
        assert!(fault.query_calls() > q0, "[{}] control: the grammatical prefix queries the store", b.name);

        let (q1, g1) = (fault.query_calls(), fault.get_attrs_log().len());
        for (what, prefix) in outside(&root) {
            assert_eq!(run(&prefix), "OK::false", "[{}] native {what}: an empty page, no cursor", b.name);
            assert_eq!(fault.query_calls(), q1, "[{}] native {what}: a store query ran", b.name);
            // The invocation itself reads its bound object; any other record read is the query's.
            let bound = format!("{root}/a");
            let extra: Vec<String> = fault.get_attrs_log().into_iter().skip(g1).filter(|p| *p != bound).collect();
            assert!(extra.is_empty(), "[{}] native {what}: records were read: {extra:?}", b.name);
        }
        // The empty prefix still lists.
        assert!(
            run("").starts_with("OK:") && run("").contains(&format!("{root}/a")),
            "[{}] the empty prefix keeps working",
            b.name
        );
    }
}
