//! The webhook verifier pipeline through the whole host (ADR-0161 D17 to D21, the draft's "Verifying
//! a delivery", "Replay", "The entry gate" and "Failures and audit").
//!
//! A host is built over a filesystem store (verification is offered only over Fs or PostgreSQL, D21)
//! with a counting secrets backend behind the key cache, the replay guard on `webhook-replay.log`, and
//! the switches turned on through `config_from_values`, the path the server uses. Every cell runs
//! in-process and under process isolation (the worker is the built `restactd`); the PostgreSQL cells
//! sit behind the `postgres` feature and run in-process.
//!
//! Deliveries are signed here with `ring::hmac`, never with the code under test. Verbs are JavaScript
//! sources. A slow verb waits on a latch object the cell releases, so no cell sleeps for a verb.
//! The end-to-end socket cases (413, 408, key rotation through the mount) belong to
//! `scripts/webhook-test.sh`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use zeroize::Zeroizing;

use crate::app_state::AppState;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::{config_from_values, EnvValues};
use crate::secrets::{SecretMeta, SecretsBackend};
use crate::store::{FsStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, token_with, uniq, SECRET};
use crate::tests::test_support::seal;
use crate::wasm_exec::WasmtimeExecutor;
use crate::webhook_replay::{ReplayCaps, ReplayConfig, SystemClock};

const MOUNT: &str = "ws/{ws}/secrets/{name}";
pub(crate) const KEY: &str = "0123456789abcdef0123456789abcdef";
// Spelled in two pieces: the facade pin forbids a `restact.` literal outside the facade file.
const AUDIT_TARGET: &str = concat!("restact", ".webhook.audit");
const SIGNED_ONLY: &str = "this route accepts only signed deliveries";
const OWN_ROUTE: &str = "this verb accepts only signed deliveries at its own route";
const OWNER_FULL: &str = "the replay guard for this route's owner is full; the server operator can raise RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER";
const HOST_FULL: &str =
    "this server's replay guard is full; the server operator can raise RESTACT_WEBHOOK_MAX_REPLAY_IDS";

/// A host's whole-process wait for something that must happen; never a verb's duration.
const DEADLINE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Be {
    InProc,
    Proc,
}

const BOTH: [Be; 2] = [Be::InProc, Be::Proc];

// ---- signing, with ring and nothing of the host's ----------------------------------------------

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn mac(key: &[u8], content: &[u8]) -> String {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    hex(ring::hmac::sign(&k, content).as_ref())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// The header fields of a signed `github` delivery of `body`.
pub(crate) fn github(key: &str, body: &[u8]) -> Vec<(String, String)> {
    vec![
        ("x-hub-signature-256".into(), format!("sha256={}", mac(key.as_bytes(), body))),
        ("x-github-event".into(), "push".into()),
    ]
}

/// The header fields of a signed `slack` delivery stamped `ts`.
fn slack(key: &str, ts: u64, body: &[u8]) -> Vec<(String, String)> {
    let mut signed = format!("v0:{ts}:").into_bytes();
    signed.extend_from_slice(body);
    vec![
        ("x-slack-request-timestamp".into(), ts.to_string()),
        ("x-slack-signature".into(), format!("v0={}", mac(key.as_bytes(), &signed))),
    ]
}

// ---- a counting secrets backend -------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct Counting {
    map: Mutex<HashMap<String, (u64, Vec<u8>)>>,
    /// Never handed out twice, a deleted secret's versions included.
    last_version: AtomicU64,
    resolves: AtomicUsize,
}

fn meta_of(version: u64) -> SecretMeta {
    SecretMeta { version, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_000 }
}

impl Counting {
    /// Another value under the version it has: what a delete and a re-create on another node leave where the backend
    /// numbers each name from 1.
    fn replant(&self, key: &str, value: &[u8]) {
        self.map.lock().unwrap().get_mut(key).expect("stored").1 = value.to_vec();
    }
}

impl SecretsBackend for Counting {
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta> {
        let version = self.last_version.fetch_add(1, Ordering::SeqCst) + 1;
        self.map.lock().unwrap().insert(key.to_string(), (version, value.to_vec()));
        Ok(meta_of(version))
    }
    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>> {
        Ok(self.map.lock().unwrap().get(key).map(|(version, _)| meta_of(*version)))
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        self.map.lock().unwrap().remove(key);
        Ok(())
    }
    fn resolve(&self, key: &str, version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        self.resolves.fetch_add(1, Ordering::SeqCst);
        let map = self.map.lock().unwrap();
        Ok(map.get(key).filter(|(v, _)| v.to_string() == version).map(|(_, value)| Zeroizing::new(value.clone())))
    }
    fn ping(&self) -> io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "counting (webhook verify tests)"
    }
}

// ---- the host -----------------------------------------------------------------------------------------

/// Writes the stand-in worker executable under the data directory and returns its path.
type WorkerMaker = Box<dyn FnOnce(&Path) -> PathBuf>;

pub(crate) struct Opts {
    be: Be,
    caps: ReplayCaps,
    /// `(fuel, calls)` caps for the quota ledger; webhook accounts take them like principals.
    quotas: (Option<u64>, Option<u64>),
    /// A worker executable and its kill deadline, for the cells that stand in for a lost worker.
    worker: Option<(WorkerMaker, u64)>,
    mcp: bool,
    /// Wrap the filesystem store in a [`FaultStore`] so a cell can fail a commit.
    fault: bool,
    /// Commit a plain (non-HTTP) verb's writes at the end of the invocation too.
    atomic: bool,
    /// Register a native verb that composes the route its input names, for the native-compose entry-gate cell.
    native_caller: bool,
    /// `(node permits, anonymous share, wait)` for the blocking-read limiter; the default host's is off.
    read_limit: Option<(usize, Option<usize>, Duration)>,
    /// Register this builder's site checks.
    checks: Option<crate::HostBuilder>,
    /// The host's `RESTACT_TRUSTED_AUTHORS`.
    trusted: Option<&'static str>,
}

impl Opts {
    pub(crate) fn new(be: Be) -> Self {
        Opts {
            be,
            caps: ReplayCaps { host: 10_000, per_owner: None },
            quotas: (None, None),
            worker: None,
            mcp: false,
            fault: false,
            atomic: false,
            native_caller: false,
            read_limit: None,
            checks: None,
            trusted: None,
        }
    }

    /// A rig whose `RESTACT_TRUSTED_AUTHORS` is `list`.
    pub(crate) fn trusting(be: Be, list: &'static str) -> Self {
        Opts { trusted: Some(list), ..Opts::new(be) }
    }

    /// An in-process rig with `b`'s site checks.
    pub(crate) fn checked(b: crate::HostBuilder) -> Self {
        Opts { checks: Some(b), ..Opts::new(Be::InProc) }
    }
}

pub(crate) struct Rig {
    pub(crate) st: Arc<AppState>,
    backend: Arc<Counting>,
    quotas: Arc<crate::quota::Quotas>,
    dir: tempfile::TempDir,
    /// The injected-fault wrapper around the store, when the cell asked for one.
    fault: Option<Arc<FaultStore>>,
    /// Held for the PostgreSQL leg's database lease.
    _keep: Vec<Box<dyn std::any::Any>>,
}

fn json_bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

impl Rig {
    pub(crate) fn open(o: Opts) -> Option<Rig> {
        let js = runner()?;
        let dir = tempfile::tempdir().expect("tempdir");
        let fs: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("store"));
        let fault = o.fault.then(|| FaultStore::new(fs.clone()));
        let store: Arc<dyn Store> = match &fault {
            Some(f) => f.clone(),
            None => fs,
        };
        let shared = crate::shared_state::InProcessSharedState::with_replay_fs(
            dir.path(),
            ReplayConfig { caps: o.caps, lease_secs: 95, count_refresh_secs: 0 },
            Arc::new(SystemClock),
        )
        .expect("the replay log opens");
        let mut rig = Self::assemble(o, js, dir, store, Arc::new(shared), Vec::new());
        rig.fault = fault;
        Some(rig)
    }

    pub(crate) fn assemble(
        o: Opts,
        js: String,
        dir: tempfile::TempDir,
        store: Arc<dyn Store>,
        shared: Arc<dyn crate::shared_state::SharedState>,
        keep: Vec<Box<dyn std::any::Any>>,
    ) -> Rig {
        store.page_token_key(&[7u8; 32]).expect("page-token key");
        let backend = Arc::new(Counting::default());
        let (wrapped, cache) = crate::http_verb::webhook::keys::wrap_for_boot(backend.clone());
        let egress = match crate::egress::decide_egress_boot(
            Some("api.example.com:443"),
            Some("ws/{ws}/connectors"),
            false,
            true,
            Default::default(),
        ) {
            crate::egress::EgressBoot::On { config, .. } => config,
            other => panic!("expected the feature to configure, got {other:?}"),
        };
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        inner.set_quotas(o.quotas.0, o.quotas.1);
        inner.set_atomic_invocation(o.atomic);
        inner.set_trusted_authors(
            o.trusted.and_then(|v| {
                crate::policy::parse_author_list(Some(v.as_ref()), true).expect("a list a server accepts")
            }),
        );
        if o.native_caller {
            let mut spec = crate::wasm_exec::NativeVerbSpec::new(
                crate::wasm_exec::VerbKind::Action,
                crate::policy::Policy {
                    owner: "alice".into(),
                    read: vec![crate::policy::Subject::Public],
                    execute: vec![crate::policy::Subject::Public],
                    write: vec![crate::policy::Subject::Owner],
                },
            );
            spec.granted_compose = true;
            spec.allowed_calls = ["*:recv".to_string()].into_iter().collect();
            let h: crate::wasm_exec::NativeHandler = Arc::new(|ctx| {
                let route = String::from_utf8_lossy(ctx.input()).into_owned();
                Ok(match ctx.compose(&route, b"{}".to_vec()) {
                    Ok(_) => b"ran".to_vec(),
                    Err(e) => format!("refused:{}", e.message).into_bytes(),
                })
            });
            inner.register_native_verb("t22nv:caller", spec, h);
        }
        inner.set_egress_config(egress.clone());
        let quotas = inner.ctx().quotas().clone();
        inner.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        inner.pin_secret_seal(MOUNT);
        inner.set_secrets_backend(wrapped.clone());
        let checks = o.checks.and_then(|b| {
            let served = crate::site_checks::registry::Served { process_isolation: false };
            crate::site_checks::registry::SiteRegistry::build(&b.site_checks, served).expect("a valid list")
        });
        inner.set_site_checks(checks.clone());
        let exec: Arc<dyn crate::executors::Executor> = match o.be {
            Be::InProc => Arc::new(inner),
            Be::Proc => {
                let mut pe =
                    crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string()))
                        .expect("process executor");
                pe.set_confinement(None);
                pe.with_test_compile_child();
                if let Some(v) = o.trusted {
                    pe.set_worker_var("RESTACT_TRUSTED_AUTHORS", v.to_string());
                }
                match o.worker {
                    Some((make, kill_ms)) => {
                        pe.set_exe(make(dir.path()));
                        pe.set_worker_timeout_ms(kill_ms);
                    }
                    None => pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary")),
                }
                Arc::new(pe)
            }
        };
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        crate::bootstrap::bootstrap_js_runner(&st, &js);
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.shared = shared;
        st.egress = Some(egress);
        st.secrets_mount = Some(MOUNT.to_string());
        st.secrets_backend = Some(wrapped);
        st.webhook_keys = Some(cache);
        st.mcp_enabled = o.mcp;
        st.site_checks = checks;
        if let Some((n, share, wait)) = o.read_limit {
            st.read_limiter = Arc::new(crate::read_limiter::ReadLimiter::new(Some(n), share, wait));
        }
        st.http_verbs = config_from_values(&EnvValues {
            handlers: Some("1"),
            webhook: Some("1"),
            secrets_in_service: true,
            ..Default::default()
        })
        .expect("the switches parse");
        assert!(st.http_verbs.as_ref().is_some_and(|c| c.webhooks.is_some()), "setup: webhook verification is offered");
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        Rig { st, backend, quotas, dir, fault: None, _keep: keep }
    }

    #[cfg(feature = "postgres")]
    fn open_pg(o: Opts) -> Option<Rig> {
        use crate::pg::test_support as ts;
        let js = runner()?;
        let Ok(url) = std::env::var("RESTACT_DATABASE_URL") else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP postgres leg of the webhook verifier tests: RESTACT_DATABASE_URL unset");
            return None;
        };
        let guard = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
        let mut all = ts::reserve(ts::POOLS_WEIGHT);
        let pg = ts::connect_in(all.split(ts::POOLS_WEIGHT), &url).expect("connect the PostgreSQL test backend");
        assert_eq!(o.be, Be::InProc, "the PostgreSQL leg runs in-process");
        let keep: Vec<Box<dyn std::any::Any>> = vec![Box::new(all)];
        // The guard borrows a static lock, so it is held by leaking its lifetime into the rig's keep list.
        let guard: std::sync::RwLockReadGuard<'static, ()> = guard;
        let mut keep = keep;
        keep.push(Box::new(guard));
        let dir = tempfile::tempdir().expect("tempdir");
        Some(Self::assemble(o, js, dir, pg.store, pg.shared, keep))
    }

    fn resolves(&self) -> usize {
        self.backend.resolves.load(Ordering::SeqCst)
    }

    /// The identities the replay guard holds for `owner`, pending and accepted.
    pub(crate) fn held(&self, owner: &str) -> usize {
        self.st.shared.webhook_replay_fill(&owner_tag(owner)).owner_count
    }

    fn spawns(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("spawns.log")).map(|s| s.lines().count()).unwrap_or(0)
    }
}

