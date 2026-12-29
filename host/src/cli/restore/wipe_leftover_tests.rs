//! A restore into a data directory that an interrupted wipe left a directory in.

use super::*;
use crate::store::{copy_snapshot, FsStore, Store};
use crate::tests::fs_wipe_tests::LEFTOVER;

#[test]
fn a_restore_beside_a_wipe_leftover_brings_every_object_back() {
    let t = tempfile::tempdir().unwrap();
    let (live, snap) = (t.path().join("live"), t.path().join("snap"));
    std::fs::create_dir_all(&live).unwrap();
    let store = FsStore::open(fs_store_root(&live)).unwrap();
    for path in ["things/1", "things/2"] {
        store.put_attrs(path, &std::collections::BTreeMap::from([("k".to_string(), "v".into())])).unwrap();
    }
    drop(store);
    copy_snapshot(&fs_store_root(&live), None, &snap).unwrap();
    let leftover = fs_store_root(&live).join(LEFTOVER);
    std::fs::create_dir(&leftover).unwrap();
    std::fs::write(leftover.join("row.json"), "{}").unwrap();

    restore_locked(&live, &snap, &snap).map_err(|_| "restore failed").unwrap();

    let restored = FsStore::open(fs_store_root(&live)).unwrap();
    assert_eq!(restored.list_objects().unwrap(), ["things/1", "things/2"]);
    for path in ["things/1", "things/2"] {
        assert!(!restored.get_attrs(path).unwrap().is_empty(), "{path} is listed but has no row");
    }
    assert!(!leftover.exists(), "the leftover is gone once the restored store is opened");
}
