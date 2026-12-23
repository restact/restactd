//! ADR-0109 D3/D7/D8/D12 — the exchange, client actors, redeem, the token
//! endpoints' refusals and the `RESTACT_DELEGATION` switch.
//!
//! Written FIRST (TDD by dispatch order). Every test here fails against the
//! `// T2 stub` seams in `grants.rs` and passes only once the exchange and redeem
//! handlers, the D7 sub-token refusal and the boot switch exist. Behaviour is
//! reached through `grants::test_router`, as `grants_tests.rs` does, and through
//! the ORDINARY router where a test pins that something stays dark.
//!
//! **Seams this file pins** (the implementer follows them, never the reverse):
//! - The exchange is `POST /act/tokens/exchange`, form-encoded, on `live_routes`;
//!   redeem is `POST /act/tokens/grants/redeem`, JSON, on `live_routes`.
//! - The request's *source* is the `axum::extract::ConnectInfo<SocketAddr>`
//!   request extension (tests insert it; `serve()` must start the server with
//!   connect info). Absent, every request shares one `unknown` source.
//! - The redeem's code-expiry check reads the clock only through
//!   `grants::code_clock_now()`, so a test moves it without a 120 s sleep.
//! - `grants::parse_delegation_switch` and `grants::boot_delegation_switch` are
//!   the pure/boot halves of `RESTACT_DELEGATION` (`server/serve.rs` calls the second
//!   before it serves a request and refuses to boot on `Err`).
//! - A superseded client secret is remembered as a LIST (D3: "one of this
//!   grant's superseded secrets"), so a secret two rotations old still revokes.
//!
//! The conformance case `DELEG-EXCHANGE`'s last leg ("a request with it acts as
//! alice") needs the delegated token's RECOGNITION, which `delegation_edge_tests` covers.
//! Here the token is checked by its claims.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{now_unix, GrantActor, GrantPatch, GrantRecord, GrantSnapshot, Store};
use crate::tests::grants_tests::{
    backends, backends_exclusive, call, code, create, mark_exchanged, rec, state_on, stored, token, token_with, uniq,
    Resp, SECRET,
};

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const SUBJECT_TYPE: &str = "urn:restact:params:oauth:token-type:grant";
pub(crate) const SECRET_TYPE: &str = "urn:restact:params:oauth:token-type:grant-secret";
pub(crate) const ACCESS_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
const EXCHANGE: &str = "/act/tokens/exchange";
const REDEEM: &str = "/act/tokens/grants/redeem";

// ---- helpers --------------------------------------------------------------

static SRC: AtomicU32 = AtomicU32::new(0);

/// A source address no other call in this process has used, so the per-source
/// limiter never couples two tests (or two requests of one test).
pub(crate) fn fresh_source() -> SocketAddr {
    let n = SRC.fetch_add(1, Ordering::Relaxed)
        ^ (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0)
            << 8);
    let n = n.wrapping_add(SRC.fetch_add(1, Ordering::Relaxed));
    SocketAddr::from(([10, (n >> 16) as u8, (n >> 8) as u8, n as u8], 40_000 + (n % 20_000) as u16))
}

type Form = Vec<(String, String)>;

fn base(grant: &str, actor_tok: &str, actor_type: &str) -> Form {
    [
        ("grant_type", GRANT_TYPE),
        ("subject_token", grant),
        ("subject_token_type", SUBJECT_TYPE),
        ("actor_token", actor_tok),
        ("actor_token_type", actor_type),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn with(mut f: Form, k: &str, v: &str) -> Form {
    f.retain(|(a, _)| a != k);
    f.push((k.to_string(), v.to_string()));
    f
}

fn without(mut f: Form, k: &str) -> Form {
    f.retain(|(a, _)| a != k);
    f
}

/// POST the exchange form through the live test router, from `src`, optionally
/// with an `Authorization: Bearer` header.
async fn xchg_raw(st: &Arc<AppState>, form: &Form, bearer: Option<&str>, src: SocketAddr) -> Resp {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form.iter().map(|(a, b)| (a.as_str(), b.as_str())))
        .finish();
    let mut b = Request::builder()
        .method("POST")
        .uri(EXCHANGE)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(t) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let mut req = b.body(Body::from(body)).expect("request");
    req.extensions_mut().insert(axum::extract::ConnectInfo(src));
    resp_of(crate::grants::test_router(st).oneshot(req).await.expect("response")).await
}

async fn resp_of(resp: axum::response::Response) -> Resp {
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

/// A principal-actor exchange from a fresh source, no `Authorization` header.
pub(crate) async fn xchg(st: &Arc<AppState>, grant: &str, actor_tok: &str, actor_type: &str) -> Resp {
    xchg_raw(st, &base(grant, actor_tok, actor_type), None, fresh_source()).await
}

/// Assert the status; and, always, that the D2 never-on-the-wire members are
/// absent. `Cache-Control: no-store` is asserted by [`ok`] (D3: success).
fn status(r: Resp, s: StatusCode) -> Resp {
    assert_eq!(r.status, s, "unexpected status; body: {}", r.text);
    for banned in ["snapshot", "secret_hash", "code_challenge", "exchanged_at"] {
        assert!(!r.text.contains(banned), "`{banned}` must never be on the wire: {}", r.text);
    }
    r
}

pub(crate) fn ok(r: Resp) -> Resp {
    let r = status(r, StatusCode::OK);
    let cc = r.headers.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(cc.contains("no-store"), "D3: a success carries Cache-Control: no-store, got {cc:?}");
    r
}

fn oauth_error(r: &Resp) -> &str {
    r.json["error"].as_str().unwrap_or("")
}

fn jwt(t: &str) -> (Value, Value) {
    let p: Vec<&str> = t.split('.').collect();
    assert_eq!(p.len(), 3, "a JWT has three parts: {t}");
    let d = |s: &str| -> Value { serde_json::from_slice(&B64.decode(s).expect("b64")).expect("json") };
    (d(p[0]), d(p[1]))
}

fn s256(verifier: &str) -> String {
    B64.encode(Sha256::digest(verifier.as_bytes()))
}

fn aud_has(claims: &Value, want: &str) -> bool {
    match &claims["aud"] {
        Value::String(s) => s == want,
        Value::Array(a) => a.iter().any(|v| v == want),
        _ => false,
    }
}

/// Alice's object and a real path-scoped sub-token over it.
async fn sub_token_of(st: &Arc<AppState>, owner_tok: &str) -> String {
    let obj = uniq("ws");
    let put = call(st, "PUT", &format!("/act/{obj}"), Some(owner_tok), Some(json!({"name": "x"}))).await;
    assert_eq!(put.status, StatusCode::CREATED, "{}", put.text);
    let m = call(st, "POST", "/act/tokens/sub", Some(owner_tok), Some(json!({"prefix": obj}))).await;
    assert_eq!(m.status, StatusCode::OK, "{}", m.text);
    m.json["token"].as_str().expect("sub-token").to_string()
}

fn delegated_looking_token(sub: &str) -> String {
    token_with(sub, json!({"aud": crate::auth::DELEGATED_AUD, "act": {"sub": "x"}, "grant": "g"}))
}

// ---- a delegating store -----------------------------------------------------

/// Delegates every call to `inner`, with two test hooks: after the FIRST read of
/// grants (any reader), either revoke the grant or narrow it by a concurrent
/// PATCH (the read the caller holds is then stale), and a switch that makes every
/// grant write/read fail.
pub(crate) struct HookStore {
    inner: Arc<dyn Store>,
    hook: Mutex<Option<(Hook, String, String)>>,
    pub(crate) fail: AtomicBool,
}

#[derive(Clone, Copy)]
enum Hook {
    Revoke,
    Narrow,
    /// Narrow `read_only` AND shorten `expires_at` to 60 s from now.
    NarrowExpiry,
}

impl HookStore {
    pub(crate) fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self { inner, hook: Mutex::new(None), fail: AtomicBool::new(false) })
    }
    fn arm(&self, h: Hook, grant_id: &str, subject: &str) {
        *self.hook.lock().expect("hook") = Some((h, grant_id.to_string(), subject.to_string()));
    }
    fn fire(&self) {
        let taken = self.hook.lock().expect("hook").take();
        if let Some((h, id, subject)) = taken {
            match h {
                Hook::Revoke => self.inner.delete_grant(&id).expect("hook revoke"),
                Hook::Narrow | Hook::NarrowExpiry => {
                    let p = GrantPatch {
                        read_only: Some(true),
                        expires_at: matches!(h, Hook::NarrowExpiry).then(|| now_unix() + 60),
                        label: Some(Some("narrowed".into())),
                        snapshot: GrantSnapshot::default(),
                    };
                    let got = self.inner.patch_grant_fields(&id, &subject, now_unix(), &p).expect("hook patch");
                    assert!(got.is_some(), "the concurrent PATCH must land");
                }
            }
        }
    }
    fn chk(&self) -> std::io::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            Err(std::io::Error::other("injected store failure"))
        } else {
            Ok(())
        }
    }
}

