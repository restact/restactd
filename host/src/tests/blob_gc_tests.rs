//! #722: reclaiming data blobs that no object references any more.
//!
//! Store-level cells. The scenarios in [`sc`] take a store factory and run on Mem and Fs here and on
//! PostgreSQL from `pg::blob_gc_tests`. Bytes are derived from a per-test `tag`, so a shared database stays
//! clean, and every scenario deletes what it wrote. The ids (U1.., R1..) name the cells of the design's
//! test plan.

use crate::store::{sha256_hex, Attrs, BlobPin, FsStore, MemStore, Reclaimed, Store};
use crate::tests::BlobUnbounded;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

pub(crate) mod sc {
    use super::*;

    /// Opens a store with the given per-owner object cap.
    pub(crate) type Open<'a> = &'a dyn Fn(Option<u64>) -> Arc<dyn Store>;

    /// A data blob: bytes unique to the test, and their content address.
    pub(crate) struct Blob {
        pub(crate) sha: String,
        pub(crate) bytes: Vec<u8>,
    }

    pub(crate) fn blob(tag: &str, name: &str) -> Blob {
        let bytes = format!("blob-gc:{tag}:{name}").into_bytes();
        Blob { sha: sha256_hex(&bytes), bytes }
    }

    pub(crate) fn scope(tag: &str) -> String {
        format!("{tag}-scope")
    }

    pub(crate) fn pin(tag: &str, tree: &str) -> BlobPin {
        BlobPin { scope: scope(tag), tree: tree.to_string() }
    }

    pub(crate) fn p(tag: &str, name: &str) -> String {
        format!("{tag}/{name}")
    }

    /// A row that references `b`, as the host writes one.
    pub(crate) fn row(b: &Blob) -> Attrs {
        Attrs::from([
            ("$blob".to_string(), b.sha.clone().into()),
            ("$blob-size".to_string(), b.bytes.len().into()),
            ("$blob-type".to_string(), "application/octet-stream".into()),
        ])
    }

    pub(crate) fn owned_row(b: &Blob, owner: &str) -> Attrs {
        let mut a = row(b);
        a.insert("$owner".to_string(), owner.into());
        a
    }

    /// A row with no blob: a JSON-only object.
    pub(crate) fn plain() -> Attrs {
        Attrs::from([("k".to_string(), "v".into())])
    }

    pub(crate) fn present(s: &dyn Store, b: &Blob) -> bool {
        s.blob_unbounded(&b.sha).unwrap().is_some()
    }

    #[track_caller]
    pub(crate) fn assert_gone(s: &dyn Store, b: &Blob, what: &str) {
        assert!(!present(s, b), "{what}: blob {} is still stored", b.sha);
    }

    #[track_caller]
    pub(crate) fn assert_kept(s: &dyn Store, b: &Blob, what: &str) {
        assert!(present(s, b), "{what}: blob {} was removed", b.sha);
    }

    /// The write-through plus commit of a data blob: pin, bytes, then the row that names it.
    #[track_caller]
    pub(crate) fn commit(s: &dyn Store, path: &str, b: &Blob, pin: &BlobPin) {
        s.put_data_blob(&b.sha, &b.bytes, pin).unwrap();
        s.put_attrs(path, &row(b)).unwrap();
    }

    #[track_caller]
    pub(crate) fn release(s: &dyn Store, tag: &str, tree: Option<&str>) -> Reclaimed {
        s.release_blob_pins(&scope(tag), tree).unwrap()
    }

    /// I1: every committed row's `$blob` has its bytes.
    #[track_caller]
    pub(crate) fn assert_closed(s: &dyn Store, paths: &[String], what: &str) {
        for path in paths {
            let attrs = s.get_attrs(path).unwrap();
            if let Some(h) = attrs.get("$blob").and_then(|v| v.as_str()) {
                assert!(
                    s.blob_unbounded(h).unwrap().is_some(),
                    "{what}: I1 broken: {path} names {h} but its bytes are gone"
                );
            }
        }
    }

    /// Delete the rows and drop every pin of the scenario. Callers check the tallies next, so a failed delete fails
    /// here with its own error (an absent row deletes `Ok` on every store).
    pub(crate) fn finish(s: &dyn Store, tag: &str, paths: &[String]) {
        for path in paths {
            s.delete_attrs(path).unwrap_or_else(|e| panic!("finish: delete {path}: {e}"));
        }
        let _ = s.release_blob_pins(&scope(tag), None);
    }

    /// U1: an overwrite reclaims the blob it replaced, and keeps the new one.
    pub(crate) fn u1_overwrite_reclaims(open: Open, tag: &str) {
        let s = open(None);
        let (h1, h2) = (blob(tag, "h1"), blob(tag, "h2"));
        let path = p(tag, "p");
        commit(&*s, &path, &h1, &pin(tag, "t1"));
        release(&*s, tag, Some("t1"));
        assert_kept(&*s, &h1, "H1 is referenced by p");
        commit(&*s, &path, &h2, &pin(tag, "t2"));
        release(&*s, tag, Some("t2"));
        assert_gone(&*s, &h1, "overwriting p with H2 must reclaim H1");
        assert_kept(&*s, &h2, "the new value");
        assert_closed(&*s, std::slice::from_ref(&path), "after the overwrite");
        finish(&*s, tag, &[path]);
    }

    /// U2: deleting the object reclaims its blob.
    pub(crate) fn u2_delete_reclaims(open: Open, tag: &str) {
        let s = open(None);
        let h = blob(tag, "h");
        let path = p(tag, "p");
        commit(&*s, &path, &h, &pin(tag, "t1"));
        release(&*s, tag, Some("t1"));
        assert_kept(&*s, &h, "p still names H");
        s.delete_attrs(&path).unwrap();
        assert_gone(&*s, &h, "deleting the last object that names H must reclaim it");
        finish(&*s, tag, &[path]);
    }

    /// U3: two objects share one blob; only the last reference reclaims it. A batch that names the blob
    /// twice and drops it once leaves it.
    pub(crate) fn u3_dedup(open: Open, tag: &str) {
        let s = open(None);
        let h = blob(tag, "h");
        let (a, b, c) = (p(tag, "p"), p(tag, "q"), p(tag, "r"));
        commit(&*s, &a, &h, &pin(tag, "t1"));
        commit(&*s, &b, &h, &pin(tag, "t1"));
        release(&*s, tag, Some("t1"));
        s.put_attrs(&a, &plain()).unwrap();
        assert_kept(&*s, &h, "q still names H after p dropped it");
        s.delete_attrs(&b).unwrap();
        assert_gone(&*s, &h, "the last reference (q) is gone");

        // A batch: q and r gain H, p drops it. Two references remain.
        s.put_data_blob(&h.sha, &h.bytes, &pin(tag, "t2")).unwrap();
        s.put_attrs(&a, &row(&h)).unwrap();
        s.put_attrs_batch(&[(b.clone(), row(&h)), (c.clone(), row(&h)), (a.clone(), plain())]).unwrap();
        release(&*s, tag, Some("t2"));
        assert_kept(&*s, &h, "a batch naming H twice and dropping it once leaves two references");
        s.delete_attrs(&b).unwrap();
        assert_kept(&*s, &h, "r still names H");
        s.delete_attrs(&c).unwrap();
        assert_gone(&*s, &h, "the last reference (r) is gone");
        finish(&*s, tag, &[a, b, c]);
    }

    /// U4: a blob that is also code is never reclaimed, whichever of the two puts came first. The control
    /// shows that an unreferenced data blob IS reclaimed in the same store.
    pub(crate) fn u4_code_is_never_reclaimed(open: Open, tag: &str) {
        let s = open(None);
        let (data, code_first, data_first) = (blob(tag, "data-only"), blob(tag, "code-first"), blob(tag, "data-first"));
        let (p0, pa, pb) = (p(tag, "p0"), p(tag, "pa"), p(tag, "pb"));
        commit(&*s, &p0, &data, &pin(tag, "t0"));
        release(&*s, tag, Some("t0"));
        s.delete_attrs(&p0).unwrap();
        assert_gone(&*s, &data, "control: an unreferenced data blob is reclaimed");

        s.put_blob(&code_first.sha, &code_first.bytes).unwrap();
        commit(&*s, &pa, &code_first, &pin(tag, "ta"));
        release(&*s, tag, Some("ta"));
        s.delete_attrs(&pa).unwrap();
        assert_kept(&*s, &code_first, "code put before the data reference");

        commit(&*s, &pb, &data_first, &pin(tag, "tb"));
        release(&*s, tag, Some("tb"));
        s.put_blob(&data_first.sha, &data_first.bytes).unwrap();
        s.delete_attrs(&pb).unwrap();
        assert_kept(&*s, &data_first, "code put after the data reference");
        finish(&*s, tag, &[p0, pa, pb]);
    }

