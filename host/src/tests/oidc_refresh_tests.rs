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
use std::sync::atomic::{AtomicUsize, Ordering};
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
}

fn serve(body: &str) -> JwksServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/jwks", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let body = Arc::new(Mutex::new(body.to_string()));
    let delay_ms = Arc::new(AtomicUsize::new(0));
    let (h, b, d) = (hits.clone(), body.clone(), delay_ms.clone());
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut buf = [0u8; 2048];
            let _ = c.read(&mut buf);
            h.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(d.load(Ordering::SeqCst) as u64));
            let body = b.lock().unwrap().clone();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = c.write_all(head.as_bytes());
            let _ = c.write_all(body.as_bytes());
        }
    });
    JwksServer { url, hits, body, delay_ms }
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
    }
}

/// A host whose OIDC verifier reads `server` through the real provider; returns the provider too so a
/// cell can warm its cache at an earlier clock.
fn host(server: &JwksServer, ttl: u64) -> (Arc<AppState>, Arc<HttpJwksProvider>) {
    let mut st = build(Arc::new(MemStore::new()), Cfg::default());
    let provider = Arc::new(HttpJwksProvider::new(server.url.clone(), ttl));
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

#[tokio::test(flavor = "multi_thread")]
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

#[tokio::test(flavor = "multi_thread")]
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

#[tokio::test(flavor = "multi_thread")]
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

#[tokio::test(flavor = "multi_thread")]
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
    tokio::time::timeout(Duration::from_secs(1), app.clone().oneshot(b.body(Body::empty()).unwrap())).await.expect("answered at once").unwrap().status()
}

#[tokio::test(flavor = "multi_thread")]
async fn r5_an_oidc_caller_is_refused_only_until_the_refresh_lands_while_the_share_is_full() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    let (st, _) = host(&server, 3600);
    let gate = Arc::new(Gate { reached: AtomicUsize::new(0), anon: Semaphore::new(0), classes: Mutex::new(Vec::new()) });
    let layer = inflight::layer(st.clone(), InflightLimits { permits: 4, anonymous: Some(1), cors: false }, false);
    let app = Router::new().fallback(any(hold)).with_state(gate.clone()).layer(layer);
    let held = {
        let app = app.clone();
        tokio::spawn(async move { app.oneshot(axum::http::Request::builder().uri("/held").body(Body::empty()).unwrap()).await })
    };
    for _ in 0..300 {
        if gate.reached.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(gate.reached.load(Ordering::SeqCst), 1, "the anonymous request holds the whole share");
    let tok = key.token("alice");
    assert_eq!(status(&app, Some(&tok)).await, StatusCode::TOO_MANY_REQUESTS, "cold cache: classed anonymous, share full");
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
#[tokio::test(flavor = "multi_thread")]
async fn r6_the_chain_waits_for_a_refresh_the_classifier_started() {
    let key = OidcKey::generate();
    let server = serve(&key.jwks);
    server.delay_ms.store(400, Ordering::SeqCst);
    let (st, _) = host(&server, 3600);
    let h = bearer(&key.token("alice"));
    assert_eq!(classify(&st, &key.token("alice")).await, None);
    wait_hits(&server, 1).await;
    let (p, _, _) = crate::authenticate_request_inner(&st, &h).await.unwrap_or_else(|_| panic!("the chain authenticates the first request"));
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

#[tokio::test(flavor = "multi_thread")]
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
#[tokio::test(flavor = "multi_thread")]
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
    let (p, _, _) = crate::authenticate_request_inner(&st, &h).await.unwrap_or_else(|_| panic!("the chain authenticates with the held key"));
    assert_eq!(p.subject.as_deref(), Some("alice"));
    assert!(started.elapsed() < Duration::from_millis(500), "the chain waited {:?} for a key it already held", started.elapsed());
}

/// The classifier never joins a fetch: every call returns at once while one stalls.
#[tokio::test(flavor = "multi_thread")]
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
        assert!(started.elapsed() < Duration::from_millis(500), "call {i} took {:?} while a fetch stalled", started.elapsed());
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
#[tokio::test(flavor = "multi_thread")]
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