impl Store for HookStore {
    fn put_blob(&self, a: &str, b: &[u8]) -> std::io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> std::io::Result<()> {
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> std::io::Result<crate::store::Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn discard_writer_temp(&self, pid: u32) -> std::io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn recount_blob_refs(&self) -> std::io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> std::io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> std::io::Result<crate::store::BlobRead> {
        self.inner.get_blob_bounded(a, max)
    }
    fn put_deployment(&self, r: &crate::store::DeploymentRecord) -> std::io::Result<()> {
        self.inner.put_deployment(r)
    }
    fn deployments(&self) -> std::io::Result<Vec<crate::store::DeploymentRecord>> {
        self.inner.deployments()
    }
    fn delete_deployment(&self, r: &str) -> std::io::Result<()> {
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn get_attrs(&self, p: &str) -> std::io::Result<crate::store::Attrs> {
        self.inner.get_attrs(p)
    }
    fn put_attrs(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        self.inner.put_attrs(p, a)
    }
    fn delete_attrs(&self, p: &str) -> std::io::Result<()> {
        self.inner.delete_attrs(p)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        self.inner.put_attrs_owner_move(p, a)
    }
    fn put_attrs_batch(&self, w: &[(String, crate::store::Attrs)]) -> std::io::Result<()> {
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, crate::store::Attrs)], d: &[String]) -> std::io::Result<()> {
        self.inner.put_delete_batch(w, d)
    }
    fn recount_owner_objects(&self) -> std::io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> std::io::Result<Vec<String>> {
        self.inner.list_objects()
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> std::io::Result<(Vec<String>, Option<String>)> {
        self.inner.object_children(parent, after, limit)
    }
    fn probe_foreign_descendant(
        &self,
        prefix: &str,
        owner: Option<&str>,
        bound: usize,
    ) -> std::io::Result<crate::store::Probe> {
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn put_registration(&self, r: &crate::store::RegistrationRecord) -> std::io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &crate::store::RegistrationRecord, cap: usize) -> std::io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> std::io::Result<Vec<crate::store::RegistrationRecord>> {
        self.inner.registrations()
    }
    fn registration_present_shared(&self, id: &str) -> std::io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn put_grant(&self, r: &GrantRecord) -> std::io::Result<()> {
        self.chk()?;
        self.inner.put_grant(r)
    }
    fn create_grant_record(
        &self,
        r: &GrantRecord,
        now: u64,
        prune: usize,
        cap: usize,
    ) -> std::io::Result<Option<usize>> {
        self.chk()?;
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(
        &self,
        id: &str,
        now: u64,
        r: Option<&crate::store::SecretRotation>,
    ) -> std::io::Result<Option<GrantRecord>> {
        self.chk()?;
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> std::io::Result<Option<GrantRecord>> {
        self.chk()?;
        self.inner.consume_client_code(h)
    }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> std::io::Result<bool> {
        self.chk()?;
        self.inner.set_initial_secret(id, now, h)
    }
    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        p: &GrantPatch,
    ) -> std::io::Result<Option<GrantRecord>> {
        self.chk()?;
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> std::io::Result<Vec<GrantRecord>> {
        self.chk()?;
        let r = self.inner.grants();
        self.fire();
        r
    }
    fn delete_grant(&self, id: &str) -> std::io::Result<()> {
        self.chk()?;
        self.inner.delete_grant(id)
    }
    fn grants_of_subject(&self, s: &str) -> std::io::Result<Vec<GrantRecord>> {
        self.chk()?;
        let r = self.inner.grants_of_subject(s);
        self.fire();
        r
    }
    fn exchanged_grants_for_actor(&self, a: &str) -> std::io::Result<Vec<GrantRecord>> {
        self.chk()?;
        let r = self.inner.exchanged_grants_for_actor(a);
        self.fire();
        r
    }
    fn grants_for_actor(&self, a: &str) -> std::io::Result<Vec<GrantRecord>> {
        self.chk()?;
        let r = self.inner.grants_for_actor(a);
        self.fire();
        r
    }
    fn wipe_all(&self) -> std::io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_page_token_key()
    }
    fn load_identity_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_identity_key()
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.put_identity_key(key, replace)
    }
    fn identity_key_id(&self) -> std::io::Result<Option<[u8; 32]>> {
        self.inner.identity_key_id()
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> std::io::Result<()> {
        self.inner.put_identity_key_id(id)
    }
    fn identity_mode(&self) -> std::io::Result<Option<crate::identity::IdentityMode>> {
        self.inner.identity_mode()
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> std::io::Result<()> {
        self.inner.put_identity_mode(mode)
    }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

// =========================================================================
// DELEG-EXCHANGE, DELEG-TTL-CLAMP: the success path
// =========================================================================

/// D3/D4. Bob's own bearer as `actor_token` gets `200` with the RFC 8693 body,
/// `subject` = alice, no `grant_secret` (principal actor), `Cache-Control:
/// no-store`; the token is an HS256 JWT with NO `kid`, `aud` containing
/// `restact-delegated`, `sub` alice, `act.sub` bob, the `grant` id, `iat`, `exp`.
/// A caller needs no `Authorization` header. Kills: a missing/wrong claim, a
/// `kid` (which would send the token to the IdP), a `grant_secret` for a
/// principal, a missing no-store.
async fn deleg_exchange_principal_actor_gets_a_delegated_token() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let g = create(&st, &token(&alice), &bob, json!({})).await;
        let id = g["id"].as_str().unwrap().to_string();
        let before = now_unix();

        let r = ok(xchg(&st, &id, &token(&bob), ACCESS_TYPE).await);
        assert_eq!(r.json["issued_token_type"], ACCESS_TYPE, "[{n}] {}", r.text);
        assert_eq!(r.json["token_type"], "Bearer", "[{n}] {}", r.text);
        assert_eq!(r.json["subject"], json!(alice), "[{n}] {}", r.text);
        assert!(r.json.get("grant_secret").is_none(), "[{n}] a principal actor gets no grant_secret: {}", r.text);
        let tok = r.json["access_token"].as_str().expect("access_token");
        let ei = r.json["expires_in"].as_u64().expect("expires_in");
        assert!(ei > 0 && ei <= 900, "[{n}] expires_in {ei}");

        let (h, c) = jwt(tok);
        assert_eq!(h["alg"], "HS256", "[{n}] {h}");
        assert!(h.get("kid").is_none(), "[{n}] D4: no kid header, or the OIDC verifier takes the token: {h}");
        assert!(aud_has(&c, crate::auth::DELEGATED_AUD), "[{n}] aud must contain restact-delegated: {c}");
        assert_eq!(c["sub"], json!(alice), "[{n}] {c}");
        assert_eq!(c["act"]["sub"], json!(bob), "[{n}] {c}");
        assert_eq!(c["grant"], json!(id), "[{n}] {c}");
        let (iat, exp) = (c["iat"].as_u64().expect("iat"), c["exp"].as_u64().expect("exp"));
        assert!(iat >= before.saturating_sub(2) && iat <= now_unix() + 2, "[{n}] iat {iat}");
        assert!(exp > iat && exp <= iat + 900, "[{n}] exp {exp} iat {iat}");

        let g = stored(&b.store, &id).expect("grant stays stored");
        assert!(g.exchanged_at.is_some(), "[{n}] D3/E1: the exchange records exchanged_at");
        assert!(g.last_used_at.is_some(), "[{n}] D1: last_used_at is set by the exchange");
    }
}

/// DELEG-TTL-CLAMP. `expires_in` <= the advertised max (900) and <= the grant's
/// remaining life; the token's `exp` never passes the grant's `expires_at`. A
/// long grant gets exactly 900. Kills: no clamp to the grant, no clamp to the max.
async fn deleg_ttl_clamp() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        // A long grant: exactly the token max.
        let long = create(&st, &token(&alice), &bob, json!({"ttl_seconds": 2_000_000})).await;
        let r = ok(xchg(&st, long["id"].as_str().unwrap(), &token(&bob), ACCESS_TYPE).await);
        assert_eq!(r.json["expires_in"], 900, "[{n}] {}", r.text);
        // A grant with 5 s left: the token cannot outlive it.
        let mut short = rec(&alice, &bob);
        short.expires_at = now_unix() + 5;
        b.store.put_grant(&short).expect("put");
        let r = ok(xchg(&st, &short.id, &token(&bob), ACCESS_TYPE).await);
        let ei = r.json["expires_in"].as_u64().expect("expires_in");
        assert!((1..=5).contains(&ei), "[{n}] expires_in {ei} must be <= the grant's remaining 5 s");
        let (_, c) = jwt(r.json["access_token"].as_str().unwrap());
        assert!(c["exp"].as_u64().unwrap() <= short.expires_at, "[{n}] exp {c} <= grant expires_at");
    }
}

// =========================================================================
// The refusal order 1-5
// =========================================================================

/// Step 1: ANY `Authorization` header is `400` `invalid_request`, even with every
/// other part valid, and it precedes step 4 (an unknown grant is still `400`).
/// The actor is proven only by `actor_token`. A sub-token or delegated token in
/// the header is the same `400` (step 1 first), and issues nothing.
async fn deleg_exchange_mismatch_step1_authorization_header() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let id = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        let bt = token(&bob);
        let f = base(&id, &bt, ACCESS_TYPE);
        for bearer in [token(&bob), token(&alice), "garbage".to_string()] {
            let r = status(xchg_raw(&st, &f, Some(&bearer), fresh_source()).await, StatusCode::BAD_REQUEST);
            assert_eq!(oauth_error(&r), "invalid_request", "[{n}] {}", r.text);
        }
        let unknown = base("no-such-grant", &bt, ACCESS_TYPE);
        let r = status(xchg_raw(&st, &unknown, Some(&bt), fresh_source()).await, StatusCode::BAD_REQUEST);
        assert_eq!(oauth_error(&r), "invalid_request", "[{n}] step 1 precedes step 4: {}", r.text);
        // A confined credential in the header: step 1 comes first, so it
        // is the same strict 400, and no token.
        let sub = sub_token_of(&st, &token(&alice)).await;
        for bearer in [sub, delegated_looking_token(&bob)] {
            let r = status(xchg_raw(&st, &f, Some(&bearer), fresh_source()).await, StatusCode::BAD_REQUEST);
            assert_eq!(oauth_error(&r), "invalid_request", "[{n}] {}", r.text);
            assert!(!r.text.contains("access_token"), "[{n}] no token: {}", r.text);
        }
        assert!(stored(&b.store, &id).unwrap().exchanged_at.is_none(), "[{n}] a refused exchange records nothing");
    }
}

/// Step 2: `resource`, `audience`, `scope`, or a `requested_token_type` other than
/// an access token is `400` `invalid_request`, ahead of step 3 (a forged actor
/// token) and step 4 (an unknown grant). `requested_token_type` = access token is
/// accepted. Malformed requests (wrong grant_type, a missing or wrong-typed
/// member, a JSON body) are `400` `invalid_request` too.
async fn deleg_exchange_mismatch_step2_and_malformed() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let id = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        let bt = token(&bob);
        let forged = crate::auth::mint_hs256(&json!({"sub": bob, "exp": 9_999_999_999u64}), b"another-secret");
        for (k, v) in [
            ("resource", "https://x.example/"),
            ("audience", "other"),
            ("scope", "read"),
            ("requested_token_type", "urn:ietf:params:oauth:token-type:refresh_token"),
        ] {
            for f in [
                with(base(&id, &bt, ACCESS_TYPE), k, v),
                with(base(&id, &forged, ACCESS_TYPE), k, v),
                with(base("no-such-grant", &bt, ACCESS_TYPE), k, v),
            ] {
                let r = status(xchg_raw(&st, &f, None, fresh_source()).await, StatusCode::BAD_REQUEST);
                assert_eq!(oauth_error(&r), "invalid_request", "[{n}] {k}: {}", r.text);
            }
        }
        // The one allowed requested_token_type.
        ok(xchg_raw(
            &st,
            &with(base(&id, &bt, ACCESS_TYPE), "requested_token_type", ACCESS_TYPE),
            None,
            fresh_source(),
        )
        .await);

        let good = base(&id, &bt, ACCESS_TYPE);
        for (label, f) in [
            ("wrong grant_type", with(good.clone(), "grant_type", "authorization_code")),
            ("no grant_type", without(good.clone(), "grant_type")),
            ("no subject_token", without(good.clone(), "subject_token")),
            ("wrong subject_token_type", with(good.clone(), "subject_token_type", ACCESS_TYPE)),
            ("no actor_token", without(good.clone(), "actor_token")),
            ("no actor_token_type", without(good.clone(), "actor_token_type")),
            ("unknown actor_token_type", with(good.clone(), "actor_token_type", "urn:x:y")),
        ] {
            let r = status(xchg_raw(&st, &f, None, fresh_source()).await, StatusCode::BAD_REQUEST);
            assert_eq!(oauth_error(&r), "invalid_request", "[{n}] {label}: {}", r.text);
        }
        let r = status(
            call(&st, "POST", EXCHANGE, None, Some(json!({"grant_type": GRANT_TYPE}))).await,
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(oauth_error(&r), "invalid_request", "[{n}] a JSON body is not an RFC 8693 request: {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_exchange_principal_clamp_mismatch_step2_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_exchange_principal_actor_gets_a_delegated_token,
        deleg_ttl_clamp,
        deleg_exchange_mismatch_step1_authorization_header,
        deleg_exchange_mismatch_step2_and_malformed,
    );
}

