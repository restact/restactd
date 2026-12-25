//! restactd#1793: a batch the filesystem store refuses part-way leaves none of its rows behind.
//!
//! `put_attrs_batch` is the one commit point of an atomic invocation. The fault is injected at one
//! key's state-file write (`set_fail_state_write_for`) or at the index write, after other keys have
//! landed, so these cells see a store that tears; `FaultStore::fail_put_attrs` cannot, it fails before
//! the inner store writes anything. After every refused batch each row, the listing, the owner counts
//! and `state/` must match what they were before it. A control cell pins that the same batches land
//! whole when nothing fails, so the seam and the snapshot are known to see a write.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::store::{is_batch_rolled_back, is_batch_torn, sha256_hex, Attrs, BlobPin, FsStore, Store};

fn row(v: &str) -> Attrs {
    Attrs::from([("v".to_string(), v.into())])
}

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

/// Everything an observer of the store can see of a set of paths and owners.
#[derive(Debug, PartialEq)]
struct Snap {
    rows: Vec<Attrs>,
    listed: Vec<String>,
    counts: Vec<(u64, u64)>,
}

struct Fx {
    dir: tempfile::TempDir,
    s: FsStore,
}

impl Fx {
    fn new(cap: Option<u64>) -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let s = FsStore::open_with_object_cap(dir.path(), cap).unwrap();
        Fx { dir, s }
    }

    fn snap(&self, paths: &[&str], owners: &[&str]) -> Snap {
        let mut listed = self.s.list_objects().unwrap();
        listed.sort();
        Snap {
            rows: paths.iter().map(|p| self.s.get_attrs(p).unwrap()).collect(),
            listed,
            counts: owners
                .iter()
                .map(|o| (self.s.owner_object_count(o).unwrap(), self.s.owner_stored_bytes(o).unwrap()))
                .collect(),
        }
    }

    /// `state/` holds one `<sha256>.json` per row and nothing else: no temp and no shadow of a refused batch.
    fn state_names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("state"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn assert_state_dir_clean(&self, case: &str) {
        let stray: Vec<_> = self
            .state_names()
            .into_iter()
            .filter(|n| {
                !(n.len() == 64 + ".json".len()
                    && n.ends_with(".json")
                    && n[..64].bytes().all(|b| b.is_ascii_hexdigit()))
            })
            .collect();
        assert!(stray.is_empty(), "{case}: state/ holds a temp or shadow file after the batch: {stray:?}");
    }

    fn refs(&self, sha: &str) -> u64 {
        let meta = self.dir.path().join("blob-refs").join(format!("{sha}.json"));
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(meta).unwrap()).unwrap();
        v["refs"].as_u64().unwrap_or(0)
    }

    fn arm(&self, path: &str) {
        self.s.set_fail_state_write_for(Some(path.to_string()));
    }

    /// The refused batch changed nothing an observer can see.
    #[track_caller]
    fn assert_refused_whole(&self, case: &str, r: std::io::Result<()>, before: &Snap, paths: &[&str], owners: &[&str]) {
        assert!(r.is_err(), "{case}: the injected fault must refuse the batch (the seam did not fire)");
        let after = self.snap(paths, owners);
        assert_eq!(after.rows, before.rows, "{case}: a refused batch leaves every row as it was");
        assert_eq!(after.listed, before.listed, "{case}: a refused batch lists the same objects");
        assert_eq!(after.counts, before.counts, "{case}: a refused batch leaves the owner counts exact");
        self.assert_state_dir_clean(case);
    }
}

fn batch(items: &[(&str, Attrs)]) -> Vec<(String, Attrs)> {
    items.iter().map(|(k, a)| (k.to_string(), a.clone())).collect()
}

const A: &str = "fsb/a";
const B: &str = "fsb/b";
const C: &str = "fsb/c";
const N: &str = "fsb/n";

fn seed_plain(fx: &Fx) {
    for k in [A, B, C] {
        fx.s.put_attrs(k, &row("old")).unwrap();
    }
}

/// Existing rows that change owner: the batch moves counts, so it takes the exclusive-lock path.
fn seed_owned(fx: &Fx) {
    for k in [A, B, C] {
        fx.s.put_attrs(k, &owned("alice", "old")).unwrap();
    }
}

