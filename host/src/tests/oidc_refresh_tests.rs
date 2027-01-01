//! The pre-permit classifier never waits on the network, yet a cold, stale or rotated key cache heals
//! (ADR-0170 D2): a miss starts one detached, throttled JWKS refresh and the request itself stays
//! anonymous; the next request finds the key. Every cell uses the real `HttpJwksProvider` against a
//! local JWKS server that counts its hits.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::app_state::AppState;
use crate::oidc::{HttpJwksProvider, JwksProvider, OidcConfig, OidcVerifier};
use crate::server::inflight::{self, InflightLimits};
use crate::store::{now_unix, MemStore};
use crate::tests::sec_principal_tests::{build, Cfg, OidcKey};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tower::ServiceExt;

/// A JWKS endpoint on loopback whose body the test can swap and whose hits it counts.
struct JwksServer {
    url: String,
    hits: Arc<AtomicUsize>,
    body: Arc<Mutex<String>>,
    /// Milliseconds the endpoint stalls before it answers.
    delay_ms: Arc<AtomicUsize>,
    /// While set, the endpoint answers nothing (it still counts the hit first).
    held: Arc<AtomicBool>,
    /// The HTTP status the endpoint answers with.
    status: Arc<AtomicUsize>,
}

impl JwksServer {
    fn hold(&self) {
        self.held.store(true, Ordering::SeqCst);
    }

    fn release(&self) {
        self.held.store(false, Ordering::SeqCst);
    }
}

fn serve(body: &str) -> JwksServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/jwks", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let body = Arc::new(Mutex::new(body.to_string()));
    let delay_ms = Arc::new(AtomicUsize::new(0));
    let held = Arc::new(AtomicBool::new(false));
    let status = Arc::new(AtomicUsize::new(200));
    let (h, b, d, hd, st) = (hits.clone(), body.clone(), delay_ms.clone(), held.clone(), status.clone());
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut buf = [0u8; 2048];
            let _ = c.read(&mut buf);
            h.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(d.load(Ordering::SeqCst) as u64));
            // Bounded so a cell that forgot to release cannot park this thread for good.
            for _ in 0..3000 {
                if !hd.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let body = b.lock().unwrap().clone();
            let line = if st.load(Ordering::SeqCst) == 200 { "200 OK" } else { "500 Internal Server Error" };
            let head = format!(
                "HTTP/1.1 {line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = c.write_all(head.as_bytes());
            let _ = c.write_all(body.as_bytes());
        }
    });
    JwksServer { url, hits, body, delay_ms, held, status }
}

fn merged(a: &OidcKey, b: &OidcKey) -> String {
    let mut keys = serde_json::from_str::<serde_json::Value>(&a.jwks).unwrap()["keys"].as_array().unwrap().clone();
    keys.extend(serde_json::from_str::<serde_json::Value>(&b.jwks).unwrap()["keys"].as_array().unwrap().clone());
    serde_json::json!({"keys": keys}).to_string()
}

fn config(url: &str, ttl: u64) -> OidcConfig {
    OidcConfig {
        issuer: "https://issuer.test/".into(),
        jwks_url: url.into(),
        audience: "restact-test".into(),
        header: OidcConfig::default_header(),
        subject_claim: OidcConfig::default_subject_claim(),
        ttl_secs: ttl,
        roles_claim: None,
        groups_claim: None,
    }
}

/// A host whose OIDC verifier reads `server` through the real provider; returns the provider too so a
/// cell can warm its cache at an earlier clock.
fn host(server: &JwksServer, ttl: u64) -> (Arc<AppState>, Arc<HttpJwksProvider>) {
    host_with(server, ttl, Arc::new(HttpJwksProvider::new(server.url.clone(), ttl)))
}

fn host_with(server: &JwksServer, ttl: u64, provider: Arc<HttpJwksProvider>) -> (Arc<AppState>, Arc<HttpJwksProvider>) {
    let mut st = build(Arc::new(MemStore::new()), Cfg::default());
    let verifier = Arc::new(OidcVerifier::new(&config(&server.url, ttl), provider.clone()));
    Arc::get_mut(&mut st).expect("state is not shared yet").oidc = Some(verifier);
    (st, provider)
}