    /// U5: a pin keeps an unreferenced blob until its tree releases it.
    pub(crate) fn u5_a_pin_protects(open: Open, tag: &str) {
        let s = open(None);
        let h = blob(tag, "h");
        let q = p(tag, "q");
        commit(&*s, &q, &h, &pin(tag, "tb"));
        release(&*s, tag, Some("tb"));
        s.put_data_blob(&h.sha, &h.bytes, &pin(tag, "ta")).unwrap();
        s.delete_attrs(&q).unwrap();
        assert_kept(&*s, &h, "tree A pins H, so dropping its last reference keeps it");
        release(&*s, tag, Some("ta"));
        assert_gone(&*s, &h, "releasing the last pin of an unreferenced blob must reclaim it");
        finish(&*s, tag, &[q]);
    }

    /// U6 (Rule C): a row cannot name a blob whose bytes are absent. The refusal leaves the row and the
    /// reference counts as they were.
    pub(crate) fn u6_rule_c_refuses_an_absent_blob(open: Open, tag: &str) {
        let s = open(None);
        let h = blob(tag, "h");
        let (path, q) = (p(tag, "p"), p(tag, "q"));
        let e = s.put_attrs(&path, &row(&h)).expect_err("a row naming an absent blob must be refused");
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "the refusal is the blob-gone error: {e}");
        assert!(s.get_attrs(&path).unwrap().is_empty(), "the refused row was not written");
        // The count did not move: one commit and one delete take the blob to zero and reclaim it.
        commit(&*s, &q, &h, &pin(tag, "t1"));
        release(&*s, tag, Some("t1"));
        s.delete_attrs(&q).unwrap();
        assert_gone(&*s, &h, "a refused write must not leave a reference count behind");
        finish(&*s, tag, &[path, q]);
    }

    /// U7: writes that keep `$blob` move no reference; a write that strips it drops one.
    pub(crate) fn u7_noop_diffs_and_strip(open: Open, tag: &str) {
        let s = open(None);
        let (h, h2) = (blob(tag, "h"), blob(tag, "h2"));
        let (path, q) = (p(tag, "p"), p(tag, "q"));
        commit(&*s, &path, &h, &pin(tag, "t1"));
        release(&*s, tag, Some("t1"));
        // A JSON write that keeps `$blob`.
        let mut json = row(&h);
        json.insert("title".to_string(), "x".into());
        s.put_attrs(&path, &json).unwrap();
        assert_kept(&*s, &h, "a JSON write keeping $blob");
        // A provenance stamp.
        json.insert("$updated-by".to_string(), "alice".into());
        s.put_attrs(&path, &json).unwrap();
        assert_kept(&*s, &h, "a provenance stamp");
        // A reown.
        json.insert("$owner".to_string(), "bob".into());
        s.put_attrs_owner_move(&path, &json).unwrap();
        assert_kept(&*s, &h, "a reown");
        // None of the three counted a reference of its own: one delete reclaims.
        s.delete_attrs(&path).unwrap();
        assert_gone(&*s, &h, "no-op diffs left the count at exactly one reference");

        // A secrets-mount write replaces the whole map without `$blob`.
        commit(&*s, &q, &h2, &pin(tag, "t2"));
        release(&*s, tag, Some("t2"));
        s.put_attrs(&q, &plain()).unwrap();
        assert_gone(&*s, &h2, "a write whose map has no $blob drops the reference and reclaims");
        finish(&*s, tag, &[path, q]);
    }

    /// U8: batches. A path repeated within a batch; and a refused batch changes nothing.
    pub(crate) fn u8_batch(open: Open, tag: &str) {
        let s = open(None);
        let (h1, h2) = (blob(tag, "h1"), blob(tag, "h2"));
        let path = p(tag, "p");
        s.put_data_blob(&h1.sha, &h1.bytes, &pin(tag, "t1")).unwrap();
        s.put_data_blob(&h2.sha, &h2.bytes, &pin(tag, "t1")).unwrap();
        s.put_attrs_batch(&[(path.clone(), row(&h1)), (path.clone(), row(&h2)), (path.clone(), row(&h1))]).unwrap();
        release(&*s, tag, Some("t1"));
        assert_gone(&*s, &h2, "H2 was named and dropped within the batch");
        assert_kept(&*s, &h1, "H1 is the final value of p");
        assert_closed(&*s, std::slice::from_ref(&path), "after the repeated-path batch");
        s.delete_attrs(&path).unwrap();
        assert_gone(&*s, &h1, "H1 held exactly one reference");

        // A batch the owner cap refuses: pb would be alice's second object, past a cap of one.
        let capped = open(Some(1));
        // A per-run owner: a shared PG database holds other tests' rows owned by literal names.
        let owner = format!("alice-{tag}");
        let (ha, hb) = (blob(tag, "ha"), blob(tag, "hb"));
        let (pa, pb) = (p(tag, "pa"), p(tag, "pb"));
        capped.put_data_blob(&ha.sha, &ha.bytes, &pin(tag, "t2")).unwrap();
        capped.put_attrs(&pa, &owned_row(&ha, &owner)).unwrap();
        release(&*capped, tag, Some("t2"));
        capped.put_data_blob(&hb.sha, &hb.bytes, &pin(tag, "t3")).unwrap();
        let mut stripped = plain();
        stripped.insert("$owner".to_string(), owner.clone().into());
        let e = capped
            .put_attrs_batch(&[(pb.clone(), owned_row(&hb, &owner)), (pa.clone(), stripped)])
            .expect_err("the batch is over the owner cap");
        assert!(crate::store::object_quota_refusal(&e).is_some(), "the typed cap refusal: {e:?}");
        assert!(
            capped.get_attrs(&pa).unwrap().get("$blob").is_some_and(|v| v == ha.sha.as_str()),
            "the refused batch left pa naming HA"
        );
        assert!(capped.get_attrs(&pb).unwrap().is_empty(), "the refused batch wrote no pb");
        assert_kept(&*capped, &ha, "a refused batch deletes nothing");
        // HB never got a reference: releasing its pin reclaims it.
        release(&*capped, tag, Some("t3"));
        assert_gone(&*capped, &hb, "a refused batch must not leave a reference on HB");
        capped.delete_attrs(&pa).unwrap();
        assert_gone(&*capped, &ha, "HA held exactly one reference");
        finish(&*capped, tag, &[pa, pb]);
        finish(&*s, tag, &[path]);
    }

    /// U9: release is idempotent, and a scope release clears every tree under it.
    pub(crate) fn u9_release_is_idempotent_and_scope_wide(open: Open, tag: &str) {
        let s = open(None);
        let (h1, h2, h3) = (blob(tag, "h1"), blob(tag, "h2"), blob(tag, "h3"));
        s.put_data_blob(&h1.sha, &h1.bytes, &pin(tag, "t1")).unwrap();
        s.put_data_blob(&h2.sha, &h2.bytes, &pin(tag, "t2")).unwrap();
        s.put_data_blob(&h3.sha, &h3.bytes, &pin(tag, "t3")).unwrap();
        s.put_data_blob(&h3.sha, &h3.bytes, &pin(tag, "t4")).unwrap();

        let first = release(&*s, tag, Some("t1"));
        assert_eq!(first, Reclaimed { blobs: 1, bytes: h1.bytes.len() as u64 }, "releasing t1 frees H1 and reports it");
        assert_gone(&*s, &h1, "released tree");
        assert_kept(&*s, &h2, "another tree's pin");
        let again = release(&*s, tag, Some("t1"));
        assert_eq!(again, Reclaimed::default(), "a second release of t1 frees nothing");

        let rest = release(&*s, tag, None);
        assert_eq!(
            rest,
            Reclaimed { blobs: 2, bytes: (h2.bytes.len() + h3.bytes.len()) as u64 },
            "a scope release clears t2, t3 and t4"
        );
        assert_gone(&*s, &h2, "scope release");
        assert_gone(&*s, &h3, "scope release (pinned by two trees)");
        finish(&*s, tag, &[]);
    }

    /// U14: `wipe_all` clears the reference counts and the pins, not only the bytes.
    pub(crate) fn u14_wipe_clears_meta_and_pins(open: Open, tag: &str) {
        let s = open(None);
        let (h1, h2) = (blob(tag, "h1"), blob(tag, "h2"));
        let (path, q) = (p(tag, "p"), p(tag, "q"));
        commit(&*s, &path, &h1, &pin(tag, "t1"));
        release(&*s, tag, Some("t1"));
        s.put_data_blob(&h2.sha, &h2.bytes, &pin(tag, "t2")).unwrap(); // pending, never released
        s.wipe_all().unwrap();
        assert_gone(&*s, &h1, "wipe_all removes the bytes");
        assert_gone(&*s, &h2, "wipe_all removes pending bytes");

        // A stale count on H1 would keep it forever; a stale pin on H2 would keep it past its release.
        commit(&*s, &q, &h1, &pin(tag, "t3"));
        release(&*s, tag, Some("t3"));
        s.delete_attrs(&q).unwrap();
        assert_gone(&*s, &h1, "wipe_all cleared H1's reference count");
        s.put_data_blob(&h2.sha, &h2.bytes, &pin(tag, "t4")).unwrap();
        release(&*s, tag, Some("t4"));
        assert_gone(&*s, &h2, "wipe_all cleared the pin on H2");
        finish(&*s, tag, &[path, q]);
    }

    /// The Mem and Fs stores for the hook races, with the test seams of both.
    pub(crate) trait Rig {
        fn store(&self) -> Arc<dyn Store>;
        fn after_next_pin(&self, f: Box<dyn FnOnce() + Send>);
        fn after_next_reclaim_decision(&self, f: Box<dyn FnOnce() + Send>);
    }

    const WAIT: Duration = Duration::from_secs(5);

    /// R1a: a reclaimer has decided to delete H (the last reference is gone) and a writer of the same bytes
    /// arrives. Whichever order the per-blob lock gives, the writer commits and the bytes are there.
    pub(crate) fn r1a_reclaim_decided_then_a_writer_arrives(rig: &dyn Rig, tag: &str) {
        let s = rig.store();
        let h = Arc::new(blob(tag, "h"));
        let (path, q) = (p(tag, "p"), p(tag, "q"));
        commit(&*s, &path, &h, &pin(tag, "t0"));
        release(&*s, tag, Some("t0"));

        let (decided_tx, decided_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        rig.after_next_reclaim_decision(Box::new(move || {
            let _ = decided_tx.send(());
            let _ = go_rx.recv_timeout(Duration::from_secs(10));
        }));
        let (s1, p1) = (s.clone(), path.clone());
        let reclaimer = std::thread::spawn(move || s1.delete_attrs(&p1));
        decided_rx
            .recv_timeout(WAIT)
            .expect("the reclaim-decision hook never fired: dropping the last reference did not reach a reclaim");
        let (s2, h2, q2, t) = (s.clone(), h.clone(), q.clone(), pin(tag, "tw"));
        let writer = std::thread::spawn(move || -> std::io::Result<()> {
            s2.put_data_blob(&h2.sha, &h2.bytes, &t)?;
            s2.put_attrs(&q2, &row(&h2))
        });
        std::thread::sleep(Duration::from_millis(100));
        let _ = go_tx.send(());
        reclaimer.join().unwrap().unwrap();
        writer.join().unwrap().expect("a writer that pinned before committing is never refused");
        assert_kept(&*s, &h, "the writer's commit");
        assert_closed(&*s, &[path.clone(), q.clone()], "after the race");
        release(&*s, tag, Some("tw"));
        assert_kept(&*s, &h, "q references H after the writer's release");
        s.delete_attrs(&q).unwrap();
        assert_gone(&*s, &h, "the last reference is gone");
        finish(&*s, tag, &[path, q]);
    }

    /// R1b: a writer has pinned H and not yet written its bytes while the last reference is dropped. The
    /// pin keeps H, and the writer's commit finds the bytes.
    pub(crate) fn r1b_pinned_writer_survives_the_last_reference_dropping(rig: &dyn Rig, tag: &str) {
        let s = rig.store();
        let h = Arc::new(blob(tag, "h"));
        let (path, q) = (p(tag, "p"), p(tag, "q"));
        commit(&*s, &path, &h, &pin(tag, "t0"));
        release(&*s, tag, Some("t0"));

        let (pinned_tx, pinned_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        rig.after_next_pin(Box::new(move || {
            let _ = pinned_tx.send(());
            let _ = go_rx.recv_timeout(Duration::from_secs(10));
        }));
        let (s2, h2, q2, t) = (s.clone(), h.clone(), q.clone(), pin(tag, "tw"));
        let writer = std::thread::spawn(move || -> std::io::Result<()> {
            s2.put_data_blob(&h2.sha, &h2.bytes, &t)?;
            s2.put_attrs(&q2, &row(&h2))
        });
        pinned_rx
            .recv_timeout(WAIT)
            .expect("the pin hook never fired: put_data_blob did not pin before writing the bytes");
        let (s1, p1) = (s.clone(), path.clone());
        let reclaimer = std::thread::spawn(move || s1.delete_attrs(&p1));
        std::thread::sleep(Duration::from_millis(100));
        let _ = go_tx.send(());
        reclaimer.join().unwrap().unwrap();
        writer.join().unwrap().expect("a writer that pinned before committing is never refused");
        assert_kept(&*s, &h, "the pin kept H through the last reference dropping");
        assert_closed(&*s, &[path.clone(), q.clone()], "after the race");
        release(&*s, tag, Some("tw"));
        assert_kept(&*s, &h, "q references H");
        s.delete_attrs(&q).unwrap();
        assert_gone(&*s, &h, "the last reference is gone");
        finish(&*s, tag, &[path, q]);
    }

    /// R1c: as R1b, but the writer never commits (it traps). Releasing its tree reclaims the blob.
    pub(crate) fn r1c_pinned_writer_that_never_commits_is_reclaimed_on_release(rig: &dyn Rig, tag: &str) {
        let s = rig.store();
        let h = Arc::new(blob(tag, "h"));
        let path = p(tag, "p");
        commit(&*s, &path, &h, &pin(tag, "t0"));
        release(&*s, tag, Some("t0"));

        let (pinned_tx, pinned_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        rig.after_next_pin(Box::new(move || {
            let _ = pinned_tx.send(());
            let _ = go_rx.recv_timeout(Duration::from_secs(10));
        }));
        let (s2, h2, t) = (s.clone(), h.clone(), pin(tag, "tw"));
        let writer = std::thread::spawn(move || s2.put_data_blob(&h2.sha, &h2.bytes, &t));
        pinned_rx
            .recv_timeout(WAIT)
            .expect("the pin hook never fired: put_data_blob did not pin before writing the bytes");
        let (s1, p1) = (s.clone(), path.clone());
        let reclaimer = std::thread::spawn(move || s1.delete_attrs(&p1));
        std::thread::sleep(Duration::from_millis(100));
        let _ = go_tx.send(());
        reclaimer.join().unwrap().unwrap();
        writer.join().unwrap().unwrap();
        assert_kept(&*s, &h, "the pin keeps H while the writer's tree is open");
        release(&*s, tag, Some("tw"));
        assert_gone(&*s, &h, "the writer's tree ended without a commit, so H is reclaimed");
        finish(&*s, tag, &[path]);
    }

    /// A xorshift generator, so the stress threads need no dependency and replay from a seed.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// What a stress run leaves behind: the blobs and paths it used.
    pub(crate) struct StressEnd {
        pub(crate) blobs: Vec<Blob>,
        pub(crate) paths: Vec<String>,
    }

    /// R2/R3/R4: `threads` threads, spread over `handles` (one store, or two handles on one directory or
    /// database), each running `iters` of pin -> write -> commit -> release, plain overwrite and delete over
    /// four paths and three byte strings. After every commit the bytes are there (the pin is still held),
    /// and no commit is ever refused. At the end I1 holds and the blobs present are exactly the referenced
    /// ones. The rows are left in place for the caller's own cross-checks; call [`stress_cleanup`] after.
    pub(crate) fn r2_stress(
        handles: Vec<Arc<dyn Store>>,
        threads: usize,
        iters: usize,
        tag: &str,
        blobs_on_disk: Option<&dyn Fn() -> BTreeSet<String>>,
    ) -> StressEnd {
        let blobs: Arc<Vec<Blob>> = Arc::new((0..3).map(|i| blob(tag, &format!("s{i}"))).collect());
        let paths: Arc<Vec<String>> = Arc::new((0..4).map(|i| p(tag, &format!("o{i}"))).collect());
        let failures = Arc::new(Mutex::new(Vec::<String>::new()));
        let tree_seq = Arc::new(AtomicU64::new(0));
        let mut joins = Vec::new();
        for t in 0..threads {
            let (s, blobs, paths, failures, tree_seq) =
                (handles[t % handles.len()].clone(), blobs.clone(), paths.clone(), failures.clone(), tree_seq.clone());
            let scope = format!("{tag}-w{t}");
            joins.push(std::thread::spawn(move || {
                let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ ((t as u64 + 1) * 0x1_0000_0001));
                let fail = |m: String| {
                    let mut f = failures.lock().unwrap();
                    if f.len() < 10 {
                        f.push(m);
                    }
                };
                for _ in 0..iters {
                    let op = rng.next() % 10;
                    let path = &paths[(rng.next() % 4) as usize];
                    match op {
                        0..=6 => {
                            let b = &blobs[(rng.next() % 3) as usize];
                            let tree = tree_seq.fetch_add(1, Ordering::Relaxed).to_string();
                            let pin = BlobPin { scope: scope.clone(), tree: tree.clone() };
                            if let Err(e) = s.put_data_blob(&b.sha, &b.bytes, &pin) {
                                fail(format!("put_data_blob: {e}"));
                                continue;
                            }
                            match s.put_attrs(path, &row(b)) {
                                Ok(()) => match s.blob_unbounded(&b.sha) {
                                    Ok(Some(_)) => {}
                                    other => {
                                        fail(format!("{path}: committed {} but its bytes are gone ({other:?})", b.sha))
                                    }
                                },
                                Err(e) => fail(format!("{path}: a pinned commit was refused: {e}")),
                            }
                            if let Err(e) = s.release_blob_pins(&scope, Some(&tree)) {
                                fail(format!("release: {e}"));
                            }
                        }
                        7 | 8 => {
                            if let Err(e) = s.put_attrs(path, &plain()) {
                                fail(format!("{path}: overwrite: {e}"));
                            }
                        }
                        _ => {
                            if let Err(e) = s.delete_attrs(path) {
                                fail(format!("{path}: delete: {e}"));
                            }
                        }
                    }
                }
            }));
        }
        for j in joins {
            j.join().unwrap();
        }
        let failures = failures.lock().unwrap().clone();
        assert!(failures.is_empty(), "stress failures: {failures:#?}");
        let s = &handles[0];
        for t in 0..threads {
            s.release_blob_pins(&format!("{tag}-w{t}"), None).unwrap();
        }
        assert_closed(&**s, &paths, "after the stress run");
        let referenced: BTreeSet<String> = paths
            .iter()
            .filter_map(|path| s.get_attrs(path).unwrap().get("$blob").and_then(|v| v.as_str().map(str::to_string)))
            .collect();
        for b in blobs.iter() {
            assert_eq!(
                present(&**s, b),
                referenced.contains(&b.sha),
                "after the run blob {} must be stored exactly when a row names it",
                b.sha
            );
        }
        if let Some(list) = blobs_on_disk {
            assert_eq!(list(), referenced, "the blobs on disk are exactly the referenced ones");
        }
        StressEnd {
            blobs: Arc::try_unwrap(blobs).ok().expect("the worker threads are joined"),
            paths: (*paths).clone(),
        }
    }

    /// Delete every row of a stress run: no blob may be left.
    pub(crate) fn stress_cleanup(s: &dyn Store, end: &StressEnd) {
        for path in &end.paths {
            s.delete_attrs(path).unwrap();
        }
        for b in &end.blobs {
            assert_gone(s, b, "after every row is deleted");
        }
    }
}

fn mem_open(cap: Option<u64>) -> Arc<dyn Store> {
    Arc::new(MemStore::with_object_cap(cap))
}

fn fs_open(dir: &Path) -> impl Fn(Option<u64>) -> Arc<dyn Store> + '_ {
    move |cap| Arc::new(FsStore::open_with_object_cap(dir, cap).unwrap())
}

