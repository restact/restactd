//! The replay guard file in a snapshot: a checkpoint carries it and a restore installs it
//! (ADR-0161 D21, ADR-0125 D3).

use std::path::Path;
use std::sync::Arc;

use super::*;
use crate::shared_state::SharedState;
use crate::webhook_replay::{Retention, WebhookClaim};
use crate::tests::webhook_replay_tests::{cfg, id, open_fs, owner, ManualClock, LOG, T0};

const RET: Retention = Retention::Until(T0 + 600);

fn store_root(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    drop(crate::store::FsStore::open(p).unwrap());
}

fn accept(g: &Arc<dyn SharedState>, n: u8) {
    match g.webhook_claim(&id(n), &owner(0), RET) {
        WebhookClaim::Claimed(t) => assert!(g.webhook_accept(&id(n), &t)),
        other => panic!("claim {n}: {other:?}"),
    }
}

fn answer(root: &Path, clock: &Arc<ManualClock>, n: u8) -> WebhookClaim {
    let g = open_fs(root, clock, cfg(100, None));
    g.webhook_claim(&id(n), &owner(0), RET)
}

#[test]
fn a_checkpoint_and_restore_round_trip_carries_an_accepted_identity() {
    let t = tempfile::tempdir().unwrap();
    let (src, snap, dst) = (t.path().join("src"), t.path().join("snap"), t.path().join("dst"));
    let clock = ManualClock::new();
    store_root(&src);
    {
        let g = open_fs(&src, &clock, cfg(100, None));
        accept(&g, 1);
    }
    copy_store_root(&src, &snap).unwrap();
    assert!(snap.join(LOG).is_file(), "the snapshot carries the guard file");
    std::fs::create_dir_all(&dst).unwrap();
    restore_locked(&dst, &snap, &snap).map_err(|_| "restore failed").unwrap();
    assert!(matches!(answer(&dst, &clock, 1), WebhookClaim::Accepted), "the restored guard knows the identity");
}

#[test]
fn restoring_an_older_snapshot_forgets_a_later_identity() {
    let t = tempfile::tempdir().unwrap();
    let (live, snap) = (t.path().join("live"), t.path().join("snap"));
    let clock = ManualClock::new();
    store_root(&live);
    {
        let g = open_fs(&live, &clock, cfg(100, None));
        accept(&g, 1);
    }
    copy_store_root(&live, &snap).unwrap();
    {
        let g = open_fs(&live, &clock, cfg(100, None));
        accept(&g, 2);
    }
    restore_locked(&live, &snap, &snap).map_err(|_| "restore failed").unwrap();
    assert!(matches!(answer(&live, &clock, 1), WebhookClaim::Accepted));
    assert!(matches!(answer(&live, &clock, 2), WebhookClaim::Claimed(_)), "an identity accepted after the snapshot is forgotten");
}

#[test]
fn restoring_a_snapshot_without_a_guard_file_restores_an_empty_guard() {
    let t = tempfile::tempdir().unwrap();
    let (live, snap) = (t.path().join("live"), t.path().join("snap"));
    let clock = ManualClock::new();
    store_root(&live);
    store_root(&snap);
    assert!(!snap.join(LOG).exists(), "the snapshot has no guard file");
    {
        let g = open_fs(&live, &clock, cfg(100, None));
        accept(&g, 1);
    }
    restore_locked(&live, &snap, &snap).map_err(|_| "restore failed").unwrap();
    assert!(matches!(answer(&live, &clock, 1), WebhookClaim::Claimed(_)), "the live guard was replaced by the empty one");
}

/// An operator reset wipes the store, then the data directory is restored; the identity accepted
/// before either is still refused, so a redeployed route with the same secret rejects the old delivery.
#[test]
fn an_accepted_identity_survives_an_operator_reset_and_a_restore() {
    let t = tempfile::tempdir().unwrap();
    let (live, snap) = (t.path().join("live"), t.path().join("snap"));
    let clock = ManualClock::new();
    store_root(&live);
    {
        let g = open_fs(&live, &clock, cfg(100, None));
        accept(&g, 1);
    }
    copy_store_root(&live, &snap).unwrap();
    let store = crate::store::FsStore::open(&live).unwrap();
    crate::store::Store::wipe_all(&store).unwrap();
    drop(store);
    assert!(matches!(answer(&live, &clock, 1), WebhookClaim::Accepted), "the reset alone keeps the identity");
    restore_locked(&live, &snap, &snap).map_err(|_| "restore failed").unwrap();
    assert!(matches!(answer(&live, &clock, 1), WebhookClaim::Accepted), "the reset and the restore keep it");
}