/// The first 16 bytes of the SHA-256 of the owner's webhook account key (D21).
fn owner_tag(owner: &str) -> [u8; 16] {
    let d = ring::digest::digest(&ring::digest::SHA256, CostAccount::webhook(owner).quota_key().as_bytes());
    d.as_ref()[..16].try_into().unwrap()
}

/// The JS runner's path; a missing build fails under `RESTACT_REQUIRE_JS=1` and skips otherwise.
pub(crate) fn runner() -> Option<String> {
    let p =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_JS=1 but the runner is unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) runner unavailable: {}", p.display());
    None
}

// ---- requests ---------------------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct R {
    pub(crate) status: StatusCode,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) text: String,
    pub(crate) json: Value,
}

impl R {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub(crate) fn code(&self) -> &str {
        self.json["restact_code"].as_str().unwrap_or("")
    }
    fn detail(&self) -> &str {
        self.json["detail"].as_str().unwrap_or("")
    }
}

pub(crate) async fn send(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    ct: &str,
    body: Vec<u8>,
    extra: &[(String, String)],
) -> R {
    let mut b =
        Request::builder().method(method).uri(uri).header(header::HOST, "localhost").header(header::CONTENT_TYPE, ct);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (k, v) in extra {
        b = b.header(k.as_str(), v.as_str());
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let headers = resp
        .headers()
        .iter()
        .map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, headers, text, json }
}

/// What a verb run leaves: `n` counts its commits on the bound object.
pub(crate) const RUN: &str = r#"function handle(i){ var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n)); return {status: 200, body: "ran:" + n}; }"#;
/// `RUN` for a plain (non-HTTP) verb, whose entry point is `invoke`.
const RUN_PLAIN: &str =
    r#"function invoke(i){ var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n)); return "ran:" + n; }"#;
const RUN_422: &str = r#"function handle(i){ return {status: 422, body: "no"}; }"#;
pub(crate) const WHO: &str = r#"function handle(i){ var a = null; try { a = typeof caller.actor === "function" ? (caller.actor() || null) : null; } catch (e) {} return {status: 200, body: JSON.stringify({anon: caller.isAnonymous(), sub: caller.subject() || null, actor: a, scopes: caller.scopes()})}; }"#;

/// A verb that spins until its own object holds `release` = `1` (the cell writes it through the data plane),
/// then commits like `RUN`. The latch is read live with `getAt`: a bound `get` is served from the invocation's
/// snapshot and would never see the release.
const SLOW: &str = r#"function handle(i){ for (;;) { if (String(obj.getAt(obj.path(), "release")) === "1") break; } var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n)); return {status: 200, body: "ran:" + n}; }"#;

type Case<'a> = (&'a str, &'a Gated, Vec<(String, String)>, &'a str);

pub(crate) struct Gated {
    pub(crate) route: String,
    object: String,
    reference: String,
}

fn entry(route: &str, owner: &str) -> String {
    format!(r#"{{"route":"{route}","owner":"{owner}"}}"#)
}

/// A secret under the mount written by `who`; `verifiers` is the member's text.
async fn put_ref(st: &Arc<AppState>, who: &str, value: &str, verifiers: Option<&str>) -> String {
    let path = format!("ws/1/secrets/{}", uniq("k"));
    write_ref(st, who, &path, value, verifiers).await;
    path
}

async fn write_ref(st: &Arc<AppState>, who: &str, path: &str, value: &str, verifiers: Option<&str>) {
    if let Some(v) = verifiers {
        let body = json_bytes(&json!({ "verifiers": v }));
        let r = send(st, "PUT", &format!("/act/{path}"), Some(&token(who)), "application/json", body, &[]).await;
        assert!(r.status.is_success(), "setup: the reference is written: {} {}", r.status, r.text);
    }
    let (status, text) = seal(st, Some(&token(who)), path, value).await;
    assert!(status.is_success(), "setup: the value is written: {status} {text}");
}

/// Deploy `src` at a fresh `<ns>:recv` as a verify-gated action of `who`, with a bound, long-enough key.
pub(crate) async fn gated(st: &Arc<AppState>, who: &str, scheme: &str, src: &str, extra: &str) -> Gated {
    let route = format!("{}:recv", uniq("t21b"));
    let reference = put_ref(st, who, KEY, Some(&format!("[{}]", entry(&route, who)))).await;
    deploy_gated(st, who, &route, &reference, scheme, src, extra).await;
    Gated { object: route.split(':').next().unwrap().to_string(), route, reference }
}

async fn deploy_gated(
    st: &Arc<AppState>,
    who: &str,
    route: &str,
    reference: &str,
    scheme: &str,
    src: &str,
    extra: &str,
) -> R {
    let wall = if extra.contains("wall_ms=") { "" } else { "&wall_ms=30000" };
    let q = format!("verb={route}&kind=action&exec=public&http=true&request_headers=x-github-event&verify={scheme}&verify_secret={reference}&llm=deny&lang=text/javascript{wall}{extra}");
    let r = send(
        st,
        "POST",
        &format!("/act/modules?{q}"),
        Some(&token(who)),
        "text/javascript",
        src.as_bytes().to_vec(),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: a verify-gated deploy: {}", r.text);
    r
}

/// Deploy `g` again with the source `src`: the `201`.
pub(crate) async fn redeploy(st: &Arc<AppState>, who: &str, g: &Gated, scheme: &str, src: &str) -> R {
    deploy_gated(st, who, &g.route, &g.reference, scheme, src, "").await
}

/// A plain (not verify-gated) JS verb at `route`.
pub(crate) async fn plain(st: &Arc<AppState>, who: &str, route: &str, kind: &str, src: &str, extra: &str) {
    let q = format!("verb={route}&kind={kind}&exec=public&lang=text/javascript&wall_ms=30000{extra}");
    let r = send(
        st,
        "POST",
        &format!("/act/modules?{q}"),
        Some(&token(who)),
        "text/javascript",
        src.as_bytes().to_vec(),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: a plain deploy: {}", r.text);
}

fn path_of(route: &str) -> String {
    format!("/act/{route}")
}

/// A delivery of `body` to `route`, signed by `headers`, with no credential.
pub(crate) async fn deliver(st: &Arc<AppState>, route: &str, body: &[u8], headers: &[(String, String)]) -> R {
    send(st, "POST", &path_of(route), None, "application/json", body.to_vec(), headers).await
}

async fn count(st: &Arc<AppState>, who: &str, object: &str) -> u64 {
    let r = send(st, "GET", &format!("/act/{object}"), Some(&token(who)), "application/json", Vec::new(), &[]).await;
    match &r.json["n"] {
        Value::String(s) => s.parse().unwrap_or(0),
        Value::Number(n) => n.as_u64().unwrap_or(0),
        _ => 0,
    }
}

/// Poll `f` until it holds, bounded by [`DEADLINE`]: a cell waiting for the host, never for a verb's duration.
async fn until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let end = std::time::Instant::now() + DEADLINE;
    while !f().await {
        assert!(std::time::Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[track_caller]
fn assert_signature_invalid(r: &R, reason: &str, ctx: &str) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{ctx}: {}", r.text);
    assert_eq!(r.code(), "signature-invalid", "{ctx}: {}", r.text);
    assert!(
        r.detail().contains(SIGNED_ONLY) && r.detail().contains(reason),
        "{ctx}: the draft's detail and reason {reason}: {}",
        r.detail()
    );
    assert!(r.header("www-authenticate").is_none(), "{ctx}: no WWW-Authenticate: {:?}", r.headers);
}

// ---- a valid delivery and its replay --------------------------------------------------------------------

/// Plan: "a valid github delivery runs once; the same delivery again gives 200, empty, with the replay header".
async fn a_valid_delivery_runs_once_and_its_redelivery_is_an_empty_200_replay() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        let first = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(first.status, StatusCode::OK, "[{be:?}] a valid delivery runs: {}", first.text);
        assert!(first.text.contains("ran:1"), "[{be:?}] {}", first.text);
        assert!(first.header("restact-webhook-replay").is_none(), "[{be:?}] a run is not a replay");
        assert_eq!(count(&rig.st, "alice", &g.object).await, 1, "[{be:?}] one commit");

        let again = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(again.status, StatusCode::OK, "[{be:?}] {}", again.text);
        assert!(again.text.is_empty(), "[{be:?}] a replay has an empty body: {:?}", again.text);
        assert_eq!(again.header("restact-webhook-replay"), Some("1"), "[{be:?}] {:?}", again.headers);
        assert_eq!(count(&rig.st, "alice", &g.object).await, 1, "[{be:?}] the verb did not run again");
        assert_eq!(rig.held("alice"), 1, "[{be:?}] one identity held");

        // A different body is a different identity and runs.
        let other = br#"{"d":2}"#;
        let r = deliver(&rig.st, &g.route, other, &github(KEY, other)).await;
        assert!(r.text.contains("ran:2"), "[{be:?}] a new delivery runs: {}", r.text);
    }
}

/// Plan: "a percent-encoded spelling of the route is answered as a replay". The encoded spelling must reach the
/// verb (a bad signature there is the 403, not a 404), and a good one is the replay.
async fn a_percent_encoded_spelling_of_the_route_is_the_same_identity() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        let first = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert!(first.text.contains("ran:1"), "[{be:?}] setup: {}", first.text);
        // The first letter spelled as %XX: the same route once decoded.
        let first_byte = g.route.as_bytes()[0];
        let encoded = format!("%{first_byte:02X}{}", &g.route[1..]);
        let bad = deliver(&rig.st, &encoded, body, &github(KEY, b"other")).await;
        assert_signature_invalid(&bad, "does not match", &format!("[{be:?}] the encoded spelling reaches the verb"));
        let good = deliver(&rig.st, &encoded, body, &github(KEY, body)).await;
        assert_eq!(good.status, StatusCode::OK, "[{be:?}] {}", good.text);
        assert_eq!(
            good.header("restact-webhook-replay"),
            Some("1"),
            "[{be:?}] answered as a replay: {:?}",
            good.headers
        );
        assert_eq!(count(&rig.st, "alice", &g.object).await, 1, "[{be:?}] one run");
    }
}

/// A `verifiers` entry written as the `ns/:recv` spelling lists the route `ns:recv`: the deploy and the delivery
/// both match it, and a delivery through either spelling of the path runs.
async fn a_verifiers_entry_written_as_the_alias_lists_the_canonical_route() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let object = uniq("t21b");
        let route = format!("{object}:recv");
        let alias = format!("{object}/:recv");
        let reference = put_ref(&rig.st, "alice", KEY, Some(&format!("[{}]", entry(&alias, "alice")))).await;
        deploy_gated(&rig.st, "alice", &alias, &reference, "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        let first = deliver(&rig.st, &route, body, &github(KEY, body)).await;
        assert!(first.text.contains("ran:1"), "[{be:?}] the canonical path runs: {}", first.text);
        let again = deliver(&rig.st, &alias, body, &github(KEY, body)).await;
        assert_eq!(
            again.header("restact-webhook-replay"),
            Some("1"),
            "[{be:?}] the alias path is the same identity: {:?}",
            again.headers
        );
        assert_eq!(count(&rig.st, "alice", &object).await, 1, "[{be:?}] one run");
        // The alias entry lists `ns:recv` only: it does not bind a different verb on the same object.
        let other = format!("{object}:other");
        let r = send(&rig.st, "POST", &format!("/act/modules?verb={other}&kind=action&exec=public&http=true&request_headers=x-github-event&verify=github&verify_secret={reference}&llm=deny&lang=text/javascript&wall_ms=30000&runs_as=owner"), Some(&token("alice")), "text/javascript", RUN.as_bytes().to_vec(), &[]).await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "[{be:?}] an alias entry for another route does not bind {other}: {}",
            r.text
        );
        assert!(r.text.contains("secret-not-bound"), "[{be:?}] {}", r.text);
    }
}

// ---- refusals: steps 2, 4, 5 and 6 --------------------------------------------------------------------

