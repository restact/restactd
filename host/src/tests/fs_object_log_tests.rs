//! `FsStore` on the append-only object index log (#2357): cost, sharing, failed appends, snapshots and wipe.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use crate::object_log::{catch_up, encode, encode_line, set_after_append, Change, LogView, OBJECT_LOG_FILE};
use crate::store::path_set::{copied_take, CHUNK};
use crate::store::{is_batch_rolled_back, is_batch_torn, sync_trace, verify_snapshot, Attrs, FsStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use tracing_subscriber::layer::SubscriberExt;

fn row(v: &str) -> Attrs {
    Attrs::from([("v".to_string(), v.into())])
}

fn owned(owner: &str) -> Attrs {
    Attrs::from([("$owner".to_string(), owner.into())])
}

fn batch(paths: &[&str]) -> Vec<(String, Attrs)> {
    paths.iter().map(|p| (p.to_string(), row("new"))).collect()
}

fn open(root: &Path) -> FsStore {
    FsStore::open(root).unwrap().with_folding()
}

/// A second handle on the same directory, standing for an isolation worker.
fn worker(root: &Path) -> FsStore {
    FsStore::open_for_worker(root, None, None).unwrap()
}

fn numbered(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("obj/{i:05}")).collect()
}

/// A store whose index already holds `paths`, written before the handle opens.
fn seeded(paths: &[String]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    fs::write(dir.path().join(OBJECT_LOG_FILE), encode(&refs).unwrap()).unwrap();
    dir
}

fn log_bytes(root: &Path) -> Vec<u8> {
    fs::read(root.join(OBJECT_LOG_FILE)).unwrap()
}

fn lines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|b| **b == b'\n').count()
}

fn last_record(bytes: &[u8]) -> serde_json::Value {
    let text = std::str::from_utf8(bytes).unwrap();
    assert!(text.ends_with('\n'), "the log ends with a whole record");
    serde_json::from_str(&text.lines().last().unwrap()[9..]).unwrap()
}

/// Half of an append, as a writer that stopped part-way leaves it.
fn push_half_line(root: &Path, path: &str) {
    let line = encode_line(&Change::add(&[path])).unwrap();
    let mut file = fs::OpenOptions::new().append(true).open(root.join(OBJECT_LOG_FILE)).unwrap();
    file.write_all(&line[..line.len() / 2]).unwrap();
}

#[track_caller]
fn assert_lists(store: &FsStore, want: &[&str], what: &str) {
    let mut want: Vec<String> = want.iter().map(|p| p.to_string()).collect();
    want.sort();
    assert_eq!(store.list_objects().unwrap(), want, "{what}");
}

#[test]
fn create_delete_and_batch_cost_does_not_grow() {
    let costs = |n: usize| -> Vec<u64> {
        let dir = seeded(&numbered(n));
        let s = open(dir.path());
        assert_eq!(s.list_objects().unwrap().len(), n);
        let cost = |what: &str, op: &dyn Fn()| {
            let (read, written) = s.index_bytes();
            op();
            let (read_after, written_after) = s.index_bytes();
            assert!(written_after > written, "{n} objects, {what}: no index bytes were counted");
            read_after - read + (written_after - written)
        };
        let out = vec![
            cost("create", &|| s.put_attrs("new/a", &row("new")).unwrap()),
            cost("delete", &|| s.delete_attrs("new/a").unwrap()),
            cost("batch", &|| s.put_attrs_batch(&batch(&["new/b", "new/c"])).unwrap()),
        ];
        assert_eq!(s.list_objects().unwrap().len(), n + 2);
        out
    };
    let (small, large) = (costs(10), costs(5000));
    for (i, what) in ["create", "delete", "batch"].into_iter().enumerate() {
        let (s, l) = (small[i], large[i]);
        assert!(s.abs_diff(l) < 64, "{what}: {s} bytes on 10 objects, {l} on 5,000");
    }
}

#[test]
fn a_create_updates_the_set_in_place() {
    let dir = seeded(&numbered(100));
    let s = open(dir.path());
    assert_eq!(s.index_for_read().unwrap().len(), 100);
    copied_take();
    s.put_attrs("new/a", &row("new")).unwrap();
    assert_eq!(copied_take(), 0, "a create with no listing held copied the set");
    s.delete_attrs("new/a").unwrap();
    assert_eq!(copied_take(), 0, "a delete with no listing held copied the set");

    let held = s.index_for_read().unwrap();
    let was: Vec<String> = held.iter().cloned().collect();
    s.put_attrs("new/b", &row("new")).unwrap();
    s.delete_attrs("obj/00000").unwrap();
    assert!(held.iter().eq(&was), "a held listing changed under its reader");
    let now = s.index_for_read().unwrap();
    assert!(now.contains("new/b") && !now.contains("obj/00000"));
}

