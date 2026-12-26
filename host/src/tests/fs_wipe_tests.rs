//! A filesystem `wipe_all` that is cut short leaves all objects or none. The old rows are renamed aside as
//! [`LEFTOVER`] in one step; nothing reads that directory, and a boot or a wipe removes it.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::store::{sha256_hex, DeploymentRecord, FsStore, Store, WipeFault, FULL_DISK, OTHER_DEVICE};
use crate::tests::blob_gc_tests::sc::{owned_row, pin, present, release, Blob};

/// The name, in the store root, of the object rows a wipe has set aside.
pub(crate) const LEFTOVER: &str = "state.wiped";

/// How a reset's error starts: with the rows still there, or gone.
const NOT_RESET: &str = "not reset: ";
const GONE: &str = "the objects are removed, but ";

const PATHS: [&str; 3] = ["things", "things/1", "things/2"];

fn data_blob() -> Blob {
    let bytes = b"fs-wipe: binary value".to_vec();
    Blob { sha: sha256_hex(&bytes), bytes }
}

/// Three objects owned by one principal (one of them binary) and one deployed verb.
fn populate(store: &FsStore) {
    let code = b"fs-wipe: component".to_vec();
    let sha = sha256_hex(&code);
    store.put_blob(&sha, &code).unwrap();
    let verb: DeploymentRecord = serde_json::from_value(serde_json::json!({
        "route": "things:poke", "kind": "action", "sha256": sha, "fuel": 1,
        "memory_bytes": 2, "wall_clock_ms": 3, "owner": "alice",
    }))
    .unwrap();
    store.put_deployment(&verb).unwrap();
    let plain = BTreeMap::from([("$owner".to_string(), serde_json::Value::from("alice"))]);
    store.put_attrs(PATHS[0], &plain).unwrap();
    store.put_attrs(PATHS[1], &plain).unwrap();
    let blob = data_blob();
    store.put_data_blob(&blob.sha, &blob.bytes, &pin("wipe", "t")).unwrap();
    store.put_attrs(PATHS[2], &owned_row(&blob, "alice")).unwrap();
    release(store, "wipe", Some("t"));
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

/// A directory held at 0555. Drop restores it, so a panic leaves no read-only temp directory.
struct ReadOnly<'a>(&'a Path);

impl<'a> ReadOnly<'a> {
    /// `None`, after a note, when the directory stays writable (running as root).
    fn new(dir: &'a Path) -> Option<Self> {
        let held = Self(dir);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.join("zz-probe");
        if fs::create_dir(&probe).is_ok() {
            fs::remove_dir(&probe).unwrap();
            eprintln!("  (skip) {} is writable despite 0555 (running as root)", dir.display());
            return None;
        }
        Some(held)
    }
}

impl Drop for ReadOnly<'_> {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
    }
}

/// A reset that fails right after the rows have left: `blobs/` cannot be emptied. `false` means skipped.
fn fail_after_the_rename(store: &FsStore, root: &Path) -> bool {
    let blobs = root.join("blobs");
    let Some(_held) = ReadOnly::new(&blobs) else { return false };
    let error = store.wipe_all().expect_err("the reset answers its error").to_string();
    assert!(error.starts_with(GONE) && error.contains("blobs"), "{error}");
    assert!(root.join(LEFTOVER).is_dir(), "precondition: the rows were set aside");
    true
}

/// Open as a server boot does: open, rebuild the derived counts, reclaim.
fn boot(root: &Path) -> FsStore {
    let store = FsStore::open(root).unwrap();
    store.recount_owner_objects().unwrap();
    store.recount_blob_refs().unwrap();
    store.reclaim_unreferenced_blobs().unwrap();
    store
}

/// The listing, the rows, the owner's count and the binary value agree on `n` objects, `n` being 0 or all.
#[track_caller]
fn assert_all_or_none(store: &FsStore, what: &str) -> usize {
    let rows: Vec<&str> = PATHS.into_iter().filter(|p| !store.get_attrs(p).unwrap().is_empty()).collect();
    assert!(rows.is_empty() || rows.len() == PATHS.len(), "{what}: only some objects remain: {rows:?}");
    let mut listed = store.list_objects().unwrap();
    listed.sort();
    assert_eq!(listed, rows, "{what}: the listing disagrees with the objects");
    assert_eq!(store.owner_object_count("alice").unwrap(), rows.len() as u64, "{what}: the object count");
    if !rows.is_empty() {
        assert!(present(store, &data_blob()), "{what}: a listed object lost its binary value");
    }
    rows.len()
}

