//! Uploading code or a binary value again repairs damaged stored bytes. The bytes are damaged in the
//! filesystem store itself, so a repair is visible; the in-memory store checks no content address.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::store::{sha256_hex, BlobPin, BlobRead, FsStore, MemStore, Store};
use crate::tests::blob_read_tests::CountingStore;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::token;
use crate::tests::multi_node_mem_tests::{comp, node, pair_on, row_json, send_full, stored_row, Node};
use crate::wasm_exec::WasmtimeExecutor;

#[derive(Clone, Copy, Debug)]
enum Tier {
    Wasm,
    Js,
    Py,
}

impl Tier {
    fn media(self) -> &'static str {
        match self {
            Tier::Wasm => "application/wasm",
            Tier::Js => "text/javascript",
            Tier::Py => "text/x-python",
        }
    }

    fn code(self) -> Vec<u8> {
        match self {
            Tier::Wasm => comp(1),
            Tier::Js => b"function invoke(i){ return 'ran'; }".to_vec(),
            Tier::Py => b"def invoke(i):\n    return 'ran'\n".to_vec(),
        }
    }

    /// The runner to register, `Some(None)` for a tier that needs none, `None` to skip.
    fn runner(self) -> Option<Option<String>> {
        match self {
            Tier::Wasm => Some(None),
            Tier::Js => crate::tests::failure_detail_tests::js_runner().map(Some),
            Tier::Py => crate::tests::http_verb_py_tests::py_runner().map(Some),
        }
    }

    fn register(self, n: &Node, runner: &Option<String>) {
        match (self, runner) {
            (Tier::Js, Some(p)) => crate::bootstrap::bootstrap_js_runner(&n.st, p),
            (Tier::Py, Some(p)) => crate::bootstrap::bootstrap_py_runner(&n.st, p),
            _ => {}
        }
    }
}

/// Where the repair is sent: the node that deployed, one started after the damage, or a second node of a
/// spanning store that never loaded the verb.
#[derive(Clone, Copy, Debug)]
enum Via {
    Running,
    Restarted,
    Peer,
}

#[derive(Clone, Copy, Debug)]
enum Write {
    Post,
    PutCode,
}

impl Write {
    fn status(self) -> StatusCode {
        match self {
            Write::Post => StatusCode::CREATED,
            Write::PutCode => StatusCode::NO_CONTENT,
        }
    }

    fn send(self, n: &Node, who: &str, route: &str, tier: Tier) -> (StatusCode, String) {
        let (method, uri) = match self {
            Write::Post => {
                let lang = match tier {
                    Tier::Wasm => String::new(),
                    _ => format!("&lang={}", tier.media()),
                };
                ("POST", format!("/act/modules?verb={route}&kind=action&wall_ms=30000{lang}"))
            }
            Write::PutCode => ("PUT", format!("/act/{route}/code")),
        };
        let (s, _, body) = send_full(&n.st, who, method, &uri, Some(tier.media()), &[], tier.code());
        (s, body)
    }
}

pub(crate) fn store_at(dir: &Path) -> Arc<dyn Store> {
    Arc::new(FsStore::open(dir).expect("store"))
}

fn lone_node(store: &Arc<dyn Store>) -> Node {
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    node(store, &coord)
}

pub(crate) fn blob_file(dir: &Path, sha: &str) -> PathBuf {
    dir.join("blobs").join(format!("{sha}.wasm"))
}

/// How the stored file is damaged: fewer, as many or more bytes than the upload, or a link to another file.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Shape {
    Short,
    SameLength,
    Longer,
    Link,
}

pub(crate) const SHAPES: [Shape; 4] = [Shape::Short, Shape::SameLength, Shape::Longer, Shape::Link];

const LINK_TARGET: &[u8] = b"not a blob";

/// Damage the stored file; the store must then refuse it.
pub(crate) fn damage(dir: &Path, store: &Arc<dyn Store>, sha: &str, shape: Shape) {
    let path = blob_file(dir, sha);
    match shape {
        Shape::Short => std::fs::write(&path, b"damaged").expect("damage the blob"),
        Shape::SameLength => {
            let mut bytes = std::fs::read(&path).expect("read the blob");
            bytes[0] ^= 1;
            std::fs::write(&path, bytes).expect("damage the blob");
        }
        Shape::Longer => {
            let mut bytes = std::fs::read(&path).expect("read the blob");
            bytes.extend_from_slice(b"trailing");
            std::fs::write(&path, bytes).expect("damage the blob");
        }
        Shape::Link => {
            let target = dir.join("link-target");
            std::fs::write(&target, LINK_TARGET).expect("write the link's target");
            std::fs::remove_file(&path).expect("remove the blob");
            std::os::unix::fs::symlink(&target, &path).expect("plant the link");
        }
    }
    assert!(store.get_blob_bounded(sha, 1 << 30).is_err(), "setup: the store still accepts the damaged {shape:?} file");
}

