//! Uploading code again repairs damaged stored bytes. The bytes are damaged in the filesystem store
//! itself, so a repair is visible; the in-memory store checks no content address.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;

use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::store::{sha256_hex, BlobRead, FsStore, Store};
use crate::tests::multi_node_mem_tests::{comp, node, pair_on, send_full, stored_row, Node};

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

fn store_at(dir: &Path) -> Arc<dyn Store> {
    Arc::new(FsStore::open(dir).expect("store"))
}

fn lone_node(store: &Arc<dyn Store>) -> Node {
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    node(store, &coord)
}

fn blob_file(dir: &Path, sha: &str) -> PathBuf {
    dir.join("blobs").join(format!("{sha}.wasm"))
}

/// Overwrite the stored bytes in place; the store must then refuse them.
fn damage(dir: &Path, store: &Arc<dyn Store>, sha: &str) {
    std::fs::write(blob_file(dir, sha), b"damaged").expect("damage the blob");
    assert!(store.get_blob_bounded(sha, 1 << 30).is_err(), "setup: the store still accepts the damaged bytes");
}

#[track_caller]
fn assert_stored(store: &Arc<dyn Store>, sha: &str, want: &[u8], label: &str) {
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
    fresh.exec.reload_all();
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

fn damaged(tier: Tier, runner: &Option<String>, via: Via, route: &str) -> Damaged {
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
    damage(dir.path(), &store, &sha);
    let node = match via {
        Via::Running => a,
        Via::Peer => peer.expect("peer"),
        Via::Restarted => {
            let n = lone_node(&store);
            tier.register(&n, runner);
            n.exec.reload_all();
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
    for via in [Via::Running, Via::Restarted, Via::Peer] {
        let route = "br1:go";
        let label = format!("{tier:?} {write:?} {via:?}");
        let cell = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let d = damaged(tier, &runner, via, route);
            let (s, body) = write.send(&d.node, "alice", route, tier);
            assert_eq!(s, write.status(), "{label}: {body}");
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
            let d = damaged(Tier::Wasm, &None, via, route);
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
            // The same request by the owner is accepted; on the peer it needs a node that loaded the verb.
            if !matches!(via, Via::Peer) {
                let (s, body) = write.send(&d.node, "alice", route, Tier::Wasm);
                assert_eq!(s, write.status(), "{label} owner control: {body}");
            }
        }
    }
}

#[test]
fn blob_repair_guard_cases() {
    crate::tests::test_support::run_cases!(
        the_same_bytes_over_sound_code_leave_the_file_alone,
        a_caller_who_may_not_write_repairs_nothing,
    );
}
