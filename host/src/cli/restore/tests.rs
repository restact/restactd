//! The restore's own steps, driven through an injectable rename (restact#522 round 2, I-1).
//!
//! The seam these tests need, which the implementation adds with no change in behaviour (the real
//! call is `std::fs::rename`):
//!
//! ```ignore
//! type Rename<'a> = &'a mut dyn FnMut(&Path, &Path) -> std::io::Result<()>;
//! fn swap(data: &Path, staging: &Path, previous: &Path, rename: Rename) -> Result<(), String>;
//! fn roll_back(data: &Path, marker: &Marker, rename: Rename) -> Result<(), String>;
//! fn recover(data: &Path, rename: Rename) -> Result<(), Failure>;
//! ```
//!
//! `swap` is phase A then phase B (it creates `previous` itself, as the code does today); every
//! rename the three functions make goes through `rename`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::*;

const TS: &str = "1000000000";

fn is_dir_artifact(name: &str) -> bool {
    name == "store/blobs" || name == "store/state"
}

fn put(root: &Path, name: &str, tag: &str) {
    let p = root.join(name);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    if is_dir_artifact(name) {
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("f"), tag).unwrap();
    } else {
        fs::write(p, tag).unwrap();
    }
}

struct World {
    _t: tempfile::TempDir,
    data: PathBuf,
    staging: PathBuf,
    previous: PathBuf,
}