/// The writes a listing may overlap, each with how many chunks it may change.
type HeldWrite = (&'static str, usize, fn(&FsStore, &Path));

#[test]
fn a_write_under_a_held_listing_copies_no_more_than_its_chunks() {
    let writes: [HeldWrite; 4] = [
        ("create", 1, |s, _| s.put_attrs("obj/02500+", &row("new")).unwrap()),
        ("delete", 1, |s, _| s.delete_attrs("obj/05000").unwrap()),
        ("batch", 2, |s, _| s.put_attrs_batch(&batch(&["obj/07500+a", "obj/07500+b"])).unwrap()),
        ("another handle's create", 1, |s, root| {
            worker(root).put_attrs("obj/03500+", &row("new")).unwrap();
            s.note_foreign_write();
            s.index_for_read().unwrap();
        }),
    ];
    for n in [10_000, 100_000] {
        let dir = seeded(&numbered(n));
        // A row for the delete to remove.
        open(dir.path()).put_attrs("obj/05000", &row("old")).unwrap();
        let s = open(dir.path());
        for (what, chunks, write) in writes {
            let held = s.index_for_read().unwrap();
            let was: Vec<String> = held.iter().cloned().collect();
            copied_take();
            write(&s, dir.path());
            let copied = copied_take();
            assert!(copied > 0, "{what}, {n} objects: nothing was copied, so the listing was not held");
            // A quarter chunk over, for a neighbour merged into a small one.
            let most = chunks * (CHUNK + CHUNK / 4);
            assert!(copied <= most, "{what}, {n} objects: copied {copied} paths, at most {most}");
            assert!(held.iter().eq(&was), "{what}: a held listing changed under its reader");
            assert!(!s.index_for_read().unwrap().iter().eq(&was), "{what}: a new listing does not see the write");
        }
    }
}

#[test]
fn listings_stay_whole_while_several_threads_create_and_delete() {
    let fixed = numbered(3000);
    let dir = seeded(&fixed);
    let s = open(dir.path());
    let writing = AtomicUsize::new(2);
    let listings = AtomicUsize::new(0);
    let start = Barrier::new(4);
    std::thread::scope(|scope| {
        for w in 0..2 {
            let (s, writing, listings, start) = (&s, &writing, &listings, &start);
            scope.spawn(move || {
                start.wait();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // On until enough listings overlapped, however late a lister starts.
                    for i in 0..2000 {
                        if i >= 30 && listings.load(Ordering::SeqCst) >= 10 {
                            break;
                        }
                        let tmp = format!("obj/{:05}+{w}", i % 30 * 90);
                        s.put_attrs(&tmp, &row("1")).unwrap();
                        s.delete_attrs(&tmp).unwrap();
                    }
                }));
                // Counted down on a panic too, or the listers would never stop.
                writing.fetch_sub(1, Ordering::SeqCst);
                if let Err(panic) = result {
                    std::panic::resume_unwind(panic);
                }
            });
        }
        for _ in 0..2 {
            scope.spawn(|| {
                start.wait();
                while writing.load(Ordering::SeqCst) > 0 {
                    let listed = s.index_for_read().expect("a listing during writes");
                    let all: Vec<&String> = listed.iter().collect();
                    assert!(all.windows(2).all(|p| p[0] < p[1]), "not a sorted set");
                    assert_eq!(all.len(), listed.len());
                    assert!(all.into_iter().filter(|p| !p.contains('+')).eq(&fixed), "a standing row is missing");
                    listings.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert!(listings.load(Ordering::SeqCst) >= 10, "too few listings overlapped the writers");
    assert_view_is_the_file(&s, dir.path(), "at the end");
}

type AppendCase = (&'static str, fn(&FsStore));

/// What a catch-up of a current view reads: the header probe, and the last appended line.
fn idle_read(root: &Path) -> u64 {
    let bytes = log_bytes(root);
    let last = bytes.split_inclusive(|b| *b == b'\n').next_back().unwrap().len();
    (bytes.len().min(128) + last) as u64
}

#[test]
fn an_append_is_not_read_back() {
    let writes: [AppendCase; 4] = [
        ("create", |s| s.put_attrs("new/a", &row("new")).unwrap()),
        ("delete", |s| s.delete_attrs("new/a").unwrap()),
        ("batch", |s| s.put_attrs_batch(&batch(&["new/b", "new/c"])).unwrap()),
        ("put and delete", |s| s.put_delete_batch(&batch(&["new/d"]), &gone(&["new/b"])).unwrap()),
    ];
    let dir = seeded(&numbered(100));
    let s = open(dir.path());
    // From here the log ends in an appended line.
    s.put_attrs("first", &row("new")).unwrap();
    for (what, write) in writes {
        // The catch-up before the append, and nothing after it.
        let want = idle_read(dir.path());
        let (read, written) = s.index_bytes();
        write(&s);
        assert!(s.index_bytes().1 > written, "{what}: nothing was appended");
        assert_eq!(s.index_bytes().0 - read, want, "{what}: index bytes read");
    }
}

/// The view as it stands holds what a load of the file holds, and a catch-up continues from it.
#[track_caller]
fn assert_view_is_the_file(s: &FsStore, root: &Path, what: &str) {
    let mut view = s.index_view();
    let path = root.join(OBJECT_LOG_FILE);
    let mut loaded = LogView::default();
    catch_up(&path, &mut loaded).unwrap();
    assert_eq!(view.paths, loaded.paths, "{what}: paths");
    assert_eq!(view.marks(), loaded.marks(), "{what}: live, grown_above and seen");
    let done = catch_up(&path, &mut view).unwrap();
    assert!(!done.reloaded, "{what}: the view does not continue into the file");
    assert_eq!(view.marks(), loaded.marks(), "{what}: after a catch-up in place");
}

#[test]
fn the_view_after_an_append_equals_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    let check = |what: &str| {
        assert_view_is_the_file(&s, dir.path(), what);
        let parses = s.index_parses();
        s.list_objects().unwrap();
        assert_eq!(s.index_parses(), parses, "{what}: the next listing read the file again");
    };
    s.put_attrs("a", &row("1")).unwrap();
    check("the first create, which writes the file whole");
    s.put_attrs("b", &row("1")).unwrap();
    check("a create");
    s.delete_attrs("a").unwrap();
    check("a delete");
    s.put_delete_batch(&batch(&["c", "d"]), &gone(&["b"])).unwrap();
    check("a put and delete batch");
    push_half_line(dir.path(), "torn");
    s.put_attrs("e", &row("1")).unwrap();
    check("a create over a torn line");
    assert_lists(&s, &["c", "d", "e"], "at the end");
}

/// A listing takes no lock, so it can apply the writer's line before the writer updates the view.
#[test]
fn a_listing_that_reads_the_line_first_leaves_the_view_right() {
    let dir = seeded(&numbered(10));
    let s = Arc::new(open(dir.path()));
    s.put_attrs("first", &row("new")).unwrap();
    for (what, delete) in [("create", false), ("delete", true)] {
        let fired = Arc::new(AtomicBool::new(false));
        let (reader, seen) = (s.clone(), fired.clone());
        set_after_append(Box::new(move || {
            reader.note_foreign_write();
            let listed = reader.list_objects().unwrap().contains(&"new/a".to_string());
            assert_eq!(listed, !delete, "the listing missed the line");
            seen.store(true, Ordering::SeqCst);
        }));
        match delete {
            true => s.delete_attrs("new/a").unwrap(),
            false => s.put_attrs("new/a", &row("new")).unwrap(),
        }
        assert!(fired.load(Ordering::SeqCst), "{what}: nothing ran between the append and the view update");
        assert_view_is_the_file(&s, dir.path(), what);
    }
}

#[test]
fn another_handles_appends_around_ours_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let parent = open(dir.path());
    parent.put_attrs("p/0", &row("1")).unwrap();
    let w = worker(dir.path());
    // Unannounced: only the catch-up before the append can see it.
    w.put_attrs("w/before", &row("1")).unwrap();
    parent.put_attrs("p/1", &row("1")).unwrap();
    assert_view_is_the_file(&parent, dir.path(), "after ours");
    w.put_attrs("w/after", &row("1")).unwrap();
    w.delete_attrs("p/1").unwrap();
    parent.note_foreign_write();
    assert_lists(&parent, &["p/0", "w/after", "w/before"], "after theirs");
    assert_view_is_the_file(&parent, dir.path(), "after theirs");
    // And an append of ours onto theirs.
    w.put_attrs("w/last", &row("1")).unwrap();
    parent.delete_attrs("w/before").unwrap();
    assert_view_is_the_file(&parent, dir.path(), "ours onto theirs");
    let want = ["p/0", "w/after", "w/last"];
    assert_lists(&parent, &want, "at the end");
    assert_lists(&open(dir.path()), &want, "reopened");
}

/// Change one byte inside the path `name` in the log, leaving every line its length.
fn damage(root: &Path, name: &str) {
    let mut bytes = log_bytes(root);
    let at = bytes.windows(name.len()).position(|w| w == name.as_bytes()).expect("the path is in the log");
    bytes[at] ^= 1;
    fs::write(root.join(OBJECT_LOG_FILE), bytes).unwrap();
}

#[test]
fn damage_to_our_own_line_is_noticed() {
    for appended_after in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        s.put_attrs("a", &row("1")).unwrap();
        s.put_attrs("earlier", &row("1")).unwrap();
        s.put_attrs("ours", &row("1")).unwrap();
        damage(dir.path(), "ours");
        if appended_after {
            let line = encode_line(&Change::add(&["later"])).unwrap();
            let mut file = fs::OpenOptions::new().append(true).open(dir.path().join(OBJECT_LOG_FILE)).unwrap();
            file.write_all(&line).unwrap();
        }
        let left = log_bytes(dir.path());
        s.note_foreign_write();
        if appended_after {
            // A bad line with a whole one after it is damage.
            let e = s.list_objects().expect_err("a damaged line was served");
            assert!(crate::store::is_object_index_fault(&e), "{e}");
            assert!(s.put_attrs("refused", &row("1")).is_err(), "written over damage");
            assert!(s.get_attrs("refused").unwrap().is_empty());
            assert_eq!(log_bytes(dir.path()), left, "the damaged file was changed");
        } else {
            // A bad last line is torn: left out, and written over.
            assert_lists(&s, &["a", "earlier"], "a damaged last line");
            assert_eq!(s.torn_warnings(), 0, "a listing does not warn");
            s.put_attrs("next", &row("1")).unwrap();
            assert_eq!(s.torn_warnings(), 1);
            assert_lists(&open(dir.path()), &["a", "earlier", "next"], "written over it");
        }
    }
}

/// A catch-up reads the header and the last line only, so earlier damage is for the next whole read.
#[test]
fn damage_to_an_earlier_line_is_refused_by_the_next_whole_read() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    s.put_attrs("earlier", &row("1")).unwrap();
    s.put_attrs("ours", &row("1")).unwrap();
    damage(dir.path(), "earlier");
    let left = log_bytes(dir.path());
    s.note_foreign_write();
    assert_lists(&s, &["a", "earlier", "ours"], "a catch-up in place");
    assert!(FsStore::open(dir.path()).is_err(), "a whole read accepted the damage");
    assert_eq!(log_bytes(dir.path()), left, "the damaged file was changed");
}

#[test]
fn a_write_that_crosses_the_fold_threshold_folds() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    let mut bytes = encode(&["a"]).unwrap();
    let path = dir.path().join(OBJECT_LOG_FILE);
    fs::write(&path, &bytes).unwrap();
    let mut view = LogView::default();
    catch_up(&path, &mut view).unwrap();
    let pair = [encode_line(&Change::add(&["x"])).unwrap(), encode_line(&Change::del(&["x"])).unwrap()].concat();
    while ((bytes.len() + pair.len()) as u64) < view.fold_above() {
        bytes.extend_from_slice(&pair);
    }
    fs::write(&path, &bytes).unwrap();
    let s = open(dir.path());
    s.list_objects().unwrap();
    let header = first_line(dir.path());
    assert_eq!(log_bytes(dir.path()), bytes, "setup: not yet due");
    s.put_attrs(&"n".repeat(400), &row("new")).unwrap();
    assert!(first_line(dir.path()) != header, "the write that crossed the threshold did not fold");
}

#[test]
fn a_batch_is_one_record() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("seed", &row("old")).unwrap();

    let before = log_bytes(dir.path());
    s.put_attrs_batch(&batch(&["b/1", "b/2", "b/3"])).unwrap();
    let after = log_bytes(dir.path());
    assert_eq!(lines(&after), lines(&before) + 1, "three new paths, one line");
    assert_eq!(last_record(&after), serde_json::json!({ "add": ["b/1", "b/2", "b/3"] }));

    s.put_attrs_batch(&batch(&["c/1", "c/1", "b/1"])).unwrap();
    let twice = log_bytes(dir.path());
    assert_eq!(lines(&twice), lines(&after) + 1);
    assert_eq!(last_record(&twice), serde_json::json!({ "add": ["c/1"] }), "once, and only the new path");

    // An empty change appends nothing, on the slow write path too.
    s.put_attrs("seed", &owned("alice")).unwrap();
    s.delete_attrs("never/there").unwrap();
    assert_eq!(log_bytes(dir.path()), twice);
}

#[test]
fn delete_then_recreate_lists_once() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    s.put_attrs("b", &row("1")).unwrap();
    s.delete_attrs("a").unwrap();
    assert_eq!(last_record(&log_bytes(dir.path())), serde_json::json!({ "del": ["a"] }));
    assert_lists(&s, &["b"], "deleted");
    s.put_attrs("a", &row("2")).unwrap();
    assert_eq!(last_record(&log_bytes(dir.path())), serde_json::json!({ "add": ["a"] }));
    assert_lists(&s, &["a", "b"], "recreated");
    assert_lists(&open(dir.path()), &["a", "b"], "recreated, reopened");
}

