//! restact#522 / ADR-0125 (design 4.12 case 16): the filesystem store's snapshot copy and
//! `verify_store_root`. `verify_store_root(dir: &Path)` must be reachable as
//! `crate::store::verify_store_root` and return a `Result`; these tests read only `is_ok`/`is_err`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use crate::store::{checkpoint_plan, copy_plan, sha256_hex, verify_store_root, DeploymentRecord, FsStore, Store};

fn deployment(route: &str, sha: &str) -> DeploymentRecord {
    serde_json::from_value(serde_json::json!({
        "route": route, "kind": "action", "sha256": sha, "fuel": 1,
        "memory_bytes": 2, "wall_clock_ms": 3, "owner": "anonymous",
    }))
    .unwrap()
}

/// A store holding one of every artifact kind: a deployed blob, a plain object, a binary object
/// (a `$blob` reference), plus the files that are NOT artifacts (`locks/`, `snapshots/`, the key).
fn populated(root: &Path) -> FsStore {
    let store = FsStore::open(root).unwrap();
    let code = b"fake component bytes".to_vec();
    let sha = sha256_hex(&code);
    store.put_blob(&sha, &code).unwrap();
    store.put_deployment(&deployment("docs:count", &sha)).unwrap();
    let mut attrs = BTreeMap::new();
    attrs.insert("k".to_string(), "v".to_string());
    store.put_attrs("things/1", &attrs).unwrap();
    let bin = b"binary object bytes".to_vec();
    let bsha = sha256_hex(&bin);
    store.put_blob(&bsha, &bin).unwrap();
    let mut battrs = BTreeMap::new();
    battrs.insert("$blob".to_string(), bsha);
    battrs.insert("$blob-type".to_string(), "application/octet-stream".to_string());
    store.put_attrs("blobs/1", &battrs).unwrap();
    store.page_token_key(&[7u8; 32]).unwrap();
    fs::create_dir_all(root.join("locks")).unwrap();
    fs::write(root.join("locks").join("data-dir.lock"), "{}").unwrap();
    fs::create_dir_all(root.join("snapshots").join("older")).unwrap();
    fs::write(root.join("snapshots").join("older").join("x"), "x").unwrap();
    store
}

