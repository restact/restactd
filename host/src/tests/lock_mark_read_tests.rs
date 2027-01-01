//! A running verb reads an object's row and a `shared` value judged by it as one save left them, while saves go on beside
//! it.
//!
//! The object's policy names its reader in `editor`, so one save can change who reads and what is read. A case holds the
//! read between its two rows or the save between its two puts, so none depends on timing. A failure names no value.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::coordinator::FileLockCoordinator;
use crate::store::{FsStore, MemStore};
use crate::tests::lock_mark_tests::marks_file;
use crate::tests::running_read_rules_case_tests::{declare, route, At, OTHER};
use crate::tests::running_read_rules_moment_tests::{start, Call};
use crate::tests::running_read_rules_policy_tests::{put, STORED};
use crate::tests::running_read_rules_tests::{Cfg, Fx, MEMBER, NONE, VALUE};
use crate::wasm_exec::inherit_test_hooks::{self as hooks, Point};

/// The backstop of a step that must happen.
const STEP: Duration = Duration::from_secs(30);
/// How long a read stays between its two rows for a save made elsewhere.
const INSIDE: Duration = Duration::from_secs(10);
/// How long a read that has to wait is watched.
const BRIEF: Duration = Duration::from_millis(300);

/// An executor whose saves and reads meet at one coordinator.
struct Lane {
    name: &'static str,
    fx: Fx,
    files: Option<(tempfile::TempDir, Arc<FileLockCoordinator>)>,
}

async fn in_process(atomic: bool) -> Lane {
    let fx = Fx::new(Arc::new(MemStore::new()), Cfg { atomic, ..Cfg::default() }).await;
    Lane { name: "in-process", fx, files: None }
}

async fn file_locks(atomic: bool) -> Lane {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("open FsStore"));
    let locks = Arc::new(FileLockCoordinator::open_server(dir.path(), store.clone()).expect("server locks"));
    let shared = locks.clone();
    let fx = Fx::new_with(store, Cfg { atomic, ..Cfg::default() }, |exec| exec.set_coordinator(shared)).await;
    Lane { name: "file locks", fx, files: Some((dir, locks)) }
}

/// The object with this editor, who reads it beside alice, and the `shared` member with this value.
async fn seed(fx: &Fx, editor: &str, value: &str) {
    declare(fx, &route(fx, At::Pattern), "shared", false, &["public"], &["owner"]);
    put(fx, &fx.o(), object(editor)).await;
    // Where `begin_read` starts, stored before any lock is held.
    fx.put(&format!("{}away/home", fx.root), json!({"x":"1"})).await;
    assert!(save(fx, &[&format!("set {MEMBER} {value}")]), "setup: the shared value");
    let stored = fx.st.store.get_attrs(&shared_key(fx)).expect("read");
    assert!(stored.get(MEMBER).and_then(Value::as_str) == Some(value), "setup: the value is in the record");
}

fn object(editor: &str) -> Value {
    let policy = json!({"read":["owner","prop:editor"],"write":["owner"],"delete":["owner"]});
    json!({"x":"1","editor":editor,"$policy":policy})
}

fn shared_key(fx: &Fx) -> String {
    format!("@shared/{}/{{id}}", fx.root)
}

/// One call of alice's on the object, whose writes are one save.
fn save(fx: &Fx, ops: &[&str]) -> bool {
    fx.run("alice", "run", &ops.join("\n")).iter().all(|l| l == "ok")
}

/// Bob's read of the member from an object of another definition, whose call holds neither row.
fn begin_read(fx: &Fx) -> Call {
    let away = format!("{}away", fx.root);
    let home = format!("{away}/home");
    start(fx, &format!("{away}/{{id}}"), &home, "bob", &[format!("getat {} {MEMBER}", fx.o())])
}

fn only_answer(lane: &str, call: Call) -> String {
    let (ended, out) = call.end();
    assert!(ended.is_ok() && out.len() == 1, "[{lane}] the call answered once: {ended:?}");
    out.into_iter().next().expect("one answer")
}

/// Holds the next read of the object between its two rows until told, or for `INSIDE`.
struct Between {
    reached: Receiver<()>,
    done: Sender<()>,
    in_time: Arc<AtomicBool>,
}

impl Between {
    fn arm(fx: &Fx, name: &str) -> Self {
        let (reached_tx, reached) = channel();
        let (done, done_rx) = channel::<()>();
        let in_time = Arc::new(AtomicBool::new(false));
        let flag = in_time.clone();
        let hook = Box::new(move || {
            let _ = reached_tx.send(());
            flag.store(done_rx.recv_timeout(INSIDE).is_ok(), Ordering::SeqCst);
        });
        hooks::once_at(Point::BetweenRowAndShared, &fx.o(), name, hook);
        Self { reached, done, in_time }
    }

    /// Makes `change` while the read is held.
    async fn make(&self, lane: &Lane, change: Change) {
        assert!(self.reached.recv_timeout(STEP).is_ok(), "[{}] {change:?}: no read of the two rows", lane.name);
        change.make(&lane.fx).await;
        let _ = self.done.send(());
    }

    /// Whether the change ended while the read was held. Asked after the read.
    fn in_time(&self) -> bool {
        self.in_time.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Copy, Debug)]
enum Change {
    /// The reader goes and the value changes, two puts of one save.
    Close,
    /// The reader comes and the value changes, two puts of one save.
    Open,
    /// The reader goes, one put.
    CloseTheRow,
    /// As `Close`, with another object in the same batch.
    CloseInABatch,
    /// The object is deleted and stored again as it was, then the value changes.
    DeleteAndCreate,
}

const CHANGES: [Change; 5] =
    [Change::Close, Change::Open, Change::CloseTheRow, Change::CloseInABatch, Change::DeleteAndCreate];

