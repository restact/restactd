//! [`Coordinator::read_settled`]: a read of two rows takes both from one save, waits for a save that is under way and
//! for nothing else, and works without the marks file.
//!
//! A channel, a file or a rendezvous orders the steps of a case. Where a case bounds how long a read takes, or needs two
//! steps close together, it tries several times. The tables report all their wrong answers at once.

use std::collections::BTreeSet;
use std::os::unix::fs::{symlink, FileExt as _};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::coordinator::{Coordinator, FileLockCoordinator, InProcessCoordinator, ODD_WAIT};
use crate::store::MemStore;
use crate::tests::kill_on_drop::{KillOnDrop, SpawnOwned as _};
use crate::tests::multi_node_mem_tests::SpanningCoord;
use crate::wasm_exec::InvokeError;

const KEY: &str = "objs/marked";
/// The backstop of a step that must happen.
const STEP: Duration = Duration::from_secs(30);
/// How long a read stays between its two rows for a step made elsewhere.
const INSIDE: Duration = Duration::from_secs(10);
/// How long a read that has to wait may run before it gives up.
const BRIEF: Duration = Duration::from_millis(300);
/// The marks file: one count for each of the 4096 stripes.
const MARKS_LEN: usize = 4096 * 8;

/// The marks file of the data directory.
pub(super) fn marks_file(data_dir: &Path) -> PathBuf {
    data_dir.join("store").join("locks").join("marks")
}

/// The count of `KEY`'s stripe, if the file has one.
fn mark(data_dir: &Path, c: &FileLockCoordinator) -> Option<u64> {
    let bytes = std::fs::read(marks_file(data_dir)).ok()?;
    let at = c.stripe_of(KEY) * 8;
    let count = bytes.get(at..at + 8)?;
    Some(u64::from_le_bytes(count.try_into().ok()?))
}

/// The row of an object and the record beside it.
trait Rows: Send + Sync {
    fn row(&self) -> u64;
    fn record(&self) -> u64;
    fn put_row(&self, to: u64);
    fn put_record(&self, to: u64);
}

struct InMemory {
    row: AtomicU64,
    record: AtomicU64,
}

impl InMemory {
    fn at(n: u64) -> Arc<Self> {
        Arc::new(Self { row: AtomicU64::new(n), record: AtomicU64::new(n) })
    }
}

impl Rows for InMemory {
    fn row(&self) -> u64 {
        self.row.load(Ordering::SeqCst)
    }
    fn record(&self) -> u64 {
        self.record.load(Ordering::SeqCst)
    }
    fn put_row(&self, to: u64) {
        self.row.store(to, Ordering::SeqCst);
    }
    fn put_record(&self, to: u64) {
        self.record.store(to, Ordering::SeqCst);
    }
}

/// The two rows as files, each replaced whole, for two processes.
struct InFiles(PathBuf);

impl InFiles {
    fn at(dir: &Path, row: u64, record: u64) -> Arc<Self> {
        let files = Self(dir.to_path_buf());
        files.put_row(row);
        files.put_record(record);
        Arc::new(files)
    }
    fn get(&self, name: &str) -> u64 {
        std::fs::read_to_string(self.0.join(name)).expect("read a row").parse().expect("a number")
    }
    fn put(&self, name: &str, to: u64) {
        let next = self.0.join(format!("{name}.next"));
        std::fs::write(&next, to.to_string()).expect("write a row");
        std::fs::rename(&next, self.0.join(name)).expect("replace a row");
    }
}

impl Rows for InFiles {
    fn row(&self) -> u64 {
        self.get("row")
    }
    fn record(&self) -> u64 {
        self.get("record")
    }
    fn put_row(&self, to: u64) {
        self.put("row", to);
    }
    fn put_record(&self, to: u64) {
        self.put("record", to);
    }
}

/// One save of both rows.
fn save(c: &dyn Coordinator, rows: &dyn Rows, row: u64, record: u64) -> Result<(), String> {
    c.with_locks(&[KEY], &mut || {
        rows.put_row(row);
        rows.put_record(record);
        Ok(())
    })
    .map_err(|e| format!("{e:?}"))
}

/// One read of both rows, `between` run between the two with the number of the run. `None`: it gave up after `limit`.
fn read(
    c: &dyn Coordinator,
    limit: Duration,
    rows: &dyn Rows,
    mut between: impl FnMut(usize),
) -> Result<Option<(u64, u64)>, String> {
    let mut runs = 0;
    let mut got = None;
    let settled = c.read_settled(KEY, Some(Instant::now() + limit), &mut || {
        runs += 1;
        let row = rows.row();
        between(runs);
        got = Some((row, rows.record()));
        Ok(())
    });
    match settled {
        Ok(true) => Ok(got),
        Ok(false) => Ok(None),
        Err(e) => Err(format!("{e:?}")),
    }
}

fn quiet(c: &dyn Coordinator, rows: &dyn Rows) -> Result<Option<(u64, u64)>, String> {
    read(c, STEP, rows, |_| ())
}

fn start<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(f()));
    rx
}

fn finished<T>(rx: &Receiver<T>, what: &str) -> T {
    rx.recv_timeout(STEP).unwrap_or_else(|e| panic!("{what}: did not finish: {e}"))
}

/// Whether `f` becomes true before `limit` passes.
fn within(limit: Duration, f: impl Fn() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    f()
}

/// A coordinator as a reader and a writer hold it: one and the same in one process, two over one directory else.
struct Lane {
    name: &'static str,
    reader: Arc<dyn Coordinator>,
    writer: Arc<dyn Coordinator>,
    files: Option<Files>,
}

fn lanes() -> Vec<Lane> {
    let one: Arc<dyn Coordinator> = Arc::new(in_process());
    let files = Files::new();
    vec![
        Lane { name: "in-process", reader: one.clone(), writer: one, files: None },
        Lane { name: "file locks", reader: files.reader.clone(), writer: files.writer.clone(), files: Some(files) },
    ]
}

fn in_process() -> InProcessCoordinator {
    (0..64)
        .map(|_| InProcessCoordinator::new(Arc::new(MemStore::new())).expect("coordinator"))
        .find(|c| has_neighbours(c))
        .expect("a coordinator with stripes on both sides of the key's")
}

/// Whether many stripes lie on each side of `KEY`'s. Each coordinator and each data directory has its own mapping.
fn has_neighbours(c: &dyn Coordinator) -> bool {
    (1024..3072).contains(&c.stripe_of(KEY))
}

fn open_server(dir: &Path) -> std::io::Result<Arc<FileLockCoordinator>> {
    FileLockCoordinator::open_server(dir, Arc::new(MemStore::new())).map(Arc::new)
}

fn open_worker(dir: &Path) -> Arc<FileLockCoordinator> {
    Arc::new(FileLockCoordinator::open_worker(dir, Arc::new(MemStore::new())).expect("worker locks"))
}

/// A data directory a server has opened, with a writer and a reader of their own.
struct Files {
    dir: tempfile::TempDir,
    writer: Arc<FileLockCoordinator>,
    reader: Arc<FileLockCoordinator>,
}