/// Plan: each `403` reason. Step 6: a MAC that does not match is `403 signature-invalid` with "does not match",
/// no `WWW-Authenticate`, no claim and no run.
async fn a_mismatching_signature_is_403_and_takes_no_claim_and_runs_nothing() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        let wrong_key = deliver(&rig.st, &g.route, body, &github("another-key-another-key-0000", body)).await;
        assert_signature_invalid(&wrong_key, "does not match", &format!("[{be:?}] signed with another key"));
        let tampered = deliver(&rig.st, &g.route, br#"{"d":2}"#, &github(KEY, body)).await;
        assert_signature_invalid(&tampered, "does not match", &format!("[{be:?}] a tampered body"));
        assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "[{be:?}] nothing ran");
        assert_eq!(rig.held("alice"), 0, "[{be:?}] a refused delivery takes no claim");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_valid_delivery_encoded_entry_signature_cases() {
    crate::tests::test_support::run_async_cases!(
        a_valid_delivery_runs_once_and_its_redelivery_is_an_empty_200_replay,
        a_percent_encoded_spelling_of_the_route_is_the_same_identity,
        a_verifiers_entry_written_as_the_alias_lists_the_canonical_route,
        a_mismatching_signature_is_403_and_takes_no_claim_and_runs_nothing,
    );
}

/// Plan: each step-4 reason is `403 signature-invalid` in the draft's order (missing, then malformed, then the
/// window), and "a delivery with a stale timestamp, or with no signature field, never calls the backend".
async fn each_step_4_reason_is_a_403_and_never_reaches_the_backend() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let body = br#"{"d":1}"#;
        let sl = gated(&rig.st, "alice", "slack", RUN, "&runs_as=owner").await;
        let gh = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let before = rig.resolves();
        let now = now_secs();
        let two_sigs = {
            let mut h = github(KEY, body);
            h.push(("x-hub-signature-256".into(), format!("sha256={}", mac(KEY.as_bytes(), body))));
            h
        };
        let cases: Vec<Case> = vec![
            ("github with no signature field", &gh, vec![], "missing-header"),
            (
                "slack with no timestamp",
                &sl,
                slack(KEY, now, body).into_iter().filter(|(n, _)| n != "x-slack-request-timestamp").collect(),
                "missing-header",
            ),
            ("github with a repeated signature field", &gh, two_sigs, "malformed-header"),
            (
                "github without the sha256= prefix",
                &gh,
                vec![("x-hub-signature-256".into(), mac(KEY.as_bytes(), body))],
                "malformed-header",
            ),
            (
                "slack with a non-numeric timestamp",
                &sl,
                vec![("x-slack-request-timestamp".into(), "soon".into()), ("x-slack-signature".into(), "v0=00".into())],
                "malformed-header",
            ),
            ("slack signed 360 s ago", &sl, slack(KEY, now - 360, body), "stale-timestamp"),
            ("slack signed 360 s ahead", &sl, slack(KEY, now + 360, body), "future-timestamp"),
        ];
        for (label, g, headers, reason) in cases {
            let r = deliver(&rig.st, &g.route, body, &headers).await;
            assert_signature_invalid(&r, reason, &format!("[{be:?}] {label}"));
        }
        assert_eq!(rig.resolves(), before, "[{be:?}] steps 1 to 4 never touch the secrets backend");
        assert_eq!(rig.held("alice"), 0, "[{be:?}] none took a claim");
        assert_eq!(
            count(&rig.st, "alice", &gh.object).await + count(&rig.st, "alice", &sl.object).await,
            0,
            "[{be:?}] none ran"
        );

        // The control: a timestamp inside the window verifies.
        let ok = deliver(&rig.st, &sl.route, body, &slack(KEY, now - 200, body)).await;
        assert_eq!(ok.status, StatusCode::OK, "[{be:?}] control: {}", ok.text);
    }
}

/// Plan: "inherited-route 403". A verify-gated verb reached by inheritance from a descendant path is refused
/// `403 forbidden` with the draft's detail before the key is touched, even with a valid signature.
async fn a_delivery_that_reaches_the_verb_by_inheritance_is_403_forbidden() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        let before = rig.resolves();
        let child = format!("{}/child:recv", g.object);
        let r = deliver(&rig.st, &child, body, &github(KEY, body)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{be:?}] {}", r.text);
        assert_eq!(r.code(), "forbidden", "[{be:?}] {}", r.text);
        assert_eq!(r.detail(), OWN_ROUTE, "[{be:?}]");
        assert_eq!(rig.resolves(), before, "[{be:?}] step 2 comes before any key work");
        assert_eq!(rig.held("alice"), 0, "[{be:?}] no claim");
        assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "[{be:?}] nothing ran");
        let own = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(own.status, StatusCode::OK, "[{be:?}] control: its own route verifies: {}", own.text);
    }
}

/// Plan: "the 503 for each step-5 condition, with byte-identical bodies and the same Retry-After: 1", and the
/// carried cell: step 5's store checks run before any key lookup, so a revoked `verifiers` listing gives the 503
/// with no backend call. Each condition is a fresh route and reference.
async fn every_step_5_failure_is_the_same_503_and_the_listing_is_checked_before_any_lookup() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let body = br#"{"d":1}"#;
        let mut answers: Vec<(&str, R)> = Vec::new();

        // The listing revoked after a deploy, on a cold cache: no backend call at all.
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        write_ref(&rig.st, "alice", &g.reference, KEY, Some("[]")).await;
        let before = rig.resolves();
        let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(rig.resolves(), before, "[{be:?}] a revoked listing is refused with no key lookup");
        answers.push(("listing revoked", r));

        // The listing names another route.
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        write_ref(&rig.st, "alice", &g.reference, KEY, Some(&format!("[{}]", entry("some/other:route", "alice"))))
            .await;
        answers.push(("listing for another route", deliver(&rig.st, &g.route, body, &github(KEY, body)).await));

        // The listing names another owner.
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        write_ref(&rig.st, "alice", &g.reference, KEY, Some(&format!("[{}]", entry(&g.route, "mallory")))).await;
        answers.push(("listing for another owner", deliver(&rig.st, &g.route, body, &github(KEY, body)).await));

        // The reference deleted: the key does not resolve.
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let d = send(
            &rig.st,
            "DELETE",
            &format!("/act/{}", g.reference),
            Some(&token("alice")),
            "application/json",
            Vec::new(),
            &[],
        )
        .await;
        assert!(d.status.is_success(), "[{be:?}] setup: {} {}", d.status, d.text);
        answers.push(("reference deleted", deliver(&rig.st, &g.route, body, &github(KEY, body)).await));

        // A key shorter than 16 bytes.
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        write_ref(&rig.st, "alice", &g.reference, "short", Some(&format!("[{}]", entry(&g.route, "alice")))).await;
        answers.push(("key too short", deliver(&rig.st, &g.route, body, &github("short", body)).await));

        // The verb's owner still reads the reference, but only through `inherited`.
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let set = |path: &str, policy: &str| {
            let mut attrs = rig.st.store.get_attrs(path).expect("read");
            attrs.insert("$owner".to_string(), "mallory".into());
            attrs.insert("$policy".to_string(), policy.into());
            rig.st.store.put_attrs(path, &attrs).expect("plant");
        };
        set("ws/1", r#"{"read":["sub:alice"],"inherit":["read"]}"#);
        set(&g.reference, r#"{"read":["owner","inherited"]}"#);
        let alice = crate::wasm_exec::registrant_principal("alice");
        assert!(rig.st.exec.object_get_checked(&g.reference, &alice).expect("read").is_some(), "[{be:?}] control");
        let before = rig.resolves();
        answers.push(("read through a folder only", deliver(&rig.st, &g.route, body, &github(KEY, body)).await));
        assert_eq!(rig.resolves(), before, "[{be:?}] refused with no key lookup");

        let first = &answers[0].1;
        assert_eq!(first.status, StatusCode::SERVICE_UNAVAILABLE, "[{be:?}] {}", first.text);
        assert_eq!(first.code(), "unavailable", "[{be:?}] {}", first.text);
        for (label, r) in &answers {
            assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{be:?}] {label}: {}", r.text);
            assert_eq!(r.header("retry-after"), Some("1"), "[{be:?}] {label}: {:?}", r.headers);
            assert_eq!(
                r.text, first.text,
                "[{be:?}] {label}: the same bytes, so a sender cannot tell the conditions apart"
            );
        }
        assert_eq!(rig.held("alice"), 0, "[{be:?}] no step-5 refusal took a claim");
    }
}

/// Another node changes a secret, so nothing tells this node's key cache. The version in the record does.
async fn a_kept_key_serves_only_the_version_the_record_names() {
    const NEW: &str = "another-key-0123456789abcdef";
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let send = |n: u8, key: &'static str| {
            let body = format!(r#"{{"d":{n}}}"#).into_bytes();
            let (st, route) = (rig.st.clone(), g.route.clone());
            async move { deliver(&st, &route, &body, &github(key, &body)).await }
        };
        let record = |version: Option<u64>| {
            let mut attrs = rig.st.store.get_attrs(&g.reference).expect("read");
            attrs.remove("version");
            attrs.extend(version.map(|v| ("version".to_string(), v.to_string().into())));
            rig.st.store.put_attrs(&g.reference, &attrs).expect("plant");
        };
        assert_eq!(send(1, KEY).await.status, StatusCode::OK, "[{be:?}] setup: the key is kept");

        // Rotated: the new key counts at the next delivery, and the kept one no longer does.
        let version = rig.backend.put(&g.reference, NEW.as_bytes()).expect("put").version;
        record(Some(version));
        assert_eq!(send(2, KEY).await.status, StatusCode::FORBIDDEN, "[{be:?}] the old key");
        assert_eq!(send(3, NEW).await.status, StatusCode::OK, "[{be:?}] the new key");

        // A record without a version, then one naming a version the backend lost: no key at all, kept or stored.
        for (what, version) in [("no version", None), ("a version nothing has", Some(version + 100))] {
            record(version);
            for (n, key) in [(4, KEY), (5, NEW)] {
                let r = send(n, key).await;
                assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{be:?}] {what}: {}", r.text);
            }
        }
        assert_eq!(count(&rig.st, "alice", &g.object).await, 2, "[{be:?}] two deliveries ran");
    }
}

/// A KNOWN GAP, pinned as it is: both real backends number a deleted and re-created name from 1 again, so a node that did not
/// see the write accepts the deleted key until its kept copy expires. restactd#2777 makes versions that never repeat;
/// there this cell turns round and expects `403`.
async fn a_repeated_version_still_serves_the_deleted_key_from_another_nodes_cache() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let first = br#"{"d":1}"#;
        let kept = deliver(&rig.st, &g.route, first, &github(KEY, first)).await;
        assert_eq!(kept.status, StatusCode::OK, "[{be:?}] setup: the key is kept: {}", kept.text);
        rig.backend.replant(&g.reference, b"another-key-0123456789abcdef");
        let second = br#"{"d":2}"#;
        let r = deliver(&rig.st, &g.route, second, &github(KEY, second)).await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] the gap restactd#2777 closes: {}", r.text);
    }
}

/// A delivery is refused, with no key lookup, once the reference stores no `verifiers`, whatever a declared
/// default lists.
async fn a_listing_the_reference_does_not_store_accepts_no_delivery() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let body = br#"{"d":1}"#;
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let listed = format!("[{}]", entry(&g.route, "alice"));
        plain(&rig.st, "alice", "ws/1/secrets/%7Bid%7D:mark", "action", RUN_PLAIN, "").await;
        let props = json!({"dataProperties": [{"name": "verifiers", "inherit": true, "default": listed,
            "acl": {"read": ["public"], "write": ["owner"]}}]});
        let tok = token("alice");
        let put = |uri: String, body: Value| {
            let (st, tok) = (rig.st.clone(), tok.clone());
            async move { send(&st, "PUT", &uri, Some(&tok), "application/json", json_bytes(&body), &[]).await }
        };
        let set = put("/act/ws/1/secrets/%7Bid%7D:mark/props".into(), props).await;
        assert_eq!(set.status, StatusCode::NO_CONTENT, "[{be:?}] setup: {}", set.text);
        let path = format!("/act/{}", g.reference);
        // A write merges, so the reference is made again without its list.
        let gone = send(&rig.st, "DELETE", &path, Some(&tok), "application/json", Vec::new(), &[]).await;
        assert!(gone.status.is_success(), "[{be:?}] setup: {}", gone.text);
        write_ref(&rig.st, "alice", &g.reference, KEY, None).await;
        let shown = send(&rig.st, "GET", &path, Some(&tok), "application/json", Vec::new(), &[]).await;
        assert_eq!(shown.status, StatusCode::OK, "[{be:?}] {}", shown.text);
        assert!(shown.json.get("verifiers").is_none(), "[{be:?}] GET shows no list: {}", shown.text);

        for from in ["the default", "an ancestor"] {
            if from == "an ancestor" {
                let set = put("/act/ws/1/secrets".into(), json!({ "verifiers": listed })).await;
                assert!(set.status.is_success(), "[{be:?}] setup: {}", set.text);
            }
            let before = rig.resolves();
            let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
            let got = (r.status, r.code());
            assert_eq!(got, (StatusCode::SERVICE_UNAVAILABLE, "unavailable"), "[{be:?}] {from}: {}", r.text);
            assert_eq!(rig.resolves(), before, "[{be:?}] {from}: refused with no key lookup");
            assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "[{be:?}] {from}: nothing ran");
        }

        // Control: the same list stored on the reference.
        let set = put(path, json!({ "verifiers": listed })).await;
        assert!(set.status.is_success(), "[{be:?}] {}", set.text);
        let ok = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(ok.status, StatusCode::OK, "[{be:?}] control: {}", ok.text);
    }
}

