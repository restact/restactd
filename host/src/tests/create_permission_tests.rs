//! Who may create below a folder: the `create` member of a `$policy` with `inherit: true`.
//!
//! `ops` owns the folder, `mo` moderates, `mia` is a member, `rita` only reads, `sam` has no role and `""` is no
//! credential. Cases run in process and in worker processes over an `FsStore`. The verbs need `obj_probe.wasm`, and the
//! race cases the JavaScript runner: without them a test skips, or fails under `RESTACT_REQUIRE_DEMO=1` /
//! `RESTACT_REQUIRE_JS=1`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{Attrs, FsStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token_with, uniq, Backend, Scratch, SECRET};
use crate::tests::require_artifact::{missing, Artifact};
use crate::tests::secrets_rig::{planted, Vault};
use crate::wasm_exec::secret_records::record_key;
use crate::wasm_exec::WasmtimeExecutor;

const PROBE_WASM: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
pub(super) const JS_RUNNER: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// The callers of the creation table.
const CALLERS: [&str; 6] = ["ops", "mo", "mia", "rita", "sam", ""];

fn roles(who: &str) -> &'static [&'static str] {
    match who {
        "mo" => &["moderator"],
        "mia" | "max" | "ops+" => &["member"],
        "rita" => &["viewer"],
        _ => &[],
    }
}

/// The bearer of `who`. `ops+` is `ops` with the member role, which setup uses.
pub(super) fn bearer(who: &str) -> Option<String> {
    let sub = who.trim_end_matches('+');
    (!who.is_empty()).then(|| token_with(sub, json!({ "roles": roles(who), "scope": "identity:disclose" })))
}

#[derive(Debug)]
pub(super) struct Out {
    pub(super) status: StatusCode,
    etag: String,
    ctype: String,
    pub(super) text: String,
}

impl Out {
    pub(super) fn brief(&self) -> String {
        format!("{} {}", self.status.as_u16(), self.text.chars().take(200).collect::<String>())
    }
}

pub(super) async fn send(
    st: Arc<AppState>,
    method: &'static str,
    uri: String,
    who: String,
    ctype: &'static str,
    body: Vec<u8>,
) -> Out {
    send_as(st, method, uri, bearer(&who), &[], ctype, body).await
}

/// As [`send`], with the bearer itself and further request fields.
pub(super) async fn send_as(
    st: Arc<AppState>,
    method: &'static str,
    uri: String,
    token: Option<String>,
    fields: &[(&'static str, String)],
    ctype: &'static str,
    body: Vec<u8>,
) -> Out {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (name, value) in fields {
        b = b.header(*name, value);
    }
    if !ctype.is_empty() {
        b = b.header(header::CONTENT_TYPE, ctype);
    }
    let resp = crate::grants::test_router(&st).oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let h = |n: header::HeaderName| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let (etag, ctype) = (h(header::ETAG), h(header::CONTENT_TYPE));
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Out { status, etag, ctype, text: String::from_utf8_lossy(&bytes).into_owned() }
}

/// One way to write a value at a path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Site {
    Put,
    Patch,
    PutBinary,
    SetAt,
    SetAtIf,
    SetBytesAt,
    SetSubjectAt,
    BoundSet,
}

pub(super) const SITES: [Site; 8] = [
    Site::Put,
    Site::Patch,
    Site::PutBinary,
    Site::SetAt,
    Site::SetAtIf,
    Site::SetBytesAt,
    Site::SetSubjectAt,
    Site::BoundSet,
];

/// The members a folder's `$policy` hands down here: every role reads, `owner` and the moderator change.
pub(super) fn folder_policy(create: Option<&[&str]>) -> Value {
    let mut p = json!({
        "inherit": true,
        "read": ["owner", "role:member", "role:viewer", "role:moderator"],
        "write": ["owner", "role:moderator"],
        "delete": ["owner", "role:moderator"],
    });
    if let Some(create) = create {
        p["create"] = json!(create);
    }
    p
}

pub(super) const MEMBERS: Option<&[&str]> = Some(&["role:member"]);

pub(super) struct World {
    pub(super) name: String,
    pub(super) atomic: bool,
    pub(super) st: Arc<AppState>,
    pub(super) store: Arc<dyn Store>,
    /// The executor, where it runs in this process.
    exec: Option<Arc<WasmtimeExecutor>>,
    fault: Option<Arc<FaultStore>>,
    /// The workers' stderr.
    log: Option<PathBuf>,
    pub(super) tag: String,
    _scratch: Option<Scratch>,
    /// Holds the directory of a file store.
    _backend: Option<Backend>,
    _dir: Option<tempfile::TempDir>,
}

#[derive(Clone, Copy)]
pub(super) struct Cfg {
    pub(super) atomic: bool,
    pub(super) inherit: bool,
    /// Every store of `backends()`, where the memory store alone is not enough.
    pub(super) all_stores: bool,
    pub(super) js: bool,
}

pub(super) const PLAIN: Cfg = Cfg { atomic: false, inherit: true, all_stores: false, js: false };
pub(super) const ATOMIC: Cfg = Cfg { atomic: true, ..PLAIN };
pub(super) const STORES: Cfg = Cfg { all_stores: true, ..PLAIN };

pub(super) fn artifact(rel: &str, class: Artifact) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    if !path.exists() {
        missing(class, rel);
        return None;
    }
    Some(path)
}