fn run_fail_at(fx: &Fx, case: &str, writes: &[(&str, Attrs)], fail: &str, paths: &[&str], owners: &[&str]) {
    let before = fx.snap(paths, owners);
    fx.arm(fail);
    let r = fx.s.put_attrs_batch(&batch(writes));
    fx.assert_refused_whole(case, r, &before, paths, owners);
}

fn fsb_fast_path_failure_at_the_middle_key_leaves_every_row_as_it_was() {
    let fx = Fx::new(None);
    seed_plain(&fx);
    run_fail_at(&fx, "fast mid", &[(A, row("new")), (B, row("new")), (C, row("new"))], B, &[A, B, C], &[]);
}

fn fsb_fast_path_failure_at_the_first_key_leaves_every_row_as_it_was() {
    let fx = Fx::new(None);
    seed_plain(&fx);
    run_fail_at(&fx, "fast first", &[(A, row("new")), (B, row("new")), (C, row("new"))], A, &[A, B, C], &[]);
}

fn fsb_fast_path_failure_at_the_last_key_leaves_every_row_as_it_was() {
    let fx = Fx::new(None);
    seed_plain(&fx);
    run_fail_at(&fx, "fast last", &[(A, row("new")), (B, row("new")), (C, row("new"))], C, &[A, B, C], &[]);
}

fn fsb_slow_path_failure_at_the_middle_key_leaves_rows_and_counts_as_they_were() {
    let fx = Fx::new(None);
    seed_owned(&fx);
    run_fail_at(
        &fx,
        "slow mid",
        &[(A, owned("bob", "new")), (B, owned("bob", "new")), (C, owned("bob", "new"))],
        B,
        &[A, B, C],
        &["alice", "bob"],
    );
}

fn fsb_slow_path_failure_at_the_first_key_leaves_rows_and_counts_as_they_were() {
    let fx = Fx::new(None);
    seed_owned(&fx);
    run_fail_at(
        &fx,
        "slow first",
        &[(A, owned("bob", "new")), (B, owned("bob", "new")), (C, owned("bob", "new"))],
        A,
        &[A, B, C],
        &["alice", "bob"],
    );
}

fn fsb_slow_path_failure_at_the_last_key_leaves_rows_and_counts_as_they_were() {
    let fx = Fx::new(None);
    seed_owned(&fx);
    run_fail_at(
        &fx,
        "slow last",
        &[(A, owned("bob", "new")), (B, owned("bob", "new")), (C, owned("bob", "new"))],
        C,
        &[A, B, C],
        &["alice", "bob"],
    );
}

fn fsb_a_new_key_before_the_failure_is_neither_readable_nor_listed() {
    let fx = Fx::new(None);
    seed_plain(&fx);
    // `fsb/n` sorts after `fsb/c`, so the caller's order is the write order here: the new key lands first.
    run_fail_at(&fx, "new before fault", &[(N, row("new")), (A, row("new")), (C, row("new"))], C, &[A, B, C, N], &[]);
    assert!(fx.s.get_attrs(N).unwrap().is_empty(), "the created row is not readable");
    assert!(!fx.s.list_objects().unwrap().contains(&N.to_string()), "the created row is not listed");
}

fn fsb_an_index_write_failure_after_a_new_state_file_removes_that_file() {
    let fx = Fx::new(None);
    seed_plain(&fx);
    let before = fx.snap(&[A, B, C, N], &[]);
    let names_before = fx.state_names();
    fx.s.set_fail_index_write(true);
    let r = fx.s.put_attrs_batch(&batch(&[(A, row("new")), (N, row("new"))]));
    fx.s.set_fail_index_write(false);
    fx.assert_refused_whole("index fault", r, &before, &[A, B, C, N], &[]);
    assert_eq!(fx.state_names(), names_before, "the new key's state file is gone and nothing else was added");
}

fn fsb_a_repeated_path_returns_to_its_value_before_the_batch() {
    let fx = Fx::new(None);
    seed_plain(&fx);
    run_fail_at(&fx, "repeat", &[(A, row("first")), (A, row("second")), (B, row("new"))], B, &[A, B, C], &[]);
}