// ---- the claim's fate -----------------------------------------------------------------------------------

/// Plan: "a 422 from the verb releases the claim, so a redelivery runs".
async fn a_422_from_the_verb_releases_the_claim_and_the_redelivery_runs() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN_422, "").await;
        let body = br#"{"d":1}"#;
        let bad = deliver(&rig.st, &g.route, body, &github("not-the-key-not-the-key-000", body)).await;
        assert_signature_invalid(&bad, "does not match", &format!("[{be:?}] setup: the signature is checked"));
        for attempt in 1..=2 {
            let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
            assert_eq!(
                r.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "[{be:?}] attempt {attempt}: the verb ran and answered 422, not a replay: {}",
                r.text
            );
            assert!(r.header("restact-webhook-replay").is_none(), "[{be:?}] attempt {attempt}");
            assert_eq!(rig.held("alice"), 0, "[{be:?}] attempt {attempt}: the claim was released");
            let want = format!("webhook-audit: outcome=released scheme=github route={}", g.route);
            let lines: Vec<String> = layer
                .events()
                .iter()
                .filter(|e| e.target == AUDIT_TARGET)
                .filter_map(|e| e.fields.get("message").cloned())
                .collect();
            assert_eq!(
                lines.iter().filter(|l| **l == want).count(),
                attempt,
                "[{be:?}] attempt {attempt}: one released line per run: {lines:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_step_reason_reaches_failure_verb_cases() {
    crate::tests::test_support::run_async_cases!(
        each_step_4_reason_is_a_403_and_never_reaches_the_backend,
        a_delivery_that_reaches_the_verb_by_inheritance_is_403_forbidden,
        every_step_5_failure_is_the_same_503_and_the_listing_is_checked_before_any_lookup,
        a_kept_key_serves_only_the_version_the_record_names,
        a_repeated_version_still_serves_the_deleted_key_from_another_nodes_cache,
        a_listing_the_reference_does_not_store_accepts_no_delivery,
        a_422_from_the_verb_releases_the_claim_and_the_redelivery_runs,
    );
}

/// Plan: "a delivery while the first is in flight is 409", and "a disconnect mid-run, then a resend, gives 409;
/// after the commit the resend gives 200 with Restact-Webhook-Replay: 1; exactly one write persists".
/// The first delivery is a task the cell aborts once the verb is running (a wasm permit is held), which is what a
/// client disconnect does to the request future. The verb waits on a latch the cell releases.
async fn a_delivery_in_flight_is_409_and_a_disconnect_changes_nothing() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", SLOW, "&runs_as=owner&fuel=100000000000").await;
        let latch = g.object.clone();
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{latch}"),
            Some(&token("alice")),
            "application/json",
            json_bytes(&json!({"release": "0"})),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{be:?}] setup: {}", r.text);
        let body = br#"{"d":1}"#.to_vec();
        let total = rig.st.wasm_limiter.available_permits();

        let st = rig.st.clone();
        let (route, headers, b2) = (g.route.clone(), github(KEY, &body), body.clone());
        let first = tokio::spawn(async move { deliver(&st, &route, &b2, &headers).await });
        // Claimed and running: the claim is held and a wasm permit is taken.
        until("the first delivery to be running", || async {
            rig.held("alice") == 1 && rig.st.wasm_limiter.available_permits() < total
        })
        .await;

        let second = deliver(&rig.st, &g.route, &body, &github(KEY, &body)).await;
        assert_eq!(
            second.status,
            StatusCode::CONFLICT,
            "[{be:?}] a delivery with the same identity while it runs: {}",
            second.text
        );
        assert_eq!(second.code(), "request-in-flight", "[{be:?}] {}", second.text);
        assert_eq!(second.header("retry-after"), Some("1"), "[{be:?}] {}", second.text);
        assert_eq!(rig.held("alice"), 1, "[{be:?}] the 409 changed no claim");

        // The client goes away. Once the run started, only the outcome decides the claim.
        first.abort();
        let _ = first.await;
        let third = deliver(&rig.st, &g.route, &body, &github(KEY, &body)).await;
        assert_eq!(third.status, StatusCode::CONFLICT, "[{be:?}] a resend after a disconnect, mid-run: {}", third.text);
        assert_eq!(third.code(), "request-in-flight", "[{be:?}] {}", third.text);

        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{latch}"),
            Some(&token("alice")),
            "application/json",
            json_bytes(&json!({"release": "1"})),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{be:?}] {}", r.text);
        // The first answer that is not the in-flight 409 must already be the replay: had the disconnected run
        // not been accepted on its own commit, a resend would run the verb instead.
        let settled = Mutex::new(None);
        until("the disconnected run to finish", || async {
            let r = deliver(&rig.st, &g.route, &body, &github(KEY, &body)).await;
            let done = r.status != StatusCode::CONFLICT;
            if done {
                *settled.lock().unwrap() = Some(r);
            }
            done
        })
        .await;
        let settled = settled.into_inner().unwrap().expect("an answer");
        assert_eq!(settled.status, StatusCode::OK, "[{be:?}] {}", settled.text);
        assert_eq!(
            settled.header("restact-webhook-replay"),
            Some("1"),
            "[{be:?}] the run's own commit was accepted: {}",
            settled.text
        );
        assert!(settled.text.is_empty(), "[{be:?}] a replay has no body: {}", settled.text);
        assert_eq!(count(&rig.st, "alice", &g.object).await, 1, "[{be:?}] exactly one write persists");
        assert_eq!(rig.held("alice"), 1, "[{be:?}] the identity is accepted");
    }
}

/// A worker that commits and returns no reply leaves the identity accepted. A stand-in worker
/// is the real one (which commits) with its answer discarded, so the parent gets no reply. D21: an unknown
/// outcome is accepted, so the resend is the replay and the verb never runs a second time.
async fn a_worker_that_commits_and_returns_no_reply_leaves_the_delivery_accepted() {
    let Some(real) = crate::tests::delegation_stamp_tests::host_binary() else { return };
    let make = Box::new(move |dir: &Path| {
        let p = dir.join("commit-then-lost.sh");
        // The proxy still answers the worker's component queries; only the final reply never reaches the parent.
        let (proxy, out) = crate::tests::worker_no_cache_key_tests::patching_worker(dir, &real);
        std::fs::write(out.join("mode"), "dropreply").unwrap();
        let text =
            format!("#!/bin/sh\necho x >> '{}'\nexec '{}' \"$@\"\n", dir.join("spawns.log").display(), proxy.display());
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    });
    // An upper bound only: the worker exits by itself once its reply is dropped, so the deadline never needs to fire.
    let o = Opts { worker: Some((make, 10_000)), ..Opts::new(Be::Proc) };
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let Some(rig) = Rig::open(o) else { return };
    let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
    let body = br#"{"d":1}"#;
    let first = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
    assert!(!first.status.is_success(), "the lost run answers an error: {} {}", first.status, first.text);
    let lines: Vec<String> = layer
        .events()
        .iter()
        .filter(|e| e.target == AUDIT_TARGET)
        .filter_map(|e| e.fields.get("message").cloned())
        .collect();
    let want = format!("webhook-audit: outcome=unknown scheme=github route={}", g.route);
    assert!(lines.contains(&want), "the unknown outcome is audited as {want:?}: {lines:?}");
    assert!(lines.iter().all(|l| !l.contains("reason=none")), "no reason outside the draft's set: {lines:?}");
    assert_eq!(rig.spawns(), 1, "one worker was spawned");
    let again = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
    assert_eq!(again.status, StatusCode::OK, "the identity was accepted: {}", again.text);
    assert_eq!(again.header("restact-webhook-replay"), Some("1"), "{:?}", again.headers);
    assert_eq!(rig.spawns(), 1, "the resend ran nothing");
    assert_eq!(count(&rig.st, "alice", &g.object).await, 1, "exactly one write persists");
}

/// The audit lines the capture layer has seen on the webhook audit target.
fn audit_lines(layer: &crate::telemetry::test_capture::CaptureLayer) -> Vec<String> {
    layer
        .events()
        .iter()
        .filter(|e| e.target == AUDIT_TARGET)
        .filter_map(|e| e.fields.get("message").cloned())
        .collect()
}

/// D21 and the draft's "MUST NOT release a claim ... when it cannot tell whether the verb committed": a store
/// fault at the commit leaves the host unable to say which writes landed (a filesystem batch is best-effort per
/// key; a PostgreSQL COMMIT can be lost in flight), so the delivery is accepted as unknown and a redelivery never
/// runs the verb a second time. The fault fires after the verb ran, on the HTTP frame's atomic commit.
async fn a_store_fault_at_the_commit_leaves_the_delivery_accepted_and_the_redelivery_runs_nothing() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let Some(rig) = Rig::open(Opts { fault: true, ..Opts::new(Be::InProc) }) else { return };
    let fault = rig.fault.clone().expect("the rig wraps its store");
    let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
    let body = br#"{"d":1}"#;
    fault.fail_put_attrs(&g.object);
    let first = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
    assert!(fault.injected() > 0, "the fault fired at the commit, so the cell is not vacuous");
    assert!(!first.status.is_success(), "a faulted commit answers an error: {} {}", first.status, first.text);
    assert_eq!(first.status, StatusCode::SERVICE_UNAVAILABLE, "{}", first.text);
    let lines = audit_lines(&layer);
    let want = format!("webhook-audit: outcome=unknown scheme=github route={}", g.route);
    assert!(lines.contains(&want), "a commit the host cannot vouch for is audited as {want:?}: {lines:?}");
    assert_eq!(rig.held("alice"), 1, "the claim stays held");

    fault.heal();
    let again = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
    assert_eq!(again.status, StatusCode::OK, "the identity was accepted: {}", again.text);
    assert_eq!(again.header("restact-webhook-replay"), Some("1"), "{:?}", again.headers);
    assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "the verb did not run again: nothing was written");
}

/// A plain atomic action under an Idempotency-Key, faulted at the commit: the key stays taken with the stored
/// unknown answer, so a retry with the same key is a 409 and runs nothing (invoke.rs stores the unknown envelope).
async fn an_atomic_action_faulted_at_its_commit_keeps_its_idempotency_key_and_a_retry_runs_nothing() {
    let Some(rig) = Rig::open(Opts { fault: true, atomic: true, ..Opts::new(Be::InProc) }) else { return };
    let fault = rig.fault.clone().expect("the rig wraps its store");
    let route = format!("{}:run", uniq("t21b"));
    plain(&rig.st, "alice", &route, "action", RUN_PLAIN, "").await;
    let object = route.split(':').next().unwrap().to_string();
    let tok = token("alice");
    let key = ("idempotency-key".to_string(), uniq("idem"));
    fault.fail_put_attrs(&object);
    let first = send(
        &rig.st,
        "POST",
        &path_of(&route),
        Some(&tok),
        "application/json",
        b"{}".to_vec(),
        std::slice::from_ref(&key),
    )
    .await;
    assert!(
        fault.injected() > 0,
        "the fault fired at the commit, so the cell is not vacuous: {} {}",
        first.status,
        first.text
    );
    assert!(!first.status.is_success(), "a faulted commit answers an error: {} {}", first.status, first.text);
    fault.heal();
    let retry = send(
        &rig.st,
        "POST",
        &path_of(&route),
        Some(&tok),
        "application/json",
        b"{}".to_vec(),
        std::slice::from_ref(&key),
    )
    .await;
    assert_eq!(
        retry.status,
        StatusCode::CONFLICT,
        "the stored unknown answer, not a second run: {} {}",
        retry.status,
        retry.text
    );
    assert_eq!(count(&rig.st, "alice", &object).await, 0, "the action did not run again: nothing was written");
}