/// The shas of the `*.wasm` files under `<root>/blobs`.
fn fs_blob_shas(root: &Path) -> BTreeSet<String> {
    std::fs::read_dir(root.join("blobs"))
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".wasm").map(str::to_string)
        })
        .collect()
}

#[test]
#[allow(clippy::type_complexity)]
fn u1_to_u9_and_u14_blob_gc_core_cases_mem_and_fs() {
    let cases: &[(&str, for<'a> fn(sc::Open<'a>, &str))] = &[
        ("u1", sc::u1_overwrite_reclaims),
        ("u2", sc::u2_delete_reclaims),
        ("u3", sc::u3_dedup),
        ("u4", sc::u4_code_is_never_reclaimed),
        ("u5", sc::u5_a_pin_protects),
        ("u6", sc::u6_rule_c_refuses_an_absent_blob),
        ("u7", sc::u7_noop_diffs_and_strip),
        ("u8", sc::u8_batch),
        ("u9", sc::u9_release_is_idempotent_and_scope_wide),
        ("u14", sc::u14_wipe_clears_meta_and_pins),
    ];
    for &(tag, run) in cases {
        run(&mem_open, tag);
        let tmp = tempfile::tempdir().unwrap();
        let f = fs_open(tmp.path());
        run(&f, tag);
    }
}