/// Like [`assert_all_or_none`] with none, and no unreferenced binary value left after a boot.
#[track_caller]
fn assert_empty_after_boot(store: &FsStore, what: &str) {
    assert_eq!(assert_all_or_none(store, what), 0, "{what}: objects remain");
    assert!(!present(store, &data_blob()), "{what}: a binary value no object names is still stored");
}

/// The store as a crash leaves it between setting the rows aside and finishing the wipe.
fn interrupted(root: &Path, fresh_state: bool) {
    let store = FsStore::open(root).unwrap();
    populate(&store);
    drop(store);
    fs::rename(root.join("state"), root.join(LEFTOVER)).unwrap();
    if fresh_state {
        fs::create_dir(root.join("state")).unwrap();
    }
}

fn plant_leftover(root: &Path) {
    let dir = root.join(LEFTOVER);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join(format!("{}.json", sha256_hex(b"old/1"))), br#"{"k":"old"}"#).unwrap();
}

#[test]
fn a_wipe_that_fails_part_way_leaves_all_or_none() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    store.fail_next_wipe_after_one_row();
    let outcome = store.wipe_all();
    assert!(!store.wipe_fault_pending(), "precondition: the fault fired");
    let live = assert_all_or_none(&store, "live");
    assert!(outcome.is_err() || live == 0, "a wipe that answers success leaves no object");
    drop(store);
    let reopened = boot(dir.path());
    assert_eq!(assert_all_or_none(&reopened, "reopened"), live, "a boot changed what remains");
    assert!(!dir.path().join(LEFTOVER).exists(), "a boot removes what was set aside");
}

#[test]
fn a_wipe_that_cannot_set_the_rows_aside_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    let outcome = {
        let Some(_held) = ReadOnly::new(dir.path()) else { return };
        store.wipe_all()
    };
    assert!(outcome.is_err(), "the reset answers its error");
    let reopened = boot(dir.path());
    for (what, s) in [("live", &store), ("reopened", &reopened)] {
        assert_eq!(assert_all_or_none(s, what), PATHS.len(), "{what}: every object is still there");
        assert_eq!(s.deployments().unwrap().len(), 1, "{what}: every verb is still there");
    }
}

#[test]
fn a_boot_after_an_interrupted_wipe_lists_no_old_object_and_removes_the_leftover() {
    let dir = tempfile::tempdir().unwrap();
    interrupted(dir.path(), true);
    let store = boot(dir.path());
    assert!(!dir.path().join(LEFTOVER).exists(), "the leftover is removed at boot");
    assert_empty_after_boot(&store, "first boot");
    drop(store);
    assert_empty_after_boot(&boot(dir.path()), "second boot");
}

#[test]
fn a_boot_with_no_state_directory_after_an_interrupted_wipe_is_empty_and_writable() {
    let dir = tempfile::tempdir().unwrap();
    interrupted(dir.path(), false);
    let store = boot(dir.path());
    assert!(!dir.path().join(LEFTOVER).exists(), "the leftover is removed at boot");
    assert_empty_after_boot(&store, "boot");
    store.put_attrs("after/1", &BTreeMap::from([("k".to_string(), "v".into())])).unwrap();
    assert_eq!(store.list_objects().unwrap(), ["after/1"]);
    drop(store);
    assert_eq!(boot(dir.path()).list_objects().unwrap(), ["after/1"]);
}

/// The wipe finished and only removing the leftover failed: what was written since must survive the boot.
#[test]
fn a_boot_that_removes_a_leftover_keeps_the_objects_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    drop(store);
    plant_leftover(dir.path());
    let store = boot(dir.path());
    assert!(!dir.path().join(LEFTOVER).exists(), "the leftover is removed at boot");
    assert_eq!(assert_all_or_none(&store, "boot"), PATHS.len(), "the live objects were removed");
}

#[test]
fn a_checkpoint_never_copies_a_leftover() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    plant_leftover(dir.path());
    let out = tempfile::tempdir().unwrap();
    let snap = out.path().join("snap");
    store.checkpoint(&snap).unwrap();
    assert!(snap.join("store").join("state").is_dir(), "control: the rows were copied");
    assert!(!snap.join("store").join(LEFTOVER).exists(), "a snapshot carries the leftover");
}