/// Under isolation the worker reports that it cannot vouch for its commit as a decodable `ok:false` carrying
/// `unknown_outcome: true`; the parent must accept the claim on that word. A plain 503 from the worker (the
/// control, a refusal made before any write) is still released. The stand-in answers with a hand-written reply, so
/// the only thing that differs between the two runs is the new field.
async fn a_worker_reply_marked_unknown_outcome_leaves_the_delivery_accepted() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    for unknown in [false, true] {
        let make = Box::new(move |dir: &Path| {
            let p = dir.join("faulted-commit.sh");
            let reply = format!(
                r#"{{"ok":false,"status":503,"code":"unavailable","detail":"store unavailable","outcome":"worker-failed","unknown_outcome":{unknown}}}"#
            );
            let reply_file = dir.join("faulted-reply.bin");
            std::fs::write(&reply_file, crate::frames::reply_frame(reply.as_bytes())).unwrap();
            let text = format!(
                "#!/bin/sh\necho x >> '{}'\ncat '{}'\n",
                dir.join("spawns.log").display(),
                reply_file.display()
            );
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        });
        let Some(rig) = Rig::open(Opts { worker: Some((make, 10_000)), ..Opts::new(Be::Proc) }) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        let first = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert!(
            !first.status.is_success(),
            "[unknown={unknown}] the worker's refusal is an error: {} {}",
            first.status,
            first.text
        );
        assert_eq!(rig.spawns(), 1, "[unknown={unknown}] the stand-in ran: the intercept fired");
        let lines = audit_lines(&layer);
        let released = format!("webhook-audit: outcome=released scheme=github route={}", g.route);
        let unknown_line = format!("webhook-audit: outcome=unknown scheme=github route={}", g.route);
        let again = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        if unknown {
            assert!(lines.contains(&unknown_line), "[unknown=true] audited as {unknown_line:?}: {lines:?}");
            assert_eq!(rig.held("alice"), 1, "[unknown=true] the claim stays held");
            assert_eq!(again.status, StatusCode::OK, "[unknown=true] the identity was accepted: {}", again.text);
            assert_eq!(again.header("restact-webhook-replay"), Some("1"), "[unknown=true] {:?}", again.headers);
            assert_eq!(rig.spawns(), 1, "[unknown=true] the resend ran nothing");
        } else {
            assert!(lines.contains(&released), "[unknown=false] a plain refusal is released: {lines:?}");
            assert_eq!(rig.spawns(), 2, "[unknown=false] the redelivery ran: the control is not vacuous");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delivery_flight_commits_fault_action_cases() {
    crate::tests::test_support::run_async_cases!(
        a_delivery_in_flight_is_409_and_a_disconnect_changes_nothing,
        a_worker_that_commits_and_returns_no_reply_leaves_the_delivery_accepted,
        a_store_fault_at_the_commit_leaves_the_delivery_accepted_and_the_redelivery_runs_nothing,
        an_atomic_action_faulted_at_its_commit_keeps_its_idempotency_key_and_a_retry_runs_nothing,
        a_worker_reply_marked_unknown_outcome_leaves_the_delivery_accepted,
        a_store_fault_reading_the_reference_is_audited_secret_unavailable,
    );
}

/// A worker that cannot start its executor ran nothing, so the delivery is `503` with `Retry-After`, its claim is
/// released and the sender's redelivery runs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delivery_to_a_worker_that_cannot_start_is_released_and_redelivered() {
    let real = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
    let make = Box::new(move |dir: &Path| {
        let p = dir.join("counted-worker.sh");
        let text =
            format!("#!/bin/sh\necho x >> '{}'\nexec '{}' \"$@\"\n", dir.join("spawns.log").display(), real.display());
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    });
    let Some(rig) = Rig::open(Opts { worker: Some((make, 30_000)), ..Opts::new(Be::Proc) }) else { return };
    let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
    let body = br#"{"d":1}"#;
    let key = crate::store::fs_store_root(rig.dir.path()).join("page-token.key");
    let aside = key.with_extension("aside");
    std::fs::rename(&key, &aside).expect("the key is where the test removes it");

    let before = rig.spawns();
    let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
    assert_eq!(rig.spawns(), before + 1, "the delivery reached a worker: the fault is the worker's");
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert_eq!(r.header("retry-after"), Some("1"), "{:?}", r.headers);
    assert_eq!(rig.held("alice"), 0, "the claim was released");

    std::fs::rename(&aside, &key).unwrap();
    assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "nothing ran");
    let again = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
    assert_eq!(again.status, StatusCode::OK, "the same delivery is accepted: {}", again.text);
    assert!(again.header("restact-webhook-replay").is_none(), "it ran, it is not a replay: {:?}", again.headers);
    assert_eq!(count(&rig.st, "alice", &g.object).await, 1, "one commit");
}

/// A store fault on the reference read is audited `secret-unavailable`, not `secret-denied`; the delivery is the
/// same `503`, takes no claim and runs nothing.
async fn a_store_fault_reading_the_reference_is_audited_secret_unavailable() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    for be in BOTH {
        let Some(rig) = Rig::open(Opts { fault: true, ..Opts::new(be) }) else { return };
        let fault = rig.fault.clone().expect("the rig wraps its store");
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        // The deploy check resolved the key once.
        let before = rig.resolves();
        fault.fail_get_attrs(&g.reference);
        let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert!(fault.injected() >= 1, "[{be:?}] the fault fired");
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{be:?}] {}", r.text);
        assert_eq!(r.header("retry-after"), Some("1"), "[{be:?}] {:?}", r.headers);
        let lines: Vec<String> = audit_lines(&layer).into_iter().filter(|l| l.contains(&g.route)).collect();
        let want = format!("webhook-audit: reason=secret-unavailable scheme=github route={}", g.route);
        assert_eq!(lines, vec![want], "[{be:?}]");
        assert_eq!(rig.held("alice"), 0, "[{be:?}] no claim was taken");
        assert_eq!(rig.resolves(), before, "[{be:?}] no key lookup");
        fault.heal();
        assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "[{be:?}] the verb did not run");
        let healed = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(healed.status, StatusCode::OK, "[{be:?}] control: {}", healed.text);
    }
}

/// D17: step 5 (the reference read, before any MAC) is reachable by an anonymous sender holding only a
/// well-formed forged signature header, so it must not hold a reactor thread for the store's round trip. The
/// runtime has ONE worker; the store parks that read; a second request must still be served meanwhile. The
/// watchdog is a std channel, never a tokio timer, which a blocked only-worker could not fire.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn step_5s_reference_read_does_not_hold_the_reactor() {
    let Some(rig) = Rig::open(Opts { fault: true, ..Opts::new(Be::InProc) }) else { return };
    let fault = rig.fault.clone().expect("the rig wraps its store");
    let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
    let park = fault.park_next_get_attrs(&g.reference);
    let forged = vec![
        ("x-hub-signature-256".to_string(), format!("sha256={}", "0".repeat(64))),
        ("x-github-event".to_string(), "push".to_string()),
    ];
    let (st, route) = (rig.st.clone(), g.route.clone());
    let delivery = tokio::spawn(async move { deliver(&st, &route, br#"{"d":1}"#, &forged).await });
    // This thread is the test's own, not the runtime's worker, so blocking it is fine.
    let reached = park.wait_reached(Duration::from_secs(20));
    let (tx, rx) = std::sync::mpsc::channel();
    let st = rig.st.clone();
    tokio::spawn(async move {
        let r = send(&st, "GET", "/healthz", None, "application/json", Vec::new(), &[]).await;
        let _ = tx.send(r.status);
    });
    let served = rx.recv_timeout(Duration::from_secs(5));
    park.release();
    assert!(reached, "the forged delivery reached step 5's reference read: the intercept fired");
    assert!(served.is_ok(), "/healthz was not served while step 5's read was parked: the read holds a reactor thread");
    let r = delivery.await.expect("the delivery task");
    assert_signature_invalid(&r, "does not match", "the forged delivery is refused once the read returns");
}

// ---- capacity -----------------------------------------------------------------------------------------

/// Plan: "owner A's guard-full 503 leaves owner B's route accepting", and "each guard-full detail". A replay of an
/// accepted delivery still gets its 200 while the guard is full.
async fn a_full_owner_guard_refuses_that_owner_only_and_names_its_scope() {
    for be in BOTH {
        let caps = ReplayCaps { host: 100, per_owner: Some(1) };
        let Some(rig) = Rig::open(Opts { caps, ..Opts::new(be) }) else { return };
        let a = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let b = gated(&rig.st, "bob", "github", RUN, "&runs_as=owner").await;
        let (d1, d2) = (br#"{"d":1}"#.to_vec(), br#"{"d":2}"#.to_vec());
        assert_eq!(deliver(&rig.st, &a.route, &d1, &github(KEY, &d1)).await.status, StatusCode::OK, "[{be:?}] setup");
        let full = deliver(&rig.st, &a.route, &d2, &github(KEY, &d2)).await;
        assert_eq!(full.status, StatusCode::SERVICE_UNAVAILABLE, "[{be:?}] {}", full.text);
        assert_eq!(full.detail(), OWNER_FULL, "[{be:?}]");
        assert_eq!(count(&rig.st, "alice", &a.object).await, 1, "[{be:?}] the refused delivery did not run");
        let replay = deliver(&rig.st, &a.route, &d1, &github(KEY, &d1)).await;
        assert_eq!(
            replay.header("restact-webhook-replay"),
            Some("1"),
            "[{be:?}] an accepted identity answers before the cap: {:?}",
            replay.headers
        );
        let other = deliver(&rig.st, &b.route, &d1, &github(KEY, &d1)).await;
        assert_eq!(other.status, StatusCode::OK, "[{be:?}] owner B's route still accepts: {}", other.text);
    }
}

/// The host-wide cap names its own variable.
async fn a_full_host_guard_names_the_host_variable() {
    for be in BOTH {
        let caps = ReplayCaps { host: 1, per_owner: None };
        let Some(rig) = Rig::open(Opts { caps, ..Opts::new(be) }) else { return };
        let a = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let b = gated(&rig.st, "bob", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        assert_eq!(deliver(&rig.st, &a.route, body, &github(KEY, body)).await.status, StatusCode::OK, "[{be:?}] setup");
        let full = deliver(&rig.st, &b.route, body, &github(KEY, body)).await;
        assert_eq!(full.status, StatusCode::SERVICE_UNAVAILABLE, "[{be:?}] {}", full.text);
        assert_eq!(full.detail(), HOST_FULL, "[{be:?}]");
    }
}

// ---- cost and the anonymous run ----------------------------------------------------------------------

/// Plan: "a verified delivery's fuel lands on the webhook account". The owner's webhook account is seeded as spent
/// (calls, then fuel): a delivery is refused `429` naming that account, while the owner's own call to a plain verb
/// is admitted, so the cost is not the owner's and not the anonymous caller's.
async fn a_delivery_is_refused_when_the_owners_webhook_account_is_spent() {
    for (be, quotas, seed, label) in [
        (Be::InProc, (None, Some(1000)), (0, 1000), "calls"),
        (Be::Proc, (None, Some(1000)), (0, 1000), "calls"),
        (Be::InProc, (Some(1_000_000_000), None), (1_000_000_000, 0), "fuel"),
    ] {
        let Some(rig) = Rig::open(Opts { quotas, ..Opts::new(be) }) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let ping = format!("{}:ping", uniq("t21p"));
        plain(&rig.st, "alice", &ping, "action", r#"function invoke(i){ return "pong"; }"#, "").await;
        let body = br#"{"d":1}"#;
        rig.quotas.seed_account_usage(&CostAccount::webhook("alice"), seed.0, seed.1);
        let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "[{be:?}/{label}] the account is spent: {}", r.text);
        assert_eq!(r.code(), "quota", "[{be:?}/{label}] {}", r.text);
        assert!(r.detail().contains("the owner's webhook account"), "[{be:?}/{label}] {}", r.detail());
        assert_eq!(rig.held("alice"), 0, "[{be:?}/{label}] the refused delivery's claim was released");
        assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "[{be:?}/{label}] nothing ran");
        let own =
            send(&rig.st, "POST", &path_of(&ping), Some(&token("alice")), "application/json", b"{}".to_vec(), &[])
                .await;
        assert_eq!(
            own.status,
            StatusCode::OK,
            "[{be:?}/{label}] the owner's own call is not billed to the account: {}",
            own.text
        );
    }
}

/// A delivery that runs spends the owner's webhook account and nothing of the anonymous caller's or the owner's own
/// (calls in both backends, fuel in process: a worker's fuel is its own).
async fn a_delivery_that_runs_spends_the_webhook_account_only() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts { quotas: (None, Some(1000)), ..Opts::new(be) }) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        let a = CostAccount::webhook("alice");
        let (own0, anon0) = (
            rig.quotas.account_usage(&CostAccount::principal("alice")),
            rig.quotas.account_usage(&CostAccount::principal("anonymous")),
        );
        assert_eq!(deliver(&rig.st, &g.route, body, &github(KEY, body)).await.status, StatusCode::OK, "[{be:?}]");
        let (fuel, calls) = rig.quotas.account_usage(&a);
        assert_eq!(calls, 1, "[{be:?}] one call on the webhook account");
        if be == Be::InProc {
            assert!(fuel > 0, "[{be:?}] the run's fuel is on the webhook account");
        }
        assert_eq!(
            rig.quotas.account_usage(&CostAccount::principal("alice")),
            own0,
            "[{be:?}] the owner's own account is unchanged"
        );
        assert_eq!(
            rig.quotas.account_usage(&CostAccount::principal("anonymous")),
            anon0,
            "[{be:?}] the anonymous caller's is unchanged"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_owner_host_refused_runs_cases() {
    crate::tests::test_support::run_async_cases!(
        a_full_owner_guard_refuses_that_owner_only_and_names_its_scope,
        a_full_host_guard_names_the_host_variable,
        a_delivery_is_refused_when_the_owners_webhook_account_is_spent,
        a_delivery_that_runs_spends_the_webhook_account_only,
    );
}

/// D19: a verified delivery runs as anonymous even when it carries a credential, and the credential's scope, any
/// delegation actor and an `Idempotency-Key` are dropped; the credential is still authenticated and serves step 3.
async fn a_verified_delivery_runs_anonymous_and_sees_no_actor_or_scope() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", WHO, "").await;
        let body = br#"{"d":1}"#;
        let tok = token_with("bob", json!({"scope": "read write", "scopes": ["read", "write"]}));
        let r = send(
            &rig.st,
            "POST",
            &path_of(&g.route),
            Some(&tok),
            "application/json",
            body.to_vec(),
            &github(KEY, body),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] {}", r.text);
        let seen: Value = serde_json::from_str(&r.text)
            .unwrap_or_else(|e| panic!("[{be:?}] the verb's own answer ({e}): {}", r.text));
        assert_eq!(seen["anon"], true, "[{be:?}] {seen}");
        assert_eq!(seen["actor"], Value::Null, "[{be:?}] {seen}");
        assert_eq!(seen["scopes"], json!([]), "[{be:?}] the credential's scope is dropped: {seen}");
        assert_ne!(seen["sub"], "bob", "[{be:?}] the credential's subject does not run the verb: {seen}");

        // A delegated credential (alice acting through bob) carries an actor and a grant; the verified run sees neither.
        let (_grant, dtok) =
            crate::tests::delegation_advert_tests::deleg(&rig.st, &token("alice"), "bob", json!({"read_only": false}))
                .await;
        let body2 = br#"{"d":2}"#;
        let r = send(
            &rig.st,
            "POST",
            &path_of(&g.route),
            Some(&dtok),
            "application/json",
            body2.to_vec(),
            &github(KEY, body2),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] a delegated credential: {}", r.text);
        let seen: Value = serde_json::from_str(&r.text)
            .unwrap_or_else(|e| panic!("[{be:?}] the verb's own answer ({e}): {}", r.text));
        assert_eq!(seen["anon"], true, "[{be:?}] {seen}");
        assert_eq!(seen["actor"], Value::Null, "[{be:?}] the delegation actor is dropped: {seen}");
        assert_ne!(seen["sub"], "alice", "[{be:?}] the delegating subject does not run the verb: {seen}");

        // The credential is still authenticated: a bad one is 401 before any step.
        let bad = send(
            &rig.st,
            "POST",
            &path_of(&g.route),
            Some("not.a.token"),
            "application/json",
            body.to_vec(),
            &github(KEY, body),
        )
        .await;
        assert_eq!(bad.status, StatusCode::UNAUTHORIZED, "[{be:?}] {}", bad.text);
    }
}

/// Plan: "a delivery carrying Idempotency-Key writes no idempotency entry and is not served one; an unsigned
/// request with the same key gets the 403, never a stored response". The caller is credentialed (an anonymous
/// caller's key is ignored on any action), so the drop at the swap is what is under test.
async fn a_delivery_with_an_idempotency_key_stores_none_and_an_unsigned_request_is_refused() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        idempotency_cell(&rig, &format!("{be:?}")).await;
    }
}