// ---- U10: Fs failure orderings ------------------------------------------------------------

/// U10 (a): the state-file write fails after the counts moved. The restore leaves the old blob counted
/// (never low: it is still referenced by the row that stays) and the owner count where it was.
fn u10_fs_a_failed_state_write_never_leaves_a_count_low() {
    use sc::*;
    let tmp = tempfile::tempdir().unwrap();
    let s = Arc::new(FsStore::open(tmp.path()).unwrap());
    let tag = "u10a";
    let (h1, h2) = (blob(tag, "h1"), blob(tag, "h2"));
    let path = p(tag, "p");
    s.put_data_blob(&h1.sha, &h1.bytes, &pin(tag, "t1")).unwrap();
    s.put_attrs(&path, &owned_row(&h1, "alice")).unwrap();
    release(&*s, tag, Some("t1"));
    assert_eq!(s.owner_object_count("alice").unwrap(), 1);

    s.put_data_blob(&h2.sha, &h2.bytes, &pin(tag, "t2")).unwrap();
    s.set_fail_state_write(true);
    let r = s.put_attrs(&path, &owned_row(&h2, "alice"));
    s.set_fail_state_write(false);
    r.expect_err("the injected state write failure must surface");
    assert!(
        s.get_attrs(&path).unwrap().get("$blob").is_some_and(|v| v == h1.sha.as_str()),
        "the failed write left p naming H1"
    );
    assert_kept(&*s, &h1, "H1 is still referenced by the row that stayed (its count must not drop)");
    assert!(s.owner_object_count("alice").unwrap() >= 1, "the owner count is never low");
    // The restore put H2's count back: with no reference and its pin released it is reclaimed.
    release(&*s, tag, Some("t2"));
    assert_gone(&*s, &h2, "a failed state write restores H2's reference count");
    s.delete_attrs(&path).unwrap();
    assert_gone(&*s, &h1, "H1's count was exact: one reference");
}

/// U10 (b): the state file lands and the index write fails (`fail_index_write`). The row exists and names
/// its blob, so its count must stay at least that high: releasing the pin must not reclaim the bytes.
fn u10_fs_a_failed_index_write_keeps_the_blob_of_the_row_that_landed() {
    use sc::*;
    let tmp = tempfile::tempdir().unwrap();
    let s = Arc::new(FsStore::open(tmp.path()).unwrap());
    let tag = "u10b";
    let (h, ctl) = (blob(tag, "h"), blob(tag, "ctl"));
    let path = p(tag, "p");
    s.put_data_blob(&h.sha, &h.bytes, &pin(tag, "t1")).unwrap();
    s.set_fail_index_write(true);
    let r = s.put_attrs(&path, &owned_row(&h, "alice"));
    s.set_fail_index_write(false);
    r.expect_err("the injected index write failure must surface");
    assert!(
        s.get_attrs(&path).unwrap().get("$blob").is_some_and(|v| v == h.sha.as_str()),
        "setup: the state file landed before the index write failed"
    );
    assert!(s.owner_object_count("alice").unwrap() >= 1, "the owner stays charged: never low");
    release(&*s, tag, Some("t1"));
    assert_kept(&*s, &h, "the landed row names H, so releasing the pin must not reclaim it (count never low)");
    // Control: the same sequence without a row reclaims.
    s.put_data_blob(&ctl.sha, &ctl.bytes, &pin(tag, "t2")).unwrap();
    release(&*s, tag, Some("t2"));
    assert_gone(&*s, &ctl, "control: a pinned blob nothing names is reclaimed on release");
    let _ = s.delete_attrs(&path);
}