fn fsb_creates_under_a_cap_leave_the_owner_counts_exact_when_the_batch_is_refused() {
    let fx = Fx::new(Some(3));
    fx.s.put_attrs(A, &owned("alice", "old")).unwrap();
    let n2 = "fsb/n2";
    run_fail_at(&fx, "cap", &[(N, owned("alice", "new")), (n2, owned("alice", "new"))], n2, &[A, N, n2], &["alice"]);
    // The slot the refused batch held is free: the cap still admits two creates.
    fx.s.set_fail_state_write_for(None);
    fx.s.put_attrs_batch(&batch(&[(N, owned("alice", "ok")), (n2, owned("alice", "ok"))]))
        .expect("two creates fit a cap of 3 beside one row");
    assert_eq!(fx.s.owner_object_count("alice").unwrap(), 3);
}

fn fsb_a_refused_batch_that_raised_blob_refs_never_leaves_them_lower() {
    let fx = Fx::new(None);
    let bytes = b"fsb blob";
    let sha = sha256_hex(bytes);
    fx.s.put_data_blob(&sha, bytes, &BlobPin { scope: "fsb".into(), tree: "t".into() }).unwrap();
    fx.s.put_attrs(A, &owned("alice", "old")).unwrap();
    fx.s.put_attrs(B, &owned("alice", "old")).unwrap();
    let refs_before = fx.s.put_attrs(C, &blob_row("alice", &sha, bytes.len())).map(|()| fx.refs(&sha)).unwrap();
    run_fail_at(
        &fx,
        "blob",
        &[(A, blob_row("alice", &sha, bytes.len())), (B, owned("alice", "new"))],
        B,
        &[A, B, C],
        &["alice"],
    );
    assert!(fx.refs(&sha) >= refs_before, "the blob's reference count stays at or above its value before the batch");
}

/// A refused batch whose rollback also fails is a different answer from a rolled-back one: the host cannot
/// say what is stored, so the fault is typed apart (the engine keeps the unknown-outcome mark for it) and the
/// owner counts are rebuilt from the rows that are there.
fn fsb_a_refused_batch_whose_rollback_fails_answers_the_torn_fault() {
    for (case, rows) in [
        ("fast", [(A, row("new")), (B, row("new")), (C, row("new"))]),
        ("slow", [(A, owned("bob", "new")), (B, owned("bob", "new")), (C, owned("bob", "new"))]),
    ] {
        let fx = Fx::new(None);
        if case == "fast" {
            seed_plain(&fx);
        } else {
            seed_owned(&fx);
        }
        fx.arm(C);
        fx.s.set_fail_undo(true);
        let e = fx.s.put_attrs_batch(&batch(&rows)).expect_err("the armed key refuses the batch");
        assert!(is_batch_torn(&e), "{case}: a rollback that failed is the torn fault, got {e}");
        assert!(!is_batch_rolled_back(&e), "{case}: and not the rolled-back one");
        // The keys before the armed one are in place, the armed one still holds its row.
        assert_eq!(
            (fx.s.get_attrs(A).unwrap(), fx.s.get_attrs(B).unwrap()),
            (rows[0].1.clone(), rows[1].1.clone()),
            "{case}: the written rows stay"
        );
        assert_eq!(
            fx.s.get_attrs(C).unwrap(),
            if case == "fast" { row("old") } else { owned("alice", "old") },
            "{case}: the armed row is as it was"
        );
        if case == "slow" {
            // The counts follow the rows that are in place.
            let (alice, bob) = (fx.s.owner_object_count("alice").unwrap(), fx.s.owner_object_count("bob").unwrap());
            assert_eq!((alice, bob), (1, 2), "{case}: two rows moved to bob, one is still alice's");
        }
        // The operator recovers the two old rows from their shadows, so a killed worker's clean-up leaves them.
        let shadows = || fx.state_names().into_iter().filter(|n| n.ends_with(".tmp")).collect::<Vec<_>>();
        let kept = shadows();
        assert_eq!(kept.len(), 2, "{case}: the shadows of the two written rows stay");
        fx.s.discard_writer_temp(std::process::id()).unwrap();
        assert_eq!(shadows(), kept, "{case}: the clean-up removed the only copy of a row");
        // With the fault healed the same batch lands whole: a torn answer does not wedge the store.
        fx.s.set_fail_undo(false);
        fx.s.set_fail_state_write_for(None);
        fx.s.put_attrs_batch(&batch(&rows)).unwrap();
        assert_eq!(fx.s.get_attrs(C).unwrap(), rows[2].1, "{case}: the retry lands");
    }
}