/// Fetch through the provider as if `secs_ago` seconds had passed, so its cache is warm (or stale)
/// and its throttle window is open at the real clock.
async fn warm(provider: &Arc<HttpJwksProvider>, kid: &str, secs_ago: u64) {
    let (p, kid) = (provider.clone(), kid.to_string());
    let found = tokio::task::spawn_blocking(move || p.jwk_for_kid(&kid, now_unix() - secs_ago)).await.unwrap().unwrap();
    assert!(found.is_some(), "the warm-up found its key");
}

fn bearer(tok: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {tok}")).unwrap());
    h
}

async fn classify(st: &Arc<AppState>, tok: &str) -> Option<String> {
    let h = bearer(tok);
    crate::with_delegation_recognised(false, crate::edge_auth::budget_class(st, &h)).await.map(|v| v.subject)
}

/// Classify until the refresh lands, or fail after five seconds.
async fn until_classified(st: &Arc<AppState>, tok: &str) -> String {
    for _ in 0..250 {
        if let Some(s) = classify(st, tok).await {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the key never arrived");
}

/// Wait until the endpoint has been hit `n` times (it counts before it stalls).
async fn wait_hits(server: &JwksServer, n: usize) {
    for _ in 0..250 {
        if server.hits.load(Ordering::SeqCst) >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the endpoint was never hit {n} times");
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

async fn r1_a_cold_cache_classifies_anonymous_then_heals_with_one_fetch() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    let (st, _) = host(&server, 3600);
    let tok = key.token("alice");
    assert_eq!(classify(&st, &tok).await, None, "the first request never waits for the key");
    assert_eq!(until_classified(&st, &tok).await, "alice");
    settle().await;
    assert_eq!(server.hits.load(Ordering::SeqCst), 1, "one fetch heals the cache");
}

async fn r2_a_stale_cache_heals_the_same_way() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    let (st, provider) = host(&server, 100);
    warm(&provider, &key.kid, 200).await;
    let tok = key.token("alice");
    assert_eq!(classify(&st, &tok).await, None, "past its TTL the cache holds nothing");
    assert_eq!(until_classified(&st, &tok).await, "alice");
    settle().await;
    assert_eq!(server.hits.load(Ordering::SeqCst), 2, "the warm-up and one refresh");
}

async fn r3_a_rotated_kid_heals_and_the_old_key_keeps_classifying() {
    let (old, new) = (OidcKey::generate_with_kid("old-1"), OidcKey::generate_with_kid("new-2"));
    let server = serve(&old.jwks);
    let (st, provider) = host(&server, 3600);
    warm(&provider, &old.kid, 61).await;
    *server.body.lock().unwrap() = merged(&old, &new);
    let tok = new.token("bob");
    assert_eq!(classify(&st, &old.token("alice")).await.as_deref(), Some("alice"), "the held key serves at once");
    assert_eq!(classify(&st, &tok).await, None, "the rotated kid is unknown until the refresh lands");
    assert_eq!(until_classified(&st, &tok).await, "bob");
    settle().await;
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);
}

async fn r4_a_flood_of_bogus_kids_costs_one_fetch_per_throttle_window() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    let (st, _) = host(&server, 3600);
    for wave in 0..2 {
        for i in 0..20 {
            let bogus = OidcKey::generate_with_kid(&format!("bogus-{wave}-{i}"));
            assert_eq!(classify(&st, &bogus.token("mallory")).await, None);
        }
        settle().await;
        assert_eq!(server.hits.load(Ordering::SeqCst), 1, "wave {wave}: at most one fetch inside the window");
    }
}

/// A handler that holds anonymous requests until released and answers credentialed ones at once.
struct Gate {
    reached: AtomicUsize,
    anon: Semaphore,
    classes: Mutex<Vec<Option<String>>>,
}

async fn hold(State(g): State<Arc<Gate>>, req: Request) -> Response {
    let class = req.extensions().get::<inflight::CallerClass>().map(|c| c.0.as_ref().map(|v| v.subject.clone()));
    g.classes.lock().unwrap().push(class.flatten());
    g.reached.fetch_add(1, Ordering::SeqCst);
    if !req.headers().contains_key(header::AUTHORIZATION) {
        g.anon.acquire().await.expect("gate").forget();
    }
    (StatusCode::OK, "ok").into_response()
}

