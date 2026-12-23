//! `Store::put_delete_batch` (restactd#2234, ADR-0046): a batch of writes and deletions is one unit. A delete moves the
//! owner's object count and stored bytes and the blob reference as `delete_attrs` does, a refused batch leaves
//! every row, the listing, the counts and the references as they were (ADR-0184), and the trait default stays
//! best-effort.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::store::{sha256_hex, Attrs, BlobPin, FsStore, MemStore, Store};

fn owned(owner: &str, v: &str) -> Attrs {
    Attrs::from([("$owner".to_string(), owner.into()), ("v".to_string(), v.into())])
}

fn blob_row(owner: &str, sha: &str, size: usize) -> Attrs {
    Attrs::from([
        ("$owner".to_string(), owner.into()),
        ("$blob".to_string(), sha.into()),
        ("$blob-size".to_string(), size.into()),
        ("$blob-type".to_string(), "application/octet-stream".into()),
    ])
}

fn writes(items: &[(&str, Attrs)]) -> Vec<(String, Attrs)> {
    items.iter().map(|(k, a)| (k.to_string(), a.clone())).collect()
}

fn gone(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

const A: &str = "bd/a";
const B: &str = "bd/b";
const C: &str = "bd/c";
const N: &str = "bd/n";

fn listed(s: &dyn Store) -> Vec<String> {
    let mut l = s.list_objects().unwrap();
    l.sort();
    l
}

fn tally(s: &dyn Store, owner: &str) -> (u64, u64) {
    (s.owner_object_count(owner).unwrap(), s.owner_stored_bytes(owner).unwrap())
}

/// The cells every in-tree store answers alike.
fn cases(s: &dyn Store, label: &str) {
    for k in [A, B, C] {
        s.put_attrs(k, &owned("alice", "old")).unwrap();
    }
    assert_eq!(tally(s, "alice").0, 3, "[{label}] seeded");
    let before = tally(s, "alice");

    // A deletion beside a write lands whole: the row is gone and unlisted, the write is in place, the count falls.
    s.put_delete_batch(&writes(&[(N, owned("alice", "new"))]), &gone(&[A])).unwrap();
    assert!(s.get_attrs(A).unwrap().is_empty(), "[{label}] the deleted row is gone");
    assert_eq!(listed(s), vec![B.to_string(), C.to_string(), N.to_string()], "[{label}] and unlisted");
    assert_eq!(s.get_attrs(N).unwrap().get("v"), Some(&"new".into()), "[{label}] the write landed");
    assert_eq!(tally(s, "alice").0, before.0, "[{label}] one in, one out: the count is where it was");

    // A path that was never stored is a no-op, as for `delete_attrs`.
    s.put_delete_batch(&[], &gone(&["bd/never"])).unwrap();
    assert_eq!(listed(s).len(), 3, "[{label}] an absent path deletes nothing");

    // A path named in both ends deleted.
    s.put_delete_batch(&writes(&[(B, owned("alice", "again"))]), &gone(&[B])).unwrap();
    assert!(s.get_attrs(B).unwrap().is_empty(), "[{label}] write then delete of one path leaves it deleted");
    assert_eq!(tally(s, "alice").0, 2, "[{label}] and counted out");

    // Only deletions.
    s.put_delete_batch(&[], &gone(&[C, N])).unwrap();
    assert!(listed(s).is_empty(), "[{label}] nothing left");
    assert_eq!(tally(s, "alice"), (0, 0), "[{label}] the owner's count and bytes are back to nothing");
}

fn bd_mem_and_fs_agree_on_a_batch_with_deletions() {
    cases(&MemStore::new(), "mem");
    let dir = tempfile::tempdir().unwrap();
    cases(&FsStore::open(crate::store::fs_store_root(dir.path())).unwrap(), "fs");
}

/// The object-count cap judges the batch's net change: a deletion makes room for a creation in the same batch.
fn bd_a_deletion_makes_room_for_a_creation_in_the_same_batch() {
    let dir = tempfile::tempdir().unwrap();
    let stores: Vec<(&str, Box<dyn Store>)> = vec![
        ("mem", Box::new(MemStore::with_object_cap(Some(2)))),
        ("fs", Box::new(FsStore::open_with_object_cap(dir.path(), Some(2)).unwrap())),
    ];
    for (label, s) in stores {
        s.put_attrs(A, &owned("alice", "old")).unwrap();
        s.put_attrs(B, &owned("alice", "old")).unwrap();
        assert!(s.put_attrs_batch(&writes(&[(N, owned("alice", "x"))])).is_err(), "[{label}] control: at the cap");
        s.put_delete_batch(&writes(&[(N, owned("alice", "x"))]), &gone(&[A])).unwrap();
        assert_eq!(tally(&*s, "alice").0, 2, "[{label}] net zero");
        assert!(s.put_delete_batch(&writes(&[("bd/m", owned("alice", "x"))]), &[]).is_err(), "[{label}] still capped");
    }
}

/// A deleted row's blob reference falls with it, and the bytes are reclaimed once nothing holds them.
fn bd_a_deletion_drops_the_blob_reference() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(crate::store::fs_store_root(dir.path())).unwrap();
    let bytes = b"bd blob";
    let sha = sha256_hex(bytes);
    s.put_data_blob(&sha, bytes, &BlobPin { scope: "bd".into(), tree: "t".into() }).unwrap();
    s.put_attrs(A, &blob_row("alice", &sha, bytes.len())).unwrap();
    s.put_attrs(B, &blob_row("alice", &sha, bytes.len())).unwrap();
    let refs = || {
        let meta = crate::store::fs_store_root(dir.path()).join("blob-refs").join(format!("{sha}.json"));
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(meta).unwrap()).unwrap();
        v["refs"].as_u64().unwrap_or(0)
    };
    assert_eq!(refs(), 2);
    s.put_delete_batch(&[], &gone(&[A])).unwrap();
    assert_eq!(refs(), 1, "one row still names the blob");
}

