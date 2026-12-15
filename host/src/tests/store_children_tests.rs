//! The parent-scoped children listing (`Store::object_children`) on every store: direct children only, in
//! byte order, resumable from any `after`, and costing the children rather than the store.
//!
//! The listing is defined only by byte order and "children greater than `after`", so a cursor carries no
//! store-specific meaning and the concatenated pages must be identical on every store.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::store::{Attrs, Store};
use crate::tests::grants_tests::backends;

/// A key outside every tag that the listing must ignore; the cleanup removes it by exact path.
const OUT_OF_TAG: &str = "/x";

static TAG: AtomicU64 = AtomicU64::new(0);

/// A tag unique per test and backend: the PostgreSQL leg shares one database across tests.
fn tag(prefix: &str) -> String {
    let n = TAG.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{prefix}{nanos:x}x{n}")
}

fn put(s: &dyn Store, path: &str) {
    let mut a = Attrs::new();
    a.insert("v".into(), serde_json::json!(1));
    s.put_attrs(path, &a).unwrap_or_else(|e| panic!("put {path:?}: {e}"));
}

/// Every key the listing must ignore sits beside the children: a grandchild, a sibling parent sharing the
/// tag as a prefix, a bare-tag neighbour and an over-cap path.
fn fixture(s: &dyn Store, t: &str) {
    // `a0` and `s0` are the exact keys a subtree skip seeks to; the 1,024-byte child is the cap's edge.
    for k in ["a", "a!", "a/x", "a0", "b", "s/y", "s0", "\u{10FFFF}"] {
        put(s, &format!("{t}/{k}"));
    }
    put(s, &format!("{t}x/a"));
    put(s, &format!("{t}0"));
    // The trailing-slash key is not a child; a store may refuse to hold it.
    let _ = s.put_attrs(&format!("{t}/"), &Attrs::new());
    put(s, &edge_child(t));
    // A NUL-bearing sibling and a bare `/x`: a missing guard on a store that takes them would list them.
    let _ = s.put_attrs(&format!("{t}\0/x"), &Attrs::new());
    let _ = s.put_attrs(OUT_OF_TAG, &Attrs::new());
    // 1,025 bytes: past the addressable cap, so never a child.
    let long = format!("{t}/{}", "z".repeat(1025 - t.len() - 1));
    assert_eq!(long.len(), 1025);
    let _ = s.put_attrs(&long, &Attrs::new());
}

/// A child of exactly 1,024 bytes, the longest addressable path.
fn edge_child(t: &str) -> String {
    let k = format!("{t}/y{}", "y".repeat(1024 - t.len() - 2));
    assert_eq!(k.len(), 1024);
    k
}

fn expected(t: &str) -> Vec<String> {
    let mut v: Vec<String> = ["a", "a!", "a0", "b", "s0"].iter().map(|k| format!("{t}/{k}")).collect();
    v.push(edge_child(t));
    v.push(format!("{t}/{}", '\u{10FFFF}'));
    v
}

/// Page through `parent` with `limit`, asserting the page and cursor contract; returns the children and
/// the page count.
fn drain(s: &dyn Store, parent: &str, after: Option<&str>, limit: usize) -> (Vec<String>, usize) {
    let mut out = Vec::new();
    let mut cursor = after.map(String::from);
    let mut pages = 0usize;
    loop {
        let (page, next) = s
            .object_children(parent, cursor.as_deref(), limit)
            .unwrap_or_else(|e| panic!("object_children({parent:?}, {cursor:?}, {limit}): {e}"));
        pages += 1;
        assert!(page.len() <= limit, "page of {} exceeds limit {limit}", page.len());
        out.extend(page);
        match next {
            None => return (out, pages),
            Some(n) => {
                assert!(
                    cursor.as_deref().is_none_or(|c| n.as_str() > c),
                    "the cursor {n:?} does not advance past {cursor:?}"
                );
                cursor = Some(n);
            }
        }
        assert!(pages < 10_000, "the listing never completes");
    }
}

#[test]
fn store_children_lists_direct_children_in_byte_order() {
    for b in backends() {
        let t = tag("sc1");
        let _clean = b.scratch_also(&t, &[OUT_OF_TAG]);
        fixture(&*b.store, &t);
        let (got, _) = drain(&*b.store, &t, None, 100);
        assert_eq!(
            got,
            expected(&t),
            "{}: direct children, byte order, grandchildren and over-cap keys excluded",
            b.name
        );
    }
}

#[test]
fn store_children_pages_without_loss_or_repeat() {
    for b in backends() {
        let t = tag("sc2");
        let _clean = b.scratch_also(&t, &[OUT_OF_TAG]);
        fixture(&*b.store, &t);
        // Children plus the two child segments that hold descendants (`a`, `s`), plus slack for the final page.
        let max_pages = expected(&t).len() + 2 + 2;
        for limit in [1, 2, 3] {
            let (got, pages) = drain(&*b.store, &t, None, limit);
            assert_eq!(got, expected(&t), "{}: limit {limit}", b.name);
            assert!(pages <= max_pages, "{}: limit {limit} took {pages} pages (max {max_pages})", b.name);
        }
    }
}

