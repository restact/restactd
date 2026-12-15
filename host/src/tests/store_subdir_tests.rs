//! restact#1512 unit B6: the Fs store's files live under `<data-dir>/store/`.
//!
//! The data-dir to store-root mapping (`fs_store_root`), the boot path that applies it, the format
//! stamp, and the rename invariant: a store file's temp file is a sibling of its target, because
//! Landlock below ABI 2 refuses a cross-directory rename.

use crate::tests::BlobUnbounded;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::store::{fs_store_root, sha256_hex, write_atomic, FsStore, Store, STORE_SUBDIR};

fn walk(dir: &Path) -> Vec<String> {
    fn go(root: &Path, cur: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(cur).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                out.push(format!("{rel}/"));
                go(root, &p, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    go(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn the_store_root_is_the_store_subdirectory_of_the_data_dir() {
    assert_eq!(STORE_SUBDIR, "store");
    assert_eq!(fs_store_root(Path::new("/data")), Path::new("/data/store"));
}

/// The boot path (`open_backends`) maps the data dir to `store/`: a representative write set leaves
/// nothing at the data-dir root but `locks/data-dir.lock`.
#[test]
fn open_backends_keeps_every_store_file_under_store() {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let data = dir.path().to_str().unwrap();
    {
        let b = crate::open_backends(None, Some(data), None, None).unwrap_or_else(|e| panic!("open_backends: {e}"));
        let code = b"fake component bytes".to_vec();
        let sha = sha256_hex(&code);
        b.store.put_blob(&sha, &code).unwrap();
        let mut attrs = BTreeMap::new();
        attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
        b.store.put_attrs("things/1", &attrs).unwrap();
        let bin = b"binary object bytes".to_vec();
        let bsha = sha256_hex(&bin);
        b.store.put_blob(&bsha, &bin).unwrap();
        let mut battrs = BTreeMap::new();
        battrs.insert("$blob".to_string(), serde_json::Value::from(bsha));
        battrs.insert("$blob-type".to_string(), serde_json::Value::from("application/octet-stream".to_string()));
        b.store.put_attrs("blobs/1", &battrs).unwrap();
        b.store.put_grant(&crate::tests::grants_tests::rec("alice", "bob")).unwrap();
        b.store.page_token_key(&[7u8; 32]).unwrap();
    }
    let all = walk(dir.path());
    let stray: Vec<&String> = all
        .iter()
        .filter(|p| !(p.starts_with("store/") || ["store/", "locks/", "locks/data-dir.lock"].contains(&p.as_str())))
        .collect();
    assert!(stray.is_empty(), "files outside store/: {stray:?}\nall: {all:?}");
    for f in [
        "store/format.json",
        "store/grants.json",
        "store/objects.json",
        "store/page-token.key",
        "store/state/",
        "store/blobs/",
    ] {
        assert!(all.iter().any(|p| p == f), "{f} exists: {all:?}");
    }
    let stamp: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join("store/format.json")).unwrap()).unwrap();
    assert_eq!(stamp["format"], "restact-fsstore/2");
}

/// A data dir whose root holds the old layout's `format.json` refuses to boot, naming the layout and
/// saying nothing migrates it, and creates nothing under `store/`.
#[test]
fn open_backends_refuses_the_old_layout() {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.path().join("format.json"), r#"{"format":"restact-fsstore/1","createdAt":1}"#).unwrap();
    let r = crate::open_backends(None, Some(dir.path().to_str().unwrap()), None, None);
    let Err(e) = r else { panic!("the old layout was opened") };
    let msg = e.to_string().to_lowercase();
    assert!(
        msg.contains("layout") && msg.contains("migrat"),
        "names the old layout and says nothing migrates it: {msg}"
    );
    assert!(!dir.path().join("store").exists(), "nothing is created under store/");
}

/// Any one of the old layout's top-level entries, of any file type, marks the layout.
#[test]
fn any_top_level_store_entry_is_the_old_layout() {
    for name in ["deployments.json", "objects.json", "state", "blobs", "format.json"] {
        for kind in ["file", "dir", "symlink"] {
            if kind == "dir" && name.ends_with(".json") && name != "format.json" {
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            match kind {
                "file" => fs::write(&p, "{}").unwrap(),
                "dir" => fs::create_dir(&p).unwrap(),
                _ => std::os::unix::fs::symlink("/nonexistent-target", &p).unwrap(),
            }
            let msg = crate::store::old_layout_refusal(dir.path())
                .unwrap_or_else(|| panic!("{name} as a {kind} at the root is the old layout"));
            assert!(msg.contains("nothing migrates"), "{name} {kind}: {msg}");
        }
    }
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("locks")).unwrap();
    fs::create_dir(dir.path().join("store")).unwrap();
    assert!(crate::store::old_layout_refusal(dir.path()).is_none(), "locks/ and store/ are the current layout");
}

/// `RESTACT_DATA_DIR` pointed at the store directory itself: the stamp is the current format, so
/// this is not an old layout; the message says where the data directory is.
#[test]
fn a_data_dir_that_is_a_store_directory_says_so() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("format.json"), r#"{"format":"restact-fsstore/2","createdAt":1}"#).unwrap();
    let msg = crate::store::old_layout_refusal(dir.path()).expect("refused");
    assert!(msg.contains("store directory"), "names the mistake: {msg}");
    assert!(msg.contains("parent"), "points at the parent as the data directory: {msg}");
    assert!(!msg.contains("nothing migrates"), "it is not the old layout: {msg}");
}

#[test]
fn a_path_under_the_store_root_is_recognised_even_when_it_does_not_exist_yet() {
    let dir = tempfile::tempdir().unwrap();
    let data = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir(data.join("store")).unwrap();
    assert!(crate::store::under_store_root(&crate::store::resolve_loose(&data.join("store/snaps/new")), &data));
    assert!(crate::store::under_store_root(&data.join("store"), &data));
    assert!(!crate::store::under_store_root(&data.join("snapshots"), &data));
    assert!(!crate::store::under_store_root(&data.join("store-other"), &data));
}

#[test]
fn a_path_under_a_linked_store_roots_target_is_under_the_store_root() {
    let dir = tempfile::tempdir().unwrap();
    let data = fs::canonicalize(dir.path()).unwrap();
    let real = data.join("elsewhere");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, data.join("store")).unwrap();
    assert!(
        crate::store::under_store_root(&real.join("snaps"), &data),
        "a canonical path under the link's target counts"
    );
    assert!(crate::store::under_store_root(&data.join("store/snaps"), &data));
    assert!(!crate::store::under_store_root(&data.join("snapshots"), &data));
}