#[test]
fn another_handle_sees_creates_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let parent = open(dir.path());
    parent.put_attrs("p/1", &row("1")).unwrap();
    let w = worker(dir.path());
    w.put_attrs("w/1", &row("1")).unwrap();
    parent.note_foreign_write();
    assert_lists(&parent, &["p/1", "w/1"], "the worker's create");
    w.delete_attrs("p/1").unwrap();
    parent.note_foreign_write();
    assert_lists(&parent, &["w/1"], "the worker's delete");

    // A writer catches up before it appends, so it never writes over the other's line.
    w.put_attrs("w/2", &row("1")).unwrap();
    parent.put_attrs("p/2", &row("1")).unwrap();
    assert_lists(&parent, &["p/2", "w/1", "w/2"], "a write after an unnoticed one");
    assert_lists(&open(dir.path()), &["p/2", "w/1", "w/2"], "reopened");

    // The worker stops part-way through its next line.
    w.put_attrs("w/3", &row("1")).unwrap();
    push_half_line(dir.path(), "w/torn");
    parent.note_foreign_write();
    assert_lists(&parent, &["p/2", "w/1", "w/2", "w/3"], "the half line is not applied");
    parent.put_attrs("p/3", &row("1")).unwrap();
    let want = ["p/2", "p/3", "w/1", "w/2", "w/3"];
    assert_lists(&parent, &want, "after writing over the half line");
    assert_eq!(last_record(&log_bytes(dir.path())), serde_json::json!({ "add": ["p/3"] }));
    assert_lists(&open(dir.path()), &want, "reopened after the half line");
}

#[test]
fn a_failed_append_is_undone() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("keep", &owned("alice")).unwrap();
    let before = log_bytes(dir.path());
    let unchanged = |what: &str| {
        assert_eq!(log_bytes(dir.path()), before, "{what}: the half line was not cut back");
        assert_lists(&s, &["keep"], what);
        assert_lists(&open(dir.path()), &["keep"], what);
    };

    s.set_fail_index_write(true);
    assert!(s.put_attrs("new", &owned("alice")).is_err(), "the append seam did not fire");
    unchanged("a failed create");
    // The state file landed, so its owner stays charged.
    assert!(!s.get_attrs("new").unwrap().is_empty());
    assert_eq!(s.owner_object_count("alice").unwrap(), 2);

    let e = s.put_attrs_batch(&batch(&["b/1", "keep"])).expect_err("the append seam did not fire");
    assert!(is_batch_rolled_back(&e), "got {e}");
    unchanged("a failed batch");
    assert!(s.get_attrs("b/1").unwrap().is_empty());
    assert_eq!(s.get_attrs("keep").unwrap(), owned("alice"));

    s.set_fail_index_write(false);
    s.put_attrs("new", &owned("alice")).unwrap();
    assert_lists(&s, &["keep", "new"], "the next create");

    // A failed delete stays listed until a retry.
    let before = log_bytes(dir.path());
    s.set_fail_index_write(true);
    assert!(s.delete_attrs("new").is_err(), "the append seam did not fire");
    assert_eq!(log_bytes(dir.path()), before);
    assert_lists(&s, &["keep", "new"], "a failed delete");
    s.set_fail_index_write(false);
    s.delete_attrs("new").unwrap();
    assert_lists(&s, &["keep"], "the retried delete");

    // The cut-back fails too: the half line stays and the batch is in doubt.
    let before = log_bytes(dir.path());
    s.set_fail_index_write(true);
    s.set_fail_index_cut(true);
    let e = s.put_attrs_batch(&batch(&["b/2", "keep"])).expect_err("the append seam did not fire");
    assert!(is_batch_torn(&e) && !is_batch_rolled_back(&e), "got {e}");
    let left = log_bytes(dir.path());
    assert!(left.len() > before.len() && left.starts_with(&before), "half a line was left in the file");
    assert_ne!(left.last(), Some(&b'\n'));
    assert!(s.get_attrs("b/2").unwrap().is_empty(), "the rows are undone");
    assert_eq!(s.get_attrs("keep").unwrap(), owned("alice"));
    assert_eq!(s.owner_object_count("alice").unwrap(), 1);
    assert_lists(&s, &["keep"], "a batch in doubt");
    assert_lists(&open(dir.path()), &["keep"], "a batch in doubt, reopened");

    s.set_fail_index_write(false);
    s.set_fail_index_cut(false);
    s.put_attrs("after", &row("1")).unwrap();
    assert_eq!(last_record(&log_bytes(dir.path())), serde_json::json!({ "add": ["after"] }));
    assert_lists(&s, &["after", "keep"], "the next create");
    assert_lists(&open(dir.path()), &["after", "keep"], "the next create, reopened");
}

#[test]
fn a_listing_during_writes_is_complete() {
    let fixed = numbered(100);
    let dir = seeded(&fixed);
    let writer = open(dir.path());
    // The second handle stands for the parent while a worker writes.
    let other = open(dir.path());
    let done = AtomicBool::new(false);
    let start = Barrier::new(2);
    let during = std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for _ in 0..100 {
                    writer.put_attrs("tmp/x", &row("1")).unwrap();
                    writer.delete_attrs("tmp/x").unwrap();
                }
            }));
            // Set on a panic too, or the lister would never stop.
            done.store(true, Ordering::SeqCst);
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        });
        start.wait();
        let mut during = [0usize; 2];
        while !done.load(Ordering::SeqCst) {
            for (i, s) in [&writer, &other].into_iter().enumerate() {
                if i == 1 {
                    s.note_foreign_write();
                }
                let mut listed = s.list_objects().expect("a listing during writes");
                listed.retain(|p| p != "tmp/x");
                assert_eq!(listed, fixed, "handle {i}");
                if !done.load(Ordering::SeqCst) {
                    during[i] += 1;
                }
            }
        }
        during
    });
    assert!(during.iter().all(|n| *n >= 20), "too few listings overlapped the writer: {during:?}");
}

#[test]
fn a_checkpoint_with_a_half_written_line_restores() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    s.put_attrs("b", &row("1")).unwrap();
    push_half_line(dir.path(), "torn");
    let out = tempfile::tempdir().unwrap();
    let snap = out.path().join("snap");
    s.checkpoint(&snap).unwrap();
    verify_snapshot(&snap).expect("a torn last line verifies");
    let restored = open(&snap.join("store"));
    assert_lists(&restored, &["a", "b"], "restored");
    restored.put_attrs("c", &row("1")).unwrap();
    assert_lists(&restored, &["a", "b", "c"], "restored, then written");
}

#[test]
fn a_checkpoint_with_a_damaged_middle_line_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    let at = log_bytes(dir.path()).len() + 12;
    s.put_attrs("b", &row("1")).unwrap();
    s.put_attrs("c", &row("1")).unwrap();
    let out = tempfile::tempdir().unwrap();
    let snap = out.path().join("snap");
    s.checkpoint(&snap).unwrap();
    verify_snapshot(&snap).expect("control: the snapshot verifies before the damage");

    let mut bytes = log_bytes(&snap.join("store"));
    bytes[at] ^= 1;
    fs::write(snap.join("store").join(OBJECT_LOG_FILE), &bytes).unwrap();
    let refusal = verify_snapshot(&snap).expect_err("a damaged middle line");
    assert!(refusal.contains(OBJECT_LOG_FILE), "{refusal}");
    assert!(FsStore::open(snap.join("store")).is_err(), "the server does not open it either");
    assert_eq!(log_bytes(&snap.join("store")), bytes, "the damaged file is left as it was");
}

#[test]
fn a_wipe_empties_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    s.put_attrs("b", &row("1")).unwrap();
    let second = worker(dir.path());
    assert_lists(&second, &["a", "b"], "before the wipe");

    s.wipe_all().unwrap();
    assert_lists(&s, &[], "the wiping handle");
    second.note_foreign_write();
    assert_lists(&second, &[], "the second handle");

    second.put_attrs("c", &row("1")).unwrap();
    s.put_attrs("d", &row("1")).unwrap();
    second.note_foreign_write();
    assert_lists(&s, &["c", "d"], "creates after the wipe");
    assert_lists(&second, &["c", "d"], "creates after the wipe, second handle");
    assert_lists(&open(dir.path()), &["c", "d"], "creates after the wipe, reopened");
}