fn top(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn tree(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, cur: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for e in fs::read_dir(cur).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                out.insert(format!("{rel}/"), None);
                walk(root, &p, out);
            } else {
                out.insert(rel, Some(fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// `checkpoint` and `wipe_all` act on the same set of artifacts: what a snapshot carries is
/// exactly what a wipe empties, and neither touches `locks/`, `snapshots/` or the key.
#[test]
fn checkpoint_and_wipe_all_share_one_artifact_list() {
    let root = tempfile::tempdir().unwrap();
    let store = populated(root.path());
    let artifacts: Vec<String> = top(root.path())
        .into_iter()
        .filter(|n| !["locks", "snapshots", "page-token.key"].contains(&n.as_str()))
        .collect();
    assert!(artifacts.len() >= 5, "setup: the store holds every artifact kind: {artifacts:?}");

    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    store.checkpoint(&snap).unwrap();
    assert_eq!(top(&snap), artifacts, "a snapshot holds the artifacts, and nothing else");

    store.wipe_all().unwrap();
    let left = top(root.path());
    for a in &artifacts {
        let p = root.path().join(a);
        if p.is_dir() {
            assert_eq!(fs::read_dir(&p).unwrap().count(), 0, "wipe_all empties {a}/");
        } else if a != "format.json" {
            // The format stamp stays: a wiped root is still a store root.
            assert!(!left.contains(a), "wipe_all removes {a}: {left:?}");
        }
    }
    for kept in ["locks", "snapshots", "page-token.key"] {
        assert!(left.iter().any(|n| n == kept), "wipe_all leaves {kept}: {left:?}");
    }
}

#[test]
fn verify_store_root_accepts_a_fresh_snapshot_and_writes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let store = populated(root.path());
    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    store.checkpoint(&snap).unwrap();
    let before = tree(&snap);
    assert!(verify_store_root(&snap).is_ok(), "a fresh snapshot verifies");
    assert_eq!(tree(&snap), before, "verification writes nothing");
    // The live root, with its lock file, key and snapshots directory, is also a valid store root.
    let live_before = tree(root.path());
    assert!(verify_store_root(root.path()).is_ok(), "a quiet live root verifies");
    assert_eq!(tree(root.path()), live_before, "verification writes nothing");
}

fn first_blob(snap: &Path) -> std::path::PathBuf {
    let mut blobs: Vec<_> = fs::read_dir(snap.join("blobs")).unwrap().map(|e| e.unwrap().path()).collect();
    blobs.sort();
    blobs.remove(0)
}

fn blob_of(snap: &Path, bytes: &[u8]) -> std::path::PathBuf {
    snap.join("blobs").join(format!("{}.wasm", sha256_hex(bytes)))
}

#[test]
fn verify_store_root_rejects_each_corruption() {
    type Corrupt = Box<dyn Fn(&Path)>;
    let cases: Vec<(&str, Corrupt)> = vec![
        (
            "a blob whose bytes do not match its name",
            Box::new(|s| {
                let b = blob_of(s, b"fake component bytes");
                let mut bytes = fs::read(&b).unwrap();
                bytes.push(1);
                fs::write(b, bytes).unwrap();
            }),
        ),
        ("deployments.json that is not JSON", Box::new(|s| fs::write(s.join("deployments.json"), "nope").unwrap())),
        ("objects.json that is not JSON", Box::new(|s| fs::write(s.join("objects.json"), "nope").unwrap())),
        (
            "a state file that is not JSON",
            Box::new(|s| {
                let f = fs::read_dir(s.join("state")).unwrap().next().unwrap().unwrap().path();
                fs::write(f, "{ not json").unwrap();
            }),
        ),
        (
            "a foreign format.json",
            Box::new(|s| fs::write(s.join("format.json"), r#"{"format":"restact-fsstore/999","createdAt":1}"#).unwrap()),
        ),
        ("a deployment naming a missing blob", Box::new(|s| fs::remove_file(blob_of(s, b"fake component bytes")).unwrap())),
        ("a $blob reference to a missing blob", Box::new(|s| fs::remove_file(blob_of(s, b"binary object bytes")).unwrap())),
        (
            "an in-memory dump",
            Box::new(|s| {
                for e in fs::read_dir(s).unwrap() {
                    let p = e.unwrap().path();
                    if p.is_dir() { fs::remove_dir_all(p).unwrap() } else { fs::remove_file(p).unwrap() }
                }
                fs::write(s.join("memstore.json"), r#"{"format":"restact-memstore-dump/1"}"#).unwrap();
            }),
        ),
    ];
    for (what, corrupt) in cases {
        let root = tempfile::tempdir().unwrap();
        let store = populated(root.path());
        let snap_root = tempfile::tempdir().unwrap();
        let snap = snap_root.path().join("snap");
        store.checkpoint(&snap).unwrap();
        assert!(verify_store_root(&snap).is_ok(), "{what}: control, the snapshot verifies before the corruption");
        assert!(first_blob(&snap).is_file());
        corrupt(&snap);
        let before = tree(&snap);
        assert!(verify_store_root(&snap).is_err(), "{what}: must be rejected");
        assert_eq!(tree(&snap), before, "{what}: verification still writes nothing");
    }
}

/// A live snapshot is reference-closed because the copy order is index files, then `state/`, then
/// `blobs/`. The plan names the order, and the copy follows the plan: the artifacts reach the
/// destination in exactly that sequence.
#[test]
fn live_copy_takes_index_files_then_state_then_blobs() {
    let root = tempfile::tempdir().unwrap();
    let _store = populated(root.path());
    let plan = checkpoint_plan(root.path());
    let names: Vec<String> =
        plan.iter().map(|p| p.strip_prefix(root.path()).unwrap().to_string_lossy().into_owned()).collect();
    let pos = |n: &str| names.iter().position(|x| x == n).unwrap_or_else(|| panic!("{n} is in the plan: {names:?}"));
    let last_index = ["deployments.json", "objects.json", "registrations.json", "grants.json", "format.json"]
        .iter()
        .map(|n| pos(n))
        .max()
        .unwrap();
    assert!(last_index < pos("state"), "index files come before state/: {names:?}");
    assert!(pos("state") < pos("blobs"), "state/ comes before blobs/: {names:?}");
    assert_eq!(names.len(), 7, "exactly the seven artifacts: {names:?}");

    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    let mut copied: Vec<String> = Vec::new();
    copy_plan(&plan, &snap, |p| copied.push(p.strip_prefix(root.path()).unwrap().to_string_lossy().into_owned()))
        .unwrap();
    assert_eq!(copied, names, "the copy takes the artifacts in the plan's order");
    assert!(verify_store_root(&snap).is_ok(), "and the result verifies");
}

/// A FIFO (or a symlink, socket, device) inside the store root is refused promptly, naming the
/// path, and the partial snapshot is removed. `fs::copy` would block on a FIFO forever, so the
/// refusal runs on a thread the test can give up on.
#[test]
fn a_fifo_in_the_store_is_refused_without_hanging() {
    for (sub, label) in [("blobs", "blobs/"), ("state", "state/")] {
        let root = tempfile::tempdir().unwrap();
        let store = populated(root.path());
        let fifo = root.path().join(sub).join("planted");
        let st = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(st.success(), "setup: mkfifo");
        let snap_root = tempfile::tempdir().unwrap();
        let snap = snap_root.path().join("snap");

        let (tx, rx) = mpsc::channel();
        let snap2 = snap.clone();
        std::thread::spawn(move || {
            let _ = tx.send(store.checkpoint(&snap2));
        });
        let got = rx.recv_timeout(Duration::from_secs(10));
        // Unblock a copy that did open the FIFO, so a failure does not leave a thread behind.
        let _ = fs::OpenOptions::new().write(true).custom_flags(0o4000).open(&fifo);
        let r = got.unwrap_or_else(|_| panic!("{label}: the checkpoint hung on a FIFO"));
        let e = r.expect_err("a FIFO must be refused");
        assert!(e.to_string().contains("planted"), "{label}: the error names the path: {e}");
        assert!(!snap.exists(), "{label}: the partial snapshot is removed");
    }
    // A symlink is refused as well, not followed.
    let root = tempfile::tempdir().unwrap();
    let store = populated(root.path());
    std::os::unix::fs::symlink("/etc/hostname", root.path().join("state").join("link")).unwrap();
    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    let e = store.checkpoint(&snap).expect_err("a symlink must be refused");
    assert!(e.to_string().contains("link"), "{e}");
    assert!(!snap.exists());
}