#[test]
fn a_store_root_stamped_with_the_old_format_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("format.json"), r#"{"format":"restact-fsstore/1","createdAt":1}"#).unwrap();
    let e = FsStore::open(dir.path()).err().expect("a /1 stamp is a foreign format");
    assert!(e.to_string().contains("restact-fsstore/2"), "names the format this host reads: {e}");
    assert_eq!(
        fs::read_to_string(dir.path().join("format.json")).unwrap(),
        r#"{"format":"restact-fsstore/1","createdAt":1}"#
    );
}

#[test]
fn a_new_store_root_is_stamped_with_the_current_format() {
    let dir = tempfile::tempdir().unwrap();
    drop(FsStore::open(dir.path()).unwrap());
    let stamp: serde_json::Value = serde_json::from_slice(&fs::read(dir.path().join("format.json")).unwrap()).unwrap();
    assert_eq!(stamp["format"], "restact-fsstore/2");
}

/// Makes `dir` read-only for the test's duration (restored on drop so the tempdir can be removed).
struct ReadOnly<'a>(&'a Path);
impl<'a> ReadOnly<'a> {
    fn new(p: &'a Path) -> Self {
        fs::set_permissions(p, fs::Permissions::from_mode(0o555)).unwrap();
        Self(p)
    }
}
impl Drop for ReadOnly<'_> {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
    }
}

fn can_write_into_a_readonly_dir(probe: &Path) -> bool {
    let _ro = ReadOnly::new(probe);
    fs::write(probe.join("x"), b"").is_ok()
}

/// `write_atomic` stages in the target's own directory: with the target's parent's parent
/// read-only, a temp file anywhere above the target's directory would fail the write.
#[test]
fn write_atomic_stages_its_temp_file_beside_the_target() {
    let root = tempfile::tempdir().unwrap();
    let target_dir = root.path().join("state");
    fs::create_dir(&target_dir).unwrap();
    if can_write_into_a_readonly_dir(&root.path().join("state")) {
        eprintln!("(skip) the permission check cannot constrain this user (root)");
        return;
    }
    let _ro = ReadOnly::new(root.path());
    write_atomic(&target_dir.join("a.json"), b"payload").expect("the temp file is a sibling of its target");
    assert_eq!(fs::read(target_dir.join("a.json")).unwrap(), b"payload");
    assert_eq!(walk(&target_dir), vec!["a.json".to_string()], "no temp file is left behind");
}

/// The blob metadata write (`write_meta`) stages beside its target in `blob-refs/`: with the store
/// root read-only, a blob write that touches only `blobs/` and `blob-refs/` still succeeds.
#[test]
fn a_blob_write_needs_only_the_blob_directories_not_the_store_root() {
    let root = tempfile::tempdir().unwrap();
    let store = FsStore::open(root.path()).unwrap();
    let first = b"first blob".to_vec();
    store.put_blob(&sha256_hex(&first), &first).unwrap();
    if can_write_into_a_readonly_dir(&root.path().join("blobs")) {
        eprintln!("(skip) the permission check cannot constrain this user (root)");
        return;
    }
    let _ro = ReadOnly::new(root.path());
    let second = b"second blob".to_vec();
    store.put_blob(&sha256_hex(&second), &second).expect("temp files are siblings of their targets");
    assert_eq!(store.blob_unbounded(&sha256_hex(&second)).unwrap().as_deref(), Some(second.as_slice()));
}