impl Files {
    /// After a first read of `KEY`, so its count is even.
    fn new() -> Self {
        let f = Self::fresh();
        let rows = InMemory::at(1);
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "setup: a first read");
        f
    }
    /// As the server's first start leaves it, with no read or save yet.
    fn fresh() -> Self {
        (0..64)
            .map(|_| {
                let dir = tempfile::tempdir().expect("tempdir");
                let writer = open_server(dir.path()).expect("server locks");
                let reader = open_worker(dir.path());
                Self { dir, writer, reader }
            })
            .find(|f| has_neighbours(f.reader.as_ref()))
            .expect("a directory with stripes on both sides of the key's")
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn marks(&self) -> PathBuf {
        marks_file(self.path())
    }
}

/// What the server writes where it finds no good file: every count 1, which sends reads to the lock.
fn new_counts() -> Vec<u8> {
    1u64.to_le_bytes().repeat(4096)
}

/// A key of another stripe than `KEY`'s.
fn other_key(c: &dyn Coordinator) -> String {
    (0..64)
        .map(|n| format!("objs/other-{n}"))
        .find(|k| c.stripe_of(k) != c.stripe_of(KEY))
        .expect("a key of another stripe")
}

/// A key whose stripe a save locks and marks before `KEY`'s.
fn key_below(c: &dyn Coordinator) -> String {
    let at = c.stripe_of(KEY);
    (0..256).map(|n| format!("objs/side-{n}")).find(|k| c.stripe_of(k) < at).expect("a key of a lower stripe")
}

/// A key whose stripe a save locks and marks after `KEY`'s.
fn key_above(c: &dyn Coordinator) -> String {
    let at = c.stripe_of(KEY);
    (0..256).map(|n| format!("objs/side-{n}")).find(|k| c.stripe_of(k) > at).expect("a key of a higher stripe")
}

/// A save on a thread of its own that stops between its two rows until `go`.
struct Held {
    inside: Receiver<()>,
    go: Sender<()>,
    saved: Receiver<Result<(), String>>,
}

/// Starts a save of `keys` with `n` in both rows, and returns when it is about to ask for its locks.
fn held_save(c: &Arc<dyn Coordinator>, rows: &Arc<InMemory>, keys: Vec<String>, n: u64) -> Held {
    let (asks_tx, asks) = channel();
    let (inside_tx, inside) = channel();
    let (go, go_rx) = channel::<()>();
    let (c, r) = (c.clone(), rows.clone());
    let saved = start(move || {
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let _ = asks_tx.send(());
        c.with_locks(&keys, &mut || {
            r.put_row(n);
            let _ = inside_tx.send(());
            let _ = go_rx.recv_timeout(STEP);
            r.put_record(n);
            Ok(())
        })
        .map_err(|e| format!("{e:?}"))
    });
    assert!(asks.recv_timeout(STEP).is_ok(), "the save never started");
    Held { inside, go, saved }
}

/// Where two readers meet, each inside its body.
#[derive(Default)]
struct Meeting {
    here: Mutex<BTreeSet<usize>>,
    came: Condvar,
}

impl Meeting {
    /// Whether the other reader came while this one was here. A body that runs again meets again.
    fn meet(&self, who: usize) -> bool {
        let mut here = self.here.lock().expect("the meeting");
        here.insert(who);
        self.came.notify_all();
        let (here, _) = self.came.wait_timeout_while(here, INSIDE, |h| h.len() < 2).expect("the meeting");
        here.len() >= 2
    }
}

/// Whether two readers are inside their bodies together.
fn two_meet(c: &Arc<dyn Coordinator>, rows: &Arc<InMemory>) -> bool {
    let meeting = Arc::new(Meeting::default());
    let readers: Vec<_> = (0..2)
        .map(|who| {
            let (c, rows, meeting) = (c.clone(), rows.clone(), meeting.clone());
            start(move || {
                let mut met = false;
                let got = read(c.as_ref(), STEP, rows.as_ref(), |_| met = meeting.meet(who));
                (got, met)
            })
        })
        .collect();
    let mut both = true;
    for r in &readers {
        let (got, met) = finished(r, "a reader");
        assert!(matches!(got, Ok(Some(_))), "a reader answers: {got:?}");
        both &= met;
    }
    both
}

// ---- readers and saves -----------------------------------------------------------------------------

