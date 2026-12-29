//! A refused write searches after its locks are released: with the ancestor guard's search parked, a second write
//! finishes, and the refusal is still the one an empty path gets.
//!
//! The search is parked in the store, so nothing sleeps to force an interleaving, and every wait has a backstop.
//! The set-at-if and set-bytes-at cells need the obj-probe artifact.
//!
//! Every store: cargo test -p restactd --lib refused_write_lock
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::ancestry_guard::AncestryGuard;
use crate::app_state::AppState;
use crate::coordinator::{Coordinator, FileLockCoordinator, InProcessCoordinator};
use crate::store::{Attrs, BlobRead, FsStore, Store};
use crate::tests::anchor_create_race_tests::{Cfg, Chan, Ev, Fx, Out};
use crate::tests::grants_tests::{Scratch, SECRET};
use crate::tests::hidden_size_cap_tests::{capped_with, Capped};
use crate::tests::path_depth_tests::{have_probe, name, report, scratch};
use crate::tests::secrets_rig::planted;
use crate::wasm_exec::secret_records::record_key;

/// The backstop of a step that must happen.
const STEP: Duration = Duration::from_secs(30);
/// How long the other write may take while the search is parked, under the park's own backstop.
const WHILE_PARKED: Duration = Duration::from_secs(5);
/// How long a write that must wait is watched.
const STILL_WAITING: Duration = Duration::from_secs(1);

const GUARDED: Cfg = Cfg { atomic: false, inherit: true, governed: false, guard: AncestryGuard::Objects };
const POLICY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const OPENED: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Channel {
    Put,
    BinPut,
    SetAt,
    SetAtIf,
    SetBytesAt,
    Secret,
}

const EVERY_CHANNEL: [Channel; 6] =
    [Channel::Put, Channel::BinPut, Channel::SetAt, Channel::SetAtIf, Channel::SetBytesAt, Channel::Secret];

impl Channel {
    /// Where the channel writes `path`.
    fn uri(self, path: &str) -> String {
        if self == Channel::Secret {
            format!("/secrets/{path}")
        } else {
            format!("/act/{path}")
        }
    }

    /// The store key of the channel's `path`, which is also its lock.
    fn key(self, path: &str) -> String {
        if self == Channel::Secret {
            record_key(path)
        } else {
            path.to_string()
        }
    }

    /// A change of a stored `path` that names no value, so that every value in the backend is the refused write's.
    fn change(self) -> Value {
        if self == Channel::Secret {
            json!({ "connectors": ["w"] })
        } else {
            json!({ "k": "w" })
        }
    }

    fn stored_row(self, fx: &Fx) -> Attrs {
        if self == Channel::Secret {
            planted(&fx.owner(), &[])
        } else {
            stored_row(fx)
        }
    }
}

/// One node: the fixture and its HTTP edge.
#[derive(Clone)]
struct Side {
    fx: Arc<Fx>,
    st: Arc<AppState>,
}

impl Side {
    fn on(store: Arc<dyn Store>, coord: Arc<dyn Coordinator>, root: &str, chan: Arc<Chan>, seed: bool) -> Side {
        let fx = Fx::on(store, coord, GUARDED, root.to_string(), chan, seed);
        let st = crate::tests::http_tests::mk_state(fx.exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        let dynstore: Arc<dyn Store> = fx.fault.clone();
        st.store = dynstore;
        st.policy_inheritance = true;
        st.secrets_backend = Some(fx.vault.clone());
        Side { fx, st: Arc::new(st) }
    }

    fn http(&self, method: &str, uri: &str, who: &str, ctype: &str, body: Vec<u8>) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {who}"));
        if !body.is_empty() {
            req = req.header(header::CONTENT_TYPE, ctype);
        }
        let req = req.body(Body::from(body)).expect("request");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        rt.block_on(async {
            let resp = crate::grants::test_router(&self.st).oneshot(req).await.expect("response");
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            (status, String::from_utf8_lossy(&bytes).to_string())
        })
    }