/// A data directory holding originals (`orig:<name>`, plus a page-token key) and a verified staged
/// snapshot (`snap:<name>`), with the marker written: the state right before phase A.
fn world() -> World {
    let t = tempfile::tempdir().unwrap();
    let data = t.path().join("data");
    fs::create_dir(&data).unwrap();
    let staging = data.join(format!("{STAGING_PREFIX}{TS}"));
    let previous = data.join(format!("{PRE_PREFIX}{TS}"));
    fs::create_dir(&staging).unwrap();
    for n in &replaced() {
        put(&data, n, &format!("orig:{n}"));
        put(&staging, n, &format!("snap:{n}"));
    }
    fs::write(data.join(in_store(PAGE_TOKEN_KEY_FILE)), "orig:key").unwrap();
    fs::write(data.join(RESTORE_MARKER), format!(r#"{{"ts":"{TS}","from":"/nowhere"}}"#)).unwrap();
    World { _t: t, data, staging, previous }
}

/// What the live artifacts (and the key) hold, by path under the data directory.
fn live(data: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for n in &moved_aside() {
        let p = data.join(n);
        let body = if is_dir_artifact(n) { fs::read_to_string(p.join("f")) } else { fs::read_to_string(&p) };
        if let Ok(b) = body {
            out.insert(n.clone(), b);
        }
    }
    out
}

fn originals() -> BTreeMap<String, String> {
    let mut m: BTreeMap<String, String> = replaced().into_iter().map(|n| (n.clone(), format!("orig:{n}"))).collect();
    m.insert(in_store(PAGE_TOKEN_KEY_FILE), "orig:key".into());
    m
}

fn snapshot() -> BTreeMap<String, String> {
    replaced().into_iter().map(|n| (n.clone(), format!("snap:{n}"))).collect()
}

/// `p` relative to `base`: the artifact's path under the data directory.
fn rel(p: &Path, base: &Path) -> String {
    p.strip_prefix(base).unwrap().to_string_lossy().into_owned()
}

/// Whether `p` is a live artifact path, as opposed to one in staging or in the pre-restore directory.
fn is_live(p: &Path, w: &World) -> bool {
    p.starts_with(&w.data) && !p.starts_with(&w.staging) && !p.starts_with(&w.previous)
}

/// Phase A, phase B and the rollback's two moves, as the real code orders them.
#[test]
fn phase_a_precedes_phase_b_and_format_json_is_installed_first() {
    let w = world();
    let mut log: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut rn = |a: &Path, b: &Path| {
        log.push((a.to_path_buf(), b.to_path_buf()));
        fs::rename(a, b)
    };
    assert!(swap(&w.data, &w.staging, &w.previous, &mut rn).is_ok(), "a swap with no failure succeeds");
    let kinds: Vec<(char, String)> = log
        .iter()
        .map(|(a, _)| {
            if is_live(a, &w) {
                ('A', rel(a, &w.data))
            } else if a.starts_with(&w.staging) {
                ('B', rel(a, &w.staging))
            } else {
                ('?', String::new())
            }
        })
        .collect();
    assert!(
        kinds.iter().all(|(k, _)| *k != '?'),
        "every rename is a move out of the data directory or out of staging: {kinds:?}"
    );
    let first_b = kinds.iter().position(|(k, _)| *k == 'B').expect("phase B ran");
    assert!(
        kinds[..first_b].iter().all(|(k, _)| *k == 'A') && kinds[first_b..].iter().all(|(k, _)| *k == 'B'),
        "all of phase A before any of phase B: {kinds:?}"
    );
    let a: Vec<&str> = kinds[..first_b].iter().map(|(_, n)| n.as_str()).collect();
    let mut want_a: Vec<String> = moved_aside();
    let mut got_a: Vec<String> = a.iter().map(|n| n.to_string()).collect();
    want_a.sort_unstable();
    got_a.sort_unstable();
    assert_eq!(got_a, want_a, "phase A moves every artifact and the key aside, each once");
    let b: Vec<&str> = kinds[first_b..].iter().map(|(_, n)| n.as_str()).collect();
    let want_b: Vec<String> = install_order();
    assert_eq!(b, want_b, "phase B installs store/format.json first, then the other artifacts in their order");
    // And where they land.
    for (from, to) in &log[first_b..] {
        assert_eq!(to, &w.data.join(rel(from, &w.staging)), "phase B installs onto the live path");
    }
    for (from, to) in &log[..first_b] {
        assert_eq!(to, &w.previous.join(rel(from, &w.data)), "phase A moves into pre-restore-<ts>");
    }
    assert_eq!(live(&w.data), snapshot(), "the snapshot is installed");
}

/// The rollback from a finished phase B: every installed artifact goes back to staging with
/// `format.json` last, and only then do the originals come back.
#[test]
fn the_rollback_sends_format_json_back_last_and_restores_the_originals() {
    let w = world();
    let mut real = |a: &Path, b: &Path| fs::rename(a, b);
    assert!(swap(&w.data, &w.staging, &w.previous, &mut real).is_ok());
    let mut log: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut rn = |a: &Path, b: &Path| {
        log.push((a.to_path_buf(), b.to_path_buf()));
        fs::rename(a, b)
    };
    assert!(roll_back(&w.data, &Marker { ts: TS.into() }, &mut rn).is_ok());
    let send_back: Vec<&(PathBuf, PathBuf)> = log.iter().filter(|(a, _)| is_live(a, &w)).collect();
    let moved_back: Vec<usize> =
        log.iter().enumerate().filter(|(_, (a, _))| a.starts_with(&w.previous)).map(|(i, _)| i).collect();
    assert_eq!(send_back.len(), replaced().len(), "every installed artifact goes back to staging: {log:?}");
    assert_eq!(
        rel(&send_back.last().unwrap().0, &w.data),
        in_store(FORMAT_FILE),
        "format.json is the last send-back: {log:?}"
    );
    assert!(send_back.iter().all(|(_, to)| to.starts_with(&w.staging)), "send-backs land in staging");
    let last_send = log.iter().rposition(|(a, _)| is_live(a, &w)).unwrap();
    assert!(
        moved_back.iter().all(|i| *i > last_send),
        "no original comes back before every send-back is done: {log:?}"
    );
    assert_eq!(moved_back.len(), replaced().len() + 1, "the originals and the key come back");
    assert_eq!(live(&w.data), originals());
    assert!(
        !w.data.join(RESTORE_MARKER).exists() && !w.staging.exists(),
        "the marker and staging are removed after the originals are back"
    );
}

/// A rename that fails (and every one after it, as a dead process would) at call `n`.
fn dying_at(n: usize, calls: std::rc::Rc<std::cell::Cell<usize>>) -> impl FnMut(&Path, &Path) -> io::Result<()> {
    move |a, b| {
        let c = calls.get() + 1;
        calls.set(c);
        if c >= n {
            return Err(io::Error::other("injected crash"));
        }
        fs::rename(a, b)
    }
}

/// Stop at every rename of the swap, then run recovery: the originals are back, whole. A swap that
/// is not stopped installs the snapshot whole.
#[test]
#[allow(clippy::explicit_counter_loop)]
fn a_swap_stopped_at_any_rename_recovers_to_the_originals_or_installs_the_snapshot() {
    let mut stopped = 0;
    for n in 1..60 {
        let w = world();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut rn = dying_at(n, calls.clone());
        if swap(&w.data, &w.staging, &w.previous, &mut rn).is_ok() {
            assert_eq!(live(&w.data), snapshot(), "an unstopped swap installs the snapshot whole (n={n})");
            assert!(stopped >= 15, "the loop stopped the swap at every one of its renames first (stopped {stopped})");
            return;
        }
        stopped += 1;
        let mut real = |a: &Path, b: &Path| fs::rename(a, b);
        let r = recover(&w.data, &mut real);
        assert!(r.is_ok(), "recovery after a stop at rename {n}: {:?}", r.err().map(|f| f.msg));
        assert_eq!(live(&w.data), originals(), "originals intact after a stop at rename {n}");
        assert!(!w.data.join(RESTORE_MARKER).exists(), "the marker is gone (n={n})");
        assert!(!w.staging.exists(), "staging is gone (n={n})");
    }
    panic!("the swap never completed in 60 renames");
}

/// A recovery that is itself stopped at any of its renames, run again from the same marker, ends
/// at the originals. Phase A is 9 renames (the seven store artifacts, the replay log and the key), so a
/// swap cut off at rename 12 has `store/format.json` and one more installed. `None` is a swap that
/// completed with the marker not yet removed.
#[test]
fn a_recovery_stopped_at_any_rename_runs_again_to_the_originals() {
    for swap_stop in [Some(3), Some(9), Some(12), Some(15), None] {
        for m in 1..60 {
            let w = world();
            match swap_stop {
                Some(n) => {
                    let mut s = dying_at(n, std::rc::Rc::new(std::cell::Cell::new(0)));
                    assert!(
                        swap(&w.data, &w.staging, &w.previous, &mut s).is_err(),
                        "setup: the swap is stopped at rename {n}"
                    );
                }
                None => {
                    let mut real = |a: &Path, b: &Path| fs::rename(a, b);
                    swap(&w.data, &w.staging, &w.previous, &mut real).unwrap();
                    assert!(w.data.join(RESTORE_MARKER).exists(), "setup: the marker is still there");
                }
            }
            let mut rn = dying_at(m, std::rc::Rc::new(std::cell::Cell::new(0)));
            if recover(&w.data, &mut rn).is_ok() {
                assert_eq!(
                    live(&w.data),
                    originals(),
                    "an unstopped recovery restores the originals (swap {swap_stop:?})"
                );
                break;
            }
            let mut real = |a: &Path, b: &Path| fs::rename(a, b);
            let r = recover(&w.data, &mut real);
            assert!(
                r.is_ok(),
                "the second recovery (swap {swap_stop:?}, stopped at {m}): {:?}",
                r.err().map(|f| f.msg)
            );
            assert_eq!(live(&w.data), originals(), "originals intact (swap {swap_stop:?}, recovery stopped at {m})");
            assert!(!w.data.join(RESTORE_MARKER).exists() && !w.staging.exists());
        }
    }
}

// ---- ADR-0173 D3: the identity key and its id ----------------------------------------------------

/// A data directory holding only `identity.key` (a key placed before a restore) is still empty enough, and a
/// `store/` holding it is not: the key lives beside `store/`.
#[test]
fn a_data_dir_holding_only_the_identity_key_is_accepted() {
    let t = tempfile::tempdir().unwrap();
    let store = t.path().join(STORE_SUBDIR);
    fs::create_dir(&store).unwrap();
    // Control: an unknown entry is refused, so the acceptance below is of the key and not of any file.
    fs::write(store.join("stray.txt"), "x").unwrap();
    assert!(check_data_dir_contents(t.path()).is_err(), "control: an unknown entry is refused");
    fs::remove_file(store.join("stray.txt")).unwrap();
    fs::write(store.join("identity.key"), [7u8; 32]).unwrap();
    assert!(check_data_dir_contents(t.path()).is_err(), "a key inside store/ is not where the host reads it");
    fs::remove_file(store.join("identity.key")).unwrap();

    fs::write(t.path().join("identity.key"), [7u8; 32]).unwrap();
    if let Err(f) = check_data_dir_contents(t.path()) {
        panic!("a directory holding only identity.key must be accepted: {}", f.msg);
    }
}

/// The snapshot's key id replaces the live one; the live key is neither moved aside nor replaced.
#[test]
fn the_snapshots_key_id_is_installed_and_the_live_key_is_kept() {
    let w = world();
    fs::write(w.data.join("identity.key"), "live:identity-key").unwrap();
    fs::write(w.data.join(in_store("identity.key-id")), "orig:key-id").unwrap();
    fs::write(w.staging.join(in_store("identity.key-id")), "snap:key-id").unwrap();

    let mut rename = |a: &Path, b: &Path| fs::rename(a, b);
    swap(&w.data, &w.staging, &w.previous, &mut rename).unwrap();

    assert_eq!(
        fs::read_to_string(w.data.join(in_store("identity.key-id"))).unwrap(),
        "snap:key-id",
        "the snapshot's key id is installed"
    );
    assert_eq!(
        fs::read_to_string(w.data.join("identity.key")).unwrap(),
        "live:identity-key",
        "the live key stays in place"
    );
    assert!(!w.previous.join("identity.key").exists(), "and is not moved aside with the artifacts");
}

/// A snapshot that holds a key (at its root and under `store/`) never gives it to the restored tree: the live key
/// stays, and no copy of the snapshot's key lands anywhere.
#[test]
fn a_key_in_a_snapshot_is_never_restored_over_the_live_key() {
    let t = tempfile::tempdir().unwrap();
    let (live, snap) = (t.path().join("live"), t.path().join("snap"));
    for d in [&live, &snap] {
        fs::create_dir_all(d).unwrap();
        drop(crate::store::FsStore::open(fs_store_root(d)).unwrap());
    }
    fs::write(live.join("identity.key"), [1u8; 32]).unwrap();
    fs::write(snap.join("identity.key"), [2u8; 32]).unwrap();
    fs::write(snap.join(STORE_SUBDIR).join("identity.key"), [2u8; 32]).unwrap();

    restore_locked(&live, &snap, &snap).map_err(|f| f.msg).unwrap();

    assert_eq!(fs::read(live.join("identity.key")).unwrap(), vec![1u8; 32], "the live key stays in place");
    assert!(!live.join(STORE_SUBDIR).join("identity.key").exists(), "no key lands in the restored store/");
    let mut stack = vec![live.clone()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == "identity.key") {
                assert_eq!(fs::read(&p).unwrap(), vec![1u8; 32], "{} holds the snapshot's key", p.display());
            }
        }
    }
}

