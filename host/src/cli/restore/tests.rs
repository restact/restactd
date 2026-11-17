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
    name == "blobs" || name == "state"
}

fn put(root: &Path, name: &str, tag: &str) {
    let p = root.join(name);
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
    for n in STORE_ARTIFACTS {
        put(&data, n, &format!("orig:{n}"));
        put(&staging, n, &format!("snap:{n}"));
    }
    fs::write(data.join(PAGE_TOKEN_KEY_FILE), "orig:key").unwrap();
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

/// What the live artifacts (and the key) hold, by name.
fn live(data: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for n in STORE_ARTIFACTS.iter().chain([PAGE_TOKEN_KEY_FILE].iter()) {
        let p = data.join(n);
        let body = if is_dir_artifact(n) {
            fs::read_to_string(p.join("f"))
        } else {
            fs::read_to_string(&p)
        };
        if let Ok(b) = body {
            out.insert((*n).to_string(), b);
        }
    }
    out
}

fn originals() -> BTreeMap<String, String> {
    let mut m: BTreeMap<String, String> = STORE_ARTIFACTS
        .iter()
        .map(|n| (n.to_string(), format!("orig:{n}")))
        .collect();
    m.insert(PAGE_TOKEN_KEY_FILE.into(), "orig:key".into());
    m
}

fn snapshot() -> BTreeMap<String, String> {
    STORE_ARTIFACTS
        .iter()
        .map(|n| (n.to_string(), format!("snap:{n}")))
        .collect()
}

fn name_of(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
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
            (
                if a.parent() == Some(w.data.as_path()) {
                    'A'
                } else if a.parent() == Some(w.staging.as_path()) {
                    'B'
                } else {
                    '?'
                },
                name_of(a),
            )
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
    let mut want_a: Vec<&str> = STORE_ARTIFACTS
        .iter()
        .copied()
        .chain([PAGE_TOKEN_KEY_FILE])
        .collect();
    let mut got_a = a.clone();
    want_a.sort_unstable();
    got_a.sort_unstable();
    assert_eq!(
        got_a, want_a,
        "phase A moves every artifact and the key aside, each once"
    );
    let b: Vec<&str> = kinds[first_b..].iter().map(|(_, n)| n.as_str()).collect();
    let want_b: Vec<&str> = std::iter::once(FORMAT_FILE)
        .chain(
            STORE_ARTIFACTS
                .iter()
                .copied()
                .filter(|n| *n != FORMAT_FILE),
        )
        .collect();
    assert_eq!(
        b, want_b,
        "phase B installs format.json first, then STORE_ARTIFACTS in their order"
    );
    // And where they land.
    for (from, to) in &log[first_b..] {
        assert_eq!(
            to,
            &w.data.join(name_of(from)),
            "phase B installs onto the live path"
        );
    }
    for (from, to) in &log[..first_b] {
        assert_eq!(
            to,
            &w.previous.join(name_of(from)),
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
        .filter(|(a, _)| a.parent() == Some(w.data.as_path()))
        .collect();
    let moved_back: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, (a, _))| a.parent() == Some(w.previous.as_path()))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        send_back.len(),
        STORE_ARTIFACTS.len(),
        "every installed artifact goes back to staging: {log:?}"
    );
    assert_eq!(
        name_of(&send_back.last().unwrap().0),
        FORMAT_FILE,
        "format.json is the last send-back: {log:?}"
    );
    assert!(
        send_back
            .iter()
            .all(|(_, to)| to.parent() == Some(w.staging.as_path())),
        "send-backs land in staging"
    );
    let last_send = log
        .iter()
        .rposition(|(a, _)| a.parent() == Some(w.data.as_path()))
        .unwrap();
    assert!(
        moved_back.iter().all(|i| *i > last_send),
        "no original comes back before every send-back is done: {log:?}"
    );
    assert_eq!(
        moved_back.len(),
        STORE_ARTIFACTS.len() + 1,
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
/// at the originals. Phase A is 8 renames, so a
/// swap cut off at rename 12 has format.json and two more installed. `None` is a swap that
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

// ---- ADR-0173 D3: the identity key and its id ----------------------------------------------------

/// A data directory holding only `identity.key` (a key placed before a restore) is still empty enough.
#[test]
fn a_data_dir_holding_only_the_identity_key_is_accepted() {
    let t = tempfile::tempdir().unwrap();
    // Control: an unknown entry is refused, so the acceptance below is of the key and not of any file.
    fs::write(t.path().join("stray.txt"), "x").unwrap();
    assert!(check_data_dir_contents(t.path()).is_err(), "control: an unknown entry is refused");
    fs::remove_file(t.path().join("stray.txt")).unwrap();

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
    fs::write(w.data.join("identity.key-id"), "orig:key-id").unwrap();
    fs::write(w.staging.join("identity.key-id"), "snap:key-id").unwrap();

    let mut rename = |a: &Path, b: &Path| fs::rename(a, b);
    swap(&w.data, &w.staging, &w.previous, &mut rename).unwrap();

    assert_eq!(fs::read_to_string(w.data.join("identity.key-id")).unwrap(), "snap:key-id", "the snapshot's key id is installed");
    assert_eq!(fs::read_to_string(w.data.join("identity.key")).unwrap(), "live:identity-key", "the live key stays in place");
    assert!(!w.previous.join("identity.key").exists(), "and is not moved aside with the artifacts");
}

/// The snapshot's identity mode replaces the live one, so a restored store reads under the mode its data was written under.
#[test]
fn the_snapshots_identity_mode_is_installed() {
    let w = world();
    fs::write(w.data.join("identity.mode"), "pairwise").unwrap();
    fs::write(w.staging.join("identity.mode"), "real").unwrap();

    let mut rename = |a: &Path, b: &Path| fs::rename(a, b);
    swap(&w.data, &w.staging, &w.previous, &mut rename).unwrap();

    assert_eq!(fs::read_to_string(w.data.join("identity.mode")).unwrap(), "real", "the snapshot's mode is installed");
}