    /// The channel's write of `path` by the caller who may not read it, `path` written `{p}` in the answer.
    fn refused_write(&self, channel: Channel, path: &str, bytes: &str) -> Out {
        let drv = format!("/act/{}", self.fx.p("drv"));
        let json_type = "application/json";
        let (method, uri, ctype, body) = match channel {
            Channel::Put => ("PUT", channel.uri(path), json_type, json!({ "k": "v" }).to_string()),
            Channel::BinPut => ("PUT", channel.uri(path), "application/octet-stream", bytes.to_string()),
            Channel::SetAt => ("POST", format!("{drv}:run"), "text/plain", format!("setat {path} k v")),
            Channel::SetAtIf => ("POST", format!("{drv}:bin"), "text/plain", format!("cas {path} k \"v\" -")),
            Channel::SetBytesAt => {
                ("POST", format!("{drv}:bin"), "text/plain", format!("setbytesat {path} text/plain {bytes}"))
            }
            Channel::Secret => ("PUT", channel.uri(path), json_type, json!({ "value": bytes }).to_string()),
        };
        let (status, body) = self.http(method, &uri, &self.fx.bob, ctype, body.into_bytes());
        // A native verb reports a refused `set-at` in its own answer.
        let line = body.lines().find_map(|l| l.strip_prefix("ERR:")).filter(|_| status.is_success());
        let out = match line {
            Some(e) => {
                let (code, detail) = e.split_once(':').unwrap_or((e, ""));
                Out::Refused { code: code.into(), detail: detail.into() }
            }
            None => self.fx.answer((status, body)),
        };
        match out {
            Out::Refused { code, detail } => Out::Refused { code, detail: detail.replace(path, "{p}") },
            stored => stored,
        }
    }

    fn second_puts(&self, channel: Channel, path: &str, body: Value) -> Out {
        let uri = channel.uri(path);
        let answer = self.http("PUT", &uri, &self.fx.alice, "application/json", body.to_string().into_bytes());
        self.fx.answer(answer)
    }

    fn second_deletes(&self, channel: Channel, path: &str) -> Out {
        self.fx.answer(self.http("DELETE", &channel.uri(path), &self.fx.alice, "", Vec::new()))
    }

    fn row(&self, path: &str) -> Attrs {
        self.st.store.get_attrs(path).expect("get_attrs")
    }

    fn events(&self, path: &str) -> usize {
        self.fx.exec.event_bus().subscribe(path, 0).0.len()
    }

    fn secret_puts(&self) -> usize {
        self.fx.vault.calls("put")
    }

    /// The `set-at-if` and `set-bytes-at` probe at `<root>/{id}:bin`.
    fn deploy_probe(&self, wasm: &[u8]) {
        let q = format!("verb={}/{{id}}:bin&kind=action&exec=public&wall_ms=60000&object=allow", self.fx.root);
        let (status, body) =
            self.http("POST", &format!("/act/modules?{q}"), &self.fx.alice, "application/wasm", wasm.to_vec());
        assert_eq!(status, StatusCode::CREATED, "deploy obj-probe: {body}");
    }
}

/// The node the refused write reaches and the node of the second write; one and the same unless the two hold
/// their own file locks over one directory.
struct Rig {
    backend: &'static str,
    writer: Side,
    second: Side,
    channels: Vec<Channel>,
    _scratch: Option<Scratch>,
    _capped: Option<Capped>,
    _dir: Option<tempfile::TempDir>,
}

fn channels(wasm: Option<&[u8]>) -> Vec<Channel> {
    let guest = |c: &Channel| matches!(c, Channel::SetAtIf | Channel::SetBytesAt);
    EVERY_CHANNEL.into_iter().filter(|c| wasm.is_some() || !guest(c)).collect()
}