/// Step 3: the actor token is VERIFIED before it is classified. A forged token
/// (wrong key), an expired one, garbage, and a forged token that CLAIMS a
/// delegated or sub-token audience all get `401`, never `403` (so an unverified
/// claim teaches nothing). Only a verified delegated token or sub-token is
/// classified, `403` `delegation-bound` (PX-3) -- and that precedes step 4 (an
/// unknown grant id is still `403`). Kills: classify-before-verify, reading
/// unverified claims, a 403 for a forgery.
async fn deleg_exchange_mismatch_step3_verify_then_classify() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let id = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        let other = b"another-secret";
        let forged_plain = crate::auth::mint_hs256(&json!({"sub": bob, "exp": 9_999_999_999u64}), other);
        let forged_delegated = crate::auth::mint_hs256(
            &json!({"sub": bob, "aud": crate::auth::DELEGATED_AUD, "exp": 9_999_999_999u64}),
            other,
        );
        let forged_sub = crate::auth::mint_hs256(
            &json!({"sub": bob, "aud": crate::auth::SUBTOKEN_AUD, "prefix": "x", "exp": 9_999_999_999u64}),
            other,
        );
        let expired = crate::auth::mint_hs256(&json!({"sub": bob, "exp": 100u64}), SECRET);
        for (label, t) in [
            ("forged", forged_plain),
            ("forged claiming delegated", forged_delegated),
            ("forged claiming sub-token", forged_sub),
            ("expired", expired),
            ("garbage", "not.a.token".to_string()),
        ] {
            let r = status(xchg(&st, &id, &t, ACCESS_TYPE).await, StatusCode::UNAUTHORIZED);
            assert_ne!(code(&r), "delegation-bound", "[{n}] {label}: {}", r.text);
        }
        // Verified AND classified.
        let sub = sub_token_of(&st, &token(&alice)).await;
        for (label, t) in [("delegated", delegated_looking_token(&bob)), ("sub-token", sub)] {
            for grant in [id.as_str(), "no-such-grant"] {
                let r = status(xchg(&st, grant, &t, ACCESS_TYPE).await, StatusCode::FORBIDDEN);
                assert_eq!(code(&r), "delegation-bound", "[{n}] {label} vs {grant}: {}", r.text);
            }
        }
        assert!(stored(&b.store, &id).unwrap().exchanged_at.is_none(), "[{n}] nothing recorded");
    }
}

/// Steps 4 and 5 are indistinguishable: an unknown, revoked, expired and
/// `prefixes`-carrying grant, a stranger's bearer, a bearer declared as a secret,
/// a secret declared as a bearer, and a bearer or never-valid secret against a
/// client grant ALL answer `401` `invalid_grant` with a byte-identical body.
/// Kills: any distinguishing detail (a 404, a different message, a different
/// `error`), and dispatching on the DECLARED type instead of `actor.kind`.
async fn deleg_exchange_mismatch_steps4_and_5_are_indistinguishable() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, mallory) = (uniq("alice"), uniq("bob"), uniq("mallory"));
        let live = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        let revoked = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        assert_eq!(
            call(&st, "DELETE", &format!("/act/tokens/grants/{revoked}"), Some(&token(&alice)), None).await.status,
            StatusCode::NO_CONTENT
        );
        let mut expired = rec(&alice, &bob);
        expired.expires_at = now_unix() - 10;
        b.store.put_grant(&expired).expect("put");
        let mut prefixed = rec(&alice, &bob);
        prefixed.prefixes = Some(json!([]));
        b.store.put_grant(&prefixed).expect("put");
        let mut client = rec(&alice, &bob);
        client.actor = GrantActor::Client { id: format!("client:{}", uniq("c")), label: "cli".into() };
        client.secret_hash = Some("0".repeat(64));
        b.store.put_grant(&client).expect("put");

        let (bt, mt) = (token(&bob), token(&mallory));
        let random_secret = B64.encode([7u8; 32]);
        let cases: Vec<(&str, Form)> = vec![
            ("unknown grant", base("no-such-grant", &bt, ACCESS_TYPE)),
            ("revoked grant", base(&revoked, &bt, ACCESS_TYPE)),
            ("expired grant", base(&expired.id, &bt, ACCESS_TYPE)),
            ("grant with stored prefixes", base(&prefixed.id, &bt, ACCESS_TYPE)),
            ("stranger's bearer", base(&live, &mt, ACCESS_TYPE)),
            ("alice's own bearer (the subject, not the actor)", base(&live, &token(&alice), ACCESS_TYPE)),
            ("bob's bearer declared as a grant secret", base(&live, &bt, SECRET_TYPE)),
            ("a secret declared for a principal grant", base(&live, &random_secret, SECRET_TYPE)),
            ("a secret declared as a bearer", base(&live, &random_secret, ACCESS_TYPE)),
            ("a bearer against a client grant", base(&client.id, &bt, ACCESS_TYPE)),
            ("a never-valid secret against a client grant", base(&client.id, &random_secret, SECRET_TYPE)),
            ("a bearer declared as a secret against a client grant", base(&client.id, &bt, SECRET_TYPE)),
        ];
        let mut first: Option<Resp> = None;
        for (label, f) in cases {
            let r = status(xchg_raw(&st, &f, None, fresh_source()).await, StatusCode::UNAUTHORIZED);
            assert_eq!(oauth_error(&r), "invalid_grant", "[{n}] {label}: {}", r.text);
            match &first {
                None => first = Some(r),
                Some(f0) => assert_eq!(r.text, f0.text, "[{n}] {label}: steps 4 and 5 must answer byte-identically"),
            }
        }
        // None of them touched the live grants.
        for id in [&live, &client.id] {
            let g = stored(&b.store, id).expect("still stored");
            assert!(g.exchanged_at.is_none() && g.last_used_at.is_none(), "[{n}] a refused exchange writes nothing");
        }
    }
}

// =========================================================================
// exchanged_at, and the check-to-write race
// =========================================================================

/// E1: `exchanged_at` is set by the FIRST successful exchange, never moved by a
/// later one, never set by a failed one. `last_used_at` follows every success.
async fn e1_exchanged_at_is_set_once_by_success_only() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, mallory) = (uniq("alice"), uniq("bob"), uniq("mallory"));
        let id = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        status(xchg(&st, &id, &token(&mallory), ACCESS_TYPE).await, StatusCode::UNAUTHORIZED);
        let g = stored(&b.store, &id).unwrap();
        assert!(g.exchanged_at.is_none() && g.last_used_at.is_none(), "[{n}] a failed exchange sets neither");

        // Pretend the first exchange was long ago.
        let mut g = stored(&b.store, &id).unwrap();
        let first = now_unix() - 1000;
        g.exchanged_at = Some(first);
        g.last_used_at = Some(first);
        b.store.put_grant(&g).unwrap();
        ok(xchg(&st, &id, &token(&bob), ACCESS_TYPE).await);
        let g = stored(&b.store, &id).unwrap();
        assert_eq!(g.exchanged_at, Some(first), "[{n}] set once, never moved by a later exchange");
        assert!(g.last_used_at.unwrap() > first, "[{n}] last_used_at follows each success");
    }
}