/// The rolled-back fault is what a plain refusal answers, and a batch that lands answers neither.
fn fsb_a_refused_batch_that_was_put_back_answers_the_rolled_back_fault() {
    let fx = Fx::new(None);
    seed_plain(&fx);
    fx.arm(B);
    let e = fx.s.put_attrs_batch(&batch(&[(A, row("new")), (B, row("new"))])).expect_err("refused");
    assert!(is_batch_rolled_back(&e) && !is_batch_torn(&e), "got {e}");
    for k in [A, B, C] {
        assert_eq!(fx.s.get_attrs(k).unwrap(), row("old"), "{k} holds its row from before the batch");
    }
}

/// A shadow that cannot be removed for a row the batch never wrote is a leaked temp file, not a torn batch.
fn fsb_a_shadow_that_cannot_be_removed_for_an_unwritten_row_does_not_tear_the_batch() {
    let fx = Fx::new(None);
    seed_plain(&fx);
    let before = fx.snap(&[A, B, C], &[]);
    fx.arm(A);
    fx.s.set_fail_shadow_unlink(true);
    let r = fx.s.put_attrs_batch(&batch(&[(A, row("new")), (B, row("new")), (C, row("new"))]));
    fx.s.set_fail_shadow_unlink(false);
    let e = r.expect_err("refused");
    assert!(
        is_batch_rolled_back(&e) && !is_batch_torn(&e),
        "an unwritten row's leaked shadow keeps the batch rolled back, got {e}"
    );
    let after = fx.snap(&[A, B, C], &[]);
    assert_eq!((after.rows, after.listed), (before.rows, before.listed), "every row is as it was");
    let temps = fx.state_names().into_iter().filter(|n| n.ends_with(".tmp")).count();
    assert_eq!(temps, 3, "the three shadows stay for the boot sweep");
}

/// A batch put back whole gives back the blob references it raised.
fn fsb_a_rolled_back_batch_gives_back_the_blob_references_it_raised() {
    let fx = Fx::new(None);
    let bytes = b"fsb refs";
    let sha = sha256_hex(bytes);
    fx.s.put_data_blob(&sha, bytes, &BlobPin { scope: "fsb".into(), tree: "t".into() }).unwrap();
    fx.s.put_attrs(A, &owned("alice", "old")).unwrap();
    fx.s.put_attrs(B, &owned("alice", "old")).unwrap();
    fx.s.put_attrs(C, &blob_row("alice", &sha, bytes.len())).unwrap();
    let refs_before = fx.refs(&sha);
    run_fail_at(
        &fx,
        "refs",
        &[(A, blob_row("alice", &sha, bytes.len())), (B, owned("alice", "new"))],
        B,
        &[A, B, C],
        &["alice"],
    );
    assert_eq!(fx.refs(&sha), refs_before, "the references are back to their value before the batch");
}

/// A batch whose rollback failed may leave a row that names the blob, so the references it raised stay: giving them
/// back would let a later delete reclaim bytes a stored row still points at.
fn fsb_a_torn_batch_keeps_the_blob_references_it_raised() {
    let fx = Fx::new(None);
    let bytes = b"fsb torn refs";
    let sha = sha256_hex(bytes);
    fx.s.put_data_blob(&sha, bytes, &BlobPin { scope: "fsb".into(), tree: "t".into() }).unwrap();
    fx.s.put_attrs(A, &owned("alice", "old")).unwrap();
    fx.s.put_attrs(B, &owned("alice", "old")).unwrap();
    fx.s.put_attrs(C, &blob_row("alice", &sha, bytes.len())).unwrap();
    let refs_before = fx.refs(&sha);
    fx.arm(B);
    fx.s.set_fail_undo(true);
    let e =
        fx.s.put_attrs_batch(&batch(&[(A, blob_row("alice", &sha, bytes.len())), (B, owned("alice", "new"))]))
            .expect_err("refused");
    assert!(is_batch_torn(&e), "got {e}");
    assert_eq!(fx.refs(&sha), refs_before + 1, "row A may name the blob, so its reference stays");
    assert!(fx.dir.path().join("blobs").join(format!("{sha}.wasm")).is_file(), "the blob is still stored");
}