fn rigs() -> Vec<Rig> {
    let wasm = have_probe();
    capped_with(None, None)
        .into_iter()
        .map(|c| {
            let root = name("rw");
            let guard = scratch(&c.b, &root);
            let coord = Arc::new(InProcessCoordinator::new(c.store.clone()).expect("coordinator"));
            let side = Side::on(c.store.clone(), coord, &root, Chan::new(), true);
            if let Some(w) = &wasm {
                side.deploy_probe(w);
            }
            Rig {
                backend: c.b.name,
                writer: side.clone(),
                second: side,
                channels: channels(wasm.as_deref()),
                _scratch: Some(guard),
                _capped: Some(c),
                _dir: None,
            }
        })
        .collect()
}

/// A worker's refused write and the server's second write, each through its own file locks.
fn file_lock_rig() -> Rig {
    let wasm = have_probe();
    let dir = tempfile::tempdir().expect("tempdir");
    let open = || Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("open FsStore"));
    let (server, worker) = (open(), open());
    let server_locks = Arc::new(FileLockCoordinator::open_server(dir.path(), server.clone()).expect("server locks"));
    let worker_locks = Arc::new(FileLockCoordinator::open_worker(dir.path(), worker.clone()).expect("worker locks"));
    let (root, chan) = (name("rw"), Chan::new());
    let writer = Side::on(worker, worker_locks, &root, chan.clone(), true);
    let second = Side::on(server, server_locks, &root, chan, false);
    if let Some(w) = &wasm {
        writer.deploy_probe(w);
    }
    Rig {
        backend: "file locks",
        writer,
        second,
        channels: channels(wasm.as_deref()),
        _scratch: None,
        _capped: None,
        _dir: Some(dir),
    }
}

static CELL: AtomicUsize = AtomicUsize::new(1000);

impl Rig {
    /// A path with a stored row below it, so the guard refuses the caller's creation.
    fn path(&self) -> String {
        let n = CELL.fetch_add(1, Ordering::SeqCst);
        let path = self.writer.fx.p(&format!("c{n}"));
        let below = Attrs::from([("$owner".to_string(), Value::from(self.writer.fx.owner()))]);
        self.writer.st.store.put_attrs(&format!("{path}/below"), &below).expect("seed below");
        path
    }

    /// Stores the channel's row at `path`.
    fn store(&self, channel: Channel, path: &str) {
        let row = channel.stored_row(&self.writer.fx);
        self.writer.st.store.put_attrs(&channel.key(path), &row).expect("seed the row");
    }

    /// The refusal of the channel's write where nothing is stored.
    fn at_an_empty_path(&self, channel: Channel, what: &str) -> Out {
        let path = self.path();
        let free = self.writer.refused_write(channel, &path, &name("bytes"));
        assert_eq!(free.code(), "ancestor-claim", "{what}: at an empty path: {free:?}");
        free
    }
}

fn stored_row(fx: &Fx) -> Attrs {
    Attrs::from([
        ("h".to_string(), Value::from("v")),
        ("$owner".to_string(), Value::from(fx.owner())),
        ("$policy".to_string(), Value::from(POLICY)),
    ])
}

fn start<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx
}

fn finished<T>(rx: &Receiver<T>, what: &str) -> T {
    rx.recv_timeout(STEP).unwrap_or_else(|e| panic!("{what}: did not finish: {e}"))
}

// ---- a refused write -------------------------------------------------------------------------------

/// What the second writer does while the refused write's search is parked.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    Writes,
    Deletes,
    DeletesAndRecreates,
    Opens,
}

fn second_acts(second: &Side, channel: Channel, meanwhile: Meanwhile, path: &str) -> Vec<Out> {
    match meanwhile {
        Meanwhile::Writes => vec![second.second_puts(channel, path, channel.change())],
        Meanwhile::Deletes => vec![second.second_deletes(channel, path)],
        Meanwhile::DeletesAndRecreates => {
            vec![second.second_deletes(channel, path), second.second_puts(channel, path, channel.change())]
        }
        Meanwhile::Opens => {
            let policy: Value = serde_json::from_str(OPENED).expect("a policy");
            vec![second.second_puts(channel, path, json!({ "$policy": policy }))]
        }
    }
}