impl Change {
    fn atomic(self) -> bool {
        matches!(self, Change::CloseInABatch)
    }

    /// The editor and the value before the change.
    fn before(self) -> (&'static str, &'static str) {
        match self {
            Change::Open => ("alice", STORED),
            _ => ("bob", VALUE),
        }
    }

    /// What bob reads after it.
    fn after(self) -> &'static str {
        match self {
            Change::Open | Change::DeleteAndCreate => OTHER,
            _ => NONE,
        }
    }

    async fn make(self, fx: &Fx) {
        let value = |v: &str| format!("set {MEMBER} {v}");
        let saved = match self {
            Change::Close => save(fx, &["set editor alice", &value(STORED)]),
            Change::Open => save(fx, &["set editor bob", &value(OTHER)]),
            Change::CloseTheRow => save(fx, &["set editor alice"]),
            Change::CloseInABatch => {
                let beside = format!("setat {} note n", fx.gate());
                save(fx, &["set editor alice", &value(STORED), &beside])
            }
            Change::DeleteAndCreate => {
                let (status, body) = fx.send("DELETE", &fx.o(), "application/json", "").await;
                assert_eq!(status, StatusCode::NO_CONTENT, "delete the object: {body}");
                put(fx, &fx.o(), object("bob")).await;
                save(fx, &[&value(OTHER)])
            }
        };
        assert!(saved, "{self:?}: the save");
    }
}

#[tokio::test]
async fn a_shared_read_with_a_save_between_its_two_rows_answers_from_that_save() {
    let mut wrong = Vec::new();
    for change in CHANGES {
        for lane in [in_process(change.atomic()).await, file_locks(change.atomic()).await] {
            let (editor, value) = change.before();
            seed(&lane.fx, editor, value).await;
            let between = Between::arm(&lane.fx, MEMBER);
            let call = begin_read(&lane.fx);
            between.make(&lane, change).await;
            let answer = only_answer(lane.name, call);
            if !between.in_time() {
                wrong.push(format!("[{}] {change:?}: the save waited for the read", lane.name));
            }
            if answer != change.after() {
                wrong.push(format!("[{}] {change:?}: the answer is not that of the save", lane.name));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A call loads both rows when it starts. With file locks it holds no lock a save waits for.
#[tokio::test]
async fn a_call_starts_with_two_rows_of_one_save() {
    let mut wrong = Vec::new();
    for change in [Change::Close, Change::Open] {
        let lane = file_locks(false).await;
        let (editor, value) = change.before();
        seed(&lane.fx, editor, value).await;
        let between = Between::arm(&lane.fx, "");
        let pattern = format!("{}/{{id}}", lane.fx.root);
        let call = start(&lane.fx, &pattern, &lane.fx.o(), "bob", &[format!("get {MEMBER}")]);
        between.make(&lane, change).await;
        let answer = only_answer(lane.name, call);
        if !between.in_time() {
            wrong.push(format!("{change:?}: the save waited for the load"));
        }
        if answer != change.after() {
            wrong.push(format!("{change:?}: the answer is not that of the save"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The row is stored and the value is not: a read that starts here waits for the rest of the save.
#[tokio::test]
async fn a_shared_read_waits_for_the_second_put_of_a_save() {
    for lane in [in_process(false).await, file_locks(false).await] {
        for change in [Change::Close, Change::Open] {
            let (fx, name) = (&lane.fx, lane.name);
            let (editor, value) = change.before();
            seed(fx, editor, value).await;
            let park = fx.fault.park_next_put_attrs(&shared_key(fx));
            let ops = match change {
                Change::Open => format!("set editor bob\nset {MEMBER} {OTHER}"),
                _ => format!("set editor alice\nset {MEMBER} {STORED}"),
            };
            let ops: Vec<String> = ops.lines().map(String::from).collect();
            let saving = start(fx, &format!("{}/{{id}}", fx.root), &fx.o(), "alice", &ops);
            assert!(park.wait_reached(STEP), "[{name}] {change:?}: the save never came to its second put");
            let row = fx.st.store.get_attrs(&fx.o()).expect("read");
            let now = if editor == "bob" { "alice" } else { "bob" };
            assert_eq!(row.get("editor"), Some(&json!(now)), "[{name}] {change:?}: the row is stored first");

            let call = begin_read(fx);
            std::thread::sleep(BRIEF);
            let early = call.is_finished();
            park.release();
            let (saved, _) = saving.end();
            assert_eq!(saved, Ok(()), "[{name}] {change:?}: the save");
            let answer = only_answer(name, call);
            assert!(!early, "[{name}] {change:?}: the read ended inside the save");
            assert!(answer == change.after(), "[{name}] {change:?}: the answer is not that of the save");
        }
    }
}

#[tokio::test]
async fn an_object_is_deleted_and_read_when_no_mark_can_be_written() {
    let lane = file_locks(false).await;
    let fx = &lane.fx;
    seed(fx, "bob", VALUE).await;
    let (dir, locks) = lane.files.as_ref().expect("file locks");
    let made = marks_file(dir.path()).exists();
    locks.fail_mark_writes();
    let (status, body) = fx.send("DELETE", &fx.o(), "application/json", "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "the delete: {body}");
    assert!(fx.st.store.get_attrs(&fx.o()).expect("read").is_empty(), "the object is gone");
    put(fx, &fx.o(), object("bob")).await;
    assert!(only_answer(lane.name, begin_read(fx)) == VALUE, "a read after it");
    assert!(made, "the server made no marks file, so no mark was refused");
    assert!(!marks_file(dir.path()).exists(), "the marks file is there after a refused mark");
}