/// The repair replaced a planted link with a file and wrote nothing through it.
#[track_caller]
pub(crate) fn assert_replaced(dir: &Path, sha: &str, shape: Shape, label: &str) {
    let meta = std::fs::symlink_metadata(blob_file(dir, sha)).expect("stat the blob");
    assert!(meta.is_file(), "{label}: the blob name is not a regular file");
    if matches!(shape, Shape::Link) {
        assert_eq!(std::fs::read(dir.join("link-target")).expect("target"), LINK_TARGET, "{label}: target written");
    }
}

#[track_caller]
pub(crate) fn assert_stored(store: &Arc<dyn Store>, sha: &str, want: &[u8], label: &str) {
    match store.get_blob_bounded(sha, 1 << 30) {
        Ok(BlobRead::Found(b)) => assert!(b == want, "{label}: the store holds other bytes"),
        other => panic!(
            "{label}: the stored code is still not readable: {}",
            other.map(|_| "not found".to_string()).unwrap_or_else(|e| e.to_string())
        ),
    }
}

/// A fresh executor on the same store runs the verb.
fn assert_runs(store: &Arc<dyn Store>, tier: Tier, runner: &Option<String>, route: &str, label: &str) {
    let fresh = lone_node(store);
    tier.register(&fresh, runner);
    let (s, _, body) = send_full(&fresh.st, "alice", "POST", &format!("/act/{route}"), None, &[], Vec::new());
    assert_eq!(s, StatusCode::OK, "{label}: the verb does not run after the repair: {body}");
}

/// alice deploys on a node, the stored code is damaged, and the node the next write goes to is returned.
struct Damaged {
    dir: tempfile::TempDir,
    store: Arc<dyn Store>,
    node: Node,
    sha: String,
}

fn damaged(tier: Tier, runner: &Option<String>, via: Via, route: &str, shape: Shape) -> Damaged {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_at(dir.path());
    let (a, peer) = match via {
        Via::Peer => {
            let (a, b) = pair_on(store.clone(), store.clone());
            (a, Some(b))
        }
        _ => (lone_node(&store), None),
    };
    tier.register(&a, runner);
    let (s, body) = Write::Post.send(&a, "alice", route, tier);
    assert_eq!(s, StatusCode::CREATED, "setup deploy: {body}");
    let row = stored_row(&a, route).expect("stored");
    let sha = row.source_sha256.unwrap_or(row.sha256);
    assert_eq!(sha, sha256_hex(&tier.code()), "setup: the upload is what is stored");
    damage(dir.path(), &store, &sha, shape);
    let node = match via {
        Via::Running => a,
        Via::Peer => peer.expect("peer"),
        Via::Restarted => {
            let n = lone_node(&store);
            tier.register(&n, runner);
            n
        }
    };
    if matches!(via, Via::Peer) {
        tier.register(&node, runner);
    }
    Damaged { dir, store, node, sha }
}