/// Parks the refused write's search, runs the second write, and checks that it finished, that the refusal is the
/// empty path's and that the refused write left nothing behind.
fn second_write_finishes(rig: &Rig, channel: Channel, meanwhile: Meanwhile, failures: &mut Vec<String>) {
    let what = format!("[{}] {channel:?} {meanwhile:?}", rig.backend);
    let free = rig.at_an_empty_path(channel, &what);
    let path = rig.path();
    rig.store(channel, &path);
    let row = channel.key(&path);
    let bytes = name("bytes");
    let secret_puts = rig.writer.secret_puts();

    let park = rig.writer.fx.fault.park_next_probe();
    let (writer, p, b) = (rig.writer.clone(), path.clone(), bytes.clone());
    let refused = start(move || writer.refused_write(channel, &p, &b));
    if !park.wait_reached(STEP) {
        park.release();
        failures.push(format!("{what}: the refused write never searched: {:?}", finished(&refused, &what)));
        return;
    }
    let (second, p) = (rig.second.clone(), path.clone());
    let acting = start(move || second_acts(&second, channel, meanwhile, &p));
    let done = acting.recv_timeout(WHILE_PARKED);
    let left = (rig.writer.row(&row), rig.writer.events(&path));
    park.release();
    let got = finished(&refused, &what);

    match done {
        Ok(outs) => {
            if outs.iter().any(|o| *o != Out::Stored) {
                failures.push(format!("{what}: the second write was answered {outs:?}"));
            }
            let now = (rig.writer.row(&row), rig.writer.events(&path));
            if now != left {
                failures.push(format!(
                    "{what}: after the refusal the row is as the second write left it: {}, events {} then {}",
                    now.0 == left.0,
                    left.1,
                    now.1
                ));
            }
        }
        Err(RecvTimeoutError::Timeout) => {
            failures.push(format!("{what}: the second write did not finish while the search was parked"));
            finished(&acting, &what);
        }
        Err(RecvTimeoutError::Disconnected) => failures.push(format!("{what}: the second write's thread panicked")),
    }
    if got != free {
        failures.push(format!("{what}: refused {got:?}, at an empty path {free:?}"));
    }
    let sha = crate::store::sha256_hex(bytes.as_bytes());
    let blob = rig.writer.st.store.get_blob_bounded(&sha, 1 << 20).expect("get_blob");
    if !matches!(blob, BlobRead::Missing) || rig.writer.secret_puts() != secret_puts {
        failures.push(format!("{what}: a blob or a backend secret was stored"));
    }
}

fn each_cell(rigs: Vec<Rig>, meanwhile: &[Meanwhile]) {
    let mut failures = Vec::new();
    for rig in rigs {
        for &channel in &rig.channels {
            for &m in meanwhile {
                second_write_finishes(&rig, channel, m, &mut failures);
            }
        }
    }
    report(failures);
}

#[test]
fn a_refused_write_walks_with_no_lock_held() {
    each_cell(rigs(), &[Meanwhile::Writes]);
}

#[test]
fn a_refused_write_walks_with_no_file_lock_held() {
    each_cell(vec![file_lock_rig()], &[Meanwhile::Writes]);
}

#[test]
fn an_object_deleted_during_the_walk_is_still_refused() {
    each_cell(rigs(), &[Meanwhile::Deletes, Meanwhile::DeletesAndRecreates]);
}

#[test]
fn a_policy_opened_during_the_walk_is_still_refused() {
    each_cell(rigs(), &[Meanwhile::Opens]);
}

// ---- a creation ------------------------------------------------------------------------------------