/// The directories a step flushes, in order among the renames it makes: the artifacts live under
/// `store/`, so the barriers must flush `store/` (and the pre-restore `store/`), not only their
/// grandparents (ADR-0125 D3).
fn traced_rename() -> impl FnMut(&Path, &Path) -> io::Result<()> {
    |a: &Path, b: &Path| {
        crate::store::sync_trace::note(format!("rename {} {}", a.display(), b.display()));
        fs::rename(a, b)
    }
}

fn position(trace: &[String], pred: impl Fn(&str) -> bool) -> Option<usize> {
    trace.iter().position(|e| pred(e))
}

fn last_position(trace: &[String], pred: impl Fn(&str) -> bool) -> Option<usize> {
    trace.iter().rposition(|e| pred(e))
}

#[test]
fn swap_flushes_the_store_directories_between_the_phases_and_after_phase_b() {
    let w = world();
    let sync_of = |p: &Path| format!("sync {}", p.display());
    let (live_store, prev_store, staged_store) =
        (w.data.join(STORE_SUBDIR), w.previous.join(STORE_SUBDIR), w.staging.join(STORE_SUBDIR));
    crate::store::sync_trace::start();
    let mut rn = traced_rename();
    swap(&w.data, &w.staging, &w.previous, &mut rn).unwrap();
    let trace = crate::store::sync_trace::take();
    let from_staging = |e: &str| {
        e.starts_with("rename ")
            && e.contains(&format!("{}/", w.staging.display()))
            && e.contains(&format!(" {}/", w.data.display()))
    };
    let last_out =
        last_position(&trace, |e| e.starts_with("rename ") && e.contains(&format!(" {}/", w.previous.display())))
            .expect("phase A renames");
    let first_in = position(&trace, from_staging).expect("phase B renames");
    assert!(last_out < first_in, "phase A precedes phase B: {trace:?}");
    for dir in [&live_store, &prev_store] {
        let at = position(&trace, |e| e == sync_of(dir))
            .unwrap_or_else(|| panic!("{} is flushed: {trace:?}", dir.display()));
        assert!(
            last_out < at && at < first_in,
            "{} is flushed after the moves out and before the first move in: {trace:?}",
            dir.display()
        );
    }
    let last_in = last_position(&trace, from_staging).unwrap();
    for dir in [&live_store, &staged_store] {
        let at = last_position(&trace, |e| e == sync_of(dir)).unwrap();
        assert!(at > last_in, "{} is flushed after phase B: {trace:?}", dir.display());
    }
}