// ---- U11: Fs boot ---------------------------------------------------------------------------

fn read_dir_map(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .map(|e| {
                let e = e.unwrap();
                (e.file_name().into_string().unwrap(), std::fs::read(e.path()).unwrap())
            })
            .collect(),
        Err(_) => BTreeMap::new(),
    }
}

/// U11: delete `blob-refs/`, reopen, rebuild: identical meta for the live and code blobs. Pins are
/// dropped at boot. The post-bootstrap pass removes the orphan and the abandoned pin's blob, and keeps a
/// referenced blob, a history-ring blob and a runner put after the rebuild.
fn u11_fs_boot_rebuilds_meta_and_the_pass_removes_only_unreferenced_blobs() {
    use sc::*;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let tag = "u11";
    let (live, current, history, runner, orphan, abandoned) = (
        blob(tag, "live"),
        blob(tag, "current"),
        blob(tag, "history"),
        blob(tag, "runner"),
        blob(tag, "orphan"),
        blob(tag, "abandoned"),
    );
    let path = p(tag, "p");
    let s = FsStore::open(root).unwrap();
    commit(&s, &path, &live, &pin(tag, "t1"));
    release(&s, tag, Some("t1"));
    s.put_blob(&current.sha, &current.bytes).unwrap();
    s.put_blob(&history.sha, &history.bytes).unwrap();
    let rec: crate::store::DeploymentRecord = serde_json::from_value(serde_json::json!({
        "route": "things:poke", "kind": "action", "sha256": current.sha,
        "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1,
        "history": [{"sha256": history.sha, "kind": "action", "superseded_at_unix": 1}]
    }))
    .unwrap();
    s.put_deployment(&rec).unwrap();

    let before = read_dir_map(&root.join("blob-refs"));
    for b in [&live, &current, &history] {
        assert!(
            before.contains_key(&format!("{}.json", b.sha)),
            "blob-refs/ has no meta file for {} (have {:?})",
            b.sha,
            before.keys().collect::<Vec<_>>()
        );
    }
    // A leftover no row names, and a blob a crashed invocation pinned and never released.
    std::fs::write(root.join("blobs").join(format!("{}.wasm", orphan.sha)), &orphan.bytes).unwrap();
    s.put_data_blob(&abandoned.sha, &abandoned.bytes, &pin(tag, "crashed")).unwrap();
    drop(s);

    std::fs::remove_dir_all(root.join("blob-refs")).unwrap();
    let s2 = FsStore::open(root).unwrap();
    s2.recount_blob_refs().unwrap();
    let after = read_dir_map(&root.join("blob-refs"));
    for b in [&live, &current, &history] {
        let name = format!("{}.json", b.sha);
        assert_eq!(after.get(&name), before.get(&name), "the rebuild reproduces the meta of {}", b.sha);
    }
    s2.put_blob(&runner.sha, &runner.bytes).unwrap(); // bootstrap re-registers the runners after the rebuild
    s2.reclaim_unreferenced_blobs().unwrap();
    assert_gone(&s2, &orphan, "a blob nothing references");
    assert_gone(&s2, &abandoned, "the boot rebuild dropped the crashed invocation's pin");
    assert_kept(&s2, &live, "a referenced data blob");
    assert_kept(&s2, &current, "a deployment's blob");
    assert_kept(&s2, &history, "a history-ring blob");
    assert_kept(&s2, &runner, "a runner registered after the rebuild");
    assert_closed(&s2, &[path], "after the boot pass");
}

// ---- U12: the code `put_blob` callers ---------------------------------------------------

/// The production source of `src`, cut at the first `#[cfg(test)]` module.
fn production_source(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let cut = (0..lines.len())
        .find(|&i| {
            lines[i].trim() == "#[cfg(test)]"
                && lines.get(i + 1).is_some_and(|n| {
                    let n = n.trim_start();
                    n.starts_with("mod ") || n.starts_with("pub(crate) mod ") || n.starts_with("pub mod ")
                })
        })
        .unwrap_or(lines.len());
    lines[..cut].join("\n")
}

/// `file -> call count` of `needle` over the production source of `host/src`.
fn call_sites(needle: &str) -> BTreeMap<String, usize> {
    fn walk(dir: &Path, root: &Path, needle: &str, out: &mut BTreeMap<String, usize>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                walk(&path, root, needle, out);
                continue;
            }
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") {
                continue;
            }
            let src = production_source(&std::fs::read_to_string(&path).unwrap());
            let n = src
                .lines()
                .filter(|l| !l.trim_start().starts_with("//") && l.contains(needle) && !l.contains("self.put_blob("))
                .count();
            if n > 0 {
                out.insert(path.strip_prefix(root).unwrap().to_string_lossy().into_owned(), n);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = BTreeMap::new();
    walk(&root, &root, needle, &mut out);
    out
}

/// U12: `put_blob` marks a blob as code, so only the deploy paths (a component, a script source and the
/// two runners) may call it. Data goes through `put_data_blob`. A new caller must think about `code`.
fn u12_only_the_four_deploy_sites_call_put_blob_and_data_uses_put_data_blob() {
    let code = call_sites(".put_blob(");
    assert_eq!(
        code,
        BTreeMap::from([("wasm_exec/deploy.rs".to_string(), 4)]),
        "the code put_blob callers must be exactly the four in wasm_exec/deploy.rs (component, script \
         source, the two runners); data writers must call put_data_blob"
    );
    let data = call_sites(".put_data_blob(");
    assert_eq!(
        data,
        BTreeMap::from([("wasm_exec.rs".to_string(), 2), ("wasm_exec/data.rs".to_string(), 1)]),
        "the data writers: the blob funnel (data.rs) and the two set-bytes sites (wasm_exec.rs)"
    );
}

// ---- U13: the checkpoint hold ---------------------------------------------------------------

/// U13: a live checkpoint is parked between `state/` and `blobs/`. An overwrite during the park must not
/// delete the blob the copied `state/` still names; the snapshot verifies; afterwards the blob is gone.
fn u13_fs_a_live_checkpoint_defers_reclaim_until_the_copy_ends() {
    use sc::*;
    let tmp = tempfile::tempdir().unwrap();
    let s = Arc::new(FsStore::open(tmp.path()).unwrap());
    let tag = "u13";
    let (h1, h2) = (blob(tag, "h1"), blob(tag, "h2"));
    let path = p(tag, "p");
    commit(&*s, &path, &h1, &pin(tag, "t1"));
    release(&*s, tag, Some("t1"));

    let park = tempfile::tempdir().unwrap();
    s.pause_next_checkpoint_in(park.path().to_path_buf());
    let snap_root = tempfile::tempdir().unwrap();
    let snap = snap_root.path().join("snap");
    let (s2, snap2) = (s.clone(), snap.clone());
    let copier = std::thread::spawn(move || s2.checkpoint(&snap2));
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while !park.path().join("reached").exists() {
        assert!(std::time::Instant::now() < end, "the checkpoint never reached its pause point");
        std::thread::sleep(Duration::from_millis(10));
    }

    commit(&*s, &path, &h2, &pin(tag, "t2"));
    release(&*s, tag, Some("t2"));
    assert_kept(&*s, &h1, "H1 is named by the already-copied state/, so the hold keeps it during the copy");

    std::fs::write(park.path().join("release"), b"").unwrap();
    copier.join().unwrap().expect("the checkpoint succeeds");
    if let Err(e) = crate::store::verify_snapshot(&snap) {
        panic!("the snapshot is not reference-closed: {e}");
    }
    assert_gone(&*s, &h1, "after the checkpoint the deferred reclaim removes H1");
    assert_kept(&*s, &h2, "the new value");
    let _ = s.delete_attrs(&path);
}

// ---- R1: deterministic races (Mem and Fs hooks) ------------------------------------------

struct MemRig(Arc<MemStore>);
impl sc::Rig for MemRig {
    fn store(&self) -> Arc<dyn Store> {
        self.0.clone()
    }
    fn after_next_pin(&self, f: Box<dyn FnOnce() + Send>) {
        self.0.blob_gc_hooks().after_next_pin(f)
    }
    fn after_next_reclaim_decision(&self, f: Box<dyn FnOnce() + Send>) {
        self.0.blob_gc_hooks().after_next_reclaim_decision(f)
    }
}