/// The control: a write of an empty path, refused by the same search, holds its object until the search ends.
#[test]
fn a_creation_walks_under_its_own_lock() {
    let mut failures = Vec::new();
    for rig in rigs() {
        for &channel in &rig.channels {
            let what = format!("[{}] {channel:?}", rig.backend);
            let free = rig.at_an_empty_path(channel, &what);
            let path = rig.path();

            let park = rig.writer.fx.fault.park_next_probe();
            let (writer, p) = (rig.writer.clone(), path.clone());
            let creating = start(move || writer.refused_write(channel, &p, &name("bytes")));
            if !park.wait_reached(STEP) {
                park.release();
                failures.push(format!("{what}: never searched: {:?}", finished(&creating, &what)));
                continue;
            }
            rig.second.fx.chan.drain();
            let (second, p) = (rig.second.clone(), path.clone());
            let second = start(move || second.second_puts(channel, &p, channel.change()));
            let key = channel.key(&path);
            rig.second
                .fx
                .chan
                .until("the second writer's lock request", |e| matches!(e, Ev::Asked(keys) if keys.contains(&key)));
            let early = second.recv_timeout(STILL_WAITING);
            park.release();
            let got = finished(&creating, &what);
            match early {
                Err(RecvTimeoutError::Timeout) => {
                    let out = finished(&second, &what);
                    if out != Out::Stored {
                        failures.push(format!("{what}: the second writer was answered {out:?}"));
                    }
                }
                other => failures.push(format!("{what}: the second writer did not wait: {other:?}")),
            }
            if got != free {
                failures.push(format!("{what}: refused {got:?}, first {free:?}"));
            }
        }
    }
    report(failures);
}

/// The object appears between the two lock passes of a creation, so the second pass meets it.
#[test]
fn a_second_pass_that_meets_a_stored_object_answers_after_release() {
    let mut failures = Vec::new();
    for rig in rigs() {
        // A secret's write takes its record's lock alone, in one pass.
        for &channel in rig.channels.iter().filter(|c| **c != Channel::Secret) {
            let what = format!("[{}] {channel:?}", rig.backend);
            let free = rig.at_an_empty_path(channel, &what);
            let path = rig.path();
            let tap = &rig.writer.fx.tap;

            // Only the second pass names the missing root with the object.
            let stored = Arc::new(AtomicBool::new(false));
            let (fault, row, p, fired) =
                (rig.writer.fx.fault.clone(), stored_row(&rig.writer.fx), path.clone(), stored.clone());
            tap.between(
                &[&path, &rig.writer.fx.root],
                Box::new(move || {
                    fault.put_attrs(&p, &row).expect("store between the passes");
                    fired.store(true, Ordering::SeqCst);
                }),
            );
            tap.clear();
            let park = rig.writer.fx.fault.park_next_probe();
            let (writer, p) = (rig.writer.clone(), path.clone());
            let refused = start(move || writer.refused_write(channel, &p, &name("bytes")));
            if !park.wait_reached(STEP) {
                park.release();
                tap.forget_between();
                failures.push(format!("{what}: never searched: {:?}", finished(&refused, &what)));
                continue;
            }
            let asked = tap.asked();
            let held: Vec<&String> = asked.iter().flatten().filter(|k| tap.holds(k)).collect();
            if !stored.load(Ordering::SeqCst) || asked.len() < 2 {
                failures.push(format!("{what}: the search did not follow a second pass: {asked:?}"));
            }
            if !held.is_empty() {
                failures.push(format!("{what}: locks held during the search: {held:?}"));
            }
            park.release();
            let got = finished(&refused, &what);
            tap.forget_between();
            if got != free {
                failures.push(format!("{what}: refused {got:?}, at an empty path {free:?}"));
            }
            if rig.writer.row(&path) != stored_row(&rig.writer.fx) {
                failures.push(format!("{what}: the row stored between the passes changed"));
            }
        }
    }
    report(failures);
}
