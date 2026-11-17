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
    fs::write(
        data.join(RESTORE_MARKER),
        format!(r#"{{"ts":"{TS}","from":"/nowhere"}}"#),
    )
    .unwrap();
    World {
        _t: t,
        data,
        staging,
        previous,
    }
}

/// What the live artifacts (and the key) hold, by path under the data directory.
fn live(data: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for n in &moved_aside() {
        let p = data.join(n);
        let body = if is_dir_artifact(n) {
            fs::read_to_string(p.join("f"))
        } else {
            fs::read_to_string(&p)
        };
        if let Ok(b) = body {
            out.insert(n.clone(), b);
        }
    }
    out
}

fn originals() -> BTreeMap<String, String> {
    let mut m: BTreeMap<String, String> = replaced()
        .into_iter()
        .map(|n| (n.clone(), format!("orig:{n}")))
        .collect();
    m.insert(in_store(PAGE_TOKEN_KEY_FILE), "orig:key".into());
    m
}

fn snapshot() -> BTreeMap<String, String> {
    replaced()
        .into_iter()
        .map(|n| (n.clone(), format!("snap:{n}")))
        .collect()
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
    assert!(
        swap(&w.data, &w.staging, &w.previous, &mut rn).is_ok(),
        "a swap with no failure succeeds"
    );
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
    let first_b = kinds
        .iter()
        .position(|(k, _)| *k == 'B')
        .expect("phase B ran");
    assert!(
        kinds[..first_b].iter().all(|(k, _)| *k == 'A')
            && kinds[first_b..].iter().all(|(k, _)| *k == 'B'),
        "all of phase A before any of phase B: {kinds:?}"
    );
    let a: Vec<&str> = kinds[..first_b].iter().map(|(_, n)| n.as_str()).collect();
    let mut want_a: Vec<String> = moved_aside();
    let mut got_a: Vec<String> = a.iter().map(|n| n.to_string()).collect();
    want_a.sort_unstable();
    got_a.sort_unstable();
    assert_eq!(
        got_a, want_a,
        "phase A moves every artifact and the key aside, each once"
    );
    let b: Vec<&str> = kinds[first_b..].iter().map(|(_, n)| n.as_str()).collect();
    let want_b: Vec<String> = install_order();
    assert_eq!(
        b, want_b,
        "phase B installs store/format.json first, then the other artifacts in their order"
    );
    // And where they land.
    for (from, to) in &log[first_b..] {
        assert_eq!(
            to,
            &w.data.join(rel(from, &w.staging)),
            "phase B installs onto the live path"
        );
    }
    for (from, to) in &log[..first_b] {
        assert_eq!(
            to,
            &w.previous.join(rel(from, &w.data)),
            "phase A moves into pre-restore-<ts>"
        );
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
    let send_back: Vec<&(PathBuf, PathBuf)> = log
        .iter()
        .filter(|(a, _)| is_live(a, &w))
        .collect();
    let moved_back: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, (a, _))| a.starts_with(&w.previous))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        send_back.len(),
        replaced().len(),
        "every installed artifact goes back to staging: {log:?}"
    );
    assert_eq!(
        rel(&send_back.last().unwrap().0, &w.data),
        in_store(FORMAT_FILE),
        "format.json is the last send-back: {log:?}"
    );
    assert!(
        send_back
            .iter()
            .all(|(_, to)| to.starts_with(&w.staging)),
        "send-backs land in staging"
    );
    let last_send = log
        .iter()
        .rposition(|(a, _)| is_live(a, &w))
        .unwrap();
    assert!(
        moved_back.iter().all(|i| *i > last_send),
        "no original comes back before every send-back is done: {log:?}"
    );
    assert_eq!(
        moved_back.len(),
        replaced().len() + 1,
        "the originals and the key come back"
    );
    assert_eq!(live(&w.data), originals());
    assert!(
        !w.data.join(RESTORE_MARKER).exists() && !w.staging.exists(),
        "the marker and staging are removed after the originals are back"
    );
}

/// A rename that fails (and every one after it, as a dead process would) at call `n`.
fn dying_at(
    n: usize,
    calls: std::rc::Rc<std::cell::Cell<usize>>,
) -> impl FnMut(&Path, &Path) -> io::Result<()> {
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
            assert_eq!(
                live(&w.data),
                snapshot(),
                "an unstopped swap installs the snapshot whole (n={n})"
            );
            assert!(
                stopped >= 15,
                "the loop stopped the swap at every one of its renames first (stopped {stopped})"
            );
            return;
        }
        stopped += 1;
        let mut real = |a: &Path, b: &Path| fs::rename(a, b);
        let r = recover(&w.data, &mut real);
        assert!(
            r.is_ok(),
            "recovery after a stop at rename {n}: {:?}",
            r.err().map(|f| f.msg)
        );
        assert_eq!(
            live(&w.data),
            originals(),
            "originals intact after a stop at rename {n}"
        );
        assert!(
            !w.data.join(RESTORE_MARKER).exists(),
            "the marker is gone (n={n})"
        );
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
                    assert!(
                        w.data.join(RESTORE_MARKER).exists(),
                        "setup: the marker is still there"
                    );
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
            assert_eq!(
                live(&w.data),
                originals(),
                "originals intact (swap {swap_stop:?}, recovery stopped at {m})"
            );
            assert!(!w.data.join(RESTORE_MARKER).exists() && !w.staging.exists());
        }
    }
}