fn worker_script(dir: &Path, host: &Path, log: &Path, cfg: Cfg) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let consistency = if cfg.atomic { "atomic-invocation" } else { "conditional" };
    let script = dir.join("worker.sh");
    let inherit = if cfg.inherit { "export RESTACT_POLICY_INHERITANCE=1\n" } else { "" };
    let body = format!(
        "#!/bin/sh\nexport RESTACT_CONSISTENCY={consistency}\nexport RESTACT_LOG=info\n{inherit}exec '{}' \"$@\" 2>>'{}'\n",
        host.display(),
        log.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn executor(store: &Arc<dyn Store>, cfg: Cfg, vault: Option<Arc<Vault>>) -> WasmtimeExecutor {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_policy_inheritance(cfg.inherit);
    exec.set_atomic_invocation(cfg.atomic);
    if let Some(v) = vault {
        exec.set_secrets_backend(v);
    }
    exec
}

fn state(
    exec: Arc<dyn Executor>,
    bus: &Arc<crate::events::EventBus>,
    store: &Arc<dyn Store>,
    cfg: Cfg,
    vault: Option<Arc<Vault>>,
) -> Option<Arc<AppState>> {
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    if cfg.js {
        let js = artifact(JS_RUNNER, Artifact::Js)?;
        crate::bootstrap::bootstrap_js_runner(&st, js.to_str().expect("utf8 path"));
    }
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.event_bus = bus.clone();
    st.policy_inheritance = cfg.inherit;
    if let Some(v) = vault {
        st.secrets_backend = Some(v);
    }
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    Some(st)
}

/// One world per store, in process.
pub(super) fn local(cfg: Cfg) -> Option<Vec<World>> {
    let mut out = Vec::new();
    for b in backends() {
        if !cfg.all_stores && b.name != "mem" {
            continue;
        }
        let fault = FaultStore::new(b.store.clone());
        let store: Arc<dyn Store> = fault.clone();
        let vault = Arc::new(Vault::default());
        let exec = Arc::new(executor(&store, cfg, Some(vault.clone())));
        let bus = exec.event_bus();
        let tag = uniq("cr");
        let st = state(exec.clone(), &bus, &store, cfg, Some(vault))?;
        out.push(World {
            name: format!("{}{}", b.name, if cfg.atomic { "/atomic" } else { "" }),
            atomic: cfg.atomic,
            st,
            store,
            exec: Some(exec),
            fault: Some(fault),
            log: None,
            _scratch: Some(b.scratch(&tag)),
            _backend: Some(b),
            _dir: None,
            tag,
        });
    }
    Some(out)
}

/// A world whose verbs run in worker processes over an `FsStore`.
pub(super) fn isolated(cfg: Cfg) -> Option<World> {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> =
        Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("open the store"));
    let log = dir.path().join("worker.log");
    std::fs::write(&log, "").unwrap();
    let host = crate::tests::delegation_stamp_tests::host_binary().expect("the host binary builds");
    let inner = executor(&store, cfg, None);
    let bus = inner.event_bus();
    let root = dir.path().to_str().expect("utf8 path").to_string();
    let mut pe = ProcessExecutor::new(inner, Some(root)).expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(worker_script(dir.path(), &host, &log, cfg));
    let tag = uniq("cr");
    let st = state(Arc::new(pe), &bus, &store, cfg, None)?;
    let name = format!("process{}", if cfg.atomic { "/atomic" } else { "" });
    Some(World {
        name,
        atomic: cfg.atomic,
        st,
        store,
        exec: None,
        fault: None,
        log: Some(log),
        tag,
        _scratch: None,
        _backend: None,
        _dir: Some(dir),
    })
}

/// The in-process worlds and the process one, each with the probe verbs deployed. `None` where an artifact is missing.
async fn worlds(cfg: Cfg) -> Option<Vec<World>> {
    let mut all = local(cfg)?;
    all.push(isolated(cfg)?);
    with_probe(all).await
}

/// `all`, each with the probe verbs deployed.
pub(super) async fn with_probe(all: Vec<World>) -> Option<Vec<World>> {
    let wasm = std::fs::read(artifact(PROBE_WASM, Artifact::Demo)?).unwrap();
    for w in &all {
        // Deployed before any folder exists, so no setup depends on what a folder admits.
        for route in ["tool/%7Bid%7D:run", "board/%7Bid%7D:run", "board/%7Bid%7D:set"] {
            let uri = format!(
                "/act/modules?verb={}/{route}&kind=action&exec=public&object=allow&wall_ms=30000&fuel=5000000000",
                w.tag
            );
            let r = send(w.st.clone(), "POST", uri, "ops".into(), "application/wasm", wasm.clone()).await;
            assert!(r.status.is_success(), "[{}] control: deploy {route}: {}", w.name, r.brief());
        }
    }
    Some(all)
}