/// A fault while the rows are written puts the deleted row back with its listing entry, count and state file.
fn bd_a_refused_batch_restores_a_deleted_row() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(crate::store::fs_store_root(dir.path())).unwrap();
    for k in [A, B, C] {
        s.put_attrs(k, &owned("alice", "old")).unwrap();
    }
    let (rows, list, count) = (s.get_attrs(A).unwrap(), listed(&s), tally(&s, "alice"));
    // The write of C fails after A's state file was unlinked.
    s.set_fail_state_write_for(Some(C.to_string()));
    let r = s.put_delete_batch(&writes(&[(C, owned("alice", "new"))]), &gone(&[A]));
    assert!(r.is_err(), "the armed key refuses the batch");
    assert_eq!(s.get_attrs(A).unwrap(), rows, "the deleted row is back");
    assert_eq!(s.get_attrs(C).unwrap().get("v"), Some(&"old".into()), "and the write did not land");
    assert_eq!(listed(&s), list, "the listing is as it was");
    assert_eq!(tally(&s, "alice"), count, "so is the owner's tally");
    let stray: Vec<_> = std::fs::read_dir(crate::store::fs_store_root(dir.path()).join("state"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !(n.len() == 64 + ".json".len() && n.ends_with(".json")))
        .collect();
    assert!(stray.is_empty(), "no shadow or temp file is left in state/: {stray:?}");
}

/// A fault at the index write, the batch's commit point, puts the deleted row back too.
fn bd_an_index_fault_restores_a_deleted_row() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(crate::store::fs_store_root(dir.path())).unwrap();
    for k in [A, B] {
        s.put_attrs(k, &owned("alice", "old")).unwrap();
    }
    let (rows, list, count) = (s.get_attrs(A).unwrap(), listed(&s), tally(&s, "alice"));
    s.set_fail_index_write(true);
    let r = s.put_delete_batch(&[], &gone(&[A]));
    s.set_fail_index_write(false);
    assert!(r.is_err(), "the index write is refused");
    assert_eq!(s.get_attrs(A).unwrap(), rows, "the deleted row is back");
    assert_eq!(listed(&s), list, "still listed");
    assert_eq!(tally(&s, "alice"), count, "still counted");
    s.put_delete_batch(&[], &gone(&[A])).unwrap();
    assert!(s.get_attrs(A).unwrap().is_empty(), "control: the same delete lands once the fault is gone");
    assert_eq!(listed(&s), vec![B.to_string()]);
}

#[test]
fn bd_batch_delete_cases() {
    crate::tests::test_support::run_cases!(
        bd_mem_and_fs_agree_on_a_batch_with_deletions,
        bd_a_deletion_makes_room_for_a_creation_in_the_same_batch,
        bd_a_deletion_drops_the_blob_reference,
        bd_a_refused_batch_restores_a_deleted_row,
        bd_an_index_fault_restores_a_deleted_row,
    );
}