fn same_bytes_repair(tier: Tier, write: Write) {
    let Some(runner) = tier.runner() else { return };
    let mut failed = Vec::new();
    for (via, shape) in [Via::Running, Via::Restarted, Via::Peer].into_iter().flat_map(|v| SHAPES.map(|s| (v, s))) {
        let route = "br1:go";
        let label = format!("{tier:?} {write:?} {via:?} {shape:?}");
        let cell = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let d = damaged(tier, &runner, via, route, shape);
            let (s, body) = write.send(&d.node, "alice", route, tier);
            assert_eq!(s, write.status(), "{label}: {body}");
            assert_replaced(d.dir.path(), &d.sha, shape, &label);
            assert_stored(&d.store, &d.sha, &tier.code(), &label);
            assert_runs(&d.store, tier, &runner, route, &label);
        }));
        if cell.is_err() {
            failed.push(label);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

fn a_redeploy_of_the_same_component_repairs_it() {
    same_bytes_repair(Tier::Wasm, Write::Post);
}

fn a_code_put_of_the_same_component_repairs_it() {
    same_bytes_repair(Tier::Wasm, Write::PutCode);
}

fn a_redeploy_of_the_same_javascript_repairs_it() {
    same_bytes_repair(Tier::Js, Write::Post);
}

fn a_redeploy_of_the_same_python_repairs_it() {
    same_bytes_repair(Tier::Py, Write::Post);
}

#[test]
fn blob_repair_same_bytes_cases() {
    crate::tests::test_support::run_cases!(
        a_redeploy_of_the_same_component_repairs_it,
        a_code_put_of_the_same_component_repairs_it,
        a_redeploy_of_the_same_javascript_repairs_it,
        a_redeploy_of_the_same_python_repairs_it,
    );
}

/// An upload over sound bytes rewrites nothing: same file, same modification time.
fn the_same_bytes_over_sound_code_leave_the_file_alone() {
    use std::os::unix::fs::MetadataExt;
    for tier in [Tier::Wasm, Tier::Js, Tier::Py] {
        let Some(runner) = tier.runner() else { continue };
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_at(dir.path());
        let n = lone_node(&store);
        tier.register(&n, &runner);
        let route = "br2:go";
        assert_eq!(Write::Post.send(&n, "alice", route, tier).0, StatusCode::CREATED);
        let path = blob_file(dir.path(), &sha256_hex(&tier.code()));
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        std::fs::File::options().write(true).open(&path).expect("open").set_modified(old).expect("set mtime");
        let ino = std::fs::metadata(&path).expect("stat").ino();
        for write in [Write::Post, Write::PutCode] {
            let (s, body) = write.send(&n, "alice", route, tier);
            assert_eq!(s, write.status(), "{tier:?} {write:?}: {body}");
            let now = std::fs::metadata(&path).expect("stat");
            assert_eq!(now.ino(), ino, "{tier:?} {write:?}: the sound file was replaced");
            assert_eq!(now.modified().expect("mtime"), old, "{tier:?} {write:?}: the sound file was rewritten");
        }
    }
}

/// A caller who may not write the verb gets no repair out of it.
fn a_caller_who_may_not_write_repairs_nothing() {
    for via in [Via::Running, Via::Restarted, Via::Peer] {
        for write in [Write::Post, Write::PutCode] {
            let route = "br3:go";
            let d = damaged(Tier::Wasm, &None, via, route, Shape::Short);
            // A node that cannot read the row's code and never loaded it answers 503 before the write gate.
            let want = match via {
                Via::Peer => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::FORBIDDEN,
            };
            let label = format!("{write:?} {via:?}");
            for attempt in ["first", "second"] {
                let (s, body) = write.send(&d.node, "bob", route, Tier::Wasm);
                assert_eq!(s, want, "{label} {attempt}: {body}");
                let bytes = std::fs::read(blob_file(d.dir.path(), &d.sha)).expect("read");
                assert_eq!(bytes, b"damaged", "{label} {attempt}: a refused caller changed the stored bytes");
                assert_eq!(stored_row(&d.node, route).expect("stored").owner, "alice", "{label} {attempt}");
            }
            // The same request by the owner is accepted.
            let (s, body) = write.send(&d.node, "alice", route, Tier::Wasm);
            assert_eq!(s, write.status(), "{label} owner control: {body}");
        }
    }
}

/// A policy write authors no code, so it reads the stored code once, to rebuild the verb, and no more.
fn a_policy_write_over_sound_code_reads_it_once() {
    for tier in [Tier::Wasm, Tier::Js] {
        let Some(runner) = tier.runner() else { continue };
        let counting = CountingStore::new(Arc::new(MemStore::new()));
        let store: Arc<dyn Store> = counting.clone();
        let n = lone_node(&store);
        tier.register(&n, &runner);
        let route = "br4:go";
        assert_eq!(Write::Post.send(&n, "alice", route, tier).0, StatusCode::CREATED);
        counting.reset();
        let uri = format!("/act/{route}/policy");
        let body = br#"{"execute":"public"}"#.to_vec();
        let (s, _, body) = send_full(&n.st, "alice", "PUT", &uri, Some("application/json"), &[], body);
        assert_eq!(s, StatusCode::NO_CONTENT, "{tier:?}: {body}");
        assert_eq!(counting.reads_of(&sha256_hex(&tier.code())), 1, "{tier:?}: reads of the stored code");
    }
}

/// A small component the host accepts as a runner, so no built runner is needed.
fn fixture_runner() -> Vec<u8> {
    comp(7)
}

fn register_fixture(store: &Arc<dyn Store>) {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.register_script_runtime("text/javascript", &fixture_runner()).expect("the fixture registers");
}

/// No redeploy rewrites the shared runner, so registering it again replaces its damaged bytes.
fn registering_a_runner_replaces_its_damaged_bytes() {
    for shape in SHAPES {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_at(dir.path());
        register_fixture(&store);
        let sha = sha256_hex(&fixture_runner());
        damage(dir.path(), &store, &sha, shape);
        register_fixture(&store);
        assert_stored(&store, &sha, &fixture_runner(), &format!("runner {shape:?}"));
        assert_replaced(dir.path(), &sha, shape, &format!("runner {shape:?}"));
    }
}

/// A start loads the verbs, then registers the runners: a script verb whose runner's stored copy was lost runs
/// after one start, with no other reload.
fn one_start_brings_back_the_verbs_of_a_lost_runner() {
    for tier in [Tier::Js, Tier::Py] {
        let Some(runner) = tier.runner() else { continue };
        for shape in [None, Some(Shape::Short)] {
            let label = format!("{tier:?} runner {shape:?}");
            let dir = tempfile::tempdir().expect("tempdir");
            let store = store_at(dir.path());
            let route = "rs1/main:run";
            {
                let a = lone_node(&store);
                tier.register(&a, &runner);
                let (s, body) = Write::Post.send(&a, "alice", route, tier);
                assert_eq!(s, StatusCode::CREATED, "{label}: setup deploy: {body}");
                let sha = stored_row(&a, route).expect("stored").sha256;
                match shape {
                    Some(shape) => damage(dir.path(), &store, &sha, shape),
                    None => std::fs::remove_file(blob_file(dir.path(), &sha)).expect("remove the runner"),
                }
            }
            let n = lone_node(&store);
            let call = || send_full(&n.st, "alice", "POST", &format!("/act/{route}"), None, &[], Vec::new());
            let (s, _, body) = call();
            assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{label}: control, before the runner registers: {body}");
            tier.register(&n, &runner);
            let (s, _, body) = call();
            assert_eq!(s, StatusCode::OK, "{label}: the verb does not run after one start: {body}");
        }
    }
}

fn registering_a_sound_runner_leaves_its_file_alone() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_at(dir.path());
    register_fixture(&store);
    let path = blob_file(dir.path(), &sha256_hex(&fixture_runner()));
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    std::fs::File::options().write(true).open(&path).expect("open").set_modified(old).expect("set mtime");
    let ino = std::fs::metadata(&path).expect("stat").ino();
    register_fixture(&store);
    let now = std::fs::metadata(&path).expect("stat");
    assert_eq!(now.ino(), ino, "the sound runner file was replaced");
    assert_eq!(now.modified().expect("mtime"), old, "the sound runner file was rewritten");
}