#[test]
fn two_readers_are_inside_at_once() {
    let mut wrong = Vec::new();
    for lane in lanes() {
        if !two_meet(&lane.reader, &InMemory::at(1)) {
            wrong.push(format!("[{}] the second reader waited for the first", lane.name));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_reader_waits_for_the_save_that_is_in_its_body_until_its_deadline() {
    for lane in lanes() {
        let n = lane.name;
        let rows = InMemory::at(1);
        let (inside_tx, inside) = channel();
        let (go, go_rx) = channel::<()>();
        let (c, r) = (lane.writer.clone(), rows.clone());
        let saving = start(move || {
            c.with_locks(&[KEY], &mut || {
                r.put_row(2);
                let _ = inside_tx.send(());
                let _ = go_rx.recv_timeout(STEP);
                r.put_record(2);
                Ok(())
            })
            .map_err(|e| format!("{e:?}"))
        });
        assert!(inside.recv_timeout(STEP).is_ok(), "[{n}] the save never got the lock");
        assert_eq!(
            read(lane.reader.as_ref(), BRIEF, rows.as_ref(), |_| ()),
            Ok(None),
            "[{n}] gives up at its deadline"
        );

        let (c, r) = (lane.reader.clone(), rows.clone());
        let reading = start(move || quiet(c.as_ref(), r.as_ref()));
        let early = reading.recv_timeout(BRIEF);
        assert_eq!(early, Err(RecvTimeoutError::Timeout), "[{n}] a read ended while the save was in its body");
        let _ = go.send(());
        assert_eq!(finished(&saving, "the save"), Ok(()), "[{n}] the save");
        assert_eq!(finished(&reading, "the read"), Ok(Some((2, 2))), "[{n}] the read has the save's two rows");
    }
}

#[test]
fn a_save_that_waited_for_another_one_holds_readers_too() {
    for lane in lanes() {
        let (n, rows) = (lane.name, InMemory::at(1));
        let brief_read = || read(lane.reader.as_ref(), BRIEF, rows.as_ref(), |_| ());
        let first = held_save(&lane.writer, &rows, vec![KEY.to_string()], 2);
        assert!(first.inside.recv_timeout(STEP).is_ok(), "[{n}] the first save never got the lock");
        let second = held_save(&lane.writer, &rows, vec![KEY.to_string()], 3);
        let early = second.inside.recv_timeout(BRIEF);
        assert_eq!(early, Err(RecvTimeoutError::Timeout), "[{n}] two saves were inside at once");
        assert_eq!(brief_read(), Ok(None), "[{n}] a read inside the first save, with the second one waiting");

        let _ = first.go.send(());
        assert_eq!(finished(&first.saved, "the first save"), Ok(()), "[{n}] the first save");
        assert!(second.inside.recv_timeout(STEP).is_ok(), "[{n}] the second save never got the lock");
        assert_eq!(brief_read(), Ok(None), "[{n}] a read inside the second save");

        let _ = second.go.send(());
        assert_eq!(finished(&second.saved, "the second save"), Ok(()), "[{n}] the second save");
        assert_eq!(quiet(lane.reader.as_ref(), rows.as_ref()), Ok(Some((3, 3))), "[{n}] a read after both");
    }
}

/// A count made even after the lock went would be that of the next save, which is inside by then.
#[test]
fn a_save_is_done_with_its_counts_before_the_next_one_gets_the_lock() {
    let f = Files::new();
    let writer: Arc<dyn Coordinator> = f.writer.clone();
    let rows = InMemory::at(1);
    // Many stripes, so the end of the first save takes longer than the start of the second.
    let wide: Vec<String> = (0..100).map(|n| format!("objs/wide-{n}")).chain([KEY.to_string()]).collect();
    for round in 0..20 {
        let first = held_save(&writer, &rows, wide.clone(), 2);
        assert!(first.inside.recv_timeout(STEP).is_ok(), "round {round}: the first save never got its locks");
        let second = held_save(&writer, &rows, vec![KEY.to_string()], 3);
        // Time to come to the lock.
        let early = second.inside.recv_timeout(Duration::from_millis(5));
        assert_eq!(early, Err(RecvTimeoutError::Timeout), "round {round}: two saves were inside at once");
        let _ = first.go.send(());
        assert_eq!(finished(&first.saved, "the first save"), Ok(()), "round {round}: the first save");
        assert!(second.inside.recv_timeout(STEP).is_ok(), "round {round}: the second save never got the lock");
        let count = mark(f.path(), &f.reader);
        assert!(count.is_some_and(|m| m % 2 == 1), "round {round}: the count inside the second save is {count:?}");
        let _ = second.go.send(());
        assert_eq!(finished(&second.saved, "the second save"), Ok(()), "round {round}: the second save");
    }
}

#[test]
fn a_save_of_another_object_holds_no_reader() {
    for lane in lanes() {
        let (rows, other) = (InMemory::at(1), other_key(lane.writer.as_ref()));
        let mut got = Ok(None);
        let saved = lane.writer.with_locks(&[&other], &mut || {
            got = quiet(lane.reader.as_ref(), rows.as_ref());
            Ok(())
        });
        assert!(saved.is_ok(), "[{}] the save of the other object", lane.name);
        assert_eq!(got, Ok(Some((1, 1))), "[{}] the read", lane.name);
    }
}

type Saves = fn(&dyn Coordinator, &dyn Rows) -> Result<(), String>;

/// What happens between the two reads, and the pair it leaves.
const BETWEEN: [(&str, Saves, (u64, u64)); 6] = [
    ("one save", |c, r| save(c, r, 2, 2), (2, 2)),
    ("two saves that leave the row as it was", |c, r| save(c, r, 2, 2).and_then(|()| save(c, r, 1, 3)), (1, 3)),
    ("a save that marks another object first", |c, r| save_as(c, r, &[&key_below(c), KEY], &[]), (2, 2)),
    ("a save that marks another object last", |c, r| save_as(c, r, &[KEY, &key_above(c)], &[]), (2, 2)),
    ("a save that shares another key", |c, r| save_as(c, r, &[KEY], &[&other_key(c)]), (2, 2)),
    ("a save that shares the key", |c, r| save_as(c, r, &[&other_key(c)], &[KEY]), (2, 2)),
];

fn save_as(c: &dyn Coordinator, rows: &dyn Rows, exclusive: &[&str], shared: &[&str]) -> Result<(), String> {
    c.with_locks_shared(exclusive, shared, &mut || {
        rows.put_row(2);
        rows.put_record(2);
        Ok(())
    })
    .map_err(|e| format!("{e:?}"))
}

/// A read whose first run is held between its two rows, for `hold` at most, while `saves` runs on another thread: what it
/// returned, and whether the saves ended meanwhile.
fn read_across(
    reader: &dyn Coordinator,
    writer: &Arc<dyn Coordinator>,
    rows: &Arc<InMemory>,
    hold: Duration,
    saves: Saves,
) -> (Result<Option<(u64, u64)>, String>, bool) {
    let mut saving = None;
    let mut ended = None;
    let got = read(reader, STEP, rows.as_ref(), |run| {
        if run == 1 {
            let (c, r) = (writer.clone(), rows.clone());
            let rx = start(move || saves(c.as_ref(), r.as_ref()));
            ended = rx.recv_timeout(hold).ok();
            saving = Some(rx);
        }
    });
    let meanwhile = ended.is_some();
    let saved = ended.unwrap_or_else(|| finished(&saving.expect("the saves were started"), "the saves"));
    assert_eq!(saved, Ok(()), "the saves");
    (got, meanwhile)
}

#[test]
fn a_read_with_a_save_between_its_two_rows_returns_the_saved_pair() {
    let mut wrong = Vec::new();
    for lane in lanes() {
        for (name, saves, want) in BETWEEN {
            let (got, meanwhile) = read_across(lane.reader.as_ref(), &lane.writer, &InMemory::at(1), INSIDE, saves);
            if !meanwhile {
                wrong.push(format!("[{}] {name}: the save waited for the read", lane.name));
            }
            if got != Ok(Some(want)) {
                wrong.push(format!("[{}] {name}: {got:?}, not {want:?}", lane.name));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A coordinator that brings no read of its own reads under its lock.
#[test]
fn the_default_read_keeps_a_save_out() {
    let c: Arc<dyn Coordinator> = Arc::new(SpanningCoord(in_process()));
    let rows = InMemory::at(1);
    let mut saving = None;
    let mut runs = 0;
    let got = read(c.as_ref(), STEP, rows.as_ref(), |run| {
        runs = run;
        let (c, r) = (c.clone(), rows.clone());
        let rx = start(move || save(c.as_ref(), r.as_ref(), 2, 2));
        assert!(rx.recv_timeout(BRIEF).is_err(), "a save ended inside the read");
        saving = Some(rx);
    });
    assert_eq!((got, runs), (Ok(Some((1, 1))), 1), "one run, and the pair before the save");
    assert_eq!(finished(&saving.expect("the save was started"), "the save"), Ok(()));
}

#[test]
fn a_save_finishes_beside_eight_readers_without_pause() {
    for lane in lanes() {
        let (rows, stop) = (InMemory::at(1), Arc::new(AtomicBool::new(false)));
        let (began_tx, began) = channel();
        let readers: Vec<_> = (0..8)
            .map(|_| {
                let (c, r, stop, began) = (lane.reader.clone(), rows.clone(), stop.clone(), began_tx.clone());
                start(move || {
                    let mut mixed = 0;
                    let mut first = true;
                    while !stop.load(Ordering::SeqCst) {
                        match quiet(c.as_ref(), r.as_ref()) {
                            Ok(Some((row, record))) => mixed += usize::from(row != record),
                            other => panic!("a reader did not answer: {other:?}"),
                        }
                        if std::mem::take(&mut first) {
                            let _ = began.send(());
                        }
                    }
                    mixed
                })
            })
            .collect();
        for _ in 0..8 {
            assert!(began.recv_timeout(STEP).is_ok(), "[{}] a reader never answered", lane.name);
        }
        let (c, r) = (lane.writer.clone(), rows.clone());
        let saving = start(move || (2..12).try_for_each(|n| save(c.as_ref(), r.as_ref(), n, n)));
        let saved = saving.recv_timeout(STEP);
        stop.store(true, Ordering::SeqCst);
        assert_eq!(saved, Ok(Ok(())), "[{}] ten saves beside the readers", lane.name);
        for r in &readers {
            assert_eq!(finished(r, "a reader"), 0, "[{}] a reader mixed two saves", lane.name);
        }
    }
}

/// Every run of the body meets a new save, until the read takes the lock and the save has to wait for it.
#[test]
fn a_reader_that_meets_a_save_every_time_answers_through_the_lock() {
    for lane in lanes() {
        let n = lane.name;
        let rows = InMemory::at(1);
        let before = lane.files.as_ref().map(|f| f.reader.locks_taken());
        let (c, r, w) = (lane.reader.clone(), rows.clone(), lane.writer.clone());
        let reading = start(move || {
            let mut saves = Vec::new();
            let got = read(c.as_ref(), STEP, r.as_ref(), |run| {
                let (w, r, to) = (w.clone(), r.clone(), run as u64 + 1);
                let (tx, rx) = channel();
                saves.push(start(move || {
                    let saved = save(w.as_ref(), r.as_ref(), to, to);
                    let _ = tx.send(());
                    saved
                }));
                let _ = rx.recv_timeout(Duration::from_secs(1));
            });
            (got, saves)
        });
        let (got, saves) = finished(&reading, "the read");
        assert!(matches!(got, Ok(Some((row, record))) if row == record), "[{n}] one save's pair: {got:?}");
        assert!(!saves.is_empty(), "[{n}] no save was made");
        for s in &saves {
            assert_eq!(finished(s, "a save"), Ok(()), "[{n}] a save");
        }
        if let (Some(files), Some(before)) = (&lane.files, before) {
            assert!(files.reader.locks_taken() > before, "[{n}] the read took no lock");
        }
    }
}

/// Every run of the body lets a save finish, so no run finds the count as it was.
#[test]
fn a_read_that_meets_a_save_after_its_deadline_gives_up_after_one_run() {
    for lane in lanes() {
        for limit in [Some(BRIEF), None] {
            let case = format!("[{}] deadline {limit:?}", lane.name);
            let rows = InMemory::at(1);
            let until = limit.map(|l| Instant::now() + l);
            let (mut runs, mut in_time, mut got, mut saves) = (0u64, 0, None, Vec::new());
            let settled = lane.reader.read_settled(KEY, until, &mut || {
                runs += 1;
                let row = rows.row();
                let (w, r, to) = (lane.writer.clone(), rows.clone(), runs + 1);
                let saving = start(move || save(w.as_ref(), r.as_ref(), to, to));
                // Without a deadline the read comes to hold the lock, and the save waits for it.
                match saving.recv_timeout(if until.is_some() { INSIDE } else { BRIEF }) {
                    Ok(saved) => {
                        assert_eq!(saved, Ok(()), "{case}: a save inside the read");
                        in_time += 1;
                    }
                    Err(_) => saves.push(saving),
                }
                if let Some(left) = until.and_then(|d| d.checked_duration_since(Instant::now())) {
                    std::thread::sleep(left);
                }
                got = Some((row, rows.record()));
                Ok(())
            });
            for s in &saves {
                assert_eq!(finished(s, "a save"), Ok(()), "{case}: a save after the read");
            }
            assert!(in_time > 0, "{case}: no save ended inside the read");
            if limit.is_some() {
                assert!(matches!(settled, Ok(false)), "{case}: the read gives up: {settled:?}");
                assert_eq!(runs, 1, "{case}: runs of the body");
            } else {
                assert!(matches!(settled, Ok(true)), "{case}: the read answers: {settled:?}");
                assert!(got.is_some_and(|(row, record)| row == record), "{case}: one save's pair: {got:?}");
            }
        }
    }
}

/// A save shorter than the wait on one odd count costs a reader no lock.
#[test]
fn a_read_that_meets_a_short_save_waits_for_it_on_the_count() {
    let f = Files::new();
    let writer: Arc<dyn Coordinator> = f.writer.clone();
    let rows = InMemory::at(1);
    // One try in time is enough, so a busy machine fails nothing.
    let waited = (0..50).any(|_| {
        let held = held_save(&writer, &rows, vec![KEY.to_string()], 2);
        assert!(held.inside.recv_timeout(STEP).is_ok(), "the save never got the lock");
        let before = f.reader.locks_taken();
        let go = held.go.clone();
        let (reads_tx, reads) = channel::<()>();
        let ending = start(move || {
            let _ = reads.recv_timeout(STEP);
            std::thread::sleep(ODD_WAIT / 10);
            let _ = go.send(());
        });
        let _ = reads_tx.send(());
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((2, 2))), "the read has the save's two rows");
        finished(&ending, "the end of the save");
        assert_eq!(finished(&held.saved, "the save"), Ok(()));
        f.reader.locks_taken() == before
    });
    assert!(waited, "each read took the lock");
}

/// Saves that follow each other closely show a reader a new odd count at each look.
#[test]
fn a_reader_that_finds_another_odd_count_each_time_takes_the_lock() {
    let f = Files::new();
    let rows = InMemory::at(1);
    let marks = std::fs::OpenOptions::new().write(true).open(f.marks()).expect("open the marks");
    let at = 8 * f.reader.stripe_of(KEY) as u64;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let (began_tx, began) = channel();
    let moving = start(move || {
        let mut count = 101u64;
        while !stopped.load(Ordering::SeqCst) {
            marks.write_all_at(&count.to_le_bytes(), at).expect("move the count");
            let _ = began_tx.send(());
            count += 2;
            std::thread::sleep(Duration::from_micros(100));
        }
    });
    assert!(began.recv_timeout(STEP).is_ok(), "the count never moved");
    let before = f.reader.locks_taken();
    let got = read(f.reader.as_ref(), INSIDE, rows.as_ref(), |_| ());
    stop.store(true, Ordering::SeqCst);
    finished(&moving, "the moving count");
    assert_eq!(got, Ok(Some((1, 1))), "the read answers");
    assert!(f.reader.locks_taken() > before, "the read took no lock");
}

/// A save that fails or panics is over: the next readers wait for nothing.
#[test]
fn a_body_that_fails_or_panics_leaves_no_reader_waiting() {
    let mut wrong = Vec::new();
    for lane in lanes() {
        let rows = InMemory::at(1);
        let failed = lane.writer.with_locks(&[KEY], &mut || Err(InvokeError::NotFound));
        assert!(matches!(failed, Err(InvokeError::NotFound)), "[{}] the body's own error", lane.name);
        if !two_meet(&lane.reader, &rows) {
            wrong.push(format!("[{}] after a body that failed", lane.name));
        }
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            lane.writer.with_locks(&[KEY], &mut || -> Result<(), InvokeError> { panic!("the body of a test save") })
        }));
        assert!(panicked.is_err(), "[{}] the panic is the caller's", lane.name);
        if !two_meet(&lane.reader, &rows) {
            wrong.push(format!("[{}] after a body that panicked", lane.name));
        }
    }
    assert!(wrong.is_empty(), "readers waited: {wrong:#?}");
}

#[test]
fn a_quiet_read_takes_no_file_lock() {
    let f = Files::new();
    let rows = InMemory::at(1);
    let before = f.writer.locks_taken();
    assert_eq!(save(f.writer.as_ref(), rows.as_ref(), 2, 2), Ok(()));
    assert_eq!(f.writer.locks_taken(), before + 1, "a save takes one lock, and the count sees it");
    let before = f.reader.locks_taken();
    assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((2, 2))));
    assert_eq!(f.reader.locks_taken(), before, "the read took a file lock");
}

