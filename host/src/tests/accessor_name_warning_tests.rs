//! Every deploy of a verb under an accessor name (get, list, create, update, set, delete) says, while accessor
//! dispatch is on, that the name takes over the matching data-plane request: a `warnings` entry and a
//! `Restact-Warning` member `accessor-name;verb=<name>`. The entry says the name is an accessor, which method
//! and path it serves, and that it is not a read or write boundary (the object's `$policy` is). The
//! read-boundary advisory of a narrow `get`/`list` stays, as its own member.
//!
//! Both executor backends: in-process and process isolation.

use std::sync::Arc;

use axum::http::StatusCode;

use crate::store::Store;
use crate::tests::grants_tests::backends;
use crate::tests::large_source_warning_tests::{Resp, World, JS};

const NAMES: [&str; 6] = ["get", "list", "create", "update", "set", "delete"];

/// The kind the host requires of each accessor name.
fn kind(name: &str) -> &'static str {
    if matches!(name, "get" | "list") {
        "function"
    } else {
        "action"
    }
}

/// The request methods an accessor name serves; one of them appears in the warning.
fn methods(name: &str) -> &'static [&'static str] {
    match name {
        "get" | "list" => &["GET"],
        "create" => &["POST"],
        "update" | "set" => &["PUT", "PATCH"],
        _ => &["DELETE"],
    }
}

const SRC: &str = "function invoke(i){return 'w';}\n";

fn name_members(r: &Resp) -> Vec<String> {
    r.header_members().into_iter().filter(|m| m.starts_with("accessor-name")).collect()
}

/// The accessor-name entries of the body: the ones that call the verb an accessor.
fn name_entries(r: &Resp) -> Vec<String> {
    r.warnings().into_iter().filter(|w| w.contains("accessor")).collect()
}

fn assert_warned(r: &Resp, object: &str, name: &str, ctx: &str) {
    assert_eq!(r.status, StatusCode::CREATED, "[{ctx}] {name}: {}", r.text());
    let entries = name_entries(r);
    assert_eq!(entries.len(), 1, "[{ctx}] {name}: exactly one accessor entry in warnings: {}", r.text());
    let e = &entries[0];
    assert!(e.contains(name), "[{ctx}] the entry names the verb {name}: {e}");
    assert!(e.contains(object), "[{ctx}] the entry names the path it serves: {e}");
    assert!(methods(name).iter().any(|m| e.contains(m)), "[{ctx}] the entry names the method {:?}: {e}", methods(name));
    assert!(e.contains("$policy"), "[{ctx}] the entry says the object's $policy is the boundary: {e}");
    let m = name_members(r);
    assert_eq!(m.len(), 1, "[{ctx}] {name}: exactly one accessor-name member in Restact-Warning: {:?}", r.headers);
    assert!(m[0].contains(&format!("verb={name}")), "[{ctx}] the member names the verb: {}", m[0]);
}

fn assert_unwarned(r: &Resp, name: &str, ctx: &str) {
    assert_eq!(r.status, StatusCode::CREATED, "[{ctx}] {name}: {}", r.text());
    assert!(name_entries(r).is_empty(), "[{ctx}] {name}: no accessor entry expected: {}", r.text());
    assert!(name_members(r).is_empty(), "[{ctx}] {name}: no accessor-name member expected: {:?}", r.headers);
}

async fn for_each_backend(auth: bool, dispatch: bool, f: impl AsyncFn(World, &str)) {
    for b in backends() {
        let Some(w) = World::new(b.store.clone(), None, JS, auth, dispatch) else { return };
        f(w, &format!("in-process/{}", b.name)).await;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let Some(w) = World::new(store, Some(dir.path()), JS, auth, dispatch) else { return };
    f(w, "process/fs").await;
}

#[tokio::test]
async fn a_deploy_under_each_accessor_name_warns_and_a_replacement_does_too() {
    for_each_backend(true, true, async |w, ctx| {
        for name in NAMES {
            // exec=public: the read-boundary advisory of a narrow get/list stays out of this cell.
            let route = format!("notes/{{id}}:{name}");
            let first = w.deploy(&route, kind(name), JS, SRC, "exec=public", Some("alice")).await;
            assert_warned(&first, "notes", name, ctx);
            let again = w.deploy(&route, kind(name), JS, SRC, "exec=public", Some("alice")).await;
            assert_warned(&again, "notes", name, &format!("{ctx} replace"));
        }
    })
    .await;
}

#[tokio::test]
async fn an_ordinary_verb_name_carries_no_accessor_warning() {
    for_each_backend(true, true, async |w, ctx| {
        let r = w.deploy("notes/{id}:summarize", "function", JS, SRC, "exec=public", Some("alice")).await;
        assert_unwarned(&r, "summarize", ctx);
    })
    .await;
}

#[tokio::test]
async fn with_accessor_dispatch_off_no_name_warns() {
    for_each_backend(true, false, async |w, ctx| {
        for name in NAMES {
            let r = w.deploy(&format!("notes/{{id}}:{name}"), kind(name), JS, SRC, "exec=public", Some("alice")).await;
            assert_unwarned(&r, name, &format!("{ctx} dispatch off"));
        }
    })
    .await;
}

#[tokio::test]
async fn a_get_narrower_than_its_object_read_carries_both_warnings() {
    for_each_backend(true, true, async |w, ctx| {
        // No exec=: a born-private get over a default (public) instance read. The route is this test's own: a
        // redeploy would keep the stored exec= of another test's verb.
        let r = w.deploy("narrowget/{id}:get", "function", JS, SRC, "", Some("alice")).await;
        assert_warned(&r, "narrowget", "get", ctx);
        // The read-boundary member comes first, the name member after it.
        assert_eq!(
            r.header_members(),
            ["accessor-read-boundary;verb=get;target=instance", "accessor-name;verb=get"],
            "[{ctx}] both members, in that order: {:?}",
            r.headers
        );
    })
    .await;
}