#[test]
fn blob_repair_guard_cases() {
    crate::tests::test_support::run_cases!(
        the_same_bytes_over_sound_code_leave_the_file_alone,
        a_caller_who_may_not_write_repairs_nothing,
        a_policy_write_over_sound_code_reads_it_once,
    );
}

#[test]
fn blob_repair_runner_cases() {
    crate::tests::test_support::run_cases!(
        registering_a_runner_replaces_its_damaged_bytes,
        one_start_brings_back_the_verbs_of_a_lost_runner,
        registering_a_sound_runner_leaves_its_file_alone,
    );
}

/// The uploaded binary value. ASCII, so a response body compares byte for byte.
const VALUE: &[u8] = b"a binary value, long enough for every damage shape to differ from it";

fn put_value(n: &Node, who: &str, path: &str) -> (StatusCode, String) {
    let uri = format!("/act/{path}");
    let (s, _, body) = send_full(&n.st, who, "PUT", &uri, Some("application/octet-stream"), &[], VALUE.to_vec());
    (s, body)
}

#[track_caller]
fn assert_reads_back(n: &Node, path: &str, label: &str) {
    let (s, _, body) = send_full(&n.st, "alice", "GET", &format!("/act/{path}"), None, &[], Vec::new());
    assert_eq!(s, StatusCode::OK, "{label}: GET {path} after a successful upload");
    assert!(body.as_bytes() == VALUE, "{label}: GET {path} answers other bytes");
}

/// alice stores the value at `bv/a`, and the stored file is damaged so that it no longer reads.
fn damaged_value(shape: Shape) -> Damaged {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_at(dir.path());
    let node = lone_node(&store);
    let (s, body) = put_value(&node, "alice", "bv/a");
    assert_eq!(s, StatusCode::CREATED, "{shape:?}: setup upload: {body}");
    let sha = sha256_hex(VALUE);
    damage(dir.path(), &store, &sha, shape);
    let (s, _, _) = send_full(&node.st, "alice", "GET", "/act/bv/a", None, &[], Vec::new());
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{shape:?}: control: the damaged value is served");
    Damaged { dir, store, node, sha }
}

/// Runs `case` for every shape and names the ones that fail.
fn every_shape(case: impl Fn(Shape)) {
    let failed: Vec<Shape> = SHAPES
        .into_iter()
        .filter(|s| std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(*s))).is_err())
        .collect();
    assert!(failed.is_empty(), "failed shapes: {failed:?}");
}

fn the_same_value_over_a_damaged_copy_repairs_it() {
    every_shape(|shape| {
        let d = damaged_value(shape);
        let (s, body) = put_value(&d.node, "alice", "bv/a");
        assert_eq!(s, StatusCode::NO_CONTENT, "{shape:?}: {body}");
        assert_reads_back(&d.node, "bv/a", &format!("{shape:?}"));
        assert_replaced(d.dir.path(), &d.sha, shape, &format!("{shape:?}"));
    });
}

fn the_same_value_on_another_object_repairs_both() {
    every_shape(|shape| {
        let d = damaged_value(shape);
        let (s, body) = put_value(&d.node, "alice", "bv/b");
        assert_eq!(s, StatusCode::CREATED, "{shape:?}: {body}");
        assert_reads_back(&d.node, "bv/b", &format!("{shape:?}"));
        assert_reads_back(&d.node, "bv/a", &format!("{shape:?}"));
        assert_replaced(d.dir.path(), &d.sha, shape, &format!("{shape:?}"));
    });
}

/// The store itself, with no write above it: the second upload's pin holds the repaired bytes, and they are
/// reclaimed when it goes.
fn a_repaired_blob_is_held_by_both_pins() {
    every_shape(|shape| {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_at(dir.path());
        let sha = sha256_hex(VALUE);
        store.put_data_blob(&sha, VALUE, &pin("first")).expect("first upload");
        damage(dir.path(), &store, &sha, shape);
        store.put_data_blob(&sha, VALUE, &pin("second")).expect("second upload");
        store.release_blob_pins("repair", Some("first")).expect("release the first");
        assert_stored(&store, &sha, VALUE, &format!("{shape:?}"));
        assert_replaced(dir.path(), &sha, shape, &format!("{shape:?}"));
        store.release_blob_pins("repair", Some("second")).expect("release the second");
        assert!(!blob_file(dir.path(), &sha).exists(), "{shape:?}: an unreferenced, unpinned blob was kept");
    });
}