/// E1/D3: the conditional write. If the grant is revoked between the exchange's
/// check and its write, NO token is issued and the grant is not brought back.
/// (The wrapper store revokes it right after the exchange's first grant read, so
/// the exchange holds a stale, live copy.) `401` (the indistinguishable refusal)
/// or `500` are both what the amendment allows. Kills: an unconditional
/// `put_grant`-style write, and issuing the token before the write is committed.
async fn e1_a_grant_revoked_between_check_and_write_issues_no_token() {
    for b in backends() {
        let n = b.name;
        let hs = HookStore::new(b.store.clone());
        let st = state_on(hs.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let id = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        hs.arm(Hook::Revoke, &id, &alice);
        let r = xchg(&st, &id, &token(&bob), ACCESS_TYPE).await;
        assert!(
            r.status == StatusCode::UNAUTHORIZED || r.status == StatusCode::INTERNAL_SERVER_ERROR,
            "[{n}] {}: {}",
            r.status,
            r.text
        );
        assert!(!r.text.contains("access_token"), "[{n}] no token for a revoked grant: {}", r.text);
        assert!(stored(&b.store, &id).is_none(), "[{n}] the exchange must not resurrect a revoked grant");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_exchange_mismatch_steps4_once_grant_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_exchange_mismatch_step3_verify_then_classify,
        deleg_exchange_mismatch_steps4_and_5_are_indistinguishable,
        e1_exchanged_at_is_set_once_by_success_only,
        e1_a_grant_revoked_between_check_and_write_issues_no_token,
    );
}

/// N3 (the exchange half): a PATCH that lands between the exchange's read and its
/// write is not undone by it. The grant starts `read_only: false`; a concurrent
/// PATCH narrows it to `read_only: true`; the exchange still succeeds, records
/// `exchanged_at`, and the narrowing SURVIVES. Kills: a whole-record write from a
/// stale read (which would silently widen the grant again).
async fn n3_an_exchange_does_not_undo_a_concurrent_patch() {
    for b in backends() {
        let n = b.name;
        let hs = HookStore::new(b.store.clone());
        let st = state_on(hs.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let id =
            create(&st, &token(&alice), &bob, json!({"read_only": false})).await["id"].as_str().unwrap().to_string();
        hs.arm(Hook::Narrow, &id, &alice);
        let r = xchg(&st, &id, &token(&bob), ACCESS_TYPE).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        let g = stored(&b.store, &id).unwrap();
        assert!(g.read_only, "[{n}] the PATCH's narrowing survives the exchange");
        assert_eq!(g.label.as_deref(), Some("narrowed"), "[{n}]");
        assert!(g.exchanged_at.is_some(), "[{n}] and the exchange still recorded itself");
    }
}

/// X1: the exchange writes ONLY `exchanged_at`, `last_used_at` and (client
/// actors) the secret fields. A PATCH that narrows `read_only` AND shortens
/// `expires_at` between the exchange's read and its write survives: the stored
/// grant keeps both narrowings, and the token it issued does not outlive the
/// NARROWED expiry. Kills: a whole-record read-modify-write, and a token whose
/// `exp` comes from the stale read.
async fn x1_a_patch_narrowing_read_only_and_expiry_survives_the_exchange() {
    for b in backends() {
        let n = b.name;
        let hs = HookStore::new(b.store.clone());
        let st = state_on(hs.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let id = create(&st, &token(&alice), &bob, json!({"read_only": false, "ttl_seconds": 3000})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        hs.arm(Hook::NarrowExpiry, &id, &alice);
        let before = now_unix();
        let r = ok(xchg(&st, &id, &token(&bob), ACCESS_TYPE).await);
        let g = stored(&b.store, &id).unwrap();
        assert!(g.read_only, "[{n}] the narrowed read_only survives the exchange");
        assert!(g.expires_at <= before + 61, "[{n}] the shortened expires_at survives: {}", g.expires_at);
        assert!(g.exchanged_at.is_some() && g.last_used_at.is_some(), "[{n}] and the exchange recorded itself");
        let (_, c) = jwt(r.json["access_token"].as_str().unwrap());
        assert!(c["exp"].as_u64().unwrap() <= g.expires_at, "[{n}] the token never outlives the narrowed grant: {c}");
        assert!(r.json["expires_in"].as_u64().unwrap() <= 61, "[{n}] {}", r.text);
    }
}

/// The store contract behind X1, on every backend. `record_exchange` is
/// conditional: an expired or `prefixes`-carrying grant is refused and nothing is
/// written (the grant can lapse between the exchange's check and its write); a
/// rotation whose `expected_hash` is not the stored one is refused and nothing is
/// written (two exchanges presenting one secret cannot both win); a good rotation
/// swaps the hash and remembers the old one; a missing grant is `None`. Kills: a
/// write that skips the liveness condition, a rotation without compare-and-swap.
fn x1_record_exchange_is_conditional_on_liveness_and_the_presented_secret() {
    use crate::store::SecretRotation;
    for b in backends() {
        let n = b.name;
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let now = now_unix();

        let mut expired = rec(&alice, &bob);
        expired.expires_at = now - 1;
        let mut prefixed = rec(&alice, &bob);
        prefixed.prefixes = Some(json!([]));
        for g in [&expired, &prefixed] {
            b.store.put_grant(g).unwrap();
            assert!(b.store.record_exchange(&g.id, now, None).unwrap().is_none(), "[{n}] not live: refused");
            let after = stored(&b.store, &g.id).unwrap();
            assert!(after.exchanged_at.is_none() && after.last_used_at.is_none(), "[{n}] and nothing written");
        }
        assert!(b.store.record_exchange("no-such-grant", now, None).unwrap().is_none(), "[{n}] absent");

        let mut client = rec(&alice, &bob);
        client.actor = GrantActor::Client { id: format!("client:{}", uniq("c")), label: "c".into() };
        client.secret_hash = Some("h0".into());
        b.store.put_grant(&client).unwrap();
        let wrong = SecretRotation { expected_hash: "not-h0".into(), new_hash: "h1".into() };
        assert!(
            b.store.record_exchange(&client.id, now, Some(&wrong)).unwrap().is_none(),
            "[{n}] stale secret: refused"
        );
        let g = stored(&b.store, &client.id).unwrap();
        assert!(g.secret_hash.as_deref() == Some("h0") && g.exchanged_at.is_none(), "[{n}] and nothing written");
        let good = SecretRotation { expected_hash: "h0".into(), new_hash: "h1".into() };
        let out = b.store.record_exchange(&client.id, now, Some(&good)).unwrap().expect("rotated");
        assert_eq!(out.secret_hash.as_deref(), Some("h1"), "[{n}]");
        let g = stored(&b.store, &client.id).unwrap();
        assert_eq!(g.secret_hash.as_deref(), Some("h1"), "[{n}]");
        assert_eq!(g.superseded_secrets, vec!["h0".to_string()], "[{n}] the old hash is remembered");
        assert!(g.exchanged_at.is_some() && g.last_used_at.is_some(), "[{n}]");
        // The same secret again (two racing exchanges) loses.
        assert!(
            b.store.record_exchange(&client.id, now, Some(&good)).unwrap().is_none(),
            "[{n}] a replayed rotation loses"
        );
    }
}

// =========================================================================
// Rate limits (D3): per source and per actor, never per grant
// =========================================================================

/// A source that keeps failing gets `429` `quota` with `Retry-After` on its next
/// FAILURE, but a valid exchange from it still succeeds (a limit
/// never refuses a proof that verifies). It is
/// keyed by SOURCE: every failure here is a different stranger, so no actor key
/// can be what trips. The real actor from another source is untouched, so the
/// GRANT is not the key (a party that learns a grant id cannot exhaust its
/// actor's refreshes). Kills: no limiter, a per-grant limiter.
async fn deleg_exchange_rate_limit_per_source_never_the_grant() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let id = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        let src = fresh_source();
        let mut limited = None;
        for i in 0..400 {
            let who = token(&uniq("stranger"));
            let r = xchg_raw(&st, &base(&id, &who, ACCESS_TYPE), None, src).await;
            if r.status == StatusCode::TOO_MANY_REQUESTS {
                limited = Some((i, r));
                break;
            }
            assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] attempt {i}: {}", r.text);
        }
        let (_, r) = limited.unwrap_or_else(|| panic!("[{n}] 400 failures from one source never hit 429"));
        assert_eq!(code(&r), "quota", "[{n}] {}", r.text);
        assert_eq!(r.json["error"], "quota", "[{n}] the 429 body names the quota, ADR-0109 D3: {}", r.text);
        assert!(r.headers.get(header::RETRY_AFTER).is_some(), "[{n}] 429 carries Retry-After");
        // a limit never refuses a proof that verifies. The limited
        // source still exchanges a VALID proof (a shared proxy peer must not be
        // lockable by a stranger) ...
        ok(xchg_raw(&st, &base(&id, &token(&bob), ACCESS_TYPE), None, src).await);
        // ... and its next FAILURE is the 429.
        let again = xchg_raw(&st, &base(&id, &token(&uniq("stranger")), ACCESS_TYPE), None, src).await;
        assert_eq!(again.status, StatusCode::TOO_MANY_REQUESTS, "[{n}] {}", again.text);
        // A forged bearer from the limited source is a failure too.
        let forged = xchg_raw(&st, &base(&id, "not.a.token", ACCESS_TYPE), None, src).await;
        assert_eq!(forged.status, StatusCode::TOO_MANY_REQUESTS, "[{n}] {}", forged.text);
        // bob, from elsewhere, is not affected: the grant was never the key.
        ok(xchg(&st, &id, &token(&bob), ACCESS_TYPE).await);
    }
}

/// The per-ACTOR key: one verified principal that keeps presenting someone
/// else's grant, from a different source every time, is limited by who it is.
/// Bob, the grant's real actor, is unaffected.
async fn deleg_exchange_rate_limit_per_actor_never_the_grant() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, mallory) = (uniq("alice"), uniq("bob"), uniq("mallory"));
        let id = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
        let mt = token(&mallory);
        let mut limited = None;
        for i in 0..400 {
            let r = xchg(&st, &id, &mt, ACCESS_TYPE).await; // a fresh source each time
            if r.status == StatusCode::TOO_MANY_REQUESTS {
                limited = Some(r);
                break;
            }
            assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] attempt {i}: {}", r.text);
        }
        let r = limited.unwrap_or_else(|| panic!("[{n}] 400 failures by one actor never hit 429"));
        assert_eq!(code(&r), "quota", "[{n}] {}", r.text);
        assert_eq!(
            xchg(&st, &id, &mt, ACCESS_TYPE).await.status,
            StatusCode::TOO_MANY_REQUESTS,
            "[{n}] still limited from a fresh source"
        );
        ok(xchg(&st, &id, &token(&bob), ACCESS_TYPE).await);
        // I5: the LIMITED actor's own valid exchange (it is the
        // actor of another user's grant) still succeeds; only its failures are 429.
        let own = create(&st, &token(&uniq("carol")), &mallory, json!({})).await["id"].as_str().unwrap().to_string();
        ok(xchg(&st, &own, &mt, ACCESS_TYPE).await);
        assert_eq!(xchg(&st, &id, &mt, ACCESS_TYPE).await.status, StatusCode::TOO_MANY_REQUESTS, "[{n}]");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn n3_an_exchange_patch_rate_limit_cases() {
    crate::tests::test_support::run_async_cases!(
        n3_an_exchange_does_not_undo_a_concurrent_patch,
        x1_a_patch_narrowing_read_only_and_expiry_survives_the_exchange,
        deleg_exchange_rate_limit_per_source_never_the_grant,
        deleg_exchange_rate_limit_per_actor_never_the_grant,
    );
}

// =========================================================================
// D7: the actor of a live, EXCHANGED grant (the sub-token mint), and the
// token endpoints' refusals
// =========================================================================

/// DELEG-ACTOR-NAMED-NOT-BOUND + DELEG-ACTOR-NO-MINT, end to end through the REAL
/// exchange. While alice's grant naming bob is live and unexchanged, bob's own
/// bearer creates a grant (201), renews it (200) and mints a sub-token (200).
/// After bob exchanges it, all three are `403` `delegation-bound`; GET and DELETE
/// of his own grants stay allowed; a stranger mints normally. After alice
/// revokes, all three succeed again. Kills: the sub-token mint missing the
/// refusal (the grants POST/PATCH sites are pinned by
/// `grants_tests::deleg_actor_of_a_live_grant_cannot_mint_or_renew`), the refusal binding a
/// merely-named actor, and a second predicate that is not `binding_grants`.
async fn deleg_actor_no_mint_and_named_not_bound_through_the_exchange() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, carol, stranger) = (uniq("alice"), uniq("bob"), uniq("carol"), uniq("stranger"));
        let bt = token(&bob);
        let obj = uniq("ws");
        assert_eq!(
            call(&st, "PUT", &format!("/act/{obj}"), Some(&bt), Some(json!({"name": "x"}))).await.status,
            StatusCode::CREATED
        );
        let mint = |tok: String| {
            let (st, obj) = (st.clone(), obj.clone());
            async move { call(&st, "POST", "/act/tokens/sub", Some(&tok), Some(json!({"prefix": obj}))).await }
        };
        let mine = create(&st, &bt, &carol, json!({})).await["id"].as_str().unwrap().to_string();
        let ag = create(&st, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();

        // Named, not exchanged: bob is free.
        create(&st, &bt, &carol, json!({})).await;
        status(
            call(&st, "PATCH", &format!("/act/tokens/grants/{mine}"), Some(&bt), Some(json!({"label": "a"}))).await,
            StatusCode::OK,
        );
        let m = mint(bt.clone()).await;
        assert_eq!(m.status, StatusCode::OK, "[{n}] named-only is not bound: {}", m.text);

        // Bob exchanges: now bound.
        ok(xchg(&st, &ag, &bt, ACCESS_TYPE).await);
        let r = status(mint(bt.clone()).await, StatusCode::FORBIDDEN);
        assert_eq!(code(&r), "delegation-bound", "[{n}] sub-token mint: {}", r.text);
        let r = status(
            call(&st, "POST", "/act/tokens/grants", Some(&bt), Some(json!({"actor": carol}))).await,
            StatusCode::FORBIDDEN,
        );
        assert_eq!(code(&r), "delegation-bound", "[{n}] {}", r.text);
        let r = status(
            call(&st, "PATCH", &format!("/act/tokens/grants/{mine}"), Some(&bt), Some(json!({"label": "b"}))).await,
            StatusCode::FORBIDDEN,
        );
        assert_eq!(code(&r), "delegation-bound", "[{n}] {}", r.text);
        status(call(&st, "GET", "/act/tokens/grants", Some(&bt), None).await, StatusCode::OK);
        // The stranger mints normally (on its own object).
        let sobj = uniq("ws");
        let st_tok = token(&stranger);
        call(&st, "PUT", &format!("/act/{sobj}"), Some(&st_tok), Some(json!({"name": "x"}))).await;
        assert_eq!(
            call(&st, "POST", "/act/tokens/sub", Some(&st_tok), Some(json!({"prefix": sobj}))).await.status,
            StatusCode::OK,
            "[{n}]"
        );
        // Revoking his own is still allowed ...
        assert_eq!(
            call(&st, "DELETE", &format!("/act/tokens/grants/{mine}"), Some(&bt), None).await.status,
            StatusCode::NO_CONTENT,
            "[{n}]"
        );

        // ... and once alice revokes, bob is free again.
        assert_eq!(
            call(&st, "DELETE", &format!("/act/tokens/grants/{ag}"), Some(&token(&alice)), None).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(mint(bt.clone()).await.status, StatusCode::OK, "[{n}] after the grant ends");
        status(
            call(&st, "POST", "/act/tokens/grants", Some(&bt), Some(json!({"actor": carol}))).await,
            StatusCode::CREATED,
        );
    }
}