struct FsRig(Arc<FsStore>);
impl sc::Rig for FsRig {
    fn store(&self) -> Arc<dyn Store> {
        self.0.clone()
    }
    fn after_next_pin(&self, f: Box<dyn FnOnce() + Send>) {
        self.0.blob_gc_hooks().after_next_pin(f)
    }
    fn after_next_reclaim_decision(&self, f: Box<dyn FnOnce() + Send>) {
        self.0.blob_gc_hooks().after_next_reclaim_decision(f)
    }
}

#[test]
fn u10_to_u13_fs_failure_boot_and_checkpoint_cases() {
    crate::tests::test_support::run_cases!(
        u10_fs_a_failed_state_write_never_leaves_a_count_low,
        u10_fs_a_failed_index_write_keeps_the_blob_of_the_row_that_landed,
        u11_fs_boot_rebuilds_meta_and_the_pass_removes_only_unreferenced_blobs,
        u12_only_the_four_deploy_sites_call_put_blob_and_data_uses_put_data_blob,
        u13_fs_a_live_checkpoint_defers_reclaim_until_the_copy_ends,
    );
}

#[test]
#[allow(clippy::type_complexity)]
fn r1_race_cells_mem_and_fs() {
    let cases: &[(&str, fn(&dyn sc::Rig, &str))] = &[
        ("r1a", sc::r1a_reclaim_decided_then_a_writer_arrives),
        ("r1b", sc::r1b_pinned_writer_survives_the_last_reference_dropping),
        ("r1c", sc::r1c_pinned_writer_that_never_commits_is_reclaimed_on_release),
    ];
    for &(tag, scenario) in cases {
        scenario(&MemRig(Arc::new(MemStore::new())), tag);
        let tmp = tempfile::tempdir().unwrap();
        scenario(&FsRig(Arc::new(FsStore::open(tmp.path()).unwrap())), tag);
    }
}

// ---- R2 / R3: stress ---------------------------------------------------------------------

fn r2_stress_mem_8_threads_never_removes_a_live_blob_and_leaves_no_orphan() {
    let s = mem_open(None);
    let end = sc::r2_stress(vec![s.clone()], 8, 2_000, "r2m", None);
    sc::stress_cleanup(&*s, &end);
}

fn r2_stress_fs_8_threads_never_removes_a_live_blob_and_leaves_no_orphan() {
    let tmp = tempfile::tempdir().unwrap();
    let s = fs_open(tmp.path())(None);
    let root = tmp.path().to_path_buf();
    let end = sc::r2_stress(vec![s.clone()], 8, 2_000, "r2f", Some(&|| fs_blob_shas(&root)));
    sc::stress_cleanup(&*s, &end);
}

/// R3: the parent and a worker are two `FsStore` handles on one directory.
fn r3_stress_fs_two_handles_on_one_directory_never_remove_a_live_blob() {
    let tmp = tempfile::tempdir().unwrap();
    let open = fs_open(tmp.path());
    let (parent, worker) = (open(None), open(None));
    let root = tmp.path().to_path_buf();
    let end = sc::r2_stress(vec![parent.clone(), worker], 8, 2_000, "r3f", Some(&|| fs_blob_shas(&root)));
    sc::stress_cleanup(&*parent, &end);
}

#[test]
fn r2_and_r3_stress_mem_and_fs() {
    crate::tests::test_support::run_cases!(
        r2_stress_mem_8_threads_never_removes_a_live_blob_and_leaves_no_orphan,
        r2_stress_fs_8_threads_never_removes_a_live_blob_and_leaves_no_orphan,
        r3_stress_fs_two_handles_on_one_directory_never_remove_a_live_blob,
    );
}

// ---- a release ended mid-way, as the isolation parent's SIGKILL ends it --------------------

/// What the Fs store holds for `sha` under `root`: every file whose name carries it (the bytes, the meta
/// and the scope's pin-index entry).
fn files_naming(root: &Path, sha: &str) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, sha: &str, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, sha, out);
            } else if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains(sha)) {
                out.push(p.strip_prefix(root).unwrap_or(&p).display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, sha, &mut out);
    out.sort();
    out
}

/// A worker's pinned, unreferenced blob whose tree release is ended at `point`, then the parent's
/// scope-wide release. The parent's handle is opened first, as the server's is before any worker exists.
fn fs_killed_release_leaves(point: crate::store::ReleaseKillPoint, tag: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let parent = FsStore::open(dir.path()).unwrap();
    let worker = FsStore::open_for_worker(dir.path(), None, None).unwrap();
    let b = sc::blob(tag, "b");
    worker.put_data_blob(&b.sha, &b.bytes, &sc::pin(tag, "tree")).unwrap();
    assert_eq!(files_naming(dir.path(), &b.sha).len(), 3, "setup: bytes, meta and pin-index entry");

    worker.blob_gc_hooks().kill_next_release_at(point);
    let ended = worker.release_blob_pins(&sc::scope(tag), Some("tree"));
    assert!(ended.is_err(), "the kill point {point:?} did not fire: the release ran to its end");

    parent.release_blob_pins(&sc::scope(tag), None).unwrap();
    files_naming(dir.path(), &b.sha)
}

/// Killed releases across all three kill points leave nothing after the parent's release.
///
/// `fs_a_release_killed_after_its_meta_step_leaves_nothing_after_the_parents_release`: A kill after the meta change and before the pin-index entry is removed leaves an entry the parent's
/// release visits, because it reads the index directory.
///
/// `fs_a_release_killed_between_the_bytes_and_the_meta_leaves_nothing_after_the_parents_release`: A kill between the bytes' removal and the meta's removal leaves a pinned meta with no bytes.
///
/// `fs_a_release_killed_before_it_changes_anything_is_cleaned_up_by_the_parents_release`: A kill before the release changes anything leaves the pin and its index entry, which the parent's
/// release finds and reclaims.
fn fs_killed_releases_leave_nothing_after_parents_release() {
    use crate::store::ReleaseKillPoint::*;
    for (point, tag) in [(AfterMetaStep, "k1fs"), (AfterBytesRemoved, "k2fs"), (BeforeUnpin, "k3fs")] {
        let left = fs_killed_release_leaves(point, tag);
        assert!(left.is_empty(), "{point:?}: files still hold the blob after the parent's release: {left:?}");
    }
}

/// The temp file `write_atomic` stages a write to `target` under, for writer `pid`.
fn temp_of(dir: &Path, target: &str, pid: u32, seq: u64) -> std::path::PathBuf {
    dir.join(crate::store::temp_file_name(target, pid, seq))
}

/// A blob temp file as `write_atomic` names it.
fn plant_blob_tmp(blobs: &Path, sha: &str, pid: u32, seq: u32) -> std::path::PathBuf {
    let p = temp_of(blobs, &format!("{sha}.wasm"), pid, seq.into());
    std::fs::write(&p, b"half-written blob").unwrap();
    p
}

/// A writer killed inside `write_atomic` leaves its temp file charged to no owner. No writer runs at boot
/// (the data-dir lock is held), so the boot pass deletes every temp file and keeps a referenced blob.
fn fs_the_boot_pass_deletes_leftover_blob_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(dir.path()).unwrap();
    let blobs = dir.path().join("blobs");
    let kept = sc::blob("tmp1fs", "kept");
    let orphan = sc::blob("tmp1fs", "orphan");
    s.put_blob(&kept.sha, &kept.bytes).unwrap();
    std::fs::write(blobs.join(format!("{}.wasm", orphan.sha)), &orphan.bytes).unwrap();
    let live_tmp = plant_blob_tmp(&blobs, &kept.sha, 4242, 0);
    let orphan_tmp = plant_blob_tmp(&blobs, &orphan.sha, 4243, 7);
    drop(s);

    let s2 = FsStore::open(dir.path()).unwrap();
    s2.reclaim_unreferenced_blobs().unwrap();
    assert!(!live_tmp.exists(), "a temp file beside a referenced blob survived the boot pass");
    assert!(!orphan_tmp.exists(), "a temp file beside an unreferenced blob survived the boot pass");
    assert!(s2.blob_unbounded(&kept.sha).unwrap().is_some(), "the referenced blob must stay");
    assert!(s2.blob_unbounded(&orphan.sha).unwrap().is_none(), "the unreferenced blob is reclaimed");
}