fn pin(tree: &str) -> BlobPin {
    BlobPin { scope: "repair".to_string(), tree: tree.to_string() }
}

#[test]
fn blob_repair_value_cases() {
    crate::tests::test_support::run_cases!(
        the_same_value_over_a_damaged_copy_repairs_it,
        the_same_value_on_another_object_repairs_both,
        a_repaired_blob_is_held_by_both_pins,
    );
}

/// An upload over a sound value rewrites nothing, and its pin still holds the bytes.
fn the_same_value_over_a_sound_copy_leaves_the_file_alone() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_at(dir.path());
    let n = lone_node(&store);
    assert_eq!(put_value(&n, "alice", "bv/a").0, StatusCode::CREATED);
    let sha = sha256_hex(VALUE);
    let path = blob_file(dir.path(), &sha);
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    std::fs::File::options().write(true).open(&path).expect("open").set_modified(old).expect("set mtime");
    let ino = std::fs::metadata(&path).expect("stat").ino();
    for (object, want) in [("bv/a", StatusCode::NO_CONTENT), ("bv/b", StatusCode::CREATED)] {
        let (s, body) = put_value(&n, "alice", object);
        assert_eq!(s, want, "{object}: {body}");
        let now = std::fs::metadata(&path).expect("stat");
        assert_eq!(now.ino(), ino, "{object}: the sound file was replaced");
        assert_eq!(now.modified().expect("mtime"), old, "{object}: the sound file was rewritten");
    }

    store.put_data_blob(&sha, VALUE, &pin("held")).expect("a third upload");
    for object in ["bv/a", "bv/b"] {
        let (s, _, body) = send_full(&n.st, "alice", "DELETE", &format!("/act/{object}"), None, &[], Vec::new());
        assert_eq!(s, StatusCode::NO_CONTENT, "{object}: {body}");
    }
    assert!(path.is_file(), "a pinned blob was reclaimed");
    store.release_blob_pins("repair", Some("held")).expect("release");
    assert!(!path.exists(), "an unreferenced, unpinned blob was kept");
}