#[test]
fn a_format_2_store_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("format.json"), r#"{"format":"restact-fsstore/2"}"#).unwrap();
    let e = FsStore::open(dir.path()).err().expect("a format 2 store opened").to_string();
    assert!(e.contains("restact-fsstore/2") && e.contains("restact-fsstore/3"), "{e}");
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_writer_cannot_append_while_a_live_checkpoint_copies_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    let writer = worker(dir.path());
    let park = tempfile::tempdir().unwrap();
    s.pause_next_log_copy_in(park.path().to_path_buf());
    let out = tempfile::tempdir().unwrap();
    let snap = out.path().join("snap");
    let before = log_bytes(dir.path());
    std::thread::scope(|scope| {
        let copy = scope.spawn(|| s.checkpoint(&snap));
        wait_until("the log copy", || park.path().join("reached").exists());
        let write = scope.spawn(|| writer.put_attrs("b", &row("1")));
        std::thread::sleep(Duration::from_millis(300));
        let (finished, during) = (write.is_finished(), log_bytes(dir.path()));
        fs::write(park.path().join("release"), b"").unwrap();
        copy.join().unwrap().unwrap();
        write.join().unwrap().unwrap();
        assert!(!finished && during == before, "a writer appended during the log copy");
    });
    assert_eq!(log_bytes(&snap.join("store")), before);
    assert_lists(&open(dir.path()), &["a", "b"], "the held write landed afterwards");
}

/// An ownerless row has the same key as a missing one, so only the state file tells them apart.
#[test]
fn a_row_another_handle_deleted_is_listed_again_when_rewritten() {
    for batched in [false, true] {
        for worker_deletes in [true, false] {
            let what = format!("batched={batched}, worker_deletes={worker_deletes}");
            let dir = tempfile::tempdir().unwrap();
            let parent = open(dir.path());
            let w = worker(dir.path());
            let (writer, deleter) = if worker_deletes { (&parent, &w) } else { (&w, &parent) };
            let write = || match batched {
                true => writer.put_attrs_batch(&batch(&["p"])).unwrap(),
                false => writer.put_attrs("p", &row("new")).unwrap(),
            };
            write();
            deleter.delete_attrs("p").unwrap();
            write();
            assert_lists(&open(dir.path()), &["p"], &what);
            for handle in [&parent, &w] {
                handle.note_foreign_write();
                assert_lists(handle, &["p"], &what);
            }
        }
    }
}

#[test]
fn a_repeat_write_on_a_damaged_index_still_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("p", &row("1")).unwrap();
    fs::write(dir.path().join(OBJECT_LOG_FILE), b"not a log").unwrap();
    s.put_attrs("p", &row("2")).unwrap();
    s.put_attrs_batch(&batch(&["p"])).unwrap();
    assert_eq!(s.get_attrs("p").unwrap(), row("new"));
}

#[test]
fn a_failed_append_sends_the_next_listing_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    s.list_objects().unwrap();
    s.set_fail_index_write(true);
    assert!(s.put_attrs("b", &row("1")).is_err(), "the append seam did not fire");
    let parses = s.index_parses();
    assert_lists(&s, &["a"], "after the failed append");
    assert_eq!(s.index_parses(), parses + 1, "the listing was served from the view");
}

#[test]
fn a_listing_that_reads_damage_tries_again_under_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    let good = log_bytes(dir.path());
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join(crate::coordinator::LOCK_SUBDIR).join("object-index.lock"))
        .unwrap();
    lock.lock().unwrap();
    fs::write(dir.path().join(OBJECT_LOG_FILE), b"not a log").unwrap();
    s.note_foreign_write();
    std::thread::scope(|scope| {
        let listing = scope.spawn(|| s.list_objects());
        std::thread::sleep(Duration::from_millis(300));
        fs::write(dir.path().join(OBJECT_LOG_FILE), &good).unwrap();
        lock.unlock().unwrap();
        let listed = listing.join().unwrap().expect("the listing was refused without waiting for the writer");
        assert_eq!(listed, ["a"]);
    });
}

/// The copy's lock is let go before the reclaim hold takes it exclusively.
#[test]
fn a_failed_copy_of_the_log_ends_the_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let s = Arc::new(open(dir.path()));
    s.put_attrs("a", &row("1")).unwrap();
    let out = tempfile::tempdir().unwrap();
    let snap = out.path().join("snap");
    // In the way of the copy.
    fs::create_dir_all(snap.join("store").join(OBJECT_LOG_FILE)).unwrap();
    let (done, ended) = std::sync::mpsc::channel();
    let copying = s.clone();
    // Not joined: a checkpoint that waits on its own lock never returns.
    std::thread::spawn(move || done.send(copying.checkpoint(&snap).is_err()));
    assert!(ended.recv_timeout(Duration::from_secs(30)).expect("the failed checkpoint never ended"));
    s.put_attrs("b", &row("1")).unwrap();
    assert_lists(&s, &["a", "b"], "after the failed checkpoint");
}

#[test]
fn a_torn_line_is_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("a", &row("1")).unwrap();
    push_half_line(dir.path(), "torn");
    // Slow writes of a listed path: each catches up, none appends.
    for owner in ["alice", "bob", "carol"] {
        s.put_attrs("a", &owned(owner)).unwrap();
    }
    assert_eq!(s.torn_warnings(), 1);
}

fn gone(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

/// Every row's attributes, the listing, and each owner's count and bytes.
fn state(s: &FsStore) -> (Vec<Attrs>, Vec<String>, Vec<(u64, u64)>) {
    let rows = ["keep", "old/1", "old/2", "new/1"].map(|p| s.get_attrs(p).unwrap()).to_vec();
    let tallies =
        ["alice", "bob"].map(|o| (s.owner_object_count(o).unwrap(), s.owner_stored_bytes(o).unwrap())).to_vec();
    (rows, s.list_objects().unwrap(), tallies)
}

#[test]
fn a_put_delete_batch_is_one_record() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("keep", &row("old")).unwrap();
    s.put_attrs("old/1", &row("old")).unwrap();

    let before = log_bytes(dir.path());
    s.put_delete_batch(&batch(&["new/1", "new/2", "keep"]), &gone(&["old/1", "never/there"])).unwrap();
    let after = log_bytes(dir.path());
    assert_eq!(lines(&after), lines(&before) + 1, "one line for the whole batch");
    assert!(after.starts_with(&before));
    // Only what changes the set: not the rewritten path, not the unlisted delete.
    assert_eq!(last_record(&after), serde_json::json!({ "add": ["new/1", "new/2"], "del": ["old/1"] }));
    assert_lists(&s, &["keep", "new/1", "new/2"], "after the batch");
    assert_lists(&open(dir.path()), &["keep", "new/1", "new/2"], "reopened");
}

#[test]
fn a_path_written_and_deleted_in_one_batch_is_in_one_list_at_most() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("listed", &row("old")).unwrap();

    let before = log_bytes(dir.path());
    s.put_delete_batch(&batch(&["listed", "unlisted", "new"]), &gone(&["listed", "unlisted"])).unwrap();
    let after = log_bytes(dir.path());
    assert_eq!(lines(&after), lines(&before) + 1);
    assert_eq!(last_record(&after), serde_json::json!({ "add": ["new"], "del": ["listed"] }));
    for p in ["listed", "unlisted"] {
        assert!(s.get_attrs(p).unwrap().is_empty(), "{p} ends deleted");
    }
    assert_lists(&s, &["new"], "after the batch");
    assert_lists(&open(dir.path()), &["new"], "reopened");
}

#[test]
fn a_batch_of_deletions_is_one_record_and_one_that_changes_nothing_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    for p in ["keep", "x/1", "x/2"] {
        s.put_attrs(p, &row("old")).unwrap();
    }
    let before = log_bytes(dir.path());
    s.put_delete_batch(&[], &gone(&["x/1", "x/2"])).unwrap();
    let after = log_bytes(dir.path());
    assert_eq!(lines(&after), lines(&before) + 1);
    assert_eq!(last_record(&after), serde_json::json!({ "del": ["x/1", "x/2"] }));
    assert_lists(&s, &["keep"], "after the deletions");

    s.put_delete_batch(&[], &[]).unwrap();
    s.put_delete_batch(&[], &gone(&["x/1", "never/there"])).unwrap();
    s.put_delete_batch(&batch(&["keep"]), &gone(&["never/there"])).unwrap();
    s.put_delete_batch(&batch(&["brief"]), &gone(&["brief"])).unwrap();
    assert_eq!(log_bytes(dir.path()), after, "nothing changed the set");
    assert_lists(&open(dir.path()), &["keep"], "reopened");
}

#[test]
fn a_record_in_doubt_can_hide_a_restored_row_until_its_next_write() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("old/1", &row("1")).unwrap();
    s.set_fail_index_write(true);
    s.set_fail_index_whole(true);
    s.set_fail_index_cut(true);
    let e = s.put_delete_batch(&[], &gone(&["old/1"])).expect_err("the failed append");
    assert!(is_batch_torn(&e), "got {e}");
    s.set_fail_index_write(false);
    s.set_fail_index_whole(false);
    s.set_fail_index_cut(false);
    assert_eq!(s.get_attrs("old/1").unwrap(), row("1"), "the row was put back");
    assert_lists(&s, &[], "the record still applies");
    s.put_attrs("old/1", &row("1")).unwrap();
    assert_lists(&s, &["old/1"], "after its next write");
    assert_lists(&open(dir.path()), &["old/1"], "reopened");
}

