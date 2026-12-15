//! The bound on the children one `shape`/`shape-at` call examines (objects draft, "Object Data
//! Access"): at most 10,000 direct children in path order, counted before the readability check,
//! so the work is bounded whatever the principal may read. Each store lists children in byte order
//! (`Store::object_children`) and the cap applies above it, so every store returns the same children.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::store::{Attrs, FsStore, MemStore, Store};
use serde_json::json;

const BOUND: usize = 10_000;
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

fn child(i: usize) -> String {
    format!("p/c{i:06}")
}

fn seed(store: &Arc<dyn Store>, path: &str, owner: &str, policy: &str) {
    let mut attrs = Attrs::new();
    attrs.insert("$owner".into(), json!(owner));
    attrs.insert("$policy".into(), json!(policy));
    attrs.insert("v".into(), json!("x"));
    store.put_attrs(path, &attrs).expect("seed");
}

fn exec_over(store: Arc<dyn Store>) -> WasmtimeExecutor {
    WasmtimeExecutor::new(store).expect("executor")
}

/// 10,001 children readable by everyone: exactly the first 10,000 in byte order are listed.
#[test]
fn shape_examines_at_most_ten_thousand_children_in_path_order() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    seed(&store, "p", "alice", PUBLIC_READ);
    for i in 0..=BOUND {
        seed(&store, &child(i), "alice", PUBLIC_READ);
    }
    let e = exec_over(store);
    let children = e.ctx.object_shape_checked("p", &who("bob")).expect("shape").children;
    let expected: Vec<String> = (0..BOUND).map(child).collect();
    assert_eq!(children.len(), BOUND, "one call examines at most {BOUND} children");
    assert_eq!(children, expected, "the first {BOUND} in byte order, the last child absent");
    assert!(!children.contains(&child(BOUND)));
}

/// Mem and Fs list the same readable children in the same sorted order; children are seeded
/// out of order and every third one is unreadable to bob.
#[test]
fn shape_children_match_on_mem_and_filesystem_stores() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stores: Vec<Arc<dyn Store>> =
        vec![Arc::new(MemStore::new()), Arc::new(FsStore::open(dir.path()).expect("fs store"))];
    let mut lists = Vec::new();
    for store in stores {
        seed(&store, "p", "alice", PUBLIC_READ);
        for i in (0..50).rev() {
            seed(&store, &child(i), "alice", if i % 3 == 0 { OWNER_ONLY } else { PUBLIC_READ });
        }
        let e = exec_over(store);
        lists.push(e.ctx.object_shape_checked("p", &who("bob")).expect("shape").children);
    }
    let expected: Vec<String> = (0..50).filter(|i| i % 3 != 0).map(child).collect();
    assert_eq!(lists[0], expected, "Mem lists the readable children in path order");
    assert_eq!(lists[1], lists[0], "Fs agrees with Mem");
}

/// The bound counts children the principal cannot read, so it limits work and not readable hits:
/// 10,000 owner-only children that sort first hide a public child that sorts last.
#[test]
fn the_bound_counts_children_the_principal_cannot_read() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    seed(&store, "p", "alice", PUBLIC_READ);
    for i in 0..BOUND {
        seed(&store, &child(i), "alice", OWNER_ONLY);
    }
    let last = child(BOUND);
    seed(&store, &last, "alice", PUBLIC_READ);
    let e = exec_over(store);

    let bob = e.ctx.object_shape_checked("p", &who("bob")).expect("shape").children;
    assert!(
        bob.is_empty(),
        "bob reads none of the examined children, and the readable one lies past the bound: {bob:?}"
    );
    assert!(!bob.contains(&last));

    let alice = e.ctx.object_shape_checked("p", &who("alice")).expect("shape").children;
    assert_eq!(alice.len(), BOUND, "the owner reads every examined child");
    assert!(!alice.contains(&last), "the bound applies to the owner too");
}