#[test]
fn a_wipe_removes_an_earlier_leftover_and_leaves_none_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    store.wipe_all().unwrap();
    assert!(!dir.path().join(LEFTOVER).exists(), "a wipe leaves nothing set aside");
    populate(&store);
    plant_leftover(dir.path());
    store.wipe_all().unwrap();
    assert!(!dir.path().join(LEFTOVER).exists(), "a wipe removes an earlier leftover");
    assert_eq!(assert_all_or_none(&store, "after the wipe"), 0);
}

#[test]
fn a_wipe_refuses_a_state_that_is_a_link_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    let (state, target) = (dir.path().join("state"), elsewhere.path().join("rows"));
    fs::rename(&state, &target).unwrap();
    std::os::unix::fs::symlink(&target, &state).unwrap();
    let rows = fs::read_dir(&target).unwrap().count();
    let error = store.wipe_all().expect_err("a reset through a link answers an error").to_string();
    assert!(error.contains("state/") && error.contains("ordinary directory"), "{error}");
    assert!(fs::symlink_metadata(&state).unwrap().file_type().is_symlink(), "the link was replaced");
    assert_eq!(fs::read_dir(&target).unwrap().count(), rows, "the link's target changed");
    assert_eq!(assert_all_or_none(&store, "after the refusal"), PATHS.len());
    assert_eq!(store.deployments().unwrap().len(), 1, "every verb is still there");
    assert!(!dir.path().join(LEFTOVER).exists());
}

#[test]
fn a_wipe_keeps_the_mode_of_the_rows_directory() {
    for wanted in [0o700, 0o770] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::open(dir.path()).unwrap();
        populate(&store);
        let state = dir.path().join("state");
        fs::set_permissions(&state, fs::Permissions::from_mode(wanted)).unwrap();
        store.wipe_all().unwrap();
        assert_eq!(mode(&state), wanted);
    }
}

#[test]
fn a_boot_gives_the_new_rows_directory_the_mode_of_the_old() {
    let dir = tempfile::tempdir().unwrap();
    interrupted(dir.path(), false);
    fs::set_permissions(dir.path().join(LEFTOVER), fs::Permissions::from_mode(0o700)).unwrap();
    boot(dir.path());
    assert_eq!(mode(&dir.path().join("state")), 0o700);
}

#[test]
fn an_inspecting_open_leaves_an_interrupted_wipe_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    interrupted(dir.path(), true);
    let index = dir.path().join(crate::object_log::OBJECT_LOG_FILE);
    let before = fs::read(&index).unwrap();
    FsStore::open_for_inspection(dir.path()).unwrap();
    assert!(dir.path().join(LEFTOVER).is_dir(), "the leftover was removed");
    assert_eq!(fs::read(&index).unwrap(), before, "the index was rewritten");
}

#[test]
fn a_reset_that_fails_after_the_rename_lists_no_object() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    if !fail_after_the_rename(&store, dir.path()) {
        return;
    }
    assert_eq!(assert_all_or_none(&store, "live"), 0);
}

#[test]
fn a_reset_that_fails_after_the_rename_holds_no_binary_value_for_an_object_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    if !fail_after_the_rename(&store, dir.path()) {
        return;
    }
    store.reclaim_unreferenced_blobs().unwrap();
    assert!(!present(&store, &data_blob()), "a binary value no object names is still held");
}

#[test]
fn a_second_reset_lists_no_path_without_a_row_when_the_first_could_not_unlist() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    store.fail_next_wipe_at(WipeFault::Unlist);
    if !fail_after_the_rename(&store, dir.path()) {
        return;
    }
    assert!(!store.wipe_fault_pending(), "precondition: the unlisting failed");
    store.fail_next_wipe_at(WipeFault::SetAside);
    assert!(store.wipe_all().is_err());
    assert!(!store.wipe_fault_pending(), "precondition: the second reset failed");
    assert_eq!(assert_all_or_none(&store, "live"), 0);
    drop(store);
    assert_eq!(assert_all_or_none(&boot(dir.path()), "reopened"), 0);
}

/// An object written after a reset is listed, live and after a start.
#[track_caller]
fn assert_writable(store: FsStore, root: &Path) {
    store.put_attrs("after/1", &BTreeMap::from([("k".to_string(), "v".into())])).unwrap();
    assert_eq!(store.list_objects().unwrap(), ["after/1"]);
    drop(store);
    assert_eq!(boot(root).list_objects().unwrap(), ["after/1"]);
}