/// A row naming an absent blob is refused as the absent-blob fault, not as a generic rolled-back batch.
fn fsb_an_absent_blob_on_the_batch_path_stays_the_blob_gone_fault() {
    let fx = Fx::new(None);
    seed_owned(&fx);
    let ghost = sha256_hex(b"fsb ghost");
    let e = fx.s.put_attrs_batch(&batch(&[(A, blob_row("bob", &ghost, 3))])).expect_err("refused");
    assert!(crate::store::is_blob_gone_fault(&e), "got {e}");
}

/// A fault before any row is written (the counts, the blob references) answers as a batch that was put back,
/// and the counts it had raised go back.
fn fsb_a_fault_before_any_row_is_written_is_a_rolled_back_refusal_with_the_counts_restored() {
    let fx = Fx::new(None);
    let bytes = b"fsb early";
    let sha = sha256_hex(bytes);
    fx.s.put_data_blob(&sha, bytes, &BlobPin { scope: "fsb".into(), tree: "t".into() }).unwrap();
    seed_owned(&fx);
    let before = fx.snap(&[A, B, C], &["alice", "bob"]);
    // The blob's reference file is unreadable: raising a reference fails after the counts were raised.
    let meta = fx.dir.path().join("blob-refs").join(format!("{sha}.json"));
    std::fs::create_dir_all(meta.parent().unwrap()).unwrap();
    std::fs::write(&meta, b"not json").unwrap();
    let e = fx.s.put_attrs_batch(&batch(&[(A, blob_row("bob", &sha, bytes.len()))])).expect_err("refused");
    assert!(is_batch_rolled_back(&e), "a fault before the first row is the rolled-back refusal, got {e}");
    assert_eq!(fx.snap(&[A, B, C], &["alice", "bob"]), before, "rows, listing and counts are as they were");
    std::fs::remove_file(&meta).unwrap();
    // The counts file cannot be read or rebuilt: the same refusal, with nothing written.
    let counts = fx.dir.path().join("object-counts.json");
    let _ = std::fs::remove_file(&counts);
    std::fs::create_dir(&counts).unwrap();
    let e = fx.s.put_attrs_batch(&batch(&[(A, owned("bob", "new"))])).expect_err("refused");
    assert!(is_batch_rolled_back(&e), "an unreadable counts file refuses as rolled back, got {e}");
    assert_eq!(fx.s.get_attrs(A).unwrap(), owned("alice", "old"));
}

fn fsb_control_unfaulted_batches_land_whole() {
    let fx = Fx::new(None);
    seed_owned(&fx);
    let moved = [(A, owned("bob", "new")), (B, owned("bob", "new")), (N, owned("bob", "new"))];
    fx.s.put_attrs_batch(&batch(&moved)).unwrap();
    for (k, a) in &moved {
        assert_eq!(&fx.s.get_attrs(k).unwrap(), a, "{k} landed");
    }
    assert!(fx.s.list_objects().unwrap().contains(&N.to_string()));
    assert_eq!(fx.s.owner_object_count("bob").unwrap(), 3);
    assert_eq!(fx.s.owner_object_count("alice").unwrap(), 1);
    fx.assert_state_dir_clean("control slow");
    // The same seam armed on a key the batch does not write changes nothing.
    fx.arm("fsb/not-in-the-batch");
    fx.s.put_attrs_batch(&batch(&[(A, row("again")), (B, row("again"))])).unwrap();
    assert_eq!(fx.s.get_attrs(A).unwrap(), row("again"));
    assert_eq!(fx.s.owner_object_count("bob").unwrap(), 1, "the two rows that dropped $owner are no longer his");
    // Armed on a written key, the batch is refused: the seam fires.
    fx.arm(B);
    assert!(
        fx.s.put_attrs_batch(&batch(&[(A, row("x")), (B, row("x"))])).is_err(),
        "the seam refuses a batch that writes the armed key"
    );
}