// ---- the marks file --------------------------------------------------------------------------------

#[test]
fn the_server_makes_the_marks_file_and_keeps_a_good_one() {
    let f = Files::fresh();
    let made = std::fs::read(f.marks()).ok();
    assert!(made == Some(new_counts()), "the server makes the file with the count 1 for each stripe");
    // Even and odd ones: an odd count can be that of a save still under way in another process.
    let counts: Vec<u8> = (0..4096u64).flat_map(u64::to_le_bytes).collect();
    std::fs::write(f.marks(), &counts).expect("write the marks");
    open_server(f.path()).expect("a restart");
    assert!(std::fs::read(f.marks()).expect("read the marks") == counts, "a restart keeps the counts");
    for short in [0, 8, MARKS_LEN - 1] {
        std::fs::write(f.marks(), vec![0u8; short]).expect("write a short file");
        open_server(f.path()).expect("a restart over a short file");
        assert!(std::fs::read(f.marks()).expect("the marks") == new_counts(), "a file of {short} bytes is made new");
    }
    // What a start that was cut short leaves behind.
    let part = f.marks().with_file_name("marks.new");
    std::fs::remove_file(f.marks()).expect("remove the marks");
    std::fs::write(&part, [7u8; 12]).expect("write a part of a file");
    open_server(f.path()).expect("a restart beside a part of a file");
    assert!(std::fs::read(f.marks()).ok() == Some(new_counts()), "the file is made beside a part of an earlier one");
    assert!(!part.exists(), "the part is gone");
}