#[test]
fn a_wipe_that_makes_the_new_rows_directory_on_the_second_try_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    store.fail_next_wipe_at(WipeFault::NewRowsDir);
    store.wipe_all().unwrap();
    assert!(!store.wipe_fault_pending(), "precondition: the fault fired");
    assert!(!dir.path().join(LEFTOVER).exists());
    assert_eq!(assert_all_or_none(&store, "live"), 0);
    assert!(store.deployments().unwrap().is_empty(), "a verb remains");
    assert_writable(store, dir.path());
}

#[test]
fn a_wipe_that_cannot_make_the_new_rows_directory_leaves_a_start_to_finish_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    store.fail_next_wipe_at(WipeFault::NewRowsDir);
    store.fail_next_wipe_at(WipeFault::NewRowsDir);
    let error = store.wipe_all().expect_err("the reset answers its error").to_string();
    assert!(!store.wipe_fault_pending(), "precondition: both tries failed");
    assert!(error.starts_with(GONE) && error.contains(&cannot_make_rows(dir.path())), "{error}");
    assert!(dir.path().join(LEFTOVER).is_dir(), "the next start has nothing to finish");
    assert_eq!(assert_all_or_none(&store, "live"), 0);
    assert!(store.deployments().unwrap().is_empty(), "the other artifacts were not removed");
    drop(store);
    let store = boot(dir.path());
    assert!(!dir.path().join(LEFTOVER).exists(), "a boot removes what was set aside");
    assert_eq!(assert_all_or_none(&store, "reopened"), 0);
    assert_writable(store, dir.path());
}

#[test]
fn a_start_that_cannot_rewrite_the_index_has_emptied_the_leftover_and_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    plant_leftover(dir.path());
    store.fail_next_wipe_at(WipeFault::Unlist);
    assert!(store.finish_interrupted_wipe().is_err());
    assert!(!store.wipe_fault_pending(), "precondition: the fault fired");
    assert_eq!(entries(&dir.path().join(LEFTOVER)), 0, "the space was not freed first");
    store.finish_interrupted_wipe().unwrap();
    assert!(!dir.path().join(LEFTOVER).exists());
}

#[test]
fn a_wipe_makes_a_missing_rows_directory() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    fs::rename(dir.path().join("state"), elsewhere.path().join("rows")).unwrap();
    store.wipe_all().unwrap();
    assert!(store.deployments().unwrap().is_empty(), "a verb remains");
    assert_writable(store, dir.path());
}

#[test]
fn a_wipe_makes_a_missing_blobs_directory() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    fs::rename(dir.path().join("blobs"), elsewhere.path().join("blobs")).unwrap();
    store.wipe_all().unwrap();
    assert_eq!(assert_all_or_none(&store, "after the wipe"), 0);
    assert!(dir.path().join("blobs").is_dir(), "no binary value can be stored");
}

#[test]
fn a_wipe_removes_a_file_standing_where_rows_are_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    fs::write(dir.path().join(LEFTOVER), b"not a leftover").unwrap();
    store.wipe_all().unwrap();
    assert!(!dir.path().join(LEFTOVER).exists());
    let beside = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name());
    assert_eq!(beside.filter(|n| n.to_string_lossy().starts_with(LEFTOVER)).count(), 0, "the file was only moved");
    assert_eq!(assert_all_or_none(&store, "after the wipe"), 0);
}

#[test]
fn a_wipe_finishes_when_the_rows_are_aside_and_no_directory_took_their_place() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    fs::rename(dir.path().join("state"), dir.path().join(LEFTOVER)).unwrap();
    store.wipe_all().unwrap();
    assert!(!dir.path().join(LEFTOVER).exists());
    assert_eq!(assert_all_or_none(&store, "after the wipe"), 0);
}

#[test]
fn a_leftover_that_cannot_be_removed_is_named_and_the_store_still_serves() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    drop(store);
    plant_leftover(dir.path());
    let leftover = dir.path().join(LEFTOVER);
    let Some(_held) = ReadOnly::new(&leftover) else { return };
    let store = boot(dir.path());
    assert!(dir.path().join(LEFTOVER).is_dir(), "precondition: the leftover stayed");
    assert_eq!(assert_all_or_none(&store, "boot"), PATHS.len());
    let error = store.wipe_all().expect_err("a reset beside it answers an error").to_string();
    assert!(error.starts_with(NOT_RESET) && error.contains(LEFTOVER), "{error}");
    assert_eq!(assert_all_or_none(&store, "after the refusal"), PATHS.len());
}