impl World {
    /// The sites this server admits: `set-at-if` is refused under `atomic-invocation`.
    pub(super) fn sites(&self) -> impl Iterator<Item = Site> + '_ {
        SITES.into_iter().filter(|s| !(self.atomic && *s == Site::SetAtIf))
    }

    pub(super) fn path(&self, rel: &str) -> String {
        format!("{}/{rel}", self.tag)
    }

    pub(super) fn stored(&self, path: &str) -> Attrs {
        self.store.get_attrs(path).expect("store read")
    }

    pub(super) async fn send(
        &self,
        who: &str,
        method: &'static str,
        uri: String,
        ctype: &'static str,
        body: Vec<u8>,
    ) -> Out {
        send(self.st.clone(), method, uri, who.to_string(), ctype, body).await
    }

    pub(super) async fn put(&self, who: &str, path: &str, body: &Value) -> Out {
        self.send(who, "PUT", format!("/act/{path}"), "application/json", body.to_string().into_bytes()).await
    }

    /// Runs one command of the probe, bound at `on`.
    pub(super) async fn probe(&self, who: &str, on: &str, command: String) -> Out {
        self.send(who, "POST", format!("/act/{on}:run"), "text/plain", command.into_bytes()).await
    }

    pub(super) async fn write(&self, who: &str, site: Site, path: &str) -> Out {
        let tool = self.path("tool/x");
        let uri = format!("/act/{path}");
        match site {
            Site::Put => self.put(who, path, &json!({ "k": "v" })).await,
            Site::Patch => self.send(who, "PATCH", uri, "text/plain", b"set k v".to_vec()).await,
            Site::PutBinary => self.send(who, "PUT", uri, "application/octet-stream", b"abc".to_vec()).await,
            Site::SetAt => self.probe(who, &tool, format!("setat {path} k v")).await,
            Site::SetAtIf => self.probe(who, &tool, format!("cas {path} k2 \"v\" -")).await,
            Site::SetBytesAt => self.probe(who, &tool, format!("setbytesat {path} text/plain abc")).await,
            Site::SetSubjectAt => self.probe(who, &tool, format!("setsubjectat {path} by")).await,
            Site::BoundSet => self.probe(who, path, "set k v".to_string()).await,
        }
    }

    /// Stores a folder, or a policy below one, through the data plane. Where the server refuses it, the refusal is noted
    /// and the row is stored without `create`, so the rows that follow still say what the callers get.
    pub(super) async fn folder(&self, rel: &str, policy: Value, wrong: &mut Vec<String>) -> String {
        let path = self.path(rel);
        let r = self.put("ops+", &path, &json!({ "$policy": policy })).await;
        if !r.status.is_success() {
            wrong.push(format!("[{}] setup: PUT {rel} with this $policy answers {}", self.name, r.brief()));
            let mut without = policy;
            without.as_object_mut().unwrap().remove("create");
            self.plant(&path, Some("ops"), Some(without), &[]);
        }
        path
    }

    pub(super) fn plant(&self, path: &str, owner: Option<&str>, policy: Option<Value>, members: &[(&str, &str)]) {
        let mut attrs = Attrs::new();
        if let Some(o) = owner {
            attrs.insert("$owner".into(), o.into());
        }
        if let Some(p) = policy {
            attrs.insert("$policy".into(), p.to_string().into());
        }
        for (k, v) in members {
            attrs.insert((*k).into(), (*v).into());
        }
        self.store.put_attrs(path, &attrs).expect("plant");
    }

    /// Notes a write that did not end as it should: `admitted` stores something, `refusal` stores and changes nothing.
    pub(super) async fn expect(
        &self,
        who: &str,
        site: Site,
        path: &str,
        refusal: Option<StatusCode>,
        wrong: &mut Vec<String>,
    ) {
        let before = self.stored(path);
        let r = self.write(who, site, path).await;
        let after = self.stored(path);
        let right = match refusal {
            None => r.status.is_success() && after != before,
            Some(s) => r.status == s && after == before,
        };
        if !right {
            let want = refusal.map_or("stored".to_string(), |s| format!("{} and unchanged", s.as_u16()));
            let changed = if after == before { "unchanged" } else { "changed" };
            wrong.push(format!("[{}] {who:?} {site:?}: want {want}, got {} and {changed}", self.name, r.brief()));
        }
    }
}

pub(super) fn verdict(wrong: Vec<String>) {
    assert!(wrong.is_empty(), "{} wrong answers:\n{}", wrong.len(), wrong.join("\n"));
}

/// What a refused creation answers: `404` where the folder does not let the caller read.
fn refusal(who: &str, site: Site) -> StatusCode {
    match who {
        "sam" => StatusCode::NOT_FOUND,
        "" if matches!(site, Site::Put | Site::Patch | Site::PutBinary) => StatusCode::UNAUTHORIZED,
        "" => StatusCode::NOT_FOUND,
        _ => StatusCode::FORBIDDEN,
    }
}

/// Every caller creates at a path of its own through every site.
async fn creation_table(w: &World, folder: &str, may_create: &[&str], wrong: &mut Vec<String>) {
    for (i, site) in w.sites().enumerate() {
        for who in CALLERS {
            let path = format!("{folder}/{who}{i}");
            let refused = (!may_create.contains(&who)).then(|| refusal(who, site));
            w.expect(who, site, &path, refused, wrong).await;
            let stored = w.stored(&path);
            if refused.is_none() && !stored.is_empty() && stored.get("$owner") != Some(&json!(who)) {
                wrong.push(format!(
                    "[{}] {who:?} {site:?}: the creation's $owner is {:?}",
                    w.name,
                    stored.get("$owner")
                ));
            }
        }
    }
}

async fn without_create(cfg: Cfg) {
    let Some(all) = worlds(cfg).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", folder_policy(None), &mut wrong).await;
        creation_table(w, &folder, &["ops", "mo"], &mut wrong).await;
    }
    verdict(wrong);
}