/// The sub-token mint calls `grants::binding_grants`, and nothing else: a grant
/// that only has `last_used_at` (never `exchanged_at`) does not bind; one that is
/// exchanged but expired, or carries stored `prefixes`, does not bind; one that
/// is exchanged and live does. Kills: a predicate reading `last_used_at`, one
/// ignoring liveness, one ignoring `exchanged_at`.
async fn d7_sub_token_mint_applies_the_one_predicate() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let bob = uniq("bob");
        let bt = token(&bob);
        let obj = uniq("ws");
        assert_eq!(
            call(&st, "PUT", &format!("/act/{obj}"), Some(&bt), Some(json!({"name": "x"}))).await.status,
            StatusCode::CREATED
        );
        let mint = || call(&st, "POST", "/act/tokens/sub", Some(&bt), Some(json!({"prefix": obj})));

        let mut used_only = rec(&uniq("alice"), &bob);
        used_only.last_used_at = Some(now_unix());
        b.store.put_grant(&used_only).unwrap();
        assert_eq!(mint().await.status, StatusCode::OK, "[{n}] last_used_at alone does not bind");

        let mut dead = rec(&uniq("alice"), &bob);
        dead.expires_at = now_unix() - 5;
        dead.exchanged_at = Some(now_unix() - 100);
        b.store.put_grant(&dead).unwrap();
        let mut prefixed = rec(&uniq("alice"), &bob);
        prefixed.exchanged_at = Some(now_unix());
        prefixed.prefixes = Some(json!(["a"]));
        b.store.put_grant(&prefixed).unwrap();
        assert_eq!(mint().await.status, StatusCode::OK, "[{n}] a not-live exchanged grant does not bind");

        let live = rec(&uniq("alice"), &bob);
        b.store.put_grant(&live).unwrap();
        mark_exchanged(&b.store, &live.id);
        let r = status(mint().await, StatusCode::FORBIDDEN);
        assert_eq!(code(&r), "delegation-bound", "[{n}] {}", r.text);
    }
}

/// DELEG-NO-REDELEGATION / DELEG-SUBTOKEN-NOT-A-PATH-IN at the token endpoints:
/// a delegated token or a sub-token as the exchange's `actor_token`, and on
/// redeem, is `403` `delegation-bound`. (A delegated token on the grants API and
/// on `POST /act/tokens/sub` is `401` when recognition is off: D12.)
async fn deleg_no_redelegation_at_the_token_endpoints() {
    let _g = client_lock().await;
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        let id = create(&st, &at, &bob, json!({})).await["id"].as_str().unwrap().to_string();
        // A real delegated token, from a real exchange.
        let real = ok(xchg(&st, &id, &token(&bob), ACCESS_TYPE).await);
        let delegated = real.json["access_token"].as_str().unwrap().to_string();
        let sub = sub_token_of(&st, &at).await;
        let id2 = create(&st, &at, &bob, json!({})).await["id"].as_str().unwrap().to_string();

        for (label, t) in [("delegated", &delegated), ("sub-token", &sub)] {
            let r = status(xchg(&st, &id2, t, ACCESS_TYPE).await, StatusCode::FORBIDDEN);
            assert_eq!(code(&r), "delegation-bound", "[{n}] {label} as actor_token: {}", r.text);
        }
        assert!(stored(&b.store, &id2).unwrap().exchanged_at.is_none(), "[{n}] nothing recorded");

        // Redeem: refused, and the refusal does NOT spend the code.
        let (cg, verifier) = client_grant(&st, &at, json!({})).await;
        for (label, t) in [("delegated", &delegated), ("sub-token", &sub)] {
            let mut req = Request::builder()
                .method("POST")
                .uri(REDEEM)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {t}"))
                .body(Body::from(json!({"code": cg["code"], "code_verifier": verifier}).to_string()))
                .expect("request");
            req.extensions_mut().insert(axum::extract::ConnectInfo(fresh_source()));
            let r = status(
                resp_of(crate::grants::test_router(&st).oneshot(req).await.expect("response")).await,
                StatusCode::FORBIDDEN,
            );
            assert_eq!(code(&r), "delegation-bound", "[{n}] {label} on redeem: {}", r.text);
        }
        ok(redeem(&st, cg["code"].as_str().unwrap(), &verifier).await);
    }
}

// =========================================================================
// `restact_bound_by` through the real exchange, and where it must not appear
// =========================================================================

/// The list and the refusal come from one read: a revoke that lands right after it cannot leave
/// a refusal with an empty array, or let the request through.
async fn bound_by_and_the_refusal_come_from_one_store_read() {
    for b in backends() {
        let n = b.name;
        let hs = HookStore::new(b.store.clone());
        let st = state_on(hs.clone());
        let bob = uniq("bob");
        let bt = token(&bob);
        let obj = uniq("ws");
        assert_eq!(
            call(&st, "PUT", &format!("/act/{obj}"), Some(&bt), Some(json!({"name": "x"}))).await.status,
            StatusCode::CREATED
        );
        for (uri, body) in
            [("/act/tokens/grants", json!({"actor": "carol"})), ("/act/tokens/sub", json!({"prefix": obj}))]
        {
            let alice = uniq("alice");
            let g = rec(&alice, &bob);
            b.store.put_grant(&g).expect("put");
            mark_exchanged(&b.store, &g.id);
            hs.arm(Hook::Revoke, &g.id, &alice);
            let r = status(call(&st, "POST", uri, Some(&bt), Some(body)).await, StatusCode::FORBIDDEN);
            assert!(stored(&b.store, &g.id).is_none(), "[{n}] {uri}: the revoke hook never fired");
            assert_eq!(
                r.json["restact_bound_by"],
                json!([{"id": g.id, "expires_at": g.expires_at}]),
                "[{n}] {uri}: {}",
                r.text
            );
        }
    }
}

/// The mint's refusal holds grant ids, so it is `no-store` like the grants API's.
async fn bound_by_sub_token_mint_refusal_is_no_store() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let bt = token(&bob);
        let g = create(&st, &token(&alice), &bob, json!({})).await;
        let id = g["id"].as_str().unwrap().to_string();
        ok(xchg(&st, &id, &bt, ACCESS_TYPE).await);
        let r = status(
            call(&st, "POST", "/act/tokens/sub", Some(&bt), Some(json!({"prefix": "x"}))).await,
            StatusCode::FORBIDDEN,
        );
        let cc = r.headers.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(cc.contains("no-store"), "[{n}] got Cache-Control {cc:?}: {}", r.text);
        assert_eq!(r.json["restact_bound_by"], json!([{"id": id, "expires_at": g["expires_at"]}]), "[{n}] {}", r.text);
    }
}