#[test]
fn a_put_delete_batch_cost_does_not_grow() {
    let costs = |n: usize| -> Vec<u64> {
        let dir = seeded(&numbered(n));
        let s = open(dir.path());
        assert_eq!(s.list_objects().unwrap().len(), n);
        let cost = |what: &str, writes: &[&str], deletes: &[&str]| {
            let (read, written) = s.index_bytes();
            s.put_delete_batch(&batch(writes), &gone(deletes)).unwrap();
            let (read_after, written_after) = s.index_bytes();
            assert!(written_after > written, "{n} objects, {what}: no index bytes were counted");
            read_after - read + (written_after - written)
        };
        let out =
            vec![cost("mixed", &["new/a", "new/b"], &["obj/00000"]), cost("deletions", &[], &["obj/00001", "new/a"])];
        assert_eq!(s.list_objects().unwrap().len(), n - 1);
        out
    };
    let (small, large) = (costs(10), costs(5000));
    for (i, what) in ["mixed", "deletions"].into_iter().enumerate() {
        let (s, l) = (small[i], large[i]);
        assert!(s.abs_diff(l) < 64, "{what}: {s} bytes on 10 objects, {l} on 5,000");
    }
}

#[test]
fn a_put_delete_batch_whose_append_fails_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    for p in ["keep", "old/1", "old/2"] {
        s.put_attrs(p, &owned("alice")).unwrap();
    }
    let log = log_bytes(dir.path());
    let before = state(&s);
    // A create, an owner change and a delete; then deletions alone.
    let writes = vec![("new/1".to_string(), owned("alice")), ("keep".to_string(), owned("bob"))];
    let batches = [(writes, gone(&["old/1"])), (Vec::new(), gone(&["old/1", "old/2"]))];

    s.set_fail_index_write(true);
    for (writes, deletes) in &batches {
        let e = s.put_delete_batch(writes, deletes).expect_err("the append seam did not fire");
        assert!(is_batch_rolled_back(&e), "got {e}");
        assert_eq!(log_bytes(dir.path()), log, "the half line was not cut back");
        assert_eq!(state(&s), before);
        assert_eq!(state(&open(dir.path())), before, "reopened");
    }

    // The cut-back fails too: the half line stays and the batch is in doubt.
    s.set_fail_index_cut(true);
    for (writes, deletes) in &batches {
        let e = s.put_delete_batch(writes, deletes).expect_err("the append seam did not fire");
        assert!(is_batch_torn(&e) && !is_batch_rolled_back(&e), "got {e}");
        let left = log_bytes(dir.path());
        assert!(left.len() > log.len() && left.starts_with(&log), "half a line was left in the file");
        assert_ne!(left.last(), Some(&b'\n'));
        assert_eq!(state(&s), before, "the rows are undone");
        assert_eq!(state(&open(dir.path())), before, "reopened");
    }

    s.set_fail_index_write(false);
    s.set_fail_index_cut(false);
    s.put_delete_batch(&batches[0].0, &batches[0].1).unwrap();
    assert_eq!(last_record(&log_bytes(dir.path())), serde_json::json!({ "add": ["new/1"], "del": ["old/1"] }));
    assert_lists(&open(dir.path()), &["keep", "new/1", "old/2"], "the retried batch");
}

#[test]
fn a_second_handle_sees_none_of_a_half_written_batch() {
    let dir = tempfile::tempdir().unwrap();
    let parent = open(dir.path());
    parent.put_attrs("a", &row("1")).unwrap();
    assert_lists(&parent, &["a"], "before");

    let line = encode_line(&Change { add: &["b"], del: &["a"] }).unwrap();
    let mut file = fs::OpenOptions::new().append(true).open(dir.path().join(OBJECT_LOG_FILE)).unwrap();
    // All but the newline: both lists are on disk, and neither applies.
    file.write_all(&line[..line.len() - 1]).unwrap();
    parent.note_foreign_write();
    assert_lists(&parent, &["a"], "a half-written batch");
    file.write_all(&line[line.len() - 1..]).unwrap();
    parent.note_foreign_write();
    assert_lists(&parent, &["b"], "the whole batch");
}

#[test]
fn a_second_handle_sees_a_whole_batch_or_none_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let writer = open(dir.path());
    writer.put_attrs("a/1", &row("1")).unwrap();
    writer.put_attrs("a/2", &row("1")).unwrap();
    let other = worker(dir.path());
    let done = AtomicBool::new(false);
    let start = Barrier::new(2);
    let (during, mixed) = std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for _ in 0..100 {
                    writer.put_delete_batch(&batch(&["b/1", "b/2"]), &gone(&["a/1", "a/2"])).unwrap();
                    writer.put_delete_batch(&batch(&["a/1", "a/2"]), &gone(&["b/1", "b/2"])).unwrap();
                }
            }));
            done.store(true, Ordering::SeqCst);
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        });
        start.wait();
        let (mut during, mut mixed) = (0usize, None);
        while !done.load(Ordering::SeqCst) {
            other.note_foreign_write();
            let listed = other.list_objects().expect("a listing during batches");
            if listed != ["a/1", "a/2"] && listed != ["b/1", "b/2"] {
                mixed = Some(listed);
            }
            if !done.load(Ordering::SeqCst) {
                during += 1;
            }
        }
        (during, mixed)
    });
    assert_eq!(mixed, None, "a listing saw part of a batch");
    assert!(during >= 20, "too few listings overlapped the writer: {during}");
}

/// Appends add and delete pairs past the fold threshold, as a history of short-lived objects leaves
/// them. No handle may be writing.
fn bloat(root: &Path) {
    let dead: Vec<String> = (0..500).map(|i| format!("dead/{i:0>100}")).collect();
    let dead: Vec<&str> = dead.iter().map(String::as_str).collect();
    let pair = [encode_line(&Change::add(&dead)).unwrap(), encode_line(&Change::del(&dead)).unwrap()].concat();
    let mut file = fs::OpenOptions::new().append(true).open(root.join(OBJECT_LOG_FILE)).unwrap();
    for _ in 0..24 {
        file.write_all(&pair).unwrap();
    }
    assert!(log_bytes(root).len() as u64 > 2 * 1024 * 1024, "control: the log is past the threshold");
}

/// The header line, which names the file's epoch: a fold changes it.
fn first_line(root: &Path) -> Vec<u8> {
    log_bytes(root).split_inclusive(|b| *b == b'\n').next().unwrap().to_vec()
}

#[track_caller]
fn assert_folded(root: &Path, header_before: &[u8], what: &str) {
    let len = log_bytes(root).len();
    assert!(len < 4096, "{what}: the log was not folded, it is {len} bytes");
    assert_ne!(first_line(root), header_before, "{what}: a fold starts a new epoch");
}

/// A server handle on a directory listing \`keep/1\` and \`keep/2\`.
fn kept() -> (tempfile::TempDir, FsStore) {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("keep/1", &row("1")).unwrap();
    s.put_attrs("keep/2", &row("1")).unwrap();
    (dir, s)
}

#[test]
fn the_server_folds_after_deletes() {
    type Op = fn(&FsStore);
    let cases: [(&str, Op, &[&str]); 4] = [
        (
            "a listing",
            |s| {
                s.note_foreign_write();
                s.list_objects().unwrap();
            },
            &["keep/1", "keep/2"],
        ),
        ("a create", |s| s.put_attrs("new", &row("1")).unwrap(), &["keep/1", "keep/2", "new"]),
        ("a delete", |s| s.delete_attrs("keep/2").unwrap(), &["keep/1"]),
        ("a batch", |s| s.put_delete_batch(&batch(&["new"]), &gone(&["keep/2"])).unwrap(), &["keep/1", "new"]),
    ];
    for (what, op, want) in cases {
        let (dir, s) = kept();
        bloat(dir.path());
        let header = first_line(dir.path());
        op(&s);
        assert_folded(dir.path(), &header, what);
        assert_lists(&s, want, what);
        assert_lists(&open(dir.path()), want, what);
    }
}

#[test]
fn the_server_folds_what_workers_wrote() {
    let (dir, parent) = kept();
    parent.list_objects().unwrap();
    let w = worker(dir.path());
    bloat(dir.path());
    w.put_attrs("w/1", &row("1")).unwrap();
    w.delete_attrs("keep/2").unwrap();
    let header = first_line(dir.path());

    parent.note_foreign_write();
    assert_lists(&parent, &["keep/1", "w/1"], "the listing that folds");
    assert_folded(dir.path(), &header, "one server listing");
    assert_lists(&open(dir.path()), &["keep/1", "w/1"], "reopened");
}

#[test]
fn a_worker_never_folds() {
    let (dir, parent) = kept();
    let w = worker(dir.path());
    bloat(dir.path());
    let header = first_line(dir.path());
    let len = log_bytes(dir.path()).len();

    w.note_foreign_write();
    w.list_objects().unwrap();
    w.put_attrs("w/1", &row("1")).unwrap();
    w.put_delete_batch(&batch(&["w/2"]), &gone(&["keep/2"])).unwrap();
    w.delete_attrs("w/1").unwrap();
    assert_lists(&worker(dir.path()), &["keep/1", "w/2"], "a new worker");
    assert_eq!(first_line(dir.path()), header, "a worker rewrote the log");
    assert!(log_bytes(dir.path()).len() > len, "a worker only appends");

    // Control: this log is one the server folds.
    parent.note_foreign_write();
    assert_lists(&parent, &["keep/1", "w/2"], "the server");
    assert_folded(dir.path(), &header, "control: the server");
}