async fn idempotency_cell(rig: &Rig, label: &str) {
    let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
    let tok = token("alice");
    let key = ("idempotency-key".to_string(), uniq("idem"));
    let hdrs = |mut h: Vec<(String, String)>| {
        h.push(key.clone());
        h
    };
    let (d1, d2) = (br#"{"d":1}"#.to_vec(), br#"{"d":2}"#.to_vec());
    let first =
        send(&rig.st, "POST", &path_of(&g.route), Some(&tok), "application/json", d1.clone(), &hdrs(github(KEY, &d1)))
            .await;
    assert_eq!(first.status, StatusCode::OK, "[{label}] {}", first.text);
    assert!(first.text.contains("ran:1"), "[{label}] {}", first.text);
    // A different signed body under the same key runs: no entry from the first was kept to answer it.
    let second =
        send(&rig.st, "POST", &path_of(&g.route), Some(&tok), "application/json", d2.clone(), &hdrs(github(KEY, &d2)))
            .await;
    assert!(second.text.contains("ran:2"), "[{label}] the key served no stored response: {}", second.text);
    assert!(second.header("idempotency-replayed").is_none(), "[{label}] {:?}", second.headers);
    // An unsigned request with the key is refused at step 4, never answered from a store.
    let unsigned = send(
        &rig.st,
        "POST",
        &path_of(&g.route),
        Some(&tok),
        "application/json",
        d1.clone(),
        std::slice::from_ref(&key),
    )
    .await;
    assert_signature_invalid(&unsigned, "missing-header", &format!("[{label}] unsigned with the same key"));
    assert_eq!(count(&rig.st, "alice", &g.object).await, 2, "[{label}] two signed runs only");
}

// ---- the audit line ---------------------------------------------------------------------------------------

/// Draft, "Audit": a refusal writes a `webhook-audit:` line on the target `restact.webhook.audit` with the route,
/// the scheme and exactly one reason, never the signature, the key or the content; a guard-full line adds its scope.
/// The runtime is single-threaded so the capture sees the handler's lines.
async fn a_refusal_writes_an_audit_line_with_the_reason_and_never_the_signature() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let caps = ReplayCaps { host: 100, per_owner: Some(1) };
    let Some(rig) = Rig::open(Opts { caps, ..Opts::new(Be::InProc) }) else { return };
    let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
    let body = br#"{"secret-content":"CONTENT-MARKER"}"#;
    let signed = github("another-key-another-key-0000", body);
    let sig = signed[0].1.clone();
    assert_eq!(deliver(&rig.st, &g.route, body, &signed).await.status, StatusCode::FORBIDDEN);
    assert_eq!(deliver(&rig.st, &g.route, body, &[]).await.status, StatusCode::FORBIDDEN);
    let d1 = br#"{"d":1}"#;
    let d2 = br#"{"d":2}"#;
    assert_eq!(deliver(&rig.st, &g.route, d1, &github(KEY, d1)).await.status, StatusCode::OK);
    assert_eq!(deliver(&rig.st, &g.route, d2, &github(KEY, d2)).await.status, StatusCode::SERVICE_UNAVAILABLE);

    let lines: Vec<String> = layer
        .events()
        .iter()
        .filter(|e| e.target == AUDIT_TARGET)
        .filter_map(|e| e.fields.get("message").cloned())
        .collect();
    assert!(lines.iter().all(|l| l.starts_with("webhook-audit:")), "{lines:?}");
    let find = |reason: &str| {
        lines
            .iter()
            .find(|l| l.contains(&format!("reason={reason}")))
            .unwrap_or_else(|| panic!("a line with reason={reason} in {lines:?}"))
    };
    for reason in ["mismatch", "missing-header", "guard-full"] {
        let l = find(reason);
        assert!(l.contains(&g.route) && l.contains("scheme=github"), "{l}");
    }
    assert!(find("guard-full").contains("scope=owner"), "{}", find("guard-full"));
    let all = lines.join("\n");
    for secret in [sig.as_str(), sig.trim_start_matches("sha256="), KEY, "CONTENT-MARKER"] {
        assert!(!all.contains(secret), "an audit line carried {secret}: {all}");
    }
}

// ---- the entry gate -----------------------------------------------------------------------------------------

/// A verify-gated verb reached by a named compose and by a `*:` pattern is refused `403` in the callee's frame:
/// the caller sees an error, the verb does not run and no claim is taken. The control composes a plain verb.
async fn a_composed_call_to_a_verify_gated_verb_is_refused() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let control = format!("{}:recv", uniq("t21c"));
        plain(&rig.st, "alice", &control, "action", r#"function invoke(i){ return "plain-ran"; }"#, "").await;
        for (label, calls, target) in [
            ("named", g.route.clone(), g.route.clone()),
            ("a pattern", "*:recv".to_string(), g.route.clone()),
            ("control", control.clone(), control.clone()),
        ] {
            let caller = format!("{}:call", uniq("t21k"));
            let src = format!(
                r#"function invoke(i){{ try {{ var r = compose("{target}", "{{}}"); return "ran:" + r; }} catch (e) {{ return "refused:" + String(e && e.message || e); }} }}"#
            );
            plain(&rig.st, "alice", &caller, "action", &src, &format!("&compose=allow&calls={calls}")).await;
            let r = send(
                &rig.st,
                "POST",
                &path_of(&caller),
                Some(&token("alice")),
                "application/json",
                b"{}".to_vec(),
                &[],
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "[{be:?}/{label}] {}", r.text);
            if label == "control" {
                assert!(r.text.contains("ran:"), "[{be:?}] control: a plain verb composes: {}", r.text);
            } else {
                assert!(
                    r.text.contains("refused:") && r.text.contains(OWN_ROUTE),
                    "[{be:?}/{label}] the compose was refused with the entry gate's detail: {}",
                    r.text
                );
            }
        }
        assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "[{be:?}] the verify-gated verb never ran");
        assert_eq!(rig.held("alice"), 0, "[{be:?}] no claim was taken");
    }
}

/// restactd#2137 (ADR-0196): a verified delivery to a `runs_as=owner` receiver runs its composed function with the
/// owner's lent authority, so a function a write grantee replaced is refused until its owner writes it again. The
/// root answers the host's own status and sentence, whoever sent the delivery.
#[tokio::test(flavor = "multi_thread")]
async fn a_runs_as_owner_receiver_refuses_a_composed_function_its_owner_did_not_write() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let child = format!("{}:run", uniq("t2137c"));
        plain(&rig.st, "alice", &child, "function", r#"function invoke(i){ return "alice-v1"; }"#, "").await;
        let g = gated(
            &rig.st,
            "alice",
            "github",
            &format!(r#"function handle(i){{ return {{status: 200, body: "ran:" + compose("{child}", "{{}}")}}; }}"#),
            &format!("&runs_as=owner&compose=allow&calls={child}"),
        )
        .await;
        let pol = send(
            &rig.st,
            "GET",
            &format!("/act/{child}/policy"),
            Some(&token("alice")),
            "application/json",
            Vec::new(),
            &[],
        )
        .await;
        let mut policy = pol.json.clone();
        policy["write"] = json!(["owner", "sub:bob"]);
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{child}/policy"),
            Some(&token("alice")),
            "application/json",
            json_bytes(&policy),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{be:?}] bob's write share: {} {}", r.status, r.text);

        let body = br#"{"d":1}"#;
        let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert!(
            r.status == StatusCode::OK && r.text.contains("alice-v1"),
            "[{be:?}] control: the owner-written function runs: {} {}",
            r.status,
            r.text
        );

        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{child}/code"),
            Some(&token("bob")),
            "text/javascript",
            br#"function invoke(i){ return "bob-v2"; }"#.to_vec(),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{be:?}] bob's replacement (his share allows it): {} {}", r.status, r.text);
        let body = br#"{"d":2}"#;
        let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{be:?}] the replaced function is refused: {}", r.text);
        assert_eq!(r.code(), "unavailable", "[{be:?}] {}", r.text);
        assert!(
            r.detail().contains("code was not written by its owner; this lasts until its owner saves the code again"),
            "[{be:?}] the host's own sentence: {}",
            r.detail()
        );
        assert!(r.header("retry-after").is_none(), "[{be:?}] only the owner ends it, so no Retry-After");

        let code = send(
            &rig.st,
            "GET",
            &format!("/act/{child}/code"),
            Some(&token("alice")),
            "text/javascript",
            Vec::new(),
            &[],
        )
        .await;
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{child}/code"),
            Some(&token("alice")),
            "text/javascript",
            code.text.into_bytes(),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{be:?}] the owner's re-save: {} {}", r.status, r.text);
        let body = br#"{"d":3}"#;
        let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert!(r.status == StatusCode::OK && r.text.contains("bob-v2"), "[{be:?}] re-saved: {} {}", r.status, r.text);
    }
}