/// A new file says nothing about saves under way, so the first read asks the lock and settles the count.
#[test]
fn the_first_read_after_a_new_marks_file_takes_the_lock_at_once_and_the_next_one_none() {
    let rows = InMemory::at(1);
    let mut fastest = Duration::MAX;
    for _ in 0..20 {
        let f = Files::fresh();
        assert_eq!(mark(f.path(), &f.reader), Some(1), "the count in a new file");
        let before = f.reader.locks_taken();
        let began = Instant::now();
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "the first read");
        fastest = fastest.min(began.elapsed());
        assert_eq!(f.reader.locks_taken(), before + 1, "the first read takes one lock");
        let after = mark(f.path(), &f.reader);
        assert!(after.is_some_and(|m| m % 2 == 0), "the count after the first read is {after:?}, not even");
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "the second read");
        assert_eq!(f.reader.locks_taken(), before + 1, "the second read took a lock");
    }
    // The fastest of them, so a busy machine fails nothing.
    assert!(fastest < ODD_WAIT / 2, "each first read waited before it took the lock: {fastest:?} at least");
}

/// The first read needs the count only for the reads after it.
#[test]
fn a_first_read_that_cannot_settle_the_count_still_answers() {
    let f = Files::fresh();
    let rows = InMemory::at(1);
    assert_eq!(mark(f.path(), &f.reader), Some(1), "the count in a new file");
    f.reader.fail_mark_writes();
    f.reader.fail_mark_removal();
    for n in ["first", "second"] {
        let before = f.reader.locks_taken();
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "the {n} read");
        assert!(f.reader.locks_taken() > before, "the {n} read took no lock");
    }
}

/// The count of a new file is odd already, and the save leaves it odd for its body.
#[test]
fn a_first_save_after_a_new_marks_file_holds_readers() {
    let f = Files::fresh();
    let rows = InMemory::at(1);
    assert_eq!(mark(f.path(), &f.reader), Some(1), "the count in a new file");
    let mut inside = None;
    let saved = f.writer.with_locks(&[KEY], &mut || {
        rows.put_row(2);
        let count = mark(f.path(), &f.reader);
        inside = Some((count, read(f.reader.as_ref(), BRIEF, rows.as_ref(), |_| ())));
        rows.put_record(2);
        Ok(())
    });
    assert!(saved.is_ok(), "the save: {saved:?}");
    let (count, got) = inside.expect("the body ran");
    assert!(count.is_some_and(|m| m % 2 == 1), "the count inside the save is {count:?}, not odd");
    assert_eq!(got, Ok(None), "a read inside the save gives up");
    let before = f.reader.locks_taken();
    assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((2, 2))), "a read after the save");
    assert_eq!(f.reader.locks_taken(), before, "the read after the save took a lock");
}

#[test]
fn a_worker_never_makes_the_marks_file() {
    let f = Files::new();
    let _ = std::fs::remove_file(f.marks());
    let (worker, rows) = (open_worker(f.path()), InMemory::at(1));
    assert_eq!(quiet(worker.as_ref(), rows.as_ref()), Ok(Some((1, 1))));
    assert_eq!(save(worker.as_ref(), rows.as_ref(), 2, 2), Ok(()));
    assert!(!f.marks().exists(), "a worker made the file");
}