/// A caller who may not write the object gets no repair out of it.
fn a_caller_who_may_not_write_the_object_repairs_nothing() {
    every_shape(|shape| {
        let d = damaged_value(shape);
        // Bob may read and not write, so his refusal is for the write and not for a hidden object.
        let mut attrs = d.store.get_attrs("bv/a").expect("read attrs");
        attrs.insert("$policy".into(), r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#.into());
        d.store.put_attrs("bv/a", &attrs).expect("plant the rule");
        let before = std::fs::read(blob_file(d.dir.path(), &d.sha)).expect("read");
        let (s, body) = put_value(&d.node, "bob", "bv/a");
        assert_eq!(s, StatusCode::FORBIDDEN, "{shape:?}: {body}");
        let after = std::fs::read(blob_file(d.dir.path(), &d.sha)).expect("read");
        assert!(after == before, "{shape:?}: a refused caller changed the stored bytes");
    });
}

/// Bytes that do not hash to the name never replace what is stored under it, sound or damaged.
fn bytes_of_another_name_replace_nothing() {
    every_shape(|shape| {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_at(dir.path());
        let sha = sha256_hex(VALUE);
        let other = b"bytes that are not the named value";
        store.put_data_blob(&sha, VALUE, &pin("first")).expect("first upload");
        // Refusing and ignoring are both fine; only what is stored counts.
        let _ = store.put_data_blob(&sha, other, &pin("second"));
        assert_stored(&store, &sha, VALUE, &format!("{shape:?} sound"));
        damage(dir.path(), &store, &sha, shape);
        let before = std::fs::read(blob_file(dir.path(), &sha)).expect("read");
        let _ = store.put_data_blob(&sha, other, &pin("third"));
        let after = std::fs::read(blob_file(dir.path(), &sha)).expect("read");
        assert!(after == before, "{shape:?}: other bytes replaced the damaged file");
    });
}

#[test]
fn blob_repair_value_guard_cases() {
    crate::tests::test_support::run_cases!(
        the_same_value_over_a_sound_copy_leaves_the_file_alone,
        a_caller_who_may_not_write_the_object_repairs_nothing,
        bytes_of_another_name_replace_nothing,
    );
}

// A script verb whose stored source is lost: its code read, and what still refuses on it.

const NO_SOURCE: &str = "no source stored";

/// The stored source is removed, or left with other bytes.
const LOSSES: [Option<Shape>; 2] = [None, Some(Shape::SameLength)];

/// The registration under test, and a concrete address it serves.
#[derive(Clone, Copy)]
struct At {
    registered: &'static str,
    read: &'static str,
}

const EXACT: At = At { registered: "ls1:go", read: "ls1:go" };
const BELOW: At = At { registered: "ls2/{id}:view", read: "ls2/42:view" };

fn encoded(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

/// alice's verb on a fresh store, sound until [`lose`].
struct Script {
    dir: tempfile::TempDir,
    store: Arc<dyn Store>,
    node: Node,
    source_sha: String,
    runner_sha: String,
}

fn script_verb(tier: Tier, runner: &Option<String>, at: At) -> Script {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_at(dir.path());
    let node = lone_node(&store);
    tier.register(&node, runner);
    let (s, body) = Write::Post.send(&node, "alice", &encoded(at.registered), tier);
    assert_eq!(s, StatusCode::CREATED, "setup deploy: {body}");
    let row = stored_row(&node, at.registered).expect("stored");
    let source_sha = row.source_sha256.expect("setup: a script verb");
    assert_eq!(source_sha, sha256_hex(&tier.code()), "setup: the upload is the stored source");
    assert_ne!(row.sha256, source_sha, "setup: the runner is another blob");
    Script { dir, store, node, source_sha, runner_sha: row.sha256 }
}

fn lose(dir: &Path, store: &Arc<dyn Store>, sha: &str, loss: Option<Shape>) {
    match loss {
        Some(shape) => damage(dir, store, sha, shape),
        None => {
            std::fs::remove_file(blob_file(dir, sha)).expect("remove the blob");
            let read = store.get_blob_bounded(sha, 1 << 30);
            assert!(!matches!(read, Ok(BlobRead::Found(_))), "setup: the blob is still readable");
        }
    }
}

fn get_code(n: &Node, route: &str, extra: &[(&str, &str)]) -> (StatusCode, HeaderMap, String) {
    send_full(&n.st, "alice", "GET", &format!("/act/{route}/code"), None, extra, Vec::new())
}

/// A problem member, or empty; the body itself may be stored bytes and is never printed.
fn member(body: &str, name: &str) -> String {
    serde_json::from_str::<Value>(body).ok().and_then(|v| v[name].as_str().map(str::to_string)).unwrap_or_default()
}

fn field(h: &HeaderMap, name: header::HeaderName) -> String {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

/// What differs between `reply` and the lost-source answer, given the component's lost-code answer.
fn not_the_lost_source_answer(
    reply: &(StatusCode, HeaderMap, String),
    component: &(StatusCode, String),
) -> Vec<String> {
    let (status, headers, body) = reply;
    let mut wrong = Vec::new();
    if *status != StatusCode::NOT_FOUND || *status != component.0 {
        wrong.push(format!("status {status} ({})", field(headers, header::CONTENT_TYPE)));
    }
    for name in ["type", "restact_code", "title"] {
        if member(body, name) != member(&component.1, name) {
            wrong.push(format!("{name} {:?}", member(body, name)));
        }
    }
    if member(body, "detail") != NO_SOURCE {
        wrong.push(format!("detail {:?}", member(body, "detail")));
    }
    if headers.contains_key(header::ETAG) {
        wrong.push("an ETag".to_string());
    }
    // `Accept` picks between this answer and the runner, so a cache must key on it.
    if !field(headers, header::VARY).to_ascii_lowercase().contains("accept") {
        wrong.push(format!("Vary {:?}", field(headers, header::VARY)));
    }
    wrong
}

/// A component's answer once its stored code is lost.
fn lost_component_answer(loss: Option<Shape>) -> (StatusCode, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_at(dir.path());
    let n = lone_node(&store);
    let (s, body) = Write::Post.send(&n, "alice", "ls3:go", Tier::Wasm);
    assert_eq!(s, StatusCode::CREATED, "setup deploy: {body}");
    lose(dir.path(), &store, &sha256_hex(&Tier::Wasm.code()), loss);
    let (s, _, body) = get_code(&n, "ls3:go", &[]);
    assert_eq!((s, member(&body, "detail").as_str()), (StatusCode::NOT_FOUND, "no code stored"), "component");
    (s, body)
}

fn lost_source_reads(at: At) {
    let mut failed = Vec::new();
    for tier in [Tier::Js, Tier::Py] {
        let Some(runner) = tier.runner() else { continue };
        for loss in LOSSES {
            let component = lost_component_answer(loss);
            let v = script_verb(tier, &runner, at);
            let (s, h, body) = get_code(&v.node, at.read, &[]);
            assert!(s == StatusCode::OK && body.as_bytes() == tier.code(), "control: the sound source, got {s}");
            assert_eq!(field(&h, header::ETAG), format!("\"{}\"", v.source_sha), "control");
            lose(v.dir.path(), &v.store, &v.source_sha, loss);
            let absent = get_code(&v.node, "ls9:none", &[]).2;

            let runner_tag = format!("\"{}\"", v.runner_sha);
            for (field_name, value) in [
                (None, ""),
                (Some("accept"), "*/*"),
                (Some("accept"), "text/javascript"),
                (Some("accept"), tier.media()),
                (Some("if-none-match"), runner_tag.as_str()),
            ] {
                let extra: Vec<(&str, &str)> = field_name.map(|f| (f, value)).into_iter().collect();
                let reply = get_code(&v.node, at.read, &extra);
                let mut wrong = not_the_lost_source_answer(&reply, &component);
                if member(&reply.2, "detail") == member(&absent, "detail") {
                    wrong.push("the detail of a verb that does not exist".to_string());
                }
                if !wrong.is_empty() {
                    failed.push(format!("{tier:?} {loss:?} {extra:?}: {}", wrong.join(", ")));
                }
            }
            let uri = format!("/act/{}/code", at.read);
            let (s, h, _) = send_full(&v.node.st, "alice", "HEAD", &uri, None, &[], Vec::new());
            if s != StatusCode::NOT_FOUND || h.contains_key(header::ETAG) {
                failed.push(format!("{tier:?} {loss:?} HEAD: status {s}, ETag {}", h.contains_key(header::ETAG)));
            }
        }
    }
    assert!(failed.is_empty(), "{} failed:\n{}", failed.len(), failed.join("\n"));
}

fn a_lost_script_source_reads_as_no_source_stored() {
    lost_source_reads(EXACT);
}

fn an_inherited_lost_source_reads_as_no_source_stored() {
    lost_source_reads(BELOW);
}

#[test]
fn lost_source_read_cases() {
    crate::tests::test_support::run_cases!(
        a_lost_script_source_reads_as_no_source_stored,
        an_inherited_lost_source_reads_as_no_source_stored,
    );
}

fn the_runner_is_still_served_when_asked_for() {
    let Some(runner) = Tier::Js.runner() else { return };
    for loss in LOSSES {
        let v = script_verb(Tier::Js, &runner, EXACT);
        lose(v.dir.path(), &v.store, &v.source_sha, loss);
        let (s, h, body) = get_code(&v.node, EXACT.read, &[("accept", "application/wasm")]);
        assert_eq!(s, StatusCode::OK, "{loss:?}");
        assert_eq!(field(&h, header::CONTENT_TYPE), "application/wasm", "{loss:?}");
        assert_eq!(field(&h, header::ETAG), format!("\"{}\"", v.runner_sha), "{loss:?}");
        let want = std::fs::read(blob_file(v.dir.path(), &v.runner_sha)).expect("the runner blob");
        assert!(body == String::from_utf8_lossy(&want), "{loss:?}: not the runner");
    }
}

fn a_sound_script_and_a_sound_component_read_as_before() {
    let Some(runner) = Tier::Js.runner() else { return };
    let v = script_verb(Tier::Js, &runner, EXACT);
    let (s, h, body) = get_code(&v.node, EXACT.read, &[]);
    assert!(s == StatusCode::OK && body.as_bytes() == Tier::Js.code(), "not the source, got {s}");
    assert_eq!(field(&h, header::ETAG), format!("\"{}\"", v.source_sha));
    let varies =
        h.get_all(header::VARY).iter().any(|v| v.to_str().is_ok_and(|v| v.to_ascii_lowercase().contains("accept")));
    assert!(varies, "no Vary: Accept");

    let (s, body) = Write::Post.send(&v.node, "alice", "ls3:go", Tier::Wasm);
    assert_eq!(s, StatusCode::CREATED, "setup deploy: {body}");
    let (s, h, _) = get_code(&v.node, "ls3:go", &[]);
    assert_eq!(s, StatusCode::OK);
    assert_eq!(field(&h, header::CONTENT_TYPE), "application/wasm");
    assert_eq!(field(&h, header::ETAG), format!("\"{}\"", sha256_hex(&Tier::Wasm.code())));
}

/// A fault a retry can clear is not a loss.
fn a_source_read_fault_stays_retryable() {
    let Some(runner) = Tier::Js.runner() else { return };
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fault.clone();
    let n = lone_node(&store);
    Tier::Js.register(&n, &runner);
    let (s, body) = Write::Post.send(&n, "alice", EXACT.registered, Tier::Js);
    assert_eq!(s, StatusCode::CREATED, "setup deploy: {body}");
    fault.fail_get_blob(&sha256_hex(&Tier::Js.code()));
    let (s, h, _) = get_code(&n, EXACT.read, &[]);
    assert!(fault.injected() > 0, "the fault fired");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert!(h.contains_key(header::RETRY_AFTER), "no Retry-After");
}

fn the_owners_upload_of_the_same_source_repairs_the_read() {
    for tier in [Tier::Js, Tier::Py] {
        let Some(runner) = tier.runner() else { continue };
        for loss in LOSSES {
            let v = script_verb(tier, &runner, EXACT);
            lose(v.dir.path(), &v.store, &v.source_sha, loss);
            let (s, body) = Write::PutCode.send(&v.node, "alice", EXACT.registered, tier);
            assert_eq!(s, StatusCode::NO_CONTENT, "{tier:?} {loss:?}: {body}");
            let (s, _, body) = get_code(&v.node, EXACT.read, &[]);
            assert_eq!(s, StatusCode::OK, "{tier:?} {loss:?}");
            assert!(body.into_bytes() == tier.code(), "{tier:?} {loss:?}: not the source");
        }
    }
}

/// One request's answer without its per-request fields; `who` `None` is anonymous.
fn answer(n: &Node, who: Option<&str>, uri: &str, extra: &[(&str, &str)]) -> (StatusCode, Vec<String>, String) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let mut req = Request::builder().method("GET").uri(uri);
        if let Some(w) = who {
            req = req.header(header::AUTHORIZATION, format!("Bearer {}", token(w)));
        }
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        let router = crate::grants::test_router(&n.st);
        let resp = router.oneshot(req.body(Body::empty()).expect("request")).await.expect("response");
        let status = resp.status();
        let mut fields: Vec<String> = resp
            .headers()
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "date" | "x-request-id" | "request-id" | "traceparent"))
            .map(|(k, v)| format!("{k}: {v:?}"))
            .collect();
        fields.sort();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, fields, String::from_utf8_lossy(&body).into_owned())
    })
}