/// Every other `delegation-bound` refusal names no grant, even when the caller's subject is
/// itself a bound actor.
async fn bound_by_is_absent_from_every_other_delegation_bound_refusal() {
    let _g = client_lock().await;
    for b in backends() {
        let n = b.name;
        let hs = HookStore::new(b.store.clone());
        let st = state_on(hs.clone());
        let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
        let at = token(&alice);
        let obj = uniq("ws");
        assert_eq!(
            call(&st, "PUT", &format!("/act/{obj}"), Some(&at), Some(json!({"name": "x"}))).await.status,
            StatusCode::CREATED
        );
        // Alice's credentials are made first; then she becomes a bound actor herself.
        let m = call(&st, "POST", "/act/tokens/sub", Some(&at), Some(json!({"prefix": obj}))).await;
        assert_eq!(m.status, StatusCode::OK, "{}", m.text);
        let sub = m.json["token"].as_str().expect("sub-token").to_string();
        let ab = create(&st, &at, &bob, json!({})).await["id"].as_str().unwrap().to_string();
        let real = ok(xchg(&st, &ab, &token(&bob), ACCESS_TYPE).await);
        let delegated = real.json["access_token"].as_str().expect("delegated").to_string();
        let second = create(&st, &at, &bob, json!({})).await["id"].as_str().unwrap().to_string();
        let (cg, verifier) = client_grant(&st, &at, json!({})).await;
        let ca = create(&st, &token(&carol), &alice, json!({})).await["id"].as_str().unwrap().to_string();
        ok(xchg(&st, &ca, &at, ACCESS_TYPE).await);

        let unnamed = |r: Resp, what: &str| {
            let r = status(r, StatusCode::FORBIDDEN);
            assert_eq!(code(&r), "delegation-bound", "[{n}] {what}: {}", r.text);
            assert!(r.json.get("restact_bound_by").is_none(), "[{n}] {what}: {}", r.text);
            assert!(!r.text.contains(&ca), "[{n}] {what} names alice's binding grant: {}", r.text);
        };
        for (label, t) in [("delegated", &delegated), ("sub-token", &sub)] {
            let post = json!({"actor": carol});
            unnamed(call(&st, "POST", "/act/tokens/grants", Some(t), Some(post)).await, &format!("{label} POST"));
            let uri = format!("/act/tokens/grants/{second}");
            let patch = json!({"label": "x"});
            unnamed(call(&st, "PATCH", &uri, Some(t), Some(patch)).await, &format!("{label} PATCH"));
            let mint = call(&st, "POST", "/act/tokens/sub", Some(t), Some(json!({"prefix": obj}))).await;
            if label == "delegated" {
                unnamed(mint, "delegated mint");
            } else {
                // A sub-token's mint refusal is `forbidden`, not `delegation-bound`; it names nothing either.
                let mint = status(mint, StatusCode::FORBIDDEN);
                assert!(!mint.text.contains("restact_bound_by") && !mint.text.contains(&ca), "[{n}] {}", mint.text);
            }
            unnamed(xchg(&st, &second, t, ACCESS_TYPE).await, &format!("{label} actor_token"));
            let mut req = Request::builder()
                .method("POST")
                .uri(REDEEM)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {t}"))
                .body(Body::from(json!({"code": cg["code"], "code_verifier": verifier}).to_string()))
                .expect("request");
            req.extensions_mut().insert(axum::extract::ConnectInfo(fresh_source()));
            let r = resp_of(crate::grants::test_router(&st).oneshot(req).await.expect("response")).await;
            unnamed(r, &format!("{label} redeem"));
        }
        let put = call(&st, "PUT", &format!("/act/{obj}"), Some(&delegated), Some(json!({"name": "y"}))).await;
        unnamed(put, "read-only grant write");

        // A store that cannot answer is 503, and names nothing.
        hs.fail.store(true, Ordering::SeqCst);
        for (uri, body) in
            [("/act/tokens/grants", json!({"actor": carol})), ("/act/tokens/sub", json!({"prefix": obj}))]
        {
            let r = status(call(&st, "POST", uri, Some(&at), Some(body)).await, StatusCode::SERVICE_UNAVAILABLE);
            assert!(!r.text.contains("restact_bound_by") && !r.text.contains(&ca), "[{n}] {uri}: {}", r.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bound_by_exchange_cases() {
    crate::tests::test_support::run_async_cases!(
        bound_by_and_the_refusal_come_from_one_store_read,
        bound_by_sub_token_mint_refusal_is_no_store,
        bound_by_is_absent_from_every_other_delegation_bound_refusal,
    );
}

// =========================================================================
// Client actors (D8) and redeem
// =========================================================================

static CLIENT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serialises the tests that touch the redeem clock, so the one test that skews
/// it cannot expire another test's code.
pub(crate) async fn client_lock() -> tokio::sync::MutexGuard<'static, ()> {
    CLIENT_LOCK.lock().await
}

/// Resets the code-clock skew even if the test panics.
struct SkewGuard;
impl Drop for SkewGuard {
    fn drop(&mut self) {
        crate::grants::CODE_CLOCK_SKEW_SECS.store(0, Ordering::SeqCst);
    }
}

/// Create a client-actor grant as `owner_tok`; returns the response body and the
/// PKCE verifier whose S256 challenge it carries.
async fn client_grant(st: &Arc<AppState>, owner_tok: &str, extra: Value) -> (Value, String) {
    let verifier = format!("{}{}", uniq("verifier"), "x".repeat(40));
    let mut body = json!({"client": {
        "label": "Claude Code (official)", "code_challenge": s256(&verifier), "code_challenge_method": "S256"}});
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    let r = status(call(st, "POST", "/act/tokens/grants", Some(owner_tok), Some(body)).await, StatusCode::CREATED);
    (r.json, verifier)
}

async fn redeem_from(st: &Arc<AppState>, code: &str, verifier: &str, src: SocketAddr) -> Resp {
    let mut req = Request::builder()
        .method("POST")
        .uri(REDEEM)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"code": code, "code_verifier": verifier}).to_string()))
        .expect("request");
    req.extensions_mut().insert(axum::extract::ConnectInfo(src));
    resp_of(crate::grants::test_router(st).oneshot(req).await.expect("response")).await
}

/// Redeem from a fresh source (the limiter is process-global, so tests must not
/// share one).
async fn redeem(st: &Arc<AppState>, code: &str, verifier: &str) -> Resp {
    redeem_from(st, code, verifier, fresh_source()).await
}

/// Redeem the whole way: returns (grant id, first secret, actor id).
pub(crate) async fn signed_in(st: &Arc<AppState>, owner_tok: &str) -> (String, String, String) {
    signed_in_with(st, owner_tok, json!({})).await
}

/// As [`signed_in`], with `extra` members on the grant request (for example `{"read_only": false}`).
pub(crate) async fn signed_in_with(st: &Arc<AppState>, owner_tok: &str, extra: Value) -> (String, String, String) {
    let (g, v) = client_grant(st, owner_tok, extra).await;
    let r = ok(redeem(st, g["code"].as_str().unwrap(), &v).await);
    (
        r.json["grant_id"].as_str().unwrap().to_string(),
        r.json["grant_secret"].as_str().unwrap().to_string(),
        g["actor"]["id"].as_str().unwrap().to_string(),
    )
}

/// D8 steps 2-3. A client grant: `201`, actor `{kind:"client", id:"client:<random>",
/// label}`, a one-time `code`, NO `code_challenge` and no secret on the wire; two
/// grants never share an id or a code; the code has >= 128 bits. It shows in the
/// subject's list with the host-assigned id beside the label.
async fn deleg_client_create_returns_a_client_id_and_a_code() {
    let _g = client_lock().await;
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let at = token(&uniq("alice"));
        let (g1, _) = client_grant(&st, &at, json!({})).await;
        let (g2, _) = client_grant(&st, &at, json!({})).await;
        assert_eq!(g1["actor"]["kind"], "client", "[{n}] {g1}");
        assert_eq!(g1["actor"]["label"], "Claude Code (official)", "[{n}] {g1}");
        let aid = g1["actor"]["id"].as_str().expect("actor id");
        let rest =
            aid.strip_prefix("client:").unwrap_or_else(|| panic!("[{n}] actor id must be client:<random>: {aid}"));
        assert!(
            rest.len() >= 22 && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "[{n}] {aid}"
        );
        assert_ne!(g1["actor"]["id"], g2["actor"]["id"], "[{n}] ids are random");
        let (c1, c2) = (g1["code"].as_str().expect("code"), g2["code"].as_str().expect("code"));
        assert!(c1.len() >= 22 && c1 != c2, "[{n}] a one-time code of >= 128 random bits");
        assert!(g1.get("secret").is_none() && g1.get("grant_secret").is_none(), "[{n}] no secret before redeem: {g1}");
        let list = status(call(&st, "GET", "/act/tokens/grants", Some(&at), None).await, StatusCode::OK);
        assert!(!list.text.contains(c1), "[{n}] the code is shown once, at creation: {}", list.text);
        assert!(list.text.contains(aid), "[{n}] the list names the client by its host-assigned id");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_actor_mint_token_redelegation_create_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_actor_no_mint_and_named_not_bound_through_the_exchange,
        d7_sub_token_mint_applies_the_one_predicate,
        deleg_no_redelegation_at_the_token_endpoints,
        deleg_client_create_returns_a_client_id_and_a_code,
    );
}

/// D8 refusals at creation: `actor` AND `client` together, a method other than
/// `S256`, a missing or malformed challenge, a missing label: each `400`
/// `invalid-input`, and nothing is created.
async fn deleg_client_create_refusals() {
    let _g = client_lock().await;
    let b = backends().into_iter().next().expect("a backend");
    let st = state_on(b.store.clone());
    let at = token(&uniq("alice"));
    let ch = s256("v".repeat(50).as_str());
    let good = json!({"label": "L", "code_challenge": ch, "code_challenge_method": "S256"});
    // Positive control: the well-formed request IS accepted (otherwise every
    // refusal below would pass for the wrong reason).
    status(
        call(&st, "POST", "/act/tokens/grants", Some(&at), Some(json!({"client": good}))).await,
        StatusCode::CREATED,
    );
    let mut cases: Vec<(&str, Value)> = vec![
        ("actor and client", json!({"actor": uniq("bob"), "client": good})),
        ("plain method", json!({"client": {"label": "L", "code_challenge": ch, "code_challenge_method": "plain"}})),
        ("no method", json!({"client": {"label": "L", "code_challenge": ch}})),
        ("no challenge", json!({"client": {"label": "L", "code_challenge_method": "S256"}})),
        (
            "short challenge",
            json!({"client": {"label": "L", "code_challenge": "abc", "code_challenge_method": "S256"}}),
        ),
        ("no label", json!({"client": {"code_challenge": ch, "code_challenge_method": "S256"}})),
        ("client not an object", json!({"client": "x"})),
    ];
    cases.push(("prefixes", json!({"client": good, "prefixes": []})));
    for (label, body) in cases {
        let r = status(call(&st, "POST", "/act/tokens/grants", Some(&at), Some(body)).await, StatusCode::BAD_REQUEST);
        assert_eq!(code(&r), "invalid-input", "{label}: {}", r.text);
    }
    let list = call(&st, "GET", "/act/tokens/grants", Some(&at), None).await;
    assert_eq!(list.json["grants"].as_array().map(Vec::len), Some(1), "only the control was created: {}", list.text);
}

/// D8 steps 5-6. Redeem (unauthenticated JSON `{code, code_verifier}`) gives
/// `{grant_id, grant_secret, actor}` exactly once, `no-store`. The secret has
/// at least 256 bits and is stored ONLY hashed (the stored record, serialised, does not
/// contain it). The grant is live afterwards and not yet exchanged.
async fn deleg_client_redeem_gives_the_secret_once() {
    let _g = client_lock().await;
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let at = token(&uniq("alice"));
        let (g, v) = client_grant(&st, &at, json!({})).await;
        let c = g["code"].as_str().unwrap().to_string();
        let r = ok(redeem(&st, &c, &v).await);
        assert_eq!(r.json["grant_id"], g["id"], "[{n}] {}", r.text);
        assert_eq!(r.json["actor"]["kind"], "client", "[{n}] {}", r.text);
        assert_eq!(r.json["actor"]["id"], g["actor"]["id"], "[{n}] {}", r.text);
        let secret = r.json["grant_secret"].as_str().expect("grant_secret");
        assert!(secret.len() >= 43, "[{n}] >= 256 random bits, url-safe: {secret}");
        let stored_g = stored(&b.store, g["id"].as_str().unwrap()).expect("stored");
        let h = stored_g.secret_hash.clone().expect("a secret_hash is stored");
        assert_ne!(h, secret, "[{n}] stored hashed");
        assert!(
            !serde_json::to_string(&stored_g).unwrap().contains(secret),
            "[{n}] the secret is nowhere in the stored record"
        );
        assert!(stored_g.is_live(now_unix()) && stored_g.exchanged_at.is_none(), "[{n}] redeem is not an exchange");
        // Once.
        let r2 = status(redeem(&st, &c, &v).await, StatusCode::UNAUTHORIZED);
        assert_eq!(oauth_error(&r2), "invalid_grant", "[{n}] {}", r2.text);
    }
}