#[test]
fn the_rollback_flushes_the_store_directories_before_it_drops_the_marker() {
    let w = world();
    let mut real = |a: &Path, b: &Path| fs::rename(a, b);
    swap(&w.data, &w.staging, &w.previous, &mut real).unwrap();
    let sync_of = |p: &Path| format!("sync {}", p.display());
    crate::store::sync_trace::start();
    let mut rn = traced_rename();
    roll_back(&w.data, &Marker { ts: TS.into() }, &mut rn).unwrap();
    let trace = crate::store::sync_trace::take();
    let data_flush = position(&trace, |e| e == sync_of(&w.data)).expect("the data directory is flushed");
    let last_rename = last_position(&trace, |e| e.starts_with("rename ")).expect("the rollback renames");
    for dir in [w.data.join(STORE_SUBDIR), w.previous.join(STORE_SUBDIR)] {
        let at = position(&trace, |e| e == sync_of(&dir))
            .unwrap_or_else(|| panic!("{} is flushed: {trace:?}", dir.display()));
        assert!(
            last_rename < at && at < data_flush,
            "{} is flushed after the last rename and before the marker's removal: {trace:?}",
            dir.display()
        );
    }
}

#[test]
fn the_rollback_flushes_a_linked_store_directory_too() {
    let w = world();
    let mut real = |a: &Path, b: &Path| fs::rename(a, b);
    swap(&w.data, &w.staging, &w.previous, &mut real).unwrap();
    let elsewhere = w._t.path().join("elsewhere");
    fs::rename(w.data.join(STORE_SUBDIR), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, w.data.join(STORE_SUBDIR)).unwrap();
    crate::store::sync_trace::start();
    let mut rn = traced_rename();
    roll_back(&w.data, &Marker { ts: TS.into() }, &mut rn).unwrap();
    let trace = crate::store::sync_trace::take();
    let linked = format!("sync {}", w.data.join(STORE_SUBDIR).display());
    assert!(trace.contains(&linked), "the linked store/ is flushed through the link: {trace:?}");
}