/// A writer killed inside `write_atomic` of a state file leaves a temp file under `state/`. The boot rebuild
/// already walks that directory, so it deletes every temp file there and keeps the rows.
fn fs_the_boot_rebuild_deletes_leftover_state_temp_files() {
    use sc::*;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let tag = "tmp3fs";
    let b = blob(tag, "row");
    let path = p(tag, "p");
    let s = FsStore::open(dir.path()).unwrap();
    commit(&s, &path, &b, &pin(tag, "t1"));
    release(&s, tag, Some("t1"));
    let row = format!("{}.json", sha256_hex(path.as_bytes()));
    assert!(state.join(&row).is_file(), "setup: the row's state file");
    let leftover = temp_of(&state, &row, 4242, 0);
    std::fs::write(&leftover, b"{\"half").unwrap();
    drop(s);

    let s2 = FsStore::open(dir.path()).unwrap();
    s2.rebuild_derived_state().unwrap();
    assert!(!leftover.exists(), "a state temp file survived the boot rebuild");
    assert!(state.join(&row).is_file(), "the row's state file must stay");
    assert_kept(&s2, &b, "the row still names the blob");
}

/// The parent's reap removes a dead worker's temp files by the pid in their name, and nothing else:
/// another writer's temp file (it may still be live) and real blobs stay.
fn fs_discard_writer_temp_removes_only_that_pids_blob_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(dir.path()).unwrap();
    let blobs = dir.path().join("blobs");
    let real = sc::blob("tmp2fs", "real");
    s.put_blob(&real.sha, &real.bytes).unwrap();
    let (p1, p2) = (plant_blob_tmp(&blobs, &real.sha, 7001, 0), plant_blob_tmp(&blobs, &"a".repeat(64), 7001, 1));
    let other = plant_blob_tmp(&blobs, &real.sha, 7002, 0);
    // A pid that merely starts with the same digits is another writer.
    let longer = plant_blob_tmp(&blobs, &real.sha, 70011, 0);

    s.discard_writer_temp(7001).unwrap();
    assert!(!p1.exists() && !p2.exists(), "the dead worker's temp files must be removed");
    assert!(other.exists(), "another pid's temp file must stay");
    assert!(longer.exists(), "pid 70011 is not pid 7001");
    assert!(s.blob_unbounded(&real.sha).unwrap().is_some(), "a real blob must stay");
    s.discard_writer_temp(7001).unwrap(); // nothing left: still Ok
}

/// A writer killed inside `write_atomic` of a store-root file (`objects.log`, `object-counts.json`) leaves a
/// temp file the size of the whole index. The boot rebuild deletes the ones `write_atomic` names and nothing
/// else in the root: the real files, another `.tmp` file and a directory stay.
fn fs_the_boot_rebuild_deletes_leftover_root_temp_files() {
    use sc::*;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let tag = "tmp4fs";
    let b = blob(tag, "row");
    let path = p(tag, "p");
    let s = FsStore::open(root).unwrap();
    commit(&s, &path, &b, &pin(tag, "t1"));
    release(&s, tag, Some("t1"));
    assert!(root.join("objects.log").is_file(), "setup: the real index sits in the root");
    let index_tmp = temp_of(root, "objects.log", 4242, 0);
    let counts_tmp = temp_of(root, "object-counts.json", 4243, 7);
    std::fs::write(&index_tmp, b"[\"half").unwrap();
    std::fs::write(&counts_tmp, b"{\"half").unwrap();
    // Not `write_atomic` temp files: a `.tmp` name without the pid and sequence fields, and a directory.
    let other_tmp = root.join("other.json.tmp");
    std::fs::write(&other_tmp, b"x").unwrap();
    let dir_tmp = temp_of(root, "keep.json", 4244, 0);
    std::fs::create_dir(&dir_tmp).unwrap();
    drop(s);

    let s2 = FsStore::open(root).unwrap();
    s2.rebuild_derived_state().unwrap();
    assert!(!index_tmp.exists() && !counts_tmp.exists(), "a root temp file survived the boot rebuild");
    assert!(root.join("objects.log").is_file(), "the real index must stay");
    assert!(root.join("object-counts.json").is_file(), "the real tally must stay");
    assert!(other_tmp.exists(), "a .tmp file write_atomic did not name is not this sweep's");
    assert!(dir_tmp.is_dir(), "a directory is not a temp file");
    assert_kept(&s2, &b, "the row still names the blob");
}

/// The reap removes a dead worker's store-root temp files by the pid in the name, and no other root file.
fn fs_discard_writer_temp_removes_only_that_pids_root_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let s = FsStore::open(root).unwrap();
    s.put_attrs("tmp5fs/x", &Attrs::new()).unwrap();
    assert!(root.join("objects.log").is_file(), "setup: the real index sits in the root");
    let mine = [temp_of(root, "objects.log", 7001, 0), temp_of(root, "object-counts.json", 7001, 3)];
    for f in &mine {
        std::fs::write(f, b"half").unwrap();
    }
    let other = temp_of(root, "objects.log", 7002, 0);
    let longer = temp_of(root, "objects.log", 70011, 0);
    std::fs::write(&other, b"half").unwrap();
    std::fs::write(&longer, b"half").unwrap();

    s.discard_writer_temp(7001).unwrap();
    assert!(mine.iter().all(|f| !f.exists()), "the dead worker's root temp files must be removed");
    assert!(other.exists(), "another pid's temp file must stay");
    assert!(longer.exists(), "pid 70011 is not pid 7001");
    assert!(root.join("objects.log").is_file(), "the real index must stay");
    assert!(s.get_attrs("tmp5fs/x").is_ok(), "the object must stay");
}

/// A store with one row that names a blob, so `state/` and `blob-refs/` each hold a real file, and those files.
fn store_with_a_row(dir: &Path, tag: &str) -> (FsStore, sc::Blob, [std::path::PathBuf; 2]) {
    let s = FsStore::open(dir).unwrap();
    let (b, path) = (sc::blob(tag, "row"), sc::p(tag, "p"));
    sc::commit(&s, &path, &b, &sc::pin(tag, "t1"));
    sc::release(&s, tag, Some("t1"));
    let real = [
        dir.join("state").join(format!("{}.json", sha256_hex(path.as_bytes()))),
        dir.join("blob-refs").join(format!("{}.json", b.sha)),
    ];
    assert!(real.iter().all(|f| f.is_file()), "setup: the row's file and its blob's count");
    (s, b, real)
}

/// The reap also removes what killed writers left beside the rows and the blob counts, whatever their pid. The
/// real files, a batch's shadow (it can be the only copy of a row) and a file of another shape stay.
fn fs_discard_writer_temp_sweeps_the_rows_and_blob_counts() {
    let dir = tempfile::tempdir().unwrap();
    let (s, b, real) = store_with_a_row(dir.path(), "tmp8fs");
    let (state, refs) = (dir.path().join("state"), dir.path().join("blob-refs"));
    let left =
        [temp_of(&state, "row.json", 7001, 0), temp_of(&state, "row.json", 7002, 4), temp_of(&refs, &b.sha, 7001, 1)];
    let stay =
        [temp_of(&state, &format!("row.json{}", crate::store::SHADOW_STEM), 7001, 2), state.join("other.json.tmp")];
    for f in left.iter().chain(&stay) {
        std::fs::write(f, b"{\"half").unwrap();
    }

    s.discard_writer_temp(7001).unwrap();
    for f in &left {
        assert!(!f.exists(), "{} survived the reap", f.display());
    }
    for f in stay.iter().chain(&real) {
        assert!(f.is_file(), "{} must stay", f.display());
    }
    sc::assert_kept(&s, &b, "the row still names the blob");
}

/// A temp file in `state/` may belong to a running writer, which holds the index lock, shared at least: the
/// sweep leaves it then, without waiting, and the next reap looks again.
fn fs_the_sweep_beside_the_rows_leaves_a_running_writers_temp_file() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _, _) = store_with_a_row(dir.path(), "tmp9fs");
    let live = temp_of(&dir.path().join("state"), "row.json", 4242, 0);
    std::fs::write(&live, b"{\"in-flight").unwrap();
    let lock = std::fs::File::open(dir.path().join("locks").join("object-index.lock")).unwrap();
    lock.lock_shared().unwrap();
    s.discard_writer_temp(7001).unwrap();
    assert!(live.exists(), "the sweep deleted a running writer's temp file");
    lock.unlock().unwrap();
    s.discard_writer_temp(7002).unwrap();
    assert!(!live.exists(), "with the lock free the next reap removes it");
}