#[test]
fn a_handle_that_did_not_ask_never_folds() {
    let (dir, _server) = kept();
    let plain = FsStore::open(dir.path()).unwrap();
    let asking_worker = worker(dir.path()).with_folding();
    bloat(dir.path());
    let before = log_bytes(dir.path());
    for (what, handle) in [("plain", &plain), ("a worker that asks", &asking_worker)] {
        handle.note_foreign_write();
        assert_lists(handle, &["keep/1", "keep/2"], what);
        assert!(log_bytes(dir.path()) == before, "{what}: rewrote the log");
    }
}

#[test]
fn a_worker_from_before_a_fold_still_writes_correctly() {
    // The log stays shorter than what the worker had read, or grows past it again before it writes.
    for regrown in [false, true] {
        let what = format!("regrown={regrown}");
        let (dir, parent) = kept();
        let w = worker(dir.path());
        bloat(dir.path());
        w.put_attrs("w/before", &row("1")).unwrap();
        let header = first_line(dir.path());
        let read_to = log_bytes(dir.path()).len();

        parent.note_foreign_write();
        parent.list_objects().unwrap();
        assert_folded(dir.path(), &header, &what);
        parent.put_attrs("p/after", &row("1")).unwrap();
        if regrown {
            bloat(dir.path());
            bloat(dir.path());
            assert!(log_bytes(dir.path()).len() > read_to, "control: longer than the worker had read");
        }

        w.put_attrs("w/after", &row("1")).unwrap();
        w.delete_attrs("keep/2").unwrap();
        let want = ["keep/1", "p/after", "w/after", "w/before"];
        assert_lists(&open(dir.path()), &want, &what);
        for handle in [&parent, &w] {
            handle.note_foreign_write();
            assert_lists(handle, &want, &what);
        }
    }
}

#[test]
fn a_fold_keeps_what_a_worker_writes_meanwhile() {
    let (dir, parent) = kept();
    let w = worker(dir.path());
    let mut want = vec!["keep/1".to_string(), "keep/2".to_string()];
    let mut folds = 0;
    for i in 0..20 {
        bloat(dir.path());
        let header = first_line(dir.path());
        let path = format!("w/{i:02}");
        // The worker has read the bloat, so its next write is quick enough to land inside the listing.
        w.put_attrs("keep/1", &owned(&path)).unwrap();
        parent.note_foreign_write();
        let start = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                // Later each round, to fall at different points of the listing.
                std::thread::sleep(Duration::from_millis(2 * i));
                w.put_attrs(&path, &row("1")).unwrap();
            });
            start.wait();
            parent.list_objects().unwrap();
        });
        want.push(path);
        want.sort();
        folds += usize::from(first_line(dir.path()) != header);
        assert_eq!(open(dir.path()).list_objects().unwrap(), want, "round {i}: a fold lost a record");
        parent.note_foreign_write();
        assert_eq!(parent.list_objects().unwrap(), want, "round {i}");
    }
    assert!(folds > 0, "the server never folded");
}

#[test]
fn a_fold_waits_for_the_index_lock_without_blocking_the_caller() {
    for shared in [false, true] {
        let what = format!("shared={shared}");
        let (dir, s) = kept();
        let s = Arc::new(s);
        bloat(dir.path());
        let before = log_bytes(dir.path());
        let header = first_line(dir.path());
        // Another process's hold on the index lock.
        let lock = fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join(crate::coordinator::LOCK_SUBDIR).join("object-index.lock"))
            .unwrap();
        if shared {
            lock.lock_shared().unwrap();
        } else {
            lock.lock().unwrap();
        }

        s.note_foreign_write();
        let (done, listed) = std::sync::mpsc::channel();
        let reader = s.clone();
        // Not joined: a listing that waits for the lock would never return while it is held.
        std::thread::spawn(move || done.send(reader.list_objects().unwrap()));
        let listed = listed.recv_timeout(Duration::from_secs(30)).expect("the listing waited for the lock");
        assert_eq!(listed, ["keep/1", "keep/2"], "{what}");
        assert!(log_bytes(dir.path()) == before, "{what}: folded while the lock was held");

        lock.unlock().unwrap();
        s.note_foreign_write();
        assert_lists(&s, &["keep/1", "keep/2"], &what);
        assert_folded(dir.path(), &header, &what);
    }
}

/// Makes a directory unwritable until dropped, so a file cannot be replaced in it but those there can
/// still be appended to.
#[cfg(unix)]
struct ReadOnlyDir(std::path::PathBuf);

#[cfg(unix)]
impl ReadOnlyDir {
    fn new(path: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(fs::File::create(path.join("probe")).is_err(), "the directory is still writable (running as root?)");
        ReadOnlyDir(path.to_path_buf())
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

/// The messages of this thread's captured events at `level`.
fn logged(layer: &CaptureLayer, level: &str) -> Vec<String> {
    let of_level = layer.events().into_iter().filter(|e| e.level == level);
    of_level.map(|e| e.fields.get("message").cloned().unwrap_or_default()).collect()
}

fn capture() -> (CaptureLayer, tracing::subscriber::DefaultGuard) {
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    (layer, guard)
}

#[cfg(unix)]
#[test]
fn a_failed_fold_waits_for_the_log_to_grow_before_a_probe_retries() {
    let (dir, s) = kept();
    bloat(dir.path());
    let (layer, _guard) = capture();
    let attempts = || logged(&layer, "WARN").iter().filter(|m| m.contains("could not be folded")).count();
    let _unwritable = ReadOnlyDir::new(dir.path());
    // A probe reads the file every time, and is no write.
    s.probe_foreign_descendant("keep/", None, 10).unwrap();
    s.probe_foreign_descendant("keep/", None, 10).unwrap();
    assert_eq!(attempts(), 1, "two reads");
    s.note_foreign_write();
    s.probe_foreign_descendant("keep/", None, 10).unwrap();
    assert_eq!(attempts(), 1, "after a foreign write");
    bloat(dir.path());
    s.note_foreign_write();
    s.probe_foreign_descendant("keep/", None, 10).unwrap();
    assert_eq!(attempts(), 2, "a MiB more");
}

#[test]
fn a_fold_syncs_the_store_root() {
    let (dir, s) = kept();
    bloat(dir.path());
    let header = first_line(dir.path());
    s.note_foreign_write();
    sync_trace::start();
    s.list_objects().unwrap();
    let synced = sync_trace::take();
    assert_folded(dir.path(), &header, "the listing");
    assert_eq!(synced, [format!("sync {}", dir.path().display())]);
}

#[test]
fn an_append_in_doubt_names_the_hidden_paths_once_and_escaped() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.put_attrs("old/a\nforged", &row("1")).unwrap();
    s.set_fail_index_write(true);
    s.set_fail_index_cut(true);
    let (layer, _guard) = capture();
    s.put_delete_batch(&[], &gone(&["old/a\nforged"])).expect_err("the failed append");
    let errors = logged(&layer, "ERROR");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("old/a\\x0aforged") && !errors[0].contains('\n'), "{errors:?}");
}

#[cfg(unix)]
#[test]
fn a_failed_fold_does_not_fail_the_write() {
    let (layer, _guard) = capture();
    // A failed fold holds back the next, so the delete and the listing each get a store of their own.
    let (dir, s) = kept();
    bloat(dir.path());
    let header = first_line(dir.path());
    {
        let _unwritable = ReadOnlyDir::new(dir.path());
        s.put_attrs("new", &row("1")).expect("a create whose fold fails");
        assert_eq!(failed_folds(&layer), 1, "the create tried a fold");
        assert_eq!(first_line(dir.path()), header, "control: no fold could land");
    }
    {
        let (dir, s) = kept();
        bloat(dir.path());
        let header = first_line(dir.path());
        let _unwritable = ReadOnlyDir::new(dir.path());
        s.delete_attrs("keep/2").expect("a delete whose fold fails");
        assert_eq!(failed_folds(&layer), 2, "the delete tried a fold");
        assert_eq!(first_line(dir.path()), header, "control: no fold could land");
        assert_lists(&s, &["keep/1"], "after the delete");
    }
    {
        let (dir, s) = kept();
        bloat(dir.path());
        let header = first_line(dir.path());
        let _unwritable = ReadOnlyDir::new(dir.path());
        s.note_foreign_write();
        assert_lists(&s, &["keep/1", "keep/2"], "a listing whose fold fails");
        assert_eq!(failed_folds(&layer), 3, "the listing tried a fold");
        assert_eq!(first_line(dir.path()), header, "control: no fold could land");
    }
    // A handle that does not fold, so the fold below is the first handle's.
    assert_lists(&FsStore::open(dir.path()).unwrap(), &["keep/1", "keep/2", "new"], "reopened");
    assert_eq!(first_line(dir.path()), header, "control: nothing has folded yet");

    // More than 1 MiB of dead lines: the failed fold is tried again only past that.
    bloat(dir.path());
    s.note_foreign_write();
    assert_lists(&s, &["keep/1", "keep/2", "new"], "the next listing");
    assert_folded(dir.path(), &header, "once the directory is writable again and the log 1 MiB longer");
}