/// The loss is told only to a caller who may read the code.
fn a_caller_who_may_not_read_the_code_learns_nothing_new() {
    let Some(runner) = Tier::Js.runner() else { return };
    let v = script_verb(Tier::Js, &runner, EXACT);
    let policy = br#"{"read":["owner"]}"#.to_vec();
    let uri = format!("/act/{}/code", EXACT.read);
    let policy_uri = format!("/act/{}/policy", EXACT.read);
    let (s, _, body) = send_full(&v.node.st, "alice", "PUT", &policy_uri, Some("application/json"), &[], policy);
    assert!(s.is_success(), "setup policy: {s} {body}");
    assert_eq!(answer(&v.node, Some("alice"), &uri, &[]).0, StatusCode::OK, "control: the owner reads");

    let runner_tag = format!("\"{}\"", v.runner_sha);
    let fields: [&[(&str, &str)]; 3] = [&[], &[("accept", "application/wasm")], &[("if-none-match", &runner_tag)]];
    let ask = || -> Vec<_> {
        [Some("bob"), None].iter().flat_map(|who| fields.map(|f| answer(&v.node, *who, &uri, f))).collect()
    };
    let sound = ask();
    assert!(sound.iter().all(|a| a.0.is_client_error()), "control: not refused");
    for loss in LOSSES {
        // The second pass damages the file the first removed.
        if loss.is_some() {
            std::fs::write(blob_file(v.dir.path(), &v.source_sha), Tier::Js.code()).expect("restore");
        }
        lose(v.dir.path(), &v.store, &v.source_sha, loss);
        for (i, (now, before)) in ask().iter().zip(&sound).enumerate() {
            assert!(now == before, "{loss:?} request {i}: {} then {}", before.0, now.0);
        }
    }
}

