//! Uploading code or a binary value again repairs damaged stored bytes. The bytes are damaged in the
//! filesystem store itself, so a repair is visible; the in-memory store checks no content address.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;

use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::store::{sha256_hex, BlobPin, BlobRead, FsStore, MemStore, Store};
use crate::tests::blob_read_tests::CountingStore;
use crate::tests::multi_node_mem_tests::{comp, node, pair_on, send_full, stored_row, Node};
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