async fn status(app: &Router, tok: Option<&str>) -> StatusCode {
    let mut b = axum::http::Request::builder().uri("/x");
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    tokio::time::timeout(Duration::from_secs(1), app.clone().oneshot(b.body(Body::empty()).unwrap()))
        .await
        .expect("answered at once")
        .unwrap()
        .status()
}

async fn r5_an_oidc_caller_is_refused_only_until_the_refresh_lands_while_the_share_is_full() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    let (st, _) = host(&server, 3600);
    let gate =
        Arc::new(Gate { reached: AtomicUsize::new(0), anon: Semaphore::new(0), classes: Mutex::new(Vec::new()) });
    let layer = inflight::layer(st.clone(), InflightLimits { permits: 4, anonymous: Some(1) }, false);
    let app = Router::new().fallback(any(hold)).with_state(gate.clone()).layer(layer);
    let held = {
        let app = app.clone();
        tokio::spawn(async move {
            app.oneshot(axum::http::Request::builder().uri("/held").body(Body::empty()).unwrap()).await
        })
    };
    for _ in 0..300 {
        if gate.reached.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(gate.reached.load(Ordering::SeqCst), 1, "the anonymous request holds the whole share");
    let tok = key.token("alice");
    assert_eq!(
        status(&app, Some(&tok)).await,
        StatusCode::TOO_MANY_REQUESTS,
        "cold cache: classed anonymous, share full"
    );
    let mut admitted = false;
    for _ in 0..250 {
        if status(&app, Some(&tok)).await == StatusCode::OK {
            admitted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(admitted, "once the refresh lands the OIDC caller is admitted on the authenticated side");
    assert_eq!(gate.classes.lock().unwrap().last().cloned().flatten().as_deref(), Some("alice"));
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    gate.anon.add_permits(10);
    held.await.unwrap().unwrap();
}

/// The identity chain that follows a classification on a cold cache joins the refresh in flight; it is
/// never refused for a key that is about to land.
async fn r6_the_chain_waits_for_a_refresh_the_classifier_started() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    server.delay_ms.store(400, Ordering::SeqCst);
    let (st, _) = host(&server, 3600);
    let h = bearer(&key.token("alice"));
    assert_eq!(classify(&st, &key.token("alice")).await, None);
    wait_hits(&server, 1).await;
    let (p, _, _) = crate::authenticate_request_inner(&st, &h)
        .await
        .unwrap_or_else(|_| panic!("the chain authenticates the first request"));
    assert_eq!(p.subject.as_deref(), Some("alice"));
    assert_eq!(server.hits.load(Ordering::SeqCst), 1, "the chain shared the refresh's fetch");
}

/// A key source whose first lookup panics.
struct PanicsOnce {
    calls: AtomicUsize,
}

impl JwksProvider for PanicsOnce {
    fn jwk_for_kid(&self, _kid: &str, _now: u64) -> Result<Option<jsonwebtoken::jwk::Jwk>, crate::oidc::JwksError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("the key source panicked");
        }
        Ok(None)
    }
}

async fn r7_a_panicking_refresh_does_not_stop_later_refreshes() {
    let key = OidcKey::generate();
    let provider = Arc::new(PanicsOnce { calls: AtomicUsize::new(0) });
    let verifier = OidcVerifier::new(&config("http://unused.invalid/jwks", 3600), provider.clone());
    let tok = key.token("alice");
    verifier.refresh_detached(&tok, now_unix());
    for _ in 0..250 {
        if provider.calls.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for _ in 0..250 {
        verifier.refresh_detached(&tok, now_unix());
        if provider.calls.load(Ordering::SeqCst) >= 2 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no second refresh ever started after the first one panicked");
}

/// A held key is served while a refresh stalls, even past its TTL: the chain waits only for a key it lacks.
async fn r8_the_chain_serves_a_held_key_while_a_refresh_stalls() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    let (st, provider) = host(&server, 100);
    warm(&provider, &key.kid, 200).await;
    server.delay_ms.store(2000, Ordering::SeqCst);
    assert_eq!(classify(&st, &key.token("alice")).await, None, "stale: the classifier starts the refresh");
    wait_hits(&server, 2).await;
    let h = bearer(&key.token("alice"));
    let started = std::time::Instant::now();
    let (p, _, _) = crate::authenticate_request_inner(&st, &h)
        .await
        .unwrap_or_else(|_| panic!("the chain authenticates with the held key"));
    assert_eq!(p.subject.as_deref(), Some("alice"));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the chain waited {:?} for a key it already held",
        started.elapsed()
    );
}