/// The verb still exists, so a create-only request is refused as before and stores nothing.
fn if_none_match_star_still_refuses() {
    let Some(runner) = Tier::Js.runner() else { return };
    for (tier, loss) in [Tier::Js, Tier::Wasm].into_iter().flat_map(|t| LOSSES.map(|l| (t, l))) {
        let v = script_verb(Tier::Js, &runner, EXACT);
        let (verb, sha, lang, code) = match tier {
            Tier::Wasm => ("ls3:go", sha256_hex(&Tier::Wasm.code()), "", Tier::Wasm.code()),
            _ => (
                EXACT.registered,
                v.source_sha.clone(),
                "&lang=text/javascript",
                b"function invoke(i){ return 'other'; }".to_vec(),
            ),
        };
        if matches!(tier, Tier::Wasm) {
            let (s, body) = Write::Post.send(&v.node, "alice", verb, tier);
            assert_eq!(s, StatusCode::CREATED, "setup deploy: {body}");
        }
        let ask = || -> Vec<_> {
            [
                ("POST", format!("/act/modules?verb={verb}&kind=action&wall_ms=30000{lang}")),
                ("PUT", format!("/act/{verb}/code")),
            ]
            .into_iter()
            .map(|(method, uri)| {
                let star = [("if-none-match", "*")];
                let (s, _, b) = send_full(&v.node.st, "alice", method, &uri, Some(tier.media()), &star, code.clone());
                (s, member(&b, "restact_code"), member(&b, "detail"))
            })
            .collect()
        };
        let sound = ask();
        assert!(sound.iter().all(|a| a.0.is_client_error()), "control: {sound:?}");
        lose(v.dir.path(), &v.store, &sha, loss);
        let row = row_json(&v.node, verb);
        assert_eq!(ask(), sound, "{tier:?} {loss:?}");
        assert_eq!(row_json(&v.node, verb), row, "{tier:?} {loss:?}: something was stored");
        let read = v.store.get_blob_bounded(&sha, 1 << 30);
        assert!(!matches!(read, Ok(BlobRead::Found(_))), "{tier:?} {loss:?}: the code was rewritten");
    }
}

#[test]
fn lost_source_guard_cases() {
    crate::tests::test_support::run_cases!(
        the_runner_is_still_served_when_asked_for,
        a_sound_script_and_a_sound_component_read_as_before,
        a_source_read_fault_stays_retryable,
        the_owners_upload_of_the_same_source_repairs_the_read,
        a_caller_who_may_not_read_the_code_learns_nothing_new,
        if_none_match_star_still_refuses,
    );
}