/// D8: the code is consumed by its first attempt, SUCCESSFUL OR NOT. A wrong
/// verifier spends it (so the right one then fails); an unknown code, a wrong
/// verifier, a spent code and a revoked grant all answer `401` with one identical
/// body. Kills: a code that survives a failed attempt (online guessing).
async fn deleg_client_redeem_failure_consumes_the_code() {
    let _g = client_lock().await;
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let at = token(&uniq("alice"));
        let (g, v) = client_grant(&st, &at, json!({})).await;
        let c = g["code"].as_str().unwrap().to_string();
        let wrong = redeem(&st, &c, &format!("{v}-wrong")).await;
        let wrong = status(wrong, StatusCode::UNAUTHORIZED);
        let right_after = status(redeem(&st, &c, &v).await, StatusCode::UNAUTHORIZED);
        let unknown = status(redeem(&st, "no-such-code-xxxxxxxxxxxxxxxxxxxx", &v).await, StatusCode::UNAUTHORIZED);
        // A revoked grant.
        let (g2, v2) = client_grant(&st, &at, json!({})).await;
        assert_eq!(
            call(&st, "DELETE", &format!("/act/tokens/grants/{}", g2["id"].as_str().unwrap()), Some(&at), None)
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        let revoked = status(redeem(&st, g2["code"].as_str().unwrap(), &v2).await, StatusCode::UNAUTHORIZED);
        for (label, r) in [("right after wrong", &right_after), ("unknown", &unknown), ("revoked", &revoked)] {
            assert_eq!(r.text, wrong.text, "[{n}] {label}: every redeem failure answers identically");
        }
        assert_eq!(oauth_error(&wrong), "invalid_grant", "[{n}] {}", wrong.text);
        assert!(
            stored(&b.store, g["id"].as_str().unwrap()).is_some_and(|g| g.secret_hash.is_none()),
            "[{n}] no secret was ever issued"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_client_create_redeem_failure_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_client_create_refusals,
        deleg_client_redeem_gives_the_secret_once,
        deleg_client_redeem_failure_consumes_the_code,
    );
}

/// D8: the code lives at most 120 s. At 90 s it still redeems; at 121 s it does
/// not, and having been tried it stays dead even if the clock goes back.
///
/// restact#277: the clock is `now + CODE_CLOCK_SKEW_SECS`, so real time elapsed between
/// mint and redeem eats into the skewed budget. At 119 s that left a 1 s window, which a
/// loaded box overruns. 90 s leaves 30 s of real slack; the expiry side (121 s) cannot
/// flake, since elapsed real time only pushes it further past the TTL. The product has
/// no injectable clock beyond this skew, so the margin is widened instead.
async fn deleg_client_code_expires_after_120_seconds() {
    let _g = client_lock().await;
    assert_eq!(crate::grants::CLIENT_CODE_TTL_SECS, 120);
    let _reset = SkewGuard;
    let b = backends().into_iter().next().expect("a backend");
    let st = state_on(b.store.clone());
    let at = token(&uniq("alice"));

    let (g, v) = client_grant(&st, &at, json!({})).await;
    crate::grants::CODE_CLOCK_SKEW_SECS.store(90, Ordering::SeqCst);
    ok(redeem(&st, g["code"].as_str().unwrap(), &v).await);

    crate::grants::CODE_CLOCK_SKEW_SECS.store(0, Ordering::SeqCst);
    let (g, v) = client_grant(&st, &at, json!({})).await;
    crate::grants::CODE_CLOCK_SKEW_SECS.store(121, Ordering::SeqCst);
    status(redeem(&st, g["code"].as_str().unwrap(), &v).await, StatusCode::UNAUTHORIZED);
    crate::grants::CODE_CLOCK_SKEW_SECS.store(0, Ordering::SeqCst);
    status(redeem(&st, g["code"].as_str().unwrap(), &v).await, StatusCode::UNAUTHORIZED);
}

/// D3/D8: a client actor exchanges with its grant secret
/// (`actor_token_type` = grant-secret). The success carries a NEW `grant_secret`
/// (not the one presented), `subject` = the user, and a token whose `act.sub` is
/// the `client:<random>` id. The stored hash changes on every exchange and is
/// never the secret. The secret is not a bearer for any other route.
async fn deleg_client_exchange_rotates_the_secret_every_time() {
    let _g = client_lock().await;
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = uniq("alice");
        let (gid, s0, cid) = signed_in(&st, &token(&alice)).await;
        let h0 = stored(&b.store, &gid).unwrap().secret_hash.unwrap();

        let r1 = ok(xchg(&st, &gid, &s0, SECRET_TYPE).await);
        let s1 = r1.json["grant_secret"].as_str().expect("a client exchange returns grant_secret").to_string();
        assert_ne!(s1, s0, "[{n}] rotated");
        assert!(s1.len() >= 43, "[{n}] {s1}");
        assert_eq!(r1.json["subject"], json!(alice), "[{n}] {}", r1.text);
        let (_, c) = jwt(r1.json["access_token"].as_str().unwrap());
        assert_eq!(c["act"]["sub"], json!(cid), "[{n}] act.sub is the client id: {c}");
        assert_eq!(c["sub"], json!(alice), "[{n}] {c}");
        let g1 = stored(&b.store, &gid).unwrap();
        let h1 = g1.secret_hash.clone().unwrap();
        assert_ne!(h1, h0, "[{n}] the stored hash rotates");
        assert!(g1.exchanged_at.is_some(), "[{n}] a client's first exchange records exchanged_at");
        assert!(!serde_json::to_string(&g1).unwrap().contains(&s1), "[{n}] stored hashed");

        let r2 = ok(xchg(&st, &gid, &s1, SECRET_TYPE).await);
        let s2 = r2.json["grant_secret"].as_str().unwrap().to_string();
        assert_ne!(stored(&b.store, &gid).unwrap().secret_hash.unwrap(), h1, "[{n}] rotates on EVERY exchange");

        // The secret is only the exchange's actor_token: no bearer elsewhere.
        for t in [&s2, &s0] {
            let r = call(&st, "GET", "/act/tokens/grants", Some(t), None).await;
            assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] {}", r.text);
        }
    }
}

/// D8 reuse detection. Presenting a SUPERSEDED secret revokes the grant, then
/// `401`; the current secret then fails too. This holds for a secret one rotation
/// old and for one two rotations old (the superseded secrets are a list). A
/// never-valid secret is the ordinary `401` (identical body) and does NOT revoke:
/// the real secret still works afterwards. Kills: single-previous-hash memory, a
/// reuse that only refuses, a never-valid secret that revokes (a grant-killing
/// DoS for anyone who learns a grant id).
async fn deleg_client_reuse_of_a_superseded_secret_revokes_the_grant() {
    let _g = client_lock().await;
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let at = token(&uniq("alice"));

        // Never-valid: ordinary 401, same body as the mismatch cases, no revoke.
        let (gid, s0, _) = signed_in(&st, &at).await;
        let never = status(xchg(&st, &gid, &B64.encode([9u8; 32]), SECRET_TYPE).await, StatusCode::UNAUTHORIZED);
        let unknown =
            status(xchg(&st, "no-such-grant", &B64.encode([9u8; 32]), SECRET_TYPE).await, StatusCode::UNAUTHORIZED);
        assert_eq!(never.text, unknown.text, "[{n}] a never-valid secret is steps 4/5's identical 401");
        assert!(stored(&b.store, &gid).unwrap().is_live(now_unix()), "[{n}] and does not revoke");
        let s1 = ok(xchg(&st, &gid, &s0, SECRET_TYPE).await).json["grant_secret"].as_str().unwrap().to_string();

        // One rotation old.
        let reuse = status(xchg(&st, &gid, &s0, SECRET_TYPE).await, StatusCode::UNAUTHORIZED);
        assert_eq!(reuse.text, never.text, "[{n}] reuse answers like any other mismatch");
        assert!(stored(&b.store, &gid).is_none_or(|g| !g.is_live(now_unix())), "[{n}] reuse revokes the grant");
        status(xchg(&st, &gid, &s1, SECRET_TYPE).await, StatusCode::UNAUTHORIZED);

        // Two rotations old.
        let (gid, s0, _) = signed_in(&st, &at).await;
        let s1 = ok(xchg(&st, &gid, &s0, SECRET_TYPE).await).json["grant_secret"].as_str().unwrap().to_string();
        let s2 = ok(xchg(&st, &gid, &s1, SECRET_TYPE).await).json["grant_secret"].as_str().unwrap().to_string();
        status(xchg(&st, &gid, &s0, SECRET_TYPE).await, StatusCode::UNAUTHORIZED);
        assert!(
            stored(&b.store, &gid).is_none_or(|g| !g.is_live(now_unix())),
            "[{n}] a secret two rotations old revokes too"
        );
        status(xchg(&st, &gid, &s2, SECRET_TYPE).await, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_client_code_exchange_reuse_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_client_code_expires_after_120_seconds,
        deleg_client_exchange_rotates_the_secret_every_time,
        deleg_client_reuse_of_a_superseded_secret_revokes_the_grant,
    );
}

/// On the client-secret path, from a source that is already limited:
/// a VALID secret still exchanges, and REUSE of the superseded one is the `429`
/// answer yet still revokes the grant (ADR-0109 D8: "whatever the source").
/// Kills: a limit check ahead of the secret success path, and one ahead of the
/// reuse revoke.
async fn deleg_limited_source_still_exchanges_a_secret_and_reuse_still_revokes() {
    let _g = client_lock().await;
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (gid, s0, _) = signed_in(&st, &token(&uniq("alice"))).await;
        let src = fresh_source();
        let mut limited = false;
        for i in 0..400 {
            let r = xchg_raw(&st, &base(&gid, &uniq("garbage"), SECRET_TYPE), None, src).await;
            if r.status == StatusCode::TOO_MANY_REQUESTS {
                limited = true;
                break;
            }
            assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] attempt {i}: {}", r.text);
        }
        assert!(limited, "[{n}] the source never became limited");
        // A valid secret from the limited source succeeds ...
        ok(xchg_raw(&st, &base(&gid, &s0, SECRET_TYPE), None, src).await);
        // ... and reuse of the superseded one is the 429 answer AND revokes.
        let r = xchg_raw(&st, &base(&gid, &s0, SECRET_TYPE), None, src).await;
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "[{n}] {}", r.text);
        assert!(
            stored(&b.store, &gid).is_none_or(|g| !g.is_live(now_unix())),
            "[{n}] reuse from a limited source must revoke"
        );
    }
}

/// Dispatch on `actor.kind`, never the declared type: a client grant's secret
/// declared as an access token is `401`, and the secret is not spent (it still
/// exchanges afterwards).
async fn deleg_client_secret_declared_as_a_bearer_is_refused() {
    let _g = client_lock().await;
    let b = backends().into_iter().next().expect("a backend");
    let st = state_on(b.store.clone());
    let (gid, s0, _) = signed_in(&st, &token(&uniq("alice"))).await;
    status(xchg(&st, &gid, &s0, ACCESS_TYPE).await, StatusCode::UNAUTHORIZED);
    // The step-5 dispatch itself (I2): a VERIFIED bearer whose `sub` is the
    // current secret passes step 3, so only the grant's `actor.kind` refuses it.
    // Kills a dispatch that also accepts a bearer for a client grant.
    status(xchg(&st, &gid, &token(&s0), ACCESS_TYPE).await, StatusCode::UNAUTHORIZED);
    ok(xchg(&st, &gid, &s0, SECRET_TYPE).await);
}

