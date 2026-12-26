//! restact#522 / ADR-0125 (design 4.12 case 16): the filesystem store's snapshot copy and
//! `verify_store_root`. `verify_store_root(dir: &Path)` must be reachable as
//! `crate::store::verify_store_root` and return a `Result`; these tests read only `is_ok`/`is_err`.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use crate::store::{
    checkpoint_plan, copy_hook, copy_of_snapshot, copy_snapshot, copy_snapshot_with, sha256_hex, verify_snapshot,
    verify_store_root, DeploymentRecord, FsStore, Store,
};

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
    attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
    store.put_attrs("things/1", &attrs).unwrap();
    let bin = b"binary object bytes".to_vec();
    let bsha = sha256_hex(&bin);
    store.put_blob(&bsha, &bin).unwrap();
    let mut battrs = BTreeMap::new();
    battrs.insert("$blob".to_string(), serde_json::Value::from(bsha));
    battrs.insert("$blob-type".to_string(), serde_json::Value::from("application/octet-stream".to_string()));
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
        .filter(|n| !["locks", "snapshots", "page-token.key", "blob-refs"].contains(&n.as_str()))
        .collect();
    assert!(artifacts.len() >= 5, "setup: the store holds every artifact kind: {artifacts:?}");

    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    store.checkpoint(&snap).unwrap();
    assert_eq!(top(&snap), ["store"], "a snapshot holds store/ and, with a replay log, the log beside it");
    assert_eq!(top(&snap.join("store")), artifacts, "its store/ holds the artifacts, and nothing else");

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
    assert!(verify_snapshot(&snap).is_ok(), "a fresh snapshot verifies");
    assert!(verify_store_root(&snap.join("store")).is_ok(), "and so does its store root");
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
        (
            "a state file holding the member name serde_json reserves, under a payload that parses",
            Box::new(|s| {
                let f = fs::read_dir(s.join("state")).unwrap().next().unwrap().unwrap().path();
                fs::write(f, r#"{"p":{"$serde_json::private::RawValue":"{\"a\":1}"}}"#).unwrap();
            }),
        ),
        (
            "a state file holding the reserved member name after a repeated member",
            Box::new(|s| {
                let f = fs::read_dir(s.join("state")).unwrap().next().unwrap().unwrap().path();
                fs::write(f, r#"{"a":1,"a":2,"p":{"$serde_json::private::RawValue":"{\"b\":1}"}}"#).unwrap();
            }),
        ),
        (
            "a deployment schema holding the member name serde_json reserves",
            Box::new(|s| {
                let p = s.join("deployments.json");
                let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
                v[0]["input_schema"] = serde_json::json!({"const": {"$serde_json::private::RawValue": "{\"a\":1}"}});
                fs::write(p, v.to_string()).unwrap();
            }),
        ),
        (
            "a deployment whose kind is neither function nor action",
            Box::new(|s| {
                let p = s.join("deployments.json");
                let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
                v[0]["kind"] = serde_json::json!("actoin");
                fs::write(p, v.to_string()).unwrap();
            }),
        ),
        ("objects.log that is not a log", Box::new(|s| fs::write(s.join("objects.log"), "nope").unwrap())),
        (
            "a state file that is not JSON",
            Box::new(|s| {
                let f = fs::read_dir(s.join("state")).unwrap().next().unwrap().unwrap().path();
                fs::write(f, "{ not json").unwrap();
            }),
        ),
        (
            "a foreign format.json",
            Box::new(|s| {
                fs::write(s.join("format.json"), r#"{"format":"restact-fsstore/999","createdAt":1}"#).unwrap()
            }),
        ),
        (
            "a deployment naming a missing blob",
            Box::new(|s| fs::remove_file(blob_of(s, b"fake component bytes")).unwrap()),
        ),
        (
            "a $blob reference to a missing blob",
            Box::new(|s| fs::remove_file(blob_of(s, b"binary object bytes")).unwrap()),
        ),
        (
            "an in-memory dump",
            Box::new(|s| {
                for e in fs::read_dir(s).unwrap() {
                    let p = e.unwrap().path();
                    if p.is_dir() {
                        fs::remove_dir_all(p).unwrap()
                    } else {
                        fs::remove_file(p).unwrap()
                    }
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
        let snap = snap.join("store");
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
    let last_index = ["deployments.json", "objects.log", "registrations.json", "grants.json", "format.json"]
        .iter()
        .map(|n| pos(n))
        .max()
        .unwrap();
    assert!(last_index < pos("state"), "index files come before state/: {names:?}");
    assert!(pos("state") < pos("blobs"), "state/ comes before blobs/: {names:?}");
    assert_eq!(names.len(), 9, "exactly the nine store artifacts: {names:?}");

    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    let mut copied: Vec<String> = Vec::new();
    copy_snapshot_with(root.path(), None, &snap, |p| {
        copied.push(p.strip_prefix(root.path()).unwrap().to_string_lossy().into_owned())
    })
    .unwrap();
    assert_eq!(copied, names, "the copy takes the artifacts in the plan's order");
    assert!(verify_snapshot(&snap).is_ok(), "and the result verifies");
}

/// A state file that is deleted while a live copy runs is left out and the rest is copied. Any other file
/// that disappears fails the copy, and so does a state file of a store that no request can change.
#[test]
fn a_state_file_deleted_during_the_copy_is_left_out() {
    fn first_in(dir: &Path, ext: &str) -> std::path::PathBuf {
        let mut v: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        v.sort();
        v.into_iter().find(|p| p.extension().is_some_and(|x| x == ext)).expect("setup: a file to remove")
    }
    for (sub, live, survives) in
        [("state", true, true), ("state", false, false), ("blobs", true, false), ("", true, false)]
    {
        let root = tempfile::tempdir().unwrap();
        let store = populated(root.path());
        let victim = match sub {
            "" => root.path().join("deployments.json"),
            "state" => first_in(&root.path().join(sub), "json"),
            _ => first_in(&root.path().join(sub), "wasm"),
        };
        let rel = victim.strip_prefix(root.path()).unwrap().to_path_buf();
        let snap_root = tempfile::tempdir().unwrap();
        let snap = snap_root.path().join("snap");
        let target = victim.clone();
        copy_hook::set(Some(Box::new(move |p| {
            if p == target {
                fs::remove_file(p).unwrap();
            }
        })));
        let r = if live { store.checkpoint(&snap) } else { copy_snapshot(root.path(), None, &snap) };
        copy_hook::set(None);
        assert!(!victim.exists(), "{sub}/: control, the file was removed during the copy");
        if survives {
            r.unwrap_or_else(|e| panic!("{sub}/: the remaining files are copied: {e}"));
            let want = tree(&root.path().join("state"));
            assert!(!want.is_empty(), "setup: another state file remains");
            assert_eq!(tree(&snap.join("store/state")), want, "every remaining state file is in the snapshot");
            assert!(!snap.join("store").join(&rel).exists(), "the deleted one is not");
            verify_snapshot(&snap).expect("the snapshot verifies");
        } else {
            let e = r.expect_err("the missing file fails the copy");
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{}: {e}", rel.display());
            assert!(!snap.exists(), "{}: the partial snapshot is removed", rel.display());
        }
    }
}

/// A directory swapped for a link while the copy runs is never read through: swapped before it is opened, the copy is
/// refused; swapped once its files are being copied, they still come from the directory that was opened.
#[test]
fn a_directory_swapped_for_a_link_during_the_copy_is_not_followed() {
    for sub in ["state", "blobs", "blobs/nested"] {
        for opened in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let _store = populated(root.path());
            let dir = root.path().join(sub);
            if sub == "blobs/nested" {
                fs::create_dir(&dir).unwrap();
                fs::write(dir.join("file"), b"kept").unwrap();
            }
            let want = tree(&dir);
            // The same names with other bytes, so a followed link shows as planted content.
            let planted = tempfile::tempdir().unwrap();
            for e in fs::read_dir(&dir).unwrap() {
                fs::write(planted.path().join(e.unwrap().file_name()), b"planted").unwrap();
            }
            let (moved, link_to) = (root.path().join("moved-aside"), planted.path().to_path_buf());
            let aside = moved.clone();
            copy_hook::set(Some(Box::new(move |p| {
                let here = if opened { p.parent() == Some(&dir) } else { p == dir };
                if here && !aside.exists() {
                    fs::rename(&dir, &aside).unwrap();
                    std::os::unix::fs::symlink(&link_to, &dir).unwrap();
                }
            })));
            let snap_root = tempfile::tempdir().unwrap();
            let snap = snap_root.path().join("snap");
            let r = copy_snapshot(root.path(), None, &snap);
            copy_hook::set(None);
            assert!(moved.is_dir(), "{sub}/ (opened: {opened}): control, the directory was swapped");
            if opened {
                r.unwrap_or_else(|e| panic!("{sub}/: the opened directory is copied: {e}"));
                assert_eq!(tree(&snap.join("store").join(sub)), want, "{sub}/: only the opened directory's files");
            } else {
                let e = r.expect_err("a link in place of the directory is refused");
                assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{sub}/: {e}");
                assert!(e.to_string().contains(sub) && e.to_string().contains("symlink"), "{sub}/: {e}");
                assert!(!snap.exists(), "{sub}/: the partial snapshot is removed");
            }
        }
    }
}

/// The same for `store/` itself: every artifact comes from the directory opened at the start, and a snapshot whose
/// `store/` is a link by then is refused.
#[test]
fn a_store_directory_swapped_for_a_link_during_the_copy_is_not_followed() {
    for of_snapshot in [false, true] {
        let from = tempfile::tempdir().unwrap();
        let store = from.path().join("store");
        drop(populated(&store));
        let want: Vec<_> = ["state", "blobs"].map(|n| tree(&store.join(n))).into();
        let planted = tempfile::tempdir().unwrap();
        for p in checkpoint_plan(planted.path()) {
            fs::write(p, b"planted").unwrap();
        }
        let copy = |snap: &Path| match of_snapshot {
            true => copy_of_snapshot(from.path(), snap),
            false => copy_snapshot(&store, None, snap),
        };
        let (dir, aside, link_to) = (store.clone(), from.path().join("moved-aside"), planted.path().to_path_buf());
        let moved = aside.clone();
        copy_hook::set(Some(Box::new(move |_| {
            if !aside.exists() {
                fs::rename(&dir, &aside).unwrap();
                std::os::unix::fs::symlink(&link_to, &dir).unwrap();
            }
        })));
        let snap_root = tempfile::tempdir().unwrap();
        let snap = snap_root.path().join("snap");
        let r = copy(&snap);
        copy_hook::set(None);
        assert!(moved.is_dir(), "snapshot: {of_snapshot}: control, the directory was swapped");
        r.unwrap_or_else(|e| panic!("snapshot: {of_snapshot}: the opened directory is copied: {e}"));
        let got: Vec<_> = ["state", "blobs"].map(|n| tree(&snap.join("store").join(n))).into();
        assert_eq!(got, want, "snapshot: {of_snapshot}: only the opened directory's files");
        verify_snapshot(&snap).expect("the copy verifies");

        if of_snapshot {
            let again = snap_root.path().join("again");
            let e = copy(&again).expect_err("a link in place of store/ is refused");
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
            assert!(!again.exists(), "nothing is copied");
        }
    }
}

/// A write stages its bytes in a temp file that goes away at the rename, so a copy that took it up could fail.
#[test]
fn a_copy_leaves_out_the_temp_files_of_running_writes() {
    let root = tempfile::tempdir().unwrap();
    let store = populated(root.path());
    let temp = crate::store::temp_file_name("0a.wasm", 7001, 1);
    for sub in ["state", "blobs"] {
        fs::write(root.path().join(sub).join(&temp), b"half").unwrap();
    }
    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    store.checkpoint(&snap).unwrap();
    for sub in ["state", "blobs"] {
        let copied = snap.join("store").join(sub);
        assert!(fs::read_dir(&copied).unwrap().count() > 0, "control: {sub}/ was copied");
        assert!(!copied.join(&temp).exists(), "{sub}/: the temp file was copied");
    }
    verify_snapshot(&snap).expect("the snapshot verifies");
}

/// The replay log lives in the data directory, beside the store root: a snapshot carries it beside
/// `store/`, copied right after `state/` and before `blobs/`, on the live path and the offline one.
#[test]
fn a_snapshot_carries_the_replay_log_beside_store_right_after_state() {
    let data = tempfile::tempdir().unwrap();
    let log = data.path().join("webhook-replay.log");
    fs::write(&log, b"log-bytes").unwrap();
    let store = populated(&data.path().join("store")).with_replay_log(log.clone());
    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    store.checkpoint(&snap).unwrap();
    assert_eq!(top(&snap), ["store", "webhook-replay.log"], "the log sits beside store/");
    assert_eq!(fs::read(snap.join("webhook-replay.log")).unwrap(), b"log-bytes");
    assert!(verify_snapshot(&snap).is_ok());

    let snap2 = snap_root.path().join("snap2");
    let mut seen: Vec<(String, bool)> = Vec::new();
    copy_snapshot_with(&data.path().join("store"), Some(&log), &snap2, |p| {
        seen.push((p.file_name().unwrap().to_string_lossy().into_owned(), snap2.join("webhook-replay.log").exists()));
    })
    .unwrap();
    let at = |n: &str| seen.iter().find(|(x, _)| x == n).unwrap_or_else(|| panic!("{n} copied: {seen:?}")).1;
    assert!(!at("state"), "the log is not copied before state/ is: {seen:?}");
    assert!(at("blobs"), "the log is copied before blobs/: {seen:?}");

    // No log (a worker, or a host that never accepted a webhook): the snapshot is the store alone.
    let snap3 = snap_root.path().join("snap3");
    copy_snapshot(&data.path().join("store"), Some(&data.path().join("absent.log")), &snap3).unwrap();
    assert_eq!(top(&snap3), ["store"]);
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
        // The platform's O_NONBLOCK: a literal is Linux's value only, and a blocking open hangs here.
        let nonblock = rustix::fs::OFlags::NONBLOCK.bits() as i32;
        let _ = fs::OpenOptions::new().write(true).custom_flags(nonblock).open(&fifo);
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

// ---- T3b round-1 review (#522): tests that fail until the review's items are fixed ----------

fn mode_of(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

/// Every file and directory under `dir`, relative, with its mode.
fn modes(dir: &Path) -> Vec<(String, bool, u32)> {
    fn walk(root: &Path, cur: &Path, out: &mut Vec<(String, bool, u32)>) {
        for e in fs::read_dir(cur).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            let is_dir = p.is_dir();
            out.push((rel, is_dir, mode_of(&p)));
            if is_dir {
                walk(root, &p, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

/// M1: a snapshot's files take the process's default modes (`0o666 & !umask`), never the bits the
/// store's files happen to carry. The defaults are measured, not assumed: a file and a directory
/// created the ordinary way in a scratch directory.
#[test]
fn snapshot_files_do_not_inherit_the_source_modes() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = tempfile::tempdir().unwrap();
    fs::write(scratch.path().join("f"), "x").unwrap();
    fs::create_dir(scratch.path().join("d")).unwrap();
    let default_file = mode_of(&scratch.path().join("f"));
    let default_dir = mode_of(&scratch.path().join("d"));

    let root = tempfile::tempdir().unwrap();
    let store = populated(root.path());
    // Widen every source file to 0o777 and every source directory to 0o777; one file read-only.
    for (rel, _, _) in modes(root.path()) {
        if rel.starts_with("locks") || rel.starts_with("snapshots") {
            continue;
        }
        let p = root.path().join(&rel);
        fs::set_permissions(&p, fs::Permissions::from_mode(0o777)).unwrap();
    }
    let blob = first_blob(root.path());
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o400)).unwrap();

    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    store.checkpoint(&snap).unwrap();
    for (rel, is_dir, mode) in modes(&snap) {
        let allowed = if is_dir { default_dir } else { default_file };
        assert_eq!(
            mode & !allowed,
            0,
            "{rel}: mode {mode:o} carries bits beyond the process default {allowed:o} (the source's bits leaked)"
        );
        assert!(
            mode & 0o200 != 0,
            "{rel}: mode {mode:o} must stay writable by its owner, even from a read-only source"
        );
    }
}

/// M2: the live copy order holds on the REAL path, `FsStore::checkpoint`, not only on the planner.
/// An obstruction planted in the destination makes the copy stop at a known artifact, and what it
/// left behind shows how far it got: the index files before `state/`, and `state/` before `blobs/`.
#[test]
fn the_real_checkpoint_copies_index_files_then_state_then_blobs() {
    let index = ["deployments.json", "objects.log", "registrations.json", "grants.json", "format.json"];
    // Stop at state/: every index file is already there, blobs/ is not.
    let root = tempfile::tempdir().unwrap();
    let store = populated(root.path());
    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    fs::create_dir_all(snap.join("store")).unwrap();
    fs::write(snap.join("store").join("state"), "obstruction").unwrap();
    assert!(store.checkpoint(&snap).is_err(), "control: the obstruction stops the copy");
    for n in index {
        if root.path().join(n).exists() {
            assert!(snap.join("store").join(n).exists(), "{n} was copied before state/");
        }
    }
    assert!(!snap.join("store").join("blobs").exists(), "blobs/ is not copied before state/");

    // Stop at blobs/: state/ is already there.
    let root = tempfile::tempdir().unwrap();
    let store = populated(root.path());
    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    fs::create_dir_all(snap.join("store")).unwrap();
    fs::write(snap.join("store").join("blobs"), "obstruction").unwrap();
    assert!(store.checkpoint(&snap).is_err(), "control: the obstruction stops the copy");
    let st = snap.join("store");
    assert!(
        st.join("state").is_dir() && fs::read_dir(st.join("state")).unwrap().count() > 0,
        "state/ was copied before blobs/"
    );
    assert!(st.join("format.json").exists(), "the index files were copied before blobs/");
}

fn history_entry(sha: &str, source: Option<&str>) -> serde_json::Value {
    let mut e = serde_json::json!({ "sha256": sha, "kind": "action", "superseded_at_unix": 1 });
    if let Some(s) = source {
        e["source_sha256"] = serde_json::json!(s);
        e["source_media_type"] = serde_json::json!("text/javascript");
    }
    e
}

/// M3: a deployment record's history ring names blobs too (a rollback target), so a snapshot whose
/// ring names a blob it lacks is refused.
#[test]
fn verify_store_root_checks_the_blobs_a_history_entry_names() {
    let missing = "ab".repeat(32);
    for (what, entry, ok) in [
        (
            "a history entry naming a blob the snapshot holds",
            history_entry(&sha256_hex(b"fake component bytes"), None),
            true,
        ),
        ("history[].sha256 naming a missing blob", history_entry(&missing, None), false),
        (
            "history[].source_sha256 naming a missing blob",
            history_entry(&sha256_hex(b"fake component bytes"), Some(&missing)),
            false,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let store = populated(root.path());
        let snap_root = tempfile::tempdir().unwrap();
        let snap = snap_root.path().join("snap");
        store.checkpoint(&snap).unwrap();
        let snap = snap.join("store");
        let path = snap.join("deployments.json");
        let mut recs: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        recs[0]["history"] = serde_json::json!([entry]);
        fs::write(&path, serde_json::to_vec(&recs).unwrap()).unwrap();
        assert_eq!(verify_store_root(&snap).is_ok(), ok, "{what}: {:?}", verify_store_root(&snap));
    }
}

/// M4: the stamp is replaced, never rewritten in place. A stamp that is a hard link to another
/// file must not change that file.
#[test]
fn write_stamp_replaces_the_file_instead_of_writing_through_it() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let precious = outside.path().join("precious");
    fs::write(&precious, "precious bytes").unwrap();
    fs::hard_link(&precious, dir.path().join("CHECKPOINT.json")).unwrap();
    crate::checkpoint::write_stamp(dir.path(), 5, "live").unwrap();
    assert_eq!(fs::read_to_string(&precious).unwrap(), "precious bytes", "the linked file was written through");
    let stamp: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join("CHECKPOINT.json")).unwrap()).unwrap();
    assert_eq!(stamp["reason"], "live", "{stamp}");
}

/// M5: a file swapped for a FIFO or a symlink between the copy's stat of it and its open is refused,
/// not followed and not waited on. The window is a few microseconds wide, so a thread swaps one
/// blob between a regular file and the hostile one as fast as it can while the store is copied
/// thousands of times. A copy that follows the link leaks the target's bytes into the snapshot;
/// one that opens the FIFO blocks for ever.
#[test]
fn a_file_swapped_in_during_the_copy_is_refused_without_hanging() {
    const SECRET: &[u8] = b"TOP-SECRET-OUTSIDE-THE-STORE";
    for kind in ["symlink", "fifo"] {
        let root = tempfile::tempdir().unwrap();
        let store = populated(root.path());
        let scratch = tempfile::tempdir().unwrap();
        let secret = scratch.path().join("secret");
        fs::write(&secret, SECRET).unwrap();
        let victim = first_blob(root.path());
        let master = scratch.path().join("master");
        fs::copy(&victim, &master).unwrap();
        let fifo = scratch.path().join("fifo");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success(), "setup: mkfifo");

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cycles = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (s2, c2, v2, sc, m2, f2) =
            (stop.clone(), cycles.clone(), victim.clone(), scratch.path().to_path_buf(), master.clone(), fifo.clone());
        let flipper = std::thread::spawn(move || {
            let mut n = 0u64;
            while !s2.load(std::sync::atomic::Ordering::SeqCst) {
                n += 1;
                let bad = sc.join(format!("bad-{n}"));
                let made =
                    if kind == "fifo" { fs::hard_link(&f2, &bad) } else { std::os::unix::fs::symlink(&secret, &bad) };
                if made.is_ok() {
                    let _ = fs::rename(&bad, &v2);
                }
                let good = sc.join(format!("good-{n}"));
                if fs::hard_link(&m2, &good).is_ok() {
                    let _ = fs::rename(&good, &v2);
                }
                c2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let (tx, rx) = mpsc::channel();
        let snap_root = tempfile::tempdir().unwrap();
        let snap_base = snap_root.path().to_path_buf();
        let name = victim.file_name().unwrap().to_owned();
        std::thread::spawn(move || {
            let mut leaked = false;
            for i in 0..4000 {
                let snap = snap_base.join(format!("snap-{i}"));
                if store.checkpoint(&snap).is_ok() {
                    leaked |= fs::read(snap.join("store").join("blobs").join(&name))
                        .map(|b| b.starts_with(SECRET))
                        .unwrap_or(false);
                }
                let _ = fs::remove_dir_all(&snap);
                if leaked {
                    break;
                }
            }
            let _ = tx.send(leaked);
        });
        let got = rx.recv_timeout(Duration::from_secs(120));
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        flipper.join().unwrap();
        assert!(cycles.load(std::sync::atomic::Ordering::Relaxed) > 0, "{kind}: test setup: the swapper never ran");
        let leaked = got.unwrap_or_else(|_| panic!("{kind}: the copy hung on a swapped-in file"));
        assert!(!leaked, "{kind}: the symlink target's bytes were copied into the snapshot");
    }
}

/// No log line may carry what a damaged index line holds (ADR-0100 D10): a write, the snapshot
/// check and the boot open name the file and the byte only.
#[test]
fn a_wrongly_typed_object_index_is_reported_by_position_never_by_value() {
    // (the damaged line's JSON, what it must not echo); each carries a right checksum
    let cases = [
        (r#""SENTINEL-value""#, "SENTINEL-value"),
        (r#"{"add":[8675309867]}"#, "8675309867"),
        (r#"{"add":["secret/SENTINEL-path",7]}"#, "SENTINEL-path"),
        (r#"{"SENTINEL-key":["a"]}"#, "SENTINEL-key"),
    ];
    for (json, sentinel) in cases {
        let root = tempfile::tempdir().unwrap();
        let store = populated(root.path());
        let index = root.path().join("objects.log");
        let mut bytes = fs::read(&index).unwrap();
        let at = bytes.len();
        bytes.extend(format!("{:08x} {json}\n", crc32fast::hash(json.as_bytes())).into_bytes());
        fs::write(&index, bytes).unwrap();
        let expected = format!(
            "{} is damaged at byte {at}; the object index cannot be read and the file was left untouched",
            index.display()
        );

        let write = store.put_attrs("docs/new", &BTreeMap::new()).expect_err("a damaged index refuses").to_string();
        assert!(!write.contains(sentinel), "the write error echoes the line");
        assert!(write == expected, "the write error is not the path, the byte and the fixed sentence");

        let check = verify_store_root(root.path()).expect_err("a damaged index fails the check");
        assert!(!check.contains(sentinel), "the snapshot check echoes the line");
        assert!(check == expected, "the check is not the path, the byte and the fixed sentence");

        drop(store);
        let open = FsStore::open(root.path()).err().expect("the boot open refuses").to_string();
        assert!(!open.contains(sentinel), "the open refusal echoes the line");
        assert!(open.contains(&expected), "the open refusal does not name the file and the byte");
        assert!(open.ends_with("then start the host again"), "the open refusal lost its remedy");
    }
}