/// Parity: the other stores refuse a batch whole, which is the behaviour the filesystem store now owes. The last row
/// names a blob with no bytes, so the store refuses the batch after the earlier rows were accepted: Mem checks it
/// before inserting, PostgreSQL raises inside the one transaction. Green already; it pins the contract.
fn fsb_every_backend_refuses_a_batch_whose_last_row_names_an_absent_blob_without_writing_the_earlier_rows() {
    for b in crate::tests::grants_tests::backends() {
        let tag = crate::tests::grants_tests::uniq("fsbpar");
        let (p1, p2) = (format!("{tag}/a"), format!("{tag}/b"));
        let ghost = sha256_hex(format!("no bytes for {tag}").as_bytes());
        let r = b.store.put_attrs_batch(&batch(&[(&p1, row("x")), (&p2, blob_row("alice", &ghost, 3))]));
        assert!(r.is_err(), "[{}] a batch naming an absent blob is refused", b.name);
        assert!(
            b.store.get_attrs(&p1).unwrap().is_empty(),
            "[{}] the earlier row of a refused batch is absent",
            b.name
        );
        assert!(b.store.get_attrs(&p2).unwrap().is_empty(), "[{}] the refused row is absent", b.name);
        assert!(!b.store.list_objects().unwrap().contains(&p1), "[{}] and unlisted", b.name);
        // Control: the same shape with the bytes present lands whole.
        let bytes = format!("bytes for {tag}").into_bytes();
        let sha = sha256_hex(&bytes);
        b.store.put_data_blob(&sha, &bytes, &BlobPin { scope: tag.clone(), tree: "t".into() }).unwrap();
        b.store.put_attrs_batch(&batch(&[(&p1, row("x")), (&p2, blob_row("alice", &sha, bytes.len()))])).unwrap();
        assert_eq!(b.store.get_attrs(&p1).unwrap(), row("x"), "[{}] control: the batch lands", b.name);
        assert!(!b.store.get_attrs(&p2).unwrap().is_empty(), "[{}] control: the blob row lands", b.name);
    }
}

#[test]
fn fsb_fast_and_slow_path_key_failure_rollback_cases() {
    crate::tests::test_support::run_cases!(
        fsb_fast_path_failure_at_the_middle_key_leaves_every_row_as_it_was,
        fsb_fast_path_failure_at_the_first_key_leaves_every_row_as_it_was,
        fsb_fast_path_failure_at_the_last_key_leaves_every_row_as_it_was,
        fsb_slow_path_failure_at_the_middle_key_leaves_rows_and_counts_as_they_were,
        fsb_slow_path_failure_at_the_first_key_leaves_rows_and_counts_as_they_were,
        fsb_slow_path_failure_at_the_last_key_leaves_rows_and_counts_as_they_were,
    );
}

#[test]
fn fsb_new_key_index_repeat_and_cap_rollback_cases() {
    crate::tests::test_support::run_cases!(
        fsb_a_new_key_before_the_failure_is_neither_readable_nor_listed,
        fsb_an_index_write_failure_after_a_new_state_file_removes_that_file,
        fsb_a_repeated_path_returns_to_its_value_before_the_batch,
        fsb_creates_under_a_cap_leave_the_owner_counts_exact_when_the_batch_is_refused,
        fsb_a_refused_batch_that_raised_blob_refs_never_leaves_them_lower,
    );
}

#[test]
fn fsb_torn_vs_rolled_back_fault_and_blob_ref_cases() {
    crate::tests::test_support::run_cases!(
        fsb_a_refused_batch_whose_rollback_fails_answers_the_torn_fault,
        fsb_a_refused_batch_that_was_put_back_answers_the_rolled_back_fault,
        fsb_a_shadow_that_cannot_be_removed_for_an_unwritten_row_does_not_tear_the_batch,
        fsb_a_rolled_back_batch_gives_back_the_blob_references_it_raised,
        fsb_a_torn_batch_keeps_the_blob_references_it_raised,
        fsb_an_absent_blob_on_the_batch_path_stays_the_blob_gone_fault,
    );
}

#[test]
fn fsb_pre_write_fault_unfaulted_control_and_absent_blob_cases() {
    crate::tests::test_support::run_cases!(
        fsb_a_fault_before_any_row_is_written_is_a_rolled_back_refusal_with_the_counts_restored,
        fsb_control_unfaulted_batches_land_whole,
        fsb_every_backend_refuses_a_batch_whose_last_row_names_an_absent_blob_without_writing_the_earlier_rows,
    );
}