/// The classifier never joins a fetch: every call returns at once while one stalls.
async fn r9_the_classifier_stays_prompt_while_a_fetch_stalls() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    server.delay_ms.store(2000, Ordering::SeqCst);
    let (st, _) = host(&server, 3600);
    let tok = key.token("alice");
    assert_eq!(classify(&st, &tok).await, None);
    wait_hits(&server, 1).await;
    for i in 0..5 {
        let started = std::time::Instant::now();
        assert_eq!(classify(&st, &tok).await, None, "call {i}: the key has not landed");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "call {i} took {:?} while a fetch stalled",
            started.elapsed()
        );
    }
}

/// A key source that counts lookups and holds each one for a while.
struct Stalls {
    calls: AtomicUsize,
}

impl JwksProvider for Stalls {
    fn jwk_for_kid(&self, _kid: &str, _now: u64) -> Result<Option<jsonwebtoken::jwk::Jwk>, crate::oidc::JwksError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(2000));
        Ok(None)
    }
}

/// Misses during a stalled lookup start one detached refresh, not one blocked thread per miss.
async fn r10_concurrent_misses_during_a_stalled_fetch_start_one_refresh() {
    let key = OidcKey::generate();
    let provider = Arc::new(Stalls { calls: AtomicUsize::new(0) });
    let verifier = OidcVerifier::new(&config("http://unused.invalid/jwks", 3600), provider.clone());
    let tok = key.token("alice");
    verifier.refresh_detached(&tok, now_unix());
    for _ in 0..250 {
        if provider.calls.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for _ in 0..20 {
        verifier.refresh_detached(&tok, now_unix());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1, "a miss during the stalled lookup started another");
}

// ---- the chain's wait for an in-flight fetch holds no blocking thread ----

/// What the identity chain answered one request.
struct Answer {
    status: StatusCode,
    retry_after: Option<String>,
    code: String,
    subject: Option<String>,
}

async fn chain(st: Arc<AppState>, tok: String) -> Answer {
    let h = bearer(&tok);
    match crate::authenticate_request_inner(&st, &h).await {
        Ok((p, _, _)) => Answer { status: StatusCode::OK, retry_after: None, code: String::new(), subject: p.subject },
        Err(resp) => {
            let status = resp.status();
            let retry_after = resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(String::from);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            Answer {
                status,
                retry_after,
                code: v["restact_code"].as_str().unwrap_or_default().to_string(),
                subject: None,
            }
        }
    }
}

/// Releases the endpoint however the cell ends, so a failed assertion never parks its thread.
struct Releases<'a>(&'a JwksServer);

impl Drop for Releases<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Run `f` on a runtime with two workers and two blocking threads, so a blocking thread held by a
/// waiter starves the probe at once. Fails, never hangs, when `f` does not finish.
fn constrained<F: std::future::Future<Output = ()> + Send + 'static>(what: &str, f: F) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(f)));
        let _ = tx.send(out);
        // Never wait on a parked blocking task.
        rt.shutdown_background();
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("{what}: did not finish within 60 s"),
    }
}