#[cfg(unix)]
#[test]
fn a_fold_whose_directory_sync_fails_stands_and_warns_once() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, s) = kept();
    bloat(dir.path());
    let header = first_line(dir.path());
    let (layer, _guard) = capture();
    let unsynced = || logged(&layer, "WARN").iter().filter(|m| m.contains("may not survive a power loss")).count();

    // Write and search, no read: the fold's temp file and rename work, opening the directory does not.
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o300)).unwrap();
    // Restores on unwind too.
    let _restore = ReadOnlyDir(dir.path().to_path_buf());
    assert!(fs::File::open(dir.path()).is_err(), "the directory is still readable (running as root?)");
    s.note_foreign_write();
    assert_lists(&s, &["keep/1", "keep/2"], "the listing that folded");
    s.note_foreign_write();
    assert_lists(&s, &["keep/1", "keep/2"], "the next listing");

    assert_folded(dir.path(), &header, "the fold landed");
    assert_eq!(unsynced(), 1);
}

/// Appends one-path `add` lines, as workers' creates would, until the log is at least `bytes` longer.
/// `prefix` keeps each call's paths apart.
fn grow(root: &Path, prefix: &str, bytes: u64) {
    let mut added = Vec::new();
    for i in 0.. {
        if added.len() as u64 >= bytes {
            break;
        }
        added.extend(encode_line(&Change::add(&[&format!("{prefix}/{i:06}")])).unwrap());
    }
    let mut file = fs::OpenOptions::new().append(true).open(root.join(OBJECT_LOG_FILE)).unwrap();
    file.write_all(&added).unwrap();
}

const MIB: u64 = 1024 * 1024;

/// What the parent does when a worker is reaped.
fn reap(store: &FsStore) {
    store.note_foreign_write();
    store.fold_if_due();
}

#[test]
fn the_server_folds_what_workers_created_without_a_listing() {
    let dir = tempfile::tempdir().unwrap();
    let parent = open(dir.path());
    let w = worker(dir.path());
    w.put_attrs("w/first", &row("1")).unwrap();
    grow(dir.path(), "grown", MIB + 64 * 1024);
    let header = first_line(dir.path());
    w.put_attrs("w/last", &row("1")).unwrap();
    assert_eq!(first_line(dir.path()), header, "control: the worker folded");
    let grown = log_bytes(dir.path()).len();

    reap(&parent);
    let folded = log_bytes(dir.path());
    assert!(first_line(dir.path()) != header, "not folded, {grown} bytes");
    assert!(folded.len() < grown * 2 / 3, "{grown} -> {} bytes", folded.len());

    let listed = open(dir.path()).list_objects().unwrap();
    assert!(listed.iter().any(|p| p == "w/first") && listed.iter().any(|p| p == "w/last"));
    assert_eq!(parent.list_objects().unwrap(), listed);
}

#[test]
fn a_fold_check_on_a_log_that_is_not_due_reads_nothing() {
    for base in [0, 40_000] {
        let paths = numbered(base);
        let dir = seeded(&paths);
        let s = open(dir.path());
        assert_eq!(s.list_objects().unwrap().len(), base);
        let w = worker(dir.path());
        w.put_attrs("w/one", &row("1")).unwrap();
        // Past 1 MiB appended to the large base, and still under that base plus 1 MiB.
        if base > 0 {
            assert!(log_bytes(dir.path()).len() as u64 > 2 * MIB / 5, "setup: a large base");
            grow(dir.path(), "under", MIB + 64 * 1024);
        }
        let header = first_line(dir.path());
        let before = s.index_bytes();
        reap(&s);
        reap(&s);
        assert_eq!(s.index_bytes(), before, "{base} in the base: a check that is not due read the log");
        assert_eq!(first_line(dir.path()), header);

        // Control: the same handle does fold once it is due.
        grow(dir.path(), "over", 2 * MIB);
        reap(&s);
        assert!(first_line(dir.path()) != header, "{base} in the base: never folded");
    }
}

#[test]
fn a_fold_check_is_only_for_a_server_that_folds() {
    let dir = tempfile::tempdir().unwrap();
    let server = open(dir.path());
    server.put_attrs("keep/1", &row("1")).unwrap();
    let w = worker(dir.path());
    let plain = FsStore::open(dir.path()).unwrap();
    grow(dir.path(), "grown", MIB + 64 * 1024);
    let before = log_bytes(dir.path());
    for (what, handle) in [("a worker", &w), ("a handle that did not ask", &plain)] {
        let read = handle.index_bytes();
        reap(handle);
        assert_eq!(handle.index_bytes(), read, "{what} read the log");
        assert!(log_bytes(dir.path()) == before, "{what} changed the log");
    }
    reap(&server);
    assert!(log_bytes(dir.path()).len() < before.len(), "control: the log was due");
}

#[cfg(unix)]
#[test]
fn a_fold_check_that_failed_waits_for_another_mebibyte() {
    let (dir, s) = kept();
    grow(dir.path(), "grown", MIB + 64 * 1024);
    let header = first_line(dir.path());
    let (layer, _guard) = capture();
    let attempts = || logged(&layer, "WARN").iter().filter(|m| m.contains("could not be folded")).count();
    {
        let _unwritable = ReadOnlyDir::new(dir.path());
        for _ in 0..5 {
            reap(&s);
        }
        assert_eq!(attempts(), 1, "many checks of an unchanged log");
        grow(dir.path(), "half", MIB / 2);
        reap(&s);
        assert_eq!(attempts(), 1, "half a MiB more");
        grow(dir.path(), "rest", MIB / 2 + 64 * 1024);
        reap(&s);
        reap(&s);
        assert_eq!(attempts(), 2, "a MiB more");
        assert_eq!(first_line(dir.path()), header, "control: no fold could land");
    }
    grow(dir.path(), "after", MIB + 64 * 1024);
    reap(&s);
    assert!(first_line(dir.path()) != header, "not folded once the directory is writable again");
}

/// The "could not be folded" warnings captured so far.
fn failed_folds(layer: &CaptureLayer) -> usize {
    logged(layer, "WARN").iter().filter(|m| m.contains("could not be folded")).count()
}

#[cfg(unix)]
#[test]
fn a_fold_that_failed_in_a_listing_holds_back_every_path_until_a_mebibyte_more() {
    let (dir, s) = kept();
    bloat(dir.path());
    let header = first_line(dir.path());
    let (layer, _guard) = capture();
    let _unwritable = ReadOnlyDir::new(dir.path());
    let list = |s: &FsStore| {
        s.note_foreign_write();
        s.list_objects().unwrap();
    };
    list(&s);
    assert_eq!(failed_folds(&layer), 1, "the listing that tried");

    // Each moves the generation stamp.
    list(&s);
    assert_eq!(failed_folds(&layer), 1, "the next listing");
    s.put_attrs("new", &row("1")).unwrap();
    assert_eq!(failed_folds(&layer), 1, "a write");
    reap(&s);
    assert_eq!(failed_folds(&layer), 1, "a worker exit");

    type Path_ = fn(&FsStore);
    let paths: [(&str, Path_); 3] = [
        ("a listing", |s| {
            s.note_foreign_write();
            s.list_objects().unwrap();
        }),
        ("a write", |s| s.put_attrs("later", &row("1")).unwrap()),
        ("a worker exit", reap),
    ];
    for (i, (what, path)) in paths.into_iter().enumerate() {
        grow(dir.path(), &format!("more{i}"), MIB + 64 * 1024);
        // The write must add a path to read the longer log and append.
        if what == "a write" {
            s.note_foreign_write();
        }
        path(&s);
        assert_eq!(failed_folds(&layer), i + 2, "{what}, a MiB more");
        path(&s);
        assert_eq!(failed_folds(&layer), i + 2, "{what}, at the same length");
    }
    assert_eq!(first_line(dir.path()), header, "control: no fold could land");
}

#[cfg(unix)]
#[test]
fn a_fold_that_lands_clears_the_wait() {
    let (dir, s) = kept();
    bloat(dir.path());
    let header = first_line(dir.path());
    {
        let _unwritable = ReadOnlyDir::new(dir.path());
        reap(&s);
        s.note_foreign_write();
        s.list_objects().unwrap();
        assert_eq!(first_line(dir.path()), header, "control: no fold could land");
    }
    grow(dir.path(), "more", MIB + 64 * 1024);
    reap(&s);
    let folded = first_line(dir.path());
    assert!(folded != header, "setup: a MiB more folds");

    // Due again, and still shorter than the length the failed fold waited for.
    bloat(dir.path());
    reap(&s);
    assert!(first_line(dir.path()) != folded, "the wait outlived the fold that landed");
}

#[cfg(unix)]
#[test]
fn a_wipe_clears_the_wait_of_a_failed_fold() {
    let (dir, s) = kept();
    bloat(dir.path());
    {
        let _unwritable = ReadOnlyDir::new(dir.path());
        reap(&s);
    }
    s.wipe_all().unwrap();
    worker(dir.path()).put_attrs("after", &row("1")).unwrap();
    grow(dir.path(), "grown", MIB + 64 * 1024);
    let header = first_line(dir.path());
    reap(&s);
    assert!(first_line(dir.path()) != header, "the wait outlived the wipe");
}