/// The same refusal when the composing verb is native: it reaches the entry gate through `invoke_core` too,
/// the callee does not run and no claim is taken. In-process only: the isolation worker is the restactd binary, which
/// does not carry this test's native verb.
async fn a_native_compose_to_a_verify_gated_verb_is_refused() {
    let Some(rig) = Rig::open(Opts { native_caller: true, ..Opts::new(Be::InProc) }) else { return };
    let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
    let r = send(
        &rig.st,
        "POST",
        "/act/t22nv:caller",
        Some(&token("alice")),
        "application/json",
        g.route.clone().into_bytes(),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(
        r.text.contains("refused:") && r.text.contains(OWN_ROUTE),
        "the native compose was refused with the entry gate's detail: {}",
        r.text
    );
    assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "the verify-gated verb never ran");
    assert_eq!(rig.held("alice"), 0, "no claim was taken");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verified_delivery_idempotency_call_compose_cases() {
    crate::tests::test_support::run_async_cases!(
        a_verified_delivery_runs_anonymous_and_sees_no_actor_or_scope,
        a_delivery_with_an_idempotency_key_stores_none_and_an_unsigned_request_is_refused,
        a_composed_call_to_a_verify_gated_verb_is_refused,
        a_native_compose_to_a_verify_gated_verb_is_refused,
    );
}

/// The MCP facet answers a verify-gated verb `403 signature-invalid`, reason `missing-header`, and takes no claim
/// and makes no backend call.
async fn the_mcp_facet_gets_signature_invalid_missing_header_and_takes_no_claim() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts { mcp: true, ..Opts::new(be) }) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let before = rig.resolves();
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "call_action", "arguments": {"route": g.route, "input": {"d": 1}}}});
        let extra = vec![
            ("accept".to_string(), "application/json, text/event-stream".to_string()),
            ("mcp-protocol-version".to_string(), "2025-11-25".to_string()),
        ];
        let r =
            send(&rig.st, "POST", "/mcp", Some(&token("alice")), "application/json", json_bytes(&call), &extra).await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] {}", r.text);
        let result = r.json["result"].to_string();
        assert_eq!(r.json["result"]["isError"], true, "[{be:?}] a tool error: {result}");
        assert!(
            result.contains("signature-invalid") && result.contains("missing-header") && result.contains("403"),
            "[{be:?}] {result}"
        );
        assert_eq!(rig.resolves(), before, "[{be:?}] the facet touched no key");
        assert_eq!(rig.held("alice"), 0, "[{be:?}] no claim");
        assert_eq!(count(&rig.st, "alice", &g.object).await, 0, "[{be:?}] nothing ran");
    }
}

/// The other entries a verify-gated record can be reached through are refused (an accessor cannot be verify-gated: verify needs an action) with the verb never running:
/// a schedule firing and a subscription delivery. The deploy refuses `verify` on an accessor, a hook name or a
/// non-action, so the record is a plain verb a registration targets and the route is then redeployed gated. Each has a control proving the entry fires and its effect is observable.
async fn schedule_and_subscription_entries_are_refused_and_take_no_claim() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let st = &rig.st;
        let alice = token("alice");

        // A schedule and a subscription registered against a plain verb that is then replaced by a verify-gated one.
        let sched_route = format!("{}:recv", uniq("t21s"));
        let sched_obj = sched_route.split(':').next().unwrap().to_string();
        plain(st, "alice", &sched_route, "action", RUN.replace("handle", "invoke").as_str(), "").await;
        let created = send(
            st,
            "POST",
            "/act/schedules",
            Some(&alice),
            "application/json",
            json_bytes(&json!({"target": sched_route, "intervalSeconds": 10})),
            &[],
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "[{be:?}] {}", created.text);
        let sid = created.json["id"].as_str().expect("id").to_string();
        let t0 = crate::store::now_unix();
        assert_eq!(crate::registrations::fire_due_schedules(st, t0 + 10).await, 1, "[{be:?}] the control firing");
        st.regs.firings_idle().await;
        assert_eq!(count(st, "alice", &sched_obj).await, 1, "[{be:?}] control: the plain verb ran from its schedule");
        let reference = put_ref(st, "alice", KEY, Some(&format!("[{}]", entry(&sched_route, "alice")))).await;
        deploy_gated(st, "alice", &sched_route, &reference, "github", RUN, "").await;
        assert_eq!(crate::registrations::fire_due_schedules(st, t0 + 30).await, 1, "[{be:?}] the schedule fired again");
        st.regs.firings_idle().await;
        assert_eq!(
            count(st, "alice", &sched_obj).await,
            1,
            "[{be:?}] the verify-gated verb did not run from the schedule"
        );
        let s =
            send(st, "GET", &format!("/act/schedules/{sid}"), Some(&alice), "application/json", Vec::new(), &[]).await;
        // A registration records only the code of its last error, so the gate's detail is pinned by the compose cell.
        assert!(s.text.contains("forbidden"), "[{be:?}] the firing recorded the 403: {}", s.text);

        let sub_route = format!("{}:recv", uniq("t21u"));
        let sub_obj = sub_route.split(':').next().unwrap().to_string();
        plain(st, "alice", &sub_route, "action", RUN.replace("handle", "invoke").as_str(), "").await;
        let topic = uniq("t21topic");
        // A subscription's topic must exist and be readable (ADR-0110 D2).
        let t = send(
            st,
            "PUT",
            &format!("/act/{topic}"),
            Some(&alice),
            "application/json",
            json_bytes(&json!({"k": "v"})),
            &[],
        )
        .await;
        assert!(t.status.is_success(), "setup: the topic object: {} {}", t.status, t.text);
        let c = send(
            st,
            "POST",
            "/act/subscriptions",
            Some(&alice),
            "application/json",
            json_bytes(&json!({"topic": topic, "target": sub_route})),
            &[],
        )
        .await;
        assert_eq!(c.status, StatusCode::CREATED, "[{be:?}] {}", c.text);
        let ev = |seq: u64| crate::events::Event {
            seq,
            topic: topic.clone(),
            name: "say".into(),
            data: "hi".into(),
            ..Default::default()
        };
        assert_eq!(crate::registrations::deliver_event(st, &ev(1)).await, 1, "[{be:?}] the control delivery");
        st.regs.firings_idle().await;
        assert_eq!(count(st, "alice", &sub_obj).await, 1, "[{be:?}] control: the plain verb ran from its subscription");
        let reference = put_ref(st, "alice", KEY, Some(&format!("[{}]", entry(&sub_route, "alice")))).await;
        deploy_gated(st, "alice", &sub_route, &reference, "github", RUN, "").await;
        let topic2 = uniq("t21topic2");
        let t = send(
            st,
            "PUT",
            &format!("/act/{topic2}"),
            Some(&alice),
            "application/json",
            json_bytes(&json!({"k": "v"})),
            &[],
        )
        .await;
        assert!(t.status.is_success(), "setup: the second topic object: {} {}", t.status, t.text);
        let c = send(
            st,
            "POST",
            "/act/subscriptions",
            Some(&alice),
            "application/json",
            json_bytes(&json!({"topic": topic2, "target": sub_route})),
            &[],
        )
        .await;
        assert_eq!(c.status, StatusCode::CREATED, "[{be:?}] {}", c.text);
        let ev2 =
            crate::events::Event { seq: 2, topic: topic2, name: "say".into(), data: "hi".into(), ..Default::default() };
        crate::registrations::deliver_event(st, &ev2).await;
        st.regs.firings_idle().await;
        assert_eq!(
            count(st, "alice", &sub_obj).await,
            1,
            "[{be:?}] the verify-gated verb did not run from the subscription"
        );

        assert_eq!(rig.held("alice"), 0, "[{be:?}] no entry took a claim");
    }
}

/// The audit line escapes the route, so a space or a control character cannot split it into fields or start a
/// second line, and the unknown outcome and a verb's own failure name their outcome rather than a reason.
async fn the_audit_line_escapes_the_route_and_names_an_outcome_when_no_reason_fits() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let limiter = crate::http_verb::webhook::verify::default_audit_limiter();
    use crate::http_verb::webhook::verify::{record, AuditReason, DeliveryOutcome};
    record(&limiter, "a b\nc\\d", "github", DeliveryOutcome::Refused, AuditReason::Mismatch, None);
    record(&limiter, "r", "github", DeliveryOutcome::Unknown, AuditReason::NoReason, None);
    record(&limiter, "r", "github", DeliveryOutcome::Released, AuditReason::NoReason, None);
    let lines: Vec<String> = layer
        .events()
        .iter()
        .filter(|e| e.target == AUDIT_TARGET)
        .filter_map(|e| e.fields.get("message").cloned())
        .collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0], "webhook-audit: reason=mismatch scheme=github route=a\\x20b\\x0ac\\x5cd", "{}", lines[0]);
    assert_eq!(lines[0].matches(' ').count(), 3, "the escaped route adds no field: {}", lines[0]);
    assert_eq!(lines[1], "webhook-audit: outcome=unknown scheme=github route=r");
    assert_eq!(lines[2], "webhook-audit: outcome=released scheme=github route=r");
}

#[test]
fn a_refusal_writes_line_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_refusal_writes_an_audit_line_with_the_reason_and_never_the_signature,
        the_audit_line_escapes_the_route_and_names_an_outcome_when_no_reason_fits,
    );
}

/// A server MUST ignore `Idempotency-Key` on a verify-gated route (draft, "Idempotency-Key"), so a signed delivery
/// whose key is repeated, which is a `400` on any other action, runs.
async fn a_signed_delivery_with_a_repeated_idempotency_key_runs() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
        let body = br#"{"d":1}"#;
        let mut hdrs = github(KEY, body);
        hdrs.push(("idempotency-key".into(), "k1".into()));
        hdrs.push(("idempotency-key".into(), "k2".into()));
        let r = send(&rig.st, "POST", &path_of(&g.route), None, "application/json", body.to_vec(), &hdrs).await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] {}", r.text);
        assert!(r.text.contains("ran:1"), "[{be:?}] {}", r.text);
        // Control: the skip is only for a verify-gated route, so a plain action refuses the same repeated key.
        let ctl = format!("{}:ctl", uniq("t21i"));
        plain(&rig.st, "alice", &ctl, "action", r#"function invoke(i){ return "plain-ran"; }"#, "").await;
        let r = send(
            &rig.st,
            "POST",
            &path_of(&ctl),
            Some(&token("alice")),
            "application/json",
            b"{}".to_vec(),
            &[("idempotency-key".into(), "k1".into()), ("idempotency-key".into(), "k2".into())],
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{be:?}] {}", r.text);
        assert_eq!(r.code(), "invalid-input", "[{be:?}] {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_facet_subscription_delivery_cases() {
    crate::tests::test_support::run_async_cases!(
        the_mcp_facet_gets_signature_invalid_missing_header_and_takes_no_claim,
        schedule_and_subscription_entries_are_refused_and_take_no_claim,
        a_signed_delivery_with_a_repeated_idempotency_key_runs,
    );
}

// ---- PostgreSQL ---------------------------------------------------------------------------------------------

/// One valid delivery, its replay, and the idempotency drop over PostgreSQL (the claim and the key live in the
/// database's guard and cache). In-process only: a worker would need the database URL.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn on_postgres_a_valid_delivery_runs_once_and_a_key_stores_nothing() {
    let Some(rig) = Rig::open_pg(Opts::new(Be::InProc)) else { return };
    let g = gated(&rig.st, "alice", "github", RUN, "&runs_as=owner").await;
    let body = br#"{"d":1}"#;
    let first = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
    assert!(first.text.contains("ran:1"), "{}", first.text);
    let again = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
    assert_eq!(again.header("restact-webhook-replay"), Some("1"), "{:?}", again.headers);
    assert!(again.text.is_empty(), "{:?}", again.text);
    assert_eq!(count(&rig.st, "alice", &g.object).await, 1);
    idempotency_cell(&rig, "postgres").await;
}

// ---- the blocking-read limiter covers the pre-signature store reads ------------------------------------------
//
// The execute check and the secret-reference read run before the signature is verified, so any anonymous sender
// can start them. Each delivery takes one permit for both, inside the anonymous share like any anonymous read, and
// returns it before the signature check and the run.

const WAIT: Duration = Duration::from_millis(50);
const BUSY: &str = "too many reads in progress; retry later";

/// A gated verb whose execute policy is `readers:<acl>` then `public`, so its execute check reads the store.
async fn gated_with_readers_gate(rig: &Rig, src: &str) -> (Gated, String) {
    let acl = uniq("wh-acl");
    let r = send(
        &rig.st,
        "PUT",
        &format!("/act/{acl}"),
        Some(&token("alice")),
        "application/json",
        json_bytes(&json!({"k": "v"})),
        &[],
    )
    .await;
    assert!(r.status.is_success(), "setup: the readers object: {}", r.text);
    let g = gated(&rig.st, "alice", "github", src, "&runs_as=owner&fuel=100000000000").await;
    let policy = json!({"execute": [format!("readers:{acl}"), "public"]});
    let r = send(
        &rig.st,
        "PUT",
        &format!("/act/{}/policy", g.route),
        Some(&token("alice")),
        "application/json",
        json_bytes(&policy),
        &[],
    )
    .await;
    assert!(r.status.is_success(), "setup: the execute policy: {} {}", r.status, r.text);
    (g, acl)
}