/// An index no store can read.
fn damage_the_index(root: &Path) {
    fs::write(root.join(crate::object_log::OBJECT_LOG_FILE), b"not an index\n").unwrap();
    assert!(FsStore::open_for_inspection(root).is_err(), "precondition: the index is damaged");
}

#[test]
fn a_wipe_beside_a_leftover_goes_on_when_the_index_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    plant_leftover(dir.path());
    damage_the_index(dir.path());
    store.wipe_all().unwrap();
    assert!(!dir.path().join(LEFTOVER).exists());
    assert_eq!(assert_all_or_none(&store, "live"), 0);
    drop(store);
    assert_eq!(assert_all_or_none(&boot(dir.path()), "reopened"), 0);
}

/// A directory with a file in it, as an operator or a mount would leave one.
fn plant_directory(parent: &Path) -> std::path::PathBuf {
    let mine = parent.join("mine");
    fs::create_dir(&mine).unwrap();
    fs::write(mine.join("kept"), b"kept").unwrap();
    mine
}

fn entries(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

/// A reset answers for the directory planted in `parent` and changes nothing; with it moved away it passes.
#[track_caller]
fn assert_refused_until_moved_away(store: &FsStore, root: &Path, parent: &Path) {
    let mine = plant_directory(parent);
    let (rows, left) = (entries(&root.join("state")), entries(&root.join(LEFTOVER)));
    let error = store.wipe_all().expect_err("a reset answers an error").to_string();
    assert!(error.starts_with(NOT_RESET), "{error}");
    assert!(error.contains(&mine.display().to_string()) && error.contains("is a directory"), "{error}");
    assert_eq!(fs::read(mine.join("kept")).unwrap(), b"kept");
    assert_eq!((entries(&root.join("state")), entries(&root.join(LEFTOVER))), (rows, left), "something moved");
    assert_eq!(assert_all_or_none(store, "after the refusal"), PATHS.len());
    assert_eq!(store.deployments().unwrap().len(), 1, "every verb is still there");
    fs::rename(&mine, root.join("moved-away")).unwrap();
    store.wipe_all().unwrap();
    assert_eq!(assert_all_or_none(store, "after the wipe"), 0);
    assert_eq!(fs::read(root.join("moved-away").join("kept")).unwrap(), b"kept");
}

#[test]
fn a_wipe_refuses_a_directory_in_the_rows_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    plant_leftover(dir.path());
    assert_refused_until_moved_away(&store, dir.path(), &dir.path().join("state"));
}

#[test]
fn a_wipe_refuses_a_directory_in_the_leftover_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    plant_leftover(dir.path());
    assert_refused_until_moved_away(&store, dir.path(), &dir.path().join(LEFTOVER));
}

#[test]
fn a_start_keeps_a_leftover_that_holds_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    drop(store);
    plant_leftover(dir.path());
    let leftover = dir.path().join(LEFTOVER);
    let plant = |side: &str| (0..4).for_each(|n| fs::write(leftover.join(format!("{side}{n}.json")), b"{}").unwrap());
    plant("a");
    let mine = plant_directory(&leftover);
    plant("z");
    let held = entries(&leftover);
    let store = boot(dir.path());
    assert_eq!(assert_all_or_none(&store, "boot"), PATHS.len());
    assert_eq!(fs::read(mine.join("kept")).unwrap(), b"kept");
    assert_eq!(entries(&leftover), held, "something was removed from the leftover");
}

#[test]
fn a_wipe_unlinks_a_link_in_the_rows_and_leaves_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    let target = plant_directory(elsewhere.path());
    let link = dir.path().join("state").join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    store.wipe_all().unwrap();
    assert!(fs::symlink_metadata(&link).is_err(), "the link is still there");
    assert_eq!(fs::read(target.join("kept")).unwrap(), b"kept");
}

#[test]
fn a_wipe_that_cannot_set_the_rows_aside_keeps_an_earlier_leftover() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    plant_leftover(dir.path());
    store.fail_next_wipe_at(WipeFault::SetAside);
    assert!(store.wipe_all().is_err());
    assert!(!store.wipe_fault_pending(), "precondition: the fault fired");
    assert_eq!(entries(&dir.path().join(LEFTOVER)), 1, "the leftover was emptied by a reset that did nothing");
    assert_eq!(assert_all_or_none(&store, "after the failure"), PATHS.len());
}