/// Poll `cond` every 10 ms for up to `ms` milliseconds.
async fn until(ms: u64, cond: impl Fn() -> bool) -> bool {
    for _ in 0..(ms / 10).max(1) {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cond()
}

/// A token whose `kid` no fetch will ever return.
fn unknown_kid_token() -> String {
    OidcKey::generate_with_kid("unknown-kid-1").token("mallory")
}

/// Wait until `n` requests wait on the fetch, or five seconds pass.
async fn waiters_reach(provider: &Arc<HttpJwksProvider>, n: usize) -> bool {
    let p = provider.clone();
    until(5000, move || p.fetch_waiters() == n).await
}

/// Hold the fetch with a chain call that claims it, returning that call's handle.
async fn claim_with_chain(st: &Arc<AppState>, server: &JwksServer, tok: &str) -> tokio::task::JoinHandle<Answer> {
    server.hold();
    let claimer = tokio::spawn(chain(st.clone(), tok.to_string()));
    wait_hits(server, 1).await;
    claimer
}

fn t1_waiting_on_a_fetch_holds_no_blocking_thread() {
    constrained("t1", async {
        let key = OidcKey::generate();
        let server = serve(&key.jwks);
        let _release = Releases(&server);
        let (st, provider) = host(&server, 3600);
        let claimer = claim_with_chain(&st, &server, &key.token("alice")).await;
        assert_eq!(server.hits.load(Ordering::SeqCst), 1, "the claimer started the one fetch");
        let tok = unknown_kid_token();
        let waiters: Vec<_> = (0..32).map(|_| tokio::spawn(chain(st.clone(), tok.clone()))).collect();
        let all_waiting = waiters_reach(&provider, 33).await;
        let probe = tokio::time::timeout(Duration::from_secs(1), tokio::task::spawn_blocking(|| 7)).await;
        assert!(probe.is_ok(), "a blocking task queued behind requests waiting on the fetch");
        assert!(all_waiting, "33 requests (claimer included) were never all waiting; saw {}", provider.fetch_waiters());
        for w in waiters {
            w.abort();
        }
        claimer.abort();
    });
}

fn t2_a_dropped_request_stops_waiting_and_the_fetch_stays_held() {
    constrained("t2", async {
        let key = OidcKey::generate();
        let server = serve(&key.jwks);
        let _release = Releases(&server);
        let (st, provider) = host(&server, 3600);
        let claimer = claim_with_chain(&st, &server, &key.token("alice")).await;
        let tok = unknown_kid_token();
        let waiters: Vec<_> = (0..32).map(|_| tokio::spawn(chain(st.clone(), tok.clone()))).collect();
        assert!(
            waiters_reach(&provider, 33).await,
            "33 requests were never all waiting; saw {}",
            provider.fetch_waiters()
        );
        for w in waiters {
            w.abort();
            let _ = w.await;
        }
        let p = provider.clone();
        assert!(
            until(200, move || p.fetch_waiters() == 1).await,
            "dropped requests still hold a place: {}",
            provider.fetch_waiters()
        );
        assert!(!claimer.is_finished(), "the fetch is still held, so its claimer still waits");
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        claimer.abort();
    });
}

/// The fetch belongs to nobody: a claimer that goes away does not cancel it, and its keys land.
fn t3_a_fetch_outlives_the_request_that_started_it() {
    constrained("t3", async {
        let key = OidcKey::generate();
        let server = serve(&key.jwks);
        let _release = Releases(&server);
        let (st, _) = host(&server, 3600);
        let claimer = claim_with_chain(&st, &server, &key.token("alice")).await;
        claimer.abort();
        let _ = claimer.await;
        server.release();
        let a = tokio::time::timeout(Duration::from_secs(5), chain(st.clone(), key.token("alice")))
            .await
            .expect("answered");
        assert_eq!(a.subject.as_deref(), Some("alice"), "the keys the orphaned fetch fetched serve the next request");
        assert_eq!(server.hits.load(Ordering::SeqCst), 1, "the orphaned fetch was not repeated");
    });
}

fn t4_past_the_waiter_cap_the_chain_answers_503_and_never_falls_through() {
    constrained("t4", async {
        let key = OidcKey::generate();
        let server = serve(&key.jwks);
        let _release = Releases(&server);
        // `host` leaves the HS256 secret configured, so a fall-through would be visible as a different answer.
        let (st, provider) = host(&server, 3600);
        server.hold();
        // The classifier's refresh claims the fetch and takes no waiter place itself.
        assert_eq!(classify(&st, &key.token("alice")).await, None);
        wait_hits(&server, 1).await;
        let tok = unknown_kid_token();
        let mut waiters: Vec<_> =
            (0..crate::oidc::MAX_FETCH_WAITERS).map(|_| tokio::spawn(chain(st.clone(), tok.clone()))).collect();
        assert!(
            waiters_reach(&provider, crate::oidc::MAX_FETCH_WAITERS).await,
            "the cap was never reached; saw {}",
            provider.fetch_waiters()
        );
        let over = tokio::time::timeout(Duration::from_millis(500), chain(st.clone(), tok.clone()))
            .await
            .expect("a request past the cap waited instead of being refused at once");
        assert_eq!(over.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(over.code, "unavailable");
        assert_eq!(over.retry_after.as_deref(), Some("1"));
        // A place freed by a dropped request is taken by the next one, which waits again.
        let gone = waiters.remove(0);
        gone.abort();
        let _ = gone.await;
        let p = provider.clone();
        assert!(until(500, move || p.fetch_waiters() == crate::oidc::MAX_FETCH_WAITERS - 1).await);
        let again = tokio::spawn(chain(st.clone(), tok.clone()));
        assert!(waiters_reach(&provider, crate::oidc::MAX_FETCH_WAITERS).await, "the freed place was not reusable");
        assert!(!again.is_finished(), "the request that took the freed place did not wait");
        waiters.push(again);
        server.release();
        for w in waiters {
            let a =
                tokio::time::timeout(Duration::from_secs(5), w).await.expect("a waiter outlived the fetch").unwrap();
            assert_eq!(a.status, StatusCode::UNAUTHORIZED, "a key the fetch did not return is refused once it settles");
        }
    });
}

fn t5_every_waiter_ends_at_the_fetch_deadline() {
    constrained("t5", async {
        let key = OidcKey::generate();
        let server = serve(&key.jwks);
        let _release = Releases(&server);
        let provider =
            Arc::new(HttpJwksProvider::with_fetch_timeout(server.url.clone(), 3600, Duration::from_millis(300)));
        let (st, provider) = host_with(&server, 3600, provider);
        server.hold();
        assert_eq!(classify(&st, &key.token("alice")).await, None);
        wait_hits(&server, 1).await;
        let tok = unknown_kid_token();
        let waiters: Vec<_> = (0..5).map(|_| tokio::spawn(chain(st.clone(), tok.clone()))).collect();
        for w in waiters {
            let a = tokio::time::timeout(Duration::from_secs(1), w)
                .await
                .expect("a waiter outlived the fetch deadline")
                .unwrap();
            assert_eq!(a.status, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(provider.fetch_waiters(), 0, "answered waiters still hold their places");
    });
}

/// Once the fetch settles, a waiter is answered by what the fetch returned, as before.
async fn t6_after_the_fetch_settles_the_waiter_is_answered_by_its_result() {
    let key = OidcKey::generate();
    let other = OidcKey::generate_with_kid("other-kid-1");

    // The JWKS lacks the kid.
    let server = serve(&other.jwks);
    server.delay_ms.store(300, Ordering::SeqCst);
    let (st, _) = host(&server, 3600);
    assert_eq!(classify(&st, &key.token("alice")).await, None);
    wait_hits(&server, 1).await;
    let a = chain(st.clone(), key.token("alice")).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "a kid the fetch did not return");
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    // The endpoint fails.
    let server = serve(&key.jwks);
    server.status.store(500, Ordering::SeqCst);
    server.delay_ms.store(300, Ordering::SeqCst);
    let (st, _) = host(&server, 3600);
    assert_eq!(classify(&st, &key.token("alice")).await, None);
    wait_hits(&server, 1).await;
    let a = chain(st.clone(), key.token("alice")).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "a failed fetch fails closed");
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    // The JWKS carries the kid.
    let server = serve(&key.jwks);
    server.delay_ms.store(300, Ordering::SeqCst);
    let (st, _) = host(&server, 3600);
    assert_eq!(classify(&st, &key.token("alice")).await, None);
    wait_hits(&server, 1).await;
    let a = chain(st.clone(), key.token("alice")).await;
    assert_eq!(a.subject.as_deref(), Some("alice"));
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
}

/// The classifier's detached refresh takes a blocking thread only to fetch, never to wait on another
/// caller's fetch.
fn t7_a_refresh_never_waits_on_a_fetch_in_flight() {
    constrained("t7", async {
        let key = OidcKey::generate();
        let server = serve(&key.jwks);
        let _release = Releases(&server);
        let (st, _) = host(&server, 3600);
        let claimer = claim_with_chain(&st, &server, &key.token("alice")).await;
        let tok = unknown_kid_token();
        let misses = tokio::time::timeout(Duration::from_secs(3), async {
            for _ in 0..20 {
                assert_eq!(classify(&st, &tok).await, None);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let probe = tokio::time::timeout(Duration::from_secs(1), tokio::task::spawn_blocking(|| 7)).await;
        assert!(misses.is_ok(), "the classifier stalled behind a blocking thread that waits on the fetch");
        assert!(probe.is_ok(), "a refresh holds a blocking thread while it waits on the fetch");
        assert_eq!(server.hits.load(Ordering::SeqCst), 1, "a refresh started a second fetch");
        claimer.abort();
    });
}

/// A waiter whose fetch never settles ends at the fetch's own deadline: the claim is held unrun, so
/// no timeout of the HTTP client can settle it first.
fn t8_a_waiter_ends_at_its_own_deadline_when_the_fetch_never_settles() {
    constrained("t8", async {
        let key = OidcKey::generate();
        let server = serve(&key.jwks);
        let provider =
            Arc::new(HttpJwksProvider::with_fetch_timeout(server.url.clone(), 3600, Duration::from_millis(300)));
        let (st, provider) = host_with(&server, 3600, provider);
        let claim = match provider.begin("unknown-kid-1", now_unix()) {
            crate::oidc::KeyStep::Fetch(c) => c,
            _ => panic!("a cold cache hands the first caller the fetch"),
        };
        let a = tokio::time::timeout(Duration::from_secs(1), chain(st.clone(), unknown_kid_token()))
            .await
            .expect("the waiter outlived the fetch deadline while the fetch never settled");
        assert_eq!(a.status, StatusCode::UNAUTHORIZED);
        assert_eq!(provider.fetch_waiters(), 0, "the answered waiter still holds its place");
        drop(claim);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn r1_to_r5_oidc_cache_healing_and_throttle_cases() {
    crate::tests::test_support::run_async_cases!(
        r1_a_cold_cache_classifies_anonymous_then_heals_with_one_fetch,
        r2_a_stale_cache_heals_the_same_way,
        r3_a_rotated_kid_heals_and_the_old_key_keeps_classifying,
        r4_a_flood_of_bogus_kids_costs_one_fetch_per_throttle_window,
        r5_an_oidc_caller_is_refused_only_until_the_refresh_lands_while_the_share_is_full,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn r6_to_r10_and_t6_oidc_stalled_refresh_and_settle_cases() {
    crate::tests::test_support::run_async_cases!(
        r6_the_chain_waits_for_a_refresh_the_classifier_started,
        r7_a_panicking_refresh_does_not_stop_later_refreshes,
        r8_the_chain_serves_a_held_key_while_a_refresh_stalls,
        r9_the_classifier_stays_prompt_while_a_fetch_stalls,
        r10_concurrent_misses_during_a_stalled_fetch_start_one_refresh,
        t6_after_the_fetch_settles_the_waiter_is_answered_by_its_result,
    );
}

#[test]
fn t1_to_t5_and_t7_t8_oidc_blocking_thread_and_waiter_deadline_cases() {
    crate::tests::test_support::run_cases!(
        t1_waiting_on_a_fetch_holds_no_blocking_thread,
        t2_a_dropped_request_stops_waiting_and_the_fetch_stays_held,
        t3_a_fetch_outlives_the_request_that_started_it,
        t4_past_the_waiter_cap_the_chain_answers_503_and_never_falls_through,
        t5_every_waiter_ends_at_the_fetch_deadline,
        t7_a_refresh_never_waits_on_a_fetch_in_flight,
        t8_a_waiter_ends_at_its_own_deadline_when_the_fetch_never_settles,
    );
}