/// Redeem: a limited source still redeems a VALID single-use code;
/// `429` replaces only a failure.
async fn deleg_redeem_rate_limit_never_refuses_a_valid_code() {
    let _g = client_lock().await;
    let b = backends().into_iter().next().expect("a backend");
    let st = state_on(b.store.clone());
    let alice = token(&uniq("alice"));
    let (g, v) = client_grant(&st, &alice, json!({})).await;
    let src = fresh_source();
    let mut limited = None;
    for i in 0..400 {
        let r = redeem_from(&st, &uniq("junk"), &v, src).await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(r);
            break;
        }
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "attempt {i}: {}", r.text);
    }
    let r = limited.expect("failed redeems from one source never hit 429");
    assert_eq!(r.json["error"], "quota", "{}", r.text);
    assert!(r.headers.get(header::RETRY_AFTER).is_some());
    // The valid code redeems from the limited source ...
    ok(redeem_from(&st, g["code"].as_str().unwrap(), &v, src).await);
    // ... and the next failure from it is the 429.
    let (g2, _v2) = client_grant(&st, &alice, json!({})).await;
    let bad = redeem_from(&st, g2["code"].as_str().unwrap(), "short", src).await;
    assert_eq!(bad.status, StatusCode::TOO_MANY_REQUESTS, "{}", bad.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_limited_source_secret_rate_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_limited_source_still_exchanges_a_secret_and_reuse_still_revokes,
        deleg_client_secret_declared_as_a_bearer_is_refused,
        deleg_redeem_rate_limit_never_refuses_a_valid_code,
    );
}

/// M3: a VERIFIED sub-token is a known subject, so its refusals count against
/// that subject's actor key too (from fresh sources, so only the actor key can
/// be what limits it). The subject's own later failure is then `429`, while its
/// valid ordinary exchange still succeeds.
async fn deleg_a_verified_sub_token_counts_against_its_subject() {
    let b = backends().into_iter().next().expect("a backend");
    let st = state_on(b.store.clone());
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let own = create(&st, &token(&alice), &carol, json!({})).await["id"].as_str().unwrap().to_string();
    let sub = sub_token_of(&st, &token(&carol)).await;
    let mut limited = false;
    for i in 0..400 {
        let r = xchg(&st, &own, &sub, ACCESS_TYPE).await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
        assert_eq!(r.status, StatusCode::FORBIDDEN, "attempt {i}: {}", r.text);
    }
    assert!(limited, "403s for a verified sub-token never hit its subject's limit");
    let wrong = xchg(&st, "no-such-grant", &token(&carol), ACCESS_TYPE).await;
    assert_eq!(wrong.status, StatusCode::TOO_MANY_REQUESTS, "{}", wrong.text);
    ok(xchg(&st, &own, &token(&carol), ACCESS_TYPE).await);
}

/// I1: past `FAIL_MAP_MAX` live keys, a NEW key is limited (fail closed), not
/// silently unlimited; a tracked key under its budget is unaffected. Since a
/// limit replaces only a failure's answer, no valid proof is refused by this.
fn a_full_failure_map_fails_closed_for_new_keys() {
    use crate::grants::{FailLimiter, FAIL_MAP_MAX};
    let l = FailLimiter::new(5);
    for i in 0..FAIL_MAP_MAX {
        l.record(&format!("k{i}"));
    }
    assert!(!l.limited("k0"), "a tracked key under its budget is not limited");
    assert!(l.limited("a-new-key"), "a new key past the map bound is limited, not unlimited");
}

#[test]
fn x1_record_exchange_failure_cases() {
    crate::tests::test_support::run_cases!(
        x1_record_exchange_is_conditional_on_liveness_and_the_presented_secret,
        a_full_failure_map_fails_closed_for_new_keys,
    );
}

/// B2: a dual-stack listener presents an IPv4 peer as `::ffff:a.b.c.d`. Two
/// different mapped peers are two sources, a mapped peer keys like its plain
/// IPv4 form, and genuine IPv6 peers are still keyed by /64.
fn source_key_maps_ipv4_mapped_peers_to_their_ipv4_address() {
    let key = |a: SocketAddr| {
        let mut req = Request::builder().body(Body::empty()).expect("request");
        req.extensions_mut().insert(axum::extract::ConnectInfo(a));
        crate::grants::source_of(&req)
    };
    let mapped = |s: &str| key(format!("[{s}]:5000").parse().unwrap());
    assert_ne!(mapped("::ffff:10.1.2.3"), mapped("::ffff:10.1.2.4"), "two mapped peers are two sources");
    assert_eq!(mapped("::ffff:10.1.2.3"), key("10.1.2.3:5000".parse().unwrap()), "mapped == plain IPv4");
    assert_eq!(mapped("2001:db8:1:2:aaaa::1"), mapped("2001:db8:1:2:bbbb::2"), "an IPv6 /64 is one source");
    assert_ne!(mapped("2001:db8:1:2::1"), mapped("2001:db8:1:3::1"), "different /64s differ");
}

// =========================================================================
// RESTACT_DELEGATION (D12)
// =========================================================================

/// Every value: unset and `on` enable, `off` disables (trimmed, case-insensitive);
/// anything else, the empty string, `0`, `false`, `no`, `yes`, `1`, `true`,
/// `disabled`, refuses boot with a message naming the variable.
fn restact_delegation_parsing_is_an_exact_recognised_set() {
    use crate::grants::parse_delegation_switch as p;
    assert_eq!(p(None), Ok(true));
    for on in ["on", "ON", " On ", "on\n"] {
        assert_eq!(p(Some(on)), Ok(true), "{on:?}");
    }
    for off in ["off", "OFF", "  Off\t", "off\n"] {
        assert_eq!(p(Some(off)), Ok(false), "{off:?}");
    }
    for bad in ["", " ", "0", "false", "no", "yes", "1", "true", "disabled", "of", "onn", "off!"] {
        let e = p(Some(bad)).expect_err(&format!("{bad:?} must refuse boot"));
        assert!(e.contains("RESTACT_DELEGATION"), "the refusal names the variable: {e}");
    }
}

#[test]
fn source_key_maps_parsing_cases() {
    crate::tests::test_support::run_cases!(
        source_key_maps_ipv4_mapped_peers_to_their_ipv4_address,
        restact_delegation_parsing_is_an_exact_recognised_set,
    );
}

fn seed_every_kind_of_grant(store: &Arc<dyn Store>, alice: &str, bob: &str) -> Vec<String> {
    let mut ids = vec![];
    let live = rec(alice, bob);
    let mut exchanged = rec(alice, bob);
    exchanged.exchanged_at = Some(now_unix());
    let mut expired = rec(alice, bob);
    expired.expires_at = now_unix() - 10;
    let mut client = rec(alice, bob);
    client.actor = GrantActor::Client { id: "client:abc".into(), label: "c".into() };
    client.secret_hash = Some("1".repeat(64));
    for g in [live, exchanged, expired, client] {
        store.put_grant(&g).expect("put");
        ids.push(g.id);
    }
    ids
}

/// D12: a boot with delegation OFF revokes EVERY stored grant (live, exchanged,
/// expired, client) before it serves a request; booting ON again revives none, so
/// the old ids no longer exchange and the owners must re-grant. A bad value
/// refuses boot and touches nothing; an off boot whose revocation cannot be
/// committed refuses boot; an on boot never touches the store.
async fn restact_delegation_off_boot_revokes_everything_and_on_revives_nothing() {
    let _g = client_lock().await;
    for b in backends_exclusive() {
        let n = b.name;
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let ids = seed_every_kind_of_grant(&b.store, &alice, &bob);
        let mine = |s: &Arc<dyn Store>| -> Vec<GrantRecord> {
            s.grants().unwrap().into_iter().filter(|g| ids.contains(&g.id)).collect()
        };

        // A bad value: refuses, touches nothing.
        let e = crate::grants::boot_delegation_switch(b.store.as_ref(), Some("maybe")).expect_err("bad value");
        assert!(e.contains("RESTACT_DELEGATION"), "[{n}] {e}");
        assert_eq!(mine(&b.store).len(), ids.len(), "[{n}] a refused boot revoked nothing");
        // On / unset: touches nothing.
        assert_eq!(crate::grants::boot_delegation_switch(b.store.as_ref(), Some("on")), Ok(true));
        assert_eq!(crate::grants::boot_delegation_switch(b.store.as_ref(), None), Ok(true));
        assert!(mine(&b.store).iter().any(|g| g.is_live(now_unix())), "[{n}] an on boot leaves grants alone");

        // A pending client sign-in too: its code must die with the off boot.
        let st = state_on(b.store.clone());
        let (cg, v) = client_grant(&st, &token(&alice), json!({})).await;

        assert_eq!(crate::grants::boot_delegation_switch(b.store.as_ref(), Some("off")), Ok(false), "[{n}]");
        let now = now_unix();
        assert!(mine(&b.store).iter().all(|g| !g.is_live(now)), "[{n}] off revokes every stored grant");
        assert!(
            stored(&b.store, cg["id"].as_str().unwrap()).is_none_or(|g| !g.is_live(now)),
            "[{n}] the pending client grant is revoked too"
        );

        // Back on: nothing is revived.
        assert_eq!(crate::grants::boot_delegation_switch(b.store.as_ref(), Some("on")), Ok(true));
        let now = now_unix();
        assert!(mine(&b.store).iter().all(|g| !g.is_live(now)), "[{n}] booting on again revives no grant");
        for id in &ids {
            status(xchg(&st, id, &token(&bob), ACCESS_TYPE).await, StatusCode::UNAUTHORIZED);
        }
        status(redeem(&st, cg["code"].as_str().unwrap(), &v).await, StatusCode::UNAUTHORIZED);

        // A store that cannot commit the revocation refuses boot.
        let hs = HookStore::new(b.store.clone());
        let live = rec(&alice, &bob);
        b.store.put_grant(&live).unwrap();
        hs.fail.store(true, Ordering::SeqCst);
        let e = crate::grants::boot_delegation_switch(hs.as_ref(), Some("off")).expect_err("must refuse boot");
        assert!(!e.is_empty(), "[{n}]");
        assert_eq!(
            crate::grants::boot_delegation_switch(hs.as_ref(), Some("on")),
            Ok(true),
            "[{n}] on never touches the store"
        );
    }
}

/// While the grants routes are not advertised (the ORDINARY router, which is
/// what an off server mounts) the exchange and the redeem answer `404` with the
/// same body as a path that does not exist. A guard for the off state, green
/// today; it must stay green.
async fn off_state_exchange_and_redeem_are_404_on_the_ordinary_router() {
    let b = backends().into_iter().next().expect("a backend");
    let st = crate::tests::grants_tests::state_off(b.store.clone());
    for (uri, body) in [(EXCHANGE, "grant_type=x"), (REDEEM, "{}")] {
        let req = Request::builder().method("POST").uri(uri).body(Body::from(body)).unwrap();
        let r = resp_of(crate::build_router_with(st.clone(), vec![]).oneshot(req).await.unwrap()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{uri}: {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_a_verified_boot_exchange_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_a_verified_sub_token_counts_against_its_subject,
        restact_delegation_off_boot_revokes_everything_and_on_revives_nothing,
        off_state_exchange_and_redeem_are_404_on_the_ordinary_router,
    );
}