/// What a reset says when it cannot make `state/`.
fn cannot_make_rows(root: &Path) -> String {
    format!("cannot make {}", root.join("state").display())
}

#[test]
fn a_reset_that_fails_later_has_tried_the_rows_directory_again_before_it_counts() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    store.fail_next_wipe_at(WipeFault::NewRowsDir);
    if !fail_after_the_rename(&store, dir.path()) {
        return;
    }
    assert!(!store.wipe_fault_pending(), "precondition: the first try failed");
    assert_eq!(store.owner_object_count("alice").unwrap(), 0, "the count of the rows that left");
    let mine = BTreeMap::from([("$owner".to_string(), serde_json::Value::from("alice"))]);
    store.put_attrs("after/1", &mine).unwrap();
    assert_eq!(store.owner_object_count("alice").unwrap(), 1);
}

#[test]
fn a_reset_that_fails_later_and_cannot_make_the_rows_directory_says_both() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    store.fail_next_wipe_at(WipeFault::NewRowsDir);
    store.fail_next_wipe_at(WipeFault::NewRowsDir);
    let blobs = dir.path().join("blobs");
    let error = {
        let Some(_held) = ReadOnly::new(&blobs) else { return };
        store.wipe_all().expect_err("the reset answers its error").to_string()
    };
    assert!(!store.wipe_fault_pending(), "precondition: both tries failed");
    assert!(error.starts_with(GONE) && error.contains(&blobs.display().to_string()), "{error}");
    assert!(error.contains(&cannot_make_rows(dir.path())), "{error}");
    assert!(dir.path().join(LEFTOVER).is_dir(), "the next start has nothing to finish");
}

#[test]
fn a_start_beside_an_emptied_leftover_drops_the_paths_with_no_row() {
    let dir = tempfile::tempdir().unwrap();
    interrupted(dir.path(), true);
    let leftover = dir.path().join(LEFTOVER);
    for entry in fs::read_dir(&leftover).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let store = boot(dir.path());
    assert!(store.list_objects().unwrap().is_empty(), "a path with no row is listed");
    assert!(!leftover.exists());
}

/// `path` reads as on another filesystem than the store root, until the value is dropped.
struct OtherDevice;

impl OtherDevice {
    fn at(path: &Path) -> Self {
        OTHER_DEVICE.with(|d| *d.borrow_mut() = Some(path.to_path_buf()));
        OtherDevice
    }
}

impl Drop for OtherDevice {
    fn drop(&mut self) {
        OTHER_DEVICE.with(|d| *d.borrow_mut() = None);
    }
}

/// A reset answers `not reset` for `path` and removes nothing.
#[track_caller]
fn assert_other_filesystem_refused(store: &FsStore, path: &Path) {
    let error = store.wipe_all().expect_err("a reset answers an error").to_string();
    assert!(error.starts_with(NOT_RESET), "{error}");
    assert!(error.contains(&path.display().to_string()) && error.contains("another filesystem"), "{error}");
    assert_eq!(store.deployments().unwrap().len(), 1, "every verb is still there");
}

#[test]
fn a_reset_refuses_a_leftover_or_rows_on_another_filesystem_before_it_removes_anything() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    let rows = dir.path().join("state");
    {
        let _there = OtherDevice::at(&rows);
        assert_other_filesystem_refused(&store, &rows);
        assert_eq!(assert_all_or_none(&store, "after the refusal"), PATHS.len());
    }
    plant_leftover(dir.path());
    let leftover = dir.path().join(LEFTOVER);
    let _there = OtherDevice::at(&leftover);
    assert_other_filesystem_refused(&store, &leftover);
    assert_eq!(assert_all_or_none(&store, "after the refusal"), PATHS.len());
    // With no `state/` to set aside, the leftover is still looked at first.
    fs::rename(&rows, dir.path().join("moved-away")).unwrap();
    assert_other_filesystem_refused(&store, &leftover);
    assert_eq!(entries(&leftover), 1, "something was removed from the leftover");
}