#[test]
fn the_server_opens_and_saves_when_the_marks_file_cannot_be_made() {
    // A folder in its place, which no file replaces, or a short file and a folder where the new one is written.
    for in_its_place in [true, false] {
        let case = if in_its_place { "a folder in its place" } else { "a folder where the new file is written" };
        let (f, rows) = (Files::new(), InMemory::at(1));
        std::fs::remove_file(f.marks()).expect("remove the marks");
        let folder = if in_its_place { f.marks() } else { f.marks().with_file_name("marks.new") };
        std::fs::create_dir_all(folder.join("kept")).expect("a folder");
        if !in_its_place {
            std::fs::write(f.marks(), [0u8; 8]).expect("write a short file");
        }
        let server = open_server(f.path()).unwrap_or_else(|e| panic!("{case}: the server opens: {e}"));
        assert!(!f.marks().is_file(), "{case}: a file the server could not make whole is there");
        let before = server.locks_taken();
        assert_eq!(quiet(server.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "{case}: a read");
        assert!(server.locks_taken() > before, "{case}: the read took no lock");
        assert_eq!(save(server.as_ref(), rows.as_ref(), 2, 2), Ok(()), "{case}: a save");
        assert_eq!(quiet(server.as_ref(), rows.as_ref()), Ok(Some((2, 2))), "{case}: a read after it");
    }
}

#[test]
fn a_missing_or_short_marks_file_leaves_reads_to_the_lock() {
    for (name, left) in [("missing", None), ("empty", Some(0)), ("cut in the middle of the count", Some(3))] {
        let f = Files::new();
        let rows = InMemory::at(1);
        match left {
            None => {
                let _ = std::fs::remove_file(f.marks());
            }
            Some(extra) => {
                let to = if extra == 0 { 0 } else { f.reader.stripe_of(KEY) * 8 + extra };
                std::fs::write(f.marks(), vec![0u8; to]).expect("cut the file");
            }
        }
        for reader in [f.reader.clone(), open_worker(f.path())] {
            let before = reader.locks_taken();
            assert_eq!(quiet(reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "{name}: a read");
            assert!(reader.locks_taken() > before, "{name}: the read took no lock");
        }
        let writer: Arc<dyn Coordinator> = f.writer.clone();
        // The read holds the lock, so the save waits for it.
        let (got, _) = read_across(f.reader.as_ref(), &writer, &rows, BRIEF, |c, r| save(c, r, 2, 2));
        assert!(got == Ok(Some((1, 1))) || got == Ok(Some((2, 2))), "{name}: one save's pair: {got:?}");
        assert_eq!(save(open_worker(f.path()).as_ref(), rows.as_ref(), 3, 3), Ok(()), "{name}: a save");
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((3, 3))), "{name}: a read after it");
    }
}