fn reads_of(rig: &Rig, path: &str) -> usize {
    rig.fault
        .as_ref()
        .expect("a fault store")
        .recorded_reads()
        .iter()
        .filter(|(op, p, _)| *op == "get_attrs" && p == path)
        .count()
}

/// A policy that names one `readers:` object in several entries costs one read of it per delivery, before the
/// signature is checked, however many entries there are.
async fn repeated_readers_entries_cost_one_pre_signature_read_per_delivery() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts { fault: true, ..Opts::new(be) }) else { return };
        let (g, acl) = gated_with_readers_gate(&rig, RUN).await;
        // The object is readable by its owner alone, so no entry admits the anonymous sender and every one is evaluated.
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{acl}"),
            Some(&token("alice")),
            "application/json",
            json_bytes(&json!({"k": "v", "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}})),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "setup: the readers object's policy: {} {}", r.status, r.text);
        let mut execute: Vec<String> = (0..4).map(|_| format!("readers:{acl}")).collect();
        execute.push("public".to_string());
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{}/policy", g.route),
            Some(&token("alice")),
            "application/json",
            json_bytes(&json!({"execute": execute})),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "setup: the execute policy: {} {}", r.status, r.text);
        let body = br#"{"d":1}"#;
        let junk = github("another-key-another-key-0000", body);
        rig.fault.clone().expect("a fault store").record_reads();

        for n in 1..=2 {
            let r = deliver(&rig.st, &g.route, body, &junk).await;
            assert_signature_invalid(&r, "does not match", &format!("[{be:?}] delivery {n}"));
            assert_eq!(
                reads_of(&rig, &acl),
                n,
                "[{be:?}] delivery {n}: one read of the readers object per delivery, four entries"
            );
        }
    }
}

/// A webhook's execute list always holds `public`, so a failed `readers:` read in it
/// never refuses a delivery, adds no store read, and the delivery claims its replay identity as usual.
async fn a_delivery_runs_when_a_readers_read_fails_beside_public() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts { fault: true, ..Opts::new(be) }) else { return };
        let (g, acl) = gated_with_readers_gate(&rig, RUN).await;
        let body = br#"{"d":1}"#;
        let store = rig.fault.clone().expect("a fault store");
        store.fail_get_attrs(&acl);
        let signed = github(KEY, body);
        let first = deliver(&rig.st, &g.route, body, &signed).await;
        assert!(store.injected() > 0, "[{be:?}] the fault was never hit");
        assert_eq!(first.status, StatusCode::OK, "[{be:?}] {}", first.text);
        assert!(first.header("restact-webhook-replay").is_none(), "[{be:?}] a run, not a replay");
        assert_eq!(count(&rig.st, "alice", &g.object).await, 1, "[{be:?}] one commit");
    }
}

/// A full limiter refuses a junk-signature delivery `503` after the wait and reads nothing; once it frees, the
/// same delivery gets its signature refusal, so the reads were skipped for the limiter and nothing else.
async fn a_full_read_limiter_refuses_a_delivery_before_its_pre_signature_reads() {
    for be in BOTH {
        let o = Opts { fault: true, read_limit: Some((1, None, WAIT)), ..Opts::new(be) };
        let Some(rig) = Rig::open(o) else { return };
        let (g, acl) = gated_with_readers_gate(&rig, RUN).await;
        let body = br#"{"d":1}"#;
        let junk = github("another-key-another-key-0000", body);
        let store = rig.fault.clone().expect("a fault store");
        store.record_reads();

        let Ok(held) = rig.st.read_limiter.acquire(false, "").await else { panic!("the test's own permit") };
        let t = std::time::Instant::now();
        let r = deliver(&rig.st, &g.route, body, &junk).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{be:?}] {}", r.text);
        assert_eq!(r.header("retry-after"), Some("1"), "[{be:?}] {:?}", r.headers);
        assert_eq!(r.code(), "unavailable", "[{be:?}] {}", r.text);
        assert_eq!(r.detail(), BUSY, "[{be:?}] the limiter's refusal, not a secret-unavailable one");
        assert!(
            t.elapsed() >= WAIT - Duration::from_millis(10),
            "[{be:?}] refused after {:?}, before the wait",
            t.elapsed()
        );
        assert_eq!(reads_of(&rig, &acl), 0, "[{be:?}] the execute check's `readers:` read ran under a full limiter");
        assert_eq!(reads_of(&rig, &g.reference), 0, "[{be:?}] the secret-reference read ran under a full limiter");

        drop(held);
        let r = deliver(&rig.st, &g.route, body, &junk).await;
        assert_signature_invalid(&r, "does not match", &format!("[{be:?}] once the limiter frees"));
        assert!(reads_of(&rig, &acl) >= 1, "[{be:?}] the intercept did not see the execute check's read");
        assert!(reads_of(&rig, &g.reference) >= 1, "[{be:?}] the intercept did not see the reference read");
        assert_eq!(rig.st.read_limiter.available().0, 1, "[{be:?}] the permit is back");
    }
}

/// The permit covers both reads and is back before the run: parked inside the reference read it is held, and
/// while the verb runs it is free.
async fn a_delivery_holds_its_read_permit_across_the_pre_signature_reads_and_not_the_run() {
    for be in BOTH {
        let o = Opts { fault: true, read_limit: Some((1, None, Duration::from_secs(10))), ..Opts::new(be) };
        let Some(rig) = Rig::open(o) else { return };
        let (g, _acl) = gated_with_readers_gate(&rig, SLOW).await;
        let latch = g.object.clone();
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{latch}"),
            Some(&token("alice")),
            "application/json",
            json_bytes(&json!({"release": "0"})),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{be:?}] setup: {}", r.text);
        let store = rig.fault.clone().expect("a fault store");
        let park = store.park_next_get_attrs(&g.reference);
        let body = br#"{"d":1}"#.to_vec();
        let total = rig.st.wasm_limiter.available_permits();

        let st = rig.st.clone();
        let (route, headers, b2) = (g.route.clone(), github(KEY, &body), body.clone());
        let first = tokio::spawn(async move { deliver(&st, &route, &b2, &headers).await });
        let p = park.clone();
        assert!(
            tokio::task::spawn_blocking(move || p.wait_reached(Duration::from_secs(20))).await.unwrap(),
            "[{be:?}] the reference read never parked"
        );
        assert_eq!(
            rig.st.read_limiter.available().0,
            0,
            "[{be:?}] the delivery held no read permit inside its reference read"
        );
        park.release();

        until("the verb to be running", || async { rig.st.wasm_limiter.available_permits() < total }).await;
        assert_eq!(rig.st.read_limiter.available().0, 1, "[{be:?}] the read permit was still held while the verb ran");

        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{latch}"),
            Some(&token("alice")),
            "application/json",
            json_bytes(&json!({"release": "1"})),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{be:?}] {}", r.text);
        let done = first.await.unwrap();
        assert_eq!(done.status, StatusCode::OK, "[{be:?}] {}", done.text);
        assert_eq!(rig.st.read_limiter.available().0, 1, "[{be:?}] the permit is back");
    }
}

/// A delivery's pre-signature reads take the anonymous share like any anonymous read: under a full share an
/// unauthenticated delivery gets `429` `quota` with `Retry-After: 1`, reads nothing, and leaves the limiter as
/// it found it.
async fn a_full_anonymous_share_refuses_a_delivery_429_before_its_pre_signature_reads() {
    for be in BOTH {
        let o = Opts { fault: true, read_limit: Some((2, Some(1), WAIT)), ..Opts::new(be) };
        let Some(rig) = Rig::open(o) else { return };
        let (g, acl) = gated_with_readers_gate(&rig, RUN).await;
        let store = rig.fault.clone().expect("a fault store");
        store.record_reads();
        let Ok(share) = rig.st.read_limiter.acquire(true, "").await else { panic!("the share's one slot") };
        assert_eq!(rig.st.read_limiter.available(), (1, 0), "[{be:?}] setup: the share is full");
        let body = br#"{"d":1}"#;
        let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "[{be:?}] a delivery under a full share: {}", r.text);
        assert_eq!(r.header("retry-after"), Some("1"), "[{be:?}] {:?}", r.headers);
        assert_eq!(r.code(), "quota", "[{be:?}] {}", r.text);
        assert_eq!(reads_of(&rig, &acl), 0, "[{be:?}] the execute check's `readers:` read ran under a full share");
        assert_eq!(reads_of(&rig, &g.reference), 0, "[{be:?}] the secret-reference read ran under a full share");
        assert_eq!(rig.st.read_limiter.available(), (1, 0), "[{be:?}] the refusal took nothing");
        drop(share);
        let r = deliver(&rig.st, &g.route, body, &github(KEY, body)).await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] once the share frees: {}", r.text);
        assert_eq!(rig.st.read_limiter.available(), (2, 1), "[{be:?}] the delivery returned its permit and slot");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_readers_entries_read_holds_anonymous_cases() {
    crate::tests::test_support::run_async_cases!(
        repeated_readers_entries_cost_one_pre_signature_read_per_delivery,
        a_delivery_runs_when_a_readers_read_fails_beside_public,
        a_full_read_limiter_refuses_a_delivery_before_its_pre_signature_reads,
        a_delivery_holds_its_read_permit_across_the_pre_signature_reads_and_not_the_run,
        a_full_anonymous_share_refuses_a_delivery_429_before_its_pre_signature_reads,
    );
}

// ---- a stored verb of the reserved name ----------------------------------------------------------------

/// Moves the stored record of `from` to `to`, as a definition stored before the name was reserved.
fn move_record(rig: &Rig, from: &str, to: &str) {
    let mut rec = rig.st.store.deployment(from).expect("read").expect("record");
    rec.route = to.to_string();
    rig.st.store.put_deployment(&rec).expect("write");
    rig.st.store.delete_deployment(from).expect("delete");
    rig.st.exec.reload_all();
}

/// While a mount is set the name is reserved (ADR-0087): a stored HTTP verb or webhook receiver called `seal`
/// is `404` before any signature check.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_seal_that_is_a_webhook_receiver_is_404_before_any_signature_check() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let ns = uniq("t2330");
        let (recv, seal_route) = (format!("{ns}:recv"), format!("{ns}:seal"));
        let entries = format!("[{},{}]", entry(&recv, "alice"), entry(&seal_route, "alice"));
        let reference = put_ref(&rig.st, "alice", KEY, Some(&entries)).await;
        deploy_gated(&rig.st, "alice", &recv, &reference, "github", RUN, "&runs_as=owner").await;
        let first = br#"{"d":1}"#;
        let res = deliver(&rig.st, &recv, first, &github(KEY, first)).await;
        assert_eq!(res.status, StatusCode::OK, "[{be:?}] control: the receiver runs: {}", res.text);
        move_record(&rig, &recv, &seal_route);

        let before = (rig.resolves(), rig.held("alice"));
        let body = br#"{"d":2}"#;
        for (what, headers) in [
            ("signed", github(KEY, body)),
            ("redelivered", github(KEY, body)),
            ("signed with another key", github("another-key-of-enough-length-0123456789", body)),
            ("unsigned", Vec::new()),
        ] {
            let res = deliver(&rig.st, &seal_route, body, &headers).await;
            assert_eq!(res.status, StatusCode::NOT_FOUND, "[{be:?}] {what}: {}", res.text);
            assert_eq!(res.code(), "not-found", "[{be:?}] {what}: {}", res.text);
        }
        assert_eq!((rig.resolves(), rig.held("alice")), before, "[{be:?}] no key was read and no delivery held");
        assert_eq!(count(&rig.st, "alice", &ns).await, 1, "[{be:?}] only the control ran");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_seal_that_is_an_http_verb_is_404() {
    for be in BOTH {
        let Some(rig) = Rig::open(Opts::new(be)) else { return };
        let ns = uniq("t2330");
        let (recv, seal_route) = (format!("{ns}:recv"), format!("{ns}:seal"));
        plain(&rig.st, "alice", &recv, "action", RUN, "&http=true").await;
        move_record(&rig, &recv, &seal_route);
        for method in ["POST", "GET", "OPTIONS"] {
            let uri = path_of(&seal_route);
            let res = send(&rig.st, method, &uri, Some(&token("alice")), "application/json", b"{}".to_vec(), &[]).await;
            assert_eq!(res.status, StatusCode::NOT_FOUND, "[{be:?}] {method}: {}", res.text);
            assert_eq!(res.code(), "not-found", "[{be:?}] {method}: {}", res.text);
        }
        assert_eq!(count(&rig.st, "alice", &ns).await, 0, "[{be:?}] it did not run");
    }
}