async fn with_create(cfg: Cfg) {
    let Some(all) = worlds(cfg).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", folder_policy(MEMBERS), &mut wrong).await;
        creation_table(w, &folder, &["mia"], &mut wrong).await;
        // The refusal names the folder and no list.
        let r = w.put("mo", &format!("{folder}/told"), &json!({ "k": "v" })).await;
        let detail = serde_json::from_str::<Value>(&r.text).unwrap_or(Value::Null)["detail"].clone();
        let want = format!("may not create objects under governed prefix '{folder}'");
        if r.status != StatusCode::FORBIDDEN || detail != json!(want) {
            wrong.push(format!("[{}] the refusal's text: {}", w.name, r.brief()));
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_create_write_decides_a_creation_at_every_site() {
    without_create(STORES).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_create_write_decides_a_creation_at_every_site_atomic() {
    without_create(ATOMIC).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_decides_a_creation_at_every_site() {
    with_create(STORES).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_decides_a_creation_at_every_site_atomic() {
    with_create(ATOMIC).await;
}

/// One way to change or remove what is stored.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Change {
    Write(Site),
    Delete,
    DeleteAt,
    RemoveBytesAt,
}

pub(super) const REMOVALS: [Change; 3] = [Change::Delete, Change::DeleteAt, Change::RemoveBytesAt];

impl World {
    /// A stored object of `owner` below a folder, with a binary value where asked.
    pub(super) async fn object(&self, path: &str, owner: &str, blob: bool) {
        if blob {
            // Made outside any folder, then moved, so a change below a folder is the only thing the site asks.
            let loose = self.path(&uniq("loose"));
            let r = self.send("ops", "PUT", format!("/act/{loose}"), "application/octet-stream", b"old".to_vec()).await;
            assert!(r.status.is_success(), "[{}] control: PUT {loose}: {}", self.name, r.brief());
            let mut attrs = self.stored(&loose);
            attrs.insert("$owner".into(), owner.into());
            self.store.put_attrs(path, &attrs).expect("plant");
        } else {
            self.plant(path, Some(owner), None, &[("k", "old")]);
        }
    }

    pub(super) async fn change(&self, who: &str, change: Change, path: &str) -> Out {
        let tool = self.path("tool/x");
        match change {
            Change::Write(site) => self.write(who, site, path).await,
            Change::Delete => self.send(who, "DELETE", format!("/act/{path}"), "", Vec::new()).await,
            Change::DeleteAt => self.probe(who, &tool, format!("delat {path}")).await,
            Change::RemoveBytesAt => self.probe(who, &tool, format!("rmbytesat {path}")).await,
        }
    }

    async fn expect_change(&self, who: &str, change: Change, path: &str, admitted: bool, wrong: &mut Vec<String>) {
        let before = self.stored(path);
        let r = self.change(who, change, path).await;
        let changed = self.stored(path) != before;
        let right = match admitted {
            true => r.status.is_success() && changed,
            false => r.status == StatusCode::FORBIDDEN && !changed,
        };
        if !right {
            let want = if admitted { "done" } else { "403 and unchanged" };
            let got = if changed { "changed" } else { "unchanged" };
            wrong.push(format!("[{}] {who} {change:?}: want {want}, got {} and {got}", self.name, r.brief()));
        }
    }
}

async fn changes_of_a_stored_object(cfg: Cfg) {
    let Some(all) = worlds(cfg).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", folder_policy(None), &mut wrong).await;
        for (i, change) in w.sites().map(Change::Write).chain(REMOVALS).enumerate() {
            // The refused caller goes first: what it may not do leaves the object for the next one.
            for (who, admitted) in [("mia", false), ("mo", true), ("ops", true)] {
                let path = format!("{folder}/o{i}-{who}");
                w.object(&path, "ops", change == Change::RemoveBytesAt).await;
                w.expect_change(who, change, &path, admitted, &mut wrong).await;
            }
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_and_delete_decide_a_stored_object_at_every_site() {
    changes_of_a_stored_object(PLAIN).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_and_delete_decide_a_stored_object_at_every_site_atomic() {
    changes_of_a_stored_object(ATOMIC).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_and_a_moderator_left_out_of_create_create_nothing() {
    let Some(all) = worlds(PLAIN).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", folder_policy(MEMBERS), &mut wrong).await;
        for (i, site) in [Site::Put, Site::SetAt].into_iter().enumerate() {
            for who in ["ops", "mo"] {
                w.expect(who, site, &format!("{folder}/{who}{i}"), Some(StatusCode::FORBIDDEN), &mut wrong).await;
            }
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_admits_by_a_property_of_the_folder() {
    let Some(all) = worlds(STORES).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.path("board");
        let body = json!({ "members": ["mia"], "$policy": folder_policy(Some(&["prop:members"])) });
        let r = w.put("ops+", &folder, &body).await;
        assert!(r.status.is_success(), "[{}] control: the folder: {}", w.name, r.brief());
        for (i, site) in [Site::Put, Site::SetAt].into_iter().enumerate() {
            w.expect("max", site, &format!("{folder}/max{i}"), Some(StatusCode::FORBIDDEN), &mut wrong).await;
            w.expect("mia", site, &format!("{folder}/mia{i}"), None, &mut wrong).await;
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_admits_no_change() {
    let Some(all) = worlds(PLAIN).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", folder_policy(MEMBERS), &mut wrong).await;
        let own = format!("{folder}/own");
        let made = w.put("mia", &own, &json!({ "k": "old" })).await;
        if !made.status.is_success() {
            wrong.push(format!("[{}] mia creates: {}", w.name, made.brief()));
            w.plant(&own, Some("mia"), None, &[("k", "old")]);
        }
        let others = format!("{folder}/others");
        w.plant(&others, Some("ops"), None, &[("k", "old")]);
        for path in [&own, &others] {
            for change in [
                Change::Write(Site::Put),
                Change::Write(Site::Patch),
                Change::Write(Site::PutBinary),
                Change::Write(Site::SetAt),
                Change::Write(Site::BoundSet),
                Change::Delete,
            ] {
                w.expect_change("mia", change, path, false, &mut wrong).await;
            }
        }
    }
    verdict(wrong);
}

async fn twice_in_one_call(cfg: Cfg) {
    let Some(all) = worlds(cfg).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", folder_policy(MEMBERS), &mut wrong).await;
        let path = format!("{folder}/new");
        let both = format!("multi\nsetat {path} k v1\nsetat {path} k v2");
        let r = w.probe("mia", &w.path("tool/x"), both).await;
        let lines: Vec<&str> = r.text.lines().collect();
        let stored = w.stored(&path).get("k").cloned();
        let right = match (cfg.atomic, lines.as_slice()) {
            (true, ["ok", "ok"]) => stored == Some(json!("v2")),
            (false, ["ok", second]) => second.starts_with("ERR:forbidden:") && stored == Some(json!("v1")),
            _ => false,
        };
        if !right {
            wrong.push(format!("[{}] {} stored {stored:?}", w.name, r.brief()));
        }
        // Bound writes commit together at either level.
        let path = format!("{folder}/bound");
        let r = w.probe("mia", &path, "multi\nset k v1\nset k v2".to_string()).await;
        let stored = w.stored(&path).get("k").cloned();
        if r.text.lines().collect::<Vec<_>>() != ["ok", "ok"] || stored != Some(json!("v2")) {
            wrong.push(format!("[{}] bound writes: {} stored {stored:?}", w.name, r.brief()));
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_set_at_is_a_change_where_writes_commit_at_the_call() {
    twice_in_one_call(PLAIN).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_set_at_of_one_invocation_are_one_creation_where_they_commit_together() {
    twice_in_one_call(ATOMIC).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_nearest_folder_decides() {
    let Some(all) = worlds(PLAIN).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", folder_policy(MEMBERS), &mut wrong).await;
        w.folder("board/sub", folder_policy(Some(&["role:viewer"])), &mut wrong).await;
        w.folder("board/plain", folder_policy(None), &mut wrong).await;
        let mut unmarked = folder_policy(None);
        unmarked.as_object_mut().unwrap().remove("inherit");
        w.folder("board/unmarked", unmarked, &mut wrong).await;
        for (below, admitted, refused) in [
            ("sub", "rita", "mia"),
            ("sub/no/parent", "rita", "mia"),
            ("plain", "mo", "mia"),
            ("unmarked", "mia", "mo"),
        ] {
            for (i, site) in [Site::Put, Site::SetAt].into_iter().enumerate() {
                let other = format!("{folder}/{below}/r{i}");
                w.expect(refused, site, &other, Some(StatusCode::FORBIDDEN), &mut wrong).await;
                let path = format!("{folder}/{below}/n{i}");
                w.expect(admitted, site, &path, None, &mut wrong).await;
            }
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_and_not_create_decides_a_stored_object_nobody_owns() {
    let Some(all) = worlds(STORES).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", folder_policy(MEMBERS), &mut wrong).await;
        w.expect("mia", Site::Put, &format!("{folder}/new"), None, &mut wrong).await;
        for (i, site) in [Site::Put, Site::SetAt].into_iter().enumerate() {
            let old = format!("{folder}/old{i}");
            w.plant(&old, None, None, &[("k", "old")]);
            w.expect_change("mia", Change::Write(site), &old, false, &mut wrong).await;
            w.expect_change("mo", Change::Write(site), &old, true, &mut wrong).await;
        }
    }
    verdict(wrong);
}

/// What happens while a call that creates is held.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Between {
    /// Nothing changes: the control, which stores the value.
    Nothing,
    /// The folder stops admitting members.
    FolderLosesTheEntry,
    /// Another member creates the object.
    AnotherCreatesIt,
}

/// A call that waits until [`World::release`].
pub(super) type Call = tokio::task::JoinHandle<Out>;

impl World {
    /// Starts mia's call of `{on}:slow` and returns once it waits on `flag`, which its script names in a log line
    /// after its writes. Notes a call that never got there.
    pub(super) async fn hold(
        &self,
        on: &str,
        flag: &str,
        input: String,
        what: &str,
        wrong: &mut Vec<String>,
    ) -> Option<Call> {
        self.plant(flag, Some("ops"), Some(json!({ "read": ["public"] })), &[]);
        let seen = Arc::new(AtomicBool::new(false));
        if let Some(fault) = &self.fault {
            let seen = seen.clone();
            fault.after_next_get_attrs(flag, Box::new(move || seen.store(true, Ordering::SeqCst)));
        }
        let uri = format!("/act/{on}:slow");
        let call = tokio::spawn(send(self.st.clone(), "POST", uri, "mia".into(), "text/plain", input.into_bytes()));
        let paused = || {
            seen.load(Ordering::SeqCst)
                || self.log.as_ref().is_some_and(|p| {
                    std::fs::read_to_string(p).unwrap_or_default().contains(&format!("paused at {flag}"))
                })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !paused() && !call.is_finished() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if !paused() {
            let r = call.await.expect("call");
            wrong.push(format!("{what}: mia never reached the meeting: {}", r.brief()));
            return None;
        }
        Some(call)
    }

    /// Lets the held call go on and returns its answer.
    pub(super) async fn release(&self, flag: &str, call: Call, what: &str) -> Out {
        let in_flight = !call.is_finished();
        self.plant(flag, Some("ops"), Some(json!({ "read": ["public"] })), &[("go", "1")]);
        assert!(in_flight, "{what}: control: the call still runs after the change");
        call.await.expect("call")
    }
}

/// Writes through its bound object, waits for `go` on the flag its input names, and answers.
const HELD: &str = r#"
function invoke(i) {
  var a = i.split("|");
  if (a.length > 1) obj.setAt(a[1], "k", "v"); else obj.set("k", "v");
  log("paused at " + a[0]);
  while (String(obj.getAt(a[0], "go") || "") !== "1") {}
  return "met";
}
"#;

impl World {
    /// Holds mia's creating call until `between` is done. `foreign` creates through `set-at`, else through the bound set.
    /// `list` is the member of the folder's policy that admits her.
    async fn race(&self, list: &str, between: Between, foreign: bool, wrong: &mut Vec<String>) {
        let admitting = |matcher: &str| {
            let mut p = folder_policy(None);
            p[list] = json!(["owner", matcher]);
            p
        };
        let folder = self.path("board");
        let n = uniq("r");
        let target = format!("{folder}/{n}");
        let flag = self.path(&uniq("flag"));
        self.folder("board", admitting("role:member"), wrong).await;
        let (on, input) = match foreign {
            true => (self.path("tool/x"), format!("{flag}|{target}")),
            false => (target.clone(), flag.clone()),
        };
        let what = format!("[{}] {list}: {between:?}, foreign={foreign}", self.name);
        let Some(call) = self.hold(&on, &flag, input, &what, wrong).await else { return };
        match between {
            Between::Nothing => {}
            Between::FolderLosesTheEntry => {
                self.folder("board", admitting("role:nobody"), wrong).await;
            }
            Between::AnotherCreatesIt => {
                let r = self.put("max", &target, &json!({ "k": "theirs" })).await;
                assert!(r.status.is_success(), "{what}: control: max creates: {}", r.brief());
            }
        }
        let r = self.release(&flag, call, &what).await;
        let stored = self.stored(&target).get("k").cloned();
        let want = match between {
            Between::Nothing => Some(json!("v")),
            Between::FolderLosesTheEntry => None,
            Between::AnotherCreatesIt => Some(json!("theirs")),
        };
        // A write the commit no longer admits ends the call with its own code (ADR-0046). She may read here.
        let answered = match between {
            Between::Nothing => r.status.is_success(),
            _ => r.status == StatusCode::FORBIDDEN && r.text.contains("\"forbidden\""),
        };
        if !answered || stored != want {
            wrong.push(format!("{what}: want {want:?}, got {} and {stored:?}", r.brief()));
        }
    }
}

/// Where `write` admits the caller it admits a change too, so only the folder's change refuses there.
async fn races(cfg: Cfg, list: &str, between: &[Between]) {
    let Some(all) = worlds(Cfg { js: true, all_stores: true, ..cfg }).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        for route in ["tool/%7Bid%7D:slow", "board/%7Bid%7D:slow"] {
            let uri = format!(
                "/act/modules?verb={}/{route}&kind=action&exec=public&object=allow&event=deny&wall_ms=30000&fuel=50000000000",
                w.tag
            );
            let r = w.send("ops", "POST", uri, "text/javascript", HELD.as_bytes().to_vec()).await;
            assert!(r.status.is_success(), "[{}] control: deploy {route}: {}", w.name, r.brief());
        }
        for &between in between {
            w.race(list, between, false, &mut wrong).await;
            if cfg.atomic {
                w.race(list, between, true, &mut wrong).await;
            }
        }
    }
    verdict(wrong);
}

const BOTH: &[Between] = &[Between::Nothing, Between::FolderLosesTheEntry, Between::AnotherCreatesIt];
const LOSES: &[Between] = &[Between::Nothing, Between::FolderLosesTheEntry];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_creation_is_judged_again_when_it_commits() {
    races(PLAIN, "create", BOTH).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_creation_is_judged_again_when_it_commits_atomic() {
    races(ATOMIC, "create", BOTH).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_create_a_creation_is_judged_again_when_it_commits() {
    races(PLAIN, "write", LOSES).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_create_a_creation_is_judged_again_when_it_commits_atomic() {
    races(ATOMIC, "write", LOSES).await;
}

/// Each form of `create` that says nothing, or more than a list may say, is refused and stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_forms_create_refuses() {
    let Some(all) = local(PLAIN) else { return };
    let many = |n: usize| (0..n).map(|i| format!("sub:u{i}")).collect::<Vec<_>>();
    let long = |bytes: usize| vec![format!("sub:{}", "a".repeat(bytes - 4))];
    let with = |inherit: Value, create: Value| {
        let mut p = json!({ "read": ["owner"], "write": ["owner"], "create": create });
        if !inherit.is_null() {
            p["inherit"] = inherit;
        }
        p
    };
    let mut wrong = Vec::new();
    for w in &all {
        for (n, create) in [json!(many(64)), json!(long(512))].into_iter().enumerate() {
            let path = w.path(&format!("ok{n}"));
            let r = w.put("ops", &path, &json!({ "$policy": with(json!(true), create) })).await;
            if !r.status.is_success() {
                wrong.push(format!("[{}] the largest form {n} is accepted: {}", w.name, r.brief()));
            }
        }
        let create_rows = [
            ("without inherit", with(Value::Null, json!(["owner"]))),
            ("inherit false", with(json!(false), json!(["owner"]))),
            ("inherit read", with(json!(["read"]), json!(["owner"]))),
            ("empty", with(json!(true), json!([]))),
            ("65 matchers", with(json!(true), json!(many(65)))),
            ("513 bytes", with(json!(true), json!(long(513)))),
            ("inherited", with(json!(true), json!(["inherited"]))),
            ("readers:", with(json!(true), json!(["readers:x"]))),
            ("creator", with(json!(true), json!(["creator"]))),
            ("not a list", with(json!(true), json!("owner"))),
        ];
        // The list that holds `creator`, and the policy.
        let creator_rows = [
            ("read", json!({ "read": ["creator"] })),
            ("list", json!({ "read": ["owner"], "list": ["creator"] })),
            ("publish", json!({ "read": ["owner"], "publish": ["creator"] })),
            ("write", json!({ "read": ["owner"], "write": ["creator"] })),
            ("delete", json!({ "read": ["owner"], "delete": ["creator"] })),
            ("write", json!({ "inherit": ["read"], "read": ["owner"], "write": ["creator"] })),
            ("delete", json!({ "inherit": ["read"], "read": ["owner"], "delete": ["creator"] })),
            ("read", json!({ "inherit": true, "read": ["creator"] })),
        ];
        let rows = create_rows
            .into_iter()
            .map(|(label, p)| (label, "create", p))
            .chain(creator_rows.into_iter().map(|(list, p)| ("creator", list, p)));
        for (i, (label, list, policy)) in rows.enumerate() {
            let path = w.path(&format!("bad{i}"));
            let r = w.put("ops", &path, &json!({ "$policy": policy })).await;
            refused_form(w, &format!("{label} in {list}"), &r, list, label == "creator", &mut wrong);
            if !w.stored(&path).is_empty() {
                wrong.push(format!("[{}] {label} in {list}: something is stored", w.name));
            }
        }

        // A verb's policy and a property's ACL.
        let wasm = match artifact(PROBE_WASM, Artifact::Demo) {
            Some(p) => std::fs::read(p).unwrap(),
            None => return,
        };
        let route = format!("{}/tool/%7Bid%7D:run", w.tag);
        let uri = format!("/act/modules?verb={route}&kind=action&exec=public&object=allow");
        let r = w.send("ops", "POST", uri, "application/wasm", wasm).await;
        assert!(r.status.is_success(), "control: deploy: {}", r.brief());
        for (label, list, suffix, body) in [
            ("a verb's policy", "read", "policy", json!({ "read": ["creator"] })),
            (
                "a property's acl",
                "write",
                "props",
                json!({ "dataProperties": [{ "name": "p", "acl": { "write": ["creator"] } }] }),
            ),
        ] {
            let uri = format!("/act/{route}/{suffix}");
            let r = w.send("ops", "PUT", uri, "application/json", body.to_string().into_bytes()).await;
            refused_form(w, label, &r, list, true, &mut wrong);
        }
        let secret = w.path("s");
        let body = json!({ "value": "x", "$policy": { "read": ["owner"], "write": ["creator"], "delete": ["owner"] } });
        let r = w.put_secret("ops", &secret, &body).await;
        refused_form(w, "a secret's policy", &r, "write", true, &mut wrong);
        let body = json!({ "value": "x", "$policy": { "read": ["owner"], "write": ["owner"], "create": ["owner"] } });
        let r = w.put_secret("ops", &secret, &body).await;
        refused_form(w, "a secret's policy", &r, "create", false, &mut wrong);
    }
    verdict(wrong);
}

/// `400` whose text names the list and, for `creator`, says `owner`.
fn refused_form(w: &World, row: &str, r: &Out, list: &str, creator: bool, wrong: &mut Vec<String>) {
    let detail = serde_json::from_str::<Value>(&r.text).ok();
    let detail = detail.as_ref().and_then(|v| v["detail"].as_str()).unwrap_or("");
    let named = detail.contains(list)
        && !detail.contains("unknown member")
        && (!creator || (detail.contains("creator") && detail.contains("owner")));
    if r.status != StatusCode::BAD_REQUEST || !r.text.contains("invalid-input") || !named {
        wrong.push(format!("[{}] {row}: {}", w.name, r.brief()));
    }
}

impl World {
    async fn put_secret(&self, who: &str, name: &str, body: &Value) -> Out {
        self.send(who, "PUT", format!("/secrets/{name}"), "application/json", body.to_string().into_bytes()).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_policy_with_neither_create_nor_creator_is_stored_in_canonical_form() {
    let Some(all) = local(STORES) else { return };
    for w in &all {
        for (rel, sent, kept) in [
            (
                "folder",
                json!({ "inherit": true, "delete": ["owner"], "write": ["owner", "role:moderator"], "read": ["role:member"] }),
                r#"{"read":["role:member"],"write":["owner","role:moderator"],"delete":["owner"],"inherit":true}"#,
            ),
            (
                "object",
                json!({ "list": ["public"], "publish": ["owner"], "read": ["owner"] }),
                r#"{"read":["owner"],"publish":["owner"],"list":["public"]}"#,
            ),
        ] {
            let path = w.path(rel);
            let r = w.put("ops", &path, &json!({ "$policy": sent })).await;
            assert!(r.status.is_success(), "[{}] PUT {rel}: {}", w.name, r.brief());
            let stored = w.stored(&path).get("$policy").cloned();
            assert_eq!(stored.as_ref().and_then(Value::as_str), Some(kept), "[{}] {rel}", w.name);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_create_write_and_delete_decide_a_secret() {
    let Some(all) = local(PLAIN) else { return };
    let mut wrong = Vec::new();
    for w in &all {
        w.folder("board", folder_policy(None), &mut wrong).await;
        let secret = |n: &str| w.path(&format!("board/{n}"));
        let held = secret("held");
        w.store.put_attrs(&record_key(&held), &planted("ops", &[])).expect("plant");
        // To a caller who may not read it, a held secret answers a PUT as a free name does, and a DELETE with 404.
        for (who, method, name, refused) in [
            ("ops", "PUT", secret("new"), None),
            ("mia", "PUT", secret("other"), Some(StatusCode::FORBIDDEN)),
            ("mia", "PUT", held.clone(), Some(StatusCode::FORBIDDEN)),
            ("mia", "DELETE", held.clone(), Some(StatusCode::NOT_FOUND)),
            ("ops", "PUT", held.clone(), None),
            ("ops", "DELETE", held.clone(), None),
        ] {
            let r = match method {
                "PUT" => w.put_secret(who, &name, &json!({ "value": "x" })).await,
                _ => w.send(who, "DELETE", format!("/secrets/{name}"), "", Vec::new()).await,
            };
            if !refused.map_or(r.status.is_success(), |s| r.status == s) {
                wrong.push(format!("[{}] {who} {method} {name}: refused={refused:?}, got {}", w.name, r.brief()));
            }
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_decides_a_new_secret_below_the_folder() {
    let Some(all) = local(PLAIN) else { return };
    let mut wrong = Vec::new();
    for w in &all {
        w.folder("board", folder_policy(MEMBERS), &mut wrong).await;
        let secret = |n: &str| w.path(&format!("board/{n}"));
        // Only the folder's owner creates a secret below it (ADR-0087), and `create` must admit the owner too.
        for (who, name, status) in [
            ("ops", "a", StatusCode::FORBIDDEN),
            ("mia", "b", StatusCode::FORBIDDEN),
            ("ops+", "c", StatusCode::CREATED),
        ] {
            let r = w.put_secret(who, &secret(name), &json!({ "value": "x" })).await;
            if r.status != status {
                wrong.push(format!("[{}] {who} creates a secret: want {status}, got {}", w.name, r.brief()));
            }
        }
        // A change is no creation.
        let r = w.put_secret("ops", &secret("c"), &json!({ "value": "y" })).await;
        if !r.status.is_success() {
            wrong.push(format!("[{}] ops rotates a secret: {}", w.name, r.brief()));
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_to_a_non_reader_says_nothing_of_what_is_stored() {
    let Some(all) = worlds(PLAIN).await else { return };
    let mut wrong = Vec::new();
    let policy = |create: &str| json!({ "inherit": true, "read": ["owner", "role:viewer"], "write": ["owner"], "delete": ["owner"], "create": [create] });
    for w in &all {
        // `create` admits mia below the first folder and not below the second. She reads neither.
        let admits = w.folder("a", policy("role:member"), &mut wrong).await;
        let other = w.folder("b", policy("role:nobody"), &mut wrong).await;
        for (i, site) in [Site::Put, Site::PutBinary, Site::SetAt].into_iter().enumerate() {
            let shape = |r: &Out, path: &str, folder: &str| {
                let text = r.text.replace(path, "<path>").replace(folder, "<folder>");
                (r.status, r.ctype.clone(), r.etag.clone(), text)
            };
            let (there, held) = (format!("{other}/s{i}"), format!("{admits}/s{i}"));
            w.plant(&there, Some("ops"), None, &[("k", "old")]);
            w.plant(&held, Some("ops"), None, &[("k", "old")]);
            let absent = format!("{other}/n{i}");
            let free = shape(&w.write("mia", site, &absent).await, &absent, &other);
            let at_other = shape(&w.write("mia", site, &there).await, &there, &other);
            let at_admits = shape(&w.write("mia", site, &held).await, &held, &admits);
            if free.0 != StatusCode::NOT_FOUND || at_other != free {
                wrong.push(format!("[{}] {site:?}, not admitted: stored {at_other:?}, free {free:?}", w.name));
            }
            if at_admits != free {
                wrong.push(format!("[{}] {site:?}, admitted: stored {at_admits:?}, free {free:?}", w.name));
            }
            if w.stored(&there).get("k") != Some(&json!("old")) || w.stored(&held).get("k") != Some(&json!("old")) {
                wrong.push(format!("[{}] {site:?}: a stored object changed", w.name));
            }
            w.expect("mia", site, &format!("{admits}/n{i}"), None, &mut wrong).await;
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_seeder_and_the_hosts_own_rows_ask_write() {
    let Some(all) = local(STORES) else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let mut seeded = folder_policy(MEMBERS);
        seeded["write"] = json!(["owner", "public"]);
        let seeded = w.folder("seeded", seeded, &mut wrong).await;
        let rows = w.folder("rows", folder_policy(MEMBERS), &mut wrong).await;
        // An ordinary caller on `write` and not on `create` is refused.
        w.expect("ops", Site::Put, &format!("{rows}/plain"), Some(StatusCode::FORBIDDEN), &mut wrong).await;

        let object = format!("{seeded}/o");
        let dir = tempfile::tempdir().expect("tempdir");
        let manifest = json!({ "restact_seed": 1, "entries": [{ "object": object, "members": { "k": 1 } }] });
        std::fs::write(dir.path().join("restact-seed.json"), manifest.to_string()).expect("manifest");
        let rules = crate::write_rules::WriteRules::from_state(&w.st);
        let plan = crate::seed::plan(&rules, &[dir.path().to_path_buf()]).expect("plans");
        if let Err(e) = crate::seed::apply(&w.st, &plan) {
            wrong.push(format!("[{}] the seed: {e}", w.name));
        }

        let row = format!("{rows}/ledger");
        let ops = Principal { subject: Some("ops".into()), ..Default::default() };
        let attrs = Attrs::from([("k".to_string(), json!("v"))]);
        if let Err(e) = w.exec.as_ref().expect("in process").ctx().write_host_row(&row, &ops, attrs, None) {
            wrong.push(format!("[{}] the host's row: {e:?}", w.name));
        }
        for path in [&object, &row] {
            if w.stored(path).is_empty() {
                wrong.push(format!("[{}] {path} is not stored", w.name));
            }
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_policy_read_back_shows_create() {
    let mut wrong = Vec::new();
    for w in local(STORES).expect("no artifact is needed") {
        let with = w.folder("board", folder_policy(MEMBERS), &mut wrong).await;
        let without = w.folder("plain", folder_policy(None), &mut wrong).await;
        for (folder, want) in [(with, json!(["role:member"])), (without, Value::Null)] {
            let post = format!("{folder}/post");
            w.plant(&post, Some("mia"), None, &[("k", "old")]);
            for uri in [
                format!("/act/{folder}?meta=policy"),
                format!("/act/{folder}?meta=policy&raw=1"),
                format!("/act/{post}?meta=policy"),
            ] {
                let r = w.send("ops", "GET", uri.clone(), "", Vec::new()).await;
                let body = serde_json::from_str::<Value>(&r.text).unwrap_or(Value::Null);
                if !r.status.is_success() || body["create"] != want {
                    wrong.push(format!("[{}] {uri}: {} {body}", w.name, r.status));
                }
            }
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_folder_rules_the_policy_in_force_shows_no_create() {
    let mut wrong = Vec::new();
    for w in local(Cfg { inherit: false, ..PLAIN }).expect("no artifact is needed") {
        let folder = w.path("board");
        w.plant(&folder, Some("ops"), Some(folder_policy(MEMBERS)), &[("k", "old")]);
        // The stored `create` decides nothing below: a caller with no role creates there.
        w.expect("sam", Site::Put, &format!("{folder}/new"), None, &mut wrong).await;
        for (uri, want) in [
            (format!("/act/{folder}?meta=policy"), Value::Null),
            (format!("/act/{folder}?meta=policy&raw=1"), json!(["role:member"])),
        ] {
            let r = w.send("ops", "GET", uri.clone(), "", Vec::new()).await;
            let body = serde_json::from_str::<Value>(&r.text).unwrap_or(Value::Null);
            if !r.status.is_success() || body["create"] != want {
                wrong.push(format!("[{}] {uri}: {} {body}", w.name, r.status));
            }
        }
    }
    verdict(wrong);
}

#[tokio::test]
async fn object_create_policy_is_advertised_with_folder_rules_alone() {
    let mut wrong = Vec::new();
    for inherit in [true, false] {
        for w in local(Cfg { inherit, ..PLAIN }).expect("no artifact is needed") {
            let doc = crate::discovery::service_config_json(&w.st);
            let features = doc["features"].as_array().expect("features");
            if features.iter().any(|f| f == "object-create-policy") != inherit {
                wrong.push(format!("folder rules {inherit}: {features:?}"));
            }
        }
    }
    verdict(wrong);
}