#[test]
fn a_wipe_clears_the_threshold_last_read() {
    let dir = seeded(&numbered(40_000));
    let s = open(dir.path());
    assert_eq!(s.list_objects().unwrap().len(), 40_000);
    s.wipe_all().unwrap();
    worker(dir.path()).put_attrs("after", &row("1")).unwrap();
    // Past an empty store's threshold, under the wiped one's.
    grow(dir.path(), "grown", MIB + 64 * 1024);
    let header = first_line(dir.path());
    reap(&s);
    assert!(first_line(dir.path()) != header, "the threshold outlived the wipe");
}

#[cfg(unix)]
#[test]
fn a_first_index_write_whose_directory_sync_fails_stands_and_warns_once() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    assert!(!dir.path().join(OBJECT_LOG_FILE).exists(), "control: no log yet");
    let (layer, _guard) = capture();
    let unsynced = || logged(&layer, "WARN").iter().filter(|m| m.contains("may not survive a power loss")).count();

    // Write and search, no read: the temp file and rename work, opening the directory does not.
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o300)).unwrap();
    // Restores on unwind too.
    let _restore = ReadOnlyDir(dir.path().to_path_buf());
    assert!(fs::File::open(dir.path()).is_err(), "the directory is still readable (running as root?)");
    s.put_attrs("first", &row("1")).expect("the write stands");
    s.put_attrs("second", &row("1")).unwrap();

    assert_lists(&s, &["first", "second"], "both writes");
    assert_eq!(unsynced(), 1);
}

#[test]
fn a_fold_check_does_not_wait_for_a_held_index_lock() {
    let (dir, s) = kept();
    let s = Arc::new(s);
    grow(dir.path(), "grown", MIB + 64 * 1024);
    let before = log_bytes(dir.path());
    let header = first_line(dir.path());
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join(crate::coordinator::LOCK_SUBDIR).join("object-index.lock"))
        .unwrap();
    lock.lock().unwrap();

    let (done, returned) = std::sync::mpsc::channel();
    let checker = s.clone();
    // Not joined: a check that waits for the lock would never return while it is held.
    std::thread::spawn(move || {
        reap(&checker);
        done.send(())
    });
    returned.recv_timeout(Duration::from_secs(30)).expect("the check waited for the lock");
    assert!(log_bytes(dir.path()) == before, "changed while the lock was held");

    // No growth since: a wait set by the busy lock would hold this one back.
    lock.unlock().unwrap();
    reap(&s);
    assert!(first_line(dir.path()) != header, "not folded once the lock was free");
}

/// The damaged-index warning of a worker, as captured.
fn hint_warnings(layer: &CaptureLayer) -> usize {
    logged(layer, "WARN").iter().filter(|m| m.contains("this worker starts with an empty object hint")).count()
}

fn index_lock_file(root: &Path) -> fs::File {
    let path = root.join(crate::coordinator::LOCK_SUBDIR).join("object-index.lock");
    fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).unwrap()
}

/// What each operation that needs the index does with it, on a handle of its own.
type IndexUse = (&'static str, fn(&FsStore) -> std::io::Result<()>);
const INDEX_USES: &[IndexUse] = &[
    ("list", |s| s.list_objects().map(drop)),
    ("query", |s| s.query(&crate::store::Query::default()).map(drop)),
    ("children", |s| s.object_children("obj", None, 10).map(drop)),
    ("probe", |s| s.probe_foreign_descendant("obj/", None, 10).map(drop)),
    ("create", |s| s.put_attrs("new/a", &row("new"))),
    ("rewrite", |s| s.put_attrs("p", &row("new"))),
    ("batch", |s| s.put_attrs_batch(&batch(&["new/b", "p"]))),
    ("delete", |s| s.delete_attrs("p")),
];

/// A store of `n` listed paths and one stored row, `p`.
fn with_a_row(n: usize) -> tempfile::TempDir {
    let mut paths = numbered(n);
    paths.push("p".to_string());
    let dir = seeded(&paths);
    open(dir.path()).put_attrs("p", &row("old")).unwrap();
    dir
}

#[test]
fn a_worker_that_needs_no_index_reads_none_of_it() {
    for n in [10, 5000] {
        let dir = with_a_row(n);
        let w = worker(dir.path());
        assert_eq!(w.index_bytes().0, 0, "{n} objects: opening read the index");
        assert_eq!(w.get_attrs("p").unwrap(), row("old"));
        assert!(w.get_attrs("absent").unwrap().is_empty());
        assert_eq!(w.index_bytes().0, 0, "{n} objects: a plain read read the index");
    }
}

#[test]
fn a_worker_reads_the_index_once_for_the_operations_that_need_it() {
    for (what, op) in INDEX_USES {
        let dir = with_a_row(2000);
        let whole = log_bytes(dir.path()).len() as u64;
        let w = worker(dir.path());
        op(&w).unwrap_or_else(|e| panic!("{what}: {e}"));
        let read = w.index_bytes().0;
        assert!((whole..whole + whole / 2).contains(&read), "{what}: {read} bytes of {whole}");
        for (_, again) in INDEX_USES {
            again(&w).unwrap();
        }
        let more = w.index_bytes().0 - read;
        assert!(more < whole / 2, "{what}: the operations after it read {more} bytes more");
    }
}

/// Loading grows with the store, so it must not hold up every other writer.
#[test]
fn a_worker_reads_the_whole_index_before_it_waits_for_the_lock() {
    for (what, op) in INDEX_USES.iter().filter(|(what, _)| ["create", "batch", "delete"].contains(what)) {
        let dir = with_a_row(2000);
        let whole = log_bytes(dir.path()).len() as u64;
        let w = worker(dir.path());
        let lock = index_lock_file(dir.path());
        lock.lock().unwrap();
        std::thread::scope(|scope| {
            let write = scope.spawn(|| op(&w));
            let end = Instant::now() + Duration::from_secs(30);
            while w.index_bytes().0 < whole && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            let (read, finished) = (w.index_bytes().0, write.is_finished());
            lock.unlock().unwrap();
            write.join().unwrap().unwrap();
            assert_eq!(read, whole, "{what}: read while another writer held the lock");
            assert!(!finished, "{what}: written without the lock");
        });
    }
}

#[test]
fn a_workers_first_rewrite_of_a_listed_row_needs_no_exclusive_lock() {
    let rewrites: [IndexUse; 2] =
        [("rewrite", |s| s.put_attrs("p", &row("new"))), ("batch", |s| s.put_attrs_batch(&batch(&["p"])))];
    for (what, op) in rewrites {
        let dir = with_a_row(10);
        let w = Arc::new(worker(dir.path()));
        let lock = index_lock_file(dir.path());
        lock.lock_shared().unwrap();
        let (done, returned) = std::sync::mpsc::channel();
        let writer = w.clone();
        // Not joined: a write that waits for the exclusive lock would never return while it is held shared.
        std::thread::spawn(move || done.send(op(&writer)));
        let wrote = returned.recv_timeout(Duration::from_secs(30));
        wrote.unwrap_or_else(|_| panic!("{what}: waited for the exclusive lock")).unwrap();
        assert_eq!(w.get_attrs("p").unwrap(), row("new"), "{what}");
    }
}

#[test]
fn a_worker_refuses_what_needs_a_damaged_index_and_answers_the_rest() {
    for (what, op) in INDEX_USES {
        let dir = with_a_row(10);
        fs::write(dir.path().join(OBJECT_LOG_FILE), b"not a log").unwrap();
        let (layer, _guard) = capture();
        let w = worker(dir.path());
        assert_eq!(w.get_attrs("p").unwrap(), row("old"), "{what}");
        assert_eq!(hint_warnings(&layer), 0, "{what}: warned before anything needed the index");
        for _ in 0..2 {
            let e = op(&w).expect_err(what);
            assert!(crate::store::is_object_index_fault(&e), "{what}: {e}");
        }
        assert_eq!(hint_warnings(&layer), 1, "{what}");
        assert_eq!(w.get_attrs("p").unwrap(), row("old"), "{what}: written");
        assert!(w.get_attrs("new/a").unwrap().is_empty() && w.get_attrs("new/b").unwrap().is_empty(), "{what}");
        assert_eq!(log_bytes(dir.path()), b"not a log", "{what}: the damaged index was changed");
    }
}

/// The load at first use is a safety net: it says so once, and never after `prepare_index`.
#[test]
fn a_worker_warns_once_when_the_index_was_not_prepared() {
    for (what, op) in INDEX_USES {
        for prepared in [true, false] {
            let dir = with_a_row(10);
            let (layer, _guard) = capture();
            let w = worker(dir.path());
            if prepared {
                w.prepare_index();
            }
            for _ in 0..2 {
                op(&w).unwrap_or_else(|e| panic!("{what}: {e}"));
            }
            let warned =
                logged(&layer, "WARN").iter().filter(|m| m.contains("read the object index at its first use")).count();
            assert_eq!(warned, usize::from(!prepared), "{what}, prepared={prepared}");
        }
    }
}

#[test]
fn a_worker_sees_what_was_written_between_its_open_and_its_first_use_of_the_index() {
    let dir = with_a_row(3);
    let w = worker(dir.path());
    let s = open(dir.path());
    s.put_attrs("late", &row("1")).unwrap();
    s.delete_attrs("p").unwrap();
    assert_lists(&w, &["late", "obj/00000", "obj/00001", "obj/00002"], "the first listing");
}