#[test]
fn a_save_that_cannot_move_its_mark_removes_the_file_and_goes_on() {
    let f = Files::new();
    let rows = InMemory::at(1);
    let mut wrong = Vec::new();
    if !f.marks().exists() {
        wrong.push("setup: the server made no marks file".to_string());
    }
    assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "the reader has looked at the file before");
    f.writer.fail_mark_writes();
    let writer: Arc<dyn Coordinator> = f.writer.clone();
    let (got, meanwhile) = read_across(f.reader.as_ref(), &writer, &rows, INSIDE, |c, r| save(c, r, 2, 2));
    if !meanwhile {
        wrong.push("the save waited for the read".to_string());
    }
    if got != Ok(Some((2, 2))) {
        wrong.push(format!("the read that began before the save: {got:?}"));
    }
    // A writer whose mark writes work, and a new worker, do not bring the file back.
    let worker = open_worker(f.path());
    assert_eq!(save(worker.as_ref(), rows.as_ref(), 3, 3), Ok(()), "a later save");
    if f.marks().exists() {
        wrong.push("the marks file is there after the save".to_string());
    }
    let before = f.reader.locks_taken();
    assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((3, 3))), "a later read");
    if f.reader.locks_taken() == before {
        wrong.push("a later read took no lock".to_string());
    }
    open_server(f.path()).expect("the next server start");
    if !f.marks().exists() {
        wrong.push("the next server start made no marks file".to_string());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

type Keys = fn(&dyn Coordinator) -> Vec<String>;
type Hinder = fn(&Files);

/// What a save locks, and what keeps it from moving all its marks.
const UNMARKED: [(&str, Keys, Hinder); 4] = [
    ("its only mark", |_| vec![KEY.to_string()], |f| f.writer.fail_mark_writes()),
    ("the second of two marks", |c| vec![key_below(c), KEY.to_string()], |f| f.writer.fail_mark_writes_after(1)),
    (
        "the second mark, of another object",
        |c| vec![KEY.to_string(), key_above(c)],
        |f| f.writer.fail_mark_writes_after(1),
    ),
    (
        "a file that does not open",
        |_| vec![KEY.to_string()],
        |f| {
            // A link to itself.
            std::fs::remove_file(f.marks()).expect("remove the marks");
            symlink(f.marks(), f.marks()).expect("a link in its place");
        },
    ),
];

/// Readers that trust a count must lose it before the first put, not after the save.
#[test]
fn a_save_without_all_its_marks_has_removed_the_file_when_its_body_starts() {
    let mut wrong = Vec::new();
    for (case, keys, hinder) in UNMARKED {
        let (f, rows) = (Files::new(), InMemory::at(1));
        assert!(f.marks().exists(), "{case}: setup: the server made no marks file");
        hinder(&f);
        let keys = keys(f.writer.as_ref());
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let mut inside = None;
        let saved = f.writer.with_locks(&keys, &mut || {
            let there = f.marks().symlink_metadata().is_ok();
            rows.put_row(2);
            inside = Some((there, read(f.reader.as_ref(), BRIEF, rows.as_ref(), |_| ())));
            rows.put_record(2);
            Ok(())
        });
        if let Err(e) = saved {
            wrong.push(format!("{case}: the save: {e:?}"));
        }
        if inside != Some((false, Ok(None))) {
            wrong.push(format!("{case}: whether the file is there in the body, and a read there: {inside:?}"));
        }
        let (now, got) = ((rows.row(), rows.record()), quiet(f.reader.as_ref(), rows.as_ref()));
        if got != Ok(Some(now)) {
            wrong.push(format!("{case}: a read after the save: {got:?}, not {now:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_save_that_can_neither_move_its_mark_nor_remove_the_file_is_refused() {
    let f = Files::new();
    let rows = InMemory::at(1);
    f.writer.fail_mark_writes();
    f.writer.fail_mark_removal();
    let refused = save(f.writer.as_ref(), rows.as_ref(), 2, 2);
    assert!(
        matches!(&refused, Err(e) if e.contains("cross-process write lock")),
        "the save is refused as one whose lock fails: {refused:?}"
    );
    assert_eq!((rows.row(), rows.record()), (1, 1), "the body of the refused save did not run");
    assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "a read after it");
    assert_eq!(save(f.reader.as_ref(), rows.as_ref(), 3, 3), Ok(()), "the refused save let its lock go");
}

/// The rows are stored by then, so the save succeeded. Its count may stay as during a save, which sends reads to the
/// lock.
#[test]
fn a_save_that_cannot_move_its_mark_back_has_still_saved() {
    let mut wrong = Vec::new();
    for removable in [true, false] {
        let f = Files::new();
        let rows = InMemory::at(1);
        if !f.marks().exists() {
            wrong.push(format!("removable={removable}: setup: the server made no marks file"));
        }
        let saved = f.writer.with_locks(&[KEY], &mut || {
            f.writer.fail_mark_writes();
            if !removable {
                f.writer.fail_mark_removal();
            }
            rows.put_row(2);
            rows.put_record(2);
            Ok(())
        });
        if let Err(e) = saved {
            wrong.push(format!("removable={removable}: the save: {e:?}"));
        }
        if f.marks().exists() == removable {
            wrong.push(format!("removable={removable}: the marks file afterwards"));
        }
        let before = f.reader.locks_taken();
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((2, 2))), "removable={removable}: a read");
        if f.reader.locks_taken() == before {
            wrong.push(format!("removable={removable}: the read took no lock"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Two saves can find their counts unwritable at once. The second one finds no file to remove, which is as good.
#[test]
fn a_save_whose_marks_file_another_save_removes_first_goes_on() {
    let f = Files::new();
    let rows = InMemory::at(1);
    assert!(f.marks().exists(), "setup: the server made no marks file");
    f.writer.fail_mark_writes();
    f.writer.remove_marks_second();
    assert_eq!(save(f.writer.as_ref(), rows.as_ref(), 2, 2), Ok(()), "the save");
    assert!(!f.marks().exists(), "the marks file is still there");
    assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((2, 2))), "a read after it");
}

/// A file made in the place of a removed one would hold no count of the saves under way.
#[test]
fn making_a_count_even_never_makes_the_marks_file() {
    let f = Files::new();
    let rows = InMemory::at(1);
    assert!(f.marks().exists(), "setup: the server made no marks file");
    let saved = f.writer.with_locks(&[KEY], &mut || {
        std::fs::remove_file(f.marks()).expect("remove the marks file");
        rows.put_row(2);
        rows.put_record(2);
        Ok(())
    });
    assert!(saved.is_ok(), "the save: {saved:?}");
    assert!(!f.marks().exists(), "the save made the file again");

    // The first read after a new file makes its count even too.
    let f = Files::fresh();
    let mut removed = false;
    let got = read(f.reader.as_ref(), STEP, rows.as_ref(), |_| removed |= std::fs::remove_file(f.marks()).is_ok());
    assert_eq!(got, Ok(Some((2, 2))), "the read");
    assert!(removed, "setup: the server made no marks file");
    assert!(!f.marks().exists(), "the read made the file again");
}

// ---- two processes ---------------------------------------------------------------------------------

const CHILD_ROLE: &str = "RESTACT_LOCK_MARK_TEST_ROLE";
const CHILD_DIR: &str = "RESTACT_LOCK_MARK_TEST_DIR";
const CHILD_KEY: &str = "RESTACT_LOCK_MARK_TEST_KEY";

/// This test binary as a second process that plays `role` in [`child_process_entrypoint`].
fn spawn_child(role: &str, dir: &Path, key: &str) -> KillOnDrop {
    crate::tests::test_support::host_command(std::env::current_exe().expect("this binary"))
        .args(["--exact", "tests::lock_mark_tests::child_process_entrypoint", "--nocapture", "--test-threads=1"])
        .env(CHILD_ROLE, role)
        .env(CHILD_DIR, dir)
        .env(CHILD_KEY, key)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn_owned()
        .expect("start the second process")
}

fn say(dir: &Path, what: &str) {
    std::fs::write(dir.join(what), b"1").expect("write a signal file");
}

fn said(dir: &Path, what: &str, limit: Duration) -> bool {
    within(limit, || dir.join(what).exists())
}

/// Waits for the process to end by itself, and checks that it ended well.
fn ended_well(child: &mut KillOnDrop) {
    let end = Instant::now() + STEP;
    let status = loop {
        if let Some(status) = child.try_wait().expect("ask for the exit") {
            break status;
        }
        assert!(Instant::now() < end, "the second process did not end");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(status.success(), "the second process failed: {status:?}");
}

/// The second process of the tests below. Without a role it does nothing.
#[test]
fn child_process_entrypoint() {
    let Ok(role) = std::env::var(CHILD_ROLE) else { return };
    let dir = PathBuf::from(std::env::var(CHILD_DIR).expect("the directory"));
    let key = std::env::var(CHILD_KEY).expect("the key");
    let (c, rows) = (open_worker(&dir), InFiles(dir.clone()));
    match role.as_str() {
        // A save that stops between its two rows until it is told to go on.
        "half" => {
            let saved = c.with_locks(&[&key], &mut || {
                rows.put_row(2);
                say(&dir, "inside");
                assert!(said(&dir, "go", 2 * STEP), "never told to go on");
                rows.put_record(2);
                Ok(())
            });
            assert!(saved.is_ok(), "the save: {saved:?}");
        }
        // A save that cannot move its mark. Of another key it leaves the two rows alone.
        "unmarked" => {
            c.fail_mark_writes();
            assert!(said(&dir, "go", 2 * STEP), "never told to save");
            let saved = c.with_locks(&[&key], &mut || {
                if key == KEY {
                    rows.put_row(2);
                    rows.put_record(2);
                }
                Ok(())
            });
            assert!(saved.is_ok(), "the save: {saved:?}");
            say(&dir, "done");
        }
        // Row 1 is saved with record 2, and row 2 with record 1, each pair in the order its save writes them.
        "alternate" => {
            let end = Instant::now() + 2 * STEP;
            while !dir.join("stop").exists() {
                assert!(Instant::now() < end, "never told to stop");
                for closing in [true, false] {
                    let saved = c.with_locks(&[&key], &mut || {
                        if closing {
                            rows.put_row(1);
                            rows.put_record(2);
                        } else {
                            rows.put_record(1);
                            rows.put_row(2);
                        }
                        Ok(())
                    });
                    assert!(saved.is_ok(), "a save: {saved:?}");
                    // Leaves room for reads that meet no save.
                    std::thread::sleep(Duration::from_micros(500));
                }
            }
        }
        other => panic!("unknown role {other}"),
    }
}

/// A read that finds the count odd evens it. A save that comes before any read starts from the odd count.
#[test]
fn a_save_whose_process_is_killed_holds_no_reader_and_the_next_save_evens_the_count() {
    let mut wrong = Vec::new();
    for read_first in [true, false] {
        let case = if read_first { "a read comes first" } else { "a save comes first" };
        let f = Files::new();
        let rows = InFiles::at(f.path(), 1, 1);
        let mut child = spawn_child("half", f.path(), KEY);
        assert!(said(f.path(), "inside", STEP), "the second process never got the lock");
        let during = mark(f.path(), &f.reader);
        if during.is_none_or(|m| m % 2 == 0) {
            wrong.push(format!("{case}: the count during the save is {during:?}, not odd"));
        }
        assert_eq!(read(f.reader.as_ref(), BRIEF, rows.as_ref(), |_| ()), Ok(None), "a read during the save gives up");
        child.kill().expect("kill the second process");
        child.wait().expect("the second process is gone");
        if read_first {
            assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((2, 1))), "a read has what the process left");
        }

        let (mut next, mut held) = (None, false);
        let saved = f.writer.with_locks(&[KEY], &mut || {
            next = mark(f.path(), &f.writer);
            rows.put_row(3);
            held = read(f.reader.as_ref(), BRIEF, rows.as_ref(), |_| ()) == Ok(None);
            rows.put_record(3);
            Ok(())
        });
        assert!(saved.is_ok(), "the next save: {saved:?}");
        if next.is_none_or(|m| m % 2 == 0) {
            wrong.push(format!("{case}: the count during the next save is {next:?}, not odd"));
        }
        if !held {
            wrong.push(format!("{case}: a read ended inside the next save"));
        }
        let after = mark(f.path(), &f.reader);
        if after.is_none_or(|m| m % 2 == 1) || after <= during {
            wrong.push(format!(
                "{case}: the count after the next save is {after:?}, not even and higher than {during:?}"
            ));
        }
        let before = f.reader.locks_taken();
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((3, 3))), "a read after the next save");
        if f.reader.locks_taken() != before {
            wrong.push(format!("{case}: a read after the next save took a lock"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_read_takes_both_rows_from_one_save_while_another_process_saves() {
    let f = Files::new();
    let rows = InFiles::at(f.path(), 2, 1);
    let mut child = spawn_child("alternate", f.path(), KEY);
    let (began, mut seen) = (Instant::now(), BTreeSet::new());
    while began.elapsed() < Duration::from_secs(3) || seen.len() < 2 {
        assert!(began.elapsed() < STEP, "only {seen:?} was read: the second process does not save");
        let got = read(f.reader.as_ref(), STEP, rows.as_ref(), |_| {
            // Makes it likely that a save falls between the two rows.
            std::thread::sleep(Duration::from_micros(50));
        });
        match got {
            Ok(Some(pair)) => {
                assert!([(1, 2), (2, 1)].contains(&pair), "a row and a record of two saves: {pair:?}");
                seen.insert(pair);
            }
            other => panic!("a read did not answer: {other:?}"),
        }
    }
    say(f.path(), "stop");
    ended_well(&mut child);
}

/// The save has no count to move, and the file that the server then makes does not know of it.
#[test]
fn a_marks_file_made_during_a_save_holds_the_reader_until_that_save_ends() {
    let f = Files::fresh();
    let rows = InFiles::at(f.path(), 1, 1);
    let _ = std::fs::remove_file(f.marks());
    let mut child = spawn_child("half", f.path(), KEY);
    assert!(said(f.path(), "inside", STEP), "the second process never got the lock");
    assert!(!f.marks().exists(), "setup: the save has no marks file");
    let server = open_server(f.path()).expect("the server opens beside the save");
    assert!(std::fs::read(f.marks()).ok() == Some(new_counts()), "the server makes the file with the count 1");

    assert_eq!(read(server.as_ref(), BRIEF, rows.as_ref(), |_| ()), Ok(None), "a read during the save gives up");
    let (c, r) = (server.clone(), rows.clone());
    let reading = start(move || quiet(c.as_ref(), r.as_ref()));
    let early = reading.recv_timeout(BRIEF);
    assert_eq!(early, Err(RecvTimeoutError::Timeout), "a read ended during the save");
    say(f.path(), "go");
    ended_well(&mut child);
    assert_eq!(finished(&reading, "the read"), Ok(Some((2, 2))), "the read has the pair of the save");
    let before = server.locks_taken();
    assert_eq!(quiet(server.as_ref(), rows.as_ref()), Ok(Some((2, 2))), "a second read");
    assert_eq!(server.locks_taken(), before, "the second read took a lock");
}

/// The count is asked by the file's name: a file that is gone at the second look counts as a changed count.
#[test]
fn a_marks_file_removed_during_a_read_sends_the_read_to_the_lock() {
    let mut wrong = Vec::new();
    for same in [true, false] {
        let f = Files::new();
        let rows = InFiles::at(f.path(), 1, 1);
        let key = if same { KEY.to_string() } else { other_key(f.reader.as_ref()) };
        let case = if same { "a save of the object" } else { "a save of another object" };
        if !f.marks().exists() {
            wrong.push(format!("{case}: setup: the server made no marks file"));
        }
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "{case}: an earlier read");
        let mut child = spawn_child("unmarked", f.path(), &key);
        let before = f.reader.locks_taken();
        let mut meanwhile = false;
        let got = read(f.reader.as_ref(), STEP, rows.as_ref(), |run| {
            if run == 1 {
                say(f.path(), "go");
                // The second process may still be starting.
                meanwhile = said(f.path(), "done", STEP / 3);
            }
        });
        ended_well(&mut child);
        if !meanwhile {
            wrong.push(format!("{case}: the save waited for the read"));
        }
        if f.marks().exists() {
            wrong.push(format!("{case}: the marks file is still there"));
        }
        if f.reader.locks_taken() == before {
            wrong.push(format!("{case}: the read took no lock"));
        }
        let want = if same { (2, 2) } else { (1, 1) };
        if got != Ok(Some(want)) {
            wrong.push(format!("{case}: {got:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The second process is between its two rows with its mark moved when a save of another object removes the file.
#[test]
fn a_marks_file_removed_beside_a_save_still_holds_the_reader_until_that_save_ends() {
    let mut wrong = Vec::new();
    for same_read in [false, true] {
        let f = Files::new();
        let rows = InFiles::at(f.path(), 1, 1);
        let case = if same_read { "looked in the same read" } else { "looked in an earlier read" };
        if !f.marks().exists() {
            wrong.push(format!("{case}: setup: the server made no marks file"));
        }
        assert_eq!(quiet(f.reader.as_ref(), rows.as_ref()), Ok(Some((1, 1))), "{case}: an earlier read");

        let (dir, writer, other) = (f.path().to_path_buf(), f.writer.clone(), other_key(f.writer.as_ref()));
        // Starts the save of the second process and, once that is inside, removes the file from this one.
        let beside = move || {
            let child = spawn_child("half", &dir, KEY);
            let inside = said(&dir, "inside", STEP / 3);
            writer.fail_mark_writes();
            let saved = writer.with_locks(&[&other], &mut || Ok(()));
            assert!(saved.is_ok(), "the save of the other object: {saved:?}");
            (child, inside)
        };
        let (reader, r) = (f.reader.clone(), rows.clone());
        let (made_tx, made) = channel();
        let reading = if same_read {
            let mut beside = Some(beside);
            start(move || {
                read(reader.as_ref(), 2 * STEP, r.as_ref(), |_| {
                    if let Some(beside) = beside.take() {
                        let _ = made_tx.send(beside());
                    }
                })
            })
        } else {
            let _ = made_tx.send(beside());
            start(move || quiet(reader.as_ref(), r.as_ref()))
        };
        let (mut child, inside) = finished(&made, "the two saves");
        if !inside {
            wrong.push(format!("{case}: the save waited for the read"));
        }
        if f.marks().exists() {
            wrong.push(format!("{case}: the marks file is still there"));
        }
        let early = reading.recv_timeout(BRIEF);
        if let Ok(got) = &early {
            wrong.push(format!("{case}: a read ended during the save, with {got:?}"));
        }
        say(f.path(), "go");
        ended_well(&mut child);
        let got = early.unwrap_or_else(|_| finished(&reading, "the read"));
        if got != Ok(Some((2, 2))) {
            wrong.push(format!("{case}: {got:?}, not the pair of the save"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