/// The sweep rests on this: every write into `state/` and `blob-refs/` waits for the index lock.
fn fs_every_write_beside_the_rows_waits_for_the_index_lock() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(dir.path()).unwrap();
    // Rewrites that move no count and no index entry: the paths that take the lock shared.
    let (one, two, new) = (sc::p("tmp11fs", "one"), sc::p("tmp11fs", "two"), sc::blob("tmp11fs", "new"));
    for path in [&one, &two] {
        s.put_attrs(path, &sc::plain()).unwrap();
    }
    let (row, pin, batch) = (sc::plain(), sc::pin("tmp11fs", "t1"), [(two.clone(), sc::plain())]);
    let lock = std::fs::File::open(dir.path().join("locks").join("object-index.lock")).unwrap();
    lock.lock().unwrap();
    std::thread::scope(|t| {
        let writers = [
            ("a row", t.spawn(|| s.put_attrs(&one, &row))),
            ("a batch", t.spawn(|| s.put_attrs_batch(&batch))),
            ("a blob's count", t.spawn(|| s.put_data_blob(&new.sha, &new.bytes, &pin))),
        ];
        std::thread::sleep(Duration::from_millis(300));
        let early: Vec<_> = writers.iter().filter(|(_, w)| w.is_finished()).map(|(n, _)| *n).collect();
        lock.unlock().unwrap();
        for (_, w) in writers {
            w.join().unwrap().unwrap();
        }
        assert!(early.is_empty(), "written without the index lock: {early:?}");
    });
}

/// `state/` holds a file per object, so a run of killed workers pays for one scan of it, not one each.
fn fs_the_sweep_beside_the_rows_runs_once_in_its_window() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _, _) = store_with_a_row(dir.path(), "tmp10fs");
    s.discard_writer_temp(7001).unwrap();
    let later = temp_of(&dir.path().join("state"), "row.json", 7002, 0);
    std::fs::write(&later, b"{\"half").unwrap();
    s.discard_writer_temp(7002).unwrap();
    assert!(later.exists(), "a second reap inside the window scanned again");
    s.forget_locked_sweep();
    s.discard_writer_temp(7003).unwrap();
    assert!(!later.exists(), "the reap after the window removes it");
}

/// A temp file that cannot be removed (here a directory with a temp file's name) is a warning: it must not
/// refuse boot or skip the unreferenced-blob pass.
fn fs_an_unremovable_temp_file_does_not_stop_the_boot_passes() {
    use sc::*;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let tag = "tmp6fs";
    let (kept, orphan) = (blob(tag, "kept"), blob(tag, "orphan"));
    let s = FsStore::open(root).unwrap();
    s.put_blob(&kept.sha, &kept.bytes).unwrap();
    std::fs::write(root.join("blobs").join(format!("{}.wasm", orphan.sha)), &orphan.bytes).unwrap();
    let stuck = [
        temp_of(&root.join("state"), "stuck.json", 4242, 0),
        temp_of(&root.join("blobs"), "stuck.wasm", 4242, 0),
        temp_of(root, "stuck.json", 4242, 0),
    ];
    for d in &stuck {
        std::fs::create_dir(d).unwrap();
        std::fs::write(d.join("pin"), b"x").unwrap(); // not empty
    }
    drop(s);

    let s2 = FsStore::open(root).unwrap();
    s2.rebuild_derived_state().expect("an unremovable temp file must not refuse boot");
    s2.reclaim_unreferenced_blobs().expect("nor fail the blob pass");
    assert!(s2.blob_unbounded(&orphan.sha).unwrap().is_none(), "the blob pass must still reclaim");
}

/// The runtime recounts delete no temp-shaped file in `state/`: it may be a batch's shadow, the only copy of a
/// row, and a recount runs right after a batch that could not be put back.
fn fs_the_runtime_recounts_leave_a_live_state_temp_file() {
    use sc::*;
    let dir = tempfile::tempdir().unwrap();
    let tag = "tmp7fs";
    let b = blob(tag, "row");
    let path = p(tag, "p");
    let s = FsStore::open(dir.path()).unwrap();
    commit(&s, &path, &b, &pin(tag, "t1"));
    release(&s, tag, Some("t1"));
    let live = temp_of(&dir.path().join("state"), "row.json", 4242, 0);
    std::fs::write(&live, b"{\"in-flight").unwrap();

    s.recount_blob_refs().unwrap();
    assert!(live.exists(), "the blob recount deleted a running writer's temp file");
    s.recount_owner_objects().unwrap();
    assert!(live.exists(), "the owner recount deleted a running writer's temp file");
}

/// The cleanups recognise a leftover by the name `write_atomic` gives it: that name parses back to its target
/// and writer pid, and a name of another shape does not.
fn a_temp_file_name_parses_back_to_its_target_and_writer() {
    use crate::store::{parse_temp_file_name, temp_file_name};
    assert_eq!(parse_temp_file_name(&temp_file_name("objects.log", 7001, 12)), Some(("objects.log", 7001)));
    assert_eq!(parse_temp_file_name(&temp_file_name("a.b.wasm", 1, 0)), Some(("a.b.wasm", 1)));
    for other in [
        "webhook-replay.log.tmp",
        "objects.log",
        "objects.log.x.1.tmp",
        ".1.2.tmp",
        "a.1.2.tmpx",
        "a.99999999999.1.tmp",
    ] {
        assert_eq!(parse_temp_file_name(other), None, "{other} is not a write_atomic temp name");
    }
}

#[test]
fn fs_killed_release_and_temp_file_cleanup_cases() {
    crate::tests::test_support::run_cases!(
        fs_killed_releases_leave_nothing_after_parents_release,
        fs_the_boot_pass_deletes_leftover_blob_temp_files,
        fs_the_boot_rebuild_deletes_leftover_state_temp_files,
        fs_discard_writer_temp_removes_only_that_pids_blob_temp_files,
        fs_the_boot_rebuild_deletes_leftover_root_temp_files,
        fs_discard_writer_temp_removes_only_that_pids_root_temp_files,
        fs_discard_writer_temp_sweeps_the_rows_and_blob_counts,
        fs_the_sweep_beside_the_rows_leaves_a_running_writers_temp_file,
        fs_every_write_beside_the_rows_waits_for_the_index_lock,
        fs_the_sweep_beside_the_rows_runs_once_in_its_window,
        fs_an_unremovable_temp_file_does_not_stop_the_boot_passes,
        fs_the_runtime_recounts_leave_a_live_state_temp_file,
        a_temp_file_name_parses_back_to_its_target_and_writer,
    );
}

/// The releases that must keep a blob, and the one that must free it, on every store.
pub(crate) fn release_guards(open: sc::Open, tag: &str) {
    let s = open(None);
    let other_scope = format!("{tag}-other");

    // A release of the only pin reclaims.
    let b1 = sc::blob(tag, "g1");
    s.put_data_blob(&b1.sha, &b1.bytes, &sc::pin(tag, "t1")).unwrap();
    sc::release(&*s, tag, Some("t1"));
    sc::assert_gone(&*s, &b1, "a release of the only pin");

    // A pin another tree of the scope holds keeps the blob until its own release.
    let b2 = sc::blob(tag, "g2");
    s.put_data_blob(&b2.sha, &b2.bytes, &sc::pin(tag, "t1")).unwrap();
    s.put_data_blob(&b2.sha, &b2.bytes, &sc::pin(tag, "t2")).unwrap();
    sc::release(&*s, tag, Some("t1"));
    sc::assert_kept(&*s, &b2, "tree t2 still pins it");
    sc::release(&*s, tag, Some("t2"));
    sc::assert_gone(&*s, &b2, "the last tree's release");

    // A pin another scope holds keeps the blob past this scope's whole release.
    let b3 = sc::blob(tag, "g3");
    s.put_data_blob(&b3.sha, &b3.bytes, &sc::pin(tag, "t1")).unwrap();
    s.put_data_blob(&b3.sha, &b3.bytes, &BlobPin { scope: other_scope.clone(), tree: "t1".into() }).unwrap();
    sc::release(&*s, tag, None);
    sc::assert_kept(&*s, &b3, "another scope still pins it");
    s.release_blob_pins(&other_scope, None).unwrap();
    sc::assert_gone(&*s, &b3, "the other scope's release");

    // A referenced blob survives its pins' release and goes with its last row.
    let b4 = sc::blob(tag, "g4");
    let path = sc::p(tag, "g4");
    sc::commit(&*s, &path, &b4, &sc::pin(tag, "t1"));
    sc::release(&*s, tag, None);
    sc::assert_kept(&*s, &b4, "a row references it");
    s.delete_attrs(&path).unwrap();
    sc::assert_gone(&*s, &b4, "its last row is deleted");
}

#[test]
fn mem_and_fs_release_guards() {
    release_guards(&|cap| Arc::new(MemStore::with_object_cap(cap)), "gmem");
    let tmp = tempfile::tempdir().unwrap();
    release_guards(&|cap| Arc::new(FsStore::open_with_object_cap(tmp.path(), cap).unwrap()), "gfs");
}