/// The snapshot's identity mode replaces the live one, so a restored store reads under the mode its data was written under.
#[test]
fn the_snapshots_identity_mode_is_installed() {
    let w = world();
    fs::write(w.data.join(in_store("identity.mode")), "pairwise").unwrap();
    fs::write(w.staging.join(in_store("identity.mode")), "real").unwrap();

    let mut rename = |a: &Path, b: &Path| fs::rename(a, b);
    swap(&w.data, &w.staging, &w.previous, &mut rename).unwrap();

    assert_eq!(
        fs::read_to_string(w.data.join(in_store("identity.mode"))).unwrap(),
        "real",
        "the snapshot's mode is installed"
    );
}

/// A snapshot without a mode (one taken before the mode was recorded) installs none: the live record moves aside and
/// the restored store is unrecorded, so the next boot writes the configured mode.
#[test]
fn a_snapshot_without_an_identity_mode_leaves_the_restored_store_unrecorded() {
    let w = world();
    fs::write(w.data.join(in_store("identity.mode")), "real").unwrap();
    fs::remove_file(w.staging.join(in_store("identity.mode"))).unwrap();
    assert!(!w.staging.join(in_store("identity.mode")).exists(), "precondition: the snapshot holds no mode");

    let mut rename = |a: &Path, b: &Path| fs::rename(a, b);
    swap(&w.data, &w.staging, &w.previous, &mut rename).unwrap();

    assert!(
        !w.data.join(in_store("identity.mode")).exists(),
        "the live record is not kept over a snapshot that has none"
    );
    assert_eq!(
        fs::read_to_string(w.previous.join(in_store("identity.mode"))).unwrap(),
        "real",
        "the live record moved aside with the other artifacts"
    );
}

/// The list is no artifact of the swap: a restore puts it in only where there is none, and a rollback leaves it.
#[test]
fn the_list_is_never_replaced_and_a_rollback_leaves_it() {
    let mut rename = |a: &Path, b: &Path| fs::rename(a, b);
    for (before, after) in [(None, "snap"), (Some("live"), "live")] {
        let w = world();
        let list = w.data.join(LIST_FILE);
        if let Some(text) = before {
            fs::write(&list, text).unwrap();
        }
        fs::write(w.staging.join(LIST_FILE), "snap").unwrap();

        swap(&w.data, &w.staging, &w.previous, &mut rename).unwrap();
        install_list(&w.data, &w.staging, &mut rename).unwrap();
        assert_eq!(fs::read_to_string(&list).unwrap(), after);

        roll_back(&w.data, &Marker { ts: TS.into() }, &mut rename).unwrap();
        assert_eq!(fs::read_to_string(&list).unwrap(), after, "the rollback leaves it");
        assert_eq!(live(&w.data), originals());
    }
}