#[test]
fn a_start_removes_nothing_from_a_leftover_on_another_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    drop(store);
    plant_leftover(dir.path());
    let leftover = dir.path().join(LEFTOVER);
    let _there = OtherDevice::at(&leftover);
    let store = boot(dir.path());
    assert_eq!(assert_all_or_none(&store, "boot"), PATHS.len());
    assert_eq!(entries(&leftover), 1, "something was removed from the leftover");
}

/// A full disk, until the value is dropped: see [`FULL_DISK`].
struct FullDisk;

impl FullDisk {
    fn new() -> Self {
        FULL_DISK.set(true);
        FullDisk
    }
}

impl Drop for FullDisk {
    fn drop(&mut self) {
        FULL_DISK.set(false);
    }
}

/// A leftover, and neither `state/` nor `blobs/`.
fn interrupted_without_directories(root: &Path, elsewhere: &Path) {
    interrupted(root, false);
    fs::rename(root.join("blobs"), elsewhere.join("blobs")).unwrap();
}

#[test]
fn a_start_on_a_full_disk_empties_the_leftover_before_it_makes_a_directory() {
    let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    interrupted_without_directories(dir.path(), elsewhere.path());
    let _full = FullDisk::new();
    let store = FsStore::open(dir.path()).unwrap();
    assert!(!dir.path().join(LEFTOVER).exists());
    assert!(dir.path().join("state").is_dir() && dir.path().join("blobs").is_dir());
    assert!(store.list_objects().unwrap().is_empty());
}

#[test]
fn a_start_on_a_full_disk_refuses_a_leftover_on_another_filesystem() {
    let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    interrupted_without_directories(dir.path(), elsewhere.path());
    let leftover = dir.path().join(LEFTOVER);
    let held = entries(&leftover);
    let _full = FullDisk::new();
    let _there = OtherDevice::at(&leftover);
    let error = FsStore::open(dir.path()).err().expect("the start is refused").to_string();
    assert!(error.contains(&leftover.display().to_string()) && error.contains("another filesystem"), "{error}");
    assert_eq!(entries(&leftover), held, "something was removed from the leftover");
}

#[test]
fn a_reset_on_a_full_disk_makes_the_binary_value_directory_once_the_leftover_is_empty() {
    let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    fs::rename(dir.path().join("blobs"), elsewhere.path().join("blobs")).unwrap();
    let _full = FullDisk::new();
    store.wipe_all().unwrap();
    assert!(dir.path().join("blobs").is_dir(), "no binary value can be stored");
    assert!(!dir.path().join(LEFTOVER).exists());
}

#[test]
fn a_start_that_fails_twice_says_both() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    plant_leftover(dir.path());
    let mine = plant_directory(&dir.path().join(LEFTOVER));
    store.fail_next_wipe_at(WipeFault::Unlist);
    let error = store.finish_interrupted_wipe().expect_err("the start fails").to_string();
    assert!(error.contains(&mine.display().to_string()) && error.contains("index"), "{error}");
}

#[test]
fn a_start_does_not_take_a_file_for_the_rows_directory() {
    let dir = tempfile::tempdir().unwrap();
    interrupted(dir.path(), false);
    let rows = dir.path().join("state");
    fs::write(&rows, b"not a directory").unwrap();
    fs::set_permissions(&rows, fs::Permissions::from_mode(0o600)).unwrap();
    let error = FsStore::open(dir.path()).err().expect("the start is refused").to_string();
    assert!(
        error.contains(&rows.display().to_string()) && error.contains("is there and is not a directory"),
        "{error}"
    );
    assert_eq!(mode(&rows), 0o600, "the file's permissions were changed");
}

#[test]
fn a_link_standing_where_rows_are_set_aside_is_removed_and_not_followed() {
    let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let kept = elsewhere.path().join("kept");
    fs::write(&kept, b"kept").unwrap();
    let leftover = dir.path().join(LEFTOVER);
    let store = FsStore::open(dir.path()).unwrap();
    populate(&store);
    std::os::unix::fs::symlink(elsewhere.path(), &leftover).unwrap();
    store.wipe_all().unwrap();
    assert!(fs::symlink_metadata(&leftover).is_err(), "the link remains after a reset");
    assert_eq!(fs::read(&kept).unwrap(), b"kept");
    drop(store);
    std::os::unix::fs::symlink(elsewhere.path(), &leftover).unwrap();
    boot(dir.path());
    assert!(fs::symlink_metadata(&leftover).is_err(), "the link remains after a start");
    assert_eq!(fs::read(&kept).unwrap(), b"kept");
}