#[test]
fn store_children_honours_any_after() {
    for b in backends() {
        let t = tag("sc3");
        let _clean = b.scratch_also(&t, &[OUT_OF_TAG]);
        fixture(&*b.store, &t);
        let all = expected(&t);
        let k = |s: &str| format!("{t}/{s}");
        let cases: Vec<(Option<String>, Vec<String>)> = vec![
            (None, all.clone()),
            (Some(format!("{t}/")), all.clone()),
            (Some(t.clone()), all.clone()),
            (Some(k("a")), all[1..].to_vec()),
            // Inside a's subtree: `a!` sorts before `a/x`, so the remainder starts at `a0`.
            (Some(k("a/x")), all[2..].to_vec()),
            (Some(k("a0")), all[3..].to_vec()),
            (Some(k("s/y")), all[4..].to_vec()),
            (Some(edge_child(&t)), all[6..].to_vec()),
            (Some(k("zzz")), all[6..].to_vec()),
            (Some(k("\u{10FFFF}")), vec![]),
            // Above the parent's range: nothing lies past it.
            (Some(format!("{t}0")), vec![]),
            (Some(format!("{t}x/a")), vec![]),
        ];
        for (after, want) in cases {
            for limit in [1, 100] {
                let (got, _) = drain(&*b.store, &t, after.as_deref(), limit);
                assert_eq!(got, want, "{}: after {after:?}, limit {limit}", b.name);
            }
        }
        let nul_parent = format!("{t}\0");
        assert!(drain(&*b.store, &nul_parent, None, 10).0.is_empty(), "{}: a NUL in the parent lists nothing", b.name);
        let nul_after = format!("{t}/a\0");
        assert!(drain(&*b.store, &t, Some(&nul_after), 10).0.is_empty(), "{}: a NUL in after lists nothing", b.name);
        assert!(drain(&*b.store, "", None, 10).0.is_empty(), "{}: an empty parent lists nothing", b.name);
    }
}

#[test]
fn store_children_cost_is_children_not_store() {
    for b in backends() {
        if b.name == "postgres" {
            continue;
        }
        let t = tag("sc4");
        let mut batch: Vec<(String, Attrs)> = Vec::new();
        let attrs = || {
            let mut a = Attrs::new();
            a.insert("v".into(), serde_json::json!(1));
            a
        };
        // Fs rewrites its index file per key, so seeding it is quadratic: keep it small there. A whole-store
        // scan still takes far more steps than the bound at either size.
        let (outside, grand) = if b.name == "mem" { (50_000, 1_000) } else { (1_000, 100) };
        for i in 0..outside {
            batch.push((format!("{t}x/o{i:06}"), attrs()));
        }
        for i in 0..20 {
            batch.push((format!("{t}/c{i:02}"), attrs()));
        }
        for i in 0..grand {
            batch.push((format!("{t}/c05/g{i:04}"), attrs()));
        }
        for chunk in batch.chunks(5_000) {
            b.store.put_attrs_batch(chunk).expect("seed");
        }
        // Discard steps taken while seeding, then count only the listing.
        let _ = crate::store::children_steps_take();
        let (got, pages) = drain(&*b.store, &t, None, 7);
        let steps = crate::store::children_steps_take();
        assert_eq!(got.len(), 20, "{}: the twenty direct children", b.name);
        // One step per child, one per skipped child subtree (c05), one per page.
        let bound = 20 + 1 + pages;
        assert!(
            steps <= bound,
            "{}: {steps} steps for 20 children among {} keys (bound {bound})",
            b.name,
            outside + 20 + grand
        );
        assert!(steps > 0, "{}: the step counter never moved, so the bound proves nothing", b.name);
    }
}

/// A page ends at the step budget after skipping many child subtrees: it may be empty, still resumes
/// from just after the last skipped subtree, and the rest comes back whole.
/// The 1,030 subtrees and the `d1023` cursor derive from the page budget (`CHILDREN_PAGE_STEPS`, 1,024).
#[test]
fn store_children_page_budget_resumes_after_a_skipped_subtree() {
    for b in backends() {
        let t = tag("sc5");
        let _clean = b.scratch(&t);
        for i in 0..1030 {
            put(&*b.store, &format!("{t}/d{i:04}/x"));
        }
        put(&*b.store, &format!("{t}/zz"));
        let (got, _) = drain(&*b.store, &t, None, 100);
        assert_eq!(got, vec![format!("{t}/zz")], "{}: the child after 1,030 subtrees is not lost", b.name);
        // PostgreSQL has no step budget, so the page shape is pinned on the in-memory stores only.
        if b.name == "postgres" {
            continue;
        }
        let (page, next) = b.store.object_children(&t, None, 100).expect("first page");
        assert!(page.is_empty(), "{}: the budget ends the first page before any child", b.name);
        assert_eq!(
            next,
            Some(format!("{t}/d1023/")),
            "{}: the cursor lands right after the last skipped subtree",
            b.name
        );
    }
}
